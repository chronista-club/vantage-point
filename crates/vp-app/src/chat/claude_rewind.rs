//! 発話を送る前の状態へファイルを戻す（Claude の `rewind_files`）。
//!
//! 先に下見（`dry_run`）で変わるファイルを見せ、利用者が「戻す」を押した時だけ実行する。会話は変わらない。

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use creo_ui_gpui::{
    CreoButton, CreoButtonSize, CreoButtonVariant, CreoIconName, CreoTheme, logical_px, to_rgba,
    tokens,
};
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div,
};
use serde::Deserialize;
use serde_json::json;

use super::model::{ChatItem, ChatState, head_line};
use super::view::{CHAT_CONTENT_PAD_X_PX, ChatPaneKey, bounded_block, fixed_slot, wrap_text_slot};
use crate::ui::VpShell;

/// daemon は 40 秒まで待つ。先に諦めて、戻ったかどうかを見失わない長さにする。
const REWIND_TIMEOUT: Duration = Duration::from_secs(45);
const LIST_MAX_H_PX: f32 = 160.0;

/// daemon の `RewindFilesResult`。
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
struct Outcome {
    can_rewind: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    files_changed: Vec<String>,
    #[serde(default)]
    insertions: u64,
    #[serde(default)]
    deletions: u64,
    #[serde(default)]
    skipped_links: u64,
}

impl Outcome {
    fn refusal(self) -> String {
        self.error
            .unwrap_or_else(|| "この発話にはファイルの控えがありません".to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    Previewing,
    Confirm {
        preview: Outcome,
        /// 「戻す」を押した後の下見が、見せていた内容と違ったので、もう一度確認している。
        changed: bool,
    },
    /// 「戻す」が押された。見せた内容のままかを、もう一度の下見で確かめている。
    Rechecking(Outcome),
    /// 実行中。`files` は下見で数えたファイル数（実行の応答には載らない）。
    Executing {
        files: usize,
    },
    /// 下見で終わった理由。閉じるだけ。
    Note(String),
    /// 実行の結果。利用者が閉じるか、次の下見を始めるまで残す。
    Result(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Request {
    /// 遅れて届いた、前の依頼への応答を見分ける。
    seq: u64,
    message_id: String,
    /// 対象の発話の先頭行。
    head: String,
    step: Step,
}

#[derive(Debug, Clone, Default)]
pub struct ClaudeRewind {
    request: Option<Request>,
    last_seq: u64,
}

impl ClaudeRewind {
    /// 利用者が閉じる。「戻す」を押した後のものは、結果を見せるまで残す。
    fn close(&mut self) {
        self.request
            .take_if(|r| !matches!(r.step, Step::Rechecking(_) | Step::Executing { .. }));
    }

    /// 「戻す」を押す前の下見を取り下げる。押した後のものは、見られないまま消えないよう残す。
    pub(super) fn withdraw(&mut self) {
        self.request.take_if(|r| {
            matches!(
                r.step,
                Step::Previewing | Step::Confirm { .. } | Step::Note(_)
            )
        });
    }

    /// 応答を待っている。
    fn is_busy(&self) -> bool {
        self.request.as_ref().is_some_and(|r| {
            matches!(
                r.step,
                Step::Previewing | Step::Rechecking(_) | Step::Executing { .. }
            )
        })
    }

    fn request_mut(&mut self, seq: u64) -> Option<&mut Request> {
        self.request.as_mut().filter(|r| r.seq == seq)
    }
}

impl ChatState {
    /// turn が始まっている。読み直しの間は、流れてくる過去の本文と今の応答を見分けられないので数えない
    /// （作業中の実行は daemon が断る）。
    fn turn_is_open(&self) -> bool {
        !self.replaying && !self.between_turns()
    }

    /// 会話の event を受けた後に、turn が始まっていれば下見を取り下げる。
    /// 読み直しは focus を移しただけでも起きるので、それだけでは取り下げない（実行の前に確かめ直す）。
    pub(super) fn review_rewind(&mut self) {
        if self.turn_is_open() {
            self.claude_rewind.withdraw();
        }
    }

    /// 下見を始める。返すのは、応答に添える番号。
    fn begin_rewind_preview(&mut self, message_id: &str) -> Option<u64> {
        if !self.between_turns() || self.claude_rewind.is_busy() {
            return None;
        }
        let head = self.items.iter().find_map(|item| match item {
            ChatItem::User {
                checkpoint: Some(id),
                text,
                ..
            } if id == message_id => Some(head_line(text, 60)),
            _ => None,
        })?;
        let rewind = &mut self.claude_rewind;
        rewind.last_seq += 1;
        rewind.request = Some(Request {
            seq: rewind.last_seq,
            message_id: message_id.to_string(),
            head,
            step: Step::Previewing,
        });
        Some(rewind.last_seq)
    }

    fn finish_rewind_preview(&mut self, seq: u64, result: Result<Outcome, String>) {
        let Some(request) = self.claude_rewind.request_mut(seq) else {
            return;
        };
        if request.step != Step::Previewing {
            return;
        }
        request.step = match result {
            Err(e) => Step::Note(format!("変更を確認できませんでした: {e}")),
            Ok(o) if !o.can_rewind => Step::Note(format!("戻せません: {}", o.refusal())),
            Ok(o) if o.files_changed.is_empty() => {
                Step::Note("戻す対象の変更はありません".to_string())
            }
            Ok(preview) => Step::Confirm {
                preview,
                changed: false,
            },
        };
    }

    /// 「戻す」が押された。確認を出していない・もう押された・応答中なら None。
    fn begin_rewind(&mut self) -> Option<(u64, String)> {
        if self.turn_is_open() {
            return None;
        }
        let request = self.claude_rewind.request.as_mut()?;
        let Step::Confirm { preview, .. } = &request.step else {
            return None;
        };
        request.step = Step::Rechecking(preview.clone());
        Some((request.seq, request.message_id.clone()))
    }

    /// 確かめ直した下見が、見せた内容と同じ時だけ実行に移す。true なら実行を送る。
    fn finish_recheck(&mut self, seq: u64, result: Result<Outcome, String>) -> bool {
        let turn_is_open = self.turn_is_open();
        let Some(request) = self.claude_rewind.request_mut(seq) else {
            return false;
        };
        let Step::Rechecking(shown) = &request.step else {
            return false;
        };
        request.step = match result {
            _ if turn_is_open => {
                Step::Result("Claude が作業を始めたため、戻していません".to_string())
            }
            Err(e) => Step::Result(format!("変更を確かめ直せなかったため、戻していません: {e}")),
            Ok(o) if o == *shown => Step::Executing {
                files: o.files_changed.len(),
            },
            Ok(o) if !o.can_rewind => Step::Result(format!("戻せません: {}", o.refusal())),
            Ok(o) if o.files_changed.is_empty() => {
                Step::Result("戻す対象の変更はもうありません".to_string())
            }
            Ok(preview) => Step::Confirm {
                preview,
                changed: true,
            },
        };
        matches!(request.step, Step::Executing { .. })
    }

    fn finish_rewind(&mut self, seq: u64, result: Result<Outcome, String>) {
        let Some(request) = self.claude_rewind.request_mut(seq) else {
            return;
        };
        let Step::Executing { files } = request.step else {
            return;
        };
        request.step = Step::Result(match result {
            Err(e) => {
                format!("戻せたか確認できませんでした。ファイルの状態を確かめてください: {e}")
            }
            Ok(o) if !o.can_rewind => format!("戻せませんでした: {}", o.refusal()),
            Ok(o) if o.skipped_links > 0 => format!(
                "ファイルを戻しました（対象 {files} 個。リンク {} 個は戻していません）",
                o.skipped_links
            ),
            Ok(_) => format!("{files} 個のファイルを戻しました"),
        });
    }
}

/// 描いていない session の下見を取り下げる。戻って来た時に、離れる前の確認を残さない。
pub(super) fn withdraw_hidden(
    chats: &mut HashMap<String, HashMap<u32, ChatState>>,
    rendered: &[ChatPaneKey],
) {
    for (lane, sessions) in chats {
        for (session, chat) in sessions {
            if !rendered.iter().any(|(l, s)| l == lane && s == session) {
                chat.claude_rewind.withdraw();
            }
        }
    }
}

/// 作業場所の中のファイルは相対パスで見せる。
fn shown_path<'a>(path: &'a str, cwd: &str) -> &'a str {
    if cwd.is_empty() {
        return path;
    }
    Path::new(path)
        .strip_prefix(cwd)
        .ok()
        .and_then(Path::to_str)
        .filter(|p| !p.is_empty())
        .unwrap_or(path)
}

impl VpShell {
    fn rewind_chat(&mut self, lane: &str, session: u32) -> Option<&mut ChatState> {
        self.ui.chat_models.get_mut(lane)?.get_mut(&session)
    }

    fn preview_rewind(
        &mut self,
        lane: &str,
        session: u32,
        message_id: &str,
        cx: &mut Context<Self>,
    ) {
        let key = (lane.to_string(), session);
        let Some(seq) = self
            .rewind_chat(lane, session)
            .and_then(|chat| chat.begin_rewind_preview(message_id))
        else {
            return;
        };
        self.request_rewind(
            &key.clone(),
            message_id,
            true,
            cx,
            move |shell, result, _| {
                if let Some(chat) = shell.rewind_chat(&key.0, key.1) {
                    chat.finish_rewind_preview(seq, result);
                }
            },
        );
    }

    fn execute_rewind(&mut self, lane: &str, session: u32, cx: &mut Context<Self>) {
        let key = (lane.to_string(), session);
        let Some((seq, id)) = self
            .rewind_chat(lane, session)
            .and_then(ChatState::begin_rewind)
        else {
            return;
        };
        self.request_rewind(
            &key.clone(),
            &id.clone(),
            true,
            cx,
            move |shell, result, cx| {
                let confirmed = shell
                    .rewind_chat(&key.0, key.1)
                    .is_some_and(|chat| chat.finish_recheck(seq, result));
                if !confirmed {
                    return;
                }
                shell.request_rewind(&key.clone(), &id, false, cx, move |shell, result, _| {
                    if let Some(chat) = shell.rewind_chat(&key.0, key.1) {
                        chat.finish_rewind(seq, result);
                    }
                });
            },
        );
    }

    fn request_rewind(
        &mut self,
        key: &ChatPaneKey,
        message_id: &str,
        dry_run: bool,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Self, Result<Outcome, String>, &mut Context<Self>) + 'static,
    ) {
        self.claude_request(
            key,
            "conversation_rewind_files",
            json!({ "user_message_id": message_id, "dry_run": dry_run }),
            REWIND_TIMEOUT,
            cx,
            move |shell, result, cx| {
                let result =
                    result.and_then(|v| serde_json::from_value(v).map_err(|e| e.to_string()));
                done(shell, result, cx);
            },
        );
        cx.notify();
    }
}

/// 発話の行に置く「ファイルを戻す」。戻せる発話でなければ None。
pub(crate) fn render_rewind_chip(
    shell: &VpShell,
    lane: &str,
    session: u32,
    chat: &ChatState,
    checkpoint: Option<&str>,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    let id = checkpoint.filter(|_| chat.between_turns())?;
    if shell.session_display_agent(lane, session) != "claude" {
        return None;
    }
    let busy = chat.claude_rewind.is_busy();
    let mut chip = crate::ui::workspace::render_ground_chip(
        SharedString::from(format!("claude-rewind-{lane}-{session}-{id}")),
        "ファイルを戻す",
        Some(CreoIconName::ArrowLeft),
        false,
        busy,
        theme,
    );
    if !busy {
        let (lane, id) = (lane.to_string(), id.to_string());
        chip = chip.on_click(cx.listener(move |shell, _, _, cx| {
            shell.preview_rewind(&lane, session, &id, cx);
        }));
    }
    Some(div().ml_auto().child(chip).into_any_element())
}

/// Composer の上に出す確認と結果。
pub(crate) fn render_claude_rewind(
    shell: &VpShell,
    lane: &str,
    session: u32,
    chat: &ChatState,
    cwd: &str,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    let request = chat.claude_rewind.request.as_ref()?;
    let theme = shell.creo_theme(cx);
    let line = |text: String, color| {
        wrap_text_slot(div())
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
            .text_color(to_rgba(color))
            .child(SharedString::from(text))
    };
    let mut card = bounded_block(div())
        .px(logical_px(CHAT_CONTENT_PAD_X_PX))
        .py(logical_px(tokens::SPACING_S))
        .border_t_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .bg(to_rgba(theme.surface_bg_subtle))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
        .child(line(
            format!("「{}」を送る前の状態へファイルを戻す", request.head),
            theme.text_primary,
        ));
    let mut buttons = div()
        .flex()
        .justify_end()
        .gap(logical_px(tokens::SPACING_XS));
    let button = |name: &str, label: &'static str, variant| {
        CreoButton::new(
            SharedString::from(format!("claude-rewind-{name}-{lane}-{session}")),
            label,
        )
        .variant(variant)
        .size(CreoButtonSize::S)
    };
    let close_lane = lane.to_string();
    let close = cx.listener(move |shell: &mut VpShell, _: &gpui::ClickEvent, _, cx| {
        if let Some(chat) = shell.rewind_chat(&close_lane, session) {
            chat.claude_rewind.close();
        }
        cx.notify();
    });
    match &request.step {
        Step::Previewing => {
            card = card.child(line("変更を確認しています…".into(), theme.text_secondary));
            buttons = buttons
                .child(fixed_slot(div()).child(
                    button("close", "キャンセル", CreoButtonVariant::Ghost).on_click(close),
                ));
        }
        Step::Rechecking(_) | Step::Executing { .. } => {
            card = card.child(line("ファイルを戻しています…".into(), theme.text_secondary));
        }
        Step::Note(text) | Step::Result(text) => {
            card = card.child(line(text.clone(), theme.text_secondary));
            buttons =
                buttons
                    .child(fixed_slot(div()).child(
                        button("close", "閉じる", CreoButtonVariant::Ghost).on_click(close),
                    ));
        }
        Step::Confirm { preview, changed } => {
            if *changed {
                card = card.child(line(
                    "確認している間に内容が変わりました。もう一度確かめてください。".into(),
                    theme.text_primary,
                ));
            }
            let mut files = div()
                .id(SharedString::from(format!(
                    "claude-rewind-files-{lane}-{session}"
                )))
                .w_full()
                .max_h(logical_px(LIST_MAX_H_PX))
                .overflow_y_scroll()
                .flex()
                .flex_col();
            for path in &preview.files_changed {
                files = files.child(line(shown_path(path, cwd).to_string(), theme.text_primary));
            }
            let run_lane = lane.to_string();
            card = card
                .child(line(
                    format!(
                        "{} 個のファイルが変わります（+{} / -{} 行）",
                        preview.files_changed.len(),
                        preview.insertions,
                        preview.deletions
                    ),
                    theme.text_secondary,
                ))
                .child(files)
                .child(line(
                    "この発話より後の変更は、自分で加えた編集も含めて失われます。\
                     シェルのコマンドが変えたファイルと、会話は元に戻りません。"
                        .into(),
                    theme.text_secondary,
                ));
            buttons =
                buttons
                    .child(fixed_slot(div()).child(
                        button("close", "キャンセル", CreoButtonVariant::Ghost).on_click(close),
                    ))
                    .child(fixed_slot(div()).child(
                        button("run", "戻す", CreoButtonVariant::Danger).on_click(cx.listener(
                            move |shell, _, _, cx| shell.execute_rewind(&run_lane, session, cx),
                        )),
                    ));
        }
    }
    Some(card.child(buttons).into_any_element())
}

#[cfg(test)]
mod tests {
    use super::super::view::sync_rendered_chats;
    use super::*;
    use serde_json::Value;

    const A: &str = "0b0f6a5e-6c1d-4f43-9f6e-2f1f1c0a9d11";
    const B: &str = "0b0f6a5e-6c1d-4f43-9f6e-2f1f1c0a9d12";

    fn replayed() -> ChatState {
        let mut st = ChatState::new();
        for ev in [
            json!({"kind": "replay_start"}),
            json!({"kind": "user_message", "text": "直して\n詳しく", "checkpoint": A}),
            json!({"kind": "message_chunk", "text": "はい"}),
            json!({"kind": "user_message", "text": "[Request interrupted by user]"}),
            json!({"kind": "replay_end", "in_flight": false}),
        ] {
            st.fold_event(&ev);
        }
        st
    }

    fn checkpoints(st: &ChatState) -> Vec<Option<&str>> {
        st.items
            .iter()
            .filter_map(|item| match item {
                ChatItem::User { checkpoint, .. } => Some(checkpoint.as_deref()),
                _ => None,
            })
            .collect()
    }

    fn step(st: &ChatState) -> Option<&Step> {
        st.claude_rewind.request.as_ref().map(|r| &r.step)
    }

    fn note(st: &ChatState) -> &str {
        match step(st) {
            Some(Step::Note(text) | Step::Result(text)) => text,
            other => panic!("結果が出ていない: {other:?}"),
        }
    }

    fn outcome(v: Value) -> Result<Outcome, String> {
        Ok(serde_json::from_value(v).unwrap())
    }

    fn two_files() -> Result<Outcome, String> {
        outcome(
            json!({"can_rewind": true, "files_changed": ["/w/a", "/w/b"],
            "insertions": 1, "deletions": 2, "skipped_links": 0}),
        )
    }

    /// 下見が済み、確認を出しているところ。
    fn confirming() -> (ChatState, u64) {
        let mut st = replayed();
        let seq = st.begin_rewind_preview(A).unwrap();
        assert_eq!(step(&st), Some(&Step::Previewing));
        assert_eq!(st.begin_rewind(), None, "下見を見せる前に実行しない");
        st.finish_rewind_preview(seq, two_files());
        assert!(matches!(
            step(&st),
            Some(Step::Confirm { changed: false, .. })
        ));
        (st, seq)
    }

    #[test]
    fn only_messages_with_a_checkpoint_can_be_chosen() {
        let mut st = replayed();
        assert_eq!(checkpoints(&st), [Some(A), None]);
        assert_eq!(st.begin_rewind_preview(B), None);
        assert!(st.begin_rewind_preview(A).is_some());
        assert_eq!(st.claude_rewind.request.as_ref().unwrap().head, "直して");
    }

    #[test]
    fn a_sent_message_becomes_a_target_when_it_starts_a_turn() {
        let mut st = ChatState::new();
        let queue = |queued: Value, turn_starts: Value| {
            json!({"kind": "claude_send_queue", "queued": queued, "withdrawn": [],
                "turn_starts": turn_starts})
        };
        st.begin_submission(A.into(), "a".into(), Vec::new(), false);
        st.fold_event(&json!({"kind": "submit_result", "request_id": A}));
        assert_eq!(checkpoints(&st), [None]);
        st.fold_event(&queue(json!([]), json!([A])));
        assert_eq!(checkpoints(&st), [Some(A)]);
        st.fold_event(&json!({"kind": "message_chunk", "text": "…"}));
        // 途中に入った発話は、会話に戻っても対象にならない。
        st.begin_submission(B.into(), "b".into(), Vec::new(), false);
        st.fold_event(&json!({"kind": "submit_result", "request_id": B}));
        st.fold_event(&queue(json!([{"id": B, "text": "b"}]), json!([A])));
        st.fold_event(&queue(json!([]), json!([A])));
        assert_eq!(checkpoints(&st), [Some(A), None]);
        // 待ってから次の turn を始めた発話は、会話に戻るのと同時に対象になる。
        st.fold_event(&queue(json!([{"id": B, "text": "b"}]), json!([A])));
        st.fold_event(&queue(json!([]), json!([A, B])));
        assert_eq!(checkpoints(&st), [Some(A), Some(B)]);
    }

    #[test]
    fn files_are_rewound_once_and_only_after_confirmation() {
        let (mut st, seq) = confirming();
        assert_eq!(st.begin_rewind(), Some((seq, A.to_string())));
        assert_eq!(st.begin_rewind(), None, "二度押し");
        st.claude_rewind.close();
        st.claude_rewind.withdraw();
        assert!(matches!(step(&st), Some(Step::Rechecking(_))));
        assert!(st.finish_recheck(seq, two_files()));
        assert!(!st.finish_recheck(seq, two_files()), "実行は 1 回だけ送る");
        assert_eq!(st.begin_rewind_preview(A), None, "実行中は次を始めない");
        st.claude_rewind.close();
        assert_eq!(step(&st), Some(&Step::Executing { files: 2 }));
        st.finish_rewind_preview(seq, two_files());
        assert_eq!(step(&st), Some(&Step::Executing { files: 2 }));
        st.finish_rewind(
            seq,
            outcome(json!({"can_rewind": true, "skipped_links": 0})),
        );
        assert_eq!(note(&st), "2 個のファイルを戻しました");
        assert_eq!(st.begin_rewind(), None);
        st.claude_rewind.close();
        assert_eq!(step(&st), None);
    }

    #[test]
    fn a_preview_with_nothing_to_rewind_only_explains() {
        for (result, expected) in [
            (
                outcome(json!({"can_rewind": true, "files_changed": []})),
                "戻す対象の変更はありません",
            ),
            (
                outcome(json!({"can_rewind": false, "error": "No file checkpoint"})),
                "戻せません: No file checkpoint",
            ),
            (
                outcome(json!({"can_rewind": false})),
                "戻せません: この発話にはファイルの控えがありません",
            ),
            (Err("timeout".into()), "変更を確認できませんでした: timeout"),
        ] {
            let mut st = replayed();
            let seq = st.begin_rewind_preview(A).unwrap();
            st.finish_rewind_preview(seq, result);
            assert_eq!(note(&st), expected);
            assert_eq!(st.begin_rewind(), None);
            assert!(st.begin_rewind_preview(A).is_some(), "もう一度確かめられる");
        }
    }

    #[test]
    fn the_result_of_the_execution_is_reported() {
        for (result, expected) in [
            (
                outcome(json!({"can_rewind": true, "skipped_links": 1})),
                "リンク 1 個は戻していません",
            ),
            (
                outcome(json!({"can_rewind": false, "error": "busy"})),
                "戻せませんでした: busy",
            ),
            (Err("timeout".into()), "戻せたか確認できませんでした"),
        ] {
            let (mut st, seq) = confirming();
            st.begin_rewind().unwrap();
            assert!(st.finish_recheck(seq, two_files()));
            st.finish_rewind(seq, result);
            assert!(note(&st).contains(expected), "{}", note(&st));
        }
    }

    #[test]
    fn a_new_turn_withdraws_the_confirmation_and_the_buttons() {
        let send = |st: &mut ChatState| {
            assert!(st.begin_submission(B.into(), "b".into(), Vec::new(), false));
        };
        let chunk =
            |st: &mut ChatState| st.fold_event(&json!({"kind": "message_chunk", "text": "…"}));
        let ask = |st: &mut ChatState| {
            st.fold_event(&json!({"kind": "permission_request", "request_id": "p",
                "tool_name": "Bash", "input": {}}));
        };
        let starts: [&dyn Fn(&mut ChatState); 3] = [&send, &chunk, &ask];
        for start in starts {
            let (mut st, _) = confirming();
            start(&mut st);
            assert_eq!(step(&st), None);
            assert!(!st.between_turns());
            assert_eq!(st.begin_rewind_preview(A), None);

            // 実行中に turn が始まっても、結果は伝える。
            let (mut st, seq) = confirming();
            st.begin_rewind().unwrap();
            assert!(st.finish_recheck(seq, two_files()));
            start(&mut st);
            st.finish_rewind(seq, outcome(json!({"can_rewind": true})));
            // 自動では閉じない。見る前に消えると、戻ったかどうかが分からなくなる。
            chunk(&mut st);
            reread(&mut st, &[A, B], false);
            st.claude_rewind.withdraw();
            assert_eq!(note(&st), "2 個のファイルを戻しました");
            st.claude_rewind.close();
            assert_eq!(step(&st), None);
        }
    }

    fn reread(st: &mut ChatState, ids: &[&str], in_flight: bool) {
        st.fold_event(&json!({"kind": "replay_start"}));
        for id in ids {
            st.fold_event(&json!({"kind": "user_message", "text": "t", "checkpoint": id}));
            st.fold_event(&json!({"kind": "message_chunk", "text": "はい"}));
        }
        st.fold_event(&json!({"kind": "replay_end", "in_flight": in_flight}));
    }

    /// 分割表示では、押した pane に focus が移るだけで会話が読み直される。
    #[test]
    fn rereading_the_same_conversation_keeps_the_confirmation() {
        let mut st = replayed();
        let seq = st.begin_rewind_preview(A).unwrap();
        reread(&mut st, &[A], false);
        st.finish_rewind_preview(seq, two_files());
        reread(&mut st, &[A], false);
        assert!(matches!(
            step(&st),
            Some(Step::Confirm { changed: false, .. })
        ));
        assert!(st.begin_rewind().is_some());

        let (mut st, _) = confirming();
        reread(&mut st, &[A], true);
        assert_eq!(step(&st), None, "読み直したら応答中だった");
    }

    /// 分割表示で「戻す」を押すと、focus の移動による読み直しと、確かめ直しが同時に走る。
    #[test]
    fn rereading_is_not_mistaken_for_claude_working() {
        let past = |st: &mut ChatState| {
            st.fold_event(&json!({"kind": "replay_start"}));
            st.fold_event(&json!({"kind": "message_chunk", "text": "過去の本文"}));
        };
        let (mut st, seq) = confirming();
        past(&mut st);
        assert!(st.begin_rewind().is_some(), "押したのに反応しない");
        assert!(st.finish_recheck(seq, two_files()));

        let (mut st, seq) = confirming();
        st.begin_rewind().unwrap();
        past(&mut st);
        assert!(st.finish_recheck(seq, two_files()));
        st.fold_event(&json!({"kind": "replay_end", "in_flight": false}));
        st.finish_rewind(seq, outcome(json!({"can_rewind": true})));
        assert_eq!(note(&st), "2 個のファイルを戻しました");
    }

    /// 切れていた間の turn・別の client・利用者の編集など、下見が古くなる道筋は知り尽くせない。
    #[test]
    fn nothing_is_executed_unless_the_files_are_still_as_shown() {
        let other = |files: Value| {
            outcome(json!({"can_rewind": true, "files_changed": files,
                "insertions": 9, "deletions": 2}))
        };
        let (mut st, seq) = confirming();
        st.begin_rewind().unwrap();
        assert!(!st.finish_recheck(seq, other(json!(["/w/a", "/w/b"]))));
        assert!(
            matches!(step(&st), Some(Step::Confirm { changed: true, preview })
            if preview.insertions == 9)
        );
        st.begin_rewind().unwrap();
        assert!(st.finish_recheck(seq, other(json!(["/w/a", "/w/b"]))));

        for (result, expected) in [
            (other(json!([])), "もうありません"),
            (
                outcome(json!({"can_rewind": false, "error": "gone"})),
                "gone",
            ),
            (Err("timeout".into()), "戻していません: timeout"),
        ] {
            let (mut st, seq) = confirming();
            st.begin_rewind().unwrap();
            assert!(!st.finish_recheck(seq, result));
            assert!(note(&st).contains(expected), "{}", note(&st));
        }

        let (mut st, seq) = confirming();
        st.begin_rewind().unwrap();
        st.fold_event(&json!({"kind": "message_chunk", "text": "…"}));
        assert!(!st.finish_recheck(seq, two_files()));
        assert!(note(&st).contains("戻していません"));
    }

    #[test]
    fn only_the_panes_on_screen_keep_their_confirmation() {
        let running = {
            let (mut st, _) = confirming();
            st.begin_rewind().unwrap();
            st
        };
        let mut chats: HashMap<String, HashMap<u32, ChatState>> = HashMap::from([
            (
                "r/lane/a".to_string(),
                HashMap::from([(1, confirming().0), (2, confirming().0), (3, running)]),
            ),
            ("r/lane/b".to_string(), HashMap::from([(1, confirming().0)])),
        ]);
        let mut scrolls = Default::default();
        sync_rendered_chats(&mut scrolls, &mut chats, &[("r/lane/a".to_string(), 1)]);
        assert!(step(&chats["r/lane/a"][&1]).is_some());
        assert!(step(&chats["r/lane/a"][&2]).is_none());
        assert!(
            step(&chats["r/lane/a"][&3]).is_some(),
            "押した後の結果は残す"
        );
        assert!(step(&chats["r/lane/b"][&1]).is_none());
        // chat を 1 つも描かない画面（Bokka など）。
        sync_rendered_chats(&mut scrolls, &mut chats, &[]);
        assert!(step(&chats["r/lane/a"][&1]).is_none());
        assert!(step(&chats["r/lane/a"][&3]).is_some());
    }

    /// 答えた直後は、次の出力が届くまで応答中に見えない。
    #[test]
    fn an_answered_prompt_does_not_end_the_turn() {
        for expired_elsewhere in [false, true] {
            let mut st = replayed();
            st.fold_event(&json!({"kind": "permission_request", "request_id": "p",
                "tool_name": "Bash", "input": {}}));
            if expired_elsewhere {
                st.fold_event(&json!({"kind": "permission_cancelled", "request_id": "p"}));
            } else {
                st.mark_prompt_answered("p", None, None);
            }
            assert!(!st.is_streaming && !st.has_unanswered_prompt());
            assert_eq!(st.begin_rewind_preview(A), None);
            st.fold_event(&json!({"kind": "turn_completed"}));
            assert!(st.begin_rewind_preview(A).is_some());
        }
    }

    #[test]
    fn a_late_answer_to_a_closed_preview_is_ignored() {
        let mut st = replayed();
        let old = st.begin_rewind_preview(A).unwrap();
        st.claude_rewind.close();
        st.finish_rewind_preview(old, two_files());
        assert_eq!(step(&st), None);
        let new = st.begin_rewind_preview(A).unwrap();
        assert_ne!(old, new);
        st.finish_rewind_preview(old, two_files());
        assert_eq!(step(&st), Some(&Step::Previewing));
    }

    #[test]
    fn paths_inside_the_workspace_are_shown_relative() {
        assert_eq!(shown_path("/w/src/a.rs", "/w"), "src/a.rs");
        for (path, cwd) in [("/work/a.rs", "/w"), ("/w/a.rs", ""), ("/w", "/w")] {
            assert_eq!(shown_path(path, cwd), path);
        }
    }
}
