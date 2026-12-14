//! 明示定義された chain だけを集める（mise tasks は自動で取り込まない）。
//!
//! 置き場は 3 つ:
//! - `.vp.kdl` の `chain "<repo 相対 path>.luau"`（Git 管理。repo の皆で共有する）
//! - `.vp/chains/*.luau` / `.vp/tasks/*.luau`（gitignore された `.vp/` の中。その checkout だけの定義）
//!
//! 同じ id があればローカル（`.vp/`）を優先する。読めない・評価できない・検証に落ちた定義は黙って捨てず、
//! [`ChainLoadEntry::Broken`] として返す（R-Peek と CLI で設定ミスにすぐ気づけるように）。

use std::path::Path;

use vp_paths::manifest::{self, ManifestError};

use crate::spec::{ChainSpec, SpecCtx, compile_chain_spec, default_id_from_stem};

/// ローカル定義の置き場（repo 相対）。順に走査する。
pub const LOCAL_CHAIN_DIRS: &[&str] = &[".vp/chains", ".vp/tasks"];

/// 1 ディレクトリから読む `.luau` の数の上限。
const MAX_LOCAL_FILES: usize = 64;

/// 定義の出どころ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainOrigin {
    /// `.vp.kdl` の `chain` node。
    Manifest,
    /// `.vp/chains` / `.vp/tasks`。
    Local,
}

impl ChainOrigin {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Manifest => ".vp.kdl",
            Self::Local => "local",
        }
    }
}

/// 発見した定義 1 件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChainLoadEntry {
    Ready {
        /// repo 相対 path。
        path: String,
        origin: ChainOrigin,
        spec: ChainSpec,
    },
    Broken {
        path: String,
        error: String,
    },
}

impl ChainLoadEntry {
    #[must_use]
    pub fn path(&self) -> &str {
        match self {
            Self::Ready { path, .. } | Self::Broken { path, .. } => path,
        }
    }

    #[must_use]
    pub fn spec(&self) -> Option<&ChainSpec> {
        match self {
            Self::Ready { spec, .. } => Some(spec),
            Self::Broken { .. } => None,
        }
    }
}

/// id で ready な定義を引く。
#[must_use]
pub fn find_chain<'a>(entries: &'a [ChainLoadEntry], id: &str) -> Option<&'a ChainSpec> {
    entries
        .iter()
        .filter_map(ChainLoadEntry::spec)
        .find(|s| s.id == id)
}

// ── calculations ─────────────────────────────────────────────────────────────────────────────

/// 評価済みの 2 系統を、ローカル優先で 1 列にまとめる（calculation）。
///
/// - 並びは「manifest を書いた順 → ローカルを path 順」（決定論的）
/// - ローカルと同じ id の manifest 定義は落とす（ローカルで上書きしている）
/// - 同じ系統の中で id が重複したら、2 本目以降を Broken にする
#[must_use]
pub fn merge_entries(
    manifest_entries: Vec<ChainLoadEntry>,
    local_entries: Vec<ChainLoadEntry>,
) -> Vec<ChainLoadEntry> {
    let dedupe = |entries: Vec<ChainLoadEntry>| -> Vec<ChainLoadEntry> {
        let mut seen: Vec<String> = Vec::new();
        entries
            .into_iter()
            .map(|e| match e {
                ChainLoadEntry::Ready { path, origin, spec } => {
                    if seen.contains(&spec.id) {
                        ChainLoadEntry::Broken {
                            error: format!("id '{}' が重複（先に読んだ定義を使う）", spec.id),
                            path,
                        }
                    } else {
                        seen.push(spec.id.clone());
                        ChainLoadEntry::Ready { path, origin, spec }
                    }
                }
                broken => broken,
            })
            .collect()
    };
    let local = dedupe(local_entries);
    let local_ids: Vec<&str> = local
        .iter()
        .filter_map(ChainLoadEntry::spec)
        .map(|s| s.id.as_str())
        .collect();
    let manifest: Vec<ChainLoadEntry> = dedupe(manifest_entries)
        .into_iter()
        .filter(|e| e.spec().is_none_or(|s| !local_ids.contains(&s.id.as_str())))
        .collect();
    manifest.into_iter().chain(local).collect()
}

// ── actions ──────────────────────────────────────────────────────────────────────────────────

/// repo 相対 path の `.luau` を（repo の外へ逃げていないか確かめてから）読んで評価する。
fn load_one(repo_root: &Path, rel: &str, origin: ChainOrigin, ctx: &SpecCtx) -> ChainLoadEntry {
    let broken = |error: String| ChainLoadEntry::Broken {
        path: rel.to_string(),
        error,
    };
    let real = match manifest::resolve_jailed(repo_root, rel, "chain") {
        Ok(p) => p,
        Err(e) => return broken(e.to_string()),
    };
    // open より先に種別を見る（FIFO / device で読み込みが終わらない、を防ぐ）
    let meta = match std::fs::metadata(&real) {
        Ok(m) => m,
        Err(e) => return broken(format!("読めない: {e}")),
    };
    if !meta.is_file() {
        return broken("通常のファイルではない".to_string());
    }
    if meta.len() > crate::spec::MAX_SCRIPT_BYTES as u64 {
        return broken(format!(
            "script が大きすぎる（{} bytes、上限 {}）",
            meta.len(),
            crate::spec::MAX_SCRIPT_BYTES
        ));
    }
    let source = match std::fs::read_to_string(&real) {
        Ok(s) => s,
        Err(e) => return broken(format!("読めない: {e}")),
    };
    let stem = Path::new(rel)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("chain");
    match compile_chain_spec(rel, &source, &default_id_from_stem(stem), ctx) {
        Ok(spec) => ChainLoadEntry::Ready {
            path: rel.to_string(),
            origin,
            spec,
        },
        Err(e) => broken(e),
    }
}

/// `.vp/chains` / `.vp/tasks` 直下の `.luau` を path 順に並べる（repo 相対）。
fn local_paths(repo_root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for dir in LOCAL_CHAIN_DIRS {
        let Ok(rd) = std::fs::read_dir(repo_root.join(dir)) else {
            continue;
        };
        let mut names: Vec<String> = rd
            .flatten()
            .filter_map(|e| e.file_name().to_str().map(str::to_string))
            .filter(|n| !n.starts_with('.') && n.to_ascii_lowercase().ends_with(".luau"))
            .collect();
        names.sort();
        names.truncate(MAX_LOCAL_FILES);
        out.extend(names.into_iter().map(|n| format!("{dir}/{n}")));
    }
    out
}

/// repo の明示定義の chain を集める。
#[must_use]
pub fn discover_chains(repo_root: &Path) -> Vec<ChainLoadEntry> {
    let name = repo_root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();
    let ctx = SpecCtx::current(name);

    let mut manifest_entries = Vec::new();
    match manifest::load_manifest(repo_root) {
        Ok(Some(m)) => {
            for r in &m.rejected {
                if let ManifestError::InvalidPath {
                    field: "chain",
                    path,
                    ..
                } = r
                {
                    manifest_entries.push(ChainLoadEntry::Broken {
                        path: path.clone(),
                        error: r.to_string(),
                    });
                } else if let ManifestError::InvalidSpec { field: "chain", .. } = r {
                    manifest_entries.push(ChainLoadEntry::Broken {
                        path: manifest::MANIFEST_FILE.to_string(),
                        error: r.to_string(),
                    });
                }
            }
            for rel in &m.chains {
                manifest_entries.push(load_one(repo_root, rel, ChainOrigin::Manifest, &ctx));
            }
        }
        Ok(None) => {}
        Err(e) => manifest_entries.push(ChainLoadEntry::Broken {
            path: manifest::MANIFEST_FILE.to_string(),
            error: e.to_string(),
        }),
    }

    let local_entries = local_paths(repo_root)
        .iter()
        .map(|rel| load_one(repo_root, rel, ChainOrigin::Local, &ctx))
        .collect();
    merge_entries(manifest_entries, local_entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, rel: &str, body: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    fn chain_src(id: &str, label: &str) -> String {
        format!(
            r#"return {{ id = "{id}", label = "{label}", phases = {{ {{ cmd = {{"true"}} }} }} }}"#
        )
    }

    #[test]
    fn discovers_manifest_then_local_with_local_override_and_broken_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            ".vp.kdl",
            "chain \"scripts/chains/check.luau\"\n\
             chain \"scripts/chains/test.luau\"\n\
             chain \"scripts/chains/missing.luau\"\n\
             chain \"../outside.luau\"\n",
        );
        write(
            root,
            "scripts/chains/check.luau",
            &chain_src("check", "Check (shared)"),
        );
        write(root, "scripts/chains/test.luau", &chain_src("test", "Test"));
        write(
            root,
            ".vp/chains/check.luau",
            &chain_src("check", "Check (local)"),
        );
        write(root, ".vp/tasks/b.luau", "return 1");
        write(root, ".vp/tasks/a.luau", &chain_src("a-task", "A"));
        write(root, ".vp/tasks/notes.txt", "ignored");
        // mise tasks は取り込まない
        write(root, ".mise/tasks/app/swap", "#!/bin/sh");

        let got = discover_chains(root);
        let summary: Vec<(String, Option<String>)> = got
            .iter()
            .map(|e| (e.path().to_string(), e.spec().map(|s| s.label.clone())))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("../outside.luau".into(), None),
                ("scripts/chains/test.luau".into(), Some("Test".into())),
                ("scripts/chains/missing.luau".into(), None),
                (".vp/chains/check.luau".into(), Some("Check (local)".into())),
                (".vp/tasks/a.luau".into(), Some("A".into())),
                (".vp/tasks/b.luau".into(), None),
            ]
        );
        assert_eq!(find_chain(&got, "check").unwrap().label, "Check (local)");
        assert!(find_chain(&got, "swap").is_none());
    }

    #[test]
    fn duplicate_ids_within_one_origin_become_broken() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, ".vp/chains/a.luau", &chain_src("same", "A"));
        write(root, ".vp/chains/b.luau", &chain_src("same", "B"));
        let got = discover_chains(root);
        assert_eq!(got[0].spec().unwrap().label, "A");
        assert!(matches!(&got[1], ChainLoadEntry::Broken { error, .. } if error.contains("重複")));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escaping_the_repo_is_broken() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(outside.path(), "evil.luau", &chain_src("evil", "Evil"));
        std::fs::create_dir_all(root.join(".vp/chains")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("evil.luau"),
            root.join(".vp/chains/evil.luau"),
        )
        .unwrap();
        let got = discover_chains(root);
        assert!(
            matches!(&got[0], ChainLoadEntry::Broken { error, .. } if error.contains("repo の外"))
        );
    }

    #[test]
    fn no_definitions_is_empty() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(discover_chains(tmp.path()).is_empty());
    }
}
