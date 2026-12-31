//! 不変条件: `SessionInit` は `ReplayStart` の直後 / transcript 読みは commit 世代 `seq` を前後で検算する /
//! flight 中に来た demand は自分では配送せず rerun を予約する。

use super::state::RepoState;
use crate::conversation::transcript::ReplayEvent;

/// claude は message を完了時にしか transcript へ flush しないので、生成中の分は host の in-flight tail を後ろに継ぐ。
pub(crate) async fn handle_conversation_demand_start(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let lane = payload
        .get("lane")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if lane.is_empty() {
        return Err("conversation_demand_start: lane 未指定".to_string());
    }
    let session = super::unison_server::payload_session_key("conversation_demand_start", &payload)?;
    let Some(addr) = crate::repo::lane::parse_address(&lane) else {
        return Err(format!(
            "conversation_demand_start: lane パース失敗: {lane}"
        ));
    };

    // gate は lane 単位でなくその session の mode（root=tui のまま非 root だけ chat の構成がある）。
    // 軽量 worktree（`agent_store` 未記録）でも、disk 上の sessions.json で既に対象 session が Gui なら on-demand 採用して replay を許す。
    // `agent_store` 記録済みの通常 sub は起動時に `LaneSpawnActor` が順次起こすため、受動 `demand_start` で先回り採用して
    // 同居 TUI slot の spawn をスキップさせない。未初期化や Tui のままの軽量 worktree も従来通り "not_chat" で返す。
    if !state.lane_pool.read().await.contains(&addr)
        && super::lane::lifecycle::find_adoptable_lightweight_sub(state, &addr).is_some()
        && crate::lane::agent_store::last(&addr.repo, &addr.name).is_none()
    {
        let lane_label = crate::repo::agent_spawner::lane_label(&addr);
        if crate::lane::session_registry::exists(&addr.repo, lane_label) {
            let fallback_agent = crate::settings_file::default_lane_agent();
            let reg = crate::lane::session_registry::load(&addr.repo, lane_label, &fallback_agent);
            let target_key = session.unwrap_or(reg.focused);
            if let Some(entry) = reg.sessions.iter().find(|s| s.key == target_key)
                && entry.mode == crate::lane::session_registry::SessionMode::Gui
            {
                super::lane::lifecycle::ensure_lightweight_sub_adopted(
                    state,
                    &addr,
                    Some(&entry.agent),
                    Some(crate::lane::session_registry::SessionMode::Gui),
                )
                .await?;
            }
        }
    }

    let resolved = {
        let pool = state.lane_pool.read().await;
        if !pool.contains(&addr) {
            return Ok(serde_json::json!({"status": "not_chat", "lane": lane}));
        }
        let resolved = pool
            .resolve_chat_session(&addr, session)
            .map_err(|e| format!("conversation_demand_start: {e}"))?;
        if resolved.mode != crate::lane::session_registry::SessionMode::Gui {
            return Ok(serde_json::json!({
                "status": "not_chat", "lane": lane, "session": resolved.key
            }));
        }
        resolved
    };

    // 失敗理由は replay まで持ち回る — 無いと Codex の起動失敗が「engine 未起動」に化けて本当の原因が届かない。
    let mut spawn_error = None;
    if crate::conversation::EngineKind::from_agent(&resolved.agent)
        .is_some_and(crate::conversation::EngineKind::chat_capable)
        && let Err(e) =
            state
                .lane_pool
                .write()
                .await
                .ensure_chat_engine(&addr, session, &state.topic_router)
    {
        tracing::warn!(
            "conversation_demand_start: eager engine spawn 失敗（submit で再試行）: {e}"
        );
        spawn_error = Some(e.to_string());
    }

    // 起動時に重なる demand が並行に replay を route すると event が混線するので、進行中なら合流して rerun を予約する。
    if !state.replay_flights.begin(&lane, resolved.key) {
        tracing::info!(
            "conversation replay coalesced: 進行中 replay に合流 (lane={lane}, session={})",
            resolved.key
        );
        return Ok(serde_json::json!({
            "status": "coalesced", "lane": lane, "session": resolved.key
        }));
    }
    run_replay_flight(state, &addr, &lane, &resolved, spawn_error).await
}

async fn run_replay_flight(
    state: &RepoState,
    addr: &crate::repo::lane::LaneAddress,
    lane: &str,
    resolved: &crate::repo::lane::ResolvedSession,
    mut spawn_error: Option<String>,
) -> Result<serde_json::Value, String> {
    loop {
        let result = replay_once(state, addr, lane, resolved, spawn_error.as_deref()).await;
        if result.is_err() {
            state.replay_flights.abort(lane, resolved.key);
            return result;
        }
        if !state.replay_flights.finish(lane, resolved.key) {
            return result;
        }
        // rerun の ReplayStart はエラーカードも消すので、各 replay の末尾に理由を付け直す。
        // ACP は起動失敗時に ReplayStart を送らないので、初回のカードを残して重複配送しない。
        if !matches!(
            crate::conversation::EngineKind::from_agent(&resolved.agent),
            Some(crate::conversation::EngineKind::Claude | crate::conversation::EngineKind::Vpcode)
        ) {
            spawn_error = None;
        }
        tracing::info!(
            "conversation replay rerun: 合流した demand を直列に消化 (lane={lane}, session={})",
            resolved.key
        );
    }
}

async fn replay_once(
    state: &RepoState,
    addr: &crate::repo::lane::LaneAddress,
    lane: &str,
    resolved: &crate::repo::lane::ResolvedSession,
    spawn_error: Option<&str>,
) -> Result<serde_json::Value, String> {
    if crate::conversation::EngineKind::from_agent(&resolved.agent)
        == Some(crate::conversation::EngineKind::Codex)
    {
        let result = state
            .lane_pool
            .read()
            .await
            .request_codex_history(addr, resolved.key);
        if let Err(error) = result {
            tracing::warn!(lane, session = resolved.key, thread_id = ?resolved.conversation,
                spawn_failed = spawn_error.is_some(), "Codex history replay unavailable");
            let message = match spawn_error {
                Some(spawn_error) => format!("Codex を起動できません: {spawn_error}"),
                None => format!("Codex の履歴を復元できません: {error}"),
            };
            route_conversation(
                state,
                lane,
                resolved.key,
                vec![crate::conversation::ConversationEvent::Error {
                    message: message.clone(),
                }],
            )
            .await;
            return Err(message);
        }
        return Ok(serde_json::json!({"status":"ok", "lane":lane, "session":resolved.key}));
    }
    if matches!(
        crate::conversation::EngineKind::from_agent(&resolved.agent),
        Some(
            crate::conversation::EngineKind::Grok
                | crate::conversation::EngineKind::OpenCode
                | crate::conversation::EngineKind::Agy
                | crate::conversation::EngineKind::Muse
                | crate::conversation::EngineKind::Bokka
        )
    ) {
        let requested = state
            .lane_pool
            .read()
            .await
            .request_acp_replay(addr, resolved.key);
        if requested.is_ok() {
            return Ok(serde_json::json!({
                "status": "requested", "lane": lane, "session": resolved.key
            }));
        }
        // 理由だけを見せる。`ReplayStart` を送ると GUI が出ている会話まで消す。
        if let Some(spawn_error) = spawn_error {
            route_conversation(
                state,
                lane,
                resolved.key,
                vec![crate::conversation::ConversationEvent::Error {
                    message: spawn_error.to_string(),
                }],
            )
            .await;
        }
        return Ok(serde_json::json!({
            "status": "no_engine", "lane": lane, "session": resolved.key
        }));
    }
    let lane_label = crate::repo::agent_spawner::lane_label(addr).to_string();
    let label = crate::lane::session_registry::session_label(&lane_label, resolved.key);
    let session_id = match crate::conversation::EngineKind::from_agent(&resolved.agent) {
        Some(crate::conversation::EngineKind::Claude) => resolved.conversation.clone(),
        _ => None,
    };
    let Some(session_id) = session_id else {
        let buffered: Vec<_> = if crate::conversation::EngineKind::from_agent(&resolved.agent)
            == Some(crate::conversation::EngineKind::Vpcode)
        {
            crate::conversation::replay_log::load(&addr.repo, &label)
                .into_iter()
                .filter_map(super::conversation_pump::sanitize_conversation_event)
                .collect()
        } else {
            Vec::new()
        };
        let count = buffered.len();
        let mut events = Vec::with_capacity(count + 2);
        events.push(crate::conversation::ConversationEvent::ReplayStart.into());
        events.extend(buffered.into_iter().map(ReplayEvent::from));
        events.push(crate::conversation::ConversationEvent::ReplayEnd { in_flight: false }.into());
        if let Some(message) = spawn_error {
            events.push(
                crate::conversation::ConversationEvent::Error {
                    message: message.to_string(),
                }
                .into(),
            );
        }
        splice_session_init(
            &mut events,
            state
                .lane_pool
                .read()
                .await
                .chat_session_init(addr, Some(resolved.key)),
        );
        route_conversation(state, lane, resolved.key, events).await;
        route_pending_interactions(state, addr, lane, resolved.key).await;
        route_running_shells(state, addr, lane, resolved.key).await;
        route_send_queue(state, addr, lane, resolved.key).await;
        // transcript に無い Context の値は host に取り直させる。`ReplayStart` が内訳を消すので、列を流し終えてから頼む。
        state
            .lane_pool
            .read()
            .await
            .refresh_claude_context(addr, resolved.key);
        tracing::info!(
            "conversation replay-log: {count} events を配送 (lane={lane}, session={})",
            resolved.key
        );
        return Ok(serde_json::json!({
            "status": "no_session", "lane": lane, "session": resolved.key, "events": count
        }));
    };

    let (mut events, tail_len) =
        replay_with_in_flight(state, addr, resolved.key, &session_id).await?;
    // 発話の id を渡していない CLI は戻せない（別の版の CLI が残した控えが transcript にあっても）。
    if !can_rewind(state, addr, resolved.key).await {
        events.iter_mut().for_each(|e| e.checkpoint = None);
    }
    // replay 列は TurnCompleted を運ばないので、生成中でなければここで streaming を下ろす。
    // 下ろさないと「応答中」が残り、turn 完了契機の処理が二度と発火しない。
    events.push(
        crate::conversation::ConversationEvent::ReplayEnd {
            in_flight: tail_len > 0,
        }
        .into(),
    );
    if let Some(message) = spawn_error {
        events.push(
            crate::conversation::ConversationEvent::Error {
                message: message.to_string(),
            }
            .into(),
        );
    }
    splice_session_init(
        &mut events,
        state
            .lane_pool
            .read()
            .await
            .chat_session_init(addr, Some(resolved.key)),
    );

    let count = events.len();
    route_conversation(state, lane, resolved.key, events).await;
    route_pending_interactions(state, addr, lane, resolved.key).await;
    route_running_shells(state, addr, lane, resolved.key).await;
    route_send_queue(state, addr, lane, resolved.key).await;
    // transcript に無い Context の値は host に取り直させる。`ReplayStart` が内訳を消すので、列を流し終えてから頼む。
    state
        .lane_pool
        .read()
        .await
        .refresh_claude_context(addr, resolved.key);
    tracing::info!(
        "conversation transcript replay: {count} events を配送 (lane={lane}, session={}, in-flight tail={tail_len})",
        resolved.key
    );
    Ok(serde_json::json!({
        "status": "replayed", "lane": lane, "session": resolved.key,
        "events": count, "in_flight": tail_len
    }))
}

/// `SessionInit` は起動 / resume で一度きり流れ transcript にも載らないので、配り直さないと
/// GUI を開き直した時に model / permission mode / slash_commands が復元されない。
fn splice_session_init(
    events: &mut Vec<ReplayEvent>,
    init: Option<crate::conversation::ConversationEvent>,
) {
    let Some(init) = init else { return };
    let at = usize::from(matches!(
        events.first().map(|e| &e.event),
        Some(crate::conversation::ConversationEvent::ReplayStart)
    ));
    events.insert(at, init.into());
}

/// 稼働中の CLI が `rewind_files` で発話を指せるか。
async fn can_rewind(
    state: &RepoState,
    addr: &crate::repo::lane::LaneAddress,
    session: crate::lane::session_registry::SessionKey,
) -> bool {
    let queues = state.lane_pool.read().await.lane_send_queues(addr);
    queues.iter().any(|(key, _)| *key == session)
}

async fn replay_with_in_flight(
    state: &RepoState,
    addr: &crate::repo::lane::LaneAddress,
    session: crate::lane::session_registry::SessionKey,
    session_id: &str,
) -> Result<(Vec<ReplayEvent>, usize), String> {
    const MAX_ATTEMPTS: usize = 3;

    for _ in 0..MAX_ATTEMPTS {
        // 先に tail を取る。 「tail → transcript」の順なら、 間に commit が挟まっても
        // transcript 側が新しい = 情報の欠落は起きない（二重化は seq 検算で弾く）。
        let before = state
            .lane_pool
            .read()
            .await
            .chat_in_flight(addr, Some(session));

        // disk read + 翻訳は同期 I/O（数 MB / 数千行）。 tokio worker を塞がないよう隔離する。
        let sid = session_id.to_string();
        let mut events = tokio::task::spawn_blocking(move || {
            crate::conversation::transcript::replay_events(&sid)
        })
        .await
        .map_err(|e| format!("conversation_demand_start: transcript 変換 join 失敗: {e}"))?;

        let after_seq = state
            .lane_pool
            .read()
            .await
            .chat_commit_seq(addr, Some(session));
        let Some(in_flight) = before else {
            return Ok((events, 0));
        };
        if after_seq != Some(in_flight.seq) {
            continue;
        }
        let tail_len = in_flight.tail.len();
        events.extend(in_flight.tail.into_iter().map(ReplayEvent::from));
        return Ok((events, tail_len));
    }

    tracing::warn!(
        "conversation replay: commit 世代が {MAX_ATTEMPTS} 回連続で動いたため in-flight tail を破棄 (lane={addr})"
    );
    let sid = session_id.to_string();
    let events =
        tokio::task::spawn_blocking(move || crate::conversation::transcript::replay_events(&sid))
            .await
            .map_err(|e| format!("conversation_demand_start: transcript 変換 join 失敗: {e}"))?;
    Ok((events, 0))
}

pub(crate) async fn handle_conversation_demand_stop(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let lane = payload
        .get("lane")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let Some(addr) = crate::repo::lane::parse_address(&lane) else {
        return Ok(serde_json::json!({"status": "noop", "lane": lane}));
    };
    let dropped = sleep_idle_engines(state, &addr, crate::conversation::engine::now_ms()).await;
    if dropped.is_empty() {
        return Ok(serde_json::json!({"status": "kept", "lane": lane}));
    }
    Ok(serde_json::json!({"status": "slept", "lane": lane, "sessions": dropped}))
}

/// 見られていない lane の、暇な engine を寝かせる。
///
/// 表示中かどうかは pool の write lock の中で読む。start / stop は別々の task で届くので、遅れた stop や
/// sweep の候補選びの後に lane が開かれることがある。表示の購読は engine の確保（同じ lock を取る）より先に
/// 数えられるので、ここで「見られていない」なら、後から開いた側が必ず起こし直す。
pub(crate) async fn sleep_idle_engines(
    state: &RepoState,
    addr: &crate::repo::lane::LaneAddress,
    now_ms: u64,
) -> Vec<crate::lane::session_registry::SessionKey> {
    let topic = crate::repo::topic_router::TopicRouter::conversation_view_topic(&addr.to_string());
    let dropped = {
        let mut pool = state.lane_pool.write().await;
        if state.topic_router.demand_active(&topic) {
            return Vec::new();
        }
        pool.drop_idle_chat_engines(addr, now_ms)
    };
    if !dropped.is_empty() {
        tracing::info!(
            "idle chat engine を寝かせた（表示なし・turn なし・{}分無活動）: lane={addr} sessions={dropped:?}",
            crate::repo::lane::idle_teardown_after_minutes(),
        );
        crate::repo::lane::lifecycle::emit_lane_update(state, addr).await;
    }
    dropped
}

/// 未回答の要求は transcript に載らないので、`ReplayStart` でカードを消した client に配り直す。
///
/// live の event は pump が並行に流す。一覧は replay を流し終えてから取る（先に取ると、その間に来て
/// `ReplayStart` に消された要求を落とす）。流している間に閉じた要求は、pump の `PermissionCancelled` が
/// 先に届いていることがあるので、流し終えてから閉じ直す。
/// replay の途中に来た要求は live と合わせて 2 度届き得る（同じ `request_id` なので一緒に閉じる）。
async fn route_pending_interactions(
    state: &RepoState,
    addr: &crate::repo::lane::LaneAddress,
    lane: &str,
    session: crate::lane::session_registry::SessionKey,
) {
    let pending = || async {
        state
            .lane_pool
            .read()
            .await
            .chat_pending_interactions(addr, session)
    };
    let sent = pending().await;
    if sent.is_empty() {
        return;
    }
    route_conversation(state, lane, session, sent.clone()).await;
    let closed = closed_since(&sent, &pending().await);
    route_conversation(state, lane, session, closed).await;
}

/// 走っている shell は transcript に載らないので、`ReplayStart` で一覧を消した client に配り直す。
///
/// 配る間に終わった shell は、終わりの event が先に届き得る。順序は client が見分ける
/// （終わった task を `running` に戻さない）。
async fn route_running_shells(
    state: &RepoState,
    addr: &crate::repo::lane::LaneAddress,
    lane: &str,
    session: crate::lane::session_registry::SessionKey,
) {
    let shells = state
        .lane_pool
        .read()
        .await
        .chat_running_shells(addr, session);
    route_conversation(state, lane, session, shells).await;
}

/// Claude の中で待っている発話は transcript に載らないので、`ReplayStart` で一覧を消した client に配り直す。
async fn route_send_queue(
    state: &RepoState,
    addr: &crate::repo::lane::LaneAddress,
    lane: &str,
    session: crate::lane::session_registry::SessionKey,
) {
    let queues = state.lane_pool.read().await.lane_send_queues(addr);
    for (_, queue) in queues.iter().filter(|(key, _)| *key == session) {
        super::conversation_pump::deliver_send_queue(&state.topic_router, lane, session, queue)
            .await;
    }
}

/// `sent` のうち、もう待っていない要求を閉じる event。
fn closed_since(
    sent: &[crate::conversation::ConversationEvent],
    still: &[crate::conversation::ConversationEvent],
) -> Vec<crate::conversation::ConversationEvent> {
    use crate::conversation::ConversationEvent;
    sent.iter()
        .filter(|event| !still.contains(event))
        .filter_map(|event| match event {
            ConversationEvent::Question { request_id, .. }
            | ConversationEvent::PermissionRequest { request_id, .. } => {
                Some(ConversationEvent::PermissionCancelled {
                    request_id: request_id.clone(),
                })
            }
            _ => None,
        })
        .collect()
}

async fn route_conversation(
    state: &RepoState,
    lane: &str,
    session: crate::lane::session_registry::SessionKey,
    events: Vec<impl Into<ReplayEvent>>,
) {
    for ReplayEvent { event, checkpoint } in events.into_iter().map(Into::into) {
        let Some(event) = super::conversation_pump::sanitize_conversation_event(event) else {
            continue;
        };
        state
            .topic_router
            .route(crate::protocol::RepoMessage::ConversationEvent {
                lane: lane.to_string(),
                session,
                event,
                context_breakdown: Vec::new(),
                checkpoint,
            })
            .await;
    }
}

#[cfg(test)]
mod tests {
    use crate::conversation::ConversationEvent;
    use crate::repo::state::insert_test_lane;

    async fn prevent_engine_spawn(
        state: &super::RepoState,
        addr: &crate::repo::lane::LaneAddress,
        root: &std::path::Path,
    ) {
        let mut pool = state.lane_pool.write().await;
        let mut lane = pool.get(addr).unwrap().clone();
        lane.cwd = root
            .join("absent-engine-cwd")
            .to_string_lossy()
            .into_owned();
        pool.insert(lane);
    }

    #[tokio::test]
    async fn a_replayed_message_keeps_its_checkpoint_outside_the_event() {
        use super::ReplayEvent;
        let _isolated = crate::test_env::state_dir_async().await;
        let state = crate::repo::state::build_test_app_state().await;
        let (_, mut rx) = state
            .topic_router
            .subscribe("repo/conversation/data/r~lane~lead/event")
            .await;
        let message = |text: &str, checkpoint: Option<&str>| ReplayEvent {
            event: ConversationEvent::UserMessage { text: text.into() },
            checkpoint: checkpoint.map(str::to_string),
        };
        let events = vec![message("a", Some("u1")), message("b", None)];
        super::route_conversation(&state, "r/lane/lead", 1, events).await;
        let mut next = || serde_json::to_value(rx.try_recv().unwrap().1).unwrap();
        let (first, second) = (next(), next());
        assert_eq!(first["checkpoint"], "u1");
        assert!(first["event"].get("checkpoint").is_none());
        assert!(second.get("checkpoint").is_none());
    }

    #[tokio::test]
    async fn spawn_failure_follows_replay_end_for_claude_and_vpcode() {
        use crate::lane::session_registry::{self, SessionMode};
        use crate::protocol::RepoMessage;
        use crate::repo::unison_server::dispatch_repo_method;

        let isolated = crate::test_env::state_dir_async().await;
        let state = crate::repo::state::build_test_app_state().await;
        let addr = insert_test_lane(&state, "spawn-replay", SessionMode::Tui).await;
        prevent_engine_spawn(&state, &addr, isolated.path()).await;
        for (agent, conversation) in [
            ("claude", None),
            ("claude", Some("missing-spawn-error-transcript")),
            ("vpcode", None),
        ] {
            let key = session_registry::create(
                &addr.repo,
                "lead",
                "claude",
                agent,
                SessionMode::Gui,
                false,
            )
            .unwrap();
            session_registry::set_conversation(&addr.repo, "lead", "claude", key, conversation)
                .unwrap();
            if agent == "vpcode" {
                crate::conversation::replay_log::append(
                    &addr.repo,
                    &format!("lead#{key}"),
                    &ConversationEvent::MessageChunk {
                        text: "saved history".into(),
                    },
                )
                .unwrap();
            }
            let (_, mut rx) = state
                .topic_router
                .subscribe("repo/conversation/data/spawn-replay~lane~lead/event")
                .await;
            dispatch_repo_method(
                &state,
                "conversation_demand_start",
                serde_json::json!({"lane": addr.canonical(), "session": key}),
            )
            .await
            .unwrap();

            let mut events = Vec::new();
            while let Ok((
                _,
                RepoMessage::ConversationEvent {
                    lane,
                    session,
                    event,
                    ..
                },
            )) = rx.try_recv()
            {
                assert_eq!(lane, addr.canonical());
                assert_eq!(session, key);
                events.push(event);
            }
            assert_eq!(events.first(), Some(&ConversationEvent::ReplayStart));
            assert!(
                matches!(events.last(), Some(ConversationEvent::Error { message }) if !message.is_empty()),
                "{agent} must deliver the spawn failure after replay: {events:?}"
            );
            assert!(matches!(
                events.get(events.len() - 2),
                Some(ConversationEvent::ReplayEnd { in_flight: false })
            ));
            assert_eq!(
                events
                    .iter()
                    .filter(|e| matches!(e, ConversationEvent::Error { .. }))
                    .count(),
                1
            );
            if agent == "vpcode" {
                assert!(events.contains(&ConversationEvent::MessageChunk {
                    text: "saved history".into()
                }));
            }
        }
    }

    #[tokio::test]
    async fn spawn_failure_survives_local_history_coalesced_rerun() {
        use crate::lane::session_registry::{self, SessionMode};
        use crate::protocol::RepoMessage;

        let _isolated = crate::test_env::state_dir_async().await;
        let state = crate::repo::state::build_test_app_state().await;
        let addr = insert_test_lane(&state, "spawn-rerun", SessionMode::Tui).await;
        for agent in ["claude", "vpcode"] {
            let key = session_registry::create(
                &addr.repo,
                "lead",
                "claude",
                agent,
                SessionMode::Gui,
                false,
            )
            .unwrap();
            let resolved = state
                .lane_pool
                .read()
                .await
                .resolve_chat_session(&addr, Some(key))
                .unwrap();
            let lane = addr.canonical();
            let (_, mut rx) = state
                .topic_router
                .subscribe("repo/conversation/data/spawn-rerun~lane~lead/event")
                .await;
            assert!(state.replay_flights.begin(&lane, key));
            assert!(!state.replay_flights.begin(&lane, key));
            super::run_replay_flight(&state, &addr, &lane, &resolved, Some("spawn failed".into()))
                .await
                .unwrap();
            let mut last_replay = Vec::new();
            let mut starts = 0;
            while let Ok((_, RepoMessage::ConversationEvent { event, .. })) = rx.try_recv() {
                if event == ConversationEvent::ReplayStart {
                    last_replay.clear();
                    starts += 1;
                }
                last_replay.push(event);
            }
            assert_eq!(starts, 2);
            assert_eq!(
                last_replay,
                vec![
                    ConversationEvent::ReplayStart,
                    ConversationEvent::ReplayEnd { in_flight: false },
                    ConversationEvent::Error {
                        message: "spawn failed".into()
                    },
                ],
                "{agent}: final replay must retain one error card"
            );
        }
    }

    #[tokio::test]
    async fn missing_codex_host_reports_history_failure_without_clearing_display() {
        use crate::lane::session_registry::{self, SessionMode};
        use crate::protocol::RepoMessage;
        let _isolated = crate::test_env::state_dir_async().await;
        let state = crate::repo::state::build_test_app_state().await;
        let addr = insert_test_lane(&state, "history-failure", SessionMode::Tui).await;
        let key = session_registry::create(
            &addr.repo,
            "lead",
            "claude",
            "codex",
            SessionMode::Gui,
            false,
        )
        .unwrap();
        let resolved = state
            .lane_pool
            .read()
            .await
            .resolve_chat_session(&addr, Some(key))
            .unwrap();
        let (_, mut events) = state
            .topic_router
            .subscribe("repo/conversation/data/history-failure~lane~lead/event")
            .await;
        assert!(
            super::replay_once(&state, &addr, &addr.to_string(), &resolved, None)
                .await
                .is_err()
        );
        assert!(
            matches!(events.try_recv(), Ok((_, RepoMessage::ConversationEvent { session, event:ConversationEvent::Error { .. }, .. })) if session == key)
        );
        assert!(
            events.try_recv().is_err(),
            "失敗で ReplayStart を送って表示を消さない"
        );

        let error = super::replay_once(
            &state,
            &addr,
            &addr.to_string(),
            &resolved,
            Some("codex app-server の起動に失敗（codex）: program not found"),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error,
            "Codex を起動できません: codex app-server の起動に失敗（codex）: program not found"
        );
    }

    #[test]
    fn cards_closed_while_redelivering_are_closed_again() {
        let ask = |id: &str| ConversationEvent::Question {
            request_id: id.into(),
            questions: Vec::new(),
        };
        let sent = [ask("q1"), ask("q2")];
        assert_eq!(super::closed_since(&sent, &sent), []);
        assert_eq!(
            super::closed_since(&sent, &[ask("q2"), ask("q3")]),
            [ConversationEvent::PermissionCancelled {
                request_id: "q1".into()
            }]
        );
    }

    fn init_ev() -> ConversationEvent {
        ConversationEvent::SessionInit {
            session_id: "sid".into(),
            model: None,
            permission_mode: None,
            cwd: None,
            tools: vec![],
            mcp_servers: vec![],
            slash_commands: vec!["compact".into()],
            command_docs: Default::default(),
        }
    }

    #[test]
    fn session_init_goes_after_replay_start() {
        let mut ev = vec![
            ConversationEvent::ReplayStart.into(),
            ConversationEvent::ReplayEnd { in_flight: false }.into(),
        ];
        super::splice_session_init(&mut ev, Some(init_ev()));
        assert!(matches!(ev[0].event, ConversationEvent::ReplayStart));
        assert!(matches!(ev[1].event, ConversationEvent::SessionInit { .. }));
    }

    #[test]
    fn no_retained_init_leaves_events_untouched() {
        let mut ev = vec![ConversationEvent::ReplayStart.into()];
        super::splice_session_init(&mut ev, None);
        assert_eq!(ev.len(), 1);
    }

    #[test]
    fn without_replay_start_it_goes_first() {
        let mut ev = vec![ConversationEvent::ReplayEnd { in_flight: false }.into()];
        super::splice_session_init(&mut ev, Some(init_ev()));
        assert!(matches!(ev[0].event, ConversationEvent::SessionInit { .. }));
    }

    #[tokio::test]
    async fn conversation_demand_start_replays_buffered_log_for_vpcode_session() {
        use crate::conversation::ConversationEvent;
        use crate::lane::session_registry::SessionMode;
        use crate::protocol::RepoMessage;
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;
        use std::time::Duration;

        let _state_guard = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let addr = insert_test_lane(&state, "vptest-replaylog", SessionMode::Gui).await;
        prevent_engine_spawn(&state, &addr, _state_guard.path()).await;

        let k2 = state
            .lane_pool
            .write()
            .await
            .create_chat_session(&addr, Some("vpcode"), true)
            .expect("create vpcode session");
        assert_eq!(k2, 2);

        for ev in [
            ConversationEvent::MessageChunk {
                text: "vpcode says hi".to_string(),
            },
            ConversationEvent::TurnCompleted {
                session_id: "s".to_string(),
                cost_usd: None,
                context_tokens: None,
                context_window: None,
            },
        ] {
            crate::conversation::replay_log::append("vptest-replaylog", "lead#2", &ev)
                .expect("replay log append");
        }

        let topic = "repo/conversation/data/vptest-replaylog~lead/event";
        let (_id, mut srx) = state.topic_router.subscribe(topic).await;

        let res = dispatch_repo_method(
            &state,
            "conversation_demand_start",
            serde_json::json!({ "lane": "vptest-replaylog/lead" }),
        )
        .await
        .expect("demand_start");
        assert_eq!(res["status"], "no_session");
        assert_eq!(res["events"], 2, "仕込んだ 2 event が replay される");

        let mut got = Vec::new();
        for _ in 0..4 {
            let (_t, msg) = tokio::time::timeout(Duration::from_secs(2), srx.recv())
                .await
                .expect("replay event timeout")
                .expect("topic closed");
            match msg {
                RepoMessage::ConversationEvent { session, event, .. } => {
                    assert_eq!(session, 2, "session field で #2 を運ぶ");
                    got.push(event);
                }
                other => panic!("想定外の message: {other:?}"),
            }
        }
        assert_eq!(got[0], ConversationEvent::ReplayStart);
        assert_eq!(
            got[1],
            ConversationEvent::MessageChunk {
                text: "vpcode says hi".to_string()
            }
        );
        assert!(matches!(got[2], ConversationEvent::TurnCompleted { .. }));
        assert_eq!(got[3], ConversationEvent::ReplayEnd { in_flight: false });
    }

    #[tokio::test]
    async fn conversation_demand_start_coalesces_while_replay_in_flight() {
        use crate::lane::session_registry::SessionMode;
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;
        use std::time::Duration;

        let _state_guard = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let addr = insert_test_lane(&state, "vptest-coalesce", SessionMode::Gui).await;
        prevent_engine_spawn(&state, &addr, _state_guard.path()).await;

        let k2 = state
            .lane_pool
            .write()
            .await
            .create_chat_session(&addr, Some("vpcode"), true)
            .expect("create vpcode session");
        assert_eq!(k2, 2);

        assert!(state.replay_flights.begin("vptest-coalesce/lead", 2));

        let topic = "repo/conversation/data/vptest-coalesce~lead/event";
        let (_id, mut srx) = state.topic_router.subscribe(topic).await;

        let res = dispatch_repo_method(
            &state,
            "conversation_demand_start",
            serde_json::json!({ "lane": "vptest-coalesce/lead" }),
        )
        .await
        .expect("demand_start");
        assert_eq!(res["status"], "coalesced", "進行中は合流して配送しない");
        assert!(
            tokio::time::timeout(Duration::from_millis(200), srx.recv())
                .await
                .is_err(),
            "coalesced の demand は event を 1 つも route しない"
        );
        assert!(
            state.replay_flights.finish("vptest-coalesce/lead", 2),
            "合流は rerun 予約として残る（flight 完了側が直列に消化する契約）"
        );
        assert!(!state.replay_flights.finish("vptest-coalesce/lead", 2));

        let res = dispatch_repo_method(
            &state,
            "conversation_demand_start",
            serde_json::json!({ "lane": "vptest-coalesce/lead" }),
        )
        .await
        .expect("demand_start after flight");
        assert_eq!(res["status"], "no_session", "vpcode は replay_log path");
        let res = dispatch_repo_method(
            &state,
            "conversation_demand_start",
            serde_json::json!({ "lane": "vptest-coalesce/lead" }),
        )
        .await
        .expect("demand_start twice");
        assert_eq!(
            res["status"], "no_session",
            "連続 demand も通る = flight entry が leak していない"
        );
    }

    #[tokio::test]
    async fn conversation_demand_start_replays_non_root_chat_while_root_is_tui() {
        use crate::conversation::ConversationEvent;
        use crate::lane::session_registry::SessionMode;
        use crate::protocol::RepoMessage;
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;
        use std::time::Duration;

        let _state_guard = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let addr = insert_test_lane(&state, "vptest-nonroot-chat", SessionMode::Tui).await;
        prevent_engine_spawn(&state, &addr, _state_guard.path()).await;

        let k2 = state
            .lane_pool
            .write()
            .await
            .create_chat_session(&addr, Some("vpcode"), true)
            .expect("create chat session");

        for ev in [
            ConversationEvent::MessageChunk {
                text: "non-root chat lives".to_string(),
            },
            ConversationEvent::TurnCompleted {
                session_id: "s".to_string(),
                cost_usd: None,
                context_tokens: None,
                context_window: None,
            },
        ] {
            crate::conversation::replay_log::append(
                "vptest-nonroot-chat",
                &format!("lead#{k2}"),
                &ev,
            )
            .expect("replay log append");
        }

        let topic = "repo/conversation/data/vptest-nonroot-chat~lead/event";
        let (_id, mut srx) = state.topic_router.subscribe(topic).await;

        let res = dispatch_repo_method(
            &state,
            "conversation_demand_start",
            serde_json::json!({ "lane": "vptest-nonroot-chat/lead", "session": k2 }),
        )
        .await
        .expect("demand_start");
        assert_ne!(
            res["status"], "not_chat",
            "root が tui でも非 root の chat には replay が届く（旧 gate はここで落ちていた）"
        );
        assert_eq!(res["events"], 2, "仕込んだ 2 event が replay される");

        let (_t, msg) = tokio::time::timeout(Duration::from_secs(2), srx.recv())
            .await
            .expect("replay event timeout")
            .expect("topic closed");
        match msg {
            RepoMessage::ConversationEvent { session, event, .. } => {
                assert_eq!(session, k2, "session field で非 root を運ぶ");
                assert_eq!(event, ConversationEvent::ReplayStart);
            }
            other => panic!("想定外の message: {other:?}"),
        }
    }

    #[tokio::test]
    async fn conversation_demand_start_for_acp_session_ignores_the_replay_log() {
        use crate::conversation::ConversationEvent;
        use crate::lane::session_registry::SessionMode;
        use crate::protocol::RepoMessage;
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;
        use std::time::Duration;

        let _state_guard = crate::test_env::state_dir_async().await;
        for agent in ["grok", "muse"] {
            let state = build_test_app_state().await;
            let addr = insert_test_lane(&state, "vptest-acp-replay", SessionMode::Gui).await;
            prevent_engine_spawn(&state, &addr, _state_guard.path()).await;
            let k2 = state
                .lane_pool
                .write()
                .await
                .create_chat_session(&addr, Some(agent), true)
                .expect("create ACP session");
            crate::conversation::replay_log::append(
                "vptest-acp-replay",
                &format!("lead#{k2}"),
                &ConversationEvent::MessageChunk {
                    text: "切り替えの前に記録した本文".to_string(),
                },
            )
            .expect("replay log append");

            let topic = "repo/conversation/data/vptest-acp-replay~lead/event";
            let (_id, mut srx) = state.topic_router.subscribe(topic).await;
            let res = dispatch_repo_method(
                &state,
                "conversation_demand_start",
                serde_json::json!({ "lane": "vptest-acp-replay/lead" }),
            )
            .await
            .expect("demand_start");
            assert_eq!(res["status"], "no_engine");

            let (_t, msg) = tokio::time::timeout(Duration::from_secs(2), srx.recv())
                .await
                .expect("event timeout")
                .expect("topic closed");
            match msg {
                RepoMessage::ConversationEvent { session, event, .. } => {
                    assert_eq!(session, k2);
                    assert!(
                        matches!(&event, ConversationEvent::Error { message } if message.starts_with(&format!("{agent} を起動できません"))),
                        "{event:?}"
                    );
                }
                other => panic!("想定外の message: {other:?}"),
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(200), srx.recv())
                    .await
                    .is_err(),
                "ReplayStart も、replay_log の中身も配らない"
            );
        }
    }

    #[tokio::test]
    async fn reopening_chat_replaces_an_exited_acp_host() {
        use crate::conversation::acp_host::testing::{FakeAgent, Script};
        use crate::conversation::acp_host::{AcpAgentHost, AcpEngine, AcpHostConfig};
        use crate::conversation::{ChatEngineSlot, ChatHost, ConversationEvent};
        use crate::lane::session_registry::SessionMode;
        use crate::protocol::RepoMessage;
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;
        use std::time::Duration;

        let _state_guard = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let addr = insert_test_lane(&state, "vptest-acp-exited", SessionMode::Gui).await;
        prevent_engine_spawn(&state, &addr, _state_guard.path()).await;
        let k2 = state
            .lane_pool
            .write()
            .await
            .create_chat_session(&addr, Some("grok"), true)
            .expect("create grok session");

        let (agent, connector) = FakeAgent::new(Script::default());
        let host = AcpAgentHost::spawn_with(
            AcpHostConfig {
                engine: AcpEngine::Grok,
                cwd: "/tmp/vp-acp".into(),
                repo: "vptest-acp-exited".into(),
                lane: format!("lead#{k2}"),
                lane_label: "lead".into(),
                session_key: k2,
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
            &addr,
            k2,
            ChatEngineSlot {
                host: ChatHost::Grok(host),
                pump: tokio::spawn(async {}),
                last_event_at: Default::default(),
                turn_active: Default::default(),
            },
        );
        assert_eq!(
            state.lane_pool.read().await.chat_engine_sessions(&addr),
            [k2]
        );
        {
            let mut pool = state.lane_pool.write().await;
            let mut lane = pool.get(&addr).unwrap().clone();
            lane.pid = Some(4242);
            pool.insert(lane);
        }

        let topic = "repo/conversation/data/vptest-acp-exited~lead/event";
        let (_id, mut srx) = state.topic_router.subscribe(topic).await;
        let res = dispatch_repo_method(
            &state,
            "conversation_demand_start",
            serde_json::json!({ "lane": "vptest-acp-exited/lead" }),
        )
        .await
        .expect("demand_start");
        assert_eq!(res["status"], "no_engine", "作り直しの起動は失敗させてある");
        assert!(
            state
                .lane_pool
                .read()
                .await
                .chat_engine_sessions(&addr)
                .is_empty(),
            "終了した host は畳まれている"
        );
        assert_eq!(
            state.lane_pool.read().await.get(&addr).unwrap().pid,
            None,
            "作り直しに失敗しても、終了した process の pid は名簿に残さない"
        );
        let (_t, msg) = tokio::time::timeout(Duration::from_secs(2), srx.recv())
            .await
            .expect("event timeout")
            .expect("topic closed");
        assert!(
            matches!(
                msg,
                RepoMessage::ConversationEvent {
                    event: ConversationEvent::Error { .. },
                    ..
                }
            ),
            "起動の失敗の理由だけが出る"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(200), srx.recv())
                .await
                .is_err(),
            "ReplayStart は送らない"
        );
    }

    #[tokio::test]
    async fn spawn_failure_is_reported_once_across_a_coalesced_rerun() {
        use crate::conversation::ConversationEvent;
        use crate::lane::session_registry::SessionMode;
        use crate::protocol::RepoMessage;
        use crate::repo::state::build_test_app_state;
        use std::time::Duration;

        let _state_guard = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let addr = insert_test_lane(&state, "vptest-acp-once", SessionMode::Gui).await;
        prevent_engine_spawn(&state, &addr, _state_guard.path()).await;
        let k2 = state
            .lane_pool
            .write()
            .await
            .create_chat_session(&addr, Some("grok"), true)
            .expect("create grok session");
        let resolved = state
            .lane_pool
            .read()
            .await
            .resolve_chat_session(&addr, Some(k2))
            .unwrap();
        let lane = addr.to_string();
        let topic = "repo/conversation/data/vptest-acp-once~lane~lead/event";
        let (_id, mut srx) = state.topic_router.subscribe(topic).await;

        assert!(state.replay_flights.begin(&lane, k2));
        assert!(!state.replay_flights.begin(&lane, k2));
        super::run_replay_flight(
            &state,
            &addr,
            &lane,
            &resolved,
            Some("grok を起動できません: 見つかりません".to_string()),
        )
        .await
        .expect("flight");

        let mut errors = 0;
        while let Ok(Some((_, RepoMessage::ConversationEvent { event, .. }))) =
            tokio::time::timeout(Duration::from_millis(200), srx.recv()).await
        {
            if matches!(event, ConversationEvent::Error { .. }) {
                errors += 1;
            }
        }
        assert_eq!(errors, 1);
    }
}
