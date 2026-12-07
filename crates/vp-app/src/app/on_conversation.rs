use crate::event_proxy::EventLoopProxy;

use super::boot::Boot;
use super::lane_view::{
    ensure_conversation_attach, focused_session_agent, lane_is_chat, mark_lane_awaiting_input,
    resolve_repo_path_for_lane, root_session_of,
};
use super::state::UiState;
use crate::daemon::conn::daemon_repo_request;
use crate::daemon::pollers::resolve_active_repo_path;
use crate::events::AppEvent;
use crate::lane::conversation::{ConversationCmd, spawn_conversation_session};
use crate::lane::terminal::spawn_terminal_session;
use crate::webview::push_main;
use crate::webview::push_sidebar::{self, push_sidebar_state};

pub(super) fn osc_notification(ui: &mut UiState, boot: &Boot, lane: String) {
    mark_lane_awaiting_input(
        &lane,
        "osc:notification",
        &mut ui.sidebar_state,
        &boot.webview,
    );
}

pub(super) fn conversation_event(
    ui: &mut UiState,
    boot: &Boot,
    lane: String,
    event: serde_json::Value,
    session: u32,
) {
    push_main::console_event(&boot.webview, &lane, event.clone(), session);
    if let Some(kind) = event.get("kind").and_then(|k| k.as_str())
        && (kind == "turn_completed"
            || kind == "error"
            || kind == "question"
            || kind == "permission_request")
    {
        mark_lane_awaiting_input(
            &lane,
            &format!("gui:{kind}"),
            &mut ui.sidebar_state,
            &boot.webview,
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn conversation_submit(
    ui: &mut UiState,
    boot: &Boot,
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
            let repo_path = resolve_active_repo_path(&ui.sidebar_state).unwrap_or_default();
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
    boot: &Boot,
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
            Some(path) => daemon_repo_request(&conn, &path, "conversation_codex_input",
                serde_json::json!({"lane":lane,"session":session,"thread_id":thread_id,"action":action})).await.map(|_| ()),
            None => Err("対象の作業場所が見つかりません。入力は送信されていません。".into()),
        };
        let _ = proxy.send_event(AppEvent::ConversationEvent {
            lane, session,
            event: serde_json::json!({"kind":"codex_queue","queue":null,"request_id":request_id,"error":result.err()}),
        });
    });
}

#[allow(clippy::too_many_arguments)]
pub(super) fn conversation_respond(
    ui: &mut UiState,
    boot: &Boot,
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
                match tokio::time::timeout(std::time::Duration::from_secs(15), daemon_repo_request(&conn, &path, "conversation_respond", payload)).await {
                    Ok(result) => result.map(|_| ()),
                    Err(_) => Err("回答送信の結果を確認できません。再接続して要求の状態を確認してください。".into()),
                }
            } else { Err("対象の作業場所が見つかりません".into()) };
            let _ = proxy.send_event(AppEvent::ConversationEvent {
                lane, session: chat_session,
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

/// session が無くても lazy spawn しない（購読を張ると demand が engine を起こす）。
/// 送れない時は理由を出して応答中表示を下ろす（残すと停止も次の発話も効かない）。
pub(super) fn conversation_interrupt(
    ui: &mut UiState,
    boot: &Boot,
    lane: String,
    chat_session: Option<u32>,
) {
    if let Some(session) = ui.sessions.conversation_sessions.get(&lane) {
        let _ = session.cmd_tx.send(ConversationCmd::Interrupt {
            session: chat_session,
        });
    } else {
        tracing::warn!("conversation:interrupt — session 未起動 (lane={lane})。表示だけ下ろす");
        conversation_event(
            ui,
            boot,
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
    _boot: &Boot,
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
    boot: &Boot,
    async_action_proxy: &EventLoopProxy<AppEvent>,
    lane: String,
    session: u32,
    mode: String,
) {
    // repo は対象 lane 自身から逆引きする。応答待ちの間に active lane が変わり得るので resolve_active_repo_path は使わない。
    let Some(path) = resolve_repo_path_for_lane(&ui.sidebar_state, &lane) else {
        tracing::warn!("session:set_mode skip — lane の repo 解決失敗 (lane={lane})");
        return;
    };
    let proxy = async_action_proxy.clone();
    let (lane_for_js, mode_for_js) = (lane.clone(), mode.clone());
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
                    "session_set_mode ok: lane={lane_for_js} session={session} mode={mode_for_js}"
                );
                let _ = proxy.send_event(AppEvent::SessionModeApplied {
                    lane: lane_for_js,
                    session,
                    mode: mode_for_js,
                });
            }
            Err(e) => {
                tracing::warn!("session_set_mode 失敗 (lane={lane_for_js} session={session}): {e}")
            }
        }
    });
}

/// replay はここでは撃たない。新しい pane が購読を張ってから demand を撃つ（購読前 replay は非 retained topic で落ちる）。
pub(super) fn session_mode_applied(
    ui: &mut UiState,
    boot: &Boot,
    async_action_proxy: &EventLoopProxy<AppEvent>,
    lane: String,
    session: u32,
    mode: String,
) {
    let is_tui = mode == "tui";
    let is_root = root_session_of(&ui.sidebar_state, &lane) == session;
    // 手元 snapshot を即時更新する。lanes snapshot の反映は periodic 頼みで、後続の mode 読み手が旧値を見るため。
    for lanes in ui.sidebar_state.lanes_by_repo.values_mut() {
        if let Some(l) = lanes.iter_mut().find(|l| l.address.key() == lane)
            && let Some(reg) = l.sessions.as_mut()
            && let Some(e) = reg.sessions.iter_mut().find(|s| s.key == session)
        {
            e.mode = mode.clone();
        }
    }
    push_sidebar_state(&boot.webview, &ui.sidebar_state);
    if is_tui {
        push_main::ensure_lane(&boot.webview, &lane, session, is_root);
        // 購読が無いと新 PtySlot の出力が届かない（terminal topic は非 retained）。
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
        // ⚠️ .lane-pane は display:none が既定で .active が付いて初めて描かれる。active 化しないと名札は出るのに中身が真っ黒になる。ensure_lane より後に呼ぶ。
        if ui.sidebar_state.active_lane_address.as_deref() == Some(lane.as_str()) {
            push_main::show_lane(&boot.webview, Some(&lane), false);
        }
    } else {
        push_main::remove_lane_session(&boot.webview, &lane, session);
        // 上の手元 snapshot 反映が先に要る（attach の gate が mode を読む）。
        ensure_conversation_attach(
            &lane,
            &ui.sidebar_state,
            &mut ui.sessions.conversation_sessions,
            &boot.rt_handle,
            async_action_proxy,
            &boot.daemon_conn,
        );
        // ⚠️ ensure_conversation_attach に任せない。購読は lane 単位で残るので chat→tui→chat の 2 回目以降は発火せず、tui で進めた分が出ない。
        // 購読の張り直しは他 session の live stream を巻き添えにするので、session 明示の demand を撃つ（None は focused に解決される）。
        if let Some(path) = resolve_repo_path_for_lane(&ui.sidebar_state, &lane) {
            let proxy = async_action_proxy.clone();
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
                let _ = &proxy;
            });
        }
    }
    push_main::console_mode_applied(&boot.webview, &lane, session, &mode);
}

pub(super) fn console_new_session(
    ui: &mut UiState,
    boot: &Boot,
    lane: String,
    engine: Option<String>,
    mode: Option<String>,
) {
    // repo は対象 lane 自身から逆引きする。応答待ちの間に active lane が変わり得るので resolve_active_repo_path は使わない。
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

pub(super) fn console_switch_root(ui: &mut UiState, boot: &Boot, lane: String, session: u64) {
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
    boot: &Boot,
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
                lane, session,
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
                lane, session,
                event: serde_json::json!({"kind":"codex_config", "config":config, "request_id":request_id, "error":error}),
            });
        } else if let Err(error) = result {
            tracing::warn!("conversation:set_settings 失敗 (lane={lane} session={session}): {error}");
        }
    });
}

pub(super) fn conversation_demand_start(ui: &mut UiState, boot: &Boot, lane: String) {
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
            tracing::warn!("conversation_demand_start（webview 発）失敗 (lane={lane}): {e}");
        }
    });
}

pub(super) fn conversation_session_focus(
    ui: &mut UiState,
    boot: &Boot,
    lane: String,
    session: u32,
) {
    let Some(path) = resolve_repo_path_for_lane(&ui.sidebar_state, &lane) else {
        tracing::warn!("conversation:session_focus skip — lane の repo 解決失敗 (lane={lane})");
        return;
    };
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
    boot: &Boot,
    lane: String,
    session: u32,
) {
    let Some(path) = resolve_repo_path_for_lane(&ui.sidebar_state, &lane) else {
        crate::webview::push_sidebar::error(
            &boot.webview,
            &format!("{lane} #{session}: 終了できませんでした（Lane が見つかりません）"),
        );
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
    boot: &Boot,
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

pub(super) fn agents(
    _ui: &mut UiState,
    boot: &Boot,
    lane: String,
    payload: serde_json::Value,
    req: Option<String>,
) {
    push_main::console_stands(&boot.webview, &lane, payload, req);
}

pub(super) fn agents_result(
    _ui: &mut UiState,
    boot: &Boot,
    repo_path: String,
    agents: Vec<crate::daemon_wire::AgentInfo>,
    error: Option<String>,
) {
    push_sidebar::stands_result(&boot.webview, repo_path, &agents, error);
}
