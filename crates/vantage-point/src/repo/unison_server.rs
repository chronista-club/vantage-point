//! daemon の repo-proxy から単一 stream で逐次呼ばれる。arm の中で spawn しない。

use std::sync::Arc;

use super::board;
use super::claude_control_ops;
use super::conversation_ops;
use super::conversation_replay;
use super::editor_bridge;
use super::lane;
use super::state::RepoState;
use super::terminal_ops;
use super::wire_relay;
use crate::protocol::RepoMessage;

/// TCP（HTTP）と UDP（QUIC）は OS のポート名前空間が独立なので同一ポートで共存できる。
pub const QUIC_PORT_OFFSET: u16 = 0;

fn handle_process_message(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let msg: RepoMessage = serde_json::from_value(payload.clone())
        .map_err(|e| format!("Invalid RepoMessage: {}", e))?;

    state.hub.broadcast(msg);

    Ok(serde_json::json!({"status": "ok"}))
}

/// 型不正・0 は Err（黙って既定に落とすと別の会話に誤配送する）。
/// `None` の解決先は経路で違う: chat 系 = focused、slot 系 = root、`lane_session_changed` = 不明として運ぶ。
pub(crate) fn payload_session_key(
    ctx: &str,
    payload: &serde_json::Value,
) -> Result<Option<crate::lane::session_registry::SessionKey>, String> {
    match payload.get("session") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(v) => {
            let n = v
                .as_u64()
                .filter(|n| (1..=u64::from(u32::MAX)).contains(n))
                .ok_or_else(|| format!("{ctx}: session が不正（1 以上の整数）: {v}"))?;
            Ok(Some(n as u32))
        }
    }
}

/// ペイロード本文を serialize せずに概算バイト数を見積もる（HTML/Markdown 全文ダンプ禁止用）。
fn json_approx_bytes(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::Null => 4,
        serde_json::Value::Bool(b) => {
            if *b {
                4
            } else {
                5
            }
        }
        serde_json::Value::Number(n) => n.to_string().len(),
        serde_json::Value::String(s) => s.len() + 2,
        serde_json::Value::Array(items) => {
            2 + items
                .iter()
                .map(|v| json_approx_bytes(v) + 1)
                .sum::<usize>()
        }
        serde_json::Value::Object(map) => {
            2 + map
                .iter()
                .map(|(k, v)| k.len() + 4 + json_approx_bytes(v))
                .sum::<usize>()
        }
    }
}

fn is_high_freq_rpc(method: &str) -> bool {
    matches!(
        method,
        "wire_unread_count"
            | "wire_latest_msg"
            | "wire_needs_user_pending"
            | "lanes_list"
            | "terminal_write"
            | "terminal_resize"
    )
}

fn summarize_rpc_error(err: &str) -> String {
    const MAX_CHARS: usize = 240;
    let masked = crate::observation::mask_known_secrets(err);
    let flat: String = masked
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    if flat.chars().count() > MAX_CHARS {
        format!("{}…", flat.chars().take(MAX_CHARS).collect::<String>())
    } else {
        flat
    }
}

pub(crate) async fn dispatch_repo_method(
    state: &Arc<RepoState>,
    method: &str,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let started = std::time::Instant::now();
    let repo = state.repo_name.clone();
    let lane = payload
        .get("lane")
        .or_else(|| payload.get("address"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let session = payload
        .get("session")
        .and_then(|v| v.as_u64())
        .filter(|n| *n >= 1);
    let bytes = json_approx_bytes(&payload);

    let result = dispatch_repo_method_inner(state, method, payload).await;
    let elapsed_ms = started.elapsed().as_millis() as u64;

    match &result {
        Ok(_) if is_high_freq_rpc(method) => match (lane.as_deref(), session) {
            (Some(l), Some(s)) => tracing::debug!(
                target: "vantage_point::rpc",
                repo = %repo, lane = %l, session = s, bytes, elapsed_ms,
                "rpc process.{method} ok"
            ),
            (Some(l), None) => tracing::debug!(
                target: "vantage_point::rpc",
                repo = %repo, lane = %l, bytes, elapsed_ms,
                "rpc process.{method} ok"
            ),
            (None, Some(s)) => tracing::debug!(
                target: "vantage_point::rpc",
                repo = %repo, session = s, bytes, elapsed_ms,
                "rpc process.{method} ok"
            ),
            (None, None) => tracing::debug!(
                target: "vantage_point::rpc",
                repo = %repo, bytes, elapsed_ms,
                "rpc process.{method} ok"
            ),
        },
        Ok(_) => match (lane.as_deref(), session) {
            (Some(l), Some(s)) => tracing::info!(
                target: "vantage_point::rpc",
                repo = %repo, lane = %l, session = s, bytes, elapsed_ms,
                "rpc process.{method} ok"
            ),
            (Some(l), None) => tracing::info!(
                target: "vantage_point::rpc",
                repo = %repo, lane = %l, bytes, elapsed_ms,
                "rpc process.{method} ok"
            ),
            (None, Some(s)) => tracing::info!(
                target: "vantage_point::rpc",
                repo = %repo, session = s, bytes, elapsed_ms,
                "rpc process.{method} ok"
            ),
            (None, None) => tracing::info!(
                target: "vantage_point::rpc",
                repo = %repo, bytes, elapsed_ms,
                "rpc process.{method} ok"
            ),
        },
        Err(err) => {
            let err_summary = summarize_rpc_error(err);
            match (lane.as_deref(), session) {
                (Some(l), Some(s)) => tracing::warn!(
                    target: "vantage_point::rpc",
                    repo = %repo, lane = %l, session = s, bytes, elapsed_ms, err = %err_summary,
                    "rpc process.{method} failed"
                ),
                (Some(l), None) => tracing::warn!(
                    target: "vantage_point::rpc",
                    repo = %repo, lane = %l, bytes, elapsed_ms, err = %err_summary,
                    "rpc process.{method} failed"
                ),
                (None, Some(s)) => tracing::warn!(
                    target: "vantage_point::rpc",
                    repo = %repo, session = s, bytes, elapsed_ms, err = %err_summary,
                    "rpc process.{method} failed"
                ),
                (None, None) => tracing::warn!(
                    target: "vantage_point::rpc",
                    repo = %repo, bytes, elapsed_ms, err = %err_summary,
                    "rpc process.{method} failed"
                ),
            }
        }
    }
    result
}

async fn dispatch_repo_method_inner(
    state: &Arc<RepoState>,
    method: &str,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    match method {
        "show" | "clear" => board::handle_canvas_command(state.board(), payload).await,
        "board_update" => board::handle_board_update(state.board(), payload).await,
        "read_board" => board::handle_board_read(state.board(), payload).await,
        "layout_get" | "layout_set" | "layout_history" => {
            editor_bridge::handle_editor_command(state.editor(), method, payload).await
        }
        "editor_result" => editor_bridge::handle_editor_result(state.editor(), payload).await,
        "switch_lane" => handle_process_message(state, payload),
        "terminal_demand_start" | "terminal_demand_stop" => {
            terminal_ops::handle_terminal_demand(state, payload).await
        }
        "conversation_demand_start" => {
            conversation_replay::handle_conversation_demand_start(state, payload).await
        }
        "conversation_demand_stop" => {
            conversation_replay::handle_conversation_demand_stop(state, payload).await
        }
        "terminal_write" => terminal_ops::handle_terminal_write(state, payload).await,
        "conversation_submit" => conversation_ops::handle_conversation_submit(state, payload).await,
        "conversation_codex_input" => {
            conversation_ops::handle_conversation_codex_input(state, payload).await
        }
        "conversation_nudge" => conversation_ops::handle_conversation_nudge(state, payload).await,
        "conversation_respond" => {
            conversation_ops::handle_conversation_respond(state, payload).await
        }
        "conversation_interrupt" => {
            conversation_ops::handle_conversation_interrupt(state, payload).await
        }
        "conversation_set_permission_mode" => {
            conversation_ops::handle_conversation_set_permission_mode(state, payload).await
        }
        "conversation_file_suggestions" => {
            claude_control_ops::handle_file_suggestions(state, payload).await
        }
        "conversation_commands" => claude_control_ops::handle_commands(state, payload).await,
        "conversation_mcp_status" => claude_control_ops::handle_mcp_status(state, payload).await,
        "conversation_mcp_reconnect" => {
            claude_control_ops::handle_mcp_reconnect(state, payload).await
        }
        "conversation_mcp_toggle" => claude_control_ops::handle_mcp_toggle(state, payload).await,
        "conversation_task_output" => claude_control_ops::handle_task_output(state, payload).await,
        "conversation_task_stop" => claude_control_ops::handle_task_stop(state, payload).await,
        "conversation_cancel_queued" => {
            claude_control_ops::handle_cancel_queued(state, payload).await
        }
        "conversation_rewind_files" => {
            claude_control_ops::handle_rewind_files(state, payload).await
        }
        "conversation_session_list" => {
            conversation_ops::handle_conversation_session_list(state, payload).await
        }
        "conversation_session_create" => {
            conversation_ops::handle_conversation_session_create(state, payload).await
        }
        "conversation_session_fork" => {
            conversation_ops::handle_conversation_session_fork(state, payload).await
        }
        "conversation_session_new_root" => {
            conversation_ops::handle_conversation_session_new_root(state, payload).await
        }
        "conversation_session_switch_root" => {
            conversation_ops::handle_conversation_session_switch_root(state, payload).await
        }
        "conversation_session_focus" => {
            conversation_ops::handle_conversation_session_focus(state, payload).await
        }
        "conversation_session_remove" => {
            conversation_ops::handle_conversation_session_remove(state, payload).await
        }
        "session_set_mode" => conversation_ops::handle_session_set_mode(state, payload).await,
        "session_set_title" => conversation_ops::handle_session_set_title(state, payload).await,
        "session_auto_title" => {
            super::session_title_ops::handle_session_auto_title(state, payload).await
        }
        "session_title_tick" => {
            super::session_title_ops::handle_session_title_tick(state, payload).await
        }
        "conversation_set_settings" => {
            conversation_ops::handle_conversation_set_settings(state, payload).await
        }
        "session_now" => conversation_ops::handle_session_now(state, payload).await,
        "lane_nudge" => lane::ops::handle_lane_nudge(state, payload).await,
        "lane_capture" => lane::ops::handle_lane_capture(state, payload).await,
        "lane_slots" => lane::ops::handle_lane_slots(state, payload).await,
        "lane_slot_new" => lane::ops::handle_lane_slot_new(state, payload).await,
        "terminal_resize" => terminal_ops::handle_terminal_resize(state, payload).await,
        "board_delete_item" => board::handle_board_delete_item(state.board(), payload).await,
        "board_clear" => board::handle_board_clear(state.board(), payload).await,
        "board_set_cursor" => board::handle_board_set_cursor(state.board(), payload).await,
        "board_creorize" => board::handle_board_creorize(state.board(), payload).await,
        "board_creo_push" => board::handle_board_creo_push(state.board(), payload).await,
        "board_creo_pull" => board::handle_board_creo_pull(state.board(), payload).await,
        "board_creo_url" => board::handle_board_creo_url(&payload),
        "lane_create" => lane::ops::handle_lane_create(state, payload).await,
        "lanes_list" => lane::ops::handle_lanes_list(state).await,
        "lane_delete" => lane::ops::handle_lane_delete(state, payload).await,
        "lane_restart" => lane::ops::handle_lane_restart(state, payload).await,
        "lane_session_changed" => lane::ops::handle_lane_session_changed(state, payload).await,
        "lane_origin_get" => lane::ops::handle_lane_origin_get(state).await,
        "lane_origin_set" => lane::ops::handle_lane_origin_set(state, payload).await,
        "lane_order_set" => lane::ops::handle_lane_order_set(state, payload).await,
        "agents_list" => super::agents::handle_stands_list().await,
        // 停止が即座に進むため応答が返らないこともある（best-effort）。
        "shutdown" => {
            tracing::info!("Shutdown requested via QUIC dispatch");
            state.shutdown_token.cancel();
            Ok(serde_json::json!({"status": "shutting_down"}))
        }
        "wire_send" => wire_relay::handle_wire_send(state, payload).await,
        "wire_recv" => wire_relay::handle_wire_recv(state, payload).await,
        "wire_thread" => wire_relay::handle_wire_thread(state, payload).await,
        "wire_unread_count" => wire_relay::handle_wire_unread_count(state, payload).await,
        "wire_latest_msg" => wire_relay::handle_wire_latest_msg(state, payload).await,
        "wire_needs_user_pending" => {
            wire_relay::handle_wire_needs_user_pending(state, payload).await
        }
        "wire_ack" => wire_relay::handle_wire_ack(state, payload).await,
        "delegate" => super::delegation::handle_delegate(state, payload).await,
        "complete" => super::delegation::handle_complete(state, payload).await,
        "respond" => super::delegation::handle_respond(state, payload).await,
        _ => Err(format!("不明なメソッド: process.{}", method)),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn payload_session_key_validates_additive_param() {
        use super::payload_session_key;
        assert_eq!(payload_session_key("t", &serde_json::json!({})), Ok(None));
        assert_eq!(
            payload_session_key("t", &serde_json::json!({"session": null})),
            Ok(None)
        );
        assert_eq!(
            payload_session_key("t", &serde_json::json!({"session": 2})),
            Ok(Some(2))
        );
        for bad in [
            serde_json::json!({"session": 0}),
            serde_json::json!({"session": -1}),
            serde_json::json!({"session": "2"}),
            serde_json::json!({"session": 1.5}),
        ] {
            assert!(
                payload_session_key("t", &bad).is_err(),
                "不正な session は Err: {bad}"
            );
        }
    }

    #[tokio::test]
    async fn delegation_dispatch_validates_before_proxy() {
        use super::dispatch_repo_method;
        use crate::repo::state::build_test_app_state;

        let state = build_test_app_state().await;
        assert!(
            dispatch_repo_method(
                &state,
                "delegate",
                serde_json::json!({ "task": "x", "requester": "agent@vp" }),
            )
            .await
            .is_err(),
            "delegate doer 欠落は Err"
        );
        assert!(
            dispatch_repo_method(
                &state,
                "complete",
                serde_json::json!({ "outcome": { "kind": "done", "result": "x" } }),
            )
            .await
            .is_err(),
            "complete id 欠落は Err"
        );
        assert!(
            dispatch_repo_method(
                &state,
                "complete",
                serde_json::json!({ "id": "dlg-x", "outcome": { "kind": "weird" } }),
            )
            .await
            .is_err(),
            "complete 不正 outcome は Err"
        );
        assert!(
            dispatch_repo_method(&state, "respond", serde_json::json!({ "id": "dlg-x" }))
                .await
                .is_err(),
            "respond answer 欠落は Err"
        );
    }
}
