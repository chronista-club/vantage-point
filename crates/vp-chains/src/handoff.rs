//! launchd に引き渡した run（swap の detached job）の書き手 — `vp chain swap-handoff` / `swap-phase` /
//! `swap-finish` の本体。
//!
//! `scripts/mise/swap_detached.rb` は run の状態ファイルを直接読み書きせず、この 3 つを `vp chain` 経由で
//! 呼ぶ（状態ファイルの形の正本は [`crate::run_kdl`] の 1 箇所だけ）。どれも run の lock の中で
//! read-modify-write し、終状態への遷移は [`ChainStore::transition`] で行うので、`notify_to` への
//! wire 通知は「今回初めて終状態に入った時」に lock の外で 1 回だけ起きる。
//!
//! - handoff: 受付直後。4 phase・launchd の label・ログを書いて Running{0} にする（所有が launchd の job に移る。
//!   以後 Chains の worker は進めない）。同じ label の引き渡しが済んでいれば何もしない
//! - phase: phase を進める（終わった run は巻き戻さない）
//! - finish: Succeeded / Failed にする（終わった run は触らない）

use std::path::{Path, PathBuf};

use crate::run::{ChainRun, ChainRunState, ChainStore, RUN_FORMAT_VERSION, RunPhase, now_ms};
use crate::worker::WorkerError;

/// swap の chain id（R-Peek の Chains から起こした時は定義の id を引き継ぐ）。
pub const SWAP_CHAIN_ID: &str = "app:swap:detached";
/// swap の slot。
pub const SWAP_SLOT: &str = "app-swap";
/// swap の job が進める 4 phase（id, 表示名）。
pub const SWAP_PHASES: [(&str, &str); 4] = [
    ("preflight", "Preflight"),
    ("build", "Build & Sign"),
    ("swap", "Stop & Swap"),
    ("launch", "Launch & Ready"),
];

/// `swap-handoff` の入力。
#[derive(Debug, Clone)]
pub struct HandoffRequest {
    pub run_id: String,
    pub repo_root: PathBuf,
    pub launchd_label: String,
    pub log_path: PathBuf,
}

/// 書き換えの結果。`wrote = false` は「状態がもう先へ進んでいたので何もしなかった」。
#[derive(Debug, Clone)]
pub struct HandoffOutcome {
    pub run: ChainRun,
    pub wrote: bool,
}

/// CLI から打った swap の run（Chains の定義を経ない。Queued で起こして handoff が Running{0} にする）。
#[must_use]
pub fn new_swap_run(run_id: &str, repo_root: &Path, now_ms: u64) -> ChainRun {
    ChainRun {
        version: RUN_FORMAT_VERSION,
        run_id: run_id.to_string(),
        chain_id: SWAP_CHAIN_ID.to_string(),
        label: SWAP_CHAIN_ID.to_string(),
        repo_root: repo_root.to_path_buf(),
        slot: SWAP_SLOT.to_string(),
        detached: true,
        phases: Vec::new(),
        state: ChainRunState::Queued,
        created_at_ms: now_ms,
        started_at_ms: None,
        phase_started_at_ms: None,
        finished_at_ms: None,
        worker_pid: None,
        launchd_label: None,
        log_path: None,
        notify_to: None,
        lease_until_ms: None,
    }
}

/// 引き渡しを書く（calculation）。同じ label の引き渡しが済んでいれば `false`。
pub fn apply_handoff(run: &mut ChainRun, req: &HandoffRequest, now_ms: u64) -> bool {
    if run.launchd_label.as_deref() == Some(req.launchd_label.as_str()) {
        return false;
    }
    run.phases = SWAP_PHASES
        .iter()
        .map(|(id, label)| RunPhase {
            id: (*id).to_string(),
            label: (*label).to_string(),
            cmd: Vec::new(),
            env: Default::default(),
        })
        .collect();
    run.launchd_label = Some(req.launchd_label.clone());
    run.log_path = Some(req.log_path.clone());
    run.state = ChainRunState::Running { phase_index: 0 };
    run.started_at_ms.get_or_insert(now_ms);
    run.phase_started_at_ms = Some(now_ms);
    true
}

/// phase を進める（calculation）。終わった run は `false`（巻き戻さない）。
pub fn apply_phase(run: &mut ChainRun, index: usize, worker_pid: Option<u32>, now_ms: u64) -> bool {
    if !run.state.is_active() {
        return false;
    }
    run.state = ChainRunState::Running { phase_index: index };
    run.phase_started_at_ms = Some(now_ms);
    if let Some(pid) = worker_pid {
        run.worker_pid = Some(pid);
    }
    true
}

/// 結末を書く（calculation）。終わった run は `false`。Failed は走っていた phase を残す。
pub fn apply_finish(run: &mut ChainRun, error: Option<&str>, now_ms: u64) -> bool {
    if !run.state.is_active() {
        return false;
    }
    let state = match error {
        None => ChainRunState::Succeeded,
        Some(e) => ChainRunState::Failed {
            phase_index: match run.state {
                ChainRunState::Running { phase_index } => Some(phase_index),
                _ => None,
            },
            exit_code: None,
            error: e.to_string(),
        },
    };
    run.finish(state, now_ms);
    true
}

/// 受付直後の引き渡し（`vp chain swap-handoff`）。run が無ければ swap の run として起こす。
pub fn handoff(store: &ChainStore, req: &HandoffRequest) -> Result<HandoffOutcome, WorkerError> {
    let mut wrote = false;
    let run = store.upsert(
        &req.run_id,
        || new_swap_run(&req.run_id, &req.repo_root, now_ms()),
        |r| {
            wrote = apply_handoff(r, req, now_ms());
            wrote
        },
    )?;
    Ok(HandoffOutcome { run, wrote })
}

/// phase を進める（`vp chain swap-phase`）。引き渡し済みの run だけを進める。
pub fn phase(
    store: &ChainStore,
    run_id: &str,
    index: usize,
    worker_pid: Option<u32>,
) -> Result<HandoffOutcome, WorkerError> {
    let mut wrote = false;
    let mut refused = None;
    let run = store.update(run_id, |r| {
        if r.launchd_label.is_none() {
            refused = Some(format!("run '{run_id}' は launchd に引き渡されていない"));
            return false;
        }
        if index >= r.phases.len() {
            refused = Some(format!(
                "phase {index} は無い（run '{run_id}' は {} phase）",
                r.phases.len()
            ));
            return false;
        }
        wrote = apply_phase(r, index, worker_pid, now_ms());
        wrote
    })?;
    match refused {
        Some(msg) => Err(WorkerError::Refused(msg)),
        None => Ok(HandoffOutcome { run, wrote }),
    }
}

/// 結末を書く（`vp chain swap-finish`）。`error` が `None` なら Succeeded。
/// 今回初めて終状態に入った時だけ、store の通知が `notify_to` へ 1 回送る。
pub fn finish(
    store: &ChainStore,
    run_id: &str,
    error: Option<&str>,
) -> Result<HandoffOutcome, WorkerError> {
    let mut wrote = false;
    let mut refused = false;
    let run = store.transition(run_id, |r| {
        if r.launchd_label.is_none() {
            refused = true;
            return false;
        }
        wrote = apply_finish(r, error, now_ms());
        wrote
    })?;
    if refused {
        return Err(WorkerError::Refused(format!(
            "run '{run_id}' は launchd に引き渡されていない"
        )));
    }
    Ok(HandoffOutcome { run, wrote })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notify::Notifier;
    use std::sync::{Arc, Mutex};

    fn req(id: &str, label: &str) -> HandoffRequest {
        HandoffRequest {
            run_id: id.into(),
            repo_root: PathBuf::from("/repo"),
            launchd_label: label.into(),
            log_path: PathBuf::from("/state/swap/x.log"),
        }
    }

    #[test]
    fn cli_swap_creates_a_run_and_handoff_is_idempotent_per_label() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ChainStore::at(tmp.path());
        let out = handoff(&store, &req("swap-1", "club.x.swap.1")).unwrap();
        assert!(out.wrote);
        let run = store.load("swap-1").unwrap();
        assert_eq!(run.chain_id, SWAP_CHAIN_ID);
        assert_eq!(run.slot, SWAP_SLOT);
        assert!(run.detached);
        assert_eq!(run.state, ChainRunState::Running { phase_index: 0 });
        assert_eq!(
            run.phases
                .iter()
                .map(|p| p.label.as_str())
                .collect::<Vec<_>>(),
            ["Preflight", "Build & Sign", "Stop & Swap", "Launch & Ready"]
        );
        assert_eq!(run.launchd_label.as_deref(), Some("club.x.swap.1"));
        assert_eq!(
            run.log_path.as_deref(),
            Some(Path::new("/state/swap/x.log"))
        );
        assert_eq!(run.worker_pid, None, "job の ruby が起きるまで pid は無い");
        assert!(store.run_path("swap-1").unwrap().exists());

        // 同じ label の二度目は何もしない（進んだ phase を Running{0} に戻さない）
        phase(&store, "swap-1", 2, None).unwrap();
        let again = handoff(&store, &req("swap-1", "club.x.swap.1")).unwrap();
        assert!(!again.wrote);
        assert_eq!(again.run.state, ChainRunState::Running { phase_index: 2 });
    }

    #[test]
    fn adopted_run_keeps_its_label_and_notify_target() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ChainStore::at(tmp.path());
        let mut run = new_swap_run("0001-abc", Path::new("/r"), 1);
        run.label = "Swap".into();
        run.state = ChainRunState::Running { phase_index: 0 };
        run.worker_pid = Some(4242);
        run.started_at_ms = Some(5);
        run.notify_to = Some("agent@vantage-point/x".into());
        run.phases = vec![RunPhase {
            id: "submit".into(),
            label: "Submit".into(),
            cmd: vec!["mise".into()],
            env: Default::default(),
        }];
        store.save(&run).unwrap();
        handoff(&store, &req("0001-abc", "club.x.swap.2")).unwrap();
        let after = store.load("0001-abc").unwrap();
        assert_eq!(after.label, "Swap", "Chains の定義の表示名は残す");
        assert_eq!(after.notify_to.as_deref(), Some("agent@vantage-point/x"));
        assert_eq!(after.started_at_ms, Some(5), "開始時刻は引き継ぐ");
        assert_eq!(after.phases.len(), 4);
        assert!(after.phases.iter().all(|p| p.cmd.is_empty()));
    }

    #[test]
    fn phase_and_finish_notify_once_and_never_rewind() {
        let tmp = tempfile::tempdir().unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let store = ChainStore::at(tmp.path()).with_notifier(Notifier::Record(log.clone()));
        handoff(&store, &req("swap-2", "club.x.swap.2")).unwrap();
        let p = phase(&store, "swap-2", 0, Some(777)).unwrap();
        assert_eq!(p.run.worker_pid, Some(777));
        phase(&store, "swap-2", 2, None).unwrap();
        assert_eq!(store.load("swap-2").unwrap().worker_pid, Some(777));
        assert!(phase(&store, "swap-2", 4, None).is_err(), "無い phase");

        // notify_to が無ければ通知しない
        let first = finish(&store, "swap-2", Some("readiness timeout")).unwrap();
        assert!(first.wrote);
        assert_eq!(
            first.run.state,
            ChainRunState::Failed {
                phase_index: Some(2),
                exit_code: None,
                error: "readiness timeout".into()
            }
        );
        assert!(first.run.finished_at_ms.is_some());
        assert!(log.lock().unwrap().is_empty());

        let second = finish(&store, "swap-2", None).unwrap();
        assert!(!second.wrote, "終わった run は触らない");
        let back = phase(&store, "swap-2", 3, None).unwrap();
        assert!(!back.wrote, "終わった run は巻き戻さない");
        assert!(matches!(
            store.load("swap-2").unwrap().state,
            ChainRunState::Failed { .. }
        ));

        // notify_to があれば、終状態に入った 1 回だけ
        handoff(&store, &req("swap-3", "club.x.swap.3")).unwrap();
        store
            .update("swap-3", |r| {
                r.notify_to = Some("agent@vp".into());
                true
            })
            .unwrap();
        finish(&store, "swap-3", None).unwrap();
        finish(&store, "swap-3", None).unwrap();
        finish(&store, "swap-3", Some("late")).unwrap();
        assert_eq!(*log.lock().unwrap(), vec!["swap-3".to_string()]);
        assert_eq!(
            store.load("swap-3").unwrap().state,
            ChainRunState::Succeeded
        );
    }

    #[test]
    fn phase_and_finish_refuse_runs_not_handed_to_launchd() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ChainStore::at(tmp.path());
        assert!(matches!(
            phase(&store, "missing", 0, None),
            Err(WorkerError::Store(crate::run::StoreError::NotFound(_)))
        ));
        let mut run = new_swap_run("plain", Path::new("/r"), 1);
        run.phases = vec![RunPhase {
            id: "a".into(),
            label: "A".into(),
            cmd: vec!["true".into()],
            env: Default::default(),
        }];
        store.save(&run).unwrap();
        assert!(phase(&store, "plain", 0, None).is_err());
        assert!(finish(&store, "plain", None).is_err());
        assert_eq!(store.load("plain").unwrap().state, ChainRunState::Queued);
        assert!(
            handoff(&store, &req("../x", "l")).is_err(),
            "run id を検める"
        );
    }
}
