//! `vp logs` — Chronista 共通 1 行 KDL v2 ログ（`~/.local/state/chronista/log/*.kdl.log`）の横断 reader。
//!
//! 速く読むための 2 段構成:
//! 1. バイト列/文字列の高速 pre-filter（行頭 level・固定書式 `ts="..."` 辞書順比較・`trace_id`/keyword 部分一致）
//! 2. 条件を通った行だけ `club_kdl::Document::parse` で厳密検証・整形（`--json` または人間向け 1 行）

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

#[derive(Debug, Clone, Default)]
struct LogFilter {
    services: Vec<String>,
    trace_id: Option<String>,
    min_level: Option<LogLevel>,
    repo: Option<String>,
    lane: Option<String>,
    since_ts: Option<String>,
}

impl LogFilter {
    fn from_args(args: &LogsArgs) -> Result<Self> {
        let min_level = match args.level.as_deref() {
            Some(raw) => Some(LogLevel::parse(raw).with_context(|| {
                format!("不明なログレベル: {raw}（trace|debug|info|warn|error）")
            })?),
            None => None,
        };
        let since_ts = match args.since.as_deref() {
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
            since_ts,
        })
    }

    /// `club_kdl::Document::parse` の前に掛ける高速文字列 pre-filter。
    fn pre_matches(&self, line: &str) -> bool {
        if line.is_empty() {
            return false;
        }
        if let Some(min) = self.min_level {
            let Some(lvl) = LogLevel::parse_line_prefix(line) else {
                return false;
            };
            if lvl < min {
                return false;
            }
        }
        if let Some(since) = &self.since_ts
            && let Some(ts) = extract_quoted_prop_fast(line, "ts=\"")
            && ts < since.as_str()
        {
            return false;
        }
        if let Some(trace) = &self.trace_id
            && !line.contains(trace.as_str())
        {
            return false;
        }
        if let Some(repo) = &self.repo
            && !line.contains(repo.as_str())
        {
            return false;
        }
        if let Some(lane) = &self.lane
            && !line.contains(lane.as_str())
        {
            return false;
        }
        true
    }

    fn matches(&self, entry: &LogEntry) -> bool {
        if let Some(min) = self.min_level
            && LogLevel::parse(&entry.level).is_none_or(|lvl| lvl < min)
        {
            return false;
        }
        if !self.services.is_empty()
            && !self
                .services
                .iter()
                .any(|s| s == &entry.service || entry.service.starts_with(&format!("{s}-")))
        {
            return false;
        }
        if let Some(since) = &self.since_ts
            && entry.ts < *since
        {
            return false;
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

fn extract_quoted_prop_fast<'a>(line: &'a str, needle: &str) -> Option<&'a str> {
    let start = line.find(needle)? + needle.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

fn parse_since(raw: &str) -> Result<String> {
    let s = raw.trim();
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Ok(dt
            .with_timezone(&chrono::Utc)
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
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
    let cutoff = chrono::Utc::now() - chrono::Duration::seconds(secs);
    Ok(cutoff.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

fn parse_kdl_log_line(line: &str) -> Option<LogEntry> {
    let doc = club_kdl::Document::parse(line).ok()?;
    let node = doc.nodes().first()?;
    let level = LogLevel::parse(node.name())?.as_str().to_string();
    let ts = node.prop("ts").and_then(|v| v.as_string())?.to_string();
    let service = node
        .prop("service")
        .and_then(|v| v.as_string())
        .unwrap_or("unknown")
        .to_string();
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
        if matches!(
            key,
            "ts" | "service"
                | "target"
                | "trace_id"
                | "repo"
                | "lane"
                | "session"
                | "elapsed_ms"
                | "bytes"
                | "err"
        ) {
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

fn discover_service_files(dir: &Path, services: &[String]) -> Vec<Vec<PathBuf>> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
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
            services
                .iter()
                .any(|s| stem == s || stem.starts_with(&format!("{s}-")))
        })
        .collect();
    active_files.sort();
    active_files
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
        .collect()
}

/// 1 つのファイルを末尾から逆読みし、条件に一致する行を新しい順で集める。
/// 戻り値 `Ok(true)` は `since` 境界より古い行に到達したため、これ以上古いローテ世代を読まないでよいことを表す。
fn read_matching_reverse(
    path: &Path,
    filter: &LogFilter,
    limit: usize,
    out: &mut Vec<LogEntry>,
) -> io::Result<bool> {
    let mut file = File::open(path)?;
    let mut pos = file.metadata()?.len();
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
            if !process_raw_line(raw, filter, out) {
                return Ok(true);
            }
            if out.len() >= limit {
                return Ok(false);
            }
        }
    }
    Ok(false)
}

/// `false` を返したら `since` より古いため打ち切り。
fn process_raw_line(raw: &[u8], filter: &LogFilter, out: &mut Vec<LogEntry>) -> bool {
    let Ok(line) = std::str::from_utf8(raw) else {
        return true;
    };
    let line = line.trim_end_matches('\r');
    if line.is_empty() {
        return true;
    }
    if let Some(since) = &filter.since_ts
        && let Some(ts) = extract_quoted_prop_fast(line, "ts=\"")
        && ts < since.as_str()
    {
        return false;
    }
    if !filter.pre_matches(line) {
        return true;
    }
    if let Some(entry) = parse_kdl_log_line(line)
        && filter.matches(&entry)
    {
        out.push(entry);
    }
    true
}

fn query_logs(dir: &Path, filter: &LogFilter, limit: usize) -> Vec<LogEntry> {
    if limit == 0 {
        return Vec::new();
    }
    let chains = discover_service_files(dir, &filter.services);
    let mut all = Vec::new();
    for chain in chains {
        let mut svc_entries = Vec::new();
        for path in chain {
            if svc_entries.len() >= limit {
                break;
            }
            if read_matching_reverse(&path, filter, limit, &mut svc_entries).unwrap_or(false) {
                break;
            }
        }
        all.extend(svc_entries);
    }
    all.sort_by(|a, b| a.ts.cmp(&b.ts));
    if all.len() > limit {
        all.drain(..all.len() - limit);
    }
    all
}

fn format_human(entry: &LogEntry) -> String {
    let ts_short = entry.ts.get(11..23).unwrap_or(&entry.ts);
    let lvl = format!("{:5}", entry.level.to_ascii_uppercase());
    let mut extras = Vec::new();
    if let Some(tr) = &entry.trace_id {
        extras.push(format!("trace={tr}"));
    }
    if let Some(repo) = &entry.repo {
        extras.push(match &entry.lane {
            Some(lane) => format!("{repo}/{lane}"),
            None => repo.clone(),
        });
    }
    if let Some(ms) = entry.elapsed_ms {
        extras.push(format!("{ms}ms"));
    }
    if let Some(bytes) = entry.bytes {
        extras.push(format!("{bytes}B"));
    }
    if let Some(err) = &entry.err {
        extras.push(format!("err={err}"));
    }
    if extras.is_empty() {
        format!("{ts_short} {lvl} [{}] {}", entry.service, entry.msg)
    } else {
        format!(
            "{ts_short} {lvl} [{}] {} ({})",
            entry.service,
            entry.msg,
            extras.join(" ")
        )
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
    let dir = args
        .dir
        .clone()
        .unwrap_or_else(vp_paths::kdl_log::chronista_log_dir);
    let filter = LogFilter::from_args(&args)?;
    let mut stdout = io::stdout().lock();

    for entry in query_logs(&dir, &filter, args.limit) {
        write_entry(&mut stdout, &entry, args.json)?;
    }

    if !args.follow {
        return Ok(());
    }

    let mut offsets: BTreeMap<PathBuf, u64> = BTreeMap::new();
    for chain in discover_service_files(&dir, &filter.services) {
        if let Some(active) = chain.first() {
            let len = fs::metadata(active).map(|m| m.len()).unwrap_or(0);
            offsets.insert(active.clone(), len);
        }
    }
    let mut partials: BTreeMap<PathBuf, Vec<u8>> = BTreeMap::new();

    loop {
        std::thread::sleep(FOLLOW_POLL);
        for chain in discover_service_files(&dir, &filter.services) {
            let Some(active) = chain.into_iter().next() else {
                continue;
            };
            let len = fs::metadata(&active).map(|m| m.len()).unwrap_or(0);
            let mut offset = *offsets.get(&active).unwrap_or(&0);
            if len < offset {
                offset = 0;
                partials.remove(&active);
            }
            if len == offset {
                offsets.entry(active).or_insert(len);
                continue;
            }
            if let Ok(mut f) = File::open(&active)
                && f.seek(SeekFrom::Start(offset)).is_ok()
            {
                let mut buf = Vec::new();
                if f.read_to_end(&mut buf).is_ok() {
                    offsets.insert(active.clone(), offset + buf.len() as u64);
                    let mut combined = partials.remove(&active).unwrap_or_default();
                    combined.extend_from_slice(&buf);
                    let mut start = 0;
                    for (i, &b) in combined.iter().enumerate() {
                        if b == b'\n' {
                            let mut batch = Vec::new();
                            let _ = process_raw_line(&combined[start..i], &filter, &mut batch);
                            for entry in batch {
                                write_entry(&mut stdout, &entry, args.json)?;
                            }
                            start = i + 1;
                        }
                    }
                    if start < combined.len() {
                        partials.insert(active, combined[start..].to_vec());
                    }
                }
            }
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
    fn pre_filter_rejects_mismatched_level_and_trace_before_parse() {
        let filter = LogFilter {
            min_level: Some(LogLevel::Warn),
            trace_id: Some("tr_HIT".into()),
            since_ts: Some("2026-12-29T04:00:00.000Z".into()),
            ..LogFilter::default()
        };
        assert!(!filter.pre_matches(
            "info ts=\"2026-12-29T04:01:00.000Z\" service=\"vp-daemon\" trace_id=\"tr_HIT\" \"low\""
        ));
        assert!(!filter.pre_matches(
            "warn ts=\"2026-12-29T03:59:59.000Z\" service=\"vp-daemon\" trace_id=\"tr_HIT\" \"old\""
        ));
        assert!(!filter.pre_matches(
            "warn ts=\"2026-12-29T04:01:00.000Z\" service=\"vp-daemon\" trace_id=\"tr_NO\" \"miss\""
        ));
        assert!(filter.pre_matches(
            "warn ts=\"2026-12-29T04:01:00.000Z\" service=\"vp-daemon\" trace_id=\"tr_HIT\" \"ok\""
        ));
    }
}
