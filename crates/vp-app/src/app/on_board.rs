use crate::event_proxy::EventLoopProxy;

use super::boot::WindowRuntime;
use super::lane_view::{activate_lane, ensure_conversation_attach, mark_lane_canvas_unread};
use super::state::UiState;
use crate::daemon::conn::daemon_repo_request;
use crate::daemon::pollers::resolve_active_repo_path;
use crate::events::AppEvent;

pub(super) fn editor_command(
    op: String,
    field_id: Option<String>,
    value: Option<serde_json::Value>,
    resp: tokio::sync::mpsc::UnboundedSender<String>,
) {
    tracing::debug!(
        "editor_command received before Wave 3 child board WebView: op={op} field_id={field_id:?} value={value:?}"
    );
    let _ = resp.send(
        serde_json::json!({
            "error": "board webview is not mounted in GPUI Wave 1-A",
            "op": op,
        })
        .to_string(),
    );
}

pub(super) fn canvas_message(
    ui: &mut UiState,
    boot: &WindowRuntime,
    respawn_proxy: &EventLoopProxy<AppEvent>,
    async_action_proxy: &EventLoopProxy<AppEvent>,
    repo_path: String,
    message: serde_json::Value,
) {
    let msg_repo = std::path::Path::new(&repo_path)
        .file_name()
        .and_then(|s| s.to_str());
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
    if message.get("type").and_then(|t| t.as_str()) == Some("switch_lane")
        && let (Some(repo), Some(token)) = (msg_repo, message.get("lane").and_then(|l| l.as_str()))
    {
        let address = crate::lane_address::address_from_lane_token(repo, token);
        if ui.win.is_focused {
            activate_lane(
                &address,
                &mut ui.sidebar_state,
                &mut ui.persist,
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

    if message.get("type").and_then(|t| t.as_str()) == Some("show")
        && let Some(repo) = msg_repo
    {
        let token = message
            .get("lane")
            .and_then(|l| l.as_str())
            .unwrap_or(crate::lane_address::ROOT_LANE_NAME);
        let address = crate::lane_address::address_from_lane_token(repo, token);
        if ui.sidebar_state.active_lane_address.as_deref() != Some(address.as_str()) {
            mark_lane_canvas_unread(&address, &mut ui.sidebar_state);
        }
    }
}

pub(super) fn board_mutate(
    ui: &mut UiState,
    boot: &WindowRuntime,
    method: String,
    body: serde_json::Value,
) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_command_returns_structured_unmounted_error_in_wave1() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        editor_command("fields".into(), None, None, tx);
        let reply = rx.try_recv().expect("sync reply");
        let parsed: serde_json::Value = serde_json::from_str(&reply).expect("valid json");
        assert_eq!(parsed["op"], "fields");
        assert!(parsed["error"].as_str().is_some());
    }
}
