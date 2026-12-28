//! Right EdgeRail の **Chains** タブ — 明示定義の chain と、その航跡（nostos）の進み具合（design 98）。
//!
//! 上から順に 3 段の縦構成（`Chains` が常に最上部に固定されるため、`Activities` の増減で `Run` ボタンが上下にズレない）:
//! 1. **最上段 `Chains`**: `.vp.kdl` の `chain` と `.vp/{chains,tasks}/*.luau` カタログ。1 枚の外枠コンテナの中に
//!    隙間 `0px` + 1px ヘアライン境界で並べ、トポロジ紋章（`◎─○` / `○─○─◎─○ ⇢`）と直近結果ピル（`▸ ✓ 3m`）を出す
//! 2. **中段 `Activities`**: active repo の `Running` / `Queued` / `Reborn`（一時停止）/ 未確認の `Failed` /
//!    完了から [`AUTO_RETIRE_SUCCESS_WINDOW_MS`] 以内の `Succeeded`。見出し（`Activities` + 件数）は常時表示し、
//!    0 件時は控えめな 1 行 `No Activity...` を添える
//! 3. **最下段 `Log`**: 選択中 Chain の直近 7 日間・最大 4 件（[`vp_chains::MAX_HISTORY_PER_CHAIN`]）の履歴切替タブとログ本文
//!
//! 状態の正本は `<vp_state_dir>/chains/` のファイル（`vp-chains`）。GUI は読むだけで、run を進めるのは
//! 隔離 worker / launchd の job。GUI が再起動しても（`app:swap:detached` の後でも）同じ run を読み直す。
//!
//! 省 CPU の規律:
//! - 見張りは 2 段。普段は既存の 5 秒の activity tick で runs dir の mtime を見るだけ
//!   （[`VpShell::chains_ground_check`]）。タブが開いている / Queued・Running がある / 終わって 20 秒以内の
//!   run がある間だけ 1 秒の tick で読み直す（[`chains_needs_fast_tick`]）
//! - フレームを要求するのは Running の run を描く時と、Settle（~420ms）の補間中だけ。reduced motion では要求しない
//!
//! 造形と演出（`vp-rhythm` × `nostos`）:
//! - 正直な航跡（Voyage Trace）: `run.trace` に基づき、実際に `Done` で抜けた輪と通過した順方向リンクだけを点灯させる
//!   （スキップされた未通過のリカバリ輪は静かな地のまま保つ。旧形式の `trace` 無し KDL は従来位置でフォールバック）
//! - `B-2` 螺旋ノード: 周回を持つ輪は中心ソリッドドット＋外側同心軌道リング（実線二重輪）と右肩マイクロ数値ピル
//!   （走行・一時停止中は `2/3`、完了後は `×2`）で描き、走行中は外輪を光のアークが Orbit 周回する
//! - 帰還ルート（点線は差し戻しのみ）: `to < from` の後方エッジは `r = 3px` 微ラウンド直角ターンの直交点線＋上向き矢頭 `▲`。
//!   未通過の間は控えめなグレー点線、一度でも通過したらオレンジ（warning）点線に点灯して完了まで航跡を維持する
//! - `Reborn` 確認門: 生の内部文字列（`round ceiling reached (exit code 75)`）を人間向けに整え、直近ログ末尾をインライン表示する

use std::collections::{BTreeMap, HashMap, HashSet};
use std::f32::consts::PI;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName,
    CreoIconSize, CreoPill, CreoPillSize, CreoPillVariant, CreoSurface, PresenceDot, PresenceState,
    SurfaceElevation, SurfacePadding, logical_px, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, App, Bounds, Context, Hsla, InteractiveElement, IntoElement, ParentElement, Pixels,
    Rgba, ScrollHandle, SharedString, StatefulInteractiveElement, Styled, TextAlign, TextRun,
    Window, canvas, div, point,
};
use vp_chains::run::{CEILING_REACHED_NOTE, format_elapsed, is_expired_settled, now_ms};
use vp_chains::{
    CHAIN_HISTORY_TTL_MS, ChainLoadEntry, ChainRun, ChainRunState, ChainStore,
    MAX_HISTORY_PER_CHAIN, TraceOutcome,
};

use super::VpShell;
use super::ambient_path::{
    AmbientPolyline, AmbientTuning, SweepSpec, ambient_elapsed_secs, build_round_stroke_path,
    build_speedometer_arc_stroke, gravity_progress, paint_guide_line, paint_single_sweep,
    rhythm_sweep_progress,
};
use super::rrail::RrailTab;

/// Activities に出す run の上限。
pub const MAX_QUEUE_RUNS: usize = 8;
/// 完了した run（Succeeded）が Settle 余韻のあと Activities から自動退場するまでの窓。
pub const AUTO_RETIRE_SUCCESS_WINDOW_MS: u64 = 2_500;
/// 終わった run を Bottom Edge に `Done ✓` で残す時間。
pub const SETTLED_SUCCESS_WINDOW_MS: u64 = 20_000;
/// Activities が 0 件の時に出す控えめな 1 行テキスト。
pub const NO_ACTIVITY_PLACEHOLDER: &str = "No Activity...";
/// 帰還（差し戻し）点線ルートの 90° 方向転換の微ラウンド半径（論理 px）。
pub const RETURN_CORNER_RADIUS_PX: f32 = 3.0;
/// 完了ノード・リンク・ヘアラインバーの Settle の長さ（秒）。
pub const SETTLE_SECS: f32 = 0.42;
/// Settle の重力（`vp-rhythm` の減速）。
const SETTLE_GRAVITY: f32 = -1.0;
/// 展開ログの読み込み上限。
const LOG_TAIL_BYTES: u64 = 8 * 1024;
const LOG_TAIL_LINES: usize = 80;
/// Reborn（確認門）インラインログプレビューの上限。
pub const REBORN_PREVIEW_LINES: usize = 8;
const REBORN_PREVIEW_BYTES: u64 = 2 * 1024;
/// 1 秒 tick の間隔。
const FAST_TICK: Duration = Duration::from_secs(1);

// ── data ─────────────────────────────────────────────────────────────────────────────────────

/// ヘアラインバーの fill の補間（phase が進んでも飛ばさない）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProgressAnim {
    pub from: f32,
    pub to: f32,
    /// [`ambient_elapsed_secs`] の時刻。
    pub start_secs: f64,
}

impl ProgressAnim {
    /// `now_secs` の fill（`0..=1`）と、まだ動いているか。
    ///
    /// 端点は補間式を通さない。`u == 0` は `from`、`u == 1` は `to` そのもの
    /// （`from + (to - from) * k` は `k == 1` でも `to` に戻らないことがある）。
    /// `from == to` は最初から止まっている（Idle のバーが Settle のあいだ RAF を要求しない）。
    #[must_use]
    pub fn sample(&self, now_secs: f64) -> (f32, bool) {
        if !now_secs.is_finite() || !self.start_secs.is_finite() {
            return (self.to, false);
        }
        if (self.from - self.to).abs() <= f32::EPSILON {
            return (self.to, false);
        }
        if now_secs <= self.start_secs {
            return (self.from, true);
        }
        let u = ((now_secs - self.start_secs) as f32 / SETTLE_SECS).clamp(0.0, 1.0);
        if u <= 0.0 {
            return (self.from, true);
        }
        if u >= 1.0 {
            return (self.to, false);
        }
        let k = gravity_progress(u, SETTLE_GRAVITY);
        (self.from + (self.to - self.from) * k, true)
    }
}

/// 下段 `Log` ペインの選択状態。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogHistorySelection {
    pub chain_id: String,
    pub run_id: Option<String>,
}

/// 中段 `Activities` セクションの表示モデル（data）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivitiesSection<'a> {
    pub title: &'static str,
    pub count: usize,
    pub placeholder: Option<&'static str>,
    pub runs: Vec<&'a ChainRun>,
}

/// 順方向リンク（`i -> i + 1`）の状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForwardLink {
    Untraversed,
    Sweeping,
    Traversed,
}

/// 帰還（差し戻し `from -> to`, `to < from`）ルートの状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReturnRoute {
    pub from: usize,
    pub to: usize,
    pub traversed: bool,
}

/// `B-2` 螺旋ノード（二重輪＋右肩マイクロ数値ピル）の仕様。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpiralNodeSpec {
    pub round: u32,
    pub ceiling: u32,
    pub badge: Option<String>,
}

/// Chains タブと Bottom Edge が共有する UI の状態（`RrailUiState::chains`）。
#[derive(Default)]
pub struct ChainsUiState {
    /// 全 run（新しい順。repo での絞り込みは描画で行う）。
    pub runs: Vec<ChainRun>,
    pub runs_stamp: Option<SystemTime>,
    pub loaded_once: bool,
    pub refreshing: bool,
    pub refresh_pending: bool,
    /// 定義（`entries_repo` の repo のもの）。
    pub entries: Vec<ChainLoadEntry>,
    pub entries_repo: Option<PathBuf>,
    pub entries_loading: bool,
    /// 1 秒 tick が回っているか。
    pub ticking: bool,
    /// 下段 `Log` ペインで選択中の chain / run と、読み込んだログ末尾。
    pub selected_log: Option<LogHistorySelection>,
    pub log_text: Option<(String, String)>,
    /// Reborn（一時停止）の確認門カードに出す直近ログ末尾プレビュー。
    pub reborn_previews: HashMap<String, String>,
    /// Bottom Edge で見た（クリックした）失敗の run。
    pub dismissed_failed: HashSet<String>,
    /// Activities カードで Dismiss して畳んだ失敗の run（7 日履歴ログ自体は消さない）。
    pub dismissed_activities: HashSet<String>,
    pub progress_anims: HashMap<String, ProgressAnim>,
    pub scroll: ScrollHandle,
    pub log_scroll: ScrollHandle,
    /// 直前の操作の失敗（Run / Cancel / Clear）。
    pub last_error: Option<String>,
}

/// phase のノードの状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainNode {
    Done,
    Active,
    Pending,
    Failed,
    /// Cancelled で止まった先。
    Stopped,
    /// 周の上限で一時停止した輪（再開待ち）。
    Reborn,
}

// ── calculations ─────────────────────────────────────────────────────────────────────────────

/// run の phase ごとのノードの状態（calculation）。
///
/// `run.trace` がある時は実際に通過した航跡だけを反映し、未通過のリカバリ輪を `Done` に塗らない。
/// 旧形式（`run.trace` が空）の run は従来の位置ベースでフォールバックする。
#[must_use]
pub fn phase_nodes(run: &ChainRun) -> Vec<ChainNode> {
    let n = run.phases.len();
    if run.trace.is_empty() {
        return (0..n)
            .map(|i| match &run.state {
                ChainRunState::Queued => ChainNode::Pending,
                ChainRunState::Running { phase_index, .. } => match i.cmp(phase_index) {
                    std::cmp::Ordering::Less => ChainNode::Done,
                    std::cmp::Ordering::Equal => ChainNode::Active,
                    std::cmp::Ordering::Greater => ChainNode::Pending,
                },
                ChainRunState::Reborn { phase_index, .. } => match i.cmp(phase_index) {
                    std::cmp::Ordering::Less => ChainNode::Done,
                    std::cmp::Ordering::Equal => ChainNode::Reborn,
                    std::cmp::Ordering::Greater => ChainNode::Pending,
                },
                ChainRunState::Succeeded => ChainNode::Done,
                ChainRunState::Failed { phase_index, .. } => match phase_index {
                    Some(p) if i < *p => ChainNode::Done,
                    Some(p) if i == *p => ChainNode::Failed,
                    Some(_) => ChainNode::Pending,
                    None => ChainNode::Failed,
                },
                ChainRunState::Cancelled => ChainNode::Stopped,
            })
            .collect();
    }

    (0..n)
        .map(|i| {
            match &run.state {
                ChainRunState::Running { phase_index, .. } if i == *phase_index => {
                    return ChainNode::Active;
                }
                ChainRunState::Reborn { phase_index, .. } if i == *phase_index => {
                    return ChainNode::Reborn;
                }
                ChainRunState::Failed {
                    phase_index: Some(p),
                    ..
                } if i == *p => {
                    return ChainNode::Failed;
                }
                ChainRunState::Failed {
                    phase_index: None, ..
                } if run.trace.last().is_some_and(|s| s.phase_index == i) => {
                    return ChainNode::Failed;
                }
                ChainRunState::Cancelled
                    if run
                        .trace
                        .last()
                        .is_some_and(|s| s.phase_index == i && s.outcome != TraceOutcome::Done) =>
                {
                    return ChainNode::Stopped;
                }
                _ => {}
            }
            let latest_finished = run
                .trace
                .iter()
                .rev()
                .find(|s| s.phase_index == i && s.outcome != TraceOutcome::Entered)
                .map(|s| s.outcome);
            if latest_finished == Some(TraceOutcome::Done) {
                ChainNode::Done
            } else {
                ChainNode::Pending
            }
        })
        .collect()
}

/// 終わった割合（ヘアラインバーの目標）。Succeeded は未通過リカバリ輪が残っていても 1.0 に到達する。
#[must_use]
pub fn done_fraction(run: &ChainRun) -> f32 {
    if run.state == ChainRunState::Succeeded {
        return 1.0;
    }
    let n = run.phases.len().max(1) as f32;
    let done = phase_nodes(run)
        .iter()
        .filter(|s| **s == ChainNode::Done)
        .count() as f32;
    (done / n).clamp(0.0, 1.0)
}

/// 直前に終わったノードの index と、終わった時刻（Settle の起点）。
#[must_use]
pub fn settling_node(run: &ChainRun) -> Option<(usize, u64)> {
    if !run.trace.is_empty() {
        return match run.state {
            ChainRunState::Running { round: 1, .. } => {
                let prev = run
                    .trace
                    .len()
                    .checked_sub(2)
                    .and_then(|idx| run.trace.get(idx))
                    .filter(|s| {
                        s.outcome == TraceOutcome::Done && s.phase_index < run.phases.len()
                    })?;
                run.phase_started_at_ms.map(|t| (prev.phase_index, t))
            }
            ChainRunState::Succeeded => {
                let last_done = run.trace.iter().rev().find(|s| {
                    s.outcome == TraceOutcome::Done && s.phase_index < run.phases.len()
                })?;
                run.finished_at_ms.map(|t| (last_done.phase_index, t))
            }
            _ => None,
        };
    }
    match run.state {
        // 2 周目以降は同じ輪に居続けるので、手前の輪が今終わったわけではない
        ChainRunState::Running {
            phase_index,
            round: 1,
            ..
        } if phase_index > 0 => run.phase_started_at_ms.map(|t| (phase_index - 1, t)),
        ChainRunState::Succeeded => run
            .finished_at_ms
            .map(|t| (run.phases.len().saturating_sub(1), t)),
        _ => None,
    }
}

/// Settle の進み具合（`0` = 完了の瞬間の Figure、`1` = 落ち着いた Ground）。
#[must_use]
pub fn settle_progress(now_ms: u64, since_ms: u64) -> f32 {
    if now_ms <= since_ms {
        return 0.0;
    }
    let elapsed = (now_ms - since_ms) as f32;
    let window = SETTLE_SECS * 1000.0;
    if !window.is_finite() || elapsed >= window {
        return 1.0;
    }
    gravity_progress(elapsed / window, SETTLE_GRAVITY)
}

/// Execution Queue 互換の一覧（active repo のもの。走っている / 待っている / 再開待ちの run を先に、残りを新しい順で）。
#[must_use]
pub fn queue_runs<'a>(runs: &'a [ChainRun], repo: Option<&Path>) -> Vec<&'a ChainRun> {
    let mine: Vec<&ChainRun> = runs
        .iter()
        .filter(|r| repo.is_none_or(|p| r.belongs_to(p)))
        .collect();
    let (active, done): (Vec<&ChainRun>, Vec<&ChainRun>) = mine
        .into_iter()
        .partition(|r| r.state.is_active() || r.state.is_paused());
    active
        .into_iter()
        .chain(done)
        .take(MAX_QUEUE_RUNS)
        .collect()
}

/// 中段 `Activities` セクションの表示モデルを計算する（calculation）。
///
/// - `Running` / `Queued` / `Reborn`（一時停止）を先に出す
/// - 完了（`Succeeded`）は [`AUTO_RETIRE_SUCCESS_WINDOW_MS`] 以内の余韻中だけ残し、過ぎたら自動退場
/// - `Cancelled` は自動退場
/// - `Failed` は Dismiss されるまで残す（Dismiss しても 7 日間履歴ログは消さない）
/// - 0 件時はタイトル `Activities`（件数 `0`）を常時維持し、控えめな `No Activity...` を出す
#[must_use]
pub fn activities_section<'a>(
    runs: &'a [ChainRun],
    repo: Option<&Path>,
    dismissed_activities: &HashSet<String>,
    now_ms: u64,
) -> ActivitiesSection<'a> {
    let mut live_or_paused = Vec::new();
    let mut recent_or_failed = Vec::new();
    for r in runs.iter().filter(|r| repo.is_none_or(|p| r.belongs_to(p))) {
        match &r.state {
            ChainRunState::Running { .. }
            | ChainRunState::Queued
            | ChainRunState::Reborn { .. } => {
                live_or_paused.push(r);
            }
            ChainRunState::Succeeded => {
                if r.finished_at_ms
                    .is_some_and(|t| now_ms.saturating_sub(t) < AUTO_RETIRE_SUCCESS_WINDOW_MS)
                {
                    recent_or_failed.push(r);
                }
            }
            ChainRunState::Failed { .. } => {
                if !dismissed_activities.contains(&r.run_id)
                    && !is_expired_settled(r, CHAIN_HISTORY_TTL_MS, now_ms)
                {
                    recent_or_failed.push(r);
                }
            }
            ChainRunState::Cancelled => {}
        }
    }
    let visible: Vec<&ChainRun> = live_or_paused
        .into_iter()
        .chain(recent_or_failed)
        .take(MAX_QUEUE_RUNS)
        .collect();
    let count = visible.len();
    let placeholder = visible.is_empty().then_some(NO_ACTIVITY_PLACEHOLDER);
    ActivitiesSection {
        title: "Activities",
        count,
        placeholder,
        runs: visible,
    }
}

/// 順方向リンク（`i -> i + 1`）の通過状態（calculation）。すべて実線で描き、未通過リカバリへの道は光らせない。
#[must_use]
pub fn forward_links(run: &ChainRun, nodes: &[ChainNode]) -> Vec<ForwardLink> {
    let n = run.phases.len();
    (0..n.saturating_sub(1))
        .map(|i| {
            let routes_to_next = match run.phases[i].on_done.as_deref() {
                None => true,
                Some(target) => run.phases.get(i + 1).is_some_and(|p| p.id == target),
            };
            if nodes.get(i) == Some(&ChainNode::Active) && routes_to_next {
                return ForwardLink::Sweeping;
            }
            if !run.trace.is_empty() {
                let traversed = run
                    .trace
                    .windows(2)
                    .any(|w| w[0].phase_index == i && w[1].phase_index == i + 1);
                if traversed && nodes.get(i) == Some(&ChainNode::Done) {
                    ForwardLink::Traversed
                } else {
                    ForwardLink::Untraversed
                }
            } else if nodes.get(i) == Some(&ChainNode::Done)
                && nodes
                    .get(i + 1)
                    .is_some_and(|next| *next != ChainNode::Pending)
            {
                ForwardLink::Traversed
            } else {
                ForwardLink::Untraversed
            }
        })
        .collect()
}

/// トポロジ上の帰還（差し戻し `to < from`）エッジと通過有無を抽出する（calculation）。
///
/// 未通過（`traversed == false`）はグレー点線、一度でも通過したら（`traversed == true`）オレンジ点線で維持する。
#[must_use]
pub fn return_routes(run: &ChainRun) -> Vec<ReturnRoute> {
    let n = run.phases.len();
    let mut routes: BTreeMap<(usize, usize), bool> = BTreeMap::new();
    for (from, phase) in run.phases.iter().enumerate() {
        for target in [phase.on_done.as_deref(), phase.on_failed.as_deref()]
            .into_iter()
            .flatten()
        {
            if target != "exit"
                && let Some(to) = run.phases.iter().position(|p| p.id == target)
                && to < from
            {
                routes.entry((from, to)).or_insert(false);
            }
        }
    }
    for pair in run.trace.windows(2) {
        let (from, to) = (pair[0].phase_index, pair[1].phase_index);
        if to < from && from < n {
            routes.insert((from, to), true);
        }
    }
    let mut list: Vec<ReturnRoute> = routes
        .into_iter()
        .map(|((from, to), traversed)| ReturnRoute {
            from,
            to,
            traversed,
        })
        .collect();
    list.sort_by_key(|r| (r.from - r.to, r.from, r.to));
    list
}

/// 各 phase が `B-2` 螺旋ノード（二重輪＋右肩マイクロ数値ピル）を持つかを計算する（calculation）。
#[must_use]
pub fn spiral_nodes(run: &ChainRun, nodes: &[ChainNode]) -> Vec<Option<SpiralNodeSpec>> {
    run.phases
        .iter()
        .enumerate()
        .map(|(i, phase)| {
            let cursor_here = run.state.cursor().filter(|c| c.phase_index == i);
            let max_trace_round = run
                .trace
                .iter()
                .filter(|s| s.phase_index == i)
                .map(|s| s.round)
                .max()
                .unwrap_or(0);
            let is_spiral = phase.reborn_exit.is_some()
                || phase.max_rounds > 1
                || cursor_here.is_some_and(|c| c.round > 1 || c.ceiling > 1)
                || max_trace_round > 1;
            if !is_spiral {
                return None;
            }
            let node = nodes.get(i).copied().unwrap_or(ChainNode::Pending);
            let (round, ceiling, badge) = match node {
                ChainNode::Active | ChainNode::Reborn => {
                    let (r, c) =
                        cursor_here.map_or((1, phase.max_rounds.max(1)), |c| (c.round, c.ceiling));
                    (r, c, Some(format!("{r}/{c}")))
                }
                ChainNode::Done => {
                    let done_round = run
                        .trace
                        .iter()
                        .rev()
                        .find(|s| s.phase_index == i && s.outcome == TraceOutcome::Done)
                        .map_or_else(|| max_trace_round.max(1), |s| s.round);
                    (
                        done_round,
                        phase.max_rounds.max(done_round),
                        Some(format!("×{done_round}")),
                    )
                }
                ChainNode::Failed => match run.state {
                    ChainRunState::Failed {
                        phase_index: Some(p),
                        round: Some(r),
                        ..
                    } if p == i => {
                        let c = phase.max_rounds.max(r);
                        (r, c, Some(format!("{r}/{c}")))
                    }
                    _ => (1, phase.max_rounds.max(1), None),
                },
                ChainNode::Pending | ChainNode::Stopped => (0, phase.max_rounds.max(1), None),
            };
            Some(SpiralNodeSpec {
                round,
                ceiling,
                badge,
            })
        })
        .collect()
}

/// 基板配線風の `r = 3px` 微ラウンド 90° 直交帰還ポリライン（`┘←└`）を組み立てる（calculation）。
#[must_use]
pub(crate) fn build_orthogonal_return_polyline(
    x_from: f32,
    x_to: f32,
    y_start: f32,
    y_lane: f32,
    y_end: f32,
    corner_r: f32,
) -> AmbientPolyline {
    if x_from <= x_to + 0.5 || y_lane <= y_start + 0.5 || y_lane <= y_end + 0.5 {
        return AmbientPolyline::from_points(vec![
            (x_from, y_start),
            (x_from, y_lane),
            (x_to, y_lane),
            (x_to, y_end),
        ]);
    }
    let max_r = ((x_from - x_to) * 0.5)
        .min(y_lane - y_start)
        .min(y_lane - y_end);
    let r = corner_r.clamp(0.0, max_r);
    if r <= 0.25 {
        return AmbientPolyline::from_points(vec![
            (x_from, y_start),
            (x_from, y_lane),
            (x_to, y_lane),
            (x_to, y_end),
        ]);
    }
    const ARC_STEPS: usize = 5;
    let mut pts = Vec::with_capacity(4 + ARC_STEPS * 2);
    pts.push((x_from, y_start));
    let cy = y_lane - r;
    let cx_right = x_from - r;
    let cx_left = x_to + r;
    if cy > y_start + 0.05 {
        pts.push((x_from, cy));
    }
    // 右下ターン: 0 rad (+X) → PI/2 (+Y)
    for step in 1..=ARC_STEPS {
        let theta = (PI * 0.5) * (step as f32 / ARC_STEPS as f32);
        pts.push((cx_right + r * theta.cos(), cy + r * theta.sin()));
    }
    if cx_right > cx_left + 0.05 {
        pts.push((cx_left, y_lane));
    }
    // 左下ターン: PI/2 (+Y) → PI (-X)
    for step in 1..=ARC_STEPS {
        let theta = (PI * 0.5) + (PI * 0.5) * (step as f32 / ARC_STEPS as f32);
        pts.push((cx_left + r * theta.cos(), cy + r * theta.sin()));
    }
    if cy > y_end + 0.05 {
        pts.push((x_to, y_end));
    }
    AmbientPolyline::from_points(pts)
}

/// 折れ線を等間隔の点線セグメント列に分割する（calculation）。角丸も弧長に沿って滑らかに追従する。
#[must_use]
pub(crate) fn dash_polyline_segments(
    poly: &AmbientPolyline,
    dash_px: f32,
    gap_px: f32,
) -> Vec<Vec<(f32, f32)>> {
    let total = poly.total_len();
    let dash = dash_px.max(0.8);
    let step = dash + gap_px.max(0.6);
    if total <= 0.2 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut s = 0.0;
    while s < total {
        let seg = poly.extract_subpath(s, (s + dash).min(total));
        if seg.len() >= 2 {
            out.push(seg);
        }
        s += step;
    }
    out
}

/// `Reborn`（確認門）の注記を人間向けに整える（calculation）。生の内部 `exit code` 文字列は隠す。
#[must_use]
pub fn humanize_reborn_note(note: Option<&str>) -> String {
    let Some(trimmed) = note.map(str::trim).filter(|s| !s.is_empty()) else {
        return "確認待ち（Resume で続行）".to_string();
    };
    let is_default = trimmed == CEILING_REACHED_NOTE
        || trimmed
            .strip_prefix(CEILING_REACHED_NOTE)
            .is_some_and(|rest| {
                let rest = rest.trim();
                rest.starts_with('(') && rest.ends_with(')')
            });
    if is_default {
        "確認待ち（Resume で続行）".to_string()
    } else {
        trimmed.to_string()
    }
}

/// ログ文字列から末尾の空行を除いた直近 `max_lines` 行を取り出す（calculation）。
#[must_use]
pub fn tail_preview_lines(log: &str, max_lines: usize) -> String {
    if max_lines == 0 {
        return String::new();
    }
    let mut lines: Vec<&str> = log.lines().collect();
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

/// `Voyage::OneWay`（`links`）の出航バトン表記（calculation）。
#[must_use]
pub fn format_links_baton(links: &[String]) -> Option<String> {
    match links {
        [] => None,
        [only] => Some(format!("⇢ {only}")),
        [first, rest @ ..] => Some(format!("⇢ {first} +{}", rest.len())),
    }
}

/// カタログ行に出すコンパクトなトポロジ紋章（例: `◎─○` / `○─○─◎─○ ⇢ deploy`）（calculation）。
#[must_use]
pub fn spec_topology_emblem(spec: &vp_chains::ChainSpec) -> String {
    let glyph = |p: &vp_chains::ChainPhaseSpec| {
        if p.max_rounds > 1 || p.reborn_exit.is_some() {
            "◎"
        } else {
            "○"
        }
    };
    let rings = if spec.phases.len() <= 6 {
        spec.phases.iter().map(glyph).collect::<Vec<_>>().join("─")
    } else {
        let mut head: Vec<&str> = spec.phases[..4].iter().map(glyph).collect();
        head.push("…");
        if let Some(last) = spec.phases.last() {
            head.push(glyph(last));
        }
        head.join("─")
    };
    match format_links_baton(&spec.links) {
        Some(baton) => format!("{rings} {baton}"),
        None => rings,
    }
}

fn candidate_chain_runs<'a>(
    runs: &'a [ChainRun],
    chain_id: &str,
    repo: Option<&Path>,
    now_ms: u64,
) -> Vec<&'a ChainRun> {
    let mut list: Vec<&'a ChainRun> = runs
        .iter()
        .filter(|r| {
            r.chain_id == chain_id
                && repo.is_none_or(|p| r.belongs_to(p))
                && !is_expired_settled(r, CHAIN_HISTORY_TTL_MS, now_ms)
        })
        .collect();
    list.sort_by(|a, b| {
        let a_running = matches!(a.state, ChainRunState::Running { .. });
        let b_running = matches!(b.state, ChainRunState::Running { .. });
        b_running
            .cmp(&a_running)
            .then_with(|| run_age_anchor_ms(b).cmp(&run_age_anchor_ms(a)))
            .then_with(|| b.created_at_ms.cmp(&a.created_at_ms))
            .then_with(|| b.run_id.cmp(&a.run_id))
    });
    list
}

/// 下段 `Log` ペインに出す対象 Chain の直近履歴（直近 7 日以内 かつ 新しい順に最大 4 件）（calculation）。
#[must_use]
pub fn recent_chain_history<'a>(
    runs: &'a [ChainRun],
    chain_id: &str,
    repo: Option<&Path>,
    now_ms: u64,
) -> Vec<&'a ChainRun> {
    candidate_chain_runs(runs, chain_id, repo, now_ms)
        .into_iter()
        .take(MAX_HISTORY_PER_CHAIN)
        .collect()
}

/// `LogHistorySelection` から表示する最大 4 件のタブ列と実際に表示する対象 Run を解決する（calculation）。
///
/// 明示選択された `sel.run_id`（例: 複数 worktree や FIFO 先行の `Reborn` / `Running` カード）が上位 4 件の
/// 外に居る場合でも、別の run にフォールバックせず 4 枠目のタブにピン留めしてその run を返す。
#[must_use]
pub fn resolve_log_history<'a>(
    runs: &'a [ChainRun],
    sel: &LogHistorySelection,
    repo: Option<&Path>,
    now_ms: u64,
) -> (Vec<&'a ChainRun>, Option<&'a ChainRun>) {
    let candidates = candidate_chain_runs(runs, &sel.chain_id, repo, now_ms);
    let mut tabs: Vec<&'a ChainRun> = candidates
        .iter()
        .copied()
        .take(MAX_HISTORY_PER_CHAIN)
        .collect();
    if let Some(rid) = sel.run_id.as_deref() {
        if let Some(in_tabs) = tabs.iter().copied().find(|r| r.run_id == rid) {
            return (tabs, Some(in_tabs));
        }
        if let Some(explicit) = candidates.into_iter().find(|r| r.run_id == rid) {
            if tabs.len() >= MAX_HISTORY_PER_CHAIN {
                tabs[MAX_HISTORY_PER_CHAIN - 1] = explicit;
            } else {
                tabs.push(explicit);
            }
            return (tabs, Some(explicit));
        }
    }
    let active = tabs.first().copied();
    (tabs, active)
}

const fn state_mark(state: &ChainRunState) -> &'static str {
    match state {
        ChainRunState::Succeeded => "✓",
        ChainRunState::Failed { .. } => "✕",
        ChainRunState::Reborn { .. } => "↻",
        ChainRunState::Running { .. } => "●",
        ChainRunState::Queued => "◌",
        ChainRunState::Cancelled => "■",
    }
}

fn format_age_short(age_ms: u64) -> String {
    if age_ms < 60_000 {
        let s = age_ms / 1_000;
        if s == 0 {
            "now".to_string()
        } else {
            format!("{s}s")
        }
    } else if age_ms < 3_600_000 {
        format!("{}m", age_ms / 60_000)
    } else if age_ms < 86_400_000 {
        format!("{}h", age_ms / 3_600_000)
    } else {
        format!("{}d", age_ms / 86_400_000)
    }
}

fn format_duration_compact(ms: u64) -> String {
    let secs = ms / 1_000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3_600 {
        let (m, s) = (secs / 60, secs % 60);
        if s == 0 {
            format!("{m}m")
        } else {
            format!("{m}m{s}s")
        }
    } else {
        format!("{}h{}m", secs / 3_600, (secs % 3_600) / 60)
    }
}

fn run_age_anchor_ms(run: &ChainRun) -> u64 {
    run.finished_at_ms
        .or(run.started_at_ms)
        .unwrap_or(run.created_at_ms)
}

/// カタログ行の直近結果トグルピル文字列（例: `▸ ✓ 3m` / `▾ ✕ 2h`）（calculation）。
#[must_use]
pub fn format_catalog_run_pill(run: &ChainRun, selected: bool, now_ms: u64) -> String {
    let arrow = if selected { "▾" } else { "▸" };
    let mark = state_mark(&run.state);
    if run.state.is_active() {
        format!("{arrow} {mark} {}", format_elapsed(run.elapsed_ms(now_ms)))
    } else {
        let age = format_age_short(now_ms.saturating_sub(run_age_anchor_ms(run)));
        format!("{arrow} {mark} {age}")
    }
}

/// 下段 `Log` ペインの履歴切替タブ文字列（例: `✓ 3m (48s)` / `✕ 2h (19s)`）（calculation）。
#[must_use]
pub fn format_history_tab_label(run: &ChainRun, now_ms: u64) -> String {
    let mark = state_mark(&run.state);
    let dur = format_duration_compact(run.elapsed_ms(now_ms));
    if run.state.is_active() {
        format!("{mark} live ({dur})")
    } else {
        let age = format_age_short(now_ms.saturating_sub(run_age_anchor_ms(run)));
        format!("{mark} {age} ({dur})")
    }
}

/// active repo で終わっていない run の内訳（data）。R-Rail の 1 行表示とパルス判定が読む。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ActiveBreakdown {
    /// Running（パルスの対象）
    pub running: usize,
    /// Queued（待機中）
    pub queued: usize,
    /// Reborn（再開待ち）
    pub paused: usize,
}

impl ActiveBreakdown {
    #[must_use]
    pub const fn total(&self) -> usize {
        self.running + self.queued + self.paused
    }
}

/// active repo の run を状態ごとに数える（calculation）。`repo` が `None` なら全件。
#[must_use]
pub fn active_breakdown(runs: &[ChainRun], repo: Option<&Path>) -> ActiveBreakdown {
    let mut b = ActiveBreakdown::default();
    for r in runs.iter().filter(|r| repo.is_none_or(|p| r.belongs_to(p))) {
        match r.state {
            ChainRunState::Running { .. } => b.running += 1,
            ChainRunState::Queued => b.queued += 1,
            ChainRunState::Reborn { .. } => b.paused += 1,
            ChainRunState::Succeeded | ChainRunState::Failed { .. } | ChainRunState::Cancelled => {}
        }
    }
    b
}

/// Chains タブの Execution Queue 見出しの件数（active repo の Running + Queued + 再開待ち（Reborn））。
#[must_use]
pub fn active_count(runs: &[ChainRun], repo: Option<&Path>) -> usize {
    active_breakdown(runs, repo).total()
}

/// 1 秒 tick が要るか（calculation）。タブが開いている / 走っている・待っている run がある /
/// 終わって [`SETTLED_SUCCESS_WINDOW_MS`]（または [`AUTO_RETIRE_SUCCESS_WINDOW_MS`]）以内の run がある間だけ。
#[must_use]
pub fn chains_needs_fast_tick(tab_open: bool, runs: &[ChainRun], now_ms: u64) -> bool {
    let window_ms = SETTLED_SUCCESS_WINDOW_MS.max(AUTO_RETIRE_SUCCESS_WINDOW_MS);
    tab_open
        || runs.iter().any(|r| {
            r.state.is_active()
                || r.finished_at_ms
                    .is_some_and(|t| now_ms.saturating_sub(t) < window_ms)
        })
}

/// chain の直近の run（定義の行の「前回結果」）。
#[must_use]
pub fn last_run_for<'a>(
    runs: &'a [ChainRun],
    chain_id: &str,
    repo: Option<&Path>,
) -> Option<&'a ChainRun> {
    runs.iter()
        .find(|r| r.chain_id == chain_id && repo.is_none_or(|p| r.belongs_to(p)))
}

/// 状態の pill。
#[must_use]
pub const fn state_pill_variant(state: &ChainRunState) -> CreoPillVariant {
    match state {
        ChainRunState::Queued => CreoPillVariant::Neutral,
        ChainRunState::Running { .. } => CreoPillVariant::Info,
        ChainRunState::Reborn { .. } => CreoPillVariant::Warning,
        ChainRunState::Succeeded => CreoPillVariant::Success,
        ChainRunState::Failed { .. } => CreoPillVariant::Error,
        ChainRunState::Cancelled => CreoPillVariant::Warning,
    }
}

#[must_use]
pub const fn state_presence(state: &ChainRunState) -> PresenceState {
    match state {
        ChainRunState::Running { .. } | ChainRunState::Succeeded => PresenceState::Online,
        ChainRunState::Queued | ChainRunState::Reborn { .. } => PresenceState::Reconnecting,
        ChainRunState::Failed { .. } => PresenceState::Grace,
        ChainRunState::Cancelled => PresenceState::Offline,
    }
}

fn lerp_rgba(a: Rgba, b: Rgba, t: f32) -> Rgba {
    if !t.is_finite() || t >= 1.0 {
        return b;
    }
    if t <= 0.0 {
        return a;
    }
    Rgba {
        r: a.r + (b.r - a.r) * t,
        g: a.g + (b.g - a.g) * t,
        b: a.b + (b.b - a.b) * t,
        a: a.a + (b.a - a.a) * t,
    }
}

fn alpha(mut c: Rgba, a: f32) -> Rgba {
    c.a = (c.a * a).clamp(0.0, 1.0);
    c
}

/// Cancel を出すか（calculation）。走っている detached の run（`app:swap:detached` など）は止めない
/// （[`vp_chains::cancel_run`] も断る）。待っている・再開待ちの run は止められる。
#[must_use]
pub fn can_cancel(run: &ChainRun) -> bool {
    match run.state {
        ChainRunState::Running { .. } => !run.detached,
        ChainRunState::Queued | ChainRunState::Reborn { .. } => true,
        _ => false,
    }
}

// ── 鎖トラックの描画 ─────────────────────────────────────────────────────────────────────────

/// 鎖トラックの色（テーマから）。
#[derive(Debug, Clone, Copy)]
pub struct TrackPalette {
    pub figure: Rgba,
    pub settled: Rgba,
    pub ground: Rgba,
    pub error: Rgba,
    /// 一時停止（Reborn）の輪。
    pub warning: Rgba,
    pub surface: Rgba,
}

impl TrackPalette {
    #[must_use]
    pub fn from_theme(theme: &creo_ui_gpui::CreoTheme) -> Self {
        Self {
            figure: to_rgba(theme.brand_primary),
            settled: to_rgba(theme.semantic_success),
            ground: to_rgba(theme.text_tertiary),
            error: to_rgba(theme.semantic_error),
            warning: to_rgba(theme.semantic_warning),
            surface: to_rgba(theme.surface_surface),
        }
    }
}

/// 鎖トラック 1 本の描画入力（canvas に値で渡す）。
#[derive(Debug, Clone)]
pub(crate) struct TrackInput {
    pub nodes: Vec<ChainNode>,
    pub forward_links: Vec<ForwardLink>,
    pub return_routes: Vec<ReturnRoute>,
    pub spirals: Vec<Option<SpiralNodeSpec>>,
    /// 直前に終わったノードと Settle の進み具合（`0..=1`）。
    pub settling: Option<(usize, f32)>,
    pub palette: TrackPalette,
    pub tuning: AmbientTuning,
    /// ノードの半径（論理 px）。
    pub radius: f32,
    /// `B-2` 二重輪・右肩マイクロ数値ピル・帰還点線ルートを描くか（Bottom Strip の極小ドットでは `false`）。
    pub show_details: bool,
}

impl TrackInput {
    #[must_use]
    pub fn for_run(
        run: &ChainRun,
        now_ms: u64,
        palette: TrackPalette,
        tuning: AmbientTuning,
        radius: f32,
        show_details: bool,
    ) -> Self {
        let nodes = phase_nodes(run);
        let forward_links = forward_links(run, &nodes);
        let return_routes = if show_details {
            return_routes(run)
        } else {
            Vec::new()
        };
        let spirals = if show_details {
            spiral_nodes(run, &nodes)
        } else {
            vec![None; nodes.len()]
        };
        let settling = settling_node(run).map(|(i, since)| (i, settle_progress(now_ms, since)));
        Self {
            nodes,
            forward_links,
            return_routes,
            spirals,
            settling,
            palette,
            tuning,
            radius,
            show_details,
        }
    }

    /// 次のフレームが要るか（走っている、または Settle の途中。reduced motion では要らない）。
    #[must_use]
    pub fn animates(&self) -> bool {
        !self.tuning.reduced_motion
            && (self.nodes.contains(&ChainNode::Active)
                || self.settling.is_some_and(|(_, u)| u < 1.0))
    }

    fn has_badges(&self) -> bool {
        self.show_details
            && self
                .spirals
                .iter()
                .any(|s| s.as_ref().and_then(|sp| sp.badge.as_ref()).is_some())
    }

    fn has_any_spiral(&self) -> bool {
        self.show_details && self.spirals.iter().any(Option::is_some)
    }

    fn outer_radius(&self) -> f32 {
        self.radius + 3.0
    }

    fn node_center_y(&self, bounds_h: f32) -> f32 {
        if !self.show_details {
            return bounds_h * 0.5;
        }
        let ring_r = if self.has_any_spiral() {
            self.outer_radius()
        } else {
            self.radius + 1.5
        };
        let top_pad = if self.has_badges() { 10.5 } else { 3.0 };
        top_pad + ring_r
    }

    /// トラック canvas の推奨論理高さ（右肩バッジと帰還点線レーンが切れない高さを確保）。
    #[must_use]
    pub fn canvas_height(&self) -> f32 {
        if !self.show_details {
            return (self.radius * 2.0 + 3.0).max(8.0);
        }
        let ring_r = if self.has_any_spiral() {
            self.outer_radius()
        } else {
            self.radius + 1.5
        };
        let y = self.node_center_y(0.0);
        let lanes = self.return_routes.len();
        let bottom = if lanes == 0 {
            ring_r + 3.0
        } else {
            ring_r + 8.5 + (lanes.saturating_sub(1) as f32) * 5.0 + 4.0
        };
        y + bottom
    }

    fn done_color(&self, index: usize) -> Rgba {
        match self.settling {
            Some((i, u)) if i == index && !self.tuning.reduced_motion => {
                lerp_rgba(self.palette.figure, self.palette.settled, u)
            }
            _ => self.palette.settled,
        }
    }
}

fn paint_dot(
    window: &mut Window,
    origin: gpui::Point<Pixels>,
    x: f32,
    y: f32,
    r: f32,
    color: Rgba,
) {
    // 端の丸い極短の線 = 円
    if let Some(path) = build_round_stroke_path(origin, &[(x, y), (x + 0.01, y)], r * 2.0) {
        window.paint_path(path, color);
    }
}

struct MicroBadgeSpec<'a> {
    node_x: f32,
    node_y: f32,
    outer_r: f32,
    badge: &'a str,
    accent: Rgba,
    surface: Rgba,
}

fn paint_micro_badge(
    window: &mut Window,
    cx: &mut App,
    origin: gpui::Point<Pixels>,
    canvas_w: f32,
    spec: MicroBadgeSpec<'_>,
) {
    let MicroBadgeSpec {
        node_x,
        node_y,
        outer_r,
        badge,
        accent,
        surface,
    } = spec;
    if badge.is_empty() || canvas_w < 16.0 {
        return;
    }
    let font_size = logical_px(8.5);
    let run = TextRun {
        len: badge.len(),
        font: window.text_style().font(),
        color: Hsla::from(accent),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let line = window.text_system().shape_line(
        SharedString::from(badge.to_string()),
        font_size,
        &[run],
        None,
    );
    let text_w = line.width.as_f32();
    let pill_h = 11.5_f32;
    let pad_x = 3.5_f32;
    let pill_w = (text_w + pad_x * 2.0).max(pill_h + 2.0);
    let left_x = (node_x + outer_r * 0.4).clamp(0.0, (canvas_w - pill_w).max(0.0));
    let top_y = (node_y - outer_r - pill_h + 2.5).max(0.5);
    let yc = top_y + pill_h * 0.5;
    let cap_r = pill_h * 0.5;
    let x0 = left_x + cap_r;
    let x1 = (left_x + pill_w - cap_r).max(x0 + 0.05);

    // LineCap::Round によるカプセル外枠（1px ボーダー）+ 内面塗潰し
    if let Some(border) = build_round_stroke_path(origin, &[(x0, yc), (x1, yc)], pill_h) {
        window.paint_path(border, alpha(accent, 0.72));
    }
    if let Some(bg) = build_round_stroke_path(origin, &[(x0, yc), (x1, yc)], pill_h - 1.8) {
        window.paint_path(bg, surface);
    }
    let text_x = left_x + (pill_w - text_w) * 0.5;
    let text_origin = point(
        origin.x + logical_px(text_x),
        origin.y + logical_px(top_y + 0.5),
    );
    let _ = line.paint(
        text_origin,
        logical_px(pill_h - 1.0),
        TextAlign::Left,
        None,
        window,
        cx,
    );
}

/// 鎖トラックを描く（canvas の paint）。
pub(crate) fn paint_track(
    window: &mut Window,
    cx: &mut App,
    bounds: Bounds<Pixels>,
    input: &TrackInput,
) {
    let n = input.nodes.len();
    if n == 0 {
        return;
    }
    if input.animates() {
        window.request_animation_frame();
    }
    let w = bounds.size.width.as_f32().max(0.0);
    let h = bounds.size.height.as_f32().max(1.0);
    let r = input.radius;
    let outer_r = input.outer_radius();
    let y = input.node_center_y(h);
    let edge_r = if input.has_any_spiral() { outer_r } else { r };
    let right_margin = if input.has_badges() {
        edge_r + 14.0
    } else {
        edge_r + 2.0
    };
    let left_margin = edge_r + 2.0;
    let span = (w - left_margin - right_margin).max(0.0);
    let xs: Vec<f32> = (0..n)
        .map(|i| {
            if n == 1 {
                w * 0.5
            } else {
                left_margin + span * i as f32 / (n - 1) as f32
            }
        })
        .collect();
    let origin = bounds.origin;
    let link_w = 1.6;
    let now = ambient_elapsed_secs();

    // 1. 帰還（差し戻し `to < from`）点線ルート（点線は帰還ルート専用）
    if input.show_details {
        for (lane_idx, route) in input.return_routes.iter().enumerate() {
            if route.from >= n || route.to >= route.from {
                continue;
            }
            let x_from = xs[route.from];
            let x_to = xs[route.to];
            let from_clear = if input.spirals.get(route.from).is_some_and(Option::is_some) {
                outer_r + 1.8
            } else {
                r + 1.8
            };
            let to_clear = if input.spirals.get(route.to).is_some_and(Option::is_some) {
                outer_r + 2.2
            } else {
                r + 2.2
            };
            let y_start = y + from_clear;
            let y_tip = y + to_clear;
            let y_lane = y
                + (if input.has_any_spiral() { outer_r } else { r })
                + 8.5
                + (lane_idx as f32) * 5.0;
            let color = if route.traversed {
                alpha(input.palette.warning, 0.92)
            } else {
                alpha(input.palette.ground, 0.38)
            };
            let poly = build_orthogonal_return_polyline(
                x_from,
                x_to,
                y_start,
                y_lane,
                y_tip + 1.4,
                RETURN_CORNER_RADIUS_PX,
            );
            for seg in dash_polyline_segments(&poly, 3.2, 2.4) {
                if let Some(path) = build_round_stroke_path(origin, &seg, 1.25) {
                    window.paint_path(path, color);
                }
            }
            // 着側ノード真下に刺さる真上向き矢頭 ▲
            let arrow = [
                (x_to - 2.3, y_tip + 3.2),
                (x_to, y_tip),
                (x_to + 2.3, y_tip + 3.2),
            ];
            if let Some(head) = build_round_stroke_path(origin, &arrow, 1.35) {
                window.paint_path(head, color);
            }
        }
    }

    // 2. 順方向リンク（すべて実線。未通過はグレー実線、通過済みは Settle / グリーン実線）
    for i in 0..n.saturating_sub(1) {
        let r0 = if input.show_details && input.spirals.get(i).is_some_and(Option::is_some) {
            outer_r + 1.4
        } else {
            r + 1.0
        };
        let r1 = if input.show_details && input.spirals.get(i + 1).is_some_and(Option::is_some) {
            outer_r + 1.4
        } else {
            r + 1.0
        };
        let (x0, x1) = (xs[i] + r0, xs[i + 1] - r1);
        if x1 - x0 < 1.0 {
            continue;
        }
        let poly = AmbientPolyline::horizontal(y, x0, x1);
        let link_state =
            input
                .forward_links
                .get(i)
                .copied()
                .unwrap_or_else(|| match input.nodes[i] {
                    ChainNode::Done => ForwardLink::Traversed,
                    ChainNode::Active => ForwardLink::Sweeping,
                    _ => ForwardLink::Untraversed,
                });
        match link_state {
            ForwardLink::Traversed => {
                let color = input.done_color(i);
                paint_guide_line(window, origin, &poly, color, link_w, 0.9);
            }
            ForwardLink::Sweeping => {
                paint_guide_line(window, origin, &poly, input.palette.ground, link_w, 0.35);
                if !input.tuning.reduced_motion
                    && let Some(p) = rhythm_sweep_progress(
                        now,
                        input.tuning.branch_timing(),
                        0.0,
                        input.tuning.gravity,
                    )
                {
                    paint_single_sweep(
                        window,
                        origin,
                        &poly,
                        SweepSpec {
                            color: input.palette.figure,
                            width_px: link_w * 1.4,
                            tail_len_px: ((x1 - x0) * 0.6).clamp(8.0, 80.0),
                            opacity: input.tuning.sweep_opacity.max(0.5),
                        },
                        p,
                    );
                }
            }
            ForwardLink::Untraversed => {
                paint_guide_line(window, origin, &poly, input.palette.ground, link_w, 0.28);
            }
        }
    }

    // 3. ノード（通常輪 または `B-2` 同心二重軌道＋中心ソリッドドット。外周もすべて実線）
    for (i, node) in input.nodes.iter().enumerate() {
        let x = xs[i];
        let is_spiral = input.show_details && input.spirals.get(i).is_some_and(Option::is_some);
        if is_spiral {
            let center = point(origin.x + logical_px(x), origin.y + logical_px(y));
            let core_r = (r * 0.58).max(2.1);
            let orbit_w = 1.35;
            match node {
                ChainNode::Done => {
                    let c = input.done_color(i);
                    if let Some(ring) =
                        build_speedometer_arc_stroke(center, outer_r, 0.0, 359.4, orbit_w)
                    {
                        window.paint_path(ring, alpha(c, 0.88));
                    }
                    paint_dot(window, origin, x, y, core_r, c);
                }
                ChainNode::Active => {
                    paint_dot(
                        window,
                        origin,
                        x,
                        y,
                        outer_r + 2.0,
                        alpha(input.palette.figure, 0.14),
                    );
                    if let Some(ring) =
                        build_speedometer_arc_stroke(center, outer_r, 0.0, 359.4, orbit_w)
                    {
                        window.paint_path(ring, alpha(input.palette.figure, 0.32));
                    }
                    if !input.tuning.reduced_motion {
                        let cycle = f64::from((input.tuning.beat_secs() * 2.0).max(0.4));
                        let deg = ((now.rem_euclid(cycle) / cycle) as f32) * 360.0;
                        if let Some(tail) =
                            build_speedometer_arc_stroke(center, outer_r, deg, 108.0, orbit_w)
                        {
                            window.paint_path(tail, alpha(input.palette.figure, 0.55));
                        }
                        if let Some(head) = build_speedometer_arc_stroke(
                            center,
                            outer_r,
                            deg + 74.0,
                            36.0,
                            orbit_w * 1.25,
                        ) {
                            window.paint_path(head, input.palette.figure);
                        }
                    }
                    paint_dot(window, origin, x, y, core_r, input.palette.figure);
                }
                ChainNode::Reborn => {
                    paint_dot(
                        window,
                        origin,
                        x,
                        y,
                        outer_r + 1.8,
                        alpha(input.palette.warning, 0.16),
                    );
                    if let Some(ring) =
                        build_speedometer_arc_stroke(center, outer_r, 0.0, 359.4, orbit_w + 0.15)
                    {
                        window.paint_path(ring, input.palette.warning);
                    }
                    paint_dot(window, origin, x, y, core_r, input.palette.warning);
                }
                ChainNode::Pending | ChainNode::Stopped => {
                    if let Some(ring) =
                        build_speedometer_arc_stroke(center, outer_r, 0.0, 359.4, orbit_w)
                    {
                        window.paint_path(ring, alpha(input.palette.ground, 0.36));
                    }
                    paint_dot(
                        window,
                        origin,
                        x,
                        y,
                        core_r * 0.85,
                        alpha(input.palette.ground, 0.48),
                    );
                }
                ChainNode::Failed => {
                    if let Some(ring) =
                        build_speedometer_arc_stroke(center, outer_r, 0.0, 359.4, orbit_w)
                    {
                        window.paint_path(ring, alpha(input.palette.error, 0.78));
                    }
                    let k = r * 0.72;
                    for (a, b) in [
                        ((x - k, y - k), (x + k, y + k)),
                        ((x - k, y + k), (x + k, y - k)),
                    ] {
                        if let Some(path) = build_round_stroke_path(origin, &[a, b], 1.7) {
                            window.paint_path(path, input.palette.error);
                        }
                    }
                }
            }
        } else {
            match node {
                ChainNode::Done => paint_dot(window, origin, x, y, r, input.done_color(i)),
                ChainNode::Active => {
                    paint_dot(
                        window,
                        origin,
                        x,
                        y,
                        r + 2.5,
                        alpha(input.palette.figure, 0.22),
                    );
                    paint_dot(window, origin, x, y, r, input.palette.figure);
                    paint_dot(window, origin, x, y, r * 0.45, input.palette.surface);
                }
                ChainNode::Pending | ChainNode::Stopped => {
                    paint_dot(window, origin, x, y, r, alpha(input.palette.ground, 0.55));
                    paint_dot(window, origin, x, y, r - 1.3, input.palette.surface);
                }
                ChainNode::Reborn => {
                    paint_dot(
                        window,
                        origin,
                        x,
                        y,
                        r + 2.0,
                        alpha(input.palette.warning, 0.2),
                    );
                    paint_dot(window, origin, x, y, r, input.palette.warning);
                    paint_dot(window, origin, x, y, r - 1.4, input.palette.surface);
                    paint_dot(window, origin, x, y, r * 0.35, input.palette.warning);
                }
                ChainNode::Failed => {
                    let k = r * 0.8;
                    for (a, b) in [
                        ((x - k, y - k), (x + k, y + k)),
                        ((x - k, y + k), (x + k, y - k)),
                    ] {
                        if let Some(path) = build_round_stroke_path(origin, &[a, b], 1.8) {
                            window.paint_path(path, input.palette.error);
                        }
                    }
                }
            }
        }
    }

    // 4. `B-2` 右肩マイクロ数値ピル（`2/3` / `×2`）
    if input.show_details {
        for (i, sp) in input.spirals.iter().enumerate() {
            if i < n
                && let Some(badge) = sp.as_ref().and_then(|s| s.badge.as_deref())
            {
                let accent = match input.nodes[i] {
                    ChainNode::Active => input.palette.figure,
                    ChainNode::Reborn => input.palette.warning,
                    ChainNode::Done => input.done_color(i),
                    ChainNode::Failed => input.palette.error,
                    ChainNode::Pending | ChainNode::Stopped => input.palette.ground,
                };
                paint_micro_badge(
                    window,
                    cx,
                    origin,
                    w,
                    MicroBadgeSpec {
                        node_x: xs[i],
                        node_y: y,
                        outer_r,
                        badge,
                        accent,
                        surface: input.palette.surface,
                    },
                );
            }
        }
    }
}

/// ヘアラインバーの描画入力。canvas クロージャへ値で渡す。
#[derive(Clone, Copy)]
pub(crate) struct HairlinePaint {
    pub fill: f32,
    pub fill_moving: bool,
    pub running: bool,
    pub color: Rgba,
    pub palette: TrackPalette,
    pub tuning: AmbientTuning,
}

/// ヘアラインバー（2px）。fill は補間済みの値を受け、走っている間は fill の上をスイープが通る。
pub(crate) fn paint_hairline(window: &mut Window, bounds: Bounds<Pixels>, paint: HairlinePaint) {
    let HairlinePaint {
        fill,
        fill_moving,
        running,
        color,
        palette,
        tuning,
    } = paint;
    let w = bounds.size.width.as_f32().max(0.0);
    let h = bounds.size.height.as_f32().max(1.0);
    let y = h * 0.5;
    if w < 4.0 {
        return;
    }
    if !tuning.reduced_motion && (fill_moving || running) {
        window.request_animation_frame();
    }
    let track = AmbientPolyline::horizontal(y, 1.0, w - 1.0);
    paint_guide_line(window, bounds.origin, &track, palette.ground, h, 0.18);
    let end = 1.0 + (w - 2.0) * fill.clamp(0.0, 1.0);
    if end > 1.5 {
        let filled = AmbientPolyline::horizontal(y, 1.0, end);
        paint_guide_line(window, bounds.origin, &filled, color, h, 0.9);
    }
    if running
        && !tuning.reduced_motion
        && let Some(p) = rhythm_sweep_progress(
            ambient_elapsed_secs(),
            tuning.band_timing(),
            0.0,
            tuning.gravity,
        )
    {
        paint_single_sweep(
            window,
            bounds.origin,
            &track,
            SweepSpec {
                color: palette.figure,
                width_px: h,
                tail_len_px: (w * 0.35).clamp(24.0, 160.0),
                opacity: tuning.sweep_opacity.max(0.45),
            },
            p,
        );
    }
}

// ── rendering ────────────────────────────────────────────────────────────────────────────────

pub(crate) fn active_repo_root(shell: &VpShell) -> Option<PathBuf> {
    crate::daemon::pollers::resolve_active_repo_path(&shell.ui.sidebar_state).map(PathBuf::from)
}

fn section_heading(
    title: &str,
    right: Option<AnyElement>,
    theme: &creo_ui_gpui::CreoTheme,
) -> AnyElement {
    let mut row = div()
        .w_full()
        .px(logical_px(tokens::SPACING_S))
        .pt(logical_px(tokens::SPACING_S))
        .pb(logical_px(tokens::SPACING_XS))
        .flex()
        .items_center()
        .justify_between()
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(title.to_string())),
        );
    if let Some(r) = right {
        row = row.child(r);
    }
    row.into_any_element()
}

fn chain_display_label(entries: &[ChainLoadEntry], runs: &[ChainRun], chain_id: &str) -> String {
    if let Some(spec) = vp_chains::find_chain(entries, chain_id) {
        return spec.label.clone();
    }
    if let Some(run) = runs.iter().find(|r| r.chain_id == chain_id) {
        return run.label.clone();
    }
    chain_id.to_string()
}

pub(crate) fn render_chains_tab(shell: &mut VpShell, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let repo = active_repo_root(shell);
    let now = now_ms();
    let metrics = super::editor_host::read_editor_metrics(&shell.editor_host, cx);
    let tuning = AmbientTuning::from_metrics(&metrics, cx.creo_reduced_motion());
    let palette = TrackPalette::from_theme(&theme);
    let now_secs = ambient_elapsed_secs();

    let mut body = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS));

    if let Some(err) = shell.rrail_ui.chains.last_error.clone() {
        body = body.child(
            div()
                .mx(logical_px(tokens::SPACING_S))
                .mt(logical_px(tokens::SPACING_S))
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.semantic_error))
                .child(SharedString::from(err)),
        );
    }

    // 1. 最上段: Chains カタログ（1 枚の外枠コンテナに隙間 0px + 1px ヘアライン境界で積む）
    let reload = CreoButton::new("rrail-chains-reload", "Reload")
        .variant(CreoButtonVariant::Ghost)
        .size(CreoButtonSize::S)
        .on_click(cx.listener(|shell, _ev, _win, cx| {
            shell.reload_chain_entries(true, cx);
        }))
        .into_any_element();
    body = body.child(section_heading("Chains", Some(reload), &theme));

    let entries = shell.rrail_ui.chains.entries.clone();
    if shell.rrail_ui.chains.entries_loading && entries.is_empty() {
        body = body.child(
            div()
                .px(logical_px(tokens::SPACING_S))
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("読み込み中…"),
        );
    } else if entries.is_empty() {
        body = body.child(
            div()
                .px(logical_px(tokens::SPACING_S))
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("定義なし — .vp.kdl に chain \"<path>.luau\" を書くか、.vp/chains/*.luau を置く"),
        );
    } else {
        let total_entries = entries.len();
        let mut catalog_box = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(logical_px(0.0))
            .rounded(logical_px(tokens::RADIUS_M))
            .border_1()
            .border_color(to_rgba(theme.surface_border))
            .bg(to_rgba(theme.surface_surface))
            .overflow_hidden();
        for (i, entry) in entries.iter().enumerate() {
            let has_divider = i + 1 < total_entries;
            let row = render_entry_row(shell, entry, i, has_divider, repo.as_deref(), now, cx);
            catalog_box = catalog_box.child(row);
        }
        body = body.child(div().px(logical_px(tokens::SPACING_S)).child(catalog_box));
    }

    // 2. 中段: Activities（見出し + 件数は常時表示。0 件時は控えめな "No Activity..." 1 行テキスト）
    let act_runs: Vec<ChainRun> = {
        let sec = activities_section(
            &shell.rrail_ui.chains.runs,
            repo.as_deref(),
            &shell.rrail_ui.chains.dismissed_activities,
            now,
        );
        body = body.child(section_heading(
            sec.title,
            Some(
                div()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child(SharedString::from(sec.count.to_string()))
                    .into_any_element(),
            ),
            &theme,
        ));
        if let Some(placeholder) = sec.placeholder {
            body = body.child(
                div()
                    .px(logical_px(tokens::SPACING_S))
                    .pb(logical_px(tokens::SPACING_XS))
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child(placeholder),
            );
        }
        sec.runs.into_iter().cloned().collect()
    };
    for run in &act_runs {
        let card = render_run_card(
            shell,
            run,
            repo.as_deref(),
            now,
            now_secs,
            palette,
            tuning,
            cx,
        );
        body = body.child(div().px(logical_px(tokens::SPACING_S)).child(card));
    }

    // 3. 最下段: Log（選択中 Chain がある時のみ表示。直近 7 日間・最大 4 件の履歴切替タブ＋ログ本文）
    if let Some(sel) = shell.rrail_ui.chains.selected_log.clone() {
        let log_section = render_log_section(shell, &sel, &entries, repo.as_deref(), now, cx);
        body = body.child(log_section);
    }

    body = body.child(div().h(logical_px(tokens::SPACING_M)));

    div()
        .id("rrail-chains-scroll")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .track_scroll(&shell.rrail_ui.chains.scroll)
        .child(body)
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_run_card(
    shell: &mut VpShell,
    run: &ChainRun,
    repo: Option<&Path>,
    now: u64,
    now_secs: f64,
    palette: TrackPalette,
    tuning: AmbientTuning,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let id = run.run_id.clone();
    let chain_id = run.chain_id.clone();
    let running = matches!(run.state, ChainRunState::Running { .. });

    let mut head = div()
        .w_full()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            PresenceDot::new(
                SharedString::from(format!("chain-dot-{id}")),
                state_presence(&run.state),
            )
            .diameter(7.0),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(to_rgba(theme.text_primary))
                .child(SharedString::from(run.label.clone())),
        )
        .child(
            div()
                .flex_shrink_0()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(format_elapsed(run.elapsed_ms(now)))),
        );
    if run.state.is_paused() {
        let rid = id.clone();
        head = head.child(
            CreoButton::new(SharedString::from(format!("chain-resume-{id}")), "Resume")
                .variant(CreoButtonVariant::Primary)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.resume_chain_run(rid.clone(), cx);
                })),
        );
    }
    if can_cancel(run) {
        let rid = id.clone();
        head = head.child(
            CreoButton::new(SharedString::from(format!("chain-cancel-{id}")), "Cancel")
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.cancel_chain_run(rid.clone(), cx);
                })),
        );
    }
    if matches!(run.state, ChainRunState::Failed { .. }) {
        let rid = id.clone();
        head = head.child(
            CreoButton::new(SharedString::from(format!("chain-dismiss-{id}")), "Dismiss")
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.dismiss_failed_run(rid.clone(), cx);
                })),
        );
    }

    let log_selected = shell
        .rrail_ui
        .chains
        .selected_log
        .as_ref()
        .filter(|s| s.chain_id == chain_id)
        .and_then(|s| resolve_log_history(&shell.rrail_ui.chains.runs, s, repo, now).1)
        .is_some_and(|active| active.run_id == id);
    let cid_for_log = chain_id.clone();
    let rid_for_log = id.clone();
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let log_toggle = div()
        .id(SharedString::from(format!("chain-log-toggle-{id}")))
        .cursor_pointer()
        .px(logical_px(4.0))
        .py(logical_px(1.0))
        .rounded(logical_px(tokens::RADIUS_XS))
        .hover(move |s| s.bg(hover_bg))
        .flex()
        .items_center()
        .gap(logical_px(2.0))
        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
        .text_color(to_rgba(if log_selected {
            theme.brand_primary
        } else {
            theme.text_tertiary
        }))
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            shell.toggle_run_log(cid_for_log.clone(), rid_for_log.clone(), cx);
        }))
        .child(
            CreoIcon::new(if log_selected {
                CreoIconName::ChevronDown
            } else {
                CreoIconName::ChevronRight
            })
            .size(CreoIconSize::Xs)
            .rgb(if log_selected {
                theme.brand_primary
            } else {
                theme.text_tertiary
            }),
        )
        .child("Log");

    let meta = div()
        .w_full()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(logical_px(4.0))
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(logical_px(4.0))
                .child(
                    CreoPill::new(SharedString::from(run.progress_label()))
                        .variant(state_pill_variant(&run.state))
                        .size(CreoPillSize::S),
                )
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(format!(
                            "{} · slot {}",
                            run.chain_id, run.slot
                        ))),
                ),
        )
        .child(log_toggle);

    // 鎖トラック（`B-2` 二重輪 + 右肩数値バッジ + `r=3px` 直交点線帰還ルート）+ `links` 出航バトン
    let track = TrackInput::for_run(run, now, palette, tuning, 4.5, true);
    let track_h = track.canvas_height();
    let nodes_snapshot = track.nodes.clone();
    let track_canvas = canvas(
        |b, _, _| b,
        move |b, _, window, cx| paint_track(window, cx, b, &track),
    )
    .flex_1()
    .min_w_0()
    .h(logical_px(track_h));

    let track_row = if let Some(baton) = format_links_baton(&run.links) {
        div()
            .w_full()
            .flex()
            .items_center()
            .gap(logical_px(4.0))
            .child(track_canvas)
            .child(
                div()
                    .flex_shrink_0()
                    .px(logical_px(4.0))
                    .py(logical_px(1.0))
                    .rounded(logical_px(tokens::RADIUS_XS))
                    .bg(to_rgba(theme.surface_bg_subtle))
                    .text_size(logical_px(10.0))
                    .text_color(to_rgba(theme.text_secondary))
                    .child(SharedString::from(baton)),
            )
            .into_any_element()
    } else {
        track_canvas.w_full().into_any_element()
    };

    let mut labels = div().w_full().flex().gap(logical_px(2.0));
    for (i, p) in run.phases.iter().enumerate() {
        let node = nodes_snapshot.get(i).copied().unwrap_or(ChainNode::Pending);
        let color = match node {
            ChainNode::Active => theme.text_primary,
            ChainNode::Done => theme.text_secondary,
            ChainNode::Failed => theme.semantic_error,
            ChainNode::Reborn => theme.semantic_warning,
            _ => theme.text_tertiary,
        };
        let align_end = run.phases.len() > 1 && i + 1 == run.phases.len();
        let align_start = run.phases.len() > 1 && i == 0;
        let mut l = div()
            .flex_1()
            .min_w_0()
            .truncate()
            .text_size(logical_px(10.0))
            .text_color(to_rgba(color))
            .child(SharedString::from(format!("{}. {}", i + 1, p.label)));
        l = if align_end {
            l.text_right()
        } else if align_start {
            l
        } else {
            l.text_center()
        };
        labels = labels.child(l);
    }

    // ヘアラインバー（fill は Settle で追従）
    let target = done_fraction(run);
    let (fill, moving) = shell
        .rrail_ui
        .chains
        .progress_anims
        .get(&run.run_id)
        .map_or((target, false), |a| a.sample(now_secs));
    let bar_color = match run.state {
        ChainRunState::Failed { .. } => palette.error,
        ChainRunState::Running { .. } => palette.figure,
        ChainRunState::Reborn { .. } => palette.warning,
        _ => palette.settled,
    };
    let bar = canvas(
        |b, _, _| b,
        move |b, _, window, _| {
            paint_hairline(
                window,
                b,
                HairlinePaint {
                    fill,
                    fill_moving: moving,
                    running,
                    color: bar_color,
                    palette,
                    tuning,
                },
            );
        },
    )
    .w_full()
    .h(logical_px(2.0));

    let mut card = CreoSurface::new()
        .elevation(SurfaceElevation::Card)
        .padding(SurfacePadding::S)
        .map_div(|d| d.w_full().flex().flex_col().gap(logical_px(6.0)))
        .child(head)
        .child(meta)
        .child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(logical_px(2.0))
                .child(track_row)
                .child(labels),
        )
        .child(bar);

    if let ChainRunState::Failed { error, .. } = &run.state {
        card = card.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.semantic_error))
                .child(SharedString::from(format!("✕ {error}"))),
        );
    }
    if let ChainRunState::Reborn {
        round,
        ceiling,
        note,
        ..
    } = &run.state
    {
        let gate_note = humanize_reborn_note(note.as_deref());
        let preview = shell
            .rrail_ui
            .chains
            .reborn_previews
            .get(&id)
            .cloned()
            .unwrap_or_default();
        let preview_text = if preview.is_empty() {
            "（直近ログなし）".to_string()
        } else {
            preview
        };
        let preview_entity = shell.rrail_ui.text_cache.get_or_sync(
            &format!("rrail-chain-reborn:{id}"),
            &preview_text,
            tokens::TYPOGRAPHY_SIZE_XS,
            true,
            Some(to_hsla(theme.text_secondary)),
            cx,
        );
        card = card.child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(logical_px(4.0))
                .p(logical_px(tokens::SPACING_XS))
                .rounded(logical_px(tokens::RADIUS_XS))
                .border_1()
                .border_color(alpha(to_rgba(theme.semantic_warning), 0.38))
                .bg(to_rgba(theme.surface_bg_subtle))
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(to_rgba(theme.semantic_warning))
                        .child(SharedString::from(format!(
                            "↻ Round {round}/{ceiling} · {gate_note}"
                        ))),
                )
                .child(preview_entity),
        );
    }

    div().w_full().child(card).into_any_element()
}

fn render_entry_row(
    shell: &VpShell,
    entry: &ChainLoadEntry,
    index: usize,
    has_divider: bool,
    repo: Option<&Path>,
    now: u64,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let mut row_box = div()
        .w_full()
        .px(logical_px(tokens::SPACING_S))
        .py(logical_px(tokens::SPACING_XS + 2.0));
    if has_divider {
        row_box = row_box
            .border_b_1()
            .border_color(to_rgba(theme.surface_border_subtle));
    }
    // 先頭と末尾の行の地（選択中）は、一覧の枠の内縁の半径で丸める
    if index == 0 {
        row_box = row_box.rounded_t(logical_px(tokens::RADIUS_M - 1.0));
    }
    if !has_divider {
        row_box = row_box.rounded_b(logical_px(tokens::RADIUS_M - 1.0));
    }

    match entry {
        ChainLoadEntry::Broken { path, error } => row_box
            .flex()
            .flex_col()
            .gap(logical_px(3.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(logical_px(4.0))
                    .child(
                        CreoPill::new("Broken")
                            .variant(CreoPillVariant::Error)
                            .size(CreoPillSize::S),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .text_color(to_rgba(theme.text_secondary))
                            .child(SharedString::from(path.clone())),
                    ),
            )
            .child(
                div()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.semantic_error))
                    .child(SharedString::from(error.clone())),
            )
            .into_any_element(),
        ChainLoadEntry::Ready {
            spec,
            path: _,
            origin: _,
        } => {
            let chain_id = spec.id.clone();
            let selected = shell
                .rrail_ui
                .chains
                .selected_log
                .as_ref()
                .is_some_and(|s| s.chain_id == chain_id);
            if selected {
                row_box = row_box.bg(alpha(to_rgba(theme.brand_primary), 0.07));
            }
            let history = recent_chain_history(&shell.rrail_ui.chains.runs, &spec.id, repo, now);
            let emblem = spec_topology_emblem(spec);

            let mut title_line = div()
                .flex()
                .items_center()
                .gap(logical_px(6.0))
                .min_w_0()
                .child(
                    div()
                        .truncate()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(to_rgba(theme.text_primary))
                        .child(SharedString::from(spec.label.clone())),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(logical_px(10.0))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(emblem)),
                );
            if spec.detached {
                title_line = title_line.child(
                    CreoPill::new("detached")
                        .variant(CreoPillVariant::Brand)
                        .size(CreoPillSize::S),
                );
            }

            let mut left_col = div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(logical_px(2.0))
                .child(title_line);
            if let Some(d) = &spec.description {
                left_col = left_col.child(
                    div()
                        .truncate()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(d.clone())),
                );
            }

            let mut actions = div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(logical_px(4.0));
            if let Some(last) = history.first().copied() {
                let pill_label = format_catalog_run_pill(last, selected, now);
                let pill_color = match &last.state {
                    ChainRunState::Succeeded => theme.semantic_success,
                    ChainRunState::Failed { .. } => theme.semantic_error,
                    ChainRunState::Reborn { .. } | ChainRunState::Cancelled => {
                        theme.semantic_warning
                    }
                    ChainRunState::Running { .. } => theme.brand_primary,
                    ChainRunState::Queued => theme.text_secondary,
                };
                let cid_toggle = chain_id.clone();
                let hover_bg = to_rgba(theme.surface_bg_emphasis);
                actions = actions.child(
                    div()
                        .id(SharedString::from(format!("chain-history-pill-{index}")))
                        .cursor_pointer()
                        .px(logical_px(6.0))
                        .py(logical_px(2.0))
                        .rounded(logical_px(tokens::RADIUS_XS))
                        .border_1()
                        .border_color(if selected {
                            alpha(to_rgba(theme.brand_primary), 0.5)
                        } else {
                            to_rgba(theme.surface_border_subtle)
                        })
                        .bg(if selected {
                            alpha(to_rgba(theme.brand_primary), 0.12)
                        } else {
                            to_rgba(theme.surface_bg_subtle)
                        })
                        .hover(move |s| s.bg(hover_bg))
                        .text_size(logical_px(10.5))
                        .text_color(to_rgba(pill_color))
                        .on_click(cx.listener(move |shell, _ev, _win, cx| {
                            shell.toggle_chain_history(cid_toggle.clone(), cx);
                        }))
                        .child(SharedString::from(pill_label)),
                );
            }
            actions = actions.child(
                CreoButton::new(SharedString::from(format!("chain-run-{index}")), "▶ Run")
                    .variant(CreoButtonVariant::Secondary)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.run_chain(chain_id.clone(), cx);
                    })),
            );

            row_box
                .flex()
                .items_center()
                .justify_between()
                .gap(logical_px(tokens::SPACING_XS))
                .child(left_col)
                .child(actions)
                .into_any_element()
        }
    }
}

fn render_log_section(
    shell: &mut VpShell,
    sel: &LogHistorySelection,
    entries: &[ChainLoadEntry],
    repo: Option<&Path>,
    now: u64,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let label = chain_display_label(entries, &shell.rrail_ui.chains.runs, &sel.chain_id);
    let close_btn = CreoButton::new("rrail-chains-log-close", "✕")
        .variant(CreoButtonVariant::Ghost)
        .size(CreoButtonSize::S)
        .on_click(cx.listener(|shell, _ev, _win, cx| {
            shell.close_log_history(cx);
        }))
        .into_any_element();
    let heading = section_heading(&format!("Log · {label}"), Some(close_btn), &theme);

    let (history, active_run): (Vec<ChainRun>, Option<ChainRun>) = {
        let (tabs, active) = resolve_log_history(&shell.rrail_ui.chains.runs, sel, repo, now);
        (tabs.into_iter().cloned().collect(), active.cloned())
    };
    let active_run = active_run.as_ref();

    let mut content = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
        .px(logical_px(tokens::SPACING_S));

    if history.is_empty() {
        content = content.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("直近 7 日間の実行ログはありません"),
        );
    } else {
        // 最大 4 件（MAX_HISTORY_PER_CHAIN = 4）が 1 行にスッキリ並ぶ切替タブ
        let active_id = active_run.map(|r| r.run_id.as_str());
        let mut tabs = div().w_full().flex().items_center().gap(logical_px(4.0));
        let hover_bg = to_rgba(theme.surface_bg_emphasis);
        for (idx, item) in history.iter().enumerate() {
            let is_cur = active_id == Some(item.run_id.as_str());
            let tab_text = format_history_tab_label(item, now);
            let tone = match &item.state {
                ChainRunState::Succeeded => theme.semantic_success,
                ChainRunState::Failed { .. } => theme.semantic_error,
                ChainRunState::Reborn { .. } | ChainRunState::Cancelled => theme.semantic_warning,
                ChainRunState::Running { .. } => theme.brand_primary,
                ChainRunState::Queued => theme.text_secondary,
            };
            let cid = sel.chain_id.clone();
            let rid = item.run_id.clone();
            tabs = tabs.child(
                div()
                    .id(SharedString::from(format!("chain-log-tab-{idx}")))
                    .flex_1()
                    .min_w_0()
                    .cursor_pointer()
                    .px(logical_px(5.0))
                    .py(logical_px(3.0))
                    .rounded(logical_px(tokens::RADIUS_XS))
                    .border_1()
                    .border_color(if is_cur {
                        alpha(to_rgba(theme.brand_primary), 0.65)
                    } else {
                        to_rgba(theme.surface_border_subtle)
                    })
                    .bg(if is_cur {
                        alpha(to_rgba(theme.brand_primary), 0.14)
                    } else {
                        to_rgba(theme.surface_surface)
                    })
                    .hover(move |s| s.bg(hover_bg))
                    .truncate()
                    .text_center()
                    .text_size(logical_px(10.0))
                    .font_weight(if is_cur {
                        gpui::FontWeight::SEMIBOLD
                    } else {
                        gpui::FontWeight::NORMAL
                    })
                    .text_color(to_rgba(if is_cur { theme.text_primary } else { tone }))
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.select_history_run(cid.clone(), rid.clone(), cx);
                    }))
                    .child(SharedString::from(tab_text)),
            );
        }
        content = content.child(tabs);

        if let Some(target_run) = active_run {
            let rid = target_run.run_id.as_str();
            let text = match &shell.rrail_ui.chains.log_text {
                Some((loaded_id, t)) if loaded_id == rid => {
                    if t.is_empty() {
                        "（ログはまだ空）".to_string()
                    } else {
                        t.clone()
                    }
                }
                _ => "読み込み中…".to_string(),
            };
            let entity = shell.rrail_ui.text_cache.get_or_sync(
                &format!("rrail-chain-log:{rid}"),
                &text,
                tokens::TYPOGRAPHY_SIZE_XS,
                true,
                Some(to_hsla(theme.text_secondary)),
                cx,
            );
            content = content.child(
                div()
                    .id("rrail-chains-log-body")
                    .w_full()
                    .max_h(logical_px(220.0))
                    .overflow_y_scroll()
                    .track_scroll(&shell.rrail_ui.chains.log_scroll)
                    .p(logical_px(tokens::SPACING_XS))
                    .rounded(logical_px(tokens::RADIUS_S))
                    .border_1()
                    .border_color(to_rgba(theme.surface_border_subtle))
                    .bg(to_rgba(theme.surface_bg_subtle))
                    .child(entity),
            );
        }
    }

    div()
        .w_full()
        .flex()
        .flex_col()
        .child(heading)
        .child(content)
        .into_any_element()
}

// ── actions ──────────────────────────────────────────────────────────────────────────────────

impl VpShell {
    fn chains_tab_open(&self) -> bool {
        self.rrail_ui.expanded(RrailTab::Chains)
    }

    /// 既存の 5 秒の activity tick から呼ぶ安い見張り（runs dir の mtime を見るだけ）。
    pub(crate) fn chains_ground_check(&mut self, cx: &mut Context<Self>) {
        let stamp = ChainStore::from_env().runs_stamp();
        if !self.rrail_ui.chains.loaded_once || stamp != self.rrail_ui.chains.runs_stamp {
            self.refresh_chain_runs(cx);
        } else {
            self.ensure_chains_tick(cx);
        }
    }

    /// Chains タブを開いた時（定義を読み、run を読み直し、1 秒 tick を回す）。
    pub(crate) fn on_chains_tab_shown(&mut self, cx: &mut Context<Self>) {
        self.reload_chain_entries(false, cx);
        self.refresh_chain_runs(cx);
    }

    /// 1 秒 tick を（要る時だけ）回す。要らなくなったら自分で止まる。
    pub(crate) fn ensure_chains_tick(&mut self, cx: &mut Context<Self>) {
        if self.rrail_ui.chains.ticking
            || !chains_needs_fast_tick(self.chains_tab_open(), &self.rrail_ui.chains.runs, now_ms())
        {
            return;
        }
        self.rrail_ui.chains.ticking = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(FAST_TICK).await;
                let keep = this
                    .update(cx, |shell, cx| {
                        if !chains_needs_fast_tick(
                            shell.chains_tab_open(),
                            &shell.rrail_ui.chains.runs,
                            now_ms(),
                        ) {
                            shell.rrail_ui.chains.ticking = false;
                            cx.notify();
                            return false;
                        }
                        shell.refresh_chain_runs(cx);
                        true
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
    }

    /// run を（裏の thread で）読み直す。worker の消えた run の回収と期限切れ履歴の GC もここで起きる。
    pub(crate) fn refresh_chain_runs(&mut self, cx: &mut Context<Self>) {
        if self.rrail_ui.chains.refreshing {
            self.rrail_ui.chains.refresh_pending = true;
            return;
        }
        self.rrail_ui.chains.refreshing = true;
        self.rrail_ui.chains.refresh_pending = false;
        let selected = self.rrail_ui.chains.selected_log.clone();
        let repo = active_repo_root(self);
        let rt = self.runtime.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let selected_snapshot = selected.clone();
            let join = rt.spawn_blocking(move || {
                let store = ChainStore::from_env();
                let now = now_ms();
                let _ = store.prune_default_history(now);
                let stamp = store.runs_stamp();
                let runs = store.list_reconciled(&vp_chains::liveness::SystemLiveness);

                let log = selected.and_then(|sel| {
                    let (_, target) = resolve_log_history(&runs, &sel, repo.as_deref(), now);
                    let target = target?;
                    let path = store.log_path_of(target).ok()?;
                    let text = vp_chains::run::tail_log(&path, LOG_TAIL_BYTES, LOG_TAIL_LINES)
                        .unwrap_or_default();
                    Some((target.run_id.clone(), text))
                });

                let mut previews = HashMap::new();
                for run in runs.iter().filter(|r| r.state.is_paused()) {
                    if let Ok(path) = store.log_path_of(run) {
                        let raw = vp_chains::run::tail_log(
                            &path,
                            REBORN_PREVIEW_BYTES,
                            REBORN_PREVIEW_LINES + 4,
                        )
                        .unwrap_or_default();
                        previews.insert(
                            run.run_id.clone(),
                            tail_preview_lines(&raw, REBORN_PREVIEW_LINES),
                        );
                    }
                }
                (stamp, runs, log, previews)
            });
            let result = join.await;
            let _ = this.update(cx, |shell, cx| {
                let st = &mut shell.rrail_ui.chains;
                st.refreshing = false;
                if let Ok((stamp, runs, log, previews)) = result {
                    let now_secs = ambient_elapsed_secs();
                    for run in &runs {
                        let target = done_fraction(run);
                        match st.progress_anims.get(&run.run_id) {
                            Some(a) if (a.to - target).abs() < f32::EPSILON => {}
                            Some(a) => {
                                let (current, _) = a.sample(now_secs);
                                st.progress_anims.insert(
                                    run.run_id.clone(),
                                    ProgressAnim {
                                        from: current,
                                        to: target,
                                        start_secs: now_secs,
                                    },
                                );
                            }
                            None => {
                                // 初めて見た run は今の値から（起動直後に 0 から伸ばし直さない）
                                st.progress_anims.insert(
                                    run.run_id.clone(),
                                    ProgressAnim {
                                        from: target,
                                        to: target,
                                        start_secs: now_secs,
                                    },
                                );
                            }
                        }
                    }
                    st.progress_anims
                        .retain(|id, _| runs.iter().any(|r| &r.run_id == id));
                    st.dismissed_failed
                        .retain(|id| runs.iter().any(|r| &r.run_id == id));
                    st.dismissed_activities
                        .retain(|id| runs.iter().any(|r| &r.run_id == id));
                    st.runs = runs;
                    st.runs_stamp = stamp;
                    st.reborn_previews = previews;
                    st.loaded_once = true;
                    if log.is_some() && st.selected_log == selected_snapshot {
                        st.log_text = log;
                    }
                }
                if shell.rrail_ui.chains.refresh_pending {
                    shell.rrail_ui.chains.refresh_pending = false;
                    shell.refresh_chain_runs(cx);
                }
                shell.ensure_chains_tick(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// 定義を読み直す（active repo が変わった時・Reload・タブを開いた時）。
    pub(crate) fn reload_chain_entries(&mut self, force: bool, cx: &mut Context<Self>) {
        let repo = active_repo_root(self);
        if !force
            && repo == self.rrail_ui.chains.entries_repo
            && !self.rrail_ui.chains.entries.is_empty()
        {
            return;
        }
        let Some(root) = repo.clone() else {
            self.rrail_ui.chains.entries.clear();
            self.rrail_ui.chains.entries_repo = None;
            cx.notify();
            return;
        };
        if repo != self.rrail_ui.chains.entries_repo {
            self.rrail_ui.chains.entries.clear();
            self.rrail_ui.chains.selected_log = None;
        }
        self.rrail_ui.chains.entries_repo = repo;
        self.rrail_ui.chains.entries_loading = true;
        let rt = self.runtime.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let r2 = root.clone();
            let entries = rt
                .spawn_blocking(move || vp_chains::discover_chains(&r2))
                .await
                .unwrap_or_default();
            let _ = this.update(cx, |shell, cx| {
                if shell.rrail_ui.chains.entries_repo.as_deref() == Some(root.as_path()) {
                    shell.rrail_ui.chains.entries = entries;
                    shell.rrail_ui.chains.entries_loading = false;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn run_chain_op<F>(&mut self, op: F, cx: &mut Context<Self>)
    where
        F: FnOnce(&ChainStore) -> Result<(), String> + Send + 'static,
    {
        let rt = self.runtime.rt_handle.clone();
        self.rrail_ui.chains.last_error = None;
        cx.spawn(async move |this, cx| {
            let result = rt
                .spawn_blocking(move || op(&ChainStore::from_env()))
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r);
            let _ = this.update(cx, |shell, cx| {
                if let Err(e) = result {
                    shell.rrail_ui.chains.last_error = Some(e);
                }
                shell.refresh_chain_runs(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// ▶ Run — active repo の定義を隔離 worker で走らせる。
    pub(crate) fn run_chain(&mut self, chain_id: String, cx: &mut Context<Self>) {
        let Some(root) = self.rrail_ui.chains.entries_repo.clone() else {
            return;
        };
        let Some(spec) = vp_chains::find_chain(&self.rrail_ui.chains.entries, &chain_id).cloned()
        else {
            return;
        };
        self.run_chain_op(
            move |store| {
                vp_chains::enqueue_and_spawn(store, &root, &spec, None)
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            },
            cx,
        );
    }

    pub(crate) fn cancel_chain_run(&mut self, run_id: String, cx: &mut Context<Self>) {
        self.run_chain_op(
            move |store| {
                vp_chains::cancel_run(store, &run_id)
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            },
            cx,
        );
    }

    /// ↻ Resume — 周の上限で一時停止した run を、その輪の max_rounds ぶん延ばして続きから起こす。
    pub(crate) fn resume_chain_run(&mut self, run_id: String, cx: &mut Context<Self>) {
        self.run_chain_op(
            move |store| {
                vp_chains::resume_run(
                    store,
                    &run_id,
                    None,
                    Some("R-Peek から再開"),
                    &vp_chains::SystemLauncher::detect(),
                )
                .map(|_| ())
                .map_err(|e| e.to_string())
            },
            cx,
        );
    }

    /// Failed の run を確認済みとして Activities（および Bottom Edge）から畳む（7 日間ログ自体は残す）。
    pub(crate) fn dismiss_failed_run(&mut self, run_id: String, cx: &mut Context<Self>) {
        self.rrail_ui
            .chains
            .dismissed_activities
            .insert(run_id.clone());
        self.rrail_ui.chains.dismissed_failed.insert(run_id);
        cx.notify();
    }

    /// Bottom Edge の `×` — 終了済みの `Failed` をすべて閉じ、閉じた時刻を `vp-app.kdl` に残す
    /// （再起動後に古い赤字が復活しない。これより後に起きた `Failed` は通常どおり出る）。
    pub(crate) fn dismiss_all_failed_from_strip(&mut self, cx: &mut Context<Self>) {
        let latest = self
            .rrail_ui
            .chains
            .runs
            .iter()
            .filter(|r| matches!(r.state, vp_chains::ChainRunState::Failed { .. }))
            .filter_map(|r| r.finished_at_ms)
            .max();
        if let Some(t) = latest {
            let prev = self.ui.settings.dismissed_failed_before_ms.unwrap_or(0);
            self.ui.settings.dismissed_failed_before_ms = Some(prev.max(t));
            if let Err(err) = self.ui.settings.save() {
                tracing::warn!(error = %err, "failed to save dismissed_failed_before_ms to vp-app.kdl");
                self.ui.last_error = Some(format!("失敗通知の保存に失敗しました: {err}"));
            }
        }
        cx.notify();
    }

    /// カタログの Chain 行から下段 `Log` ペインを選択トグルする。
    pub(crate) fn toggle_chain_history(&mut self, chain_id: String, cx: &mut Context<Self>) {
        if self
            .rrail_ui
            .chains
            .selected_log
            .as_ref()
            .is_some_and(|s| s.chain_id == chain_id)
        {
            self.rrail_ui.chains.selected_log = None;
        } else {
            self.rrail_ui.chains.selected_log = Some(LogHistorySelection {
                chain_id,
                run_id: None,
            });
            self.rrail_ui.chains.log_text = None;
            self.refresh_chain_runs(cx);
        }
        cx.notify();
    }

    /// Activities の Run カードからその run のログを下段 `Log` ペインで選択トグルする。
    pub(crate) fn toggle_run_log(
        &mut self,
        chain_id: String,
        run_id: String,
        cx: &mut Context<Self>,
    ) {
        let repo = active_repo_root(self);
        let now = now_ms();
        let already_active = self
            .rrail_ui
            .chains
            .selected_log
            .as_ref()
            .filter(|s| s.chain_id == chain_id)
            .and_then(|s| {
                resolve_log_history(&self.rrail_ui.chains.runs, s, repo.as_deref(), now).1
            })
            .is_some_and(|r| r.run_id == run_id);
        if already_active {
            self.rrail_ui.chains.selected_log = None;
        } else {
            self.rrail_ui.chains.selected_log = Some(LogHistorySelection {
                chain_id,
                run_id: Some(run_id),
            });
            self.rrail_ui.chains.log_text = None;
            self.refresh_chain_runs(cx);
        }
        cx.notify();
    }

    /// 下段 `Log` ペインの履歴切替タブをクリックした時。
    pub(crate) fn select_history_run(
        &mut self,
        chain_id: String,
        run_id: String,
        cx: &mut Context<Self>,
    ) {
        self.rrail_ui.chains.selected_log = Some(LogHistorySelection {
            chain_id,
            run_id: Some(run_id),
        });
        self.rrail_ui.chains.log_text = None;
        self.refresh_chain_runs(cx);
        cx.notify();
    }

    /// 下段 `Log` ペインの `✕` 閉じるボタン。
    pub(crate) fn close_log_history(&mut self, cx: &mut Context<Self>) {
        self.rrail_ui.chains.selected_log = None;
        cx.notify();
    }

    /// Bottom Edge の地ボタン — Chains タブを開く（失敗の表示はここで見たことにし、該当ログも開く）。
    pub(crate) fn open_chains_from_strip(
        &mut self,
        dismiss_failed: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(id) = dismiss_failed {
            if let Some(chain_id) = self
                .rrail_ui
                .chains
                .runs
                .iter()
                .find(|r| r.run_id == id)
                .map(|r| r.chain_id.clone())
            {
                self.rrail_ui.chains.selected_log = Some(LogHistorySelection {
                    chain_id,
                    run_id: Some(id.clone()),
                });
                self.rrail_ui.chains.log_text = None;
            }
            self.rrail_ui.chains.dismissed_failed.insert(id);
        }
        if !self.chains_tab_open() {
            self.reveal_tool(RrailTab::Chains, cx);
        } else {
            self.refresh_chain_runs(cx);
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vp_chains::{ChainPhaseSpec, ChainSpec};

    fn run(state: ChainRunState, phases: usize) -> ChainRun {
        let spec = ChainSpec {
            id: "c".into(),
            label: "C".into(),
            description: None,
            slot: "s".into(),
            detached: false,
            phases: (0..phases)
                .map(|i| ChainPhaseSpec::new(format!("p{i}"), format!("P{i}"), vec!["true".into()]))
                .collect(),
            links: vec![],
        };
        let mut r = vp_chains::run::new_run(
            format!("r{phases}"),
            Path::new("/repo/.vp/lanes/x"),
            &spec,
            1_000,
        );
        r.state = state;
        r
    }

    #[test]
    fn nodes_follow_the_state() {
        use ChainNode::*;
        assert_eq!(
            phase_nodes(&run(ChainRunState::Queued, 3)),
            vec![Pending; 3]
        );
        assert_eq!(
            phase_nodes(&run(ChainRunState::running(1), 4)),
            vec![Done, Active, Pending, Pending]
        );
        assert_eq!(
            phase_nodes(&run(ChainRunState::Succeeded, 2)),
            vec![Done, Done]
        );
        assert_eq!(
            phase_nodes(&run(
                ChainRunState::Failed {
                    phase_index: Some(1),
                    round: None,
                    exit_code: Some(1),
                    error: "x".into()
                },
                3
            )),
            vec![Done, Failed, Pending]
        );
        assert_eq!(
            phase_nodes(&run(ChainRunState::Cancelled, 2)),
            vec![Stopped, Stopped]
        );
        assert_eq!(
            phase_nodes(&run(
                ChainRunState::Reborn {
                    phase_index: 1,
                    round: 3,
                    ceiling: 3,
                    note: None
                },
                3
            )),
            vec![Done, Reborn, Pending]
        );
        assert!((done_fraction(&run(ChainRunState::running(1), 4)) - 0.25).abs() < 1e-6);
        assert!((done_fraction(&run(ChainRunState::Succeeded, 4)) - 1.0).abs() < 1e-6);
    }

    // R-Rail の 1 行表示とパルス判定が読む内訳。実行中・待機中・再開待ちを取り違えない。
    #[test]
    fn active_breakdown_separates_running_queued_and_paused_within_the_repo() {
        let reborn = ChainRunState::Reborn {
            phase_index: 0,
            round: 1,
            ceiling: 2,
            note: None,
        };
        let mut elsewhere = run(ChainRunState::running(0), 2);
        elsewhere.repo_root = Path::new("/other").into();
        let runs = vec![
            run(ChainRunState::running(0), 2),
            run(ChainRunState::Queued, 2),
            run(ChainRunState::Queued, 2),
            run(reborn, 2),
            run(ChainRunState::Succeeded, 2),
            run(ChainRunState::Cancelled, 2),
            elsewhere,
        ];
        let mine = active_breakdown(&runs, Some(Path::new("/repo")));
        assert_eq!(
            mine,
            ActiveBreakdown {
                running: 1,
                queued: 2,
                paused: 1
            }
        );
        assert_eq!(mine.total(), active_count(&runs, Some(Path::new("/repo"))));
        assert_eq!(
            active_breakdown(&runs, None).running,
            2,
            "repo 未指定は全件"
        );
        assert_eq!(active_breakdown(&[], None), ActiveBreakdown::default());
    }

    #[test]
    fn paused_runs_stay_in_the_queue_badge_and_offer_resume_and_cancel() {
        let paused = run(
            ChainRunState::Reborn {
                phase_index: 0,
                round: 2,
                ceiling: 2,
                note: None,
            },
            2,
        );
        let mut done = run(ChainRunState::Succeeded, 1);
        done.created_at_ms = 9_000;
        let runs = vec![done, paused];
        let q = queue_runs(&runs, None);
        assert!(q[0].state.is_paused(), "再開待ちは終わった run より先");
        assert_eq!(active_count(&runs, None), 1);
        assert!(can_cancel(&runs[1]));
        assert!(!can_cancel(&runs[0]));
        let mut swap = run(ChainRunState::running(0), 2);
        swap.detached = true;
        assert!(!can_cancel(&swap), "走っている detached は止めない");
        swap.state = ChainRunState::Queued;
        assert!(can_cancel(&swap));
        assert_eq!(state_pill_variant(&runs[1].state), CreoPillVariant::Warning);
        // 2 周目は同じ輪に居続けるので、手前の輪の Settle を起こさない
        let mut second = run(
            ChainRunState::Running {
                phase_index: 1,
                round: 2,
                ceiling: 3,
            },
            2,
        );
        second.phase_started_at_ms = Some(5_000);
        assert_eq!(settling_node(&second), None);
        assert_eq!(second.progress_label(), "2/2 P1 R2/3");
    }

    #[test]
    fn settle_starts_from_figure_and_lands_on_ground() {
        let mut r = run(ChainRunState::running(2), 4);
        r.phase_started_at_ms = Some(10_000);
        assert_eq!(settling_node(&r), Some((1, 10_000)));
        assert_eq!(settle_progress(10_000, 10_000), 0.0);
        let mid = settle_progress(10_210, 10_000);
        assert!(
            mid > 0.5 && mid < 1.0,
            "減速なので半分の時間で半分より先: {mid}"
        );
        assert_eq!(settle_progress(10_420, 10_000), 1.0);
        assert_eq!(settle_progress(99_999, 10_000), 1.0);
        assert_eq!(settling_node(&run(ChainRunState::running(0), 2)), None);
    }

    #[test]
    fn progress_anim_follows_with_settle_and_stops() {
        let a = ProgressAnim {
            from: 0.25,
            to: 0.5,
            start_secs: 10.0,
        };
        let (start, moving) = a.sample(10.0);
        assert_eq!(start, 0.25);
        assert!(moving);
        let (mid, _) = a.sample(10.0 + f64::from(SETTLE_SECS) / 2.0);
        assert!(mid > 0.375 && mid < 0.5);
        let (end, moving) = a.sample(11.0);
        assert_eq!(end, 0.5);
        assert!(!moving);
        let still = ProgressAnim {
            from: 0.5,
            to: 0.5,
            start_secs: 10.0,
        };
        assert_eq!(still.sample(10.0), (0.5, false));
        assert_eq!(still.sample(10.1), (0.5, false));
    }

    #[test]
    fn queue_puts_active_first_and_filters_by_repo() {
        let mut done = run(ChainRunState::Succeeded, 1);
        done.run_id = "done".into();
        let mut active = run(ChainRunState::running(0), 1);
        active.run_id = "active".into();
        let mut other = run(ChainRunState::Queued, 1);
        other.run_id = "other".into();
        other.repo_root = PathBuf::from("/elsewhere");
        let runs = vec![done, active, other];
        let ids: Vec<&str> = queue_runs(&runs, Some(Path::new("/repo")))
            .iter()
            .map(|r| r.run_id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec!["active", "done"],
            "lane の worktree の run も repo に含める"
        );
        assert_eq!(active_count(&runs, Some(Path::new("/repo"))), 1);
        assert_eq!(active_count(&runs, None), 2);
        assert_eq!(
            last_run_for(&runs, "c", Some(Path::new("/repo")))
                .unwrap()
                .run_id,
            "done"
        );
    }

    #[test]
    fn fast_tick_only_when_needed() {
        let idle = run(ChainRunState::Cancelled, 1);
        assert!(!chains_needs_fast_tick(false, &[], 0));
        assert!(
            chains_needs_fast_tick(true, &[], 0),
            "タブが開いていれば回す"
        );
        assert!(!chains_needs_fast_tick(
            false,
            std::slice::from_ref(&idle),
            0
        ));
        let mut fresh = run(ChainRunState::Succeeded, 1);
        fresh.finished_at_ms = Some(100_000);
        assert!(chains_needs_fast_tick(
            false,
            std::slice::from_ref(&fresh),
            110_000
        ));
        assert!(!chains_needs_fast_tick(
            false,
            std::slice::from_ref(&fresh),
            100_000 + SETTLED_SUCCESS_WINDOW_MS
        ));
        assert!(chains_needs_fast_tick(
            false,
            &[run(ChainRunState::Queued, 1)],
            0
        ));
    }

    #[test]
    fn track_requests_frames_only_while_moving() {
        let palette = TrackPalette {
            figure: Rgba::default(),
            settled: Rgba::default(),
            ground: Rgba::default(),
            error: Rgba::default(),
            warning: Rgba::default(),
            surface: Rgba::default(),
        };
        let mk = |nodes: Vec<ChainNode>, settling, reduced| TrackInput {
            spirals: vec![None; nodes.len()],
            forward_links: Vec::new(),
            return_routes: Vec::new(),
            nodes,
            settling,
            palette,
            tuning: AmbientTuning {
                reduced_motion: reduced,
                ..AmbientTuning::default()
            },
            radius: 4.5,
            show_details: true,
        };
        assert!(mk(vec![ChainNode::Done, ChainNode::Active], None, false).animates());
        assert!(
            !mk(vec![ChainNode::Done, ChainNode::Active], None, true).animates(),
            "reduced motion"
        );
        assert!(
            !mk(
                vec![ChainNode::Done, ChainNode::Done],
                Some((1, 1.0)),
                false
            )
            .animates()
        );
        assert!(
            mk(
                vec![ChainNode::Done, ChainNode::Done],
                Some((1, 0.3)),
                false
            )
            .animates()
        );
        assert!(
            !mk(vec![ChainNode::Done, ChainNode::Reborn], None, false).animates(),
            "一時停止の輪はフレームを要求しない"
        );
        assert!(
            !mk(vec![ChainNode::Pending; 3], None, false).animates(),
            "Queued は静止"
        );
    }

    // Memory: mem_1Ci65ZtwKKtDytdGo1Vpnv
    #[test]
    fn activities_auto_retire_succeeded_keep_unseen_failed_and_show_no_activity_when_empty() {
        let now = 500_000_u64;
        let mut dismissed = HashSet::new();

        // 0 件時は Activities タイトル (count 0) と "No Activity..." を常時表示
        let empty = activities_section(&[], Some(Path::new("/repo")), &dismissed, now);
        assert_eq!(empty.title, "Activities");
        assert_eq!(empty.count, 0);
        assert_eq!(empty.placeholder, Some("No Activity..."));
        assert!(empty.runs.is_empty());

        let mut fresh_ok = run(ChainRunState::Succeeded, 2);
        fresh_ok.run_id = "fresh-ok".into();
        fresh_ok.finished_at_ms = Some(now - AUTO_RETIRE_SUCCESS_WINDOW_MS + 100);

        let mut retired_ok = run(ChainRunState::Succeeded, 2);
        retired_ok.run_id = "retired-ok".into();
        retired_ok.finished_at_ms = Some(now - AUTO_RETIRE_SUCCESS_WINDOW_MS);

        let mut cancelled = run(ChainRunState::Cancelled, 2);
        cancelled.run_id = "cancelled".into();
        cancelled.finished_at_ms = Some(now - 100);

        let mut failed = run(
            ChainRunState::Failed {
                phase_index: Some(1),
                round: Some(1),
                exit_code: Some(1),
                error: "boom".into(),
            },
            2,
        );
        failed.run_id = "failed-1".into();
        failed.finished_at_ms = Some(now - 30_000);

        let mut paused = run(
            ChainRunState::Reborn {
                phase_index: 0,
                round: 2,
                ceiling: 2,
                note: None,
            },
            2,
        );
        paused.run_id = "paused-1".into();

        let runs = vec![fresh_ok, retired_ok, cancelled, failed, paused];
        let sec = activities_section(&runs, Some(Path::new("/repo")), &dismissed, now);
        assert_eq!(sec.title, "Activities");
        assert_eq!(sec.placeholder, None);
        let ids: Vec<&str> = sec.runs.iter().map(|r| r.run_id.as_str()).collect();
        assert_eq!(ids, vec!["paused-1", "fresh-ok", "failed-1"]);
        assert_eq!(sec.count, 3);

        // Failed を Dismiss しても runs 自体は残したまま Activities から畳まれ、余韻を過ぎれば No Activity... になる
        dismissed.insert("failed-1".into());
        let later = now + AUTO_RETIRE_SUCCESS_WINDOW_MS;
        let only_retired = vec![runs[1].clone(), runs[2].clone(), runs[3].clone()];
        let folded = activities_section(&only_retired, Some(Path::new("/repo")), &dismissed, later);
        assert_eq!(folded.count, 0);
        assert_eq!(folded.placeholder, Some("No Activity..."));
    }

    // Memory: mem_1Ci65ZtwKKtDytdGo1Vpnv
    #[test]
    fn honest_voyage_trace_keeps_unvisited_recovery_ring_and_link_unlit() {
        use vp_chains::{TraceOutcome, TraceStep};
        let mut r = run(ChainRunState::Succeeded, 3);
        r.phases[0].on_failed = Some("p2".into());
        r.phases[1].on_done = Some("exit".into());
        r.phases[2].on_done = Some("p0".into());
        r.finished_at_ms = Some(12_000);
        r.trace = vec![
            TraceStep {
                phase_index: 0,
                round: 1,
                outcome: TraceOutcome::Done,
            },
            TraceStep {
                phase_index: 1,
                round: 1,
                outcome: TraceOutcome::Done,
            },
        ];

        let nodes = phase_nodes(&r);
        assert_eq!(
            nodes,
            vec![ChainNode::Done, ChainNode::Done, ChainNode::Pending],
            "未通過のリカバリ輪 p2 は Done に化けない"
        );
        assert_eq!(
            forward_links(&r, &nodes),
            vec![ForwardLink::Traversed, ForwardLink::Untraversed],
            "p1 -> exit で抜けたので p1 -> p2 のリンクも緑に塗らない"
        );
        assert!((done_fraction(&r) - 1.0).abs() < 1e-6);
        assert_eq!(settling_node(&r), Some((1, 12_000)));
    }

    // Memory: mem_1Ci65ZtwKKtDytdGo1Vpnv
    #[test]
    fn return_routes_flip_from_gray_to_orange_when_traversed_and_use_r3_orthogonal_dashes() {
        use vp_chains::{TraceOutcome, TraceStep};
        let mut r = run(ChainRunState::Queued, 3);
        r.phases[0].on_failed = Some("p2".into());
        r.phases[1].on_failed = Some("p0".into());
        r.phases[2].on_done = Some("p0".into());

        // 未通過の間は定義上の帰還エッジがすべて traversed = false（グレー点線）
        assert_eq!(
            return_routes(&r),
            vec![
                ReturnRoute {
                    from: 1,
                    to: 0,
                    traversed: false,
                },
                ReturnRoute {
                    from: 2,
                    to: 0,
                    traversed: false,
                },
            ]
        );

        // p0 失敗 -> p2 完了 -> p0 へ帰還した瞬間から (2 -> 0) だけ traversed = true（オレンジ点線）になり完了後も維持
        r.state = ChainRunState::Succeeded;
        r.trace = vec![
            TraceStep {
                phase_index: 0,
                round: 1,
                outcome: TraceOutcome::Failed,
            },
            TraceStep {
                phase_index: 2,
                round: 1,
                outcome: TraceOutcome::Done,
            },
            TraceStep {
                phase_index: 0,
                round: 1,
                outcome: TraceOutcome::Done,
            },
            TraceStep {
                phase_index: 1,
                round: 1,
                outcome: TraceOutcome::Done,
            },
        ];
        assert_eq!(
            return_routes(&r),
            vec![
                ReturnRoute {
                    from: 1,
                    to: 0,
                    traversed: false,
                },
                ReturnRoute {
                    from: 2,
                    to: 0,
                    traversed: true,
                },
            ]
        );

        // r = 3px 微ラウンド直交ポリラインと点線分割の幾何検証
        let poly = build_orthogonal_return_polyline(
            100.0,
            20.0,
            18.0,
            30.0,
            20.0,
            RETURN_CORNER_RADIUS_PX,
        );
        assert!(poly.points().len() >= 10, "r=3px 角丸頂点を持つ直交ルート");
        assert_eq!(poly.points().first().copied(), Some((100.0, 18.0)));
        assert_eq!(poly.points().last().copied(), Some((20.0, 20.0)));
        // シャープ角 (100, 30) や (20, 30) そのものは通らず 3px 面取りされている
        assert!(
            poly.points().iter().all(
                |&(x, y)| (x - 100.0).hypot(y - 30.0) > 0.5 && (x - 20.0).hypot(y - 30.0) > 0.5
            )
        );
        let dashes = dash_polyline_segments(&poly, 3.2, 2.4);
        assert!(dashes.len() >= 10);
    }

    // Memory: mem_1Ci65ZtwKKtDytdGo1Vpnv
    #[test]
    fn b2_spiral_badges_reborn_gate_emblems_and_4item_7d_log_history() {
        use vp_chains::{CHAIN_HISTORY_TTL_MS, TraceOutcome, TraceStep};
        let mut r = run(
            ChainRunState::Running {
                phase_index: 0,
                round: 2,
                ceiling: 3,
            },
            2,
        );
        r.phases[0].max_rounds = 3;
        r.phases[0].reborn_exit = Some(75);
        r.trace = vec![
            TraceStep {
                phase_index: 0,
                round: 1,
                outcome: TraceOutcome::Reborn,
            },
            TraceStep {
                phase_index: 0,
                round: 2,
                outcome: TraceOutcome::Entered,
            },
        ];
        let sp = spiral_nodes(&r, &phase_nodes(&r));
        assert_eq!(sp[0].as_ref().and_then(|s| s.badge.as_deref()), Some("2/3"));
        assert_eq!(sp[1], None);

        // 2 周目で完了して次の phase へ進んだ後は "×2"
        r.state = ChainRunState::running(1);
        r.trace[1].outcome = TraceOutcome::Done;
        r.trace.push(TraceStep {
            phase_index: 1,
            round: 1,
            outcome: TraceOutcome::Entered,
        });
        let sp_done = spiral_nodes(&r, &phase_nodes(&r));
        assert_eq!(
            sp_done[0].as_ref().and_then(|s| s.badge.as_deref()),
            Some("×2")
        );

        // Reborn 確認門の人間向け整形とログ末尾プレビュー
        assert_eq!(humanize_reborn_note(None), "確認待ち（Resume で続行）");
        assert_eq!(
            humanize_reborn_note(Some("round ceiling reached (exit code 75)")),
            "確認待ち（Resume で続行）"
        );
        assert_eq!(humanize_reborn_note(Some("指摘 1 件残り")), "指摘 1 件残り");
        let preview = tail_preview_lines("l1\nl2\nl3\nl4\n\n", 2);
        assert_eq!(preview, "l3\nl4");

        // トポロジ紋章と OneWay links バトン
        let mut spec = ChainSpec {
            id: "review".into(),
            label: "Review".into(),
            description: None,
            slot: "s".into(),
            detached: false,
            phases: vec![
                ChainPhaseSpec::new("fix", "Fix", vec!["true".into()]),
                ChainPhaseSpec::new("ship", "Ship", vec!["true".into()]),
            ],
            links: vec!["deploy".into()],
        };
        spec.phases[0].max_rounds = 3;
        assert_eq!(format_links_baton(&spec.links).as_deref(), Some("⇢ deploy"));
        assert_eq!(spec_topology_emblem(&spec), "◎─○ ⇢ deploy");

        // 下段 Log の履歴は直近 7 日以内 かつ 最大 4 件（MAX_HISTORY_PER_CHAIN = 4）
        let now = 2_000_000_000_u64;
        let mk_hist = |id: &str, state: ChainRunState, started: u64, fin: u64| {
            let mut hr = run(state, 1);
            hr.run_id = id.into();
            hr.created_at_ms = started;
            hr.started_at_ms = Some(started);
            hr.finished_at_ms = Some(fin);
            hr
        };
        let hist_runs = vec![
            mk_hist(
                "h5",
                ChainRunState::Succeeded,
                now - 180_000 - 48_000,
                now - 180_000,
            ),
            mk_hist(
                "h4",
                ChainRunState::Failed {
                    phase_index: Some(0),
                    round: Some(1),
                    exit_code: Some(1),
                    error: "e".into(),
                },
                now - 7_200_000 - 19_000,
                now - 7_200_000,
            ),
            mk_hist(
                "h3",
                ChainRunState::Succeeded,
                now - 9_000_000,
                now - 8_990_000,
            ),
            mk_hist(
                "h2",
                ChainRunState::Succeeded,
                now - 10_000_000,
                now - 9_990_000,
            ),
            mk_hist(
                "h1-5th",
                ChainRunState::Succeeded,
                now - 11_000_000,
                now - 10_990_000,
            ),
            mk_hist(
                "expired",
                ChainRunState::Succeeded,
                now - CHAIN_HISTORY_TTL_MS - 10_000,
                now - CHAIN_HISTORY_TTL_MS - 1,
            ),
        ];
        let recent = recent_chain_history(&hist_runs, "c", Some(Path::new("/repo")), now);
        let hist_ids: Vec<&str> = recent.iter().map(|x| x.run_id.as_str()).collect();
        assert_eq!(hist_ids, vec!["h5", "h4", "h3", "h2"]);
        assert_eq!(format_history_tab_label(recent[0], now), "✓ 3m (48s)");
        assert_eq!(format_history_tab_label(recent[1], now), "✕ 2h (19s)");
        assert_eq!(format_catalog_run_pill(recent[0], false, now), "▸ ✓ 3m");
        assert_eq!(format_catalog_run_pill(recent[1], true, now), "▾ ✕ 2h");

        // 明示選択された run（例: 別 worktree や FIFO 先行の Reborn / Running）が上位 4 件の外に居ても、
        // 別の run に化けず 4 枠目のタブにピン留めしてその run のログを解決する
        let mut paused_older = run(
            ChainRunState::Reborn {
                phase_index: 0,
                round: 2,
                ceiling: 2,
                note: None,
            },
            1,
        );
        paused_older.run_id = "paused-older".into();
        paused_older.created_at_ms = now - 20_000_000;
        let mut with_paused = hist_runs.clone();
        with_paused.push(paused_older);
        let sel = LogHistorySelection {
            chain_id: "c".into(),
            run_id: Some("paused-older".into()),
        };
        let (tabs, active) = resolve_log_history(&with_paused, &sel, Some(Path::new("/repo")), now);
        assert_eq!(tabs.len(), MAX_HISTORY_PER_CHAIN);
        assert_eq!(active.map(|r| r.run_id.as_str()), Some("paused-older"));
        assert_eq!(
            tabs.iter().map(|r| r.run_id.as_str()).collect::<Vec<_>>(),
            vec!["h5", "h4", "h3", "paused-older"]
        );
    }
}
