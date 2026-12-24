use super::*;
#[cfg(unix)]
use crate::lane::test_repo::{TempRepo, git};

#[cfg(unix)]
#[derive(Default)]
struct NullLedger;

#[cfg(unix)]
impl crate::lane::commands::FarewellLedger for NullLedger {
    fn observe(
        &mut self,
        _: &Path,
        _: &[crate::host::ledger::FarewellObservation],
    ) -> Vec<crate::host::ledger::FarewellEntry> {
        Vec::new()
    }
    fn reclaimed(&mut self, _: &Path, _: &[crate::host::ledger::FarewellObservation]) {}
}

fn repo_cfg(name: &str, path: &Path) -> crate::config::RepoConfig {
    crate::config::RepoConfig {
        name: name.to_string(),
        path: path.to_string_lossy().into_owned(),
        enabled: true,
        atlas: None,
    }
}

#[test]
fn targets_are_registered_repos_plus_unregistered_cwd() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    let cwd = tmp.path().join("loose");
    for d in [&a, &b, &cwd] {
        std::fs::create_dir_all(d).unwrap();
    }
    let repos = vec![
        repo_cfg("a", &a),
        repo_cfg("b", &b),
        repo_cfg("ghost", &tmp.path().join("gone")),
    ];

    let all = resolve_targets(&repos, None, Some(cwd.clone())).unwrap();
    let names: Vec<&str> = all.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["a", "b", "loose"],
        "dir の無い登録は外し、未登録の cwd を足す"
    );

    let inside_registered = resolve_targets(&repos, None, Some(a.clone())).unwrap();
    assert_eq!(
        inside_registered.len(),
        2,
        "cwd が登録済みなら二重に数えない"
    );

    let only = resolve_targets(&repos, Some("b"), Some(cwd.clone())).unwrap();
    assert_eq!(
        only,
        vec![Target {
            name: "b".into(),
            root: b.clone()
        }]
    );

    assert!(resolve_targets(&repos, Some("nope"), None).is_err());
}

#[test]
fn porcelain_marks_prunable_worktrees() {
    let porcelain = "worktree /r\nHEAD abc\nbranch refs/heads/main\n\nworktree /r/.vp/lanes/a\nHEAD def\nbranch refs/heads/wip/a\n\nworktree /r/.vp/lanes/gone\nHEAD 123\nbranch refs/heads/wip/gone\nprunable gitdir file points to non-existent location\n";
    let got = parse_worktrees(porcelain);
    assert_eq!(got.len(), 3);
    assert!(!got[1].prunable);
    assert!(got[2].prunable);
    assert_eq!(got[2].path, PathBuf::from("/r/.vp/lanes/gone"));
}

#[test]
fn sweep_guard_spots_running_lane_worktrees() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let lanes = crate::lane::config::repo_lanes_dir(root);
    std::fs::create_dir_all(lanes.join("busy")).unwrap();
    std::fs::create_dir_all(lanes.join("idle")).unwrap();
    let plan = SweepReport {
        trunk: "main".into(),
        applied: false,
        candidates: vec![
            external::SweepItem {
                branch: "wip/idle".into(),
                reason: "merged".into(),
                worktree: lanes.join("idle").to_string_lossy().into_owned(),
            },
            external::SweepItem {
                branch: "wip/busy".into(),
                reason: "merged".into(),
                worktree: lanes.join("busy").to_string_lossy().into_owned(),
            },
        ],
        skipped: vec![],
    };
    assert_eq!(
        sweep_hits_running_lane(root, &plan, &["busy".to_string()]),
        Some("wip/busy".to_string())
    );
    assert_eq!(
        sweep_hits_running_lane(root, &plan, &["other".to_string()]),
        None
    );
    assert_eq!(sweep_hits_running_lane(root, &plan, &[]), None);
}

// --- 結合: 一時 repo + 偽の plugin ---

#[cfg(unix)]
struct Fixture {
    repo: TempRepo,
    _plugin: tempfile::TempDir,
    scratch: tempfile::TempDir,
    hygiene: PathBuf,
    sweep: PathBuf,
    sweep_log: PathBuf,
    merged: PathBuf,
    dirty: PathBuf,
}

#[cfg(unix)]
fn script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
fn fixture() -> Fixture {
    let repo = TempRepo::new();
    let root = repo.root.clone();

    // `.vp/` に規約外の一時物
    let vp = root.join(".vp");
    std::fs::create_dir_all(&vp).unwrap();
    std::fs::write(vp.join("release-ci.log"), "log").unwrap();
    std::fs::write(vp.join("sub-files.kdl"), "").unwrap();

    // lane: merge 済み（回収される）と未コミットあり（守られる）
    let merged = repo.add_lane("merged");
    repo.commit(&merged, "m.txt", "m");
    repo.merge_ff(&merged);
    let dirty = repo.add_lane("dirty");
    std::fs::write(dirty.join("wip.txt"), "unsaved").unwrap();

    // 実体の消えた worktree（台帳だけ残る）
    let gone = repo.root.parent().unwrap().join("gone-wt");
    git(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "wip/gone",
            gone.to_str().unwrap(),
        ],
    );
    std::fs::remove_dir_all(&gone).unwrap();

    // scratch: 期限切れ 1 件・期限内 1 件
    let scratch = tempfile::tempdir().unwrap();
    let old = scratch.path().join("shots/old.png");
    std::fs::create_dir_all(old.parent().unwrap()).unwrap();
    std::fs::write(&old, "1234").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&old)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(30 * 86_400))
        .unwrap();
    std::fs::write(scratch.path().join("shots/fresh.png"), "1").unwrap();

    let plugin = tempfile::tempdir().unwrap();
    let hygiene = plugin.path().join("repo-hygiene");
    script(
        &hygiene,
        r#"echo '{"repo":"repo","root":"'"$1"'","elapsed_ms":1,"agent_docs":{},"summary":{"total":1,"by_category":{"docs":1}},"findings":[{"category":"docs","code":"stale_draft","path":"docs/a.md","detail":"d"}]}'"#,
    );
    let sweep_log = plugin.path().join("sweep.log");
    let sweep = plugin.path().join("git-sweep");
    script(
        &sweep,
        &format!(
            r#"echo "$@" >> '{log}'
case "$*" in
  *--apply*) echo '{{"trunk":"main","applied":true,"candidates":[{{"branch":"wip/old","reason":"merged","worktree":""}}],"skipped":[]}}' ;;
  *) echo '{{"trunk":"main","applied":false,"candidates":[{{"branch":"wip/old","reason":"merged","worktree":""}}],"skipped":[]}}' ;;
esac"#,
            log = sweep_log.display()
        ),
    );

    Fixture {
        repo,
        _plugin: plugin,
        scratch,
        hygiene,
        sweep,
        sweep_log,
        merged,
        dirty,
    }
}

#[cfg(unix)]
fn env_for<'a>(
    f: &Fixture,
    apply: bool,
    liveness: Liveness,
    origin: &'a dyn Fn(&Path) -> String,
    ledger: &'a mut NullLedger,
) -> TidyEnv<'a> {
    TidyEnv {
        apply,
        sweep_days: 30,
        liveness,
        repo_hygiene: Some(f.hygiene.clone()),
        git_sweep: Some(f.sweep.clone()),
        scratch_root: f.scratch.path().to_path_buf(),
        scratch_ttl: Duration::from_secs(7 * 86_400),
        now: SystemTime::now(),
        snapshot: None,
        resolve_origin: origin,
        ledger,
        agy: None,
        conversations_in_use: &|| Ok(BTreeSet::new()),
    }
}

#[cfg(unix)]
fn target(f: &Fixture) -> Vec<Target> {
    vec![Target {
        name: "repo".into(),
        root: f.repo.root.clone(),
    }]
}

#[cfg(unix)]
#[test]
fn dry_run_reports_everything_and_changes_nothing() {
    let _state = crate::test_env::state_dir();
    let f = fixture();
    let origin = |_: &Path| vp_paths::ROOT_LANE_NAME.to_string();
    let mut ledger = NullLedger;
    let mut env = env_for(&f, false, Liveness::Known(vec![]), &origin, &mut ledger);
    let report = run(&target(&f), &mut env);
    let r = &report.repos[0];

    assert_eq!(r.vp_dir.entries.len(), 1);
    assert_eq!(r.vp_dir.entries[0].name, "release-ci.log");
    assert!(r.vp_dir.evacuation.is_none(), "dry-run では退避しない");
    assert_eq!(
        r.prunable_worktrees.worktrees.len(),
        1,
        "孤児 worktree を拾う"
    );
    assert!(!r.prunable_worktrees.pruned);
    let verdict = |n: &str| {
        r.lanes
            .lanes
            .iter()
            .find(|l| l.name == n)
            .map(|l| l.verdict)
    };
    assert_eq!(verdict("merged"), Some("reclaim"));
    assert_eq!(verdict("dirty"), Some("ask_human"));
    assert!(r.lanes.removed.is_empty());
    assert!(matches!(&r.sweep, External::Ok { data } if !data.applied));
    assert!(matches!(&r.hygiene, External::Ok { data } if data.summary.total == 1));
    assert_eq!(
        (report.scratch.expired_files, report.scratch.applied),
        (1, false)
    );

    assert!(f.repo.root.join(".vp/release-ci.log").exists());
    assert!(f.merged.exists());
    assert!(f.scratch.path().join("shots/old.png").exists());
    let log = std::fs::read_to_string(&f.sweep_log).unwrap();
    assert!(
        log.contains("--no-fetch") && !log.contains("--apply"),
        "dry-run は sweep を --no-fetch で読むだけ: {log}"
    );
    let text = render_text(&report);
    assert!(
        text.contains("dry-run") && text.contains("vp tidy --apply"),
        "{text}"
    );
}

#[cfg(unix)]
#[test]
fn apply_reclaims_vp_owned_things_and_protects_work() {
    let _state = crate::test_env::state_dir();
    let f = fixture();
    let origin = |_: &Path| vp_paths::ROOT_LANE_NAME.to_string();
    let mut ledger = NullLedger;
    let mut env = env_for(&f, true, Liveness::Known(vec![]), &origin, &mut ledger);
    let report = run(&target(&f), &mut env);
    let r = &report.repos[0];

    // `.vp/` の規約外は scratch の legacy-vp へ（消さない）
    let ev = r.vp_dir.evacuation.as_ref().expect("退避した");
    assert_eq!(ev.moved, vec!["release-ci.log".to_string()]);
    let dest = PathBuf::from(ev.dest.as_ref().unwrap());
    assert!(dest.starts_with(f.scratch.path().join("repo").join("legacy-vp")));
    assert_eq!(
        std::fs::read_to_string(dest.join("release-ci.log")).unwrap(),
        "log"
    );
    assert!(f.repo.root.join(".vp/sub-files.kdl").exists());

    assert!(r.prunable_worktrees.pruned);
    let listed = git(&f.repo.root, &["worktree", "list", "--porcelain"]);
    assert!(
        !listed.contains("gone-wt"),
        "孤児 worktree は台帳から外れる: {listed}"
    );

    assert_eq!(r.lanes.removed, vec!["merged".to_string()]);
    assert!(!f.merged.exists());
    assert!(f.dirty.join("wip.txt").exists(), "未コミット作業は守られる");

    let log = std::fs::read_to_string(&f.sweep_log).unwrap();
    assert!(
        log.contains("--apply --days 30 --json"),
        "sweep を実行: {log}"
    );
    assert!(matches!(&r.sweep, External::Ok { data } if data.applied));

    assert!(
        !f.scratch.path().join("shots/old.png").exists(),
        "期限切れは回収"
    );
    assert!(f.scratch.path().join("shots/fresh.png").exists());
    assert!(
        dest.join("release-ci.log").exists(),
        "退避したばかりのものは同じ回の GC で消えない"
    );
}

#[cfg(unix)]
#[test]
fn apply_without_daemon_holds_lane_and_sweep_but_still_tidies_the_rest() {
    let _state = crate::test_env::state_dir();
    let f = fixture();
    let origin = |_: &Path| -> String { panic!("保留するなら起点を引かない") };
    let mut ledger = NullLedger;
    let mut env = env_for(
        &f,
        true,
        Liveness::Unknown("daemon 未起動".into()),
        &origin,
        &mut ledger,
    );
    let report = run(&target(&f), &mut env);
    let r = &report.repos[0];

    assert!(r.lanes.held.is_some(), "稼働状況が不明なら lane は保留");
    assert!(f.merged.exists(), "保留中は lane を消さない");
    assert!(
        matches!(&r.sweep, External::Skipped { reason } if reason.contains("保留")),
        "{:?}",
        r.sweep
    );
    let log = std::fs::read_to_string(&f.sweep_log).unwrap();
    assert!(!log.contains("--apply"), "sweep の実行もしない: {log}");
    assert!(report.warnings.iter().any(|w| w.contains("daemon")));

    assert!(
        r.vp_dir.evacuation.is_some(),
        "lane に関係しない純化は進める"
    );
    assert!(r.prunable_worktrees.pruned);
    assert!(!f.scratch.path().join("shots/old.png").exists());
}

#[cfg(unix)]
#[test]
fn apply_keeps_running_lanes_out_of_sweep() {
    let _state = crate::test_env::state_dir();
    let f = fixture();
    // sweep が稼働中 lane（merged）の worktree を候補に挙げる。
    script(
        &f.sweep,
        &format!(
            r#"echo "$@" >> '{log}'
echo '{{"trunk":"main","applied":false,"candidates":[{{"branch":"wip/merged","reason":"merged","worktree":"{wt}"}}],"skipped":[]}}'"#,
            log = f.sweep_log.display(),
            wt = f.merged.display()
        ),
    );
    let origin = |_: &Path| vp_paths::ROOT_LANE_NAME.to_string();
    let mut ledger = NullLedger;
    let mut env = env_for(
        &f,
        true,
        Liveness::Known(vec!["merged".to_string()]),
        &origin,
        &mut ledger,
    );
    let report = run(&target(&f), &mut env);
    let r = &report.repos[0];

    assert!(
        f.merged.exists(),
        "稼働中の lane は cleanup でも sweep でも消さない"
    );
    assert!(r.lanes.removed.is_empty());
    assert!(
        matches!(&r.sweep, External::Skipped { reason } if reason.contains("wip/merged")),
        "{:?}",
        r.sweep
    );
    let log = std::fs::read_to_string(&f.sweep_log).unwrap();
    assert!(!log.contains("--apply"), "{log}");
}

#[cfg(unix)]
#[test]
fn missing_plugin_is_skipped_and_vp_items_still_run() {
    let _state = crate::test_env::state_dir();
    let f = fixture();
    let origin = |_: &Path| vp_paths::ROOT_LANE_NAME.to_string();
    let mut ledger = NullLedger;
    let mut env = env_for(&f, false, Liveness::Known(vec![]), &origin, &mut ledger);
    env.repo_hygiene = None;
    env.git_sweep = None;
    let report = run(&target(&f), &mut env);
    let r = &report.repos[0];

    assert!(matches!(r.hygiene, External::Skipped { .. }));
    assert!(matches!(r.sweep, External::Skipped { .. }));
    assert_eq!(report.warnings.len(), 2, "{:?}", report.warnings);
    assert_eq!(r.vp_dir.entries.len(), 1, "VP の項目は動く");
    assert!(!r.lanes.lanes.is_empty());

    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["repos"][0]["sweep"]["status"], "skipped");
    assert_eq!(json["repos"][0]["vp_dir"]["entries"][0]["kind"], "clutter");
}

#[cfg(unix)]
#[test]
fn repo_without_lanes_skips_origin_lookup() {
    let _state = crate::test_env::state_dir();
    let repo = TempRepo::new();
    let scratch = tempfile::tempdir().unwrap();
    let origin = |_: &Path| -> String {
        panic!("lane が無いなら起点を引かない（daemon 往復と警告を出さない）")
    };
    let mut ledger = NullLedger;
    let mut env = TidyEnv {
        apply: false,
        sweep_days: 30,
        liveness: Liveness::Known(vec![]),
        repo_hygiene: None,
        git_sweep: None,
        scratch_root: scratch.path().to_path_buf(),
        scratch_ttl: Duration::from_secs(7 * 86_400),
        now: SystemTime::now(),
        snapshot: None,
        resolve_origin: &origin,
        ledger: &mut ledger,
        agy: None,
        conversations_in_use: &|| Ok(BTreeSet::new()),
    };
    let report = run(
        &[Target {
            name: "plain".into(),
            root: repo.root.clone(),
        }],
        &mut env,
    );
    let lanes = &report.repos[0].lanes;
    assert!(lanes.lanes.is_empty() && lanes.held.is_none() && lanes.error.is_none());
}

#[test]
fn text_does_not_repeat_plugin_findings_vp_already_shows() {
    let finding = |code: &str, path: &str| external::HygieneFinding {
        category: "scratch".into(),
        code: code.into(),
        path: path.into(),
        detail: "d".into(),
    };
    let report = TidyReport {
        apply: false,
        repos: vec![RepoTidy {
            name: "r".into(),
            root: "/r".into(),
            vp_dir: VpDirSection::default(),
            prunable_worktrees: PrunableSection::default(),
            lanes: LanesSection::default(),
            sweep: External::Skipped { reason: "x".into() },
            hygiene: External::Ok {
                data: HygieneReport {
                    repo: "r".into(),
                    root: "/r".into(),
                    elapsed_ms: 0,
                    agent_docs: serde_json::Value::Null,
                    summary: Default::default(),
                    findings: vec![
                        finding("vp_clutter", ".vp/a.log"),
                        finding("prunable_worktree", "/gone"),
                        finding("repo_scratch", ".notes"),
                    ],
                },
            },
        }],
        agy_conversations: External::Skipped {
            reason: "agy が見つかりません".into(),
        },
        scratch: ScratchSection {
            root: "/s".into(),
            ttl_days: 7,
            expired_files: 0,
            expired_dirs: 0,
            expired_bytes: 0,
            applied: false,
            errors: vec![],
        },
        warnings: vec![],
    };
    let text = render_text(&report);
    assert!(text.contains(".notes (repo_scratch)"), "{text}");
    assert!(
        !text.contains("(vp_clutter)") && !text.contains("(prunable_worktree)"),
        "{text}"
    );
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(
        json["repos"][0]["hygiene"]["data"]["findings"]
            .as_array()
            .unwrap()
            .len(),
        3,
        "JSON には plugin の指摘を全部残す"
    );
}

// 実物の cmd_sweep は `--no-fetch` が無いと fetch --prune してから候補を計算し直す。確認に使った候補と
// 実行で消す候補がずれないよう、実行も同じ ref（`--no-fetch`）で呼ぶ。
#[cfg(unix)]
#[test]
fn sweep_apply_uses_the_same_refs_it_guarded() {
    let _state = crate::test_env::state_dir();
    let f = fixture();
    // fetch した時だけ、稼働中 lane の worktree が新たに候補になり、実際に消される偽の sweep。
    script(
        &f.sweep,
        &format!(
            r#"echo "$@" >> '{log}'
case "$*" in
  *--no-fetch*) echo '{{"trunk":"main","applied":false,"candidates":[{{"branch":"wip/old","reason":"merged","worktree":""}}],"skipped":[]}}' ;;
  *) rm -rf '{wt}'; echo '{{"trunk":"main","applied":true,"candidates":[{{"branch":"wip/merged","reason":"remote-gone","worktree":"{wt}"}}],"skipped":[]}}' ;;
esac"#,
            log = f.sweep_log.display(),
            wt = f.merged.display()
        ),
    );
    let origin = |_: &Path| vp_paths::ROOT_LANE_NAME.to_string();
    let mut ledger = NullLedger;
    let mut env = env_for(
        &f,
        true,
        Liveness::Known(vec!["merged".to_string()]),
        &origin,
        &mut ledger,
    );
    run(&target(&f), &mut env);

    assert!(
        f.merged.exists(),
        "fetch で増えた候補が guard を素通りして稼働中 lane を消さない"
    );
    let log = std::fs::read_to_string(&f.sweep_log).unwrap();
    assert!(
        log.lines().all(|l| l.contains("--no-fetch")),
        "sweep はすべて --no-fetch で呼ぶ: {log}"
    );
    assert!(log.contains("--apply"), "安全な候補なら実行はする: {log}");
}

#[test]
fn sweep_guard_holds_when_candidate_is_the_lead_checkout() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let plan = SweepReport {
        trunk: "main".into(),
        applied: false,
        candidates: vec![external::SweepItem {
            branch: "wip/x".into(),
            reason: "merged".into(),
            worktree: root.to_string_lossy().into_owned(),
        }],
        skipped: vec![],
    };
    assert_eq!(
        sweep_hits_running_lane(root, &plan, &[]),
        Some("wip/x".to_string()),
        "lead checkout の branch は sweep に切り替えさせない（lead session だけが動かす）"
    );
}

// dry と apply の間に稼働中 lane が dirty → clean に変わると、dry では skipped だった worktree が
// apply で初めて候補になる。skipped 側の worktree も同じ guard に当てる。
#[test]
fn sweep_guard_also_checks_skipped_worktrees() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let lanes = crate::lane::config::repo_lanes_dir(root);
    std::fs::create_dir_all(lanes.join("busy")).unwrap();
    let plan = SweepReport {
        trunk: "main".into(),
        applied: false,
        candidates: vec![],
        skipped: vec![external::SweepItem {
            branch: "wip/busy".into(),
            reason: "dirty-worktree".into(),
            worktree: lanes.join("busy").to_string_lossy().into_owned(),
        }],
    };
    assert_eq!(
        sweep_hits_running_lane(root, &plan, &["busy".to_string()]),
        Some("wip/busy".to_string())
    );
    assert_eq!(sweep_hits_running_lane(root, &plan, &[]), None);
}

#[cfg(unix)]
#[test]
fn agy_conversations_are_compacted_only_by_apply_with_a_known_daemon() {
    let origin = |_: &Path| -> String { panic!("対象の repo は無い") };
    for (apply, liveness, touched) in [
        (false, Liveness::Known(vec![]), false),
        (true, Liveness::Unknown("daemon 不達".into()), false),
        (true, Liveness::Known(vec![]), true),
    ] {
        let agy = agy::tests::FakeAgy::with_backups("true");
        let scratch = tempfile::tempdir().unwrap();
        let mut ledger = NullLedger;
        let mut env = TidyEnv {
            apply,
            sweep_days: 30,
            liveness: liveness.clone(),
            repo_hygiene: None,
            git_sweep: None,
            scratch_root: scratch.path().to_path_buf(),
            scratch_ttl: Duration::from_secs(7 * 86_400),
            // 偽の一覧の日付（2026-12）より十分に後
            now: SystemTime::UNIX_EPOCH + Duration::from_secs(1_830_000_000),
            snapshot: None,
            resolve_origin: &origin,
            ledger: &mut ledger,
            agy: Some(agy.dir.path().join("agy")),
            conversations_in_use: &|| Ok(BTreeSet::new()),
        };
        let text = render_text(&run(&[], &mut env));
        assert_eq!(!agy.changes().is_empty(), touched, "{apply} {liveness:?}");
        assert!(text.contains("■ agy の会話: 5 件"), "{text}");
        assert_eq!(
            text.contains("圧縮: 保留（daemon 不達）"),
            matches!(liveness, Liveness::Unknown(_))
        );
    }
}
