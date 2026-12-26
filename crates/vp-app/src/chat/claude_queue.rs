//! 応答中に「今すぐ送信」した発話のうち、Claude の中でまだ順番を待っているもの。
//!
//! 待っている間は会話から外して Composer の上に出し、渡った時に会話の末尾へ戻す。GUI 側の待ち
//! （「応答後に送信」）は [`ChatState::pending_followups`] で、こちらとは別に動く。

use creo_ui_gpui::{
    CreoButton, CreoButtonSize, CreoButtonVariant, CreoPill, CreoPillSize, CreoPillVariant,
    logical_px, to_rgba, tokens,
};
use gpui::{
    AnyElement, Context, Focusable, IntoElement, ParentElement, SharedString, Styled, Window, div,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::claude_control::QUERY_TIMEOUT;
use super::model::{AttachedImage, ChatItem, ChatState, WireImage, head_line};
use super::view::{CHAT_CONTENT_PAD_X_PX, bounded_block, fixed_slot, wrap_text_slot};
use crate::ui::VpShell;

/// daemon の `QueuedMessage`。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct QueuedMessage {
    id: String,
    text: String,
    #[serde(default)]
    image_count: usize,
}

#[derive(Debug, Deserialize)]
struct Snapshot {
    queued: Vec<QueuedMessage>,
    #[serde(default)]
    withdrawn: Vec<String>,
}

#[derive(Debug, Clone)]
struct Waiting {
    message: QueuedMessage,
    /// この GUI で送った時の吹き出し。開き直した後や、別の client が送った発話には無い。
    bubble: Option<ChatItem>,
    cancelling: bool,
}

/// 入力欄へ戻す発話。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Draft {
    text: String,
    images: Vec<WireImage>,
}

#[derive(Debug, Clone, Default)]
pub struct ClaudeQueue {
    waiting: Vec<Waiting>,
    /// 応答中に送った添付の中身。吹き出しは送信の受付で中身を手放すので、入力欄へ戻す時のために持つ。
    images: Vec<(String, Vec<WireImage>)>,
    error: Option<String>,
}

impl ClaudeQueue {
    pub(super) fn remember_images(&mut self, id: &str, images: &[WireImage]) {
        self.images.push((id.to_string(), images.to_vec()));
    }

    pub(super) fn forget_images(&mut self, id: &str) {
        self.images.retain(|(known, _)| known != id);
    }

    /// turn が終わった。待っていない発話は、もう入力欄へ戻らない。
    pub(super) fn turn_ended(&mut self) {
        let waiting = &self.waiting;
        self.images
            .retain(|(id, _)| waiting.iter().any(|w| w.message.id == *id));
        self.error = None;
    }

    /// 会話が読み直される。待っている発話は、その後に daemon が配り直す。
    pub(super) fn reset(&mut self) {
        self.waiting.clear();
        self.error = None;
    }

    pub(super) fn clear_error(&mut self) {
        self.error = None;
    }

    fn find(&mut self, id: &str) -> Option<&mut Waiting> {
        self.waiting.iter_mut().find(|w| w.message.id == id)
    }

    /// 入力欄へ戻せる形。添付の中身が手元に無ければ None（本文だけ戻して添付を黙って落とさない）。
    fn draft(&self, id: &str) -> Option<Draft> {
        let message = &self.waiting.iter().find(|w| w.message.id == id)?.message;
        let images = self
            .images
            .iter()
            .find(|(known, _)| known == id)
            .map(|(_, images)| images.clone())
            .unwrap_or_default();
        (images.len() == message.image_count).then(|| Draft {
            text: message.text.clone(),
            images,
        })
    }
}

impl ChatState {
    /// daemon の一覧に合わせる。同じ一覧が何度届いてもよい。
    pub(super) fn fold_claude_queue(&mut self, ev: &Value) {
        let Ok(snapshot) = serde_json::from_value::<Snapshot>(ev.clone()) else {
            return;
        };
        for id in &snapshot.withdrawn {
            self.withdraw_queued(id);
        }
        let mut before = std::mem::take(&mut self.claude_queue.waiting);
        let mut after = Vec::with_capacity(snapshot.queued.len());
        for message in snapshot.queued {
            let known = before.iter().position(|w| w.message.id == message.id);
            after.push(match known {
                Some(at) => before.remove(at),
                None => Waiting {
                    bubble: self.take_user_item(&message.id),
                    message,
                    cancelling: false,
                },
            });
        }
        for landed in before {
            self.claude_queue.forget_images(&landed.message.id);
            self.push_user_item(landed.bubble.unwrap_or_else(|| ChatItem::User {
                id: 0,
                text: landed.message.text,
                submission_id: None,
                client_id: Some(landed.message.id),
                image_count: landed.message.image_count,
                images: Vec::new(),
                thumbnails: Vec::new(),
            }));
        }
        self.claude_queue.waiting = after;
    }

    /// 取り消された発話を消す。
    fn withdraw_queued(&mut self, id: &str) {
        self.claude_queue.waiting.retain(|w| w.message.id != id);
        self.claude_queue.forget_images(id);
        self.take_user_item(id);
        self.forget_thumbnails(id);
    }

    /// 取り消しを始める。もう待っていない・頼み済みなら false。
    fn begin_cancel_queued(&mut self, id: &str) -> bool {
        self.claude_queue.error = None;
        match self.claude_queue.find(id) {
            Some(waiting) if !waiting.cancelling => {
                waiting.cancelling = true;
                true
            }
            _ => false,
        }
    }

    /// 取り消しの結果を受ける。取り消せたら true。
    fn finish_cancel_queued(&mut self, id: &str, cancelled: Result<bool, String>) -> bool {
        let error = match cancelled {
            Ok(true) => {
                self.withdraw_queued(id);
                return true;
            }
            Ok(false) => "もう Claude に渡っているため、取り消せませんでした".to_string(),
            Err(e) => format!("取り消しの結果を確認できませんでした: {e}"),
        };
        if let Some(waiting) = self.claude_queue.find(id) {
            waiting.cancelling = false;
        }
        self.claude_queue.error = Some(error);
        false
    }
}

/// 戻す本文。取り消しを待つ間に書き始めた文は消さずに後ろへ残す。
fn restored_text(text: String, typed: &str) -> String {
    if typed.trim().is_empty() {
        text
    } else {
        format!("{text}\n{typed}")
    }
}

impl VpShell {
    fn claude_queue_chat(&mut self, lane: &str, session: u32) -> Option<&mut ChatState> {
        self.ui.chat_models.get_mut(lane)?.get_mut(&session)
    }

    /// 待っている発話を取り消す。`edit` なら、取り消せた時だけ入力欄へ戻す。
    fn cancel_queued(
        &mut self,
        lane: &str,
        session: u32,
        id: &str,
        edit: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(chat) = self.claude_queue_chat(lane, session) else {
            return;
        };
        let draft = if edit {
            chat.claude_queue.draft(id)
        } else {
            None
        };
        if (edit && draft.is_none()) || !chat.begin_cancel_queued(id) {
            return;
        }
        let (lane, id) = (lane.to_string(), id.to_string());
        let request = self.claude_rpc(
            &(lane.clone(), session),
            "conversation_cancel_queued",
            json!({ "message_id": id }),
            QUERY_TIMEOUT,
        );
        cx.spawn_in(window, async move |this, cx| {
            let result = request.await.and_then(|v| {
                v["cancelled"]
                    .as_bool()
                    .ok_or_else(|| "応答に結果がありません".to_string())
            });
            let _ = this.update_in(cx, |shell, window, cx| {
                let cancelled = shell
                    .claude_queue_chat(&lane, session)
                    .is_some_and(|chat| chat.finish_cancel_queued(&id, result));
                if cancelled && let Some(draft) = draft {
                    shell.restore_queued(&lane, session, draft, window, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn restore_queued(
        &mut self,
        lane: &str,
        session: u32,
        draft: Draft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self.chat_input_for(lane, session, cx);
        input.update(cx, |input, cx| {
            let text = restored_text(draft.text, input.text());
            input.set_text(text, window, cx);
        });
        let caps = self.session_attach_caps(lane, session);
        let images = draft
            .images
            .into_iter()
            .zip(self.chat_ui.next_image_id..)
            .map(|(img, id)| AttachedImage::from_wire_image(id, format!("image-{id}"), img));
        let error = self.chat_ui.add_attachments(lane, session, &caps, images);
        self.chat_ui.set_attachment_error(lane, session, error);
        let focus = input.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
    }
}

pub(crate) fn render_claude_queue(
    shell: &VpShell,
    lane: &str,
    session: u32,
    chat: &ChatState,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    let queue = &chat.claude_queue;
    if queue.waiting.is_empty() && queue.error.is_none() {
        return None;
    }
    let theme = shell.creo_theme(cx);
    let draft_empty = shell.chat_draft_is_empty(lane, session, cx);
    let small = |text: SharedString, color| {
        wrap_text_slot(div())
            .overflow_x_hidden()
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
            .text_color(to_rgba(color))
            .child(text)
    };
    let mut dock = bounded_block(div())
        .px(logical_px(CHAT_CONTENT_PAD_X_PX))
        .py(logical_px(tokens::SPACING_XS))
        .border_t_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_col()
        .gap(logical_px(4.0));
    if !queue.waiting.is_empty() {
        let label = format!("作業の区切りで Claude に渡す · {}件", queue.waiting.len());
        dock = dock.child(
            div().flex().child(
                fixed_slot(div()).child(
                    CreoPill::new(SharedString::from(label))
                        .variant(CreoPillVariant::Info)
                        .size(CreoPillSize::S),
                ),
            ),
        );
    }
    for waiting in &queue.waiting {
        let message = &waiting.message;
        let mut row = bounded_block(div())
            .flex()
            .items_center()
            .gap(logical_px(tokens::SPACING_XS))
            .child(small(
                head_line(&message.text, 100).into(),
                theme.text_primary,
            ));
        if message.image_count > 0 {
            row = row.child(
                fixed_slot(div()).child(
                    CreoPill::new(SharedString::from(format!("画像 {}", message.image_count)))
                        .variant(CreoPillVariant::Info)
                        .size(CreoPillSize::S),
                ),
            );
        }
        for (name, label, edit, disabled) in [
            (
                "edit",
                "編集",
                true,
                !draft_empty || queue.draft(&message.id).is_none(),
            ),
            ("cancel", "取り消す", false, false),
        ] {
            let (lane, id) = (lane.to_string(), message.id.clone());
            row = row.child(
                fixed_slot(div()).child(
                    CreoButton::new(
                        SharedString::from(format!("claude-queue-{name}-{session}-{id}")),
                        label,
                    )
                    .variant(CreoButtonVariant::Ghost)
                    .size(CreoButtonSize::S)
                    .disabled(disabled || waiting.cancelling)
                    .on_click(cx.listener(move |shell, _, window, cx| {
                        shell.cancel_queued(&lane, session, &id, edit, window, cx);
                    })),
                ),
            );
        }
        dock = dock.child(row);
    }
    if let Some(error) = &queue.error {
        dock = dock.child(small(error.clone().into(), theme.text_secondary));
    }
    Some(dock.into_any_element())
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "0b0f6a5e-6c1d-4f43-9f6e-2f1f1c0a9d11";
    const B: &str = "0b0f6a5e-6c1d-4f43-9f6e-2f1f1c0a9d12";

    fn image() -> WireImage {
        WireImage {
            media_type: "image/png".into(),
            data: "AAAA".into(),
            path: None,
        }
    }

    fn streaming() -> ChatState {
        let mut st = ChatState::new();
        st.fold_event(&json!({"kind": "message_chunk", "text": "working"}));
        assert!(st.is_streaming);
        st
    }

    fn send(st: &mut ChatState, id: &str, images: Vec<WireImage>) {
        assert!(st.begin_submission(id.into(), format!("text {id}"), images, false));
        st.fold_event(&json!({"kind": "submit_result", "request_id": id}));
    }

    fn snapshot(st: &mut ChatState, queued: &[(&str, usize)], withdrawn: &[&str]) {
        let queued: Vec<Value> = queued
            .iter()
            .map(|(id, n)| json!({"id": id, "text": format!("text {id}"), "image_count": n}))
            .collect();
        st.fold_event(
            &json!({"kind": "claude_send_queue", "queued": queued, "withdrawn": withdrawn}),
        );
    }

    fn bubbles(st: &ChatState) -> Vec<&str> {
        st.items
            .iter()
            .filter_map(|item| match item {
                ChatItem::User { client_id, .. } => client_id.as_deref(),
                _ => None,
            })
            .collect()
    }

    fn waiting(st: &ChatState) -> Vec<&str> {
        let queue = &st.claude_queue.waiting;
        queue.iter().map(|w| w.message.id.as_str()).collect()
    }

    #[test]
    fn a_waiting_message_leaves_the_timeline_and_lands_after_the_work_done_meanwhile() {
        let mut st = streaming();
        send(&mut st, A, Vec::new());
        snapshot(&mut st, &[(A, 0)], &[]);
        assert_eq!((waiting(&st), bubbles(&st)), (vec![A], vec![]));
        st.fold_event(&json!({"kind": "message_chunk", "text": " more"}));
        snapshot(&mut st, &[(A, 0)], &[]);
        snapshot(&mut st, &[], &[]);
        assert_eq!((waiting(&st), bubbles(&st)), (vec![], vec![A]));
        assert!(matches!(st.items.last(), Some(ChatItem::User { .. })));
        assert!(
            matches!(&st.items[0], ChatItem::Assistant { text, .. } if text == "working more"),
            "待っている間の本文を分断しない"
        );
        snapshot(&mut st, &[], &[]);
        assert_eq!(bubbles(&st), [A], "同じ一覧で増えない");
    }

    /// 待っている状態が配信でまとめられ、一覧に一度も現れないこともある。
    #[test]
    fn a_withdrawn_message_disappears_even_if_it_was_never_listed() {
        for listed in [true, false] {
            let mut st = streaming();
            send(&mut st, A, Vec::new());
            send(&mut st, B, Vec::new());
            if listed {
                snapshot(&mut st, &[(A, 0), (B, 0)], &[]);
            }
            snapshot(&mut st, &[(B, 0)], &[A]);
            assert_eq!((waiting(&st), bubbles(&st)), (vec![B], vec![]));
            snapshot(&mut st, &[], &[A]);
            assert_eq!(bubbles(&st), [B]);
        }
    }

    /// 開き直した GUI は吹き出しを持たない。
    #[test]
    fn a_message_without_a_bubble_lands_from_the_daemon_text() {
        let mut st = streaming();
        send(&mut st, A, vec![image()]);
        snapshot(&mut st, &[(A, 1)], &[]);
        st.fold_event(&json!({"kind": "replay_start"}));
        assert!(waiting(&st).is_empty());
        st.fold_event(&json!({"kind": "replay_end", "in_flight": true}));
        snapshot(&mut st, &[(A, 1)], &[]);
        assert_eq!(st.claude_queue.draft(A).unwrap().images, [image()]);
        snapshot(&mut st, &[], &[]);
        assert!(
            matches!(&st.items[..], [ChatItem::User { text, image_count: 1, .. }] if *text == format!("text {A}"))
        );
    }

    #[test]
    fn cancelling_removes_the_message_only_when_the_cli_agrees() {
        for (result, cancelled) in [
            (Ok(true), true),
            (Ok(false), false),
            (Err("timeout".to_string()), false),
        ] {
            let mut st = streaming();
            send(&mut st, A, Vec::new());
            snapshot(&mut st, &[(A, 0)], &[]);
            assert!(st.begin_cancel_queued(A));
            assert!(!st.begin_cancel_queued(A), "二度は頼まない");
            assert_eq!(st.finish_cancel_queued(A, result), cancelled);
            assert_eq!(waiting(&st).is_empty(), cancelled);
            assert_eq!(st.claude_queue.error.is_none(), cancelled);
            snapshot(&mut st, &[], if cancelled { &[A] } else { &[] });
            assert_eq!(bubbles(&st).is_empty(), cancelled);
            assert!(!st.begin_cancel_queued(A));
        }
    }

    #[test]
    fn attachments_come_back_only_when_their_bytes_are_still_here() {
        let mut st = streaming();
        send(&mut st, A, vec![image()]);
        snapshot(&mut st, &[(A, 1), (B, 1)], &[]);
        let draft = st.claude_queue.draft(A).unwrap();
        assert_eq!(draft.images, [image()]);
        assert_eq!(draft.text, format!("text {A}"));
        assert_eq!(st.claude_queue.draft(B), None, "別の client が送った添付");
        snapshot(&mut st, &[(B, 1)], &[]);
        assert!(st.claude_queue.images.is_empty(), "渡った添付は手放す");
    }

    #[test]
    fn attachment_bytes_are_kept_only_while_the_message_may_come_back() {
        let mut idle = ChatState::new();
        send(&mut idle, A, vec![image()]);
        assert!(
            idle.claude_queue.images.is_empty(),
            "応答中でなければ待たない"
        );

        let mut other_engine = streaming();
        send(&mut other_engine, "gpui-req-1", vec![image()]);
        assert!(other_engine.claude_queue.images.is_empty());

        let mut st = streaming();
        send(&mut st, A, vec![image()]);
        send(&mut st, B, vec![image()]);
        snapshot(&mut st, &[(B, 1)], &[]);
        st.fold_event(&json!({"kind": "turn_completed"}));
        assert!(st.claude_queue.draft(B).is_some());
        assert_eq!(st.claude_queue.images.len(), 1);

        let mut failed = streaming();
        failed.begin_submission(A.into(), "t".into(), vec![image()], false);
        failed.fold_event(&json!({"kind": "submit_result", "request_id": A, "error": "no"}));
        assert!(failed.claude_queue.images.is_empty());
    }

    #[test]
    fn restoring_keeps_what_was_typed_meanwhile() {
        assert_eq!(restored_text("a".into(), " "), "a");
        assert_eq!(restored_text("a".into(), "b"), "a\nb");
    }
}
