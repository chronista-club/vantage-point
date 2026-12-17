//! Chains — 明示定義の Luau chain と、隔離 worker で進む永続 FSM（design 98）。
//!
//! `vantage-point`（CLI の `vp chain`）と `vp-app`（R-Peek の Chains タブ / Bottom Edge の地ステータス）が
//! 同じ実装を共有する。状態は `<vp_state_dir>/chains/` のファイルだけで、daemon を介さない
//! （GUI の再起動・daemon の再起動を跨いでも run は進み、読み直せる）。
//!
//! - [`spec`]: `.luau` を sandbox の VM で評価して [`spec::ChainSpec`] に検証する
//! - [`discover`]: `.vp.kdl` の `chain` と `.vp/{chains,tasks}/*.luau` を集める（mise tasks は取り込まない）
//! - [`init`]: `vp chain init` — 定番 Chains の雛形を repo に書き出す（構成の検出・計画・`.vp.kdl` への追記）
//! - [`run`]: run の FSM・置き場（アトミック保存、幽霊回収、旧 `.json` の読み取り互換）
//! - [`run_kdl`]: run の状態ファイル（`runs/<run_id>.kdl`、型注釈付き KDL v2）の形
//! - [`topology`]: 輪（phase）の繋ぎ方 — `club-nostos` と合意した純粋ルーティング核（螺旋の Reborn・
//!   上限での一時停止・リカバリの輪）
//! - [`detached`]: `detached = true` の worker を launchd の job として切り離す（macOS）
//! - [`liveness`]: worker の pid / launchd job の生存確認
//! - [`worker`]: enqueue と隔離 worker、resume / cancel / clear、Succeeded 後の `links`
//! - [`driver`]: Agent が自分で進める run（begin / step / reborn / finish / fail、lease 付き）
//! - [`notify`]: 止まった時（終状態・一時停止）の wire 通知（`--notify`）

pub mod detached;
pub mod discover;
pub mod driver;
pub mod init;
pub mod liveness;
pub mod notify;
pub mod run;
pub mod run_kdl;
pub mod spec;
pub mod topology;
pub mod worker;

pub use discover::{ChainLoadEntry, ChainOrigin, discover_chains, find_chain};
pub use run::{
    CHAIN_HISTORY_TTL_MS, ChainRun, ChainRunState, ChainStore, MAX_HISTORY_PER_CHAIN, RunCursor,
    RunPhase, TraceOutcome, TraceStep,
};
pub use spec::{ChainPhaseSpec, ChainSpec, compile_chain_spec};
pub use worker::{
    SystemLauncher, WorkerLauncher, cancel_run, clear_run, enqueue_and_spawn, resume_run,
    run_worker,
};
