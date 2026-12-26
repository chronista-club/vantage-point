//! Live Editor Link (`vp-app#0`) integration via `creo_ui_gpui::CreoEditorHost`.
//!
//! Exposes key shell layout & density knobs to `creo-inspector` and ROTO-CONTROL
//! over the daemon's `/link` WebSocket surface (`vp_paths::default_daemon_port()`).

use creo_ui_gpui::{
    ControlColor, ControlDef, ControlSemanticColor, ControlSpec, CreoAppEditorExt, CreoEditorHost,
    CreoTheme, EditorFieldSpec, EditorLinkConfig, EditorMode, EditorTreeNode, tokens,
};
use gpui::{AppContext, Context, Entity};

use super::ambient_path::{HorizontalFlow, VerticalFlow};

pub const VP_EDITOR_APP_NAME: &str = "Vantage Point";
pub const VP_EDITOR_SURFACE_ID: &str = "vp-app#0";
pub const VP_APP_DECK_STEM: &str = "vp-app";
pub const VP_APP_DECK_KDL: &str = include_str!("../../decks/vp-app.kdl");
pub const VP_APP_DECK_LUAU: &str = include_str!("../../decks/vp-app.luau");

pub const FIELD_LRAIL_WIDTH: &str = "shell.lrail.width";
pub const FIELD_SIDEBAR_WIDTH: &str = "shell.sidebar.width";
pub const FIELD_RRAIL_DRAWER_WIDTH: &str = "shell.rrail.drawer_width";
pub const FIELD_RRAIL_WIDTH: &str = "shell.rrail.width";
pub const FIELD_STATUS_HEIGHT: &str = "status.height";
pub const FIELD_SIDEBAR_PADDING: &str = "sidebar.card.padding";
pub const FIELD_SIDEBAR_GAP: &str = "sidebar.list.gap";
pub const FIELD_SIDEBAR_REPO_ICON_SIZE: &str = "sidebar.repo_icon.size";
pub const FIELD_LRAIL_ICON_SIZE: &str = "lrail.icon.size";
pub const FIELD_SHOW_NOW_LINE: &str = "sidebar.show.now_line";
pub const FIELD_SHOW_BRANCH_META: &str = "sidebar.show.branch_meta";
pub const FIELD_TERMINAL_FONT_SIZE: &str = "terminal.font_size";
pub const FIELD_CHAT_FONT_SIZE: &str = "chat.font_size";
pub const FIELD_CHAT_STATUS_MAX_CHARS: &str = "chat.status.max_chars";
pub const FIELD_CHAT_ACTIVITY_MAX_CHARS: &str = "chat.activity.max_chars";
pub const FIELD_RHYTHM_BPM: &str = "rhythm.bpm";
pub const FIELD_RHYTHM_BAND_SWEEP_BEATS: &str = "rhythm.band.sweep_beats";
pub const FIELD_RHYTHM_BAND_REST_BEATS: &str = "rhythm.band.rest_beats";
pub const FIELD_RHYTHM_BRANCH_SWEEP_BEATS: &str = "rhythm.branch.sweep_beats";
pub const FIELD_RHYTHM_BRANCH_REST_BEATS: &str = "rhythm.branch.rest_beats";
pub const FIELD_RHYTHM_GRAVITY: &str = "rhythm.gravity";
pub const FIELD_RHYTHM_DIRECTION_X: &str = "rhythm.direction.x";
pub const FIELD_RHYTHM_DIRECTION_Y: &str = "rhythm.direction.y";
pub const FIELD_AMBIENT_SWEEP_OPACITY: &str = "ambient.sweep.opacity";
pub const FIELD_AMBIENT_GUIDE_OPACITY: &str = "ambient.guide.opacity";
pub const FIELD_UI_BUTTON_THICKNESS: &str = "ui.button.thickness";
pub const FIELD_APP_VERSION: &str = "app.version";

pub const DEFAULT_LRAIL_WIDTH_PX: f32 = 48.0;
pub const DEFAULT_SIDEBAR_WIDTH_PX: f32 = 304.0;
pub const DEFAULT_RRAIL_DRAWER_WIDTH_PX: f32 = 412.0;
pub const DEFAULT_RRAIL_WIDTH_PX: f32 = super::rrail::RRAIL_WIDTH_PX;
pub const DEFAULT_STATUS_HEIGHT_PX: f32 = 38.0;
pub const DEFAULT_LRAIL_ICON_SIZE_PX: f32 = 20.0;
pub const DEFAULT_SIDEBAR_GAP_PX: f32 = 6.0;
pub const DEFAULT_SIDEBAR_REPO_ICON_SIZE_PX: f32 = 26.0;
pub const DEFAULT_TERMINAL_FONT_SIZE_PX: f32 = crate::terminal::view::DEFAULT_TERMINAL_FONT_SIZE_PX;
pub const DEFAULT_CHAT_FONT_SIZE_PX: f32 = tokens::TYPOGRAPHY_SIZE_M;
pub const DEFAULT_CHAT_STATUS_MAX_CHARS: usize = 64;
pub const DEFAULT_CHAT_ACTIVITY_MAX_CHARS: usize = 112;
pub const DEFAULT_RHYTHM_BPM: f32 = 82.7;
pub const DEFAULT_RHYTHM_BAND_SWEEP_BEATS: f32 = 8.0;
pub const DEFAULT_RHYTHM_BAND_REST_BEATS: f32 = 4.0;
pub const DEFAULT_RHYTHM_BRANCH_SWEEP_BEATS: f32 = 4.0;
pub const DEFAULT_RHYTHM_BRANCH_REST_BEATS: f32 = 2.0;
pub const DEFAULT_RHYTHM_GRAVITY: f32 = -1.0;
pub const DEFAULT_AMBIENT_SWEEP_OPACITY: f32 = 0.83;
pub const DEFAULT_AMBIENT_GUIDE_OPACITY: f32 = 0.68;
pub const DEFAULT_UI_BUTTON_THICKNESS: f32 = 3.0;

pub const LRAIL_WIDTH_MIN: f64 = 40.0;
pub const LRAIL_WIDTH_MAX: f64 = 96.0;
pub const SIDEBAR_WIDTH_MIN: f64 = 200.0;
pub const SIDEBAR_WIDTH_MAX: f64 = 520.0;
pub const SIDEBAR_REPO_ICON_SIZE_MIN: f64 = 14.0;
pub const SIDEBAR_REPO_ICON_SIZE_MAX: f64 = 36.0;
pub const RRAIL_DRAWER_WIDTH_MIN: f64 = 320.0;
pub const RRAIL_DRAWER_WIDTH_MAX: f64 = 560.0;
pub const RRAIL_DRAWER_WIDTH_STEP: f64 = 4.0;
pub const RRAIL_WIDTH_MIN: f64 = 28.0;
pub const RRAIL_WIDTH_MAX: f64 = 72.0;
pub const STATUS_HEIGHT_MIN: f64 = 28.0;

/// Snap an R-Peek drawer width onto the `FIELD_RRAIL_DRAWER_WIDTH` 4px step grid
/// within `[RRAIL_DRAWER_WIDTH_MIN, RRAIL_DRAWER_WIDTH_MAX]`, matching
/// `EditorHostCore::set_value` coercion so drag resize, `editor_host`, and `session.json`
/// never drift out of sync.
#[must_use]
pub fn snap_rrail_drawer_width(raw: f32) -> f32 {
    if !raw.is_finite() {
        return DEFAULT_RRAIL_DRAWER_WIDTH_PX;
    }
    let clamped = f64::from(raw).clamp(RRAIL_DRAWER_WIDTH_MIN, RRAIL_DRAWER_WIDTH_MAX);
    let steps = ((clamped - RRAIL_DRAWER_WIDTH_MIN) / RRAIL_DRAWER_WIDTH_STEP).round();
    (RRAIL_DRAWER_WIDTH_MIN + steps * RRAIL_DRAWER_WIDTH_STEP)
        .clamp(RRAIL_DRAWER_WIDTH_MIN, RRAIL_DRAWER_WIDTH_MAX) as f32
}
pub const STATUS_HEIGHT_MAX: f64 = 56.0;
pub const TERMINAL_FONT_SIZE_MIN: f64 = crate::terminal::view::TERMINAL_FONT_SIZE_MIN;
pub const TERMINAL_FONT_SIZE_MAX: f64 = crate::terminal::view::TERMINAL_FONT_SIZE_MAX;
pub const CHAT_FONT_SIZE_MIN: f64 = 11.0;
pub const CHAT_FONT_SIZE_MAX: f64 = 22.0;
pub const CHAT_MAX_CHARS_MIN: f64 = 16.0;
pub const CHAT_MAX_CHARS_MAX: f64 = 240.0;
pub const RHYTHM_BPM_MIN: f64 = 30.0;
pub const RHYTHM_BPM_MAX: f64 = 240.0;
pub const RHYTHM_SWEEP_BEATS_MIN: f64 = 0.5;
pub const RHYTHM_REST_BEATS_MIN: f64 = 0.0;
pub const RHYTHM_BEATS_MAX: f64 = 32.0;
pub const RHYTHM_GRAVITY_MIN: f64 = -1.0;
pub const RHYTHM_GRAVITY_MAX: f64 = 1.0;
pub const AMBIENT_SWEEP_OPACITY_MIN: f64 = 0.05;
pub const AMBIENT_SWEEP_OPACITY_MAX: f64 = 1.0;
pub const AMBIENT_GUIDE_OPACITY_MIN: f64 = 0.0;
pub const AMBIENT_GUIDE_OPACITY_MAX: f64 = 1.0;
pub const UI_BUTTON_THICKNESS_MIN: f64 = 1.0;
pub const UI_BUTTON_THICKNESS_MAX: f64 = 16.0;

/// Live layout & display values sampled from [`CreoEditorHost`] during `VpShell::render`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct EditorMetrics {
    pub(crate) lrail_width: f32,
    pub(crate) sidebar_width: f32,
    pub(crate) rrail_drawer_width: f32,
    pub(crate) rrail_width: f32,
    pub(crate) status_height: f32,
    pub(crate) card_padding: f32,
    pub(crate) list_gap: f32,
    pub(crate) repo_icon_size: f32,
    pub(crate) lrail_icon_size: f32,
    pub(crate) show_now_line: bool,
    pub(crate) show_branch_meta: bool,
    pub(crate) terminal_font_size: f32,
    pub(crate) chat_font_size: f32,
    pub(crate) chat_status_max_chars: usize,
    pub(crate) chat_activity_max_chars: usize,
    pub(crate) rhythm_bpm: f32,
    pub(crate) rhythm_band_sweep_beats: f32,
    pub(crate) rhythm_band_rest_beats: f32,
    pub(crate) rhythm_branch_sweep_beats: f32,
    pub(crate) rhythm_branch_rest_beats: f32,
    pub(crate) rhythm_gravity: f32,
    pub(crate) rhythm_dir_x: HorizontalFlow,
    pub(crate) rhythm_dir_y: VerticalFlow,
    pub(crate) ambient_sweep_opacity: f32,
    pub(crate) ambient_guide_opacity: f32,
    pub(crate) ui_button_thickness: f32,
}

impl Default for EditorMetrics {
    fn default() -> Self {
        Self {
            lrail_width: DEFAULT_LRAIL_WIDTH_PX,
            sidebar_width: DEFAULT_SIDEBAR_WIDTH_PX,
            rrail_drawer_width: DEFAULT_RRAIL_DRAWER_WIDTH_PX,
            rrail_width: DEFAULT_RRAIL_WIDTH_PX,
            status_height: DEFAULT_STATUS_HEIGHT_PX,
            card_padding: tokens::SPACING_S,
            list_gap: DEFAULT_SIDEBAR_GAP_PX,
            repo_icon_size: DEFAULT_SIDEBAR_REPO_ICON_SIZE_PX,
            lrail_icon_size: DEFAULT_LRAIL_ICON_SIZE_PX,
            show_now_line: true,
            show_branch_meta: true,
            terminal_font_size: DEFAULT_TERMINAL_FONT_SIZE_PX,
            chat_font_size: DEFAULT_CHAT_FONT_SIZE_PX,
            chat_status_max_chars: DEFAULT_CHAT_STATUS_MAX_CHARS,
            chat_activity_max_chars: DEFAULT_CHAT_ACTIVITY_MAX_CHARS,
            rhythm_bpm: DEFAULT_RHYTHM_BPM,
            rhythm_band_sweep_beats: DEFAULT_RHYTHM_BAND_SWEEP_BEATS,
            rhythm_band_rest_beats: DEFAULT_RHYTHM_BAND_REST_BEATS,
            rhythm_branch_sweep_beats: DEFAULT_RHYTHM_BRANCH_SWEEP_BEATS,
            rhythm_branch_rest_beats: DEFAULT_RHYTHM_BRANCH_REST_BEATS,
            rhythm_gravity: DEFAULT_RHYTHM_GRAVITY,
            rhythm_dir_x: HorizontalFlow::Right,
            rhythm_dir_y: VerticalFlow::Down,
            ambient_sweep_opacity: DEFAULT_AMBIENT_SWEEP_OPACITY,
            ambient_guide_opacity: DEFAULT_AMBIENT_GUIDE_OPACITY,
            ui_button_thickness: DEFAULT_UI_BUTTON_THICKNESS,
        }
    }
}

/// Build the `EditorLinkConfig` targeting the active VP daemon `/link` port
/// (`32000` normally, `32100` under `VP_PROFILE=dev`).
pub(crate) fn vp_editor_link_config(port: u16) -> EditorLinkConfig {
    EditorLinkConfig::new(VP_EDITOR_APP_NAME, VP_EDITOR_SURFACE_ID)
        .with_port(port)
        .with_auto_reconnect(true)
        .with_initial_mode(EditorMode::Off)
}

/// Build the declarative field specifications registered on `vp-app#0`.
#[cfg(test)]
pub(crate) fn vp_editor_fields(initial_sidebar_width: f32) -> Vec<EditorFieldSpec> {
    vp_editor_fields_with_rrail(initial_sidebar_width, DEFAULT_RRAIL_DRAWER_WIDTH_PX)
}

/// Typed `ControlSpec` definitions (SSOT for Physical Control Shape, range/step/unit,
/// 12-char ASCII Mini LCD key, and hardware LED accent color across all 26 live VP controls).
pub(crate) fn lrail_width_spec() -> ControlSpec<f32> {
    ControlSpec::fader(
        FIELD_LRAIL_WIDTH,
        "Lrail Width",
        DEFAULT_LRAIL_WIDTH_PX,
        LRAIL_WIDTH_MIN as f32,
        LRAIL_WIDTH_MAX as f32,
    )
    .step(2.0)
    .unit("px")
    .lcd("LRAIL W")
    .semantic_color(ControlSemanticColor::Info)
}

pub(crate) fn sidebar_width_spec(initial_sidebar_width: f32) -> ControlSpec<f32> {
    let clamped =
        f64::from(initial_sidebar_width).clamp(SIDEBAR_WIDTH_MIN, SIDEBAR_WIDTH_MAX) as f32;
    ControlSpec::fader(
        FIELD_SIDEBAR_WIDTH,
        "Sidebar Width",
        clamped,
        SIDEBAR_WIDTH_MIN as f32,
        SIDEBAR_WIDTH_MAX as f32,
    )
    .step(4.0)
    .unit("px")
    .lcd("LPEAK W")
    .semantic_color(ControlSemanticColor::Info)
}

pub(crate) fn rrail_drawer_width_spec(initial_rrail_drawer_width: f32) -> ControlSpec<f32> {
    let clamped = snap_rrail_drawer_width(initial_rrail_drawer_width);
    ControlSpec::fader(
        FIELD_RRAIL_DRAWER_WIDTH,
        "Right Drawer Width",
        clamped,
        RRAIL_DRAWER_WIDTH_MIN as f32,
        RRAIL_DRAWER_WIDTH_MAX as f32,
    )
    .step(RRAIL_DRAWER_WIDTH_STEP)
    .unit("px")
    .lcd("RPEAK W")
    .semantic_color(ControlSemanticColor::Info)
}

pub(crate) fn rrail_width_spec() -> ControlSpec<f32> {
    ControlSpec::fader(
        FIELD_RRAIL_WIDTH,
        "Rrail Width",
        DEFAULT_RRAIL_WIDTH_PX,
        RRAIL_WIDTH_MIN as f32,
        RRAIL_WIDTH_MAX as f32,
    )
    .step(2.0)
    .unit("px")
    .lcd("RRAIL W")
    .semantic_color(ControlSemanticColor::Info)
}

pub(crate) fn status_height_spec() -> ControlSpec<f32> {
    ControlSpec::fader(
        FIELD_STATUS_HEIGHT,
        "Status Strip Height",
        DEFAULT_STATUS_HEIGHT_PX,
        STATUS_HEIGHT_MIN as f32,
        STATUS_HEIGHT_MAX as f32,
    )
    .step(2.0)
    .unit("px")
    .lcd("STATUS H")
    .semantic_color(ControlSemanticColor::Info)
}

pub(crate) fn lrail_icon_size_spec() -> ControlSpec<f32> {
    ControlSpec::knob(
        FIELD_LRAIL_ICON_SIZE,
        "Lrail Icon Size",
        DEFAULT_LRAIL_ICON_SIZE_PX,
        14.0,
        24.0,
    )
    .step(2.0)
    .unit("px")
    .lcd("LRAIL ICON")
    .semantic_color(ControlSemanticColor::Brand)
}

pub(crate) fn sidebar_padding_spec() -> ControlSpec<f32> {
    ControlSpec::fader(
        FIELD_SIDEBAR_PADDING,
        "Sidebar Card Padding",
        tokens::SPACING_S,
        4.0,
        20.0,
    )
    .step(2.0)
    .unit("px")
    .lcd("CARD PAD")
    .semantic_color(ControlSemanticColor::Brand)
}

pub(crate) fn sidebar_gap_spec() -> ControlSpec<f32> {
    ControlSpec::fader(
        FIELD_SIDEBAR_GAP,
        "Sidebar List Gap",
        DEFAULT_SIDEBAR_GAP_PX,
        2.0,
        16.0,
    )
    .step(2.0)
    .unit("px")
    .lcd("LIST GAP")
    .semantic_color(ControlSemanticColor::Brand)
}

pub(crate) fn sidebar_repo_icon_size_spec() -> ControlSpec<f32> {
    ControlSpec::knob(
        FIELD_SIDEBAR_REPO_ICON_SIZE,
        "Repo Icon Size",
        DEFAULT_SIDEBAR_REPO_ICON_SIZE_PX,
        SIDEBAR_REPO_ICON_SIZE_MIN as f32,
        SIDEBAR_REPO_ICON_SIZE_MAX as f32,
    )
    .step(1.0)
    .unit("px")
    .lcd("ICON SIZE")
    .semantic_color(ControlSemanticColor::Brand)
}

pub(crate) fn show_now_line_spec() -> ControlSpec<bool> {
    ControlSpec::toggle(FIELD_SHOW_NOW_LINE, "Show Lane Now Line", true)
        .lcd("NOW LINE")
        .semantic_color(ControlSemanticColor::Success)
}

pub(crate) fn show_branch_meta_spec() -> ControlSpec<bool> {
    ControlSpec::toggle(FIELD_SHOW_BRANCH_META, "Show Lane Git Meta", true)
        .lcd("GIT META")
        .semantic_color(ControlSemanticColor::Success)
}

pub(crate) fn terminal_font_size_spec() -> ControlSpec<f32> {
    ControlSpec::knob(
        FIELD_TERMINAL_FONT_SIZE,
        "Terminal Font Size",
        DEFAULT_TERMINAL_FONT_SIZE_PX,
        TERMINAL_FONT_SIZE_MIN as f32,
        TERMINAL_FONT_SIZE_MAX as f32,
    )
    .step(0.5)
    .unit("px")
    .lcd("TERM FONT")
    .semantic_color(ControlSemanticColor::Warning)
}

pub(crate) fn chat_font_size_spec() -> ControlSpec<f32> {
    ControlSpec::knob(
        FIELD_CHAT_FONT_SIZE,
        "Chat Font Size",
        DEFAULT_CHAT_FONT_SIZE_PX,
        CHAT_FONT_SIZE_MIN as f32,
        CHAT_FONT_SIZE_MAX as f32,
    )
    .step(0.5)
    .unit("px")
    .lcd("FONT SIZE")
    .semantic_color(ControlSemanticColor::Warning)
}

pub(crate) fn chat_status_max_chars_spec() -> ControlSpec<f32> {
    ControlSpec::knob(
        FIELD_CHAT_STATUS_MAX_CHARS,
        "Chat Status / Now Max Length",
        DEFAULT_CHAT_STATUS_MAX_CHARS as f32,
        CHAT_MAX_CHARS_MIN as f32,
        CHAT_MAX_CHARS_MAX as f32,
    )
    .step(4.0)
    .unit("chars")
    .lcd("STATUS LEN")
    .semantic_color(ControlSemanticColor::Warning)
}

pub(crate) fn chat_activity_max_chars_spec() -> ControlSpec<f32> {
    ControlSpec::knob(
        FIELD_CHAT_ACTIVITY_MAX_CHARS,
        "Thinking / Tool One-Liner Max Length",
        DEFAULT_CHAT_ACTIVITY_MAX_CHARS as f32,
        CHAT_MAX_CHARS_MIN as f32,
        CHAT_MAX_CHARS_MAX as f32,
    )
    .step(4.0)
    .unit("chars")
    .lcd("ACTVTY LEN")
    .semantic_color(ControlSemanticColor::Warning)
}

pub(crate) fn rhythm_bpm_spec() -> ControlSpec<f32> {
    ControlSpec::knob(
        FIELD_RHYTHM_BPM,
        "Rhythm BPM",
        DEFAULT_RHYTHM_BPM,
        RHYTHM_BPM_MIN as f32,
        RHYTHM_BPM_MAX as f32,
    )
    .step(0.1)
    .unit("bpm")
    .lcd("RHYTHM BPM")
    .color(ControlColor::rgb(244, 63, 94))
}

pub(crate) fn rhythm_band_sweep_beats_spec() -> ControlSpec<f32> {
    ControlSpec::knob(
        FIELD_RHYTHM_BAND_SWEEP_BEATS,
        "Band Sweep Beats",
        DEFAULT_RHYTHM_BAND_SWEEP_BEATS,
        RHYTHM_SWEEP_BEATS_MIN as f32,
        RHYTHM_BEATS_MAX as f32,
    )
    .step(0.5)
    .unit("beats")
    .lcd("BAND SWEEP")
    .color(ControlColor::rgb(244, 63, 94))
}

pub(crate) fn rhythm_band_rest_beats_spec() -> ControlSpec<f32> {
    ControlSpec::knob(
        FIELD_RHYTHM_BAND_REST_BEATS,
        "Band Rest Beats",
        DEFAULT_RHYTHM_BAND_REST_BEATS,
        RHYTHM_REST_BEATS_MIN as f32,
        RHYTHM_BEATS_MAX as f32,
    )
    .step(0.5)
    .unit("beats")
    .lcd("BAND REST")
    .color(ControlColor::rgb(244, 63, 94))
}

pub(crate) fn rhythm_branch_sweep_beats_spec() -> ControlSpec<f32> {
    ControlSpec::knob(
        FIELD_RHYTHM_BRANCH_SWEEP_BEATS,
        "Branch Sweep Beats",
        DEFAULT_RHYTHM_BRANCH_SWEEP_BEATS,
        RHYTHM_SWEEP_BEATS_MIN as f32,
        RHYTHM_BEATS_MAX as f32,
    )
    .step(0.5)
    .unit("beats")
    .lcd("BRCH SWEEP")
    .color(ControlColor::rgb(244, 63, 94))
}

pub(crate) fn rhythm_branch_rest_beats_spec() -> ControlSpec<f32> {
    ControlSpec::knob(
        FIELD_RHYTHM_BRANCH_REST_BEATS,
        "Branch Rest Beats",
        DEFAULT_RHYTHM_BRANCH_REST_BEATS,
        RHYTHM_REST_BEATS_MIN as f32,
        RHYTHM_BEATS_MAX as f32,
    )
    .step(0.5)
    .unit("beats")
    .lcd("BRCH REST")
    .color(ControlColor::rgb(244, 63, 94))
}

pub(crate) fn rhythm_gravity_spec() -> ControlSpec<f32> {
    ControlSpec::bipolar_knob(
        FIELD_RHYTHM_GRAVITY,
        "Rhythm Gravity (Settle -1 … Pull +1)",
        DEFAULT_RHYTHM_GRAVITY,
        RHYTHM_GRAVITY_MIN as f32,
        RHYTHM_GRAVITY_MAX as f32,
    )
    .step(0.05)
    .lcd("GRAVITY")
    .color(ControlColor::rgb(167, 139, 250))
}

pub(crate) fn rhythm_direction_x_spec() -> ControlSpec<String> {
    ControlSpec::stepped_knob(
        FIELD_RHYTHM_DIRECTION_X,
        "Rhythm Direction X",
        ["right", "left"],
        "right",
    )
    .lcd("FLOW DIR X")
    .color(ControlColor::rgb(167, 139, 250))
}

pub(crate) fn rhythm_direction_y_spec() -> ControlSpec<String> {
    ControlSpec::stepped_knob(
        FIELD_RHYTHM_DIRECTION_Y,
        "Rhythm Direction Y",
        ["down", "up"],
        "down",
    )
    .lcd("FLOW DIR Y")
    .color(ControlColor::rgb(167, 139, 250))
}

pub(crate) fn ambient_sweep_opacity_spec() -> ControlSpec<f32> {
    ControlSpec::fader(
        FIELD_AMBIENT_SWEEP_OPACITY,
        "Ambient Sweep Light Opacity",
        DEFAULT_AMBIENT_SWEEP_OPACITY,
        AMBIENT_SWEEP_OPACITY_MIN as f32,
        AMBIENT_SWEEP_OPACITY_MAX as f32,
    )
    .step(0.03)
    .lcd("SWEEP OPAC")
    .color(ControlColor::rgb(167, 139, 250))
}

pub(crate) fn ambient_guide_opacity_spec() -> ControlSpec<f32> {
    ControlSpec::fader(
        FIELD_AMBIENT_GUIDE_OPACITY,
        "Ambient Guide Line Opacity",
        DEFAULT_AMBIENT_GUIDE_OPACITY,
        AMBIENT_GUIDE_OPACITY_MIN as f32,
        AMBIENT_GUIDE_OPACITY_MAX as f32,
    )
    .step(0.02)
    .lcd("GUIDE OPAC")
    .color(ControlColor::rgb(167, 139, 250))
}

pub(crate) fn ui_button_thickness_spec() -> ControlSpec<f32> {
    ControlSpec::knob(
        FIELD_UI_BUTTON_THICKNESS,
        "厚み",
        DEFAULT_UI_BUTTON_THICKNESS,
        UI_BUTTON_THICKNESS_MIN as f32,
        UI_BUTTON_THICKNESS_MAX as f32,
    )
    .step(1.0)
    .lcd("BTN DEPTH")
    .color(ControlColor::rgb(59, 130, 246))
}

/// All 26 hardware-bindable [`ControlDef`]s with `(group, semantic, order)` metadata.
pub(crate) fn vp_control_entries(
    initial_sidebar_width: f32,
    initial_rrail_drawer_width: f32,
) -> Vec<(ControlDef, &'static str, &'static str, i64)> {
    vec![
        (lrail_width_spec().def(), "shell", "layout", 1),
        (
            sidebar_width_spec(initial_sidebar_width).def(),
            "shell",
            "layout",
            2,
        ),
        (
            rrail_drawer_width_spec(initial_rrail_drawer_width).def(),
            "shell",
            "layout",
            3,
        ),
        (rrail_width_spec().def(), "shell", "layout", 4),
        (status_height_spec().def(), "status", "layout", 5),
        (lrail_icon_size_spec().def(), "lrail", "typography", 6),
        (sidebar_padding_spec().def(), "sidebar", "spacing", 7),
        (sidebar_gap_spec().def(), "sidebar", "spacing", 8),
        (sidebar_repo_icon_size_spec().def(), "sidebar", "layout", 9),
        (show_now_line_spec().def(), "sidebar", "display", 10),
        (show_branch_meta_spec().def(), "sidebar", "display", 11),
        (
            terminal_font_size_spec().def(),
            "terminal",
            "typography",
            12,
        ),
        (chat_status_max_chars_spec().def(), "chat", "typography", 13),
        (
            chat_activity_max_chars_spec().def(),
            "chat",
            "typography",
            14,
        ),
        (chat_font_size_spec().def(), "chat", "typography", 15),
        (rhythm_bpm_spec().def(), "rhythm", "motion", 16),
        (rhythm_band_sweep_beats_spec().def(), "rhythm", "motion", 17),
        (rhythm_band_rest_beats_spec().def(), "rhythm", "motion", 18),
        (
            rhythm_branch_sweep_beats_spec().def(),
            "rhythm",
            "motion",
            19,
        ),
        (
            rhythm_branch_rest_beats_spec().def(),
            "rhythm",
            "motion",
            20,
        ),
        (rhythm_gravity_spec().def(), "rhythm", "motion", 21),
        (rhythm_direction_x_spec().def(), "rhythm", "motion", 22),
        (rhythm_direction_y_spec().def(), "rhythm", "motion", 23),
        (ambient_sweep_opacity_spec().def(), "rhythm", "display", 24),
        (ambient_guide_opacity_spec().def(), "rhythm", "display", 25),
        (ui_button_thickness_spec().def(), "button", "layout", 26),
    ]
}

/// Component-scoped `ControlDef` slices passed to `.controls(node_id, label, &defs, window, cx)`.
pub(crate) fn vp_lrail_controls() -> [ControlDef; 2] {
    [lrail_width_spec().def(), lrail_icon_size_spec().def()]
}

pub(crate) fn vp_rrail_controls() -> [ControlDef; 1] {
    [rrail_width_spec().def()]
}

pub(crate) fn vp_sidebar_controls() -> [ControlDef; 6] {
    [
        sidebar_width_spec(DEFAULT_SIDEBAR_WIDTH_PX).def(),
        sidebar_padding_spec().def(),
        sidebar_gap_spec().def(),
        sidebar_repo_icon_size_spec().def(),
        show_now_line_spec().def(),
        show_branch_meta_spec().def(),
    ]
}

pub(crate) fn vp_terminal_controls() -> [ControlDef; 1] {
    [terminal_font_size_spec().def()]
}

pub(crate) fn vp_chat_controls() -> [ControlDef; 3] {
    [
        chat_status_max_chars_spec().def(),
        chat_activity_max_chars_spec().def(),
        chat_font_size_spec().def(),
    ]
}

pub(crate) fn vp_status_strip_controls() -> [ControlDef; 1] {
    [status_height_spec().def()]
}

pub(crate) fn vp_ui_button_controls() -> [ControlDef; 1] {
    [ui_button_thickness_spec().def()]
}

/// Build the declarative field specifications registered on `vp-app#0` with explicit
/// initial sidebar and R-Peek drawer widths.
pub(crate) fn vp_editor_fields_with_rrail(
    initial_sidebar_width: f32,
    initial_rrail_drawer_width: f32,
) -> Vec<EditorFieldSpec> {
    let entries = vp_control_entries(initial_sidebar_width, initial_rrail_drawer_width);
    let mut fields: Vec<EditorFieldSpec> = entries
        .into_iter()
        .map(|(def, group, semantic, order)| {
            def.to_editor_field_spec(Some(group), order, Some(&CreoTheme::MINT_DARK))
                .semantic(semantic)
        })
        .collect();
    fields.push(
        EditorFieldSpec::readonly_text(
            FIELD_APP_VERSION,
            "App Version",
            format!("v{}", env!("CARGO_PKG_VERSION")),
        )
        .short("APP VER")
        .group("app")
        .semantic("info")
        .order(27),
    );
    fields
}

/// `vp-rhythm` ノードに bind する 10 ノブ（拍・重力・向き・濃さ）。
pub(crate) fn vp_rhythm_field_ids() -> Vec<String> {
    vec![
        FIELD_RHYTHM_BPM.into(),
        FIELD_RHYTHM_BAND_SWEEP_BEATS.into(),
        FIELD_RHYTHM_BAND_REST_BEATS.into(),
        FIELD_RHYTHM_BRANCH_SWEEP_BEATS.into(),
        FIELD_RHYTHM_BRANCH_REST_BEATS.into(),
        FIELD_RHYTHM_GRAVITY.into(),
        FIELD_RHYTHM_DIRECTION_X.into(),
        FIELD_RHYTHM_DIRECTION_Y.into(),
        FIELD_AMBIENT_SWEEP_OPACITY.into(),
        FIELD_AMBIENT_GUIDE_OPACITY.into(),
    ]
}

/// Component tree advertised to `creo-inspector` for node-level selection.
pub(crate) fn vp_editor_tree() -> Vec<EditorTreeNode> {
    vec![
        EditorTreeNode::new("vp-shell", "shell", "Vantage Point Shell")
            .knob_count(4)
            .children(vec![
                EditorTreeNode::new("vp-lrail", "lrail", "Lrail Navigation").knob_count(2),
                EditorTreeNode::new("vp-sidebar", "sidebar", "Sidebar Panel").knob_count(6),
                EditorTreeNode::new("vp-terminal", "terminal", "Terminal Console").knob_count(1),
                EditorTreeNode::new("vp-chat", "chat", "Main Chat Status").knob_count(3),
                EditorTreeNode::new("vp-rrail", "rrail", "Rrail Navigation").knob_count(1),
                EditorTreeNode::new("vp-rhythm", "rhythm", "VP Rhythm & Ambient").knob_count(10),
                EditorTreeNode::new("vp-status-strip", "status", "Status Strip").knob_count(1),
            ]),
        EditorTreeNode::new("vp-ui", "ui", "UI")
            .knob_count(2)
            .children(vec![
                EditorTreeNode::new("vp-ui-button", "button", "ボタン").knob_count(1),
                EditorTreeNode::new("vp-ui-repo-icon", "repo-icon", "Repo Icon").knob_count(1),
            ]),
    ]
}

/// `init_vp_editor_host` とテストで共有する `(node_id, field_ids)` の正本テーブル。
fn vp_editor_node_bindings() -> Vec<(&'static str, Vec<String>)> {
    vec![
        (
            "vp-shell",
            vec![
                FIELD_LRAIL_WIDTH.into(),
                FIELD_SIDEBAR_WIDTH.into(),
                FIELD_RRAIL_DRAWER_WIDTH.into(),
                FIELD_RRAIL_WIDTH.into(),
            ],
        ),
        (
            "vp-lrail",
            vec![FIELD_LRAIL_WIDTH.into(), FIELD_LRAIL_ICON_SIZE.into()],
        ),
        ("vp-rrail", vec![FIELD_RRAIL_WIDTH.into()]),
        (
            "vp-sidebar",
            vec![
                FIELD_SIDEBAR_WIDTH.into(),
                FIELD_SIDEBAR_PADDING.into(),
                FIELD_SIDEBAR_GAP.into(),
                FIELD_SIDEBAR_REPO_ICON_SIZE.into(),
                FIELD_SHOW_NOW_LINE.into(),
                FIELD_SHOW_BRANCH_META.into(),
            ],
        ),
        ("vp-terminal", vec![FIELD_TERMINAL_FONT_SIZE.into()]),
        (
            "vp-chat",
            vec![
                FIELD_CHAT_STATUS_MAX_CHARS.into(),
                FIELD_CHAT_ACTIVITY_MAX_CHARS.into(),
                FIELD_CHAT_FONT_SIZE.into(),
            ],
        ),
        ("vp-rhythm", vp_rhythm_field_ids()),
        ("vp-status-strip", vec![FIELD_STATUS_HEIGHT.into()]),
        (
            "vp-ui",
            vec![
                FIELD_UI_BUTTON_THICKNESS.into(),
                FIELD_SIDEBAR_REPO_ICON_SIZE.into(),
            ],
        ),
        ("vp-ui-button", vec![FIELD_UI_BUTTON_THICKNESS.into()]),
        ("vp-ui-repo-icon", vec![FIELD_SIDEBAR_REPO_ICON_SIZE.into()]),
    ]
}

/// Bind each advertised tree node to its live-tunable field IDs and bundled KDL×Luau Deck.
#[cfg(test)]
pub(crate) fn bind_vp_editor_tree_fields(core: &mut creo_ui_gpui::EditorHostCore) {
    core.set_tree(vp_editor_tree());
    for (node_id, field_ids) in vp_editor_node_bindings() {
        core.bind_node_fields(node_id, field_ids);
    }
    core.set_deck(VP_APP_DECK_KDL, Some(VP_APP_DECK_LUAU.to_string()));
}

fn clamp_chat_max_chars(raw: f32, default: usize) -> usize {
    if !raw.is_finite() {
        return default;
    }
    raw.round()
        .clamp(CHAT_MAX_CHARS_MIN as f32, CHAT_MAX_CHARS_MAX as f32) as usize
}

/// 数値ノブを `[min, max]` に収める（非有限は既定値）。
fn clamp_knob(raw: f32, default: f32, min: f64, max: f64) -> f32 {
    if raw.is_finite() {
        raw.clamp(min as f32, max as f32)
    } else {
        default
    }
}

/// Read current metrics from an [`creo_ui_gpui::EditorHostCore`] with safe defaults.
pub(crate) fn metrics_from_core(core: &creo_ui_gpui::EditorHostCore) -> EditorMetrics {
    let defaults = EditorMetrics::default();
    EditorMetrics {
        lrail_width: core
            .get_f32(FIELD_LRAIL_WIDTH, defaults.lrail_width)
            .clamp(LRAIL_WIDTH_MIN as f32, LRAIL_WIDTH_MAX as f32),
        sidebar_width: core
            .get_f32(FIELD_SIDEBAR_WIDTH, defaults.sidebar_width)
            .clamp(SIDEBAR_WIDTH_MIN as f32, SIDEBAR_WIDTH_MAX as f32),
        rrail_drawer_width: clamp_knob(
            core.get_f32(FIELD_RRAIL_DRAWER_WIDTH, defaults.rrail_drawer_width),
            defaults.rrail_drawer_width,
            RRAIL_DRAWER_WIDTH_MIN,
            RRAIL_DRAWER_WIDTH_MAX,
        ),
        rrail_width: clamp_knob(
            core.get_f32(FIELD_RRAIL_WIDTH, defaults.rrail_width),
            defaults.rrail_width,
            RRAIL_WIDTH_MIN,
            RRAIL_WIDTH_MAX,
        ),
        status_height: core
            .get_f32(FIELD_STATUS_HEIGHT, defaults.status_height)
            .clamp(STATUS_HEIGHT_MIN as f32, STATUS_HEIGHT_MAX as f32),
        card_padding: core
            .get_f32(FIELD_SIDEBAR_PADDING, defaults.card_padding)
            .clamp(4.0, 20.0),
        list_gap: core
            .get_f32(FIELD_SIDEBAR_GAP, defaults.list_gap)
            .clamp(2.0, 16.0),
        repo_icon_size: clamp_knob(
            core.get_f32(FIELD_SIDEBAR_REPO_ICON_SIZE, defaults.repo_icon_size),
            defaults.repo_icon_size,
            SIDEBAR_REPO_ICON_SIZE_MIN,
            SIDEBAR_REPO_ICON_SIZE_MAX,
        ),
        lrail_icon_size: core
            .get_f32(FIELD_LRAIL_ICON_SIZE, defaults.lrail_icon_size)
            .clamp(14.0, 24.0),
        show_now_line: core.get_bool(FIELD_SHOW_NOW_LINE, defaults.show_now_line),
        show_branch_meta: core.get_bool(FIELD_SHOW_BRANCH_META, defaults.show_branch_meta),
        terminal_font_size: core
            .get_f32(FIELD_TERMINAL_FONT_SIZE, defaults.terminal_font_size)
            .clamp(TERMINAL_FONT_SIZE_MIN as f32, TERMINAL_FONT_SIZE_MAX as f32),
        chat_font_size: clamp_knob(
            core.get_f32(FIELD_CHAT_FONT_SIZE, defaults.chat_font_size),
            defaults.chat_font_size,
            CHAT_FONT_SIZE_MIN,
            CHAT_FONT_SIZE_MAX,
        ),
        chat_status_max_chars: clamp_chat_max_chars(
            core.get_f32(
                FIELD_CHAT_STATUS_MAX_CHARS,
                defaults.chat_status_max_chars as f32,
            ),
            defaults.chat_status_max_chars,
        ),
        chat_activity_max_chars: clamp_chat_max_chars(
            core.get_f32(
                FIELD_CHAT_ACTIVITY_MAX_CHARS,
                defaults.chat_activity_max_chars as f32,
            ),
            defaults.chat_activity_max_chars,
        ),
        rhythm_bpm: clamp_knob(
            core.get_f32(FIELD_RHYTHM_BPM, defaults.rhythm_bpm),
            defaults.rhythm_bpm,
            RHYTHM_BPM_MIN,
            RHYTHM_BPM_MAX,
        ),
        rhythm_band_sweep_beats: clamp_knob(
            core.get_f32(
                FIELD_RHYTHM_BAND_SWEEP_BEATS,
                defaults.rhythm_band_sweep_beats,
            ),
            defaults.rhythm_band_sweep_beats,
            RHYTHM_SWEEP_BEATS_MIN,
            RHYTHM_BEATS_MAX,
        ),
        rhythm_band_rest_beats: clamp_knob(
            core.get_f32(
                FIELD_RHYTHM_BAND_REST_BEATS,
                defaults.rhythm_band_rest_beats,
            ),
            defaults.rhythm_band_rest_beats,
            RHYTHM_REST_BEATS_MIN,
            RHYTHM_BEATS_MAX,
        ),
        rhythm_branch_sweep_beats: clamp_knob(
            core.get_f32(
                FIELD_RHYTHM_BRANCH_SWEEP_BEATS,
                defaults.rhythm_branch_sweep_beats,
            ),
            defaults.rhythm_branch_sweep_beats,
            RHYTHM_SWEEP_BEATS_MIN,
            RHYTHM_BEATS_MAX,
        ),
        rhythm_branch_rest_beats: clamp_knob(
            core.get_f32(
                FIELD_RHYTHM_BRANCH_REST_BEATS,
                defaults.rhythm_branch_rest_beats,
            ),
            defaults.rhythm_branch_rest_beats,
            RHYTHM_REST_BEATS_MIN,
            RHYTHM_BEATS_MAX,
        ),
        rhythm_gravity: clamp_knob(
            core.get_f32(FIELD_RHYTHM_GRAVITY, defaults.rhythm_gravity),
            defaults.rhythm_gravity,
            RHYTHM_GRAVITY_MIN,
            RHYTHM_GRAVITY_MAX,
        ),
        rhythm_dir_x: HorizontalFlow::from_knob(
            &core.get_string(FIELD_RHYTHM_DIRECTION_X, "right"),
        ),
        rhythm_dir_y: VerticalFlow::from_knob(&core.get_string(FIELD_RHYTHM_DIRECTION_Y, "down")),
        ambient_sweep_opacity: core
            .get_f32(FIELD_AMBIENT_SWEEP_OPACITY, defaults.ambient_sweep_opacity)
            .clamp(
                AMBIENT_SWEEP_OPACITY_MIN as f32,
                AMBIENT_SWEEP_OPACITY_MAX as f32,
            ),
        ambient_guide_opacity: core
            .get_f32(FIELD_AMBIENT_GUIDE_OPACITY, defaults.ambient_guide_opacity)
            .clamp(
                AMBIENT_GUIDE_OPACITY_MIN as f32,
                AMBIENT_GUIDE_OPACITY_MAX as f32,
            ),
        ui_button_thickness: clamp_knob(
            core.get_f32(FIELD_UI_BUTTON_THICKNESS, defaults.ui_button_thickness),
            defaults.ui_button_thickness,
            UI_BUTTON_THICKNESS_MIN,
            UI_BUTTON_THICKNESS_MAX,
        ),
    }
}

/// Sample live [`EditorMetrics`] from the mounted [`CreoEditorHost`] entity.
pub(crate) fn read_editor_metrics<T>(
    host: &Entity<CreoEditorHost>,
    cx: &Context<T>,
) -> EditorMetrics {
    metrics_from_core(host.read(cx).core())
}

/// Create and register the live `vp-app#0` [`CreoEditorHost`] entity on `App`.
pub(crate) fn init_vp_editor_host<T>(
    initial_sidebar_width: f32,
    initial_rrail_drawer_width: f32,
    cx: &mut Context<T>,
) -> Entity<CreoEditorHost> {
    let port = crate::daemon::default_daemon_port();
    let config = vp_editor_link_config(port);
    let fields = vp_editor_fields_with_rrail(initial_sidebar_width, initial_rrail_drawer_width);

    let host = cx.new(|cx| {
        let mut host = CreoEditorHost::new(config, fields, cx);
        host.set_tree(vp_editor_tree(), cx);
        for (node_id, field_ids) in vp_editor_node_bindings() {
            host.bind_node_fields(node_id, field_ids);
        }
        host.set_deck(VP_APP_DECK_KDL, Some(VP_APP_DECK_LUAU.to_string()), cx);
        host
    });
    cx.set_creo_editor_host(host.clone());
    host
}

#[cfg(test)]
mod tests {
    use super::*;
    use creo_ui_gpui::{EditorHostCore, SurfaceInbound};
    use serde_json::json;

    #[test]
    fn link_config_targets_daemon_port_with_expected_surface_identity() {
        let prod = vp_editor_link_config(32000);
        assert_eq!(prod.app, "Vantage Point");
        assert_eq!(prod.surface, "vp-app#0");
        assert_eq!(prod.url, "ws://127.0.0.1:32000/link");
        assert!(prod.auto_reconnect);
        assert_eq!(prod.initial_mode, EditorMode::Off);

        let dev = vp_editor_link_config(32100);
        assert_eq!(dev.url, "ws://127.0.0.1:32100/link");
    }

    #[test]
    fn registered_fields_and_tree_support_live_knob_updates_and_clamping() {
        let mut core = EditorHostCore::new(vp_editor_fields(300.0));
        bind_vp_editor_tree_fields(&mut core);

        let initial = metrics_from_core(&core);
        assert_eq!(initial.lrail_width, DEFAULT_LRAIL_WIDTH_PX);
        assert_eq!(initial.sidebar_width, 300.0);
        assert_eq!(initial.status_height, DEFAULT_STATUS_HEIGHT_PX);
        assert!(initial.show_now_line);
        assert!(initial.show_branch_meta);

        // Remote inspector / ROTO knob updates clamp cleanly and apply immediately.
        let _ = core.apply_inbound(SurfaceInbound::Set {
            id: FIELD_LRAIL_WIDTH.into(),
            value: json!(84.0),
        });
        let _ = core.apply_inbound(SurfaceInbound::Set {
            id: FIELD_SIDEBAR_WIDTH.into(),
            value: json!(999.0),
        });
        let _ = core.apply_inbound(SurfaceInbound::Set {
            id: FIELD_SHOW_NOW_LINE.into(),
            value: json!(false),
        });

        let updated = metrics_from_core(&core);
        assert_eq!(updated.lrail_width, 84.0);
        assert_eq!(updated.sidebar_width, SIDEBAR_WIDTH_MAX as f32);
        assert!(!updated.show_now_line);

        // Selecting a tree node binds the expected fields.
        let _ = core.apply_inbound(SurfaceInbound::SelectNode {
            id: "vp-lrail".into(),
        });
        let sel = core.selection().expect("selection should be populated");
        assert_eq!(sel.target_id, "vp-lrail");
        assert_eq!(
            sel.field_ids,
            vec![
                FIELD_LRAIL_WIDTH.to_string(),
                FIELD_LRAIL_ICON_SIZE.to_string()
            ]
        );

        // Version field is readonly-text and rejects writes.
        assert!(core.set_value(FIELD_APP_VERSION, json!("v0.0.0")).is_err());

        // Terminal font size knob clamps into valid range.
        let _ = core.apply_inbound(SurfaceInbound::Set {
            id: FIELD_TERMINAL_FONT_SIZE.into(),
            value: json!(16.0),
        });
        assert_eq!(metrics_from_core(&core).terminal_font_size, 16.0);
        let _ = core.apply_inbound(SurfaceInbound::Set {
            id: FIELD_TERMINAL_FONT_SIZE.into(),
            value: json!(99.0),
        });
        assert_eq!(
            metrics_from_core(&core).terminal_font_size,
            TERMINAL_FONT_SIZE_MAX as f32
        );
    }

    #[test]
    fn initial_sidebar_width_is_clamped_into_valid_knob_range() {
        let too_small = EditorHostCore::new(vp_editor_fields(50.0));
        assert_eq!(
            metrics_from_core(&too_small).sidebar_width,
            SIDEBAR_WIDTH_MIN as f32
        );
        let too_large = EditorHostCore::new(vp_editor_fields(1200.0));
        assert_eq!(
            metrics_from_core(&too_large).sidebar_width,
            SIDEBAR_WIDTH_MAX as f32
        );
    }

    #[test]
    fn lrail_defaults_and_bounds_match_48px_compact_rail() {
        assert_eq!(DEFAULT_LRAIL_WIDTH_PX, 48.0);
        assert_eq!(LRAIL_WIDTH_MIN, 40.0);
        assert_eq!(DEFAULT_LRAIL_ICON_SIZE_PX, 20.0);

        let mut core = EditorHostCore::new(vp_editor_fields(DEFAULT_SIDEBAR_WIDTH_PX));
        assert_eq!(metrics_from_core(&core).lrail_width, 48.0);
        assert_eq!(metrics_from_core(&core).lrail_icon_size, 20.0);

        let _ = core.apply_inbound(SurfaceInbound::Set {
            id: FIELD_LRAIL_WIDTH.into(),
            value: json!(32.0),
        });
        assert_eq!(metrics_from_core(&core).lrail_width, 40.0);

        let _ = core.apply_inbound(SurfaceInbound::Set {
            id: FIELD_LRAIL_WIDTH.into(),
            value: json!(40.0),
        });
        assert_eq!(metrics_from_core(&core).lrail_width, 40.0);
    }

    // mem_1ChySWohdaVtqkSzGqKCcU: Editor Link で調整した 8 項目の既定値
    #[test]
    fn editor_link_tuned_defaults_are_reflected_in_metrics_and_fields() {
        assert_eq!(DEFAULT_SIDEBAR_WIDTH_PX, 304.0);
        assert_eq!(DEFAULT_STATUS_HEIGHT_PX, 38.0);
        assert_eq!(DEFAULT_LRAIL_ICON_SIZE_PX, 20.0);
        assert_eq!(DEFAULT_SIDEBAR_GAP_PX, 6.0);
        assert_eq!(DEFAULT_CHAT_ACTIVITY_MAX_CHARS, 112);
        assert_eq!(DEFAULT_RHYTHM_BPM, 82.7);
        assert_eq!(DEFAULT_AMBIENT_SWEEP_OPACITY, 0.83);
        assert_eq!(DEFAULT_AMBIENT_GUIDE_OPACITY, 0.68);

        let d = EditorMetrics::default();
        assert_eq!(d.sidebar_width, 304.0);
        assert_eq!(d.status_height, 38.0);
        assert_eq!(d.lrail_icon_size, 20.0);
        assert_eq!(d.list_gap, 6.0);
        assert_eq!(d.chat_activity_max_chars, 112);
        assert_eq!(d.rhythm_bpm, 82.7);
        assert_eq!(d.ambient_sweep_opacity, 0.83);
        assert_eq!(d.ambient_guide_opacity, 0.68);

        let core = EditorHostCore::new(vp_editor_fields(DEFAULT_SIDEBAR_WIDTH_PX));
        let m = metrics_from_core(&core);
        assert_eq!(m.sidebar_width, 304.0);
        assert_eq!(m.status_height, 38.0);
        assert_eq!(m.lrail_icon_size, 20.0);
        assert_eq!(m.list_gap, 6.0);
        assert_eq!(m.chat_activity_max_chars, 112);
        assert_eq!(m.rhythm_bpm, 82.7);
        assert_eq!(m.ambient_sweep_opacity, 0.83);
        assert_eq!(m.ambient_guide_opacity, 0.68);
    }

    // mem_1Chw1tU86rXHVqTEfSNYhA: chat one-liner max_chars live knobs & vp-chat node binding
    #[test]
    fn chat_max_chars_knobs_and_vp_chat_tree_node_support_live_updates_and_clamping() {
        let mut core = EditorHostCore::new(vp_editor_fields(DEFAULT_SIDEBAR_WIDTH_PX));
        bind_vp_editor_tree_fields(&mut core);

        let initial = metrics_from_core(&core);
        assert_eq!(initial.chat_status_max_chars, DEFAULT_CHAT_STATUS_MAX_CHARS);
        assert_eq!(
            initial.chat_activity_max_chars,
            DEFAULT_CHAT_ACTIVITY_MAX_CHARS
        );

        // Selecting the `vp-chat` tree node exposes both max_chars fields.
        let _ = core.apply_inbound(SurfaceInbound::SelectNode {
            id: "vp-chat".into(),
        });
        let sel = core
            .selection()
            .expect("vp-chat selection should be populated");
        assert_eq!(sel.target_id, "vp-chat");
        assert_eq!(
            sel.field_ids,
            vec![
                FIELD_CHAT_STATUS_MAX_CHARS.to_string(),
                FIELD_CHAT_ACTIVITY_MAX_CHARS.to_string(),
                FIELD_CHAT_FONT_SIZE.to_string(),
            ]
        );

        // In-range live updates apply immediately and round cleanly to usize.
        let _ = core.apply_inbound(SurfaceInbound::Set {
            id: FIELD_CHAT_STATUS_MAX_CHARS.into(),
            value: json!(48.0),
        });
        let _ = core.apply_inbound(SurfaceInbound::Set {
            id: FIELD_CHAT_ACTIVITY_MAX_CHARS.into(),
            value: json!(124.0),
        });
        let updated = metrics_from_core(&core);
        assert_eq!(updated.chat_status_max_chars, 48);
        assert_eq!(updated.chat_activity_max_chars, 124);

        // Out-of-range values clamp into [CHAT_MAX_CHARS_MIN, CHAT_MAX_CHARS_MAX].
        let _ = core.apply_inbound(SurfaceInbound::Set {
            id: FIELD_CHAT_STATUS_MAX_CHARS.into(),
            value: json!(4.0),
        });
        let _ = core.apply_inbound(SurfaceInbound::Set {
            id: FIELD_CHAT_ACTIVITY_MAX_CHARS.into(),
            value: json!(999.0),
        });
        let clamped = metrics_from_core(&core);
        assert_eq!(clamped.chat_status_max_chars, CHAT_MAX_CHARS_MIN as usize);
        assert_eq!(clamped.chat_activity_max_chars, CHAT_MAX_CHARS_MAX as usize);
    }

    // mem_1ChzXjcPgYUX3Cb8Dmqi2v: vp-rhythm（拍・重力・向き・濃さ）の 10 ノブ
    #[test]
    fn vp_rhythm_node_binds_ten_knobs_with_beat_defaults_and_drops_the_speed_multiplier() {
        let fields = vp_editor_fields(DEFAULT_SIDEBAR_WIDTH_PX);
        assert!(fields.iter().all(|f| f.id != "ambient.sweep.speed"));
        let rhythm: Vec<&str> = fields
            .iter()
            .filter(|f| f.group.as_deref() == Some("rhythm"))
            .map(|f| f.id.as_str())
            .collect();
        assert_eq!(rhythm.len(), 10);
        assert_eq!(
            vp_rhythm_field_ids(),
            rhythm.iter().map(|s| (*s).to_string()).collect::<Vec<_>>()
        );

        let tree = vp_editor_tree();
        let children = &tree[0].children;
        let node = children
            .iter()
            .find(|n| n.id == "vp-rhythm")
            .expect("vp-rhythm node");
        assert_eq!(node.knob_count, 10);
        assert!(children.iter().all(|n| n.id != "vp-ambient"));

        let mut core = EditorHostCore::new(fields);
        bind_vp_editor_tree_fields(&mut core);
        let _ = core.apply_inbound(SurfaceInbound::SelectNode {
            id: "vp-rhythm".into(),
        });
        let sel = core.selection().expect("vp-rhythm selection");
        assert_eq!(sel.field_ids, vp_rhythm_field_ids());

        let m = metrics_from_core(&core);
        assert_eq!(m.rhythm_bpm, 82.7);
        assert_eq!(m.rhythm_band_sweep_beats, 8.0);
        assert_eq!(m.rhythm_band_rest_beats, 4.0);
        assert_eq!(m.rhythm_branch_sweep_beats, 4.0);
        assert_eq!(m.rhythm_branch_rest_beats, 2.0);
        assert_eq!(m.rhythm_gravity, -1.0);
        assert_eq!(m.rhythm_dir_x, HorizontalFlow::Right);
        assert_eq!(m.rhythm_dir_y, VerticalFlow::Down);
        assert_eq!(m.ambient_sweep_opacity, 0.83);
        assert_eq!(m.ambient_guide_opacity, 0.68);
    }

    #[test]
    fn vp_rhythm_knobs_apply_live_clamp_out_of_range_and_parse_directions() {
        let mut core = EditorHostCore::new(vp_editor_fields(DEFAULT_SIDEBAR_WIDTH_PX));
        let set = |core: &mut EditorHostCore, id: &str, v: serde_json::Value| {
            let _ = core.apply_inbound(SurfaceInbound::Set {
                id: id.into(),
                value: v,
            });
        };
        set(&mut core, FIELD_RHYTHM_BPM, json!(120.0));
        set(&mut core, FIELD_RHYTHM_BAND_SWEEP_BEATS, json!(6.0));
        set(&mut core, FIELD_RHYTHM_BRANCH_REST_BEATS, json!(0.0));
        set(&mut core, FIELD_RHYTHM_GRAVITY, json!(0.35));
        set(&mut core, FIELD_RHYTHM_DIRECTION_X, json!("left"));
        set(&mut core, FIELD_RHYTHM_DIRECTION_Y, json!("up"));
        let m = metrics_from_core(&core);
        assert_eq!(m.rhythm_bpm, 120.0);
        assert_eq!(m.rhythm_band_sweep_beats, 6.0);
        assert_eq!(m.rhythm_branch_rest_beats, 0.0);
        assert!((m.rhythm_gravity - 0.35).abs() < 1e-6);
        assert_eq!(m.rhythm_dir_x, HorizontalFlow::Left);
        assert_eq!(m.rhythm_dir_y, VerticalFlow::Up);

        // 範囲外は収める
        set(&mut core, FIELD_RHYTHM_BPM, json!(999.0));
        set(&mut core, FIELD_RHYTHM_BAND_REST_BEATS, json!(-3.0));
        set(&mut core, FIELD_RHYTHM_BRANCH_SWEEP_BEATS, json!(0.0));
        set(&mut core, FIELD_RHYTHM_GRAVITY, json!(-7.0));
        let m = metrics_from_core(&core);
        assert_eq!(m.rhythm_bpm, RHYTHM_BPM_MAX as f32);
        assert_eq!(m.rhythm_band_rest_beats, 0.0);
        assert_eq!(m.rhythm_branch_sweep_beats, RHYTHM_SWEEP_BEATS_MIN as f32);
        assert_eq!(m.rhythm_gravity, -1.0);

        // 選択肢にない向きは受け付けず、直前の値のまま
        set(&mut core, FIELD_RHYTHM_DIRECTION_X, json!("diagonal"));
        assert_eq!(metrics_from_core(&core).rhythm_dir_x, HorizontalFlow::Left);
    }

    #[test]
    fn clamp_knob_falls_back_to_default_for_non_finite_values() {
        assert_eq!(clamp_knob(f32::NAN, 82.7, 30.0, 240.0), 82.7);
        assert_eq!(clamp_knob(f32::INFINITY, -1.0, -1.0, 1.0), -1.0);
        assert_eq!(clamp_knob(f32::NEG_INFINITY, 4.0, 0.0, 32.0), 4.0);
        assert_eq!(clamp_knob(10.0, 82.7, 30.0, 240.0), 30.0);
        assert_eq!(clamp_knob(0.5, -1.0, -1.0, 1.0), 0.5);
    }

    #[test]
    fn rrail_drawer_width_knob_binds_to_vp_shell_with_expected_defaults_and_clamping() {
        let fields = vp_editor_fields(DEFAULT_SIDEBAR_WIDTH_PX);
        let field = fields
            .iter()
            .find(|f| f.id == FIELD_RRAIL_DRAWER_WIDTH)
            .expect("shell.rrail.drawer_width field");
        assert_eq!(field.initial, json!(412.0));
        assert_eq!(field.group.as_deref(), Some("shell"));
        let constraints = field.constraints.as_ref().expect("constraints");
        assert_eq!(constraints.min, Some(320.0));
        assert_eq!(constraints.max, Some(560.0));
        assert_eq!(constraints.step, Some(4.0));
        assert_eq!(constraints.unit.as_deref(), Some("px"));

        let tree = vp_editor_tree();
        assert_eq!(tree[0].id, "vp-shell");
        assert_eq!(tree[0].knob_count, 4);

        let mut core = EditorHostCore::new(fields);
        bind_vp_editor_tree_fields(&mut core);
        assert_eq!(metrics_from_core(&core).rrail_drawer_width, 412.0);

        let _ = core.apply_inbound(SurfaceInbound::SelectNode {
            id: "vp-shell".into(),
        });
        let sel = core.selection().expect("vp-shell selection");
        assert!(
            sel.field_ids
                .contains(&FIELD_RRAIL_DRAWER_WIDTH.to_string())
        );

        let _ = core.apply_inbound(SurfaceInbound::Set {
            id: FIELD_RRAIL_DRAWER_WIDTH.into(),
            value: json!(464.0),
        });
        assert_eq!(metrics_from_core(&core).rrail_drawer_width, 464.0);

        let _ = core.apply_inbound(SurfaceInbound::Set {
            id: FIELD_RRAIL_DRAWER_WIDTH.into(),
            value: json!(120.0),
        });
        assert_eq!(metrics_from_core(&core).rrail_drawer_width, 320.0);

        let _ = core.apply_inbound(SurfaceInbound::Set {
            id: FIELD_RRAIL_DRAWER_WIDTH.into(),
            value: json!(900.0),
        });
        assert_eq!(metrics_from_core(&core).rrail_drawer_width, 560.0);
    }

    #[test]
    fn rrail_width_knob_binds_to_vp_shell_and_vp_rrail_with_defaults_and_clamping() {
        assert_eq!(FIELD_RRAIL_WIDTH, "shell.rrail.width");
        assert_eq!(DEFAULT_RRAIL_WIDTH_PX, 36.0);
        assert_eq!(RRAIL_WIDTH_MIN, 28.0);
        assert_eq!(RRAIL_WIDTH_MAX, 72.0);
        assert_eq!(EditorMetrics::default().rrail_width, 36.0);

        let fields = vp_editor_fields(DEFAULT_SIDEBAR_WIDTH_PX);
        let field = fields
            .iter()
            .find(|f| f.id == FIELD_RRAIL_WIDTH)
            .expect("shell.rrail.width field");
        assert_eq!(field.initial, json!(36.0));
        assert_eq!(field.group.as_deref(), Some("shell"));
        let constraints = field.constraints.as_ref().expect("constraints");
        assert_eq!(constraints.min, Some(28.0));
        assert_eq!(constraints.max, Some(72.0));
        assert_eq!(constraints.step, Some(2.0));
        assert_eq!(constraints.unit.as_deref(), Some("px"));

        let mut core = EditorHostCore::new(fields);
        bind_vp_editor_tree_fields(&mut core);
        assert_eq!(metrics_from_core(&core).rrail_width, 36.0);

        for node_id in ["vp-shell", "vp-rrail"] {
            let _ = core.apply_inbound(SurfaceInbound::SelectNode { id: node_id.into() });
            let sel = core.selection().expect("selection");
            assert!(
                sel.field_ids.contains(&FIELD_RRAIL_WIDTH.to_string()),
                "{node_id} must expose FIELD_RRAIL_WIDTH"
            );
        }

        let _ = core.apply_inbound(SurfaceInbound::Set {
            id: FIELD_RRAIL_WIDTH.into(),
            value: json!(52.0),
        });
        assert_eq!(metrics_from_core(&core).rrail_width, 52.0);

        let _ = core.apply_inbound(SurfaceInbound::Set {
            id: FIELD_RRAIL_WIDTH.into(),
            value: json!(12.0),
        });
        assert_eq!(metrics_from_core(&core).rrail_width, 28.0);

        let _ = core.apply_inbound(SurfaceInbound::Set {
            id: FIELD_RRAIL_WIDTH.into(),
            value: json!(120.0),
        });
        assert_eq!(metrics_from_core(&core).rrail_width, 72.0);

        let _ = core.apply_inbound(SurfaceInbound::Reset {
            id: Some(FIELD_RRAIL_WIDTH.into()),
        });
        assert_eq!(metrics_from_core(&core).rrail_width, 36.0);
    }

    // mem_1Ci5w5Uyh1SYUADwfm2csG: Inspector >> UI >> ボタン >> 厚み（default: 3, min/max: 1..=16）
    #[test]
    fn ui_button_thickness_knob_binds_to_vp_ui_tree_with_defaults_and_clamping() {
        assert_eq!(FIELD_UI_BUTTON_THICKNESS, "ui.button.thickness");
        assert_eq!(DEFAULT_UI_BUTTON_THICKNESS, 3.0);
        assert_eq!(UI_BUTTON_THICKNESS_MIN, 1.0);
        assert_eq!(UI_BUTTON_THICKNESS_MAX, 16.0);

        let fields = vp_editor_fields(DEFAULT_SIDEBAR_WIDTH_PX);
        let field = fields
            .iter()
            .find(|f| f.id == FIELD_UI_BUTTON_THICKNESS)
            .expect("ui.button.thickness field");
        assert_eq!(field.label, "厚み");
        assert_eq!(field.initial, json!(3.0));
        assert_eq!(field.group.as_deref(), Some("button"));
        assert_eq!(field.semantic, "layout");
        let constraints = field.constraints.as_ref().expect("constraints");
        assert_eq!(constraints.min, Some(1.0));
        assert_eq!(constraints.max, Some(16.0));
        assert_eq!(constraints.step, Some(1.0));

        let tree = vp_editor_tree();
        let ui_node = tree.iter().find(|n| n.id == "vp-ui").expect("vp-ui node");
        assert_eq!(ui_node.component_id, "ui");
        assert_eq!(ui_node.label, "UI");
        assert_eq!(ui_node.knob_count, 2);
        let btn_node = ui_node
            .children
            .iter()
            .find(|n| n.id == "vp-ui-button")
            .expect("vp-ui-button child node");
        assert_eq!(btn_node.component_id, "button");
        assert_eq!(btn_node.label, "ボタン");
        assert_eq!(btn_node.knob_count, 1);

        assert_eq!(EditorMetrics::default().ui_button_thickness, 3.0);

        let mut core = EditorHostCore::new(fields);
        bind_vp_editor_tree_fields(&mut core);
        assert_eq!(metrics_from_core(&core).ui_button_thickness, 3.0);

        let _ = core.apply_inbound(SurfaceInbound::SelectNode { id: "vp-ui".into() });
        let ui_sel = core.selection().expect("vp-ui selection");
        assert_eq!(ui_sel.target_id, "vp-ui");
        assert_eq!(
            ui_sel.field_ids,
            vec![
                FIELD_UI_BUTTON_THICKNESS.to_string(),
                FIELD_SIDEBAR_REPO_ICON_SIZE.to_string(),
            ]
        );

        let _ = core.apply_inbound(SurfaceInbound::SelectNode {
            id: "vp-ui-button".into(),
        });
        let sel = core.selection().expect("selection should be populated");
        assert_eq!(sel.target_id, "vp-ui-button");
        assert_eq!(sel.field_ids, vec![FIELD_UI_BUTTON_THICKNESS.to_string()]);

        // 1..=16（step 1）の範囲でライブ反映・クランプされる
        let _ = core.apply_inbound(SurfaceInbound::Set {
            id: FIELD_UI_BUTTON_THICKNESS.into(),
            value: json!(7.0),
        });
        assert_eq!(metrics_from_core(&core).ui_button_thickness, 7.0);

        let _ = core.apply_inbound(SurfaceInbound::Set {
            id: FIELD_UI_BUTTON_THICKNESS.into(),
            value: json!(0.0),
        });
        assert_eq!(metrics_from_core(&core).ui_button_thickness, 1.0);

        let _ = core.apply_inbound(SurfaceInbound::Set {
            id: FIELD_UI_BUTTON_THICKNESS.into(),
            value: json!(32.0),
        });
        assert_eq!(metrics_from_core(&core).ui_button_thickness, 16.0);

        // Reset で既定値 3.0 に戻る
        let _ = core.apply_inbound(SurfaceInbound::Reset {
            id: Some(FIELD_UI_BUTTON_THICKNESS.into()),
        });
        assert_eq!(metrics_from_core(&core).ui_button_thickness, 3.0);
    }

    // mem_1Ci6gTED4r5JnMDivWCFAA: Inspector sidebar.repo_icon.size（既定 26px, 14..=36px, step 1px）
    #[test]
    fn sidebar_repo_icon_size_knob_binds_to_sidebar_and_ui_trees_with_clamping_and_knob_parity() {
        assert_eq!(FIELD_SIDEBAR_REPO_ICON_SIZE, "sidebar.repo_icon.size");
        assert_eq!(DEFAULT_SIDEBAR_REPO_ICON_SIZE_PX, 26.0);
        assert_eq!(SIDEBAR_REPO_ICON_SIZE_MIN, 14.0);
        assert_eq!(SIDEBAR_REPO_ICON_SIZE_MAX, 36.0);
        assert_eq!(EditorMetrics::default().repo_icon_size, 26.0);

        let fields = vp_editor_fields(DEFAULT_SIDEBAR_WIDTH_PX);
        let field = fields
            .iter()
            .find(|f| f.id == FIELD_SIDEBAR_REPO_ICON_SIZE)
            .expect("sidebar.repo_icon.size field must be registered");
        assert_eq!(field.label, "Repo Icon Size");
        assert_eq!(field.initial, json!(26.0));
        assert_eq!(field.group.as_deref(), Some("sidebar"));
        assert_eq!(field.semantic, "layout");
        let constraints = field.constraints.as_ref().expect("constraints");
        assert_eq!(constraints.min, Some(14.0));
        assert_eq!(constraints.max, Some(36.0));
        assert_eq!(constraints.step, Some(1.0));
        assert_eq!(constraints.unit.as_deref(), Some("px"));

        // 全ツリーノードの knob_count が実 binding 数と 100% 一致する
        let bindings = vp_editor_node_bindings();
        fn assert_tree_knob_counts(
            nodes: &[EditorTreeNode],
            bindings: &[(&'static str, Vec<String>)],
        ) {
            for node in nodes {
                let bound = bindings
                    .iter()
                    .find(|(id, _)| *id == node.id)
                    .unwrap_or_else(|| panic!("missing binding for tree node {}", node.id));
                assert_eq!(
                    node.knob_count,
                    bound.1.len(),
                    "knob_count mismatch on {}",
                    node.id
                );
                assert_tree_knob_counts(&node.children, bindings);
            }
        }
        let tree = vp_editor_tree();
        assert_tree_knob_counts(&tree, &bindings);

        let sidebar_node = tree[0]
            .children
            .iter()
            .find(|n| n.id == "vp-sidebar")
            .expect("vp-sidebar node");
        assert_eq!(sidebar_node.knob_count, 6);

        let mut core = EditorHostCore::new(fields);
        bind_vp_editor_tree_fields(&mut core);
        assert_eq!(metrics_from_core(&core).repo_icon_size, 26.0);

        for target_id in ["vp-sidebar", "vp-ui", "vp-ui-repo-icon"] {
            let _ = core.apply_inbound(SurfaceInbound::SelectNode {
                id: target_id.into(),
            });
            let sel = core.selection().expect("selection");
            assert!(
                sel.field_ids
                    .contains(&FIELD_SIDEBAR_REPO_ICON_SIZE.to_string()),
                "{target_id} must expose FIELD_SIDEBAR_REPO_ICON_SIZE"
            );
        }

        // Cursor 風 29px に 1px step で合わせられ、values スナップショットにもそのまま乗る
        let _ = core.apply_inbound(SurfaceInbound::Set {
            id: FIELD_SIDEBAR_REPO_ICON_SIZE.into(),
            value: json!(29.0),
        });
        assert_eq!(metrics_from_core(&core).repo_icon_size, 29.0);
        assert_eq!(core.get_f32(FIELD_SIDEBAR_REPO_ICON_SIZE, 0.0), 29.0);

        // 下限 14px・上限 36px にクランプされる
        let _ = core.apply_inbound(SurfaceInbound::Set {
            id: FIELD_SIDEBAR_REPO_ICON_SIZE.into(),
            value: json!(8.0),
        });
        assert_eq!(metrics_from_core(&core).repo_icon_size, 14.0);

        let _ = core.apply_inbound(SurfaceInbound::Set {
            id: FIELD_SIDEBAR_REPO_ICON_SIZE.into(),
            value: json!(72.0),
        });
        assert_eq!(metrics_from_core(&core).repo_icon_size, 36.0);

        // Reset で既定値 26px に戻る
        let _ = core.apply_inbound(SurfaceInbound::Reset {
            id: Some(FIELD_SIDEBAR_REPO_ICON_SIZE.into()),
        });
        assert_eq!(metrics_from_core(&core).repo_icon_size, 26.0);
    }

    #[test]
    fn chat_font_size_knob_binds_to_vp_chat_with_defaults_and_clamping() {
        assert_eq!(FIELD_CHAT_FONT_SIZE, "chat.font_size");
        assert_eq!(DEFAULT_CHAT_FONT_SIZE_PX, tokens::TYPOGRAPHY_SIZE_M);
        assert_eq!(CHAT_FONT_SIZE_MIN, 11.0);
        assert_eq!(CHAT_FONT_SIZE_MAX, 22.0);
        assert_eq!(
            EditorMetrics::default().chat_font_size,
            tokens::TYPOGRAPHY_SIZE_M
        );

        let fields = vp_editor_fields(DEFAULT_SIDEBAR_WIDTH_PX);
        let field = fields
            .iter()
            .find(|f| f.id == FIELD_CHAT_FONT_SIZE)
            .expect("chat.font_size field");
        assert_eq!(field.initial, json!(tokens::TYPOGRAPHY_SIZE_M));
        assert_eq!(field.short.as_deref(), Some("FONT SIZE"));
        assert_eq!(field.group.as_deref(), Some("chat"));
        assert_eq!(field.semantic, "typography");
        let constraints = field.constraints.as_ref().expect("constraints");
        assert_eq!(constraints.min, Some(11.0));
        assert_eq!(constraints.max, Some(22.0));
        assert_eq!(constraints.step, Some(0.5));
        assert_eq!(constraints.unit.as_deref(), Some("px"));

        let mut core = EditorHostCore::new(fields);
        bind_vp_editor_tree_fields(&mut core);
        assert_eq!(
            metrics_from_core(&core).chat_font_size,
            tokens::TYPOGRAPHY_SIZE_M
        );

        let _ = core.apply_inbound(SurfaceInbound::SelectNode {
            id: "vp-chat".into(),
        });
        let sel = core.selection().expect("vp-chat selection");
        assert!(sel.field_ids.contains(&FIELD_CHAT_FONT_SIZE.to_string()));

        let _ = core.apply_inbound(SurfaceInbound::Set {
            id: FIELD_CHAT_FONT_SIZE.into(),
            value: json!(16.5),
        });
        assert_eq!(metrics_from_core(&core).chat_font_size, 16.5);

        let _ = core.apply_inbound(SurfaceInbound::Set {
            id: FIELD_CHAT_FONT_SIZE.into(),
            value: json!(6.0),
        });
        assert_eq!(metrics_from_core(&core).chat_font_size, 11.0);

        let _ = core.apply_inbound(SurfaceInbound::Set {
            id: FIELD_CHAT_FONT_SIZE.into(),
            value: json!(48.0),
        });
        assert_eq!(metrics_from_core(&core).chat_font_size, 22.0);

        let _ = core.apply_inbound(SurfaceInbound::Reset {
            id: Some(FIELD_CHAT_FONT_SIZE.into()),
        });
        assert_eq!(
            metrics_from_core(&core).chat_font_size,
            tokens::TYPOGRAPHY_SIZE_M
        );
    }

    // mem_1Ci62hwDbuorcAr2GULnyS: 全 26 調整項目が Physical Control Shape・12文字以内 ASCII LCD 名・
    // アクセント色を持ち、7 つの View Mixin `.controls(...)` が再登録なしで冪等一致する
    #[test]
    fn all_26_tunable_controls_expose_physical_shapes_clear_12char_lcd_keys_and_mixin_parity() {
        use creo_ui_gpui::{ControlShape, derive_mini_lcd_label, normalize_short_ascii_12};
        use std::collections::HashSet;

        let fields = vp_editor_fields(DEFAULT_SIDEBAR_WIDTH_PX);
        assert_eq!(
            fields.len(),
            27,
            "26 tunable controls + 1 readonly app.version"
        );

        let tunable: Vec<&EditorFieldSpec> = fields
            .iter()
            .filter(|f| f.field_type != "readonly-text")
            .collect();
        assert_eq!(tunable.len(), 26);

        let mut seen_shorts = HashSet::new();
        for (idx, field) in fields.iter().enumerate() {
            let short = field
                .short
                .as_deref()
                .unwrap_or_else(|| panic!("field {} missing explicit .short() LCD key", field.id));
            assert!(
                !short.is_empty() && short.len() <= 12,
                "field {} short `{short}` must be 1..=12 chars",
                field.id
            );
            assert!(
                short.bytes().all(|b| (0x20..=0x7E).contains(&b)),
                "field {} short `{short}` must be printable ASCII",
                field.id
            );
            assert_eq!(
                normalize_short_ascii_12(short).as_deref(),
                Some(short),
                "field {} short `{short}` must already be normalized",
                field.id
            );
            assert_eq!(
                derive_mini_lcd_label(
                    field.short.as_deref(),
                    &field.label,
                    &field.id,
                    field.css_var.as_deref(),
                    idx + 1,
                ),
                short,
            );
            assert!(
                seen_shorts.insert(short.to_string()),
                "duplicate Mini LCD label `{short}` on field {}",
                field.id
            );

            if field.field_type != "readonly-text" {
                assert!(
                    field.control_shape.is_some(),
                    "tunable field {} must declare control_shape",
                    field.id
                );
                assert!(
                    field
                        .accent
                        .as_deref()
                        .is_some_and(|a| a.starts_with('#') && a.len() == 7),
                    "tunable field {} must declare #RRGGBB accent, got {:?}",
                    field.id,
                    field.accent
                );
            }
        }

        // Verify key LCD labels & Physical Control Shapes explicitly
        let by_id = |id: &str| fields.iter().find(|f| f.id == id).expect(id);
        assert_eq!(by_id(FIELD_LRAIL_WIDTH).short.as_deref(), Some("LRAIL W"));
        assert_eq!(
            by_id(FIELD_LRAIL_WIDTH).control_shape,
            Some(ControlShape::Fader)
        );
        assert_eq!(by_id(FIELD_SIDEBAR_WIDTH).short.as_deref(), Some("LPEAK W"));
        assert_eq!(
            by_id(FIELD_RRAIL_DRAWER_WIDTH).short.as_deref(),
            Some("RPEAK W")
        );
        assert_eq!(by_id(FIELD_RRAIL_WIDTH).short.as_deref(), Some("RRAIL W"));
        assert_eq!(
            by_id(FIELD_RRAIL_WIDTH).control_shape,
            Some(ControlShape::Fader)
        );
        assert_eq!(
            by_id(FIELD_STATUS_HEIGHT).short.as_deref(),
            Some("STATUS H")
        );
        assert_eq!(
            by_id(FIELD_SIDEBAR_REPO_ICON_SIZE).short.as_deref(),
            Some("ICON SIZE")
        );
        assert_eq!(
            by_id(FIELD_UI_BUTTON_THICKNESS).short.as_deref(),
            Some("BTN DEPTH")
        );
        assert_eq!(
            by_id(FIELD_RHYTHM_GRAVITY).center_detent,
            Some(true),
            "rhythm.gravity (-1..+1) must carry bipolar center_detent"
        );
        assert_eq!(
            by_id(FIELD_SHOW_NOW_LINE).control_shape,
            Some(ControlShape::Toggle)
        );
        assert_eq!(
            by_id(FIELD_CHAT_FONT_SIZE).short.as_deref(),
            Some("FONT SIZE")
        );
        assert_eq!(
            by_id(FIELD_CHAT_FONT_SIZE).control_shape,
            Some(ControlShape::Knob)
        );
        assert_eq!(
            by_id(FIELD_RHYTHM_DIRECTION_X).control_shape,
            Some(ControlShape::Knob)
        );

        // Verify all 7 `.controls(...)` View mixins are already registered with zero diff churn
        let mut core = EditorHostCore::new(fields);
        bind_vp_editor_tree_fields(&mut core);
        let theme = CreoTheme::MINT_DARK;
        for (node_id, label, defs) in [
            ("vp-lrail", "Lrail Navigation", vp_lrail_controls().to_vec()),
            ("vp-rrail", "Rrail Navigation", vp_rrail_controls().to_vec()),
            (
                "vp-sidebar",
                "Sidebar Panel",
                vp_sidebar_controls().to_vec(),
            ),
            (
                "vp-terminal",
                "Terminal Console",
                vp_terminal_controls().to_vec(),
            ),
            ("vp-chat", "Main Chat Status", vp_chat_controls().to_vec()),
            (
                "vp-status-strip",
                "Status Strip",
                vp_status_strip_controls().to_vec(),
            ),
            ("vp-ui-button", "ボタン", vp_ui_button_controls().to_vec()),
        ] {
            assert!(
                core.is_control_node_registered(node_id, label, &defs, Some(&theme)),
                "View mixin node `{node_id}` ({label}) must match pre-bound tree without re-registration churn"
            );
        }
    }

    // mem_1Ci62hwDbuorcAr2GULnyS: 同梱 `vp-app.kdl` + `vp-app.luau` が全 26 フィールド（+ 3 マクロ）を
    // ROTO 1 Setup（5 ページ = 5 バンク、各 8 席以内）に収め、`~/.config/creo/decks/vp-app.kdl` ローカル上書きに対応する
    #[test]
    fn bundled_vp_app_kdl_and_luau_deck_projects_all_26_controls_and_yields_to_local_override() {
        use creo_ui_inspector::{
            DeckManager, DeckSourceKind, DeckSpec,
            protocol::{
                LinkDeckPayload, LinkField, SurfaceInbound as InspectorInbound, SurfaceSnapshot,
            },
        };

        let spec = DeckSpec::parse_kdl(VP_APP_DECK_KDL).expect("bundled vp-app.kdl must parse");
        assert_eq!(spec.id, VP_APP_DECK_STEM);
        assert_eq!(
            spec.pages.len(),
            5,
            "bundled deck fits 1 ROTO Setup (5 pages = 5 banks)"
        );
        for page in &spec.pages {
            assert!(
                !page.controls.is_empty() && page.controls.len() <= 8,
                "page `{}` has {} controls (must be 1..=8 so it never spills across 8-knob banks)",
                page.id,
                page.controls.len()
            );
        }

        let fields = vp_editor_fields(DEFAULT_SIDEBAR_WIDTH_PX);
        let tunable_ids: Vec<&str> = fields
            .iter()
            .filter(|f| f.field_type != "readonly-text")
            .map(|f| f.id.as_str())
            .collect();
        let deck_bound_ids: Vec<&str> = spec
            .pages
            .iter()
            .flat_map(|p| p.controls.iter())
            .map(|c| c.bind.as_deref().unwrap_or(c.id.as_str()))
            .collect();
        // 37 コントロール = 26 実フィールド + 3 マクロ（`macro.*` は bind を持たず Luau が展開する）
        // + Lane ページの再掲 8（実フィールド 7 + `macro.lane_density`）
        assert_eq!(deck_bound_ids.len(), 37);
        assert_eq!(
            deck_bound_ids
                .iter()
                .filter(|id| id.starts_with("macro."))
                .count(),
            4
        );
        assert_eq!(
            tunable_ids.len(),
            26,
            "26 real tunable fields must all be in the deck"
        );
        for fid in &tunable_ids {
            assert!(
                deck_bound_ids.contains(fid),
                "tunable field `{fid}` missing from bundled vp-app.kdl"
            );
        }

        // Build wire SurfaceSnapshot from EditorHostCore and verify DeckManager projection + Luau VM
        let mut core = EditorHostCore::new(fields.clone());
        bind_vp_editor_tree_fields(&mut core);
        let link_fields: Vec<LinkField> = serde_json::from_value(
            serde_json::to_value(core.fields()).expect("serialize EditorFieldSpec"),
        )
        .expect("deserialize LinkField");
        let mut raw = SurfaceSnapshot::new(VP_EDITOR_SURFACE_ID.into(), VP_EDITOR_APP_NAME.into());
        raw.fields = link_fields;
        raw.values = core.values().clone();
        raw.deck = Some(LinkDeckPayload {
            kdl: VP_APP_DECK_KDL.into(),
            luau: Some(VP_APP_DECK_LUAU.into()),
        });

        let temp_dir = std::env::temp_dir().join(format!(
            "vp-app-deck-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).expect("create temp decks dir");

        let mut mgr = DeckManager::new(temp_dir.clone());
        let projected = mgr.project_surface(&raw);
        assert_eq!(
            projected.source.kind,
            DeckSourceKind::AppBundled { has_luau: true }
        );
        assert_eq!(projected.source.error, None);
        let slots = projected.global_bank_slots.expect("curated 8-slot banks");
        assert_eq!(slots.len(), 40, "5 pages * 8 seats = 40 ROTO seats");
        let page_sizes: Vec<usize> = spec.pages.iter().map(|p| p.controls.len()).collect();
        assert_eq!(
            page_sizes,
            vec![8, 8, 8, 5, 8],
            "Layout / View / Rhythm / Ambient / Lane"
        );
        assert_eq!(
            spec.pages[0]
                .controls
                .iter()
                .map(|c| c.id.as_str())
                .collect::<Vec<_>>(),
            vec![
                FIELD_LRAIL_WIDTH,
                FIELD_SIDEBAR_WIDTH,
                "macro.center_width",
                FIELD_RRAIL_DRAWER_WIDTH,
                FIELD_RRAIL_WIDTH,
                FIELD_CHAT_FONT_SIZE,
                "macro.sidebar_density",
                "macro.ambient_glow",
            ],
            "Layout bank matches 5-column left-to-right order + font/density/glow"
        );
        assert_eq!(
            spec.pages[1]
                .controls
                .iter()
                .skip(6)
                .map(|c| c.id.as_str())
                .collect::<Vec<_>>(),
            vec![FIELD_LRAIL_ICON_SIZE, FIELD_SIDEBAR_REPO_ICON_SIZE],
            "View bank seats 7 & 8 hold icon size knobs"
        );
        assert_eq!(
            spec.pages[3]
                .controls
                .iter()
                .map(|c| c.id.as_str())
                .collect::<Vec<_>>(),
            vec![
                FIELD_AMBIENT_SWEEP_OPACITY,
                FIELD_AMBIENT_GUIDE_OPACITY,
                FIELD_STATUS_HEIGHT,
                FIELD_SIDEBAR_PADDING,
                FIELD_SIDEBAR_GAP,
            ],
            "Ambient bank holds opacity faders + status/card/list"
        );

        // Lane ページは他ページの実フィールドを別名の control id で再掲する
        // （parser は control id の重複を deck 全体で拒否するため）
        let lane = &spec.pages[4];
        assert_eq!(lane.id, "lane");
        assert_eq!(
            lane.controls
                .iter()
                .map(|c| c.bind.as_deref().unwrap_or(c.id.as_str()))
                .collect::<Vec<_>>(),
            vec![
                FIELD_SIDEBAR_WIDTH,
                FIELD_SIDEBAR_PADDING,
                FIELD_SIDEBAR_GAP,
                FIELD_SIDEBAR_REPO_ICON_SIZE,
                FIELD_SHOW_NOW_LINE,
                FIELD_SHOW_BRANCH_META,
                "macro.lane_density",
                FIELD_AMBIENT_GUIDE_OPACITY,
            ],
        );
        for c in &lane.controls {
            let lcd = c.lcd.as_deref().expect("lane control declares lcd");
            assert!(lcd.len() <= 12, "lane lcd `{lcd}` must be <= 12 chars");
        }
        let lane_page = &projected.global_pages[4];
        assert_eq!(lane_page.lcd, "LANE");
        assert!(lane_page.accent.is_some());
        assert_eq!(lane_page.bank_start, 4);
        assert_eq!(
            mgr.route_set(&raw, "lane.sidebar.width", json!(320.0)),
            vec![InspectorInbound::Set {
                id: FIELD_SIDEBAR_WIDTH.into(),
                value: json!(320.0),
            }]
        );
        // 別名 macro も元の macro と同じ展開になる（handler 未登録だと黙って何もしない）
        let lane_density = mgr.route_set(&raw, "macro.lane_density", json!(0.5));
        assert_eq!(lane_density.len(), 3);
        assert_eq!(
            lane_density,
            mgr.route_set(&raw, "macro.sidebar_density", json!(0.5))
        );

        let center_mutations = mgr.route_set(&raw, "macro.center_width", json!(0.5));
        assert_eq!(center_mutations.len(), 2);
        assert!(center_mutations.contains(&InspectorInbound::Set {
            id: FIELD_SIDEBAR_WIDTH.into(),
            value: json!(320.0),
        }));
        assert!(center_mutations.contains(&InspectorInbound::Set {
            id: FIELD_RRAIL_DRAWER_WIDTH.into(),
            value: json!(432.0),
        }));
        let center_min = mgr.route_set(&raw, "macro.center_width", json!(0.0));
        assert!(center_min.contains(&InspectorInbound::Set {
            id: FIELD_SIDEBAR_WIDTH.into(),
            value: json!(440.0),
        }));
        assert!(center_min.contains(&InspectorInbound::Set {
            id: FIELD_RRAIL_DRAWER_WIDTH.into(),
            value: json!(540.0),
        }));
        let center_max = mgr.route_set(&raw, "macro.center_width", json!(1.0));
        assert!(center_max.contains(&InspectorInbound::Set {
            id: FIELD_SIDEBAR_WIDTH.into(),
            value: json!(200.0),
        }));
        assert!(center_max.contains(&InspectorInbound::Set {
            id: FIELD_RRAIL_DRAWER_WIDTH.into(),
            value: json!(320.0),
        }));

        // 1:1 bound control passes through Luau (`return nil`) to declarative KDL bind
        let routed = mgr.route_set(&raw, FIELD_SIDEBAR_REPO_ICON_SIZE, json!(30.0));
        assert_eq!(
            routed,
            vec![InspectorInbound::Set {
                id: FIELD_SIDEBAR_REPO_ICON_SIZE.into(),
                value: json!(30.0),
            }]
        );

        // Local `~/.config/creo/decks/vp-app.kdl` override + bundled `vp-app.luau` macro expansion
        let local_kdl = r#"
deck "vp-app" title="VP Custom" {
    page "custom" label="Custom" {
        knob "macro.sidebar_density" label="Sidebar Density" lcd="DENSITY" accent="mint" min=0.0 max=1.0 step=0.1 default=0.5
        knob "ui.button.thickness" bind="ui.button.thickness" lcd="CUSTOM BTN" accent="amber"
    }
}
"#;
        let kdl_path = temp_dir.join("vp-app.kdl");
        let luau_path = temp_dir.join("vp-app.luau");
        std::fs::write(&kdl_path, local_kdl).expect("write local vp-app.kdl");
        std::fs::write(&luau_path, VP_APP_DECK_LUAU).expect("write local vp-app.luau");

        let overridden = mgr.project_surface(&raw);
        assert_eq!(
            overridden.source.kind,
            DeckSourceKind::UserFile {
                kdl_path,
                luau_path: Some(luau_path),
            }
        );
        assert_eq!(overridden.source.error, None);
        let btn_field = overridden
            .snapshot
            .fields
            .iter()
            .find(|f| f.id == FIELD_UI_BUTTON_THICKNESS)
            .expect("overridden button field");
        assert_eq!(btn_field.short.as_deref(), Some("CUSTOM BTN"));

        let macro_mutations = mgr.route_set(&raw, "macro.sidebar_density", json!(0.5));
        assert_eq!(macro_mutations.len(), 3);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
