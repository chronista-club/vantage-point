//! 外部（Agent）が自分で進める run — `begin` / `step` / `reborn` / `finish` / `fail`（一時停止からの再開は
//! [`crate::worker::resume_run`]。worker の run と同じ口）。
//!
//! `reborn` は「いまの輪をもう 1 周」（`Outcome::Reborn`）。周の上限（`--max-rounds`）に届いたら run は
//! Reborn（一時停止）になり、`resume` で上限を延ばすまで `step` / `reborn` を受け付けない。
//!
//! worker を持たない run なので、CLI / MCP の呼び出しの合間は誰も生きていない。代わりに `lease_until_ms`
//! を持たせ、その時刻までは幽霊として回収しない（[`crate::run::reap_decision`]）。`step` のたびに延ばし、
//! 呼ばれなくなったら lease 切れで Failed にする。
//!
//! worker や launchd が進める run は、ここからは進めない（書き手が二人になって状態が壊れる）。

use std::fs;
use std::io::Write;
use std::path::Path;

use nostos::{Outcome, Voyage};

use crate::run::{
    CEILING_REACHED_NOTE, ChainRun, ChainRunState, ChainStore, RunCursor, RunPhase, TraceOutcome,
    TraceStep, new_run_id, now_ms, tail_log,
};
use crate::spec::{MAX_LABEL_BYTES, MAX_PHASES, MAX_ROUNDS, valid_ident};
use crate::topology::{Checkpoint, Transition};
use crate::worker::{WorkerError, entropy};

/// lease の既定（秒）。
pub const DEFAULT_LEASE_SECS: u64 = 1800;
/// lease の上限（秒）。止まった Agent の run を何日も Running に残さない。
pub const MAX_LEASE_SECS: u64 = 24 * 3600;
/// ログに足す 1 行の上限。
const MAX_MESSAGE_BYTES: usize = 4096;

/// `begin` の入力。
#[derive(Debug, Clone, Default)]
pub struct BeginRequest {
    pub chain_id: String,
    pub label: Option<String>,
    /// phase の表示名（1..=16）。
    pub phases: Vec<String>,
    pub slot: Option<String>,
    pub ttl_secs: Option<u64>,
    pub notify_to: Option<String>,
    /// 各 phase が 1 回の突入で回ってよい周（`1..=32`、既定 1）。`reborn` で周を進める。
    pub max_rounds: Option<u32>,
}

fn refused(msg: impl Into<String>) -> WorkerError {
    WorkerError::Refused(msg.into())
}

pub(crate) fn lease_ms(ttl_secs: Option<u64>) -> u64 {
    ttl_secs
        .unwrap_or(DEFAULT_LEASE_SECS)
        .clamp(1, MAX_LEASE_SECS)
        .saturating_mul(1000)
}

/// phase の表示名から id を作る（`build-sign` の形）。
///
/// 空、または既にある id と被ったら `-2`、`-3`… を足して一意にする。
/// フォールバックの `phase-N` をそのまま返すと、先に `phase-2` があるときに
/// 2 番目の無名 phase が同じ id になる。
fn phase_id(label: &str, index: usize, taken: &[RunPhase]) -> String {
    let mut id: String = label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    id.truncate(48);
    if id.is_empty() {
        id = format!("phase-{}", index + 1);
    }
    let base = id.clone();
    let mut n = 2u32;
    while taken.iter().any(|p| p.id == id) {
        let suffix = format!("-{n}");
        let room = 48usize.saturating_sub(suffix.len());
        let head = &base[..room.min(base.len())];
        id = format!("{head}{suffix}");
        n += 1;
        if n > 64 {
            id = format!("p{index}-{n}");
            break;
        }
    }
    id
}

/// ログに 1 行足す（改行・制御文字は空白にする）。
pub(crate) fn append_log(
    store: &ChainStore,
    run: &ChainRun,
    line: &str,
) -> Result<(), WorkerError> {
    let path = store.log_path_of(run)?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut clean: String = line
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if clean.len() > MAX_MESSAGE_BYTES {
        let mut cut = MAX_MESSAGE_BYTES;
        while !clean.is_char_boundary(cut) {
            cut -= 1;
        }
        clean.truncate(cut);
    }
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(f, "{clean}")?;
    Ok(())
}

/// 外部が進める run のログに 1 行足す（phase は動かさない）。航跡の補足（文脈の量・候補名など）に使う。
pub fn append_message(store: &ChainStore, run: &ChainRun, line: &str) -> Result<(), WorkerError> {
    ensure_external(run)?;
    append_log(store, run, line)
}

/// 外部が進める run か（worker / launchd が持つ run ではない）。
fn ensure_external(run: &ChainRun) -> Result<(), WorkerError> {
    if run.lease_until_ms.is_none() || run.launchd_label.is_some() {
        return Err(refused(format!(
            "run '{}' は worker / launchd が進めている（begin で始めた run だけを step / finish / fail できる）",
            run.run_id
        )));
    }
    if !run.state.is_active() {
        return Err(refused(format!(
            "run '{}' は既に終わっている（{}）",
            run.run_id,
            run.state.label()
        )));
    }
    Ok(())
}

/// 外部が進める run を `Running{0}` で始める。
pub fn begin_external(
    store: &ChainStore,
    repo_root: &Path,
    req: BeginRequest,
) -> Result<ChainRun, WorkerError> {
    if !valid_ident(&req.chain_id) {
        return Err(refused(format!(
            "chain id '{}' は [a-zA-Z0-9:_-]+",
            req.chain_id
        )));
    }
    let slot = req.slot.unwrap_or_else(|| req.chain_id.clone());
    if !valid_ident(&slot) {
        return Err(refused(format!("slot '{slot}' は [a-zA-Z0-9:_-]+")));
    }
    if req.phases.is_empty() || req.phases.len() > MAX_PHASES {
        return Err(refused(format!("phase は 1〜{MAX_PHASES} 個")));
    }
    let max_rounds = req.max_rounds.unwrap_or(1);
    if !(1..=MAX_ROUNDS).contains(&max_rounds) {
        return Err(refused(format!("--max-rounds は 1〜{MAX_ROUNDS}")));
    }
    let mut phases: Vec<RunPhase> = Vec::with_capacity(req.phases.len());
    for (i, label) in req.phases.iter().enumerate() {
        let label = label.trim();
        if label.is_empty() || label.len() > MAX_LABEL_BYTES {
            return Err(refused(format!(
                "phase {} の名前が空、または長すぎる",
                i + 1
            )));
        }
        let mut phase = RunPhase::external(phase_id(label, i, &phases), label.to_string());
        phase.max_rounds = max_rounds;
        phases.push(phase);
    }
    let label = req
        .label
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty() && l.len() <= MAX_LABEL_BYTES)
        .unwrap_or_else(|| req.chain_id.clone());
    let now = now_ms();
    let run = ChainRun {
        version: crate::run::RUN_FORMAT_VERSION,
        run_id: new_run_id(now, entropy()),
        chain_id: req.chain_id,
        label,
        repo_root: repo_root.to_path_buf(),
        slot,
        detached: false,
        phases,
        state: ChainRunState::Running {
            phase_index: 0,
            round: 1,
            ceiling: max_rounds,
        },
        created_at_ms: now,
        started_at_ms: Some(now),
        phase_started_at_ms: Some(now),
        finished_at_ms: None,
        worker_pid: None,
        launchd_label: None,
        log_path: None,
        notify_to: req.notify_to,
        lease_until_ms: Some(now + lease_ms(req.ttl_secs)),
        links: Vec::new(),
        resume_at: None,
        resumed_at_ms: None,
        link_depth: 0,
        trace: vec![TraceStep {
            phase_index: 0,
            round: 1,
            outcome: TraceOutcome::Entered,
        }],
    };
    store.save(&run)?;
    append_log(
        store,
        &run,
        &format!("▶ [1/{}] {} (begin)", run.phases.len(), run.phases[0].label),
    )?;
    Ok(run)
}

/// `--phase` の値（数値の index か phase id）を index にする（calculation）。
pub fn resolve_phase(run: &ChainRun, target: &str) -> Option<usize> {
    let t = target.trim();
    match t.parse::<usize>() {
        Ok(i) if i < run.phases.len() => Some(i),
        Ok(_) => None,
        Err(_) => run.phases.iter().position(|p| p.id == t),
    }
}

/// lock の中の run を 1 段進める（calculation を lock の中だけで行う）。
///
/// `next` を lock の外で計算すると、同じ snapshot を見た 2 つの `step` が同じ index を書いて
/// 1 段消える。ここはいまの `phase_index` からだけ次を決める。
fn apply_step(
    run: &mut ChainRun,
    phase: Option<&str>,
    ttl_secs: Option<u64>,
    now: u64,
) -> Result<(), WorkerError> {
    ensure_external(run)?;
    let ChainRunState::Running {
        phase_index, round, ..
    } = run.state
    else {
        return Err(refused("Running ではない run は step できない"));
    };
    let next = match phase {
        Some(p) => {
            let i = resolve_phase(run, p).ok_or_else(|| refused(format!("phase '{p}' が無い")))?;
            if i < phase_index {
                return Err(refused(format!(
                    "phase は戻せない（いま {} / 指定 {}）",
                    phase_index + 1,
                    i + 1
                )));
            }
            i
        }
        None => phase_index + 1,
    };
    run.record_phase_outcome(phase_index, round, TraceOutcome::Done);
    let total = run.phases.len();
    if next >= total {
        run.finish(ChainRunState::Succeeded, now);
    } else {
        run.record_phase_enter(next, 1);
        run.state = ChainRunState::Running {
            phase_index: next,
            round: 1,
            ceiling: run.phases[next].max_rounds,
        };
        run.phase_started_at_ms = Some(now);
        run.lease_until_ms = Some(now + lease_ms(ttl_secs));
    }
    Ok(())
}

/// いまの輪をもう 1 周進める（calculation。lock の中で当てる）。上限に届いていれば一時停止にする。
fn apply_reborn(
    run: &mut ChainRun,
    note: Option<&str>,
    ttl_secs: Option<u64>,
    now: u64,
) -> Result<(), WorkerError> {
    ensure_external(run)?;
    let Some(at) = run.state.cursor().filter(|_| run.state.is_active()) else {
        return Err(refused("Running ではない run は reborn できない"));
    };
    let topo = run
        .topology()
        .map_err(|e| refused(format!("phase の繋ぎ方が壊れている: {e}")))?;
    let note = note
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string);
    match topo
        .step(at.to_cursor(), Voyage::RoundTrip(Outcome::Reborn(note)))
        .map_err(|e| refused(e.to_string()))?
    {
        Transition::Next { cursor, .. } => {
            run.record_phase_outcome(at.phase_index, at.round, TraceOutcome::Reborn);
            let next = RunCursor::from_cursor(cursor);
            run.record_phase_enter(next.phase_index, next.round);
            run.state = next.running();
            run.phase_started_at_ms = Some(now);
            run.lease_until_ms = Some(now + lease_ms(ttl_secs));
        }
        Transition::Halted(Voyage::RoundTrip(Outcome::Reborn(Checkpoint { cursor, value }))) => {
            run.record_phase_outcome(at.phase_index, at.round, TraceOutcome::Reborn);
            let c = RunCursor::from_cursor(cursor);
            run.finish(
                ChainRunState::Reborn {
                    phase_index: c.phase_index,
                    round: c.round,
                    ceiling: c.ceiling,
                    note: Some(value.unwrap_or_else(|| CEILING_REACHED_NOTE.to_string())),
                },
                now,
            );
        }
        other => return Err(refused(format!("reborn の遷移が想定外: {other:?}"))),
    }
    Ok(())
}

/// いまの輪をもう 1 周（`Outcome::Reborn`）。上限に届いたら一時停止（`vp chain resume` で延長）。
pub fn reborn_external(
    store: &ChainStore,
    run_id: &str,
    message: Option<&str>,
    ttl_secs: Option<u64>,
) -> Result<ChainRun, WorkerError> {
    let mut lost: Option<WorkerError> = None;
    let run = store.transition(run_id, |r| {
        match apply_reborn(r, message, ttl_secs, now_ms()) {
            Ok(()) => true,
            Err(e) => {
                lost = Some(e);
                false
            }
        }
    })?;
    if let Some(e) = lost {
        return Err(e);
    }
    let line = match &run.state {
        ChainRunState::Reborn { round, ceiling, .. } => {
            format!("⏸ round {round}/{ceiling} で一時停止（resume で続ける）")
        }
        _ => format!("↻ {}", run.progress_label()),
    };
    append_log(store, &run, &line)?;
    Ok(run)
}

/// 次の phase へ進める（`phase` 指定があればそこへ。最後を抜けたら Succeeded）。lease を延ばす。
pub fn step_external(
    store: &ChainStore,
    run_id: &str,
    phase: Option<&str>,
    message: Option<&str>,
    ttl_secs: Option<u64>,
) -> Result<ChainRun, WorkerError> {
    let mut lost: Option<WorkerError> = None;
    let run = store.transition(run_id, |r| match apply_step(r, phase, ttl_secs, now_ms()) {
        Ok(()) => true,
        Err(e) => {
            lost = Some(e);
            false
        }
    })?;
    if let Some(e) = lost {
        return Err(e);
    }
    if let Some(m) = message {
        append_log(store, &run, m)?;
    }
    let total = run.phases.len();
    let line = match run.current_phase() {
        Some((i, p)) => format!("▶ [{}/{total}] {}", i + 1, p.label),
        None => format!("✓ {}", run.state.label()),
    };
    append_log(store, &run, &line)?;
    Ok(run)
}

/// Succeeded にする。
pub fn finish_external(
    store: &ChainStore,
    run_id: &str,
    message: Option<&str>,
) -> Result<ChainRun, WorkerError> {
    settle_external(store, run_id, message, |_| ChainRunState::Succeeded)
}

/// Failed にする。
pub fn fail_external(
    store: &ChainStore,
    run_id: &str,
    error: &str,
    exit_code: Option<i32>,
) -> Result<ChainRun, WorkerError> {
    let error = error.trim();
    if error.is_empty() {
        return Err(refused("--error（失敗の理由）が要る"));
    }
    let error = error.to_string();
    let line = format!("✗ {error}");
    settle_external(store, run_id, Some(&line), move |r| {
        let at = r.state.cursor();
        ChainRunState::Failed {
            phase_index: at.map(|c| c.phase_index),
            round: at.map(|c| c.round),
            exit_code,
            error,
        }
    })
}

fn settle_external(
    store: &ChainStore,
    run_id: &str,
    message: Option<&str>,
    state_of: impl FnOnce(&ChainRun) -> ChainRunState,
) -> Result<ChainRun, WorkerError> {
    let mut lost: Option<WorkerError> = None;
    let run = store.transition(run_id, |r| {
        if let Err(e) = ensure_external(r) {
            lost = Some(e);
            return false;
        }
        let cursor = r.state.cursor();
        let state = state_of(r);
        if let Some(at) = cursor {
            let out = match &state {
                ChainRunState::Succeeded => TraceOutcome::Done,
                ChainRunState::Failed { .. } => TraceOutcome::Failed,
                _ => TraceOutcome::Entered,
            };
            r.record_phase_outcome(at.phase_index, at.round, out);
        }
        r.finish(state, now_ms());
        true
    })?;
    if let Some(e) = lost {
        return Err(e);
    }
    if let Some(m) = message {
        append_log(store, &run, m)?;
    }
    Ok(run)
}

/// run のログの末尾（既定 80 行）。
pub fn read_logs(store: &ChainStore, run_id: &str, lines: usize) -> Result<String, WorkerError> {
    let run = store.load(run_id)?;
    let path = store.log_path_of(&run)?;
    Ok(tail_log(&path, 64 * 1024, lines.clamp(1, 2000)).unwrap_or_default())
}

/// 終わった run をまとめて消す（`clear --settled`）。消した run id を返す。
pub fn clear_settled(store: &ChainStore) -> Vec<String> {
    store
        .list()
        .into_iter()
        .filter(|r| r.state.is_settled())
        .filter_map(|r| store.remove(&r.run_id).ok().map(|()| r.run_id))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notify::Notifier;
    use crate::run::{LEASE_EXPIRED_ERROR, LivenessObservation, apply_reap, reap_decision};
    use std::sync::{Arc, Mutex};

    fn store(tmp: &Path) -> (ChainStore, Arc<Mutex<Vec<String>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        (
            ChainStore::at(tmp.join("chains")).with_notifier(Notifier::Record(Arc::clone(&log))),
            log,
        )
    }

    fn begin(store: &ChainStore, notify: bool) -> ChainRun {
        begin_external(
            store,
            Path::new("/repo"),
            BeginRequest {
                chain_id: "release".into(),
                label: Some("Release v0.109.0".into()),
                phases: vec!["Gate".into(), "Build & Sign".into(), "Publish".into()],
                notify_to: notify.then(|| "agent@vp/x".to_string()),
                ..Default::default()
            },
        )
        .unwrap()
    }

    #[test]
    fn begin_step_finish_walks_the_fsm_and_notifies_once() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, notified) = store(tmp.path());
        let run = begin(&store, true);
        assert_eq!(run.state, ChainRunState::running(0));
        assert_eq!(
            run.phases.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
            vec!["gate", "build-sign", "publish"]
        );
        assert!(run.lease_until_ms.unwrap() >= run.created_at_ms + DEFAULT_LEASE_SECS * 1000);

        let r = step_external(&store, &run.run_id, None, Some("gate ok"), Some(60)).unwrap();
        assert_eq!(r.state, ChainRunState::running(1));
        let r = step_external(&store, &run.run_id, Some("publish"), None, None).unwrap();
        assert_eq!(r.state, ChainRunState::running(2));
        assert!(
            step_external(&store, &run.run_id, Some("0"), None, None).is_err(),
            "戻せない"
        );
        assert!(step_external(&store, &run.run_id, Some("nope"), None, None).is_err());
        assert!(notified.lock().unwrap().is_empty());

        let r = step_external(&store, &run.run_id, None, None, None).unwrap();
        assert_eq!(
            r.state,
            ChainRunState::Succeeded,
            "最後を抜けたら Succeeded"
        );
        assert_eq!(
            r.trace,
            vec![
                TraceStep {
                    phase_index: 0,
                    round: 1,
                    outcome: TraceOutcome::Done,
                },
                TraceStep {
                    phase_index: 1,
                    round: 1,
                    outcome: TraceOutcome::Done,
                },
                TraceStep {
                    phase_index: 2,
                    round: 1,
                    outcome: TraceOutcome::Done,
                },
            ],
        );

        // 0 -> publish(2) に直接飛んだ時は中間の index 1 は trace に載らない
        let skip_run = begin(&store, false);
        step_external(&store, &skip_run.run_id, Some("publish"), None, None).unwrap();
        let skip_done = finish_external(&store, &skip_run.run_id, None).unwrap();
        assert_eq!(
            skip_done.trace,
            vec![
                TraceStep {
                    phase_index: 0,
                    round: 1,
                    outcome: TraceOutcome::Done,
                },
                TraceStep {
                    phase_index: 2,
                    round: 1,
                    outcome: TraceOutcome::Done,
                },
            ],
            "step --phase publish でスキップした index 1 は trace に載らない"
        );
        assert_eq!(*notified.lock().unwrap(), vec![run.run_id.clone()]);
        // 終わった run は step / finish / fail できず、二度は知らせない
        assert!(finish_external(&store, &run.run_id, None).is_err());
        assert!(fail_external(&store, &run.run_id, "x", None).is_err());
        assert_eq!(notified.lock().unwrap().len(), 1);

        let log = read_logs(&store, &run.run_id, 80).unwrap();
        assert!(log.contains("gate ok"), "{log}");
        assert!(log.contains("▶ [3/3] Publish"), "{log}");
        assert!(log.contains("✓ Succeeded"), "{log}");
    }

    #[test]
    fn fail_and_cancel_also_notify() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, notified) = store(tmp.path());
        let a = begin(&store, true);
        let failed = fail_external(&store, &a.run_id, "gate red", Some(1)).unwrap();
        assert_eq!(
            failed.state,
            ChainRunState::Failed {
                phase_index: Some(0),
                round: Some(1),
                exit_code: Some(1),
                error: "gate red".into()
            }
        );
        let b = begin(&store, true);
        crate::worker::cancel_run(&store, &b.run_id).unwrap();
        let c = begin(&store, false);
        finish_external(&store, &c.run_id, Some("done")).unwrap();
        assert_eq!(
            *notified.lock().unwrap(),
            vec![a.run_id, b.run_id],
            "宛先の無い run は知らせない"
        );
        assert!(fail_external(&store, &c.run_id, " ", None).is_err());
    }

    #[test]
    fn lease_protects_driverless_runs_until_it_expires() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _) = store(tmp.path());
        let run = begin(&store, false);
        let none = LivenessObservation {
            pid_alive: None,
            launchd_alive: None,
        };
        let until = run.lease_until_ms.unwrap();
        // worker が居なくても、作成から猶予を過ぎても、lease の間は回収しない
        assert!(!reap_decision(&run, run.created_at_ms + 60_000, none));
        assert!(!reap_decision(&run, until - 1, none));
        assert!(reap_decision(&run, until, none));
        let mut reaped = run.clone();
        apply_reap(&mut reaped, until);
        assert!(
            matches!(reaped.state, ChainRunState::Failed { ref error, .. } if error == LEASE_EXPIRED_ERROR)
        );
    }

    #[test]
    fn worker_runs_cannot_be_driven_externally_and_input_is_validated() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _) = store(tmp.path());
        let spec = crate::spec::ChainSpec {
            id: "check".into(),
            label: "check".into(),
            description: None,
            slot: "s".into(),
            detached: false,
            phases: vec![crate::spec::ChainPhaseSpec::new(
                "p",
                "P",
                vec!["true".into()],
            )],
            links: vec![],
        };
        let worker_run =
            crate::run::new_run("0000000000001-aaaaaaaa".into(), Path::new("/r"), &spec, 1);
        store.save(&worker_run).unwrap();
        assert!(step_external(&store, &worker_run.run_id, None, None, None).is_err());
        assert!(finish_external(&store, &worker_run.run_id, None).is_err());

        let bad = |req: BeginRequest| begin_external(&store, Path::new("/r"), req).is_err();
        assert!(bad(BeginRequest {
            chain_id: "a b".into(),
            phases: vec!["x".into()],
            ..Default::default()
        }));
        assert!(bad(BeginRequest {
            chain_id: "a".into(),
            phases: vec![],
            ..Default::default()
        }));
        assert!(bad(BeginRequest {
            chain_id: "a".into(),
            phases: vec![" ".into()],
            ..Default::default()
        }));
        assert!(bad(BeginRequest {
            chain_id: "a".into(),
            phases: (0..17).map(|i| i.to_string()).collect(),
            ..Default::default()
        }));
    }

    #[test]
    fn reborn_spirals_pauses_at_the_ceiling_and_resume_extends_the_lease_run() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, notified) = store(tmp.path());
        let run = begin_external(
            &store,
            Path::new("/repo"),
            BeginRequest {
                chain_id: "review".into(),
                phases: vec!["Review".into(), "Ship".into()],
                max_rounds: Some(2),
                notify_to: Some("agent@vp/x".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            run.state,
            ChainRunState::Running {
                phase_index: 0,
                round: 1,
                ceiling: 2
            }
        );
        let r = reborn_external(&store, &run.run_id, Some("指摘 3 件"), None).unwrap();
        assert_eq!(
            r.state,
            ChainRunState::Running {
                phase_index: 0,
                round: 2,
                ceiling: 2
            }
        );
        // 上限の周で Reborn すると一時停止（終わりではない）し、止まったことを 1 回知らせる
        let paused = reborn_external(&store, &run.run_id, Some("まだ 1 件"), None).unwrap();
        assert_eq!(
            paused.state,
            ChainRunState::Reborn {
                phase_index: 0,
                round: 2,
                ceiling: 2,
                note: Some("まだ 1 件".into())
            }
        );
        assert_eq!(notified.lock().unwrap().len(), 1);
        assert!(step_external(&store, &run.run_id, None, None, None).is_err());
        assert!(reborn_external(&store, &run.run_id, None, None).is_err());

        // resume（外部の run）はその場で Running に戻り、lease が延びる。上限は延ばした分と比べる
        struct NoLaunch;
        impl crate::worker::WorkerLauncher for NoLaunch {
            fn spawn_process(&self, _: &ChainStore, _: &ChainRun) -> Result<u32, WorkerError> {
                panic!("外部の run は worker を起こさない")
            }
            fn uses_launchd(&self) -> bool {
                false
            }
            fn worker_binary(&self) -> Option<std::path::PathBuf> {
                None
            }
            fn launch_env(&self) -> crate::detached::LaunchEnv {
                crate::detached::LaunchEnv::default()
            }
            fn bootstrap(&self, _: &Path) -> Result<(), WorkerError> {
                unreachable!()
            }
            fn bootout(&self, _: &str) {}
        }
        let resumed =
            crate::worker::resume_run(&store, &run.run_id, Some(3), Some("続ける"), &NoLaunch)
                .unwrap();
        assert_eq!(
            resumed.state,
            ChainRunState::Running {
                phase_index: 0,
                round: 3,
                ceiling: 5
            }
        );
        assert!(resumed.finished_at_ms.is_none());
        assert!(resumed.lease_until_ms.unwrap() > paused.lease_until_ms.unwrap_or(0));
        assert!(crate::worker::resume_run(&store, &run.run_id, Some(0), None, &NoLaunch).is_err());
        // 次の輪は 1 周目から（上限はその輪の max_rounds）
        let r = step_external(&store, &run.run_id, None, None, None).unwrap();
        assert_eq!(
            r.state,
            ChainRunState::Running {
                phase_index: 1,
                round: 1,
                ceiling: 2
            }
        );
        let log = read_logs(&store, &run.run_id, 80).unwrap();
        assert!(log.contains("⏸ round 2/2"), "{log}");
        assert!(log.contains("▶ resume → round 3/5 — 続ける"), "{log}");
        assert!(
            begin_external(
                &store,
                Path::new("/r"),
                BeginRequest {
                    chain_id: "x".into(),
                    phases: vec!["a".into()],
                    max_rounds: Some(33),
                    ..Default::default()
                }
            )
            .is_err()
        );
    }

    #[test]
    fn clear_settled_keeps_active_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _) = store(tmp.path());
        let active = begin(&store, false);
        let done = begin(&store, false);
        finish_external(&store, &done.run_id, None).unwrap();
        assert_eq!(clear_settled(&store), vec![done.run_id]);
        assert_eq!(store.list().len(), 1);
        assert_eq!(store.list()[0].run_id, active.run_id);
    }

    #[test]
    fn phase_ids_stay_unique_when_the_fallback_collides() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _) = store(tmp.path());
        let run = begin_external(
            &store,
            Path::new("/repo"),
            BeginRequest {
                chain_id: "c".into(),
                phases: vec!["phase-2".into(), "!!!".into(), "phase-2".into()],
                ..Default::default()
            },
        )
        .unwrap();
        let ids: Vec<&str> = run.phases.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids.len(), 3);
        assert_eq!(
            ids.iter().collect::<std::collections::BTreeSet<_>>().len(),
            3,
            "{ids:?}"
        );
        assert_eq!(ids[0], "phase-2");
        assert_ne!(ids[1], "phase-2");
    }

    #[test]
    fn apply_step_advances_the_run_it_is_given() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, _) = store(tmp.path());
        let mut run = begin(&store, false);
        // 同じ run に 2 回当てると 2 段進む。lock の外で計算した next を後から書くと、2 回目も同じ段になる。
        apply_step(&mut run, None, Some(10), 1_000).unwrap();
        assert_eq!(run.state, ChainRunState::running(1));
        apply_step(&mut run, None, None, 2_000).unwrap();
        assert_eq!(run.state, ChainRunState::running(2));
        assert_eq!(run.lease_until_ms, Some(2_000 + DEFAULT_LEASE_SECS * 1000));
    }
}
