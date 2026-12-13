//! Live Editor Link (`vp-app#0`) integration via `creo_ui_gpui::CreoEditorHost`.
//!
//! Exposes key shell layout & density knobs to `creo-inspector` and ROTO-CONTROL
//! over the daemon's `/link` WebSocket surface (`vp_paths::default_daemon_port()`).

use creo_ui_gpui::{
    CreoAppEditorExt, CreoEditorHost, EditorFieldSpec, EditorLinkConfig, EditorMode,
    EditorTreeNode, tokens,
};
use gpui::{AppContext, Context, Entity};

pub const VP_EDITOR_APP_NAME: &str = "Vantage Point";
pub const VP_EDITOR_SURFACE_ID: &str = "vp-app#0";

pub const FIELD_LRAIL_WIDTH: &str = "shell.lrail.width";
pub const FIELD_SIDEBAR_WIDTH: &str = "shell.sidebar.width";
pub const FIELD_STATUS_HEIGHT: &str = "status.height";
pub const FIELD_SIDEBAR_PADDING: &str = "sidebar.card.padding";
pub const FIELD_SIDEBAR_GAP: &str = "sidebar.list.gap";
pub const FIELD_LRAIL_ICON_SIZE: &str = "lrail.icon.size";
pub const FIELD_SHOW_NOW_LINE: &str = "sidebar.show.now_line";
pub const FIELD_SHOW_BRANCH_META: &str = "sidebar.show.branch_meta";
pub const FIELD_TERMINAL_FONT_SIZE: &str = "terminal.font_size";
pub const FIELD_CHAT_STATUS_MAX_CHARS: &str = "chat.status.max_chars";
pub const FIELD_CHAT_ACTIVITY_MAX_CHARS: &str = "chat.activity.max_chars";
pub const FIELD_AMBIENT_SWEEP_SPEED: &str = "ambient.sweep.speed";
pub const FIELD_AMBIENT_SWEEP_OPACITY: &str = "ambient.sweep.opacity";
pub const FIELD_AMBIENT_GUIDE_OPACITY: &str = "ambient.guide.opacity";
pub const FIELD_APP_VERSION: &str = "app.version";

pub const DEFAULT_LRAIL_WIDTH_PX: f32 = 48.0;
pub const DEFAULT_SIDEBAR_WIDTH_PX: f32 = 304.0;
pub const DEFAULT_STATUS_HEIGHT_PX: f32 = 38.0;
pub const DEFAULT_LRAIL_ICON_SIZE_PX: f32 = 20.0;
pub const DEFAULT_SIDEBAR_GAP_PX: f32 = 6.0;
pub const DEFAULT_TERMINAL_FONT_SIZE_PX: f32 = crate::terminal::view::DEFAULT_TERMINAL_FONT_SIZE_PX;
pub const DEFAULT_CHAT_STATUS_MAX_CHARS: usize = 64;
pub const DEFAULT_CHAT_ACTIVITY_MAX_CHARS: usize = 112;
pub const DEFAULT_AMBIENT_SWEEP_SPEED: f32 = 2.3;
pub const DEFAULT_AMBIENT_SWEEP_OPACITY: f32 = 0.83;
pub const DEFAULT_AMBIENT_GUIDE_OPACITY: f32 = 0.68;

pub const LRAIL_WIDTH_MIN: f64 = 40.0;
pub const LRAIL_WIDTH_MAX: f64 = 96.0;
pub const SIDEBAR_WIDTH_MIN: f64 = 200.0;
pub const SIDEBAR_WIDTH_MAX: f64 = 520.0;
pub const STATUS_HEIGHT_MIN: f64 = 28.0;
pub const STATUS_HEIGHT_MAX: f64 = 56.0;
pub const TERMINAL_FONT_SIZE_MIN: f64 = crate::terminal::view::TERMINAL_FONT_SIZE_MIN;
pub const TERMINAL_FONT_SIZE_MAX: f64 = crate::terminal::view::TERMINAL_FONT_SIZE_MAX;
pub const CHAT_MAX_CHARS_MIN: f64 = 16.0;
pub const CHAT_MAX_CHARS_MAX: f64 = 240.0;
pub const AMBIENT_SPEED_MIN: f64 = 0.1;
pub const AMBIENT_SPEED_MAX: f64 = 3.0;
pub const AMBIENT_SWEEP_OPACITY_MIN: f64 = 0.05;
pub const AMBIENT_SWEEP_OPACITY_MAX: f64 = 1.0;
pub const AMBIENT_GUIDE_OPACITY_MIN: f64 = 0.0;
pub const AMBIENT_GUIDE_OPACITY_MAX: f64 = 1.0;

/// Live layout & display values sampled from [`CreoEditorHost`] during `VpShell::render`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct EditorMetrics {
    pub(crate) lrail_width: f32,
    pub(crate) sidebar_width: f32,
    pub(crate) status_height: f32,
    pub(crate) card_padding: f32,
    pub(crate) list_gap: f32,
    pub(crate) lrail_icon_size: f32,
    pub(crate) show_now_line: bool,
    pub(crate) show_branch_meta: bool,
    pub(crate) terminal_font_size: f32,
    pub(crate) chat_status_max_chars: usize,
    pub(crate) chat_activity_max_chars: usize,
    pub(crate) ambient_sweep_speed: f32,
    pub(crate) ambient_sweep_opacity: f32,
    pub(crate) ambient_guide_opacity: f32,
}

impl Default for EditorMetrics {
    fn default() -> Self {
        Self {
            lrail_width: DEFAULT_LRAIL_WIDTH_PX,
            sidebar_width: DEFAULT_SIDEBAR_WIDTH_PX,
            status_height: DEFAULT_STATUS_HEIGHT_PX,
            card_padding: tokens::SPACING_S,
            list_gap: DEFAULT_SIDEBAR_GAP_PX,
            lrail_icon_size: DEFAULT_LRAIL_ICON_SIZE_PX,
            show_now_line: true,
            show_branch_meta: true,
            terminal_font_size: DEFAULT_TERMINAL_FONT_SIZE_PX,
            chat_status_max_chars: DEFAULT_CHAT_STATUS_MAX_CHARS,
            chat_activity_max_chars: DEFAULT_CHAT_ACTIVITY_MAX_CHARS,
            ambient_sweep_speed: DEFAULT_AMBIENT_SWEEP_SPEED,
            ambient_sweep_opacity: DEFAULT_AMBIENT_SWEEP_OPACITY,
            ambient_guide_opacity: DEFAULT_AMBIENT_GUIDE_OPACITY,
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
pub(crate) fn vp_editor_fields(initial_sidebar_width: f32) -> Vec<EditorFieldSpec> {
    let clamped_sidebar =
        f64::from(initial_sidebar_width).clamp(SIDEBAR_WIDTH_MIN, SIDEBAR_WIDTH_MAX);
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
        .order(3),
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
        EditorFieldSpec::boolean(FIELD_SHOW_NOW_LINE, "Show Lane Now Line", true)
            .group("sidebar")
            .semantic("display")
            .order(7),
        EditorFieldSpec::boolean(FIELD_SHOW_BRANCH_META, "Show Lane Git Meta", true)
            .group("sidebar")
            .semantic("display")
            .order(8),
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
        .order(9),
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
        .order(10),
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
        .order(11),
        EditorFieldSpec::number(
            FIELD_AMBIENT_SWEEP_SPEED,
            "Ambient Sweep Speed",
            f64::from(DEFAULT_AMBIENT_SWEEP_SPEED),
            AMBIENT_SPEED_MIN,
            AMBIENT_SPEED_MAX,
            0.1,
        )
        .unit("x")
        .group("ambient")
        .semantic("motion")
        .order(12),
        EditorFieldSpec::number(
            FIELD_AMBIENT_SWEEP_OPACITY,
            "Ambient Sweep Light Opacity",
            f64::from(DEFAULT_AMBIENT_SWEEP_OPACITY),
            AMBIENT_SWEEP_OPACITY_MIN,
            AMBIENT_SWEEP_OPACITY_MAX,
            0.03,
        )
        .group("ambient")
        .semantic("display")
        .order(13),
        EditorFieldSpec::number(
            FIELD_AMBIENT_GUIDE_OPACITY,
            "Ambient Guide Line Opacity",
            f64::from(DEFAULT_AMBIENT_GUIDE_OPACITY),
            AMBIENT_GUIDE_OPACITY_MIN,
            AMBIENT_GUIDE_OPACITY_MAX,
            0.02,
        )
        .group("ambient")
        .semantic("display")
        .order(14),
        EditorFieldSpec::readonly_text(
            FIELD_APP_VERSION,
            "App Version",
            format!("v{}", env!("CARGO_PKG_VERSION")),
        )
        .group("app")
        .semantic("info")
        .order(15),
    ]
}

/// Component tree advertised to `creo-inspector` for node-level selection.
pub(crate) fn vp_editor_tree() -> Vec<EditorTreeNode> {
    vec![
        EditorTreeNode::new("vp-shell", "shell", "Vantage Point Shell")
            .knob_count(2)
            .children(vec![
                EditorTreeNode::new("vp-lrail", "lrail", "Lrail Navigation").knob_count(2),
                EditorTreeNode::new("vp-sidebar", "sidebar", "Sidebar Panel").knob_count(5),
                EditorTreeNode::new("vp-terminal", "terminal", "Terminal Console").knob_count(1),
                EditorTreeNode::new("vp-chat", "chat", "Main Chat Status").knob_count(2),
                EditorTreeNode::new("vp-ambient", "ambient", "Ambient Guide & Sweep").knob_count(3),
                EditorTreeNode::new("vp-status-strip", "status", "Status Strip").knob_count(1),
            ]),
    ]
}

/// Bind each advertised tree node to its live-tunable field IDs.
#[cfg(test)]
pub(crate) fn bind_vp_editor_tree_fields(core: &mut creo_ui_gpui::EditorHostCore) {
    core.set_tree(vp_editor_tree());
    core.bind_node_fields(
        "vp-shell",
        vec![FIELD_LRAIL_WIDTH.into(), FIELD_SIDEBAR_WIDTH.into()],
    );
    core.bind_node_fields(
        "vp-lrail",
        vec![FIELD_LRAIL_WIDTH.into(), FIELD_LRAIL_ICON_SIZE.into()],
    );
    core.bind_node_fields(
        "vp-sidebar",
        vec![
            FIELD_SIDEBAR_WIDTH.into(),
            FIELD_SIDEBAR_PADDING.into(),
            FIELD_SIDEBAR_GAP.into(),
            FIELD_SHOW_NOW_LINE.into(),
            FIELD_SHOW_BRANCH_META.into(),
        ],
    );
    core.bind_node_fields("vp-terminal", vec![FIELD_TERMINAL_FONT_SIZE.into()]);
    core.bind_node_fields(
        "vp-chat",
        vec![
            FIELD_CHAT_STATUS_MAX_CHARS.into(),
            FIELD_CHAT_ACTIVITY_MAX_CHARS.into(),
        ],
    );
    core.bind_node_fields(
        "vp-ambient",
        vec![
            FIELD_AMBIENT_SWEEP_SPEED.into(),
            FIELD_AMBIENT_SWEEP_OPACITY.into(),
            FIELD_AMBIENT_GUIDE_OPACITY.into(),
        ],
    );
    core.bind_node_fields("vp-status-strip", vec![FIELD_STATUS_HEIGHT.into()]);
}

fn clamp_chat_max_chars(raw: f32, default: usize) -> usize {
    if !raw.is_finite() {
        return default;
    }
    raw.round()
        .clamp(CHAT_MAX_CHARS_MIN as f32, CHAT_MAX_CHARS_MAX as f32) as usize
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
        status_height: core
            .get_f32(FIELD_STATUS_HEIGHT, defaults.status_height)
            .clamp(STATUS_HEIGHT_MIN as f32, STATUS_HEIGHT_MAX as f32),
        card_padding: core
            .get_f32(FIELD_SIDEBAR_PADDING, defaults.card_padding)
            .clamp(4.0, 20.0),
        list_gap: core
            .get_f32(FIELD_SIDEBAR_GAP, defaults.list_gap)
            .clamp(2.0, 16.0),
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
        ambient_sweep_speed: core
            .get_f32(FIELD_AMBIENT_SWEEP_SPEED, defaults.ambient_sweep_speed)
            .clamp(AMBIENT_SPEED_MIN as f32, AMBIENT_SPEED_MAX as f32),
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
    cx: &mut Context<T>,
) -> Entity<CreoEditorHost> {
    let port = crate::daemon::default_daemon_port();
    let config = vp_editor_link_config(port);
    let fields = vp_editor_fields(initial_sidebar_width);

    let host = cx.new(|cx| {
        let mut host = CreoEditorHost::new(config, fields, cx);
        host.set_tree(vp_editor_tree(), cx);
        host.bind_node_fields(
            "vp-shell",
            vec![FIELD_LRAIL_WIDTH.into(), FIELD_SIDEBAR_WIDTH.into()],
        );
        host.bind_node_fields(
            "vp-lrail",
            vec![FIELD_LRAIL_WIDTH.into(), FIELD_LRAIL_ICON_SIZE.into()],
        );
        host.bind_node_fields(
            "vp-sidebar",
            vec![
                FIELD_SIDEBAR_WIDTH.into(),
                FIELD_SIDEBAR_PADDING.into(),
                FIELD_SIDEBAR_GAP.into(),
                FIELD_SHOW_NOW_LINE.into(),
                FIELD_SHOW_BRANCH_META.into(),
            ],
        );
        host.bind_node_fields("vp-terminal", vec![FIELD_TERMINAL_FONT_SIZE.into()]);
        host.bind_node_fields(
            "vp-chat",
            vec![
                FIELD_CHAT_STATUS_MAX_CHARS.into(),
                FIELD_CHAT_ACTIVITY_MAX_CHARS.into(),
            ],
        );
        host.bind_node_fields(
            "vp-ambient",
            vec![
                FIELD_AMBIENT_SWEEP_SPEED.into(),
                FIELD_AMBIENT_SWEEP_OPACITY.into(),
                FIELD_AMBIENT_GUIDE_OPACITY.into(),
            ],
        );
        host.bind_node_fields("vp-status-strip", vec![FIELD_STATUS_HEIGHT.into()]);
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
        assert_eq!(DEFAULT_AMBIENT_SWEEP_SPEED, 2.3);
        assert_eq!(DEFAULT_AMBIENT_SWEEP_OPACITY, 0.83);
        assert_eq!(DEFAULT_AMBIENT_GUIDE_OPACITY, 0.68);

        let d = EditorMetrics::default();
        assert_eq!(d.sidebar_width, 304.0);
        assert_eq!(d.status_height, 38.0);
        assert_eq!(d.lrail_icon_size, 20.0);
        assert_eq!(d.list_gap, 6.0);
        assert_eq!(d.chat_activity_max_chars, 112);
        assert_eq!(d.ambient_sweep_speed, 2.3);
        assert_eq!(d.ambient_sweep_opacity, 0.83);
        assert_eq!(d.ambient_guide_opacity, 0.68);

        let core = EditorHostCore::new(vp_editor_fields(DEFAULT_SIDEBAR_WIDTH_PX));
        let m = metrics_from_core(&core);
        assert_eq!(m.sidebar_width, 304.0);
        assert_eq!(m.status_height, 38.0);
        assert_eq!(m.lrail_icon_size, 20.0);
        assert_eq!(m.list_gap, 6.0);
        assert_eq!(m.chat_activity_max_chars, 112);
        assert_eq!(m.ambient_sweep_speed, 2.3);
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
}
