//! Ambient Path Particle Stream renderer (`gpui::canvas` + `gpui::PathBuilder::stroke`).
//!
//! Replaces hard solid divider borders and tree rule lines with near-invisible guide paths
//! along which subtle, elongated light wisps flow continuously — letting human perception
//! (Gestalt common-fate) sense structure, hierarchy, and live activity without visual clutter.

use std::f32::consts::PI;
use std::sync::LazyLock;
use std::time::Instant;

use creo_ui_gpui::logical_px;
use gpui::{
    AnyElement, Bounds, IntoElement, LineCap, Path, PathBuilder, PathStyle, Pixels, Point, Rgba,
    StrokeOptions, Styled, Window, canvas, point, px,
};

static AMBIENT_EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Monotonic elapsed seconds since process start so particle phases remain continuous across
/// GPUI re-renders without per-component timers resetting the stream.
#[inline]
pub(crate) fn ambient_elapsed_secs() -> f32 {
    AMBIENT_EPOCH.elapsed().as_secs_f32()
}

/// Tuning knobs sampled from `EditorMetrics` (`vp-ambient` Live Editor node).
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

/// Activity intensity of an ambient path stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AmbientFlowActivity {
    /// Calm, breathing background drift (idle lane / idle composer).
    Calm,
    /// Focused / active selection branch.
    Focused,
    /// Live agent execution / streaming response (faster cadence, slightly brighter core).
    Active,
}

impl AmbientFlowActivity {
    #[inline]
    pub(crate) fn base_speed_px_per_sec(self) -> f32 {
        match self {
            Self::Calm => 18.0,
            Self::Focused => 26.0,
            Self::Active => 46.0,
        }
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

/// Arc-length parameterized 2D polyline in logical pixels.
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

    /// Rounded L-elbow path (`╰─`) from `(trunk_x, y_start)` down to `branch_y` and right to `end_x`.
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

        // Quarter circle from PI (left: trunk_x, cy) counter-clockwise to PI/2 (bottom: cx, branch_y)
        // in screen coordinates (+Y down): x = cx + r*cos(theta), y = cy + r*sin(theta),
        // theta from PI down to PI/2.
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

    /// Circular arc in screen coordinates (`0°` = right/+X, `90°` = down/+Y, clockwise positive).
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

    /// Interpolate exact `(x, y)` at arc-length `s` (`0.0 ..= total_len`).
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

    /// Extract the continuous sub-polyline spanning `[s_start, s_end]` along the curve.
    /// Preserves all intermediate bend vertices so wisps curve naturally around rounded corners and arcs.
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

/// Build a round-capped GPUI [`Path`] from logical `(x, y)` coordinates offset by `origin`.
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

/// Soft envelope near `0` and `total_len` so wisps dissolve smoothly into/out of endpoints.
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

/// Paint an almost-invisible guide track plus subtle tapered light wisps flowing along `poly`.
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

    let speed = if spec.tuning.reduced_motion {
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

    // 4-step layered taper from soft tail to subtle luminous leading filament
    const LAYERS: [(f32, f32, f32); 4] = [
        // (fraction_of_wisp_len, alpha_weight, width_scale)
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

/// Render an ambient horizontal particle-stream divider (no hard CSS border!) for the Composer
/// Engine Control Strip.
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
            if !tuning.reduced_motion {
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

/// Geometry parameters for a Context usage open-ring speedometer (`270°` bottom-open donut).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SpeedometerArcGeometry {
    /// Start angle in screen degrees (`135°` = bottom-left, leaving a `90°` gap at the bottom).
    pub(crate) start_deg: f32,
    /// Full track clockwise sweep (`270°` to `45°` bottom-right).
    pub(crate) full_sweep_deg: f32,
    /// Clamped percentage `0..=100`.
    pub(crate) clamped_pct: u8,
    /// Active clockwise progress sweep (`0.0 ..= 270.0`).
    pub(crate) progress_sweep_deg: f32,
}

/// Compute open-ring speedometer angles (`135°` start, `270°` max sweep, bottom `90°` open).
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

/// Build an exact circular arc stroke [`Path`] via `PathBuilder::stroke` + `arc_to` (2-layer donut gauge).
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

    // Split sweeps > 175° into two `arc_to` segments so `lyon_path` SVG arc parameterization is
    // numerically rock-solid across the 180° boundary and up to 270°.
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

/// Render a 2-layer bottom-open donut Context speedometer (`gpui::canvas` + `PathBuilder::stroke`)
/// with subtle ambient particle wisps circulating along the filled arc segment.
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
            if !tuning.reduced_motion && geom.clamped_pct > 0 {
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

            // Layer 1: Full 270° bottom-open track arc (subtle background ring)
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

            // Layer 2: Active progress arc (0%..=pct%) + flowing particle wisp along the filled arc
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

                // Flowing luminous filament orbiting along the filled arc toward the current reading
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

        // Extracting a wisp across the bend includes intermediate corner vertices (not a straight chord).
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

        // Full 270° track builds cleanly.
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

        // 1%, 50%, 67% (180° boundary), 100%, and >100% clamp all build valid GPUI stroke paths.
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
    fn endpoint_envelope_fades_cleanly_at_path_boundaries() {
        assert_eq!(endpoint_envelope(0.0, 100.0, 10.0), 0.0);
        assert!((endpoint_envelope(5.0, 100.0, 10.0) - 0.5).abs() < 1e-4);
        assert_eq!(endpoint_envelope(50.0, 100.0, 10.0), 1.0);
        assert!((endpoint_envelope(95.0, 100.0, 10.0) - 0.5).abs() < 1e-4);
        assert_eq!(endpoint_envelope(100.0, 100.0, 10.0), 0.0);
    }
}
