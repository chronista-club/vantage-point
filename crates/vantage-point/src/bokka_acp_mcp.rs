//! `vp bokka acp` Stage 3 — ローカル Tool Calling 向け MCP クライアント管理モジュール。
//!
//! - ACP `NewSessionRequest.mcp_servers` / `LoadSessionRequest.mcp_servers` の
//!   `McpServer::Stdio` に `rmcp` の `TokioChildProcess` クライアントで接続する。
//! - 非 Stdio（HTTP / SSE 等）は `tracing::warn!` でスキップする。
//! - **stdout 汚染厳禁**: 子プロセスの `stderr` は `Stdio::piped()` で受け取り
//!   `tracing::debug!` へ流す（親 `vp bokka acp` の stdout を絶対に汚さない）。
//! - **ゾンビ防止**: `Command::kill_on_drop(true)` を必須設定し、`shutdown()` で
//!   `RunningService::cancel()` を呼ぶ。
//! - **耐障害**: 接続・`list_all_tools` は 15 秒タイムアウト。1 サーバーの失敗で
//!   セッション作成を落とさず warn ログでスキップする。
//! - **安全境界**: `is_tool_read_only` は安全側倒し（明示 `read_only_hint == Some(true)` かつ
//!   非破壊、または厳格な読み取り系 allowlist かつ破壊的語彙なしのみ `true`）。

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::v1::schema::{McpServer, McpServerStdio, ToolKind};
use async_trait::async_trait;
use rmcp::RoleClient;
use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock, Tool};
use rmcp::service::{Peer, RunningService, ServiceExt as _};
use rmcp::transport::TokioChildProcess;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt as _, BufReader};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

/// MCP サーバー接続および `list_all_tools` のタイムアウト。
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// 単一ツール実行のタイムアウト。
pub const CALL_TIMEOUT: Duration = Duration::from_secs(60);
/// ツール実行結果の最大バイト長（UTF-8 文字境界安全に切り詰める）。
pub const MAX_TOOL_OUTPUT_BYTES: usize = 16 * 1024;
/// OpenAI function name の最大文字数（`[a-zA-Z0-9_-]{1,64}`）。
pub const MAX_FUNCTION_NAME_LEN: usize = 64;
/// `shutdown()` 時のグレースフル終了待ち上限。
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
/// 子プロセス stderr の 1 行最大長（メモリ膨張防止）。
const MAX_STDERR_LINE_BYTES: usize = 4 * 1024;

const TRUNCATION_SUFFIX: &str = "\n…(出力を16KiBで切り詰めました)";

/// `annotations` が無い（またはヒントが未指定）場合に自動実行を許可する読み取り系プレフィックス。
const READ_ONLY_PREFIXES: &[&str] = &["read_", "get_", "list_", "search_", "find_", "inspect_"];

/// `annotations` が無い場合に自動実行を許可する読み取り系完全一致名。
const READ_ONLY_EXACT_NAMES: &[&str] = &[
    "status",
    "health",
    "briefing",
    "wire_recv",
    "wire_inbox",
    "wire_thread",
    "observation_list",
    "observation_read",
    "observation_inspect",
    "layout_get",
    "layout_history",
    "list_lanes",
    "flow_progress",
    "read_board",
];

/// 安全境界で読み取り系名と併存した場合でも要承認に倒す破壊的・変更系語彙。
const DESTRUCTIVE_VOCAB: &[&str] = &[
    "write",
    "edit",
    "update",
    "patch",
    "delete",
    "remove",
    "rm",
    "del",
    "drop",
    "create",
    "add",
    "new",
    "set",
    "put",
    "post",
    "send",
    "exec",
    "execute",
    "run",
    "kill",
    "stop",
    "start",
    "restart",
    "reset",
    "clear",
    "purge",
    "truncate",
    "overwrite",
    "replace",
    "modify",
    "mutate",
    "apply",
    "commit",
    "push",
    "merge",
    "deploy",
    "install",
    "uninstall",
    "chmod",
    "chown",
    "rename",
    "move",
    "mv",
    "copy",
    "cp",
    "save",
    "append",
    "insert",
    "upsert",
    "destroy",
    "wipe",
    "format",
    "lock",
    "unlock",
    "ack",
    "complete",
    "close",
    "reopen",
    "cancel",
    "delegate",
    "handoff",
    "respond",
    "reply",
    "forget",
    "supersede",
    "propose",
    "accept",
    "reject",
    "revert",
    "annotate",
    "attach",
    "detach",
    "link",
    "unlink",
    "remember",
    "record",
    "switch",
    "archive",
    "pin",
    "unpin",
    "tag",
    "disable",
    "enable",
    "reorder",
    "sync",
];

/// OpenAI function name から元 MCP `(server_name, tool_name)` と属性へ逆引きするルート情報。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolRoute {
    pub function_name: String,
    pub server_name: String,
    pub tool_name: String,
    pub description: Option<String>,
    pub input_schema: serde_json::Value,
    pub read_only: bool,
    pub kind: ToolKind,
}

impl ToolRoute {
    /// OpenAI Chat Completions の `tools` 配列要素へ変換する。
    #[must_use]
    pub fn to_openai_tool(&self) -> serde_json::Value {
        let mut function = serde_json::Map::new();
        function.insert(
            "name".to_string(),
            serde_json::Value::String(self.function_name.clone()),
        );
        if let Some(desc) = self.description.as_deref().filter(|s| !s.trim().is_empty()) {
            function.insert(
                "description".to_string(),
                serde_json::Value::String(desc.to_string()),
            );
        }
        function.insert("parameters".to_string(), self.input_schema.clone());
        serde_json::json!({
            "type": "function",
            "function": serde_json::Value::Object(function),
        })
    }

    /// ACP `ToolCall.title` 向けの表示ラベル。
    #[must_use]
    pub fn display_title(&self) -> String {
        format!("{}/{}", self.server_name, self.tool_name)
    }
}

/// ツール実行結果。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCallOutcome {
    pub content: String,
    pub is_error: bool,
    pub truncated: bool,
    pub raw_output: Option<serde_json::Value>,
}

impl ToolCallOutcome {
    #[must_use]
    pub fn error(message: impl Into<String>) -> Self {
        let (content, truncated) = truncate_utf8_bytes(&message.into(), MAX_TOOL_OUTPUT_BYTES);
        let raw_output = serde_json::json!({
            "content": content,
            "isError": true,
            "truncated": truncated,
        });
        Self {
            content,
            is_error: true,
            truncated,
            raw_output: Some(raw_output),
        }
    }

    #[must_use]
    pub fn ok(message: impl Into<String>) -> Self {
        let (content, truncated) = truncate_utf8_bytes(&message.into(), MAX_TOOL_OUTPUT_BYTES);
        let raw_output = serde_json::json!({
            "content": content,
            "isError": false,
            "truncated": truncated,
        });
        Self {
            content,
            is_error: false,
            truncated,
            raw_output: Some(raw_output),
        }
    }
}

/// テスト容易性のため `BokkaMcpHub` とテストダブルを差し替える抽象。
#[async_trait]
pub trait ToolExecutor: Send + Sync {
    /// 利用可能な全ツールルートを安定した順序で返す。
    fn list_tools(&self) -> Vec<ToolRoute>;

    /// OpenAI `function.name` からルートを逆引きする。
    fn get_route(&self, function_name: &str) -> Option<ToolRoute>;

    /// ツールを実行する（60 秒タイムアウト + `cancel` 即時中断を尊重する）。
    async fn call_tool(
        &self,
        route: &ToolRoute,
        arguments: serde_json::Value,
        cancel: &CancellationToken,
    ) -> ToolCallOutcome;

    /// 保持している子プロセス等を終了させる。
    async fn shutdown(&self) {}
}

/// ツール未接続時の空 executor。
#[derive(Debug, Default)]
pub struct EmptyToolExecutor;

#[async_trait]
impl ToolExecutor for EmptyToolExecutor {
    fn list_tools(&self) -> Vec<ToolRoute> {
        Vec::new()
    }

    fn get_route(&self, _function_name: &str) -> Option<ToolRoute> {
        None
    }

    async fn call_tool(
        &self,
        route: &ToolRoute,
        _arguments: serde_json::Value,
        _cancel: &CancellationToken,
    ) -> ToolCallOutcome {
        ToolCallOutcome::error(format!(
            "MCP ツール '{}' は現在利用できません",
            route.function_name
        ))
    }
}

/// 文字列を `[a-zA-Z0-9_-]` のみへ正規化する。空なら `"item"`。
#[must_use]
pub fn sanitize_name_segment(raw: &str) -> String {
    let sanitized: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "item".to_string()
    } else {
        sanitized
    }
}

/// `(server_name, tool_name)` の安定した短い SHA-256 hex ハッシュを返す。
fn tool_hash_hex(server_name: &str, tool_name: &str, hex_len: usize) -> String {
    let mut hasher = Sha256::new();
    hasher.update((server_name.len() as u64).to_be_bytes());
    hasher.update(server_name.as_bytes());
    hasher.update(b"\0");
    hasher.update((tool_name.len() as u64).to_be_bytes());
    hasher.update(tool_name.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(hex_len);
    for b in digest.iter() {
        if out.len() >= hex_len {
            break;
        }
        out.push_str(&format!("{b:02x}"));
    }
    out.truncate(hex_len);
    out
}

fn base_function_name(server_name: &str, tool_name: &str) -> String {
    format!(
        "mcp__{}__{}",
        sanitize_name_segment(server_name),
        sanitize_name_segment(tool_name)
    )
}

fn hashed_function_name(base: &str, server_name: &str, tool_name: &str, hex_len: usize) -> String {
    let hash = tool_hash_hex(server_name, tool_name, hex_len);
    let suffix = format!("__{hash}");
    let prefix_max = MAX_FUNCTION_NAME_LEN.saturating_sub(suffix.len());
    let prefix: String = base.chars().take(prefix_max).collect();
    format!("{prefix}{suffix}")
}

/// 複数の `(server_name, tool_name)` ペアに、衝突せず `[a-zA-Z0-9_-]{1,64}` に収まる
/// 安定した OpenAI function name を割り当てる。
#[must_use]
pub fn assign_function_names(pairs: &[(String, String)]) -> HashMap<(String, String), String> {
    let mut unique_pairs: Vec<(String, String)> = pairs.to_vec();
    unique_pairs.sort();
    unique_pairs.dedup();

    let mut counts: HashMap<String, usize> = HashMap::new();
    for (server, tool) in &unique_pairs {
        *counts.entry(base_function_name(server, tool)).or_insert(0) += 1;
    }

    let mut assigned: HashMap<(String, String), String> =
        HashMap::with_capacity(unique_pairs.len());
    let mut used: HashMap<String, (String, String)> = HashMap::with_capacity(unique_pairs.len());

    for (server, tool) in unique_pairs {
        let base = base_function_name(&server, &tool);
        let needs_hash =
            base.len() > MAX_FUNCTION_NAME_LEN || counts.get(&base).copied().unwrap_or(0) > 1;
        let candidate = if !needs_hash && !used.contains_key(&base) {
            base
        } else {
            let mut chosen = hashed_function_name(&base, &server, &tool, 8);
            for hex_len in [10, 12, 16, 20, 24] {
                if !used.contains_key(&chosen) {
                    break;
                }
                chosen = hashed_function_name(&base, &server, &tool, hex_len);
            }
            if used.contains_key(&chosen) {
                let mut n = 1usize;
                loop {
                    let suffix = format!("__{n}");
                    let prefix_max = MAX_FUNCTION_NAME_LEN.saturating_sub(suffix.len());
                    let fallback = format!(
                        "{}{}",
                        base.chars().take(prefix_max).collect::<String>(),
                        suffix
                    );
                    if !used.contains_key(&fallback) {
                        chosen = fallback;
                        break;
                    }
                    n += 1;
                }
            }
            chosen
        };
        used.insert(candidate.clone(), (server.clone(), tool.clone()));
        assigned.insert((server, tool), candidate);
    }

    assigned
}

fn has_destructive_vocab(lower_name: &str) -> bool {
    lower_name
        .split(['_', '-', '.', '/'])
        .any(|token| DESTRUCTIVE_VOCAB.contains(&token))
}

/// ツールが読み取り専用（自動実行可）か安全側倒しで判定する。
///
/// 1. `annotations.destructive_hint == Some(true)` または
///    `annotations.read_only_hint == Some(false)` → `false`（要承認）
/// 2. `annotations.read_only_hint == Some(true)` → `true`（自動実行可）
/// 3. それ以外（未指定）: 明確な読み取り系プレフィックス/名前かつ破壊的語彙を含まない場合のみ `true`。
#[must_use]
pub fn is_tool_read_only(tool: &Tool) -> bool {
    if let Some(ref ann) = tool.annotations {
        if ann.destructive_hint == Some(true) || ann.read_only_hint == Some(false) {
            return false;
        }
        if ann.read_only_hint == Some(true) {
            return true;
        }
    }

    let lower = tool.name.to_ascii_lowercase();
    if has_destructive_vocab(&lower) {
        return false;
    }
    READ_ONLY_EXACT_NAMES.contains(&lower.as_str())
        || READ_ONLY_PREFIXES.iter().any(|p| lower.starts_with(p))
}

/// ツール名と読み取り判定から ACP `ToolKind` へ分類する。
#[must_use]
pub fn classify_tool_kind(tool_name: &str, read_only: bool) -> ToolKind {
    let lower = tool_name.to_ascii_lowercase();
    let tokens: Vec<&str> = lower.split(['_', '-', '.', '/']).collect();

    if tokens.iter().any(|t| {
        matches!(
            *t,
            "delete"
                | "remove"
                | "rm"
                | "del"
                | "drop"
                | "forget"
                | "purge"
                | "wipe"
                | "destroy"
                | "clear"
        )
    }) {
        return ToolKind::Delete;
    }

    if lower.starts_with("search_")
        || lower.starts_with("find_")
        || tokens
            .iter()
            .any(|t| matches!(*t, "search" | "find" | "grep" | "query" | "lookup"))
    {
        return ToolKind::Search;
    }

    if tokens.iter().any(|t| {
        matches!(
            *t,
            "write"
                | "edit"
                | "update"
                | "patch"
                | "create"
                | "set"
                | "put"
                | "save"
                | "append"
                | "insert"
                | "upsert"
                | "modify"
                | "replace"
                | "rename"
                | "move"
                | "remember"
                | "annotate"
                | "record"
        )
    }) {
        return ToolKind::Edit;
    }

    if read_only
        || READ_ONLY_EXACT_NAMES.contains(&lower.as_str())
        || READ_ONLY_PREFIXES.iter().any(|p| lower.starts_with(p))
    {
        return ToolKind::Read;
    }

    ToolKind::Other
}

/// UTF-8 文字境界を壊さず `max_bytes` 以内に切り詰める。
#[must_use]
pub fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_string(), false);
    }
    let suffix = if max_bytes >= TRUNCATION_SUFFIX.len() {
        TRUNCATION_SUFFIX
    } else {
        ""
    };
    let mut end = max_bytes.saturating_sub(suffix.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + suffix.len());
    out.push_str(&text[..end]);
    out.push_str(suffix);
    (out, true)
}

fn format_call_tool_result(result: &CallToolResult) -> ToolCallOutcome {
    let is_error = result.is_error == Some(true);
    let mut parts = Vec::new();
    for block in &result.content {
        match block {
            ContentBlock::Text(t) => {
                if !t.text.is_empty() {
                    parts.push(t.text.clone());
                }
            }
            ContentBlock::Resource(res) => match &res.resource {
                rmcp::model::ResourceContents::TextResourceContents { text, .. } => {
                    if !text.is_empty() {
                        parts.push(text.clone());
                    }
                }
                rmcp::model::ResourceContents::BlobResourceContents { uri, .. } => {
                    parts.push(format!("[blob resource: {uri}]"));
                }
                _ => parts.push("[resource]".to_string()),
            },
            ContentBlock::ResourceLink(link) => {
                parts.push(format!("[resource_link: {} ({})]", link.name, link.uri));
            }
            ContentBlock::Image(img) => {
                parts.push(format!("[image: {}]", img.mime_type));
            }
            ContentBlock::Audio(aud) => {
                parts.push(format!("[audio: {}]", aud.mime_type));
            }
            _ => parts.push("[unsupported content]".to_string()),
        }
    }

    let raw_text = if !parts.is_empty() {
        parts.join("\n")
    } else if let Some(ref structured) = result.structured_content {
        serde_json::to_string(structured).unwrap_or_else(|_| structured.to_string())
    } else if is_error {
        "ツールがエラーを返しました（出力なし）".to_string()
    } else {
        "(出力なし)".to_string()
    };

    let (content, truncated) = truncate_utf8_bytes(&raw_text, MAX_TOOL_OUTPUT_BYTES);
    let raw_output = if let Some(ref structured) = result.structured_content {
        structured.clone()
    } else {
        serde_json::json!({
            "content": content,
            "isError": is_error,
            "truncated": truncated,
        })
    };

    ToolCallOutcome {
        content,
        is_error,
        truncated,
        raw_output: Some(raw_output),
    }
}

fn tool_input_schema_value(tool: &Tool) -> serde_json::Value {
    let map = tool.input_schema.as_ref().clone();
    if map.is_empty() {
        serde_json::json!({
            "type": "object",
            "properties": {},
        })
    } else {
        serde_json::Value::Object(map)
    }
}

fn spawn_stderr_drainer(server_name: String, mut stderr: tokio::process::ChildStderr) {
    tokio::spawn(async move {
        let mut reader = BufReader::new(&mut stderr);
        let mut chunk = [0u8; 2048];
        let mut line_buf = Vec::new();
        loop {
            match reader.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    for &b in &chunk[..n] {
                        if b == b'\n' {
                            if !line_buf.is_empty() {
                                let line = String::from_utf8_lossy(&line_buf);
                                tracing::debug!(mcp_server = %server_name, "{line}");
                                line_buf.clear();
                            }
                        } else if line_buf.len() < MAX_STDERR_LINE_BYTES {
                            line_buf.push(b);
                        }
                    }
                }
            }
        }
        if !line_buf.is_empty() {
            let line = String::from_utf8_lossy(&line_buf);
            tracing::debug!(mcp_server = %server_name, "{line}");
        }
    });
}

/// 1 つの `McpServer::Stdio` に接続し、サービスとツール一覧を返す。
async fn connect_stdio_server(
    stdio: &McpServerStdio,
) -> Result<(String, RunningService<RoleClient, ()>, Vec<Tool>), String> {
    let server_name = stdio.name.clone();
    let mut cmd = Command::new(&stdio.command);
    cmd.args(&stdio.args);
    for env_var in &stdio.env {
        cmd.env(&env_var.name, &env_var.value);
    }
    // 親プロセス終了・drop 時のゾンビ化を防ぐ
    cmd.kill_on_drop(true);

    // stderr は piped で drain して tracing::debug! へ逃がし、親 stdout（ACP JSON-RPC）を汚さない
    let (transport, stderr_opt) = TokioChildProcess::builder(cmd)
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("MCP server '{server_name}' spawn 失敗: {e}"))?;
    if let Some(stderr) = stderr_opt {
        spawn_stderr_drainer(server_name.clone(), stderr);
    }

    let service = tokio::time::timeout(CONNECT_TIMEOUT, ().serve(transport))
        .await
        .map_err(|_| format!("MCP server '{server_name}' initialize タイムアウト (15s)"))?
        .map_err(|e| format!("MCP server '{server_name}' initialize 失敗: {e}"))?;

    let tools = match tokio::time::timeout(CONNECT_TIMEOUT, service.peer().list_all_tools()).await {
        Ok(Ok(list)) => list,
        Ok(Err(e)) => {
            let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, service.cancel()).await;
            return Err(format!(
                "MCP server '{server_name}' list_all_tools 失敗: {e}"
            ));
        }
        Err(_) => {
            let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, service.cancel()).await;
            return Err(format!(
                "MCP server '{server_name}' list_all_tools タイムアウト (15s)"
            ));
        }
    };

    Ok((server_name, service, tools))
}

/// セッション単位で複数 MCP サーバーを束ねるハブ。
pub struct BokkaMcpHub {
    routes: Vec<ToolRoute>,
    route_index: HashMap<String, usize>,
    peers: HashMap<String, Peer<RoleClient>>,
    services: Mutex<Vec<RunningService<RoleClient, ()>>>,
}

impl BokkaMcpHub {
    /// 空のハブを構築する。
    #[must_use]
    pub fn empty() -> Self {
        Self {
            routes: Vec::new(),
            route_index: HashMap::new(),
            peers: HashMap::new(),
            services: Mutex::new(Vec::new()),
        }
    }

    /// ACP `mcp_servers` 一覧へ並列接続し、成功したサーバーのツールを統合して返す。
    ///
    /// - 非 Stdio（HTTP / SSE 等）は `tracing::warn!` でスキップ。
    /// - 1 サーバーの失敗で全体は失敗させず、warn ログで他サーバー / 通常対話へフォールバック。
    pub async fn connect_all(servers: &[McpServer]) -> Arc<Self> {
        let mut stdio_servers = Vec::new();
        for server in servers {
            match server {
                McpServer::Stdio(stdio) => stdio_servers.push(stdio.clone()),
                McpServer::Http(http) => {
                    tracing::warn!(
                        mcp_server = %http.name,
                        "非 Stdio MCP サーバー (http) は vp bokka acp 未対応のためスキップします"
                    );
                }
                McpServer::Sse(sse) => {
                    tracing::warn!(
                        mcp_server = %sse.name,
                        "非 Stdio MCP サーバー (sse) は vp bokka acp 未対応のためスキップします"
                    );
                }
                _ => {
                    tracing::warn!("未対応トランスポートの MCP サーバーをスキップします");
                }
            }
        }

        if stdio_servers.is_empty() {
            return Arc::new(Self::empty());
        }

        let results =
            futures::future::join_all(stdio_servers.iter().map(connect_stdio_server)).await;

        let mut connected: Vec<(String, RunningService<RoleClient, ()>, Vec<Tool>)> = Vec::new();
        let mut seen_names: HashMap<String, usize> = HashMap::new();
        for res in results {
            match res {
                Ok((raw_name, service, tools)) => {
                    let count = seen_names.entry(raw_name.clone()).or_insert(0);
                    *count += 1;
                    let server_key = if *count == 1 {
                        raw_name
                    } else {
                        tracing::warn!(
                            mcp_server = %raw_name,
                            duplicate_index = *count,
                            "同名の MCP サーバーが複数指定されたため接尾辞を付与します"
                        );
                        format!("{raw_name}_{count}")
                    };
                    connected.push((server_key, service, tools));
                }
                Err(msg) => {
                    tracing::warn!("{msg}");
                }
            }
        }

        let mut pairs: Vec<(String, String)> = Vec::new();
        for (server_name, _, tools) in &connected {
            for tool in tools {
                pairs.push((server_name.clone(), tool.name.to_string()));
            }
        }
        let name_map = assign_function_names(&pairs);

        let mut routes = Vec::new();
        let mut route_index = HashMap::new();
        let mut peers = HashMap::new();
        let mut services = Vec::new();

        for (server_name, service, tools) in connected {
            peers.insert(server_name.clone(), service.peer().clone());
            services.push(service);
            for tool in tools {
                let tool_name = tool.name.to_string();
                let key = (server_name.clone(), tool_name.clone());
                let Some(function_name) = name_map.get(&key).cloned() else {
                    continue;
                };
                let read_only = is_tool_read_only(&tool);
                let kind = classify_tool_kind(&tool_name, read_only);
                let idx = routes.len();
                route_index.insert(function_name.clone(), idx);
                routes.push(ToolRoute {
                    function_name,
                    server_name: server_name.clone(),
                    tool_name,
                    description: tool.description.as_deref().map(ToString::to_string),
                    input_schema: tool_input_schema_value(&tool),
                    read_only,
                    kind,
                });
            }
        }

        routes.sort_by(|a, b| a.function_name.cmp(&b.function_name));
        route_index.clear();
        for (idx, route) in routes.iter().enumerate() {
            route_index.insert(route.function_name.clone(), idx);
        }

        Arc::new(Self {
            routes,
            route_index,
            peers,
            services: Mutex::new(services),
        })
    }
}

#[async_trait]
impl ToolExecutor for BokkaMcpHub {
    fn list_tools(&self) -> Vec<ToolRoute> {
        self.routes.clone()
    }

    fn get_route(&self, function_name: &str) -> Option<ToolRoute> {
        self.route_index
            .get(function_name)
            .and_then(|&idx| self.routes.get(idx))
            .cloned()
    }

    async fn call_tool(
        &self,
        route: &ToolRoute,
        arguments: serde_json::Value,
        cancel: &CancellationToken,
    ) -> ToolCallOutcome {
        if cancel.is_cancelled() {
            return ToolCallOutcome::error("ツール実行がキャンセルされました");
        }
        let Some(peer) = self.peers.get(&route.server_name).cloned() else {
            return ToolCallOutcome::error(format!(
                "MCP サーバー '{}' が見つかりません",
                route.server_name
            ));
        };

        let mut params = CallToolRequestParams::new(route.tool_name.clone());
        match arguments {
            serde_json::Value::Object(map) => {
                params = params.with_arguments(map);
            }
            serde_json::Value::Null => {}
            other => {
                return ToolCallOutcome::error(format!(
                    "ツール引数は JSON オブジェクトである必要があります: {other}"
                ));
            }
        }

        let call_fut = peer.call_tool(params);
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return ToolCallOutcome::error("ツール実行がキャンセルされました");
            }
            res = tokio::time::timeout(CALL_TIMEOUT, call_fut) => res,
        };

        match result {
            Ok(Ok(call_result)) => format_call_tool_result(&call_result),
            Ok(Err(e)) => ToolCallOutcome::error(format!(
                "MCP ツール '{}' の実行に失敗しました: {e}",
                route.display_title()
            )),
            Err(_) => ToolCallOutcome::error(format!(
                "MCP ツール '{}' の実行がタイムアウトしました ({}s)",
                route.display_title(),
                CALL_TIMEOUT.as_secs()
            )),
        }
    }

    async fn shutdown(&self) {
        let services: Vec<_> = {
            let mut guard = self
                .services
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        for service in services {
            let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, service.cancel()).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::ToolAnnotations;

    fn make_tool(name: &str, annotations: Option<ToolAnnotations>) -> Tool {
        let mut t = Tool::default();
        t.name = name.to_string().into();
        t.annotations = annotations;
        t
    }

    fn is_valid_openai_fn_name(name: &str) -> bool {
        !name.is_empty()
            && name.len() <= MAX_FUNCTION_NAME_LEN
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    }

    #[test]
    fn safety_classification_follows_annotations_and_strict_allowlist() {
        // 1. destructive_hint=true / read_only_hint=false は常に要承認（read_ 接頭辞・read_only_hint=true よりも優先）
        let mut ann_destructive = ToolAnnotations::new();
        ann_destructive.destructive_hint = Some(true);
        ann_destructive.read_only_hint = Some(true);
        assert!(!is_tool_read_only(&make_tool(
            "read_file",
            Some(ann_destructive)
        )));

        let mut ann_rw = ToolAnnotations::new();
        ann_rw.read_only_hint = Some(false);
        assert!(!is_tool_read_only(&make_tool("get_status", Some(ann_rw))));

        // 2. read_only_hint=true（かつ destructive_hint != true）は自動実行可
        let mut ann_ro = ToolAnnotations::new();
        ann_ro.read_only_hint = Some(true);
        assert!(is_tool_read_only(&make_tool(
            "custom_query",
            Some(ann_ro.clone())
        )));
        let mut ann_ro_safe = ann_ro;
        ann_ro_safe.destructive_hint = Some(false);
        assert!(is_tool_read_only(&make_tool(
            "mystery_op",
            Some(ann_ro_safe)
        )));

        // 3. destructive_hint=false だけ（read_only_hint=None）は読み取り専用とはみなさない
        let mut ann_additive = ToolAnnotations::new();
        ann_additive.destructive_hint = Some(false);
        assert!(!is_tool_read_only(&make_tool(
            "remember",
            Some(ann_additive)
        )));

        // 4. annotations=None の厳格 allowlist 判定
        for ro in [
            "read_file",
            "get_memory",
            "list_todos",
            "search_work_logs",
            "find_by_external",
            "inspect_node",
            "status",
            "health",
            "briefing",
            "wire_recv",
            "wire_inbox",
            "wire_thread",
            "observation_list",
            "observation_read",
            "observation_inspect",
            "layout_get",
            "layout_history",
            "list_lanes",
            "flow_progress",
            "read_board",
        ] {
            assert!(
                is_tool_read_only(&make_tool(ro, None)),
                "should be read-only: {ro}"
            );
        }

        // 破壊的語彙や不明な名前は必ず要承認
        for write_or_unknown in [
            "write_file",
            "delete_todo",
            "wire_send",
            "wire_ack",
            "remember",
            "patch_memory",
            "read_and_delete",
            "get_or_create_user",
            "list_update_jobs",
            "custom_tool",
            "execute_shell",
            "status_reset",
            "health_clear",
        ] {
            assert!(
                !is_tool_read_only(&make_tool(write_or_unknown, None)),
                "should require permission: {write_or_unknown}"
            );
        }
    }

    #[test]
    fn tool_kind_classification_maps_expected_categories() {
        assert_eq!(classify_tool_kind("read_file", true), ToolKind::Read);
        assert_eq!(
            classify_tool_kind("search_memories", true),
            ToolKind::Search
        );
        assert_eq!(
            classify_tool_kind("find_by_external", true),
            ToolKind::Search
        );
        assert_eq!(classify_tool_kind("patch_memory", false), ToolKind::Edit);
        assert_eq!(classify_tool_kind("delete_todo", false), ToolKind::Delete);
        assert_eq!(classify_tool_kind("custom_action", false), ToolKind::Other);
    }

    #[test]
    fn function_name_mapping_sanitizes_truncates_and_avoids_collisions() {
        let pairs = vec![
            ("creo.memories".to_string(), "search/notes".to_string()),
            ("creo_memories".to_string(), "search_notes".to_string()),
            (
                "very-long-server-name-for-testing-limit".to_string(),
                "extremely_long_tool_name_that_exceeds_sixty_four_chars".to_string(),
            ),
            ("vp".to_string(), "list_lanes".to_string()),
        ];

        let map1 = assign_function_names(&pairs);
        let map2 = assign_function_names(&pairs);
        assert_eq!(map1, map2, "mapping must be deterministic");

        // 衝突する 2 件が異なるハッシュ付き名になること
        let n1 = &map1[&pairs[0]];
        let n2 = &map1[&pairs[1]];
        assert_ne!(n1, n2);

        // 64 文字超が短縮されつつ全件 valid な OpenAI 関数名かつ重複なし
        let mut seen = std::collections::HashSet::new();
        for name in map1.values() {
            assert!(is_valid_openai_fn_name(name), "invalid fn name: {name}");
            assert!(seen.insert(name.clone()), "duplicate fn name: {name}");
        }
        assert_eq!(map1[&pairs[3]], "mcp__vp__list_lanes");
    }

    #[test]
    fn truncate_utf8_bytes_respects_multibyte_char_boundaries() {
        let ascii = "a".repeat(100);
        assert_eq!(truncate_utf8_bytes(&ascii, 100), (ascii, false));

        // 3 バイト日本語文字列を切り詰めても valid UTF-8 かつ上限内
        let jp = "あ".repeat(10_000); // 30,000 bytes
        let (cut, truncated) = truncate_utf8_bytes(&jp, MAX_TOOL_OUTPUT_BYTES);
        assert!(truncated);
        assert!(cut.len() <= MAX_TOOL_OUTPUT_BYTES);
        assert!(std::str::from_utf8(cut.as_bytes()).is_ok());
        assert!(cut.ends_with(TRUNCATION_SUFFIX));

        // 極小上限でもパニックしない
        let (tiny, trunc_tiny) = truncate_utf8_bytes("日本語", 4);
        assert!(trunc_tiny);
        assert!(tiny.len() <= 4);
        assert_eq!(tiny, "日");
    }
}
