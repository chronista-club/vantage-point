//! test 用の一時 git repo — bare origin + lead checkout + `.vp/lanes/<slug>` の軽量 worktree。
//!
//! 本物の repo に触れないよう、git には呼び出し元の `GIT_DIR` 等を渡さない
//! （git hook や `git next` の中から test が走ると、親の repo に書き込んでしまう）。

use std::path::{Path, PathBuf};
use std::process::Command;

const LEAKY_GIT_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_PREFIX",
    "GIT_CONFIG_PARAMETERS",
    "GIT_OBJECT_DIRECTORY",
    "GIT_COMMON_DIR",
];

pub(crate) fn git(dir: &Path, args: &[&str]) -> String {
    let mut cmd = Command::new("git");
    for k in LEAKY_GIT_ENV {
        cmd.env_remove(k);
    }
    let out = cmd
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .output()
        .expect("git 実行");
    assert!(
        out.status.success(),
        "git {args:?} in {} が失敗: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

pub(crate) struct TempRepo {
    _tmp: tempfile::TempDir,
    pub root: PathBuf,
}

impl TempRepo {
    /// `main` を既定 branch に持つ origin と、その clone（= lead checkout）を作る。
    pub(crate) fn new() -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = dunce::canonicalize(tmp.path()).expect("canonicalize");
        let seed = base.join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        git(&seed, &["init", "-q", "-b", "main"]);
        std::fs::write(seed.join("README"), "seed\n").unwrap();
        git(&seed, &["add", "-A"]);
        git(&seed, &["commit", "-qm", "seed"]);
        let origin = base.join("origin.git");
        git(
            &base,
            &["clone", "-q", "--bare", "seed", origin.to_str().unwrap()],
        );
        let root = base.join("repo");
        git(
            &base,
            &[
                "clone",
                "-q",
                origin.to_str().unwrap(),
                root.to_str().unwrap(),
            ],
        );
        Self { _tmp: tmp, root }
    }

    /// raw-git fallback と同じ手順で `.vp/lanes/<slug>` に `wip/<slug>` の worktree を作る。
    pub(crate) fn add_lane(&self, slug: &str) -> PathBuf {
        let dir = crate::lane::config::repo_lanes_dir(&self.root).join(slug);
        std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
        git(
            &self.root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                &format!("wip/{slug}"),
                dir.to_str().unwrap(),
                "origin/main",
            ],
        );
        dir
    }

    pub(crate) fn commit(&self, dir: &Path, file: &str, body: &str) {
        std::fs::write(dir.join(file), body).unwrap();
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-qm", &format!("add {file}")]);
    }

    /// lane の HEAD をそのまま origin/main へ進める（= ancestry で merge 済み）。
    pub(crate) fn merge_ff(&self, lane: &Path) {
        git(lane, &["push", "-q", "origin", "HEAD:main"]);
        git(&self.root, &["fetch", "-q", "origin"]);
    }

    /// lane の差分を 1 commit に潰して origin/main へ積む（= squash merge 済み）。
    pub(crate) fn merge_squash(&self, branch: &str) {
        git(&self.root, &["checkout", "-q", "main"]);
        git(&self.root, &["pull", "-q", "--ff-only", "origin", "main"]);
        git(&self.root, &["merge", "-q", "--squash", branch]);
        git(&self.root, &["commit", "-qm", &format!("squash {branch}")]);
        git(&self.root, &["push", "-q", "origin", "main"]);
    }
}
