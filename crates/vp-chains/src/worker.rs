//! 隔離 worker — run を 1 本、GUI とも daemon とも別の process で最後まで進める。
//!
//! - [`enqueue_and_spawn`]: Queued の run を保存し、worker を起こす（[`launch`]）。`detached` の chain は
//!   macOS では launchd の job（[`crate::detached`]）、それ以外は独立した process group の `vp chain __worker`
//! - [`run_worker`]: slot を FIFO で取り、輪（phase）をルーティング核（[`crate::topology`]）の通りに回し、状態を書く。
//!   phase の子には `vp_paths::spawn_env` で補った PATH と `VP_CHAIN_RUN_ID` / `VP_CHAIN_PHASE_INDEX` /
//!   `VP_CHAIN_ROUND` / `VP_CHAIN_CEILING` / `VP_CHAIN_STATE_DIR` を渡す
//! - 1 つの輪の結末: exit 0 = Done、`reborn_exit` の code = Reborn（もう 1 周）、それ以外 = Failed。
//!   周の上限に届いた Reborn は run を Reborn（一時停止）にして slot を返し、worker は抜ける
//! - Succeeded で終わったら、chain の `links` を同じ repo で順に起こす（鎖同士の連結。親の結果は変えない）
//! - [`resume_run`]: 一時停止中の run の上限を延ばして続きから起こし直す
//! - [`cancel_run`] / [`clear_run`]

use std::fs;
use std::io::Write;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use nostos::{Outcome, Voyage};

use crate::detached::{self, LaunchEnv};
use crate::liveness::{Liveness, SystemLiveness};
use crate::run::{
    CEILING_ENV, CEILING_REACHED_NOTE, CHAIN_BIN_ENV, ChainRun, ChainRunState, ChainStore,
    PHASE_INDEX_ENV, ROUND_ENV, RUN_ID_ENV, RunCursor, STATE_DIR_ENV, StoreError, TraceOutcome,
    new_run, new_run_id, now_ms,
};
use crate::spec::{ChainSpec, MAX_ROUNDS};
use crate::topology::{Checkpoint, Transition};

/// slot の空きを待つ間隔。
const SLOT_POLL: Duration = Duration::from_millis(500);
/// phase の子を見張る間隔（終了と cancel の確認）。
const CHILD_POLL: Duration = Duration::from_millis(200);
/// cancel で SIGTERM を送ってから SIGKILL までの猶予。
const KILL_GRACE: Duration = Duration::from_secs(3);
/// 1 回の worker が回す輪の総数の上限（`on_done` / `on_failed` で前へ戻るループの暴走止め）。
pub const MAX_TOTAL_STEPS: usize = 256;
/// `links` で連鎖起動できる深さの上限（A → B → A … の循環を止める）。
pub const MAX_LINK_DEPTH: u32 = 8;
/// launchd の worker が phase の子に引き継いでよい `VP_*`（それ以外の lane の識別子は消す）。
const KEPT_VP_ENV: &[&str] = &["VP_PROFILE", "VP_SWAP_RESTART_DAEMON"];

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

fn refused(msg: impl Into<String>) -> WorkerError {
    WorkerError::Refused(msg.into())
}

// ── launcher ─────────────────────────────────────────────────────────────────────────────────

/// worker を起こす口（本物の OS か、テストの記録）。
pub trait WorkerLauncher {
    /// `vp chain __worker --run-id <id>` を独立した process で起こし、pid を返す。
    fn spawn_process(&self, store: &ChainStore, run: &ChainRun) -> Result<u32, WorkerError>;
    /// detached の chain を launchd の job にするか（macOS の本物だけ `true`）。
    fn uses_launchd(&self) -> bool;
    /// detached の worker に退避する `vp`。
    fn worker_binary(&self) -> Option<PathBuf>;
    /// job に渡す環境。
    fn launch_env(&self) -> LaunchEnv;
    /// plist を launchd に登録して起こす。
    fn bootstrap(&self, plist: &Path) -> Result<(), WorkerError>;
    /// launchd の job を外す（best-effort。自分の job なら自分も終わる）。
    fn bootout(&self, label: &str);
}

/// 本物の OS で起こす。
#[derive(Debug, Clone)]
pub struct SystemLauncher {
    pub worker_bin: Option<PathBuf>,
}

impl SystemLauncher {
    /// worker に使う `vp` を探して作る（[`resolve_vp_binary`]）。
    #[must_use]
    pub fn detect() -> Self {
        Self {
            worker_bin: resolve_vp_binary(),
        }
    }

    fn bin(&self) -> Result<&Path, WorkerError> {
        self.worker_bin.as_deref().ok_or_else(|| {
            refused("worker に使う vp が見つからない（実行ファイルの隣と PATH を探した）")
        })
    }
}

impl WorkerLauncher for SystemLauncher {
    fn spawn_process(&self, store: &ChainStore, run: &ChainRun) -> Result<u32, WorkerError> {
        let mut cmd = Command::new(self.bin()?);
        cmd.args(["chain", "__worker", "--run-id", &run.run_id])
            // launchd の worker から起こした links の worker に、親の job の label を持たせない
            // （持たせると、抜ける時に親の退避物を消して親の job を bootout する）
            .env_remove(detached::LAUNCHD_LABEL_ENV)
            .env(STATE_DIR_ENV, store.root())
            .env("PATH", vp_paths::spawn_env::augmented_spawn_path())
            .current_dir(&run.repo_root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        detach(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|e| refused(format!("worker を起動できない: {e}")))?;
        let pid = child.id();
        // 終わった子を回収する（長生きする GUI に zombie を残さない）。GUI が先に終わっても worker は進む
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(pid)
    }

    fn uses_launchd(&self) -> bool {
        cfg!(target_os = "macos")
    }

    fn worker_binary(&self) -> Option<PathBuf> {
        self.worker_bin.clone()
    }

    fn launch_env(&self) -> LaunchEnv {
        LaunchEnv::current()
    }

    #[cfg(target_os = "macos")]
    fn bootstrap(&self, plist: &Path) -> Result<(), WorkerError> {
        let run = |program: &str, args: &[&std::ffi::OsStr]| -> Result<(), WorkerError> {
            let out = Command::new(program)
                .args(args)
                .stdin(Stdio::null())
                .output()?;
            if out.status.success() {
                Ok(())
            } else {
                Err(refused(format!(
                    "{program} が失敗: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                )))
            }
        };
        // JSON の plist を XML にする（launchd は XML / binary の plist しか読まない）
        run(
            "/usr/bin/plutil",
            &["-convert".as_ref(), "xml1".as_ref(), plist.as_os_str()],
        )?;
        // SAFETY: getuid は失敗しない
        let domain = format!("gui/{}", unsafe { libc::getuid() });
        run(
            "/bin/launchctl",
            &["bootstrap".as_ref(), domain.as_ref(), plist.as_os_str()],
        )
    }

    #[cfg(not(target_os = "macos"))]
    fn bootstrap(&self, _plist: &Path) -> Result<(), WorkerError> {
        Err(refused("launchd は macOS だけ"))
    }

    #[cfg(target_os = "macos")]
    fn bootout(&self, label: &str) {
        // SAFETY: getuid は失敗しない
        let target = format!("gui/{}/{label}", unsafe { libc::getuid() });
        let _ = Command::new("/bin/launchctl")
            .args(["bootout", &target])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    #[cfg(not(target_os = "macos"))]
    fn bootout(&self, _label: &str) {}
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
        // launchd の worker は `<chains>/bin/vp-<tag>` に退避した自分自身（`vp` という名前ではない）
        let staged = detached::is_staged_binary(&exe, ChainStore::from_env().root());
        // 退避した binary は worker が抜ける時に消える。消えた後に起きた子（links の worker など）は PATH へ倒す
        if (staged || exe.file_name().is_some_and(|n| n == name)) && exe.is_file() {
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

/// Queued の run を保存し、worker を起こす。`notify_to` は止まった時の wire の宛先。
pub fn enqueue_and_spawn(
    store: &ChainStore,
    repo_root: &Path,
    spec: &ChainSpec,
    notify_to: Option<String>,
) -> Result<ChainRun, WorkerError> {
    enqueue_with(store, repo_root, spec, notify_to, &SystemLauncher::detect())
}

/// [`enqueue_and_spawn`] の起こし方を指定できる版。
pub fn enqueue_with(
    store: &ChainStore,
    repo_root: &Path,
    spec: &ChainSpec,
    notify_to: Option<String>,
    launcher: &dyn WorkerLauncher,
) -> Result<ChainRun, WorkerError> {
    let now = now_ms();
    let mut run = new_run(new_run_id(now, entropy()), repo_root, spec, now);
    run.notify_to = notify_to;
    store.save(&run)?;
    launch(store, &run.run_id, launcher)
}

/// Queued の run の worker を起こす（enqueue と resume の共通）。起こせなければ run を Failed にする。
pub fn launch(
    store: &ChainStore,
    run_id: &str,
    launcher: &dyn WorkerLauncher,
) -> Result<ChainRun, WorkerError> {
    let run = store.load(run_id)?;
    let started = if run.detached && launcher.uses_launchd() {
        launch_launchd(store, &run, launcher)
    } else {
        launcher.spawn_process(store, &run).map(Some)
    };
    match started {
        Ok(pid) => Ok(store.update(run_id, |r| match pid {
            Some(pid) if r.worker_pid.is_none() => {
                r.worker_pid = Some(pid);
                true
            }
            _ => false,
        })?),
        Err(e) => {
            let msg = e.to_string();
            store.transition(run_id, |r| {
                if r.state != ChainRunState::Queued {
                    return false;
                }
                r.finish(
                    ChainRunState::Failed {
                        phase_index: None,
                        round: None,
                        exit_code: None,
                        error: msg.clone(),
                    },
                    now_ms(),
                );
                true
            })?;
            Err(refused(msg))
        }
    }
}

/// launchd の job として起こす。pid は worker が自分で書く（launchd は返さない）。
fn launch_launchd(
    store: &ChainStore,
    run: &ChainRun,
    launcher: &dyn WorkerLauncher,
) -> Result<Option<u32>, WorkerError> {
    let src = launcher
        .worker_binary()
        .ok_or_else(|| refused("detached の worker に退避する vp が見つからない"))?;
    let plan = detached::plan(store, run, &launcher.launch_env()).map_err(refused)?;
    if let Err(e) = detached::stage(&plan, &src) {
        detached::release(store, &plan.label);
        return Err(e.into());
    }
    // 登録より先に label を書く（job が生きている間の幽霊回収が launchd を見られるように）
    store.update(&run.run_id, |r| {
        r.launchd_label = Some(plan.label.clone());
        true
    })?;
    // 前の job（resume 前の同じ run）が残っていても新しい label なので衝突しない。念のため外してから登録する
    launcher.bootout(&plan.label);
    if let Err(e) = launcher.bootstrap(&plan.plist_path) {
        detached::release(store, &plan.label);
        return Err(e);
    }
    Ok(None)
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

/// phase の子 1 本の結末。
enum PhaseExit {
    Exited(Option<i32>),
    SpawnFailed(String),
    Cancelled,
}

/// 輪の結末に乗せて運ぶもの（ルーティング核の `V`）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Report {
    exit_code: Option<i32>,
    message: String,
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

fn run_phase(store: &ChainStore, run: &ChainRun, at: RunCursor, log: &mut fs::File) -> PhaseExit {
    let phase = &run.phases[at.phase_index];
    let Some((program, args)) = phase.cmd.split_first() else {
        return PhaseExit::SpawnFailed(format!("phase '{}' に cmd が無い", phase.id));
    };
    let mut cmd = Command::new(program);
    // launchd の worker は login shell の環境で起きる。そこへ lane の識別子が入り直していても子へ渡さない
    if run.launchd_label.is_some() {
        let keys = std::env::vars_os().map(|(k, _)| k.to_string_lossy().into_owned());
        for k in scrubbed_vp_keys(keys) {
            cmd.env_remove(k);
        }
    }
    cmd.args(args)
        .current_dir(&run.repo_root)
        .envs(&phase.env)
        // GUI（LaunchServices）の最小 PATH では mise / cargo / git が見つからないので補う
        .env("PATH", vp_paths::spawn_env::augmented_spawn_path())
        .env(RUN_ID_ENV, &run.run_id)
        .env(PHASE_INDEX_ENV, at.phase_index.to_string())
        .env(ROUND_ENV, at.round.to_string())
        .env(CEILING_ENV, at.ceiling.to_string())
        .env(STATE_DIR_ENV, store.root())
        .stdin(Stdio::null());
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
        Err(e) => return PhaseExit::SpawnFailed(format!("{program} を起動できない: {e}")),
    };
    // 短い子（check の前段など）を待ちすぎないよう、見張りの間隔は 5ms から CHILD_POLL まで伸ばす
    let mut wait = Duration::from_millis(5);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return PhaseExit::Exited(status.code()),
            Ok(None) => {}
            Err(e) => return PhaseExit::SpawnFailed(format!("子の状態を読めない: {e}")),
        }
        if store
            .load(&run.run_id)
            .is_ok_and(|r| r.state == ChainRunState::Cancelled)
        {
            kill_child(&mut child);
            return PhaseExit::Cancelled;
        }
        std::thread::sleep(wait);
        wait = (wait * 2).min(CHILD_POLL);
    }
}

/// launchd の worker が phase の子から外す環境変数（calculation）。`VP_*` のうち [`KEPT_VP_ENV`] 以外。
/// worker 自身の `VP_CHAIN_*` は外した後に明示して入れ直す。
fn scrubbed_vp_keys(keys: impl IntoIterator<Item = String>) -> Vec<String> {
    keys.into_iter()
        .filter(|k| k.starts_with("VP_") && !KEPT_VP_ENV.contains(&k.as_str()))
        .collect()
}

/// 子の結末を輪の結末にする（calculation）。
fn classify(exit: PhaseExit, reborn_exit: Option<i32>) -> Option<Voyage<Report, Report, Report>> {
    let report = |exit_code, message: String| Report { exit_code, message };
    Some(Voyage::RoundTrip(match exit {
        PhaseExit::Exited(Some(0)) => Outcome::Done(report(Some(0), "ok".into())),
        PhaseExit::Exited(Some(c)) if Some(c) == reborn_exit => {
            Outcome::Reborn(report(Some(c), format!("exit code {c}")))
        }
        PhaseExit::Exited(Some(c)) => Outcome::Failed(report(Some(c), format!("exit code {c}"))),
        PhaseExit::Exited(None) => Outcome::Failed(report(None, "signal で終了".into())),
        PhaseExit::SpawnFailed(e) => Outcome::Failed(report(None, e)),
        PhaseExit::Cancelled => return None,
    }))
}

/// `at` を回している状態のままなら、止めた状態にする（cancel 済みなら触らない）。
fn settle(
    store: &ChainStore,
    run_id: &str,
    at: RunCursor,
    outcome: TraceOutcome,
    state: ChainRunState,
) -> Result<ChainRun, WorkerError> {
    Ok(store.transition(run_id, |r| {
        if r.state == at.running() {
            r.record_phase_outcome(at.phase_index, at.round, outcome);
            r.finish(state.clone(), now_ms());
            true
        } else {
            false
        }
    })?)
}

/// `vp chain __worker --run-id <id>` の本体。
pub fn run_worker(store: &ChainStore, run_id: &str) -> Result<ChainRun, WorkerError> {
    let own_label = std::env::var(detached::LAUNCHD_LABEL_ENV).ok();
    run_worker_with(
        store,
        run_id,
        &SystemLiveness,
        &SystemLauncher::detect(),
        own_label.as_deref(),
    )
}

/// [`run_worker`] の観測・起こし方・自分の launchd の label を指定できる版。
///
/// `own_label` があれば（launchd の job として起きた worker）、成功・失敗・一時停止のどれで抜けても
/// 自分の退避 binary と plist を消し、最後に自分の job を bootout する。
pub fn run_worker_with(
    store: &ChainStore,
    run_id: &str,
    probe: &dyn Liveness,
    launcher: &dyn WorkerLauncher,
    own_label: Option<&str>,
) -> Result<ChainRun, WorkerError> {
    let result = drive(store, run_id, probe, launcher, MAX_TOTAL_STEPS);
    // 7 日超え・1 Chain あたり 4 件超えの古い終了済み run を軽く掃除する（Active / Reborn は触らない）
    let _ = store.prune_default_history(now_ms());
    // 片付けるのはこの run の job の label だけ（環境に紛れ込んだ他の run の label では動かない）
    if let Some(label) = own_label.filter(|l| detached::label_belongs_to(l, run_id))
        && detached::release(store, label)
    {
        // 自分の job を外す。外れた瞬間に自分も終わりうるので、これより後に何もしない
        launcher.bootout(label);
    }
    result
}

fn drive(
    store: &ChainStore,
    run_id: &str,
    probe: &dyn Liveness,
    launcher: &dyn WorkerLauncher,
    max_steps: usize,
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
    let run = store.load(run_id)?;

    let log_path = store.default_log_path(run_id)?;
    if let Some(dir) = log_path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;

    let topo = match run.topology() {
        Ok(t) => t,
        Err(e) => {
            let error = format!("phase の繋ぎ方が壊れている: {e}");
            log_line(&mut log, &format!("✗ {error}"));
            return Ok(store.transition(run_id, |r| {
                if r.state != ChainRunState::Queued {
                    return false;
                }
                r.finish(
                    ChainRunState::Failed {
                        phase_index: None,
                        round: None,
                        exit_code: None,
                        error: error.clone(),
                    },
                    now_ms(),
                );
                true
            })?);
        }
    };
    let total = run.phases.len();
    let mut cursor = run
        .resume_at
        .filter(|c| c.phase_index < total)
        .map_or_else(|| topo.enter_cursor(0), RunCursor::to_cursor);
    let mut prev_outcome: Option<(RunCursor, TraceOutcome)> = None;

    for _ in 0..max_steps {
        let at = RunCursor::from_cursor(cursor);
        let completed_prev = prev_outcome.take();
        let run = store.update(run_id, |r| {
            if !r.state.is_active() {
                return false;
            }
            let now = now_ms();
            r.started_at_ms.get_or_insert(now);
            r.phase_started_at_ms = Some(now);
            if let Some((prev, out)) = completed_prev {
                r.record_phase_outcome(prev.phase_index, prev.round, out);
            }
            r.record_phase_enter(at.phase_index, at.round);
            r.state = at.running();
            r.resume_at = None;
            true
        })?;
        if run.state != at.running() {
            return Ok(run);
        }
        let phase = &run.phases[at.phase_index];
        let round = crate::run::round_badge(at.round, at.ceiling)
            .map(|b| format!(" {b}"))
            .unwrap_or_default();
        let tag = format!("[{}/{total}] {}{round}", at.phase_index + 1, phase.label);
        log_line(&mut log, &format!("▶ {tag} — {}", phase.cmd.join(" ")));
        let started = Instant::now();
        let Some(voyage) = classify(run_phase(store, &run, at, &mut log), phase.reborn_exit) else {
            log_line(&mut log, "■ cancelled");
            return Ok(store.load(run_id)?);
        };
        let secs = started.elapsed().as_secs_f64();
        let trace_outcome = match &voyage {
            Voyage::RoundTrip(Outcome::Done(_)) => {
                log_line(&mut log, &format!("✓ {tag} ({secs:.1}s)"));
                TraceOutcome::Done
            }
            Voyage::RoundTrip(Outcome::Reborn(r)) => {
                log_line(&mut log, &format!("↻ {tag} — {} ({secs:.1}s)", r.message));
                TraceOutcome::Reborn
            }
            Voyage::RoundTrip(Outcome::Failed(r)) => {
                log_line(&mut log, &format!("✗ {tag} — {}", r.message));
                TraceOutcome::Failed
            }
            Voyage::OneWay(_) => TraceOutcome::Done,
        };
        match topo.step(cursor, voyage) {
            Ok(Transition::Next {
                cursor: next,
                input,
            }) => {
                if next.node != cursor.node && input.exit_code != Some(0) {
                    let to = &run.phases[next.node].label;
                    log_line(&mut log, &format!("⤷ recover → {to}"));
                }
                prev_outcome = Some((at, trace_outcome));
                cursor = next;
            }
            Ok(Transition::Halted(Voyage::RoundTrip(Outcome::Done(_)) | Voyage::OneWay(_))) => {
                let done = settle(
                    store,
                    run_id,
                    at,
                    TraceOutcome::Done,
                    ChainRunState::Succeeded,
                )?;
                if done.state == ChainRunState::Succeeded {
                    fire_links(store, &done, launcher, &mut log);
                }
                return Ok(done);
            }
            Ok(Transition::Halted(Voyage::RoundTrip(Outcome::Reborn(cp)))) => {
                let Checkpoint { cursor: c, value } = cp;
                let c = RunCursor::from_cursor(c);
                log_line(
                    &mut log,
                    &format!(
                        "⏸ {tag} — round {}/{} で一時停止（`vp chain resume {run_id}` で続ける）",
                        c.round, c.ceiling
                    ),
                );
                return settle(
                    store,
                    run_id,
                    at,
                    TraceOutcome::Reborn,
                    ChainRunState::Reborn {
                        phase_index: c.phase_index,
                        round: c.round,
                        ceiling: c.ceiling,
                        note: Some(format!("{CEILING_REACHED_NOTE} ({})", value.message)),
                    },
                );
            }
            Ok(Transition::Halted(Voyage::RoundTrip(Outcome::Failed(r)))) => {
                return settle(
                    store,
                    run_id,
                    at,
                    TraceOutcome::Failed,
                    ChainRunState::Failed {
                        phase_index: Some(at.phase_index),
                        round: Some(at.round),
                        exit_code: r.exit_code,
                        error: r.message,
                    },
                );
            }
            Err(e) => {
                return settle(
                    store,
                    run_id,
                    at,
                    TraceOutcome::Failed,
                    ChainRunState::Failed {
                        phase_index: Some(at.phase_index),
                        round: Some(at.round),
                        exit_code: None,
                        error: e.to_string(),
                    },
                );
            }
        }
    }
    let error = format!("輪を {max_steps} 回回しても終わらない（on_done / on_failed のループ）");
    log_line(&mut log, &format!("✗ {error}"));
    // 上限に届いた時点の run は、最後に回した輪の Running のまま
    Ok(store.transition(run_id, |r| {
        let Some(last) = r.state.cursor().filter(|_| r.state.is_active()) else {
            return false;
        };
        if let Some((prev, out)) = prev_outcome {
            r.record_phase_outcome(prev.phase_index, prev.round, out);
        }
        r.finish(
            ChainRunState::Failed {
                phase_index: Some(last.phase_index),
                round: Some(last.round),
                exit_code: None,
                error: error.clone(),
            },
            now_ms(),
        );
        true
    })?)
}

/// Succeeded で終わった run の `links` を同じ repo で順に起こす（`Voyage::OneWay`。親の結果は変えない）。
fn fire_links(
    store: &ChainStore,
    run: &ChainRun,
    launcher: &dyn WorkerLauncher,
    log: &mut fs::File,
) {
    if run.links.is_empty() {
        return;
    }
    if run.link_depth >= MAX_LINK_DEPTH {
        log_line(
            log,
            &format!("⚠ links の深さが上限（{MAX_LINK_DEPTH}）に届いたので起こさない"),
        );
        return;
    }
    let entries = crate::discover::discover_chains(&run.repo_root);
    for id in &run.links {
        let Some(spec) = crate::discover::find_chain(&entries, id) else {
            log_line(log, &format!("⚠ link '{id}' の chain が無い（起こさない）"));
            continue;
        };
        let now = now_ms();
        let mut next = new_run(new_run_id(now, entropy()), &run.repo_root, spec, now);
        next.notify_to = run.notify_to.clone();
        next.link_depth = run.link_depth + 1;
        let started = store
            .save(&next)
            .map_err(WorkerError::from)
            .and_then(|()| launch(store, &next.run_id, launcher));
        match started {
            Ok(r) => log_line(log, &format!("⛓ link → {id} ({})", r.run_id)),
            Err(e) => log_line(log, &format!("⚠ link '{id}' を起こせない: {e}")),
        }
    }
}

// ── resume / cancel / clear ──────────────────────────────────────────────────────────────────

/// 一時停止中（Reborn）の run を続きから再開できる形にする（calculation。lock の中で当てる）。
///
/// 上限は `extra_rounds`（省略時はその輪の `max_rounds`）だけ延ばす（[`Checkpoint::resume`]）。
/// 外部（Agent）が進める run はその場で Running に戻して lease を延ばし、worker の run は Queued に戻して
/// `resume_at` に続きの位置を持たせる（slot の FIFO を通ってから走る）。
pub fn apply_resume(
    run: &mut ChainRun,
    extra_rounds: Option<NonZeroU32>,
    lease_ms: u64,
    now: u64,
) -> Result<RunCursor, WorkerError> {
    let ChainRunState::Reborn {
        phase_index,
        round,
        ceiling,
        ..
    } = run.state
    else {
        return Err(refused(format!(
            "run '{}' は一時停止していない（{}）",
            run.run_id,
            run.state.label()
        )));
    };
    let extra = extra_rounds
        .or_else(|| {
            run.phases
                .get(phase_index)
                .and_then(|p| NonZeroU32::new(p.max_rounds))
        })
        .unwrap_or(NonZeroU32::MIN);
    let checkpoint = Checkpoint {
        cursor: RunCursor {
            phase_index,
            round,
            ceiling,
        }
        .to_cursor(),
        value: (),
    };
    let (next, ()) = checkpoint.resume(extra);
    let at = RunCursor::from_cursor(next);
    run.finished_at_ms = None;
    if run.lease_until_ms.is_some() {
        run.record_phase_enter(at.phase_index, at.round);
        run.state = at.running();
        run.phase_started_at_ms = Some(now);
        run.lease_until_ms = Some(now + lease_ms);
    } else {
        run.state = ChainRunState::Queued;
        run.resume_at = Some(at);
        run.resumed_at_ms = Some(now);
        run.worker_pid = None;
        run.launchd_label = None;
    }
    Ok(at)
}

/// 一時停止中の run を延長して再開する（worker の run は worker を起こし直す）。
pub fn resume_run(
    store: &ChainStore,
    run_id: &str,
    extra_rounds: Option<u32>,
    message: Option<&str>,
    launcher: &dyn WorkerLauncher,
) -> Result<ChainRun, WorkerError> {
    let extra = match extra_rounds {
        None => None,
        Some(n) if (1..=MAX_ROUNDS).contains(&n) => NonZeroU32::new(n),
        Some(n) => {
            return Err(refused(format!(
                "--rounds は 1〜{MAX_ROUNDS}（{n} が来た）"
            )));
        }
    };
    let mut lost: Option<WorkerError> = None;
    let mut at = None;
    let run = store.update(run_id, |r| {
        match apply_resume(r, extra, crate::driver::lease_ms(None), now_ms()) {
            Ok(c) => {
                at = Some(c);
                true
            }
            Err(e) => {
                lost = Some(e);
                false
            }
        }
    })?;
    if let Some(e) = lost {
        return Err(e);
    }
    if let Some(c) = at {
        let mut line = format!("▶ resume → round {}/{}", c.round, c.ceiling);
        if let Some(m) = message.map(str::trim).filter(|m| !m.is_empty()) {
            line.push_str(&format!(" — {m}"));
        }
        crate::driver::append_log(store, &run, &line)?;
    }
    if run.lease_until_ms.is_some() {
        return Ok(run);
    }
    launch(store, run_id, launcher)
}

/// Queued / Running / 一時停止中の run を Cancelled にする（走っている phase は worker が見つけて止める）。
/// 走っている detached の run は止めない（`app:swap:detached` を途中で止めると `/Applications` が欠けうる）。
pub fn cancel_run(store: &ChainStore, run_id: &str) -> Result<ChainRun, WorkerError> {
    let mut lost: Option<String> = None;
    let run = store.transition(run_id, |r| match r.state {
        ChainRunState::Running { .. } if r.detached => {
            lost = Some(
                "走っている detached の run（app:swap:detached など）は cancel できない"
                    .to_string(),
            );
            false
        }
        ChainRunState::Queued | ChainRunState::Running { .. } | ChainRunState::Reborn { .. } => {
            r.finish(ChainRunState::Cancelled, now_ms());
            true
        }
        _ => {
            lost = Some(format!(
                "run '{run_id}' は既に終わっている（{}）",
                r.state.label()
            ));
            false
        }
    })?;
    match lost {
        Some(msg) => Err(refused(msg)),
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
    use std::sync::Mutex;

    fn phase(i: usize, c: &str) -> ChainPhaseSpec {
        let mut p = ChainPhaseSpec::new(
            format!("p{i}"),
            format!("Phase {i}"),
            vec!["/bin/sh".into(), "-c".into(), c.to_string()],
        );
        p.env = BTreeMap::from([("CHAIN_TEST".to_string(), format!("v{i}"))]);
        p
    }

    fn spec(id: &str, slot: &str, cmds: &[&str]) -> ChainSpec {
        ChainSpec {
            id: id.to_string(),
            label: id.to_string(),
            description: None,
            slot: slot.to_string(),
            detached: false,
            phases: cmds.iter().enumerate().map(|(i, c)| phase(i, c)).collect(),
            links: Vec::new(),
        }
    }

    fn enqueue(store: &ChainStore, root: &Path, spec: &ChainSpec) -> ChainRun {
        let now = now_ms();
        let run = new_run(new_run_id(now, entropy()), root, spec, now);
        store.save(&run).unwrap();
        run
    }

    /// 起こす代わりに記録する launcher（launchd / process を本当には起こさない）。
    #[derive(Default)]
    struct Recorder {
        launchd: bool,
        bin: Option<PathBuf>,
        spawned: Mutex<Vec<String>>,
        bootstrapped: Mutex<Vec<PathBuf>>,
        booted_out: Mutex<Vec<String>>,
        fail_bootstrap: bool,
    }

    impl WorkerLauncher for Recorder {
        fn spawn_process(&self, _: &ChainStore, run: &ChainRun) -> Result<u32, WorkerError> {
            self.spawned.lock().unwrap().push(run.chain_id.clone());
            Ok(4242)
        }
        fn uses_launchd(&self) -> bool {
            self.launchd
        }
        fn worker_binary(&self) -> Option<PathBuf> {
            self.bin.clone()
        }
        fn launch_env(&self) -> LaunchEnv {
            LaunchEnv {
                home: "/Users/me".into(),
                user: "me".into(),
                carried: vec![("VP_PROFILE".into(), "dev".into())],
            }
        }
        fn bootstrap(&self, plist: &Path) -> Result<(), WorkerError> {
            if self.fail_bootstrap {
                return Err(refused("bootstrap failed"));
            }
            self.bootstrapped.lock().unwrap().push(plist.to_path_buf());
            Ok(())
        }
        fn bootout(&self, label: &str) {
            self.booted_out.lock().unwrap().push(label.to_string());
        }
    }

    fn work(store: &ChainStore, run_id: &str) -> ChainRun {
        run_worker_with(store, run_id, &SystemLiveness, &Recorder::default(), None).unwrap()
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
                    "echo one $CHAIN_TEST $VP_CHAIN_PHASE_INDEX $VP_CHAIN_ROUND $VP_CHAIN_CEILING > out.txt",
                    "echo two $VP_CHAIN_RUN_ID >> out.txt; echo to-log",
                ],
            ),
        );
        let done = work(&store, &run.run_id);
        assert_eq!(done.state, ChainRunState::Succeeded);
        assert_eq!(done.worker_pid, Some(std::process::id()));
        assert!(done.started_at_ms.is_some() && done.finished_at_ms.is_some());
        let out = std::fs::read_to_string(root.join("out.txt")).unwrap();
        assert_eq!(out, format!("one v0 0 1 1\ntwo {}\n", run.run_id));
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
        let done = work(&store, &run.run_id);
        assert_eq!(
            done.state,
            ChainRunState::Failed {
                phase_index: Some(0),
                round: Some(1),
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
        let done = work(&store, &run.run_id);
        assert!(matches!(
            done.state,
            ChainRunState::Failed {
                exit_code: None,
                ..
            }
        ));
    }

    #[test]
    fn reborn_spirals_pauses_at_the_ceiling_and_resume_continues_from_round_4() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ChainStore::at(tmp.path().join("chains"));
        // 周ごとに round を記録し、6 周目で完了する輪（それまでは 75 = もう 1 周）
        let mut s = spec(
            "spiral",
            "s",
            &[
                "echo r$VP_CHAIN_ROUND/$VP_CHAIN_CEILING >> rounds; [ \"$VP_CHAIN_ROUND\" -ge 6 ] && exit 0; exit 75",
                "touch after",
            ],
        );
        s.phases[0].max_rounds = 3;
        s.phases[0].reborn_exit = Some(75);
        let run = enqueue(&store, tmp.path(), &s);
        let paused = work(&store, &run.run_id);
        assert_eq!(
            paused.state,
            ChainRunState::Reborn {
                phase_index: 0,
                round: 3,
                ceiling: 3,
                note: Some(format!("{CEILING_REACHED_NOTE} (exit code 75)")),
            }
        );
        assert!(!paused.state.is_active() && !paused.state.is_settled());
        assert!(!tmp.path().join("after").exists(), "一時停止の先は走らない");
        // 一時停止中は slot を返している（同じ slot の次の run が走れる）
        let other = enqueue(&store, tmp.path(), &spec("other", "s", &["true"]));
        assert_eq!(work(&store, &other.run_id).state, ChainRunState::Succeeded);

        // resume: 既定は max_rounds（3）周延ばす → round 4 / ceiling 6 から。4 周目で止まり直さない
        let rec = Recorder::default();
        let queued = resume_run(&store, &run.run_id, None, Some("もう少し"), &rec).unwrap();
        assert_eq!(queued.state, ChainRunState::Queued);
        assert_eq!(
            queued.resume_at,
            Some(RunCursor {
                phase_index: 0,
                round: 4,
                ceiling: 6
            })
        );
        assert_eq!(queued.worker_pid, Some(4242), "worker を起こし直した");
        assert_eq!(*rec.spawned.lock().unwrap(), vec!["spiral".to_string()]);
        let done = work(&store, &run.run_id);
        assert_eq!(done.state, ChainRunState::Succeeded);
        assert!(done.resume_at.is_none());
        let rounds = std::fs::read_to_string(tmp.path().join("rounds")).unwrap();
        assert_eq!(rounds, "r1/3\nr2/3\nr3/3\nr4/6\nr5/6\nr6/6\n");
        assert!(tmp.path().join("after").exists());
        let log = std::fs::read_to_string(store.default_log_path(&run.run_id).unwrap()).unwrap();
        assert!(log.contains("⏸ [1/2] Phase 0 R3/3"), "{log}");
        assert!(log.contains("▶ resume → round 4/6 — もう少し"), "{log}");
        // 走っていない run は resume できない
        assert!(resume_run(&store, &run.run_id, None, None, &rec).is_err());
    }

    #[test]
    fn on_failed_routes_to_recovery_and_on_done_can_exit_early() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ChainStore::at(tmp.path().join("chains"));
        // build が 1 回目だけ失敗 → fix → build（2 回目は通る）→ exit（skip は走らない）
        let mut s = spec(
            "routed",
            "s",
            &[
                "echo build >> trail; [ -f fixed ] || exit 2",
                "echo fix >> trail; touch fixed",
                "echo skip >> trail",
            ],
        );
        s.phases[0].on_failed = Some("p1".into());
        s.phases[0].on_done = Some("exit".into());
        s.phases[1].on_done = Some("p0".into());
        let run = enqueue(&store, tmp.path(), &s);
        let done = work(&store, &run.run_id);
        assert_eq!(done.state, ChainRunState::Succeeded);
        let trail = std::fs::read_to_string(tmp.path().join("trail")).unwrap();
        assert_eq!(trail, "build\nfix\nbuild\n");
        let log = std::fs::read_to_string(store.default_log_path(&run.run_id).unwrap()).unwrap();
        assert!(log.contains("⤷ recover → Phase 1"), "{log}");
        assert_eq!(
            done.trace,
            vec![
                crate::run::TraceStep {
                    phase_index: 0,
                    round: 1,
                    outcome: crate::run::TraceOutcome::Failed,
                },
                crate::run::TraceStep {
                    phase_index: 1,
                    round: 1,
                    outcome: crate::run::TraceOutcome::Done,
                },
                crate::run::TraceStep {
                    phase_index: 0,
                    round: 1,
                    outcome: crate::run::TraceOutcome::Done,
                },
            ],
            "スキップされた p2 は trace に載らず、帰還 1 -> 0 が記録される"
        );

        // リカバリの輪も失敗したら（on_failed なし）run 全体の失敗
        let mut s = spec("fails", "s", &["exit 2", "exit 4"]);
        s.phases[0].on_failed = Some("p1".into());
        let run = enqueue(&store, tmp.path(), &s);
        assert_eq!(
            work(&store, &run.run_id).state,
            ChainRunState::Failed {
                phase_index: Some(1),
                round: Some(1),
                exit_code: Some(4),
                error: "exit code 4".into()
            }
        );
    }

    #[test]
    fn endless_route_loops_are_stopped_by_the_total_step_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ChainStore::at(tmp.path().join("chains"));
        let mut s = spec("loop", "s", &["echo x >> laps", "true"]);
        s.phases[1].on_done = Some("p0".into());
        let run = enqueue(&store, tmp.path(), &s);
        // 本物の上限（MAX_TOTAL_STEPS = 256）と同じ経路を、小さい上限で回す
        let done = drive(
            &store,
            &run.run_id,
            &SystemLiveness,
            &Recorder::default(),
            6,
        )
        .unwrap();
        assert!(
            matches!(&done.state, ChainRunState::Failed { error, phase_index: Some(1), .. } if error.contains("6 回")),
            "{:?}",
            done.state
        );
        let laps = std::fs::read_to_string(tmp.path().join("laps")).unwrap();
        assert_eq!(laps.lines().count(), 3, "p0 → p1 → p0 … を 6 輪で止める");
    }

    #[test]
    fn links_fire_on_success_only_and_missing_targets_are_logged() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join(".vp/chains")).unwrap();
        std::fs::write(
            root.join(".vp/chains/next.luau"),
            r#"return { id = "next", phases = { { cmd = {"true"} } } }"#,
        )
        .unwrap();
        let store = ChainStore::at(root.join("state"));
        let mut s = spec("head", "s", &["true"]);
        s.links = vec!["next".into(), "ghost".into()];
        let mut run = enqueue(&store, root, &s);
        run.notify_to = Some("agent@vp/x".into());
        store.save(&run).unwrap();
        let rec = Recorder::default();
        let done = run_worker_with(&store, &run.run_id, &SystemLiveness, &rec, None).unwrap();
        assert_eq!(done.state, ChainRunState::Succeeded);
        assert_eq!(*rec.spawned.lock().unwrap(), vec!["next".to_string()]);
        let linked = store
            .list()
            .into_iter()
            .find(|r| r.chain_id == "next")
            .unwrap();
        assert_eq!(linked.state, ChainRunState::Queued);
        assert_eq!(
            linked.notify_to.as_deref(),
            Some("agent@vp/x"),
            "宛先を引き継ぐ"
        );
        assert_eq!(linked.link_depth, 1);
        assert_eq!(linked.worker_pid, Some(4242));
        let log = std::fs::read_to_string(store.default_log_path(&run.run_id).unwrap()).unwrap();
        assert!(
            log.contains(&format!("⛓ link → next ({})", linked.run_id)),
            "{log}"
        );
        assert!(log.contains("⚠ link 'ghost' の chain が無い"), "{log}");

        // 失敗した chain は links を起こさない
        let mut s = spec("head2", "s2", &["exit 1"]);
        s.links = vec!["next".into()];
        let run = enqueue(&store, root, &s);
        let rec = Recorder::default();
        run_worker_with(&store, &run.run_id, &SystemLiveness, &rec, None).unwrap();
        assert!(rec.spawned.lock().unwrap().is_empty());

        // 深さの上限に届いた run は起こさない
        let mut s = spec("deep", "s3", &["true"]);
        s.links = vec!["next".into()];
        let mut run = enqueue(&store, root, &s);
        run.link_depth = MAX_LINK_DEPTH;
        store.save(&run).unwrap();
        let rec = Recorder::default();
        run_worker_with(&store, &run.run_id, &SystemLiveness, &rec, None).unwrap();
        assert!(rec.spawned.lock().unwrap().is_empty());
    }

    #[test]
    fn detached_runs_are_staged_and_bootstrapped_on_launchd() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ChainStore::at(tmp.path().join("chains"));
        let src = tmp.path().join("vp");
        std::fs::write(&src, b"binary").unwrap();
        let rec = Recorder {
            launchd: true,
            bin: Some(src.clone()),
            ..Default::default()
        };
        let mut s = spec("app:swap:detached", "app-swap", &["true"]);
        s.detached = true;
        let run = enqueue_with(&store, tmp.path(), &s, None, &rec).unwrap();
        let label = format!("{}{}", detached::LABEL_PREFIX, run.run_id);
        assert_eq!(run.launchd_label.as_deref(), Some(label.as_str()));
        assert_eq!(
            run.worker_pid, None,
            "pid は launchd の worker が自分で書く"
        );
        assert!(
            rec.spawned.lock().unwrap().is_empty(),
            "process では起こさない"
        );
        let plist = store.root().join("launchd").join(format!("{label}.plist"));
        assert_eq!(*rec.bootstrapped.lock().unwrap(), vec![plist.clone()]);
        let staged = store.root().join("bin").join(format!("vp-{}", run.run_id));
        assert_eq!(std::fs::read(&staged).unwrap(), b"binary");
        let j: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&plist).unwrap()).unwrap();
        let args: Vec<&str> = j["ProgramArguments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(&args[..2], &["/usr/bin/env", "-i"]);
        assert!(args.contains(&"VP_PROFILE=dev"));
        assert!(args.iter().all(|a| !a.starts_with("VP_LANE")));
        assert_eq!(args[args.len() - 2], staged.to_str().unwrap());

        // launchd の worker として走り切ったら、自分の退避 binary と plist を消して最後に bootout する
        let done =
            run_worker_with(&store, &run.run_id, &SystemLiveness, &rec, Some(&label)).unwrap();
        assert_eq!(done.state, ChainRunState::Succeeded);
        assert!(!staged.exists() && !plist.exists());
        assert_eq!(rec.booted_out.lock().unwrap().last(), Some(&label));
        // 終わった run は cancel できない
        assert!(cancel_run(&store, &run.run_id).is_err());
        // 走っている detached の run は cancel を断る（待っている間は止められる）
        let running = enqueue(&store, tmp.path(), &s);
        store
            .update(&running.run_id, |r| {
                r.state = ChainRunState::running(0);
                true
            })
            .unwrap();
        let err = cancel_run(&store, &running.run_id).unwrap_err().to_string();
        assert!(err.contains("detached"), "{err}");
        let queued = enqueue(&store, tmp.path(), &s);
        assert_eq!(
            cancel_run(&store, &queued.run_id).unwrap().state,
            ChainRunState::Cancelled
        );
        // 環境に紛れ込んだ他の run の label では、片付けも bootout もしない
        let other = enqueue(&store, tmp.path(), &spec("plain", "p", &["true"]));
        let before = rec.booted_out.lock().unwrap().len();
        run_worker_with(&store, &other.run_id, &SystemLiveness, &rec, Some(&label)).unwrap();
        assert_eq!(rec.booted_out.lock().unwrap().len(), before);

        // 登録に失敗したら退避物を残さず run を Failed にする
        let bad = Recorder {
            launchd: true,
            bin: Some(src),
            fail_bootstrap: true,
            ..Default::default()
        };
        assert!(enqueue_with(&store, tmp.path(), &s, None, &bad).is_err());
        let failed = store
            .list()
            .into_iter()
            .find(|r| matches!(r.state, ChainRunState::Failed { .. }))
            .unwrap();
        assert!(
            !store
                .root()
                .join("bin")
                .join(format!("vp-{}", failed.run_id))
                .exists()
        );
    }

    #[test]
    fn launchd_phase_children_lose_lane_identity_but_keep_profile_and_restart_flag() {
        let keys = [
            "VP_LANE",
            "VP_SESSION_KEY",
            "VP_REPO",
            "VP_CHAIN_LAUNCHD_LABEL",
            "VP_PROFILE",
            "VP_SWAP_RESTART_DAEMON",
            "PATH",
            "HOME",
        ]
        .map(String::from);
        assert_eq!(
            scrubbed_vp_keys(keys),
            vec![
                "VP_LANE",
                "VP_SESSION_KEY",
                "VP_REPO",
                "VP_CHAIN_LAUNCHD_LABEL"
            ]
        );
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
        let handle = std::thread::spawn(move || work(&store2, &id));
        let deadline = Instant::now() + Duration::from_secs(5);
        while store.load(&run.run_id).unwrap().state == ChainRunState::Queued {
            assert!(Instant::now() < deadline, "Running にならない");
            std::thread::sleep(Duration::from_millis(20));
        }
        let started = Instant::now();
        cancel_run(&store, &run.run_id).unwrap();
        let done = handle.join().unwrap();
        assert_eq!(done.state, ChainRunState::Cancelled);
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!tmp.path().join("never").exists());
        // 終わった run は cancel できない・clear できる
        assert!(cancel_run(&store, &run.run_id).is_err());
        clear_run(&store, &run.run_id).unwrap();
        assert!(store.list().is_empty());
    }

    #[test]
    fn cancelled_while_queued_never_runs_and_paused_runs_can_be_cancelled() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ChainStore::at(tmp.path().join("chains"));
        let run = enqueue(&store, tmp.path(), &spec("q", "s", &["touch ran"]));
        cancel_run(&store, &run.run_id).unwrap();
        let done = work(&store, &run.run_id);
        assert_eq!(done.state, ChainRunState::Cancelled);
        assert!(!tmp.path().join("ran").exists());

        let mut s = spec("p", "s", &["exit 75"]);
        s.phases[0].reborn_exit = Some(75);
        let run = enqueue(&store, tmp.path(), &s);
        assert!(work(&store, &run.run_id).state.is_paused());
        assert!(
            clear_run(&store, &run.run_id).is_err(),
            "一時停止中は消せない"
        );
        assert_eq!(
            cancel_run(&store, &run.run_id).unwrap().state,
            ChainRunState::Cancelled
        );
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
        let h2 = std::thread::spawn(move || work(&s2, &id2));
        std::thread::sleep(Duration::from_millis(300));
        let (s1, id1) = (store.clone(), first.run_id.clone());
        let h1 = std::thread::spawn(move || work(&s1, &id1));
        assert_eq!(h1.join().unwrap().state, ChainRunState::Succeeded);
        assert_eq!(h2.join().unwrap().state, ChainRunState::Succeeded);
        let order = std::fs::read_to_string(tmp.path().join("order")).unwrap();
        assert_eq!(order, "a-start\na-end\nb\n");
    }
}
