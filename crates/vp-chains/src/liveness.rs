//! worker / launchd job の生存確認（幽霊 `Running` の回収に使う）。
//!
//! 判定そのもの（[`crate::run::reap_decision`]）は観測を受け取る純粋な計算で、ここは観測だけを担う。
//! 観測できない（OS が対応していない、`launchctl` が失敗した）ものは `None` を返し、死んだと決めつけない。

use crate::run::ChainRun;

/// 生存確認の口（テストでは差し替える）。
pub trait Liveness {
    /// pid の process が生きているか。観測できなければ `None`。
    fn pid_alive(&self, pid: u32) -> Option<bool>;
    /// launchd の job が残っているか。観測できなければ `None`。
    fn launchd_alive(&self, label: &str) -> Option<bool>;
}

/// 本物の OS を見る。
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemLiveness;

impl Liveness for SystemLiveness {
    fn pid_alive(&self, pid: u32) -> Option<bool> {
        pid_alive(pid)
    }

    fn launchd_alive(&self, label: &str) -> Option<bool> {
        launchd_alive(label)
    }
}

/// run の観測をまとめる。pid が生きていれば launchd は見ない（`launchctl` の起動を省く）。
#[must_use]
pub fn observe(run: &ChainRun, probe: &dyn Liveness) -> crate::run::LivenessObservation {
    let pid_alive = run.worker_pid.and_then(|p| probe.pid_alive(p));
    let launchd_alive = if pid_alive == Some(true) {
        None
    } else {
        run.launchd_label
            .as_deref()
            .and_then(|l| probe.launchd_alive(l))
    };
    crate::run::LivenessObservation {
        pid_alive,
        launchd_alive,
    }
}

/// `kill(pid, 0)`。`ESRCH` なら死んでいる、`EPERM` なら（他人の process として）生きている。
#[cfg(unix)]
#[must_use]
pub fn pid_alive(pid: u32) -> Option<bool> {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return Some(false);
    };
    if pid <= 0 {
        return Some(false);
    }
    // SAFETY: signal 0 は存在確認だけで、process に何も届けない
    let r = unsafe { libc::kill(pid, 0) };
    if r == 0 {
        return Some(true);
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::ESRCH) => Some(false),
        Some(libc::EPERM) => Some(true),
        _ => None,
    }
}

/// `OpenProcess` の失敗コードと、取れた終了コードから生死を決める（calculation）。
///
/// `OpenProcess` の失敗を一律「死んでいる」にすると、`ERROR_ACCESS_DENIED`（process は居るが
/// ハンドルを開けない）の run を幽霊として回収する。Unix の `EPERM` = 生きている、と同じ側に倒す。
/// 居ない process は `ERROR_INVALID_PARAMETER`。それ以外の失敗は観測できない（`None`）。
#[must_use]
#[cfg_attr(not(windows), allow(dead_code))]
pub fn windows_pid_liveness(open_error: Option<u32>, exit_code: Option<u32>) -> Option<bool> {
    const ERROR_ACCESS_DENIED: u32 = 5;
    const ERROR_INVALID_PARAMETER: u32 = 87;
    /// `STILL_ACTIVE`（`Win32::Foundation`）。
    const STILL_ACTIVE: u32 = 259;
    if let Some(code) = open_error {
        return match code {
            ERROR_ACCESS_DENIED => Some(true),
            ERROR_INVALID_PARAMETER => Some(false),
            _ => None,
        };
    }
    exit_code.map(|code| code == STILL_ACTIVE)
}

/// `OpenProcess` + `GetExitCodeProcess`（`STILL_ACTIVE` なら生きている）。
#[cfg(windows)]
#[must_use]
pub fn pid_alive(pid: u32) -> Option<bool> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    if pid == 0 {
        return Some(false);
    }
    // SAFETY: 取得した handle は同じ関数の中で閉じる
    unsafe {
        match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(handle) => {
                let mut code = 0u32;
                let ok = GetExitCodeProcess(handle, &mut code).is_ok();
                let _ = CloseHandle(handle);
                if ok {
                    windows_pid_liveness(None, Some(code))
                } else {
                    None
                }
            }
            Err(e) => {
                // Win32 エラーは HRESULT `0x8007_xxxx` の下位 16 bit。
                let raw = e.code().0 as u32;
                let code = if raw & 0xFFFF_0000 == 0x8007_0000 {
                    raw & 0xFFFF
                } else {
                    raw
                };
                windows_pid_liveness(Some(code), None)
            }
        }
    }
}

#[cfg(not(any(unix, windows)))]
#[must_use]
pub fn pid_alive(_pid: u32) -> Option<bool> {
    None
}

/// `launchctl print gui/<uid>/<label>` の結果から job の生死を読む（calculation）。
///
/// 読み方: 見つからなければ死、`pid = N` があれば生、
/// `state = not running|exited` と最後の終了記録があれば死、それ以外は判断しない。
#[must_use]
pub fn launchd_status_from_output(
    success: bool,
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> Option<bool> {
    if exit_code == Some(113) && stderr.contains("Could not find service") {
        return Some(false);
    }
    if !success {
        return None;
    }
    let has_line = |pred: &dyn Fn(&str) -> bool| stdout.lines().map(str::trim).any(pred);
    if has_line(&|l| {
        l.strip_prefix("pid = ")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    }) {
        return Some(true);
    }
    let stopped = has_line(&|l| l == "state = not running" || l == "state = exited");
    let exited = has_line(&|l| {
        l.starts_with("last exit code =")
            || l.starts_with("last exit status =")
            || l.starts_with("last terminating signal =")
    });
    if stopped && exited { Some(false) } else { None }
}

#[cfg(target_os = "macos")]
#[must_use]
pub fn launchd_alive(label: &str) -> Option<bool> {
    // label は英数と `.` `-` `_` だけを受け付ける（Chains の `club.chronista.vantage-point.chain.<tag>` と
    // v0.109 の swap の `….swap.<id>` はこの形。launchctl の引数に他の文字を渡さない）
    if label.is_empty()
        || !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return None;
    }
    // SAFETY: getuid は失敗しない
    let uid = unsafe { libc::getuid() };
    let out = std::process::Command::new("/bin/launchctl")
        .arg("print")
        .arg(format!("gui/{uid}/{label}"))
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    launchd_status_from_output(
        out.status.success(),
        out.status.code(),
        &String::from_utf8_lossy(&out.stdout),
        &String::from_utf8_lossy(&out.stderr),
    )
}

#[cfg(not(target_os = "macos"))]
#[must_use]
pub fn launchd_alive(_label: &str) -> Option<bool> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launchd_output_is_read_like_the_ruby_job_status() {
        assert_eq!(
            launchd_status_from_output(
                false,
                Some(113),
                "",
                "Could not find service \"x\" in domain"
            ),
            Some(false)
        );
        assert_eq!(launchd_status_from_output(false, Some(1), "", "boom"), None);
        assert_eq!(
            launchd_status_from_output(true, Some(0), "\tstate = running\n\tpid = 4242\n", ""),
            Some(true)
        );
        assert_eq!(
            launchd_status_from_output(
                true,
                Some(0),
                "\tstate = not running\n\tlast exit code = 0\n",
                ""
            ),
            Some(false)
        );
        assert_eq!(
            launchd_status_from_output(true, Some(0), "\tstate = spawn scheduled\n", ""),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn own_pid_is_alive_and_reaped_child_is_dead() {
        assert_eq!(pid_alive(std::process::id()), Some(true));
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert_eq!(pid_alive(pid), Some(false));
        assert_eq!(pid_alive(0), Some(false));
    }

    struct Fake {
        pid: Option<bool>,
        launchd: Option<bool>,
    }
    impl Liveness for Fake {
        fn pid_alive(&self, _: u32) -> Option<bool> {
            self.pid
        }
        fn launchd_alive(&self, _: &str) -> Option<bool> {
            self.launchd
        }
    }

    #[test]
    fn windows_open_failure_does_not_treat_access_denied_as_dead() {
        assert_eq!(windows_pid_liveness(Some(5), None), Some(true));
        assert_eq!(windows_pid_liveness(Some(87), None), Some(false));
        assert_eq!(windows_pid_liveness(Some(1), None), None);
        assert_eq!(windows_pid_liveness(None, Some(259)), Some(true));
        assert_eq!(windows_pid_liveness(None, Some(0)), Some(false));
        assert_eq!(windows_pid_liveness(None, None), None);
    }

    #[test]
    fn observe_skips_launchd_when_pid_is_alive() {
        let spec = crate::spec::ChainSpec {
            id: "x".into(),
            label: "x".into(),
            description: None,
            slot: "x".into(),
            detached: true,
            phases: vec![],
            links: vec![],
        };
        let mut run = crate::run::new_run("r".into(), std::path::Path::new("/r"), &spec, 0);
        run.worker_pid = Some(1);
        run.launchd_label = Some("l".into());
        let o = observe(
            &run,
            &Fake {
                pid: Some(true),
                launchd: Some(false),
            },
        );
        assert_eq!(o.launchd_alive, None);
        let o = observe(
            &run,
            &Fake {
                pid: Some(false),
                launchd: Some(true),
            },
        );
        assert_eq!(o.launchd_alive, Some(true));
    }
}
