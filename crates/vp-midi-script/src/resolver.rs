//! スクリプト配置の解決とパストラバーサル防御。
//!
//! 解決優先順位:
//! - `nanokontrol`（`gear_id == "nanokontrol"` または `profile_id == "nanokontrol"`）:
//!   1. `<scripts_dir>/nanokontrol2.luau`
//!   2. `<scripts_dir>/nanokontrol.luau`
//!   3. 同梱ビルトイン `builtin/nanokontrol2.luau`
//! - その他の機材（`minilab`, `zenith2`, `fgdp`, `generic:...` 等）:
//!   1. `<scripts_dir>/<gear_id>.luau` / `<scripts_dir>/<sanitized_gear_id>.luau`
//!   2. `<scripts_dir>/<profile_id>.luau` / `<scripts_dir>/<sanitized_profile_id>.luau`
//!
//! `..` やディレクトリ区切りによるパストラバーサルはすべて拒否する。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// 同梱ビルトイン `nanokontrol2.luau` の正規名。
pub const BUILTIN_NANOKONTROL2_NAME: &str = "nanokontrol2";

/// 同梱ビルトイン `nanokontrol2.luau` のソース本文。
pub const BUILTIN_NANOKONTROL2_SOURCE: &str = include_str!("../builtin/nanokontrol2.luau");

/// ユーザー設定ディレクトリ配下の既定スクリプト配置先（`~/.config/vp/midi/`）。
pub fn default_scripts_dir() -> PathBuf {
    vp_paths::vp_config_dir().join("midi")
}

/// スクリプトの由来。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptSourceKind {
    User,
    Builtin,
}

/// 解決されたスクリプトの所在。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScriptLocation {
    User(PathBuf),
    Builtin {
        name: &'static str,
        source: &'static str,
    },
}

/// 解決結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedScript {
    pub location: ScriptLocation,
}

impl ResolvedScript {
    pub fn source_kind(&self) -> ScriptSourceKind {
        match self.location {
            ScriptLocation::User(_) => ScriptSourceKind::User,
            ScriptLocation::Builtin { .. } => ScriptSourceKind::Builtin,
        }
    }

    pub fn display_path(&self) -> String {
        match &self.location {
            ScriptLocation::User(path) => path.display().to_string(),
            ScriptLocation::Builtin { name, .. } => format!("builtin:{name}.luau"),
        }
    }
}

fn is_nanokontrol_id(id: &str) -> bool {
    matches!(id, "nanokontrol" | "nanokontrol2")
}

/// 単一の安全なファイル名 stem としてそのまま使えるか（区切り・`..`・先頭ドットを禁止）。
fn is_safe_raw_stem(id: &str) -> bool {
    !id.is_empty()
        && !id.trim().is_empty()
        && !id.starts_with('.')
        && !id.contains("..")
        && !id.contains('/')
        && !id.contains('\\')
        && !id.contains(':')
        && !id.contains('\0')
        && !id.chars().any(char::is_whitespace)
}

/// 機材 ID を安全なファイル名 stem に正規化する。パストラバーサル（`..` を含む等）は `None`。
pub fn sanitize_gear_id(id: &str) -> Option<String> {
    if id.trim().is_empty() || id.contains("..") || id.contains('\0') || id.starts_with('.') {
        return None;
    }
    let sanitized: String = id
        .chars()
        .map(|c| {
            if c == ':' || c == '/' || c == '\\' || c.is_whitespace() {
                '_'
            } else {
                c
            }
        })
        .collect();
    if sanitized.is_empty()
        || sanitized.starts_with('.')
        || sanitized.contains("..")
        || sanitized.chars().all(|c| c == '_')
    {
        return None;
    }
    Some(sanitized)
}

fn push_unique(out: &mut Vec<String>, candidate: String) {
    if !out.contains(&candidate) {
        out.push(candidate);
    }
}

fn collect_stems(out: &mut Vec<String>, id: &str) {
    if id.contains("..") || id.contains('\0') || id.trim().is_empty() {
        return;
    }
    if is_nanokontrol_id(id) {
        push_unique(out, "nanokontrol2".to_string());
        push_unique(out, "nanokontrol".to_string());
        return;
    }
    if is_safe_raw_stem(id) {
        push_unique(out, id.to_string());
    }
    if let Some(sanitized) = sanitize_gear_id(id) {
        push_unique(out, sanitized);
    }
}

/// 指定機材に適用すべきスクリプトを優先順位どおりに解決する。
pub fn resolve_script(
    scripts_dir: &Path,
    gear_id: &str,
    profile_id: &str,
) -> Option<ResolvedScript> {
    let mut candidates = Vec::new();
    collect_stems(&mut candidates, gear_id);
    collect_stems(&mut candidates, profile_id);

    for stem in candidates {
        let filename = format!("{stem}.luau");
        let path = scripts_dir.join(&filename);
        // 防御的チェック: 必ず scripts_dir 直下の単一ファイル名であること
        if path.parent() != Some(scripts_dir)
            || path.file_name().and_then(|n| n.to_str()) != Some(filename.as_str())
        {
            continue;
        }
        if path.is_file() {
            return Some(ResolvedScript {
                location: ScriptLocation::User(path),
            });
        }
    }

    if is_nanokontrol_id(gear_id) || is_nanokontrol_id(profile_id) {
        return Some(ResolvedScript {
            location: ScriptLocation::Builtin {
                name: BUILTIN_NANOKONTROL2_NAME,
                source: BUILTIN_NANOKONTROL2_SOURCE,
            },
        });
    }

    None
}

/// `<scripts_dir>` 直下の `*.luau` ファイルの stem 一覧を返す（昇順）。
pub fn list_user_script_stems(scripts_dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(scripts_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("luau") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if stem.starts_with('.') || stem.is_empty() {
            continue;
        }
        out.push((stem.to_string(), path));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// 同梱ビルトインを `<scripts_dir>/<name>.luau` へ書き出す（`vp midi scripts eject` 用）。
pub fn eject_builtin(scripts_dir: &Path, name: &str, force: bool) -> Result<PathBuf, String> {
    let (canonical, source) = match name {
        "nanokontrol2" | "nanokontrol" => (BUILTIN_NANOKONTROL2_NAME, BUILTIN_NANOKONTROL2_SOURCE),
        other => {
            return Err(format!(
                "未知のビルトインスクリプトです: '{other}'（利用可能: nanokontrol2）"
            ));
        }
    };
    std::fs::create_dir_all(scripts_dir).map_err(|e| {
        format!(
            "ディレクトリを作成できません ({}): {e}",
            scripts_dir.display()
        )
    })?;
    let dest = scripts_dir.join(format!("{canonical}.luau"));
    if dest.exists() && !force {
        return Err(format!(
            "すでに存在します: {}（上書きするには --force を指定してください）",
            dest.display()
        ));
    }
    let tmp = scripts_dir.join(format!(".{canonical}.luau.tmp"));
    std::fs::write(&tmp, source)
        .map_err(|e| format!("一時ファイルへ書き込めません ({}): {e}", tmp.display()))?;
    std::fs::rename(&tmp, &dest)
        .map_err(|e| format!("ファイルを配置できません ({}): {e}", dest.display()))?;
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nanokontrol_resolution_follows_priority_order() {
        let dir = tempfile::tempdir().unwrap();
        // 1. ユーザーファイル無し → builtin
        let r = resolve_script(dir.path(), "nanokontrol", "nanokontrol").unwrap();
        assert_eq!(r.source_kind(), ScriptSourceKind::Builtin);

        // 2. nanokontrol.luau だけある → nanokontrol.luau
        let nk = dir.path().join("nanokontrol.luau");
        std::fs::write(&nk, "-- fallback").unwrap();
        let r = resolve_script(dir.path(), "nanokontrol", "nanokontrol").unwrap();
        assert_eq!(r.location, ScriptLocation::User(nk));

        // 3. nanokontrol2.luau が最優先
        let nk2 = dir.path().join("nanokontrol2.luau");
        std::fs::write(&nk2, "-- preferred").unwrap();
        let r = resolve_script(dir.path(), "nanokontrol", "nanokontrol").unwrap();
        assert_eq!(r.location, ScriptLocation::User(nk2));
    }

    #[test]
    fn generic_and_arbitrary_gear_ids_resolve_with_sanitization() {
        let dir = tempfile::tempdir().unwrap();
        let zenith = dir.path().join("zenith2.luau");
        std::fs::write(&zenith, "-- zenith2").unwrap();
        assert_eq!(
            resolve_script(dir.path(), "zenith2", "zenith2")
                .unwrap()
                .location,
            ScriptLocation::User(zenith)
        );

        let generic = dir.path().join("generic_foo_bar.luau");
        std::fs::write(&generic, "-- generic").unwrap();
        assert_eq!(
            resolve_script(dir.path(), "generic:foo bar", "generic")
                .unwrap()
                .location,
            ScriptLocation::User(generic)
        );

        // 未配置の既存機材（roto / lpd8 / xtouch）はビルトインを持たない
        assert!(resolve_script(dir.path(), "roto", "roto").is_none());
        assert!(resolve_script(dir.path(), "lpd8", "lpd8").is_none());
        assert!(resolve_script(dir.path(), "xtouch", "xtouch").is_none());
    }

    #[test]
    fn rejects_path_traversal_attempts() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().parent().unwrap().join("evil.luau");
        let _ = std::fs::write(&outside, "-- evil");

        for bad in [
            "../evil",
            "..\\evil",
            "foo/../bar",
            "..",
            ".",
            "",
            "   ",
            "generic:../evil",
        ] {
            assert_eq!(sanitize_gear_id(bad), None, "must reject {bad:?}");
            assert!(
                resolve_script(dir.path(), bad, bad).is_none(),
                "must not resolve {bad:?}"
            );
        }
        let _ = std::fs::remove_file(outside);
    }

    #[test]
    fn eject_writes_builtin_and_respects_force_flag() {
        let dir = tempfile::tempdir().unwrap();
        let out = eject_builtin(dir.path(), "nanokontrol2", false).unwrap();
        assert_eq!(out, dir.path().join("nanokontrol2.luau"));
        assert_eq!(
            std::fs::read_to_string(&out).unwrap(),
            BUILTIN_NANOKONTROL2_SOURCE
        );
        // 既存ファイルは force=false で拒否
        assert!(eject_builtin(dir.path(), "nanokontrol2", false).is_err());
        // force=true で上書き成功
        std::fs::write(&out, "-- modified").unwrap();
        eject_builtin(dir.path(), "nanokontrol2", true).unwrap();
        assert_eq!(
            std::fs::read_to_string(&out).unwrap(),
            BUILTIN_NANOKONTROL2_SOURCE
        );
        // 未知ビルトインはエラー
        assert!(eject_builtin(dir.path(), "unknown", false).is_err());
    }
}
