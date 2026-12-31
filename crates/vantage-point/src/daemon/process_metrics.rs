//! `vp-daemon` と常駐 `bokka`（`llama-server`）の PID 限定リソース採取。
//!
//! - `sysinfo::System::refresh_all()` は絶対に呼ばない（`ProcessesToUpdate::Some` で対象 PID のみ更新）。
//! - HTTP `/api/health` と Unison `daemon-control.health` は [`ProcessMetricsCache::get`] で
//!   メモリ内スナップショットを読むだけ（ハンドラ内 I/O ゼロ）。

use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use tokio_util::sync::CancellationToken;

pub const SAMPLE_INTERVAL: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ProcessHealthSnapshot {
    pub uptime_s: u64,
    pub rss_mb: f64,
    pub cpu_pct: f32,
    pub log_dir_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bokka_rss_mb: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bokka_cpu_pct: Option<f32>,
    pub sampled_at: String,
}

#[derive(Clone, Default)]
pub struct ProcessMetricsCache(Arc<RwLock<Option<ProcessHealthSnapshot>>>);

impl ProcessMetricsCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn get(&self) -> Option<ProcessHealthSnapshot> {
        self.0.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set(&self, snapshot: ProcessHealthSnapshot) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = Some(snapshot);
    }
}

/// 単一 PID の `(rss_mb, cpu_pct)`。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PidResources {
    pub rss_mb: f64,
    pub cpu_pct: f32,
}

fn bytes_to_mb_rounded(bytes: u64) -> f64 {
    ((bytes as f64 / (1024.0 * 1024.0)) * 10.0).round() / 10.0
}

fn round_cpu_pct(pct: f32) -> f32 {
    if !pct.is_finite() {
        return 0.0;
    }
    (pct * 10.0).round() / 10.0
}

/// ログディレクトリの直下ファイル合計サイズ（バイト）。
/// symlink は辿らず、読めないエントリ・ディレクトリはスキップする。
#[must_use]
pub fn dir_files_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let ft = entry.file_type().ok()?;
            if !ft.is_file() {
                return None;
            }
            entry.metadata().ok().map(|m| m.len())
        })
        .sum()
}

pub struct ProcessSampler {
    system: System,
    started: Instant,
}

impl Default for ProcessSampler {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessSampler {
    #[must_use]
    pub fn new() -> Self {
        Self::with_started(Instant::now())
    }

    #[must_use]
    pub fn with_started(started: Instant) -> Self {
        Self {
            system: System::new(),
            started,
        }
    }

    pub fn sample(
        &mut self,
        daemon_pid: u32,
        bokka_pid: Option<u32>,
        log_dir: &Path,
    ) -> ProcessHealthSnapshot {
        let daemon_key = Pid::from_u32(daemon_pid);
        let bokka_key = bokka_pid
            .filter(|p| *p != 0 && *p != daemon_pid)
            .map(Pid::from_u32);

        let mut pids = Vec::with_capacity(2);
        pids.push(daemon_key);
        if let Some(bp) = bokka_key {
            pids.push(bp);
        }

        let kind = ProcessRefreshKind::nothing().with_memory().with_cpu();
        self.system
            .refresh_processes_specifics(ProcessesToUpdate::Some(&pids), true, kind);

        let (rss_mb, cpu_pct) = self
            .system
            .process(daemon_key)
            .map(|p| {
                (
                    bytes_to_mb_rounded(p.memory()),
                    round_cpu_pct(p.cpu_usage()),
                )
            })
            .unwrap_or((0.0, 0.0));

        let (bokka_rss_mb, bokka_cpu_pct) = bokka_key
            .and_then(|bp| self.system.process(bp))
            .map(|p| {
                (
                    Some(bytes_to_mb_rounded(p.memory())),
                    Some(round_cpu_pct(p.cpu_usage())),
                )
            })
            .unwrap_or((None, None));

        ProcessHealthSnapshot {
            uptime_s: self.started.elapsed().as_secs(),
            rss_mb,
            cpu_pct,
            log_dir_bytes: dir_files_bytes(log_dir),
            bokka_rss_mb,
            bokka_cpu_pct,
            sampled_at: chrono::Utc::now().to_rfc3339(),
        }
    }
}

/// 1 回だけの PID 限定計測ヘルパ（将来 `vp stats` からも再利用可）。
#[must_use]
pub fn sample_pid_resources(pid: u32) -> Option<PidResources> {
    if pid == 0 {
        return None;
    }
    let key = Pid::from_u32(pid);
    let mut system = System::new();
    let kind = ProcessRefreshKind::nothing().with_memory().with_cpu();
    system.refresh_processes_specifics(ProcessesToUpdate::Some(&[key]), true, kind);
    system.process(key).map(|p| PidResources {
        rss_mb: bytes_to_mb_rounded(p.memory()),
        cpu_pct: round_cpu_pct(p.cpu_usage()),
    })
}

/// `vp-daemon` 起動中 15 秒おきに PID 限定で採取して cache を更新する。
pub async fn run_sampler(cache: ProcessMetricsCache, shutdown: CancellationToken) {
    let daemon_pid = std::process::id();
    let started = Instant::now();
    let mut sampler = Some(ProcessSampler::with_started(started));
    let mut interval = tokio::time::interval(SAMPLE_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            _ = interval.tick() => {
                let Some(mut s) = sampler.take() else {
                    break;
                };
                let bokka_pid = vp_bokka::resident::current_status().and_then(|st| st.pid);
                let log_dir = vp_paths::kdl_log::chronista_log_dir();
                match tokio::task::spawn_blocking(move || {
                    let snap = s.sample(daemon_pid, bokka_pid, &log_dir);
                    (s, snap)
                })
                .await
                {
                    Ok((s, snap)) => {
                        sampler = Some(s);
                        cache.set(snap);
                    }
                    Err(e) => {
                        tracing::debug!("process_metrics sampler join error: {e}");
                        sampler = Some(ProcessSampler::with_started(started));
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
    fn sample_current_process_reports_nonzero_rss() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp.path().join("vp-daemon.kdl.log"), vec![b'a'; 128]).expect("write");
        let mut sampler = ProcessSampler::new();
        let snap = sampler.sample(std::process::id(), None, tmp.path());
        assert!(
            snap.rss_mb > 0.0,
            "expected positive RSS, got {}",
            snap.rss_mb
        );
        assert_eq!(snap.log_dir_bytes, 128);
        assert_eq!(snap.bokka_rss_mb, None);
        assert_eq!(snap.bokka_cpu_pct, None);
    }

    #[test]
    fn dir_files_bytes_sums_only_regular_files() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp.path().join("a.kdl.log"), vec![0u8; 100]).expect("write a");
        std::fs::write(tmp.path().join("b.kdl.log"), vec![0u8; 250]).expect("write b");
        std::fs::create_dir(tmp.path().join("nested")).expect("mkdir");
        std::fs::write(tmp.path().join("nested").join("c.log"), vec![0u8; 999]).expect("write c");
        assert_eq!(dir_files_bytes(tmp.path()), 350);
    }

    #[test]
    fn cache_starts_empty_and_updates() {
        let cache = ProcessMetricsCache::new();
        assert!(cache.get().is_none());
        let snap = ProcessHealthSnapshot {
            uptime_s: 42,
            rss_mb: 12.3,
            cpu_pct: 1.5,
            log_dir_bytes: 512,
            bokka_rss_mb: Some(321.0),
            bokka_cpu_pct: Some(0.2),
            sampled_at: "2026-12-30T00:00:00Z".to_string(),
        };
        cache.set(snap.clone());
        assert_eq!(cache.get(), Some(snap));
    }

    #[test]
    fn dir_files_bytes_missing_dir_returns_zero() {
        let missing = Path::new("/nonexistent/chronista/log-dir-test-missing");
        assert_eq!(dir_files_bytes(missing), 0);
    }
}
