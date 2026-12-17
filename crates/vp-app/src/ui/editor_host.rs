//! Live Editor Link (`vp-app#0`) integration via `creo_ui_gpui::CreoEditorHost`.
//!
//! Exposes key shell layout & density knobs to `creo-inspector` and ROTO-CONTROL
//! over the daemon's `/link` WebSocket surface (`vp_paths::default_daemon_port()`).

use creo_ui_gpui::{
    CreoAppEditorExt, CreoEditorHost, EditorFieldSpec, EditorLinkConfig, EditorMode,
    EditorTreeNode, tokens,
};
use gpui::{AppContext, Context, Entity};

use super::ambient_path::{HorizontalFlow, VerticalFlow};

pub const VP_EDITOR_APP_NAME: &str = "Vantage Point";
pub const VP_EDITOR_SURFACE_ID: &str = "vp-app#0";

pub const FIELD_LRAIL_WIDTH: &str = "shell.lrail.width";
pub const FIELD_SIDEBAR_WIDTH: &str = "shell.sidebar.width";
pub const FIELD_RRAIL_DRAWER_WIDTH: &str = "shell.rrail.drawer_width";
pub const FIELD_STATUS_HEIGHT: &str = "status.height";
pub const FIELD_SIDEBAR_PADDING: &str = "sidebar.card.padding";
pub const FIELD_SIDEBAR_GAP: &str = "sidebar.list.gap";
pub const FIELD_SIDEBAR_REPO_ICON_SIZE: &str = "sidebar.repo_icon.size";
pub const FIELD_LRAIL_ICON_SIZE: &str = "lrail.icon.size";
pub const FIELD_SHOW_NOW_LINE: &str = "sidebar.show.now_line";
pub const FIELD_SHOW_BRANCH_META: &str = "sidebar.show.branch_meta";
pub const FIELD_TERMINAL_FONT_SIZE: &str = "terminal.font_size";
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
pub const DEFAULT_STATUS_HEIGHT_PX: f32 = 38.0;
pub const DEFAULT_LRAIL_ICON_SIZE_PX: f32 = 20.0;
pub const DEFAULT_SIDEBAR_GAP_PX: f32 = 6.0;
pub const DEFAULT_SIDEBAR_REPO_ICON_SIZE_PX: f32 = 26.0;
pub const DEFAULT_TERMINAL_FONT_SIZE_PX: f32 = crate::terminal::view::DEFAULT_TERMINAL_FONT_SIZE_PX;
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
    pub(crate) status_height: f32,
    pub(crate) card_padding: f32,
    pub(crate) list_gap: f32,
    pub(crate) repo_icon_size: f32,
    pub(crate) lrail_icon_size: f32,
    pub(crate) show_now_line: bool,
    pub(crate) show_branch_meta: bool,
    pub(crate) terminal_font_size: f32,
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
            status_height: DEFAULT_STATUS_HEIGHT_PX,
            card_padding: tokens::SPACING_S,
            list_gap: DEFAULT_SIDEBAR_GAP_PX,
            repo_icon_size: DEFAULT_SIDEBAR_REPO_ICON_SIZE_PX,
            lrail_icon_size: DEFAULT_LRAIL_ICON_SIZE_PX,
            show_now_line: true,
            show_branch_meta: true,
            terminal_font_size: DEFAULT_TERMINAL_FONT_SIZE_PX,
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

/// Build the declarative field specifications registered on `vp-app#0` with explicit
/// initial sidebar and R-Peek drawer widths.
pub(crate) fn vp_editor_fields_with_rrail(
    initial_sidebar_width: f32,
    initial_rrail_drawer_width: f32,
) -> Vec<EditorFieldSpec> {
    let clamped_sidebar =
        f64::from(initial_sidebar_width).clamp(SIDEBAR_WIDTH_MIN, SIDEBAR_WIDTH_MAX);
    let clamped_rrail = f64::from(snap_rrail_drawer_width(initial_rrail_drawer_width));
    vec![
        EditorFieldSpec::number(
            FIELD_LRAIL_WIDTH,
            "Lrail Width",
            f64::from(DEFAULT_LRAIL_WIDTH_PX),
            LRAIL_WIDTH_MIN,
            LRAIL_WIDTH_MAX,
            2.0,
        )
        .unit("px")
        .group("shell")
        .semantic("layout")
        .order(1),
        EditorFieldSpec::number(
            FIELD_SIDEBAR_WIDTH,
            "Sidebar Width",
            clamped_sidebar,
            SIDEBAR_WIDTH_MIN,
            SIDEBAR_WIDTH_MAX,
            4.0,
        )
        .unit("px")
        .group("shell")
        .semantic("layout")
        .order(2),
        EditorFieldSpec::number(
            FIELD_RRAIL_DRAWER_WIDTH,
            "Right Drawer Width",
            clamped_rrail,
            RRAIL_DRAWER_WIDTH_MIN,
            RRAIL_DRAWER_WIDTH_MAX,
            RRAIL_DRAWER_WIDTH_STEP,
        )
        .unit("px")
        .group("shell")
        .semantic("layout")
        .order(3),
        EditorFieldSpec::number(
            FIELD_STATUS_HEIGHT,
            "Status Strip Height",
            f64::from(DEFAULT_STATUS_HEIGHT_PX),
            STATUS_HEIGHT_MIN,
            STATUS_HEIGHT_MAX,
            2.0,
        )
        .unit("px")
        .group("status")
        .semantic("layout")
        .order(4),
        EditorFieldSpec::number(
            FIELD_LRAIL_ICON_SIZE,
            "Lrail Icon Size",
            f64::from(DEFAULT_LRAIL_ICON_SIZE_PX),
            14.0,
            24.0,
            2.0,
        )
        .unit("px")
        .group("lrail")
        .semantic("typography")
        .order(4),
        EditorFieldSpec::number(
            FIELD_SIDEBAR_PADDING,
            "Sidebar Card Padding",
            f64::from(tokens::SPACING_S),
            4.0,
            20.0,
            2.0,
        )
        .unit("px")
        .group("sidebar")
        .semantic("spacing")
        .order(5),
        EditorFieldSpec::number(
            FIELD_SIDEBAR_GAP,
            "Sidebar List Gap",
            f64::from(DEFAULT_SIDEBAR_GAP_PX),
            2.0,
            16.0,
            2.0,
        )
        .unit("px")
        .group("sidebar")
        .semantic("spacing")
        .order(6),
        EditorFieldSpec::number(
            FIELD_SIDEBAR_REPO_ICON_SIZE,
            "Repo Icon Size",
            f64::from(DEFAULT_SIDEBAR_REPO_ICON_SIZE_PX),
            SIDEBAR_REPO_ICON_SIZE_MIN,
            SIDEBAR_REPO_ICON_SIZE_MAX,
            1.0,
        )
        .unit("px")
        .group("sidebar")
        .semantic("layout")
        .order(7),
        EditorFieldSpec::boolean(FIELD_SHOW_NOW_LINE, "Show Lane Now Line", true)
            .group("sidebar")
            .semantic("display")
            .order(8),
        EditorFieldSpec::boolean(FIELD_SHOW_BRANCH_META, "Show Lane Git Meta", true)
            .group("sidebar")
            .semantic("display")
            .order(9),
        EditorFieldSpec::number(
            FIELD_TERMINAL_FONT_SIZE,
            "Terminal Font Size",
            f64::from(DEFAULT_TERMINAL_FONT_SIZE_PX),
            TERMINAL_FONT_SIZE_MIN,
            TERMINAL_FONT_SIZE_MAX,
            0.5,
        )
        .unit("px")
        .group("terminal")
        .semantic("typography")
        .order(10),
        EditorFieldSpec::number(
            FIELD_CHAT_STATUS_MAX_CHARS,
            "Chat Status / Now Max Length",
            DEFAULT_CHAT_STATUS_MAX_CHARS as f64,
            CHAT_MAX_CHARS_MIN,
            CHAT_MAX_CHARS_MAX,
            4.0,
        )
        .unit("chars")
        .group("chat")
        .semantic("typography")
        .order(11),
        EditorFieldSpec::number(
            FIELD_CHAT_ACTIVITY_MAX_CHARS,
            "Thinking / Tool One-Liner Max Length",
            DEFAULT_CHAT_ACTIVITY_MAX_CHARS as f64,
            CHAT_MAX_CHARS_MIN,
            CHAT_MAX_CHARS_MAX,
            4.0,
        )
        .unit("chars")
        .group("chat")
        .semantic("typography")
        .order(12),
        rhythm_number(
            FIELD_RHYTHM_BPM,
            "Rhythm BPM",
            DEFAULT_RHYTHM_BPM,
            (RHYTHM_BPM_MIN, RHYTHM_BPM_MAX, 0.5),
            "bpm",
            13,
        ),
        rhythm_number(
            FIELD_RHYTHM_BAND_SWEEP_BEATS,
            "Band Sweep Beats",
            DEFAULT_RHYTHM_BAND_SWEEP_BEATS,
            (RHYTHM_SWEEP_BEATS_MIN, RHYTHM_BEATS_MAX, 0.5),
            "beats",
            14,
        ),
        rhythm_number(
            FIELD_RHYTHM_BAND_REST_BEATS,
            "Band Rest Beats",
            DEFAULT_RHYTHM_BAND_REST_BEATS,
            (RHYTHM_REST_BEATS_MIN, RHYTHM_BEATS_MAX, 0.5),
            "beats",
            15,
        ),
        rhythm_number(
            FIELD_RHYTHM_BRANCH_SWEEP_BEATS,
            "Branch Sweep Beats",
            DEFAULT_RHYTHM_BRANCH_SWEEP_BEATS,
            (RHYTHM_SWEEP_BEATS_MIN, RHYTHM_BEATS_MAX, 0.5),
            "beats",
            16,
        ),
        rhythm_number(
            FIELD_RHYTHM_BRANCH_REST_BEATS,
            "Branch Rest Beats",
            DEFAULT_RHYTHM_BRANCH_REST_BEATS,
            (RHYTHM_REST_BEATS_MIN, RHYTHM_BEATS_MAX, 0.5),
            "beats",
            17,
        ),
        EditorFieldSpec::number(
            FIELD_RHYTHM_GRAVITY,
            "Rhythm Gravity (Settle -1 … Pull +1)",
            f64::from(DEFAULT_RHYTHM_GRAVITY),
            RHYTHM_GRAVITY_MIN,
            RHYTHM_GRAVITY_MAX,
            0.05,
        )
        .group("rhythm")
        .semantic("motion")
        .order(18),
        EditorFieldSpec::select(
            FIELD_RHYTHM_DIRECTION_X,
            "Rhythm Direction X",
            vec!["right".into(), "left".into()],
            "right",
        )
        .group("rhythm")
        .semantic("motion")
        .order(19),
        EditorFieldSpec::select(
            FIELD_RHYTHM_DIRECTION_Y,
            "Rhythm Direction Y",
            vec!["down".into(), "up".into()],
            "down",
        )
        .group("rhythm")
        .semantic("motion")
        .order(20),
        EditorFieldSpec::number(
            FIELD_AMBIENT_SWEEP_OPACITY,
            "Ambient Sweep Light Opacity",
            f64::from(DEFAULT_AMBIENT_SWEEP_OPACITY),
            AMBIENT_SWEEP_OPACITY_MIN,
            AMBIENT_SWEEP_OPACITY_MAX,
            0.03,
        )
        .group("rhythm")
        .semantic("display")
        .order(21),
        EditorFieldSpec::number(
            FIELD_AMBIENT_GUIDE_OPACITY,
            "Ambient Guide Line Opacity",
            f64::from(DEFAULT_AMBIENT_GUIDE_OPACITY),
            AMBIENT_GUIDE_OPACITY_MIN,
            AMBIENT_GUIDE_OPACITY_MAX,
            0.02,
        )
        .group("rhythm")
        .semantic("display")
        .order(22),
        EditorFieldSpec::number(
            FIELD_UI_BUTTON_THICKNESS,
            "厚み",
            f64::from(DEFAULT_UI_BUTTON_THICKNESS),
            UI_BUTTON_THICKNESS_MIN,
            UI_BUTTON_THICKNESS_MAX,
            1.0,
        )
        .group("button")
        .semantic("layout")
        .order(23),
        EditorFieldSpec::readonly_text(
            FIELD_APP_VERSION,
            "App Version",
            format!("v{}", env!("CARGO_PKG_VERSION")),
        )
        .group("app")
        .semantic("info")
        .order(24),
    ]
}

/// `vp-rhythm` の拍・テンポのノブ（`number`、`group("rhythm")`、`semantic("motion")`）。
/// `range` は `(min, max, step)`。
fn rhythm_number(
    id: &str,
    label: &str,
    initial: f32,
    range: (f64, f64, f64),
    unit: &str,
    order: i64,
) -> EditorFieldSpec {
    let (min, max, step) = range;
    EditorFieldSpec::number(id, label, f64::from(initial), min, max, step)
        .unit(unit)
        .group("rhythm")
        .semantic("motion")
        .order(order)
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
            .knob_count(3)
            .children(vec![
                EditorTreeNode::new("vp-lrail", "lrail", "Lrail Navigation").knob_count(2),
                EditorTreeNode::new("vp-sidebar", "sidebar", "Sidebar Panel").knob_count(6),
                EditorTreeNode::new("vp-terminal", "terminal", "Terminal Console").knob_count(1),
                EditorTreeNode::new("vp-chat", "chat", "Main Chat Status").knob_count(2),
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
            ],
        ),
        (
            "vp-lrail",
            vec![FIELD_LRAIL_WIDTH.into(), FIELD_LRAIL_ICON_SIZE.into()],
        ),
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

/// Bind each advertised tree node to its live-tunable field IDs.
#[cfg(test)]
pub(crate) fn bind_vp_editor_tree_fields(core: &mut creo_ui_gpui::EditorHostCore) {
    core.set_tree(vp_editor_tree());
    for (node_id, field_ids) in vp_editor_node_bindings() {
        core.bind_node_fields(node_id, field_ids);
    }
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
        assert_eq!(tree[0].knob_count, 3);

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
}
