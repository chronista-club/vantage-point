//! v0.99.0 2-tier Lrail navigation bar:
//! - Top tier (Agents): Lanes (with unread indicator), World
//! - Bottom tier (User Tools): Actions, Devices, Settings, plus sidebar fold toggle

use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, PresenceDot, PresenceState,
    logical_px, to_rgba, tokens,
};
use gpui::{AnyElement, Context, IntoElement, ParentElement, SharedString, Styled, div};

use super::{NavSection, VpShell};

pub(crate) fn render_lrail(shell: &VpShell, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = cx.creo_theme();
    let unread = shell.total_unread_lanes();

    let nav_btn = |id: &'static str,
                   label: &'static str,
                   section: NavSection,
                   badge_dot: bool,
                   cx: &mut Context<VpShell>| {
        let selected = shell.active_section == section;
        let btn = CreoButton::new(id, SharedString::from(label))
            .variant(if selected {
                CreoButtonVariant::Secondary
            } else {
                CreoButtonVariant::Ghost
            })
            .size(CreoButtonSize::S)
            .selected(selected)
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                shell.select_section(section, cx);
            }));

        if badge_dot {
            div()
                .relative()
                .w_full()
                .flex()
                .justify_center()
                .child(btn)
                .child(
                    div()
                        .absolute()
                        .top(logical_px(2.0))
                        .right(logical_px(4.0))
                        .child(
                            PresenceDot::new("lrail-unread-dot", PresenceState::Grace)
                                .diameter(7.0),
                        ),
                )
                .into_any_element()
        } else {
            div()
                .w_full()
                .flex()
                .justify_center()
                .child(btn)
                .into_any_element()
        }
    };

    let top_agents = div()
        .flex()
        .flex_col()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("Agents"),
        )
        .child(nav_btn(
            "lrail-lanes",
            "Lanes",
            NavSection::Lanes,
            unread > 0,
            cx,
        ))
        .child(nav_btn(
            "lrail-world",
            "World",
            NavSection::World,
            false,
            cx,
        ));

    let bottom_tools = div()
        .flex()
        .flex_col()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("Tools"),
        )
        .child(nav_btn(
            "lrail-actions",
            "Act",
            NavSection::Actions,
            false,
            cx,
        ))
        .child(nav_btn(
            "lrail-devices",
            "Dev",
            NavSection::Devices,
            false,
            cx,
        ))
        .child(nav_btn(
            "lrail-settings",
            "Set",
            NavSection::Settings,
            false,
            cx,
        ))
        .child(
            CreoButton::new(
                "lrail-toggle-sidebar",
                if shell.sidebar_open { "⇤" } else { "⇥" },
            )
            .variant(CreoButtonVariant::Ghost)
            .size(CreoButtonSize::S)
            .on_click(cx.listener(|shell, _ev, _win, cx| {
                shell.toggle_sidebar(cx);
            })),
        );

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
