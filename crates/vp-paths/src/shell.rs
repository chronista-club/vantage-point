#[cfg(windows)]
use std::path::PathBuf;

// WSL stub は Windows 向け script を Linux 側で実行して cwd・path・tool 解決を変えるため除外する。
#[cfg(windows)]
pub fn find_git_bash() -> Option<PathBuf> {
    use std::path::Path;

    const STANDARD: [&str; 2] = [
        r"C:\Program Files\Git\bin\bash.exe",
        r"C:\Program Files (x86)\Git\bin\bash.exe",
    ];
    for path in STANDARD {
        if Path::new(path).exists() {
            return Some(PathBuf::from(path));
        }
    }

    let path_var = std::env::var("PATH").ok()?;
    for dir in path_var.split(';') {
        if dir.is_empty() {
            continue;
        }
        let candidate = Path::new(dir).join("bash.exe");
        if candidate.exists() && !is_wsl_stub(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(not(windows))]
pub fn find_git_bash() -> Option<std::path::PathBuf> {
    None
}

#[cfg(windows)]
fn is_wsl_stub(path: &std::path::Path) -> bool {
    let lower = path.to_string_lossy().to_lowercase();
    lower.contains(r"\windows\system32\") || lower.contains(r"\windowsapps\")
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn wsl_stubs_are_excluded() {
        assert!(is_wsl_stub(Path::new(r"C:\Windows\System32\bash.exe")));
        assert!(is_wsl_stub(Path::new(
            r"C:\Users\x\AppData\Local\Microsoft\WindowsApps\bash.exe"
        )));
    }

    #[test]
    fn git_bash_is_not_a_stub() {
        assert!(!is_wsl_stub(Path::new(
            r"C:\Program Files\Git\bin\bash.exe"
        )));
    }
}
