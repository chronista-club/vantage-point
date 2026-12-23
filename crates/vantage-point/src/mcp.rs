use rmcp::{
    ErrorData as McpError, ServiceExt, handler::server::tool::ToolRouter, model::*,
    schemars::JsonSchema, tool, tool_handler, tool_router, transport::stdio,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

use crate::protocol::RepoMessage;

#[path = "generated/agent_tools.rs"]
mod agent_tools_generated;
use agent_tools_generated::{
    CompleteParams, WireAckParams, WireInboxParams, WireRecvParams, WireSendParams,
};

mod canvas;
mod chain;
mod editor;
mod lane;
mod layout;
mod observation;
mod rpc;

#[cfg(test)]
mod no_resend_tests;

/// Parameters for the restart tool（引数なし）。
///
/// 旧 `open_viewer` は読み手ゼロで撤去した。古い MCP client が `open_viewer` などの未知 key を
/// 送ってきても serde は既定で無視するので、`deny_unknown_fields` は付けない（付けると弾く）。
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct RestartParams {}

#[derive(Debug, Clone)]
pub struct SelfLane {
    pub lane_name: String,
    pub sub_parent: Option<String>,
    pub root_repo: Option<String>,
}

impl SelfLane {
    pub fn detect() -> Self {
        let lead_unresolved = || SelfLane {
            lane_name: crate::repo::lane::ROOT_LANE_NAME.to_string(),
            sub_parent: None,
            root_repo: None,
        };
        let Ok(cwd) = std::env::current_dir() else {
            return lead_unresolved();
        };
        let Ok(config) = crate::config::Config::load() else {
            return lead_unresolved();
        };
        let env_repo = std::env::var("VP_REPO").ok();
        let env_lane = std::env::var("VP_LANE").ok();
        Self::detect_from(&cwd, &config, env_repo.as_deref(), env_lane.as_deref())
    }

    pub fn detect_from(
        cwd: &std::path::Path,
        config: &crate::config::Config,
        env_repo: Option<&str>,
        env_lane: Option<&str>,
    ) -> Self {
        if let Some((sub_name, repo_root)) = detect_repo_local_sub(cwd)
            && let Some(p) = config
                .repos
                .iter()
                .find(|p| std::path::Path::new(&p.path) == repo_root.as_path())
        {
            return SelfLane {
                lane_name: sub_name,
                sub_parent: Some(p.name.clone()),
                root_repo: None,
            };
        }
        if let Some(repo) = crate::resolve::match_repo_name_for_path(
            &crate::config::Config::normalize_path(cwd),
            config,
        ) {
            return SelfLane {
                lane_name: crate::repo::lane::ROOT_LANE_NAME.to_string(),
                sub_parent: None,
                root_repo: Some(repo),
            };
        }
        if let Some(repo_name) = env_repo.map(str::trim).filter(|s| !s.is_empty())
            && (repo_name == crate::resolve::WORLD_REPO_NAME
                || config.repos.iter().any(|p| p.name == repo_name))
        {
            let lane = env_lane
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(crate::repo::lane::ROOT_LANE_NAME);
            if lane == crate::repo::lane::ROOT_LANE_NAME
                || vp_paths::LEGACY_ROOT_LANE_NAMES.contains(&lane)
            {
                return SelfLane {
                    lane_name: crate::repo::lane::ROOT_LANE_NAME.to_string(),
                    sub_parent: None,
                    root_repo: Some(repo_name.to_string()),
                };
            } else {
                return SelfLane {
                    lane_name: lane.to_string(),
                    sub_parent: Some(repo_name.to_string()),
                    root_repo: None,
                };
            }
        }
        SelfLane {
            lane_name: crate::repo::lane::ROOT_LANE_NAME.to_string(),
            sub_parent: None,
            root_repo: None,
        }
    }

    // 接続先 repo に identity の正規化を任せると、誤接続時に別の agent を名乗ってしまう。
    pub fn from_address(&self) -> Result<String, McpError> {
        match &self.sub_parent {
            Some(parent) => Ok(format!("agent@{}/{}", parent, self.lane_name)),
            None => match &self.root_repo {
                Some(repo) => Ok(format!("agent@{}", repo)),
                None => Err(McpError::invalid_params(
                    "wire identity を解決できません: 現在の作業ディレクトリがどの登録 repo 配下にもありません。`vp repos add <path>` で登録してから wire を使ってください (誤 identity 送信を防ぐ fail-closed)。".to_string(),
                    None,
                )),
            },
        }
    }
}

fn detect_repo_local_sub(cwd: &std::path::Path) -> Option<(String, std::path::PathBuf)> {
    for ancestor in cwd.ancestors() {
        let parent = ancestor.parent()?;
        let grandparent = parent.parent()?;
        if parent.file_name().and_then(|n| n.to_str()) == Some("lanes")
            && grandparent.file_name().and_then(|n| n.to_str()) == Some(".vp")
        {
            let sub_name = ancestor.file_name()?.to_str()?.to_string();
            if sub_name.starts_with('.') || sub_name.is_empty() {
                return None;
            }
            let repo_root = grandparent.parent()?.to_path_buf();
            return Some((sub_name, repo_root));
        }
    }
    None
}

pub struct VantageMcp {
    #[cfg(test)]
    test_quic_addr: Option<String>,
    process_connection: Arc<Mutex<rpc::ConnectionCache>>,
    link_connection: Arc<Mutex<rpc::ConnectionCache>>,
    repo_path: Arc<String>,
    self_lane: SelfLane,
    tool_router: ToolRouter<Self>,
}

impl Clone for VantageMcp {
    fn clone(&self) -> Self {
        Self {
            #[cfg(test)]
            test_quic_addr: self.test_quic_addr.clone(),
            process_connection: self.process_connection.clone(),
            link_connection: self.link_connection.clone(),
            repo_path: self.repo_path.clone(),
            self_lane: self.self_lane.clone(),
            tool_router: Self::tool_router()
                + Self::agent_tool_router()
                + Self::canvas_router()
                + Self::editor_router()
                + Self::lane_router()
                + Self::layout_router()
                + Self::chain_router()
                + Self::observation_router(),
        }
    }
}

#[tool_router]
impl VantageMcp {
    pub fn new(repo_path: String) -> Self {
        Self {
            #[cfg(test)]
            test_quic_addr: None,
            process_connection: Arc::new(Mutex::new(rpc::ConnectionCache::default())),
            link_connection: Arc::new(Mutex::new(rpc::ConnectionCache::default())),
            repo_path: Arc::new(repo_path),
            self_lane: SelfLane::detect(),
            tool_router: Self::tool_router()
                + Self::agent_tool_router()
                + Self::canvas_router()
                + Self::editor_router()
                + Self::lane_router()
                + Self::layout_router()
                + Self::chain_router()
                + Self::observation_router(),
        }
    }

    async fn get_quic_channel(&self) -> Result<rpc::Channel, McpError> {
        let addr = quic_addr(crate::cli::daemon_port());
        #[cfg(test)]
        let addr = self.test_quic_addr.clone().unwrap_or(addr);
        // wire_recv の outer timeout（最大 35s）より内部 timeout を長く取る。
        self.process_connection
            .lock()
            .await
            .get(
                &addr,
                "repo-proxy",
                &self.repo_path,
                Duration::from_secs(60),
            )
            .await
    }

    async fn quic_call(
        &self,
        method: &str,
        payload: serde_json::Value,
    ) -> Result<serde_json::Value, McpError> {
        self.quic_call_with_timeout(method, payload, std::time::Duration::from_secs(5))
            .await
    }

    // timeout や request error は成否不明なので再送しない。旧 server の error payload も失敗として読む。
    async fn quic_call_with_timeout(
        &self,
        method: &str,
        payload: serde_json::Value,
        timeout: std::time::Duration,
    ) -> Result<serde_json::Value, McpError> {
        use crate::trace_log::{TraceEntry, new_trace_id, write_trace};

        let tid = new_trace_id();
        let start = std::time::Instant::now();
        write_trace(
            &TraceEntry::new(
                "quic",
                &tid,
                "request",
                "INFO",
                format!("process.{}", method),
            )
            .with_data(payload.clone()),
        );

        let channel = self.get_quic_channel().await?;
        let resp = match rpc::request_once(channel, "process", method, &payload, timeout).await {
            Ok(resp) => resp,
            Err(error) => {
                write_trace(
                    &TraceEntry::new(
                        "quic",
                        &tid,
                        "response",
                        "ERROR",
                        format!("process.{} error: {}", method, error.message),
                    )
                    .with_elapsed(start.elapsed().as_millis() as u64),
                );
                return Err(error);
            }
        };

        if let Some(err_msg) = rpc_response_error(&resp) {
            write_trace(
                &TraceEntry::new(
                    "quic",
                    &tid,
                    "response",
                    "ERROR",
                    format!("process.{} error: {}", method, err_msg),
                )
                .with_elapsed(start.elapsed().as_millis() as u64),
            );
            return Err(McpError::internal_error(
                format!("process.{}: {}", method, err_msg),
                None,
            ));
        }

        write_trace(
            &TraceEntry::new(
                "quic",
                &tid,
                "response",
                "INFO",
                format!("process.{} OK", method),
            )
            .with_elapsed(start.elapsed().as_millis() as u64),
        );
        Ok(resp)
    }

    async fn process_call(
        &self,
        method: &str,
        msg: &RepoMessage,
    ) -> Result<serde_json::Value, McpError> {
        let payload = serde_json::to_value(msg)
            .map_err(|e| McpError::internal_error(format!("Serialize error: {}", e), None))?;
        self.quic_call(method, payload).await
    }

    async fn flow_rollback_sub(&self, repo_name: &str, sub_name: &str) -> Result<(), String> {
        let address = crate::repo::lane::LaneAddress::new(repo_name, sub_name).canonical();
        let payload = serde_json::json!({ "address": address, "cleanup": true });
        match self
            .quic_call_with_timeout("lane_delete", payload, Duration::from_secs(30))
            .await
        {
            Ok(_) => Ok(()),
            Err(e) if e.to_string().contains("Lane not found") => Ok(()),
            Err(e) => Err(format!("rollback lane_delete 失敗: {}", e)),
        }
    }

    /// Restart the Vantage Point Process
    ///
    /// This tool restarts the Process process while preserving session state.
    /// Useful after rebuilding the binary.
    /// HTTP ベースのプロセス管理のため QUIC は使わない。
    #[tool(
        description = "Restart the Vantage Point Process. Session state is preserved. Returns when Process is ready."
    )]
    async fn restart(
        &self,
        rmcp::handler::server::wrapper::Parameters(_params): rmcp::handler::server::wrapper::Parameters<RestartParams>,
    ) -> Result<CallToolResult, McpError> {
        let config = crate::config::Config::load().ok();
        let repo_name = match &config {
            Some(c) => crate::resolve::repo_name_from_path(self.repo_path.as_str(), c),
            None => std::path::Path::new(self.repo_path.as_str())
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown")
                .to_string(),
        };

        // restart は停止猶予と起動確認を含むため、通常 RPC より長い timeout を設ける。
        let client = tokio::time::timeout(
            Duration::from_secs(45),
            crate::daemon::client::DaemonControlClient::connect(crate::cli::daemon_port(), 3),
        )
        .await
        .map_err(|_| McpError::internal_error("Daemon restart 接続 timeout (45s)", None))?
        .map_err(|e| {
            McpError::internal_error(format!("Daemon restart に到達できません: {}", e), None)
        })?;

        let result =
            tokio::time::timeout(Duration::from_secs(45), client.repos_restart(&repo_name))
                .await
                .map_err(|_| McpError::internal_error("Daemon restart timeout (45s)", None))?
                .map_err(|e| {
                    McpError::internal_error(format!("Daemon restart 失敗: {}", e), None)
                })?;

        *self.process_connection.lock().await = rpc::ConnectionCache::default();

        Ok(CallToolResult::success(vec![
            rmcp::model::ContentBlock::text(format!(
                "Process '{}' を Daemon restart で再起動: {}",
                repo_name, result
            )),
        ]))
    }

    async fn wire_recv_impl(&self, params: WireRecvParams) -> Result<CallToolResult, McpError> {
        let timeout = params.timeout.unwrap_or(5).min(30);
        let agent = resolve_mcp_query_agent(&self.self_lane, params.agent_id.as_deref())?;
        let payload = serde_json::json!({
            "agent": agent,
            "timeout": timeout,
        });
        // server 側が最大 `timeout` 秒ブロックするので、 outer timeout は +5s 余裕を持たせる
        // (msg_recv と同じ理由 — VP-163)
        let resp = self
            .quic_call_with_timeout(
                "wire_recv",
                payload,
                std::time::Duration::from_secs(timeout + 5),
            )
            .await?;
        Ok(CallToolResult::success(vec![
            rmcp::model::ContentBlock::text(
                serde_json::to_string_pretty(&resp).unwrap_or_else(|_| "null".to_string()),
            ),
        ]))
    }

    async fn wire_inbox_impl(&self, params: WireInboxParams) -> Result<CallToolResult, McpError> {
        let agent = resolve_mcp_query_agent(&self.self_lane, params.agent_id.as_deref())?;
        let payload = serde_json::json!({
            "agent": agent,
        });
        let resp = self.quic_call("wire_unread_count", payload).await?;
        Ok(CallToolResult::success(vec![
            rmcp::model::ContentBlock::text(
                serde_json::to_string_pretty(&resp).unwrap_or_else(|_| "null".to_string()),
            ),
        ]))
    }

    async fn wire_ack_impl(&self, params: WireAckParams) -> Result<CallToolResult, McpError> {
        let agent = resolve_mcp_query_agent(&self.self_lane, params.agent_id.as_deref())?;
        let payload = serde_json::json!({
            "agent": agent,
            "message_id": params.message_id,
        });
        let resp = self.quic_call("wire_ack", payload).await?;
        Ok(CallToolResult::success(vec![
            rmcp::model::ContentBlock::text(
                serde_json::to_string_pretty(&resp).unwrap_or_else(|_| "null".to_string()),
            ),
        ]))
    }

    async fn complete_impl(&self, params: CompleteParams) -> Result<CallToolResult, McpError> {
        let kind = params.outcome.trim().to_lowercase();
        let outcome = match kind.as_str() {
            "done" => serde_json::json!({ "kind": "done", "result": params.result }),
            "failed" => serde_json::json!({ "kind": "failed", "reason": params.result }),
            "needs_input" | "needsinput" => {
                serde_json::json!({ "kind": "needsinput", "question": params.result })
            }
            other => {
                return Err(McpError::invalid_params(
                    format!("outcome は 'done' / 'failed' / 'needs_input' のみ (got: {other})"),
                    None,
                ));
            }
        };
        let payload = serde_json::json!({ "id": params.id, "outcome": outcome });
        let resp = self.quic_call("complete", payload).await?;
        Ok(CallToolResult::success(vec![
            rmcp::model::ContentBlock::text(
                serde_json::to_string_pretty(&resp).unwrap_or_else(|_| "completed".to_string()),
            ),
        ]))
    }

    async fn wire_send_impl(&self, params: WireSendParams) -> Result<CallToolResult, McpError> {
        let from = resolve_mcp_query_agent(&self.self_lane, params.from.as_deref())?;
        let body = prepare_mcp_wire_body(params.body)?;
        let payload = serde_json::json!({
            "from": from,
            "to": params.to,
            "body": body,
            "reply_to": params.reply_to,
        });
        let resp = self.quic_call("wire_send", payload).await?;
        Ok(CallToolResult::success(vec![
            rmcp::model::ContentBlock::text(
                serde_json::to_string_pretty(&resp)
                    .unwrap_or_else(|_| "wire message sent".to_string()),
            ),
        ]))
    }
}

pub(crate) fn resolve_mcp_query_agent(
    self_lane: &SelfLane,
    agent_id: Option<&str>,
) -> Result<String, McpError> {
    let explicit = agent_id.map(str::trim).filter(|s| !s.is_empty());
    match explicit {
        None | Some("agent") => self_lane.from_address(),
        Some(raw) => {
            if raw == "vp-cli"
                || raw.chars().any(char::is_whitespace)
                || raw.starts_with('/')
                || raw.ends_with('/')
                || raw.starts_with('@')
                || raw.ends_with('@')
                || raw.contains("//")
                || raw.contains("@/")
                || raw.matches('@').count() > 1
            {
                return Err(McpError::invalid_params(
                    format!("不正な agent_id です: '{raw}'"),
                    None,
                ));
            }
            let canonical =
                crate::capability::wiremsg_store::WireMessage::canonicalize_query_agent(raw);
            if canonical.is_empty()
                || canonical == "agent"
                || canonical == "vp-cli"
                || canonical.ends_with('@')
                || canonical.ends_with('/')
            {
                return Err(McpError::invalid_params(
                    format!("不正な agent_id です: '{raw}'"),
                    None,
                ));
            }
            Ok(canonical)
        }
    }
}

pub(crate) fn prepare_mcp_wire_body(raw: serde_json::Value) -> Result<serde_json::Value, McpError> {
    let mut body = crate::daemon::wire_ops::coerce_wire_body(Some(raw))
        .map_err(|e| McpError::invalid_params(e, None))?;
    if let Some(obj) = body.as_object_mut() {
        obj.entry("category")
            .or_insert_with(|| serde_json::Value::String("command".to_string()));
    }
    Ok(body)
}

// 既定の tool_handler は手書き router しか使わないため、生成 router を合成した field を指定する。
#[tool_handler(router = self.tool_router)]
impl rmcp::ServerHandler for VantageMcp {
    fn get_info(&self) -> ServerConfig {
        // ServerConfig は non_exhaustive のため、struct literal でなく Default から field を設定する。
        let mut info = ServerConfig::default();
        info.instructions = Some(
            "Vantage Point Process - Pin rich content (markdown, HTML, images, browser URLs) to the board (Board). \
             Use 'capture_window' to take a PNG screenshot of the GUI window (viewable with Read tool), \
             'show' to pin content to the board, 'clear' to clear the board, \
             and 'restart' to restart the Process.\n\n\
             When using 'show', prefer content_type='markdown' as the default format. \
             Markdown renders well on the board and is easy to read. \
             Use content_type='html' only when you need precise visual layout (dashboards, diagrams with colors, interactive elements), \
             and content_type='browser' (or 'url') to preview an http(s) URL or local dev server inside the board's Browser WebView.".into()
        );
        info.capabilities = ServerCapabilities::builder().enable_tools().build();
        info
    }
}

#[cfg(test)]
fn sub_parent_path(self_lane: &SelfLane, config: &crate::config::Config) -> Option<String> {
    let parent_name = self_lane.sub_parent.as_ref()?;
    config
        .repos
        .iter()
        .find(|p| &p.name == parent_name)
        .map(|p| p.path.clone())
}

fn target_repo_path(self_lane: &SelfLane, config: &crate::config::Config) -> Option<String> {
    let repo_name = self_lane
        .sub_parent
        .as_ref()
        .or(self_lane.root_repo.as_ref())?;
    if repo_name == crate::resolve::WORLD_REPO_NAME {
        return Some(crate::resolve::world_dir());
    }
    config
        .repos
        .iter()
        .find(|p| &p.name == repo_name)
        .map(|p| p.path.clone())
}

async fn resolve_repo_path() -> String {
    let self_lane = SelfLane::detect();
    let configured_path = crate::config::Config::load()
        .ok()
        .as_ref()
        .and_then(|c| target_repo_path(&self_lane, c));
    let info = match &configured_path {
        Some(repo_path) => crate::discovery::find_by_repo(repo_path).await,
        None => crate::discovery::find_for_cwd().await,
    };
    if let Some(info) = info {
        return info.repo_dir;
    }
    if let Some(repo_path) = configured_path {
        return crate::config::Config::normalize_path(std::path::Path::new(&repo_path));
    }
    std::env::current_dir()
        .ok()
        .map(|p| crate::config::Config::normalize_path(&p))
        .unwrap_or_default()
}

impl VantageMcp {
    async fn get_link_channel(&self) -> Result<rpc::Channel, McpError> {
        let addr = quic_addr(crate::cli::daemon_port());
        #[cfg(test)]
        let addr = self.test_quic_addr.clone().unwrap_or(addr);
        self.link_connection
            .lock()
            .await
            .get(&addr, "link", &self.repo_path, Duration::from_secs(10))
            .await
    }

    pub(crate) async fn link_call(
        &self,
        method: &str,
        payload: serde_json::Value,
    ) -> Result<serde_json::Value, McpError> {
        let channel = self.get_link_channel().await?;
        let resp =
            rpc::request_once(channel, "link", method, &payload, Duration::from_secs(5)).await?;
        if let Some(error) = rpc_response_error(&resp) {
            return Err(McpError::internal_error(
                format!("link.{method}: {error}"),
                None,
            ));
        }
        Ok(resp)
    }
}

fn quic_addr(http_port: u16) -> String {
    format!(
        "[::1]:{}",
        http_port + crate::repo::unison_server::QUIC_PORT_OFFSET
    )
}

async fn connect_quic(addr: &str) -> Result<Arc<rpc::Connection>, McpError> {
    let transport = unison::network::quic::QuicClient::builder()
        .trust_anchors(unison::network::TrustAnchors::SkipVerification)
        .build()
        .map_err(|e| McpError::internal_error(format!("Unison client error: {}", e), None))?;
    let client = Arc::new(rpc::Connection(Arc::new(unison::ProtocolClient::new(
        transport,
    ))));
    client.0.connect(addr).await.map_err(|e| {
        McpError::internal_error(format!("Unison connect error ({}): {}", addr, e), None)
    })?;
    Ok(client)
}

pub async fn run_mcp_server() -> anyhow::Result<()> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    crate::trace_log::init_log_file();

    let repo_path = resolve_repo_path().await;

    let service = VantageMcp::new(repo_path)
        .serve(stdio())
        .await
        .map_err(|e| anyhow::anyhow!("Failed to start MCP server: {}", e))?;

    service.waiting().await?;

    Ok(())
}

// 旧 server は失敗を成功 frame 内の単一 error key として返すため、互換用に識別する。
fn rpc_response_error(resp: &serde_json::Value) -> Option<&str> {
    let obj = resp.as_object()?;
    if obj.len() != 1 {
        return None;
    }
    obj.get("error")?.as_str()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_params_ignore_legacy_open_viewer() {
        let parsed: Result<RestartParams, _> =
            serde_json::from_value(serde_json::json!({ "open_viewer": true }));
        assert!(parsed.is_ok(), "未知 key は無視される: {parsed:?}");
        let parsed: Result<RestartParams, _> = serde_json::from_value(serde_json::json!({}));
        assert!(parsed.is_ok());
    }

    #[test]
    fn agent_tool_router_merges_wire_family() {
        let router = VantageMcp::tool_router()
            + VantageMcp::agent_tool_router()
            + VantageMcp::canvas_router()
            + VantageMcp::lane_router();
        for name in [
            "wire_send",
            "wire_recv",
            "wire_thread",
            "wire_inbox",
            "wire_ack",
            "delegate",
            "complete",
            "respond",
        ] {
            assert!(
                router.has_route(name),
                "生成 tool {name} が登録されていない"
            );
        }
        assert!(
            router.has_route("restart"),
            "手書き tool restart が失われた"
        );
        for name in ["show", "clear", "capture_window", "update", "read_board"] {
            assert!(
                router.has_route(name),
                "canvas family tool {name} が合成 router に無い"
            );
        }
        assert!(
            (router.clone() + VantageMcp::chain_router()).has_route("chain"),
            "chain tool が合成 router に無い"
        );
        for name in ["switch_lane", "flow_handoff", "list_lanes"] {
            assert!(
                router.has_route(name),
                "lane family tool {name} が合成 router に無い"
            );
        }
    }

    #[test]
    fn test_self_lane_from_address() {
        let main = SelfLane {
            lane_name: crate::repo::lane::ROOT_LANE_NAME.to_string(),
            sub_parent: None,
            root_repo: Some("vantage-point".to_string()),
        };
        assert_eq!(main.from_address().unwrap(), "agent@vantage-point");

        let sub = SelfLane {
            lane_name: "chore".to_string(),
            sub_parent: Some("vantage-point".to_string()),
            root_repo: None,
        };
        assert_eq!(sub.from_address().unwrap(), "agent@vantage-point/chore");

        let unresolved = SelfLane {
            lane_name: crate::repo::lane::ROOT_LANE_NAME.to_string(),
            sub_parent: None,
            root_repo: None,
        };
        assert!(
            unresolved.from_address().is_err(),
            "repo 未解決 root は fail-closed"
        );
    }

    #[test]
    fn detect_pl_sub_finds_sub_dir_itself() {
        use std::path::{Path, PathBuf};
        let cwd = Path::new("/Users/makoto/repos/creo-memories/.vp/lanes/or-integration");
        let result = detect_repo_local_sub(cwd);
        assert_eq!(
            result,
            Some((
                "or-integration".to_string(),
                PathBuf::from("/Users/makoto/repos/creo-memories"),
            ))
        );
    }

    #[test]
    fn detect_pl_sub_finds_sub_from_nested_subdir() {
        use std::path::{Path, PathBuf};
        let cwd =
            Path::new("/Users/makoto/repos/creo-memories/.vp/lanes/or-integration/apps/server/src");
        let result = detect_repo_local_sub(cwd);
        assert_eq!(
            result,
            Some((
                "or-integration".to_string(),
                PathBuf::from("/Users/makoto/repos/creo-memories"),
            ))
        );
    }

    #[test]
    fn detect_pl_sub_returns_none_for_plain_repo_cwd() {
        let cwd = std::path::Path::new("/Users/makoto/repos/creo-memories");
        assert_eq!(detect_repo_local_sub(cwd), None);
    }

    #[test]
    fn detect_pl_sub_returns_none_for_random_path() {
        let cwd = std::path::Path::new("/tmp/random/dir");
        assert_eq!(detect_repo_local_sub(cwd), None);
    }

    #[test]
    fn detect_pl_sub_ignores_lanes_without_vp_grandparent() {
        let cwd = std::path::Path::new("/foo/lanes/bar");
        assert_eq!(detect_repo_local_sub(cwd), None);
    }

    #[test]
    fn detect_pl_sub_ignores_dotfile_sub_names() {
        let cwd = std::path::Path::new("/repo/.vp/lanes/.hidden");
        assert_eq!(detect_repo_local_sub(cwd), None);
    }

    #[test]
    fn detect_pl_sub_innermost_wins_for_nested_vp_lanes() {
        use std::path::{Path, PathBuf};
        let cwd = Path::new("/outer/.vp/lanes/A/.vp/lanes/B");
        let result = detect_repo_local_sub(cwd);
        assert_eq!(
            result,
            Some(("B".to_string(), PathBuf::from("/outer/.vp/lanes/A")))
        );
    }

    #[test]
    fn test_quic_addr_format() {
        assert_eq!(quic_addr(33003), "[::1]:33003");
        assert_eq!(quic_addr(33000), "[::1]:33000");
    }

    #[test]
    fn test_sub_parent_path_resolution() {
        use crate::config::{Config, RepoConfig};
        let mut cfg = Config::default();
        cfg.repos.push(RepoConfig {
            name: "vantage-point".to_string(),
            path: "/Users/x/repos/vantage-point".to_string(),
            enabled: true,
            atlas: None,
        });

        let sub = SelfLane {
            lane_name: "chore".to_string(),
            sub_parent: Some("vantage-point".to_string()),
            root_repo: None,
        };
        assert_eq!(
            sub_parent_path(&sub, &cfg).as_deref(),
            Some("/Users/x/repos/vantage-point")
        );

        let main = SelfLane {
            lane_name: crate::repo::lane::ROOT_LANE_NAME.to_string(),
            sub_parent: None,
            root_repo: None,
        };
        assert_eq!(sub_parent_path(&main, &cfg), None);

        let unknown = SelfLane {
            lane_name: "x".to_string(),
            sub_parent: Some("not-in-config".to_string()),
            root_repo: None,
        };
        assert_eq!(sub_parent_path(&unknown, &cfg), None);
    }

    #[test]
    fn world_mcp_identity_uses_builtin_path_even_from_plugin_cwd() {
        let config = crate::config::Config::default();
        let lane = SelfLane::detect_from(
            std::path::Path::new("/tmp/engine-plugin"),
            &config,
            Some("world"),
            Some("lead"),
        );
        assert_eq!(lane.from_address().ok().as_deref(), Some("agent@world"));
        assert_eq!(
            target_repo_path(&lane, &config).as_deref(),
            Some(crate::resolve::world_dir().as_str())
        );
        let by_cwd = SelfLane::detect_from(&vp_paths::vp_config_dir(), &config, None, None);
        assert_eq!(by_cwd.from_address().ok().as_deref(), Some("agent@world"));
    }

    #[test]
    fn test_self_lane_detect_with_env_fallback() {
        use crate::config::{Config, RepoConfig};
        use std::path::Path;
        let mut cfg = Config::default();
        cfg.repos.push(RepoConfig {
            name: "go-fast-packing".to_string(),
            path: "/Users/x/repos/go-fast-packing".to_string(),
            enabled: true,
            atlas: None,
        });
        cfg.repos.push(RepoConfig {
            name: "vantage-point".to_string(),
            path: "/Users/x/repos/vantage-point".to_string(),
            enabled: true,
            atlas: None,
        });

        let plugin_cwd = Path::new("/Users/x/.gemini/config/plugins/vantage-point");
        let lane = SelfLane::detect_from(plugin_cwd, &cfg, Some("go-fast-packing"), Some("lead"));
        assert_eq!(lane.lane_name, crate::repo::lane::ROOT_LANE_NAME);
        assert_eq!(lane.sub_parent, None);
        assert_eq!(lane.root_repo.as_deref(), Some("go-fast-packing"));
        assert_eq!(
            target_repo_path(&lane, &cfg).as_deref(),
            Some("/Users/x/repos/go-fast-packing")
        );

        let sub_lane =
            SelfLane::detect_from(plugin_cwd, &cfg, Some("go-fast-packing"), Some("cad"));
        assert_eq!(sub_lane.lane_name, "cad");
        assert_eq!(sub_lane.sub_parent.as_deref(), Some("go-fast-packing"));
        assert_eq!(sub_lane.root_repo, None);
        assert_eq!(
            target_repo_path(&sub_lane, &cfg).as_deref(),
            Some("/Users/x/repos/go-fast-packing")
        );

        let repo_cwd = Path::new("/Users/x/repos/vantage-point");
        let by_cwd = SelfLane::detect_from(repo_cwd, &cfg, Some("go-fast-packing"), Some("cad"));
        assert_eq!(by_cwd.lane_name, crate::repo::lane::ROOT_LANE_NAME);
        assert_eq!(by_cwd.sub_parent, None);
        assert_eq!(by_cwd.root_repo.as_deref(), Some("vantage-point"));

        let unknown_env =
            SelfLane::detect_from(plugin_cwd, &cfg, Some("not-registered"), Some("lead"));
        assert_eq!(unknown_env.sub_parent, None);
        assert_eq!(unknown_env.root_repo, None);
        assert_eq!(target_repo_path(&unknown_env, &cfg), None);
    }

    #[test]
    fn test_rpc_response_error_detection() {
        assert_eq!(
            rpc_response_error(
                &serde_json::json!({"error": "自分自身('agent')への送信はできません"})
            ),
            Some("自分自身('agent')への送信はできません")
        );
        assert_eq!(
            rpc_response_error(&serde_json::json!({"error": "不明なメソッド: process.foo"})),
            Some("不明なメソッド: process.foo")
        );

        assert_eq!(
            rpc_response_error(&serde_json::json!({"status": "ok", "id": "x"})),
            None
        );
        assert_eq!(
            rpc_response_error(&serde_json::json!({"message": null, "reason": "timeout"})),
            None
        );
        assert_eq!(
            rpc_response_error(&serde_json::json!({"message": {"id": "x"}})),
            None
        );

        assert_eq!(
            rpc_response_error(&serde_json::json!({"error": "x", "to": "agent"})),
            None
        );

        assert_eq!(rpc_response_error(&serde_json::json!({"error": 42})), None);
        assert_eq!(
            rpc_response_error(&serde_json::json!({"error": {"nested": true}})),
            None
        );
        assert_eq!(
            rpc_response_error(&serde_json::json!("just a string")),
            None
        );
        assert_eq!(rpc_response_error(&serde_json::json!(null)), None);
        assert_eq!(rpc_response_error(&serde_json::json!([1, 2, 3])), None);
        assert_eq!(rpc_response_error(&serde_json::json!({})), None);
    }

    #[test]
    fn prepare_mcp_wire_body_wraps_string_and_injects_default_command_category() {
        let from_plain = prepare_mcp_wire_body(serde_json::json!("PR #1295 ready")).expect("plain");
        assert_eq!(
            from_plain,
            serde_json::json!({"message": "PR #1295 ready", "category": "command"})
        );

        let from_str_obj =
            prepare_mcp_wire_body(serde_json::json!("{\"kind\":\"ready\"}")).expect("str obj");
        assert_eq!(
            from_str_obj,
            serde_json::json!({"kind": "complete", "category": "command"})
        );
        let promoted_completion = prepare_mcp_wire_body(serde_json::json!({
            "kind": "completion",
            "category": "event"
        }))
        .expect("promoted completion");
        assert_eq!(
            promoted_completion,
            serde_json::json!({"kind": "complete", "category": "command"})
        );
        let quiet_ack = prepare_mcp_wire_body(serde_json::json!({
            "kind": "ack",
            "category": "event"
        }))
        .expect("quiet ack");
        assert_eq!(
            quiet_ack,
            serde_json::json!({"kind": "ack", "category": "event"})
        );
        let null_category = prepare_mcp_wire_body(serde_json::json!({
            "category": null,
            "message": "done"
        }))
        .expect("null category defaults to command");
        assert_eq!(
            null_category,
            serde_json::json!({"message": "done", "category": "command"})
        );

        let explicit_event =
            prepare_mcp_wire_body(serde_json::json!({"message": "fyi", "category": "event"}))
                .expect("event");
        assert_eq!(
            explicit_event,
            serde_json::json!({"message": "fyi", "category": "event"})
        );
        let str_event = prepare_mcp_wire_body(serde_json::json!(
            "{\"message\":\"fyi\",\"category\":\"event\"}"
        ))
        .expect("str event");
        assert_eq!(
            str_event,
            serde_json::json!({"message": "fyi", "category": "event"})
        );
        assert!(prepare_mcp_wire_body(serde_json::json!("[1, 2]")).is_err());
    }

    #[test]
    fn resolve_mcp_query_agent_is_symmetric_and_preserves_sublane_and_fail_closed() {
        let lead = SelfLane {
            lane_name: crate::repo::lane::ROOT_LANE_NAME.to_string(),
            sub_parent: None,
            root_repo: Some("creo-memories".to_string()),
        };
        let sub = SelfLane {
            lane_name: "purge-worker".to_string(),
            sub_parent: Some("creo-memories".to_string()),
            root_repo: None,
        };
        let unresolved = SelfLane {
            lane_name: crate::repo::lane::ROOT_LANE_NAME.to_string(),
            sub_parent: None,
            root_repo: None,
        };

        for omitted in [None, Some(""), Some("   "), Some("agent")] {
            assert_eq!(
                resolve_mcp_query_agent(&lead, omitted).expect("lead self"),
                "agent@creo-memories"
            );
            assert_eq!(
                resolve_mcp_query_agent(&sub, omitted).expect("sub self"),
                "agent@creo-memories/purge-worker"
            );
            assert!(
                resolve_mcp_query_agent(&unresolved, omitted).is_err(),
                "未登録 cwd で {omitted:?} は fail-closed であるべき"
            );
        }

        for alias in [
            "creo-memories",
            "agent@creo-memories",
            "creo-memories/lane/lead",
        ] {
            assert_eq!(
                resolve_mcp_query_agent(&unresolved, Some(alias)).expect("explicit lead"),
                "agent@creo-memories"
            );
        }
        assert_eq!(
            resolve_mcp_query_agent(&unresolved, Some("creo-memories/lane/purge-worker"))
                .expect("explicit sub"),
            "agent@creo-memories/purge-worker"
        );

        for invalid in [
            "vp-cli",
            "/bad",
            "bad/",
            "@bad",
            "bad@",
            "a//b",
            "agent@/lead",
            "a@b@c",
            "creo-memories /lead",
            "foo bar",
        ] {
            assert!(
                resolve_mcp_query_agent(&lead, Some(invalid)).is_err(),
                "invalid agent_id should error: {invalid}"
            );
        }
    }
}
