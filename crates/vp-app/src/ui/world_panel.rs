//! World sidebar panel (Wave 1-A live summary; dedicated module for Wave 2 parallel development).

use creo_ui_gpui::{
    CreoAppThemeExt, CreoPill, CreoPillSize, CreoPillVariant, CreoSurface, PresenceDot,
    PresenceState, SurfaceElevation, SurfacePadding, logical_px, to_rgba, tokens,
};
use gpui::{AnyElement, Context, IntoElement, ParentElement, SharedString, Styled, div};

use super::VpShell;

pub(crate) fn world_lane_count(state: &crate::pane::SidebarState) -> usize {
    state
        .activity
        .world_path
        .as_deref()
        .and_then(|p| state.lanes_by_repo.get(p))
        .map_or(0, Vec::len)
}

pub(crate) fn render_world_panel(shell: &VpShell, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = cx.creo_theme();
    let act = &shell.ui.sidebar_state.activity;
    let world_lanes = world_lane_count(&shell.ui.sidebar_state);

    let mut nodes_col = div().flex().flex_col().gap(logical_px(tokens::SPACING_XS));

    if act.hub_nodes.is_empty() {
        nodes_col = nodes_col.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("接続中の Hub ノードはありません"),
        );
    } else {
        for node in &act.hub_nodes {
            let dot_state = if node.connected {
                PresenceState::Online
            } else {
                PresenceState::Offline
            };
            nodes_col = nodes_col.child(
                CreoSurface::new()
                    .elevation(SurfaceElevation::Card)
                    .padding(SurfacePadding::S)
                    .map_div(|d| d.w_full().flex().items_center().justify_between())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(logical_px(tokens::SPACING_XS))
                            .child(
                                PresenceDot::new(
                                    SharedString::from(format!("world-node-{}", node.node_id)),
                                    dot_state,
                                )
                                .diameter(8.0),
                            )
                            .child(
                                div()
                                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                                    .text_color(to_rgba(theme.text_primary))
                                    .child(SharedString::from(node.handle.clone())),
                            ),
                    )
                    .child(
                        CreoPill::new(SharedString::from(format!("{} ep", node.endpoints_count)))
                            .variant(CreoPillVariant::Neutral)
                            .size(CreoPillSize::S),
                    ),
            );
        }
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
                        .child("World"),
                )
                .child(
                    CreoPill::new(SharedString::from(format!("{world_lanes} lanes")))
                        .variant(CreoPillVariant::Info)
                        .size(CreoPillSize::S),
                ),
        )
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_secondary))
                .child(SharedString::from(
                    act.world_path
                        .clone()
                        .unwrap_or_else(|| "World 未構成".to_string()),
                )),
        )
        .child(nodes_col)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon_wire::LaneInfo;
    use crate::pane::SidebarState;

    #[test]
    fn world_lane_count_returns_zero_when_unconfigured_or_empty() {
        let mut state = SidebarState::default();
        assert_eq!(world_lane_count(&state), 0);
        state.activity.world_path = Some("/world".into());
        let lane: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "world", "name": "lead", "key": "world/lane/lead"}
        }))
        .unwrap();
        state.lanes_by_repo.insert("/world".into(), vec![lane]);
        assert_eq!(world_lane_count(&state), 1);
    }
}
