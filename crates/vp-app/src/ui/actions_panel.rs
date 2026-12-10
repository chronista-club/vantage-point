//! Actions sidebar panel (Wave 1-A live summary; dedicated module for Wave 2 parallel development).

use creo_ui_gpui::{
    CreoAppThemeExt, CreoPill, CreoPillSize, CreoPillVariant, CreoSurface, SurfaceElevation,
    SurfacePadding, logical_px, to_rgba, tokens,
};
use gpui::{AnyElement, Context, IntoElement, ParentElement, SharedString, Styled, div};

use super::VpShell;

pub(crate) fn summarize_actions(actions: &[crate::pane::ActionItem]) -> (usize, usize) {
    let done = actions.iter().filter(|a| a.done).count();
    let open = actions.len().saturating_sub(done);
    (open, done)
}

pub(crate) fn render_actions_panel(shell: &VpShell, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = cx.creo_theme();
    let act = &shell.ui.sidebar_state.activity;
    let (open, done) = summarize_actions(&act.actions);

    let mut preview = div().flex().flex_col().gap(logical_px(tokens::SPACING_XS));
    for item in act.actions.iter().take(12) {
        let prefix = if item.done { "✓" } else { "○" };
        preview = preview.child(
            CreoSurface::new()
                .elevation(SurfaceElevation::Card)
                .padding(SurfacePadding::Xs)
                .map_div(|d| {
                    d.w_full()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                })
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(if item.done {
                            theme.semantic_success
                        } else {
                            theme.text_tertiary
                        }))
                        .child(prefix),
                )
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_primary))
                        .truncate()
                        .child(SharedString::from(item.text.clone())),
                ),
        );
    }

    div()
        .size_full()
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_S))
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
                        .child("Actions"),
                )
                .child(
                    CreoPill::new(SharedString::from(format!("{open} open / {done} done")))
                        .variant(CreoPillVariant::Brand)
                        .size(CreoPillSize::S),
                ),
        )
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_secondary))
                .child(SharedString::from(format!(
                    "Atlases: {} · Scope: {}",
                    act.actions_atlases.len(),
                    if act.actions_scope.is_empty() {
                        "—"
                    } else {
                        act.actions_scope.as_str()
                    }
                ))),
        )
        .child(preview)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pane::ActionItem;

    #[test]
    fn summarize_actions_counts_open_and_done() {
        let items = vec![
            ActionItem {
                id: "1".into(),
                done: false,
                ..Default::default()
            },
            ActionItem {
                id: "2".into(),
                done: true,
                ..Default::default()
            },
            ActionItem {
                id: "3".into(),
                done: false,
                ..Default::default()
            },
        ];
        assert_eq!(summarize_actions(&items), (2, 1));
    }
}
