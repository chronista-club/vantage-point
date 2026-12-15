//! 隔離 worker — run を 1 本、GUI とも daemon とも別の process で最後まで進める。
//!
//! - [`enqueue_and_spawn`]: Queued の run を保存し、`vp chain worker --run-id <id>` を独立した process group で
//!   起こす（stdio は null、GUI が落ちても・再起動しても worker は進む）
//! - [`run_worker`]: slot を FIFO で取り、phase を順に実行し、状態を書く。phase の子には
//!   `vp_paths::spawn_env` で補った PATH と `VP_CHAIN_RUN_ID` / `VP_CHAIN_PHASE_INDEX` / `VP_CHAIN_STATE_DIR` を渡す
//! - [`cancel_run`] / [`clear_run`]
//!
//! launchd への引き渡し（`app:swap:detached`）: phase の子（`mise run app:swap:detached`）が `vp chain swap-handoff` で
//! `launchd_label` を書いたら、それ以降の進行は launchd 側の ruby（`vp chain swap-*`）が持つ。worker は状態に触らずに抜ける。

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::liveness::{Liveness, SystemLiveness};
use crate::run::{
    CHAIN_BIN_ENV, ChainRun, ChainRunState, ChainStore, PHASE_INDEX_ENV, RUN_ID_ENV, STATE_DIR_ENV,
    StoreError, new_run, new_run_id, now_ms,
};
use crate::spec::ChainSpec;

/// slot の空きを待つ間隔。
const SLOT_POLL: Duration = Duration::from_millis(500);
/// phase の子を見張る間隔（終了と cancel の確認）。
const CHILD_POLL: Duration = Duration::from_millis(200);
/// cancel で SIGTERM を送ってから SIGKILL までの猶予。
const KILL_GRACE: Duration = Duration::from_secs(3);

/// worker / enqueue の失敗。
#[derive(Debug, thiserror::Error)]
pub enum WorkerError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Refused(String),
}

// ── enqueue ──────────────────────────────────────────────────────────────────────────────────

pub(crate) fn entropy() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos() as u64);
    (u64::from(std::process::id()) << 32) ^ nanos ^ COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// worker に使う `vp`（自分が `vp` ならそれ、隣に `vp` があればそれ、無ければ補った PATH から探す）。
#[must_use]
pub fn resolve_vp_binary() -> Option<PathBuf> {
    let name = if cfg!(windows) { "vp.exe" } else { "vp" };
    if let Ok(exe) = std::env::current_exe() {
        if exe.file_name().is_some_and(|n| n == name) {
            return Some(exe);
        }
        if let Some(sibling) = exe.parent().map(|d| d.join(name))
            && sibling.is_file()
        {
            return Some(sibling);
        }
    }
    let path = vp_paths::spawn_env::augmented_spawn_path();
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|c| c.is_file())
}

/// 子を GUI / CLI から切り離す（自分の process group を持たせ、端末や親の signal を受けない）。
pub(crate) fn detach(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
}

/// Queued の run を保存し、`vp chain worker --run-id <id>` を起こす。`notify_to` は終状態の wire の宛先。
pub fn enqueue_and_spawn(
    store: &ChainStore,
    repo_root: &Path,
    spec: &ChainSpec,
    notify_to: Option<String>,
) -> Result<ChainRun, WorkerError> {
    let Some(vp) = resolve_vp_binary() else {
        return Err(WorkerError::Refused(
            "worker に使う vp が見つからない（実行ファイルの隣と PATH を探した）".to_string(),
        ));
    };
    enqueue_and_spawn_with(store, repo_root, spec, notify_to, &vp)
}

/// [`enqueue_and_spawn`] の worker の binary を指定できる版（テスト用）。
pub fn enqueue_and_spawn_with(
    store: &ChainStore,
    repo_root: &Path,
    spec: &ChainSpec,
    notify_to: Option<String>,
    worker_bin: &Path,
) -> Result<ChainRun, WorkerError> {
    let now = now_ms();
    let mut run = new_run(new_run_id(now, entropy()), repo_root, spec, now);
    run.notify_to = notify_to;
    store.save(&run)?;

    let mut cmd = Command::new(worker_bin);
    cmd.args(["chain", "worker", "--run-id", &run.run_id])
        .env(STATE_DIR_ENV, store.root())
        .env("PATH", vp_paths::spawn_env::augmented_spawn_path())
        .current_dir(repo_root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    detach(&mut cmd);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("worker を起動できない: {e}");
            store.transition(&run.run_id, |r| {
                r.finish(
                    ChainRunState::Failed {
                        phase_index: None,
                        exit_code: None,
                        error: msg.clone(),
                    },
                    now_ms(),
                );
                true
            })?;
            return Err(WorkerError::Refused(msg));
        }
    };
    let pid = child.id();
    let run = store.update(&run.run_id, |r| {
        if r.worker_pid.is_none() {
            r.worker_pid = Some(pid);
            true
        } else {
            false
        }
    })?;
    // 終わった子を回収する（長生きする GUI に zombie を残さない）。GUI が先に終わっても worker は進む
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(run)
}

// ── worker ───────────────────────────────────────────────────────────────────────────────────

/// slot を FIFO で取る。自分より前（先に作られた Queued、または走っている run）が同じ slot に無く、
/// lock が取れた時に返す。待っている間に Cancelled になったら `None`。
fn acquire_slot(
    store: &ChainStore,
    run_id: &str,
    probe: &dyn Liveness,
) -> Result<Option<fs::File>, WorkerError> {
    let me = store.load(run_id)?;
    let path = store.slot_lock_path(&me.slot);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    loop {
        let runs = store.list_reconciled(probe);
        let Some(me) = runs.iter().find(|r| r.run_id == run_id) else {
            return Err(StoreError::NotFound(run_id.to_string()).into());
        };
        if !me.state.is_active() {
            return Ok(None);
        }
        let ahead = runs.iter().any(|r| {
            r.run_id != me.run_id
                && r.slot == me.slot
                && r.state.is_active()
                && (matches!(r.state, ChainRunState::Running { .. })
                    || (r.created_at_ms, &r.run_id) < (me.created_at_ms, &me.run_id))
        });
        if !ahead {
            let f = crate::run::open_private(&path, false)?;
            if f.try_lock().is_ok() {
                return Ok(Some(f));
            }
        }
        std::thread::sleep(SLOT_POLL);
    }
}

/// phase 1 本の結末。
enum PhaseOutcome {
    Exited(Option<i32>),
    SpawnFailed(String),
    Cancelled,
}

fn log_line(log: &mut fs::File, line: &str) {
    let _ = writeln!(log, "{line}");
    let _ = log.flush();
}

fn kill_child(child: &mut Child) {
    #[cfg(unix)]
    {
        if let Ok(pgid) = libc::pid_t::try_from(child.id()) {
            // SAFETY: 子は自分の process group（pgid = 子の pid）を持つので、その group にだけ届く
            unsafe {
                libc::killpg(pgid, libc::SIGTERM);
            }
            let deadline = Instant::now() + KILL_GRACE;
            while Instant::now() < deadline {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    return;
                }
                std::thread::sleep(CHILD_POLL);
            }
            unsafe {
                libc::killpg(pgid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn run_phase(store: &ChainStore, run: &ChainRun, index: usize, log: &mut fs::File) -> PhaseOutcome {
    let phase = &run.phases[index];
    let Some((program, args)) = phase.cmd.split_first() else {
        return PhaseOutcome::SpawnFailed(format!("phase '{}' に cmd が無い", phase.id));
    };
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(&run.repo_root)
        .envs(&phase.env)
        // GUI（LaunchServices）の最小 PATH では mise / cargo / git が見つからないので補う
        .env("PATH", vp_paths::spawn_env::augmented_spawn_path())
        .env(RUN_ID_ENV, &run.run_id)
        .env(PHASE_INDEX_ENV, index.to_string())
        .env(STATE_DIR_ENV, store.root())
        .stdin(Stdio::null());
    // phase の中の書き手（swap の ruby）が状態を書く時は、この run を書いている `vp` と同じものを使う
    if let Some(vp) = resolve_vp_binary() {
        cmd.env(CHAIN_BIN_ENV, vp);
    }
    match (log.try_clone(), log.try_clone()) {
        (Ok(out), Ok(err)) => {
            cmd.stdout(Stdio::from(out)).stderr(Stdio::from(err));
        }
        _ => {
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return PhaseOutcome::SpawnFailed(format!("{program} を起動できない: {e}")),
    };
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return PhaseOutcome::Exited(status.code()),
            Ok(None) => {}
            Err(e) => return PhaseOutcome::SpawnFailed(format!("子の状態を読めない: {e}")),
        }
        if store
            .load(&run.run_id)
            .is_ok_and(|r| r.state == ChainRunState::Cancelled)
        {
            kill_child(&mut child);
            return PhaseOutcome::Cancelled;
        }
        std::thread::sleep(CHILD_POLL);
    }
}

/// `index` の phase が走っている状態のままなら、終状態にする（引き渡し・cancel 済みなら触らない）。
fn finish_if_running(
    store: &ChainStore,
    run_id: &str,
    index: usize,
    state: ChainRunState,
) -> Result<ChainRun, WorkerError> {
    Ok(store.transition(run_id, |r| {
        if r.state == (ChainRunState::Running { phase_index: index }) && r.launchd_label.is_none() {
            r.finish(state.clone(), now_ms());
            true
        } else {
            false
        }
    })?)
}

/// `vp chain worker --run-id <id>` の本体。
pub fn run_worker(store: &ChainStore, run_id: &str) -> Result<ChainRun, WorkerError> {
    run_worker_with(store, run_id, &SystemLiveness)
}

fn run_worker_with(
    store: &ChainStore,
    run_id: &str,
    probe: &dyn Liveness,
) -> Result<ChainRun, WorkerError> {
    let pid = std::process::id();
    let run = store.update(run_id, |r| {
        r.worker_pid = Some(pid);
        true
    })?;
    if !run.state.is_active() {
        return Ok(run);
    }
    let Some(_slot) = acquire_slot(store, run_id, probe)? else {
        return Ok(store.load(run_id)?);
    };

    let log_path = store.default_log_path(run_id)?;
    if let Some(dir) = log_path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;

    let total = run.phases.len();
    for index in 0..total {
        let run = store.update(run_id, |r| {
            if !r.state.is_active() || r.launchd_label.is_some() {
                return false;
            }
            let now = now_ms();
            if r.started_at_ms.is_none() {
                r.started_at_ms = Some(now);
            }
            r.phase_started_at_ms = Some(now);
            r.state = ChainRunState::Running { phase_index: index };
            true
        })?;
        if run.state != (ChainRunState::Running { phase_index: index })
            || run.launchd_label.is_some()
        {
            return Ok(run);
        }
        let phase = &run.phases[index];
        log_line(
            &mut log,
            &format!(
                "▶ [{}/{total}] {} — {}",
                index + 1,
                phase.label,
                phase.cmd.join(" ")
            ),
        );
        let started = Instant::now();
        match run_phase(store, &run, index, &mut log) {
            PhaseOutcome::Exited(Some(0)) => {
                log_line(
                    &mut log,
                    &format!(
                        "✓ [{}/{total}] {} ({:.1}s)",
                        index + 1,
                        phase.label,
                        started.elapsed().as_secs_f64()
                    ),
                );
                let after = store.load(run_id)?;
                if after.launchd_label.is_some() {
                    log_line(
                        &mut log,
                        "↪ launchd に引き渡した（以後の進行は launchd の job が書く）",
                    );
                    return Ok(after);
                }
                if !after.state.is_active() {
                    return Ok(after);
                }
            }
            PhaseOutcome::Exited(code) => {
                let error = match code {
                    Some(c) => format!("exit code {c}"),
                    None => "signal で終了".to_string(),
                };
                log_line(
                    &mut log,
                    &format!("✗ [{}/{total}] {} — {error}", index + 1, phase.label),
                );
                return finish_if_running(
                    store,
                    run_id,
                    index,
                    ChainRunState::Failed {
                        phase_index: Some(index),
                        exit_code: code,
                        error,
                    },
                );
            }
            PhaseOutcome::SpawnFailed(error) => {
                log_line(
                    &mut log,
                    &format!("✗ [{}/{total}] {} — {error}", index + 1, phase.label),
                );
                return finish_if_running(
                    store,
                    run_id,
                    index,
                    ChainRunState::Failed {
                        phase_index: Some(index),
                        exit_code: None,
                        error,
                    },
                );
            }
            PhaseOutcome::Cancelled => {
                log_line(&mut log, "■ cancelled");
                return Ok(store.load(run_id)?);
            }
        }
    }
    finish_if_running(
        store,
        run_id,
        total.saturating_sub(1),
        ChainRunState::Succeeded,
    )
}

// ── cancel / clear ───────────────────────────────────────────────────────────────────────────

/// Queued / Running の run を Cancelled にする（走っている phase は worker が見つけて止める）。
/// launchd に引き渡した swap は止めない（途中で止めると `/Applications` が欠けたままになりうる）。
pub fn cancel_run(store: &ChainStore, run_id: &str) -> Result<ChainRun, WorkerError> {
    let mut refused: Option<String> = None;
    let run = store.transition(run_id, |r| match r.state {
        ChainRunState::Queued => {
            r.finish(ChainRunState::Cancelled, now_ms());
            true
        }
        ChainRunState::Running { .. } if r.launchd_label.is_some() => {
            refused =
                Some("launchd に引き渡した run（app:swap:detached）は cancel できない".to_string());
            false
        }
        ChainRunState::Running { .. } => {
            r.finish(ChainRunState::Cancelled, now_ms());
            true
        }
        _ => {
            refused = Some(format!(
                "run '{run_id}' は既に終わっている（{}）",
                r.state.label()
            ));
            false
        }
    })?;
    match refused {
        Some(msg) => Err(WorkerError::Refused(msg)),
        None => Ok(run),
    }
}

/// 終わった run の記録を消す。
pub fn clear_run(store: &ChainStore, run_id: &str) -> Result<(), WorkerError> {
    Ok(store.remove(run_id)?)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::spec::ChainPhaseSpec;
    use std::collections::BTreeMap;

    fn spec(id: &str, slot: &str, cmds: &[&str]) -> ChainSpec {
        ChainSpec {
            id: id.to_string(),
            label: id.to_string(),
            description: None,
            slot: slot.to_string(),
            detached: false,
            phases: cmds
                .iter()
                .enumerate()
                .map(|(i, c)| ChainPhaseSpec {
                    id: format!("p{i}"),
                    label: format!("Phase {i}"),
                    cmd: vec!["/bin/sh".into(), "-c".into(), (*c).to_string()],
                    env: BTreeMap::from([("CHAIN_TEST".to_string(), format!("v{i}"))]),
                })
                .collect(),
        }
    }

    fn enqueue(store: &ChainStore, root: &Path, spec: &ChainSpec) -> ChainRun {
        let now = now_ms();
        let run = new_run(new_run_id(now, entropy()), root, spec, now);
        store.save(&run).unwrap();
        run
    }

    #[test]
    fn phases_run_in_order_with_env_and_log_then_succeed() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ChainStore::at(tmp.path().join("chains"));
        let root = tmp.path();
        let run = enqueue(
            &store,
            root,
            &spec(
                "ok",
                "s",
                &[
                    "echo one $CHAIN_TEST $VP_CHAIN_PHASE_INDEX > out.txt",
                    "echo two $VP_CHAIN_RUN_ID >> out.txt; echo to-log",
                ],
            ),
        );
        let done = run_worker(&store, &run.run_id).unwrap();
        assert_eq!(done.state, ChainRunState::Succeeded);
        assert_eq!(done.worker_pid, Some(std::process::id()));
        assert!(done.started_at_ms.is_some() && done.finished_at_ms.is_some());
        let out = std::fs::read_to_string(root.join("out.txt")).unwrap();
        assert_eq!(out, format!("one v0 0\ntwo {}\n", run.run_id));
        let log = std::fs::read_to_string(store.default_log_path(&run.run_id).unwrap()).unwrap();
        assert!(log.contains("▶ [1/2] Phase 0"), "{log}");
        assert!(log.contains("to-log"), "{log}");
        assert!(log.contains("✓ [2/2] Phase 1"), "{log}");
    }

    #[test]
    fn failing_phase_stops_the_chain_with_exit_code() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ChainStore::at(tmp.path().join("chains"));
        let run = enqueue(
            &store,
            tmp.path(),
            &spec("bad", "s", &["exit 3", "touch never"]),
        );
        let done = run_worker(&store, &run.run_id).unwrap();
        assert_eq!(
            done.state,
            ChainRunState::Failed {
                phase_index: Some(0),
                exit_code: Some(3),
                error: "exit code 3".into()
            }
        );
        assert!(!tmp.path().join("never").exists());
    }

    #[test]
    fn missing_program_fails_without_panicking() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ChainStore::at(tmp.path().join("chains"));
        let mut s = spec("missing", "s", &["true"]);
        s.phases[0].cmd = vec!["definitely-not-a-real-program-xyz".into()];
        let run = enqueue(&store, tmp.path(), &s);
        let done = run_worker(&store, &run.run_id).unwrap();
        assert!(matches!(
            done.state,
            ChainRunState::Failed {
                exit_code: None,
                ..
            }
        ));
    }

    #[test]
    fn cancel_while_running_kills_the_phase() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ChainStore::at(tmp.path().join("chains"));
        let run = enqueue(
            &store,
            tmp.path(),
            &spec("slow", "s", &["sleep 30", "touch never"]),
        );
        let id = run.run_id.clone();
        let store2 = store.clone();
        let handle = std::thread::spawn(move || run_worker(&store2, &id));
        let deadline = Instant::now() + Duration::from_secs(5);
        while store.load(&run.run_id).unwrap().state == ChainRunState::Queued {
            assert!(Instant::now() < deadline, "Running にならない");
            std::thread::sleep(Duration::from_millis(20));
        }
        let started = Instant::now();
        cancel_run(&store, &run.run_id).unwrap();
        let done = handle.join().unwrap().unwrap();
        assert_eq!(done.state, ChainRunState::Cancelled);
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!tmp.path().join("never").exists());
        // 終わった run は cancel できない・clear できる
        assert!(cancel_run(&store, &run.run_id).is_err());
        clear_run(&store, &run.run_id).unwrap();
        assert!(store.list().is_empty());
    }

    #[test]
    fn cancelled_while_queued_never_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ChainStore::at(tmp.path().join("chains"));
        let run = enqueue(&store, tmp.path(), &spec("q", "s", &["touch ran"]));
        cancel_run(&store, &run.run_id).unwrap();
        let done = run_worker(&store, &run.run_id).unwrap();
        assert_eq!(done.state, ChainRunState::Cancelled);
        assert!(!tmp.path().join("ran").exists());
    }

    #[test]
    fn same_slot_runs_one_at_a_time_in_fifo_order() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ChainStore::at(tmp.path().join("chains"));
        let first = enqueue(
            &store,
            tmp.path(),
            &spec(
                "a",
                "shared",
                &["echo a-start >> order; sleep 1; echo a-end >> order"],
            ),
        );
        std::thread::sleep(Duration::from_millis(5));
        let second = enqueue(
            &store,
            tmp.path(),
            &spec("b", "shared", &["echo b >> order"]),
        );
        // 後の run の worker を先に起こしても、先の run が終わるまで待つ
        let (s2, id2) = (store.clone(), second.run_id.clone());
        let h2 = std::thread::spawn(move || run_worker(&s2, &id2));
        std::thread::sleep(Duration::from_millis(300));
        let (s1, id1) = (store.clone(), first.run_id.clone());
        let h1 = std::thread::spawn(move || run_worker(&s1, &id1));
        assert_eq!(h1.join().unwrap().unwrap().state, ChainRunState::Succeeded);
        assert_eq!(h2.join().unwrap().unwrap().state, ChainRunState::Succeeded);
        let order = std::fs::read_to_string(tmp.path().join("order")).unwrap();
        assert_eq!(order, "a-start\na-end\nb\n");
    }

    #[test]
    fn handoff_to_launchd_leaves_the_state_to_the_external_writer() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ChainStore::at(tmp.path().join("chains"));
        let run = enqueue(
            &store,
            tmp.path(),
            &spec("swap", "app-swap", &["true", "touch never"]),
        );
        // phase 0 の子（swap の ruby の代わり）が走っている間に、引き渡しを書く（`vp chain swap-handoff` と同じ口）
        let go = tmp.path().join("go");
        let script = format!("while [ ! -f {go:?} ]; do sleep 0.02; done");
        let mut s = spec("swap", "app-swap", &[&script, "touch never"]);
        s.detached = true;
        let run2 = new_run(run.run_id.clone(), tmp.path(), &s, run.created_at_ms);
        store.save(&run2).unwrap();
        let (st, id) = (store.clone(), run.run_id.clone());
        let writer = std::thread::spawn(move || {
            while st.load(&id).unwrap().state != (ChainRunState::Running { phase_index: 0 }) {
                std::thread::sleep(Duration::from_millis(10));
            }
            crate::handoff::handoff(
                &st,
                &crate::handoff::HandoffRequest {
                    run_id: id.clone(),
                    repo_root: std::path::PathBuf::from("/r"),
                    launchd_label: "club.chronista.vantage-point.swap.t".into(),
                    log_path: std::path::PathBuf::from("/l.log"),
                },
            )
            .unwrap();
            crate::handoff::phase(&st, &id, 1, None).unwrap();
            std::fs::write(go, "").unwrap();
        });
        let done = run_worker(&store, &run.run_id).unwrap();
        writer.join().unwrap();
        assert_eq!(done.state, ChainRunState::Running { phase_index: 1 });
        assert_eq!(
            done.launchd_label.as_deref(),
            Some("club.chronista.vantage-point.swap.t")
        );
        assert!(
            !tmp.path().join("never").exists(),
            "引き渡し後の phase は走らせない"
        );
        // 引き渡した run は cancel できない
        assert!(cancel_run(&store, &run.run_id).is_err());
    }
}
