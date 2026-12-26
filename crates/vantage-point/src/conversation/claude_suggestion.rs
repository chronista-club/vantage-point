//! Claude が turn の後に出す「次の発話の候補」（`--prompt-suggestions`）。
//!
//! 共有語彙（`ConversationEvent`）には無い Claude 固有の値なので、会話の event とは別の口で配る。
//! 契約は `docs/design/101-claude-live-settings.md` §11。

use std::sync::Arc;

use tokio::sync::watch;

use super::event::ConversationEvent;

/// `prompt_suggestion` 行の候補。別の行・空白だけの候補は `None`。
pub(crate) fn prompt_suggestion(line: &str) -> Option<String> {
    // 全行を二重に parse しないための前置き。
    if !line.contains("prompt_suggestion") {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    if v["type"] != "prompt_suggestion" {
        return None;
    }
    let text = v["suggestion"].as_str()?.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// 今出してよい候補。値は 1 つだけで、古い候補が後から配られることはない。
#[derive(Clone, Default)]
pub(crate) struct PromptSuggestions {
    offer: Arc<watch::Sender<Offer>>,
    delivery: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Debug, Default)]
pub(crate) struct Offer {
    /// 直前の turn が終わり、次の turn がまだ始まっていない。
    open: bool,
    /// engine を落とした。以後は何が届いても受けない。
    retired: bool,
    text: Option<String>,
}

impl PromptSuggestions {
    pub(crate) fn subscribe(&self) -> watch::Receiver<Offer> {
        self.offer.subscribe()
    }

    pub(crate) fn current(&self) -> Option<String> {
        self.offer.borrow().text.clone()
    }

    /// 配信の順番待ち。握っている間に [`Self::current`] を読んで配れば、最後に配る値が必ず最新になる。
    pub(crate) async fn delivery(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.delivery.lock().await
    }

    /// engine を落とした後に呼ぶ。読み手の task がまだ動いていても、もう候補を受けない。
    pub(crate) fn retire(&self) {
        self.offer.send_modify(|offer| {
            *offer = Offer {
                retired: true,
                ..Offer::default()
            }
        });
    }

    /// turn の外で届いた候補だけを受ける（送信と行き違った前の turn の候補を捨てる）。
    pub(crate) fn offer(&self, text: String) {
        self.offer.send_if_modified(|offer| {
            if offer.open {
                offer.text = Some(text);
            }
            offer.open
        });
    }

    /// 次の turn に入った。
    pub(crate) fn close(&self) {
        self.offer.send_if_modified(|offer| {
            offer.open = false;
            offer.text.take().is_some()
        });
    }

    /// 会話の event から turn の境界を読む。
    pub(crate) fn observe(&self, event: &ConversationEvent) {
        match event {
            ConversationEvent::TurnCompleted { .. } => {
                self.offer.send_if_modified(|offer| {
                    offer.open = !offer.retired;
                    offer.text.take().is_some()
                });
            }
            ConversationEvent::SessionInit { .. }
            | ConversationEvent::MessageChunk { .. }
            | ConversationEvent::ThoughtChunk { .. }
            | ConversationEvent::ToolCall { .. }
            | ConversationEvent::Question { .. }
            | ConversationEvent::PermissionRequest { .. }
            | ConversationEvent::Error { .. } => self.close(),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn completed() -> ConversationEvent {
        ConversationEvent::TurnCompleted {
            session_id: "s".into(),
            cost_usd: None,
            context_tokens: None,
            context_window: None,
        }
    }

    fn chunk() -> ConversationEvent {
        ConversationEvent::MessageChunk { text: "a".into() }
    }

    #[test]
    fn reads_only_nonblank_suggestion_lines() {
        let line = |s: &str| {
            serde_json::json!({"type": "prompt_suggestion", "suggestion": s, "uuid": "u", "session_id": "s"})
                .to_string()
        };
        assert_eq!(
            prompt_suggestion(&line(" run the tests\n")).as_deref(),
            Some("run the tests")
        );
        for other in [
            line(""),
            line(" \n\t"),
            r#"{"type":"prompt_suggestion"}"#.to_string(),
            r#"{"type":"prompt_suggestion","suggestion":1}"#.to_string(),
            r#"{"type":"assistant","suggestion":"x","text":"prompt_suggestion"}"#.to_string(),
            "prompt_suggestion".to_string(),
        ] {
            assert_eq!(prompt_suggestion(&other), None, "{other}");
        }
    }

    #[test]
    fn offers_only_between_turns() {
        let s = PromptSuggestions::default();
        s.offer("before any turn".into());
        assert_eq!(s.current(), None);
        s.observe(&completed());
        s.offer("next".into());
        assert_eq!(s.current().as_deref(), Some("next"));
        s.close();
        assert_eq!(s.current(), None);
        s.offer("late".into());
        assert_eq!(s.current(), None, "送信と行き違った候補は捨てる");
    }

    /// 背景の仕事の完了などで、CLI が自分から次の turn を始めることもある。
    #[test]
    fn a_turn_the_engine_starts_by_itself_withdraws_the_offer() {
        let s = PromptSuggestions::default();
        s.observe(&completed());
        s.offer("next".into());
        s.observe(&ConversationEvent::Notice {
            message: "n".into(),
        });
        assert!(s.current().is_some(), "turn の外の event では消えない");
        s.observe(&chunk());
        assert_eq!(s.current(), None);
        s.offer("late".into());
        assert_eq!(s.current(), None);
    }

    #[test]
    fn nothing_is_offered_after_the_engine_is_retired() {
        let s = PromptSuggestions::default();
        s.observe(&completed());
        s.offer("next".into());
        s.retire();
        assert_eq!(s.current(), None);
        s.observe(&completed());
        s.offer("late".into());
        assert_eq!(s.current(), None);
    }

    #[test]
    fn subscribers_wake_only_when_the_text_changes() {
        let s = PromptSuggestions::default();
        let mut rx = s.subscribe();
        s.observe(&completed());
        s.observe(&chunk());
        s.close();
        assert!(!rx.has_changed().unwrap());
        s.observe(&completed());
        s.offer("next".into());
        assert_eq!(rx.borrow_and_update().text.as_deref(), Some("next"));
        s.close();
        assert!(rx.has_changed().unwrap());
    }
}
