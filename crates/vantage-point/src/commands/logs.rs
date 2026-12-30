//! `vp logs` — Chronista 共通 1 行 KDL v2 ログ（`~/.local/state/chronista/log/*.kdl.log`）の横断 reader。
//!
//! 読み取りの 2 段構成:
//! 1. 行頭 token の level pre-filter（KDL node 名は常に行頭なので安全）
//! 2. 通過した行は `club_kdl::Document::parse` を唯一の正本として厳密に解析・比較・整形（`--json` または制御文字エスケープ済み人間向け 1 行）

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Args;
use serde::Serialize;

const CHUNK_BYTES: usize = 64 * 1024;
const FOLLOW_POLL: Duration = Duration::from_millis(300);

#[derive(Debug, Clone, Args)]
pub struct LogsArgs {
    /// 表示する service 名（複数指定可、例: `--service vp-daemon --service chronista-hub-server`）
    #[arg(long = "service")]
    pub services: Vec<String>,
    /// `trace_id` で完全一致絞り込み
    #[arg(long)]
    pub trace: Option<String>,
    /// 最低ログレベル（trace | debug | info | warn | error）
    #[arg(long)]
    pub level: Option<String>,
    /// `repo` プロパティで絞り込み
    #[arg(long)]
    pub repo: Option<String>,
    /// `lane` プロパティで絞り込み
    #[arg(long)]
    pub lane: Option<String>,
    /// 指定時刻以降のみ表示（例: `10m`, `2h`, `1d`, `30s`, RFC 3339）
    #[arg(long)]
    pub since: Option<String>,
    /// 最大出力件数（末尾から新しい順に収集し、出力は時系列昇順）
    #[arg(short = 'n', long, default_value_t = 100)]
    pub limit: usize,
    /// 1 行 JSONL 形式で出力（Agent / jq 向け）
    #[arg(long)]
    pub json: bool,
    /// 追記を追従表示（Ctrl-C で終了）
    #[arg(short = 'f', long)]
    pub follow: bool,
    /// ログディレクトリを明示上書き（省略時は `CHRONISTA_LOG_DIR` / XDG 既定）
    #[arg(long)]
    pub dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum LogLevel {
    Trace = 0,
    Debug = 1,
    Info = 2,
    Warn = 3,
    Error = 4,
}

impl LogLevel {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "trace" => Some(Self::Trace),
            "debug" => Some(Self::Debug),
            "info" => Some(Self::Info),
            "warn" | "warning" => Some(Self::Warn),
            "error" => Some(Self::Error),
            _ => None,
        }
    }

    fn parse_line_prefix(line: &str) -> Option<Self> {
        let head = line.split_ascii_whitespace().next()?;
        Self::parse(head)
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Trace => "trace",
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct LogEntry {
    pub ts: String,
    #[serde(skip)]
    ts_utc: Option<chrono::DateTime<chrono::Utc>>,
    pub level: String,
    pub service: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lane: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<i128>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<i128>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<i128>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub err: Option<String>,
    pub msg: String,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: BTreeMap<String, serde_json::Value>,
}

impl LogEntry {
    pub(crate) fn ts_utc(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        self.ts_utc
    }
}

#[derive(Debug, Clone, Default)]
struct LogFilter {
    services: Vec<String>,
    trace_id: Option<String>,
    min_level: Option<LogLevel>,
    repo: Option<String>,
    lane: Option<String>,
    since_dt: Option<chrono::DateTime<chrono::Utc>>,
}

impl LogFilter {
    fn from_args(args: &LogsArgs) -> Result<Self> {
        let min_level = match args.level.as_deref() {
            Some(raw) => Some(LogLevel::parse(raw).with_context(|| {
                format!("不明なログレベル: {raw}（trace|debug|info|warn|error）")
            })?),
            None => None,
        };
        let since_dt = match args.since.as_deref() {
            Some(raw) => Some(parse_since(raw)?),
            None => None,
        };
        Ok(Self {
            services: args
                .services
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            trace_id: args
                .trace
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            min_level,
            repo: args
                .repo
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            lane: args
                .lane
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            since_dt,
        })
    }

    /// `club_kdl::Document::parse` の前に掛ける level pre-filter（引用・型注釈付きの先頭 token は正規 parse へ委譲）。
    fn pre_matches(&self, line: &str) -> bool {
        if line.is_empty() {
            return false;
        }
        if let Some(min) = self.min_level {
            let trimmed = line.trim_start();
            if trimmed.starts_with('"') || trimmed.starts_with('(') {
                return true;
            }
            let Some(lvl) = LogLevel::parse_line_prefix(trimmed) else {
                return false;
            };
            if lvl < min {
                return false;
            }
        }
        true
    }

    fn matches(&self, entry: &LogEntry) -> bool {
        if let Some(min) = self.min_level
            && LogLevel::parse(&entry.level).is_none_or(|lvl| lvl < min)
        {
            return false;
        }
        if let Some(since) = self.since_dt {
            let Ok(entry_dt) = chrono::DateTime::parse_from_rfc3339(&entry.ts) else {
                return false;
            };
            if entry_dt.with_timezone(&chrono::Utc) < since {
                return false;
            }
        }
        if let Some(trace) = &self.trace_id
            && entry.trace_id.as_deref() != Some(trace.as_str())
        {
            return false;
        }
        if let Some(repo) = &self.repo
            && entry.repo.as_deref() != Some(repo.as_str())
        {
            return false;
        }
        if let Some(lane) = &self.lane
            && entry.lane.as_deref() != Some(lane.as_str())
        {
            return false;
        }
        true
    }
}

pub(crate) fn parse_since(raw: &str) -> Result<chrono::DateTime<chrono::Utc>> {
    let s = raw.trim();
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Ok(dt.with_timezone(&chrono::Utc));
    }
    let unit = s
        .chars()
        .next_back()
        .with_context(|| format!("--since の形式が不正です: {raw}（例: 10m, 2h, 1d, RFC3339）"))?;
    let num = &s[..s.len() - unit.len_utf8()];
    let n: i64 = num
        .parse()
        .with_context(|| format!("--since の形式が不正です: {raw}（例: 10m, 2h, 1d, RFC3339）"))?;
    let secs = match unit {
        's' => n,
        'm' => n.saturating_mul(60),
        'h' => n.saturating_mul(3600),
        'd' => n.saturating_mul(86400),
        _ => anyhow::bail!("--since の単位が不正です: {raw}（s|m|h|d または RFC3339）"),
    };
    let delta = chrono::Duration::try_seconds(secs)
        .with_context(|| format!("--since の値が範囲外です: {raw}"))?;
    chrono::Utc::now()
        .checked_sub_signed(delta)
        .with_context(|| format!("--since の値が範囲外です: {raw}"))
}

pub(crate) fn parse_kdl_log_line(line: &str, file_stem: Option<&str>) -> Option<LogEntry> {
    let doc = club_kdl::Document::parse(line).ok()?;
    let node = doc.nodes().first()?;
    let level = LogLevel::parse(node.name())?.as_str().to_string();
    let ts = node.prop("ts").and_then(|v| v.as_string())?.to_string();
    let ts_utc = chrono::DateTime::parse_from_rfc3339(&ts)
        .ok()
        .map(|dt| dt.with_timezone(&chrono::Utc));
    let service = file_stem
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            node.prop("service")
                .and_then(|v| v.as_string())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "unknown".to_string());
    let target = node
        .prop("target")
        .and_then(|v| v.as_string())
        .map(str::to_string);
    let trace_id = node
        .prop("trace_id")
        .and_then(|v| v.as_string())
        .map(str::to_string);
    let repo = node
        .prop("repo")
        .and_then(|v| v.as_string())
        .map(str::to_string);
    let lane = node
        .prop("lane")
        .and_then(|v| v.as_string())
        .map(str::to_string);
    let session = node.prop("session").and_then(|v| v.as_integer());
    let elapsed_ms = node.prop("elapsed_ms").and_then(|v| v.as_integer());
    let bytes = node.prop("bytes").and_then(|v| v.as_integer());
    let err = node
        .prop("err")
        .and_then(|v| v.as_string())
        .map(str::to_string);
    let msg = node
        .arg(0)
        .and_then(|v| v.as_string())
        .unwrap_or("")
        .to_string();

    let mut fields = BTreeMap::new();
    for entry in node.entries() {
        let Some(key) = entry.name() else {
            continue;
        };
        let skip = match key {
            "ts" | "service" => true,
            "target" => target.is_some(),
            "trace_id" => trace_id.is_some(),
            "repo" => repo.is_some(),
            "lane" => lane.is_some(),
            "session" => session.is_some(),
            "elapsed_ms" => elapsed_ms.is_some(),
            "bytes" => bytes.is_some(),
            "err" => err.is_some(),
            _ => false,
        };
        if skip {
            continue;
        }
        let val = match entry.value() {
            club_kdl::Value::String(s) => serde_json::Value::String(s.to_string()),
            club_kdl::Value::Integer(n) => i64::try_from(*n).map_or_else(
                |_| serde_json::Value::String(n.to_string()),
                |v| serde_json::json!(v),
            ),
            club_kdl::Value::Float(f) => serde_json::Number::from_f64(*f)
                .map_or(serde_json::Value::Null, serde_json::Value::Number),
            club_kdl::Value::Bool(b) => serde_json::Value::Bool(*b),
            club_kdl::Value::Null => serde_json::Value::Null,
        };
        fields.insert(key.to_string(), val);
    }

    Some(LogEntry {
        ts,
        ts_utc,
        level,
        service,
        target,
        trace_id,
        repo,
        lane,
        session,
        elapsed_ms,
        bytes,
        err,
        msg,
        fields,
    })
}

pub(crate) fn discover_service_files(
    dir: &Path,
    services: &[String],
    explicit_dir: bool,
) -> Result<Vec<Vec<PathBuf>>> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound && !explicit_dir => return Ok(Vec::new()),
        Err(e) => {
            return Err(anyhow::Error::new(e)
                .context(format!("ログディレクトリを読めません: {}", dir.display())));
        }
    };
    let mut active_files: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                return false;
            };
            let Some(stem) = name.strip_suffix(".kdl.log") else {
                return false;
            };
            if services.is_empty() {
                return true;
            }
            services.iter().any(|s| stem == s)
        })
        .collect();
    active_files.sort();
    Ok(active_files
        .into_iter()
        .map(|active| {
            let mut chain = vec![active.clone()];
            for i in 1..=vp_paths::kdl_log::LOG_KEEP_FILES {
                let mut rotated = active.as_os_str().to_os_string();
                rotated.push(format!(".{i}"));
                let p = PathBuf::from(rotated);
                if p.is_file() {
                    chain.push(p);
                }
            }
            chain
        })
        .collect())
}

/// 1 つのファイルを末尾（または `max_len` スナップショット位置）から逆読みし、条件に一致する行を新しい順で集める。
/// 複数スレッド書き込みや時計補正でファイル内時刻が非単調になり得るため、`ts < since` 行でも早期打ち切りはしない。
fn read_matching_reverse(
    path: &Path,
    filter: &LogFilter,
    limit: usize,
    max_len: Option<u64>,
    file_stem: Option<&str>,
    out: &mut Vec<LogEntry>,
) -> io::Result<()> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut pos = max_len.map_or(file_len, |cap| file_len.min(cap));
    let mut carry: Vec<u8> = Vec::new();

    while pos > 0 && out.len() < limit {
        let to_read = (pos as usize).min(CHUNK_BYTES);
        pos -= to_read as u64;
        file.seek(SeekFrom::Start(pos))?;
        let mut buf = vec![0u8; to_read];
        file.read_exact(&mut buf)?;
        buf.extend_from_slice(&carry);
        carry.clear();

        let slice = if pos > 0 {
            if let Some(first_nl) = buf.iter().position(|&b| b == b'\n') {
                carry = buf[..first_nl].to_vec();
                &buf[first_nl + 1..]
            } else {
                carry = buf;
                continue;
            }
        } else {
            &buf[..]
        };

        for raw in slice.rsplit(|&b| b == b'\n') {
            process_raw_line(raw, filter, file_stem, out);
            if out.len() >= limit {
                return Ok(());
            }
        }
    }
    Ok(())
}

fn process_raw_line(
    raw: &[u8],
    filter: &LogFilter,
    file_stem: Option<&str>,
    out: &mut Vec<LogEntry>,
) {
    let Ok(line) = std::str::from_utf8(raw) else {
        return;
    };
    let line = line.trim_end_matches('\r');
    if line.is_empty() || !filter.pre_matches(line) {
        return;
    }
    if let Some(entry) = parse_kdl_log_line(line, file_stem)
        && filter.matches(&entry)
    {
        out.push(entry);
    }
}

pub(crate) fn active_file_stem(path: &Path) -> Option<&str> {
    path.file_name()?.to_str()?.strip_suffix(".kdl.log")
}

/// 現行ファイルの「末尾の改行直後」をスナップショットする（初回検索と `--follow` 開始位置の隙間・途中行欠落を防ぐ）。
fn snapshot_complete_end(path: &Path) -> u64 {
    let Ok(mut file) = File::open(path) else {
        return 0;
    };
    let Ok(meta) = file.metadata() else {
        return 0;
    };
    let mut pos = meta.len();
    while pos > 0 {
        let to_read = (pos as usize).min(4096);
        pos -= to_read as u64;
        if file.seek(SeekFrom::Start(pos)).is_err() {
            return 0;
        }
        let mut buf = vec![0u8; to_read];
        if file.read_exact(&mut buf).is_err() {
            return 0;
        }
        if let Some(idx) = buf.iter().rposition(|&b| b == b'\n') {
            return pos + idx as u64 + 1;
        }
    }
    0
}

#[derive(Debug, Clone, Copy, Default)]
struct FileCursor {
    offset: u64,
    #[cfg(unix)]
    ino: Option<u64>,
}

fn file_inode(meta: &fs::Metadata) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(meta.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

fn file_cursor_at_end(path: &Path) -> FileCursor {
    let offset = snapshot_complete_end(path);
    let ino = fs::metadata(path).ok().and_then(|m| file_inode(&m));
    FileCursor {
        offset,
        #[cfg(unix)]
        ino,
    }
}

fn cursor_needs_reset(prev: Option<FileCursor>, len: u64, ino: Option<u64>) -> bool {
    let Some(prev) = prev else {
        return true;
    };
    #[cfg(unix)]
    if prev.ino.is_some() && ino.is_some() && prev.ino != ino {
        return true;
    }
    #[cfg(not(unix))]
    let _ = ino;
    len < prev.offset
}

fn cmp_entry_ts(a: &LogEntry, b: &LogEntry) -> std::cmp::Ordering {
    // Option の順序（None < Some）をそのまま使い全順序を保証する。
    a.ts_utc.cmp(&b.ts_utc).then_with(|| a.ts.cmp(&b.ts))
}

fn query_logs_with_snapshots(
    dir: &Path,
    filter: &LogFilter,
    limit: usize,
    explicit_dir: bool,
    snapshots: Option<&BTreeMap<PathBuf, FileCursor>>,
) -> Result<Vec<LogEntry>> {
    // limit == 0 でも明示 --dir の読取可否は必ず検証する。
    let chains = discover_service_files(dir, &filter.services, explicit_dir)?;
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut all = Vec::new();
    for chain in chains {
        let Some(active) = chain.first() else {
            continue;
        };
        // --follow 時はスナップショットに無い新規サービスを初回検索から外し、二重出力を防ぐ（次の poll で 0 から拾う）。
        if snapshots.is_some_and(|m| !m.contains_key(active)) {
            continue;
        }
        let stem = active_file_stem(active);
        let mut svc_entries = Vec::new();
        for (idx, path) in chain.iter().enumerate() {
            if svc_entries.len() >= limit {
                break;
            }
            let max_len = if idx == 0 {
                snapshots.and_then(|m| m.get(path).map(|c| c.offset))
            } else {
                None
            };
            let _ = read_matching_reverse(path, filter, limit, max_len, stem, &mut svc_entries);
        }
        // 逆読みで新しい順に積まれた列を反転し、同一ミリ秒内の時系列順と -n 打ち切り境界を保つ。
        all.extend(svc_entries.into_iter().rev());
    }
    all.sort_by(cmp_entry_ts);
    if all.len() > limit {
        all.drain(..all.len() - limit);
    }
    Ok(all)
}

#[cfg(test)]
fn query_logs(dir: &Path, filter: &LogFilter, limit: usize) -> Vec<LogEntry> {
    query_logs_with_snapshots(dir, filter, limit, false, None).unwrap()
}

/// 端末出力向けに改行・ESC 等の制御文字をエスケープし、常に 1 レコード 1 行に保つ。
pub(crate) fn sanitize_human(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                for esc in c.escape_default() {
                    out.push(esc);
                }
            }
            c => out.push(c),
        }
    }
    out
}

fn format_human(entry: &LogEntry) -> String {
    let ts_short = sanitize_human(entry.ts.get(11..23).unwrap_or(&entry.ts));
    let lvl = format!("{:5}", entry.level.to_ascii_uppercase());
    let mut extras = Vec::new();
    if let Some(tr) = &entry.trace_id {
        extras.push(format!("trace={}", sanitize_human(tr)));
    }
    match (&entry.repo, &entry.lane) {
        (Some(repo), Some(lane)) => {
            extras.push(format!("{}/{}", sanitize_human(repo), sanitize_human(lane)))
        }
        (Some(repo), None) => extras.push(sanitize_human(repo)),
        (None, Some(lane)) => extras.push(format!("lane={}", sanitize_human(lane))),
        (None, None) => {}
    }
    if let Some(ms) = entry.elapsed_ms {
        extras.push(format!("{ms}ms"));
    }
    if let Some(bytes) = entry.bytes {
        extras.push(format!("{bytes}B"));
    }
    if let Some(err) = &entry.err {
        extras.push(format!("err={}", sanitize_human(err)));
    }
    for (k, v) in &entry.fields {
        let rendered = match v {
            serde_json::Value::String(s) => sanitize_human(s),
            other => other.to_string(),
        };
        extras.push(format!("{}={}", sanitize_human(k), rendered));
    }
    let service = sanitize_human(&entry.service);
    let msg = sanitize_human(&entry.msg);
    if extras.is_empty() {
        format!("{ts_short} {lvl} [{service}] {msg}")
    } else {
        format!("{ts_short} {lvl} [{service}] {msg} ({})", extras.join(" "))
    }
}

fn write_entry(stdout: &mut impl Write, entry: &LogEntry, json: bool) -> Result<()> {
    if json {
        writeln!(stdout, "{}", serde_json::to_string(entry)?)?;
    } else {
        writeln!(stdout, "{}", format_human(entry))?;
    }
    stdout.flush()?;
    Ok(())
}

pub fn run(args: LogsArgs) -> Result<()> {
    let explicit_dir = args.dir.is_some();
    let dir = args
        .dir
        .clone()
        .unwrap_or_else(vp_paths::kdl_log::chronista_log_dir);
    let filter = LogFilter::from_args(&args)?;
    let mut stdout = io::stdout().lock();

    let mut cursors: BTreeMap<PathBuf, FileCursor> = BTreeMap::new();
    if args.follow {
        for chain in discover_service_files(&dir, &filter.services, explicit_dir)? {
            if let Some(active) = chain.first() {
                cursors.insert(active.clone(), file_cursor_at_end(active));
            }
        }
    }
    let snapshot_ref = args.follow.then_some(&cursors);

    for entry in query_logs_with_snapshots(&dir, &filter, args.limit, explicit_dir, snapshot_ref)? {
        write_entry(&mut stdout, &entry, args.json)?;
    }

    if !args.follow {
        return Ok(());
    }

    let mut partials: BTreeMap<PathBuf, Vec<u8>> = BTreeMap::new();

    loop {
        std::thread::sleep(FOLLOW_POLL);
        let chains = discover_service_files(&dir, &filter.services, explicit_dir)?;
        let seen: std::collections::BTreeSet<PathBuf> =
            chains.iter().filter_map(|c| c.first().cloned()).collect();
        // 一覧から消えたファイルの古い cursor / partial を捨て、再作成時に先頭から読めるようにする。
        cursors.retain(|p, _| seen.contains(p));
        partials.retain(|p, _| seen.contains(p));

        let mut poll_batch = Vec::new();
        for chain in chains {
            let Some(active) = chain.into_iter().next() else {
                continue;
            };
            let Ok(meta) = fs::metadata(&active) else {
                cursors.remove(&active);
                partials.remove(&active);
                continue;
            };
            let len = meta.len();
            let ino = file_inode(&meta);
            let prev = cursors.get(&active).copied();
            let reset = cursor_needs_reset(prev, len, ino);
            let offset = if reset {
                partials.remove(&active);
                0
            } else {
                prev.map_or(0, |c| c.offset)
            };
            if len == offset {
                cursors.insert(
                    active,
                    FileCursor {
                        offset: len,
                        #[cfg(unix)]
                        ino,
                    },
                );
                continue;
            }
            if let Ok(mut f) = File::open(&active)
                && f.seek(SeekFrom::Start(offset)).is_ok()
            {
                let mut buf = Vec::new();
                if f.read_to_end(&mut buf).is_ok() {
                    cursors.insert(
                        active.clone(),
                        FileCursor {
                            offset: offset + buf.len() as u64,
                            #[cfg(unix)]
                            ino,
                        },
                    );
                    let mut combined = partials.remove(&active).unwrap_or_default();
                    combined.extend_from_slice(&buf);
                    let stem = active_file_stem(&active);
                    let mut start = 0;
                    for (i, &b) in combined.iter().enumerate() {
                        if b == b'\n' {
                            process_raw_line(&combined[start..i], &filter, stem, &mut poll_batch);
                            start = i + 1;
                        }
                    }
                    if start < combined.len() {
                        partials.insert(active, combined[start..].to_vec());
                    }
                }
            }
        }
        poll_batch.sort_by(cmp_entry_ts);
        for entry in poll_batch {
            write_entry(&mut stdout, &entry, args.json)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_logs_merges_services_filters_trace_level_and_formats_json() {
        let dir = tempfile::tempdir().unwrap();
        let d_path = dir.path().join("vp-daemon.kdl.log");
        let h_path = dir.path().join("chronista-hub-server.kdl.log");

        fs::write(
            &d_path,
            concat!(
                "debug ts=\"2026-12-29T04:00:00.100Z\" service=\"vp-daemon\" trace_id=\"tr_A\" \"skip debug\"\n",
                "info ts=\"2026-12-29T04:00:01.000Z\" service=\"vp-daemon\" trace_id=\"tr_A\" repo=\"vantage-point\" lane=\"lead\" bytes=64 \"hub register start\"\n",
                "warn ts=\"2026-12-29T04:00:03.000Z\" service=\"vp-daemon\" trace_id=\"tr_B\" repo=\"nexus\" err=\"timeout\" \"other trace\"\n",
            ),
        )
        .unwrap();
        fs::write(
            &h_path,
            "info ts=\"2026-12-29T04:00:02.000Z\" service=\"chronista-hub-server\" trace_id=\"tr_A\" elapsed_ms=14 \"register ok\"\n",
        )
        .unwrap();

        // trace_id 横断マージ（ts 昇順）
        let tr_filter = LogFilter {
            trace_id: Some("tr_A".into()),
            min_level: Some(LogLevel::Info),
            ..LogFilter::default()
        };
        let got = query_logs(dir.path(), &tr_filter, 50);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].service, "vp-daemon");
        assert_eq!(got[1].service, "chronista-hub-server");
        assert_eq!(got[1].elapsed_ms, Some(14));

        // level=warn 絞り込み
        let warn_filter = LogFilter {
            min_level: Some(LogLevel::Warn),
            ..LogFilter::default()
        };
        let warns = query_logs(dir.path(), &warn_filter, 50);
        assert_eq!(warns.len(), 1);
        assert_eq!(warns[0].trace_id.as_deref(), Some("tr_B"));

        // JSON 出力が valid JSONL
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&got[0]).unwrap()).unwrap();
        assert_eq!(v["service"], "vp-daemon");
        assert_eq!(v["bytes"], 64);
    }

    #[test]
    fn reverse_tail_reads_rotated_files_and_stops_at_limit() {
        let dir = tempfile::tempdir().unwrap();
        let active = dir.path().join("vp-daemon.kdl.log");
        let rotated = dir.path().join("vp-daemon.kdl.log.1");
        fs::write(
            &rotated,
            "info ts=\"2026-12-29T04:00:01.000Z\" service=\"vp-daemon\" \"old1\"\ninfo ts=\"2026-12-29T04:00:02.000Z\" service=\"vp-daemon\" \"old2\"\n",
        )
        .unwrap();
        fs::write(
            &active,
            "info ts=\"2026-12-29T04:00:03.000Z\" service=\"vp-daemon\" \"new1\"\n",
        )
        .unwrap();

        let got = query_logs(dir.path(), &LogFilter::default(), 2);
        let msgs: Vec<&str> = got.iter().map(|e| e.msg.as_str()).collect();
        assert_eq!(msgs, vec!["old2", "new1"]);
    }

    #[test]
    fn pre_filter_rejects_mismatched_level_before_parse() {
        let filter = LogFilter {
            min_level: Some(LogLevel::Warn),
            trace_id: Some("tr_HIT".into()),
            since_dt: Some(parse_since("2026-12-29T04:00:00.000Z").unwrap()),
            ..LogFilter::default()
        };
        assert!(!filter.pre_matches(
            "info ts=\"2026-12-29T04:01:00.000Z\" service=\"vp-daemon\" trace_id=\"tr_HIT\" \"low\""
        ));
        assert!(filter.pre_matches(
            "warn ts=\"2026-12-29T04:01:00.000Z\" service=\"vp-daemon\" trace_id=\"tr_HIT\" \"ok\""
        ));
    }

    #[test]
    fn service_filter_separates_profile_files_and_exposes_file_stem() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("vp-daemon.kdl.log"),
            "info ts=\"2026-12-29T04:00:01.000Z\" service=\"vp-daemon\" \"prod\"\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("vp-daemon-dev.kdl.log"),
            "info ts=\"2026-12-29T04:00:02.000Z\" service=\"vp-daemon\" \"dev\"\n",
        )
        .unwrap();

        let dev_filter = LogFilter {
            services: vec!["vp-daemon-dev".into()],
            ..LogFilter::default()
        };
        let dev = query_logs(dir.path(), &dev_filter, 10);
        assert_eq!(dev.len(), 1);
        assert_eq!(dev[0].service, "vp-daemon-dev");
        assert_eq!(dev[0].msg, "dev");

        let prod_filter = LogFilter {
            services: vec!["vp-daemon".into()],
            ..LogFilter::default()
        };
        let prod = query_logs(dir.path(), &prod_filter, 10);
        assert_eq!(prod.len(), 1);
        assert_eq!(prod[0].service, "vp-daemon");
        assert_eq!(prod[0].msg, "prod");
    }

    #[test]
    fn same_millisecond_entries_preserve_chronological_order_and_limit_tail() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("vp-daemon.kdl.log"),
            concat!(
                "info ts=\"2026-12-29T04:00:01.000Z\" service=\"vp-daemon\" \"A\"\n",
                "info ts=\"2026-12-29T04:00:01.000Z\" service=\"vp-daemon\" \"B\"\n",
                "info ts=\"2026-12-29T04:00:01.000Z\" service=\"vp-daemon\" \"C\"\n",
            ),
        )
        .unwrap();

        let all: Vec<String> = query_logs(dir.path(), &LogFilter::default(), 10)
            .into_iter()
            .map(|e| e.msg)
            .collect();
        assert_eq!(all, vec!["A", "B", "C"]);

        let tail2: Vec<String> = query_logs(dir.path(), &LogFilter::default(), 2)
            .into_iter()
            .map(|e| e.msg)
            .collect();
        assert_eq!(tail2, vec!["B", "C"]);
    }

    #[test]
    fn since_handles_out_of_order_timestamps_and_rejects_huge_values() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("vp-daemon.kdl.log"),
            concat!(
                "info ts=\"2026-12-29T04:00:01.000Z\" service=\"vp-daemon\" \"keep1\"\n",
                "info ts=\"2026-12-29T03:59:59.999Z\" service=\"vp-daemon\" \"drop\"\n",
                "info ts=\"2026-12-29T04:00:02.000Z\" service=\"vp-daemon\" \"keep2\"\n",
            ),
        )
        .unwrap();
        let filter = LogFilter {
            since_dt: Some(parse_since("2026-12-29T04:00:00.000Z").unwrap()),
            ..LogFilter::default()
        };
        let msgs: Vec<String> = query_logs(dir.path(), &filter, 10)
            .into_iter()
            .map(|e| e.msg)
            .collect();
        assert_eq!(msgs, vec!["keep1", "keep2"]);

        // 別プロパティ other_ts に古い時刻があっても ts で正しく判定する。
        let other_ts_dir = tempfile::tempdir().unwrap();
        fs::write(
            other_ts_dir.path().join("vp-daemon.kdl.log"),
            "info other_ts=\"2020-01-01T00:00:00.000Z\" ts=\"2026-12-29T04:00:00.000Z\" service=\"vp-daemon\" \"keep\"\n",
        )
        .unwrap();
        let other_ts_msgs: Vec<String> = query_logs(other_ts_dir.path(), &filter, 10)
            .into_iter()
            .map(|e| e.msg)
            .collect();
        assert_eq!(other_ts_msgs, vec!["keep"]);

        // ミリ秒未満の精度を落とさない
        let sub_ms = LogFilter {
            since_dt: Some(parse_since("2026-12-29T04:00:01.000100Z").unwrap()),
            ..LogFilter::default()
        };
        let sub_ms_msgs: Vec<String> = query_logs(dir.path(), &sub_ms, 10)
            .into_iter()
            .map(|e| e.msg)
            .collect();
        assert_eq!(sub_ms_msgs, vec!["keep2"]);

        // 異なる小数秒精度・タイムゾーンが混在しても実時刻昇順で並ぶ。
        let mixed_dir = tempfile::tempdir().unwrap();
        fs::write(
            mixed_dir.path().join("svc-a.kdl.log"),
            "info ts=\"2026-12-29T04:00:01.100Z\" service=\"svc-a\" \"earlier\"\n",
        )
        .unwrap();
        fs::write(
            mixed_dir.path().join("svc-b.kdl.log"),
            "info ts=\"2026-12-29T04:00:01.100001Z\" service=\"svc-b\" \"later\"\n",
        )
        .unwrap();
        let mixed: Vec<String> = query_logs(mixed_dir.path(), &LogFilter::default(), 10)
            .into_iter()
            .map(|e| e.msg)
            .collect();
        assert_eq!(mixed, vec!["earlier", "later"]);
        let mixed_last: Vec<String> = query_logs(mixed_dir.path(), &LogFilter::default(), 1)
            .into_iter()
            .map(|e| e.msg)
            .collect();
        assert_eq!(mixed_last, vec!["later"]);

        assert!(parse_since("9223372036854775807s").is_err());
        assert!(parse_since("999999999d").is_err());
        assert!(parse_since("10分").is_err());
    }

    #[test]
    fn escaped_trace_id_matches_after_skipping_raw_prefilter() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("vp-daemon.kdl.log"),
            concat!(
                "info ts=\"2026-12-29T04:00:01.000Z\" service=\"vp-daemon\" trace_id=\"tr_\\\"A\" \"escaped_quote\"\n",
                "info ts=\"2026-12-29T04:00:02.000Z\" service=\"vp-daemon\" trace_id=\"tr_\\u{41}\" \"escaped_ascii\"\n",
            ),
        )
        .unwrap();
        let quote_filter = LogFilter {
            trace_id: Some("tr_\"A".into()),
            ..LogFilter::default()
        };
        let got = query_logs(dir.path(), &quote_filter, 10);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].trace_id.as_deref(), Some("tr_\"A"));

        let ascii_filter = LogFilter {
            trace_id: Some("tr_A".into()),
            ..LogFilter::default()
        };
        let got_ascii = query_logs(dir.path(), &ascii_filter, 10);
        assert_eq!(got_ascii.len(), 1);
        assert_eq!(got_ascii[0].msg, "escaped_ascii");
    }

    #[test]
    fn follow_snapshot_excludes_bytes_appended_after_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vp-daemon.kdl.log");
        let new_svc = dir.path().join("vp-app.kdl.log");
        let first = "info ts=\"2026-12-29T04:00:01.000Z\" service=\"vp-daemon\" \"first\"\n";
        let second = "info ts=\"2026-12-29T04:00:02.000Z\" service=\"vp-daemon\" \"second\"\n";
        fs::write(&path, first).unwrap();
        let snap = file_cursor_at_end(&path);
        let mut snapshots = BTreeMap::new();
        snapshots.insert(path.clone(), snap);

        // スナップショット後に追記（+ 途中行）と新規サービスファイル作成
        fs::write(&path, format!("{first}{second}info ts=\"2026")).unwrap();
        fs::write(
            &new_svc,
            "info ts=\"2026-12-29T04:00:03.000Z\" service=\"vp-app\" \"later_svc\"\n",
        )
        .unwrap();
        let got = query_logs_with_snapshots(
            dir.path(),
            &LogFilter::default(),
            10,
            true,
            Some(&snapshots),
        )
        .unwrap();
        let msgs: Vec<String> = got.into_iter().map(|e| e.msg).collect();
        assert_eq!(msgs, vec!["first"]);
        assert_eq!(
            snapshot_complete_end(&path),
            (first.len() + second.len()) as u64
        );
    }

    #[test]
    fn follow_cursor_resets_on_truncate_and_inode_change() {
        let prev = FileCursor {
            offset: 1000,
            #[cfg(unix)]
            ino: Some(42),
        };
        assert!(cursor_needs_reset(Some(prev), 0, Some(42)));
        assert!(cursor_needs_reset(Some(prev), 500, Some(42)));
        #[cfg(unix)]
        assert!(cursor_needs_reset(Some(prev), 1200, Some(99)));
        assert!(!cursor_needs_reset(Some(prev), 1200, Some(42)));
    }

    #[test]
    fn format_human_shows_fields_lane_and_escapes_control_chars() {
        let line = "warn ts=\"2026-12-29T04:00:00.000Z\" service=\"vp-app\" lane=\"x\" error=\"Invalid byte 3\" \"failed\\nline2 \\u{1b}[31mred\"";
        let entry = parse_kdl_log_line(line, Some("vp-app")).unwrap();
        let formatted = format_human(&entry);
        assert!(!formatted.contains('\n'));
        assert!(!formatted.contains('\u{1b}'));
        assert!(formatted.contains("lane=x"));
        assert!(formatted.contains("error=Invalid byte 3"));
        assert!(formatted.contains("failed\\nline2"));

        let esc_ts = parse_kdl_log_line(
            "info ts=\"\\u{1b}[31m\" service=\"svc\" \"ok\"",
            Some("svc"),
        )
        .unwrap();
        assert!(!format_human(&esc_ts).contains('\u{1b}'));

        let wrong_types = parse_kdl_log_line(
            "info ts=\"2026-12-29T04:00:00.000Z\" service=\"a\" session=\"ses_abc\" elapsed_ms=1.5 bytes=\"7\" err=#true repo=3 \"hello\"",
            Some("a"),
        )
        .unwrap();
        assert_eq!(
            wrong_types.fields.get("session").and_then(|v| v.as_str()),
            Some("ses_abc")
        );
        assert_eq!(
            wrong_types
                .fields
                .get("elapsed_ms")
                .and_then(|v| v.as_f64()),
            Some(1.5)
        );
        assert_eq!(
            wrong_types.fields.get("bytes").and_then(|v| v.as_str()),
            Some("7")
        );
        assert_eq!(
            wrong_types.fields.get("err").and_then(|v| v.as_bool()),
            Some(true)
        );
        assert_eq!(
            wrong_types.fields.get("repo").and_then(|v| v.as_i64()),
            Some(3)
        );
    }

    #[test]
    fn cmp_entry_ts_is_total_order_and_quoted_level_passes_prefilter() {
        let dir = tempfile::tempdir().unwrap();
        let mut lines = String::new();
        for i in 0..40 {
            lines.push_str(&format!(
                "info ts=\"2026-12-29T10:00:{i:02}+09:00\" service=\"a\" \"tz{i}\"\n"
            ));
            lines.push_str(&format!(
                "info ts=\"2026-12-29T02:00:{i:02}Z\" service=\"a\" \"utc{i}\"\n"
            ));
            lines.push_str(&format!(
                "info ts=\"2026-12-29T05:00:{i:02}\" service=\"a\" \"bad{i}\"\n"
            ));
        }
        lines.push_str("\"info\" ts=\"2026-12-29T03:00:00.000Z\" service=\"a\" \"quoted_level\"\n");
        fs::write(dir.path().join("a.kdl.log"), lines).unwrap();
        let filter = LogFilter {
            min_level: Some(LogLevel::Info),
            ..LogFilter::default()
        };
        let got = query_logs(dir.path(), &filter, 200);
        assert_eq!(got.len(), 121);
        assert!(got.iter().any(|e| e.msg == "quoted_level"));
    }

    #[test]
    fn explicit_invalid_dir_returns_error() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("not-a-dir");
        fs::write(&file, "hello").unwrap();
        assert!(discover_service_files(&file, &[], true).is_err());
        assert!(discover_service_files(&dir.path().join("missing"), &[], true).is_err());
        assert!(
            query_logs_with_snapshots(
                &dir.path().join("missing"),
                &LogFilter::default(),
                0,
                true,
                None
            )
            .is_err()
        );
        assert!(
            discover_service_files(&dir.path().join("missing"), &[], false)
                .unwrap()
                .is_empty()
        );
    }
}
