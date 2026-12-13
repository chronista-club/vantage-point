//! Unified desktop window titlebar (`CreoTitlebar`) for `VpShell`'s `up_edge`:
//! - Leading slot: `"Vantage Point"` title + Left Sidebar toggle (`[◧]`, `Cmd+[` / `Ctrl+[`)
//! - Center slot: Clickable active Lane quick pill (`[#1 · lead Vantage Point]`) opening `⌘K` switcher
//! - Trailing slot: Right Panel (Rrail drawer) toggle (`[◨]`, `Cmd+]` / `Ctrl+]`)
//! - Board controls intentionally remain in the Workspace header & Rrail bar.

use std::collections::HashMap;

use creo_ui_gpui::{
    CreoAppThemeExt, CreoIcon, CreoIconName, CreoIconSize, CreoTitlebar, CreoTitlebarButton,
    creo_titlebar_options, logical_px, to_rgba, tokens,
};
use gpui::{
    AnyElement, Context, CursorStyle, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Role, SharedString, StatefulInteractiveElement, Styled, TitlebarOptions, div,
};

use super::VpShell;
use super::devices_panel::{PinSettings, pin_number_of_target, restore_pin_settings};
use super::lanes_layers::display_repo_name;
use super::lanes_panel::{is_lane_needs_you, is_lane_working, is_sub_lane, render_lead_compass};
use super::midi_navigation::parse_hex_rgba;
use super::workspace::find_active_lane_in;
use crate::pane::SidebarState;

pub(crate) const VP_WINDOW_TITLE: &str = "Vantage Point";
pub(crate) const TITLEBAR_ID: &str = "vp-titlebar";
pub(crate) const TITLEBAR_TOGGLE_SIDEBAR_ID: &str = "titlebar-toggle-sidebar";
pub(crate) const TITLEBAR_ACTIVE_LANE_PILL_ID: &str = "titlebar-active-lane-pill";
pub(crate) const TITLEBAR_TOGGLE_RRAIL_ID: &str = "titlebar-toggle-rrail";

/// Platform-aware `gpui::TitlebarOptions` for the main Vantage Point window.
#[must_use]
pub(crate) fn vp_titlebar_options() -> TitlebarOptions {
    creo_titlebar_options(VP_WINDOW_TITLE)
}

#[must_use]
pub(crate) const fn sidebar_toggle_aria_label(open: bool, is_macos: bool) -> &'static str {
    match (open, is_macos) {
        (true, true) => "Collapse Sidebar (⌘[)",
        (false, true) => "Expand Sidebar (⌘[)",
        (true, false) => "Collapse Sidebar (Ctrl+[)",
        (false, false) => "Expand Sidebar (Ctrl+[)",
    }
}

#[must_use]
pub(crate) const fn rrail_toggle_aria_label(open: bool, is_macos: bool) -> &'static str {
    match (open, is_macos) {
        (true, true) => "Collapse Right Panel (⌘])",
        (false, true) => "Expand Right Panel (⌘])",
        (true, false) => "Collapse Right Panel (Ctrl+])",
        (false, false) => "Expand Right Panel (Ctrl+])",
    }
}

#[must_use]
pub(crate) const fn switcher_shortcut_hint(is_macos: bool) -> &'static str {
    if is_macos { "⌘K" } else { "Ctrl+K" }
}

/// Pure view model for the clickable active-lane pill centered in [`CreoTitlebar`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TitlebarLanePillModel {
    pub(crate) lane_label: String,
    pub(crate) repo_label: Option<String>,
    pub(crate) pin_number: Option<usize>,
    pub(crate) pin_color_hex: Option<String>,
    pub(crate) needs_you: bool,
    pub(crate) working: bool,
    pub(crate) has_active_lane: bool,
    /// active lane が root（Lead）lane か。地ラベルに `Compass` を添える。
    pub(crate) is_root_lane: bool,
    pub(crate) shortcut_hint: &'static str,
    pub(crate) aria_label: String,
}

/// Resolve the titlebar center pill label & pin metadata from current sidebar and pin state.
#[must_use]
pub(crate) fn resolve_titlebar_lane_pill(
    state: &SidebarState,
    ui_focused: &HashMap<String, u32>,
    wire_unread_counts: &HashMap<String, usize>,
    pins: &PinSettings,
    is_macos: bool,
) -> TitlebarLanePillModel {
    let shortcut_hint = switcher_shortcut_hint(is_macos);
    if !state.devices_active
        && let Some((repo_path, lane)) = find_active_lane_in(state)
    {
        let addr = lane.address.key();
        let repo_name = state
            .processes
            .iter()
            .find(|p| p.path == repo_path)
            .map(|p| p.name.trim())
            .filter(|name| !name.is_empty())
            .unwrap_or(lane.address.repo.trim());
        let pin_number = pin_number_of_target(pins, repo_path, &addr);
        let pin_color_hex = pin_number.and_then(|n| pins.colors.get(n - 1).cloned());
        // lane 名スロットは利用者が付けた session 名を優先する（Workspace ヘッダと同じ規則）。
        let lane_label = super::workspace::resolve_lane_custom_session_title(
            lane,
            ui_focused,
            &state.session_titles,
        )
        .unwrap_or_else(|| super::workspace::workspace_lane_label(&lane.address.name));
        let repo_display = display_repo_name(repo_name);
        let repo_label = (!repo_display.is_empty()).then_some(repo_display);
        let needs_you = is_lane_needs_you(state, wire_unread_counts, lane);
        let working = is_lane_working(lane);
        let aria_identity = match repo_label.as_deref() {
            Some(repo) => format!("{lane_label} ({repo})"),
            None => lane_label.clone(),
        };
        let aria_label = match pin_number {
            Some(num) => {
                format!("Active lane #{num} · {aria_identity} — Switch Lane ({shortcut_hint})")
            }
            None => format!("Active lane {aria_identity} — Switch Lane ({shortcut_hint})"),
        };
        return TitlebarLanePillModel {
            lane_label,
            repo_label,
            pin_number,
            pin_color_hex,
            needs_you,
            working,
            has_active_lane: true,
            is_root_lane: !is_sub_lane(lane),
            shortcut_hint,
            aria_label,
        };
    }

    TitlebarLanePillModel {
        lane_label: "Switch Lane…".to_string(),
        repo_label: None,
        pin_number: None,
        pin_color_hex: None,
        needs_you: false,
        working: false,
        has_active_lane: false,
        is_root_lane: false,
        shortcut_hint,
        aria_label: format!("Switch Lane ({shortcut_hint})"),
    }
}

fn render_active_lane_pill(
    shell: &VpShell,
    is_macos: bool,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let pins = restore_pin_settings(shell.runtime.midi_pins.borrow().value(), &theme);
    let model = resolve_titlebar_lane_pill(
        &shell.ui.sidebar_state,
        &shell.ui_focused_session,
        &shell.ui.wire_unread_counts,
        &pins,
        is_macos,
    );
    let switcher_open = shell.lane_switcher.open;

    let (bg, hover_bg, border_color) = if switcher_open {
        (
            to_rgba(theme.brand_primary_subtle),
            to_rgba(theme.brand_primary_subtle),
            to_rgba(theme.brand_primary),
        )
    } else if let Some(hex) = model.pin_color_hex.as_deref() {
        (
            to_rgba(theme.surface_surface),
            to_rgba(theme.surface_bg_emphasis),
            parse_hex_rgba(hex, 0.55),
        )
    } else {
        (
            to_rgba(theme.surface_surface),
            to_rgba(theme.surface_bg_emphasis),
            to_rgba(theme.surface_border_subtle),
        )
    };

    let mut pill = div()
        .id(TITLEBAR_ACTIVE_LANE_PILL_ID)
        .role(Role::Button)
        .aria_label(SharedString::from(model.aria_label))
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_click(cx.listener(|shell, _ev, win, cx| {
            shell.toggle_lane_switcher(win, cx);
        }))
        .h(logical_px(24.0))
        .max_w(logical_px(360.0))
        .min_w(logical_px(120.0))
        .px(logical_px(tokens::SPACING_S))
        .rounded(logical_px(tokens::RADIUS_S))
        .bg(bg)
        .border_1()
        .border_color(border_color)
        .cursor(CursorStyle::PointingHand)
        .hover(move |s| s.bg(hover_bg))
        .flex()
        .flex_row()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS));

    if let Some(pin_num) = model.pin_number {
        let pin_hex = model.pin_color_hex.as_deref().unwrap_or("#3b82f6");
        pill = pill
            .child(
                div()
                    .flex_shrink_0()
                    .px(logical_px(4.0))
                    .py(logical_px(1.0))
                    .rounded(logical_px(tokens::RADIUS_XS))
                    .bg(parse_hex_rgba(pin_hex, 0.2))
                    .border_1()
                    .border_color(parse_hex_rgba(pin_hex, 0.85))
                    .text_size(logical_px(10.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(to_rgba(theme.text_primary))
                    .child(SharedString::from(format!("#{pin_num}"))),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child("·"),
            );
    } else {
        pill = pill.child(
            CreoIcon::new(CreoIconName::Search)
                .size(CreoIconSize::Xs)
                .rgb(theme.text_tertiary),
        );
    }

    if model.needs_you || model.working {
        let dot_color = if model.needs_you {
            to_rgba(theme.semantic_warning)
        } else {
            to_rgba(theme.semantic_info)
        };
        pill = pill.child(
            div()
                .flex_shrink_0()
                .w(logical_px(6.0))
                .h(logical_px(6.0))
                .rounded(logical_px(999.0))
                .bg(dot_color),
        );
    }

    if model.has_active_lane {
        let mut label_row = div()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .flex_row()
            .items_center()
            .gap(logical_px(5.0))
            .child(
                div()
                    .min_w_0()
                    .flex_shrink(0.01)
                    .truncate()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(to_rgba(theme.text_primary))
                    .child(SharedString::from(model.lane_label)),
            );
        if model.is_root_lane || model.repo_label.is_some() {
            // 地ラベル（Repo 表示名）。root（Lead）lane は先頭に地側の `Compass` を添える
            let mut ground = div()
                .min_w_0()
                .flex_shrink(1.0)
                .flex()
                .items_center()
                .gap(logical_px(3.0));
            if model.is_root_lane {
                ground = ground.child(render_lead_compass(10.5, 1.0, &theme));
            }
            if let Some(repo_label) = model.repo_label {
                ground = ground.child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(logical_px(10.5))
                        .font_weight(FontWeight::NORMAL)
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(repo_label)),
                );
            }
            label_row = label_row.child(ground);
        }
        pill = pill.child(label_row);
    } else {
        pill = pill.child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .font_weight(FontWeight::NORMAL)
                .text_color(to_rgba(theme.text_secondary))
                .child(SharedString::from(model.lane_label)),
        );
    }

    if shell.ui.settings.show_shortcut_hints_enabled() {
        pill = pill.child(
            div()
                .flex_shrink_0()
                .px(logical_px(4.0))
                .py(logical_px(1.0))
                .rounded(logical_px(tokens::RADIUS_XS))
                .bg(to_rgba(theme.surface_bg_subtle))
                .border_1()
                .border_color(to_rgba(theme.surface_border_subtle))
                .text_size(logical_px(10.0))
                .text_color(to_rgba(theme.text_tertiary))
                .child(model.shortcut_hint),
        );
    }

    pill.into_any_element()
}

pub(crate) fn render_titlebar(shell: &VpShell, cx: &mut Context<VpShell>) -> AnyElement {
    let is_macos = cfg!(target_os = "macos");

    let left_sidebar_toggle =
        CreoTitlebarButton::new(TITLEBAR_TOGGLE_SIDEBAR_ID, CreoIconName::SidebarLeft)
            .active(shell.sidebar_open)
            .aria_label(sidebar_toggle_aria_label(shell.sidebar_open, is_macos))
            .on_click(cx.listener(|shell, _ev, _win, cx| {
                shell.toggle_sidebar(cx);
            }));

    let active_lane_pill = render_active_lane_pill(shell, is_macos, cx);

    let right_rrail_toggle =
        CreoTitlebarButton::new(TITLEBAR_TOGGLE_RRAIL_ID, CreoIconName::SidebarRight)
            .active(shell.rrail_ui.open)
            .aria_label(rrail_toggle_aria_label(shell.rrail_ui.open, is_macos))
            .on_click(cx.listener(|shell, _ev, _win, cx| {
                shell.toggle_rrail(cx);
            }));

    CreoTitlebar::new()
        .id(TITLEBAR_ID)
        .title(VP_WINDOW_TITLE)
        .left_child(left_sidebar_toggle)
        .center_child(active_lane_pill)
        .right_child(right_rrail_toggle)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon_wire::LaneInfo;
    use crate::pane::RepoPaneState;
    use crate::ui::devices_panel::{PIN_SLOT_COUNT, PinLaneTarget};
    use creo_ui_gpui::{
        CREO_MACOS_TRAFFIC_LIGHT_X_PX, CREO_TITLEBAR_HEIGHT_PX, logical_px,
        macos_traffic_light_y_px,
    };
    use gpui::point;

    fn make_lane(repo: &str, name: &str, flow_state: Option<&str>) -> LaneInfo {
        let key = format!("{repo}/lane/{name}");
        serde_json::from_value(serde_json::json!({
            "address": { "repo": repo, "name": name, "key": key },
            "flow_state": flow_state,
            "state": "running"
        }))
        .expect("valid LaneInfo")
    }

    fn make_pins(entries: &[(usize, &str, &str)]) -> PinSettings {
        let mut slots = vec![None; PIN_SLOT_COUNT];
        for &(idx, path, addr) in entries {
            slots[idx] = Some(PinLaneTarget {
                path: path.into(),
                address: addr.into(),
            });
        }
        PinSettings {
            slots,
            colors: vec![
                "#3b82f6".into(),
                "#10b981".into(),
                "#f59e0b".into(),
                "#ec4899".into(),
                "#8b5cf6".into(),
                "#06b6d4".into(),
                "#f97316".into(),
                "#84cc16".into(),
            ],
            dim_gain: 0.25,
        }
    }

    #[test]
    fn vp_titlebar_options_match_platform_window_chrome_contract() {
        let opts = vp_titlebar_options();
        assert_eq!(opts.title.as_deref(), Some(VP_WINDOW_TITLE));
        assert_eq!(opts.appears_transparent, cfg!(target_os = "macos"));
        if cfg!(target_os = "macos") {
            assert_eq!(
                opts.traffic_light_position,
                Some(point(
                    logical_px(CREO_MACOS_TRAFFIC_LIGHT_X_PX),
                    logical_px(macos_traffic_light_y_px(CREO_TITLEBAR_HEIGHT_PX)),
                ))
            );
        } else {
            assert_eq!(opts.traffic_light_position, None);
        }
    }

    #[test]
    fn toggle_aria_labels_reflect_open_state_and_platform_shortcuts() {
        assert_eq!(
            sidebar_toggle_aria_label(true, true),
            "Collapse Sidebar (⌘[)"
        );
        assert_eq!(
            sidebar_toggle_aria_label(false, true),
            "Expand Sidebar (⌘[)"
        );
        assert_eq!(
            sidebar_toggle_aria_label(true, false),
            "Collapse Sidebar (Ctrl+[)"
        );
        assert_eq!(
            sidebar_toggle_aria_label(false, false),
            "Expand Sidebar (Ctrl+[)"
        );

        assert_eq!(
            rrail_toggle_aria_label(true, true),
            "Collapse Right Panel (⌘])"
        );
        assert_eq!(
            rrail_toggle_aria_label(false, true),
            "Expand Right Panel (⌘])"
        );
        assert_eq!(
            rrail_toggle_aria_label(true, false),
            "Collapse Right Panel (Ctrl+])"
        );
        assert_eq!(
            rrail_toggle_aria_label(false, false),
            "Expand Right Panel (Ctrl+])"
        );
    }

    #[test]
    fn titlebar_element_ids_are_distinct_and_stable() {
        assert_eq!(TITLEBAR_ID, "vp-titlebar");
        assert_eq!(TITLEBAR_TOGGLE_SIDEBAR_ID, "titlebar-toggle-sidebar");
        assert_eq!(TITLEBAR_ACTIVE_LANE_PILL_ID, "titlebar-active-lane-pill");
        assert_eq!(TITLEBAR_TOGGLE_RRAIL_ID, "titlebar-toggle-rrail");
        assert_ne!(TITLEBAR_TOGGLE_SIDEBAR_ID, TITLEBAR_TOGGLE_RRAIL_ID);
        assert_ne!(TITLEBAR_ACTIVE_LANE_PILL_ID, TITLEBAR_TOGGLE_SIDEBAR_ID);
        assert_ne!(TITLEBAR_ACTIVE_LANE_PILL_ID, TITLEBAR_TOGGLE_RRAIL_ID);
    }

    #[test]
    fn titlebar_lane_slot_uses_claude_rename_when_registry_title_is_absent() {
        let mut state = SidebarState::default();
        state.processes.push(RepoPaneState {
            name: "vantage-point".into(),
            path: "/repos/vp".into(),
            expanded: true,
            state: Some("running".into()),
        });
        state
            .lanes_by_repo
            .insert("/repos/vp".into(), vec![make_lane("vp", "gpui-font", None)]);
        state.active_lane_address = Some("vp/lane/gpui-font".into());
        // session 一覧の無い lane は session 1 を見る。Claude の明示 /rename がそのまま lane 名枠に出る。
        state
            .session_titles
            .insert("vp/lane/gpui-font#1".into(), "フォント調整".into());
        let pill = resolve_titlebar_lane_pill(
            &state,
            &HashMap::new(),
            &HashMap::new(),
            &make_pins(&[]),
            true,
        );
        assert_eq!(pill.lane_label, "フォント調整");
        assert_eq!(pill.repo_label.as_deref(), Some("Vantage Point"));
    }

    #[test]
    fn resolve_titlebar_lane_pill_formats_pinned_root_sub_unpinned_and_empty_states() {
        let mut state = SidebarState::default();
        state.processes.push(RepoPaneState {
            name: "vantage-point".into(),
            path: "/repos/vp".into(),
            expanded: true,
            state: Some("running".into()),
        });
        state.lanes_by_repo.insert(
            "/repos/vp".into(),
            vec![
                make_lane("vp", "lead", None),
                make_lane("vp", "gpui-font", Some("working")),
            ],
        );

        // 1. No active lane -> fallback
        let empty_pins = make_pins(&[]);
        let fallback =
            resolve_titlebar_lane_pill(&state, &HashMap::new(), &HashMap::new(), &empty_pins, true);
        assert!(!fallback.has_active_lane);
        assert!(!fallback.is_root_lane);
        assert_eq!(fallback.lane_label, "Switch Lane…");
        assert_eq!(fallback.repo_label, None);
        assert_eq!(fallback.pin_number, None);
        assert_eq!(fallback.shortcut_hint, "⌘K");
        assert_eq!(fallback.aria_label, "Switch Lane (⌘K)");

        // 2. Unpinned root lane -> Figure = "lead", Ground = Some("Vantage Point")
        state.active_lane_address = Some("vp/lane/lead".into());
        let unpinned_root = resolve_titlebar_lane_pill(
            &state,
            &HashMap::new(),
            &HashMap::new(),
            &empty_pins,
            false,
        );
        assert!(unpinned_root.has_active_lane);
        assert_eq!(unpinned_root.lane_label, "lead");
        assert!(unpinned_root.is_root_lane);
        assert_eq!(unpinned_root.repo_label.as_deref(), Some("Vantage Point"));
        assert_eq!(unpinned_root.pin_number, None);
        assert_eq!(unpinned_root.shortcut_hint, "Ctrl+K");
        assert_eq!(
            unpinned_root.aria_label,
            "Active lane lead (Vantage Point) — Switch Lane (Ctrl+K)"
        );

        // 3. Pinned root lane -> pin #1 + Figure = "lead", Ground = Some("Vantage Point")
        let pins = make_pins(&[
            (0, "/repos/vp", "vp/lane/lead"),
            (2, "/repos/vp", "vp/lane/gpui-font"),
        ]);
        let pinned_root =
            resolve_titlebar_lane_pill(&state, &HashMap::new(), &HashMap::new(), &pins, true);
        assert_eq!(pinned_root.pin_number, Some(1));
        assert_eq!(pinned_root.pin_color_hex.as_deref(), Some("#3b82f6"));
        assert_eq!(pinned_root.lane_label, "lead");
        assert_eq!(pinned_root.repo_label.as_deref(), Some("Vantage Point"));
        assert_eq!(
            pinned_root.aria_label,
            "Active lane #1 · lead (Vantage Point) — Switch Lane (⌘K)"
        );

        // 4. Pinned sub-lane -> pin #3 + Figure = "gpui-font", Ground = Some("Vantage Point")
        state.active_lane_address = Some("vp/lane/gpui-font".into());
        let pinned_sub =
            resolve_titlebar_lane_pill(&state, &HashMap::new(), &HashMap::new(), &pins, true);
        assert_eq!(pinned_sub.pin_number, Some(3));
        assert_eq!(pinned_sub.pin_color_hex.as_deref(), Some("#f59e0b"));
        assert_eq!(pinned_sub.lane_label, "gpui-font");
        assert!(!pinned_sub.is_root_lane);
        assert_eq!(pinned_sub.repo_label.as_deref(), Some("Vantage Point"));
        assert_eq!(
            pinned_sub.aria_label,
            "Active lane #3 · gpui-font (Vantage Point) — Switch Lane (⌘K)"
        );
        assert!(pinned_sub.working);
        assert!(!pinned_sub.needs_you);

        // 5. Devices section active -> fallback
        state.devices_active = true;
        let on_devices =
            resolve_titlebar_lane_pill(&state, &HashMap::new(), &HashMap::new(), &pins, true);
        assert!(!on_devices.has_active_lane);
        assert_eq!(on_devices.lane_label, "Switch Lane…");
        assert_eq!(on_devices.repo_label, None);
    }
}
