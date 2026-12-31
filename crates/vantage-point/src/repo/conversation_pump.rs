use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::broadcast;
use tokio::task::JoinHandle;

use crate::conversation::replay_log::{self, ReplayLogTap};
use crate::conversation::replay_source::{AttachFuture, ReplayAttach, ReplayPort};
use crate::conversation::{ConversationEvent, PromptSuggestions, SendQueue};
use crate::protocol::RepoMessage;
use crate::repo::session_title_watcher::SessionTitleHandle;
use crate::repo::topic_router::TopicRouter;

pub(crate) fn sanitize_conversation_event(event: ConversationEvent) -> Option<ConversationEvent> {
    match event {
        ConversationEvent::UserMessage { text } => {
            crate::conversation::transcript::clean_user_message_text(&text)
                .map(|text| ConversationEvent::UserMessage { text })
        }
        ConversationEvent::CodexHistory {
            thread_id,
            events,
            user_message_ids,
            in_flight,
            truncated,
        } => {
            let events = events
                .into_iter()
                .filter_map(sanitize_conversation_event)
                .collect();
            Some(ConversationEvent::CodexHistory {
                thread_id,
                events,
                user_message_ids,
                in_flight,
                truncated,
            })
        }
        other => Some(other),
    }
}

pub type HistoryRecovery = Arc<dyn Fn() + Send + Sync>;

#[cfg(test)]
pub fn spawn_lane_conversation_pump(
    lane: String,
    session: crate::lane::session_registry::SessionKey,
    rx: broadcast::Receiver<ConversationEvent>,
    topic_router: Arc<TopicRouter>,
    replay_log: Option<ReplayLogTap>,
    activity: Arc<std::sync::atomic::AtomicU64>,
    turn_active: Arc<std::sync::atomic::AtomicBool>,
) -> JoinHandle<()> {
    spawn_recovering_conversation_pump(
        lane,
        session,
        rx,
        topic_router,
        replay_log,
        activity,
        turn_active,
        None,
        None,
    )
}

/// session key を lane 名に埋めない — topic は per-lane で、session は message の別 field で運ぶ。
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn spawn_recovering_conversation_pump(
    lane: String,
    session: crate::lane::session_registry::SessionKey,
    rx: broadcast::Receiver<ConversationEvent>,
    topic_router: Arc<TopicRouter>,
    replay_log: Option<ReplayLogTap>,
    activity: Arc<std::sync::atomic::AtomicU64>,
    turn_active: Arc<std::sync::atomic::AtomicBool>,
    recover: Option<HistoryRecovery>,
    replay: Option<ReplayPort>,
) -> JoinHandle<()> {
    spawn_recovering_conversation_pump_with_title_watcher(
        lane,
        session,
        rx,
        topic_router,
        replay_log,
        activity,
        turn_active,
        recover,
        replay,
        None,
        None,
        None,
        None,
    )
}

/// `target = "vantage_point::engine"` へ付与する相関・種別メタデータ。
#[derive(Debug, Clone)]
pub(crate) struct EngineMetricContext {
    pub repo: String,
    pub lane: String,
    pub engine: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurnMetricEmission {
    TurnDone { elapsed_ms: Option<u64> },
    TurnErr { elapsed_ms: Option<u64> },
}

/// 1 ターンあたりのメトリクス状態機械（純粋構造）。
///
/// - Codex / ACP は失敗時に `Error -> TurnCompleted` を続けて送るため、`error_reported` で二重計上を防ぐ。
/// - `elapsed_ms` はそのターンの最初に観測した live event から終端までを測る（未観測時は `None` で省略）。
/// - replay 復旧（`in_flight = false`）や `Lagged` ではタイマーを破棄し、アイドル時間の混入を防ぐ。
#[derive(Debug, Default)]
struct TurnMetricsTracker {
    started_at: Option<std::time::Instant>,
    error_reported: bool,
}

impl TurnMetricsTracker {
    fn on_activity(&mut self, now: std::time::Instant) {
        if self.error_reported {
            self.error_reported = false;
            self.started_at = Some(now);
        } else if self.started_at.is_none() {
            self.started_at = Some(now);
        }
    }

    fn on_turn_completed(&mut self, now: std::time::Instant) -> Option<TurnMetricEmission> {
        if self.error_reported {
            self.error_reported = false;
            self.started_at = None;
            return None;
        }
        let elapsed_ms = self.started_at.take().map(|t| {
            u64::try_from(now.saturating_duration_since(t).as_millis()).unwrap_or(u64::MAX)
        });
        Some(TurnMetricEmission::TurnDone { elapsed_ms })
    }

    fn on_error(&mut self, now: std::time::Instant) -> Option<TurnMetricEmission> {
        if self.error_reported {
            return None;
        }
        self.error_reported = true;
        let elapsed_ms = self.started_at.take().map(|t| {
            u64::try_from(now.saturating_duration_since(t).as_millis()).unwrap_or(u64::MAX)
        });
        Some(TurnMetricEmission::TurnErr { elapsed_ms })
    }

    fn apply_event(
        &mut self,
        event: &ConversationEvent,
        replaying: bool,
        now: std::time::Instant,
    ) -> Option<TurnMetricEmission> {
        match event {
            ConversationEvent::ReplayEnd { in_flight: false }
            | ConversationEvent::CodexHistory {
                in_flight: false, ..
            } => {
                self.reset();
                None
            }
            _ if replaying => None,
            ConversationEvent::UserMessage { .. }
            | ConversationEvent::MessageChunk { .. }
            | ConversationEvent::ThoughtChunk { .. }
            | ConversationEvent::ToolCall { .. }
            | ConversationEvent::CodexMessage { .. } => {
                self.on_activity(now);
                None
            }
            ConversationEvent::TurnCompleted { .. } => self.on_turn_completed(now),
            // 上流の Error.message には会話本文や秘密が混ざり得るためログへ載せず、
            // 固定分類語（reason="engine_error"）だけを記録する。
            ConversationEvent::Error { .. } => self.on_error(now),
            _ => None,
        }
    }

    fn reset(&mut self) {
        self.started_at = None;
        self.error_reported = false;
    }
}

/// 裏セッションタイトル監視ハンドル付きの conversation pump 起動入口。
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_recovering_conversation_pump_with_title_watcher(
    lane: String,
    session: crate::lane::session_registry::SessionKey,
    rx: broadcast::Receiver<ConversationEvent>,
    topic_router: Arc<TopicRouter>,
    replay_log: Option<ReplayLogTap>,
    activity: Arc<std::sync::atomic::AtomicU64>,
    turn_active: Arc<std::sync::atomic::AtomicBool>,
    recover: Option<HistoryRecovery>,
    replay: Option<ReplayPort>,
    title_watcher: Option<Arc<SessionTitleHandle>>,
    context: Option<crate::conversation::ContextLink>,
    suggestions: Option<PromptSuggestions>,
    queue: Option<SendQueue>,
) -> JoinHandle<()> {
    spawn_recovering_conversation_pump_with_engine(
        lane,
        session,
        rx,
        topic_router,
        replay_log,
        activity,
        turn_active,
        recover,
        replay,
        title_watcher,
        context,
        suggestions,
        queue,
        None,
    )
}

/// `engine_ctx` 付きで起動し、`target = "vantage_point::engine"` へ turn 完了/エラー指標を出す。
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_recovering_conversation_pump_with_engine(
    lane: String,
    session: crate::lane::session_registry::SessionKey,
    mut rx: broadcast::Receiver<ConversationEvent>,
    topic_router: Arc<TopicRouter>,
    replay_log: Option<ReplayLogTap>,
    activity: Arc<std::sync::atomic::AtomicU64>,
    turn_active: Arc<std::sync::atomic::AtomicBool>,
    recover: Option<HistoryRecovery>,
    mut replay: Option<ReplayPort>,
    title_watcher: Option<Arc<SessionTitleHandle>>,
    context: Option<crate::conversation::ContextLink>,
    suggestions: Option<PromptSuggestions>,
    queue: Option<SendQueue>,
    engine_ctx: Option<EngineMetricContext>,
) -> JoinHandle<()> {
    let generation = topic_router.conversation_progress.begin(&lane, session);
    // 購読前の値は「変わった」と数えられない。task が動き出す前の候補を落とさないよう、先に購読する。
    let mut suggestions = suggestions.map(|s| (s.subscribe(), s));
    let mut queue = queue.map(|q| (q.subscribe(), q));
    tokio::spawn(async move {
        let mut tap = replay_log.map(ReplayTap::new);
        let mut replaying = false;
        let mut attaching: Option<AttachFuture> = None;
        let mut answered = replay.as_mut().and_then(|port| port.answered.take());
        // 控えを配り直す engine（ACP）の未回答カード。Claude は host が持つ。
        let mut cards = replay.is_some().then(OpenCards::default);
        let mut turn_metrics = TurnMetricsTracker::default();
        loop {
            let received = tokio::select! {
                // engine の出力を先に読む。控えに入らない event（`TurnCompleted` 等）は受け口の差し替えで落ち得るので、
                // 下の後始末で turn の状態を合わせる。
                biased;
                received = rx.recv() => received,
                request_id = next_answered(&mut answered) => {
                    if let Some(cards) = cards.as_mut() {
                        cards.answered.insert(request_id.clone());
                    }
                    Ok(ConversationEvent::PermissionCancelled { request_id })
                }
                // 会話の活動ではないので、活動時刻・進捗・turn の状態・控えには触れない。
                suggestions = suggestion_changed(&mut suggestions) => {
                    deliver_suggestion(&topic_router, &lane, session, &suggestions).await;
                    continue;
                }
                queue = queue_changed(&mut queue) => {
                    deliver_send_queue(&topic_router, &lane, session, &queue).await;
                    continue;
                }
                request = next_replay_request(&mut replay), if attaching.is_none() => {
                    match (request, replay.as_mut()) {
                        (Some(()), Some(port)) => {
                            while port.requests.try_recv().is_ok() {}
                            attaching = Some(port.source.attach());
                        }
                        _ => replay = None,
                    }
                    continue;
                }
                attached = poll_attach(&mut attaching), if attaching.is_some() => {
                    attaching = None;
                    if let Some(port) = replay.as_mut() {
                        while port.requests.try_recv().is_ok() {}
                    }
                    let init = replay.as_ref().and_then(|port| port.source.session_init());
                    let in_flight = attached.as_ref().ok().map(|attached| attached.in_flight);
                    if let (Ok(_), Some(cards)) = (&attached, cards.as_mut()) {
                        // カードは控えに入らないので、受け口ごと捨てる前に読み残しから拾う。
                        cards.drain(&mut rx);
                    }
                    let open = cards.as_ref().map(OpenCards::events).unwrap_or_default();
                    if let Some(next) =
                        deliver_replay(&topic_router, &lane, session, init, attached, open.clone()).await
                    {
                        rx = next;
                        replaying = false;
                        // 控えの真値に合わせる — 終わった turn を「実行中」のまま残すと idle の engine が寝かされない。
                        if let Some(in_flight) = in_flight {
                            // 控えを取ってから配り終えるまでに来た発話を、終わった turn と取り違えない。
                            let in_flight = in_flight
                                || replay.as_ref().is_some_and(|port| port.source.is_busy());
                            // 配ったカードは新しい受け口から来ても捨てるので、回答待ちはここで反映する。
                            turn_active.store(
                                in_flight || !open.is_empty(),
                                std::sync::atomic::Ordering::Relaxed,
                            );
                            if !in_flight {
                                settle_progress(&topic_router, &lane, session, generation);
                                turn_metrics.reset();
                            }
                            for card in &open {
                                topic_router
                                    .conversation_progress
                                    .observe_engine(&lane, session, generation, card);
                            }
                        }
                    }
                    continue;
                }
            };
            match received {
                Ok(raw_event) => {
                    let Some(event) = sanitize_conversation_event(raw_event) else {
                        continue;
                    };
                    if cards.as_mut().is_some_and(|cards| !cards.observe(&event)) {
                        continue;
                    }
                    topic_router
                        .conversation_progress
                        .observe_engine(&lane, session, generation, &event);
                    // ゲージの更新は会話の活動ではない（GUI を開き直しただけでも届く）。
                    if !matches!(event, ConversationEvent::ContextUsage { .. }) {
                        activity.store(
                            crate::conversation::engine::now_ms(),
                            std::sync::atomic::Ordering::Relaxed,
                        );
                    }
                    match &event {
                        ConversationEvent::ReplayStart => replaying = true,
                        ConversationEvent::ReplayEnd { in_flight } => {
                            replaying = false;
                            if !in_flight {
                                turn_metrics.reset();
                            }
                        }
                        ConversationEvent::CodexHistory {
                            in_flight: false, ..
                        } => {
                            turn_metrics.reset();
                        }
                        _ => {}
                    }
                    if !replaying && let Some(watcher) = title_watcher.as_ref() {
                        watcher.observe_live_event(&event);
                    }
                    if let Some(ctx) = engine_ctx.as_ref()
                        && let Some(em) =
                            turn_metrics.apply_event(&event, replaying, std::time::Instant::now())
                    {
                        match em {
                            TurnMetricEmission::TurnDone { elapsed_ms } => {
                                tracing::info!(
                                    target: "vantage_point::engine",
                                    repo = %ctx.repo,
                                    lane = %ctx.lane,
                                    session,
                                    engine = %ctx.engine,
                                    mode = "gui",
                                    event = "turn_done",
                                    elapsed_ms,
                                    "engine turn completed"
                                );
                            }
                            TurnMetricEmission::TurnErr { elapsed_ms } => {
                                tracing::warn!(
                                    target: "vantage_point::engine",
                                    repo = %ctx.repo,
                                    lane = %ctx.lane,
                                    session,
                                    engine = %ctx.engine,
                                    mode = "gui",
                                    event = "turn_err",
                                    reason = "engine_error",
                                    elapsed_ms,
                                    "engine turn error"
                                );
                            }
                        }
                    } else if engine_ctx.is_none() {
                        let _ =
                            turn_metrics.apply_event(&event, replaying, std::time::Instant::now());
                    }
                    if matches!(&event, ConversationEvent::TurnCompleted { .. }) && !replaying {
                        if let Some(watcher) = title_watcher.as_ref() {
                            let _ = watcher.on_turn_completed();
                        }
                        let lane = lane.clone();
                        let event = event.clone();
                        let at = activity.load(std::sync::atomic::Ordering::Relaxed);
                        // registry の load-modify-save を async worker で実行しない。
                        let result = tokio::task::spawn_blocking(move || {
                            persist_response_event(
                                &crate::config::vp_state_dir(),
                                &lane,
                                session,
                                &event,
                                at,
                                false,
                            )
                        })
                        .await;
                        if !matches!(result, Ok(Ok(_))) {
                            tracing::warn!("response timestamp could not be saved: {result:?}");
                        }
                    }
                    if let Some(active) = turn_activity_of(&event) {
                        turn_active.store(active, std::sync::atomic::Ordering::Relaxed);
                    }
                    if let Some(tap) = tap.as_mut() {
                        tap.on_event(&event);
                    }
                    let context_breakdown = context
                        .as_ref()
                        .and_then(|link| link.snapshot())
                        // 保持した値が先に進んでいたら添えない（その値の event が後から届く）。
                        .filter(|latest| latest.event() == event)
                        .map(|latest| latest.categories)
                        .unwrap_or_default();
                    topic_router
                        .route(RepoMessage::ConversationEvent {
                            lane: lane.clone(),
                            session,
                            event,
                            context_breakdown,
                            checkpoint: None,
                        })
                        .await;
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!(
                        "lane conversation pump lagged: {n} events dropped (lane={lane}#{session})"
                    );
                    turn_metrics.reset();
                    if let Some(recover) = &recover {
                        rx = rx.resubscribe();
                        recover();
                    } else if let (Some(port), None) = (replay.as_ref(), attaching.as_ref()) {
                        attaching = Some(port.source.attach());
                    }
                }
                Err(broadcast::error::RecvError::Closed) => {
                    if let Some(tap) = tap.as_mut() {
                        tap.flush();
                    }
                    tracing::debug!(
                        "lane conversation pump 終了 (host dropped, lane={lane}#{session})"
                    );
                    break;
                }
            }
        }
    })
}

/// 控えに入らない未回答カード。
///
/// 受け口を差し替えると、控えを取った後の event は古い受け口と新しい受け口の両方から届く。
/// 配った要求・答えた要求の id で、2 度目を見分ける。
#[derive(Default)]
struct OpenCards {
    open: Vec<(String, ConversationEvent)>,
    answered: std::collections::HashSet<String>,
}

impl OpenCards {
    /// 配らなくてよい event（もう配った要求・答えた要求）なら false。
    fn observe(&mut self, event: &ConversationEvent) -> bool {
        match event {
            ConversationEvent::Question { request_id, .. }
            | ConversationEvent::PermissionRequest { request_id, .. } => {
                if self.answered.contains(request_id)
                    || self.open.iter().any(|(id, _)| id == request_id)
                {
                    return false;
                }
                self.open.push((request_id.clone(), event.clone()));
            }
            ConversationEvent::PermissionCancelled { request_id } => {
                self.open.retain(|(id, _)| id != request_id);
            }
            // ACP の host は turn を閉じる前に、答えていない要求をすべて取り消す。
            ConversationEvent::TurnCompleted { .. } | ConversationEvent::EngineExited { .. } => {
                self.open.clear();
            }
            _ => {}
        }
        true
    }

    fn drain(&mut self, rx: &mut broadcast::Receiver<ConversationEvent>) {
        loop {
            match rx.try_recv() {
                Ok(event) => {
                    self.observe(&event);
                }
                Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                Err(_) => return,
            }
        }
    }

    fn events(&self) -> Vec<ConversationEvent> {
        self.open.iter().map(|(_, event)| event.clone()).collect()
    }
}

async fn next_answered(
    answered: &mut Option<tokio::sync::mpsc::UnboundedReceiver<String>>,
) -> String {
    if let Some(rx) = answered
        && let Some(request_id) = rx.recv().await
    {
        return request_id;
    }
    std::future::pending().await
}

type SuggestionFeed = (
    tokio::sync::watch::Receiver<crate::conversation::Offer>,
    PromptSuggestions,
);

/// 候補が変わる（取り下げを含む）まで待つ。`suggestions` が送信側も持つので、待ちは閉じない。
async fn suggestion_changed(feed: &mut Option<SuggestionFeed>) -> PromptSuggestions {
    if let Some((rx, suggestions)) = feed
        && rx.changed().await.is_ok()
    {
        return suggestions.clone();
    }
    std::future::pending().await
}

/// 今の候補を配る（`null` は取り下げ）。配る直前に順番を取って読むので、古い値が新しい値を追い越さない。
pub(crate) async fn deliver_suggestion(
    topic_router: &TopicRouter,
    lane: &str,
    session: crate::lane::session_registry::SessionKey,
    suggestions: &PromptSuggestions,
) {
    let _delivery = suggestions.delivery().await;
    topic_router
        .route(RepoMessage::PromptSuggestion {
            lane: lane.to_string(),
            session,
            suggestion: suggestions.current(),
        })
        .await;
}

type QueueFeed = (
    tokio::sync::watch::Receiver<crate::conversation::QueueState>,
    SendQueue,
);

/// 待っている発話が変わるまで待つ。`queue` が送信側も持つので、待ちは閉じない。
async fn queue_changed(feed: &mut Option<QueueFeed>) -> SendQueue {
    if let Some((rx, queue)) = feed
        && rx.changed().await.is_ok()
    {
        return queue.clone();
    }
    std::future::pending().await
}

/// 今待っている発話を配る。順序の守り方は [`deliver_suggestion`] と同じ。
pub(crate) async fn deliver_send_queue(
    topic_router: &TopicRouter,
    lane: &str,
    session: crate::lane::session_registry::SessionKey,
    queue: &SendQueue,
) {
    let _delivery = queue.delivery().await;
    let snapshot = queue.snapshot();
    topic_router
        .route(RepoMessage::ClaudeSendQueue {
            lane: lane.to_string(),
            session,
            queued: snapshot.queued,
            withdrawn: snapshot.withdrawn,
            turn_starts: snapshot.turn_starts,
        })
        .await;
}

async fn next_replay_request(replay: &mut Option<ReplayPort>) -> Option<()> {
    match replay {
        Some(port) => port.requests.recv().await,
        None => std::future::pending().await,
    }
}

async fn poll_attach(attaching: &mut Option<AttachFuture>) -> Result<ReplayAttach, String> {
    match attaching {
        Some(future) => future.await,
        None => std::future::pending().await,
    }
}

/// `attach()` 失敗時は何も流さない — `ReplayStart` を見た GUI が出ている会話まで消すため。
/// 流す処理は別 task に預けて待つ。pump は abort され得るので、直接 route すると `ReplayEnd` が出ないことがある。
async fn deliver_replay(
    topic_router: &Arc<TopicRouter>,
    lane: &str,
    session: crate::lane::session_registry::SessionKey,
    session_init: Option<ConversationEvent>,
    attached: Result<ReplayAttach, String>,
    open_cards: Vec<ConversationEvent>,
) -> Option<broadcast::Receiver<ConversationEvent>> {
    let ReplayAttach {
        events,
        in_flight,
        truncated,
        rx,
    } = match attached {
        Ok(attached) => attached,
        Err(message) => {
            tracing::warn!(
                "conversation replay: 履歴を取れません (lane={lane}#{session}): {message}"
            );
            return None;
        }
    };
    let mut batch = replay_batch(session_init, events, in_flight, truncated);
    batch.extend(open_cards);
    let batch_events = batch.len();
    let router = Arc::clone(topic_router);
    let target = lane.to_string();
    let delivery = tokio::spawn(async move {
        for event in batch {
            router
                .route(RepoMessage::ConversationEvent {
                    lane: target.clone(),
                    session,
                    event,
                    context_breakdown: Vec::new(),
                    checkpoint: None,
                })
                .await;
        }
    });
    if let Err(e) = delivery.await {
        tracing::warn!(
            "conversation replay: 配送の task が落ちました (lane={lane}#{session}): {e}"
        );
    }
    tracing::info!(
        "conversation replay（host の控え）: 配送 batch_events={batch_events} truncated={truncated} in_flight={in_flight} lane={lane}#{session}"
    );
    Some(rx)
}

/// すでに終端（待ち / 停止）なら触らない — turn の後に届いた `vp now` の自己申告を消さないため。
fn settle_progress(
    topic_router: &Arc<TopicRouter>,
    lane: &str,
    session: crate::lane::session_registry::SessionKey,
    generation: u64,
) {
    use crate::conversation::progress::ProgressPhase;
    let phase = topic_router
        .conversation_progress
        .view(lane, session)
        .map(|view| view.phase);
    if matches!(
        phase,
        Some(ProgressPhase::Working | ProgressPhase::Requesting)
    ) {
        topic_router.conversation_progress.observe_engine(
            lane,
            session,
            generation,
            &ConversationEvent::TurnCompleted {
                session_id: String::new(),
                cost_usd: None,
                context_tokens: None,
                context_window: None,
            },
        );
    }
}

fn replay_batch(
    session_init: Option<ConversationEvent>,
    events: Vec<ConversationEvent>,
    in_flight: bool,
    truncated: bool,
) -> Vec<ConversationEvent> {
    let mut batch = Vec::with_capacity(events.len() + 4);
    // `ReplayStart` を見て GUI が会話表示を消すので、`SessionInit` はその後に置く
    batch.push(ConversationEvent::ReplayStart);
    batch.extend(session_init);
    if truncated {
        batch.push(ConversationEvent::Notice {
            message: "会話が長いため、古い部分と長い出力の一部を省いて表示しています".to_string(),
        });
    }
    batch.extend(events.into_iter().filter_map(sanitize_conversation_event));
    batch.push(ConversationEvent::ReplayEnd { in_flight });
    batch
}

fn persist_response_event(
    base: &Path,
    lane: &str,
    session: crate::lane::session_registry::SessionKey,
    event: &ConversationEvent,
    at: u64,
    replaying: bool,
) -> std::io::Result<bool> {
    if replaying {
        return Ok(false);
    }
    let ConversationEvent::TurnCompleted { session_id, .. } = event else {
        return Ok(false);
    };
    let Some(addr) = crate::repo::lane::parse_address(lane) else {
        return Ok(false);
    };
    crate::lane::session_registry::record_response_in(
        base, &addr.repo, &addr.name, session, session_id, at,
    )
}

/// tool 実行中の engine は event を出さないので、活動時刻だけでは暇と区別できない（idle teardown の guard）。
/// `Question` / `PermissionRequest` は答える先が消えては困るので実行中に倒す。
fn turn_activity_of(event: &ConversationEvent) -> Option<bool> {
    match event {
        ConversationEvent::CodexInteractions { requests }
            if requests
                .iter()
                .any(crate::conversation::codex_host::waits_for_user) =>
        {
            Some(true)
        }
        ConversationEvent::CodexHistory { in_flight, .. } => Some(*in_flight),
        ConversationEvent::TurnCompleted { .. }
        | ConversationEvent::Error { .. }
        | ConversationEvent::EngineExited { .. } => Some(false),
        ConversationEvent::UserMessage { .. }
        | ConversationEvent::MessageChunk { .. }
        | ConversationEvent::CodexMessage { .. }
        | ConversationEvent::ThoughtChunk { .. }
        | ConversationEvent::ToolCall { .. }
        | ConversationEvent::ToolCallUpdate { .. }
        | ConversationEvent::SubagentMessage { .. }
        | ConversationEvent::Plan { .. }
        | ConversationEvent::Question { .. }
        | ConversationEvent::PermissionRequest { .. } => Some(true),
        _ => None,
    }
}

struct ReplayTap {
    tap: ReplayLogTap,
    base: PathBuf,
    pending: String,
}

impl ReplayTap {
    fn new(tap: ReplayLogTap) -> Self {
        Self {
            tap,
            base: crate::config::vp_state_dir(),
            pending: String::new(),
        }
    }

    fn on_event(&mut self, event: &ConversationEvent) {
        tap_event(&self.base, &self.tap, &mut self.pending, event);
    }

    fn flush(&mut self) {
        flush_pending(&self.base, &self.tap, &mut self.pending);
    }
}

/// `SessionInit` は eager resume で live 再発火するので記録しない（二重化）。replay マーカーも記録すると二重 clear になる。
/// 今だけの表示（`NowLine` / `EngineStatus` / `ThinkingTokens` / `TurnOutcome` / `ShellTask` など）も記録しない。
/// 再生すると、終わったことを今のこととして見せる。
fn tap_event(base: &Path, tap: &ReplayLogTap, pending: &mut String, event: &ConversationEvent) {
    match event {
        ConversationEvent::MessageChunk { text } => pending.push_str(text),
        ConversationEvent::TurnCompleted { .. } => {
            flush_pending(base, tap, pending);
            persist(base, tap, event);
            if let Err(e) = replay_log::truncate_if_needed_in(
                base,
                &tap.repo,
                &tap.label,
                replay_log::MAX_BYTES,
            ) {
                tracing::warn!(
                    "conversation replay-log truncate に失敗（label={}）: {e}",
                    tap.label
                );
            }
        }
        ConversationEvent::ToolCall { .. }
        | ConversationEvent::ToolCallUpdate { .. }
        | ConversationEvent::Plan { .. } => {
            flush_pending(base, tap, pending);
            persist(base, tap, event);
        }
        _ => {}
    }
}

fn flush_pending(base: &Path, tap: &ReplayLogTap, pending: &mut String) {
    if pending.is_empty() {
        return;
    }
    let event = ConversationEvent::MessageChunk {
        text: std::mem::take(pending),
    };
    persist(base, tap, &event);
}

fn persist(base: &Path, tap: &ReplayLogTap, event: &ConversationEvent) {
    if let Err(e) = replay_log::append_in(base, &tap.repo, &tap.label, event) {
        tracing::warn!(
            "conversation replay-log 追記に失敗（label={}）: {e}",
            tap.label
        );
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn interactions_keep_host_alive_while_waiting_for_user() {
        let request = crate::conversation::event::CodexInteraction {
            elicitation: None,
            cancel_on_deny: None,
            item_id: None,
            request_id: "codex:test:1".into(),
            kind: "question".into(),
            title: "質問".into(),
            details: String::new(),
            questions: vec![],
            blocking: true,
            can_accept: true,
        };
        assert_eq!(
            turn_activity_of(&ConversationEvent::CodexInteractions {
                requests: vec![request]
            }),
            Some(true)
        );
        assert_eq!(
            turn_activity_of(&ConversationEvent::CodexInteractions { requests: vec![] }),
            None
        );
    }

    #[tokio::test]
    async fn lag_discards_stale_deltas_and_requests_ordered_history() {
        let router = Arc::new(TopicRouter::new());
        let (tx, rx) = broadcast::channel(2);
        let (_, mut events) = router
            .subscribe("repo/conversation/data/vp~root/event")
            .await;
        for _ in 0..4 {
            tx.send(ConversationEvent::MessageChunk {
                text: "古い差分".into(),
            })
            .unwrap();
        }
        let active = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let recovery = Arc::new(move || {
            tx.send(ConversationEvent::CodexHistory {
                thread_id: "t".into(),
                events: vec![],
                user_message_ids: vec![],
                in_flight: false,
                truncated: false,
            })
            .unwrap();
        });
        let pump = spawn_recovering_conversation_pump(
            "vp/root".into(),
            2,
            rx,
            router,
            None,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            active.clone(),
            Some(recovery),
            None,
        );
        let (_, message) = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .unwrap()
            .unwrap();
        pump.abort();
        assert!(matches!(
            message,
            RepoMessage::ConversationEvent {
                event: ConversationEvent::CodexHistory { .. },
                ..
            }
        ));
        assert!(!active.load(std::sync::atomic::Ordering::Relaxed));
    }

    /// GUI を開き直すと Context を取り直す。それを会話の活動に数えると、止まった lane が動いて見える。
    #[tokio::test]
    async fn context_usage_is_not_conversation_activity() {
        let router = Arc::new(TopicRouter::new());
        let (_id, mut events) = router
            .subscribe("repo/conversation/data/vp~root/event")
            .await;
        let (tx, rx) = broadcast::channel(16);
        let activity = Arc::new(std::sync::atomic::AtomicU64::new(7));
        let _pump = spawn_lane_conversation_pump(
            "vp/root".into(),
            1,
            rx,
            router,
            None,
            Arc::clone(&activity),
            Default::default(),
        );
        tx.send(ConversationEvent::ContextUsage {
            context_tokens: 1,
            context_window: 2,
            turn_usage: None,
        })
        .unwrap();
        tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(activity.load(std::sync::atomic::Ordering::Relaxed), 7);
    }

    #[tokio::test]
    async fn test_pump_routes_conversation_event_to_per_lane_topic() {
        let router = Arc::new(TopicRouter::new());
        let (tx, rx) = broadcast::channel::<ConversationEvent>(16);

        // conversation data は非 retained なので route 前に subscribe が要る。
        let (_id, mut srx) = router
            .subscribe("repo/conversation/data/vp~root/event")
            .await;

        let activity = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let turn_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _h = spawn_lane_conversation_pump(
            "vp/root".to_string(),
            2,
            rx,
            router.clone(),
            None,
            Arc::clone(&activity),
            Arc::clone(&turn_active),
        );

        tx.send(ConversationEvent::MessageChunk {
            text: "hello".to_string(),
        })
        .expect("send");

        let (topic, msg) = tokio::time::timeout(Duration::from_secs(1), srx.recv())
            .await
            .expect("timeout")
            .expect("recv");
        assert!(
            activity.load(std::sync::atomic::Ordering::Relaxed) > 0,
            "pump 通過で last_activity が bump されること"
        );
        assert!(
            turn_active.load(std::sync::atomic::Ordering::Relaxed),
            "MessageChunk 通過で turn_active が立つこと"
        );
        assert_eq!(topic, "repo/conversation/data/vp~root/event");
        match msg {
            RepoMessage::ConversationEvent {
                lane,
                session,
                event,
                ..
            } => {
                assert_eq!(lane, "vp/root");
                assert_eq!(session, 2, "session は message の別 field で運ぶ");
                assert_eq!(
                    event,
                    ConversationEvent::MessageChunk {
                        text: "hello".into()
                    }
                );
            }
            other => panic!("想定外の message: {other:?}"),
        }
    }

    #[test]
    fn response_time_persists_only_live_completions_for_the_current_session() {
        use crate::lane::session_registry as registry;
        let tmp = tempfile::tempdir().unwrap();
        registry::set_conversation_in(
            tmp.path(),
            "test",
            "lead",
            "claude",
            1,
            Some("response-test"),
        )
        .unwrap();
        let event = ConversationEvent::TurnCompleted {
            session_id: "response-test".into(),
            cost_usd: None,
            context_tokens: None,
            context_window: None,
        };
        assert!(
            !persist_response_event(tmp.path(), "test/lane/lead", 1, &event, 1000, true).unwrap()
        );
        assert!(
            persist_response_event(tmp.path(), "test/lane/lead", 1, &event, 1000, false).unwrap()
        );
        assert!(
            !persist_response_event(
                tmp.path(),
                "test/lane/lead",
                1,
                &ConversationEvent::MessageChunk {
                    text: "tool progress".into()
                },
                2000,
                false
            )
            .unwrap()
        );
        assert!(
            !persist_response_event(tmp.path(), "test/lane/lead", 2, &event, 3000, false).unwrap()
        );
        assert_eq!(
            registry::load_in(tmp.path(), "test", "lead", "claude").sessions[0].response_at(),
            Some(1000)
        );
        registry::set_conversation_in(
            tmp.path(),
            "test",
            "lead",
            "claude",
            1,
            Some("next-conversation"),
        )
        .unwrap();
        assert!(
            !persist_response_event(tmp.path(), "test/lane/lead", 1, &event, 4000, false).unwrap()
        );
        assert_eq!(
            registry::load_in(tmp.path(), "test", "lead", "claude").sessions[0].response_at(),
            None
        );
    }

    #[test]
    fn turn_metrics_deduplicates_codex_error_then_completed() {
        let t0 = std::time::Instant::now();
        let t1 = t0 + std::time::Duration::from_millis(120);
        let t2 = t0 + std::time::Duration::from_millis(130);
        let t3 = t0 + std::time::Duration::from_millis(200);
        let t4 = t0 + std::time::Duration::from_millis(350);

        let mut tracker = TurnMetricsTracker::default();
        tracker.on_activity(t0);
        assert_eq!(
            tracker.on_error(t1),
            Some(TurnMetricEmission::TurnErr {
                elapsed_ms: Some(120),
            })
        );
        // 連続 Error と後続 TurnCompleted は二重計上しない。
        assert_eq!(tracker.on_error(t2), None);
        assert_eq!(tracker.on_turn_completed(t2), None);

        // 次ターンは新しい開始時刻から計測する。
        tracker.on_activity(t3);
        assert_eq!(
            tracker.on_turn_completed(t4),
            Some(TurnMetricEmission::TurnDone {
                elapsed_ms: Some(150),
            })
        );
    }

    #[test]
    fn turn_metrics_reset_drops_stale_start_time_and_omits_unknown_elapsed() {
        let t0 = std::time::Instant::now();
        let t1 = t0 + std::time::Duration::from_secs(600);
        let t2 = t1 + std::time::Duration::from_millis(80);

        let mut tracker = TurnMetricsTracker::default();
        tracker.on_activity(t0);
        // lag / replay(in_flight=false) 復旧で古い開始時刻を破棄する。
        tracker.reset();
        // 開始時刻不明の終端は elapsed_ms=None（0 にしない）。
        assert_eq!(
            tracker.on_turn_completed(t1),
            Some(TurnMetricEmission::TurnDone { elapsed_ms: None })
        );
        tracker.on_activity(t1);
        assert_eq!(
            tracker.on_turn_completed(t2),
            Some(TurnMetricEmission::TurnDone {
                elapsed_ms: Some(80),
            })
        );
    }

    #[test]
    fn turn_metrics_resets_on_replay_end_and_codex_history_idle() {
        let t0 = std::time::Instant::now();
        let t1 = t0 + std::time::Duration::from_secs(300);
        let t2 = t1 + std::time::Duration::from_millis(90);

        let mut tracker = TurnMetricsTracker::default();
        tracker.apply_event(
            &ConversationEvent::MessageChunk { text: "a".into() },
            false,
            t0,
        );
        // ReplayEnd { in_flight: false } (replaying=true で届く経路) で reset。
        assert_eq!(
            tracker.apply_event(&ConversationEvent::ReplayEnd { in_flight: false }, true, t1),
            None
        );
        tracker.apply_event(
            &ConversationEvent::MessageChunk { text: "b".into() },
            false,
            t1,
        );
        assert_eq!(
            tracker.apply_event(
                &ConversationEvent::TurnCompleted {
                    session_id: "s".into(),
                    cost_usd: None,
                    context_tokens: None,
                    context_window: None,
                },
                false,
                t2
            ),
            Some(TurnMetricEmission::TurnDone {
                elapsed_ms: Some(90),
            })
        );

        // CodexHistory { in_flight: false } は error_reported も解除する。
        tracker.apply_event(
            &ConversationEvent::Error {
                message: "boom".into(),
            },
            false,
            t2,
        );
        assert_eq!(
            tracker.apply_event(
                &ConversationEvent::CodexHistory {
                    thread_id: "t".into(),
                    events: vec![],
                    user_message_ids: vec![],
                    in_flight: false,
                    truncated: false,
                },
                false,
                t2,
            ),
            None
        );
        assert_eq!(
            tracker.apply_event(
                &ConversationEvent::TurnCompleted {
                    session_id: "s".into(),
                    cost_usd: None,
                    context_tokens: None,
                    context_window: None,
                },
                false,
                t2,
            ),
            Some(TurnMetricEmission::TurnDone { elapsed_ms: None })
        );
    }

    #[test]
    fn turn_activity_tracks_work_until_terminator() {
        use ConversationEvent as E;
        for e in [
            E::MessageChunk { text: "x".into() },
            E::CodexMessage {
                item_id: "turn/message".into(),
                text: "x".into(),
                questions: Vec::new(),
                append: true,
            },
            E::ThoughtChunk { text: "x".into() },
            E::UserMessage { text: "x".into() },
        ] {
            assert_eq!(turn_activity_of(&e), Some(true), "作業 event: {e:?}");
        }
        for e in [
            E::TurnCompleted {
                session_id: "s".into(),
                cost_usd: None,
                context_tokens: None,
                context_window: None,
            },
            E::Error {
                message: "x".into(),
            },
            E::EngineExited {
                message: "x".into(),
            },
        ] {
            assert_eq!(turn_activity_of(&e), Some(false), "終端 event: {e:?}");
        }
        assert_eq!(turn_activity_of(&E::NowLine { text: "x".into() }), None);
        assert_eq!(turn_activity_of(&E::ReplayEnd { in_flight: false }), None);
    }

    #[test]
    fn tap_coalesces_chunks_and_preserves_order() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let tap = ReplayLogTap {
            repo: "vp".to_string(),
            label: "root#2".to_string(),
        };
        let mut pending = String::new();

        for part in ["Hel", "lo, ", "world"] {
            tap_event(
                tmp.path(),
                &tap,
                &mut pending,
                &ConversationEvent::MessageChunk {
                    text: part.to_string(),
                },
            );
        }
        assert!(
            replay_log::load_in(tmp.path(), "vp", "root#2").is_empty(),
            "chunk はまだ flush されていない"
        );

        tap_event(
            tmp.path(),
            &tap,
            &mut pending,
            &ConversationEvent::ToolCall {
                id: "t1".to_string(),
                name: "Bash".to_string(),
                input: serde_json::json!({"command": "ls"}),
            },
        );
        tap_event(
            tmp.path(),
            &tap,
            &mut pending,
            &ConversationEvent::TurnCompleted {
                session_id: "s".to_string(),
                cost_usd: None,
                context_tokens: None,
                context_window: None,
            },
        );

        let events = replay_log::load_in(tmp.path(), "vp", "root#2");
        assert_eq!(
            events,
            vec![
                ConversationEvent::MessageChunk {
                    text: "Hello, world".to_string()
                },
                ConversationEvent::ToolCall {
                    id: "t1".to_string(),
                    name: "Bash".to_string(),
                    input: serde_json::json!({"command": "ls"}),
                },
                ConversationEvent::TurnCompleted {
                    session_id: "s".to_string(),
                    cost_usd: None,
                    context_tokens: None,
                    context_window: None,
                },
            ],
            "coalesced 1 本 → ToolCall → TurnCompleted の順"
        );
    }

    #[test]
    fn tap_skips_non_recorded_events_and_flush_on_close() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let tap = ReplayLogTap {
            repo: "vp".to_string(),
            label: "root".to_string(),
        };
        let mut pending = String::new();

        tap_event(
            tmp.path(),
            &tap,
            &mut pending,
            &ConversationEvent::MessageChunk {
                text: "keep".to_string(),
            },
        );
        tap_event(
            tmp.path(),
            &tap,
            &mut pending,
            &ConversationEvent::ThoughtChunk {
                text: "secret thinking".to_string(),
            },
        );
        tap_event(
            tmp.path(),
            &tap,
            &mut pending,
            &ConversationEvent::Error {
                message: "transient".to_string(),
            },
        );
        for volatile in [
            serde_json::json!({"kind": "engine_status", "status": "requesting"}),
            serde_json::json!({"kind": "thinking_tokens", "estimated_tokens": 9}),
            serde_json::json!({"kind": "turn_outcome", "duration_ms": 5}),
            serde_json::json!({"kind": "shell_task", "task_id": "b1", "status": "running"}),
        ] {
            let event = serde_json::from_value(volatile).unwrap();
            tap_event(tmp.path(), &tap, &mut pending, &event);
        }
        assert!(
            replay_log::load_in(tmp.path(), "vp", "root").is_empty(),
            "記録対象が来るまで何も書かれない"
        );

        flush_pending(tmp.path(), &tap, &mut pending);
        assert_eq!(
            replay_log::load_in(tmp.path(), "vp", "root"),
            vec![ConversationEvent::MessageChunk {
                text: "keep".to_string()
            }],
            "記録しない event は残さず、貯めた本文だけ flush される"
        );
    }

    use crate::conversation::acp_host::testing::{FakeAgent, Script, agent_text, user_text};
    use crate::conversation::acp_host::{AcpAgentHost, AcpEngine, AcpHostConfig};
    use crate::conversation::replay_source::{ReplayRequester, ReplaySource};

    const TOPIC: &str = "repo/conversation/data/vp~root/event";

    #[derive(Default)]
    struct Screen {
        lines: Vec<(char, String)>,
    }

    impl Screen {
        fn apply(&mut self, event: &ConversationEvent) {
            match event {
                ConversationEvent::ReplayStart => self.lines.clear(),
                ConversationEvent::UserMessage { text } => self.lines.push(('U', text.clone())),
                ConversationEvent::MessageChunk { text } => match self.lines.last_mut() {
                    Some(('A', last)) => last.push_str(text),
                    _ => self.lines.push(('A', text.clone())),
                },
                _ => {}
            }
        }

        fn answers(&self) -> String {
            self.lines
                .iter()
                .filter(|(who, _)| *who == 'A')
                .map(|(_, text)| text.as_str())
                .collect()
        }

        fn count_user(&self, text: &str) -> usize {
            self.lines
                .iter()
                .filter(|(who, line)| *who == 'U' && line == text)
                .count()
        }
    }

    async fn next_event(
        topic: &mut tokio::sync::mpsc::Receiver<(String, RepoMessage)>,
    ) -> ConversationEvent {
        let (_, message) = tokio::time::timeout(Duration::from_secs(5), topic.recv())
            .await
            .expect("topic の event を待ち切れない")
            .expect("topic open");
        match message {
            RepoMessage::ConversationEvent { event, .. } => event,
            other => panic!("想定外の message: {other:?}"),
        }
    }

    #[tokio::test]
    async fn redelivery_in_the_middle_of_a_turn_neither_drops_nor_repeats() {
        let _state = crate::test_env::state_dir_async().await;
        let (agent, connector) = FakeAgent::new(Script {
            replay: vec![user_text("前の発話"), agent_text("前の答え")],
            ..Script::default()
        });
        let host = AcpAgentHost::spawn_with(
            AcpHostConfig {
                engine: AcpEngine::Agy,
                cwd: "/tmp/vp-acp".into(),
                repo: "vptest-acp-pump".into(),
                lane: "lead".into(),
                lane_label: "lead".into(),
                session_key: 1,
                session_id: Some("sess-1".into()),
                config_intent: Vec::new(),
                additional_directories: Vec::new(),
            },
            connector,
        )
        .expect("起動");
        let router = Arc::new(TopicRouter::new());
        let (_id, mut topic) = router.subscribe(TOPIC).await;
        let _pump = spawn_recovering_conversation_pump(
            "vp/root".into(),
            2,
            host.subscribe(),
            router.clone(),
            None,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
            None,
            host.take_replay_port(),
        );

        assert!(host.request_replay());
        host.submit("今の発話").await.expect("submit");
        agent.wait_for("session/prompt").await;
        for i in 0..10 {
            agent.update(agent_text(&i.to_string()));
            if i % 3 == 1 {
                host.request_replay();
            }
            tokio::task::yield_now().await;
        }
        agent.end_turn();

        let mut screen = Screen::default();
        let mut replays = 0;
        let mut in_replay = false;
        loop {
            let event = next_event(&mut topic).await;
            screen.apply(&event);
            match event {
                ConversationEvent::ReplayStart => {
                    assert!(!in_replay, "配り直しが入れ子になった");
                    in_replay = true;
                    replays += 1;
                }
                ConversationEvent::ReplayEnd { .. } => {
                    assert!(in_replay, "ReplayStart の無い ReplayEnd");
                    in_replay = false;
                }
                ConversationEvent::TurnCompleted { .. } => {
                    assert!(!in_replay, "配り直しの途中に turn の終わりが割り込んだ");
                    break;
                }
                _ => {}
            }
        }
        assert!(replays >= 1, "少なくとも 1 回は配り直している");
        assert_eq!(screen.answers(), "前の答え0123456789", "{:?}", screen.lines);
        assert_eq!(screen.count_user("前の発話"), 1, "{:?}", screen.lines);
        assert!(screen.count_user("今の発話") <= 1, "{:?}", screen.lines);

        host.request_replay();
        let mut last_in_flight = None;
        while let Ok(Some((_, RepoMessage::ConversationEvent { event, .. }))) =
            tokio::time::timeout(Duration::from_millis(300), topic.recv()).await
        {
            screen.apply(&event);
            if let ConversationEvent::ReplayEnd { in_flight } = event {
                last_in_flight = Some(in_flight);
            }
        }
        assert_eq!(last_in_flight, Some(false), "turn は終わっている");
        assert_eq!(
            screen.lines,
            [
                ('U', "前の発話".to_string()),
                ('A', "前の答え".to_string()),
                ('U', "今の発話".to_string()),
                ('A', "0123456789".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn prompt_sent_right_after_opening_survives_the_redelivery() {
        let _state = crate::test_env::state_dir_async().await;
        let (agent, connector) = FakeAgent::new(Script {
            replay: vec![user_text("前の発話"), agent_text("前の答え")],
            config: serde_json::from_value(serde_json::json!([
                {"id": "mode", "name": "Mode", "type": "select", "currentValue": "build",
                 "options": [{"value": "build", "name": "build"}, {"value": "plan", "name": "plan"}]}
            ]))
            .unwrap(),
            hold_config: true,
            ..Script::default()
        });
        let host = AcpAgentHost::spawn_with(
            AcpHostConfig {
                engine: AcpEngine::Agy,
                cwd: "/tmp/vp-acp".into(),
                repo: "vptest-acp-early".into(),
                lane: "lead".into(),
                lane_label: "lead".into(),
                session_key: 1,
                session_id: Some("sess-1".into()),
                config_intent: vec![("mode".into(), "plan".into())],
                additional_directories: Vec::new(),
            },
            connector,
        )
        .expect("起動");
        let router = Arc::new(TopicRouter::new());
        let (_id, mut topic) = router.subscribe(TOPIC).await;
        let _pump = spawn_recovering_conversation_pump(
            "vp/root".into(),
            2,
            host.subscribe(),
            router.clone(),
            None,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
            None,
            host.take_replay_port(),
        );

        assert!(host.request_replay());
        host.submit("開いた直後の発話").await.expect("submit");

        let mut screen = Screen::default();
        let in_flight = loop {
            let event = next_event(&mut topic).await;
            screen.apply(&event);
            if let ConversationEvent::ReplayEnd { in_flight } = event {
                break in_flight;
            }
        };
        assert_eq!(
            screen.lines.last(),
            Some(&('U', "開いた直後の発話".to_string())),
            "配り直しに、まだ送っていない発話が出る: {:?}",
            screen.lines
        );
        assert!(in_flight, "これから turn が走るので「応答中」のまま");
        assert!(
            !agent.methods().iter().any(|m| m == "session/prompt"),
            "この時点では、発話はまだ engine に送られていない"
        );

        agent.release_config();
        agent.wait_for("session/prompt").await;
        agent.update(agent_text("今の答え"));
        agent.end_turn();
        loop {
            let event = next_event(&mut topic).await;
            screen.apply(&event);
            if matches!(event, ConversationEvent::TurnCompleted { .. }) {
                break;
            }
        }
        assert_eq!(
            screen.lines,
            [
                ('U', "前の発話".to_string()),
                ('A', "前の答え".to_string()),
                ('U', "開いた直後の発話".to_string()),
                ('A', "今の答え".to_string()),
            ]
        );
    }

    /// 控えを取った後の event は、古い受け口と新しい受け口の両方から届く。
    #[test]
    fn cards_seen_on_both_sides_of_the_swap_are_delivered_once() {
        let ask = |id: &str| ConversationEvent::Question {
            request_id: id.into(),
            questions: Vec::new(),
        };
        let cancel = |id: &str| ConversationEvent::PermissionCancelled {
            request_id: id.into(),
        };
        let (tx, mut old) = broadcast::channel(8);
        let mut cards = OpenCards::default();
        assert!(cards.observe(&ask("q1")));
        assert!(!cards.observe(&ask("q1")), "配った要求の 2 度目");

        for event in [ask("q2"), ask("q3"), cancel("q3")] {
            tx.send(event).unwrap();
        }
        cards.drain(&mut old);
        assert_eq!(cards.events(), [ask("q1"), ask("q2")]);
        assert!(!cards.observe(&ask("q2")), "replay で配った要求の 2 度目");

        cards.answered.insert("q1".into());
        assert!(cards.observe(&cancel("q1")));
        assert!(!cards.observe(&ask("q1")), "答えた要求は戻さない");
        assert_eq!(cards.events(), [ask("q2")]);
    }

    #[tokio::test]
    async fn card_left_unread_at_the_swap_is_delivered_and_an_answered_one_stays_closed() {
        use crate::conversation::progress::ProgressPhase;
        let router = Arc::new(TopicRouter::new());
        let (_id, mut topic) = router.subscribe(TOPIC).await;
        let source = FakeSource::new(None);
        let (requester, requests) = ReplayRequester::channel();
        let (answered, answered_rx) = tokio::sync::mpsc::unbounded_channel();
        let turn_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _pump = spawn_recovering_conversation_pump(
            "vp/root".into(),
            2,
            source.tx.subscribe(),
            router.clone(),
            None,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            turn_active.clone(),
            None,
            Some(ReplayPort {
                source: source.clone(),
                requests,
                answered: Some(answered_rx),
            }),
        );
        let question = ConversationEvent::Question {
            request_id: "q1".into(),
            questions: Vec::new(),
        };
        // 古い受け口に残ったまま捨てられる位置に置く。
        *source.just_before_snapshot.lock().unwrap() = Some(question.clone());
        source
            .in_flight
            .store(false, std::sync::atomic::Ordering::Relaxed);
        assert!(requester.request());
        assert_eq!(next_event(&mut topic).await, ConversationEvent::ReplayStart);
        assert_eq!(
            next_event(&mut topic).await,
            ConversationEvent::ReplayEnd { in_flight: false }
        );
        assert_eq!(next_event(&mut topic).await, question);

        // 差し替えの後始末を待つ目印。turn の状態を動かさない event を使う。
        let marker = ConversationEvent::Notice {
            message: "marker".into(),
        };
        source.emit(marker.clone());
        assert_eq!(next_event(&mut topic).await, marker);
        assert_eq!(
            router
                .conversation_progress
                .view("vp/root", 2)
                .map(|v| v.phase),
            Some(ProgressPhase::Requesting),
            "配ったカードは回答待ちとして数える"
        );
        assert!(turn_active.load(std::sync::atomic::Ordering::Relaxed));

        answered.send("q1".into()).unwrap();
        assert_eq!(
            next_event(&mut topic).await,
            ConversationEvent::PermissionCancelled {
                request_id: "q1".into()
            }
        );
        // 新しい受け口に残っていた写し。
        source.emit(question);
        source.emit(chunk("b"));
        assert_eq!(next_event(&mut topic).await, chunk("b"));
    }

    #[tokio::test]
    async fn unanswered_acp_question_is_redelivered_until_it_is_answered() {
        let _state = crate::test_env::state_dir_async().await;
        let (agent, connector) = FakeAgent::new(Script::default());
        let host = AcpAgentHost::spawn_with(
            AcpHostConfig {
                engine: AcpEngine::Agy,
                cwd: "/tmp/vp-acp".into(),
                repo: "vptest-acp-card".into(),
                lane: "lead".into(),
                lane_label: "lead".into(),
                session_key: 1,
                session_id: None,
                config_intent: Vec::new(),
                additional_directories: Vec::new(),
            },
            connector,
        )
        .expect("起動");
        let router = Arc::new(TopicRouter::new());
        let (_id, mut topic) = router.subscribe(TOPIC).await;
        let _pump = spawn_recovering_conversation_pump(
            "vp/root".into(),
            2,
            host.subscribe(),
            router.clone(),
            None,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
            None,
            host.take_replay_port(),
        );
        host.submit("ask").await.expect("submit");
        agent.wait_for("session/prompt").await;
        for name in ["first", "second"] {
            agent.elicit(serde_json::json!({
                "mode": "form", "message": name,
                "requestedSchema": {"type": "object", "properties": {
                    name: {"type": "string", "enum": ["red", "blue"]}
                }}
            }));
        }
        let mut questions = Vec::new();
        while questions.len() < 2 {
            let event = next_event(&mut topic).await;
            if matches!(event, ConversationEvent::Question { .. }) {
                questions.push(event);
            }
        }

        assert!(host.request_replay());
        while !matches!(
            next_event(&mut topic).await,
            ConversationEvent::ReplayEnd { .. }
        ) {}
        assert_eq!(next_event(&mut topic).await, questions[0]);
        assert_eq!(next_event(&mut topic).await, questions[1]);

        let ConversationEvent::Question { request_id, .. } = &questions[0] else {
            unreachable!()
        };
        host.respond_permission(
            request_id,
            crate::conversation::PermissionDecision::Allow { answers: None },
        )
        .await
        .expect("回答");
        assert_eq!(
            next_event(&mut topic).await,
            ConversationEvent::PermissionCancelled {
                request_id: request_id.clone()
            },
            "ほかの client のカードを閉じる"
        );

        assert!(host.request_replay());
        while !matches!(
            next_event(&mut topic).await,
            ConversationEvent::ReplayEnd { .. }
        ) {}
        assert_eq!(
            next_event(&mut topic).await,
            questions[1],
            "回答済みは配らない"
        );
    }

    struct FakeSource {
        tx: broadcast::Sender<ConversationEvent>,
        history: Arc<std::sync::Mutex<Vec<ConversationEvent>>>,
        fail: Option<String>,
        just_before_snapshot: Arc<std::sync::Mutex<Option<ConversationEvent>>>,
        in_flight: Arc<std::sync::atomic::AtomicBool>,
    }

    impl FakeSource {
        fn new(fail: Option<&str>) -> Arc<Self> {
            Arc::new(Self {
                tx: broadcast::channel(4).0,
                history: Arc::default(),
                fail: fail.map(str::to_string),
                just_before_snapshot: Arc::default(),
                in_flight: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            })
        }

        fn emit(&self, event: ConversationEvent) {
            emit_into(&self.history, &self.tx, event);
        }
    }

    fn emit_into(
        history: &std::sync::Mutex<Vec<ConversationEvent>>,
        tx: &broadcast::Sender<ConversationEvent>,
        event: ConversationEvent,
    ) {
        let mut history = history.lock().unwrap();
        // 本物の控えと同じく、カードは入れない。
        if !matches!(event, ConversationEvent::Question { .. }) {
            history.push(event.clone());
        }
        let _ = tx.send(event);
    }

    /// 控えを取った直後、配り終える前に発話が来る。
    struct SubmittedDuringReplay(Arc<FakeSource>);

    impl ReplaySource for SubmittedDuringReplay {
        fn attach(&self) -> AttachFuture {
            let source = Arc::clone(&self.0);
            Box::pin(async move {
                let attached = source.attach().await;
                source
                    .in_flight
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                attached
            })
        }

        fn session_init(&self) -> Option<ConversationEvent> {
            None
        }

        fn is_busy(&self) -> bool {
            self.0.is_busy()
        }
    }

    impl ReplaySource for FakeSource {
        fn is_busy(&self) -> bool {
            self.in_flight.load(std::sync::atomic::Ordering::Relaxed)
        }

        fn attach(&self) -> AttachFuture {
            let (tx, history, fail, late, in_flight) = (
                self.tx.clone(),
                Arc::clone(&self.history),
                self.fail.clone(),
                Arc::clone(&self.just_before_snapshot),
                Arc::clone(&self.in_flight),
            );
            Box::pin(async move {
                if let Some(message) = fail {
                    return Err(message);
                }
                if let Some(event) = late.lock().unwrap().take() {
                    emit_into(&history, &tx, event);
                }
                let history = history.lock().unwrap();
                Ok(ReplayAttach {
                    events: history.clone(),
                    in_flight: in_flight.load(std::sync::atomic::Ordering::Relaxed),
                    truncated: false,
                    rx: tx.subscribe(),
                })
            })
        }

        fn session_init(&self) -> Option<ConversationEvent> {
            None
        }
    }

    fn chunk(text: &str) -> ConversationEvent {
        ConversationEvent::MessageChunk { text: text.into() }
    }

    /// 履歴は 300 件。tokio の協調予算で譲る隙を作らないと、直接 route の壊し方でも緑になる。
    #[tokio::test]
    async fn aborting_the_pump_mid_delivery_still_ends_the_replay() {
        let router = Arc::new(TopicRouter::new());
        let (_id, mut topic) = router.subscribe(TOPIC).await;
        let source = FakeSource::new(None);
        for i in 0..300 {
            source.emit(chunk(&i.to_string()));
        }
        let attached = source.attach().await;
        let router_for_task = router.clone();
        let delivering = tokio::spawn(async move {
            deliver_replay(&router_for_task, "vp/root", 2, None, attached, Vec::new()).await
        });
        tokio::task::yield_now().await;
        delivering.abort();

        let mut seen = Vec::new();
        loop {
            let event = next_event(&mut topic).await;
            let end = matches!(event, ConversationEvent::ReplayEnd { .. });
            seen.push(event);
            if end {
                break;
            }
        }
        assert_eq!(seen.first(), Some(&ConversationEvent::ReplayStart));
        assert_eq!(seen.len(), 302, "ReplayStart + 300 件 + ReplayEnd");
    }

    #[tokio::test]
    async fn failed_attach_adds_nothing_and_the_hosts_own_error_flows_through() {
        let router = Arc::new(TopicRouter::new());
        let (_id, mut topic) = router.subscribe(TOPIC).await;
        let source = FakeSource::new(Some("会話を確定できません: session/new: 認証が要ります"));
        let (requester, requests) = ReplayRequester::channel();
        let _pump = spawn_recovering_conversation_pump(
            "vp/root".into(),
            2,
            source.tx.subscribe(),
            router.clone(),
            None,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
            None,
            Some(ReplayPort {
                source: source.clone(),
                requests,
                answered: None,
            }),
        );
        assert!(requester.request());
        assert!(
            tokio::time::timeout(Duration::from_millis(200), topic.recv())
                .await
                .is_err(),
            "ReplayStart も ReplayEnd も、pump からの Error も送らない"
        );
        let own = ConversationEvent::Error {
            message: "会話を確定できませんでした（session/new: 認証が要ります）".into(),
        };
        source.tx.send(own.clone()).unwrap();
        assert_eq!(next_event(&mut topic).await, own);
    }

    #[tokio::test]
    async fn queued_requests_collapse_into_one_delivery_and_turn_state_follows_the_history() {
        let router = Arc::new(TopicRouter::new());
        let (_id, mut topic) = router.subscribe(TOPIC).await;
        let source = FakeSource::new(None);
        source.emit(chunk("a"));
        let (requester, requests) = ReplayRequester::channel();
        for _ in 0..3 {
            assert!(requester.request());
        }
        let turn_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _pump = spawn_recovering_conversation_pump(
            "vp/root".into(),
            2,
            source.tx.subscribe(),
            router.clone(),
            None,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            turn_active.clone(),
            None,
            Some(ReplayPort {
                source: source.clone(),
                requests,
                answered: None,
            }),
        );
        let mut starts = 0;
        while let Ok(Some((_, RepoMessage::ConversationEvent { event, .. }))) =
            tokio::time::timeout(Duration::from_millis(300), topic.recv()).await
        {
            if event == ConversationEvent::ReplayStart {
                starts += 1;
            }
        }
        assert_eq!(starts, 1);
        assert!(turn_active.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[tokio::test]
    async fn event_between_the_last_read_and_the_snapshot_appears_once() {
        let router = Arc::new(TopicRouter::new());
        let (_id, mut topic) = router.subscribe(TOPIC).await;
        let source = FakeSource::new(None);
        source.emit(chunk("a"));
        *source.just_before_snapshot.lock().unwrap() = Some(chunk("b"));
        let (requester, requests) = ReplayRequester::channel();
        let _pump = spawn_recovering_conversation_pump(
            "vp/root".into(),
            2,
            source.tx.subscribe(),
            router.clone(),
            None,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
            None,
            Some(ReplayPort {
                source: source.clone(),
                requests,
                answered: None,
            }),
        );
        assert!(requester.request());
        let mut screen = Screen::default();
        loop {
            let event = next_event(&mut topic).await;
            screen.apply(&event);
            if matches!(event, ConversationEvent::ReplayEnd { .. }) {
                break;
            }
        }
        source.emit(chunk("c"));
        while let Ok(Some((_, RepoMessage::ConversationEvent { event, .. }))) =
            tokio::time::timeout(Duration::from_millis(200), topic.recv()).await
        {
            screen.apply(&event);
        }
        assert_eq!(screen.answers(), "abc", "{:?}", screen.lines);
    }

    #[tokio::test]
    async fn turn_end_lost_at_the_swap_still_settles_progress_and_turn_state() {
        use crate::conversation::progress::ProgressPhase;
        let router = Arc::new(TopicRouter::new());
        let (_id, mut topic) = router.subscribe(TOPIC).await;
        let source = FakeSource::new(None);
        let (requester, requests) = ReplayRequester::channel();
        let turn_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _pump = spawn_recovering_conversation_pump(
            "vp/root".into(),
            2,
            source.tx.subscribe(),
            router.clone(),
            None,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            turn_active.clone(),
            None,
            Some(ReplayPort {
                source: source.clone(),
                requests,
                answered: None,
            }),
        );
        source.emit(chunk("a"));
        assert_eq!(next_event(&mut topic).await, chunk("a"));
        assert_eq!(
            router
                .conversation_progress
                .view("vp/root", 2)
                .map(|v| v.phase),
            Some(ProgressPhase::Working)
        );
        assert!(turn_active.load(std::sync::atomic::Ordering::Relaxed));

        source
            .in_flight
            .store(false, std::sync::atomic::Ordering::Relaxed);
        assert!(requester.request());
        loop {
            if matches!(
                next_event(&mut topic).await,
                ConversationEvent::ReplayEnd { in_flight: false }
            ) {
                break;
            }
        }
        let phase = || {
            router
                .conversation_progress
                .view("vp/root", 2)
                .map(|v| v.phase)
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while turn_active.load(std::sync::atomic::Ordering::Relaxed)
            || phase() != Some(ProgressPhase::Waiting)
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "turn の状態と進みが終端にならない: turn_active={} progress={:?}",
                turn_active.load(std::sync::atomic::Ordering::Relaxed),
                phase()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn a_prompt_submitted_during_the_replay_is_not_taken_for_a_finished_turn() {
        use crate::conversation::progress::ProgressPhase;
        let router = Arc::new(TopicRouter::new());
        let (_id, mut topic) = router.subscribe(TOPIC).await;
        let source = FakeSource::new(None);
        source
            .in_flight
            .store(false, std::sync::atomic::Ordering::Relaxed);
        let (requester, requests) = ReplayRequester::channel();
        let turn_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _pump = spawn_recovering_conversation_pump(
            "vp/root".into(),
            2,
            source.tx.subscribe(),
            router.clone(),
            None,
            Default::default(),
            turn_active.clone(),
            None,
            Some(ReplayPort {
                source: Arc::new(SubmittedDuringReplay(source.clone())),
                requests,
                answered: None,
            }),
        );
        source.emit(chunk("a"));
        assert_eq!(next_event(&mut topic).await, chunk("a"));
        assert!(requester.request());
        while !matches!(
            next_event(&mut topic).await,
            ConversationEvent::ReplayEnd { in_flight: false }
        ) {}
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(turn_active.load(std::sync::atomic::Ordering::Relaxed));
        let progress = router.conversation_progress.view("vp/root", 2);
        assert_eq!(progress.map(|v| v.phase), Some(ProgressPhase::Working));
    }

    #[tokio::test]
    async fn lag_redelivers_from_the_history() {
        let router = Arc::new(TopicRouter::new());
        let (_id, mut topic) = router.subscribe(TOPIC).await;
        let source = FakeSource::new(None);
        let (_requester, requests) = ReplayRequester::channel();
        let rx = source.tx.subscribe();
        for i in 0..8 {
            source.emit(chunk(&i.to_string()));
        }
        let _pump = spawn_recovering_conversation_pump(
            "vp/root".into(),
            2,
            rx,
            router.clone(),
            None,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
            None,
            Some(ReplayPort {
                source: source.clone(),
                requests,
                answered: None,
            }),
        );
        let mut screen = Screen::default();
        loop {
            let event = next_event(&mut topic).await;
            screen.apply(&event);
            if matches!(event, ConversationEvent::ReplayEnd { .. }) {
                break;
            }
        }
        assert_eq!(screen.answers(), "01234567");
    }

    #[test]
    fn replay_batch_orders_markers_init_notice_and_history() {
        let init = ConversationEvent::SessionInit {
            session_id: "s".into(),
            model: None,
            permission_mode: None,
            cwd: None,
            tools: Vec::new(),
            mcp_servers: Vec::new(),
            slash_commands: Vec::new(),
            command_docs: Default::default(),
        };
        let batch = replay_batch(Some(init.clone()), vec![chunk("a")], true, true);
        assert_eq!(batch[0], ConversationEvent::ReplayStart);
        assert_eq!(batch[1], init);
        assert!(matches!(batch[2], ConversationEvent::Notice { .. }));
        assert_eq!(batch[3], chunk("a"));
        assert_eq!(batch[4], ConversationEvent::ReplayEnd { in_flight: true });
        assert_eq!(
            replay_batch(None, Vec::new(), false, false),
            [
                ConversationEvent::ReplayStart,
                ConversationEvent::ReplayEnd { in_flight: false }
            ]
        );
    }

    #[tokio::test]
    async fn pump_and_replay_strip_system_reminder_and_preserve_nudge() {
        let injected = "<system-reminder>\n[VP wire] 未読の wire メッセージが 2 件あります。\n</system-reminder>\n\nこんにちは";
        let only_tag = "<system-reminder>\n[VP wire] 未読のみ\n</system-reminder>";
        let nudge =
            "📨 wire: command が届いています。 mcp__vantage-point__wire_recv で受信してください。";

        let batch = replay_batch(
            None,
            vec![
                ConversationEvent::UserMessage {
                    text: injected.into(),
                },
                ConversationEvent::UserMessage {
                    text: only_tag.into(),
                },
                ConversationEvent::UserMessage { text: nudge.into() },
                chunk("reply"),
            ],
            false,
            false,
        );
        assert_eq!(
            batch,
            vec![
                ConversationEvent::ReplayStart,
                ConversationEvent::UserMessage {
                    text: "こんにちは".into()
                },
                ConversationEvent::UserMessage { text: nudge.into() },
                chunk("reply"),
                ConversationEvent::ReplayEnd { in_flight: false },
            ]
        );

        let router = Arc::new(TopicRouter::new());
        let (_id, mut topic) = router.subscribe(TOPIC).await;
        let (tx, rx) = broadcast::channel::<ConversationEvent>(16);
        let _pump = spawn_lane_conversation_pump(
            "vp/root".into(),
            1,
            rx,
            router.clone(),
            None,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );

        tx.send(ConversationEvent::UserMessage {
            text: only_tag.into(),
        })
        .unwrap();
        tx.send(ConversationEvent::UserMessage {
            text: injected.into(),
        })
        .unwrap();
        tx.send(ConversationEvent::UserMessage { text: nudge.into() })
            .unwrap();
        tx.send(ConversationEvent::CodexHistory {
            thread_id: "t-1".into(),
            events: vec![
                ConversationEvent::UserMessage {
                    text: injected.into(),
                },
                ConversationEvent::UserMessage {
                    text: only_tag.into(),
                },
                ConversationEvent::UserMessage { text: nudge.into() },
            ],
            user_message_ids: vec!["cid-1".into()],
            in_flight: false,
            truncated: false,
        })
        .unwrap();

        assert_eq!(
            next_event(&mut topic).await,
            ConversationEvent::UserMessage {
                text: "こんにちは".into()
            }
        );
        assert_eq!(
            next_event(&mut topic).await,
            ConversationEvent::UserMessage { text: nudge.into() }
        );
        assert_eq!(
            next_event(&mut topic).await,
            ConversationEvent::CodexHistory {
                thread_id: "t-1".into(),
                events: vec![
                    ConversationEvent::UserMessage {
                        text: "こんにちは".into()
                    },
                    ConversationEvent::UserMessage { text: nudge.into() },
                ],
                user_message_ids: vec!["cid-1".into()],
                in_flight: false,
                truncated: false,
            }
        );
    }

    /// pump の task が動き出す前に届いた候補も配る。
    #[tokio::test]
    async fn a_suggestion_offered_before_the_pump_first_runs_is_delivered() {
        let router = Arc::new(TopicRouter::new());
        let (_id, mut topic) = router
            .subscribe("repo/conversation/data/vp~lane~lead/event")
            .await;
        let (_tx, rx) = broadcast::channel::<ConversationEvent>(4);
        let suggestions = PromptSuggestions::default();
        let pump = spawn_recovering_conversation_pump_with_title_watcher(
            "vp/lane/lead".into(),
            1,
            rx,
            router,
            None,
            Default::default(),
            Default::default(),
            None,
            None,
            None,
            None,
            Some(suggestions.clone()),
            None,
        );
        // 単一 thread の runtime なので、次の await まで pump は一度も動かない。
        suggestions.observe(&ConversationEvent::TurnCompleted {
            session_id: "s".into(),
            cost_usd: None,
            context_tokens: None,
            context_window: None,
        });
        suggestions.offer("next".into());
        let (_, message) = tokio::time::timeout(std::time::Duration::from_secs(5), topic.recv())
            .await
            .expect("候補が届かない")
            .expect("router");
        assert!(matches!(
            message,
            RepoMessage::PromptSuggestion { session: 1, suggestion: Some(text), .. } if text == "next"
        ));
        pump.abort();
    }

    /// pump の task が動き出す前に待ち始めた発話も配る。
    #[tokio::test]
    async fn a_message_queued_before_the_pump_first_runs_is_delivered() {
        let router = Arc::new(TopicRouter::new());
        let (_id, mut topic) = router
            .subscribe("repo/conversation/data/vp~lane~lead/event")
            .await;
        let (_tx, rx) = broadcast::channel::<ConversationEvent>(4);
        let queue = SendQueue::default();
        let pump = spawn_recovering_conversation_pump_with_title_watcher(
            "vp/lane/lead".into(),
            1,
            rx,
            router,
            None,
            Default::default(),
            Default::default(),
            None,
            None,
            None,
            None,
            None,
            Some(queue.clone()),
        );
        // 単一 thread の runtime なので、次の await まで pump は一度も動かない。
        queue.sending(crate::conversation::QueuedMessage {
            id: "a".into(),
            text: "t".into(),
            image_count: 0,
        });
        queue.observe_line(r#"{"type":"command_lifecycle","command_uuid":"a","state":"queued"}"#);
        let (_, message) = tokio::time::timeout(std::time::Duration::from_secs(5), topic.recv())
            .await
            .expect("待ち行列が届かない")
            .expect("router");
        assert!(matches!(
            message,
            RepoMessage::ClaudeSendQueue { session: 1, queued, .. } if queued[0].id == "a"
        ));
        pump.abort();
    }

    #[tokio::test]
    async fn title_watcher_ignores_replay_and_triggers_on_live_turn_completed() {
        use crate::lane::session_registry as registry;
        use crate::repo::session_title_watcher::{
            LocalTitleInfer, SessionTitleHandle, SessionTitleTarget, WatcherPolicy,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct FixedInfer {
            calls: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl LocalTitleInfer for FixedInfer {
            async fn generate_title(
                &self,
                _prompt_context: &str,
                _current_title: Option<&str>,
                _strict_japanese: bool,
            ) -> Option<String> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Some("ライブ命名テスト".to_string())
            }

            async fn embed_text(&self, _text: &str) -> Option<Vec<f32>> {
                None
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let infer = Arc::new(FixedInfer {
            calls: AtomicUsize::new(0),
        });
        let notified = Arc::new(tokio::sync::Notify::new());
        let notified_c = Arc::clone(&notified);
        let watcher = Arc::new(SessionTitleHandle::with_components(
            SessionTitleTarget {
                state_dir: tmp.path().to_path_buf(),
                repo: "vp".to_string(),
                lane: "lead".to_string(),
                default_agent: "claude".to_string(),
                session: 1,
                cwd: None,
            },
            WatcherPolicy::default(),
            infer.clone(),
            Some(Arc::new(move || notified_c.notify_one())),
            true,
        ));

        let router = Arc::new(TopicRouter::new());
        let (_id, mut topic) = router
            .subscribe("repo/conversation/data/vp~lane~lead/event")
            .await;
        let (tx, rx) = broadcast::channel::<ConversationEvent>(32);
        let pump = spawn_recovering_conversation_pump_with_title_watcher(
            "vp/lane/lead".into(),
            1,
            rx,
            router,
            None,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            None,
            None,
            Some(watcher),
            None,
            None,
            None,
        );

        // 1. Replay 中のイベントは完全に無視されること
        tx.send(ConversationEvent::ReplayStart).unwrap();
        tx.send(ConversationEvent::UserMessage {
            text: "過去プロンプト".into(),
        })
        .unwrap();
        tx.send(ConversationEvent::MessageChunk {
            text: "過去応答".into(),
        })
        .unwrap();
        tx.send(ConversationEvent::TurnCompleted {
            session_id: "s1".into(),
            cost_usd: None,
            context_tokens: None,
            context_window: None,
        })
        .unwrap();
        tx.send(ConversationEvent::ReplayEnd { in_flight: false })
            .unwrap();

        for _ in 0..5 {
            let _ = next_event(&mut topic).await;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            infer.calls.load(Ordering::SeqCst),
            0,
            "replay 中の TurnCompleted で誤発火しないこと"
        );
        assert_eq!(
            registry::load_in(tmp.path(), "vp", "lead", "claude").sessions[0].title,
            None
        );

        // 2. Live の UserMessage + MessageChunk + TurnCompleted で裏自動命名と通知が発火すること
        tx.send(ConversationEvent::UserMessage {
            text: "セッション自動命名をテストして".into(),
        })
        .unwrap();
        tx.send(ConversationEvent::MessageChunk {
            text: "はい、確認します。".into(),
        })
        .unwrap();
        tx.send(ConversationEvent::TurnCompleted {
            session_id: "s1".into(),
            cost_usd: None,
            context_tokens: None,
            context_window: None,
        })
        .unwrap();

        tokio::time::timeout(Duration::from_secs(2), notified.notified())
            .await
            .expect("裏命名の完了通知が届くこと");
        pump.abort();

        let reg = registry::load_in(tmp.path(), "vp", "lead", "claude");
        assert_eq!(reg.sessions[0].title.as_deref(), Some("ライブ命名テスト"));
        assert_eq!(
            reg.sessions[0].title_origin,
            Some(registry::TitleOrigin::Auto)
        );
        assert_eq!(infer.calls.load(Ordering::SeqCst), 1);
    }
}
