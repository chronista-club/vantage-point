//! Compact 48px 2-tier Lrail navigation bar with official Phosphor `CreoIcon` vector glyphs:
//! - Top tier (Agents): Lanes (with unread dot), World (with world-needs-you dot)
//! - Bottom tier (User Tools): Actions, Devices, Settings, plus sidebar fold toggle

use creo_ui_gpui::{
    CreoAppThemeExt, CreoIcon, CreoIconName, CreoIconSize, PresenceDot, PresenceState, logical_px,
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
pub(crate) const LRAIL_BUTTON_RADIUS_PX: f32 = tokens::RADIUS_M;
pub(crate) const LRAIL_BUTTON_GAP_PX: f32 = 6.0;
pub(crate) const LRAIL_BADGE_DOT_DIAMETER_PX: f32 = 7.0;
pub(crate) const LRAIL_BADGE_DOT_INSET_PX: f32 = 4.0;

pub(crate) fn section_icon(section: NavSection) -> CreoIconName {
    match section {
        NavSection::Lanes => CreoIconName::TreeStructure,
        NavSection::World => CreoIconName::GlobeHemisphereWest,
        NavSection::Actions => CreoIconName::Tray,
        NavSection::Devices => CreoIconName::PlugsConnected,
        NavSection::Settings => CreoIconName::GearSix,
    }
}

pub(crate) fn section_label(section: NavSection) -> &'static str {
    match section {
        NavSection::Lanes => "Lanes",
        NavSection::World => "World",
        NavSection::Actions => "Actions",
        NavSection::Devices => "Devices",
        NavSection::Settings => "Settings",
    }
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
    let theme = cx.creo_theme();
    let unread = shell.total_unread_lanes();
    let world_attention = world_has_attention(&shell.ui.sidebar_state);
    let icon_px = logical_px(metrics.lrail_icon_size);

    let nav_btn = |id: &'static str,
                   section: NavSection,
                   badge_dot: bool,
                   dot_id: &'static str,
                   cx: &mut Context<VpShell>| {
        let selected = shell.active_section == section;
        let label = section_label(section);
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
            .aria_label(SharedString::from(label))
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
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                shell.select_section(section, cx);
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

        btn.into_any_element()
    };

    let top_agents = div()
        .w_full()
        .flex()
        .flex_col()
        .items_center()
        .gap(logical_px(LRAIL_BUTTON_GAP_PX))
        .child(nav_btn(
            "lrail-lanes",
            NavSection::Lanes,
            unread > 0,
            "lrail-lanes-unread-dot",
            cx,
        ))
        .child(nav_btn(
            "lrail-world",
            NavSection::World,
            world_attention,
            "lrail-world-unread-dot",
            cx,
        ));

    let toggle_icon = if shell.sidebar_open {
        CreoIconName::SidebarLeft
    } else {
        CreoIconName::SidebarRight
    };
    let toggle_label = if shell.sidebar_open {
        "Collapse Sidebar"
    } else {
        "Expand Sidebar"
    };
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let focus_ring = to_rgba(theme.focus_ring_color);

    let toggle_btn = div()
        .id("lrail-toggle-sidebar")
        .role(Role::Button)
        .aria_label(toggle_label)
        .focusable()
        .tab_stop(true)
        .cursor_pointer()
        .w_full()
        .max_w(logical_px(LRAIL_BUTTON_SIZE_PX))
        .h(logical_px(LRAIL_BUTTON_SIZE_PX))
        .rounded(logical_px(LRAIL_BUTTON_RADIUS_PX))
        .border_1()
        .border_color(to_rgba(theme.surface_border).alpha(0.0))
        .flex()
        .items_center()
        .justify_center()
        .hover(move |s| s.bg(hover_bg))
        .focus_visible(move |s| s.border_2().border_color(focus_ring))
        .on_click(cx.listener(|shell, _ev, _win, cx| {
            shell.toggle_sidebar(cx);
        }))
        .child(
            CreoIcon::new(toggle_icon)
                .size(CreoIconSize::Custom(icon_px))
                .color(to_rgba(theme.text_secondary)),
        );

    let bottom_tools = div()
        .w_full()
        .flex()
        .flex_col()
        .items_center()
        .gap(logical_px(LRAIL_BUTTON_GAP_PX))
        .child(nav_btn(
            "lrail-actions",
            NavSection::Actions,
            false,
            "lrail-actions-dot",
            cx,
        ))
        .child(nav_btn(
            "lrail-devices",
            NavSection::Devices,
            false,
            "lrail-devices-dot",
            cx,
        ))
        .child(nav_btn(
            "lrail-settings",
            NavSection::Settings,
            false,
            "lrail-settings-dot",
            cx,
        ))
        .child(
            div()
                .w_full()
                .max_w(logical_px(LRAIL_BUTTON_SIZE_PX))
                .h(logical_px(1.0))
                .my(logical_px(2.0))
                .bg(to_rgba(theme.surface_border_subtle)),
        )
        .child(toggle_btn);

    div()
        .size_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_between()
        .py(logical_px(tokens::SPACING_S))
        .px(logical_px(tokens::SPACING_XS))
        .bg(to_rgba(theme.surface_bg_subtle))
        .border_r_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .child(top_agents)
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
        assert_eq!(
            section_icon(NavSection::World),
            CreoIconName::GlobeHemisphereWest
        );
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
}
