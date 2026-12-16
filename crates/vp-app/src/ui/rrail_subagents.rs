//! Right EdgeRail の **Agents**（Subagents）タブ — focused chat session の Subagent 状況インスペクタ。
//!
//! - 既定は `Running`（稼働中のみ、完了したら一覧から消える）。`History` に切り替えた時だけ
//!   同セッション内の完了・失敗・中断した Subagent も振り返れる（mako 裁定 2026-12-13）
//! - カードをクリックすると `SubagentEntry` のライブ出力を `CreoSelectableText` で展開（コピー可）
//! - 開閉はユーザー操作のみ。Subagent の起動・終了で drawer を自動で開閉しない

use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName,
    CreoIconSize, CreoListGap, CreoPill, CreoPillSize, CreoPillVariant, CreoScrollList,
    CreoSegmentOption, CreoSegmented, CreoSegmentedSize, CreoSurface, SurfaceElevation,
    SurfacePadding, logical_px, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, ClipboardItem, Context, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, div,
};

use super::VpShell;
use super::rrail::active_focused_chat;
use crate::chat::model::{
    RunningSubagent, SubagentEntry, SubagentListFilter, SubagentOverview, SubagentRunStatus,
    SubagentTaskView, head_line,
};

/// 展開ログの表示上限（末尾を残す。ライブ出力は最新が大事）。
pub const MAX_SUBAGENT_LOG_CHARS: usize = 8_000;

// ---------------------------------------------------------------------------
// calculations
// ---------------------------------------------------------------------------

/// カードの地トーン 1 行メトリクス（last tool · N tools · tok · 時間 · background）。
/// type / description はカード側で別表示するので含めない。
#[must_use]
pub fn subagent_metrics_line(task: &SubagentTaskView) -> String {
    let mut parts = Vec::new();
    if let Some(tool) = task.last_tool_name.as_deref().filter(|s| !s.is_empty()) {
        parts.push(tool.to_string());
    }
    if let Some(n) = task.tool_uses {
        parts.push(format!("{n} tool{}", if n == 1 { "" } else { "s" }));
    }
    if let Some(tok) = task.total_tokens {
        parts.push(if tok >= 1000 {
            format!("{:.1}k tok", tok as f64 / 1000.0)
        } else {
            format!("{tok} tok")
        });
    }
    if let Some(ms) = task.duration_ms {
        let sec = ms as f64 / 1000.0;
        parts.push(if sec < 60.0 {
            format!("{sec:.1}s")
        } else {
            let total = sec.round() as u64;
            format!("{}m {}s", total / 60, total % 60)
        });
    }
    if task.backgrounded == Some(true) {
        parts.push("background".to_string());
    }
    parts.join(" · ")
}

/// `SubagentEntry` 列をコピー可能なプレーンテキストへ。本文（role = text）はそのまま、
/// それ以外（tool_use / tool_result / thinking …）は `▸ role: ` を前置。長文は末尾を残す。
#[must_use]
pub fn format_subagent_log(entries: &[SubagentEntry], max_chars: usize) -> String {
    let joined = entries
        .iter()
        .map(|e| {
            if e.role == "text" {
                e.text.clone()
            } else {
                format!("▸ {}: {}", e.role, e.text)
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let total = joined.chars().count();
    if total <= max_chars {
        return joined;
    }
    let tail: String = joined.chars().skip(total - max_chars).collect();
    format!("…（先頭を省略しました）\n{tail}")
}

/// Composer 直上チップの文言（`{n} subagent(s) running · 先頭の要約`）。
#[must_use]
pub fn subagent_chip_label(running: &[RunningSubagent]) -> String {
    let n = running.len();
    let activity = |agent: &RunningSubagent| agent.task.as_ref().and_then(super::activity::child);
    if let Some(a) = running.first().and_then(activity)
        && n > 1
        && running.iter().all(|r| activity(r) == Some(a))
    {
        return format!("{} ×{n}", a.label());
    }
    let head = format!("{n} subagent{} running", if n == 1 { "" } else { "s" });
    match running.first() {
        Some(first) if !first.title.trim().is_empty() => {
            format!("{head} · {}", head_line(&first.title, 40))
        }
        _ => head,
    }
}

const fn status_pill_variant(status: SubagentRunStatus) -> CreoPillVariant {
    match status {
        SubagentRunStatus::Running => CreoPillVariant::Info,
        SubagentRunStatus::Completed => CreoPillVariant::Success,
        SubagentRunStatus::Error => CreoPillVariant::Error,
        SubagentRunStatus::Stopped => CreoPillVariant::Neutral,
    }
}

// ---------------------------------------------------------------------------
// rendering
// ---------------------------------------------------------------------------

pub(crate) fn render_subagents_tab(shell: &mut VpShell, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = cx.creo_theme();
    let filter = shell.rrail_ui.subagents_filter;
    let overviews: Vec<SubagentOverview> =
        active_focused_chat(shell).map_or_else(Vec::new, |c| c.subagent_overviews(filter));
    let active_idx = match filter {
        SubagentListFilter::Running => 0,
        SubagentListFilter::History => 1,
    };
    let weak = cx.weak_entity();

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
                "rrail-subagents-filter",
                [
                    CreoSegmentOption::new("Running"),
                    CreoSegmentOption::new("History"),
                ],
                active_idx,
            )
            .size(CreoSegmentedSize::S)
            .on_select(move |idx, _win, cx| {
                let next = if *idx == 1 {
                    SubagentListFilter::History
                } else {
                    SubagentListFilter::Running
                };
                let _ = weak.update(cx, |shell, cx| {
                    shell.set_rrail_subagents_filter(next, cx);
                });
            }),
        )
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(format!("{} 件", overviews.len()))),
        );

    let selected = shell.rrail_ui.selected_subagent.clone();
    let mut cards = Vec::with_capacity(overviews.len());
    for o in &overviews {
        let expanded = selected.as_deref() == Some(o.call_id.as_str());
        cards.push(render_subagent_card(shell, o, expanded, cx));
    }

    let list = CreoScrollList::new("rrail-subagents-scroll")
        .gap(CreoListGap::Xs)
        .padding(SurfacePadding::S)
        .track_scroll(&shell.rrail_ui.subagents_scroll)
        .empty_text(match filter {
            SubagentListFilter::Running => "稼働中の Subagent はありません",
            SubagentListFilter::History => "このセッションの Subagent はまだありません",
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

fn render_subagent_card(
    shell: &mut VpShell,
    o: &SubagentOverview,
    expanded: bool,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let call_id = o.call_id.clone();

    let mut meta = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(logical_px(4.0))
        .child(
            CreoPill::new(if o.status == SubagentRunStatus::Running {
                o.task
                    .as_ref()
                    .and_then(super::activity::child)
                    .map_or("working", |a| a.label())
            } else {
                o.status.label()
            })
            .variant(status_pill_variant(o.status))
            .size(CreoPillSize::S),
        );
    if let Some(t) = o.subagent_type.as_deref() {
        meta = meta.child(
            CreoPill::new(SharedString::from(t.to_string()))
                .variant(CreoPillVariant::Neutral)
                .size(CreoPillSize::S),
        );
    }

    // 見出し（クリックでログ展開トグル）。ログ本文・Copy はクリック範囲の外に置き、
    // 選択やコピー操作で折りたたまれないようにする
    let mut head = div()
        .id(SharedString::from(format!("rrail-subagent-{}", o.call_id)))
        .w_full()
        .flex()
        .flex_col()
        .gap(logical_px(4.0))
        .child(meta)
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(to_rgba(theme.text_primary))
                .child(SharedString::from(o.title.clone())),
        );

    if let Some(metrics) = o
        .task
        .as_ref()
        .map(subagent_metrics_line)
        .filter(|s| !s.is_empty())
    {
        head = head.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .truncate()
                .child(SharedString::from(metrics)),
        );
    }

    if !o.log.is_empty() {
        let hint = if expanded {
            format!("ログ {} 件 — クリックで閉じる", o.log.len())
        } else {
            format!("ログ {} 件 — クリックで展開", o.log.len())
        };
        let hover_bg = to_rgba(theme.surface_bg_emphasis);
        head = head
            .cursor_pointer()
            .rounded(logical_px(tokens::RADIUS_XS))
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                shell.toggle_rrail_subagent_log(call_id.clone(), cx);
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(logical_px(4.0))
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child(
                        CreoIcon::new(if expanded {
                            CreoIconName::ChevronDown
                        } else {
                            CreoIconName::ChevronRight
                        })
                        .size(CreoIconSize::Xs)
                        .rgb(theme.text_tertiary),
                    )
                    .child(SharedString::from(hint)),
            );
    }

    let mut body = CreoSurface::new()
        .elevation(SurfaceElevation::Card)
        .padding(SurfacePadding::S)
        .map_div(|d| d.w_full().flex().flex_col().gap(logical_px(4.0)))
        .child(head);

    if expanded && !o.log.is_empty() {
        let text = format_subagent_log(&o.log, MAX_SUBAGENT_LOG_CHARS);
        // Copy は表示の切り詰めに関係なく全文
        let copy_text = format_subagent_log(&o.log, usize::MAX);
        let key = format!("rrail-subagent-log:{}", o.call_id);
        let entity = shell.rrail_ui.text_cache.get_or_sync(
            &key,
            &text,
            tokens::TYPOGRAPHY_SIZE_XS,
            true,
            Some(to_hsla(theme.text_secondary)),
            cx,
        );
        body = body
            .child(
                div().w_full().flex().justify_end().child(
                    CreoButton::new(
                        SharedString::from(format!("rrail-subagent-copy-{}", o.call_id)),
                        "Copy",
                    )
                    .variant(CreoButtonVariant::Ghost)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(move |_shell, _ev, _win, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                    })),
                ),
            )
            .child(
                div()
                    .w_full()
                    .p(logical_px(tokens::SPACING_XS))
                    .rounded(logical_px(tokens::RADIUS_XS))
                    .bg(to_rgba(theme.surface_bg_subtle))
                    .child(entity),
            );
    }

    div().w_full().child(body).into_any_element()
}

// ---------------------------------------------------------------------------
// actions
// ---------------------------------------------------------------------------

impl VpShell {
    pub(crate) fn set_rrail_subagents_filter(
        &mut self,
        filter: SubagentListFilter,
        cx: &mut Context<Self>,
    ) {
        if self.rrail_ui.subagents_filter == filter {
            return;
        }
        self.rrail_ui.subagents_filter = filter;
        cx.notify();
    }

    pub(crate) fn toggle_rrail_subagent_log(&mut self, call_id: String, cx: &mut Context<Self>) {
        if self.rrail_ui.selected_subagent.as_deref() == Some(call_id.as_str()) {
            self.rrail_ui.selected_subagent = None;
        } else {
            self.rrail_ui.selected_subagent = Some(call_id);
        }
        cx.notify();
    }

    /// Composer 直上チップから: Rsidebar の Subagents タブを開く（既に開いていても閉じない）。
    pub(crate) fn open_rrail_subagents(&mut self, cx: &mut Context<Self>) {
        if self.rrail_ui.open && self.rrail_ui.active_tab == super::rrail::RrailTab::Subagents {
            return;
        }
        self.select_rrail_tab(super::rrail::RrailTab::Subagents, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(role: &str, text: &str) -> SubagentEntry {
        SubagentEntry {
            role: role.to_string(),
            text: text.to_string(),
        }
    }

    #[test]
    fn activity_projection_groups_only_matching_live_children() {
        let child = RunningSubagent {
            call_id: "a".into(),
            title: "A".into(),
            task: Some(SubagentTaskView {
                status: "running".into(),
                subagent_type: Some("reviewer".into()),
                ..Default::default()
            }),
        };
        let mut agents = vec![child.clone(), child];
        agents[1].call_id = "b".into();
        assert_eq!(subagent_chip_label(&agents), "reviewing ×2");
        agents[1].task.as_mut().unwrap().last_tool_name = Some("Grep".into());
        assert_eq!(subagent_chip_label(&agents), "reviewing ×2");
        agents[1].task.as_mut().unwrap().subagent_type = Some("checker".into());
        assert!(!subagent_chip_label(&agents).contains("×2"));
    }

    #[test]
    fn metrics_line_formats_tool_tokens_and_duration_without_type() {
        let task = SubagentTaskView {
            subagent_type: Some("Explore".into()),
            description: Some("ignored here".into()),
            last_tool_name: Some("Grep".into()),
            tool_uses: Some(1),
            total_tokens: Some(1500),
            duration_ms: Some(75_000),
            backgrounded: Some(true),
            ..Default::default()
        };
        assert_eq!(
            subagent_metrics_line(&task),
            "Grep · 1 tool · 1.5k tok · 1m 15s · background"
        );
        assert_eq!(subagent_metrics_line(&SubagentTaskView::default()), "");
    }

    #[test]
    fn format_log_prefixes_non_text_roles_and_keeps_tail_when_long() {
        let log = vec![entry("text", "hello"), entry("tool_use", "Read a.rs")];
        assert_eq!(
            format_subagent_log(&log, 1000),
            "hello\n▸ tool_use: Read a.rs"
        );

        let long = vec![entry("text", "abcdefghij")];
        let out = format_subagent_log(&long, 4);
        assert!(out.starts_with("…（先頭を省略しました）\n"));
        assert!(out.ends_with("ghij"));
        // Copy 用（上限なし）は切り詰めない
        assert_eq!(format_subagent_log(&long, usize::MAX), "abcdefghij");
    }

    #[test]
    fn chip_label_counts_and_summarizes_first_subagent() {
        let one = vec![RunningSubagent {
            call_id: "c1".into(),
            title: "Explore codebase".into(),
            task: None,
        }];
        assert_eq!(
            subagent_chip_label(&one),
            "1 subagent running · Explore codebase"
        );
        let mut two = one.clone();
        two.push(RunningSubagent {
            call_id: "c2".into(),
            title: "Review".into(),
            task: None,
        });
        assert_eq!(
            subagent_chip_label(&two),
            "2 subagents running · Explore codebase"
        );
        assert_eq!(subagent_chip_label(&[]), "0 subagents running");
    }
}
