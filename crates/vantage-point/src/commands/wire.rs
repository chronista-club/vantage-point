use anyhow::Result;
use clap::Subcommand;
use std::time::Duration;

#[derive(Subcommand, Debug)]
pub enum WireCommands {
    /// Daemon wire channel を long-poll で watch、 受信 message を 1 行 JSON で stdout に出す
    ///
    /// Claude Code Monitor の subscription source として使う想定。 SIGTERM / Ctrl-C で graceful exit。
    Watch {
        /// 受信先 wire address (例: `agent@vantage-point`)。 必須。
        #[arg(short, long)]
        agent: String,
        /// 各 long-poll の timeout 秒数 (server 側 max 30、 default 25)
        #[arg(short, long, default_value_t = 25)]
        timeout: u64,
    },
    /// Daemon wire channel から 1-shot で受信 (= mcp__wire_recv の CLI pair)。
    ///
    /// `watch` と異なり loop しない: long-poll を 1 回だけ実行し、 受信した message 一式を
    /// 1 行 JSON ({"messages":[...], "count":N}) で stdout に出して即 exit。
    /// 既読 cursor が進む点は MCP wire_recv と同じ (= 同 message が再配信されない)。
    /// script / one-off check 用。 continuous な subscription は `watch` を使う。
    Recv {
        /// 受信先 wire address (例: `agent@vantage-point`)。 必須。
        #[arg(short, long)]
        agent: String,
        /// long-poll の timeout 秒数 (server 側 max 30、 default 5、 mcp__wire_recv と同 default)
        #[arg(short, long, default_value_t = 5)]
        timeout: u64,
    },
    /// Daemon wire channel に message を送信 (ad-hoc test 用)
    Send {
        /// 宛先 wire address (例: `agent@vantage-point`)。 Daemon 直結のため qualified 前提。
        /// `--node` 指定時は **宛先 node 内部の logical address**（例: `agent@nostos/main`）。
        #[arg(short, long)]
        to: String,
        /// 送信 body (string)
        #[arg(short, long)]
        body: String,
        /// 送信元（省略時は現在の lane / World、解決不能時のみ vp-cli）
        #[arg(short, long)]
        from: Option<String>,
        /// reply 先 message id (指定時は新規 thread の root ではなく reply として送信)
        #[arg(short, long)]
        reply_to: Option<String>,
        /// delivery policy selector (command|event|state|data|log)。省略時は MCP `wire_send` と同じく `"command"`。
        /// command は受信者が ack するまで delivery loop の再掲示対象 (R2-b)
        #[arg(long)]
        category: Option<String>,
        /// 宛先 **remote daemon** の handle（federation 送信、flow ③）。指定すると daemon が
        /// hub relay 経由で遠方 node へ送る。`--to` はその node 内部の logical address になる。
        /// 未指定でも host 修飾宛先は自動で federation 送信する。
        #[arg(long)]
        node: Option<String>,
    },
    /// 遠方 node の lane 一覧を問い合わせる (federation discovery、 在庫確認、 flow step 2)
    ///
    /// 宛先を知らないとき、 relay 上の request-response で相手 node の lane を列挙する。
    /// 例: `vp wire discover --node taro-box`
    Discover {
        /// 問い合わせる remote node の handle
        #[arg(long)]
        node: String,
    },
    /// 未読の在庫確認 (= mcp__wire_inbox の CLI pair、 read-only で cursor 不触り)
    ///
    /// `recv` と異なり cursor を進めない: 「読まずに在庫だけ確認」する。
    /// `{status, total, by_thread: {root_id: count}}` を pretty JSON で stdout に出す。
    Inbox {
        /// 確認する wire address (例: `agent@vantage-point`)。 必須。
        #[arg(short, long)]
        agent: String,
    },
    /// thread 系譜の取得 (= mcp__wire_thread の CLI pair、 read-only で cursor 不触り)
    ///
    /// 指定 message から prev を root まで辿った系譜 (root-first・chronological) を返す。
    /// 途中参加 thread の backlog 確認用。
    Thread {
        /// 系譜を辿る起点 message id (recv / inbox で得た id)
        #[arg(short, long)]
        message_id: String,
    },
    /// message の ack (R2-a、 command category の受領確認。 = mcp__wire_ack の CLI pair)
    ///
    /// cursor とは独立の ack 台帳に記録する。 command の処理を終えたら ack すること
    /// (未 ack の command は delivery loop (R2-b) の再掲示対象になる)。
    Ack {
        /// ack する message id
        #[arg(short, long)]
        message_id: String,
        /// ack する agent address (例: `agent@vantage-point`)。 必須。
        #[arg(short, long)]
        agent: String,
    },
    /// claude hook 実体 (R2-c、 チャネル B): stdin の hook JSON を読み、 未読 wire が
    /// あれば additionalContext を stdout に出す。 conversation spawn が --settings で注入する
    /// (決定 D2)。 あらゆる失敗は silent 成功 (fail-open、 会話を邪魔しない)。
    /// 注意: CC hook 専用 — stdin を pipe で繋いで使う (TTY 直接実行は即 return する)。
    HookCheck,
    /// 観測（Canvas Pane 可視化、doc 28 §7/§2）: daemon 中央 store の全委譲を「会話 thread」
    /// markdown にして stdout に出す read-only コマンド。`mcp__vantage-point__show` に流して
    /// Canvas Pane に表示する静的観測 surface（介入でなく観測でフロー全体を追う）。
    DelegThread,
    /// shell-level supervisor: vp wire watch を loop で再起動。 inner watch が exit しても
    /// auto-restart で監視を継続する (lifecycle resilience)。 Monitor の前段に置いて、
    /// SessionStart hook 等から自動 arm する想定。
    WatchSupervised {
        /// 受信先 wire address (例: `agent@vantage-point`)。 必須。
        #[arg(short, long)]
        agent: String,
        /// 各 long-poll の timeout 秒数
        #[arg(short, long, default_value_t = 25)]
        timeout: u64,
        /// inner watch exit 後の re-spawn 待機秒数
        #[arg(long, default_value_t = 2)]
        restart_delay: u64,
    },
}

pub async fn run(cmd: WireCommands) -> Result<()> {
    match cmd {
        WireCommands::Watch { agent, timeout } => watch(&agent, timeout).await,
        WireCommands::Recv { agent, timeout } => recv(&agent, timeout).await,
        WireCommands::Send {
            to,
            body,
            from,
            reply_to,
            category,
            node,
        } => {
            send(
                &to,
                &body,
                from.as_deref(),
                reply_to.as_deref(),
                category.as_deref(),
                node.as_deref(),
            )
            .await
        }
        WireCommands::Discover { node } => discover_lanes(&node).await,
        WireCommands::Inbox { agent } => inbox(&agent).await,
        WireCommands::Thread { message_id } => thread(&message_id).await,
        WireCommands::Ack { message_id, agent } => ack(&message_id, &agent).await,
        WireCommands::HookCheck => hook_check().await,
        WireCommands::DelegThread => deleg_thread().await,
        WireCommands::WatchSupervised {
            agent,
            timeout,
            restart_delay,
        } => watch_supervised(&agent, timeout, restart_delay).await,
    }
}

async fn call_daemon(path: &str, payload: serde_json::Value) -> Result<serde_json::Value> {
    crate::repo::daemon_wire::call(path, payload)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
}

async fn watch_supervised(agent: &str, timeout_secs: u64, restart_delay_secs: u64) -> Result<()> {
    let mut iteration = 0u64;
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);

    loop {
        iteration += 1;
        eprintln!(
            "[vp wire watch-supervised] iteration={} starting watch (agent={}, timeout={}s)",
            iteration, agent, timeout_secs
        );

        let watch_fut = watch(agent, timeout_secs);
        tokio::pin!(watch_fut);

        tokio::select! {
            _ = &mut ctrl_c => {
                eprintln!("[vp wire watch-supervised] ctrl-c received, exiting (no restart)");
                return Ok(());
            }
            result = &mut watch_fut => {
                match result {
                    Ok(()) => {
                        eprintln!("[vp wire watch-supervised] inner watch exited cleanly, stopping supervisor");
                        return Ok(());
                    }
                    Err(e) => {
                        eprintln!(
                            "[vp wire watch-supervised] inner watch failed: {} (restart in {}s)",
                            e, restart_delay_secs
                        );
                    }
                }
            }
        }

        let sleep = tokio::time::sleep(Duration::from_secs(restart_delay_secs));
        tokio::pin!(sleep);
        tokio::select! {
            _ = &mut ctrl_c => {
                eprintln!("[vp wire watch-supervised] ctrl-c during restart wait, exiting");
                return Ok(());
            }
            _ = &mut sleep => {}
        }
    }
}

async fn watch(agent: &str, timeout_secs: u64) -> Result<()> {
    eprintln!(
        "[vp wire watch] subscribed to Daemon wire channel (agent={}, timeout={}s)",
        agent, timeout_secs
    );

    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);

    let mut consecutive_errors = 0u32;

    loop {
        tokio::select! {
            _ = &mut ctrl_c => {
                eprintln!("[vp wire watch] ctrl-c received, exiting");
                return Ok(());
            }
            result = poll_recv(agent, timeout_secs) => {
                match result {
                    Ok(messages) => {
                        for msg_json in &messages {
                            let line = serde_json::to_string(msg_json)
                                .unwrap_or_else(|_| "{\"error\":\"json serialize\"}".into());
                            println!("{}", line);
                        }
                        if !messages.is_empty() {
                            use std::io::Write;
                            let _ = std::io::stdout().flush();
                        }
                        consecutive_errors = 0;
                    }
                    Err(e) => {
                        consecutive_errors += 1;
                        eprintln!(
                            "[vp wire watch] recv error ({}/3): {}",
                            consecutive_errors, e
                        );
                        if consecutive_errors >= 3 {
                            eprintln!("[vp wire watch] 3 consecutive errors, sleeping 5s before retry");
                            tokio::time::sleep(Duration::from_secs(5)).await;
                            consecutive_errors = 0;
                        } else {
                            tokio::time::sleep(Duration::from_millis(500)).await;
                        }
                    }
                }
            }
        }
    }
}

async fn recv(agent: &str, timeout_secs: u64) -> Result<()> {
    let clamped_timeout = timeout_secs.min(30);
    let messages = poll_recv(agent, clamped_timeout).await?;
    let count = messages.len();
    let payload = serde_json::json!({
        "messages": messages,
        "count": count,
    });
    println!(
        "{}",
        serde_json::to_string(&payload).unwrap_or_else(|_| "{\"messages\":[],\"count\":0}".into())
    );
    Ok(())
}

async fn poll_recv(agent: &str, timeout_secs: u64) -> Result<Vec<serde_json::Value>> {
    let resp = call_daemon(
        "/api/wire/recv",
        serde_json::json!({ "agent": agent, "timeout": timeout_secs }),
    )
    .await?;
    let messages = resp
        .get("messages")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    Ok(messages)
}

async fn post_and_print(path: &str, payload: serde_json::Value) -> Result<()> {
    let resp = call_daemon(path, payload).await?;
    println!("{}", serde_json::to_string_pretty(&resp)?);
    Ok(())
}

async fn inbox(agent: &str) -> Result<()> {
    post_and_print(
        "/api/wire/unread-count",
        serde_json::json!({ "agent": agent }),
    )
    .await
}

async fn thread(message_id: &str) -> Result<()> {
    post_and_print(
        "/api/wire/thread",
        serde_json::json!({ "message_id": message_id }),
    )
    .await
}

pub(crate) fn wire_address_from_env(repo: Option<&str>, lane: Option<&str>) -> Option<String> {
    let repo = repo.filter(|s| !s.is_empty())?;
    let lane = lane.filter(|s| !s.is_empty())?;
    // 起動済み agent の環境には更新前の予約名が残るため、lead の旧名も受理する。
    if lane == crate::repo::lane::ROOT_LANE_NAME || vp_paths::LEGACY_ROOT_LANE_NAMES.contains(&lane)
    {
        Some(format!("agent@{repo}"))
    } else {
        Some(format!("agent@{repo}/{lane}"))
    }
}

fn session_key_from_env(raw: Option<&str>) -> Option<crate::lane::session_registry::SessionKey> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())?
        .parse::<crate::lane::session_registry::SessionKey>()
        .ok()
        .filter(|k| *k >= 1)
}

fn build_hook_output(
    event_name: &str,
    total: u64,
    deleg_summary: Option<String>,
    is_agy: bool,
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if total > 0 {
        parts.push(format!(
            "📬 wire: {total} 件未読。 mcp__vantage-point__wire_recv で受信してください \
             (command category は処理後に mcp__vantage-point__wire_ack)。"
        ));
    }
    if let Some(s) = deleg_summary {
        parts.push(s);
    }
    if parts.is_empty() {
        return if is_agy { Some("{}".to_string()) } else { None };
    }
    let text = parts.join("\n");
    if is_agy {
        Some(
            serde_json::json!({
                "injectSteps": [
                    {
                        "systemMessage": {
                            "systemMessage": text,
                        }
                    }
                ]
            })
            .to_string(),
        )
    } else {
        Some(
            serde_json::json!({
                "hookSpecificOutput": {
                    "hookEventName": event_name,
                    "additionalContext": text,
                }
            })
            .to_string(),
        )
    }
}

fn is_agy_hook_event(parsed: Option<&serde_json::Value>) -> bool {
    let Some(obj) = parsed.and_then(|v| v.as_object()) else {
        return false;
    };
    obj.contains_key("hookEventName")
        || obj.contains_key("conversationId")
        || obj.contains_key("workspacePaths")
}

pub(crate) fn delegation_summary(agent: &str, delegations: &[serde_json::Value]) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    for d in delegations {
        let id = d.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let state = d.get("state").and_then(|v| v.as_str()).unwrap_or("");
        let requester = d.get("requester").and_then(|v| v.as_str()).unwrap_or("");
        let doer = d.get("doer").and_then(|v| v.as_str()).unwrap_or("");
        let task = d.get("task").and_then(|v| v.as_str()).unwrap_or("");
        if requester == agent {
            match state {
                "done" => {
                    let r = d
                        .pointer("/outcome/result")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    lines.push(format!(
                        "委譲 {id} → Done: {r}。中断していた作業を再開してください。"
                    ));
                }
                "failed" => {
                    let r = d
                        .pointer("/outcome/reason")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    lines.push(format!(
                        "委譲 {id} → Failed: {r}。再委譲/自分で実施を判断してください。"
                    ));
                }
                "awaiting_response" => {
                    let q = d
                        .pointer("/outcome/question")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    lines.push(format!(
                        "委譲 {id} ← 質問: {q}。mcp__vantage-point__respond(id=\"{id}\", answer=...) で回答してください。"
                    ));
                }
                _ => {}
            }
        } else if doer == agent && state == "active" {
            lines.push(format!(
                "委譲 {id}: {task}。mcp__vantage-point__complete(id=\"{id}\", ...) で報告してください。"
            ));
        }
    }
    if lines.is_empty() {
        return None;
    }
    Some(format!(
        "📋 未配達の委譲 {} 件:\n{}",
        lines.len(),
        lines.join("\n")
    ))
}

fn delegation_state_emoji(state: &str) -> &'static str {
    match state {
        "active" => "⏳",
        "done" => "✅",
        "failed" => "❌",
        "awaiting_response" => "❓",
        _ => "•",
    }
}

fn delegation_thread_markdown(delegations: &[serde_json::Value]) -> String {
    if delegations.is_empty() {
        return "# 🔀 委譲 thread\n\n_まだ委譲はありません。_\n".to_string();
    }
    let mut groups: Vec<(String, Vec<&serde_json::Value>)> = Vec::new();
    for d in delegations {
        let requester = d.get("requester").and_then(|v| v.as_str()).unwrap_or("");
        let doer = d.get("doer").and_then(|v| v.as_str()).unwrap_or("");
        let mut pair = [requester, doer];
        pair.sort_unstable();
        let key = format!("{} ⇄ {}", pair[0], pair[1]);
        match groups.iter_mut().find(|(k, _)| k == &key) {
            Some((_, v)) => v.push(d),
            None => groups.push((key, vec![d])),
        }
    }

    let mut out = format!("# 🔀 委譲 thread（{} 件）\n", delegations.len());
    for (pair, items) in &groups {
        out.push_str(&format!("\n## {pair}\n"));
        for d in items {
            let id = d.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let state = d.get("state").and_then(|v| v.as_str()).unwrap_or("");
            let requester = d.get("requester").and_then(|v| v.as_str()).unwrap_or("");
            let doer = d.get("doer").and_then(|v| v.as_str()).unwrap_or("");
            let task = d.get("task").and_then(|v| v.as_str()).unwrap_or("");
            out.push_str(&format!(
                "\n- **{id}** {} `{state}`\n",
                delegation_state_emoji(state)
            ));
            out.push_str(&format!("  - 🗣️ {requester} → {doer}: {task}\n"));
            match state {
                "done" => {
                    let r = d
                        .pointer("/outcome/result")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    out.push_str(&format!("  - ✅ {doer} → {requester}: {r}\n"));
                }
                "failed" => {
                    let r = d
                        .pointer("/outcome/reason")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    out.push_str(&format!("  - ❌ {doer} → {requester}: {r}\n"));
                }
                "awaiting_response" => {
                    let q = d
                        .pointer("/outcome/question")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    out.push_str(&format!("  - ❓ {doer} → {requester}: {q}\n"));
                }
                _ => {}
            }
        }
    }
    out
}

/// 命名の tick を送るか・何を送るか（calculation）。Claude の transcript を読むので Claude の発話時だけ。
fn title_tick_payload(
    event_name: &str,
    repo: Option<&str>,
    lane: Option<&str>,
    session: Option<crate::lane::session_registry::SessionKey>,
    session_id: Option<&str>,
    engine: Option<&str>,
) -> Option<serde_json::Value> {
    if event_name != "UserPromptSubmit" {
        return None;
    }
    if !matches!(
        engine.map(str::trim).filter(|e| !e.is_empty()),
        None | Some("claude")
    ) {
        return None;
    }
    let repo = repo.filter(|s| !s.is_empty())?;
    let lane = lane.filter(|s| !s.is_empty())?;
    let mut payload = serde_json::json!({ "repo": repo, "lane": lane });
    if let Some(k) = session {
        payload["session"] = serde_json::json!(k);
    }
    if let Some(sid) = session_id.filter(|s| !s.is_empty()) {
        payload["session_id"] = serde_json::json!(sid);
    }
    Some(payload)
}

fn conversation_report_kind(event_name: &str) -> Option<&'static str> {
    match event_name {
        "SessionStart" => Some("issued"),
        "UserPromptSubmit" => Some("spoken"),
        _ => None,
    }
}

async fn hook_check() -> Result<()> {
    // TTY では read_to_string が EOF を待ち続けるため、hook の手動実行をここで止める。
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() {
        eprintln!(
            "[vp wire hook-check] hook 専用コマンドです (stdin に hook JSON を pipe して使う)。"
        );
        return Ok(());
    }

    let mut input = String::new();
    use std::io::Read;
    let _ = std::io::stdin().read_to_string(&mut input);
    let parsed = serde_json::from_str::<serde_json::Value>(&input).ok();
    let is_agy = is_agy_hook_event(parsed.as_ref());
    let emit_empty = || {
        if is_agy {
            println!("{{}}");
        }
    };
    let event_name = parsed
        .as_ref()
        .and_then(|v| {
            v.get("hook_event_name")
                .or_else(|| v.get("hookEventName"))
                .and_then(|e| e.as_str())
        })
        .unwrap_or("UserPromptSubmit")
        .to_string();

    let repo = std::env::var("VP_REPO").ok();
    let lane = std::env::var("VP_LANE").ok();
    let session_key = session_key_from_env(std::env::var("VP_SESSION_KEY").ok().as_deref());

    if let Some(report) = conversation_report_kind(&event_name)
        && let Some(sid) = parsed
            .as_ref()
            .and_then(|v| v.get("session_id").and_then(|s| s.as_str()))
        && let (Some(p), Some(l)) = (repo.as_deref(), lane.as_deref())
    {
        // session 未指定時の比較先は root に揃える。repo 側の記録先と違うと必要な送信を落とす。
        let reg = crate::lane::session_registry::load(p, l, "claude");
        let target_key = session_key.unwrap_or(reg.root);
        let target_conv = reg
            .sessions
            .iter()
            .find(|s| s.key == target_key)
            .and_then(|s| s.conversation.as_deref());
        if target_conv != Some(sid) {
            let Some(payload) = hook_conversation_payload(
                p,
                l,
                sid,
                report,
                session_key,
                std::env::var("VP_HOOK_ENGINE").ok().as_deref(),
            ) else {
                emit_empty();
                return Ok(());
            };
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                crate::repo::daemon_wire::call("/api/lane/session-changed", payload),
            )
            .await;
        }
    }

    // TUI / wire で進む session の命名（歩荷くん）— 発話のたびに「1 ターン進んだ」を daemon に渡す。
    // 命名は daemon 側で非同期。ここは送るだけで、失敗しても hook の本務（未読の通知）は止めない。
    if let Some(tick) = title_tick_payload(
        &event_name,
        repo.as_deref(),
        lane.as_deref(),
        session_key,
        parsed
            .as_ref()
            .and_then(|v| v.get("session_id").and_then(|s| s.as_str())),
        std::env::var("VP_HOOK_ENGINE").ok().as_deref(),
    ) {
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            crate::repo::daemon_wire::call("/api/lane/title-tick", tick),
        )
        .await;
    }

    let Some(agent) = wire_address_from_env(repo.as_deref(), lane.as_deref()) else {
        emit_empty();
        return Ok(());
    };

    let total = match tokio::time::timeout(
        Duration::from_secs(2),
        crate::repo::daemon_wire::call(
            "/api/wire/unread-count",
            serde_json::json!({ "agent": agent }),
        ),
    )
    .await
    {
        Ok(Ok(v)) => v.get("total").and_then(|t| t.as_u64()).unwrap_or(0),
        _ => {
            emit_empty();
            return Ok(());
        }
    };

    let deleg_summary = match tokio::time::timeout(
        Duration::from_secs(2),
        crate::repo::daemon_wire::call(
            "/api/delegation/poll",
            serde_json::json!({ "agent": agent }),
        ),
    )
    .await
    {
        Ok(Ok(v)) => v
            .get("delegations")
            .and_then(|d| d.as_array().cloned())
            .and_then(|ds| delegation_summary(&agent, &ds)),
        _ => None,
    };

    if let Some(out) = build_hook_output(&event_name, total, deleg_summary, is_agy) {
        println!("{out}");
    }
    Ok(())
}

fn hook_conversation_payload(
    repo: &str,
    lane: &str,
    thread_id: &str,
    event: &str,
    session: Option<crate::lane::session_registry::SessionKey>,
    engine: Option<&str>,
) -> Option<serde_json::Value> {
    match engine {
        Some("codex") => {
            session.filter(|key| *key > 0)?;
        }
        Some("claude") | None => {}
        Some(_) => return None,
    }
    let mut payload = serde_json::json!({
        "repo": repo, "lane": lane, "session_id": thread_id, "event": event,
    });
    if let Some(key) = session {
        payload["session"] = key.into();
    }
    if let Some(engine) = engine {
        payload["engine"] = engine.into();
    }
    Some(payload)
}

async fn deleg_thread() -> Result<()> {
    let body = call_daemon("/api/delegation/list", serde_json::json!({}))
        .await
        .map_err(|e| anyhow::anyhow!("delegation list 取得失敗: {e}"))?;
    let ds = body
        .get("delegations")
        .and_then(|d| d.as_array())
        .cloned()
        .unwrap_or_default();
    println!("{}", delegation_thread_markdown(&ds));
    Ok(())
}

async fn ack(message_id: &str, agent: &str) -> Result<()> {
    post_and_print(
        "/api/wire/ack",
        serde_json::json!({ "message_id": message_id, "agent": agent }),
    )
    .await
}

fn build_send_body(body: &str, category: Option<&str>) -> serde_json::Value {
    let effective_category = category
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("command");
    serde_json::json!({
        "text": body,
        "category": effective_category,
    })
}

async fn send(
    to: &str,
    body: &str,
    from: Option<&str>,
    reply_to: Option<&str>,
    category: Option<&str>,
    node: Option<&str>,
) -> Result<()> {
    let from = resolve_send_from(from, &crate::mcp::SelfLane::detect());
    let body_obj = build_send_body(body, category);
    let mut payload = serde_json::json!({
        "from": from,
        "to": [to],
        "body": body_obj,
    });
    if let Some(prev_id) = reply_to {
        payload["reply_to"] = serde_json::Value::String(prev_id.to_string());
    }

    let path = if let Some(remote) = node {
        payload["node"] = serde_json::Value::String(remote.to_string());
        "/api/wire/federate"
    } else {
        "/api/wire/send"
    };

    let resp = call_daemon(path, payload).await?;
    println!("{}", serde_json::to_string(&resp).unwrap_or_default());
    if resp.get("status").and_then(|s| s.as_str()) == Some("partial") {
        anyhow::bail!(
            "wire: 保存済みだが遠方配送に未確認/失敗があるため、id と federated の結果を確認してください"
        );
    }
    Ok(())
}

fn resolve_send_from(explicit: Option<&str>, lane: &crate::mcp::SelfLane) -> String {
    explicit
        .map(str::to_string)
        .unwrap_or_else(|| lane.from_address().unwrap_or_else(|_| "vp-cli".into()))
}

async fn discover_lanes(node: &str) -> Result<()> {
    let resp = call_daemon(
        "/api/wire/discover-lanes",
        serde_json::json!({ "node": node }),
    )
    .await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&resp).unwrap_or_default()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn federation_delivery_cli_omitted_from_is_distinct_from_explicit_vp_cli() {
        use clap::Parser;
        #[derive(Parser)]
        struct Args {
            #[command(subcommand)]
            command: WireCommands,
        }
        let args =
            Args::try_parse_from(["vp", "send", "--to", "agent@world", "--body", "hi"]).unwrap();
        let WireCommands::Send { from, .. } = args.command else {
            panic!("send")
        };
        assert_eq!(format!("{from:?}"), "None");
    }

    #[test]
    fn federation_delivery_cli_identity_uses_lane_world_and_fallback() {
        let config = crate::config::Config {
            repos: vec![crate::config::RepoConfig {
                name: "vp".into(),
                path: "/projects/vp".into(),
                enabled: true,
                atlas: None,
            }],
            ..Default::default()
        };
        for (cwd, repo, lane, expected) in [
            ("/projects/vp", None, None, "agent@vp"),
            ("/projects/vp/.vp/lanes/work", None, None, "agent@vp/work"),
            ("/elsewhere", Some("vp"), Some("work"), "agent@vp/work"),
            ("/elsewhere", Some("world"), Some("lead"), "agent@world"),
            ("/elsewhere", None, None, "vp-cli"),
        ] {
            let identity =
                crate::mcp::SelfLane::detect_from(std::path::Path::new(cwd), &config, repo, lane);
            assert_eq!(resolve_send_from(None, &identity), expected);
            assert_eq!(resolve_send_from(Some("vp-cli"), &identity), "vp-cli");
        }
        let world =
            crate::mcp::SelfLane::detect_from(&vp_paths::vp_config_dir(), &config, None, None);
        assert_eq!(resolve_send_from(None, &world), "agent@world");
    }

    #[test]
    fn codex_console_hook_report_preserves_engine_and_session() {
        let payload = hook_conversation_payload(
            "vp",
            "lead",
            "01a09005-f22f-7dd3-9e7b-0ad53926478b",
            "issued",
            Some(2),
            Some("codex"),
        )
        .unwrap();
        assert_eq!(payload["engine"], "codex");
        assert_eq!(payload["session"], 2);
        assert_eq!(
            payload["session_id"],
            "01a09005-f22f-7dd3-9e7b-0ad53926478b"
        );
    }

    #[test]
    fn codex_console_hook_requires_explicit_target_and_known_engine() {
        for session in [None, Some(0)] {
            assert!(
                hook_conversation_payload("vp", "lead", "thread", "issued", session, Some("codex"))
                    .is_none()
            );
        }
        assert!(
            hook_conversation_payload("vp", "lead", "thread", "issued", Some(2), Some("other"))
                .is_none()
        );
    }

    #[test]
    fn legacy_claude_hook_keeps_its_unspecified_target() {
        let payload =
            hook_conversation_payload("vp", "lead", "claude-id", "spoken", None, None).unwrap();
        assert!(payload.get("engine").is_none());
        assert!(payload.get("session").is_none());
    }
    use clap::Parser;

    /// 試験用 wrapper: WireCommands を root subcommand として parse する小さい CLI。
    #[derive(Parser, Debug)]
    #[command(name = "vp-wire-test")]
    struct TestCli {
        #[command(subcommand)]
        cmd: WireCommands,
    }

    #[test]
    fn conversation_report_kind_maps_events_to_doc40_semantics() {
        assert_eq!(conversation_report_kind("SessionStart"), Some("issued"));
        assert_eq!(conversation_report_kind("UserPromptSubmit"), Some("spoken"));
        assert_eq!(conversation_report_kind("Stop"), None);
        // 命名の tick は Claude の発話時だけ。
        let tick = title_tick_payload(
            "UserPromptSubmit",
            Some("vantage-point"),
            Some("bokka"),
            Some(2),
            Some("abc"),
            None,
        )
        .expect("Claude の発話で tick");
        assert_eq!(
            tick,
            serde_json::json!({"repo": "vantage-point", "lane": "bokka", "session": 2, "session_id": "abc"})
        );
        assert!(
            title_tick_payload("SessionStart", Some("r"), Some("l"), None, None, None).is_none()
        );
        assert!(
            title_tick_payload(
                "UserPromptSubmit",
                Some("r"),
                Some("l"),
                None,
                None,
                Some("codex")
            )
            .is_none()
        );
        assert!(
            title_tick_payload("UserPromptSubmit", None, Some("l"), None, None, None).is_none()
        );
        assert_eq!(conversation_report_kind(""), None);
    }

    #[test]
    fn recv_requires_agent() {
        let r = TestCli::try_parse_from(["vp-wire-test", "recv"]);
        assert!(r.is_err(), "expected error when --agent omitted");
    }

    #[test]
    fn recv_default_timeout_is_5() {
        let cli =
            TestCli::try_parse_from(["vp-wire-test", "recv", "--agent", "agent@vantage-point"])
                .expect("parse should succeed");
        match cli.cmd {
            WireCommands::Recv { timeout, agent } => {
                assert_eq!(timeout, 5, "default timeout should be 5s");
                assert_eq!(agent, "agent@vantage-point");
            }
            other => panic!("expected Recv variant, got {:?}", other),
        }
    }

    #[test]
    fn recv_accepts_explicit_timeout() {
        let cli = TestCli::try_parse_from([
            "vp-wire-test",
            "recv",
            "--agent",
            "agent@vantage-point",
            "--timeout",
            "10",
        ])
        .expect("parse should succeed");
        match cli.cmd {
            WireCommands::Recv { timeout, .. } => assert_eq!(timeout, 10),
            other => panic!("expected Recv variant, got {:?}", other),
        }
    }

    #[test]
    fn recv_parses_oversized_timeout_relies_on_runtime_clamp() {
        let cli =
            TestCli::try_parse_from(["vp-wire-test", "recv", "--agent", "x", "--timeout", "300"])
                .expect("parse should succeed (clamp 是 runtime)");
        match cli.cmd {
            WireCommands::Recv { timeout, .. } => assert_eq!(timeout, 300),
            other => panic!("expected Recv variant, got {:?}", other),
        }
    }

    #[test]
    fn inbox_parses_agent() {
        let cli = TestCli::try_parse_from(["vp-wire-test", "inbox", "-a", "agent@vp"])
            .expect("parse should succeed");
        match cli.cmd {
            WireCommands::Inbox { agent } => assert_eq!(agent, "agent@vp"),
            other => panic!("expected Inbox variant, got {:?}", other),
        }
        assert!(
            TestCli::try_parse_from(["vp-wire-test", "inbox"]).is_err(),
            "--agent omitted should fail"
        );
    }

    #[test]
    fn thread_parses_message_id() {
        let cli = TestCli::try_parse_from(["vp-wire-test", "thread", "-m", "0196-abc"])
            .expect("parse should succeed");
        match cli.cmd {
            WireCommands::Thread { message_id, .. } => assert_eq!(message_id, "0196-abc"),
            other => panic!("expected Thread variant, got {:?}", other),
        }
    }

    #[test]
    fn send_parses_category() {
        let cli = TestCli::try_parse_from([
            "vp-wire-test",
            "send",
            "-t",
            "agent@vp",
            "-b",
            "x",
            "--category",
            "command",
        ])
        .expect("parse should succeed");
        match cli.cmd {
            WireCommands::Send { category, .. } => {
                assert_eq!(category.as_deref(), Some("command"))
            }
            other => panic!("expected Send variant, got {:?}", other),
        }
    }

    #[test]
    fn build_send_body_defaults_category_to_command_and_honors_explicit() {
        assert_eq!(
            build_send_body("hello", None),
            serde_json::json!({"text": "hello", "category": "command"})
        );
        assert_eq!(
            build_send_body("blank", Some("  ")),
            serde_json::json!({"text": "blank", "category": "command"})
        );
        assert_eq!(
            build_send_body("fyi", Some("event")),
            serde_json::json!({"text": "fyi", "category": "event"})
        );
    }

    #[test]
    fn ack_parses_message_id_and_agent() {
        let cli =
            TestCli::try_parse_from(["vp-wire-test", "ack", "-m", "0196-abc", "-a", "agent@vp"])
                .expect("parse should succeed");
        match cli.cmd {
            WireCommands::Ack {
                message_id, agent, ..
            } => {
                assert_eq!(message_id, "0196-abc");
                assert_eq!(agent, "agent@vp");
            }
            other => panic!("expected Ack variant, got {:?}", other),
        }
        assert!(
            TestCli::try_parse_from(["vp-wire-test", "ack", "-m", "0196-abc"]).is_err(),
            "--agent omitted should fail"
        );
    }

    #[test]
    fn hook_address_from_env_values() {
        assert_eq!(
            wire_address_from_env(Some("vp"), Some("lead")).as_deref(),
            Some("agent@vp")
        );
        assert_eq!(
            wire_address_from_env(Some("vp"), Some("root")).as_deref(),
            Some("agent@vp")
        );
        assert_eq!(
            wire_address_from_env(Some("vp"), Some("conductor")).as_deref(),
            Some("agent@vp")
        );
        assert_eq!(
            wire_address_from_env(Some("vp"), Some("w1")).as_deref(),
            Some("agent@vp/w1")
        );
        assert_eq!(wire_address_from_env(None, Some("root")), None);
        assert_eq!(wire_address_from_env(Some("vp"), None), None);
        assert_eq!(wire_address_from_env(Some(""), Some("root")), None);
    }

    #[test]
    fn session_key_env_distinguishes_unknown_from_root() {
        assert_eq!(session_key_from_env(Some("1")), Some(1));
        assert_eq!(session_key_from_env(Some("2")), Some(2));
        assert_eq!(session_key_from_env(Some(" 3 ")), Some(3), "前後空白は許容");
        assert_eq!(
            session_key_from_env(None),
            None,
            "env 不在 = 旧 slot / VP 外"
        );
        assert_eq!(session_key_from_env(Some("")), None);
        assert_eq!(session_key_from_env(Some("root")), None, "非数値は丸めない");
        assert_eq!(session_key_from_env(Some("0")), None, "0 は不正な key");
        assert_eq!(session_key_from_env(Some("-1")), None);
    }

    #[test]
    fn hook_output_only_when_unread() {
        assert_eq!(build_hook_output("SessionStart", 0, None, false), None);
        assert_eq!(
            build_hook_output("SessionStart", 0, None, true).as_deref(),
            Some("{}")
        );
        let out = build_hook_output("UserPromptSubmit", 3, None, false).expect("3 件未読なら出力");
        let v: serde_json::Value = serde_json::from_str(&out).expect("valid JSON");
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], "UserPromptSubmit");
        let ctx = v["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .expect("additionalContext");
        assert!(ctx.contains("3 件"), "件数を含む: {ctx}");
        assert!(ctx.contains("wire_recv"), "受信導線を含む: {ctx}");

        let agy_out =
            build_hook_output("SessionStart", 2, None, true).expect("agy も未読ありで出力");
        let agy_v: serde_json::Value = serde_json::from_str(&agy_out).expect("valid JSON");
        let agy_msg = agy_v["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .expect("injectSteps systemMessage");
        assert!(agy_msg.contains("2 件"), "件数を含む: {agy_msg}");
        assert!(is_agy_hook_event(Some(
            &serde_json::json!({"hookEventName": "SessionStart"})
        )));
        assert!(!is_agy_hook_event(Some(
            &serde_json::json!({"hook_event_name": "SessionStart"})
        )));
    }

    #[test]
    fn hook_output_includes_delegation_pull() {
        let summary = Some("📋 未配達の委譲 1 件:\n委譲 dlg-x → Done: R。".to_string());
        let out =
            build_hook_output("UserPromptSubmit", 0, summary, false).expect("委譲 pull で出力");
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        let ctx = v["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(
            ctx.contains("委譲 dlg-x → Done"),
            "委譲 summary を含む: {ctx}"
        );
    }

    #[test]
    fn delegation_summary_by_role_and_state() {
        let agent = "agent@vp";
        let ds = vec![
            serde_json::json!({
                "id": "dlg-1", "state": "done", "requester": "agent@vp",
                "doer": "agent@vp/w", "task": "T", "outcome": {"kind": "done", "result": "R"}
            }),
            serde_json::json!({
                "id": "dlg-2", "state": "awaiting_response", "requester": "agent@vp",
                "doer": "agent@vp/w", "task": "T", "outcome": {"kind": "needsinput", "question": "Q?"}
            }),
            serde_json::json!({
                "id": "dlg-3", "state": "active", "requester": "agent@other",
                "doer": "agent@vp", "task": "Tdoer", "outcome": null
            }),
            serde_json::json!({
                "id": "dlg-4", "state": "active", "requester": "agent@vp",
                "doer": "agent@vp/w", "task": "T", "outcome": null
            }),
        ];
        let summary = delegation_summary(agent, &ds).expect("actionable あり");
        assert!(summary.contains("dlg-1 → Done"));
        assert!(summary.contains("dlg-2 ← 質問"));
        assert!(summary.contains("dlg-3"));
        assert!(
            summary.contains("3 件"),
            "actionable は 3 件 (dlg-4 は除外): {summary}"
        );
        assert!(
            !summary.contains("dlg-4"),
            "requester+active は surface しない"
        );

        assert!(delegation_summary("agent@nobody", &ds).is_none());
    }

    #[test]
    fn delegation_thread_markdown_groups_by_pair_and_shows_exchange() {
        let ds = vec![
            serde_json::json!({
                "id": "dlg-1", "state": "done", "requester": "a@vp",
                "doer": "a@vp/w1", "task": "DB schema", "outcome": {"kind": "done", "result": "完了"}
            }),
            serde_json::json!({
                "id": "dlg-2", "state": "awaiting_response", "requester": "a@vp",
                "doer": "a@vp/w1", "task": "API 実装", "outcome": {"kind": "needsinput", "question": "認証は?"}
            }),
            serde_json::json!({
                "id": "dlg-3", "state": "active", "requester": "a@vp/w2",
                "doer": "a@vp", "task": "lint 修正", "outcome": null
            }),
        ];
        let md = delegation_thread_markdown(&ds);
        assert!(md.contains("委譲 thread（3 件）"), "件数ヘッダ: {md}");
        assert!(md.contains("## a@vp ⇄ a@vp/w1"));
        assert!(md.contains("## a@vp ⇄ a@vp/w2"), "逆順 pair も正規化: {md}");
        assert!(md.contains("🗣️ a@vp → a@vp/w1: DB schema"));
        assert!(md.contains("✅ a@vp/w1 → a@vp: 完了"));
        assert!(md.contains("❓ a@vp/w1 → a@vp: 認証は?"));
        assert!(md.contains("🗣️ a@vp/w2 → a@vp: lint 修正"));

        assert!(delegation_thread_markdown(&[]).contains("まだ委譲はありません"));
    }
}
