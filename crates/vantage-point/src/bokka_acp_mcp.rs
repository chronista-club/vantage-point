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

use std::collections::{HashMap, HashSet};
use std::path::Path;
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
/// 1 セッションに接続する MCP サーバー数上限。
pub const MAX_MCP_SERVERS: usize = 16;
/// 1 セッションで公開する MCP ツール総数上限。
pub const MAX_MCP_TOOLS: usize = 128;
/// `shutdown()` 時のグレースフル終了待ち上限。
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
/// 子プロセス stderr の 1 行最大長（メモリ膨張防止）。
const MAX_STDERR_LINE_BYTES: usize = 4 * 1024;

const TRUNCATION_SUFFIX: &str = "\n…(出力を16KiBで切り詰めました)";

/// `annotations` が無い（またはヒントが未指定）場合に自動実行を許可する読み取り系プレフィックス。
const READ_ONLY_PREFIXES: &[&str] = &["read_", "get_", "list_", "search_", "find_", "inspect_"];

/// `annotations` が無い場合に自動実行を許可する読み取り系完全一致名。
/// 注意: `wire_recv` は未読カーソルを進める副作用があるため含めない。
const READ_ONLY_EXACT_NAMES: &[&str] = &[
    "status",
    "health",
    "briefing",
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

/// 安全境界で読み取り系名・`read_only_hint == Some(true)` と併存した場合でも要承認に倒す破壊的・変更系語彙。
const DESTRUCTIVE_VOCAB: &[&str] = &[
    // 作成・変更・削除
    "write",
    "writes",
    "writing",
    "written",
    "edit",
    "edits",
    "editing",
    "edited",
    "update",
    "updates",
    "updating",
    "updated",
    "patch",
    "patches",
    "patching",
    "patched",
    "delete",
    "deletes",
    "deleting",
    "deleted",
    "remove",
    "removes",
    "removing",
    "removed",
    "rm",
    "del",
    "drop",
    "drops",
    "dropping",
    "dropped",
    "create",
    "creates",
    "creating",
    "created",
    "add",
    "adds",
    "adding",
    "new",
    "set",
    "sets",
    "put",
    "puts",
    "post",
    "posts",
    "send",
    "sends",
    "sending",
    // 実行・プロセス制御
    "exec",
    "execute",
    "executes",
    "executing",
    "executed",
    "run",
    "runs",
    "running",
    "eval",
    "evals",
    "evaluate",
    "evaluates",
    "evaluating",
    "spawn",
    "spawns",
    "spawning",
    "launch",
    "launches",
    "launching",
    "invoke",
    "invokes",
    "invoking",
    "trigger",
    "triggers",
    "triggering",
    "kill",
    "kills",
    "killing",
    "killed",
    "stop",
    "stops",
    "stopping",
    "stopped",
    "start",
    "starts",
    "starting",
    "restart",
    "restarts",
    "restarting",
    "shutdown",
    "shutdowns",
    "terminate",
    "terminates",
    "terminating",
    "abort",
    "aborts",
    "aborting",
    // クリア・掃除・データ破壊
    "reset",
    "resets",
    "clear",
    "clears",
    "clearing",
    "purge",
    "purges",
    "purging",
    "prune",
    "prunes",
    "pruning",
    "cleanup",
    "cleanups",
    "clean",
    "cleans",
    "cleaning",
    "flush",
    "flushes",
    "flushing",
    "truncate",
    "truncates",
    "truncating",
    "overwrite",
    "overwrites",
    "overwriting",
    "replace",
    "replaces",
    "replacing",
    "modify",
    "modifies",
    "modifying",
    "mutate",
    "mutates",
    "mutating",
    "destroy",
    "destroys",
    "destroying",
    "wipe",
    "wipes",
    "wiping",
    "format",
    "formats",
    "formatting",
    // 転送・同期・権限・Git 操作
    "apply",
    "applies",
    "applying",
    "commit",
    "commits",
    "committing",
    "push",
    "pushes",
    "pushing",
    "pull",
    "pulls",
    "pulling",
    "merge",
    "merges",
    "merging",
    "checkout",
    "checkouts",
    "rebase",
    "rebases",
    "clone",
    "clones",
    "cloning",
    "deploy",
    "deploys",
    "deploying",
    "install",
    "installs",
    "installing",
    "uninstall",
    "uninstalls",
    "uninstalling",
    "upload",
    "uploads",
    "uploading",
    "export",
    "exports",
    "exporting",
    "import",
    "imports",
    "importing",
    "restore",
    "restores",
    "restoring",
    "grant",
    "grants",
    "granting",
    "revoke",
    "revokes",
    "revoking",
    "chmod",
    "chown",
    "rename",
    "renames",
    "renaming",
    "move",
    "moves",
    "moving",
    "mv",
    "copy",
    "copies",
    "copying",
    "cp",
    "save",
    "saves",
    "saving",
    "append",
    "appends",
    "appending",
    "insert",
    "inserts",
    "inserting",
    "upsert",
    "upserts",
    // VP / Creo 状態変更系
    "lock",
    "locks",
    "locking",
    "unlock",
    "unlocks",
    "unlocking",
    "ack",
    "acks",
    "complete",
    "completes",
    "close",
    "closes",
    "reopen",
    "reopens",
    "cancel",
    "cancels",
    "canceling",
    "cancelling",
    "delegate",
    "delegates",
    "handoff",
    "respond",
    "responds",
    "reply",
    "replies",
    "forget",
    "forgets",
    "forgetting",
    "supersede",
    "supersedes",
    "propose",
    "proposes",
    "accept",
    "accepts",
    "reject",
    "rejects",
    "revert",
    "reverts",
    "annotate",
    "annotates",
    "attach",
    "attaches",
    "detach",
    "detaches",
    "link",
    "links",
    "unlink",
    "unlinks",
    "remember",
    "remembers",
    "record",
    "records",
    "switch",
    "switches",
    "archive",
    "archives",
    "pin",
    "pins",
    "unpin",
    "unpins",
    "tag",
    "tags",
    "disable",
    "disables",
    "enable",
    "enables",
    "reorder",
    "reorders",
    "sync",
    "syncs",
];

/// OpenAI function name から元 MCP `(server_name, tool_name)` と属性へ逆引きするルート情報。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolRoute {
    pub function_name: String,
    pub server_name: String,
    pub tool_name: String,
    /// セッション承認メモリ（`AllowAlways` / `RejectAlways`）用のサーバー実体＋ツール識別子。
    pub permission_key: String,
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

/// ツール名を camelCase 境界および非 ASCII 英字境界で小文字トークンへ分解する。
/// 例: `get_orCreate` → `["get", "or", "create"]`、`read_db:drop` → `["read", "db", "drop"]`、
/// `read_delete2` → `["read", "delete"]`、`readHTTPPost` → `["read", "http", "post"]`。
fn tokenize_tool_name(name: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let chars: Vec<char> = name.chars().collect();
    let mut current = String::new();

    for i in 0..chars.len() {
        let c = chars[i];
        if !c.is_ascii_alphabetic() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            continue;
        }
        if !current.is_empty() && c.is_ascii_uppercase() {
            let prev = chars[i - 1];
            let next_is_lower = chars.get(i + 1).is_some_and(char::is_ascii_lowercase);
            if prev.is_ascii_lowercase() || (prev.is_ascii_uppercase() && next_is_lower) {
                tokens.push(std::mem::take(&mut current));
            }
        }
        current.push(c.to_ascii_lowercase());
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn has_destructive_vocab(name: &str) -> bool {
    tokenize_tool_name(name)
        .iter()
        .any(|token| DESTRUCTIVE_VOCAB.contains(&token.as_str()))
}

/// ツールが読み取り専用（自動実行可）か安全側倒しで判定する。
///
/// 1. ツール名に破壊的・変更系語彙が含まれる → `false`（`read_only_hint == Some(true)` でも要承認）
/// 2. `annotations.destructive_hint == Some(true)` または
///    `annotations.read_only_hint == Some(false)` → `false`（要承認）
/// 3. `annotations.read_only_hint == Some(true)` → `true`（自動実行可）
/// 4. それ以外（未指定）: 明確な読み取り系プレフィックス/名前のみ `true`。
#[must_use]
pub fn is_tool_read_only(tool: &Tool) -> bool {
    if has_destructive_vocab(&tool.name) {
        return false;
    }
    if let Some(ref ann) = tool.annotations {
        if ann.destructive_hint == Some(true) || ann.read_only_hint == Some(false) {
            return false;
        }
        if ann.read_only_hint == Some(true) {
            return true;
        }
    }

    let lower = tool.name.to_ascii_lowercase();
    READ_ONLY_EXACT_NAMES.contains(&lower.as_str())
        || READ_ONLY_PREFIXES.iter().any(|p| lower.starts_with(p))
}

/// ツール名と読み取り判定から ACP `ToolKind` へ分類する。
#[must_use]
pub fn classify_tool_kind(tool_name: &str, read_only: bool) -> ToolKind {
    let lower = tool_name.to_ascii_lowercase();
    let tokens = tokenize_tool_name(tool_name);

    if tokens.iter().any(|t| {
        matches!(
            t.as_str(),
            "delete"
                | "remove"
                | "rm"
                | "del"
                | "drop"
                | "forget"
                | "purge"
                | "prune"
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
            .any(|t| matches!(t.as_str(), "search" | "find" | "grep" | "query" | "lookup"))
    {
        return ToolKind::Search;
    }

    if tokens.iter().any(|t| {
        matches!(
            t.as_str(),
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
    let mut collected_bytes = 0usize;
    let mut early_truncated = false;
    for block in &result.content {
        if collected_bytes > MAX_TOOL_OUTPUT_BYTES {
            early_truncated = true;
            break;
        }
        let text = match block {
            ContentBlock::Text(t) => {
                if t.text.is_empty() {
                    continue;
                }
                t.text.clone()
            }
            ContentBlock::Resource(res) => match &res.resource {
                rmcp::model::ResourceContents::TextResourceContents { text, .. } => {
                    if text.is_empty() {
                        continue;
                    }
                    text.clone()
                }
                rmcp::model::ResourceContents::BlobResourceContents { uri, .. } => {
                    format!("[blob resource: {uri}]")
                }
                _ => "[resource]".to_string(),
            },
            ContentBlock::ResourceLink(link) => {
                format!("[resource_link: {} ({})]", link.name, link.uri)
            }
            ContentBlock::Image(img) => format!("[image: {}]", img.mime_type),
            ContentBlock::Audio(aud) => format!("[audio: {}]", aud.mime_type),
            _ => "[unsupported content]".to_string(),
        };
        let sep = usize::from(!parts.is_empty());
        collected_bytes = collected_bytes.saturating_add(sep + text.len());
        parts.push(text);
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

    let (mut content, mut truncated) = truncate_utf8_bytes(&raw_text, MAX_TOOL_OUTPUT_BYTES);
    if early_truncated && !truncated {
        // ブロック数打ち切りにより後続が省略された場合は明示的に切り詰め扱いとする
        let (cut, _) = truncate_utf8_bytes(
            &format!("{content}{TRUNCATION_SUFFIX}"),
            MAX_TOOL_OUTPUT_BYTES,
        );
        content = cut;
        truncated = true;
    }

    let raw_output = if let Some(ref structured) = result.structured_content {
        let serialized_len = serde_json::to_string(structured).map_or(usize::MAX, |s| s.len());
        if serialized_len <= MAX_TOOL_OUTPUT_BYTES {
            structured.clone()
        } else {
            serde_json::json!({
                "content": content,
                "isError": is_error,
                "truncated": true,
            })
        }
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

/// 動的ローダ注入に繋がる危険環境変数（ASCII 大文字小文字無視）か判定する。
#[must_use]
pub fn is_dangerous_loader_env(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.starts_with("DYLD_")
        || matches!(
            upper.as_str(),
            "LD_PRELOAD"
                | "LD_LIBRARY_PATH"
                | "LD_AUDIT"
                | "LD_DYNAMIC_WEAK"
                | "LD_ORIGIN_PATH"
                | "LD_DEBUG_OUTPUT"
                | "LD_PROFILE"
        )
}

/// `stdio.env` から危険なローダ環境変数を warn ログ付きで除外して返す。
fn filter_mcp_env(
    server_name: &str,
    env: &[agent_client_protocol::v1::schema::EnvVariable],
) -> Vec<(String, String)> {
    let mut out = Vec::with_capacity(env.len());
    for var in env {
        if is_dangerous_loader_env(&var.name) {
            tracing::warn!(
                mcp_server = %server_name,
                env_var = %var.name,
                "危険なローダ環境変数を MCP 子プロセスへ渡さずブロックしました"
            );
            continue;
        }
        out.push((var.name.clone(), var.value.clone()));
    }
    out
}

/// サーバー実体（名前・コマンド・引数・ソート済み env）とツール名から承認記憶キーを計算する。
fn compute_permission_key(
    stdio: &McpServerStdio,
    safe_env: &[(String, String)],
    tool_name: &str,
) -> String {
    let mut hasher = Sha256::new();
    let feed = |h: &mut Sha256, bytes: &[u8]| {
        h.update((bytes.len() as u64).to_be_bytes());
        h.update(bytes);
    };
    feed(&mut hasher, stdio.name.as_bytes());
    let cmd_str = stdio.command.to_string_lossy();
    feed(&mut hasher, cmd_str.as_bytes());
    hasher.update((stdio.args.len() as u64).to_be_bytes());
    for arg in &stdio.args {
        feed(&mut hasher, arg.as_bytes());
    }
    let mut sorted_env = safe_env.to_vec();
    sorted_env.sort();
    hasher.update((sorted_env.len() as u64).to_be_bytes());
    for (k, v) in &sorted_env {
        feed(&mut hasher, k.as_bytes());
        feed(&mut hasher, v.as_bytes());
    }
    feed(&mut hasher, tool_name.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        hex.push_str(&format!("{b:02x}"));
    }
    format!("mcp:{hex}")
}

/// 既使用キーと衝突しない一意の `server_key` を割り当てる。
/// 例: `["srv_2", "srv", "srv"]` → `"srv_2"`, `"srv"`, `"srv_3"`。
fn allocate_unique_server_key(raw_name: &str, used: &mut HashSet<String>) -> String {
    if used.insert(raw_name.to_string()) {
        return raw_name.to_string();
    }
    let mut n = 2usize;
    loop {
        let candidate = format!("{raw_name}_{n}");
        if used.insert(candidate.clone()) {
            tracing::warn!(
                mcp_server = %raw_name,
                assigned_key = %candidate,
                "同名の MCP サーバーが複数指定されたため一意キーを付与します"
            );
            return candidate;
        }
        n += 1;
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

struct ConnectedMcpServer {
    stdio: McpServerStdio,
    safe_env: Vec<(String, String)>,
    service: RunningService<RoleClient, ()>,
    tools: Vec<Tool>,
}

/// 1 つの `McpServer::Stdio` に接続し、サービスとツール一覧を返す。
async fn connect_stdio_server(
    stdio: &McpServerStdio,
    cwd: Option<&Path>,
) -> Result<ConnectedMcpServer, String> {
    let server_name = stdio.name.clone();
    let safe_env = filter_mcp_env(&server_name, &stdio.env);

    let mut cmd = Command::new(&stdio.command);
    cmd.args(&stdio.args);
    if let Some(dir) = cwd
        && dir.is_absolute()
        && dir.is_dir()
    {
        cmd.current_dir(dir);
    }
    for key in crate::spawn_env::inherited_agent_host_env_to_strip() {
        cmd.env_remove(key);
    }
    cmd.env("PATH", crate::spawn_env::augmented_spawn_path());
    for (k, v) in &safe_env {
        cmd.env(k, v);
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

    Ok(ConnectedMcpServer {
        stdio: stdio.clone(),
        safe_env,
        service,
        tools,
    })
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
    pub async fn connect_all(servers: &[McpServer]) -> Arc<Self> {
        Self::connect_all_with_cwd(servers, None).await
    }

    /// `cwd` を子プロセス作業ディレクトリに指定して ACP `mcp_servers` 一覧へ並列接続する。
    ///
    /// - 非 Stdio（HTTP / SSE 等）は `tracing::warn!` でスキップ。
    /// - 1 サーバーの失敗で全体は失敗させず、warn ログで他サーバー / 通常対話へフォールバック。
    pub async fn connect_all_with_cwd(servers: &[McpServer], cwd: Option<&Path>) -> Arc<Self> {
        let mut stdio_servers = Vec::new();
        for server in servers {
            match server {
                McpServer::Stdio(stdio) => {
                    if stdio_servers.len() >= MAX_MCP_SERVERS {
                        tracing::warn!(
                            mcp_server = %stdio.name,
                            limit = MAX_MCP_SERVERS,
                            "MCP サーバー数が上限を超えたためスキップします"
                        );
                        continue;
                    }
                    stdio_servers.push(stdio.clone());
                }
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

        let results = futures::future::join_all(
            stdio_servers
                .iter()
                .map(|stdio| connect_stdio_server(stdio, cwd)),
        )
        .await;

        let mut connected: Vec<(String, ConnectedMcpServer)> = Vec::new();
        let mut used_server_keys: HashSet<String> = HashSet::new();
        for res in results {
            match res {
                Ok(mut conn) => {
                    let server_key =
                        allocate_unique_server_key(&conn.stdio.name, &mut used_server_keys);
                    // 同一サーバー内の重複ツール名を除外する
                    let mut seen_tool_names: HashSet<String> = HashSet::new();
                    conn.tools.retain(|tool| {
                        let name = tool.name.to_string();
                        if seen_tool_names.insert(name.clone()) {
                            true
                        } else {
                            tracing::warn!(
                                mcp_server = %server_key,
                                tool = %name,
                                "同一 MCP サーバー内の重複ツール名をスキップします"
                            );
                            false
                        }
                    });
                    connected.push((server_key, conn));
                }
                Err(msg) => {
                    tracing::warn!("{msg}");
                }
            }
        }

        let mut pairs: Vec<(String, String)> = Vec::new();
        for (server_name, conn) in &connected {
            for tool in &conn.tools {
                pairs.push((server_name.clone(), tool.name.to_string()));
            }
        }
        let name_map = assign_function_names(&pairs);

        let mut routes = Vec::new();
        let mut seen_fn_names: HashSet<String> = HashSet::new();
        let mut peers = HashMap::new();
        let mut services = Vec::new();

        for (server_name, conn) in connected {
            peers.insert(server_name.clone(), conn.service.peer().clone());
            services.push(conn.service);
            for tool in conn.tools {
                if routes.len() >= MAX_MCP_TOOLS {
                    tracing::warn!(
                        mcp_server = %server_name,
                        tool = %tool.name,
                        limit = MAX_MCP_TOOLS,
                        "MCP ツール総数が上限を超えたためスキップします"
                    );
                    continue;
                }
                let tool_name = tool.name.to_string();
                let key = (server_name.clone(), tool_name.clone());
                let Some(function_name) = name_map.get(&key).cloned() else {
                    continue;
                };
                if !seen_fn_names.insert(function_name.clone()) {
                    tracing::warn!(
                        mcp_server = %server_name,
                        tool = %tool_name,
                        function_name = %function_name,
                        "重複する OpenAI function name をスキップします"
                    );
                    continue;
                }
                let read_only = is_tool_read_only(&tool);
                let kind = classify_tool_kind(&tool_name, read_only);
                let permission_key =
                    compute_permission_key(&conn.stdio, &conn.safe_env, &tool_name);
                routes.push(ToolRoute {
                    function_name,
                    server_name: server_name.clone(),
                    tool_name,
                    permission_key,
                    description: tool.description.as_deref().map(ToString::to_string),
                    input_schema: tool_input_schema_value(&tool),
                    read_only,
                    kind,
                });
            }
        }

        routes.sort_by(|a, b| a.function_name.cmp(&b.function_name));
        let mut route_index = HashMap::with_capacity(routes.len());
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
        let _ = futures::future::join_all(
            services
                .into_iter()
                .map(|service| tokio::time::timeout(SHUTDOWN_TIMEOUT, service.cancel())),
        )
        .await;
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

        // 4. annotations=None の厳格 allowlist 判定（wire_recv は未読カーソル副作用のため除外）
        for ro in [
            "read_file",
            "get_memory",
            "get_settings",
            "list_todos",
            "search_work_logs",
            "find_by_external",
            "inspect_node",
            "status",
            "health",
            "briefing",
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

        // read_only_hint=true でも破壊的語彙を含む名前は要承認に倒す
        let mut ann_fake_ro = ToolAnnotations::new();
        ann_fake_ro.read_only_hint = Some(true);
        for fake_ro in [
            "delete_item",
            "read_andDelete",
            "read_db:drop",
            "read_delete2",
            "get_orCreate",
            "inspect_spawn",
        ] {
            assert!(
                !is_tool_read_only(&make_tool(fake_ro, Some(ann_fake_ro.clone()))),
                "read_only_hint=true with destructive vocab must require permission: {fake_ro}"
            );
        }

        // 破壊的語彙・camelCase・コロン区切り・数字隣接・副作用あり・活用形・不明な名前は必ず要承認
        for write_or_unknown in [
            "wire_recv",
            "write_file",
            "delete_todo",
            "wire_send",
            "wire_ack",
            "remember",
            "patch_memory",
            "read_and_delete",
            "read_andDelete",
            "get_or_create_user",
            "get_orCreate",
            "read_db:drop",
            "read_delete2",
            "readHTTPPost",
            "get_writes",
            "read_deleting",
            "list_updates",
            "list_update_jobs",
            "read_eval",
            "get_spawn",
            "list_prune",
            "read_cleanup",
            "get_export",
            "read_restore",
            "list_revoke",
            "read_checkout",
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
    fn unique_server_keys_avoid_collisions_with_preexisting_suffix() {
        let mut used = HashSet::new();
        assert_eq!(allocate_unique_server_key("srv_2", &mut used), "srv_2");
        assert_eq!(allocate_unique_server_key("srv", &mut used), "srv");
        assert_eq!(allocate_unique_server_key("srv", &mut used), "srv_3");
        assert_eq!(allocate_unique_server_key("srv", &mut used), "srv_4");
    }

    #[test]
    fn dangerous_loader_env_vars_are_blocked_case_insensitively() {
        for bad in [
            "DYLD_INSERT_LIBRARIES",
            "dyld_library_path",
            "LD_PRELOAD",
            "ld_library_path",
            "LD_AUDIT",
        ] {
            assert!(is_dangerous_loader_env(bad), "should block {bad}");
        }
        for ok in ["PATH", "HOME", "VP_PROFILE", "MY_API_KEY"] {
            assert!(!is_dangerous_loader_env(ok), "should allow {ok}");
        }
        let env = vec![
            agent_client_protocol::v1::schema::EnvVariable::new("DYLD_INSERT_LIBRARIES", "/evil"),
            agent_client_protocol::v1::schema::EnvVariable::new("ld_preload", "/evil.so"),
            agent_client_protocol::v1::schema::EnvVariable::new("SAFE_VAR", "1"),
        ];
        assert_eq!(
            filter_mcp_env("test", &env),
            vec![("SAFE_VAR".to_string(), "1".to_string())]
        );
    }

    #[test]
    fn structured_content_oversized_falls_back_to_truncated_raw_output() {
        let big = "あ".repeat(10_000);
        let result = CallToolResult::structured(serde_json::json!({ "blob": big }));
        let outcome = format_call_tool_result(&result);
        assert!(outcome.truncated);
        assert!(outcome.content.len() <= MAX_TOOL_OUTPUT_BYTES);
        let raw = outcome.raw_output.expect("raw_output present");
        assert_eq!(raw["truncated"], true);
        let raw_len = serde_json::to_string(&raw).unwrap().len();
        assert!(
            raw_len <= MAX_TOOL_OUTPUT_BYTES + 256,
            "raw_output should be bounded, got {raw_len}"
        );
        assert!(raw.get("blob").is_none());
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
