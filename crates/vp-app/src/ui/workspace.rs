//! Main Area Workspace skeleton (Wave 1-A):
//! - Active Lane header: Repo name, Branch, Lane address, Engine pill, and "Open in Terminal" button
//! - Session list tabs (switching focused session via daemon RPC)
//! - Live Chat preview stream + single-line IME-safe `CreoInput` composer for live end-to-end send

use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoListGap, CreoPill,
    CreoPillShape, CreoPillSize, CreoPillVariant, CreoScrollList, CreoSurface, PresenceDot,
    SurfaceElevation, SurfacePadding, logical_px, to_rgba, tokens,
};
use gpui::{AnyElement, Context, IntoElement, ParentElement, SharedString, Styled, Window, div};

use super::VpShell;
use super::lanes_panel::lane_presence;
use crate::app::lane_view::lane_branch;
use crate::daemon_wire::LaneInfo;

fn find_active_lane(shell: &VpShell) -> Option<(&str, &LaneInfo)> {
    find_active_lane_in(&shell.ui.sidebar_state)
}

pub(crate) fn find_active_lane_in(state: &crate::pane::SidebarState) -> Option<(&str, &LaneInfo)> {
    let active = state.active_lane_address.as_deref()?;
    for (repo_path, lanes) in &state.lanes_by_repo {
        if let Some(lane) = lanes.iter().find(|l| l.address.key() == active) {
            return Some((repo_path.as_str(), lane));
        }
    }
    None
}

pub(crate) fn render_workspace(
    shell: &VpShell,
    _window: &mut Window,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let Some((repo_path, lane)) = find_active_lane(shell) else {
        return div()
            .flex_1()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .p(logical_px(tokens::SPACING_XL))
            .child(
                CreoSurface::new()
                    .elevation(SurfaceElevation::Card)
                    .padding(SurfacePadding::L)
                    .map_div(|d| d.max_w(logical_px(480.0)).flex().flex_col().gap(logical_px(tokens::SPACING_S)))
                    .child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_L))
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(to_rgba(theme.text_primary))
                            .child("Vantage Point — GPUI Native Shell"),
                    )
                    .child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                            .text_color(to_rgba(theme.text_secondary))
                            .child("左の Lanes パネルから Repo を展開し、Lane を選択するとアクティブ作業面が表示されます。"),
                    ),
            )
            .into_any_element();
    };

    let addr = lane.address.key();
    let repo_name = shell
        .ui
        .sidebar_state
        .processes
        .iter()
        .find(|p| p.path == repo_path)
        .map(|p| p.name.clone())
        .unwrap_or_else(|| lane.address.repo.clone());
    let branch = lane_branch(lane).map(str::to_string);
    let cwd = lane.cwd.clone();
    let agent_label = lane
        .agent_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(lane.agent.as_str())
        .to_string();
    let awaiting = shell
        .ui
        .sidebar_state
        .awaiting_input
        .get(&addr)
        .copied()
        .unwrap_or(false);

    // 1. Active Lane Header
    let mut meta_pills = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            CreoPill::new(SharedString::from(addr.clone()))
                .variant(CreoPillVariant::Neutral)
                .shape(CreoPillShape::Square)
                .size(CreoPillSize::S),
        );
    if let Some(br) = branch {
        meta_pills = meta_pills.child(
            CreoPill::new(SharedString::from(format!("⎇ {br}")))
                .variant(CreoPillVariant::Info)
                .size(CreoPillSize::S),
        );
    }
    if !agent_label.is_empty() {
        meta_pills = meta_pills.child(
            CreoPill::new(SharedString::from(agent_label))
                .variant(CreoPillVariant::Brand)
                .size(CreoPillSize::S),
        );
    }

    let open_cwd = cwd.clone();
    let header = div()
        .w_full()
        .px(logical_px(tokens::SPACING_M))
        .py(logical_px(tokens::SPACING_S))
        .bg(to_rgba(theme.surface_bg_subtle))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .items_center()
        .justify_between()
        .gap(logical_px(tokens::SPACING_M))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(logical_px(tokens::LAYOUT_GAP_TIGHT))
                .min_w_0()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(
                            PresenceDot::new("ws-lane-dot", lane_presence(lane, awaiting))
                                .diameter(9.0),
                        )
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_M))
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(to_rgba(theme.text_primary))
                                .child(SharedString::from(format!(
                                    "{repo_name} / {}",
                                    lane.address.name
                                ))),
                        ),
                )
                .child(meta_pills),
        )
        .child(
            CreoButton::new("ws-open-terminal", "Open in Terminal")
                .variant(CreoButtonVariant::Secondary)
                .size(CreoButtonSize::S)
                .disabled(cwd.is_empty())
                .on_click(cx.listener(move |shell, _ev, _win, _cx| {
                    shell.open_lane_in_terminal(open_cwd.clone());
                })),
        );

    // 2. Session Tabs Row
    let mut tabs_row = div()
        .w_full()
        .px(logical_px(tokens::SPACING_M))
        .py(logical_px(tokens::SPACING_XS))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_wrap()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS));

    if let Some(reg) = lane.sessions.as_ref()
        && !reg.sessions.is_empty()
    {
        for s in &reg.sessions {
            let is_focused = s.key == reg.focused;
            let tab_lane = addr.clone();
            let tab_key = s.key;
            let mode_tag = if s.mode == "gui" { "Chat" } else { "TUI" };
            let label = format!("#{} {} · {}", s.key, s.agent, mode_tag);
            tabs_row = tabs_row.child(
                CreoButton::new(
                    SharedString::from(format!("ws-sess-{addr}-{}", s.key)),
                    SharedString::from(label),
                )
                .variant(CreoButtonVariant::Secondary)
                .size(CreoButtonSize::S)
                .selected(is_focused)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.select_session(tab_lane.clone(), tab_key, cx);
                })),
            );
        }
    } else {
        tabs_row = tabs_row.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("セッション情報待機中…"),
        );
    }

    // 3. Live Chat Preview Area (Wave 2 will expand into full Rich Markdown / Tool Card Chat)
    let is_attached = shell.ui.sessions.conversation_sessions.contains_key(&addr);
    let event_count = shell.ui.chat_event_counts.get(&addr).copied().unwrap_or(0);
    let messages = shell
        .ui
        .chat_messages
        .get(&addr)
        .cloned()
        .unwrap_or_default();

    let status_bar = div()
        .w_full()
        .px(logical_px(tokens::SPACING_M))
        .py(logical_px(tokens::SPACING_XS))
        .flex()
        .items_center()
        .justify_between()
        .child(
            div()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    CreoPill::new(if is_attached {
                        "Conversation: Attached"
                    } else {
                        "Conversation: Detached"
                    })
                    .variant(if is_attached {
                        CreoPillVariant::Success
                    } else {
                        CreoPillVariant::Neutral
                    })
                    .size(CreoPillSize::S),
                )
                .child(
                    CreoPill::new(SharedString::from(format!("Events: {event_count}")))
                        .variant(CreoPillVariant::Neutral)
                        .size(CreoPillSize::S),
                ),
        )
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(cwd)),
        );

    let msg_elements: Vec<AnyElement> = messages
        .into_iter()
        .map(|item| {
            let role_variant = match item.role.as_str() {
                "user" => CreoPillVariant::Brand,
                "assistant" => CreoPillVariant::Info,
                "tool" => CreoPillVariant::Neutral,
                "error" => CreoPillVariant::Error,
                _ => CreoPillVariant::Success,
            };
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
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(
                            CreoPill::new(SharedString::from(format!(
                                "#{} {}",
                                item.session, item.role
                            )))
                            .variant(role_variant)
                            .size(CreoPillSize::S),
                        ),
                )
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                        .text_color(to_rgba(theme.text_primary))
                        .child(SharedString::from(item.text)),
                )
                .into_any_element()
        })
        .collect();

    let chat_list = CreoScrollList::new("ws-chat-scroll")
        .gap(CreoListGap::S)
        .padding(SurfacePadding::M)
        .aria_label("Live Conversation Preview")
        .track_scroll(&shell.chat_scroll)
        .empty_text("会話イベント待機中 — 下の入力欄からメッセージを送信できます（Wave 2 で完全 Chat UI へ拡張）")
        .children(msg_elements);

    let is_composing = shell.chat_input.read(cx).is_composing();
    let composer = div()
        .w_full()
        .px(logical_px(tokens::SPACING_M))
        .py(logical_px(tokens::SPACING_S))
        .bg(to_rgba(theme.surface_bg_subtle))
        .border_t_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_S))
        .child(div().flex_1().child(shell.chat_input.clone()))
        .child(
            CreoButton::new("ws-chat-send", "送信")
                .variant(CreoButtonVariant::Primary)
                .size(CreoButtonSize::S)
                .disabled(is_composing)
                .on_click(cx.listener(|shell, _ev, window, cx| {
                    if shell.chat_input.read(cx).is_composing() {
                        return;
                    }
                    let text = shell.chat_input.read(cx).text().to_string();
                    shell.submit_chat_prompt(text, window, cx);
                })),
        );

    div()
        .flex_1()
        .min_h_0()
        .w_full()
        .flex()
        .flex_col()
        .child(header)
        .child(tabs_row)
        .child(status_bar)
        .child(chat_list)
        .child(composer)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pane::SidebarState;

    #[test]
    fn find_active_lane_in_resolves_repo_and_lane_by_address_key() {
        let lane: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "gpui", "key": "vp/lane/gpui"},
            "cwd": "/repos/vp/.vp/lanes/gpui"
        }))
        .unwrap();
        let mut state = SidebarState::default();
        state.lanes_by_repo.insert("/repos/vp".into(), vec![lane]);
        assert!(find_active_lane_in(&state).is_none());

        state.active_lane_address = Some("vp/lane/gpui".into());
        let (repo, found) = find_active_lane_in(&state).expect("active lane");
        assert_eq!(repo, "/repos/vp");
        assert_eq!(found.address.name, "gpui");
    }
}
