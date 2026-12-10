use crate::event_proxy::EventLoopProxy;

use super::boot::WindowRuntime;
use super::lane_view::{
    ensure_conversation_attach, focused_session_agent, lane_is_chat, mark_lane_awaiting_input,
    resolve_repo_path_for_lane,
};
use super::state::{ChatPreviewItem, UiState};
use crate::daemon::conn::daemon_repo_request;
use crate::daemon::pollers::resolve_active_repo_path;
use crate::events::AppEvent;
use crate::lane::conversation::{ConversationCmd, spawn_conversation_session};
use crate::lane::terminal::spawn_terminal_session;

const MAX_CHAT_PREVIEW_ITEMS: usize = 120;

/// Conversation event kinds that close a turn / request user attention.
pub(crate) const TURN_CLOSING_KINDS: &[&str] =
    &["turn_completed", "error", "question", "permission_request"];

pub(super) fn osc_notification(ui: &mut UiState, lane: String) {
    mark_lane_awaiting_input(&lane, "osc:notification", &mut ui.sidebar_state);
}

fn extract_chat_preview(session: u32, event: &serde_json::Value) -> Option<ChatPreviewItem> {
    let kind = event.get("kind").and_then(|v| v.as_str()).unwrap_or("");
    let pick_text = |keys: &[&str]| -> Option<String> {
        for key in keys {
            if let Some(s) = event.get(*key).and_then(|v| v.as_str()) {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
        None
    };
    match kind {
        "user_message" | "user" => {
            pick_text(&["text", "prompt", "content"]).map(|text| ChatPreviewItem {
                session,
                role: "user".into(),
                text,
            })
        }
        "assistant_message" | "assistant_text" | "text_delta" | "message" => {
            pick_text(&["text", "delta", "content"]).map(|text| ChatPreviewItem {
                session,
                role: "assistant".into(),
                text,
            })
        }
        "tool_use" | "tool_call" => {
            let name = event
                .get("name")
                .or_else(|| event.get("tool"))
                .and_then(|v| v.as_str())
                .unwrap_or("tool");
            Some(ChatPreviewItem {
                session,
                role: "tool".into(),
                text: format!("Tool: {name}"),
            })
        }
        "error" => pick_text(&["message", "error"]).map(|text| ChatPreviewItem {
            session,
            role: "error".into(),
            text,
        }),
        "turn_completed" => Some(ChatPreviewItem {
            session,
            role: "system".into(),
            text: "Turn completed".into(),
        }),
        _ => None,
    }
}

pub(super) fn conversation_event(
    ui: &mut UiState,
    lane: String,
    event: serde_json::Value,
    session: u32,
) {
    *ui.chat_event_counts.entry(lane.clone()).or_insert(0) += 1;

    if let Some(item) = extract_chat_preview(session, &event) {
        let log = ui.chat_messages.entry(lane.clone()).or_default();
        // Coalesce consecutive streaming text deltas from the same assistant session.
        let is_delta = event.get("kind").and_then(|v| v.as_str()) == Some("text_delta");
        if is_delta
            && let Some(last) = log.last_mut()
            && last.session == session
            && last.role == "assistant"
        {
            last.text.push_str(&item.text);
        } else {
            log.push(item);
            if log.len() > MAX_CHAT_PREVIEW_ITEMS {
                let overflow = log.len() - MAX_CHAT_PREVIEW_ITEMS;
                log.drain(0..overflow);
            }
        }
    }

    if let Some(kind) = event.get("kind").and_then(|k| k.as_str())
        && TURN_CLOSING_KINDS.contains(&kind)
    {
        mark_lane_awaiting_input(&lane, &format!("gui:{kind}"), &mut ui.sidebar_state);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn conversation_submit(
    ui: &mut UiState,
    boot: &WindowRuntime,
    async_action_proxy: &EventLoopProxy<AppEvent>,
    lane: String,
    prompt: String,
    chat_session: Option<u32>,
    images: Vec<serde_json::Value>,
    request_id: String,
) {
    let session = ui
        .sessions
        .conversation_sessions
        .entry(lane.clone())
        .or_insert_with(|| {
            let repo_path = resolve_repo_path_for_lane(&ui.sidebar_state, &lane)
                .or_else(|| resolve_active_repo_path(&ui.sidebar_state))
                .unwrap_or_default();
            spawn_conversation_session(
                &boot.rt_handle,
                async_action_proxy.clone(),
                boot.daemon_conn.clone(),
                repo_path,
                lane.clone(),
            )
        });
    let (reply, result) = tokio::sync::oneshot::channel();
    let proxy = async_action_proxy.clone();
    let client_user_message_id = request_id.clone();
    boot.rt_handle.spawn(async move {
        let event = crate::conversation_submission::await_submit_result(&request_id, result).await;
        let _ = proxy.send_event(AppEvent::ConversationEvent {
            lane,
            session: chat_session.unwrap_or(1),
            event,
        });
    });
    let _ = session.cmd_tx.send(ConversationCmd::Submit {
        client_user_message_id,
        prompt,
        session: chat_session,
        images,
        reply,
    });
}

#[allow(clippy::too_many_arguments)]
pub(super) fn conversation_codex_input(
    ui: &UiState,
    boot: &WindowRuntime,
    proxy: &EventLoopProxy<AppEvent>,
    lane: String,
    session: u32,
    thread_id: String,
    request_id: String,
    action: serde_json::Value,
) {
    let path = resolve_repo_path_for_lane(&ui.sidebar_state, &lane);
    let conn = boot.daemon_conn.clone();
    let proxy = proxy.clone();
    boot.rt_handle.spawn(async move {
        let result = match path {
            Some(path) => daemon_repo_request(
                &conn,
                &path,
                "conversation_codex_input",
                serde_json::json!({"lane":lane,"session":session,"thread_id":thread_id,"action":action}),
            )
            .await
            .map(|_| ()),
            None => Err("対象の作業場所が見つかりません。入力は送信されていません。".into()),
        };
        let _ = proxy.send_event(AppEvent::ConversationEvent {
            lane,
            session,
            event: serde_json::json!({"kind":"codex_queue","queue":null,"request_id":request_id,"error":result.err()}),
        });
    });
}

#[allow(clippy::too_many_arguments)]
pub(super) fn conversation_respond(
    ui: &mut UiState,
    boot: &WindowRuntime,
    async_action_proxy: &EventLoopProxy<AppEvent>,
    lane: String,
    request_id: String,
    answers: Option<serde_json::Value>,
    behavior: Option<String>,
    message: Option<String>,
    chat_session: Option<u32>,
) {
    if request_id.starts_with("codex:") {
        let Some(chat_session) = chat_session else {
            return;
        };
        let path = resolve_repo_path_for_lane(&ui.sidebar_state, &lane);
        let conn = boot.daemon_conn.clone();
        let proxy = async_action_proxy.clone();
        boot.rt_handle.spawn(async move {
            let result = if let Some(path) = path {
                let payload = serde_json::json!({"lane":lane,"session":chat_session,"request_id":request_id,
                    "answers":answers,"behavior":behavior,"message":message});
                match tokio::time::timeout(
                    std::time::Duration::from_secs(15),
                    daemon_repo_request(&conn, &path, "conversation_respond", payload),
                )
                .await
                {
                    Ok(result) => result.map(|_| ()),
                    Err(_) => Err(
                        "回答送信の結果を確認できません。再接続して要求の状態を確認してください。"
                            .into(),
                    ),
                }
            } else {
                Err("対象の作業場所が見つかりません".into())
            };
            let _ = proxy.send_event(AppEvent::ConversationEvent {
                lane,
                session: chat_session,
                event: serde_json::json!({"kind":"codex_interaction_result","request_id":request_id,"error":result.err()}),
            });
        });
        return;
    }
    let session = ui
        .sessions
        .conversation_sessions
        .entry(lane.clone())
        .or_insert_with(|| {
            let repo_path = resolve_active_repo_path(&ui.sidebar_state).unwrap_or_default();
            spawn_conversation_session(
                &boot.rt_handle,
                async_action_proxy.clone(),
                boot.daemon_conn.clone(),
                repo_path,
                lane.clone(),
            )
        });
    let _ = session.cmd_tx.send(ConversationCmd::Respond {
        request_id,
        answers,
        behavior,
        message,
        session: chat_session,
    });
}

pub(super) fn conversation_interrupt(ui: &mut UiState, lane: String, chat_session: Option<u32>) {
    if let Some(session) = ui.sessions.conversation_sessions.get(&lane) {
        let _ = session.cmd_tx.send(ConversationCmd::Interrupt {
            session: chat_session,
        });
    } else {
        tracing::warn!("conversation:interrupt — session 未起動 (lane={lane})。表示だけ下ろす");
        conversation_event(
            ui,
            lane,
            crate::lane::conversation::interrupt_undelivered_event(
                "この lane の会話を購読していません",
            ),
            chat_session.unwrap_or(1),
        );
    }
}

pub(super) fn conversation_set_permission_mode(
    ui: &mut UiState,
    lane: String,
    mode: String,
    chat_session: Option<u32>,
) {
    if let Some(session) = ui.sessions.conversation_sessions.get(&lane) {
        let _ = session.cmd_tx.send(ConversationCmd::SetPermissionMode {
            mode,
            session: chat_session,
        });
    } else {
        tracing::warn!("conversation:set_permission_mode skip — session 未起動 (lane={lane})");
    }
}

pub(super) fn session_set_mode(
    ui: &mut UiState,
    boot: &WindowRuntime,
    async_action_proxy: &EventLoopProxy<AppEvent>,
    lane: String,
    session: u32,
    mode: String,
) {
    let Some(path) = resolve_repo_path_for_lane(&ui.sidebar_state, &lane) else {
        tracing::warn!("session:set_mode skip — lane の repo 解決失敗 (lane={lane})");
        return;
    };
    let proxy = async_action_proxy.clone();
    let (lane_for_ev, mode_for_ev) = (lane.clone(), mode.clone());
    let conn = boot.daemon_conn.clone();
    boot.rt_handle.spawn(async move {
        match daemon_repo_request(
            &conn,
            &path,
            "session_set_mode",
            serde_json::json!({ "lane": lane, "session": session, "mode": mode }),
        )
        .await
        {
            Ok(_) => {
                tracing::info!(
                    "session_set_mode ok: lane={lane_for_ev} session={session} mode={mode_for_ev}"
                );
                let _ = proxy.send_event(AppEvent::SessionModeApplied {
                    lane: lane_for_ev,
                    session,
                    mode: mode_for_ev,
                });
            }
            Err(e) => {
                tracing::warn!("session_set_mode 失敗 (lane={lane_for_ev} session={session}): {e}")
            }
        }
    });
}

pub(super) fn session_mode_applied(
    ui: &mut UiState,
    boot: &WindowRuntime,
    async_action_proxy: &EventLoopProxy<AppEvent>,
    lane: String,
    session: u32,
    mode: String,
) {
    let is_tui = mode == "tui";
    for lanes in ui.sidebar_state.lanes_by_repo.values_mut() {
        if let Some(l) = lanes.iter_mut().find(|l| l.address.key() == lane)
            && let Some(reg) = l.sessions.as_mut()
            && let Some(e) = reg.sessions.iter_mut().find(|s| s.key == session)
        {
            e.mode = mode.clone();
        }
    }
    if is_tui {
        match resolve_repo_path_for_lane(&ui.sidebar_state, &lane) {
            Some(path) => {
                ui.sessions
                    .terminal_sessions
                    .entry(lane.clone())
                    .or_insert_with(|| {
                        spawn_terminal_session(
                            &boot.rt_handle,
                            async_action_proxy.clone(),
                            boot.daemon_conn.clone(),
                            path,
                            lane.clone(),
                        )
                    });
            }
            None => tracing::warn!(
                "session:mode_applied — lane の repo 解決失敗、terminal session を張れず (lane={lane})"
            ),
        }
    } else {
        ensure_conversation_attach(
            &lane,
            &ui.sidebar_state,
            &mut ui.sessions.conversation_sessions,
            &boot.rt_handle,
            async_action_proxy,
            &boot.daemon_conn,
        );
        if let Some(path) = resolve_repo_path_for_lane(&ui.sidebar_state, &lane) {
            let lane_for_log = lane.clone();
            let conn = boot.daemon_conn.clone();
            boot.rt_handle.spawn(async move {
                if let Err(e) = daemon_repo_request(
                    &conn,
                    &path,
                    "conversation_demand_start",
                    serde_json::json!({ "lane": lane_for_log, "session": session }),
                )
                .await
                {
                    tracing::warn!(
                        "conversation_demand_start（mode 切替後）失敗 (session={session}): {e}"
                    );
                }
            });
        }
    }
}

pub(super) fn console_new_session(
    ui: &mut UiState,
    boot: &WindowRuntime,
    lane: String,
    engine: Option<String>,
    mode: Option<String>,
) {
    let Some(path) = resolve_repo_path_for_lane(&ui.sidebar_state, &lane) else {
        tracing::warn!("console:new_session skip — lane の repo 解決失敗 (lane={lane})");
        return;
    };
    let want_chat = match mode.as_deref() {
        Some("gui") => true,
        Some("tui") => false,
        _ => lane_is_chat(&ui.sidebar_state, &lane),
    };
    if want_chat {
        let conn = boot.daemon_conn.clone();
        boot.rt_handle.spawn(async move {
            let agent = match engine {
                Some(e) => Some(e),
                None => match daemon_repo_request(
                    &conn,
                    &path,
                    "conversation_session_list",
                    serde_json::json!({ "lane": &lane }),
                )
                .await
                {
                    Ok(payload) => focused_session_agent(&payload),
                    Err(e) => {
                        tracing::warn!(
                            "conversation_session_list（new_session 前）失敗 (lane={lane}): {e}"
                        );
                        None
                    }
                },
            };
            let mut create = serde_json::json!({ "lane": &lane, "focus": true });
            if let Some(s) = &agent {
                create["agent"] = serde_json::Value::String(s.clone());
            }
            if let Err(e) =
                daemon_repo_request(&conn, &path, "conversation_session_create", create).await
            {
                tracing::warn!("console:new_session（chat）session_create 失敗 (lane={lane}): {e}");
                return;
            }
            tracing::info!("console:new_session ok（chat, new draft）: lane={lane}");
            if let Err(e) = daemon_repo_request(
                &conn,
                &path,
                "conversation_demand_start",
                serde_json::json!({ "lane": &lane }),
            )
            .await
            {
                tracing::warn!(
                    "conversation_demand_start（new_session 後）失敗 (lane={lane}): {e}"
                );
            }
        });
    } else {
        let conn = boot.daemon_conn.clone();
        boot.rt_handle.spawn(async move {
            let mut payload = serde_json::json!({ "lane": &lane });
            if let Some(e) = &engine {
                payload["agent"] = serde_json::Value::String(e.clone());
            }
            match daemon_repo_request(&conn, &path, "lane_slot_new", payload).await {
                Ok(res) => {
                    let session = res.get("session").and_then(serde_json::Value::as_u64);
                    tracing::info!(
                        "console:new_session ok（tui, new slot）: lane={lane} session={session:?}"
                    );
                }
                Err(e) => tracing::warn!("console:new_session 失敗 (lane={lane}): {e}"),
            }
        });
    }
}

pub(super) fn console_switch_root(
    ui: &mut UiState,
    boot: &WindowRuntime,
    lane: String,
    session: u64,
) {
    let Some(path) = resolve_repo_path_for_lane(&ui.sidebar_state, &lane) else {
        tracing::warn!("console:switch_root skip — lane の repo 解決失敗 (lane={lane})");
        return;
    };
    let conn = boot.daemon_conn.clone();
    boot.rt_handle.spawn(async move {
        let payload = serde_json::json!({ "lane": &lane, "session": session });
        match daemon_repo_request(&conn, &path, "conversation_session_switch_root", payload).await {
            Ok(_) => {
                tracing::info!("console:switch_root ok: lane={lane} session={session}");
                if let Err(e) = daemon_repo_request(
                    &conn,
                    &path,
                    "conversation_demand_start",
                    serde_json::json!({ "lane": &lane }),
                )
                .await
                {
                    tracing::warn!(
                        "conversation_demand_start（switch_root 後）失敗 (lane={lane}): {e}"
                    );
                }
            }
            Err(e) => {
                tracing::warn!("console:switch_root 失敗 (lane={lane} session={session}): {e}")
            }
        }
    });
}

pub(super) fn conversation_set_settings(
    ui: &mut UiState,
    boot: &WindowRuntime,
    proxy: &EventLoopProxy<AppEvent>,
    lane: String,
    session: u64,
    settings: serde_json::Value,
    request_id: Option<String>,
) {
    let Ok(session) = u32::try_from(session) else {
        return;
    };
    let Some(path) = resolve_repo_path_for_lane(&ui.sidebar_state, &lane) else {
        tracing::warn!("conversation:set_settings skip — lane の repo 解決失敗 (lane={lane})");
        if let Some(request_id) = request_id {
            let _ = proxy.send_event(AppEvent::ConversationEvent {
                lane,
                session,
                event: serde_json::json!({"kind":"codex_config", "config":null, "request_id":request_id, "error":"対象の作業場所が見つかりません"}),
            });
        }
        return;
    };
    let conn = boot.daemon_conn.clone();
    let proxy = proxy.clone();
    boot.rt_handle.spawn(async move {
        let payload = serde_json::json!({ "lane": &lane, "session": session, "settings": settings });
        let result = daemon_repo_request(&conn, &path, "conversation_set_settings", payload).await;
        if let Some(request_id) = request_id {
            let (config, error) = match result {
                Ok(value) => (value.get("codex_config").cloned(), None),
                Err(error) => (None, Some(error)),
            };
            let _ = proxy.send_event(AppEvent::ConversationEvent {
                lane,
                session,
                event: serde_json::json!({"kind":"codex_config", "config":config, "request_id":request_id, "error":error}),
            });
        } else if let Err(error) = result {
            tracing::warn!("conversation:set_settings 失敗 (lane={lane} session={session}): {error}");
        }
    });
}

pub(super) fn conversation_demand_start(ui: &mut UiState, boot: &WindowRuntime, lane: String) {
    let Some(path) = resolve_repo_path_for_lane(&ui.sidebar_state, &lane) else {
        tracing::warn!("conversation:demand_start skip — lane の repo 解決失敗 (lane={lane})");
        return;
    };
    let conn = boot.daemon_conn.clone();
    boot.rt_handle.spawn(async move {
        if let Err(e) = daemon_repo_request(
            &conn,
            &path,
            "conversation_demand_start",
            serde_json::json!({ "lane": &lane }),
        )
        .await
        {
            tracing::warn!("conversation_demand_start 失敗 (lane={lane}): {e}");
        }
    });
}

pub(super) fn conversation_session_focus(
    ui: &mut UiState,
    boot: &WindowRuntime,
    lane: String,
    session: u32,
) {
    let Some(path) = resolve_repo_path_for_lane(&ui.sidebar_state, &lane) else {
        tracing::warn!("conversation:session_focus skip — lane の repo 解決失敗 (lane={lane})");
        return;
    };
    // Optimistically update local focused session key for snappy tab feedback.
    for lanes in ui.sidebar_state.lanes_by_repo.values_mut() {
        if let Some(l) = lanes.iter_mut().find(|l| l.address.key() == lane)
            && let Some(reg) = l.sessions.as_mut()
        {
            reg.focused = session;
        }
    }
    let conn = boot.daemon_conn.clone();
    boot.rt_handle.spawn(async move {
        if let Err(e) = daemon_repo_request(
            &conn,
            &path,
            "conversation_session_focus",
            serde_json::json!({ "lane": &lane, "session": session }),
        )
        .await
        {
            tracing::warn!("conversation_session_focus 失敗 (lane={lane} session={session}): {e}");
            return;
        }
        if let Err(e) = daemon_repo_request(
            &conn,
            &path,
            "conversation_demand_start",
            serde_json::json!({ "lane": &lane }),
        )
        .await
        {
            tracing::warn!("conversation_demand_start（focus 後）失敗 (lane={lane}): {e}");
        }
    });
}

pub(super) fn conversation_session_remove(
    ui: &mut UiState,
    boot: &WindowRuntime,
    lane: String,
    session: u32,
) {
    let Some(path) = resolve_repo_path_for_lane(&ui.sidebar_state, &lane) else {
        ui.last_error = Some(format!(
            "{lane} #{session}: 終了できませんでした（Lane が見つかりません）"
        ));
        return;
    };
    let conn = boot.daemon_conn.clone();
    let proxy = boot.proxy.clone();
    boot.rt_handle.spawn(async move {
        if let Err(e) = daemon_repo_request(
            &conn,
            &path,
            "conversation_session_remove",
            serde_json::json!({ "lane": &lane, "session": session }),
        )
        .await
        {
            let _ = proxy.send_event(AppEvent::ReposError(format!(
                "{lane} #{session}: 終了できませんでした: {e}"
            )));
            return;
        }
        if let Err(e) = daemon_repo_request(
            &conn,
            &path,
            "conversation_demand_start",
            serde_json::json!({ "lane": &lane }),
        )
        .await
        {
            tracing::warn!("conversation_demand_start（remove 後）失敗 (lane={lane}): {e}");
        }
    });
}

pub(super) fn agents_fetch(
    ui: &mut UiState,
    boot: &WindowRuntime,
    async_action_proxy: &EventLoopProxy<AppEvent>,
    lane: String,
    req: Option<String>,
) {
    let Some(path) = resolve_repo_path_for_lane(&ui.sidebar_state, &lane) else {
        tracing::warn!("conversation:agents_fetch skip — lane の repo 解決失敗 (lane={lane})");
        return;
    };
    let proxy = async_action_proxy.clone();
    let conn = boot.daemon_conn.clone();
    boot.rt_handle.spawn(async move {
        match daemon_repo_request(&conn, &path, "agents_list", serde_json::json!({})).await {
            Ok(payload) => {
                let _ = proxy.send_event(AppEvent::Agents { lane, payload, req });
            }
            Err(e) => {
                tracing::warn!("conversation:agents_fetch の agents_list 失敗 (lane={lane}): {e}")
            }
        }
    });
}

pub(super) fn agents(lane: String, payload: serde_json::Value, req: Option<String>) {
    tracing::debug!("AppEvent::Agents lane={lane} req={req:?} payload={payload}");
}

pub(super) fn agents_result(
    ui: &mut UiState,
    repo_path: String,
    agents: Vec<crate::daemon_wire::AgentInfo>,
    error: Option<String>,
) {
    if let Some(err) = error {
        ui.last_error = Some(err);
    }
    ui.last_agents_by_repo.insert(repo_path, agents);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::persist::Persist;
    use crate::session_state::SessionState;
    use crate::settings::Settings;

    fn test_ui() -> UiState {
        UiState::new(
            Settings::default(),
            Persist::from_session(SessionState::default()),
            false,
            None,
        )
    }

    #[test]
    fn conversation_event_coalesces_text_deltas_and_caps_history() {
        let mut ui = test_ui();
        let lane = "vp/lane/lead".to_string();

        conversation_event(
            &mut ui,
            lane.clone(),
            serde_json::json!({"kind": "user_message", "text": "hello"}),
            1,
        );
        conversation_event(
            &mut ui,
            lane.clone(),
            serde_json::json!({"kind": "text_delta", "delta": "foo"}),
            1,
        );
        conversation_event(
            &mut ui,
            lane.clone(),
            serde_json::json!({"kind": "text_delta", "delta": "bar"}),
            1,
        );
        assert_eq!(ui.chat_event_counts.get(&lane), Some(&3));
        let log = ui.chat_messages.get(&lane).expect("chat log");
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].role, "user");
        assert_eq!(log[0].text, "hello");
        assert_eq!(log[1].role, "assistant");
        assert_eq!(log[1].text, "foobar");

        for i in 0..(MAX_CHAT_PREVIEW_ITEMS + 25) {
            conversation_event(
                &mut ui,
                lane.clone(),
                serde_json::json!({"kind": "tool_use", "name": format!("tool-{i}")}),
                1,
            );
        }
        assert_eq!(ui.chat_messages[&lane].len(), MAX_CHAT_PREVIEW_ITEMS);
        assert!(
            ui.chat_messages[&lane]
                .last()
                .unwrap()
                .text
                .contains(&format!("tool-{}", MAX_CHAT_PREVIEW_ITEMS + 24))
        );
    }

    #[test]
    fn turn_closing_event_marks_inactive_lane_awaiting_input() {
        let mut ui = test_ui();
        ui.sidebar_state.active_lane_address = Some("vp/lane/other".into());
        conversation_event(
            &mut ui,
            "vp/lane/lead".into(),
            serde_json::json!({"kind": "turn_completed"}),
            1,
        );
        assert_eq!(
            ui.sidebar_state.awaiting_input.get("vp/lane/lead"),
            Some(&true)
        );
    }
}
