//! conversation ops — Unison method の handler で、owner は `lane/state` の facade と `conversation::engine`（doc 61）。
//!
//! submit / nudge / respond / interrupt / set_permission_mode / session_*（list / create / focus / remove /
//! new_root / switch_root）/ session_set_mode / session_now / conversation_set_settings。payload を剥がして
//! owner を呼び JSON を返すだけで、engine の起動と投入（`ensure_and_submit_chat`）と mode 切替
//! （`apply_session_mode`）はここで束ねる。書き込みは漏斗（doc 40 §4）。受付は `unison_server::dispatch_repo_method`。

use std::sync::Arc;

use super::state::RepoState;

/// Native input controls require an existing host. Unknown delivery is never retried.
///
/// 例外は入力（`add` / `steer`）で、idle sweep で寝た engine 宛なら起こして新しい turn として送る。
/// 寝た engine には native queue も実行中 turn も無い（sweep は turn なしが条件）ので、
/// 「次に実行する」も「今伝える」も今すぐ始める 1 ターンと同義になる。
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
    let action = &payload["action"];
    if matches!(action["kind"].as_str(), Some("add" | "steer"))
        && !state
            .lane_pool
            .read()
            .await
            .chat_engine_sessions(&addr)
            .contains(&session)
    {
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
            &images,
            action["client_id"].as_str(),
        )
        .await?;
        return Ok(serde_json::json!({"status":"ok"}));
    }
    state
        .lane_pool
        .read()
        .await
        .codex_input(&addr, session, thread, &payload["action"])
        .await
        .map_err(|error| error.to_string())?;
    Ok(serde_json::json!({"status":"ok"}))
}

/// gui (doc 33): conversation プロンプト投入。
///
/// surface (vp-app) → daemon canvas channel → repo control → 本 dispatch。
/// **mode=chat が前提**（法: 1 lane 高々 1 エンジン。tui のまま submit は Err で弾き、
/// 生きた TUI を暗黙に殺さない）。engine は LanePool が lazy spawn（初回のみ）し、
/// ConversationEvent は conversation_pump 経由で `repo/conversation/data/{lane}/event` に流れる。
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
    // 添付画像（chat 入力欄への貼り付け、2026-08-30）。省略・空は従来どおり text だけ。
    // ⚠️ VP は保存しない — engine に渡すだけで transcript / replay にも残さない（mako 裁定）。
    let images = parse_image_inputs(payload.get("images"));
    let client_id = payload
        .get("client_user_message_id")
        .and_then(serde_json::Value::as_str);
    // Hook 非依存のインプロセス未読合流（doc 93）: root chat session 宛の送信時のみ、
    // 未読 wire / delegation があれば <system-reminder> を前置して engine へ渡す。
    // UI/Replay 記録には必ず元の `prompt` を使い、engine 側からの echo / replay も
    // conversation_pump / conversation_replay で透過除去する。
    let effective_prompt = match crate::repo::lane::parse_address(lane) {
        Some(addr) => maybe_inject_wire_unread(state, &addr, session, prompt).await,
        None => prompt.to_string(),
    };
    ensure_and_submit_chat(
        state,
        "conversation_submit",
        lane,
        session,
        &effective_prompt,
        &images,
        client_id,
    )
    .await?;
    // user 発話は pump に流れない（GUI が optimistic bubble を出す設計）ので、transcript を持たない
    // engine の session は replay 源に user turn が残らない。submit 成功後にここで記録する。
    // ⚠️ nudge（下）では書かない — claude の transcript replay が origin.kind=="human" で VP 注入を
    // 間引くのと同じ規律。harness 注入（wire delivery / delegation）は会話として再生しない対称性。
    // ⚠️ 必ず注入前の元の `prompt` を渡す（<system-reminder> を replay_log に残さない）。
    record_user_message_if_transcriptless(state, lane, session, prompt).await;
    Ok(serde_json::json!({"status": "ok", "lane": lane}))
}

/// インプロセス未読合流のタイムアウト上限（fail-open — Chat 送信を遅延・阻害しない）。
const WIRE_UNREAD_INJECT_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

/// 未読 wire 件数および未配達 delegation 要約から `<system-reminder>` ブロックを組む（純関数）。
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

/// 未読 wire / delegation がある場合のみ `<system-reminder>` を前置したプロンプトを返す（純関数）。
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

/// 対象 `(addr, session)` が当該 lane の **root chat session** である場合のみ、
/// その lane の canonical wire address（`agent@<repo>` / `agent@<repo>/<sub>`）を返す。
///
/// - `session = None` は focused session を指す。focused が root と一致するときだけ許可する。
/// - 非 root の補助タブ、存在しない lane、非 Gui session は `None`（root の wire 通知を混ぜない）。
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

/// 未読 wire と未配達 delegation をそれぞれ `timeout` 付きで並列照会する（完全 fail-open）。
/// 片方がタイムアウト・失敗してももう片方の結果を活かす。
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

/// root chat session 送信時に daemon へインプロセス未読照会し、未読があれば `<system-reminder>` を前置する。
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

/// native 履歴を使わない engine の session に、user 発話を replay log へ記録する。
///
/// claude は transcript が SSOT なので記録しない（二重化回避）。engine 解決に失敗しても submit は
/// 既に成立済みなので warn に留める（配送と replay 記録は独立系統）。tap（pump）が assistant 側を
/// 書くのと対になり、replay で user ⇄ assistant のターンが揃う。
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
    // 記録対象は pump の tap と揃える（replay_log を使うのは vpcode だけ）。Claude / Codex は
    // native 履歴を読み、ACP engine（grok / opencode / agy）は host の控えが発話を持つ。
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

/// channel E（doc 34 §3）: wire delivery / delegation reconcile からの engine 直接注入。
///
/// `{lane, text}` — Tui の `lane_nudge`（PtySlot 直書き）の Chat 対応物。nudge 文言を 1 ターン
/// として submit する。turn 実行中でも engine 側が queue するため任意時点で呼べる
/// （doc 34 Step 0 spike ①実測）。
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
    // doc 39 §3-1: wire 配送は常に **root**（lane の人格）に解決する。lane 宛の nudge を
    // focused に注入すると「gui で別タブを見ている」だけで配送先が変わる誤配送になる
    // （N=1 では root=focused=1 で従来と同一挙動）。lane パース失敗は session=None のまま
    // ensure_and_submit_chat 側の同じパースが報告する（エラー文言の一元化）。
    let session = crate::repo::lane::parse_address(lane).map(|addr| {
        crate::lane::session_registry::root(
            &addr.repo,
            crate::repo::agent_spawner::lane_label(&addr),
        )
    });
    ensure_and_submit_chat(state, "conversation_nudge", lane, session, text, &[], None).await?;
    Ok(serde_json::json!({"status": "ok", "lane": lane}))
}

/// gui HITL (doc 35 PR1): PromptCard の回答を逆方向 `can_use_tool` へ書き戻す。
///
/// surface (vp-app) → daemon canvas channel → repo control → 本 dispatch。`request_id` は Question
/// event 由来の control_response マッチング用。allow は `{lane, request_id, answers}`、deny は
/// `{lane, request_id, behavior:"deny", message?}`。**ensure しない**（応答対象 engine 不在は Err —
/// 質問した engine が死んでいたら応答先が無い、doc §2.3）。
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
    // behavior=="deny" のみ拒否、それ以外（既定 / "allow"）は許可 + answers を運ぶ。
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
    // 書き戻し成功後だけ解除する。失敗時は回答可能な要求を残す。
    state
        .topic_router
        .conversation_progress
        .respond(&addr.canonical(), session, request_id);
    super::lane::lifecycle::emit_lane_update(state, &addr).await;
    Ok(serde_json::json!({"status": "ok", "lane": lane}))
}

/// doc 35 §5: 実行中 turn の中断（stop ボタン / Esc）。`{lane}` → `LanePool::interrupt_chat`。
/// engine が中断に答えれば turn を止めるだけで process は生きたまま、次の submit を受けられる
/// （中断に答えない ACP engine は共有 host が止める — [`crate::conversation::acp_host`]）。
///
/// **停止が engine に届かない時も Ok を返す**（2026-11-24）。`interrupt_chat` が Err になるのは、
/// engine が居ない（未起動 / 寝かせた / 畳んだ）か、停止を受け取れない（ACP の host が終了済み、
/// Claude の stdin に書けない）時で、どちらも turn は走っていない（Codex / vpcode の interrupt は
/// 終了済みでも Ok を返すので、ここには来ない）。それでも GUI が「応答中」のまま残っていることが
/// ある（終了を見逃した等）。GUI は応答中の間（Claude と Codex 以外の engine）、次の発話を
/// 送信待ちに溜めて turn の終わりまで送らないので、残ったままだと停止も効かず次の発話も
/// 送れない。そこで押された session の topic に `EngineExited` を流して下ろす（GUI は
/// streaming を下ろし、送信待ちの発話を流す → その submit が engine を起こす）。
/// 存在しない lane / session は従来どおり Err（どの会話を下ろすか決まらない）。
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
    // 押された session を先に決める（engine が居なくても、どの会話の「応答中」を下ろすかは決まる）。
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
        // route には pump と同じ canonical を流す（GUI はこの lane 名の topic を購読している）。
        state
            .topic_router
            .route(crate::protocol::RepoMessage::ConversationEvent {
                lane: addr.canonical(),
                session,
                event: crate::conversation::ConversationEvent::EngineExited {
                    message: format!("停止の時に engine が動いていませんでした: {e}"),
                },
            })
            .await;
    }
    Ok(serde_json::json!({"status": "ok", "lane": lane}))
}

/// doc 35 §2.5 / PR3: permission mode の動的切替。`{lane, mode}` → LanePool::set_permission_mode_chat。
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
    state
        .lane_pool
        .read()
        .await
        .set_permission_mode_chat(&addr, session, mode)
        .await
        .map_err(|e| format!("conversation_set_permission_mode: {e}"))?;
    Ok(serde_json::json!({"status": "ok", "lane": lane}))
}

/// doc 38: lane の session 一覧（registry + engine 生死 + 会話 id の view）。
/// `{lane}` → `{lane, focused, sessions: [{key, agent, engine_session_id?, live, focused}]}`。
/// Phase 2 の tab strip はこれを描くだけ（UI は state を持たない）。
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
    let sessions = state
        .lane_pool
        .read()
        .await
        .list_chat_sessions(&addr)
        .map_err(|e| format!("conversation_session_list: {e}"))?;
    let focused = sessions.iter().find(|s| s.focused).map(|s| s.key);
    Ok(serde_json::json!({"lane": lane, "focused": focused, "sessions": sessions}))
}

/// doc 38: session を追加する（Phase 2 の chat header「+」の backend）。
/// `{lane, agent?, focus?}` → `{lane, session}`。agent 省略 = lane の agent、focus 省略 = true
/// （「+」で作った session にそのまま話しかける UX が既定）。engine は spawn しない（Draft）。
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
    let key = state
        .lane_pool
        .read()
        .await
        .create_chat_session(&addr, agent, focus)
        .map_err(|e| format!("conversation_session_create: {e}"))?;
    // doc 53 §12.4 R3c: 動詞は registry に書いた。実体を合わせるのは reconcile。
    // Chat の engine は lazy なので普通は no-op — それでも呼ぶのは「**契機は判断を持たない**」
    // ため（「今回は要らない」を動詞ごとに判断し始めると、要る場合を 1 つ取りこぼす）。
    state.reconcile_lane(&addr).await;
    // doc 53 §11: roster が変わったので知らせる（GUI の pane 一覧は snapshot 1 本で供給される）。
    super::lane::lifecycle::emit_lane_update(state, &addr).await;
    Ok(serde_json::json!({"status": "ok", "lane": lane, "session": key}))
}

/// doc 38: focused session の切替。`{lane, session}`。registry 永続のみ（slot への注入 /
/// eager resume spawn は Phase 3 の attach 状態機械で束ねて実装）。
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
    state
        .lane_pool
        .read()
        .await
        .focus_chat_session(&addr, session)
        .map_err(|e| format!("conversation_session_focus: {e}"))?;
    // doc 53 §12.4 R3c: focused は intent の一部（registry）。実体側は reconcile。
    state.reconcile_lane(&addr).await;
    {
        // doc 38 Phase 3（focused eager）: tab 切替 = その会話を見る宣言。新 focused の engine を
        // eager に resume spawn する（切替後の初 submit を待たない）。mode=Tui の session（registry のみの
        // 切替 = 正当）/ shell・legacy agent session（gui host なし）等は debug で飲む — 切替自体は成功。
        //
        // reconcile の**後**に置く: reconcile は「mode=Chat でない session の engine」を畳むので、
        // 先に起こすと同じ lock 区間の外で畳まれ得る。順序は「intent を合わせる → 注視に応じて
        // 起こす」（engine の eager は demand 側の判断 = reconcile の仕事ではない）。
        let mut pool = state.lane_pool.write().await;
        if let Err(e) = pool
            .ensure_chat_engine_reported(&addr, Some(session), &state.topic_router)
            .await
        {
            tracing::debug!("conversation_session_focus: eager spawn せず（{e}）");
        }
    }
    // doc 53 §11: focused も roster の一部（chip / tab の点灯先）なので知らせる。
    super::lane::lifecycle::emit_lane_update(state, &addr).await;
    Ok(serde_json::json!({"status": "ok", "lane": lane, "session": session}))
}

/// doc 38 Phase 3: session を取り除く（tab を閉じる）。`{lane, session}` →
/// `{status, lane, session, focused}`（focused = 除去後の focus 先。GUI は list 再取得で追随）。
/// status は `"ok"` / `"absent"`（session が既に無い = 冪等に成功、このとき focused は null）。
/// root は registry が拒否（doc 39 §6 — 最後の 1 本の拒否を包含。GUI も root タブの × を
/// 隠す = 多重防御）。lane を素に戻すのは Reset lane（fresh restart）の役目。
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
    // ✕ は**冪等**: 既に無い session の削除は Err でなく「既に無い（absent）」として成功させ、
    // 名簿を push し直す。GUI は削除後の名簿 push で行 / tab を消す設計（doc 53 §11）だが、
    // 何かの理由で push が反映されずに行が残ると、もう一度 ✕ を押した時に server の
    // 「session が存在しません」がそのまま sidebar のエラーになっていた（2026-10-09 実機、
    // creo-memories/lead #36: 1 回目の削除は成功、2 回目で Err）。冪等にすれば 2 回目は
    // 名簿の再 push で取り残しが自己修復し、エラーも出ない。root の削除拒否（InvalidInput）
    // と lane 不在は従来どおり Err。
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
    // doc 53 §12.4 R3c: registry から消えた session の実体（PtySlot / chat engine）は
    // reconcile が畳む。旧実装は動詞が種類ごとに手で畳んでいて、A6 で term pane に ✕ が
    // 出たとき **chat 側だけ畳んで PTY が孤児**になるバグを出した（doc 50 §4.6）。
    state.reconcile_lane(&addr).await;
    // ⚠️ replay の破棄は reconcile の**後**。slot が生きている間に消すと `PtySlot::drop` の
    // 最終 flush が書き戻して復活する（`restart_lane` の Reset 分岐が踏んだのと同じ罠）。
    state
        .lane_pool
        .read()
        .await
        .discard_session_traces(&addr, session);
    // doc 53 §11: session が 1 本消えた = roster の変化。
    super::lane::lifecycle::emit_lane_update(state, &addr).await;
    Ok(serde_json::json!({
        "status": if focused.is_some() { "ok" } else { "absent" },
        "lane": lane,
        "session": session,
        "focused": focused,
    }))
}

/// `remove_session` の Err が「session が既に無い」（registry の `NotFound`）か。
/// `anyhow` の chain を辿って io::Error の kind で判定する（文言に依存しない）。
fn is_session_not_found(e: &anyhow::Error) -> bool {
    e.chain()
        .filter_map(|c| c.downcast_ref::<std::io::Error>())
        .any(|io| io.kind() == std::io::ErrorKind::NotFound)
}

/// doc 39 §4: tui の ✨ New — 新 session を作って root をそれへ向ける。
/// `{lane}` → `{lane, session}`。
///
/// R3c-2: 動詞は registry に書くだけで、新 root の実体は reconcile が立てる。
/// **旧 root の pane はそのまま残る** — 旧実装は `restart_lane_orchestrated` で root slot を
/// 張り替えていたので、代表が変わるたびに前の console が消えていた（doc 53 §12.4）。
///
/// ⚠️ **現在 client からの呼び手は無い**（doc 50 §4.6 A6）。picker の「✨ 新 ID から」は
/// 「Add（Conversation を足す）+ Reborn（その場で始め直す）」の合成でしかないため撤去した。
/// この verb は **Reborn の server 側の種**として残す — Reborn は「今の session を終えて
/// 新しい session を同じ場所（Pane）で始める」操作で、root pane に適用したときの挙動が
/// ちょうどこれ（旧 root を残すか閉じるかは Reborn の設計で決める）。
/// A6 で lane 単位 mode の gate（旧「mode=Tui 限定」）は撤去済。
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
    let key = state
        .lane_pool
        .read()
        .await
        .create_root_session(&addr, payload.get("agent").and_then(|v| v.as_str()))
        .map_err(|e| format!("conversation_session_new_root: {e}"))?;
    // doc 53 §12.4 R3c-2: **旧 root の console は残る**。旧実装は restart_lane_orchestrated で
    // root slot を張り替えていたので、代表が変わるたびに前の pane が消えていた — session =
    // Pane（doc 50）の今、代表の変更は pane の破棄ではない。reconcile は新 root の実体を
    // 足すだけ（新 root は会話 id を持たないので bare で立つ）。
    state.reconcile_lane(&addr).await;
    super::lane::lifecycle::emit_lane_update(state, &addr).await;
    Ok(serde_json::json!({"status": "ok", "lane": lane, "session": key}))
}

/// doc 39 P3: Root 切替 picker — root（誰が lane の代表か）を既存 session へ向け替える
/// （`{lane, session}` → `{lane, session}`）。
///
/// R3c-2: **実体には何も起きない**のが正しい — 対象 session の pane は既に在るので、
/// reconcile から見て desired は変わらない（doc 53 §12.4）。旧実装は
/// `restart_lane_orchestrated` で root slot を対象 session の会話に張り替えていた =
/// 代表の変更を化身の置き換えと混同していた。
///
/// lane 単位 mode の gate は A6 で撤去（残る制限は既知 engine のみ — `switch_root_session` 参照）。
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
    state
        .lane_pool
        .read()
        .await
        .switch_root_session(&addr, key)
        .map_err(|e| format!("conversation_session_switch_root: {e}"))?;
    // doc 53 §12.4 R3c-2: 対象 session の pane は**既に在る**ので、reconcile から見て
    // desired は変わらない = 実体には何も起きないのが正しい（旧実装は root slot を対象 session の
    // 会話で張り替えていた = 代表の変更を化身の置き換えと混同していた）。呼ぶのは
    // 「契機は判断を持たない」の規律と、代表値（pid / state）の導出をやり直すため。
    state.reconcile_lane(&addr).await;
    super::lane::lifecycle::emit_lane_update(state, &addr).await;
    Ok(serde_json::json!({"status": "ok", "lane": lane, "session": key}))
}

/// ensure（mode ガード + lazy spawn）→ submit（+ engine 死亡時 1 回の self-heal retry）の共通核。
///
/// `conversation_submit`（GUI 入力）と `conversation_nudge`（channel E）が共用する。`ctx` はエラー文言の
/// 前置き（呼び出し元 method 名 — 嘘ログ防止のため呼び元を正しく名乗る）。
/// payload の `images` を [`crate::conversation::ImageInput`] 列に写す（純関数）。
///
/// 形: `[{"media_type":"image/png","data":"<base64>"}, ...]`。不正な要素は**黙って落とす**
/// （1 枚の取りこぼしで投入自体を失敗させない — text は届けたい）。省略 / 非配列は空。
///
/// ⚠️ base64 の妥当性はここでは検証しない。engine（claude）が弾いた場合は Error event として
/// 会話面に出るので、VP 側で二重に検査しない（判定を 2 箇所に置かない）。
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

pub(crate) async fn ensure_and_submit_chat(
    state: &RepoState,
    ctx: &str,
    lane: &str,
    session: Option<crate::lane::session_registry::SessionKey>,
    prompt: &str,
    images: &[crate::conversation::ImageInput],
    client_id: Option<&str>,
) -> Result<(), String> {
    let addr = crate::repo::lane::parse_address(lane)
        .ok_or_else(|| format!("{ctx}: lane パース失敗: {lane}"))?;

    // ensure（mode ガード + lazy spawn は LanePool = 法の番人が行う）。session=None は focused。
    state
        .lane_pool
        .write()
        .await
        .ensure_chat_engine_reported(&addr, session, &state.topic_router)
        .await
        .map_err(|e| format!("{ctx}: {e}"))?;

    // submit（read lock — 他 lane の操作をブロックしない）。
    let submit_result = state
        .lane_pool
        .read()
        .await
        .submit_identified_chat(&addr, session, prompt, images, client_id)
        .await;
    if let Err(e) = submit_result {
        if e.downcast_ref::<crate::conversation::codex_host::CodexSelectionRejected>()
            .is_some()
        {
            return Err(format!("{ctx}: {e}"));
        }
        // self-heal: engine が死んでいた場合は当該 session だけ落として 1 回だけ張り直す。
        tracing::warn!("{ctx} 失敗 → engine 再起動して retry: {e}");
        {
            let mut pool = state.lane_pool.write().await;
            pool.drop_chat_engine(&addr, session);
            pool.ensure_chat_engine_reported(&addr, session, &state.topic_router)
                .await
                .map_err(|e| format!("{ctx}: engine 再起動失敗: {e}"))?;
        }
        state
            .lane_pool
            .read()
            .await
            .submit_identified_chat(&addr, session, prompt, images, client_id)
            .await
            .map_err(|e| format!("{ctx} 失敗（retry 後）: {e}"))?;
    }
    Ok(())
}

/// session Mode（見え方）切替の共通実体（doc 50 §4.6 A6）。
///
/// 旧 `console_set_mode`（root 固定）と新 `session_set_mode`（session 明示）が共有する。
/// 遷移の実体（旧エンジン stop → mode 永続 → 新エンジン起立）は `LanePool::set_session_mode`。
/// 切替後の同一会話継続は cc_session `--resume` が担う。
///
/// **replay はここで撃たない** — client が新 pane を mount → topic を購読してから
/// `conversation_demand_start`（chat）/ terminal subscribe（tui）で撃つ。動詞側で撃つと購読前
/// replay の順序 race になる（非 retained topic で落ちる）。既存 `ConsoleNewSession` と同じ
/// 「購読してから demand」の規律で、Reborn ⊃ replay（更新済 transcript の再読）を保証する。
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
    // doc 53 §12.4 R3c: mode を書けば desired が変わる。**両方向を同じ 1 本が合わせる** —
    // tui 方向は新 PtySlot が立って pump が張られ（「vp-app が購読を跨いで維持している」lane
    // では demand が 1 のままで 0→1 hook が発火しないので、この契機が必須）、chat 方向は
    // slot が畳まれて pump 台帳 entry が撤去される。健在な兄弟 pane は pid 照合で触られない
    // （team-b 10 回目の「隣の pane の clear + 全 replay」は構造で再発しない）。
    state.reconcile_lane(addr).await;
    {
        // doc 33 §9: chat へは engine を eager spawn（切替時に resume を開始 → session_init を
        // 早く出す）。失敗しても切替自体は成功扱い（engine は次 submit で self-heal 再試行）。
        // reconcile の後（`conversation_session_focus` と同じ「intent → 注視」の順序）。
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
    // doc 53 §11: mode は roster の一部（pane の kind を決める）ので知らせる。
    super::lane::lifecycle::emit_lane_update(state, addr).await;
    Ok(serde_json::json!({
        "status": "ok", "lane": lane, "session": session, "mode": mode.as_str()
    }))
}

/// doc 50 §4.6 A6: session = Pane の Mode 切替。`{lane, session, mode: "tui"|"gui"}`。
///
/// 名札の kind badge が任意 pane を切り替える経路（旧 lane 単位 `console_set_mode` の後継）。
/// session は明示必須（root 決め打ちにしない）。replay は client が新 pane 購読後に撃つ。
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
    apply_session_mode(state, lane, &addr, session, mode).await
}

// doc 50 §4.6 A6: 旧 `console_set_mode`（lane 単位の Mode 切替）は撤去した。見え方は session の
// 属性になり、切替は `session_set_mode {lane, session, mode}` 一本（名札 kind badge が撃つ）。
// mode / mode の二語併存を PR 後に残さないため、GUI 移行と同じ PR で消している。

/// doc 51 §1 A3b: session の「今なにを」自己申告を該当 session の conversation topic に注入する。
///
/// 発生源は AI 自身の `vp now` CLI（識別は spawn 時注入の `VP_REPO` / `VP_LANE` /
/// `VP_SESSION_KEY` env）。daemon は値を保存しない — 非 retained topic への fire-and-forget
/// （now-line は揮発。lane 行への掲揚で保持が要るのは Phase B の関心 — その時に retained 化を
/// 判断する）。session 未指定は root（lane の代表）に読み替える。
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
    // ⚠️ route には **canonical を流す**（生の入力を流さない）。`vp now` は env（VP_LANE）
    // 由来の lane 文字列を運ぶため、旧世代の spawn env（`root` 等）が混ざる。parse で
    // 正規化した addr を捨てて raw を流すと、topic 上の lane が旧名のままになり、
    // 新名 key で照合する GUI の now-line と一致せず**無音で表示されない**。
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
        })
        .await;
    Ok(serde_json::json!({ "ok": true, "lane": lane, "session": session }))
}

/// gui 設定切替: session の engine 別設定（model / effort 等）を **session 単位**で切替える
/// （mako 裁定 2026-07-27 — doc 50 session=Pane。記録先は registry の `SessionEntry.settings`）。
///
/// `{lane, session, settings: EngineSettings | null}`。settings は externally tagged
/// （`{"claude": {...}}` / `{"codex": {...}}` / `{"vpcode": {...}}`）。null / 省略 = 記録を消して
/// engine 既定に戻す。
///
/// **engine の分岐は variant の match だけ**（mako 2026-09-21「if でエンジンを分けるのはやめよう」）:
/// - Claude / vpcode: registry に intent を書き、稼働中 engine を drop → `ensure_chat_engine` で
///   即再 spawn。`--resume` + 新 `--model` / `--effort` で**会話コンテキストを保ったまま**替わる（CC の
///   `/model` の VP 版）。engine 不在（tui 中 / chat-idle）は記録のみ = 次 spawn から適用。
///   ⚠️ 進行中の turn は engine drop で切れる（UI 側は streaming 中 picker を disable して抑止）。
/// - Codex: 稼働中 host の runtime 設定を app-server RPC で変え、host が registry にも書く
///   （host 不在なら Err — Codex は候補を host から引くため、開いてからでないと検証できない）。
///
/// settings の engine と session の agent の不一致は registry 書込（`set_settings`）が弾く。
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

    // agy / Muse: 稼働中 host に set_config_option を送り、engine の応答を待ってから registry に意図を
    // 残す（doc 88 §6）。応答待ちの間 pool の lock を握らないよう、write lock を取る下の腕より
    // 前で分ける。成否どちらでも roster（候補と現在値、失敗の文）を知らせる。
    if let Some(desired @ (EngineSettings::Agy(_) | EngineSettings::Muse(_))) = &settings {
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
        super::lane::lifecycle::emit_lane_update(state, &addr).await;
        return result.map(|()| serde_json::json!({"status":"ok", "lane":lane, "session":session}));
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
            Some(EngineSettings::Agy(_) | EngineSettings::Muse(_) | EngineSettings::Grok(_)) => {
                unreachable!("ACP の設定は lock の前で処理済み")
            }
            Some(EngineSettings::Claude(_)) | Some(EngineSettings::Vpcode(_)) | None => {
                // null（既定へ戻す）は「registry intent + respawn」で設定を運ぶ engine にだけ
                // 意味がある。Codex（host の runtime 設定）/ Grok / OpenCode（engine 側で選ぶ）の
                // session に null を送っても消す intent が無く、respawn だけが走ることになる
                // （Codex なら runtime の mode / permission / queue が飛ぶ）ので弾く。
                if settings.is_none() {
                    let reg = crate::lane::session_registry::load(
                        &addr.repo,
                        &lane_label,
                        &default_agent,
                    );
                    let agent = reg
                        .sessions
                        .iter()
                        .find(|s| s.key == session)
                        .map(|s| s.agent.as_str())
                        .unwrap_or("");
                    if !crate::conversation::EngineKind::from_agent(agent)
                        .is_some_and(crate::conversation::EngineKind::takes_model_intent)
                    {
                        return Err(format!(
                            "conversation_set_settings: {agent} の settings は VP からは戻せません（lane={lane}, session={session}）"
                        ));
                    }
                }
                let changed = crate::lane::session_registry::set_settings(
                    &addr.repo,
                    &lane_label,
                    &default_agent,
                    session,
                    settings.clone(),
                )
                .map_err(|e| format!("conversation_set_settings: 永続失敗: {e}"))?;
                // 稼働中 engine の入替（drop → resume 付き eager 再 spawn）。spawn 失敗しても
                // 記録は成功済みなので mode 切替と同様に成功扱い — 次 submit で self-heal される。
                // 入替は当該 session の engine のみ（chat_engines は (lane, session) の 2 段 map）。
                // disk が変わらなかった（同値 / 形式外で書かず）なら engine も触らない。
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
                serde_json::json!({"status": "ok", "lane": lane, "session": session, "settings": settings})
            }
        }
    };
    // settings は roster の一部（panel の effort picker の現在値 / model⇄effort の carry-over が
    // `LaneSessionView.settings` を読む）ので、書き終えたら知らせる（doc 53 §11: session を変える
    // 動詞の末尾で撃つ — 撃たないと次の定期 snapshot（5s）まで GUI が古い intent を見続け、
    // 続けて片方を変えると古い intent で他方が上書きされる）。pool の write guard を離してから。
    super::lane::lifecycle::emit_lane_update(state, &addr).await;
    tracing::info!("conversation_set_settings: lane={lane} session={session}");
    Ok(applied)
}

/// agy / Muse の設定切替（doc 88 §6・doc 91）: 軸ごとに engine へ当て、成功した軸だけを registry の意図に足す。
///
/// - model を先に当てる（[`AgySettings::config_pairs`] の順 — thought_level の候補は model で変わる）
/// - 当てるたびに、選んである軸を engine の現在値に揃える（[`AgySettings::follow_engine`] —
///   model の切替で thought_level が既定に戻ることがある、実測）
/// - registry は 1 軸ごとに今の値を読んで書く（[`update_settings`] — 並んだ切替で軸を失わない）
/// - 途中で弾かれたら、そこまでの成功は残して Err（engine の現在値と registry を食い違わせない）
///
/// [`AgySettings::config_pairs`]: crate::conversation::agy_settings::AgySettings::config_pairs
/// [`AgySettings::follow_engine`]: crate::conversation::agy_settings::AgySettings::follow_engine
/// [`update_settings`]: crate::lane::session_registry::update_settings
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
        _ => return Err("ACP intent settings required".into()),
    };
    for (config_id, value) in pairs {
        let options = handle.set(&config_id, &value).await?;
        crate::lane::session_registry::update_settings(
            &addr.repo,
            &lane_label,
            &default_agent,
            session,
            |current| {
                if matches!(desired, EngineSettings::Muse(_)) {
                    let intent = current
                        .and_then(EngineSettings::muse)
                        .cloned()
                        .unwrap_or_default();
                    return intent
                        .with_value(&config_id, &value)
                        .map(|next| EngineSettings::Muse(next.follow_engine(&options)))
                        .or_else(|| current.cloned());
                }
                let intent = current
                    .and_then(EngineSettings::agy)
                    .cloned()
                    .unwrap_or_default();
                match intent.with_value(&config_id, &value) {
                    Some(next) => Some(EngineSettings::Agy(next.follow_engine(&options))),
                    // 知らない軸は意図に残さない（今の値をそのまま書き戻す = 変化なし）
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

    // mem_1ChTGsc5BoJHRTqsjN5M4p: apply only successful axes to the correct session.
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

    // mem_1CeKURXkyMrGuvGzkzzfzE: RPC の成否とは別に起動失敗を対象 session へ配送する。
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
                    // wire nudge は session payload ではなく root を解決する。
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
                    lane, session, event: ConversationEvent::Error { message },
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

    // 実 engine の代わりに即終了するプロセスを置き、再 spawn だけを不在 cwd で失敗させる。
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
                    host: ChatHost::Claude(host),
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
                lane, session: 1, event: ConversationEvent::Error { message },
            })) if lane == addr.canonical() && message.contains("headless claude の起動に失敗"))
            );
            assert!(rx.try_recv().is_err(), "respawn failure is reported once");
        }
    }

    /// Task mem_1Cex2VPFy3gQnXtpYqF1in: tests/fixtures/codex-chat-retry を PATH の
    /// 先頭に置き、単独実行する。テスト用 peer は Codex の外部 JSONL 境界だけを置き換える。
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
            // History demand publishes the cached Queue, then refreshes it from Codex.
            // Model changes require that fresh Queue read to finish as well as the turn.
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

    /// channel E (doc 34): conversation_nudge dispatch の error 経路 4 種
    /// (lane 未指定 / text 未指定 / parse 失敗 / lane 不在)。happy path は実 engine 要のため
    /// conversation_host_roundtrip (ignored) と実機 dogfood で検証。
    /// idle sweep で寝た Codex に「次に実行する / 今伝える」が来たら、未起動で弾かず起こして送る。
    /// engine は存在しない cwd で起動させず、「未起動」で落ちていないこと（= 起こしに行ったこと）を見る。
    #[tokio::test]
    async fn codex_input_wakes_sleeping_engine_for_add_and_steer() {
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
        // lane 未指定
        let res = dispatch_repo_method(
            &state,
            "conversation_nudge",
            serde_json::json!({ "text": "x" }),
        )
        .await;
        assert!(res.is_err(), "lane 未指定は Err: {res:?}");
        // text 未指定
        let res = dispatch_repo_method(
            &state,
            "conversation_nudge",
            serde_json::json!({ "lane": "vp/lead" }),
        )
        .await;
        assert!(res.is_err(), "text 未指定は Err: {res:?}");
        // parse 失敗 (lane address 形式でない)
        let res = dispatch_repo_method(
            &state,
            "conversation_nudge",
            serde_json::json!({ "lane": "%3", "text": "x" }),
        )
        .await;
        assert!(res.is_err(), "parse 不能 lane は Err: {res:?}");
        // lane 不在 (ensure_chat_engine が Lane not found)
        let res = dispatch_repo_method(
            &state,
            "conversation_nudge",
            serde_json::json!({ "lane": "vp/lead", "text": "x" }),
        )
        .await;
        assert!(res.is_err(), "不在 lane への nudge は Err: {res:?}");
    }

    /// doc 35 PR1: conversation_respond dispatch の error 経路 4 種
    /// (lane 未指定 / request_id 未指定 / parse 失敗 / engine 不在)。happy path は実 engine 要のため
    /// conversation_host_question_roundtrip (ignored) と実機 dogfood で検証。
    #[tokio::test]
    async fn conversation_respond_dispatch_error_paths() {
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let state = build_test_app_state().await;
        // lane 未指定
        let res = dispatch_repo_method(
            &state,
            "conversation_respond",
            serde_json::json!({ "request_id": "r1" }),
        )
        .await;
        assert!(res.is_err(), "lane 未指定は Err: {res:?}");
        // request_id 未指定
        let res = dispatch_repo_method(
            &state,
            "conversation_respond",
            serde_json::json!({ "lane": "vp/lead" }),
        )
        .await;
        assert!(res.is_err(), "request_id 未指定は Err: {res:?}");
        // parse 失敗 (lane address 形式でない)
        let res = dispatch_repo_method(
            &state,
            "conversation_respond",
            serde_json::json!({ "lane": "%3", "request_id": "r1" }),
        )
        .await;
        assert!(res.is_err(), "parse 不能 lane は Err: {res:?}");
        // engine 不在 (respond_permission_chat が chat engine 未起動)。ensure しないので Err。
        let res = dispatch_repo_method(
            &state,
            "conversation_respond",
            serde_json::json!({ "lane": "vp/lead", "request_id": "r1", "answers": {} }),
        )
        .await;
        assert!(res.is_err(), "engine 不在への respond は Err: {res:?}");
    }

    /// doc 38: session registry RPC 3 本の error 経路（lane 未指定 / parse 失敗 / lane 不在 /
    /// session 未指定）。happy path は LanePool 側のテスト（lanes_state）が持つ。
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
            // lane 未指定
            let res = dispatch_repo_method(&state, method, serde_json::json!({})).await;
            assert!(res.is_err(), "{method}: lane 未指定は Err: {res:?}");
            // parse 失敗
            let res = dispatch_repo_method(
                &state,
                method,
                serde_json::json!({ "lane": "%3", "session": 1 }),
            )
            .await;
            assert!(res.is_err(), "{method}: parse 不能 lane は Err: {res:?}");
            // lane 不在（pool 空）
            let res = dispatch_repo_method(
                &state,
                method,
                serde_json::json!({ "lane": "vp/lead", "session": 1 }),
            )
            .await;
            assert!(res.is_err(), "{method}: 不在 lane は Err: {res:?}");
        }
        // focus は session 必須。
        let res = dispatch_repo_method(
            &state,
            "conversation_session_focus",
            serde_json::json!({ "lane": "vp/lead" }),
        )
        .await;
        assert!(res.is_err(), "session 未指定の focus は Err: {res:?}");
    }

    /// ✕ は冪等: 既に無い session の削除は Err でなく `status: "absent"` で成功し、root の削除と
    /// lane 不在は従来どおり Err（2026-10-09 実機の「2 回目の ✕ で session が存在しません」対策）。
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
        // #2 を作って消す → 2 回目は absent で成功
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
        // root は従来どおり拒否（InvalidInput は NotFound ではない）
        let root = dispatch_repo_method(
            &state,
            "conversation_session_remove",
            serde_json::json!({ "lane": lane.clone(), "session": 1 }),
        )
        .await;
        assert!(root.is_err(), "root の削除は Err のまま: {root:?}");
        // lane 不在も Err
        let missing = dispatch_repo_method(
            &state,
            "conversation_session_remove",
            serde_json::json!({ "lane": "vp/lane/nope", "session": 2 }),
        )
        .await;
        assert!(missing.is_err());
    }

    /// **✕ の end-to-end（dispatch → 動詞 → reconcile → replay 破棄）**（doc 53 §12.4 / R3c-1）。
    ///
    /// R3c で「動詞は registry に書くだけ / 実体は reconcile が畳む」に割れたので、**配線が
    /// 繋がっているか**は handler を通してしか見えない（LanePool 単体テストは動詞と reconcile を
    /// テストが手で並べるため、本番で片方を呼び忘れても緑になる）。
    ///
    /// 併せて**順序**も固定する: `PtySlot::drop` は最終 flush で replay を disk に書き戻すので、
    /// replay 破棄が reconcile より前だと消したそばから復活する。ここでは slot に固有の目印を
    /// 出力させ、✕ の後にそれが**残っていない**ことを見る（team-b 指摘 2026-07-26）。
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

        // agent="shell" の lane + root slot（root は ✕ できないので #2 を足して閉じる）。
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

        // #2 の slot を **replay_path 付き**で立て直し、固有の目印を出力させる。
        //
        // ⚠️ ここが**順序の罠を検出できる形**にする鍵: replay を持たない test slot だと Drop が
        // 何も書かないので、`discard_session_traces` を reconcile の**前**に動かしても緑のまま
        // 通ってしまう（= 壊し方を先に決める規律。この test は逆順にすると赤くなる）。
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
            // 出力が replay buffer に入るまで待つ（空 buffer は Drop が書かない）。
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
        // 「file が消えたか」ではなく「**旧画面が残っていないか**」を見る
        // （[[verify-the-cleanup-not-just-the-disappearance]]）。
        let ghost = std::fs::read(&replay)
            .map(|b| String::from_utf8_lossy(&b).contains("GHOST_SCREEN"))
            .unwrap_or(false);
        assert!(
            !ghost,
            "閉じた session の画面が残っている（replay 破棄が reconcile より前だと \
             PtySlot::drop の最終 flush が書き戻す）: {replay:?}"
        );
    }

    /// 停止を押した session に chat engine が居ない（未起動 / 寝かせた / 畳んだ）時は、その
    /// session の conversation topic に `EngineExited` を流して Ok を返す。GUI に取り残された
    /// 「応答中」を停止 1 回で下ろし、送信待ちの発話を流せるようにする（2026-11-24、agy の chat が
    /// 止まらず次の発話も送れなくなった件。GUI は `engine_exited` で streaming を下ろし pending を流す）。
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

        // ⚠️ 入力はあえて**旧 3 分節形**（`vp/sub/stuck`）。route には parse で正規化した canonical を
        // 流す契約（session_now と同じ）。生の入力を流すと GUI が購読する topic に届かない。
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

        // 存在しない session は従来どおり Err。どの会話を下ろすか決まらないので何も流さない。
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

    /// slot は残っているが engine が終了している（ACP の host が終了済みで、停止を受け取れない）時も、
    /// 押された session の topic に `EngineExited` を流して Ok を返す。
    /// 落ちるべき壊し方: slot が無い時だけ流し、`host.interrupt()` の Err を Err のまま返す。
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

        // 偽の agent につないだ host を確定させてから、engine を終了させる。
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
                // pump は持たない（topic に出るのは handler が流す分だけ）。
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

    /// 生きている engine が停止を受け取った時（`interrupt_chat` が Ok）は、topic に何も流さない。
    /// turn の終わりは engine が出す（普通の停止のたびに `EngineExited` を流すと、GUI が 💤 休眠を出し、
    /// subagent を閉じ、送信待ちの発話を turn の終わりより先に流してしまう）。
    /// 落ちるべき壊し方: `interrupt_chat` の結果を見ずに `EngineExited` を流す。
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

        // 偽の agent につないだ host を確定させ、生かしたまま slot に差す。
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

    /// doc 51 §1 A3b: `session_now`（`vp now` の daemon 側）が NowLine event を該当 session の
    /// conversation topic に注入する。session は message の別 field で運ぶ（doc 38 落とし穴① —
    /// topic key は per-lane のまま）。非 retained なので subscribe が先。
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

        // ⚠️ 入力はあえて**旧世代の env 形**（`vp/root`）。session_now は parse で正規化した
        // canonical を route する契約なので、旧 env の agent からでも新名 topic に届くことを固定。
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

        // 空 text は明示エラー（無音の no-op にしない）。
        let err = dispatch_repo_method(
            &state,
            "session_now",
            serde_json::json!({ "lane": "vp/lead", "text": "  " }),
        )
        .await
        .expect_err("空 text は拒否");
        assert!(err.contains("text"), "エラーが理由を運ぶ: {err}");
    }

    /// conversation_set_settings は **settings の variant と当該 session の agent** で決まる
    /// （旧 mako 裁定 2026-07-27 の session 単位を継承）。cross-engine lane（#812）で lane agent と
    /// 食い違っても、**同一 lane 内で session ごとに可否が分かれる**ことを固定する。engine の
    /// 分岐は文字列でなく variant（2026-09-21）。
    #[tokio::test]
    async fn conversation_set_settings_gates_on_session_agent() {
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        // session_registry は vp_state_dir() を読む → tempdir に隔離。
        let _state_dir = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;

        // sub LaneInfo を組む（chat engine 不在なので drop→ensure の engine 入替は
        // no-op — drop_chat_engine が false を返し ensure は走らない）。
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

        // cross-engine lane: lane 固定 agent=codex、session 1 = codex / session 2 = claude（root）。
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

        // claude session（key=2）に claude settings → 成功。永続先は **当該 session** の registry entry。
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

        // codex session（key=1）に claude settings → engine 不一致で Err（誤適用しない）。
        // ⚠️ Codex の variant は host 経由（configure_codex）なのでこの test では host 不在 Err。
        let err = dispatch_repo_method(
            &state,
            "conversation_set_settings",
            serde_json::json!({ "lane": lane.as_str(), "session": 1, "settings": {"claude": {"model": "sonnet"}} }),
        )
        .await
        .expect_err("codex session に claude settings は書けない");
        assert!(err.contains("一致しません"), "engine 不一致を指す: {err}");

        // codex session に null（既定へ戻す）→ Codex の settings は VP からは戻せないので Err
        //（旧実装も Codex に model 無しは Err — respawn だけが走る退行を作らない）。
        let err = dispatch_repo_method(
            &state,
            "conversation_set_settings",
            serde_json::json!({ "lane": lane.as_str(), "session": 1, "settings": null }),
        )
        .await
        .expect_err("codex session に null は Err");
        assert!(err.contains("戻せません"), "{err}");

        // 形式外の settings（未知の engine key）は deserialize で Err。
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

        // session 未指定は Err（root 決め打ちにしない — session_set_mode と同じ規律）。
        let err = dispatch_repo_method(
            &state,
            "conversation_set_settings",
            serde_json::json!({ "lane": lane.as_str(), "settings": {"claude": {"model": "sonnet"}} }),
        )
        .await
        .expect_err("session 必須");
        assert!(err.contains("session"), "{err}");
    }

    /// conversation_submit の lane / prompt 欠落は graceful Err（claude 不要）。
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
        // pool 未登録 lane への submit も graceful Err（engine spawn は起きない）。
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

    /// doc 33 の法: mode=tui の lane への conversation_submit は Err（暗黙切替しない）。
    /// claude 不要 — mode ガードは engine spawn 前に弾く。
    #[tokio::test]
    async fn conversation_submit_rejected_in_tui_mode() {
        use crate::lane::session_registry::SessionMode;
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let state = build_test_app_state().await;
        insert_test_lane(&state, "vptest-c1-tui", SessionMode::Tui).await;
        let err = dispatch_repo_method(
            &state,
            "conversation_submit",
            serde_json::json!({ "lane": "vptest-c1-tui/lead", "prompt": "hi" }),
        )
        .await
        .expect_err("tui mode は Err");
        // ⚠️ 旧 assertion は `contains("console_set_mode") || contains("mode")` で、`||` の第 2 項が
        // 何にでも当たるため **撤去済 verb を案内し続けていることを検知できなかった**（team-b review
        // 2026-07-25）。案内する verb 名そのものを固定する（動詞を rename したらここが落ちる）。
        assert!(
            err.contains("session_set_mode"),
            "現役の切替 verb を案内するメッセージであること: {err}"
        );
    }

    // doc 50 §4.6 A6: 旧 `console_set_mode_validates_and_transitions` は動詞ごと撤去した
    // （検証内容は下の `session_set_act_*` が session 単位で引き継いでいる）。

    /// doc 50 §4.6 A6: `session_set_mode` は session 明示必須で、その session の mode を切り替える。
    /// 旧 `console_set_mode`（root 固定）と同じ実体に委譲されるが、session を省略できない。
    #[tokio::test]
    async fn session_set_mode_requires_session_and_switches_that_session() {
        use crate::lane::session_registry::{self, SessionMode};
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        // set_session_mode は registry（disk = vp_state_dir）を読み書きする → tempdir に隔離。
        // ⚠️ 隔離しないと実 state dir を汚染し、**2 回目以降の run で mode が既に chat のため
        // no-op 早期 return して落ちる**（= 実行順・実行回数に依存する偽の緑/赤）。
        let _state_dir = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let addr = insert_test_lane(&state, "vptest-ssa", SessionMode::Tui).await;
        let lane = "vptest-ssa/lead";

        // session 省略は Err（root 決め打ちにしない = 誤配送を黙って起こさない）。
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
        // mode 不正も Err。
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

        // root session の tui→chat（engine-less でも registry が更新される）。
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
        // registry（disk SSOT）に mode が永続し、読み手（root_mode 直読）が新しい値を見る。
        // doc 53 R1: 旧 root cache は退役 — 「cache も追従する」の性質は「読み手が SSOT を
        // 直読する」に言い直された（§8.6: テストの消滅 = 性質の消滅にしない）。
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

        // 同一 mode への再切替は no-op Ok。
        dispatch_repo_method(
            &state,
            "session_set_mode",
            serde_json::json!({ "lane": lane, "session": root, "mode": "gui" }),
        )
        .await
        .expect("chat→chat no-op ok");

        // 実在しない session は Err（registry の住人だけが切り替えられる）。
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

    /// doc 50 §4.6 A6 ②: Chat 化の可否は **その session の agent** の能力で決まる。
    ///
    /// GUI 側 badge も同じ能力表（`chat_capable`）で gating するが、**server が最終的な門番**。
    /// root 決め打ちにしないこと（非 root は engine が違いうる — shell の console を chat に
    /// しようとしても、その session の agent で弾く）を固定する。
    #[tokio::test]
    async fn session_set_mode_gui_requires_chat_capable_agent() {
        use crate::lane::session_registry::{self, SessionMode};
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;

        let _state_dir = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let addr = insert_test_lane(&state, "vptest-cap", SessionMode::Tui).await;
        let lane = "vptest-cap/lead";

        // lane の agent は conversation（chat 可能）だが、**非 root に shell の session** を足す。
        let shell = session_registry::create(
            &addr.repo,
            "lead",
            "claude",
            "shell",
            SessionMode::Tui,
            false,
        )
        .expect("shell session 作成");

        // その session を chat にしようとすると、**その session の agent（shell）**で弾かれる。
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

        // 逆向き（chat → tui）は engine を問わず可能（tui は login shell に流し込むだけ）。
        // shell session は既に tui なので no-op Ok になることで「拒否されない」ことを示す。
        dispatch_repo_method(
            &state,
            "session_set_mode",
            serde_json::json!({ "lane": lane, "session": shell, "mode": "tui" }),
        )
        .await
        .expect("tui 方向は engine を問わず通る");
    }

    /// 実機統合: mode=chat の lane への conversation_submit が engine を lazy spawn し、ConversationEvent が
    /// `repo/conversation/data/{lane}/event` topic に届く repo 終端 round-trip を検証する。
    /// `cargo test -p vantage-point --ignored conversation_submit_roundtrip`（要 claude CLI）。
    #[tokio::test]
    #[ignore = "requires claude CLI + subscription"]
    async fn conversation_submit_roundtrip() {
        use crate::conversation::ConversationEvent;
        use crate::lane::session_registry::SessionMode;
        use crate::protocol::RepoMessage;
        use crate::repo::state::build_test_app_state;
        use crate::repo::unison_server::dispatch_repo_method;
        use std::time::Duration;

        let state = build_test_app_state().await;
        // doc 33: submit には mode=chat の lane が pool に要る。
        // repo 名はテスト固有にする — 実在 repo だと registry の会話 id が本物の
        // session id を返し、temp cwd との不整合で resume が失敗する。
        insert_test_lane(&state, "vptest-c1-rt", SessionMode::Gui).await;
        // conversation data は非 retained なので submit 前に subscribe。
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

        // 剥がしたら元プロンプトに完全復帰する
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
        // root の agent を agy に揃える（テスト用 FakeAgent を載せる）
        session_registry::create_root(&addr.repo, "lead", "claude", "agy", SessionMode::Gui)
            .unwrap();
        let root_key = session_registry::load(&addr.repo, "lead", "claude").root;
        // 非 root の補助タブを作成し、focused は非 root に向ける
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

        // root / side それぞれに FakeAgent を登録（pump 付きで replay も検証）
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

        // 1. session=None だが focused は side_key（非 root）→ 未読を混ぜない・fetcher も呼ばない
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

        // 2. 明示 root session へ submit → 未読 2 件の <system-reminder> が前置される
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

        // 3. ACP 控え replay を要求しても、TopicRouter に届く UserMessage に <system-reminder> は一切出ない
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

        // 4. Vpcode 向け record_user_message_if_transcriptless は素の prompt を書き、
        //    万一 replay_log に <system-reminder> が混入しても conversation_replay が剥がして配信する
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
        // 汚染された古いログ行も1件混ぜて防御的除去も証明する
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

        // sub lane を登録（root = Gui）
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
        // session=None かつ focused == root → sub lane の canonical wire address が返る
        assert_eq!(
            super::resolve_root_wire_agent(&state, &sub_addr, None)
                .await
                .as_deref(),
            Some("agent@myrepo/feat-x")
        );
        // 明示 Some(root_key) でも返る
        assert_eq!(
            super::resolve_root_wire_agent(&state, &sub_addr, Some(root_key))
                .await
                .as_deref(),
            Some("agent@myrepo/feat-x")
        );

        // 非 root を作って focus を移すと session=None も Some(side) も None になる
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
        // root を明示指定すれば引き続き許可
        assert_eq!(
            super::resolve_root_wire_agent(&state, &sub_addr, Some(root_key))
                .await
                .as_deref(),
            Some("agent@myrepo/feat-x")
        );

        // Tui mode の root には注入しない
        let tui_addr = insert_test_lane(&state, "tui-only", SessionMode::Tui).await;
        assert_eq!(
            super::resolve_root_wire_agent(&state, &tui_addr, None).await,
            None
        );
    }

    #[tokio::test]
    async fn query_wire_unread_with_fails_open_on_error_and_timeout() {
        use std::time::Duration;

        // 1. 両方エラー → (0, None)
        let (total, deleg) = super::query_wire_unread_with(
            "agent@vp",
            async { Err("daemon unreachable".to_string()) },
            async { Err("daemon unreachable".to_string()) },
            Duration::from_millis(50),
        )
        .await;
        assert_eq!(total, 0);
        assert_eq!(deleg, None);

        // 2. delegation 側だけタイムアウトしても unread 側の結果は活かされる
        let (total2, deleg2) = super::query_wire_unread_with(
            "agent@vp",
            async { Ok(serde_json::json!({ "total": 4 })) },
            std::future::pending::<Result<serde_json::Value, String>>(),
            Duration::from_millis(30),
        )
        .await;
        assert_eq!(total2, 4);
        assert_eq!(deleg2, None);

        // 3. 両方タイムアウトでも deadline 付近で (0, None) を返してブロックしない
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
}
