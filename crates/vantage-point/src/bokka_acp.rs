//! `vp bokka acp` — Bokka ローカル常駐推論エンジン向け標準 ACP（Agent Client Protocol v1）stdio サーバー。
//!
//! - **stdout 厳守**: stdout は ACP JSON-RPC 2.0 ストリーム専用。ログ・診断出力は stderr（tracing）のみ。
//! - **loopback 厳守**: 推論先は `vp_bokka::resident::validate_loopback_url` を通した
//!   `127.0.0.1` / `localhost` / `::1` のみ。`redirect::Policy::none()` + `.no_proxy()`。
//! - **思考ブロック分離**: `<think>...</think>`（および prefill 型 `</think>`・`delta.reasoning_content`）を
//!   `SessionUpdate::AgentThoughtChunk` へ、通常本文を `SessionUpdate::AgentMessageChunk` へ
//!   リアルタイムに分離通知する。
//! - **永続化**: `<vp_state_dir>/bokka-acp/sessions/<id>.json` に atomic write（ID 文字種検証・
//!   symlink 拒否・サイズ上限・破損 JSON の安全フォールバック）。
//! - **即時中断**: `session/cancel` で進行中セッションの `CancellationToken` を発火し、
//!   HTTP ストリームを即時破棄して `StopReason::Cancelled` を返す。

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, CancelNotification, Content, ContentBlock, ContentChunk, Implementation,
    InitializeRequest, InitializeResponse, LoadSessionRequest, LoadSessionResponse, McpServer,
    NewSessionRequest, NewSessionResponse, PermissionOption, PermissionOptionKind, PromptRequest,
    PromptResponse, RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    SessionConfigOption, SessionConfigOptionCategory, SessionConfigOptionValue,
    SessionConfigSelectOption, SessionId, SessionNotification, SessionUpdate,
    SetSessionConfigOptionRequest, SetSessionConfigOptionResponse, StopReason, TextContent,
    ToolCall, ToolCallContent, ToolCallId, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
    ToolKind,
};
use agent_client_protocol::{Agent, Client, ConnectTo, Error, Stdio};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use vp_bokka::resident::{
    ResidentSettings, chat_model_rank, normalize_status_liveness, normalized_base, probe_models,
    read_status, resolve_infer_base_url, select_chat_model, validate_loopback_url,
};

use crate::bokka_acp_mcp::{BokkaMcpHub, EmptyToolExecutor, ToolExecutor, ToolRoute};
use crate::bokka_acp_profiles::{
    BokkaProfile, BokkaProfileRegistry, DEFAULT_PROFILE_ID, DEFAULT_SYSTEM_PROMPT,
};

pub const SESSIONS_REL_DIR: &str = "bokka-acp/sessions";
pub const SESSION_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_MAX_TOKENS: u32 = 1024;
pub const MAX_HISTORY_TURNS: usize = 12;
pub const MAX_HISTORY_CHARS: usize = 8_000;
pub const MAX_SSE_LINE_BYTES: usize = 256 * 1024;
pub const MAX_RESPONSE_BYTES: usize = 128 * 1024;
pub const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;
pub const MAX_ERROR_BODY_CHARS: usize = 240;
pub const MAX_SESSION_FILE_BYTES: u64 = 4 * 1024 * 1024;
pub const MAX_SESSION_ID_LEN: usize = 128;
pub const MAX_TOOL_ROUNDS: usize = 8;
pub const MAX_TOOL_CALLS_PER_ROUND: usize = 16;
pub const MAX_TOOL_NAME_BYTES: usize = 256;
pub const MAX_TOOL_ARGS_BYTES: usize = 128 * 1024;
pub const MAX_EXTRA_MESSAGES_BYTES: usize = 256 * 1024;

const PERM_ALLOW_ONCE: &str = "allow_once";
const PERM_ALLOW_ALWAYS: &str = "allow_always";
const PERM_REJECT_ONCE: &str = "reject_once";
const PERM_REJECT_ALWAYS: &str = "reject_always";
const MAX_TOOL_ROUNDS_MSG: &str = "ツール呼び出し回数の上限（8 回）に達しました";

const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const HEADER_TIMEOUT: Duration = Duration::from_secs(60);
const ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(5);
const CHUNK_TIMEOUT: Duration = Duration::from_secs(120);

const CONFIG_ID_MODEL: &str = "model";
const CONFIG_ID_PROFILE: &str = "profile";
const THINK_OPEN: &str = "<think>";
const THINK_CLOSE: &str = "</think>";

const STOPPED_RESPONSE_MSG: &str = "応答を停止しました";
const EMPTY_RESPONSE_MSG: &str = "空の応答が返されました（思考ブロックのみ、または出力なし）";

pub const SYSTEM_PROMPT: &str = DEFAULT_SYSTEM_PROMPT;

// ── 時刻 / ID / パス検証 ────────────────────────────────────────────────────────────────────

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

const fn default_schema_version() -> u32 {
    SESSION_SCHEMA_VERSION
}

/// セッション ID の文字種検証（パストラバーサル・制御文字・空文字・過長 ID を拒否）。
#[must_use]
pub fn is_valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_SESSION_ID_LEN
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// `<state_dir>/bokka-acp/sessions` のパス。
#[must_use]
pub fn sessions_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(SESSIONS_REL_DIR)
}

/// 検証済みセッション ID から保存ファイルパスを組む。
pub fn session_file_path(dir: &Path, id: &str) -> Result<PathBuf, String> {
    if !is_valid_session_id(id) {
        return Err(format!("不正な session id です: {id:?}"));
    }
    Ok(dir.join(format!("{id}.json")))
}

// ── セッション永続化 ────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredMessage {
    pub role: MessageRole,
    pub content: String,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionFile {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub model_explicit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default)]
    pub messages: Vec<StoredMessage>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

impl SessionFile {
    #[must_use]
    pub fn new(id: impl Into<String>, model: Option<String>) -> Self {
        Self::with_profile(id, model, None)
    }

    #[must_use]
    pub fn with_profile(
        id: impl Into<String>,
        model: Option<String>,
        profile: Option<String>,
    ) -> Self {
        let now = now_epoch_ms();
        Self {
            schema_version: SESSION_SCHEMA_VERSION,
            id: id.into(),
            model,
            model_explicit: false,
            profile,
            messages: Vec::new(),
            created_at_ms: now,
            updated_at_ms: now,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadError {
    InvalidId(String),
    NotFound,
    Rejected(String),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidId(msg) | Self::Rejected(msg) => f.write_str(msg),
            Self::NotFound => f.write_str("session not found"),
        }
    }
}

fn ensure_dir_not_symlink(dir: &Path) -> Result<(), String> {
    if let Ok(meta) = std::fs::symlink_metadata(dir)
        && (meta.file_type().is_symlink() || !meta.is_dir())
    {
        return Err(format!(
            "session ディレクトリが symlink または非ディレクトリです: {}",
            dir.display()
        ));
    }
    Ok(())
}

/// `bokka-acp` と `bokka-acp/sessions` の全中間ディレクトリを symlink 検査する。
fn ensure_session_ancestors_not_symlink(dir: &Path) -> Result<(), String> {
    if dir.file_name() == Some(std::ffi::OsStr::new("sessions"))
        && let Some(parent) = dir.parent()
        && parent.file_name() == Some(std::ffi::OsStr::new("bokka-acp"))
    {
        ensure_dir_not_symlink(parent)?;
    }
    ensure_dir_not_symlink(dir)
}

fn ensure_dir_0700(dir: &Path) -> Result<(), String> {
    ensure_dir_not_symlink(dir)?;
    if !dir.exists() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        builder
            .create(dir)
            .map_err(|e| format!("session ディレクトリ作成失敗 ({}): {e}", dir.display()))?;
    }
    ensure_dir_not_symlink(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("session ディレクトリ権限設定失敗 ({}): {e}", dir.display()))?;
    }
    Ok(())
}

/// セッションファイルを読み込む。
///
/// - 不正 ID / symlink（中間ディレクトリ含む）/ 非通常ファイル / サイズ上限超過 /
///   読込失敗 / 破損 JSON はすべて `Err` で拒否する（既存ファイルを空履歴で上書きしない）。
/// - ファイルが存在しない場合は `Err(LoadError::NotFound)`。
pub fn load_session_file(dir: &Path, id: &str) -> Result<SessionFile, LoadError> {
    let path = session_file_path(dir, id).map_err(LoadError::InvalidId)?;
    ensure_session_ancestors_not_symlink(dir).map_err(LoadError::Rejected)?;

    let meta = match std::fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(LoadError::NotFound),
        Err(e) => return Err(LoadError::Rejected(format!("metadata 取得失敗: {e}"))),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(LoadError::Rejected(format!(
            "session ファイルが symlink または非通常ファイルです: {}",
            path.display()
        )));
    }
    if meta.len() > MAX_SESSION_FILE_BYTES {
        return Err(LoadError::Rejected(format!(
            "session ファイルが上限サイズ（{MAX_SESSION_FILE_BYTES} bytes）を超えています: {}",
            meta.len()
        )));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts
        .open(&path)
        .map_err(|e| LoadError::Rejected(format!("session ファイルのオープン失敗: {e}")))?;
    let mut bytes = Vec::new();
    file.take(MAX_SESSION_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| LoadError::Rejected(format!("session ファイルの読み込み失敗: {e}")))?;
    if bytes.len() as u64 > MAX_SESSION_FILE_BYTES {
        return Err(LoadError::Rejected(format!(
            "session ファイルが上限サイズ（{MAX_SESSION_FILE_BYTES} bytes）を超えています"
        )));
    }
    let mut parsed: SessionFile = serde_json::from_slice(&bytes)
        .map_err(|e| LoadError::Rejected(format!("session JSON が破損しています: {e}")))?;
    parsed.schema_version = SESSION_SCHEMA_VERSION;
    parsed.id = id.to_string();
    Ok(parsed)
}

/// セッションファイルを atomic write で保存する（symlink 拒否・0700/0600 権限・サイズ上限付き）。
pub fn save_session_file(dir: &Path, session: &SessionFile) -> Result<(), String> {
    let path = session_file_path(dir, &session.id)?;
    ensure_session_ancestors_not_symlink(dir)?;
    if dir.file_name() == Some(std::ffi::OsStr::new("sessions"))
        && let Some(parent) = dir.parent()
        && parent.file_name() == Some(std::ffi::OsStr::new("bokka-acp"))
    {
        ensure_dir_0700(parent)?;
    }
    ensure_dir_0700(dir)?;

    if let Ok(meta) = std::fs::symlink_metadata(&path)
        && (meta.file_type().is_symlink() || !meta.is_file())
    {
        return Err(format!(
            "保存先が symlink または非通常ファイルのため拒否します: {}",
            path.display()
        ));
    }

    let bytes = serde_json::to_vec_pretty(session)
        .map_err(|e| format!("session のシリアライズ失敗: {e}"))?;
    if bytes.len() as u64 > MAX_SESSION_FILE_BYTES {
        return Err("session ファイルが上限サイズを超えています".to_string());
    }

    let tmp_name = format!(
        ".{}.tmp-{}-{}",
        session.id,
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    );
    let tmp_path = dir.join(tmp_name);
    let write_res = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp_path)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("session 一時ファイル書き込み失敗: {e}"));
    }
    if let Err(e) = std::fs::rename(&tmp_path, &path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("session ファイル配置失敗: {e}"));
    }
    Ok(())
}

// ── loopback ガード & リクエスト構築 ────────────────────────────────────────────────────────

/// `base_url` が loopback であることを検証し、`{base_url}/v1/chat/completions` を返す。
pub fn build_chat_completions_url(base_url: &str) -> Result<String, String> {
    let url = validate_loopback_url(base_url)
        .ok_or_else(|| format!("推論先 {base_url} は loopback ではないため送信しません"))?;
    Ok(format!("{}/v1/chat/completions", normalized_base(&url)))
}

/// 履歴トリミング（直近 [`MAX_HISTORY_TURNS`] 往復・[`MAX_HISTORY_CHARS`] 文字）と
/// 交互 `user`/`assistant` ロール制約を保ってリクエスト本体を組む。
///
/// 失敗・停止・空の `Assistant` と対になる直前の `User` もまとめて除外し、
/// 連続 `user` ロール汚染を防ぐ。
#[must_use]
pub fn build_chat_request_body(model: &str, history: &[StoredMessage]) -> serde_json::Value {
    build_chat_request_body_with_options(model, SYSTEM_PROMPT, DEFAULT_MAX_TOKENS, history)
}

/// アクティブプロファイルの `system_prompt` と `max_tokens` を反映してリクエスト本体を組む。
#[must_use]
pub fn build_chat_request_body_with_profile(
    model: &str,
    profile: &BokkaProfile,
    history: &[StoredMessage],
) -> serde_json::Value {
    build_chat_request_body_with_options(
        model,
        &profile.system_prompt,
        profile.effective_max_tokens(DEFAULT_MAX_TOKENS),
        history,
    )
}

/// 任意の `system_prompt` と `max_tokens` を指定してリクエスト本体を組む。
#[must_use]
pub fn build_chat_request_body_with_options(
    model: &str,
    system_prompt: &str,
    max_tokens: u32,
    history: &[StoredMessage],
) -> serde_json::Value {
    build_chat_request_body_full(model, system_prompt, max_tokens, history, &[], &[])
}

/// ターン内マルチツールループ用メッセージと `tools` 配列を含めてリクエスト本体を組む。
/// `tools` が空のときは JSON に `tools` キー自体を含めない。
#[must_use]
pub fn build_chat_request_body_with_tools(
    model: &str,
    profile: &BokkaProfile,
    history: &[StoredMessage],
    extra_messages: &[serde_json::Value],
    tools: &[serde_json::Value],
) -> serde_json::Value {
    build_chat_request_body_full(
        model,
        &profile.system_prompt,
        profile.effective_max_tokens(DEFAULT_MAX_TOKENS),
        history,
        extra_messages,
        tools,
    )
}

fn build_chat_request_body_full(
    model: &str,
    system_prompt: &str,
    max_tokens: u32,
    history: &[StoredMessage],
    extra_messages: &[serde_json::Value],
    tools: &[serde_json::Value],
) -> serde_json::Value {
    let mut pairs: Vec<(&StoredMessage, &StoredMessage)> = Vec::new();
    let mut current_user: Option<&StoredMessage> = None;

    let mut i = 0;
    while i < history.len() {
        match history[i].role {
            MessageRole::User => {
                if let Some(next) = history.get(i + 1)
                    && next.role == MessageRole::Assistant
                {
                    let valid_user = !history[i].content.trim().is_empty();
                    let valid_assistant = next.error.is_none() && !next.content.trim().is_empty();
                    if valid_user && valid_assistant {
                        pairs.push((&history[i], next));
                    }
                    i += 2;
                } else {
                    if !history[i].content.trim().is_empty() {
                        current_user = Some(&history[i]);
                    }
                    i += 1;
                }
            }
            MessageRole::Assistant => {
                // 直前に user が無い孤立 assistant は送らない
                i += 1;
            }
        }
    }

    let mut used_chars = current_user.map_or(0, |u| u.content.chars().count());
    let mut kept_pairs: Vec<(&StoredMessage, &StoredMessage)> = Vec::new();
    for pair in pairs.into_iter().rev() {
        if kept_pairs.len() >= MAX_HISTORY_TURNS {
            break;
        }
        let pair_chars = pair.0.content.chars().count() + pair.1.content.chars().count();
        if used_chars.saturating_add(pair_chars) > MAX_HISTORY_CHARS {
            break;
        }
        used_chars = used_chars.saturating_add(pair_chars);
        kept_pairs.push(pair);
    }
    kept_pairs.reverse();

    let mut messages = Vec::with_capacity(
        1 + kept_pairs.len() * 2 + usize::from(current_user.is_some()) + extra_messages.len(),
    );
    messages.push(serde_json::json!({
        "role": "system",
        "content": system_prompt,
    }));
    for (u, a) in kept_pairs {
        messages.push(serde_json::json!({
            "role": "user",
            "content": u.content,
        }));
        messages.push(serde_json::json!({
            "role": "assistant",
            "content": a.content,
        }));
    }
    if let Some(u) = current_user {
        messages.push(serde_json::json!({
            "role": "user",
            "content": u.content,
        }));
    }
    messages.extend(extra_messages.iter().cloned());

    let mut body = serde_json::json!({
        "model": model,
        "messages": messages,
        "stream": true,
        "max_tokens": max_tokens,
    });
    if !tools.is_empty()
        && let Some(obj) = body.as_object_mut()
    {
        obj.insert(
            "tools".to_string(),
            serde_json::Value::Array(tools.to_vec()),
        );
    }
    body
}

fn truncate_error_body(text: &str) -> String {
    let compact: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = compact.chars();
    let head: String = chars.by_ref().take(MAX_ERROR_BODY_CHARS).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

async fn read_error_body_capped(mut resp: reqwest::Response, max_bytes: usize) -> String {
    let mut buf = Vec::new();
    let deadline = tokio::time::Instant::now() + ERROR_BODY_TIMEOUT;
    while buf.len() < max_bytes {
        let Some(remaining) = deadline.checked_duration_since(tokio::time::Instant::now()) else {
            break;
        };
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, resp.chunk()).await {
            Ok(Ok(Some(chunk))) => {
                let take = (max_bytes - buf.len()).min(chunk.len());
                buf.extend_from_slice(&chunk[..take]);
            }
            _ => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

// ── SSE パーサ ──────────────────────────────────────────────────────────────────────────────

/// `delta.tool_calls[]` の 1 チャンク。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseToolCallDelta {
    pub index: usize,
    pub id: Option<String>,
    pub name: Option<String>,
    pub arguments: Option<String>,
}

/// 分割チャンクを組み立て終えた OpenAI tool call。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssembledToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

/// `index` ごとに `delta.tool_calls` を蓄積・結合するアキュムレータ。
/// スロット数・ツール名長・引数長の上限超過時は無言切り詰めせず `overflow` エラーを保持する。
#[derive(Debug, Default)]
pub struct ToolCallAccumulator {
    slots: std::collections::BTreeMap<usize, (Option<String>, String, String)>,
    overflow: Option<String>,
}

impl ToolCallAccumulator {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, delta: SseToolCallDelta) {
        if self.overflow.is_some() {
            return;
        }
        if !self.slots.contains_key(&delta.index) && self.slots.len() >= MAX_TOOL_CALLS_PER_ROUND {
            self.overflow = Some(format!(
                "1 ラウンドのツール呼び出し件数が上限（{MAX_TOOL_CALLS_PER_ROUND} 件）を超えました"
            ));
            return;
        }
        let entry = self
            .slots
            .entry(delta.index)
            .or_insert_with(|| (None, String::new(), String::new()));
        if let Some(id) = delta.id.filter(|s| !s.is_empty())
            && entry.0.is_none()
        {
            entry.0 = Some(id);
        }
        if let Some(name) = delta.name.filter(|s| !s.is_empty()) {
            if entry.1.len().saturating_add(name.len()) > MAX_TOOL_NAME_BYTES {
                self.overflow = Some(format!(
                    "ツール名が上限サイズ（{MAX_TOOL_NAME_BYTES} bytes）を超えました"
                ));
                return;
            }
            entry.1.push_str(&name);
        }
        if let Some(args) = delta.arguments.filter(|s| !s.is_empty()) {
            if entry.2.len().saturating_add(args.len()) > MAX_TOOL_ARGS_BYTES {
                self.overflow = Some(format!(
                    "ツール引数が上限サイズ（{MAX_TOOL_ARGS_BYTES} bytes）を超えました"
                ));
                return;
            }
            entry.2.push_str(&args);
        }
    }

    pub fn finish(self) -> Result<Vec<AssembledToolCall>, String> {
        if let Some(err) = self.overflow {
            return Err(err);
        }
        Ok(self
            .slots
            .into_iter()
            .filter_map(|(idx, (id, name, arguments))| {
                let name = name.trim().to_string();
                if name.is_empty() {
                    return None;
                }
                Some(AssembledToolCall {
                    id: id.unwrap_or_else(|| format!("call_{idx}")),
                    name,
                    arguments,
                })
            })
            .collect())
    }
}

/// OpenAI 互換 SSE ストリームから抽出したイベント。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseEvent {
    Reasoning(String),
    Delta(String),
    ToolCallDelta(SseToolCallDelta),
    FinishReason(String),
    Error(String),
    Done,
}

/// バイト境界・UTF-8 マルチバイト境界・改行分割・256 KiB 行上限に耐える O(N) SSE パーサ。
/// 行上限超過時は無言破棄せず `SseEvent::Error` で fail-closed 停止する。
#[derive(Debug, Default)]
pub struct SseParser {
    pending: Vec<u8>,
    done: bool,
}

impl SseParser {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_bytes(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        if self.done {
            return Vec::new();
        }
        let mut events = Vec::new();
        let mut cursor = 0;

        while cursor < chunk.len() {
            let slice = &chunk[cursor..];
            if let Some(rel_nl) = slice.iter().position(|&b| b == b'\n') {
                let seg = &slice[..rel_nl];
                cursor += rel_nl + 1;
                if self.pending.len().saturating_add(seg.len()) > MAX_SSE_LINE_BYTES {
                    self.done = true;
                    self.pending.clear();
                    events.push(SseEvent::Error(format!(
                        "SSE 行が上限サイズ（{MAX_SSE_LINE_BYTES} bytes）を超えました"
                    )));
                    break;
                }
                let mut line_bytes = std::mem::take(&mut self.pending);
                line_bytes.extend_from_slice(seg);
                if line_bytes.last() == Some(&b'\r') {
                    line_bytes.pop();
                }
                let line = String::from_utf8_lossy(&line_bytes);
                let parsed = self.parse_line(&line);
                let terminal = parsed
                    .iter()
                    .any(|ev| matches!(ev, SseEvent::Done | SseEvent::Error(_)));
                events.extend(parsed);
                if terminal {
                    self.pending.clear();
                    break;
                }
            } else {
                if self.pending.len().saturating_add(slice.len()) > MAX_SSE_LINE_BYTES {
                    self.done = true;
                    self.pending.clear();
                    events.push(SseEvent::Error(format!(
                        "SSE 行が上限サイズ（{MAX_SSE_LINE_BYTES} bytes）を超えました"
                    )));
                } else {
                    self.pending.extend_from_slice(slice);
                }
                break;
            }
        }
        events
    }

    /// EOF 到達時に末尾の改行なし残余行を処理する。
    pub fn finish(&mut self) -> Vec<SseEvent> {
        if self.done || self.pending.is_empty() {
            self.pending.clear();
            return Vec::new();
        }
        let mut line_bytes = std::mem::take(&mut self.pending);
        if line_bytes.last() == Some(&b'\r') {
            line_bytes.pop();
        }
        let line = String::from_utf8_lossy(&line_bytes);
        self.parse_line(&line)
    }

    fn parse_line(&mut self, line: &str) -> Vec<SseEvent> {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(':') {
            return Vec::new();
        }
        let Some(raw_payload) = trimmed.strip_prefix("data:") else {
            return Vec::new();
        };
        let payload = raw_payload.strip_prefix(' ').unwrap_or(raw_payload).trim();
        if payload == "[DONE]" {
            self.done = true;
            return vec![SseEvent::Done];
        }
        let Ok(json) = serde_json::from_str::<serde_json::Value>(payload) else {
            return Vec::new();
        };
        if let Some(err_val) = json.get("error").filter(|v| !v.is_null()) {
            self.done = true;
            let msg = err_val
                .get("message")
                .and_then(|v| v.as_str())
                .or_else(|| err_val.as_str())
                .map(ToString::to_string)
                .unwrap_or_else(|| err_val.to_string());
            return vec![SseEvent::Error(truncate_error_body(&msg))];
        }
        let Some(choice) = json.get("choices").and_then(|c| c.get(0)) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if let Some(delta) = choice.get("delta") {
            if let Some(reasoning) = delta
                .get("reasoning_content")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                out.push(SseEvent::Reasoning(reasoning.to_string()));
            }
            if let Some(content) = delta
                .get("content")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                out.push(SseEvent::Delta(content.to_string()));
            }
            if let Some(tool_calls) = delta.get("tool_calls").and_then(|v| v.as_array()) {
                for (pos, tc) in tool_calls.iter().enumerate() {
                    let index = match tc.get("index") {
                        None | Some(serde_json::Value::Null) => pos,
                        Some(val) => {
                            let Some(idx) = val.as_u64().and_then(|n| usize::try_from(n).ok())
                            else {
                                continue;
                            };
                            idx
                        }
                    };
                    let id = tc
                        .get("id")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string);
                    let func = tc.get("function");
                    let name = func
                        .and_then(|f| f.get("name"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string);
                    let arguments = func
                        .and_then(|f| f.get("arguments"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string);
                    if id.is_some() || name.is_some() || arguments.is_some() {
                        out.push(SseEvent::ToolCallDelta(SseToolCallDelta {
                            index,
                            id,
                            name,
                            arguments,
                        }));
                    }
                }
            }
        }
        if let Some(reason) = choice
            .get("finish_reason")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            out.push(SseEvent::FinishReason(reason.to_string()));
        }
        out
    }
}

// ── `<think>` / `</think>` ストリーミング分離 ────────────────────────────────────────────────

/// 思考ブロックと通常本文の分離済みチャンク。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamSegment {
    Thought(String),
    Message(String),
}

/// モデル名から prefill 型 `<think>`（応答が思考本文から始まり `</think>` で閉じる）か判定する。
#[must_use]
pub fn model_uses_prefill_think(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.contains("deepseek-r1")
        || lower.contains("qwq")
        || (lower.contains("qwen3") && !lower.contains("instruct"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ThinkState {
    /// 通常本文の中（既定。1 トークン目から遅延ゼロで emit。リテラル `</think>` は保持）
    #[default]
    InMessage,
    /// `<think>` の内側（または `with_prefill_think(true)` の冒頭）
    InThink,
}

/// 分割チャンク・ASCII 大文字小文字・prefill 型 `</think>` に耐える 2 状態ストリーミング分離器。
#[derive(Debug, Default)]
pub struct ThinkSplitter {
    pending: String,
    state: ThinkState,
    /// `with_prefill_think(true)` 直後など、`InThink` の先頭で明示 `<think>` が来たときに二重タグとして剥がすためのフラグ。
    awaiting_optional_open: bool,
    stripped_leading: bool,
    reasoning_separated: bool,
}

impl ThinkSplitter {
    /// 通常モデル向け（最初から `InMessage` で開始し、1 トークン目から遅延ゼロで emit する）。
    #[must_use]
    pub fn new() -> Self {
        Self::with_prefill_think(false)
    }

    /// `prefill` が `true` のときだけ `InThink` から開始し、`</think>` 出現までリアルタイムに `Thought` を配信する。
    #[must_use]
    pub fn with_prefill_think(prefill: bool) -> Self {
        Self {
            pending: String::new(),
            state: if prefill {
                ThinkState::InThink
            } else {
                ThinkState::InMessage
            },
            awaiting_optional_open: prefill,
            stripped_leading: false,
            reasoning_separated: false,
        }
    }

    /// `delta.reasoning_content` を受信したときに呼び、サーバー側で思考が分離済みとみなして
    /// `InMessage` へ遷移する（残余 `pending` は `Thought` 化せず `Message` として flush）。
    pub fn mark_reasoning_separated(&mut self) -> Vec<StreamSegment> {
        if self.reasoning_separated {
            return Vec::new();
        }
        self.reasoning_separated = true;
        self.state = ThinkState::InMessage;
        self.awaiting_optional_open = false;
        let mut out = Vec::new();
        if !self.pending.is_empty() {
            let msg = std::mem::take(&mut self.pending);
            self.emit_message(&mut out, msg);
        }
        out
    }

    pub fn push(&mut self, delta: &str) -> Vec<StreamSegment> {
        if delta.is_empty() {
            return Vec::new();
        }
        self.pending.push_str(delta);
        self.drain(false)
    }

    pub fn finish(&mut self) -> Vec<StreamSegment> {
        self.drain(true)
    }

    fn drain(&mut self, flush: bool) -> Vec<StreamSegment> {
        let mut out = Vec::new();
        loop {
            if self.pending.is_empty() {
                break;
            }
            match self.state {
                ThinkState::InThink => {
                    if self.awaiting_optional_open {
                        let trimmed_len = self.pending.len() - self.pending.trim_start().len();
                        let lead = &self.pending[trimmed_len..];
                        if lead.is_empty() {
                            if flush {
                                let thought = std::mem::take(&mut self.pending);
                                self.awaiting_optional_open = false;
                                push_segment(&mut out, true, thought);
                            }
                            break;
                        }
                        if lead.len() >= THINK_OPEN.len()
                            && lead.as_bytes()[..THINK_OPEN.len()]
                                .eq_ignore_ascii_case(THINK_OPEN.as_bytes())
                        {
                            self.pending.drain(..trimmed_len + THINK_OPEN.len());
                            self.awaiting_optional_open = false;
                            continue;
                        }
                        if !flush
                            && lead.len() < THINK_OPEN.len()
                            && THINK_OPEN.as_bytes()[..lead.len()]
                                .eq_ignore_ascii_case(lead.as_bytes())
                        {
                            break;
                        }
                        self.awaiting_optional_open = false;
                    }
                    if let Some(close_pos) = find_ascii_ci(&self.pending, THINK_CLOSE) {
                        let thought = self.pending[..close_pos].to_string();
                        self.pending.drain(..close_pos + THINK_CLOSE.len());
                        self.state = ThinkState::InMessage;
                        self.stripped_leading = true;
                        push_segment(&mut out, true, thought);
                        continue;
                    }
                    if flush {
                        let thought = std::mem::take(&mut self.pending);
                        push_segment(&mut out, true, thought);
                        break;
                    }
                    let keep = trailing_tag_prefix_len(&self.pending, &[THINK_CLOSE]);
                    let emit_len = self.pending.len() - keep;
                    if emit_len > 0 {
                        let thought = self.pending[..emit_len].to_string();
                        self.pending.drain(..emit_len);
                        push_segment(&mut out, true, thought);
                    }
                    break;
                }
                ThinkState::InMessage => {
                    if let Some(op) = find_ascii_ci(&self.pending, THINK_OPEN) {
                        let msg = self.pending[..op].to_string();
                        self.pending.drain(..op + THINK_OPEN.len());
                        self.state = ThinkState::InThink;
                        self.emit_message(&mut out, msg);
                        continue;
                    }
                    if flush {
                        let msg = std::mem::take(&mut self.pending);
                        self.emit_message(&mut out, msg);
                        break;
                    }
                    // 通常本文ではリテラル `</think>` を思考扱いせず、新規 `<think>` の末尾部分一致だけを残して
                    // 前方の確定済み本文を即 emit する。
                    let keep = trailing_tag_prefix_len(&self.pending, &[THINK_OPEN]);
                    let emit_len = self.pending.len() - keep;
                    if emit_len > 0 {
                        let msg = self.pending[..emit_len].to_string();
                        self.pending.drain(..emit_len);
                        self.emit_message(&mut out, msg);
                    }
                    break;
                }
            }
        }
        out
    }

    fn emit_message(&mut self, out: &mut Vec<StreamSegment>, mut text: String) {
        if self.stripped_leading {
            let trimmed = text.trim_start();
            if trimmed.is_empty() {
                return;
            }
            text = trimmed.to_string();
            self.stripped_leading = false;
        }
        push_segment(out, false, text);
    }
}

fn push_segment(out: &mut Vec<StreamSegment>, is_thought: bool, text: String) {
    if text.is_empty() {
        return;
    }
    if is_thought {
        if let Some(StreamSegment::Thought(prev)) = out.last_mut() {
            prev.push_str(&text);
        } else {
            out.push(StreamSegment::Thought(text));
        }
    } else if let Some(StreamSegment::Message(prev)) = out.last_mut() {
        prev.push_str(&text);
    } else {
        out.push(StreamSegment::Message(text));
    }
}

fn find_ascii_ci(haystack: &str, needle_lower: &str) -> Option<usize> {
    let nlen = needle_lower.len();
    if haystack.len() < nlen {
        return None;
    }
    let hbytes = haystack.as_bytes();
    let nbytes = needle_lower.as_bytes();
    for i in 0..=(hbytes.len() - nlen) {
        if hbytes[i..i + nlen]
            .iter()
            .zip(nbytes)
            .all(|(a, b)| a.to_ascii_lowercase() == *b)
        {
            return Some(i);
        }
    }
    None
}

/// 末尾に `<think` / `</thin` のような未完タグ断片があれば、その最長バイト長を返す。
fn trailing_tag_prefix_len(s: &str, tags_lower: &[&str]) -> usize {
    let bytes = s.as_bytes();
    let max_tag = tags_lower.iter().map(|t| t.len()).max().unwrap_or(0);
    let max_check = bytes.len().min(max_tag.saturating_sub(1));
    for len in (1..=max_check).rev() {
        let tail = &bytes[bytes.len() - len..];
        if tags_lower.iter().any(|tag| {
            let t = tag.as_bytes();
            len < t.len()
                && tail
                    .iter()
                    .zip(&t[..len])
                    .all(|(a, b)| a.to_ascii_lowercase() == *b)
        }) {
            return len;
        }
    }
    0
}

// ── モデル一覧 & ACP 設定オプション ─────────────────────────────────────────────────────────

/// チャット利用可能モデルを順位順（PLaMo 第一）に並べて返す。
#[must_use]
pub fn sorted_chat_models(models: &[String]) -> Vec<String> {
    let mut ranked: Vec<(u8, usize, String)> = models
        .iter()
        .enumerate()
        .filter_map(|(idx, id)| chat_model_rank(id).map(|rank| (rank, idx, id.clone())))
        .collect();
    ranked.sort_by_key(|(rank, idx, _)| (*rank, *idx));
    let mut seen = std::collections::HashSet::new();
    ranked
        .into_iter()
        .map(|(_, _, id)| id)
        .filter(|id| seen.insert(id.clone()))
        .collect()
}

/// ACP 標準の `model` 設定オプションを組む。候補が空なら空 Vec。
#[must_use]
pub fn build_model_config_options(
    models: &[String],
    selected: Option<&str>,
) -> Vec<SessionConfigOption> {
    let choices = sorted_chat_models(models);
    if choices.is_empty() {
        return Vec::new();
    }
    let current = selected
        .filter(|s| choices.iter().any(|c| c == s))
        .map(str::to_string)
        .or_else(|| choices.first().cloned())
        .unwrap_or_default();
    let options: Vec<SessionConfigSelectOption> = choices
        .iter()
        .map(|id| SessionConfigSelectOption::new(id.clone(), id.clone()))
        .collect();
    vec![
        SessionConfigOption::select(CONFIG_ID_MODEL, "Model", current, options)
            .category(SessionConfigOptionCategory::Model)
            .description("ローカル推論で使用するモデル（loopback のみ）"),
    ]
}

/// ACP 標準の `profile` 設定オプションを組む。
#[must_use]
pub fn build_profile_config_option(
    registry: &BokkaProfileRegistry,
    selected: Option<&str>,
) -> SessionConfigOption {
    let current = registry.resolve(selected).id.clone();
    let options: Vec<SessionConfigSelectOption> = registry
        .profiles()
        .iter()
        .map(|p| {
            let mut opt = SessionConfigSelectOption::new(p.id.clone(), p.label.clone());
            if !p.description.is_empty() {
                opt.description = Some(p.description.clone());
            }
            opt
        })
        .collect();
    SessionConfigOption::select(CONFIG_ID_PROFILE, "Profile", current, options)
        .category(SessionConfigOptionCategory::Mode)
        .description("役割・システムプロファイル")
}

/// ACP の全設定オプション（`model`（候補がある時）＋ `profile`）を組む。
#[must_use]
pub fn build_session_config_options(
    models: &[String],
    selected_model: Option<&str>,
    registry: &BokkaProfileRegistry,
    selected_profile: Option<&str>,
) -> Vec<SessionConfigOption> {
    let mut options = build_model_config_options(models, selected_model);
    options.push(build_profile_config_option(registry, selected_profile));
    options
}

// ── サーバー状態 ────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PermissionMemory {
    AllowAlways,
    RejectAlways,
}

#[derive(Debug, Clone)]
enum SessionActivity {
    Prompt(CancellationToken),
    Loading,
}

#[cfg(test)]
type ToolExecutorFactory = Arc<dyn Fn(&[McpServer]) -> Arc<dyn ToolExecutor> + Send + Sync>;

pub struct BokkaAcpState {
    pub state_dir: PathBuf,
    pub sessions_dir: PathBuf,
    pub profile: Option<String>,
    pub profiles: BokkaProfileRegistry,
    endpoint_override: Option<String>,
    model_override: Option<Vec<String>>,
    #[cfg(test)]
    tool_executor_factory: Option<ToolExecutorFactory>,
    sessions: Mutex<HashMap<String, SessionFile>>,
    session_tools: Mutex<HashMap<String, Arc<dyn ToolExecutor>>>,
    session_permissions: Mutex<HashMap<String, HashMap<String, PermissionMemory>>>,
    persist_lock: Arc<Mutex<()>>,
    active_sessions: Mutex<HashMap<String, SessionActivity>>,
    next_tool_call_seq: AtomicU64,
}

struct SessionBusyGuard {
    state: Arc<BokkaAcpState>,
    session_id: String,
}

impl Drop for SessionBusyGuard {
    fn drop(&mut self) {
        self.state
            .active_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.session_id);
    }
}

impl BokkaAcpState {
    #[must_use]
    pub fn new(state_dir: PathBuf, profile: Option<String>) -> Self {
        let profiles = BokkaProfileRegistry::load_default();
        let sessions_dir = sessions_dir(&state_dir);
        Self {
            state_dir,
            sessions_dir,
            profile,
            profiles,
            endpoint_override: None,
            model_override: None,
            #[cfg(test)]
            tool_executor_factory: None,
            sessions: Mutex::new(HashMap::new()),
            session_tools: Mutex::new(HashMap::new()),
            session_permissions: Mutex::new(HashMap::new()),
            persist_lock: Arc::new(Mutex::new(())),
            active_sessions: Mutex::new(HashMap::new()),
            next_tool_call_seq: AtomicU64::new(1),
        }
    }

    #[cfg(test)]
    pub fn with_override(
        state_dir: PathBuf,
        endpoint_override: String,
        model_override: Option<Vec<String>>,
    ) -> Self {
        Self::with_override_and_profiles(
            state_dir,
            None,
            BokkaProfileRegistry::builtin(),
            endpoint_override,
            model_override,
        )
    }

    #[cfg(test)]
    pub fn with_override_and_profiles(
        state_dir: PathBuf,
        profile: Option<String>,
        profiles: BokkaProfileRegistry,
        endpoint_override: String,
        model_override: Option<Vec<String>>,
    ) -> Self {
        let sessions_dir = sessions_dir(&state_dir);
        Self {
            state_dir,
            sessions_dir,
            profile,
            profiles,
            endpoint_override: Some(endpoint_override),
            model_override,
            #[cfg(test)]
            tool_executor_factory: None,
            sessions: Mutex::new(HashMap::new()),
            session_tools: Mutex::new(HashMap::new()),
            session_permissions: Mutex::new(HashMap::new()),
            persist_lock: Arc::new(Mutex::new(())),
            active_sessions: Mutex::new(HashMap::new()),
            next_tool_call_seq: AtomicU64::new(1),
        }
    }

    #[cfg(test)]
    pub fn with_tool_executor(mut self, executor: Arc<dyn ToolExecutor>) -> Self {
        self.tool_executor_factory = Some(Arc::new(move |_| Arc::clone(&executor)));
        self
    }

    #[cfg(test)]
    pub fn with_tool_executor_factory(mut self, factory: ToolExecutorFactory) -> Self {
        self.tool_executor_factory = Some(factory);
        self
    }

    fn next_tool_call_seq(&self) -> u64 {
        self.next_tool_call_seq
            .fetch_add(1, AtomicOrdering::Relaxed)
    }

    async fn build_tools_for_servers(
        &self,
        mcp_servers: &[McpServer],
        cwd: Option<&Path>,
    ) -> Arc<dyn ToolExecutor> {
        #[cfg(test)]
        if let Some(ref factory) = self.tool_executor_factory {
            return factory(mcp_servers);
        }
        if mcp_servers.is_empty() {
            return Arc::new(EmptyToolExecutor);
        }
        BokkaMcpHub::connect_all_with_cwd(mcp_servers, cwd).await
    }

    /// 新しい `ToolExecutor` をセッションへ設定し、当該セッションの承認記憶をクリアしたうえで
    /// 旧ハブを返す（呼び出し側は排他ガード解放後に `shutdown().await` する）。
    fn replace_session_tools_take_old(
        &self,
        session_id: &str,
        new_tools: Arc<dyn ToolExecutor>,
    ) -> Option<Arc<dyn ToolExecutor>> {
        self.session_permissions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(session_id);
        self.session_tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(session_id.to_string(), new_tools)
    }

    /// 全セッションの MCP ハブを切断し、承認記憶もクリアする。
    async fn shutdown_all_tools(&self) {
        let hubs: Vec<Arc<dyn ToolExecutor>> = {
            let mut guard = self
                .session_tools
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.drain().map(|(_, hub)| hub).collect()
        };
        self.session_permissions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        let _ = futures::future::join_all(hubs.iter().map(|hub| hub.shutdown())).await;
    }

    fn get_session_tools(&self, session_id: &str) -> Arc<dyn ToolExecutor> {
        self.session_tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .cloned()
            .unwrap_or_else(|| Arc::new(EmptyToolExecutor))
    }

    fn get_permission_memory(
        &self,
        session_id: &str,
        permission_key: &str,
    ) -> Option<PermissionMemory> {
        self.session_permissions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .and_then(|map| map.get(permission_key).copied())
    }

    fn set_permission_memory(&self, session_id: &str, permission_key: &str, mem: PermissionMemory) {
        self.session_permissions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(session_id.to_string())
            .or_default()
            .insert(permission_key.to_string(), mem);
    }

    /// `persist_lock` を保持したまま最新インメモリ状態をスナップショット保存し、
    /// `prompt` 完了と設定変更の `rename` 逆転による Lost Update を防ぐ。
    fn persist_session(&self, session_id: &str, context: &str) {
        let _persist_guard = self
            .persist_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshot = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .cloned();
        if let Some(session) = snapshot
            && let Err(e) = save_session_file(&self.sessions_dir, &session)
        {
            tracing::warn!("bokka-acp session {context} 保存失敗: {e}");
        }
    }

    fn resolve_profile_id_with_warn(&self, requested: Option<&str>) -> String {
        match requested {
            Some(id) if self.profiles.get(id).is_some() => id.to_string(),
            Some(id) => {
                tracing::warn!(
                    profile = %id,
                    "未知の bokka profile のため default にフォールバックします"
                );
                DEFAULT_PROFILE_ID.to_string()
            }
            None => DEFAULT_PROFILE_ID.to_string(),
        }
    }

    fn select_initial_model(&self, profile_id: &str, models: &[String]) -> Option<String> {
        let choices = sorted_chat_models(models);
        if let Some(preferred) = self
            .profiles
            .resolve(Some(profile_id))
            .resolve_preferred_model(&choices)
        {
            return Some(preferred);
        }
        select_chat_model(models)
    }

    async fn resolve_endpoint_and_models(&self) -> (String, Vec<String>) {
        let base_url = if let Some(ref ep) = self.endpoint_override {
            ep.clone()
        } else {
            let mut status = read_status(&self.state_dir);
            if let Some(ref mut st) = status {
                normalize_status_liveness(st);
            }
            let settings = ResidentSettings::from_env();
            resolve_infer_base_url(settings.override_url.as_deref(), None, status.as_ref())
        };
        let models = if let Some(ref list) = self.model_override {
            list.clone()
        } else {
            let probe = probe_models(&base_url, PROBE_TIMEOUT).await;
            probe.models
        };
        (base_url, models)
    }

    fn begin_prompt(
        self: &Arc<Self>,
        session_id: &str,
    ) -> Result<(CancellationToken, SessionBusyGuard), Error> {
        let mut active = self
            .active_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = active.get(session_id) {
            let msg = match existing {
                SessionActivity::Prompt(_) => "prompt already in progress for this session",
                SessionActivity::Loading => "session load already in progress for this session",
            };
            return Err(Error::invalid_request().data(msg.to_string()));
        }
        let token = CancellationToken::new();
        active.insert(
            session_id.to_string(),
            SessionActivity::Prompt(token.clone()),
        );
        Ok((
            token,
            SessionBusyGuard {
                state: Arc::clone(self),
                session_id: session_id.to_string(),
            },
        ))
    }

    fn begin_load(self: &Arc<Self>, session_id: &str) -> Result<SessionBusyGuard, Error> {
        let mut active = self
            .active_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = active.get(session_id) {
            let msg = match existing {
                SessionActivity::Prompt(_) => "prompt already in progress for this session",
                SessionActivity::Loading => "session load already in progress for this session",
            };
            return Err(Error::invalid_request().data(msg.to_string()));
        }
        active.insert(session_id.to_string(), SessionActivity::Loading);
        Ok(SessionBusyGuard {
            state: Arc::clone(self),
            session_id: session_id.to_string(),
        })
    }

    fn cancel_prompt(&self, session_id: &str) {
        let token = self
            .active_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .and_then(|activity| match activity {
                SessionActivity::Prompt(token) => Some(token.clone()),
                SessionActivity::Loading => None,
            });
        if let Some(token) = token {
            token.cancel();
        }
    }

    fn cancel_all_prompts(&self) {
        let tokens: Vec<CancellationToken> = self
            .active_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .filter_map(|activity| match activity {
                SessionActivity::Prompt(token) => Some(token.clone()),
                SessionActivity::Loading => None,
            })
            .collect();
        for token in tokens {
            token.cancel();
        }
    }
}

// ── ACP サーバー配線 ────────────────────────────────────────────────────────────────────────

fn extract_prompt_text(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn send_chunk(
    cx: &ConnectionTo<Client>,
    session_id: &str,
    segment: StreamSegment,
) -> Result<(), Error> {
    let update = match segment {
        StreamSegment::Thought(text) => SessionUpdate::AgentThoughtChunk(ContentChunk::new(
            ContentBlock::Text(TextContent::new(text)),
        )),
        StreamSegment::Message(text) => SessionUpdate::AgentMessageChunk(ContentChunk::new(
            ContentBlock::Text(TextContent::new(text)),
        )),
    };
    cx.send_notification(SessionNotification::new(
        SessionId::new(session_id.to_string()),
        update,
    ))
}

fn replay_messages(cx: &ConnectionTo<Client>, session: &SessionFile) -> Result<(), Error> {
    let sid = SessionId::new(session.id.clone());
    for msg in &session.messages {
        if msg.content.is_empty() {
            continue;
        }
        let chunk = ContentChunk::new(ContentBlock::Text(TextContent::new(msg.content.clone())));
        let update = match msg.role {
            MessageRole::User => SessionUpdate::UserMessageChunk(chunk),
            MessageRole::Assistant => SessionUpdate::AgentMessageChunk(chunk),
        };
        cx.send_notification(SessionNotification::new(sid.clone(), update))?;
    }
    Ok(())
}

fn send_tool_call_pending(
    cx: &ConnectionTo<Client>,
    session_id: &str,
    tool_call_id: &ToolCallId,
    title: &str,
    name: &str,
    kind: ToolKind,
    raw_input: serde_json::Value,
) -> Result<(), Error> {
    let call = ToolCall::new(tool_call_id.clone(), title.to_string())
        .name(name.to_string())
        .kind(kind)
        .status(ToolCallStatus::Pending)
        .raw_input(raw_input);
    cx.send_notification(SessionNotification::new(
        SessionId::new(session_id.to_string()),
        SessionUpdate::ToolCall(call),
    ))
}

fn send_tool_call_update(
    cx: &ConnectionTo<Client>,
    session_id: &str,
    tool_call_id: &ToolCallId,
    status: ToolCallStatus,
    content_text: Option<&str>,
    raw_output: Option<serde_json::Value>,
) -> Result<(), Error> {
    let mut fields = ToolCallUpdateFields::new().status(status);
    if let Some(text) = content_text {
        fields = fields.content(vec![ToolCallContent::Content(Content::new(
            ContentBlock::Text(TextContent::new(text.to_string())),
        ))]);
    }
    if let Some(raw) = raw_output {
        fields = fields.raw_output(raw);
    }
    let update = ToolCallUpdate::new(tool_call_id.clone(), fields);
    cx.send_notification(SessionNotification::new(
        SessionId::new(session_id.to_string()),
        SessionUpdate::ToolCallUpdate(update),
    ))
}

fn permission_options() -> Vec<PermissionOption> {
    vec![
        PermissionOption::new(
            PERM_ALLOW_ONCE,
            "今回のみ許可",
            PermissionOptionKind::AllowOnce,
        ),
        PermissionOption::new(
            PERM_ALLOW_ALWAYS,
            "このセッションでは常に許可",
            PermissionOptionKind::AllowAlways,
        ),
        PermissionOption::new(
            PERM_REJECT_ONCE,
            "今回のみ拒否",
            PermissionOptionKind::RejectOnce,
        ),
        PermissionOption::new(
            PERM_REJECT_ALWAYS,
            "このセッションでは常に拒否",
            PermissionOptionKind::RejectAlways,
        ),
    ]
}

enum PermissionCheckResult {
    Allowed,
    Rejected(String),
    Cancelled,
}

async fn check_tool_permission(
    state: &BokkaAcpState,
    cx: &ConnectionTo<Client>,
    session_id: &str,
    tool_call_id: &ToolCallId,
    route: &ToolRoute,
    raw_input: &serde_json::Value,
    cancel: &CancellationToken,
) -> PermissionCheckResult {
    if route.read_only {
        return PermissionCheckResult::Allowed;
    }
    match state.get_permission_memory(session_id, &route.permission_key) {
        Some(PermissionMemory::AllowAlways) => return PermissionCheckResult::Allowed,
        Some(PermissionMemory::RejectAlways) => {
            return PermissionCheckResult::Rejected(
                "このセッションではこのツールの実行が拒否されています。".to_string(),
            );
        }
        None => {}
    }

    let update = ToolCallUpdate::new(
        tool_call_id.clone(),
        ToolCallUpdateFields::new()
            .title(route.display_title())
            .name(route.function_name.clone())
            .kind(route.kind)
            .status(ToolCallStatus::Pending)
            .raw_input(raw_input.clone()),
    );
    let req = RequestPermissionRequest::new(
        SessionId::new(session_id.to_string()),
        update,
        permission_options(),
    );

    let resp: Result<RequestPermissionResponse, Error> = tokio::select! {
        biased;
        _ = cancel.cancelled() => return PermissionCheckResult::Cancelled,
        res = cx.send_request(req).block_task() => res,
    };

    match resp {
        Ok(perm) => match perm.outcome {
            RequestPermissionOutcome::Cancelled => PermissionCheckResult::Cancelled,
            RequestPermissionOutcome::Selected(sel) => {
                let chosen: &str = sel.option_id.0.as_ref();
                match chosen {
                    PERM_ALLOW_ONCE => PermissionCheckResult::Allowed,
                    PERM_ALLOW_ALWAYS => {
                        state.set_permission_memory(
                            session_id,
                            &route.permission_key,
                            PermissionMemory::AllowAlways,
                        );
                        PermissionCheckResult::Allowed
                    }
                    PERM_REJECT_ONCE => PermissionCheckResult::Rejected(
                        "ユーザーによりツール実行が拒否されました。".to_string(),
                    ),
                    PERM_REJECT_ALWAYS => {
                        state.set_permission_memory(
                            session_id,
                            &route.permission_key,
                            PermissionMemory::RejectAlways,
                        );
                        PermissionCheckResult::Rejected(
                            "ユーザーによりツール実行が拒否されました（このセッションでは常に拒否）。"
                                .to_string(),
                        )
                    }
                    other => {
                        tracing::warn!(
                            option_id = %other,
                            "未知の permission option_id のため安全側で拒否します"
                        );
                        PermissionCheckResult::Rejected(
                            "承認応答が不明な選択肢のため実行を拒否しました。".to_string(),
                        )
                    }
                }
            }
            _ => PermissionCheckResult::Rejected(
                "未対応の承認応答のため実行を拒否しました。".to_string(),
            ),
        },
        Err(e) => {
            tracing::warn!(
                tool = %route.function_name,
                "request_permission 失敗のため安全側で拒否します: {e}"
            );
            PermissionCheckResult::Rejected(format!(
                "承認リクエストに失敗したため実行しませんでした: {e}"
            ))
        }
    }
}

enum RoundOutcome {
    EndTurn {
        assistant_text: String,
        truncated: bool,
    },
    ToolCalls {
        assistant_text: String,
        tool_calls: Vec<AssembledToolCall>,
    },
    Cancelled {
        assistant_text: String,
    },
    Failed {
        assistant_text: String,
        error: String,
    },
}

enum PromptTurnOutcome {
    EndTurn {
        assistant_text: String,
        truncated: bool,
    },
    MaxTurnRequests {
        assistant_text: String,
    },
    Cancelled {
        assistant_text: String,
    },
    Failed {
        assistant_text: String,
        error: String,
    },
}

fn parse_tool_arguments(raw_args: &str) -> (serde_json::Value, Result<serde_json::Value, String>) {
    let trimmed = raw_args.trim();
    if trimmed.is_empty() {
        let obj = serde_json::json!({});
        return (obj.clone(), Ok(obj));
    }
    match serde_json::from_str::<serde_json::Value>(trimmed) {
        Ok(val @ serde_json::Value::Object(_)) => (val.clone(), Ok(val)),
        Ok(other) => (
            other.clone(),
            Err(format!(
                "ツール引数は JSON オブジェクトである必要があります: {other}"
            )),
        ),
        Err(e) => (
            serde_json::json!({ "_raw": raw_args }),
            Err(format!("ツール引数 JSON の解析に失敗しました: {e}")),
        ),
    }
}

struct PromptTurnParams<'a> {
    session_id: &'a str,
    url: &'a str,
    model: &'a str,
    profile: &'a BokkaProfile,
    history_snapshot: &'a [StoredMessage],
    tools: Arc<dyn ToolExecutor>,
}

async fn run_prompt_with_tools(
    state: &BokkaAcpState,
    cx: &ConnectionTo<Client>,
    params: PromptTurnParams<'_>,
    cancel: &CancellationToken,
) -> PromptTurnOutcome {
    let PromptTurnParams {
        session_id,
        url,
        model,
        profile,
        history_snapshot,
        tools,
    } = params;
    let prefill_think = model_uses_prefill_think(model);
    let openai_tools: Vec<serde_json::Value> = tools
        .list_tools()
        .iter()
        .map(ToolRoute::to_openai_tool)
        .collect();
    let mut extra_messages: Vec<serde_json::Value> = Vec::new();
    let mut extra_messages_bytes: usize = 0;
    let mut used_openai_ids: HashSet<String> = HashSet::new();
    let mut accumulated_text = String::new();

    let push_extra = |extra: &mut Vec<serde_json::Value>,
                      bytes: &mut usize,
                      msg: serde_json::Value|
     -> Result<(), String> {
        let len = serde_json::to_string(&msg).map_or(usize::MAX, |s| s.len());
        if bytes.saturating_add(len) > MAX_EXTRA_MESSAGES_BYTES {
            return Err(format!(
                "ターン内のツール履歴が上限サイズ（{MAX_EXTRA_MESSAGES_BYTES} bytes）を超えました"
            ));
        }
        *bytes = bytes.saturating_add(len);
        extra.push(msg);
        Ok(())
    };

    for round in 0..MAX_TOOL_ROUNDS {
        if cancel.is_cancelled() {
            return PromptTurnOutcome::Cancelled {
                assistant_text: accumulated_text,
            };
        }
        let body = build_chat_request_body_with_tools(
            model,
            profile,
            history_snapshot,
            &extra_messages,
            &openai_tools,
        );
        let round_outcome = stream_chat_completion(url, &body, prefill_think, cancel, |segment| {
            send_chunk(cx, session_id, segment)
        })
        .await;

        match round_outcome {
            RoundOutcome::EndTurn {
                assistant_text,
                truncated,
            } => {
                accumulated_text.push_str(&assistant_text);
                return PromptTurnOutcome::EndTurn {
                    assistant_text: accumulated_text,
                    truncated,
                };
            }
            RoundOutcome::Cancelled { assistant_text } => {
                accumulated_text.push_str(&assistant_text);
                return PromptTurnOutcome::Cancelled {
                    assistant_text: accumulated_text,
                };
            }
            RoundOutcome::Failed {
                assistant_text,
                error,
            } => {
                accumulated_text.push_str(&assistant_text);
                return PromptTurnOutcome::Failed {
                    assistant_text: accumulated_text,
                    error,
                };
            }
            RoundOutcome::ToolCalls {
                assistant_text,
                tool_calls,
            } => {
                accumulated_text.push_str(&assistant_text);
                let assistant_content = if assistant_text.is_empty() {
                    serde_json::Value::Null
                } else {
                    serde_json::Value::String(assistant_text)
                };

                // 全ツール呼び出しに対してセッション内一意な ACP ToolCallId と
                // ターン内一意な OpenAI tool_call_id を先に確定し、空 arguments を "{}" へ正規化する。
                let normalized: Vec<(AssembledToolCall, ToolCallId, String, String)> = tool_calls
                    .into_iter()
                    .enumerate()
                    .map(|(idx, tc)| {
                        let acp_seq = state.next_tool_call_seq();
                        let acp_id = ToolCallId::new(format!("bokka_tc_{acp_seq}"));
                        let raw_id = tc.id.trim();
                        let openai_id =
                            if !raw_id.is_empty() && used_openai_ids.insert(raw_id.to_string()) {
                                raw_id.to_string()
                            } else {
                                let mut attempt = acp_seq;
                                loop {
                                    let candidate = format!("call_r{round}_{idx}_{attempt}");
                                    if used_openai_ids.insert(candidate.clone()) {
                                        break candidate;
                                    }
                                    attempt = attempt.saturating_add(1);
                                }
                            };
                        let norm_args = if tc.arguments.trim().is_empty() {
                            "{}".to_string()
                        } else {
                            tc.arguments.clone()
                        };
                        (tc, acp_id, openai_id, norm_args)
                    })
                    .collect();

                let tool_calls_json: Vec<serde_json::Value> = normalized
                    .iter()
                    .map(|(tc, _, openai_id, norm_args)| {
                        serde_json::json!({
                            "id": openai_id,
                            "type": "function",
                            "function": {
                                "name": tc.name,
                                "arguments": norm_args,
                            },
                        })
                    })
                    .collect();
                if let Err(err) = push_extra(
                    &mut extra_messages,
                    &mut extra_messages_bytes,
                    serde_json::json!({
                        "role": "assistant",
                        "content": assistant_content,
                        "tool_calls": tool_calls_json,
                    }),
                ) {
                    return PromptTurnOutcome::Failed {
                        assistant_text: accumulated_text,
                        error: err,
                    };
                }

                for (tc, acp_id, openai_id, norm_args) in normalized {
                    if cancel.is_cancelled() {
                        return PromptTurnOutcome::Cancelled {
                            assistant_text: accumulated_text,
                        };
                    }
                    let (raw_input, parsed_args) = parse_tool_arguments(&norm_args);

                    let Some(route) = tools.get_route(&tc.name) else {
                        let msg = format!("エラー: 未知のツール '{}' です。", tc.name);
                        let _ = send_tool_call_pending(
                            cx,
                            session_id,
                            &acp_id,
                            &tc.name,
                            &tc.name,
                            ToolKind::Other,
                            raw_input,
                        );
                        let _ = send_tool_call_update(
                            cx,
                            session_id,
                            &acp_id,
                            ToolCallStatus::Failed,
                            Some(&msg),
                            None,
                        );
                        if let Err(err) = push_extra(
                            &mut extra_messages,
                            &mut extra_messages_bytes,
                            serde_json::json!({
                                "role": "tool",
                                "tool_call_id": openai_id,
                                "content": msg,
                            }),
                        ) {
                            return PromptTurnOutcome::Failed {
                                assistant_text: accumulated_text,
                                error: err,
                            };
                        }
                        continue;
                    };

                    let title = route.display_title();
                    if let Err(e) = send_tool_call_pending(
                        cx,
                        session_id,
                        &acp_id,
                        &title,
                        &route.function_name,
                        route.kind,
                        raw_input.clone(),
                    ) {
                        return PromptTurnOutcome::Failed {
                            assistant_text: accumulated_text,
                            error: format!("ACP 通知送信失敗: {e}"),
                        };
                    }

                    let args_value = match parsed_args {
                        Ok(val) => val,
                        Err(err_msg) => {
                            let _ = send_tool_call_update(
                                cx,
                                session_id,
                                &acp_id,
                                ToolCallStatus::Failed,
                                Some(&err_msg),
                                None,
                            );
                            if let Err(err) = push_extra(
                                &mut extra_messages,
                                &mut extra_messages_bytes,
                                serde_json::json!({
                                    "role": "tool",
                                    "tool_call_id": openai_id,
                                    "content": err_msg,
                                }),
                            ) {
                                return PromptTurnOutcome::Failed {
                                    assistant_text: accumulated_text,
                                    error: err,
                                };
                            }
                            continue;
                        }
                    };

                    match check_tool_permission(
                        state, cx, session_id, &acp_id, &route, &raw_input, cancel,
                    )
                    .await
                    {
                        PermissionCheckResult::Allowed => {}
                        PermissionCheckResult::Rejected(reason) => {
                            let _ = send_tool_call_update(
                                cx,
                                session_id,
                                &acp_id,
                                ToolCallStatus::Failed,
                                Some(&reason),
                                None,
                            );
                            if let Err(err) = push_extra(
                                &mut extra_messages,
                                &mut extra_messages_bytes,
                                serde_json::json!({
                                    "role": "tool",
                                    "tool_call_id": openai_id,
                                    "content": reason,
                                }),
                            ) {
                                return PromptTurnOutcome::Failed {
                                    assistant_text: accumulated_text,
                                    error: err,
                                };
                            }
                            continue;
                        }
                        PermissionCheckResult::Cancelled => {
                            let _ = send_tool_call_update(
                                cx,
                                session_id,
                                &acp_id,
                                ToolCallStatus::Failed,
                                Some("キャンセルされました"),
                                None,
                            );
                            return PromptTurnOutcome::Cancelled {
                                assistant_text: accumulated_text,
                            };
                        }
                    }

                    if let Err(e) = send_tool_call_update(
                        cx,
                        session_id,
                        &acp_id,
                        ToolCallStatus::InProgress,
                        None,
                        None,
                    ) {
                        return PromptTurnOutcome::Failed {
                            assistant_text: accumulated_text,
                            error: format!("ACP 通知送信失敗: {e}"),
                        };
                    }

                    let outcome = tools.call_tool(&route, args_value, cancel).await;
                    if cancel.is_cancelled() {
                        let _ = send_tool_call_update(
                            cx,
                            session_id,
                            &acp_id,
                            ToolCallStatus::Failed,
                            Some("キャンセルされました"),
                            None,
                        );
                        return PromptTurnOutcome::Cancelled {
                            assistant_text: accumulated_text,
                        };
                    }

                    let final_status = if outcome.is_error {
                        ToolCallStatus::Failed
                    } else {
                        ToolCallStatus::Completed
                    };
                    if let Err(e) = send_tool_call_update(
                        cx,
                        session_id,
                        &acp_id,
                        final_status,
                        Some(&outcome.content),
                        outcome.raw_output,
                    ) {
                        return PromptTurnOutcome::Failed {
                            assistant_text: accumulated_text,
                            error: format!("ACP 通知送信失敗: {e}"),
                        };
                    }
                    if let Err(err) = push_extra(
                        &mut extra_messages,
                        &mut extra_messages_bytes,
                        serde_json::json!({
                            "role": "tool",
                            "tool_call_id": openai_id,
                            "content": outcome.content,
                        }),
                    ) {
                        return PromptTurnOutcome::Failed {
                            assistant_text: accumulated_text,
                            error: err,
                        };
                    }
                }
            }
        }
    }

    PromptTurnOutcome::MaxTurnRequests {
        assistant_text: accumulated_text,
    }
}

async fn stream_chat_completion(
    url: &str,
    body: &serde_json::Value,
    prefill_think: bool,
    cancel: &CancellationToken,
    mut on_segment: impl FnMut(StreamSegment) -> Result<(), Error>,
) -> RoundOutcome {
    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return RoundOutcome::Failed {
                assistant_text: String::new(),
                error: format!("HTTP クライアント初期化失敗: {e}"),
            };
        }
    };

    let send_res = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            return RoundOutcome::Cancelled { assistant_text: String::new() };
        }
        res = tokio::time::timeout(HEADER_TIMEOUT, client.post(url).json(body).send()) => res,
    };
    let mut resp = match send_res {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            return RoundOutcome::Failed {
                assistant_text: String::new(),
                error: format!("推論サーバーへの接続に失敗しました: {e}"),
            };
        }
        Err(_) => {
            return RoundOutcome::Failed {
                assistant_text: String::new(),
                error: "推論サーバーの応答ヘッダがタイムアウトしました（60s）".to_string(),
            };
        }
    };

    if !resp.status().is_success() {
        let status = resp.status();
        let detail = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return RoundOutcome::Cancelled { assistant_text: String::new() };
            }
            text = read_error_body_capped(resp, MAX_ERROR_BODY_BYTES) => text,
        };
        let detail = truncate_error_body(&detail);
        let msg = if detail.is_empty() {
            format!("推論サーバーがエラーを返しました (HTTP {status})")
        } else {
            format!("推論サーバーがエラーを返しました (HTTP {status}): {detail}")
        };
        return RoundOutcome::Failed {
            assistant_text: String::new(),
            error: msg,
        };
    }

    let mut parser = SseParser::new();
    let mut splitter = ThinkSplitter::with_prefill_think(prefill_think);
    let mut tool_acc = ToolCallAccumulator::new();
    let mut assistant_text = String::new();
    let mut total_bytes = 0usize;
    let mut truncated = false;
    let mut done = false;

    loop {
        if cancel.is_cancelled() {
            return RoundOutcome::Cancelled { assistant_text };
        }
        let next_chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return RoundOutcome::Cancelled { assistant_text };
            }
            res = tokio::time::timeout(CHUNK_TIMEOUT, resp.chunk()) => res,
        };
        let chunk = match next_chunk {
            Ok(Ok(Some(c))) => c,
            Ok(Ok(None)) => break,
            Ok(Err(e)) => {
                return RoundOutcome::Failed {
                    assistant_text,
                    error: format!("ストリーミング受信エラー: {e}"),
                };
            }
            Err(_) => {
                return RoundOutcome::Failed {
                    assistant_text,
                    error: "ストリーミング応答がタイムアウトしました".to_string(),
                };
            }
        };

        let events = parser.push_bytes(&chunk);
        for ev in events {
            match ev {
                SseEvent::Reasoning(text) => {
                    total_bytes = total_bytes.saturating_add(text.len());
                    if total_bytes > MAX_RESPONSE_BYTES {
                        truncated = true;
                        done = true;
                        break;
                    }
                    for seg in splitter.mark_reasoning_separated() {
                        if let StreamSegment::Message(ref m) = seg {
                            assistant_text.push_str(m);
                        }
                        if let Err(e) = on_segment(seg) {
                            return RoundOutcome::Failed {
                                assistant_text,
                                error: format!("ACP 通知送信失敗: {e}"),
                            };
                        }
                    }
                    if let Err(e) = on_segment(StreamSegment::Thought(text)) {
                        return RoundOutcome::Failed {
                            assistant_text,
                            error: format!("ACP 通知送信失敗: {e}"),
                        };
                    }
                }
                SseEvent::Delta(text) => {
                    total_bytes = total_bytes.saturating_add(text.len());
                    if total_bytes > MAX_RESPONSE_BYTES {
                        truncated = true;
                        done = true;
                        break;
                    }
                    for seg in splitter.push(&text) {
                        if let StreamSegment::Message(ref m) = seg {
                            assistant_text.push_str(m);
                        }
                        if let Err(e) = on_segment(seg) {
                            return RoundOutcome::Failed {
                                assistant_text,
                                error: format!("ACP 通知送信失敗: {e}"),
                            };
                        }
                    }
                }
                SseEvent::ToolCallDelta(tc) => {
                    tool_acc.push(tc);
                }
                SseEvent::FinishReason(_) => {}
                SseEvent::Error(msg) => {
                    return RoundOutcome::Failed {
                        assistant_text,
                        error: msg,
                    };
                }
                SseEvent::Done => {
                    done = true;
                    break;
                }
            }
        }
        if done {
            break;
        }
    }

    if !done {
        for ev in parser.finish() {
            match ev {
                SseEvent::Reasoning(text) => {
                    for seg in splitter.mark_reasoning_separated() {
                        if let StreamSegment::Message(ref m) = seg {
                            assistant_text.push_str(m);
                        }
                        if let Err(e) = on_segment(seg) {
                            return RoundOutcome::Failed {
                                assistant_text,
                                error: format!("ACP 通知送信失敗: {e}"),
                            };
                        }
                    }
                    if let Err(e) = on_segment(StreamSegment::Thought(text)) {
                        return RoundOutcome::Failed {
                            assistant_text,
                            error: format!("ACP 通知送信失敗: {e}"),
                        };
                    }
                }
                SseEvent::Delta(text) => {
                    for seg in splitter.push(&text) {
                        if let StreamSegment::Message(ref m) = seg {
                            assistant_text.push_str(m);
                        }
                        if let Err(e) = on_segment(seg) {
                            return RoundOutcome::Failed {
                                assistant_text,
                                error: format!("ACP 通知送信失敗: {e}"),
                            };
                        }
                    }
                }
                SseEvent::ToolCallDelta(tc) => {
                    tool_acc.push(tc);
                }
                SseEvent::FinishReason(_) => {}
                SseEvent::Error(msg) => {
                    return RoundOutcome::Failed {
                        assistant_text,
                        error: msg,
                    };
                }
                SseEvent::Done => break,
            }
        }
    }

    for seg in splitter.finish() {
        if let StreamSegment::Message(ref m) = seg {
            assistant_text.push_str(m);
        }
        if let Err(e) = on_segment(seg) {
            return RoundOutcome::Failed {
                assistant_text,
                error: format!("ACP 通知送信失敗: {e}"),
            };
        }
    }

    let tool_calls = match tool_acc.finish() {
        Ok(calls) => calls,
        Err(error) => {
            return RoundOutcome::Failed {
                assistant_text,
                error,
            };
        }
    };
    if !tool_calls.is_empty() && !truncated {
        RoundOutcome::ToolCalls {
            assistant_text,
            tool_calls,
        }
    } else {
        RoundOutcome::EndTurn {
            assistant_text,
            truncated,
        }
    }
}

/// 保存済み `session.model` を利用可能なチャットモデル一覧と同期する。
/// 一覧が非空で保存済みモデルが含まれない場合は先頭（PLaMo 第一）へ切り替える。
fn sync_selected_model(
    session: &mut SessionFile,
    models: &[String],
    profile: &BokkaProfile,
) -> Option<String> {
    let choices = sorted_chat_models(models);
    if !choices.is_empty() {
        let valid = session
            .model
            .as_deref()
            .is_some_and(|m| choices.iter().any(|c| c == m));
        if !valid {
            session.model = profile
                .resolve_preferred_model(&choices)
                .or_else(|| choices.first().cloned());
            session.model_explicit = false;
        }
    } else if session
        .model
        .as_deref()
        .is_some_and(|m| chat_model_rank(m).is_none())
    {
        session.model = None;
        session.model_explicit = false;
    }
    session.model.clone()
}

/// 指定した transport で `vp-bokka` ACP サーバーを実行する。
pub async fn run_with_transport(
    state: Arc<BokkaAcpState>,
    transport: impl ConnectTo<Agent> + 'static,
) -> Result<(), Error> {
    let new_state = Arc::clone(&state);
    let load_state = Arc::clone(&state);
    let config_state = Arc::clone(&state);
    let prompt_state = Arc::clone(&state);
    let cancel_state = Arc::clone(&state);

    let result = Agent
        .v1()
        .name("vp-bokka")
        .on_receive_request(
            async move |req: InitializeRequest, responder, _cx| {
                responder.respond(
                    InitializeResponse::new(req.protocol_version)
                        .agent_info(
                            Implementation::new("vp-bokka", env!("CARGO_PKG_VERSION"))
                                .title("Bokka"),
                        )
                        .agent_capabilities(AgentCapabilities::new().load_session(true)),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: NewSessionRequest, responder, cx| {
                let state = Arc::clone(&new_state);
                let mcp_servers = req.mcp_servers;
                let cwd = req.cwd;
                cx.spawn(async move {
                    let (_, models) = state.resolve_endpoint_and_models().await;
                    let tools = state
                        .build_tools_for_servers(&mcp_servers, Some(&cwd))
                        .await;
                    let profile_id = state.resolve_profile_id_with_warn(state.profile.as_deref());
                    let selected_model = state.select_initial_model(&profile_id, &models);
                    let id = uuid::Uuid::new_v4().to_string();
                    let session = SessionFile::with_profile(
                        id.clone(),
                        selected_model.clone(),
                        Some(profile_id.clone()),
                    );
                    state
                        .sessions
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(id.clone(), session);
                    let old = state.replace_session_tools_take_old(&id, tools);
                    if let Some(old_hub) = old {
                        old_hub.shutdown().await;
                    }
                    state.persist_session(&id, "初期");
                    let config_options = build_session_config_options(
                        &models,
                        selected_model.as_deref(),
                        &state.profiles,
                        Some(profile_id.as_str()),
                    );
                    let _ = responder
                        .respond(NewSessionResponse::new(id).config_options(config_options));
                    Ok(())
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: LoadSessionRequest, responder, cx| {
                let state = Arc::clone(&load_state);
                let id = req.session_id.to_string();
                let mcp_servers = req.mcp_servers;
                let cwd = req.cwd;
                let load_guard = match state.begin_load(&id) {
                    Ok(g) => g,
                    Err(e) => return responder.respond_with_error(e),
                };
                let cx = cx.clone();
                cx.clone().spawn(async move {
                    let mut session = match load_session_file(&state.sessions_dir, &id) {
                        Ok(s) => s,
                        Err(e) => {
                            drop(load_guard);
                            let _ = responder
                                .respond_with_error(Error::invalid_params().data(e.to_string()));
                            return Ok(());
                        }
                    };
                    let (_, models) = state.resolve_endpoint_and_models().await;
                    let tools = state
                        .build_tools_for_servers(&mcp_servers, Some(&cwd))
                        .await;
                    let profile_id = state.resolve_profile_id_with_warn(session.profile.as_deref());
                    session.profile = Some(profile_id.clone());
                    let active_profile = state.profiles.resolve(Some(&profile_id));
                    let synced = sync_selected_model(&mut session, &models, active_profile);
                    if let Err(e) = replay_messages(&cx, &session) {
                        drop(load_guard);
                        tools.shutdown().await;
                        let _ = responder.respond_with_error(e);
                        return Ok(());
                    }
                    let config_options = build_session_config_options(
                        &models,
                        synced.as_deref(),
                        &state.profiles,
                        Some(profile_id.as_str()),
                    );
                    state
                        .sessions
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(id.clone(), session);
                    let old_hub = state.replace_session_tools_take_old(&id, tools);
                    // 排他ガード解放後に旧 MCP ハブを終了する（ロック保持中の await を避ける）
                    drop(load_guard);
                    if let Some(hub) = old_hub {
                        hub.shutdown().await;
                    }
                    let _ = responder
                        .respond(LoadSessionResponse::new().config_options(config_options));
                    Ok(())
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: SetSessionConfigOptionRequest, responder, cx| {
                let state = Arc::clone(&config_state);
                cx.spawn(async move {
                    let id = req.session_id.to_string();
                    let config_id = req.config_id.0.as_ref().to_string();
                    let value = match req.value {
                        SessionConfigOptionValue::ValueId { value } => value.0.trim().to_string(),
                        _ => {
                            let _ =
                                responder.respond_with_error(Error::invalid_params().data(
                                    format!("{config_id} には文字列の選択値を指定してください"),
                                ));
                            return Ok(());
                        }
                    };
                    if value.is_empty() {
                        let _ = responder.respond_with_error(
                            Error::invalid_params().data(format!("{config_id} が空です")),
                        );
                        return Ok(());
                    }

                    match config_id.as_str() {
                        CONFIG_ID_MODEL => {
                            let (_, models) = state.resolve_endpoint_and_models().await;
                            let sorted = sorted_chat_models(&models);
                            if chat_model_rank(&value).is_none()
                                || (!sorted.is_empty() && !sorted.iter().any(|m| m == &value))
                            {
                                let _ = responder.respond_with_error(
                                    Error::invalid_params()
                                        .data(format!("利用できないモデルです: {value}")),
                                );
                                return Ok(());
                            }

                            let updated = {
                                let mut guard = state
                                    .sessions
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                let Some(session) = guard.get_mut(&id) else {
                                    let _ = responder.respond_with_error(
                                        Error::invalid_params()
                                            .data(format!("session が見つかりません: {id}")),
                                    );
                                    return Ok(());
                                };
                                session.model = Some(value.clone());
                                session.model_explicit = true;
                                session.updated_at_ms = now_epoch_ms();
                                session.clone()
                            };
                            state.persist_session(&id, "model");
                            let config_options = build_session_config_options(
                                &models,
                                Some(value.as_str()),
                                &state.profiles,
                                updated.profile.as_deref(),
                            );
                            let _ = responder
                                .respond(SetSessionConfigOptionResponse::new(config_options));
                        }
                        CONFIG_ID_PROFILE => {
                            let Some(target_profile) = state.profiles.get(&value).cloned() else {
                                let _ =
                                    responder
                                        .respond_with_error(Error::invalid_params().data(format!(
                                            "利用できないプロファイルです: {value}"
                                        )));
                                return Ok(());
                            };
                            let (_, models) = state.resolve_endpoint_and_models().await;
                            let choices = sorted_chat_models(&models);

                            let updated = {
                                let mut guard = state
                                    .sessions
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                let Some(session) = guard.get_mut(&id) else {
                                    let _ = responder.respond_with_error(
                                        Error::invalid_params()
                                            .data(format!("session が見つかりません: {id}")),
                                    );
                                    return Ok(());
                                };
                                session.profile = Some(target_profile.id.clone());
                                // ユーザーがモデルを明示選択していない場合のみ推奨モデルへ追従する。
                                if !session.model_explicit
                                    && let Some(preferred) =
                                        target_profile.resolve_preferred_model(&choices)
                                {
                                    session.model = Some(preferred);
                                }
                                session.updated_at_ms = now_epoch_ms();
                                session.clone()
                            };
                            state.persist_session(&id, "profile");
                            let config_options = build_session_config_options(
                                &models,
                                updated.model.as_deref(),
                                &state.profiles,
                                updated.profile.as_deref(),
                            );
                            let _ = responder
                                .respond(SetSessionConfigOptionResponse::new(config_options));
                        }
                        _ => {
                            let _ = responder.respond_with_error(
                                Error::invalid_params()
                                    .data(format!("未対応の設定項目です: {config_id}")),
                            );
                        }
                    }
                    Ok(())
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: PromptRequest, responder, cx| {
                let state = Arc::clone(&prompt_state);
                let sid = req.session_id.to_string();
                let prompt_text = extract_prompt_text(&req.prompt);
                if prompt_text.trim().is_empty() {
                    return responder.respond_with_error(
                        Error::invalid_params().data("空のプロンプトは送信できません".to_string()),
                    );
                }
                let exists = state
                    .sessions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .contains_key(&sid);
                if !exists {
                    return responder.respond_with_error(
                        Error::invalid_params().data(format!("session が見つかりません: {sid}")),
                    );
                }
                let (cancel, guard) = match state.begin_prompt(&sid) {
                    Ok(pair) => pair,
                    Err(e) => return responder.respond_with_error(e),
                };

                let cx_task = cx.clone();
                cx.spawn(async move {
                    let _guard = guard;
                    let user_msg = StoredMessage {
                        role: MessageRole::User,
                        content: prompt_text.clone(),
                        created_at_ms: now_epoch_ms(),
                        error: None,
                    };

                    let (base_url, models) = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            let _ = responder.respond(PromptResponse::new(StopReason::Cancelled));
                            return Ok(());
                        }
                        res = state.resolve_endpoint_and_models() => res,
                    };
                    if cancel.is_cancelled() {
                        let _ = responder.respond(PromptResponse::new(StopReason::Cancelled));
                        return Ok(());
                    }

                    let url = match build_chat_completions_url(&base_url) {
                        Ok(u) => u,
                        Err(msg) => {
                            let _ = responder.respond_with_error(Error::invalid_params().data(msg));
                            return Ok(());
                        }
                    };

                    let (model, profile_id, history_snapshot) = {
                        let mut guard = state
                            .sessions
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let Some(session) = guard.get_mut(&sid) else {
                            let _ = responder.respond_with_error(
                                Error::invalid_params()
                                    .data(format!("session が見つかりません: {sid}")),
                            );
                            return Ok(());
                        };
                        let profile_id =
                            state.resolve_profile_id_with_warn(session.profile.as_deref());
                        let active_profile = state.profiles.resolve(Some(&profile_id));
                        let Some(model) = sync_selected_model(session, &models, active_profile)
                        else {
                            let _ = responder.respond_with_error(
                                Error::internal_error()
                                    .data("利用可能なチャットモデルが見つかりません".to_string()),
                            );
                            return Ok(());
                        };
                        let mut snapshot = session.messages.clone();
                        snapshot.push(user_msg.clone());
                        (model, profile_id, snapshot)
                    };

                    let active_profile = state.profiles.resolve(Some(&profile_id));
                    let tools = state.get_session_tools(&sid);
                    let outcome = run_prompt_with_tools(
                        &state,
                        &cx_task,
                        PromptTurnParams {
                            session_id: &sid,
                            url: &url,
                            model: &model,
                            profile: active_profile,
                            history_snapshot: &history_snapshot,
                            tools,
                        },
                        &cancel,
                    )
                    .await;

                    let (assistant_msg, response) = if cancel.is_cancelled() {
                        let assistant_text = match outcome {
                            PromptTurnOutcome::Cancelled { assistant_text }
                            | PromptTurnOutcome::EndTurn { assistant_text, .. }
                            | PromptTurnOutcome::MaxTurnRequests { assistant_text }
                            | PromptTurnOutcome::Failed { assistant_text, .. } => assistant_text,
                        };
                        (
                            StoredMessage {
                                role: MessageRole::Assistant,
                                content: assistant_text,
                                created_at_ms: now_epoch_ms(),
                                error: Some(STOPPED_RESPONSE_MSG.to_string()),
                            },
                            Ok(PromptResponse::new(StopReason::Cancelled)),
                        )
                    } else {
                        match outcome {
                            PromptTurnOutcome::EndTurn {
                                assistant_text,
                                truncated,
                            } => {
                                if truncated {
                                    // 切り詰め済みターンは StopReason::MaxTokens で返し、error は立てず次ターン履歴を保つ。
                                    (
                                        StoredMessage {
                                            role: MessageRole::Assistant,
                                            content: assistant_text,
                                            created_at_ms: now_epoch_ms(),
                                            error: None,
                                        },
                                        Ok(PromptResponse::new(StopReason::MaxTokens)),
                                    )
                                } else if assistant_text.trim().is_empty() {
                                    let _ = send_chunk(
                                        &cx_task,
                                        &sid,
                                        StreamSegment::Message(EMPTY_RESPONSE_MSG.to_string()),
                                    );
                                    (
                                        StoredMessage {
                                            role: MessageRole::Assistant,
                                            content: EMPTY_RESPONSE_MSG.to_string(),
                                            created_at_ms: now_epoch_ms(),
                                            error: Some(EMPTY_RESPONSE_MSG.to_string()),
                                        },
                                        Ok(PromptResponse::new(StopReason::EndTurn)),
                                    )
                                } else {
                                    (
                                        StoredMessage {
                                            role: MessageRole::Assistant,
                                            content: assistant_text,
                                            created_at_ms: now_epoch_ms(),
                                            error: None,
                                        },
                                        Ok(PromptResponse::new(StopReason::EndTurn)),
                                    )
                                }
                            }
                            PromptTurnOutcome::MaxTurnRequests { assistant_text } => {
                                let (content, err) = if assistant_text.trim().is_empty() {
                                    let _ = send_chunk(
                                        &cx_task,
                                        &sid,
                                        StreamSegment::Message(MAX_TOOL_ROUNDS_MSG.to_string()),
                                    );
                                    (
                                        MAX_TOOL_ROUNDS_MSG.to_string(),
                                        Some(MAX_TOOL_ROUNDS_MSG.to_string()),
                                    )
                                } else {
                                    (assistant_text, None)
                                };
                                (
                                    StoredMessage {
                                        role: MessageRole::Assistant,
                                        content,
                                        created_at_ms: now_epoch_ms(),
                                        error: err,
                                    },
                                    Ok(PromptResponse::new(StopReason::MaxTurnRequests)),
                                )
                            }
                            PromptTurnOutcome::Cancelled { assistant_text } => (
                                StoredMessage {
                                    role: MessageRole::Assistant,
                                    content: assistant_text,
                                    created_at_ms: now_epoch_ms(),
                                    error: Some(STOPPED_RESPONSE_MSG.to_string()),
                                },
                                Ok(PromptResponse::new(StopReason::Cancelled)),
                            ),
                            PromptTurnOutcome::Failed {
                                assistant_text,
                                error,
                            } => (
                                StoredMessage {
                                    role: MessageRole::Assistant,
                                    content: assistant_text,
                                    created_at_ms: now_epoch_ms(),
                                    error: Some(error.clone()),
                                },
                                Err(Error::internal_error().data(error)),
                            ),
                        }
                    };

                    // User + Assistant を 1 回のロックと persist_lock 下の atomic write で一貫保存する。
                    let updated = {
                        let mut guard = state
                            .sessions
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if let Some(session) = guard.get_mut(&sid) {
                            session.messages.push(user_msg);
                            session.messages.push(assistant_msg);
                            session.updated_at_ms = now_epoch_ms();
                            true
                        } else {
                            false
                        }
                    };
                    if updated {
                        state.persist_session(&sid, "履歴");
                    }

                    match response {
                        Ok(resp) => {
                            let _ = responder.respond(resp);
                        }
                        Err(err) => {
                            let _ = responder.respond_with_error(err);
                        }
                    }
                    Ok(())
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |notif: CancelNotification, _cx| {
                cancel_state.cancel_prompt(notif.session_id.0.as_ref());
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_to(transport)
        .await;
    state.cancel_all_prompts();
    state.shutdown_all_tools().await;
    result
}

/// stdio 上で `vp bokka acp` サーバーを起動する。
pub async fn run_stdio(profile: Option<String>) -> anyhow::Result<()> {
    let state_dir = crate::config::vp_state_dir();
    let state = Arc::new(BokkaAcpState::new(state_dir, profile));
    if let Some(ref name) = state.profile {
        let resolved = state.resolve_profile_id_with_warn(Some(name.as_str()));
        tracing::debug!(requested = %name, resolved = %resolved, "vp bokka acp: profile selected");
    }
    run_with_transport(state, Stdio::new())
        .await
        .map_err(|e| anyhow::anyhow!("bokka acp server error: {e}"))
}

// ── テスト ──────────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::Channel;
    use agent_client_protocol::v1::schema::{
        PermissionOptionId, SessionConfigId, SessionConfigValueId,
    };
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    #[test]
    fn session_id_validation_rejects_traversal_and_special_chars() {
        assert!(is_valid_session_id("abc-123-DEF"));
        assert!(is_valid_session_id(&uuid::Uuid::new_v4().to_string()));

        for bad in [
            "",
            "../secret",
            "a/b",
            "a\\b",
            "a..b",
            "id with space",
            "id\0nul",
            "日本語",
            &"a".repeat(MAX_SESSION_ID_LEN + 1),
        ] {
            assert!(!is_valid_session_id(bad), "should reject {bad:?}");
        }
    }

    #[test]
    fn loopback_guard_allows_only_loopback_http_urls() {
        assert_eq!(
            build_chat_completions_url("http://127.0.0.1:1234/"),
            Ok("http://127.0.0.1:1234/v1/chat/completions".to_string())
        );
        assert_eq!(
            build_chat_completions_url("http://localhost:39281"),
            Ok("http://localhost:39281/v1/chat/completions".to_string())
        );
        assert_eq!(
            build_chat_completions_url("http://[::1]:1234"),
            Ok("http://[::1]:1234/v1/chat/completions".to_string())
        );

        for bad in [
            "https://api.openai.com",
            "http://192.168.1.10:1234",
            "http://user:pass@127.0.0.1:1234",
            "http://127.0.0.1:1234?foo=bar",
            "file:///etc/passwd",
            "",
        ] {
            assert!(
                build_chat_completions_url(bad).is_err(),
                "should reject {bad}"
            );
        }
    }

    #[test]
    fn sse_parser_handles_split_utf8_chunks_errors_and_line_limits() {
        let mut parser = SseParser::new();
        let line1 = "data: {\"choices\":[{\"delta\":{\"content\":\"こんにちは\"}}]}\r\n\r\n";
        let bytes = line1.as_bytes();
        // 日本語 UTF-8 3 バイト境界をまたいで分割投入する
        let mut events = Vec::new();
        for chunk in bytes.chunks(3) {
            events.extend(parser.push_bytes(chunk));
        }
        assert_eq!(events, vec![SseEvent::Delta("こんにちは".to_string())]);

        // コメント・空行を無視し、reasoning_content と content を両方抽出
        let events = parser.push_bytes(
            b": keep-alive\n\ndata: {\"choices\":[{\"delta\":{\"reasoning_content\":\"\xe6\x80\x9d\",\"content\":\"\xe7\xad\x94\"}}]}\n",
        );
        assert_eq!(
            events,
            vec![
                SseEvent::Reasoning("思".to_string()),
                SseEvent::Delta("答".to_string())
            ]
        );

        // MAX_SSE_LINE_BYTES 超の異常行は fail-closed で Error を返し以降の行を処理しない
        let mut huge = vec![b'x'; MAX_SSE_LINE_BYTES + 128];
        huge.push(b'\n');
        let events = parser.push_bytes(&huge);
        assert!(
            matches!(events.as_slice(), [SseEvent::Error(_)]),
            "oversized SSE line must fail closed: {events:?}"
        );
        let after = parser.push_bytes(b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n");
        assert!(after.is_empty(), "parser should stay done after error");

        // error JSON 検知（新パーサで検証）
        let mut parser = SseParser::new();
        let events = parser.push_bytes(b"data: {\"error\":{\"message\":\"context overflow\"}}\n");
        assert_eq!(
            events,
            vec![SseEvent::Error("context overflow".to_string())]
        );
    }

    #[test]
    fn think_splitter_separates_normal_split_and_prefill_tags() {
        let coalesce = |segs: Vec<StreamSegment>| {
            let mut merged: Vec<StreamSegment> = Vec::new();
            for seg in segs {
                match (merged.last_mut(), seg) {
                    (Some(StreamSegment::Thought(prev)), StreamSegment::Thought(t)) => {
                        prev.push_str(&t);
                    }
                    (Some(StreamSegment::Message(prev)), StreamSegment::Message(m)) => {
                        prev.push_str(&m);
                    }
                    (_, other) => merged.push(other),
                }
            }
            merged
        };

        // 分割 <think> / </think>（各チャンクを逐次ストリーム出力しつつ境界で正しく分離）
        let mut s = ThinkSplitter::new();
        let mut segs = Vec::new();
        for chunk in ["<th", "ink>", "思考", "中</th", "ink>", "  本文です"] {
            segs.extend(s.push(chunk));
        }
        segs.extend(s.finish());
        assert_eq!(
            coalesce(segs),
            vec![
                StreamSegment::Thought("思考中".to_string()),
                StreamSegment::Message("本文です".to_string()),
            ]
        );

        // 通常モデル（既定 InMessage）は 1 チャンク目から遅延ゼロで Message を即 emit する
        let mut s = ThinkSplitter::new();
        let first = s.push("こんにちは");
        assert_eq!(
            first,
            vec![StreamSegment::Message("こんにちは".to_string())]
        );
        assert!(s.finish().is_empty());

        // prefill 型（with_prefill_think(true)）は先頭から InThink としてトークン分割・</think>・本文を分離
        let mut s = ThinkSplitter::with_prefill_think(true);
        let mut segs = Vec::new();
        segs.extend(s.push("内部推論</TH"));
        segs.extend(s.push("INK>回答します"));
        segs.extend(s.finish());
        assert_eq!(
            coalesce(segs),
            vec![
                StreamSegment::Thought("内部推論".to_string()),
                StreamSegment::Message("回答します".to_string()),
            ]
        );

        // 実トークン単位分割（prefill 型 `</think>`）
        let mut s = ThinkSplitter::with_prefill_think(true);
        let mut segs = Vec::new();
        for chunk in ["まず", "考える", "</think>", "結論"] {
            segs.extend(s.push(chunk));
        }
        segs.extend(s.finish());
        assert_eq!(
            coalesce(segs),
            vec![
                StreamSegment::Thought("まず考える".to_string()),
                StreamSegment::Message("結論".to_string()),
            ]
        );

        // mark_reasoning_separated() 後は残余 pending を Message として flush し、以降の delta.content も即 Message
        let mut s = ThinkSplitter::with_prefill_think(true);
        let flushed = s.mark_reasoning_separated();
        assert!(flushed.is_empty());
        assert_eq!(
            s.push("本文トークン"),
            vec![StreamSegment::Message("本文トークン".to_string())]
        );
        let mut s2 = ThinkSplitter::with_prefill_think(true);
        let _ = s2.push("</th");
        let flushed2 = s2.mark_reasoning_separated();
        assert_eq!(flushed2, vec![StreamSegment::Message("</th".to_string())]);
        assert_eq!(
            s2.push("続き"),
            vec![StreamSegment::Message("続き".to_string())]
        );

        // prefill 型モデルが明示 `<think>` を付けても二重タグを剥がして Thought 化する
        let mut s = ThinkSplitter::with_prefill_think(true);
        let mut segs = Vec::new();
        for chunk in ["<thi", "nk>考える</th", "ink>こんにちは"] {
            segs.extend(s.push(chunk));
        }
        segs.extend(s.finish());
        assert_eq!(
            coalesce(segs),
            vec![
                StreamSegment::Thought("考える".to_string()),
                StreamSegment::Message("こんにちは".to_string()),
            ]
        );

        // model_uses_prefill_think 判定
        assert!(!model_uses_prefill_think("plamo-3-8b-chat"));
        assert!(!model_uses_prefill_think("qwen3-8b-instruct"));
        assert!(!model_uses_prefill_think("Qwen3-Instruct"));
        assert!(model_uses_prefill_think("deepseek-r1-distill-qwen-7b"));
        assert!(model_uses_prefill_think("qwq-32b"));
        assert!(model_uses_prefill_think("qwen3-8b"));

        // 通常本文（InMessage）に入った後のリテラル `</think>` は Thought にせずそのまま本文として通す
        let mut s = ThinkSplitter::new();
        let mut segs = Vec::new();
        for chunk in ["<think>推論</think>", "例: </think> は閉じタグです"] {
            segs.extend(s.push(chunk));
        }
        segs.extend(s.finish());
        assert_eq!(
            coalesce(segs),
            vec![
                StreamSegment::Thought("推論".to_string()),
                StreamSegment::Message("例: </think> は閉じタグです".to_string()),
            ]
        );

        // 通常本文末尾の `<` は pending 全体を詰まらせず、前方確定済み本文を即 emit する
        let mut s = ThinkSplitter::new();
        let mut segs = s.push("<think>ok</think>");
        segs.extend(s.push("長い段落です a <"));
        assert!(
            segs.iter().any(
                |seg| matches!(seg, StreamSegment::Message(m) if m.contains("長い段落です a "))
            ),
            "末尾 `<` の手前の本文が即 emit されるべき: {segs:?}"
        );
        let tail = s.finish();
        assert_eq!(tail, vec![StreamSegment::Message("<".to_string())]);

        // 通常の不等号は flush で落とさない
        let mut s = ThinkSplitter::new();
        let mut segs = s.push("a < b");
        segs.extend(s.finish());
        assert_eq!(
            coalesce(segs),
            vec![StreamSegment::Message("a < b".to_string())]
        );
    }

    #[test]
    fn build_chat_request_body_trims_history_and_preserves_alternating_roles() {
        let mk = |role, content: &str, error: Option<&str>| StoredMessage {
            role,
            content: content.to_string(),
            created_at_ms: 0,
            error: error.map(ToString::to_string),
        };
        let mut history = vec![
            mk(MessageRole::Assistant, "孤立アシスタント", None),
            mk(MessageRole::User, "失敗ターン", None),
            mk(MessageRole::Assistant, "途中まで", Some("stopped")),
            mk(MessageRole::User, "空応答ターン", None),
            mk(MessageRole::Assistant, "   ", None),
        ];
        // MAX_HISTORY_TURNS + 3 往復追加
        for i in 0..(MAX_HISTORY_TURNS + 3) {
            history.push(mk(MessageRole::User, &format!("u{i}"), None));
            history.push(mk(MessageRole::Assistant, &format!("a{i}"), None));
        }
        history.push(mk(MessageRole::User, "最新質問", None));

        let body = build_chat_request_body("plamo-3", &history);
        assert_eq!(body["model"], "plamo-3");
        assert_eq!(body["stream"], true);
        assert_eq!(body["max_tokens"], DEFAULT_MAX_TOKENS);

        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs[0]["role"], "system");
        // system + 12 往復 + 最新 user = 26 件
        assert_eq!(msgs.len(), 1 + MAX_HISTORY_TURNS * 2 + 1);
        assert_eq!(msgs[1]["content"], "u3");
        assert_eq!(msgs.last().unwrap()["content"], "最新質問");

        // 交互ロール制約
        for pair in msgs[1..].chunks(2) {
            assert_eq!(pair[0]["role"], "user");
            if let Some(a) = pair.get(1) {
                assert_eq!(a["role"], "assistant");
            }
        }
    }

    #[test]
    fn session_persistence_roundtrip_symlink_reject_and_corrupt_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = sessions_dir(tmp.path());

        let mut session = SessionFile::new("sess-001", Some("plamo-3".to_string()));
        session.messages.push(StoredMessage {
            role: MessageRole::User,
            content: "こんにちは".to_string(),
            created_at_ms: 1,
            error: None,
        });
        session.messages.push(StoredMessage {
            role: MessageRole::Assistant,
            content: "お元気ですか？".to_string(),
            created_at_ms: 2,
            error: None,
        });
        save_session_file(&dir, &session).unwrap();

        let loaded = load_session_file(&dir, "sess-001").unwrap();
        assert_eq!(loaded, session);

        // パストラバーサル拒否
        assert!(matches!(
            load_session_file(&dir, "../escape"),
            Err(LoadError::InvalidId(_))
        ));

        // 破損 JSON / 超過サイズは空 Ok で上書き破壊させず Err で拒否する（LoadFallback::NewSession 発火用）
        std::fs::write(dir.join("corrupt-1.json"), b"{not json").unwrap();
        assert!(matches!(
            load_session_file(&dir, "corrupt-1"),
            Err(LoadError::Rejected(_))
        ));

        let oversized = dir.join("big-1.json");
        std::fs::File::create(&oversized)
            .unwrap()
            .set_len(MAX_SESSION_FILE_BYTES + 1)
            .unwrap();
        assert!(matches!(
            load_session_file(&dir, "big-1"),
            Err(LoadError::Rejected(_))
        ));

        // Unix 権限（dir 0700 / file 0600）と中間ディレクトリ・ファイル symlink 拒否
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700, "sessions dir mode must be 0700");
            let file_mode = std::fs::metadata(dir.join("sess-001.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600, "session file mode must be 0600");

            let target = tmp.path().join("outside.json");
            std::fs::write(&target, b"{}").unwrap();
            std::os::unix::fs::symlink(&target, dir.join("sym-1.json")).unwrap();
            assert!(matches!(
                load_session_file(&dir, "sym-1"),
                Err(LoadError::Rejected(_))
            ));
            let mut bad = SessionFile::new("sym-1", None);
            bad.model = Some("x".to_string());
            assert!(save_session_file(&dir, &bad).is_err());

            // 中間ディレクトリ `bokka-acp` が symlink の場合も拒否する
            let tmp2 = tempfile::tempdir().unwrap();
            let real_dir = tmp2.path().join("real");
            std::fs::create_dir_all(real_dir.join("sessions")).unwrap();
            std::os::unix::fs::symlink(&real_dir, tmp2.path().join("bokka-acp")).unwrap();
            let sym_sessions = sessions_dir(tmp2.path());
            assert!(matches!(
                load_session_file(&sym_sessions, "sess-001"),
                Err(LoadError::Rejected(_))
            ));
            assert!(save_session_file(&sym_sessions, &session).is_err());
        }
    }

    #[test]
    fn model_config_options_rank_plamo_first() {
        let models = vec![
            "text-embedding-plamo".to_string(),
            "qwen3-8b".to_string(),
            "plamo-3-8b-chat".to_string(),
        ];
        let opts = build_model_config_options(&models, None);
        assert_eq!(opts.len(), 1);
        let val = serde_json::to_value(&opts[0]).unwrap();
        assert_eq!(val["id"], "model");
        assert_eq!(val["currentValue"], "plamo-3-8b-chat");
        let values: Vec<&str> = val["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["value"].as_str().unwrap())
            .collect();
        assert_eq!(values, vec!["plamo-3-8b-chat", "qwen3-8b"]);
    }

    #[tokio::test]
    async fn acp_streaming_thought_and_message_then_load_replay() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let chunks = [
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"<thi\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"nk>考える</th\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"ink>こんにちは\"}}]}\n\n",
                "data: [DONE]\n\n",
            ];
            for c in chunks {
                let _ = sock.write_all(c.as_bytes()).await;
                let _ = sock.flush().await;
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let state = Arc::new(BokkaAcpState::with_override(
            tmp.path().to_path_buf(),
            format!("http://{addr}"),
            Some(vec!["plamo-3-chat".to_string(), "qwen3-8b".to_string()]),
        ));
        let (client_ch, agent_ch) = Channel::duplex();
        let agent_task = tokio::spawn(run_with_transport(Arc::clone(&state), agent_ch));

        let updates = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let updates_rx = Arc::clone(&updates);
        let updates_check = Arc::clone(&updates);

        let result = Client
            .v1()
            .on_receive_notification(
                async move |notif: SessionNotification, _cx| {
                    updates_rx
                        .lock()
                        .unwrap()
                        .push(serde_json::to_value(notif.update).unwrap());
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(client_ch, async move |cx| {
                let init: InitializeResponse = cx
                    .send_request(InitializeRequest::new(
                        agent_client_protocol::schema::ProtocolVersion::V1,
                    ))
                    .block_task()
                    .await?;
                assert_eq!(init.agent_info.as_ref().unwrap().name, "vp-bokka");
                assert!(init.agent_capabilities.load_session);

                let created: NewSessionResponse = cx
                    .send_request(NewSessionRequest::new(tmp.path()))
                    .block_task()
                    .await?;
                let sid = created.session_id.clone();

                let set_resp: SetSessionConfigOptionResponse = cx
                    .send_request(SetSessionConfigOptionRequest::new(
                        sid.clone(),
                        SessionConfigId::new("model"),
                        SessionConfigOptionValue::ValueId {
                            value: SessionConfigValueId::new("qwen3-8b"),
                        },
                    ))
                    .block_task()
                    .await?;
                let set_json = serde_json::to_value(&set_resp.config_options[0]).unwrap();
                assert_eq!(set_json["currentValue"], "qwen3-8b");

                let prompt_resp: PromptResponse = cx
                    .send_request(PromptRequest::new(
                        sid.clone(),
                        vec![ContentBlock::Text(TextContent::new("テスト"))],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(prompt_resp.stop_reason, StopReason::EndTurn);

                // ストリーミング時の thought / message 分離通知を検証
                let streamed = updates.lock().unwrap().clone();
                assert!(
                    streamed
                        .iter()
                        .any(|u| u["sessionUpdate"] == "agent_thought_chunk"
                            && u["content"]["text"] == "考える"),
                    "streamed thought missing: {streamed:?}"
                );
                assert!(
                    streamed
                        .iter()
                        .any(|u| u["sessionUpdate"] == "agent_message_chunk"
                            && u["content"]["text"] == "こんにちは"),
                    "streamed message missing: {streamed:?}"
                );

                // load_session で履歴リプレイを検証（model + profile の 2 オプション）
                updates.lock().unwrap().clear();
                let loaded: LoadSessionResponse = cx
                    .send_request(LoadSessionRequest::new(sid, tmp.path()))
                    .block_task()
                    .await?;
                assert_eq!(loaded.config_options.unwrap().len(), 2);
                Ok(())
            })
            .await;

        result.unwrap();
        let _ = agent_task.await;
        let _ = server.await;

        // load_session 後のリプレイ検証（UserMessageChunk + AgentMessageChunk）
        let replayed = updates_check.lock().unwrap().clone();
        assert!(
            replayed
                .iter()
                .any(|u| u["sessionUpdate"] == "user_message_chunk"
                    && u["content"]["text"] == "テスト"),
            "replayed: {replayed:?}"
        );
        assert!(
            replayed
                .iter()
                .any(|u| u["sessionUpdate"] == "agent_message_chunk"
                    && u["content"]["text"] == "こんにちは"),
            "replayed: {replayed:?}"
        );
    }

    #[tokio::test]
    async fn acp_cancel_aborts_streaming_prompt_immediately() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
                .await;
            let _ = sock
                .write_all(b"data: {\"choices\":[{\"delta\":{\"content\":\"start\"}}]}\n\n")
                .await;
            let _ = sock.flush().await;
            // クライアント中断まで接続を維持する
            tokio::time::sleep(Duration::from_secs(30)).await;
        });

        let tmp = tempfile::tempdir().unwrap();
        let state = Arc::new(BokkaAcpState::with_override(
            tmp.path().to_path_buf(),
            format!("http://{addr}"),
            Some(vec!["plamo-3-chat".to_string()]),
        ));
        let (client_ch, agent_ch) = Channel::duplex();
        let agent_task = tokio::spawn(run_with_transport(Arc::clone(&state), agent_ch));

        let (saw_chunk_tx, saw_chunk_rx) = tokio::sync::oneshot::channel::<()>();
        let saw_chunk_tx = Arc::new(Mutex::new(Some(saw_chunk_tx)));

        let result = Client
            .v1()
            .on_receive_notification(
                async move |_notif: SessionNotification, _cx| {
                    if let Some(tx) = saw_chunk_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(client_ch, async move |cx| {
                let _init: InitializeResponse = cx
                    .send_request(InitializeRequest::new(
                        agent_client_protocol::schema::ProtocolVersion::V1,
                    ))
                    .block_task()
                    .await?;
                let created: NewSessionResponse = cx
                    .send_request(NewSessionRequest::new(tmp.path()))
                    .block_task()
                    .await?;
                let sid = created.session_id.clone();

                let cx_cancel = cx.clone();
                let sid_cancel = sid.clone();
                tokio::spawn(async move {
                    let _ = saw_chunk_rx.await;
                    let _ = cx_cancel.send_notification(CancelNotification::new(sid_cancel));
                });

                let start = tokio::time::Instant::now();
                let resp: PromptResponse = cx
                    .send_request(PromptRequest::new(
                        sid,
                        vec![ContentBlock::Text(TextContent::new("止めて"))],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(resp.stop_reason, StopReason::Cancelled);
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "cancel should return immediately, took {:?}",
                    start.elapsed()
                );
                Ok(())
            })
            .await;

        result.unwrap();
        let _ = agent_task.await;
        server.abort();
    }

    #[tokio::test]
    async fn acp_load_rejected_during_active_prompt_and_model_sync_fallback() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requested_model = Arc::new(Mutex::new(String::new()));
        let req_model_srv = Arc::clone(&requested_model);
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let raw = String::from_utf8_lossy(&buf[..n]);
            if let Some((_, body)) = raw.split_once("\r\n\r\n")
                && let Ok(v) = serde_json::from_str::<serde_json::Value>(body)
                && let Some(m) = v["model"].as_str()
            {
                *req_model_srv.lock().unwrap() = m.to_string();
            }
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
                .await;
            let _ = sock
                .write_all(b"data: {\"choices\":[{\"delta\":{\"content\":\"<think>wait\"}}]}\n\n")
                .await;
            let _ = sock.flush().await;
            tokio::time::sleep(Duration::from_millis(120)).await;
            let _ = sock
                .write_all(b"data: {\"choices\":[{\"delta\":{\"content\":\"</think>ok\"}}]}\n\n")
                .await;
            let _ = sock.write_all(b"data: [DONE]\n\n").await;
            let _ = sock.flush().await;
        });

        let tmp = tempfile::tempdir().unwrap();
        // 保存済みモデルが一覧に無い古い名前でも先頭モデル（plamo-3-chat）へ同期されること
        let stale = SessionFile::new("stale-model-1", Some("removed-model".to_string()));
        save_session_file(&sessions_dir(tmp.path()), &stale).unwrap();

        let state = Arc::new(BokkaAcpState::with_override(
            tmp.path().to_path_buf(),
            format!("http://{addr}"),
            Some(vec!["plamo-3-chat".to_string(), "qwen3-8b".to_string()]),
        ));
        let (client_ch, agent_ch) = Channel::duplex();
        let agent_task = tokio::spawn(run_with_transport(Arc::clone(&state), agent_ch));

        let (saw_chunk_tx, saw_chunk_rx) = tokio::sync::oneshot::channel::<()>();
        let saw_chunk_tx = Arc::new(Mutex::new(Some(saw_chunk_tx)));

        let result = Client
            .v1()
            .on_receive_notification(
                async move |_notif: SessionNotification, _cx| {
                    if let Some(tx) = saw_chunk_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(client_ch, async move |cx| {
                let _init: InitializeResponse = cx
                    .send_request(InitializeRequest::new(
                        agent_client_protocol::schema::ProtocolVersion::V1,
                    ))
                    .block_task()
                    .await?;
                let loaded: LoadSessionResponse = cx
                    .send_request(LoadSessionRequest::new("stale-model-1", tmp.path()))
                    .block_task()
                    .await?;
                let cfg = serde_json::to_value(&loaded.config_options.unwrap()[0]).unwrap();
                assert_eq!(cfg["currentValue"], "plamo-3-chat");

                let cx_load = cx.clone();
                let cwd = tmp.path().to_path_buf();
                let load_during_prompt = tokio::spawn(async move {
                    let _ = saw_chunk_rx.await;
                    cx_load
                        .send_request(LoadSessionRequest::new("stale-model-1", cwd))
                        .block_task()
                        .await
                });

                let resp: PromptResponse = cx
                    .send_request(PromptRequest::new(
                        "stale-model-1",
                        vec![ContentBlock::Text(TextContent::new("hello"))],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(resp.stop_reason, StopReason::EndTurn);

                let load_err = load_during_prompt.await.unwrap();
                assert!(
                    load_err.is_err(),
                    "active prompt 中の load_session は拒否されるべき"
                );
                Ok(())
            })
            .await;

        result.unwrap();
        let _ = agent_task.await;
        let _ = server.await;
        assert_eq!(*requested_model.lock().unwrap(), "plamo-3-chat");
    }

    #[test]
    fn session_file_without_profile_field_loads_for_backward_compat() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = sessions_dir(tmp.path());
        std::fs::create_dir_all(&dir).unwrap();
        let legacy_json = serde_json::json!({
            "schema_version": 1,
            "id": "legacy-sess-1",
            "model": "plamo-3-chat",
            "messages": [],
            "created_at_ms": 100,
            "updated_at_ms": 200
        });
        std::fs::write(
            dir.join("legacy-sess-1.json"),
            serde_json::to_vec(&legacy_json).unwrap(),
        )
        .unwrap();
        let loaded = load_session_file(&dir, "legacy-sess-1").unwrap();
        assert_eq!(loaded.profile, None);
        assert!(!loaded.model_explicit);
        assert_eq!(loaded.model.as_deref(), Some("plamo-3-chat"));
    }

    #[tokio::test]
    async fn acp_profile_cli_switch_prompt_system_and_load_restore() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let captured_srv = Arc::clone(&captured);
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 16384];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let raw = String::from_utf8_lossy(&buf[..n]);
                if let Some((_, body)) = raw.split_once("\r\n\r\n")
                    && let Ok(v) = serde_json::from_str::<serde_json::Value>(body)
                {
                    captured_srv.lock().unwrap().push(v);
                }
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
                    .await;
                let _ = sock
                    .write_all(b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n")
                    .await;
                let _ = sock.write_all(b"data: [DONE]\n\n").await;
                let _ = sock.flush().await;
            }
        });

        let kdl = r#"
profile "custom-coder" label="専任コード" description="コード専用" model="qwen3-8b" max-tokens=512 {
    system "CUSTOM_CODER_PROMPT"
}
"#;
        let registry = BokkaProfileRegistry::from_kdl(kdl).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let state = Arc::new(BokkaAcpState::with_override_and_profiles(
            tmp.path().to_path_buf(),
            Some("custom-coder".to_string()),
            registry.clone(),
            format!("http://{addr}"),
            Some(vec!["plamo-3-chat".to_string(), "qwen3-8b".to_string()]),
        ));
        let (client_ch, agent_ch) = Channel::duplex();
        let agent_task = tokio::spawn(run_with_transport(Arc::clone(&state), agent_ch));

        let result = Client
            .v1()
            .on_receive_notification(
                async move |_notif: SessionNotification, _cx| Ok(()),
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(client_ch, async move |cx| {
                let _init: InitializeResponse = cx
                    .send_request(InitializeRequest::new(
                        agent_client_protocol::schema::ProtocolVersion::V1,
                    ))
                    .block_task()
                    .await?;

                let created: NewSessionResponse = cx
                    .send_request(NewSessionRequest::new(tmp.path()))
                    .block_task()
                    .await?;
                let sid = created.session_id.clone();
                let opts_json: Vec<serde_json::Value> = created
                    .config_options
                    .unwrap()
                    .iter()
                    .map(|o| serde_json::to_value(o).unwrap())
                    .collect();
                assert_eq!(opts_json.len(), 2);
                assert_eq!(opts_json[0]["id"], "model");
                assert_eq!(
                    opts_json[0]["currentValue"], "qwen3-8b",
                    "preferred_model should be picked on new_session"
                );
                assert_eq!(opts_json[1]["id"], "profile");
                assert_eq!(opts_json[1]["currentValue"], "custom-coder");

                // 未知 profile は invalid_params で拒否
                let bad_profile = cx
                    .send_request(SetSessionConfigOptionRequest::new(
                        sid.clone(),
                        SessionConfigId::new("profile"),
                        SessionConfigOptionValue::ValueId {
                            value: SessionConfigValueId::new("does-not-exist"),
                        },
                    ))
                    .block_task()
                    .await;
                assert!(bad_profile.is_err());

                // 1 回目 prompt: custom-coder (CUSTOM_CODER_PROMPT, max_tokens=512)
                let resp1: PromptResponse = cx
                    .send_request(PromptRequest::new(
                        sid.clone(),
                        vec![ContentBlock::Text(TextContent::new("first"))],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(resp1.stop_reason, StopReason::EndTurn);

                // profile を namer に切替
                let switched: SetSessionConfigOptionResponse = cx
                    .send_request(SetSessionConfigOptionRequest::new(
                        sid.clone(),
                        SessionConfigId::new("profile"),
                        SessionConfigOptionValue::ValueId {
                            value: SessionConfigValueId::new("namer"),
                        },
                    ))
                    .block_task()
                    .await?;
                let switched_json: Vec<serde_json::Value> = switched
                    .config_options
                    .iter()
                    .map(|o| serde_json::to_value(o).unwrap())
                    .collect();
                assert_eq!(switched_json[1]["id"], "profile");
                assert_eq!(switched_json[1]["currentValue"], "namer");

                // 2 回目 prompt: namer の system_prompt に切り替わる
                let resp2: PromptResponse = cx
                    .send_request(PromptRequest::new(
                        sid.clone(),
                        vec![ContentBlock::Text(TextContent::new("second"))],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(resp2.stop_reason, StopReason::EndTurn);

                // load_session で profile="namer" が復元される
                let loaded: LoadSessionResponse = cx
                    .send_request(LoadSessionRequest::new(sid, tmp.path()))
                    .block_task()
                    .await?;
                let loaded_json: Vec<serde_json::Value> = loaded
                    .config_options
                    .unwrap()
                    .iter()
                    .map(|o| serde_json::to_value(o).unwrap())
                    .collect();
                assert_eq!(loaded_json[1]["id"], "profile");
                assert_eq!(loaded_json[1]["currentValue"], "namer");
                Ok(())
            })
            .await;

        result.unwrap();
        let _ = agent_task.await;
        let _ = server.await;

        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0]["messages"][0]["content"], "CUSTOM_CODER_PROMPT");
        assert_eq!(reqs[0]["max_tokens"], 512);
        assert_eq!(reqs[0]["model"], "qwen3-8b");

        let namer_prompt = registry.get("namer").unwrap().system_prompt.as_str();
        assert_eq!(reqs[1]["messages"][0]["content"], namer_prompt);
        assert_eq!(reqs[1]["max_tokens"], DEFAULT_MAX_TOKENS);
    }

    #[tokio::test]
    async fn acp_profile_switch_respects_explicit_model_choice() {
        let kdl = r#"
profile "coder-qwen" label="コードQwen" model="qwen3-8b" system="CODER_QWEN"
"#;
        let registry = BokkaProfileRegistry::from_kdl(kdl).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let state = Arc::new(BokkaAcpState::with_override_and_profiles(
            tmp.path().to_path_buf(),
            None,
            registry,
            "http://127.0.0.1:9".to_string(),
            Some(vec!["plamo-3-chat".to_string(), "qwen3-8b".to_string()]),
        ));
        let (client_ch, agent_ch) = Channel::duplex();
        let agent_task = tokio::spawn(run_with_transport(Arc::clone(&state), agent_ch));

        let result = Client
            .v1()
            .on_receive_notification(
                async move |_notif: SessionNotification, _cx| Ok(()),
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(client_ch, async move |cx| {
                let _init: InitializeResponse = cx
                    .send_request(InitializeRequest::new(
                        agent_client_protocol::schema::ProtocolVersion::V1,
                    ))
                    .block_task()
                    .await?;
                let created: NewSessionResponse = cx
                    .send_request(NewSessionRequest::new(tmp.path()))
                    .block_task()
                    .await?;
                let sid = created.session_id.clone();

                // 初期状態（未明示）で coder-qwen に切り替えると preferred_model に追従する
                let auto_sw: SetSessionConfigOptionResponse = cx
                    .send_request(SetSessionConfigOptionRequest::new(
                        sid.clone(),
                        SessionConfigId::new("profile"),
                        SessionConfigOptionValue::ValueId {
                            value: SessionConfigValueId::new("coder-qwen"),
                        },
                    ))
                    .block_task()
                    .await?;
                assert_eq!(
                    serde_json::to_value(&auto_sw.config_options[0]).unwrap()["currentValue"],
                    "qwen3-8b"
                );

                // 明示的に plamo-3-chat を選ぶ
                let _ = cx
                    .send_request(SetSessionConfigOptionRequest::new(
                        sid.clone(),
                        SessionConfigId::new("model"),
                        SessionConfigOptionValue::ValueId {
                            value: SessionConfigValueId::new("plamo-3-chat"),
                        },
                    ))
                    .block_task()
                    .await?;

                // default -> coder-qwen に戻しても明示選択の plamo-3-chat が維持される
                let _ = cx
                    .send_request(SetSessionConfigOptionRequest::new(
                        sid.clone(),
                        SessionConfigId::new("profile"),
                        SessionConfigOptionValue::ValueId {
                            value: SessionConfigValueId::new("default"),
                        },
                    ))
                    .block_task()
                    .await?;
                let keep_sw: SetSessionConfigOptionResponse = cx
                    .send_request(SetSessionConfigOptionRequest::new(
                        sid,
                        SessionConfigId::new("profile"),
                        SessionConfigOptionValue::ValueId {
                            value: SessionConfigValueId::new("coder-qwen"),
                        },
                    ))
                    .block_task()
                    .await?;
                assert_eq!(
                    serde_json::to_value(&keep_sw.config_options[0]).unwrap()["currentValue"],
                    "plamo-3-chat"
                );
                Ok(())
            })
            .await;

        result.unwrap();
        let _ = agent_task.await;
    }

    #[tokio::test]
    async fn acp_unknown_cli_and_saved_profile_fallback_to_default() {
        let tmp = tempfile::tempdir().unwrap();
        let stale = SessionFile::with_profile(
            "stale-profile-1",
            Some("plamo-3-chat".to_string()),
            Some("removed-profile".to_string()),
        );
        save_session_file(&sessions_dir(tmp.path()), &stale).unwrap();

        let state = Arc::new(BokkaAcpState::with_override_and_profiles(
            tmp.path().to_path_buf(),
            Some("unknown-cli-profile".to_string()),
            BokkaProfileRegistry::builtin(),
            "http://127.0.0.1:9".to_string(),
            Some(vec!["plamo-3-chat".to_string()]),
        ));
        let (client_ch, agent_ch) = Channel::duplex();
        let agent_task = tokio::spawn(run_with_transport(Arc::clone(&state), agent_ch));

        let result = Client
            .v1()
            .on_receive_notification(
                async move |_notif: SessionNotification, _cx| Ok(()),
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(client_ch, async move |cx| {
                let _init: InitializeResponse = cx
                    .send_request(InitializeRequest::new(
                        agent_client_protocol::schema::ProtocolVersion::V1,
                    ))
                    .block_task()
                    .await?;

                let created: NewSessionResponse = cx
                    .send_request(NewSessionRequest::new(tmp.path()))
                    .block_task()
                    .await?;
                let created_opts = created.config_options.unwrap();
                assert_eq!(
                    serde_json::to_value(&created_opts[1]).unwrap()["currentValue"],
                    "default"
                );

                let loaded: LoadSessionResponse = cx
                    .send_request(LoadSessionRequest::new("stale-profile-1", tmp.path()))
                    .block_task()
                    .await?;
                let loaded_opts = loaded.config_options.unwrap();
                assert_eq!(
                    serde_json::to_value(&loaded_opts[1]).unwrap()["currentValue"],
                    "default"
                );
                Ok(())
            })
            .await;

        result.unwrap();
        let _ = agent_task.await;
    }

    #[test]
    fn sync_selected_model_prefers_profile_model_when_current_is_missing() {
        let registry =
            BokkaProfileRegistry::from_kdl(r#"profile "coder" model="qwen3-8b""#).unwrap();
        let coder = registry.get("coder").unwrap();
        let models = vec!["plamo-3-chat".to_string(), "qwen3-8b".to_string()];

        // 未設定または旧モデル消失時は preferred_model を選ぶ
        let mut s = SessionFile::with_profile(
            "s1",
            Some("removed-model".to_string()),
            Some("coder".to_string()),
        );
        s.model_explicit = true;
        let chosen = sync_selected_model(&mut s, &models, coder);
        assert_eq!(chosen.as_deref(), Some("qwen3-8b"));
        assert!(!s.model_explicit);

        // preferred_model が候補に無い場合は先頭（PLaMo 第一）にフォールバック
        let mut s2 = SessionFile::with_profile("s2", None, Some("coder".to_string()));
        let only_plamo = vec!["plamo-3-chat".to_string()];
        assert_eq!(
            sync_selected_model(&mut s2, &only_plamo, coder).as_deref(),
            Some("plamo-3-chat")
        );

        // 既存モデルがまだ有効なら維持し、model_explicit も保つ
        let mut s3 = SessionFile::with_profile(
            "s3",
            Some("plamo-3-chat".to_string()),
            Some("coder".to_string()),
        );
        s3.model_explicit = true;
        assert_eq!(
            sync_selected_model(&mut s3, &models, coder).as_deref(),
            Some("plamo-3-chat")
        );

        // 汎用チャット候補が空でも翻訳専用モデルの保存済み選択はクリアする
        let mut s4 = SessionFile::with_profile(
            "s4",
            Some("plamo-2-translate".to_string()),
            Some("coder".to_string()),
        );
        s4.model_explicit = true;
        assert_eq!(
            sync_selected_model(&mut s4, &["plamo-2-translate".to_string()], coder),
            None
        );
        assert!(!s4.model_explicit);
        assert!(s3.model_explicit);
    }

    #[test]
    fn persist_session_writes_latest_snapshot_under_persist_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let state = BokkaAcpState::with_override(
            tmp.path().to_path_buf(),
            "http://127.0.0.1:9".to_string(),
            Some(vec!["plamo-3-chat".to_string()]),
        );
        let session = SessionFile::with_profile(
            "persist-1",
            Some("plamo-3-chat".to_string()),
            Some("default".to_string()),
        );
        state
            .sessions
            .lock()
            .unwrap()
            .insert("persist-1".to_string(), session);
        state.persist_session("persist-1", "初期");

        // プロファイル更新をインメモリへ反映した後に persist_session すると最新値が保存される
        {
            let mut guard = state.sessions.lock().unwrap();
            let s = guard.get_mut("persist-1").unwrap();
            s.profile = Some("namer".to_string());
            s.model = Some("qwen3-8b".to_string());
            s.model_explicit = true;
        }
        state.persist_session("persist-1", "profile");

        let loaded = load_session_file(&state.sessions_dir, "persist-1").unwrap();
        assert_eq!(loaded.profile.as_deref(), Some("namer"));
        assert_eq!(loaded.model.as_deref(), Some("qwen3-8b"));
        assert!(loaded.model_explicit);
    }

    // ── Stage 3: Tool Calling / MCP 連携テスト ──────────────────────────────────────────────

    use crate::bokka_acp_mcp::{ToolCallOutcome, ToolExecutor, ToolRoute};
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    type MockToolResponseFn =
        Arc<dyn Fn(&ToolRoute, &serde_json::Value) -> ToolCallOutcome + Send + Sync>;

    struct MockToolExecutor {
        routes: Vec<ToolRoute>,
        calls: Mutex<Vec<(String, serde_json::Value)>>,
        delay: Option<Duration>,
        started_tx: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        shutdown_called: AtomicBool,
        response_fn: MockToolResponseFn,
    }

    impl MockToolExecutor {
        fn new(routes: Vec<ToolRoute>) -> Self {
            Self {
                routes,
                calls: Mutex::new(Vec::new()),
                delay: None,
                started_tx: Mutex::new(None),
                shutdown_called: AtomicBool::new(false),
                response_fn: Arc::new(|route, args| {
                    ToolCallOutcome::ok(format!("result:{}:{args}", route.tool_name))
                }),
            }
        }

        fn with_delay(
            mut self,
            delay: Duration,
            started: tokio::sync::oneshot::Sender<()>,
        ) -> Self {
            self.delay = Some(delay);
            self.started_tx = Mutex::new(Some(started));
            self
        }

        fn recorded_calls(&self) -> Vec<(String, serde_json::Value)> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ToolExecutor for MockToolExecutor {
        fn list_tools(&self) -> Vec<ToolRoute> {
            self.routes.clone()
        }

        fn get_route(&self, function_name: &str) -> Option<ToolRoute> {
            self.routes
                .iter()
                .find(|r| r.function_name == function_name)
                .cloned()
        }

        async fn call_tool(
            &self,
            route: &ToolRoute,
            arguments: serde_json::Value,
            cancel: &CancellationToken,
        ) -> ToolCallOutcome {
            self.calls
                .lock()
                .unwrap()
                .push((route.function_name.clone(), arguments.clone()));
            if let Some(tx) = self.started_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(delay) = self.delay {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        return ToolCallOutcome::error("ツール実行がキャンセルされました");
                    }
                    _ = tokio::time::sleep(delay) => {}
                }
            }
            (self.response_fn)(route, &arguments)
        }

        async fn shutdown(&self) {
            self.shutdown_called.store(true, Ordering::SeqCst);
        }
    }

    fn mock_route(server: &str, tool: &str, read_only: bool, kind: ToolKind) -> ToolRoute {
        let fn_name = format!("mcp__{server}__{tool}");
        ToolRoute {
            permission_key: fn_name.clone(),
            function_name: fn_name,
            server_name: server.to_string(),
            tool_name: tool.to_string(),
            description: Some(format!("{tool} description")),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": { "q": { "type": "string" } },
            }),
            read_only,
            kind,
        }
    }

    async fn read_http_json_body(sock: &mut tokio::net::TcpStream) -> Option<serde_json::Value> {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end;
        loop {
            let n = sock.read(&mut tmp).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = pos + 4;
                break;
            }
        }
        let header_str = String::from_utf8_lossy(&buf[..header_end]);
        let content_len = header_str
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                if k.trim().eq_ignore_ascii_case("content-length") {
                    v.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        while buf.len() < header_end + content_len {
            let n = sock.read(&mut tmp).await.ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let body = &buf[header_end..(header_end + content_len).min(buf.len())];
        serde_json::from_slice(body).ok()
    }

    async fn write_sse_response(sock: &mut tokio::net::TcpStream, chunks: &[String]) {
        let _ = sock
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
            .await;
        for c in chunks {
            let _ = sock.write_all(c.as_bytes()).await;
            let _ = sock.flush().await;
        }
    }

    fn sse_tool_call_chunks(calls: &[(&str, &str, &str)]) -> Vec<String> {
        let mut out = Vec::new();
        for (idx, (id, name, args)) in calls.iter().enumerate() {
            let first = serde_json::json!({
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": idx,
                            "id": id,
                            "type": "function",
                            "function": { "name": name, "arguments": "" }
                        }]
                    }
                }]
            });
            let mid = args.len() / 2;
            let (a1, a2) = args.split_at(mid);
            let p1 = serde_json::json!({
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": idx,
                            "function": { "arguments": a1 }
                        }]
                    }
                }]
            });
            let p2 = serde_json::json!({
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": idx,
                            "function": { "arguments": a2 }
                        }]
                    }
                }]
            });
            out.push(format!("data: {first}\n\n"));
            out.push(format!("data: {p1}\n\n"));
            out.push(format!("data: {p2}\n\n"));
        }
        out.push(
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n".to_string(),
        );
        out.push("data: [DONE]\n\n".to_string());
        out
    }

    #[test]
    fn sse_parser_parses_chunked_tool_calls_and_finish_reason() {
        let mut parser = SseParser::new();
        let mut acc = ToolCallAccumulator::new();
        let mut finish_reason = None;

        let stream = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"mcp__vp__list_lanes\",\"arguments\":\"{\\\"repo\\\"\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_2\",\"type\":\"function\",\"function\":{\"name\":\"mcp__creo__search\",\"arguments\":\"{\\\"q\\\":\\\"hi\\\"}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\":\\\"vp\\\"}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        for ev in parser.push_bytes(stream.as_bytes()) {
            match ev {
                SseEvent::ToolCallDelta(d) => acc.push(d),
                SseEvent::FinishReason(r) => finish_reason = Some(r),
                _ => {}
            }
        }
        assert_eq!(finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(
            acc.finish().unwrap(),
            vec![
                AssembledToolCall {
                    id: "call_1".to_string(),
                    name: "mcp__vp__list_lanes".to_string(),
                    arguments: "{\"repo\":\"vp\"}".to_string(),
                },
                AssembledToolCall {
                    id: "call_2".to_string(),
                    name: "mcp__creo__search".to_string(),
                    arguments: "{\"q\":\"hi\"}".to_string(),
                },
            ]
        );
    }

    #[test]
    fn sse_parser_ignores_invalid_tool_call_index_and_accumulator_detects_overflow() {
        let mut parser = SseParser::new();
        let bad_index = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":\"bad\",\"id\":\"x\",\"function\":{\"name\":\"foo\",\"arguments\":\"{}\"}},{\"index\":-1,\"id\":\"y\",\"function\":{\"name\":\"bar\",\"arguments\":\"{}\"}},{\"index\":null,\"id\":\"ok_null\",\"function\":{\"name\":\"baz\",\"arguments\":\"{}\"}}]}}]}\n\n";
        let events = parser.push_bytes(bad_index.as_bytes());
        assert_eq!(events.len(), 1);
        match &events[0] {
            SseEvent::ToolCallDelta(d) => {
                assert_eq!(d.id.as_deref(), Some("ok_null"));
                assert_eq!(d.index, 2);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // スロット数上限超過
        let mut acc_slots = ToolCallAccumulator::new();
        for i in 0..=MAX_TOOL_CALLS_PER_ROUND {
            acc_slots.push(SseToolCallDelta {
                index: i,
                id: Some(format!("c{i}")),
                name: Some("t".to_string()),
                arguments: Some("{}".to_string()),
            });
        }
        assert!(acc_slots.finish().is_err());

        // name 長上限超過
        let mut acc_name = ToolCallAccumulator::new();
        acc_name.push(SseToolCallDelta {
            index: 0,
            id: Some("c0".to_string()),
            name: Some("a".repeat(MAX_TOOL_NAME_BYTES + 1)),
            arguments: Some("{}".to_string()),
        });
        assert!(acc_name.finish().is_err());

        // arguments 長上限超過
        let mut acc_args = ToolCallAccumulator::new();
        acc_args.push(SseToolCallDelta {
            index: 0,
            id: Some("c0".to_string()),
            name: Some("t".to_string()),
            arguments: Some("a".repeat(MAX_TOOL_ARGS_BYTES + 1)),
        });
        assert!(acc_args.finish().is_err());
    }

    #[test]
    fn build_chat_request_body_with_tools_omits_key_when_empty() {
        let registry = BokkaProfileRegistry::builtin();
        let profile = registry.resolve(None);
        let history = vec![StoredMessage {
            role: MessageRole::User,
            content: "hi".to_string(),
            created_at_ms: 0,
            error: None,
        }];

        let without_tools =
            build_chat_request_body_with_tools("plamo-3", profile, &history, &[], &[]);
        assert!(without_tools.get("tools").is_none());

        let tool = mock_route("vp", "list_lanes", true, ToolKind::Read).to_openai_tool();
        let extra = vec![
            serde_json::json!({
                "role": "assistant",
                "content": null,
                "tool_calls": [{ "id": "c1", "type": "function", "function": { "name": "mcp__vp__list_lanes", "arguments": "{}" } }]
            }),
            serde_json::json!({
                "role": "tool",
                "tool_call_id": "c1",
                "content": "ok"
            }),
        ];
        let with_tools =
            build_chat_request_body_with_tools("plamo-3", profile, &history, &extra, &[tool]);
        assert_eq!(with_tools["tools"].as_array().unwrap().len(), 1);
        let msgs = with_tools["messages"].as_array().unwrap();
        assert_eq!(msgs[msgs.len() - 2]["role"], "assistant");
        assert_eq!(msgs[msgs.len() - 1]["role"], "tool");
        assert_eq!(msgs[msgs.len() - 1]["tool_call_id"], "c1");
    }

    #[tokio::test]
    async fn acp_read_only_tool_auto_executes_without_permission_prompt() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let captured_srv = Arc::clone(&captured);
        let server = tokio::spawn(async move {
            // Round 1: request read-only tool
            let (mut s1, _) = listener.accept().await.unwrap();
            if let Some(body) = read_http_json_body(&mut s1).await {
                captured_srv.lock().unwrap().push(body);
            }
            write_sse_response(
                &mut s1,
                &sse_tool_call_chunks(&[(
                    "call_ro_1",
                    "mcp__creo__search_notes",
                    "{\"q\":\"vp\"}",
                )]),
            )
            .await;

            // Round 2: return final answer
            let (mut s2, _) = listener.accept().await.unwrap();
            if let Some(body) = read_http_json_body(&mut s2).await {
                captured_srv.lock().unwrap().push(body);
            }
            write_sse_response(
                &mut s2,
                &[
                    "data: {\"choices\":[{\"delta\":{\"content\":\"検索完了です\"}}]}\n\n"
                        .to_string(),
                    "data: [DONE]\n\n".to_string(),
                ],
            )
            .await;
        });

        let executor = Arc::new(MockToolExecutor::new(vec![mock_route(
            "creo",
            "search_notes",
            true,
            ToolKind::Search,
        )]));
        let tmp = tempfile::tempdir().unwrap();
        let state = Arc::new(
            BokkaAcpState::with_override(
                tmp.path().to_path_buf(),
                format!("http://{addr}"),
                Some(vec!["plamo-3-chat".to_string()]),
            )
            .with_tool_executor(executor.clone()),
        );
        let (client_ch, agent_ch) = Channel::duplex();
        let agent_task = tokio::spawn(run_with_transport(Arc::clone(&state), agent_ch));

        let perm_count = Arc::new(AtomicUsize::new(0));
        let perm_count_rx = Arc::clone(&perm_count);
        let updates = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let updates_rx = Arc::clone(&updates);

        let result = Client
            .v1()
            .on_receive_request(
                async move |req: RequestPermissionRequest, responder, _cx| {
                    perm_count_rx.fetch_add(1, Ordering::SeqCst);
                    let opt = req.options[0].option_id.clone();
                    responder.respond(RequestPermissionResponse::new(
                        RequestPermissionOutcome::Selected(
                            agent_client_protocol::v1::schema::SelectedPermissionOutcome::new(opt),
                        ),
                    ))
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_notification(
                async move |notif: SessionNotification, _cx| {
                    updates_rx
                        .lock()
                        .unwrap()
                        .push(serde_json::to_value(notif.update).unwrap());
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(client_ch, async move |cx| {
                let _init: InitializeResponse = cx
                    .send_request(InitializeRequest::new(
                        agent_client_protocol::schema::ProtocolVersion::V1,
                    ))
                    .block_task()
                    .await?;
                let created: NewSessionResponse = cx
                    .send_request(NewSessionRequest::new(tmp.path()))
                    .block_task()
                    .await?;
                let resp: PromptResponse = cx
                    .send_request(PromptRequest::new(
                        created.session_id,
                        vec![ContentBlock::Text(TextContent::new("調べて"))],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(resp.stop_reason, StopReason::EndTurn);
                Ok(())
            })
            .await;

        result.unwrap();
        let _ = agent_task.await;
        let _ = server.await;

        assert_eq!(perm_count.load(Ordering::SeqCst), 0);
        assert_eq!(executor.recorded_calls().len(), 1);

        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0]["tools"].as_array().unwrap().len(), 1);
        let round2_msgs = reqs[1]["messages"].as_array().unwrap();
        let tool_msg = round2_msgs.last().unwrap();
        assert_eq!(tool_msg["role"], "tool");
        assert_eq!(tool_msg["tool_call_id"], "call_ro_1");
        assert!(
            tool_msg["content"]
                .as_str()
                .unwrap()
                .contains("search_notes")
        );

        let notifs = updates.lock().unwrap();
        // ToolCallStatus::Pending は #[default] のため skip_serializing_if で JSON から省略される
        assert!(
            notifs.iter().any(|u| u["sessionUpdate"] == "tool_call"
                && (u.get("status").is_none() || u["status"] == "pending")
                && u["name"] == "mcp__creo__search_notes"
                && u["kind"] == "search"),
            "missing pending tool_call notification: {notifs:?}"
        );
        assert!(
            notifs
                .iter()
                .any(|u| u["sessionUpdate"] == "tool_call_update" && u["status"] == "in_progress"),
            "missing in_progress tool_call_update notification: {notifs:?}"
        );
        assert!(
            notifs
                .iter()
                .any(|u| u["sessionUpdate"] == "tool_call_update" && u["status"] == "completed"),
            "missing completed tool_call_update notification: {notifs:?}"
        );
    }

    #[tokio::test]
    async fn acp_write_tool_permission_allow_once_and_allow_always() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // Turn 1: call write tool (allow_once) -> final
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_json_body(&mut s).await;
            write_sse_response(
                &mut s,
                &sse_tool_call_chunks(&[("c1", "mcp__creo__patch_memory", "{\"q\":\"1\"}")]),
            )
            .await;
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_json_body(&mut s).await;
            write_sse_response(
                &mut s,
                &[
                    "data: {\"choices\":[{\"delta\":{\"content\":\"done1\"}}]}\n\n".to_string(),
                    "data: [DONE]\n\n".to_string(),
                ],
            )
            .await;

            // Turn 2: call write tool (allow_always) -> final
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_json_body(&mut s).await;
            write_sse_response(
                &mut s,
                &sse_tool_call_chunks(&[("c2", "mcp__creo__patch_memory", "{\"q\":\"2\"}")]),
            )
            .await;
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_json_body(&mut s).await;
            write_sse_response(
                &mut s,
                &[
                    "data: {\"choices\":[{\"delta\":{\"content\":\"done2\"}}]}\n\n".to_string(),
                    "data: [DONE]\n\n".to_string(),
                ],
            )
            .await;

            // Turn 3: call write tool (should skip permission prompt!) -> final
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_json_body(&mut s).await;
            write_sse_response(
                &mut s,
                &sse_tool_call_chunks(&[("c3", "mcp__creo__patch_memory", "{\"q\":\"3\"}")]),
            )
            .await;
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_json_body(&mut s).await;
            write_sse_response(
                &mut s,
                &[
                    "data: {\"choices\":[{\"delta\":{\"content\":\"done3\"}}]}\n\n".to_string(),
                    "data: [DONE]\n\n".to_string(),
                ],
            )
            .await;
        });

        let executor = Arc::new(MockToolExecutor::new(vec![mock_route(
            "creo",
            "patch_memory",
            false,
            ToolKind::Edit,
        )]));
        let tmp = tempfile::tempdir().unwrap();
        let state = Arc::new(
            BokkaAcpState::with_override(
                tmp.path().to_path_buf(),
                format!("http://{addr}"),
                Some(vec!["plamo-3-chat".to_string()]),
            )
            .with_tool_executor(executor.clone()),
        );
        let (client_ch, agent_ch) = Channel::duplex();
        let agent_task = tokio::spawn(run_with_transport(Arc::clone(&state), agent_ch));

        let perm_count = Arc::new(AtomicUsize::new(0));
        let perm_count_rx = Arc::clone(&perm_count);

        let result = Client
            .v1()
            .on_receive_request(
                async move |req: RequestPermissionRequest, responder, _cx| {
                    let n = perm_count_rx.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(req.options.len(), 4);
                    let chosen = if n == 0 {
                        PermissionOptionId::new("allow_once")
                    } else {
                        PermissionOptionId::new("allow_always")
                    };
                    responder.respond(RequestPermissionResponse::new(
                        RequestPermissionOutcome::Selected(
                            agent_client_protocol::v1::schema::SelectedPermissionOutcome::new(
                                chosen,
                            ),
                        ),
                    ))
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_with(client_ch, async move |cx| {
                let _init: InitializeResponse = cx
                    .send_request(InitializeRequest::new(
                        agent_client_protocol::schema::ProtocolVersion::V1,
                    ))
                    .block_task()
                    .await?;
                let created: NewSessionResponse = cx
                    .send_request(NewSessionRequest::new(tmp.path()))
                    .block_task()
                    .await?;
                let sid = created.session_id;
                for text in ["t1", "t2", "t3"] {
                    let resp: PromptResponse = cx
                        .send_request(PromptRequest::new(
                            sid.clone(),
                            vec![ContentBlock::Text(TextContent::new(text))],
                        ))
                        .block_task()
                        .await?;
                    assert_eq!(resp.stop_reason, StopReason::EndTurn);
                }
                Ok(())
            })
            .await;

        result.unwrap();
        let _ = agent_task.await;
        let _ = server.await;

        assert_eq!(perm_count.load(Ordering::SeqCst), 2);
        assert_eq!(executor.recorded_calls().len(), 3);
    }

    #[tokio::test]
    async fn acp_write_tool_reject_once_reject_always_and_cancelled() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let captured_srv = Arc::clone(&captured);
        let server = tokio::spawn(async move {
            // Turn 1: reject_once -> LLM receives rejection and replies
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_json_body(&mut s).await;
            write_sse_response(
                &mut s,
                &sse_tool_call_chunks(&[("r1", "mcp__creo__delete_todo", "{}")]),
            )
            .await;
            let (mut s, _) = listener.accept().await.unwrap();
            if let Some(body) = read_http_json_body(&mut s).await {
                captured_srv.lock().unwrap().push(body);
            }
            write_sse_response(
                &mut s,
                &[
                    "data: {\"choices\":[{\"delta\":{\"content\":\"拒否を了解\"}}]}\n\n"
                        .to_string(),
                    "data: [DONE]\n\n".to_string(),
                ],
            )
            .await;

            // Turn 2: reject_always -> LLM receives rejection
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_json_body(&mut s).await;
            write_sse_response(
                &mut s,
                &sse_tool_call_chunks(&[("r2", "mcp__creo__delete_todo", "{}")]),
            )
            .await;
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_json_body(&mut s).await;
            write_sse_response(
                &mut s,
                &[
                    "data: {\"choices\":[{\"delta\":{\"content\":\"常に拒否\"}}]}\n\n".to_string(),
                    "data: [DONE]\n\n".to_string(),
                ],
            )
            .await;

            // Turn 3: auto-rejected without asking -> LLM replies
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_json_body(&mut s).await;
            write_sse_response(
                &mut s,
                &sse_tool_call_chunks(&[("r3", "mcp__creo__delete_todo", "{}")]),
            )
            .await;
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_json_body(&mut s).await;
            write_sse_response(
                &mut s,
                &[
                    "data: {\"choices\":[{\"delta\":{\"content\":\"スキップ\"}}]}\n\n".to_string(),
                    "data: [DONE]\n\n".to_string(),
                ],
            )
            .await;

            // Turn 4: permission Cancelled -> StopReason::Cancelled immediately
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_json_body(&mut s).await;
            write_sse_response(
                &mut s,
                &sse_tool_call_chunks(&[("c4", "mcp__creo__write_file", "{}")]),
            )
            .await;
        });

        let executor = Arc::new(MockToolExecutor::new(vec![
            mock_route("creo", "delete_todo", false, ToolKind::Delete),
            mock_route("creo", "write_file", false, ToolKind::Edit),
        ]));
        let tmp = tempfile::tempdir().unwrap();
        let state = Arc::new(
            BokkaAcpState::with_override(
                tmp.path().to_path_buf(),
                format!("http://{addr}"),
                Some(vec!["plamo-3-chat".to_string()]),
            )
            .with_tool_executor(executor.clone()),
        );
        let (client_ch, agent_ch) = Channel::duplex();
        let agent_task = tokio::spawn(run_with_transport(Arc::clone(&state), agent_ch));

        let perm_count = Arc::new(AtomicUsize::new(0));
        let perm_count_rx = Arc::clone(&perm_count);

        let result = Client
            .v1()
            .on_receive_request(
                async move |_req: RequestPermissionRequest, responder, _cx| {
                    let n = perm_count_rx.fetch_add(1, Ordering::SeqCst);
                    let outcome = match n {
                        0 => RequestPermissionOutcome::Selected(
                            agent_client_protocol::v1::schema::SelectedPermissionOutcome::new(
                                PermissionOptionId::new("reject_once"),
                            ),
                        ),
                        1 => RequestPermissionOutcome::Selected(
                            agent_client_protocol::v1::schema::SelectedPermissionOutcome::new(
                                PermissionOptionId::new("reject_always"),
                            ),
                        ),
                        _ => RequestPermissionOutcome::Cancelled,
                    };
                    responder.respond(RequestPermissionResponse::new(outcome))
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_with(client_ch, async move |cx| {
                let _init: InitializeResponse = cx
                    .send_request(InitializeRequest::new(
                        agent_client_protocol::schema::ProtocolVersion::V1,
                    ))
                    .block_task()
                    .await?;
                let created: NewSessionResponse = cx
                    .send_request(NewSessionRequest::new(tmp.path()))
                    .block_task()
                    .await?;
                let sid = created.session_id;
                for _ in 0..3 {
                    let resp: PromptResponse = cx
                        .send_request(PromptRequest::new(
                            sid.clone(),
                            vec![ContentBlock::Text(TextContent::new("消して"))],
                        ))
                        .block_task()
                        .await?;
                    assert_eq!(resp.stop_reason, StopReason::EndTurn);
                }
                let cancel_resp: PromptResponse = cx
                    .send_request(PromptRequest::new(
                        sid,
                        vec![ContentBlock::Text(TextContent::new("書いて"))],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(cancel_resp.stop_reason, StopReason::Cancelled);
                Ok(())
            })
            .await;

        result.unwrap();
        let _ = agent_task.await;
        let _ = server.await;

        assert_eq!(perm_count.load(Ordering::SeqCst), 3);
        assert!(executor.recorded_calls().is_empty());
        let reqs = captured.lock().unwrap();
        let tool_msg = reqs[0]["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(tool_msg["role"], "tool");
        assert!(tool_msg["content"].as_str().unwrap().contains("拒否"));
    }

    #[tokio::test]
    async fn acp_max_tool_rounds_stops_with_max_turn_requests() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for round in 0..MAX_TOOL_ROUNDS {
                let (mut s, _) = listener.accept().await.unwrap();
                let _ = read_http_json_body(&mut s).await;
                let id = format!("loop_{round}");
                write_sse_response(
                    &mut s,
                    &sse_tool_call_chunks(&[(id.as_str(), "mcp__vp__get_status", "{}")]),
                )
                .await;
            }
        });

        let executor = Arc::new(MockToolExecutor::new(vec![mock_route(
            "vp",
            "get_status",
            true,
            ToolKind::Read,
        )]));
        let tmp = tempfile::tempdir().unwrap();
        let state = Arc::new(
            BokkaAcpState::with_override(
                tmp.path().to_path_buf(),
                format!("http://{addr}"),
                Some(vec!["plamo-3-chat".to_string()]),
            )
            .with_tool_executor(executor.clone()),
        );
        let (client_ch, agent_ch) = Channel::duplex();
        let agent_task = tokio::spawn(run_with_transport(Arc::clone(&state), agent_ch));

        let updates = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let updates_rx = Arc::clone(&updates);

        let result = Client
            .v1()
            .on_receive_notification(
                async move |notif: SessionNotification, _cx| {
                    updates_rx
                        .lock()
                        .unwrap()
                        .push(serde_json::to_value(notif.update).unwrap());
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(client_ch, async move |cx| {
                let _init: InitializeResponse = cx
                    .send_request(InitializeRequest::new(
                        agent_client_protocol::schema::ProtocolVersion::V1,
                    ))
                    .block_task()
                    .await?;
                let created: NewSessionResponse = cx
                    .send_request(NewSessionRequest::new(tmp.path()))
                    .block_task()
                    .await?;
                let resp: PromptResponse = cx
                    .send_request(PromptRequest::new(
                        created.session_id,
                        vec![ContentBlock::Text(TextContent::new("無限ループ"))],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(resp.stop_reason, StopReason::MaxTurnRequests);
                Ok(())
            })
            .await;

        result.unwrap();
        let _ = agent_task.await;
        let _ = server.await;
        assert_eq!(executor.recorded_calls().len(), MAX_TOOL_ROUNDS);
        let notifs = updates.lock().unwrap();
        assert!(
            notifs
                .iter()
                .any(|u| u["sessionUpdate"] == "agent_message_chunk"
                    && u["content"]["text"] == MAX_TOOL_ROUNDS_MSG),
            "MaxTurnRequests live message missing: {notifs:?}"
        );
    }

    #[tokio::test]
    async fn acp_cancel_aborts_running_tool_execution_immediately() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_json_body(&mut s).await;
            write_sse_response(
                &mut s,
                &sse_tool_call_chunks(&[("slow_1", "mcp__vp__read_slow", "{}")]),
            )
            .await;
        });

        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let executor = Arc::new(
            MockToolExecutor::new(vec![mock_route("vp", "read_slow", true, ToolKind::Read)])
                .with_delay(Duration::from_secs(30), started_tx),
        );
        let tmp = tempfile::tempdir().unwrap();
        let state = Arc::new(
            BokkaAcpState::with_override(
                tmp.path().to_path_buf(),
                format!("http://{addr}"),
                Some(vec!["plamo-3-chat".to_string()]),
            )
            .with_tool_executor(executor),
        );
        let (client_ch, agent_ch) = Channel::duplex();
        let agent_task = tokio::spawn(run_with_transport(Arc::clone(&state), agent_ch));

        let result = Client
            .v1()
            .connect_with(client_ch, async move |cx| {
                let _init: InitializeResponse = cx
                    .send_request(InitializeRequest::new(
                        agent_client_protocol::schema::ProtocolVersion::V1,
                    ))
                    .block_task()
                    .await?;
                let created: NewSessionResponse = cx
                    .send_request(NewSessionRequest::new(tmp.path()))
                    .block_task()
                    .await?;
                let sid = created.session_id.clone();

                let cx_cancel = cx.clone();
                let sid_cancel = sid.clone();
                tokio::spawn(async move {
                    let _ = started_rx.await;
                    let _ = cx_cancel.send_notification(CancelNotification::new(sid_cancel));
                });

                let start = tokio::time::Instant::now();
                let resp: PromptResponse = cx
                    .send_request(PromptRequest::new(
                        sid,
                        vec![ContentBlock::Text(TextContent::new("遅いツール"))],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(resp.stop_reason, StopReason::Cancelled);
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "tool cancel should return immediately, took {:?}",
                    start.elapsed()
                );
                Ok(())
            })
            .await;

        result.unwrap();
        let _ = agent_task.await;
        let _ = server.await;
    }

    #[tokio::test]
    async fn acp_load_session_replaces_existing_session_tools() {
        let first = Arc::new(MockToolExecutor::new(vec![mock_route(
            "s1",
            "read_one",
            true,
            ToolKind::Read,
        )]));
        let second = Arc::new(MockToolExecutor::new(vec![mock_route(
            "s2",
            "read_two",
            true,
            ToolKind::Read,
        )]));
        let first_clone = Arc::clone(&first);
        let second_clone = Arc::clone(&second);
        let call_num = Arc::new(AtomicUsize::new(0));
        let call_num_factory = Arc::clone(&call_num);

        let tmp = tempfile::tempdir().unwrap();
        let state = Arc::new(
            BokkaAcpState::with_override(
                tmp.path().to_path_buf(),
                "http://127.0.0.1:9".to_string(),
                Some(vec!["plamo-3-chat".to_string()]),
            )
            .with_tool_executor_factory(Arc::new(move |_| {
                if call_num_factory.fetch_add(1, Ordering::SeqCst) == 0 {
                    Arc::clone(&first_clone) as Arc<dyn ToolExecutor>
                } else {
                    Arc::clone(&second_clone) as Arc<dyn ToolExecutor>
                }
            })),
        );
        let (client_ch, agent_ch) = Channel::duplex();
        let agent_task = tokio::spawn(run_with_transport(Arc::clone(&state), agent_ch));

        let state_check = Arc::clone(&state);
        let result = Client
            .v1()
            .connect_with(client_ch, async move |cx| {
                let _init: InitializeResponse = cx
                    .send_request(InitializeRequest::new(
                        agent_client_protocol::schema::ProtocolVersion::V1,
                    ))
                    .block_task()
                    .await?;
                let created: NewSessionResponse = cx
                    .send_request(NewSessionRequest::new(tmp.path()))
                    .block_task()
                    .await?;
                let sid = created.session_id.clone();
                assert_eq!(
                    state_check.get_session_tools(&sid.to_string()).list_tools()[0].tool_name,
                    "read_one"
                );
                state_check.set_permission_memory(
                    &sid.to_string(),
                    "mcp__s1__read_one",
                    PermissionMemory::AllowAlways,
                );
                let _loaded: LoadSessionResponse = cx
                    .send_request(LoadSessionRequest::new(sid.clone(), tmp.path()))
                    .block_task()
                    .await?;
                assert_eq!(
                    state_check.get_session_tools(&sid.to_string()).list_tools()[0].tool_name,
                    "read_two"
                );
                assert!(
                    state_check
                        .get_permission_memory(&sid.to_string(), "mcp__s1__read_one")
                        .is_none(),
                    "load_session must clear session_permissions"
                );
                Ok(())
            })
            .await;

        result.unwrap();
        let _ = agent_task.await;
        assert!(first.shutdown_called.load(Ordering::SeqCst));
        assert!(
            second.shutdown_called.load(Ordering::SeqCst),
            "shutdown_all_tools must shut down active hubs on transport exit"
        );
    }

    #[tokio::test]
    async fn acp_duplicate_tool_call_ids_and_empty_args_are_normalized() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let captured_srv = Arc::clone(&captured);
        let server = tokio::spawn(async move {
            // Round 1: duplicate "call_0" twice with empty arguments
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_http_json_body(&mut s).await;
            write_sse_response(
                &mut s,
                &sse_tool_call_chunks(&[
                    ("call_0", "mcp__vp__get_status", ""),
                    ("call_0", "mcp__vp__get_status", "   "),
                ]),
            )
            .await;

            // Round 2: another duplicate "call_0"
            let (mut s, _) = listener.accept().await.unwrap();
            if let Some(body) = read_http_json_body(&mut s).await {
                captured_srv.lock().unwrap().push(body);
            }
            write_sse_response(
                &mut s,
                &sse_tool_call_chunks(&[("call_0", "mcp__vp__get_status", "")]),
            )
            .await;

            // Round 3: final response
            let (mut s, _) = listener.accept().await.unwrap();
            if let Some(body) = read_http_json_body(&mut s).await {
                captured_srv.lock().unwrap().push(body);
            }
            write_sse_response(
                &mut s,
                &[
                    "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n".to_string(),
                    "data: [DONE]\n\n".to_string(),
                ],
            )
            .await;
        });

        let executor = Arc::new(MockToolExecutor::new(vec![mock_route(
            "vp",
            "get_status",
            true,
            ToolKind::Read,
        )]));
        let tmp = tempfile::tempdir().unwrap();
        let state = Arc::new(
            BokkaAcpState::with_override(
                tmp.path().to_path_buf(),
                format!("http://{addr}"),
                Some(vec!["plamo-3-chat".to_string()]),
            )
            .with_tool_executor(executor),
        );
        let (client_ch, agent_ch) = Channel::duplex();
        let agent_task = tokio::spawn(run_with_transport(Arc::clone(&state), agent_ch));

        let acp_tc_ids = Arc::new(Mutex::new(Vec::<String>::new()));
        let acp_tc_ids_rx = Arc::clone(&acp_tc_ids);

        let result = Client
            .v1()
            .on_receive_notification(
                async move |notif: SessionNotification, _cx| {
                    let val = serde_json::to_value(notif.update).unwrap();
                    if val["sessionUpdate"] == "tool_call"
                        && let Some(id) = val["toolCallId"].as_str()
                    {
                        acp_tc_ids_rx.lock().unwrap().push(id.to_string());
                    }
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(client_ch, async move |cx| {
                let _init: InitializeResponse = cx
                    .send_request(InitializeRequest::new(
                        agent_client_protocol::schema::ProtocolVersion::V1,
                    ))
                    .block_task()
                    .await?;
                let created: NewSessionResponse = cx
                    .send_request(NewSessionRequest::new(tmp.path()))
                    .block_task()
                    .await?;
                let resp: PromptResponse = cx
                    .send_request(PromptRequest::new(
                        created.session_id,
                        vec![ContentBlock::Text(TextContent::new("重複ID"))],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(resp.stop_reason, StopReason::EndTurn);
                Ok(())
            })
            .await;

        result.unwrap();
        let _ = agent_task.await;
        let _ = server.await;

        let ids = acp_tc_ids.lock().unwrap().clone();
        assert_eq!(ids.len(), 3);
        let unique_acp: HashSet<&String> = ids.iter().collect();
        assert_eq!(
            unique_acp.len(),
            3,
            "ACP ToolCallIds must be unique: {ids:?}"
        );

        let reqs = captured.lock().unwrap();
        let final_msgs = reqs[1]["messages"].as_array().unwrap();
        let mut assistant_ids = Vec::new();
        let mut tool_ids = Vec::new();
        for msg in final_msgs {
            if msg["role"] == "assistant"
                && let Some(tcs) = msg["tool_calls"].as_array()
            {
                for tc in tcs {
                    assistant_ids.push(tc["id"].as_str().unwrap().to_string());
                    assert_eq!(
                        tc["function"]["arguments"], "{}",
                        "empty arguments must be normalized to \"{{}}\""
                    );
                }
            }
            if msg["role"] == "tool" {
                tool_ids.push(msg["tool_call_id"].as_str().unwrap().to_string());
            }
        }
        assert_eq!(assistant_ids.len(), 3);
        assert_eq!(assistant_ids, tool_ids);
        let unique_openai: HashSet<&String> = assistant_ids.iter().collect();
        assert_eq!(
            unique_openai.len(),
            3,
            "OpenAI tool_call_ids must be unique across rounds: {assistant_ids:?}"
        );
    }

    #[tokio::test]
    async fn acp_permission_memory_is_bound_to_permission_key() {
        let tmp = tempfile::tempdir().unwrap();
        let state = BokkaAcpState::with_override(
            tmp.path().to_path_buf(),
            "http://127.0.0.1:9".to_string(),
            Some(vec!["plamo-3-chat".to_string()]),
        );
        let mut r1 = mock_route("creo", "patch_memory", false, ToolKind::Edit);
        r1.permission_key = "mcp:server_a_hash".to_string();
        let mut r2 = mock_route("creo", "patch_memory", false, ToolKind::Edit);
        r2.permission_key = "mcp:server_b_hash".to_string();

        state.set_permission_memory("s1", &r1.permission_key, PermissionMemory::AllowAlways);
        assert_eq!(
            state.get_permission_memory("s1", &r1.permission_key),
            Some(PermissionMemory::AllowAlways)
        );
        assert_eq!(state.get_permission_memory("s1", &r2.permission_key), None);
    }
}
