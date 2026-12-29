use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Subcommand;

#[cfg(target_os = "macos")]
#[path = "app_launch.rs"]
mod launch;

#[derive(Subcommand)]
pub enum AppCommands {
    /// vp-app GUI を起動 (background spawn、 即 exit)
    Start,
    /// vp-app を停止 (SIGTERM、 idempotent)
    Stop,
    /// Start Menu に shortcut を置いて OS の「アプリ」として登録 (Windows、 idempotent)
    ///
    /// vp-app は Windows で起動するたびに `--target <自分> --if-changed` でこれを呼び、
    /// shortcut を自動で用意・追従させる（消すときは `vp app uninstall`）。
    Install {
        /// shortcut が指す vp-app（省略時は PATH / vp の隣から探す）
        #[arg(long)]
        target: Option<PathBuf>,
        /// 既存の shortcut が既に同じ exe を指していれば何もしない（起動のたびの自動呼び出し用）
        #[arg(long)]
        if_changed: bool,
    },
    /// Start Menu shortcut を除去 (Windows、 idempotent)
    Uninstall,
}

pub fn execute(cmd: AppCommands) -> Result<()> {
    match cmd {
        AppCommands::Start => start(),
        AppCommands::Stop => stop(),
        AppCommands::Install { target, if_changed } => install(target, if_changed),
        AppCommands::Uninstall => uninstall(),
    }
}

fn start() -> Result<()> {
    // cwd の自動登録は、ホームなど意図しないディレクトリも repo にしてしまう。
    let outcome = match crate::daemon_client::notify_daemon_sync() {
        Some(o) => Ok(o),
        None => crate::repos_file::ReposFile::sync(),
    };
    if let Ok(outcome) = outcome {
        for name in &outcome.removed {
            println!("🧹 ghost repo を除去: {name}");
        }
    }

    let bin = find_vp_app_binary().context(
        "vp-app binary not found. \
         Build it first: 'cargo build --release -p vp-app' \
         or install: 'cargo install --path crates/vp-app'",
    )?;

    let log_dir = log_dir_path();
    std::fs::create_dir_all(&log_dir).ok();
    let daemon_log = vp_paths::kdl_log::chronista_log_file("vp-daemon");
    if let Some(parent) = daemon_log.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let stdout_log = log_dir.join("app.stdout.log");

    println!("🚀 Launching vp-app: {}", bin.display());
    println!("   daemon log: {}", daemon_log.display());
    println!("   stdout log: {}", stdout_log.display());

    #[cfg(target_os = "macos")]
    if let Some(mut cmd) = launch::launch_services_command(&bin, &stdout_log, &daemon_log)
        .context("Failed to resolve vp-app bundle")?
    {
        let status = cmd.status().context("Failed to invoke LaunchServices")?;
        anyhow::ensure!(status.success(), "LaunchServices request failed: {status}");
        // open の PID は GUI の PID ではない。受付成功と起動完了を混同しない。
        println!("✅ vp-app launch requested (LaunchServices)");
        println!("   logs: vp logs (or `tail -F {}`)", log_dir.display());
        return Ok(());
    }

    let mut cmd = std::process::Command::new(&bin);
    cmd.env("VP_DAEMON_LOG_FILE", &daemon_log);

    // stdout/stderr を log file に redirect (parent が exit しても child の出力を
    // 失わないため、 file descriptor を OS に渡す)。
    let stdout_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&stdout_log)
        .with_context(|| format!("Failed to open stdout log: {}", stdout_log.display()))?;
    let stderr_file = stdout_file
        .try_clone()
        .context("Failed to clone stdout file for stderr")?;
    cmd.stdout(stdout_file);
    cmd.stderr(stderr_file);

    // 親の終了や console の切断に巻き込まれないよう、子を別 process group に置く。
    // Windows では DETACHED_PROCESS も付けて console から切り離す。
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
    }

    let child = cmd
        .spawn()
        .with_context(|| format!("Failed to spawn vp-app at {}", bin.display()))?;
    let pid = child.id();
    println!("✅ vp-app launched (PID={pid})");
    println!("   logs: vp logs (or `tail -F {}`)", log_dir.display());

    drop(child);
    Ok(())
}

fn stop() -> Result<()> {
    #[cfg(unix)]
    {
        let status = std::process::Command::new("pkill")
            .args(["-f", "vp-app$"])
            .status()
            .context("Failed to invoke pkill")?;
        match status.code() {
            Some(0) => println!("📴 vp-app stopped (SIGTERM sent)"),
            Some(1) => println!("(no vp-app process running)"),
            Some(c) => println!("(pkill exit code {c})"),
            None => println!("(pkill terminated by signal)"),
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        // Windows の taskkill /F は WM_CLOSE による graceful 終了ではなく hard kill。
        let status = std::process::Command::new("taskkill")
            .args(["/F", "/IM", "vp-app.exe"])
            .status()
            .context("Failed to invoke taskkill")?;
        match status.code() {
            Some(0) => println!("📴 vp-app stopped (taskkill /F)"),
            Some(128) => println!("(no vp-app process running)"),
            Some(c) => println!("(taskkill exit code {c})"),
            None => println!("(taskkill terminated by signal)"),
        }
        Ok(())
    }
}

#[cfg(not(windows))]
fn install(_target: Option<PathBuf>, _if_changed: bool) -> Result<()> {
    println!("`vp app install` は Windows 専用です (mac は .app bundle が登録単位)。");
    Ok(())
}

#[cfg(not(windows))]
fn uninstall() -> Result<()> {
    println!("`vp app uninstall` は Windows 専用です。");
    Ok(())
}

#[cfg(windows)]
fn install(target: Option<PathBuf>, if_changed: bool) -> Result<()> {
    let target = match target {
        Some(t) => t,
        None => find_vp_app_binary().context(
            "vp-app binary not found. \
             Build it first: 'cargo build --release -p vp-app' \
             or install: 'cargo install --path crates/vp-app'",
        )?,
    };
    let target = dunce::canonicalize(&target).unwrap_or(target);

    if if_changed && shortcut::current_target().is_some_and(|t| same_path(&t, &target)) {
        return Ok(());
    }
    let lnk = shortcut::install(&target)?;
    println!("📌 Start Menu shortcut を作成しました: {}", lnk.display());
    println!("   target: {}", target.display());
    println!("   AppUserModelID: {}", vp_paths::app_user_model_id());
    println!("   Win キー → \"Vantage Point\" で起動 / タスクバーにピン留めできます。");
    Ok(())
}

/// Windows の path 比較（大文字小文字を区別しない）。shortcut の読み戻し値は
/// 保存時と表記が揺れることがあるため、文字列の完全一致では比べない。
#[cfg(any(windows, test))]
fn same_path(a: &std::path::Path, b: &std::path::Path) -> bool {
    a.as_os_str()
        .to_string_lossy()
        .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
}

#[cfg(windows)]
fn uninstall() -> Result<()> {
    match shortcut::uninstall()? {
        Some(lnk) => println!("🧹 Start Menu shortcut を除去しました: {}", lnk.display()),
        None => println!("(Start Menu shortcut は存在しません)"),
    }
    Ok(())
}

// taskbar のピンと window を同じ app と認識させるには、両者の AUMID を揃える必要がある。
#[cfg(windows)]
mod shortcut {
    use std::path::{Path, PathBuf};

    use anyhow::{Context, Result};
    use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize, IPersistFile,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, PropertiesSystem::IPropertyStore, ShellLink};
    use windows::core::{HSTRING, Interface};

    fn shortcut_path() -> Result<PathBuf> {
        let appdata = std::env::var_os("APPDATA").context("APPDATA env が取得できない")?;
        let name = match vp_paths::vp_profile() {
            Some(p) => format!("Vantage Point ({p}).lnk"),
            None => "Vantage Point.lnk".to_string(),
        };
        Ok(PathBuf::from(appdata)
            .join(r"Microsoft\Windows\Start Menu\Programs")
            .join(name))
    }

    struct ComGuard;

    impl ComGuard {
        fn new() -> Self {
            // 既に別 mode で初期化済み (RPC_E_CHANGED_MODE) でも、 CoCreateInstance は動くので続行する。
            // SAFETY: プロセス開始直後の CLI から呼ぶだけ。
            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
                .ok()
                .ok();
            Self
        }
    }

    impl Drop for ComGuard {
        fn drop(&mut self) {
            // SAFETY: new() の CoInitializeEx と 1 対 1 で対応する。
            unsafe { CoUninitialize() };
        }
    }

    pub fn install(target: &Path) -> Result<PathBuf> {
        let lnk = shortcut_path()?;
        if let Some(dir) = lnk.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("Start Menu dir の作成に失敗: {}", dir.display()))?;
        }

        let _com = ComGuard::new();
        let target_h = HSTRING::from(target.as_os_str());

        // SAFETY: 以下は全て「有効な COM object に、 有効な wide string を渡す」だけの呼び出し。
        // 各呼び出しの失敗は HRESULT で返るので ? で伝播する。
        unsafe {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
                .context("ShellLink の生成に失敗")?;
            link.SetPath(&target_h).context("SetPath に失敗")?;
            link.SetDescription(&HSTRING::from(
                "Vantage Point — AI native development environment",
            ))
            .context("SetDescription に失敗")?;
            link.SetIconLocation(&target_h, 0)
                .context("SetIconLocation に失敗")?;
            if let Some(dir) = target.parent() {
                link.SetWorkingDirectory(&HSTRING::from(dir.as_os_str()))
                    .context("SetWorkingDirectory に失敗")?;
            }

            let store: IPropertyStore = link.cast().context("IPropertyStore の取得に失敗")?;
            let aumid = PROPVARIANT::from(vp_paths::app_user_model_id());
            store
                .SetValue(&PKEY_AppUserModel_ID, &aumid)
                .context("AppUserModelID の設定に失敗")?;
            store.Commit().context("IPropertyStore の Commit に失敗")?;

            let persist: IPersistFile = link.cast().context("IPersistFile の取得に失敗")?;
            persist
                .Save(&HSTRING::from(lnk.as_os_str()), true)
                .with_context(|| format!("shortcut の保存に失敗: {}", lnk.display()))?;
        }

        Ok(lnk)
    }

    pub fn uninstall() -> Result<Option<PathBuf>> {
        let lnk = shortcut_path()?;
        if !lnk.is_file() {
            return Ok(None);
        }
        std::fs::remove_file(&lnk)
            .with_context(|| format!("shortcut の削除に失敗: {}", lnk.display()))?;
        Ok(Some(lnk))
    }

    pub fn current_target() -> Option<PathBuf> {
        let lnk = shortcut_path().ok()?;
        if !lnk.is_file() {
            return None;
        }
        read_target(&lnk).ok()
    }

    pub fn read_target(lnk: &Path) -> Result<PathBuf> {
        use windows::Win32::System::Com::STGM_READ;
        use windows::Win32::UI::Shell::SLGP_RAWPATH;

        let _com = ComGuard::new();
        // SAFETY: 保存済み .lnk を読み、 target path を固定長 buffer に受ける。
        unsafe {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            let persist: IPersistFile = link.cast()?;
            persist.Load(&HSTRING::from(lnk.as_os_str()), STGM_READ)?;
            // winget の package dir 配下は MAX_PATH を超えうるので余裕を持たせる。
            let mut buf = [0u16; 1024];
            link.GetPath(&mut buf, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)?;
            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            Ok(PathBuf::from(String::from_utf16_lossy(&buf[..end])))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn shortcut_roundtrip() {
            let target = std::env::current_exe().expect("current_exe");
            let lnk = install(&target).expect("install");
            assert!(
                lnk.is_file(),
                "shortcut が作られていない: {}",
                lnk.display()
            );

            let read = read_target(&lnk).expect("read_target");
            assert_eq!(
                read.file_name(),
                target.file_name(),
                "shortcut の target が一致しない"
            );

            assert!(uninstall().expect("uninstall").is_some());
            assert!(!lnk.is_file(), "shortcut が消えていない");
            assert!(uninstall().expect("uninstall 2").is_none());
        }
    }
}

fn find_vp_app_binary() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("VP_APP_BIN") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    for name in binary_candidates("vp-app") {
        if let Some(p) = find_in_path(&name) {
            return Some(p);
        }
        // macOS の current_exe は symlink のパスを返しうるため、実体に解決してから隣の app を探す。
        if let Ok(self_exe) = std::env::current_exe() {
            let resolved = dunce::canonicalize(&self_exe).unwrap_or(self_exe);
            if let Some(dir) = resolved.parent() {
                let candidate = dir.join(&name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

fn binary_candidates(name: &str) -> Vec<String> {
    #[cfg(windows)]
    {
        vec![format!("{name}.exe"), name.to_string()]
    }
    #[cfg(unix)]
    {
        vec![name.to_string()]
    }
}

// version manager の shim には icon resource が無いため、shortcut は実体の exe を指す。
fn find_in_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var)
        .filter(|d| !is_shim_dir(d))
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

fn is_shim_dir(dir: &std::path::Path) -> bool {
    dir.file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case("shims"))
}

fn log_dir_path() -> PathBuf {
    crate::config::vp_log_dir()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn same_path_ignores_case() {
        assert!(same_path(
            Path::new(r"C:\Users\x\AppData\Local\vp-app.exe"),
            Path::new(r"c:\users\x\appdata\local\VP-APP.EXE"),
        ));
        assert!(!same_path(
            Path::new(r"C:\a\vp-app.exe"),
            Path::new(r"C:\b\vp-app.exe"),
        ));
    }
}
