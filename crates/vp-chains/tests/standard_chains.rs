// Memory: mem_1Ci64b55AYkoVgqnfJrdde
//! リポジトリ本体の `.vp.kdl` と `scripts/chains/*.luau` の黄金セット（全 10 本）が
//! 1 本の Broken も無くコンパイル・トポロジ検証を通ること、および
//! `app:swap:full`（launchd detached での `VP_SWAP_RESTART_DAEMON=1` 伝播）、
//! `tidy` / `dev:gc`（nostos `Reborn` による dry-run 一時停止 → Resume 承認ゲート）、
//! `session:title`（3 Phase 母語命名 Chain の単一推論 → 候補受け渡し）を検証する。

use std::fs;
use std::path::{Path, PathBuf};

use vp_chains::detached::LaunchEnv;
use vp_chains::liveness::Liveness;
use vp_chains::run::new_run;
use vp_chains::spec::{SpecCtx, default_id_from_stem};
use vp_chains::topology::Topology;
use vp_chains::worker::{WorkerError, WorkerLauncher, run_worker_with};
use vp_chains::{
    ChainLoadEntry, ChainOrigin, ChainRun, ChainRunState, ChainStore, compile_chain_spec,
    discover_chains, find_chain, resume_run,
};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

/// 個人の gitignore 領域（`.vp/chains` / `.vp/tasks`）に左右されず、
/// リポジトリの `.vp.kdl` と `scripts/chains/` だけを隔離ディレクトリに写して検証する。
fn stage_repo_chains(dst_parent: &Path) -> PathBuf {
    let src = workspace_root();
    let dst = dst_parent.join("vantage-point");
    fs::create_dir_all(dst.join("scripts/chains")).unwrap();
    fs::copy(src.join(".vp.kdl"), dst.join(".vp.kdl")).unwrap();
    for entry in fs::read_dir(src.join("scripts/chains")).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_file() {
            fs::copy(
                entry.path(),
                dst.join("scripts/chains").join(entry.file_name()),
            )
            .unwrap();
        }
    }
    dst
}

#[test]
fn repo_manifest_discovers_all_eleven_standard_chains_without_broken_entries() {
    let tmp = tempfile::tempdir().unwrap();
    let root = stage_repo_chains(tmp.path());

    let entries = discover_chains(&root);
    let broken: Vec<(&str, &str)> = entries
        .iter()
        .filter_map(|e| match e {
            ChainLoadEntry::Broken { path, error } => Some((path.as_str(), error.as_str())),
            ChainLoadEntry::Ready { .. } => None,
        })
        .collect();
    assert!(
        broken.is_empty(),
        ".vp.kdl の chain に Broken が含まれている: {broken:?}"
    );

    let got_ids: Vec<&str> = entries
        .iter()
        .map(|e| match e {
            ChainLoadEntry::Ready { origin, spec, .. } => {
                assert_eq!(*origin, ChainOrigin::Manifest);
                Topology::from_phases(spec.phases.iter().map(|p| p.links()))
                    .expect("Topology::from_phases must pass");
                spec.id.as_str()
            }
            ChainLoadEntry::Broken { .. } => unreachable!(),
        })
        .collect();

    assert_eq!(
        got_ids,
        vec![
            "check",
            "test",
            "ship:gate",
            "security:preflight",
            "sync",
            "tidy",
            "dev:gc",
            "plugins:update",
            "app:swap:detached",
            "app:swap:full",
            "session:title",
        ],
        ".vp.kdl の標準 11 本の ID と並び順"
    );

    // OS 分岐を持つ `.luau`（`function(ctx)` 形式）も含め、macos / linux / windows の 3 OS で評価と Topology 検証を通す
    let manifest = vp_paths::manifest::load_manifest(&root)
        .expect("load .vp.kdl")
        .expect(".vp.kdl exists");
    assert!(
        manifest.rejected.is_empty(),
        "manifest rejected: {:?}",
        manifest.rejected
    );
    for os in ["macos", "linux", "windows"] {
        let ctx = SpecCtx {
            repo_root_name: "vantage-point".to_string(),
            os,
        };
        for rel in &manifest.chains {
            let source = fs::read_to_string(root.join(rel)).unwrap();
            let stem = Path::new(rel)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("chain");
            let spec = compile_chain_spec(rel, &source, &default_id_from_stem(stem), &ctx)
                .unwrap_or_else(|e| panic!("{rel} failed on os={os}: {e}"));
            Topology::from_phases(spec.phases.iter().map(|p| p.links()))
                .unwrap_or_else(|e| panic!("{rel} topology failed on os={os}: {e}"));
        }
    }

    // ship:gate の OS 別 clippy コマンドと slot 契約
    let ship_src = fs::read_to_string(root.join("scripts/chains/ship-gate.luau")).unwrap();
    let ship_mac = compile_chain_spec(
        "scripts/chains/ship-gate.luau",
        &ship_src,
        "ship-gate",
        &SpecCtx {
            repo_root_name: "vantage-point".into(),
            os: "macos",
        },
    )
    .unwrap();
    assert_eq!(ship_mac.slot, "cargo-build");
    let mac_clippy = ship_mac
        .phases
        .iter()
        .find(|p| p.id == "clippy")
        .expect("clippy phase");
    assert_eq!(&mac_clippy.cmd[..3], &["taskpolicy", "-c", "utility"]);

    let ship_win = compile_chain_spec(
        "scripts/chains/ship-gate.luau",
        &ship_src,
        "ship-gate",
        &SpecCtx {
            repo_root_name: "vantage-point".into(),
            os: "windows",
        },
    )
    .unwrap();
    let win_clippy = ship_win
        .phases
        .iter()
        .find(|p| p.id == "clippy")
        .expect("clippy phase");
    assert_eq!(win_clippy.cmd[0], "cargo");

    // app:swap:full の契約（detached + 4 段すべてに VP_SWAP_RESTART_DAEMON=1）
    let full = find_chain(&entries, "app:swap:full").expect("app:swap:full");
    assert_eq!(full.label, "App Swap (Full + Daemon)");
    assert_eq!(full.slot, "app-swap");
    assert!(full.detached);
    let phase_ids: Vec<&str> = full.phases.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(phase_ids, vec!["preflight", "build", "swap", "launch"]);
    for phase in &full.phases {
        assert_eq!(
            phase.env.get("VP_SWAP_RESTART_DAEMON").map(String::as_str),
            Some("1"),
            "phase '{}' に VP_SWAP_RESTART_DAEMON=1 が必要",
            phase.id
        );
    }

    // tidy / dev:gc の Reborn 2 段ゲート契約
    for (id, slot, first_id, second_id) in [
        ("tidy", "repo-tidy", "scan", "apply"),
        ("dev:gc", "cargo-build", "dry-run", "collect"),
    ] {
        let spec = find_chain(&entries, id).expect(id);
        assert_eq!(spec.slot, slot);
        assert_eq!(spec.phases.len(), 2);
        assert_eq!(spec.phases[0].id, first_id);
        assert_eq!(spec.phases[0].max_rounds, 1);
        assert_eq!(spec.phases[0].reborn_exit, Some(75));
        assert_eq!(spec.phases[1].id, second_id);
    }

    // plugins:update の 4 Phase 契約（Claude → Antigravity → Codex → Report）
    let pu = find_chain(&entries, "plugins:update").expect("plugins:update");
    assert_eq!(pu.label, "Plugins Update");
    assert_eq!(pu.slot, "plugins-update");
    assert!(!pu.detached);
    let pu_phases: Vec<(&str, &str, &str)> = pu
        .phases
        .iter()
        .map(|p| {
            (
                p.id.as_str(),
                p.label.as_str(),
                p.cmd.last().map(String::as_str).unwrap_or(""),
            )
        })
        .collect();
    assert_eq!(
        pu_phases,
        vec![
            ("claude", "Claude", "plugins-claude"),
            ("agy", "Antigravity", "plugins-agy"),
            ("codex", "Codex", "plugins-codex"),
            ("report", "Report", "plugins-report"),
        ]
    );

    // session:title の 3 Phase 契約（session_title_watcher の TITLE_CHAIN_ID / TITLE_CHAIN_PHASES と一致）
    let st = find_chain(&entries, "session:title").expect("session:title");
    assert_eq!(st.slot, "session:title");
    assert!(!st.detached);
    let st_phases: Vec<(&str, &str)> = st
        .phases
        .iter()
        .map(|p| (p.id.as_str(), p.label.as_str()))
        .collect();
    assert_eq!(
        st_phases,
        vec![
            ("collect", "Collect Context"),
            ("infer", "Generate Title (JA)"),
            ("apply", "Apply Title"),
        ]
    );
}

struct InlineLauncher;

impl WorkerLauncher for InlineLauncher {
    fn spawn_process(&self, _store: &ChainStore, _run: &ChainRun) -> Result<u32, WorkerError> {
        Ok(std::process::id())
    }
    fn uses_launchd(&self) -> bool {
        false
    }
    fn worker_binary(&self) -> Option<PathBuf> {
        None
    }
    fn launch_env(&self) -> LaunchEnv {
        LaunchEnv::default()
    }
    fn bootstrap(&self, _plist: &Path) -> Result<(), WorkerError> {
        Ok(())
    }
    fn bootout(&self, _label: &str) {}
}

struct AliveLiveness;

impl Liveness for AliveLiveness {
    fn pid_alive(&self, _pid: u32) -> Option<bool> {
        Some(true)
    }
    fn launchd_alive(&self, _label: &str) -> Option<bool> {
        Some(true)
    }
}

#[cfg(unix)]
fn write_executable(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
#[test]
fn app_swap_full_delivers_restart_daemon_env_under_launchd_scrubbing() {
    let tmp = tempfile::tempdir().unwrap();
    let root = stage_repo_chains(tmp.path());
    let entries = discover_chains(&root);
    let mut spec = find_chain(&entries, "app:swap:full")
        .expect("app:swap:full")
        .clone();

    let env_dump = tmp.path().join("seen-env.log");
    let probe_bin = tmp.path().join("probe-swap.sh");
    write_executable(
        &probe_bin,
        &format!(
            "#!/bin/sh\necho \"$1:RESTART=${{VP_SWAP_RESTART_DAEMON:-unset}}:LANE=${{VP_LANE:-unset}}\" >> '{}'\n",
            env_dump.display()
        ),
    );
    for p in &mut spec.phases {
        p.cmd = vec![probe_bin.to_string_lossy().into_owned(), p.id.clone()];
    }

    let store = ChainStore::at(tmp.path().join("state"));
    let run_id = "0000000000001-swapfull";
    let mut run = new_run(run_id.into(), &root, &spec, 1);
    // launchd job として起動された状態（VP_* scrubbing が有効になる経路）を再現
    run.launchd_label = Some(format!("club.chronista.vantage-point.chain.{run_id}"));
    store.save(&run).unwrap();

    let settled = run_worker_with(
        &store,
        run_id,
        &AliveLiveness,
        &InlineLauncher,
        run.launchd_label.as_deref(),
    )
    .unwrap();
    assert_eq!(settled.state, ChainRunState::Succeeded);

    let logged = fs::read_to_string(&env_dump).unwrap();
    let lines: Vec<&str> = logged.lines().collect();
    assert_eq!(
        lines,
        vec![
            "preflight:RESTART=1:LANE=unset",
            "build:RESTART=1:LANE=unset",
            "swap:RESTART=1:LANE=unset",
            "launch:RESTART=1:LANE=unset",
        ],
        "launchd worker の scrubbing 下でも全 4 phase に VP_SWAP_RESTART_DAEMON=1 が確実に届く"
    );
}

#[cfg(unix)]
#[test]
fn tidy_and_dev_gc_pause_on_targets_then_apply_after_resume_and_skip_when_clean() {
    let tmp = tempfile::tempdir().unwrap();
    let root = stage_repo_chains(tmp.path());
    let entries = discover_chains(&root);

    let calls_log = tmp.path().join("calls.log");
    let mode_file = tmp.path().join("mode.txt");

    // 本物の /opt/homebrew/bin/vp や実環境には一切触れず、隔離 fake binary で契約を検証する
    let fake_vp = tmp.path().join("bin/fake-vp");
    write_executable(
        &fake_vp,
        &format!(
            r#"#!/bin/sh
echo "vp:$*" >> '{calls}'
mode="$(cat '{mode}')"
case "$*" in
  *--apply*)
    echo "applied"
    ;;
  *--json*)
    if [ "$mode" = "dirty" ]; then
      cat <<'JSON'
{{"apply":false,"repos":[{{"name":"vantage-point","root":"/tmp/vantage-point","vp_dir":{{"entries":[{{"name":"stale.log","kind":"clutter","files":1,"bytes":12}}],"evacuation":null}},"prunable_worktrees":{{"worktrees":[],"pruned":false,"error":null}},"lanes":{{"held":null,"lanes":[],"removed":[],"error":null}},"sweep":{{"status":"skipped","reason":"skip"}},"hygiene":{{"status":"skipped","reason":"skip"}}}}],"scratch":{{"root":"/tmp/scratch","ttl_days":7,"expired_files":0,"expired_dirs":0,"expired_bytes":0,"applied":false,"errors":[]}},"warnings":[]}}
JSON
    else
      cat <<'JSON'
{{"apply":false,"repos":[{{"name":"vantage-point","root":"/tmp/vantage-point","vp_dir":{{"entries":[{{"name":"wing-files.kdl","kind":"legacy","rename_to":"sub-files.kdl","files":1,"bytes":4}}],"evacuation":null}},"prunable_worktrees":{{"worktrees":[],"pruned":false,"error":null}},"lanes":{{"held":null,"lanes":[{{"name":"wip-a","verdict":"keep","reason":"unmerged"}}],"removed":[],"error":null}},"sweep":{{"status":"skipped","reason":"skip"}},"hygiene":{{"status":"skipped","reason":"skip"}}}}],"scratch":{{"root":"/tmp/scratch","ttl_days":7,"expired_files":0,"expired_dirs":0,"expired_bytes":0,"applied":false,"errors":[]}},"warnings":[]}}
JSON
    fi
    ;;
esac
"#,
            calls = calls_log.display(),
            mode = mode_file.display(),
        ),
    );

    let fake_mise = tmp.path().join("bin/fake-mise");
    write_executable(
        &fake_mise,
        &format!(
            r#"#!/bin/sh
echo "mise:DRY=${{VP_GC_DRY:-0}}:$*" >> '{calls}'
mode="$(cat '{mode}')"
if [ "${{VP_GC_DRY:-0}}" = "1" ]; then
  if [ "$mode" = "dirty" ]; then
    echo "> [kill] target/debug/incremental (42 MB)"
    echo "> [i] DRY — 実行すると上記が消える"
  else
    echo "> [i] target/ = 10 MB  (DRY — 消さない)"
    echo "[INFO] Would clean: 0 B"
    echo "> [i] DRY — 実行すると上記が消える"
  fi
fi
"#,
            calls = calls_log.display(),
            mode = mode_file.display(),
        ),
    );

    // target/ ディレクトリを用意（dev:gc が target/ 存在確認を通るようにする）
    fs::create_dir_all(root.join("target")).unwrap();

    let with_fake_bins = |spec: &vp_chains::ChainSpec| {
        let mut s = spec.clone();
        for p in &mut s.phases {
            p.env
                .insert("VP_BIN".into(), fake_vp.to_string_lossy().into_owned());
            p.env.insert(
                "VP_MISE_BIN".into(),
                fake_mise.to_string_lossy().into_owned(),
            );
        }
        s
    };

    let store = ChainStore::at(tmp.path().join("state"));

    // 1. tidy: 対象あり → Round 1 で exit 75 (Reborn 一時停止) → Resume 後に Round 2 で通過 → Phase 2 apply 実行
    fs::write(&mode_file, "dirty").unwrap();
    fs::write(&calls_log, "").unwrap();
    let tidy_spec = with_fake_bins(find_chain(&entries, "tidy").expect("tidy"));
    let tidy_dirty = new_run("0000000000010-tidydirty".into(), &root, &tidy_spec, 10);
    store.save(&tidy_dirty).unwrap();

    let paused = run_worker_with(
        &store,
        &tidy_dirty.run_id,
        &AliveLiveness,
        &InlineLauncher,
        None,
    )
    .unwrap();
    assert!(
        matches!(
            paused.state,
            ChainRunState::Reborn {
                phase_index: 0,
                round: 1,
                ceiling: 1,
                ..
            }
        ),
        "回収対象がある時は Reborn で一時停止する: {:?}",
        paused.state
    );
    let calls_before_resume = fs::read_to_string(&calls_log).unwrap();
    assert!(
        !calls_before_resume.contains("--apply"),
        "Resume 前に --apply を呼んではいけない: {calls_before_resume}"
    );

    resume_run(&store, &tidy_dirty.run_id, None, None, &InlineLauncher).unwrap();
    let finished = run_worker_with(
        &store,
        &tidy_dirty.run_id,
        &AliveLiveness,
        &InlineLauncher,
        None,
    )
    .unwrap();
    assert_eq!(finished.state, ChainRunState::Succeeded);
    let calls_after_resume = fs::read_to_string(&calls_log).unwrap();
    assert!(
        calls_after_resume.contains("vp:tidy --repo vantage-point --apply"),
        "Resume 承認後に --apply が走る: {calls_after_resume}"
    );

    // 2. tidy: 対象なし → Reborn せずそのまま Succeeded（未承認の --apply も呼ばない）
    fs::write(&mode_file, "clean").unwrap();
    fs::write(&calls_log, "").unwrap();
    let tidy_clean = new_run("0000000000011-tidyclean".into(), &root, &tidy_spec, 11);
    store.save(&tidy_clean).unwrap();
    let clean_done = run_worker_with(
        &store,
        &tidy_clean.run_id,
        &AliveLiveness,
        &InlineLauncher,
        None,
    )
    .unwrap();
    assert_eq!(clean_done.state, ChainRunState::Succeeded);
    let clean_calls = fs::read_to_string(&calls_log).unwrap();
    assert!(
        !clean_calls.contains("--apply"),
        "対象 0 件で素通りした時は --apply を呼ばない: {clean_calls}"
    );

    // 3. dev:gc: 対象あり → Reborn 一時停止 → Resume 後に collect 実行
    fs::write(&mode_file, "dirty").unwrap();
    fs::write(&calls_log, "").unwrap();
    let gc_spec = with_fake_bins(find_chain(&entries, "dev:gc").expect("dev:gc"));
    let gc_dirty = new_run("0000000000012-gcdirty".into(), &root, &gc_spec, 12);
    store.save(&gc_dirty).unwrap();

    let gc_paused = run_worker_with(
        &store,
        &gc_dirty.run_id,
        &AliveLiveness,
        &InlineLauncher,
        None,
    )
    .unwrap();
    assert!(matches!(
        gc_paused.state,
        ChainRunState::Reborn {
            phase_index: 0,
            round: 1,
            ceiling: 1,
            ..
        }
    ));
    assert!(
        !fs::read_to_string(&calls_log)
            .unwrap()
            .contains("mise:DRY=0:run dev:gc"),
        "Resume 前に本回収を走らせない"
    );

    resume_run(&store, &gc_dirty.run_id, None, None, &InlineLauncher).unwrap();
    let gc_finished = run_worker_with(
        &store,
        &gc_dirty.run_id,
        &AliveLiveness,
        &InlineLauncher,
        None,
    )
    .unwrap();
    assert_eq!(gc_finished.state, ChainRunState::Succeeded);
    assert!(
        fs::read_to_string(&calls_log)
            .unwrap()
            .contains("mise:DRY=0:run dev:gc"),
        "Resume 承認後に mise run dev:gc が走る"
    );

    // 4. dev:gc: 対象なし → Reborn せずそのまま Succeeded（本回収は skip）
    fs::write(&mode_file, "clean").unwrap();
    fs::write(&calls_log, "").unwrap();
    let gc_clean = new_run("0000000000013-gcclean".into(), &root, &gc_spec, 13);
    store.save(&gc_clean).unwrap();
    let gc_clean_done = run_worker_with(
        &store,
        &gc_clean.run_id,
        &AliveLiveness,
        &InlineLauncher,
        None,
    )
    .unwrap();
    assert_eq!(gc_clean_done.state, ChainRunState::Succeeded);
    assert!(
        !fs::read_to_string(&calls_log)
            .unwrap()
            .contains("mise:DRY=0:run dev:gc"),
        "対象 0 件の時は本回収を走らせない"
    );
}

#[cfg(unix)]
#[test]
fn session_title_chain_runs_three_phases_passing_proposed_title_once() {
    let tmp = tempfile::tempdir().unwrap();
    let root = stage_repo_chains(tmp.path());
    let entries = discover_chains(&root);
    let mut spec = find_chain(&entries, "session:title")
        .expect("session:title")
        .clone();

    let calls_log = tmp.path().join("title-calls.log");
    let fake_vp = tmp.path().join("bin/fake-vp-title");
    write_executable(
        &fake_vp,
        &format!(
            r#"#!/bin/sh
echo "$*" >> '{calls}'
case "$*" in
  "bokka status --json")
    cat <<'JSON'
{{"probe":{{"endpoint":"http://127.0.0.1:39281","ok":true,"latency_ms":4,"models":["way-sft-plamo-3-8b-chat"]}},"diagnosis":[]}}
JSON
    ;;
  *"--stage collect"*)
    echo "[vp lane rename --auto] vantage-point/lead#1: 文脈 240 文字（live:watcher）"
    ;;
  *"--stage infer"*)
    echo "[vp lane rename --auto] vantage-point/lead#1 候補: 常駐推論と母語命名（保存していません）"
    ;;
  *"--stage apply --proposed 常駐推論と母語命名"*)
    echo "[vp lane rename --auto] vantage-point/lead#1 → 常駐推論と母語命名"
    ;;
  *)
    echo "unexpected args: $*" >&2
    exit 1
    ;;
esac
"#,
            calls = calls_log.display()
        ),
    );

    for p in &mut spec.phases {
        p.env
            .insert("VP_BIN".into(), fake_vp.to_string_lossy().into_owned());
    }

    let store = ChainStore::at(tmp.path().join("state"));
    let run = new_run("0000000000020-sesstitle".into(), &root, &spec, 20);
    store.save(&run).unwrap();

    let done = run_worker_with(&store, &run.run_id, &AliveLiveness, &InlineLauncher, None).unwrap();
    assert_eq!(done.state, ChainRunState::Succeeded);

    let logged = fs::read_to_string(&calls_log).unwrap();
    let lines: Vec<&str> = logged.lines().collect();
    assert_eq!(
        lines,
        vec![
            "bokka status --json",
            "lane rename --auto --stage collect",
            "lane rename --auto --stage infer",
            "lane rename --auto --stage apply --proposed 常駐推論と母語命名",
        ]
    );
}
