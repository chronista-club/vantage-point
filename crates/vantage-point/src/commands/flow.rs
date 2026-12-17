use anyhow::{Context, Result, anyhow};
use clap::Subcommand;
use std::io::Read;

use crate::commands::process_client::{
    daemon_repo_request, daemon_repo_request_with_timeout, resolve_repo_path_from_target,
};

#[derive(Subcommand, Debug)]
pub enum FlowCommands {
    /// Sub 新規作成 + 初手 wire_send + tmux nudge を atomic に実行
    ///
    /// 失敗時は sub を rollback。 既存 3 step (`vp lane new` + `vp wire send` + `tmux send-keys`)
    /// を 1 call に圧縮。
    Handoff {
        /// Sub name (= slug、 例: 'feat-api')
        name: String,
        /// Task spec の入力元: ファイルパス、 もしくは '-' で stdin
        #[arg(long, short)]
        task_spec: String,
        /// Lane clone する branch (省略時は repo 側で `wip/<name>` を導出、branch-step)
        #[arg(long, short)]
        branch: Option<String>,
        /// Lane Agent: claude (default) / codex / grok / opencode / agy / muse / shell
        #[arg(long, short)]
        agent: Option<String>,
        /// worktree の分岐元 ref（未 push の local branch も可）。省略時は
        /// sub-files.kdl の base-ref → origin/HEAD → main
        #[arg(long)]
        base: Option<String>,
        /// worker の model（Muse の model ID または Claude alias。例: 'opus' / 'sonnet' / 'haiku'）。task 難度に
        /// 合わせて指定。省略時は config の default-lane-model（既定 Opus）
        #[arg(long)]
        model: Option<String>,
        /// 実行モード: 'hitl' (default、 nudge 後応答期待) / 'auto' (nudge 後放置)
        #[arg(long, default_value = "hitl")]
        mode: String,
        /// tmux send-keys nudge を発火しない (= 完全 async)
        #[arg(long)]
        no_nudge: bool,
    },
    /// 実物の diff から出荷時の段とレビュー・PR・merge 手順を表示（daemon 不要）
    Classify {
        #[arg(long)]
        path: Option<std::path::PathBuf>,
        #[arg(long, default_value = "text", value_parser = ["json", "text"])]
        format: String,
    },
    /// 現 repo の parallel work 集約 view (= 各 sub の git status + 未読 wire 数)
    Progress {
        /// 出力フォーマット: 'json' (default) / 'table'
        #[arg(long, default_value = "json")]
        format: String,
    },
}

pub async fn run(cmd: FlowCommands) -> Result<()> {
    match cmd {
        FlowCommands::Handoff {
            name,
            task_spec,
            branch,
            agent,
            base,
            model,
            mode,
            no_nudge,
        } => {
            handoff(
                &name, &task_spec, branch, agent, base, model, &mode, !no_nudge,
            )
            .await
        }
        FlowCommands::Progress { format } => progress(&format).await,
        FlowCommands::Classify { path, format } => {
            let path = path.map(Ok).unwrap_or_else(std::env::current_dir)?;
            let classification = tokio::task::spawn_blocking(move || {
                crate::lane::commands::classify_worktree(&path)
            })
            .await
            .context("classify task join")?
            .map_err(anyhow::Error::msg)?;
            if format == "json" {
                println!("{}", serde_json::to_string_pretty(&classification)?);
            } else {
                print!("{}", render_classification(classification.as_ref()));
            }
            Ok(())
        }
    }
}

// 同期解決は内部で runtime を作るため、async context からは spawn_blocking に逃がす。
async fn resolve_repo() -> Result<(String, crate::config::Config)> {
    tokio::task::spawn_blocking(|| {
        let config = crate::config::Config::load().unwrap_or_default();
        let path = resolve_repo_path_from_target(None, &config)?;
        Ok::<_, anyhow::Error>((path, config))
    })
    .await
    .context("resolve_repo task join")?
}

fn read_task_spec(arg: &str) -> Result<String> {
    if arg == "-" {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .context("task_spec を stdin から読み込み失敗")?;
        Ok(buf)
    } else {
        std::fs::read_to_string(arg)
            .with_context(|| format!("task_spec ファイル読み込み失敗: {}", arg))
    }
}

#[allow(clippy::too_many_arguments)]
async fn handoff(
    name: &str,
    task_spec_arg: &str,
    branch: Option<String>,
    agent: Option<String>,
    base: Option<String>,
    model: Option<String>,
    mode: &str,
    nudge: bool,
) -> Result<()> {
    if name.trim().is_empty() {
        anyhow::bail!("name は必須です");
    }
    if mode != "hitl" && mode != "auto" {
        anyhow::bail!("mode は 'hitl' or 'auto' のみ (got: {})", mode);
    }
    let task_spec = read_task_spec(task_spec_arg)?;
    if task_spec.trim().is_empty() {
        anyhow::bail!("task_spec が空です");
    }

    let (repo_path, _config) = resolve_repo().await?;

    let mut create_body = serde_json::json!({
        "kind": "sub",
        "name": name,
    });
    if let Some(ref b) = branch.as_ref().filter(|s| !s.trim().is_empty()) {
        create_body["branch"] = serde_json::Value::String(b.to_string());
    }
    if let Some(ref s) = agent.as_ref().filter(|s| !s.trim().is_empty()) {
        create_body["agent"] = serde_json::Value::String(s.to_string());
    }
    if let Some(ref b) = base.as_ref().filter(|s| !s.trim().is_empty()) {
        create_body["base"] = serde_json::Value::String(b.to_string());
    }
    if let Some(ref m) = model.as_ref().filter(|s| !s.trim().is_empty()) {
        create_body["model"] = serde_json::Value::String(m.to_string());
    }
    // lane 作成の途中で timeout → rollback が走ると、遅れて完了した clone が orphan になる。
    let lane_info = daemon_repo_request_with_timeout(
        crate::cli::daemon_port(),
        &repo_path,
        "lane_create",
        create_body,
        std::time::Duration::from_secs(60),
    )
    .await
    .context("Sub 作成失敗 (lane_create)")?;
    let repo_name = lane_info
        .pointer("/address/repo")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("lane_create response に address.repo がありません"))?
        .to_string();
    let sub_name = lane_info
        .pointer("/address/name")
        .and_then(|v| v.as_str())
        .unwrap_or(name)
        .to_string();
    let cwd = lane_info
        .get("cwd")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let derived_branch = lane_info
        .pointer("/address/branch")
        .or_else(|| lane_info.get("branch"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let sub_address = format!("agent@{}/{}", repo_name, sub_name);
    let lane_address =
        crate::repo::lane::LaneAddress::new(repo_name.as_str(), sub_name.as_str()).canonical();

    let from = format!("agent@{}", repo_name);
    let send_payload = serde_json::json!({
        "from": from,
        "to": [sub_address.clone()],
        "body": {
            "kind": "task",
            "task_spec": task_spec,
            "mode": mode,
        },
        "reply_to": serde_json::Value::Null,
    });
    let send_json = match crate::repo::daemon_wire::call("/api/wire/send", send_payload).await {
        Ok(j) => j,
        Err(e) => {
            rollback_sub(&repo_path, &repo_name, &sub_name).await;
            anyhow::bail!("wire_send 失敗 (sub rollback 済): {}", e);
        }
    };
    let wire_msg_id = send_json
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    // sub-lane を英語 slug のまま放置しない — task_spec から日本語タイトルを種まき（裏で SLM が育てる）。
    let title_seed = seed_lane_title(&repo_path, &lane_address, &task_spec).await;

    let nudge_status = if nudge {
        try_nudge(&repo_path, &lane_address).await
    } else {
        "off".to_string()
    };

    let result = serde_json::json!({
        "sub_address": sub_address,
        "lane_address": lane_address,
        "wire_msg_id": wire_msg_id,
        "sub_dir": cwd,
        "branch": derived_branch,
        "mode": mode,
        "nudge": nudge_status,
        "title_seed": title_seed,
    });
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

/// handoff 直後の種まき（best-effort）。種タイトルを付けられたらその名前、無ければ状態の説明を返す。
async fn seed_lane_title(repo_path: &str, lane_address: &str, task_spec: &str) -> String {
    match daemon_repo_request(
        crate::cli::daemon_port(),
        repo_path,
        "session_auto_title",
        serde_json::json!({ "lane": lane_address, "seed": task_spec }),
    )
    .await
    {
        Ok(v) => seed_status_text(&v),
        Err(e) => format!("種まき失敗 (best-effort): {e}"),
    }
}

/// `session_auto_title` の seed 応答を 1 行にする（calculation）。
pub(crate) fn seed_status_text(v: &serde_json::Value) -> String {
    if v.get("seeded").and_then(serde_json::Value::as_bool) == Some(false)
        && v.get("reason").and_then(serde_json::Value::as_str) == Some("session-naming disabled")
    {
        return "スキップ (session-naming OFF)".to_string();
    }
    match (
        v.get("seeded").and_then(serde_json::Value::as_bool),
        v.get("seed_title").and_then(serde_json::Value::as_str),
    ) {
        (Some(true), Some(t)) => t.to_string(),
        _ => "SLM で命名中".to_string(),
    }
}

async fn try_nudge(repo_path: &str, lane_address: &str) -> String {
    let nudge_text = "root から task が届いています。 mcp__vantage-point__wire_recv で確認、 内容に従って着手してください。 質問は wire_send + reply_to で thread 返信。\n";
    match daemon_repo_request(
        crate::cli::daemon_port(),
        repo_path,
        "lane_nudge",
        serde_json::json!({ "lane": lane_address, "text": nudge_text }),
    )
    .await
    {
        Ok(_) => "sent".to_string(),
        Err(e) => format!("nudge 失敗 (best-effort): {}", e),
    }
}

async fn rollback_sub(repo_path: &str, repo_name: &str, sub_name: &str) {
    let address = crate::repo::lane::LaneAddress::new(repo_name, sub_name).canonical();
    match daemon_repo_request(
        crate::cli::daemon_port(),
        repo_path,
        "lane_delete",
        serde_json::json!({ "address": address, "cleanup": true }),
    )
    .await
    {
        Ok(_) => eprintln!("[flow handoff] rollback: sub {} 削除済", address),
        Err(e) if e.to_string().contains("Lane not found") => {
            eprintln!(
                "[flow handoff] rollback: sub {} は既に gone (no-op)",
                address
            );
        }
        Err(e) => {
            eprintln!(
                "[flow handoff] rollback 失敗: sub {} は残置されています ({})",
                address, e
            );
        }
    }
}

async fn progress(format: &str) -> Result<()> {
    if format != "json" && format != "table" {
        anyhow::bail!("format は 'json' or 'table' のみ (got: {})", format);
    }
    let (repo_path, config) = resolve_repo().await?;
    // repo 名は登録名を使う。basename で導くと rename 後の wire identity と食い違う。
    let repo = crate::resolve::repo_name_from_path(&repo_path, &config);

    let lanes_resp = daemon_repo_request(
        crate::cli::daemon_port(),
        &repo_path,
        "lanes_list",
        serde_json::json!({}),
    )
    .await
    .context("lanes_list 失敗")?;
    let lanes_in = lanes_resp
        .get("lanes")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let mut subs: Vec<serde_json::Value> = Vec::new();
    let mut lead_unread: u64 = 0;
    for lane in lanes_in {
        let kind = lane
            .get("kind")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let label = if kind == "root" {
            "root".to_string()
        } else {
            lane.get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("unnamed")
                .to_string()
        };
        let agent_addr = if kind == "root" {
            format!("agent@{}", repo)
        } else {
            format!("agent@{}/{}", repo, label)
        };

        let unread_total = match crate::repo::daemon_wire::call(
            "/api/wire/unread-count",
            serde_json::json!({ "agent": agent_addr }),
        )
        .await
        {
            Ok(j) => j.get("total").and_then(|v| v.as_u64()).unwrap_or(0),
            Err(_) => 0,
        };

        if kind == "root" {
            lead_unread = unread_total;
            continue;
        }

        let state = lane
            .get("state")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let cwd = lane.get("cwd").and_then(|v| v.as_str()).unwrap_or("");
        let sub_status = lane
            .get("sub_status")
            .cloned()
            .unwrap_or(serde_json::Value::Null);

        let latest_view = match crate::repo::daemon_wire::call(
            "/api/wire/latest-msg",
            serde_json::json!({ "agent": agent_addr }),
        )
        .await
        {
            Ok(j) => j
                .get("message")
                .and_then(crate::flow::LatestMsgView::from_json),
            Err(_) => None,
        };
        let sub_status_view = crate::flow::SubStatusView::from_json(&sub_status);
        let needs_user_view = match crate::repo::daemon_wire::call(
            "/api/wire/needs-user-pending",
            serde_json::json!({ "agent": agent_addr }),
        )
        .await
        {
            Ok(j) => j
                .get("message")
                .and_then(crate::flow::LatestMsgView::from_json),
            Err(_) => None,
        };
        let fsm = crate::flow::derive_flow_state(
            latest_view.as_ref(),
            sub_status_view,
            &agent_addr,
            needs_user_view.as_ref(),
        );

        subs.push(serde_json::json!({
            "name": label,
            "address": agent_addr,
            "state": state,
            "cwd": cwd,
            "sub_status": sub_status,
            "unread_wire_count": unread_total,
            "flow_state": fsm.state,
            "control_surrender": fsm.control_surrender,
            "state_reason": fsm.state_reason,
            "last_state_transition_at": fsm.last_state_transition_at,
        }));
    }

    let result = serde_json::json!({
        "repo": repo,
        "root": {
            "address": format!("agent@{}", repo),
            "unread_wire_count": lead_unread,
        },
        "subs": subs,
    });

    if format == "json" {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        print_table(&result);
    }
    Ok(())
}

fn print_table(view: &serde_json::Value) {
    print!("{}", render_table(view));
}

fn render_table(view: &serde_json::Value) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let repo = view.get("repo").and_then(|v| v.as_str()).unwrap_or("?");
    let lead_unread = view
        .pointer("/root/unread_wire_count")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    writeln!(out, "Repo: {}", repo).unwrap();
    writeln!(out, "  lead unread wire: {}", lead_unread).unwrap();
    let mut subs = view
        .get("subs")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if subs.is_empty() {
        writeln!(out, "  (no subs)").unwrap();
        return out;
    }
    subs.sort_by_key(|w| w.get("flow_state").and_then(|v| v.as_str()) != Some("awaiting_user"));
    let needs_you = subs
        .iter()
        .filter(|w| w.get("flow_state").and_then(|v| v.as_str()) == Some("awaiting_user"))
        .count();
    if needs_you > 0 {
        writeln!(
            out,
            "  🙋 needs-you: {} sub(s) がユーザの回答待ち",
            needs_you
        )
        .unwrap();
    }
    writeln!(out).unwrap();
    writeln!(
        out,
        "{:<24} {:<10} {:<18} {:<4} {:>7} {:>7} {:>7} {:>7} BRANCH",
        "SUB", "STATE", "MODE", "TIER", "AHEAD", "BEHIND", "DIRTY", "UNREAD"
    )
    .unwrap();
    for w in subs {
        let name = w.get("name").and_then(|v| v.as_str()).unwrap_or("?");
        let state = w.get("state").and_then(|v| v.as_str()).unwrap_or("?");
        let unread = w
            .get("unread_wire_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let ahead = w
            .pointer("/sub_status/ahead")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let behind = w
            .pointer("/sub_status/behind")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let dirty = w
            .pointer("/sub_status/dirty_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let tier = w
            .pointer("/sub_status/diff_tier")
            .and_then(|v| v.as_str())
            .unwrap_or("-");
        let branch = w
            .pointer("/sub_status/branch")
            .and_then(|v| v.as_str())
            .unwrap_or("-");
        let mode_label = w
            .get("flow_state")
            .cloned()
            .and_then(|v| serde_json::from_value::<crate::flow::FlowState>(v).ok())
            .map(|s| s.label())
            .unwrap_or("-");
        writeln!(
            out,
            "{:<24} {:<10} {:<18} {:<4} {:>7} {:>7} {:>7} {:>7} {}",
            name, state, mode_label, tier, ahead, behind, dirty, unread, branch
        )
        .unwrap();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn seed_status_text_prefers_seeded_title() {
        assert_eq!(
            super::seed_status_text(&serde_json::json!({"seeded": true, "seed_title": "常駐推論"})),
            "常駐推論"
        );
        assert_eq!(
            super::seed_status_text(&serde_json::json!({"seeded": false, "seed_title": null})),
            "SLM で命名中"
        );
        assert_eq!(
            super::seed_status_text(&serde_json::json!({
                "seeded": false,
                "seed_title": null,
                "reason": "session-naming disabled"
            })),
            "スキップ (session-naming OFF)"
        );
    }

    #[test]
    fn read_task_spec_from_file_returns_contents() {
        let dir = std::env::temp_dir().join(format!("flow-tspec-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("spec.md");
        let mut f = std::fs::File::create(&path).unwrap();
        writeln!(f, "# hello\nbody").unwrap();
        let got = read_task_spec(path.to_str().unwrap()).unwrap();
        assert!(got.contains("# hello"));
        assert!(got.contains("body"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_task_spec_from_missing_file_errors() {
        let err = read_task_spec("/no/such/path/xyz").unwrap_err();
        assert!(err.to_string().contains("task_spec ファイル読み込み失敗"));
    }

    #[test]
    fn print_table_smoke() {
        let v = serde_json::json!({
            "repo": "demo",
            "root": { "address": "agent@demo", "unread_wire_count": 0 },
            "subs": [{
                "name": "feat-a",
                "address": "agent@demo/feat-a",
                "state": "Running",
                "cwd": "/tmp/sub",
                "sub_status": {
                    "branch": "mako/feat-a",
                    "ahead": 1,
                    "behind": 0,
                    "dirty_count": 2,
                    "has_upstream": true,
                    "last_commit": "abc init",
                    "is_merged": false,
                },
                "unread_wire_count": 3,
                "flow_state": "hitl_pending",
                "control_surrender": false,
                "state_reason": "sub posted question, awaiting root reply",
                "last_state_transition_at": 1_000_000_000_000_i64,
            }, {
                "name": "feat-b",
                "address": "agent@demo/feat-b",
                "state": "Running",
                "cwd": "/tmp/sub-b",
                "sub_status": null,
                "unread_wire_count": 0,
                "flow_state": "awaiting_user",
                "control_surrender": false,
                "state_reason": "sub posted needs_user, awaiting the user's answer (unacked)",
                "last_state_transition_at": 1_000_000_000_001_i64,
            }]
        });
        print_table(&v);
    }
}

#[cfg(test)]
mod diff_cli_tests {
    use super::*;
    use clap::Parser;
    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        command: FlowCommands,
    }
    #[test]
    fn classify_cli_accepts_default_and_explicit_path() {
        assert!(Cli::try_parse_from(["flow", "classify"]).is_ok());
        assert!(
            Cli::try_parse_from(["flow", "classify", "--path", "/tmp", "--format", "json"]).is_ok()
        );
        assert!(Cli::try_parse_from(["flow", "classify", "--format", "yaml"]).is_err());
    }
}

#[cfg(test)]
mod diff_output_tests {
    use super::*;
    #[test]
    fn table_includes_tier_and_preserves_needs_user_order() {
        let view = serde_json::json!({"repo":"demo", "subs":[
            {"name":"normal", "sub_status":{"diff_tier":"B"}},
            {"name":"waiting", "flow_state":"awaiting_user", "sub_status":{"diff_tier":"C"}},
            {"name":"old", "sub_status":{}}
        ]});
        let text = render_table(&view);
        assert!(text.contains("TIER"));
        assert!(text.find("waiting").unwrap() < text.find("normal").unwrap());
        for (name, tier) in [("normal", "B"), ("waiting", "C"), ("old", "-")] {
            let line = text.lines().find(|l| l.starts_with(name)).unwrap();
            assert!(line.split_whitespace().any(|word| word == tier), "{line}");
        }
    }
    #[test]
    fn classification_text_explains_review_convergence() {
        for (lines, terms) in [
            (
                120,
                vec!["COMMIT READY", "指摘 0", "再レビュー", "3〜4", "lead"],
            ),
            (301, vec!["santa", "両方 PASS", "再レビュー"]),
        ] {
            let c = crate::flow::classify_diff(&[crate::flow::DiffFileStat {
                path: "src/a.rs".into(),
                insertions: lines,
                deletions: 0,
                binary: false,
            }])
            .unwrap();
            let text = render_classification(Some(&c));
            for term in terms {
                assert!(text.contains(term), "missing {term}: {text}");
            }
        }
    }

    #[test]
    fn classification_text_explains_c_gate_and_empty_diff() {
        let c = crate::flow::classify_diff(&[crate::flow::DiffFileStat {
            path: "AGENTS.md".into(),
            insertions: 1,
            deletions: 0,
            binary: false,
        }])
        .unwrap();
        let text = render_classification(Some(&c));
        for term in ["C", "AGENTS.md", "santa", "draft", "needs_user"] {
            assert!(text.contains(term), "{term}");
        }
        assert!(render_classification(None).contains("変更なし"));
    }
}

fn render_classification(c: Option<&crate::flow::DiffClassification>) -> String {
    let Some(c) = c else {
        return "変更なし (tier: -)\n".into();
    };
    let mut text = format!(
        "Tier: {:?}\nReview: {}\nPR: {}\nMerge: {}\nFiles: {} (+{} / -{})\n",
        c.tier,
        c.review_required,
        c.pr_mode,
        c.merge_authority,
        c.changed_files,
        c.insertions,
        c.deletions
    );
    for reason in &c.reasons {
        text.push_str(&format!("- {reason}\n"));
    }
    match c.tier {
        crate::flow::DiffTier::A => {}
        crate::flow::DiffTier::B => text.push_str("moody-blues: 指摘 0（COMMIT READY）まで修正と再レビューを繰り返す。3〜4 巡で収束しなければ lead に相談してください。\n"),
        crate::flow::DiffTier::C => text.push_str("santa: moody-blues × sticky-fingers が両方 PASS するまで修正と再レビューを繰り返してください。\n"),
    }
    text.push_str("Ready wire に tier と tier_reasons を添えて lead へ報告してください。\n");
    if c.tier == crate::flow::DiffTier::C {
        text.push_str("Lead レビュー後、needs_user で mako に merge 可否を確認してください。\n");
    }
    text
}
