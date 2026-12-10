//! Settings sidebar panel (Wave 1-A live summary + Creo theme switcher; dedicated module for Wave 2).

use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoPill, CreoPillSize,
    CreoPillVariant, CreoSurface, CreoThemeId, SurfaceElevation, SurfacePadding, logical_px,
    to_rgba, tokens,
};
use gpui::{AnyElement, Context, IntoElement, ParentElement, SharedString, Styled, div};

use super::VpShell;
use crate::app::on_sidebar::{confirmed_daemon_seq, settings_snapshot};

pub(crate) fn render_settings_panel(shell: &VpShell, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = cx.creo_theme();
    let active_theme_id = cx.creo_theme_id();
    let snap = settings_snapshot(
        &shell.ui.settings,
        &shell.ui.sidebar_state,
        shell.ui.dev_mode,
        shell.ui.last_daemon_settings.as_ref(),
        Some(confirmed_daemon_seq(shell.ui.last_daemon_settings.as_ref())),
    );

    let mut theme_buttons = div().flex().flex_wrap().gap(logical_px(tokens::SPACING_XS));

    for id in CreoThemeId::ALL {
        let is_active = id == active_theme_id;
        theme_buttons = theme_buttons.child(
            CreoButton::new(
                SharedString::from(format!("settings-theme-{}", id.as_str())),
                SharedString::from(id.as_str()),
            )
            .variant(CreoButtonVariant::Secondary)
            .size(CreoButtonSize::S)
            .selected(is_active)
            .on_click(move |_ev, _win, cx| {
                cx.set_creo_theme_id(id);
            }),
        );
    }

    div()
        .size_full()
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_M))
        .p(logical_px(tokens::SPACING_M))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(to_rgba(theme.text_primary))
                        .child("Settings"),
                )
                .child(
                    CreoButton::new("settings-sync", "Sync")
                        .variant(CreoButtonVariant::Ghost)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(|shell, _ev, _win, cx| {
                            shell.fetch_daemon_settings(cx);
                        })),
                ),
        )
        .child(
            CreoSurface::new()
                .elevation(SurfaceElevation::Card)
                .padding(SurfacePadding::S)
                .map_div(|d| {
                    d.w_full()
                        .flex()
                        .flex_col()
                        .gap(logical_px(tokens::SPACING_XS))
                })
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(to_rgba(theme.text_secondary))
                        .child("Theme (Creo Design System)"),
                )
                .child(theme_buttons),
        )
        .child(
            CreoSurface::new()
                .elevation(SurfaceElevation::Card)
                .padding(SurfacePadding::S)
                .map_div(|d| {
                    d.w_full()
                        .flex()
                        .flex_col()
                        .gap(logical_px(tokens::SPACING_XS))
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .text_color(to_rgba(theme.text_secondary))
                                .child("Developer Mode"),
                        )
                        .child(
                            CreoPill::new(if snap.developer_mode { "ON" } else { "OFF" })
                                .variant(if snap.developer_mode {
                                    CreoPillVariant::Brand
                                } else {
                                    CreoPillVariant::Neutral
                                })
                                .size(CreoPillSize::S),
                        ),
                )
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_secondary))
                        .truncate()
                        .child(SharedString::from(format!(
                            "Default Repo Root: {}",
                            snap.resolved_repo_root.as_deref().unwrap_or("—")
                        ))),
                )
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_secondary))
                        .child(SharedString::from(format!(
                            "Default Agent: {}",
                            snap.default_agent.as_deref().unwrap_or("daemon default")
                        ))),
                ),
        )
        .into_any_element()
}
