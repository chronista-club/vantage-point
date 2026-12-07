// Unix の kill(pid, 0) が EPERM でも、権限がないだけで process は存在する。
pub fn process_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let Ok(pid_i32) = i32::try_from(pid) else {
            return false;
        };
        let ret = unsafe { libc::kill(pid_i32, 0) };
        if ret == 0 {
            true
        } else {
            let err = std::io::Error::last_os_error();
            err.raw_os_error() == Some(libc::EPERM)
        }
    }
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
        use windows::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        unsafe {
            let handle = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                Ok(h) if !h.is_invalid() => h,
                _ => return false,
            };
            let mut exit_code: u32 = 0;
            let query_ok = GetExitCodeProcess(handle, &mut exit_code).is_ok();
            let _ = CloseHandle(handle);
            query_ok && exit_code == STILL_ACTIVE.0 as u32
        }
    }
}

// Windows の TerminateProcess は hard kill であり、Unix の SIGTERM と同じ graceful 停止ではない。
pub fn process_terminate(pid: u32) -> bool {
    #[cfg(unix)]
    {
        i32::try_from(pid).is_ok_and(|p| unsafe { libc::kill(p, libc::SIGTERM) == 0 })
    }
    #[cfg(windows)]
    {
        windows_terminate_process(pid)
    }
}

pub fn process_kill(pid: u32) -> bool {
    #[cfg(unix)]
    {
        i32::try_from(pid).is_ok_and(|p| unsafe { libc::kill(p, libc::SIGKILL) == 0 })
    }
    #[cfg(windows)]
    {
        windows_terminate_process(pid)
    }
}

#[cfg(windows)]
fn windows_terminate_process(pid: u32) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
    unsafe {
        let handle = match OpenProcess(PROCESS_TERMINATE, false, pid) {
            Ok(h) if !h.is_invalid() => h,
            _ => return false,
        };
        let ok = TerminateProcess(handle, 1).is_ok();
        let _ = CloseHandle(handle);
        ok
    }
}

#[cfg(unix)]
pub async fn wait_for_terminate_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::terminate()) {
        Ok(mut s) => {
            s.recv().await;
        }
        Err(e) => {
            tracing::warn!("SIGTERM handler install 失敗: {}", e);
            std::future::pending::<()>().await;
        }
    }
}

#[cfg(windows)]
pub async fn wait_for_terminate_signal() {
    // Windows に SIGTERM はないので Ctrl-C を代替イベントに
    let _ = tokio::signal::ctrl_c().await;
}
