use std::sync::Arc;

use super::state::RepoState;

pub(crate) async fn handle_conversation_codex_input(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let lane = payload["lane"].as_str().ok_or("lane 未指定")?;
    let addr = crate::repo::lane::parse_address(lane).ok_or("lane が不正です")?;
    let session = super::unison_server::payload_session_key("conversation_codex_input", &payload)?
        .ok_or("session 未指定")?;
    let thread = payload["thread_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("thread 未指定")?;
    super::lane::lifecycle::ensure_lightweight_sub_adopted(
        state,
        &addr,
        Some("codex"),
        Some(crate::lane::session_registry::SessionMode::Gui),
    )
    .await?;
    let action = &payload["action"];
    let asleep = !state
        .lane_pool
        .read()
        .await
        .chat_engine_sessions(&addr)
        .contains(&session);
    if asleep && matches!(action["kind"].as_str(), Some("add" | "steer")) {
        let text = action["text"]
            .as_str()
            .filter(|text| !text.trim().is_empty())
            .ok_or("入力が空です")?;
        let images = parse_image_inputs(action.get("images"));
        let effective_text = maybe_inject_wire_unread(state, &addr, Some(session), text).await;
        ensure_and_submit_chat(
            state,
            "conversation_codex_input",
            lane,
            Some(session),
            &effective_text,
            crate::conversation::SubmitMedia::images(&images),
            crate::conversation::SubmitOrigin::Human {
                client_id: action["client_id"].as_str(),
                typed: None,
            },
        )
        .await?;
        return Ok(serde_json::json!({"status":"ok"}));
    }
    // 権限の読取り・変更も寝た engine を起こす。thread の再開は host が待つ。
    if asleep
        && matches!(
            action["kind"].as_str(),
            Some("permission_options" | "permissions")
        )
    {
        state
            .lane_pool
            .write()
            .await
            .ensure_chat_engine_reported(&addr, Some(session), &state.topic_router)
            .await
            .map_err(|error| error.to_string())?;
    }
    // lock はこの文で放す。engine の応答は lock の外で待つ。
    let input = state
        .lane_pool
        .read()
        .await
        .codex_input(&addr, session, thread, &payload["action"])
        .map_err(|error| error.to_string())?;
    input.await.map_err(|error| error.to_string())?;
    Ok(serde_json::json!({"status":"ok"}))
}

pub(crate) async fn handle_conversation_submit(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let lane = payload.get("lane").and_then(|v| v.as_str()).unwrap_or("");
    if lane.is_empty() {
        return Err("conversation_submit: lane 未指定".to_string());
    }
    let prompt = payload.get("prompt").and_then(|v| v.as_str()).unwrap_or("");
    if prompt.is_empty() {
        return Err("conversation_submit: prompt 未指定".to_string());
    }
    let session = super::unison_server::payload_session_key("conversation_submit", &payload)?;
    // VP は画像を保存しない — engine に渡すだけで transcript / replay にも残さない。
    let images = parse_image_inputs(payload.get("images"));
    let client_id = payload
        .get("client_user_message_id")
        .and_then(serde_json::Value::as_str);
    let effective_prompt = match crate::repo::lane::parse_address(lane) {
        Some(addr) => {
            super::lane::lifecycle::ensure_lightweight_sub_adopted(
                state,
                &addr,
                None,
                Some(crate::lane::session_registry::SessionMode::Gui),
            )
            .await?;
            maybe_inject_wire_unread(state, &addr, session, prompt).await
        }
        None => prompt.to_string(),
    };
    let files = load_files(state, lane, session, &images, payload.get("files")).await?;
    ensure_and_submit_chat(
        state,
        "conversation_submit",
        lane,
        session,
        &effective_prompt,
        crate::conversation::SubmitMedia {
            images: &images,
            files: &files,
        },
        crate::conversation::SubmitOrigin::Human {
            client_id,
            typed: Some(prompt),
        },
    )
    .await?;
    // nudge では書かない（harness 注入は会話として再生しない）。必ず注入前の元の `prompt` を渡す。
    record_user_message_if_transcriptless(state, lane, session, prompt).await;
    Ok(serde_json::json!({"status": "ok", "lane": lane}))
}

const WIRE_UNREAD_INJECT_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

fn build_wire_system_reminder(unread_total: u64, deleg_summary: Option<&str>) -> Option<String> {
    let mut lines = Vec::new();
    if unread_total > 0 {
        lines.push(format!(
            "[VP wire] 未読の wire メッセージが {unread_total} 件あります。mcp__vantage-point__wire_recv で受信し、command メッセージは処理後に mcp__vantage-point__wire_ack してください。"
        ));
    }
    if let Some(summary) = deleg_summary.filter(|s| !s.trim().is_empty()) {
        lines.push(summary.to_string());
    }
    if lines.is_empty() {
        return None;
    }
    Some(format!(
        "<system-reminder>\n{}\n</system-reminder>",
        lines.join("\n")
    ))
}

fn prepend_wire_system_reminder(
    prompt: &str,
    unread_total: u64,
    deleg_summary: Option<&str>,
) -> String {
    match build_wire_system_reminder(unread_total, deleg_summary) {
        Some(reminder) => format!("{reminder}\n\n{prompt}"),
        None => prompt.to_string(),
    }
}

async fn resolve_root_wire_agent(
    state: &RepoState,
    addr: &crate::repo::lane::LaneAddress,
    session: Option<crate::lane::session_registry::SessionKey>,
) -> Option<String> {
    let default_agent = {
        let pool = state.lane_pool.read().await;
        pool.get(addr)?.agent.clone()
    };
    let lane_label = crate::repo::agent_spawner::lane_label(addr);
    let reg = crate::lane::session_registry::load(&addr.repo, lane_label, &default_agent);
    let target_key = session.unwrap_or(reg.focused);
    if target_key != reg.root {
        return None;
    }
    let is_gui = reg
        .sessions
        .iter()
        .find(|s| s.key == target_key)
        .is_some_and(|s| s.mode == crate::lane::session_registry::SessionMode::Gui);
    if !is_gui {
        return None;
    }
    crate::commands::wire::wire_address_from_env(Some(&addr.repo), Some(lane_label))
}

async fn query_wire_unread_with<UF, DF>(
    agent_addr: &str,
    unread_fut: UF,
    deleg_fut: DF,
    timeout: std::time::Duration,
) -> (u64, Option<String>)
where
    UF: std::future::Future<Output = Result<serde_json::Value, String>>,
    DF: std::future::Future<Output = Result<serde_json::Value, String>>,
{
    let (unread_res, deleg_res) = tokio::join!(
        tokio::time::timeout(timeout, unread_fut),
        tokio::time::timeout(timeout, deleg_fut),
    );
    let total = unread_res
        .ok()
        .and_then(Result::ok)
        .and_then(|v| v.get("total").and_then(|t| t.as_u64()))
        .unwrap_or(0);
    let deleg_summary = deleg_res
        .ok()
        .and_then(Result::ok)
        .and_then(|v| v.get("delegations").and_then(|d| d.as_array().cloned()))
        .and_then(|ds| crate::commands::wire::delegation_summary(agent_addr, &ds));
    (total, deleg_summary)
}

async fn query_daemon_wire_unread(agent_addr: &str) -> (u64, Option<String>) {
    let unread_fut = crate::repo::daemon_wire::call(
        "/api/wire/unread-count",
        serde_json::json!({ "agent": agent_addr }),
    );
    let deleg_fut = crate::repo::daemon_wire::call(
        "/api/delegation/poll",
        serde_json::json!({ "agent": agent_addr }),
    );
    query_wire_unread_with(
        agent_addr,
        unread_fut,
        deleg_fut,
        WIRE_UNREAD_INJECT_TIMEOUT,
    )
    .await
}

async fn maybe_inject_wire_unread(
    state: &RepoState,
    addr: &crate::repo::lane::LaneAddress,
    session: Option<crate::lane::session_registry::SessionKey>,
    prompt: &str,
) -> String {
    let Some(agent_addr) = resolve_root_wire_agent(state, addr, session).await else {
        return prompt.to_string();
    };
    #[cfg(test)]
    let (total, deleg_summary) = {
        let override_fn = state
            .wire_unread_override
            .lock()
            .expect("wire_unread_override poisoned")
            .clone();
        match override_fn {
            Some(fetcher) => fetcher(agent_addr).await,
            None => query_daemon_wire_unread(&agent_addr).await,
        }
    };
    #[cfg(not(test))]
    let (total, deleg_summary) = query_daemon_wire_unread(&agent_addr).await;
    prepend_wire_system_reminder(prompt, total, deleg_summary.as_deref())
}

async fn record_user_message_if_transcriptless(
    state: &RepoState,
    lane: &str,
    session: Option<crate::lane::session_registry::SessionKey>,
    prompt: &str,
) {
    let Some(addr) = crate::repo::lane::parse_address(lane) else {
        return;
    };
    let resolved = {
        let pool = state.lane_pool.read().await;
        pool.resolve_chat_session(&addr, session)
    };
    let Ok(resolved) = resolved else {
        return;
    };
    if crate::conversation::EngineKind::from_agent(&resolved.agent)
        != Some(crate::conversation::EngineKind::Vpcode)
    {
        return;
    }
    let lane_label = crate::repo::agent_spawner::lane_label(&addr).to_string();
    let label = crate::lane::session_registry::session_label(&lane_label, resolved.key);
    let event = crate::conversation::ConversationEvent::UserMessage {
        text: prompt.to_string(),
    };
    if let Err(e) = crate::conversation::replay_log::append(&addr.repo, &label, &event) {
        tracing::warn!(
            "conversation replay-log: user 発話の記録に失敗（lane={lane}, session={}）: {e}",
            resolved.key
        );
    }
}

pub(crate) async fn handle_conversation_nudge(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let lane = payload.get("lane").and_then(|v| v.as_str()).unwrap_or("");
    if lane.is_empty() {
        return Err("conversation_nudge: lane 未指定".to_string());
    }
    let text = payload.get("text").and_then(|v| v.as_str()).unwrap_or("");
    if text.is_empty() {
        return Err("conversation_nudge: text 未指定".to_string());
    }
    let explicit_session =
        crate::repo::unison_server::payload_session_key("conversation_nudge", &payload)?;
    // session 未指定の役割アドレス配送は常に root に解決する（focused に注入すると見ているタブ次第で誤配送になる）。
    // 個体セッション宛（`<agent>@<3文字>` / `ses_...`）で明示指定された場合のみ該当 session に届ける。
    // 自動 wire 配送（DeliveryActor 専用の conversation_nudge）では未採用の軽量 worktree を勝手に採用・起動しない。
    let session = explicit_session.or_else(|| {
        crate::repo::lane::parse_address(lane).map(|addr| {
            crate::lane::session_registry::root(
                &addr.repo,
                crate::repo::agent_spawner::lane_label(&addr),
            )
        })
    });
    ensure_and_submit_chat(
        state,
        "conversation_nudge",
        lane,
        session,
        text,
        crate::conversation::SubmitMedia::default(),
        crate::conversation::SubmitOrigin::Synthetic,
    )
    .await?;
    Ok(serde_json::json!({"status": "ok", "lane": lane, "session": session}))
}

pub(crate) async fn handle_conversation_respond(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let lane = payload.get("lane").and_then(|v| v.as_str()).unwrap_or("");
    if lane.is_empty() {
        return Err("conversation_respond: lane 未指定".to_string());
    }
    let request_id = payload
        .get("request_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if request_id.is_empty() {
        return Err("conversation_respond: request_id 未指定".to_string());
    }
    let decision = if payload.get("behavior").and_then(|v| v.as_str()) == Some("deny") {
        crate::conversation::PermissionDecision::Deny {
            message: payload
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
        }
    } else {
        crate::conversation::PermissionDecision::Allow {
            answers: payload.get("answers").cloned(),
        }
    };

    let session = super::unison_server::payload_session_key("conversation_respond", &payload)?;
    let addr = crate::repo::lane::parse_address(lane)
        .ok_or_else(|| format!("conversation_respond: lane パース失敗: {lane}"))?;
    let pool = state.lane_pool.read().await;
    let session = pool
        .resolve_chat_session(&addr, session)
        .map_err(|e| format!("conversation_respond: {e}"))?
        .key;
    pool.respond_permission_chat(&addr, Some(session), request_id, decision)
        .await
        .map_err(|e| format!("conversation_respond: {e}"))?;
    drop(pool);
    state
        .topic_router
        .conversation_progress
        .respond(&addr.canonical(), session, request_id);
    super::lane::lifecycle::emit_lane_update(state, &addr).await;
    Ok(serde_json::json!({"status": "ok", "lane": lane}))
}

pub(crate) async fn handle_conversation_interrupt(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let lane = payload.get("lane").and_then(|v| v.as_str()).unwrap_or("");
    if lane.is_empty() {
        return Err("conversation_interrupt: lane 未指定".to_string());
    }
    let session = super::unison_server::payload_session_key("conversation_interrupt", &payload)?;
    let addr = crate::repo::lane::parse_address(lane)
        .ok_or_else(|| format!("conversation_interrupt: lane パース失敗: {lane}"))?;
    let pool = state.lane_pool.read().await;
    let session = pool
        .resolve_chat_session(&addr, session)
        .map_err(|e| format!("conversation_interrupt: {e}"))?
        .key;
    let interrupted = pool.interrupt_chat(&addr, Some(session)).await;
    drop(pool);
    if let Err(e) = interrupted {
        tracing::info!(
            "conversation_interrupt: 停止が engine に届かない（{e}）→ EngineExited で応答中を下ろす"
        );
        state
            .topic_router
            .route(crate::protocol::RepoMessage::ConversationEvent {
                lane: addr.canonical(),
                session,
                event: crate::conversation::ConversationEvent::EngineExited {
                    message: format!("停止の時に engine が動いていませんでした: {e}"),
                },
                context_breakdown: Vec::new(),
                checkpoint: None,
            })
            .await;
    }
    Ok(serde_json::json!({"status": "ok", "lane": lane}))
}

pub(crate) async fn handle_conversation_set_permission_mode(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let lane = payload.get("lane").and_then(|v| v.as_str()).unwrap_or("");
    if lane.is_empty() {
        return Err("conversation_set_permission_mode: lane 未指定".to_string());
    }
    let mode = payload.get("mode").and_then(|v| v.as_str()).unwrap_or("");
    if mode.is_empty() {
        return Err("conversation_set_permission_mode: mode 未指定".to_string());
    }
    let session =
        super::unison_server::payload_session_key("conversation_set_permission_mode", &payload)?;
    let addr = crate::repo::lane::parse_address(lane)
        .ok_or_else(|| format!("conversation_set_permission_mode: lane パース失敗: {lane}"))?;
    super::lane::lifecycle::ensure_lightweight_sub_adopted(
        state,
        &addr,
        None,
        Some(crate::lane::session_registry::SessionMode::Gui),
    )
    .await?;
    state
        .lane_pool
        .read()
        .await
        .set_permission_mode_chat(&addr, session, mode)
        .await
        .map_err(|e| format!("conversation_set_permission_mode: {e}"))?;
    Ok(serde_json::json!({"status": "ok", "lane": lane}))
}

pub(crate) async fn handle_conversation_session_list(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let lane = payload.get("lane").and_then(|v| v.as_str()).unwrap_or("");
    if lane.is_empty() {
        return Err("conversation_session_list: lane 未指定".to_string());
    }
    let addr = crate::repo::lane::parse_address(lane)
        .ok_or_else(|| format!("conversation_session_list: lane パース失敗: {lane}"))?;
    let sessions = {
        let pool = state.lane_pool.read().await;
        if pool.contains(&addr) {
            pool.list_chat_sessions(&addr)
                .map_err(|e| format!("conversation_session_list: {e}"))?
        } else {
            drop(pool);
            if !is_disk_only_sub(state, &addr) {
                return Err(format!("conversation_session_list: Lane not found: {addr}"));
            }
            let default_agent = crate::lane::agent_store::last(&addr.repo, &addr.name)
                .unwrap_or_else(crate::settings_file::default_lane_agent);
            let lane_label = crate::repo::agent_spawner::lane_label(&addr);
            let reg = crate::lane::session_registry::load(&addr.repo, lane_label, &default_agent);
            reg.sessions
                .iter()
                .map(|s| crate::repo::lane::pool::ChatSessionInfo {
                    key: s.key,
                    agent: s.agent.clone(),
                    engine_session_id: s.conversation.clone(),
                    live: false,
                    focused: s.key == reg.focused,
                    root: s.key == reg.root,
                    mode: s.mode,
                    chat_capable: crate::conversation::EngineKind::from_agent(&s.agent)
                        .is_some_and(crate::conversation::EngineKind::chat_capable),
                })
                .collect()
        }
    };
    let focused = sessions.iter().find(|s| s.focused).map(|s| s.key);
    Ok(serde_json::json!({"lane": lane, "focused": focused, "sessions": sessions}))
}

pub(crate) async fn handle_conversation_session_create(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let lane = payload.get("lane").and_then(|v| v.as_str()).unwrap_or("");
    if lane.is_empty() {
        return Err("conversation_session_create: lane 未指定".to_string());
    }
    let agent = payload.get("agent").and_then(|v| v.as_str());
    let focus = payload
        .get("focus")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let addr = crate::repo::lane::parse_address(lane)
        .ok_or_else(|| format!("conversation_session_create: lane パース失敗: {lane}"))?;
    if !state.lane_pool.read().await.contains(&addr) && is_disk_only_sub(state, &addr) {
        let lane_label = crate::repo::agent_spawner::lane_label(&addr);
        let fallback_agent = crate::lane::agent_store::last(&addr.repo, &addr.name)
            .or_else(|| {
                crate::lane::session_registry::exists(&addr.repo, lane_label)
                    .then(|| crate::lane::session_registry::root_snapshot(&addr.repo, lane_label))
                    .flatten()
                    .map(|root| root.agent)
            })
            .unwrap_or_else(crate::settings_file::default_lane_agent);
        let target_agent = agent.unwrap_or(fallback_agent.as_str());
        if crate::conversation::EngineKind::from_agent(target_agent).is_none() {
            return Err(format!(
                "conversation_session_create: 未知の agent です（addr={addr}, agent={target_agent}）"
            ));
        }
    }
    super::lane::lifecycle::ensure_lightweight_sub_adopted(
        state,
        &addr,
        agent,
        Some(crate::lane::session_registry::SessionMode::Gui),
    )
    .await?;
    let key = state
        .lane_pool
        .read()
        .await
        .create_chat_session(&addr, agent, focus)
        .map_err(|e| format!("conversation_session_create: {e}"))?;
    state.reconcile_lane(&addr).await;
    super::lane::lifecycle::emit_lane_update(state, &addr).await;
    Ok(serde_json::json!({"status": "ok", "lane": lane, "session": key}))
}

/// 会話を分岐して開く。`target` は `session`（既定。同じ lane の新しい chat session）か `lane`
/// （新しい worktree の Sub-lane の root session）。`message_id` はその応答を含む turn の直後、
/// 省略は最新の位置。未 commit の変更は新しい worktree に写さない。
pub(crate) async fn handle_conversation_session_fork(
    state: &Arc<RepoState>,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    const METHOD: &str = "conversation_session_fork";
    let text = |key: &str| {
        payload
            .get(key)
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    let lane = text("lane").ok_or_else(|| format!("{METHOD}: lane 未指定"))?;
    let session = super::unison_server::payload_session_key(METHOD, &payload)?;
    let message_id = text("message_id");
    let addr = crate::repo::lane::parse_address(&lane)
        .ok_or_else(|| format!("{METHOD}: lane パース失敗: {lane}"))?;
    let source = state
        .lane_pool
        .read()
        .await
        .resolve_chat_session(&addr, session)
        .map_err(|e| format!("{METHOD}: {e}"))?;
    if source.agent != crate::conversation::EngineKind::Agy.agent_name() {
        return Err(format!(
            "{METHOD}: {} の会話は分岐できません（agy だけ対応）",
            source.agent
        ));
    }
    // console 側の agy が会話を進めている最中かどうかは分からない。
    if source.mode != crate::lane::session_registry::SessionMode::Gui {
        return Err(format!(
            "{METHOD}: chat（gui）で開いている会話だけ分岐できます"
        ));
    }
    match text("target").as_deref().unwrap_or("session") {
        "session" => {
            let key = fork_to_session(state, &addr, &source, message_id.as_deref())
                .await
                .map_err(|e| format!("{METHOD}: {e}"))?;
            Ok(serde_json::json!({"status": "ok", "lane": lane, "session": key}))
        }
        "lane" => {
            let info = fork_to_lane(state, &addr, &source, message_id, text("name"))
                .await
                .map_err(|e| format!("{METHOD}: {e}"))?;
            Ok(serde_json::json!({
                "status": "ok",
                "lane": info.address.to_string(),
                "session": 1,
            }))
        }
        other => Err(format!("{METHOD}: target は session か lane です: {other}")),
    }
}

/// 分岐元の chat の engine。止まっていれば起こし、分岐したい会話を開いていることを確かめる。
///
/// 起こした engine が会話を読み込めないと、新規の会話に切り替わる（chat に `Notice` が出る）。
/// そのまま分岐すると、空の会話を「分岐した」と見せてしまう。
async fn fork_source(
    state: &RepoState,
    addr: &crate::repo::lane::LaneAddress,
    source: &crate::repo::lane::pool::ResolvedSession,
) -> Result<(crate::conversation::AcpConfigHandle, Option<String>), String> {
    let handle = {
        let mut pool = state.lane_pool.write().await;
        pool.ensure_chat_engine_reported(addr, Some(source.key), &state.topic_router)
            .await
            .map_err(|e| e.to_string())?;
        pool.intent_config_handle(crate::conversation::EngineKind::Agy, addr, source.key)?
    };
    let latest_reply = handle.latest_reply_id().await?;
    let opened = state
        .lane_pool
        .read()
        .await
        .resolve_chat_session(addr, Some(source.key))
        .map_err(|e| e.to_string())?
        .conversation;
    if source.conversation.is_some() && opened != source.conversation {
        return Err("元の会話を開けず、新しい会話に切り替わりました。分岐していません".into());
    }
    if handle.is_busy() {
        return Err("応答の途中です。終わってから分岐してください".into());
    }
    Ok((handle, latest_reply))
}

async fn fork_to_session(
    state: &RepoState,
    addr: &crate::repo::lane::LaneAddress,
    source: &crate::repo::lane::pool::ResolvedSession,
    message_id: Option<&str>,
) -> Result<crate::lane::session_registry::SessionKey, String> {
    let (handle, _) = fork_source(state, addr, source).await?;
    let conversation = handle.fork(message_id).await?;
    let key = state
        .lane_pool
        .read()
        .await
        .create_forked_session(addr, source, &conversation)
        .map_err(|e| e.to_string())?;
    state.reconcile_lane(addr).await;
    super::lane::lifecycle::emit_lane_update(state, addr).await;
    Ok(key)
}

async fn fork_to_lane(
    state: &Arc<RepoState>,
    addr: &crate::repo::lane::LaneAddress,
    source: &crate::repo::lane::pool::ResolvedSession,
    message_id: Option<String>,
    name: Option<String>,
) -> Result<crate::repo::lane::LaneInfo, String> {
    use crate::conversation::{AcpEngine, AcpHostConfig};
    use crate::repo::lane::lifecycle::{ForkSeed, build_create_lane_req, create_forked_sub};

    let conversation = source
        .conversation
        .clone()
        .ok_or("まだ会話がありません。発言してから分岐してください")?;
    let (_, latest_reply) = fork_source(state, addr, source).await?;
    // worktree を用意する間も、元の chat には発言できる。「最新」のまま頼むと、その分や答えの途中まで
    // 写るので、押した時点の応答に固定する（id を指定した分岐は、応答の途中でも位置がずれない。実測）。
    let message_id = message_id.or(latest_reply).ok_or(
        "最後の発話に本文の応答がないため、分岐する位置を決められません。前の応答の「ここから Fork」を使ってください",
    )?;
    let taken: std::collections::HashSet<String> = state
        .lane_pool
        .read()
        .await
        .list()
        .into_iter()
        .map(|lane| lane.address.name)
        .collect();
    let name = match name {
        Some(name) => name,
        None => {
            let (base, repo) = (addr.name.clone(), std::path::PathBuf::from(&state.repo_dir));
            tokio::task::spawn_blocking(move || {
                fork_lane_name(&base, |name| {
                    taken.contains(name) || crate::lane::commands::sub_name_in_use(&repo, name)
                })
            })
            .await
            .map_err(|e| e.to_string())?
        }
    };
    let branch = crate::lane::config::default_branch_for(&name);
    let req = build_create_lane_req(&name, &branch, &source.agent);
    let (repo, lane_label) = (addr.repo.clone(), name);
    let seed = ForkSeed {
        settings: source.settings.clone(),
        fork: Box::new(move |cwd| {
            Box::pin(crate::conversation::acp_host::fork_into(
                AcpHostConfig {
                    engine: AcpEngine::Agy,
                    cwd,
                    repo,
                    lane: lane_label.clone(),
                    lane_label,
                    session_key: 1,
                    session_id: None,
                    config_intent: Vec::new(),
                    additional_directories: Vec::new(),
                },
                conversation,
                Some(message_id),
            ))
        }),
    };
    create_forked_sub(state, req, seed).await
}

/// 分岐先の lane 名: `<元の lane>-fork`、使われていれば `-fork-2` から。分岐の分岐でも後ろを重ねない。
/// lead は予約名なので `chat-fork` にする。
fn fork_lane_name(source: &str, in_use: impl Fn(&str) -> bool) -> String {
    let slug: String = source
        .to_ascii_lowercase()
        .replace('_', "-")
        .trim_start_matches('-')
        .to_string();
    let stem = match slug.rsplit_once("-fork") {
        Some((stem, rest))
            if !stem.is_empty()
                && (rest.is_empty()
                    || rest
                        .strip_prefix('-')
                        .is_some_and(|n| n.parse::<u32>().is_ok())) =>
        {
            stem
        }
        _ => &slug,
    };
    let stem = if stem.is_empty() || stem == crate::repo::lane::ROOT_LANE_NAME {
        "chat"
    } else {
        stem
    };
    let first = format!("{stem}-fork");
    if !in_use(&first) {
        return first;
    }
    (2..)
        .map(|n| format!("{first}-{n}"))
        .find(|name| !in_use(name))
        .expect("番号は尽きない")
}

pub(crate) async fn handle_conversation_session_focus(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let lane = payload.get("lane").and_then(|v| v.as_str()).unwrap_or("");
    if lane.is_empty() {
        return Err("conversation_session_focus: lane 未指定".to_string());
    }
    let session =
        super::unison_server::payload_session_key("conversation_session_focus", &payload)?
            .ok_or_else(|| "conversation_session_focus: session 未指定".to_string())?;
    let addr = crate::repo::lane::parse_address(lane)
        .ok_or_else(|| format!("conversation_session_focus: lane パース失敗: {lane}"))?;
    super::lane::lifecycle::ensure_lightweight_sub_adopted(
        state,
        &addr,
        None,
        Some(crate::lane::session_registry::SessionMode::Gui),
    )
    .await?;
    state
        .lane_pool
        .read()
        .await
        .focus_chat_session(&addr, session)
        .map_err(|e| format!("conversation_session_focus: {e}"))?;
    state.reconcile_lane(&addr).await;
    {
        // reconcile の後に置く: 先に起こすと mode=Chat でない session の engine として畳まれ得る。
        let mut pool = state.lane_pool.write().await;
        if let Err(e) = pool
            .ensure_chat_engine_reported(&addr, Some(session), &state.topic_router)
            .await
        {
            tracing::debug!("conversation_session_focus: eager spawn せず（{e}）");
        }
    }
    super::lane::lifecycle::emit_lane_update(state, &addr).await;
    Ok(serde_json::json!({"status": "ok", "lane": lane, "session": session}))
}

pub(crate) async fn handle_conversation_session_remove(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let lane = payload.get("lane").and_then(|v| v.as_str()).unwrap_or("");
    if lane.is_empty() {
        return Err("conversation_session_remove: lane 未指定".to_string());
    }
    let session =
        super::unison_server::payload_session_key("conversation_session_remove", &payload)?
            .ok_or_else(|| "conversation_session_remove: session 未指定".to_string())?;
    let addr = crate::repo::lane::parse_address(lane)
        .ok_or_else(|| format!("conversation_session_remove: lane パース失敗: {lane}"))?;
    super::lane::lifecycle::ensure_lightweight_sub_adopted(
        state,
        &addr,
        None,
        Some(crate::lane::session_registry::SessionMode::Gui),
    )
    .await?;
    let focused = match state.lane_pool.read().await.remove_session(&addr, session) {
        Ok(f) => Some(f),
        Err(e) if is_session_not_found(&e) => {
            tracing::info!(
                "session remove: addr={addr} session={session} は既に無い（冪等に成功、名簿を再 push）"
            );
            None
        }
        Err(e) => return Err(format!("conversation_session_remove: {e:#}")),
    };
    state.reconcile_lane(&addr).await;
    // replay の破棄は reconcile の後。slot が生きている間に消すと `PtySlot::drop` の最終 flush で復活する。
    state
        .lane_pool
        .read()
        .await
        .discard_session_traces(&addr, session);
    super::lane::lifecycle::emit_lane_update(state, &addr).await;
    Ok(serde_json::json!({
        "status": if focused.is_some() { "ok" } else { "absent" },
        "lane": lane,
        "session": session,
        "focused": focused,
    }))
}

fn is_session_not_found(e: &anyhow::Error) -> bool {
    e.chain()
        .filter_map(|c| c.downcast_ref::<std::io::Error>())
        .any(|io| io.kind() == std::io::ErrorKind::NotFound)
}

pub(crate) async fn handle_conversation_session_new_root(
    state: &Arc<RepoState>,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let lane = payload.get("lane").and_then(|v| v.as_str()).unwrap_or("");
    if lane.is_empty() {
        return Err("conversation_session_new_root: lane 未指定".to_string());
    }
    let addr = crate::repo::lane::parse_address(lane)
        .ok_or_else(|| format!("conversation_session_new_root: lane パース失敗: {lane}"))?;
    let agent_override = payload.get("agent").and_then(|v| v.as_str());
    super::lane::lifecycle::ensure_lightweight_sub_adopted(
        state,
        &addr,
        agent_override,
        Some(crate::lane::session_registry::SessionMode::Gui),
    )
    .await?;
    let key = state
        .lane_pool
        .read()
        .await
        .create_root_session(&addr, agent_override)
        .map_err(|e| format!("conversation_session_new_root: {e}"))?;
    state.reconcile_lane(&addr).await;
    super::lane::lifecycle::emit_lane_update(state, &addr).await;
    Ok(serde_json::json!({"status": "ok", "lane": lane, "session": key}))
}

pub(crate) async fn handle_conversation_session_switch_root(
    state: &Arc<RepoState>,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let lane = payload.get("lane").and_then(|v| v.as_str()).unwrap_or("");
    if lane.is_empty() {
        return Err("conversation_session_switch_root: lane 未指定".to_string());
    }
    let key = payload
        .get("session")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| "conversation_session_switch_root: session 未指定".to_string())?
        as crate::lane::session_registry::SessionKey;
    let addr = crate::repo::lane::parse_address(lane)
        .ok_or_else(|| format!("conversation_session_switch_root: lane パース失敗: {lane}"))?;
    super::lane::lifecycle::ensure_lightweight_sub_adopted(
        state,
        &addr,
        None,
        Some(crate::lane::session_registry::SessionMode::Gui),
    )
    .await?;
    state
        .lane_pool
        .read()
        .await
        .switch_root_session(&addr, key)
        .map_err(|e| format!("conversation_session_switch_root: {e}"))?;
    state.reconcile_lane(&addr).await;
    super::lane::lifecycle::emit_lane_update(state, &addr).await;
    Ok(serde_json::json!({"status": "ok", "lane": lane, "session": key}))
}

/// `title` は string（空白のみ・空は解除）か null（解除）。キー自体の欠落は誤呼び出しとして弾く。
fn payload_session_title(payload: &serde_json::Value) -> Result<Option<&str>, String> {
    match payload.get("title") {
        None => Err("session_set_title: title 未指定（解除は null か空文字）".to_string()),
        Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(s)) => Ok(Some(s.as_str())),
        Some(v) => Err(format!(
            "session_set_title: title が文字列ではありません: {v}"
        )),
    }
}

/// pool に居ない、disk 上の sub（`build_lanes_snapshot` が placeholder で載せる lane）か。
fn is_disk_only_sub(state: &RepoState, addr: &crate::repo::lane::LaneAddress) -> bool {
    super::lane::lifecycle::find_adoptable_lightweight_sub(state, addr).is_some()
}

pub(crate) async fn handle_session_set_title(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let lane = payload.get("lane").and_then(|v| v.as_str()).unwrap_or("");
    if lane.is_empty() {
        return Err("session_set_title: lane 未指定".to_string());
    }
    let session = super::unison_server::payload_session_key("session_set_title", &payload)?;
    let title = payload_session_title(&payload)?;
    let addr = crate::repo::lane::parse_address(lane)
        .ok_or_else(|| format!("session_set_title: lane パース失敗: {lane}"))?;
    let in_pool = state.lane_pool.read().await.get(&addr).is_some();
    let (key, title) = if in_pool {
        state
            .lane_pool
            .read()
            .await
            .set_session_title(&addr, session, title)
            .map_err(|e| format!("session_set_title: {e}"))?
    } else if is_disk_only_sub(state, &addr) {
        // engine を持たない軽量 worktree は pool に居ないが、snapshot には registry から載る。
        // 表示名だけなので pool を介さず registry に直接書く（既定 agent は snapshot の placeholder と同じ）。
        crate::lane::session_registry::set_title(
            &addr.repo,
            crate::repo::agent_spawner::lane_label(&addr),
            &crate::settings_file::default_lane_agent(),
            session,
            title,
        )
        .map_err(|e| format!("session_set_title: session 名の保存に失敗（addr={addr}）: {e}"))?
    } else {
        return Err(format!("session_set_title: Lane not found: {addr}"));
    };
    if in_pool {
        // 表示名だけの変更なので reconcile は要らない。registry から再投影した lane を push する。
        super::lane::lifecycle::emit_lane_update(state, &addr).await;
        state.lane_pool.read().await.sync_claude_title(&addr, key);
    } else if let Err(e) = state
        .system_event_tx
        .send(super::lane::SystemEvent::LanesProjectionChanged)
    {
        tracing::debug!("session_set_title: snapshot 再配信の合図を送れず（購読者なし）: {e}");
    }
    Ok(serde_json::json!({
        "ok": true,
        "lane": addr.canonical(),
        "session": key,
        "title": title,
    }))
}

fn parse_image_inputs(raw: Option<&serde_json::Value>) -> Vec<crate::conversation::ImageInput> {
    let Some(arr) = raw.and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let media_type = item.get("media_type")?.as_str()?;
            let data = item.get("data")?.as_str()?;
            if media_type.is_empty() || data.is_empty() {
                return None;
            }
            Some(crate::conversation::ImageInput {
                media_type: media_type.to_string(),
                data_base64: data.to_string(),
            })
        })
        .collect()
}

/// payload の `files`（`[{path, media_type}]`）を、session の engine の決まりで確かめて読む。
async fn load_files(
    state: &RepoState,
    lane: &str,
    session: Option<crate::lane::session_registry::SessionKey>,
    images: &[crate::conversation::ImageInput],
    raw: Option<&serde_json::Value>,
) -> Result<Vec<crate::conversation::LoadedFile>, String> {
    let files: Vec<crate::conversation::FileInput> = match raw {
        None | Some(serde_json::Value::Null) => return Ok(Vec::new()),
        Some(raw) => serde_json::from_value(raw.clone())
            .map_err(|e| format!("conversation_submit: files が不正です: {e}"))?,
    };
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let addr = crate::repo::lane::parse_address(lane)
        .ok_or_else(|| format!("conversation_submit: lane パース失敗: {lane}"))?;
    let agent = state
        .lane_pool
        .read()
        .await
        .resolve_chat_session(&addr, session)
        .map_err(|e| format!("conversation_submit: {e}"))?
        .agent;
    let support = crate::conversation::EngineKind::from_agent(&agent)
        .and_then(crate::conversation::EngineKind::attachment_support)
        .ok_or_else(|| format!("{agent} はファイルの添付に対応していません"))?;
    let images = images.to_vec();
    tokio::task::spawn_blocking(move || support.load(&images, &files))
        .await
        .map_err(|e| format!("conversation_submit: 添付の読み込みに失敗: {e}"))?
}

/// 頼んだ権限 mode が効いているかと、ファイルつきの発話の添付を受け付けるかを、送る前に確かめる
/// （画像だけの発話の添付は見ない）。
///
/// 送ってからの失敗は engine の作り直しにつながり（[`ensure_and_submit_chat`]）、走っている turn を
/// 巻き込む。起動の途中なら確定を待つので、pool の lock は持たない。
async fn check_before_submit(
    state: &RepoState,
    addr: &crate::repo::lane::LaneAddress,
    session: Option<crate::lane::session_registry::SessionKey>,
    media: crate::conversation::SubmitMedia<'_>,
) -> Result<(), String> {
    use crate::conversation::EngineKind;
    let handle = {
        let pool = state.lane_pool.read().await;
        let resolved = pool
            .resolve_chat_session(addr, session)
            .map_err(|e| e.to_string())?;
        match EngineKind::from_agent(&resolved.agent) {
            Some(kind @ (EngineKind::Agy | EngineKind::Muse)) => {
                Some(pool.intent_config_handle(kind, addr, resolved.key)?)
            }
            _ if media.files.is_empty() => None,
            _ => Some(pool.intent_config_handle(EngineKind::Agy, addr, resolved.key)?),
        }
    };
    let Some(handle) = handle else {
        return Ok(());
    };
    handle.check_mode().await?;
    if media.files.is_empty() {
        return Ok(());
    }
    handle.check_media(media).await
}

pub(crate) async fn ensure_and_submit_chat(
    state: &RepoState,
    ctx: &str,
    lane: &str,
    session: Option<crate::lane::session_registry::SessionKey>,
    prompt: &str,
    media: crate::conversation::SubmitMedia<'_>,
    origin: crate::conversation::SubmitOrigin<'_>,
) -> Result<(), String> {
    let addr = crate::repo::lane::parse_address(lane)
        .ok_or_else(|| format!("{ctx}: lane パース失敗: {lane}"))?;

    state
        .lane_pool
        .write()
        .await
        .ensure_chat_engine_reported(&addr, session, &state.topic_router)
        .await
        .map_err(|e| format!("{ctx}: {e}"))?;
    check_before_submit(state, &addr, session, media).await?;

    let submit_result = state
        .lane_pool
        .read()
        .await
        .submit_identified_chat(&addr, session, prompt, media, origin)
        .await;
    if let Err(e) = submit_result {
        if e.downcast_ref::<crate::conversation::codex_host::CodexSelectionRejected>()
            .is_some()
        {
            return Err(format!("{ctx}: {e}"));
        }
        tracing::warn!("{ctx} 失敗 → engine 再起動して retry: {e}");
        {
            let mut pool = state.lane_pool.write().await;
            pool.drop_chat_engine(&addr, session);
            pool.ensure_chat_engine_reported(&addr, session, &state.topic_router)
                .await
                .map_err(|e| format!("{ctx}: engine 再起動失敗: {e}"))?;
        }
        check_before_submit(state, &addr, session, media).await?;
        state
            .lane_pool
            .read()
            .await
            .submit_identified_chat(&addr, session, prompt, media, origin)
            .await
            .map_err(|e| format!("{ctx} 失敗（retry 後）: {e}"))?;
    }
    Ok(())
}

/// replay はここで撃たない。client が購読してから demand で撃つ（非 retained topic なので購読前に撃つと落ちる）。
async fn apply_session_mode(
    state: &RepoState,
    lane: &str,
    addr: &crate::repo::lane::LaneAddress,
    session: crate::lane::session_registry::SessionKey,
    mode: crate::lane::session_registry::SessionMode,
) -> Result<serde_json::Value, String> {
    state
        .lane_pool
        .read()
        .await
        .set_session_mode(addr, session, mode)
        .map_err(|e| format!("session_set_mode 失敗: {e}"))?;
    state.reconcile_lane(addr).await;
    {
        let mut pool = state.lane_pool.write().await;
        if mode == crate::lane::session_registry::SessionMode::Gui
            && let Err(e) = pool
                .ensure_chat_engine_reported(addr, Some(session), &state.topic_router)
                .await
        {
            tracing::warn!(
                "session_set_mode: eager chat engine spawn 失敗（submit で再試行）: {e}"
            );
        }
    }
    super::lane::lifecycle::emit_lane_update(state, addr).await;
    Ok(serde_json::json!({
        "status": "ok", "lane": lane, "session": session, "mode": mode.as_str()
    }))
}

pub(crate) async fn handle_session_set_mode(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let lane = payload.get("lane").and_then(|v| v.as_str()).unwrap_or("");
    if lane.is_empty() {
        return Err("session_set_mode: lane 未指定".to_string());
    }
    let session = super::unison_server::payload_session_key("session_set_mode", &payload)?
        .ok_or_else(|| "session_set_mode: session 未指定（root 決め打ちにしない）".to_string())?;
    let mode_str = payload.get("mode").and_then(|v| v.as_str()).unwrap_or("");
    let mode = crate::lane::session_registry::SessionMode::parse(mode_str)
        .ok_or_else(|| format!("session_set_mode: mode 不正: {mode_str:?}（tui|gui）"))?;
    let addr = crate::repo::lane::parse_address(lane)
        .ok_or_else(|| format!("session_set_mode: lane パース失敗: {lane}"))?;
    if !state.lane_pool.read().await.contains(&addr) && is_disk_only_sub(state, &addr) {
        let lane_label = crate::repo::agent_spawner::lane_label(&addr);
        let default_agent = crate::lane::agent_store::last(&addr.repo, &addr.name)
            .unwrap_or_else(crate::settings_file::default_lane_agent);
        let reg = crate::lane::session_registry::load(&addr.repo, lane_label, &default_agent);
        let Some(entry) = reg.sessions.iter().find(|s| s.key == session) else {
            return Err(format!(
                "session_set_mode 失敗: session が存在しません（addr={addr}, session={session}）"
            ));
        };
        if mode == crate::lane::session_registry::SessionMode::Gui
            && !crate::conversation::EngineKind::from_agent(&entry.agent)
                .is_some_and(crate::conversation::EngineKind::chat_capable)
        {
            return Err(format!(
                "session_set_mode 失敗: gui（chat）は gui host を持つ engine の session のみ（addr={addr}, session={session}, agent={}）",
                entry.agent
            ));
        }
    }
    super::lane::lifecycle::ensure_lightweight_sub_adopted(state, &addr, None, Some(mode)).await?;
    apply_session_mode(state, lane, &addr, session, mode).await
}

pub(crate) async fn handle_session_now(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let lane = payload.get("lane").and_then(|v| v.as_str()).unwrap_or("");
    if lane.is_empty() {
        return Err("session_now: lane 未指定".to_string());
    }
    let text = payload
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if text.is_empty() {
        return Err("session_now: text が空です".to_string());
    }
    let addr = crate::repo::lane::parse_address(lane)
        .ok_or_else(|| format!("session_now: lane パース失敗: {lane}"))?;
    // route には parse で正規化した canonical を流す。env 由来の旧名 lane を流すと GUI の now-line が
    // 一致せず無音で表示されない。
    let lane = addr.canonical();
    let session = match payload.get("session").and_then(serde_json::Value::as_u64) {
        Some(s) => s as crate::lane::session_registry::SessionKey,
        None => crate::lane::session_registry::load(&addr.repo, &addr.name, "claude").root,
    };
    state.topic_router.conversation_progress.observe(
        &lane,
        session,
        &crate::conversation::ConversationEvent::NowLine {
            text: text.to_string(),
        },
    );
    state
        .topic_router
        .route(crate::protocol::RepoMessage::ConversationEvent {
            lane: lane.clone(),
            session,
            event: crate::conversation::ConversationEvent::NowLine {
                text: text.to_string(),
            },
            context_breakdown: Vec::new(),
            checkpoint: None,
        })
        .await;
    Ok(serde_json::json!({ "ok": true, "lane": lane, "session": session }))
}

pub(crate) async fn handle_conversation_set_settings(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    use crate::conversation::EngineSettings;

    let lane = payload.get("lane").and_then(|v| v.as_str()).unwrap_or("");
    if lane.is_empty() {
        return Err("conversation_set_settings: lane 未指定".to_string());
    }
    let session = super::unison_server::payload_session_key("conversation_set_settings", &payload)?
        .ok_or_else(|| {
            "conversation_set_settings: session 未指定（root 決め打ちにしない）".to_string()
        })?;
    let settings: Option<EngineSettings> = match payload.get("settings") {
        None | Some(serde_json::Value::Null) => None,
        Some(v) => Some(
            serde_json::from_value(v.clone())
                .map_err(|e| format!("conversation_set_settings: settings が不正: {e}"))?,
        ),
    };
    if let Some(s) = &settings {
        s.validate_shape()
            .map_err(|e| format!("conversation_set_settings: {e}"))?;
    }
    let addr = crate::repo::lane::parse_address(lane)
        .ok_or_else(|| format!("conversation_set_settings: lane パース失敗: {lane}"))?;
    let preferred_agent = settings.as_ref().map(|s| s.kind().agent_name());
    super::lane::lifecycle::ensure_lightweight_sub_adopted(
        state,
        &addr,
        preferred_agent,
        Some(crate::lane::session_registry::SessionMode::Gui),
    )
    .await?;

    // 応答待ちの間 pool の lock を握らないよう、write lock を取る下の腕より前で分ける。
    if let Some(
        desired @ (EngineSettings::Agy(_) | EngineSettings::Muse(_) | EngineSettings::Bokka(_)),
    ) = &settings
    {
        let result = apply_acp_intent_settings(state, &addr, session, desired).await;
        super::lane::lifecycle::emit_lane_update(state, &addr).await;
        tracing::info!(
            "conversation_set_settings: lane={lane} session={session} ({})",
            desired.kind().agent_name()
        );
        return result
            .map(|()| serde_json::json!({"status": "ok", "lane": lane, "session": session}))
            .map_err(|e| format!("conversation_set_settings: {e}"));
    }

    if let Some(EngineSettings::Grok(desired)) = &settings {
        let handle = state
            .lane_pool
            .read()
            .await
            .grok_config_handle(&addr, session)?;
        let result = handle.apply_grok(desired).await;
        if result.is_ok() {
            // Grok の選択は Grok が覚えるので、普段は台帳に残さない。既定プロファイルで始めた session だけは
            // 台帳に最初の値があるので、休眠中に古い model を表示しないよう揃える。
            let saved = crate::lane::session_registry::update_settings(
                &addr.repo,
                crate::repo::agent_spawner::lane_label(&addr),
                "grok",
                session,
                |current| {
                    let mut next = current.and_then(EngineSettings::grok).cloned()?;
                    next.model = desired.model.clone().or(next.model);
                    next.reasoning_effort =
                        desired.reasoning_effort.clone().or(next.reasoning_effort);
                    Some(EngineSettings::Grok(next))
                },
            );
            if let Err(e) = saved {
                tracing::warn!("grok の設定の永続失敗（lane={lane}, session={session}）: {e}");
            }
        }
        super::lane::lifecycle::emit_lane_update(state, &addr).await;
        return result.map(|()| serde_json::json!({"status":"ok", "lane":lane, "session":session}));
    }

    if matches!(settings, Some(EngineSettings::Claude(_)) | None) {
        let live_claude = {
            let pool = state.lane_pool.read().await;
            if let Some(info) = pool.get(&addr) {
                let lane_label = crate::repo::agent_spawner::lane_label(&addr).to_string();
                let default_agent = info.agent.clone();
                let reg =
                    crate::lane::session_registry::load(&addr.repo, &lane_label, &default_agent);
                let is_claude = reg
                    .sessions
                    .iter()
                    .find(|s| s.key == session)
                    .is_some_and(|s| s.agent == "claude");
                if is_claude {
                    pool.claude_live_config_handle(&addr, session)
                        .map(|handle| (handle, lane_label, default_agent))
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some((handle, lane_label, default_agent)) = live_claude {
            let (apply_outcome, updated_init) = {
                // pool の lock を手放した上で host 単位の非同期 gate を取り、current 読取〜engine 適用〜永続化を直列化する。
                let _apply_guard = handle.lock_apply().await;
                let prev_init = handle.session_init();
                let reg =
                    crate::lane::session_registry::load(&addr.repo, &lane_label, &default_agent);
                let current = reg
                    .sessions
                    .iter()
                    .find(|s| s.key == session)
                    .and_then(|s| s.settings.as_ref())
                    .and_then(EngineSettings::claude)
                    .cloned()
                    .unwrap_or_default();
                let desired = settings
                    .as_ref()
                    .and_then(EngineSettings::claude)
                    .cloned()
                    .unwrap_or_default();
                let outcome = match handle.apply_settings(&current, &desired).await {
                    Ok(applied_claude) => {
                        let next_persisted =
                            if settings.is_none() && applied_claude == Default::default() {
                                None
                            } else {
                                Some(EngineSettings::Claude(applied_claude))
                            };
                        crate::lane::session_registry::set_settings(
                            &addr.repo,
                            &lane_label,
                            &default_agent,
                            session,
                            next_persisted.clone(),
                        )
                        .map(|_| next_persisted)
                        .map_err(|e| {
                            tracing::warn!(
                                "conversation_set_settings: engine 適用後の registry 永続に失敗（lane={lane}, session={session}）: {e}"
                            );
                            format!("conversation_set_settings: 永続失敗: {e}")
                        })
                    }
                    Err(e) => Err(format!("conversation_set_settings: {e}")),
                };
                let after_init = handle.session_init();
                let changed_init = (after_init != prev_init).then_some(after_init).flatten();
                (outcome, changed_init)
            };
            // `claude -p` は起動時に一度しか `system/init` を出さないため、`set_model` 応答の解決済みモデルを
            // `SessionInit` に反映し、`conversation_progress` や `in_flight` をリセットしないよう topic_router へ直接流す。
            if let Some(event) = updated_init {
                state
                    .topic_router
                    .route(crate::protocol::RepoMessage::ConversationEvent {
                        lane: addr.canonical(),
                        session,
                        event,
                        context_breakdown: Vec::new(),
                        checkpoint: None,
                    })
                    .await;
            }
            let persisted = apply_outcome?;
            super::lane::lifecycle::emit_lane_update(state, &addr).await;
            tracing::info!(
                "conversation_set_settings: lane={lane} session={session} (claude live)"
            );
            return Ok(
                serde_json::json!({"status": "ok", "lane": lane, "session": session, "settings": persisted}),
            );
        }
    }

    let applied = {
        let mut pool = state.lane_pool.write().await;
        let info = pool
            .get(&addr)
            .ok_or_else(|| format!("conversation_set_settings: Lane not found: {lane}"))?;
        let lane_label = crate::repo::agent_spawner::lane_label(&addr).to_string();
        let default_agent = info.agent.clone();
        match settings {
            Some(EngineSettings::Codex(selection)) => {
                let config = pool.configure_codex(&addr, session, selection)?;
                serde_json::json!({"status":"ok","codex_config":config})
            }
            Some(
                EngineSettings::Agy(_)
                | EngineSettings::Muse(_)
                | EngineSettings::Bokka(_)
                | EngineSettings::Grok(_),
            ) => {
                unreachable!("ACP の設定は lock の前で処理済み")
            }
            Some(EngineSettings::Claude(_)) | Some(EngineSettings::Vpcode(_)) | None => {
                let reg =
                    crate::lane::session_registry::load(&addr.repo, &lane_label, &default_agent);
                let target_entry = reg.sessions.iter().find(|s| s.key == session);
                // null を送っても消す intent が無く respawn だけが走る（Codex なら runtime 設定が飛ぶ）ので弾く。
                if settings.is_none() {
                    let agent = target_entry.map(|s| s.agent.as_str()).unwrap_or("");
                    if !crate::conversation::EngineKind::from_agent(agent)
                        .is_some_and(crate::conversation::EngineKind::takes_model_intent)
                    {
                        return Err(format!(
                            "conversation_set_settings: {agent} の settings は VP からは戻せません（lane={lane}, session={session}）"
                        ));
                    }
                }
                let normalized_settings = match (&settings, target_entry) {
                    (Some(EngineSettings::Claude(desired)), Some(entry))
                        if entry.agent == "claude" =>
                    {
                        let next = if let Some(catalog) = pool.claude_catalog(&addr) {
                            let current = entry.settings.as_ref().and_then(EngineSettings::claude);
                            catalog
                                .normalize_desired(current, desired)
                                .map_err(|e| format!("conversation_set_settings: {e}"))?
                        } else {
                            desired.normalized()
                        };
                        Some(EngineSettings::Claude(next))
                    }
                    _ => settings.clone(),
                };
                let changed = crate::lane::session_registry::set_settings(
                    &addr.repo,
                    &lane_label,
                    &default_agent,
                    session,
                    normalized_settings.clone(),
                )
                .map_err(|e| format!("conversation_set_settings: 永続失敗: {e}"))?;
                if changed
                    && pool.drop_chat_engine(&addr, Some(session))
                    && let Err(e) = pool
                        .ensure_chat_engine_reported(&addr, Some(session), &state.topic_router)
                        .await
                {
                    tracing::warn!(
                        "conversation_set_settings: engine 再 spawn 失敗（submit で再試行）: {e}"
                    );
                }
                serde_json::json!({"status": "ok", "lane": lane, "session": session, "settings": normalized_settings})
            }
        }
    };
    // 撃たないと次の定期 snapshot まで GUI が古い intent を見続け、続く変更で他方を上書きする。
    super::lane::lifecycle::emit_lane_update(state, &addr).await;
    tracing::info!("conversation_set_settings: lane={lane} session={session}");
    Ok(applied)
}

/// model の切替で thought_level が既定に戻ることがあるので、当てるたびに engine の現在値へ揃える。
fn bokka_explicit_model_resync(
    explicit_model: Option<&str>,
    options: &[crate::conversation::acp_config::AcpConfigOption],
) -> Option<String> {
    let explicit = explicit_model?;
    let model_opt = options.iter().find(|o| o.id == "model")?;
    let still_available = model_opt.choices.iter().any(|c| c.value == explicit);
    if still_available && model_opt.current_value != explicit {
        Some(explicit.to_string())
    } else {
        None
    }
}

/// GUI は 1 軸だけ変えても全軸の現在値を送る。頼んだ mode が効いていない間は、ほかの軸の変更に
/// 付いてきた現在値を「利用者が mode を選び直した」と取り違えない。
fn without_echoed_mode(
    pairs: Vec<(String, String)>,
    options: &[crate::conversation::acp_config::AcpConfigOption],
) -> Vec<(String, String)> {
    let is_current = |(id, value): &(String, String)| {
        options
            .iter()
            .any(|o| o.id == *id && o.current_value == *value)
    };
    let changes_another = pairs.iter().any(|p| p.0 != "mode" && !is_current(p));
    pairs
        .into_iter()
        .filter(|p| !(changes_another && p.0 == "mode" && is_current(p)))
        .collect()
}

async fn apply_acp_intent_settings(
    state: &RepoState,
    addr: &crate::repo::lane::LaneAddress,
    session: crate::lane::session_registry::SessionKey,
    desired: &crate::conversation::EngineSettings,
) -> Result<(), String> {
    use crate::conversation::EngineSettings;

    let lane_label = crate::repo::agent_spawner::lane_label(addr).to_string();
    let (handle, default_agent) = {
        let pool = state.lane_pool.read().await;
        let info = pool
            .get(addr)
            .ok_or_else(|| format!("Lane not found: {addr}"))?;
        (
            pool.intent_config_handle(desired.kind(), addr, session)?,
            info.agent.clone(),
        )
    };
    let pairs = match desired {
        EngineSettings::Agy(s) => s.config_pairs(),
        EngineSettings::Muse(s) => s.config_pairs(),
        EngineSettings::Bokka(s) => s.config_pairs(),
        _ => return Err("ACP intent settings required".into()),
    };
    let pairs = match handle.unverified_mode() {
        Some(_) => without_echoed_mode(pairs, &handle.options().unwrap_or_default()),
        None => pairs,
    };
    for (config_id, value) in pairs {
        let mut options = handle.set(&config_id, &value).await?;
        // Stage 1 SessionFile 復元直後等で engine 側の model_explicit が false のままだと、
        // 単軸の profile 切替で preferred_model へ流れてしまう場合がある。
        // session_registry 上に明示 model 意図があり有効候補に残っているなら再同期して守る。
        if desired.bokka().is_some_and(|b| b.model.is_none()) && config_id == "profile" {
            let explicit_model =
                crate::lane::session_registry::load(&addr.repo, &lane_label, &default_agent)
                    .sessions
                    .iter()
                    .find(|s| s.key == session)
                    .and_then(|s| s.settings.as_ref())
                    .and_then(EngineSettings::bokka)
                    .and_then(|b| b.model.clone());
            if let Some(model_to_restore) =
                bokka_explicit_model_resync(explicit_model.as_deref(), &options)
            {
                options = handle.set("model", &model_to_restore).await?;
            }
        }
        crate::lane::session_registry::update_settings(
            &addr.repo,
            &lane_label,
            &default_agent,
            session,
            |current| {
                if matches!(desired, EngineSettings::Bokka(_)) {
                    let intent = current
                        .and_then(EngineSettings::bokka)
                        .cloned()
                        .unwrap_or_default();
                    return intent
                        .with_value(&config_id, &value)
                        .map(|next| EngineSettings::Bokka(next.follow_engine(&options)))
                        .or_else(|| current.cloned());
                }
                if matches!(desired, EngineSettings::Muse(_)) {
                    let intent = current
                        .and_then(EngineSettings::muse)
                        .cloned()
                        .unwrap_or_default();
                    return intent
                        .with_value(&config_id, &value)
                        .map(|next| {
                            let mut followed = next.follow_engine(&options);
                            if handle.unverified_mode().is_some() {
                                followed.mode = next.mode;
                            }
                            EngineSettings::Muse(followed)
                        })
                        .or_else(|| current.cloned());
                }
                let intent = current
                    .and_then(EngineSettings::agy)
                    .cloned()
                    .unwrap_or_default();
                match intent.with_value(&config_id, &value) {
                    Some(next) => {
                        // 効いていない mode を engine の現在値で上書きすると、次の起動で
                        // 緩い方が「頼んだ mode」になり、送信が通ってしまう。
                        let mut followed = next.follow_engine(&options);
                        if handle.unverified_mode().is_some() {
                            followed.mode = next.mode;
                        }
                        Some(EngineSettings::Agy(followed))
                    }
                    None => current.cloned(),
                }
            },
        )
        .map_err(|e| format!("永続失敗: {e}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::repo::state::insert_test_lane;

    #[tokio::test]
    async fn changing_the_model_does_not_forget_an_unapplied_mode() {
        use crate::conversation::acp_host::testing::{FakeAgent, Script};
        use crate::conversation::{AcpAgentHost, AcpEngine, AcpHostConfig, ChatHost};
        use crate::lane::session_registry::{self, SessionMode};
        use crate::repo::unison_server::dispatch_repo_method;
        use serde_json::json;

        let _state = crate::test_env::state_dir_async().await;
        let state = crate::repo::state::build_test_app_state().await;
        let addr = insert_test_lane(&state, "vptest-echo", SessionMode::Gui).await;
        let settings: crate::conversation::EngineSettings =
            serde_json::from_value(json!({"agy": {"model": "a", "mode": "plan"}})).unwrap();
        let session = session_registry::create_seeded(
            &addr.repo,
            "lead",
            "claude",
            "agy",
            SessionMode::Gui,
            true,
            crate::conversation::SessionSeed {
                settings: Some(settings.clone()),
                permission_mode: None,
                start_model: None,
            },
        )
        .unwrap();
        let select = |id: &str, current: &str, values: [&str; 2]| {
            json!({"id": id, "name": id, "type": "select", "currentValue": current,
                "options": values.map(|v| json!({"value": v, "name": v}))})
        };
        let (_agent, connector) = FakeAgent::new(Script {
            config: vec![
                select("model", "a", ["a", "b"]),
                select("mode", "default", ["default", "plan"]),
            ],
            reject_config: Some("mode".into()),
            ..Script::default()
        });
        let host = AcpAgentHost::spawn_with(
            AcpHostConfig {
                engine: AcpEngine::Agy,
                cwd: "/tmp".into(),
                repo: addr.repo.clone(),
                lane: format!("lead#{session}"),
                lane_label: "lead".into(),
                session_key: session,
                session_id: None,
                config_intent: settings.agy().unwrap().config_pairs(),
                additional_directories: Vec::new(),
            },
            connector,
        )
        .unwrap();
        state.lane_pool.write().await.insert_chat_engine_for_test(
            &addr,
            session,
            crate::conversation::ChatEngineSlot {
                host: ChatHost::Agy(host),
                pump: tokio::spawn(async {}),
                last_event_at: Default::default(),
                turn_active: Default::default(),
            },
        );
        let submit = || {
            dispatch_repo_method(
                &state,
                "conversation_submit",
                json!({"lane": addr.to_string(), "session": session, "prompt": "go"}),
            )
        };
        assert!(submit().await.unwrap_err().contains("plan"));
        dispatch_repo_method(
            &state,
            "conversation_set_settings",
            json!({"lane": addr.to_string(), "session": session,
                "settings": {"agy": {"model": "b", "mode": "default"}}}),
        )
        .await
        .unwrap();
        let saved = session_registry::load(&addr.repo, "lead", "claude")
            .sessions
            .into_iter()
            .find(|s| s.key == session)
            .and_then(|s| s.settings);
        assert_eq!(
            serde_json::to_value(saved).unwrap(),
            json!({"agy": {"model": "b", "mode": "plan"}})
        );
        assert!(submit().await.is_err(), "まだ止まる");
    }

    #[tokio::test]
    async fn session_set_title_targets_focused_persists_and_pushes_lane() {
        use crate::lane::session_registry::{self, SessionMode};
        use crate::repo::lane::SystemEvent;
        use crate::repo::lane::info::Diff;
        use crate::repo::unison_server::dispatch_repo_method;
        use serde_json::json;
        let _isolated = crate::test_env::state_dir_async().await;
        let state = crate::repo::state::build_test_app_state().await;
        let addr = insert_test_lane(&state, "title", SessionMode::Tui).await;
        // 2 本目を focused にする。session 省略時は root でなく focused が対象。
        let key = session_registry::create(
            &addr.repo,
            "lead",
            "claude",
            "codex",
            SessionMode::Gui,
            true,
        )
        .unwrap();
        let mut rx = state.system_event_tx.subscribe();
        let res = dispatch_repo_method(
            &state,
            "session_set_title",
            json!({"lane": "title/lead", "title": "  設計の相談 \n"}),
        )
        .await
        .expect("session_set_title ok");
        assert_eq!(res["ok"], true);
        assert_eq!(res["lane"], addr.canonical());
        assert_eq!(res["session"], key);
        assert_eq!(res["title"], "設計の相談");
        let reg = session_registry::load(&addr.repo, "lead", "claude");
        assert_eq!(reg.sessions[0].title, None);
        assert_eq!(reg.sessions[1].title.as_deref(), Some("設計の相談"));

        let event = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .expect("Diff::Update が 1s 以内に届く")
            .expect("broadcast recv");
        match event {
            SystemEvent::Lane(Diff::Update { payload }) => {
                let view = payload.sessions.expect("sessions view");
                let s = view.sessions.iter().find(|s| s.key == key).unwrap();
                assert_eq!(s.title.as_deref(), Some("設計の相談"));
            }
            other => panic!("expected Diff::Update, got: {other:?}"),
        }

        // null と空白のみはどちらも解除。
        for clear in [json!(null), json!("   ")] {
            session_registry::set_title(&addr.repo, "lead", "claude", Some(1), Some("x")).unwrap();
            let res = dispatch_repo_method(
                &state,
                "session_set_title",
                json!({"lane": "title/lead", "session": 1, "title": clear}),
            )
            .await
            .expect("clear ok");
            assert_eq!(res["title"], serde_json::Value::Null);
            assert_eq!(
                session_registry::load(&addr.repo, "lead", "claude").sessions[0].title,
                None
            );
        }
    }

    #[tokio::test]
    async fn session_set_title_writes_registry_for_lightweight_worktree_lane() {
        use crate::lane::session_registry;
        use crate::repo::lane::SystemEvent;
        use crate::repo::unison_server::dispatch_repo_method;
        use serde_json::json;
        let _isolated = crate::test_env::state_dir_async().await;
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(crate::lane::config::repo_lanes_dir(repo.path()).join("light"))
            .unwrap();
        let state =
            crate::repo::state::build_test_app_state_with(repo.path().to_str().unwrap(), None)
                .await;
        let mut rx = state.system_event_tx.subscribe();
        // pool に居ない sub（engine を持たない軽量 worktree）でも改名できる。
        let res = dispatch_repo_method(
            &state,
            "session_set_title",
            json!({"lane": "light-repo/lane/light", "title": "軽い lane"}),
        )
        .await
        .expect("light lane ok");
        assert_eq!(res["session"], 1);
        assert_eq!(res["title"], "軽い lane");
        let reg = session_registry::load(
            "light-repo",
            "light",
            &crate::settings_file::default_lane_agent(),
        );
        assert_eq!(reg.sessions[0].title.as_deref(), Some("軽い lane"));
        let event = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .expect("再配信の合図が 1s 以内に届く")
            .expect("broadcast recv");
        assert!(matches!(event, SystemEvent::LanesProjectionChanged));
        // disk にも pool にも無い lane は Err のまま。
        assert!(
            dispatch_repo_method(
                &state,
                "session_set_title",
                json!({"lane": "light-repo/lane/ghost", "title": "x"}),
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn session_set_title_rejects_bad_payloads() {
        use crate::lane::session_registry::SessionMode;
        use crate::repo::unison_server::dispatch_repo_method;
        use serde_json::json;
        let _isolated = crate::test_env::state_dir_async().await;
        let state = crate::repo::state::build_test_app_state().await;
        insert_test_lane(&state, "title-bad", SessionMode::Tui).await;
        for bad in [
            json!({"title": "x"}),
            json!({"lane": "title-bad/lead"}),
            json!({"lane": "title-bad/lead", "title": 3}),
            json!({"lane": "title-bad/lead", "session": 9, "title": "x"}),
            json!({"lane": "title-bad/lane/nope", "title": "x"}),
        ] {
            assert!(
                dispatch_repo_method(&state, "session_set_title", bad.clone())
                    .await
                    .is_err(),
                "Err になるべき: {bad}"
            );
        }
    }

    #[tokio::test]
    async fn muse_settings_apply_and_partial_failure_preserve_registry() {
        use crate::conversation::acp_host::testing::{FakeAgent, Script};
        use crate::conversation::{
            AcpAgentHost, AcpEngine, AcpHostConfig, ChatEngineSlot, ChatHost,
        };
        use crate::lane::session_registry::{self, SessionMode};
        use crate::repo::unison_server::dispatch_repo_method;
        use serde_json::json;
        let _isolated = crate::test_env::state_dir_async().await;
        let state = crate::repo::state::build_test_app_state().await;
        let addr = insert_test_lane(&state, "muse-settings", SessionMode::Tui).await;
        let key = session_registry::create(
            &addr.repo,
            "lead",
            "claude",
            "muse",
            SessionMode::Gui,
            false,
        )
        .unwrap();
        session_registry::set_settings(
            &addr.repo,
            "lead",
            "claude",
            key,
            Some(serde_json::from_value(json!({"muse":{"mode":"onRequest"}})).unwrap()),
        )
        .unwrap();
        let (agent, connector) = FakeAgent::new(Script {
            config: serde_json::from_value(json!([
                {"id":"model","name":"Model","type":"select","currentValue":"muse-wonder-1.0",
                 "options":[{"value":"muse-wonder-1.0","name":"muse-wonder-1.0"},{"value":"muse-ember-1.0","name":"muse-ember-1.0"}]},
                {"id":"mode","name":"Mode","type":"select","currentValue":"onRequest",
                 "options":[{"value":"onRequest","name":"onRequest"},{"value":"allowAll","name":"allowAll"}]}
            ]))
            .unwrap(),
            reject_config: Some("mode".into()),
            ..Script::default()
        });
        let host = AcpAgentHost::spawn_with(
            AcpHostConfig {
                engine: AcpEngine::Muse,
                cwd: "/tmp".into(),
                repo: addr.repo.clone(),
                lane: session_registry::session_label("lead", key),
                lane_label: "lead".into(),
                session_key: key,
                session_id: None,
                config_intent: vec![],
                additional_directories: Vec::new(),
            },
            connector,
        )
        .unwrap();
        host.take_replay_port()
            .unwrap()
            .source
            .attach()
            .await
            .unwrap();
        state.lane_pool.write().await.insert_chat_engine_for_test(
            &addr,
            key,
            ChatEngineSlot {
                host: ChatHost::Muse(host),
                pump: tokio::spawn(async {}),
                last_event_at: Default::default(),
                turn_active: Default::default(),
            },
        );
        let request = |settings| json!({"lane":addr.canonical(),"session":key,"settings":settings});
        let wrong = dispatch_repo_method(
            &state,
            "conversation_set_settings",
            request(json!({"agy":{"model":"muse-ember-1.0"}})),
        )
        .await;
        assert!(wrong.unwrap_err().contains("agy ではありません"));
        assert!(
            !agent
                .methods()
                .iter()
                .any(|m| m == "session/set_config_option")
        );
        let result = dispatch_repo_method(
            &state,
            "conversation_set_settings",
            request(json!({"muse":{"model":"muse-ember-1.0","mode":"allowAll"}})),
        )
        .await;
        assert!(result.is_err(), "mode rejection must be reported");
        let reg = session_registry::load(&addr.repo, "lead", "claude");
        let entry = reg.sessions.iter().find(|s| s.key == key).unwrap();
        assert_eq!(
            serde_json::to_value(&entry.settings).unwrap(),
            json!({"muse":{"model":"muse-ember-1.0","mode":"onRequest"}})
        );
        assert!(
            reg.sessions
                .iter()
                .find(|s| s.key == 1)
                .unwrap()
                .settings
                .is_none()
        );
        let pool = state.lane_pool.read().await;
        let view = pool.acp_configs(&addr);
        assert!(
            view.get(&key).unwrap().error.is_some(),
            "roster carries the failure"
        );
    }

    #[tokio::test]
    async fn spawn_failure_from_chat_operations_reaches_the_conversation_topic() {
        use crate::conversation::ConversationEvent;
        use crate::lane::session_registry::{self, SessionMode};
        use crate::protocol::RepoMessage;
        use crate::repo::unison_server::dispatch_repo_method;

        let isolated = crate::test_env::state_dir_async().await;
        let state = crate::repo::state::build_test_app_state().await;
        let addr = insert_test_lane(&state, "spawn-ops", SessionMode::Tui).await;
        {
            let mut pool = state.lane_pool.write().await;
            let mut lane = pool.get(&addr).unwrap().clone();
            lane.cwd = isolated
                .path()
                .join("missing-cwd")
                .to_string_lossy()
                .into_owned();
            pool.insert(lane);
        }
        for agent in ["claude", "vpcode", "codex", "grok", "opencode", "agy"] {
            let key = session_registry::create(
                &addr.repo,
                "lead",
                "claude",
                agent,
                SessionMode::Gui,
                false,
            )
            .unwrap();
            for method in [
                "conversation_submit",
                "conversation_nudge",
                "conversation_codex_input",
                "conversation_session_focus",
                "session_set_mode",
            ] {
                if method == "conversation_nudge" {
                    session_registry::set_root(&addr.repo, "lead", "claude", key).unwrap();
                }
                if method == "session_set_mode" {
                    state
                        .lane_pool
                        .read()
                        .await
                        .set_session_mode(&addr, key, SessionMode::Tui)
                        .unwrap();
                }
                let (_, mut rx) = state
                    .topic_router
                    .subscribe("repo/conversation/data/spawn-ops~lane~lead/event")
                    .await;
                let result = dispatch_repo_method(
                    &state,
                    method,
                    serde_json::json!({
                        "lane": addr.canonical(), "session": key,
                        "prompt": "hello", "text": "hello", "mode": "gui",
                        "thread_id": "sleeping-thread", "action": {"kind": "add", "text": "hello"}
                    }),
                )
                .await;
                if matches!(method, "conversation_session_focus" | "session_set_mode") {
                    assert!(result.is_ok(), "{method}: {result:?}");
                } else {
                    assert!(result.is_err(), "{method} must fail to spawn");
                }
                let (_, message) = rx
                    .try_recv()
                    .unwrap_or_else(|e| panic!("{agent}/{method}: missing error event: {e}"));
                assert!(matches!(message, RepoMessage::ConversationEvent {
                    lane, session, event: ConversationEvent::Error { message }, ..
                } if lane == addr.canonical() && session == key && !message.is_empty()));
                assert!(
                    rx.try_recv().is_err(),
                    "{agent}/{method}: duplicate error event"
                );
            }
        }
    }

    #[tokio::test]
    async fn focusing_tui_or_non_chat_session_does_not_report_spawn_failure() {
        use crate::lane::session_registry::{self, SessionMode};
        use crate::repo::unison_server::dispatch_repo_method;

        let isolated = crate::test_env::state_dir_async().await;
        let state = crate::repo::state::build_test_app_state().await;
        let addr = insert_test_lane(&state, "spawn-guards", SessionMode::Tui).await;
        {
            let mut pool = state.lane_pool.write().await;
            let mut lane = pool.get(&addr).unwrap().clone();
            lane.cwd = isolated
                .path()
                .join("missing-cwd")
                .to_string_lossy()
                .into_owned();
            pool.insert(lane);
        }
        let (_, mut rx) = state
            .topic_router
            .subscribe("repo/conversation/data/spawn-guards~lane~lead/event")
            .await;
        for (agent, mode) in [("claude", SessionMode::Tui), ("shell", SessionMode::Gui)] {
            let key =
                session_registry::create(&addr.repo, "lead", "claude", agent, mode, false).unwrap();
            dispatch_repo_method(
                &state,
                "conversation_session_focus",
                serde_json::json!({
                    "lane": addr.canonical(), "session": key,
                }),
            )
            .await
            .unwrap();
            assert!(
                rx.try_recv().is_err(),
                "guard rejection is not a host spawn failure"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_failure_on_settings_change_and_submit_retry_is_reported_once() {
        use crate::conversation::{
            ChatEngineSlot, ChatHost, ClaudeHost, ClaudeHostConfig, ConversationEvent,
        };
        use crate::lane::session_registry::SessionMode;
        use crate::protocol::RepoMessage;
        use crate::repo::unison_server::dispatch_repo_method;

        let isolated = crate::test_env::state_dir_async().await;
        let state = crate::repo::state::build_test_app_state().await;
        let addr = insert_test_lane(&state, "spawn-retry", SessionMode::Gui).await;
        {
            let mut pool = state.lane_pool.write().await;
            let mut lane = pool.get(&addr).unwrap().clone();
            lane.cwd = isolated
                .path()
                .join("missing-cwd")
                .to_string_lossy()
                .into_owned();
            pool.insert(lane);
        }
        for method in ["conversation_set_settings", "conversation_submit"] {
            let host = ClaudeHost::spawn(ClaudeHostConfig {
                cwd: isolated.path().to_string_lossy().into_owned(),
                repo: addr.repo.clone(),
                lane: "lead".into(),
                lane_label: "lead".into(),
                session_key: 1,
                resume_session_id: None,
                settings: Default::default(),
                permission_mode: None,
                claude_cli_path: Some("/usr/bin/true".into()),
            })
            .unwrap();
            let mut host_events = host.subscribe();
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !matches!(
                    host_events.recv().await.unwrap(),
                    ConversationEvent::EngineExited { .. }
                ) {}
            })
            .await
            .expect("fixture process exits");
            state.lane_pool.write().await.insert_chat_engine_for_test(
                &addr,
                1,
                ChatEngineSlot {
                    host: ChatHost::Claude(Box::new(host)),
                    pump: tokio::spawn(async {}),
                    last_event_at: Default::default(),
                    turn_active: Default::default(),
                },
            );
            let (_, mut rx) = state
                .topic_router
                .subscribe("repo/conversation/data/spawn-retry~lane~lead/event")
                .await;
            let result = dispatch_repo_method(
                &state,
                method,
                serde_json::json!({
                    "lane": addr.canonical(), "session": 1, "prompt": "retry me",
                    "settings": {"claude": {"model": "sonnet"}},
                }),
            )
            .await;
            if method == "conversation_set_settings" {
                assert!(result.is_ok(), "settings intent is saved: {result:?}");
            } else {
                assert!(result.unwrap_err().contains("engine 再起動失敗"));
            }
            assert!(
                matches!(rx.try_recv(), Ok((_, RepoMessage::ConversationEvent {
                lane, session: 1, event: ConversationEvent::Error { message }, ..
            })) if lane == addr.canonical() && message.contains("headless claude の起動に失敗"))
            );
            assert!(rx.try_recv().is_err(), "respawn failure is reported once");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "requires the codex-chat-retry fixture on PATH and Python 3"]
    async fn codex_chat_resume_retry_roundtrip() {
        use crate::conversation::ConversationEvent;
        use crate::lane::session_registry::{self, SessionMode};
        use crate::protocol::RepoMessage;
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let expected_cli = dunce::canonicalize(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/codex-chat-retry/codex"),
        )
        .unwrap();
        assert_eq!(
            dunce::canonicalize(crate::lane::codex_session::codex_cli_path()).unwrap(),
            expected_cli,
            "refuse to start the real Codex CLI"
        );
        let isolated = crate::test_env::state_dir_async().await;
        std::fs::write(isolated.path().join("codex-retry-fixture"), "").unwrap();
        let state = build_test_app_state().await;
        let addr = insert_test_lane(&state, "codex-retry-test", SessionMode::Tui).await;
        {
            let mut pool = state.lane_pool.write().await;
            let mut lane = pool.get(&addr).unwrap().clone();
            lane.cwd = isolated.path().to_string_lossy().into_owned();
            pool.insert(lane);
        }
        let session = session_registry::create(
            &addr.repo,
            "lead",
            "claude",
            "codex",
            SessionMode::Gui,
            false,
        )
        .unwrap();
        let thread = "01a09005-f22f-7dd3-9e7b-0ad53926478b";
        session_registry::set_conversation(&addr.repo, "lead", "claude", session, Some(thread))
            .unwrap();
        let topic = "repo/conversation/data/codex-retry-test~lane~lead/event";
        let (_id, mut events) = state.topic_router.subscribe(topic).await;
        let run = async {
            for (attempt, prompt) in [(1, "first unsent prompt"), (2, "explicit retry prompt")] {
                dispatch_repo_method(
                    &state,
                    "conversation_submit",
                    serde_json::json!({
                        "lane": "codex-retry-test/lead", "session": session, "prompt": prompt,
                        "client_user_message_id": "retry-request"
                    }),
                )
                .await
                .unwrap();
                loop {
                    let (_, event) =
                        tokio::time::timeout(std::time::Duration::from_secs(10), events.recv())
                            .await
                            .expect("Chat event within deadline")
                            .expect("topic open");
                    if let RepoMessage::ConversationEvent { event, .. } = event {
                        match event {
                            ConversationEvent::Error { message } => {
                                assert_eq!(attempt, 1, "retry must succeed: {message}");
                                assert!(
                                    message.contains("fixture resume unavailable"),
                                    "{message}"
                                );
                                break;
                            }
                            ConversationEvent::TurnCompleted { session_id, .. } => {
                                assert_eq!(attempt, 2);
                                assert_eq!(session_id, thread);
                                break;
                            }
                            _ => {}
                        }
                    }
                }
                let reg = session_registry::load(&addr.repo, "lead", "claude");
                assert_eq!(
                    reg.sessions
                        .iter()
                        .find(|s| s.key == session)
                        .unwrap()
                        .conversation
                        .as_deref(),
                    Some(thread)
                );
            }
            let requests: Vec<serde_json::Value> =
                std::fs::read_to_string(isolated.path().join("requests.jsonl"))
                    .unwrap()
                    .lines()
                    .map(|s| serde_json::from_str(s).unwrap())
                    .collect();
            assert_eq!(
                std::fs::read_to_string(isolated.path().join("spawn-count")).unwrap(),
                "2"
            );
            assert!(
                !requests
                    .iter()
                    .any(|r| r["request"]["method"] == "thread/start")
            );
            let resumes: Vec<_> = requests
                .iter()
                .filter(|r| r["request"]["method"] == "thread/resume")
                .collect();
            assert_eq!(resumes.len(), 2);
            assert!(
                resumes
                    .iter()
                    .all(|r| r["request"]["params"]["threadId"] == thread)
            );
            let turns: Vec<_> = requests
                .iter()
                .filter(|r| r["request"]["method"] == "turn/start")
                .collect();
            assert_eq!(turns.len(), 1);
            assert_eq!(
                turns[0]["request"]["params"]["clientUserMessageId"],
                "retry-request"
            );
            assert_eq!(turns[0]["attempt"], 2);
            assert_eq!(
                turns[0]["request"]["params"]["input"][0]["text"],
                "explicit retry prompt"
            );
            dispatch_repo_method(
                &state,
                "conversation_demand_start",
                serde_json::json!({"lane":"codex-retry-test/lead", "session":session}),
            )
            .await
            .unwrap();
            loop {
                let (_, message) =
                    tokio::time::timeout(std::time::Duration::from_secs(10), events.recv())
                        .await
                        .unwrap()
                        .unwrap();
                if let RepoMessage::ConversationEvent {
                    event:
                        ConversationEvent::CodexHistory {
                            events,
                            user_message_ids,
                            in_flight,
                            ..
                        },
                    session: key,
                    ..
                } = message
                {
                    assert_eq!(key, session);
                    assert!(!in_flight);
                    assert_eq!(user_message_ids, ["retry-request"]);
                    for text in ["Console question", "explicit retry prompt"] {
                        assert!(
                            events.contains(&ConversationEvent::UserMessage { text: text.into() })
                        );
                    }
                    for (item_id, text) in [
                        ("console-turn/console-answer", "Console answer"),
                        ("retry-turn-1/retry-answer-1", "Chat answer"),
                    ] {
                        assert_eq!(
                            events
                                .iter()
                                .filter(|e| **e
                                    == ConversationEvent::CodexMessage {
                                        item_id: item_id.into(),
                                        text: text.into(),
                                        questions: Vec::new(),
                                        append: false,
                                    })
                                .count(),
                            1
                        );
                    }
                    break;
                }
            }
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                let mut cached_queue_seen = false;
                loop {
                    let (_, message) = events.recv().await.unwrap();
                    if let RepoMessage::ConversationEvent {
                        session: key,
                        event:
                            ConversationEvent::CodexQueue {
                                queue: Some(queue),
                                request_id: None,
                                ..
                            },
                        ..
                    } = message
                    {
                        assert_eq!(key, session);
                        assert_eq!(queue.thread_id, thread);
                        if !cached_queue_seen {
                            cached_queue_seen = true;
                            continue;
                        }
                        if queue.ready {
                            assert!(queue.items.is_empty());
                            assert!(queue.turn_id.is_none());
                            assert!(queue.error.is_none());
                            break;
                        }
                    }
                }
            })
            .await
            .expect("native Queue の再取得完了を待つ");
            let configure = |effort: &str| serde_json::json!({"lane":"codex-retry-test/lead","session":session,"settings":{"codex":{"model":"fixture-model","effort":effort}}});
            let result =
                dispatch_repo_method(&state, "conversation_set_settings", configure("high"))
                    .await
                    .unwrap();
            assert_eq!(result["codex_config"]["selection"]["effort"], "high");
            assert!(
                dispatch_repo_method(&state, "conversation_set_settings", configure("invalid"))
                    .await
                    .is_err()
            );
            let saved = session_registry::load(&addr.repo, "lead", "claude");
            let pair = saved
                .sessions
                .iter()
                .find(|entry| entry.key == session)
                .unwrap()
                .settings
                .as_ref()
                .and_then(crate::conversation::EngineSettings::codex)
                .unwrap();
            assert_eq!(pair.effort, "high");
            assert!(
                saved
                    .sessions
                    .iter()
                    .filter(|entry| entry.key != session)
                    .all(|entry| entry.settings.is_none())
            );
            dispatch_repo_method(&state, "conversation_submit", serde_json::json!({"lane":"codex-retry-test/lead","session":session,"prompt":"configured prompt","client_user_message_id":"configured-request"})).await.unwrap();
            loop {
                let (_, event) =
                    tokio::time::timeout(std::time::Duration::from_secs(10), events.recv())
                        .await
                        .unwrap()
                        .unwrap();
                if let RepoMessage::ConversationEvent { event, .. } = event {
                    match event {
                        ConversationEvent::TurnCompleted { session_id, .. } => {
                            assert_eq!(session_id, thread);
                            break;
                        }
                        ConversationEvent::Error { message } => {
                            panic!("configured turn failed: {message}")
                        }
                        _ => {}
                    }
                }
            }
            let requests: Vec<serde_json::Value> =
                std::fs::read_to_string(isolated.path().join("requests.jsonl"))
                    .unwrap()
                    .lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect();
            let configured = requests
                .iter()
                .rev()
                .find(|request| request["request"]["method"] == "turn/start")
                .unwrap();
            assert_eq!(configured["request"]["params"]["model"], "fixture-model");
            assert_eq!(configured["request"]["params"]["effort"], "high");
            assert_eq!(configured["request"]["params"]["threadId"], thread);
            assert_eq!(
                std::fs::read_to_string(isolated.path().join("spawn-count")).unwrap(),
                "2",
                "model change must not restart the host"
            );
        };
        run.await;
        state
            .lane_pool
            .write()
            .await
            .drop_chat_engine(&addr, Some(session));
    }

    #[tokio::test]
    async fn codex_input_wakes_sleeping_engine_for_input_and_permissions() {
        use crate::lane::session_registry::{self, SessionMode};
        use crate::repo::state::{build_test_app_state, insert_test_lane};
        use crate::repo::unison_server::dispatch_repo_method;

        let _isolated = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let addr = insert_test_lane(&state, "codex-wake", SessionMode::Tui).await;
        {
            let mut pool = state.lane_pool.write().await;
            let mut lane = pool.get(&addr).unwrap().clone();
            lane.cwd = std::env::temp_dir()
                .join("vp-absent-engine-cwd")
                .to_string_lossy()
                .into_owned();
            pool.insert(lane);
        }
        let key = session_registry::create(
            &addr.repo,
            "lead",
            "claude",
            "codex",
            SessionMode::Gui,
            false,
        )
        .unwrap();

        for action in [
            serde_json::json!({"kind":"add","text":"動いてる？","client_id":"c1"}),
            serde_json::json!({"kind":"steer","text":"動いてる？","client_id":"c2","turn_id":"gone"}),
            serde_json::json!({"kind":"permission_options"}),
            serde_json::json!({"kind":"permissions","choice":"standard"}),
        ] {
            let err = dispatch_repo_method(
                &state,
                "conversation_codex_input",
                serde_json::json!({"lane":addr.to_string(),"session":key,"thread_id":"t","action":action}),
            )
            .await
            .expect_err("engine は起動できないので Err");
            assert!(
                !err.contains("未起動"),
                "寝た engine を起こしていない: {err}"
            );
        }
    }

    #[tokio::test]
    async fn conversation_nudge_dispatch_error_paths() {
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let state = build_test_app_state().await;
        let res = dispatch_repo_method(
            &state,
            "conversation_nudge",
            serde_json::json!({ "text": "x" }),
        )
        .await;
        assert!(res.is_err(), "lane 未指定は Err: {res:?}");
        let res = dispatch_repo_method(
            &state,
            "conversation_nudge",
            serde_json::json!({ "lane": "vp/lead" }),
        )
        .await;
        assert!(res.is_err(), "text 未指定は Err: {res:?}");
        let res = dispatch_repo_method(
            &state,
            "conversation_nudge",
            serde_json::json!({ "lane": "%3", "text": "x" }),
        )
        .await;
        assert!(res.is_err(), "parse 不能 lane は Err: {res:?}");
        let res = dispatch_repo_method(
            &state,
            "conversation_nudge",
            serde_json::json!({ "lane": "vp/lead", "text": "x" }),
        )
        .await;
        assert!(res.is_err(), "不在 lane への nudge は Err: {res:?}");
    }

    #[tokio::test]
    async fn conversation_respond_dispatch_error_paths() {
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let state = build_test_app_state().await;
        let res = dispatch_repo_method(
            &state,
            "conversation_respond",
            serde_json::json!({ "request_id": "r1" }),
        )
        .await;
        assert!(res.is_err(), "lane 未指定は Err: {res:?}");
        let res = dispatch_repo_method(
            &state,
            "conversation_respond",
            serde_json::json!({ "lane": "vp/lead" }),
        )
        .await;
        assert!(res.is_err(), "request_id 未指定は Err: {res:?}");
        let res = dispatch_repo_method(
            &state,
            "conversation_respond",
            serde_json::json!({ "lane": "%3", "request_id": "r1" }),
        )
        .await;
        assert!(res.is_err(), "parse 不能 lane は Err: {res:?}");
        let res = dispatch_repo_method(
            &state,
            "conversation_respond",
            serde_json::json!({ "lane": "vp/lead", "request_id": "r1", "answers": {} }),
        )
        .await;
        assert!(res.is_err(), "engine 不在への respond は Err: {res:?}");
    }

    #[tokio::test]
    async fn conversation_session_rpc_dispatch_error_paths() {
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let state = build_test_app_state().await;
        for method in [
            "conversation_session_list",
            "conversation_session_create",
            "conversation_session_focus",
            "conversation_session_remove",
        ] {
            let res = dispatch_repo_method(&state, method, serde_json::json!({})).await;
            assert!(res.is_err(), "{method}: lane 未指定は Err: {res:?}");
            let res = dispatch_repo_method(
                &state,
                method,
                serde_json::json!({ "lane": "%3", "session": 1 }),
            )
            .await;
            assert!(res.is_err(), "{method}: parse 不能 lane は Err: {res:?}");
            let res = dispatch_repo_method(
                &state,
                method,
                serde_json::json!({ "lane": "vp/lead", "session": 1 }),
            )
            .await;
            assert!(res.is_err(), "{method}: 不在 lane は Err: {res:?}");
        }
        let res = dispatch_repo_method(
            &state,
            "conversation_session_focus",
            serde_json::json!({ "lane": "vp/lead" }),
        )
        .await;
        assert!(res.is_err(), "session 未指定の focus は Err: {res:?}");
    }

    #[tokio::test]
    async fn session_remove_is_idempotent_for_absent_session_but_still_rejects_root() {
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let _state_dir = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let addr = LaneAddress::root("vp");
        let lane = addr.to_string();
        {
            let mut pool = state.lane_pool.write().await;
            pool.insert(LaneInfo {
                id: Default::default(),
                address: addr.clone(),
                state: LaneState::Running,
                agent: "shell".to_string(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
                pid: None,
                cwd: std::env::temp_dir().to_string_lossy().to_string(),
                sub_status: None,
                branch: None,
                cc_session_id: None,
                sessions: None,
                engine_session_id: None,
                agent_name: None,
                flow_state: None,
            });
        }
        let res = dispatch_repo_method(
            &state,
            "lane_slot_new",
            serde_json::json!({ "lane": lane.clone() }),
        )
        .await
        .expect("lane_slot_new");
        let session = res["session"].as_u64().expect("session") as u32;
        let first = dispatch_repo_method(
            &state,
            "conversation_session_remove",
            serde_json::json!({ "lane": lane.clone(), "session": session }),
        )
        .await
        .expect("1 回目は ok");
        assert_eq!(first["status"], "ok");
        let second = dispatch_repo_method(
            &state,
            "conversation_session_remove",
            serde_json::json!({ "lane": lane.clone(), "session": session }),
        )
        .await
        .expect("2 回目は Err にしない（冪等）");
        assert_eq!(second["status"], "absent");
        assert!(second["focused"].is_null());
        let root = dispatch_repo_method(
            &state,
            "conversation_session_remove",
            serde_json::json!({ "lane": lane.clone(), "session": 1 }),
        )
        .await;
        assert!(root.is_err(), "root の削除は Err のまま: {root:?}");
        let missing = dispatch_repo_method(
            &state,
            "conversation_session_remove",
            serde_json::json!({ "lane": "vp/lane/nope", "session": 2 }),
        )
        .await;
        assert!(missing.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn session_remove_drops_slot_and_replay_through_dispatch() {
        use crate::daemon::pty_slot::PtySlot;
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let _state_dir = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let addr = LaneAddress::root("vp");
        let lane = addr.to_string();
        let cwd = std::env::temp_dir().to_string_lossy().to_string();

        {
            let mut pool = state.lane_pool.write().await;
            pool.insert(LaneInfo {
                id: Default::default(),
                address: addr.clone(),
                state: LaneState::Running,
                agent: "shell".to_string(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
                pid: None,
                cwd: cwd.clone(),
                sub_status: None,
                branch: None,
                cc_session_id: None,
                sessions: None,
                engine_session_id: None,
                agent_name: None,
                flow_state: None,
            });
        }
        let res = dispatch_repo_method(
            &state,
            "lane_slot_new",
            serde_json::json!({ "lane": lane.clone() }),
        )
        .await
        .expect("lane_slot_new");
        let session = res["session"].as_u64().expect("session") as u32;

        // replay を持つ slot でないと Drop が何も書かず、`discard_session_traces` を reconcile の前に動かしても緑になる。
        let replay = crate::daemon::pty_slot::replay_file_path_session(
            &addr.repo,
            crate::repo::agent_spawner::lane_label(&addr),
            session,
        );
        {
            let (slot, mut rx) = PtySlot::spawn(
                &cwd,
                "/bin/sh",
                &["-c".to_string(), "printf GHOST_SCREEN; cat".to_string()],
                &[],
                80,
                24,
                Some(replay.clone()),
            )
            .expect("PTY spawn");
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv()).await;
            state
                .lane_pool
                .write()
                .await
                .insert_pty_slot(addr.clone(), Some(session), slot, rx);
        }

        dispatch_repo_method(
            &state,
            "conversation_session_remove",
            serde_json::json!({ "lane": lane.clone(), "session": session }),
        )
        .await
        .expect("conversation_session_remove");

        let pool = state.lane_pool.read().await;
        assert!(
            !pool.slot_sessions(&addr).contains(&session),
            "✕ で PtySlot が畳まれる（動詞 → reconcile の配線が繋がっている証拠）"
        );
        assert!(
            !crate::lane::session_registry::load("vp", "lead", "shell")
                .sessions
                .iter()
                .any(|s| s.key == session),
            "registry からも消える"
        );
        let ghost = std::fs::read(&replay)
            .map(|b| String::from_utf8_lossy(&b).contains("GHOST_SCREEN"))
            .unwrap_or(false);
        assert!(
            !ghost,
            "閉じた session の画面が残っている（replay 破棄が reconcile より前だと \
             PtySlot::drop の最終 flush が書き戻す）: {replay:?}"
        );
    }

    #[tokio::test]
    async fn interrupt_without_engine_releases_the_streaming_left_in_the_gui() {
        use crate::conversation::ConversationEvent;
        use crate::protocol::RepoMessage;
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let _state_dir = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let address = LaneAddress::sub("vp", "stuck");
        state.lane_pool.write().await.insert(LaneInfo {
            id: Default::default(),
            address: address.clone(),
            state: LaneState::Running,
            agent: "agy".to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            pid: None,
            cwd: std::env::temp_dir().to_string_lossy().to_string(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            sessions: None,
            engine_session_id: None,
            agent_name: None,
            flow_state: None,
        });
        let (_id, mut srx) = state
            .topic_router
            .subscribe("repo/conversation/data/vp~lane~stuck/event")
            .await;
        let lane = address.to_string();

        let resp = dispatch_repo_method(
            &state,
            "conversation_interrupt",
            serde_json::json!({ "lane": "vp/sub/stuck", "session": 1 }),
        )
        .await
        .expect("engine が居なくても停止は Ok");
        assert_eq!(resp["status"], "ok");

        let (topic, msg) = tokio::time::timeout(std::time::Duration::from_secs(1), srx.recv())
            .await
            .expect("EngineExited が流れない")
            .expect("recv");
        assert_eq!(topic, "repo/conversation/data/vp~lane~stuck/event");
        match msg {
            RepoMessage::ConversationEvent {
                lane: routed,
                session,
                event,
                ..
            } => {
                assert_eq!(routed, lane, "pump と同じ canonical の lane");
                assert_eq!(session, 1, "押された session に流す");
                assert!(
                    matches!(event, ConversationEvent::EngineExited { .. }),
                    "{event:?}"
                );
            }
            other => panic!("想定外の message: {other:?}"),
        }

        let err = dispatch_repo_method(
            &state,
            "conversation_interrupt",
            serde_json::json!({ "lane": lane.as_str(), "session": 9 }),
        )
        .await
        .expect_err("存在しない session は Err");
        assert!(err.contains("session"), "{err}");
        assert!(
            srx.try_recv().is_err(),
            "存在しない session には何も流さない"
        );
    }

    mod files {
        use std::sync::Arc;

        use crate::conversation::acp_host::testing::{FakeAgent, Script};
        use crate::conversation::{
            AcpAgentHost, AcpEngine, AcpHostConfig, ChatEngineSlot, ChatHost,
        };
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};
        use crate::repo::state::{RepoState, build_test_app_state};
        use crate::repo::unison_server::dispatch_repo_method;

        /// `agent` の chat の session を 1 つ持つ state。engine は居ない。
        async fn chat_state(name: &str, agent: &str) -> (Arc<RepoState>, LaneAddress) {
            let state = build_test_app_state().await;
            let address = LaneAddress::sub("vp", name);
            state.lane_pool.write().await.insert(LaneInfo {
                id: Default::default(),
                address: address.clone(),
                state: LaneState::Running,
                agent: agent.to_string(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
                pid: None,
                cwd: std::env::temp_dir().to_string_lossy().to_string(),
                sub_status: None,
                branch: None,
                cc_session_id: None,
                sessions: None,
                engine_session_id: None,
                agent_name: None,
                flow_state: None,
            });
            state
                .lane_pool
                .read()
                .await
                .set_session_mode(&address, 1, crate::lane::session_registry::SessionMode::Gui)
                .unwrap();
            (state, address)
        }

        /// agy の session を 1 つ持つ state。engine は偽の agent。
        async fn agy_chat_state(
            name: &str,
            script: Script,
        ) -> (Arc<RepoState>, LaneAddress, FakeAgent) {
            let (state, address) = chat_state(name, "agy").await;
            let (agent, connector) = FakeAgent::new(script);
            let host = AcpAgentHost::spawn_with(
                AcpHostConfig {
                    engine: AcpEngine::Agy,
                    cwd: "/tmp/vp-acp".into(),
                    repo: "vp".into(),
                    lane: name.into(),
                    lane_label: name.into(),
                    session_key: 1,
                    session_id: None,
                    config_intent: Vec::new(),
                    additional_directories: Vec::new(),
                },
                connector,
            )
            .expect("起動");
            state.lane_pool.write().await.insert_chat_engine_for_test(
                &address,
                1,
                ChatEngineSlot {
                    host: ChatHost::Agy(host),
                    pump: tokio::spawn(async {}),
                    last_event_at: Default::default(),
                    turn_active: Default::default(),
                },
            );
            (state, address, agent)
        }

        #[tokio::test]
        async fn conversation_submit_reads_files_and_sends_them_as_acp_blocks() {
            let _state_dir = crate::test_env::state_dir_async().await;
            let script = Script {
                agy: true,
                ..Script::default()
            };
            let (state, address, agent) = agy_chat_state("files", script).await;
            let dir = tempfile::tempdir().unwrap();
            let file = |name: &str, media_type: &str| {
                let path = dir.path().join(name);
                std::fs::write(&path, b"\0\0\0").unwrap();
                serde_json::json!({"path": path, "media_type": media_type})
            };
            dispatch_repo_method(
                &state,
                "conversation_submit",
                serde_json::json!({
                    "lane": address.to_string(), "session": 1, "prompt": "読んで",
                    "images": [{"media_type": "image/png", "data": "BBBB"}],
                    "files": [file("a.pdf", "application/pdf"), file("b.wav", "audio/wav")],
                }),
            )
            .await
            .expect("起動の途中でも、確定を待って送る");
            agent.wait_for("session/prompt").await;
            let log = agent.log.lock().unwrap();
            let (_, params) = log.iter().find(|(m, _)| m == "session/prompt").unwrap();
            let blocks = params["prompt"].as_array().unwrap();
            let kinds: Vec<_> = blocks.iter().map(|b| b["type"].as_str().unwrap()).collect();
            assert_eq!(kinds, ["text", "image", "resource", "audio"]);
            let resource = &blocks[2]["resource"];
            assert_eq!(resource["mimeType"], "application/pdf");
            assert_eq!(resource["blob"], "AAAA");
            let uri = resource["uri"].as_str().unwrap();
            assert!(
                uri.starts_with("file:///") && uri.ends_with("/a.pdf"),
                "{uri}"
            );
            assert_eq!(blocks[3]["data"], "AAAA");
        }

        /// agy 以外の engine へのファイルは、捨てて本文だけを送ることも、engine を起こすこともせずに断る。
        #[tokio::test]
        async fn conversation_submit_refuses_files_for_other_engines() {
            let _state_dir = crate::test_env::state_dir_async().await;
            let (state, address) = chat_state("codexfiles", "codex").await;
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a.pdf");
            std::fs::write(&path, b"x").unwrap();
            let error = dispatch_repo_method(
                &state,
                "conversation_submit",
                serde_json::json!({
                    "lane": address.to_string(), "session": 1, "prompt": "読んで",
                    "files": [{"path": path, "media_type": "application/pdf"}],
                }),
            )
            .await
            .unwrap_err();
            assert!(
                error.contains("codex はファイルの添付に対応していません"),
                "{error}"
            );
            let pool = state.lane_pool.read().await;
            assert!(pool.chat_engine_sessions(&address).is_empty());
        }

        /// ファイルと一緒の画像も、送る前に能力を見る（送ってから断られると engine の作り直しになる）。
        #[tokio::test]
        async fn conversation_submit_checks_images_sent_with_files() {
            let _state_dir = crate::test_env::state_dir_async().await;
            let script = Script {
                agy: true,
                no_image: true,
                ..Script::default()
            };
            let (state, address, agent) = agy_chat_state("noimage", script).await;
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a.pdf");
            std::fs::write(&path, b"x").unwrap();
            let error = dispatch_repo_method(
                &state,
                "conversation_submit",
                serde_json::json!({
                    "lane": address.to_string(), "session": 1, "prompt": "読んで",
                    "images": [{"media_type": "image/png", "data": "BBBB"}],
                    "files": [{"path": path, "media_type": "application/pdf"}],
                }),
            )
            .await
            .unwrap_err();
            assert!(
                error.contains("image/png") && error.contains("CLI を更新"),
                "{error}"
            );
            assert_eq!(agent.methods(), ["initialize", "session/new"]);
        }

        /// 送れない添付は、発話ごと断る。engine は作り直さない（走っている turn を巻き込まない）。
        #[tokio::test]
        async fn conversation_submit_refuses_bad_files_without_touching_the_engine() {
            let _state_dir = crate::test_env::state_dir_async().await;
            // promptCapabilities を名乗らない（古い）engine。
            let (state, address, agent) = agy_chat_state("nofiles", Script::default()).await;
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a.pdf");
            std::fs::write(&path, b"x").unwrap();
            for (files, expected) in [
                (
                    serde_json::json!([{"path": path, "media_type": "application/pdf"}]),
                    "CLI を更新",
                ),
                (
                    serde_json::json!([{"path": path, "media_type": "application/zip"}]),
                    "application/zip",
                ),
                (
                    serde_json::json!([{"path": dir.path().join("none.pdf"), "media_type": "application/pdf"}]),
                    "none.pdf",
                ),
                (serde_json::json!([{"path": path}]), "files が不正"),
            ] {
                let error = dispatch_repo_method(
                &state,
                "conversation_submit",
                serde_json::json!({
                    "lane": address.to_string(), "session": 1, "prompt": "読んで", "files": files,
                }),
            )
            .await
            .unwrap_err();
                assert!(error.contains(expected), "{error}");
            }
            assert_eq!(
                agent.methods(),
                ["initialize", "session/new"],
                "発話も作り直しも届かない"
            );
        }
    }

    #[tokio::test]
    async fn interrupt_to_an_exited_engine_also_releases_the_streaming() {
        use crate::conversation::acp_host::testing::{FakeAgent, Script};
        use crate::conversation::acp_host::{AcpAgentHost, AcpEngine, AcpHostConfig};
        use crate::conversation::{ChatEngineSlot, ChatHost, ConversationEvent};
        use crate::protocol::RepoMessage;
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;
        use std::time::Duration;

        let _state_dir = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let address = LaneAddress::sub("vp", "exited");
        state.lane_pool.write().await.insert(LaneInfo {
            id: Default::default(),
            address: address.clone(),
            state: LaneState::Running,
            agent: "agy".to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            pid: None,
            cwd: std::env::temp_dir().to_string_lossy().to_string(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            sessions: None,
            engine_session_id: None,
            agent_name: None,
            flow_state: None,
        });

        let (agent, connector) = FakeAgent::new(Script::default());
        let host = AcpAgentHost::spawn_with(
            AcpHostConfig {
                engine: AcpEngine::Agy,
                cwd: "/tmp/vp-acp".into(),
                repo: "vp".into(),
                lane: "exited".into(),
                lane_label: "exited".into(),
                session_key: 1,
                session_id: None,
                config_intent: Vec::new(),
                additional_directories: Vec::new(),
            },
            connector,
        )
        .expect("起動");
        let port = host.take_replay_port().expect("履歴の口");
        port.source.attach().await.expect("会話は確定する");
        agent.close();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !host.exited() {
            assert!(tokio::time::Instant::now() < deadline, "exited が立たない");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        state.lane_pool.write().await.insert_chat_engine_for_test(
            &address,
            1,
            ChatEngineSlot {
                host: ChatHost::Agy(host),
                pump: tokio::spawn(async {}),
                last_event_at: Default::default(),
                turn_active: Default::default(),
            },
        );
        let (_id, mut srx) = state
            .topic_router
            .subscribe("repo/conversation/data/vp~lane~exited/event")
            .await;

        dispatch_repo_method(
            &state,
            "conversation_interrupt",
            serde_json::json!({ "lane": address.to_string(), "session": 1 }),
        )
        .await
        .expect("終了した engine への停止も Ok");

        let (_, msg) = tokio::time::timeout(Duration::from_secs(1), srx.recv())
            .await
            .expect("EngineExited が流れない")
            .expect("recv");
        match msg {
            RepoMessage::ConversationEvent { session, event, .. } => {
                assert_eq!(session, 1);
                assert!(
                    matches!(event, ConversationEvent::EngineExited { .. }),
                    "{event:?}"
                );
            }
            other => panic!("想定外の message: {other:?}"),
        }
    }

    #[test]
    fn fork_lane_name_avoids_used_names_and_does_not_stack_suffixes() {
        let name =
            |source: &str, used: &[&str]| super::fork_lane_name(source, |n| used.contains(&n));
        assert_eq!(name("agy-wave2", &[]), "agy-wave2-fork");
        assert_eq!(name("agy-wave2", &["agy-wave2-fork"]), "agy-wave2-fork-2");
        assert_eq!(name("x-fork-2", &["x-fork", "x-fork-2"]), "x-fork-3");
        assert_eq!(name("pitch-forks", &[]), "pitch-forks-fork");
        assert_eq!(name("lead", &[]), "chat-fork");
        assert_eq!(name("Old_Name", &[]), "old-name-fork");
        for made in [name("lead", &[]), name("Old_Name", &[])] {
            crate::lane::config::validate_sub_name(&made).expect("lane 名として使える");
        }
    }

    #[tokio::test]
    async fn conversation_session_fork_opens_the_branch_in_a_new_session() {
        use crate::conversation::acp_host::testing::{FakeAgent, Script};
        use crate::conversation::acp_host::{AcpAgentHost, AcpEngine, AcpHostConfig};
        use crate::conversation::{ChatEngineSlot, ChatHost};
        use crate::lane::session_registry::{self, SessionMode};
        use crate::repo::state::{build_test_app_state, insert_test_lane};
        use crate::repo::unison_server::dispatch_repo_method;

        let _state_dir = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let addr = insert_test_lane(&state, "vptest-agy-fork", SessionMode::Tui).await;
        let source =
            session_registry::create(&addr.repo, "lead", "claude", "agy", SessionMode::Gui, true)
                .unwrap();
        let settings: crate::conversation::EngineSettings =
            serde_json::from_value(serde_json::json!({"agy": {"model": "gemini-4-neon-high"}}))
                .unwrap();
        session_registry::set_settings(
            &addr.repo,
            "lead",
            "claude",
            source,
            Some(settings.clone()),
        )
        .unwrap();
        let (agent, connector) = FakeAgent::new(Script {
            agy: true,
            ..Script::default()
        });
        let host = AcpAgentHost::spawn_with(
            AcpHostConfig {
                engine: AcpEngine::Agy,
                cwd: "/tmp/vp-acp".into(),
                repo: addr.repo.clone(),
                lane: format!("lead#{source}"),
                lane_label: "lead".into(),
                session_key: source,
                session_id: None,
                config_intent: Vec::new(),
                additional_directories: Vec::new(),
            },
            connector,
        )
        .expect("起動");
        let port = host.take_replay_port().unwrap();
        port.source.attach().await.unwrap();
        state.lane_pool.write().await.insert_chat_engine_for_test(
            &addr,
            source,
            ChatEngineSlot {
                host: ChatHost::Agy(host),
                pump: tokio::spawn(async {}),
                last_event_at: Default::default(),
                turn_active: Default::default(),
            },
        );
        let fork = |extra: serde_json::Value| {
            let mut payload = serde_json::json!({"lane": addr.to_string(), "session": source});
            payload
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            dispatch_repo_method(&state, "conversation_session_fork", payload)
        };

        let res = fork(serde_json::json!({"message_id": "step-3"}))
            .await
            .unwrap();
        let key = res["session"].as_u64().unwrap() as u32;
        assert_ne!(key, source);
        let reg = session_registry::load(&addr.repo, "lead", "claude");
        let entry = |key| reg.sessions.iter().find(|s| s.key == key).unwrap();
        assert_eq!(entry(key).conversation.as_deref(), Some("fork-1"));
        assert_eq!(entry(key).agent, "agy");
        assert_eq!(entry(key).mode, SessionMode::Gui);
        assert_eq!(entry(key).settings, Some(settings), "設定を引き継ぐ");
        assert_eq!(reg.focused, key, "注視が移る");
        assert_eq!(
            entry(source).conversation.as_deref(),
            Some("new-1"),
            "分岐元は変わらない"
        );
        assert_eq!(
            agent.params_of("session/fork")[0]["_meta"]["jetbrains"]["air"]["fork"]["messageId"],
            "step-3"
        );

        // Sub-lane への分岐は、頼んだ時点の最後の応答に固定する。後から会話が進んでも動かない。
        let source_session = |key| {
            let pool = state.lane_pool.clone();
            let addr = addr.clone();
            async move {
                pool.read()
                    .await
                    .resolve_chat_session(&addr, Some(key))
                    .unwrap()
            }
        };
        let (handle, none) = super::fork_source(&state, &addr, &source_session(source).await)
            .await
            .unwrap();
        assert_eq!(none, None, "応答がまだ無い");
        let err = fork(serde_json::json!({"target": "lane"}))
            .await
            .unwrap_err();
        assert!(err.contains("本文の応答がない"), "{err}");
        for (prompt, reply) in [("q1", Some("step-1")), ("q2", Some("step-4")), ("q3", None)] {
            state
                .lane_pool
                .read()
                .await
                .submit_chat(&addr, Some(source), prompt, &[])
                .await
                .unwrap();
            if let Some(id) = reply {
                agent.update(serde_json::json!({
                    "sessionUpdate": "agent_message_chunk", "messageId": id,
                    "content": {"type": "text", "text": "a"},
                }));
            }
            while !agent
                .params_of("session/prompt")
                .iter()
                .any(|p| p["prompt"][0]["text"] == prompt)
            {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            agent.end_turn();
            while handle.is_busy() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            assert_eq!(
                handle.latest_reply_id().await.unwrap().as_deref(),
                reply,
                "前の turn の応答を最新と取り違えない（{prompt}）"
            );
        }

        // engine が別の会話を開いていたら、その会話を分岐しない。
        let mut stale = source_session(source).await;
        stale.conversation = Some("lost-1".into());
        let err = super::fork_source(&state, &addr, &stale)
            .await
            .err()
            .unwrap();
        assert!(err.contains("新しい会話に切り替わりました"), "{err}");

        // 断る場面では、session を増やさない。
        let before = reg.sessions.len();
        let err = fork(serde_json::json!({"target": "window"}))
            .await
            .unwrap_err();
        assert!(err.contains("target"), "{err}");
        let err = fork(serde_json::json!({"session": 1})).await.unwrap_err();
        assert!(err.contains("agy だけ"), "{err}");
        let handle = state
            .lane_pool
            .read()
            .await
            .intent_config_handle(crate::conversation::EngineKind::Agy, &addr, source)
            .unwrap();
        assert!(!handle.is_busy());
        state
            .lane_pool
            .read()
            .await
            .submit_chat(&addr, Some(source), "長い仕事", &[])
            .await
            .unwrap();
        for target in ["session", "lane"] {
            let err = fork(serde_json::json!({"target": target}))
                .await
                .unwrap_err();
            assert!(err.contains("応答の途中"), "{target}: {err}");
        }
        assert_eq!(
            session_registry::load(&addr.repo, "lead", "claude")
                .sessions
                .len(),
            before
        );
    }

    #[tokio::test]
    async fn interrupt_to_a_live_engine_routes_nothing() {
        use crate::conversation::acp_host::testing::{FakeAgent, Script};
        use crate::conversation::acp_host::{AcpAgentHost, AcpEngine, AcpHostConfig};
        use crate::conversation::{ChatEngineSlot, ChatHost};
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;
        use std::time::Duration;

        let _state_dir = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let address = LaneAddress::sub("vp", "live");
        state.lane_pool.write().await.insert(LaneInfo {
            id: Default::default(),
            address: address.clone(),
            state: LaneState::Running,
            agent: "agy".to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            pid: None,
            cwd: std::env::temp_dir().to_string_lossy().to_string(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            sessions: None,
            engine_session_id: None,
            agent_name: None,
            flow_state: None,
        });

        let (_agent, connector) = FakeAgent::new(Script::default());
        let host = AcpAgentHost::spawn_with(
            AcpHostConfig {
                engine: AcpEngine::Agy,
                cwd: "/tmp/vp-acp".into(),
                repo: "vp".into(),
                lane: "live".into(),
                lane_label: "live".into(),
                session_key: 1,
                session_id: None,
                config_intent: Vec::new(),
                additional_directories: Vec::new(),
            },
            connector,
        )
        .expect("起動");
        let port = host.take_replay_port().expect("履歴の口");
        port.source.attach().await.expect("会話は確定する");
        assert!(!host.exited());
        state.lane_pool.write().await.insert_chat_engine_for_test(
            &address,
            1,
            ChatEngineSlot {
                host: ChatHost::Agy(host),
                pump: tokio::spawn(async {}),
                last_event_at: Default::default(),
                turn_active: Default::default(),
            },
        );
        let (_id, mut srx) = state
            .topic_router
            .subscribe("repo/conversation/data/vp~lane~live/event")
            .await;

        dispatch_repo_method(
            &state,
            "conversation_interrupt",
            serde_json::json!({ "lane": address.to_string(), "session": 1 }),
        )
        .await
        .expect("生きている engine への停止は Ok");

        assert!(
            tokio::time::timeout(Duration::from_millis(200), srx.recv())
                .await
                .is_err(),
            "生きている engine への停止では topic に何も流さない"
        );
    }

    #[tokio::test]
    async fn session_now_routes_nowline_to_session_topic() {
        use crate::conversation::ConversationEvent;
        use crate::protocol::RepoMessage;
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let _state_dir = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let (_id, mut srx) = state
            .topic_router
            .subscribe("repo/conversation/data/vp~lane~lead/event")
            .await;

        let resp = dispatch_repo_method(
            &state,
            "session_now",
            serde_json::json!({ "lane": "vp/root", "session": 3, "text": "panic 箇所を特定中" }),
        )
        .await
        .expect("session_now");
        assert_eq!(resp["session"], 3);

        let (topic, msg) = tokio::time::timeout(std::time::Duration::from_secs(1), srx.recv())
            .await
            .expect("timeout")
            .expect("recv");
        assert_eq!(topic, "repo/conversation/data/vp~lane~lead/event");
        match msg {
            RepoMessage::ConversationEvent {
                lane,
                session,
                event,
                ..
            } => {
                assert_eq!(lane, "vp/lane/lead", "route には canonical が流れる");
                assert_eq!(session, 3);
                assert_eq!(
                    event,
                    ConversationEvent::NowLine {
                        text: "panic 箇所を特定中".into()
                    }
                );
            }
            other => panic!("想定外の message: {other:?}"),
        }

        let err = dispatch_repo_method(
            &state,
            "session_now",
            serde_json::json!({ "lane": "vp/lead", "text": "  " }),
        )
        .await
        .expect_err("空 text は拒否");
        assert!(err.contains("text"), "エラーが理由を運ぶ: {err}");
    }

    #[tokio::test]
    async fn conversation_set_settings_gates_on_session_agent() {
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let _state_dir = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;

        let build = |name: &str, agent: &str| LaneInfo {
            id: Default::default(),
            address: LaneAddress::sub("vp", name),
            state: LaneState::Running,
            agent: agent.to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            pid: None,
            cwd: std::env::temp_dir().to_string_lossy().to_string(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            sessions: None,
            engine_session_id: None,
            agent_name: None,
            flow_state: None,
        };

        crate::lane::session_registry::create_root(
            "vp",
            "mixed",
            "codex",
            "claude",
            crate::lane::session_registry::SessionMode::Tui,
        )
        .expect("claude session を root に");
        state
            .lane_pool
            .write()
            .await
            .insert(build("mixed", "codex"));
        let lane = LaneAddress::sub("vp", "mixed").to_string();

        dispatch_repo_method(
            &state,
            "conversation_set_settings",
            serde_json::json!({ "lane": lane.as_str(), "session": 2, "settings": {"claude": {"model": "sonnet"}} }),
        )
        .await
        .expect("claude session は切替可（lane agent=codex に引きずられない）");
        let reg = crate::lane::session_registry::load("vp", "mixed", "codex");
        assert_eq!(
            reg.sessions
                .iter()
                .find(|s| s.key == 2)
                .and_then(|s| s.settings.as_ref())
                .and_then(crate::conversation::EngineSettings::claude)
                .and_then(|c| c.model.as_deref()),
            Some("sonnet"),
            "model が session 2 の registry entry に永続される"
        );
        assert_eq!(
            reg.sessions
                .iter()
                .find(|s| s.key == 1)
                .and_then(|s| s.settings.clone()),
            None,
            "他 session は無傷（per-session — 旧 lane 単位との違いの核）"
        );

        let err = dispatch_repo_method(
            &state,
            "conversation_set_settings",
            serde_json::json!({ "lane": lane.as_str(), "session": 1, "settings": {"claude": {"model": "sonnet"}} }),
        )
        .await
        .expect_err("codex session に claude settings は書けない");
        assert!(err.contains("一致しません"), "engine 不一致を指す: {err}");

        let err = dispatch_repo_method(
            &state,
            "conversation_set_settings",
            serde_json::json!({ "lane": lane.as_str(), "session": 1, "settings": null }),
        )
        .await
        .expect_err("codex session に null は Err");
        assert!(err.contains("戻せません"), "{err}");

        let err = dispatch_repo_method(
            &state,
            "conversation_set_settings",
            serde_json::json!({ "lane": lane.as_str(), "session": 2, "settings": {"unknown_engine": {"model": "x"}} }),
        )
        .await
        .expect_err("未知 engine の settings は受けない");
        assert!(err.contains("settings が不正"), "{err}");

        let err = dispatch_repo_method(
            &state,
            "conversation_set_settings",
            serde_json::json!({"lane":lane.as_str(),"session":2,"settings":{"grok":{"model":"x"}}}),
        )
        .await
        .expect_err("Grok の実 host が無ければ registry には書かない");
        assert!(err.contains("grok の chat が起動していません"), "{err}");

        let err = dispatch_repo_method(
            &state,
            "conversation_set_settings",
            serde_json::json!({ "lane": lane.as_str(), "settings": {"claude": {"model": "sonnet"}} }),
        )
        .await
        .expect_err("session 必須");
        assert!(err.contains("session"), "{err}");
    }

    #[tokio::test]
    async fn conversation_submit_missing_fields_is_graceful() {
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let state = build_test_app_state().await;
        assert!(
            dispatch_repo_method(
                &state,
                "conversation_submit",
                serde_json::json!({ "prompt": "hi" })
            )
            .await
            .is_err(),
            "lane 欠落は Err"
        );
        assert!(
            dispatch_repo_method(
                &state,
                "conversation_submit",
                serde_json::json!({ "lane": "vp/lead" })
            )
            .await
            .is_err(),
            "prompt 欠落は Err"
        );
        assert!(
            dispatch_repo_method(
                &state,
                "conversation_submit",
                serde_json::json!({ "lane": "vp/lead", "prompt": "hi" })
            )
            .await
            .is_err(),
            "未登録 lane は Err"
        );
    }

    #[tokio::test]
    async fn conversation_submit_rejected_in_tui_mode() {
        use crate::lane::session_registry::SessionMode;
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let _state_dir = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        insert_test_lane(&state, "vptest-c1-tui", SessionMode::Tui).await;
        let err = dispatch_repo_method(
            &state,
            "conversation_submit",
            serde_json::json!({ "lane": "vptest-c1-tui/lead", "prompt": "hi" }),
        )
        .await
        .expect_err("tui mode は Err");
        assert!(
            err.contains("session_set_mode"),
            "現役の切替 verb を案内するメッセージであること: {err}"
        );
    }

    #[tokio::test]
    async fn session_set_mode_requires_session_and_switches_that_session() {
        use crate::lane::session_registry::{self, SessionMode};
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        // 隔離しないと実 state dir を汚染し、2 回目以降の run が no-op 早期 return で落ちる。
        let _state_dir = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let addr = insert_test_lane(&state, "vptest-ssa", SessionMode::Tui).await;
        let lane = "vptest-ssa/lead";

        assert!(
            dispatch_repo_method(
                &state,
                "session_set_mode",
                serde_json::json!({ "lane": lane })
            )
            .await
            .is_err(),
            "session 未指定は Err"
        );
        assert!(
            dispatch_repo_method(
                &state,
                "session_set_mode",
                serde_json::json!({ "lane": lane, "session": 1, "mode": "bogus" })
            )
            .await
            .is_err(),
            "mode 不正は Err"
        );

        let root = crate::repo::lane::LanePool::root_session_key(&addr);
        let res = dispatch_repo_method(
            &state,
            "session_set_mode",
            serde_json::json!({ "lane": lane, "session": root, "mode": "gui" }),
        )
        .await
        .expect("tui→chat ok");
        assert_eq!(res["mode"], "gui");
        assert_eq!(res["session"], root);
        assert_eq!(
            session_registry::root_mode(&addr.repo, "lead"),
            SessionMode::Gui,
            "root session の mode が registry に永続する"
        );
        assert_eq!(
            state.lane_pool.read().await.root_mode(&addr),
            SessionMode::Gui,
            "boot spawn / nudge 配送が使う読み手（pool.root_mode）が新しい mode を見る"
        );

        dispatch_repo_method(
            &state,
            "session_set_mode",
            serde_json::json!({ "lane": lane, "session": root, "mode": "gui" }),
        )
        .await
        .expect("chat→chat no-op ok");

        assert!(
            dispatch_repo_method(
                &state,
                "session_set_mode",
                serde_json::json!({ "lane": lane, "session": 99, "mode": "gui" })
            )
            .await
            .is_err(),
            "実在しない session は Err"
        );
    }

    #[tokio::test]
    async fn session_set_mode_gui_requires_chat_capable_agent() {
        use crate::lane::session_registry::{self, SessionMode};
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let _state_dir = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let addr = insert_test_lane(&state, "vptest-cap", SessionMode::Tui).await;
        let lane = "vptest-cap/lead";

        let shell = session_registry::create(
            &addr.repo,
            "lead",
            "claude",
            "shell",
            SessionMode::Tui,
            false,
        )
        .expect("shell session 作成");

        let err = dispatch_repo_method(
            &state,
            "session_set_mode",
            serde_json::json!({ "lane": lane, "session": shell, "mode": "gui" }),
        )
        .await
        .expect_err("shell session の chat 化は Err");
        assert!(
            err.contains("shell") || err.contains("gui"),
            "エラーは能力不足を説明する（got={err}）"
        );

        dispatch_repo_method(
            &state,
            "session_set_mode",
            serde_json::json!({ "lane": lane, "session": shell, "mode": "tui" }),
        )
        .await
        .expect("tui 方向は engine を問わず通る");
    }

    #[tokio::test]
    #[ignore = "requires claude CLI + subscription"]
    async fn conversation_submit_roundtrip() {
        use crate::conversation::ConversationEvent;
        use crate::lane::session_registry::SessionMode;
        use crate::protocol::RepoMessage;
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;
        use std::time::Duration;

        let _state_dir = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        // 実在 repo だと registry の本物の会話 id で resume して temp cwd と食い違うので、repo 名はテスト固有にする。
        insert_test_lane(&state, "vptest-c1-rt", SessionMode::Gui).await;
        let (_id, mut srx) = state
            .topic_router
            .subscribe("repo/conversation/data/vptest-c1-rt~lead/event")
            .await;

        dispatch_repo_method(
            &state,
            "conversation_submit",
            serde_json::json!({ "lane": "vptest-c1-rt/lead", "prompt": "Reply with exactly: PONG" }),
        )
        .await
        .expect("conversation_submit ok");

        let mut got_init = false;
        let mut text = String::new();
        let mut got_done = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_secs(90), srx.recv()).await {
                Ok(Some((_topic, RepoMessage::ConversationEvent { event, .. }))) => match event {
                    ConversationEvent::SessionInit { .. } => got_init = true,
                    ConversationEvent::MessageChunk { text: t } => text.push_str(&t),
                    ConversationEvent::TurnCompleted { .. } => {
                        got_done = true;
                        break;
                    }
                    ConversationEvent::Error { message } => panic!("engine error: {message}"),
                    _ => {}
                },
                _ => break,
            }
        }

        assert!(got_init, "SessionInit が topic に届く");
        assert!(got_done, "TurnCompleted が topic に届く");
        assert!(text.to_uppercase().contains("PONG"), "本文 PONG: {text:?}");
    }

    #[test]
    fn prepend_wire_system_reminder_formats_unread_and_delegation() {
        assert_eq!(
            super::prepend_wire_system_reminder("元の質問", 0, None),
            "元の質問"
        );
        let wire_only = super::prepend_wire_system_reminder("元の質問", 3, None);
        assert_eq!(
            wire_only,
            "<system-reminder>\n[VP wire] 未読の wire メッセージが 3 件あります。mcp__vantage-point__wire_recv で受信し、command メッセージは処理後に mcp__vantage-point__wire_ack してください。\n</system-reminder>\n\n元の質問"
        );
        let both = super::prepend_wire_system_reminder(
            "元の質問",
            1,
            Some("📋 未配達の委譲 1 件:\n委譲 dlg-1 → Done: ok。"),
        );
        assert!(
            both.starts_with(
                "<system-reminder>\n[VP wire] 未読の wire メッセージが 1 件あります。"
            )
        );
        assert!(both.contains("📋 未配達の委譲 1 件:"));
        assert!(both.ends_with("</system-reminder>\n\n元の質問"));

        assert_eq!(
            crate::conversation::transcript::clean_user_message_text(&both).as_deref(),
            Some("元の質問")
        );
    }

    #[tokio::test]
    async fn conversation_submit_injects_wire_unread_only_for_root_and_strips_on_replay() {
        use crate::conversation::acp_host::testing::{FakeAgent, Script};
        use crate::conversation::{
            AcpAgentHost, AcpEngine, AcpHostConfig, ChatEngineSlot, ChatHost, ConversationEvent,
        };
        use crate::lane::session_registry::{self, SessionMode};
        use crate::protocol::RepoMessage;
        use crate::repo::conversation_pump::spawn_recovering_conversation_pump;
        use crate::repo::unison_server::dispatch_repo_method;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _isolated = crate::test_env::state_dir_async().await;
        let state = crate::repo::state::build_test_app_state().await;
        let addr = insert_test_lane(&state, "wire-inject-test", SessionMode::Gui).await;
        session_registry::create_root(&addr.repo, "lead", "claude", "agy", SessionMode::Gui)
            .unwrap();
        let root_key = session_registry::load(&addr.repo, "lead", "claude").root;
        let side_key =
            session_registry::create(&addr.repo, "lead", "claude", "agy", SessionMode::Gui, true)
                .unwrap();
        assert_ne!(root_key, side_key);

        let fetch_calls = Arc::new(AtomicUsize::new(0));
        let seen_agents = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let fetch_calls_c = Arc::clone(&fetch_calls);
        let seen_agents_c = Arc::clone(&seen_agents);
        state.set_test_wire_unread_fetcher(Some(Arc::new(move |agent_addr: String| {
            let fetch_calls = Arc::clone(&fetch_calls_c);
            let seen_agents = Arc::clone(&seen_agents_c);
            Box::pin(async move {
                fetch_calls.fetch_add(1, Ordering::SeqCst);
                seen_agents.lock().unwrap().push(agent_addr);
                (2, None)
            })
        })));

        let mount_fake = |session_key: u32, router: Arc<crate::repo::topic_router::TopicRouter>| {
            let (agent, connector) = FakeAgent::new(Script::default());
            let host = AcpAgentHost::spawn_with(
                AcpHostConfig {
                    engine: AcpEngine::Agy,
                    cwd: "/tmp".into(),
                    repo: addr.repo.clone(),
                    lane: session_registry::session_label("lead", session_key),
                    lane_label: "lead".into(),
                    session_key,
                    session_id: None,
                    config_intent: vec![],
                    additional_directories: Vec::new(),
                },
                connector,
            )
            .unwrap();
            let rx = host.subscribe();
            let replay = host.take_replay_port();
            let activity = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let turn_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let pump = spawn_recovering_conversation_pump(
                addr.canonical(),
                session_key,
                rx,
                router,
                None,
                Arc::clone(&activity),
                Arc::clone(&turn_active),
                None,
                replay,
            );
            (
                agent,
                ChatEngineSlot {
                    host: ChatHost::Agy(host),
                    pump,
                    last_event_at: activity,
                    turn_active,
                },
            )
        };

        let (root_agent, root_slot) = mount_fake(root_key, Arc::clone(&state.topic_router));
        let (side_agent, side_slot) = mount_fake(side_key, Arc::clone(&state.topic_router));
        {
            let mut pool = state.lane_pool.write().await;
            pool.insert_chat_engine_for_test(&addr, root_key, root_slot);
            pool.insert_chat_engine_for_test(&addr, side_key, side_slot);
        }

        dispatch_repo_method(
            &state,
            "conversation_submit",
            serde_json::json!({ "lane": addr.canonical(), "prompt": "補助タブの質問" }),
        )
        .await
        .unwrap();
        side_agent.wait_for("session/prompt").await;
        side_agent.end_turn();
        assert_eq!(fetch_calls.load(Ordering::SeqCst), 0);
        let side_prompt_text = side_agent
            .log
            .lock()
            .unwrap()
            .iter()
            .find(|(m, _)| m == "session/prompt")
            .unwrap()
            .1["prompt"][0]["text"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(side_prompt_text, "補助タブの質問");

        dispatch_repo_method(
            &state,
            "conversation_submit",
            serde_json::json!({
                "lane": addr.canonical(),
                "session": root_key,
                "prompt": "本題をよろしく"
            }),
        )
        .await
        .unwrap();
        root_agent.wait_for("session/prompt").await;
        root_agent.end_turn();
        assert_eq!(fetch_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            seen_agents.lock().unwrap().as_slice(),
            &["agent@wire-inject-test".to_string()]
        );
        let root_prompt_text = root_agent
            .log
            .lock()
            .unwrap()
            .iter()
            .find(|(m, _)| m == "session/prompt")
            .unwrap()
            .1["prompt"][0]["text"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(root_prompt_text.contains("<system-reminder>"));
        assert!(root_prompt_text.contains("未読の wire メッセージが 2 件あります"));
        assert!(root_prompt_text.ends_with("</system-reminder>\n\n本題をよろしく"));

        let topic = format!(
            "repo/conversation/data/{}/event",
            addr.canonical().replace('/', "~")
        );
        let (_id, mut topic_rx) = state.topic_router.subscribe(&topic).await;
        dispatch_repo_method(
            &state,
            "conversation_demand_start",
            serde_json::json!({ "lane": addr.canonical(), "session": root_key }),
        )
        .await
        .unwrap();
        let mut replayed_users = Vec::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some((_, RepoMessage::ConversationEvent { session, event, .. }))) =
                tokio::time::timeout(std::time::Duration::from_secs(2), topic_rx.recv()).await
            {
                if session != root_key {
                    continue;
                }
                match event {
                    ConversationEvent::UserMessage { text } => replayed_users.push(text),
                    ConversationEvent::ReplayEnd { .. } => break,
                    _ => {}
                }
            }
        }
        assert!(
            replayed_users
                .iter()
                .all(|t| !t.contains("<system-reminder>")),
            "replay に system-reminder が露出してはならない: {replayed_users:?}"
        );
        assert!(
            replayed_users.iter().any(|t| t == "本題をよろしく"),
            "元の発話自体は replay に残る: {replayed_users:?}"
        );

        let vpcode_key = session_registry::create(
            &addr.repo,
            "lead",
            "claude",
            "vpcode",
            SessionMode::Gui,
            false,
        )
        .unwrap();
        super::record_user_message_if_transcriptless(
            &state,
            &addr.canonical(),
            Some(vpcode_key),
            "素のプロンプト",
        )
        .await;
        let vpcode_label = session_registry::session_label("lead", vpcode_key);
        crate::conversation::replay_log::append(
            &addr.repo,
            &vpcode_label,
            &ConversationEvent::UserMessage {
                text: "<system-reminder>\nold\n</system-reminder>\n\n古い発話".into(),
            },
        )
        .unwrap();
        let loaded = crate::conversation::replay_log::load(&addr.repo, &vpcode_label);
        assert_eq!(
            loaded[0],
            ConversationEvent::UserMessage {
                text: "素のプロンプト".into()
            }
        );

        dispatch_repo_method(
            &state,
            "conversation_demand_start",
            serde_json::json!({ "lane": addr.canonical(), "session": vpcode_key }),
        )
        .await
        .unwrap();
        let mut vpcode_users = Vec::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some((_, RepoMessage::ConversationEvent { session, event, .. }))) =
                tokio::time::timeout(std::time::Duration::from_secs(2), topic_rx.recv()).await
            {
                if session != vpcode_key {
                    continue;
                }
                match event {
                    ConversationEvent::UserMessage { text } => vpcode_users.push(text),
                    ConversationEvent::ReplayEnd { .. } => break,
                    _ => {}
                }
            }
        }
        assert_eq!(vpcode_users, vec!["素のプロンプト", "古い発話"]);
    }

    #[tokio::test]
    async fn resolve_root_wire_agent_guards_sub_lane_focus_and_mode() {
        use crate::lane::session_registry::{self, SessionMode};
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};

        let _isolated = crate::test_env::state_dir_async().await;
        let state = crate::repo::state::build_test_app_state().await;

        let sub_addr = LaneAddress::sub("myrepo", "feat-x");
        session_registry::set_root_mode("myrepo", "feat-x", "claude", SessionMode::Gui).unwrap();
        state.lane_pool.write().await.insert(LaneInfo {
            id: Default::default(),
            address: sub_addr.clone(),
            state: LaneState::Running,
            agent: "claude".to_string(),
            created_at: "2026-12-06T00:00:00Z".to_string(),
            pid: None,
            cwd: "/tmp/feat-x".to_string(),
            sub_status: None,
            branch: Some("wip/feat-x".to_string()),
            cc_session_id: None,
            engine_session_id: None,
            agent_name: Some("claude".to_string()),
            sessions: None,
            flow_state: None,
        });

        let root_key = session_registry::load("myrepo", "feat-x", "claude").root;
        assert_eq!(
            super::resolve_root_wire_agent(&state, &sub_addr, None)
                .await
                .as_deref(),
            Some("agent@myrepo/feat-x")
        );
        assert_eq!(
            super::resolve_root_wire_agent(&state, &sub_addr, Some(root_key))
                .await
                .as_deref(),
            Some("agent@myrepo/feat-x")
        );

        let side = session_registry::create(
            "myrepo",
            "feat-x",
            "claude",
            "claude",
            SessionMode::Gui,
            true,
        )
        .unwrap();
        assert_eq!(
            super::resolve_root_wire_agent(&state, &sub_addr, None).await,
            None
        );
        assert_eq!(
            super::resolve_root_wire_agent(&state, &sub_addr, Some(side)).await,
            None
        );
        assert_eq!(
            super::resolve_root_wire_agent(&state, &sub_addr, Some(root_key))
                .await
                .as_deref(),
            Some("agent@myrepo/feat-x")
        );

        let tui_addr = insert_test_lane(&state, "tui-only", SessionMode::Tui).await;
        assert_eq!(
            super::resolve_root_wire_agent(&state, &tui_addr, None).await,
            None
        );
    }

    #[tokio::test]
    async fn query_wire_unread_with_fails_open_on_error_and_timeout() {
        use std::time::Duration;

        let (total, deleg) = super::query_wire_unread_with(
            "agent@vp",
            async { Err("daemon unreachable".to_string()) },
            async { Err("daemon unreachable".to_string()) },
            Duration::from_millis(50),
        )
        .await;
        assert_eq!(total, 0);
        assert_eq!(deleg, None);

        let (total2, deleg2) = super::query_wire_unread_with(
            "agent@vp",
            async { Ok(serde_json::json!({ "total": 4 })) },
            std::future::pending::<Result<serde_json::Value, String>>(),
            Duration::from_millis(30),
        )
        .await;
        assert_eq!(total2, 4);
        assert_eq!(deleg2, None);

        let start = std::time::Instant::now();
        let (total3, deleg3) = super::query_wire_unread_with(
            "agent@vp",
            std::future::pending::<Result<serde_json::Value, String>>(),
            std::future::pending::<Result<serde_json::Value, String>>(),
            Duration::from_millis(30),
        )
        .await;
        assert_eq!(total3, 0);
        assert_eq!(deleg3, None);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn live_claude_settings_change_keeps_pid_updates_catalog_and_rejects_errors_without_saving()
     {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;

        use crate::conversation::{ChatEngineSlot, ChatHost, ClaudeHost, ClaudeHostConfig};
        use crate::lane::session_registry::{self, SessionMode};
        use crate::repo::lane::lifecycle::build_lanes_snapshot;
        use crate::repo::unison_server::dispatch_repo_method;

        let isolated = crate::test_env::state_dir_async().await;
        let requests_log = isolated.path().join("claude-requests.jsonl");
        let script = isolated.path().join("fake-claude-live");
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/sh
case "$*" in
  *--input-format*) ;;
  *) exit 1 ;;
esac
while IFS= read -r line; do
  printf '%s\n' "$line" >> '{log}'
  rid=$(printf '%s\n' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"models":[{{"value":"default","resolvedModel":"claude-opus-5-5","displayName":"Default (recommended)","supportsEffort":true,"supportedEffortLevels":["low","medium","high","xhigh","max"]}},{{"value":"claude-opus-4-6","resolvedModel":"claude-opus-4-6","displayName":"Opus 4.6","supportsEffort":true,"supportedEffortLevels":["low","medium","high","max"]}},{{"value":"claude-haiku-4-5-20251001","resolvedModel":"claude-haiku-4-5-20251001","displayName":"Haiku 4.5","supportsThinkingOff":true}}]}}}}}}\n' "$rid"
      printf '{{"type":"system","subtype":"init","session_id":"sess-live-1","model":"claude-opus-5-5","cwd":"/tmp"}}\n'
      ;;
    *'"subtype":"set_model"'*'"model":"broken-model"'*)
      printf '{{"type":"control_response","response":{{"subtype":"error","request_id":"%s","error":"Model broken-model not found"}}}}\n' "$rid"
      ;;
    *'"subtype":"set_model"'*)
      m=$(printf '%s\n' "$line" | sed -n 's/.*"model":"\([^"]*\)".*/\1/p')
      [ "$m" = "default" ] && m="claude-opus-5-5"
      printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"model":"%s"}}}}}}\n' "$rid" "$m"
      ;;
    *'"subtype":"apply_flag_settings"'*)
      printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s"}}}}\n' "$rid"
      ;;
  esac
done
"#,
                log = requests_log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let state = crate::repo::state::build_test_app_state().await;
        let addr = insert_test_lane(&state, "claude-live", SessionMode::Gui).await;
        let host = ClaudeHost::spawn(ClaudeHostConfig {
            cwd: isolated.path().to_string_lossy().into_owned(),
            repo: addr.repo.clone(),
            lane: "lead".into(),
            lane_label: "lead".into(),
            session_key: 1,
            resume_session_id: None,
            settings: Default::default(),
            permission_mode: None,
            claude_cli_path: Some(script.to_string_lossy().into_owned()),
        })
        .expect("spawn fake claude");
        let initial_pid = host.pid().expect("initial pid");
        state.lane_pool.write().await.insert_chat_engine_for_test(
            &addr,
            1,
            ChatEngineSlot {
                host: ChatHost::Claude(Box::new(host)),
                pump: tokio::spawn(async {}),
                last_event_at: Default::default(),
                turn_active: Default::default(),
            },
        );

        // 1. initialize 応答後に catalog 由来の model / effort 候補が投影されること
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let snap = build_lanes_snapshot(&state).await;
            let s1 = &snap[0].sessions.as_ref().unwrap().sessions[0];
            if s1
                .model_choices
                .iter()
                .any(|c| c.value == "claude-opus-4-6")
            {
                let efforts: Vec<&str> =
                    s1.effort_choices.iter().map(|c| c.value.as_str()).collect();
                assert_eq!(efforts, ["", "low", "medium", "high", "xhigh", "max"]);
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "initialize の catalog が lane snapshot に投影されない"
            );
            tokio::time::sleep(Duration::from_millis(30)).await;
        }

        // 2. model・effort 変更が再起動なし（同一 PID）で control_request として送られ、model 別の effort 候補に絞られること
        dispatch_repo_method(
            &state,
            "conversation_set_settings",
            serde_json::json!({
                "lane": addr.canonical(),
                "session": 1,
                "settings": {"claude": {"model": "claude-opus-4-6", "effort": "high"}},
            }),
        )
        .await
        .expect("live settings update succeeds");

        let pid_after = state.lane_pool.read().await.chat_engine_pid(&addr, 1);
        assert_eq!(
            pid_after,
            Some(initial_pid),
            "稼働中の ClaudeHost を落とさず同一 PID を維持する"
        );
        let log_text = std::fs::read_to_string(&requests_log).unwrap();
        assert!(log_text.contains(r#""subtype":"set_model""#));
        assert!(log_text.contains(r#""model":"claude-opus-4-6""#));
        assert!(log_text.contains(r#""subtype":"apply_flag_settings""#));
        assert!(log_text.contains(r#""effortLevel":"high""#));

        let snap = build_lanes_snapshot(&state).await;
        let s1 = &snap[0].sessions.as_ref().unwrap().sessions[0];
        let efforts_46: Vec<&str> = s1.effort_choices.iter().map(|c| c.value.as_str()).collect();
        assert_eq!(
            efforts_46,
            ["", "low", "medium", "high", "max"],
            "Opus 4.6 では catalog に無い xhigh を出さない"
        );

        // 3. effort 非対応の Haiku 4.5 へ切り替えたとき、持ち越した effort は解除されて候補が空になること
        dispatch_repo_method(
            &state,
            "conversation_set_settings",
            serde_json::json!({
                "lane": addr.canonical(),
                "session": 1,
                "settings": {"claude": {"model": "claude-haiku-4-5-20251001", "effort": "high"}},
            }),
        )
        .await
        .expect("switch to non-effort model clears carry-over effort");
        let reg = session_registry::load(&addr.repo, "lead", "claude");
        let saved = reg.sessions[0]
            .settings
            .as_ref()
            .and_then(crate::conversation::EngineSettings::claude)
            .unwrap();
        assert_eq!(saved.model.as_deref(), Some("claude-haiku-4-5-20251001"));
        assert_eq!(saved.effort, None);
        let snap = build_lanes_snapshot(&state).await;
        assert!(
            snap[0].sessions.as_ref().unwrap().sessions[0]
                .effort_choices
                .is_empty()
        );

        // 4. engine が拒否した設定変更はエラーを返し、registry の保存値を汚さず PID も保つこと
        let err = dispatch_repo_method(
            &state,
            "conversation_set_settings",
            serde_json::json!({
                "lane": addr.canonical(),
                "session": 1,
                "settings": {"claude": {"model": "broken-model"}},
            }),
        )
        .await
        .expect_err("engine error must not be treated as success");
        assert!(err.contains("broken-model"), "unexpected err: {err}");
        let reg_after_err = session_registry::load(&addr.repo, "lead", "claude");
        let saved_after_err = reg_after_err.sessions[0]
            .settings
            .as_ref()
            .and_then(crate::conversation::EngineSettings::claude)
            .unwrap();
        assert_eq!(
            saved_after_err.model.as_deref(),
            Some("claude-haiku-4-5-20251001"),
            "失敗時は直前の有効な設定を保持する"
        );
        assert_eq!(
            state.lane_pool.read().await.chat_engine_pid(&addr, 1),
            Some(initial_pid)
        );

        // 5. effort 非対応 model のまま effort を明示指定したら送信前に拒否されること
        let unsupported = dispatch_repo_method(
            &state,
            "conversation_set_settings",
            serde_json::json!({
                "lane": addr.canonical(),
                "session": 1,
                "settings": {"claude": {"model": "claude-haiku-4-5-20251001", "effort": "low"}},
            }),
        )
        .await
        .expect_err("effort on non-effort model must fail");
        assert!(unsupported.contains("effort"), "{unsupported}");

        // 6. 空文字 ("") や settings: null で再起動なしのまま既定へ戻り、SessionInit.model も更新され、稼働中 progress は消えないこと
        let (_, mut conv_rx) = state
            .topic_router
            .subscribe("repo/conversation/data/claude-live~lane~lead/event")
            .await;
        dispatch_repo_method(
            &state,
            "session_now",
            serde_json::json!({
                "lane": addr.canonical(),
                "session": 1,
                "text": "subagent作業中",
            }),
        )
        .await
        .expect("session_now");
        let _ = conv_rx.try_recv();

        dispatch_repo_method(
            &state,
            "conversation_set_settings",
            serde_json::json!({
                "lane": addr.canonical(),
                "session": 1,
                "settings": {"claude": {"model": "", "effort": ""}},
            }),
        )
        .await
        .expect("empty strings normalize to default live");
        let mut saw_updated_session_init = false;
        while let Ok((_, msg)) = conv_rx.try_recv() {
            if let crate::protocol::RepoMessage::ConversationEvent {
                event: crate::conversation::ConversationEvent::SessionInit { model, .. },
                ..
            } = msg
                && model.as_deref() == Some("claude-opus-5-5")
            {
                saw_updated_session_init = true;
            }
        }
        assert!(
            saw_updated_session_init,
            "set_model 応答の解決済み model で SessionInit が再配信される"
        );
        let progress_after = state
            .topic_router
            .conversation_progress
            .view(&addr.canonical(), 1);
        assert_eq!(
            progress_after.and_then(|p| p.now),
            Some("subagent作業中".to_string()),
            "live model 変更で進行中の progress / now-line を消さない"
        );

        dispatch_repo_method(
            &state,
            "conversation_set_settings",
            serde_json::json!({
                "lane": addr.canonical(),
                "session": 1,
                "settings": null,
            }),
        )
        .await
        .expect("null resets claude settings live");
        let reg_after_reset = session_registry::load(&addr.repo, "lead", "claude");
        assert_eq!(reg_after_reset.sessions[0].settings, None);
        assert_eq!(
            state.lane_pool.read().await.chat_engine_pid(&addr, 1),
            Some(initial_pid)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn concurrent_claude_settings_updates_are_serialized_and_catalog_survives_sleep() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        use crate::conversation::{ChatEngineSlot, ChatHost, ClaudeHost, ClaudeHostConfig};
        use crate::lane::session_registry::{self, SessionMode};
        use crate::repo::lane::lifecycle::build_lanes_snapshot;
        use crate::repo::unison_server::dispatch_repo_method;

        let isolated = crate::test_env::state_dir_async().await;
        let state_file = isolated.path().join("engine-state.txt");
        let script = isolated.path().join("fake-claude-race");
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/sh
case "$*" in
  *--input-format*) ;;
  *) exit 1 ;;
esac
cur_model="default"
cur_effort="default"
while IFS= read -r line; do
  rid=$(printf '%s\n' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"models":[{{"value":"default","displayName":"Default","supportsEffort":true,"supportedEffortLevels":["low","high"]}},{{"value":"sonnet","displayName":"Sonnet","supportsEffort":true,"supportedEffortLevels":["low","high"]}},{{"value":"opus","displayName":"Opus","supportsEffort":true,"supportedEffortLevels":["low","high"]}}]}}}}}}\n' "$rid"
      ;;
    *'"subtype":"set_model"'*)
      m=$(printf '%s\n' "$line" | sed -n 's/.*"model":"\([^"]*\)".*/\1/p')
      cur_model="$m"
      printf '%s %s\n' "$cur_model" "$cur_effort" > '{state_file}'
      if [ "$m" = "sonnet" ]; then
        (sleep 0.15; printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"model":"%s"}}}}}}\n' "$rid" "$m") &
      else
        printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"model":"%s"}}}}}}\n' "$rid" "$m"
      fi
      ;;
    *'"subtype":"apply_flag_settings"'*)
      e=$(printf '%s\n' "$line" | sed -n 's/.*"effortLevel":"\([^"]*\)".*/\1/p')
      [ -z "$e" ] && e="default"
      cur_effort="$e"
      printf '%s %s\n' "$cur_model" "$cur_effort" > '{state_file}'
      printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s"}}}}\n' "$rid"
      ;;
  esac
done
"#,
                state_file = state_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let state = crate::repo::state::build_test_app_state().await;
        let addr = insert_test_lane(&state, "claude-race", SessionMode::Gui).await;
        let notified = Arc::new(AtomicUsize::new(0));
        let notified_cb = Arc::clone(&notified);
        let host = ClaudeHost::spawn_with_projection_observer(
            ClaudeHostConfig {
                cwd: isolated.path().to_string_lossy().into_owned(),
                repo: addr.repo.clone(),
                lane: "lead".into(),
                lane_label: "lead".into(),
                session_key: 1,
                resume_session_id: None,
                settings: Default::default(),
                permission_mode: None,
                claude_cli_path: Some(script.to_string_lossy().into_owned()),
            },
            None,
            Some(Arc::new(move || {
                notified_cb.fetch_add(1, Ordering::SeqCst);
            })),
        )
        .expect("spawn");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while notified.load(Ordering::SeqCst) == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "initialize 完了時に 投影の通知が発火しない"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        state.lane_pool.write().await.insert_chat_engine_for_test(
            &addr,
            1,
            ChatEngineSlot {
                host: ChatHost::Claude(Box::new(host)),
                pump: tokio::spawn(async {}),
                last_event_at: Default::default(),
                turn_active: Default::default(),
            },
        );

        // 並行する 2 件の設定変更（A: sonnet+high [遅延 150ms], B: opus+low [即時]）が交錯せず、
        // 最終的な engine の状態と session_registry の保存値が一致すること
        let lane = addr.canonical();
        let call_a = dispatch_repo_method(
            &state,
            "conversation_set_settings",
            serde_json::json!({
                "lane": lane,
                "session": 1,
                "settings": {"claude": {"model": "sonnet", "effort": "high"}},
            }),
        );
        let call_b = async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            dispatch_repo_method(
                &state,
                "conversation_set_settings",
                serde_json::json!({
                    "lane": addr.canonical(),
                    "session": 1,
                    "settings": {"claude": {"model": "opus", "effort": "low"}},
                }),
            )
            .await
        };
        let (ra, rb) = tokio::join!(call_a, call_b);
        ra.expect("call_a succeeds");
        rb.expect("call_b succeeds");

        let engine_final = std::fs::read_to_string(&state_file).unwrap();
        let reg = session_registry::load(&addr.repo, "lead", "claude");
        let saved = reg.sessions[0]
            .settings
            .as_ref()
            .and_then(crate::conversation::EngineSettings::claude)
            .unwrap();
        let expected_pair = format!(
            "{} {}",
            saved.model.as_deref().unwrap_or("default"),
            saved.effort.as_deref().unwrap_or("default")
        );
        assert_eq!(
            engine_final.trim(),
            expected_pair,
            "並行更新後も実 engine の最終設定と session_registry の保存値が食い違わない"
        );

        // アイドル休眠（drop_chat_engine）の後も LanePool が直近 catalog を保持し候補を維持すること
        let snap_before = build_lanes_snapshot(&state).await;
        assert!(
            !snap_before[0].sessions.as_ref().unwrap().sessions[0]
                .model_choices
                .is_empty()
        );
        assert!(
            state
                .lane_pool
                .write()
                .await
                .drop_chat_engine(&addr, Some(1))
        );
        let snap_after_sleep = build_lanes_snapshot(&state).await;
        let choices_after_sleep: Vec<&str> =
            snap_after_sleep[0].sessions.as_ref().unwrap().sessions[0]
                .model_choices
                .iter()
                .map(|c| c.value.as_str())
                .collect();
        assert_eq!(choices_after_sleep, ["", "sonnet", "opus"]);

        // 既に終了した ClaudeHost スロットが残っていても、その古い catalog でキャッシュを上書きしないこと
        let exited_script = isolated.path().join("fake-claude-exited");
        std::fs::write(
            &exited_script,
            "#!/bin/sh\ncase \"$*\" in *--input-format*) ;; *) exit 1 ;; esac\n\
             IFS= read -r line\n\
             rid=$(printf '%s\\n' \"$line\" | sed -n 's/.*\"request_id\":\"\\([^\"]*\\)\".*/\\1/p')\n\
             printf '{\"type\":\"control_response\",\"response\":{\"subtype\":\"success\",\"request_id\":\"%s\",\"response\":{\"models\":[{\"value\":\"default\",\"displayName\":\"Default\"},{\"value\":\"haiku\",\"displayName\":\"Haiku\"}]}}}\\n' \"$rid\"\n\
             exit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&exited_script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let exited_host = ClaudeHost::spawn(ClaudeHostConfig {
            cwd: isolated.path().to_string_lossy().into_owned(),
            repo: addr.repo.clone(),
            lane: "lead".into(),
            lane_label: "lead".into(),
            session_key: 1,
            resume_session_id: None,
            settings: Default::default(),
            permission_mode: None,
            claude_cli_path: Some(exited_script.to_string_lossy().into_owned()),
        })
        .expect("spawn exited host");
        let wait_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !exited_host.is_finished() {
            assert!(tokio::time::Instant::now() < wait_deadline);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        state.lane_pool.write().await.insert_chat_engine_for_test(
            &addr,
            1,
            ChatEngineSlot {
                host: ChatHost::Claude(Box::new(exited_host)),
                pump: tokio::spawn(async {}),
                last_event_at: Default::default(),
                turn_active: Default::default(),
            },
        );
        let snap_with_exited = build_lanes_snapshot(&state).await;
        let choices_with_exited: Vec<&str> =
            snap_with_exited[0].sessions.as_ref().unwrap().sessions[0]
                .model_choices
                .iter()
                .map(|c| c.value.as_str())
                .collect();
        assert_eq!(
            choices_with_exited,
            ["", "sonnet", "opus"],
            "終了済み ClaudeHost の catalog は優先せずキャッシュを汚さない"
        );
    }

    #[tokio::test]
    async fn lightweight_worktree_adopts_on_chat_actions_without_spawning_tui_and_rejects_missing()
    {
        use crate::lane::session_registry::{self, SessionMode};
        use crate::repo::lane::lifecycle::build_lanes_snapshot;
        use crate::repo::lane::{LaneAddress, LaneLifecycle, LaneState};
        use crate::repo::unison_server::dispatch_repo_method;
        use serde_json::json;

        let _isolated = crate::test_env::state_dir_async().await;
        let db = std::sync::Arc::new(crate::db::VpDb::connect_mem().await.unwrap());
        db.define_schema().await.unwrap();

        let repo = tempfile::tempdir().unwrap();
        let lanes_dir = crate::lane::config::repo_lanes_dir(repo.path());
        std::fs::create_dir_all(lanes_dir.join("shared-icon-catalog")).unwrap();
        std::fs::create_dir_all(lanes_dir.join("plus-chat")).unwrap();

        let mut state = crate::repo::state::build_test_app_state_with(
            repo.path().to_str().unwrap(),
            Some(db.clone()),
        )
        .await;
        std::sync::Arc::get_mut(&mut state).unwrap().repo_name = "creo-ui".into();

        // 1. 起動直後の snapshot 取得や未初期化 TUI への conversation_demand_start では
        //    LanePool にも agent_store にも勝手に入らず、子プロセスも起きない。
        let snap = build_lanes_snapshot(&state).await;
        assert_eq!(snap.len(), 2);
        assert!(
            snap.iter()
                .all(|l| l.state == LaneState::Spawning && l.pid.is_none())
        );
        assert_eq!(state.lane_pool.read().await.count(), 0);
        assert_eq!(
            crate::lane::agent_store::last("creo-ui", "shared-icon-catalog"),
            None
        );

        let demand_before = dispatch_repo_method(
            &state,
            "conversation_demand_start",
            json!({ "lane": "creo-ui/lane/shared-icon-catalog" }),
        )
        .await
        .expect("passive demand_start on lightweight sub");
        assert_eq!(demand_before["status"], "not_chat");
        assert_eq!(
            state.lane_pool.read().await.count(),
            0,
            "受動購読フックだけでは軽量 worktree を採用しない"
        );

        // `+` 押下前の read-only 一覧取得も採用せず成功する。
        let listed = dispatch_repo_method(
            &state,
            "conversation_session_list",
            json!({ "lane": "creo-ui/lane/plus-chat" }),
        )
        .await
        .expect("read-only session_list on lightweight sub");
        assert_eq!(listed["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(state.lane_pool.read().await.count(), 0);

        // 2. `+`（conversation_session_create, agent="agy"）で on-demand 昇格:
        //    仮の #1 も無駄に TUI として残さず Gui で初期化し、TUI PTY は一切起こさない。
        let created = dispatch_repo_method(
            &state,
            "conversation_session_create",
            json!({
                "lane": "creo-ui/lane/plus-chat",
                "agent": "agy",
                "focus": true,
            }),
        )
        .await
        .expect("conversation_session_create adopts lightweight sub");
        assert_eq!(created["status"], "ok");
        assert_eq!(created["session"], 2);
        let plus_addr = LaneAddress::sub("creo-ui", "plus-chat");
        {
            let pool = state.lane_pool.read().await;
            let info = pool.get(&plus_addr).expect("adopted into LanePool");
            assert_eq!(info.state, LaneState::Running);
            assert_eq!(info.pid, None);
            assert_eq!(info.agent, "agy");
            assert!(
                pool.slot_sessions(&plus_addr).is_empty(),
                "Chat 追加で不要な TUI PTY を裏で起こさない"
            );
        }
        let plus_reg = session_registry::load("creo-ui", "plus-chat", "agy");
        assert!(
            plus_reg.sessions.iter().all(|s| s.mode == SessionMode::Gui),
            "root #1 を含む全 session が Gui: {:?}",
            plus_reg.sessions
        );
        assert_eq!(
            crate::lane::agent_store::last("creo-ui", "plus-chat").as_deref(),
            Some("agy")
        );

        // 3. `💬`（session_set_mode -> gui）で on-demand 昇格し、DB にも ready 記録される。
        let switched = dispatch_repo_method(
            &state,
            "session_set_mode",
            json!({
                "lane": "creo-ui/lane/shared-icon-catalog",
                "session": 1,
                "mode": "gui",
            }),
        )
        .await
        .expect("session_set_mode adopts lightweight sub");
        assert_eq!(switched["status"], "ok");
        assert_eq!(switched["mode"], "gui");
        let shared_addr = LaneAddress::sub("creo-ui", "shared-icon-catalog");
        {
            let pool = state.lane_pool.read().await;
            let info = pool.get(&shared_addr).expect("adopted into LanePool");
            assert_eq!(info.state, LaneState::Running);
            assert!(
                pool.slot_sessions(&shared_addr).is_empty(),
                "session_set_mode(gui) で不要な TUI PTY を起こさない"
            );
        }
        assert!(
            crate::lane::agent_store::last("creo-ui", "shared-icon-catalog").is_some(),
            "昇格後は agent_store に記録される"
        );
        let db_key = crate::capability::normalize_path_key(repo.path());
        let db_lanes = db.list_lanes().await.unwrap();
        let (_, persisted) = db_lanes
            .iter()
            .find(|(rk, l)| rk == &db_key && l.address == shared_addr)
            .expect("DB に lane descriptor が記録される");
        assert_eq!(persisted.state, LaneState::Spawning);
        assert_eq!(persisted.pid, None);
        let lifecycles = db.list_lane_lifecycles().await.unwrap();
        assert!(
            lifecycles.iter().any(|(rk, addr, lc)| {
                rk == &db_key
                    && addr == &shared_addr.to_string()
                    && lc == LaneLifecycle::Ready.as_str()
            }),
            "DB に lane_lifecycle=ready が記録される: {lifecycles:?}"
        );

        // 4. 実在しない sub は従来どおり `"Lane not found"` を返す（冪等判定の契約維持）。
        for (method, payload) in [
            (
                "session_set_mode",
                json!({ "lane": "creo-ui/lane/ghost", "session": 1, "mode": "gui" }),
            ),
            (
                "conversation_session_create",
                json!({ "lane": "creo-ui/lane/ghost", "agent": "agy" }),
            ),
            (
                "conversation_session_list",
                json!({ "lane": "creo-ui/lane/ghost" }),
            ),
            (
                "conversation_submit",
                json!({ "lane": "creo-ui/lane/ghost", "prompt": "hi" }),
            ),
        ] {
            let err = dispatch_repo_method(&state, method, payload)
                .await
                .expect_err("non-existent sub must fail");
            assert!(
                err.contains("Lane not found"),
                "{method} must preserve 'Lane not found': {err}"
            );
        }

        // eager 起動された chat host があれば明示解放する。
        let mut pool = state.lane_pool.write().await;
        pool.remove(&shared_addr);
        pool.remove(&plus_addr);
    }

    #[tokio::test]
    async fn lightweight_worktree_with_existing_gui_registry_adopts_on_demand_start() {
        use crate::lane::session_registry::{self, SessionMode};
        use crate::repo::lane::LaneAddress;
        use crate::repo::unison_server::dispatch_repo_method;
        use serde_json::json;

        let _isolated = crate::test_env::state_dir_async().await;
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(crate::lane::config::repo_lanes_dir(repo.path()).join("gui-sub"))
            .unwrap();
        session_registry::set_root_mode("creo-ui", "gui-sub", "vpcode", SessionMode::Gui).unwrap();

        let mut state =
            crate::repo::state::build_test_app_state_with(repo.path().to_str().unwrap(), None)
                .await;
        std::sync::Arc::get_mut(&mut state).unwrap().repo_name = "creo-ui".into();

        let res = dispatch_repo_method(
            &state,
            "conversation_demand_start",
            json!({ "lane": "creo-ui/lane/gui-sub" }),
        )
        .await
        .expect("demand_start on pre-configured Gui lightweight sub");
        assert_ne!(
            res["status"], "not_chat",
            "sessions.json 上で既に Gui の軽量 worktree は adopt して replay できる: {res}"
        );
        let addr = LaneAddress::sub("creo-ui", "gui-sub");
        assert!(state.lane_pool.read().await.contains(&addr));
        state.lane_pool.write().await.remove(&addr);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn lightweight_worktree_handles_spawn_actor_race_mixed_sessions_and_prepersisted_model() {
        use crate::lane::session_registry::{self, SessionMode};
        use crate::repo::lane::{LaneAddress, LaneState};
        use crate::repo::unison_server::dispatch_repo_method;
        use serde_json::json;

        let _isolated = crate::test_env::state_dir_async().await;
        let repo = tempfile::tempdir().unwrap();
        let lanes_dir = crate::lane::config::repo_lanes_dir(repo.path());
        std::fs::create_dir_all(lanes_dir.join("queued-sub")).unwrap();
        std::fs::create_dir_all(lanes_dir.join("mixed-sub")).unwrap();
        std::fs::create_dir_all(lanes_dir.join("model-sub")).unwrap();
        std::fs::create_dir_all(lanes_dir.join("invalid-sub")).unwrap();

        let mut state =
            crate::repo::state::build_test_app_state_with(repo.path().to_str().unwrap(), None)
                .await;
        std::sync::Arc::get_mut(&mut state).unwrap().repo_name = "creo-ui".into();

        // 1. agent_store 記録済みの sub（起動時 LaneSpawnActor キュー待ち）は受動 demand_start で先回り採用しない。
        crate::lane::agent_store::record("creo-ui", "queued-sub", "vpcode").unwrap();
        session_registry::set_root_mode("creo-ui", "queued-sub", "vpcode", SessionMode::Gui)
            .unwrap();
        session_registry::create(
            "creo-ui",
            "queued-sub",
            "vpcode",
            "shell",
            SessionMode::Tui,
            false,
        )
        .unwrap();
        let queued_res = dispatch_repo_method(
            &state,
            "conversation_demand_start",
            json!({ "lane": "creo-ui/lane/queued-sub" }),
        )
        .await
        .expect("demand_start on recorded sub queued for LaneSpawnActor");
        assert_eq!(queued_res["status"], "not_chat");
        assert!(
            !state
                .lane_pool
                .read()
                .await
                .contains(&LaneAddress::sub("creo-ui", "queued-sub")),
            "LaneSpawnActor 待ちの記録済み sub を受動 demand_start が横取りしてはならない"
        );

        // 2. 軽量 worktree で #1: Tui (shell) + #2: Gui (vpcode, focused) の複数 session が既にある場合、
        //    Gui 側の採用時にも reconcile_lane が走り #1 の PtySlot が欠落しない。
        session_registry::create(
            "creo-ui",
            "mixed-sub",
            "shell",
            "vpcode",
            SessionMode::Gui,
            true,
        )
        .unwrap();
        let mixed_res = dispatch_repo_method(
            &state,
            "conversation_demand_start",
            json!({ "lane": "creo-ui/lane/mixed-sub" }),
        )
        .await
        .expect("demand_start on mixed Tui+Gui lightweight sub");
        assert_ne!(mixed_res["status"], "not_chat");
        let mixed_addr = LaneAddress::sub("creo-ui", "mixed-sub");
        {
            let pool = state.lane_pool.read().await;
            let info = pool.get(&mixed_addr).expect("mixed-sub adopted");
            assert_eq!(info.state, LaneState::Running);
            assert!(info.pid.is_some(), "#1 (Tui shell) の PtySlot が立つ");
            assert_eq!(pool.slot_sessions(&mixed_addr), vec![1]);
        }

        crate::settings_file::set_for_test(
            "engine-profiles {\n    profile engine=claude model=opus effort=high mode=plan\n}\n",
        );
        // 3. `vp lane new --model` 相当で未起動の単一 #1 (claude, Tui, conversation=None, model 設定あり) が
        //    先に書かれていた軽量 worktree で `+` Chat を押した時、model 設定を保ったまま #1 も Gui に揃い TUI PTY を起こさない。
        session_registry::set_model(
            "creo-ui",
            "model-sub",
            "claude",
            1,
            Some("claude-sonnet-4-6"),
        )
        .unwrap();
        let model_res = dispatch_repo_method(
            &state,
            "conversation_session_create",
            json!({ "lane": "creo-ui/lane/model-sub", "agent": "agy", "focus": true }),
        )
        .await
        .expect("session_create on model-prepersisted lightweight sub");
        assert_eq!(model_res["session"], 2);
        let model_addr = LaneAddress::sub("creo-ui", "model-sub");
        assert!(
            state
                .lane_pool
                .read()
                .await
                .slot_sessions(&model_addr)
                .is_empty(),
            "未起動だった #1 の TUI PTY を裏で起こさない"
        );
        let model_reg = session_registry::load("creo-ui", "model-sub", "agy");
        assert!(
            model_reg
                .sessions
                .iter()
                .all(|s| s.mode == SessionMode::Gui)
        );
        assert_eq!(
            model_reg.sessions[0]
                .settings
                .as_ref()
                .and_then(|s| s.claude())
                .and_then(|c| c.model.as_deref()),
            Some("claude-sonnet-4-6"),
            "`vp lane new --model` の設定値が保持される"
        );
        assert_eq!(
            model_reg.sessions[0].permission_mode.as_deref(),
            Some("plan"),
            "名指しされていない軸は既定プロファイルで補う"
        );

        // 4. 不正な agent・不正な session・自動 wire 配送（DeliveryActor 専用 nudge）は軽量 worktree を採用しない。
        assert!(
            dispatch_repo_method(
                &state,
                "conversation_session_create",
                json!({ "lane": "creo-ui/lane/invalid-sub", "agent": "bogus-engine" }),
            )
            .await
            .is_err()
        );
        assert!(
            dispatch_repo_method(
                &state,
                "session_set_mode",
                json!({ "lane": "creo-ui/lane/invalid-sub", "session": 99, "mode": "gui" }),
            )
            .await
            .is_err()
        );
        assert!(
            dispatch_repo_method(
                &state,
                "terminal_write",
                json!({ "lane": "creo-ui/lane/invalid-sub", "session": 0, "data": "eA==" }),
            )
            .await
            .is_err()
        );
        assert!(
            dispatch_repo_method(
                &state,
                "conversation_nudge",
                json!({ "lane": "creo-ui/lane/invalid-sub", "text": "auto wire" }),
            )
            .await
            .is_err()
        );
        assert!(
            dispatch_repo_method(
                &state,
                "lane_nudge",
                json!({
                    "lane": "creo-ui/lane/invalid-sub",
                    "text": "auto wire",
                    "require_tui_agent": true,
                }),
            )
            .await
            .is_err()
        );
        assert!(
            !state
                .lane_pool
                .read()
                .await
                .contains(&LaneAddress::sub("creo-ui", "invalid-sub"))
        );
        assert_eq!(
            crate::lane::agent_store::last("creo-ui", "invalid-sub"),
            None
        );

        // 5. 採用直後に reconcile_lane が走るため、後続処理がエラー（root #1 の remove 拒否）で返っても
        //    TUI root が Dead / PtySlot 不在のまま放置されない。
        std::fs::create_dir_all(lanes_dir.join("err-after-adopt")).unwrap();
        session_registry::create(
            "creo-ui",
            "err-after-adopt",
            "shell",
            "vpcode",
            SessionMode::Gui,
            true,
        )
        .unwrap();
        assert!(
            dispatch_repo_method(
                &state,
                "conversation_session_remove",
                json!({ "lane": "creo-ui/lane/err-after-adopt", "session": 1 }),
            )
            .await
            .is_err()
        );
        let err_addr = LaneAddress::sub("creo-ui", "err-after-adopt");
        {
            let pool = state.lane_pool.read().await;
            let info = pool.get(&err_addr).expect("adopted");
            assert_eq!(info.state, LaneState::Running);
            assert!(info.pid.is_some());
            assert_eq!(pool.slot_sessions(&err_addr), vec![1]);
        }

        let mut pool = state.lane_pool.write().await;
        pool.remove(&mixed_addr);
        pool.remove(&model_addr);
        pool.remove(&err_addr);
    }

    #[test]
    fn bokka_explicit_model_resync_only_restores_drifted_available_model() {
        use super::bokka_explicit_model_resync;

        let opts: Vec<crate::conversation::acp_config::AcpConfigOption> =
            agent_chat_acp::config::parse_config_options(&serde_json::json!([
                {"id": "model", "type": "select", "currentValue": "qwen3-8b",
                 "options": [{"value": "plamo-3-chat"}, {"value": "qwen3-8b"}]},
                {"id": "profile", "type": "select", "currentValue": "coder",
                 "options": [{"value": "default"}, {"value": "coder"}]}
            ]))
            .unwrap()
            .into_iter()
            .map(Into::into)
            .collect();

        // 明示 model が候補に残り、engine の currentValue が別モデルへ流れた場合のみ再同期する
        assert_eq!(
            bokka_explicit_model_resync(Some("plamo-3-chat"), &opts).as_deref(),
            Some("plamo-3-chat")
        );
        // 既に一致していれば再同期しない
        assert_eq!(bokka_explicit_model_resync(Some("qwen3-8b"), &opts), None);
        // 候補から消えていれば再同期しない
        assert_eq!(
            bokka_explicit_model_resync(Some("removed-model"), &opts),
            None
        );
        // 明示 model が無ければ再同期しない
        assert_eq!(bokka_explicit_model_resync(None, &opts), None);
    }
}
