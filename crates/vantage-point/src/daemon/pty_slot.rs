use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use portable_pty::{CommandBuilder, NativePtySystem, PtySize, PtySystem};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

const REPLAY_CAP: usize = 256 * 1024;

/// reader ループ内の debounce では出力停止後の idle 画面を拾えないため、別 task で seq 変化時のみ書く。
const REPLAY_FLUSH_INTERVAL: Duration = Duration::from_secs(3);

fn sanitize_replay(part: &str) -> String {
    part.chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | '.') {
                '-'
            } else {
                c
            }
        })
        .collect()
}

pub fn replay_file_path_in(base: &Path, repo: &str, lane: &str) -> PathBuf {
    base.join("terminal_replay").join(format!(
        "{}__{}",
        sanitize_replay(repo),
        sanitize_replay(lane)
    ))
}

pub fn replay_file_path(repo: &str, lane: &str) -> PathBuf {
    replay_file_path_in(&crate::config::vp_state_dir(), repo, lane)
}

pub fn replay_file_path_session_in(
    base: &Path,
    repo: &str,
    lane: &str,
    session: crate::lane::session_registry::SessionKey,
) -> PathBuf {
    base.join("terminal_replay").join(format!(
        "{}__{}__{}",
        sanitize_replay(repo),
        sanitize_replay(lane),
        session
    ))
}

pub fn replay_file_path_session(
    repo: &str,
    lane: &str,
    session: crate::lane::session_registry::SessionKey,
) -> PathBuf {
    replay_file_path_session_in(&crate::config::vp_state_dir(), repo, lane, session)
}

pub fn migrate_legacy_replay_in(
    base: &Path,
    repo: &str,
    lane: &str,
    root: crate::lane::session_registry::SessionKey,
) {
    let legacy = replay_file_path_in(base, repo, lane);
    if !legacy.exists() {
        return;
    }
    let target = replay_file_path_session_in(base, repo, lane, root);
    if target.exists() {
        let _ = std::fs::remove_file(&legacy);
        return;
    }
    if let Some(dir) = target.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(e) = std::fs::rename(&legacy, &target) {
        tracing::debug!("replay 旧名の移設に失敗（best-effort）: {legacy:?} → {target:?}: {e}");
    }
}

pub fn migrate_legacy_replay(
    repo: &str,
    lane: &str,
    root: crate::lane::session_registry::SessionKey,
) {
    migrate_legacy_replay_in(&crate::config::vp_state_dir(), repo, lane, root)
}

/// reconcile が slot を畳んだ後に呼ぶこと。逆順だと `PtySlot::drop` の flush が file を書き戻す。
pub fn clear_replay_session_in(
    base: &Path,
    repo: &str,
    lane: &str,
    session: crate::lane::session_registry::SessionKey,
) {
    let path = replay_file_path_session_in(base, repo, lane, session);
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::debug!("session replay の削除に失敗（best-effort）: {path:?}: {e}"),
        Ok(()) => {}
    }
}

pub fn clear_replay_session(
    repo: &str,
    lane: &str,
    session: crate::lane::session_registry::SessionKey,
) {
    clear_replay_session_in(&crate::config::vp_state_dir(), repo, lane, session)
}

/// 残すと同名 lane の再作成時に旧画面が seed されて蘇る。session suffix は数字のみなので、
/// prefix 一致 + 残りが全数字の 2 条件で別 lane（`<repo>__<lane>x`）を誤爆しない。
pub fn clear_replay_in(base: &Path, repo: &str, lane: &str) -> std::io::Result<()> {
    match std::fs::remove_file(replay_file_path_in(base, repo, lane)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
        Ok(()) => {}
    }
    let dir = base.join("terminal_replay");
    let session_prefix = format!("{}__{}__", sanitize_replay(repo), sanitize_replay(lane));
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if let Some(suffix) = name.strip_prefix(&session_prefix)
                && !suffix.is_empty()
                && suffix.chars().all(|c| c.is_ascii_digit())
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    Ok(())
}

fn write_replay_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

fn load_replay_seed(path: &Path) -> VecDeque<u8> {
    match std::fs::read(path) {
        Ok(bytes) => {
            let start = bytes.len().saturating_sub(REPLAY_CAP);
            bytes[start..].iter().copied().collect()
        }
        Err(_) => VecDeque::new(),
    }
}

fn spawn_replay_flush_task(
    path: PathBuf,
    replay: Arc<Mutex<VecDeque<u8>>>,
    seq: Arc<AtomicU64>,
) -> Option<JoinHandle<()>> {
    let handle = tokio::runtime::Handle::try_current().ok()?;
    Some(handle.spawn(async move {
        let mut interval = tokio::time::interval(REPLAY_FLUSH_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_flushed: u64 = 0;
        // 初回 tick は即座に返るので skip (spawn 直後の seed をそのまま書き戻さない)。
        interval.tick().await;
        loop {
            interval.tick().await;
            let cur = seq.load(Ordering::Relaxed);
            if cur == last_flushed {
                continue;
            }
            let snapshot: Vec<u8> = {
                let buf = replay.lock().unwrap_or_else(|p| p.into_inner());
                buf.iter().copied().collect()
            };
            if write_replay_atomic(&path, &snapshot).is_ok() {
                last_flushed = cur;
            }
        }
    }))
}

pub struct PtySlot {
    /// reader task の ConPTY DSR auto-answer と外部 `write()` が同じ writer を使うため共有する。
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    pair: portable_pty::PtyPair,
    child: Box<dyn portable_pty::Child + Send>,
    pid: u32,
    shell_cmd: String,
    output_tx: broadcast::Sender<Vec<u8>>,
    /// reader task は lock 保持のまま append → broadcast send するので、`attach_output` の
    /// snapshot+subscribe と直列化され、各バイトは snapshot か rx のどちらか一方にだけ現れる。
    replay: Arc<Mutex<VecDeque<u8>>>,
    modes: Arc<Mutex<super::term_modes::TermModeTracker>>,
    replay_path: Option<PathBuf>,
    flush_handle: Option<JoinHandle<()>>,
    _reader_handle: tokio::task::JoinHandle<()>,
    /// 購読側でなく供給源で測る — output_tx の購読は demand-driven で、誰も見ていない lane では消えるため。
    last_output_at: Arc<AtomicU64>,
}

impl PtySlot {
    pub fn spawn(
        cwd: &str,
        shell_cmd: &str,
        args: &[String],
        env: &[(String, String)],
        cols: u16,
        rows: u16,
        replay_path: Option<PathBuf>,
    ) -> Result<(Self, broadcast::Receiver<Vec<u8>>)> {
        let pty_system = NativePtySystem::default();

        let pair = pty_system.openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })?;

        let mut cmd = CommandBuilder::new(shell_cmd);
        cmd.cwd(cwd);
        for arg in args {
            cmd.arg(arg);
        }
        // daemon が agent のツール shell から継承した env（NO_COLOR 等）を外す。caller env 注入より前に行う。
        for key in crate::spawn_env::inherited_agent_host_env_to_strip() {
            cmd.env_remove(key);
        }
        for (key, value) in env {
            cmd.env(key, value);
        }
        // GUI / launchd 起動だと PATH が `/usr/bin:/bin:/usr/sbin:/sbin` の最小集合になり user tool を見失う。
        {
            let base_path = env
                .iter()
                .find(|(k, _)| k == "PATH")
                .map(|(_, v)| v.clone())
                .or_else(|| std::env::var("PATH").ok())
                .unwrap_or_default();
            cmd.env("PATH", crate::spawn_env::augment_path_env(&base_path));
        }

        // launchd 起動の daemon は端末非接続で TERM を持たないので既定を注入する（caller 指定は尊重）。
        if !env.iter().any(|(k, _)| k == "TERM") {
            cmd.env("TERM", "xterm-256color");
        }

        // これが無いと claude は TERM=xterm-256color を見て 256 色に退行する。
        if !env.iter().any(|(k, _)| k == "COLORTERM") {
            cmd.env("COLORTERM", "truecolor");
        }

        // launchd / GUI 起動の daemon は LANG 不在で console の CJK が `_` 化するため、末端で UTF-8 を保証する。
        let locale = crate::spawn_env::utf8_locale();
        if !env.iter().any(|(k, _)| k == "LANG") {
            cmd.env("LANG", &locale);
        }
        if !env.iter().any(|(k, _)| k == "LC_CTYPE") {
            cmd.env("LC_CTYPE", &locale);
        }

        let child = pair.slave.spawn_command(cmd)?;
        let pid = child.process_id().unwrap_or(0);

        let reader = pair.master.try_clone_reader()?;
        let writer = Arc::new(Mutex::new(pair.master.take_writer()?));

        // reader task 開始前に subscriber を確保し、最初のバイトを取りこぼさない。
        let (output_tx, initial_rx) = broadcast::channel(256);

        let seed = match &replay_path {
            Some(p) => load_replay_seed(p),
            None => VecDeque::new(),
        };
        let replay = Arc::new(Mutex::new(seed));
        let replay_seq = Arc::new(AtomicU64::new(0));
        let last_output_at = Arc::new(AtomicU64::new(0));
        let modes = Arc::new(Mutex::new(super::term_modes::TermModeTracker::new()));

        let reader_handle = start_reader_task(
            reader,
            output_tx.clone(),
            Arc::clone(&writer),
            Arc::clone(&replay),
            Arc::clone(&replay_seq),
            Arc::clone(&last_output_at),
            Arc::clone(&modes),
        );

        let flush_handle = replay_path.as_ref().and_then(|p| {
            spawn_replay_flush_task(p.clone(), Arc::clone(&replay), Arc::clone(&replay_seq))
        });

        Ok((
            Self {
                writer,
                pair,
                child,
                pid,
                shell_cmd: shell_cmd.to_string(),
                output_tx,
                replay,
                modes,
                replay_path,
                flush_handle,
                _reader_handle: reader_handle,
                last_output_at,
            },
            initial_rx,
        ))
    }

    pub fn write(&mut self, data: &[u8]) -> Result<()> {
        let mut writer = self
            .writer
            .lock()
            .map_err(|_| anyhow::anyhow!("PtySlot writer mutex poisoned"))?;
        writer.write_all(data)?;
        writer.flush()?;
        Ok(())
    }

    pub fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        self.pair.master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        Ok(())
    }

    pub fn size(&self) -> Result<(u16, u16)> {
        let s = self.pair.master.get_size()?;
        Ok((s.cols, s.rows))
    }

    #[cfg(test)]
    pub fn subscribe_output(&self) -> broadcast::Receiver<Vec<u8>> {
        self.output_tx.subscribe()
    }

    pub fn attach_output(&self) -> (Vec<u8>, broadcast::Receiver<Vec<u8>>) {
        let guard = self.replay.lock().unwrap_or_else(|p| p.into_inner());
        let raw: Vec<u8> = guard.iter().copied().collect();
        let rx = self.output_tx.subscribe();
        let suffix = self
            .modes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .replay_suffix();
        drop(guard);
        // 問い合わせ（DA / DSR 等）は落とす（残すと xterm が応答して shell に `^[[?1;2c` が打たれる）。
        // mode は今の状態に合わせる。出力ゼロの slot は空のまま返す（pump の「空 = replay なし」契約）。
        if raw.is_empty() {
            return (raw, rx);
        }
        let mut snapshot = super::term_modes::strip_queries(&raw);
        snapshot.extend_from_slice(&suffix);
        (snapshot, rx)
    }

    pub fn last_output_at_ms(&self) -> Option<u64> {
        match self.last_output_at.load(Ordering::Relaxed) {
            0 => None,
            ms => Some(ms),
        }
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn shell_cmd(&self) -> &str {
        &self.shell_cmd
    }

    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for PtySlot {
    fn drop(&mut self) {
        // flush task を止めてから final flush (定期 flush と競合させない)。
        if let Some(h) = self.flush_handle.take() {
            h.abort();
        }
        if let Some(path) = &self.replay_path {
            let snapshot: Vec<u8> = {
                let buf = self.replay.lock().unwrap_or_else(|p| p.into_inner());
                buf.iter().copied().collect()
            };
            // 空 buffer は書かない (seed 前 / 出力ゼロの lane で既存 disk 画面を潰さない)。
            if !snapshot.is_empty() {
                let _ = write_replay_atomic(path, &snapshot);
            }
        }
        if let Err(e) = self.child.kill() {
            tracing::debug!("PtySlot drop: kill 失敗（既に終了済みの可能性）: {}", e);
        }
        if let Err(e) = self.child.wait() {
            tracing::debug!("PtySlot drop: wait 失敗: {}", e);
        }
    }
}

fn start_reader_task(
    mut reader: Box<dyn Read + Send>,
    tx: broadcast::Sender<Vec<u8>>,
    #[cfg_attr(not(windows), allow(unused_variables))] writer: Arc<Mutex<Box<dyn Write + Send>>>,
    replay: Arc<Mutex<VecDeque<u8>>>,
    replay_seq: Arc<AtomicU64>,
    last_output_at: Arc<AtomicU64>,
    modes: Arc<Mutex<super::term_modes::TermModeTracker>>,
) -> tokio::task::JoinHandle<()> {
    tokio::task::spawn_blocking(move || {
        #[cfg(windows)]
        let mut dsr_answered = false;
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => {
                    tracing::info!("PtySlot reader: EOF");
                    break;
                }
                Ok(n) => {
                    // 活動時刻の bump は DSR 処理より前（Windows の初回 DSR 除去で chunk が
                    // 空になっても「出力はあった」事実は変わらない）。
                    last_output_at.store(epoch_ms(), Ordering::Relaxed);
                    #[cfg_attr(not(windows), allow(unused_mut))]
                    let mut chunk = buf[..n].to_vec();

                    // ConPTY は起動時の DSR (`\x1b[6n`) に応答があるまで全出力を止めるが、xterm.js は後から
                    // subscribe するので間に合わない。spawn 時からいる reader が一度だけ `\x1b[1;1R` で応答し、
                    // 二重応答を避けるため応答済みの DSR は forward stream から除去する。
                    #[cfg(windows)]
                    {
                        const DSR_QUERY: &[u8] = b"\x1b[6n";
                        if !dsr_answered && chunk.windows(DSR_QUERY.len()).any(|w| w == DSR_QUERY) {
                            if let Ok(mut w) = writer.lock() {
                                let _ = w.write_all(b"\x1b[1;1R");
                                let _ = w.flush();
                            }
                            dsr_answered = true;
                            chunk = strip_byte_seq(&chunk, DSR_QUERY);
                            if chunk.is_empty() {
                                continue;
                            }
                        }
                    }

                    // append → send を同一 lock 内で行い attach_output との原子性を保つ。poisoned でも live を止めない。
                    {
                        let mut buf = replay.lock().unwrap_or_else(|p| p.into_inner());
                        modes
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .observe(&chunk);
                        buf.extend(chunk.iter().copied());
                        let overflow = buf.len().saturating_sub(REPLAY_CAP);
                        if overflow > 0 {
                            buf.drain(..overflow);
                        }
                        replay_seq.fetch_add(1, Ordering::Relaxed);
                        let _ = tx.send(chunk);
                    }
                }
                Err(e) => {
                    tracing::warn!("PtySlot reader error: {}", e);
                    break;
                }
            }
        }
    })
}

fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(windows)]
fn strip_byte_seq(data: &[u8], seq: &[u8]) -> Vec<u8> {
    if seq.is_empty() {
        return data.to_vec();
    }
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        if data[i..].starts_with(seq) {
            i += seq.len();
        } else {
            out.push(data[i]);
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_file_path_is_keyed_by_session_not_by_role() {
        let base = Path::new("/tmp/vp-test-state");
        let legacy = replay_file_path_in(base, "vp", "root");
        for session in [1, 2, 16] {
            let p = replay_file_path_session_in(base, "vp", "root", session);
            assert_eq!(
                p.file_name().unwrap(),
                std::ffi::OsStr::new(&format!("vp__root__{session}")),
                "session {session} の file は suffix 付き（旧名の特例を作らない）"
            );
            assert_ne!(
                p, legacy,
                "lane 単位の旧名は誰も使わない（session {session}）"
            );
        }
        assert_ne!(
            replay_file_path_session_in(base, "vp", "root", 16),
            replay_file_path_session_in(base, "vp", "root", 17),
        );
    }

    #[test]
    fn legacy_replay_migrates_to_the_current_root_session() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        let legacy = replay_file_path_in(base, "vp", "root");
        std::fs::create_dir_all(legacy.parent().unwrap()).expect("mkdir");
        std::fs::write(&legacy, b"pre-A6 screen").expect("write legacy");

        migrate_legacy_replay_in(base, "vp", "root", 5);
        assert!(!legacy.exists(), "旧名は移設後に残さない");
        let target = replay_file_path_session_in(base, "vp", "root", 5);
        assert_eq!(
            std::fs::read(&target).expect("移設先"),
            b"pre-A6 screen",
            "内容ごと現 root の file へ移る（upgrade で前回画面を失わない）"
        );

        migrate_legacy_replay_in(base, "vp", "root", 5);
        assert_eq!(std::fs::read(&target).expect("移設先"), b"pre-A6 screen");

        std::fs::write(&legacy, b"stale legacy").expect("write legacy again");
        migrate_legacy_replay_in(base, "vp", "root", 5);
        assert!(!legacy.exists());
        assert_eq!(
            std::fs::read(&target).expect("移設先"),
            b"pre-A6 screen",
            "session 自身の file を旧名で上書きしない"
        );
    }

    fn default_test_shell() -> String {
        std::env::var("SHELL").unwrap_or_else(|_| {
            if cfg!(windows) {
                "cmd.exe".to_string()
            } else {
                "/bin/sh".to_string()
            }
        })
    }

    fn spawn_output_fixture() -> (PtySlot, broadcast::Receiver<Vec<u8>>) {
        let (shell, args) = if cfg!(windows) {
            ("cmd.exe", vec!["/D", "/Q", "/K", "echo VP_PTY_READY"])
        } else {
            (
                "/bin/sh",
                vec![
                    "-c",
                    "printf 'VP_PTY_READY\\n'; while IFS= read -r line; do printf '%s\\n' \"$line\"; done",
                ],
            )
        };
        let args: Vec<String> = args.into_iter().map(String::from).collect();
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        PtySlot::spawn(&cwd, shell, &args, &[], 80, 24, None).expect("PTY spawn に失敗")
    }

    async fn receive_marker(rx: &mut broadcast::Receiver<Vec<u8>>, marker: &[u8]) -> Vec<u8> {
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            let mut received = Vec::new();
            loop {
                received.extend(rx.recv().await.expect("PTY 出力の受信"));
                if received.windows(marker.len()).any(|bytes| bytes == marker) {
                    return received;
                }
            }
        })
        .await
        .expect("タイムアウト: PTY の marker を受信できなかった")
    }

    #[tokio::test]
    async fn test_pty_spawn_and_output() {
        let (slot, mut rx) = spawn_output_fixture();
        assert_eq!(
            slot.shell_cmd(),
            if cfg!(windows) { "cmd.exe" } else { "/bin/sh" }
        );
        receive_marker(&mut rx, b"VP_PTY_READY").await;
    }

    #[tokio::test]
    async fn test_attach_output_replays_past_bytes() {
        let (mut slot, mut rx) = spawn_output_fixture();
        let first = receive_marker(&mut rx, b"VP_PTY_READY").await;

        let (snapshot, mut live_rx) = slot.attach_output();
        assert!(
            snapshot.starts_with(&first),
            "snapshot に過去出力が欠落なく含まれる"
        );

        let input: &[u8] = if cfg!(windows) {
            b"echo VP_PTY_LIVE\r"
        } else {
            b"VP_PTY_LIVE\n"
        };
        slot.write(input).expect("PTY への入力");
        receive_marker(&mut live_rx, b"VP_PTY_LIVE").await;
    }

    #[tokio::test]
    async fn test_replay_persists_and_seeds_across_respawn() {
        let shell = default_test_shell();
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("terminal_replay").join("proj__root");

        let marker = "VP_PERSIST_MARKER";
        {
            let (mut slot, mut rx) =
                PtySlot::spawn(&cwd, &shell, &[], &[], 80, 24, Some(path.clone()))
                    .expect("PTY spawn");
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            let echo: &[u8] = if cfg!(windows) {
                b"echo VP_PERSIST_MARKER\r"
            } else {
                b"echo VP_PERSIST_MARKER\n"
            };
            slot.write(echo).expect("write");
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            let mut seen = String::new();
            while tokio::time::Instant::now() < deadline && !seen.contains(marker) {
                if let Ok(Ok(b)) =
                    tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv()).await
                {
                    let t = String::from_utf8_lossy(&b);
                    if t.contains("\u{1b}[6n") {
                        let _ = slot.write(b"\x1b[1;1R");
                    }
                    seen.push_str(&t);
                }
            }
            assert!(seen.contains(marker), "1 本目で marker が出力される");
            let flush_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(6);
            while tokio::time::Instant::now() < flush_deadline && !path.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
            assert!(path.exists(), "flush task が disk へ replay を書くはず");
        }

        let disk = std::fs::read(&path).expect("read replay file");
        assert!(
            String::from_utf8_lossy(&disk).contains(marker),
            "disk replay に前回出力が残る"
        );

        let (slot2, _rx2) = PtySlot::spawn(&cwd, &shell, &[], &[], 80, 24, Some(path.clone()))
            .expect("PTY spawn 2");
        let (snapshot, _live) = slot2.attach_output();
        assert!(
            String::from_utf8_lossy(&snapshot).contains(marker),
            "seed した前回画面が attach snapshot に replay される (repo 再起動復元)"
        );
    }

    #[tokio::test]
    async fn test_pty_write_input() {
        let shell = default_test_shell();
        let cwd = std::env::temp_dir().to_string_lossy().to_string();

        let (mut slot, mut rx) =
            PtySlot::spawn(&cwd, &shell, &[], &[], 80, 24, None).expect("PTY spawn に失敗");

        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        let echo_cmd: &[u8] = if cfg!(windows) {
            b"echo HELLO_PTY_SLOT\r"
        } else {
            b"echo HELLO_PTY_SLOT\n"
        };
        slot.write(echo_cmd).expect("PTY への書き込みに失敗");

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut found = false;

        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv()).await {
                Ok(Ok(data)) => {
                    let text = String::from_utf8_lossy(&data);
                    // ConPTY は DSR への応答を受け取るまで描画を進めないので、テストが端末役として応答する。
                    if text.contains("\u{1b}[6n") {
                        let _ = slot.write(b"\x1b[1;1R");
                    }
                    if text.contains("HELLO_PTY_SLOT") {
                        found = true;
                        break;
                    }
                }
                Ok(Err(_)) => break,
                Err(_) => continue,
            }
        }

        assert!(found, "PTY 出力に HELLO_PTY_SLOT が含まれなかった");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_pty_spawn_injects_term_default() {
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        let args = vec![
            "-c".to_string(),
            "printf 'VPTERM[%s]\\n' \"$TERM\"; sleep 0.2".to_string(),
        ];
        let (_slot, mut rx) =
            PtySlot::spawn(&cwd, "/bin/sh", &args, &[], 80, 24, None).expect("PTY spawn に失敗");

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut buf = String::new();
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv()).await {
                Ok(Ok(data)) => {
                    buf.push_str(&String::from_utf8_lossy(&data));
                    if buf.contains("VPTERM[") && buf.contains(']') {
                        break;
                    }
                }
                Ok(Err(_)) => break,
                Err(_) => continue,
            }
        }

        assert!(
            buf.contains("VPTERM[xterm-256color]"),
            "PTY child の TERM が xterm-256color でない: 受信={:?}",
            buf
        );
    }

    #[tokio::test]
    async fn test_pty_drop_kills_child() {
        let shell = default_test_shell();
        let cwd = std::env::temp_dir().to_string_lossy().to_string();

        let (slot, _rx) =
            PtySlot::spawn(&cwd, &shell, &[], &[], 80, 24, None).expect("PTY spawn に失敗");
        let pid = slot.pid();

        if pid == 0 {
            return;
        }

        let alive_before = crate::platform::process_alive(pid);
        assert!(alive_before, "子プロセスが起動していない (PID: {})", pid);

        drop(slot);

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if !crate::platform::process_alive(pid) {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("Drop後2秒経ってもプロセスが終了していない (PID: {})", pid);
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn conpty_dsr_auto_answer_unblocks_output() {
        let Some(bash) = vp_paths::shell::find_git_bash() else {
            eprintln!("git-bash 不在のため skip (ConPTY DSR 回帰テスト)");
            return;
        };
        let bash = bash.to_string_lossy().to_string();
        let cwd = std::env::temp_dir().to_string_lossy().to_string();

        let args = vec!["-lc".to_string(), "echo VPMARKER_OUT; sleep 1".to_string()];
        let (_slot, mut rx) =
            PtySlot::spawn(&cwd, &bash, &args, &[], 80, 24, None).expect("PTY spawn");

        let mut buf: Vec<u8> = Vec::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(6);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(std::time::Duration::from_millis(500), rx.recv()).await {
                Ok(Ok(b)) => {
                    buf.extend_from_slice(&b);
                    if String::from_utf8_lossy(&buf).contains("VPMARKER_OUT") {
                        break;
                    }
                }
                Ok(Err(_)) => break,
                Err(_) => continue,
            }
        }

        let text = String::from_utf8_lossy(&buf);
        assert!(
            text.contains("VPMARKER_OUT"),
            "PtySlot の DSR auto-answer で ConPTY 出力が解禁されるはず。 受信={} bytes: <<{}>>",
            buf.len(),
            text.replace('\x1b', "\\e")
        );
        assert!(
            !text.contains("\u{1b}[6n"),
            "応答した startup DSR は stream から除去されるはず: <<{}>>",
            text.replace('\x1b', "\\e")
        );
    }
}
