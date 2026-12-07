//! in-app update の適用フロー。後半（daemon restart + relaunch）は setsid した helper に委ね GUI は即終了する。
//! helper は旧 GUI の終了を待ってから `open` する（稼働中だと `open` は activate になるだけ）。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use crate::daemon::launcher::locate_vp_binary;

static UPDATE_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateChannel {
    Brew,
    Direct,
}

pub fn detect_channel() -> UpdateChannel {
    #[cfg(target_os = "macos")]
    let caskroom = Path::new("/opt/homebrew/Caskroom/vantage-point");
    #[cfg(not(target_os = "macos"))]
    let caskroom = Path::new("");
    detect_channel_at(caskroom)
}

fn detect_channel_at(caskroom: &Path) -> UpdateChannel {
    if caskroom.exists() {
        UpdateChannel::Brew
    } else {
        UpdateChannel::Direct
    }
}

fn self_update_command(channel: UpdateChannel, vp_binary: &Path) -> (PathBuf, Vec<String>) {
    match channel {
        UpdateChannel::Brew => (
            PathBuf::from("brew"),
            vec![
                "upgrade".to_string(),
                "--cask".to_string(),
                "vantage-point".to_string(),
            ],
        ),
        UpdateChannel::Direct => (vp_binary.to_path_buf(), vec!["update".to_string()]),
    }
}

fn confirm_message(version: &str) -> String {
    format!(
        "Vantage Point を v{version} に更新します。\n\n\
         アプリと常駐 daemon を新しいバージョンに入れ替えて再起動します。\n\
         進行中のセッションは自動的に復帰します。"
    )
}

#[cfg(unix)]
fn current_app_bundle() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    app_bundle_of(&exe)
}

#[cfg(any(unix, test))]
fn app_bundle_of(exe: &Path) -> Option<PathBuf> {
    exe.ancestors()
        .find(|p| p.extension().is_some_and(|e| e == "app"))
        .map(|p| p.to_path_buf())
}

pub fn spawn_update_flow(version: String, on_phase: impl Fn(bool) + Send + 'static) {
    if UPDATE_IN_FLIGHT.swap(true, Ordering::SeqCst) {
        tracing::info!("in-app update: 既に更新フロー実行中のため click を無視");
        return;
    }
    // rfd の同期ダイアログは macOS では別スレッドから呼んでも main queue に回される。event loop を塞がないよう専用スレッドで出す。
    let spawned = thread::Builder::new()
        .name("update-flow".into())
        .spawn(move || {
            on_phase(true);
            run_update_flow(version);
            on_phase(false);
            UPDATE_IN_FLIGHT.store(false, Ordering::SeqCst);
        });
    if let Err(e) = spawned {
        UPDATE_IN_FLIGHT.store(false, Ordering::SeqCst);
        tracing::warn!("in-app update: flow スレッド起動失敗: {}", e);
    }
}

fn run_update_flow(version: String) {
    let result = rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Info)
        .set_title("Vantage Point を更新")
        .set_description(confirm_message(&version))
        .set_buttons(rfd::MessageButtons::OkCancel)
        .show();
    match result {
        rfd::MessageDialogResult::Ok => {}
        _ => {
            tracing::info!("in-app update: ユーザーがキャンセル (version={})", version);
            return;
        }
    }

    let vp = locate_vp_binary();
    let channel = detect_channel();
    // relaunch 先は差し替え前に控える — Windows の `vp update` は実行中の exe を `.old-*` へ退避する。
    #[cfg(windows)]
    let app_exe = std::env::current_exe().ok();
    tracing::info!(
        "in-app update: 適用開始 version={} channel={:?} vp={}",
        version,
        channel,
        vp.display()
    );

    let (program, args) = self_update_command(channel, &vp);
    if !run_step("self-update", &program, &args) {
        notify_failure("更新のダウンロードに失敗しました");
        return;
    }

    #[cfg(unix)]
    handoff_to_helper_and_exit(channel, &vp);
    #[cfg(windows)]
    handoff_to_helper_and_exit(channel, &vp, app_exe.as_deref());
}

fn run_step(label: &str, program: &Path, args: &[String]) -> bool {
    tracing::info!(
        "in-app update step [{}]: {} {:?}",
        label,
        program.display(),
        args
    );
    // Finder / Dock 起動の GUI は PATH が最小集合で brew 等を見つけられないので、補強した PATH を渡す。
    match Command::new(program)
        .args(args)
        .env("PATH", vp_paths::spawn_env::augmented_spawn_path())
        .status()
    {
        Ok(s) if s.success() => {
            tracing::info!("in-app update step [{}]: 成功", label);
            true
        }
        Ok(s) => {
            tracing::warn!("in-app update step [{}]: 失敗 exit={:?}", label, s.code());
            false
        }
        Err(e) => {
            tracing::warn!("in-app update step [{}]: spawn 失敗: {}", label, e);
            false
        }
    }
}

fn notify_failure(msg: &str) {
    if let Err(e) = notify_rust::Notification::new()
        .summary("Vantage Point 更新")
        .body(msg)
        .show()
    {
        tracing::warn!("in-app update: 失敗通知の表示に失敗: {}", e);
    }
}

#[cfg(any(unix, test))]
fn sh_quote(p: &Path) -> String {
    format!("'{}'", p.display().to_string().replace('\'', r"'\''"))
}

#[cfg(any(unix, test))]
const PARENT_WAIT_MAX_TICKS: u32 = 150;

/// Brew は cask postflight が daemon restart 済みなので helper では行わない（二重 restart で大幅に遅れる）。
#[cfg(any(unix, test))]
fn post_update_script(
    channel: UpdateChannel,
    parent_pid: u32,
    vp: &Path,
    app: Option<&Path>,
) -> Option<String> {
    let restart_daemon = channel == UpdateChannel::Direct;
    if !restart_daemon && app.is_none() {
        return None;
    }
    let mut script = format!(
        "echo \"[update-helper] start parent={parent_pid}\"\n\
         i=0\n\
         while kill -0 {parent_pid} 2>/dev/null; do\n\
         \x20 i=$((i+1))\n\
         \x20 [ \"$i\" -ge {PARENT_WAIT_MAX_TICKS} ] && break\n\
         \x20 sleep 0.2\n\
         done\n"
    );
    if restart_daemon {
        script.push_str(&format!("{} daemon restart\n", sh_quote(vp)));
    }
    if let Some(app) = app {
        script.push_str(&format!("open {}\n", sh_quote(app)));
    }
    script.push_str("echo \"[update-helper] done\"\n");
    Some(script)
}

#[cfg(unix)]
fn handoff_to_helper_and_exit(channel: UpdateChannel, vp: &Path) -> ! {
    match post_update_script(
        channel,
        std::process::id(),
        vp,
        current_app_bundle().as_deref(),
    ) {
        Some(script) => {
            let log_path = vp_paths::vp_log_dir().join("update-helper.log");
            let log = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path);
            let (stdout, stderr) = match log {
                Ok(f) => {
                    let err = f
                        .try_clone()
                        .map(std::process::Stdio::from)
                        .unwrap_or_else(|_| std::process::Stdio::null());
                    (std::process::Stdio::from(f), err)
                }
                Err(_) => (std::process::Stdio::null(), std::process::Stdio::null()),
            };
            let mut cmd = Command::new("sh");
            cmd.arg("-c")
                .arg(&script)
                .env("PATH", vp_paths::spawn_env::augmented_spawn_path())
                .stdin(std::process::Stdio::null())
                .stdout(stdout)
                .stderr(stderr);
            {
                use std::os::unix::process::CommandExt;
                unsafe {
                    cmd.pre_exec(|| {
                        if libc::setsid() == -1 {
                            return Err(std::io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
            }
            match cmd.spawn() {
                Ok(child) => {
                    tracing::info!(
                        "in-app update: 後半を helper に委譲 (pid={}, log={})",
                        child.id(),
                        log_path.display()
                    );
                    drop(child);
                }
                Err(e) => tracing::warn!("in-app update: helper spawn 失敗: {}", e),
            }
        }
        None => {
            tracing::warn!("in-app update: .app bundle 不明 (dev binary?) — 後半 helper 省略");
        }
    }
    std::process::exit(0);
}

#[cfg(any(windows, test))]
const PARENT_WAIT_TIMEOUT_SECS: u32 = 30;

#[cfg(any(windows, test))]
fn ps_quote(p: &Path) -> String {
    format!("'{}'", p.display().to_string().replace('\'', "''"))
}

#[cfg(any(windows, test))]
fn windows_relaunch_script(parent_pid: u32, app_exe: &Path) -> String {
    format!(
        "Wait-Process -Id {parent_pid} -Timeout {PARENT_WAIT_TIMEOUT_SECS} -ErrorAction SilentlyContinue; \
         Start-Process -FilePath {}",
        ps_quote(app_exe)
    )
}

#[cfg(windows)]
fn handoff_to_helper_and_exit(channel: UpdateChannel, vp: &Path, app_exe: Option<&Path>) -> ! {
    use std::os::windows::process::CommandExt;

    if channel == UpdateChannel::Direct {
        run_step(
            "daemon-restart",
            vp,
            &["daemon".to_string(), "restart".to_string()],
        );
    }
    match app_exe {
        Some(app_exe) => {
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            let script = windows_relaunch_script(std::process::id(), app_exe);
            match Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", &script])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS)
                .spawn()
            {
                Ok(child) => tracing::info!(
                    "in-app update: relaunch を helper に委譲 (pid={}, app={})",
                    child.id(),
                    app_exe.display()
                ),
                Err(e) => tracing::warn!("in-app update: relaunch helper spawn 失敗: {}", e),
            }
        }
        None => tracing::warn!("in-app update: 自分の exe path 不明 — relaunch 省略"),
    }
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ps_quote_escapes_single_quote() {
        assert_eq!(
            ps_quote(Path::new(r"C:\Users\o'brien\vp-app.exe")),
            r"'C:\Users\o''brien\vp-app.exe'"
        );
    }

    #[test]
    fn windows_relaunch_script_waits_parent_then_starts_app() {
        let s = windows_relaunch_script(1234, Path::new(r"C:\Users\x\.cargo\bin\vp-app.exe"));
        let wait = s.find("Wait-Process -Id 1234").expect("親 PID 待ちが無い");
        let start = s
            .find(r"Start-Process -FilePath 'C:\Users\x\.cargo\bin\vp-app.exe'")
            .expect("Start-Process が無い");
        assert!(wait < start, "親の終了を待ってから起動するべき: {s}");
        assert!(
            s.contains(&format!("-Timeout {PARENT_WAIT_TIMEOUT_SECS}")),
            "親待ちに上限が無い: {s}"
        );
    }

    #[test]
    fn detect_channel_brew_when_caskroom_exists() {
        let dir = std::env::temp_dir();
        assert_eq!(detect_channel_at(&dir), UpdateChannel::Brew);
    }

    #[test]
    fn detect_channel_direct_when_caskroom_absent() {
        let missing = std::env::temp_dir().join("vp-nonexistent-caskroom-должно-отсутствовать");
        assert_eq!(detect_channel_at(&missing), UpdateChannel::Direct);
    }

    #[test]
    fn self_update_command_brew_is_cask_upgrade() {
        let (p, args) = self_update_command(UpdateChannel::Brew, Path::new("/usr/local/bin/vp"));
        assert_eq!(p, PathBuf::from("brew"));
        assert_eq!(args, vec!["upgrade", "--cask", "vantage-point"]);
    }

    #[test]
    fn self_update_command_direct_uses_vp_binary() {
        let vp = Path::new("/opt/homebrew/bin/vp");
        let (p, args) = self_update_command(UpdateChannel::Direct, vp);
        assert_eq!(p, vp.to_path_buf());
        assert_eq!(args, vec!["update"]);
    }

    #[test]
    fn app_bundle_of_walks_to_dot_app() {
        let exe = Path::new("/Applications/VantagePoint.app/Contents/MacOS/vp-app");
        assert_eq!(
            app_bundle_of(exe),
            Some(PathBuf::from("/Applications/VantagePoint.app"))
        );
    }

    #[test]
    fn app_bundle_of_none_outside_bundle() {
        let exe = Path::new("/Users/x/.cargo/bin/vp-app");
        assert_eq!(app_bundle_of(exe), None);
    }

    #[test]
    fn confirm_message_mentions_version() {
        let m = confirm_message("0.47.0");
        assert!(m.contains("0.47.0"), "ダイアログ文言に version が無い: {m}");
    }

    #[test]
    fn sh_quote_wraps_plain_path() {
        assert_eq!(
            sh_quote(Path::new("/Applications/VantagePoint.app")),
            "'/Applications/VantagePoint.app'"
        );
    }

    #[test]
    fn sh_quote_escapes_single_quote() {
        assert_eq!(sh_quote(Path::new("/tmp/o'brien")), r"'/tmp/o'\''brien'");
    }

    #[test]
    fn post_update_script_brew_skips_daemon_restart() {
        let s = post_update_script(
            UpdateChannel::Brew,
            1234,
            Path::new("/opt/homebrew/bin/vp"),
            Some(Path::new("/Applications/VantagePoint.app")),
        )
        .expect("Brew + app で script が組まれるべき");
        assert!(
            !s.contains("daemon restart"),
            "Brew に daemon restart は不要: {s}"
        );
        assert!(
            s.contains("open '/Applications/VantagePoint.app'"),
            "open が無い: {s}"
        );
        assert!(s.contains("kill -0 1234"), "親 PID 待ちが無い: {s}");
    }

    #[test]
    fn post_update_script_direct_restarts_daemon_before_open() {
        let s = post_update_script(
            UpdateChannel::Direct,
            1234,
            Path::new("/opt/homebrew/bin/vp"),
            Some(Path::new("/Applications/VantagePoint.app")),
        )
        .expect("Direct + app で script が組まれるべき");
        let restart = s
            .find("'/opt/homebrew/bin/vp' daemon restart")
            .expect("daemon restart が無い");
        let open = s.find("open '").expect("open が無い");
        assert!(
            restart < open,
            "daemon restart は open より前であるべき: {s}"
        );
    }

    #[test]
    fn post_update_script_direct_without_app_restarts_only() {
        let s = post_update_script(
            UpdateChannel::Direct,
            1234,
            Path::new("/usr/local/bin/vp"),
            None,
        )
        .expect("Direct はapp 無しでも script が組まれるべき");
        assert!(s.contains("daemon restart"), "daemon restart が無い: {s}");
        assert!(!s.contains("open "), "app 不明なのに open がある: {s}");
    }

    #[test]
    fn post_update_script_brew_without_app_is_none() {
        assert_eq!(
            post_update_script(
                UpdateChannel::Brew,
                1234,
                Path::new("/opt/homebrew/bin/vp"),
                None
            ),
            None
        );
    }

    #[test]
    fn post_update_script_parent_wait_has_upper_bound() {
        let s = post_update_script(
            UpdateChannel::Direct,
            9,
            Path::new("/usr/local/bin/vp"),
            None,
        )
        .unwrap();
        assert!(
            s.contains(&PARENT_WAIT_MAX_TICKS.to_string()),
            "親待ちループに上限が無い: {s}"
        );
    }
}
