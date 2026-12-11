//! Binary resolution and child process lifecycle management for standalone `creo-inspector`.
// Action: mem_1ChuzTYbfUkYgpFjnJj8Re

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
#[cfg(unix)]
use std::time::Duration;

pub const CREO_INSPECTOR_BIN_ENV: &str = "VP_CREO_INSPECTOR_BIN";
#[cfg(windows)]
pub const CREO_INSPECTOR_BIN_NAME: &str = "creo-inspector.exe";
#[cfg(not(windows))]
pub const CREO_INSPECTOR_BIN_NAME: &str = "creo-inspector";

pub const CREO_INSPECTOR_NOT_FOUND_ERR: &str = "creo-inspector が見つかりません（~/.local/bin/creo-inspector に配置するか VP_CREO_INSPECTOR_BIN を設定してください）";

#[cfg(unix)]
const SIGTERM_POLL_STEP: Duration = Duration::from_millis(15);
#[cfg(unix)]
const SIGTERM_POLL_ATTEMPTS: usize = 10;

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Resolve the `creo-inspector` binary in priority order:
/// 1. Non-empty `VP_CREO_INSPECTOR_BIN` env override (if executable file exists)
/// 2. Sibling binary next to `current_exe`
/// 3. Directories in `search_path` (from `vp_paths::spawn_env::augmented_spawn_path()`)
#[must_use]
pub(crate) fn resolve_creo_inspector_binary(
    env_override: Option<&str>,
    current_exe: Option<&Path>,
    search_path: &str,
) -> Option<PathBuf> {
    if let Some(raw) = env_override.map(str::trim).filter(|s| !s.is_empty()) {
        let candidate = PathBuf::from(raw);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }

    if let Some(dir) = current_exe
        .and_then(Path::parent)
        .filter(|d| !d.as_os_str().is_empty())
    {
        let candidate = dir.join(CREO_INSPECTOR_BIN_NAME);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }

    for dir in std::env::split_paths(search_path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(CREO_INSPECTOR_BIN_NAME);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }

    None
}

fn locate_creo_inspector_binary(search_path: &str) -> Option<PathBuf> {
    let env_override = std::env::var(CREO_INSPECTOR_BIN_ENV).ok();
    let current_exe = std::env::current_exe().ok();
    resolve_creo_inspector_binary(env_override.as_deref(), current_exe.as_deref(), search_path)
}

/// Manages a single child `creo-inspector` process launched by `VpShell`.
#[derive(Debug, Default)]
pub(crate) struct InspectorProcessManager {
    child: Option<Child>,
}

impl InspectorProcessManager {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self { child: None }
    }

    #[must_use]
    pub(crate) fn has_managed_child(&self) -> bool {
        self.child.is_some()
    }

    #[cfg(all(test, unix))]
    fn child_pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    fn is_running_or_clear(&mut self) -> bool {
        let Some(child) = self.child.as_mut() else {
            return false;
        };
        match child.try_wait() {
            Ok(None) => true,
            Ok(Some(_)) | Err(_) => {
                self.child = None;
                false
            }
        }
    }

    pub(crate) fn ensure_running(&mut self, daemon_port: u16) -> Result<(), String> {
        if self.is_running_or_clear() {
            return Ok(());
        }
        let augmented_path = vp_paths::spawn_env::augmented_spawn_path();
        let bin_path = locate_creo_inspector_binary(&augmented_path);
        self.ensure_running_with_binary_and_path(bin_path, daemon_port, &augmented_path)
    }

    #[cfg(test)]
    pub(crate) fn ensure_running_with_binary(
        &mut self,
        bin_path: Option<PathBuf>,
        daemon_port: u16,
    ) -> Result<(), String> {
        let augmented_path = vp_paths::spawn_env::augmented_spawn_path();
        self.ensure_running_with_binary_and_path(bin_path, daemon_port, &augmented_path)
    }

    fn ensure_running_with_binary_and_path(
        &mut self,
        bin_path: Option<PathBuf>,
        daemon_port: u16,
        augmented_path: &str,
    ) -> Result<(), String> {
        if self.is_running_or_clear() {
            return Ok(());
        }
        let bin_path = bin_path.ok_or_else(|| CREO_INSPECTOR_NOT_FOUND_ERR.to_string())?;
        let mut cmd = Command::new(&bin_path);
        cmd.args(["--port", &daemon_port.to_string()])
            .env("PATH", augmented_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let child = cmd.spawn().map_err(|err| {
            format!(
                "creo-inspector の起動に失敗しました ({}): {err}",
                bin_path.display()
            )
        })?;
        self.child = Some(child);
        Ok(())
    }

    pub(crate) fn stop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {}
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        }

        #[cfg(unix)]
        {
            if let Ok(pid) = libc::pid_t::try_from(child.id())
                && pid > 0
            {
                // SAFETY: `try_wait()` returned `Ok(None)` above, so the child has not been
                // reaped yet and its PID cannot have been recycled; `pid > 0` guards against
                // signaling a process group (`0`) or all processes (`-1`).
                unsafe {
                    libc::kill(pid, libc::SIGTERM);
                }
            }
            for _ in 0..SIGTERM_POLL_ATTEMPTS {
                std::thread::sleep(SIGTERM_POLL_STEP);
                match child.try_wait() {
                    Ok(Some(_)) => return,
                    Ok(None) => {}
                    Err(_) => break,
                }
            }
        }

        let _ = child.kill();
        let _ = child.wait();
    }

    pub(crate) fn poll_unexpected_exit(&mut self) -> bool {
        let Some(child) = self.child.as_mut() else {
            return false;
        };
        match child.try_wait() {
            Ok(None) => false,
            Ok(Some(_)) | Err(_) => {
                self.child = None;
                true
            }
        }
    }
}

impl Drop for InspectorProcessManager {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn create_file(path: &Path, content: &[u8], executable: bool) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(path, content).expect("write test file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if executable { 0o755 } else { 0o644 };
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod test file");
        }
        #[cfg(not(unix))]
        let _ = executable;
    }

    fn join_paths(dirs: &[&Path]) -> String {
        std::env::join_paths(dirs)
            .expect("join_paths")
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn resolve_prefers_env_override_over_sibling_and_path() {
        let dir = TempDir::new().expect("tempdir");
        let env_bin = dir.path().join("custom/creo-inspector-custom");
        let sibling_dir = dir.path().join("app");
        let sibling_bin = sibling_dir.join(CREO_INSPECTOR_BIN_NAME);
        let path_dir = dir.path().join("path-bin");
        let path_bin = path_dir.join(CREO_INSPECTOR_BIN_NAME);

        create_file(&env_bin, b"#!/bin/sh\n", true);
        create_file(&sibling_bin, b"#!/bin/sh\n", true);
        create_file(&path_bin, b"#!/bin/sh\n", true);

        let fake_exe = sibling_dir.join("vp-app");
        let search_path = join_paths(&[path_dir.as_path()]);
        let resolved = resolve_creo_inspector_binary(
            Some(env_bin.to_str().expect("utf8")),
            Some(&fake_exe),
            &search_path,
        );
        assert_eq!(resolved, Some(env_bin));
    }

    #[test]
    fn resolve_falls_back_to_sibling_when_env_missing_or_empty() {
        let dir = TempDir::new().expect("tempdir");
        let sibling_dir = dir.path().join("app");
        let sibling_bin = sibling_dir.join(CREO_INSPECTOR_BIN_NAME);
        let path_dir = dir.path().join("path-bin");
        let path_bin = path_dir.join(CREO_INSPECTOR_BIN_NAME);

        create_file(&sibling_bin, b"#!/bin/sh\n", true);
        create_file(&path_bin, b"#!/bin/sh\n", true);

        let fake_exe = sibling_dir.join("vp-app");
        let search_path = join_paths(&[path_dir.as_path()]);
        let nonexistent = dir.path().join("does-not-exist");

        for env_val in [None, Some(""), Some("   "), nonexistent.to_str()] {
            let resolved = resolve_creo_inspector_binary(env_val, Some(&fake_exe), &search_path);
            assert_eq!(resolved, Some(sibling_bin.clone()));
        }
    }

    #[test]
    fn resolve_falls_back_to_search_path_in_order_and_skips_empty_entries() {
        let dir = TempDir::new().expect("tempdir");
        let first_dir = dir.path().join("first");
        let second_dir = dir.path().join("second");
        let third_dir = dir.path().join("third");
        fs::create_dir_all(&first_dir).expect("mkdir first");
        let second_bin = second_dir.join(CREO_INSPECTOR_BIN_NAME);
        let third_bin = third_dir.join(CREO_INSPECTOR_BIN_NAME);
        create_file(&second_bin, b"#!/bin/sh\n", true);
        create_file(&third_bin, b"#!/bin/sh\n", true);

        let sep = if cfg!(windows) { ';' } else { ':' };
        let search_path = format!(
            "{sep}{}{sep}{sep}{}{sep}{}",
            first_dir.display(),
            second_dir.display(),
            third_dir.display()
        );
        let fake_exe = dir.path().join("no-sibling/vp-app");
        let resolved = resolve_creo_inspector_binary(None, Some(&fake_exe), &search_path);
        assert_eq!(resolved, Some(second_bin));
    }

    #[test]
    fn resolve_skips_directories_and_returns_none_when_absent() {
        let dir = TempDir::new().expect("tempdir");
        let env_dir_as_bin = dir.path().join("env-dir");
        fs::create_dir_all(&env_dir_as_bin).expect("mkdir env_dir");

        let sibling_dir = dir.path().join("app");
        fs::create_dir_all(sibling_dir.join(CREO_INSPECTOR_BIN_NAME)).expect("mkdir sibling bin");

        let path_dir = dir.path().join("path-bin");
        fs::create_dir_all(path_dir.join(CREO_INSPECTOR_BIN_NAME)).expect("mkdir path bin");

        let fake_exe = sibling_dir.join("vp-app");
        let search_path = join_paths(&[path_dir.as_path()]);
        let resolved =
            resolve_creo_inspector_binary(env_dir_as_bin.to_str(), Some(&fake_exe), &search_path);
        assert_eq!(resolved, None);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_skips_non_executable_files_and_follows_executable_symlinks() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().expect("tempdir");
        let non_exec_env = dir.path().join("non-exec-env");
        create_file(&non_exec_env, b"#!/bin/sh\n", false);

        let sibling_dir = dir.path().join("app");
        let non_exec_sibling = sibling_dir.join(CREO_INSPECTOR_BIN_NAME);
        create_file(&non_exec_sibling, b"#!/bin/sh\n", false);

        let path1 = dir.path().join("path1");
        let non_exec_path1 = path1.join(CREO_INSPECTOR_BIN_NAME);
        create_file(&non_exec_path1, b"#!/bin/sh\n", false);

        let real_bin = dir.path().join("real/creo-inspector-real");
        create_file(&real_bin, b"#!/bin/sh\n", true);

        let path2 = dir.path().join("path2");
        fs::create_dir_all(&path2).expect("mkdir path2");
        let symlink_bin = path2.join(CREO_INSPECTOR_BIN_NAME);
        symlink(&real_bin, &symlink_bin).expect("create symlink");

        let fake_exe = sibling_dir.join("vp-app");
        let search_path = join_paths(&[path1.as_path(), path2.as_path()]);
        let resolved =
            resolve_creo_inspector_binary(non_exec_env.to_str(), Some(&fake_exe), &search_path);
        assert_eq!(resolved, Some(symlink_bin));
    }

    #[test]
    fn ensure_running_returns_japanese_error_when_binary_not_found() {
        let mut mgr = InspectorProcessManager::new();
        let err = mgr
            .ensure_running_with_binary(None, 32000)
            .expect_err("missing binary must return error");
        assert_eq!(err, CREO_INSPECTOR_NOT_FOUND_ERR);
        assert!(!mgr.has_managed_child());
    }

    #[test]
    fn poll_unexpected_exit_is_false_without_managed_child() {
        let mut mgr = InspectorProcessManager::new();
        assert!(!mgr.poll_unexpected_exit());
    }

    #[cfg(unix)]
    fn is_process_alive(pid: u32) -> bool {
        let Ok(pid_t) = libc::pid_t::try_from(pid) else {
            return false;
        };
        // SAFETY: signal 0 performs existence check without delivering any signal.
        let rc = unsafe { libc::kill(pid_t, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }

    #[cfg(unix)]
    #[test]
    fn ensure_running_passes_port_prevents_double_launch_and_stop_reaps_child() {
        let dir = TempDir::new().expect("tempdir");
        let args_file = dir.path().join("args.txt");
        let script = dir.path().join("dummy-inspector.sh");
        create_file(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s' \"$*\" > \"{}\"\nexec sleep 30\n",
                args_file.display()
            )
            .as_bytes(),
            true,
        );

        let mut mgr = InspectorProcessManager::new();
        mgr.ensure_running_with_binary(Some(script.clone()), 32100)
            .expect("first launch succeeds");
        let first_pid = mgr.child_pid().expect("child pid present");
        assert!(mgr.has_managed_child());
        assert!(!mgr.poll_unexpected_exit());

        // Second call while child is alive must not spawn a duplicate process.
        mgr.ensure_running_with_binary(Some(script), 32100)
            .expect("second call is no-op");
        assert_eq!(mgr.child_pid(), Some(first_pid));

        // Wait briefly for the shell script to flush its args file before exec sleep.
        let mut recorded_args = String::new();
        for _ in 0..40 {
            if let Ok(content) = fs::read_to_string(&args_file)
                && !content.is_empty()
            {
                recorded_args = content;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(recorded_args, "--port 32100");

        mgr.stop();
        assert!(!mgr.has_managed_child());
        assert!(
            !is_process_alive(first_pid),
            "stopped child process {first_pid} must be reaped and gone"
        );
    }

    #[cfg(unix)]
    #[test]
    fn poll_unexpected_exit_detects_natural_exit_once_and_allows_relaunch() {
        let dir = TempDir::new().expect("tempdir");
        let short_script = dir.path().join("exit-soon.sh");
        create_file(&short_script, b"#!/bin/sh\nexit 0\n", true);

        let long_script = dir.path().join("stay-alive.sh");
        create_file(&long_script, b"#!/bin/sh\nexec sleep 30\n", true);

        let mut mgr = InspectorProcessManager::new();
        mgr.ensure_running_with_binary(Some(short_script), 32000)
            .expect("short-lived child launches");

        let mut detected = false;
        for _ in 0..80 {
            if mgr.poll_unexpected_exit() {
                detected = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(detected, "poll_unexpected_exit must detect child exit");
        assert!(!mgr.has_managed_child());
        assert!(
            !mgr.poll_unexpected_exit(),
            "poll_unexpected_exit must only fire once per exit"
        );

        // Relaunch after natural exit succeeds cleanly.
        mgr.ensure_running_with_binary(Some(long_script), 32000)
            .expect("relaunch after exit succeeds");
        assert!(mgr.has_managed_child());
        mgr.stop();
    }

    #[cfg(unix)]
    fn wait_for_non_empty_file(path: &Path) -> String {
        for _ in 0..100 {
            if let Ok(content) = fs::read_to_string(path)
                && !content.is_empty()
            {
                return content;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!(
            "timed out waiting for marker file {} to become non-empty",
            path.display()
        );
    }

    #[cfg(unix)]
    #[test]
    fn ensure_running_replaces_already_exited_child_without_prior_poll() {
        let dir = TempDir::new().expect("tempdir");
        let done_marker = dir.path().join("done.txt");
        let short_script = dir.path().join("exit-now.sh");
        create_file(
            &short_script,
            format!(
                "#!/bin/sh\nprintf done > \"{}\"\nexit 0\n",
                done_marker.display()
            )
            .as_bytes(),
            true,
        );
        let long_script = dir.path().join("stay-alive.sh");
        create_file(&long_script, b"#!/bin/sh\nexec sleep 30\n", true);

        let mut mgr = InspectorProcessManager::new();
        mgr.ensure_running_with_binary(Some(short_script), 32000)
            .expect("short child launches");
        let stale_pid = mgr.child_pid().expect("stale pid");
        assert_eq!(wait_for_non_empty_file(&done_marker), "done");

        // Poll ensure_running_with_binary directly (without calling poll_unexpected_exit)
        // so is_running_or_clear() itself reaps the exited child and spawns the replacement.
        let mut new_pid = stale_pid;
        for _ in 0..80 {
            mgr.ensure_running_with_binary(Some(long_script.clone()), 32000)
                .expect("ensure_running must succeed");
            new_pid = mgr.child_pid().expect("pid present");
            if new_pid != stale_pid {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_ne!(
            new_pid, stale_pid,
            "ensure_running must prune stale exited child and spawn a fresh process"
        );
        mgr.stop();
    }

    #[cfg(unix)]
    #[test]
    fn stop_delivers_graceful_sigterm_before_sigkill() {
        let dir = TempDir::new().expect("tempdir");
        let ready_file = dir.path().join("ready.txt");
        let term_file = dir.path().join("term.txt");
        let script = dir.path().join("graceful-term.sh");
        create_file(
            &script,
            format!(
                "#!/bin/sh\nsleep 30 &\nsleeper=$!\ntrap 'kill \"$sleeper\" 2>/dev/null; printf term > \"{}\"; exit 0' TERM\nprintf ready > \"{}\"\nwait \"$sleeper\"\n",
                term_file.display(),
                ready_file.display(),
            )
            .as_bytes(),
            true,
        );

        let mut mgr = InspectorProcessManager::new();
        mgr.ensure_running_with_binary(Some(script), 32000)
            .expect("graceful child launches");
        let pid = mgr.child_pid().expect("pid");

        assert_eq!(wait_for_non_empty_file(&ready_file), "ready");
        mgr.stop();

        assert!(!mgr.has_managed_child());
        assert!(
            !is_process_alive(pid),
            "graceful child {pid} must be reaped"
        );
        assert_eq!(
            fs::read_to_string(&term_file).unwrap_or_default(),
            "term",
            "stop() must deliver SIGTERM and allow graceful exit before SIGKILL"
        );
    }

    #[cfg(unix)]
    #[test]
    fn stop_falls_back_to_sigkill_when_child_ignores_sigterm() {
        let dir = TempDir::new().expect("tempdir");
        let ready_file = dir.path().join("ready.txt");
        let got_term_file = dir.path().join("got-term.txt");
        let stubborn = dir.path().join("ignore-term.sh");
        create_file(
            &stubborn,
            format!(
                "#!/bin/sh\ntrap 'printf got_term > \"{}\"' TERM\nprintf ready > \"{}\"\nwhile true; do sleep 1 & wait $!; done\n",
                got_term_file.display(),
                ready_file.display(),
            )
            .as_bytes(),
            true,
        );

        let mut mgr = InspectorProcessManager::new();
        mgr.ensure_running_with_binary(Some(stubborn), 32000)
            .expect("stubborn child launches");
        let pid = mgr.child_pid().expect("pid");

        assert_eq!(wait_for_non_empty_file(&ready_file), "ready");
        mgr.stop();

        assert!(!mgr.has_managed_child());
        assert!(
            !is_process_alive(pid),
            "SIGKILL fallback must terminate stubborn child {pid}"
        );
        assert_eq!(
            fs::read_to_string(&got_term_file).unwrap_or_default(),
            "got_term",
            "stubborn child must have received and trapped SIGTERM before SIGKILL fallback"
        );
    }

    #[cfg(unix)]
    #[test]
    fn drop_stops_and_reaps_running_child() {
        let dir = TempDir::new().expect("tempdir");
        let script = dir.path().join("sleep-on-drop.sh");
        create_file(&script, b"#!/bin/sh\nexec sleep 30\n", true);

        let pid = {
            let mut mgr = InspectorProcessManager::new();
            mgr.ensure_running_with_binary(Some(script), 32000)
                .expect("launch succeeds");
            mgr.child_pid().expect("pid")
        };

        assert!(
            !is_process_alive(pid),
            "Drop must terminate and reap child process {pid}"
        );
    }
}
