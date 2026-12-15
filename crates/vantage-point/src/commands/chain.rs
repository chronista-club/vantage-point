//! `vp chain` — 明示定義の chain（`.vp.kdl` の `chain` / `.vp/{chains,tasks}/*.luau`）の一覧・検証・実行と、
//! Agent が自分で進める run（begin / step / finish / fail）。
//!
//! 実装の正本は `vp-chains`（R-Peek の Chains タブと同じもの）。ここは引数・表示と、CLI と MCP
//! （`mcp::chain`）が共有する操作層 [`perform`] を持つ。状態は `<vp_state_dir>/chains/` のファイルで、
//! daemon を介さない（design 98）。daemon を使うのは `--notify` の wire 送信だけ。
//!
//! `swap-handoff` / `swap-phase` / `swap-finish`（hidden）は、swap の detached job
//! （`scripts/mise/swap_detached.rb`）が run の状態を書く口。ruby は状態ファイルを直接触らない。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use clap::{ArgGroup, Subcommand};
use serde_json::{Value, json};
use vp_chains::driver::{self, BeginRequest};
use vp_chains::handoff::{self, HandoffOutcome, HandoffRequest};
use vp_chains::liveness::SystemLiveness;
use vp_chains::run::{format_elapsed, now_ms};
use vp_chains::{ChainLoadEntry, ChainRun, ChainStore};

#[derive(Subcommand)]
pub enum ChainCommands {
    /// repo の chain 定義を一覧（壊れた定義もエラー付きで出す）
    #[command(alias = "ls")]
    List {
        #[arg(long)]
        json: bool,
    },
    /// 実行せずに sandbox の Luau VM で定義を検証する（壊れた定義が 1 件でもあれば非 0 で終わる）
    Check {
        /// chain の id か `.luau` の path（省略時は全部）
        target: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// chain を隔離 worker で実行（すぐ返る。進み具合は `vp chain status`）
    Run {
        /// chain の id（`vp chain list` の左端）
        id: String,
        /// 終わったら wire で知らせる（宛先省略時は VP_REPO / VP_LANE の lane）
        #[arg(long, num_args = 0..=1, default_missing_value = "")]
        notify: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// run の一覧（新しい順）。run id を渡すとその run の詳細
    Status {
        run_id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// run のログの末尾
    Logs {
        run_id: String,
        #[arg(long, default_value_t = 80)]
        lines: usize,
        #[arg(long)]
        json: bool,
    },
    /// Queued / Running の run を止める
    Cancel {
        run_id: String,
        #[arg(long)]
        json: bool,
    },
    /// 終わった run の記録を消す（run id か --settled で全部）
    Clear {
        run_id: Option<String>,
        #[arg(long, conflicts_with = "run_id")]
        settled: bool,
        #[arg(long)]
        json: bool,
    },
    /// Agent が自分で進める run を始める（Running{0}。lease の間は worker が居なくても回収しない）
    Begin {
        /// chain の id（`[a-zA-Z0-9:_-]+`）
        #[arg(long)]
        id: String,
        #[arg(long)]
        label: Option<String>,
        /// phase の名前（順に。1〜16 個）
        #[arg(long = "phase", required = true)]
        phases: Vec<String>,
        #[arg(long)]
        slot: Option<String>,
        /// lease（秒、既定 1800）。step のたびに延ばす
        #[arg(long)]
        ttl_secs: Option<u64>,
        #[arg(long, num_args = 0..=1, default_missing_value = "")]
        notify: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// 次の phase へ進める（--phase で index か phase id を指定。最後を抜けたら Succeeded）
    Step {
        run_id: String,
        #[arg(long)]
        phase: Option<String>,
        #[arg(long)]
        message: Option<String>,
        #[arg(long)]
        ttl_secs: Option<u64>,
        #[arg(long)]
        json: bool,
    },
    /// Succeeded にする
    Finish {
        run_id: String,
        #[arg(long)]
        message: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Failed にする
    Fail {
        run_id: String,
        #[arg(long)]
        error: String,
        #[arg(long)]
        exit_code: Option<i32>,
        #[arg(long)]
        json: bool,
    },
    /// 隔離 worker の本体（`vp chain run` と R-Peek が起こす。手で打たない）
    #[command(hide = true)]
    Worker {
        #[arg(long)]
        run_id: String,
    },
    /// 終状態の wire 通知を送る（vp-chains が起こす。手で打たない）
    #[command(hide = true)]
    Notify {
        #[arg(long)]
        run_id: String,
    },
    /// swap の受付直後の引き渡し（4 phase・launchd の label・ログを書いて Running{0}）。swap_detached.rb が呼ぶ
    #[command(hide = true)]
    SwapHandoff {
        #[arg(long)]
        run_id: String,
        #[arg(long)]
        repo_root: PathBuf,
        #[arg(long)]
        launchd_label: String,
        #[arg(long)]
        log_path: PathBuf,
    },
    /// swap の phase を進める（終わった run は巻き戻さない）。swap_detached.rb が呼ぶ
    #[command(hide = true)]
    SwapPhase {
        #[arg(long)]
        run_id: String,
        #[arg(long)]
        index: usize,
        #[arg(long)]
        worker_pid: Option<u32>,
    },
    /// swap の結末を書く（初めて終状態に入った時だけ notify 先へ 1 回知らせる）。swap_detached.rb が呼ぶ
    #[command(hide = true, group(ArgGroup::new("outcome").required(true).args(["succeeded", "error"])))]
    SwapFinish {
        #[arg(long)]
        run_id: String,
        #[arg(long)]
        succeeded: bool,
        #[arg(long)]
        error: Option<String>,
    },
}

/// swap の detached job が状態を書く操作（`vp chain swap-*`）。
#[derive(Debug, Clone)]
pub enum SwapOp {
    Handoff(HandoffRequest),
    Phase {
        run_id: String,
        index: usize,
        worker_pid: Option<u32>,
    },
    /// `error` が `None` なら Succeeded。
    Finish {
        run_id: String,
        error: Option<String>,
    },
}

/// swap の操作を行い、`{ "wrote": bool, "run": … }` を返す。
pub fn perform_swap(store: &ChainStore, op: SwapOp) -> Result<Value> {
    let HandoffOutcome { run, wrote } = match op {
        SwapOp::Handoff(req) => handoff::handoff(store, &req)?,
        SwapOp::Phase {
            run_id,
            index,
            worker_pid,
        } => handoff::phase(store, &run_id, index, worker_pid)?,
        SwapOp::Finish { run_id, error } => handoff::finish(store, &run_id, error.as_deref())?,
    };
    Ok(json!({ "wrote": wrote, "run": run_value(store, &run) }))
}

/// CLI と MCP が共有する操作。
#[derive(Debug, Clone)]
pub enum ChainOp {
    List,
    Check {
        target: Option<String>,
    },
    Run {
        id: String,
        notify_to: Option<String>,
    },
    Status {
        run_id: Option<String>,
    },
    Logs {
        run_id: String,
        lines: usize,
    },
    Cancel {
        run_id: String,
    },
    Clear {
        run_id: Option<String>,
        settled: bool,
    },
    Begin(BeginRequest),
    Step {
        run_id: String,
        phase: Option<String>,
        message: Option<String>,
        ttl_secs: Option<u64>,
    },
    Finish {
        run_id: String,
        message: Option<String>,
    },
    Fail {
        run_id: String,
        error: String,
        exit_code: Option<i32>,
    },
}

/// 操作の結果。`ok = false` は「処理はしたが失敗を報告する」（check で壊れた定義があった等）。
pub struct ChainOutcome {
    pub value: Value,
    pub ok: bool,
}

/// `dir` から上へ辿って git の作業場の root（`.git` の dir / file がある所）を探す。無ければ `dir`。
#[must_use]
pub fn repo_root_from(dir: &Path) -> PathBuf {
    dir.ancestors()
        .find(|d| d.join(".git").exists())
        .map_or_else(|| dir.to_path_buf(), Path::to_path_buf)
}

fn repo_root() -> Result<PathBuf> {
    let cwd = std::env::current_dir().context("cwd を読めない")?;
    Ok(repo_root_from(&cwd))
}

/// `--notify` の値を宛先にする。`""`（値なし）は呼び出し元 lane の env から導く。
pub fn resolve_notify(
    flag: Option<String>,
    fallback: impl FnOnce() -> Option<String>,
) -> Result<Option<String>> {
    let Some(raw) = flag else {
        return Ok(None);
    };
    let addr = if raw.trim().is_empty() {
        vp_chains::notify::notify_addr_from_env()
            .or_else(fallback)
            .ok_or_else(|| anyhow!("--notify の宛先を決められない（VP_REPO が無い。--notify agent@<repo>[/<lane>] で指定）"))?
    } else {
        raw.trim().to_string()
    };
    if !vp_chains::notify::valid_notify_addr(&addr) {
        bail!("--notify の宛先 '{addr}' は agent@<repo>[/<lane>] の形で書く");
    }
    Ok(Some(addr))
}

fn entry_json(e: &ChainLoadEntry) -> Value {
    match e {
        ChainLoadEntry::Ready { path, origin, spec } => json!({
            "status": "ready",
            "path": path,
            "origin": origin.label(),
            "spec": spec,
        }),
        ChainLoadEntry::Broken { path, error } => json!({
            "status": "broken",
            "path": path,
            "error": error,
        }),
    }
}

fn check_entries(root: &Path, target: Option<&str>) -> Result<Vec<ChainLoadEntry>> {
    let entries = vp_chains::discover_chains(root);
    let Some(t) = target.map(str::trim).filter(|t| !t.is_empty()) else {
        return Ok(entries);
    };
    let matched: Vec<ChainLoadEntry> = entries
        .into_iter()
        .filter(|e| e.path() == t || e.spec().is_some_and(|s| s.id == t))
        .collect();
    if !matched.is_empty() {
        return Ok(matched);
    }
    // 一覧に無い path（書きかけの定義）も、その場で評価して見せる
    let path = std::env::current_dir()?.join(t);
    if !path.is_file() {
        bail!("'{t}' は chain の id でも .luau の path でもない");
    }
    let meta = std::fs::metadata(&path)?;
    if meta.len() > vp_chains::spec::MAX_SCRIPT_BYTES as u64 {
        return Ok(vec![ChainLoadEntry::Broken {
            path: t.to_string(),
            error: "script が大きすぎる".to_string(),
        }]);
    }
    let source = std::fs::read_to_string(&path)?;
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("chain");
    let name = root.file_name().and_then(|n| n.to_str()).unwrap_or("");
    Ok(vec![match vp_chains::compile_chain_spec(
        t,
        &source,
        &vp_chains::spec::default_id_from_stem(stem),
        &vp_chains::spec::SpecCtx::current(name),
    ) {
        Ok(spec) => ChainLoadEntry::Ready {
            path: t.to_string(),
            origin: vp_chains::ChainOrigin::Local,
            spec,
        },
        Err(error) => ChainLoadEntry::Broken {
            path: t.to_string(),
            error,
        },
    }])
}

fn run_value(store: &ChainStore, run: &ChainRun) -> Value {
    let mut v = serde_json::to_value(run).unwrap_or(Value::Null);
    v["progress"] = json!(run.progress_label());
    v["elapsed"] = json!(format_elapsed(run.elapsed_ms(now_ms())));
    if let Ok(p) = store.log_path_of(run) {
        v["log"] = json!(p);
    }
    v
}

/// 操作を実行する（CLI と MCP の共通の本体）。
pub fn perform(store: &ChainStore, root: &Path, op: ChainOp) -> Result<ChainOutcome> {
    let done = |value: Value| Ok(ChainOutcome { value, ok: true });
    match op {
        ChainOp::List => {
            let entries = vp_chains::discover_chains(root);
            done(json!({
                "repo_root": root,
                "chains": entries.iter().map(entry_json).collect::<Vec<_>>(),
            }))
        }
        ChainOp::Check { target } => {
            let entries = check_entries(root, target.as_deref())?;
            let broken = entries
                .iter()
                .filter(|e| matches!(e, ChainLoadEntry::Broken { .. }))
                .count();
            Ok(ChainOutcome {
                value: json!({
                    "repo_root": root,
                    "broken": broken,
                    "chains": entries.iter().map(entry_json).collect::<Vec<_>>(),
                }),
                ok: broken == 0,
            })
        }
        ChainOp::Run { id, notify_to } => {
            let entries = vp_chains::discover_chains(root);
            let spec = vp_chains::find_chain(&entries, &id).ok_or_else(|| {
                anyhow!("chain '{id}' が無い（`vp chain list` で定義と壊れた定義を確認）")
            })?;
            let run = vp_chains::enqueue_and_spawn(store, root, spec, notify_to)?;
            done(run_value(store, &run))
        }
        ChainOp::Status { run_id } => {
            let runs = store.list_reconciled(&SystemLiveness);
            match run_id {
                Some(id) => {
                    let run = runs
                        .iter()
                        .find(|r| r.run_id == id)
                        .ok_or_else(|| anyhow!("run '{id}' が無い"))?;
                    done(run_value(store, run))
                }
                None => done(Value::Array(
                    runs.iter().map(|r| run_value(store, r)).collect(),
                )),
            }
        }
        ChainOp::Logs { run_id, lines } => {
            let text = driver::read_logs(store, &run_id, lines)?;
            done(json!({ "run_id": run_id, "lines": lines, "log": text }))
        }
        ChainOp::Cancel { run_id } => {
            let run = vp_chains::cancel_run(store, &run_id)?;
            done(run_value(store, &run))
        }
        ChainOp::Clear { run_id, settled } => {
            let cleared = match (run_id, settled) {
                (Some(id), _) => {
                    vp_chains::clear_run(store, &id)?;
                    vec![id]
                }
                (None, true) => driver::clear_settled(store),
                (None, false) => bail!("clear には run id か --settled が要る"),
            };
            done(json!({ "cleared": cleared }))
        }
        ChainOp::Begin(req) => {
            let run = driver::begin_external(store, root, req)?;
            done(run_value(store, &run))
        }
        ChainOp::Step {
            run_id,
            phase,
            message,
            ttl_secs,
        } => {
            let run = driver::step_external(
                store,
                &run_id,
                phase.as_deref(),
                message.as_deref(),
                ttl_secs,
            )?;
            done(run_value(store, &run))
        }
        ChainOp::Finish { run_id, message } => {
            let run = driver::finish_external(store, &run_id, message.as_deref())?;
            done(run_value(store, &run))
        }
        ChainOp::Fail {
            run_id,
            error,
            exit_code,
        } => {
            let run = driver::fail_external(store, &run_id, &error, exit_code)?;
            done(run_value(store, &run))
        }
    }
}

// ── CLI の表示 ───────────────────────────────────────────────────────────────────────────────

fn run_line(run: &Value) -> String {
    let s = |k: &str| run.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let state = run
        .pointer("/state/kind")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut line = format!(
        "{:<24} {:<10} {:<22} {:<28} {}",
        s("run_id"),
        state,
        s("chain_id"),
        s("progress"),
        s("elapsed"),
    );
    if let Some(err) = run.pointer("/state/error").and_then(Value::as_str) {
        line.push_str(&format!("\n    ✗ {err}"));
    }
    line
}

fn print_human(op_kind: &str, value: &Value) {
    match op_kind {
        "list" | "check" => {
            let chains = value["chains"].as_array().cloned().unwrap_or_default();
            if chains.is_empty() {
                println!(
                    "(chain の定義なし — `.vp.kdl` に chain \"<path>.luau\" を書くか、.vp/chains/*.luau を置く)"
                );
            }
            for c in chains {
                if c["status"] == "broken" {
                    println!(
                        "✗ {}: {}",
                        c["path"].as_str().unwrap_or(""),
                        c["error"].as_str().unwrap_or("")
                    );
                } else {
                    let spec = &c["spec"];
                    println!(
                        "{:<22} {:<28} slot={:<14} phases={:<2} {}{} [{}]",
                        spec["id"].as_str().unwrap_or(""),
                        spec["label"].as_str().unwrap_or(""),
                        spec["slot"].as_str().unwrap_or(""),
                        spec["phases"].as_array().map_or(0, Vec::len),
                        if spec["detached"] == true {
                            "detached "
                        } else {
                            ""
                        },
                        c["path"].as_str().unwrap_or(""),
                        c["origin"].as_str().unwrap_or(""),
                    );
                }
            }
        }
        "status" => match value.as_array() {
            Some(runs) if runs.is_empty() => println!("(run なし)"),
            Some(runs) => runs.iter().for_each(|r| println!("{}", run_line(r))),
            None => println!("{}", run_line(value)),
        },
        "logs" => println!("{}", value["log"].as_str().unwrap_or("")),
        "clear" => {
            let n = value["cleared"].as_array().map_or(0, Vec::len);
            println!("{n} 件の run を消した");
        }
        _ => println!("{}", run_line(value)),
    }
}

/// 終状態の run を `notify_to` へ wire で知らせる（`vp chain notify`）。
fn send_notify(store: &ChainStore, run_id: &str) -> Result<()> {
    let run = store.load(run_id)?;
    let Some(to) = run.notify_to.clone() else {
        return Ok(());
    };
    if run.state.is_active() {
        bail!("run '{run_id}' はまだ終わっていない");
    }
    let log = store.log_path_of(&run).ok();
    let body = vp_chains::notify::notify_body(&run, log.as_deref());
    let payload = json!({ "from": "vp-chain", "to": [to], "body": body });
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(crate::repo::daemon_wire::call("/api/wire/send", payload))
        .map_err(|e| anyhow!("{e}"))?;
    Ok(())
}

fn print_swap(value: Value) -> Result<()> {
    println!("{}", serde_json::to_string(&value)?);
    Ok(())
}

pub fn execute(cmd: ChainCommands) -> Result<()> {
    let store = ChainStore::from_env();
    let (kind, op, json_out) = match cmd {
        ChainCommands::Worker { run_id } => {
            let run = vp_chains::run_worker(&store, &run_id)?;
            if run.state.is_active() && run.launchd_label.is_none() {
                bail!("run '{run_id}' が終わらないまま worker が抜けた");
            }
            return Ok(());
        }
        ChainCommands::Notify { run_id } => return send_notify(&store, &run_id),
        ChainCommands::SwapHandoff {
            run_id,
            repo_root,
            launchd_label,
            log_path,
        } => {
            return print_swap(perform_swap(
                &store,
                SwapOp::Handoff(HandoffRequest {
                    run_id,
                    repo_root,
                    launchd_label,
                    log_path,
                }),
            )?);
        }
        ChainCommands::SwapPhase {
            run_id,
            index,
            worker_pid,
        } => {
            return print_swap(perform_swap(
                &store,
                SwapOp::Phase {
                    run_id,
                    index,
                    worker_pid,
                },
            )?);
        }
        ChainCommands::SwapFinish {
            run_id,
            succeeded,
            error,
        } => {
            let error = if succeeded { None } else { error };
            return print_swap(perform_swap(&store, SwapOp::Finish { run_id, error })?);
        }
        ChainCommands::List { json } => ("list", ChainOp::List, json),
        ChainCommands::Check { target, json } => ("check", ChainOp::Check { target }, json),
        ChainCommands::Run { id, notify, json } => (
            "run",
            ChainOp::Run {
                id,
                notify_to: resolve_notify(notify, || None)?,
            },
            json,
        ),
        ChainCommands::Status { run_id, json } => ("status", ChainOp::Status { run_id }, json),
        ChainCommands::Logs {
            run_id,
            lines,
            json,
        } => ("logs", ChainOp::Logs { run_id, lines }, json),
        ChainCommands::Cancel { run_id, json } => ("cancel", ChainOp::Cancel { run_id }, json),
        ChainCommands::Clear {
            run_id,
            settled,
            json,
        } => ("clear", ChainOp::Clear { run_id, settled }, json),
        ChainCommands::Begin {
            id,
            label,
            phases,
            slot,
            ttl_secs,
            notify,
            json,
        } => (
            "begin",
            ChainOp::Begin(BeginRequest {
                chain_id: id,
                label,
                phases,
                slot,
                ttl_secs,
                notify_to: resolve_notify(notify, || None)?,
            }),
            json,
        ),
        ChainCommands::Step {
            run_id,
            phase,
            message,
            ttl_secs,
            json,
        } => (
            "step",
            ChainOp::Step {
                run_id,
                phase,
                message,
                ttl_secs,
            },
            json,
        ),
        ChainCommands::Finish {
            run_id,
            message,
            json,
        } => ("finish", ChainOp::Finish { run_id, message }, json),
        ChainCommands::Fail {
            run_id,
            error,
            exit_code,
            json,
        } => (
            "fail",
            ChainOp::Fail {
                run_id,
                error,
                exit_code,
            },
            json,
        ),
    };
    let outcome = perform(&store, &repo_root()?, op)?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&outcome.value)?);
    } else {
        print_human(kind, &outcome.value);
    }
    if !outcome.ok {
        bail!("壊れた chain 定義がある");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notify_flag_resolution() {
        assert_eq!(resolve_notify(None, || None).unwrap(), None);
        assert_eq!(
            resolve_notify(Some("agent@vp/x".into()), || None)
                .unwrap()
                .as_deref(),
            Some("agent@vp/x")
        );
        assert!(resolve_notify(Some("bad addr".into()), || None).is_err());
    }

    #[test]
    fn swap_ops_write_the_kdl_run_and_status_reads_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let store = ChainStore::at(root.join("state"));
        let handed = perform_swap(
            &store,
            SwapOp::Handoff(HandoffRequest {
                run_id: "swap-20261215-101010-abcd1234".into(),
                repo_root: root.to_path_buf(),
                launchd_label: "club.chronista.vantage-point.swap.t".into(),
                log_path: root.join("swap.log"),
            }),
        )
        .unwrap();
        assert_eq!(handed["wrote"], true);
        assert_eq!(handed["run"]["progress"], "1/4 Preflight");
        assert_eq!(handed["run"]["log"], json!(root.join("swap.log")));
        let id = "swap-20261215-101010-abcd1234".to_string();
        assert!(store.runs_dir().join(format!("{id}.kdl")).is_file());

        let stepped = perform_swap(
            &store,
            SwapOp::Phase {
                run_id: id.clone(),
                index: 1,
                worker_pid: Some(std::process::id()),
            },
        )
        .unwrap();
        assert_eq!(stepped["run"]["progress"], "2/4 Build & Sign");
        let done = perform_swap(
            &store,
            SwapOp::Finish {
                run_id: id.clone(),
                error: Some("build failed".into()),
            },
        )
        .unwrap();
        assert_eq!(done["wrote"], true);
        assert_eq!(done["run"]["state"]["kind"], "failed");
        assert_eq!(done["run"]["state"]["phase_index"], 1);
        let again = perform_swap(
            &store,
            SwapOp::Finish {
                run_id: id.clone(),
                error: None,
            },
        )
        .unwrap();
        assert_eq!(again["wrote"], false, "二度目の finish は何もしない");

        let status = perform(&store, root, ChainOp::Status { run_id: Some(id) }).unwrap();
        assert_eq!(status.value["state"]["error"], "build failed");
        assert!(
            perform_swap(
                &store,
                SwapOp::Phase {
                    run_id: "nope".into(),
                    index: 0,
                    worker_pid: None
                }
            )
            .is_err()
        );
    }

    #[test]
    fn swap_finish_requires_an_outcome() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(subcommand)]
            cmd: ChainCommands,
        }
        assert!(Cli::try_parse_from(["vp", "swap-finish", "--run-id", "x"]).is_err());
        assert!(
            Cli::try_parse_from([
                "vp",
                "swap-finish",
                "--run-id",
                "x",
                "--succeeded",
                "--error",
                "e"
            ])
            .is_err()
        );
        assert!(Cli::try_parse_from(["vp", "swap-finish", "--run-id", "x", "--succeeded"]).is_ok());
        assert!(Cli::try_parse_from(["vp", "swap-finish", "--run-id", "x", "--error", ""]).is_ok());
    }

    #[test]
    fn perform_walks_an_external_run_and_check_reports_broken() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join(".vp/chains")).unwrap();
        std::fs::write(
            root.join(".vp/chains/ok.luau"),
            r#"return { id = "ok", phases = { { cmd = {"true"} } } }"#,
        )
        .unwrap();
        std::fs::write(root.join(".vp/chains/bad.luau"), "return 1").unwrap();
        let store = ChainStore::at(root.join("state"));

        let all = perform(&store, root, ChainOp::Check { target: None }).unwrap();
        assert!(!all.ok);
        assert_eq!(all.value["broken"], 1);
        let one = perform(
            &store,
            root,
            ChainOp::Check {
                target: Some("ok".into()),
            },
        )
        .unwrap();
        assert!(one.ok);

        let begun = perform(
            &store,
            root,
            ChainOp::Begin(BeginRequest {
                chain_id: "release".into(),
                phases: vec!["A".into(), "B".into()],
                ..Default::default()
            }),
        )
        .unwrap();
        let id = begun.value["run_id"].as_str().unwrap().to_string();
        assert_eq!(begun.value["progress"], "1/2 A");
        let stepped = perform(
            &store,
            root,
            ChainOp::Step {
                run_id: id.clone(),
                phase: None,
                message: Some("A done".into()),
                ttl_secs: None,
            },
        )
        .unwrap();
        assert_eq!(stepped.value["progress"], "2/2 B");
        let detail = perform(
            &store,
            root,
            ChainOp::Status {
                run_id: Some(id.clone()),
            },
        )
        .unwrap();
        assert_eq!(detail.value["state"]["kind"], "running");
        perform(
            &store,
            root,
            ChainOp::Finish {
                run_id: id.clone(),
                message: None,
            },
        )
        .unwrap();
        let logs = perform(
            &store,
            root,
            ChainOp::Logs {
                run_id: id.clone(),
                lines: 80,
            },
        )
        .unwrap();
        assert!(logs.value["log"].as_str().unwrap().contains("A done"));
        let cleared = perform(
            &store,
            root,
            ChainOp::Clear {
                run_id: None,
                settled: true,
            },
        )
        .unwrap();
        assert_eq!(cleared.value["cleared"], json!([id]));
        assert!(
            perform(
                &store,
                root,
                ChainOp::Clear {
                    run_id: None,
                    settled: false
                }
            )
            .is_err()
        );
    }
}
