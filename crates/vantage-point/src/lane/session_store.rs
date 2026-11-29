//! engine session id 永続の共通機構（cc_session / codex_session の共通核）
//!
//! engine が増えるたびに「state file への record / last / clear + injection 防壁」が
//! 複製されていた（claude → codex で 2 枚目）。差分は **dir 名と id 検証関数の 2 点だけ**
//! なので、それをパラメータ化した [`SessionStore`] に畳む。各 engine module
//! （`cc_session` / `codex_session`）は自分の `STORE` 定数と検証関数、
//! engine 固有の操作（claude の transcript 探索）だけを持つ。
//!
//! 共通の設計原則（全 engine で不変、doc 37 §1「engine = session 束縛」の物理面）:
//! - **書き読み両側で同じ検証**: state file は常に正規形（壊れた値を `--resume` に渡さない
//!   + shell single-quote 埋め込みの injection 防壁）
//! - **形式外は書かずに Ok**: 既存の正常な記録を壊れた値で上書きしない（silent 退化防止）
//! - **未記録の clear は no-op**: 二重 fresh を Err にしない
//! - 置き場: `vp_state_dir()/<dir>/<repo>__<lane>`（1 lane 1 file 1 行 = id）

use std::path::{Path, PathBuf};

/// engine session id の state file 束（1 engine = 1 定数）。
pub(crate) struct SessionStore {
    /// `vp_state_dir()` 配下の subdirectory 名（例: `"cc_sessions"`）。
    dir: &'static str,
    /// id の正規形検証。書き込み・読み出しの両側で使う。
    validate: fn(&str) -> bool,
}

impl SessionStore {
    pub(crate) const fn new(dir: &'static str, validate: fn(&str) -> bool) -> Self {
        Self { dir, validate }
    }

    /// state base dir 配下の session file path（純関数、テスト用に base 注入）。
    pub(crate) fn file_in(&self, base: &Path, repo: &str, lane: &str) -> PathBuf {
        base.join(self.dir)
            .join(format!("{}__{}", sanitize(repo), sanitize(lane)))
    }

    /// id を記録する（上書き、1 行）。形式外は**書かずに** Ok。
    pub(crate) fn record_in(
        &self,
        base: &Path,
        repo: &str,
        lane: &str,
        id: &str,
    ) -> std::io::Result<()> {
        if !(self.validate)(id) {
            return Ok(());
        }
        let path = self.file_in(base, repo, lane);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, id)
    }

    /// 最後に記録された id を返す。無い / 空 / 形式外は None。
    pub(crate) fn last_in(&self, base: &Path, repo: &str, lane: &str) -> Option<String> {
        let raw = std::fs::read_to_string(self.file_in(base, repo, lane)).ok()?;
        let trimmed = raw.trim();
        if !(self.validate)(trimmed) {
            return None;
        }
        Some(trimmed.to_string())
    }

    /// 記録を消す（未記録なら no-op）。「素の新規 session」（= fresh）の state 側表現。
    pub(crate) fn clear_in(&self, base: &Path, repo: &str, lane: &str) -> std::io::Result<()> {
        match std::fs::remove_file(self.file_in(base, repo, lane)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            r => r,
        }
    }
}

/// file 名に使えない文字を潰す。separator (`/` `\`) と `.` を `-` に置換 —
/// `__` 結合後も単一 path segment なので join での traversal は元々起きないが、
/// `..` を残さない方が読み手に安全性が自明。
pub(crate) fn sanitize(part: &str) -> String {
    part.chars()
        .map(|c| {
            if c == '/' || c == '\\' || c == '.' {
                '-'
            } else {
                c
            }
        })
        .collect()
}

/// CLI 実行パスの明示解決（launchd 起動 daemon の細い PATH 対策、`conversation::host` の `get_claude_cli_path` と同根）。
///
/// daemon は launchd 起動だと PATH が細く、Rust から直接 exec する経路（codex app-server の
/// 常駐 spawn 等）は login shell を経由しない（slot の login shell 注入は tui にだけ効く）。
///
/// 1. 現在の PATH で当たればそれ（unix は `which`、Windows は [`find_windows_executable`] に
///    registry の Machine / User PATH の読み直し分を足して探す）
/// 2. `well_known`（インストール先の定番）に実在するものがあればそれ
/// 3. どちらも無ければ素の name（PATH に委ねる）
pub(crate) fn resolve_cli(name: &str, well_known: &[PathBuf]) -> String {
    if let Some(path) = find_on_path(name) {
        return path;
    }
    for cand in well_known {
        if cand.exists() {
            return cand.to_string_lossy().into_owned();
        }
    }
    name.to_string()
}

#[cfg(not(windows))]
fn find_on_path(name: &str) -> Option<String> {
    let output = std::process::Command::new("which")
        .arg(name)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let path = String::from_utf8(output.stdout).ok()?;
    let path = path.trim();
    (!path.is_empty()).then(|| path.to_string())
}

// Windows で `which` を叩くと Git 付属のものが `/c/Users/...` 形式を返し、そのままでは spawn できない。
//
// Windows の環境変数は「プロセス起動時の写し」なので、daemon 起動後に入れた CLI（installer が
// User PATH に足す。例: agy の `%LOCALAPPDATA%\agy\bin`）は daemon の PATH に現れない。
// そこで process PATH で外れた分を、registry の Machine / User PATH を読み直して補う
// （daemon 再起動なしで拾える。2026-11-29、agy の `program not found` で踏んだ）。
#[cfg(windows)]
fn find_on_path(name: &str) -> Option<String> {
    let process = std::env::var_os("PATH");
    let machine = registry_path(RegistryScope::Machine);
    let user = registry_path(RegistryScope::User);
    let dirs = candidate_dirs(process.as_deref(), machine.as_deref(), user.as_deref());
    find_windows_executable(name, dirs).map(|p| p.to_string_lossy().into_owned())
}

/// 探索する dir の並びを組む純粋関数: process PATH → Machine → User（Windows が PATH を
/// 合成する順と同じ）。空要素と重複（完全一致での比較。大文字小文字や末尾 `\` の違いは別物扱いで、
/// 同じ dir を二度見るだけで害はない）は落とす。registry 側は常に `;` 区切り。
#[cfg_attr(not(windows), allow(dead_code))]
fn candidate_dirs(
    process: Option<&std::ffi::OsStr>,
    machine: Option<&str>,
    user: Option<&str>,
) -> Vec<PathBuf> {
    let process_dirs = process.into_iter().flat_map(std::env::split_paths);
    let registry_dirs = [machine, user]
        .into_iter()
        .flatten()
        .flat_map(|s| s.split(';'))
        .map(PathBuf::from);
    let mut dirs: Vec<PathBuf> = Vec::new();
    for dir in process_dirs.chain(registry_dirs) {
        if !dir.as_os_str().is_empty() && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// registry 上の PATH の置き場。
#[cfg(windows)]
#[derive(Clone, Copy)]
enum RegistryScope {
    /// `HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment`
    Machine,
    /// `HKCU\Environment`
    User,
}

/// registry から PATH を読む（REG_EXPAND_SZ は `RegGetValueW` が展開済みで返す）。
/// 値が無い / 読めない時は None — 呼び手は process PATH だけで続行する。
#[cfg(windows)]
fn registry_path(scope: RegistryScope) -> Option<String> {
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{
        HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW,
    };
    use windows::core::w;

    let (hkey, subkey) = match scope {
        RegistryScope::Machine => (
            HKEY_LOCAL_MACHINE,
            w!(r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment"),
        ),
        RegistryScope::User => (HKEY_CURRENT_USER, w!("Environment")),
    };
    // 1 回目で必要 byte 数を測り、2 回目で読む。間に値が伸びたら ERROR_MORE_DATA で None
    // （次の探索で読み直されるので retry はしない）。
    let mut bytes: u32 = 0;
    // SAFETY: data ptr は None（サイズ問い合わせのみ）、bytes は有効な u32 を指す。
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
    // SAFETY: buf は bytes byte 以上の書き込み可能領域、bytes はその容量を表す。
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

/// `dirs` を順に見て `<name>.exe` / `.cmd` / `.bat` の最初の実在を返す。
/// 拡張子なしの同名（npm global の sh script）は Windows では spawn できないので見ない。
#[cfg_attr(not(windows), allow(dead_code))]
fn find_windows_executable(name: &str, dirs: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    dirs.into_iter().find_map(|dir| {
        ["exe", "cmd", "bat"]
            .iter()
            .map(|ext| dir.join(format!("{name}.{ext}")))
            .find(|p| p.is_file())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// テスト用の代表 store（検証規則は英数 + ハイフン）。
    fn valid(id: &str) -> bool {
        !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    }
    const STORE: SessionStore = SessionStore::new("test_sessions", valid);

    #[test]
    fn file_name_sanitizes_repo_and_lane() {
        let p = STORE.file_in(Path::new("/base"), "creo.memories", "root");
        assert_eq!(p, Path::new("/base/test_sessions/creo-memories__root"));
        let p = STORE.file_in(Path::new("/base"), "a/b", "../evil");
        assert_eq!(p, Path::new("/base/test_sessions/a-b__---evil"));
    }

    #[test]
    fn record_rejects_invalid_id() {
        // 形式外は書かない — 既存の正常な記録を壊れた値で上書きしない。
        let tmp = tempfile::tempdir().expect("tempdir");
        STORE
            .record_in(tmp.path(), "vp", "root", "good-id")
            .expect("record");
        STORE
            .record_in(tmp.path(), "vp", "root", "")
            .expect("空は no-op");
        STORE
            .record_in(tmp.path(), "vp", "root", "bad id'; rm")
            .expect("形式外は no-op");
        assert_eq!(
            STORE.last_in(tmp.path(), "vp", "root").as_deref(),
            Some("good-id"),
            "正常な記録が保持される"
        );
    }

    #[test]
    fn clear_removes_record_and_is_idempotent() {
        let tmp = tempfile::tempdir().expect("tempdir");
        STORE
            .record_in(tmp.path(), "vp", "root", "old-id")
            .expect("record");
        STORE.clear_in(tmp.path(), "vp", "root").expect("clear");
        assert_eq!(STORE.last_in(tmp.path(), "vp", "root"), None);
        // 未記録 lane の clear は no-op（二重 fresh を Err にしない）。
        STORE
            .clear_in(tmp.path(), "vp", "root")
            .expect("未記録の clear は Ok");
        // 他 lane の記録は巻き添えにしない。
        STORE
            .record_in(tmp.path(), "vp", "sub-a", "keep-id")
            .expect("record");
        STORE.clear_in(tmp.path(), "vp", "root").expect("clear");
        assert_eq!(
            STORE.last_in(tmp.path(), "vp", "sub-a").as_deref(),
            Some("keep-id")
        );
    }

    #[test]
    fn record_and_last_roundtrip() {
        let tmp = tempfile::tempdir().expect("tempdir");
        STORE
            .record_in(tmp.path(), "vp", "root", "0196-id")
            .expect("record");
        assert_eq!(
            STORE.last_in(tmp.path(), "vp", "root").as_deref(),
            Some("0196-id")
        );
        assert_eq!(STORE.last_in(tmp.path(), "vp", "w1"), None);
        // 上書き（最新が勝つ）。
        STORE
            .record_in(tmp.path(), "vp", "root", "newer-id")
            .expect("record 2");
        assert_eq!(
            STORE.last_in(tmp.path(), "vp", "root").as_deref(),
            Some("newer-id")
        );
    }

    #[test]
    fn last_rejects_garbage() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("test_sessions");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("vp__root"), "  \n").unwrap();
        assert_eq!(STORE.last_in(tmp.path(), "vp", "root"), None);
        std::fs::write(dir.join("vp__root"), "abc'; rm -rf /'").unwrap();
        assert_eq!(STORE.last_in(tmp.path(), "vp", "root"), None);
        std::fs::write(dir.join("vp__root"), "0196-abc\n").unwrap();
        assert_eq!(
            STORE.last_in(tmp.path(), "vp", "root").as_deref(),
            Some("0196-abc")
        );
    }

    #[test]
    fn resolve_cli_falls_back_to_bare_name() {
        // which でも well-known でも見つからない → 素の name（PATH 委ね）。
        let got = resolve_cli(
            "definitely-not-a-real-cli-név",
            &[PathBuf::from("/nonexistent/xyz")],
        );
        assert_eq!(got, "definitely-not-a-real-cli-név");
    }

    /// Windows の PATH 探索: npm global が並べる拡張子なし sh script は spawn できないので飛ばし、
    /// 先に並ぶ dir の実行可能拡張子を取る。
    #[test]
    fn windows_path_search_skips_extensionless_and_keeps_path_order() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let npm = tmp.path().join("npm");
        let later = tmp.path().join("later");
        std::fs::create_dir_all(&npm).unwrap();
        std::fs::create_dir_all(&later).unwrap();
        std::fs::write(npm.join("codex"), "").unwrap();
        std::fs::write(npm.join("codex.cmd"), "").unwrap();
        std::fs::write(later.join("codex.exe"), "").unwrap();

        let got = find_windows_executable("codex", [npm.clone(), later.clone()]);
        assert_eq!(got, Some(npm.join("codex.cmd")));
        let got = find_windows_executable("codex", [tmp.path().join("missing"), later.clone()]);
        assert_eq!(got, Some(later.join("codex.exe")));
        assert_eq!(find_windows_executable("grok", [npm, later]), None);
    }

    /// daemon 起動後に入れた CLI（User PATH だけに居る）も、registry の読み直し分で拾える。
    /// 並びは「process PATH → Machine → User」で、process 側が先に当たればそちらを取る。
    #[test]
    fn windows_candidate_dirs_appends_fresh_registry_path_after_process_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let process = tmp.path().join("process");
        let machine = tmp.path().join("machine");
        let user = tmp.path().join("user");
        for d in [&process, &machine, &user] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(user.join("agy.exe"), "").unwrap();

        let process_path = std::env::join_paths([&process]).unwrap();
        let machine_path = machine.to_string_lossy().into_owned();
        let user_path = user.to_string_lossy().into_owned();
        let dirs = candidate_dirs(
            Some(process_path.as_os_str()),
            Some(&machine_path),
            Some(&user_path),
        );
        assert_eq!(dirs, vec![process.clone(), machine.clone(), user.clone()]);
        assert_eq!(
            find_windows_executable("agy", dirs),
            Some(user.join("agy.exe"))
        );

        // process PATH に既に居るなら、そちらが先（従来の挙動を変えない）。
        std::fs::write(process.join("agy.exe"), "").unwrap();
        let dirs = candidate_dirs(
            Some(process_path.as_os_str()),
            Some(&machine_path),
            Some(&user_path),
        );
        assert_eq!(
            find_windows_executable("agy", dirs),
            Some(process.join("agy.exe"))
        );
    }

    /// registry 側の重複 / 空要素は落とし、process PATH と同じ dir を二度見ない。
    #[test]
    fn windows_candidate_dirs_skips_empty_and_duplicate_entries() {
        // drive letter の `:` は unix の PATH 区切りと衝突するので、両 OS で同義な `/x` を使う。
        let process_path = std::env::join_paths(["/a", "/b"]).unwrap();
        let dirs = candidate_dirs(
            Some(process_path.as_os_str()),
            Some("/b;;/c"),
            Some("/c;/d;"),
        );
        assert_eq!(dirs, ["/a", "/b", "/c", "/d"].map(PathBuf::from).to_vec());
        // registry が読めない（None）時は process PATH だけ。
        assert_eq!(
            candidate_dirs(Some(process_path.as_os_str()), None, None),
            ["/a", "/b"].map(PathBuf::from).to_vec()
        );
    }

    /// 実機の registry を読む smoke: Machine PATH には必ず System32 が居る。
    #[cfg(windows)]
    #[test]
    fn windows_registry_machine_path_is_readable() {
        let machine = registry_path(RegistryScope::Machine).expect("Machine PATH が読めない");
        assert!(
            machine.to_ascii_lowercase().contains("system32"),
            "System32 が無い: {machine}"
        );
        // REG_EXPAND_SZ は展開済みで返る（`%SystemRoot%` のまま残らない）。
        assert!(
            !machine.contains('%'),
            "未展開の変数が残っている: {machine}"
        );
    }
}
