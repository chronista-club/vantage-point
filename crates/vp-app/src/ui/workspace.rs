//! Main Area Workspace (Wave 2-A):
//! - Active Lane header (Lane / Repo, branch, engine, Open in Terminal)
//! - Session tabs with focus switch, `×` close (when multiple non-root sessions), Chat⇄TUI mode switch
//! - `+` new-session popover driven by `new_pane` (`order` / `hidden` / `quick` shortcut badge)
//! - Full GPUI Agent Chat delegation (`crate::chat::view::render_chat_view`)

use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName,
    CreoIconSize, CreoPill, CreoPillSize, CreoPillVariant, CreoSurface, PresenceDot,
    SurfaceElevation, SurfacePadding, logical_px, to_rgba, tokens,
};
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div,
};

use super::VpShell;
use super::lanes_panel::{lane_branch_trimmed, lane_presence};
use crate::app::lane_view::lane_branch;
use crate::chat::model::{
    PaneAgentSpec, build_new_pane_choices, default_pane_agents, resolve_new_pane_prefs,
};
use crate::chat::view::render_chat_view;
use crate::daemon_wire::{LaneInfo, LaneSessionEntryWire, LaneSessionsWire};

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

pub(crate) fn find_lane_sessions<'a>(
    state: &'a crate::pane::SidebarState,
    lane_addr: &str,
) -> Option<&'a LaneSessionsWire> {
    state
        .lanes_by_repo
        .values()
        .flatten()
        .find(|l| l.address.key() == lane_addr)
        .and_then(|l| l.sessions.as_ref())
}

/// Returns `true` for AI engine agents that daemon's `LanePool::switch_root_session`
/// (`EngineKind::from_agent`) accepts as a Lane Lead (`reg.root`).
/// Plain `"shell"` sessions and empty/unknown agents are rejected.
#[must_use]
pub(crate) fn is_promotable_session_agent(agent: &str) -> bool {
    matches!(
        agent,
        "claude" | "codex" | "grok" | "opencode" | "agy" | "muse" | "vpcode"
    )
}

#[must_use]
pub(crate) fn can_promote_session_to_lead(reg: &LaneSessionsWire, session_key: u32) -> bool {
    session_key != reg.root
        && reg
            .sessions
            .iter()
            .find(|s| s.key == session_key)
            .is_some_and(|entry| is_promotable_session_agent(&entry.agent))
}

#[must_use]
pub(crate) fn should_show_lead_badge(reg: &LaneSessionsWire, session_key: u32) -> bool {
    reg.sessions.len() > 1
        && session_key == reg.root
        && reg.sessions.iter().any(|s| s.key == session_key)
}

#[must_use]
pub(crate) const fn promote_lead_shortcut_keystroke(is_macos: bool) -> &'static str {
    if is_macos {
        "cmd-shift-p"
    } else {
        "alt-shift-p"
    }
}

#[must_use]
pub(crate) const fn promote_lead_shortcut_hint(is_macos: bool) -> &'static str {
    if is_macos { "⇧⌘P" } else { "⇧Alt+P" }
}

#[must_use]
pub(crate) fn promote_lead_button_label(show_shortcut_hints: bool, is_macos: bool) -> String {
    if show_shortcut_hints {
        format!("★ Lead に昇格 {}", promote_lead_shortcut_hint(is_macos))
    } else {
        "★ Lead に昇格".to_string()
    }
}

#[must_use]
pub(crate) fn session_tab_label(entry: &LaneSessionEntryWire, is_root: bool) -> String {
    let mode_tag = if entry.mode == "gui" { "Chat" } else { "TUI" };
    if is_root {
        format!("★ #{} {} · {mode_tag}", entry.key, entry.agent)
    } else {
        format!("#{} {} · {mode_tag}", entry.key, entry.agent)
    }
}

/// Optimistically update `reg.root = session` for `lane_addr` when promotion is allowed.
/// Returns `Some(prev_root)` iff the session exists, is promotable, and was not already root.
pub(crate) fn apply_optimistic_promote_session_root(
    state: &mut crate::pane::SidebarState,
    lane_addr: &str,
    session: u32,
) -> Option<u32> {
    for lanes in state.lanes_by_repo.values_mut() {
        if let Some(lane) = lanes.iter_mut().find(|l| l.address.key() == lane_addr) {
            let reg = lane.sessions.as_mut()?;
            if !can_promote_session_to_lead(reg, session) {
                return None;
            }
            let prev_root = reg.root;
            reg.root = session;
            return Some(prev_root);
        }
    }
    None
}

/// Resolve the currently active Lane and its focused session when it can be promoted to Lead.
/// Returns `None` while the Lane Switcher overlay or Devices surface is active.
#[must_use]
pub(crate) fn resolve_active_focused_promote_target(
    state: &crate::pane::SidebarState,
    lane_switcher_open: bool,
    devices_section_active: bool,
) -> Option<(String, u32)> {
    if lane_switcher_open || devices_section_active || state.devices_active {
        return None;
    }
    let (_, lane) = find_active_lane_in(state)?;
    let reg = lane.sessions.as_ref()?;
    if !can_promote_session_to_lead(reg, reg.focused) {
        return None;
    }
    Some((lane.address.key(), reg.focused))
}

#[must_use]
pub(crate) fn quick_shortcut_label() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "⌘D"
    }
    #[cfg(not(target_os = "macos"))]
    {
        "Ctrl+Shift+D"
    }
}

pub(crate) fn render_workspace(
    shell: &mut VpShell,
    window: &mut Window,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let Some((repo_path, lane)) = find_active_lane(shell).map(|(r, l)| (r.to_string(), l.clone()))
    else {
        shell.board_ui.hide_webview();
        shell.chat_ui.scroll.sync_inactive_target(None);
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
                    .map_div(|d| {
                        d.max_w(logical_px(480.0))
                            .flex()
                            .flex_col()
                            .gap(logical_px(tokens::SPACING_S))
                    })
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
    let lane_label = workspace_lane_label(&lane.address.name);
    let repo_name = shell
        .ui
        .sidebar_state
        .processes
        .iter()
        .find(|p| p.path == repo_path)
        .map(|p| p.name.trim())
        .filter(|name| !name.is_empty())
        .unwrap_or(lane.address.repo.trim())
        .to_string();
    let branch = workspace_branch_label(&lane);
    let cwd = lane.cwd.clone();
    let agent_label = lane
        .agent_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(lane.agent.trim())
        .to_string();
    let awaiting = shell
        .ui
        .sidebar_state
        .awaiting_input
        .get(&addr)
        .copied()
        .unwrap_or(false);

    // 1. Active Lane Header
    let has_meta_pills = has_workspace_meta_pills(branch.as_deref(), &agent_label);
    let mut meta_pills = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS));
    if let Some(br) = branch.filter(|b| !b.is_empty()) {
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
    let board_open = shell.board_ui.open;
    let board_unread = shell.active_lane_board_unread();
    let board_count = shell.active_lane_board_count();
    let board_btn_label = if board_unread > 0 {
        format!("Board ({board_unread} new)")
    } else if board_count > 0 {
        format!("Board ({board_count})")
    } else {
        "Board".to_string()
    };

    let mut title_row =
        div()
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .items_center()
            .gap(logical_px(tokens::SPACING_S))
            .child(div().flex_shrink_0().child(
                PresenceDot::new("ws-lane-dot", lane_presence(&lane, awaiting)).diameter(9.0),
            ))
            .child(
                div()
                    .min_w_0()
                    .flex_shrink(0.01)
                    .truncate()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_M))
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(to_rgba(theme.text_primary))
                    .child(SharedString::from(lane_label)),
            );
    if !repo_name.is_empty() {
        title_row = title_row.child(
            div()
                .min_w_0()
                .flex_shrink(1.0)
                .truncate()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .font_weight(gpui::FontWeight::NORMAL)
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(repo_name)),
        );
    }

    let mut header_left = div()
        .flex_1()
        .flex()
        .flex_col()
        .gap(logical_px(tokens::LAYOUT_GAP_TIGHT))
        .min_w_0()
        .child(title_row);
    if has_meta_pills {
        header_left = header_left.child(meta_pills);
    }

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
        .child(header_left)
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    CreoButton::new("ws-toggle-board", SharedString::from(board_btn_label))
                        .variant(if board_open || board_unread > 0 {
                            CreoButtonVariant::Primary
                        } else {
                            CreoButtonVariant::Secondary
                        })
                        .size(CreoButtonSize::S)
                        .selected(board_open)
                        .on_click(cx.listener(|shell, _ev, _win, cx| {
                            shell.toggle_board(cx);
                        })),
                )
                .child(
                    CreoButton::new("ws-open-terminal", "Open in Terminal")
                        .variant(CreoButtonVariant::Secondary)
                        .size(CreoButtonSize::S)
                        .disabled(cwd.is_empty())
                        .on_click(cx.listener(move |shell, _ev, _win, _cx| {
                            shell.open_lane_in_terminal(open_cwd.clone());
                        })),
                ),
        );

    // 2. Session Tabs Row + `+` New Session Menu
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

    let focused_key = lane.sessions.as_ref().map(|reg| reg.focused).unwrap_or(1);
    let focused_entry = lane
        .sessions
        .as_ref()
        .and_then(|reg| reg.sessions.iter().find(|s| s.key == reg.focused))
        .cloned();

    if let Some(reg) = lane.sessions.as_ref()
        && !reg.sessions.is_empty()
    {
        let total_sessions = reg.sessions.len();
        for s in &reg.sessions {
            let is_focused = s.key == reg.focused;
            let is_root = s.key == reg.root;
            let tab_lane = addr.clone();
            let tab_key = s.key;
            let label = session_tab_label(s, is_root);

            let mut tab_group = div()
                .flex()
                .items_center()
                .gap(logical_px(2.0))
                .p(logical_px(2.0))
                .rounded(logical_px(tokens::RADIUS_S))
                .bg(to_rgba(if is_focused {
                    theme.surface_surface
                } else {
                    theme.surface_bg_subtle
                }))
                .border_1()
                .border_color(to_rgba(if is_focused {
                    theme.brand_primary
                } else {
                    theme.surface_border_subtle
                }))
                .child(
                    CreoButton::new(
                        SharedString::from(format!("ws-sess-{addr}-{}", s.key)),
                        SharedString::from(label),
                    )
                    .variant(if is_focused {
                        CreoButtonVariant::Secondary
                    } else {
                        CreoButtonVariant::Ghost
                    })
                    .size(CreoButtonSize::S)
                    .selected(is_focused)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.select_session(tab_lane.clone(), tab_key, cx);
                    })),
                );

            if s.chat_capable {
                let target_mode = if s.mode == "gui" { "tui" } else { "gui" };
                let switch_label = if target_mode == "gui" {
                    "→Chat"
                } else {
                    "→TUI"
                };
                let mode_lane = addr.clone();
                let mode_key = s.key;
                tab_group = tab_group.child(
                    CreoButton::new(
                        SharedString::from(format!("ws-mode-{addr}-{}", s.key)),
                        switch_label,
                    )
                    .variant(CreoButtonVariant::Ghost)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.set_session_mode(
                            mode_lane.clone(),
                            mode_key,
                            target_mode.to_string(),
                            cx,
                        );
                    })),
                );
            }

            if total_sessions > 1 && !is_root {
                let rm_lane = addr.clone();
                let rm_key = s.key;
                tab_group = tab_group.child(
                    CreoButton::new(
                        SharedString::from(format!("ws-close-{addr}-{}", s.key)),
                        "✕",
                    )
                    .variant(CreoButtonVariant::Ghost)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.remove_session(rm_lane.clone(), rm_key, cx);
                    })),
                );
            }

            tabs_row = tabs_row.child(tab_group);
        }
    } else {
        tabs_row = tabs_row.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("セッション情報待機中…"),
        );
    }

    // `+` button for New Session Popover
    let plus_lane = addr.clone();
    let menu_open = shell.chat_ui.new_pane_menu_open;
    tabs_row = tabs_row.child(
        CreoButton::new("ws-new-session-btn", "+")
            .variant(if menu_open {
                CreoButtonVariant::Primary
            } else {
                CreoButtonVariant::Secondary
            })
            .size(CreoButtonSize::S)
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                shell.toggle_new_pane_menu(plus_lane.clone(), cx);
            })),
    );

    let new_pane_popover = menu_open.then(|| render_new_pane_popover(shell, &addr, cx));

    // 3. Main Session Body (Full GPUI Agent Chat or Native GPUI PTY Console)
    // Skip building the session body when Board is maximized so `render_chat_view`
    // (and `ChatAutoScrollState::sync_frame`) only runs on frames where `CreoScrollList`
    // is actually mounted and prepainted.
    let render_body = should_render_workspace_body(shell.board_ui.open, shell.board_ui.width_mode);
    let is_tui_only = focused_entry
        .as_ref()
        .is_some_and(|entry| entry.mode == "tui");

    let body: Option<AnyElement> = if !render_body {
        shell
            .chat_ui
            .scroll
            .sync_inactive_target((!is_tui_only).then_some((addr.as_str(), focused_key)));
        None
    } else if is_tui_only {
        shell.chat_ui.scroll.sync_inactive_target(None);
        let entry = focused_entry.as_ref().expect("checked");
        let font_size_px =
            super::editor_host::read_editor_metrics(&shell.editor_host, cx).terminal_font_size;
        let term_view = shell.ensure_terminal_view(&addr, entry.key, font_size_px, cx);
        let (term_title, display_offset, has_selection) = {
            let emu_arc = shell.ui.ensure_terminal_emulator(&addr, entry.key);
            let emu = emu_arc.lock().unwrap_or_else(|e| e.into_inner());
            (
                emu.title().map(str::to_string),
                emu.display_offset(),
                emu.has_selection(),
            )
        };

        let mut toolbar_left = div()
            .flex()
            .items_center()
            .gap(logical_px(tokens::SPACING_XS))
            .min_w_0()
            .child(
                CreoIcon::new(CreoIconName::Terminal)
                    .size(CreoIconSize::Xs)
                    .rgb(theme.brand_primary),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(to_rgba(theme.text_primary))
                    .child(SharedString::from(format!(
                        "#{} {}",
                        entry.key, entry.agent
                    ))),
            );

        if let Some(title) = term_title {
            toolbar_left = toolbar_left.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_tertiary))
                    .whitespace_nowrap()
                    .truncate()
                    .child(SharedString::from(format!("— {title}"))),
            );
        }

        if display_offset > 0 {
            let jump_view = term_view.clone();
            toolbar_left = toolbar_left.child(
                CreoButton::new(
                    SharedString::from(format!("ws-term-bottom-{addr}-{}", entry.key)),
                    SharedString::from(format!("↑ +{display_offset} 行 · 最新へ戻る")),
                )
                .variant(CreoButtonVariant::Primary)
                .size(CreoButtonSize::S)
                .on_click(move |_ev, _win, cx| {
                    jump_view.update(cx, |v, cx| v.scroll_to_bottom(cx));
                }),
            );
        }

        let copy_view = term_view.clone();
        let paste_view = term_view.clone();
        let clear_view = term_view.clone();
        let mut toolbar_right = div()
            .flex()
            .items_center()
            .gap(logical_px(tokens::SPACING_XS))
            .flex_shrink_0();

        if let Some(reg) = lane.sessions.as_ref() {
            if can_promote_session_to_lead(reg, entry.key) {
                let promote_lane = addr.clone();
                let promote_key = entry.key;
                let promote_label = promote_lead_button_label(
                    shell.ui.settings.show_shortcut_hints_enabled(),
                    cfg!(target_os = "macos"),
                );
                toolbar_right = toolbar_right.child(
                    div().flex_shrink_0().whitespace_nowrap().child(
                        CreoButton::new("ws-term-promote-lead", SharedString::from(promote_label))
                            .variant(CreoButtonVariant::Secondary)
                            .size(CreoButtonSize::S)
                            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                                shell.promote_session_to_lead(
                                    promote_lane.clone(),
                                    promote_key,
                                    cx,
                                );
                            })),
                    ),
                );
            } else if should_show_lead_badge(reg, entry.key) {
                toolbar_right = toolbar_right.child(
                    div().flex_shrink_0().whitespace_nowrap().child(
                        CreoPill::new("★ Lead")
                            .variant(CreoPillVariant::Brand)
                            .size(CreoPillSize::S),
                    ),
                );
            }
        }

        toolbar_right = toolbar_right
            .child(
                CreoButton::new(
                    SharedString::from(format!("ws-term-copy-{addr}-{}", entry.key)),
                    "Copy",
                )
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .disabled(!has_selection)
                .on_click(move |_ev, _win, cx| {
                    copy_view.update(cx, |v, cx| {
                        v.copy_selection(cx);
                    });
                }),
            )
            .child(
                CreoButton::new(
                    SharedString::from(format!("ws-term-paste-{addr}-{}", entry.key)),
                    "Paste",
                )
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .on_click(move |_ev, _win, cx| {
                    paste_view.update(cx, |v, cx| {
                        v.paste_from_clipboard(cx);
                    });
                }),
            )
            .child(
                CreoButton::new(
                    SharedString::from(format!("ws-term-clear-{addr}-{}", entry.key)),
                    "Clear",
                )
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .on_click(move |_ev, _win, cx| {
                    clear_view.update(cx, |v, cx| {
                        v.clear_scrollback_and_redraw(cx);
                    });
                }),
            );

        if entry.chat_capable {
            let switch_lane = addr.clone();
            let switch_key = entry.key;
            toolbar_right = toolbar_right.child(
                CreoButton::new("ws-tui-switch-chat", "Chat (GUI) へ切替")
                    .variant(CreoButtonVariant::Secondary)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.set_session_mode(
                            switch_lane.clone(),
                            switch_key,
                            "gui".to_string(),
                            cx,
                        );
                    })),
            );
        }

        let console_toolbar = div()
            .w_full()
            .px(logical_px(tokens::SPACING_M))
            .py(logical_px(tokens::SPACING_XS))
            .bg(to_rgba(theme.surface_bg_subtle))
            .border_b_1()
            .border_color(to_rgba(theme.surface_border_subtle))
            .flex()
            .items_center()
            .justify_between()
            .gap(logical_px(tokens::SPACING_S))
            .child(toolbar_left)
            .child(toolbar_right);

        Some(
            div()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .w_full()
                .flex()
                .flex_col()
                .bg(to_rgba(theme.surface_bg_base))
                .child(console_toolbar)
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .min_w_0()
                        .w_full()
                        .flex()
                        .child(term_view),
                )
                .into_any_element(),
        )
    } else {
        Some(render_chat_view(
            shell,
            &addr,
            focused_key,
            focused_entry.as_ref(),
            &cwd,
            window,
            cx,
        ))
    };

    let main_content: AnyElement = if shell.board_ui.open {
        let board_el = super::board_pane::render_board_pane(shell, &repo_path, &lane, cx);
        if let Some(body) = body {
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .flex_row()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .min_h_0()
                        .h_full()
                        .flex()
                        .flex_col()
                        .child(body),
                )
                .child(board_el)
                .into_any_element()
        } else {
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .flex_row()
                .child(board_el)
                .into_any_element()
        }
    } else {
        shell.board_ui.hide_webview();
        body.expect("workspace body is always rendered when board is closed")
    };

    let mut root = div()
        .flex_1()
        .min_h_0()
        .w_full()
        .flex()
        .flex_col()
        .child(header)
        .child(tabs_row);

    if let Some(popover) = new_pane_popover {
        root = root.child(popover);
    }

    root.child(main_content).into_any_element()
}

fn render_new_pane_popover(shell: &VpShell, lane: &str, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = cx.creo_theme();
    let prefs = resolve_new_pane_prefs(
        shell
            .ui
            .last_daemon_settings
            .as_ref()
            .and_then(|d| d.new_pane.as_ref()),
        shell.ui.sidebar_state.activity.new_pane.as_ref(),
    );
    let repo_path = find_active_lane(shell).map(|(rp, _)| rp);
    let agents = repo_path
        .and_then(|rp| shell.ui.last_agents_by_repo.get(rp))
        .and_then(|list| (!list.is_empty()).then(|| agents_from_info(list)))
        .unwrap_or_else(default_pane_agents);
    let choices = build_new_pane_choices(&agents, &prefs);
    let kbd = quick_shortcut_label();

    let mut rows = div().flex().flex_wrap().gap(logical_px(tokens::SPACING_XS));

    if choices.is_empty() {
        rows = rows.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("利用可能なエンジンがありません"),
        );
    } else {
        let hover_bg = to_rgba(theme.surface_bg_emphasis);
        for (idx, choice) in choices.into_iter().enumerate() {
            let lane_click = lane.to_string();
            let engine = choice.engine.clone();
            let mode = choice.mode.to_string();
            let mode_label = if choice.mode == "gui" {
                "Chat"
            } else {
                "Console"
            };
            let icon = if choice.mode == "gui" {
                CreoIconName::Chat
            } else {
                CreoIconName::Terminal
            };
            let mut item = div()
                .id(SharedString::from(format!("new-pane-opt-{idx}")))
                .cursor_pointer()
                .px(logical_px(tokens::SPACING_S))
                .py(logical_px(tokens::SPACING_XS))
                .rounded(logical_px(tokens::RADIUS_XS))
                .bg(to_rgba(theme.surface_surface))
                .border_1()
                .border_color(to_rgba(theme.surface_border))
                .hover(move |s| s.bg(hover_bg))
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.create_new_session(
                        lane_click.clone(),
                        Some(engine.clone()),
                        Some(mode.clone()),
                        cx,
                    );
                }))
                .child(
                    CreoIcon::new(icon)
                        .size(CreoIconSize::Xs)
                        .rgb(theme.brand_primary),
                )
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_primary))
                        .child(SharedString::from(format!(
                            "{} · {mode_label}",
                            choice.engine_label
                        ))),
                );

            if choice.quick && shell.ui.settings.show_shortcut_hints_enabled() {
                item = item.child(
                    CreoPill::new(kbd)
                        .variant(CreoPillVariant::Brand)
                        .size(CreoPillSize::S),
                );
            }
            rows = rows.child(item);
        }
    }

    div()
        .w_full()
        .px(logical_px(tokens::SPACING_M))
        .py(logical_px(tokens::SPACING_S))
        .bg(to_rgba(theme.surface_bg_subtle))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(to_rgba(theme.text_secondary))
                        .child("新しいセッションを追加"),
                )
                .child(
                    CreoButton::new("ws-new-pane-close", "閉じる")
                        .variant(CreoButtonVariant::Ghost)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(|shell, _ev, _win, cx| {
                            shell.chat_ui.new_pane_menu_open = false;
                            cx.notify();
                        })),
                ),
        )
        .child(rows)
        .into_any_element()
}

#[must_use]
fn workspace_branch_label(lane: &LaneInfo) -> Option<String> {
    lane_branch(lane)
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(str::to_string)
        .or_else(|| lane_branch_trimmed(lane))
}

#[must_use]
fn workspace_lane_label(raw_name: &str) -> String {
    let trimmed = raw_name.trim();
    if trimmed.is_empty() {
        vp_paths::ROOT_LANE_NAME.to_string()
    } else {
        trimmed.to_string()
    }
}

#[must_use]
fn has_workspace_meta_pills(branch: Option<&str>, agent_label: &str) -> bool {
    branch.is_some_and(|b| !b.trim().is_empty()) || !agent_label.trim().is_empty()
}

#[must_use]
fn should_render_workspace_body(
    board_open: bool,
    width_mode: super::board_pane::BoardWidthMode,
) -> bool {
    !(board_open && width_mode == super::board_pane::BoardWidthMode::Maximized)
}

fn agents_from_info(list: &[crate::daemon_wire::AgentInfo]) -> Vec<PaneAgentSpec> {
    list.iter()
        .filter(|a| !a.name.is_empty())
        .map(|a| PaneAgentSpec {
            name: a.name.clone(),
            label: a.name.clone(),
            chat_capable: a.name != "shell",
        })
        .collect()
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

    #[test]
    fn agents_from_info_marks_shell_not_chat_capable() {
        let list = vec![
            crate::daemon_wire::AgentInfo {
                name: "claude".into(),
                description: "Claude".into(),
            },
            crate::daemon_wire::AgentInfo {
                name: "shell".into(),
                description: "Shell".into(),
            },
        ];
        let specs = agents_from_info(&list);
        assert_eq!(specs.len(), 2);
        assert!(specs[0].chat_capable);
        assert!(!specs[1].chat_capable);
    }

    #[test]
    fn workspace_body_is_skipped_only_when_board_is_open_and_maximized() {
        use super::super::board_pane::BoardWidthMode;

        assert!(should_render_workspace_body(false, BoardWidthMode::Split));
        assert!(should_render_workspace_body(
            false,
            BoardWidthMode::Maximized
        ));
        assert!(should_render_workspace_body(true, BoardWidthMode::Split));
        assert!(should_render_workspace_body(true, BoardWidthMode::Wide));
        assert!(!should_render_workspace_body(
            true,
            BoardWidthMode::Maximized
        ));
    }

    #[test]
    fn workspace_header_meta_pills_omit_address_and_hide_empty_row() {
        assert!(!has_workspace_meta_pills(None, ""));
        assert!(!has_workspace_meta_pills(Some("   "), " \t "));
        assert!(has_workspace_meta_pills(Some("nightly"), ""));
        assert!(has_workspace_meta_pills(None, "claude"));
        assert!(has_workspace_meta_pills(Some("wip/feat"), "agy"));

        assert_eq!(workspace_lane_label("lead"), "lead");
        assert_eq!(workspace_lane_label("  gpui-font  "), "gpui-font");
        assert_eq!(workspace_lane_label(""), vp_paths::ROOT_LANE_NAME);
        assert_eq!(workspace_lane_label("   "), vp_paths::ROOT_LANE_NAME);

        let ws_branch_lane: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "lead", "key": "vp/lane/lead"},
            "branch": "   "
        }))
        .unwrap();
        assert_eq!(workspace_branch_label(&ws_branch_lane), None);

        let trimmed_branch_lane: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "lead", "key": "vp/lane/lead"},
            "branch": "  nightly  "
        }))
        .unwrap();
        assert_eq!(
            workspace_branch_label(&trimmed_branch_lane).as_deref(),
            Some("nightly")
        );
    }

    fn make_session(key: u32, agent: &str, mode: &str) -> LaneSessionEntryWire {
        serde_json::from_value(serde_json::json!({
            "key": key,
            "agent": agent,
            "mode": mode,
            "chat_capable": agent != "shell",
        }))
        .unwrap()
    }

    #[test]
    fn is_promotable_session_agent_matches_daemon_engine_kinds() {
        for engine in [
            "claude", "codex", "grok", "opencode", "agy", "muse", "vpcode",
        ] {
            assert!(
                is_promotable_session_agent(engine),
                "{engine} must be promotable"
            );
        }
        for non_engine in [
            "shell",
            "",
            "   ",
            "  claude  ",
            "bash",
            "zsh",
            "unknown",
            "Claude",
        ] {
            assert!(
                !is_promotable_session_agent(non_engine),
                "{non_engine:?} must not be promotable"
            );
        }
    }

    #[test]
    fn can_promote_session_to_lead_guards_root_shell_and_missing_sessions() {
        let reg = LaneSessionsWire {
            root: 1,
            focused: 2,
            sessions: vec![
                make_session(1, "agy", "gui"),
                make_session(2, "claude", "tui"),
                make_session(3, "shell", "tui"),
                make_session(4, "codex", "gui"),
            ],
        };

        assert!(!can_promote_session_to_lead(&reg, 1));
        assert!(can_promote_session_to_lead(&reg, 2));
        assert!(!can_promote_session_to_lead(&reg, 3));
        assert!(can_promote_session_to_lead(&reg, 4));
        assert!(!can_promote_session_to_lead(&reg, 99));

        let empty = LaneSessionsWire {
            root: 1,
            focused: 1,
            sessions: Vec::new(),
        };
        assert!(!can_promote_session_to_lead(&empty, 2));
    }

    #[test]
    fn should_show_lead_badge_only_for_root_when_multiple_sessions_coexist() {
        let single = LaneSessionsWire {
            root: 1,
            focused: 1,
            sessions: vec![make_session(1, "agy", "gui")],
        };
        assert!(!should_show_lead_badge(&single, 1));

        let multi = LaneSessionsWire {
            root: 1,
            focused: 1,
            sessions: vec![
                make_session(1, "agy", "gui"),
                make_session(2, "claude", "tui"),
            ],
        };
        assert!(should_show_lead_badge(&multi, 1));
        assert!(!should_show_lead_badge(&multi, 2));
        assert!(!should_show_lead_badge(&multi, 99));

        // Stale root key not present in sessions list should not display badge.
        let stale_root = LaneSessionsWire {
            root: 9,
            focused: 1,
            sessions: vec![
                make_session(1, "agy", "gui"),
                make_session(2, "claude", "tui"),
            ],
        };
        assert!(!should_show_lead_badge(&stale_root, 9));
    }

    #[test]
    fn session_tab_label_prefixes_star_only_for_root() {
        let agy_chat = make_session(1, "agy", "gui");
        let claude_tui = make_session(2, "claude", "tui");
        let shell_tui = make_session(3, "shell", "tui");

        assert_eq!(session_tab_label(&agy_chat, true), "★ #1 agy · Chat");
        assert_eq!(session_tab_label(&agy_chat, false), "#1 agy · Chat");
        assert_eq!(session_tab_label(&claude_tui, true), "★ #2 claude · TUI");
        assert_eq!(session_tab_label(&claude_tui, false), "#2 claude · TUI");
        assert_eq!(session_tab_label(&shell_tui, false), "#3 shell · TUI");
    }

    #[test]
    fn promote_lead_shortcut_hints_and_button_labels_respect_platform_and_toggle() {
        assert_eq!(promote_lead_shortcut_hint(true), "⇧⌘P");
        assert_eq!(promote_lead_shortcut_hint(false), "⇧Alt+P");
        assert_eq!(promote_lead_shortcut_keystroke(true), "cmd-shift-p");
        assert_eq!(promote_lead_shortcut_keystroke(false), "alt-shift-p");

        assert_eq!(promote_lead_button_label(true, true), "★ Lead に昇格 ⇧⌘P");
        assert_eq!(
            promote_lead_button_label(true, false),
            "★ Lead に昇格 ⇧Alt+P"
        );
        assert_eq!(promote_lead_button_label(false, true), "★ Lead に昇格");
        assert_eq!(promote_lead_button_label(false, false), "★ Lead に昇格");
    }

    #[test]
    fn optimistic_promote_and_active_target_resolution_enforce_guards() {
        let lane: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "gpui", "key": "vp/lane/gpui"},
            "cwd": "/repos/vp/.vp/lanes/gpui",
            "sessions": {
                "root": 1,
                "focused": 2,
                "sessions": [
                    {"key": 1, "agent": "agy", "mode": "gui", "chat_capable": true},
                    {"key": 2, "agent": "claude", "mode": "tui", "chat_capable": true},
                    {"key": 3, "agent": "shell", "mode": "tui", "chat_capable": false}
                ]
            }
        }))
        .unwrap();
        let mut state = SidebarState::default();
        state.lanes_by_repo.insert("/repos/vp".into(), vec![lane]);
        state.active_lane_address = Some("vp/lane/gpui".into());

        // `devices_active`, `devices_section_active`, and open `LaneSwitcher` all suppress active shortcut promotion.
        state.devices_active = true;
        assert_eq!(
            resolve_active_focused_promote_target(&state, false, false),
            None
        );
        state.devices_active = false;
        assert_eq!(
            resolve_active_focused_promote_target(&state, true, false),
            None
        );
        assert_eq!(
            resolve_active_focused_promote_target(&state, false, true),
            None
        );
        assert_eq!(
            resolve_active_focused_promote_target(&state, false, false),
            Some(("vp/lane/gpui".to_string(), 2))
        );

        // Non-promotable shell / already-root / missing lane do not mutate state.
        assert_eq!(
            apply_optimistic_promote_session_root(&mut state, "vp/lane/gpui", 3),
            None
        );
        assert_eq!(
            apply_optimistic_promote_session_root(&mut state, "vp/lane/gpui", 1),
            None
        );
        assert_eq!(
            apply_optimistic_promote_session_root(&mut state, "vp/lane/missing", 2),
            None
        );
        assert_eq!(
            find_lane_sessions(&state, "vp/lane/gpui").map(|r| r.root),
            Some(1)
        );

        // Valid promotion updates `reg.root` optimistically, returns `Some(prev_root)`, and suppresses duplicate promotion.
        assert_eq!(
            apply_optimistic_promote_session_root(&mut state, "vp/lane/gpui", 2),
            Some(1)
        );
        assert_eq!(
            find_lane_sessions(&state, "vp/lane/gpui").map(|r| r.root),
            Some(2)
        );
        assert_eq!(
            resolve_active_focused_promote_target(&state, false, false),
            None
        );
        assert_eq!(
            apply_optimistic_promote_session_root(&mut state, "vp/lane/gpui", 2),
            None
        );
    }
}
