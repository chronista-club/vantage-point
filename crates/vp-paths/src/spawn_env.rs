//! GUI や launchd の PATH は最小限なので、子 process が user-installed tool を見つけられるよう補う。

use std::collections::HashSet;

#[cfg(windows)]
const PATH_SEP: char = ';';
#[cfg(not(windows))]
const PATH_SEP: char = ':';

fn user_tool_prefixes(home: Option<&str>) -> Vec<String> {
    let mut prefixes: Vec<String> = Vec::new();
    #[cfg(windows)]
    {
        if let Some(home) = home {
            prefixes.push(format!(r"{home}\.local\bin"));
            prefixes.push(format!(r"{home}\AppData\Local\mise\shims"));
            prefixes.push(format!(r"{home}\.cargo\bin"));
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(home) = home {
            prefixes.push(format!("{home}/.local/bin"));
            prefixes.push(format!("{home}/.local/share/mise/shims"));
            prefixes.push(format!("{home}/.cargo/bin"));
        }
        prefixes.push("/opt/homebrew/bin".to_string());
        prefixes.push("/usr/local/bin".to_string());
    }
    prefixes
}

fn augment_path_with(base_path: &str, prefixes: &[String], sep: char) -> String {
    let base_segments: HashSet<&str> = base_path.split(sep).collect();
    let new_prefixes: Vec<&str> = prefixes
        .iter()
        .map(String::as_str)
        .filter(|p| !base_segments.contains(p))
        .collect();
    let sep_str = sep.to_string();
    match (new_prefixes.is_empty(), base_path.is_empty()) {
        (true, _) => base_path.to_string(),
        (false, true) => new_prefixes.join(&sep_str),
        (false, false) => format!("{}{}{}", new_prefixes.join(&sep_str), sep, base_path),
    }
}

pub fn augment_path(base_path: &str, home: Option<&str>) -> String {
    augment_path_with(base_path, &user_tool_prefixes(home), PATH_SEP)
}

fn home_string() -> Option<String> {
    dirs::home_dir().map(|p| p.to_string_lossy().into_owned())
}

pub fn augmented_spawn_path() -> String {
    let base = std::env::var("PATH").unwrap_or_default();
    with_registry_path(&augment_path(&base, home_string().as_deref()))
}

pub fn augment_path_env(base_path: &str) -> String {
    with_registry_path(&augment_path(base_path, home_string().as_deref()))
}

// Windows の環境は process 起動時の写しなので、後から installer が追加した PATH を registry から補う。
pub fn with_registry_path(base_path: &str) -> String {
    #[cfg(windows)]
    {
        append_missing_dirs(base_path, &registry_path_dirs(), PATH_SEP)
    }
    #[cfg(not(windows))]
    {
        base_path.to_string()
    }
}

/// 比較用の dir の鍵。 Windows の path は大文字小文字と末尾の区切りを区別しないので、 両方を落とす。
fn dir_key(dir: &str) -> String {
    dir.trim_end_matches(['\\', '/']).to_ascii_lowercase()
}

#[cfg_attr(not(windows), allow(dead_code))]
fn append_missing_dirs(base: &str, extra: &[String], sep: char) -> String {
    let mut seen: HashSet<String> = base.split(sep).map(dir_key).collect();
    let mut out = base.to_string();
    for dir in extra {
        if dir.is_empty() || !seen.insert(dir_key(dir)) {
            continue;
        }
        if !out.is_empty() {
            out.push(sep);
        }
        out.push_str(dir);
    }
    out
}

#[cfg(windows)]
fn registry_path_dirs() -> Vec<String> {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
    use windows::core::w;

    [
        (
            HKEY_LOCAL_MACHINE,
            w!(r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment"),
        ),
        (HKEY_CURRENT_USER, w!("Environment")),
    ]
    .into_iter()
    .filter_map(|(hkey, subkey)| read_registry_path(hkey, subkey))
    .flat_map(|path| {
        path.split(PATH_SEP)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>()
    })
    .collect()
}

#[cfg(windows)]
fn read_registry_path(
    hkey: windows::Win32::System::Registry::HKEY,
    subkey: windows::core::PCWSTR,
) -> Option<String> {
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{RRF_RT_REG_SZ, RegGetValueW};
    use windows::core::w;

    // 1 回目で必要 byte 数を測り、 2 回目で読む。 間に値が伸びたら ERROR_MORE_DATA で None
    // （次の spawn で読み直されるので retry はしない）。
    let mut bytes: u32 = 0;
    // SAFETY: data ptr は None（サイズ問い合わせのみ）、 bytes は有効な u32 を指す。
    let rc = unsafe {
        RegGetValueW(
            hkey,
            subkey,
            w!("Path"),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut bytes),
        )
    };
    if rc != ERROR_SUCCESS || bytes == 0 {
        return None;
    }
    let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
    // SAFETY: buf は bytes byte 以上の書き込み可能領域、 bytes はその容量を表す。
    let rc = unsafe {
        RegGetValueW(
            hkey,
            subkey,
            w!("Path"),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    if rc != ERROR_SUCCESS {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

// launchd では LANG が失われうるため、子 process に UTF-8 locale を明示して CJK の文字化けを防ぐ。
pub fn utf8_locale() -> String {
    resolve_utf8_locale(std::env::var("LANG").ok().as_deref())
}

pub fn resolve_utf8_locale(lang: Option<&str>) -> String {
    const FALLBACK: &str = "en_US.UTF-8";
    match lang {
        Some(l) if is_utf8_locale(l) => l.to_string(),
        _ => FALLBACK.to_string(),
    }
}

fn is_utf8_locale(lang: &str) -> bool {
    let lower = lang.to_ascii_lowercase();
    lower.ends_with(".utf-8") || lower.ends_with(".utf8")
}

const AGENT_HOST_EXACT: &[&str] = &[
    "CLAUDECODE",
    "NO_COLOR",
    "GIT_EDITOR",
    "AI_AGENT",
    "CLAUDE_PID",
    "CLAUDE_EFFORT",
    "CLAUDE_AGENT_SDK_VERSION",
    "CLAUDE_PREVIEW_CLASSIFIER_FLOOR",
    "COREPACK_ENABLE_AUTO_PIN",
];

// 親 agent の session ID や messaging socket を子へ渡さない。
// agent 由来と判定できない環境は user 自身の設定として残す。
pub fn agent_host_env_to_strip<'a>(keys: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let keys: Vec<&str> = keys.into_iter().collect();
    if !keys.contains(&"CLAUDECODE") {
        return Vec::new();
    }
    keys.into_iter()
        .filter(|k| AGENT_HOST_EXACT.contains(k) || k.starts_with("CLAUDE_CODE_"))
        .map(str::to_string)
        .collect()
}

pub fn inherited_agent_host_env_to_strip() -> Vec<String> {
    let keys: Vec<String> = std::env::vars_os()
        .filter_map(|(k, _)| k.into_string().ok())
        .collect();
    agent_host_env_to_strip(keys.iter().map(String::as_str))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strip_sorted(keys: &[&str]) -> Vec<String> {
        let mut v = agent_host_env_to_strip(keys.iter().copied());
        v.sort();
        v
    }

    #[test]
    fn strips_host_injected_vars_when_launched_from_claude_tool_shell() {
        let got = strip_sorted(&[
            "PATH",
            "CLAUDECODE",
            "NO_COLOR",
            "GIT_EDITOR",
            "AI_AGENT",
            "CLAUDE_PID",
            "CLAUDE_EFFORT",
            "CLAUDE_AGENT_SDK_VERSION",
            "CLAUDE_CODE_SESSION_ID",
            "CLAUDE_CODE_MESSAGING_SOCKET",
            "CLAUDE_CODE_CHILD_SESSION",
            "COREPACK_ENABLE_AUTO_PIN",
            "ANTHROPIC_BASE_URL",
            "HOME",
        ]);
        assert_eq!(
            got,
            vec![
                "AI_AGENT",
                "CLAUDECODE",
                "CLAUDE_AGENT_SDK_VERSION",
                "CLAUDE_CODE_CHILD_SESSION",
                "CLAUDE_CODE_MESSAGING_SOCKET",
                "CLAUDE_CODE_SESSION_ID",
                "CLAUDE_EFFORT",
                "CLAUDE_PID",
                "COREPACK_ENABLE_AUTO_PIN",
                "GIT_EDITOR",
                "NO_COLOR",
            ]
        );
    }

    #[test]
    fn keeps_user_env_when_not_launched_from_claude_tool_shell() {
        assert!(
            strip_sorted(&["NO_COLOR", "GIT_EDITOR", "CLAUDE_CODE_USE_BEDROCK", "PATH"]).is_empty()
        );
    }

    #[test]
    fn augment_path_with_prepends_missing_prefixes() {
        let prefixes = vec!["/a".to_string(), "/b".to_string()];
        assert_eq!(
            augment_path_with("/usr/bin", &prefixes, ':'),
            "/a:/b:/usr/bin"
        );
    }

    #[test]
    fn augment_path_with_skips_present_prefixes() {
        let prefixes = vec!["/a".to_string(), "/b".to_string()];
        assert_eq!(
            augment_path_with("/a:/usr/bin", &prefixes, ':'),
            "/b:/a:/usr/bin"
        );
    }

    #[test]
    fn augment_path_with_empty_base() {
        let prefixes = vec!["/a".to_string(), "/b".to_string()];
        assert_eq!(augment_path_with("", &prefixes, ':'), "/a:/b");
    }

    #[test]
    fn augment_path_with_windows_separator() {
        let prefixes = vec![r"C:\a".to_string(), r"C:\b".to_string()];
        assert_eq!(
            augment_path_with(r"C:\Windows", &prefixes, ';'),
            r"C:\a;C:\b;C:\Windows"
        );
    }

    #[test]
    fn augment_path_with_all_present_returns_base() {
        let prefixes = vec!["/a".to_string()];
        assert_eq!(
            augment_path_with("/a:/usr/bin", &prefixes, ':'),
            "/a:/usr/bin"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn augment_path_unix_prepends_user_tool_locations() {
        let r = augment_path("/usr/bin:/bin", Some("/Users/x"));
        assert_eq!(
            r,
            "/Users/x/.local/bin:/Users/x/.local/share/mise/shims:/Users/x/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn augment_path_unix_without_home_only_system_prefixes() {
        assert_eq!(
            augment_path("/usr/bin", None),
            "/opt/homebrew/bin:/usr/local/bin:/usr/bin"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn augment_path_unix_skips_prefixes_already_present() {
        let r = augment_path("/opt/homebrew/bin:/usr/bin", Some("/Users/x"));
        assert_eq!(
            r,
            "/Users/x/.local/bin:/Users/x/.local/share/mise/shims:/Users/x/.cargo/bin:/usr/local/bin:/opt/homebrew/bin:/usr/bin"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn augment_path_unix_builds_from_prefixes_when_base_empty() {
        assert_eq!(
            augment_path("", Some("/Users/x")),
            "/Users/x/.local/bin:/Users/x/.local/share/mise/shims:/Users/x/.cargo/bin:/opt/homebrew/bin:/usr/local/bin"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn augment_path_unix_all_prefixes_present_returns_base_unchanged() {
        let base = "/Users/x/.local/bin:/Users/x/.local/share/mise/shims:/Users/x/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin";
        assert_eq!(augment_path(base, Some("/Users/x")), base);
    }

    #[cfg(windows)]
    #[test]
    fn augment_path_windows_prepends_user_tool_locations() {
        let r = augment_path(r"C:\Windows\System32;C:\Windows", Some(r"C:\Users\x"));
        assert_eq!(
            r,
            r"C:\Users\x\.local\bin;C:\Users\x\AppData\Local\mise\shims;C:\Users\x\.cargo\bin;C:\Windows\System32;C:\Windows"
        );
    }

    #[cfg(windows)]
    #[test]
    fn augment_path_windows_without_home_returns_base() {
        assert_eq!(augment_path(r"C:\Windows", None), r"C:\Windows");
    }

    #[test]
    fn append_missing_dirs_appends_only_new_dirs_after_base() {
        let extra = [r"C:\Windows\System32", r"C:\Users\x\AppData\Local\agy\bin"].map(String::from);
        assert_eq!(
            append_missing_dirs(r"C:\Users\x\.cargo\bin;C:\Windows\System32", &extra, ';'),
            r"C:\Users\x\.cargo\bin;C:\Windows\System32;C:\Users\x\AppData\Local\agy\bin"
        );
    }

    #[test]
    fn append_missing_dirs_ignores_case_trailing_separator_empty_and_duplicates() {
        let extra = [r"c:\windows\system32\", "", r"C:\tools", r"C:\TOOLS"].map(String::from);
        assert_eq!(
            append_missing_dirs(r"C:\Windows\System32", &extra, ';'),
            r"C:\Windows\System32;C:\tools"
        );
    }

    #[test]
    fn append_missing_dirs_handles_empty_sides() {
        let extra = [r"C:\tools".to_string()];
        assert_eq!(append_missing_dirs("", &extra, ';'), r"C:\tools");
        assert_eq!(append_missing_dirs(r"C:\a", &[], ';'), r"C:\a");
    }

    #[cfg(not(windows))]
    #[test]
    fn with_registry_path_is_identity_on_unix() {
        assert_eq!(with_registry_path("/usr/bin:/bin"), "/usr/bin:/bin");
    }

    #[cfg(windows)]
    #[test]
    fn registry_path_dirs_reads_expanded_machine_path() {
        let dirs = registry_path_dirs();
        assert!(
            dirs.iter()
                .any(|d| d.to_ascii_lowercase().ends_with(r"\system32")),
            "System32 が無い: {dirs:?}"
        );
        assert!(
            dirs.iter().all(|d| !d.contains('%')),
            "未展開の変数が残っている: {dirs:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn with_registry_path_adds_registry_dirs_missing_from_base() {
        let got = with_registry_path(r"C:\only-in-base");
        assert!(
            got.starts_with(r"C:\only-in-base;"),
            "base が先頭に残っていない: {got}"
        );
        assert!(
            got.to_ascii_lowercase().contains(r"\system32"),
            "registry の dir が足されていない: {got}"
        );
    }

    #[test]
    fn resolve_utf8_locale_respects_utf8_lang() {
        assert_eq!(resolve_utf8_locale(Some("ja_JP.UTF-8")), "ja_JP.UTF-8");
        assert_eq!(resolve_utf8_locale(Some("en_GB.utf8")), "en_GB.utf8");
    }

    #[test]
    fn resolve_utf8_locale_falls_back_for_non_utf8() {
        assert_eq!(resolve_utf8_locale(None), "en_US.UTF-8");
        assert_eq!(resolve_utf8_locale(Some("C")), "en_US.UTF-8");
        assert_eq!(resolve_utf8_locale(Some("ja_JP.eucJP")), "en_US.UTF-8");
    }
}
