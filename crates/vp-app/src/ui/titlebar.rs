//! Unified desktop window titlebar (`CreoTitlebar`) for `VpShell`'s `up_edge`:
//! - Leading slot: `"Vantage Point"` title + Left Sidebar toggle (`[◧]`, `Cmd+[` / `Ctrl+[`)
//! - Trailing slot: Right Panel (Rrail drawer) toggle (`[◨]`, `Cmd+]` / `Ctrl+]`)
//! - Board controls intentionally remain in the Workspace header & Rrail bar.

use creo_ui_gpui::{CreoIconName, CreoTitlebar, CreoTitlebarButton, creo_titlebar_options};
use gpui::{AnyElement, Context, IntoElement, TitlebarOptions};

use super::VpShell;

pub(crate) const VP_WINDOW_TITLE: &str = "Vantage Point";
pub(crate) const TITLEBAR_ID: &str = "vp-titlebar";
pub(crate) const TITLEBAR_TOGGLE_SIDEBAR_ID: &str = "titlebar-toggle-sidebar";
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

pub(crate) fn render_titlebar(shell: &VpShell, cx: &mut Context<VpShell>) -> AnyElement {
    let is_macos = cfg!(target_os = "macos");

    let left_sidebar_toggle =
        CreoTitlebarButton::new(TITLEBAR_TOGGLE_SIDEBAR_ID, CreoIconName::SidebarLeft)
            .active(shell.sidebar_open)
            .aria_label(sidebar_toggle_aria_label(shell.sidebar_open, is_macos))
            .on_click(cx.listener(|shell, _ev, _win, cx| {
                shell.toggle_sidebar(cx);
            }));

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
        .right_child(right_rrail_toggle)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use creo_ui_gpui::{
        CREO_MACOS_TRAFFIC_LIGHT_X_PX, CREO_TITLEBAR_HEIGHT_PX, logical_px,
        macos_traffic_light_y_px,
    };
    use gpui::point;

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
        assert_eq!(TITLEBAR_TOGGLE_RRAIL_ID, "titlebar-toggle-rrail");
        assert_ne!(TITLEBAR_TOGGLE_SIDEBAR_ID, TITLEBAR_TOGGLE_RRAIL_ID);
    }
}
