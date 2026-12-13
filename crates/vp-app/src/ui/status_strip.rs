//! Bottom Status / Usage Strip (Wave 2-B):
//! - Daemon connection `PresenceDot` + version + running repo ratio
//! - Hub connection status + connected peer count
//! - AI engine usage quota meters from `usage.rs` + manual Refresh trigger
//! - `CreoEditorHost` (`vp-app#0`) connection dot + Editor Mode ON/OFF toggle
//! - Live Creo Theme switcher + live-tunable `status.height` from `CreoEditorHost`

use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName,
    CreoIconSize, CreoPill, CreoPillSize, CreoPillVariant, EditorMode, PresenceDot, PresenceState,
    logical_px, readable_brand_text, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement, Role, SharedString,
    StatefulInteractiveElement, Styled, div,
};

use super::VpShell;
use super::editor_host::EditorMetrics;
use crate::usage::{short_name, summary_window};

/// Editor トグル（手書きの角丸ピル）の寸法。文字と上下余白は同じバーの `CreoPill`（S）に揃え、
/// 左右は dot とアイコンを抱えるぶん S（8px）より広い 10px にする。
const EDITOR_TOGGLE_TEXT_PX: f32 = 11.0;
const EDITOR_TOGGLE_PAD_X_PX: f32 = 10.0;
const EDITOR_TOGGLE_PAD_Y_PX: f32 = 2.0;

pub(crate) fn usage_pill_variant(used_pct: f32) -> CreoPillVariant {
    if used_pct >= 85.0 {
        CreoPillVariant::Error
    } else if used_pct >= 60.0 {
        CreoPillVariant::Warning
    } else {
        CreoPillVariant::Success
    }
}

pub(crate) fn next_editor_mode(current: EditorMode) -> EditorMode {
    match current {
        EditorMode::On => EditorMode::Off,
        EditorMode::Off => EditorMode::On,
    }
}

pub(crate) fn render_status_strip(
    shell: &VpShell,
    metrics: EditorMetrics,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let theme_id = cx.creo_theme_id();
    let act = &shell.ui.sidebar_state.activity;
    let editor_read = shell.editor_host.read(cx);
    let editor_connected = editor_read.is_connected();
    let editor_mode = editor_read.mode();
    let editor_on = editor_mode == EditorMode::On;

    let daemon_state = if act.node_online {
        PresenceState::Online
    } else {
        PresenceState::Reconnecting
    };
    let daemon_label = if act.node_online {
        match act.daemon_version.as_deref().filter(|v| !v.is_empty()) {
            Some(ver) => format!(
                "Daemon v{ver} ({}/{})",
                act.running_repo_count, act.repo_count
            ),
            None => format!("Daemon ({}/{})", act.running_repo_count, act.repo_count),
        }
    } else {
        "Daemon 接続待ち…".to_string()
    };

    let connected_peers = act.hub_nodes.iter().filter(|n| n.connected).count();
    let hub_label = if act.hub.is_empty() {
        "Hub: —".to_string()
    } else if connected_peers > 0 {
        format!("Hub: {} ({connected_peers})", act.hub)
    } else {
        format!("Hub: {}", act.hub)
    };
    let hub_variant = match act.hub.as_str() {
        "connected" | "online" => CreoPillVariant::Success,
        "connecting" | "reconnecting" => CreoPillVariant::Info,
        "" | "disabled" => CreoPillVariant::Neutral,
        _ => CreoPillVariant::Warning,
    };

    let mut left_group = div()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_S))
        .child(
            div()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .child(PresenceDot::new("daemon-status-dot", daemon_state).diameter(8.0))
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_secondary))
                        .child(SharedString::from(daemon_label)),
                ),
        )
        .child(
            CreoPill::new(SharedString::from(hub_label))
                .variant(hub_variant)
                .size(CreoPillSize::S),
        );

    if let Some(usage) = shell.ui.sidebar_state.engine_usage.as_ref() {
        let mut meter_row = div()
            .flex()
            .items_center()
            .gap(logical_px(tokens::LAYOUT_GAP_TIGHT));
        for engine in &usage.engines {
            let short = short_name(&engine.engine);
            let (label, variant) = match summary_window(engine) {
                Some(w) => (
                    format!("{short} {}%", w.used_pct.round() as i64),
                    usage_pill_variant(w.used_pct),
                ),
                None if engine.error.is_some() => {
                    (format!("{short} err"), CreoPillVariant::Neutral)
                }
                None => (format!("{short} —"), CreoPillVariant::Neutral),
            };
            meter_row = meter_row.child(
                CreoPill::new(SharedString::from(label))
                    .variant(variant)
                    .size(CreoPillSize::S),
            );
        }
        left_group = left_group.child(meter_row);
    }

    let editor_bg = if editor_on {
        to_rgba(theme.brand_primary_subtle)
    } else {
        to_rgba(theme.surface_surface).alpha(0.0)
    };
    let editor_border = if editor_on {
        to_rgba(theme.brand_primary)
    } else {
        to_rgba(theme.surface_border)
    };
    let editor_fg = if editor_on {
        readable_brand_text(&theme, theme.brand_primary_subtle)
    } else {
        to_rgba(theme.text_secondary)
    };
    let hover_bg = to_rgba(theme.surface_bg_emphasis);

    let editor_toggle = div()
        .id("status-editor-mode-toggle")
        .role(Role::Button)
        .aria_label(if editor_on {
            "Disable Editor Mode (vp-app#0)"
        } else {
            "Enable Editor Mode (vp-app#0)"
        })
        .cursor_pointer()
        .px(logical_px(EDITOR_TOGGLE_PAD_X_PX))
        .py(logical_px(EDITOR_TOGGLE_PAD_Y_PX))
        .rounded(logical_px(tokens::RADIUS_FULL))
        .bg(editor_bg)
        .border_1()
        .border_color(editor_border)
        .hover(move |s| if editor_on { s } else { s.bg(hover_bg) })
        .on_click(cx.listener(|shell, _ev, _win, cx| {
            shell.toggle_editor_mode(cx);
        }))
        .flex()
        .items_center()
        .gap(logical_px(tokens::LAYOUT_GAP_TIGHT))
        .child(
            PresenceDot::new(
                "status-editor-link-dot",
                if editor_connected {
                    PresenceState::Online
                } else {
                    PresenceState::Offline
                },
            )
            .diameter(6.0),
        )
        .child(
            CreoIcon::new(CreoIconName::Sliders)
                .size(CreoIconSize::Xs)
                .color(editor_fg),
        )
        .child(
            div()
                .text_size(logical_px(EDITOR_TOGGLE_TEXT_PX))
                .font_weight(if editor_on {
                    gpui::FontWeight::SEMIBOLD
                } else {
                    gpui::FontWeight::NORMAL
                })
                .text_color(editor_fg)
                .child(if editor_on { "Editor ON" } else { "Editor" }),
        );

    let right_group = div()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .child(editor_toggle)
        .child(
            div()
                .id("status-refresh-usage")
                .role(Role::Button)
                .aria_label("Refresh engine usage")
                .cursor_pointer()
                .px(logical_px(tokens::SPACING_S))
                .py(logical_px(3.0))
                .rounded(logical_px(tokens::RADIUS_XS))
                .hover(move |s| s.bg(to_rgba(theme.surface_bg_emphasis)))
                .on_click(cx.listener(|shell, _ev, _win, _cx| {
                    shell.request_usage_refresh();
                }))
                .flex()
                .items_center()
                .gap(logical_px(4.0))
                .child(
                    CreoIcon::new(CreoIconName::Refresh)
                        .size(CreoIconSize::Xs)
                        .color(to_hsla(theme.text_secondary)),
                )
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_secondary))
                        .child("Usage"),
                ),
        )
        .child(
            CreoButton::new(
                "status-cycle-theme",
                SharedString::from(format!("Theme: {}", theme_id.as_str())),
            )
            .variant(CreoButtonVariant::Ghost)
            .size(CreoButtonSize::S)
            .on_click(|_ev, _win, cx| {
                cx.cycle_creo_theme();
            }),
        );

    div()
        .w_full()
        .min_h(logical_px(metrics.status_height))
        .px(logical_px(tokens::SPACING_M))
        .py(logical_px(tokens::SPACING_XS))
        .bg(to_rgba(theme.surface_bg_subtle))
        .border_t_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .items_center()
        .justify_between()
        .gap(logical_px(tokens::SPACING_S))
        .child(left_group)
        .child(right_group)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_pill_variant_thresholds_match_policy() {
        assert_eq!(usage_pill_variant(10.0), CreoPillVariant::Success);
        assert_eq!(usage_pill_variant(59.9), CreoPillVariant::Success);
        assert_eq!(usage_pill_variant(60.0), CreoPillVariant::Warning);
        assert_eq!(usage_pill_variant(84.9), CreoPillVariant::Warning);
        assert_eq!(usage_pill_variant(85.0), CreoPillVariant::Error);
        assert_eq!(usage_pill_variant(100.0), CreoPillVariant::Error);
    }

    #[test]
    fn next_editor_mode_toggles_between_on_and_off() {
        assert_eq!(next_editor_mode(EditorMode::Off), EditorMode::On);
        assert_eq!(next_editor_mode(EditorMode::On), EditorMode::Off);
    }
}
