use anyhow::Result;
use clap::Subcommand;

use crate::daemon::process;

/// daemon サブコマンド
///
/// サブコマンド省略時は `start` として扱う（後方互換: `vp daemon --port 32000`）
#[derive(Subcommand)]
pub enum DaemonCommands {
    /// daemon を起動（foreground blocking、 backgrounding は呼出側で `&` / nohup）
    Start {
        /// 待ち受けポート番号
        #[arg(short, long, default_value_t = crate::cli::daemon_port())]
        port: u16,
    },
    /// daemon を停止 (idempotent)
    Stop,
    /// daemon を再起動（ownership-agnostic: 実 port holder を停止 → LaunchAgent 優先で起動）
    Restart {
        /// 稼働中の場合のみ再起動する（不在なら何もせず正常終了。brew cask postflight 用）
        #[arg(long)]
        if_running: bool,
    },
    /// daemon の状態確認
    Status,
    /// VP-154 PR-2.5: daemon-repo channel 経由で Process snapshot / lifecycle を観察
    ///
    /// `vp daemon processes` で list (= snapshot 1 回出力)、 `--watch` で subscribe stream
    /// に切り替えて register/unregister/disconnect を realtime に表示する。 dogfood debug 用。
    Processes {
        /// snapshot のみ表示せず、 lifecycle event を realtime stream する
        #[arg(long)]
        watch: bool,
    },
    /// chronista-hub registry に居る daemon 一覧を取得（federation discovery）
    ///
    /// hub addr（env `CHRONISTA_HUB_ADDR` or config.kdl `hub-addr`）を設定した状態で
    /// `vp daemon start` していると、daemon が起動時に自身を hub に register する。本コマンドは
    /// daemon 経由で hub の `nodes.Discover` を叩き、同 hub に register した他 daemon を
    /// 列挙する。env / config とも未設定なら federation 無効。
    Discover,
    /// L1 lifecycle: daemon を LaunchAgent として常駐化（macOS、login always-on + crash 自動再起動）
    ///
    /// `~/Library/LaunchAgents/club.chronista.vantage-point.daemon.plist` を配置し launchctl で
    /// 起動する。`RunAtLoad`（login 時自動起動）+ `KeepAlive`（crash 時自動再起動）。idempotent。
    Install,
    /// L1 lifecycle: LaunchAgent 常駐を解除（plist 削除 + launchctl unload、idempotent）
    Uninstall,
}

pub fn execute(cmd: DaemonCommands) -> Result<()> {
    match cmd {
        DaemonCommands::Start { port } => start(port),
        DaemonCommands::Stop => stop(),
        DaemonCommands::Restart { if_running } => restart(if_running),
        DaemonCommands::Status => status(),
        DaemonCommands::Processes { watch } => processes(watch),
        DaemonCommands::Discover => discover(),
        DaemonCommands::Install => install(),
        DaemonCommands::Uninstall => uninstall(),
    }
}

fn start(port: u16) -> Result<()> {
    // LaunchAgent の再起動と手動起動が重なると、DB lock・port bind 失敗の再起動ループになる。
    if let Some(pid) = process::is_daemon_running() {
        println!("👑 daemon は既に稼働中 (PID: {pid})。二重起動を避けて終了します。");
        return Ok(());
    }
    // 上の確認は起動完了済みの個体しか見えない。同時に起きた 2 体はここで片方が退く。
    // 停止途中の旧個体がロックを手放すまでは待つ（restart の後継が退いてしまわないように）。
    let lock_path = process::instance_lock_file();
    let _instance_lock =
        match process::acquire_instance_lock_waiting(&lock_path, process::DAEMON_STOP_TIMEOUT) {
            process::InstanceLock::Acquired(file) => Some(file),
            process::InstanceLock::HeldByOther => {
                tracing::info!(
                    "別の daemon が起動中（{} を保持）— 二重起動を避けて終了します",
                    lock_path.display()
                );
                println!("👑 別の daemon が起動中です。二重起動を避けて終了します。");
                return Ok(());
            }
            process::InstanceLock::Unavailable(e) => {
                tracing::warn!(
                    "単一起動ロックを取れません（{}）— ロック無しで起動を続けます: {e}",
                    lock_path.display()
                );
                None
            }
        };
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(crate::repo::run_daemon(port))
}

fn stop() -> Result<()> {
    match process::is_daemon_running() {
        Some(pid) => {
            process::stop_daemon(pid)?;
            println!("👑 daemon stopped (PID: {})", pid);
        }
        None => {
            println!("daemon is not running");
        }
    }
    Ok(())
}

const RESTART_HEALTH_TIMEOUT_SECS: u64 = 15;

// pidfile と実際の port holder が食い違いうるため、health 応答で停止対象を特定する。
fn fetch_health(port: u16) -> Option<crate::cli::HealthResponse> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(2))
        .build()
        .ok()?;
    client
        .get(format!("http://[::1]:{port}/api/health"))
        .send()
        .ok()?
        .json()
        .ok()
}

enum StopTransition {
    Respawned(crate::cli::HealthResponse),
    Stopped,
}

// KeepAlive が即座に後継を起こすと port は空かないため、PID の変化も停止完了とみなす。
fn wait_stop_transition(port: u16, old_pid: u32) -> Result<StopTransition> {
    let deadline =
        std::time::Instant::now() + std::time::Duration::from_secs(RESTART_HEALTH_TIMEOUT_SECS);
    loop {
        match fetch_health(port) {
            None => return Ok(StopTransition::Stopped),
            Some(health) if health.pid != old_pid => {
                return Ok(StopTransition::Respawned(health));
            }
            Some(_) => {
                if std::time::Instant::now() >= deadline {
                    anyhow::bail!(
                        "daemon (PID {old_pid}) が {RESTART_HEALTH_TIMEOUT_SECS}s 以内に停止しませんでした (port {port}、`vp daemon status` で確認してください)"
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(300));
            }
        }
    }
}

fn wait_health(port: u16) -> Result<crate::cli::HealthResponse> {
    let deadline =
        std::time::Instant::now() + std::time::Duration::from_secs(RESTART_HEALTH_TIMEOUT_SECS);
    while std::time::Instant::now() < deadline {
        if let Some(health) = fetch_health(port) {
            return Ok(health);
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    anyhow::bail!("daemon が {RESTART_HEALTH_TIMEOUT_SECS}s 以内に応答しませんでした (port {port})")
}

// kickstart の -k は生存中の job まで止めるため付けない。
#[cfg(target_os = "macos")]
fn try_kickstart_launch_agent() -> bool {
    // LaunchAgent の label は profile 非分離なので、dev から kickstart すると release 個体が起きてしまう。
    if vp_paths::vp_profile().is_some() {
        return false;
    }
    let uid = unsafe { libc::getuid() };
    let target = format!("gui/{uid}/{}", process::LAUNCH_AGENT_LABEL);
    let loaded = std::process::Command::new("launchctl")
        .args(["print", &target])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !loaded {
        return false;
    }
    std::process::Command::new("launchctl")
        .args(["kickstart", &target])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

// Task Scheduler 外で起動すると、task が実際の port holder を管理できなくなる。
#[cfg(windows)]
fn try_kickstart_launch_agent() -> bool {
    let task = process::scheduled_task_name();
    let registered = std::process::Command::new("schtasks")
        .args(["/query", "/tn", &task])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !registered {
        return false;
    }
    if let Ok(exe) = std::env::current_exe() {
        process::migrate_scheduled_task_to_vpw_if_needed(&exe, crate::cli::daemon_port());
    }
    // 停止直後は task が Running のまま残り、IgnoreNew で /run が無視されるため先に /end する。
    let _ = std::process::Command::new("schtasks")
        .args(["/end", "/tn", &task])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    std::process::Command::new("schtasks")
        .args(["/run", "/tn", &task])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(not(any(target_os = "macos", windows)))]
fn try_kickstart_launch_agent() -> bool {
    false
}

// LaunchAgent は profile 非分離なので、dev から修復すると release の plist を上書きしてしまう。
#[cfg(target_os = "macos")]
fn repair_launch_agent(port: u16) -> bool {
    if vp_paths::vp_profile().is_some() {
        return false;
    }
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    match process::install_launch_agent(&exe, port) {
        Ok(plist) => {
            println!("🔧 LaunchAgent を焼き直しました: {}", plist.display());
            true
        }
        Err(e) => {
            eprintln!("⚠️ LaunchAgent 焼き直し失敗: {e}");
            false
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn repair_launch_agent(_port: u16) -> bool {
    false
}

// detached 個体は launchd の管理外なので、kickstart が実際の port holder に届かなくなる。
fn rescue_detached_spawn(port: u16) -> Result<crate::cli::HealthResponse> {
    eprintln!(
        "⚠️ 最終救済: detached spawn で起動します（launchd 所有ではないため、恒久化は `vp daemon install` の再実行を推奨）"
    );
    process::ensure_daemon_running(port)?;
    wait_health(port)
}

pub(crate) fn restart(if_running: bool) -> Result<()> {
    let port = crate::cli::daemon_port();

    let holder = fetch_health(port);
    if holder.is_none() && if_running {
        println!("daemon は稼働していません（--if-running 指定のため何もしません）");
        return Ok(());
    }

    if let Some(health) = &holder {
        let old_pid = health.pid;
        println!(
            "⏹ daemon を停止中 (PID: {}, version: {})...",
            old_pid, health.version
        );
        process::stop_daemon(old_pid)?;
        // KeepAlive の即時 respawn と競合しないよう、port 解放ではなく旧 PID の消滅か交代を待つ。
        if let StopTransition::Respawned(new_health) = wait_stop_transition(port, old_pid)? {
            println!(
                "👑 daemon restarted by LaunchAgent (PID: {}, version: {}, port: {})",
                new_health.pid, new_health.version, port
            );
            return Ok(());
        }
    }

    let kicked = try_kickstart_launch_agent();
    if kicked {
        println!("🚀 LaunchAgent kickstart で起動中...");
    } else {
        println!("🚀 daemon を起動中 (detached spawn)...");
        process::ensure_daemon_running(port)?;
    }

    // 古い ProgramArguments で起動に失敗する場合は、detached spawn の前に plist を修復する。
    let health = match wait_health(port) {
        Ok(health) => health,
        Err(_) if kicked => {
            eprintln!(
                "⚠️ LaunchAgent kickstart 後も up せず — plist を現 binary で焼き直して再試行します（plist 陳腐化の疑い）"
            );
            if repair_launch_agent(port) {
                match wait_health(port) {
                    Ok(health) => health,
                    Err(_) => rescue_detached_spawn(port)?,
                }
            } else {
                rescue_detached_spawn(port)?
            }
        }
        Err(e) => return Err(e),
    };
    println!(
        "👑 daemon restarted (PID: {}, version: {}, port: {})",
        health.pid, health.version, port
    );
    Ok(())
}

#[cfg(target_os = "macos")]
fn install() -> Result<()> {
    let exe = std::env::current_exe()?;
    let plist = process::install_launch_agent(&exe, crate::cli::daemon_port())?;
    println!("👑 LaunchAgent を install しました: {}", plist.display());
    println!("   login 時に自動起動 + crash 時に自動再起動します（vp daemon uninstall で解除）。");
    // KeepAlive=true 常駐中は SIGTERM を送っても launchd が即再起動するので、
    // `vp daemon stop` は一時停止にしかならない（恒久停止は uninstall）。
    println!("   注: 常駐中の `vp daemon stop` は一時的な再起動のみ。恒久停止は uninstall。");
    Ok(())
}

#[cfg(windows)]
fn install() -> Result<()> {
    let exe = std::env::current_exe()?;
    let task = process::install_scheduled_task(&exe, crate::cli::daemon_port())?;
    println!("👑 Task Scheduler task を install しました: {task}");
    println!(
        "   ログオン時に自動起動 + crash 時に自動再起動します（vp daemon uninstall で解除）。"
    );

    // 即時有効化: 既存 daemon が無ければ今すぐ task を走らせる。
    // 稼働中なら二重起動（port bind 衝突 → RestartOnFailure loop）を避けて skip。
    if process::is_daemon_running().is_none() {
        let ran = std::process::Command::new("schtasks")
            .args(["/run", "/tn", &task])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if ran {
            println!("   今すぐ起動しました（schtasks /run）。");
        } else {
            println!(
                "   注: 次回ログオンから自動起動します（今すぐは再ログオン or `schtasks /run /tn {task}`）。"
            );
        }
    } else {
        println!(
            "   注: 既に daemon 稼働中。常駐は次回ログオンから。恒久停止は `vp daemon uninstall`。"
        );
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", windows)))]
fn install() -> Result<()> {
    anyhow::bail!(
        "常駐化は macOS(LaunchAgent) / Windows(Task Scheduler) のみ対応です（Linux は systemd user unit 予定）"
    )
}

#[cfg(target_os = "macos")]
fn uninstall() -> Result<()> {
    process::uninstall_launch_agent()?;
    println!("👑 LaunchAgent を uninstall しました（plist 削除 + launchctl unload）。");
    Ok(())
}

#[cfg(windows)]
fn uninstall() -> Result<()> {
    let task = process::uninstall_scheduled_task()?;
    println!("👑 Task Scheduler task を uninstall しました（schtasks /delete）: {task}");
    Ok(())
}

#[cfg(not(any(target_os = "macos", windows)))]
fn uninstall() -> Result<()> {
    anyhow::bail!("常駐化は macOS / Windows のみ対応です")
}

fn processes(watch: bool) -> Result<()> {
    use crate::daemon::client::DaemonClient;
    use crate::daemon::protocol::ProcessLifecycleEvent;

    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async move {
        let client = DaemonClient::connect(crate::cli::daemon_port(), 3)
            .await
            .map_err(|e| {
                anyhow::anyhow!("daemon 接続失敗: {} (= `vp daemon start` で起動済か?)", e)
            })?;

        let snapshot = client.daemon_processes_list().await?;
        println!(
            "📋 Daemon 配下 Process snapshot ({} entries)",
            snapshot.len()
        );
        if snapshot.is_empty() {
            println!("  (= まだ repo register なし)");
        } else {
            for p in &snapshot {
                println!(
                    "  • {} (port={}, pid={}, path={})",
                    p.repo_name, p.port, p.pid, p.repo_path
                );
            }
        }

        if !watch {
            return Ok::<(), anyhow::Error>(());
        }

        println!("\n👁️  --watch: lifecycle event を Ctrl-C まで stream します");
        let ch = client.daemon_processes_subscribe().await?;
        loop {
            match DaemonClient::daemon_processes_recv_event(ch).await {
                Ok(ProcessLifecycleEvent::Add {
                    repo_path,
                    repo_name,
                    port,
                    pid,
                }) => {
                    println!(
                        "➕ Add: {} (port={}, pid={}, path={})",
                        repo_name, port, pid, repo_path
                    );
                }
                Ok(ProcessLifecycleEvent::Remove { repo_path }) => {
                    println!("➖ Remove: {}", repo_path);
                }
                Ok(ProcessLifecycleEvent::ReposChanged) => {
                    println!(
                        "🔃 ReposChanged: 登録 repo 一覧（並び順 / 名前 / enabled）が更新された"
                    );
                }
                Err(e) => {
                    eprintln!("⚠️  stream 終了: {}", e);
                    break;
                }
            }
        }
        Ok(())
    })
}

fn discover() -> Result<()> {
    use crate::daemon::client::DaemonControlClient;

    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async move {
        let client = DaemonControlClient::connect(crate::cli::daemon_port(), 3)
            .await
            .map_err(|e| {
                anyhow::anyhow!("daemon 接続失敗: {} (= `vp daemon start` で起動済か?)", e)
            })?;

        let nodes = client.hub_discover().await?;
        if nodes.is_empty() {
            println!("🌐 hub registry に daemon なし (hub 未到達 or 登録ゼロ)");
        } else {
            println!("🌐 hub registry の daemon ({} 件):", nodes.len());
            for w in &nodes {
                let handle = w.get("handle").and_then(|v| v.as_str()).unwrap_or("?");
                let name = w.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let at = w
                    .get("registered_at")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let dot = if w
                    .get("connected")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
                    "🟢"
                } else {
                    "⚪"
                };
                println!("  {} {} ({}) registered_at={}", dot, handle, name, at);
            }
        }
        Ok::<(), anyhow::Error>(())
    })
}

fn status() -> Result<()> {
    match process::is_daemon_running() {
        Some(pid) => {
            println!("👑 daemon is running (PID: {})", pid);
            if let Ok(resp) = reqwest::blocking::get(format!(
                "http://[::1]:{}/api/health",
                crate::cli::daemon_port()
            )) && let Ok(json) = resp.json::<serde_json::Value>()
            {
                println!(
                    "  Version: {}",
                    json.get("version").and_then(|v| v.as_str()).unwrap_or("?")
                );
                println!("  Port: {}", crate::cli::daemon_port());
                if let Some(hub) = json.get("hub").and_then(|v| v.as_str()) {
                    println!("  Hub: {}", hub);
                }
                match super::remote::from_health(&json) {
                    Some(info) => super::remote::print_info(&info),
                    None => println!("  Remote QUIC: 停止中"),
                }
            }
            if let Some(processes) = crate::daemon_client::list_processes_blocking() {
                println!("  Processes: {}", processes.len());
                for p in &processes {
                    let name = p.get("repo_name").and_then(|v| v.as_str()).unwrap_or("?");
                    let path = p.get("repo_path").and_then(|v| v.as_str()).unwrap_or("?");
                    println!("    - {} ({})", name, path);
                }
            }
        }
        None => {
            println!("daemon is not running");
            std::process::exit(1);
        }
    }
    Ok(())
}
