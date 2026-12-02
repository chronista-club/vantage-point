//! wire delivery loop (R2-b、 設計 mem_1CbvcJj4ppU3QKH9d7xMpT) — daemon 常駐 actor
//!
//! 未 ack の command category message を受信者の tmux session に nudge (チャネル C) する。
//! daemon 上で store と同居 (in-process query、 決定 D1-c)。
//!
//! ## policy (R3-a 精密化 + R3-c channel D + doc 34 channel E)
//!
//! CC activity poll (`agents --json`) を供給に、 受信者 lane の状態で配信経路を分ける:
//! - **lane Running + root mode=Chat → engine 直接注入 (チャネル E、 doc 34 §3)**。
//!   Chat lane は PtySlot を持たず (nudge 不能)、 engine は lazy spawn + turn 中 submit を
//!   自前 queue するため、 R3-a readiness とチャネル D は適用しない (常時 deliverable)。
//!   台帳・再掲示パラメータはチャネル C と共有。
//! - **lane Running + TUI 対話エージェント（Codex / Grok / OpenCode / Agy / Muse） → 即 nudge (チャネル C)**。
//!   `claude agents --json` は Claude 専用のため非 Claude は `Some(None)` になるが、Offline に倒さず PtySlot へ送る。
//!   一方 `"shell"` や TUI 時の `Vpcode`・未知 agent は素の login shell のため nudge・channel D とも対象外にする。
//! - lane Running + Claude TUI + CC idle/waiting (or poll 不能の degraded) → 即 nudge (チャネル C)
//! - lane Running + Claude TUI + CC busy → 待つ (idle 遷移を次 pulse で拾う、 台帳は進めない)
//! - **lane Running + Claude TUI + CC session 不在 (Some(None)) → headless bg dispatch (チャネル D、 R3-c)**
//!   前回 dispatch から BG_REDISPATCH_AFTER 経過 && 未 ack → 再 dispatch (MAX_BG_DISPATCHES まで)
//! - lane 不在 / Dead → pending 保持 (チャネル D の対象外 = cwd/session_id の足場が無い)
//! - 起床確認・再掲示 (nudge): 初回 nudge から WAKE_VERIFY_AFTER (15s) 経過しても未読かつ非稼働なら 1 回即時再 nudge、
//!   以後は前回 nudge から RENUDGE_AFTER (10m) 経過 && 未 ack → 再 nudge (MAX_NUDGES まで)。
//!   forward 送出失敗時は ERROR_RETRY_AFTER (3s) で最大 MAX_ERROR_RETRIES (3) 回まで短期再試行し、以後は TICK (30s) に戻す。
//!
//! ## 台帳は in-memory (nudge / bg dispatch を別管理)
//!
//! どちらも (message_id, agent) → (回数, 最終時刻)。 ack 済 (pending から消えた) entry は
//! 共通 GC で落とす。 daemon 再起動でリセットされ上限回が再付与されるが、 ack されれば
//! 止まるため許容 (table 化は必要になってから)。
//!
//! ## チャネル C の送出は repo control channel 経由 (tmux decoupling PR1)
//!
//! daemon は PtySlot を持たない（PtySlot は repo scope）ので、 lane を所有する repo の control
//! channel に `lane_nudge` を forward し、 repo 側で `LanePool::write_nudge` が PtySlot に直書きする。
//! 旧実装は lane registry の tmux session 名に daemon から直接 `send-keys` していた（cross-process
//! IPC namespace = tmux session への依存）が、 PR1 で repo-proxy に寄せて tmux 非依存化した。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::RwLock;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::capability::WiremsgStore;
use crate::capability::component_service::{LayerScope, Service, SpawnableService};
// tmux decoupling PR1: nudge の forward 先解決に使う repo control channel registry（SSOT は daemon）。
use crate::daemon::server::ControlChannels;
// channel E (doc 34): root session の mode (registry 直読) が forward method (lane_nudge / conversation_nudge) を分ける。
use crate::lane::session_registry::SessionMode;
use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};

/// 配信 pulse の定期 tick (Notify wake の取りこぼし安全網)
const TICK: Duration = Duration::from_secs(30);
/// 初回 nudge 後に相手がまだ未読 & waiting のままだった場合の起床確認・再トリガー間隔
const WAKE_VERIFY_AFTER: Duration = Duration::from_secs(15);
/// forward 送出エラー（lazy spawn 直後の初期化中等）の短期リトライ間隔
const ERROR_RETRY_AFTER: Duration = Duration::from_secs(3);
/// 短期リトライ（`ERROR_RETRY_AFTER`）の連続上限回数（上限到達後は通常の `TICK = 30s` 周期へ戻す）
const MAX_ERROR_RETRIES: u32 = 3;
/// 未 ack command の再掲示間隔 (設計初期値 10min)
const RENUDGE_AFTER: Duration = Duration::from_secs(600);
/// 同一 (message, agent) への nudge 上限 (最大 4 回: 15s 起床再トリガー発火時は初回 + 再トリガー 1 回 + 10 分再掲示 2 回、通常時は初回 + 10 分再掲示 3 回)
const MAX_NUDGES: u32 = 4;
/// R3-c: 同一 (message, agent) への bg dispatch 再試行間隔
const BG_REDISPATCH_AFTER: Duration = Duration::from_secs(600);
/// R3-c: 同一 (message, agent) への bg dispatch 上限 (誤起動の暴発防止、 nudge より控えめ)
const MAX_BG_DISPATCHES: u32 = 2;

// =============================================================================
// calculations — nudge 判定の純関数 (I/O なし、 単体テスト対象)
// =============================================================================

/// nudge 台帳の 1 record
#[derive(Debug, Clone, Copy)]
struct NudgeRecord {
    count: u32,
    last_at: Instant,
}

/// nudge するかの判定結果
#[derive(Debug, PartialEq)]
enum NudgeDecision {
    /// 今 nudge する (初回 or 再掲示時刻到来)
    Send,
    /// まだ待つ (前回 nudge から間隔未経過)
    Wait,
    /// 上限到達 — これ以上 nudge しない (ack 待ちのまま)
    Exhausted,
}

/// nudge するかの判定 (純関数)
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

/// 初回 nudge 後に相手が未読 & waiting のまま残っている場合の短期再トリガーを含む判定 (純関数)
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

/// 次の配信 pulse までの待機時間（初回 nudge 後の起床確認または送出失敗の短期リトライを反映）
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

/// wire agent address → lane address の Display 形 (純関数)
///
/// nudge 可能なのは agent (lane 宛) のみ:
/// - `agent@<repo>` → `<repo>/root`（lane 名省略 = 開発起点）
/// - `agent@<repo>/<name>` → `<repo>/<name>`
/// - それ以外 (notify@ / lane-spawn@ / vp-cli 等) → None (nudge 対象外)
///
/// ⚠️ 戻り値は [`pick_nudge_target`] が `LaneAddress::to_string()` と**生の完全一致**で
/// 照合する（間に `parse_address` を挟まない唯一の経路）。したがって
/// [`LaneAddress`](crate::repo::lane::LaneAddress) の Display 形と
/// **byte-for-byte 同じ形を組み立てる責任がここにある**。
/// doc 44 P2 のフラット化ではこの直書きが取り残され、sub 宛 nudge が恒久的に
/// 不一致になる回帰を生んだ（main は形が変わらないため無症状で気付きにくい）。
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

/// nudge 先の解決結果 (tmux decoupling PR1)
///
/// 旧 `(tmux session 名, cwd, cc_session_id)` タプルの置換。 tmux session の代わりに、
/// 所有 repo への forward に必要な `path_key`（= `control_channels` の key）と、 repo 側 `lane_nudge`
/// の宛先になる `lane_display`（`LaneAddress` の Display 形）を持つ。
#[derive(Debug, PartialEq)]
pub(crate) struct NudgeTarget {
    /// lane を所有する repo の path_key（`lane_registry` / `control_channels` の HashMap key）
    pub path_key: String,
    /// `LaneAddress` の Display 形（`lane_nudge` payload の `lane`）
    pub lane_display: String,
    /// R3-a の CC activity 照合（`agents --json` の cwd と突き合わせ）に使う lane cwd
    pub cwd: String,
    /// R3-c の `claude -p --resume <id>` headless 再開に使う（None なら fresh headless）
    pub cc_session_id: Option<String>,
    /// `LaneInfo.sessions` 上の root session key（投影前の旧スナップショットでは `None`）
    pub root_key: Option<crate::lane::session_registry::SessionKey>,
    /// root session の実効 engine 名（"claude" / "codex" / "grok" / "agy" 等）
    pub root_agent: String,
    /// `LaneInfo.sessions` 上の root session mode（無ければ既定 `SessionMode::Tui`）
    pub root_mode: SessionMode,
    /// `LaneInfo.sessions` 上の root session conversation（Reset 検知用）
    pub root_conversation: Option<String>,
    /// root session の現在 phase（Chat engine の起床確認用）
    pub root_progress: Option<crate::conversation::progress::ProgressPhase>,
}

/// disk `session_registry` と `LaneInfo` 投影の分裂（torn read）を防いだ実効 root 情報。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EffectiveRoot {
    pub agent: String,
    pub mode: SessionMode,
    pub cc_session_id: Option<String>,
    pub progress: Option<crate::conversation::progress::ProgressPhase>,
}

/// `NudgeTarget` と disk `RootSessionSnapshot`（任意）から同一セッション由来の `(agent, mode, ...)` を合成する（純関数）。
pub(crate) fn resolve_effective_root_with_snapshot(
    target: &NudgeTarget,
    snap: Option<crate::lane::session_registry::RootSessionSnapshot>,
) -> EffectiveRoot {
    use crate::conversation::engine::EngineKind;
    if let Some(snap) = snap {
        // disk `session_registry` が存在する場合は `snap.conversation` が会話 ID の唯一の真実源
        // （enrich.rs:47-54 と同一。`reset_to_single` 直後に `snap.conversation == None` なのに
        // 古い `target.cc_session_id` へフォールバックして破棄済み会話を resume するのを防ぐ）。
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

/// 本番 `vp_state_dir` の `session_registry::root_snapshot` を 1 回読み、無ければ `NudgeTarget` に一体フォールバックする。
pub(crate) fn resolve_effective_root(agent: &str, target: &NudgeTarget) -> EffectiveRoot {
    let snap = lane_identity_from_agent(agent)
        .and_then(|(p, l)| crate::lane::session_registry::root_snapshot(&p, &l));
    resolve_effective_root_with_snapshot(target, snap)
}

/// forward する repo control method（channel 判別の純関数、doc 34 §3）。
///
/// 入力は **root session の mode**（doc 53 R1 — 旧 `LaneInfo.console_mode` 投影の廃止に伴い、
/// 呼び手が registry を直読して渡す。「打てる先の種類」は intent で決める — 実体（slot の
/// 有無）で決めると「tui だが slot が死んだ」を chat と誤判定して 1 会話 2 engine になる、
/// doc 53 §8.3）。
///
/// Chat lane は PtySlot を持たないため `lane_nudge` は構造的に失敗する（`write_to_lane` が
/// `Err("Lane has no PtySlot")`）— engine 直接注入の `conversation_nudge` へ route する。
/// payload は両 method とも `{lane, text}` で共通。
pub(crate) fn nudge_method_for(root_mode: SessionMode) -> &'static str {
    match root_mode {
        SessionMode::Gui => "conversation_nudge",
        SessionMode::Tui => "lane_nudge",
    }
}

/// `(path_key, lane)` 一覧から nudge 先を引く (純関数、 tmux decoupling PR1)
///
/// Running な lane なら nudge 可能（PtySlot 直書きは tmux 起動可否に依存しないため、 旧
/// `TmuxMode::Tmux` gate は撤去）。 該当なし = offline 扱い (pending 保持)。 入力を
/// `(path_key, LaneInfo)` ペアにするのは、 forward 先 repo を `path_key` で特定するため
/// （`lane_registry` の HashMap key が path_key）。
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

/// 受信者の配信準備状態 (R3-a、 設計 policy table の lane 状態軸)
#[derive(Debug, PartialEq)]
enum Readiness {
    /// idle / waiting (or degraded で Running) — 即 nudge してよい
    Ready,
    /// busy — 待つ (idle 遷移を次 pulse で拾う。 台帳は進めない)
    Busy,
    /// Claude TUI で interactive session 不在 — チャネル D (`claude -p`) で配信
    Offline,
    /// `"shell"` / `Vpcode` TUI / 未知 agent 等、対話エージェントを持たない素の login shell — 配信対象外
    Unsupported,
}

/// 当該 `(root_agent, root_mode)` が対話エージェントとして wire nudge の配信対象か（SSOT = [`EngineKind`]）。
///
/// - `SessionMode::Gui` → `EngineKind::chat_capable()`（`Claude | Codex | Grok | OpenCode | Agy | Muse | Vpcode`）
/// - `SessionMode::Tui` → `EngineKind::tui_agent_capable()`（`Claude | Codex | Grok | OpenCode | Agy | Muse`）
/// - `"shell"` / 退役 `"tmux"` / 未知 agent、および TUI 時の `"vpcode"`（素の login shell に倒れる）は `false`
///   として PtySlot への生テキスト + `\r` 注入や `woken: true` 誤返却を構造的に防ぐ。
pub(crate) fn is_target_deliverable(root_agent: &str, root_mode: SessionMode) -> bool {
    // agent_spawner::build_agent_command_for_session / lane::pool と同じく EngineKind::from_agent の
    // 完全一致を SSOT とする（大文字や前後空白を含む非正規文字列は起動側でも素の login shell に倒れるため弾く）。
    let Some(kind) = crate::conversation::engine::EngineKind::from_agent(root_agent) else {
        return false;
    };
    match root_mode {
        SessionMode::Gui => kind.chat_capable(),
        SessionMode::Tui => kind.tui_agent_capable(),
    }
}

/// 受信者の readiness を判定する (純関数、 R3-a)
///
/// - `lane_nudgeable`: lane registry で Running かつ tmux session あり (= send-keys 可能)
/// - `activity`: 外側 None = poll 不能 (degraded fallback = R2-b の user 確定挙動)、
///   内側 None = poll は成功したが当該 cwd に interactive session 不在 (= offline)
fn recipient_readiness(
    lane_nudgeable: bool,
    activity: Option<Option<crate::repo::cc_activity::CcState>>,
) -> Readiness {
    use crate::repo::cc_activity::CcState;
    if !lane_nudgeable {
        return Readiness::Offline;
    }
    match activity {
        // degraded (R2-b 挙動): Running なら nudge
        None => Readiness::Ready,
        Some(None) => Readiness::Offline,
        Some(Some(CcState::Idle)) | Some(Some(CcState::Waiting)) => Readiness::Ready,
        Some(Some(CcState::Busy)) => Readiness::Busy,
    }
}

/// engine 種別を考慮した TUI readiness 判定（純関数、SSOT = [`EngineKind::from_agent`]）。
///
/// `cc_activity` (`claude agents --json`) と `channel D` (`claude -p`) は `EngineKind::Claude` 専用。
/// `EngineKind::tui_agent_capable()` を満たす非 Claude TUI lane（`Codex | Grok | OpenCode | Agy | Muse`）は
/// `cc_activity` が `Some(None)` になるため Running なら `Ready` として PtySlot へ配送し、
/// `Vpcode`（Chat 専用）や `"shell"`・未知 agent は素の login shell なので `Unsupported` として弾く。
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

/// forward 送出失敗を記録し、上限（[`MAX_ERROR_RETRIES`]）以内のときだけ 3 秒短期リトライ時刻を返す（純関数）。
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

/// `pulse` 自体の DB 取得エラー連続回数を更新し、上限（[`MAX_ERROR_RETRIES`]）以内のときだけ 3 秒再試行時刻を返す（純関数）。
fn record_pulse_error(db_err_retries: &mut u32, now: Instant) -> Option<Instant> {
    *db_err_retries = db_err_retries.saturating_add(1);
    if *db_err_retries <= MAX_ERROR_RETRIES {
        Some(now + ERROR_RETRY_AFTER)
    } else {
        None
    }
}

/// 相手が既にターンを実行中か（起床確認の短期再トリガーを抑止するための純関数）。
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

/// nudge 文言 (受信→処理→ack の導線を 1 行で)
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

/// wire agent address → headless dispatch 用の (VP_REPO, VP_LANE) (純関数、 R3-c)
///
/// spawn する claude に lane と同じ identity env を渡すための導出。
/// - `agent@<repo>` → (repo, "root")
/// - `agent@<repo>/<name>` → (repo, name)  ※ VP_LANE は sub 名
/// - それ以外 → None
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

/// headless 配信セッションへ渡す prompt (受信→処理→ack の導線、 R3-c)
fn bg_dispatch_prompt(message_id: &str) -> String {
    format!(
        "📨 未処理の wire command があります。 mcp__vantage-point__wire_recv で受信し、 \
         内容に従って処理した後 mcp__vantage-point__wire_ack (message_id={}) してください。 \
         このセッションは VP が headless 配信 (R3-c channel D) で起動しています。",
        message_id
    )
}

/// `claude` headless dispatch の引数列を組む (純関数、 R3-c)
///
/// `-p` (print = 非対話) で起動するため CC 2.1 の Agent View dashboard は開かない。
/// cc_session_id があれば `--resume <id>` で当該 lane の会話文脈を継ぐ。
fn build_bg_args(cc_session_id: Option<&str>, prompt: &str) -> Vec<String> {
    let mut args = vec!["-p".to_string()];
    if let Some(id) = cc_session_id {
        args.push("--resume".to_string());
        args.push(id.to_string());
    }
    args.push(prompt.to_string());
    args
}

// =============================================================================
// actions — actor 本体 (store query / tmux send の I/O 層)
// =============================================================================

/// daemon 常駐の wire delivery actor (R2-b)
pub struct DeliveryActor {
    /// 中央 wire store (daemon の in-process 参照)
    store: WiremsgStore,
    /// daemon lane registry (QUIC push でリアルタイム更新される)
    lane_registry: Arc<RwLock<HashMap<String, Vec<LaneInfo>>>>,
    /// tmux decoupling PR1: repo control channel registry（nudge の forward 先解決に使う）
    control_channels: ControlChannels,
    /// wire_send (command) 時の即時 wake (DaemonState.delivery_notify と共有)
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
        // machine-wide singleton (daemon scope) — 初の Daemon 常駐 actor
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
            // nudge 台帳: (message_id, agent) → record。 in-memory (module doc 参照)
            let mut ledger: HashMap<(String, String), NudgeRecord> = HashMap::new();
            // R3-c: bg dispatch 台帳。 nudge と別管理 (offline 配信は別チャネル)
            let mut bg_ledger: HashMap<(String, String), NudgeRecord> = HashMap::new();
            // forward 送出失敗の短期リトライ回数台帳（上限 MAX_ERROR_RETRIES 到達後は TICK=30s に戻す）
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
                // wake (command 着信) / 起床確認・定期 tick / shutdown のいずれかで pulse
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

/// 1 回の配信 pulse: 未 ack command を引き、 policy に従って nudge する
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

    // 台帳 GC: ack 済 (= pending から消えた) entry を落とす (nudge / bg / err 全て)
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
    // tmux decoupling PR1: (path_key, lane) ペアで収集する。 path_key は所有 repo の control
    // channel key（forward 先の特定に要る）= lane_registry の HashMap key。
    let lanes: Vec<(String, LaneInfo)> = lane_registry
        .read()
        .await
        .iter()
        .flat_map(|(k, v)| v.iter().map(move |l| (k.clone(), l.clone())))
        .collect();
    if lanes.is_empty() {
        // lane なし = nudge 先がない (daemon 起動直後等)。 poll の claude fork を省く
        return Ok(None);
    }
    // Claude TUI の Running 宛先が 1 件以上あるときだけ `claude agents --json` を 1 回 poll する
    // （Chat lane や Codex TUI のみの pulse・短期リトライで無駄な外部 fork を回さない）。
    let needs_cc_poll = pending
        .iter()
        .flat_map(|(_, agents)| agents.iter())
        .any(|agent| {
            let Some(lane_display) = wire_agent_to_lane_display(agent) else {
                return false;
            };
            let Some(t) = pick_nudge_target(&lanes, &lane_display) else {
                return false;
            };
            let eff = resolve_effective_root(agent, &t);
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
            // nudge 可能な address (main / sub) のみ。 他は対象外
            let Some(lane_display) = wire_agent_to_lane_display(agent) else {
                continue;
            };
            let target = pick_nudge_target(&lanes, &lane_display);
            // R3-a policy: lane の cwd で CC 状態を照合 (設計 policy table)
            let act_view = activity.as_ref().map(|s| match &target {
                Some(t) => crate::repo::cc_activity::state_for_cwd(s, &t.cwd),
                None => None,
            });
            let Some(t) = target else {
                continue; // lane 不在 / Dead = offline (pending 保持)
            };
            // doc 53 R1: root session の (agent, mode, conversation) を同一 SessionEntry から一体取得する
            // （disk 不在時は LaneInfo 投影へ一体フォールバックし、root 切替窓での torn read を防ぐ）。
            let eff = resolve_effective_root(agent, &t);
            // `"shell"` や TUI 時の `Vpcode`・未知 agent は素の login shell なので配信対象外（生文字注入防止）。
            if !is_target_deliverable(&eff.agent, eff.mode) {
                continue;
            }
            let key = (msg.id.clone(), agent.clone());
            // channel E (doc 34 §3): chat lane は R3-a readiness と channel D を通らない。
            // engine は lazy spawn（Offline が無い）かつ turn 実行中の submit を自前 queue する
            // （Busy が無い、doc 34 Step 0 spike ①実測）ため常時 deliverable — PTY / CC-activity
            // の意味論は Tui 専用。channel D を踏ませないこと自体が、同一 session 二重 --resume
            // （main）/ fresh headless 文脈喪失（sub）の構造的排除でもある（doc 34 §2-3）。
            if eff.mode == SessionMode::Tui {
                match recipient_readiness_for_agent(true, &eff.agent, act_view) {
                    Readiness::Ready => {}
                    Readiness::Busy | Readiness::Unsupported => continue,
                    // R3-c (channel D, scope a): Claude TUI lane が Running だが interactive CC
                    // session が落ちている (Some(None))。 nudge は届かないので headless
                    // `claude -p --resume` を detached 起動して wire を処理させる。
                    Readiness::Offline => {
                        match decide_nudge(
                            bg_ledger.get(&key),
                            now,
                            BG_REDISPATCH_AFTER,
                            MAX_BG_DISPATCHES,
                        ) {
                            NudgeDecision::Send => {
                                if let Some((repo, lane_label)) = lane_identity_from_agent(agent) {
                                    let count = bg_ledger.get(&key).map(|r| r.count).unwrap_or(0);
                                    let prompt = bg_dispatch_prompt(&msg.id);
                                    let resume = eff.cc_session_id.as_deref().filter(|id| {
                                        crate::lane::cc_session::transcript_has_conversation(id)
                                    });
                                    let args = build_bg_args(resume, &prompt);
                                    spawn_bg_dispatch(t.cwd.clone(), repo, lane_label, args);
                                    tracing::info!(
                                        "wire delivery: bg dispatch 起動 (msg={}, agent={}, cwd={}, resume={}, count={})",
                                        msg.id,
                                        agent,
                                        t.cwd,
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
                    let text = nudge_text(&msg.id, count);
                    let nudge_payload = match eff.mode {
                        SessionMode::Tui => serde_json::json!({
                            "lane": t.lane_display,
                            "text": text,
                            "require_tui_agent": true,
                        }),
                        SessionMode::Gui => serde_json::json!({
                            "lane": t.lane_display,
                            "text": text,
                        }),
                    };
                    let forwarded = crate::daemon::server::forward_to_sp_control(
                        control_channels,
                        &t.path_key,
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
                                "wire delivery: nudge 送出 (msg={}, agent={}, lane={}, method={}, count={}, activity={})",
                                msg.id,
                                agent,
                                t.lane_display,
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
                            // 送出失敗は台帳を進めず最大 MAX_ERROR_RETRIES 回まで 3s リトライ（超過後は TICK=30s に戻す）
                            let retry = record_forward_error(err_counts, key.clone(), now);
                            let err_n = err_counts.get(&key).copied().unwrap_or(1);
                            tracing::warn!(
                                "wire delivery: nudge 失敗 (msg={}, agent={}, lane={}, retry={}/{}, short_retry={}): {}",
                                msg.id,
                                agent,
                                t.lane_display,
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

/// R3-c: headless `claude -p [--resume <id>] "<prompt>"` を detached 起動する。
///
/// lane と同じ identity env (`VP_REPO/VP_LANE` — doc 40 PR-3 で VP_CWD/VP_SESSION は退役) を渡し、
/// 当該 lane の wire address で wire_recv/wire_ack できるようにする (MCP server は
/// repo/user settings から解決され、 interactive lane と同経路)。
///
/// 配信を block しないよう、 子プロセスは別 tokio task が await して reap する
/// (zombie 防止 + 終了 status を結果ログとして観測 = 簡易な結果収集)。
///
/// 注意 (daemon shutdown): in-flight の claude 子プロセスは runtime abort で孤立し得るが、
/// その場合 wire_ack が届かず pending が残るため、 次回起動の pulse で再 dispatch される
/// (idempotent に収束)。 重複処理は wire_ack の冪等性で吸収される。
fn spawn_bg_dispatch(cwd: String, repo: String, lane: String, args: Vec<String>) {
    tokio::spawn(async move {
        let mut cmd = tokio::process::Command::new("claude");
        cmd.args(&args)
            .current_dir(&cwd)
            .env("VP_REPO", &repo)
            .env("VP_LANE", &lane)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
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

// =============================================================================
// Tests — 純関数のみ (I/O 層は E2E で検証)
// =============================================================================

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

    /// pick_nudge_target 用の test lane (vp/root)。 tmux decoupling PR1 で nudge は
    /// tmux 状態を読まなくなったため tmux entry は空でよい。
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

    /// registry の `(path_key, lane)` ペアに包む test helper（path_key = "/repo/vp"）
    fn registry(l: LaneInfo) -> Vec<(String, LaneInfo)> {
        vec![("/repo/vp".to_string(), l)]
    }

    /// Running な lane は NudgeTarget (path_key, lane_display, cwd, cc_session_id) が返る (nudge 可能)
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
        // 別 lane 宛は None (offline 扱い = pending 保持)
        assert_eq!(pick_nudge_target(&lanes, "other/root"), None);
    }

    /// channel E (doc 34 §3): root session の mode が forward method を分ける。
    /// Chat lane は PtySlot を持たないため lane_nudge は構造的に失敗する — conversation_nudge へ。
    ///
    /// doc 53 R1: 判断は純関数 `nudge_method_for`（mode は呼び手が registry を直読して渡す）。
    /// 「打てる先の種類」は intent — 実体（slot の有無）で決めない（doc 53 §8.3: 実体だと
    /// 「tui だが slot が死んだ」を chat と誤判定して 1 会話 2 engine になる）。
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

    /// tmux decoupling PR1: Running なら tmux 状態に関係なく nudge 可能 (旧 TmuxMode gate 撤去)、
    /// Dead lane のみ nudge 対象外 = pending 保持。
    #[test]
    fn pick_nudges_running_regardless_of_tmux_and_skips_dead() {
        // tmux entry 無し (旧 PtySlotFallback 相当) でも Running なら nudge 可能
        let running = registry(test_lane(LaneState::Running));
        assert!(pick_nudge_target(&running, "vp/lane/lead").is_some());

        let dead = registry(test_lane(LaneState::Dead));
        assert_eq!(pick_nudge_target(&dead, "vp/lane/lead"), None);
    }

    /// R3-a: activity 供給ありの policy table — idle/waiting → Ready、busy → Busy、不在 → Offline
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
        // poll は成功したが当該 cwd に interactive session 不在 = offline (pending 保持)
        assert_eq!(recipient_readiness(true, Some(None)), Readiness::Offline);
    }

    /// R3-a: poll 不能 (None) は R2-b の degraded 挙動 (lane Running → nudge) に fallback
    #[test]
    fn readiness_degraded_falls_back_to_lane_running() {
        use crate::repo::cc_activity::CcState;
        assert_eq!(recipient_readiness(true, None), Readiness::Ready);
        assert_eq!(recipient_readiness(false, None), Readiness::Offline);
        // activity があっても lane (tmux session) が無ければ nudge 不能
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
        // doc 44 P2: フラット化で `<repo>/<name>` になった
        assert_eq!(
            wire_agent_to_lane_display("agent@vp/w1").as_deref(),
            Some("vp/lane/w1")
        );
        assert_eq!(wire_agent_to_lane_display("notify@vp"), None);
        assert_eq!(wire_agent_to_lane_display("vp-cli"), None);
        assert_eq!(wire_agent_to_lane_display("agent@"), None);
        assert_eq!(wire_agent_to_lane_display("agent@vp/"), None);
    }

    /// 回帰固定: **wire agent address → nudge 先 lane** の解決が sub でも成立すること。
    ///
    /// `wire_agent_to_lane_display` は lane address を**文字列で組み立てる**唯一の経路で、
    /// その結果を `pick_nudge_target` が `LaneAddress::to_string()` と**生の完全一致**で
    /// 照合する（間に `parse_address` を挟まない）。doc 44 P2 のフラット化で前者が旧形
    /// （`<repo>/sub/<name>`）のまま取り残され、sub 宛 wire nudge が恒久的に
    /// 「lane 不在」となって永久リトライに落ちる回帰を出した。
    ///
    /// このテストが無かったのは、2 関数を**個別には**テストしていた一方で、
    /// `pick_nudge_target` 側の fixture が lead lane 固定だったため
    /// （main は形が変わらないので回帰が無症状になる）。両者を繋いで検証する。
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

    /// R3-c: agent address → headless dispatch 用の (VP_REPO, VP_LANE)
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
        // nudge 対象外 address は identity も None
        assert_eq!(lane_identity_from_agent("notify@vp"), None);
        assert_eq!(lane_identity_from_agent("agent@"), None);
        assert_eq!(lane_identity_from_agent("agent@vp/"), None);
    }

    /// R3-c: cc_session_id ありは --resume、 なしは fresh headless
    #[test]
    fn bg_args_include_resume_when_session_known() {
        let with_id = build_bg_args(Some("sess-123"), "do it");
        assert_eq!(with_id, vec!["-p", "--resume", "sess-123", "do it"]);
        // 必ず先頭は -p (print = 非対話、 Agent View dashboard 回避)
        assert_eq!(with_id[0], "-p");

        let without_id = build_bg_args(None, "do it");
        assert_eq!(without_id, vec!["-p", "do it"]);
    }

    /// R3-c: dispatch prompt は受信→ack の導線と message_id を含む
    #[test]
    fn bg_prompt_carries_message_id_and_flow() {
        let p = bg_dispatch_prompt("msg-42");
        assert!(p.contains("msg-42"));
        assert!(p.contains("wire_recv"));
        assert!(p.contains("wire_ack"));
    }

    /// mem_1ChaZwAzw6CGZXbst9Z3RK (1a): Codex / Grok / Agy 等の非 Claude TUI lane は
    /// `claude agents --json` に載らない（`Some(None)`）が Offline 扱いせず lane_nudge で起こす。
    #[test]
    fn non_claude_tui_lane_is_ready_even_when_cc_activity_reports_none() {
        let mut codex_sub = LaneInfo {
            address: LaneAddress::sub("vp", "codex-worker"),
            agent: "claude".to_string(),
            // cross-engine root では agent_name が真の root engine を持つ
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
        // 一方 Claude TUI lane は従来通り Some(None) → Offline（channel D 対象）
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

        // EngineKind::tui_agent_capable の全 6 TUI engine は Ready、
        // 素の login shell に倒れる "shell" / "vpcode" (TUI) / 未知 agent は Unsupported で弾く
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
        // vpcode は Gui (Chat) 専用なので Gui のみ deliverable、"shell" や前後空白・大文字混じりは Gui でも false
        assert!(is_target_deliverable("vpcode", SessionMode::Gui));
        assert!(!is_target_deliverable("shell", SessionMode::Gui));
        assert!(!is_target_deliverable(" Codex ", SessionMode::Gui));
        assert!(!is_target_deliverable(" Claude ", SessionMode::Gui));
    }

    /// mem_1ChaZwAzw6CGZXbst9Z3RK (1b): 初回 nudge 後も未読かつ waiting のままの sublane は
    /// 10 分 (`RENUDGE_AFTER`) 待たず `WAKE_VERIFY_AFTER` で再トリガーし、既に読んだ/稼働中なら待つ。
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

        // count >= 2 では still_waiting_unread=true でも 15s 連射せず RENUDGE_AFTER (10分) まで待つ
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

        // error_retry_at 指定時は ERROR_RETRY_AFTER (3s) 以内に次 pulse が走る
        assert!(
            next_pulse_delay(&HashMap::new(), now, Some(now + ERROR_RETRY_AFTER))
                <= ERROR_RETRY_AFTER,
            "送出失敗時は TICK(30s) を待たず ERROR_RETRY_AFTER 以内に再試行する"
        );

        // WAKE_VERIFY_AFTER を既に過ぎた count=1 エントリ（既読だが未 ack 等）ではスピンせず TICK(30s) に戻る
        assert_eq!(
            next_pulse_delay(
                &HashMap::from([(("m1".into(), "agent@vp/w1".into()), first)]),
                now,
                None
            ),
            TICK,
            "verify_at <= now の後は 100ms スピンせず通常の TICK に戻る"
        );

        // ERROR_RETRY_AFTER (3s) の短期リトライは MAX_ERROR_RETRIES (3) 回までで打ち切り、4 回目以降は TICK(30s) に戻る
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
        // 一度成功して err_counts から消えれば再び短期リトライ枠が復活する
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

        // 1. pick_nudge_target は sessions.root の agent と progress.phase を最優先で抽出する
        let lane_with_sessions = LaneInfo {
            address: LaneAddress::sub("vp", "chat-sub"),
            agent: "claude".to_string(),
            agent_name: Some("grok".to_string()),
            sessions: Some(LaneSessionsView {
                root: 2,
                focused: 1,
                sessions: vec![
                    LaneSessionView {
                        key: 1,
                        agent: "claude".to_string(),
                        mode: SessionMode::Tui,
                        conversation: None,
                        chat_capable: true,
                        image_capable: false,
                        model_choices: vec![],
                        effort_choices: vec![],
                        settings: None,
                        permission_choices: vec![],
                        last_activity_at: None,
                        last_response_at: None,
                        progress: Some(ConversationProgressView {
                            phase: ProgressPhase::Waiting,
                            now: None,
                            error: false,
                        }),
                        acp_config: None,
                    },
                    LaneSessionView {
                        key: 2,
                        agent: "codex".to_string(),
                        mode: SessionMode::Gui,
                        conversation: None,
                        chat_capable: true,
                        image_capable: false,
                        model_choices: vec![],
                        effort_choices: vec![],
                        settings: None,
                        permission_choices: vec![],
                        last_activity_at: None,
                        last_response_at: None,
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

        // 2. is_actively_working の全分岐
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

        // 3. torn read 防止: disk の RootSessionSnapshot と LaneInfo 投影の整合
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
        // (a) disk 側で新 root #2 ("shell", Tui) に切り替わった直後の 800ms 窓:
        //     旧 root #1 ("claude", Gui) と合成せず ("shell", Tui) として不配信にする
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

        // (b) N=1 lane の Reset (`reset_to_single`: key=1・同一 agent・同一 mode のまま conversation=None) でも
        //     破棄済みの旧 cc_session_id ("gui-sess-1") や Working progress を復活させない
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

        // (b) disk 側で新 root #2 ("claude", Tui, conversation=None) に切り替わった場合も
        //     旧 Gui root #1 の cc_session_id ("gui-sess-1") や progress を引き継がない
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

        // (c) disk に session_registry ファイルが無いときは LaneInfo 側の ("vpcode", Gui) を一体維持する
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
}
