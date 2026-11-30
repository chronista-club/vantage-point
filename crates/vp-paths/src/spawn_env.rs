//! spawn する子プロセス用の PATH 補強 + ロケール解決 — 補正の単一の入口 (SSOT)。
//!
//! ## なぜ vp-paths に置くか
//!
//! vp-app (`.app`) を GUI / launchd / Dock 経由で起動すると、 プロセスの PATH が
//! `/usr/bin:/bin:/usr/sbin:/sbin` の最小集合になる。 この痩せた PATH は spawn chain
//! (vp-app → daemon → repo → PtySlot → login shell → claude) を伝播し、 user-installed tool
//! (claude、 Windows は `claude.exe`) を見つけられず spawn が失敗 → lane が即 Dead 化 →
//! Conversation コンソールが出ない、 という症状の根因になる。
//!
//! note: mise shims を PATH に足すのは「user が mise で claude を管理していても見つかる」
//! **許容**であり、 vp が mise に依存するわけではない (tmux decoupling PR2 で vp runtime は
//! mise-free — mise を exec する箇所は product に存在しない)。
//!
//! この補正は **vantage-point (daemon / repo / PtySlot) と vp-app (daemon::launcher) の双方**が
//! spawn 最上流で必要とする。 かつては `vantage_point::spawn_env` が SSOT で vp-app が手動同期
//! レプリカを持っていたが (drift 源)、 path 解決の SSOT である本 crate (vantage-point + vp-app
//! 共有、 循環なし) に一本化した。 `vantage_point::spawn_env` は本 module を re-export する。
//!
//! ## OS 別の user tool location
//!
//! | OS | prefix (優先順) |
//! |----|-----------------|
//! | Unix (macOS/Linux) | `{home}/.local/bin` → `{home}/.local/share/mise/shims` → `{home}/.cargo/bin` → `/opt/homebrew/bin` → `/usr/local/bin` |
//! | Windows | `{home}\.local\bin` (claude native installer) → `{home}\AppData\Local\mise\shims` (winget mise) → `{home}\.cargo\bin` |
//!
//! PATH 区切りも OS 別 (`:` Unix / `;` Windows)。 home は `dirs::home_dir()` で解決するため
//! Windows で `HOME` 未設定 (通常 `USERPROFILE` のみ) でも正しく引ける。
//!
//! Windows ではさらに、 registry の Machine / User PATH にあって base に無い dir を末尾に足す
//! （daemon 起動後に入れた CLI を再起動なしで拾う。 [`with_registry_path`]）。

use std::collections::HashSet;

/// PATH の区切り文字 (Unix `:` / Windows `;`)。
#[cfg(windows)]
const PATH_SEP: char = ';';
/// PATH の区切り文字 (Unix `:` / Windows `;`)。
#[cfg(not(windows))]
const PATH_SEP: char = ':';

/// 既知の user tool location (OS 別)。 base PATH に無いものだけを先頭に前置する。
///
/// 順序 = PATH 探索の優先順位。 Windows は homebrew / usr-local を持たず、 mise shims が
/// `%LOCALAPPDATA%\mise\shims` (= 慣習的に `{home}\AppData\Local\mise\shims`) に居る点が Unix と異なる。
fn user_tool_prefixes(home: Option<&str>) -> Vec<String> {
    let mut prefixes: Vec<String> = Vec::new();
    #[cfg(windows)]
    {
        if let Some(home) = home {
            prefixes.push(format!(r"{home}\.local\bin")); // claude native installer / user tools
            prefixes.push(format!(r"{home}\AppData\Local\mise\shims")); // winget mise 管理ツールの shim
            prefixes.push(format!(r"{home}\.cargo\bin")); // vp 自身 / rust tools
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(home) = home {
            prefixes.push(format!("{home}/.local/bin")); // mise 本体 / user-installed tools
            prefixes.push(format!("{home}/.local/share/mise/shims")); // mise 管理ツール (claude 等) の shim
            prefixes.push(format!("{home}/.cargo/bin")); // vp 自身 / rust tools
        }
        prefixes.push("/opt/homebrew/bin".to_string()); // Apple Silicon homebrew
        prefixes.push("/usr/local/bin".to_string()); // Intel homebrew / 一般
    }
    prefixes
}

/// 補強ロジックの純粋核 — separator と prefixes を注入するので OS 非依存でテストできる。
///
/// base に既に含まれる prefix は重複させない (PATH 肥大化を避ける)。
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

/// `base_path` に user tool location を前置して補強した PATH 文字列を返す。
///
/// `home` は呼び出し側が注入する (test 容易性のため)。 OS 別の prefix / 区切りは内部で解決。
/// 純関数 (env / fs に触れない)。
pub fn augment_path(base_path: &str, home: Option<&str>) -> String {
    augment_path_with(base_path, &user_tool_prefixes(home), PATH_SEP)
}

/// `dirs::home_dir()` を文字列で返す (`HOME` env に依存せず Windows の `USERPROFILE` も引く)。
fn home_string() -> Option<String> {
    dirs::home_dir().map(|p| p.to_string_lossy().into_owned())
}

/// 現プロセスの PATH (`$PATH`) を user tool location で補強した文字列を返す。
///
/// 子プロセスを spawn する箇所で `Command::env("PATH", augmented_spawn_path())` の形で
/// 使う、 補正の唯一の入口。 痩せた PATH が spawn chain を伝播するのをここで断つ。
/// Windows では registry の PATH の読み直し分も末尾に足す（[`with_registry_path`]）。
pub fn augmented_spawn_path() -> String {
    let base = std::env::var("PATH").unwrap_or_default();
    with_registry_path(&augment_path(&base, home_string().as_deref()))
}

/// caller が明示した `base_path` を、 現ユーザの home で補強する。
///
/// PtySlot のように「caller env の PATH override を base にしたい」経路用。 home は
/// [`augmented_spawn_path`] と同じく `dirs::home_dir()` で解決する (`HOME` 非依存)。
/// Windows では registry の PATH の読み直し分も末尾に足す（[`with_registry_path`]）。
pub fn augment_path_env(base_path: &str) -> String {
    with_registry_path(&augment_path(base_path, home_string().as_deref()))
}

/// `base_path` に、 registry の Machine / User PATH にあって base に無い dir を末尾に足す。
///
/// ## なぜ要るか（Windows）
///
/// Windows の環境変数はプロセス起動時の写しなので、 daemon 起動後に installer が User PATH
/// （registry）へ足した dir（例: agy の `%LOCALAPPDATA%\agy\bin`）は daemon にも、 daemon が
/// spawn する login shell / engine にも見えない。 daemon を再起動するまで `agy: command not found`
/// が続いた（2026-11-29 に踏んだ）。 spawn のたびに registry を読み直して足すことで、 再起動なしで拾う。
///
/// base の並びは変えず末尾に足すだけなので、 既に見えている tool の解決先は変わらない。
/// Unix には registry が無いので base をそのまま返す。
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

/// `base` に無い `extra` の dir を、 `extra` の並び順で base の末尾に足す純粋核
/// （区切りを注入するので OS 非依存でテストできる）。 空要素と、 extra 同士の重複は足さない。
/// 同じ dir かどうかは [`dir_key`]（Windows の流儀）で比べる — 呼ぶのは Windows だけ。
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

/// registry の Machine → User の順で PATH の dir を並べる（Windows が PATH を合成する順と同じ）。
/// 読めない値は飛ばす — 呼び手は base PATH だけで続行できる。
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

/// 1 つの key の `Path` 値を読む（REG_EXPAND_SZ は `RegGetValueW` が展開済みで返す）。
/// 値が無い / 読めない時は None。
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

/// 子プロセス（特に launchd 起動 daemon → repo → tmux）に渡す UTF-8 ロケールを返す。
///
/// ## なぜ必要か
///
/// launchd 自動起動の daemon は LANG が剥がれて C ロケールになり、 配下の tmux client が
/// `utf8=0` になる。 すると日本語など CJK が `_` に潰れる（CJK blackout）。 これは PATH
/// 痩せ (#498) / TERM 不在 (#630) と同根の「launchd env stripping」の三つ子の最後の一本で、
/// `vp daemon install` の plist EnvironmentVariables に LANG/LC_CTYPE を焼くことで断つ。
///
/// ## 方針
///
/// インストール時の `$LANG` が UTF-8 codeset ならユーザ設定を尊重する（例: `ja_JP.UTF-8`）。
/// 未設定 / 非 UTF-8 なら `en_US.UTF-8` に fallback する（codeset が `.UTF-8` でありさえ
/// すれば tmux は utf8=1 になる — 言語部は CJK 表示の可否に影響しない）。
pub fn utf8_locale() -> String {
    resolve_utf8_locale(std::env::var("LANG").ok().as_deref())
}

/// 純関数: LANG 候補から UTF-8 ロケールを解決する（env / fs に触れない、 test 容易）。
pub fn resolve_utf8_locale(lang: Option<&str>) -> String {
    const FALLBACK: &str = "en_US.UTF-8";
    match lang {
        Some(l) if is_utf8_locale(l) => l.to_string(),
        _ => FALLBACK.to_string(),
    }
}

/// codeset が UTF-8 か（`.UTF-8` / `.utf8`、 大文字小文字無視）。
fn is_utf8_locale(lang: &str) -> bool {
    let lower = lang.to_ascii_lowercase();
    lower.ends_with(".utf-8") || lower.ends_with(".utf8")
}

/// Claude Code のツール shell が注入する、 素の対話端末には無い env（完全一致）。
/// `NO_COLOR` は lane の claude を無彩色にし、 `GIT_EDITOR=true` は lane の `git commit` の
/// エディタを無言で素通りさせる。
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

/// 純関数: 継承 env の key 一覧から、 子プロセスに渡す前に外すべき key を返す。
///
/// daemon を Claude Code のツール shell から起動すると（Windows は LaunchAgent が無く手で
/// 起動するので起きやすい）、 その shell の env が daemon → lane → lane の claude へ継承され、
/// 色が消える / 親 session の id や messaging socket を名乗る。 lane は新しい対話端末なので、
/// 起動元が agent のツール shell だったと判定できた時（`CLAUDECODE` 継承）だけ外す。
/// 判定できない時は user 自身が置いた値（`NO_COLOR` / `CLAUDE_CODE_USE_BEDROCK` 等）として残す。
/// VP 自身が焼く `CLAUDE_CODE_*` は caller が除去の後に明示注入するので巻き込まない。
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

/// 現プロセスの env に [`agent_host_env_to_strip`] を当てた結果。
pub fn inherited_agent_host_env_to_strip() -> Vec<String> {
    let keys: Vec<String> = std::env::vars_os()
        .filter_map(|(k, _)| k.into_string().ok())
        .collect();
    agent_host_env_to_strip(keys.iter().map(String::as_str))
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── agent host env の除去 (OS 非依存) ──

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
            // 継承すると lane の claude が子 session と判定し transcript を保存しない（resume 不能）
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
        // CLAUDECODE が無い = user 自身の shell / launchd 起動。 user が意図して置いた値は触らない
        assert!(
            strip_sorted(&["NO_COLOR", "GIT_EDITOR", "CLAUDE_CODE_USE_BEDROCK", "PATH"]).is_empty()
        );
    }

    // ── OS 非依存の純粋核テスト (separator / prefixes 注入) ──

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
        // /a は base に既存 → 前置しない。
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
        // `;` 区切りで `C:\...` (colon 入り) を壊さず結合できる。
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

    // ── Unix 固有の prefix セットと区切り ──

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
        // Mac 回帰 pin: 健全な dev shell で base に既存の prefix (homebrew 等) は重複させない。
        let r = augment_path("/opt/homebrew/bin:/usr/bin", Some("/Users/x"));
        assert_eq!(
            r,
            "/Users/x/.local/bin:/Users/x/.local/share/mise/shims:/Users/x/.cargo/bin:/usr/local/bin:/opt/homebrew/bin:/usr/bin"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn augment_path_unix_builds_from_prefixes_when_base_empty() {
        // Mac 回帰 pin: base が空でも prefix だけで PATH を構築できる。
        assert_eq!(
            augment_path("", Some("/Users/x")),
            "/Users/x/.local/bin:/Users/x/.local/share/mise/shims:/Users/x/.cargo/bin:/opt/homebrew/bin:/usr/local/bin"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn augment_path_unix_all_prefixes_present_returns_base_unchanged() {
        // Mac 回帰 pin: 全 prefix が既に base にあれば base をそのまま返す (肥大化しない)。
        let base = "/Users/x/.local/bin:/Users/x/.local/share/mise/shims:/Users/x/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin";
        assert_eq!(augment_path(base, Some("/Users/x")), base);
    }

    // ── Windows 固有の prefix セットと区切り ──

    #[cfg(windows)]
    #[test]
    fn augment_path_windows_prepends_user_tool_locations() {
        // `;` 区切り、 backslash prefix、 claude native (.local\bin) / winget mise shims / cargo。
        let r = augment_path(r"C:\Windows\System32;C:\Windows", Some(r"C:\Users\x"));
        assert_eq!(
            r,
            r"C:\Users\x\.local\bin;C:\Users\x\AppData\Local\mise\shims;C:\Users\x\.cargo\bin;C:\Windows\System32;C:\Windows"
        );
    }

    #[cfg(windows)]
    #[test]
    fn augment_path_windows_without_home_returns_base() {
        // Windows は home 無しだと prefix が空 → base をそのまま返す。
        assert_eq!(augment_path(r"C:\Windows", None), r"C:\Windows");
    }

    // ── registry PATH の読み直し分を末尾に足す (純粋核は OS 非依存) ──

    /// base に無い dir だけを、base の後ろに registry の並び順で足す。base の並びは変えない。
    #[test]
    fn append_missing_dirs_appends_only_new_dirs_after_base() {
        let extra = [r"C:\Windows\System32", r"C:\Users\x\AppData\Local\agy\bin"].map(String::from);
        assert_eq!(
            append_missing_dirs(r"C:\Users\x\.cargo\bin;C:\Windows\System32", &extra, ';'),
            r"C:\Users\x\.cargo\bin;C:\Windows\System32;C:\Users\x\AppData\Local\agy\bin"
        );
    }

    /// Windows の path は大文字小文字と末尾の `\` を区別しないので、その違いだけなら同じ dir とみなす。
    /// 空要素と、extra 同士の重複も足さない。
    #[test]
    fn append_missing_dirs_ignores_case_trailing_separator_empty_and_duplicates() {
        let extra = [r"c:\windows\system32\", "", r"C:\tools", r"C:\TOOLS"].map(String::from);
        assert_eq!(
            append_missing_dirs(r"C:\Windows\System32", &extra, ';'),
            r"C:\Windows\System32;C:\tools"
        );
    }

    /// base が空なら extra だけ、extra が空なら base そのまま。
    #[test]
    fn append_missing_dirs_handles_empty_sides() {
        let extra = [r"C:\tools".to_string()];
        assert_eq!(append_missing_dirs("", &extra, ';'), r"C:\tools");
        assert_eq!(append_missing_dirs(r"C:\a", &[], ';'), r"C:\a");
    }

    /// Unix では registry が無いので、base をそのまま返す（macOS の PATH を変えない）。
    #[cfg(not(windows))]
    #[test]
    fn with_registry_path_is_identity_on_unix() {
        assert_eq!(with_registry_path("/usr/bin:/bin"), "/usr/bin:/bin");
    }

    /// 実機の registry を読む smoke: Machine PATH には必ず System32 が居て、展開済みで返る。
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

    /// 起動後に registry へ足された dir（= process PATH に無い）が、補強後の PATH の末尾に現れる。
    /// 空の base を渡せば registry の dir が全部足されるので、System32 が入ることで確かめる。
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

    // ── ロケール解決 (OS 非依存) ──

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
