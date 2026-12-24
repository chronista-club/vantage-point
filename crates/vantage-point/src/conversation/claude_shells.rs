//! Claude が走らせている shell（`local_bash` task）の今の一覧と、その出力の整形。
use std::sync::{Arc, Mutex, MutexGuard};

use serde::Serialize;
use serde_json::Value;

use super::event::ConversationEvent;

/// 終わっていない shell（始まった順）。1 件は `ShellTask` を畳んだもので、そのまま配り直せる。
#[derive(Clone, Default)]
pub(crate) struct RunningShells(Arc<Mutex<Vec<ConversationEvent>>>);

impl RunningShells {
    fn lock(&self) -> MutexGuard<'_, Vec<ConversationEvent>> {
        self.0.lock().expect("running shells lock")
    }

    /// 配信より先に呼ぶ（配った後の一覧に、終わった shell を残さない）。
    pub(crate) fn observe(&self, event: &ConversationEvent) {
        let ConversationEvent::ShellTask {
            task_id, status, ..
        } = event
        else {
            return;
        };
        let mut shells = self.lock();
        let at = shells.iter().position(|known| {
            matches!(known, ConversationEvent::ShellTask { task_id: id, .. } if id == task_id)
        });
        match (at, status == "running") {
            (Some(at), true) => merge(&mut shells[at], event),
            (None, true) => shells.push(event.clone()),
            (Some(at), false) => {
                shells.remove(at);
            }
            (None, false) => {}
        }
    }

    pub(crate) fn events(&self) -> Vec<ConversationEvent> {
        self.lock().clone()
    }

    /// 前景の shell は turn の中なので数えない。
    pub(crate) fn any_in_background(&self) -> bool {
        self.lock().iter().any(|event| {
            matches!(
                event,
                ConversationEvent::ShellTask {
                    backgrounded: Some(true),
                    ..
                }
            )
        })
    }

    pub(crate) fn clear(&self) {
        self.lock().clear();
    }
}

/// 走っている shell の event を、止まった時の形にする。
pub(crate) fn stopped_shell(mut event: ConversationEvent) -> ConversationEvent {
    if let ConversationEvent::ShellTask { status, .. } = &mut event {
        *status = "stopped".to_string();
    }
    event
}

/// 来た field だけで上書きする（None は前の値を保つ）。
fn merge(known: &mut ConversationEvent, next: &ConversationEvent) {
    if let (
        ConversationEvent::ShellTask {
            description,
            backgrounded,
            ..
        },
        ConversationEvent::ShellTask {
            description: next_description,
            backgrounded: next_backgrounded,
            ..
        },
    ) = (known, next)
    {
        if next_description.is_some() {
            description.clone_from(next_description);
        }
        *backgrounded = next_backgrounded.or(*backgrounded);
    }
}

/// `get_task_output` の応答。`output` は CLI が末尾 8 KiB に切って返す（2.1.355 で実測）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShellOutput {
    pub output: String,
    pub total_bytes: u64,
    pub truncated: bool,
}

impl ShellOutput {
    pub(crate) fn from_response(response: &Value) -> Option<Self> {
        let raw = response["output"].as_str()?;
        let truncated = response["truncated"].as_bool().unwrap_or(false);
        // 切り口は行の途中に来る。1 行しか無ければ、欠けていても見せる。
        let whole = match raw.split_once('\n') {
            Some((_, rest)) if truncated && !rest.is_empty() => rest,
            _ => raw,
        };
        Some(Self {
            output: plain_text(whole),
            total_bytes: response["total_bytes"].as_u64().unwrap_or(raw.len() as u64),
            truncated,
        })
    }
}

/// 端末の制御列を落とした文字だけの出力。行を書き直す進捗表示（`\r`）は最後の形だけを残す。
fn plain_text(raw: &str) -> String {
    #[derive(Default)]
    struct Plain {
        text: String,
        rewinds: bool,
    }
    impl vte::Perform for Plain {
        fn print(&mut self, c: char) {
            if std::mem::take(&mut self.rewinds) {
                let line = self.text.rfind('\n').map_or(0, |i| i + 1);
                self.text.truncate(line);
            }
            self.text.push(c);
        }
        fn execute(&mut self, byte: u8) {
            match byte {
                b'\r' => self.rewinds = true,
                b'\n' => {
                    self.rewinds = false;
                    self.text.push('\n');
                }
                b'\t' => self.print('\t'),
                _ => {}
            }
        }
    }
    let mut plain = Plain::default();
    vte::Parser::new().advance(&mut plain, raw.as_bytes());
    plain.text
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn output_is_plain_text_with_whole_lines() {
        let read = |output: &str, truncated: bool| {
            ShellOutput::from_response(
                &json!({"output": output, "total_bytes": 9, "truncated": truncated}),
            )
            .unwrap()
            .output
        };
        assert_eq!(
            read("あ\n\u{1b}[1;32mok\u{1b}[0m\tx\r\n", false),
            "あ\nok\tx\n"
        );
        assert_eq!(read("10%\r50%\r100%\ndone", false), "100%\ndone");
        assert_eq!(read("分\nline 2\n", true), "line 2\n");
        assert_eq!(read("改行の無い長い行", true), "改行の無い長い行");
        assert_eq!(read("改行で終わる 1 行\n", true), "改行で終わる 1 行\n");
        assert_eq!(ShellOutput::from_response(&json!({})), None);
    }
}
