use crate::event_proxy::EventLoopProxy;

use super::boot::Boot;
use super::lane_view::{activate_lane, ensure_conversation_attach, mark_lane_canvas_unread};
use super::state::UiState;
use crate::daemon::conn::daemon_repo_request;
use crate::daemon::pollers::resolve_active_repo_path;
use crate::events::AppEvent;
use crate::webview::editor_bridge::editor_command_js;
use crate::webview::push_main;

pub(super) fn editor_command(
    _ui: &mut UiState,
    boot: &Boot,
    op: String,
    field_id: Option<String>,
    value: Option<serde_json::Value>,
    resp: tokio::sync::mpsc::UnboundedSender<String>,
) {
    let js = match editor_command_js(&op, field_id.as_deref(), value.as_ref()) {
        Ok(js) => js,
        Err(error_json) => {
            let _ = resp.send(error_json.to_string());
            return;
        }
    };
    if let Err(e) = boot
        .webview
        .evaluate_script_with_callback(&js, move |result| {
            let _ = resp.send(result);
        })
    {
        tracing::warn!("editor bridge: evaluate_script 失敗: {}", e);
    }
}

pub(super) fn canvas_message(
    ui: &mut UiState,
    boot: &Boot,
    respawn_proxy: &EventLoopProxy<AppEvent>,
    async_action_proxy: &EventLoopProxy<AppEvent>,
    repo_path: String,
    message: serde_json::Value,
) {
    let active_repo = ui
        .sidebar_state
        .active_lane_address
        .as_deref()
        .and_then(|addr| addr.split('/').next());
    let msg_repo = std::path::Path::new(&repo_path)
        .file_name()
        .and_then(|s| s.to_str());
    // ⚠️ board_updated には送信元 repo を stamp する。全 repo の root lane が同じ予約名を名乗るので、repo 無しでは箱が衝突する。
    let mut message = message;
    let is_board_update = message.get("type").and_then(|t| t.as_str()) == Some("board_updated")
        && message.get("scope").and_then(|s| s.as_str()) == Some("lane");
    if is_board_update
        && let Some(proj) = msg_repo
        && let Some(obj) = message.as_object_mut()
    {
        obj.insert(
            "repo".to_string(),
            serde_json::Value::String(proj.to_string()),
        );
    }
    // scope==lane のみ buffer する（board-handler.ts の applyBoardUpdated と対称）。proj 孤児行が lane board を上書きするのを防ぐ。
    if is_board_update && let Some(proj) = msg_repo {
        let lane_key = message
            .get("lane")
            .and_then(|l| l.as_str())
            .unwrap_or(vp_paths::ROOT_LANE_NAME)
            .to_string();
        ui.board_snapshots
            .entry(proj.to_string())
            .or_default()
            .insert(lane_key, message.clone());
    }
    // switch_lane は active を変えるコマンドなので active repo guard の外で処理する（別 repo 発の switch_lane こそ通す）。
    if message.get("type").and_then(|t| t.as_str()) == Some("switch_lane") {
        if let (Some(repo), Some(token)) = (msg_repo, message.get("lane").and_then(|l| l.as_str()))
        {
            let address = crate::lane_address::address_from_lane_token(repo, token);
            // switch_lane は全 instance に broadcast されるが、適用するのは focused instance だけ。
            if ui.win.is_focused {
                activate_lane(
                    &address,
                    &mut ui.sidebar_state,
                    &mut ui.persist,
                    &boot.webview,
                    &mut ui.guards.lane_respawn_triggered,
                    &boot.rt_handle,
                    respawn_proxy,
                    &boot.daemon_conn,
                );
                ensure_conversation_attach(
                    &address,
                    &ui.sidebar_state,
                    &mut ui.sessions.conversation_sessions,
                    &boot.rt_handle,
                    async_action_proxy,
                    &boot.daemon_conn,
                );
            } else {
                tracing::debug!("switch_lane skip (not focused): address={}", address);
            }
        }
    } else if is_board_update || (active_repo.is_some() && active_repo == msg_repo) {
        // ⚠️ board_updated は active repo でなくても流す。webview は (repo, lane) で箱を分けるので、repo 切替がキー差し替えだけで済む。
        match serde_json::to_value(&message) {
            Ok(json) => push_main::board_message(&boot.webview, json),
            Err(e) => {
                tracing::warn!("CanvasMessage serialize 失敗: {}", e);
            }
        }
    }

    if message.get("type").and_then(|t| t.as_str()) == Some("show")
        && let Some(repo) = msg_repo
    {
        let token = message
            .get("lane")
            .and_then(|l| l.as_str())
            .unwrap_or(crate::lane_address::ROOT_LANE_NAME);
        let address = crate::lane_address::address_from_lane_token(repo, token);
        if ui.sidebar_state.active_lane_address.as_deref() != Some(address.as_str()) {
            mark_lane_canvas_unread(&address, &mut ui.sidebar_state, &boot.webview);
        }
    }
}

pub(super) fn board_mutate(ui: &mut UiState, boot: &Boot, method: String, body: serde_json::Value) {
    let Some(path) = resolve_active_repo_path(&ui.sidebar_state) else {
        tracing::debug!("board mutate skip — active repo 解決失敗");
        return;
    };
    let conn = boot.daemon_conn.clone();
    boot.rt_handle.spawn(async move {
        match daemon_repo_request(&conn, &path, &method, body).await {
            Ok(_) => tracing::debug!("board mutate ({}) → Daemon OK", method),
            Err(e) => tracing::warn!("board mutate ({}) 失敗: {}", method, e),
        }
    });
}
