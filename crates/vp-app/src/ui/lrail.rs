//! Compact 48px 2-tier Lrail navigation bar with official Phosphor `CreoIcon` vector glyphs:
//! - Top tier: Lanes (with unread dot), Machine (`NavSection::World`, with world-needs-you dot)
//! - Bottom tier (User Tools): Actions, Devices, Settings
//!
//! Left sidebar fold toggle lives in the unified `CreoTitlebar`.

use creo_ui_gpui::{
    CreoIcon, CreoIconName, CreoIconSize, PresenceDot, PresenceState, logical_px,
    readable_brand_text, to_rgba, tokens,
};
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement, Role, SharedString,
    StatefulInteractiveElement, Styled, div,
};

use super::editor_host::EditorMetrics;
use super::{NavSection, VpShell};
use crate::pane::SidebarState;

pub(crate) const LRAIL_BUTTON_SIZE_PX: f32 = 36.0;
pub(crate) const LRAIL_BUTTON_RADIUS_PX: f32 = tokens::RADIUS_S;
pub(crate) const LRAIL_BUTTON_GAP_PX: f32 = 6.0;
pub(crate) const LRAIL_BADGE_DOT_DIAMETER_PX: f32 = 7.0;
pub(crate) const LRAIL_BADGE_DOT_INSET_PX: f32 = 4.0;

pub(crate) const LRAIL_TOP_TIER: &[NavSection] = &[NavSection::Lanes, NavSection::World];
pub(crate) const LRAIL_BOTTOM_TIER: &[NavSection] = &[
    NavSection::Actions,
    NavSection::Devices,
    NavSection::Settings,
];

#[must_use]
pub(crate) const fn lrail_tiers() -> [&'static [NavSection]; 2] {
    [LRAIL_TOP_TIER, LRAIL_BOTTOM_TIER]
}

pub(crate) fn section_icon(section: NavSection) -> CreoIconName {
    match section {
        NavSection::Lanes => CreoIconName::TreeStructure,
        NavSection::World => CreoIconName::Devices,
        NavSection::Actions => CreoIconName::Tray,
        NavSection::Devices => CreoIconName::PlugsConnected,
        NavSection::Settings => CreoIconName::GearSix,
    }
}

pub(crate) fn section_label(section: NavSection) -> &'static str {
    match section {
        NavSection::Lanes => "Lanes",
        NavSection::World => "Machine",
        NavSection::Actions => "Actions",
        NavSection::Devices => "Devices",
        NavSection::Settings => "Settings",
    }
}

#[must_use]
pub(crate) const fn section_shortcut_keystroke(
    section: NavSection,
    is_macos: bool,
) -> &'static str {
    match (section, is_macos) {
        (NavSection::Lanes, true) => "cmd-shift-l",
        (NavSection::World, true) => "cmd-shift-m",
        (NavSection::Actions, true) => "cmd-shift-a",
        (NavSection::Devices, true) => "cmd-shift-d",
        (NavSection::Settings, true) => "cmd-,",
        (NavSection::Lanes, false) => "alt-shift-l",
        (NavSection::World, false) => "alt-shift-m",
        (NavSection::Actions, false) => "alt-shift-a",
        (NavSection::Devices, false) => "alt-shift-d",
        (NavSection::Settings, false) => "ctrl-,",
    }
}

#[must_use]
pub(crate) const fn section_shortcut_hint(section: NavSection, is_macos: bool) -> &'static str {
    match (section, is_macos) {
        (NavSection::Lanes, true) => "⇧⌘L",
        (NavSection::World, true) => "⇧⌘M",
        (NavSection::Actions, true) => "⇧⌘A",
        (NavSection::Devices, true) => "⇧⌘D",
        (NavSection::Settings, true) => "⌘,",
        (NavSection::Lanes, false) => "⇧Alt+L",
        (NavSection::World, false) => "⇧Alt+M",
        (NavSection::Actions, false) => "⇧Alt+A",
        (NavSection::Devices, false) => "⇧Alt+D",
        (NavSection::Settings, false) => "Ctrl+,",
    }
}

#[must_use]
pub(crate) fn section_aria_label(section: NavSection, is_macos: bool) -> String {
    let label = section_label(section);
    let hint = match (section, is_macos) {
        (NavSection::Lanes, false) => "Alt+Shift+L",
        (NavSection::World, false) => "Alt+Shift+M",
        (NavSection::Actions, false) => "Alt+Shift+A",
        (NavSection::Devices, false) => "Alt+Shift+D",
        _ => section_shortcut_hint(section, is_macos),
    };
    format!("{label} ({hint})")
}

pub(crate) fn world_has_attention(state: &SidebarState) -> bool {
    let Some(world_path) = state.activity.world_path.as_deref() else {
        return false;
    };
    let Some(lanes) = state.lanes_by_repo.get(world_path) else {
        return false;
    };
    lanes.iter().any(|lane| {
        let addr = lane.address.key();
        if state.awaiting_input.get(&addr).copied().unwrap_or(false) {
            return true;
        }
        lane.sessions.as_ref().is_some_and(|reg| {
            reg.sessions
                .iter()
                .any(|s| s.progress.as_ref().is_some_and(|p| p.phase == "requesting"))
        })
    })
}

pub(crate) fn render_lrail(
    shell: &VpShell,
    metrics: EditorMetrics,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let unread = shell.total_unread_lanes();
    let world_attention = world_has_attention(&shell.ui.sidebar_state);
    let icon_px = logical_px(metrics.lrail_icon_size);
    let is_macos = cfg!(target_os = "macos");
    let show_hints = shell.ui.settings.show_shortcut_hints_enabled();

    let nav_btn = |id: &'static str,
                   section: NavSection,
                   badge_dot: bool,
                   dot_id: &'static str,
                   cx: &mut Context<VpShell>| {
        let selected = if shell.settings_panel.is_open() {
            section == NavSection::Settings
        } else {
            shell.active_section == section
        };
        let aria_label = section_aria_label(section, is_macos);
        let icon_name = section_icon(section);

        let (bg, border, icon_color) = if selected {
            (
                to_rgba(theme.brand_primary_subtle),
                to_rgba(theme.brand_primary),
                readable_brand_text(&theme, theme.brand_primary_subtle),
            )
        } else {
            (
                to_rgba(theme.surface_surface).alpha(0.0),
                to_rgba(theme.surface_border).alpha(0.0),
                to_rgba(theme.text_secondary),
            )
        };
        let hover_bg = to_rgba(theme.surface_bg_emphasis);
        let focus_ring = to_rgba(theme.focus_ring_color);

        let mut btn = div()
            .relative()
            .id(id)
            .role(Role::Button)
            .aria_label(SharedString::from(aria_label))
            .focusable()
            .tab_stop(true)
            .cursor_pointer()
            .w_full()
            .max_w(logical_px(LRAIL_BUTTON_SIZE_PX))
            .h(logical_px(LRAIL_BUTTON_SIZE_PX))
            .rounded(logical_px(LRAIL_BUTTON_RADIUS_PX))
            .bg(bg)
            .border_1()
            .border_color(border)
            .flex()
            .items_center()
            .justify_center()
            .hover(move |s| if selected { s } else { s.bg(hover_bg) })
            .focus_visible(move |s| s.border_2().border_color(focus_ring))
            .on_click(cx.listener(move |shell, _ev, win, cx| {
                if section == NavSection::Settings {
                    shell.open_settings(win, cx);
                } else {
                    shell.select_section(section, cx);
                }
            }))
            .child(
                CreoIcon::new(icon_name)
                    .size(CreoIconSize::Custom(icon_px))
                    .color(icon_color),
            );

        if badge_dot {
            btn = btn.child(
                div()
                    .absolute()
                    .top(logical_px(LRAIL_BADGE_DOT_INSET_PX))
                    .right(logical_px(LRAIL_BADGE_DOT_INSET_PX))
                    .child(
                        PresenceDot::new(dot_id, PresenceState::Grace)
                            .diameter(LRAIL_BADGE_DOT_DIAMETER_PX),
                    ),
            );
        }

        if show_hints {
            let hint_color = if selected {
                readable_brand_text(&theme, theme.surface_bg_subtle)
            } else {
                to_rgba(theme.text_tertiary)
            };
            div()
                .w_full()
                .overflow_hidden()
                .flex()
                .flex_col()
                .items_center()
                .gap(logical_px(1.5))
                .child(btn)
                .child(
                    div()
                        .id(SharedString::from(format!("{id}-hint")))
                        .cursor_pointer()
                        .text_size(logical_px(9.0))
                        .line_height(logical_px(10.0))
                        .whitespace_nowrap()
                        .text_color(hint_color)
                        .on_click(cx.listener(move |shell, _ev, win, cx| {
                            if section == NavSection::Settings {
                                shell.open_settings(win, cx);
                            } else {
                                shell.select_section(section, cx);
                            }
                        }))
                        .child(section_shortcut_hint(section, is_macos)),
                )
                .into_any_element()
        } else {
            btn.into_any_element()
        }
    };

    let render_section = |section: NavSection, cx: &mut Context<VpShell>| match section {
        NavSection::Lanes => nav_btn(
            "lrail-lanes",
            NavSection::Lanes,
            unread > 0,
            "lrail-lanes-unread-dot",
            cx,
        ),
        NavSection::World => nav_btn(
            "lrail-world",
            NavSection::World,
            world_attention,
            "lrail-world-unread-dot",
            cx,
        ),
        NavSection::Actions => nav_btn(
            "lrail-actions",
            NavSection::Actions,
            false,
            "lrail-actions-dot",
            cx,
        ),
        NavSection::Devices => nav_btn(
            "lrail-devices",
            NavSection::Devices,
            false,
            "lrail-devices-dot",
            cx,
        ),
        NavSection::Settings => nav_btn(
            "lrail-settings",
            NavSection::Settings,
            false,
            "lrail-settings-dot",
            cx,
        ),
    };

    let tier_column = |sections: &[NavSection], cx: &mut Context<VpShell>| {
        let mut col = div()
            .w_full()
            .flex()
            .flex_col()
            .items_center()
            .gap(logical_px(LRAIL_BUTTON_GAP_PX));
        for &section in sections {
            col = col.child(render_section(section, cx));
        }
        col
    };

    let [top_sections, bottom_sections] = lrail_tiers();
    let top_nav = tier_column(top_sections, cx);
    let bottom_tools = tier_column(bottom_sections, cx);

    div()
        .size_full()
        .overflow_hidden()
        .flex()
        .flex_col()
        .items_center()
        .justify_between()
        .gap(logical_px(LRAIL_BUTTON_GAP_PX))
        .py(logical_px(tokens::SPACING_S))
        .px(logical_px(tokens::SPACING_XS))
        .bg(to_rgba(theme.surface_bg_subtle))
        .border_r_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .child(top_nav)
        .child(bottom_tools)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon_wire::LaneInfo;

    #[test]
    fn every_nav_section_maps_to_distinct_vector_icon() {
        let all = [
            NavSection::Lanes,
            NavSection::World,
            NavSection::Actions,
            NavSection::Devices,
            NavSection::Settings,
        ];
        let icons: std::collections::HashSet<CreoIconName> =
            all.iter().map(|&s| section_icon(s)).collect();
        assert_eq!(icons.len(), all.len());
    }

    #[test]
    fn nav_sections_map_to_official_phosphor_icons() {
        assert_eq!(section_icon(NavSection::Lanes), CreoIconName::TreeStructure);
        assert_eq!(section_icon(NavSection::World), CreoIconName::Devices);
        assert_eq!(section_icon(NavSection::Actions), CreoIconName::Tray);
        assert_eq!(
            section_icon(NavSection::Devices),
            CreoIconName::PlugsConnected
        );
        assert_eq!(section_icon(NavSection::Settings), CreoIconName::GearSix);
    }

    #[test]
    fn compact_square_button_metrics_match_golden_ratio() {
        assert_eq!(LRAIL_BUTTON_SIZE_PX, 36.0);
        assert_eq!(LRAIL_BUTTON_RADIUS_PX, 8.0);
        assert_eq!(LRAIL_BUTTON_GAP_PX, 6.0);
        assert_eq!(LRAIL_BADGE_DOT_DIAMETER_PX, 7.0);
        assert_eq!(LRAIL_BADGE_DOT_INSET_PX, 4.0);
    }

    #[test]
    fn world_attention_detects_awaiting_input_and_requesting_phase() {
        let mut state = SidebarState::default();
        assert!(!world_has_attention(&state));

        state.activity.world_path = Some("/world".into());
        let lane: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "world", "name": "lead", "key": "world/lane/lead"},
            "state": "running",
            "sessions": {"root": 1, "focused": 1, "sessions": [
                {"key": 1, "agent": "claude", "mode": "gui", "progress": {"phase": "waiting", "now": null, "error": false}}
            ]}
        }))
        .unwrap();
        state.lanes_by_repo.insert("/world".into(), vec![lane]);
        assert!(!world_has_attention(&state));

        state.awaiting_input.insert("world/lane/lead".into(), true);
        assert!(world_has_attention(&state));

        state.awaiting_input.clear();
        let req_lane: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "world", "name": "lead", "key": "world/lane/lead"},
            "state": "running",
            "sessions": {"root": 1, "focused": 1, "sessions": [
                {"key": 1, "agent": "claude", "mode": "gui", "progress": {"phase": "requesting", "now": "waiting approval", "error": false}}
            ]}
        }))
        .unwrap();
        state.lanes_by_repo.insert("/world".into(), vec![req_lane]);
        assert!(world_has_attention(&state));
    }

    #[test]
    fn lrail_uses_two_tier_layout_matching_nav_section_order() {
        let [top, bottom] = lrail_tiers();
        assert_eq!(top, &[NavSection::Lanes, NavSection::World]);
        assert_eq!(
            bottom,
            &[
                NavSection::Actions,
                NavSection::Devices,
                NavSection::Settings
            ]
        );

        let flattened: Vec<usize> = lrail_tiers()
            .into_iter()
            .flatten()
            .map(|section| section.order())
            .collect();
        assert_eq!(flattened, vec![0, 1, 2, 3, 4]);
    }

    /// 内部名は `World` のまま、画面に出る名前・鍵・アイコンは `Machine`（Decision `mem_1CiNFuBxzWdqt95HPmEXhi`）。
    #[test]
    fn world_section_is_presented_as_machine() {
        let section = NavSection::World;
        assert_eq!(section_label(section), "Machine");
        assert_eq!(section_shortcut_keystroke(section, true), "cmd-shift-m");
        assert_eq!(section_shortcut_keystroke(section, false), "alt-shift-m");
        assert_eq!(section_aria_label(section, true), "Machine (⇧⌘M)");
        assert_eq!(section_aria_label(section, false), "Machine (Alt+Shift+M)");
        assert!(matches!(section_icon(section), CreoIconName::Devices));
    }

    #[test]
    fn section_shortcut_hints_and_aria_labels_cover_all_sections_per_platform() {
        let all = [
            NavSection::Lanes,
            NavSection::World,
            NavSection::Actions,
            NavSection::Devices,
            NavSection::Settings,
        ];

        assert_eq!(section_shortcut_hint(NavSection::Lanes, true), "⇧⌘L");
        assert_eq!(section_shortcut_hint(NavSection::World, true), "⇧⌘M");
        assert_eq!(section_shortcut_hint(NavSection::Actions, true), "⇧⌘A");
        assert_eq!(section_shortcut_hint(NavSection::Devices, true), "⇧⌘D");
        assert_eq!(section_shortcut_hint(NavSection::Settings, true), "⌘,");

        assert_eq!(section_shortcut_hint(NavSection::Lanes, false), "⇧Alt+L");
        assert_eq!(section_shortcut_hint(NavSection::World, false), "⇧Alt+M");
        assert_eq!(section_shortcut_hint(NavSection::Actions, false), "⇧Alt+A");
        assert_eq!(section_shortcut_hint(NavSection::Devices, false), "⇧Alt+D");
        assert_eq!(section_shortcut_hint(NavSection::Settings, false), "Ctrl+,");

        assert_eq!(section_aria_label(NavSection::Lanes, true), "Lanes (⇧⌘L)");
        assert_eq!(
            section_aria_label(NavSection::Settings, true),
            "Settings (⌘,)"
        );
        assert_eq!(
            section_aria_label(NavSection::Lanes, false),
            "Lanes (Alt+Shift+L)"
        );
        assert_eq!(
            section_aria_label(NavSection::Settings, false),
            "Settings (Ctrl+,)"
        );

        for is_macos in [true, false] {
            let hints: std::collections::HashSet<&str> = all
                .iter()
                .map(|&s| section_shortcut_hint(s, is_macos))
                .collect();
            let keys: std::collections::HashSet<&str> = all
                .iter()
                .map(|&s| section_shortcut_keystroke(s, is_macos))
                .collect();
            assert_eq!(hints.len(), all.len());
            assert_eq!(keys.len(), all.len());
        }
    }
}
