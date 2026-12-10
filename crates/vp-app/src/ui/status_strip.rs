//! Bottom Status / Usage Strip (full live data in Wave 1-A):
//! - Daemon connection `PresenceDot` + version + running repo ratio
//! - Hub connection status + connected peer count
//! - AI engine usage quota meters from `usage.rs` + manual Refresh trigger
//! - Live Creo Theme switcher

use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoPill, CreoPillSize,
    CreoPillVariant, PresenceDot, PresenceState, logical_px, to_rgba, tokens,
};
use gpui::{AnyElement, Context, IntoElement, ParentElement, SharedString, Styled, div};

use super::VpShell;
use crate::usage::{short_name, summary_window};

pub(crate) fn usage_pill_variant(used_pct: f32) -> CreoPillVariant {
    if used_pct >= 85.0 {
        CreoPillVariant::Error
    } else if used_pct >= 60.0 {
        CreoPillVariant::Warning
    } else {
        CreoPillVariant::Success
    }
}

pub(crate) fn render_status_strip(shell: &VpShell, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = cx.creo_theme();
    let theme_id = cx.creo_theme_id();
    let act = &shell.ui.sidebar_state.activity;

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

    let right_group = div()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            CreoButton::new("status-refresh-usage", "↻ Usage")
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(|shell, _ev, _win, _cx| {
                    shell.request_usage_refresh();
                })),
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
        .min_h(logical_px(36.0))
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
}
