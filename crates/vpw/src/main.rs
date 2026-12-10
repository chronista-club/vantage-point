#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(any(windows, test))]
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[cfg(any(windows, test))]
const VP_EXE_NAME: &str = "vp.exe";

/// 自身の exe の隣にある `vp.exe` を探す。
/// symlink（winget の Links 配下など）経由で起動された場合は、実体の隣も候補にする。
#[cfg(any(windows, test))]
fn resolve_sibling_vp(current_exe: &Path) -> Option<PathBuf> {
    let direct = current_exe.with_file_name(VP_EXE_NAME);
    if direct.is_file() {
        return Some(direct);
    }

    let canonical = dunce::canonicalize(current_exe).ok()?;
    let resolved = canonical.with_file_name(VP_EXE_NAME);
    if resolved.is_file() {
        return Some(resolved);
    }

    None
}

#[cfg(windows)]
mod win {
    use std::ffi::OsString;
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::path::Path;
    use std::process::{Command, Stdio};

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    pub(crate) struct JobGuard(HANDLE);

    impl JobGuard {
        /// `vpw.exe` 終了時に直下の `vp.exe` だけを確実に止める Job Object を作る。
        /// `SILENT_BREAKAWAY_OK` により、`vp.exe` が生む子孫（lane 等）は Job の道連れにしない。
        pub(crate) fn new() -> io::Result<Self> {
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let guard = Self(handle);

            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            info.BasicLimitInformation.LimitFlags =
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;

            let ok = unsafe {
                SetInformationJobObject(
                    guard.0,
                    JobObjectExtendedLimitInformation,
                    (&raw const info).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }

            Ok(guard)
        }

        pub(crate) fn assign_process(&self, process_handle: HANDLE) -> io::Result<()> {
            let ok = unsafe { AssignProcessToJobObject(self.0, process_handle) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }

    impl Drop for JobGuard {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    pub(crate) fn spawn_and_wait(vp_exe: &Path, args: &[OsString]) -> io::Result<i32> {
        let job = JobGuard::new()?;

        let mut child = Command::new(vp_exe)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()?;

        if let Err(err) = job.assign_process(child.as_raw_handle()) {
            // spawn 直後に子プロセスが既に終了していた場合は、その終了コードをそのまま返す。
            if let Ok(Some(status)) = child.try_wait() {
                return Ok(status.code().unwrap_or(1));
            }
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }

        let status = child.wait()?;
        Ok(status.code().unwrap_or(1))
    }
}

#[cfg(windows)]
fn main() -> ExitCode {
    let Ok(current_exe) = std::env::current_exe() else {
        return ExitCode::FAILURE;
    };
    let Some(vp_exe) = resolve_sibling_vp(&current_exe) else {
        return ExitCode::FAILURE;
    };
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    match win::spawn_and_wait(&vp_exe, &args) {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(_) => ExitCode::FAILURE,
    }
}

#[cfg(not(windows))]
fn main() -> ExitCode {
    eprintln!("vpw is a Windows-only windowless launcher for vp.exe.");
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_sibling_vp_finds_adjacent_exe() {
        let dir = tempfile::tempdir().unwrap();
        let vpw = dir.path().join("vpw.exe");
        let vp = dir.path().join("vp.exe");
        std::fs::write(&vpw, b"").unwrap();
        std::fs::write(&vp, b"").unwrap();

        assert_eq!(resolve_sibling_vp(&vpw), Some(vp));
    }

    #[test]
    fn resolve_sibling_vp_returns_none_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let vpw = dir.path().join("vpw.exe");
        std::fs::write(&vpw, b"").unwrap();

        assert_eq!(resolve_sibling_vp(&vpw), None);
    }

    #[cfg(windows)]
    #[test]
    fn spawn_and_wait_forwards_args_and_exit_code() {
        let args = vec![
            std::ffi::OsString::from("/C"),
            std::ffi::OsString::from("exit /B 7"),
        ];
        let code = win::spawn_and_wait(Path::new("cmd.exe"), &args).unwrap();
        assert_eq!(code, 7);
    }

    #[cfg(windows)]
    #[test]
    fn job_guard_terminates_assigned_child_on_drop() {
        use std::os::windows::io::AsRawHandle;
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

        let mut child = Command::new("cmd.exe")
            .args(["/C", "ping -n 30 127.0.0.1 >nul"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .unwrap();

        let job = win::JobGuard::new().unwrap();
        job.assign_process(child.as_raw_handle()).unwrap();
        drop(job);

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(_status) = child.try_wait().unwrap() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "JobGuard drop did not terminate assigned child within 5s"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}
