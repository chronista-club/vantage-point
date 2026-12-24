//! Claude の「今だけの状態」: いましていること、終わった turn の要約、背景の shell。
//!
//! どれも会話の中身ではない（履歴に残らず、開き直すと消える）。

use std::collections::BTreeSet;

use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName,
    CreoIconSize, CreoTheme, logical_px, to_rgba, tokens,
};
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::claude_control::QUERY_TIMEOUT;
use super::model::{ChatState, head_line};
use super::view::CHAT_CONTENT_PAD_X_PX;
use crate::ui::VpShell;
use crate::ui::bokka_chat::format_elapsed_ms;

const OUTPUT_MAX_H_PX: f32 = 220.0;
const LIST_MAX_H_PX: f32 = 360.0;
/// 終わった shell を残す数（出力を後から見るため）。
const MAX_FINISHED: usize = 5;

/// 1 件の `shell_task` は部分的なスナップショット。`None` は「その event が運ばなかった」。
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ShellTask {
    pub task_id: String,
    pub status: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub backgrounded: Option<bool>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub summary: Option<String>,
}

impl ShellTask {
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.status == "running"
    }

    fn in_foreground(&self) -> bool {
        self.backgrounded == Some(false)
    }

    /// 終わった task は `running` に戻らない: 開き直した時の配り直しは、終わりの event に追い越され得る。
    fn merge(&mut self, next: Self) {
        if self.is_running() || !next.is_running() {
            self.status = next.status;
        }
        self.description = next.description.or(self.description.take());
        self.backgrounded = next.backgrounded.or(self.backgrounded);
        self.duration_ms = next.duration_ms.or(self.duration_ms);
        self.summary = next.summary.or(self.summary.take());
    }

    fn title(&self) -> &str {
        [&self.description, &self.summary]
            .into_iter()
            .flatten()
            .find(|text| !text.trim().is_empty())
            .map_or(self.task_id.as_str(), String::as_str)
    }

    fn status_label(&self) -> &str {
        match self.status.as_str() {
            "running" => "実行中",
            "completed" => "完了",
            "failed" => "失敗",
            "killed" | "stopped" => "停止",
            other => other,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
struct TurnOutcome {
    #[serde(default)]
    terminal_reason: Option<String>,
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    permission_denials: Vec<PermissionDenial>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
struct PermissionDenial {
    tool_name: String,
}

impl TurnOutcome {
    fn line(&self) -> Option<String> {
        let mut parts = Vec::new();
        match self.terminal_reason.as_deref() {
            None | Some("completed") => {}
            Some(reason) if reason.starts_with("aborted") => parts.push("中断".to_string()),
            Some(reason) => parts.push(format!("終了理由 {reason}")),
        }
        parts.extend(self.duration_ms.map(format_elapsed_ms));
        if !self.permission_denials.is_empty() {
            let tools: BTreeSet<&str> = self
                .permission_denials
                .iter()
                .map(|d| d.tool_name.as_str())
                .collect();
            parts.push(format!(
                "拒否 {}（{}）",
                self.permission_denials.len(),
                tools.into_iter().collect::<Vec<_>>().join(", ")
            ));
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }
}

/// session ごとの状態。[`ChatState`] が 1 つ持つ。
#[derive(Debug, Clone, Default)]
pub struct ClaudeLive {
    status: Option<String>,
    thinking_tokens: Option<u64>,
    outcome: Option<TurnOutcome>,
    shells: Vec<ShellTask>,
    /// 一覧から外した、終わった shell。遅れて届く配り直しで生き返らせないために覚える。
    forgotten: BTreeSet<String>,
}

impl ClaudeLive {
    /// 自分だけの event なら `true`（会話側は何もしなくてよい）。
    pub(super) fn fold(&mut self, kind: &str, ev: &Value) -> bool {
        match kind {
            "engine_status" => {
                self.status = ev["status"].as_str().map(str::to_string);
                self.thinking_tokens = None;
                if self.status.is_some() {
                    self.outcome = None;
                }
            }
            "thinking_tokens" => self.thinking_tokens = ev["estimated_tokens"].as_u64(),
            "turn_outcome" => self.outcome = TurnOutcome::deserialize(ev).ok(),
            "shell_task" => {
                if let Ok(task) = ShellTask::deserialize(ev) {
                    self.upsert(task);
                }
            }
            _ => {
                match kind {
                    // 応答が始まった。
                    "message_chunk" | "tool_call" => {
                        self.clear_status();
                        self.outcome = None;
                    }
                    // 本文つきの思考は会話に出る。token の概算は続いているので残す。
                    "thought_chunk" => self.status = None,
                    "turn_completed" | "error" => self.clear_status(),
                    "engine_exited" => {
                        self.clear_status();
                        self.shells.clear();
                        self.forgotten.clear();
                    }
                    "replay_start" => *self = Self::default(),
                    _ => {}
                }
                return false;
            }
        }
        true
    }

    fn clear_status(&mut self) {
        self.status = None;
        self.thinking_tokens = None;
    }

    fn upsert(&mut self, task: ShellTask) {
        if self.forgotten.contains(&task.task_id) {
            return;
        }
        match self.shells.iter_mut().find(|t| t.task_id == task.task_id) {
            Some(known) => known.merge(task),
            None => self.shells.push(task),
        }
        let mut excess = self
            .shells
            .iter()
            .filter(|t| !t.is_running() && !t.in_foreground())
            .count()
            .saturating_sub(MAX_FINISHED);
        self.shells.retain(|t| {
            // 前景で終わったものは tool の行に結果が出る。背景の分の枠を使わせない。
            let drop = !t.is_running() && (t.in_foreground() || excess > 0);
            if drop {
                excess -= usize::from(!t.in_foreground());
                self.forgotten.insert(t.task_id.clone());
            }
            !drop
        });
    }

    #[must_use]
    pub(crate) fn is_thinking(&self) -> bool {
        self.thinking_tokens.is_some()
    }

    /// Status 行に添える 1 行。いましていることが無ければ、直前の turn の要約。
    #[must_use]
    pub fn status_line(&self) -> Option<String> {
        if let Some(tokens) = self.thinking_tokens {
            return Some(format!("思考中 約 {tokens} tokens"));
        }
        match self.status.as_deref() {
            Some("requesting") => Some("応答待ち".to_string()),
            Some("compacting") => Some("会話を圧縮中".to_string()),
            Some(other) => Some(other.to_string()),
            None => self.outcome.as_ref()?.line(),
        }
    }

    /// 背景の shell（始まった順）。前景のものは tool の行に出ている。
    fn background(&self) -> impl Iterator<Item = &ShellTask> {
        self.shells.iter().filter(|t| t.backgrounded == Some(true))
    }

    fn dock_label(&self) -> String {
        let running: Vec<&ShellTask> = self.background().filter(|t| t.is_running()).collect();
        match running.as_slice() {
            [] => "背景 Bash（実行中なし）".to_string(),
            [one] => format!("背景 Bash · {}", head_line(one.title(), 80)),
            [.., last] => format!(
                "背景 Bash {} 件 · {}",
                running.len(),
                head_line(last.title(), 80)
            ),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ShellOutput {
    pub output: String,
    #[serde(default)]
    pub total_bytes: u64,
    #[serde(default)]
    pub truncated: bool,
}

/// ペインごとの dock の開閉と、開いている出力。
#[derive(Debug, Clone, Default)]
pub struct ShellDockState {
    open: bool,
    /// 出力を見ている task。応答は、まだ同じ task を見ている時だけ受ける。
    viewing: Option<String>,
    loading: bool,
    output: Option<Result<ShellOutput, String>>,
    stopping: BTreeSet<String>,
    stop_error: Option<String>,
}

impl ShellDockState {
    /// 出力を取りに行くべきなら `true`。
    fn view(&mut self, task_id: &str) -> bool {
        let same = self.viewing.as_deref() == Some(task_id);
        if same && self.loading {
            return false;
        }
        if !same {
            self.viewing = Some(task_id.to_string());
            self.output = None;
        }
        self.loading = true;
        true
    }

    fn finish_view(&mut self, task_id: &str, result: Result<ShellOutput, String>) {
        if self.viewing.as_deref() == Some(task_id) {
            self.loading = false;
            self.output = Some(result);
        }
    }

    fn close_output(&mut self) {
        self.viewing = None;
        self.loading = false;
        self.output = None;
    }

    fn begin_stop(&mut self, task_id: &str) -> bool {
        self.stop_error = None;
        self.stopping.insert(task_id.to_string())
    }

    fn finish_stop(&mut self, task_id: &str, result: Result<(), String>) {
        self.stopping.remove(task_id);
        // 別の task の成功で、先の失敗の理由を消さない。
        if let Err(e) = result {
            self.stop_error = Some(e);
        }
    }
}

impl VpShell {
    fn shell_dock(&mut self, lane: &str, session: u32) -> &mut ShellDockState {
        self.chat_ui
            .shell_docks
            .entry((lane.to_string(), session))
            .or_default()
    }

    fn load_shell_output(
        &mut self,
        lane: &str,
        session: u32,
        task_id: &str,
        cx: &mut Context<Self>,
    ) {
        if !self.shell_dock(lane, session).view(task_id) {
            return;
        }
        let key = (lane.to_string(), session);
        let id = task_id.to_string();
        self.claude_request(
            &key.clone(),
            "conversation_task_output",
            json!({ "task_id": task_id }),
            QUERY_TIMEOUT,
            cx,
            move |shell, result, _cx| {
                let output =
                    result.and_then(|v| serde_json::from_value(v).map_err(|e| e.to_string()));
                if let Some(dock) = shell.chat_ui.shell_docks.get_mut(&key) {
                    dock.finish_view(&id, output);
                }
            },
        );
        cx.notify();
    }

    /// 止まったことは `shell_task` の event で届く。ここで見るのは依頼の失敗だけ。
    fn stop_shell(&mut self, lane: &str, session: u32, task_id: &str, cx: &mut Context<Self>) {
        if !self.shell_dock(lane, session).begin_stop(task_id) {
            return;
        }
        let key = (lane.to_string(), session);
        let id = task_id.to_string();
        self.claude_request(
            &key.clone(),
            "conversation_task_stop",
            json!({ "task_id": task_id }),
            QUERY_TIMEOUT,
            cx,
            move |shell, result, _cx| {
                if let Some(dock) = shell.chat_ui.shell_docks.get_mut(&key) {
                    dock.finish_stop(&id, result.map(|_| ()));
                }
            },
        );
        cx.notify();
    }
}

fn small(text: impl Into<SharedString>, color: creo_ui::tokens::Rgb) -> gpui::Div {
    div()
        .min_w_0()
        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
        .text_color(to_rgba(color))
        .child(text.into())
}

/// Composer 直上の背景 Bash。走っている間は 1 行のチップを出し、押すと一覧が開く。
pub(crate) fn render_shell_dock(
    shell: &VpShell,
    lane: &str,
    session: u32,
    chat: &ChatState,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    let live = &chat.claude_live;
    let dock = shell
        .chat_ui
        .shell_docks
        .get(&(lane.to_string(), session))
        .cloned()
        .unwrap_or_default();
    let running = live.background().any(ShellTask::is_running);
    if live.background().next().is_none() || !(running || dock.open) {
        return None;
    }
    let theme = shell.creo_theme(cx);
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let lane_toggle = lane.to_string();
    let header = div()
        .id(SharedString::from(format!("shell-dock-{session}")))
        .role(gpui::Role::Button)
        .aria_label("背景 Bash の一覧を開閉する")
        .cursor_pointer()
        .w_full()
        .px(logical_px(CHAT_CONTENT_PAD_X_PX))
        .py(logical_px(4.0))
        .hover(move |s| s.bg(hover_bg))
        .flex()
        .items_center()
        .gap(logical_px(6.0))
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            let dock = shell.shell_dock(&lane_toggle, session);
            dock.open = !dock.open;
            if !dock.open {
                dock.close_output();
            }
            cx.notify();
        }))
        .child(
            CreoIcon::new(CreoIconName::Terminal)
                .size(CreoIconSize::Xs)
                .rgb(if running {
                    theme.brand_primary
                } else {
                    theme.text_tertiary
                }),
        )
        .child(
            small(live.dock_label(), theme.text_secondary)
                .flex_1()
                .truncate(),
        )
        .child(
            CreoIcon::new(if dock.open {
                CreoIconName::ChevronDown
            } else {
                CreoIconName::ChevronUp
            })
            .size(CreoIconSize::Xs)
            .rgb(theme.text_tertiary),
        );
    let mut root = div()
        .w_full()
        .flex_shrink_0()
        .bg(to_rgba(theme.surface_bg_subtle))
        .border_t_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_col()
        .child(header);
    if dock.open {
        let mut list = div()
            .id(SharedString::from(format!("shell-dock-list-{session}")))
            .w_full()
            .max_h(logical_px(LIST_MAX_H_PX))
            .overflow_y_scroll()
            .px(logical_px(CHAT_CONTENT_PAD_X_PX))
            .pb(logical_px(tokens::SPACING_XS))
            .flex()
            .flex_col()
            .gap(logical_px(4.0));
        if let Some(error) = &dock.stop_error {
            list = list.child(small(
                format!("停止できませんでした: {error}"),
                theme.semantic_error,
            ));
        }
        for task in live.background() {
            list = list.child(render_shell_row(task, &dock, lane, session, &theme, cx));
            if dock.viewing.as_deref() == Some(task.task_id.as_str()) {
                list = list.child(render_shell_output(&dock, session, &theme, cx));
            }
        }
        root = root.child(list);
    }
    Some(root.into_any_element())
}

fn render_shell_row(
    task: &ShellTask,
    dock: &ShellDockState,
    lane: &str,
    session: u32,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let id = task.task_id.as_str();
    let status_color = match task.status.as_str() {
        "running" => theme.brand_primary,
        "completed" => theme.semantic_success,
        "failed" => theme.semantic_error,
        _ => theme.text_tertiary,
    };
    let viewing = dock.viewing.as_deref() == Some(id);
    let button = |name: &str, label: &'static str, variant| {
        CreoButton::new(
            SharedString::from(format!("shell-{name}-{session}-{id}")),
            label,
        )
        .variant(variant)
        .size(CreoButtonSize::S)
    };
    let mut row = div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .child(small(task.status_label().to_string(), status_color).flex_shrink_0())
        .child(
            small(head_line(task.title(), 160), theme.text_primary)
                .flex_1()
                .truncate(),
        );
    if let Some(ms) = task.duration_ms {
        row = row.child(small(format_elapsed_ms(ms), theme.text_tertiary).flex_shrink_0());
    }
    let (lane_view, id_view) = (lane.to_string(), id.to_string());
    row = row.child(
        button(
            "output",
            if viewing { "更新" } else { "出力" },
            CreoButtonVariant::Ghost,
        )
        .disabled(viewing && dock.loading)
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            shell.load_shell_output(&lane_view, session, &id_view, cx);
        })),
    );
    if viewing {
        let lane_close = lane.to_string();
        row = row.child(
            button("close", "閉じる", CreoButtonVariant::Ghost).on_click(cx.listener(
                move |shell, _ev, _win, cx| {
                    shell.shell_dock(&lane_close, session).close_output();
                    cx.notify();
                },
            )),
        );
    }
    if task.is_running() {
        let (lane_stop, id_stop) = (lane.to_string(), id.to_string());
        row = row.child(
            button("stop", "停止", CreoButtonVariant::Secondary)
                .disabled(dock.stopping.contains(id))
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.stop_shell(&lane_stop, session, &id_stop, cx);
                })),
        );
    }
    row.into_any_element()
}

fn render_shell_output(
    dock: &ShellDockState,
    session: u32,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let (text, note, color) = match &dock.output {
        None => ("取得中…".to_string(), None, theme.text_tertiary),
        Some(Err(e)) => (
            format!("出力を取れませんでした: {e}"),
            None,
            theme.semantic_error,
        ),
        Some(Ok(out)) if out.output.trim().is_empty() => (
            "出力はまだありません".to_string(),
            None,
            theme.text_tertiary,
        ),
        Some(Ok(out)) => (
            out.output.trim_end().to_string(),
            out.truncated
                .then(|| format!("末尾だけを表示（全体 {} bytes）", out.total_bytes)),
            theme.text_primary,
        ),
    };
    let mono = creo_ui_gpui::build_mono_font_for_platform(
        cx.creo_mono_font_family(),
        creo_ui_gpui::FontPlatform::current(),
    );
    let mut body = div()
        .id(SharedString::from(format!("shell-output-{session}")))
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .max_h(logical_px(OUTPUT_MAX_H_PX))
        .overflow_y_scroll()
        .p(logical_px(tokens::SPACING_XS))
        .rounded(logical_px(tokens::RADIUS_S))
        .bg(to_rgba(theme.surface_bg_base))
        .font(mono);
    if let Some(note) = note {
        body = body.child(small(note, theme.text_tertiary));
    }
    body.child(small(text, color)).into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat(events: &[Value]) -> ChatState {
        let mut chat = ChatState::new();
        for ev in events {
            chat.fold_event(ev);
        }
        chat
    }

    fn shell(id: &str, status: &str) -> Value {
        json!({"kind": "shell_task", "task_id": id, "status": status})
    }

    fn started(id: &str, backgrounded: bool) -> Value {
        json!({"kind": "shell_task", "task_id": id, "status": "running",
            "description": format!("job {id}"), "backgrounded": backgrounded})
    }

    fn line(chat: &ChatState) -> Option<String> {
        chat.claude_live.status_line()
    }

    #[test]
    fn status_line_follows_the_turn_and_ends_with_its_summary() {
        let mut c = chat(&[json!({"kind": "engine_status", "status": "requesting"})]);
        let rev = c.content_rev;
        assert_eq!(line(&c).as_deref(), Some("応答待ち"));
        c.fold_event(&json!({"kind": "thinking_tokens", "estimated_tokens": 219}));
        assert_eq!(line(&c).as_deref(), Some("思考中 約 219 tokens"));
        assert_eq!(c.content_rev, rev, "会話の自動スクロールを動かさない");
        assert!(!c.is_streaming && c.items.is_empty());

        c.fold_event(&json!({"kind": "message_chunk", "text": "x"}));
        assert_eq!(line(&c), None);
        c.fold_event(&json!({"kind": "turn_outcome", "terminal_reason": "completed", "duration_ms": 2354,
            "permission_denials": [{"tool_name": "Bash"}, {"tool_name": "Bash"}, {"tool_name": "Write"}]}));
        c.fold_event(&json!({"kind": "turn_completed", "session_id": "s"}));
        assert_eq!(line(&c).as_deref(), Some("2.4s · 拒否 3（Bash, Write）"));

        c.fold_event(&json!({"kind": "engine_status", "status": "compacting"}));
        assert_eq!(line(&c).as_deref(), Some("会話を圧縮中"));
        c.fold_event(&json!({"kind": "engine_status"}));
        assert_eq!(line(&c), None, "前の turn の要約を今のものとして出さない");
    }

    #[test]
    fn unusual_endings_name_the_reason() {
        let ended = |reason: &str| {
            line(&chat(&[
                json!({"kind": "engine_status", "status": "requesting"}),
                json!({"kind": "turn_outcome", "terminal_reason": reason, "duration_ms": 61_000}),
                json!({"kind": "error", "message": "x"}),
            ]))
            .unwrap()
        };
        assert_eq!(ended("aborted_tools"), "中断 · 1m1s");
        assert_eq!(ended("max_turns"), "終了理由 max_turns · 1m1s");
    }

    #[test]
    fn thinking_without_text_is_an_activity() {
        let word = |c: &ChatState| {
            crate::ui::workspace_panes::resolve_session_status_pill(None, Some(c), false, true).word
        };
        let mut c = chat(&[json!({"kind": "thinking_tokens", "estimated_tokens": 50})]);
        assert_eq!(word(&c), "idle", "turn の外では出さない");
        c.is_streaming = true;
        assert_eq!(word(&c), "thinking");
        c.fold_event(&json!({"kind": "tool_call", "id": "r", "name": "Read", "input": {}}));
        assert_eq!(word(&c), "exploring");
    }

    #[test]
    fn only_background_shells_are_listed_and_partial_events_keep_known_fields() {
        let mut c = chat(&[started("fg", false), started("b1", true)]);
        assert_eq!(c.claude_live.dock_label(), "背景 Bash · job b1");
        c.fold_event(
            &json!({"kind": "shell_task", "task_id": "fg", "status": "running", "backgrounded": true}),
        );
        assert_eq!(c.claude_live.dock_label(), "背景 Bash 2 件 · job b1");
        c.fold_event(&shell("b1", "killed"));
        c.fold_event(
            &json!({"kind": "shell_task", "task_id": "b1", "status": "stopped", "duration_ms": 9}),
        );
        let b1 = &c.claude_live.shells[1];
        assert_eq!(
            (b1.title(), b1.status_label(), b1.duration_ms),
            ("job b1", "停止", Some(9))
        );
        assert!(
            c.running_subagents().is_empty(),
            "subagent としては数えない"
        );
    }

    /// 開き直しの配り直し（running）より先に、終わりの event が届くことがある。
    #[test]
    fn finished_shell_does_not_come_back_to_life() {
        let c = chat(&[
            started("old", true),
            json!({"kind": "replay_start"}),
            shell("b1", "completed"),
            started("b1", true),
        ]);
        let all: Vec<_> = c.claude_live.background().collect();
        assert_eq!(all.len(), 1, "replay_start で前の一覧は消える");
        assert_eq!((all[0].is_running(), all[0].title()), (false, "job b1"));
    }

    #[test]
    fn finished_shells_are_bounded_and_running_ones_are_kept() {
        let mut c = chat(&[started("keep", true)]);
        for i in 0..MAX_FINISHED + 3 {
            c.fold_event(&started(&i.to_string(), true));
            c.fold_event(&shell(&i.to_string(), "completed"));
        }
        let ids: Vec<&str> = c
            .claude_live
            .shells
            .iter()
            .map(|t| t.task_id.as_str())
            .collect();
        assert_eq!(ids, ["keep", "3", "4", "5", "6", "7"]);
        let before = c.claude_live.shells.clone();
        c.fold_event(&started("fg", false));
        c.fold_event(&shell("fg", "completed"));
        assert_eq!(c.claude_live.shells, before, "前景の shell は枠を使わない");
        c.fold_event(&started("0", true));
        assert_eq!(
            c.claude_live.shells.len(),
            1 + MAX_FINISHED,
            "一覧から外した shell も生き返らない"
        );
        c.fold_event(&json!({"kind": "engine_exited", "message": "x"}));
        assert!(c.claude_live.shells.is_empty());
    }

    #[test]
    fn output_of_another_task_is_not_shown() {
        let out = |s: &str| {
            Ok(ShellOutput {
                output: s.into(),
                ..Default::default()
            })
        };
        let mut dock = ShellDockState::default();
        assert!(dock.view("a"));
        assert!(!dock.view("a"), "取得中は重ねない");
        assert!(dock.view("b"));
        dock.finish_view("a", out("A"));
        assert_eq!((dock.loading, &dock.output), (true, &None));
        dock.finish_view("b", out("B"));
        assert_eq!(dock.output, Some(out("B")));
        assert!(dock.view("b"));
        assert_eq!(dock.output, Some(out("B")), "更新中は前の出力を残す");
        dock.close_output();
        dock.finish_view("b", out("late"));
        assert_eq!(dock.output, None);
    }

    #[test]
    fn stop_is_sent_once_and_reports_a_failure() {
        let mut dock = ShellDockState::default();
        assert!(dock.begin_stop("a"));
        assert!(!dock.begin_stop("a"));
        dock.finish_stop("a", Err("眠っています".into()));
        assert_eq!(dock.stop_error.as_deref(), Some("眠っています"));
        assert!(dock.begin_stop("a"));
        assert_eq!(dock.stop_error, None);
    }
}
