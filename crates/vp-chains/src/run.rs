//! chain の実行 1 回（run）の永続 FSM と、その置き場（`<vp_state_dir>/chains/`）。
//!
//! ```text
//! <vp_state_dir>/chains/
//!   runs/<run_id>.kdl         … ChainRun（型注釈付き KDL v2。形は [`crate::run_kdl`]。rename で差し替える）
//!   runs/.<run_id>.kdl.tmp-<pid>
//!   runs/<run_id>.json        … 旧形式（読むだけ。次に書いた時に .kdl へ移り、.json は消える）
//!   locks/<run_id>.lock       … read-modify-write の排他（worker / cancel / resume / 幽霊回収）
//!   logs/<run_id>.log         … phase の stdout / stderr（detached の launchd job もここに書く）
//!   slots/<slot>.lock         … 同じ slot の run を 1 本ずつにする排他
//!   bin/vp-<tag>              … detached（launchd）の worker に退避した vp。tag は run id（resume 後は
//!                               `<run_id>.<resumed_at_ms>`）。worker が抜ける時か、run を消す時に消す
//!   launchd/<label>.plist     … detached の launchd job の定義（同上）
//! ```
//!
//! 状態遷移（[`ChainRunState`]。phase = 閉じた輪、round = その輪の何周目か）:
//!
//! ```text
//! Queued ──(slot を取った)──▶ Running{p, round, ceiling} ──(Done: on_done / 次)──▶ Running{q, 1, …} … ──▶ Succeeded ──▶ links を起こす
//!   ▲                            │ Reborn（round < ceiling）──▶ Running{p, round+1, ceiling}（螺旋の次の周）
//!   │                            │ Reborn（round ≥ ceiling）──▶ Reborn{p, round, ceiling}（一時停止。slot を返す）
//!   │                            │ Failed（on_failed あり）──▶ Running{r, 1, …}（リカバリの輪）
//!   │                            │ Failed（on_failed なし）/ spawn 失敗 ─▶ Failed{phase, round, code, error}
//!   │                            │ worker が消えた（幽霊回収）──▶ Failed{…, "worker exited unexpectedly"}
//!   │                            └─(cancel)─▶ Cancelled
//!   └──(resume: ceiling を延ばして resume_at に続きを持たせる)── Reborn ──(cancel)──▶ Cancelled
//! ```
//!
//! - data: [`ChainRun`] / [`ChainRunState`] / [`RunPhase`] / [`RunCursor`]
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
/// state dir を上書きする環境変数（worker とその phase に置き場を伝える）。
pub const STATE_DIR_ENV: &str = "VP_CHAIN_STATE_DIR";
/// worker が phase に渡す、自分の `vp`（phase の中から `vp chain …` を呼ぶ時に同じものを使える）。
pub const CHAIN_BIN_ENV: &str = "VP_CHAIN_BIN";
/// worker が phase に渡す run id。
pub const RUN_ID_ENV: &str = "VP_CHAIN_RUN_ID";
/// worker が phase に渡す phase の番号（0 始まり）。
pub const PHASE_INDEX_ENV: &str = "VP_CHAIN_PHASE_INDEX";
/// worker が phase に渡す、いまの輪の周（1 始まり）。
pub const ROUND_ENV: &str = "VP_CHAIN_ROUND";
/// worker が phase に渡す、いまの輪の周の上限。
pub const CEILING_ENV: &str = "VP_CHAIN_CEILING";
/// 一時停止（Reborn）を書く時の既定の注記。
pub const CEILING_REACHED_NOTE: &str = "round ceiling reached";
/// 完了・終了した run とログを保持する既定の期間（7 日間）。
pub const CHAIN_HISTORY_TTL_MS: u64 = 7 * 24 * 60 * 60 * 1000;
/// `(repo_root, chain_id)` ごとに保持する完了・終了済み run の上限（直近 4 件）。
pub const MAX_HISTORY_PER_CHAIN: usize = 4;
/// 1 つの run に記録する航跡ステップ数の上限（異常な外部入力からの保護）。
pub const MAX_TRACE_STEPS: usize = 512;

// ── data ─────────────────────────────────────────────────────────────────────────────────────

/// run の状態。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ChainRunState {
    Queued,
    /// `phase_index` の輪の `round` 周目（上限 `ceiling`）を回している。
    /// 旧形式（`round` / `ceiling` が無い）は 1 周目・上限 1 として読む。
    Running {
        phase_index: usize,
        #[serde(default = "crate::spec::one")]
        round: u32,
        #[serde(default = "crate::spec::one")]
        ceiling: u32,
    },
    /// 輪が周の上限に届いて一時停止している（終わりではない。`vp chain resume` で延長して続く）。
    Reborn {
        phase_index: usize,
        round: u32,
        ceiling: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    Succeeded,
    Failed {
        #[serde(default)]
        phase_index: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        round: Option<u32>,
        #[serde(default)]
        exit_code: Option<i32>,
        error: String,
    },
    Cancelled,
}

impl ChainRunState {
    /// 1 周目の Running（上限 1）。
    #[must_use]
    pub const fn running(phase_index: usize) -> Self {
        Self::Running {
            phase_index,
            round: 1,
            ceiling: 1,
        }
    }

    /// 誰かが進めている（Queued / Running）。一時停止中の Reborn は含まない。
    #[must_use]
    pub const fn is_active(&self) -> bool {
        matches!(self, Self::Queued | Self::Running { .. })
    }

    /// 一時停止中（Reborn。再開待ち）。
    #[must_use]
    pub const fn is_paused(&self) -> bool {
        matches!(self, Self::Reborn { .. })
    }

    /// 終わった（Succeeded / Failed / Cancelled）。消してよい・もう進まない。
    #[must_use]
    pub const fn is_settled(&self) -> bool {
        !self.is_active() && !self.is_paused()
    }

    /// 走っている・止まっている輪の番号（Running / Reborn）。
    #[must_use]
    pub const fn phase_index(&self) -> Option<usize> {
        match self {
            Self::Running { phase_index, .. } | Self::Reborn { phase_index, .. } => {
                Some(*phase_index)
            }
            Self::Failed { phase_index, .. } => *phase_index,
            _ => None,
        }
    }

    /// いまの輪の位置（Running / Reborn）。
    #[must_use]
    pub const fn cursor(&self) -> Option<RunCursor> {
        match *self {
            Self::Running {
                phase_index,
                round,
                ceiling,
            }
            | Self::Reborn {
                phase_index,
                round,
                ceiling,
                ..
            } => Some(RunCursor {
                phase_index,
                round,
                ceiling,
            }),
            _ => None,
        }
    }

    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Queued => "Queued",
            Self::Running { .. } => "Running",
            Self::Reborn { .. } => "Reborn",
            Self::Succeeded => "Succeeded",
            Self::Failed { .. } => "Failed",
            Self::Cancelled => "Cancelled",
        }
    }
}

/// run の中での輪の位置（[`crate::topology::Cursor`] の永続形。run の輪は必ず上限を持つ）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunCursor {
    pub phase_index: usize,
    pub round: u32,
    pub ceiling: u32,
}

impl RunCursor {
    /// ルーティング核の位置にする。
    #[must_use]
    pub const fn to_cursor(self) -> crate::topology::Cursor {
        crate::topology::Cursor {
            node: self.phase_index,
            round: self.round,
            ceiling: Some(self.ceiling),
        }
    }

    /// ルーティング核の位置から作る（上限なしは `u32::MAX`。run の輪では起きない）。
    #[must_use]
    pub fn from_cursor(c: crate::topology::Cursor) -> Self {
        Self {
            phase_index: c.node,
            round: c.round,
            ceiling: c.ceiling.unwrap_or(u32::MAX),
        }
    }

    /// この位置を回している Running。
    #[must_use]
    pub const fn running(self) -> ChainRunState {
        ChainRunState::Running {
            phase_index: self.phase_index,
            round: self.round,
            ceiling: self.ceiling,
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
    /// 1 回の突入で回ってよい周の数（既定 1）。
    #[serde(
        default = "crate::spec::one",
        skip_serializing_if = "crate::spec::is_one"
    )]
    pub max_rounds: u32,
    /// この exit code で終わったら Reborn（もう 1 周）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reborn_exit: Option<i32>,
    /// 完了時の行き先（phase の id か `"exit"`。省略は次の phase）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_done: Option<String>,
    /// 失敗時の行き先（省略は run 全体の失敗）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_failed: Option<String>,
}

impl RunPhase {
    /// 外部（Agent）が進める phase（cmd を持たない、直線の既定）。
    #[must_use]
    pub fn external(id: String, label: String) -> Self {
        Self {
            id,
            label,
            cmd: Vec::new(),
            env: BTreeMap::new(),
            max_rounds: 1,
            reborn_exit: None,
            on_done: None,
            on_failed: None,
        }
    }

    /// ルーティング核に渡す繋ぎ方。
    #[must_use]
    pub fn links(&self) -> crate::topology::PhaseLinks<'_> {
        crate::topology::PhaseLinks {
            id: &self.id,
            on_done: self.on_done.as_deref(),
            on_failed: self.on_failed.as_deref(),
            max_rounds: self.max_rounds,
        }
    }
}

/// 輪（phase）1 周の通過結末（航跡の記録用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceOutcome {
    /// この周に入った（実行中、またはここで中断）。
    Entered,
    /// `Outcome::Done` で抜けた。
    Done,
    /// `Outcome::Reborn` で次の周（または一時停止）へ回った。
    Reborn,
    /// `Outcome::Failed` で抜けた（`on_failed` でリカバリへ飛んだ場合も含む）。
    Failed,
}

/// 航跡（Voyage Trace）の 1 歩。どの輪の何周目をどう通過したかを順に記録する。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceStep {
    pub phase_index: usize,
    #[serde(
        default = "crate::spec::one",
        skip_serializing_if = "crate::spec::is_one"
    )]
    pub round: u32,
    pub outcome: TraceOutcome,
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
    /// detached の worker を起こした launchd の job の label。worker 自身が最後に bootout する。
    #[serde(default)]
    pub launchd_label: Option<String>,
    /// 表示するログ（既定は `logs/<run_id>.log`。v0.109 の swap の run は launchd job のログを指す）。
    #[serde(default)]
    pub log_path: Option<PathBuf>,
    /// 止まった時（終状態・一時停止）に wire で知らせる宛先（`agent@<repo>[/<lane>]`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_to: Option<String>,
    /// 外部（Agent の `vp chain begin` / `step`）が進める run の lease。この時刻までは worker が居なくても
    /// 幽霊として回収しない。過ぎたら [`LEASE_EXPIRED_ERROR`] で Failed にする。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_until_ms: Option<u64>,
    /// Succeeded で終わった時に同じ repo で順に起こす chain（鎖同士の連結）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<String>,
    /// resume で Queued に戻った run の続きの位置。worker が slot を取ったらここから走る。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_at: Option<RunCursor>,
    /// 最後に resume した時刻（worker の pid が付くまでの猶予の起点）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumed_at_ms: Option<u64>,
    /// `links` で何段目に起こされた run か（0 = 直接起こした）。循環する links の暴走止めに使う。
    #[serde(default, skip_serializing_if = "is_zero")]
    pub link_depth: u32,
    /// 実際に通過した輪と周の航跡（旧形式の run では空）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trace: Vec<TraceStep>,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_zero(n: &u32) -> bool {
    *n == 0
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
                max_rounds: p.max_rounds,
                reborn_exit: p.reborn_exit,
                on_done: p.on_done.clone(),
                on_failed: p.on_failed.clone(),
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
        links: spec.links.clone(),
        resume_at: None,
        resumed_at_ms: None,
        link_depth: 0,
        trace: Vec::new(),
    }
}

/// `R2/3` の形の周の表示（1 周しか回らない輪は出さない）。
#[must_use]
pub fn round_badge(round: u32, ceiling: u32) -> Option<String> {
    (round > 1 || ceiling > 1).then(|| format!("R{round}/{ceiling}"))
}

impl ChainRun {
    /// いま走っている・止まっている phase（Running / Reborn の時だけ）。
    #[must_use]
    pub fn current_phase(&self) -> Option<(usize, &RunPhase)> {
        match self.state {
            ChainRunState::Running { phase_index, .. }
            | ChainRunState::Reborn { phase_index, .. } => {
                self.phases.get(phase_index).map(|p| (phase_index, p))
            }
            _ => None,
        }
    }

    /// `2/4 Build & Sign` の形の進み具合（周を回る輪は ` R2/3` を添える。一時停止は先頭に `↻`）。
    /// Running / Reborn 以外は状態名。
    #[must_use]
    pub fn progress_label(&self) -> String {
        let Some((i, p)) = self.current_phase() else {
            return self.state.label().to_string();
        };
        let mut s = format!("{}/{} {}", i + 1, self.phases.len(), p.label);
        if let Some(c) = self.state.cursor()
            && let Some(badge) = round_badge(c.round, c.ceiling)
        {
            s.push(' ');
            s.push_str(&badge);
        }
        if self.state.is_paused() {
            s.insert_str(0, "↻ ");
        }
        s
    }

    /// phase の繋ぎ方（ルーティング核）。enqueue 時に検証済みなので、壊れるのは手で書き換えた run だけ。
    pub fn topology(&self) -> Result<crate::topology::Topology, crate::topology::TopologyError> {
        crate::topology::Topology::from_phases(self.phases.iter().map(RunPhase::links))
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

    /// 輪の周に入ったことを航跡に記録する。
    pub fn record_phase_enter(&mut self, phase_index: usize, round: u32) {
        if self.trace.last().is_some_and(|s| {
            s.phase_index == phase_index && s.round == round && s.outcome == TraceOutcome::Entered
        }) {
            return;
        }
        if self.trace.len() >= MAX_TRACE_STEPS {
            self.trace.remove(0);
        }
        self.trace.push(TraceStep {
            phase_index,
            round: round.max(1),
            outcome: TraceOutcome::Entered,
        });
    }

    /// 輪の周の結末を航跡に記録する。
    pub fn record_phase_outcome(&mut self, phase_index: usize, round: u32, outcome: TraceOutcome) {
        let round = round.max(1);
        if let Some(last) = self.trace.last_mut()
            && last.phase_index == phase_index
            && last.round == round
            && last.outcome == TraceOutcome::Entered
        {
            last.outcome = outcome;
            return;
        }
        if self.trace.len() >= MAX_TRACE_STEPS {
            self.trace.remove(0);
        }
        self.trace.push(TraceStep {
            phase_index,
            round,
            outcome,
        });
    }
}

/// 完了・終了（`is_settled()`）から `ttl_ms` を超えて古くなった run か（calculation）。
///
/// `Queued` / `Running` / `Reborn`（一時停止）は経過時間によらず絶対に期限切れにしない。
#[must_use]
pub fn is_expired_settled(run: &ChainRun, ttl_ms: u64, now_ms: u64) -> bool {
    if !run.state.is_settled() {
        return false;
    }
    let anchor = run.finished_at_ms.unwrap_or(run.created_at_ms);
    now_ms.saturating_sub(anchor) > ttl_ms
}

/// `(repo_root, chain_id)` ごとに「直近 `ttl_ms` 以内 かつ 新しい順に `max_per_chain` 件」から外れた
/// 終了済み run の `run_id` を返す（calculation）。
///
/// `Queued` / `Running` / `Reborn`（一時停止）は件数・日数にかかわらず絶対に含めない。
#[must_use]
pub fn expired_settled_run_ids(
    runs: &[ChainRun],
    ttl_ms: u64,
    max_per_chain: usize,
    now_ms: u64,
) -> Vec<String> {
    let mut by_chain: BTreeMap<(&Path, &str), Vec<&ChainRun>> = BTreeMap::new();
    for run in runs {
        if run.state.is_settled() {
            by_chain
                .entry((run.repo_root.as_path(), run.chain_id.as_str()))
                .or_default()
                .push(run);
        }
    }
    let mut expired = Vec::new();
    for group in by_chain.values_mut() {
        group.sort_by(|a, b| {
            let ta = a.finished_at_ms.unwrap_or(a.created_at_ms);
            let tb = b.finished_at_ms.unwrap_or(b.created_at_ms);
            tb.cmp(&ta)
                .then_with(|| b.created_at_ms.cmp(&a.created_at_ms))
                .then_with(|| b.run_id.cmp(&a.run_id))
        });
        for (idx, run) in group.iter().enumerate() {
            if idx >= max_per_chain || is_expired_settled(run, ttl_ms, now_ms) {
                expired.push(run.run_id.clone());
            }
        }
    }
    expired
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
/// - launchd の job が残っていれば生きている（detached の worker の pid が付く前も、job を見て判断する）
/// - pid がまだ無い run は作成（resume した run は resume）から [`WORKER_PID_GRACE_MS`] の間だけ待つ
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
    // resume で Queued に戻った run は、resume の時刻から数える（作成時刻はずっと前）
    let since = run.resumed_at_ms.unwrap_or(0).max(run.created_at_ms);
    if run.worker_pid.is_none() && now_ms.saturating_sub(since) < WORKER_PID_GRACE_MS {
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
    let cursor = run.state.cursor();
    if !run.trace.is_empty()
        && let Some(c) = cursor
    {
        run.record_phase_outcome(c.phase_index, c.round, TraceOutcome::Failed);
    }
    let error = if run.lease_until_ms.is_some() {
        LEASE_EXPIRED_ERROR
    } else {
        WORKER_EXITED_ERROR
    };
    run.finish(
        ChainRunState::Failed {
            phase_index: cursor.map(|c| c.phase_index),
            round: cursor.map(|c| c.round),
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

    /// [`Self::update`] と同じだが、この書き換えで run が止まったら（終状態、または一時停止の Reborn に
    /// 入ったら）`notify_to` へ知らせる。判定は lock の中の「書き換え前は active・書き換え後は active でない」
    /// なので、同じ停止を二度は知らせない（resume して再び止まった時は、新しい停止として知らせる）。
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

    /// 終わった run の記録（状態ファイル `.kdl` と旧 `.json`・既定のログ・lock）を消す。
    /// 走っている run・一時停止中（Reborn）の run は消さない。
    pub fn remove(&self, run_id: &str) -> Result<(), StoreError> {
        let run = self.load(run_id)?;
        if !run.state.is_settled() {
            return Err(StoreError::Io(io::Error::other(
                "走っている・一時停止中の run は消せない（先に cancel する）",
            )));
        }
        for path in [self.run_path(run_id)?, self.legacy_run_path(run_id)?] {
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        // detached の job が後始末できずに残した退避 binary と plist（worker が起きなかった時など）を消す。
        // launchd の登録（終わった job）は残りうるが、label は起こすたびに変わるので次の登録と衝突しない
        if let Some(label) = &run.launchd_label {
            crate::detached::release(self, label);
        }
        crate::detached::release_for_run(self, run_id);
        // ログは chains の置き場の中のものだけ消す（v0.109 の swap の launchd ログは swap 側の持ち物）
        let _ = fs::remove_file(self.default_log_path(run_id)?);
        let _ = fs::remove_file(self.locks_dir().join(format!("{run_id}.lock")));
        Ok(())
    }

    /// 完了・終了（`is_settled()`）してから `ttl_ms` を超えたか、`(repo_root, chain_id)` ごとの
    /// `max_per_chain` 件を超えた古い終了済み run（`.kdl` / 旧 `.json`）・ログ・lock、
    /// および孤立した detached 退避物を掃除し、消した `run_id` を返す。
    pub fn prune_expired_settled(
        &self,
        ttl_ms: u64,
        max_per_chain: usize,
        now_ms: u64,
    ) -> Vec<String> {
        let runs = self.list();
        let target_ids = expired_settled_run_ids(&runs, ttl_ms, max_per_chain, now_ms);
        let mut removed = Vec::with_capacity(target_ids.len());
        for id in target_ids {
            if self.remove(&id).is_ok() {
                removed.push(id);
            }
        }
        crate::detached::prune_orphaned_staging(self, |run_id| {
            self.run_path(run_id).is_ok_and(|p| p.exists())
                || self.legacy_run_path(run_id).is_ok_and(|p| p.exists())
        });
        removed
    }

    /// 既定の保持条件（7 日間 かつ 1 Chain あたり最大 4 件）で古い終了済み run を掃除する。
    pub fn prune_default_history(&self, now_ms: u64) -> Vec<String> {
        self.prune_expired_settled(CHAIN_HISTORY_TTL_MS, MAX_HISTORY_PER_CHAIN, now_ms)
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
                .map(|(i, c)| {
                    ChainPhaseSpec::new(
                        format!("p{i}"),
                        format!("Phase {i}"),
                        c.iter().map(|s| (*s).to_string()).collect(),
                    )
                })
                .collect(),
            links: Vec::new(),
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
        let s = serde_json::to_value(ChainRunState::running(1)).unwrap();
        assert_eq!(
            s,
            serde_json::json!({"kind": "running", "phase_index": 1, "round": 1, "ceiling": 1})
        );
        // 旧形式（round / ceiling が無い）は 1 周目・上限 1
        let old: ChainRunState =
            serde_json::from_value(serde_json::json!({"kind": "running", "phase_index": 2}))
                .unwrap();
        assert_eq!(old, ChainRunState::running(2));
        let paused = ChainRunState::Reborn {
            phase_index: 1,
            round: 3,
            ceiling: 3,
            note: None,
        };
        assert_eq!(
            serde_json::to_value(&paused).unwrap(),
            serde_json::json!({"kind": "reborn", "phase_index": 1, "round": 3, "ceiling": 3})
        );
        assert!(!paused.is_active() && paused.is_paused() && !paused.is_settled());
        let f: ChainRunState =
            serde_json::from_value(serde_json::json!({"kind": "failed", "error": "x"})).unwrap();
        assert_eq!(
            f,
            ChainRunState::Failed {
                phase_index: None,
                round: None,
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
        run.state = ChainRunState::running(1);
        run.started_at_ms = Some(1_000);
        assert_eq!(run.progress_label(), "2/2 Phase 1");
        run.state = ChainRunState::Running {
            phase_index: 1,
            round: 2,
            ceiling: 3,
        };
        assert_eq!(run.progress_label(), "2/2 Phase 1 R2/3");
        run.state = ChainRunState::Reborn {
            phase_index: 0,
            round: 3,
            ceiling: 3,
            note: None,
        };
        assert_eq!(run.progress_label(), "↻ 1/2 Phase 0 R3/3");
        assert_eq!(round_badge(1, 1), None);
        assert_eq!(round_badge(1, 4).as_deref(), Some("R1/4"));
        run.state = ChainRunState::running(1);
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

        // resume で Queued に戻った run は resume の時刻から猶予を数える
        let mut resumed = base.clone();
        resumed.resumed_at_ms = Some(90_000);
        assert!(!reap_decision(&resumed, 91_000, none));
        assert!(reap_decision(&resumed, 90_000 + WORKER_PID_GRACE_MS, none));
        // 一時停止中（Reborn）は worker が居ないのが正常なので回収しない
        let mut paused = base.clone();
        paused.state = ChainRunState::Reborn {
            phase_index: 0,
            round: 1,
            ceiling: 1,
            note: None,
        };
        assert!(!reap_decision(&paused, 99_999_999, none));

        let mut with_pid = base.clone();
        with_pid.worker_pid = Some(42);
        with_pid.state = ChainRunState::Running {
            phase_index: 0,
            round: 2,
            ceiling: 3,
        };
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
                round: Some(2),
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
                r.state = ChainRunState::Reborn {
                    phase_index: 0,
                    round: 1,
                    ceiling: 1,
                    note: None,
                };
                true
            })
            .unwrap();
        assert!(
            store.remove(&older.run_id).is_err(),
            "一時停止中（Reborn）も消せない"
        );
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
                r.state = ChainRunState::running(0);
                true
            })
            .unwrap();
        assert!(store.run_path("old-1").unwrap().exists());
        assert!(!store.runs_dir().join("old-1.json").exists());
        assert_eq!(
            store.load("old-1").unwrap().state,
            ChainRunState::running(0)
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
                        round: None,
                        exit_code: None,
                        error: "x".into()
                    }
                ),
                ("old-1".to_string(), ChainRunState::running(0)),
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

    // Memory: mem_1Ci65ZtwKKtDytdGo1Vpnv
    #[test]
    fn expired_settled_keeps_at_most_4_within_7d_and_never_touches_active_or_reborn() {
        let s = spec("check", "s", &[&["a"]]);
        let base_now = 1_000_000_000_u64;
        let mk = |id: &str,
                  chain: &str,
                  repo: &str,
                  state: ChainRunState,
                  created: u64,
                  fin: Option<u64>| {
            let mut r = new_run(
                id.into(),
                Path::new(repo),
                &spec(chain, "s", &[&["a"]]),
                created,
            );
            r.state = state;
            r.finished_at_ms = fin;
            r
        };

        // ちょうど 7 日以内は残し、7 日 + 1ms は期限切れ
        let boundary_keep = mk(
            "keep-edge",
            "check",
            "/repo",
            ChainRunState::Succeeded,
            base_now - CHAIN_HISTORY_TTL_MS - 500,
            Some(base_now - CHAIN_HISTORY_TTL_MS),
        );
        let boundary_drop = mk(
            "drop-ttl",
            "check",
            "/repo",
            ChainRunState::Failed {
                phase_index: Some(0),
                round: Some(1),
                exit_code: Some(1),
                error: "err".into(),
            },
            base_now - CHAIN_HISTORY_TTL_MS - 500,
            Some(base_now - CHAIN_HISTORY_TTL_MS - 1),
        );
        assert!(!is_expired_settled(
            &boundary_keep,
            CHAIN_HISTORY_TTL_MS,
            base_now
        ));
        assert!(is_expired_settled(
            &boundary_drop,
            CHAIN_HISTORY_TTL_MS,
            base_now
        ));

        // Reborn（一時停止）は finished_at_ms が入っていても 30 日経っていても絶対に期限切れにしない
        let mut paused = new_run("paused-old".into(), Path::new("/repo"), &s, 1_000);
        paused.finish(
            ChainRunState::Reborn {
                phase_index: 0,
                round: 3,
                ceiling: 3,
                note: None,
            },
            2_000,
        );
        let running = mk(
            "running-old",
            "check",
            "/repo",
            ChainRunState::running(0),
            1_000,
            None,
        );
        let queued = mk(
            "queued-old",
            "check",
            "/repo",
            ChainRunState::Queued,
            1_000,
            None,
        );
        assert!(!is_expired_settled(&paused, CHAIN_HISTORY_TTL_MS, base_now));
        assert!(!is_expired_settled(
            &running,
            CHAIN_HISTORY_TTL_MS,
            base_now
        ));
        assert!(!is_expired_settled(&queued, CHAIN_HISTORY_TTL_MS, base_now));

        // 同じ (repo_root, chain_id) に 7 日以内の settled が 6 件ある → 新しい 4 件を残し 5・6 件目を削除
        let runs = vec![
            paused,
            running,
            queued,
            mk(
                "s6",
                "check",
                "/repo",
                ChainRunState::Succeeded,
                base_now - 1_000,
                Some(base_now - 900),
            ),
            mk(
                "s5",
                "check",
                "/repo",
                ChainRunState::Cancelled,
                base_now - 2_000,
                Some(base_now - 1_900),
            ),
            mk(
                "s4",
                "check",
                "/repo",
                ChainRunState::Succeeded,
                base_now - 3_000,
                Some(base_now - 2_900),
            ),
            mk(
                "s3",
                "check",
                "/repo",
                ChainRunState::Succeeded,
                base_now - 4_000,
                Some(base_now - 3_900),
            ),
            mk(
                "s2",
                "check",
                "/repo",
                ChainRunState::Succeeded,
                base_now - 5_000,
                Some(base_now - 4_900),
            ),
            mk(
                "s1",
                "check",
                "/repo",
                ChainRunState::Succeeded,
                base_now - 6_000,
                Some(base_now - 5_900),
            ),
            boundary_drop,
            // 別 chain / 別 repo は独立した 4 件枠を持つ
            mk(
                "other-chain",
                "lint",
                "/repo",
                ChainRunState::Succeeded,
                base_now - 10_000,
                Some(base_now - 9_000),
            ),
            mk(
                "other-repo",
                "check",
                "/repo2",
                ChainRunState::Succeeded,
                base_now - 10_000,
                Some(base_now - 9_000),
            ),
        ];
        let mut expired =
            expired_settled_run_ids(&runs, CHAIN_HISTORY_TTL_MS, MAX_HISTORY_PER_CHAIN, base_now);
        expired.sort();
        assert_eq!(expired, vec!["drop-ttl", "s1", "s2"]);
    }

    // Memory: mem_1Ci65ZtwKKtDytdGo1Vpnv
    #[test]
    fn prune_expired_settled_cleans_kdl_legacy_json_logs_and_orphan_detached_artifacts() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ChainStore::at(tmp.path().join("chains"));
        let now = 2_000_000_000_u64;
        let s = spec("check", "s", &[&["a"]]);

        // 1..=5 件の 7 日以内 settled（新しい 4 件 r2..=r5 が残り、5 件目の古い r1 が消える）
        for i in 1..=5_u64 {
            let id = format!("000000000000{i}-aaaaaaaa");
            let mut r = new_run(id.clone(), Path::new("/repo"), &s, now - (10 - i) * 1_000);
            r.finish(ChainRunState::Succeeded, now - (10 - i) * 1_000 + 100);
            store.save(&r).unwrap();
            std::fs::write(store.default_log_path(&id).unwrap(), format!("log {i}")).unwrap();
        }

        // 別 chain の 7 日超え旧 .json + log + detached 退避物（初回 + resume 後の両方）
        let old_json_id = "0000000000099-oldjson0";
        write_legacy(
            &store,
            old_json_id,
            now - CHAIN_HISTORY_TTL_MS - 5_000,
            serde_json::json!({"kind": "cancelled"}),
        );
        std::fs::create_dir_all(store.logs_dir()).unwrap();
        std::fs::write(store.default_log_path(old_json_id).unwrap(), "legacy log").unwrap();

        let src_bin = tmp.path().join("vp-src");
        std::fs::write(&src_bin, b"vp").unwrap();
        let mut old_detached = new_run(
            "0000000000088-detached".into(),
            Path::new("/repo"),
            &spec("swap", "s", &[&["a"]]),
            now - CHAIN_HISTORY_TTL_MS - 10_000,
        );
        old_detached.detached = true;
        let plan1 = crate::detached::plan(
            &store,
            &old_detached,
            &crate::detached::LaunchEnv::default(),
        )
        .unwrap();
        crate::detached::stage(&plan1, &src_bin).unwrap();
        old_detached.resumed_at_ms = Some(42);
        let plan2 = crate::detached::plan(
            &store,
            &old_detached,
            &crate::detached::LaunchEnv::default(),
        )
        .unwrap();
        crate::detached::stage(&plan2, &src_bin).unwrap();
        old_detached.launchd_label = Some(plan2.label.clone());
        old_detached.finish(ChainRunState::Succeeded, now - CHAIN_HISTORY_TTL_MS - 9_000);
        store.save(&old_detached).unwrap();

        // run ファイルが存在しない完全孤立の detached 退避物も掃除する
        let orphan_run = new_run("0000000000077-orphan00".into(), Path::new("/repo"), &s, 1);
        let orphan_plan =
            crate::detached::plan(&store, &orphan_run, &crate::detached::LaunchEnv::default())
                .unwrap();
        crate::detached::stage(&orphan_plan, &src_bin).unwrap();

        // 古くても Reborn（一時停止）と Running は絶対に消さない
        let mut paused = new_run(
            "0000000000000-paused00".into(),
            Path::new("/repo"),
            &s,
            1_000,
        );
        paused.finish(
            ChainRunState::Reborn {
                phase_index: 0,
                round: 2,
                ceiling: 2,
                note: None,
            },
            2_000,
        );
        let paused_plan =
            crate::detached::plan(&store, &paused, &crate::detached::LaunchEnv::default()).unwrap();
        crate::detached::stage(&paused_plan, &src_bin).unwrap();
        paused.launchd_label = Some(paused_plan.label.clone());
        store.save(&paused).unwrap();
        std::fs::write(
            store.default_log_path(&paused.run_id).unwrap(),
            "paused log",
        )
        .unwrap();

        let mut pruned = store.prune_default_history(now);
        pruned.sort();
        assert_eq!(
            pruned,
            vec![
                "0000000000001-aaaaaaaa",
                "0000000000088-detached",
                "0000000000099-oldjson0",
            ]
        );
        // 削除確認
        assert!(!store.run_path("0000000000001-aaaaaaaa").unwrap().exists());
        assert!(
            !store
                .default_log_path("0000000000001-aaaaaaaa")
                .unwrap()
                .exists()
        );
        assert!(
            !store
                .runs_dir()
                .join(format!("{old_json_id}.json"))
                .exists()
        );
        assert!(!store.default_log_path(old_json_id).unwrap().exists());
        assert!(!plan1.staged_bin.exists() && !plan1.plist_path.exists());
        assert!(!plan2.staged_bin.exists() && !plan2.plist_path.exists());
        assert!(!orphan_plan.staged_bin.exists() && !orphan_plan.plist_path.exists());

        // 保持確認（新しい 4 件 + Reborn + その退避物とログ）
        for keep in 2..=5 {
            let id = format!("000000000000{keep}-aaaaaaaa");
            assert!(store.run_path(&id).unwrap().exists(), "{id}");
            assert!(store.default_log_path(&id).unwrap().exists(), "{id}");
        }
        assert!(store.load(&paused.run_id).unwrap().state.is_paused());
        assert!(store.default_log_path(&paused.run_id).unwrap().exists());
        assert!(paused_plan.staged_bin.exists() && paused_plan.plist_path.exists());
    }

    // Memory: mem_1Ci65ZtwKKtDytdGo1Vpnv
    #[test]
    fn trace_recording_updates_entered_step_in_place() {
        let mut r = new_run(
            "r".into(),
            Path::new("/repo"),
            &spec("c", "s", &[&["a"], &["b"]]),
            1,
        );
        r.record_phase_enter(0, 1);
        r.record_phase_enter(0, 1); // 冪等
        assert_eq!(
            r.trace,
            vec![TraceStep {
                phase_index: 0,
                round: 1,
                outcome: TraceOutcome::Entered,
            }]
        );
        r.record_phase_outcome(0, 1, TraceOutcome::Reborn);
        r.record_phase_enter(0, 2);
        r.record_phase_outcome(0, 2, TraceOutcome::Done);
        assert_eq!(
            r.trace,
            vec![
                TraceStep {
                    phase_index: 0,
                    round: 1,
                    outcome: TraceOutcome::Reborn,
                },
                TraceStep {
                    phase_index: 0,
                    round: 2,
                    outcome: TraceOutcome::Done,
                },
            ]
        );
    }
}
