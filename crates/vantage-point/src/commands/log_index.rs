//! 派生 SQLite 索引（`${XDG_CACHE_HOME:-~/.cache}/chronista/log-index.sqlite`）。
//!
//! - 本体 SurrealDB とは完全に非依存（`rusqlite` を利用時だけ開く）。
//! - `*.kdl.log*`（File SoT）から `(dev, ino, offset)` + 先頭ハッシュで増分取り込みを行う。
//! - 削除・破損・スキーマ版不一致時は自動再構築し、ディスク SQLite が開けない環境では
//!   stderr に 1 行警告を出してインメモリ SQLite へフォールバックする。

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use rusqlite::{Connection, ErrorCode, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use sha2::{Digest, Sha256};

const SCHEMA_VERSION: i64 = 1;
/// `PRAGMA application_id` マーカー（`"VPLI"`）— 明示 `--index` へ渡された無関係ファイルの誤破壊を防ぐ。
const LOG_INDEX_APP_ID: i32 = 0x5650_4C49;
const BUSY_TIMEOUT: Duration = Duration::from_millis(2500);
const WAL_INIT_RETRIES: usize = 5;
const READ_BUF_BYTES: usize = 64 * 1024;
const HEAD_HASH_MAX_BYTES: usize = 512;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SyncSummary {
    pub index_path: String,
    pub files_checked: usize,
    pub files_read: usize,
    pub bytes_ingested: u64,
    pub events_ingested: u64,
    pub rebuilt: bool,
    pub fallback_in_memory: bool,
}

#[derive(Debug, Clone)]
struct ExistingCursor {
    path: String,
    service: String,
    offset: u64,
    head_len: usize,
    head_hash: Vec<u8>,
}

#[derive(Debug, Clone)]
struct DiscoveredFile {
    path: PathBuf,
    service: String,
    stream_id: String,
    ino: Option<i64>,
}

/// `--index` 未指定かつ `--dir` 指定時は、既定の `log-index.sqlite` を汚さないようパスハッシュで分離する。
#[must_use]
pub(crate) fn resolve_index_path(
    explicit_index: Option<&Path>,
    explicit_log_dir: Option<&Path>,
) -> PathBuf {
    if let Some(p) = explicit_index {
        return p.to_path_buf();
    }
    if let Some(custom_dir) = explicit_log_dir {
        let norm = dunce::canonicalize(custom_dir).unwrap_or_else(|_| custom_dir.to_path_buf());
        let digest = Sha256::digest(norm.to_string_lossy().as_bytes());
        let mut hex = String::with_capacity(16);
        for b in &digest[..8] {
            use std::fmt::Write as _;
            let _ = write!(hex, "{b:02x}");
        }
        return vp_paths::kdl_log::chronista_cache_dir().join(format!("log-index-{hex}.sqlite"));
    }
    vp_paths::kdl_log::chronista_log_index_file()
}

#[cfg(test)]
pub(crate) fn open_and_sync(
    index_path: &Path,
    log_dir: &Path,
    services: &[String],
    explicit_dir: bool,
) -> Result<(Connection, SyncSummary)> {
    open_and_sync_with_policy(index_path, log_dir, services, explicit_dir, false)
}

pub(crate) fn open_and_sync_with_policy(
    index_path: &Path,
    log_dir: &Path,
    services: &[String],
    explicit_dir: bool,
    protect_foreign: bool,
) -> Result<(Connection, SyncSummary)> {
    // SQLite を開く前にログディレクトリ指定を検証する（`vp logs --dir /missing` と同じ契約）。
    let chains = super::logs::discover_service_files(log_dir, services, explicit_dir)?;
    let log_dir_key = dunce::canonicalize(log_dir)
        .unwrap_or_else(|_| log_dir.to_path_buf())
        .to_string_lossy()
        .into_owned();

    if protect_foreign {
        verify_not_foreign_file(index_path)?;
    }

    match try_open_and_sync_disk(
        index_path,
        &log_dir_key,
        log_dir,
        &chains,
        services,
        explicit_dir,
    ) {
        Ok(ok) => Ok(ok),
        Err(err) => {
            eprintln!("⚠ log-index sqlite fallback (in-memory): {err}");
            open_in_memory_and_sync(&log_dir_key, log_dir, &chains, services, explicit_dir)
        }
    }
}

/// 集計クエリ実行中に内部ページ破損が見つかった時、1 回だけディスク索引を作り直して再同期する。
pub(crate) fn rebuild_and_resync(
    index_path: &Path,
    log_dir: &Path,
    services: &[String],
    explicit_dir: bool,
) -> Result<(Connection, SyncSummary)> {
    let chains = super::logs::discover_service_files(log_dir, services, explicit_dir)?;
    let log_dir_key = dunce::canonicalize(log_dir)
        .unwrap_or_else(|_| log_dir.to_path_buf())
        .to_string_lossy()
        .into_owned();

    remove_sqlite_with_sidecars(index_path);
    match try_open_and_sync_disk(
        index_path,
        &log_dir_key,
        log_dir,
        &chains,
        services,
        explicit_dir,
    ) {
        Ok((conn, mut summary)) => {
            summary.rebuilt = true;
            Ok((conn, summary))
        }
        Err(err) => {
            eprintln!("⚠ log-index sqlite rebuild fallback (in-memory): {err}");
            open_in_memory_and_sync(&log_dir_key, log_dir, &chains, services, explicit_dir)
        }
    }
}

fn open_in_memory_and_sync(
    log_dir_key: &str,
    log_dir: &Path,
    chains: &[Vec<PathBuf>],
    services: &[String],
    explicit_dir: bool,
) -> Result<(Connection, SyncSummary)> {
    let mut mem = Connection::open_in_memory().context("in-memory sqlite open 失敗")?;
    mem.execute_batch("PRAGMA foreign_keys = ON;")?;
    create_schema(&mem)?;
    mem.execute(
        "INSERT INTO meta (schema_version, log_dir) VALUES (?1, ?2)",
        params![SCHEMA_VERSION, log_dir_key],
    )?;
    let mut summary = sync_chains_with_retry(&mut mem, log_dir, chains, services, explicit_dir)?;
    summary.index_path = ":memory:".to_string();
    summary.rebuilt = true;
    summary.fallback_in_memory = true;
    Ok((mem, summary))
}

fn verify_not_foreign_file(index_path: &Path) -> Result<()> {
    let Ok(meta) = fs::metadata(index_path) else {
        return Ok(());
    };
    if !meta.is_file() {
        anyhow::bail!(
            "指定された --index は通常ファイルではありません: {}",
            index_path.display()
        );
    }
    if meta.len() == 0 {
        return Ok(());
    }
    let mut f = File::open(index_path)?;
    let mut header = [0u8; 100];
    if f.read_exact(&mut header).is_err() || &header[0..16] != b"SQLite format 3\0" {
        anyhow::bail!(
            "指定された --index は SQLite 索引ではありません（上書き保護のため中止）: {}",
            index_path.display()
        );
    }
    let header_app_id = i32::from_be_bytes([header[68], header[69], header[70], header[71]]);
    if header_app_id == LOG_INDEX_APP_ID {
        return Ok(());
    }
    if header_app_id != 0 {
        anyhow::bail!(
            "指定された --index は別のアプリケーションの SQLite DB です (application_id={header_app_id:#x}): {}",
            index_path.display()
        );
    }
    drop(f);
    let conn = Connection::open_with_flags(index_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| {
            format!(
                "指定された --index は VPLI マーカーのない既存 SQLite DB です（上書き保護のため中止）: {}",
                index_path.display()
            )
        })?;
    let wal_app_id: i32 = conn
        .query_row("PRAGMA application_id", [], |r| r.get(0))
        .with_context(|| {
            format!(
                "指定された --index は VPLI マーカーのない既存 SQLite DB です（上書き保護のため中止）: {}",
                index_path.display()
            )
        })?;
    if wal_app_id == LOG_INDEX_APP_ID {
        return Ok(());
    }
    if wal_app_id != 0 {
        anyhow::bail!(
            "指定された --index は別のアプリケーションの SQLite DB です (application_id={wal_app_id:#x}): {}",
            index_path.display()
        );
    }
    // LIKE の `_` は任意 1 文字に一致するため、リテラルの `sqlite_` 接頭辞だけを GLOB で除外する。
    let object_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name NOT GLOB 'sqlite_*'",
            [],
            |r| r.get(0),
        )
        .with_context(|| {
            format!(
                "指定された --index は VPLI マーカーのない既存 SQLite DB です（上書き保護のため中止）: {}",
                index_path.display()
            )
        })?;
    if object_count == 0 {
        return Ok(());
    }
    anyhow::bail!(
        "指定された --index は VPLI マーカーのない既存 SQLite DB です（上書き保護のため中止）: {}",
        index_path.display()
    );
}

pub(crate) fn is_corrupt_sqlite_err(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_error_code(),
        Some(ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt)
    )
}

pub(crate) fn is_corrupt_anyhow_err(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<rusqlite::Error>()
            .is_some_and(is_corrupt_sqlite_err)
    })
}

fn is_busy_err(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_error_code(),
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

fn remove_sqlite_with_sidecars(path: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let mut os = path.as_os_str().to_os_string();
        os.push(suffix);
        let p = PathBuf::from(os);
        let _ = fs::remove_file(p);
    }
}

fn open_disk_connection(index_path: &Path) -> Result<Connection> {
    if let Some(parent) = index_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "キャッシュディレクトリを作成できません: {}",
                parent.display()
            )
        })?;
    }
    let conn = Connection::open(index_path)
        .with_context(|| format!("sqlite を開けません: {}", index_path.display()))?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    for attempt in 0..WAL_INIT_RETRIES {
        match conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;") {
            Ok(()) => return Ok(conn),
            Err(e) if is_busy_err(&e) && attempt + 1 < WAL_INIT_RETRIES => {
                std::thread::sleep(Duration::from_millis(50 * (attempt as u64 + 1)));
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(conn)
}

fn create_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(&format!(
        "PRAGMA application_id = {LOG_INDEX_APP_ID};
         CREATE TABLE meta (
             schema_version INTEGER NOT NULL,
             log_dir        TEXT NOT NULL
         );"
    ))?;
    conn.execute_batch(
        "CREATE TABLE cursors (
             stream_id  TEXT PRIMARY KEY,
             path       TEXT NOT NULL,
             service    TEXT NOT NULL,
             ino        INTEGER,
             offset     INTEGER NOT NULL,
             head_len   INTEGER NOT NULL,
             head_hash  BLOB NOT NULL,
             updated_at INTEGER NOT NULL
         );

         CREATE TABLE events (
             id                INTEGER PRIMARY KEY AUTOINCREMENT,
             stream_id         TEXT NOT NULL REFERENCES cursors(stream_id) ON DELETE CASCADE,
             ts                TEXT NOT NULL,
             ts_ms             INTEGER,
             ts_ns             INTEGER,
             level             TEXT NOT NULL,
             service           TEXT NOT NULL,
             target            TEXT,
             trace_id          TEXT,
             role              TEXT,
             brain             TEXT,
             model             TEXT,
             engine            TEXT,
             mode              TEXT,
             event             TEXT,
             outcome           TEXT,
             reason            TEXT,
             rpc_method        TEXT,
             rpc_ok            INTEGER,
             elapsed_ms        INTEGER,
             prompt_tokens     INTEGER,
             completion_tokens INTEGER,
             bytes             INTEGER,
             repo              TEXT,
             lane              TEXT,
             session           INTEGER,
             err               TEXT,
             msg               TEXT NOT NULL
         );

         CREATE INDEX idx_events_ts_ms ON events(ts_ms);
         CREATE INDEX idx_events_svc_target_ts ON events(service, target, ts_ms);
         CREATE INDEX idx_events_trace_id ON events(trace_id) WHERE trace_id IS NOT NULL;
         CREATE INDEX idx_events_stream_id ON events(stream_id);",
    )
}

fn reset_schema(conn: &Connection, log_dir_key: &str) -> rusqlite::Result<()> {
    conn.execute_batch(
        "DROP TABLE IF EXISTS events;
         DROP TABLE IF EXISTS cursors;
         DROP TABLE IF EXISTS meta;",
    )?;
    create_schema(conn)?;
    conn.execute(
        "INSERT INTO meta (schema_version, log_dir) VALUES (?1, ?2)",
        params![SCHEMA_VERSION, log_dir_key],
    )?;
    Ok(())
}

fn check_or_init_meta(conn: &mut Connection, log_dir_key: &str) -> rusqlite::Result<bool> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let table_exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta')",
        [],
        |row| row.get(0),
    )?;
    if !table_exists {
        reset_schema(&tx, log_dir_key)?;
        tx.commit()?;
        return Ok(true);
    }
    let meta_result: rusqlite::Result<Option<(i64, String)>> = tx
        .query_row(
            "SELECT schema_version, log_dir FROM meta LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional();
    let meta = match meta_result {
        Ok(m) => m,
        Err(err) if err.to_string().contains("no such column") => {
            reset_schema(&tx, log_dir_key)?;
            tx.commit()?;
            return Ok(true);
        }
        Err(err) => return Err(err),
    };
    let rebuilt = match meta {
        Some((ver, dir)) if ver == SCHEMA_VERSION && dir == log_dir_key => false,
        _ => {
            reset_schema(&tx, log_dir_key)?;
            true
        }
    };
    tx.commit()?;
    Ok(rebuilt)
}

fn try_open_and_sync_disk(
    index_path: &Path,
    log_dir_key: &str,
    log_dir: &Path,
    chains: &[Vec<PathBuf>],
    services: &[String],
    explicit_dir: bool,
) -> Result<(Connection, SyncSummary)> {
    let mut rebuilt = !index_path.exists();
    let mut conn = match open_disk_connection(index_path) {
        Ok(c) => c,
        Err(err) => {
            if is_corrupt_anyhow_err(&err) {
                remove_sqlite_with_sidecars(index_path);
                rebuilt = true;
                open_disk_connection(index_path)?
            } else {
                return Err(err);
            }
        }
    };

    match check_or_init_meta(&mut conn, log_dir_key) {
        Ok(was_reset) => rebuilt |= was_reset,
        Err(err) if is_corrupt_sqlite_err(&err) => {
            drop(conn);
            remove_sqlite_with_sidecars(index_path);
            rebuilt = true;
            conn = open_disk_connection(index_path)?;
            reset_schema(&conn, log_dir_key)?;
        }
        Err(err) => return Err(err.into()),
    }

    let sync_result = sync_chains_with_retry(&mut conn, log_dir, chains, services, explicit_dir);
    let mut summary = match sync_result {
        Ok(s) => s,
        Err(err) if is_corrupt_anyhow_err(&err) => {
            drop(conn);
            remove_sqlite_with_sidecars(index_path);
            rebuilt = true;
            conn = open_disk_connection(index_path)?;
            reset_schema(&conn, log_dir_key)?;
            sync_chains_with_retry(&mut conn, log_dir, chains, services, explicit_dir)?
        }
        Err(err) => return Err(err),
    };
    summary.index_path = index_path.display().to_string();
    summary.rebuilt = rebuilt;
    Ok((conn, summary))
}

fn sync_chains_with_retry(
    conn: &mut Connection,
    log_dir: &Path,
    initial_chains: &[Vec<PathBuf>],
    services: &[String],
    explicit_dir: bool,
) -> Result<SyncSummary> {
    match sync_chains(conn, log_dir, initial_chains, services, explicit_dir) {
        Ok(s) => Ok(s),
        // 列挙〜metadata〜File::open の間にローテーションが挟まった場合は再発見してやり直す。
        Err(err) if err.downcast_ref::<RotationRace>().is_some() => {
            let fresh = super::logs::discover_service_files(log_dir, services, explicit_dir)?;
            sync_chains(conn, log_dir, &fresh, services, explicit_dir)
        }
        Err(err) => Err(err),
    }
}

#[derive(Debug)]
struct RotationRace;

impl std::fmt::Display for RotationRace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("log file rotated between discovery and open")
    }
}

impl std::error::Error for RotationRace {}

fn stream_identity(path: &Path, meta: &fs::Metadata) -> (String, Option<i64>) {
    #[cfg(unix)]
    {
        let _ = path;
        use std::os::unix::fs::MetadataExt;
        (
            format!("ino:{}:{}", meta.dev(), meta.ino()),
            Some(meta.ino() as i64),
        )
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        let canon = dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        (format!("path:{}", canon.display()), None)
    }
}

fn collect_discovered_files(chains: &[Vec<PathBuf>]) -> Vec<DiscoveredFile> {
    // 同一 inode が hardlink 等で複数出現した場合は、より新しい（active 側）パスを優先する。
    let mut by_stream: HashMap<String, usize> = HashMap::new();
    let mut files: Vec<DiscoveredFile> = Vec::new();
    for chain in chains {
        let Some(active) = chain.first() else {
            continue;
        };
        let service = super::logs::active_file_stem(active)
            .unwrap_or("unknown")
            .to_string();
        // 古い世代 (.5 .. .1) → 現行 (.kdl.log) の順で走査する。
        for path in chain.iter().rev() {
            let Ok(meta) = fs::metadata(path) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let (stream_id, ino) = stream_identity(path, &meta);
            let item = DiscoveredFile {
                path: path.clone(),
                service: service.clone(),
                stream_id: stream_id.clone(),
                ino,
            };
            if let Some(&idx) = by_stream.get(&stream_id) {
                files[idx] = item;
            } else {
                by_stream.insert(stream_id, files.len());
                files.push(item);
            }
        }
    }
    files
}

fn sha256_prefix(file: &mut File, len: usize) -> io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(0))?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf)?;
    Ok(Sha256::digest(&buf).to_vec())
}

pub(crate) fn extract_rpc_info(
    target: Option<&str>,
    msg: &str,
    level: &str,
) -> (Option<String>, Option<i64>) {
    if target != Some("vantage_point::rpc") {
        return (None, None);
    }
    let Some(rest) = msg.strip_prefix("rpc ") else {
        return (None, None);
    };
    let rest = rest.trim();
    if rest.is_empty() {
        return (None, None);
    }
    if let Some((method, status)) = rest.rsplit_once(' ') {
        let method = method.trim();
        if !method.is_empty() {
            match status {
                "ok" => return (Some(method.to_string()), Some(1)),
                "failed" | "err" | "error" => return (Some(method.to_string()), Some(0)),
                _ => {}
            }
        }
    }
    let ok = i64::from(!matches!(level, "warn" | "error"));
    (Some(rest.to_string()), Some(ok))
}

fn json_str_field<'a>(
    fields: &'a std::collections::BTreeMap<String, serde_json::Value>,
    key: &str,
) -> Option<&'a str> {
    fields.get(key).and_then(serde_json::Value::as_str)
}

fn json_i64_field(
    fields: &std::collections::BTreeMap<String, serde_json::Value>,
    key: &str,
) -> Option<i64> {
    fields.get(key).and_then(serde_json::Value::as_i64)
}

fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn sync_chains(
    conn: &mut Connection,
    log_dir: &Path,
    chains: &[Vec<PathBuf>],
    services: &[String],
    explicit_dir: bool,
) -> Result<SyncSummary> {
    let discovered = collect_discovered_files(chains);
    let discovered_ids: HashSet<&str> = discovered.iter().map(|f| f.stream_id.as_str()).collect();
    let now_secs = now_unix_secs();

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

    let existing: HashMap<String, ExistingCursor> = {
        let mut stmt = tx
            .prepare("SELECT stream_id, path, service, offset, head_len, head_hash FROM cursors")?;
        let rows = stmt.query_map([], |row| {
            let offset_raw: i64 = row.get(3)?;
            let head_len_raw: i64 = row.get(4)?;
            Ok((
                row.get::<_, String>(0)?,
                ExistingCursor {
                    path: row.get(1)?,
                    service: row.get(2)?,
                    offset: u64::try_from(offset_raw).unwrap_or(0),
                    head_len: usize::try_from(head_len_raw).unwrap_or(0),
                    head_hash: row.get(5)?,
                },
            ))
        })?;
        let mut map = HashMap::new();
        for row in rows {
            let (sid, cur) = row?;
            map.insert(sid, cur);
        }
        map
    };

    // 消失したファイルは ON DELETE CASCADE で events ごと削除する。
    // `--service` 指定時は他サービスの cursor を保護する。
    // 列挙〜metadata 取得の間の初回ローテ（.1 出現）で誤 GC しないよう、削除前に 1 度だけ再列挙して照合する。
    let missing_sids: Vec<&str> = existing
        .iter()
        .filter(|(sid, cur)| {
            !discovered_ids.contains(sid.as_str())
                && (services.is_empty() || services.iter().any(|s| s == &cur.service))
        })
        .map(|(sid, _)| sid.as_str())
        .collect();
    if !missing_sids.is_empty() {
        let fresh = super::logs::discover_service_files(log_dir, services, explicit_dir)?;
        if fresh != chains {
            return Err(RotationRace.into());
        }
        for sid in missing_sids {
            tx.execute("DELETE FROM cursors WHERE stream_id = ?1", params![sid])?;
        }
    }

    let mut files_read = 0usize;
    let mut bytes_ingested = 0u64;
    let mut events_ingested = 0u64;

    {
        let mut insert_event = tx.prepare_cached(
            "INSERT INTO events (
                 stream_id, ts, ts_ms, ts_ns, level, service, target, trace_id,
                 role, brain, model, engine, mode, event, outcome, reason,
                 rpc_method, rpc_ok, elapsed_ms, prompt_tokens, completion_tokens,
                 bytes, repo, lane, session, err, msg
             ) VALUES (
                 ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8,
                 ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                 ?17, ?18, ?19, ?20, ?21,
                 ?22, ?23, ?24, ?25, ?26, ?27
             )",
        )?;

        let mut rotation_raced = false;
        for item in &discovered {
            let mut file = match File::open(&item.path) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => {
                    eprintln!(
                        "⚠ ログファイルをスキップします ({}): {e}",
                        item.path.display()
                    );
                    continue;
                }
            };
            let opened_meta = file.metadata()?;
            let (opened_id, _) = stream_identity(&item.path, &opened_meta);
            if opened_id != item.stream_id {
                rotation_raced = true;
                break;
            }
            let file_len = opened_meta.len();
            let path_str = item.path.to_string_lossy().into_owned();
            let prev = existing.get(&item.stream_id);

            let needs_reset = match prev {
                None => true,
                Some(p) if p.service != item.service => true,
                Some(p) if file_len < p.offset => true,
                Some(p) if p.head_len > 0 => {
                    if file_len < p.head_len as u64 {
                        true
                    } else {
                        sha256_prefix(&mut file, p.head_len)? != p.head_hash
                    }
                }
                Some(_) => false,
            };

            if !needs_reset
                && let Some(p) = prev
                && file_len == p.offset
            {
                if p.path != path_str {
                    tx.execute(
                        "UPDATE cursors SET path = ?1, updated_at = ?2 WHERE stream_id = ?3",
                        params![path_str, now_secs, item.stream_id],
                    )?;
                }
                continue;
            }

            let start_offset = if needs_reset {
                if prev.is_some() {
                    tx.execute(
                        "DELETE FROM cursors WHERE stream_id = ?1",
                        params![item.stream_id],
                    )?;
                }
                0
            } else {
                prev.map_or(0, |p| p.offset)
            };

            // 外部キー制約を満たすため、event 挿入前に cursor 行を確保する。
            tx.execute(
                "INSERT INTO cursors (stream_id, path, service, ino, offset, head_len, head_hash, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 0, X'', ?6)
                 ON CONFLICT(stream_id) DO UPDATE SET
                     path = excluded.path,
                     service = excluded.service,
                     ino = excluded.ino,
                     updated_at = excluded.updated_at",
                params![
                    item.stream_id,
                    path_str,
                    item.service,
                    item.ino,
                    i64::try_from(start_offset).unwrap_or(i64::MAX),
                    now_secs
                ],
            )?;

            files_read += 1;
            file.seek(SeekFrom::Start(start_offset))?;
            let mut reader = BufReader::with_capacity(READ_BUF_BYTES, &file);
            let mut raw_line = Vec::with_capacity(512);
            let mut committed_offset = start_offset;

            loop {
                raw_line.clear();
                let n = reader.read_until(b'\n', &mut raw_line)?;
                if n == 0 {
                    break;
                }
                // 書き込み途中の行（末尾改行なし）は offset を進めず次回に持ち越す。
                if !raw_line.ends_with(b"\n") {
                    break;
                }
                committed_offset += n as u64;
                bytes_ingested += n as u64;

                let Ok(line) = std::str::from_utf8(&raw_line) else {
                    continue;
                };
                let line = line.trim_end_matches(['\n', '\r']);
                if line.is_empty() {
                    continue;
                }
                let Some(entry) = super::logs::parse_kdl_log_line(line, Some(&item.service)) else {
                    continue;
                };
                let ts_ms = entry.ts_utc().map(|dt| dt.timestamp_millis());
                let ts_ns = entry.ts_utc().and_then(|dt| dt.timestamp_nanos_opt());
                let role = json_str_field(&entry.fields, "role");
                let brain = json_str_field(&entry.fields, "brain");
                let model = json_str_field(&entry.fields, "model");
                let engine = json_str_field(&entry.fields, "engine");
                let mode = json_str_field(&entry.fields, "mode");
                let event = json_str_field(&entry.fields, "event");
                let outcome = json_str_field(&entry.fields, "outcome");
                let reason = json_str_field(&entry.fields, "reason");
                let prompt_tokens = json_i64_field(&entry.fields, "prompt_tokens");
                let completion_tokens = json_i64_field(&entry.fields, "completion_tokens");
                let elapsed_ms = entry.elapsed_ms.and_then(|v| i64::try_from(v).ok());
                let bytes = entry.bytes.and_then(|v| i64::try_from(v).ok());
                let session = entry.session.and_then(|v| i64::try_from(v).ok());
                let (rpc_method, rpc_ok) =
                    extract_rpc_info(entry.target.as_deref(), &entry.msg, &entry.level);

                insert_event.execute(params![
                    item.stream_id,
                    entry.ts,
                    ts_ms,
                    ts_ns,
                    entry.level,
                    entry.service,
                    entry.target,
                    entry.trace_id,
                    role,
                    brain,
                    model,
                    engine,
                    mode,
                    event,
                    outcome,
                    reason,
                    rpc_method,
                    rpc_ok,
                    elapsed_ms,
                    prompt_tokens,
                    completion_tokens,
                    bytes,
                    entry.repo,
                    entry.lane,
                    session,
                    entry.err,
                    entry.msg,
                ])?;
                events_ingested += 1;
            }

            drop(reader);
            let (head_len, head_hash) = match prev.filter(|p| !needs_reset && p.head_len > 0) {
                Some(p) => (p.head_len, p.head_hash.clone()),
                None if committed_offset > 0 => {
                    let hlen = usize::try_from(committed_offset.min(HEAD_HASH_MAX_BYTES as u64))
                        .unwrap_or(HEAD_HASH_MAX_BYTES);
                    let hash = sha256_prefix(&mut file, hlen)?;
                    (hlen, hash)
                }
                None => (0, Vec::new()),
            };

            tx.execute(
                "UPDATE cursors
                 SET offset = ?1, head_len = ?2, head_hash = ?3, updated_at = ?4
                 WHERE stream_id = ?5",
                params![
                    i64::try_from(committed_offset).unwrap_or(i64::MAX),
                    i64::try_from(head_len).unwrap_or(0),
                    head_hash,
                    now_secs,
                    item.stream_id
                ],
            )?;
        }
        if rotation_raced {
            return Err(RotationRace.into());
        }
    }

    tx.commit()?;

    Ok(SyncSummary {
        index_path: String::new(),
        files_checked: discovered.len(),
        files_read,
        bytes_ingested,
        events_ingested,
        rebuilt: false,
        fallback_in_memory: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count_events(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn incremental_append_zero_reread_and_partial_line_guard() {
        let dir = tempfile::tempdir().unwrap();
        let log_dir = dir.path().join("logs");
        fs::create_dir_all(&log_dir).unwrap();
        let db = dir.path().join("log-index.sqlite");
        let active = log_dir.join("vp-daemon.kdl.log");

        let line1 = "info ts=\"2026-12-30T01:00:00.000Z\" service=\"vp-daemon\" target=\"vantage_point::rpc\" elapsed_ms=10 \"rpc process.board_update ok\"\n";
        fs::write(&active, line1).unwrap();

        let (conn, s1) = open_and_sync(&db, &log_dir, &[], true).unwrap();
        assert_eq!(s1.bytes_ingested, line1.len() as u64);
        assert_eq!(s1.events_ingested, 1);
        assert_eq!(count_events(&conn), 1);
        drop(conn);

        // 変化なし → 0 bytes / 0 files_read
        let (conn, s2) = open_and_sync(&db, &log_dir, &[], true).unwrap();
        assert_eq!(s2.bytes_ingested, 0);
        assert_eq!(s2.files_read, 0);
        assert_eq!(s2.events_ingested, 0);
        assert_eq!(count_events(&conn), 1);
        drop(conn);

        // 改行なしの途中行は取り込まない
        let partial = "info ts=\"2026-12-30T01:00:01.000Z\" service=\"vp-daemon\" \"half";
        fs::write(&active, format!("{line1}{partial}")).unwrap();
        let (conn, s3) = open_and_sync(&db, &log_dir, &[], true).unwrap();
        assert_eq!(s3.bytes_ingested, 0);
        assert_eq!(s3.events_ingested, 0);
        assert_eq!(count_events(&conn), 1);
        drop(conn);

        // 残りが書き終わるとその 1 行分だけ増分取り込み
        let line2 = "info ts=\"2026-12-30T01:00:01.000Z\" service=\"vp-daemon\" \"half-done\"\n";
        fs::write(&active, format!("{line1}{line2}")).unwrap();
        let (conn, s4) = open_and_sync(&db, &log_dir, &[], true).unwrap();
        assert_eq!(s4.bytes_ingested, line2.len() as u64);
        assert_eq!(s4.events_ingested, 1);
        assert_eq!(count_events(&conn), 2);
    }

    #[test]
    fn rotation_reads_only_unread_tail_and_eviction_cascades_delete() {
        let dir = tempfile::tempdir().unwrap();
        let log_dir = dir.path().join("logs");
        fs::create_dir_all(&log_dir).unwrap();
        let db = dir.path().join("log-index.sqlite");
        let active = log_dir.join("vp-daemon.kdl.log");
        let rotated = log_dir.join("vp-daemon.kdl.log.1");

        let l1 = "info ts=\"2026-12-30T01:00:00.000Z\" service=\"vp-daemon\" \"one\"\n";
        let l2 = "info ts=\"2026-12-30T01:00:01.000Z\" service=\"vp-daemon\" \"two\"\n";
        let l3 = "info ts=\"2026-12-30T01:00:02.000Z\" service=\"vp-daemon\" \"three\"\n";
        fs::write(&active, l1).unwrap();

        let (conn, _) = open_and_sync(&db, &log_dir, &[], true).unwrap();
        assert_eq!(count_events(&conn), 1);
        drop(conn);

        // ローテ直前に l2 が追記されて rename され、新規 active に l3 が書かれた状態を再現。
        fs::write(&active, format!("{l1}{l2}")).unwrap();
        fs::rename(&active, &rotated).unwrap();
        fs::write(&active, l3).unwrap();

        let (conn, s2) = open_and_sync(&db, &log_dir, &[], true).unwrap();
        assert_eq!(s2.events_ingested, 2, "only unread tail l2 + new l3");
        assert_eq!(s2.bytes_ingested, (l2.len() + l3.len()) as u64);
        assert_eq!(count_events(&conn), 3);
        drop(conn);

        // .1 が世代落ちして消えると、その分の event も cascade delete される。
        fs::remove_file(&rotated).unwrap();
        let (conn, _) = open_and_sync(&db, &log_dir, &[], true).unwrap();
        assert_eq!(count_events(&conn), 1);
        let msg: String = conn
            .query_row("SELECT msg FROM events LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(msg, "three");
    }

    #[test]
    fn truncation_and_copytruncate_overwrite_reset_stream_without_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let log_dir = dir.path().join("logs");
        fs::create_dir_all(&log_dir).unwrap();
        let db = dir.path().join("log-index.sqlite");
        let active = log_dir.join("vp-daemon.kdl.log");

        let orig = "info ts=\"2026-12-30T01:00:00.000Z\" service=\"vp-daemon\" \"old-long-line\"\n";
        fs::write(&active, orig).unwrap();
        let (conn, _) = open_and_sync(&db, &log_dir, &[], true).unwrap();
        assert_eq!(count_events(&conn), 1);
        drop(conn);

        // copytruncate: 同サイズ以上の別内容で先頭が書き換わるケース
        let replaced =
            "info ts=\"2026-12-30T01:05:00.000Z\" service=\"vp-daemon\" \"new-even-longer-line\"\n";
        assert!(replaced.len() >= orig.len());
        fs::write(&active, replaced).unwrap();
        let (conn, _) = open_and_sync(&db, &log_dir, &[], true).unwrap();
        assert_eq!(count_events(&conn), 1);
        let msg: String = conn
            .query_row("SELECT msg FROM events LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(msg, "new-even-longer-line");
        drop(conn);

        // shrink / truncate: 小さい内容へ上書き
        let shrunk = "info ts=\"2026-12-30T01:06:00.000Z\" service=\"vp-daemon\" \"s\"\n";
        assert!(shrunk.len() < replaced.len());
        fs::write(&active, shrunk).unwrap();
        let (conn, _) = open_and_sync(&db, &log_dir, &[], true).unwrap();
        assert_eq!(count_events(&conn), 1);
        let msg: String = conn
            .query_row("SELECT msg FROM events LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(msg, "s");
    }

    #[test]
    fn deleted_and_corrupt_db_rebuild_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let log_dir = dir.path().join("logs");
        fs::create_dir_all(&log_dir).unwrap();
        let db = dir.path().join("log-index.sqlite");
        fs::write(
            log_dir.join("vp-daemon.kdl.log"),
            "info ts=\"2026-12-30T01:00:00.000Z\" service=\"vp-daemon\" \"hello\"\n",
        )
        .unwrap();

        let (conn, s1) = open_and_sync(&db, &log_dir, &[], true).unwrap();
        assert!(s1.rebuilt);
        assert_eq!(count_events(&conn), 1);
        drop(conn);

        // 削除 → 再構築
        fs::remove_file(&db).unwrap();
        let (conn, s2) = open_and_sync(&db, &log_dir, &[], true).unwrap();
        assert!(s2.rebuilt);
        assert!(!s2.fallback_in_memory);
        assert_eq!(count_events(&conn), 1);
        drop(conn);

        // 破損バイナリ + sidecar → 自動削除・再構築
        fs::write(&db, b"corrupt garbage bytes not a sqlite db!").unwrap();
        fs::write(dir.path().join("log-index.sqlite-wal"), b"bad-wal").unwrap();
        let (conn, s3) = open_and_sync(&db, &log_dir, &[], true).unwrap();
        assert!(s3.rebuilt);
        assert!(!s3.fallback_in_memory);
        assert_eq!(count_events(&conn), 1);
    }

    #[test]
    fn corrupt_internal_events_page_and_old_meta_column_rebuild_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let log_dir = dir.path().join("logs");
        fs::create_dir_all(&log_dir).unwrap();
        let db = dir.path().join("log-index.sqlite");
        fs::write(
            log_dir.join("vp-daemon.kdl.log"),
            concat!(
                "info ts=\"2026-12-30T01:00:00.000Z\" service=\"vp-daemon\" target=\"vantage_point::rpc\" elapsed_ms=1 \"rpc process.a ok\"\n",
                "info ts=\"2026-12-30T01:00:01.000Z\" service=\"vp-daemon\" target=\"vantage_point::rpc\" elapsed_ms=2 \"rpc process.b ok\"\n",
            ),
        )
        .unwrap();

        let (conn, _) = open_and_sync(&db, &log_dir, &[], true).unwrap();
        let events_root: i64 = conn
            .query_row(
                "SELECT rootpage FROM sqlite_master WHERE type = 'table' AND name = 'events'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let page_size: i64 = conn
            .query_row("PRAGMA page_size", [], |r| r.get(0))
            .unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        drop(conn);

        // ヘッダと meta を無傷のまま events の root page を 0xFF で破壊する。
        let mut raw = fs::read(&db).unwrap();
        let start = ((events_root - 1) * page_size) as usize;
        raw[start..start + page_size as usize].fill(0xFF);
        fs::write(&db, raw).unwrap();

        // 追記ありでも sync 中の破損を捕捉し、壊れた DB を作り直す。
        let mut log_txt = fs::read_to_string(log_dir.join("vp-daemon.kdl.log")).unwrap();
        log_txt.push_str(
            "info ts=\"2026-12-30T01:00:02.000Z\" service=\"vp-daemon\" target=\"vantage_point::rpc\" elapsed_ms=3 \"rpc process.c ok\"\n",
        );
        fs::write(log_dir.join("vp-daemon.kdl.log"), log_txt).unwrap();

        let (conn, s) = open_and_sync(&db, &log_dir, &[], true).unwrap();
        assert!(s.rebuilt);
        assert!(!s.fallback_in_memory);
        assert_eq!(count_events(&conn), 3);
        drop(conn);

        // log_dir 列のない旧 meta でも自動再構築される。
        let old_db = dir.path().join("old-meta.sqlite");
        let old_conn = Connection::open(&old_db).unwrap();
        old_conn
            .execute_batch(
                "CREATE TABLE meta (schema_version INTEGER NOT NULL); INSERT INTO meta VALUES (1);",
            )
            .unwrap();
        drop(old_conn);
        let (conn, s2) = open_and_sync(&old_db, &log_dir, &[], true).unwrap();
        assert!(s2.rebuilt);
        assert!(!s2.fallback_in_memory);
        assert_eq!(count_events(&conn), 3);
    }

    #[test]
    fn explicit_foreign_index_file_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let log_dir = dir.path().join("logs");
        fs::create_dir_all(&log_dir).unwrap();
        fs::write(
            log_dir.join("vp-daemon.kdl.log"),
            "info ts=\"2026-12-30T01:00:00.000Z\" service=\"vp-daemon\" \"ok\"\n",
        )
        .unwrap();
        let notes = dir.path().join("notes.txt");
        fs::write(&notes, "do not clobber").unwrap();
        assert!(open_and_sync_with_policy(&notes, &log_dir, &[], true, true).is_err());
        assert_eq!(fs::read_to_string(&notes).unwrap(), "do not clobber");

        // 非ゼロの別 application_id + events 同名テーブルを持つ外部 DB を拒否し、中身を守る。
        let foreign_app = dir.path().join("foreign-app.sqlite");
        let conn = Connection::open(&foreign_app).unwrap();
        conn.execute_batch(
            "PRAGMA application_id = 0x1234;
             CREATE TABLE events (payload TEXT);
             INSERT INTO events VALUES ('keep');",
        )
        .unwrap();
        drop(conn);
        assert!(open_and_sync_with_policy(&foreign_app, &log_dir, &[], true, true).is_err());
        let conn = Connection::open(&foreign_app).unwrap();
        let kept: String = conn
            .query_row("SELECT payload FROM events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(kept, "keep");
        drop(conn);

        // application_id = 0 でも既存オブジェクト（events テーブル等）があれば拒否し、中身を守る。
        let foreign_zero = dir.path().join("foreign-zero.sqlite");
        let conn = Connection::open(&foreign_zero).unwrap();
        conn.execute_batch(
            "CREATE TABLE events (payload TEXT);
             INSERT INTO events VALUES ('keep0');",
        )
        .unwrap();
        drop(conn);
        assert!(open_and_sync_with_policy(&foreign_zero, &log_dir, &[], true, true).is_err());
        let conn = Connection::open(&foreign_zero).unwrap();
        let kept0: String = conn
            .query_row("SELECT payload FROM events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(kept0, "keep0");
        drop(conn);

        // LIKE の `_` ワイルドカードで誤判定されやすい `sqlitecache` テーブルも拒否し、中身を守る。
        let foreign_like = dir.path().join("foreign-sqlitecache.sqlite");
        let conn = Connection::open(&foreign_like).unwrap();
        conn.execute_batch(
            "CREATE TABLE sqlitecache (payload TEXT);
             INSERT INTO sqlitecache VALUES ('keep-like');",
        )
        .unwrap();
        drop(conn);
        assert!(open_and_sync_with_policy(&foreign_like, &log_dir, &[], true, true).is_err());
        let conn = Connection::open(&foreign_like).unwrap();
        let kept_like: String = conn
            .query_row("SELECT payload FROM sqlitecache", [], |r| r.get(0))
            .unwrap();
        assert_eq!(kept_like, "keep-like");
        drop(conn);

        // application_id = 0 で 0 オブジェクトの空 SQLite DB は受理して初期化する。
        let empty_db = dir.path().join("empty.sqlite");
        let conn = Connection::open(&empty_db).unwrap();
        conn.execute_batch("VACUUM;").unwrap();
        drop(conn);
        let (conn, s_empty) =
            open_and_sync_with_policy(&empty_db, &log_dir, &[], true, true).unwrap();
        assert!(s_empty.rebuilt);
        assert_eq!(count_events(&conn), 1);
        drop(conn);

        // VPLI マーカー付きの自前 DB は、events ページ破損 & sidecar 削除後でもヘッダで受理・再構築される。
        let (events_root, page_size): (i64, i64) = {
            let c = Connection::open(&empty_db).unwrap();
            let root: i64 = c
                .query_row(
                    "SELECT rootpage FROM sqlite_master WHERE type = 'table' AND name = 'events'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let psize: i64 = c.query_row("PRAGMA page_size", [], |r| r.get(0)).unwrap();
            c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
            (root, psize)
        };
        let _ = fs::remove_file(dir.path().join("empty.sqlite-wal"));
        let _ = fs::remove_file(dir.path().join("empty.sqlite-shm"));
        let mut raw = fs::read(&empty_db).unwrap();
        let start = ((events_root - 1) * page_size) as usize;
        raw[start..start + page_size as usize].fill(0xFF);
        fs::write(&empty_db, raw).unwrap();
        let (conn, _) = open_and_sync_with_policy(&empty_db, &log_dir, &[], true, true).unwrap();
        let query_res: rusqlite::Result<String> =
            conn.query_row("SELECT msg FROM events LIMIT 1", [], |r| r.get(0));
        let err = query_res.expect_err("corrupt events page should fail table scan");
        assert!(is_corrupt_sqlite_err(&err));
        drop(conn);
        let (conn, s_rebuilt) = rebuild_and_resync(&empty_db, &log_dir, &[], true).unwrap();
        assert!(s_rebuilt.rebuilt);
        assert!(!s_rebuilt.fallback_in_memory);
        let msg: String = conn
            .query_row("SELECT msg FROM events LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(msg, "ok");
    }

    #[test]
    fn service_filter_preserves_other_service_cursors() {
        let dir = tempfile::tempdir().unwrap();
        let log_dir = dir.path().join("logs");
        fs::create_dir_all(&log_dir).unwrap();
        let db = dir.path().join("log-index.sqlite");
        fs::write(
            log_dir.join("vp-daemon.kdl.log"),
            "info ts=\"2026-12-30T01:00:00.000Z\" service=\"vp-daemon\" \"d\"\n",
        )
        .unwrap();
        fs::write(
            log_dir.join("vp-app.kdl.log"),
            "info ts=\"2026-12-30T01:00:01.000Z\" service=\"vp-app\" \"a\"\n",
        )
        .unwrap();

        let (conn, _) = open_and_sync(&db, &log_dir, &[], true).unwrap();
        assert_eq!(count_events(&conn), 2);
        drop(conn);

        let (conn, _) = open_and_sync(&db, &log_dir, &["vp-daemon".to_string()], true).unwrap();
        assert_eq!(count_events(&conn), 2, "vp-app cursor must be kept");
    }

    #[test]
    fn stale_chain_before_gc_retries_instead_of_evicting_rotated_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let log_dir = dir.path().join("logs");
        fs::create_dir_all(&log_dir).unwrap();
        let db = dir.path().join("log-index.sqlite");
        let active = log_dir.join("vp-daemon.kdl.log");
        let rotated = log_dir.join("vp-daemon.kdl.log.1");

        let l1 = "info ts=\"2026-12-30T01:00:00.000Z\" service=\"vp-daemon\" \"one\"\n";
        let l2 = "info ts=\"2026-12-30T01:00:01.000Z\" service=\"vp-daemon\" \"two\"\n";
        fs::write(&active, l1).unwrap();
        let (mut conn, _) = open_and_sync(&db, &log_dir, &[], true).unwrap();
        assert_eq!(count_events(&conn), 1);

        // 古い chain スナップショット（active のみ）の後にローテが完了した状態を模擬する。
        let stale_chains = vec![vec![active.clone()]];
        fs::rename(&active, &rotated).unwrap();
        fs::write(&active, l2).unwrap();

        // sync_chains 単体は RotationRace を返し、旧 cursor を誤 GC しない。
        let err = sync_chains(&mut conn, &log_dir, &stale_chains, &[], true)
            .expect_err("stale chain must trigger retry");
        assert!(err.downcast_ref::<RotationRace>().is_some());
        assert_eq!(count_events(&conn), 1);

        // retry 入口を通すと .1 と新 active の両方を保持して 2 件になる。
        let s = sync_chains_with_retry(&mut conn, &log_dir, &stale_chains, &[], true).unwrap();
        assert_eq!(s.events_ingested, 1);
        assert_eq!(count_events(&conn), 2);
    }

    #[test]
    fn extract_rpc_info_parses_ok_and_failed_messages() {
        assert_eq!(
            extract_rpc_info(
                Some("vantage_point::rpc"),
                "rpc process.board_update ok",
                "info"
            ),
            (Some("process.board_update".into()), Some(1))
        );
        assert_eq!(
            extract_rpc_info(
                Some("vantage_point::rpc"),
                "rpc process.wire_send failed",
                "warn"
            ),
            (Some("process.wire_send".into()), Some(0))
        );
        assert_eq!(
            extract_rpc_info(Some("vantage_point::other"), "rpc x ok", "info"),
            (None, None)
        );
    }
}
