//! Chat 上端の常駐ステップ表示（`ConversationEvent::Plan`）。
//!
//! 出どころは agy の `update_steps`（`pending` / `in_progress` / `done` / `skipped` / `failed`）と
//! Claude の `TodoWrite`（`pending` / `in_progress` / `completed`）。語彙の違いは [`StepState`] で吸収する。
//!
//! - Calculations: [`StepState::parse`] / [`PlanProgress::of`] / [`step_text`]
//! - 描画: [`render_plan_widget`]。畳んでも、今のステップは見出しの 1 行に残る

use creo_ui_gpui::{CreoIcon, CreoIconName, CreoIconSize, CreoTheme, logical_px, to_rgba, tokens};
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div,
};

use super::model::{ChatState, PillId, PlanEntry};
use super::view::{
    CHAT_CONTENT_PAD_X_PX, PillTone, bounded_block, fixed_slot, observe_pill, render_settle_pill,
    wrap_row, wrap_text_slot,
};
use crate::ui::VpShell;

/// ステップの状態（engine ごとの語彙を畳んだもの）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepState {
    Pending,
    InProgress,
    Done,
    Skipped,
    Failed,
}

impl StepState {
    /// 知らない語彙は未着手として出す（消さない・済んだことにしない）。
    #[must_use]
    pub fn parse(status: &str) -> Self {
        match status {
            "in_progress" => Self::InProgress,
            "done" | "completed" => Self::Done,
            "skipped" => Self::Skipped,
            "failed" => Self::Failed,
            _ => Self::Pending,
        }
    }

    const fn glyph(self) -> &'static str {
        match self {
            Self::Pending => "○",
            Self::InProgress => "●",
            Self::Done => "✓",
            Self::Skipped => "–",
            Self::Failed => "✗",
        }
    }
}

/// 見出しに出す集計。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PlanProgress {
    pub done: usize,
    pub skipped: usize,
    pub failed: usize,
    pub total: usize,
    /// 今のステップ（最初の `in_progress`）の文。
    pub current: Option<String>,
}

impl PlanProgress {
    #[must_use]
    pub fn of(entries: &[PlanEntry]) -> Self {
        let mut p = Self {
            total: entries.len(),
            ..Self::default()
        };
        for entry in entries {
            match StepState::parse(&entry.status) {
                StepState::Done => p.done += 1,
                StepState::Skipped => p.skipped += 1,
                StepState::Failed => p.failed += 1,
                StepState::InProgress if p.current.is_none() => {
                    p.current = Some(step_text(entry).to_string());
                }
                StepState::InProgress | StepState::Pending => {}
            }
        }
        p
    }

    /// まだ動くステップがある（見送り・失敗は終わったものに数える）。
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.done + self.skipped + self.failed < self.total
    }
}

/// ステップの文。進行中は `active_form` があればそちら。
#[must_use]
pub fn step_text(entry: &PlanEntry) -> &str {
    entry
        .active_form
        .as_deref()
        .filter(|t| {
            StepState::parse(&entry.status) == StepState::InProgress && !t.trim().is_empty()
        })
        .unwrap_or(&entry.content)
}

/// 見出しの控えめな補足（`見送り 1` / `失敗 1`）。
fn aside(text: String, color: creo_ui::tokens::Rgb) -> gpui::Div {
    fixed_slot(div())
        .whitespace_nowrap()
        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
        .text_color(to_rgba(color))
        .child(SharedString::from(text))
}

fn render_step(entry: &PlanEntry, theme: &CreoTheme) -> gpui::Div {
    let state = StepState::parse(&entry.status);
    let (glyph_color, text_color) = match state {
        StepState::Pending => (theme.text_tertiary, theme.text_primary),
        StepState::InProgress => (theme.brand_primary, theme.text_primary),
        StepState::Done => (theme.semantic_success, theme.text_secondary),
        StepState::Skipped => (theme.text_tertiary, theme.text_tertiary),
        StepState::Failed => (theme.semantic_error, theme.semantic_error),
    };
    let mut text = wrap_text_slot(div())
        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
        .text_color(to_rgba(text_color));
    if state == StepState::InProgress {
        text = text.font_weight(gpui::FontWeight::SEMIBOLD);
    }
    if state == StepState::Skipped {
        text = text.line_through();
    }
    wrap_row(div())
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            fixed_slot(div())
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(glyph_color))
                .child(state.glyph()),
        )
        .child(text.child(SharedString::from(step_text(entry).to_string())))
}

/// 常駐ステップ表示。見出しは畳んでいても `完了/全件` と今のステップを 1 行で見せる。
pub(super) fn render_plan_widget(
    shell: &mut VpShell,
    lane: &str,
    session_key: u32,
    chat: &ChatState,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    if chat.plan.is_empty() {
        return None;
    }
    let theme = shell.creo_theme(cx);
    let progress = PlanProgress::of(&chat.plan);
    let settle = observe_pill(
        shell,
        lane,
        session_key,
        PillId::Plan,
        progress.is_open(),
        cx,
    );
    let plan_key = (lane.to_string(), session_key);
    let expanded = !shell.chat_ui.plan_collapsed.contains(&plan_key);

    let mut header = div()
        .id("chat-plan-header")
        .w_full()
        .min_w_0()
        .cursor_pointer()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            if !shell.chat_ui.plan_collapsed.remove(&plan_key) {
                shell.chat_ui.plan_collapsed.insert(plan_key.clone());
            }
            cx.notify();
        }))
        .child(
            CreoIcon::new(if expanded {
                CreoIconName::ChevronDown
            } else {
                CreoIconName::ChevronRight
            })
            .size(CreoIconSize::Xs)
            .rgb(theme.text_secondary),
        )
        .child(
            fixed_slot(div())
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(to_rgba(theme.text_primary))
                .child("Plan"),
        )
        .child(fixed_slot(div()).child(render_settle_pill(
            format!("{}/{}", progress.done, progress.total),
            CreoIconName::List,
            if progress.failed > 0 {
                PillTone::Error
            } else {
                PillTone::Neutral
            },
            settle,
            &theme,
        )));
    if progress.failed > 0 {
        header = header.child(aside(
            format!("失敗 {}", progress.failed),
            theme.semantic_error,
        ));
    }
    if progress.skipped > 0 {
        header = header.child(aside(
            format!("見送り {}", progress.skipped),
            theme.text_tertiary,
        ));
    }
    if let Some(current) = progress.current.filter(|_| !expanded) {
        header = header.child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_secondary))
                .child(SharedString::from(current)),
        );
    }

    let mut card = bounded_block(div())
        .px(logical_px(CHAT_CONTENT_PAD_X_PX))
        .py(logical_px(tokens::SPACING_XS))
        .bg(to_rgba(theme.surface_bg_subtle))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_col()
        .gap(logical_px(4.0))
        .child(header);
    if expanded {
        card = card.child(
            bounded_block(div())
                .pl(logical_px(tokens::SPACING_M))
                .flex()
                .flex_col()
                .gap(logical_px(3.0))
                .children(chat.plan.iter().map(|entry| render_step(entry, &theme))),
        );
    }
    Some(card.into_any_element())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(content: &str, status: &str) -> PlanEntry {
        PlanEntry {
            content: content.into(),
            status: status.into(),
            active_form: None,
        }
    }

    #[test]
    fn status_words_of_both_engines_are_folded() {
        for (word, state) in [
            ("pending", StepState::Pending),
            ("in_progress", StepState::InProgress),
            ("done", StepState::Done),
            ("completed", StepState::Done),
            ("skipped", StepState::Skipped),
            ("failed", StepState::Failed),
            ("", StepState::Pending),
            ("something_new", StepState::Pending),
        ] {
            assert_eq!(StepState::parse(word), state, "{word}");
        }
    }

    /// 見送り・失敗は「完了」に数えないが、残りが無ければ計画は終わっている（ピルを稼働中のままにしない）。
    #[test]
    fn progress_counts_done_only_and_closes_when_nothing_is_left() {
        let p = PlanProgress::of(&[
            step("a", "done"),
            step("b", "completed"),
            step("c", "in_progress"),
            step("d", "in_progress"),
            step("e", "skipped"),
            step("f", "failed"),
            step("g", "pending"),
        ]);
        assert_eq!((p.done, p.skipped, p.failed, p.total), (2, 1, 1, 7));
        assert_eq!(p.current.as_deref(), Some("c"));
        assert!(p.is_open());

        let closed =
            PlanProgress::of(&[step("a", "done"), step("e", "skipped"), step("f", "failed")]);
        assert_eq!(closed.done, 1);
        assert_eq!(closed.current, None);
        assert!(!closed.is_open());
    }

    #[test]
    fn active_form_is_used_only_while_in_progress() {
        let mut e = step("Build view", "in_progress");
        e.active_form = Some("Building view".into());
        assert_eq!(step_text(&e), "Building view");
        assert_eq!(
            PlanProgress::of(std::slice::from_ref(&e))
                .current
                .as_deref(),
            Some("Building view")
        );
        e.status = "completed".into();
        assert_eq!(step_text(&e), "Build view");
        e.status = "in_progress".into();
        e.active_form = Some("  ".into());
        assert_eq!(step_text(&e), "Build view", "空の active_form は使わない");
    }
}
