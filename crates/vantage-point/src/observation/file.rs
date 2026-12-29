//! Native JSONL transcript reader. A cursor binds a fixed byte prefix and inode.
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use sha2::{Digest, Sha256};

use super::{ObservationInspection, ObservationItem, ObservationPage, bounded_events};
use crate::conversation::event::ConversationEvent;

const MAX_BYTES: u64 = 128 * 1024 * 1024;
const MAX_LINE: usize = 1024 * 1024;

#[derive(serde::Serialize, serde::Deserialize)]
struct Cursor {
    file_id: String,
    upper: usize,
    next: usize,
    digest: String,
}

fn file_id(path: &Path) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("snapshot_invalid: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(format!("{}:{}", meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        Ok(format!("{}:{:?}", meta.len(), meta.created().ok()))
    }
}

fn lines(path: &Path, upper: Option<usize>) -> Result<(Vec<String>, String), String> {
    let size = std::fs::metadata(path)
        .map_err(|e| format!("record を読めません: {e}"))?
        .len();
    if upper.is_none() && size > MAX_BYTES {
        return Err("record_too_large".into());
    }
    let source = std::fs::File::open(path).map_err(|e| format!("record を読めません: {e}"))?;
    let stream: Box<dyn Read> = if path.extension().and_then(|ext| ext.to_str()) == Some("zst") {
        Box::new(zstd::Decoder::new(source).map_err(|e| format!("zstd を読めません: {e}"))?)
    } else {
        Box::new(source)
    };
    let mut reader = BufReader::new(stream.take(MAX_BYTES + 1));
    let mut rows = Vec::new();
    let mut total = 0u64;
    loop {
        if upper.is_some_and(|count| rows.len() >= count) {
            break;
        }
        let mut line = Vec::new();
        let size = reader
            .read_until(b'\n', &mut line)
            .map_err(|e| format!("record を読めません: {e}"))?;
        if size == 0 {
            break;
        }
        total += size as u64;
        if total > MAX_BYTES {
            return Err("record_too_large: prefix".into());
        }
        if line.last() != Some(&b'\n') {
            break;
        }
        line.pop();
        if line.len() > MAX_LINE {
            return Err("record_too_large: line".into());
        }
        rows.push(
            String::from_utf8(line).map_err(|_| "record は UTF-8 ではありません".to_string())?,
        );
    }
    let count = upper.unwrap_or(rows.len());
    if count > rows.len() {
        return Err("snapshot_invalid: 記録が短くなりました".into());
    }
    let mut hash = Sha256::new();
    for row in rows.iter().take(count) {
        hash.update(row.as_bytes());
        hash.update(b"\n");
    }
    let digest: String = hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok((rows, digest))
}

fn is_relevant_world_line(line: &str) -> bool {
    const TERMS: &[&str] = &["world", "daemon", "startup", "shutdown", "error", "fail"];
    if let Ok(doc) = club_kdl::Document::parse(line)
        && let Some(node) = doc.nodes().first()
    {
        if matches!(node.name(), "warn" | "error") {
            return true;
        }
        let haystack = [
            node.arg(0).and_then(|v| v.as_string()),
            node.prop("target").and_then(|v| v.as_string()),
            node.prop("err").and_then(|v| v.as_string()),
        ]
        .into_iter()
        .flatten()
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>();
        return haystack
            .iter()
            .any(|part| TERMS.iter().any(|term| part.contains(term)));
    }
    let lower = line.to_ascii_lowercase();
    TERMS.iter().any(|term| lower.contains(term))
}

fn world_line_timestamp(line: &str) -> Option<String> {
    if let Ok(doc) = club_kdl::Document::parse(line)
        && let Some(ts) = doc
            .nodes()
            .first()
            .and_then(|node| node.prop("ts"))
            .and_then(|v| v.as_string())
    {
        return Some(ts.to_string());
    }
    line.split_whitespace()
        .next()
        .filter(|s| s.contains('T'))
        .map(str::to_string)
}

fn parse(engine: &str, line: &str) -> Vec<ConversationEvent> {
    if engine == "world" {
        return if is_relevant_world_line(line) {
            vec![ConversationEvent::Notice {
                message: line.into(),
            }]
        } else {
            vec![]
        };
    }
    let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
        return vec![];
    };
    if matches!(engine, "bokka" | "vpcode") {
        if v["component"] != engine {
            return vec![];
        }
        let (Some(operation), Some(outcome)) = (v["operation"].as_str(), v["outcome"].as_str())
        else {
            return vec![];
        };
        let subject = match (v["repo"].as_str(), v["lane"].as_str()) {
            (Some(repo), Some(lane)) => format!(" ({repo}/{lane})"),
            _ => String::new(),
        };
        return vec![ConversationEvent::Notice {
            message: format!("{engine} {operation}: {outcome}{subject}"),
        }];
    }
    if engine == "muse" {
        return match v["payload_type"].as_str() {
            Some("runtime.user_intent.accepted") => v
                .pointer("/payload/model_messages")
                .and_then(|messages| messages.as_array())
                .into_iter()
                .flatten()
                .filter_map(|message| message["content"].as_array())
                .flatten()
                .filter(|part| part["kind"] == "text")
                .filter_map(|part| part["text"].as_str())
                .map(|text| ConversationEvent::UserMessage { text: text.into() })
                .collect(),
            Some("runtime.session")
                if v.pointer("/payload/event/kind")
                    .and_then(|kind| kind.as_str())
                    == Some("assistant_message_committed") =>
            {
                v.pointer("/payload/event/text")
                    .and_then(|text| text.as_str())
                    .map(|text| ConversationEvent::MessageChunk { text: text.into() })
                    .into_iter()
                    .collect()
            }
            _ => vec![],
        };
    }
    if engine == "vpcode_transcript" {
        return v
            .pointer("/payload/messages")
            .and_then(|messages| messages.as_array())
            .into_iter()
            .flatten()
            .take(20)
            .filter_map(|message| {
                let text = message["content"].as_str()?;
                match message["role"].as_str() {
                    Some("user") => Some(ConversationEvent::UserMessage { text: text.into() }),
                    Some("assistant") => {
                        Some(ConversationEvent::MessageChunk { text: text.into() })
                    }
                    _ => None,
                }
            })
            .collect();
    }
    if engine == "claude" {
        return crate::conversation::transcript::events_from_lines(line);
    }
    if engine == "replay" {
        return serde_json::from_value(v).ok().into_iter().collect();
    }
    if engine == "codex" && v["type"] != "response_item" {
        return vec![];
    }
    let payload = if engine == "codex" { &v["payload"] } else { &v };
    let role = payload["role"]
        .as_str()
        .or_else(|| payload["type"].as_str());
    let content = payload["content"]
        .as_str()
        .or_else(|| payload["text"].as_str())
        .or_else(|| payload.pointer("/message/content").and_then(|v| v.as_str()))
        .map(str::to_string)
        .or_else(|| {
            payload["content"].as_array().map(|parts| {
                parts
                    .iter()
                    .filter(|part| {
                        matches!(
                            part["type"].as_str(),
                            Some("text" | "input_text" | "output_text")
                        )
                    })
                    .filter_map(|part| part["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            })
        });
    match role {
        Some("user") | Some("user_message") => content
            .filter(|text| !text.is_empty())
            .map(|text| ConversationEvent::UserMessage { text })
            .into_iter()
            .collect(),
        Some("assistant") | Some("assistant_message") => content
            .filter(|text| !text.is_empty())
            .map(|text| ConversationEvent::MessageChunk { text })
            .into_iter()
            .collect(),
        Some("function_call") | Some("custom_tool_call") if engine == "codex" => {
            let id = payload["call_id"].as_str().unwrap_or("unknown").to_string();
            let name = payload["name"].as_str().unwrap_or("tool").to_string();
            let input = payload["arguments"]
                .as_str()
                .or_else(|| payload["input"].as_str())
                .unwrap_or("");
            let input = serde_json::from_str(input)
                .unwrap_or_else(|_| serde_json::Value::String(input.into()));
            vec![ConversationEvent::ToolCall { id, name, input }]
        }
        Some("function_call_output") | Some("custom_tool_call_output") if engine == "codex" => {
            let tool_use_id = payload["call_id"].as_str().unwrap_or("unknown").to_string();
            let content = payload["output"].as_str().unwrap_or("").to_string();
            vec![ConversationEvent::ToolCallUpdate {
                tool_use_id,
                content,
                is_error: false,
            }]
        }
        _ => vec![],
    }
}

pub(super) fn inspect(path: &Path, engine: &str) -> Result<ObservationInspection, String> {
    let (rows, digest) = lines(path, None)?;
    let cursor = Cursor {
        file_id: file_id(path)?,
        upper: rows.len(),
        next: rows.len(),
        digest,
    };
    let snapshot = super::encode_json(&cursor)?;
    let page = read(path, engine, &snapshot, 12)?;
    Ok(ObservationInspection {
        snapshot,
        items: page.items,
        coverage: page.coverage,
    })
}

pub(super) fn read(
    path: &Path,
    engine: &str,
    value: &str,
    limit: usize,
) -> Result<ObservationPage, String> {
    let cursor: Cursor = super::decode_json(value)?;
    if file_id(path)? != cursor.file_id {
        return Err("snapshot_invalid: 記録が置換されました".into());
    }
    let (rows, digest) = lines(path, Some(cursor.upper))?;
    if digest != cursor.digest {
        return Err("snapshot_invalid: 記録の過去部分が変わりました".into());
    }
    if cursor.next > cursor.upper {
        return Err("cursor が不正".into());
    }
    let mut items = Vec::new();
    let mut next = cursor.next;
    let mut response_bytes = 0;
    let mut unavailable = 0;
    for pos in (0..cursor.next).rev() {
        let (events, truncated) = bounded_events(pos as i64, parse(engine, &rows[pos]));
        if events.is_empty() {
            unavailable += 1;
            next = pos;
            continue;
        }
        let timestamp = if matches!(engine, "bokka" | "vpcode") {
            serde_json::from_str::<serde_json::Value>(&rows[pos])
                .ok()
                .and_then(|v| v["timestamp"].as_str().map(str::to_string))
        } else if engine == "world" {
            world_line_timestamp(&rows[pos])
        } else {
            None
        };
        let mut item = ObservationItem {
            source: path.display().to_string(),
            position: pos as i64,
            timestamp,
            content_unavailable: events.is_empty(),
            events,
            truncated,
        };
        let mut bytes = serde_json::to_vec(&item).map_err(|e| e.to_string())?.len();
        while bytes > 48 * 1024 && item.events.len() > 1 {
            item.events.pop();
            item.truncated = true;
            bytes = serde_json::to_vec(&item).map_err(|e| e.to_string())?.len();
        }
        if response_bytes + bytes > 48 * 1024 && !items.is_empty() {
            break;
        }
        response_bytes += bytes;
        items.push(item);
        next = pos;
        if items.len() >= limit.clamp(1, 100) {
            break;
        }
    }
    let next_cursor = if next > 0 {
        Some(super::encode_json(&Cursor { next, ..cursor })?)
    } else {
        None
    };
    let coverage = if matches!(engine, "bokka" | "vpcode") {
        format!(
            "{engine} operation log: この版で記録した状態遷移のみ。過去の実行・モデル内部状態は含まない"
        )
    } else if engine == "world" {
        format!("{engine} daemon log: このログファイルの該当行のみ。未記録の状態は含まない")
    } else {
        format!(
            "{engine} JSONL: 保存済み可視本文のみ。今回の page で非公開/未解釈 {unavailable} 行を除外"
        )
    };
    Ok(ObservationPage {
        items,
        next_cursor,
        coverage: vec![coverage],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_skips_private_items_and_reads_visible_text() {
        assert!(parse("codex", r#"{"type":"response_item","payload":{"type":"reasoning","summary":[{"text":"private"}]}}"#).is_empty());
        assert!(parse("codex", r#"{"type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"private"}]}}"#).is_empty());
        assert_eq!(
            parse(
                "codex",
                r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"visible"}]}}"#
            ),
            vec![ConversationEvent::MessageChunk {
                text: "visible".into()
            }]
        );
    }

    #[test]
    fn muse_only_reads_committed_visible_messages() {
        assert!(parse("muse", r#"{"payload_type":"runtime.session","payload":{"event":{"kind":"reasoning_committed","text":"private"}}}"#).is_empty());
        assert_eq!(
            parse(
                "muse",
                r#"{"payload_type":"runtime.session","payload":{"event":{"kind":"assistant_message_committed","text":"visible"}}}"#
            ),
            vec![ConversationEvent::MessageChunk {
                text: "visible".into()
            }]
        );
        assert_eq!(
            parse(
                "muse",
                r#"{"payload_type":"runtime.user_intent.accepted","payload":{"model_messages":[{"content":[{"kind":"text","text":"hello"},{"kind":"asset","text":"private"}]}]}}"#
            ),
            vec![ConversationEvent::UserMessage {
                text: "hello".into()
            }]
        );
    }

    #[test]
    fn vpcode_transcript_exposes_only_user_and_assistant_text() {
        assert_eq!(
            parse(
                "vpcode_transcript",
                r#"{"payload":{"messages":[{"role":"system","content":"private"},{"role":"user","content":"hi"},{"role":"assistant","content":"hello"}]}}"#
            ),
            vec![
                ConversationEvent::UserMessage { text: "hi".into() },
                ConversationEvent::MessageChunk {
                    text: "hello".into()
                }
            ]
        );
    }

    #[test]
    fn replay_filters_non_visible_events() {
        assert_eq!(
            parse("replay", r#"{"kind":"message_chunk","text":"visible"}"#),
            vec![ConversationEvent::MessageChunk {
                text: "visible".into()
            }]
        );
        let (events, _) = bounded_events(
            1,
            parse("replay", r#"{"kind":"thought_chunk","text":"private"}"#),
        );
        assert!(events.is_empty());
    }

    #[test]
    fn fixed_prefix_rejects_rewrite_and_ignores_append() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record.jsonl");
        std::fs::write(&path, b"{\"type\":\"user\",\"content\":\"one\"}\n").unwrap();
        let inspection = inspect(&path, "grok").unwrap();
        std::fs::write(
            &path,
            b"{\"type\":\"user\",\"content\":\"one\"}\n{\"type\":\"user\",\"content\":\"two\"}\n",
        )
        .unwrap();
        assert_eq!(
            read(&path, "grok", &inspection.snapshot, 10)
                .unwrap()
                .items
                .len(),
            1
        );
        std::fs::write(&path, b"{\"type\":\"user\",\"content\":\"bad\"}\n").unwrap();
        assert!(read(&path, "grok", &inspection.snapshot, 10).is_err());
    }

    #[test]
    fn fixed_prefix_survives_file_growth_past_size_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record.jsonl");
        std::fs::write(&path, b"{\"type\":\"user\",\"content\":\"one\"}\n").unwrap();
        let inspection = inspect(&path, "grok").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(MAX_BYTES + 1)
            .unwrap();
        assert_eq!(
            read(&path, "grok", &inspection.snapshot, 10)
                .unwrap()
                .items
                .len(),
            1
        );
        assert!(
            inspect(&path, "grok")
                .unwrap_err()
                .contains("record_too_large")
        );
    }

    #[test]
    fn compressed_codex_record_reads_visible_message() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout-1.jsonl.zst");
        let raw = b"{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"hello\"}]}}\n";
        std::fs::write(&path, zstd::encode_all(&raw[..], 1).unwrap()).unwrap();
        let inspection = inspect(&path, "codex").unwrap();
        assert_eq!(
            inspection.items[0].events,
            vec![ConversationEvent::MessageChunk {
                text: "hello".into()
            }]
        );
    }

    #[test]
    fn service_log_only_returns_relevant_masked_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.kdl.log.1");
        std::fs::write(&path, b"2026-01-01T00:00:00Z INFO unrelated\n2026-01-01T00:01:00Z ERROR daemon Bearer abcdefghijklmnop\n").unwrap();
        let inspection = inspect(&path, "world").unwrap();
        assert_eq!(inspection.items.len(), 1);
        assert_eq!(
            inspection.items[0].timestamp.as_deref(),
            Some("2026-01-01T00:01:00Z")
        );
        assert!(
            matches!(&inspection.items[0].events[0], ConversationEvent::Notice { message } if message.contains("[REDACTED]") && !message.contains("abcdefghijklmnop"))
        );
    }

    #[test]
    fn service_log_parses_kdl_v2_without_matching_service_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.kdl.log");
        let content = concat!(
            "info ts=\"2026-12-29T04:18:10.123Z\" service=\"vp-daemon\" target=\"vantage_point::rpc\" \"rpc process.wire_recv ok\"\n",
            "warn ts=\"2026-12-29T04:19:00.456Z\" service=\"vp-daemon\" target=\"vantage_point::rpc\" err=\"Bearer abcdefghijklmnop\" \"rpc process.board_update failed\"\n",
        );
        std::fs::write(&path, content).unwrap();
        let inspection = inspect(&path, "world").unwrap();
        assert_eq!(inspection.items.len(), 1);
        assert_eq!(
            inspection.items[0].timestamp.as_deref(),
            Some("2026-12-29T04:19:00.456Z")
        );
        assert!(
            matches!(&inspection.items[0].events[0], ConversationEvent::Notice { message } if message.contains("[REDACTED]") && !message.contains("abcdefghijklmnop"))
        );
    }

    #[test]
    fn bokka_operation_log_is_read_without_error_detail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bokka.jsonl");
        std::fs::write(&path, b"{\"timestamp\":\"2026-01-01T00:00:00Z\",\"component\":\"bokka\",\"operation\":\"pull\",\"outcome\":\"failed\",\"error\":\"private\"}\n").unwrap();
        let inspection = inspect(&path, "bokka").unwrap();
        assert_eq!(
            inspection.items[0].timestamp.as_deref(),
            Some("2026-01-01T00:00:00Z")
        );
        assert_eq!(
            inspection.items[0].events,
            vec![ConversationEvent::Notice {
                message: "bokka pull: failed".into()
            }]
        );
    }
}
