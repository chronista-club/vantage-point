//! chain の実行 1 回（run）の永続 FSM と、その置き場（`<vp_state_dir>/chains/`）。
//!
//! ```text
//! <vp_state_dir>/chains/
//!   runs/<run_id>.kdl         … ChainRun（型注釈付き KDL v2。形は [`crate::run_kdl`]。rename で差し替える）
//!   runs/.<run_id>.kdl.tmp-<pid>
//!   runs/<run_id>.json        … 旧形式（読むだけ。次に書いた時に .kdl へ移り、.json は消える）
//!   locks/<run_id>.lock       … read-modify-write の排他（worker / cancel / 幽霊回収 / vp chain swap-*）
//!   logs/<run_id>.log         … phase の stdout / stderr
//!   slots/<slot>.lock         … 同じ slot の run を 1 本ずつにする排他
//! ```
//!
//! 状態遷移（[`ChainRunState`]）:
//!
//! ```text
//! Queued ──(slot を取った)──▶ Running{0} ──▶ Running{1} … ──▶ Succeeded
//!   │                            │ exit≠0 / spawn 失敗 ─────────▶ Failed{phase, code, error}
//!   │                            │ worker が消えた（幽霊回収）──▶ Failed{…, "worker exited unexpectedly"}
//!   └──(cancel)──▶ Cancelled ◀───┘ (cancel)
//! ```
//!
//! - data: [`ChainRun`] / [`ChainRunState`] / [`RunPhase`]
//! - calculations: [`new_run`]、[`ChainRun::is_live`]、[`reap_decision`]、[`apply_reap`]、[`format_elapsed`]
//! - actions: [`ChainStore`]（読み書き・一覧・回収・削除）

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::spec::ChainSpec;

/// run の状態ファイルの形の版。
pub const RUN_FORMAT_VERSION: u32 = 1;
/// worker の pid がまだ記録されていない run を幽霊とみなすまでの猶予。
pub const WORKER_PID_GRACE_MS: u64 = 5_000;
/// 幽霊回収で書くエラー文。
pub const WORKER_EXITED_ERROR: &str = "worker exited unexpectedly";
/// 外部（Agent）が進める run の lease が切れた時に書くエラー文。
pub const LEASE_EXPIRED_ERROR: &str = "external driver lease expired";
/// state dir を上書きする環境変数（worker と swap の ruby に置き場を伝える）。
pub const STATE_DIR_ENV: &str = "VP_CHAIN_STATE_DIR";
/// worker が phase に渡す、自分の `vp`（swap の ruby が `vp chain swap-*` を呼ぶ時に使う）。
pub const CHAIN_BIN_ENV: &str = "VP_CHAIN_BIN";
/// worker が phase に渡す run id。
pub const RUN_ID_ENV: &str = "VP_CHAIN_RUN_ID";
/// worker が phase に渡す phase の番号（0 始まり）。
pub const PHASE_INDEX_ENV: &str = "VP_CHAIN_PHASE_INDEX";

// ── data ─────────────────────────────────────────────────────────────────────────────────────

/// run の状態。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ChainRunState {
    Queued,
    Running {
        phase_index: usize,
    },
    Succeeded,
    Failed {
        #[serde(default)]
        phase_index: Option<usize>,
        #[serde(default)]
        exit_code: Option<i32>,
        error: String,
    },
    Cancelled,
}

impl ChainRunState {
    /// まだ終わっていない（Queued / Running）。
    #[must_use]
    pub const fn is_active(&self) -> bool {
        matches!(self, Self::Queued | Self::Running { .. })
    }

    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Queued => "Queued",
            Self::Running { .. } => "Running",
            Self::Succeeded => "Succeeded",
            Self::Failed { .. } => "Failed",
            Self::Cancelled => "Cancelled",
        }
    }
}

/// run に焼き込んだ phase（enqueue 時の定義のスナップショット。実行中に `.luau` が変わっても揺れない）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunPhase {
    pub id: String,
    pub label: String,
    /// 外部（swap の ruby）が書く phase は実行しないので空。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cmd: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

/// run 1 回の記録。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChainRun {
    #[serde(default = "default_version")]
    pub version: u32,
    pub run_id: String,
    pub chain_id: String,
    pub label: String,
    pub repo_root: PathBuf,
    pub slot: String,
    #[serde(default)]
    pub detached: bool,
    pub phases: Vec<RunPhase>,
    pub state: ChainRunState,
    pub created_at_ms: u64,
    #[serde(default)]
    pub started_at_ms: Option<u64>,
    #[serde(default)]
    pub phase_started_at_ms: Option<u64>,
    #[serde(default)]
    pub finished_at_ms: Option<u64>,
    #[serde(default)]
    pub worker_pid: Option<u32>,
    /// launchd に引き渡した job の label（`app:swap:detached`）。これがある run は ruby が進める。
    #[serde(default)]
    pub launchd_label: Option<String>,
    /// 表示するログ（既定は `logs/<run_id>.log`。swap は launchd job のログを指す）。
    #[serde(default)]
    pub log_path: Option<PathBuf>,
    /// 終状態になった時に wire で知らせる宛先（`agent@<repo>[/<lane>]`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_to: Option<String>,
    /// 外部（Agent の `vp chain begin` / `step`）が進める run の lease。この時刻までは worker が居なくても
    /// 幽霊として回収しない。過ぎたら [`LEASE_EXPIRED_ERROR`] で Failed にする。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_until_ms: Option<u64>,
}

const fn default_version() -> u32 {
    RUN_FORMAT_VERSION
}

// ── calculations ─────────────────────────────────────────────────────────────────────────────

/// いまの時刻（UNIX epoch の ms）。
#[must_use]
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// run id として受け付けるか（`[A-Za-z0-9_-]{1,64}`。path に使うので `.` や `/` を許さない）。
#[must_use]
pub fn valid_run_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// slot を file 名に使える形にする（`:` などを `_` に）。
#[must_use]
pub fn sanitize_slot(slot: &str) -> String {
    let s: String = slot
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if s.is_empty() {
        "default".to_string()
    } else {
        s
    }
}

/// 時刻順に並ぶ run id（`<ms 13 桁>-<8 hex>`）。
#[must_use]
pub fn new_run_id(now_ms: u64, entropy: u64) -> String {
    // splitmix64 で entropy をかき混ぜる（同じ ms・同じ pid でも counter で散らす）
    let mut z = entropy.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    format!("{now_ms:013}-{:08x}", z as u32)
}

/// 定義から Queued の run を作る（calculation）。
#[must_use]
pub fn new_run(run_id: String, repo_root: &Path, spec: &ChainSpec, now_ms: u64) -> ChainRun {
    ChainRun {
        version: RUN_FORMAT_VERSION,
        run_id,
        chain_id: spec.id.clone(),
        label: spec.label.clone(),
        repo_root: repo_root.to_path_buf(),
        slot: spec.slot.clone(),
        detached: spec.detached,
        phases: spec
            .phases
            .iter()
            .map(|p| RunPhase {
                id: p.id.clone(),
                label: p.label.clone(),
                cmd: p.cmd.clone(),
                env: p.env.clone(),
            })
            .collect(),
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

impl ChainRun {
    /// いま走っている phase（Running の時だけ）。
    #[must_use]
    pub fn current_phase(&self) -> Option<(usize, &RunPhase)> {
        match self.state {
            ChainRunState::Running { phase_index } => {
                self.phases.get(phase_index).map(|p| (phase_index, p))
            }
            _ => None,
        }
    }

    /// `2/4 Build & Sign` の形の進み具合（Running 以外は状態名）。
    #[must_use]
    pub fn progress_label(&self) -> String {
        match self.current_phase() {
            Some((i, p)) => format!("{}/{} {}", i + 1, self.phases.len(), p.label),
            None => self.state.label().to_string(),
        }
    }

    /// 経過時間（ms）。終わった run は開始〜終了、走っている run は開始〜now。
    #[must_use]
    pub fn elapsed_ms(&self, now_ms: u64) -> u64 {
        let start = self.started_at_ms.unwrap_or(self.created_at_ms);
        let end = self.finished_at_ms.unwrap_or(now_ms);
        end.saturating_sub(start)
    }

    /// run が `repo_root`（とその lane の worktree）に属するか。
    #[must_use]
    pub fn belongs_to(&self, repo_root: &Path) -> bool {
        self.repo_root.starts_with(repo_root)
    }

    /// 終状態にして終了時刻を入れる。
    pub fn finish(&mut self, state: ChainRunState, now_ms: u64) {
        self.state = state;
        self.finished_at_ms = Some(now_ms);
    }
}

/// 幽霊回収の判定に使う観測（data）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LivenessObservation {
    /// `worker_pid` が生きているか（pid が無ければ `None`）。
    pub pid_alive: Option<bool>,
    /// `launchd_label` の job が残っているか（label が無い / 見ていなければ `None`）。
    pub launchd_alive: Option<bool>,
}

/// その run を「worker が消えた」として Failed にすべきか（calculation）。
///
/// - 終わった run は触らない
/// - pid が生きていれば生きている
/// - launchd の job が残っていれば生きている（swap は pid が死んでも launchd が進める）
/// - pid がまだ無い run は作成から [`WORKER_PID_GRACE_MS`] の間だけ待つ
/// - 外部（Agent）が進める run は lease で決める（CLI の呼び出しの合間は worker が居ないのが正常）
#[must_use]
pub fn reap_decision(run: &ChainRun, now_ms: u64, obs: LivenessObservation) -> bool {
    if !run.state.is_active() {
        return false;
    }
    if let Some(until) = run.lease_until_ms {
        return now_ms >= until;
    }
    if obs.pid_alive == Some(true) || obs.launchd_alive == Some(true) {
        return false;
    }
    if run.worker_pid.is_none() && now_ms.saturating_sub(run.created_at_ms) < WORKER_PID_GRACE_MS {
        return false;
    }
    // 見られなかった（観測できない OS・コマンドの失敗）ものは死んだと決めつけない
    if run.worker_pid.is_some() && obs.pid_alive.is_none() {
        return false;
    }
    if run.launchd_label.is_some() && obs.launchd_alive.is_none() {
        return false;
    }
    true
}

/// 幽霊の run を Failed にする（calculation）。lease の切れた外部 run は理由を分ける。
pub fn apply_reap(run: &mut ChainRun, now_ms: u64) {
    let phase_index = match run.state {
        ChainRunState::Running { phase_index } => Some(phase_index),
        _ => None,
    };
    let error = if run.lease_until_ms.is_some() {
        LEASE_EXPIRED_ERROR
    } else {
        WORKER_EXITED_ERROR
    };
    run.finish(
        ChainRunState::Failed {
            phase_index,
            exit_code: None,
            error: error.to_string(),
        },
        now_ms,
    );
}

/// `01:12` / `1:02:03` の形の経過時間。
#[must_use]
pub fn format_elapsed(ms: u64) -> String {
    let total = ms / 1000;
    let (h, m, s) = (total / 3600, (total / 60) % 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

// ── actions ──────────────────────────────────────────────────────────────────────────────────

/// store の失敗。
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("run id '{0}' は使えない")]
    InvalidRunId(String),
    #[error("run '{0}' が無い")]
    NotFound(String),
    #[error("run の状態ファイルを読めない: {0}")]
    Corrupt(String),
    #[error("{0}")]
    Io(#[from] io::Error),
}

/// `<vp_state_dir>/chains/` の読み書き。
#[derive(Debug, Clone)]
pub struct ChainStore {
    root: PathBuf,
    notifier: crate::notify::Notifier,
}

impl ChainStore {
    /// 既定の置き場（[`STATE_DIR_ENV`] があればそれ、無ければ `<vp_state_dir>/chains`）。
    /// 終状態の通知は `vp chain notify` を起こして送る。
    #[must_use]
    pub fn from_env() -> Self {
        let root = match std::env::var_os(STATE_DIR_ENV).map(PathBuf::from) {
            Some(p) if p.is_absolute() => p,
            _ => vp_paths::vp_state_dir().join("chains"),
        };
        Self::at(root).with_notifier(crate::notify::Notifier::Spawn)
    }

    /// 置き場を指定する（通知は送らない。テストや読むだけの用途）。
    #[must_use]
    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            notifier: crate::notify::Notifier::Disabled,
        }
    }

    #[must_use]
    pub fn with_notifier(mut self, notifier: crate::notify::Notifier) -> Self {
        self.notifier = notifier;
        self
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub fn runs_dir(&self) -> PathBuf {
        self.root.join("runs")
    }

    #[must_use]
    pub fn logs_dir(&self) -> PathBuf {
        self.root.join("logs")
    }

    #[must_use]
    pub fn slots_dir(&self) -> PathBuf {
        self.root.join("slots")
    }

    fn locks_dir(&self) -> PathBuf {
        self.root.join("locks")
    }

    fn checked(&self, run_id: &str) -> Result<(), StoreError> {
        if valid_run_id(run_id) {
            Ok(())
        } else {
            Err(StoreError::InvalidRunId(run_id.to_string()))
        }
    }

    /// run の状態ファイル（`runs/<run_id>.kdl`）。
    pub fn run_path(&self, run_id: &str) -> Result<PathBuf, StoreError> {
        self.checked(run_id)?;
        Ok(self.runs_dir().join(format!("{run_id}.{RUN_EXT}")))
    }

    /// 旧形式の状態ファイル（`runs/<run_id>.json`）。読むだけ・消すだけ。
    fn legacy_run_path(&self, run_id: &str) -> Result<PathBuf, StoreError> {
        self.checked(run_id)?;
        Ok(self.runs_dir().join(format!("{run_id}.{LEGACY_RUN_EXT}")))
    }

    /// 既定のログの path（`logs/<run_id>.log`）。
    pub fn default_log_path(&self, run_id: &str) -> Result<PathBuf, StoreError> {
        self.checked(run_id)?;
        Ok(self.logs_dir().join(format!("{run_id}.log")))
    }

    /// run が表示するログ（`log_path` があればそれ）。
    pub fn log_path_of(&self, run: &ChainRun) -> Result<PathBuf, StoreError> {
        match &run.log_path {
            Some(p) => Ok(p.clone()),
            None => self.default_log_path(&run.run_id),
        }
    }

    /// slot の排他 lock の path。
    #[must_use]
    pub fn slot_lock_path(&self, slot: &str) -> PathBuf {
        self.slots_dir()
            .join(format!("{}.lock", sanitize_slot(slot)))
    }

    fn ensure_dirs(&self) -> io::Result<()> {
        for d in [
            self.runs_dir(),
            self.logs_dir(),
            self.slots_dir(),
            self.locks_dir(),
        ] {
            fs::create_dir_all(&d)?;
            restrict_dir(&d);
        }
        Ok(())
    }

    /// `runs/.<id>.kdl.tmp-<pid>` に書いて rename で差し替える。旧形式の `.json` が残っていれば消す。
    pub fn save(&self, run: &ChainRun) -> Result<(), StoreError> {
        let path = self.run_path(&run.run_id)?;
        let text = crate::run_kdl::encode_run(run).map_err(StoreError::Corrupt)?;
        self.ensure_dirs()?;
        let tmp = self.runs_dir().join(format!(
            ".{}.{RUN_EXT}.tmp-{}",
            run.run_id,
            std::process::id()
        ));
        {
            let mut f = open_private(&tmp, true)?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &path).inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })?;
        // .kdl が正本になったので、旧形式は静かに片付ける（list が同じ run を二度拾わないように）
        let _ = fs::remove_file(self.legacy_run_path(&run.run_id)?);
        Ok(())
    }

    /// `<id>.kdl` を読む。無い時だけ旧形式の `<id>.json` を読む。
    pub fn load(&self, run_id: &str) -> Result<ChainRun, StoreError> {
        if let Some(text) = read_if_exists(&self.run_path(run_id)?)? {
            return crate::run_kdl::decode_run(&text).map_err(StoreError::Corrupt);
        }
        match read_if_exists(&self.legacy_run_path(run_id)?)? {
            Some(text) => {
                serde_json::from_str(&text).map_err(|e| StoreError::Corrupt(e.to_string()))
            }
            None => Err(StoreError::NotFound(run_id.to_string())),
        }
    }

    /// run ごとの lock を取って read-modify-write する。`f` が `false` を返したら書かない。
    pub fn update<F>(&self, run_id: &str, f: F) -> Result<ChainRun, StoreError>
    where
        F: FnOnce(&mut ChainRun) -> bool,
    {
        self.modify(run_id, None::<fn() -> ChainRun>, f)
    }

    /// [`Self::update`] と同じだが、run が無ければ `init` で作ってから `f` を当てる（同じ lock の中で）。
    /// swap を CLI から打った時のように、外部の書き手が run を新しく起こす口。
    pub fn upsert<I, F>(&self, run_id: &str, init: I, f: F) -> Result<ChainRun, StoreError>
    where
        I: FnOnce() -> ChainRun,
        F: FnOnce(&mut ChainRun) -> bool,
    {
        self.modify(run_id, Some(init), f)
    }

    fn modify<I, F>(&self, run_id: &str, init: Option<I>, f: F) -> Result<ChainRun, StoreError>
    where
        I: FnOnce() -> ChainRun,
        F: FnOnce(&mut ChainRun) -> bool,
    {
        self.checked(run_id)?;
        self.ensure_dirs()?;
        let lock = open_private(&self.locks_dir().join(format!("{run_id}.lock")), false)?;
        lock.lock()?;
        let (mut run, created) = match (self.load(run_id), init) {
            (Ok(r), _) => (r, false),
            (Err(StoreError::NotFound(_)), Some(init)) => (init(), true),
            (Err(e), _) => return Err(e),
        };
        let changed = f(&mut run) || created;
        if changed {
            self.save(&run)?;
        }
        drop(lock);
        Ok(run)
    }

    /// [`Self::update`] と同じだが、この書き換えで run が終状態に入ったら `notify_to` へ知らせる。
    /// 判定は lock の中の「書き換え前は active・書き換え後は終状態」なので、同じ run を二度は知らせない。
    pub fn transition<F>(&self, run_id: &str, f: F) -> Result<ChainRun, StoreError>
    where
        F: FnOnce(&mut ChainRun) -> bool,
    {
        let mut settled_now = false;
        let run = self.update(run_id, |r| {
            let was_active = r.state.is_active();
            let changed = f(r);
            settled_now = changed && was_active && !r.state.is_active();
            changed
        })?;
        if settled_now && run.notify_to.is_some() {
            self.notifier.fire(self, &run);
        }
        Ok(run)
    }

    /// 全 run（壊れたファイルは飛ばす）。新しい順。`.kdl` と旧 `.json` の両方を拾い、
    /// 同じ run id に両方あれば `.kdl` を読む（[`Self::load`] の優先順）。
    #[must_use]
    pub fn list(&self) -> Vec<ChainRun> {
        let Ok(rd) = fs::read_dir(self.runs_dir()) else {
            return Vec::new();
        };
        let ids: std::collections::BTreeSet<String> = rd
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_str()?.to_string();
                let id = name
                    .strip_suffix(&format!(".{RUN_EXT}"))
                    .or_else(|| name.strip_suffix(&format!(".{LEGACY_RUN_EXT}")))?;
                (!name.starts_with('.') && valid_run_id(id)).then(|| id.to_string())
            })
            .collect();
        let mut runs: Vec<ChainRun> = ids.iter().filter_map(|id| self.load(id).ok()).collect();
        runs.sort_by(|a, b| {
            b.created_at_ms
                .cmp(&a.created_at_ms)
                .then_with(|| b.run_id.cmp(&a.run_id))
        });
        runs
    }

    /// 全 run を読み、worker の消えた run を Failed にして保存してから返す。
    pub fn list_reconciled(&self, probe: &dyn crate::liveness::Liveness) -> Vec<ChainRun> {
        let now = now_ms();
        let mut runs = self.list();
        for run in &mut runs {
            if !run.state.is_active() {
                continue;
            }
            let obs = crate::liveness::observe(run, probe);
            if reap_decision(run, now, obs) {
                // lock を取って読み直してから判定し直す（その間に worker が書いたかもしれない）
                if let Ok(updated) = self.transition(&run.run_id, |r| {
                    let obs = crate::liveness::observe(r, probe);
                    if reap_decision(r, now_ms(), obs) {
                        apply_reap(r, now_ms());
                        true
                    } else {
                        false
                    }
                }) {
                    *run = updated;
                }
            }
        }
        runs
    }

    /// runs dir の更新時刻（GUI の安い変更検出に使う）。
    #[must_use]
    pub fn runs_stamp(&self) -> Option<SystemTime> {
        fs::metadata(self.runs_dir())
            .and_then(|m| m.modified())
            .ok()
    }

    /// 終わった run の記録（状態ファイル `.kdl` と旧 `.json`・既定のログ・lock）を消す。走っている run は消さない。
    pub fn remove(&self, run_id: &str) -> Result<(), StoreError> {
        let run = self.load(run_id)?;
        if run.state.is_active() {
            return Err(StoreError::Io(io::Error::other(
                "走っている run は消せない（先に cancel する）",
            )));
        }
        for path in [self.run_path(run_id)?, self.legacy_run_path(run_id)?] {
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        // ログは chains の置き場の中のものだけ消す（swap の launchd ログは swap 側の持ち物）
        let _ = fs::remove_file(self.default_log_path(run_id)?);
        let _ = fs::remove_file(self.locks_dir().join(format!("{run_id}.lock")));
        Ok(())
    }
}

/// run の状態ファイルの拡張子。
const RUN_EXT: &str = "kdl";
/// 旧形式（v0.109.0 と、この移行より前の nightly が書いた）の拡張子。
const LEGACY_RUN_EXT: &str = "json";

/// file を文字列で読む。無ければ `None`。
fn read_if_exists(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// ログの末尾を `max_bytes` / `max_lines` まで読む（UTF-8 として壊れた先頭は捨てる）。
#[must_use]
pub fn tail_log(path: &Path, max_bytes: u64, max_lines: usize) -> Option<String> {
    let mut f = fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(max_bytes);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::with_capacity((len - start) as usize);
    f.take(max_bytes).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<&str> = text.lines().collect();
    // 途中から読んだ先頭行は欠けているので捨てる
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    let skip = lines.len().saturating_sub(max_lines);
    Some(lines[skip..].join("\n"))
}

/// 自分だけが読み書きできる file を開く（無ければ作る）。`truncate` は tmp の書き直し用。
pub(crate) fn open_private(path: &Path, truncate: bool) -> io::Result<fs::File> {
    let mut opts = fs::OpenOptions::new();
    opts.create(true).write(true).truncate(truncate);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

fn restrict_dir(_path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(_path, fs::Permissions::from_mode(0o700));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::ChainPhaseSpec;

    pub(crate) fn spec(id: &str, slot: &str, cmds: &[&[&str]]) -> ChainSpec {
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
                    cmd: c.iter().map(|s| (*s).to_string()).collect(),
                    env: BTreeMap::new(),
                })
                .collect(),
        }
    }

    #[test]
    fn run_ids_sort_by_time_and_are_path_safe() {
        let a = new_run_id(1_000, 1);
        let b = new_run_id(2_000, 1);
        assert!(a < b);
        assert!(valid_run_id(&a));
        assert_ne!(new_run_id(1_000, 1), new_run_id(1_000, 2));
        for bad in ["", "../x", "a.b", "a/b", &"x".repeat(65)] {
            assert!(!valid_run_id(bad), "{bad}");
        }
        assert!(valid_run_id("swap-20261215-101010-abcd1234"));
        assert_eq!(sanitize_slot("app:swap"), "app_swap");
        assert_eq!(sanitize_slot(""), "default");
    }

    #[test]
    fn state_json_shape_is_stable_for_cli_output_and_legacy_files() {
        let s = serde_json::to_value(ChainRunState::Running { phase_index: 1 }).unwrap();
        assert_eq!(s, serde_json::json!({"kind": "running", "phase_index": 1}));
        let f: ChainRunState =
            serde_json::from_value(serde_json::json!({"kind": "failed", "error": "x"})).unwrap();
        assert_eq!(
            f,
            ChainRunState::Failed {
                phase_index: None,
                exit_code: None,
                error: "x".into()
            }
        );
        // 旧 ruby が書いていた最小の run（cmd の無い phase、任意欄の省略）を読める
        let run: ChainRun = serde_json::from_value(serde_json::json!({
            "run_id": "swap-1", "chain_id": "app:swap:detached", "label": "app:swap:detached",
            "repo_root": "/r", "slot": "app-swap",
            "phases": [{"id": "preflight", "label": "Preflight"}],
            "state": {"kind": "queued"}, "created_at_ms": 1,
            "launchd_label": "club.chronista.vantage-point.swap.x"
        }))
        .unwrap();
        assert_eq!(run.version, RUN_FORMAT_VERSION);
        assert!(run.phases[0].cmd.is_empty());
    }

    #[test]
    fn progress_and_elapsed_labels() {
        let mut run = new_run(
            "r".into(),
            Path::new("/r"),
            &spec("c", "s", &[&["a"], &["b"]]),
            1_000,
        );
        assert_eq!(run.progress_label(), "Queued");
        run.state = ChainRunState::Running { phase_index: 1 };
        run.started_at_ms = Some(1_000);
        assert_eq!(run.progress_label(), "2/2 Phase 1");
        assert_eq!(format_elapsed(run.elapsed_ms(73_000)), "01:12");
        assert_eq!(format_elapsed(3_723_000), "1:02:03");
        run.finish(ChainRunState::Succeeded, 11_000);
        assert_eq!(run.elapsed_ms(99_999), 10_000);
        assert!(run.belongs_to(Path::new("/")));
        assert!(!run.belongs_to(Path::new("/other")));
    }

    #[test]
    fn reap_rules() {
        let base = new_run(
            "r".into(),
            Path::new("/r"),
            &spec("c", "s", &[&["a"]]),
            10_000,
        );
        let none = LivenessObservation {
            pid_alive: None,
            launchd_alive: None,
        };
        // pid 未記録は猶予の間は待つ
        assert!(!reap_decision(&base, 12_000, none));
        assert!(reap_decision(&base, 10_000 + WORKER_PID_GRACE_MS, none));

        let mut with_pid = base.clone();
        with_pid.worker_pid = Some(42);
        with_pid.state = ChainRunState::Running { phase_index: 0 };
        let dead = LivenessObservation {
            pid_alive: Some(false),
            launchd_alive: None,
        };
        let alive = LivenessObservation {
            pid_alive: Some(true),
            launchd_alive: None,
        };
        assert!(!reap_decision(&with_pid, 10_001, alive));
        assert!(reap_decision(&with_pid, 10_001, dead));
        // launchd の job が残っていれば pid が死んでいても待つ
        assert!(!reap_decision(
            &with_pid,
            10_001,
            LivenessObservation {
                pid_alive: Some(false),
                launchd_alive: Some(true)
            }
        ));
        // 終わった run は触らない
        let mut done = with_pid.clone();
        done.state = ChainRunState::Succeeded;
        assert!(!reap_decision(&done, 99_999, dead));

        apply_reap(&mut with_pid, 20_000);
        assert_eq!(
            with_pid.state,
            ChainRunState::Failed {
                phase_index: Some(0),
                exit_code: None,
                error: WORKER_EXITED_ERROR.into()
            }
        );
        assert_eq!(with_pid.finished_at_ms, Some(20_000));
    }

    #[test]
    fn store_saves_atomically_lists_newest_first_and_removes_only_finished_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ChainStore::at(tmp.path());
        let s = spec("c", "s", &[&["a"]]);
        let older = new_run("0000000001000-aaaaaaaa".into(), Path::new("/r"), &s, 1_000);
        let newer = new_run("0000000002000-bbbbbbbb".into(), Path::new("/r"), &s, 2_000);
        store.save(&older).unwrap();
        store.save(&newer).unwrap();
        // 壊れたファイルと tmp は無視する
        std::fs::write(store.runs_dir().join("broken.json"), "{").unwrap();
        std::fs::write(store.runs_dir().join("broken2.kdl"), "run {").unwrap();
        std::fs::write(store.runs_dir().join(".x.json.tmp-1"), "{}").unwrap();
        let ids: Vec<String> = store.list().into_iter().map(|r| r.run_id).collect();
        assert_eq!(ids, vec![newer.run_id.clone(), older.run_id.clone()]);
        let tmps = std::fs::read_dir(store.runs_dir())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .count();
        assert_eq!(
            tmps, 1,
            "save は自分の tmp を残さない（残っているのはテストが置いた 1 個だけ）"
        );

        assert!(store.remove(&older.run_id).is_err(), "Queued は消せない");
        store
            .update(&older.run_id, |r| {
                r.finish(ChainRunState::Cancelled, 3_000);
                true
            })
            .unwrap();
        std::fs::write(store.default_log_path(&older.run_id).unwrap(), "log").unwrap();
        store.remove(&older.run_id).unwrap();
        assert!(matches!(
            store.load(&older.run_id),
            Err(StoreError::NotFound(_))
        ));
        assert!(!store.default_log_path(&older.run_id).unwrap().exists());
        assert!(matches!(
            store.load("../x"),
            Err(StoreError::InvalidRunId(_))
        ));
    }

    /// 旧形式（v0.109.0 と、この移行より前の nightly が書いた）の `runs/<id>.json` を置く。ruby が書いていた最小の形。
    fn write_legacy(store: &ChainStore, id: &str, created: u64, state: serde_json::Value) {
        std::fs::create_dir_all(store.runs_dir()).unwrap();
        std::fs::write(
            store.runs_dir().join(format!("{id}.json")),
            serde_json::json!({
                "run_id": id, "chain_id": "app:swap:detached", "label": "app:swap:detached",
                "repo_root": "/r", "slot": "app-swap", "detached": true,
                "phases": [{"id": "preflight", "label": "Preflight"}],
                "state": state, "created_at_ms": created,
                "launchd_label": "club.chronista.vantage-point.swap.x"
            })
            .to_string(),
        )
        .unwrap();
    }

    #[test]
    fn legacy_json_is_read_migrated_on_write_listed_once_and_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ChainStore::at(tmp.path());
        write_legacy(
            &store,
            "old-1",
            1_000,
            serde_json::json!({"kind": "queued"}),
        );
        write_legacy(
            &store,
            "old-2",
            2_000,
            serde_json::json!({"kind": "failed", "error": "x"}),
        );

        // 透過読込
        let old1 = store.load("old-1").unwrap();
        assert_eq!(old1.state, ChainRunState::Queued);
        assert_eq!(old1.version, RUN_FORMAT_VERSION);
        assert!(old1.phases[0].cmd.is_empty());
        assert!(!store.run_path("old-1").unwrap().exists());

        // 書いた時に .kdl へ移り、旧 .json は消える
        store
            .update("old-1", |r| {
                r.state = ChainRunState::Running { phase_index: 0 };
                true
            })
            .unwrap();
        assert!(store.run_path("old-1").unwrap().exists());
        assert!(!store.runs_dir().join("old-1.json").exists());
        assert_eq!(
            store.load("old-1").unwrap().state,
            ChainRunState::Running { phase_index: 0 }
        );

        // 両方ある時は .kdl を読み、一覧には 1 回だけ出る
        write_legacy(
            &store,
            "old-1",
            1_000,
            serde_json::json!({"kind": "cancelled"}),
        );
        let listed: Vec<(String, ChainRunState)> = store
            .list()
            .into_iter()
            .map(|r| (r.run_id, r.state))
            .collect();
        assert_eq!(
            listed,
            vec![
                (
                    "old-2".to_string(),
                    ChainRunState::Failed {
                        phase_index: None,
                        exit_code: None,
                        error: "x".into()
                    }
                ),
                (
                    "old-1".to_string(),
                    ChainRunState::Running { phase_index: 0 }
                ),
            ]
        );

        // remove は .json だけの run も、両方ある run も消し切る
        store.remove("old-2").unwrap();
        assert!(matches!(store.load("old-2"), Err(StoreError::NotFound(_))));
        store
            .update("old-1", |r| {
                r.finish(ChainRunState::Cancelled, 3_000);
                true
            })
            .unwrap();
        write_legacy(
            &store,
            "old-1",
            1_000,
            serde_json::json!({"kind": "cancelled"}),
        );
        store.remove("old-1").unwrap();
        assert!(!store.run_path("old-1").unwrap().exists());
        assert!(!store.runs_dir().join("old-1.json").exists());
        assert!(store.list().is_empty());

        // 壊れた .kdl は Corrupt（.json に倒さない）
        std::fs::write(store.run_path("bad").unwrap(), "run {").unwrap();
        write_legacy(&store, "bad", 1, serde_json::json!({"kind": "queued"}));
        assert!(matches!(store.load("bad"), Err(StoreError::Corrupt(_))));
    }

    #[test]
    fn concurrent_updates_on_one_run_are_serialized_by_the_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ChainStore::at(tmp.path());
        let mut run = new_run("race".into(), Path::new("/r"), &spec("c", "s", &[]), 1);
        run.worker_pid = Some(0);
        store.save(&run).unwrap();
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let st = store.clone();
                std::thread::spawn(move || {
                    for _ in 0..25 {
                        st.update("race", |r| {
                            r.worker_pid = r.worker_pid.map(|n| n + 1);
                            true
                        })
                        .unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(store.load("race").unwrap().worker_pid, Some(200));
        let leftovers = std::fs::read_dir(store.runs_dir())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .count();
        assert_eq!(leftovers, 0);
    }

    #[test]
    fn tail_log_keeps_last_lines_within_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("l.log");
        let body: String = (0..200).map(|i| format!("line {i}\n")).collect();
        std::fs::write(&p, body).unwrap();
        let tail = tail_log(&p, 8 * 1024, 80).unwrap();
        assert_eq!(tail.lines().count(), 80);
        assert!(tail.ends_with("line 199"));
        let small = tail_log(&p, 30, 80).unwrap();
        assert!(small.ends_with("line 199"));
        assert!(!small.starts_with("ine"), "欠けた先頭行は捨てる: {small:?}");
        assert!(tail_log(&tmp.path().join("missing"), 10, 10).is_none());
    }
}
