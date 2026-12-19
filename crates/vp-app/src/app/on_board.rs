use crate::event_proxy::EventLoopProxy;

use super::boot::WindowRuntime;
use super::lane_view::{activate_lane, ensure_conversation_attach};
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
    account_board_canvas_unread(ui, &repo_path, &mut message);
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
}

/// board 系 message から lane の `canvas_unread` を計上する（data + calculation、I/O なし）。
///
/// 計上は `board_updated` だけで行う。新しい show は daemon の board が DB に追記して
/// `board_updated` だけを流す（`repo/board.rs`）。wire に乗る `show` は、repo 起動時に
/// `restore_pane_contents`（`repo/state.rs`）が retained store へ種まきした分だけで、
/// 購読・再接続のたびに replay される。その `show` は時刻を持たず lane も無い（= lead 扱い）ので、
/// `show` で数えると全 repo の lead に幽霊未読が立つ。
fn account_board_canvas_unread(ui: &mut UiState, repo_path: &str, message: &mut serde_json::Value) {
    let msg_repo = std::path::Path::new(repo_path)
        .file_name()
        .and_then(|s| s.to_str());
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
            .map(vp_paths::canonical_lane_name)
            .unwrap_or(vp_paths::ROOT_LANE_NAME)
            .to_string();
        let prev = ui
            .board_snapshots
            .get(proj)
            .and_then(|by_lane| by_lane.get(&lane_key));
        let fresh_count = fresh_new_board_item_count(prev, message, ui.boot_epoch_ms);
        ui.board_snapshots
            .entry(proj.to_string())
            .or_default()
            .insert(lane_key.clone(), message.clone());
        if fresh_count > 0 {
            let address = resolve_board_lane_address(&ui.sidebar_state, repo_path, proj, &lane_key);
            let viewing_board = ui.board_open
                && ui.viewing_lanes_section
                && ui.sidebar_state.active_lane_address.as_deref() == Some(address.as_str());
            if !viewing_board {
                let entry = ui.sidebar_state.canvas_unread.entry(address).or_insert(0);
                *entry = entry.saturating_add(fresh_count);
            }
        }
    }
}

pub(crate) fn resolve_board_mutate_repo_path(state: &crate::pane::SidebarState) -> Option<String> {
    state
        .active_lane_address
        .as_deref()
        .and_then(|addr| super::lane_view::resolve_repo_path_for_lane(state, addr))
        .or_else(|| resolve_active_repo_path(state))
}

fn resolve_board_lane_address(
    state: &crate::pane::SidebarState,
    repo_path: &str,
    proj: &str,
    lane_key: &str,
) -> String {
    let canonical = vp_paths::canonical_lane_name(lane_key);
    if let Some(lanes) = state.lanes_by_repo.get(repo_path)
        && let Some(found) = lanes
            .iter()
            .find(|l| vp_paths::canonical_lane_name(&l.address.name) == canonical)
    {
        return found.address.key();
    }
    crate::lane_address::address_from_lane_token(proj, canonical)
}

pub(super) fn board_mutate(
    ui: &mut UiState,
    boot: &WindowRuntime,
    proxy: &EventLoopProxy<AppEvent>,
    method: String,
    body: serde_json::Value,
) {
    let item_id = body
        .get("item_id")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let Some(path) = resolve_board_mutate_repo_path(&ui.sidebar_state) else {
        tracing::debug!("board mutate skip — active repo 解決失敗");
        let _ = proxy.send_event(AppEvent::BoardMutateFailed {
            method,
            item_id,
            error: "アクティブな repo が見つかりません".to_string(),
        });
        return;
    };
    let conn = boot.daemon_conn.clone();
    let proxy = proxy.clone();
    boot.rt_handle.spawn(async move {
        match daemon_repo_request(&conn, &path, &method, body).await {
            Ok(_) => {
                tracing::debug!("board mutate ({}) → Daemon OK", method);
                if item_id.is_some() {
                    let _ = proxy.send_event(AppEvent::BoardMutateDone { method, item_id });
                }
            }
            Err(e) => {
                tracing::warn!("board mutate ({}) 失敗: {}", method, e);
                let _ = proxy.send_event(AppEvent::BoardMutateFailed {
                    method,
                    item_id,
                    error: e.to_string(),
                });
            }
        }
    });
}

/// Creo Web で memory を開く。URL の起点（`VP_CREO_URL`）は daemon が正本なので daemon に引いてから開く。
pub(super) fn board_creo_open(
    ui: &mut UiState,
    boot: &WindowRuntime,
    proxy: &EventLoopProxy<AppEvent>,
    memory_id: String,
) {
    const METHOD: &str = "board_creo_url";
    let Some(path) = resolve_board_mutate_repo_path(&ui.sidebar_state) else {
        let _ = proxy.send_event(AppEvent::BoardMutateFailed {
            method: METHOD.to_string(),
            item_id: None,
            error: "アクティブな repo が見つかりません".to_string(),
        });
        return;
    };
    let conn = boot.daemon_conn.clone();
    let proxy = proxy.clone();
    boot.rt_handle.spawn(async move {
        let body = serde_json::json!({ "memory_id": memory_id });
        let opened = match daemon_repo_request(&conn, &path, METHOD, body).await {
            Ok(res) => match res.get("url").and_then(|v| v.as_str()) {
                Some(url) => {
                    webbrowser::open(url).map_err(|e| format!("ブラウザを開けません: {e}"))
                }
                None => Err("daemon の応答に URL がありません".to_string()),
            },
            Err(e) => Err(e.to_string()),
        };
        if let Err(error) = opened {
            tracing::warn!("Creo で開けませんでした: {error}");
            let _ = proxy.send_event(AppEvent::BoardMutateFailed {
                method: METHOD.to_string(),
                item_id: None,
                error,
            });
        }
    });
}

pub(super) fn board_read(
    boot: &WindowRuntime,
    proxy: &EventLoopProxy<AppEvent>,
    repo_path: String,
    lane: Option<String>,
) {
    let conn = boot.daemon_conn.clone();
    let proxy = proxy.clone();
    let req_lane = lane.clone();
    let req_repo = repo_path.clone();
    boot.rt_handle.spawn(async move {
        let body = serde_json::json!({
            "scope": "lane",
            "lane": req_lane,
        });
        match daemon_repo_request(&conn, &req_repo, "read_board", body).await {
            Ok(payload) => {
                let _ = proxy.send_event(AppEvent::BoardReadResult {
                    repo_path: req_repo,
                    lane: req_lane,
                    payload,
                });
            }
            Err(e) => tracing::debug!("read_board 失敗: repo={req_repo} err={e}"),
        }
    });
}

pub(super) fn board_read_result(
    ui: &mut UiState,
    repo_path: String,
    lane: Option<String>,
    payload: serde_json::Value,
) {
    let Some(proj) = std::path::Path::new(&repo_path)
        .file_name()
        .and_then(|s| s.to_str())
    else {
        return;
    };
    let lane_key = lane
        .as_deref()
        .map(vp_paths::canonical_lane_name)
        .unwrap_or(vp_paths::ROOT_LANE_NAME)
        .to_string();
    let snapshot = serde_json::json!({
        "type": "board_updated",
        "scope": "lane",
        "repo": proj,
        "lane": lane,
        "items": payload.get("items").cloned().unwrap_or_else(|| serde_json::json!([])),
        "cursor": payload.get("cursor").cloned().unwrap_or(serde_json::Value::Null),
    });
    ui.board_snapshots
        .entry(proj.to_string())
        .or_default()
        .insert(lane_key, snapshot);
}

fn fresh_new_board_item_count(
    prev: Option<&serde_json::Value>,
    next: &serde_json::Value,
    boot_epoch_ms: i64,
) -> u32 {
    let prev_ids: std::collections::HashSet<&str> = prev
        .and_then(|v| v.get("items"))
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|it| it.get("id").and_then(|s| s.as_str()))
        .collect();
    let Some(items) = next.get("items").and_then(|v| v.as_array()) else {
        return 0;
    };
    let mut count = 0u32;
    for item in items {
        let Some(id) = item.get("id").and_then(|s| s.as_str()) else {
            continue;
        };
        if prev_ids.contains(id) {
            continue;
        }
        let created_ms = item
            .get("createdAt")
            .or_else(|| item.get("created_at"))
            .and_then(|v| v.as_str())
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.timestamp_millis());
        if created_ms.is_some_and(|ts| ts >= boot_epoch_ms) {
            count = count.saturating_add(1);
        }
    }
    count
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

    #[test]
    fn fresh_new_board_item_count_ignores_pre_boot_replay_and_counts_new_arrivals() {
        let boot_ms = chrono::DateTime::parse_from_rfc3339("2026-12-10T10:00:00Z")
            .unwrap()
            .timestamp_millis();
        let replay = serde_json::json!({
            "items": [
                {"id": "old", "createdAt": "2026-12-10T09:50:00Z"}
            ]
        });
        assert_eq!(fresh_new_board_item_count(None, &replay, boot_ms), 0);

        let updated = serde_json::json!({
            "items": [
                {"id": "old", "createdAt": "2026-12-10T09:50:00Z"},
                {"id": "new1", "createdAt": "2026-12-10T10:01:00Z"}
            ]
        });
        assert_eq!(
            fresh_new_board_item_count(Some(&replay), &updated, boot_ms),
            1
        );
        assert_eq!(
            fresh_new_board_item_count(Some(&updated), &updated, boot_ms),
            0
        );
    }

    #[test]
    fn resolve_board_mutate_repo_path_supports_world_lanes_absent_from_processes() {
        let mut state = crate::pane::SidebarState::default();
        let world_lane: crate::daemon_wire::LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "world", "name": "lead", "key": "world/lane/lead"},
            "cwd": "/tmp/world"
        }))
        .unwrap();
        state
            .lanes_by_repo
            .insert("/tmp/world".into(), vec![world_lane]);
        state.active_lane_address = Some("world/lane/lead".into());
        assert_eq!(
            resolve_board_mutate_repo_path(&state).as_deref(),
            Some("/tmp/world")
        );
    }

    #[test]
    fn resolve_board_lane_address_prefers_lanes_by_repo_for_renamed_repos() {
        let mut state = crate::pane::SidebarState::default();
        let renamed: crate::daemon_wire::LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "custom-alias", "name": "feat", "key": "custom-alias/lane/feat"},
            "cwd": "/repos/orig-dir/.vp/lanes/feat"
        }))
        .unwrap();
        state
            .lanes_by_repo
            .insert("/repos/orig-dir".into(), vec![renamed]);
        assert_eq!(
            resolve_board_lane_address(&state, "/repos/orig-dir", "orig-dir", "feat"),
            "custom-alias/lane/feat"
        );
    }

    fn board_test_ui(boot_rfc3339: &str) -> UiState {
        let mut ui = UiState::new(
            crate::settings::Settings::default(),
            crate::app::persist::Persist::from_session(
                crate::session_state::SessionState::default(),
            ),
            false,
            None,
        );
        ui.boot_epoch_ms = chrono::DateTime::parse_from_rfc3339(boot_rfc3339)
            .unwrap()
            .timestamp_millis();
        // 別 lane を見ている状態（= lead の未読は計上対象）
        ui.sidebar_state.active_lane_address = Some("other/lane/lead".into());
        ui
    }

    fn lead_unread(ui: &UiState) -> u32 {
        ui.sidebar_state
            .canvas_unread
            .get("vp/lane/lead")
            .copied()
            .unwrap_or(0)
    }

    fn show_msg() -> serde_json::Value {
        // restore_pane_contents が retained に種まきする Show の形: lane=None は wire から省かれ、時刻も無い
        serde_json::json!({"type": "show", "pane_id": "p1", "content": {"markdown": "x"}})
    }

    fn board_updated_msg(items: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"type": "board_updated", "scope": "lane", "items": items})
    }

    #[test]
    fn retained_replay_before_boot_leaves_canvas_unread_zero() {
        let mut ui = board_test_ui("2026-12-10T10:00:00Z");
        let mut updated = board_updated_msg(serde_json::json!([
            {"id": "p1", "createdAt": "2026-12-10T09:00:00Z"}
        ]));
        account_board_canvas_unread(&mut ui, "/repos/vp", &mut updated);
        let mut show = show_msg();
        account_board_canvas_unread(&mut ui, "/repos/vp", &mut show);
        assert_eq!(lead_unread(&ui), 0);
    }

    #[test]
    fn fresh_board_item_counts_once_even_when_retained_show_replays() {
        let mut ui = board_test_ui("2026-12-10T10:00:00Z");
        let mut updated = board_updated_msg(serde_json::json!([
            {"id": "p1", "createdAt": "2026-12-10T10:05:00Z"}
        ]));
        account_board_canvas_unread(&mut ui, "/repos/vp", &mut updated);
        // GUI の再接続で retained の Show が replay されても増えない
        let mut show = show_msg();
        account_board_canvas_unread(&mut ui, "/repos/vp", &mut show);
        assert_eq!(lead_unread(&ui), 1);
    }

    #[test]
    fn update_of_existing_item_does_not_increase_unread() {
        let mut ui = board_test_ui("2026-12-10T10:00:00Z");
        let items = serde_json::json!([{"id": "p1", "createdAt": "2026-12-10T10:05:00Z"}]);
        let mut first = board_updated_msg(items.clone());
        account_board_canvas_unread(&mut ui, "/repos/vp", &mut first);
        assert_eq!(lead_unread(&ui), 1);
        // 同じ item を含む board_updated の再送（再購読の snapshot など）と retained Show の replay
        let mut again = board_updated_msg(items);
        account_board_canvas_unread(&mut ui, "/repos/vp", &mut again);
        let mut show = show_msg();
        account_board_canvas_unread(&mut ui, "/repos/vp", &mut show);
        assert_eq!(lead_unread(&ui), 1);
    }
}
