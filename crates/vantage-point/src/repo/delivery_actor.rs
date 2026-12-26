use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::RwLock;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::capability::WiremsgStore;
use crate::capability::component_service::{LayerScope, Service, SpawnableService};
use crate::daemon::server::ControlChannels;
use crate::lane::session_registry::SessionMode;
use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};

const TICK: Duration = Duration::from_secs(30);
const WAKE_VERIFY_AFTER: Duration = Duration::from_secs(15);
const ERROR_RETRY_AFTER: Duration = Duration::from_secs(3);
const MAX_ERROR_RETRIES: u32 = 3;
const RENUDGE_AFTER: Duration = Duration::from_secs(600);
const MAX_NUDGES: u32 = 4;
const BG_REDISPATCH_AFTER: Duration = Duration::from_secs(600);
const MAX_BG_DISPATCHES: u32 = 2;

#[derive(Debug, Clone, Copy)]
struct NudgeRecord {
    count: u32,
    last_at: Instant,
}

#[derive(Debug, PartialEq)]
enum NudgeDecision {
    Send,
    Wait,
    Exhausted,
}

fn decide_nudge(
    record: Option<&NudgeRecord>,
    now: Instant,
    renudge_after: Duration,
    max: u32,
) -> NudgeDecision {
    match record {
        None => NudgeDecision::Send,
        Some(r) if r.count >= max => NudgeDecision::Exhausted,
        Some(r) if now.saturating_duration_since(r.last_at) >= renudge_after => NudgeDecision::Send,
        Some(_) => NudgeDecision::Wait,
    }
}

fn decide_nudge_with_wakeup(
    record: Option<&NudgeRecord>,
    now: Instant,
    wake_verify_after: Duration,
    renudge_after: Duration,
    max: u32,
    still_waiting_unread: bool,
) -> NudgeDecision {
    match record {
        Some(r)
            if r.count < max
                && r.count == 1
                && still_waiting_unread
                && now.saturating_duration_since(r.last_at) >= wake_verify_after =>
        {
            NudgeDecision::Send
        }
        _ => decide_nudge(record, now, renudge_after, max),
    }
}

fn next_pulse_delay(
    ledger: &HashMap<(String, String), NudgeRecord>,
    now: Instant,
    error_retry_at: Option<Instant>,
) -> Duration {
    let mut delay = TICK;
    for rec in ledger.values() {
        if rec.count == 1 {
            let verify_at = rec.last_at + WAKE_VERIFY_AFTER;
            if verify_at > now {
                delay = delay.min(verify_at.duration_since(now));
            }
        }
    }
    if let Some(retry_at) = error_retry_at {
        let rem = retry_at.saturating_duration_since(now);
        delay = delay.min(rem.max(Duration::from_millis(100)));
    }
    delay.max(Duration::from_millis(100))
}

/// 戻り値は [`pick_nudge_target`] が `LaneAddress::to_string()` と生の完全一致で照合する。
/// `LaneAddress` の Display 形と byte-for-byte 同じ形を組み立てること。
pub(crate) fn wire_agent_to_lane_display(addr: &str) -> Option<String> {
    let rest = addr.strip_prefix("agent@")?;
    if rest.is_empty() {
        return None;
    }
    match rest.split_once('/') {
        None => Some(LaneAddress::root(rest).to_string()),
        Some((repo, name)) if !repo.is_empty() && !name.is_empty() => {
            Some(LaneAddress::new(repo, name).to_string())
        }
        Some(_) => None,
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct NudgeTarget {
    pub path_key: String,
    pub lane_display: String,
    pub cwd: String,
    pub cc_session_id: Option<String>,
    pub root_key: Option<crate::lane::session_registry::SessionKey>,
    pub root_agent: String,
    pub root_mode: SessionMode,
    pub root_conversation: Option<String>,
    pub root_progress: Option<crate::conversation::progress::ProgressPhase>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EffectiveRoot {
    pub agent: String,
    pub mode: SessionMode,
    pub cc_session_id: Option<String>,
    pub progress: Option<crate::conversation::progress::ProgressPhase>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedSessionDelivery {
    pub path_key: String,
    pub lane_display: String,
    pub repo: String,
    pub lane_label: String,
    pub cwd: String,
    pub session_key: crate::lane::session_registry::SessionKey,
    pub eff: EffectiveRoot,
}

pub(crate) fn known_repos_with_lanes(
    known_repos: &[String],
    lanes: &[(String, LaneInfo)],
) -> Vec<String> {
    let mut out: Vec<String> = known_repos.to_vec();
    for (_, lane) in lanes {
        if !lane.address.repo.is_empty() && !out.contains(&lane.address.repo) {
            out.push(lane.address.repo.clone());
        }
    }
    let world = crate::resolve::WORLD_REPO_NAME.to_string();
    if !out.contains(&world) {
        out.push(world);
    }
    out
}

pub(crate) fn resolve_session_delivery_target_in(
    state_base: &std::path::Path,
    known_repos: &[String],
    lanes: &[(String, LaneInfo)],
    recipient: &str,
) -> Option<ResolvedSessionDelivery> {
    use crate::conversation::engine::EngineKind;
    use crate::lane::session_registry::{
        ResolveSessionError, SessionHandle, SessionId, resolve_handle_in, session_snapshot_in,
    };

    let handle = SessionHandle::parse(recipient)?;
    let combined_repos = known_repos_with_lanes(known_repos, lanes);

    match resolve_handle_in(state_base, &combined_repos, &handle) {
        Err(ResolveSessionError::Ambiguous(_)) => None,
        Ok(resolved) => {
            let (path_key, lane_info) = lanes.iter().find(|(_, l)| {
                l.address == resolved.lane && matches!(l.state, LaneState::Running)
            })?;
            let snap = session_snapshot_in(
                state_base,
                &resolved.lane.repo,
                &resolved.lane_label,
                resolved.session_key,
            );
            let in_mem = lane_info
                .sessions
                .as_ref()
                .and_then(|sv| sv.sessions.iter().find(|s| s.key == resolved.session_key));
            let agent = snap
                .as_ref()
                .map(|s| s.agent.clone())
                .unwrap_or_else(|| resolved.agent.clone());
            let mode = snap.as_ref().map(|s| s.mode).unwrap_or(resolved.mode);
            let conversation = match &snap {
                Some(s) => s.conversation.clone(),
                None => in_mem.and_then(|s| s.conversation.clone()),
            };
            let cc_session_id = if EngineKind::from_agent(&agent) == Some(EngineKind::Claude) {
                conversation.clone()
            } else {
                None
            };
            let progress = in_mem
                .filter(|s| s.agent == agent && s.mode == mode && s.conversation == conversation)
                .and_then(|s| s.progress.as_ref().map(|p| p.phase));
            Some(ResolvedSessionDelivery {
                path_key: path_key.clone(),
                lane_display: lane_info.address.to_string(),
                repo: resolved.lane.repo,
                lane_label: resolved.lane_label,
                cwd: lane_info.cwd.clone(),
                session_key: resolved.session_key,
                eff: EffectiveRoot {
                    agent,
                    mode,
                    cc_session_id,
                    progress,
                },
            })
        }
        Err(ResolveSessionError::NotFound(_)) => {
            let mut matched = Vec::new();
            for (path_key, lane_info) in lanes {
                let Some(sv) = lane_info.sessions.as_ref() else {
                    continue;
                };
                for s in &sv.sessions {
                    if let Some(sid) = s.id.as_deref()
                        && handle.matches_id_and_agent(&SessionId::from(sid), &s.agent)
                    {
                        matched.push((path_key, lane_info, s));
                    }
                }
            }
            if matched.len() != 1 {
                return None;
            }
            let (path_key, lane_info, s) = matched[0];
            if !matches!(lane_info.state, LaneState::Running) {
                return None;
            }
            let cc_session_id = if EngineKind::from_agent(&s.agent) == Some(EngineKind::Claude) {
                s.conversation.clone()
            } else {
                None
            };
            Some(ResolvedSessionDelivery {
                path_key: path_key.clone(),
                lane_display: lane_info.address.to_string(),
                repo: lane_info.address.repo.clone(),
                lane_label: crate::repo::agent_spawner::lane_label(&lane_info.address).to_string(),
                cwd: lane_info.cwd.clone(),
                session_key: s.key,
                eff: EffectiveRoot {
                    agent: s.agent.clone(),
                    mode: s.mode,
                    cc_session_id,
                    progress: s.progress.as_ref().map(|p| p.phase),
                },
            })
        }
    }
}

pub(crate) fn resolve_effective_root_with_snapshot(
    target: &NudgeTarget,
    snap: Option<crate::lane::session_registry::RootSessionSnapshot>,
) -> EffectiveRoot {
    use crate::conversation::engine::EngineKind;
    if let Some(snap) = snap {
        // disk があれば `snap.conversation` が唯一の真実源。`target.cc_session_id` へ fallback すると
        // `reset_to_single` 直後に破棄済み会話を resume してしまう。
        let cc_session_id = if EngineKind::from_agent(&snap.agent) == Some(EngineKind::Claude) {
            snap.conversation.clone()
        } else {
            None
        };
        let same_projection = target.root_key == Some(snap.key)
            && target.root_agent == snap.agent
            && target.root_mode == snap.mode
            && target.root_conversation == snap.conversation;
        let progress = if same_projection {
            target.root_progress
        } else {
            None
        };
        EffectiveRoot {
            agent: snap.agent,
            mode: snap.mode,
            cc_session_id,
            progress,
        }
    } else {
        let cc_session_id =
            if EngineKind::from_agent(&target.root_agent) == Some(EngineKind::Claude) {
                target.cc_session_id.clone()
            } else {
                None
            };
        EffectiveRoot {
            agent: target.root_agent.clone(),
            mode: target.root_mode,
            cc_session_id,
            progress: target.root_progress,
        }
    }
}

pub(crate) fn resolve_effective_root(agent: &str, target: &NudgeTarget) -> EffectiveRoot {
    let snap = lane_identity_from_agent(agent)
        .and_then(|(p, l)| crate::lane::session_registry::root_snapshot(&p, &l));
    resolve_effective_root_with_snapshot(target, snap)
}

/// 判定は intent（mode）で行う。slot の有無で決めると「tui だが slot が死んだ」を chat と誤判定し
/// 1 会話 2 engine になる。Chat lane は PtySlot を持たないので `lane_nudge` は必ず失敗する。
pub(crate) fn nudge_method_for(root_mode: SessionMode) -> &'static str {
    match root_mode {
        SessionMode::Gui => "conversation_nudge",
        SessionMode::Tui => "lane_nudge",
    }
}

pub(crate) fn pick_nudge_target(
    lanes: &[(String, LaneInfo)],
    lane_display: &str,
) -> Option<NudgeTarget> {
    lanes
        .iter()
        .find(|(_, l)| {
            l.address.to_string() == lane_display && matches!(l.state, LaneState::Running)
        })
        .map(|(path_key, l)| {
            let root_session = l
                .sessions
                .as_ref()
                .and_then(|sv| sv.sessions.iter().find(|s| s.key == sv.root));
            let root_key = root_session.map(|s| s.key);
            let root_agent = root_session
                .map(|s| s.agent.clone())
                .or_else(|| l.agent_name.clone())
                .unwrap_or_else(|| l.agent.clone());
            let root_mode = root_session.map(|s| s.mode).unwrap_or(SessionMode::Tui);
            let root_conversation = root_session.and_then(|s| s.conversation.clone());
            let root_progress = root_session.and_then(|s| s.progress.as_ref().map(|p| p.phase));
            NudgeTarget {
                path_key: path_key.clone(),
                lane_display: l.address.to_string(),
                cwd: l.cwd.clone(),
                cc_session_id: l.cc_session_id.clone(),
                root_key,
                root_agent,
                root_mode,
                root_conversation,
                root_progress,
            }
        })
}

#[derive(Debug, PartialEq)]
enum Readiness {
    Ready,
    Busy,
    Offline,
    Unsupported,
}

pub(crate) fn is_target_deliverable(root_agent: &str, root_mode: SessionMode) -> bool {
    // 起動側と同じく EngineKind::from_agent の完全一致で判定する（非正規文字列は起動側でも素の shell に倒れる）。
    let Some(kind) = crate::conversation::engine::EngineKind::from_agent(root_agent) else {
        return false;
    };
    match root_mode {
        SessionMode::Gui => kind.chat_capable(),
        SessionMode::Tui => kind.tui_agent_capable(),
    }
}

fn recipient_readiness(
    lane_nudgeable: bool,
    activity: Option<Option<crate::repo::cc_activity::CcState>>,
) -> Readiness {
    use crate::repo::cc_activity::CcState;
    if !lane_nudgeable {
        return Readiness::Offline;
    }
    match activity {
        None => Readiness::Ready,
        Some(None) => Readiness::Offline,
        Some(Some(CcState::Idle)) | Some(Some(CcState::Waiting)) => Readiness::Ready,
        Some(Some(CcState::Busy)) => Readiness::Busy,
    }
}

fn recipient_readiness_for_agent(
    lane_nudgeable: bool,
    root_agent: &str,
    activity: Option<Option<crate::repo::cc_activity::CcState>>,
) -> Readiness {
    use crate::conversation::engine::EngineKind;
    match EngineKind::from_agent(root_agent) {
        Some(EngineKind::Claude) => recipient_readiness(lane_nudgeable, activity),
        Some(kind) if kind.tui_agent_capable() => recipient_readiness(lane_nudgeable, None),
        Some(_) | None => Readiness::Unsupported,
    }
}

fn record_forward_error(
    err_counts: &mut HashMap<(String, String), u32>,
    key: (String, String),
    now: Instant,
) -> Option<Instant> {
    let count = err_counts
        .entry(key)
        .and_modify(|c| *c = c.saturating_add(1))
        .or_insert(1);
    if *count <= MAX_ERROR_RETRIES {
        Some(now + ERROR_RETRY_AFTER)
    } else {
        None
    }
}

fn record_pulse_error(db_err_retries: &mut u32, now: Instant) -> Option<Instant> {
    *db_err_retries = db_err_retries.saturating_add(1);
    if *db_err_retries <= MAX_ERROR_RETRIES {
        Some(now + ERROR_RETRY_AFTER)
    } else {
        None
    }
}

fn is_actively_working(
    root_mode: SessionMode,
    root_agent: &str,
    activity: Option<Option<crate::repo::cc_activity::CcState>>,
    root_progress: Option<crate::conversation::progress::ProgressPhase>,
) -> bool {
    use crate::conversation::progress::ProgressPhase;
    use crate::repo::cc_activity::CcState;
    if matches!(
        root_progress,
        Some(ProgressPhase::Working | ProgressPhase::Requesting)
    ) {
        return true;
    }
    root_mode == SessionMode::Tui
        && crate::conversation::engine::EngineKind::from_agent(root_agent)
            == Some(crate::conversation::engine::EngineKind::Claude)
        && matches!(activity, Some(Some(CcState::Busy)))
}

fn nudge_text(message_id: &str, renudge_count: u32) -> String {
    let prefix = if renudge_count == 0 {
        "📨 wire: command が届いています".to_string()
    } else {
        format!(
            "📨 wire: 未 ack の command があります (再掲示 {}回目)",
            renudge_count
        )
    };
    format!(
        "{}。 mcp__vantage-point__wire_recv で受信し、 処理後に mcp__vantage-point__wire_ack (message_id={}) してください。",
        prefix, message_id
    )
}

fn session_nudge_text(recipient: &str, message_id: &str, renudge_count: u32) -> String {
    let prefix = if renudge_count == 0 {
        format!("📨 wire ({recipient} 宛): command が届いています")
    } else {
        format!(
            "📨 wire ({recipient} 宛): 未 ack の command があります (再掲示 {}回目)",
            renudge_count
        )
    };
    format!(
        "{}。 mcp__vantage-point__wire_recv (agent_id=\"{recipient}\") で受信し、 返信時は wire_send (from=\"{recipient}\", reply_to=...) を指定のうえ、 処理後に mcp__vantage-point__wire_ack (message_id={message_id}, agent_id=\"{recipient}\") してください。",
        prefix
    )
}

pub(crate) fn build_nudge_payload(
    lane_display: &str,
    mode: SessionMode,
    explicit_session: Option<crate::lane::session_registry::SessionKey>,
    recipient: &str,
    message_id: &str,
    renudge_count: u32,
) -> serde_json::Value {
    let text = if explicit_session.is_some() {
        session_nudge_text(recipient, message_id, renudge_count)
    } else {
        nudge_text(message_id, renudge_count)
    };
    let mut payload = match mode {
        SessionMode::Tui => serde_json::json!({
            "lane": lane_display,
            "text": text,
            "require_tui_agent": true,
        }),
        SessionMode::Gui => serde_json::json!({
            "lane": lane_display,
            "text": text,
        }),
    };
    if let Some(session_key) = explicit_session {
        payload["session"] = serde_json::Value::from(session_key);
    }
    payload
}

pub(crate) fn lane_identity_from_agent(addr: &str) -> Option<(String, String)> {
    let rest = addr.strip_prefix("agent@")?;
    if rest.is_empty() {
        return None;
    }
    match rest.split_once('/') {
        None => Some((
            rest.to_string(),
            crate::repo::lane::ROOT_LANE_NAME.to_string(),
        )),
        Some((repo, name)) if !repo.is_empty() && !name.is_empty() => {
            Some((repo.to_string(), name.to_string()))
        }
        Some(_) => None,
    }
}

fn bg_dispatch_prompt(message_id: &str) -> String {
    format!(
        "📨 未処理の wire command があります。 mcp__vantage-point__wire_recv で受信し、 \
         内容に従って処理した後 mcp__vantage-point__wire_ack (message_id={}) してください。 \
         このセッションは VP が headless 配信 (R3-c channel D) で起動しています。",
        message_id
    )
}

pub(crate) fn build_bg_dispatch_prompt(
    recipient: &str,
    explicit_session: Option<crate::lane::session_registry::SessionKey>,
    message_id: &str,
) -> String {
    if explicit_session.is_some() {
        format!(
            "📨 未処理の wire command ({recipient} 宛) があります。 \
             mcp__vantage-point__wire_recv (agent_id=\"{recipient}\") で受信し、 \
             返信時は mcp__vantage-point__wire_send (from=\"{recipient}\", reply_to=...) を指定のうえ、 \
             内容に従って処理した後 mcp__vantage-point__wire_ack (message_id={message_id}, agent_id=\"{recipient}\") してください。 \
             このセッションは VP が headless 配信 (R3-c channel D) で起動しています。"
        )
    } else {
        bg_dispatch_prompt(message_id)
    }
}

fn build_bg_args(cc_session_id: Option<&str>, prompt: &str) -> Vec<String> {
    let mut args = vec!["-p".to_string()];
    if let Some(id) = cc_session_id {
        args.push("--resume".to_string());
        args.push(id.to_string());
    }
    args.push(prompt.to_string());
    args
}

pub struct DeliveryActor {
    store: WiremsgStore,
    lane_registry: Arc<RwLock<HashMap<String, Vec<LaneInfo>>>>,
    control_channels: ControlChannels,
    wake: Arc<tokio::sync::Notify>,
}

impl DeliveryActor {
    pub fn new(
        store: WiremsgStore,
        lane_registry: Arc<RwLock<HashMap<String, Vec<LaneInfo>>>>,
        control_channels: ControlChannels,
        wake: Arc<tokio::sync::Notify>,
    ) -> Self {
        Self {
            store,
            lane_registry,
            control_channels,
            wake,
        }
    }
}

impl Service for DeliveryActor {
    fn actor_name(&self) -> &str {
        "wire-delivery"
    }

    fn layer_scope(&self) -> LayerScope {
        LayerScope::Machine
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl SpawnableService for DeliveryActor {
    fn spawn_loop(self, shutdown: CancellationToken) -> JoinHandle<()> {
        tokio::spawn(async move {
            let Self {
                store,
                lane_registry,
                control_channels,
                wake,
            } = self;
            let mut ledger: HashMap<(String, String), NudgeRecord> = HashMap::new();
            let mut bg_ledger: HashMap<(String, String), NudgeRecord> = HashMap::new();
            let mut err_counts: HashMap<(String, String), u32> = HashMap::new();
            let mut db_err_retries: u32 = 0;
            let mut error_retry_at: Option<Instant> = None;
            tracing::info!(
                "wire delivery loop 起動 (tick={:?}, wake_verify={:?}, renudge_after={:?}, max={}, bg_max={})",
                TICK,
                WAKE_VERIFY_AFTER,
                RENUDGE_AFTER,
                MAX_NUDGES,
                MAX_BG_DISPATCHES
            );
            loop {
                let sleep_for = next_pulse_delay(&ledger, Instant::now(), error_retry_at);
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = wake.notified() => {}
                    _ = tokio::time::sleep(sleep_for) => {}
                }
                match pulse(
                    &store,
                    &lane_registry,
                    &control_channels,
                    &mut ledger,
                    &mut bg_ledger,
                    &mut err_counts,
                )
                .await
                {
                    Ok(retry_at) => {
                        db_err_retries = 0;
                        error_retry_at = retry_at;
                    }
                    Err(e) => {
                        error_retry_at = record_pulse_error(&mut db_err_retries, Instant::now());
                        tracing::warn!(
                            "wire delivery pulse 失敗 (retry={}/{}, short_retry={}): {}",
                            db_err_retries,
                            MAX_ERROR_RETRIES,
                            error_retry_at.is_some(),
                            e
                        );
                    }
                }
            }
            tracing::info!("wire delivery loop: shutdown");
        })
    }
}

async fn pulse(
    store: &WiremsgStore,
    lane_registry: &Arc<RwLock<HashMap<String, Vec<LaneInfo>>>>,
    control_channels: &ControlChannels,
    ledger: &mut HashMap<(String, String), NudgeRecord>,
    bg_ledger: &mut HashMap<(String, String), NudgeRecord>,
    err_counts: &mut HashMap<(String, String), u32>,
) -> anyhow::Result<Option<Instant>> {
    use crate::conversation::engine::EngineKind;
    let pending = store.unacked_commands().await?;

    let live: std::collections::HashSet<(String, String)> = pending
        .iter()
        .flat_map(|(m, agents)| agents.iter().map(move |a| (m.id.clone(), a.clone())))
        .collect();
    ledger.retain(|k, _| live.contains(k));
    bg_ledger.retain(|k, _| live.contains(k));
    err_counts.retain(|k, _| live.contains(k));

    if pending.is_empty() {
        return Ok(None);
    }
    let lanes: Vec<(String, LaneInfo)> = lane_registry
        .read()
        .await
        .iter()
        .flat_map(|(k, v)| v.iter().map(move |l| (k.clone(), l.clone())))
        .collect();
    if lanes.is_empty() {
        return Ok(None);
    }
    let state_base = crate::config::vp_state_dir();
    let cfg_repos = crate::config::Config::load()
        .map(|c| crate::lane::session_registry::known_repos_from_config(&c))
        .unwrap_or_default();
    let needs_cc_poll = pending
        .iter()
        .flat_map(|(_, agents)| agents.iter())
        .any(|agent| {
            let eff = if let Some(lane_display) = wire_agent_to_lane_display(agent) {
                let Some(t) = pick_nudge_target(&lanes, &lane_display) else {
                    return false;
                };
                resolve_effective_root(agent, &t)
            } else if let Some(sd) =
                resolve_session_delivery_target_in(&state_base, &cfg_repos, &lanes, agent)
            {
                sd.eff
            } else {
                return false;
            };
            eff.mode == SessionMode::Tui
                && EngineKind::from_agent(&eff.agent) == Some(EngineKind::Claude)
        });
    let activity = if needs_cc_poll {
        crate::repo::cc_activity::poll_cc_activity().await
    } else {
        None
    };
    let now = Instant::now();
    let mut error_retry_at: Option<Instant> = None;

    for (msg, agents) in &pending {
        for agent in agents {
            let (path_key, lane_display, cwd, bg_identity, explicit_session, eff) =
                if let Some(ld) = wire_agent_to_lane_display(agent) {
                    let Some(t) = pick_nudge_target(&lanes, &ld) else {
                        continue;
                    };
                    // root の (agent, mode, conversation) は同一 entry から一体で取る（root 切替窓の torn read 防止）。
                    let eff = resolve_effective_root(agent, &t);
                    (
                        t.path_key,
                        t.lane_display,
                        t.cwd,
                        lane_identity_from_agent(agent),
                        None,
                        eff,
                    )
                } else if let Some(sd) =
                    resolve_session_delivery_target_in(&state_base, &cfg_repos, &lanes, agent)
                {
                    (
                        sd.path_key,
                        sd.lane_display,
                        sd.cwd,
                        Some((sd.repo, sd.lane_label)),
                        Some(sd.session_key),
                        sd.eff,
                    )
                } else {
                    continue;
                };
            let act_view = activity
                .as_ref()
                .map(|s| crate::repo::cc_activity::state_for_cwd(s, &cwd));
            if !is_target_deliverable(&eff.agent, eff.mode) {
                continue;
            }
            let key = (msg.id.clone(), agent.clone());
            // chat engine は lazy spawn かつ turn 中の submit を自前 queue するので常時 deliverable。
            // headless 配信を踏ませないことで、同一 session の二重 --resume も防いでいる。
            if eff.mode == SessionMode::Tui {
                match recipient_readiness_for_agent(true, &eff.agent, act_view) {
                    Readiness::Ready => {}
                    Readiness::Busy | Readiness::Unsupported => continue,
                    Readiness::Offline => {
                        match decide_nudge(
                            bg_ledger.get(&key),
                            now,
                            BG_REDISPATCH_AFTER,
                            MAX_BG_DISPATCHES,
                        ) {
                            NudgeDecision::Send => {
                                if let Some((repo, lane_label)) = bg_identity {
                                    let count = bg_ledger.get(&key).map(|r| r.count).unwrap_or(0);
                                    let prompt =
                                        build_bg_dispatch_prompt(agent, explicit_session, &msg.id);
                                    let resume = eff.cc_session_id.as_deref().filter(|id| {
                                        crate::lane::cc_session::transcript_has_conversation(id)
                                    });
                                    let args = build_bg_args(resume, &prompt);
                                    spawn_bg_dispatch(
                                        cwd.clone(),
                                        repo,
                                        lane_label,
                                        explicit_session,
                                        args,
                                    );
                                    tracing::info!(
                                        "wire delivery: bg dispatch 起動 (msg={}, agent={}, cwd={}, resume={}, count={})",
                                        msg.id,
                                        agent,
                                        cwd,
                                        resume.is_some(),
                                        count + 1
                                    );
                                    bg_ledger.insert(
                                        key,
                                        NudgeRecord {
                                            count: count + 1,
                                            last_at: now,
                                        },
                                    );
                                } else {
                                    tracing::warn!(
                                        "wire delivery: bg dispatch 不能 (agent address 解析失敗: {})",
                                        agent
                                    );
                                }
                            }
                            NudgeDecision::Wait | NudgeDecision::Exhausted => {}
                        }
                        continue;
                    }
                }
            }
            let still_waiting_unread = if ledger.get(&key).is_some_and(|r| r.count == 1) {
                let unread_yet = match store.get_cursor(agent).await {
                    Ok(cur) => cur.is_none_or(|c| c < msg.local_seq),
                    Err(err) => {
                        tracing::warn!(
                            "wire delivery: cursor 取得失敗のため短期再トリガーを見送り (agent={}): {}",
                            agent,
                            err
                        );
                        false
                    }
                };
                unread_yet && !is_actively_working(eff.mode, &eff.agent, act_view, eff.progress)
            } else {
                false
            };
            match decide_nudge_with_wakeup(
                ledger.get(&key),
                now,
                WAKE_VERIFY_AFTER,
                RENUDGE_AFTER,
                MAX_NUDGES,
                still_waiting_unread,
            ) {
                NudgeDecision::Send => {
                    let count = ledger.get(&key).map(|r| r.count).unwrap_or(0);
                    let nudge_payload = build_nudge_payload(
                        &lane_display,
                        eff.mode,
                        explicit_session,
                        agent,
                        &msg.id,
                        count,
                    );
                    let forwarded = crate::daemon::server::forward_to_sp_control(
                        control_channels,
                        &path_key,
                        nudge_method_for(eff.mode),
                        &nudge_payload,
                    )
                    .await;
                    match forwarded {
                        Ok(_) => {
                            err_counts.remove(&key);
                            let activity_label = if eff.mode != SessionMode::Tui
                                || EngineKind::from_agent(&eff.agent) != Some(EngineKind::Claude)
                            {
                                "n/a"
                            } else if activity.is_some() {
                                "precise"
                            } else {
                                "degraded"
                            };
                            tracing::info!(
                                "wire delivery: nudge 送出 (msg={}, agent={}, lane={}, session={:?}, method={}, count={}, activity={})",
                                msg.id,
                                agent,
                                lane_display,
                                explicit_session,
                                nudge_method_for(eff.mode),
                                count + 1,
                                activity_label
                            );
                            ledger.insert(
                                key,
                                NudgeRecord {
                                    count: count + 1,
                                    last_at: now,
                                },
                            );
                        }
                        Err(err) => {
                            let retry = record_forward_error(err_counts, key.clone(), now);
                            let err_n = err_counts.get(&key).copied().unwrap_or(1);
                            tracing::warn!(
                                "wire delivery: nudge 失敗 (msg={}, agent={}, lane={}, session={:?}, retry={}/{}, short_retry={}): {}",
                                msg.id,
                                agent,
                                lane_display,
                                explicit_session,
                                err_n,
                                MAX_ERROR_RETRIES,
                                retry.is_some(),
                                err
                            );
                            if let Some(at) = retry {
                                error_retry_at = Some(match error_retry_at {
                                    Some(prev) => prev.min(at),
                                    None => at,
                                });
                            }
                        }
                    }
                }
                NudgeDecision::Wait | NudgeDecision::Exhausted => {}
            }
        }
    }
    Ok(error_retry_at)
}

/// 子プロセスは別 task が await して reap する（zombie 防止）。shutdown で孤立しても ack が無ければ
/// 次回起動の pulse で再 dispatch され、重複は wire_ack の冪等性で吸収される。
fn spawn_bg_dispatch(
    cwd: String,
    repo: String,
    lane: String,
    session_key: Option<crate::lane::session_registry::SessionKey>,
    args: Vec<String>,
) {
    tokio::spawn(async move {
        let mut cmd = tokio::process::Command::new("claude");
        cmd.args(&args)
            .current_dir(&cwd)
            .env("VP_REPO", &repo)
            .env("VP_LANE", &lane)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        if let Some(sk) = session_key {
            cmd.env("VP_SESSION_KEY", sk.to_string());
        }
        match cmd.status().await {
            Ok(st) => tracing::info!(
                "wire delivery: bg dispatch 完了 (repo={}, lane={}, status={})",
                repo,
                lane,
                st
            ),
            Err(e) => tracing::warn!(
                "wire delivery: bg dispatch 子プロセス失敗 (repo={}, lane={}): {}",
                repo,
                lane,
                e
            ),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decide_first_time_is_send() {
        assert_eq!(
            decide_nudge(None, Instant::now(), RENUDGE_AFTER, MAX_NUDGES),
            NudgeDecision::Send
        );
    }

    #[test]
    fn decide_recent_is_wait_and_elapsed_is_send() {
        let now = Instant::now();
        let recent = NudgeRecord {
            count: 1,
            last_at: now,
        };
        assert_eq!(
            decide_nudge(Some(&recent), now, RENUDGE_AFTER, MAX_NUDGES),
            NudgeDecision::Wait
        );
        let old = NudgeRecord {
            count: 1,
            last_at: now - RENUDGE_AFTER - Duration::from_secs(1),
        };
        assert_eq!(
            decide_nudge(Some(&old), now, RENUDGE_AFTER, MAX_NUDGES),
            NudgeDecision::Send
        );
    }

    #[test]
    fn decide_at_max_is_exhausted() {
        let r = NudgeRecord {
            count: MAX_NUDGES,
            last_at: Instant::now() - RENUDGE_AFTER * 2,
        };
        assert_eq!(
            decide_nudge(Some(&r), Instant::now(), RENUDGE_AFTER, MAX_NUDGES),
            NudgeDecision::Exhausted
        );
    }

    fn test_lane(state: LaneState) -> LaneInfo {
        use crate::repo::lane::LaneAddress;
        LaneInfo {
            id: Default::default(),
            address: LaneAddress::root("vp"),
            state,
            agent: "claude".to_string(),
            created_at: "2026-06-11T00:00:00Z".to_string(),
            pid: None,
            cwd: String::new(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            engine_session_id: None,
            agent_name: None,
            sessions: None,
            flow_state: None,
        }
    }

    fn registry(l: LaneInfo) -> Vec<(String, LaneInfo)> {
        vec![("/repo/vp".to_string(), l)]
    }

    #[test]
    fn pick_running_lane_returns_target() {
        let lanes = registry(test_lane(LaneState::Running));
        let t = pick_nudge_target(&lanes, "vp/lane/lead").expect("nudge 可能");
        assert_eq!(
            t.path_key, "/repo/vp",
            "forward 先 repo の control channel key"
        );
        assert_eq!(t.lane_display, "vp/lane/lead", "lane_nudge の宛先");
        assert_eq!(t.cwd, "", "test_lane の cwd (CC activity 照合に使う)");
        assert_eq!(t.cc_session_id, None, "test_lane は cc_session_id 未設定");
        assert_eq!(pick_nudge_target(&lanes, "other/root"), None);
    }

    #[test]
    fn nudge_method_follows_root_mode() {
        assert_eq!(
            nudge_method_for(SessionMode::Gui),
            "conversation_nudge",
            "Chat は engine 直接注入"
        );
        assert_eq!(
            nudge_method_for(SessionMode::Tui),
            "lane_nudge",
            "Tui は従来の PtySlot 直書き"
        );
        assert_eq!(
            nudge_method_for(SessionMode::default()),
            "lane_nudge",
            "registry 不在（既定 = Tui）は PTY 経路 — chat へ倒すと engine が勝手に立つ"
        );
    }

    #[test]
    fn pick_nudges_running_regardless_of_tmux_and_skips_dead() {
        let running = registry(test_lane(LaneState::Running));
        assert!(pick_nudge_target(&running, "vp/lane/lead").is_some());

        let dead = registry(test_lane(LaneState::Dead));
        assert_eq!(pick_nudge_target(&dead, "vp/lane/lead"), None);
    }

    #[test]
    fn readiness_with_activity_follows_policy_table() {
        use crate::repo::cc_activity::CcState;
        assert_eq!(
            recipient_readiness(true, Some(Some(CcState::Idle))),
            Readiness::Ready
        );
        assert_eq!(
            recipient_readiness(true, Some(Some(CcState::Waiting))),
            Readiness::Ready
        );
        assert_eq!(
            recipient_readiness(true, Some(Some(CcState::Busy))),
            Readiness::Busy
        );
        assert_eq!(recipient_readiness(true, Some(None)), Readiness::Offline);
    }

    #[test]
    fn readiness_degraded_falls_back_to_lane_running() {
        use crate::repo::cc_activity::CcState;
        assert_eq!(recipient_readiness(true, None), Readiness::Ready);
        assert_eq!(recipient_readiness(false, None), Readiness::Offline);
        assert_eq!(
            recipient_readiness(false, Some(Some(CcState::Idle))),
            Readiness::Offline
        );
    }

    #[test]
    fn agent_address_maps_to_lane_display() {
        assert_eq!(
            wire_agent_to_lane_display("agent@vp").as_deref(),
            Some("vp/lane/lead")
        );
        assert_eq!(
            wire_agent_to_lane_display("agent@vp/w1").as_deref(),
            Some("vp/lane/w1")
        );
        assert_eq!(wire_agent_to_lane_display("notify@vp"), None);
        assert_eq!(wire_agent_to_lane_display("vp-cli"), None);
        assert_eq!(wire_agent_to_lane_display("agent@"), None);
        assert_eq!(wire_agent_to_lane_display("agent@vp/"), None);
    }

    #[test]
    fn agent_address_resolves_to_sub_nudge_target() {
        let sub = LaneInfo {
            address: LaneAddress::sub("vp", "w1"),
            pid: Some(4242),
            ..test_lane(LaneState::Running)
        };
        let lanes = vec![("/repos/vp".to_string(), sub)];

        let display =
            wire_agent_to_lane_display("agent@vp/w1").expect("agent アドレスは解決される");
        let target = pick_nudge_target(&lanes, &display)
            .expect("sub lane が nudge 先として見つかること（回帰: 旧形との不一致で None）");
        assert_eq!(target.path_key, "/repos/vp");
        assert_eq!(target.lane_display, "vp/lane/w1");
    }

    #[test]
    fn lane_identity_maps_repo_and_lane() {
        assert_eq!(
            lane_identity_from_agent("agent@vp"),
            Some(("vp".to_string(), "lead".to_string()))
        );
        assert_eq!(
            lane_identity_from_agent("agent@vp/w1"),
            Some(("vp".to_string(), "w1".to_string()))
        );
        assert_eq!(lane_identity_from_agent("notify@vp"), None);
        assert_eq!(lane_identity_from_agent("agent@"), None);
        assert_eq!(lane_identity_from_agent("agent@vp/"), None);
    }

    #[test]
    fn bg_args_include_resume_when_session_known() {
        let with_id = build_bg_args(Some("sess-123"), "do it");
        assert_eq!(with_id, vec!["-p", "--resume", "sess-123", "do it"]);
        assert_eq!(with_id[0], "-p");

        let without_id = build_bg_args(None, "do it");
        assert_eq!(without_id, vec!["-p", "do it"]);
    }

    #[test]
    fn bg_prompt_carries_message_id_and_flow() {
        let p = bg_dispatch_prompt("msg-42");
        assert!(p.contains("msg-42"));
        assert!(p.contains("wire_recv"));
        assert!(p.contains("wire_ack"));
    }

    #[test]
    fn non_claude_tui_lane_is_ready_even_when_cc_activity_reports_none() {
        let mut codex_sub = LaneInfo {
            address: LaneAddress::sub("vp", "codex-worker"),
            agent: "claude".to_string(),
            agent_name: Some("codex".to_string()),
            ..test_lane(LaneState::Running)
        };
        let lanes = vec![("/repos/vp".to_string(), codex_sub.clone())];
        let target = pick_nudge_target(&lanes, "vp/lane/codex-worker").expect("target");
        assert_eq!(target.root_agent, "codex");
        assert_eq!(
            recipient_readiness_for_agent(true, &target.root_agent, Some(None)),
            Readiness::Ready,
            "Codex TUI lane は cc_activity 不在でも Ready（claude -p に奪わせない）"
        );
        codex_sub.agent_name = Some("claude".to_string());
        let claude_target = pick_nudge_target(
            &[("/repos/vp".to_string(), codex_sub)],
            "vp/lane/codex-worker",
        )
        .expect("target");
        assert_eq!(
            recipient_readiness_for_agent(true, &claude_target.root_agent, Some(None)),
            Readiness::Offline
        );

        for tui_engine in ["codex", "grok", "opencode", "agy", "muse"] {
            assert_eq!(
                recipient_readiness_for_agent(true, tui_engine, Some(None)),
                Readiness::Ready,
                "TUI engine {tui_engine} should be Ready"
            );
            assert!(is_target_deliverable(tui_engine, SessionMode::Tui));
            assert!(is_target_deliverable(tui_engine, SessionMode::Gui));
        }
        for raw_shell in [
            "shell", "vpcode", "tmux", "zsh", "unknown", "", " Codex ", " Claude ", "CODEX",
            "SHELL",
        ] {
            assert_eq!(
                recipient_readiness_for_agent(true, raw_shell, Some(None)),
                Readiness::Unsupported,
                "raw shell / non-TUI agent '{raw_shell}' must NEVER receive TUI lane_nudge or channel D"
            );
            assert!(
                !is_target_deliverable(raw_shell, SessionMode::Tui),
                "TUI mode '{raw_shell}' must not be deliverable"
            );
        }
        assert!(is_target_deliverable("vpcode", SessionMode::Gui));
        assert!(!is_target_deliverable("shell", SessionMode::Gui));
        assert!(!is_target_deliverable(" Codex ", SessionMode::Gui));
        assert!(!is_target_deliverable(" Claude ", SessionMode::Gui));
    }

    #[test]
    fn decide_nudge_retriggers_quickly_when_waiting_and_unread() {
        let now = Instant::now();
        let first = NudgeRecord {
            count: 1,
            last_at: now - WAKE_VERIFY_AFTER - Duration::from_secs(1),
        };
        assert_eq!(
            decide_nudge_with_wakeup(
                Some(&first),
                now,
                WAKE_VERIFY_AFTER,
                RENUDGE_AFTER,
                MAX_NUDGES,
                true,
            ),
            NudgeDecision::Send,
            "初回 nudge から WAKE_VERIFY_AFTER 経過しても未読 waiting のままなら再トリガー"
        );
        assert_eq!(
            decide_nudge_with_wakeup(
                Some(&first),
                now,
                WAKE_VERIFY_AFTER,
                RENUDGE_AFTER,
                MAX_NUDGES,
                false,
            ),
            NudgeDecision::Wait,
            "既に wire_recv 済み or working なら 10 分の再掲示間隔まで待つ"
        );
        assert!(
            next_pulse_delay(
                &HashMap::from([(
                    ("m1".into(), "agent@vp/w1".into()),
                    NudgeRecord {
                        count: 1,
                        last_at: now
                    }
                )]),
                now,
                None
            ) <= WAKE_VERIFY_AFTER,
            "count=1 の直後は TICK(30s) を待たず WAKE_VERIFY_AFTER 以内に起床確認 pulse が走る"
        );

        let second = NudgeRecord {
            count: 2,
            last_at: now - WAKE_VERIFY_AFTER - Duration::from_secs(1),
        };
        assert_eq!(
            decide_nudge_with_wakeup(
                Some(&second),
                now,
                WAKE_VERIFY_AFTER,
                RENUDGE_AFTER,
                MAX_NUDGES,
                true,
            ),
            NudgeDecision::Wait,
            "count=2 以降は 15s 連射せず 10 分間隔に戻る（one-shot 保護）"
        );

        assert!(
            next_pulse_delay(&HashMap::new(), now, Some(now + ERROR_RETRY_AFTER))
                <= ERROR_RETRY_AFTER,
            "送出失敗時は TICK(30s) を待たず ERROR_RETRY_AFTER 以内に再試行する"
        );

        assert_eq!(
            next_pulse_delay(
                &HashMap::from([(("m1".into(), "agent@vp/w1".into()), first)]),
                now,
                None
            ),
            TICK,
            "verify_at <= now の後は 100ms スピンせず通常の TICK に戻る"
        );

        let mut err_counts = HashMap::new();
        let key = ("m-err".to_string(), "agent@vp/broken".to_string());
        for attempt in 1..=MAX_ERROR_RETRIES {
            let retry = record_forward_error(&mut err_counts, key.clone(), now);
            assert_eq!(
                retry,
                Some(now + ERROR_RETRY_AFTER),
                "attempt {attempt} should schedule 3s retry"
            );
        }
        let capped = record_forward_error(&mut err_counts, key.clone(), now);
        assert_eq!(
            capped, None,
            "MAX_ERROR_RETRIES 超過後は短期リトライせず None (= TICK 30s)"
        );
        assert_eq!(
            next_pulse_delay(&HashMap::new(), now, capped),
            TICK,
            "error_retry_at=None なら TICK(30s) で待機する"
        );
        err_counts.remove(&key);
        assert_eq!(
            record_forward_error(&mut err_counts, key, now),
            Some(now + ERROR_RETRY_AFTER)
        );

        let mut db_errs = 0u32;
        for _ in 1..=MAX_ERROR_RETRIES {
            assert_eq!(
                record_pulse_error(&mut db_errs, now),
                Some(now + ERROR_RETRY_AFTER)
            );
        }
        assert_eq!(record_pulse_error(&mut db_errs, now), None);
    }

    #[test]
    fn actively_working_and_root_session_extraction_cover_all_modes() {
        use crate::conversation::progress::{ConversationProgressView, ProgressPhase};
        use crate::repo::cc_activity::CcState;
        use crate::repo::lane::info::{LaneSessionView, LaneSessionsView};

        let lane_with_sessions = LaneInfo {
            address: LaneAddress::sub("vp", "chat-sub"),
            agent: "claude".to_string(),
            agent_name: Some("grok".to_string()),
            sessions: Some(LaneSessionsView {
                root: 2,
                focused: 1,
                sessions: vec![
                    LaneSessionView {
                        id: None,
                        key: 1,
                        agent: "claude".to_string(),
                        mode: SessionMode::Tui,
                        conversation: None,
                        chat_capable: true,
                        image_capable: false,
                        attachment_support: None,
                        model_choices: vec![],
                        effort_choices: vec![],
                        output_style_choices: vec![],
                        settings: None,
                        permission_choices: vec![],
                        last_activity_at: None,
                        last_response_at: None,
                        title: None,
                        progress: Some(ConversationProgressView {
                            phase: ProgressPhase::Waiting,
                            now: None,
                            error: false,
                        }),
                        acp_config: None,
                    },
                    LaneSessionView {
                        id: None,
                        key: 2,
                        agent: "codex".to_string(),
                        mode: SessionMode::Gui,
                        conversation: None,
                        chat_capable: true,
                        image_capable: false,
                        attachment_support: None,
                        model_choices: vec![],
                        effort_choices: vec![],
                        output_style_choices: vec![],
                        settings: None,
                        permission_choices: vec![],
                        last_activity_at: None,
                        last_response_at: None,
                        title: None,
                        progress: Some(ConversationProgressView {
                            phase: ProgressPhase::Working,
                            now: Some("testing".into()),
                            error: false,
                        }),
                        acp_config: None,
                    },
                ],
            }),
            ..test_lane(LaneState::Running)
        };
        let target = pick_nudge_target(
            &[("/repos/vp".to_string(), lane_with_sessions)],
            "vp/lane/chat-sub",
        )
        .expect("target");
        assert_eq!(
            target.root_agent, "codex",
            "focused(#1) や agent_name ではなく root(#2) の agent を見る"
        );
        assert_eq!(target.root_progress, Some(ProgressPhase::Working));

        assert!(is_actively_working(
            SessionMode::Gui,
            "codex",
            None,
            Some(ProgressPhase::Working)
        ));
        assert!(is_actively_working(
            SessionMode::Gui,
            "codex",
            None,
            Some(ProgressPhase::Requesting)
        ));
        assert!(!is_actively_working(
            SessionMode::Gui,
            "codex",
            None,
            Some(ProgressPhase::Waiting)
        ));
        assert!(!is_actively_working(
            SessionMode::Gui,
            "codex",
            None,
            Some(ProgressPhase::Stopped)
        ));
        assert!(is_actively_working(
            SessionMode::Tui,
            "claude",
            Some(Some(CcState::Busy)),
            None
        ));
        assert!(!is_actively_working(
            SessionMode::Tui,
            "claude",
            Some(Some(CcState::Waiting)),
            None
        ));
        assert!(
            !is_actively_working(SessionMode::Tui, "codex", Some(Some(CcState::Busy)), None),
            "非 Claude TUI は cc_activity の Busy を自 lane と誤認しない"
        );

        use crate::lane::session_registry::RootSessionSnapshot;
        let stale_claude_gui = NudgeTarget {
            path_key: "/repos/vp".into(),
            lane_display: "vp/lane/w1".into(),
            cwd: "/repos/vp".into(),
            cc_session_id: Some("gui-sess-1".into()),
            root_key: Some(1),
            root_agent: "claude".into(),
            root_mode: SessionMode::Gui,
            root_conversation: Some("gui-sess-1".into()),
            root_progress: Some(ProgressPhase::Working),
        };
        let eff_shell = resolve_effective_root_with_snapshot(
            &stale_claude_gui,
            Some(RootSessionSnapshot {
                key: 2,
                agent: "shell".into(),
                mode: SessionMode::Tui,
                conversation: None,
            }),
        );
        assert_eq!(eff_shell.agent, "shell");
        assert_eq!(eff_shell.mode, SessionMode::Tui);
        assert_eq!(eff_shell.cc_session_id, None);
        assert_eq!(eff_shell.progress, None);
        assert!(!is_target_deliverable(&eff_shell.agent, eff_shell.mode));

        let eff_reset = resolve_effective_root_with_snapshot(
            &stale_claude_gui,
            Some(RootSessionSnapshot {
                key: 1,
                agent: "claude".into(),
                mode: SessionMode::Gui,
                conversation: None,
            }),
        );
        assert_eq!(eff_reset.cc_session_id, None);
        assert_eq!(eff_reset.progress, None);

        let eff_new_claude = resolve_effective_root_with_snapshot(
            &stale_claude_gui,
            Some(RootSessionSnapshot {
                key: 2,
                agent: "claude".into(),
                mode: SessionMode::Tui,
                conversation: None,
            }),
        );
        assert_eq!(eff_new_claude.cc_session_id, None);
        assert_eq!(eff_new_claude.progress, None);

        let vpcode_gui_target = NudgeTarget {
            root_agent: "vpcode".into(),
            root_mode: SessionMode::Gui,
            cc_session_id: None,
            ..stale_claude_gui
        };
        let eff_fallback = resolve_effective_root_with_snapshot(&vpcode_gui_target, None);
        assert_eq!(eff_fallback.agent, "vpcode");
        assert_eq!(eff_fallback.mode, SessionMode::Gui);
        assert!(is_target_deliverable(
            &eff_fallback.agent,
            eff_fallback.mode
        ));
    }

    #[test]
    fn resolve_session_delivery_target_routes_to_non_root_session_and_rejects_ambiguity() {
        use crate::lane::session_registry::{SessionEntry, SessionId, SessionRegistry, save_in};

        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        save_in(
            base,
            "anycreative.tech",
            "sub-x",
            &SessionRegistry {
                focused: 1,
                root: 1,
                next: 3,
                sessions: vec![
                    SessionEntry {
                        id: SessionId::from("ses_1Ci5sYuD1iE3dmBy88Mmia"),
                        key: 1,
                        agent: "claude".into(),
                        mode: SessionMode::Gui,
                        conversation: Some("conv-root".into()),
                        settings: None,
                        permission_mode: None,
                        start_model: None,
                        last_response: None,
                        title: None,
                        title_origin: None,
                        engine_title: None,
                    },
                    SessionEntry {
                        id: SessionId::from("ses_1Ci5sb4aPCk94yGqiK5os9"),
                        key: 2,
                        agent: "agy".into(),
                        mode: SessionMode::Tui,
                        conversation: Some("conv-agy-2".into()),
                        settings: None,
                        permission_mode: None,
                        start_model: None,
                        last_response: None,
                        title: None,
                        title_origin: None,
                        engine_title: None,
                    },
                ],
            },
        )
        .unwrap();

        let sub_lane = LaneInfo {
            address: LaneAddress::sub("anycreative.tech", "sub-x"),
            cwd: "/repos/anycreative.tech/.vp/lanes/sub-x".into(),
            ..test_lane(LaneState::Running)
        };
        let lanes = vec![("/repos/anycreative.tech".to_string(), sub_lane)];

        // 非 root (#2) の個体セッション `agy@os9` が正確に repo + lane + session_key=2 へ解決される
        let target =
            resolve_session_delivery_target_in(base, &[], &lanes, "agy@os9").expect("target #2");
        assert_eq!(target.path_key, "/repos/anycreative.tech");
        assert_eq!(target.lane_display, "anycreative.tech/lane/sub-x");
        assert_eq!(target.session_key, 2);
        assert_eq!(target.eff.agent, "agy");
        assert_eq!(target.eff.mode, SessionMode::Tui);

        let payload = build_nudge_payload(
            &target.lane_display,
            target.eff.mode,
            Some(target.session_key),
            "agy@os9",
            "msg-123",
            0,
        );
        assert_eq!(payload["lane"], "anycreative.tech/lane/sub-x");
        assert_eq!(payload["session"], 2);
        assert_eq!(payload["require_tui_agent"], true);
        assert!(
            payload["text"]
                .as_str()
                .unwrap()
                .contains("agent_id=\"agy@os9\"")
        );

        // 従来の役割アドレス payload は session フィールドを持たず 1 ミリも変わらない
        let role_payload = build_nudge_payload(
            "anycreative.tech/lane/sub-x",
            SessionMode::Gui,
            None,
            "agent@anycreative.tech/sub-x",
            "msg-123",
            0,
        );
        assert!(role_payload.get("session").is_none());
        assert!(!role_payload["text"].as_str().unwrap().contains("agent_id="));

        // 末尾 3 文字衝突時は誤配送せず None、4 文字以上 (`agy@5os9`) またはフル ses_... 指定なら一意解決
        save_in(
            base,
            "vp",
            "lead",
            &SessionRegistry {
                focused: 1,
                root: 1,
                next: 2,
                sessions: vec![SessionEntry {
                    id: SessionId::from("ses_1ZZZZZZZZZZZZZZZZZZos9"),
                    key: 1,
                    agent: "agy".into(),
                    mode: SessionMode::Gui,
                    conversation: None,
                    settings: None,
                    permission_mode: None,
                    start_model: None,
                    last_response: None,
                    title: None,
                    title_origin: None,
                    engine_title: None,
                }],
            },
        )
        .unwrap();
        let mut both_lanes = lanes;
        both_lanes.push(("/repos/vp".into(), test_lane(LaneState::Running)));
        assert_eq!(
            resolve_session_delivery_target_in(base, &[], &both_lanes, "agy@os9"),
            None
        );
        let disambiguated_four =
            resolve_session_delivery_target_in(base, &[], &both_lanes, "agy@5os9")
                .expect("4-char suffix resolves uniquely");
        assert_eq!(
            disambiguated_four.lane_display,
            "anycreative.tech/lane/sub-x"
        );
        assert_eq!(disambiguated_four.session_key, 2);
        let disambiguated = resolve_session_delivery_target_in(
            base,
            &[],
            &both_lanes,
            "ses_1Ci5sb4aPCk94yGqiK5os9",
        )
        .expect("full EntId resolves uniquely");
        assert_eq!(disambiguated.lane_display, "anycreative.tech/lane/sub-x");
        assert_eq!(disambiguated.session_key, 2);

        // Offline Claude TUI の bg dispatch prompt も個体セッション宛なら agent_id と from を明示し、役割アドレス宛は従来文面を維持する
        let session_bg = build_bg_dispatch_prompt("claude@mia", Some(2), "msg-999");
        assert!(session_bg.contains("agent_id=\"claude@mia\""));
        assert!(session_bg.contains("from=\"claude@mia\""));
        assert!(session_bg.contains("message_id=msg-999"));
        let role_bg = build_bg_dispatch_prompt("agent@anycreative.tech/sub-x", None, "msg-999");
        assert!(!role_bg.contains("agent_id="));
        assert!(!role_bg.contains("from="));
    }
}
