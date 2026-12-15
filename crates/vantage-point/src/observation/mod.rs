//! 保存済み記録だけを読む。engine / pane の起動経路は依存させない。

use std::sync::LazyLock;

use crate::conversation::event::ConversationEvent;
use base64::Engine;

mod agy;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ObservationItem {
    pub source: String,
    pub position: i64,
    pub timestamp: Option<String>,
    pub events: Vec<ConversationEvent>,
    pub truncated: bool,
    pub content_unavailable: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ObservationPage {
    pub items: Vec<ObservationItem>,
    pub next_cursor: Option<String>,
    pub coverage: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ObservationInspection {
    pub snapshot: String,
    pub items: Vec<ObservationItem>,
    pub coverage: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ObservationTarget {
    pub id: String,
    pub repo: String,
    pub lane: String,
    pub session: u32,
    pub engine: String,
    pub conversation: Option<String>,
    pub source: Option<String>,
    pub availability: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ObservationList {
    pub targets: Vec<ObservationTarget>,
    pub next_cursor: Option<String>,
}

pub fn list_page(cursor: Option<&str>, limit: usize) -> Result<ObservationList, String> {
    let targets = list()?;
    let start = match cursor {
        Some(cursor) => targets
            .iter()
            .position(|target| target.id == cursor)
            .map(|index| index + 1)
            .ok_or_else(|| "list cursor が失効しました".to_string())?,
        None => 0,
    };
    let has_more = targets.len() > start.saturating_add(limit.clamp(1, 100));
    let page: Vec<_> = targets
        .into_iter()
        .skip(start)
        .take(limit.clamp(1, 100))
        .collect();
    let next_cursor = if has_more {
        page.last().map(|target| target.id.clone())
    } else {
        None
    };
    Ok(ObservationList {
        targets: page,
        next_cursor,
    })
}

pub fn list() -> Result<Vec<ObservationTarget>, String> {
    let mut targets = list_in(&crate::config::vp_state_dir(), &home_dir()?)?;
    targets.push(ObservationTarget {
        id: "service:bokka".into(),
        repo: "world".into(),
        lane: "service".into(),
        session: 0,
        engine: "bokka".into(),
        conversation: None,
        source: None,
        availability: "no_conversation".into(),
    });
    Ok(targets)
}

pub fn inspect(target_id: &str) -> Result<ObservationInspection, String> {
    inspect_in(&crate::config::vp_state_dir(), &home_dir()?, target_id)
}

pub fn read(snapshot: &str, limit: usize) -> Result<ObservationPage, String> {
    read_in(
        &crate::config::vp_state_dir(),
        &home_dir()?,
        snapshot,
        limit,
    )
}

/// Unison observation channel の薄い dispatcher。CLI/MCP と同じ reader を使う。
pub fn dispatch(method: &str, payload: &serde_json::Value) -> Result<serde_json::Value, String> {
    match method {
        "list" => serde_json::to_value(list_page(
            payload["cursor"].as_str(),
            payload["limit"].as_u64().unwrap_or(50) as usize,
        )?),
        "inspect" => serde_json::to_value(inspect(
            payload["target"].as_str().ok_or("target がありません")?,
        )?),
        "read" => serde_json::to_value(read(
            payload["snapshot"]
                .as_str()
                .ok_or("snapshot がありません")?,
            payload["limit"].as_u64().unwrap_or(20) as usize,
        )?),
        _ => return Err(format!("不明な observation method: {method}")),
    }
    .map_err(|e| e.to_string())
}

fn home_dir() -> Result<std::path::PathBuf, String> {
    dirs::home_dir().ok_or_else(|| "HOME がありません".into())
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct TargetKey {
    repo: String,
    lane: String,
    session: u32,
    engine: String,
    conversation: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct SnapshotEnvelope {
    target: String,
    record: String,
}

fn encode_json<T: serde::Serialize>(value: &T) -> Result<String, String> {
    let bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

fn decode_json<T: serde::de::DeserializeOwned>(value: &str) -> Result<T, String> {
    if value.len() > 4096 {
        return Err("cursor が長すぎます".into());
    }
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|_| "cursor が不正".to_string())?;
    serde_json::from_slice(&bytes).map_err(|_| "cursor が不正".to_string())
}

fn valid_record_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn source_path(home: &std::path::Path, target: &ObservationTarget) -> Option<std::path::PathBuf> {
    let id = target.conversation.as_deref()?;
    if !valid_record_id(id) {
        return None;
    }
    match target.engine.as_str() {
        "agy" => Some(
            home.join(".gemini/antigravity-cli/conversations")
                .join(format!("{id}.db")),
        ),
        _ => None,
    }
}

fn list_in(
    state: &std::path::Path,
    home: &std::path::Path,
) -> Result<Vec<ObservationTarget>, String> {
    let dir = state.join("conversation_sessions");
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("session registry を列挙できません: {e}")),
    };
    let mut targets = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str().and_then(|name| name.strip_suffix(".json")) else {
            continue;
        };
        let Some((repo, lane)) = name.split_once("__") else {
            continue;
        };
        let raw = match std::fs::read(entry.path()) {
            Ok(raw) => raw,
            Err(_) => continue,
        };
        let registry: crate::lane::session_registry::SessionRegistry =
            match serde_json::from_slice(&raw) {
                Ok(registry) => registry,
                Err(_) => continue,
            };
        for session in registry.sessions {
            let key = TargetKey {
                repo: repo.to_string(),
                lane: lane.to_string(),
                session: session.key,
                engine: session.agent,
                conversation: session.conversation,
            };
            let id = encode_json(&key)?;
            let mut target = ObservationTarget {
                id,
                repo: key.repo,
                lane: key.lane,
                session: key.session,
                engine: key.engine,
                conversation: key.conversation,
                source: None,
                availability: "unsupported".into(),
            };
            if let Some(path) = source_path(home, &target) {
                target.source = Some(path.display().to_string());
                target.availability = if path.is_file() {
                    "readable"
                } else {
                    "missing"
                }
                .into();
            } else if target.conversation.is_none() {
                target.availability = "no_conversation_id".into();
            }
            targets.push(target);
        }
    }
    // availability は作業中に変わる。ページ cursor の順序は identity だけで固定する。
    targets.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(targets)
}

fn inspect_in(
    state: &std::path::Path,
    home: &std::path::Path,
    target_id: &str,
) -> Result<ObservationInspection, String> {
    let target = list_in(state, home)?
        .into_iter()
        .find(|target| target.id == target_id)
        .ok_or_else(|| "target identity が現在の registry にありません".to_string())?;
    let path = source_path(home, &target)
        .ok_or_else(|| format!("{} の native reader は未対応", target.engine))?;
    let mut inspection = inspect_agy_in(&path, target.conversation.as_deref().unwrap_or_default())?;
    inspection.snapshot = encode_json(&SnapshotEnvelope {
        target: target_id.into(),
        record: inspection.snapshot,
    })?;
    Ok(inspection)
}

fn read_in(
    state: &std::path::Path,
    home: &std::path::Path,
    snapshot: &str,
    limit: usize,
) -> Result<ObservationPage, String> {
    let envelope: SnapshotEnvelope = decode_json(snapshot)?;
    let target = list_in(state, home)?
        .into_iter()
        .find(|target| target.id == envelope.target)
        .ok_or_else(|| "snapshot_invalid: target identity が変わりました".to_string())?;
    let path = source_path(home, &target)
        .ok_or_else(|| "snapshot_invalid: 出典がありません".to_string())?;
    let mut page = read_agy_in(&path, &envelope.record, limit)?;
    if let Some(next) = page.next_cursor.take() {
        page.next_cursor = Some(encode_json(&SnapshotEnvelope {
            target: envelope.target,
            record: next,
        })?);
    }
    Ok(page)
}

fn inspect_agy_in(
    path: &std::path::Path,
    conversation: &str,
) -> Result<ObservationInspection, String> {
    agy::inspect(path, conversation)
}

fn read_agy_in(
    path: &std::path::Path,
    cursor: &str,
    limit: usize,
) -> Result<ObservationPage, String> {
    agy::read(path, cursor, limit)
}

/// agy trajectory の wire field を位置で読む。既知の可視 field だけを許可し、
/// assistant field 20.3（内部推論）や要約 step 23 は通さない。
fn decode_agy_step(step_type: i64, payload: &[u8]) -> Vec<ConversationEvent> {
    match step_type {
        14 => text_field(payload, &[19, 2])
            .map(|text| ConversationEvent::UserMessage {
                text: mask_known_secrets(&text),
            })
            .into_iter()
            .collect(),
        15 => text_field(payload, &[20, 1])
            .map(|text| ConversationEvent::MessageChunk {
                text: mask_known_secrets(&text),
            })
            .into_iter()
            .collect(),
        132 => {
            let Some(tool) = bytes_field(payload, 140) else {
                return Vec::new();
            };
            let mut attrs = std::collections::HashMap::new();
            for entry in repeated_bytes_field(tool, 1) {
                if let (Some(key), Some(value)) = (text_field(entry, &[1]), text_field(entry, &[2]))
                {
                    attrs.insert(key, value);
                }
            }
            let Some(name) = attrs.get("ToolName") else {
                return Vec::new();
            };
            let name = match attrs.get("ServerName") {
                Some(server) => format!("{server}/{name}"),
                None => name.clone(),
            };
            let name = mask_known_secrets(&name);
            let input = attrs
                .get("Arguments")
                .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
                .unwrap_or_else(|| {
                    serde_json::Value::String(attrs.get("Arguments").cloned().unwrap_or_default())
                });
            let input = mask_json(input);
            let id = "agy-tool".to_string();
            let mut events = vec![ConversationEvent::ToolCall {
                id: id.clone(),
                name,
                input,
            }];
            if let Some(result) = bytes_field(tool, 2).and_then(|r| text_field(r, &[1])) {
                events.push(ConversationEvent::ToolCallUpdate {
                    tool_use_id: id,
                    content: mask_result(&result),
                    is_error: false,
                });
            }
            events
        }
        _ => Vec::new(),
    }
}

fn bounded_events(position: i64, events: Vec<ConversationEvent>) -> (Vec<ConversationEvent>, bool) {
    let mut clipped = false;
    let events = events
        .into_iter()
        .map(|event| match event {
            ConversationEvent::UserMessage { text } => ConversationEvent::UserMessage {
                text: clip(text, &mut clipped),
            },
            ConversationEvent::MessageChunk { text } => ConversationEvent::MessageChunk {
                text: clip(text, &mut clipped),
            },
            ConversationEvent::ToolCall { name, input, .. } => {
                let rendered = input.to_string();
                let input = if rendered.len() > 8192 {
                    serde_json::Value::String(clip(rendered, &mut clipped))
                } else {
                    input
                };
                ConversationEvent::ToolCall {
                    id: format!("agy:{position}"),
                    name: clip(name, &mut clipped),
                    input,
                }
            }
            ConversationEvent::ToolCallUpdate {
                content, is_error, ..
            } => ConversationEvent::ToolCallUpdate {
                tool_use_id: format!("agy:{position}"),
                content: clip(content, &mut clipped),
                is_error,
            },
            other => other,
        })
        .collect();
    (events, clipped)
}

fn clip(text: String, truncated: &mut bool) -> String {
    if text.len() <= 8192 {
        return text;
    }
    let mut end = 8192;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    *truncated = true;
    format!(
        "{}\n[TRUNCATED: source item exceeds 8192 bytes]",
        &text[..end]
    )
}

fn mask_known_secrets(text: &str) -> String {
    static RULES: LazyLock<Vec<regex::Regex>> = LazyLock::new(|| {
        [
            r"(?i)Bearer\s+[A-Za-z0-9._~+/-]{8,}",
            r"\b(?:sk-|ghp_|github_pat_|xoxb-|xoxp-|AIza)[A-Za-z0-9_-]{12,}\b",
            r#"(?i)["'](?:api[_-]?key|private[_-]?key|access[_-]?token|token|secret|password|authorization|credential)["']\s*:\s*["']?[^"'\s,;}]+"#,
            r"(?i)(?:api[_-]?key|access[_-]?token|secret|password)\s*[:=]\s*[^\s,;}]{8,}",
        ]
        .into_iter()
        .map(|rule| regex::Regex::new(rule).expect("constant regex"))
        .collect()
    });
    RULES.iter().fold(text.to_string(), |masked, rule| {
        rule.replace_all(&masked, "[REDACTED]").into_owned()
    })
}

fn mask_result(text: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(value @ (serde_json::Value::Object(_) | serde_json::Value::Array(_))) => {
            mask_json(value).to_string()
        }
        _ => mask_known_secrets(text),
    }
}

fn mask_json(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::String(s) => serde_json::Value::String(mask_known_secrets(&s)),
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(mask_json).collect())
        }
        serde_json::Value::Object(items) => serde_json::Value::Object(
            items
                .into_iter()
                .map(|(key, value)| {
                    let lower = key.to_ascii_lowercase();
                    let value = if [
                        "token",
                        "secret",
                        "password",
                        "api_key",
                        "apikey",
                        "authorization",
                        "private_key",
                        "credential",
                    ]
                    .iter()
                    .any(|name| lower.contains(name))
                    {
                        serde_json::Value::String("[REDACTED]".into())
                    } else {
                        mask_json(value)
                    };
                    (mask_known_secrets(&key), value)
                })
                .collect(),
        ),
        other => other,
    }
}

fn text_field(bytes: &[u8], path: &[u64]) -> Option<String> {
    let (&first, rest) = path.split_first()?;
    let value = bytes_field(bytes, first)?;
    if rest.is_empty() {
        std::str::from_utf8(value).ok().map(str::to_string)
    } else {
        text_field(value, rest)
    }
}

fn bytes_field(bytes: &[u8], number: u64) -> Option<&[u8]> {
    repeated_bytes_field(bytes, number).next()
}

fn repeated_bytes_field(bytes: &[u8], number: u64) -> impl Iterator<Item = &[u8]> {
    wire_fields(bytes)
        .into_iter()
        .filter(move |(field, _)| *field == number)
        .map(|(_, value)| value)
}

/// wire type 2 だけを返す。未知の field と壊れた末尾は無視する。
fn wire_fields(bytes: &[u8]) -> Vec<(u64, &[u8])> {
    let mut cursor = 0;
    let mut found = Vec::new();
    while cursor < bytes.len() {
        let Some(key) = read_varint(bytes, &mut cursor) else {
            break;
        };
        let (field, kind) = (key >> 3, key & 7);
        if field == 0 {
            break;
        }
        match kind {
            0 => {
                if read_varint(bytes, &mut cursor).is_none() {
                    break;
                }
            }
            1 => {
                if !skip(bytes, &mut cursor, 8) {
                    break;
                }
            }
            2 => {
                let Some(length) =
                    read_varint(bytes, &mut cursor).and_then(|v| usize::try_from(v).ok())
                else {
                    break;
                };
                let Some(end) = cursor.checked_add(length).filter(|end| *end <= bytes.len()) else {
                    break;
                };
                found.push((field, &bytes[cursor..end]));
                cursor = end;
            }
            5 => {
                if !skip(bytes, &mut cursor, 4) {
                    break;
                }
            }
            _ => break,
        }
    }
    found
}

fn skip(bytes: &[u8], cursor: &mut usize, count: usize) -> bool {
    match cursor.checked_add(count).filter(|end| *end <= bytes.len()) {
        Some(end) => {
            *cursor = end;
            true
        }
        None => false,
    }
}

fn read_varint(bytes: &[u8], cursor: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..=63).step_by(7) {
        let byte = *bytes.get(*cursor)?;
        *cursor += 1;
        value |= u64::from(byte & 127) << shift;
        if byte & 128 == 0 {
            return Some(value);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(number: u64, value: &[u8]) -> Vec<u8> {
        let mut out = varint(number << 3 | 2);
        out.extend(varint(value.len() as u64));
        out.extend(value);
        out
    }

    fn varint(mut value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        while value >= 128 {
            out.push((value as u8 & 127) | 128);
            value >>= 7;
        }
        out.push(value as u8);
        out
    }

    // Memory: mem_1Ci37fbsHDP6MmFxyGiGg7
    #[test]
    fn agy_visible_fields_exclude_private_reasoning() {
        let user = field(19, &field(2, b"user instruction"));
        assert_eq!(
            decode_agy_step(14, &user),
            vec![ConversationEvent::UserMessage {
                text: "user instruction".into()
            }]
        );
        let mut assistant = field(1, b"visible answer");
        assistant.extend(field(3, b"private reasoning"));
        assert_eq!(
            decode_agy_step(15, &field(20, &assistant)),
            vec![ConversationEvent::MessageChunk {
                text: "visible answer".into()
            }]
        );
    }

    #[test]
    fn agy_tool_args_and_result_use_common_event_pair() {
        let mut tool = Vec::new();
        for (key, value) in [
            ("ServerName", "demo"),
            ("ToolName", "read"),
            ("Arguments", "{\"path\":\"a\"}"),
        ] {
            let mut entry = field(1, key.as_bytes());
            entry.extend(field(2, value.as_bytes()));
            tool.extend(field(1, &entry));
        }
        tool.extend(field(2, &field(1, b"log output")));
        let events = decode_agy_step(132, &field(140, &tool));
        assert!(
            matches!(events.first(), Some(ConversationEvent::ToolCall { name, .. }) if name == "demo/read")
        );
        assert!(
            matches!(events.get(1), Some(ConversationEvent::ToolCallUpdate { content, .. }) if content == "log output")
        );
    }

    #[test]
    fn known_secrets_are_masked_in_nested_text() {
        let text = "authorization: Bearer abcdef1234567890\napi_key=sk-abcdefghijklmnopqrstuvwxyz";
        let masked = mask_known_secrets(text);
        assert!(!masked.contains("abcdef1234567890"));
        assert!(!masked.contains("sk-abcdefghijklmnopqrstuvwxyz"));
        assert!(masked.contains("[REDACTED]"));
        let json =
            mask_known_secrets(r#"{"password":"hunterhunter","api_key":"abcdefgh12345678"}"#);
        assert!(!json.contains("hunterhunter"));
        assert!(!json.contains("abcdefgh12345678"));
        let result =
            mask_result(r#"{"token":"plainvalue123456789","private_key":"secretmaterial"}"#);
        assert!(!result.contains("plainvalue123456789"));
        assert!(!result.contains("secretmaterial"));
        let key = mask_result(r#"{"ghp_abcdefghijklmnop":1}"#);
        assert!(!key.contains("ghp_abcdefghijklmnop"));
    }

    #[test]
    fn agy_snapshot_stays_fixed_on_append_and_rejects_rewritten_history() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("record.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER NOT NULL, step_payload BLOB NOT NULL); CREATE TABLE trajectory_meta (trajectory_id TEXT, cascade_id TEXT);").unwrap();
        db.execute(
            "INSERT INTO trajectory_meta VALUES ('run-1','conversation-1')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO steps VALUES (1,14,?1)",
            [field(19, &field(2, b"first"))],
        )
        .unwrap();
        db.execute(
            "INSERT INTO steps VALUES (2,15,?1)",
            [field(20, &field(1, b"answer"))],
        )
        .unwrap();

        let inspection = inspect_agy_in(&path, "conversation-1").unwrap();
        assert!(inspection.items.iter().any(|i| i.events
            == vec![ConversationEvent::MessageChunk {
                text: "answer".into()
            }]));
        db.execute(
            "INSERT INTO steps VALUES (3,14,?1)",
            [field(19, &field(2, b"newer"))],
        )
        .unwrap();
        let page = read_agy_in(&path, &inspection.snapshot, 10).unwrap();
        assert!(
            !page.items.iter().any(|i| i.position == 3),
            "追記は snapshot に入らない"
        );

        db.execute(
            "UPDATE steps SET step_payload=?1 WHERE idx=1",
            [field(19, &field(2, b"changed"))],
        )
        .unwrap();
        assert!(
            read_agy_in(&path, &inspection.snapshot, 10)
                .unwrap_err()
                .contains("snapshot_invalid")
        );
    }

    #[test]
    fn agy_snapshot_rejects_different_conversation() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("record.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER NOT NULL, step_payload BLOB NOT NULL); CREATE TABLE trajectory_meta (trajectory_id TEXT, cascade_id TEXT);").unwrap();
        db.execute(
            "INSERT INTO trajectory_meta VALUES ('run-1','conversation-1')",
            [],
        )
        .unwrap();
        assert!(
            inspect_agy_in(&path, "conversation-2")
                .unwrap_err()
                .contains("identity")
        );
    }

    #[test]
    fn agy_inspect_reads_uncheckpointed_wal_steps() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("active.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER NOT NULL, step_payload BLOB NOT NULL); CREATE TABLE trajectory_meta (cascade_id TEXT); INSERT INTO trajectory_meta VALUES ('conversation-1');").unwrap();
        db.execute(
            "INSERT INTO steps VALUES (1,14,?1)",
            [field(19, &field(2, b"in WAL"))],
        )
        .unwrap();
        let inspection = inspect_agy_in(&path, "conversation-1").unwrap();
        assert!(inspection.items.iter().any(|item| item.events
            == vec![ConversationEvent::UserMessage {
                text: "in WAL".into()
            }]));
    }

    #[test]
    fn agy_inspect_reads_stopped_wal_without_sidecars() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("stopped.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER NOT NULL, step_payload BLOB NOT NULL); CREATE TABLE trajectory_meta (cascade_id TEXT); INSERT INTO trajectory_meta VALUES ('conversation-1');").unwrap();
        db.execute(
            "INSERT INTO steps VALUES (1,14,?1)",
            [field(19, &field(2, b"saved"))],
        )
        .unwrap();
        db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
        drop(db);
        for sidecar in [path.with_extension("db-wal"), path.with_extension("db-shm")] {
            if sidecar.exists() {
                std::fs::remove_file(sidecar).unwrap();
            }
        }
        assert!(!path.with_extension("db-wal").exists());
        let inspection = inspect_agy_in(&path, "conversation-1").unwrap();
        assert!(inspection.items.iter().any(|item| item.events
            == vec![ConversationEvent::UserMessage {
                text: "saved".into()
            }]));
        assert!(
            !path.with_extension("db-wal").exists(),
            "観測で sidecar を作らない"
        );
    }

    #[test]
    fn agy_rejects_oversized_step_before_reading_blob() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("large.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER NOT NULL, step_payload BLOB NOT NULL); CREATE TABLE trajectory_meta (cascade_id TEXT); INSERT INTO trajectory_meta VALUES ('conversation-1');").unwrap();
        db.execute(
            "INSERT INTO steps VALUES (1,14,?1)",
            [vec![0u8; 1024 * 1024 + 1]],
        )
        .unwrap();
        assert!(
            inspect_agy_in(&path, "conversation-1")
                .unwrap_err()
                .contains("record_too_large")
        );
    }

    #[test]
    fn agy_uninterpreted_steps_remain_visible_as_coverage() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("unknown.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER NOT NULL, step_payload BLOB NOT NULL); CREATE TABLE trajectory_meta (cascade_id TEXT); INSERT INTO trajectory_meta VALUES ('conversation-1');").unwrap();
        db.execute(
            "INSERT INTO steps VALUES (1,23,?1)",
            [b"private".as_slice()],
        )
        .unwrap();
        let inspection = inspect_agy_in(&path, "conversation-1").unwrap();
        assert_eq!(inspection.items.len(), 1);
        assert!(inspection.items[0].content_unavailable);
        assert!(inspection.items[0].events.is_empty());
        assert!(inspection.coverage[0].contains("1 step"));
    }

    #[test]
    fn target_registry_is_read_without_spawning_and_cursor_rejects_reassignment() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let home = tmp.path().join("home");
        let registry = state.join("conversation_sessions");
        std::fs::create_dir_all(&registry).unwrap();
        let path = registry.join("creo-ui__lead.json");
        let write_registry = |conversation: &str| {
            std::fs::write(&path, format!(
            r#"{{"root":1,"focused":1,"next":2,"sessions":[{{"key":1,"agent":"agy","mode":"gui","conversation":"{conversation}"}}]}}"#
        )).unwrap()
        };
        write_registry("conversation-1");
        let source = home.join(".gemini/antigravity-cli/conversations/conversation-1.db");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        let db = rusqlite::Connection::open(&source).unwrap();
        db.execute_batch("CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER NOT NULL, step_payload BLOB NOT NULL); CREATE TABLE trajectory_meta (trajectory_id TEXT, cascade_id TEXT);").unwrap();
        db.execute(
            "INSERT INTO trajectory_meta VALUES ('run-1','conversation-1')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO steps VALUES (1,14,?1)",
            [field(19, &field(2, b"instruction"))],
        )
        .unwrap();

        let targets = list_in(&state, &home).unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].availability, "readable");
        let inspection = inspect_in(&state, &home, &targets[0].id).unwrap();
        assert!(inspection.items.iter().any(|i| i.position == 1));
        write_registry("conversation-2");
        assert!(
            read_in(&state, &home, &inspection.snapshot, 10)
                .unwrap_err()
                .contains("snapshot_invalid")
        );
    }

    #[test]
    fn large_tool_log_is_bounded_and_marked() {
        let (events, truncated) = bounded_events(
            7,
            vec![ConversationEvent::ToolCallUpdate {
                tool_use_id: "old".into(),
                content: "あ".repeat(10_000),
                is_error: false,
            }],
        );
        assert!(truncated);
        assert!(
            matches!(&events[0], ConversationEvent::ToolCallUpdate { tool_use_id, content, .. }
            if tool_use_id == "agy:7" && content.len() < 8300 && content.contains("[TRUNCATED"))
        );
    }
}
