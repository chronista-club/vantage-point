use anyhow::Result;
use std::path::{Path, PathBuf};

#[cfg(target_os = "macos")]
mod launch_agent;

// MIDI task の回復 (12s) + client close (2s) + scheduling の余裕。
pub(crate) const DAEMON_STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

fn wait_until_stopped(timeout: std::time::Duration, mut is_running: impl FnMut() -> bool) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while is_running() {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return false;
        }
        std::thread::sleep(remaining.min(std::time::Duration::from_millis(50)));
    }
    true
}

/// profile で分けないと dev binary が本番 daemon の pidfile を掴んで止めてしまう。
/// temp_dir 配下なのは pidfile を reboot で消すため。
pub fn daemon_dir() -> PathBuf {
    std::env::temp_dir().join(vp_paths::app_dir_name())
}

pub fn pid_file() -> PathBuf {
    daemon_dir().join("daemon.pid")
}

/// 単一起動ロックのファイル。守る資源（pidfile・DB）が profile 単位なので、ロックも profile 単位に 1 つ。
pub fn instance_lock_file() -> PathBuf {
    daemon_dir().join("daemon.lock")
}

/// 単一起動ロックの取得結果。
pub enum InstanceLock {
    /// 取得できた。File を落とすとロックが外れるので、daemon の寿命の間保持する。
    Acquired(std::fs::File),
    /// 別の daemon が保持している。
    HeldByOther,
    /// ファイルを開けない等。起動は止めない（ロック無しでも以前の挙動に戻るだけ）。
    Unavailable(std::io::Error),
}

/// pidfile と health は起動完了まで見えないので、同時に起きた 2 体は互いを見落とす
/// （2026-12-10、PC 起動直後に Task と vp-app が 1 秒差で起動し、DB lock と port を分け合って 2 体とも残った）。
/// OS のファイルロックは取得の瞬間に排他され、プロセスが死ねば OS が外す。
pub fn try_acquire_instance_lock(path: &Path) -> InstanceLock {
    if let Some(dir) = path.parent()
        && let Err(e) = std::fs::create_dir_all(dir)
    {
        return InstanceLock::Unavailable(e);
    }
    let file = match std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
    {
        Ok(f) => f,
        Err(e) => return InstanceLock::Unavailable(e),
    };
    match file.try_lock() {
        Ok(()) => InstanceLock::Acquired(file),
        Err(std::fs::TryLockError::WouldBlock) => InstanceLock::HeldByOther,
        Err(std::fs::TryLockError::Error(e)) => InstanceLock::Unavailable(e),
    }
}

/// 保持者が退くのを `timeout` まで待って取り直す。restart 直後は旧個体が pidfile を消してから
/// runtime の後片付けを終えるまでロックを持っているので、即座に諦めると後継が居なくなる。
pub fn acquire_instance_lock_waiting(path: &Path, timeout: std::time::Duration) -> InstanceLock {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match try_acquire_instance_lock(path) {
            InstanceLock::HeldByOther if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            other => return other,
        }
    }
}

pub fn is_daemon_running() -> Option<u32> {
    if let Some(pid) = check_pid_file() {
        return Some(pid);
    }

    check_daemon_port()
}

fn check_pid_file() -> Option<u32> {
    let pid_path = pid_file();
    if !pid_path.exists() {
        return None;
    }
    let pid_str = std::fs::read_to_string(&pid_path).ok()?;
    let pid: u32 = pid_str.trim().parse().ok()?;

    let alive = crate::platform::process_alive(pid);
    if alive {
        Some(pid)
    } else {
        let _ = std::fs::remove_file(&pid_path);
        None
    }
}

fn check_daemon_port() -> Option<u32> {
    let url = format!("http://[::1]:{}/api/health", crate::cli::daemon_port());
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(2))
        .build()
        .ok()?;
    let resp = client.get(&url).send().ok()?;
    let health: crate::cli::HealthResponse = resp.json().ok()?;

    let dir = daemon_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::warn!("PIDファイルディレクトリ作成失敗: {}", e);
    }
    if let Err(e) = std::fs::write(pid_file(), health.pid.to_string()) {
        tracing::warn!("PIDファイル復元書き込み失敗: {}", e);
    }
    tracing::info!(
        "PIDファイル復元（ポートフォールバック）: PID {}",
        health.pid
    );

    Some(health.pid)
}

pub fn write_pid_file() -> Result<()> {
    let dir = daemon_dir();
    std::fs::create_dir_all(&dir)?;
    let pid = std::process::id();
    std::fs::write(pid_file(), pid.to_string())?;
    tracing::info!(
        "PIDファイル書き出し: {} (PID: {})",
        pid_file().display(),
        pid
    );
    Ok(())
}

pub fn remove_pid_file() {
    let path = pid_file();
    if path.exists() {
        if let Err(e) = std::fs::remove_file(&path) {
            tracing::warn!("PIDファイル削除失敗: {}", e);
        } else {
            tracing::info!("PIDファイル削除: {}", path.display());
        }
    }
}

pub fn ensure_daemon_running(port: u16) -> Result<u32> {
    if let Some(pid) = is_daemon_running() {
        tracing::info!("daemon は既に起動中 (PID: {})", pid);
        return Ok(pid);
    }

    tracing::info!("daemon を自動起動します (port: {})", port);

    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    cmd.args(["daemon", "--port", &port.to_string()])
        // GUI/launchd 起動の最小 PATH が daemon → repo へ伝播するのを spawn 最上流で断つ。
        .env("PATH", crate::spawn_env::augmented_spawn_path())
        // LANG も同様に補強し、子 PtySlot が UTF-8 ロケールを継承できるようにする。
        .env("LANG", crate::spawn_env::utf8_locale())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    let child = cmd.spawn()?;

    let pid = child.id();
    tracing::info!("daemon 起動完了 (PID: {})", pid);
    Ok(pid)
}

/// Windows には SIGTERM 相当が無く、別 console / process group の daemon には console-ctrl も届かないため、
/// `/api/shutdown` で正常終了させて surrealkv を Drop で flush/close させる。
#[cfg(windows)]
fn try_graceful_shutdown(pid: u32) -> bool {
    let port = crate::cli::daemon_port();
    let url = format!("http://127.0.0.1:{port}/api/shutdown");

    let client = match reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(2))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("graceful shutdown client 生成失敗: {e} — hard kill に移行");
            return false;
        }
    };
    if let Err(e) = client.post(&url).send() {
        tracing::warn!("graceful shutdown RPC 不達 ({url}): {e} — hard kill に移行");
        return false;
    }
    tracing::info!("graceful shutdown RPC 送信 (POST {url})、 clean exit を待機");

    if wait_until_stopped(DAEMON_STOP_TIMEOUT, || crate::platform::process_alive(pid)) {
        return true;
    }
    tracing::warn!("graceful shutdown timeout (15s) — hard kill に移行");
    false
}

pub fn stop_daemon(pid: u32) -> Result<()> {
    tracing::info!("Daemon 停止要求 (PID: {})", pid);

    // u32 → i32 overflow は Unix の kill(2) で扱えないため早期 Err
    if i32::try_from(pid).is_err() {
        anyhow::bail!("PID {} が i32 範囲外 — 停止対象として不正", pid);
    }

    #[cfg(windows)]
    if try_graceful_shutdown(pid) {
        tracing::info!("Daemon graceful shutdown 完了 (PID: {})", pid);
        remove_pid_file();
        return Ok(());
    }

    if !crate::platform::process_terminate(pid) {
        tracing::warn!("SIGTERM 送信失敗 (PID: {}) — 既に死んでいる可能性", pid);
        remove_pid_file();
        return Ok(());
    }

    // port での生存確認は使わない。shutdown 中は port がまだ開いていて、誤検出で SIGKILL を送ってしまう。
    if !wait_until_stopped(DAEMON_STOP_TIMEOUT, || {
        check_pid_file().is_some_and(|running_pid| running_pid == pid)
    }) {
        tracing::warn!("SIGTERM後15s経ってもDaemonが生存、SIGKILLを送信");
        if !crate::platform::process_kill(pid) {
            tracing::warn!("SIGKILL 送信失敗 (PID: {})", pid);
        }
        remove_pid_file();
    }
    Ok(())
}

pub const LAUNCH_AGENT_LABEL: &str = "club.chronista.vantage-point.daemon";

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// launchd は PATH を痩せさせ LANG を剥がす（C ロケールで CJK が化ける）ので、PATH と UTF-8 ロケールを焼く。
/// stdout/stderr は crash-restart loop の調査用に launchd に捕捉させる。
pub fn generate_launch_agent_plist(
    vp_binary: &Path,
    port: u16,
    path_env: &str,
    lang: &str,
    log_dir: &Path,
) -> String {
    // Standard だと CPU 時間の大半が utility に落ちるので、build と同段にせず Interactive にする。
    // XNU は DAEMON_INTERACTIVE の main thread を default QoS にするので lane は通常 spawn でよい。
    let exec = xml_escape(&vp_binary.to_string_lossy());
    let path_env = xml_escape(path_env);
    let lang = xml_escape(lang);
    let out = xml_escape(&log_dir.join("daemon.launchd.out.log").to_string_lossy());
    let err = xml_escape(&log_dir.join("daemon.launchd.err.log").to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LAUNCH_AGENT_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exec}</string>
        <string>daemon</string>
        <string>--port</string>
        <string>{port}</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>{path_env}</string>
        <key>LANG</key>
        <string>{lang}</string>
        <key>LC_CTYPE</key>
        <string>{lang}</string>
    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>StandardOutPath</key>
    <string>{out}</string>
    <key>StandardErrorPath</key>
    <string>{err}</string>
</dict>
</plist>
"#
    )
}

#[cfg(target_os = "macos")]
pub fn launch_agent_plist_path() -> Option<PathBuf> {
    dirs::home_dir().map(|h| {
        h.join("Library/LaunchAgents")
            .join(format!("{LAUNCH_AGENT_LABEL}.plist"))
    })
}

#[cfg(target_os = "macos")]
pub fn install_launch_agent(vp_binary: &Path, port: u16) -> Result<PathBuf> {
    use anyhow::Context;

    let plist_path =
        launch_agent_plist_path().context("home dir 解決失敗（LaunchAgent path 不明）")?;
    if let Some(parent) = plist_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("LaunchAgents dir 作成失敗: {}", parent.display()))?;
    }

    // StandardOut/ErrPath の親（log dir）を先に作る（launchd は dir を作らない）。
    let log_dir = crate::config::vp_log_dir();
    if let Err(e) = std::fs::create_dir_all(&log_dir) {
        tracing::warn!("log dir 作成失敗（launchd log は出ないかも）: {}", e);
    }

    let path_env = crate::spawn_env::augmented_spawn_path();
    let lang = crate::spawn_env::utf8_locale();
    let content = generate_launch_agent_plist(vp_binary, port, &path_env, &lang, &log_dir);
    std::fs::write(&plist_path, content)
        .with_context(|| format!("plist 書き出し失敗: {}", plist_path.display()))?;

    let uid = unsafe { libc::getuid() };
    let domain = format!("gui/{uid}");
    launch_agent::reload(&domain, &plist_path, port)?;
    Ok(plist_path)
}

#[cfg(target_os = "macos")]
pub fn uninstall_launch_agent() -> Result<()> {
    use anyhow::Context;

    let uid = unsafe { libc::getuid() };
    let service_target = format!("gui/{uid}/{LAUNCH_AGENT_LABEL}");
    let _ = std::process::Command::new("launchctl")
        .args(["bootout", &service_target])
        .output();
    if let Some(plist_path) = launch_agent_plist_path()
        && plist_path.exists()
    {
        std::fs::remove_file(&plist_path)
            .with_context(|| format!("plist 削除失敗: {}", plist_path.display()))?;
    }
    Ok(())
}

// run-as-user (InteractiveToken) 必須: LocalSystem だと %USERPROFILE% / Creo credential / data_dir を見失う。
// surrealkv の stale LOCK は Windows では OS が自動解放するので、再起動で self-heal する。

#[cfg(windows)]
pub fn scheduled_task_name() -> String {
    match vp_paths::vp_profile() {
        Some(profile) => format!(r"VP\daemon-{profile}"),
        None => r"VP\daemon".to_string(),
    }
}

#[cfg(windows)]
fn current_user() -> String {
    let user = std::env::var("USERNAME").unwrap_or_default();
    match std::env::var("USERDOMAIN") {
        Ok(domain) if !domain.is_empty() => format!(r"{domain}\{user}"),
        _ => user,
    }
}

#[cfg(windows)]
pub fn generate_task_xml(vp_binary: &Path, port: u16, user: &str, task_uri: &str) -> String {
    let command = xml_escape(&vp_binary.to_string_lossy());
    let user = xml_escape(user);
    let uri = xml_escape(task_uri);
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Vantage Point daemon (logon always-on + crash auto-restart)</Description>
    <URI>{uri}</URI>
  </RegistrationInfo>
  <Triggers>
    <!-- keep-alive: 過去 StartBoundary + 無期限 Repetition。 毎分発火し、 daemon 生存中は
         MultipleInstancesPolicy=IgnoreNew で skip、 死んでいれば再起動する（RestartOnFailure は
         外部 kill に対し発火が不安定なため、 これを主機構にする）。 StartWhenAvailable で
         現ログオンセッションでも即起動し、 reboot 後の取りこぼしも拾う。 -->
    <TimeTrigger>
      <StartBoundary>2020-01-01T00:00:00</StartBoundary>
      <Enabled>true</Enabled>
      <Repetition>
        <Interval>PT1M</Interval>
        <StopAtDurationEnd>false</StopAtDurationEnd>
      </Repetition>
    </TimeTrigger>
    <!-- reboot / 再ログオン時の即時起動（TimeTrigger の StartWhenAvailable と二重の安全網）。 -->
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{user}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>true</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
    <RestartOnFailure>
      <Interval>PT1M</Interval>
      <Count>999</Count>
    </RestartOnFailure>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{command}</Command>
      <Arguments>daemon --port {port}</Arguments>
    </Exec>
  </Actions>
</Task>
"#
    )
}

/// 文字列を UTF-16LE + BOM で書き出す。schtasks の `/xml` は UTF-16 を要求し、
/// UTF-8 だと "The task XML is malformed" 等で弾かれるため。
#[cfg(windows)]
fn write_utf16le_bom(path: &Path, s: &str) -> std::io::Result<()> {
    let mut bytes: Vec<u8> = vec![0xFF, 0xFE];
    for unit in s.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    std::fs::write(path, bytes)
}

#[cfg(windows)]
const VPW_EXE_NAME: &str = "vpw.exe";

/// Task Scheduler の起動対象を解決する。
/// `vp.exe` の隣（または symlink 解決後の実体の隣）に `vpw.exe` があれば窓なし起動役を使う。
#[cfg(windows)]
pub fn resolve_task_executable(vp_binary: &Path) -> PathBuf {
    let direct = vp_binary.with_file_name(VPW_EXE_NAME);
    if direct.is_file() {
        return direct;
    }
    if let Ok(canonical) = dunce::canonicalize(vp_binary) {
        let resolved = canonical.with_file_name(VPW_EXE_NAME);
        if resolved.is_file() {
            return resolved;
        }
    }
    vp_binary.to_path_buf()
}

/// 登録済み Task XML の `<Command>` が `vp.exe` 直起動なら `vpw.exe` への移行対象と判定する。
#[cfg(any(windows, test))]
fn task_xml_needs_vpw_migration(xml: &str) -> bool {
    let Some(start) = xml.find("<Command>") else {
        return false;
    };
    let rest = &xml[start + "<Command>".len()..];
    let Some(end) = rest.find("</Command>") else {
        return false;
    };
    let raw = rest[..end].trim().replace("&quot;", "\"");
    let cmd = raw.trim_matches('"');
    let file_name = cmd.rsplit(['\\', '/']).next().unwrap_or(cmd);
    file_name.eq_ignore_ascii_case("vp.exe")
}

/// 既存 Task が `vp.exe` を直接起動していて、現在 `vpw.exe` が使える場合だけ付け替える。
#[cfg(windows)]
pub fn migrate_scheduled_task_to_vpw_if_needed(vp_binary: &Path, port: u16) -> bool {
    let resolved = resolve_task_executable(vp_binary);
    let is_vpw = resolved
        .file_name()
        .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(VPW_EXE_NAME));
    if !is_vpw {
        return false;
    }

    let task_name = scheduled_task_name();
    let Ok(out) = std::process::Command::new("schtasks")
        .args(["/query", "/tn", &task_name, "/xml"])
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let xml = String::from_utf8_lossy(&out.stdout);
    if !task_xml_needs_vpw_migration(&xml) {
        return false;
    }

    match install_scheduled_task(vp_binary, port) {
        Ok(_) => {
            tracing::info!(
                task = %task_name,
                exe = %resolved.display(),
                "Task Scheduler task を vpw.exe 起動へ移行しました"
            );
            true
        }
        Err(e) => {
            tracing::warn!(task = %task_name, error = %e, "vpw.exe への task 移行に失敗");
            false
        }
    }
}

#[cfg(windows)]
pub fn install_scheduled_task(vp_binary: &Path, port: u16) -> Result<String> {
    use anyhow::Context;

    let task_name = scheduled_task_name();
    let task_uri = format!(r"\{task_name}");
    let user = current_user();
    let task_exe = resolve_task_executable(vp_binary);
    let xml = generate_task_xml(&task_exe, port, &user, &task_uri);

    let xml_path = std::env::temp_dir().join(format!("vp-daemon-task-{port}.xml"));
    write_utf16le_bom(&xml_path, &xml)
        .with_context(|| format!("task XML 書き出し失敗: {}", xml_path.display()))?;

    let out = std::process::Command::new("schtasks")
        .args([
            "/create",
            "/tn",
            &task_name,
            "/xml",
            &xml_path.to_string_lossy(),
            "/f",
        ])
        .output()
        .context("schtasks /create 実行失敗（schtasks が PATH に無い？）")?;
    let _ = std::fs::remove_file(&xml_path);

    if !out.status.success() {
        // schtasks の出力は console codepage のことがあるので lossy で best-effort 表示。
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        anyhow::bail!(
            "schtasks /create 失敗（task={task_name}）: {} {}",
            stderr.trim(),
            stdout.trim()
        );
    }
    Ok(task_name)
}

/// `launchctl bootout` と揃えるため、`/end` で稼働中の daemon を止めてから `/delete` する。
#[cfg(windows)]
pub fn uninstall_scheduled_task() -> Result<String> {
    let task_name = scheduled_task_name();
    let _ = std::process::Command::new("schtasks")
        .args(["/end", "/tn", &task_name])
        .output();
    let _ = std::process::Command::new("schtasks")
        .args(["/delete", "/tn", &task_name, "/f"])
        .output();
    Ok(task_name)
}

#[cfg(test)]
mod tests {
    use super::*;

    static PID_FILE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn test_daemon_dir_path() {
        let dir = daemon_dir();
        // "vp" 固定 assert だと VP_PROFILE=dev 環境の cargo test で偽陽性に落ちる。
        assert!(dir.starts_with(std::env::temp_dir()));
        assert_eq!(dir.file_name().unwrap(), vp_paths::app_dir_name());
    }

    #[test]
    fn test_pid_file_path() {
        let path = pid_file();
        assert!(path.to_string_lossy().contains("daemon.pid"));
        assert_eq!(path.parent().unwrap(), daemon_dir());
    }

    #[test]
    fn instance_lock_excludes_second_holder_until_released() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("daemon-32000.lock");

        let first = match try_acquire_instance_lock(&path) {
            InstanceLock::Acquired(f) => f,
            _ => panic!("最初の取得は成功するはず（親ディレクトリも作る）"),
        };
        assert!(
            matches!(try_acquire_instance_lock(&path), InstanceLock::HeldByOther),
            "保持中は 2 体目が取れない"
        );

        drop(first);
        assert!(
            matches!(try_acquire_instance_lock(&path), InstanceLock::Acquired(_)),
            "保持者が居なくなれば取り直せる"
        );
    }

    #[test]
    fn instance_lock_lives_next_to_pid_file() {
        // pidfile と同じ profile 単位の置き場所でないと、別 profile の daemon と排他したり漏れたりする。
        assert_eq!(instance_lock_file().parent(), pid_file().parent());
    }

    #[test]
    fn waiting_acquire_gets_lock_once_holder_leaves() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.lock");
        let InstanceLock::Acquired(holder) = try_acquire_instance_lock(&path) else {
            panic!("最初の取得は成功するはず");
        };
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            drop(holder);
        });
        assert!(
            matches!(
                acquire_instance_lock_waiting(&path, std::time::Duration::from_secs(5)),
                InstanceLock::Acquired(_)
            ),
            "保持者が待ち時間内に退けば取れる"
        );
        releaser.join().unwrap();
    }

    #[test]
    fn waiting_acquire_gives_up_after_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.lock");
        let InstanceLock::Acquired(_holder) = try_acquire_instance_lock(&path) else {
            panic!("最初の取得は成功するはず");
        };
        assert!(
            matches!(
                acquire_instance_lock_waiting(&path, std::time::Duration::from_millis(300)),
                InstanceLock::HeldByOther
            ),
            "保持者が居座れば待ち時間で諦める"
        );
    }

    #[test]
    fn test_generate_launch_agent_plist_shape() {
        let plist = generate_launch_agent_plist(
            Path::new("/usr/local/bin/vp"),
            32000,
            "/opt/homebrew/bin:/usr/bin",
            "ja_JP.UTF-8",
            Path::new("/tmp/vp-log"),
        );
        assert!(plist.contains("<string>club.chronista.vantage-point.daemon</string>"));
        assert!(plist.contains("<string>/usr/local/bin/vp</string>"));
        assert!(plist.contains("<string>daemon</string>"));
        assert!(plist.contains("<string>32000</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>"));
        assert!(plist.contains("<key>KeepAlive</key>"));
        assert!(plist.contains("<key>ProcessType</key>\n    <string>Interactive</string>"));
        assert!(plist.contains("/opt/homebrew/bin:/usr/bin"));
        assert!(plist.contains("<key>LANG</key>"));
        assert!(plist.contains("<key>LC_CTYPE</key>"));
        assert!(plist.contains("<string>ja_JP.UTF-8</string>"));
        assert!(plist.contains("daemon.launchd.out.log"));
    }

    #[test]
    fn test_launch_agent_plist_xml_escapes() {
        let plist = generate_launch_agent_plist(
            Path::new("/Users/a&b/vp"),
            32000,
            "/x<y>/bin",
            "en_US.UTF-8",
            Path::new("/tmp/l"),
        );
        assert!(plist.contains("/Users/a&amp;b/vp"));
        assert!(plist.contains("/x&lt;y&gt;/bin"));
        assert!(!plist.contains("a&b/vp"), "生の & が残ってはいけない");
    }

    #[cfg(windows)]
    #[test]
    fn test_generate_task_xml_shape() {
        let xml = generate_task_xml(
            Path::new(r"C:\Users\a&b\vp.exe"),
            32000,
            r"DOMAIN\user",
            r"\VP\daemon",
        );
        assert!(xml.contains("<Arguments>daemon --port 32000</Arguments>"));
        // keep-alive の主機構は TimeTrigger + 無期限 Repetition + IgnoreNew（RestartOnFailure は外部 kill に不安定なので補助）。
        assert!(xml.contains("<TimeTrigger>"));
        assert!(xml.contains("<Repetition>"));
        assert!(xml.contains("<Interval>PT1M</Interval>"));
        assert!(xml.contains("<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>"));
        assert!(xml.contains("<LogonTrigger>"));
        assert!(xml.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(xml.contains("<RunLevel>LeastPrivilege</RunLevel>"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(xml.contains(r"C:\Users\a&amp;b\vp.exe"));
        assert!(!xml.contains(r"a&b\vp.exe"), "生の & が残ってはいけない");
    }

    #[cfg(windows)]
    #[test]
    fn resolve_task_executable_prefers_sibling_vpw() {
        let dir = tempfile::tempdir().unwrap();
        let vp = dir.path().join("vp.exe");
        let vpw = dir.path().join("vpw.exe");
        std::fs::write(&vp, b"").unwrap();
        std::fs::write(&vpw, b"").unwrap();

        assert_eq!(resolve_task_executable(&vp), vpw);
    }

    #[cfg(windows)]
    #[test]
    fn resolve_task_executable_falls_back_to_vp_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let vp = dir.path().join("vp.exe");
        std::fs::write(&vp, b"").unwrap();

        assert_eq!(resolve_task_executable(&vp), vp);
    }

    #[test]
    fn task_xml_needs_vpw_migration_detects_vp_and_skips_vpw() {
        let legacy = r#"<Exec><Command>C:\Users\mito\.cargo\bin\vp.exe</Command></Exec>"#;
        let quoted = r#"<Exec><Command>"C:\Program Files\vp\VP.EXE"</Command></Exec>"#;
        let entity_quoted =
            r#"<Exec><Command>&quot;C:\Program Files\vp\vp.exe&quot;</Command></Exec>"#;
        let migrated = r#"<Exec><Command>C:\Users\mito\.cargo\bin\vpw.exe</Command></Exec>"#;

        assert!(task_xml_needs_vpw_migration(legacy));
        assert!(task_xml_needs_vpw_migration(quoted));
        assert!(task_xml_needs_vpw_migration(entity_quoted));
        assert!(!task_xml_needs_vpw_migration(migrated));
        assert!(!task_xml_needs_vpw_migration("<Task></Task>"));
    }

    #[test]
    fn test_check_pid_file_stale_pid_cleanup() {
        let _lock = PID_FILE_LOCK.lock().unwrap();
        // is_daemon_running() は port でも確認するので、稼働中の daemon を誤検出する。ここでは check_pid_file を使う。
        let dir = daemon_dir();
        let _ = std::fs::create_dir_all(&dir);
        let path = pid_file();

        let backup = std::fs::read_to_string(&path).ok();

        std::fs::write(&path, "2147483647").unwrap();

        let result = check_pid_file();
        assert!(result.is_none(), "存在しないPIDなのに Some が返った");
        assert!(!path.exists(), "古いPIDファイルが削除されていない");

        if let Some(content) = backup {
            let _ = std::fs::create_dir_all(&dir);
            std::fs::write(&path, content).unwrap();
        }
    }

    #[test]
    fn test_check_pid_file_overflow_pid() {
        let _lock = PID_FILE_LOCK.lock().unwrap();
        let dir = daemon_dir();
        let _ = std::fs::create_dir_all(&dir);
        let path = pid_file();

        let backup = std::fs::read_to_string(&path).ok();

        std::fs::write(&path, u32::MAX.to_string()).unwrap();

        let result = check_pid_file();
        assert!(result.is_none(), "オーバーフローPIDが Some を返した");

        if let Some(content) = backup {
            let _ = std::fs::create_dir_all(&dir);
            std::fs::write(&path, content).unwrap();
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }

    #[test]
    fn test_write_and_remove_pid_file() {
        let dir = daemon_dir();
        let path = pid_file();
        assert!(path.starts_with(&dir));
    }

    #[test]
    fn test_stop_daemon_nonexistent_pid() {
        let _lock = PID_FILE_LOCK.lock().unwrap();
        let result = stop_daemon(2147483647);
        assert!(
            result.is_ok(),
            "存在しないPIDへの stop_daemon がエラーを返した: {:?}",
            result
        );
    }

    #[test]
    fn test_stop_daemon_overflow_pid() {
        let overflow_pid = i32::MAX as u32 + 1;
        let result = stop_daemon(overflow_pid);
        assert!(
            result.is_err(),
            "オーバーフローPIDの stop_daemon がエラーを返さなかった"
        );
    }

    // signal を送るのは使い捨ての test process だけ。
    #[test]
    fn graceful_wait_is_bounded_and_returns_early_after_exit() {
        let mut checks = 0;
        assert!(wait_until_stopped(
            std::time::Duration::from_secs(1),
            || {
                checks += 1;
                checks < 2
            }
        ));
        assert_eq!(checks, 2);
        assert!(!wait_until_stopped(
            std::time::Duration::from_millis(10),
            || true
        ));
    }

    #[cfg(unix)]
    #[test]
    fn stop_daemon_waits_for_graceful_exit() {
        use std::process::Command;
        if std::env::var("VP_TEST_GRACEFUL_STOP").as_deref() != Ok("parent") {
            let temp = tempfile::tempdir().unwrap();
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "daemon::process::tests::stop_daemon_waits_for_graceful_exit",
                    "--nocapture",
                ])
                .env("VP_TEST_GRACEFUL_STOP", "parent")
                .env("TMPDIR", temp.path())
                .status()
                .unwrap();
            assert!(status.success(), "isolated graceful-stop regression failed");
            return;
        }
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "daemon::process::tests::graceful_stop_child",
                "--nocapture",
            ])
            .env("VP_TEST_GRACEFUL_STOP", "child")
            .spawn()
            .unwrap();
        let ready = daemon_dir().join("ready");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !ready.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if !ready.exists() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("test child did not install its signal handler");
        }
        stop_daemon(child.id()).unwrap();
        assert!(
            child.wait().unwrap().success(),
            "SIGKILL interrupted graceful cleanup after 500ms"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn graceful_stop_child() {
        if std::env::var("VP_TEST_GRACEFUL_STOP").as_deref() != Ok("child") {
            return;
        }
        let mut signal =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();
        write_pid_file().unwrap();
        std::fs::write(daemon_dir().join("ready"), "ready").unwrap();
        signal.recv().await;
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        remove_pid_file();
    }
}
