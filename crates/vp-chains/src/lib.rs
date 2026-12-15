//! Chains — 明示定義の Luau chain と、隔離 worker で進む永続 FSM（design 98）。
//!
//! `vantage-point`（CLI の `vp chain`）と `vp-app`（R-Peek の Chains タブ / Bottom Edge の地ステータス）が
//! 同じ実装を共有する。状態は `<vp_state_dir>/chains/` のファイルだけで、daemon を介さない
//! （GUI の再起動・daemon の再起動を跨いでも run は進み、読み直せる）。
//!
//! - [`spec`]: `.luau` を sandbox の VM で評価して [`spec::ChainSpec`] に検証する
//! - [`discover`]: `.vp.kdl` の `chain` と `.vp/{chains,tasks}/*.luau` を集める（mise tasks は取り込まない）
//! - [`run`]: run の FSM・置き場（アトミック保存、幽霊回収、旧 `.json` の読み取り互換）
//! - [`run_kdl`]: run の状態ファイル（`runs/<run_id>.kdl`、型注釈付き KDL v2）の形
//! - [`handoff`]: launchd に引き渡した run（swap の detached job）の書き手 — `vp chain swap-*` の本体
//! - [`liveness`]: worker の pid / launchd job の生存確認
//! - [`worker`]: enqueue と隔離 worker、cancel / clear
//! - [`driver`]: Agent が自分で進める run（begin / step / finish / fail、lease 付き）
//! - [`notify`]: 終状態の wire 通知（`--notify`）

pub mod discover;
pub mod driver;
pub mod handoff;
pub mod liveness;
pub mod notify;
pub mod run;
pub mod run_kdl;
pub mod spec;
pub mod worker;

pub use discover::{ChainLoadEntry, ChainOrigin, discover_chains, find_chain};
pub use run::{ChainRun, ChainRunState, ChainStore, RunPhase};
pub use spec::{ChainPhaseSpec, ChainSpec, compile_chain_spec};
pub use worker::{cancel_run, clear_run, enqueue_and_spawn, run_worker};
