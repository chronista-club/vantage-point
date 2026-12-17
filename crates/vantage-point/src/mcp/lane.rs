use super::*;

/// Parameters for the switch_lane tool
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SwitchLaneParams {
    /// Lane token to activate within the current repo
    #[schemars(
        description = "Lane token to activate in the current repo's vp-app: 'lead' (the lead lane) or a sub name (e.g. 'feat-api')."
    )]
    pub lane: String,
}

fn lane_name_of(lane: &serde_json::Value) -> String {
    lane.get("address")
        .and_then(|a| a.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string()
}

// MCP client との契約上、filter の root/sub という語彙は lane の予約名と独立に保つ。
fn lane_kind_label(lane: &serde_json::Value) -> &'static str {
    if lane_name_of(lane) == crate::repo::lane::ROOT_LANE_NAME {
        "root"
    } else {
        "sub"
    }
}

/// Parameters for the add_sub tool (R5: lane clone + Sub Lane spawn).
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct AddSubParams {
    /// Sub name. Used as the `name` field of the Lane address (`<repo>/sub/<name>`).
    #[schemars(
        description = "Sub name = branch-step の slug `[a-z0-9-]+`（例: 'feat-api', 'sub'。大文字と `_` は拒否）。Lane address の `<repo>/sub/<name>` 部分と branch `wip/<name>` になる。"
    )]
    pub name: String,
    /// Optional branch. If omitted, server derives `wip/<name>` (branch-step).
    #[schemars(
        description = "Lane clone する branch 名 (省略可)。 省略時は server が `wip/<name>` を導出（branch-step: 枝名 = 段、slug = lane 名）。"
    )]
    pub branch: Option<String>,
    /// Optional Lane Agent. Defaults to "claude".
    #[schemars(
        description = "Lane Agent 種類 (engine): 'claude' (default、 claude) / 'codex' (OpenAI Codex CLI) / 'grok' (xAI Grok CLI) / 'opencode' (opencode、 model は opencode config) / 'agy' (Antigravity CLI) / 'muse' (Meta Muse Code) / 'shell'。"
    )]
    pub agent: Option<String>,
    /// Optional base ref for the worktree fork point (co-evolution #2).
    #[schemars(
        description = "worktree の分岐元 ref (省略可)。未 push の local branch も可 (root の feature branch 上の未 merge 土台を wing に配れる)。省略時は sub-files.kdl の base-ref → origin/HEAD → main。"
    )]
    pub base: Option<String>,
    /// Optional claude model alias for this lane (co-evolution #1).
    #[schemars(
        description = "この lane の claude model alias (省略可、例: 'opus' / 'sonnet' / 'haiku' / 'claude-fable-5-1')。task 難度に合わせて指定する (機械的作業=sonnet / 中核設計=opus 等)。tui spawn・respawn・gui engine が共有。省略時は config の default-lane-model (既定 Opus)。"
    )]
    pub model: Option<String>,
}

/// Parameters for the delete_sub tool (VP-124 Phase 1).
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct DeleteSubParams {
    /// Sub name to delete.
    #[schemars(
        description = "Sub name to delete (例: 'keystage', 'feat-api')。 Lane address の `<repo>/sub/<name>` の `<name>` 部分。"
    )]
    pub name: String,

    /// Whether to also remove the lane workspace dir.
    #[schemars(
        description = "Lane workspace dir も削除するか (default: true)。 false で repo pool + tmux session のみ kill、 dir 残置 (debug / forensic 用途)。"
    )]
    #[serde(default)]
    pub cleanup: Option<bool>,
}

/// Parameters for the list_lanes tool (VP-124 Phase 1).
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ListLanesParams {
    /// Lane kind filter.
    #[schemars(description = "Lane kind フィルタ: 'root' or 'sub'。 省略時は両方含む。")]
    #[serde(default)]
    pub kind: Option<String>,

    /// Lane state filter.
    #[schemars(
        description = "Lane state フィルタ: 'running' / 'spawning' / 'exiting' / 'dead'。 省略時は全状態。"
    )]
    #[serde(default)]
    pub state: Option<String>,
}

/// Parameters for the flow_handoff tool (dev-flow primitive: handoff in 1 call)
///
/// P4 (= 3-step orchestration: add_sub + wire_send + lane_nudge) を atomic 1 step に圧縮する。
/// 失敗時は sub 削除で rollback、 dirty state を残さない。
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct FlowHandoffParams {
    /// Sub name (新規作成する sub の slug)
    #[schemars(
        description = "Sub name = branch-step の slug `[a-z0-9-]+`（例: 'feat-api', 'sub'。大文字と `_` は拒否）。Lane address の `<repo>/sub/<name>` 部分と branch `wip/<name>` になる。"
    )]
    pub name: String,

    /// Optional branch (省略時は repo 側で `wip/<name>` を導出、branch-step)
    #[schemars(description = "Lane clone する branch (省略時は repo が auto-derive)。")]
    #[serde(default)]
    pub branch: Option<String>,

    /// Optional Lane Agent (default: "claude")
    #[schemars(
        description = "Lane Agent (engine): 'claude' (default、 claude) / 'codex' / 'grok' / 'opencode' / 'agy' / 'muse' / 'shell'。"
    )]
    #[serde(default)]
    pub agent: Option<String>,

    /// Optional base ref for the worktree fork point (co-evolution #2)
    #[schemars(
        description = "worktree の分岐元 ref (省略可)。未 push の local branch も可。省略時は sub-files.kdl の base-ref → origin/HEAD → main。"
    )]
    #[serde(default)]
    pub base: Option<String>,

    /// Optional claude model alias for this lane (co-evolution #1)
    #[schemars(
        description = "worker の claude model alias (省略可、例: 'opus' / 'sonnet' / 'haiku' / 'claude-fable-5-1')。task 難度に合わせて指定 (機械的=sonnet / 中核設計=opus)。省略時は config の default-lane-model (既定 Opus)。"
    )]
    #[serde(default)]
    pub model: Option<String>,

    /// Task spec — wire_send body の markdown 仕様 (= worker への指示)
    #[schemars(
        description = "Worker への markdown 仕様 (= wire body の `task_spec` field)。 多行 markdown 推奨。"
    )]
    pub task_spec: String,

    /// Mode: "hitl" (default、 nudge 後応答期待) or "auto" (nudge 後放置)
    #[schemars(
        description = "実行モード: 'hitl' (default、 nudge 後 worker からの応答を期待) / 'auto' (nudge 後放置、 完了 wire のみ受信)。"
    )]
    #[serde(default)]
    pub mode: Option<String>,

    /// Nudge enable (default: true)。 false で lane_nudge を skip。
    #[schemars(
        description = "lane_nudge で wire_recv 受信を促す nudge を発火するか (default: true)。 false で send のみ実行 (= 完全 async)。"
    )]
    #[serde(default)]
    pub nudge: Option<bool>,
}

/// Parameters for the flow_progress tool (dev-flow primitive: parallel work 集約 view)
///
/// P5 (= list_lanes + wire_recv unread + tmux_capture を別々に叩く) を 1 view に。 read-only、 cache OK。
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct FlowProgressParams {
    /// (現在未使用) 将来 multi-repo 拡張時に使う slot
    #[schemars(
        description = "(reserved) 将来 multi-repo view 拡張用。 現状省略可、 cwd の repo を見る。"
    )]
    #[serde(default)]
    pub repo: Option<String>,
}

/// Named local URL operation, with an optional explicit target Lane.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct LaneUrlParams {
    /// Lane name or repo/Lane. Default: this MCP process's working directory.
    pub lane: Option<String>,
    #[serde(flatten)]
    pub operation: crate::lane::urls::Operation,
}

#[tool_router(router = lane_router, vis = "pub(crate)")]
impl VantageMcp {
    #[tool(
        description = "Manage persistent local links for a Lane. action: set (name, url, optional label), list, rm (name), probe (name). Same store as vp lane url and the sidebar. name is a stable lowercase key; repeated set updates it, omitted label preserves the old label. Links survive server/agent shutdown and are never copied to new lanes. lane defaults to this process's cwd, or specify a Lane name / repo/Lane. Only credential-free loopback HTTP(S); probe is explicit and does not follow redirects. Does not start services or open browsers."
    )]
    async fn lane_url(
        &self,
        rmcp::handler::server::wrapper::Parameters(params): rmcp::handler::server::wrapper::Parameters<LaneUrlParams>,
    ) -> Result<CallToolResult, McpError> {
        let value = crate::lane::urls::run(params.operation, params.lane.as_deref())
            .await
            .map_err(|e| McpError::invalid_params(e, None))?;
        Ok(CallToolResult::success(vec![
            rmcp::model::ContentBlock::text(value.to_string()),
        ]))
    }

    /// vp-app の active Lane を切り替える（B1: Unison-native、per-repo）。
    #[tool(
        description = "Switch the active lane shown in the vp-app board Canvas of the CURRENT repo. `lane` is a lane token: 'lead' (the lead lane) or a sub name. Routes over Unison (local repo → canvas channel → vp-app). Primarily for ROTO / CLI driven view control; avoid switching the human's view unsolicited."
    )]
    async fn switch_lane(
        &self,
        rmcp::handler::server::wrapper::Parameters(params): rmcp::handler::server::wrapper::Parameters<SwitchLaneParams>,
    ) -> Result<CallToolResult, McpError> {
        let msg = RepoMessage::SwitchLane {
            lane: params.lane.clone(),
        };
        self.process_call("switch_lane", &msg).await?;
        Ok(CallToolResult::success(vec![
            rmcp::model::ContentBlock::text(format!("Switched active lane to '{}'", params.lane)),
        ]))
    }

    /// R5: 現 repo の repo に Sub Lane を新規作成 (lane clone + PtySlot spawn)。
    ///
    /// - cwd ベースで自動的に local repo を解決 (`self.repo_path`)。
    /// - branch 省略時は server 側で `wip/<name>` を導出（branch-step）。
    /// - 名前重複は HTTP 409 CONFLICT、 lane clone 失敗は 500 で返ってくる。
    #[tool(
        description = "Create a new Sub Lane in the current repo (lane clone + spawn). Resolves the local repo via cwd. If `branch` is omitted, the server derives `wip/<name>` (branch-step: the prefix is the step, the slug is the lane name). Returns the Lane address `<repo>/sub/<name>` on success. Use this to spawn isolated parallel work (e.g. feature branches, exploratory experiments)."
    )]
    async fn add_sub(
        &self,
        rmcp::handler::server::wrapper::Parameters(params): rmcp::handler::server::wrapper::Parameters<AddSubParams>,
    ) -> Result<CallToolResult, McpError> {
        if params.name.trim().is_empty() {
            return Err(McpError::invalid_params(
                "name は必須です (空文字不可)".to_string(),
                None,
            ));
        }
        let mut body = serde_json::json!({ "name": params.name });
        if let Some(b) = params.branch.as_ref().filter(|s| !s.trim().is_empty()) {
            body["branch"] = serde_json::Value::String(b.clone());
        }
        if let Some(s) = params.agent.as_ref().filter(|s| !s.trim().is_empty()) {
            body["agent"] = serde_json::Value::String(s.clone());
        }
        if let Some(b) = params.base.as_ref().filter(|s| !s.trim().is_empty()) {
            body["base"] = serde_json::Value::String(b.clone());
        }
        if let Some(m) = params.model.as_ref().filter(|s| !s.trim().is_empty()) {
            body["model"] = serde_json::Value::String(m.clone());
        }
        // lane clone は数十秒かかる場合があるため、通常 RPC より長い timeout を設ける。
        let parsed = self
            .quic_call_with_timeout("lane_create", body, Duration::from_secs(60))
            .await?;
        let addr = parsed
            .get("address")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .or_else(|| {
                parsed.get("address").and_then(|a| {
                    let proj = a.get("repo")?.as_str()?;
                    let nm = a.get("name")?.as_str()?;
                    Some(format!("{}/{}", proj, nm))
                })
            })
            .unwrap_or_else(|| params.name.clone());
        let cwd = parsed.get("cwd").and_then(|v| v.as_str()).unwrap_or("?");
        Ok(CallToolResult::success(vec![
            rmcp::model::ContentBlock::text(format!("Sub Lane created: {}\n  cwd: {}", addr, cwd)),
        ]))
    }

    /// Delete a Sub Lane in the current repo (VP-124 Phase 1).
    ///
    /// 3-step orchestration を 1 call で完結: repo pool removal + child PTY kill + tmux session kill +
    /// (optional) lane workspace dir cleanup。 server-side `delete_lane_orchestrated` への薄い HTTP
    /// wrapper、 cwd ベースで自動的に local repo と repo を解決。
    #[tool(
        description = "Delete a Sub Lane in the current repo. repo pool removal + child PTY kill + tmux session kill + lane workspace dir cleanup を 1 call で完結 (= 旧来の手動 3 step `vp lane rm` + `tmux kill-session` + `curl -X DELETE` を置換)。 cwd ベースで local repo を自動解決、 cleanup=false で dir 残置 (debug 用途)。 lead lane は削除不可 (architecture rule、 repo shutdown が path)。"
    )]
    async fn delete_sub(
        &self,
        rmcp::handler::server::wrapper::Parameters(params): rmcp::handler::server::wrapper::Parameters<DeleteSubParams>,
    ) -> Result<CallToolResult, McpError> {
        if params.name.trim().is_empty() {
            return Err(McpError::invalid_params(
                "name は必須です (空文字不可)".to_string(),
                None,
            ));
        }

        let repo_name = std::path::Path::new(self.repo_path.as_str())
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| {
                McpError::internal_error(
                    format!("repo_path basename 取得失敗: {}", self.repo_path),
                    None,
                )
            })?;
        let address = crate::repo::lane::LaneAddress::new(repo_name, params.name).canonical();
        let cleanup = params.cleanup.unwrap_or(true);

        let payload = serde_json::json!({ "address": address, "cleanup": cleanup });
        match self
            .quic_call_with_timeout("lane_delete", payload, Duration::from_secs(30))
            .await
        {
            Ok(resp) => {
                let pid = resp
                    .get("pid")
                    .and_then(|v| v.as_u64())
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "(no pid)".to_string());
                let cleanup_status = resp
                    .get("cleanup")
                    .and_then(|v| v.as_str())
                    .unwrap_or("(skipped)");
                Ok(CallToolResult::success(vec![
                    rmcp::model::ContentBlock::text(format!(
                        "Sub Lane deleted: {}\n  pid: {} (killed)\n  cleanup: {}",
                        address, pid, cleanup_status
                    )),
                ]))
            }
            Err(e) => {
                if e.to_string().contains("Lane not found") {
                    Ok(CallToolResult::success(vec![
                        rmcp::model::ContentBlock::text(format!(
                            "Sub Lane already gone (no-op, idempotent): {}",
                            address
                        )),
                    ]))
                } else {
                    Err(e)
                }
            }
        }
    }

    /// List Lanes in the current repo with comprehensive routing info (VP-124 Phase 1).
    ///
    /// lead lane Conversation が「lane を operate するすべての座標」 を 1 call で取得するための tool。
    /// GET /api/lanes wrapper、 各 Lane に mailbox_addresses (per-Lane Agents の wire address)、
    /// top-level に repo_addresses + machine_addresses を synthesize。
    #[tool(
        description = "List all Lanes (lead + subs) in the current repo with comprehensive routing info. Each Lane returns: address, kind, state, agent, pid, cwd, tmux session, sub_status, AND mailbox_addresses (= wire-ready addresses for `wire_send`)。 Each lane's mailbox_addresses has two entries: `agent` (= the lane's Claude session inbox, e.g. `agent@vantage-point` for root or `agent@vantage-point/chore` for sub 'chore') and `board` (= the lane's board / Board inbox, e.g. `board@vantage-point/chore`)。 Top-level also returns repo_addresses (e.g. `runner@<repo>`) and machine_addresses (e.g. `devices@machine`)。 Use this to discover Subs, decide deletion targets, pick wire routes for wire_send。 Replaces multi-step `vp ps` + manual lane inspection。"
    )]
    async fn list_lanes(
        &self,
        rmcp::handler::server::wrapper::Parameters(params): rmcp::handler::server::wrapper::Parameters<ListLanesParams>,
    ) -> Result<CallToolResult, McpError> {
        let repo = match crate::config::Config::load() {
            Ok(config) => crate::resolve::repo_name_from_path(self.repo_path.as_str(), &config),
            Err(_) => std::path::Path::new(self.repo_path.as_str())
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown")
                .to_string(),
        };

        let resp = self.quic_call("lanes_list", serde_json::json!({})).await?;

        let lanes_in = resp
            .get("lanes")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        let mut lanes_out: Vec<serde_json::Value> = Vec::new();
        for mut lane in lanes_in.into_iter() {
            if let Some(k) = &params.kind
                && lane_kind_label(&lane) != k.as_str()
            {
                continue;
            }
            if let Some(s) = &params.state
                && lane.get("state").and_then(|v| v.as_str()) != Some(s.as_str())
            {
                continue;
            }

            let lane_label = lane_name_of(&lane);
            let lane_suffix =
                if vp_paths::canonical_lane_name(&lane_label) == vp_paths::ROOT_LANE_NAME {
                    String::new()
                } else {
                    format!("/{}", lane_label)
                };
            let mailbox = serde_json::json!({
                "agent": format!("agent@{}{}", repo, lane_suffix),
                "board": format!("board@{}{}", repo, lane_suffix),
            });
            let is_self = lane_label == self.self_lane.lane_name;

            if let Some(obj) = lane.as_object_mut() {
                obj.insert("mailbox_addresses".to_string(), mailbox);
                obj.insert("is_self".to_string(), serde_json::Value::Bool(is_self));
            }
            lanes_out.push(lane);
        }

        let result = serde_json::json!({
            "repo": repo,
            "lanes": lanes_out,
            "repo_addresses": {
                "runner": format!("runner@{}", repo),
            },
            "machine_addresses": {
                "devices": "devices@machine",
            },
        });

        Ok(CallToolResult::success(vec![
            rmcp::model::ContentBlock::text(
                serde_json::to_string_pretty(&result).unwrap_or_default(),
            ),
        ]))
    }

    /// flow_handoff: 新 Sub 作成 + 初手 wire_send + nudge を atomic に
    #[tool(
        description = "Atomic dev-flow handoff: (1) Sub Lane 新規作成、 (2) task_spec を wire_send (= 初手 thread root)、 (3) `nudge=true` (default) 時は lane_nudge で wire_recv を促す。 失敗時は sub 削除で rollback。 既存 3 step (add_sub + wire_send + nudge) を 1 call に圧縮 (= dev-flow P4 = 'handoff' を 1 call で完結)。"
    )]
    async fn flow_handoff(
        &self,
        rmcp::handler::server::wrapper::Parameters(params): rmcp::handler::server::wrapper::Parameters<FlowHandoffParams>,
    ) -> Result<CallToolResult, McpError> {
        if params.name.trim().is_empty() {
            return Err(McpError::invalid_params(
                "name は必須です (空文字不可)".to_string(),
                None,
            ));
        }
        if params.task_spec.trim().is_empty() {
            return Err(McpError::invalid_params(
                "task_spec は必須です (空文字不可)".to_string(),
                None,
            ));
        }
        let mode = params
            .mode
            .as_deref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("hitl")
            .to_string();
        if mode != "hitl" && mode != "auto" {
            return Err(McpError::invalid_params(
                format!("mode は 'hitl' or 'auto' のみ (got: {})", mode),
                None,
            ));
        }
        let nudge = params.nudge.unwrap_or(true);

        let mut create_body = serde_json::json!({ "name": params.name });
        if let Some(b) = params.branch.as_ref().filter(|s| !s.trim().is_empty()) {
            create_body["branch"] = serde_json::Value::String(b.clone());
        }
        if let Some(s) = params.agent.as_ref().filter(|s| !s.trim().is_empty()) {
            create_body["agent"] = serde_json::Value::String(s.clone());
        }
        if let Some(b) = params.base.as_ref().filter(|s| !s.trim().is_empty()) {
            create_body["base"] = serde_json::Value::String(b.clone());
        }
        if let Some(m) = params.model.as_ref().filter(|s| !s.trim().is_empty()) {
            create_body["model"] = serde_json::Value::String(m.clone());
        }
        let lane_info = self
            .quic_call_with_timeout("lane_create", create_body, Duration::from_secs(60))
            .await?;

        let repo_name = lane_info
            .pointer("/address/repo")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let sub_name = lane_info
            .pointer("/address/name")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| params.name.clone());
        let cwd = lane_info
            .get("cwd")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let derived_branch = lane_info
            .pointer("/address/branch")
            .or_else(|| lane_info.get("branch"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_default();

        let repo_name = match repo_name {
            Some(p) => p,
            None => {
                let _ = self.flow_rollback_sub("<unknown>", &sub_name).await;
                return Err(McpError::internal_error(
                    "lane_create response に address.repo がありません".to_string(),
                    None,
                ));
            }
        };

        let sub_address = format!("agent@{}/{}", repo_name, sub_name);
        let lane_address =
            crate::repo::lane::LaneAddress::new(repo_name.clone(), sub_name.clone()).canonical();

        let wire_body = serde_json::json!({
            "kind": "task",
            "category": "command",
            "task_spec": params.task_spec,
            "mode": mode,
        });
        let from = self.self_lane.from_address()?;
        let send_payload = serde_json::json!({
            "from": from,
            "to": [sub_address.clone()],
            "body": wire_body,
            "reply_to": serde_json::Value::Null,
        });
        let send_resp = match self.quic_call("wire_send", send_payload).await {
            Ok(v) => v,
            Err(e) => {
                let _ = self.flow_rollback_sub(&repo_name, &sub_name).await;
                return Err(McpError::internal_error(
                    format!("flow_handoff: wire_send 失敗 (sub rollback 済): {}", e),
                    None,
                ));
            }
        };
        let wire_msg_id = send_resp
            .get("id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_default();

        // sub-lane を英語 slug のまま放置しない — task_spec から日本語タイトルを種まき（best-effort）。
        let title_seed = match self
            .quic_call(
                "session_auto_title",
                serde_json::json!({ "lane": lane_address, "seed": params.task_spec }),
            )
            .await
        {
            Ok(v) => crate::commands::flow::seed_status_text(&v),
            Err(e) => format!("種まき失敗 (best-effort): {e}"),
        };

        let mut nudge_status = if nudge { "skipped" } else { "off" }.to_string();
        if nudge {
            let nudge_text = "root から task が届いています。 mcp__vantage-point__wire_recv で確認、 内容に従って着手してください。 質問は wire_send + reply_to で thread 返信。\n".to_string();
            let send = self
                .quic_call(
                    "lane_nudge",
                    serde_json::json!({
                        "lane": lane_address,
                        "text": nudge_text,
                    }),
                )
                .await;
            nudge_status = match send {
                Ok(_) => "sent".to_string(),
                Err(e) => format!("failed (best-effort): {}", e),
            };
        }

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
        Ok(CallToolResult::success(vec![
            rmcp::model::ContentBlock::text(
                serde_json::to_string_pretty(&result).unwrap_or_default(),
            ),
        ]))
    }

    /// flow_progress: parallel work 集約 view (read-only)
    #[tool(
        description = "Parallel work 集約 view: 現 repo の全 Lane (root + subs) の sub_status (git ahead/behind/dirty/merged + diff_tier A/B/C・tier_reasons) と per-lane 未読 wire 数を 1 view で返す。 read-only (= cursor は触らない)、 cache OK。 dev-flow P5 (= 並列追跡) で list_lanes + wire_recv + tmux_capture を別々に叩く代替。"
    )]
    async fn flow_progress(
        &self,
        rmcp::handler::server::wrapper::Parameters(_params): rmcp::handler::server::wrapper::Parameters<FlowProgressParams>,
    ) -> Result<CallToolResult, McpError> {
        let repo = match crate::config::Config::load() {
            Ok(config) => crate::resolve::repo_name_from_path(self.repo_path.as_str(), &config),
            Err(_) => std::path::Path::new(self.repo_path.as_str())
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown")
                .to_string(),
        };

        let lanes_resp = self.quic_call("lanes_list", serde_json::json!({})).await?;
        let lanes_in = lanes_resp
            .get("lanes")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        let mut subs: Vec<serde_json::Value> = Vec::new();
        let mut lead_unread: u64 = 0;
        let mut lead_unread_by_thread = serde_json::Value::Object(Default::default());
        for lane in lanes_in {
            let lane_label = lane_name_of(&lane);
            let kind = lane_kind_label(&lane);
            let agent_addr = if kind == "root" {
                format!("agent@{}", repo)
            } else {
                format!("agent@{}/{}", repo, lane_label)
            };

            let unread_resp = self
                .quic_call(
                    "wire_unread_count",
                    serde_json::json!({ "agent": agent_addr }),
                )
                .await;
            let (unread_total, by_thread) = match unread_resp {
                Ok(v) => (
                    v.get("total").and_then(|x| x.as_u64()).unwrap_or(0),
                    v.get("by_thread")
                        .cloned()
                        .unwrap_or(serde_json::Value::Object(Default::default())),
                ),
                Err(_) => (0, serde_json::Value::Object(Default::default())),
            };

            if kind == "root" {
                lead_unread = unread_total;
                lead_unread_by_thread = by_thread;
                continue;
            }

            let state = lane
                .get("state")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let agent = lane
                .get("agent")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let cwd = lane.get("cwd").and_then(|v| v.as_str()).unwrap_or("");
            let sub_status = lane
                .get("sub_status")
                .cloned()
                .unwrap_or(serde_json::Value::Null);

            let latest_resp = self
                .quic_call(
                    "wire_latest_msg",
                    serde_json::json!({ "agent": agent_addr }),
                )
                .await;
            let latest_view = latest_resp
                .ok()
                .as_ref()
                .and_then(|v| v.get("message"))
                .and_then(crate::flow::LatestMsgView::from_json);
            let sub_status_view = crate::flow::SubStatusView::from_json(&sub_status);
            let needs_user_view = self
                .quic_call(
                    "wire_needs_user_pending",
                    serde_json::json!({ "agent": agent_addr }),
                )
                .await
                .ok()
                .as_ref()
                .and_then(|v| v.get("message"))
                .and_then(crate::flow::LatestMsgView::from_json);
            let fsm = crate::flow::derive_flow_state(
                latest_view.as_ref(),
                sub_status_view,
                &agent_addr,
                needs_user_view.as_ref(),
            );

            subs.push(serde_json::json!({
                "name": lane_label,
                "address": format!("agent@{}/{}", repo, lane_label),
                "state": state,
                "agent": agent,
                "cwd": cwd,
                "sub_status": sub_status,
                "unread_wire_count": unread_total,
                "unread_by_thread": by_thread,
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
                "unread_by_thread": lead_unread_by_thread,
            },
            "subs": subs,
        });
        Ok(CallToolResult::success(vec![
            rmcp::model::ContentBlock::text(
                serde_json::to_string_pretty(&result).unwrap_or_default(),
            ),
        ]))
    }
}

#[cfg(test)]
mod local_url_tool_tests {
    use super::*;
    #[test]
    fn lane_url_params_decode_named_actions() {
        let params: LaneUrlParams = serde_json::from_value(serde_json::json!({"action":"set","name":"preview","url":"http://localhost:5173","lane":"demo"})).unwrap();
        assert_eq!(params.lane.as_deref(), Some("demo"));
        assert!(matches!(
            params.operation,
            crate::lane::urls::Operation::Set { label: None, .. }
        ));
        assert!(
            serde_json::from_value::<LaneUrlParams>(
                serde_json::json!({"action":"set","name":"preview"})
            )
            .is_err()
        );
    }
    #[test]
    fn lane_url_tool_is_registered() {
        assert!(VantageMcp::lane_router().has_route("lane_url"));
    }
}
