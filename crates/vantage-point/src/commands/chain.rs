//! `vp chain` — 明示定義の chain（`.vp.kdl` の `chain` / `.vp/{chains,tasks}/*.luau`）の一覧・検証・実行と、
//! Agent が自分で進める run（begin / step / reborn / finish / fail）、一時停止した run の再開（resume）。
//!
//! 実装の正本は `vp-chains`（R-Peek の Chains タブと同じもの）。ここは引数・表示と、CLI と MCP
//! （`mcp::chain`）が共有する操作層 [`perform`] を持つ。状態は `<vp_state_dir>/chains/` のファイルで、
//! daemon を介さない（design 98）。daemon を使うのは `--notify` の wire 送信だけ。
//!
//! `__worker`（hidden）は隔離 worker の本体。`detached` の chain は launchd の job がこれを呼ぶ。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use clap::Subcommand;
use serde_json::{Value, json};
use vp_chains::driver::{self, BeginRequest};
use vp_chains::init::{self, InitOptions, Preset};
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
    /// 定番 Chains（check / test / ship:gate / sync / tidy）の雛形を repo に書き出し、`.vp.kdl` に登録する
    Init {
        /// 何も書かず、作る・更新するファイルと Chain ID だけを表示する
        #[arg(long)]
        dry_run: bool,
        /// 既存の `.luau` と補助 `.rb` も上書きする（無ければ既存は触らずスキップ）
        #[arg(long)]
        force: bool,
        /// 構成（auto は Cargo.toml → package.json の順に検出）
        #[arg(long, default_value = "auto", value_parser = ["auto", "rust", "node", "minimal"])]
        preset: String,
        /// 出力先（repo 相対）。`.vp/chains` または `.vp/tasks` を選ぶと `.vp.kdl` は変えない
        #[arg(long, default_value = init::DEFAULT_DIR)]
        dir: String,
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
    /// 周の上限で一時停止（Reborn）した run を、上限を延ばして続きから再開する
    Resume {
        run_id: String,
        /// 延ばす周の数（1〜32。省略時はその phase の max_rounds）
        #[arg(long)]
        rounds: Option<u32>,
        #[arg(long)]
        message: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Queued / Running / 一時停止中の run を止める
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
        /// 各 phase が 1 回の突入で回ってよい周（1〜32、既定 1）。`reborn` で周を進める
        #[arg(long)]
        max_rounds: Option<u32>,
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
    /// いまの phase をもう 1 周回す（Reborn）。周の上限に届いたら一時停止（resume で延長）
    Reborn {
        run_id: String,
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
    /// 隔離 worker の本体（`vp chain run` / R-Peek / launchd の job が起こす。手で打たない）
    #[command(name = "__worker", alias = "worker", hide = true)]
    Worker {
        #[arg(long)]
        run_id: String,
    },
    /// 止まった時の wire 通知を送る（vp-chains が起こす。手で打たない）
    #[command(hide = true)]
    Notify {
        #[arg(long)]
        run_id: String,
    },
}

/// CLI と MCP が共有する操作。
#[derive(Debug, Clone)]
pub enum ChainOp {
    List,
    Init(InitOptions),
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
    Resume {
        run_id: String,
        rounds: Option<u32>,
        message: Option<String>,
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
    Reborn {
        run_id: String,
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
        ChainOp::Init(opts) => {
            let report = init::init_repo(root, &opts).map_err(|e| anyhow!("{e}"))?;
            done(serde_json::to_value(report)?)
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
        ChainOp::Resume {
            run_id,
            rounds,
            message,
        } => {
            let run = vp_chains::resume_run(
                store,
                &run_id,
                rounds,
                message.as_deref(),
                &vp_chains::SystemLauncher::detect(),
            )?;
            done(run_value(store, &run))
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
        ChainOp::Reborn {
            run_id,
            message,
            ttl_secs,
        } => {
            let run = driver::reborn_external(store, &run_id, message.as_deref(), ttl_secs)?;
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
        "init" => {
            let s = |v: &Value| v.as_str().unwrap_or("").to_string();
            println!(
                "vp chain init{} — preset={} dir={}",
                if value["dry_run"] == true {
                    " (dry-run: 何も書いていない)"
                } else {
                    ""
                },
                s(&value["preset"]),
                s(&value["dir"]),
            );
            for f in value["files"].as_array().into_iter().flatten() {
                println!("  {:<14} {}", s(&f["action"]), s(&f["path"]));
            }
            if let Some(m) = value.get("manifest").filter(|m| !m.is_null()) {
                let added = m["added"].as_array().map_or(0, Vec::len);
                println!(
                    "  {:<14} {} (+{added} chain)",
                    s(&m["action"]),
                    s(&m["path"])
                );
            }
            let ids: Vec<String> = value["chains"]
                .as_array()
                .into_iter()
                .flatten()
                .map(s)
                .collect();
            println!("chains: {}", ids.join(", "));
        }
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

pub fn execute(cmd: ChainCommands) -> Result<()> {
    let store = ChainStore::from_env();
    let (kind, op, json_out) = match cmd {
        ChainCommands::Worker { run_id } => {
            let run = vp_chains::run_worker(&store, &run_id)?;
            if run.state.is_active() {
                bail!("run '{run_id}' が止まらないまま worker が抜けた");
            }
            return Ok(());
        }
        ChainCommands::Notify { run_id } => return send_notify(&store, &run_id),
        ChainCommands::List { json } => ("list", ChainOp::List, json),
        ChainCommands::Init {
            dry_run,
            force,
            preset,
            dir,
            json,
        } => (
            "init",
            ChainOp::Init(InitOptions {
                preset: preset.parse::<Preset>().map_err(|e| anyhow!("{e}"))?,
                dir,
                dry_run,
                force,
            }),
            json,
        ),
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
        ChainCommands::Resume {
            run_id,
            rounds,
            message,
            json,
        } => (
            "resume",
            ChainOp::Resume {
                run_id,
                rounds,
                message,
            },
            json,
        ),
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
            max_rounds,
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
                max_rounds,
            }),
            json,
        ),
        ChainCommands::Reborn {
            run_id,
            message,
            ttl_secs,
            json,
        } => (
            "reborn",
            ChainOp::Reborn {
                run_id,
                message,
                ttl_secs,
            },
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
    fn init_parses_flags_and_rejects_unknown_preset() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(subcommand)]
            cmd: ChainCommands,
        }
        let ok = Cli::try_parse_from([
            "vp",
            "init",
            "--dry-run",
            "--force",
            "--preset",
            "node",
            "--dir",
            ".vp/chains",
            "--json",
        ])
        .unwrap();
        assert!(matches!(
            ok.cmd,
            ChainCommands::Init { dry_run: true, force: true, json: true, ref preset, ref dir }
                if preset == "node" && dir == ".vp/chains"
        ));
        assert!(Cli::try_parse_from(["vp", "init", "--preset", "python"]).is_err());
        assert!(matches!(
            Cli::try_parse_from(["vp", "init"]).unwrap().cmd,
            ChainCommands::Init {
                dry_run: false,
                force: false,
                ..
            }
        ));
    }

    #[test]
    fn init_op_writes_into_a_temp_repo_and_reports_json() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
        let store = ChainStore::at(root.join("state"));
        let op = |dry_run| {
            ChainOp::Init(InitOptions {
                preset: Preset::Auto,
                dir: init::DEFAULT_DIR.into(),
                dry_run,
                force: false,
            })
        };
        let dry = perform(&store, root, op(true)).unwrap();
        assert_eq!(dry.value["dry_run"], true);
        assert!(!root.join("scripts").exists());
        let done = perform(&store, root, op(false)).unwrap();
        assert!(done.ok);
        assert_eq!(done.value["chains"][2], "ship:gate");
        // 書いた定義は list で全部 ready
        let list = perform(&store, root, ChainOp::List).unwrap();
        let chains = list.value["chains"].as_array().unwrap();
        assert_eq!(chains.len(), 5);
        assert!(chains.iter().all(|c| c["status"] == "ready"));
    }

    #[test]
    fn worker_is_reachable_as_double_underscore_and_swap_writers_are_gone() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(subcommand)]
            cmd: ChainCommands,
        }
        // launchd の job は `chain __worker`、v0.109 までに起こした worker は `chain worker` で呼ぶ
        for name in ["__worker", "worker"] {
            assert!(
                matches!(
                    Cli::try_parse_from(["vp", name, "--run-id", "x"]).map(|c| c.cmd),
                    Ok(ChainCommands::Worker { .. })
                ),
                "{name}"
            );
        }
        // ruby の書き手（swap-*）は廃止した
        for gone in ["swap-handoff", "swap-phase", "swap-finish"] {
            assert!(
                Cli::try_parse_from(["vp", gone, "--run-id", "x"]).is_err(),
                "{gone}"
            );
        }
        assert!(Cli::try_parse_from(["vp", "resume", "r", "--rounds", "3"]).is_ok());
        assert!(Cli::try_parse_from(["vp", "reborn", "r", "--message", "m"]).is_ok());
    }

    #[test]
    fn reborn_and_resume_walk_an_external_spiral() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let store = ChainStore::at(root.join("state"));
        let begun = perform(
            &store,
            root,
            ChainOp::Begin(BeginRequest {
                chain_id: "review".into(),
                phases: vec!["Review".into()],
                max_rounds: Some(2),
                ..Default::default()
            }),
        )
        .unwrap();
        let id = begun.value["run_id"].as_str().unwrap().to_string();
        let reborn = |store: &ChainStore| {
            perform(
                store,
                root,
                ChainOp::Reborn {
                    run_id: id.clone(),
                    message: None,
                    ttl_secs: None,
                },
            )
            .unwrap()
        };
        assert_eq!(reborn(&store).value["progress"], "1/1 Review R2/2");
        let paused = reborn(&store);
        assert_eq!(paused.value["state"]["kind"], "reborn");
        assert_eq!(paused.value["progress"], "↻ 1/1 Review R2/2");
        let resumed = perform(
            &store,
            root,
            ChainOp::Resume {
                run_id: id.clone(),
                rounds: Some(1),
                message: Some("あと 1 周".into()),
            },
        )
        .unwrap();
        assert_eq!(resumed.value["state"]["kind"], "running");
        assert_eq!(resumed.value["state"]["round"], 3);
        assert_eq!(resumed.value["state"]["ceiling"], 3);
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
