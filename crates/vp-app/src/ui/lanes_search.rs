//! Lanes サイドバーのインライン検索（design 97）。
//!
//! ヘッダーの検索欄に文字がある間、一覧の本体を検索結果に差し替える。候補の列挙・スコア・順位は
//! `⌘K`（[`super::lane_switcher`]）と共有し、Repo の置き場（稼働中 / `Paused` / 出さない）だけを
//! サイドバーの 2 層に合わせる。確定すると検索を消して一覧へ戻り、選んだ行を縦中央へ寄せる。

use std::collections::HashMap;

use creo_ui_gpui::{
    CreoAppThemeExt, CreoIcon, CreoIconName, CreoIconSize, CreoInput, CreoPill, CreoPillSize,
    CreoPillVariant, CreoTheme, PresenceDot, PresenceState, logical_px, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, AppContext, Context, Entity, Focusable, InteractiveElement, IntoElement,
    MouseButton, ParentElement, Role, ScrollHandle, SharedString, StatefulInteractiveElement,
    Styled, Window, div,
};

use super::devices_panel::{PinSettings, restore_pin_settings};
use super::editor_host::EditorMetrics;
use super::lane_switcher::{
    SwitcherCandidate, SwitcherCandidateAction, apply_repo_name_overrides, clamp_selected_index,
    collect_candidates_by, filter_switcher_candidates, step_selected_index, switcher_figure_ground,
    switcher_icon_state,
};
use super::lanes_panel::{
    LanesSpatialState, ROW_HOVER_BG_ALPHA, is_repo_effectively_current, is_world_repo,
    jump_to_running_repo, micro_icon_btn, render_lead_compass, render_pin_number,
    repo_sub_lane_count, resume_repo_and_focus, row_title,
};
use super::lanes_tree::{
    DOT_TITLE_GAP_PX, LANE_ROW_HEIGHT_PX, LANE_ROW_PAD_LEFT_PX, compact_figure_repo_icon_px,
};
use super::repo_icon::{RepoIconCtx, repo_icon_element};
use super::repo_icon_luau::{IconRhythm, IconState};
use super::titlebar::TitlebarPinTooltip;
use super::{SwitcherCancel, SwitcherConfirm, SwitcherDown, SwitcherUp, VpShell};
use crate::pane::SidebarState;

/// 検索欄に付ける key context。`↑/↓/Ctrl+P/Ctrl+N/Enter/Esc` は `⌘K` と同じ action に割り当てる。
pub(crate) const LANES_SEARCH_KEY_CONTEXT: &str = "LanesSearch";

/// 検索欄の高さ。`CreoInput` は 44px のタップ高を持つので、上下を切り落として 1 行のヘッダーに収める。
const FIELD_HEIGHT_PX: f32 = 28.0;
/// `CreoInput` を切る矩形を、丸い枠の内側へ入れる量（左右）。gpui の切り抜きは矩形なので、
/// 隅が枠の角丸の内縁に収まるだけ内側に寄せる。
const FIELD_CLIP_INSET_X_PX: f32 = 5.0;
/// 同じく上下。大きくすると入力行（22.4px）の上下が欠ける。
const FIELD_CLIP_INSET_Y_PX: f32 = 2.0;

/// 検索語と、結果の中で選んでいる位置（data）。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct SearchCursor {
    query: String,
    selected: usize,
}

impl SearchCursor {
    /// 一覧を検索結果に差し替えるか（空白だけなら通常の一覧のまま）。
    pub(crate) fn is_active(&self) -> bool {
        !self.query.trim().is_empty()
    }

    /// 検索語が変わったら先頭の候補へ戻して `true`。
    fn set_query(&mut self, query: &str) -> bool {
        if self.query == query {
            return false;
        }
        self.query = query.to_string();
        self.selected = 0;
        true
    }

    fn step(&mut self, len: usize, delta: isize) {
        self.selected = step_selected_index(self.selected, len, delta);
    }

    /// いまの候補数に収めた選択位置。
    fn index(&self, len: usize) -> usize {
        clamp_selected_index(self.selected, len)
    }

    fn clear(&mut self) {
        *self = Self::default();
    }
}

pub(crate) struct LanesSearchState {
    input: Entity<CreoInput>,
    pub(crate) cursor: SearchCursor,
    scroll: ScrollHandle,
}

impl LanesSearchState {
    pub(crate) fn new(cx: &mut Context<VpShell>) -> Self {
        let input = cx.new(|cx| CreoInput::new("検索…", cx));
        cx.observe(&input, |shell, input, cx| {
            let query = input.read(cx).text().to_string();
            let search = &mut shell.lanes_panel.search;
            if search.cursor.set_query(&query) {
                search.scroll.scroll_to_item(0);
                cx.notify();
            }
        })
        .detach();
        Self {
            input,
            cursor: SearchCursor::default(),
            scroll: ScrollHandle::new(),
        }
    }
}

/// 検索の対象（calculation）。サイドバーの 2 層と同じ分け方で、稼働中の全 lane と `Paused` の Repo を並べる。
/// World は専用の Peek が持つので出さない。
fn collect_search_candidates(
    state: &SidebarState,
    spatial: &LanesSpatialState,
    ui_focused: &HashMap<String, u32>,
    wire_unread_counts: &HashMap<String, usize>,
    pins: &PinSettings,
) -> Vec<SwitcherCandidate> {
    collect_candidates_by(state, ui_focused, wire_unread_counts, pins, |repo| {
        (!is_world_repo(state, &repo.path)).then(|| is_repo_effectively_current(repo, spatial))
    })
}

/// 検索結果の行の種類。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResultKind {
    /// 稼働中の lane。
    Lane,
    /// 起動中で、lane がまだ届いていない Repo。
    Starting,
    Paused,
}

fn is_repo_live(state: &SidebarState, spatial: &LanesSpatialState, repo_path: &str) -> bool {
    state
        .processes
        .iter()
        .any(|r| r.path == repo_path && is_repo_effectively_current(r, spatial))
}

fn result_kind(
    cand: &SwitcherCandidate,
    state: &SidebarState,
    spatial: &LanesSpatialState,
) -> ResultKind {
    match &cand.action {
        SwitcherCandidateAction::SelectLane(_) => ResultKind::Lane,
        SwitcherCandidateAction::StartOrExpandRepo { repo_path } => {
            if is_repo_live(state, spatial, repo_path) {
                ResultKind::Starting
            } else {
                ResultKind::Paused
            }
        }
    }
}

impl VpShell {
    fn lanes_search_results(&self, cx: &gpui::App) -> Vec<SwitcherCandidate> {
        let cursor = &self.lanes_panel.search.cursor;
        if !cursor.is_active() {
            return Vec::new();
        }
        let theme = self.creo_theme(cx);
        let pins = restore_pin_settings(self.runtime.midi_pins.borrow().value(), &theme);
        let mut all = collect_search_candidates(
            &self.ui.sidebar_state,
            &self.lanes_panel.spatial.borrow(),
            &self.ui_focused_session,
            &self.ui.wire_unread_counts,
            &pins,
        );
        apply_repo_name_overrides(&mut all, |path| self.repo_badge(path).name);
        filter_switcher_candidates(all, &cursor.query)
    }

    fn is_lanes_search_composing(&self, cx: &gpui::App) -> bool {
        self.lanes_panel.search.input.read(cx).is_composing()
    }

    fn step_lanes_search(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.is_lanes_search_composing(cx) {
            return;
        }
        let len = self.lanes_search_results(cx).len();
        if len == 0 {
            return;
        }
        let search = &mut self.lanes_panel.search;
        search.cursor.step(len, delta);
        search.scroll.scroll_to_item(search.cursor.index(len));
        cx.notify();
    }

    fn confirm_lanes_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_lanes_search_composing(cx) {
            return;
        }
        let results = self.lanes_search_results(cx);
        let idx = self.lanes_panel.search.cursor.index(results.len());
        if let Some(chosen) = results.into_iter().nth(idx) {
            self.activate_lanes_search_result(chosen, window, cx);
        }
    }

    /// 検索語を消して通常の一覧へ戻す。
    fn clear_lanes_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let search = &mut self.lanes_panel.search;
        search.cursor.clear();
        search
            .input
            .update(cx, |input, cx| input.set_text("", window, cx));
        cx.notify();
    }

    /// 検索語を消し、検索欄からフォーカスを外す（選択は変えない）。
    fn leave_lanes_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_lanes_search(window, cx);
        window.focus(&self.focus_handle, cx);
    }

    /// 検索結果を確定する: 検索を閉じ、稼働中なら移り、`Paused` なら起こして移る。移った行は中央へ寄せる。
    fn activate_lanes_search_result(
        &mut self,
        candidate: SwitcherCandidate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.leave_lanes_search(window, cx);
        let selected = match candidate.action {
            SwitcherCandidateAction::SelectLane(target) => {
                let address = target.address.clone();
                self.lanes_panel.spatial.borrow_mut().cancel_pending_focus();
                self.select_midi_target_lane(target, cx);
                Some(address)
            }
            SwitcherCandidateAction::StartOrExpandRepo { repo_path } => {
                let live = is_repo_live(
                    &self.ui.sidebar_state,
                    &self.lanes_panel.spatial.borrow(),
                    &repo_path,
                );
                if live {
                    jump_to_running_repo(self, &repo_path, cx)
                } else {
                    resume_repo_and_focus(self, repo_path, cx);
                    None
                }
            }
        };
        let mut spatial = self.lanes_panel.spatial.borrow_mut();
        match selected {
            Some(address) => spatial.center_when_selected(&address),
            None => spatial.center_pending_focus(),
        }
    }
}

/// ヘッダーの検索欄 `[🔍 検索… (件数)]`。文字がある間は、件数の代わりに `×` を出す。
pub(crate) fn render_search_field(
    shell: &VpShell,
    total_repo_count: usize,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let search = &shell.lanes_panel.search;
    // 右端の席。`CreoInput` の左右の余白（枠 1px + `SPACING_M`）に、虫眼鏡と `×` がそれぞれ収まる
    let trailing = div()
        .absolute()
        .top_0()
        .bottom_0()
        .right(logical_px(1.0))
        .flex()
        .items_center();
    let trailing = if search.cursor.query.is_empty() {
        trailing.pr(logical_px(4.0)).child(
            div()
                .text_size(logical_px(10.5))
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(total_repo_count.to_string())),
        )
    } else {
        let hover_bg = to_rgba(theme.surface_bg_emphasis);
        trailing.child(
            div()
                .id("lanes-search-clear")
                .role(Role::Button)
                .aria_label("検索をクリア")
                .occlude()
                .size(logical_px(16.0))
                .rounded(logical_px(tokens::RADIUS_XS))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|shell, _ev, window, cx| {
                    shell.clear_lanes_search(window, cx);
                    // 続けて打ち直せるように、フォーカスは検索欄に置く
                    let focus = shell.lanes_panel.search.input.read(cx).focus_handle(cx);
                    window.focus(&focus, cx);
                }))
                .child(
                    CreoIcon::new(CreoIconName::Close)
                        .size(CreoIconSize::Xs)
                        .color(to_hsla(theme.text_secondary)),
                ),
        )
    };
    // `CreoInput` の上下の枠は切り落とされるので、見えている高さの枠を描き直す（フォーカス中は同じ強調色）
    let focus = search.input.read(cx).focus_handle(cx);
    let (idle, focused) = (
        to_hsla(theme.surface_border),
        to_hsla(theme.focus_ring_color),
    );
    let field_border = gpui::canvas(
        |_, _, _| {},
        move |bounds, (), window, _cx| {
            let color = if focus.is_focused(window) {
                focused
            } else {
                idle
            };
            window.paint_quad(gpui::quad(
                bounds,
                logical_px(tokens::RADIUS_S),
                gpui::transparent_black(),
                gpui::px(1.0),
                color,
                gpui::BorderStyle::Solid,
            ));
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full();
    div()
        .id("lanes-search")
        .key_context(LANES_SEARCH_KEY_CONTEXT)
        .on_action(cx.listener(|shell, _: &SwitcherUp, _win, cx| {
            shell.step_lanes_search(-1, cx);
        }))
        .on_action(cx.listener(|shell, _: &SwitcherDown, _win, cx| {
            shell.step_lanes_search(1, cx);
        }))
        .on_action(cx.listener(|shell, _: &SwitcherConfirm, window, cx| {
            shell.confirm_lanes_search(window, cx);
        }))
        .on_action(cx.listener(|shell, _: &SwitcherCancel, window, cx| {
            if !shell.is_lanes_search_composing(cx) {
                shell.leave_lanes_search(window, cx);
            }
        }))
        .relative()
        .flex_1()
        .min_w_0()
        .h(logical_px(FIELD_HEIGHT_PX))
        .rounded(logical_px(tokens::RADIUS_S))
        // 地は外側の角丸の div が塗る。`CreoInput` は内側の矩形で切り、隅を丸い枠の中に収める
        .bg(to_rgba(theme.surface_bg_base))
        // 切り抜きの外（縁の数 px）を押しても入力欄に入れるようにする
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|shell, _ev, window, cx| {
                let focus = shell.lanes_panel.search.input.read(cx).focus_handle(cx);
                window.focus(&focus, cx);
            }),
        )
        .child(
            div()
                .absolute()
                .top(logical_px(FIELD_CLIP_INSET_Y_PX))
                .bottom(logical_px(FIELD_CLIP_INSET_Y_PX))
                .left(logical_px(FIELD_CLIP_INSET_X_PX))
                .right(logical_px(FIELD_CLIP_INSET_X_PX))
                .overflow_hidden()
                .child(
                    div()
                        .absolute()
                        .top(logical_px(
                            (FIELD_HEIGHT_PX - tokens::LAYOUT_TARGET_TAP) * 0.5
                                - FIELD_CLIP_INSET_Y_PX,
                        ))
                        .left(logical_px(-FIELD_CLIP_INSET_X_PX))
                        .right(logical_px(-FIELD_CLIP_INSET_X_PX))
                        .child(search.input.clone()),
                ),
        )
        .child(field_border)
        .child(
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .left(logical_px(3.0))
                .flex()
                .items_center()
                .child(
                    CreoIcon::new(CreoIconName::Search)
                        .size(CreoIconSize::Xs)
                        .color(to_hsla(theme.text_tertiary)),
                ),
        )
        .child(trailing)
        .into_any_element()
}

/// ヘッダー右端の `+`（フォルダを選んで Repo を追加）。
pub(crate) fn render_add_repo_button(theme: &CreoTheme, cx: &mut Context<VpShell>) -> AnyElement {
    const LABEL: &str = "Repo を追加";
    micro_icon_btn(
        "lanes-add-repo",
        LABEL,
        CreoIconName::Plus,
        false,
        false,
        theme,
    )
    .tooltip(|_window, cx| cx.new(|_| TitlebarPinTooltip { text: LABEL.into() }).into())
    .on_click(cx.listener(|shell, _ev, _win, cx| {
        shell.send_sidebar_ipc(r#"{"t":"repo:add"}"#);
        cx.notify();
    }))
    .into_any_element()
}

/// 検索結果の一覧（通常の一覧と `Paused` 引き出しの代わりに出す）。
pub(crate) fn render_search_results(
    shell: &VpShell,
    metrics: EditorMetrics,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let search = &shell.lanes_panel.search;
    let results = shell.lanes_search_results(cx);
    let selected = search.cursor.index(results.len());
    let mut rows = div()
        .id("lanes-search-results")
        .role(Role::List)
        .aria_label("検索結果")
        .w_full()
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .track_scroll(&search.scroll)
        .p(logical_px(tokens::SPACING_XS))
        .flex()
        .flex_col()
        .gap(logical_px(2.0));
    if results.is_empty() {
        rows = rows.child(
            div()
                .w_full()
                .py(logical_px(tokens::SPACING_M))
                .flex()
                .justify_center()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("一致する Lane / Repo がありません"),
        );
    }
    for (idx, cand) in results.into_iter().enumerate() {
        rows = rows.child(render_result_row(
            shell,
            cand,
            idx,
            idx == selected,
            metrics,
            cx,
        ));
    }
    rows.into_any_element()
}

fn render_result_row(
    shell: &VpShell,
    cand: SwitcherCandidate,
    idx: usize,
    is_selected: bool,
    metrics: EditorMetrics,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let state = &shell.ui.sidebar_state;
    let kind = result_kind(&cand, state, &shell.lanes_panel.spatial.borrow());
    let (figure, ground) =
        switcher_figure_ground(&cand).unwrap_or_else(|| (cand.repo_name.clone(), String::new()));
    let is_repo_row = kind != ResultKind::Lane || cand.is_root_lane;
    let title_color = if kind == ResultKind::Paused {
        to_rgba(theme.text_tertiary)
    } else {
        to_rgba(theme.text_primary)
    };
    let presence = match kind {
        ResultKind::Paused => PresenceState::Offline,
        ResultKind::Starting => PresenceState::Reconnecting,
        ResultKind::Lane if cand.needs_you => PresenceState::Grace,
        ResultKind::Lane => PresenceState::Online,
    };
    let icon_state = if kind == ResultKind::Starting {
        IconState::Idle
    } else {
        switcher_icon_state(&cand)
    };
    let icon = is_repo_row
        .then(|| {
            repo_icon_element(
                &shell.repo_badge(&cand.repo_path),
                compact_figure_repo_icon_px(metrics.repo_icon_size),
                title_color,
                &RepoIconCtx::new(
                    &theme,
                    icon_state,
                    repo_sub_lane_count(state, &cand.repo_path),
                    is_selected,
                    IconRhythm::STILL,
                ),
            )
        })
        .flatten();
    // 稼働中は状態語、起動していない Repo は `Paused` のバッジで見分ける
    let trailing = match kind {
        ResultKind::Paused => Some(("Paused", CreoPillVariant::Neutral)),
        ResultKind::Starting => Some(("起動中", CreoPillVariant::Info)),
        ResultKind::Lane if cand.needs_you => Some(("応答待ち", CreoPillVariant::Warning)),
        ResultKind::Lane if cand.working => Some(("作業中", CreoPillVariant::Info)),
        ResultKind::Lane => None,
    };
    let mut aria_label = figure.clone();
    if !ground.is_empty() {
        aria_label.push_str(&format!(" / {ground}"));
    }
    if let Some((word, _)) = trailing {
        aria_label.push_str(&format!(" ({word})"));
    }
    let hover_bg = to_rgba(theme.surface_bg_emphasis).alpha(ROW_HOVER_BG_ALPHA);
    let selected_bg = to_rgba(theme.brand_primary_subtle);
    let show_compass = kind == ResultKind::Lane && cand.is_root_lane;
    let mut row = div()
        .id(SharedString::from(format!("lanes-search-row-{idx}")))
        .role(Role::Button)
        .aria_label(SharedString::from(aria_label))
        .w_full()
        .min_w_0()
        .h(logical_px(LANE_ROW_HEIGHT_PX))
        .flex_shrink_0()
        .pl(logical_px(LANE_ROW_PAD_LEFT_PX))
        .pr(logical_px(4.0))
        .rounded(logical_px(tokens::RADIUS_S))
        .cursor_pointer()
        .flex()
        .items_center()
        .gap(logical_px(DOT_TITLE_GAP_PX))
        .children(cand.pin_number.map(|n| render_pin_number(n, &theme)))
        .child(
            div().flex_shrink_0().child(
                PresenceDot::new(
                    SharedString::from(format!("lanes-search-dot-{idx}")),
                    presence,
                )
                .diameter(6.0),
            ),
        )
        .children(icon)
        .child(row_title(figure, title_color));
    row = if is_selected {
        row.bg(selected_bg)
    } else {
        row.hover(move |s| s.bg(hover_bg))
    };
    let mut ground_el = div()
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .gap(logical_px(3.0));
    if show_compass {
        ground_el = ground_el.child(render_lead_compass(10.5, 1.0, &theme));
    }
    if !ground.is_empty() {
        ground_el = ground_el.child(
            div()
                .min_w_0()
                .truncate()
                .text_size(logical_px(10.5))
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(ground)),
        );
    }
    row = row.child(ground_el);
    if let Some((word, variant)) = trailing {
        row = row.child(
            div()
                .flex_shrink_0()
                .child(CreoPill::new(word).variant(variant).size(CreoPillSize::S)),
        );
    }
    row.on_click(cx.listener(move |shell, _ev, window, cx| {
        shell.activate_lanes_search_result(cand.clone(), window, cx);
    }))
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::pane::RepoPaneState;
    use crate::ui::devices_panel::{PIN_SLOT_COUNT, PinLaneTarget};

    fn repo(name: &str, state: &str) -> RepoPaneState {
        RepoPaneState {
            name: name.into(),
            path: format!("/r/{name}"),
            expanded: true,
            state: Some(state.into()),
            atlas: None,
        }
    }

    fn lane(repo: &str, name: &str, branch: &str) -> crate::daemon_wire::LaneInfo {
        serde_json::from_value(serde_json::json!({
            "address": { "repo": repo, "name": name, "key": format!("{repo}/lane/{name}") },
            "branch": branch,
            "state": "running",
        }))
        .expect("valid LaneInfo JSON")
    }

    fn sample() -> SidebarState {
        let mut state = SidebarState {
            processes: vec![
                repo("vantage-point", "running"),
                repo("creo-ui", "stopped"),
                repo("booting", "starting"),
                repo("world", "running"),
            ],
            ..Default::default()
        };
        state.activity.world_path = Some("/r/world".into());
        state.lanes_by_repo.insert(
            "/r/vantage-point".into(),
            vec![
                lane("vantage-point", "lead", "nightly"),
                lane("vantage-point", "chat-fork", "wip/billing"),
            ],
        );
        state
            .lanes_by_repo
            .insert("/r/world".into(), vec![lane("world", "lead", "main")]);
        state
    }

    fn pins() -> PinSettings {
        let mut slots = vec![None; PIN_SLOT_COUNT];
        slots[2] = Some(PinLaneTarget {
            path: "/r/vantage-point".into(),
            address: "vantage-point/lane/chat-fork".into(),
        });
        PinSettings {
            slots,
            colors: vec!["#3b82f6".into(); PIN_SLOT_COUNT],
            dim_gain: 0.25,
        }
    }

    fn collect(state: &SidebarState, spatial: &LanesSpatialState) -> Vec<SwitcherCandidate> {
        collect_search_candidates(state, spatial, &HashMap::new(), &HashMap::new(), &pins())
    }

    /// `(Repo path, lane 名, 種類)`。
    fn rows(
        cands: &[SwitcherCandidate],
        state: &SidebarState,
        spatial: &LanesSpatialState,
    ) -> Vec<(String, Option<String>, ResultKind)> {
        cands
            .iter()
            .map(|c| {
                (
                    c.repo_path.clone(),
                    c.lane_name.clone(),
                    result_kind(c, state, spatial),
                )
            })
            .collect()
    }

    #[test]
    fn search_field_clip_stays_inside_the_rounded_border_and_keeps_the_text_line() {
        // 角丸の中心から切り抜き矩形の隅までが、枠の内縁（半径 r - 1）より内側
        let r = tokens::RADIUS_S;
        let corner = (r - FIELD_CLIP_INSET_X_PX)
            .max(0.0)
            .hypot((r - FIELD_CLIP_INSET_Y_PX).max(0.0));
        assert!(corner < r - 1.0, "corner={corner} inner_r={}", r - 1.0);
        // `CreoInput` の行の高さ（文字サイズ × 1.4）が、切り抜いた高さに収まる
        let line = tokens::TYPOGRAPHY_SIZE_M * 1.4;
        assert!(FIELD_HEIGHT_PX - FIELD_CLIP_INSET_Y_PX * 2.0 >= line);
    }

    #[test]
    fn candidates_cover_live_lanes_and_paused_repos_but_not_world() {
        let state = sample();
        let spatial = LanesSpatialState::new();
        let vp = "/r/vantage-point".to_string();
        assert_eq!(
            rows(&collect(&state, &spatial), &state, &spatial),
            vec![
                (vp.clone(), Some("lead".into()), ResultKind::Lane),
                (vp, Some("chat-fork".into()), ResultKind::Lane),
                ("/r/creo-ui".into(), None, ResultKind::Paused),
                ("/r/booting".into(), None, ResultKind::Starting),
            ]
        );
    }

    #[test]
    fn query_finds_both_layers_by_repo_lane_branch_and_pin() {
        let state = sample();
        let spatial = LanesSpatialState::new();
        let top = |query: &str| {
            let hits = filter_switcher_candidates(collect(&state, &spatial), query);
            hits.first()
                .map(|c| (c.repo_path.clone(), c.lane_name.clone()))
        };
        let fork = Some((
            "/r/vantage-point".to_string(),
            Some("chat-fork".to_string()),
        ));
        assert_eq!(top("Creo Ui"), Some(("/r/creo-ui".into(), None)));
        assert_eq!(top("creo-ui"), Some(("/r/creo-ui".into(), None)));
        assert_eq!(top("chat-fork"), fork);
        assert_eq!(top("billing"), fork);
        assert_eq!(top("#3"), fork);
        assert_eq!(top("zzzz"), None);
    }

    #[test]
    fn optimistic_pause_and_resume_move_repos_between_kinds() {
        let state = sample();
        let mut spatial = LanesSpatialState::new();
        let now = Instant::now();
        spatial.mark_pausing("/r/vantage-point", now);
        spatial.mark_resuming("/r/creo-ui", false, now);
        let got = rows(&collect(&state, &spatial), &state, &spatial);
        assert_eq!(
            got,
            vec![
                ("/r/vantage-point".into(), None, ResultKind::Paused),
                ("/r/creo-ui".into(), None, ResultKind::Starting),
                ("/r/booting".into(), None, ResultKind::Starting),
            ]
        );
    }

    #[test]
    fn cursor_steps_wrap_and_clamp_to_the_current_results() {
        let mut c = SearchCursor::default();
        c.set_query("vp");
        c.step(3, -1);
        assert_eq!(c.index(3), 2);
        c.step(3, 1);
        assert_eq!(c.index(3), 0);
        c.step(3, 1);
        c.step(3, 1);
        // 候補が減ったら末尾に収め、そこから動く
        assert_eq!(c.index(2), 1);
        c.step(2, -1);
        assert_eq!(c.index(2), 0);
        // 0 件
        c.step(0, 1);
        assert_eq!(c.index(0), 0);
    }

    #[test]
    fn query_change_returns_to_the_first_result_and_clear_ends_the_search() {
        let mut c = SearchCursor::default();
        assert!(!c.is_active());
        assert!(!c.set_query(""));
        assert!(c.set_query("v"));
        assert!(c.is_active());
        c.step(5, 2);
        // 同じ検索語の通知（カーソル移動など）では選択位置を動かさない
        assert!(!c.set_query("v"));
        assert_eq!(c.index(5), 2);
        assert!(c.set_query("vp"));
        assert_eq!(c.index(5), 0);

        c.step(5, 1);
        c.clear();
        assert_eq!(c, SearchCursor::default());
        assert!(!c.is_active());
        // 空白だけでは一覧を差し替えない
        assert!(c.set_query("  "));
        assert!(!c.is_active());
    }
}
