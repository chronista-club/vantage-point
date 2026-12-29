//! debug log tail。停止は共有カウンタの世代を進めるだけ（thread は次の poll で自分の世代でなければ退場）。
//! log は bare 名のまま切り詰め rotate されるので、file 長が既読 offset より縮んだら読み直す。

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::event_proxy::EventLoopProxy;

use crate::events::AppEvent;

const BACKLOG_BYTES: u64 = 64 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(500);

pub fn log_path(source: &str) -> Option<PathBuf> {
    let service = match source {
        "app" => "vp-app",
        "daemon" => "vp-daemon",
        _ => return None,
    };
    Some(vp_paths::kdl_log::chronista_log_file(service))
}

pub fn spawn_tail(
    source: String,
    path: PathBuf,
    generation: u64,
    current: Arc<AtomicU64>,
    proxy: EventLoopProxy<AppEvent>,
) {
    let spawned = std::thread::Builder::new()
        .name("vp-debuglog-tail".into())
        .spawn(move || tail_loop(&source, &path, generation, &current, &proxy));
    if let Err(e) = spawned {
        tracing::warn!("debuglog tail thread の起動に失敗: {e}");
    }
}

fn tail_loop(
    source: &str,
    path: &Path,
    generation: u64,
    current: &AtomicU64,
    proxy: &EventLoopProxy<AppEvent>,
) {
    let mut offset = match read_backlog(path) {
        Ok((lines, end)) => {
            send(proxy, source, true, lines, generation);
            end
        }
        Err(e) => {
            send(
                proxy,
                source,
                true,
                vec![format!("({} を読めない: {e})", path.display())],
                generation,
            );
            0
        }
    };
    // 断片は生バイトで持ち越す — poll 境界が multi-byte UTF-8 の途中に落ちうる。
    let mut partial: Vec<u8> = Vec::new();

    loop {
        std::thread::sleep(POLL_INTERVAL);
        if current.load(Ordering::Relaxed) != generation {
            return;
        }
        let len = match std::fs::metadata(path) {
            Ok(m) => m.len(),
            Err(_) => continue,
        };
        if len < offset {
            partial.clear();
            if let Ok((lines, end)) = read_backlog(path) {
                offset = end;
                send(proxy, source, true, lines, generation);
            }
            continue;
        }
        if len == offset {
            continue;
        }
        let Some(chunk) = read_range(path, offset, len) else {
            continue;
        };
        offset = len;
        partial.extend_from_slice(&chunk);
        let lines = drain_complete_lines(&mut partial);
        if !lines.is_empty() {
            send(proxy, source, false, lines, generation);
        }
    }
}

fn drain_complete_lines(buf: &mut Vec<u8>) -> Vec<String> {
    let Some(idx) = buf.iter().rposition(|&b| b == b'\n') else {
        return Vec::new();
    };
    let complete: Vec<u8> = buf.drain(..=idx).collect();
    String::from_utf8_lossy(&complete)
        .lines()
        .map(str::to_string)
        .collect()
}

fn send(
    proxy: &EventLoopProxy<AppEvent>,
    source: &str,
    reset: bool,
    lines: Vec<String>,
    generation: u64,
) {
    let _ = proxy.send_event(AppEvent::DebugLogChunk {
        source: source.to_string(),
        reset,
        lines,
        generation,
    });
}

fn read_backlog(path: &Path) -> std::io::Result<(Vec<String>, u64)> {
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    let start = len.saturating_sub(BACKLOG_BYTES);
    f.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    Ok((lines, len))
}

fn read_range(path: &Path, from: u64, to: u64) -> Option<Vec<u8>> {
    let mut f = std::fs::File::open(path).ok()?;
    f.seek(SeekFrom::Start(from)).ok()?;
    let mut buf = vec![0u8; usize::try_from(to - from).ok()?];
    f.read_exact(&mut buf).ok()?;
    Some(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// bare 名は `log_init.rs` と daemon 側の書き込み先と対 — rename 時は両側を揃える。
    #[test]
    fn log_path_resolves_known_sources() {
        assert_eq!(
            log_path("app"),
            Some(vp_paths::kdl_log::chronista_log_file("vp-app"))
        );
        assert_eq!(
            log_path("daemon"),
            Some(vp_paths::kdl_log::chronista_log_file("vp-daemon"))
        );
        assert!(log_path("evil").is_none());
    }

    #[test]
    fn read_backlog_returns_all_lines_when_small() {
        let dir = std::env::temp_dir().join("vp-debuglog-test");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("small.log");
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        let (lines, end) = read_backlog(&path).unwrap();
        assert_eq!(lines, vec!["one", "two", "three"]);
        assert_eq!(end, 14);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn drain_complete_lines_survives_multibyte_split() {
        let full = "ログ一行目\n途中".as_bytes();
        let split = 4;
        let mut buf: Vec<u8> = Vec::new();

        buf.extend_from_slice(&full[..split]);
        assert!(drain_complete_lines(&mut buf).is_empty());

        buf.extend_from_slice(&full[split..]);
        assert_eq!(drain_complete_lines(&mut buf), vec!["ログ一行目"]);
        assert_eq!(buf, "途中".as_bytes());
    }
}
