//! アンビエントパスの描画（`gpui::canvas` + `gpui::PathBuilder::stroke`）。
//!
//! - 構造は、地トーンの細いガイド線（[`paint_guide_line`]）や面の差で静かに見せる
//! - 稼働中（`Active`）と応答待ち（`NeedsYou`）だけ、1 本の淡い光がパスの始点から終点へ 1 回通り抜け、
//!   心地よい休止を挟んでまた通る（シングルスイープ。[`rhythm_sweep_progress`] / [`paint_single_sweep`]）
//! - `vp-rhythm`: 間合いは拍（`bpm` × 拍数）、進み方は重力（[`gravity_progress`]）、流れる向きは
//!   既定の右（`+X`）・下（`+Y`）に揃える（[`AmbientPolyline::oriented`]）
//! - 待機中・選択中・reduced motion では完全に静止し、`request_animation_frame` もしない
//!   （GPUI ではフレーム要求が root view 全体の再描画になるため、動き = 稼働の合図に絞る）

use std::f32::consts::PI;
use std::sync::LazyLock;
use std::time::Instant;

use creo_ui_gpui::logical_px;
use gpui::{
    AnyElement, Bounds, IntoElement, LineCap, Path, PathBuilder, PathStyle, Pixels, Point, Rgba,
    StrokeOptions, Styled, Window, canvas, point, px,
};

static AMBIENT_EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

/// プロセス起動からの単調増加秒。再描画をまたいでもスイープの位相が途切れない。
/// （部品ごとのタイマーでリセットされないようにする）
///
/// f64 で返す。f32 だと起動から数日で 1 コマ（16ms）より粗い刻みになり、スイープがカクつく
/// （1 週間で約 62ms 刻み）。周期の計算（[`rhythm_sweep_progress`]）も f64 で行う。
#[inline]
pub(crate) fn ambient_elapsed_secs() -> f64 {
    AMBIENT_EPOCH.elapsed().as_secs_f64()
}

/// 横の流れの向き（`vp-rhythm`）。既定は右（`+X`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum HorizontalFlow {
    /// 左から右へ（`+X`）。
    #[default]
    Right,
    /// 右から左へ（`-X`）。
    Left,
}

impl HorizontalFlow {
    /// Live Editor の select 値（`"right"` / `"left"`）から。未知の文字列は既定（`Right`）。
    #[must_use]
    pub(crate) fn from_knob(value: &str) -> Self {
        match value {
            "left" => Self::Left,
            _ => Self::Right,
        }
    }

    /// 軸の符号（`Right = +1`, `Left = -1`）。
    #[inline]
    #[must_use]
    pub(crate) fn sign(self) -> f32 {
        match self {
            Self::Right => 1.0,
            Self::Left => -1.0,
        }
    }
}

/// 縦の流れの向き（`vp-rhythm`）。既定は下（`+Y`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum VerticalFlow {
    /// 上から下へ（`+Y`）。
    #[default]
    Down,
    /// 下から上へ（`-Y`）。
    Up,
}

impl VerticalFlow {
    /// Live Editor の select 値（`"down"` / `"up"`）から。未知の文字列は既定（`Down`）。
    #[must_use]
    pub(crate) fn from_knob(value: &str) -> Self {
        match value {
            "up" => Self::Up,
            _ => Self::Down,
        }
    }

    /// 軸の符号（`Down = +1`, `Up = -1`）。
    #[inline]
    #[must_use]
    pub(crate) fn sign(self) -> f32 {
        match self {
            Self::Down => 1.0,
            Self::Up => -1.0,
        }
    }
}

/// `needs_you` の面・枝に自動で掛ける重力（`+1.0` = 引力で目的地へ加速し、視線を誘導する）。
pub(crate) const NEEDS_YOU_PULL_GRAVITY: f32 = 1.0;

/// 重力の既定（`-1.0` = Subdued Settle。初速が速く、終端へ静かに落ち着く）。
const SETTLE_GRAVITY: f32 = -1.0;

/// 重力を `[-1.0, 1.0]` に収める（非有限は既定の Settle）。
#[inline]
fn safe_gravity(gravity: f32) -> f32 {
    if gravity.is_finite() {
        gravity.clamp(-1.0, 1.0)
    } else {
        SETTLE_GRAVITY
    }
}

/// `EditorMetrics`（Live Editor の `vp-rhythm` ノード）から取るチューニング値。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct AmbientTuning {
    /// 基軸テンポ（BPM）。スイープ・枝のずらし・席替えはすべてこの拍で数える。
    pub(crate) bpm: f32,
    /// 横帯（Composer 上縁 / `CURRENT` 上縁）の通過の拍数。
    pub(crate) band_sweep_beats: f32,
    /// 横帯の休止の拍数。
    pub(crate) band_rest_beats: f32,
    /// ツリーの枝の通過の拍数。
    pub(crate) branch_sweep_beats: f32,
    /// ツリーの枝の休止の拍数。
    pub(crate) branch_rest_beats: f32,
    /// 進み方の重力（`-1.0` = Settle の減速 … `0.0` = 等速 … `+1.0` = 引力の加速）。
    pub(crate) gravity: f32,
    /// 横の流れの向き。
    pub(crate) dir_x: HorizontalFlow,
    /// 縦の流れの向き。
    pub(crate) dir_y: VerticalFlow,
    /// スイープの光の濃さ。
    pub(crate) sweep_opacity: f32,
    /// ガイド線の濃さ。
    pub(crate) guide_opacity: f32,
    pub(crate) reduced_motion: bool,
}

impl Default for AmbientTuning {
    fn default() -> Self {
        Self::from_metrics(&super::editor_host::EditorMetrics::default(), false)
    }
}

impl AmbientTuning {
    /// Live Editor の `vp-rhythm` ノブ（[`EditorMetrics`]）と reduced motion 設定から組み立てる。
    ///
    /// [`EditorMetrics`]: super::editor_host::EditorMetrics
    #[must_use]
    pub(crate) fn from_metrics(
        metrics: &super::editor_host::EditorMetrics,
        reduced_motion: bool,
    ) -> Self {
        Self {
            bpm: metrics.rhythm_bpm,
            band_sweep_beats: metrics.rhythm_band_sweep_beats,
            band_rest_beats: metrics.rhythm_band_rest_beats,
            branch_sweep_beats: metrics.rhythm_branch_sweep_beats,
            branch_rest_beats: metrics.rhythm_branch_rest_beats,
            gravity: metrics.rhythm_gravity,
            dir_x: metrics.rhythm_dir_x,
            dir_y: metrics.rhythm_dir_y,
            sweep_opacity: metrics.ambient_sweep_opacity,
            guide_opacity: metrics.ambient_guide_opacity,
            reduced_motion,
        }
    }

    /// 1 拍の秒数（`60 / bpm`）。`bpm` は `RHYTHM_BPM_MIN..=RHYTHM_BPM_MAX` に収め、非有限なら既定。
    #[must_use]
    pub(crate) fn beat_secs(&self) -> f32 {
        60.0 / safe_bpm(self.bpm)
    }

    /// 横帯の間合い（拍数 × 1 拍）。
    #[must_use]
    pub(crate) fn band_timing(&self) -> SweepTiming {
        self.timing(self.band_sweep_beats, self.band_rest_beats)
    }

    /// ツリーの枝の間合い（拍数 × 1 拍）。
    #[must_use]
    pub(crate) fn branch_timing(&self) -> SweepTiming {
        self.timing(self.branch_sweep_beats, self.branch_rest_beats)
    }

    fn timing(&self, sweep_beats: f32, rest_beats: f32) -> SweepTiming {
        let beat = self.beat_secs();
        let sweep = if sweep_beats.is_finite() {
            sweep_beats.max(MIN_SWEEP_BEATS)
        } else {
            MIN_SWEEP_BEATS
        };
        let rest = if rest_beats.is_finite() {
            rest_beats.max(0.0)
        } else {
            0.0
        };
        SweepTiming {
            sweep_secs: sweep * beat,
            rest_secs: rest * beat,
        }
    }
}

/// 通過の拍数の下限（ノブの最小値と同じ半拍）。
const MIN_SWEEP_BEATS: f32 = 0.5;

/// `bpm` を安全な範囲に収める（非有限・0 以下は既定の [`RHYTHM_BPM`]）。
#[must_use]
pub(crate) fn safe_bpm(bpm: f32) -> f32 {
    if bpm.is_finite() && bpm > 0.0 {
        bpm.clamp(
            super::editor_host::RHYTHM_BPM_MIN as f32,
            super::editor_host::RHYTHM_BPM_MAX as f32,
        )
    } else {
        RHYTHM_BPM as f32
    }
}

/// パスの状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AmbientFlowActivity {
    /// 待機中。静止。
    Calm,
    /// 選択中。静止（色で示す）。
    Focused,
    /// 稼働中の agent / 応答中・思考中・tool 実行中。シングルスイープが通る。
    Active,
    /// 応答待ち・未読 wire（`needs_you`）。スイープが引力（[`NEEDS_YOU_PULL_GRAVITY`]）で
    /// 目的地へ加速し、視線を誘導する。
    NeedsYou,
}

impl AmbientFlowActivity {
    /// スイープを動かすか（= 次のフレームを要求するか）。`Active` / `NeedsYou` かつ reduced motion
    /// でないときだけ（`Calm` / `Focused` は 0 RAF）。
    #[inline]
    pub(crate) fn animates(self, tuning: AmbientTuning) -> bool {
        matches!(self, Self::Active | Self::NeedsYou) && !tuning.reduced_motion
    }

    /// この状態で実際に使う重力。`NeedsYou` は引力 `+1.0`、それ以外はユーザー設定値
    /// （`[-1.0, 1.0]` に収め、非有限なら Settle の `-1.0`）。
    #[must_use]
    pub(crate) fn effective_gravity(self, base_gravity: f32) -> f32 {
        match self {
            Self::NeedsYou => NEEDS_YOU_PULL_GRAVITY,
            Self::Calm | Self::Focused | Self::Active => safe_gravity(base_gravity),
        }
    }
}

/// シングルスイープの間合い（秒）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SweepTiming {
    /// 始点から終点まで通り抜ける時間。
    pub(crate) sweep_secs: f32,
    /// 通り抜けてから次の通過までの静かな休止。
    pub(crate) rest_secs: f32,
}

/// `vp-rhythm` の既定テンポ。画面の脈動（席替え・横スイープ・枝）はこの拍に合わせる。
pub(crate) const RHYTHM_BPM: f64 = 82.7;

/// 重力付きの進み方。`u`（`0..=1`、非有限は `1`）を `gravity`（`[-1, 1]`、非有限は `-1`）で曲げる。
///
/// - `gravity < 0`（Settle）: 等速と粘性減速 `1 - (1 - u)^2.15` の混ぜ合わせ。`-1` で粘性減速そのもの
/// - `gravity = 0`: 等速
/// - `gravity > 0`（引力）: 等速と加速 `u^2.15` の混ぜ合わせ。`+1` で目的地へ吸い込まれるように加速
///
/// どちらも端点が `0` / `1` に固定された単調関数の凸結合なので、単調でオーバーシュートしない。
#[must_use]
pub(crate) fn gravity_progress(u: f32, gravity: f32) -> f32 {
    let u = if u.is_finite() {
        u.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let g = safe_gravity(gravity);
    if g >= 0.0 {
        (1.0 - g) * u + g * u.powf(2.15)
    } else {
        let d = -g;
        (1.0 - d) * u + d * (1.0 - (1.0 - u).powf(2.15))
    }
}

/// 粘性イージング（Viscous Drag）: 流体の中を抵抗を受けながら押し進むように、進むほどじわっと
/// 遅くなる ease-out。`1 - (1 - u)^2.15`（= [`gravity_progress`] の `gravity = -1`）。
#[must_use]
pub(crate) fn viscous_drag(u: f32) -> f32 {
    gravity_progress(u, SETTLE_GRAVITY)
}

/// いまスイープが通過中なら、その進み具合（`0.0..=1.0`、[`gravity_progress`] 済み）。休止中は `None`。
///
/// `delay_secs` が正なら、そのぶん遅れて通る（親 → 子へ光が伝わる）。壊れた値（`NaN` / `±Inf`）でも
/// 落ちず、通過時間は最低 0.05 秒に保つ（0 除算しない）。周期の中の位置は f64 で求める。
#[must_use]
pub(crate) fn rhythm_sweep_progress(
    elapsed_secs: f64,
    timing: SweepTiming,
    delay_secs: f32,
    gravity: f32,
) -> Option<f32> {
    let sweep = if timing.sweep_secs.is_finite() {
        f64::from(timing.sweep_secs.max(0.05))
    } else {
        0.05
    };
    let rest = if timing.rest_secs.is_finite() {
        f64::from(timing.rest_secs.max(0.0))
    } else {
        0.0
    };
    let safe_delay = if delay_secs.is_finite() {
        delay_secs
    } else {
        0.0
    };
    let t = (elapsed_secs - f64::from(safe_delay)).rem_euclid(sweep + rest);
    if !t.is_finite() || t >= sweep {
        return None;
    }
    Some(gravity_progress((t / sweep) as f32, gravity))
}

/// 弧長でパラメータ化した 2D 折れ線（論理 px）。
#[derive(Debug, Clone)]
pub(crate) struct AmbientPolyline {
    points: Vec<(f32, f32)>,
    cum_len: Vec<f32>,
    total_len: f32,
}

impl AmbientPolyline {
    #[must_use]
    pub(crate) fn from_points(raw: Vec<(f32, f32)>) -> Self {
        let mut points: Vec<(f32, f32)> = Vec::with_capacity(raw.len());
        let mut cum_len: Vec<f32> = Vec::with_capacity(raw.len());
        let mut acc = 0.0_f32;

        for pt in raw {
            if !pt.0.is_finite() || !pt.1.is_finite() {
                continue;
            }
            if let Some(&(px0, py0)) = points.last() {
                let seg = (pt.0 - px0).hypot(pt.1 - py0);
                if seg <= 1e-4 {
                    continue;
                }
                acc += seg;
            }
            points.push(pt);
            cum_len.push(acc);
        }

        Self {
            points,
            cum_len,
            total_len: acc,
        }
    }

    #[inline]
    #[must_use]
    pub(crate) fn total_len(&self) -> f32 {
        self.total_len
    }

    #[inline]
    #[must_use]
    pub(crate) fn points(&self) -> &[(f32, f32)] {
        &self.points
    }

    #[must_use]
    pub(crate) fn horizontal(y: f32, x_start: f32, x_end: f32) -> Self {
        Self::from_points(vec![(x_start, y), (x_end, y)])
    }

    #[must_use]
    pub(crate) fn vertical(x: f32, y_start: f32, y_end: f32) -> Self {
        Self::from_points(vec![(x, y_start), (x, y_end)])
    }

    /// 角の丸い L 字（`╰─`）。`(trunk_x, y_start)` から `branch_y` まで下り、`end_x` まで右へ。
    #[must_use]
    pub(crate) fn rounded_elbow(
        trunk_x: f32,
        y_start: f32,
        branch_y: f32,
        end_x: f32,
        corner_radius: f32,
    ) -> Self {
        let dy = (branch_y - y_start).max(0.0);
        let dx = (end_x - trunk_x).max(0.0);
        let r = corner_radius.clamp(0.0, dy.min(dx));

        let mut pts = Vec::with_capacity(12);
        pts.push((trunk_x, y_start));

        if r <= 0.25 {
            pts.push((trunk_x, branch_y));
            pts.push((end_x, branch_y));
            return Self::from_points(pts);
        }

        let cy = branch_y - r;
        let cx = trunk_x + r;
        if cy > y_start + 0.1 {
            pts.push((trunk_x, cy));
        }

        // PI（左: trunk_x, cy）から PI/2（下: cx, branch_y）までの 1/4 円。画面座標（+Y が下）で
        // x = cx + r*cos(theta), y = cy + r*sin(theta)、theta は PI から PI/2 へ。
        const CORNER_STEPS: usize = 7;
        for step in 1..=CORNER_STEPS {
            let frac = step as f32 / CORNER_STEPS as f32;
            let theta = PI - frac * (PI * 0.5);
            pts.push((cx + r * theta.cos(), cy + r * theta.sin()));
        }

        if end_x > cx + 0.1 {
            pts.push((end_x, branch_y));
        }

        Self::from_points(pts)
    }

    /// 始点と終点を入れ替えた折れ線（同じ形を逆向きに辿る）。
    #[must_use]
    pub(crate) fn reversed(&self) -> Self {
        Self::from_points(self.points.iter().rev().copied().collect())
    }

    /// `vp-rhythm` の向きに合わせた折れ線。始点 → 終点の正味の変位 `(dx, dy)` を軸の符号
    /// `(sx, sy)` に射影し、逆向き（`dx·sx + dy·sy < 0`）なら [`Self::reversed`] する。射影が 0
    /// （向きに直交）のときは縦が `Up` なら反転する。
    #[must_use]
    pub(crate) fn oriented(&self, dir_x: HorizontalFlow, dir_y: VerticalFlow) -> Self {
        let (Some(&(x0, y0)), Some(&(x1, y1))) = (self.points.first(), self.points.last()) else {
            return self.clone();
        };
        let sx = dir_x.sign();
        let sy = dir_y.sign();
        let proj = (x1 - x0) * sx + (y1 - y0) * sy;
        if proj < -1e-4 || (proj.abs() <= 1e-4 && sy < 0.0) {
            self.reversed()
        } else {
            self.clone()
        }
    }

    /// 弧長 `s`（`0.0 ..= total_len`）の位置 `(x, y)` を補間する。
    #[must_use]
    pub(crate) fn sample_at(&self, s: f32) -> Option<(f32, f32)> {
        if self.points.is_empty() {
            return None;
        }
        if self.points.len() == 1 || self.total_len <= 1e-4 {
            return Some(self.points[0]);
        }
        let clamped = s.clamp(0.0, self.total_len);
        let idx = match self.cum_len.binary_search_by(|v| v.total_cmp(&clamped)) {
            Ok(exact) => return Some(self.points[exact]),
            Err(ins) => ins,
        };
        if idx == 0 {
            return Some(self.points[0]);
        }
        if idx >= self.points.len() {
            return self.points.last().copied();
        }
        let s0 = self.cum_len[idx - 1];
        let s1 = self.cum_len[idx];
        let span = (s1 - s0).max(1e-5);
        let t = ((clamped - s0) / span).clamp(0.0, 1.0);
        let (x0, y0) = self.points[idx - 1];
        let (x1, y1) = self.points[idx];
        Some((x0 + (x1 - x0) * t, y0 + (y1 - y0) * t))
    }

    /// 曲線に沿った `[s_start, s_end]` の部分折れ線を取り出す。
    /// 途中の折れ点を残すので、光の筋は角丸に沿って曲がる。
    #[must_use]
    pub(crate) fn extract_subpath(&self, s_start: f32, s_end: f32) -> Vec<(f32, f32)> {
        if self.points.len() < 2 || self.total_len <= 1e-4 {
            return Vec::new();
        }
        let a = s_start.clamp(0.0, self.total_len);
        let b = s_end.clamp(0.0, self.total_len);
        if b - a <= 0.15 {
            return Vec::new();
        }

        let mut out = Vec::with_capacity(8);
        if let Some(p_start) = self.sample_at(a) {
            out.push(p_start);
        }
        for (i, &d) in self.cum_len.iter().enumerate() {
            if d > a + 1e-3 && d < b - 1e-3 {
                out.push(self.points[i]);
            }
        }
        if let Some(p_end) = self.sample_at(b)
            && out
                .last()
                .is_none_or(|&(lx, ly)| (p_end.0 - lx).hypot(p_end.1 - ly) > 0.05)
        {
            out.push(p_end);
        }

        if out.len() >= 2 { out } else { Vec::new() }
    }
}

/// 論理 `(x, y)` 座標を `origin` だけずらし、端の丸い GPUI [`Path`] を作る。
pub(crate) fn build_round_stroke_path(
    origin: Point<Pixels>,
    pts: &[(f32, f32)],
    line_width_px: f32,
) -> Option<Path> {
    if pts.len() < 2 || line_width_px <= 0.05 {
        return None;
    }
    let width = logical_px(line_width_px);
    let mut builder = PathBuilder::stroke(width).with_style(PathStyle::Stroke(StrokeOptions {
        line_width: width.as_f32(),
        line_cap: LineCap::Round,
        ..Default::default()
    }));

    let (x0, y0) = pts[0];
    builder.move_to(point(origin.x + logical_px(x0), origin.y + logical_px(y0)));
    for &(x, y) in &pts[1..] {
        builder.line_to(point(origin.x + logical_px(x), origin.y + logical_px(y)));
    }
    builder.build().ok()
}

#[inline]
fn with_alpha(mut c: Rgba, alpha: f32) -> Rgba {
    c.a = (c.a * alpha).clamp(0.0, 1.0);
    c
}

/// 地トーンの細いガイド線（静止）。
pub(crate) fn paint_guide_line(
    window: &mut Window,
    origin: Point<Pixels>,
    poly: &AmbientPolyline,
    color: Rgba,
    width_px: f32,
    alpha: f32,
) {
    let alpha = alpha.clamp(0.0, 1.0);
    if alpha <= 0.004 {
        return;
    }
    if let Some(path) = build_round_stroke_path(origin, poly.points(), width_px) {
        window.paint_path(path, with_alpha(color, alpha));
    }
}

/// シングルスイープの光の見た目。
#[derive(Debug, Clone, Copy)]
pub(crate) struct SweepSpec {
    pub(crate) color: Rgba,
    pub(crate) width_px: f32,
    /// 彗星の尾の長さ（先頭が通り抜けた後も、この長さぶん軌跡が残って消えていく）。
    pub(crate) tail_len_px: f32,
    pub(crate) opacity: f32,
}

/// 彗星の 1 層（パス上の区間 `[start, end]` と、その層の濃さ・太さ）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct CometLayer {
    pub(crate) start: f32,
    pub(crate) end: f32,
    pub(crate) alpha: f32,
    pub(crate) width_scale: f32,
}

/// 尾の 7 層（尾の長さに対する割合, 濃さ, 太さ）。尾ほど長く・薄く・細く、指数的に減衰する。
/// 層は重ねて描くので、先頭に近いほど濃さが積み重なって明るくなる。
const COMET_TAIL_LAYERS: [(f32, f32, f32); 7] = [
    (1.00, 0.05, 0.55),
    (0.72, 0.07, 0.65),
    (0.52, 0.09, 0.75),
    (0.37, 0.11, 0.85),
    (0.26, 0.13, 0.92),
    (0.18, 0.15, 1.00),
    (0.12, 0.17, 1.05),
];
/// 先端コア（最前部の芯のある輝き）の長さの上限・濃さ・太さ。長さは尾の 10% までに抑え、
/// 短い枝でも核がいちばん短い層（= 先頭が抜けると最初に消える層）になるようにする。
const COMET_CORE: (f32, f32, f32) = (3.0, 0.55, 1.10);
/// 核の長さの、尾の長さに対する上限の割合（尾の最短層 0.12 より短く保つ）。
const COMET_CORE_MAX_FRAC: f32 = 0.1;

/// 先頭 `head` の彗星を、パス `[0, total]` にクランプした層の区間に分ける。
/// `head` は `0` から `total + tail_len` まで進む。先頭が終端を越えた後も尾の区間は終端まで残り、
/// 短い（明るい）層から順に消えるので、軌跡がすーっと薄れて消え切る。
#[must_use]
pub(crate) fn comet_layers(head: f32, total: f32, tail_len: f32) -> Vec<CometLayer> {
    let mut layers = Vec::with_capacity(COMET_TAIL_LAYERS.len() + 1);
    let mut push = |len: f32, alpha: f32, width_scale: f32| {
        let start = (head - len).max(0.0);
        let end = head.min(total);
        if end - start > 0.15 {
            layers.push(CometLayer {
                start,
                end,
                alpha,
                width_scale,
            });
        }
    };
    for &(len_frac, alpha, width_scale) in &COMET_TAIL_LAYERS {
        push(tail_len * len_frac, alpha, width_scale);
    }
    let (core_len, core_alpha, core_width) = COMET_CORE;
    push(
        core_len.min(tail_len * COMET_CORE_MAX_FRAC),
        core_alpha,
        core_width,
    );
    layers
}

/// 進み具合 `progress`（`0..=1`）の位置に、1 本の淡い彗星（先端の核 + 長く消えていく尾）を描く。
/// 先頭が始点から入り、尾が終点から抜け切るまでを `0..=1` に対応させる。
pub(crate) fn paint_single_sweep(
    window: &mut Window,
    origin: Point<Pixels>,
    poly: &AmbientPolyline,
    spec: SweepSpec,
    progress: f32,
) {
    let total = poly.total_len();
    if total < 2.0 {
        return;
    }
    let peak = spec.opacity.clamp(0.0, 1.0);
    if peak <= 0.005 {
        return;
    }
    let tail_len = spec.tail_len_px.max(3.0);
    let head = progress.clamp(0.0, 1.0) * (total + tail_len);
    for layer in comet_layers(head, total, tail_len) {
        let sub = poly.extract_subpath(layer.start, layer.end);
        if let Some(path) = build_round_stroke_path(origin, &sub, spec.width_px * layer.width_scale)
        {
            let alpha = (peak * layer.alpha).clamp(0.0, 0.95);
            if alpha > 0.004 {
                window.paint_path(path, with_alpha(spec.color, alpha));
            }
        }
    }
}

/// Composer 固定エリアの上縁に敷く極細の帯。稼働中・応答待ちだけ、`vp-rhythm` の向き（既定は
/// 左端から右端）へ 1 本の淡い光がスーッと横切る（待機中は何も描かない = 面の差だけの静かな固定エリア）。
pub(crate) fn render_sweep_band(
    height_px: f32,
    color: Rgba,
    activity: AmbientFlowActivity,
    tuning: AmbientTuning,
) -> AnyElement {
    canvas(
        |bounds, _window, _cx| bounds,
        move |bounds: Bounds<Pixels>, _, window, _cx| {
            if !activity.animates(tuning) {
                return;
            }
            window.request_animation_frame();
            let w = bounds.size.width.as_f32().max(0.0);
            let h = bounds.size.height.as_f32().max(1.0);
            if w < 8.0 {
                return;
            }
            let Some(progress) = rhythm_sweep_progress(
                ambient_elapsed_secs(),
                tuning.band_timing(),
                0.0,
                activity.effective_gravity(tuning.gravity),
            ) else {
                return;
            };
            let poly =
                AmbientPolyline::horizontal(h * 0.5, 0.0, w).oriented(tuning.dir_x, tuning.dir_y);
            paint_single_sweep(
                window,
                bounds.origin,
                &poly,
                SweepSpec {
                    color,
                    width_px: 1.4,
                    // 尾はパスの約 43%（最大 220px）
                    tail_len_px: (w * 0.43).clamp(40.0, 220.0),
                    opacity: tuning.sweep_opacity,
                },
                progress,
            );
        },
    )
    .w_full()
    .h(logical_px(height_px))
    .into_any_element()
}

/// `CURRENT` カードの上縁。稼働中・応答待ちだけ、Center の [`render_sweep_band`] と同じ向き（既定は
/// 左端から右端）・同じ拍（`band_timing`）・位相 0 で 1 本の淡い彗星が走る。応答待ち（`NeedsYou`）は
/// 引力で加速する。待機中・reduced motion では何も描かず、フレームも要求しない。
pub(crate) fn render_current_top_comet(
    height_px: f32,
    color: Rgba,
    activity: AmbientFlowActivity,
    tuning: AmbientTuning,
) -> AnyElement {
    canvas(
        |bounds, _window, _cx| bounds,
        move |bounds: Bounds<Pixels>, _, window, _cx| {
            if !activity.animates(tuning) {
                return;
            }
            window.request_animation_frame();
            let w = bounds.size.width.as_f32().max(0.0);
            let h = bounds.size.height.as_f32().max(1.0);
            if w < 8.0 {
                return;
            }
            let Some(progress) = rhythm_sweep_progress(
                ambient_elapsed_secs(),
                tuning.band_timing(),
                0.0,
                activity.effective_gravity(tuning.gravity),
            ) else {
                return;
            };
            let poly =
                AmbientPolyline::horizontal(h * 0.5, 0.0, w).oriented(tuning.dir_x, tuning.dir_y);
            paint_single_sweep(
                window,
                bounds.origin,
                &poly,
                SweepSpec {
                    color,
                    width_px: 1.4,
                    // 尾はパスの約 43%（最大 220px）
                    tail_len_px: (w * 0.43).clamp(40.0, 220.0),
                    opacity: tuning.sweep_opacity,
                },
                progress,
            );
        },
    )
    .w_full()
    .h(logical_px(height_px))
    .into_any_element()
}

/// Context 使用率のスピードメーター（下部の欠けた `270°` ドーナツ）の幾何。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SpeedometerArcGeometry {
    /// 開始角（画面の度。`135°` = 左下。下に `90°` の切れ目を残す）。
    pub(crate) start_deg: f32,
    /// 背景リングの時計回りの角度（`270°`、終点は右下の `45°`）。
    pub(crate) full_sweep_deg: f32,
    /// `0..=100` に収めた使用率。
    pub(crate) clamped_pct: u8,
    /// 使用率ぶんの時計回りの角度（`0.0 ..= 270.0`）。
    pub(crate) progress_sweep_deg: f32,
}

/// スピードメーターの角度を計算する（開始 `135°`、最大 `270°`、下 `90°` が開く）。
#[must_use]
pub(crate) fn compute_speedometer_arc(pct: u8) -> SpeedometerArcGeometry {
    let clamped_pct = pct.min(100);
    let full_sweep_deg = 270.0_f32;
    let progress_sweep_deg = full_sweep_deg * (f32::from(clamped_pct) / 100.0);
    SpeedometerArcGeometry {
        start_deg: 135.0,
        full_sweep_deg,
        clamped_pct,
        progress_sweep_deg,
    }
}

/// `PathBuilder::stroke` + `arc_to` で正確な円弧の stroke [`Path`] を作る（2 層ドーナツ用）。
pub(crate) fn build_speedometer_arc_stroke(
    center: Point<Pixels>,
    radius_px: f32,
    start_deg: f32,
    sweep_deg: f32,
    stroke_width_px: f32,
) -> Option<Path> {
    if radius_px <= 0.5 || sweep_deg <= 0.2 || stroke_width_px <= 0.05 {
        return None;
    }
    let clamped_sweep = sweep_deg.min(359.5);
    let r = logical_px(radius_px);
    let width = logical_px(stroke_width_px);
    let mut builder = PathBuilder::stroke(width).with_style(PathStyle::Stroke(StrokeOptions {
        line_width: width.as_f32(),
        line_cap: LineCap::Round,
        ..Default::default()
    }));

    let a0 = start_deg.to_radians();
    let start_pt = point(
        center.x + logical_px(radius_px * a0.cos()),
        center.y + logical_px(radius_px * a0.sin()),
    );
    builder.move_to(start_pt);

    // 175° を超える弧は `arc_to` 2 本に分ける。`lyon_path` の SVG 円弧パラメータ化が
    // 180° の境目から 270° まで数値的に安定する。
    if clamped_sweep <= 175.0 {
        let a1 = (start_deg + clamped_sweep).to_radians();
        let end_pt = point(
            center.x + logical_px(radius_px * a1.cos()),
            center.y + logical_px(radius_px * a1.sin()),
        );
        builder.arc_to(point(r, r), px(0.0), false, true, end_pt);
    } else {
        let half = clamped_sweep * 0.5;
        let amid = (start_deg + half).to_radians();
        let a1 = (start_deg + clamped_sweep).to_radians();
        let mid_pt = point(
            center.x + logical_px(radius_px * amid.cos()),
            center.y + logical_px(radius_px * amid.sin()),
        );
        let end_pt = point(
            center.x + logical_px(radius_px * a1.cos()),
            center.y + logical_px(radius_px * a1.sin()),
        );
        builder.arc_to(point(r, r), px(0.0), false, true, mid_pt);
        builder.arc_to(point(r, r), px(0.0), false, true, end_pt);
    }

    builder.build().ok()
}

/// 2 層の下部欠けドーナツで Context 使用率を描く（`gpui::canvas` + `PathBuilder::stroke`）。
/// 背景リング（Track）と使用率の弧（Progress）だけのクリアな割合表示で、動かない。
pub(crate) fn render_context_speedometer_gauge(
    pct: u8,
    size_px: f32,
    track_color: Rgba,
    progress_color: Rgba,
) -> AnyElement {
    let geom = compute_speedometer_arc(pct);
    canvas(
        |bounds, _window, _cx| bounds,
        move |bounds: Bounds<Pixels>, _, window, _cx| {
            let side = bounds.size.width.as_f32().min(bounds.size.height.as_f32());
            if side < 8.0 {
                return;
            }
            let stroke_w = 1.85_f32;
            let radius = (side * 0.5 - stroke_w - 0.6).max(3.0);
            let center = point(
                bounds.origin.x + px(bounds.size.width.as_f32() * 0.5),
                bounds.origin.y + px(bounds.size.height.as_f32() * 0.5 + 0.5),
            );

            // 1 層目: 下部の欠けた 270° の背景リング（控えめ）
            if let Some(track_path) = build_speedometer_arc_stroke(
                center,
                radius,
                geom.start_deg,
                geom.full_sweep_deg,
                stroke_w,
            ) {
                window.paint_path(track_path, with_alpha(track_color, 0.24));
            }

            // 2 層目: 使用率ぶんの弧（0%..=pct%）
            if let Some(prog_path) = build_speedometer_arc_stroke(
                center,
                radius,
                geom.start_deg,
                geom.progress_sweep_deg,
                stroke_w,
            ) {
                window.paint_path(prog_path, with_alpha(progress_color, 0.9));
            }
        },
    )
    .w(logical_px(size_px))
    .h(logical_px(size_px))
    .flex_shrink_0()
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn polyline_rounded_elbow_and_subpath_extraction_preserve_smooth_corner_geometry() {
        let elbow = AmbientPolyline::rounded_elbow(7.0, 0.0, 14.0, 18.0, 5.0);
        assert!(elbow.total_len() > 18.0);
        assert!(elbow.points().len() >= 8);

        let start = elbow.sample_at(0.0).expect("start sample");
        assert!((start.0 - 7.0).abs() < 1e-3);
        assert!(start.1.abs() < 1e-3);

        let end = elbow.sample_at(elbow.total_len()).expect("end sample");
        assert!((end.0 - 18.0).abs() < 1e-3);
        assert!((end.1 - 14.0).abs() < 1e-3);

        // 角をまたぐ wisp の部分折れ線は、弦ではなく角の途中の点を含む
        let mid = elbow.total_len() * 0.55;
        let sub = elbow.extract_subpath(mid - 5.0, mid + 5.0);
        assert!(
            sub.len() >= 3,
            "wisp crossing corner must follow curve vertices"
        );
        let built = build_round_stroke_path(point(px(0.0), px(0.0)), &sub, 1.5);
        assert!(built.is_some());
    }

    #[test]
    fn speedometer_arc_geometry_and_path_builder_cover_0_to_100_percent() {
        let g0 = compute_speedometer_arc(0);
        assert_eq!(g0.start_deg, 135.0);
        assert_eq!(g0.full_sweep_deg, 270.0);
        assert_eq!(g0.progress_sweep_deg, 0.0);
        assert!(
            build_speedometer_arc_stroke(point(px(8.0), px(8.0)), 6.0, g0.start_deg, 0.0, 1.8)
                .is_none()
        );

        // 270° の背景リングが作れる
        assert!(
            build_speedometer_arc_stroke(
                point(px(8.0), px(8.0)),
                6.0,
                g0.start_deg,
                g0.full_sweep_deg,
                1.8
            )
            .is_some()
        );

        // 1%, 50%, 67%（180° の境目）, 100%, 100% 超のクランプで、どれも有効な stroke path になる
        for (pct, expected_sweep) in [
            (1_u8, 2.7_f32),
            (50, 135.0),
            (67, 180.9),
            (100, 270.0),
            (140, 270.0),
        ] {
            let g = compute_speedometer_arc(pct);
            assert!((g.progress_sweep_deg - expected_sweep).abs() < 0.05);
            let path = build_speedometer_arc_stroke(
                point(px(8.0), px(8.0)),
                6.0,
                g.start_deg,
                g.progress_sweep_deg,
                1.8,
            );
            assert!(path.is_some(), "pct={pct} must produce valid stroke path");
        }
    }

    #[test]
    fn active_and_needs_you_animate_while_calm_and_focused_stay_at_zero_raf() {
        let t = AmbientTuning::default();
        assert!(AmbientFlowActivity::Active.animates(t));
        assert!(AmbientFlowActivity::NeedsYou.animates(t));
        assert!(!AmbientFlowActivity::Focused.animates(t));
        assert!(!AmbientFlowActivity::Calm.animates(t));
        let reduced = AmbientTuning {
            reduced_motion: true,
            ..t
        };
        assert!(!AmbientFlowActivity::Active.animates(reduced));
        assert!(!AmbientFlowActivity::NeedsYou.animates(reduced));
    }

    #[test]
    fn needs_you_pulls_with_positive_gravity_and_others_keep_the_user_gravity() {
        assert_eq!(NEEDS_YOU_PULL_GRAVITY, 1.0);
        assert_eq!(AmbientFlowActivity::NeedsYou.effective_gravity(-1.0), 1.0);
        assert_eq!(AmbientFlowActivity::NeedsYou.effective_gravity(-0.3), 1.0);
        assert_eq!(AmbientFlowActivity::Active.effective_gravity(-1.0), -1.0);
        assert_eq!(AmbientFlowActivity::Active.effective_gravity(0.4), 0.4);
        // 範囲外は収め、非有限は Settle
        assert_eq!(AmbientFlowActivity::Active.effective_gravity(3.0), 1.0);
        assert_eq!(AmbientFlowActivity::Active.effective_gravity(-3.0), -1.0);
        assert_eq!(
            AmbientFlowActivity::Active.effective_gravity(f32::NAN),
            -1.0
        );
        assert_eq!(
            AmbientFlowActivity::Calm.effective_gravity(f32::INFINITY),
            -1.0
        );
    }

    #[test]
    fn default_tuning_is_vp_rhythm_82_7_bpm_settle_right_down() {
        let t = AmbientTuning::default();
        assert_eq!(t.bpm, 82.7);
        assert_eq!(t.gravity, -1.0);
        assert_eq!(t.dir_x, HorizontalFlow::Right);
        assert_eq!(t.dir_y, VerticalFlow::Down);
        assert!((t.beat_secs() - 0.7255).abs() < 1e-3);
        // 横帯: 8 拍で走り 4 拍休む
        let band = t.band_timing();
        assert!((band.sweep_secs - 5.804).abs() < 1e-2);
        assert!((band.rest_secs - 2.902).abs() < 1e-2);
        // 枝: 4 拍で走り 2 拍休む
        let branch = t.branch_timing();
        assert!((branch.sweep_secs - t.beat_secs() * 4.0).abs() < 1e-5);
        assert!((branch.rest_secs - t.beat_secs() * 2.0).abs() < 1e-5);
    }

    #[test]
    fn timings_follow_bpm_and_guard_broken_values() {
        let fast = AmbientTuning {
            bpm: 120.0,
            ..AmbientTuning::default()
        };
        assert!((fast.beat_secs() - 0.5).abs() < 1e-6);
        assert!((fast.band_timing().sweep_secs - 4.0).abs() < 1e-5);
        assert!((fast.band_timing().rest_secs - 2.0).abs() < 1e-5);
        // bpm が壊れていたら既定、範囲外は収める
        for bad in [f32::NAN, f32::INFINITY, 0.0, -10.0] {
            let t = AmbientTuning {
                bpm: bad,
                ..AmbientTuning::default()
            };
            assert!((t.beat_secs() - 60.0 / 82.7).abs() < 1e-5, "bpm={bad}");
        }
        let too_fast = AmbientTuning {
            bpm: 10_000.0,
            ..AmbientTuning::default()
        };
        assert!((too_fast.beat_secs() - 60.0 / 240.0).abs() < 1e-6);
        // 拍数が壊れていても通過は正、休止は 0 以上
        let broken = AmbientTuning {
            band_sweep_beats: f32::NAN,
            band_rest_beats: -4.0,
            branch_sweep_beats: 0.0,
            branch_rest_beats: f32::INFINITY,
            ..AmbientTuning::default()
        };
        assert!(broken.band_timing().sweep_secs > 0.0);
        assert_eq!(broken.band_timing().rest_secs, 0.0);
        assert!(broken.branch_timing().sweep_secs > 0.0);
        assert_eq!(broken.branch_timing().rest_secs, 0.0);
    }

    #[test]
    fn gravity_progress_is_monotonic_without_overshoot_across_the_whole_range() {
        for gi in -20..=20 {
            let g = gi as f32 / 20.0;
            assert_eq!(gravity_progress(0.0, g), 0.0, "g={g}");
            assert!((gravity_progress(1.0, g) - 1.0).abs() < 1e-6, "g={g}");
            let mut prev = 0.0_f32;
            for i in 0..=50 {
                let u = i as f32 / 50.0;
                let v = gravity_progress(u, g);
                assert!((0.0..=1.0 + 1e-6).contains(&v), "g={g} u={u} v={v}");
                assert!(v + 1e-6 >= prev, "monotonic g={g} u={u}");
                prev = v;
            }
        }
        // 0 は等速、-1 は粘性減速そのもの、+1 は加速 u^2.15
        assert!((gravity_progress(0.3, 0.0) - 0.3).abs() < 1e-6);
        assert!((gravity_progress(0.5, -1.0) - (1.0 - 0.5_f32.powf(2.15))).abs() < 1e-6);
        assert!((gravity_progress(0.5, 1.0) - 0.5_f32.powf(2.15)).abs() < 1e-6);
        // Settle は前半で先行し、引力は前半で遅れる（終端へ吸い込まれる）
        assert!(gravity_progress(0.5, -1.0) > 0.5);
        assert!(gravity_progress(0.5, 1.0) < 0.5);
        // 壊れた値でも落ちない: u の非有限は 1、重力の非有限は Settle
        assert_eq!(gravity_progress(f32::NAN, 0.0), 1.0);
        assert_eq!(gravity_progress(0.5, f32::NAN), gravity_progress(0.5, -1.0));
        assert_eq!(gravity_progress(-2.0, 0.5), 0.0);
        assert_eq!(gravity_progress(0.5, 5.0), gravity_progress(0.5, 1.0));
    }

    #[test]
    fn viscous_drag_is_monotonic_with_fixed_ends_and_slows_toward_the_end() {
        assert_eq!(viscous_drag(0.0), 0.0);
        assert!((viscous_drag(1.0) - 1.0).abs() < 1e-6);
        assert_eq!(viscous_drag(-1.0), 0.0);
        assert!((viscous_drag(2.0) - 1.0).abs() < 1e-6);
        let mut prev = -1.0_f32;
        let mut prev_step = f32::MAX;
        for i in 0..=20 {
            let u = i as f32 / 20.0;
            let v = viscous_drag(u);
            assert!(v >= prev, "monotonic at u={u}");
            if i > 0 {
                let step = v - prev;
                // 抵抗を受けて、進むほど 1 コマの進みが小さくなる
                assert!(step <= prev_step + 1e-6, "decelerating at u={u}");
                prev_step = step;
            }
            prev = v;
        }
        // 式は 1 - (1 - u)^2.15（= 重力 -1）
        assert!((viscous_drag(0.5) - (1.0 - 0.5_f32.powf(2.15))).abs() < 1e-6);
        assert_eq!(viscous_drag(0.37), gravity_progress(0.37, -1.0));
    }

    #[test]
    fn single_sweep_passes_once_then_rests_between_passes() {
        let timing = SweepTiming {
            sweep_secs: 1.0,
            rest_secs: 1.5,
        };
        // 通過中は 0 → 1 へ単調に進む（重力 -1 = 粘性減速）
        assert_eq!(rhythm_sweep_progress(0.0, timing, 0.0, -1.0), Some(0.0));
        let mid = rhythm_sweep_progress(0.5, timing, 0.0, -1.0).unwrap();
        assert!((mid - viscous_drag(0.5)).abs() < 1e-4);
        let mut prev = -1.0;
        for i in 0..10 {
            let p = rhythm_sweep_progress(f64::from(i) * 0.099, timing, 0.0, -1.0).unwrap();
            assert!(p > prev);
            prev = p;
        }
        // 通り抜けた後は休止（光は出ない）
        assert_eq!(rhythm_sweep_progress(1.0, timing, 0.0, -1.0), None);
        assert_eq!(rhythm_sweep_progress(2.4, timing, 0.0, -1.0), None);
        // 周期 2.5 秒でまた通る（1 回の周期に 1 本だけ）
        assert_eq!(rhythm_sweep_progress(2.5, timing, 0.0, -1.0), Some(0.0));
        // 重力 +1 では同じ時刻でも遅れて、終端へ加速する
        let pulled = rhythm_sweep_progress(0.5, timing, 0.0, 1.0).unwrap();
        assert!(pulled < 0.5 && pulled < mid);
        // 壊れた値でも落ちない
        assert!(rhythm_sweep_progress(f64::NAN, timing, 0.0, -1.0).is_none());
        assert!(rhythm_sweep_progress(0.1, timing, f32::NAN, -1.0).is_some());
        assert!(rhythm_sweep_progress(0.1, timing, 0.0, f32::NAN).is_some());
        let zero = SweepTiming {
            sweep_secs: 0.0,
            rest_secs: f32::NAN,
        };
        assert!(rhythm_sweep_progress(0.01, zero, 0.0, 0.0).is_some());
        let inf = SweepTiming {
            sweep_secs: f32::INFINITY,
            rest_secs: f32::INFINITY,
        };
        let _ = rhythm_sweep_progress(0.01, inf, 0.0, 0.0);
    }

    #[test]
    fn positive_delay_makes_the_child_pass_later_than_the_parent() {
        let timing = SweepTiming {
            sweep_secs: 1.0,
            rest_secs: 1.0,
        };
        // 親は t = 0 で通り始め、0.25 秒遅れの子はまだ休止の末尾
        assert_eq!(rhythm_sweep_progress(0.0, timing, 0.0, 0.0), Some(0.0));
        assert_eq!(rhythm_sweep_progress(0.0, timing, 0.25, 0.0), None);
        // 0.25 秒後に子が通り始める（親はもう 1/4 進んでいる）
        assert_eq!(rhythm_sweep_progress(0.25, timing, 0.25, 0.0), Some(0.0));
        let parent = rhythm_sweep_progress(0.25, timing, 0.0, 0.0).unwrap();
        assert!((parent - 0.25).abs() < 1e-6);
        // 同じ時刻なら、遅れている子のほうが手前
        let child = rhythm_sweep_progress(0.6, timing, 0.25, 0.0).unwrap();
        let parent = rhythm_sweep_progress(0.6, timing, 0.0, 0.0).unwrap();
        assert!(child < parent);
    }

    #[test]
    fn horizontal_flow_and_vertical_flow_parse_knob_values_with_safe_defaults() {
        assert_eq!(HorizontalFlow::default(), HorizontalFlow::Right);
        assert_eq!(VerticalFlow::default(), VerticalFlow::Down);
        assert_eq!(HorizontalFlow::from_knob("right"), HorizontalFlow::Right);
        assert_eq!(HorizontalFlow::from_knob("left"), HorizontalFlow::Left);
        assert_eq!(HorizontalFlow::from_knob("sideways"), HorizontalFlow::Right);
        assert_eq!(VerticalFlow::from_knob("down"), VerticalFlow::Down);
        assert_eq!(VerticalFlow::from_knob("up"), VerticalFlow::Up);
        assert_eq!(VerticalFlow::from_knob(""), VerticalFlow::Down);
    }

    fn ends(poly: &AmbientPolyline) -> ((f32, f32), (f32, f32)) {
        (
            *poly.points().first().expect("start"),
            *poly.points().last().expect("end"),
        )
    }

    #[test]
    fn oriented_horizontal_runs_left_to_right_by_default_and_flips_for_left() {
        let w = 120.0;
        let canonical = AmbientPolyline::horizontal(1.5, 0.0, w);
        let right = canonical.oriented(HorizontalFlow::Right, VerticalFlow::Down);
        assert_eq!(ends(&right), ((0.0, 1.5), (w, 1.5)));
        // 既定（右）では左端から右端へ x が増えていく（CURRENT 上縁も Composer 上縁と同じ向き）
        let mut prev_x = -1.0;
        for i in 0..=10 {
            let (x, _) = right.sample_at(w * i as f32 / 10.0).expect("sample");
            assert!(x > prev_x - 1e-6, "x increases at {i}");
            prev_x = x;
        }
        let left = canonical.oriented(HorizontalFlow::Left, VerticalFlow::Down);
        assert_eq!(ends(&left), ((w, 1.5), (0.0, 1.5)));
        assert!((left.total_len() - w).abs() < 1e-4);
        // 右→左で描いた線も、既定の向きに直すと左→右になる
        let rtl = AmbientPolyline::horizontal(1.5, w, 0.0);
        assert_eq!(
            ends(&rtl.oriented(HorizontalFlow::Right, VerticalFlow::Down)),
            ((0.0, 1.5), (w, 1.5))
        );
        // 縦の向きは水平線に影響しない
        assert_eq!(
            ends(&canonical.oriented(HorizontalFlow::Right, VerticalFlow::Up)),
            ((0.0, 1.5), (w, 1.5))
        );
    }

    #[test]
    fn oriented_vertical_runs_down_by_default_and_flips_for_up() {
        let v = AmbientPolyline::vertical(3.0, 0.0, 40.0);
        assert_eq!(
            ends(&v.oriented(HorizontalFlow::Right, VerticalFlow::Down)),
            ((3.0, 0.0), (3.0, 40.0))
        );
        assert_eq!(
            ends(&v.oriented(HorizontalFlow::Right, VerticalFlow::Up)),
            ((3.0, 40.0), (3.0, 0.0))
        );
        // 横の向きは垂直線に影響しない
        assert_eq!(
            ends(&v.oriented(HorizontalFlow::Left, VerticalFlow::Down)),
            ((3.0, 0.0), (3.0, 40.0))
        );
    }

    #[test]
    fn oriented_rounded_elbow_keeps_the_curve_and_follows_the_projected_direction() {
        // 幹から下って右へ折れる `╰─`（dx = 9, dy = 14）
        let elbow = AmbientPolyline::rounded_elbow(7.0, 0.0, 14.0, 16.0, 4.0);
        let (s, e) = ends(&elbow);
        let down_right = elbow.oriented(HorizontalFlow::Right, VerticalFlow::Down);
        assert_eq!(ends(&down_right), (s, e));
        // 上・左: 射影 -9 - 14 < 0 で反転（子 → 親へ流れる）
        let up_left = elbow.oriented(HorizontalFlow::Left, VerticalFlow::Up);
        assert_eq!(ends(&up_left), (e, s));
        assert!((up_left.total_len() - elbow.total_len()).abs() < 1e-3);
        assert_eq!(up_left.points().len(), elbow.points().len());
        // 上・右: 射影 9 - 14 < 0 で反転（縦の変位が勝つ）
        assert_eq!(
            ends(&elbow.oriented(HorizontalFlow::Right, VerticalFlow::Up)),
            (e, s)
        );
        // 下・左: 射影 -9 + 14 > 0 で反転しない
        assert_eq!(
            ends(&elbow.oriented(HorizontalFlow::Left, VerticalFlow::Down)),
            (s, e)
        );
        // 射影がちょうど 0 の L 字（dx = dy）は、縦が Up のときだけ反転する
        let square = AmbientPolyline::rounded_elbow(0.0, 0.0, 10.0, 10.0, 3.0);
        let (ss, se) = ends(&square);
        assert_eq!(
            ends(&square.oriented(HorizontalFlow::Left, VerticalFlow::Down)),
            (ss, se)
        );
        assert_eq!(
            ends(&square.oriented(HorizontalFlow::Right, VerticalFlow::Up)),
            (se, ss)
        );
        // 空の折れ線は空のまま
        let empty = AmbientPolyline::from_points(vec![]);
        assert!(
            empty
                .oriented(HorizontalFlow::Left, VerticalFlow::Up)
                .points()
                .is_empty()
        );
    }

    #[test]
    fn comet_has_eight_layers_with_a_bright_thin_core_and_long_fading_tail() {
        let layers = comet_layers(50.0, 100.0, 40.0);
        assert_eq!(layers.len(), 8);
        // すべて先頭で終わり、尾ほど長く・薄く・細い
        for w in layers.windows(2) {
            assert!(w[0].start <= w[1].start, "longer layers come first");
            assert!(w[0].alpha <= w[1].alpha, "tail is fainter than the head");
            assert!(w[0].width_scale <= w[1].width_scale + 1e-6);
        }
        assert!(layers.iter().all(|l| (l.end - 50.0).abs() < 1e-4));
        // 一番長い層は尾の長さ、一番短い層は先端コア（2〜4px）
        assert!((layers[0].start - 10.0).abs() < 1e-4);
        let core = layers.last().unwrap();
        assert!((2.0..=4.0).contains(&(core.end - core.start)));
        assert!(core.alpha > layers[0].alpha * 3.0);
    }

    #[test]
    fn short_branch_tails_keep_the_core_shortest_so_it_fades_first() {
        // ツリーの枝は短い（尾 6px 程度）。核が尾を占めたり、薄い層より後まで残ったりしない
        for tail in [6.0_f32, 17.0, 24.0] {
            let layers = comet_layers(50.0, 100.0, tail);
            assert_eq!(layers.len(), 8, "tail={tail}");
            for w in layers.windows(2) {
                assert!(w[0].start <= w[1].start, "tail={tail}: longer layers first");
                assert!(w[0].alpha <= w[1].alpha, "tail={tail}: longer is fainter");
            }
            let core = layers.last().unwrap();
            assert!(core.end - core.start <= tail * 0.1 + 1e-4, "tail={tail}");
            // 先頭が少し抜けたら、最初に消えるのは核
            let passed = comet_layers(100.0 + (core.end - core.start) + 0.2, 100.0, tail);
            assert!(passed.iter().all(|l| l.alpha < COMET_CORE.1), "tail={tail}");
        }
    }

    #[test]
    fn comet_tail_lingers_after_the_head_passes_the_end_and_fades_out() {
        let total = 100.0;
        let tail = 40.0;
        // 入り始めは始点でクランプされる
        let entering = comet_layers(5.0, total, tail);
        assert!(entering.iter().all(|l| l.start >= 0.0));

        // 先頭が終端を越えても、尾は終端まで残る
        let passed = comet_layers(total + 10.0, total, tail);
        assert!(!passed.is_empty());
        assert!(passed.iter().all(|l| (l.end - total).abs() < 1e-4));
        // 明るい先端の層から先に消え、残る尾ほど薄い（すーっと消える）
        let peak = |ls: &[CometLayer]| ls.iter().map(|l| l.alpha).fold(0.0_f32, f32::max);
        let later = comet_layers(total + 30.0, total, tail);
        assert!(later.len() < passed.len());
        assert!(peak(&later) < peak(&passed));
        // 尾まで抜け切ったら何も残らない
        assert!(comet_layers(total + tail, total, tail).is_empty());
        assert!(comet_layers(total + tail + 5.0, total, tail).is_empty());
    }

    #[test]
    fn single_sweep_stays_smooth_after_running_for_a_month() {
        let timing = SweepTiming {
            sweep_secs: 1.0,
            rest_secs: 1.5,
        };
        // 30 日ちょうど（周期 2.5 秒の整数倍）から、1 コマ（16ms）ずつ進める
        let base = 30.0 * 24.0 * 3600.0;
        let mut prev = -1.0_f32;
        for frame in 0..60 {
            let t = base + f64::from(frame) * 0.016;
            let p = rhythm_sweep_progress(t, timing, 0.0, -1.0).expect("in sweep");
            // f32 の経過秒だとこの時刻では 0.25 秒刻みになり、同じ値が何コマも続く
            assert!(p > prev, "frame {frame}: progress must advance every frame");
            prev = p;
        }
    }
}
