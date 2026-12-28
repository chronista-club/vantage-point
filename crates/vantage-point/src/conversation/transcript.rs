use serde_json::Value;

use super::claude_translate::{plan_from_todowrite, tool_result_text};
use super::event::ConversationEvent;

const REPLAY_EVENT_CAP: usize = 800;

/// 復元した event と、直前までファイルを戻せる発話ならその id。
#[derive(Debug, Clone, PartialEq)]
pub struct ReplayEvent {
    pub event: ConversationEvent,
    pub checkpoint: Option<String>,
}

impl From<ConversationEvent> for ReplayEvent {
    fn from(event: ConversationEvent) -> Self {
        Self {
            event,
            checkpoint: None,
        }
    }
}

pub fn replay_events(session_id: &str) -> Vec<ReplayEvent> {
    let mut out = vec![ConversationEvent::ReplayStart.into()];
    let Some(path) = crate::lane::cc_session::transcript_path(session_id) else {
        return out;
    };
    let Ok(raw) = std::fs::read_to_string(&path) else {
        tracing::warn!("transcript 読込失敗 (replay skip): {}", path.display());
        return out;
    };
    let mut events = replay_lines(&raw);
    if events.len() > REPLAY_EVENT_CAP {
        let drop = events.len() - REPLAY_EVENT_CAP;
        tracing::debug!("transcript replay: {drop} 件の古い event を切り詰め");
        events.drain(..drop);
        drop_orphan_updates(&mut events);
    }
    out.extend(events);
    out
}

fn drop_orphan_updates(events: &mut Vec<ReplayEvent>) {
    let known: std::collections::HashSet<&str> = events
        .iter()
        .filter_map(|e| match &e.event {
            ConversationEvent::ToolCall { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    let orphans: std::collections::HashSet<String> = events
        .iter()
        .filter_map(|e| match &e.event {
            ConversationEvent::ToolCallUpdate { tool_use_id, .. }
                if !known.contains(tool_use_id.as_str()) =>
            {
                Some(tool_use_id.clone())
            }
            _ => None,
        })
        .collect();
    if orphans.is_empty() {
        return;
    }
    tracing::debug!(
        "transcript replay: 孤児 tool_call_update を {} 件除去",
        orphans.len()
    );
    events.retain(|e| !matches!(&e.event, ConversationEvent::ToolCallUpdate { tool_use_id, .. } if orphans.contains(tool_use_id)));
}

pub fn events_from_lines(raw: &str) -> Vec<ConversationEvent> {
    replay_lines(raw).into_iter().map(|e| e.event).collect()
}

fn replay_lines(raw: &str) -> Vec<ReplayEvent> {
    let entries: Vec<Value> = raw
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect();
    let abandoned = abandoned_branch_indices(&entries);
    // CLI は、ファイルの控えを取った発話ごとにこの行を書く。turn の途中に入った発話・中断の印・注入には無い。
    let checkpoints: std::collections::HashSet<&str> = entries
        .iter()
        .filter(|v| v["type"] == "file-history-snapshot")
        .filter_map(|v| v["messageId"].as_str())
        .collect();
    entries
        .iter()
        .enumerate()
        .filter(|(i, _)| !abandoned.contains(i))
        .flat_map(|(_, v)| {
            let mut events: Vec<ReplayEvent> =
                line_to_events(v).into_iter().map(Into::into).collect();
            // 1 行に複数の発話がまとめられた時、id は最後の発話のもの。
            if let Some(id) = v["uuid"].as_str().filter(|id| checkpoints.contains(id))
                && let Some(last) = events
                    .iter_mut()
                    .rfind(|e| matches!(e.event, ConversationEvent::UserMessage { .. }))
            {
                last.checkpoint = Some(id.to_string());
            }
            events
        })
        .collect()
}

fn abandoned_branch_indices(entries: &[Value]) -> std::collections::HashSet<usize> {
    use std::collections::{HashMap, HashSet};
    fn uuid_of(v: &Value) -> Option<&str> {
        v.get("uuid").and_then(Value::as_str)
    }
    fn parent_of(v: &Value) -> Option<&str> {
        v.get("parentUuid").and_then(Value::as_str)
    }
    let by_uuid: HashMap<&str, usize> = entries
        .iter()
        .enumerate()
        .filter_map(|(i, v)| uuid_of(v).map(|u| (u, i)))
        .collect();
    let mut alive: HashSet<&str> = HashSet::new();
    let mut cur = entries.iter().rev().find_map(uuid_of);
    while let Some(u) = cur {
        if !alive.insert(u) {
            break;
        }
        cur = by_uuid.get(u).and_then(|&i| parent_of(&entries[i]));
    }
    let mut abandoned: HashSet<usize> = HashSet::new();
    let mut abandoned_uuids: HashSet<&str> = HashSet::new();
    for (i, v) in entries.iter().enumerate() {
        let Some(u) = uuid_of(v) else { continue };
        if alive.contains(u) {
            continue;
        }
        let Some(p) = parent_of(v) else { continue };
        if alive.contains(p) || abandoned_uuids.contains(p) {
            abandoned.insert(i);
            abandoned_uuids.insert(u);
        }
    }
    if !abandoned.is_empty() {
        tracing::debug!(
            "transcript replay: 放棄された枝の entry を {} 件除外",
            abandoned.len()
        );
    }
    abandoned
}

fn line_to_events(v: &Value) -> Vec<ConversationEvent> {
    if v.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        return Vec::new();
    }
    if v.get("isMeta").and_then(Value::as_bool) == Some(true) {
        return synthetic_text(v)
            .and_then(user_text_event)
            .into_iter()
            .collect();
    }
    let Some(content) = v.pointer("/message/content") else {
        return Vec::new();
    };
    match v.get("type").and_then(Value::as_str) {
        Some("assistant") => assistant_events(content),
        Some("user") => user_events(content, is_human_prompt(v)),
        _ => Vec::new(),
    }
}

/// VP が `isSynthetic` で流し込んだ発話（wire / nudge）の本文。CLI は `isMeta` にして目印の行を前置する。
fn synthetic_text(v: &Value) -> Option<&str> {
    const CLI_MARKER: &str = "[MESSAGE FROM NON-USER SOURCE - NOT USER INPUT]\n";
    if v.get("type").and_then(Value::as_str) != Some("user") {
        return None;
    }
    let content = v.pointer("/message/content")?;
    let text = content.as_str().or_else(|| {
        let blocks = content.as_array()?;
        blocks.iter().find_map(|b| b.get("text")?.as_str())
    })?;
    text.strip_prefix(CLI_MARKER)
}

// origin が無い旧 transcript は人間の発話として受け、注入ブロックの除去に委ねる。
fn is_human_prompt(v: &Value) -> bool {
    match v.pointer("/origin/kind").and_then(Value::as_str) {
        Some(kind) => kind == "human",
        None => v.get("origin").is_none(),
    }
}

fn assistant_events(content: &Value) -> Vec<ConversationEvent> {
    let Some(blocks) = content.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for b in blocks {
        match b.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = b.get("text").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    out.push(ConversationEvent::MessageChunk {
                        text: text.to_string(),
                    });
                }
            }
            Some("thinking") => {
                if let Some(text) = b.get("thinking").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    out.push(ConversationEvent::ThoughtChunk {
                        text: text.to_string(),
                    });
                }
            }
            Some("tool_use") => {
                let (Some(id), Some(name), Some(input)) = (
                    b.get("id").and_then(Value::as_str),
                    b.get("name").and_then(Value::as_str),
                    b.get("input"),
                ) else {
                    continue;
                };
                if name == "TodoWrite"
                    && let Some(plan) = plan_from_todowrite(input)
                {
                    out.push(plan);
                }
                out.push(ConversationEvent::ToolCall {
                    id: id.to_string(),
                    name: name.to_string(),
                    input: input.clone(),
                });
            }
            _ => {}
        }
    }
    out
}

// tool_result 行は origin を持たないため、人間の発話判定を適用すると道具の結果が消える。
fn user_events(content: &Value, is_human: bool) -> Vec<ConversationEvent> {
    match content {
        Value::String(s) => {
            if is_human {
                user_text_event(s).into_iter().collect()
            } else {
                Vec::new()
            }
        }
        Value::Array(blocks) => {
            let mut out = Vec::new();
            for b in blocks {
                match b.get("type").and_then(Value::as_str) {
                    Some("text") if is_human => {
                        if let Some(t) = b.get("text").and_then(Value::as_str) {
                            out.extend(user_text_event(t));
                        }
                    }
                    Some("tool_result") => {
                        let Some(tool_use_id) = b.get("tool_use_id").and_then(Value::as_str) else {
                            continue;
                        };
                        out.push(ConversationEvent::ToolCallUpdate {
                            tool_use_id: tool_use_id.to_string(),
                            content: b.get("content").map(tool_result_text).unwrap_or_default(),
                            is_error: b.get("is_error").and_then(Value::as_bool).unwrap_or(false),
                        });
                    }
                    _ => {}
                }
            }
            out
        }
        _ => Vec::new(),
    }
}

pub(crate) fn clean_user_message_text(text: &str) -> Option<String> {
    let cleaned = strip_injected_blocks(text);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_string())
}

fn user_text_event(text: &str) -> Option<ConversationEvent> {
    clean_user_message_text(text).map(|text| ConversationEvent::UserMessage { text })
}

pub(crate) fn strip_injected_blocks(text: &str) -> String {
    const TAGS: [&str; 7] = [
        "system-reminder",
        "task-notification",
        "command-name",
        "command-message",
        "command-args",
        "local-command-stdout",
        "local-command-caveat",
    ];
    let mut s = text.to_string();
    for tag in TAGS {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        while let Some(start) = s.find(&open) {
            let end = match s[start..].find(&close) {
                Some(rel) => start + rel + close.len(),
                None => s.len(),
            };
            s.replace_range(start..end, "");
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assistant_blocks_map_to_events() {
        let line = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"考え中"},{"type":"text","text":"やります"},{"type":"tool_use","id":"tu_1","name":"Bash","input":{"command":"ls"}}]}}"#;
        let ev = events_from_lines(line);
        assert_eq!(
            ev,
            vec![
                ConversationEvent::ThoughtChunk {
                    text: "考え中".into()
                },
                ConversationEvent::MessageChunk {
                    text: "やります".into()
                },
                ConversationEvent::ToolCall {
                    id: "tu_1".into(),
                    name: "Bash".into(),
                    input: serde_json::json!({"command":"ls"}),
                },
            ]
        );
    }

    // 中断後に同じ親から別枝が伸びるため、放棄枝の tool を実行中として復元しない。
    #[test]
    fn abandoned_branch_is_not_replayed() {
        let lines = concat!(
            r#"{"type":"user","uuid":"u1","parentUuid":null,"message":{"role":"user","content":"調べて"}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"a1","parentUuid":"u1","message":{"role":"assistant","content":[{"type":"tool_use","id":"tu_ghost","name":"Agent","input":{}}]}}"#,
            "\n",
            r#"{"type":"user","uuid":"u2","parentUuid":"u1","isMeta":true,"message":{"role":"user","content":"Continue from where you left off."}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"a2","parentUuid":"u2","message":{"role":"assistant","content":[{"type":"tool_use","id":"tu_live","name":"Agent","input":{}}]}}"#,
            "\n",
            r#"{"type":"user","uuid":"u3","parentUuid":"a2","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu_live","content":"ok"}]}}"#,
        );
        let ev = events_from_lines(lines);
        let tool_ids: Vec<&str> = ev
            .iter()
            .filter_map(|e| match e {
                ConversationEvent::ToolCall { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(tool_ids, vec!["tu_live"], "{ev:?}");
        assert!(matches!(ev[0], ConversationEvent::UserMessage { .. }));
    }

    /// 実 CLI 2.1.355 が `isSynthetic: true` の発話を書く形。人の発話と同じ `isMeta` 除外に落とすと、
    /// wire / nudge だけが消えて「応答だけある会話」が復元される。
    #[test]
    fn synthetic_injection_survives_replay_without_cli_marker() {
        let ev = events_from_lines(concat!(
            r#"{"type":"user","isMeta":true,"origin":{"kind":"unclassified"},"promptSource":"system","message":{"role":"user","content":[{"type":"text","text":"[MESSAGE FROM NON-USER SOURCE - NOT USER INPUT]\n📨 wire: command が届いています"}]}}"#,
            "\n",
            r#"{"type":"user","isMeta":true,"origin":{"kind":"unclassified"},"message":{"role":"user","content":"<local-command-caveat>x</local-command-caveat>"}}"#,
            "\n",
            r#"{"type":"user","isMeta":true,"message":{"role":"user","content":[{"type":"text","text":"Continue from where you left off."}]}}"#,
        ));
        assert_eq!(
            ev,
            vec![ConversationEvent::UserMessage {
                text: "📨 wire: command が届いています".into()
            }]
        );
    }

    #[test]
    fn detached_older_segment_and_uuidless_lines_survive() {
        let lines = concat!(
            r#"{"type":"user","uuid":"o1","parentUuid":null,"message":{"role":"user","content":"昔の話"}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"o2","parentUuid":"o1","message":{"role":"assistant","content":[{"type":"text","text":"昔の返事"}]}}"#,
            "\n",
            r#"{"type":"user","uuid":"c1","parentUuid":null,"isCompactSummary":true,"message":{"role":"user","content":"要約"}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"n1","parentUuid":"c1","message":{"role":"assistant","content":[{"type":"text","text":"今の返事"}]}}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":"uuid 無し"}}"#,
        );
        let ev = events_from_lines(lines);
        let texts: Vec<String> = ev
            .iter()
            .filter_map(|e| match e {
                ConversationEvent::UserMessage { text, .. } => Some(text.clone()),
                ConversationEvent::MessageChunk { text } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            texts,
            vec!["昔の話", "昔の返事", "要約", "今の返事", "uuid 無し"]
        );
    }

    #[test]
    fn todowrite_derives_plan_before_toolcall() {
        let line = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"tu_2","name":"TodoWrite","input":{"todos":[{"content":"A","status":"completed","activeForm":"Aing"}]}}]}}"#;
        let ev = events_from_lines(line);
        assert!(matches!(ev[0], ConversationEvent::Plan { .. }), "{ev:?}");
        assert!(matches!(ev[1], ConversationEvent::ToolCall { .. }));
    }

    #[test]
    fn user_string_and_tool_result_map() {
        let lines = concat!(
            r#"{"type":"user","message":{"role":"user","content":"こんにちは"}}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu_1","content":"ok","is_error":false}]}}"#
        );
        let ev = events_from_lines(lines);
        assert_eq!(
            ev,
            vec![
                ConversationEvent::UserMessage {
                    text: "こんにちは".into()
                },
                ConversationEvent::ToolCallUpdate {
                    tool_use_id: "tu_1".into(),
                    content: "ok".into(),
                    is_error: false,
                },
            ]
        );
    }

    #[test]
    fn noise_lines_are_dropped() {
        let lines = concat!(
            r#"{"type":"user","isSidechain":true,"message":{"role":"user","content":"subagent"}}"#,
            "\n",
            r#"{"type":"user","isMeta":true,"message":{"role":"user","content":"meta"}}"#,
            "\n",
            r#"{"type":"attachment","attachment":{}}"#,
            "\n",
            r#"{"type":"system","subtype":"hook"}"#,
            "\n",
            r#"{"type":"queue-operation","operation":"x"}"#
        );
        assert_eq!(events_from_lines(lines), Vec::new());
    }

    #[test]
    fn injected_blocks_are_stripped() {
        let only_injection = r#"{"type":"user","message":{"role":"user","content":"<system-reminder>\nnoise\n</system-reminder>"}}"#;
        assert_eq!(events_from_lines(only_injection), Vec::new());

        let mixed = r#"{"type":"user","message":{"role":"user","content":"<system-reminder>noise</system-reminder>本題です"}}"#;
        assert_eq!(
            events_from_lines(mixed),
            vec![ConversationEvent::UserMessage {
                text: "本題です".into()
            }]
        );
    }

    #[test]
    fn unterminated_injection_is_stripped_to_end() {
        let s = strip_injected_blocks("本題<system-reminder>切れた注入");
        assert_eq!(s.trim(), "本題");
    }

    #[test]
    fn image_block_is_ignored() {
        let line = r#"{"type":"user","message":{"role":"user","content":[{"type":"image","source":{}},{"type":"text","text":"見て"}]}}"#;
        assert_eq!(
            events_from_lines(line),
            vec![ConversationEvent::UserMessage {
                text: "見て".into()
            }]
        );
    }

    #[test]
    fn malformed_line_does_not_abort() {
        let lines = concat!(
            "not json\n",
            r#"{"type":"user","message":{"role":"user","content":"生きてる"}}"#
        );
        assert_eq!(
            events_from_lines(lines),
            vec![ConversationEvent::UserMessage {
                text: "生きてる".into()
            }]
        );
    }

    // 型付き一括 deserialize にすると、構造が壊れた 1 行で会話全体が復元不能になる。
    #[test]
    fn structurally_broken_entries_do_not_abort() {
        let lines = [
            r#"{"type":"user"}"#,
            r#"{"type":"assistant","message":null}"#,
            r#"{"type":"user","message":{"content":{"unexpected":"object"}}}"#,
            r#"{"type":"assistant","message":{"content":42}}"#,
            r#"{"type":"assistant","message":{"content":["bare string",null,7]}}"#,
            r#"{"type":"assistant","message":{"content":[{"text":"type なし"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"future_block","x":1}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","input":{}}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":{"nested":true}}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":9,"name":"Bash","input":{}}]}}"#,
            r#"{"type":"attachment","attachment":{"malformed":true}}"#,
            r#"{"type":"attachment"}"#,
            r#"{"type":"user","message":{"role":"user","content":"生きてる"}}"#,
        ]
        .join("\n");

        assert_eq!(
            events_from_lines(&lines),
            vec![ConversationEvent::UserMessage {
                text: "生きてる".into()
            }],
            "壊れた行は捨て、最後の正常な行だけが event になる"
        );
    }

    #[test]
    fn empty_and_blank_lines_yield_nothing() {
        assert!(events_from_lines("").is_empty());
        assert!(events_from_lines("\n\n   \n").is_empty());
    }

    #[test]
    fn non_human_origin_user_lines_are_not_speech() {
        let task_notif = r#"{"type":"user","origin":{"kind":"task-notification"},"message":{"role":"user","content":"<task-notification>done</task-notification>"}}"#;
        assert_eq!(events_from_lines(task_notif), Vec::new());

        let slash = r#"{"type":"user","origin":{"kind":"slash-command"},"message":{"role":"user","content":"<command-name>/model</command-name>"}}"#;
        assert_eq!(events_from_lines(slash), Vec::new());

        let human = r#"{"type":"user","origin":{"kind":"human"},"message":{"role":"user","content":"やって"}}"#;
        assert_eq!(
            events_from_lines(human),
            vec![ConversationEvent::UserMessage {
                text: "やって".into()
            }]
        );
    }

    #[test]
    fn tool_result_survives_origin_gate() {
        let line = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu_9","content":"out"}]}}"#;
        assert_eq!(
            events_from_lines(line),
            vec![ConversationEvent::ToolCallUpdate {
                tool_use_id: "tu_9".into(),
                content: "out".into(),
                is_error: false,
            }]
        );
    }

    #[test]
    fn redacted_thinking_produces_no_event() {
        let line = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"","signature":"EooFCok"},{"type":"text","text":"本文"}]}}"#;
        assert_eq!(
            events_from_lines(line),
            vec![ConversationEvent::MessageChunk {
                text: "本文".into()
            }]
        );
    }

    /// 実 CLI 2.1.355 の transcript の形。
    #[test]
    fn only_messages_with_a_file_checkpoint_carry_their_id() {
        let lines = concat!(
            r#"{"type":"user","uuid":"u1","parentUuid":null,"promptSource":"sdk","message":{"role":"user","content":[{"type":"text","text":"直して"}]}}"#,
            "\n",
            r#"{"type":"file-history-snapshot","messageId":"u1","snapshot":{"messageId":"u1","trackedFileBackups":{}},"isSnapshotUpdate":false}"#,
            "\n",
            r#"{"type":"user","uuid":"r1","parentUuid":"u1","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"ok"}]}}"#,
            "\n",
            r#"{"type":"attachment","uuid":"q1","parentUuid":"r1","attachment":{"type":"queued_command","prompt":[{"type":"text","text":"途中"}],"source_uuid":"s1"}}"#,
            "\n",
            r#"{"type":"user","uuid":"i1","parentUuid":"q1","message":{"role":"user","content":[{"type":"text","text":"[Request interrupted by user]"}]}}"#,
            "\n",
            r#"{"type":"user","uuid":"u2","parentUuid":"i1","promptSource":"sdk","message":{"role":"user","content":[{"type":"text","text":"二つ"},{"type":"text","text":"まとめて"}]}}"#,
            "\n",
            r#"{"type":"file-history-snapshot","messageId":"u2","snapshot":{"messageId":"u2","trackedFileBackups":{}},"isSnapshotUpdate":false}"#,
        );
        let users: Vec<(String, Option<String>)> = replay_lines(lines)
            .into_iter()
            .filter_map(|e| match e.event {
                ConversationEvent::UserMessage { text } => Some((text, e.checkpoint)),
                _ => {
                    assert_eq!(e.checkpoint, None);
                    None
                }
            })
            .collect();
        let expected = [
            ("直して", Some("u1")),
            ("[Request interrupted by user]", None),
            ("二つ", None),
            ("まとめて", Some("u2")),
        ];
        assert_eq!(
            users,
            expected.map(|(text, id)| (text.to_string(), id.map(str::to_string)))
        );
    }

    fn without_orphans(events: Vec<ConversationEvent>) -> Vec<ConversationEvent> {
        let mut events = events.into_iter().map(Into::into).collect();
        drop_orphan_updates(&mut events);
        events.into_iter().map(|e| e.event).collect()
    }

    #[test]
    fn orphan_tool_call_updates_are_dropped() {
        let events = vec![
            ConversationEvent::ToolCallUpdate {
                tool_use_id: "t0".into(),
                content: "old".into(),
                is_error: false,
            },
            ConversationEvent::MessageChunk {
                text: "残る".into(),
            },
            ConversationEvent::ToolCall {
                id: "t1".into(),
                name: "Bash".into(),
                input: serde_json::json!({}),
            },
            ConversationEvent::ToolCallUpdate {
                tool_use_id: "t1".into(),
                content: "ok".into(),
                is_error: false,
            },
        ];
        assert_eq!(
            without_orphans(events),
            vec![
                ConversationEvent::MessageChunk {
                    text: "残る".into()
                },
                ConversationEvent::ToolCall {
                    id: "t1".into(),
                    name: "Bash".into(),
                    input: serde_json::json!({}),
                },
                ConversationEvent::ToolCallUpdate {
                    tool_use_id: "t1".into(),
                    content: "ok".into(),
                    is_error: false,
                },
            ]
        );
    }

    #[test]
    fn drop_orphan_updates_is_noop_without_orphans() {
        let events = vec![
            ConversationEvent::ToolCall {
                id: "t1".into(),
                name: "Read".into(),
                input: serde_json::json!({}),
            },
            ConversationEvent::ToolCallUpdate {
                tool_use_id: "t1".into(),
                content: "x".into(),
                is_error: false,
            },
        ];
        assert_eq!(without_orphans(events.clone()), events);
    }

    #[test]
    fn replay_events_without_transcript_returns_only_marker() {
        let ev = replay_events("00000000-0000-4000-8000-000000000000");
        assert_eq!(ev, vec![ConversationEvent::ReplayStart.into()]);
    }
}
