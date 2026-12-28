//! Claude の CLI の中で順番を待っている発話（`--replay-user-messages` の `command_lifecycle`）。
//!
//! 共有語彙（`ConversationEvent`）には無い Claude 固有の値なので、会話の event とは別の口で配る。
//! 契約は `docs/design/101-claude-live-settings.md` §12。

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::watch;

/// 順番を待っている発話。`id` は CLI へ渡した発話の `uuid`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedMessage {
    pub id: String,
    pub text: String,
    #[serde(default)]
    pub image_count: usize,
}

/// client に配る今の状態。いつ何度配り直してもよい。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct QueueSnapshot {
    pub queued: Vec<QueuedMessage>,
    /// Claude に渡らずに取り消された発話。
    pub withdrawn: Vec<String>,
    /// turn を始めた発話。ファイルを戻せるのはこれだけ（`rewind_files`）。
    pub turn_starts: Vec<String>,
}

/// stdout の 1 行が伝える、発話の行方。
#[derive(Debug, PartialEq, Eq)]
enum Progress {
    Queued(String),
    Cancelled(String),
    /// エコーより先に届けば、その発話で turn が始まった。後なら、turn の途中に入ったか、次の発話とまとめられた。
    Started(String),
    /// Claude に渡った、または待ち行列から消えた。
    Left(String),
}

/// 発話の行方を伝える行。`None` は別の行。
fn progress(line: &str) -> Option<Progress> {
    // 全行を二重に parse しないための前置き。
    if !line.contains("command_lifecycle") && !line.contains("isReplay") {
        return None;
    }
    let v: Value = serde_json::from_str(line.trim()).ok()?;
    let id = |key: &str| v[key].as_str().unwrap_or_default().to_string();
    match v["type"].as_str()? {
        "command_lifecycle" => Some(match v["state"].as_str() {
            Some("queued") => Progress::Queued(id("command_uuid")),
            Some("cancelled") => Progress::Cancelled(id("command_uuid")),
            Some("started") => Progress::Started(id("command_uuid")),
            _ => Progress::Left(id("command_uuid")),
        }),
        "user" if v["isReplay"] == true => Some(Progress::Left(id("uuid"))),
        _ => None,
    }
}

#[derive(Debug)]
struct Entry {
    message: QueuedMessage,
    /// CLI が「待っている」と答えた。答えるまでは見せない。
    waiting: bool,
}

#[derive(Debug, Default)]
pub(crate) struct State {
    /// 送った発話のうち、まだ Claude に渡っていないもの（送った順）。
    entries: Vec<Entry>,
    /// engine が終わるまで捨てない: 欠けた id を、client は Claude に渡ったと読む。
    withdrawn: Vec<String>,
    /// 同じく捨てない: 配信はまとめられるので、途中の一覧は client に届かないことがある。
    turn_starts: Vec<String>,
}

impl State {
    /// 見える状態が変わったら true。
    fn apply(&mut self, progress: &Progress) -> bool {
        let (Progress::Queued(id)
        | Progress::Cancelled(id)
        | Progress::Started(id)
        | Progress::Left(id)) = progress;
        let Some(at) = self.entries.iter().position(|e| e.message.id == *id) else {
            // 渡った後の `cancelled` は、実行中の turn の中断。発話は会話に残っている。
            // エコーの後の `started` は、turn の始まりではない。
            return false;
        };
        match progress {
            Progress::Queued(_) => !std::mem::replace(&mut self.entries[at].waiting, true),
            Progress::Cancelled(_) => {
                self.entries.remove(at);
                self.withdrawn.push(id.clone());
                true
            }
            Progress::Started(_) => {
                self.entries.remove(at);
                self.turn_starts.push(id.clone());
                true
            }
            Progress::Left(_) => self.entries.remove(at).waiting,
        }
    }
}

/// 今の待ち行列。値は 1 つだけで、古い状態が後から配られることはない。
#[derive(Clone, Default)]
pub(crate) struct SendQueue(Arc<Shared>);

#[derive(Default)]
struct Shared {
    state: watch::Sender<State>,
    delivery: tokio::sync::Mutex<()>,
}

impl SendQueue {
    pub(crate) fn subscribe(&self) -> watch::Receiver<State> {
        self.0.state.subscribe()
    }

    pub(crate) fn snapshot(&self) -> QueueSnapshot {
        let state = self.0.state.borrow();
        QueueSnapshot {
            queued: state
                .entries
                .iter()
                .filter(|e| e.waiting)
                .map(|e| e.message.clone())
                .collect(),
            withdrawn: state.withdrawn.clone(),
            turn_starts: state.turn_starts.clone(),
        }
    }

    /// 配信の順番待ち。握っている間に [`Self::snapshot`] を読んで配れば、最後に配る値が必ず最新になる。
    pub(crate) async fn delivery(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.0.delivery.lock().await
    }

    /// 送る前に覚える（CLI の返事が先に届いても取りこぼさない）。
    pub(crate) fn sending(&self, message: QueuedMessage) {
        self.0.state.send_if_modified(|state| {
            state.entries.push(Entry {
                message,
                waiting: false,
            });
            false
        });
    }

    /// CLI に書けなかった。
    pub(crate) fn unsent(&self, id: &str) {
        self.apply(&Progress::Left(id.to_string()));
    }

    /// 行方を伝える行なら読んで true を返す。会話の中身ではないので、呼び手は translator へ渡さない。
    pub(crate) fn observe_line(&self, line: &str) -> bool {
        let Some(progress) = progress(line) else {
            return false;
        };
        self.apply(&progress);
        true
    }

    fn apply(&self, progress: &Progress) {
        self.0.state.send_if_modified(|state| state.apply(progress));
    }

    /// engine が終わった。待っていた発話の行方は、もう届かない。
    pub(crate) fn clear(&self) {
        self.0.state.send_if_modified(|state| {
            let shown = state.entries.iter().any(|e| e.waiting);
            state.entries.clear();
            shown
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn message(id: &str) -> QueuedMessage {
        QueuedMessage {
            id: id.into(),
            text: format!("text {id}"),
            image_count: 0,
        }
    }

    fn lifecycle(id: &str, state: &str) -> String {
        json!({"type": "command_lifecycle", "command_uuid": id, "state": state, "uuid": "x"})
            .to_string()
    }

    fn echo(id: &str) -> String {
        json!({"type": "user", "uuid": id, "isReplay": true, "parent_tool_use_id": null,
            "message": {"role": "user", "content": [{"type": "text", "text": "t"}]}})
        .to_string()
    }

    fn waiting(ids: &[&str]) -> SendQueue {
        let queue = SendQueue::default();
        for id in ids {
            queue.sending(message(id));
            assert!(queue.observe_line(&lifecycle(id, "queued")));
        }
        queue
    }

    fn queued(queue: &SendQueue) -> Vec<String> {
        queue.snapshot().queued.into_iter().map(|m| m.id).collect()
    }

    #[test]
    fn a_message_is_shown_only_while_the_cli_holds_it() {
        for left in [
            lifecycle("a", "started"),
            lifecycle("a", "completed"),
            echo("a"),
        ] {
            let queue = SendQueue::default();
            queue.sending(message("a"));
            assert!(queued(&queue).is_empty(), "CLI が答えるまで見せない");
            queue.observe_line(&lifecycle("a", "queued"));
            assert_eq!(queue.snapshot().queued, [message("a")]);
            queue.observe_line(&left);
            assert!(queued(&queue).is_empty(), "{left}");
            assert!(queue.snapshot().withdrawn.is_empty(), "{left}");
        }
    }

    #[test]
    fn a_cancelled_message_is_withdrawn_and_the_others_stay_in_order() {
        let queue = waiting(&["a", "b", "c"]);
        queue.observe_line(&lifecycle("b", "cancelled"));
        assert_eq!(queued(&queue), ["a", "c"]);
        assert_eq!(queue.snapshot().withdrawn, ["b"]);
    }

    /// 中断すると、実行中だった発話にも `cancelled` が付く（2.1.355 で実測）。
    #[test]
    fn interrupting_a_running_message_does_not_withdraw_it() {
        let queue = waiting(&["a", "b"]);
        queue.observe_line(&lifecycle("a", "started"));
        queue.observe_line(&lifecycle("a", "cancelled"));
        assert_eq!(queued(&queue), ["b"]);
        assert!(queue.snapshot().withdrawn.is_empty());
    }

    /// 2.1.355 で実測した並び。`started` がエコーより先に来た発話にだけ checkpoint があった。
    #[test]
    fn only_a_message_that_started_its_turn_can_be_rewound_to() {
        let queue = waiting(&["first", "steered", "merged", "last"]);
        for line in [
            lifecycle("first", "started"),
            echo("first"),
            // turn の途中に入った。
            echo("steered"),
            lifecycle("steered", "started"),
            lifecycle("steered", "completed"),
            lifecycle("first", "completed"),
            // 待っていた 2 つが、次の 1 つの turn にまとめられた。
            echo("merged"),
            lifecycle("merged", "started"),
            lifecycle("last", "started"),
            echo("last"),
        ] {
            assert!(queue.observe_line(&line));
        }
        assert_eq!(queue.snapshot().turn_starts, ["first", "last"]);
        queue.clear();
        assert_eq!(queue.snapshot().turn_starts, ["first", "last"]);
    }

    #[test]
    fn only_lines_about_a_sent_message_are_taken() {
        let queue = waiting(&["a"]);
        for other in [
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"isReplay command_lifecycle"}]}}"#,
            r#"{"type":"user","uuid":"a","isReplay":false}"#,
            "command_lifecycle",
        ] {
            assert!(!queue.observe_line(other), "{other}");
        }
        // 自分が送っていない発話の行も、会話の中身としては読ませない。
        assert!(queue.observe_line(&echo("unknown")));
        assert!(queue.observe_line(&lifecycle("unknown", "queued")));
        assert_eq!(queued(&queue), ["a"]);
    }

    #[test]
    fn a_message_that_was_not_written_or_lost_its_engine_is_forgotten() {
        let queue = waiting(&["a", "b"]);
        queue.unsent("a");
        assert_eq!(queued(&queue), ["b"]);
        queue.clear();
        assert_eq!(
            queue.snapshot(),
            QueueSnapshot::default(),
            "取り消しではない"
        );
    }

    #[test]
    fn subscribers_wake_only_when_the_snapshot_changes() {
        let queue = SendQueue::default();
        let mut rx = queue.subscribe();
        queue.sending(message("a"));
        queue.observe_line(&echo("a"));
        queue.observe_line(&lifecycle("a", "started"));
        queue.clear();
        assert!(!rx.has_changed().unwrap());
        queue.sending(message("b"));
        queue.observe_line(&lifecycle("b", "queued"));
        assert!(rx.has_changed().unwrap());
        rx.mark_unchanged();
        queue.observe_line(&lifecycle("b", "queued"));
        assert!(!rx.has_changed().unwrap());
        queue.clear();
        assert!(rx.has_changed().unwrap());
    }
}
