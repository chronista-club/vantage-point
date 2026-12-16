//! Right EdgeRail の **Chains** タブ — 明示定義の chain と、その run の進み具合（design 98）。
//!
//! - 上段 `Execution Queue`: active repo（とその lane の worktree）の Running / Queued / 直近の終わった run
//!   （最大 [`MAX_QUEUE_RUNS`] 件）。phase は「鎖で繋がったノード列」（Connected Chain Track）で描く
//! - 下段 `Chains`: `.vp.kdl` の `chain` と `.vp/{chains,tasks}/*.luau`（壊れた定義はエラーを出して Run 不可）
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
//! 演出（`vp-rhythm`）:
//! - 完了ノード・リンクは、完了の瞬間の Figure（brand）から [`SETTLE_SECS`] かけて `gravity_progress(u, -1)` で
//!   落ち着いたエメラルド（semantic success）の Ground へ Settle する
//! - 稼働中のノードは Figure で光り、その先のリンクと下のヘアラインバーをシングルスイープが走る
//! - 未到達は静かなガイド線、失敗は `✕` のノードで鎖が止まる
//! - 周の上限で一時停止した輪（Reborn）は warning 色の二重の輪で止まり、Queue に Resume / Cancel を出す。
//!   周を回る輪は進み具合の pill に `R2/3` を添える（[`vp_chains::run::round_badge`]）
//! - ヘアラインバーの fill は phase が進んでも飛ばず、Settle の減速で追従する

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName,
    CreoIconSize, CreoPill, CreoPillSize, CreoPillVariant, CreoSurface, PresenceDot, PresenceState,
    SurfaceElevation, SurfacePadding, logical_px, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, Bounds, Context, InteractiveElement, IntoElement, ParentElement, Pixels, Rgba,
    ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Window, canvas, div,
};
use vp_chains::run::{format_elapsed, now_ms};
use vp_chains::{ChainLoadEntry, ChainRun, ChainRunState, ChainStore};

use super::VpShell;
use super::ambient_path::{
    AmbientPolyline, AmbientTuning, SweepSpec, ambient_elapsed_secs, build_round_stroke_path,
    gravity_progress, paint_guide_line, paint_single_sweep, rhythm_sweep_progress,
};
use super::rrail::RrailTab;

/// Execution Queue に出す run の上限。
pub const MAX_QUEUE_RUNS: usize = 8;
/// 終わった run を Bottom Edge に `Done ✓` で残す時間。
pub const SETTLED_SUCCESS_WINDOW_MS: u64 = 20_000;
/// 完了ノード・リンク・ヘアラインバーの Settle の長さ（秒）。
pub const SETTLE_SECS: f32 = 0.42;
/// Settle の重力（`vp-rhythm` の減速）。
const SETTLE_GRAVITY: f32 = -1.0;
/// 展開ログの読み込み上限。
const LOG_TAIL_BYTES: u64 = 8 * 1024;
const LOG_TAIL_LINES: usize = 80;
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

/// Chains タブと Bottom Edge が共有する UI の状態（`RrailUiState::chains`）。
#[derive(Default)]
pub struct ChainsUiState {
    /// 全 run（新しい順。repo での絞り込みは描画で行う）。
    pub runs: Vec<ChainRun>,
    pub runs_stamp: Option<SystemTime>,
    pub loaded_once: bool,
    pub refreshing: bool,
    /// 定義（`entries_repo` の repo のもの）。
    pub entries: Vec<ChainLoadEntry>,
    pub entries_repo: Option<PathBuf>,
    pub entries_loading: bool,
    /// 1 秒 tick が回っているか。
    pub ticking: bool,
    /// ログを展開中の run と、その末尾。
    pub expanded_log: Option<String>,
    pub log_text: Option<(String, String)>,
    /// Bottom Edge で見た（クリックした）失敗の run。
    pub dismissed_failed: HashSet<String>,
    pub progress_anims: HashMap<String, ProgressAnim>,
    pub scroll: ScrollHandle,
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
#[must_use]
pub fn phase_nodes(run: &ChainRun) -> Vec<ChainNode> {
    let n = run.phases.len();
    (0..n)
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
        .collect()
}

/// 終わった phase の数（ヘアラインバーの目標）。
#[must_use]
pub fn done_fraction(run: &ChainRun) -> f32 {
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

/// Execution Queue に出す run（active repo のもの。走っている / 待っている / 再開待ちの run を先に、残りを新しい順で）。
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
/// 終わって [`SETTLED_SUCCESS_WINDOW_MS`] 以内の run がある間だけ。
#[must_use]
pub fn chains_needs_fast_tick(tab_open: bool, runs: &[ChainRun], now_ms: u64) -> bool {
    tab_open
        || runs.iter().any(|r| {
            r.state.is_active()
                || r.finished_at_ms
                    .is_some_and(|t| now_ms.saturating_sub(t) < SETTLED_SUCCESS_WINDOW_MS)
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
    /// 直前に終わったノードと Settle の進み具合（`0..=1`）。
    pub settling: Option<(usize, f32)>,
    pub palette: TrackPalette,
    pub tuning: AmbientTuning,
    /// ノードの半径（論理 px）。
    pub radius: f32,
}

impl TrackInput {
    /// 次のフレームが要るか（走っている、または Settle の途中。reduced motion では要らない）。
    #[must_use]
    pub fn animates(&self) -> bool {
        !self.tuning.reduced_motion
            && (self.nodes.contains(&ChainNode::Active)
                || self.settling.is_some_and(|(_, u)| u < 1.0))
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

/// 鎖トラックを描く（canvas の paint）。
pub(crate) fn paint_track(window: &mut Window, bounds: Bounds<Pixels>, input: &TrackInput) {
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
    let y = h * 0.5;
    let pad = r + 2.0;
    let span = (w - pad * 2.0).max(0.0);
    let xs: Vec<f32> = (0..n)
        .map(|i| {
            if n == 1 {
                w * 0.5
            } else {
                pad + span * i as f32 / (n - 1) as f32
            }
        })
        .collect();
    let origin = bounds.origin;
    let link_w = 1.6;
    let now = ambient_elapsed_secs();

    // リンク
    for i in 0..n.saturating_sub(1) {
        let (x0, x1) = (xs[i] + r + 1.0, xs[i + 1] - r - 1.0);
        if x1 - x0 < 1.0 {
            continue;
        }
        let poly = AmbientPolyline::horizontal(y, x0, x1);
        match input.nodes[i] {
            ChainNode::Done => {
                // 次が Active ならこのリンクは「流れてきた道」。完了の色で引く
                let color = input.done_color(i);
                paint_guide_line(window, origin, &poly, color, link_w, 0.9);
            }
            ChainNode::Active => {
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
            ChainNode::Pending | ChainNode::Failed | ChainNode::Stopped | ChainNode::Reborn => {
                paint_guide_line(window, origin, &poly, input.palette.ground, link_w, 0.28);
            }
        }
    }

    // ノード
    for (i, node) in input.nodes.iter().enumerate() {
        let x = xs[i];
        match node {
            ChainNode::Done => paint_dot(window, origin, x, y, r, input.done_color(i)),
            ChainNode::Active => {
                // Figure の発光（外輪）+ 芯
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
                // 螺旋が止まって次の周を待つ輪: warning の淡い外輪 + 輪 + 芯（動かさない）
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

fn section_heading(title: &str, right: Option<AnyElement>, cx: &Context<VpShell>) -> AnyElement {
    let theme = cx.creo_theme();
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

pub(crate) fn render_chains_tab(shell: &mut VpShell, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = cx.creo_theme();
    let repo = active_repo_root(shell);
    let now = now_ms();
    let metrics = super::editor_host::read_editor_metrics(&shell.editor_host, cx);
    let tuning = AmbientTuning::from_metrics(&metrics, cx.creo_reduced_motion());
    let palette = TrackPalette::from_theme(&theme);
    let now_secs = ambient_elapsed_secs();

    let runs: Vec<ChainRun> = queue_runs(&shell.rrail_ui.chains.runs, repo.as_deref())
        .into_iter()
        .cloned()
        .collect();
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

    body = body.child(section_heading(
        "EXECUTION QUEUE",
        Some(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(format!(
                    "{} 件",
                    active_count(&shell.rrail_ui.chains.runs, repo.as_deref())
                )))
                .into_any_element(),
        ),
        cx,
    ));
    if runs.is_empty() {
        body = body.child(
            div()
                .px(logical_px(tokens::SPACING_S))
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("走っている chain はありません"),
        );
    }
    for run in &runs {
        let card = render_run_card(shell, run, now, now_secs, palette, tuning, cx);
        body = body.child(div().px(logical_px(tokens::SPACING_S)).child(card));
    }

    let reload = CreoButton::new("rrail-chains-reload", "Reload")
        .variant(CreoButtonVariant::Ghost)
        .size(CreoButtonSize::S)
        .on_click(cx.listener(|shell, _ev, _win, cx| {
            shell.reload_chain_entries(true, cx);
        }))
        .into_any_element();
    body = body.child(section_heading("CHAINS", Some(reload), cx));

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
    }
    for (i, entry) in entries.iter().enumerate() {
        let row = render_entry_row(shell, entry, i, repo.as_deref(), now, cx);
        body = body.child(div().px(logical_px(tokens::SPACING_S)).child(row));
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
    now: u64,
    now_secs: f64,
    palette: TrackPalette,
    tuning: AmbientTuning,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let id = run.run_id.clone();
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
    if run.state.is_settled() {
        let rid = id.clone();
        head = head.child(
            CreoButton::new(SharedString::from(format!("chain-clear-{id}")), "Clear")
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.clear_chain_run(rid.clone(), cx);
                })),
        );
    }

    let meta = div()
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
        );

    // 鎖トラック + phase 名
    let settling = settling_node(run).map(|(i, since)| (i, settle_progress(now, since)));
    let track = TrackInput {
        nodes: phase_nodes(run),
        settling,
        palette,
        tuning,
        radius: 4.5,
    };
    let track_el = canvas(
        |b, _, _| b,
        move |b, _, window, _| paint_track(window, b, &track),
    )
    .w_full()
    .h(logical_px(16.0));
    let mut labels = div().w_full().flex().gap(logical_px(2.0));
    for (i, p) in run.phases.iter().enumerate() {
        let node = phase_nodes(run)[i];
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
                .child(track_el)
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
        let why = note.as_deref().unwrap_or("round ceiling reached");
        card = card.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.semantic_warning))
                .child(SharedString::from(format!(
                    "↻ round {round}/{ceiling} で一時停止 — {why}（Resume で続ける）"
                ))),
        );
    }

    let expanded = shell.rrail_ui.chains.expanded_log.as_deref() == Some(id.as_str());
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let rid = id.clone();
    card = card.child(
        div()
            .id(SharedString::from(format!("chain-log-toggle-{id}")))
            .cursor_pointer()
            .rounded(logical_px(tokens::RADIUS_XS))
            .hover(move |s| s.bg(hover_bg))
            .flex()
            .items_center()
            .gap(logical_px(4.0))
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
            .text_color(to_rgba(theme.text_tertiary))
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                shell.toggle_chain_log(rid.clone(), cx);
            }))
            .child(
                CreoIcon::new(if expanded {
                    CreoIconName::ChevronDown
                } else {
                    CreoIconName::ChevronRight
                })
                .size(CreoIconSize::Xs)
                .rgb(theme.text_tertiary),
            )
            .child("Log"),
    );
    if expanded {
        let text = match &shell.rrail_ui.chains.log_text {
            Some((rid, t)) if *rid == id => {
                if t.is_empty() {
                    "（ログはまだ空）".to_string()
                } else {
                    t.clone()
                }
            }
            _ => "読み込み中…".to_string(),
        };
        let entity = shell.rrail_ui.text_cache.get_or_sync(
            &format!("rrail-chain-log:{id}"),
            &text,
            tokens::TYPOGRAPHY_SIZE_XS,
            true,
            Some(to_hsla(theme.text_secondary)),
            cx,
        );
        card = card.child(
            div()
                .w_full()
                .p(logical_px(tokens::SPACING_XS))
                .rounded(logical_px(tokens::RADIUS_XS))
                .bg(to_rgba(theme.surface_bg_subtle))
                .child(entity),
        );
    }
    div().w_full().child(card).into_any_element()
}

fn render_entry_row(
    shell: &VpShell,
    entry: &ChainLoadEntry,
    index: usize,
    repo: Option<&Path>,
    now: u64,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let surface = CreoSurface::new()
        .elevation(SurfaceElevation::Card)
        .padding(SurfacePadding::S)
        .map_div(|d| d.w_full().flex().flex_col().gap(logical_px(4.0)));
    match entry {
        ChainLoadEntry::Broken { path, error } => surface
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
        ChainLoadEntry::Ready { spec, path, origin } => {
            let chain_id = spec.id.clone();
            let last = last_run_for(&shell.rrail_ui.chains.runs, &spec.id, repo);
            let mut meta = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(logical_px(4.0))
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(format!(
                            "{} · slot {} · {} phase{}",
                            spec.id,
                            spec.slot,
                            spec.phases.len(),
                            if spec.phases.len() == 1 { "" } else { "s" }
                        ))),
                );
            if spec.detached {
                meta = meta.child(
                    CreoPill::new("detached")
                        .variant(CreoPillVariant::Brand)
                        .size(CreoPillSize::S),
                );
            }
            if let Some(r) = last {
                meta = meta.child(
                    CreoPill::new(SharedString::from(format!(
                        "{} {}",
                        r.state.label(),
                        format_elapsed(r.elapsed_ms(now))
                    )))
                    .variant(state_pill_variant(&r.state))
                    .size(CreoPillSize::S),
                );
            }
            let mut col = div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(logical_px(2.0))
                .child(
                    div()
                        .truncate()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(to_rgba(theme.text_primary))
                        .child(SharedString::from(spec.label.clone())),
                )
                .child(meta);
            if let Some(d) = &spec.description {
                col = col.child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(d.clone())),
                );
            }
            col = col.child(
                div()
                    .text_size(logical_px(10.0))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child(SharedString::from(format!("{path} [{}]", origin.label()))),
            );
            surface
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_start()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(col)
                        .child(
                            CreoButton::new(
                                SharedString::from(format!("chain-run-{index}")),
                                "▶ Run",
                            )
                            .variant(CreoButtonVariant::Secondary)
                            .size(CreoButtonSize::S)
                            .on_click(cx.listener(
                                move |shell, _ev, _win, cx| {
                                    shell.run_chain(chain_id.clone(), cx);
                                },
                            )),
                        ),
                )
                .into_any_element()
        }
    }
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

    /// run を（裏の thread で）読み直す。worker の消えた run の回収もここで起きる。
    pub(crate) fn refresh_chain_runs(&mut self, cx: &mut Context<Self>) {
        if self.rrail_ui.chains.refreshing {
            return;
        }
        self.rrail_ui.chains.refreshing = true;
        let expanded = self.rrail_ui.chains.expanded_log.clone();
        let rt = self.runtime.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let join = rt.spawn_blocking(move || {
                let store = ChainStore::from_env();
                let stamp = store.runs_stamp();
                let runs = store.list_reconciled(&vp_chains::liveness::SystemLiveness);
                let log = expanded.and_then(|id| {
                    let run = runs.iter().find(|r| r.run_id == id)?;
                    let path = store.log_path_of(run).ok()?;
                    let text = vp_chains::run::tail_log(&path, LOG_TAIL_BYTES, LOG_TAIL_LINES)
                        .unwrap_or_default();
                    Some((id, text))
                });
                (stamp, runs, log)
            });
            let result = join.await;
            let _ = this.update(cx, |shell, cx| {
                let st = &mut shell.rrail_ui.chains;
                st.refreshing = false;
                if let Ok((stamp, runs, log)) = result {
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
                    st.runs = runs;
                    st.runs_stamp = stamp;
                    st.loaded_once = true;
                    if log.is_some() {
                        st.log_text = log;
                    }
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

    pub(crate) fn clear_chain_run(&mut self, run_id: String, cx: &mut Context<Self>) {
        if self.rrail_ui.chains.expanded_log.as_deref() == Some(run_id.as_str()) {
            self.rrail_ui.chains.expanded_log = None;
        }
        self.run_chain_op(
            move |store| vp_chains::clear_run(store, &run_id).map_err(|e| e.to_string()),
            cx,
        );
    }

    pub(crate) fn toggle_chain_log(&mut self, run_id: String, cx: &mut Context<Self>) {
        if self.rrail_ui.chains.expanded_log.as_deref() == Some(run_id.as_str()) {
            self.rrail_ui.chains.expanded_log = None;
        } else {
            self.rrail_ui.chains.expanded_log = Some(run_id);
            self.rrail_ui.chains.log_text = None;
            self.refresh_chain_runs(cx);
        }
        cx.notify();
    }

    /// Bottom Edge の地ボタン — Chains タブを開く（失敗の表示はここで見たことにする）。
    pub(crate) fn open_chains_from_strip(
        &mut self,
        dismiss_failed: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(id) = dismiss_failed {
            self.rrail_ui.chains.dismissed_failed.insert(id);
        }
        if !self.chains_tab_open() {
            self.reveal_tool(RrailTab::Chains, cx);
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
            nodes,
            settling,
            palette,
            tuning: AmbientTuning {
                reduced_motion: reduced,
                ..AmbientTuning::default()
            },
            radius: 4.5,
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
}
