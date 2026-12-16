use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

const LAUNCH_TIMEOUT: Duration = Duration::from_secs(20);
/// Task 経由の daemon は起動直後に DB 初期化で 20s 前後かかる（2026-12-10 の実測）ので、直接 spawn より長く待つ。
#[cfg(windows)]
const TASK_LAUNCH_TIMEOUT: Duration = Duration::from_secs(60);
const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// console を持たない子が console app を起動すると、孫ごとに新しい console 窓が開く。
/// 窓なしの console を持たせて、daemon の子（engine / git / hook）をそこに収める。
#[cfg(windows)]
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// `vantage-point` の `daemon/process.rs` の `LAUNCH_AGENT_LABEL` と同じ値を保つこと（vp-app はその crate に依存しない）。
#[cfg(target_os = "macos")]
const LAUNCH_AGENT_LABEL: &str = "club.chronista.vantage-point.daemon";

/// `vantage-point` の `daemon::process::scheduled_task_name` と同じ値を保つこと（vp-app はその crate に依存しない）。
#[cfg(any(windows, test))]
fn scheduled_task_name_for(profile: Option<&str>) -> String {
    match profile {
        Some(profile) => format!(r"VP\daemon-{profile}"),
        None => r"VP\daemon".to_string(),
    }
}

pub(crate) fn locate_vp_binary() -> PathBuf {
    if let Ok(explicit) = std::env::var("VP_BINARY") {
        return PathBuf::from(explicit);
    }
    if let Ok(mut exe) = std::env::current_exe() {
        exe.pop();
        #[cfg(windows)]
        let candidate = exe.join("vp.exe");
        #[cfg(unix)]
        let candidate = exe.join("vp");
        if candidate.is_file() {
            return candidate;
        }
    }
    #[cfg(windows)]
    {
        PathBuf::from("vp.exe")
    }
    #[cfg(unix)]
    {
        PathBuf::from("vp")
    }
}

fn is_localhost(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.contains("127.0.0.1") || lower.contains("localhost") || lower.contains("[::1]")
}

fn ping_health(url: &str) -> bool {
    let endpoint = format!("{}/api/health", url);
    match reqwest::blocking::Client::builder()
        .timeout(Duration::from_millis(500))
        .build()
    {
        Ok(client) => client
            .get(&endpoint)
            .send()
            .map(|r| r.status().is_success())
            .unwrap_or(false),
        Err(_) => false,
    }
}

#[cfg(target_os = "macos")]
fn try_kickstart_launch_agent() -> bool {
    // dev profile では踏まない: label は profile で分かれないので、kickstart で起きるのは brew 個体 (:32000) だけ。
    if vp_paths::vp_profile().is_some() {
        return false;
    }
    let uid = unsafe { libc::getuid() };
    let target = format!("gui/{uid}/{LAUNCH_AGENT_LABEL}");
    let loaded = Command::new("launchctl")
        .args(["print", &target])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !loaded {
        return false;
    }
    match Command::new("launchctl")
        .args(["kickstart", &target])
        .output()
    {
        Ok(out) if out.status.success() => true,
        Ok(out) => {
            tracing::warn!(
                "launchctl kickstart 非ゼロ ({}): {}",
                target,
                String::from_utf8_lossy(&out.stderr).trim()
            );
            false
        }
        Err(e) => {
            tracing::warn!("launchctl kickstart 実行失敗 ({}): {}", target, e);
            false
        }
    }
}

/// `\VP\daemon` が登録済みなら起動を Task Scheduler に委ねる。登録が無い・`/run` に失敗したら false。
/// 直接 spawn した個体は console を持たず、port も task と取り合う（2026-12-10 にターミナル窓が量産された）。
#[cfg(windows)]
fn try_run_scheduled_task() -> bool {
    use std::os::windows::process::CommandExt;

    // schtasks も console app なので、GUI から呼ぶと窓が一瞬出る。窓なしで呼ぶ。
    let schtasks = |args: &[&str]| {
        Command::new("schtasks")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    };
    let task = scheduled_task_name_for(vp_paths::vp_profile());
    if !schtasks(&["/query", "/tn", &task]) {
        return false;
    }
    // 起動途中の個体で task が Running なら、/run は IgnoreNew で無視されるだけで害はない。
    // 非ゼロ（task が無効化されている等）なら待っても起きないので、直接 spawn に進ませる。
    let ran = schtasks(&["/run", "/tn", &task]);
    if !ran {
        tracing::warn!("daemon auto-launch: schtasks /run {} が非ゼロ終了", task);
    }
    ran
}

fn wait_daemon_up(node_url: &str, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if ping_health(node_url) {
            tracing::info!("daemon up after auto-launch");
            return Ok(());
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    anyhow::bail!(
        "daemon auto-launch: {} に {}s 以内に応答なし",
        node_url,
        timeout.as_secs()
    )
}

pub fn ensure_daemon_ready(node_url: &str) -> Result<()> {
    if ping_health(node_url) {
        tracing::info!("daemon already up at {}", node_url);
        return Ok(());
    }
    if !is_localhost(node_url) {
        anyhow::bail!(
            "daemon 未起動 ({}): remote URL なので auto-launch しない",
            node_url
        );
    }

    // LaunchAgent job が居るなら起動は launchd に委ねる（直接 spawn 個体が port を握ると launchd job と所有権が割れる）。
    #[cfg(target_os = "macos")]
    if try_kickstart_launch_agent() {
        tracing::info!("daemon auto-launch: LaunchAgent kickstart に委譲");
        if wait_daemon_up(node_url, LAUNCH_TIMEOUT).is_ok() {
            return Ok(());
        }
        // kickstart しても up しない = plist の binary が不在/古い疑い。直接 spawn を最後の救済として試す
        // （競合しても daemon の二重起動ガードと bind AddrInUse で片方が譲る）。
        tracing::warn!(
            "daemon auto-launch: LaunchAgent kickstart 後も {} が up せず — 直接 spawn で救済を試みる（plist 破損の疑い、恢復は `vp daemon install` 再実行）",
            node_url
        );
    }

    // Task が居るなら起動は Task Scheduler に委ねる（macOS の LaunchAgent kickstart と同じ形）。
    // PC 起動直後は task の daemon が DB 初期化中で health が通らないだけのことが多い。
    #[cfg(windows)]
    if try_run_scheduled_task() {
        tracing::info!("daemon auto-launch: Task Scheduler に委譲");
        if wait_daemon_up(node_url, TASK_LAUNCH_TIMEOUT).is_ok() {
            return Ok(());
        }
        // 直接 spawn は最後の救済。task の個体と重なっても daemon 側の単一起動ロックで片方が退く。
        tracing::warn!(
            "daemon auto-launch: Task 起動後も {} が up せず — 直接 spawn で救済を試みる（恢復は `vp daemon install` 再実行）",
            node_url
        );
    }

    let vp_bin = locate_vp_binary();
    tracing::info!(
        "daemon auto-launch: spawning {} daemon (bg)",
        vp_bin.display()
    );

    let mut cmd = Command::new(&vp_bin);
    cmd.arg("daemon")
        // GUI / launchd 起動の最小 PATH が daemon → repo → claude へ伝播しないよう、ここで補う。
        .env("PATH", vp_paths::spawn_env::augmented_spawn_path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        // DETACHED_PROCESS だと daemon が console を持たず、子の claude / git ごとに窓が開いてフォーカスを奪う。
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        // setsid しないと vp-app が SIGTERM で死んだ時に daemon も SIGHUP で道連れになる。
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

    let child = cmd.spawn().with_context(|| {
        format!(
            "vp バイナリ起動失敗 ({}): 同梱 or PATH を確認してください",
            vp_bin.display()
        )
    })?;
    let pid = child.id();
    drop(child);
    tracing::info!("daemon spawned (pid={})", pid);

    wait_daemon_up(node_url, LAUNCH_TIMEOUT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheduled_task_name_matches_daemon_install() {
        // `vp daemon install`（vantage-point の scheduled_task_name）と同じ名前でないと委譲が空振りする。
        assert_eq!(scheduled_task_name_for(None), r"VP\daemon");
        assert_eq!(scheduled_task_name_for(Some("dev")), r"VP\daemon-dev");
    }
}
