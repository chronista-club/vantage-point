use std::path::{Path, PathBuf};

pub(crate) struct SessionStore {
    dir: &'static str,
    validate: fn(&str) -> bool,
}

impl SessionStore {
    pub(crate) const fn new(dir: &'static str, validate: fn(&str) -> bool) -> Self {
        Self { dir, validate }
    }

    pub(crate) fn file_in(&self, base: &Path, repo: &str, lane: &str) -> PathBuf {
        base.join(self.dir)
            .join(format!("{}__{}", sanitize(repo), sanitize(lane)))
    }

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

    pub(crate) fn last_in(&self, base: &Path, repo: &str, lane: &str) -> Option<String> {
        let raw = std::fs::read_to_string(self.file_in(base, repo, lane)).ok()?;
        let trimmed = raw.trim();
        if !(self.validate)(trimmed) {
            return None;
        }
        Some(trimmed.to_string())
    }

    pub(crate) fn clear_in(&self, base: &Path, repo: &str, lane: &str) -> std::io::Result<()> {
        match std::fs::remove_file(self.file_in(base, repo, lane)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            r => r,
        }
    }
}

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

// launchd の PATH は細く、直接 exec する chat engine には TUI の login shell 補強が効かない。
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

// Windows の which は Git の /c/... を返すことがあり、そのままでは spawn できない。
// 起動後に追加された CLI も見つけるため、registry の PATH を補う。
#[cfg(windows)]
fn find_on_path(name: &str) -> Option<String> {
    let base = std::env::var("PATH").unwrap_or_default();
    let path = vp_paths::spawn_env::with_registry_path(&base);
    find_windows_executable(name, std::env::split_paths(&path))
        .map(|p| p.to_string_lossy().into_owned())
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
        STORE
            .clear_in(tmp.path(), "vp", "root")
            .expect("未記録の clear は Ok");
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
        let got = resolve_cli(
            "definitely-not-a-real-cli-név",
            &[PathBuf::from("/nonexistent/xyz")],
        );
        assert_eq!(got, "definitely-not-a-real-cli-név");
    }

    // Windows では npm の拡張子なし sh script を spawn できないため、実行可能な拡張子を探す。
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
}
