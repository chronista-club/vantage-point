use crate::event_proxy::EventLoopProxy;

use super::boot::WindowRuntime;
use super::lane_view::{
    ensure_conversation_attach, focused_session_agent, lane_is_chat, mark_lane_awaiting_input,
    resolve_repo_path_for_lane,
};
use super::state::UiState;
use crate::chat::model::WireImage;
use crate::daemon::conn::daemon_repo_request;
use crate::daemon::pollers::resolve_active_repo_path;
use crate::events::AppEvent;
use crate::lane::conversation::{ConversationCmd, spawn_conversation_session};
use crate::lane::terminal::spawn_terminal_session;

/// Conversation event kinds that close a turn / request user attention.
pub(crate) const TURN_CLOSING_KINDS: &[&str] =
    &["turn_completed", "error", "question", "permission_request"];

pub(super) fn osc_notification(ui: &mut UiState, lane: String) {
    mark_lane_awaiting_input(&lane, "osc:notification", &mut ui.sidebar_state);
}

pub(super) fn conversation_event(
    ui: &mut UiState,
    lane: String,
    event: serde_json::Value,
    session: u32,
) {
    let model = ui
        .chat_models
        .entry(lane.clone())
        .or_default()
        .entry(session)
        .or_default();
    model.fold_event(&event);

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
    let target_session = chat_session.unwrap_or(1);
    let is_codex = ui
        .sidebar_state
        .lanes_by_repo
        .values()
        .flatten()
        .find(|l| l.address.key() == lane)
        .and_then(|l| l.sessions.as_ref())
        .and_then(|reg| reg.sessions.iter().find(|s| s.key == target_session))
        .is_some_and(|s| s.agent == "codex");
    let wire_images: Vec<WireImage> = images
        .iter()
        .filter_map(|v| serde_json::from_value::<WireImage>(v.clone()).ok())
        .collect();
    ui.chat_models
        .entry(lane.clone())
        .or_default()
        .entry(target_session)
        .or_default()
        .begin_submission(request_id.clone(), prompt.clone(), wire_images, is_codex);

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

/// Codex interaction request IDs routed via `conversation_respond` RPC with
/// `codex_interaction_result` feedback (`codex:` server requests + `codex-async:` async questions).
pub(crate) fn is_codex_request_id(request_id: &str) -> bool {
    request_id.starts_with("codex:") || request_id.starts_with("codex-async:")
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
    if is_codex_request_id(&request_id) {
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
        ui.remove_terminal_emulator(&lane, session);
        let has_other_tui = ui
            .sidebar_state
            .lanes_by_repo
            .values()
            .flatten()
            .find(|l| l.address.key() == lane)
            .is_some_and(|l| !super::lane_view::term_sessions_of(l).is_empty());
        if !has_other_tui && !ui.pending_new_tui_lanes.contains(&lane) {
            ui.sessions.terminal_sessions.remove(&lane);
        }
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

pub(crate) fn console_new_session_wants_chat(
    state: &crate::pane::SidebarState,
    lane: &str,
    engine: Option<&str>,
    mode: Option<&str>,
) -> bool {
    if engine == Some("shell") {
        return false;
    }
    match mode {
        Some("gui") => true,
        Some("tui") => false,
        _ => lane_is_chat(state, lane),
    }
}

pub(crate) fn ensure_terminal_session_for_lane(
    ui: &mut UiState,
    rt_handle: &tokio::runtime::Handle,
    proxy: &EventLoopProxy<AppEvent>,
    conn: &crate::daemon::conn::SharedDaemonConn,
    repo_path: &str,
    lane: &str,
) {
    ui.sessions
        .terminal_sessions
        .entry(lane.to_string())
        .or_insert_with(|| {
            spawn_terminal_session(
                rt_handle,
                proxy.clone(),
                conn.clone(),
                repo_path.to_string(),
                lane.to_string(),
            )
        });
}

/// Sub-lane への分岐は worktree と submodule の用意を含むので、通常の要求（30 秒）より長く待つ。
const FORK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

pub(super) fn console_new_session(
    ui: &mut UiState,
    boot: &WindowRuntime,
    async_action_proxy: &EventLoopProxy<AppEvent>,
    lane: String,
    engine: Option<String>,
    mode: Option<String>,
) {
    let Some(path) = resolve_repo_path_for_lane(&ui.sidebar_state, &lane) else {
        // カウンタは repo を解決できてから数えるので、ここで戻す必要はない
        tracing::warn!("console:new_session skip — lane の repo 解決失敗 (lane={lane})");
        return;
    };
    note_new_session_requested(ui, &lane);
    let want_chat = console_new_session_wants_chat(
        &ui.sidebar_state,
        &lane,
        engine.as_deref(),
        mode.as_deref(),
    );
    if want_chat {
        let conn = boot.daemon_conn.clone();
        let fail_proxy = async_action_proxy.clone();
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
                // 届かない session の分のカウンタを戻す（Console と同じ失敗通知に乗せる）
                let _ = fail_proxy.send_event(AppEvent::ConsoleNewSessionFailed { lane, error: e });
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
        // Ensure PTY stream subscription is running immediately even when adding the first
        // TUI / shell console to a previously Chat-only lane.
        ui.pending_new_tui_lanes.insert(lane.clone());
        ensure_terminal_session_for_lane(
            ui,
            &boot.rt_handle,
            async_action_proxy,
            &boot.daemon_conn,
            &path,
            &lane,
        );
        let conn = boot.daemon_conn.clone();
        let proxy = async_action_proxy.clone();
        boot.rt_handle.spawn(async move {
            let mut payload = serde_json::json!({ "lane": &lane });
            if let Some(e) = &engine {
                payload["agent"] = serde_json::Value::String(e.clone());
            }
            match daemon_repo_request(&conn, &path, "lane_slot_new", payload).await {
                Ok(res) => {
                    let session = res
                        .get("session")
                        .and_then(serde_json::Value::as_u64)
                        .and_then(|n| u32::try_from(n).ok());
                    tracing::info!(
                        "console:new_session ok（tui, new slot）: lane={lane} session={session:?}"
                    );
                    if let Some(session) = session {
                        let _ =
                            proxy.send_event(AppEvent::ConversationSessionFocus { lane, session });
                    }
                }
                Err(e) => {
                    tracing::warn!("console:new_session 失敗 (lane={lane}): {e}");
                    let _ = proxy.send_event(AppEvent::ConsoleNewSessionFailed { lane, error: e });
                }
            }
        });
    }
}

/// `+` から session を 1 つ作り始めた（届いた新しい session を Workspace が solo にするための数）。
pub(super) fn note_new_session_requested(ui: &mut UiState, lane: &str) {
    *ui.pending_new_sessions.entry(lane.to_string()).or_insert(0) += 1;
}

/// 消えた lane のカウンタを捨てる（届かないまま残らないように）。
pub(super) fn retain_pending_new_sessions_for_live_lanes(ui: &mut UiState) {
    let state = &ui.sidebar_state;
    ui.pending_new_sessions.retain(|lane, _| {
        state
            .lanes_by_repo
            .values()
            .flatten()
            .any(|l| &l.address.key() == lane)
    });
}

/// 届かないと分かった session の分を、[`note_new_session_requested`] の数から戻す。
fn release_new_session_request(ui: &mut UiState, lane: &str) {
    if let Some(count) = ui.pending_new_sessions.get_mut(lane) {
        *count = count.saturating_sub(1);
        if *count == 0 {
            ui.pending_new_sessions.remove(lane);
        }
    }
}

/// 会話を分岐する。同じ session の分岐は 1 つずつ（連打で同じ分岐を量産しない）。
pub(super) fn conversation_fork(
    ui: &mut UiState,
    boot: &WindowRuntime,
    lane: String,
    session: u32,
    message_id: Option<String>,
    to_lane: bool,
) {
    let Some(path) = resolve_repo_path_for_lane(&ui.sidebar_state, &lane) else {
        ui.last_error = Some(format!(
            "{lane} #{session}: Fork できませんでした（Lane が見つかりません）"
        ));
        return;
    };
    if !ui.forks_in_flight.insert((lane.clone(), session)) {
        return;
    }
    if !to_lane {
        note_new_session_requested(ui, &lane);
    }
    let conn = boot.daemon_conn.clone();
    let proxy = boot.proxy.clone();
    boot.rt_handle.spawn(async move {
        let payload = serde_json::json!({
            "lane": &lane,
            "session": session,
            "message_id": message_id,
            "target": if to_lane { "lane" } else { "session" },
        });
        let result = crate::daemon::conn::daemon_repo_request_with_timeout(
            &conn,
            &path,
            "conversation_session_fork",
            payload,
            FORK_TIMEOUT,
        )
        .await
        .map(|res| {
            res.get("lane")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(&lane)
                .to_string()
        });
        if result.is_ok()
            && !to_lane
            && let Err(e) = daemon_repo_request(
                &conn,
                &path,
                "conversation_demand_start",
                serde_json::json!({ "lane": &lane }),
            )
            .await
        {
            tracing::warn!("conversation_demand_start（fork 後）失敗 (lane={lane}): {e}");
        }
        let _ = proxy.send_event(AppEvent::ConversationForkFinished {
            lane,
            session,
            to_lane,
            result,
        });
    });
}

pub(super) fn conversation_fork_finished(
    ui: &mut UiState,
    lane: &str,
    session: u32,
    to_lane: bool,
    result: Result<String, String>,
) {
    ui.forks_in_flight.remove(&(lane.to_string(), session));
    match result {
        Ok(opened) => {
            tracing::info!("conversation fork ok: {lane} #{session} → {opened}");
            // 新しいタブは注視が移るので見れば分かる。Sub-lane は画面を移さないので、場所を知らせる。
            if to_lane
                && let Some(chat) = ui
                    .chat_models
                    .get_mut(lane)
                    .and_then(|sessions| sessions.get_mut(&session))
            {
                chat.fold_event(&serde_json::json!({
                    "kind": "notice",
                    "message": format!("Fork した会話を新しい Sub-lane で開けます: {opened}"),
                }));
            }
        }
        Err(e) => {
            if !to_lane {
                release_new_session_request(ui, lane);
            }
            tracing::warn!("conversation fork 失敗: {lane} #{session}: {e}");
            ui.last_error = Some(format!("{lane} #{session}: Fork できませんでした: {e}"));
        }
    }
}

pub(super) fn console_new_session_failed(ui: &mut UiState, lane: String, error: String) {
    release_new_session_request(ui, &lane);
    ui.pending_new_tui_lanes.remove(&lane);
    let has_tui = ui
        .sidebar_state
        .lanes_by_repo
        .values()
        .flatten()
        .find(|l| l.address.key() == lane)
        .is_some_and(|l| !super::lane_view::term_sessions_of(l).is_empty());
    if !has_tui {
        ui.sessions.terminal_sessions.remove(&lane);
    }
    ui.last_error = Some(format!("{lane}: セッション作成に失敗しました: {error}"));
}

pub(super) fn console_switch_root(
    ui: &mut UiState,
    boot: &WindowRuntime,
    lane: String,
    session: u64,
    prev_root: Option<u32>,
) {
    let Some(path) = resolve_repo_path_for_lane(&ui.sidebar_state, &lane) else {
        tracing::warn!("console:switch_root skip — lane の repo 解決失敗 (lane={lane})");
        console_switch_root_failed(
            ui,
            lane,
            session,
            prev_root,
            "Lane が見つかりません".to_string(),
        );
        return;
    };
    let conn = boot.daemon_conn.clone();
    let proxy = boot.proxy.clone();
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
                tracing::warn!("console:switch_root 失敗 (lane={lane} session={session}): {e}");
                // Prefer authoritative `lanes_list` when daemon is reachable; fall back to local
                // `prev_root` rollback when daemon is disconnected / timed out.
                if let Ok(val) =
                    daemon_repo_request(&conn, &path, "lanes_list", serde_json::json!({})).await
                    && let Some(lanes_val) = val.get("lanes")
                    && let Ok(lanes) = serde_json::from_value::<Vec<crate::daemon_wire::LaneInfo>>(
                        lanes_val.clone(),
                    )
                {
                    let _ = proxy.send_event(AppEvent::LanesLoaded {
                        repo_path: path,
                        lanes,
                        origin: None,
                    });
                    let _ = proxy.send_event(AppEvent::ReposError(format!(
                        "{lane} #{session}: Lead に昇格できませんでした: {e}"
                    )));
                } else {
                    let _ = proxy.send_event(AppEvent::ConsoleSwitchRootFailed {
                        lane,
                        attempted_session: session,
                        prev_root,
                        error: e,
                    });
                }
            }
        }
    });
}

pub(super) fn console_switch_root_failed(
    ui: &mut UiState,
    lane: String,
    attempted_session: u64,
    prev_root: Option<u32>,
    error: String,
) {
    if let (Ok(attempted), Some(prev_root)) = (u32::try_from(attempted_session), prev_root) {
        for lanes in ui.sidebar_state.lanes_by_repo.values_mut() {
            if let Some(l) = lanes.iter_mut().find(|l| l.address.key() == lane)
                && let Some(reg) = l.sessions.as_mut()
                && reg.root == attempted
                && reg.sessions.iter().any(|s| s.key == prev_root)
            {
                reg.root = prev_root;
            }
        }
    }
    ui.last_error = Some(format!(
        "{lane} #{attempted_session}: Lead に昇格できませんでした: {error}"
    ));
}

pub(super) fn session_set_title(
    ui: &mut UiState,
    boot: &WindowRuntime,
    lane: String,
    session: u32,
    title: Option<String>,
    prev_title: Option<String>,
) {
    let Some(path) = resolve_repo_path_for_lane(&ui.sidebar_state, &lane) else {
        session_set_title_failed(
            ui,
            lane,
            session,
            title,
            prev_title,
            "Lane が見つかりません".to_string(),
        );
        return;
    };
    let conn = boot.daemon_conn.clone();
    let proxy = boot.proxy.clone();
    boot.rt_handle.spawn(async move {
        let payload = serde_json::json!({ "lane": &lane, "session": session, "title": &title });
        // 成功時の正規化後の値は、daemon が `Diff::Update` を契機に再配信する lane snapshot で届く。
        if let Err(e) = daemon_repo_request(&conn, &path, "session_set_title", payload).await {
            tracing::warn!("session_set_title 失敗 (lane={lane} session={session}): {e}");
            let _ = proxy.send_event(AppEvent::SessionSetTitleFailed {
                lane,
                session,
                attempted: title,
                prev_title,
                error: e,
            });
        }
    });
}

pub(super) fn session_set_title_failed(
    ui: &mut UiState,
    lane: String,
    session: u32,
    attempted: Option<String>,
    prev_title: Option<String>,
    error: String,
) {
    crate::ui::workspace::rollback_session_title(
        &mut ui.sidebar_state,
        &lane,
        session,
        attempted.as_deref(),
        prev_title,
    );
    ui.last_error = Some(format!(
        "{lane} #{session}: 名前を変更できませんでした: {error}"
    ));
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
    async_action_proxy: &EventLoopProxy<AppEvent>,
    lane: String,
    session: u32,
) {
    let Some(path) = resolve_repo_path_for_lane(&ui.sidebar_state, &lane) else {
        tracing::warn!("conversation:session_focus skip — lane の repo 解決失敗 (lane={lane})");
        return;
    };
    let mut focused_is_tui = false;
    // Optimistically update local focused session key for snappy tab feedback.
    for lanes in ui.sidebar_state.lanes_by_repo.values_mut() {
        if let Some(l) = lanes.iter_mut().find(|l| l.address.key() == lane)
            && let Some(reg) = l.sessions.as_mut()
        {
            reg.focused = session;
            focused_is_tui = reg
                .sessions
                .iter()
                .find(|s| s.key == session)
                .is_some_and(|s| s.mode != "gui");
        }
    }
    if focused_is_tui {
        ensure_terminal_session_for_lane(
            ui,
            &boot.rt_handle,
            async_action_proxy,
            &boot.daemon_conn,
            &path,
            &lane,
        );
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
    // Defer emulator/view teardown to daemon-confirmed `LanesLoaded` so a rejected removal
    // (e.g. session became root) leaves the running console screen intact.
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

pub(super) fn agents(
    ui: &mut UiState,
    lane: String,
    payload: serde_json::Value,
    req: Option<String>,
) {
    tracing::debug!("AppEvent::Agents lane={lane} req={req:?}");
    if let Some(repo_path) = resolve_repo_path_for_lane(&ui.sidebar_state, &lane)
        && let Some(agents) = payload.get("agents").and_then(|v| {
            serde_json::from_value::<Vec<crate::daemon_wire::AgentInfo>>(v.clone()).ok()
        })
    {
        ui.last_agents_by_repo.insert(repo_path, agents);
    }
    if let Some(prefs) = payload
        .get("new_pane")
        .and_then(|v| serde_json::from_value::<crate::pane::NewPanePrefs>(v.clone()).ok())
    {
        ui.sidebar_state.activity.new_pane = Some(prefs);
    }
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
    fn conversation_event_folds_into_chat_model_and_caps_history() {
        use crate::chat::model::{ChatItem, MAX_CHAT_ITEMS};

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
        let model = ui
            .chat_models
            .get(&lane)
            .and_then(|m| m.get(&1))
            .expect("chat model");
        assert_eq!(model.items.len(), 2);
        assert!(matches!(&model.items[0], ChatItem::User { text, .. } if text == "hello"));
        assert!(matches!(&model.items[1], ChatItem::Assistant { text, .. } if text == "foobar"));

        for i in 0..(MAX_CHAT_ITEMS + 25) {
            conversation_event(
                &mut ui,
                lane.clone(),
                serde_json::json!({"kind": "tool_use", "id": format!("c-{i}"), "name": format!("tool-{i}")}),
                1,
            );
        }
        let model = &ui.chat_models[&lane][&1];
        assert_eq!(model.items.len(), MAX_CHAT_ITEMS);
        assert!(matches!(
            model.items.last(),
            Some(ChatItem::Tool { name, .. }) if name == &format!("tool-{}", MAX_CHAT_ITEMS + 24)
        ));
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

    #[test]
    fn is_codex_request_id_matches_both_sync_and_async_prefixes() {
        assert!(is_codex_request_id("codex:42"));
        assert!(is_codex_request_id("codex-async:q-1"));
        assert!(!is_codex_request_id("req-1"));
        assert!(!is_codex_request_id(""));
    }

    #[test]
    fn agents_event_updates_repo_agents_and_new_pane_prefs() {
        let mut ui = test_ui();
        let lane: crate::daemon_wire::LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "lead", "key": "vp/lane/lead"},
            "cwd": "/repos/vp"
        }))
        .unwrap();
        ui.sidebar_state
            .lanes_by_repo
            .insert("/repos/vp".into(), vec![lane]);

        agents(
            &mut ui,
            "vp/lane/lead".into(),
            serde_json::json!({
                "agents": [
                    {"name": "claude", "description": "Claude"},
                    {"name": "shell", "description": "Shell"}
                ],
                "new_pane": {
                    "order": ["shell", "claude"],
                    "hidden": [],
                    "quick": {"engine": "claude", "mode": "gui"}
                }
            }),
            None,
        );
        assert_eq!(ui.last_agents_by_repo["/repos/vp"].len(), 2);
        let prefs = ui
            .sidebar_state
            .activity
            .new_pane
            .as_ref()
            .expect("new_pane prefs");
        assert_eq!(prefs.order, vec!["shell", "claude"]);
        assert_eq!(
            prefs.quick.as_ref().map(|s| s.engine.as_str()),
            Some("claude")
        );
    }

    #[test]
    fn console_new_session_for_shell_on_chat_only_lane_spawns_terminal_session() {
        let mut ui = test_ui();
        let lane: crate::daemon_wire::LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "lead", "key": "vp/lane/lead"},
            "cwd": "/repos/vp",
            "sessions": {
                "root": 1,
                "focused": 1,
                "sessions": [
                    {"key": 1, "agent": "claude", "mode": "gui", "chat_capable": true}
                ]
            }
        }))
        .unwrap();
        ui.sidebar_state
            .lanes_by_repo
            .insert("/repos/vp".into(), vec![lane]);

        assert!(
            !console_new_session_wants_chat(
                &ui.sidebar_state,
                "vp/lane/lead",
                Some("shell"),
                Some("tui")
            ),
            "explicit tui shell must take the TUI slot branch"
        );
        assert!(
            !console_new_session_wants_chat(&ui.sidebar_state, "vp/lane/lead", Some("shell"), None),
            "shell engine must never take the chat branch even on a chat-only lane"
        );
        assert!(
            console_new_session_wants_chat(&ui.sidebar_state, "vp/lane/lead", None, None),
            "unspecified engine/mode follows root chat mode"
        );

        assert!(
            !ui.sessions.terminal_sessions.contains_key("vp/lane/lead"),
            "chat-only lane starts without a terminal subscription"
        );

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio test runtime");
        let (tx, _rx) = async_channel::unbounded();
        let proxy = EventLoopProxy::from_sender(tx, None);
        let conn = crate::daemon::conn::SharedDaemonConn::disconnected_for_test();

        ensure_terminal_session_for_lane(
            &mut ui,
            rt.handle(),
            &proxy,
            &conn,
            "/repos/vp",
            "vp/lane/lead",
        );

        assert!(
            ui.sessions.terminal_sessions.contains_key("vp/lane/lead"),
            "adding a TUI shell session must spawn terminal_sessions for the lane"
        );
    }

    #[test]
    fn fork_result_releases_the_wait_and_tells_where_it_opened() {
        let lane = "vp/lane/lead";
        let mut ui = test_ui();
        ui.chat_models
            .entry(lane.to_string())
            .or_default()
            .entry(1)
            .or_default();
        let wait = |ui: &mut UiState| ui.forks_in_flight.insert((lane.to_string(), 1));

        assert!(wait(&mut ui));
        note_new_session_requested(&mut ui, lane);
        conversation_fork_finished(&mut ui, lane, 1, false, Err("応答の途中です".into()));
        assert!(ui.forks_in_flight.is_empty(), "もう一度押せる");
        assert!(ui.pending_new_sessions.is_empty(), "届かない分を戻す");
        assert!(ui.last_error.as_deref().unwrap().contains("応答の途中です"));

        // Sub-lane への分岐は、新しい session を待つ数に触らない。
        note_new_session_requested(&mut ui, lane);
        wait(&mut ui);
        conversation_fork_finished(&mut ui, lane, 1, true, Err("x".into()));
        assert_eq!(ui.pending_new_sessions.get(lane), Some(&1));
        wait(&mut ui);
        conversation_fork_finished(&mut ui, lane, 1, true, Ok("vp/lane/chat-fork".into()));
        assert!(ui.forks_in_flight.is_empty());
        let notices = &ui.chat_models[lane][&1].live_notices;
        assert!(notices[0].contains("vp/lane/chat-fork"), "{notices:?}");
    }

    #[test]
    fn pending_new_session_counter_counts_requests_and_failures_give_them_back() {
        let mut ui = test_ui();
        note_new_session_requested(&mut ui, "vp/lane/lead");
        note_new_session_requested(&mut ui, "vp/lane/lead");
        assert_eq!(ui.pending_new_sessions.get("vp/lane/lead"), Some(&2));

        console_new_session_failed(&mut ui, "vp/lane/lead".into(), "boom".into());
        assert_eq!(ui.pending_new_sessions.get("vp/lane/lead"), Some(&1));
        console_new_session_failed(&mut ui, "vp/lane/lead".into(), "boom".into());
        assert!(!ui.pending_new_sessions.contains_key("vp/lane/lead"));
        // 0 から減らしても負にならない（失敗が二重に届いても壊れない）
        console_new_session_failed(&mut ui, "vp/lane/lead".into(), "boom".into());
        assert!(!ui.pending_new_sessions.contains_key("vp/lane/lead"));
        assert!(
            ui.last_error
                .as_deref()
                .is_some_and(|e| e.contains("セッション作成に失敗"))
        );
    }

    #[test]
    fn pending_new_session_counter_is_dropped_for_lanes_that_no_longer_exist() {
        let mut ui = test_ui();
        let lane: crate::daemon_wire::LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "lead", "key": "vp/lane/lead"},
            "cwd": "/repos/vp"
        }))
        .unwrap();
        ui.sidebar_state
            .lanes_by_repo
            .insert("/repos/vp".into(), vec![lane]);
        ui.pending_new_sessions.insert("vp/lane/lead".into(), 1);
        ui.pending_new_sessions.insert("vp/lane/gone".into(), 2);
        retain_pending_new_sessions_for_live_lanes(&mut ui);
        assert_eq!(ui.pending_new_sessions.get("vp/lane/lead"), Some(&1));
        assert!(!ui.pending_new_sessions.contains_key("vp/lane/gone"));
    }

    #[test]
    fn console_switch_root_failed_rolls_back_optimistic_root_when_still_matching_and_present() {
        let mut ui = test_ui();
        let lane: crate::daemon_wire::LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "lead", "key": "vp/lane/lead"},
            "cwd": "/repos/vp",
            "sessions": {
                "root": 2,
                "focused": 2,
                "sessions": [
                    {"key": 1, "agent": "agy", "mode": "gui", "chat_capable": true},
                    {"key": 2, "agent": "claude", "mode": "tui", "chat_capable": true},
                    {"key": 3, "agent": "codex", "mode": "gui", "chat_capable": true}
                ]
            }
        }))
        .unwrap();
        ui.sidebar_state
            .lanes_by_repo
            .insert("/repos/vp".into(), vec![lane]);

        // 1. Rollback succeeds when `reg.root == attempted_session` and `prev_root` exists.
        console_switch_root_failed(
            &mut ui,
            "vp/lane/lead".into(),
            2,
            Some(1),
            "daemon timeout".into(),
        );
        assert_eq!(
            ui.sidebar_state.lanes_by_repo["/repos/vp"][0]
                .sessions
                .as_ref()
                .map(|r| r.root),
            Some(1)
        );
        assert!(
            ui.last_error
                .as_deref()
                .is_some_and(|e| e.contains("vp/lane/lead #2") && e.contains("daemon timeout"))
        );

        // 2. Does NOT overwrite `reg.root` when an authoritative update moved root elsewhere (#3).
        ui.sidebar_state.lanes_by_repo.get_mut("/repos/vp").unwrap()[0]
            .sessions
            .as_mut()
            .unwrap()
            .root = 3;
        console_switch_root_failed(
            &mut ui,
            "vp/lane/lead".into(),
            2,
            Some(1),
            "stale failure".into(),
        );
        assert_eq!(
            ui.sidebar_state.lanes_by_repo["/repos/vp"][0]
                .sessions
                .as_ref()
                .map(|r| r.root),
            Some(3)
        );

        // 3. Does NOT roll back to a `prev_root` session that no longer exists in `reg.sessions`.
        ui.sidebar_state.lanes_by_repo.get_mut("/repos/vp").unwrap()[0]
            .sessions
            .as_mut()
            .unwrap()
            .root = 2;
        console_switch_root_failed(
            &mut ui,
            "vp/lane/lead".into(),
            2,
            Some(99),
            "disconnected".into(),
        );
        assert_eq!(
            ui.sidebar_state.lanes_by_repo["/repos/vp"][0]
                .sessions
                .as_ref()
                .map(|r| r.root),
            Some(2)
        );
        assert!(
            ui.last_error
                .as_deref()
                .is_some_and(|e| e.contains("disconnected"))
        );
    }
}
