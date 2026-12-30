//! `vp stats` — Chronista 監視基盤のヘルススナップショット & 派生 SQLite 集計 CLI。
//!
//! - Live Snapshot: `/api/health`（または `resident.json` フォールバック）+ 既知 PID 限定の
//!   オンデマンド `sysinfo` 計測（`refresh_all()` は絶対に呼ばない）。
//! - Log Rollups: `log_index::open_and_sync`（利用時差分 SQLite、SurrealDB 非依存）から
//!   Bokka / Engines / Daemon RPC / Logs を集計する。

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::Args;
use rusqlite::{Connection, params_from_iter, types::Value as SqlValue};
use serde::Serialize;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

use super::log_index::{self, SyncSummary};
use super::logs::{discover_service_files, parse_since, sanitize_human};

const HEALTH_TIMEOUT: Duration = Duration::from_millis(1200);

#[derive(Debug, Clone, Args)]
pub struct StatsArgs {
    /// 集計対象の時間窓（例: `1h`, `24h`, `7d`, `30m`, `all`, RFC 3339。既定: `24h`）
    #[arg(long, default_value = "24h")]
    pub since: String,
    /// 対象 service 名で絞り込み（複数指定可、例: `--service vp-daemon`）
    #[arg(long = "service")]
    pub services: Vec<String>,
    /// Daemon RPC 上位表示件数（既定: 15）
    #[arg(long, default_value_t = 15)]
    pub top: usize,
    /// 構造化 JSON を 1 回出力
    #[arg(long)]
    pub json: bool,
    /// ログディレクトリを明示上書き（省略時は `CHRONISTA_LOG_DIR` / XDG 既定）
    #[arg(long)]
    pub dir: Option<PathBuf>,
    /// 派生 SQLite 索引パスを明示上書き（省略時は `~/.cache/chronista/log-index.sqlite`）
    #[arg(long)]
    pub index: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct StatsReport {
    pub generated_at: String,
    pub window: WindowInfo,
    pub index: SyncSummary,
    pub live: LiveSnapshot,
    pub bokka: Vec<BokkaStatRow>,
    pub engines: Vec<EngineStatRow>,
    pub rpc: Vec<RpcStatRow>,
    pub logs: LogStorageSummary,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WindowInfo {
    pub since: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since_rfc3339: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct LiveSnapshot {
    pub overall: &'static str,
    pub daemon: DaemonLive,
    pub vp_app: AppLive,
    pub bokka: BokkaLive,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hub: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub devices: Option<ServiceBrief>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<LinkBrief>,
}

impl LiveSnapshot {
    #[cfg(test)]
    pub(crate) fn down() -> Self {
        Self {
            overall: "down",
            daemon: DaemonLive {
                status: "down",
                pid: None,
                version: None,
                uptime_s: None,
                rss_mb: None,
                cpu_pct: None,
                open_repos: None,
                log_dir_bytes: None,
            },
            vp_app: AppLive {
                status: "down",
                pid: None,
                rss_mb: None,
                cpu_pct: None,
            },
            bokka: BokkaLive {
                status: "down",
                state: None,
                backend: None,
                model: None,
                endpoint: None,
                pid: None,
                rss_mb: None,
                cpu_pct: None,
                n_ctx: None,
                is_processing: None,
                probe_ms: None,
                prompt_tokens_total: None,
                tokens_predicted_total: None,
            },
            hub: None,
            devices: None,
            link: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct DaemonLive {
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uptime_s: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rss_mb: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_pct: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_repos: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_dir_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct AppLive {
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rss_mb: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_pct: Option<f32>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct BokkaLive {
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rss_mb: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_pct: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub n_ctx: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_processing: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_tokens_total: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens_predicted_total: Option<u64>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ServiceBrief {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub devices: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gears_present: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gears_held: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lnx_connected: Option<bool>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LinkBrief {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub surfaces: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct BokkaStatRow {
    pub role: String,
    pub brain: String,
    pub model: String,
    pub calls: u64,
    pub ok: u64,
    pub skipped: u64,
    pub err: u64,
    pub timeout: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avg_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub p95_ms: Option<i64>,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct EngineStatRow {
    pub engine: String,
    pub mode: String,
    pub spawn_ok: u64,
    pub spawn_err: u64,
    pub turn_done: u64,
    pub turn_err: u64,
    pub disconnect: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub err_rate_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_avg_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_p95_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RpcStatRow {
    pub method: String,
    pub count: u64,
    pub err: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub p50_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub p95_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LogServiceSize {
    pub service: String,
    pub files: usize,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LogStorageSummary {
    pub total_files: usize,
    pub total_bytes: u64,
    pub services: Vec<LogServiceSize>,
}

struct OnDemandPidSampler {
    system: System,
    pids: Vec<Pid>,
    first_at: Instant,
}

impl OnDemandPidSampler {
    fn begin(raw_pids: &[u32]) -> Option<Self> {
        let mut pids: Vec<Pid> = Vec::new();
        for &raw in raw_pids {
            if raw == 0 {
                continue;
            }
            let pid = Pid::from_u32(raw);
            if !pids.contains(&pid) {
                pids.push(pid);
            }
        }
        if pids.is_empty() {
            return None;
        }
        let mut system = System::new();
        let kind = ProcessRefreshKind::nothing().with_memory().with_cpu();
        system.refresh_processes_specifics(ProcessesToUpdate::Some(&pids), true, kind);
        Some(Self {
            system,
            pids,
            first_at: Instant::now(),
        })
    }

    fn finish(mut self) -> HashMap<u32, (f64, f32)> {
        let min_wait = sysinfo::MINIMUM_CPU_UPDATE_INTERVAL;
        let elapsed = self.first_at.elapsed();
        if elapsed < min_wait {
            std::thread::sleep(min_wait - elapsed);
        }
        let kind = ProcessRefreshKind::nothing().with_memory().with_cpu();
        self.system
            .refresh_processes_specifics(ProcessesToUpdate::Some(&self.pids), true, kind);
        let mut out = HashMap::new();
        for pid in &self.pids {
            if let Some(p) = self.system.process(*pid) {
                let rss_mb = ((p.memory() as f64 / (1024.0 * 1024.0)) * 10.0).round() / 10.0;
                let cpu = p.cpu_usage();
                let cpu_pct = if cpu.is_finite() {
                    (cpu * 10.0).round() / 10.0
                } else {
                    0.0
                };
                out.insert(pid.as_u32(), (rss_mb, cpu_pct));
            }
        }
        out
    }
}

fn fetch_daemon_health(port: u16) -> Option<serde_json::Value> {
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(HEALTH_TIMEOUT)
        .build()
        .ok()?;
    for host in ["[::1]", "127.0.0.1"] {
        let url = format!("http://{host}:{port}/api/health");
        if let Ok(resp) = client.get(&url).send()
            && resp.status().is_success()
            && let Ok(val) = resp.json::<serde_json::Value>()
        {
            return Some(val);
        }
    }
    None
}

fn discover_vp_app_pid() -> Option<u32> {
    #[cfg(unix)]
    {
        let out = Command::new("pgrep").args(["-x", "vp-app"]).output().ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        text.lines()
            .filter_map(|line| line.trim().parse::<u32>().ok())
            .find(|&p| p != 0 && vp_bokka::resident::pid_alive(p) != Some(false))
    }
    #[cfg(windows)]
    {
        let out = Command::new("tasklist")
            .args(["/FI", "IMAGENAME eq vp-app.exe", "/FO", "CSV", "/NH"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            let mut cols = line.split("\",\"");
            let _img = cols.next();
            if let Some(pid_col) = cols.next()
                && let Ok(pid) = pid_col.trim_matches('"').trim().parse::<u32>()
                && pid != 0
            {
                return Some(pid);
            }
        }
        None
    }
    #[cfg(not(any(unix, windows)))]
    {
        None
    }
}

fn bokka_status_label(st: &vp_bokka::resident::ResidentStatus) -> &'static str {
    use vp_bokka::resident::ResidentState;
    match st.state {
        ResidentState::Ready => {
            if st.latency_ms.is_some_and(|ms| ms > 1000) {
                "degraded"
            } else {
                "ok"
            }
        }
        ResidentState::Starting | ResidentState::Unavailable => "degraded",
        ResidentState::Disabled | ResidentState::Idle => "idle",
        ResidentState::Stopped => "down",
    }
}

fn parse_static_bokka_status(raw: &str) -> &'static str {
    match raw {
        "ok" => "ok",
        "degraded" => "degraded",
        "idle" => "idle",
        _ => "down",
    }
}

fn uptime_from_started_at(started_at: &str) -> Option<u64> {
    let dt = chrono::DateTime::parse_from_rfc3339(started_at).ok()?;
    let secs = chrono::Utc::now()
        .signed_duration_since(dt.with_timezone(&chrono::Utc))
        .num_seconds();
    u64::try_from(secs.max(0)).ok()
}

fn build_live_snapshot(
    health: Option<&serde_json::Value>,
    fallback_bokka: Option<&vp_bokka::resident::ResidentStatus>,
    app_pid: Option<u32>,
    sampled: &HashMap<u32, (f64, f32)>,
    log_total_bytes: u64,
    explicit_dir: bool,
    filtered_services: bool,
) -> LiveSnapshot {
    let daemon = match health {
        Some(h) => {
            let pid = h
                .get("pid")
                .and_then(|v| v.as_u64())
                .and_then(|p| u32::try_from(p).ok());
            let version = h
                .get("version")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let proc_obj = h.get("process");
            let uptime_s = proc_obj
                .and_then(|p| p.get("uptime_s"))
                .and_then(|v| v.as_u64())
                .or_else(|| {
                    h.get("started_at")
                        .and_then(|v| v.as_str())
                        .and_then(uptime_from_started_at)
                });
            let (rss_mb, cpu_pct) = match (
                proc_obj
                    .and_then(|p| p.get("rss_mb"))
                    .and_then(|v| v.as_f64()),
                proc_obj
                    .and_then(|p| p.get("cpu_pct"))
                    .and_then(|v| v.as_f64())
                    .map(|c| c as f32),
            ) {
                (Some(r), Some(c)) => (Some(r), Some(c)),
                _ => pid
                    .and_then(|p| sampled.get(&p))
                    .map_or((None, None), |&(r, c)| (Some(r), Some(c))),
            };
            let open_repos = h.get("processes").and_then(|v| v.as_array()).map(Vec::len);
            let log_dir_bytes = if !explicit_dir {
                proc_obj
                    .and_then(|p| p.get("log_dir_bytes"))
                    .and_then(|v| v.as_u64())
                    .or_else(|| (!filtered_services).then_some(log_total_bytes))
            } else {
                (!filtered_services).then_some(log_total_bytes)
            };
            let raw_status = h.get("status").and_then(|v| v.as_str()).unwrap_or("ok");
            let status = if raw_status == "ok" { "ok" } else { "degraded" };
            DaemonLive {
                status,
                pid,
                version,
                uptime_s,
                rss_mb,
                cpu_pct,
                open_repos,
                log_dir_bytes,
            }
        }
        None => DaemonLive {
            status: "down",
            pid: None,
            version: None,
            uptime_s: None,
            rss_mb: None,
            cpu_pct: None,
            open_repos: None,
            log_dir_bytes: (!filtered_services).then_some(log_total_bytes),
        },
    };

    let vp_app = match app_pid {
        Some(pid) => {
            let (rss_mb, cpu_pct) = sampled
                .get(&pid)
                .map_or((None, None), |&(r, c)| (Some(r), Some(c)));
            AppLive {
                status: "ok",
                pid: Some(pid),
                rss_mb,
                cpu_pct,
            }
        }
        None => AppLive {
            status: "down",
            pid: None,
            rss_mb: None,
            cpu_pct: None,
        },
    };

    let health_bokka = health
        .and_then(|h| h.get("services"))
        .and_then(|s| s.get("bokka"));
    let proc_obj = health.and_then(|h| h.get("process"));

    let bokka = if let Some(b) = health_bokka {
        let status =
            parse_static_bokka_status(b.get("status").and_then(|v| v.as_str()).unwrap_or("down"));
        let d = b.get("detail");
        let m = d.and_then(|d| d.get("metrics"));
        let pid = d
            .and_then(|d| d.get("pid"))
            .and_then(|v| v.as_u64())
            .and_then(|p| u32::try_from(p).ok());
        let (rss_mb, cpu_pct) = match (
            proc_obj
                .and_then(|p| p.get("bokka_rss_mb"))
                .and_then(|v| v.as_f64()),
            proc_obj
                .and_then(|p| p.get("bokka_cpu_pct"))
                .and_then(|v| v.as_f64())
                .map(|c| c as f32),
        ) {
            (Some(r), c) => (Some(r), c),
            _ => pid
                .and_then(|p| sampled.get(&p))
                .map_or((None, None), |&(r, c)| (Some(r), Some(c))),
        };
        BokkaLive {
            status,
            state: d
                .and_then(|d| d.get("state"))
                .and_then(|v| v.as_str())
                .map(str::to_string),
            backend: d
                .and_then(|d| d.get("backend"))
                .and_then(|v| v.as_str())
                .map(str::to_string),
            model: d
                .and_then(|d| d.get("model"))
                .and_then(|v| v.as_str())
                .map(str::to_string),
            endpoint: d
                .and_then(|d| d.get("endpoint"))
                .and_then(|v| v.as_str())
                .map(str::to_string),
            pid,
            rss_mb,
            cpu_pct,
            n_ctx: m.and_then(|m| m.get("n_ctx")).and_then(|v| v.as_u64()),
            is_processing: m
                .and_then(|m| m.get("is_processing"))
                .and_then(|v| v.as_bool()),
            probe_ms: d.and_then(|d| d.get("probe_ms")).and_then(|v| v.as_u64()),
            prompt_tokens_total: m
                .and_then(|m| m.get("prompt_tokens_total"))
                .and_then(|v| v.as_u64()),
            tokens_predicted_total: m
                .and_then(|m| m.get("tokens_predicted_total"))
                .and_then(|v| v.as_u64()),
        }
    } else if let Some(st) = fallback_bokka {
        let pid = st.pid;
        let (rss_mb, cpu_pct) = pid
            .and_then(|p| sampled.get(&p))
            .map_or((None, None), |&(r, c)| (Some(r), Some(c)));
        BokkaLive {
            status: bokka_status_label(st),
            state: Some(st.state.label().to_string()),
            backend: Some(st.backend.clone()),
            model: st.chat_model.clone(),
            endpoint: st.endpoint.clone(),
            pid,
            rss_mb,
            cpu_pct,
            n_ctx: st.metrics.as_ref().and_then(|m| m.n_ctx),
            is_processing: st.metrics.as_ref().and_then(|m| m.is_processing),
            probe_ms: st.latency_ms,
            prompt_tokens_total: st.metrics.as_ref().and_then(|m| m.prompt_tokens_total),
            tokens_predicted_total: st.metrics.as_ref().and_then(|m| m.tokens_predicted_total),
        }
    } else {
        BokkaLive {
            status: "down",
            state: None,
            backend: None,
            model: None,
            endpoint: None,
            pid: None,
            rss_mb: None,
            cpu_pct: None,
            n_ctx: None,
            is_processing: None,
            probe_ms: None,
            prompt_tokens_total: None,
            tokens_predicted_total: None,
        }
    };

    let hub = health
        .and_then(|h| h.get("hub"))
        .and_then(|v| v.as_str())
        .map(str::to_string);

    let devices = health
        .and_then(|h| h.get("services"))
        .and_then(|s| s.get("devices"))
        .map(|dev| {
            let d = dev.get("detail");
            ServiceBrief {
                status: dev
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string(),
                devices: d.and_then(|d| d.get("devices")).and_then(|v| v.as_u64()),
                gears_present: d
                    .and_then(|d| d.get("gears_present"))
                    .and_then(|v| v.as_u64()),
                gears_held: d.and_then(|d| d.get("gears_held")).and_then(|v| v.as_u64()),
                lnx_connected: d
                    .and_then(|d| d.get("lnx_connected"))
                    .and_then(|v| v.as_bool()),
            }
        });

    let link = health
        .and_then(|h| h.get("services"))
        .and_then(|s| s.get("link"))
        .map(|lnk| {
            let d = lnk.get("detail");
            LinkBrief {
                status: lnk
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string(),
                surfaces: d
                    .and_then(|d| d.get("surfaces"))
                    .and_then(|v| v.as_array())
                    .map(Vec::len),
                active: d
                    .and_then(|d| d.get("active"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
            }
        });

    let overall = if daemon.status == "down" {
        "down"
    } else if daemon.status == "degraded" || matches!(bokka.status, "degraded" | "down") {
        "degraded"
    } else {
        "ok"
    };

    LiveSnapshot {
        overall,
        daemon,
        vp_app,
        bokka,
        hub,
        devices,
        link,
    }
}

fn nearest_rank_percentile(sorted: &[i64], pct: u32) -> Option<i64> {
    if sorted.is_empty() {
        return None;
    }
    let rank = (sorted.len() as u128 * u128::from(pct)).div_ceil(100);
    let idx = usize::try_from(rank.saturating_sub(1))
        .unwrap_or(sorted.len() - 1)
        .min(sorted.len() - 1);
    Some(sorted[idx])
}

fn avg_rounded(values: &[i64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let sum: i128 = values.iter().map(|&v| i128::from(v)).sum();
    let avg = sum as f64 / values.len() as f64;
    Some((avg * 10.0).round() / 10.0)
}

fn top_reason_from_counts(counts: &HashMap<String, u64>) -> Option<String> {
    counts
        .iter()
        .max_by(|(ka, va), (kb, vb)| va.cmp(vb).then_with(|| kb.cmp(ka)))
        .map(|(k, _)| k.clone())
}

fn build_filter_clause(
    target: &str,
    since_dt: Option<chrono::DateTime<chrono::Utc>>,
    services: &[String],
) -> (String, Vec<SqlValue>) {
    let mut clauses = vec!["target = ?".to_string()];
    let mut params = vec![SqlValue::Text(target.to_string())];
    if let Some(dt) = since_dt {
        let since_ms = dt.timestamp_millis();
        if let Some(since_ns) = dt.timestamp_nanos_opt() {
            clauses.push(
                "ts_ms >= ? AND ((ts_ns IS NOT NULL AND ts_ns >= ?) OR (ts_ns IS NULL AND ts_ms >= ?))"
                    .to_string(),
            );
            params.push(SqlValue::Integer(since_ms.saturating_sub(1)));
            params.push(SqlValue::Integer(since_ns));
            params.push(SqlValue::Integer(since_ms));
        } else {
            clauses.push("ts_ms >= ?".to_string());
            params.push(SqlValue::Integer(since_ms));
        }
    }
    if !services.is_empty() {
        let placeholders = vec!["?"; services.len()].join(", ");
        clauses.push(format!("service IN ({placeholders})"));
        for s in services {
            params.push(SqlValue::Text(s.clone()));
        }
    }
    (clauses.join(" AND "), params)
}

fn query_bokka_stats(
    conn: &Connection,
    since_dt: Option<chrono::DateTime<chrono::Utc>>,
    services: &[String],
) -> Result<Vec<BokkaStatRow>> {
    let (where_sql, params) = build_filter_clause("vantage_point::bokka", since_dt, services);
    let sql = format!(
        "SELECT COALESCE(role, 'unknown'),
                COALESCE(brain, 'unknown'),
                COALESCE(NULLIF(model, ''), '(none)'),
                outcome,
                reason,
                elapsed_ms,
                prompt_tokens,
                completion_tokens
         FROM events
         WHERE {where_sql}"
    );
    struct Acc {
        calls: u64,
        ok: u64,
        skipped: u64,
        err: u64,
        timeout: u64,
        elapsed: Vec<i64>,
        prompt_tokens: u64,
        completion_tokens: u64,
        reasons: HashMap<String, u64>,
    }
    let mut groups: BTreeMap<(String, String, String), Acc> = BTreeMap::new();
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(params), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<i64>>(5)?,
            row.get::<_, Option<i64>>(6)?,
            row.get::<_, Option<i64>>(7)?,
        ))
    })?;
    for row in rows {
        let (role, brain, model, outcome, reason, elapsed_ms, pt, ct) = row?;
        let acc = groups.entry((role, brain, model)).or_insert(Acc {
            calls: 0,
            ok: 0,
            skipped: 0,
            err: 0,
            timeout: 0,
            elapsed: Vec::new(),
            prompt_tokens: 0,
            completion_tokens: 0,
            reasons: HashMap::new(),
        });
        acc.calls += 1;
        match outcome.as_deref() {
            Some("ok") => acc.ok += 1,
            Some("skipped") => acc.skipped += 1,
            Some("error") => acc.err += 1,
            Some("timeout") => acc.timeout += 1,
            _ => {}
        }
        if outcome.as_deref() != Some("ok")
            && let Some(r) = reason.as_deref().map(str::trim).filter(|s| !s.is_empty())
        {
            *acc.reasons.entry(r.to_string()).or_insert(0) += 1;
        }
        if let Some(ms) = elapsed_ms.filter(|&v| v >= 0) {
            acc.elapsed.push(ms);
        }
        if let Some(p) = pt.and_then(|v| u64::try_from(v).ok()) {
            acc.prompt_tokens = acc.prompt_tokens.saturating_add(p);
        }
        if let Some(c) = ct.and_then(|v| u64::try_from(v).ok()) {
            acc.completion_tokens = acc.completion_tokens.saturating_add(c);
        }
    }

    let mut out: Vec<BokkaStatRow> = groups
        .into_iter()
        .map(|((role, brain, model), mut acc)| {
            acc.elapsed.sort_unstable();
            BokkaStatRow {
                role,
                brain,
                model,
                calls: acc.calls,
                ok: acc.ok,
                skipped: acc.skipped,
                err: acc.err,
                timeout: acc.timeout,
                avg_ms: avg_rounded(&acc.elapsed),
                p95_ms: nearest_rank_percentile(&acc.elapsed, 95),
                prompt_tokens: acc.prompt_tokens,
                completion_tokens: acc.completion_tokens,
                top_reason: top_reason_from_counts(&acc.reasons),
            }
        })
        .collect();
    out.sort_by(|a, b| {
        b.calls
            .cmp(&a.calls)
            .then_with(|| a.role.cmp(&b.role))
            .then_with(|| a.brain.cmp(&b.brain))
            .then_with(|| a.model.cmp(&b.model))
    });
    Ok(out)
}

fn query_engine_stats(
    conn: &Connection,
    since_dt: Option<chrono::DateTime<chrono::Utc>>,
    services: &[String],
) -> Result<Vec<EngineStatRow>> {
    let (where_sql, params) = build_filter_clause("vantage_point::engine", since_dt, services);
    let sql = format!(
        "SELECT COALESCE(engine, 'unknown'),
                COALESCE(mode, 'unknown'),
                event,
                reason,
                err,
                elapsed_ms
         FROM events
         WHERE {where_sql}"
    );
    struct Acc {
        spawn_ok: u64,
        spawn_err: u64,
        turn_done: u64,
        turn_err: u64,
        disconnect: u64,
        turn_elapsed: Vec<i64>,
        reasons: HashMap<String, u64>,
    }
    let mut groups: BTreeMap<(String, String), Acc> = BTreeMap::new();
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(params), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<i64>>(5)?,
        ))
    })?;
    for row in rows {
        let (engine, mode, event, reason, err, elapsed_ms) = row?;
        let acc = groups.entry((engine, mode)).or_insert(Acc {
            spawn_ok: 0,
            spawn_err: 0,
            turn_done: 0,
            turn_err: 0,
            disconnect: 0,
            turn_elapsed: Vec::new(),
            reasons: HashMap::new(),
        });
        match event.as_deref() {
            Some("spawn_ok") => acc.spawn_ok += 1,
            Some("spawn_err") => acc.spawn_err += 1,
            Some("turn_done") => {
                acc.turn_done += 1;
                if let Some(ms) = elapsed_ms.filter(|&v| v >= 0) {
                    acc.turn_elapsed.push(ms);
                }
            }
            Some("turn_err") => {
                acc.turn_err += 1;
                if let Some(ms) = elapsed_ms.filter(|&v| v >= 0) {
                    acc.turn_elapsed.push(ms);
                }
            }
            Some("disconnect") => acc.disconnect += 1,
            _ => {}
        }
        if matches!(event.as_deref(), Some("spawn_err" | "turn_err")) {
            let label = reason
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| err.as_deref().map(str::trim).filter(|s| !s.is_empty()));
            if let Some(l) = label {
                *acc.reasons.entry(l.to_string()).or_insert(0) += 1;
            }
        }
    }

    let mut out: Vec<EngineStatRow> = groups
        .into_iter()
        .map(|((engine, mode), mut acc)| {
            acc.turn_elapsed.sort_unstable();
            let denom = acc.spawn_ok + acc.spawn_err + acc.turn_done + acc.turn_err;
            let err_rate_pct = (denom > 0).then(|| {
                let raw = ((acc.spawn_err + acc.turn_err) as f64 / denom as f64) * 100.0;
                (raw * 10.0).round() / 10.0
            });
            EngineStatRow {
                engine,
                mode,
                spawn_ok: acc.spawn_ok,
                spawn_err: acc.spawn_err,
                turn_done: acc.turn_done,
                turn_err: acc.turn_err,
                disconnect: acc.disconnect,
                err_rate_pct,
                turn_avg_ms: avg_rounded(&acc.turn_elapsed),
                turn_p95_ms: nearest_rank_percentile(&acc.turn_elapsed, 95),
                top_reason: top_reason_from_counts(&acc.reasons),
            }
        })
        .collect();
    out.sort_by(|a, b| {
        (b.spawn_err + b.turn_err)
            .cmp(&(a.spawn_err + a.turn_err))
            .then_with(|| (b.spawn_ok + b.turn_done).cmp(&(a.spawn_ok + a.turn_done)))
            .then_with(|| a.engine.cmp(&b.engine))
            .then_with(|| a.mode.cmp(&b.mode))
    });
    Ok(out)
}

fn query_rpc_stats(
    conn: &Connection,
    since_dt: Option<chrono::DateTime<chrono::Utc>>,
    services: &[String],
    top: usize,
) -> Result<Vec<RpcStatRow>> {
    if top == 0 {
        return Ok(Vec::new());
    }
    let (mut where_sql, params) = build_filter_clause("vantage_point::rpc", since_dt, services);
    where_sql.push_str(" AND rpc_method IS NOT NULL");
    let sql = format!("SELECT rpc_method, rpc_ok, elapsed_ms FROM events WHERE {where_sql}");

    struct Acc {
        count: u64,
        err: u64,
        elapsed: Vec<i64>,
    }
    let mut groups: BTreeMap<String, Acc> = BTreeMap::new();
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(params), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<i64>>(1)?,
            row.get::<_, Option<i64>>(2)?,
        ))
    })?;
    for row in rows {
        let (method, rpc_ok, elapsed_ms) = row?;
        let acc = groups.entry(method).or_insert(Acc {
            count: 0,
            err: 0,
            elapsed: Vec::new(),
        });
        acc.count += 1;
        if rpc_ok == Some(0) {
            acc.err += 1;
        }
        if let Some(ms) = elapsed_ms.filter(|&v| v >= 0) {
            acc.elapsed.push(ms);
        }
    }

    let mut out: Vec<RpcStatRow> = groups
        .into_iter()
        .map(|(method, mut acc)| {
            acc.elapsed.sort_unstable();
            let max_ms = acc.elapsed.last().copied();
            RpcStatRow {
                method,
                count: acc.count,
                err: acc.err,
                p50_ms: nearest_rank_percentile(&acc.elapsed, 50),
                p95_ms: nearest_rank_percentile(&acc.elapsed, 95),
                max_ms,
            }
        })
        .collect();
    out.sort_by(|a, b| {
        b.err
            .cmp(&a.err)
            .then_with(|| b.p95_ms.cmp(&a.p95_ms))
            .then_with(|| b.count.cmp(&a.count))
            .then_with(|| a.method.cmp(&b.method))
    });
    out.truncate(top);
    Ok(out)
}

fn collect_log_storage(
    log_dir: &Path,
    services: &[String],
    explicit_dir: bool,
) -> Result<LogStorageSummary> {
    let chains = discover_service_files(log_dir, services, explicit_dir)?;
    let mut rows = Vec::new();
    let mut total_files = 0usize;
    let mut total_bytes = 0u64;
    for chain in chains {
        let Some(active) = chain.first() else {
            continue;
        };
        let service = super::logs::active_file_stem(active)
            .unwrap_or("unknown")
            .to_string();
        let mut files = 0usize;
        let mut bytes = 0u64;
        for path in chain {
            if let Ok(meta) = fs::symlink_metadata(&path)
                && meta.file_type().is_file()
            {
                files += 1;
                bytes = bytes.saturating_add(meta.len());
            }
        }
        total_files += files;
        total_bytes = total_bytes.saturating_add(bytes);
        rows.push(LogServiceSize {
            service,
            files,
            bytes,
        });
    }
    Ok(LogStorageSummary {
        total_files,
        total_bytes,
        services: rows,
    })
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn collect_log_stats(
    conn: &Connection,
    log_dir: &Path,
    services: &[String],
    explicit_dir: bool,
    since_label: &str,
    since_dt: Option<chrono::DateTime<chrono::Utc>>,
    top: usize,
    index: SyncSummary,
    live: LiveSnapshot,
) -> Result<StatsReport> {
    Ok(StatsReport {
        generated_at: chrono::Utc::now().to_rfc3339(),
        window: WindowInfo {
            since: since_label.to_string(),
            since_rfc3339: since_dt.map(|dt| dt.to_rfc3339()),
            services: services.to_vec(),
        },
        index,
        live,
        bokka: query_bokka_stats(conn, since_dt, services)?,
        engines: query_engine_stats(conn, since_dt, services)?,
        rpc: query_rpc_stats(conn, since_dt, services, top)?,
        logs: collect_log_storage(log_dir, services, explicit_dir)?,
    })
}

fn format_bytes_human(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn format_uptime(secs: u64) -> String {
    if secs >= 86400 {
        format!("{}d{}h", secs / 86400, (secs % 86400) / 3600)
    } else if secs >= 3600 {
        format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m{}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

fn fmt_opt_f64(v: Option<f64>, unit: &str) -> String {
    v.map_or_else(|| "-".into(), |x| format!("{x:.1}{unit}"))
}

fn fmt_opt_f32(v: Option<f32>, unit: &str) -> String {
    v.map_or_else(|| "-".into(), |x| format!("{x:.1}{unit}"))
}

fn fmt_opt_i64(v: Option<i64>, unit: &str) -> String {
    v.map_or_else(|| "-".into(), |x| format!("{x}{unit}"))
}

pub(crate) fn format_human(report: &StatsReport) -> String {
    let mut lines = Vec::new();
    lines.push(format!(
        "VP Stats (window={}, overall={})",
        sanitize_human(&report.window.since),
        report.live.overall
    ));

    // [Live]
    lines.push(String::new());
    lines.push("[Live]".to_string());
    let d = &report.live.daemon;
    lines.push(format!(
        "  vp-daemon: {} (pid={} uptime={} cpu={} rss={} repos={} log={})",
        d.status,
        d.pid.map_or("-".into(), |p| p.to_string()),
        d.uptime_s.map_or("-".into(), format_uptime),
        fmt_opt_f32(d.cpu_pct, "%"),
        fmt_opt_f64(d.rss_mb, "MB"),
        d.open_repos.map_or("-".into(), |n| n.to_string()),
        d.log_dir_bytes.map_or("-".into(), format_bytes_human),
    ));
    let a = &report.live.vp_app;
    lines.push(format!(
        "  vp-app:    {} (pid={} cpu={} rss={})",
        a.status,
        a.pid.map_or("-".into(), |p| p.to_string()),
        fmt_opt_f32(a.cpu_pct, "%"),
        fmt_opt_f64(a.rss_mb, "MB"),
    ));
    let b = &report.live.bokka;
    lines.push(format!(
        "  bokka:     {} (state={} model={} pid={} cpu={} rss={} ctx={} busy={} probe={})",
        b.status,
        b.state.as_deref().map_or("-".into(), sanitize_human),
        b.model.as_deref().map_or("-".into(), sanitize_human),
        b.pid.map_or("-".into(), |p| p.to_string()),
        fmt_opt_f32(b.cpu_pct, "%"),
        fmt_opt_f64(b.rss_mb, "MB"),
        b.n_ctx.map_or("-".into(), |v| v.to_string()),
        b.is_processing
            .map_or("-", |v| if v { "yes" } else { "no" }),
        b.probe_ms.map_or("-".into(), |v| format!("{v}ms")),
    ));
    if let Some(hub) = &report.live.hub {
        let dev_str = report.live.devices.as_ref().map_or("-".into(), |dv| {
            format!(
                "{} (held={}/{})",
                sanitize_human(&dv.status),
                dv.gears_held.unwrap_or(0),
                dv.gears_present.unwrap_or(0)
            )
        });
        let link_str = report.live.link.as_ref().map_or("-".into(), |lk| {
            format!(
                "{} (surfaces={})",
                sanitize_human(&lk.status),
                lk.surfaces.unwrap_or(0)
            )
        });
        lines.push(format!(
            "  links:     hub={} devices={} link={}",
            sanitize_human(hub),
            dev_str,
            link_str
        ));
    }

    // [Bokka / Models]
    lines.push(String::new());
    lines.push("[Bokka / Models]".to_string());
    if report.bokka.is_empty() {
        lines.push("  (no vantage_point::bokka events in window)".to_string());
    } else {
        for r in &report.bokka {
            let reason = r.top_reason.as_deref().map_or("-".into(), sanitize_human);
            lines.push(format!(
                "  {}/{}/{}: calls={} ok={} skip={} err={} timeout={} avg={} p95={} tok={}/{} top={}",
                sanitize_human(&r.role),
                sanitize_human(&r.brain),
                sanitize_human(&r.model),
                r.calls,
                r.ok,
                r.skipped,
                r.err,
                r.timeout,
                fmt_opt_f64(r.avg_ms, "ms"),
                fmt_opt_i64(r.p95_ms, "ms"),
                r.prompt_tokens,
                r.completion_tokens,
                reason
            ));
        }
    }

    // [Engines]
    lines.push(String::new());
    lines.push("[Engines]".to_string());
    if report.engines.is_empty() {
        lines.push("  (no vantage_point::engine events in window)".to_string());
    } else {
        for r in &report.engines {
            let reason = r.top_reason.as_deref().map_or("-".into(), sanitize_human);
            lines.push(format!(
                "  {}/{}: spawn={}/{} turn={}/{} err_rate={} avg={} p95={} top={}",
                sanitize_human(&r.engine),
                sanitize_human(&r.mode),
                r.spawn_ok,
                r.spawn_err,
                r.turn_done,
                r.turn_err,
                fmt_opt_f64(r.err_rate_pct, "%"),
                fmt_opt_f64(r.turn_avg_ms, "ms"),
                fmt_opt_i64(r.turn_p95_ms, "ms"),
                reason
            ));
        }
    }

    // [Daemon RPC]
    lines.push(String::new());
    lines.push("[Daemon RPC]".to_string());
    if report.rpc.is_empty() {
        lines.push("  (no vantage_point::rpc events in window)".to_string());
    } else {
        for r in &report.rpc {
            lines.push(format!(
                "  {}: n={} err={} p50={} p95={} max={}",
                sanitize_human(&r.method),
                r.count,
                r.err,
                fmt_opt_i64(r.p50_ms, "ms"),
                fmt_opt_i64(r.p95_ms, "ms"),
                fmt_opt_i64(r.max_ms, "ms"),
            ));
        }
    }

    // [Logs]
    lines.push(String::new());
    let mode_note = if report.index.fallback_in_memory {
        "in-memory fallback"
    } else if report.index.rebuilt {
        "rebuilt"
    } else {
        "incremental"
    };
    lines.push(format!(
        "[Logs] total={} ({} files) | index={} (+{} B, +{} events)",
        format_bytes_human(report.logs.total_bytes),
        report.logs.total_files,
        mode_note,
        report.index.bytes_ingested,
        report.index.events_ingested
    ));
    for svc in &report.logs.services {
        lines.push(format!(
            "  {}: {} ({} files)",
            sanitize_human(&svc.service),
            format_bytes_human(svc.bytes),
            svc.files
        ));
    }

    lines.join("\n")
}

pub fn run(args: StatsArgs) -> Result<()> {
    let explicit_dir = args.dir.is_some();
    let log_dir = args
        .dir
        .clone()
        .unwrap_or_else(vp_paths::kdl_log::chronista_log_dir);
    let services: Vec<String> = args
        .services
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let since_dt = if args.since.trim().eq_ignore_ascii_case("all") {
        None
    } else {
        Some(parse_since(&args.since)?)
    };
    let index_path = log_index::resolve_index_path(args.index.as_deref(), args.dir.as_deref());

    let health = fetch_daemon_health(crate::cli::daemon_port());
    let has_health_bokka = health
        .as_ref()
        .and_then(|h| h.get("services"))
        .and_then(|s| s.get("bokka"))
        .is_some();
    let fallback_bokka = if !has_health_bokka {
        let mut st = vp_bokka::resident::read_status(&crate::config::vp_state_dir());
        if let Some(s) = st.as_mut() {
            let _ = vp_bokka::resident::normalize_status_liveness(s);
        }
        st
    } else {
        None
    };
    let app_pid = discover_vp_app_pid();

    let mut pids_to_sample = Vec::new();
    if let Some(p) = app_pid {
        pids_to_sample.push(p);
    }
    if let Some(h) = &health
        && h.get("process").is_none()
        && let Some(p) = h
            .get("pid")
            .and_then(|v| v.as_u64())
            .and_then(|p| u32::try_from(p).ok())
    {
        pids_to_sample.push(p);
    }
    let has_bokka_rss = health
        .as_ref()
        .and_then(|h| h.get("process"))
        .and_then(|p| p.get("bokka_rss_mb"))
        .is_some();
    if !has_bokka_rss {
        let bokka_pid = health
            .as_ref()
            .and_then(|h| h.get("services"))
            .and_then(|s| s.get("bokka"))
            .and_then(|b| b.get("detail"))
            .and_then(|d| d.get("pid"))
            .and_then(|v| v.as_u64())
            .and_then(|p| u32::try_from(p).ok())
            .or_else(|| fallback_bokka.as_ref().and_then(|s| s.pid));
        if let Some(p) = bokka_pid
            && vp_bokka::resident::pid_alive(p) != Some(false)
        {
            pids_to_sample.push(p);
        }
    }

    // 1 回目の PID 限定計測を開始し、最小 CPU 計測窓（~200ms）の裏で SQLite 同期・集計を走らせる。
    let sampler = OnDemandPidSampler::begin(&pids_to_sample);
    let (conn, mut sync_summary) = log_index::open_and_sync_with_policy(
        &index_path,
        &log_dir,
        &services,
        explicit_dir,
        args.index.is_some(),
    )?;
    let log_storage = collect_log_storage(&log_dir, &services, explicit_dir)?;
    let run_queries = |c: &Connection| -> Result<_> {
        Ok((
            query_bokka_stats(c, since_dt, &services)?,
            query_engine_stats(c, since_dt, &services)?,
            query_rpc_stats(c, since_dt, &services, args.top)?,
        ))
    };
    let (bokka_rows, engine_rows, rpc_rows) = match run_queries(&conn) {
        Ok(rows) => rows,
        Err(err) if log_index::is_corrupt_anyhow_err(&err) => {
            drop(conn);
            let (rebuilt_conn, rebuilt_summary) =
                log_index::rebuild_and_resync(&index_path, &log_dir, &services, explicit_dir)?;
            sync_summary = rebuilt_summary;
            run_queries(&rebuilt_conn)?
        }
        Err(err) => return Err(err),
    };
    let sampled = sampler.map_or_else(HashMap::new, OnDemandPidSampler::finish);

    let live = build_live_snapshot(
        health.as_ref(),
        fallback_bokka.as_ref(),
        app_pid,
        &sampled,
        log_storage.total_bytes,
        explicit_dir,
        !services.is_empty(),
    );
    let report = StatsReport {
        generated_at: chrono::Utc::now().to_rfc3339(),
        window: WindowInfo {
            since: args.since.clone(),
            since_rfc3339: since_dt.map(|dt| dt.to_rfc3339()),
            services,
        },
        index: sync_summary,
        live,
        bokka: bokka_rows,
        engines: engine_rows,
        rpc: rpc_rows,
        logs: log_storage,
    };

    let mut stdout = io::stdout().lock();
    if args.json {
        writeln!(stdout, "{}", serde_json::to_string_pretty(&report)?)?;
    } else {
        writeln!(stdout, "{}", format_human(&report))?;
    }
    stdout.flush().context("stdout flush failed")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollup_accuracy_covers_bokka_engines_rpc_since_and_service_filter() {
        let dir = tempfile::tempdir().unwrap();
        let log_dir = dir.path().join("logs");
        fs::create_dir_all(&log_dir).unwrap();
        let db = dir.path().join("index.sqlite");

        fs::write(
            log_dir.join("vp-daemon.kdl.log"),
            concat!(
                // 古い行（since 外）
                "info ts=\"2026-12-30T00:59:59.999Z\" service=\"vp-daemon\" target=\"vantage_point::rpc\" elapsed_ms=999 \"rpc process.old ok\"\n",
                // Bokka
                "info ts=\"2026-12-30T01:00:00.000Z\" service=\"vp-daemon\" target=\"vantage_point::bokka\" role=\"session-naming\" brain=\"local\" model=\"sarashina\" outcome=\"ok\" elapsed_ms=100 prompt_tokens=50 completion_tokens=10 \"bokka call finished\"\n",
                "info ts=\"2026-12-30T01:00:01.000Z\" service=\"vp-daemon\" target=\"vantage_point::bokka\" role=\"session-naming\" brain=\"local\" model=\"sarashina\" outcome=\"ok\" elapsed_ms=200 prompt_tokens=60 completion_tokens=12 \"bokka call finished\"\n",
                "info ts=\"2026-12-30T01:00:02.000Z\" service=\"vp-daemon\" target=\"vantage_point::bokka\" role=\"session-naming\" brain=\"local\" model=\"sarashina\" outcome=\"skipped\" reason=\"empty_raw\" elapsed_ms=150 \"bokka call finished\"\n",
                "warn ts=\"2026-12-30T01:00:03.000Z\" service=\"vp-daemon\" target=\"vantage_point::bokka\" role=\"session-naming\" brain=\"local\" model=\"sarashina\" outcome=\"timeout\" reason=\"timeout\" elapsed_ms=3000 \"bokka call finished\"\n",
                // Engines
                "info ts=\"2026-12-30T01:00:04.000Z\" service=\"vp-daemon\" target=\"vantage_point::engine\" engine=\"codex\" mode=\"gui\" event=\"spawn_ok\" elapsed_ms=100 \"engine spawned\"\n",
                "warn ts=\"2026-12-30T01:00:05.000Z\" service=\"vp-daemon\" target=\"vantage_point::engine\" engine=\"codex\" mode=\"gui\" event=\"spawn_err\" reason=\"spawn_failed\" elapsed_ms=200 \"engine spawn failed\"\n",
                "info ts=\"2026-12-30T01:00:06.000Z\" service=\"vp-daemon\" target=\"vantage_point::engine\" engine=\"codex\" mode=\"gui\" event=\"turn_done\" elapsed_ms=500 \"engine turn completed\"\n",
                "warn ts=\"2026-12-30T01:00:07.000Z\" service=\"vp-daemon\" target=\"vantage_point::engine\" engine=\"codex\" mode=\"gui\" event=\"turn_err\" reason=\"engine_error\" elapsed_ms=700 \"engine turn error\"\n",
                // RPC (20 件中 p50 = 10th, p95 = 19th)
                "info ts=\"2026-12-30T01:00:08.000Z\" service=\"vp-daemon\" target=\"vantage_point::rpc\" elapsed_ms=10 \"rpc process.ping ok\"\n",
                "info ts=\"2026-12-30T01:00:09.000Z\" service=\"vp-daemon\" target=\"vantage_point::rpc\" elapsed_ms=20 \"rpc process.ping ok\"\n",
                "info ts=\"2026-12-30T01:00:10.000Z\" service=\"vp-daemon\" target=\"vantage_point::rpc\" elapsed_ms=30 \"rpc process.ping ok\"\n",
                "warn ts=\"2026-12-30T01:00:11.000Z\" service=\"vp-daemon\" target=\"vantage_point::rpc\" elapsed_ms=400 \"rpc process.ping failed\"\n",
            ),
        )
        .unwrap();
        fs::write(
            log_dir.join("vp-app.kdl.log"),
            "warn ts=\"2026-12-30T01:00:12.000Z\" service=\"vp-app\" target=\"vantage_point::rpc\" elapsed_ms=999 \"rpc process.app_only failed\"\n",
        )
        .unwrap();

        let services = vec!["vp-daemon".to_string()];
        let (conn, summary) = log_index::open_and_sync(&db, &log_dir, &services, true).unwrap();
        let since_dt = Some(parse_since("2026-12-30T01:00:00.000Z").unwrap());
        let report = collect_log_stats(
            &conn,
            &log_dir,
            &services,
            true,
            "2026-12-30T01:00:00.000Z",
            since_dt,
            10,
            summary,
            LiveSnapshot::down(),
        )
        .unwrap();

        assert_eq!(report.bokka.len(), 1);
        let b = &report.bokka[0];
        assert_eq!(b.calls, 4);
        assert_eq!(b.ok, 2);
        assert_eq!(b.skipped, 1);
        assert_eq!(b.err, 0);
        assert_eq!(b.timeout, 1);
        assert_eq!(b.prompt_tokens, 110);
        assert_eq!(b.completion_tokens, 22);
        assert_eq!(b.p95_ms, Some(3000));
        assert_eq!(b.top_reason.as_deref(), Some("empty_raw")); // tie 1 vs 1 -> lexicographically smaller "empty_raw"

        assert_eq!(report.engines.len(), 1);
        let e = &report.engines[0];
        assert_eq!(e.spawn_ok, 1);
        assert_eq!(e.spawn_err, 1);
        assert_eq!(e.turn_done, 1);
        assert_eq!(e.turn_err, 1);
        assert_eq!(e.err_rate_pct, Some(50.0));
        assert_eq!(e.turn_avg_ms, Some(600.0));
        assert_eq!(e.turn_p95_ms, Some(700));

        // --service vp-daemon により vp-app と since 外の process.old は除外される
        assert_eq!(report.rpc.len(), 1);
        assert_eq!(report.rpc[0].method, "process.ping");
        assert_eq!(report.rpc[0].count, 4);
        assert_eq!(report.rpc[0].err, 1);
        assert_eq!(report.rpc[0].p50_ms, Some(20));
        assert_eq!(report.rpc[0].p95_ms, Some(400));
        assert_eq!(report.rpc[0].max_ms, Some(400));
    }

    #[test]
    fn daemon_down_still_produces_valid_json_and_human_output() {
        let dir = tempfile::tempdir().unwrap();
        let log_dir = dir.path().join("logs");
        fs::create_dir_all(&log_dir).unwrap();
        let db = dir.path().join("index.sqlite");
        fs::write(
            log_dir.join("vp-daemon.kdl.log"),
            "info ts=\"2026-12-30T01:00:00.000Z\" service=\"vp-daemon\" target=\"vantage_point::rpc\" elapsed_ms=5 \"rpc process.ping ok\"\n",
        )
        .unwrap();

        let (conn, summary) = log_index::open_and_sync(&db, &log_dir, &[], true).unwrap();
        let report = collect_log_stats(
            &conn,
            &log_dir,
            &[],
            true,
            "all",
            None,
            10,
            summary,
            LiveSnapshot::down(),
        )
        .unwrap();
        assert_eq!(report.live.daemon.status, "down");
        assert_eq!(report.live.overall, "down");
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&report).unwrap()).unwrap();
        assert_eq!(json["live"]["daemon"]["status"], "down");
        assert_eq!(json["rpc"][0]["method"], "process.ping");
        let human = format_human(&report);
        assert!(human.contains("vp-daemon: down"));
        assert!(human.contains("process.ping"));
    }

    #[test]
    fn human_output_escapes_ansi_and_newlines() {
        let dir = tempfile::tempdir().unwrap();
        let log_dir = dir.path().join("logs");
        fs::create_dir_all(&log_dir).unwrap();
        let db = dir.path().join("index.sqlite");
        fs::write(
            log_dir.join("vp-daemon.kdl.log"),
            concat!(
                "warn ts=\"2026-12-30T01:00:00.000Z\" service=\"vp-daemon\" target=\"vantage_point::bokka\" role=\"r\" brain=\"local\" model=\"m\\u{1b}[31m\\nX\" outcome=\"error\" reason=\"bad\\u{1b}[0m\" elapsed_ms=5 \"bokka call finished\"\n",
                "warn ts=\"2026-12-30T01:00:01.000Z\" service=\"vp-daemon\" target=\"vantage_point::rpc\" elapsed_ms=5 \"rpc process.a\\u{1b}[32m failed\"\n",
            ),
        )
        .unwrap();

        let (conn, summary) = log_index::open_and_sync(&db, &log_dir, &[], true).unwrap();
        let report = collect_log_stats(
            &conn,
            &log_dir,
            &[],
            true,
            "all",
            None,
            10,
            summary,
            LiveSnapshot::down(),
        )
        .unwrap();
        let human = format_human(&report);
        assert!(!human.contains('\u{1b}'), "raw ESC must be escaped");
        assert!(!human.contains("\nX"), "embedded newline must be escaped");
        assert!(human.contains("\\nX"));
    }

    #[test]
    fn overall_is_degraded_when_bokka_is_down_and_ok_when_idle() {
        let h = serde_json::json!({
            "status": "ok",
            "pid": 100,
            "services": {
                "bokka": { "status": "down", "detail": { "state": "stopped" } }
            }
        });
        let snap_down =
            build_live_snapshot(Some(&h), None, None, &HashMap::new(), 10, false, false);
        assert_eq!(snap_down.overall, "degraded");

        let h_idle = serde_json::json!({
            "status": "ok",
            "pid": 100,
            "services": {
                "bokka": { "status": "idle", "detail": { "state": "idle" } }
            }
        });
        let snap_idle =
            build_live_snapshot(Some(&h_idle), None, None, &HashMap::new(), 10, false, true);
        assert_eq!(snap_idle.overall, "ok");
        assert_eq!(snap_idle.daemon.log_dir_bytes, None);
    }
}
