//! 親スレッドで受けた子の稼働通知だけを、既存の Agent 行へ投影する。
//! プロンプト・応答本文・子スレッドのイベントは取り込まない。
use super::ConversationEvent as Event;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
pub(super) struct Children {
    // 子 thread → 今回の起動を示す行。spawn の RPC 完了と子の完了は別。
    running: BTreeMap<String, ActiveChild>,
    waiting: BTreeSet<String>,
}

struct ActiveChild {
    key: String,
    name: Option<String>,
}

impl ActiveChild {
    fn call(&self) -> Event {
        Event::ToolCall {
            id: self.key.clone(),
            name: "Agent".into(),
            input: serde_json::json!({"description":self.name.as_deref().unwrap_or("Codex subagent")}),
        }
    }
}

fn wait_call(id: &str) -> Event {
    Event::ToolCall {
        id: id.into(),
        name: "wait_agent".into(),
        input: serde_json::json!({}),
    }
}

impl Children {
    pub(super) fn observe(&mut self, method: &str, item: &Value) -> Vec<Event> {
        let mut out = Vec::new();
        let Some(id) = item["id"].as_str().filter(|s| !s.is_empty()) else {
            return out;
        };
        match item["type"].as_str() {
            Some("subAgentActivity") if method == "item/completed" => {
                let Some(child) = item["agentThreadId"].as_str().filter(|s| !s.is_empty()) else {
                    return out;
                };
                match item["kind"].as_str() {
                    Some("started") => self.start(child, id, item["agentPath"].as_str(), &mut out),
                    Some("completed") => self.finish(child, "completed", &mut out),
                    Some("interrupted") => self.finish(child, "stopped", &mut out),
                    _ => {}
                }
            }
            Some("collabAgentToolCall") => {
                let wait = item["tool"] == "wait";
                let wait_id = format!("codex:wait:{id}");
                if wait && method == "item/started" {
                    if self.waiting.insert(wait_id.clone()) {
                        out.push(wait_call(&wait_id));
                    }
                } else if method == "item/completed" {
                    if wait && self.waiting.remove(&wait_id) {
                        out.push(Event::ToolCallUpdate {
                            tool_use_id: wait_id,
                            content: String::new(),
                            is_error: item["status"] == "failed",
                        });
                    }
                    if let Some(states) = item["agentsStates"].as_object() {
                        for (child, state) in states {
                            if child.is_empty() {
                                continue;
                            }
                            match state["status"].as_str() {
                                Some("running" | "pendingInit")
                                    if matches!(
                                        item["tool"].as_str(),
                                        Some("spawnAgent" | "resumeAgent" | "followupTask")
                                    ) && item["status"] == "completed" =>
                                {
                                    self.start(child, id, None, &mut out)
                                }
                                Some("completed") => self.finish(child, "completed", &mut out),
                                Some("errored") => self.finish(child, "failed", &mut out),
                                Some("interrupted" | "shutdown" | "notFound") => {
                                    self.finish(child, "stopped", &mut out)
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        out
    }

    fn start(&mut self, child: &str, id: &str, path: Option<&str>, out: &mut Vec<Event>) {
        let name = path.and_then(|p| p.rsplit('/').next()).filter(|s| {
            !s.is_empty()
                && s.len() <= 64
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        });
        let row = self.running.entry(child.to_owned()).or_insert_with(|| {
            let row = ActiveChild {
                key: format!("codex:child:{child}:{id}"),
                name: name.map(str::to_owned),
            };
            out.push(row.call());
            row
        });
        if let Some(name) = name {
            row.name = Some(name.to_owned());
        }
        out.push(task(child, &row.key, "running"));
    }

    // 追加入力で履歴が置き換わるとき、現在観測中の行だけを同じ ID で戻す。
    pub(super) fn append_live(&self, events: &mut Vec<Event>) {
        for (child, row) in &self.running {
            events.push(row.call());
            events.push(task(child, &row.key, "running"));
        }
        events.extend(self.waiting.iter().map(|id| wait_call(id)));
    }

    fn finish(&mut self, child: &str, status: &str, out: &mut Vec<Event>) {
        if let Some(ActiveChild { key, .. }) = self.running.remove(child) {
            out.push(task(child, &key, status));
            out.push(Event::ToolCallUpdate {
                tool_use_id: key,
                content: status.into(),
                is_error: status == "failed",
            });
        }
    }

    pub(super) fn end_turn(&mut self) -> Vec<Event> {
        // 親のターン終了時に観測を閉じる。子の成功や失敗を推測しない。
        let mut out = Vec::new();
        while let Some((child, ActiveChild { key, .. })) = self.running.pop_first() {
            out.push(task(&child, &key, "stopped"));
            out.push(Event::ToolCallUpdate {
                tool_use_id: key,
                content: "観測終了".into(),
                is_error: false,
            });
        }
        while let Some(tool_use_id) = self.waiting.pop_first() {
            out.push(Event::ToolCallUpdate {
                tool_use_id,
                content: "観測終了".into(),
                is_error: false,
            });
        }
        out
    }
}

fn task(child: &str, call: &str, status: &str) -> Event {
    Event::SubagentTask {
        parent_tool_use_id: call.into(),
        task_id: child.into(),
        status: status.into(),
        // 親の通知にある agentPath は名前で、agentRole は得られない。
        subagent_type: None,
        backgrounded: Some(false),
        description: None,
        last_tool_name: None,
        total_tokens: None,
        tool_uses: None,
        duration_ms: None,
        summary: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn activity_projection_spawn_completion_is_not_child_completion() {
        let mut children = Children::default();
        let mut item = json!({"type":"collabAgentToolCall","tool":"spawnAgent","id":"spawn","status":"completed","agentsStates":{"child":{"status":"running","message":"SECRET"}}});
        let events = children.observe("item/completed", &item);
        assert!(!format!("{events:?}").contains("SECRET"));
        let Event::ToolCall { id, .. } = &events[0] else {
            panic!()
        };
        assert!(matches!(&events[1],Event::SubagentTask{status,..} if status=="running"));
        item["tool"] = json!("wait");
        item["id"] = json!("w");
        let start = children.observe("item/started", &item);
        assert!(matches!(&start[0],Event::ToolCall{name,..} if name=="wait_agent"));
        item["agentsStates"]["child"]["status"] = json!("errored");
        let end = children.observe("item/completed", &item);
        assert!(
            matches!(&end[2],Event::ToolCallUpdate{tool_use_id,is_error:true,..} if tool_use_id==id)
        );
        assert!(children.end_turn().is_empty());
    }

    #[test]
    fn activity_projection_wait_snapshot_does_not_spawn_children() {
        let mut children = Children::default();
        let events=children.observe("item/completed",&json!({"type":"collabAgentToolCall","id":"w","tool":"wait","agentsStates":{"old":{"status":"running"}}}));
        assert!(!events.iter().any(|e| matches!(e, Event::ToolCall { .. })));
        assert!(children.end_turn().is_empty());
    }

    #[test]
    fn activity_projection_unfinished_wait_closes_once() {
        let mut children = Children::default();
        children.observe(
            "item/started",
            &json!({"id":"w","type":"collabAgentToolCall","tool":"wait"}),
        );
        assert!(
            matches!(children.end_turn().as_slice(),[Event::ToolCallUpdate{tool_use_id,..}] if tool_use_id=="codex:wait:w")
        );
        assert!(children.end_turn().is_empty());
    }

    #[test]
    fn activity_projection_turn_end_closes_observation_once() {
        let mut children = Children::default();
        let item = json!({"type":"subAgentActivity","id":"s","kind":"started","agentThreadId":"a","agentPath":"/root/reviewer"});
        children.observe("item/completed", &item);
        let again = children.observe("item/completed", &item);
        assert!(!again.iter().any(|e| matches!(e, Event::ToolCall { .. })));
        assert!(
            matches!(&children.end_turn()[0],Event::SubagentTask{status,..} if status=="stopped")
        );
        assert!(children.end_turn().is_empty());
    }
}
