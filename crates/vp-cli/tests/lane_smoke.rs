use assert_cmd::Command;
use predicates::prelude::*;
use std::fs;
use std::path::Path;
use tempfile::TempDir;

fn setup_minimal_repo() -> TempDir {
    let tmp = tempfile::tempdir().expect("tempdir 作成失敗");
    let repo_path = tmp.path();
    std::process::Command::new("git")
        .args(["init", "--quiet", "--initial-branch=main"])
        .current_dir(repo_path)
        .status()
        .expect("git init 失敗");
    std::process::Command::new("git")
        .args(["config", "user.email", "test@example.com"])
        .current_dir(repo_path)
        .status()
        .expect("git config user.email 失敗");
    std::process::Command::new("git")
        .args(["config", "user.name", "Test"])
        .current_dir(repo_path)
        .status()
        .expect("git config user.name 失敗");
    fs::write(repo_path.join("README.md"), "# test\n").unwrap();
    std::process::Command::new("git")
        .args(["add", "."])
        .current_dir(repo_path)
        .status()
        .expect("git add 失敗");
    std::process::Command::new("git")
        .args(["commit", "--quiet", "-m", "initial"])
        .current_dir(repo_path)
        .status()
        .expect("git commit 失敗");
    tmp
}

fn arm_sub_dir(repo: &Path, name: &str) {
    let sub = repo.join(".vp").join("lanes").join(name);
    fs::create_dir_all(sub.join(".git")).unwrap();
    fs::write(sub.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
}

#[test]
fn vp_help_exits_zero() {
    Command::cargo_bin("vp")
        .unwrap()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("Vantage Point"));
}

#[test]
fn vp_lane_help_lists_subcommands() {
    Command::cargo_bin("vp")
        .unwrap()
        .args(["lane", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("new"))
        .stdout(predicate::str::contains("ls"))
        .stdout(predicate::str::contains("rm"))
        .stdout(predicate::str::contains("path"))
        .stdout(predicate::str::contains("status"))
        .stdout(predicate::str::contains("cleanup"));
}

#[test]
fn vp_lane_ls_in_non_git_dir_exits_zero_silently() {
    let tmp = tempfile::tempdir().unwrap();
    Command::cargo_bin("vp")
        .unwrap()
        .args(["lane", "ls"])
        .current_dir(tmp.path())
        .assert()
        .success()
        .stdout(predicate::eq(""));
}

#[test]
fn vp_lane_ls_in_empty_repo_exits_zero_silently() {
    let repo = setup_minimal_repo();
    Command::cargo_bin("vp")
        .unwrap()
        .args(["lane", "ls"])
        .current_dir(repo.path())
        .assert()
        .success()
        .stdout(predicate::eq(""));
}

#[test]
fn vp_lane_ls_shows_armed_sub_dir() {
    let repo = setup_minimal_repo();
    arm_sub_dir(repo.path(), "smoke-target");
    Command::cargo_bin("vp")
        .unwrap()
        .args(["lane", "ls"])
        .current_dir(repo.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("smoke-target"));
}

#[test]
fn vp_lane_path_nonexistent_exits_nonzero() {
    let repo = setup_minimal_repo();
    Command::cargo_bin("vp")
        .unwrap()
        .args(["lane", "path", "nonexistent"])
        .current_dir(repo.path())
        .assert()
        .failure()
        .stderr(predicate::str::contains("見つかりません"));
}

#[test]
fn vp_lane_path_existing_prints_absolute_path() {
    let repo = setup_minimal_repo();
    arm_sub_dir(repo.path(), "found-sub");
    #[cfg(not(windows))]
    let expected = ".vp/lanes/found-sub";
    #[cfg(windows)]
    let expected = ".vp\\lanes\\found-sub";
    Command::cargo_bin("vp")
        .unwrap()
        .args(["lane", "path", "found-sub"])
        .current_dir(repo.path())
        .assert()
        .success()
        .stdout(predicate::str::contains(expected));
}

#[test]
fn vp_lane_rm_nonexistent_exits_nonzero() {
    let repo = setup_minimal_repo();
    Command::cargo_bin("vp")
        .unwrap()
        .args(["lane", "rm", "nonexistent"])
        .current_dir(repo.path())
        .assert()
        .failure()
        .stderr(predicate::str::contains("見つかりません"));
}

#[test]
fn vp_lane_rm_existing_removes_dir() {
    let repo = setup_minimal_repo();
    arm_sub_dir(repo.path(), "removable");
    let sub_dir = repo.path().join(".vp/lanes/removable");
    assert!(sub_dir.exists(), "事前条件: sub dir 存在");

    Command::cargo_bin("vp")
        .unwrap()
        .args(["lane", "rm", "removable"])
        .current_dir(repo.path())
        .assert()
        .success();

    assert!(!sub_dir.exists(), "rm 後: sub dir 消滅");
}

#[test]
fn vp_lane_rm_all_without_force_errors() {
    let repo = setup_minimal_repo();
    arm_sub_dir(repo.path(), "guard-test");
    Command::cargo_bin("vp")
        .unwrap()
        .args(["lane", "rm", "--all"])
        .current_dir(repo.path())
        .assert()
        .failure()
        .stderr(predicate::str::contains("--force"));
}

#[test]
fn vp_lane_status_empty_shows_help_hint() {
    let repo = setup_minimal_repo();
    Command::cargo_bin("vp")
        .unwrap()
        .args(["lane", "status"])
        .current_dir(repo.path())
        .assert()
        .success()
        .stderr(predicate::str::contains("パフォーマーはありません"));
}

#[test]
fn vp_lane_cleanup_dryrun_in_empty_repo() {
    let repo = setup_minimal_repo();
    Command::cargo_bin("vp")
        .unwrap()
        .args(["lane", "cleanup"])
        .env("VP_TEST_NO_RUNNING_LANES", "1")
        .current_dir(repo.path())
        .assert()
        .success()
        .stderr(predicate::str::contains("クリーンアップ対象はありません"));
}

#[test]
fn vp_lane_cleanup_force_removes_merged_branch_from_shared_git() {
    let repo = setup_minimal_repo();
    let root = repo.path();
    let git = |args: &[&str], cwd: &std::path::Path| {
        std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .status()
            .expect("git 実行");
    };

    let origin = tempfile::tempdir().unwrap();
    git(&["init", "--quiet", "--bare"], origin.path());
    git(
        &["remote", "add", "origin", &origin.path().to_string_lossy()],
        root,
    );
    git(&["push", "--quiet", "origin", "main"], root);
    git(&["remote", "set-head", "origin", "main"], root);

    let lane_dir = root.join(".vp/lanes/done");
    git(
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "feat-done",
            &lane_dir.to_string_lossy(),
        ],
        root,
    );
    fs::write(lane_dir.join("x.txt"), "x\n").unwrap();
    git(&["add", "."], &lane_dir);
    git(&["commit", "--quiet", "-m", "work"], &lane_dir);

    git(
        &["merge", "--quiet", "--no-ff", "feat-done", "-m", "m"],
        root,
    );
    git(&["push", "--quiet", "origin", "main"], root);
    git(&["fetch", "--quiet", "origin"], root);

    let branches_before = String::from_utf8(
        std::process::Command::new("git")
            .args(["branch", "--list", "feat-done"])
            .current_dir(root)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert!(
        branches_before.contains("feat-done"),
        "事前条件: branch が存在する"
    );

    Command::cargo_bin("vp")
        .unwrap()
        .args(["lane", "cleanup", "--force"])
        .env("VP_TEST_NO_RUNNING_LANES", "1")
        .current_dir(root)
        .assert()
        .success();

    assert!(!lane_dir.exists(), "worktree dir は消える");

    let branches_after = String::from_utf8(
        std::process::Command::new("git")
            .args(["branch", "--list", "feat-done"])
            .current_dir(root)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert!(
        branches_after.trim().is_empty(),
        "merge 済 branch は共有 .git からも消える（never-fire 回帰の固定）: {branches_after:?}"
    );
}

#[test]
fn vp_lane_rm_with_invalid_name_errors() {
    let repo = setup_minimal_repo();
    Command::cargo_bin("vp")
        .unwrap()
        .args(["lane", "rm", "../escape"])
        .current_dir(repo.path())
        .assert()
        .failure();
}

fn current_branch(dir: &Path) -> String {
    let out = std::process::Command::new("git")
        .args(["branch", "--show-current"])
        .current_dir(dir)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn vp_lane_new_defaults_to_wip_slug() {
    let repo = setup_minimal_repo();
    Command::cargo_bin("vp")
        .unwrap()
        .args(["lane", "new", "foo"])
        .current_dir(repo.path())
        .assert()
        .success();
    let sub = repo.path().join(".vp/lanes/foo");
    assert!(sub.exists());
    assert_eq!(current_branch(&sub), "wip/foo");
}

#[test]
fn vp_lane_new_rejects_non_slug_name_without_creating_dir() {
    let repo = setup_minimal_repo();
    Command::cargo_bin("vp")
        .unwrap()
        .args(["lane", "new", "Foo_bar"])
        .current_dir(repo.path())
        .assert()
        .failure()
        .stderr(predicate::str::contains("[a-z0-9-]"));
    assert!(!repo.path().join(".vp/lanes/Foo_bar").exists());
}

#[test]
fn vp_lane_new_keeps_explicit_branch() {
    let repo = setup_minimal_repo();
    Command::cargo_bin("vp")
        .unwrap()
        .args(["lane", "new", "bar", "exp/bar"])
        .current_dir(repo.path())
        .assert()
        .success();
    assert_eq!(
        current_branch(&repo.path().join(".vp/lanes/bar")),
        "exp/bar"
    );
}

// World を git 管理していても、CLI の直接作成経路で sub を作らない。
#[test]
fn world_cli_rejects_new_and_fork_before_worktree_creation() {
    for operation in ["new", "fork"] {
        for parent_git in [false, true] {
            let source = setup_minimal_repo();
            let isolated = tempfile::tempdir().unwrap();
            let config_home = isolated.path().join("config");
            fs::create_dir_all(&config_home).unwrap();
            let world = config_home.join("vp");
            let repo = if parent_git { &config_home } else { &world };
            if parent_git {
                fs::remove_dir(&config_home).unwrap();
            }
            fs::rename(source.path(), repo).unwrap();
            fs::create_dir_all(&world).unwrap();
            Command::cargo_bin("vp")
                .unwrap()
                .env_remove("VP_PROFILE")
                .env("XDG_CONFIG_HOME", &config_home)
                .env("XDG_STATE_HOME", isolated.path().join("state"))
                .env("XDG_DATA_HOME", isolated.path().join("data"))
                .current_dir(&world)
                .args(["lane", operation, "world-child"])
                .assert()
                .failure()
                .stderr(predicate::str::contains("world runtime"));
            assert!(!repo.join(".vp/lanes/world-child").exists());
        }
    }
}
