use std::path::Path;

use base64::Engine;
use sha2::{Digest, Sha256};

use super::{ObservationInspection, ObservationItem, ObservationPage, decode_agy_step};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct Cursor {
    conversation: String,
    file_id: String,
    upper: i64,
    next: i64,
    digest: String,
}

const MAX_STEP_BYTES: i64 = 1024 * 1024;
const MAX_SNAPSHOT_BYTES: i64 = 128 * 1024 * 1024;

fn open(path: &Path) -> Result<rusqlite::Connection, String> {
    // WAL がある稼働中 DB はロック付き read-only で開く。WAL sidecar がない
    // 停止済み DB は SQLite の mode=ro が開けないため immutable view を使う。
    let has_wal = path.with_extension("db-wal").exists();
    let has_shm = path.with_extension("db-shm").exists();
    if has_wal != has_shm {
        return Err("agy record の WAL sidecar が不完全です。後で再取得してください".into());
    }
    let mut url =
        url::Url::from_file_path(path).map_err(|_| "agy record path が不正".to_string())?;
    url.query_pairs_mut().append_pair(
        if has_wal { "mode" } else { "immutable" },
        if has_wal { "ro" } else { "1" },
    );
    let db = rusqlite::Connection::open_with_flags(
        url.as_str(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )
    .map_err(|e| format!("agy record を読めません: {e}"))?;
    // identity / digest / page query は同一の SQLite read snapshot で評価する。
    db.execute_batch("BEGIN")
        .map_err(|e| format!("agy read transaction を開始できません: {e}"))?;
    Ok(db)
}

fn file_id(path: &Path) -> Result<String, String> {
    let meta =
        std::fs::metadata(path).map_err(|e| format!("snapshot_invalid: 記録がありません: {e}"))?;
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

fn verify_conversation(db: &rusqlite::Connection, conversation: &str) -> Result<(), String> {
    use rusqlite::OptionalExtension;
    let found: Option<String> = db
        .query_row(
            "SELECT cascade_id FROM trajectory_meta LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("agy identity を確認できません: {e}"))?;
    if found.as_deref() == Some(conversation) {
        Ok(())
    } else {
        Err("agy identity が指定会話と一致しません".into())
    }
}

fn digest(db: &rusqlite::Connection, upper: i64) -> Result<String, String> {
    let mut statement = db
        .prepare("SELECT idx, step_type, step_payload FROM steps WHERE idx <= ?1 ORDER BY idx")
        .map_err(|e| format!("agy snapshot を読めません: {e}"))?;
    let mut rows = statement
        .query([upper])
        .map_err(|e| format!("agy snapshot を読めません: {e}"))?;
    let mut hash = Sha256::new();
    while let Some(row) = rows
        .next()
        .map_err(|e| format!("agy snapshot を読めません: {e}"))?
    {
        let idx: i64 = row.get(0).map_err(|e| e.to_string())?;
        let step_type: i64 = row.get(1).map_err(|e| e.to_string())?;
        let payload: Vec<u8> = row.get(2).map_err(|e| e.to_string())?;
        hash.update(idx.to_le_bytes());
        hash.update(step_type.to_le_bytes());
        hash.update((payload.len() as u64).to_le_bytes());
        hash.update(&payload);
    }
    Ok(hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn validate_bounds(db: &rusqlite::Connection, upper: i64) -> Result<(), String> {
    let (max_step, total): (i64, i64) = db
        .query_row(
            "SELECT COALESCE(MAX(length(step_payload)), 0), COALESCE(SUM(length(step_payload)), 0) FROM steps WHERE idx <= ?1",
            [upper],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| format!("agy record のサイズを確認できません: {e}"))?;
    if max_step > MAX_STEP_BYTES || total > MAX_SNAPSHOT_BYTES {
        return Err(format!(
            "agy record_too_large: step {max_step} bytes / snapshot {total} bytes"
        ));
    }
    Ok(())
}

fn encode(cursor: &Cursor) -> Result<String, String> {
    let json = serde_json::to_vec(cursor).map_err(|e| e.to_string())?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json))
}

fn decode(value: &str) -> Result<Cursor, String> {
    let json = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|_| "cursor が不正".to_string())?;
    serde_json::from_slice(&json).map_err(|_| "cursor が不正".to_string())
}

pub(super) fn inspect(path: &Path, conversation: &str) -> Result<ObservationInspection, String> {
    let db = open(path)?;
    verify_conversation(&db, conversation)?;
    let upper: i64 = db
        .query_row("SELECT COALESCE(MAX(idx), -1) FROM steps", [], |row| {
            row.get(0)
        })
        .map_err(|e| format!("agy record を読めません: {e}"))?;
    validate_bounds(&db, upper)?;
    let cursor = Cursor {
        conversation: conversation.to_string(),
        file_id: file_id(path)?,
        upper,
        next: upper.saturating_add(1),
        digest: digest(&db, upper)?,
    };
    let snapshot = encode(&cursor)?;
    let page = read(path, &snapshot, 12)?;
    Ok(ObservationInspection {
        snapshot,
        items: page.items,
        coverage: page.coverage,
    })
}

pub(super) fn read(path: &Path, cursor: &str, limit: usize) -> Result<ObservationPage, String> {
    let cursor = decode(cursor)?;
    if file_id(path)? != cursor.file_id {
        return Err("snapshot_invalid: 記録が置換されました".into());
    }
    let db = open(path)?;
    verify_conversation(&db, &cursor.conversation).map_err(|e| format!("snapshot_invalid: {e}"))?;
    validate_bounds(&db, cursor.upper)?;
    if digest(&db, cursor.upper)? != cursor.digest {
        return Err("snapshot_invalid: 記録の過去部分が変わりました".into());
    }
    let limit = limit.clamp(1, 100);
    let mut statement = db
        .prepare("SELECT idx, step_type, step_payload FROM steps WHERE idx <= ?1 AND idx < ?2 ORDER BY idx DESC LIMIT ?3")
        .map_err(|e| format!("agy record を読めません: {e}"))?;
    let rows = statement
        .query_map((cursor.upper, cursor.next, limit as i64), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Vec<u8>>(2)?,
            ))
        })
        .map_err(|e| format!("agy record を読めません: {e}"))?;
    let mut items = Vec::new();
    let mut last = None;
    let mut response_bytes = 0;
    let mut unavailable = 0;
    for row in rows {
        let (position, kind, payload) = row.map_err(|e| e.to_string())?;
        let (events, truncated) = super::bounded_events(position, decode_agy_step(kind, &payload));
        let content_unavailable = events.is_empty();
        let item = ObservationItem {
            source: path.display().to_string(),
            position,
            timestamp: None,
            events,
            truncated,
            content_unavailable,
        };
        let bytes = serde_json::to_vec(&item).map_err(|e| e.to_string())?.len();
        if response_bytes + bytes > 48 * 1024 && !items.is_empty() {
            break;
        }
        response_bytes += bytes;
        if content_unavailable {
            unavailable += 1;
        }
        items.push(item);
        last = Some(position);
    }
    let next_cursor = match last {
        Some(position) if position > 0 => encode(&Cursor {
            next: position,
            ..cursor
        })
        .map(Some)?,
        _ => None,
    };
    Ok(ObservationPage {
        items,
        next_cursor,
        coverage: vec![format!(
            "agy native steps: type 14/15/132 の可視 field のみ。非公開または未解釈: {unavailable} step"
        )],
    })
}
