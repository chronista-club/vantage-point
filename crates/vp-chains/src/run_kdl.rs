//! run の状態ファイル（`runs/<run_id>.kdl`）の形 — [`ChainRun`] ⇄ 型注釈付き KDL v2（calculations だけ）。
//!
//! ```kdl
//! run (run-id)"0001797306312671-1a2b3c4d" chain=check slot=check version=1 detached=#true {
//!     label Check
//!     repo-root (path)"/Users/me/repos/vantage-point"
//!     (failed)state "exit code 2" phase=(phase-index)1 round=(round)2 exit=(exit-code)2
//!     timestamps created=(epoch-ms)1797306312671 started=(epoch-ms)1797306312700
//!     worker (pid)51234
//!     launchd club.chronista.vantage-point.chain.x
//!     log-path (path)"/Users/me/.local/state/vp/swap/x.log"
//!     notify (wire-addr)"agent@vantage-point/lane"
//!     lease until=(epoch-ms)1797308112671
//!     resume phase=(phase-index)1 round=(round)4 ceiling=(round)6
//!     link "next:chain"
//!     phase check label=Check max-rounds=(round)3 reborn-exit=(exit-code)75 on-done=exit on-failed=fix {
//!         cmd mise run check
//!         env RUST_LOG info
//!     }
//! }
//! ```
//!
//! - 状態のバリアントは `state` ノードの型注釈（`(queued)` / `(running)` / `(reborn)` / `(succeeded)` /
//!   `(failed)` / `(cancelled)`）で書く。無い・知らない注釈は壊れた run として扱う
//! - `(running)state` の `round` / `ceiling` は 1 なら書かない（読む時も省略は 1。旧形式と同じ形）。
//!   `(reborn)state` は一時停止の位置なので 3 つとも必ず書き、注記があれば引数に置く
//! - 値の型注釈（`(epoch-ms)` など）は読む時は省略してよい。付いていれば期待する名前と一致しなければ壊れている
//! - `env` は 1 組 1 ノードの引数形式（`env "KEY" "VALUE"`）。property 名に使えない key でもそのまま往復する
//! - 文字列の引用・エスケープはすべて club-kdl に任せる（ここでは書かない）。識別子として書ける値は引用符なしになる
//! - 任意の欄（`Option` / 空の `cmd` / 空の `env` / `detached=#false` / 既定の `max-rounds=1` / 空の `link`）は書かない

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::PathBuf;

use club_kdl::{Document, Entry, Node, Value};

use crate::run::{
    ChainRun, ChainRunState, MAX_TRACE_STEPS, RUN_FORMAT_VERSION, RunCursor, RunPhase,
    TraceOutcome, TraceStep,
};

// 型注釈の名前（読み手が `cat` で見て分かるドメインの型）
const TY_RUN_ID: &str = "run-id";
const TY_PATH: &str = "path";
const TY_PHASE_INDEX: &str = "phase-index";
const TY_EXIT_CODE: &str = "exit-code";
const TY_EPOCH_MS: &str = "epoch-ms";
const TY_PID: &str = "pid";
const TY_WIRE_ADDR: &str = "wire-addr";
const TY_ROUND: &str = "round";

const ST_QUEUED: &str = "queued";
const ST_RUNNING: &str = "running";
const ST_REBORN: &str = "reborn";
const ST_SUCCEEDED: &str = "succeeded";
const ST_FAILED: &str = "failed";
const ST_CANCELLED: &str = "cancelled";

const TR_ENTERED: &str = "entered";
const TR_DONE: &str = "done";
const TR_REBORN: &str = "reborn";
const TR_FAILED: &str = "failed";

// ── encode ───────────────────────────────────────────────────────────────────────────────────

/// 型注釈付きの entry を作る。
///
/// club-kdl 0.17 の [`Entry`] には型注釈を付ける公開 API が無い（`ty` は crate 内だけ）。
/// そこで club-kdl 自身に書かせた `key=(ty)value` を club-kdl 自身に読ませて entry を得る —
/// 引用・エスケープの判断は全部 club-kdl のもので、ここは区切りの `=` `(` `)` を並べるだけ。
fn typed(key: Option<&str>, ty: &str, value: Value<'_>) -> Entry<'static> {
    let mut src = String::from("_ ");
    if let Some(k) = key {
        src.push_str(&Value::String(Cow::Borrowed(k)).to_string());
        src.push('=');
    }
    src.push('(');
    src.push_str(&Value::String(Cow::Borrowed(ty)).to_string());
    src.push(')');
    src.push_str(&value.to_string());
    let parsed = Document::parse(&src)
        .ok()
        .and_then(|d| d.into_nodes().into_iter().next())
        .and_then(|n| n.into_parts().0.into_iter().next())
        .map(Entry::into_owned);
    // club-kdl が書いたものを club-kdl が読めないことは無い。起きたら club-kdl の退行なので、テスト（debug）では
    // 落として気づく。release では注釈なしに倒す（値は失わない。読む側は注釈を省略してよい）
    debug_assert!(
        parsed.as_ref().is_some_and(|e| e.ty() == Some(ty)),
        "club-kdl が {src:?} を型注釈付きで読み戻せない"
    );
    parsed.unwrap_or_else(|| {
        let v = value.into_owned();
        match key {
            Some(k) => Entry::prop(k.to_string(), v),
            None => Entry::arg(v),
        }
    })
}

fn s(v: &str) -> Value<'static> {
    Value::String(Cow::Owned(v.to_string()))
}

fn int(v: impl Into<i128>) -> Value<'static> {
    Value::Integer(v.into())
}

fn path_str(p: &std::path::Path, what: &str) -> Result<String, String> {
    p.to_str()
        .map(str::to_string)
        .ok_or_else(|| format!("{what} の path が UTF-8 でない: {}", p.display()))
}

fn leaf(name: &str, entries: Vec<Entry<'static>>) -> Node<'static> {
    let mut n = Node::new(name.to_string());
    n.entries_mut().extend(entries);
    n
}

/// `phase=… round=… ceiling=…`（`skip_ones` なら 1 の round / ceiling を書かない）。
fn push_cursor(e: &mut Vec<Entry<'static>>, c: RunCursor, skip_ones: bool) {
    e.push(typed(
        Some("phase"),
        TY_PHASE_INDEX,
        int(c.phase_index as u64),
    ));
    for (key, v) in [("round", c.round), ("ceiling", c.ceiling)] {
        if !(skip_ones && v == 1) {
            e.push(typed(Some(key), TY_ROUND, int(v)));
        }
    }
}

fn encode_state(state: &ChainRunState) -> Node<'static> {
    let mut n = Node::new("state");
    let ty = match state {
        ChainRunState::Queued => ST_QUEUED,
        ChainRunState::Running { .. } => {
            if let Some(c) = state.cursor() {
                push_cursor(n.entries_mut(), c, true);
            }
            ST_RUNNING
        }
        ChainRunState::Reborn { note, .. } => {
            if let Some(note) = note {
                n.entries_mut().push(Entry::arg(s(note)));
            }
            if let Some(c) = state.cursor() {
                push_cursor(n.entries_mut(), c, false);
            }
            ST_REBORN
        }
        ChainRunState::Succeeded => ST_SUCCEEDED,
        ChainRunState::Failed {
            phase_index,
            round,
            exit_code,
            error,
        } => {
            let e = n.entries_mut();
            e.push(Entry::arg(s(error)));
            if let Some(i) = phase_index {
                e.push(typed(Some("phase"), TY_PHASE_INDEX, int(*i as u64)));
            }
            if let Some(r) = round {
                e.push(typed(Some("round"), TY_ROUND, int(*r)));
            }
            if let Some(c) = exit_code {
                e.push(typed(Some("exit"), TY_EXIT_CODE, int(*c)));
            }
            ST_FAILED
        }
        ChainRunState::Cancelled => ST_CANCELLED,
    };
    n.set_ty(Some(Cow::Borrowed(ty)));
    n
}

fn encode_phase(p: &RunPhase) -> Node<'static> {
    let mut n = leaf("phase", vec![Entry::arg(s(&p.id))]);
    let e = n.entries_mut();
    e.push(Entry::prop("label", s(&p.label)));
    if p.max_rounds != 1 {
        e.push(typed(Some("max-rounds"), TY_ROUND, int(p.max_rounds)));
    }
    if let Some(code) = p.reborn_exit {
        e.push(typed(Some("reborn-exit"), TY_EXIT_CODE, int(code)));
    }
    if let Some(t) = &p.on_done {
        e.push(Entry::prop("on-done", s(t)));
    }
    if let Some(t) = &p.on_failed {
        e.push(Entry::prop("on-failed", s(t)));
    }
    if !p.cmd.is_empty() {
        n.children_mut().push(leaf(
            "cmd",
            p.cmd.iter().map(|c| Entry::arg(s(c))).collect(),
        ));
    }
    for (k, v) in &p.env {
        n.children_mut()
            .push(leaf("env", vec![Entry::arg(s(k)), Entry::arg(s(v))]));
    }
    n
}

fn encode_trace(steps: &[TraceStep]) -> Node<'static> {
    let mut n = Node::new("trace");
    for step in steps {
        let mut s_node = Node::new("step");
        let ty = match step.outcome {
            TraceOutcome::Entered => TR_ENTERED,
            TraceOutcome::Done => TR_DONE,
            TraceOutcome::Reborn => TR_REBORN,
            TraceOutcome::Failed => TR_FAILED,
        };
        s_node.set_ty(Some(Cow::Borrowed(ty)));
        s_node.entries_mut().push(typed(
            Some("phase"),
            TY_PHASE_INDEX,
            int(step.phase_index as u64),
        ));
        if step.round != 1 {
            s_node
                .entries_mut()
                .push(typed(Some("round"), TY_ROUND, int(step.round)));
        }
        n.children_mut().push(s_node);
    }
    n
}

/// run を KDL の文字列にする。path が UTF-8 でない時だけ失敗する（JSON の時と同じ制約）。
pub fn encode_run(run: &ChainRun) -> Result<String, String> {
    let mut root = leaf(
        "run",
        vec![
            typed(None, TY_RUN_ID, s(&run.run_id)),
            Entry::prop("chain", s(&run.chain_id)),
            Entry::prop("slot", s(&run.slot)),
            Entry::prop("version", int(run.version)),
        ],
    );
    if run.detached {
        root.entries_mut()
            .push(Entry::prop("detached", Value::Bool(true)));
    }
    if run.link_depth > 0 {
        root.entries_mut()
            .push(Entry::prop("link-depth", int(run.link_depth)));
    }
    let c = root.children_mut();
    c.push(leaf("label", vec![Entry::arg(s(&run.label))]));
    c.push(leaf(
        "repo-root",
        vec![typed(
            None,
            TY_PATH,
            s(&path_str(&run.repo_root, "repo_root")?),
        )],
    ));
    c.push(encode_state(&run.state));
    let mut ts = vec![typed(Some("created"), TY_EPOCH_MS, int(run.created_at_ms))];
    for (key, v) in [
        ("started", run.started_at_ms),
        ("phase-started", run.phase_started_at_ms),
        ("finished", run.finished_at_ms),
        ("resumed", run.resumed_at_ms),
    ] {
        if let Some(ms) = v {
            ts.push(typed(Some(key), TY_EPOCH_MS, int(ms)));
        }
    }
    c.push(leaf("timestamps", ts));
    if let Some(pid) = run.worker_pid {
        c.push(leaf("worker", vec![typed(None, TY_PID, int(pid))]));
    }
    if let Some(l) = &run.launchd_label {
        c.push(leaf("launchd", vec![Entry::arg(s(l))]));
    }
    if let Some(p) = &run.log_path {
        c.push(leaf(
            "log-path",
            vec![typed(None, TY_PATH, s(&path_str(p, "log_path")?))],
        ));
    }
    if let Some(to) = &run.notify_to {
        c.push(leaf("notify", vec![typed(None, TY_WIRE_ADDR, s(to))]));
    }
    if let Some(until) = run.lease_until_ms {
        c.push(leaf(
            "lease",
            vec![typed(Some("until"), TY_EPOCH_MS, int(until))],
        ));
    }
    if let Some(at) = run.resume_at {
        let mut e = Vec::new();
        push_cursor(&mut e, at, false);
        c.push(leaf("resume", e));
    }
    c.extend(
        run.links
            .iter()
            .map(|l| leaf("link", vec![Entry::arg(s(l))])),
    );
    if !run.trace.is_empty() {
        c.push(encode_trace(&run.trace));
    }
    c.extend(run.phases.iter().map(encode_phase));
    Ok(Document::from_nodes(vec![root]).to_string())
}

// ── decode ───────────────────────────────────────────────────────────────────────────────────

type R<T> = Result<T, String>;

/// 値の型注釈を確かめる（無いのは受け付ける。違う名前は壊れている）。
fn check_ty(entry: &Entry<'_>, expected: Option<&str>, at: &str) -> R<()> {
    match (entry.ty(), expected) {
        (None, _) => Ok(()),
        (Some(t), Some(e)) if t == e => Ok(()),
        (Some(t), Some(e)) => Err(format!("{at} の型注釈 ({t}) は ({e}) であるべき")),
        (Some(t), None) => Err(format!("{at} に型注釈 ({t}) は付けられない")),
    }
}

/// 型注釈の無いはずのノードを確かめる（`state` 以外）。
fn check_node_ty(node: &Node<'_>) -> R<()> {
    match node.ty() {
        None => Ok(()),
        Some(t) => Err(format!("{} に型注釈 ({t}) は付けられない", node.name())),
    }
}

fn nth_arg<'n, 'a>(node: &'n Node<'a>, i: usize) -> Option<&'n Entry<'a>> {
    node.entries().iter().filter(|e| e.name().is_none()).nth(i)
}

/// property（同じ key が重なったら後勝ち。club-kdl の `prop` と同じ）。
fn prop<'n, 'a>(node: &'n Node<'a>, key: &str) -> Option<&'n Entry<'a>> {
    node.entries().iter().rev().find(|e| e.name() == Some(key))
}

fn as_str(entry: &Entry<'_>, ty: Option<&str>, at: &str) -> R<String> {
    check_ty(entry, ty, at)?;
    entry
        .value()
        .as_string()
        .map(str::to_string)
        .ok_or_else(|| format!("{at} は文字列であるべき"))
}

fn as_int<T: TryFrom<i128>>(entry: &Entry<'_>, ty: Option<&str>, at: &str) -> R<T> {
    check_ty(entry, ty, at)?;
    let i = entry
        .value()
        .as_integer()
        .ok_or_else(|| format!("{at} は整数であるべき"))?;
    T::try_from(i).map_err(|_| format!("{at} の値 {i} は範囲外"))
}

fn req_str(node: &Node<'_>, i: usize, ty: Option<&str>, at: &str) -> R<String> {
    let e = nth_arg(node, i).ok_or_else(|| format!("{at} が無い"))?;
    as_str(e, ty, at)
}

fn opt_prop_int<T: TryFrom<i128>>(node: &Node<'_>, key: &str, ty: &str) -> R<Option<T>> {
    let at = format!("{} の {key}", node.name());
    prop(node, key)
        .map(|e| as_int(e, Some(ty), &at))
        .transpose()
}

/// `phase=… round=… ceiling=…` を読む。`default_ones` なら round / ceiling の省略は 1（無ければ壊れている）。
fn decode_cursor(node: &Node<'_>, at: &str, default_ones: bool) -> R<RunCursor> {
    let phase_index = opt_prop_int(node, "phase", TY_PHASE_INDEX)?
        .ok_or_else(|| format!("{at} に phase が無い"))?;
    let pick = |key: &str| -> R<u32> {
        match opt_prop_int::<u32>(node, key, TY_ROUND)? {
            Some(0) => Err(format!("{at} の {key} は 1 以上")),
            Some(v) => Ok(v),
            None if default_ones => Ok(1),
            None => Err(format!("{at} に {key} が無い")),
        }
    };
    let round = pick("round")?;
    let ceiling = pick("ceiling")?;
    Ok(RunCursor {
        phase_index,
        round,
        ceiling,
    })
}

fn decode_state(node: &Node<'_>) -> R<ChainRunState> {
    let ty = node
        .ty()
        .ok_or("state に状態の型注釈（(running) など）が無い")?;
    match ty {
        ST_QUEUED => Ok(ChainRunState::Queued),
        ST_RUNNING => Ok(decode_cursor(node, "(running)state", true)?.running()),
        ST_REBORN => {
            let c = decode_cursor(node, "(reborn)state", false)?;
            let note = nth_arg(node, 0)
                .map(|e| as_str(e, None, "(reborn)state の注記"))
                .transpose()?;
            Ok(ChainRunState::Reborn {
                phase_index: c.phase_index,
                round: c.round,
                ceiling: c.ceiling,
                note,
            })
        }
        ST_SUCCEEDED => Ok(ChainRunState::Succeeded),
        ST_FAILED => Ok(ChainRunState::Failed {
            phase_index: opt_prop_int(node, "phase", TY_PHASE_INDEX)?,
            round: opt_prop_int(node, "round", TY_ROUND)?,
            exit_code: opt_prop_int(node, "exit", TY_EXIT_CODE)?,
            error: req_str(node, 0, None, "(failed)state のエラー文")?,
        }),
        ST_CANCELLED => Ok(ChainRunState::Cancelled),
        other => Err(format!("state の型注釈 ({other}) を知らない")),
    }
}

fn decode_phase(node: &Node<'_>) -> R<RunPhase> {
    check_node_ty(node)?;
    let id = req_str(node, 0, None, "phase の id")?;
    let label = match prop(node, "label") {
        Some(e) => as_str(e, None, "phase の label")?,
        None => id.clone(),
    };
    let max_rounds = match opt_prop_int::<u32>(node, "max-rounds", TY_ROUND)? {
        Some(0) => return Err("phase の max-rounds は 1 以上".into()),
        Some(n) => n,
        None => 1,
    };
    let reborn_exit = opt_prop_int(node, "reborn-exit", TY_EXIT_CODE)?;
    let route = |key: &str| {
        prop(node, key)
            .map(|e| as_str(e, None, &format!("phase の {key}")))
            .transpose()
    };
    let on_done = route("on-done")?;
    let on_failed = route("on-failed")?;
    let mut cmd = Vec::new();
    let mut env = BTreeMap::new();
    for child in node.children() {
        // 知らない子は（型注釈が付いていても）読み飛ばす。run 直下と同じ扱い
        if matches!(child.name(), "cmd" | "env") {
            check_node_ty(child)?;
        }
        match child.name() {
            "cmd" => {
                for e in child.entries() {
                    if e.name().is_some() {
                        return Err("cmd には引数だけを書く".into());
                    }
                    cmd.push(as_str(e, None, "cmd の引数")?);
                }
            }
            "env" => {
                let k = req_str(child, 0, None, "env の key")?;
                let v = req_str(child, 1, None, "env の値")?;
                env.insert(k, v);
            }
            _ => {}
        }
    }
    Ok(RunPhase {
        id,
        label,
        cmd,
        env,
        max_rounds,
        reborn_exit,
        on_done,
        on_failed,
    })
}

/// 1 つの子ノード（`worker` など）の最初の引数。
fn single<'n, 'a>(run: &'n Node<'a>, name: &str) -> R<Option<&'n Entry<'a>>> {
    match run.child(name) {
        None => Ok(None),
        Some(n) => {
            check_node_ty(n)?;
            nth_arg(n, 0)
                .map(Some)
                .ok_or_else(|| format!("{name} に値が無い"))
        }
    }
}

fn decode_trace(node: &Node<'_>) -> R<Vec<TraceStep>> {
    check_node_ty(node)?;
    let mut out = Vec::new();
    for child in node.children() {
        // 知らない子ノードは読み飛ばす（前方互換）
        if child.name() != "step" {
            continue;
        }
        if out.len() >= MAX_TRACE_STEPS * 2 {
            return Err("trace の step が多すぎる".into());
        }
        let outcome = match child.ty() {
            Some(TR_ENTERED) => TraceOutcome::Entered,
            Some(TR_DONE) => TraceOutcome::Done,
            Some(TR_REBORN) => TraceOutcome::Reborn,
            Some(TR_FAILED) => TraceOutcome::Failed,
            Some(other) => return Err(format!("trace step の型注釈 ({other}) を知らない")),
            None => return Err("trace step に結末の型注釈（(done) など）が無い".into()),
        };
        let phase_index =
            opt_prop_int(child, "phase", TY_PHASE_INDEX)?.ok_or("trace step に phase が無い")?;
        let round = match opt_prop_int::<u32>(child, "round", TY_ROUND)? {
            Some(0) => return Err("trace step の round は 1 以上".into()),
            Some(v) => v,
            None => 1,
        };
        out.push(TraceStep {
            phase_index,
            round,
            outcome,
        });
    }
    Ok(out)
}

/// KDL の文字列から run を読む。形が崩れていれば理由を返す（store が `Corrupt` にする）。
pub fn decode_run(text: &str) -> Result<ChainRun, String> {
    let doc = Document::parse(text).map_err(|e| e.to_string())?;
    let run = doc
        .nodes()
        .iter()
        .find(|n| n.name() == "run")
        .ok_or("run ノードが無い")?;
    check_node_ty(run)?;
    let run_id = req_str(run, 0, Some(TY_RUN_ID), "run の id")?;
    let chain_id = as_str(
        prop(run, "chain").ok_or("run に chain が無い")?,
        None,
        "run の chain",
    )?;
    let slot = as_str(
        prop(run, "slot").ok_or("run に slot が無い")?,
        None,
        "run の slot",
    )?;
    let version = match prop(run, "version") {
        Some(e) => as_int(e, None, "run の version")?,
        None => RUN_FORMAT_VERSION,
    };
    let detached = match prop(run, "detached") {
        Some(e) => {
            check_ty(e, None, "run の detached")?;
            e.value()
                .as_bool()
                .ok_or("run の detached は #true / #false であるべき")?
        }
        None => false,
    };

    let link_depth = match prop(run, "link-depth") {
        Some(e) => as_int(e, None, "run の link-depth")?,
        None => 0,
    };

    let label = match single(run, "label")? {
        Some(e) => as_str(e, None, "label")?,
        None => chain_id.clone(),
    };
    let repo_root = PathBuf::from(as_str(
        single(run, "repo-root")?.ok_or("repo-root が無い")?,
        Some(TY_PATH),
        "repo-root",
    )?);
    let state_node = run.child("state").ok_or("state が無い")?;
    let state = decode_state(state_node)?;

    let ts = run.child("timestamps").ok_or("timestamps が無い")?;
    check_node_ty(ts)?;
    let created_at_ms =
        opt_prop_int(ts, "created", TY_EPOCH_MS)?.ok_or("timestamps に created が無い")?;

    let worker_pid = single(run, "worker")?
        .map(|e| as_int(e, Some(TY_PID), "worker"))
        .transpose()?;
    let launchd_label = single(run, "launchd")?
        .map(|e| as_str(e, None, "launchd"))
        .transpose()?;
    let log_path = single(run, "log-path")?
        .map(|e| as_str(e, Some(TY_PATH), "log-path").map(PathBuf::from))
        .transpose()?;
    let notify_to = single(run, "notify")?
        .map(|e| as_str(e, Some(TY_WIRE_ADDR), "notify"))
        .transpose()?;
    let lease_until_ms = match run.child("lease") {
        Some(n) => {
            check_node_ty(n)?;
            Some(opt_prop_int(n, "until", TY_EPOCH_MS)?.ok_or("lease に until が無い")?)
        }
        None => None,
    };
    let phases = run
        .children_named("phase")
        .map(decode_phase)
        .collect::<R<Vec<_>>>()?;
    let resume_at = match run.child("resume") {
        Some(n) => {
            check_node_ty(n)?;
            Some(decode_cursor(n, "resume", false)?)
        }
        None => None,
    };
    let links = run
        .children_named("link")
        .map(|n| {
            check_node_ty(n)?;
            req_str(n, 0, None, "link の chain id")
        })
        .collect::<R<Vec<_>>>()?;
    let trace = match run.child("trace") {
        Some(n) => decode_trace(n)?,
        None => Vec::new(),
    };

    Ok(ChainRun {
        version,
        run_id,
        chain_id,
        label,
        repo_root,
        slot,
        detached,
        phases,
        state,
        created_at_ms,
        started_at_ms: opt_prop_int(ts, "started", TY_EPOCH_MS)?,
        phase_started_at_ms: opt_prop_int(ts, "phase-started", TY_EPOCH_MS)?,
        finished_at_ms: opt_prop_int(ts, "finished", TY_EPOCH_MS)?,
        worker_pid,
        launchd_label,
        log_path,
        notify_to,
        lease_until_ms,
        links,
        resume_at,
        resumed_at_ms: opt_prop_int(ts, "resumed", TY_EPOCH_MS)?,
        link_depth,
        trace,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal(state: ChainRunState) -> ChainRun {
        ChainRun {
            version: RUN_FORMAT_VERSION,
            run_id: "0001797306312671-1a2b3c4d".into(),
            chain_id: "check".into(),
            label: "Check".into(),
            repo_root: PathBuf::from("/r"),
            slot: "check".into(),
            detached: false,
            phases: vec![],
            state,
            created_at_ms: 1_797_306_312_671,
            started_at_ms: None,
            phase_started_at_ms: None,
            finished_at_ms: None,
            worker_pid: None,
            launchd_label: None,
            log_path: None,
            notify_to: None,
            lease_until_ms: None,
            links: vec![],
            resume_at: None,
            resumed_at_ms: None,
            link_depth: 0,
            trace: vec![],
        }
    }

    fn full() -> ChainRun {
        let mut env = BTreeMap::new();
        env.insert("RUST_LOG".into(), "info".into());
        ChainRun {
            detached: true,
            phases: vec![RunPhase {
                id: "check".into(),
                label: "Check".into(),
                cmd: vec!["mise".into(), "run".into(), "check".into()],
                env,
                max_rounds: 3,
                reborn_exit: Some(75),
                on_done: Some("exit".into()),
                on_failed: Some("fix".into()),
            }],
            started_at_ms: Some(1_797_306_312_700),
            phase_started_at_ms: Some(1_797_306_312_800),
            finished_at_ms: Some(1_797_306_313_000),
            worker_pid: Some(51_234),
            launchd_label: Some("club.chronista.vantage-point.swap.x".into()),
            log_path: Some(PathBuf::from("/s/swap/x.log")),
            notify_to: Some("agent@vantage-point/lane".into()),
            lease_until_ms: Some(1_797_308_112_671),
            links: vec!["next:chain".into(), "test".into()],
            resume_at: Some(RunCursor {
                phase_index: 0,
                round: 4,
                ceiling: 6,
            }),
            resumed_at_ms: Some(1_797_306_313_100),
            link_depth: 2,
            ..minimal(ChainRunState::Failed {
                phase_index: Some(1),
                round: Some(2),
                exit_code: Some(-2),
                error: "exit code 2".into(),
            })
        }
    }

    fn roundtrip(run: &ChainRun) -> ChainRun {
        let text = encode_run(run).unwrap();
        decode_run(&text).unwrap_or_else(|e| panic!("{e}\n---\n{text}"))
    }

    #[test]
    fn every_state_variant_round_trips() {
        for state in [
            ChainRunState::Queued,
            ChainRunState::running(0),
            ChainRunState::running(7),
            ChainRunState::Running {
                phase_index: 1,
                round: 2,
                ceiling: 3,
            },
            ChainRunState::Running {
                phase_index: 1,
                round: 1,
                ceiling: 32,
            },
            ChainRunState::Reborn {
                phase_index: 1,
                round: 3,
                ceiling: 3,
                note: None,
            },
            ChainRunState::Reborn {
                phase_index: 0,
                round: 1,
                ceiling: 1,
                note: Some("exit code 75 \"again\"".into()),
            },
            ChainRunState::Succeeded,
            ChainRunState::Failed {
                phase_index: None,
                round: None,
                exit_code: None,
                error: String::new(),
            },
            ChainRunState::Failed {
                phase_index: Some(1),
                round: Some(4),
                exit_code: Some(i32::MIN),
                error: "x".into(),
            },
            ChainRunState::Cancelled,
        ] {
            let run = minimal(state);
            assert_eq!(roundtrip(&run), run);
        }
        let run = full();
        assert_eq!(roundtrip(&run), run);
    }

    #[test]
    fn output_is_typed_and_omits_absent_fields() {
        let text = encode_run(&full()).unwrap();
        for want in [
            "run (run-id)\"0001797306312671-1a2b3c4d\" chain=check slot=check version=1 detached=#true link-depth=2 {",
            "    repo-root (path)\"/r\"",
            "    (failed)state \"exit code 2\" phase=(phase-index)1 round=(round)2 exit=(exit-code)-2",
            "created=(epoch-ms)1797306312671",
            "phase-started=(epoch-ms)1797306312800",
            "resumed=(epoch-ms)1797306313100",
            "    worker (pid)51234",
            "    notify (wire-addr)\"agent@vantage-point/lane\"",
            "    lease until=(epoch-ms)1797308112671",
            "    resume phase=(phase-index)0 round=(round)4 ceiling=(round)6",
            "    link next:chain",
            "    link test",
            "    phase check label=Check max-rounds=(round)3 reborn-exit=(exit-code)75 on-done=exit on-failed=fix {",
            "        cmd mise run check",
            "        env RUST_LOG info",
        ] {
            assert!(text.contains(want), "{want:?} が無い:\n{text}");
        }
        let text = encode_run(&minimal(ChainRunState::Queued)).unwrap();
        assert!(text.contains("    (queued)state\n"), "{text}");
        for absent in [
            "detached", "worker", "launchd", "log-path", "notify", "lease", "started", "phase ",
            "resume", "link", "round",
        ] {
            assert!(!text.contains(absent), "{absent:?} は書かない:\n{text}");
        }
        // 1 周目・上限 1 の Running は旧形式と同じ形（round / ceiling を書かない）
        let text = encode_run(&minimal(ChainRunState::running(2))).unwrap();
        assert!(
            text.contains("    (running)state phase=(phase-index)2\n"),
            "{text}"
        );
        let text = encode_run(&minimal(ChainRunState::Reborn {
            phase_index: 1,
            round: 3,
            ceiling: 3,
            note: Some("again".into()),
        }))
        .unwrap();
        assert!(
            text.contains(
                "    (reborn)state again phase=(phase-index)1 round=(round)3 ceiling=(round)3\n"
            ),
            "{text}"
        );
    }

    #[test]
    fn spiral_fields_decode_with_back_compat_and_are_validated() {
        let base = "run (run-id)\"r1\" chain=c slot=s { repo-root \"/r\"; STATE; timestamps created=1; EXTRA }";
        let doc = |st: &str, extra: &str| base.replace("STATE", st).replace("EXTRA", extra);
        // 旧形式の (running)state（round / ceiling なし）は 1 周目・上限 1
        let old = decode_run(&doc("(running)state phase=(phase-index)1", "")).unwrap();
        assert_eq!(old.state, ChainRunState::running(1));
        assert!(old.links.is_empty() && old.resume_at.is_none());
        let r = decode_run(&doc(
            "(running)state phase=1 round=(round)2 ceiling=(round)3",
            "link a; link \"b:c\"; phase p max-rounds=3 { cmd x; }",
        ))
        .unwrap();
        assert_eq!(
            r.state,
            ChainRunState::Running {
                phase_index: 1,
                round: 2,
                ceiling: 3
            }
        );
        assert_eq!(r.links, vec!["a", "b:c"]);
        assert_eq!(r.phases[0].max_rounds, 3);
        for (st, extra, why) in [
            (
                "(reborn)state phase=1 round=3",
                "",
                "reborn に ceiling が無い",
            ),
            (
                "(reborn)state phase=1 ceiling=3",
                "",
                "reborn に round が無い",
            ),
            ("(running)state phase=1 round=0", "", "round が 0"),
            (
                "(running)state phase=1 round=(pid)2",
                "",
                "round の注釈違い",
            ),
            (
                "(queued)state",
                "resume phase=1 round=2;",
                "resume に ceiling が無い",
            ),
            ("(queued)state", "link;", "link に id が無い"),
            ("(queued)state", "(x)link a;", "link の注釈"),
            (
                "(queued)state",
                "phase p max-rounds=0 { cmd x; }",
                "max-rounds が 0",
            ),
            (
                "(queued)state",
                "phase p reborn-exit=(pid)75 { cmd x; }",
                "reborn-exit の注釈違い",
            ),
        ] {
            assert!(decode_run(&doc(st, extra)).is_err(), "{why}");
        }
    }

    #[test]
    fn hostile_strings_and_env_keys_round_trip() {
        let nasty = [
            "",
            " ",
            "a\nb\r\nc",
            "tab\there",
            "\"quoted\" \\back\\slash",
            "{braces}; (parens) [x] /slash // /* c */",
            "#true",
            "true",
            "null",
            "-1",
            "1.5e3",
            ".5",
            "=",
            "key=value",
            "r#\"raw\"#",
            "\u{0}\u{1}\u{7f}\u{feff}",
            "日本語 🎉 \u{2028}\u{2029}",
            "\\u{41}",
        ];
        let mut env = BTreeMap::new();
        for (i, k) in nasty.iter().enumerate() {
            env.insert((*k).to_string(), nasty[nasty.len() - 1 - i].to_string());
        }
        let mut run = full();
        run.label = nasty.join("|");
        run.chain_id = "app:swap:detached".into();
        run.slot = "a b".into();
        run.repo_root = PathBuf::from("/tmp/a b/\"q\"/日本");
        run.phases = vec![
            RunPhase {
                id: "\n".into(),
                label: String::new(),
                cmd: nasty.iter().map(|s| (*s).to_string()).collect(),
                env,
                max_rounds: 32,
                reborn_exit: Some(255),
                on_done: Some(nasty[4].to_string()),
                on_failed: Some(nasty[16].to_string()),
            },
            RunPhase {
                cmd: vec![String::new()],
                ..RunPhase::external("empty".into(), "Empty".into())
            },
        ];
        run.state = ChainRunState::Failed {
            phase_index: Some(usize::MAX >> 12),
            round: Some(u32::MAX),
            exit_code: None,
            error: nasty.join("\n"),
        };
        run.launchd_label = Some("a\"b".into());
        assert_eq!(roundtrip(&run), run);
    }

    #[test]
    fn annotations_are_optional_on_read_but_must_match_when_present() {
        let bare = r#"
            run "r1" chain="c" slot="s" {
                repo-root "/r"
                (running)state phase=0
                timestamps created=5 started=6
                worker 9
                notify "agent@vp"
                lease until=10
                phase "a" { cmd "true"; }
            }
        "#;
        let run = decode_run(bare).unwrap();
        assert_eq!(run.state, ChainRunState::running(0));
        assert_eq!(run.label, "c", "label が無ければ chain id");
        assert_eq!(run.version, RUN_FORMAT_VERSION);
        assert_eq!(run.worker_pid, Some(9));
        assert_eq!(run.lease_until_ms, Some(10));
        assert_eq!(run.phases[0].label, "a");

        let base =
            "run (run-id)\"r1\" chain=c slot=s { repo-root \"/r\"; STATE; timestamps created=TS; }";
        let ok = |st: &str, ts: &str| decode_run(&base.replace("STATE", st).replace("TS", ts));
        assert!(ok("(queued)state", "(epoch-ms)1").is_ok());
        for (st, ts, why) in [
            ("(paused)state", "1", "未知の状態"),
            ("state", "1", "状態の注釈が無い"),
            ("(running)state", "1", "running に phase が無い"),
            ("(running)state phase=(pid)1", "1", "phase の注釈違い"),
            ("(running)state phase=-1", "1", "負の phase"),
            ("(running)state phase=\"0\"", "1", "phase が文字列"),
            ("(failed)state", "1", "failed にエラー文が無い"),
            (
                "(failed)state \"e\" exit=(exit-code)9999999999",
                "1",
                "exit が i32 の範囲外",
            ),
            ("(queued)state", "(path)1", "created の注釈違い"),
            ("(queued)state", "-1", "負の時刻"),
            ("(queued)(state", "1", "KDL として壊れている"),
        ] {
            assert!(ok(st, ts).is_err(), "{why}: {st} / {ts}");
        }
        for broken in [
            "",
            "nope 1",
            "run (path)\"r1\" chain=c slot=s { repo-root \"/r\"; (queued)state; timestamps created=1; }",
            "run \"r1\" chain=c slot=s { repo-root (pid)\"/r\"; (queued)state; timestamps created=1; }",
            "run \"r1\" chain=c slot=s { (x)label \"l\"; repo-root \"/r\"; (queued)state; timestamps created=1; }",
            "run \"r1\" chain=c { repo-root \"/r\"; (queued)state; timestamps created=1; }",
            "run \"r1\" chain=c slot=s { (queued)state; timestamps created=1; }",
            "run \"r1\" chain=c slot=s { repo-root \"/r\"; (queued)state; }",
            "run \"r1\" chain=c slot=s detached=1 { repo-root \"/r\"; (queued)state; timestamps created=1; }",
            "run \"r1\" chain=c slot=s { repo-root \"/r\"; (queued)state; timestamps created=1; phase \"a\" { env \"K\"; } }",
            "run \"r1\" chain=c slot=s { repo-root \"/r\"; (queued)state; timestamps created=1; phase \"a\" { cmd x=1; } }",
        ] {
            assert!(decode_run(broken).is_err(), "壊れている: {broken}");
        }
    }

    #[test]
    fn unknown_nodes_are_ignored_for_forward_compat() {
        let text = encode_run(&full()).unwrap().replacen(
            "    label",
            "    future-thing 1 2 3\n    label",
            1,
        );
        assert_eq!(decode_run(&text).unwrap(), full());
        // 型注釈付きの知らないノードも、run の直下でも phase の中でも同じく読み飛ばす
        let text = encode_run(&full())
            .unwrap()
            .replacen("    label", "    (x)future-thing 1\n    label", 1)
            .replacen("        cmd", "        (x)future-child 1\n        cmd", 1);
        assert_eq!(decode_run(&text).unwrap(), full());
        // 知っているノードの型注釈は検める
        let text = encode_run(&full())
            .unwrap()
            .replacen("        cmd", "        (x)cmd", 1);
        assert!(decode_run(&text).is_err());
    }

    // Memory: mem_1Ci65ZtwKKtDytdGo1Vpnv
    #[test]
    fn trace_round_trips_and_legacy_kdl_without_trace_stays_compatible() {
        use crate::run::{TraceOutcome, TraceStep};
        let mut r = minimal(ChainRunState::Running {
            phase_index: 0,
            round: 1,
            ceiling: 3,
        });
        // 空の trace は書かず、旧形式の KDL は空の trace として読む
        let empty_kdl = encode_run(&r).unwrap();
        assert!(!empty_kdl.contains("trace"), "{empty_kdl}");
        assert!(decode_run(&empty_kdl).unwrap().trace.is_empty());

        r.trace = vec![
            TraceStep {
                phase_index: 0,
                round: 1,
                outcome: TraceOutcome::Reborn,
            },
            TraceStep {
                phase_index: 0,
                round: 2,
                outcome: TraceOutcome::Failed,
            },
            TraceStep {
                phase_index: 2,
                round: 1,
                outcome: TraceOutcome::Done,
            },
            TraceStep {
                phase_index: 0,
                round: 1,
                outcome: TraceOutcome::Entered,
            },
        ];
        let encoded = encode_run(&r).unwrap();
        assert!(encoded.contains("trace {"), "{encoded}");
        let decoded = decode_run(&encoded).unwrap();
        assert_eq!(decoded.trace, r.trace);

        // trace 直下の知らないノードは読み飛ばす
        let with_unknown = encoded.replacen(
            "    trace {\n",
            "    trace {\n        (future)hint 123\n",
            1,
        );
        assert_eq!(decode_run(&with_unknown).unwrap().trace, r.trace);

        // 壊れた step はエラー
        for bad in [
            "trace { step phase=0; }",
            "trace { (unknown)step phase=0; }",
            "trace { (done)step; }",
            "trace { (done)step phase=0 round=0; }",
            "trace { (done)step phase=(pid)0; }",
        ] {
            let kdl = format!(
                "run \"r1\" chain=c slot=s {{ repo-root \"/r\"; (queued)state; timestamps created=1; {bad} }}"
            );
            assert!(decode_run(&kdl).is_err(), "{bad}");
        }
    }
}
