//! アンビエントパスの粒子ストリーム描画（`gpui::canvas` + `gpui::PathBuilder::stroke`）。
//!
//! 硬い実線の区切り線やツリー罫線の代わりに、ほとんど見えないガイドパスを敷き、
//! その上を細長い光の粒（wisp）が流れる。共通運命（Gestalt common-fate）で構造・階層・稼働を
//! 感じ取れるようにし、画面は散らかさない。流すのは稼働中（`Active`）だけで、待機中は静止させる。

use std::f32::consts::PI;
use std::sync::LazyLock;
use std::time::Instant;

use creo_ui_gpui::logical_px;
use gpui::{
    AnyElement, Bounds, IntoElement, LineCap, Path, PathBuilder, PathStyle, Pixels, Point, Rgba,
    StrokeOptions, Styled, Window, canvas, point, px,
};

static AMBIENT_EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

/// プロセス起動からの単調増加秒。再描画をまたいでも粒子の位相が途切れない。
/// （部品ごとのタイマーで流れがリセットされないようにする）
#[inline]
pub(crate) fn ambient_elapsed_secs() -> f32 {
    AMBIENT_EPOCH.elapsed().as_secs_f32()
}

/// `EditorMetrics`（Live Editor の `vp-ambient` ノード）から取るチューニング値。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct AmbientTuning {
    pub(crate) speed_mult: f32,
    pub(crate) particle_opacity: f32,
    pub(crate) track_opacity: f32,
    pub(crate) reduced_motion: bool,
}

impl Default for AmbientTuning {
    fn default() -> Self {
        Self {
            speed_mult: 1.0,
            particle_opacity: 0.52,
            track_opacity: 0.06,
            reduced_motion: false,
        }
    }
}

impl AmbientTuning {
    /// Live Editor の `vp-ambient` ノブ（[`EditorMetrics`]）と reduced motion 設定から組み立てる。
    ///
    /// [`EditorMetrics`]: super::editor_host::EditorMetrics
    #[must_use]
    pub(crate) fn from_metrics(
        metrics: &super::editor_host::EditorMetrics,
        reduced_motion: bool,
    ) -> Self {
        Self {
            speed_mult: metrics.ambient_particle_speed,
            particle_opacity: metrics.ambient_particle_opacity,
            track_opacity: metrics.ambient_track_opacity,
            reduced_motion,
        }
    }
}

/// アンビエントパスの流れの強さ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AmbientFlowActivity {
    /// 待機中（idle lane / 待機中の composer）。粒は静止して構造だけを見せる。
    Calm,
    /// 選択中の枝。粒は静止させ、少し明るく見せる。
    Focused,
    /// 稼働中の agent / 応答のストリーミング。粒が流れる（このときだけフレームを要求する）。
    Active,
}

impl AmbientFlowActivity {
    /// 粒の流れる速さ。流れるのは `Active` だけ。
    ///
    /// 流れを描き続けるには毎フレーム `request_animation_frame` が要り、GPUI ではそれが root view
    /// （`VpShell`）全体の再描画になる。待機中まで流すと、何もしていない間もアプリ全体が
    /// 60〜120Hz で描き直され続けるので、動き = 稼働の合図に絞る。
    #[inline]
    pub(crate) fn base_speed_px_per_sec(self) -> f32 {
        match self {
            Self::Calm | Self::Focused => 0.0,
            Self::Active => 46.0,
        }
    }

    /// この流れのために次のフレームを要求するか（`Active` かつ reduced motion でない）。
    #[inline]
    pub(crate) fn animates(self, tuning: AmbientTuning) -> bool {
        !tuning.reduced_motion && self.base_speed_px_per_sec() > 0.0
    }

    #[inline]
    pub(crate) fn opacity_factor(self) -> f32 {
        match self {
            Self::Calm => 0.72,
            Self::Focused => 0.95,
            Self::Active => 1.15,
        }
    }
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

    /// 画面座標の円弧（`0°` = 右 / +X、`90°` = 下 / +Y、時計回りが正）。
    #[must_use]
    pub(crate) fn arc_degrees(
        cx: f32,
        cy: f32,
        radius: f32,
        start_deg: f32,
        sweep_deg: f32,
        steps: usize,
    ) -> Self {
        if radius <= 0.0 || sweep_deg.abs() <= 0.05 {
            return Self::from_points(Vec::new());
        }
        let n = steps.max(2);
        let mut pts = Vec::with_capacity(n + 1);
        for i in 0..=n {
            let t = i as f32 / n as f32;
            let rad = (start_deg + sweep_deg * t).to_radians();
            pts.push((cx + radius * rad.cos(), cy + radius * rad.sin()));
        }
        Self::from_points(pts)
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
    /// 途中の折れ点を残すので、粒は角丸や円弧に沿って曲がる。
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

/// `0` と `total_len` の近くで弱める包絡線。粒が端で溶けるように現れ・消える。
#[inline]
pub(crate) fn endpoint_envelope(head_s: f32, total_len: f32, fade_zone: f32) -> f32 {
    if total_len <= 1e-3 || fade_zone <= 1e-3 {
        return 1.0;
    }
    let f = fade_zone.min(total_len * 0.45);
    let enter = (head_s / f).clamp(0.0, 1.0);
    let exit = ((total_len - head_s) / f).clamp(0.0, 1.0);
    enter.min(exit)
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct StreamPaintSpec {
    pub(crate) track_color: Rgba,
    pub(crate) particle_color: Rgba,
    pub(crate) track_width_px: f32,
    pub(crate) particle_width_px: f32,
    pub(crate) spacing_px: f32,
    pub(crate) wisp_len_px: f32,
    pub(crate) phase_seed: f32,
    pub(crate) activity: AmbientFlowActivity,
    pub(crate) tuning: AmbientTuning,
}

#[inline]
fn with_alpha(mut c: Rgba, alpha: f32) -> Rgba {
    c.a = (c.a * alpha).clamp(0.0, 1.0);
    c
}

/// ほとんど見えないガイドの線と、`poly` に沿った細い光の粒を描く。
pub(crate) fn paint_ambient_stream(
    window: &mut Window,
    origin: Point<Pixels>,
    poly: &AmbientPolyline,
    spec: StreamPaintSpec,
    elapsed_secs: f32,
) {
    let total = poly.total_len();
    if total < 2.0 {
        return;
    }

    // Layer 0: Near-invisible base guide path ("ラインも見えない系" — subtle whisper of the path)
    let track_alpha = spec.tuning.track_opacity.clamp(0.0, 0.5);
    if track_alpha > 0.004
        && let Some(track_path) =
            build_round_stroke_path(origin, poly.points(), spec.track_width_px)
    {
        window.paint_path(track_path, with_alpha(spec.track_color, track_alpha));
    }

    // Layer 1..4: Tapered elongated wisps ("球よりは見える、パスに沿ってうっすら流れている")
    let wisp_len = spec.wisp_len_px.clamp(4.0, (total * 0.72).max(4.5));
    let spacing = spec.spacing_px.max(wisp_len * 1.45).max(12.0);
    let cycle_span = ((total + wisp_len) / spacing).ceil().max(1.0) * spacing;
    let count = (cycle_span / spacing).round().max(1.0) as usize;

    let speed = if !spec.activity.animates(spec.tuning) {
        0.0
    } else {
        spec.activity.base_speed_px_per_sec() * spec.tuning.speed_mult.max(0.05)
    };
    let travel = (elapsed_secs * speed + spec.phase_seed * spacing).rem_euclid(cycle_span);
    let peak_opacity =
        (spec.tuning.particle_opacity * spec.activity.opacity_factor()).clamp(0.0, 1.0);
    if peak_opacity <= 0.005 {
        return;
    }

    // 柔らかい尾から、先頭の細く明るい芯まで 4 段で細らせる
    const LAYERS: [(f32, f32, f32); 4] = [
        // (wisp 長に対する割合, alpha の重み, 幅の倍率)
        (1.00, 0.14, 0.85),
        (0.64, 0.22, 0.95),
        (0.34, 0.30, 1.05),
        (0.14, 0.36, 1.18),
    ];

    let fade_zone = (wisp_len * 0.55).clamp(3.0, 14.0);

    for idx in 0..count {
        let head = (travel + idx as f32 * spacing).rem_euclid(cycle_span);
        if head <= 0.2 || head - wisp_len >= total {
            continue;
        }
        let visible_mid = (head.min(total) + (head - wisp_len).max(0.0)) * 0.5;
        let env = endpoint_envelope(visible_mid, total, fade_zone);
        if env <= 0.02 {
            continue;
        }

        for &(len_frac, weight, width_scale) in &LAYERS {
            let seg_start = (head - wisp_len * len_frac).max(0.0);
            let seg_end = head.min(total);
            let sub = poly.extract_subpath(seg_start, seg_end);
            if let Some(path) =
                build_round_stroke_path(origin, &sub, spec.particle_width_px * width_scale)
            {
                let alpha = (peak_opacity * weight * env).clamp(0.0, 0.95);
                if alpha > 0.004 {
                    window.paint_path(path, with_alpha(spec.particle_color, alpha));
                }
            }
        }
    }
}

/// Composer の Engine Control Strip の上端に敷く、水平のアンビエント粒子ライン
/// （CSS の硬い border の代わり）。
pub(crate) fn render_ambient_horizontal_stream(
    height_px: f32,
    track_color: Rgba,
    particle_color: Rgba,
    activity: AmbientFlowActivity,
    tuning: AmbientTuning,
) -> AnyElement {
    canvas(
        |bounds, _window, _cx| bounds,
        move |bounds: Bounds<Pixels>, _, window, _cx| {
            let w = (bounds.size.width.as_f32()).max(0.0);
            let h = (bounds.size.height.as_f32()).max(1.0);
            if w < 8.0 {
                return;
            }
            if activity.animates(tuning) {
                window.request_animation_frame();
            }
            let y = h * 0.5;
            let poly = AmbientPolyline::horizontal(y, 2.0, (w - 2.0).max(4.0));
            paint_ambient_stream(
                window,
                bounds.origin,
                &poly,
                StreamPaintSpec {
                    track_color,
                    particle_color,
                    track_width_px: 1.0,
                    particle_width_px: 1.45,
                    spacing_px: 96.0,
                    wisp_len_px: 34.0,
                    phase_seed: 0.17,
                    activity,
                    tuning,
                },
                ambient_elapsed_secs(),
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
/// 稼働中は、塗られた弧に沿って光の粒が巡る。
pub(crate) fn render_context_speedometer_gauge(
    pct: u8,
    size_px: f32,
    track_color: Rgba,
    progress_color: Rgba,
    activity: AmbientFlowActivity,
    tuning: AmbientTuning,
) -> AnyElement {
    let geom = compute_speedometer_arc(pct);
    canvas(
        |bounds, _window, _cx| bounds,
        move |bounds: Bounds<Pixels>, _, window, _cx| {
            let side = bounds.size.width.as_f32().min(bounds.size.height.as_f32());
            if side < 8.0 {
                return;
            }
            if activity.animates(tuning) && geom.clamped_pct > 0 {
                window.request_animation_frame();
            }

            let stroke_w = 1.85_f32;
            let radius = (side * 0.5 - stroke_w - 0.6).max(3.0);
            let local_cx = bounds.size.width.as_f32() * 0.5;
            let local_cy = bounds.size.height.as_f32() * 0.5 + 0.5;
            let center = point(
                bounds.origin.x + px(local_cx),
                bounds.origin.y + px(local_cy),
            );

            // 1 層目: 下部の欠けた 270° の背景リング（控えめ）
            let track_alpha = (tuning.track_opacity * 2.4).clamp(0.10, 0.28);
            if let Some(track_path) = build_speedometer_arc_stroke(
                center,
                radius,
                geom.start_deg,
                geom.full_sweep_deg,
                stroke_w,
            ) {
                window.paint_path(track_path, with_alpha(track_color, track_alpha));
            }

            // 2 層目: 使用率ぶんの弧（0%..=pct%）+ 弧に沿って流れる粒
            if geom.progress_sweep_deg > 0.5 {
                if let Some(prog_path) = build_speedometer_arc_stroke(
                    center,
                    radius,
                    geom.start_deg,
                    geom.progress_sweep_deg,
                    stroke_w,
                ) {
                    window.paint_path(prog_path, with_alpha(progress_color, 0.48));
                }

                // 塗られた弧に沿って、現在値へ向かって巡る光の芯
                let arc_poly = AmbientPolyline::arc_degrees(
                    local_cx,
                    local_cy,
                    radius,
                    geom.start_deg,
                    geom.progress_sweep_deg,
                    32,
                );
                if arc_poly.total_len() >= 3.5 {
                    paint_ambient_stream(
                        window,
                        bounds.origin,
                        &arc_poly,
                        StreamPaintSpec {
                            track_color: Rgba {
                                r: 0.0,
                                g: 0.0,
                                b: 0.0,
                                a: 0.0,
                            },
                            particle_color: progress_color,
                            track_width_px: 0.0,
                            particle_width_px: stroke_w * 1.05,
                            spacing_px: (arc_poly.total_len() * 0.95).max(14.0),
                            wisp_len_px: (arc_poly.total_len() * 0.42).clamp(4.0, 14.0),
                            phase_seed: 0.35,
                            activity,
                            tuning: AmbientTuning {
                                track_opacity: 0.0,
                                particle_opacity: (tuning.particle_opacity * 1.25)
                                    .clamp(0.25, 0.95),
                                ..tuning
                            },
                        },
                        ambient_elapsed_secs(),
                    );
                }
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
    fn only_active_streams_animate_and_reduced_motion_stops_everything() {
        let t = AmbientTuning::default();
        assert!(AmbientFlowActivity::Active.animates(t));
        assert!(!AmbientFlowActivity::Focused.animates(t));
        assert!(!AmbientFlowActivity::Calm.animates(t));
        let reduced = AmbientTuning {
            reduced_motion: true,
            ..t
        };
        assert!(!AmbientFlowActivity::Active.animates(reduced));
    }

    #[test]
    fn endpoint_envelope_fades_cleanly_at_path_boundaries() {
        assert_eq!(endpoint_envelope(0.0, 100.0, 10.0), 0.0);
        assert!((endpoint_envelope(5.0, 100.0, 10.0) - 0.5).abs() < 1e-4);
        assert_eq!(endpoint_envelope(50.0, 100.0, 10.0), 1.0);
        assert!((endpoint_envelope(95.0, 100.0, 10.0) - 0.5).abs() < 1e-4);
        assert_eq!(endpoint_envelope(100.0, 100.0, 10.0), 0.0);
    }
}
