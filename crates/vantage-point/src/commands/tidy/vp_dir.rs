//! `.vp/` の純化 — VP が所有する置き場に、規約のもの以外を置かない。
//!
//! 規約: `lanes/`（worktree の箱）、`sub-files.kdl`（lane 作成時の設定）、`chains/` と `tasks/`
//! （その checkout だけの Chains の `.luau` 定義。design 98）だけ。
//! 旧名 `wing-files.kdl` は `lane::config` が今も読むので、動かさずに改名を促すだけにする。
//! それ以外は `--apply` で `<scratch>/<repo>/legacy-vp/<timestamp>/` へ退避する（消さない）。

use std::path::{Path, PathBuf};

use serde::Serialize;

pub(crate) const VP_CANONICAL: &[&str] = &["lanes", "sub-files.kdl", "chains", "tasks"];
pub(crate) const VP_LEGACY_READ: &[&str] = &["wing-files.kdl"];

// `.git` を探す深さ。`.vp/wt/<name>/.git` のような「worktree を入れた箱」まで見つければ足りる。
const NESTED_GIT_DEPTH: usize = 3;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum VpEntryKind {
    /// 規約外。`--apply` で退避する
    Clutter,
    /// 規約外だが中に git の作業場がある。退避すると worktree が壊れるので触らない
    Protected { reason: String },
    /// 旧名。読み取り互換のため動かさない
    Legacy { rename_to: String },
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct VpEntry {
    pub name: String,
    #[serde(flatten)]
    pub kind: VpEntryKind,
    pub files: usize,
    pub bytes: u64,
}

/// `.vp/` 直下の規約外エントリを並べる。dot で始まる名前（`.DS_Store` 等）は repo-hygiene と揃えて見ない。
pub(crate) fn survey(repo_root: &Path, worktrees: &[PathBuf]) -> Vec<VpEntry> {
    let vp = repo_root.join(".vp");
    let Ok(entries) = std::fs::read_dir(&vp) else {
        return Vec::new();
    };
    let mut out: Vec<VpEntry> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || VP_CANONICAL.contains(&name.as_str()) {
                return None;
            }
            let path = e.path();
            let kind = if VP_LEGACY_READ.contains(&name.as_str()) {
                VpEntryKind::Legacy {
                    rename_to: "sub-files.kdl".to_string(),
                }
            } else if let Some(reason) = protection(&path, worktrees) {
                VpEntryKind::Protected { reason }
            } else {
                VpEntryKind::Clutter
            };
            let (files, bytes) = vp_paths::scratch::measure(&path);
            Some(VpEntry {
                name,
                kind,
                files,
                bytes,
            })
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn protection(path: &Path, worktrees: &[PathBuf]) -> Option<String> {
    if let Some(wt) = worktrees.iter().find(|w| w.starts_with(path)) {
        return Some(format!("git worktree {} を含む", wt.display()));
    }
    find_git_marker(path, NESTED_GIT_DEPTH).map(|p| format!("git の作業場 {} を含む", p.display()))
}

// symlink は辿らない（link の先は `.vp/` の外 — 中身を理由に保護も退避もしない）。
fn find_git_marker(path: &Path, depth: usize) -> Option<PathBuf> {
    let md = std::fs::symlink_metadata(path).ok()?;
    if !md.is_dir() {
        return None;
    }
    let marker = path.join(".git");
    if std::fs::symlink_metadata(&marker).is_ok() {
        return Some(marker);
    }
    if depth == 0 {
        return None;
    }
    std::fs::read_dir(path)
        .ok()?
        .flatten()
        .find_map(|e| find_git_marker(&e.path(), depth - 1))
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub(crate) struct Evacuation {
    pub dest: Option<String>,
    pub moved: Vec<String>,
    pub errors: Vec<String>,
}

/// `Clutter` だけを `dest` へ rename する。rename できない（別 volume 等）ものは残して error に書く —
/// copy + delete はしない（途中で失敗すると両側が半端になる）。
pub(crate) fn evacuate(repo_root: &Path, entries: &[VpEntry], dest: &Path) -> Evacuation {
    let targets: Vec<&VpEntry> = entries
        .iter()
        .filter(|e| e.kind == VpEntryKind::Clutter)
        .collect();
    let mut ev = Evacuation::default();
    if targets.is_empty() {
        return ev;
    }
    if let Err(e) = std::fs::create_dir_all(dest) {
        ev.errors.push(format!("{}: {e}", dest.display()));
        return ev;
    }
    ev.dest = Some(dest.to_string_lossy().into_owned());
    let vp = repo_root.join(".vp");
    for entry in targets {
        let from = vp.join(&entry.name);
        let to = dest.join(&entry.name);
        if to.exists() {
            ev.errors
                .push(format!("{}: 退避先に同名がある", to.display()));
            continue;
        }
        match std::fs::rename(&from, &to) {
            Ok(()) => ev.moved.push(entry.name.clone()),
            Err(e) => ev.errors.push(format!("{}: {e}", from.display())),
        }
    }
    ev
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(entries: &[VpEntry]) -> Vec<(&str, &VpEntryKind)> {
        entries.iter().map(|e| (e.name.as_str(), &e.kind)).collect()
    }

    #[test]
    fn survey_lists_only_non_canonical_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let vp = root.join(".vp");
        std::fs::create_dir_all(vp.join("lanes/feat")).unwrap();
        std::fs::write(vp.join("sub-files.kdl"), "").unwrap();
        // Chains のローカル定義は規約内（退避しない）
        std::fs::create_dir_all(vp.join("chains")).unwrap();
        std::fs::write(vp.join("chains/check.luau"), "return {}").unwrap();
        std::fs::create_dir_all(vp.join("tasks")).unwrap();
        std::fs::write(vp.join("tasks/test.luau"), "return {}").unwrap();
        std::fs::write(vp.join("wing-files.kdl"), "").unwrap();
        std::fs::write(vp.join(".DS_Store"), "").unwrap();
        std::fs::write(vp.join("release-077-ci.log"), "12345").unwrap();
        std::fs::create_dir_all(vp.join("reports")).unwrap();
        std::fs::write(vp.join("reports/a.json"), "{}").unwrap();

        let got = survey(root, &[]);
        assert_eq!(
            names(&got),
            vec![
                ("release-077-ci.log", &VpEntryKind::Clutter),
                ("reports", &VpEntryKind::Clutter),
                (
                    "wing-files.kdl",
                    &VpEntryKind::Legacy {
                        rename_to: "sub-files.kdl".into()
                    }
                ),
            ]
        );
        assert_eq!((got[0].files, got[0].bytes), (1, 5));
        assert_eq!(got[1].files, 1);
    }

    #[test]
    fn survey_protects_entries_holding_git_workspaces() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let vp = root.join(".vp");
        // 登録済み worktree を含む箱
        std::fs::create_dir_all(vp.join("wt/feature")).unwrap();
        // 台帳に無い clone（.git dir）を含む箱
        std::fs::create_dir_all(vp.join("clones/x/.git")).unwrap();

        let got = survey(root, &[vp.join("wt/feature")]);
        assert!(
            got.iter()
                .all(|e| matches!(e.kind, VpEntryKind::Protected { .. })),
            "{got:?}"
        );
        assert_eq!(got.len(), 2);
    }

    #[test]
    fn survey_without_vp_dir_is_empty() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(survey(tmp.path(), &[]).is_empty());
    }

    #[test]
    fn evacuate_moves_only_clutter_and_keeps_canonical_and_protected() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        let vp = root.join(".vp");
        std::fs::create_dir_all(vp.join("lanes/feat")).unwrap();
        std::fs::write(vp.join("sub-files.kdl"), "keep").unwrap();
        std::fs::create_dir_all(vp.join("chains")).unwrap();
        std::fs::write(vp.join("chains/check.luau"), "return {}").unwrap();
        std::fs::create_dir_all(vp.join("tasks")).unwrap();
        std::fs::write(vp.join("tasks/test.luau"), "return {}").unwrap();
        std::fs::write(vp.join("wing-files.kdl"), "legacy").unwrap();
        std::fs::write(vp.join("note.md"), "junk").unwrap();
        std::fs::create_dir_all(vp.join("box/inner/.git")).unwrap();

        let entries = survey(&root, &[]);
        let dest = tmp.path().join("scratch/repo/legacy-vp/20261213-000000");
        let ev = evacuate(&root, &entries, &dest);

        assert_eq!(ev.moved, vec!["note.md".to_string()]);
        assert!(ev.errors.is_empty(), "{:?}", ev.errors);
        assert_eq!(
            std::fs::read_to_string(dest.join("note.md")).unwrap(),
            "junk",
            "中身ごと退避先へ（消さない）"
        );
        assert!(!vp.join("note.md").exists());
        assert!(vp.join("lanes/feat").is_dir(), "lanes は動かさない");
        assert!(
            vp.join("sub-files.kdl").exists(),
            "sub-files.kdl は動かさない"
        );
        assert!(
            vp.join("chains/check.luau").exists() && vp.join("tasks/test.luau").exists(),
            "Chains のローカル定義は動かさない"
        );
        assert!(
            vp.join("wing-files.kdl").exists(),
            "旧名は読み取り互換のため動かさない"
        );
        assert!(
            vp.join("box/inner/.git").exists(),
            "git の作業場を含む箱は動かさない"
        );
    }

    #[test]
    fn evacuate_never_overwrites_existing_destination() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(root.join(".vp")).unwrap();
        std::fs::write(root.join(".vp/a.log"), "new").unwrap();
        let dest = tmp.path().join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join("a.log"), "old").unwrap();

        let ev = evacuate(&root, &survey(&root, &[]), &dest);
        assert!(ev.moved.is_empty());
        assert_eq!(ev.errors.len(), 1);
        assert_eq!(std::fs::read_to_string(dest.join("a.log")).unwrap(), "old");
        assert!(
            root.join(".vp/a.log").exists(),
            "動かせなければ元の場所に残す"
        );
    }

    #[test]
    fn evacuate_with_nothing_to_move_creates_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(root.join(".vp/lanes")).unwrap();
        let dest = tmp.path().join("dest");
        let ev = evacuate(&root, &survey(&root, &[]), &dest);
        assert_eq!(ev, Evacuation::default());
        assert!(!dest.exists(), "空の退避先を作らない");
    }
}
