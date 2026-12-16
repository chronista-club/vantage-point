//! OpenCode の保存済み SQLite part を read-only transaction で読む。
use std::path::Path;

use sha2::{Digest, Sha256};

use super::{ObservationInspection, ObservationItem, ObservationPage, bounded_events};
use crate::conversation::event::ConversationEvent;

#[derive(serde::Serialize, serde::Deserialize)]
struct Cursor {
    session: String,
    file_id: String,
    upper: i64,
    next: i64,
    digest: String,
}

fn open(path: &Path) -> Result<rusqlite::Connection, String> {
    let db =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| format!("OpenCode DB を読めません: {e}"))?;
    db.execute_batch("BEGIN").map_err(|e| e.to_string())?;
    Ok(db)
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

pub(super) fn sessions(path: &Path) -> Result<Vec<String>, String> {
    if !path.is_file() {
        return Ok(vec![]);
    }
    let db = open(path)?;
    let mut query = db
        .prepare("SELECT id FROM session ORDER BY id LIMIT 2001")
        .map_err(|e| e.to_string())?;
    let rows = query
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| e.to_string())?;
    let sessions = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    if sessions.len() > 2000 {
        return Err("OpenCode session が多すぎます (2000 件超)".into());
    }
    Ok(sessions)
}

fn digest(db: &rusqlite::Connection, session: &str, upper: i64) -> Result<String, String> {
    let mut query = db.prepare("SELECT p.rowid, p.message_id, p.data, m.data FROM part p JOIN message m ON m.id = p.message_id WHERE p.session_id = ?1 AND p.rowid <= ?2 ORDER BY p.rowid")
        .map_err(|e| e.to_string())?;
    let rows = query
        .query_map((session, upper), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    let mut hash = Sha256::new();
    let mut total = 0;
    for row in rows {
        let (position, message, data, message_data) = row.map_err(|e| e.to_string())?;
        total += data.len() + message_data.len();
        if data.len() > 1024 * 1024 || message_data.len() > 1024 * 1024 || total > 128 * 1024 * 1024
        {
            return Err("record_too_large".into());
        }
        hash.update(position.to_le_bytes());
        hash.update((message.len() as u64).to_le_bytes());
        hash.update(message.as_bytes());
        hash.update((data.len() as u64).to_le_bytes());
        hash.update(data.as_bytes());
        hash.update((message_data.len() as u64).to_le_bytes());
        hash.update(message_data.as_bytes());
    }
    Ok(hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

pub(super) fn inspect(path: &Path, session: &str) -> Result<ObservationInspection, String> {
    let db = open(path)?;
    let exists: i64 = db
        .query_row(
            "SELECT count(*) FROM session WHERE id = ?1",
            [session],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    if exists != 1 {
        return Err("OpenCode session identity がありません".into());
    }
    let upper: i64 = db
        .query_row(
            "SELECT COALESCE(MAX(rowid), 0) FROM part WHERE session_id = ?1",
            [session],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    let cursor = Cursor {
        session: session.into(),
        file_id: file_id(path)?,
        upper,
        next: upper.saturating_add(1),
        digest: digest(&db, session, upper)?,
    };
    let snapshot = super::encode_json(&cursor)?;
    let page = read(path, session, &snapshot, 12)?;
    Ok(ObservationInspection {
        snapshot,
        items: page.items,
        coverage: page.coverage,
    })
}

pub(super) fn read(
    path: &Path,
    expected_session: &str,
    value: &str,
    limit: usize,
) -> Result<ObservationPage, String> {
    let cursor: Cursor = super::decode_json(value)?;
    if cursor.session != expected_session {
        return Err("snapshot_invalid: OpenCode session が target と一致しません".into());
    }
    if file_id(path)? != cursor.file_id {
        return Err("snapshot_invalid: OpenCode DB が置換されました".into());
    }
    let db = open(path)?;
    if digest(&db, &cursor.session, cursor.upper)? != cursor.digest {
        return Err("snapshot_invalid: 過去部分が変わりました".into());
    }
    if cursor.next > cursor.upper.saturating_add(1) || cursor.next < 0 {
        return Err("cursor が不正".into());
    }
    let mut query = db.prepare("SELECT p.rowid, m.data, p.data, p.time_created FROM part p JOIN message m ON m.id = p.message_id WHERE p.session_id = ?1 AND p.rowid <= ?2 AND p.rowid < ?3 ORDER BY p.rowid DESC LIMIT ?4")
        .map_err(|e| e.to_string())?;
    let rows = query
        .query_map(
            (
                &cursor.session,
                cursor.upper,
                cursor.next,
                limit.clamp(1, 100) as i64,
            ),
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                ))
            },
        )
        .map_err(|e| e.to_string())?;
    let mut items = Vec::new();
    let mut last = None;
    let mut response_bytes = 0;
    for row in rows {
        let (position, message, part, ts) = row.map_err(|e| e.to_string())?;
        let message: serde_json::Value = serde_json::from_str(&message).unwrap_or_default();
        let part: serde_json::Value = serde_json::from_str(&part).unwrap_or_default();
        let text = if part["type"] == "text" {
            part["text"].as_str()
        } else {
            None
        };
        let event = match (message["role"].as_str(), text) {
            (Some("user"), Some(text)) => {
                Some(ConversationEvent::UserMessage { text: text.into() })
            }
            (Some("assistant"), Some(text)) => {
                Some(ConversationEvent::MessageChunk { text: text.into() })
            }
            _ => None,
        };
        let (events, truncated) = bounded_events(position, event.into_iter().collect());
        let item = ObservationItem {
            source: path.display().to_string(),
            position,
            timestamp: ts.map(|ts| ts.to_string()),
            content_unavailable: events.is_empty(),
            events,
            truncated,
        };
        let bytes = serde_json::to_vec(&item).map_err(|e| e.to_string())?.len();
        if response_bytes + bytes > 48 * 1024 && !items.is_empty() {
            break;
        }
        response_bytes += bytes;
        items.push(item);
        last = Some(position);
    }
    let next_cursor = if let Some(position) = last.filter(|position| *position > 1) {
        Some(super::encode_json(&Cursor {
            next: position,
            ..cursor
        })?)
    } else {
        None
    };
    Ok(ObservationPage {
        items,
        next_cursor,
        coverage: vec!["OpenCode part: user/assistant text のみ。tool/reasoning 等は非公開".into()],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_change_invalidates_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opencode.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE session (id TEXT); CREATE TABLE message (id TEXT, data TEXT); CREATE TABLE part (session_id TEXT, message_id TEXT, data TEXT, time_created INTEGER); INSERT INTO session VALUES ('s1'); INSERT INTO message VALUES ('m1', '{\"role\":\"user\"}'); INSERT INTO part VALUES ('s1','m1','{\"type\":\"text\",\"text\":\"hello\"}',1);").unwrap();
        let inspection = inspect(&path, "s1").unwrap();
        assert!(
            read(&path, "s2", &inspection.snapshot, 10)
                .unwrap_err()
                .contains("snapshot_invalid")
        );
        assert_eq!(
            inspection.items[0].events,
            vec![ConversationEvent::UserMessage {
                text: "hello".into()
            }]
        );
        db.execute("UPDATE message SET data = '{\"role\":\"assistant\"}'", [])
            .unwrap();
        assert!(
            read(&path, "s1", &inspection.snapshot, 10)
                .unwrap_err()
                .contains("snapshot_invalid")
        );
    }
}
