//! Main Area Workspace:
//! - Active Lane header（1 行の図・地: Repo[地] → Lane[図] → ブランチ[地] → home dir[地]、右端に地側チップの Board / Open in Terminal）
//! - Session tabs: 1 タブ = 状態ドット + Engine アイコン・番号・名前・モード切替（状態語は一段下の Status 行へ出す）。
//!   複数タブ時は縦棒で仕切り、選択中タブのみセル全面を明るい図の面＋上部 2px バーとし、非選択タブは地側に倒す。
//!   通常クリックで solo、⌘+クリック / 分割チップで並列表示トグル、Chat⇄Console 切替、`×` 閉じる
//! - `+` new-session popover driven by `new_pane` (`order` / `hidden` / `quick` shortcut badge)
//! - 本体は `CreoPaneContainer` × `CreoPane`（lane ごとの `PaneLayout`、計算は `workspace_panes`）
//! - Chat ペインは `crate::chat::view::render_chat_view`、Console ペインは PTY の terminal view

use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName,
    CreoIconSize, CreoInspectableExt, CreoPane, CreoPaneContainer, CreoPill, CreoPillSize,
    CreoPillVariant, CreoSurface, PresenceDot, SurfaceElevation, SurfacePadding, logical_px,
    to_rgba, tokens,
};
use gpui::{
    AnyElement, Context, DispatchPhase, InteractiveElement, IntoElement, MouseMoveEvent,
    MouseUpEvent, ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, canvas,
    div,
};

use super::VpShell;
use super::lanes_panel::{
    is_lane_needs_you, is_sub_lane, lane_branch_trimmed, lane_repo_icon_ctx,
    render_lane_agent_icon, render_lead_compass, resolve_session_entry_model_label,
};
use super::workspace_panes::{
    SessionAttention, TabClick, resolve_session_attention, resolve_session_status_now,
    resolve_session_status_pill, session_mode_icons, session_mode_label, session_pane_header_text,
    session_short_address, session_tab_identity_text, session_tab_text, tab_click_kind,
};
use crate::app::lane_view::lane_branch;
use crate::chat::model::{
    PaneAgentSpec, build_new_pane_choices, default_pane_agents, format_one_liner,
    resolve_new_pane_prefs,
};
use crate::chat::view::{observe_status_pill, render_chat_view, render_settle_pill};
use crate::daemon_wire::{LaneInfo, LaneSessionEntryWire, LaneSessionsWire};

fn find_active_lane(shell: &VpShell) -> Option<(&str, &LaneInfo)> {
    find_active_lane_in(&shell.ui.sidebar_state).filter(|(repo_path, lane)| {
        shell.active_section == super::NavSection::World
            || !super::world_center::is_world_lane_in(
                &shell.ui.sidebar_state,
                repo_path,
                &lane.address.key(),
            )
    })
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
        "claude" | "codex" | "grok" | "opencode" | "agy" | "muse" | "bokka" | "vpcode"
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
        format!("Lead に昇格 {}", promote_lead_shortcut_hint(is_macos))
    } else {
        "Lead に昇格".to_string()
    }
}

/// Center 右上ヘッダの 3 つのアイコン（Board / Open in Terminal / Lane Summary）のショートカット。
/// keymap（`ui::header_shortcut_keybindings`）とヘッダの案内表示は、どちらもここから読む。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HeaderShortcut {
    Board,
    Terminal,
    LaneSummary,
}

impl HeaderShortcut {
    #[cfg(test)]
    pub(crate) const ALL: [Self; 3] = [Self::Board, Self::Terminal, Self::LaneSummary];

    /// GPUI の keystroke 表記。
    #[must_use]
    pub(crate) const fn keystroke(self, is_macos: bool) -> &'static str {
        match (self, is_macos) {
            (Self::Board, true) => "cmd-shift-b",
            (Self::Terminal, true) => "cmd-shift-t",
            (Self::LaneSummary, true) => "cmd-shift-o",
            (Self::Board, false) => "ctrl-shift-b",
            (Self::Terminal, false) => "ctrl-shift-t",
            (Self::LaneSummary, false) => "ctrl-shift-o",
        }
    }

    /// ヘッダのアイコンの隣に添える案内（地側トーン）。
    #[must_use]
    pub(crate) const fn hint(self, is_macos: bool) -> &'static str {
        match (self, is_macos) {
            (Self::Board, true) => "⇧⌘B",
            (Self::Terminal, true) => "⇧⌘T",
            (Self::LaneSummary, true) => "⇧⌘O",
            (Self::Board, false) => "Ctrl+Shift+B",
            (Self::Terminal, false) => "Ctrl+Shift+T",
            (Self::LaneSummary, false) => "Ctrl+Shift+O",
        }
    }

    /// 案内の表示可否（Settings の「ショートカット表示」）。OFF ならアイコンだけ。
    #[must_use]
    pub(crate) const fn visible_hint(
        self,
        show_shortcut_hints: bool,
        is_macos: bool,
    ) -> Option<&'static str> {
        if show_shortcut_hints {
            Some(self.hint(is_macos))
        } else {
            None
        }
    }
}

/// Lane Summary アイコンの読み上げ名。
pub(crate) const LANE_SUMMARY_ARIA_LABEL: &str = "Lane Summary（他セッションの記録を閲覧）";

/// lane の表示名に使う、利用者が明示的に付けた session 名を解決する（data → data）。
/// 対象は UI で今見ている session（session チップの切替に連動）。
/// 1. registry の `title`（全 engine 共通）
/// 2. Claude Console の明示 `/rename`（`customTitle`、`claude_session_titles` は `<lane key>#<session>`）
///
/// ACP などの自動生成タイトルは拾わない。どちらも無ければ None（呼び手が lead / slug に倒す）。
#[must_use]
pub(crate) fn resolve_lane_custom_session_title(
    lane: &LaneInfo,
    ui_focused: &std::collections::HashMap<String, u32>,
    claude_session_titles: &std::collections::HashMap<String, String>,
) -> Option<String> {
    session_custom_title(
        lane,
        ui_focus_for_lane(ui_focused, lane),
        claude_session_titles,
    )
}

/// lane の指定 session に利用者が付けた名前（registry の `title` → Claude の `/rename`）。
/// Center ヘッダと Lane Summary の一覧が共有する（data → data）。
#[must_use]
pub(crate) fn session_custom_title(
    lane: &LaneInfo,
    key: u32,
    claude_session_titles: &std::collections::HashMap<String, String>,
) -> Option<String> {
    let non_empty = |s: &str| {
        let t = s.trim();
        (!t.is_empty()).then(|| t.to_string())
    };
    lane.sessions
        .as_ref()
        .and_then(|reg| reg.sessions.iter().find(|s| s.key == key))
        .and_then(|s| s.title.as_deref())
        .and_then(non_empty)
        .or_else(|| {
            claude_session_titles
                .get(&format!("{}#{key}", lane.address.key()))
                .and_then(|t| non_empty(t))
        })
}

/// 楽観表示用に入力を 1 行へ詰める。保存値の正本は daemon の正規化（上限の切り詰めもそちら）。
#[must_use]
pub(crate) fn preview_session_title(raw: Option<&str>) -> Option<String> {
    let flat: String = raw?
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let joined = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    (!joined.is_empty()).then_some(joined)
}

/// `lane_addr` / `session` の title を楽観的に書き換える。
/// 対象が見つかり値が変わる時だけ `Some(prev_title)` を返す（失敗時の巻き戻し用）。
pub(crate) fn apply_optimistic_session_title(
    state: &mut crate::pane::SidebarState,
    lane_addr: &str,
    session: u32,
    title: Option<String>,
) -> Option<Option<String>> {
    let entry = state
        .lanes_by_repo
        .values_mut()
        .flatten()
        .find(|l| l.address.key() == lane_addr)?
        .sessions
        .as_mut()?
        .sessions
        .iter_mut()
        .find(|s| s.key == session)?;
    if entry.title == title {
        return None;
    }
    Some(std::mem::replace(&mut entry.title, title))
}

/// 保存に失敗した title を巻き戻す。間に別の更新（daemon の push など）が来ていたら触らない。
pub(crate) fn rollback_session_title(
    state: &mut crate::pane::SidebarState,
    lane_addr: &str,
    session: u32,
    attempted: Option<&str>,
    prev_title: Option<String>,
) {
    if let Some(entry) = state
        .lanes_by_repo
        .values_mut()
        .flatten()
        .find(|l| l.address.key() == lane_addr)
        .and_then(|l| l.sessions.as_mut())
        .and_then(|reg| reg.sessions.iter_mut().find(|s| s.key == session))
        && entry.title.as_deref() == attempted
    {
        entry.title = prev_title;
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
    ui_focused: &std::collections::HashMap<String, u32>,
    lane_switcher_open: bool,
    devices_section_active: bool,
) -> Option<(String, u32)> {
    if lane_switcher_open || devices_section_active || state.devices_active {
        return None;
    }
    let (_, lane) = find_active_lane_in(state)?;
    let reg = lane.sessions.as_ref()?;
    let focused = ui_focus_for_lane(ui_focused, lane);
    if !can_promote_session_to_lead(reg, focused) {
        return None;
    }
    Some((lane.address.key(), focused))
}

/// lane の UI の focus（Workspace が強調・操作対象にしている session）。クライアントの
/// `VpShell::ui_focused_session` が正本で、未設定か消えた session を指していれば daemon の focused に倒す。
/// Workspace の外（⇧⌘P、Right EdgeRail の Subagents / Skills）もここから読み、強調と対象をずらさない。
#[must_use]
pub(crate) fn ui_focus_for_lane(
    ui_focused: &std::collections::HashMap<String, u32>,
    lane: &LaneInfo,
) -> u32 {
    let reg = lane.sessions.as_ref();
    ui_focused
        .get(&lane.address.key())
        .copied()
        .filter(|k| reg.is_some_and(|r| r.sessions.iter().any(|s| s.key == *k)))
        .or_else(|| reg.map(|r| r.focused))
        .unwrap_or(1)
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

/// 並列ペインの最小幅・最小高さ（px）。`CreoPaneContainer` とドラッグの下限で同じ値を使う。
pub(crate) const PANE_MIN_COLUMN_WIDTH_PX: f32 = 280.0;
pub(crate) const PANE_MIN_ROW_HEIGHT_PX: f32 = 160.0;

/// 地側（Ground）の小さな操作チップ。Engine Control Strip のチップ（`h=20` / `px=6` / 薄い文字 /
/// hover で面がうっすら出る）と同じトーンで、浮き出たボタンにしない。
/// `active` は「開いている / 選択中」、`disabled` は押せない（薄くして hover を付けない）。
pub(crate) fn render_ground_chip(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    icon: Option<CreoIconName>,
    active: bool,
    disabled: bool,
    theme: &creo_ui_gpui::CreoTheme,
) -> gpui::Stateful<gpui::Div> {
    let label: SharedString = label.into();
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let text_color = if active {
        theme.text_primary
    } else {
        theme.text_secondary
    };
    let mut el = div()
        .id(id.into())
        .role(gpui::Role::Button)
        .aria_label(label.clone())
        .flex_shrink_0()
        .h(logical_px(20.0))
        .px(logical_px(6.0))
        .rounded(logical_px(tokens::RADIUS_XS))
        .flex()
        .items_center()
        .gap(logical_px(4.0))
        .whitespace_nowrap();
    if let Some(icon) = icon {
        el = el.child(
            CreoIcon::new(icon)
                .size(CreoIconSize::Xs)
                .color(creo_ui_gpui::to_hsla(theme.text_tertiary)),
        );
    }
    if !label.is_empty() {
        el = el.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(text_color))
                .child(label),
        );
    }
    if active {
        el = el.bg(hover_bg);
    }
    if disabled {
        el.opacity(0.5)
    } else {
        el.cursor_pointer().hover(move |s| s.bg(hover_bg))
    }
}

/// 地側の読むだけの印（`Compass` + `Lead` など）。操作チップと同じ寸法で、押せる見た目にしない。
pub(crate) fn render_ground_badge(
    label: impl Into<SharedString>,
    icon: Option<CreoIconName>,
    theme: &creo_ui_gpui::CreoTheme,
) -> AnyElement {
    let mut el = div()
        .flex_shrink_0()
        .h(logical_px(20.0))
        .px(logical_px(6.0))
        .flex()
        .items_center()
        .gap(logical_px(4.0))
        .whitespace_nowrap()
        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
        .text_color(to_rgba(theme.text_tertiary));
    if let Some(icon) = icon {
        el = el.child(
            CreoIcon::new(icon)
                .size(CreoIconSize::Xs)
                .color(creo_ui_gpui::to_hsla(theme.text_tertiary)),
        );
    }
    el.child(label.into()).into_any_element()
}

/// 一段下の Status 行右端（`Lead` / `Lead に昇格` のすぐ左隣）に出す個体アドレス（`<agent>@<3文字>`）チップ。
/// 控えめな地テキスト（等幅・`TYPOGRAPHY_SIZE_XS`・`text_tertiary`、hover で `text_secondary`）とし、
/// クリック時にクリップボードへコピーする。
pub(crate) fn render_session_address_chip(
    id: impl Into<gpui::ElementId>,
    addr: String,
    mono_font: gpui::Font,
    theme: &creo_ui_gpui::CreoTheme,
) -> gpui::Stateful<gpui::Div> {
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let hover_text = to_rgba(theme.text_secondary);
    let label = SharedString::from(addr.clone());
    div()
        .id(id.into())
        .role(gpui::Role::Button)
        .aria_label(SharedString::from(format!("{addr} をコピー")))
        .flex_shrink_0()
        .h(logical_px(20.0))
        .px(logical_px(6.0))
        .rounded(logical_px(tokens::RADIUS_XS))
        .flex()
        .items_center()
        .whitespace_nowrap()
        .font(mono_font)
        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
        .text_color(to_rgba(theme.text_tertiary))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg).text_color(hover_text))
        .child(label)
        .on_click(move |_ev, _win, cx| {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(addr.clone()));
        })
}

/// ヘッダのアイコンの隣に添えるショートカット案内（地側・極小。図のアイコンより目立たせない）。
fn header_shortcut_hint(hint: &'static str, theme: &creo_ui_gpui::CreoTheme) -> gpui::Div {
    div()
        .whitespace_nowrap()
        .text_size(logical_px(10.0))
        .font_weight(gpui::FontWeight::NORMAL)
        .text_color(to_rgba(theme.text_tertiary))
        .child(hint)
}

/// Board チップの文言。
#[must_use]
pub(crate) fn board_chip_label(unread: u32, count: usize) -> String {
    if unread > 0 {
        format!("Board ({unread} new)")
    } else if count > 0 {
        format!("Board ({count})")
    } else {
        "Board".to_string()
    }
}

pub(crate) fn render_workspace(
    shell: &mut VpShell,
    window: &mut Window,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let Some((repo_path, lane)) = find_active_lane(shell).map(|(r, l)| (r.to_string(), l.clone()))
    else {
        shell.board_ui.clear_image_viewer(cx);
        shell.board_ui.hide_webview();
        crate::chat::view::sync_rendered_chats(
            &mut shell.chat_ui.scrolls,
            &mut shell.ui.chat_models,
            &[],
        );
        shell.pane_drag = None;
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
    let lane_label = resolve_lane_custom_session_title(
        &lane,
        &shell.ui_focused_session,
        &shell.ui.sidebar_state.session_titles,
    )
    .unwrap_or_else(|| workspace_lane_label(&lane.address.name));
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
    let awaiting = shell
        .ui
        .sidebar_state
        .awaiting_input
        .get(&addr)
        .copied()
        .unwrap_or(false);

    // 1. Active Lane Header — 1 行フラットの図・地。図は Lane 名だけ、他（Repo / ブランチ / home dir）は地。
    let open_cwd = cwd.clone();
    let board_allowed = shell.active_section == super::NavSection::Lanes;
    let board_open = board_allowed && shell.board_ui.open;
    let board_unread = if board_allowed {
        shell.active_lane_board_unread()
    } else {
        0
    };
    let board_count = if board_allowed {
        shell.active_lane_board_count()
    } else {
        0
    };
    let board_btn_label = board_chip_label(board_unread, board_count);

    let home = dirs::home_dir();
    let home_label = workspace_home_dir_label(&cwd, &repo_path, home.as_deref());
    // `.vp.kdl` の表示名・アイコン（無ければ従来の表示名だけ）
    let repo_badge = shell.repo_badge(&repo_path);
    let repo_display = repo_badge.display_name(&repo_name);

    let mut header_left = div()
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_S));
    // ①（地）Repo 名。root（Lead）lane は同じ地クラスタの先頭に `Compass` を置く
    let is_root_lane = !is_sub_lane(&lane);
    if is_root_lane || !repo_display.is_empty() {
        let mut repo_cluster = div()
            .min_w_0()
            .flex_shrink(0.25)
            .flex()
            .items_center()
            .gap(logical_px(4.0));
        if is_root_lane {
            repo_cluster = repo_cluster.child(render_lead_compass(11.0, 1.0, &theme));
        }
        if !repo_display.is_empty() {
            // Compass → Repo アイコン → Repo 名（アイコンは Repo 名の直前）
            // Luau アイコンの ctx: 表示中の lane が代表（フォーカス中）
            let icon_ctx = lane_repo_icon_ctx(
                shell,
                &theme,
                &repo_path,
                &lane,
                is_lane_needs_you(&shell.ui.sidebar_state, &shell.ui.wire_unread_counts, &lane),
                true,
                super::ambient_path::AmbientTuning::from_metrics(
                    &super::editor_host::read_editor_metrics(&shell.editor_host, cx),
                    cx.creo_reduced_motion(),
                ),
            );
            repo_cluster = repo_cluster.children(super::repo_icon::repo_icon_element(
                &repo_badge,
                super::repo_icon::REPO_ICON_WORKSPACE_PX,
                to_rgba(theme.text_tertiary),
                &icon_ctx,
            ));
            repo_cluster = repo_cluster.child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                    .font_weight(gpui::FontWeight::NORMAL)
                    .text_color(to_rgba(theme.text_tertiary))
                    .child(SharedString::from(repo_display)),
            );
        }
        header_left = header_left.child(repo_cluster);
    }
    // ②（図）Lane 名 — 最も縮みにくい主役。ダブルクリックで session 名を編集する。
    let title_el = match shell.render_session_title_editor(
        &addr,
        super::session_title_edit::TitleEditSurface::Header,
        cx,
    ) {
        Some(editor) => editor,
        None => {
            let edit_addr = addr.clone();
            div()
                .id("ws-lane-title")
                .min_w_0()
                .flex_shrink(0.02)
                .truncate()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_M))
                .font_weight(super::SESSION_TITLE_FONT_WEIGHT)
                .text_color(to_rgba(theme.text_primary))
                .child(SharedString::from(lane_label))
                .on_click(
                    cx.listener(move |shell, ev: &gpui::ClickEvent, window, cx| {
                        if super::session_title_edit::is_title_edit_click(ev.click_count()) {
                            shell.begin_session_title_edit(
                                edit_addr.clone(),
                                super::session_title_edit::TitleEditSurface::Header,
                                window,
                                cx,
                            );
                        }
                    }),
                )
                .into_any_element()
        }
    };
    header_left = header_left.child(title_el);
    // ③（地）ブランチ名
    let has_branch = branch.is_some();
    if let Some(br) = branch {
        header_left = header_left.child(
            div()
                .min_w_0()
                .flex_shrink(0.3)
                .flex()
                .items_center()
                .gap(logical_px(3.0))
                .child(
                    CreoIcon::new(CreoIconName::GitBranch)
                        .size(CreoIconSize::Custom(logical_px(11.0)))
                        .color(creo_ui_gpui::to_hsla(theme.text_tertiary)),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .font_weight(gpui::FontWeight::NORMAL)
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(br)),
                ),
        );
    }
    // ④（地）Lane Home Dir — 幅が足りないときは最初に省略される
    if let Some(dir) = home_label {
        let text = if has_branch { format!("· {dir}") } else { dir };
        header_left = header_left.child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .font_weight(gpui::FontWeight::NORMAL)
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(text)),
        );
    }

    // 右上の Board / Open in Terminal / Lane Summary は地側チップ（浮き出たボタンにしない）。
    // Board は未読があるときだけ数字のバッジを添え、閉じていればブランド色で知らせる。
    let chip_hover_bg = to_rgba(theme.surface_bg_emphasis);
    // アイコンの隣のショートカット案内は Settings の「ショートカット表示」に従う（OFF ならアイコンだけ）
    let show_hints = shell.ui.settings.show_shortcut_hints_enabled();
    let is_macos = cfg!(target_os = "macos");
    let board_fg = super::board_pane::board_toggle_icon_color(&theme, board_open, board_unread);
    let mut board_chip = div()
        .id("ws-toggle-board")
        .role(gpui::Role::Button)
        .aria_label(SharedString::from(board_btn_label))
        .flex_shrink_0()
        .h(logical_px(20.0))
        .px(logical_px(5.0))
        .rounded(logical_px(tokens::RADIUS_XS))
        .flex()
        .items_center()
        .gap(logical_px(3.0))
        .cursor_pointer()
        .hover(move |s| s.bg(chip_hover_bg))
        .child(
            CreoIcon::from_svg_bytes(super::board_pane::board_icon_svg())
                .size(CreoIconSize::Xs)
                .color(creo_ui_gpui::to_hsla(board_fg)),
        );
    if board_unread > 0 {
        board_chip = board_chip.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(to_rgba(board_fg))
                .child(SharedString::from(board_unread.to_string())),
        );
    }
    if let Some(hint) = HeaderShortcut::Board.visible_hint(show_hints, is_macos) {
        board_chip = board_chip.child(header_shortcut_hint(hint, &theme));
    }
    if board_open {
        board_chip = board_chip.bg(chip_hover_bg);
    }
    let board_chip = board_chip.on_click(cx.listener(|shell, _ev, _win, cx| {
        shell.toggle_board(cx);
    }));
    let mut terminal_chip = div()
        .id("ws-open-terminal")
        .role(gpui::Role::Button)
        .aria_label("Open in Terminal")
        .flex_shrink_0()
        .h(logical_px(20.0))
        .px(logical_px(5.0))
        .rounded(logical_px(tokens::RADIUS_XS))
        .flex()
        .items_center()
        .gap(logical_px(3.0))
        .child(
            CreoIcon::from_svg_bytes(super::board_pane::terminal_icon_svg())
                .size(CreoIconSize::Xs)
                .color(creo_ui_gpui::to_hsla(theme.text_tertiary)),
        );
    if let Some(hint) = HeaderShortcut::Terminal.visible_hint(show_hints, is_macos) {
        terminal_chip = terminal_chip.child(header_shortcut_hint(hint, &theme));
    }
    if cwd.is_empty() {
        terminal_chip = terminal_chip.opacity(0.5);
    } else {
        terminal_chip = terminal_chip
            .cursor_pointer()
            .hover(move |s| s.bg(chip_hover_bg))
            .on_click(cx.listener(move |shell, _ev, _win, _cx| {
                shell.open_lane_in_terminal(open_cwd.clone());
            }));
    }

    // Lane Summary（他セッションの活動ダイジェスト）— メガフォンの単色アイコン。開いている間は Board と同じ選択ハイライト。
    let mut lane_summary_chip = div()
        .id("ws-lane-summary")
        .role(gpui::Role::Button)
        .aria_label(LANE_SUMMARY_ARIA_LABEL)
        .flex_shrink_0()
        .h(logical_px(20.0))
        .px(logical_px(5.0))
        .rounded(logical_px(tokens::RADIUS_XS))
        .flex()
        .items_center()
        .gap(logical_px(3.0))
        .cursor_pointer()
        .hover(move |s| s.bg(chip_hover_bg))
        .child(
            CreoIcon::from_svg_bytes(super::observation::lane_summary_icon_svg())
                .size(CreoIconSize::Xs)
                .color(creo_ui_gpui::to_hsla(if shell.observation_ui.open {
                    theme.text_primary
                } else {
                    theme.text_tertiary
                })),
        );
    if let Some(hint) = HeaderShortcut::LaneSummary.visible_hint(show_hints, is_macos) {
        lane_summary_chip = lane_summary_chip.child(header_shortcut_hint(hint, &theme));
    }
    if shell.observation_ui.open {
        lane_summary_chip = lane_summary_chip.bg(chip_hover_bg);
    }
    let lane_summary_chip = lane_summary_chip.on_click(cx.listener(|shell, _ev, _win, cx| {
        super::observation::toggle(shell, cx);
    }));

    let header = div()
        .w_full()
        .px(logical_px(tokens::SPACING_M))
        .py(logical_px(6.0))
        .bg(to_rgba(theme.surface_bg_subtle))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .items_center()
        .justify_between()
        .gap(logical_px(tokens::SPACING_M))
        .child(header_left)
        .child({
            let mut right = div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(logical_px(2.0));
            if board_allowed {
                right = right.child(board_chip);
            }
            right.child(terminal_chip).child(lane_summary_chip)
        });

    // 2. 並列ペインの layout と UI の focus をライブな session 一覧に合わせる（クライアントが正本）
    let reg = lane.sessions.clone().filter(|reg| !reg.sessions.is_empty());
    let (layout, focused_key) = match reg.as_ref() {
        Some(reg) => {
            let live_keys: Vec<u32> = reg.sessions.iter().map(|s| s.key).collect();
            shell.prune_chat_pane_state(&addr, &live_keys);
            shell.reconcile_lane_pane_layout(&addr, &live_keys, reg.focused)
        }
        None => (creo_ui_gpui::PaneLayout::default(), 1),
    };
    let visible_keys = super::workspace_panes::visible_session_keys(&layout);
    let total_sessions = reg.as_ref().map_or(0, |r| r.sessions.len());
    let multi_tab = total_sessions > 1;
    // 3. Session Tabs Row: 複数タブ時は縦棒仕切り + 選択セル全面の明るい面 + 上部 2px バー、単独時は静かな地 1 行
    let mut tabs_row = div()
        .w_full()
        .min_h(logical_px(SESSION_TABS_ROW_HEIGHT_PX))
        .bg(to_rgba(theme.surface_bg_subtle))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_wrap()
        .items_center();
    tabs_row = if multi_tab {
        tabs_row.gap(logical_px(0.0))
    } else {
        tabs_row
            .px(logical_px(tokens::SPACING_M))
            .py(logical_px(tokens::SPACING_XS))
            .gap(logical_px(tokens::SPACING_XS))
    };

    if let Some(reg) = reg.as_ref() {
        for s in &reg.sessions {
            let attention = session_attention_for(shell, &addr, reg, s, awaiting);
            let tab = SessionTabView {
                entry: s,
                attention,
                total_sessions,
                focused: s.key == focused_key,
                visible: visible_keys.contains(&s.key),
                show_lead_mark: should_show_lead_badge(reg, s.key),
                can_close: multi_tab && s.key != reg.root,
                show_split_toggle: multi_tab,
            };
            tabs_row = tabs_row.child(render_session_tab(&addr, &tab, &theme, cx));
        }
    } else {
        tabs_row = tabs_row.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("セッション情報待機中…"),
        );
    }

    let plus_lane = addr.clone();
    let menu_open = shell.chat_ui.new_pane_menu_open;
    let plus_btn = render_ground_chip(
        "ws-new-session-btn",
        "",
        Some(CreoIconName::Plus),
        menu_open,
        false,
        &theme,
    )
    .aria_label("新しいペインを追加")
    .on_click(cx.listener(move |shell, _ev, _win, cx| {
        shell.toggle_new_pane_menu(plus_lane.clone(), cx);
    }));
    tabs_row = if multi_tab {
        tabs_row.child(
            div()
                .px(logical_px(tokens::SPACING_XS))
                .flex()
                .items_center()
                .child(plus_btn),
        )
    } else {
        tabs_row.child(plus_btn)
    };

    let new_pane_popover = menu_open.then(|| render_new_pane_popover(shell, &addr, cx));

    // 4. 本体: 表示中の session を CreoPaneContainer × CreoPane で並べる。
    // Board は `NavSection::Lanes` でのみ描画する（Lanes 側で Maximized / Open にしても World Center を壊さない）。
    // Board 最大化中は組み立てない（`render_chat_view` の `ChatAutoScrollState::sync_frame` を、
    // `CreoScrollList` が実際に mount / prepaint されるフレームだけで回すため）。
    let render_body = should_render_workspace_body(board_open, shell.board_ui.width_mode);
    let visible_chat_keys: Vec<(String, u32)> = reg
        .as_ref()
        .map(|reg| {
            visible_keys
                .iter()
                .filter(|k| reg.sessions.iter().any(|s| s.key == **k && s.mode != "tui"))
                .map(|k| (addr.clone(), *k))
                .collect()
        })
        // session 一覧が未到着の間は、root を Chat として出している（下の分岐）のでそれを残す
        .unwrap_or_else(|| vec![(addr.clone(), focused_key)]);
    // Board 最大化中は 1 つも描かないので、全 Chat ペインを「隠れている」として扱う
    let rendered_chat_keys: &[(String, u32)] = if render_body { &visible_chat_keys } else { &[] };
    crate::chat::view::sync_rendered_chats(
        &mut shell.chat_ui.scrolls,
        &mut shell.ui.chat_models,
        rendered_chat_keys,
    );

    let body: Option<AnyElement> = if !render_body {
        shell.pane_drag = None;
        None
    } else if let Some(reg) = reg.as_ref() {
        Some(render_pane_area(
            shell,
            &addr,
            &cwd,
            reg,
            focused_key,
            &layout,
            &visible_keys,
            awaiting,
            window,
            cx,
        ))
    } else {
        // session 一覧が未到着: 従来どおり lane の root（key 1）を Chat として出す
        shell.chat_ui.text_cache.begin_frame();
        let el = render_chat_view(shell, &addr, focused_key, None, awaiting, &cwd, window, cx);
        shell.chat_ui.text_cache.end_frame();
        Some(el)
    };

    let main_content: AnyElement = if board_open {
        let board_el = super::board_pane::render_board_pane(shell, &repo_path, &lane, window, cx);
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
        shell.board_ui.clear_image_viewer(cx);
        shell.board_ui.teardown_browser();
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
    let main_content: AnyElement = if shell.observation_ui.open {
        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_row()
            .child(div().flex_1().min_w_0().min_h_0().child(main_content))
            .child(super::observation::render_pane(shell, cx))
            .into_any_element()
    } else {
        main_content
    };
    root.child(main_content).into_any_element()
}

/// session の状態語。lane 単位の awaiting 通知は root session にだけ付ける。
fn session_attention_for(
    shell: &VpShell,
    lane: &str,
    reg: &LaneSessionsWire,
    entry: &LaneSessionEntryWire,
    lane_awaiting: bool,
) -> SessionAttention {
    let chat = shell
        .ui
        .chat_models
        .get(lane)
        .and_then(|sessions| sessions.get(&entry.key));
    resolve_session_attention(entry, chat, lane_awaiting && entry.key == reg.root)
}

/// タブ行の標準高さ（単独時の `4 + 26 + 4` と一致させ、2 枚目追加時も縦位置が揺れないようにする）。
const SESSION_TABS_ROW_HEIGHT_PX: f32 = 34.0;

/// 1 タブを描くための材料（calculation の結果）。
struct SessionTabView<'a> {
    entry: &'a LaneSessionEntryWire,
    attention: SessionAttention,
    total_sessions: usize,
    focused: bool,
    visible: bool,
    show_lead_mark: bool,
    can_close: bool,
    show_split_toggle: bool,
}

/// タブ 1 枚の図・地装飾（calculation）。
///
/// - 複数セッション（`total_sessions > 1`）:
///   - 各タブセルの右端にフルハイトの縦棒（`show_right_divider`）を置き、タブ間と `+` の手前を仕切る。
///   - 選択中（`focused`）のタブのみセル全面を明るい図の面（`bright_surface`）＋上部 2px バー（`top_bar_px`）とし、
///     他のタブ（並列表示中の非選択タブを含む）はすべて地側に倒す。
/// - 単独セッション（`total_sessions <= 1`）:
///   - 比較対象がないため上部バー・縦棒仕切り・明るい面は出さず、静かな地の 1 行に保つ。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SessionTabChrome {
    pub(crate) multi_tab: bool,
    pub(crate) bright_surface: bool,
    pub(crate) top_bar_px: f32,
    pub(crate) show_right_divider: bool,
}

#[must_use]
pub(crate) const fn session_tab_chrome(total_sessions: usize, focused: bool) -> SessionTabChrome {
    let multi_tab = total_sessions > 1;
    SessionTabChrome {
        multi_tab,
        bright_surface: multi_tab && focused,
        top_bar_px: if multi_tab && focused { 2.0 } else { 0.0 },
        show_right_divider: multi_tab,
    }
}

/// 小さな表示でも輪郭が重ならないように、奥の吹き出しは見える部分だけ描く。
const CHAT_BUBBLES: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"
    fill="none" stroke="black" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">
    <path d="M5 3h9a3 3 0 0 1 3 3v5a3 3 0 0 1-3 3H8l-5 4v-5a3 3 0 0 1-1-2V6a3 3 0 0 1 3-3Z"/>
    <path d="M20 8a3 3 0 0 1 2 3v5a3 3 0 0 1-1 2v4l-5-4h-5a3 3 0 0 1-2-1"/>
</svg>"#;

fn render_session_modes(
    lane: &str,
    s: &LaneSessionEntryWire,
    theme: &creo_ui_gpui::CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let modes = session_mode_icons(s);
    let mut row = div()
        .flex()
        .items_center()
        .flex_shrink_0()
        .gap(logical_px(1.0));
    for &(mode, selected) in modes {
        let label = session_mode_label(mode);
        let icon = if mode == "gui" {
            CreoIcon::from_svg_bytes(CHAT_BUBBLES)
        } else {
            CreoIcon::new(CreoIconName::Terminal)
        };
        if modes.len() == 1 {
            return icon
                .size(CreoIconSize::M)
                .aria_label(label)
                .color(creo_ui_gpui::to_hsla(theme.text_secondary))
                .into_any_element();
        }
        let color = if selected {
            theme.brand_primary
        } else {
            theme.text_secondary
        };
        let mut button = div()
            .id(SharedString::from(format!(
                "ws-mode-{lane}-{}-{mode}",
                s.key
            )))
            .role(gpui::Role::Button)
            .aria_label(SharedString::from(if selected {
                format!("{label}（選択中）")
            } else {
                format!("{label} に切り替え")
            }))
            .flex()
            .items_center()
            .justify_center()
            .w(logical_px(23.0))
            .h(logical_px(20.0))
            .rounded(logical_px(tokens::RADIUS_XS))
            .child(
                icon.size(CreoIconSize::M)
                    .color(creo_ui_gpui::to_hsla(color)),
            );
        button = if selected {
            button.bg(to_rgba(color).alpha(0.16))
        } else {
            let hover = to_rgba(theme.surface_border_subtle);
            button.cursor_pointer().hover(move |st| st.bg(hover))
        };
        let lane = lane.to_string();
        let key = s.key;
        row = row.child(button.on_click(cx.listener(
            move |shell, ev: &gpui::ClickEvent, _win, cx| {
                // ⌘クリックは親タブの並列表示トグルに渡す。
                if ev.modifiers().platform {
                    return;
                }
                cx.stop_propagation();
                if !selected {
                    shell.set_session_mode(lane.clone(), key, mode.to_string(), cx);
                }
            },
        )));
    }
    row.into_any_element()
}

fn render_session_tab(
    lane: &str,
    tab: &SessionTabView<'_>,
    theme: &creo_ui_gpui::CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let s = tab.entry;
    let chrome = session_tab_chrome(tab.total_sessions, tab.focused);
    let text_color = if tab.focused {
        theme.text_primary
    } else {
        theme.text_secondary
    };
    let icon_opacity = if tab.focused || !chrome.multi_tab {
        1.0
    } else {
        0.78
    };
    let hover_bg = to_rgba(theme.surface_bg_emphasis);

    let tab_lane = lane.to_string();
    let tab_key = s.key;
    let mut main = div()
        .id(SharedString::from(format!("ws-sess-{lane}-{}", s.key)))
        .role(gpui::Role::Tab)
        .aria_label(SharedString::from(session_tab_text(s, tab.attention)))
        .cursor_pointer()
        .flex()
        .items_center()
        .gap(logical_px(5.0))
        .whitespace_nowrap()
        .on_click(cx.listener(move |shell, ev: &gpui::ClickEvent, _win, cx| {
            let kind = tab_click_kind(ev.modifiers().platform);
            shell.click_session_tab(tab_lane.clone(), tab_key, kind, cx);
        }))
        .child(
            div().flex_shrink_0().child(
                PresenceDot::new(
                    SharedString::from(format!("ws-sess-dot-{lane}-{}", s.key)),
                    tab.attention.presence(),
                )
                .diameter(7.0),
            ),
        );
    main = if chrome.multi_tab {
        main.h_full().pl(logical_px(12.0)).pr(logical_px(4.0))
    } else {
        main.h(logical_px(26.0))
            .px(logical_px(3.0))
            .rounded(logical_px(tokens::RADIUS_XS))
            .hover(move |st| st.bg(hover_bg))
    };

    // 内側の部分的な小箱は作らず、識別情報とモードをフラットに並べる（選択中の明るい面はタブセル全面に敷く）。
    let mut identity = div()
        .flex()
        .items_center()
        .flex_shrink_0()
        .gap(logical_px(4.0));
    let tab_model = resolve_session_entry_model_label(s);
    if let Some(icon) = render_lane_agent_icon(
        &s.agent,
        tab_model.as_deref(),
        12.0,
        creo_ui_gpui::to_hsla(text_color),
        icon_opacity,
    ) {
        identity = identity.child(icon);
    }
    if tab.show_lead_mark {
        // root（Lead）session の印は地側の `Compass`（図にしない）
        identity = identity.child(render_lead_compass(10.0, icon_opacity, theme));
    }
    let identity = identity
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .font_weight(super::SESSION_TITLE_FONT_WEIGHT)
                .text_color(to_rgba(text_color))
                .child(session_tab_identity_text(s)),
        )
        .child(render_session_modes(lane, s, theme, cx));
    let main = main.child(identity);

    let mut cell = div().flex().items_center().gap(logical_px(2.0)).child(main);

    if chrome.multi_tab {
        cell = cell
            .h(logical_px(SESSION_TABS_ROW_HEIGHT_PX))
            .pr(logical_px(8.0));
        if chrome.bright_surface {
            cell = cell.bg(to_rgba(theme.surface_surface));
        } else {
            cell = cell.hover(move |st| st.bg(hover_bg));
        }
        if chrome.show_right_divider {
            cell = cell
                .border_r_1()
                .border_color(to_rgba(theme.surface_border_subtle));
        }
    }

    // 並列表示トグル（⌘+クリックと同じ）
    if tab.show_split_toggle {
        let split_lane = lane.to_string();
        let split_key = s.key;
        cell = cell.child(
            render_ground_chip(
                SharedString::from(format!("ws-split-{lane}-{}", s.key)),
                "",
                Some(CreoIconName::SidebarRight),
                tab.visible,
                false,
                theme,
            )
            .aria_label(if tab.visible {
                "並列表示から外す（⌘+クリック）"
            } else {
                "並列表示に加える（⌘+クリック）"
            })
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                shell.click_session_tab(split_lane.clone(), split_key, TabClick::ToggleSplit, cx);
            })),
        );
    }

    if tab.can_close {
        let rm_lane = lane.to_string();
        let rm_key = s.key;
        cell = cell.child(
            render_ground_chip(
                SharedString::from(format!("ws-close-{lane}-{}", s.key)),
                "",
                Some(CreoIconName::Close),
                false,
                false,
                theme,
            )
            .aria_label("セッションを閉じる")
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                shell.remove_session(rm_lane.clone(), rm_key, cx);
            })),
        );
    }

    // 複数タブの選択中セルのみ、左の縦棒〜右の縦棒まで上縁（top_0）に 2px のブランド色バーを通す。
    if chrome.top_bar_px > 0.0 {
        cell = cell.relative().child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .h(logical_px(chrome.top_bar_px))
                .bg(to_rgba(theme.brand_primary)),
        );
    }

    cell.into_any_element()
}

/// 表示中の session を `CreoPaneContainer` × `CreoPane` で並べる。スプリッタのドラッグ用に、
/// 領域の実寸を prepaint で測り、ドラッグ中だけ window 全体のマウス移動 / 離しを拾う。
#[allow(clippy::too_many_arguments)]
fn render_pane_area(
    shell: &mut VpShell,
    addr: &str,
    cwd: &str,
    reg: &LaneSessionsWire,
    focused_key: u32,
    layout: &creo_ui_gpui::PaneLayout,
    visible_keys: &[u32],
    lane_awaiting: bool,
    window: &mut Window,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let multi_pane = visible_keys.len() > 1;
    shell.chat_ui.text_cache.begin_frame();
    let mut container =
        CreoPaneContainer::new(SharedString::from(format!("ws-panes-{addr}")), layout)
            .min_column_width(PANE_MIN_COLUMN_WIDTH_PX)
            .min_row_height(PANE_MIN_ROW_HEIGHT_PX);
    for &key in visible_keys {
        let Some(entry) = reg.sessions.iter().find(|s| s.key == key).cloned() else {
            continue;
        };
        let focused = key == focused_key;
        let is_root_awaiting = lane_awaiting && key == reg.root;
        let body = if entry.mode == "tui" {
            render_console_pane_body(shell, addr, reg, &entry, is_root_awaiting, window, cx)
        } else {
            render_chat_view(
                shell,
                addr,
                key,
                Some(&entry),
                is_root_awaiting,
                cwd,
                window,
                cx,
            )
        };
        let attention = session_attention_for(shell, addr, reg, &entry, lane_awaiting);
        let header = multi_pane.then(|| render_pane_header(&entry, attention, &theme));
        let focus_lane = addr.to_string();
        let weak = cx.weak_entity();
        // 並列表示の Pane は角丸だが、中身（composer の地・terminal）は矩形なので下を空ける
        let body = if multi_pane {
            div()
                .size_full()
                .min_h_0()
                .flex()
                .flex_col()
                .pb(logical_px(PANE_CORNER_CLEARANCE_PX))
                .child(body)
                .into_any_element()
        } else {
            body
        };
        let pane = CreoPane::new(SharedString::from(format!("ws-pane-{addr}-{key}")), body)
            .header_opt(header)
            .focused(focused && multi_pane)
            .multi_pane(multi_pane)
            .on_focus(move |_ev, _win, cx| {
                if focused {
                    return;
                }
                let lane = focus_lane.clone();
                let _ = weak.update(cx, |shell, cx| {
                    shell.focus_session_from_ui(lane, key, cx);
                });
            });
        container = container.pane(super::workspace_panes::pane_id_for_session(key), pane);
    }
    shell.chat_ui.text_cache.end_frame();

    let down_weak = cx.weak_entity();
    let down_lane = addr.to_string();
    let dbl_weak = cx.weak_entity();
    let dbl_lane = addr.to_string();
    container = container
        .on_splitter_mouse_down(move |splitter, ev, _win, cx| {
            let splitter = splitter.clone();
            let lane = down_lane.clone();
            let position = ev.position;
            let _ = down_weak.update(cx, |shell, cx| {
                shell.begin_pane_drag(lane, splitter, position, cx);
            });
        })
        .on_splitter_double_click(move |_splitter, _win, cx| {
            let lane = dbl_lane.clone();
            let _ = dbl_weak.update(cx, |shell, cx| {
                shell.equalize_lane_panes(&lane, cx);
            });
        });

    let bounds_cell = shell.pane_area_bounds.clone();
    let dragging = shell.pane_drag.is_some();
    let move_weak = cx.weak_entity();
    let up_weak = cx.weak_entity();
    let tracker = canvas(
        move |bounds, _window, _cx| {
            bounds_cell.set(Some(bounds));
        },
        move |_bounds, (), window, _cx| {
            if !dragging {
                return;
            }
            // ドラッグ中はポインタが子のペイン（terminal 等）の上にあっても拾えるよう、
            // hitbox に依らない window の Capture phase で受ける
            window.on_mouse_event(move |ev: &MouseMoveEvent, phase, _window, cx| {
                if phase != DispatchPhase::Capture {
                    return;
                }
                let position = ev.position;
                let pressed = ev.pressed_button;
                let _ = move_weak.update(cx, |shell, cx| {
                    shell.update_pane_drag(position, pressed, cx);
                });
            });
            window.on_mouse_event(move |_ev: &MouseUpEvent, phase, _window, cx| {
                if phase != DispatchPhase::Capture {
                    return;
                }
                let _ = up_weak.update(cx, |shell, cx| {
                    shell.end_pane_drag(cx);
                });
            });
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full();

    div()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .w_full()
        .relative()
        .flex()
        .p(logical_px(if multi_pane {
            tokens::SPACING_XS
        } else {
            0.0
        }))
        .bg(to_rgba(theme.surface_bg_base))
        .child(tracker)
        .child(container)
        .into_any_element()
}

/// 並列表示の Pane の下に空ける幅。矩形の中身の下 2 隅が角丸（`RADIUS_S`）の外へ出ないようにする。
const PANE_CORNER_CLEARANCE_PX: f32 = 3.0;

/// 並列表示のときだけ各ペインの頭に出す 1 行（どの session かを示す）。
fn render_pane_header(
    entry: &LaneSessionEntryWire,
    attention: SessionAttention,
    theme: &creo_ui_gpui::CreoTheme,
) -> AnyElement {
    let mut row = div()
        .w_full()
        .h(logical_px(22.0))
        .rounded_t(logical_px(tokens::RADIUS_S - 1.0))
        .px(logical_px(tokens::SPACING_S))
        .flex()
        .items_center()
        .gap(logical_px(5.0))
        .bg(to_rgba(theme.surface_bg_subtle))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .child(
            div().flex_shrink_0().child(
                PresenceDot::new(
                    SharedString::from(format!("ws-pane-dot-{}", entry.key)),
                    attention.presence(),
                )
                .diameter(6.0),
            ),
        );
    let pane_model = resolve_session_entry_model_label(entry);
    if let Some(icon) = render_lane_agent_icon(
        &entry.agent,
        pane_model.as_deref(),
        11.0,
        creo_ui_gpui::to_hsla(theme.text_secondary),
        1.0,
    ) {
        row = row.child(icon);
    }
    row.child(
        div()
            .min_w_0()
            .truncate()
            .text_size(logical_px(10.0))
            .text_color(to_rgba(theme.text_secondary))
            .child(SharedString::from(session_pane_header_text(entry))),
    )
    .into_any_element()
}

/// Console（PTY）ペインの本体: Chat と共通語彙の Status 行 + terminal view。
fn render_console_pane_body(
    shell: &mut VpShell,
    addr: &str,
    reg: &LaneSessionsWire,
    entry: &LaneSessionEntryWire,
    lane_awaiting: bool,
    window: &mut Window,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme_for_window(window);
    let editor_metrics = super::editor_host::read_editor_metrics(&shell.editor_host, cx);
    let font_size_px = editor_metrics.terminal_font_size;
    let status_max = editor_metrics.chat_status_max_chars;
    let term_view = shell.ensure_terminal_view(addr, entry.key, font_size_px, cx);
    let (term_title, display_offset, has_selection) = {
        let emu_arc = shell.ui.ensure_terminal_emulator(addr, entry.key);
        let emu = emu_arc.lock().unwrap_or_else(|e| e.into_inner());
        (
            emu.title().map(str::to_string),
            emu.display_offset(),
            emu.has_selection(),
        )
    };

    let settle_now = crate::ui::ambient_path::ambient_elapsed_secs();
    shell
        .chat_ui
        .pill_settle
        .begin_pane(addr, entry.key, settle_now);
    let pill = resolve_session_status_pill(Some(entry), None, lane_awaiting, true);
    let status_u = observe_status_pill(shell, addr, entry.key, pill.active, cx);
    if shell.chat_ui.pill_settle.has_live_settle(settle_now) {
        window.request_animation_frame();
    }

    let mut toolbar_left = div()
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .child(render_settle_pill(
            pill.format_text(status_max),
            pill.icon,
            pill.tone,
            status_u,
            &theme,
        ));

    if let Some(now) = resolve_session_status_now(Some(entry), None, term_title.as_deref()) {
        let clamped_now = format_one_liner(&now, status_max);
        if !clamped_now.is_empty() {
            toolbar_left = toolbar_left.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_secondary))
                    .whitespace_nowrap()
                    .truncate()
                    .child(SharedString::from(clamped_now)),
            );
        }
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
        .gap(logical_px(2.0))
        .flex_shrink_0()
        .child({
            let copy_chip = render_ground_chip(
                SharedString::from(format!("ws-term-copy-{addr}-{}", entry.key)),
                "Copy",
                None,
                false,
                !has_selection,
                &theme,
            );
            // 選択が無いときは押せない（disabled のチップには click を付けない）
            if has_selection {
                copy_chip.on_click(move |_ev, _win, cx| {
                    copy_view.update(cx, |v, cx| {
                        v.copy_selection(cx);
                    });
                })
            } else {
                copy_chip
            }
        })
        .child(
            render_ground_chip(
                SharedString::from(format!("ws-term-paste-{addr}-{}", entry.key)),
                "Paste",
                None,
                false,
                false,
                &theme,
            )
            .on_click(move |_ev, _win, cx| {
                paste_view.update(cx, |v, cx| {
                    v.paste_from_clipboard(cx);
                });
            }),
        )
        .child(
            render_ground_chip(
                SharedString::from(format!("ws-term-clear-{addr}-{}", entry.key)),
                "Clear",
                None,
                false,
                false,
                &theme,
            )
            .on_click(move |_ev, _win, cx| {
                clear_view.update(cx, |v, cx| {
                    v.clear_scrollback_and_redraw(cx);
                });
            }),
        );

    if entry.chat_capable {
        let switch_lane = addr.to_string();
        let switch_key = entry.key;
        toolbar_right = toolbar_right.child(
            render_ground_chip(
                SharedString::from(format!("ws-console-switch-chat-{}", entry.key)),
                "Chat へ切替",
                Some(CreoIconName::Chat),
                false,
                false,
                &theme,
            )
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                shell.set_session_mode(switch_lane.clone(), switch_key, "gui".to_string(), cx);
            })),
        );
    }

    if let Some(short_addr) = session_short_address(entry) {
        let mono_font = creo_ui_gpui::build_mono_font_for_platform(
            cx.creo_mono_font_family(),
            creo_ui_gpui::FontPlatform::current(),
        );
        toolbar_right = toolbar_right.child(render_session_address_chip(
            SharedString::from(format!("ws-term-session-addr-{addr}-{}", entry.key)),
            short_addr,
            mono_font,
            &theme,
        ));
    }

    if can_promote_session_to_lead(reg, entry.key) {
        let promote_lane = addr.to_string();
        let promote_key = entry.key;
        let promote_label = promote_lead_button_label(
            shell.ui.settings.show_shortcut_hints_enabled(),
            cfg!(target_os = "macos"),
        );
        toolbar_right = toolbar_right.child(
            render_ground_chip(
                SharedString::from(format!("ws-term-promote-lead-{}", entry.key)),
                promote_label,
                Some(CreoIconName::Compass),
                false,
                false,
                &theme,
            )
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                shell.promote_session_to_lead(promote_lane.clone(), promote_key, cx);
            })),
        );
    } else if should_show_lead_badge(reg, entry.key) {
        toolbar_right = toolbar_right.child(render_ground_badge(
            "Lead",
            Some(CreoIconName::Compass),
            &theme,
        ));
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
        .controls(
            "vp-terminal",
            "Terminal Console",
            &super::editor_host::vp_terminal_controls(),
            window,
            cx,
        )
        .into_any_element()
}

fn render_new_pane_popover(shell: &VpShell, lane: &str, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = shell.creo_theme(cx);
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
pub(crate) fn workspace_lane_label(raw_name: &str) -> String {
    let trimmed = raw_name.trim();
    if trimmed.is_empty() {
        vp_paths::ROOT_LANE_NAME.to_string()
    } else {
        trimmed.to_string()
    }
}

/// 絶対パスを表示用に整える（calculation）。`home_dir` 配下なら `~` に畳む。
/// 文字列の前方一致ではなく `Path::strip_prefix`（要素単位）なので `/Users/mako2` は `/Users/mako` に誤一致しない。
#[must_use]
fn shorten_home_path(raw_path: &str, home_dir: Option<&std::path::Path>) -> Option<String> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(home) = home_dir
        && let Ok(rel) = std::path::Path::new(trimmed).strip_prefix(home)
    {
        return Some(if rel.as_os_str().is_empty() {
            "~".to_string()
        } else {
            format!("~/{}", rel.display())
        });
    }
    Some(trimmed.to_string())
}

/// ヘッダに出す Lane Home Dir。`cwd` が空なら repo のパスに倒す。
#[must_use]
fn workspace_home_dir_label(
    cwd: &str,
    repo_path: &str,
    home_dir: Option<&std::path::Path>,
) -> Option<String> {
    let source = if cwd.trim().is_empty() {
        repo_path
    } else {
        cwd
    };
    shorten_home_path(source, home_dir)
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

impl VpShell {
    /// lane の `PaneLayout` をライブな session 一覧に合わせ、UI の focus と一緒に返す。
    /// layout は変わったときだけ保存する。表示セットと UI の focus はクライアントが正本で、
    /// daemon の `focused` は初回にしか使わない（`workspace_panes::reconcile_lane_pane_layout`）。
    pub(crate) fn reconcile_lane_pane_layout(
        &mut self,
        lane: &str,
        live_keys: &[u32],
        reported_focus: u32,
    ) -> (creo_ui_gpui::PaneLayout, u32) {
        let mut pending_new = self.ui.pending_new_sessions.get(lane).copied().unwrap_or(0);
        let layouts = &mut self.ui.persist.session.lane_pane_layouts;
        let (next, soloed) = super::workspace_panes::reconcile_lane_pane_layout(
            layouts.get(lane),
            live_keys,
            reported_focus,
            &mut pending_new,
        );
        if layouts.get(lane) != Some(&next) {
            layouts.insert(lane.to_string(), next.clone());
            // ドラッグ中は離したときにまとめて保存する
            if self.pane_drag.is_none() {
                self.ui.persist.save();
            }
        }
        if pending_new == 0 {
            self.ui.pending_new_sessions.remove(lane);
        } else {
            self.ui
                .pending_new_sessions
                .insert(lane.to_string(), pending_new);
        }

        // `+` で作った session が届いた: UI の focus をそこへ移し、daemon にも片方向で伝える
        if let Some(key) = soloed {
            self.ui_focused_session.insert(lane.to_string(), key);
            self.send_session_focus(lane, key);
        }
        let visible = super::workspace_panes::visible_session_keys(&next);
        let stored = self.ui_focused_session.get(lane).copied();
        let focus = super::workspace_panes::resolve_ui_focus(stored, reported_focus, &visible);
        if !visible.is_empty() && stored != Some(focus) {
            self.ui_focused_session.insert(lane.to_string(), focus);
            // 表示から外れて付け替えた時だけ伝える（daemon の値で UI 側を上書きはしない）
            if stored.is_some() && focus != reported_focus {
                self.send_session_focus(lane, focus);
            }
        }
        (next, focus)
    }

    /// daemon に focus を片方向で伝える（Client → Daemon）。描画中からも呼べるよう notify しない。
    fn send_session_focus(&mut self, lane: &str, session: u32) {
        crate::app::dispatch_window_event(
            crate::events::AppEvent::ConversationSessionFocus {
                lane: lane.to_string(),
                session,
            },
            &mut self.ui,
            &self.runtime,
        );
    }

    /// タブ / ペインの操作から UI の focus を移し、daemon にも伝える。
    pub(crate) fn focus_session_from_ui(
        &mut self,
        lane: String,
        session: u32,
        cx: &mut Context<Self>,
    ) {
        self.ui_focused_session.insert(lane.clone(), session);
        self.sync_inspector_review_targets(cx);
        self.select_session(lane, session, cx);
    }

    /// タブ（または分割チップ）を押した: layout を更新し、必要なら focus を移す。
    pub(crate) fn click_session_tab(
        &mut self,
        lane: String,
        session: u32,
        kind: TabClick,
        cx: &mut Context<Self>,
    ) {
        let Some(reg) = find_lane_sessions(&self.ui.sidebar_state, &lane) else {
            return;
        };
        let reported = reg.focused;
        let live_keys: Vec<u32> = reg.sessions.iter().map(|s| s.key).collect();
        if !live_keys.contains(&session) {
            return;
        }
        let (mut layout, focused) = self.reconcile_lane_pane_layout(&lane, &live_keys, reported);
        let next_focus =
            super::workspace_panes::apply_tab_click(&mut layout, kind, session, focused);
        self.ui
            .persist
            .session
            .lane_pane_layouts
            .insert(lane.clone(), layout);
        self.ui.persist.save();
        if let Some(next) = next_focus {
            self.focus_session_from_ui(lane, next, cx);
        }
        cx.notify();
    }

    pub(crate) fn begin_pane_drag(
        &mut self,
        lane: String,
        splitter: creo_ui_gpui::PaneSplitter,
        position: gpui::Point<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) {
        let last_px = axis_coordinate(&splitter, position);
        self.pane_drag = Some(super::workspace_panes::PaneDragState {
            lane,
            splitter,
            last_px,
        });
        cx.notify();
    }

    /// ドラッグ中のマウス移動。ボタンが離れていたら（領域外で離した等）ドラッグを終える。
    pub(crate) fn update_pane_drag(
        &mut self,
        position: gpui::Point<gpui::Pixels>,
        pressed: Option<gpui::MouseButton>,
        cx: &mut Context<Self>,
    ) {
        if pressed != Some(gpui::MouseButton::Left) {
            self.end_pane_drag(cx);
            return;
        }
        let Some(drag) = self.pane_drag.as_mut() else {
            return;
        };
        let Some(bounds) = self.pane_area_bounds.get() else {
            return;
        };
        let now = axis_coordinate(&drag.splitter, position);
        let delta = now - drag.last_px;
        drag.last_px = now;
        let (extent, min_px) = match super::workspace_panes::splitter_axis(&drag.splitter) {
            super::workspace_panes::SplitAxis::Horizontal => {
                (f32::from(bounds.size.width), PANE_MIN_COLUMN_WIDTH_PX)
            }
            super::workspace_panes::SplitAxis::Vertical => {
                (f32::from(bounds.size.height), PANE_MIN_ROW_HEIGHT_PX)
            }
        };
        let splitter = drag.splitter.clone();
        let Some(layout) = self
            .ui
            .persist
            .session
            .lane_pane_layouts
            .get_mut(&drag.lane)
        else {
            return;
        };
        if super::workspace_panes::apply_splitter_drag(layout, &splitter, delta, extent, min_px) {
            cx.notify();
        }
    }

    pub(crate) fn end_pane_drag(&mut self, cx: &mut Context<Self>) {
        if self.pane_drag.take().is_some() {
            self.ui.persist.save();
            cx.notify();
        }
    }

    /// スプリッタのダブルクリック: 表示中のペインを均等に戻す。
    pub(crate) fn equalize_lane_panes(&mut self, lane: &str, cx: &mut Context<Self>) {
        self.pane_drag = None;
        if let Some(layout) = self.ui.persist.session.lane_pane_layouts.get_mut(lane) {
            layout.equalize();
            self.ui.persist.save();
            cx.notify();
        }
    }
}

/// スプリッタが動かす軸の座標（列の境 = x、行の境 = y）。
fn axis_coordinate(
    splitter: &creo_ui_gpui::PaneSplitter,
    position: gpui::Point<gpui::Pixels>,
) -> f32 {
    match super::workspace_panes::splitter_axis(splitter) {
        super::workspace_panes::SplitAxis::Horizontal => f32::from(position.x),
        super::workspace_panes::SplitAxis::Vertical => f32::from(position.y),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pane::SidebarState;
    use std::collections::HashMap;

    fn titled_lane(titles: &[(u32, Option<&str>)], focused: u32) -> LaneInfo {
        let sessions: Vec<_> = titles
            .iter()
            .map(
                |(k, t)| serde_json::json!({"key": k, "agent": "codex", "mode": "gui", "title": t}),
            )
            .collect();
        serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "gpui", "key": "vp/lane/gpui"},
            "sessions": {"root": 1, "focused": focused, "sessions": sessions}
        }))
        .unwrap()
    }

    #[test]
    fn custom_session_title_follows_ui_focus_and_falls_back_to_claude_rename() {
        let lane = titled_lane(&[(1, Some("lead の名前")), (2, None), (3, Some("  "))], 1);
        let mut ui_focused = HashMap::new();
        let mut claude = HashMap::new();
        // registry の title が最優先
        assert_eq!(
            resolve_lane_custom_session_title(&lane, &ui_focused, &claude).as_deref(),
            Some("lead の名前")
        );
        // UI の focus（チップ切替）に連動し、title が無ければ Claude の /rename
        ui_focused.insert("vp/lane/gpui".to_string(), 2);
        assert_eq!(
            resolve_lane_custom_session_title(&lane, &ui_focused, &claude),
            None
        );
        claude.insert("vp/lane/gpui#2".to_string(), "claude 側".to_string());
        assert_eq!(
            resolve_lane_custom_session_title(&lane, &ui_focused, &claude).as_deref(),
            Some("claude 側")
        );
        // 空白だけの title は未設定扱い
        ui_focused.insert("vp/lane/gpui".to_string(), 3);
        assert_eq!(
            resolve_lane_custom_session_title(&lane, &ui_focused, &claude),
            None
        );
        // registry の title は Claude の名前より優先
        claude.insert("vp/lane/gpui#1".to_string(), "負ける".to_string());
        ui_focused.insert("vp/lane/gpui".to_string(), 1);
        assert_eq!(
            resolve_lane_custom_session_title(&lane, &ui_focused, &claude).as_deref(),
            Some("lead の名前")
        );
    }

    #[test]
    fn optimistic_session_title_applies_and_rolls_back_only_own_write() {
        let mut state = SidebarState::default();
        state.lanes_by_repo.insert(
            "/r".to_string(),
            vec![titled_lane(&[(1, Some("old")), (2, None)], 1)],
        );
        let title = |st: &SidebarState, k: u32| {
            st.lanes_by_repo["/r"][0]
                .sessions
                .as_ref()
                .unwrap()
                .sessions
                .iter()
                .find(|s| s.key == k)
                .unwrap()
                .title
                .clone()
        };
        assert_eq!(
            apply_optimistic_session_title(&mut state, "vp/lane/gpui", 1, Some("new".into())),
            Some(Some("old".to_string()))
        );
        assert_eq!(title(&state, 1).as_deref(), Some("new"));
        // 同値・不明 session・不明 lane は None
        assert_eq!(
            apply_optimistic_session_title(&mut state, "vp/lane/gpui", 1, Some("new".into())),
            None
        );
        assert_eq!(
            apply_optimistic_session_title(&mut state, "vp/lane/gpui", 9, None),
            None
        );
        assert_eq!(
            apply_optimistic_session_title(&mut state, "vp/lane/x", 1, None),
            None
        );
        // 巻き戻しは自分の書いた値のままの時だけ
        rollback_session_title(
            &mut state,
            "vp/lane/gpui",
            1,
            Some("other"),
            Some("old".into()),
        );
        assert_eq!(title(&state, 1).as_deref(), Some("new"));
        rollback_session_title(
            &mut state,
            "vp/lane/gpui",
            1,
            Some("new"),
            Some("old".into()),
        );
        assert_eq!(title(&state, 1).as_deref(), Some("old"));
    }

    #[test]
    fn preview_session_title_flattens_and_clears() {
        assert_eq!(preview_session_title(None), None);
        assert_eq!(preview_session_title(Some(" \n ")), None);
        assert_eq!(
            preview_session_title(Some(" a \n b ")).as_deref(),
            Some("a b")
        );
    }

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
    fn shorten_home_path_collapses_home_prefix_by_path_component() {
        let home = std::path::Path::new("/Users/mako");
        // $HOME ちょうど
        assert_eq!(
            shorten_home_path("/Users/mako", Some(home)).as_deref(),
            Some("~")
        );
        // $HOME 直下・サブディレクトリ
        assert_eq!(
            shorten_home_path("/Users/mako/repos/vp", Some(home)).as_deref(),
            Some("~/repos/vp")
        );
        // lane の worktree
        assert_eq!(
            shorten_home_path(
                "/Users/mako/repos/vp/.vp/lanes/gpui-workspace-header-ground",
                Some(home)
            )
            .as_deref(),
            Some("~/repos/vp/.vp/lanes/gpui-workspace-header-ground")
        );
        // 前方文字列だけ似ている別ユーザーは畳まない
        assert_eq!(
            shorten_home_path("/Users/mako2/foo", Some(home)).as_deref(),
            Some("/Users/mako2/foo")
        );
        // home 不明ならそのまま
        assert_eq!(
            shorten_home_path("/Users/mako/foo", None).as_deref(),
            Some("/Users/mako/foo")
        );
        // 空白のみは None、前後の空白は落とす
        assert_eq!(shorten_home_path("  \t ", Some(home)), None);
        assert_eq!(shorten_home_path("", None), None);
        assert_eq!(
            shorten_home_path("  /Users/mako/x  ", Some(home)).as_deref(),
            Some("~/x")
        );
    }

    #[test]
    fn workspace_home_dir_label_falls_back_to_repo_path_when_cwd_is_blank() {
        let home = std::path::Path::new("/Users/mako");
        assert_eq!(
            workspace_home_dir_label("/Users/mako/a", "/Users/mako/b", Some(home)).as_deref(),
            Some("~/a")
        );
        assert_eq!(
            workspace_home_dir_label("   ", "/Users/mako/b", Some(home)).as_deref(),
            Some("~/b")
        );
        assert_eq!(workspace_home_dir_label("", "", Some(home)), None);
    }

    #[test]
    fn workspace_header_labels_use_display_repo_name_and_trimmed_lane_and_branch() {
        use super::super::lanes_layers::display_repo_name;
        assert_eq!(display_repo_name("vantage-point"), "Vantage Point");
        assert_eq!(display_repo_name("   "), "");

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
            "claude", "codex", "grok", "opencode", "agy", "muse", "bokka", "vpcode",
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
    fn session_tab_chrome_shows_top_bar_dividers_and_bright_surface_only_when_multi_tab() {
        // 単独セッション: 上部バーなし・縦棒仕切りなし・明るい図面なし（静かな地）
        assert_eq!(
            session_tab_chrome(1, true),
            SessionTabChrome {
                multi_tab: false,
                bright_surface: false,
                top_bar_px: 0.0,
                show_right_divider: false,
            }
        );
        assert_eq!(
            session_tab_chrome(1, false),
            SessionTabChrome {
                multi_tab: false,
                bright_surface: false,
                top_bar_px: 0.0,
                show_right_divider: false,
            }
        );
        assert_eq!(
            session_tab_chrome(0, true),
            SessionTabChrome {
                multi_tab: false,
                bright_surface: false,
                top_bar_px: 0.0,
                show_right_divider: false,
            }
        );

        // 複数セッション + 選択中: セル全面が明るい図 + 上部 2px バー + 右縦棒仕切り
        assert_eq!(
            session_tab_chrome(2, true),
            SessionTabChrome {
                multi_tab: true,
                bright_surface: true,
                top_bar_px: 2.0,
                show_right_divider: true,
            }
        );

        // 複数セッション + 非選択（並列分割の非選択も含む）: 地側に倒し、右縦棒仕切りのみ
        assert_eq!(
            session_tab_chrome(2, false),
            SessionTabChrome {
                multi_tab: true,
                bright_surface: false,
                top_bar_px: 0.0,
                show_right_divider: true,
            }
        );
    }

    #[test]
    fn board_chip_label_prefers_unread_then_count() {
        assert_eq!(board_chip_label(0, 0), "Board");
        assert_eq!(board_chip_label(0, 3), "Board (3)");
        assert_eq!(board_chip_label(2, 3), "Board (2 new)");
    }

    #[test]
    fn header_shortcuts_pair_keystroke_and_hint_per_platform() {
        let expected = [
            (
                HeaderShortcut::Board,
                "cmd-shift-b",
                "⇧⌘B",
                "ctrl-shift-b",
                "Ctrl+Shift+B",
            ),
            (
                HeaderShortcut::Terminal,
                "cmd-shift-t",
                "⇧⌘T",
                "ctrl-shift-t",
                "Ctrl+Shift+T",
            ),
            (
                HeaderShortcut::LaneSummary,
                "cmd-shift-o",
                "⇧⌘O",
                "ctrl-shift-o",
                "Ctrl+Shift+O",
            ),
        ];
        for (shortcut, mac_key, mac_hint, other_key, other_hint) in expected {
            assert_eq!(shortcut.keystroke(true), mac_key);
            assert_eq!(shortcut.hint(true), mac_hint);
            assert_eq!(shortcut.keystroke(false), other_key);
            assert_eq!(shortcut.hint(false), other_hint);
        }
        assert_eq!(HeaderShortcut::ALL.len(), expected.len());
    }

    #[test]
    fn header_shortcut_hint_follows_show_shortcut_hints_setting() {
        for shortcut in HeaderShortcut::ALL {
            assert_eq!(shortcut.visible_hint(false, true), None);
            assert_eq!(shortcut.visible_hint(false, false), None);
            assert_eq!(shortcut.visible_hint(true, true), Some(shortcut.hint(true)));
            assert_eq!(
                shortcut.visible_hint(true, false),
                Some(shortcut.hint(false))
            );
        }
    }

    #[test]
    fn promote_lead_shortcut_hints_and_button_labels_respect_platform_and_toggle() {
        assert_eq!(promote_lead_shortcut_hint(true), "⇧⌘P");
        assert_eq!(promote_lead_shortcut_hint(false), "⇧Alt+P");
        assert_eq!(promote_lead_shortcut_keystroke(true), "cmd-shift-p");
        assert_eq!(promote_lead_shortcut_keystroke(false), "alt-shift-p");

        assert_eq!(promote_lead_button_label(true, true), "Lead に昇格 ⇧⌘P");
        assert_eq!(promote_lead_button_label(true, false), "Lead に昇格 ⇧Alt+P");
        assert_eq!(promote_lead_button_label(false, true), "Lead に昇格");
        assert_eq!(promote_lead_button_label(false, false), "Lead に昇格");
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
            resolve_active_focused_promote_target(&state, &HashMap::new(), false, false),
            None
        );
        state.devices_active = false;
        assert_eq!(
            resolve_active_focused_promote_target(&state, &HashMap::new(), true, false),
            None
        );
        assert_eq!(
            resolve_active_focused_promote_target(&state, &HashMap::new(), false, true),
            None
        );
        assert_eq!(
            resolve_active_focused_promote_target(&state, &HashMap::new(), false, false),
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
            resolve_active_focused_promote_target(&state, &HashMap::new(), false, false),
            None
        );
        assert_eq!(
            apply_optimistic_promote_session_root(&mut state, "vp/lane/gpui", 2),
            None
        );
    }

    #[test]
    fn ui_focus_for_lane_prefers_client_focus_and_promote_shortcut_follows_it() {
        let lane: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "gpui", "key": "vp/lane/gpui"},
            "sessions": {
                "root": 1,
                "focused": 2,
                "sessions": [
                    {"key": 1, "agent": "agy", "mode": "gui", "chat_capable": true},
                    {"key": 2, "agent": "claude", "mode": "tui", "chat_capable": true},
                    {"key": 3, "agent": "codex", "mode": "gui", "chat_capable": true}
                ]
            }
        }))
        .unwrap();
        let mut ui_focused = HashMap::new();
        // 未設定なら daemon の focused
        assert_eq!(ui_focus_for_lane(&ui_focused, &lane), 2);
        // クライアントの focus が正本（古い snapshot の focused=2 より優先）
        ui_focused.insert("vp/lane/gpui".to_string(), 3);
        assert_eq!(ui_focus_for_lane(&ui_focused, &lane), 3);
        // 消えた session を指していたら daemon の値に倒す
        ui_focused.insert("vp/lane/gpui".to_string(), 9);
        assert_eq!(ui_focus_for_lane(&ui_focused, &lane), 2);

        let mut state = SidebarState::default();
        state.lanes_by_repo.insert("/repos/vp".into(), vec![lane]);
        state.active_lane_address = Some("vp/lane/gpui".into());
        ui_focused.insert("vp/lane/gpui".to_string(), 3);
        // ⇧⌘P は強調している（UI の）session を昇格する
        assert_eq!(
            resolve_active_focused_promote_target(&state, &ui_focused, false, false),
            Some(("vp/lane/gpui".to_string(), 3))
        );
    }
}
