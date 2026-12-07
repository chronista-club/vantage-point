use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::Utc;
use serde::Serialize;

static TRACE_COUNTER: AtomicU32 = AtomicU32::new(0);

static LOG_FILE: OnceLock<Mutex<File>> = OnceLock::new();

#[derive(Debug, Serialize)]
pub struct TraceEntry {
    pub ts: String,
    pub process: &'static str,
    pub trace_id: String,
    pub step: String,
    pub level: &'static str,
    pub msg: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
}

impl TraceEntry {
    pub fn new(
        process: &'static str,
        trace_id: impl Into<String>,
        step: impl Into<String>,
        level: &'static str,
        msg: impl Into<String>,
    ) -> Self {
        Self {
            ts: Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
            process,
            trace_id: trace_id.into(),
            step: step.into(),
            level,
            msg: msg.into(),
            data: None,
            elapsed_ms: None,
        }
    }

    pub fn with_data(mut self, data: serde_json::Value) -> Self {
        self.data = Some(data);
        self
    }

    pub fn with_elapsed(mut self, elapsed_ms: u64) -> Self {
        self.elapsed_ms = Some(elapsed_ms);
        self
    }
}

pub fn new_trace_id() -> String {
    let n = TRACE_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("t-{:04}", n)
}

pub fn log_file_path() -> Option<std::path::PathBuf> {
    let log_dir = crate::config::vp_log_dir();

    if !log_dir.exists()
        && let Err(e) = fs::create_dir_all(&log_dir)
    {
        eprintln!("[trace_log] ログディレクトリ作成失敗: {e}");
        return None;
    }

    Some(log_dir.join("debug.log"))
}

pub fn init_log_file() {
    ensure_log_file();
}

fn ensure_log_file() -> Option<&'static Mutex<File>> {
    let path = log_file_path()?;
    Some(LOG_FILE.get_or_init(|| {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap_or_else(|e| panic!("ログファイルオープン失敗: {path:?}: {e}"));
        Mutex::new(file)
    }))
}

pub fn write_trace(entry: &TraceEntry) {
    let Some(file_mutex) = ensure_log_file() else {
        return;
    };

    let Ok(json) = serde_json::to_string(entry) else {
        eprintln!("[trace_log] JSON シリアライズ失敗");
        return;
    };

    let Ok(mut file) = file_mutex.lock() else {
        eprintln!("[trace_log] ファイルロック取得失敗");
        return;
    };

    if let Err(e) = writeln!(file, "{json}") {
        eprintln!("[trace_log] 書き込み失敗: {e}");
        return;
    }

    if let Err(e) = file.flush() {
        eprintln!("[trace_log] flush 失敗: {e}");
    }
}
