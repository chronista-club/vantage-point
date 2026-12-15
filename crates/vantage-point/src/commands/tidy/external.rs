//! chronista-style plugin の `repo-hygiene` / `git-sweep` を呼ぶ口。
//!
//! 規則（何を指摘するか・どの branch を畳むか）は plugin が正本。VP は実バイナリを探して呼び、
//! JSON を描くだけで、同じ規則を書き直さない。plugin が無い環境では skip して VP の項目だけ回す。

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub(crate) const REPO_HYGIENE: &str = "repo-hygiene";
pub(crate) const GIT_SWEEP: &str = "git-sweep";

pub(crate) const LEAKY_GIT_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_PREFIX",
    "GIT_CONFIG_PARAMETERS",
    "GIT_OBJECT_DIRECTORY",
    "GIT_COMMON_DIR",
];

/// 探す順: PATH → `~/.claude/plugins/cache/*/chronista-style/<最新版>/bin/` → `~/repos/plugin-chronista-style/bin/`。
pub(crate) fn resolve_tool(
    name: &str,
    path_var: Option<&OsStr>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(paths) = path_var {
        for dir in std::env::split_paths(paths) {
            let cand = dir.join(name);
            if is_executable(&cand) {
                return Some(cand);
            }
        }
    }
    let home = home?;
    if let Some(found) = latest_plugin_cache_bin(&home.join(".claude/plugins/cache"), name) {
        return Some(found);
    }
    let checkout = home.join("repos/plugin-chronista-style/bin").join(name);
    is_executable(&checkout).then_some(checkout)
}

fn latest_plugin_cache_bin(cache: &Path, name: &str) -> Option<PathBuf> {
    let mut best: Option<(Vec<u64>, PathBuf)> = None;
    for marketplace in std::fs::read_dir(cache).ok()?.flatten() {
        let Ok(versions) = std::fs::read_dir(marketplace.path().join("chronista-style")) else {
            continue;
        };
        for v in versions.flatten() {
            let cand = v.path().join("bin").join(name);
            if !is_executable(&cand) {
                continue;
            }
            let key = version_key(&v.file_name().to_string_lossy());
            if best.as_ref().is_none_or(|(k, _)| key > *k) {
                best = Some((key, cand));
            }
        }
    }
    best.map(|(_, p)| p)
}

// "0.38.0" → [0, 38, 0]。数字で比べないと "0.9.0" が "0.38.0" より新しく見える。
fn version_key(v: &str) -> Vec<u64> {
    v.split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .map(|s| s.parse().unwrap_or(0))
        .collect()
}

fn is_executable(p: &Path) -> bool {
    let Ok(md) = std::fs::metadata(p) else {
        return false;
    };
    if !md.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        md.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// plugin を呼んだ結果。描く側は status で分岐する。
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum External<T> {
    Ok { data: T },
    Skipped { reason: String },
    Failed { reason: String },
}

// --- repo-hygiene --json の形（plugin-chronista-style bin/repo-hygiene の main） ---

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct HygieneReport {
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub root: String,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default)]
    pub agent_docs: serde_json::Value,
    #[serde(default)]
    pub summary: HygieneSummary,
    #[serde(default)]
    pub findings: Vec<HygieneFinding>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub(crate) struct HygieneSummary {
    #[serde(default)]
    pub total: usize,
    #[serde(default)]
    pub by_category: std::collections::BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct HygieneFinding {
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub detail: String,
}

// --- git-sweep --json の形（branch-step の cmd_sweep） ---

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct SweepReport {
    #[serde(default)]
    pub trunk: String,
    #[serde(default)]
    pub applied: bool,
    #[serde(default)]
    pub candidates: Vec<SweepItem>,
    #[serde(default)]
    pub skipped: Vec<SweepItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct SweepItem {
    #[serde(default)]
    pub branch: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub worktree: String,
}

/// 実行した結果の生の形（テストで差し替えられるよう、プロセス起動と解釈を分ける）。
#[derive(Debug, Clone)]
pub(crate) struct RawRun {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

pub(crate) fn run_tool(bin: &Path, args: &[&str], cwd: &Path) -> Result<RawRun, String> {
    let mut cmd = std::process::Command::new(bin);
    for k in LEAKY_GIT_ENV {
        cmd.env_remove(k);
    }
    let out = cmd
        .args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("{} を起動できません: {e}", bin.display()))?;
    Ok(RawRun {
        success: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

pub(crate) fn interpret_hygiene(raw: Result<RawRun, String>) -> External<HygieneReport> {
    match raw {
        Err(reason) => External::Failed { reason },
        Ok(r) if !r.success => External::Failed {
            reason: first_line(&r.stderr),
        },
        Ok(r) => match serde_json::from_str(r.stdout.trim()) {
            Ok(data) => External::Ok { data },
            Err(e) => External::Failed {
                reason: format!("repo-hygiene の JSON を読めません: {e}"),
            },
        },
    }
}

// branch-step を導入していない repo では sweep は動かない（plugin の require_installed が断る）。
// それは失敗ではなく「この repo は規約の外」なので skip として描く。
const SWEEP_NOT_INSTALLED: &str = "branch-step を導入していません";

pub(crate) fn interpret_sweep(raw: Result<RawRun, String>) -> External<SweepReport> {
    match raw {
        Err(reason) => External::Failed { reason },
        Ok(r) if !r.success && r.stderr.contains(SWEEP_NOT_INSTALLED) => External::Skipped {
            reason: first_line(&r.stderr),
        },
        Ok(r) if !r.success => External::Failed {
            reason: first_line(&r.stderr),
        },
        Ok(r) => match serde_json::from_str(r.stdout.trim()) {
            Ok(data) => External::Ok { data },
            Err(e) => External::Failed {
                reason: format!("git-sweep の JSON を読めません: {e}"),
            },
        },
    }
}

fn first_line(s: &str) -> String {
    let line = s
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    if line.is_empty() {
        "終了コードが 0 以外（stderr なし）".to_string()
    } else {
        line.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exe(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn resolve_prefers_path_then_newest_plugin_cache_then_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let bin = tmp.path().join("bin");
        let cache = home.join(".claude/plugins/cache/chronista-plugins/chronista-style");
        exe(&cache.join("0.9.0/bin/repo-hygiene"));
        exe(&cache.join("0.38.0/bin/repo-hygiene"));
        exe(&home.join("repos/plugin-chronista-style/bin/repo-hygiene"));

        assert_eq!(
            resolve_tool(REPO_HYGIENE, None, Some(&home)),
            Some(cache.join("0.38.0/bin/repo-hygiene")),
            "cache は数字の大小で最新を選ぶ（0.38.0 > 0.9.0）"
        );

        exe(&bin.join("repo-hygiene"));
        let path = std::env::join_paths([bin.clone()]).unwrap();
        assert_eq!(
            resolve_tool(REPO_HYGIENE, Some(&path), Some(&home)),
            Some(bin.join("repo-hygiene")),
            "PATH にあればそれを使う（plugin が有効な session は PATH に bin/ が入る）"
        );

        std::fs::remove_dir_all(home.join(".claude")).unwrap();
        assert_eq!(
            resolve_tool(REPO_HYGIENE, None, Some(&home)),
            Some(home.join("repos/plugin-chronista-style/bin/repo-hygiene")),
            "cache が無ければ手元の checkout"
        );
    }

    #[test]
    fn resolve_returns_none_when_plugin_is_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let empty = std::env::join_paths([tmp.path().join("nothing")]).unwrap();
        assert_eq!(
            resolve_tool(GIT_SWEEP, Some(&empty), Some(tmp.path())),
            None
        );
        assert_eq!(resolve_tool(GIT_SWEEP, None, None), None);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_ignores_non_executable_files() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("git-sweep"), "not executable").unwrap();
        let path = std::env::join_paths([bin]).unwrap();
        assert_eq!(resolve_tool(GIT_SWEEP, Some(&path), None), None);
    }

    fn ok(stdout: &str) -> Result<RawRun, String> {
        Ok(RawRun {
            success: true,
            stdout: stdout.to_string(),
            stderr: String::new(),
        })
    }

    fn fail(stderr: &str) -> Result<RawRun, String> {
        Ok(RawRun {
            success: false,
            stdout: String::new(),
            stderr: stderr.to_string(),
        })
    }

    // plugin-chronista-style v0.38.0 の bin/repo-hygiene --json が実際に出す形。
    const HYGIENE_JSON: &str = r#"{"repo":"vp","root":"/r/vp","elapsed_ms":42,"agent_docs":{"AGENTS.md":{"lines":10,"bytes":300}},"summary":{"total":2,"by_category":{"scratch":1,"worktree":1}},"findings":[{"category":"scratch","code":"vp_clutter","path":".vp/x.log","detail":"d"},{"category":"worktree","code":"prunable_worktree","path":"/gone","detail":"d"}]}"#;

    #[test]
    fn hygiene_json_is_read_as_is() {
        let External::Ok { data } = interpret_hygiene(ok(HYGIENE_JSON)) else {
            panic!("読めるはず");
        };
        assert_eq!(data.repo, "vp");
        assert_eq!(data.summary.total, 2);
        assert_eq!(data.summary.by_category["scratch"], 1);
        assert_eq!(data.findings[0].code, "vp_clutter");
        assert_eq!(data.findings[1].path, "/gone");
    }

    // branch-step cmd_sweep の printf が実際に出す形。
    const SWEEP_JSON: &str = r#"{"trunk":"nightly","applied":false,"candidates":[{"branch":"wip/a","reason":"squash-merged","worktree":"/r/.vp/lanes/a"}],"skipped":[{"branch":"review/b","reason":"dirty-worktree","worktree":"/r/.vp/lanes/b"}]}"#;

    #[test]
    fn sweep_json_is_read_as_is() {
        let External::Ok { data } = interpret_sweep(ok(SWEEP_JSON)) else {
            panic!("読めるはず");
        };
        assert_eq!(data.trunk, "nightly");
        assert!(!data.applied);
        assert_eq!(data.candidates[0].reason, "squash-merged");
        assert_eq!(data.skipped[0].worktree, "/r/.vp/lanes/b");
    }

    #[test]
    fn sweep_in_repo_without_branch_step_is_skipped_not_failed() {
        let r = interpret_sweep(fail(
            "branch-step: この repo は branch-step を導入していません。使うなら先に: branch-step install\n",
        ));
        assert!(matches!(r, External::Skipped { .. }), "{r:?}");

        let r = interpret_sweep(fail(
            "branch-step: origin の fetch --prune に失敗しました\n",
        ));
        assert!(
            matches!(&r, External::Failed { reason } if reason.contains("fetch")),
            "それ以外の失敗は失敗として出す: {r:?}"
        );
    }

    #[test]
    fn broken_json_and_spawn_errors_are_failures() {
        assert!(matches!(
            interpret_hygiene(ok("not json")),
            External::Failed { .. }
        ));
        assert!(matches!(
            interpret_hygiene(Err("起動できません".into())),
            External::Failed { .. }
        ));
        assert!(matches!(interpret_sweep(ok("{")), External::Failed { .. }));
    }

    #[test]
    fn external_serializes_with_status_tag() {
        let v = serde_json::to_value(External::<SweepReport>::Skipped {
            reason: "plugin 未導入".into(),
        })
        .unwrap();
        assert_eq!(v["status"], "skipped");
        assert_eq!(v["reason"], "plugin 未導入");
    }
}
