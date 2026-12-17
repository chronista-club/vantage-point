//! MCP の `chain` tool — `vp chain` と同じ操作（`commands::chain::perform`）を 1 本の tool の `action` で呼ぶ。

use super::*;
use crate::commands::chain::{ChainOp, perform, repo_root_from, resolve_notify};
use vp_chains::driver::BeginRequest;
use vp_chains::init::{self, InitOptions, Preset};

/// `chain` tool の操作。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ChainAction {
    List,
    Init,
    Check,
    Run,
    Status,
    Logs,
    Cancel,
    Clear,
    Begin,
    Step,
    Reborn,
    Resume,
    Finish,
    Fail,
}

/// Parameters for the chain tool。action ごとに使う欄だけを読む。
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ChainParams {
    pub action: ChainAction,
    /// run / begin: chain の id。check: chain の id か `.luau` の path（省略で全部）
    #[serde(default)]
    pub id: Option<String>,
    /// status / logs / cancel / clear / step / finish / fail の対象
    #[serde(default)]
    pub run_id: Option<String>,
    /// run / begin: 終わったら wire で知らせる（宛先省略時は自分の lane）
    #[serde(default)]
    pub notify: Option<bool>,
    /// run / begin: 通知の宛先（`agent@<repo>[/<lane>]`）
    #[serde(default)]
    pub notify_to: Option<String>,
    /// begin: 表示名
    #[serde(default)]
    pub label: Option<String>,
    /// begin: phase の名前（順に、1〜16 個）
    #[serde(default)]
    pub phases: Option<Vec<String>>,
    /// begin: slot（省略時は id）
    #[serde(default)]
    pub slot: Option<String>,
    /// begin / step / reborn: lease（秒、既定 1800）
    #[serde(default)]
    pub ttl_secs: Option<u64>,
    /// begin: 各 phase が 1 回の突入で回ってよい周（1〜32、既定 1）
    #[serde(default)]
    pub max_rounds: Option<u32>,
    /// resume: 延ばす周の数（1〜32。省略時はその phase の max_rounds）
    #[serde(default)]
    pub rounds: Option<u32>,
    /// step: 進め先（index か phase id。省略時は次）
    #[serde(default)]
    pub phase: Option<String>,
    /// step / reborn / resume / finish: ログに足す 1 行
    #[serde(default)]
    pub message: Option<String>,
    /// fail: 失敗の理由
    #[serde(default)]
    pub error: Option<String>,
    /// fail: exit code
    #[serde(default)]
    pub exit_code: Option<i32>,
    /// logs: 末尾の行数（既定 80）
    #[serde(default)]
    pub lines: Option<usize>,
    /// clear: 終わった run を全部消す
    #[serde(default)]
    pub settled: Option<bool>,
    /// init: 構成（auto | rust | node | minimal、既定 auto）
    #[serde(default)]
    pub preset: Option<String>,
    /// init: 出力先（repo 相対、既定 `scripts/chains`。`.vp/chains` または `.vp/tasks` なら `.vp.kdl` は変えない）
    #[serde(default)]
    pub dir: Option<String>,
    /// init: 何も書かず計画だけを返す
    #[serde(default)]
    pub dry_run: Option<bool>,
    /// init: 既存の `.luau` と補助 `.rb` も上書きする
    #[serde(default)]
    pub force: Option<bool>,
}

fn need(v: Option<String>, what: &str) -> Result<String, McpError> {
    v.filter(|s| !s.trim().is_empty())
        .ok_or_else(|| McpError::invalid_params(format!("{what} が要る"), None))
}

/// params を操作にする（calculation。通知の宛先の既定は `self_addr`）。
pub(crate) fn chain_op(p: ChainParams, self_addr: Option<String>) -> Result<ChainOp, McpError> {
    let notify = || -> Result<Option<String>, McpError> {
        let flag = match (&p.notify_to, p.notify) {
            (Some(addr), _) => Some(addr.clone()),
            (None, Some(true)) => Some(String::new()),
            _ => None,
        };
        resolve_notify(flag, || self_addr.clone())
            .map_err(|e| McpError::invalid_params(e.to_string(), None))
    };
    Ok(match p.action {
        ChainAction::List => ChainOp::List,
        ChainAction::Init => ChainOp::Init(InitOptions {
            preset: p
                .preset
                .as_deref()
                .map_or(Ok(Preset::Auto), str::parse::<Preset>)
                .map_err(|e| McpError::invalid_params(e, None))?,
            dir: p
                .dir
                .clone()
                .unwrap_or_else(|| init::DEFAULT_DIR.to_string()),
            dry_run: p.dry_run.unwrap_or(false),
            force: p.force.unwrap_or(false),
        }),
        ChainAction::Check => ChainOp::Check {
            target: p.id.clone(),
        },
        ChainAction::Run => ChainOp::Run {
            notify_to: notify()?,
            id: need(p.id.clone(), "id")?,
        },
        ChainAction::Status => ChainOp::Status {
            run_id: p.run_id.clone(),
        },
        ChainAction::Logs => ChainOp::Logs {
            run_id: need(p.run_id.clone(), "run_id")?,
            lines: p.lines.unwrap_or(80),
        },
        ChainAction::Cancel => ChainOp::Cancel {
            run_id: need(p.run_id.clone(), "run_id")?,
        },
        ChainAction::Clear => ChainOp::Clear {
            run_id: p.run_id.clone(),
            settled: p.settled.unwrap_or(false),
        },
        ChainAction::Begin => ChainOp::Begin(BeginRequest {
            notify_to: notify()?,
            chain_id: need(p.id.clone(), "id")?,
            label: p.label.clone(),
            phases: p.phases.clone().unwrap_or_default(),
            slot: p.slot.clone(),
            ttl_secs: p.ttl_secs,
            max_rounds: p.max_rounds,
        }),
        ChainAction::Step => ChainOp::Step {
            run_id: need(p.run_id.clone(), "run_id")?,
            phase: p.phase.clone(),
            message: p.message.clone(),
            ttl_secs: p.ttl_secs,
        },
        ChainAction::Reborn => ChainOp::Reborn {
            run_id: need(p.run_id.clone(), "run_id")?,
            message: p.message.clone(),
            ttl_secs: p.ttl_secs,
        },
        ChainAction::Resume => ChainOp::Resume {
            run_id: need(p.run_id.clone(), "run_id")?,
            rounds: p.rounds,
            message: p.message.clone(),
        },
        ChainAction::Finish => ChainOp::Finish {
            run_id: need(p.run_id.clone(), "run_id")?,
            message: p.message.clone(),
        },
        ChainAction::Fail => ChainOp::Fail {
            run_id: need(p.run_id.clone(), "run_id")?,
            error: need(p.error.clone(), "error")?,
            exit_code: p.exit_code,
        },
    })
}

#[tool_router(router = chain_router, vis = "pub(crate)")]
impl VantageMcp {
    #[tool(
        description = "Chains (R-Peek Chains / `vp chain`): explicit Luau-defined chains and a persistent FSM. action: list | init (optional preset auto|rust|node|minimal, dir, dry_run, force: write standard chains check/test/ship:gate/sync/tidy as .luau under dir (default scripts/chains) and register them in .vp.kdl (not when dir is .vp/chains or .vp/tasks, which are discovered automatically); existing files (.luau and the tidy-steps.rb helper) are kept unless force; dry_run writes nothing) | check (id or .luau path; validates in the sandbox without running) | run (id; queued on an isolated worker, returns at once) | status (optional run_id) | logs (run_id, lines) | cancel (run_id) | clear (run_id or settled=true) | begin (id, phases[], optional label/slot/ttl_secs/max_rounds: start an agent-driven run at phase 0 with a lease) | step (run_id, optional phase index-or-id, message, ttl_secs: advance and extend the lease; leaving the last phase succeeds) | reborn (run_id, message: go round the current phase once more; at the round ceiling the run pauses as `reborn`) | resume (run_id, optional rounds, message: extend the ceiling of a paused run and continue; worker runs are re-queued) | finish (run_id, message) | fail (run_id, error, exit_code). Phases are loops: a phase may declare max_rounds / reborn_exit / on_done / on_failed and a chain may declare links (chains to start after it succeeds). notify=true (or notify_to) sends a wire command to your lane when the run stops (settles or pauses), so you do not need to poll. Only explicit definitions are listed (.vp.kdl `chain` and .vp/chains|tasks/*.luau); mise tasks are not imported."
    )]
    async fn chain(
        &self,
        rmcp::handler::server::wrapper::Parameters(params): rmcp::handler::server::wrapper::Parameters<ChainParams>,
    ) -> Result<CallToolResult, McpError> {
        let self_addr = self.self_lane.from_address().ok();
        let op = chain_op(params, self_addr)?;
        let outcome = tokio::task::spawn_blocking(move || {
            let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
            let store = vp_chains::ChainStore::from_env();
            perform(&store, &repo_root_from(&cwd), op).map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| McpError::internal_error(e.to_string(), None))?
        .map_err(|e| McpError::invalid_params(e, None))?;
        let mut value = outcome.value;
        if !outcome.ok {
            value["ok"] = serde_json::Value::Bool(false);
        }
        Ok(CallToolResult::success(vec![
            rmcp::model::ContentBlock::text(value.to_string()),
        ]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(v: serde_json::Value) -> ChainParams {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn chain_tool_is_routed() {
        assert!(VantageMcp::chain_router().has_route("chain"));
    }

    #[test]
    fn params_map_to_ops_and_validate_required_fields() {
        let op = chain_op(
            params(serde_json::json!({"action": "run", "id": "check", "notify": true})),
            Some("agent@vp/x".into()),
        )
        .unwrap();
        match op {
            ChainOp::Run { id, notify_to } => {
                assert_eq!(id, "check");
                // VP_REPO があればそちらが先。どちらにせよ宛先は決まる
                assert!(notify_to.is_some());
            }
            other => panic!("{other:?}"),
        }
        let op = chain_op(
            params(serde_json::json!({"action": "begin", "id": "r", "phases": ["a", "b"], "notify_to": "agent@vp"})),
            None,
        )
        .unwrap();
        assert!(
            matches!(op, ChainOp::Begin(BeginRequest { ref notify_to, .. }) if notify_to.as_deref() == Some("agent@vp"))
        );
        assert!(chain_op(params(serde_json::json!({"action": "run"})), None).is_err());
        assert!(
            chain_op(
                params(serde_json::json!({"action": "fail", "run_id": "x"})),
                None
            )
            .is_err()
        );
        assert!(chain_op(params(serde_json::json!({"action": "step"})), None).is_err());
        assert!(chain_op(params(serde_json::json!({"action": "reborn"})), None).is_err());
        let op = chain_op(
            params(serde_json::json!({"action": "resume", "run_id": "r", "rounds": 3})),
            None,
        )
        .unwrap();
        assert!(matches!(
            op,
            ChainOp::Resume {
                rounds: Some(3),
                ..
            }
        ));
        let op = chain_op(
            params(serde_json::json!({"action": "init", "preset": "node", "dry_run": true, "dir": ".vp/chains"})),
            None,
        )
        .unwrap();
        assert!(matches!(
            op,
            ChainOp::Init(InitOptions { preset: Preset::Node, dry_run: true, force: false, ref dir })
                if dir == ".vp/chains"
        ));
        assert!(matches!(
            chain_op(params(serde_json::json!({"action": "init"})), None).unwrap(),
            ChainOp::Init(InitOptions { preset: Preset::Auto, ref dir, .. }) if dir == "scripts/chains"
        ));
        assert!(
            chain_op(
                params(serde_json::json!({"action": "init", "preset": "python"})),
                None
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<ChainParams>(serde_json::json!({"action": "explode"}))
                .is_err()
        );
    }
}
