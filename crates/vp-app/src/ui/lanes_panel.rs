//! Lanes sidebar panel (full live data in Wave 1-A):
//! - Registered Repo accordion (expand / collapse persists to `session.json` and drives conversation attach)
//! - Active lanes (`lead` + sub-lanes) with `PresenceDot`, `CreoPill` status/dev-flow/unread badges, and `now` line
//! - Click switches Active Lane (`DaemonControl::set_active_lane` + `LaneConversation` attach)

use creo_ui_gpui::{
    CreoAppThemeExt, CreoListGap, CreoPill, CreoPillSize, CreoPillVariant, CreoScrollList,
    PresenceDot, PresenceState, SurfacePadding, logical_px, readable_brand_text, to_rgba, tokens,
};
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div,
};

use super::VpShell;
use crate::daemon_wire::LaneInfo;
use crate::pane::{RepoPaneState, SidebarState};

pub(crate) fn ordered_repos(state: &SidebarState) -> Vec<&RepoPaneState> {
    let Some(order) = state.currents_order.as_ref() else {
        return state.processes.iter().collect();
    };
    let mut out: Vec<&RepoPaneState> = Vec::with_capacity(state.processes.len());
    for path in order {
        if let Some(p) = state.processes.iter().find(|p| &p.path == path) {
            out.push(p);
        }
    }
    for p in &state.processes {
        if !out.iter().any(|existing| existing.path == p.path) {
            out.push(p);
        }
    }
    out
}

pub(crate) fn repo_presence(state: Option<&str>) -> PresenceState {
    match state {
        Some("running") => PresenceState::Online,
        Some("starting") => PresenceState::Reconnecting,
        Some("stopping") => PresenceState::Grace,
        _ => PresenceState::Offline,
    }
}

pub(crate) fn lane_presence(lane: &LaneInfo, awaiting_input: bool) -> PresenceState {
    if awaiting_input {
        return PresenceState::Grace;
    }
    if let Some(phase) = lane_progress_phase(lane) {
        match phase {
            "requesting" => return PresenceState::Grace,
            "working" => return PresenceState::Reconnecting,
            "waiting" => return PresenceState::Online,
            "stopped" => return PresenceState::Offline,
            _ => {}
        }
    }
    if lane.pid.is_some() || lane.state == "running" {
        PresenceState::Online
    } else {
        PresenceState::Offline
    }
}

pub(crate) fn lane_progress_phase(lane: &LaneInfo) -> Option<&str> {
    let reg = lane.sessions.as_ref()?;
    let focused = reg
        .sessions
        .iter()
        .find(|s| s.key == reg.focused)
        .or_else(|| reg.sessions.first())?;
    focused.progress.as_ref().map(|p| p.phase.as_str())
}

pub(crate) fn lane_now_text(state: &SidebarState, lane: &LaneInfo) -> Option<String> {
    if let Some(reg) = lane.sessions.as_ref() {
        let focused = reg
            .sessions
            .iter()
            .find(|s| s.key == reg.focused)
            .or_else(|| reg.sessions.first());
        if let Some(now) = focused
            .and_then(|s| s.progress.as_ref())
            .and_then(|p| p.now.as_deref())
            .filter(|s| !s.trim().is_empty())
        {
            return Some(now.to_string());
        }
        if let Some(s) = focused {
            let key = format!("{}#{}", lane.address.key(), s.key);
            if let Some(title) = state.session_titles.get(&key) {
                return Some(title.clone());
            }
        }
    }
    lane.sub_status
        .as_ref()
        .map(|s| s.last_commit.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
}

pub(crate) fn render_lanes_panel(shell: &VpShell, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = cx.creo_theme();
    let repos = ordered_repos(&shell.ui.sidebar_state);
    let active_addr = shell.ui.sidebar_state.active_lane_address.as_deref();

    let mut list_items: Vec<AnyElement> = Vec::new();

    for repo in repos {
        let repo_path = repo.path.clone();
        let next_expanded = !repo.expanded;
        let lanes = shell
            .ui
            .sidebar_state
            .lanes_by_repo
            .get(&repo.path)
            .cloned()
            .unwrap_or_default();
        let stalled = shell
            .ui
            .sidebar_state
            .lane_sub_state
            .get(&repo.path)
            .is_some_and(|s| s == "stalled");

        let chevron = if repo.expanded { "▾" } else { "▸" };
        let header_row = div()
            .id(SharedString::from(format!("repo-hdr-{}", repo.path)))
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap(logical_px(tokens::SPACING_XS))
            .px(logical_px(tokens::SPACING_S))
            .py(logical_px(tokens::SPACING_XS))
            .rounded(logical_px(tokens::RADIUS_S))
            .cursor_pointer()
            .hover(move |s| s.bg(to_rgba(theme.surface_bg_emphasis)))
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                shell.toggle_repo(repo_path.clone(), next_expanded, cx);
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(logical_px(tokens::SPACING_XS))
                    .min_w_0()
                    .child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                            .text_color(to_rgba(theme.text_tertiary))
                            .child(chevron),
                    )
                    .child(
                        PresenceDot::new(
                            SharedString::from(format!("repo-dot-{}", repo.path)),
                            repo_presence(repo.state.as_deref()),
                        )
                        .diameter(8.0),
                    )
                    .child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(to_rgba(theme.text_primary))
                            .truncate()
                            .child(SharedString::from(repo.name.clone())),
                    ),
            )
            .child(
                CreoPill::new(SharedString::from(if stalled {
                    "stalled".to_string()
                } else {
                    lanes.len().to_string()
                }))
                .variant(if stalled {
                    CreoPillVariant::Warning
                } else {
                    CreoPillVariant::Neutral
                })
                .size(CreoPillSize::S),
            );

        let mut repo_block = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(logical_px(tokens::LAYOUT_GAP_TIGHT))
            .child(header_row);

        if repo.expanded {
            if lanes.is_empty() {
                repo_block = repo_block.child(
                    div()
                        .pl(logical_px(tokens::SPACING_L))
                        .py(logical_px(tokens::SPACING_XS))
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child("Lane 待機中…"),
                );
            } else {
                let mut sorted_lanes = lanes;
                sorted_lanes.sort_by_key(|l| {
                    let is_root = l.address.name == vp_paths::ROOT_LANE_NAME
                        || vp_paths::LEGACY_ROOT_LANE_NAMES.contains(&l.address.name.as_str());
                    (!is_root, l.address.name.clone())
                });

                for lane in sorted_lanes {
                    let addr = lane.address.key();
                    let is_active = active_addr == Some(addr.as_str());
                    let awaiting = shell
                        .ui
                        .sidebar_state
                        .awaiting_input
                        .get(&addr)
                        .copied()
                        .unwrap_or(false);
                    let canvas_unread = shell
                        .ui
                        .sidebar_state
                        .canvas_unread
                        .get(&addr)
                        .copied()
                        .unwrap_or(0);
                    let wire_unread = shell.ui.wire_unread_counts.get(&addr).copied().unwrap_or(0);
                    let total_unread = usize::from(awaiting) + canvas_unread as usize + wire_unread;
                    let is_origin = shell
                        .ui
                        .sidebar_state
                        .origin_by_repo
                        .get(&repo.path)
                        .is_some_and(|o| o == &lane.address.name);
                    let now_line = lane_now_text(&shell.ui.sidebar_state, &lane);

                    let row_bg = if is_active {
                        to_rgba(theme.brand_primary_subtle)
                    } else {
                        to_rgba(theme.surface_surface).alpha(0.0)
                    };
                    let row_border = if is_active {
                        to_rgba(theme.brand_primary)
                    } else {
                        to_rgba(theme.surface_border).alpha(0.0)
                    };
                    let name_color = if is_active {
                        readable_brand_text(&theme, theme.brand_primary_subtle)
                    } else {
                        to_rgba(theme.text_primary)
                    };

                    let mut badges = div()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::LAYOUT_GAP_TIGHT));

                    if let Some(flow) = lane.flow_state.as_deref().filter(|s| !s.is_empty()) {
                        let variant = match flow {
                            "awaiting_user" | "blocked" => CreoPillVariant::Warning,
                            "ready" | "complete" => CreoPillVariant::Success,
                            "working" | "in_progress" => CreoPillVariant::Info,
                            _ => CreoPillVariant::Neutral,
                        };
                        badges = badges.child(
                            CreoPill::new(SharedString::from(flow.to_string()))
                                .variant(variant)
                                .size(CreoPillSize::S),
                        );
                    }
                    if total_unread > 0 {
                        badges = badges.child(
                            CreoPill::new(SharedString::from(format!("{total_unread}")))
                                .variant(CreoPillVariant::Brand)
                                .size(CreoPillSize::S),
                        );
                    }

                    let title_label = if is_origin {
                        format!("★ {}", lane.address.name)
                    } else {
                        lane.address.name.clone()
                    };

                    let click_repo = repo.path.clone();
                    let click_addr = addr.clone();

                    let mut lane_row = div()
                        .id(SharedString::from(format!("lane-row-{addr}")))
                        .w_full()
                        .pl(logical_px(tokens::SPACING_M))
                        .pr(logical_px(tokens::SPACING_S))
                        .py(logical_px(tokens::SPACING_XS))
                        .rounded(logical_px(tokens::RADIUS_S))
                        .bg(row_bg)
                        .border_1()
                        .border_color(row_border)
                        .cursor_pointer()
                        .hover(move |s| {
                            if is_active {
                                s
                            } else {
                                s.bg(to_rgba(theme.surface_bg_emphasis))
                            }
                        })
                        .on_click(cx.listener(move |shell, _ev, _win, cx| {
                            shell.select_lane(click_repo.clone(), click_addr.clone(), cx);
                        }))
                        .flex()
                        .flex_col()
                        .gap(logical_px(2.0))
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(logical_px(tokens::SPACING_XS))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(logical_px(tokens::SPACING_XS))
                                        .min_w_0()
                                        .child(
                                            PresenceDot::new(
                                                SharedString::from(format!("lane-dot-{addr}")),
                                                lane_presence(&lane, awaiting),
                                            )
                                            .diameter(8.0),
                                        )
                                        .child(
                                            div()
                                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                                                .font_weight(if is_active {
                                                    gpui::FontWeight::SEMIBOLD
                                                } else {
                                                    gpui::FontWeight::NORMAL
                                                })
                                                .text_color(name_color)
                                                .truncate()
                                                .child(SharedString::from(title_label)),
                                        ),
                                )
                                .child(badges),
                        );

                    if let Some(now) = now_line {
                        lane_row = lane_row.child(
                            div()
                                .pl(logical_px(tokens::SPACING_M))
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .text_color(to_rgba(theme.text_secondary))
                                .truncate()
                                .child(SharedString::from(now)),
                        );
                    }

                    repo_block = repo_block.child(lane_row);
                }
            }
        }

        list_items.push(repo_block.into_any_element());
    }

    let header = div()
        .w_full()
        .px(logical_px(tokens::SPACING_M))
        .py(logical_px(tokens::SPACING_S))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .items_center()
        .justify_between()
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(to_rgba(theme.text_primary))
                .child("Lanes"),
        )
        .child(
            CreoPill::new(SharedString::from(format!(
                "{} repos",
                shell.ui.sidebar_state.processes.len()
            )))
            .variant(CreoPillVariant::Neutral)
            .size(CreoPillSize::S),
        );

    let scroll_list = CreoScrollList::new("lanes-scroll-list")
        .gap(CreoListGap::S)
        .padding(SurfacePadding::S)
        .aria_label("Repositories and Lanes")
        .track_scroll(&shell.lanes_scroll)
        .empty_text("登録済み Repo がありません（vp repos add で追加）")
        .children(list_items);

    div()
        .size_full()
        .flex()
        .flex_col()
        .child(header)
        .child(scroll_list)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pane::RepoPaneState;

    #[test]
    fn ordered_repos_follows_currents_order_and_appends_remaining() {
        let mut state = SidebarState::default();
        state.processes.push(RepoPaneState::new("/a", "a"));
        state.processes.push(RepoPaneState::new("/b", "b"));
        state.processes.push(RepoPaneState::new("/c", "c"));
        state.currents_order = Some(vec!["/c".into(), "/a".into()]);
        let names: Vec<&str> = ordered_repos(&state)
            .into_iter()
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(names, vec!["c", "a", "b"]);
    }

    #[test]
    fn repo_presence_maps_daemon_status_strings() {
        assert_eq!(repo_presence(Some("running")), PresenceState::Online);
        assert_eq!(repo_presence(Some("starting")), PresenceState::Reconnecting);
        assert_eq!(repo_presence(Some("stopping")), PresenceState::Grace);
        assert_eq!(repo_presence(Some("stopped")), PresenceState::Offline);
        assert_eq!(repo_presence(None), PresenceState::Offline);
    }

    #[test]
    fn lane_presence_prioritizes_awaiting_input_and_progress_phase() {
        let lane: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "lead", "key": "vp/lane/lead"},
            "state": "running",
            "sessions": {"root": 1, "focused": 1, "sessions": [
                {"key": 1, "agent": "claude", "mode": "gui", "progress": {"phase": "working", "now": "testing", "error": false}}
            ]}
        }))
        .unwrap();
        assert_eq!(lane_presence(&lane, false), PresenceState::Reconnecting);
        assert_eq!(lane_presence(&lane, true), PresenceState::Grace);
    }
}
