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

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, CancelNotification, ContentBlock, ContentChunk, Implementation,
    InitializeRequest, InitializeResponse, LoadSessionRequest, LoadSessionResponse,
    NewSessionRequest, NewSessionResponse, PromptRequest, PromptResponse, SessionConfigOption,
    SessionConfigOptionCategory, SessionConfigOptionValue, SessionConfigSelectOption, SessionId,
    SessionNotification, SessionUpdate, SetSessionConfigOptionRequest,
    SetSessionConfigOptionResponse, StopReason, TextContent,
};
use agent_client_protocol::{Agent, Client, ConnectTo, Error, Stdio};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use vp_bokka::resident::{
    ResidentSettings, chat_model_rank, normalize_status_liveness, normalized_base, probe_models,
    read_status, resolve_infer_base_url, select_chat_model, validate_loopback_url,
};

use crate::bokka_acp_profiles::{
    BokkaProfile, BokkaProfileRegistry, DEFAULT_PROFILE_ID, DEFAULT_SYSTEM_PROMPT,
};

pub const SESSIONS_REL_DIR: &str = "bokka-acp/sessions";
pub const SESSION_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_MAX_TOKENS: u32 = 1024;
pub const MAX_HISTORY_TURNS: usize = 12;
pub const MAX_HISTORY_CHARS: usize = 8_000;
pub const MAX_SSE_LINE_BYTES: usize = 64 * 1024;
pub const MAX_RESPONSE_BYTES: usize = 128 * 1024;
pub const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;
pub const MAX_ERROR_BODY_CHARS: usize = 240;
pub const MAX_SESSION_FILE_BYTES: u64 = 4 * 1024 * 1024;
pub const MAX_SESSION_ID_LEN: usize = 128;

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

    let mut messages =
        Vec::with_capacity(1 + kept_pairs.len() * 2 + usize::from(current_user.is_some()));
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

    serde_json::json!({
        "model": model,
        "messages": messages,
        "stream": true,
        "max_tokens": max_tokens,
    })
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

/// OpenAI 互換 SSE ストリームから抽出したイベント。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseEvent {
    Reasoning(String),
    Delta(String),
    Error(String),
    Done,
}

/// バイト境界・UTF-8 マルチバイト境界・改行分割・64 KiB 行上限に耐える O(N) SSE パーサ。
#[derive(Debug, Default)]
pub struct SseParser {
    pending: Vec<u8>,
    dropping_long_line: bool,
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
                if self.dropping_long_line {
                    self.dropping_long_line = false;
                    self.pending.clear();
                    continue;
                }
                if self.pending.len().saturating_add(seg.len()) > MAX_SSE_LINE_BYTES {
                    self.pending.clear();
                    continue;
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
                if !self.dropping_long_line {
                    if self.pending.len().saturating_add(slice.len()) > MAX_SSE_LINE_BYTES {
                        self.pending.clear();
                        self.dropping_long_line = true;
                    } else {
                        self.pending.extend_from_slice(slice);
                    }
                }
                break;
            }
        }
        events
    }

    /// EOF 到達時に末尾の改行なし残余行を処理する。
    pub fn finish(&mut self) -> Vec<SseEvent> {
        if self.done || self.dropping_long_line || self.pending.is_empty() {
            self.pending.clear();
            self.dropping_long_line = false;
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
        let Some(delta) = json
            .get("choices")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("delta"))
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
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

pub struct BokkaAcpState {
    pub state_dir: PathBuf,
    pub sessions_dir: PathBuf,
    pub profile: Option<String>,
    pub profiles: BokkaProfileRegistry,
    endpoint_override: Option<String>,
    model_override: Option<Vec<String>>,
    sessions: Mutex<HashMap<String, SessionFile>>,
    persist_lock: Arc<Mutex<()>>,
    active_prompts: Mutex<HashMap<String, CancellationToken>>,
}

struct ActivePromptGuard {
    state: Arc<BokkaAcpState>,
    session_id: String,
}

impl Drop for ActivePromptGuard {
    fn drop(&mut self) {
        self.state
            .active_prompts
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
            sessions: Mutex::new(HashMap::new()),
            persist_lock: Arc::new(Mutex::new(())),
            active_prompts: Mutex::new(HashMap::new()),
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
            sessions: Mutex::new(HashMap::new()),
            persist_lock: Arc::new(Mutex::new(())),
            active_prompts: Mutex::new(HashMap::new()),
        }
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

    fn begin_prompt(&self, session_id: &str) -> Result<CancellationToken, Error> {
        let mut active = self
            .active_prompts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if active.contains_key(session_id) {
            return Err(Error::invalid_request()
                .data("prompt already in progress for this session".to_string()));
        }
        let token = CancellationToken::new();
        active.insert(session_id.to_string(), token.clone());
        Ok(token)
    }

    fn cancel_prompt(&self, session_id: &str) {
        let token = self
            .active_prompts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .cloned();
        if let Some(token) = token {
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

enum PromptOutcome {
    EndTurn {
        assistant_text: String,
        truncated: bool,
    },
    Cancelled {
        assistant_text: String,
    },
    Failed {
        assistant_text: String,
        error: String,
    },
}

async fn stream_chat_completion(
    url: &str,
    body: &serde_json::Value,
    prefill_think: bool,
    cancel: &CancellationToken,
    mut on_segment: impl FnMut(StreamSegment) -> Result<(), Error>,
) -> PromptOutcome {
    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return PromptOutcome::Failed {
                assistant_text: String::new(),
                error: format!("HTTP クライアント初期化失敗: {e}"),
            };
        }
    };

    let send_res = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            return PromptOutcome::Cancelled { assistant_text: String::new() };
        }
        res = tokio::time::timeout(HEADER_TIMEOUT, client.post(url).json(body).send()) => res,
    };
    let mut resp = match send_res {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            return PromptOutcome::Failed {
                assistant_text: String::new(),
                error: format!("推論サーバーへの接続に失敗しました: {e}"),
            };
        }
        Err(_) => {
            return PromptOutcome::Failed {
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
                return PromptOutcome::Cancelled { assistant_text: String::new() };
            }
            text = read_error_body_capped(resp, MAX_ERROR_BODY_BYTES) => text,
        };
        let detail = truncate_error_body(&detail);
        let msg = if detail.is_empty() {
            format!("推論サーバーがエラーを返しました (HTTP {status})")
        } else {
            format!("推論サーバーがエラーを返しました (HTTP {status}): {detail}")
        };
        return PromptOutcome::Failed {
            assistant_text: String::new(),
            error: msg,
        };
    }

    let mut parser = SseParser::new();
    let mut splitter = ThinkSplitter::with_prefill_think(prefill_think);
    let mut assistant_text = String::new();
    let mut total_bytes = 0usize;
    let mut truncated = false;
    let mut done = false;

    loop {
        if cancel.is_cancelled() {
            return PromptOutcome::Cancelled { assistant_text };
        }
        let next_chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return PromptOutcome::Cancelled { assistant_text };
            }
            res = tokio::time::timeout(CHUNK_TIMEOUT, resp.chunk()) => res,
        };
        let chunk = match next_chunk {
            Ok(Ok(Some(c))) => c,
            Ok(Ok(None)) => break,
            Ok(Err(e)) => {
                return PromptOutcome::Failed {
                    assistant_text,
                    error: format!("ストリーミング受信エラー: {e}"),
                };
            }
            Err(_) => {
                return PromptOutcome::Failed {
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
                            return PromptOutcome::Failed {
                                assistant_text,
                                error: format!("ACP 通知送信失敗: {e}"),
                            };
                        }
                    }
                    if let Err(e) = on_segment(StreamSegment::Thought(text)) {
                        return PromptOutcome::Failed {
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
                            return PromptOutcome::Failed {
                                assistant_text,
                                error: format!("ACP 通知送信失敗: {e}"),
                            };
                        }
                    }
                }
                SseEvent::Error(msg) => {
                    return PromptOutcome::Failed {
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
                            return PromptOutcome::Failed {
                                assistant_text,
                                error: format!("ACP 通知送信失敗: {e}"),
                            };
                        }
                    }
                    if let Err(e) = on_segment(StreamSegment::Thought(text)) {
                        return PromptOutcome::Failed {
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
                            return PromptOutcome::Failed {
                                assistant_text,
                                error: format!("ACP 通知送信失敗: {e}"),
                            };
                        }
                    }
                }
                SseEvent::Error(msg) => {
                    return PromptOutcome::Failed {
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
            return PromptOutcome::Failed {
                assistant_text,
                error: format!("ACP 通知送信失敗: {e}"),
            };
        }
    }

    PromptOutcome::EndTurn {
        assistant_text,
        truncated,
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

    Agent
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
            async move |_req: NewSessionRequest, responder, cx| {
                let state = Arc::clone(&new_state);
                cx.spawn(async move {
                    let (_, models) = state.resolve_endpoint_and_models().await;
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
                let cx = cx.clone();
                cx.clone().spawn(async move {
                    let id = req.session_id.to_string();
                    let busy = state
                        .active_prompts
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .contains_key(&id);
                    if busy {
                        let _ = responder.respond_with_error(
                            Error::invalid_request()
                                .data("prompt already in progress for this session".to_string()),
                        );
                        return Ok(());
                    }
                    let mut session = match load_session_file(&state.sessions_dir, &id) {
                        Ok(s) => s,
                        Err(e) => {
                            let _ = responder
                                .respond_with_error(Error::invalid_params().data(e.to_string()));
                            return Ok(());
                        }
                    };
                    let (_, models) = state.resolve_endpoint_and_models().await;
                    let profile_id = state.resolve_profile_id_with_warn(session.profile.as_deref());
                    session.profile = Some(profile_id.clone());
                    let active_profile = state.profiles.resolve(Some(&profile_id));
                    let synced = sync_selected_model(&mut session, &models, active_profile);
                    // probe 待ちの間に別 prompt が開始されていないか再確認
                    let busy_now = state
                        .active_prompts
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .contains_key(&id);
                    if busy_now {
                        let _ = responder.respond_with_error(
                            Error::invalid_request()
                                .data("prompt already in progress for this session".to_string()),
                        );
                        return Ok(());
                    }
                    if let Err(e) = replay_messages(&cx, &session) {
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
                        .insert(id, session);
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
                            if !sorted.is_empty() && !sorted.iter().any(|m| m == &value) {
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
                let cancel = match state.begin_prompt(&sid) {
                    Ok(token) => token,
                    Err(e) => return responder.respond_with_error(e),
                };
                // spawn の外でガードを構築し、未 poll で drop されても active_prompts から必ず解放する。
                let guard = ActivePromptGuard {
                    state: Arc::clone(&state),
                    session_id: sid.clone(),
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
                    let body = build_chat_request_body_with_profile(
                        &model,
                        active_profile,
                        &history_snapshot,
                    );
                    let prefill_think = model_uses_prefill_think(&model);
                    let outcome =
                        stream_chat_completion(&url, &body, prefill_think, &cancel, |segment| {
                            send_chunk(&cx_task, &sid, segment)
                        })
                        .await;

                    let (assistant_msg, response) = if cancel.is_cancelled() {
                        let assistant_text = match outcome {
                            PromptOutcome::Cancelled { assistant_text }
                            | PromptOutcome::EndTurn { assistant_text, .. }
                            | PromptOutcome::Failed { assistant_text, .. } => assistant_text,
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
                            PromptOutcome::EndTurn {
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
                            PromptOutcome::Cancelled { assistant_text } => (
                                StoredMessage {
                                    role: MessageRole::Assistant,
                                    content: assistant_text,
                                    created_at_ms: now_epoch_ms(),
                                    error: Some(STOPPED_RESPONSE_MSG.to_string()),
                                },
                                Ok(PromptResponse::new(StopReason::Cancelled)),
                            ),
                            PromptOutcome::Failed {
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
        .await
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
    use agent_client_protocol::v1::schema::{SessionConfigId, SessionConfigValueId};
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

        // 64 KiB 超の異常行は破棄して次行を正常再開
        let mut huge = vec![b'x'; MAX_SSE_LINE_BYTES + 128];
        huge.push(b'\n');
        let mut events = parser.push_bytes(&huge);
        events
            .extend(parser.push_bytes(b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n"));
        assert_eq!(events, vec![SseEvent::Delta("ok".to_string())]);

        // error JSON 検知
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
}
