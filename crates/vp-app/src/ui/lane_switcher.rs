//! Incremental Lane / Repo quick switcher (`⌘K` / `⌘S` on macOS, `Ctrl+K` / `Ctrl+Shift+K`
//! / `Ctrl+S` / `Ctrl+Shift+S` on Windows/Linux).
//!
//! Pure candidate enumeration, fuzzy/partial scoring, and selection clamping live here alongside
//! the GPUI modal overlay so every ranking rule is unit-tested without requiring a GPU window.

use std::collections::HashMap;

use creo_ui_gpui::{
    CreoAppThemeExt, CreoIcon, CreoIconName, CreoIconSize, CreoInput, CreoPill, CreoPillSize,
    CreoPillVariant, CreoSpatialExt, CreoSurface, PeekAxis, SurfaceElevation, SurfacePadding,
    logical_px, to_rgba, tokens,
};
use gpui::{
    AnyElement, AppContext, Context, Entity, Focusable, InteractiveElement, IntoElement,
    MouseButton, ParentElement, Role, ScrollHandle, SharedString, StatefulInteractiveElement,
    Styled, Window, div,
};

use super::devices_panel::{
    PIN_SLOT_COUNT, PinLaneTarget, PinSettings, pin_number_of_target, restore_pin_settings,
};
use super::lanes_layers::display_repo_name;
use super::lanes_panel::{
    is_lane_needs_you, is_lane_working, is_sub_lane, lane_branch_trimmed, lane_now_text,
    ordered_repos, render_lead_compass,
};
use super::midi_navigation::parse_hex_rgba;
use super::repo_icon::{REPO_ICON_FIGURE_PX, REPO_ICON_GROUND_PX, RepoIconCtx, repo_icon_element};
use super::repo_icon_luau::{IconRhythm, IconState};
use super::{NavSection, SwitcherCancel, SwitcherConfirm, SwitcherDown, SwitcherUp, VpShell};
use crate::pane::{RepoPaneState, SidebarState};

/// Key context attached to the open Lane Switcher overlay container so `↑/↓/Ctrl+P/Ctrl+N/Enter/Esc`
/// work seamlessly while `CreoInput` holds keyboard focus.
pub(crate) const LANE_SWITCHER_KEY_CONTEXT: &str = "LaneSwitcher";

/// Action taken when a switcher candidate is confirmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitcherCandidateAction {
    SelectLane(PinLaneTarget),
    StartOrExpandRepo { repo_path: String },
}

/// A single entry displayed in the incremental Lane / Repo quick switcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitcherCandidate {
    pub action: SwitcherCandidateAction,
    pub title: String,
    /// 表示用の Repo 名（[`display_repo_name`]）。
    pub repo_name: String,
    /// 元の slug（`RepoPaneState.name`）。絞り込みは表示名と slug の両方に当てる。
    pub repo_slug: String,
    pub repo_path: String,
    pub lane_name: Option<String>,
    /// 利用者が付けた session 名（[`super::workspace::resolve_lane_custom_session_title`]）。
    pub custom_title: Option<String>,
    /// lane の代表（lead）か。図・地の割り当てが sub-lane と逆になる。
    pub is_root_lane: bool,
    pub address: Option<String>,
    pub branch: Option<String>,
    pub now_summary: Option<String>,
    pub pin_number: Option<usize>,
    pub pin_color_hex: Option<String>,
    pub is_active: bool,
    pub needs_you: bool,
    pub working: bool,
    pub is_stopped_repo: bool,
}

/// Persistent UI state for the Lane / Repo quick switcher owned by [`VpShell`].
pub struct LaneSwitcherState {
    pub(crate) open: bool,
    pub(crate) query_input: Entity<CreoInput>,
    pub(crate) selected_index: usize,
    pub(crate) scroll: ScrollHandle,
    pub(crate) open_gen: u64,
    pub(crate) last_query: String,
}

impl LaneSwitcherState {
    pub(crate) fn new(cx: &mut Context<VpShell>) -> Self {
        let query_input = cx.new(|cx| CreoInput::new("Lane / Repo / #1〜#8 / branch で検索…", cx));
        Self {
            open: false,
            query_input,
            selected_index: 0,
            scroll: ScrollHandle::new(),
            open_gen: 0,
            last_query: String::new(),
        }
    }
}

/// Enumerate all switcher candidates in CURRENTs order:
/// 1. Running repos' lanes (root lane first, then sub-lanes)
/// 2. Stopped repos (or repos with 0 loaded lanes yet) appended at the end
#[must_use]
pub fn collect_switcher_candidates(
    state: &SidebarState,
    ui_focused: &HashMap<String, u32>,
    wire_unread_counts: &HashMap<String, usize>,
    pins: &PinSettings,
) -> Vec<SwitcherCandidate> {
    collect_candidates_by(state, ui_focused, wire_unread_counts, pins, |repo| {
        Some(repo.state.as_deref() == Some("running"))
    })
}

/// [`collect_switcher_candidates`] の本体。Repo の扱いは `placement` が決める:
/// `None` = 候補に出さない、`Some(true)` = 稼働中（lane を並べる）、`Some(false)` = 停止中。
/// サイドバーのインライン検索（`lanes_search`）と共有する。
#[must_use]
pub(crate) fn collect_candidates_by(
    state: &SidebarState,
    ui_focused: &HashMap<String, u32>,
    wire_unread_counts: &HashMap<String, usize>,
    pins: &PinSettings,
    placement: impl Fn(&RepoPaneState) -> Option<bool>,
) -> Vec<SwitcherCandidate> {
    let mut running_candidates = Vec::new();
    let mut stopped_candidates = Vec::new();

    for repo in ordered_repos(state) {
        let Some(is_running) = placement(repo) else {
            continue;
        };
        let lanes = state
            .lanes_by_repo
            .get(&repo.path)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        if is_running && !lanes.is_empty() {
            let ordered_lanes = lanes
                .iter()
                .filter(|l| !is_sub_lane(l))
                .chain(lanes.iter().filter(|l| is_sub_lane(l)));

            for lane in ordered_lanes {
                let addr = lane.address.key();
                let repo_trimmed = repo.name.trim();
                let repo_slug = if repo_trimmed.is_empty() {
                    lane.address.repo.trim().to_string()
                } else {
                    repo_trimmed.to_string()
                };
                let repo_display = display_repo_name(&repo_slug);
                let lane_trimmed = lane.address.name.trim();
                let lane_display = if lane_trimmed.is_empty() {
                    vp_paths::ROOT_LANE_NAME.to_string()
                } else {
                    lane_trimmed.to_string()
                };
                let pin_number = pin_number_of_target(pins, &repo.path, &addr);
                let pin_color_hex = pin_number.and_then(|n| pins.colors.get(n - 1).cloned());
                let is_active =
                    !state.devices_active && state.active_lane_address.as_deref() == Some(&addr);
                let needs_you = is_lane_needs_you(state, wire_unread_counts, lane);
                let working = is_lane_working(lane);

                running_candidates.push(SwitcherCandidate {
                    action: SwitcherCandidateAction::SelectLane(PinLaneTarget {
                        path: repo.path.clone(),
                        address: addr.clone(),
                    }),
                    title: lane_display.clone(),
                    repo_name: repo_display,
                    repo_slug,
                    repo_path: repo.path.clone(),
                    lane_name: Some(lane_display),
                    custom_title: super::workspace::resolve_lane_custom_session_title(
                        lane,
                        ui_focused,
                        &state.session_titles,
                    ),
                    is_root_lane: !is_sub_lane(lane),
                    address: Some(addr),
                    branch: lane_branch_trimmed(lane),
                    now_summary: lane_now_text(lane),
                    pin_number,
                    pin_color_hex,
                    is_active,
                    needs_you,
                    working,
                    is_stopped_repo: false,
                });
            }
        } else {
            let status_hint = match repo.state.as_deref() {
                Some("starting") => "起動中 — 選択で展開",
                Some("running") => "Lane 待機中 — 選択で展開",
                _ => "停止中 — 選択で起動",
            };
            stopped_candidates.push(SwitcherCandidate {
                action: SwitcherCandidateAction::StartOrExpandRepo {
                    repo_path: repo.path.clone(),
                },
                title: format!("▶ {}", display_repo_name(&repo.name)),
                repo_name: display_repo_name(&repo.name),
                repo_slug: repo.name.trim().to_string(),
                repo_path: repo.path.clone(),
                lane_name: None,
                custom_title: None,
                is_root_lane: false,
                address: None,
                branch: None,
                now_summary: Some(status_hint.to_string()),
                pin_number: None,
                pin_color_hex: None,
                is_active: false,
                needs_you: false,
                working: false,
                is_stopped_repo: true,
            });
        }
    }

    running_candidates.extend(stopped_candidates);
    running_candidates
}

/// 候補の Repo アイコンの状態（Luau の `ctx.state`。calculation）。停止中の Repo → paused、
/// 応答待ち → 稼働中 → 待機。
#[must_use]
pub(crate) fn switcher_icon_state(cand: &SwitcherCandidate) -> IconState {
    if cand.is_stopped_repo {
        IconState::Paused
    } else if cand.needs_you {
        IconState::NeedsYou
    } else if cand.working {
        IconState::Working
    } else {
        IconState::Idle
    }
}

/// 行の図（主役）と地（添え）を決める（calculation）。
/// root（lead）は Repo が主役で、地に session 名（無ければ lead）。sub-lane は session 名
/// （無ければ lane 名）が主役で、地に Repo。
#[must_use]
pub(crate) fn switcher_figure_ground(cand: &SwitcherCandidate) -> Option<(String, String)> {
    let lane_name = cand.lane_name.as_deref()?;
    let lane_label = cand
        .custom_title
        .as_deref()
        .unwrap_or(lane_name)
        .to_string();
    if cand.is_root_lane && !cand.repo_name.is_empty() {
        Some((cand.repo_name.clone(), lane_label))
    } else {
        Some((lane_label, cand.repo_name.clone()))
    }
}

/// `.vp.kdl` の `name` で Repo の表示名を上書きする（calculation）。`name_of(repo_path)` が `Some` の候補だけ
/// 変える。絞り込みは上書き後の表示名と元の slug の両方に当たる。
pub(crate) fn apply_repo_name_overrides(
    candidates: &mut [SwitcherCandidate],
    mut name_of: impl FnMut(&str) -> Option<String>,
) {
    for cand in candidates.iter_mut() {
        let Some(name) = name_of(&cand.repo_path) else {
            continue;
        };
        if cand.is_stopped_repo {
            cand.title = format!("▶ {name}");
        }
        cand.repo_name = name;
    }
}

fn is_word_boundary(ch: char) -> bool {
    matches!(ch, '/' | '-' | '_' | ' ' | '.' | ':')
}

/// Score a single lowercase query token against a lowercase candidate field.
/// Returns `None` if there is no match.
fn score_text_field(haystack_lower: &str, token_lower: &str) -> Option<u32> {
    if haystack_lower.is_empty() || token_lower.is_empty() {
        return None;
    }
    if haystack_lower == token_lower {
        return Some(100);
    }
    if haystack_lower.starts_with(token_lower) {
        return Some(85);
    }
    if let Some(pos) = haystack_lower.find(token_lower) {
        let prev_char = haystack_lower[..pos].chars().next_back();
        if prev_char.is_some_and(is_word_boundary) {
            return Some(70);
        }
        return Some(55);
    }

    // Subsequence (fuzzy) match: every char of `token_lower` appears in order.
    let mut query_chars = token_lower.chars().peekable();
    let mut prev_char: Option<char> = None;
    let mut first_hit: Option<usize> = None;
    let mut last_hit: usize = 0;
    let mut boundary_hits: u32 = 0;
    let mut matched_count: u32 = 0;

    for (idx, ch) in haystack_lower.chars().enumerate() {
        if query_chars.peek() == Some(&ch) {
            query_chars.next();
            if first_hit.is_none() {
                first_hit = Some(idx);
            }
            last_hit = idx;
            matched_count += 1;
            if idx == 0 || prev_char.is_some_and(is_word_boundary) {
                boundary_hits += 1;
            }
            if query_chars.peek().is_none() {
                break;
            }
        }
        prev_char = Some(ch);
    }

    if query_chars.peek().is_some() {
        return None;
    }

    let span = last_hit.saturating_sub(first_hit.unwrap_or(0)) + 1;
    let compactness_bonus = ((matched_count as usize * 12) / span.max(1)).min(12) as u32;
    let boundary_bonus = (boundary_hits * 3).min(13);
    Some(20 + compactness_bonus + boundary_bonus)
}

fn parse_pin_query_token(token: &str) -> Option<(usize, bool)> {
    if let Some(rest) = token.strip_prefix('#') {
        if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let num = rest.parse::<usize>().ok()?;
        return (1..=PIN_SLOT_COUNT).contains(&num).then_some((num, true));
    }
    if token.len() == 1 && token.bytes().all(|b| b.is_ascii_digit()) {
        let num = token.parse::<usize>().ok()?;
        return (1..=PIN_SLOT_COUNT).contains(&num).then_some((num, false));
    }
    None
}

fn score_candidate_token(cand: &SwitcherCandidate, token_lower: &str) -> Option<u32> {
    let mut best: Option<u32> = None;

    if let Some((pin_num, explicit_hash)) = parse_pin_query_token(token_lower)
        && cand.pin_number == Some(pin_num)
    {
        best = Some(if explicit_hash { 1000 } else { 900 });
    }

    let mut consider = |field: &str, weight: u32| {
        let lower = field.to_lowercase();
        if let Some(s) = score_text_field(&lower, token_lower) {
            let weighted = s * weight;
            best = Some(best.map_or(weighted, |cur| cur.max(weighted)));
        }
    };

    consider(&cand.repo_name, 6);
    consider(&cand.repo_slug, 6);
    if let Some(lane) = cand.lane_name.as_deref() {
        consider(lane, 6);
        for repo in [&cand.repo_name, &cand.repo_slug] {
            consider(&format!("{repo}/{lane}"), 5);
            consider(&format!("{repo} / {lane}"), 5);
        }
    } else {
        consider(&cand.title, 5);
    }
    if let Some(title) = cand.custom_title.as_deref() {
        consider(title, 6);
    }
    if let Some(addr) = cand.address.as_deref() {
        consider(addr, 4);
    }
    if let Some(branch) = cand.branch.as_deref() {
        consider(branch, 3);
    }
    if let Some(now) = cand.now_summary.as_deref() {
        consider(now, 2);
    }

    best
}

/// Score a candidate against a full query string (whitespace-separated AND tokens).
/// Returns `None` if any token fails to match.
#[must_use]
pub fn score_switcher_candidate(cand: &SwitcherCandidate, query: &str) -> Option<u32> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Some(0);
    }
    let mut total: u32 = 0;
    for raw_tok in trimmed.split_whitespace() {
        let tok_lower = raw_tok.to_lowercase();
        let token_score = score_candidate_token(cand, &tok_lower)?;
        total = total.saturating_add(token_score);
    }
    if !cand.is_stopped_repo {
        total = total.saturating_add(20);
    }
    if cand.pin_number.is_some() {
        total = total.saturating_add(10);
    }
    if cand.needs_you {
        total = total.saturating_add(5);
    }
    Some(total)
}

/// Filter and rank candidates for the given query string.
///
/// - Empty query: preserves CURRENTs order (running lanes first, stopped repos appended), matching
///   `step_lane` mental model with `#1..#8` pin badges clearly visible.
/// - Non-empty query: filters by case-insensitive fuzzy/partial & `#N` pin matching and sorts by
///   score descending (preserving stable CURRENTs order on ties).
#[must_use]
pub fn filter_switcher_candidates(
    candidates: Vec<SwitcherCandidate>,
    query: &str,
) -> Vec<SwitcherCandidate> {
    if query.trim().is_empty() {
        return candidates;
    }
    let mut scored: Vec<(usize, u32, SwitcherCandidate)> = candidates
        .into_iter()
        .enumerate()
        .filter_map(|(idx, cand)| {
            score_switcher_candidate(&cand, query).map(|score| (idx, score, cand))
        })
        .collect();
    scored.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    scored.into_iter().map(|(_, _, cand)| cand).collect()
}

/// Clamp `selected_index` safely into `0..len` (returns `0` when `len == 0`).
#[must_use]
pub const fn clamp_selected_index(selected: usize, len: usize) -> usize {
    if len == 0 {
        0
    } else if selected >= len {
        len - 1
    } else {
        selected
    }
}

/// Step `selected_index` by `delta` (`-1` for Up, `+1` for Down) with safe wrap-around.
#[must_use]
pub fn step_selected_index(selected: usize, len: usize, delta: isize) -> usize {
    if len == 0 {
        return 0;
    }
    let clamped = clamp_selected_index(selected, len) as isize;
    let len_i = len as isize;
    (clamped + delta).rem_euclid(len_i) as usize
}

// ---------------------------------------------------------------------------
// VpShell controller methods
// ---------------------------------------------------------------------------

impl VpShell {
    pub(crate) fn current_switcher_candidates(&self, cx: &gpui::App) -> Vec<SwitcherCandidate> {
        let theme = self.creo_theme(cx);
        let pins = restore_pin_settings(self.runtime.midi_pins.borrow().value(), &theme);
        let mut all = collect_switcher_candidates(
            &self.ui.sidebar_state,
            &self.ui_focused_session,
            &self.ui.wire_unread_counts,
            &pins,
        );
        apply_repo_name_overrides(&mut all, |path| self.repo_badge(path).name);
        let query = self.lane_switcher.query_input.read(cx).text().to_string();
        filter_switcher_candidates(all, &query)
    }

    pub(crate) fn open_lane_switcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.lane_switcher.open = true;
        self.lane_switcher.open_gen = self.lane_switcher.open_gen.wrapping_add(1);
        self.lane_switcher.selected_index = 0;
        self.lane_switcher.last_query.clear();
        self.lane_switcher
            .query_input
            .update(cx, |input, cx| input.set_text("", window, cx));
        self.lane_switcher.scroll.scroll_to_item(0);
        // Hide native child WebView immediately so OS NSView/HWND never covers the modal overlay.
        self.board_ui.hide_webview();
        // Dismiss any active HUD toast while the switcher modal is open.
        self.lane_hud.dismiss_now();
        let input_focus = self.lane_switcher.query_input.read(cx).focus_handle(cx);
        window.focus(&input_focus, cx);
        cx.notify();
    }

    pub(crate) fn close_lane_switcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.lane_switcher.open {
            return;
        }
        self.lane_switcher.open = false;
        self.lane_switcher.selected_index = 0;
        self.lane_switcher.last_query.clear();
        self.lane_switcher
            .query_input
            .update(cx, |input, cx| input.set_text("", window, cx));
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    pub(crate) fn toggle_lane_switcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.lane_switcher.open {
            self.close_lane_switcher(window, cx);
        } else {
            self.open_lane_switcher(window, cx);
        }
    }

    pub(crate) fn step_lane_switcher(&mut self, delta: isize, cx: &mut Context<Self>) {
        if !self.lane_switcher.open || self.lane_switcher.query_input.read(cx).is_composing() {
            return;
        }
        let len = self.current_switcher_candidates(cx).len();
        let next = step_selected_index(self.lane_switcher.selected_index, len, delta);
        self.lane_switcher.selected_index = next;
        if len > 0 {
            self.lane_switcher.scroll.scroll_to_item(next);
        }
        cx.notify();
    }

    pub(crate) fn confirm_lane_switcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.lane_switcher.open {
            return;
        }
        if self.lane_switcher.query_input.read(cx).is_composing() {
            return;
        }
        let candidates = self.current_switcher_candidates(cx);
        if candidates.is_empty() {
            return;
        }
        let idx = clamp_selected_index(self.lane_switcher.selected_index, candidates.len());
        if let Some(chosen) = candidates.into_iter().nth(idx) {
            self.activate_switcher_candidate(chosen, window, cx);
        }
    }

    pub(crate) fn activate_switcher_candidate(
        &mut self,
        candidate: SwitcherCandidate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_lane_switcher(window, cx);
        match candidate.action {
            SwitcherCandidateAction::SelectLane(target) => {
                self.select_midi_target_lane(target, cx);
            }
            SwitcherCandidateAction::StartOrExpandRepo { repo_path } => {
                if !self.sidebar_open {
                    self.toggle_sidebar(cx);
                }
                self.select_section(NavSection::Lanes, cx);
                self.toggle_repo(repo_path, true, cx);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// GPUI Overlay Rendering
// ---------------------------------------------------------------------------

pub(crate) fn render_lane_switcher_overlay(
    shell: &mut VpShell,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    if !shell.lane_switcher.open {
        return None;
    }

    // Ensure native child WebView remains hidden for the entire time the modal is open.
    shell.board_ui.hide_webview();

    let theme = shell.creo_theme(cx);
    let reduced_motion = cx.creo_reduced_motion();
    let candidates = shell.current_switcher_candidates(cx);
    let selected_idx = clamp_selected_index(shell.lane_switcher.selected_index, candidates.len());
    shell.lane_switcher.selected_index = selected_idx;

    let count_label = format!("{} 件", candidates.len());

    let mut list = div()
        .id("lane-switcher-list")
        .max_h(logical_px(340.0))
        .overflow_y_scroll()
        .track_scroll(&shell.lane_switcher.scroll)
        .flex()
        .flex_col()
        .p(logical_px(tokens::SPACING_XS))
        .gap(logical_px(2.0));

    if candidates.is_empty() {
        list = list.child(
            div()
                .w_full()
                .py(logical_px(tokens::SPACING_L))
                .px(logical_px(tokens::SPACING_M))
                .flex()
                .items_center()
                .justify_center()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                .text_color(to_rgba(theme.text_tertiary))
                .child("一致する Lane / Repo がありません"),
        );
    } else {
        let hover_bg = to_rgba(theme.surface_bg_emphasis);
        let selected_bg = to_rgba(theme.brand_primary_subtle);
        let selected_border = to_rgba(theme.brand_primary);

        for (idx, cand) in candidates.into_iter().enumerate() {
            let is_selected = idx == selected_idx;
            let row_cand = cand.clone();

            let mut row = div()
                .id(SharedString::from(format!("lane-switcher-row-{idx}")))
                .role(Role::Button)
                .w_full()
                .px(logical_px(tokens::SPACING_S))
                .py(logical_px(tokens::SPACING_XS))
                .rounded(logical_px(tokens::RADIUS_S))
                .border_1()
                .border_color(if is_selected {
                    selected_border
                } else {
                    to_rgba(theme.surface_border_subtle).alpha(0.0)
                })
                .bg(if is_selected {
                    selected_bg
                } else {
                    to_rgba(theme.surface_surface).alpha(0.0)
                })
                .cursor_pointer()
                .hover(move |s| if is_selected { s } else { s.bg(hover_bg) })
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_S))
                .on_click(cx.listener(move |shell, _ev, win, cx| {
                    shell.activate_switcher_candidate(row_cand.clone(), win, cx);
                }));

            // Leading pin badge or icon/status dot
            let mut leading = div()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .flex_shrink_0();

            if let Some(pin_num) = cand.pin_number {
                let pin_hex = cand.pin_color_hex.as_deref().unwrap_or("#3b82f6");
                leading = leading.child(
                    div()
                        .h(logical_px(18.0))
                        .min_w(logical_px(24.0))
                        .px(logical_px(5.0))
                        .rounded(logical_px(tokens::RADIUS_XS))
                        .bg(parse_hex_rgba(pin_hex, 0.18))
                        .border_1()
                        .border_color(parse_hex_rgba(pin_hex, 0.85))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(logical_px(10.0))
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(to_rgba(theme.text_primary))
                        .child(SharedString::from(format!("#{pin_num}"))),
                );
            }

            if cand.is_stopped_repo {
                leading = leading.child(
                    div()
                        .w(logical_px(8.0))
                        .h(logical_px(8.0))
                        .rounded(logical_px(999.0))
                        .border_1()
                        .border_color(to_rgba(theme.text_tertiary).alpha(0.6)),
                );
            } else {
                let dot_color = if cand.needs_you {
                    to_rgba(theme.semantic_warning)
                } else if cand.working {
                    to_rgba(theme.semantic_info)
                } else if cand.is_active {
                    to_rgba(theme.semantic_success)
                } else {
                    to_rgba(theme.text_tertiary).alpha(0.55)
                };
                leading = leading.child(
                    div()
                        .w(logical_px(8.0))
                        .h(logical_px(8.0))
                        .rounded(logical_px(999.0))
                        .bg(dot_color),
                );
            }

            row = row.child(leading);

            // Middle: Figure (lane name) + Ground (repo name) + Active/branch pills + truncated now summary
            let mut top_line = div()
                .w_full()
                .min_w_0()
                .overflow_hidden()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS));

            // `.vp.kdl` のアイコン（Repo 名の直前。Repo が図なら図の大きさ、地なら地の大きさ）
            let badge = shell.repo_badge(&cand.repo_path);
            // Luau アイコンの ctx。⌘K は一時的な overlay なので拍は渡さない（静止。フレームも要求しない）
            let icon_ctx = RepoIconCtx::new(
                &theme,
                switcher_icon_state(&cand),
                super::lanes_panel::repo_sub_lane_count(&shell.ui.sidebar_state, &cand.repo_path),
                is_selected,
                IconRhythm::STILL,
            );
            if !cand.is_stopped_repo
                && let Some((figure, ground)) = switcher_figure_ground(&cand)
            {
                if cand.is_root_lane {
                    top_line = top_line.children(repo_icon_element(
                        &badge,
                        REPO_ICON_FIGURE_PX,
                        to_rgba(theme.text_primary),
                        &icon_ctx,
                    ));
                }
                top_line = top_line.child(
                    div()
                        .min_w_0()
                        .flex_shrink(0.01)
                        .truncate()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                        .font_weight(super::SESSION_TITLE_FONT_WEIGHT)
                        .text_color(to_rgba(theme.text_primary))
                        .child(SharedString::from(figure)),
                );
                if !ground.is_empty() {
                    // root（Lead）lane は地ラベルの先頭に地側の `Compass` を添える
                    let mut ground_el = div()
                        .min_w_0()
                        .flex_shrink(1.0)
                        .flex()
                        .items_center()
                        .gap(logical_px(3.0));
                    if cand.is_root_lane {
                        ground_el = ground_el.child(render_lead_compass(10.5, 1.0, &theme));
                    } else {
                        ground_el = ground_el.children(repo_icon_element(
                            &badge,
                            REPO_ICON_GROUND_PX,
                            to_rgba(theme.text_tertiary),
                            &icon_ctx,
                        ));
                    }
                    top_line = top_line.child(
                        ground_el.child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .font_weight(gpui::FontWeight::NORMAL)
                                .text_color(to_rgba(theme.text_tertiary))
                                .child(SharedString::from(ground)),
                        ),
                    );
                }
            } else {
                // 停止中の Repo: `▶ [icon] Repo 名`（アイコンは Repo 名の直前）
                let tertiary = to_rgba(theme.text_tertiary);
                let label = |text: String| {
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                        .font_weight(gpui::FontWeight::NORMAL)
                        .text_color(tertiary)
                        .child(SharedString::from(text))
                };
                top_line = match (
                    cand.is_stopped_repo,
                    repo_icon_element(&badge, REPO_ICON_FIGURE_PX, tertiary, &icon_ctx),
                ) {
                    (true, Some(icon)) => top_line
                        .child(div().flex_shrink_0().child(label("▶".to_string())))
                        .child(icon)
                        .child(label(cand.repo_name.clone())),
                    _ => top_line.child(label(cand.title)),
                };
            }

            if cand.is_active {
                top_line = top_line.child(
                    div().flex_shrink_0().child(
                        CreoPill::new("Active")
                            .variant(CreoPillVariant::Brand)
                            .size(CreoPillSize::S),
                    ),
                );
            }

            if let Some(branch) = cand.branch {
                top_line = top_line.child(
                    div()
                        .flex_shrink_0()
                        .max_w(logical_px(180.0))
                        .overflow_hidden()
                        .child(
                            CreoPill::new(SharedString::from(format!("⎇ {branch}")))
                                .variant(CreoPillVariant::Neutral)
                                .size(CreoPillSize::S),
                        ),
                );
            }

            let mut middle = div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(logical_px(2.0))
                .child(top_line);

            if let Some(now) = cand.now_summary {
                middle = middle.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .truncate()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(now)),
                );
            }

            row = row.child(middle);

            // Trailing status badges
            if cand.needs_you {
                row = row.child(
                    CreoPill::new("応答待ち")
                        .variant(CreoPillVariant::Warning)
                        .size(CreoPillSize::S),
                );
            } else if cand.working {
                row = row.child(
                    CreoPill::new("作業中")
                        .variant(CreoPillVariant::Info)
                        .size(CreoPillSize::S),
                );
            }

            list = list.child(row);
        }
    }

    let show_shortcut_hints = shell.ui.settings.show_shortcut_hints_enabled();
    let mut search_bar = div()
        .w_full()
        .px(logical_px(tokens::SPACING_M))
        .py(logical_px(tokens::SPACING_S))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_S))
        .child(
            CreoIcon::new(CreoIconName::Search)
                .size(CreoIconSize::S)
                .rgb(theme.text_secondary),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(shell.lane_switcher.query_input.clone()),
        );
    if show_shortcut_hints {
        search_bar = search_bar.child(
            CreoPill::new("Esc")
                .variant(CreoPillVariant::Neutral)
                .size(CreoPillSize::S),
        );
    }

    let footer = div()
        .w_full()
        .px(logical_px(tokens::SPACING_M))
        .py(logical_px(tokens::SPACING_XS))
        .border_t_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .bg(to_rgba(theme.surface_bg_subtle))
        // card の角丸は矩形でしか切れないので、下端の地は内縁の半径で丸める
        .rounded_b(logical_px(tokens::RADIUS_M - 1.0))
        .flex()
        .items_center()
        .justify_between()
        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
        .text_color(to_rgba(theme.text_tertiary))
        .child(if show_shortcut_hints {
            "↑↓ 移動 · ↵ 切替 · Esc 閉じる"
        } else {
            ""
        })
        .child(SharedString::from(count_label));

    let card = div()
        .id("lane-switcher-card")
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .w(gpui::relative(0.9))
        .max_w(logical_px(520.0))
        .child(
            CreoSurface::new()
                .elevation(SurfaceElevation::Card)
                .padding(SurfacePadding::None)
                .bordered(true)
                .map_div(|d| {
                    d.w_full()
                        .rounded(logical_px(tokens::RADIUS_M))
                        .overflow_hidden()
                        .flex()
                        .flex_col()
                        .shadow_lg()
                })
                .child(search_bar)
                .child(list)
                .child(footer),
        )
        .with_panel_reveal(
            ("vp-lane-switcher", shell.lane_switcher.open_gen),
            PeekAxis::Vertical,
            reduced_motion,
        );

    let scrim = div()
        .id("lane-switcher-scrim")
        .key_context(LANE_SWITCHER_KEY_CONTEXT)
        .on_action(cx.listener(|shell, _: &SwitcherUp, _win, cx| {
            shell.step_lane_switcher(-1, cx);
        }))
        .on_action(cx.listener(|shell, _: &SwitcherDown, _win, cx| {
            shell.step_lane_switcher(1, cx);
        }))
        .on_action(cx.listener(|shell, _: &SwitcherConfirm, win, cx| {
            shell.confirm_lane_switcher(win, cx);
        }))
        .on_action(cx.listener(|shell, _: &SwitcherCancel, win, cx| {
            shell.close_lane_switcher(win, cx);
        }))
        .absolute()
        .inset_0()
        .occlude()
        .bg(gpui::Rgba {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.45,
        })
        .flex()
        .flex_col()
        .items_center()
        .pt(logical_px(64.0))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|shell, _ev, win, cx| {
                shell.close_lane_switcher(win, cx);
            }),
        )
        .child(card);

    Some(scrim.into_any_element())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon_wire::LaneInfo;

    fn lane_cand(is_root: bool, lane: &str, custom: Option<&str>) -> SwitcherCandidate {
        SwitcherCandidate {
            action: SwitcherCandidateAction::StartOrExpandRepo {
                repo_path: "/r".into(),
            },
            title: lane.into(),
            repo_name: "Vantage Point".into(),
            repo_slug: "vantage-point".into(),
            repo_path: "/r".into(),
            lane_name: Some(lane.into()),
            custom_title: custom.map(str::to_string),
            is_root_lane: is_root,
            address: Some(format!("vantage-point/lane/{lane}")),
            branch: None,
            now_summary: None,
            pin_number: None,
            pin_color_hex: None,
            is_active: false,
            needs_you: false,
            working: false,
            is_stopped_repo: false,
        }
    }

    #[test]
    fn switcher_icon_state_prefers_stopped_then_needs_you_then_working() {
        let mut c = lane_cand(true, "lead", None);
        assert_eq!(switcher_icon_state(&c), IconState::Idle);
        c.working = true;
        assert_eq!(switcher_icon_state(&c), IconState::Working);
        c.needs_you = true;
        assert_eq!(switcher_icon_state(&c), IconState::NeedsYou);
        c.is_stopped_repo = true;
        assert_eq!(switcher_icon_state(&c), IconState::Paused);
    }

    #[test]
    fn repo_name_overrides_replace_display_name_and_stopped_title() {
        let state = sample_state();
        let pins = sample_pins();
        let mut cands =
            collect_switcher_candidates(&state, &HashMap::new(), &HashMap::new(), &pins);
        apply_repo_name_overrides(&mut cands, |path| match path {
            "/repos/vp" => Some("VP".to_string()),
            "/repos/lab" => Some("Lab".to_string()),
            _ => None,
        });
        let vp: Vec<_> = cands
            .iter()
            .filter(|c| c.repo_path == "/repos/vp")
            .collect();
        assert!(!vp.is_empty());
        assert!(vp.iter().all(|c| c.repo_name == "VP"));
        assert!(
            vp.iter().all(|c| c.repo_slug == "vantage-point"),
            "slug は元のまま"
        );
        let lab = cands.iter().find(|c| c.repo_path == "/repos/lab").unwrap();
        assert_eq!(lab.title, "▶ Lab");
        assert_eq!(lab.repo_name, "Lab");
        let creo = cands.iter().find(|c| c.repo_path == "/repos/creo").unwrap();
        assert_eq!(
            creo.repo_name, "Creo Ui",
            "上書きの無い repo は従来の表示名"
        );
        let filtered = filter_switcher_candidates(cands.clone(), "vantage");
        assert!(
            filtered.iter().any(|c| c.repo_path == "/repos/vp"),
            "slug でも引ける"
        );
        let filtered = filter_switcher_candidates(cands, "VP");
        assert!(
            filtered.iter().any(|c| c.repo_path == "/repos/vp"),
            "上書き名でも引ける"
        );
    }

    #[test]
    fn figure_ground_puts_repo_first_for_root_and_title_first_for_sub() {
        let fg = |c: &SwitcherCandidate| switcher_figure_ground(c).unwrap();
        assert_eq!(
            fg(&lane_cand(true, "lead", None)),
            ("Vantage Point".into(), "lead".into())
        );
        assert_eq!(
            fg(&lane_cand(true, "lead", Some("設計"))),
            ("Vantage Point".into(), "設計".into())
        );
        assert_eq!(
            fg(&lane_cand(false, "fix-auth", None)),
            ("fix-auth".into(), "Vantage Point".into())
        );
        assert_eq!(
            fg(&lane_cand(false, "fix-auth", Some("認証の直し"))),
            ("認証の直し".into(), "Vantage Point".into())
        );
    }

    #[test]
    fn query_matches_custom_session_title() {
        let cand = lane_cand(false, "fix-auth", Some("認証の直し"));
        assert!(score_switcher_candidate(&cand, "認証").is_some());
        assert!(score_switcher_candidate(&lane_cand(false, "fix-auth", None), "認証").is_none());
    }

    fn make_repo(name: &str, path: &str, state: &str) -> RepoPaneState {
        RepoPaneState {
            name: name.into(),
            path: path.into(),
            expanded: true,
            state: Some(state.into()),
            atlas: None,
        }
    }

    fn make_lane(
        repo: &str,
        name: &str,
        branch: Option<&str>,
        flow_state: Option<&str>,
        now: Option<&str>,
    ) -> LaneInfo {
        let key = format!("{repo}/lane/{name}");
        let progress = now.map(|text| {
            serde_json::json!({
                "phase": if flow_state == Some("working") { "working" } else { "waiting" },
                "now": text
            })
        });
        serde_json::from_value(serde_json::json!({
            "address": { "repo": repo, "name": name, "key": key },
            "branch": branch,
            "flow_state": flow_state,
            "state": "running",
            "sessions": {
                "root": 1,
                "focused": 1,
                "sessions": [{
                    "key": 1,
                    "agent": "claude",
                    "mode": "gui",
                    "chat_capable": true,
                    "progress": progress
                }]
            }
        }))
        .expect("valid LaneInfo JSON")
    }

    fn sample_pins() -> PinSettings {
        let mut slots = vec![None; PIN_SLOT_COUNT];
        slots[0] = Some(PinLaneTarget {
            path: "/repos/vp".into(),
            address: "vp/lane/lead".into(),
        });
        slots[1] = Some(PinLaneTarget {
            path: "/repos/vp".into(),
            address: "vp/lane/gpui-switcher".into(),
        });
        slots[2] = Some(PinLaneTarget {
            path: "/repos/creo".into(),
            address: "creo/lane/lead".into(),
        });
        PinSettings {
            slots,
            colors: vec![
                "#3b82f6".into(),
                "#10b981".into(),
                "#f59e0b".into(),
                "#ec4899".into(),
                "#8b5cf6".into(),
                "#06b6d4".into(),
                "#f97316".into(),
                "#84cc16".into(),
            ],
            dim_gain: 0.25,
        }
    }

    fn sample_state() -> SidebarState {
        let mut state = SidebarState {
            processes: vec![
                make_repo("vantage-point", "/repos/vp", "running"),
                make_repo("creo-ui", "/repos/creo", "running"),
                make_repo("stopped-lab", "/repos/lab", "stopped"),
                make_repo("booting-app", "/repos/boot", "starting"),
            ],
            currents_order: Some(vec![
                "/repos/creo".into(),
                "/repos/vp".into(),
                "/repos/lab".into(),
                "/repos/boot".into(),
            ]),
            active_lane_address: Some("vp/lane/lead".into()),
            ..Default::default()
        };
        state.lanes_by_repo.insert(
            "/repos/vp".into(),
            vec![
                make_lane(
                    "vp",
                    "gpui-switcher",
                    Some("wip/gpui-lane-switcher-hud"),
                    Some("working"),
                    Some("Implementing Cmd+K switcher"),
                ),
                make_lane(
                    "vp",
                    "lead",
                    Some("nightly"),
                    None,
                    Some("Reviewing Slice 2"),
                ),
            ],
        );
        state.lanes_by_repo.insert(
            "/repos/creo".into(),
            vec![make_lane(
                "creo",
                "lead",
                Some("main"),
                Some("awaiting_user"),
                Some("Waiting for color token choice"),
            )],
        );
        state
    }

    #[test]
    fn collect_candidates_follows_currents_order_roots_first_then_stopped_repos() {
        let state = sample_state();
        let pins = sample_pins();
        let cands = collect_switcher_candidates(&state, &HashMap::new(), &HashMap::new(), &pins);

        // Running lanes expose Figure = lane name in `title` and `lane_name`, Ground = `repo_name`;
        // stopped repos keep `"▶ <repo>"` with `lane_name == None`.
        let titles: Vec<&str> = cands.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "lead",
                "lead",
                "gpui-switcher",
                "▶ Stopped Lab",
                "▶ Booting App",
            ]
        );
        // 表示は決定論の表示名、slug は元のまま
        assert_eq!(cands[0].repo_name, "Creo Ui");
        assert_eq!(cands[1].repo_name, "Vantage Point");
        assert_eq!(cands[3].repo_name, "Stopped Lab");
        assert_eq!(cands[0].lane_name.as_deref(), Some("lead"));
        assert_eq!(cands[0].repo_slug, "creo-ui");
        assert_eq!(cands[1].lane_name.as_deref(), Some("lead"));
        assert_eq!(cands[1].repo_slug, "vantage-point");
        assert_eq!(cands[2].lane_name.as_deref(), Some("gpui-switcher"));
        assert_eq!(cands[2].repo_slug, "vantage-point");
        assert_eq!(cands[3].lane_name, None);
        assert_eq!(cands[4].lane_name, None);

        // Pin metadata & active/status flags
        assert_eq!(cands[0].pin_number, Some(3));
        assert_eq!(cands[0].pin_color_hex.as_deref(), Some("#f59e0b"));
        assert!(cands[0].needs_you);
        assert!(!cands[0].is_active);

        assert_eq!(cands[1].pin_number, Some(1));
        assert!(cands[1].is_active);
        assert!(!cands[1].needs_you);

        assert_eq!(cands[2].pin_number, Some(2));
        assert!(cands[2].working);
        assert_eq!(
            cands[2].branch.as_deref(),
            Some("wip/gpui-lane-switcher-hud")
        );

        assert!(cands[3].is_stopped_repo);
        assert_eq!(
            cands[3].action,
            SwitcherCandidateAction::StartOrExpandRepo {
                repo_path: "/repos/lab".into()
            }
        );
        assert!(cands[3].now_summary.as_deref().unwrap().contains("停止中"));
        assert!(cands[4].now_summary.as_deref().unwrap().contains("起動中"));
    }

    #[test]
    fn empty_query_preserves_currents_order() {
        let state = sample_state();
        let pins = sample_pins();
        let all = collect_switcher_candidates(&state, &HashMap::new(), &HashMap::new(), &pins);
        let filtered = filter_switcher_candidates(all.clone(), "   ");
        assert_eq!(filtered, all);
    }

    #[test]
    fn pin_number_query_ranks_matching_pin_first() {
        let state = sample_state();
        let pins = sample_pins();
        let all = collect_switcher_candidates(&state, &HashMap::new(), &HashMap::new(), &pins);

        let by_hash1 = filter_switcher_candidates(all.clone(), "#1");
        assert_eq!(by_hash1.len(), 1);
        assert_eq!(by_hash1[0].lane_name.as_deref(), Some("lead"));
        assert_eq!(by_hash1[0].repo_slug, "vantage-point");

        let by_hash = filter_switcher_candidates(all.clone(), "#2");
        assert_eq!(by_hash.len(), 1);
        assert_eq!(by_hash[0].lane_name.as_deref(), Some("gpui-switcher"));
        assert_eq!(by_hash[0].repo_slug, "vantage-point");

        let by_digit = filter_switcher_candidates(all.clone(), "2");
        assert_eq!(by_digit[0].lane_name.as_deref(), Some("gpui-switcher"));

        // Signed tokens like `#+1` must not match pin #1.
        assert!(filter_switcher_candidates(all, "#+1").is_empty());
    }

    #[test]
    fn fuzzy_and_partial_scoring_matches_repo_sub_branch_now_and_stopped_repos() {
        let state = sample_state();
        let pins = sample_pins();
        let all = collect_switcher_candidates(&state, &HashMap::new(), &HashMap::new(), &pins);

        // Root lane figure search ("lead") hits both running root lanes
        let by_lead = filter_switcher_candidates(all.clone(), "lead");
        assert_eq!(by_lead.len(), 2);
        assert!(
            by_lead
                .iter()
                .all(|c| c.lane_name.as_deref() == Some("lead"))
        );

        // Sub-lane prefix match
        let sub = filter_switcher_candidates(all.clone(), "gpui");
        assert_eq!(sub.len(), 1);
        assert_eq!(sub[0].lane_name.as_deref(), Some("gpui-switcher"));

        // Repo search ("vantage") hits all lanes in vantage-point
        let by_repo = filter_switcher_candidates(all.clone(), "vantage");
        assert_eq!(by_repo.len(), 2);
        assert!(by_repo.iter().all(|c| c.repo_slug == "vantage-point"));

        // slug そのもの（"vantage-point"）でも、表示名（"Vantage Point" = AND の 2 語）でも当たる
        let by_slug = filter_switcher_candidates(all.clone(), "vantage-point");
        assert_eq!(by_slug.len(), 2);
        let by_display = filter_switcher_candidates(all.clone(), "Vantage Point");
        assert_eq!(by_display.len(), 2);
        let by_slug_lane = filter_switcher_candidates(all.clone(), "vantage-point/gpui");
        assert_eq!(by_slug_lane.len(), 1);

        // Subsequence match ("vp" matches "vantage-point")
        let fuzzy = filter_switcher_candidates(all.clone(), "vp");
        assert!(fuzzy.iter().any(|c| c.repo_slug == "vantage-point"));

        // Branch match
        let by_branch = filter_switcher_candidates(all.clone(), "switcher-hud");
        assert_eq!(by_branch.len(), 1);
        assert_eq!(
            by_branch[0].address.as_deref(),
            Some("vp/lane/gpui-switcher")
        );

        // Now summary match (case-insensitive)
        let by_now = filter_switcher_candidates(all.clone(), "COLOR TOKEN");
        assert_eq!(by_now.len(), 1);
        assert_eq!(by_now[0].repo_slug, "creo-ui");

        // Stopped repo match
        let stopped = filter_switcher_candidates(all.clone(), "stopped");
        assert_eq!(stopped.len(), 1);
        assert!(stopped[0].is_stopped_repo);
        assert_eq!(stopped[0].repo_slug, "stopped-lab");

        // Multi-token AND queries: "repo lane", "lane repo", "repo / lane", and "repo/lane"
        let multi = filter_switcher_candidates(all.clone(), "vantage sw");
        assert_eq!(multi.len(), 1);
        assert_eq!(multi[0].lane_name.as_deref(), Some("gpui-switcher"));

        let repo_lead = filter_switcher_candidates(all.clone(), "vantage lead");
        assert_eq!(repo_lead.len(), 1);
        assert_eq!(repo_lead[0].address.as_deref(), Some("vp/lane/lead"));

        let lead_repo = filter_switcher_candidates(all.clone(), "lead vantage");
        assert_eq!(lead_repo.len(), 1);
        assert_eq!(lead_repo[0].address.as_deref(), Some("vp/lane/lead"));

        let slash_spaced = filter_switcher_candidates(all.clone(), "vantage-point / lead");
        assert_eq!(slash_spaced.len(), 1);
        assert_eq!(slash_spaced[0].address.as_deref(), Some("vp/lane/lead"));

        let slash_compact = filter_switcher_candidates(all.clone(), "vantage-point/gpui-switcher");
        assert_eq!(slash_compact.len(), 1);
        assert_eq!(
            slash_compact[0].address.as_deref(),
            Some("vp/lane/gpui-switcher")
        );

        // Competing prefix candidate ("gpui-switcher-v2") must rank strictly below exact "repo/lane"
        let mut competing_state = sample_state();
        competing_state
            .lanes_by_repo
            .get_mut("/repos/vp")
            .unwrap()
            .insert(
                0,
                make_lane(
                    "vp",
                    "gpui-switcher-v2",
                    Some("wip/vantage-point-gpui-switcher"),
                    None,
                    None,
                ),
            );
        let competing =
            collect_switcher_candidates(&competing_state, &HashMap::new(), &HashMap::new(), &pins);
        let ranked = filter_switcher_candidates(competing, "vantage-point/gpui-switcher");
        assert!(ranked.len() >= 2);
        assert_eq!(ranked[0].lane_name.as_deref(), Some("gpui-switcher"));
        assert_eq!(ranked[1].lane_name.as_deref(), Some("gpui-switcher-v2"));

        // No match
        assert!(filter_switcher_candidates(all, "zzzz-missing").is_empty());
    }

    #[test]
    fn wire_unread_count_marks_candidate_needs_you() {
        let state = sample_state();
        let pins = sample_pins();
        let unread = HashMap::from([("vp/lane/lead".to_string(), 2)]);
        let cands = collect_switcher_candidates(&state, &HashMap::new(), &unread, &pins);
        let vp_lead = cands
            .iter()
            .find(|c| c.address.as_deref() == Some("vp/lane/lead"))
            .expect("vp lead");
        assert!(vp_lead.needs_you);
    }

    #[test]
    fn selected_index_clamping_and_stepping_handle_empty_and_wraparound() {
        assert_eq!(clamp_selected_index(5, 0), 0);
        assert_eq!(clamp_selected_index(5, 3), 2);
        assert_eq!(clamp_selected_index(1, 3), 1);

        assert_eq!(step_selected_index(0, 0, 1), 0);
        assert_eq!(step_selected_index(0, 0, -1), 0);
        assert_eq!(step_selected_index(0, 4, 1), 1);
        assert_eq!(step_selected_index(3, 4, 1), 0);
        assert_eq!(step_selected_index(0, 4, -1), 3);
        assert_eq!(step_selected_index(9, 4, -1), 2);
    }
}
