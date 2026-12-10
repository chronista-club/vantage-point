//! Right EdgeRail (36px icon bar + `Cmd+]` / `Ctrl+]` collapsible drawer) with 3 tabs:
//! 1. **PRs**: open Pull Requests for the active lane (`last_prs_by_lane`), click opens in OS browser.
//! 2. **Code**: lane file browser (`file_explorer.rs`) with `CreoSelectableText` monospace viewer.
//! 3. **Logs**: live `app` / `daemon` debug log viewer (`last_debug_log`) with `CreoSelectableText`.

use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName,
    CreoIconSize, CreoInput, CreoListGap, CreoPill, CreoPillSize, CreoPillVariant, CreoScrollList,
    CreoSegmentOption, CreoSegmented, CreoSegmentedSize, CreoSurface, SurfaceElevation,
    SurfacePadding, logical_px, readable_brand_text, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, AppContext, ClipboardItem, Context, Entity, InteractiveElement, IntoElement,
    ParentElement, Role, ScrollHandle, SharedString, StatefulInteractiveElement, Styled, div,
};
use serde_json::Value;

use super::VpShell;
use crate::chat::markdown::SelectableTextCache;
use crate::file_explorer::EntryKind;

pub const RRAIL_WIDTH_PX: f32 = 36.0;
pub const RRAIL_DRAWER_WIDTH_PX: f32 = 340.0;
const MAX_VISIBLE_CODE_FILES: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RrailTab {
    #[default]
    Prs,
    Code,
    Logs,
}

/// UI-only transient state for the Right EdgeRail owned by `VpShell`.
pub struct RrailUiState {
    pub open: bool,
    pub active_tab: RrailTab,
    pub log_source: String,
    pub log_watching: bool,
    pub prs_scroll: ScrollHandle,
    pub code_list_scroll: ScrollHandle,
    pub code_view_scroll: ScrollHandle,
    pub logs_scroll: ScrollHandle,
    pub text_cache: SelectableTextCache,
    pub code_filter: Option<Entity<CreoInput>>,
    pub selected_code_path: Option<String>,
    pub last_fetched_prs_lane: Option<String>,
    pub last_fetched_code_lane: Option<String>,
}

impl RrailUiState {
    pub fn new(initial_open: bool) -> Self {
        Self {
            open: initial_open,
            active_tab: RrailTab::Prs,
            log_source: "app".to_string(),
            log_watching: false,
            prs_scroll: ScrollHandle::new(),
            code_list_scroll: ScrollHandle::new(),
            code_view_scroll: ScrollHandle::new(),
            logs_scroll: ScrollHandle::new(),
            text_cache: SelectableTextCache::default(),
            code_filter: None,
            selected_code_path: None,
            last_fetched_prs_lane: None,
            last_fetched_code_lane: None,
        }
    }

    pub fn ensure_code_filter(&mut self, cx: &mut Context<VpShell>) -> Entity<CreoInput> {
        if let Some(existing) = self.code_filter.as_ref() {
            return existing.clone();
        }
        let entity = cx.new(|cx| CreoInput::new("ファイル名を絞り込み…", cx));
        cx.observe(&entity, |_shell, _input, cx| {
            cx.notify();
        })
        .detach();
        self.code_filter = Some(entity.clone());
        entity
    }
}

// ---------------------------------------------------------------------------
// Pure PR List Parsing & Ordering (matching `v0.104.0:pr-list.ts`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrItem {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub draft: bool,
    pub head: String,
    pub ci: String,
    pub review: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LanePrsView {
    pub available: bool,
    pub branch: Option<String>,
    pub prs: Vec<PrItem>,
    pub error: Option<String>,
}

/// Strip `branch-step` stage prefix (`spike/`, `exp/`, `wip/`, `review/`) for slug matching.
#[must_use]
pub fn branch_slug(branch: &str) -> &str {
    for prefix in ["spike/", "exp/", "wip/", "review/"] {
        if let Some(rest) = branch.strip_prefix(prefix) {
            return rest;
        }
    }
    branch
}

/// Parse daemon `lane_prs` JSON payload safely without throwing on malformed fields.
#[must_use]
pub fn parse_lane_prs(payload: &Value) -> LanePrsView {
    let Some(obj) = payload.as_object() else {
        return LanePrsView {
            available: true,
            branch: None,
            prs: Vec::new(),
            error: Some("応答の形が不正です".into()),
        };
    };
    let available = obj
        .get("available")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let branch = obj
        .get("branch")
        .and_then(Value::as_str)
        .map(str::to_string);
    let error = obj.get("error").and_then(Value::as_str).map(str::to_string);
    let mut prs = Vec::new();
    if let Some(arr) = obj.get("prs").and_then(Value::as_array) {
        for raw in arr {
            let Some(number) = raw.get("number").and_then(Value::as_u64) else {
                continue;
            };
            let Some(url) = raw
                .get("url")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let title = raw
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let draft = raw.get("draft").and_then(Value::as_bool).unwrap_or(false);
            let head = raw
                .get("head")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let ci = match raw.get("ci").and_then(Value::as_str).unwrap_or("none") {
                "pass" | "fail" | "pending" => raw["ci"].as_str().unwrap().to_string(),
                _ => "none".to_string(),
            };
            let review = match raw.get("review").and_then(Value::as_str).unwrap_or("none") {
                "approved" | "changes_requested" | "review_required" => {
                    raw["review"].as_str().unwrap().to_string()
                }
                _ => "none".to_string(),
            };
            prs.push(PrItem {
                number,
                title,
                url: url.to_string(),
                draft,
                head,
                ci,
                review,
            });
        }
    }
    LanePrsView {
        available,
        branch,
        prs,
        error,
    }
}

/// Pin the PR matching the lane's current branch slug at the top.
#[must_use]
pub fn order_prs<'a>(
    prs: &'a [PrItem],
    branch: Option<&str>,
) -> (Option<&'a PrItem>, Vec<&'a PrItem>) {
    let Some(br) = branch else {
        return (None, prs.iter().collect());
    };
    let slug = branch_slug(br);
    let pinned = prs.iter().find(|p| branch_slug(&p.head) == slug);
    let rest = match pinned {
        Some(pin) => prs.iter().filter(|p| p.number != pin.number).collect(),
        None => prs.iter().collect(),
    };
    (pinned, rest)
}

// ---------------------------------------------------------------------------
// GPUI Rendering
// ---------------------------------------------------------------------------

/// Render the collapsible Right Drawer (when open) + slim 36px Right EdgeRail.
pub(crate) fn render_rrail(shell: &mut VpShell, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = cx.creo_theme();
    let active_lane = shell.ui.sidebar_state.active_lane_address.clone();
    let pr_count = active_lane
        .as_deref()
        .and_then(|l| shell.ui.last_prs_by_lane.get(l))
        .map(|v| parse_lane_prs(v).prs.len())
        .unwrap_or(0);

    let drawer = if shell.rrail_ui.open {
        shell.rrail_ui.text_cache.begin_frame();
        let panel = render_drawer(shell, active_lane.as_deref(), cx);
        shell.rrail_ui.text_cache.end_frame();
        Some(panel)
    } else {
        None
    };

    let slim_bar = render_slim_bar(shell, pr_count, cx);

    let mut container = div().h_full().flex().flex_row().flex_shrink_0();
    if let Some(panel) = drawer {
        container = container.child(
            div()
                .w(logical_px(RRAIL_DRAWER_WIDTH_PX))
                .h_full()
                .flex_shrink_0()
                .border_l_1()
                .border_color(to_rgba(theme.surface_border_subtle))
                .bg(to_rgba(theme.surface_bg_subtle))
                .flex()
                .flex_col()
                .overflow_hidden()
                .child(panel),
        );
    }

    container
        .child(
            div()
                .w(logical_px(RRAIL_WIDTH_PX))
                .h_full()
                .flex_shrink_0()
                .border_l_1()
                .border_color(to_rgba(theme.surface_border_subtle))
                .bg(to_rgba(theme.surface_bg_subtle))
                .child(slim_bar),
        )
        .into_any_element()
}

fn render_slim_bar(shell: &VpShell, pr_count: usize, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = cx.creo_theme();
    let open = shell.rrail_ui.open;
    let active_tab = shell.rrail_ui.active_tab;

    let tab_btn = |id: &'static str,
                   icon: CreoIconName,
                   label: &'static str,
                   tab: RrailTab,
                   badge: Option<usize>,
                   cx: &mut Context<VpShell>| {
        let selected = open && active_tab == tab;
        let bg = if selected {
            to_rgba(theme.brand_primary_subtle)
        } else {
            to_rgba(theme.surface_surface).alpha(0.0)
        };
        let fg = if selected {
            readable_brand_text(&theme, theme.brand_primary_subtle)
        } else {
            to_rgba(theme.text_secondary)
        };
        let hover_bg = to_rgba(theme.surface_bg_emphasis);

        let mut btn = div()
            .id(id)
            .role(Role::Button)
            .aria_label(label)
            .cursor_pointer()
            .w(logical_px(28.0))
            .py(logical_px(6.0))
            .rounded(logical_px(tokens::RADIUS_XS))
            .bg(bg)
            .hover(move |s| s.bg(hover_bg))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(logical_px(2.0))
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                shell.select_rrail_tab(tab, cx);
            }))
            .child(CreoIcon::new(icon).size(CreoIconSize::S).color(fg));

        if let Some(n) = badge.filter(|&n| n > 0) {
            btn = btn.child(
                div()
                    .text_size(logical_px(9.0))
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(fg)
                    .child(SharedString::from(n.to_string())),
            );
        }
        btn
    };

    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let toggle_btn = div()
        .id("rrail-toggle-btn")
        .role(Role::Button)
        .aria_label("Toggle Right Panel (Cmd+])")
        .cursor_pointer()
        .w(logical_px(28.0))
        .h(logical_px(28.0))
        .rounded(logical_px(tokens::RADIUS_XS))
        .hover(move |s| s.bg(hover_bg))
        .flex()
        .items_center()
        .justify_center()
        .on_click(cx.listener(|shell, _ev, _win, cx| {
            shell.toggle_rrail(cx);
        }))
        .child(
            CreoIcon::new(CreoIconName::SidebarRight)
                .size(CreoIconSize::S)
                .rgb(if open {
                    theme.brand_primary
                } else {
                    theme.text_secondary
                }),
        );

    div()
        .size_full()
        .py(logical_px(tokens::SPACING_S))
        .flex()
        .flex_col()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .child(toggle_btn)
        .child(
            div()
                .w(logical_px(20.0))
                .h(logical_px(1.0))
                .bg(to_rgba(theme.surface_border_subtle)),
        )
        .child(super::board_pane::render_rrail_board_button(shell, cx))
        .child(tab_btn(
            "rrail-tab-prs",
            CreoIconName::GitBranch,
            "Pull Requests",
            RrailTab::Prs,
            Some(pr_count),
            cx,
        ))
        .child(tab_btn(
            "rrail-tab-code",
            CreoIconName::FolderOpen,
            "Code Explorer",
            RrailTab::Code,
            None,
            cx,
        ))
        .child(tab_btn(
            "rrail-tab-logs",
            CreoIconName::Terminal,
            "Debug Logs",
            RrailTab::Logs,
            None,
            cx,
        ))
        .into_any_element()
}

fn render_drawer(
    shell: &mut VpShell,
    active_lane: Option<&str>,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let active_idx = match shell.rrail_ui.active_tab {
        RrailTab::Prs => 0,
        RrailTab::Code => 1,
        RrailTab::Logs => 2,
    };
    let weak = cx.weak_entity();
    let header = div()
        .w_full()
        .px(logical_px(tokens::SPACING_S))
        .py(logical_px(tokens::SPACING_XS))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .items_center()
        .justify_between()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            CreoSegmented::new(
                "rrail-drawer-tabs",
                [
                    CreoSegmentOption::new("PRs"),
                    CreoSegmentOption::new("Code"),
                    CreoSegmentOption::new("Logs"),
                ],
                active_idx,
            )
            .size(CreoSegmentedSize::S)
            .on_select(move |idx, _win, cx| {
                let tab = match *idx {
                    0 => RrailTab::Prs,
                    1 => RrailTab::Code,
                    _ => RrailTab::Logs,
                };
                let _ = weak.update(cx, |shell, cx| {
                    shell.set_rrail_tab(tab, cx);
                });
            }),
        )
        .child(
            CreoButton::new("rrail-close-drawer", "✕")
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(|shell, _ev, _win, cx| {
                    shell.toggle_rrail(cx);
                })),
        );

    let body = match shell.rrail_ui.active_tab {
        RrailTab::Prs => render_prs_tab(shell, active_lane, cx),
        RrailTab::Code => render_code_tab(shell, active_lane, cx),
        RrailTab::Logs => render_logs_tab(shell, cx),
    };

    div()
        .size_full()
        .flex()
        .flex_col()
        .child(header)
        .child(body)
        .into_any_element()
}

fn render_prs_tab(
    shell: &VpShell,
    active_lane: Option<&str>,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let Some(lane) = active_lane else {
        return div()
            .flex_1()
            .p(logical_px(tokens::SPACING_M))
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
            .text_color(to_rgba(theme.text_tertiary))
            .child("Lane を選択すると PR 一覧が表示されます。")
            .into_any_element();
    };

    let lane_refresh = lane.to_string();
    let view = shell.ui.last_prs_by_lane.get(lane).map(parse_lane_prs);

    let mut toolbar = div()
        .w_full()
        .px(logical_px(tokens::SPACING_S))
        .py(logical_px(tokens::SPACING_XS))
        .flex()
        .items_center()
        .justify_between()
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(to_rgba(theme.text_secondary))
                .child(SharedString::from(match &view {
                    Some(v) => format!("Open PRs ({})", v.prs.len()),
                    None => "Open PRs".to_string(),
                })),
        )
        .child(
            CreoButton::new("rrail-prs-refresh", "更新")
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.fetch_lane_prs(lane_refresh.clone(), cx);
                })),
        );

    let mut cards: Vec<AnyElement> = Vec::new();
    if let Some(ref v) = view {
        if let Some(err) = v.error.as_deref() {
            toolbar = toolbar.child(
                CreoPill::new(SharedString::from(err.to_string()))
                    .variant(CreoPillVariant::Error)
                    .size(CreoPillSize::S),
            );
        }
        let (pinned, rest) = order_prs(&v.prs, v.branch.as_deref());
        for (is_pinned, pr) in pinned
            .into_iter()
            .map(|p| (true, p))
            .chain(rest.into_iter().map(|p| (false, p)))
        {
            cards.push(render_pr_card(pr, is_pinned, cx));
        }
    }

    let list = CreoScrollList::new("rrail-prs-scroll")
        .gap(CreoListGap::S)
        .padding(SurfacePadding::S)
        .track_scroll(&shell.rrail_ui.prs_scroll)
        .empty_text(if view.is_none() {
            "PR を取得中…（「更新」で再取得できます）"
        } else {
            "open な PR はありません"
        })
        .children(cards);

    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .child(toolbar)
        .child(list)
        .into_any_element()
}

fn render_pr_card(pr: &PrItem, pinned: bool, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = cx.creo_theme();
    let url = pr.url.clone();
    let mut meta = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(logical_px(4.0))
        .child(
            CreoPill::new(SharedString::from(format!("#{}", pr.number)))
                .variant(if pinned {
                    CreoPillVariant::Brand
                } else {
                    CreoPillVariant::Neutral
                })
                .size(CreoPillSize::S),
        );
    if pinned {
        meta = meta.child(
            CreoPill::new("この Lane")
                .variant(CreoPillVariant::Brand)
                .size(CreoPillSize::S),
        );
    }
    if pr.draft {
        meta = meta.child(
            CreoPill::new("draft")
                .variant(CreoPillVariant::Neutral)
                .size(CreoPillSize::S),
        );
    }
    match pr.ci.as_str() {
        "pass" => {
            meta = meta.child(
                CreoPill::new("CI ✓")
                    .variant(CreoPillVariant::Success)
                    .size(CreoPillSize::S),
            );
        }
        "fail" => {
            meta = meta.child(
                CreoPill::new("CI ✗")
                    .variant(CreoPillVariant::Error)
                    .size(CreoPillSize::S),
            );
        }
        "pending" => {
            meta = meta.child(
                CreoPill::new("CI …")
                    .variant(CreoPillVariant::Warning)
                    .size(CreoPillSize::S),
            );
        }
        _ => {}
    }
    match pr.review.as_str() {
        "approved" => {
            meta = meta.child(
                CreoPill::new("approved")
                    .variant(CreoPillVariant::Success)
                    .size(CreoPillSize::S),
            );
        }
        "changes_requested" => {
            meta = meta.child(
                CreoPill::new("changes")
                    .variant(CreoPillVariant::Error)
                    .size(CreoPillSize::S),
            );
        }
        "review_required" => {
            meta = meta.child(
                CreoPill::new("review待ち")
                    .variant(CreoPillVariant::Warning)
                    .size(CreoPillSize::S),
            );
        }
        _ => {}
    }

    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    div()
        .id(SharedString::from(format!("rrail-pr-{}", pr.number)))
        .cursor_pointer()
        .w_full()
        .rounded(logical_px(tokens::RADIUS_S))
        .hover(move |s| s.bg(hover_bg))
        .on_click(cx.listener(move |shell, _ev, _win, _cx| {
            shell.open_external_url(url.clone());
        }))
        .child(
            CreoSurface::new()
                .elevation(SurfaceElevation::Card)
                .padding(SurfacePadding::S)
                .map_div(|d| d.w_full().flex().flex_col().gap(logical_px(4.0)))
                .child(meta)
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(to_rgba(theme.text_primary))
                        .child(SharedString::from(pr.title.clone())),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .text_color(to_rgba(theme.text_tertiary))
                                .child(SharedString::from(pr.head.clone())),
                        )
                        .child(
                            CreoIcon::new(CreoIconName::ExternalLink)
                                .size(CreoIconSize::Xs)
                                .rgb(theme.text_tertiary),
                        ),
                ),
        )
        .into_any_element()
}

fn render_code_tab(
    shell: &mut VpShell,
    active_lane: Option<&str>,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let Some(lane) = active_lane.map(str::to_string) else {
        return div()
            .flex_1()
            .p(logical_px(tokens::SPACING_M))
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
            .text_color(to_rgba(theme.text_tertiary))
            .child("Lane を選択するとファイル一覧が表示されます。")
            .into_any_element();
    };

    let filter_entity = shell.rrail_ui.ensure_code_filter(cx);
    let query = filter_entity.read(cx).text().trim().to_ascii_lowercase();
    let selected_path = shell.rrail_ui.selected_code_path.clone();

    let lane_refresh = lane.clone();
    let toolbar = div()
        .w_full()
        .px(logical_px(tokens::SPACING_S))
        .py(logical_px(tokens::SPACING_XS))
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .child(div().flex_1().min_w_0().child(filter_entity))
        .child(
            CreoButton::new("rrail-code-refresh", "更新")
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.fetch_code_entries(lane_refresh.clone(), cx);
                })),
        );

    let entries_info = shell.ui.last_code_entries_by_lane.get(&lane).cloned();
    let mut file_rows: Vec<AnyElement> = Vec::new();
    if let Some((entries, truncated)) = entries_info {
        let mut shown = 0;
        for entry in entries {
            if entry.kind != EntryKind::File {
                continue;
            }
            if !query.is_empty() && !entry.rel_path.to_ascii_lowercase().contains(&query) {
                continue;
            }
            if shown >= MAX_VISIBLE_CODE_FILES {
                break;
            }
            shown += 1;
            let is_selected = selected_path.as_deref() == Some(entry.rel_path.as_str());
            let rel = entry.rel_path.clone();
            let lane_click = lane.clone();
            let bg = if is_selected {
                to_rgba(theme.brand_primary_subtle)
            } else {
                to_rgba(theme.surface_surface).alpha(0.0)
            };
            let fg = if is_selected {
                readable_brand_text(&theme, theme.brand_primary_subtle)
            } else {
                to_rgba(theme.text_primary)
            };
            let hover_bg = to_rgba(theme.surface_bg_emphasis);
            file_rows.push(
                div()
                    .id(SharedString::from(format!("rrail-file-{shown}")))
                    .cursor_pointer()
                    .w_full()
                    .px(logical_px(tokens::SPACING_XS))
                    .py(logical_px(4.0))
                    .rounded(logical_px(tokens::RADIUS_XS))
                    .bg(bg)
                    .hover(move |s| s.bg(hover_bg))
                    .flex()
                    .items_center()
                    .gap(logical_px(tokens::SPACING_XS))
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.open_code_file(lane_click.clone(), rel.clone(), cx);
                    }))
                    .child(
                        CreoIcon::new(CreoIconName::File)
                            .size(CreoIconSize::Xs)
                            .color(fg),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .text_color(fg)
                            .child(SharedString::from(entry.rel_path)),
                    )
                    .into_any_element(),
            );
        }
        if truncated {
            file_rows.push(
                CreoPill::new("ファイル数が上限に達したため一部省略")
                    .variant(CreoPillVariant::Neutral)
                    .size(CreoPillSize::S)
                    .into_any_element(),
            );
        }
    }

    let list = CreoScrollList::new("rrail-code-list")
        .gap(CreoListGap::Xs)
        .padding(SurfacePadding::Xs)
        .track_scroll(&shell.rrail_ui.code_list_scroll)
        .empty_text("ファイル一覧を取得中…")
        .children(file_rows);

    let mut panel = div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .child(toolbar)
        .child(div().flex_1().min_h_0().flex().flex_col().child(list));

    // File Content Viewer (`CreoSelectableText`, monospace)
    if let Some((file_lane, rel_path, payload)) = shell.ui.last_code_file.clone()
        && file_lane == lane
    {
        let (content_el, copy_text) =
            if let Some(text) = payload.get("text").and_then(Value::as_str) {
                let key = format!("rrail-code:{lane}:{rel_path}");
                let entity = shell.rrail_ui.text_cache.get_or_sync(
                    &key,
                    text,
                    tokens::TYPOGRAPHY_SIZE_XS,
                    true,
                    None,
                    cx,
                );
                (entity.into_any_element(), Some(text.to_string()))
            } else {
                let err = payload
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("読み込みできませんでした");
                (
                    CreoPill::new(SharedString::from(err.to_string()))
                        .variant(CreoPillVariant::Error)
                        .size(CreoPillSize::S)
                        .into_any_element(),
                    None,
                )
            };

        let mut viewer_header = div()
            .w_full()
            .px(logical_px(tokens::SPACING_S))
            .py(logical_px(4.0))
            .bg(to_rgba(theme.surface_bg_emphasis))
            .border_t_1()
            .border_b_1()
            .border_color(to_rgba(theme.surface_border_subtle))
            .flex()
            .items_center()
            .justify_between()
            .gap(logical_px(tokens::SPACING_XS))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(to_rgba(theme.text_primary))
                    .child(SharedString::from(rel_path)),
            );

        if let Some(txt) = copy_text {
            viewer_header = viewer_header.child(
                CreoButton::new("rrail-code-copy", "Copy")
                    .variant(CreoButtonVariant::Ghost)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(move |_shell, _ev, _win, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(txt.clone()));
                    })),
            );
        }

        let viewer_scroll = CreoScrollList::new("rrail-code-viewer")
            .gap(CreoListGap::Xs)
            .padding(SurfacePadding::S)
            .track_scroll(&shell.rrail_ui.code_view_scroll)
            .child(content_el);

        panel = panel.child(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .bg(to_rgba(theme.surface_surface))
                .child(viewer_header)
                .child(viewer_scroll),
        );
    }

    panel.into_any_element()
}

fn render_logs_tab(shell: &mut VpShell, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = cx.creo_theme();
    let source = shell.rrail_ui.log_source.clone();
    let active_idx = if source == "daemon" { 1 } else { 0 };
    let weak = cx.weak_entity();

    let lines = shell
        .ui
        .last_debug_log
        .get(&source)
        .cloned()
        .unwrap_or_default();
    let joined = lines.join("\n");
    let copy_joined = joined.clone();

    let toolbar = div()
        .w_full()
        .px(logical_px(tokens::SPACING_S))
        .py(logical_px(tokens::SPACING_XS))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .items_center()
        .justify_between()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            CreoSegmented::new(
                "rrail-log-source",
                [
                    CreoSegmentOption::new("app"),
                    CreoSegmentOption::new("daemon"),
                ],
                active_idx,
            )
            .size(CreoSegmentedSize::S)
            .on_select(move |idx, _win, cx| {
                let next = if *idx == 1 { "daemon" } else { "app" };
                let _ = weak.update(cx, |shell, cx| {
                    shell.set_rrail_log_source(next.to_string(), cx);
                });
            }),
        )
        .child(
            CreoButton::new("rrail-logs-copy", "Copy")
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .disabled(copy_joined.is_empty())
                .on_click(cx.listener(move |_shell, _ev, _win, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copy_joined.clone()));
                })),
        );

    let children: Vec<AnyElement> = if joined.is_empty() {
        Vec::new()
    } else {
        let key = format!("rrail-log:{source}");
        let entity = shell.rrail_ui.text_cache.get_or_sync(
            &key,
            &joined,
            tokens::TYPOGRAPHY_SIZE_XS,
            true,
            Some(to_hsla(theme.text_secondary)),
            cx,
        );
        vec![entity.into_any_element()]
    };

    let list = CreoScrollList::new("rrail-logs-scroll")
        .gap(CreoListGap::Xs)
        .padding(SurfacePadding::S)
        .track_scroll(&shell.rrail_ui.logs_scroll)
        .empty_text("ログ待機中…")
        .children(children);

    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .child(toolbar)
        .child(list)
        .into_any_element()
}

// ---------------------------------------------------------------------------
// VpShell Rrail Actions (co-located to keep `ui/mod.rs` edits minimal)
// ---------------------------------------------------------------------------

impl VpShell {
    pub(crate) fn toggle_rrail(&mut self, cx: &mut Context<Self>) {
        self.rrail_ui.open = !self.rrail_ui.open;
        self.persist_rrail_layout();
        self.sync_rrail_subscriptions();
        cx.notify();
    }

    pub(crate) fn select_rrail_tab(&mut self, tab: RrailTab, cx: &mut Context<Self>) {
        if self.rrail_ui.open && self.rrail_ui.active_tab == tab {
            self.rrail_ui.open = false;
        } else {
            self.rrail_ui.open = true;
            self.rrail_ui.active_tab = tab;
        }
        self.persist_rrail_layout();
        self.sync_rrail_subscriptions();
        cx.notify();
    }

    pub(crate) fn set_rrail_tab(&mut self, tab: RrailTab, cx: &mut Context<Self>) {
        self.rrail_ui.active_tab = tab;
        self.sync_rrail_subscriptions();
        cx.notify();
    }

    pub(crate) fn set_rrail_log_source(&mut self, source: String, cx: &mut Context<Self>) {
        if self.rrail_ui.log_source == source {
            return;
        }
        self.rrail_ui.log_source = source.clone();
        if self.rrail_ui.open && self.rrail_ui.active_tab == RrailTab::Logs {
            self.rrail_ui.log_watching = true;
            crate::app::dispatch_window_event(
                crate::events::AppEvent::DebugLogWatch { source },
                &mut self.ui,
                &self.runtime,
            );
        }
        cx.notify();
    }

    pub(crate) fn fetch_lane_prs(&mut self, lane: String, cx: &mut Context<Self>) {
        self.rrail_ui.last_fetched_prs_lane = Some(lane.clone());
        crate::app::dispatch_window_event(
            crate::events::AppEvent::LanePrsFetch { lane },
            &mut self.ui,
            &self.runtime,
        );
        cx.notify();
    }

    pub(crate) fn fetch_code_entries(&mut self, lane: String, cx: &mut Context<Self>) {
        self.rrail_ui.last_fetched_code_lane = Some(lane.clone());
        crate::app::dispatch_window_event(
            crate::events::AppEvent::CodeList { lane },
            &mut self.ui,
            &self.runtime,
        );
        cx.notify();
    }

    pub(crate) fn open_code_file(
        &mut self,
        lane: String,
        rel_path: String,
        cx: &mut Context<Self>,
    ) {
        self.rrail_ui.selected_code_path = Some(rel_path.clone());
        crate::app::dispatch_window_event(
            crate::events::AppEvent::CodeRead { lane, rel_path },
            &mut self.ui,
            &self.runtime,
        );
        cx.notify();
    }

    pub(crate) fn sync_rrail_subscriptions(&mut self) {
        let want_log = self.rrail_ui.open && self.rrail_ui.active_tab == RrailTab::Logs;
        if want_log != self.rrail_ui.log_watching {
            self.rrail_ui.log_watching = want_log;
            let ev = if want_log {
                crate::events::AppEvent::DebugLogWatch {
                    source: self.rrail_ui.log_source.clone(),
                }
            } else {
                crate::events::AppEvent::DebugLogUnwatch
            };
            crate::app::dispatch_window_event(ev, &mut self.ui, &self.runtime);
        }
        if !self.rrail_ui.open {
            return;
        }
        let Some(lane) = self.ui.sidebar_state.active_lane_address.clone() else {
            return;
        };
        match self.rrail_ui.active_tab {
            RrailTab::Prs => {
                if self.rrail_ui.last_fetched_prs_lane.as_deref() != Some(lane.as_str()) {
                    self.rrail_ui.last_fetched_prs_lane = Some(lane.clone());
                    crate::app::dispatch_window_event(
                        crate::events::AppEvent::LanePrsFetch { lane },
                        &mut self.ui,
                        &self.runtime,
                    );
                }
            }
            RrailTab::Code => {
                if self.rrail_ui.last_fetched_code_lane.as_deref() != Some(lane.as_str()) {
                    self.rrail_ui.last_fetched_code_lane = Some(lane.clone());
                    crate::app::dispatch_window_event(
                        crate::events::AppEvent::CodeList { lane },
                        &mut self.ui,
                        &self.runtime,
                    );
                }
            }
            RrailTab::Logs => {}
        }
    }

    fn persist_rrail_layout(&mut self) {
        let width = self
            .ui
            .persist
            .session
            .shell_layout()
            .map_or(280.0, |l| l.sidebar_width);
        let right_pct = self
            .ui
            .persist
            .session
            .shell_layout()
            .and_then(|l| l.right_sidebar_pct);
        crate::app::dispatch_window_event(
            crate::events::AppEvent::ShellLayout {
                sidebar_width: width,
                sidebar_form: if self.sidebar_open {
                    "full".into()
                } else {
                    "slim".into()
                },
                right_sidebar_open: self.rrail_ui.open,
                right_sidebar_pct: right_pct,
            },
            &mut self.ui,
            &self.runtime,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn branch_slug_strips_branch_step_stage_prefixes() {
        assert_eq!(branch_slug("wip/gpui-chat-core"), "gpui-chat-core");
        assert_eq!(branch_slug("review/gpui-chat-core"), "gpui-chat-core");
        assert_eq!(branch_slug("spike/test"), "test");
        assert_eq!(branch_slug("exp/proto"), "proto");
        assert_eq!(branch_slug("nightly"), "nightly");
    }

    #[test]
    fn parse_and_order_prs_pins_matching_lane_branch_slug() {
        let payload = json!({
            "available": true,
            "branch": "wip/gpui-chat-core",
            "prs": [
                {"number": 100, "title": "Other PR", "url": "https://example.com/100", "draft": false, "head": "review/other", "ci": "pass", "review": "approved"},
                {"number": 101, "title": "Wave 2-A", "url": "https://example.com/101", "draft": true, "head": "review/gpui-chat-core", "ci": "pending", "review": "unknown_value"}
            ]
        });
        let view = parse_lane_prs(&payload);
        assert!(view.available);
        assert_eq!(view.prs.len(), 2);
        assert_eq!(view.prs[1].review, "none");

        let (pinned, rest) = order_prs(&view.prs, view.branch.as_deref());
        assert_eq!(pinned.map(|p| p.number), Some(101));
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].number, 100);
    }
}
