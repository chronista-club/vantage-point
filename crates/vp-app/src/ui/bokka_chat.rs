//! Bokka Chat — World Center 内の対話常駐型ローカル SLM チャット。
//!
//! - **推論先（loopback 厳守）**: `vp_bokka::resident::normalize_status_liveness` →
//!   `resolve_infer_base_url` / `probe_models` / `select_chat_model` でローカル常駐 SLM を解決し、
//!   送信前に必ず `validate_loopback_url`（`build_chat_completions_url`）を通す。
//! - **ストリーミング**: OpenAI 互換 `POST {base_url}/v1/chat/completions`（`stream: true`）を
//!   SSE で逐次受信し、`<think>...</think>`（未閉じ・prefill 型の `</think>` のみも含む）を除去。
//!   `AbortHandle` + `Drop` で中断・破棄時に HTTP タスクを即停止する。
//! - **上限・履歴整形**: SSE 行上限・応答本文上限・履歴トリミング・`max_tokens`・
//!   エラー応答ボディ上限・連続 `user` ロール回避を徹底する。
//! - **永続化**: `<vp_state_dir>/bokka-chat/sessions.json` に世代直列化 + symlink 拒否 +
//!   サイズ上限付きで atomic write し、破損 JSON は空状態へ安全に倒す。

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use creo_ui_gpui::{
    CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName, CreoIconSize,
    CreoListGap, CreoPill, CreoPillSize, CreoPillVariant, CreoScrollList, CreoSurface,
    CreoTextarea, CreoTheme, PresenceDot, PresenceState, SurfaceElevation, SurfacePadding,
    TextareaSubmitMode, logical_px, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement,
    ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Window, div,
    prelude::FluentBuilder,
};
use serde::{Deserialize, Serialize};
use vp_bokka::resident::{
    ENV_INFER_URL, ResidentState, chat_model_rank, current_endpoint, normalize_status_liveness,
    normalized_base, probe_models, read_status, resolve_infer_base_url, select_chat_model, touch,
    validate_loopback_url,
};

use super::VpShell;
use super::bokka_bot;
use super::bokka_recall::{
    RecallItem, RecallSnapshot, build_system_prompt_with_block, capture_recall_snapshot,
};
use super::world_center::{WorldSelection, bokka_avatar_state, render_bokka_avatar_with_bubble};
use super::world_panel::{
    BOKKA_NODE_LABEL, bokka_resident_presence, bokka_resident_summary, ensure_bokka_overview_fresh,
    ensure_title_outcomes,
};

pub(crate) const BOKKA_CHAT_NODE_LABEL: &str = "Bokka Chat";
pub(crate) const SESSIONS_REL_PATH: &str = "bokka-chat/sessions.json";
pub(crate) const SCHEMA_VERSION: u32 = 1;
const DEFAULT_SESSION_TITLE: &str = "新しい会話";
const MAX_SESSION_TITLE_CHARS: usize = 24;
const MAX_ERROR_BODY_CHARS: usize = 240;
const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;
const MAX_SSE_LINE_BYTES: usize = 64 * 1024;
pub(crate) const MAX_RESPONSE_BYTES: usize = 128 * 1024;
const MAX_SESSIONS_FILE_BYTES: u64 = 8 * 1024 * 1024;
pub(crate) const DEFAULT_MAX_TOKENS: u32 = 1024;
pub(crate) const MAX_HISTORY_TURNS: usize = 12;
pub(crate) const MAX_HISTORY_CHARS: usize = 8_000;
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const HEADER_TIMEOUT: Duration = Duration::from_secs(60);
const ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(5);
const CHUNK_TIMEOUT: Duration = Duration::from_secs(120);

pub(crate) const EMPTY_RESPONSE_MSG: &str =
    "空の応答が返されました（思考ブロックのみ、または出力なし）";
const TRUNCATED_RESPONSE_MSG: &str = "応答が上限サイズ（128 KiB）に達したため切り上げました";
pub(crate) const INTERRUPTED_ON_RESTART_MSG: &str = "前回の応答は完了前に中断されました";
pub(crate) const STOPPED_RESPONSE_MSG: &str = "応答を停止しました";

pub(crate) const SYSTEM_PROMPT: &str = "あなたは歩荷くん（Vantage Point に常駐するローカルアシスタント）です。\
簡潔で丁寧な日本語で応答してください。設計の相談・手順の整理・メモの要約など、\
要点を分かりやすく構造化して答えてください。";

pub(crate) const QUICK_PROMPTS: &[&str] = &[
    "こんにちは！自己紹介をお願いします。",
    "今日の作業メモを 3 行で整理するコツを教えてください。",
    "Rust で小さな修正を安全に進めるチェックリストを作ってください。",
];

/// `<vp_state_dir>/bokka-chat/sessions.json` のパスを返す。
#[must_use]
pub(crate) fn sessions_path(state_dir: &Path) -> PathBuf {
    state_dir.join(SESSIONS_REL_PATH)
}

pub(crate) fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

const fn default_schema_version() -> u32 {
    SCHEMA_VERSION
}

/// チャットメッセージの話者。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum BokkaChatRole {
    User,
    Assistant,
}

/// 1 件のチャットメッセージ。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BokkaChatMessage {
    pub(crate) id: String,
    pub(crate) role: BokkaChatRole,
    pub(crate) content: String,
    pub(crate) created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) recall_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) recall_items: Vec<RecallItem>,
}

/// 1 つの会話セッション。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BokkaChatSession {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) created_at_ms: u64,
    pub(crate) updated_at_ms: u64,
    #[serde(default)]
    pub(crate) messages: Vec<BokkaChatMessage>,
}

/// 永続化ファイル（`sessions.json`）のスキーマ。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BokkaChatStoreFile {
    #[serde(default = "default_schema_version")]
    pub(crate) schema_version: u32,
    #[serde(default)]
    pub(crate) active_session_id: Option<String>,
    #[serde(default)]
    pub(crate) sessions: Vec<BokkaChatSession>,
}

impl Default for BokkaChatStoreFile {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            active_session_id: None,
            sessions: Vec::new(),
        }
    }
}

/// 最初のユーザー発話から短いセッションタイトルを作る（純粋）。
#[must_use]
pub(crate) fn generate_session_title(first_user_prompt: &str) -> String {
    let collapsed: String = first_user_prompt
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.is_empty() {
        return DEFAULT_SESSION_TITLE.to_string();
    }
    let mut chars = collapsed.chars();
    let head: String = chars.by_ref().take(MAX_SESSION_TITLE_CHARS).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// 経過ミリ秒を短く整形する。
#[must_use]
pub(crate) fn format_elapsed_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        let tenths = (ms + 50) / 100;
        format!("{}.{}s", tenths / 10, tenths % 10)
    } else {
        let secs = ms / 1_000;
        format!("{}m{}s", secs / 60, secs % 60)
    }
}

/// `<think>...</think>` ブロックを除去する（未閉じ `<think>`・分割 `<thi`・prefill 型 `</think>` のみにも対応）。
#[must_use]
pub(crate) fn strip_think_blocks(raw: &str) -> String {
    const OPEN: &str = "<think>";
    const CLOSE: &str = "</think>";

    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    let mut stripped_leading = false;

    while !rest.is_empty() {
        let open_pos = find_ascii_ci(rest, OPEN);
        let close_pos = find_ascii_ci(rest, CLOSE);

        match (open_pos, close_pos) {
            // prefill 型モデルなど、開始 `<think>` より前に `</think>` が来た場合はそこまでを思考として落とす
            (None, Some(cp)) => {
                if out.trim().is_empty() {
                    out.clear();
                    stripped_leading = true;
                }
                rest = &rest[cp + CLOSE.len()..];
            }
            (Some(op), Some(cp)) if cp < op => {
                if out.trim().is_empty() {
                    out.clear();
                    stripped_leading = true;
                }
                rest = &rest[cp + CLOSE.len()..];
            }
            (Some(op), _) => {
                out.push_str(&rest[..op]);
                let after_open = &rest[op + OPEN.len()..];
                if let Some(cp) = find_ascii_ci(after_open, CLOSE) {
                    if out.trim().is_empty() {
                        stripped_leading = true;
                    }
                    rest = &after_open[cp + CLOSE.len()..];
                } else {
                    // 未閉じ `<think>` — 閉じタグ到着まで以降を非表示にする
                    return trim_after_leading_think(out, stripped_leading);
                }
            }
            (None, None) => {
                // 末尾に `<thi` のような未完の開始タグが来ていたら表示を一時保留する
                if let Some(partial_start) = find_trailing_open_prefix(rest, OPEN) {
                    out.push_str(&rest[..partial_start]);
                } else {
                    out.push_str(rest);
                }
                break;
            }
        }
    }

    trim_after_leading_think(out, stripped_leading)
}

fn trim_after_leading_think(out: String, stripped_leading: bool) -> String {
    if stripped_leading {
        out.trim_start().to_string()
    } else {
        out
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

fn find_trailing_open_prefix(s: &str, open_lower: &str) -> Option<usize> {
    let lt = s.rfind('<')?;
    let tail = &s[lt..];
    if tail.len() >= open_lower.len() || tail.contains('>') {
        return None;
    }
    let matches = tail
        .bytes()
        .zip(open_lower.bytes())
        .all(|(a, b)| a.to_ascii_lowercase() == b);
    matches.then_some(lt)
}

fn truncate_utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

// ── SSE パーサ ──────────────────────────────────────────────────────────────────────────────

/// OpenAI 互換 SSE ストリームから抽出したイベント。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SseEvent {
    Delta(String),
    Error(String),
    Done,
}

/// バイト境界・UTF-8 マルチバイト境界・改行分割・1 行上限に耐える O(N) SSE パーサ。
#[derive(Debug, Default)]
pub(crate) struct SseParser {
    pending: Vec<u8>,
    dropping_long_line: bool,
    done: bool,
}

impl SseParser {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn push_bytes(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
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
                if let Some(ev) = self.parse_line(&line) {
                    let is_terminal = matches!(ev, SseEvent::Done | SseEvent::Error(_));
                    events.push(ev);
                    if is_terminal {
                        self.pending.clear();
                        break;
                    }
                }
            } else {
                // 改行なし残余チャンク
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
    pub(crate) fn finish(&mut self) -> Vec<SseEvent> {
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
        self.parse_line(&line).into_iter().collect()
    }

    fn parse_line(&mut self, line: &str) -> Option<SseEvent> {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(':') {
            return None;
        }
        let raw_payload = trimmed.strip_prefix("data:")?;
        let payload = raw_payload.strip_prefix(' ').unwrap_or(raw_payload).trim();
        if payload == "[DONE]" {
            self.done = true;
            return Some(SseEvent::Done);
        }
        let json: serde_json::Value = serde_json::from_str(payload).ok()?;
        if let Some(err_val) = json.get("error").filter(|v| !v.is_null()) {
            self.done = true;
            let msg = err_val
                .get("message")
                .and_then(|v| v.as_str())
                .or_else(|| err_val.as_str())
                .map(ToString::to_string)
                .unwrap_or_else(|| err_val.to_string());
            return Some(SseEvent::Error(truncate_error_body(&msg)));
        }
        let content = json
            .get("choices")?
            .get(0)?
            .get("delta")?
            .get("content")?
            .as_str()?;
        (!content.is_empty()).then(|| SseEvent::Delta(content.to_string()))
    }
}

// ── loopback ガード付きエンドポイント構築 ───────────────────────────────────────────────────

/// `base_url` が loopback であることを検証し、`{base_url}/v1/chat/completions` を返す。
pub(crate) fn build_chat_completions_url(base_url: &str) -> Result<String, String> {
    let url = validate_loopback_url(base_url)
        .ok_or_else(|| format!("推論先 {base_url} は loopback ではないため送信しません"))?;
    Ok(format!("{}/v1/chat/completions", normalized_base(&url)))
}

/// OpenAI 互換 chat completions リクエスト本体（`stream: true`、`max_tokens` 付き）。
///
/// - 失敗・停止・空の `Assistant` と対になる直前の `User` もまとめて除外し、
///   `[system, user, user]` の連続 `user` ロール汚染（Gemma 等での HTTP 400/500）を防ぐ。
/// - 末尾の最新 `User` を優先しつつ、過去往復を [`MAX_HISTORY_TURNS`] / [`MAX_HISTORY_CHARS`] に収める。
#[cfg(test)]
#[must_use]
pub(crate) fn build_chat_request_body(
    model: &str,
    history: &[BokkaChatMessage],
) -> serde_json::Value {
    build_chat_request_body_with_recall(model, history, None)
}

/// Recall コンテキストブロック（任意）を system prompt に組み込んでリクエスト本体を構築する。
#[must_use]
pub(crate) fn build_chat_request_body_with_recall(
    model: &str,
    history: &[BokkaChatMessage],
    recall_prompt_block: Option<&str>,
) -> serde_json::Value {
    let system_prompt = build_system_prompt_with_block(SYSTEM_PROMPT, recall_prompt_block);
    let turns = select_prompt_turns(
        history.iter().map(|m| PromptEntry {
            role: m.role,
            content: &m.content,
            failed: m.error.is_some(),
        }),
        MAX_HISTORY_CHARS,
    );
    build_chat_body(model, &system_prompt, &turns)
}

/// 履歴 1 件のうち、prompt に載せるか決めるのに要る部分。
#[derive(Debug, Clone, Copy)]
pub(crate) struct PromptEntry<'a> {
    pub(crate) role: BokkaChatRole,
    pub(crate) content: &'a str,
    pub(crate) failed: bool,
}

/// 履歴から prompt に載せる発言を選ぶ（完了した往復 + 末尾の未応答 user）。
#[must_use]
pub(crate) fn select_prompt_turns<'a>(
    history: impl IntoIterator<Item = PromptEntry<'a>>,
    max_chars: usize,
) -> Vec<(BokkaChatRole, &'a str)> {
    let history: Vec<PromptEntry<'a>> = history.into_iter().collect();
    // 1. 有効な (user, assistant) 完了ペアと、末尾の現在プロンプト (user) を抽出
    let mut pairs: Vec<(&'a str, &'a str)> = Vec::new();
    let mut current_user: Option<&'a str> = None;

    let mut i = 0;
    while i < history.len() {
        let content = history[i].content;
        match history[i].role {
            BokkaChatRole::User => {
                if let Some(next) = history.get(i + 1)
                    && next.role == BokkaChatRole::Assistant
                {
                    let valid_assistant = !next.failed && !next.content.trim().is_empty();
                    if !content.trim().is_empty() && valid_assistant {
                        pairs.push((content, next.content));
                    }
                    i += 2;
                } else {
                    if !content.trim().is_empty() {
                        // 連続する未応答 user があれば最新だけを残す
                        current_user = Some(content);
                    }
                    i += 1;
                }
            }
            BokkaChatRole::Assistant => {
                // 直前に user が無い孤立 assistant は送らない
                i += 1;
            }
        }
    }

    // 2. 末尾から MAX_HISTORY_TURNS / max_chars の範囲に過去ペアを絞る
    let mut used_chars = current_user.map_or(0, |u| u.chars().count());
    let mut kept_pairs: Vec<(&'a str, &'a str)> = Vec::new();
    for pair in pairs.into_iter().rev() {
        if kept_pairs.len() >= MAX_HISTORY_TURNS {
            break;
        }
        let pair_chars = pair.0.chars().count() + pair.1.chars().count();
        if used_chars.saturating_add(pair_chars) > max_chars {
            break;
        }
        used_chars = used_chars.saturating_add(pair_chars);
        kept_pairs.push(pair);
    }

    let mut turns = Vec::with_capacity(kept_pairs.len() * 2 + usize::from(current_user.is_some()));
    for (u, a) in kept_pairs.into_iter().rev() {
        turns.push((BokkaChatRole::User, u));
        turns.push((BokkaChatRole::Assistant, a));
    }
    if let Some(u) = current_user {
        turns.push((BokkaChatRole::User, u));
    }
    turns
}

/// 選んだ発言から OpenAI 互換リクエスト本体を組む。
#[must_use]
pub(crate) fn build_chat_body(
    model: &str,
    system_prompt: &str,
    turns: &[(BokkaChatRole, &str)],
) -> serde_json::Value {
    let mut messages = Vec::with_capacity(1 + turns.len());
    messages.push(serde_json::json!({ "role": "system", "content": system_prompt }));
    for (role, content) in turns {
        messages.push(serde_json::json!({ "role": role, "content": content }));
    }
    serde_json::json!({
        "model": model,
        "messages": messages,
        "stream": true,
        "max_tokens": DEFAULT_MAX_TOKENS,
    })
}

pub(crate) fn truncate_error_body(text: &str) -> String {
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

// ── 永続化 ──────────────────────────────────────────────────────────────────────────────────

fn normalize_loaded_file(file: &mut BokkaChatStoreFile) {
    file.schema_version = SCHEMA_VERSION;
    for session in &mut file.sessions {
        for msg in &mut session.messages {
            if msg.role == BokkaChatRole::Assistant
                && msg.content.trim().is_empty()
                && msg.error.is_none()
                && msg.elapsed_ms.is_none()
            {
                msg.error = Some(INTERRUPTED_ON_RESTART_MSG.to_string());
            }
        }
    }
    sort_sessions_desc(&mut file.sessions);
    if !file
        .active_session_id
        .as_deref()
        .is_some_and(|id| file.sessions.iter().any(|s| s.id == id))
    {
        file.active_session_id = file.sessions.first().map(|s| s.id.clone());
    }
}

/// `sessions.json` を読み込む。symlink / 非通常ファイル / サイズ超過 / 破損 JSON は
/// パニックせず空の初期状態へ安全に倒す。
#[must_use]
pub(crate) fn load_store_from(path: &Path) -> BokkaChatStoreFile {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(_) => return BokkaChatStoreFile::default(),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        tracing::warn!(
            path = %path.display(),
            "bokka-chat sessions.json が symlink または非通常ファイルのため読込を拒否します"
        );
        return BokkaChatStoreFile::default();
    }
    if meta.len() > MAX_SESSIONS_FILE_BYTES {
        tracing::warn!(
            path = %path.display(),
            bytes = meta.len(),
            "bokka-chat sessions.json が上限サイズを超えているため空状態で起動します"
        );
        return BokkaChatStoreFile::default();
    }
    let Ok(f) = std::fs::File::open(path) else {
        return BokkaChatStoreFile::default();
    };
    let mut bytes = Vec::new();
    if f.take(MAX_SESSIONS_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > MAX_SESSIONS_FILE_BYTES
    {
        tracing::warn!(
            path = %path.display(),
            "bokka-chat sessions.json の読込に失敗またはサイズ超過のため空状態で起動します"
        );
        return BokkaChatStoreFile::default();
    }
    let Ok(mut file) = serde_json::from_slice::<BokkaChatStoreFile>(&bytes) else {
        tracing::warn!(
            path = %path.display(),
            "bokka-chat sessions.json の解析に失敗したため空状態で起動します"
        );
        return BokkaChatStoreFile::default();
    };
    normalize_loaded_file(&mut file);
    file
}

/// `sessions.json` を symlink 拒否 + サイズ上限トリミング + atomic write で保存する。
pub(crate) fn save_store_to(path: &Path, file: &BokkaChatStoreFile) -> Result<(), String> {
    save_store_to_with_limit(path, file, MAX_SESSIONS_FILE_BYTES)
}

fn fit_store_within_limit(file: &BokkaChatStoreFile, max_bytes: u64) -> Result<Vec<u8>, String> {
    let bytes = serde_json::to_vec_pretty(file).map_err(|e| format!("JSON 生成失敗: {e}"))?;
    if bytes.len() as u64 <= max_bytes {
        return Ok(bytes);
    }

    let mut trimmed = file.clone();
    let active_id = trimmed.active_session_id.clone();

    // 1. 古い非アクティブセッションの recall_items を削る
    let mut non_active_indices: Vec<usize> = trimmed
        .sessions
        .iter()
        .enumerate()
        .filter(|(_, s)| active_id.as_deref() != Some(s.id.as_str()))
        .map(|(i, _)| i)
        .collect();
    non_active_indices.sort_by_key(|&i| trimmed.sessions[i].updated_at_ms);

    for idx in non_active_indices {
        let mut changed = false;
        for msg in &mut trimmed.sessions[idx].messages {
            if !msg.recall_items.is_empty() {
                msg.recall_items.clear();
                changed = true;
            }
        }
        if changed {
            let bytes =
                serde_json::to_vec_pretty(&trimmed).map_err(|e| format!("JSON 生成失敗: {e}"))?;
            if bytes.len() as u64 <= max_bytes {
                return Ok(bytes);
            }
        }
    }

    // 2. アクティブセッション内の古いメッセージの recall_items を削る
    if let Some(active_idx) = active_id
        .as_deref()
        .and_then(|id| trimmed.sessions.iter().position(|s| s.id == id))
    {
        let mut changed = false;
        for msg in &mut trimmed.sessions[active_idx].messages {
            if !msg.recall_items.is_empty() {
                msg.recall_items.clear();
                changed = true;
            }
        }
        if changed {
            let bytes =
                serde_json::to_vec_pretty(&trimmed).map_err(|e| format!("JSON 生成失敗: {e}"))?;
            if bytes.len() as u64 <= max_bytes {
                return Ok(bytes);
            }
        }
    }

    // 3. 古い非アクティブセッションから順に削る
    loop {
        let oldest_non_active = trimmed
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, s)| active_id.as_deref() != Some(s.id.as_str()))
            .min_by_key(|(_, s)| s.updated_at_ms)
            .map(|(i, _)| i);
        let Some(idx) = oldest_non_active else {
            break;
        };
        trimmed.sessions.remove(idx);
        let bytes =
            serde_json::to_vec_pretty(&trimmed).map_err(|e| format!("JSON 生成失敗: {e}"))?;
        if bytes.len() as u64 <= max_bytes {
            return Ok(bytes);
        }
    }

    let final_bytes =
        serde_json::to_vec_pretty(&trimmed).map_err(|e| format!("JSON 生成失敗: {e}"))?;
    if final_bytes.len() as u64 <= max_bytes {
        Ok(final_bytes)
    } else {
        Err(format!(
            "bokka-chat sessions.json が上限サイズ（{max_bytes} bytes）を超過しているため保存を中止しました（{} bytes）",
            final_bytes.len()
        ))
    }
}

fn save_store_to_with_limit(
    path: &Path,
    file: &BokkaChatStoreFile,
    max_bytes: u64,
) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && let Ok(meta) = std::fs::symlink_metadata(parent)
        && (meta.file_type().is_symlink() || !meta.is_dir())
    {
        return Err(format!(
            "保存先ディレクトリ {} が symlink または通常ディレクトリではありません",
            parent.display()
        ));
    }
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && (meta.file_type().is_symlink() || !meta.is_file())
    {
        return Err(format!(
            "保存先 {} が symlink または通常ファイルではありません",
            path.display()
        ));
    }
    let bytes = fit_store_within_limit(file, max_bytes)?;
    vp_bokka::store::atomic_write_bytes(path, &bytes).map_err(|e| e.to_string())
}

fn sort_sessions_desc(sessions: &mut [BokkaChatSession]) {
    sessions.sort_by_key(|s| std::cmp::Reverse(s.updated_at_ms));
}

// ── 純粋セッション・ストリーミング状態機械 ──────────────────────────────────────────────────

/// 進行中のストリーミング応答（世代番号とセッション ID で隔離）。
#[derive(Debug, Clone)]
pub(crate) struct ActiveGeneration {
    pub(crate) generation: u64,
    pub(crate) session_id: String,
    pub(crate) assistant_msg_id: String,
    pub(crate) raw_content: String,
    pub(crate) truncated: bool,
    pub(crate) model: Option<String>,
    pub(crate) started_at_ms: u64,
    pub(crate) cancel: Arc<AtomicBool>,
}

/// GPUI 非依存の `Bokka Chat` 状態本体（ユニットテスト対象）。
#[derive(Debug, Default)]
pub(crate) struct BokkaChatStore {
    pub(crate) file: BokkaChatStoreFile,
    pub(crate) active_generation: Option<ActiveGeneration>,
    next_gen: u64,
    next_seq: u64,
}

pub(crate) const CHAT_UNLOADED_MODEL_HINT: &str =
    "対象モデルを読み込むか、ヘッダーの「×」で指定を解除してください。";
pub(crate) const LAB_UNLOADED_MODEL_HINT: &str =
    "対象モデルを LM Studio 等にロードするか、上の比較対象チップから外してください。";

/// 推論モデル名を解決する（単一正本: `vp_bokka::resident::resolve_chat_model_id`、
/// 未ロード時の案内文を呼び出し元ごとに切り替え可能）。
pub(crate) fn resolve_chat_model_with_hint(
    available_models: &[String],
    preferred_override: Option<&str>,
    unloaded_hint: &str,
) -> Result<String, String> {
    let chat_models: Vec<&String> = available_models
        .iter()
        .filter(|m| chat_model_rank(m).is_some())
        .collect();

    let trimmed_override = preferred_override.map(str::trim).filter(|s| !s.is_empty());
    if let Some(ov) = trimmed_override {
        if vp_bokka::resident::is_translation_model_id(ov) {
            return Err(format!(
                "指定モデル「{ov}」は翻訳専用モデルのため汎用チャットには使用できません。{unloaded_hint}"
            ));
        }
        if let Some(matched) = vp_bokka::resident::resolve_chat_model_id(available_models, ov) {
            return Ok(matched);
        }
        let loaded = if chat_models.is_empty() {
            "なし".to_string()
        } else {
            chat_models
                .iter()
                .map(|m| m.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        return Err(format!(
            "指定モデル「{ov}」は推論サーバー上にロードされていません（ロード中のチャットモデル: {loaded}）。{unloaded_hint}"
        ));
    }

    let owned: Vec<String> = chat_models.into_iter().cloned().collect();
    select_chat_model(&owned).ok_or_else(|| {
        "利用可能なチャットモデルが見つかりません。Bokka Base でモデル状態を確認してください。"
            .to_string()
    })
}

/// Bokka Chat 用の推論モデル解決（ヘッダーの「×」解除案内付き）。
#[cfg(test)]
pub(crate) fn resolve_chat_model(
    available_models: &[String],
    preferred_override: Option<&str>,
) -> Result<String, String> {
    resolve_chat_model_with_hint(
        available_models,
        preferred_override,
        CHAT_UNLOADED_MODEL_HINT,
    )
}

/// `begin_turn` が返したストリーミング実行に必要なスナップショット。
#[derive(Debug, Clone)]
pub(crate) struct TurnTicket {
    pub(crate) generation: u64,
    pub(crate) session_id: String,
    pub(crate) history: Vec<BokkaChatMessage>,
    pub(crate) preferred_model: Option<String>,
    pub(crate) recall_prompt_block: Option<String>,
    pub(crate) cancel: Arc<AtomicBool>,
}

impl BokkaChatStore {
    #[must_use]
    pub(crate) fn from_file(mut file: BokkaChatStoreFile) -> Self {
        normalize_loaded_file(&mut file);
        let mut max_seq = 0u64;
        let scan_seq = |id: &str, max_seq: &mut u64| {
            if let Some(tail) = id.rsplit('-').next()
                && let Ok(n) = tail.parse::<u64>()
            {
                *max_seq = (*max_seq).max(n);
            }
        };
        for s in &file.sessions {
            scan_seq(&s.id, &mut max_seq);
            for m in &s.messages {
                scan_seq(&m.id, &mut max_seq);
            }
        }
        Self {
            file,
            active_generation: None,
            next_gen: 1,
            next_seq: max_seq.saturating_add(1),
        }
    }

    fn id_exists(&self, candidate: &str) -> bool {
        self.file
            .sessions
            .iter()
            .any(|s| s.id == candidate || s.messages.iter().any(|m| m.id == candidate))
    }

    fn alloc_id(&mut self, prefix: &str, now_ms: u64) -> String {
        loop {
            let seq = self.next_seq;
            self.next_seq = self.next_seq.wrapping_add(1);
            let candidate = format!("{prefix}-{now_ms}-{seq}");
            if !self.id_exists(&candidate) {
                return candidate;
            }
        }
    }

    #[must_use]
    pub(crate) fn is_generating(&self) -> bool {
        self.active_generation.is_some()
    }

    #[must_use]
    pub(crate) fn is_generating_session(&self, session_id: &str) -> bool {
        self.active_generation
            .as_ref()
            .is_some_and(|g| g.session_id == session_id)
    }

    #[must_use]
    pub(crate) fn is_generating_message(&self, session_id: &str, msg_id: &str) -> bool {
        self.active_generation
            .as_ref()
            .is_some_and(|g| g.session_id == session_id && g.assistant_msg_id == msg_id)
    }

    #[must_use]
    pub(crate) fn active_session(&self) -> Option<&BokkaChatSession> {
        let id = self.file.active_session_id.as_deref()?;
        self.file.sessions.iter().find(|s| s.id == id)
    }

    pub(crate) fn sessions(&self) -> &[BokkaChatSession] {
        &self.file.sessions
    }

    /// 新しい会話セッションを作成し、選択状態にして先頭へ並べる。
    pub(crate) fn create_session(&mut self, now_ms: u64) -> String {
        let id = self.alloc_id("s", now_ms);
        self.file.sessions.push(BokkaChatSession {
            id: id.clone(),
            title: DEFAULT_SESSION_TITLE.to_string(),
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            messages: Vec::new(),
        });
        sort_sessions_desc(&mut self.file.sessions);
        self.file.active_session_id = Some(id.clone());
        id
    }

    /// Lab 比較ラボの 1 ターン（プロンプト＋応答）を新規セッションへ引き継いで作成する。
    pub(crate) fn create_session_from_lab_turn(
        &mut self,
        prompt: &str,
        response: &str,
        model: Option<String>,
        elapsed_ms: Option<u64>,
        now_ms: u64,
    ) -> Option<String> {
        let trimmed_prompt = prompt.trim();
        if trimmed_prompt.is_empty() || response.trim().is_empty() {
            return None;
        }
        let session_id = self.create_session(now_ms);
        let user_msg_id = self.alloc_id("m", now_ms);
        let assistant_msg_id = self.alloc_id("m", now_ms);
        let cleaned_model = model
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let session = self.file.sessions.iter_mut().find(|s| s.id == session_id)?;
        session.title = generate_session_title(trimmed_prompt);
        session.messages.push(BokkaChatMessage {
            id: user_msg_id,
            role: BokkaChatRole::User,
            content: trimmed_prompt.to_string(),
            created_at_ms: now_ms,
            model: None,
            elapsed_ms: None,
            error: None,
            recall_summary: None,
            recall_items: Vec::new(),
        });
        session.messages.push(BokkaChatMessage {
            id: assistant_msg_id,
            role: BokkaChatRole::Assistant,
            content: response.to_string(),
            created_at_ms: now_ms,
            model: cleaned_model,
            elapsed_ms,
            error: None,
            recall_summary: None,
            recall_items: Vec::new(),
        });
        session.updated_at_ms = now_ms;
        sort_sessions_desc(&mut self.file.sessions);
        self.file.active_session_id = Some(session_id.clone());
        Some(session_id)
    }

    /// 既存セッションへ切り替える（ストリーミング中の他セッション状態は保持される）。
    pub(crate) fn select_session(&mut self, session_id: &str) -> bool {
        if self.file.sessions.iter().any(|s| s.id == session_id) {
            self.file.active_session_id = Some(session_id.to_string());
            true
        } else {
            false
        }
    }

    /// セッションを削除する。ストリーミング対象だった場合は安全に中断し、`true` を返す第 2 要素で通知する。
    pub(crate) fn delete_session(&mut self, session_id: &str) -> (bool, bool) {
        let Some(pos) = self.file.sessions.iter().position(|s| s.id == session_id) else {
            return (false, false);
        };
        let mut cancelled_stream = false;
        if self
            .active_generation
            .as_ref()
            .is_some_and(|g| g.session_id == session_id)
            && let Some(active) = self.active_generation.take()
        {
            active.cancel.store(true, Ordering::Release);
            cancelled_stream = true;
        }
        self.file.sessions.remove(pos);
        if self.file.active_session_id.as_deref() == Some(session_id) {
            self.file.active_session_id = self.file.sessions.first().map(|s| s.id.clone());
        }
        (true, cancelled_stream)
    }

    /// ユーザー発話を追加して新しいアシスタント応答ターンを開始する。
    /// 既存の進行中ターンがあれば先にキャンセルして世代番号を進める。
    #[cfg(test)]
    pub(crate) fn begin_turn(&mut self, prompt: &str, now_ms: u64) -> Option<TurnTicket> {
        self.begin_turn_with_model(prompt, None, now_ms)
    }

    #[cfg(test)]
    pub(crate) fn begin_turn_with_model(
        &mut self,
        prompt: &str,
        preferred_model: Option<String>,
        now_ms: u64,
    ) -> Option<TurnTicket> {
        self.begin_turn_with_model_and_recall(prompt, preferred_model, None, now_ms)
    }

    pub(crate) fn begin_turn_with_model_and_recall(
        &mut self,
        prompt: &str,
        preferred_model: Option<String>,
        recall: Option<RecallSnapshot>,
        now_ms: u64,
    ) -> Option<TurnTicket> {
        let trimmed = prompt.trim();
        if trimmed.is_empty() {
            return None;
        }
        let _ = self.cancel_active_generation(now_ms);
        let preferred_model = preferred_model
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let (recall_summary, recall_items, recall_prompt_block) = match recall {
            Some(snap) => (
                Some(snap.summary).filter(|s| !s.trim().is_empty()),
                snap.items,
                Some(snap.prompt_block).filter(|s| !s.trim().is_empty()),
            ),
            None => (None, Vec::new(), None),
        };

        let session_id = match self.file.active_session_id.clone() {
            Some(id) if self.file.sessions.iter().any(|s| s.id == id) => id,
            _ => self.create_session(now_ms),
        };
        let user_msg_id = self.alloc_id("m", now_ms);
        let assistant_msg_id = self.alloc_id("m", now_ms);

        let history = {
            let session = self.file.sessions.iter_mut().find(|s| s.id == session_id)?;
            let has_user_msg = session
                .messages
                .iter()
                .any(|m| m.role == BokkaChatRole::User);
            if !has_user_msg {
                session.title = generate_session_title(trimmed);
            }
            session.messages.push(BokkaChatMessage {
                id: user_msg_id,
                role: BokkaChatRole::User,
                content: trimmed.to_string(),
                created_at_ms: now_ms,
                model: None,
                elapsed_ms: None,
                error: None,
                recall_summary: None,
                recall_items: Vec::new(),
            });
            let history = session.messages.clone();
            session.messages.push(BokkaChatMessage {
                id: assistant_msg_id.clone(),
                role: BokkaChatRole::Assistant,
                content: String::new(),
                created_at_ms: now_ms,
                model: None,
                elapsed_ms: None,
                error: None,
                recall_summary,
                recall_items,
            });
            session.updated_at_ms = now_ms;
            history
        };
        sort_sessions_desc(&mut self.file.sessions);

        let generation = self.next_gen;
        self.next_gen = self.next_gen.wrapping_add(1);
        let cancel = Arc::new(AtomicBool::new(false));
        self.active_generation = Some(ActiveGeneration {
            generation,
            session_id: session_id.clone(),
            assistant_msg_id,
            raw_content: String::new(),
            truncated: false,
            model: preferred_model.clone(),
            started_at_ms: now_ms,
            cancel: Arc::clone(&cancel),
        });

        Some(TurnTicket {
            generation,
            session_id,
            history,
            preferred_model,
            recall_prompt_block,
            cancel,
        })
    }

    /// 解決されたモデル名を進行中ターンのメタデータに記録する。
    pub(crate) fn set_generation_model(
        &mut self,
        generation: u64,
        session_id: &str,
        model: String,
    ) -> bool {
        let Some(active) = self.active_generation.as_mut() else {
            return false;
        };
        if active.generation != generation || active.session_id != session_id {
            return false;
        }
        active.model = Some(model.clone());
        if let Some(msg) = self
            .file
            .sessions
            .iter_mut()
            .find(|s| s.id == session_id)
            .and_then(|s| {
                s.messages
                    .iter_mut()
                    .find(|m| m.id == active.assistant_msg_id)
            })
        {
            msg.model = Some(model);
        }
        true
    }

    /// ストリーミング差分を世代・セッション・キャンセル・上限サイズ確認付きで反映する。
    pub(crate) fn apply_stream_delta(
        &mut self,
        generation: u64,
        session_id: &str,
        chunk: &str,
    ) -> bool {
        let (msg_id, visible) = {
            let Some(active) = self.active_generation.as_mut() else {
                return false;
            };
            if active.generation != generation
                || active.session_id != session_id
                || active.cancel.load(Ordering::Acquire)
                || active.truncated
            {
                return false;
            }
            let remaining = MAX_RESPONSE_BYTES.saturating_sub(active.raw_content.len());
            if remaining == 0 {
                active.truncated = true;
                return false;
            }
            if chunk.len() > remaining {
                let prefix = truncate_utf8_prefix(chunk, remaining);
                active.raw_content.push_str(prefix);
                active.truncated = true;
            } else {
                active.raw_content.push_str(chunk);
            }
            (
                active.assistant_msg_id.clone(),
                strip_think_blocks(&active.raw_content),
            )
        };

        let Some(msg) = self
            .file
            .sessions
            .iter_mut()
            .find(|s| s.id == session_id)
            .and_then(|s| s.messages.iter_mut().find(|m| m.id == msg_id))
        else {
            return false;
        };
        msg.content = visible;
        true
    }

    /// 進行中ターンを完了（またはエラー確定）させる。世代違い・削除済みは無視する。
    pub(crate) fn finish_generation(
        &mut self,
        generation: u64,
        session_id: &str,
        model: Option<String>,
        elapsed_ms: u64,
        error: Option<String>,
        now_ms: u64,
    ) -> bool {
        let matches = self
            .active_generation
            .as_ref()
            .is_some_and(|g| g.generation == generation && g.session_id == session_id);
        if !matches {
            return false;
        }
        let active = self.active_generation.take().unwrap();
        let final_content = strip_think_blocks(&active.raw_content);
        let final_model = model.or(active.model);
        let final_error = error.or_else(|| {
            if active.truncated {
                Some(TRUNCATED_RESPONSE_MSG.to_string())
            } else if final_content.trim().is_empty() {
                Some(EMPTY_RESPONSE_MSG.to_string())
            } else {
                None
            }
        });

        if let Some(session) = self.file.sessions.iter_mut().find(|s| s.id == session_id) {
            if let Some(msg) = session
                .messages
                .iter_mut()
                .find(|m| m.id == active.assistant_msg_id)
            {
                msg.content = final_content;
                msg.model = final_model;
                msg.elapsed_ms = Some(elapsed_ms);
                msg.error = final_error;
            }
            session.updated_at_ms = now_ms;
        }
        sort_sessions_desc(&mut self.file.sessions);
        true
    }

    /// 進行中の応答をキャンセルし、受信済み本文と経過時間を確定させる。
    pub(crate) fn cancel_active_generation(&mut self, now_ms: u64) -> Option<String> {
        let active = self.active_generation.take()?;
        active.cancel.store(true, Ordering::Release);
        let elapsed_ms = now_ms.saturating_sub(active.started_at_ms);
        let final_content = strip_think_blocks(&active.raw_content);
        if let Some(session) = self
            .file
            .sessions
            .iter_mut()
            .find(|s| s.id == active.session_id)
        {
            if let Some(msg) = session
                .messages
                .iter_mut()
                .find(|m| m.id == active.assistant_msg_id)
            {
                msg.content = final_content;
                msg.model = active.model;
                msg.elapsed_ms = Some(elapsed_ms);
                msg.error = Some(STOPPED_RESPONSE_MSG.to_string());
            }
            session.updated_at_ms = now_ms;
        }
        sort_sessions_desc(&mut self.file.sessions);
        Some(active.session_id)
    }
}

// ── バックグラウンド SSE ストリーミング実行 ─────────────────────────────────────────────────

/// ローカル推論の進行通知。
pub(crate) enum StreamEvent {
    Model(String),
    Delta(String),
    Finished {
        model: Option<String>,
        elapsed_ms: u64,
        error: Option<String>,
    },
}

async fn run_chat_stream(ticket: TurnTicket, tx: async_channel::Sender<StreamEvent>) {
    let started = Instant::now();
    let elapsed_ms = || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    let result = stream_inner(&ticket, &tx).await;
    if ticket.cancel.load(Ordering::Acquire) {
        return;
    }
    match result {
        Ok(model) => {
            let _ = tx
                .send(StreamEvent::Finished {
                    model: Some(model),
                    elapsed_ms: elapsed_ms(),
                    error: None,
                })
                .await;
        }
        Err((model, err)) => {
            let _ = tx
                .send(StreamEvent::Finished {
                    model,
                    elapsed_ms: elapsed_ms(),
                    error: Some(err),
                })
                .await;
        }
    }
}

async fn stream_inner(
    ticket: &TurnTicket,
    tx: &async_channel::Sender<StreamEvent>,
) -> Result<String, (Option<String>, String)> {
    stream_local_chat(
        &ticket.cancel,
        ticket.preferred_model.as_deref(),
        CHAT_UNLOADED_MODEL_HINT,
        |model| {
            build_chat_request_body_with_recall(
                model,
                &ticket.history,
                ticket.recall_prompt_block.as_deref(),
            )
        },
        tx,
    )
    .await
}

/// ローカル常駐推論（loopback 限定）に 1 ターン答えさせ、差分を `tx` へ流す。
/// 戻り値は使ったモデル名（失敗時は `(分かっていればモデル名, 理由)`）。
pub(crate) async fn stream_local_chat(
    cancel: &AtomicBool,
    preferred_model: Option<&str>,
    unloaded_hint: &str,
    build_body: impl FnOnce(&str) -> serde_json::Value,
    tx: &async_channel::Sender<StreamEvent>,
) -> Result<String, (Option<String>, String)> {
    let override_url = std::env::var(ENV_INFER_URL).ok();
    let in_process = current_endpoint();
    let mut status = read_status(&vp_paths::vp_state_dir());
    if let Some(ref mut s) = status {
        normalize_status_liveness(s);
    }
    let base_url = resolve_infer_base_url(
        override_url.as_deref(),
        in_process.as_deref(),
        status.as_ref(),
    );

    // loopback ガード（非 loopback へは /v1/models も /v1/chat/completions も送らない）
    let completions_url = build_chat_completions_url(&base_url).map_err(|e| (None, e))?;
    let validated_base = normalized_base(&validate_loopback_url(&base_url).ok_or_else(|| {
        (
            None,
            format!("推論先 {base_url} は loopback ではないため送信しません"),
        )
    })?);

    let probe = probe_models(&validated_base, PROBE_TIMEOUT).await;
    if cancel.load(Ordering::Acquire) {
        return Err((None, STOPPED_RESPONSE_MSG.to_string()));
    }
    if !probe.ok {
        let reason = probe.error.unwrap_or_else(|| "応答なし".to_string());
        return Err((
            None,
            format!(
                "ローカル推論サーバー ({validated_base}) に接続できません（{reason}）。Bokka Base の常駐状態を確認してください。"
            ),
        ));
    }
    let model = resolve_chat_model_with_hint(&probe.models, preferred_model, unloaded_hint)
        .map_err(|err| (None, err))?;
    if tx.send(StreamEvent::Model(model.clone())).await.is_err() {
        return Ok(model);
    }

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
        .map_err(|e| {
            (
                Some(model.clone()),
                format!("HTTP クライアント初期化失敗: {e}"),
            )
        })?;

    touch();
    let body = build_body(&model);
    let send_res = tokio::time::timeout(
        HEADER_TIMEOUT,
        client.post(&completions_url).json(&body).send(),
    )
    .await
    .map_err(|_| {
        (
            Some(model.clone()),
            "ローカル推論サーバーからの応答ヘッダ待機がタイムアウトしました".to_string(),
        )
    })?;
    let mut resp = send_res.map_err(|e| {
        (
            Some(model.clone()),
            format!("ローカル推論リクエストに失敗しました: {e}"),
        )
    })?;

    if !resp.status().is_success() {
        let code = resp.status();
        let text = read_error_body_capped(resp, MAX_ERROR_BODY_BYTES).await;
        let detail = truncate_error_body(&text);
        let msg = if detail.is_empty() {
            format!("推論サーバーがエラーを返しました (HTTP {code})")
        } else {
            format!("推論サーバーがエラーを返しました (HTTP {code}): {detail}")
        };
        return Err((Some(model), msg));
    }

    let mut parser = SseParser::new();
    let mut raw_bytes = 0usize;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err((Some(model), STOPPED_RESPONSE_MSG.to_string()));
        }
        let next = tokio::time::timeout(CHUNK_TIMEOUT, resp.chunk()).await;
        match next {
            Ok(Ok(Some(bytes))) => {
                if cancel.load(Ordering::Acquire) {
                    return Err((Some(model), STOPPED_RESPONSE_MSG.to_string()));
                }
                for ev in parser.push_bytes(&bytes) {
                    match ev {
                        SseEvent::Delta(delta) => {
                            raw_bytes = raw_bytes.saturating_add(delta.len());
                            if tx.send(StreamEvent::Delta(delta)).await.is_err() {
                                return Ok(model);
                            }
                            if raw_bytes >= MAX_RESPONSE_BYTES {
                                return Err((Some(model), TRUNCATED_RESPONSE_MSG.to_string()));
                            }
                        }
                        SseEvent::Error(err) => {
                            return Err((Some(model), format!("推論サーバーエラー: {err}")));
                        }
                        SseEvent::Done => return Ok(model),
                    }
                }
            }
            Ok(Ok(None)) => {
                for ev in parser.finish() {
                    match ev {
                        SseEvent::Delta(delta) => {
                            if tx.send(StreamEvent::Delta(delta)).await.is_err() {
                                return Ok(model);
                            }
                        }
                        SseEvent::Error(err) => {
                            return Err((Some(model), format!("推論サーバーエラー: {err}")));
                        }
                        SseEvent::Done => {}
                    }
                }
                return Ok(model);
            }
            Ok(Err(e)) => {
                return Err((
                    Some(model),
                    format!("ストリーミング受信が中断しました: {e}"),
                ));
            }
            Err(_) => {
                return Err((
                    Some(model),
                    "ローカル推論サーバーからの応答がタイムアウトしました".to_string(),
                ));
            }
        }
    }
}

// ── GPUI 状態ラッパ & 操作 ──────────────────────────────────────────────────────────────────

pub(crate) struct BokkaChatState {
    pub(crate) store: BokkaChatStore,
    pub(crate) input: Entity<CreoTextarea>,
    pub(crate) scroll: ScrollHandle,
    pub(crate) preferred_model_override: Option<String>,
    pub(crate) recall_enabled: bool,
    pub(crate) expanded_recall_msgs: BTreeSet<(String, String)>,
    persist_path: PathBuf,
    persist_rev: u64,
    persist_lock: Arc<Mutex<u64>>,
    active_stream_abort: Option<tokio::task::AbortHandle>,
    scroll_pending: bool,
}

impl Drop for BokkaChatState {
    fn drop(&mut self) {
        self.abort_active_stream();
    }
}

impl BokkaChatState {
    pub(crate) fn new(cx: &mut Context<VpShell>) -> Self {
        let persist_path = sessions_path(&vp_paths::vp_state_dir());
        let file = load_store_from(&persist_path);
        let store = BokkaChatStore::from_file(file);

        let weak = cx.weak_entity();
        let input = cx.new(|cx| {
            CreoTextarea::new(
                "歩荷くんにメッセージを送る（Enter 送信 / Shift+Enter 改行）…",
                cx,
            )
            .with_submit_mode(TextareaSubmitMode::EnterSubmits)
            .with_rows(2, Some(6))
            .on_submit(move |text, window, cx| {
                let prompt = text.to_string();
                let weak = weak.clone();
                // `CreoTextarea::emit_submit` の排他借用が抜けた後にクリア・送信する。
                window.defer(cx, move |window, cx| {
                    let _ = weak.update(cx, |shell, cx| {
                        if shell.bokka_chat.input.read(cx).is_composing() {
                            return;
                        }
                        if shell.bokka_chat.is_generating() {
                            return;
                        }
                        if prompt.trim().is_empty() {
                            return;
                        }
                        shell.bokka_chat.input.update(cx, |ta, cx| {
                            ta.set_text("", window, cx);
                        });
                        shell.send_bokka_chat_message(prompt, cx);
                    });
                });
            })
        });

        let mut last_gate = (true, false);
        cx.observe(&input, move |_, ta, cx| {
            let view = ta.read(cx);
            let next_gate = (view.text().trim().is_empty(), view.is_composing());
            if next_gate != last_gate {
                last_gate = next_gate;
                cx.notify();
            }
        })
        .detach();

        Self {
            store,
            input,
            scroll: ScrollHandle::new(),
            preferred_model_override: None,
            recall_enabled: true,
            expanded_recall_msgs: BTreeSet::new(),
            persist_path,
            persist_rev: 0,
            persist_lock: Arc::new(Mutex::new(0)),
            active_stream_abort: None,
            scroll_pending: false,
        }
    }

    pub(crate) fn set_preferred_model_override(&mut self, model: Option<String>) {
        self.preferred_model_override = model
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
    }

    #[must_use]
    pub(crate) fn preferred_model_override(&self) -> Option<&str> {
        self.preferred_model_override.as_deref()
    }

    pub(crate) fn abort_active_stream(&mut self) {
        if let Some(handle) = self.active_stream_abort.take() {
            handle.abort();
        }
    }

    #[must_use]
    pub(crate) fn is_generating(&self) -> bool {
        self.store.is_generating()
    }
}

impl VpShell {
    fn persist_bokka_chat(&mut self) {
        self.bokka_chat.persist_rev = self.bokka_chat.persist_rev.wrapping_add(1);
        let rev = self.bokka_chat.persist_rev;
        let path = self.bokka_chat.persist_path.clone();
        let snapshot = self.bokka_chat.store.file.clone();
        let lock = Arc::clone(&self.bokka_chat.persist_lock);
        self.runtime.rt_handle.spawn_blocking(move || {
            let mut last_written = lock.lock().unwrap_or_else(|e| e.into_inner());
            if rev <= *last_written {
                return;
            }
            match save_store_to(&path, &snapshot) {
                Ok(()) => *last_written = rev,
                Err(e) => {
                    tracing::warn!(path = %path.display(), error = %e, "bokka-chat 永続化に失敗");
                }
            }
        });
    }

    pub(crate) fn new_bokka_chat_session(&mut self, cx: &mut Context<Self>) {
        let _ = self.bokka_chat.store.create_session(now_epoch_ms());
        self.bokka_chat.scroll_pending = true;
        self.persist_bokka_chat();
        cx.notify();
    }

    /// Lab の比較結果を新規セッションへ引き継ぎ、対象モデルを優先指定して `Bokka Chat` へ遷移する。
    pub(crate) fn start_session_from_lab_turn(
        &mut self,
        prompt: String,
        response: String,
        model: String,
        elapsed_ms: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        if prompt.trim().is_empty() || response.trim().is_empty() {
            return;
        }
        let cleaned_model = Some(model.trim().to_string()).filter(|s| !s.is_empty());
        if self.bokka_chat.is_generating() {
            self.cancel_bokka_chat(cx);
        }
        let Some(_sid) = self.bokka_chat.store.create_session_from_lab_turn(
            &prompt,
            &response,
            cleaned_model.clone(),
            elapsed_ms,
            now_epoch_ms(),
        ) else {
            return;
        };
        self.bokka_chat.set_preferred_model_override(cleaned_model);
        self.bokka_chat.scroll_pending = true;
        self.persist_bokka_chat();
        self.select_world_target(WorldSelection::BokkaChat, cx);
    }

    pub(crate) fn select_bokka_chat_session(&mut self, session_id: &str, cx: &mut Context<Self>) {
        if self.bokka_chat.store.select_session(session_id) {
            self.bokka_chat.scroll_pending = true;
            self.persist_bokka_chat();
            cx.notify();
        }
    }

    pub(crate) fn delete_bokka_chat_session(&mut self, session_id: &str, cx: &mut Context<Self>) {
        self.bokka_chat
            .expanded_recall_msgs
            .retain(|(sid, _)| sid != session_id);
        let (deleted, cancelled_stream) = self.bokka_chat.store.delete_session(session_id);
        if deleted {
            if cancelled_stream {
                self.bokka_chat.abort_active_stream();
            }
            self.persist_bokka_chat();
            cx.notify();
        }
    }

    pub(crate) fn cancel_bokka_chat(&mut self, cx: &mut Context<Self>) {
        if self
            .bokka_chat
            .store
            .cancel_active_generation(now_epoch_ms())
            .is_some()
        {
            self.bokka_chat.abort_active_stream();
            self.persist_bokka_chat();
            cx.notify();
        }
    }

    pub(crate) fn send_bokka_chat_message(&mut self, prompt: String, cx: &mut Context<Self>) {
        if prompt.trim().is_empty() {
            return;
        }
        if self.bokka_chat.is_generating() {
            return;
        }
        let preferred_model = self.bokka_chat.preferred_model_override.clone();
        let recall = if self.bokka_chat.recall_enabled {
            let overview = ensure_bokka_overview_fresh(self, cx);
            Some(capture_recall_snapshot(
                self,
                &overview,
                preferred_model.as_deref(),
            ))
        } else {
            None
        };
        let Some(ticket) = self.bokka_chat.store.begin_turn_with_model_and_recall(
            &prompt,
            preferred_model,
            recall,
            now_epoch_ms(),
        ) else {
            return;
        };
        self.bokka_chat.abort_active_stream();
        self.bokka_chat.scroll_pending = true;
        self.persist_bokka_chat();
        cx.notify();

        let (tx, rx) = async_channel::unbounded::<StreamEvent>();
        let generation = ticket.generation;
        let session_id = ticket.session_id.clone();

        let join = self.runtime.rt_handle.spawn(run_chat_stream(ticket, tx));
        self.bokka_chat.active_stream_abort = Some(join.abort_handle());

        cx.spawn(async move |this, cx| {
            while let Ok(ev) = rx.recv().await {
                let keep_going = this
                    .update(cx, |shell, cx| match ev {
                        StreamEvent::Model(model) => {
                            if shell.bokka_chat.store.set_generation_model(
                                generation,
                                &session_id,
                                model,
                            ) {
                                cx.notify();
                            }
                            true
                        }
                        StreamEvent::Delta(chunk) => {
                            if shell.bokka_chat.store.apply_stream_delta(
                                generation,
                                &session_id,
                                &chunk,
                            ) {
                                if shell.bokka_chat.store.file.active_session_id.as_deref()
                                    == Some(session_id.as_str())
                                {
                                    shell.bokka_chat.scroll_pending = true;
                                }
                                cx.notify();
                            }
                            true
                        }
                        StreamEvent::Finished {
                            model,
                            elapsed_ms,
                            error,
                        } => {
                            if shell.bokka_chat.store.finish_generation(
                                generation,
                                &session_id,
                                model,
                                elapsed_ms,
                                error,
                                now_epoch_ms(),
                            ) {
                                shell.bokka_chat.active_stream_abort = None;
                                shell.persist_bokka_chat();
                                cx.notify();
                            }
                            false
                        }
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }
}

// ── 描画 ────────────────────────────────────────────────────────────────────────────────────

pub(crate) fn render_bokka_chat_page(
    shell: &mut VpShell,
    _window: &mut Window,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let overview = ensure_bokka_overview_fresh(shell, cx);
    ensure_title_outcomes(shell, cx);

    let generating = shell.bokka_chat.is_generating();
    let active_session_id = shell
        .bokka_chat
        .store
        .file
        .active_session_id
        .as_deref()
        .map(ToString::to_string);
    let generating_in_other_session = generating
        && active_session_id
            .as_deref()
            .is_some_and(|id| !shell.bokka_chat.store.is_generating_session(id));

    let resident = overview.resident.as_ref();
    let resident_dot = bokka_resident_presence(resident);
    let resident_ready = resident.is_some_and(|s| s.state == ResidentState::Ready);
    let resident_summary = bokka_resident_summary(resident);
    let preferred_override = shell
        .bokka_chat
        .preferred_model_override()
        .map(ToString::to_string);
    let active_model_label = preferred_override.clone().or_else(|| {
        resident
            .and_then(|s| s.chat_model.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or_else(|| {
                shell
                    .bokka_chat
                    .store
                    .active_generation
                    .as_ref()
                    .and_then(|g| g.model.clone())
            })
    });

    let (mood, pose, speech) = bokka_avatar_state(shell, &overview, cx);
    let (avatar, _bubble) =
        render_bokka_avatar_with_bubble("bokka-chat-header-avatar", shell, &overview, &theme, cx);

    // パンくず
    let breadcrumb = div()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
        .child(
            div()
                .id("bokka-chat-breadcrumb-base")
                .cursor_pointer()
                .flex()
                .items_center()
                .gap(logical_px(3.0))
                .text_color(to_rgba(theme.text_secondary))
                .hover(move |s| s.text_color(to_rgba(theme.text_primary)))
                .on_click(cx.listener(|shell, _ev, _win, cx| {
                    shell.select_world_target(WorldSelection::BokkaBase, cx);
                }))
                .child(
                    CreoIcon::new(CreoIconName::ArrowLeft)
                        .size(CreoIconSize::Xs)
                        .color(to_hsla(theme.text_secondary)),
                )
                .child(BOKKA_NODE_LABEL),
        )
        .child(
            CreoIcon::new(CreoIconName::ChevronRight)
                .size(CreoIconSize::Xs)
                .color(to_hsla(theme.text_tertiary)),
        )
        .child(
            div()
                .text_color(to_rgba(theme.text_primary))
                .font_weight(gpui::FontWeight::MEDIUM)
                .child(BOKKA_CHAT_NODE_LABEL),
        );

    let mut header_pills = div()
        .flex()
        .items_center()
        .flex_wrap()
        .gap(logical_px(tokens::SPACING_XS))
        .child(PresenceDot::new("bokka-chat-resident-dot", resident_dot).diameter(7.5))
        .child(
            CreoPill::new(SharedString::from(resident_summary))
                .variant(match resident_dot {
                    PresenceState::Online => CreoPillVariant::Success,
                    PresenceState::Reconnecting => CreoPillVariant::Info,
                    PresenceState::Grace => CreoPillVariant::Warning,
                    PresenceState::Offline => CreoPillVariant::Neutral,
                })
                .size(CreoPillSize::S),
        );
    if let Some(ov) = preferred_override {
        let hover_bg = to_rgba(theme.surface_bg_emphasis);
        header_pills = header_pills.child(
            div()
                .px(logical_px(8.0))
                .py(logical_px(2.0))
                .rounded(logical_px(tokens::RADIUS_S))
                .border_1()
                .border_color(to_rgba(theme.brand_primary))
                .bg(to_rgba(theme.brand_primary_subtle))
                .flex()
                .items_center()
                .gap(logical_px(4.0))
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_primary))
                .child(SharedString::from(format!("指定: {ov}")))
                .child(
                    div()
                        .id("bokka-chat-clear-model-override")
                        .cursor_pointer()
                        .p(logical_px(1.0))
                        .rounded(logical_px(tokens::RADIUS_S))
                        .hover(move |s| s.bg(hover_bg))
                        .on_click(cx.listener(|shell, _ev, _win, cx| {
                            shell.bokka_chat.set_preferred_model_override(None);
                            cx.notify();
                        }))
                        .child(
                            CreoIcon::new(CreoIconName::Close)
                                .size(CreoIconSize::Xs)
                                .color(to_hsla(theme.text_secondary)),
                        ),
                ),
        );
    } else if let Some(model) = active_model_label {
        header_pills = header_pills.child(
            CreoPill::new(SharedString::from(model))
                .variant(CreoPillVariant::Neutral)
                .size(CreoPillSize::S),
        );
    }
    let recall_enabled = shell.bokka_chat.recall_enabled;
    let recall_hover_bg = to_rgba(theme.surface_bg_emphasis);
    header_pills = header_pills.child(
        div()
            .id("bokka-chat-recall-toggle")
            .cursor_pointer()
            .px(logical_px(8.0))
            .py(logical_px(2.0))
            .rounded(logical_px(tokens::RADIUS_S))
            .border_1()
            .border_color(to_rgba(if recall_enabled {
                theme.brand_primary
            } else {
                theme.surface_border_subtle
            }))
            .bg(to_rgba(if recall_enabled {
                theme.brand_primary_subtle
            } else {
                theme.surface_surface
            }))
            .hover(move |s| s.bg(recall_hover_bg))
            .flex()
            .items_center()
            .gap(logical_px(4.0))
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
            .font_weight(if recall_enabled {
                gpui::FontWeight::MEDIUM
            } else {
                gpui::FontWeight::NORMAL
            })
            .text_color(to_rgba(if recall_enabled {
                theme.text_primary
            } else {
                theme.text_secondary
            }))
            .on_click(cx.listener(|shell, _ev, _win, cx| {
                shell.bokka_chat.recall_enabled = !shell.bokka_chat.recall_enabled;
                cx.notify();
            }))
            .child(
                CreoIcon::new(CreoIconName::Sparkles)
                    .size(CreoIconSize::Xs)
                    .color(to_hsla(if recall_enabled {
                        theme.brand_primary
                    } else {
                        theme.text_tertiary
                    })),
            )
            .child(if recall_enabled {
                "Recall ON"
            } else {
                "Recall OFF"
            }),
    );

    let mut header_right = div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS));
    header_right = header_right.child(
        CreoButton::new("bokka-chat-switch-model", "モデル切替")
            .variant(CreoButtonVariant::Ghost)
            .size(CreoButtonSize::S)
            .on_click(cx.listener(|shell, _ev, _win, cx| {
                shell
                    .bokka_models
                    .core
                    .select_tab(super::bokka_models::BokkaBaseTab::Models);
                shell.select_world_target(WorldSelection::BokkaBase, cx);
            })),
    );
    if !resident_ready {
        header_right = header_right.child(
            CreoButton::new("bokka-chat-open-base", "Bokka Base")
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(|shell, _ev, _win, cx| {
                    shell.select_world_target(WorldSelection::BokkaBase, cx);
                })),
        );
    }
    header_right = header_right.child(
        CreoButton::new("bokka-chat-new-session", "+ 新しい会話")
            .variant(CreoButtonVariant::Secondary)
            .size(CreoButtonSize::S)
            .on_click(cx.listener(|shell, _ev, _win, cx| {
                shell.new_bokka_chat_session(cx);
            })),
    );

    let header = div()
        .w_full()
        .flex_shrink_0()
        .px(logical_px(tokens::SPACING_L))
        .pt(logical_px(tokens::SPACING_M))
        .pb(logical_px(tokens::SPACING_S))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
        .child(breadcrumb)
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(logical_px(tokens::SPACING_M))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_S))
                        .min_w_0()
                        .child(avatar)
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .min_w_0()
                                .gap(logical_px(2.0))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .flex_wrap()
                                        .gap(logical_px(tokens::SPACING_XS))
                                        .child(
                                            div()
                                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_L))
                                                .font_weight(gpui::FontWeight::BOLD)
                                                .text_color(to_rgba(theme.text_primary))
                                                .child(BOKKA_CHAT_NODE_LABEL),
                                        )
                                        .child(header_pills),
                                )
                                .child(
                                    div()
                                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                        .text_color(to_rgba(if speech.event_linked {
                                            theme.text_primary
                                        } else {
                                            theme.text_secondary
                                        }))
                                        .truncate()
                                        .child(SharedString::from(speech.text)),
                                ),
                        ),
                )
                .child(header_right),
        );

    // セッション切替バー
    let session_bar = render_session_bar(shell, &theme, cx);

    // タイムライン
    if shell.bokka_chat.scroll_pending {
        shell.bokka_chat.scroll.scroll_to_bottom();
        shell.bokka_chat.scroll_pending = false;
    }
    let active_session = shell.bokka_chat.store.active_session().cloned();
    let timeline = match active_session {
        Some(session) if !session.messages.is_empty() => {
            let items: Vec<AnyElement> = session
                .messages
                .iter()
                .map(|msg| {
                    let is_streaming = shell
                        .bokka_chat
                        .store
                        .is_generating_message(&session.id, &msg.id);
                    let key = (session.id.clone(), msg.id.clone());
                    let recall_expanded = shell.bokka_chat.expanded_recall_msgs.contains(&key);
                    let card = render_message_card(
                        &session.id,
                        msg,
                        is_streaming,
                        recall_expanded,
                        &theme,
                        cx,
                    );
                    super::bokka_models::bokka_scroll_child_wrapper(card).into_any_element()
                })
                .collect();
            CreoScrollList::new("bokka-chat-timeline")
                .gap(CreoListGap::S)
                .padding(SurfacePadding::L)
                .track_scroll(&shell.bokka_chat.scroll)
                .children(items)
                .into_any_element()
        }
        _ => render_empty_state(
            mood,
            pose,
            resident_ready,
            generating,
            generating_in_other_session,
            &theme,
            cx,
        ),
    };

    // 入力エリア
    let composer = render_composer(shell, generating, generating_in_other_session, &theme, cx);

    let mut page = super::world_center::world_center_page_shell().child(header);
    if let Some(bar) = session_bar {
        page = page.child(bar);
    }
    page.child(super::world_center::world_center_scroll_body_host().child(timeline))
        .child(composer)
        .into_any_element()
}

fn render_session_bar(
    shell: &VpShell,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    let sessions = shell.bokka_chat.store.sessions();
    if sessions.is_empty() {
        return None;
    }
    let active_id = shell.bokka_chat.store.file.active_session_id.as_deref();
    let hover_bg = to_rgba(theme.surface_bg_emphasis);

    let mut bar = div()
        .w_full()
        .flex_shrink_0()
        .px(logical_px(tokens::SPACING_L))
        .py(logical_px(tokens::SPACING_XS))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .items_center()
        .flex_wrap()
        .gap(logical_px(tokens::SPACING_XS));

    for session in sessions {
        let is_active = active_id == Some(session.id.as_str());
        let is_streaming = shell.bokka_chat.store.is_generating_session(&session.id);
        let select_id = session.id.clone();
        let delete_id = session.id.clone();

        let chip = div()
            .flex()
            .items_center()
            .gap(logical_px(2.0))
            .max_w(logical_px(220.0))
            .pl(logical_px(8.0))
            .pr(logical_px(4.0))
            .py(logical_px(3.0))
            .rounded(logical_px(tokens::RADIUS_S))
            .border_1()
            .border_color(to_rgba(if is_active {
                theme.brand_primary
            } else {
                theme.surface_border_subtle
            }))
            .bg(to_rgba(if is_active {
                theme.brand_primary_subtle
            } else {
                theme.surface_surface
            }))
            .child(
                div()
                    .id(SharedString::from(format!("bokka-chat-tab-{}", session.id)))
                    .flex_1()
                    .min_w_0()
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .gap(logical_px(4.0))
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.select_bokka_chat_session(&select_id, cx);
                    }))
                    .child(
                        CreoIcon::new(CreoIconName::Chat)
                            .size(CreoIconSize::Xs)
                            .color(to_hsla(if is_active {
                                theme.brand_primary
                            } else {
                                theme.text_tertiary
                            })),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .font_weight(if is_active {
                                gpui::FontWeight::MEDIUM
                            } else {
                                gpui::FontWeight::NORMAL
                            })
                            .text_color(to_rgba(if is_active {
                                theme.text_primary
                            } else {
                                theme.text_secondary
                            }))
                            .child(SharedString::from(session.title.clone())),
                    )
                    .when(is_streaming, |d| {
                        d.child(
                            PresenceDot::new(
                                SharedString::from(format!("bokka-chat-tab-dot-{}", session.id)),
                                PresenceState::Reconnecting,
                            )
                            .diameter(5.5),
                        )
                    }),
            )
            .child(
                div()
                    .id(SharedString::from(format!(
                        "bokka-chat-tab-del-{}",
                        session.id
                    )))
                    .flex_shrink_0()
                    .p(logical_px(2.0))
                    .rounded(logical_px(tokens::RADIUS_S))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.delete_bokka_chat_session(&delete_id, cx);
                    }))
                    .child(
                        CreoIcon::new(CreoIconName::Close)
                            .size(CreoIconSize::Xs)
                            .color(to_hsla(theme.text_tertiary)),
                    ),
            );
        bar = bar.child(chip);
    }

    Some(bar.into_any_element())
}

fn render_empty_state(
    mood: bokka_bot::BokkaMood,
    pose: bokka_bot::BokkaPose,
    resident_ready: bool,
    generating: bool,
    generating_in_other_session: bool,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let mut prompts = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS));

    for (idx, prompt) in QUICK_PROMPTS.iter().enumerate() {
        let send_text = (*prompt).to_string();
        let mut btn = div()
            .id(SharedString::from(format!("bokka-chat-quick-{idx}")))
            .w_full()
            .px(logical_px(tokens::SPACING_S))
            .py(logical_px(tokens::SPACING_XS))
            .rounded(logical_px(tokens::RADIUS_S))
            .border_1()
            .border_color(to_rgba(theme.surface_border_subtle))
            .bg(to_rgba(theme.surface_surface))
            .flex()
            .items_center()
            .gap(logical_px(tokens::SPACING_XS))
            .child(
                CreoIcon::new(CreoIconName::Sparkles)
                    .size(CreoIconSize::Xs)
                    .color(to_hsla(if generating {
                        theme.text_tertiary
                    } else {
                        theme.text_secondary
                    })),
            )
            .child(
                div()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                    .text_color(to_rgba(if generating {
                        theme.text_tertiary
                    } else {
                        theme.text_primary
                    }))
                    .child(*prompt),
            );
        if !generating {
            btn = btn
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    if shell.bokka_chat.is_generating() {
                        return;
                    }
                    shell.send_bokka_chat_message(send_text.clone(), cx);
                }));
        }
        prompts = prompts.child(btn);
    }

    let mut card = CreoSurface::new()
        .elevation(SurfaceElevation::Card)
        .padding(SurfacePadding::L)
        .map_div(|d| {
            d.w_full()
                .max_w(logical_px(560.0))
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_M))
        })
        .child(
            div()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_S))
                .child(bokka_bot::render_bokka_avatar(mood, pose, theme))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(logical_px(2.0))
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_M))
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(to_rgba(theme.text_primary))
                                .child("歩荷くんと話す"),
                        )
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .text_color(to_rgba(theme.text_secondary))
                                .child("ローカル SLM（loopback のみ）で動く常駐チャットです。会話は端末内にだけ保存されます。"),
                        ),
                ),
        )
        .child(prompts);

    if generating_in_other_session {
        card = card.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_secondary))
                .child("別セッションで応答を生成中です。完了または停止後に送信できます。"),
        );
    }

    if !resident_ready {
        card = card.child(
            div()
                .px(logical_px(tokens::SPACING_S))
                .py(logical_px(tokens::SPACING_XS))
                .rounded(logical_px(tokens::RADIUS_S))
                .border_1()
                .border_color(to_rgba(theme.surface_border_subtle))
                .bg(to_rgba(theme.surface_bg_subtle))
                .flex()
                .items_center()
                .justify_between()
                .gap(logical_px(tokens::SPACING_S))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .min_w_0()
                        .child(
                            CreoIcon::new(CreoIconName::Warning)
                                .size(CreoIconSize::Xs)
                                .color(to_hsla(theme.text_secondary)),
                        )
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .text_color(to_rgba(theme.text_secondary))
                                .child("常駐推論が未起動です（LM Studio 等の :1234 が応答していればそのまま使えます）。"),
                        ),
                )
                .child(
                    CreoButton::new("bokka-chat-empty-open-base", "基地を開く")
                        .variant(CreoButtonVariant::Ghost)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(|shell, _ev, _win, cx| {
                            shell.select_world_target(WorldSelection::BokkaBase, cx);
                        })),
                ),
        );
    }

    div()
        .id("bokka-chat-empty-scroll")
        .flex_1()
        .min_h_0()
        .w_full()
        .min_w_0()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .child(
            div()
                .w_full()
                .min_h_full()
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .p(logical_px(tokens::SPACING_XL))
                .child(card),
        )
        .into_any_element()
}

fn render_message_card(
    session_id: &str,
    msg: &BokkaChatMessage,
    is_streaming: bool,
    recall_expanded: bool,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let is_user = msg.role == BokkaChatRole::User;
    let role_label = if is_user { "あなた" } else { "歩荷くん" };
    let icon = if is_user {
        CreoIconName::Chat
    } else {
        CreoIconName::Robot
    };

    let mut meta = div()
        .flex()
        .items_center()
        .flex_wrap()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            CreoIcon::new(icon)
                .size(CreoIconSize::Xs)
                .color(to_hsla(if is_user {
                    theme.text_secondary
                } else {
                    theme.brand_primary
                })),
        )
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(to_rgba(theme.text_primary))
                .child(role_label),
        );

    if let Some(model) = msg.model.as_deref().filter(|s| !s.is_empty()) {
        meta = meta.child(
            CreoPill::new(SharedString::from(model.to_string()))
                .variant(CreoPillVariant::Neutral)
                .size(CreoPillSize::S),
        );
    }
    if is_streaming {
        meta = meta.child(
            CreoPill::new("生成中…")
                .variant(CreoPillVariant::Info)
                .size(CreoPillSize::S),
        );
    } else if let Some(ms) = msg.elapsed_ms {
        meta = meta.child(
            div()
                .text_size(logical_px(10.0))
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(format_elapsed_ms(ms))),
        );
    }

    let mut card = CreoSurface::new()
        .elevation(SurfaceElevation::Card)
        .padding(SurfacePadding::M)
        .map_div(|d| {
            let base = d
                .w_full()
                .min_w_0()
                .max_w(logical_px(760.0))
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_XS));
            if is_user {
                base.bg(to_rgba(theme.surface_bg_subtle))
            } else {
                base
            }
        })
        .child(meta);

    if !is_user
        && let Some(recall_summary) = msg
            .recall_summary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        let has_items = !msg.recall_items.is_empty();
        let toggle_key = (session_id.to_string(), msg.id.clone());
        let hover_bg = to_rgba(theme.surface_bg_emphasis);
        let mut header_row = div()
            .id(SharedString::from(format!(
                "bokka-chat-recall-{session_id}-{}",
                msg.id
            )))
            .w_full()
            .min_w_0()
            .px(logical_px(tokens::SPACING_XS))
            .py(logical_px(3.0))
            .rounded(logical_px(tokens::RADIUS_S))
            .flex()
            .items_center()
            .gap(logical_px(4.0));
        if has_items {
            let chevron = if recall_expanded {
                CreoIconName::ChevronDown
            } else {
                CreoIconName::ChevronRight
            };
            header_row = header_row
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    if !shell.bokka_chat.expanded_recall_msgs.remove(&toggle_key) {
                        shell
                            .bokka_chat
                            .expanded_recall_msgs
                            .insert(toggle_key.clone());
                    }
                    cx.notify();
                }))
                .child(
                    CreoIcon::new(chevron)
                        .size(CreoIconSize::Xs)
                        .color(to_hsla(theme.text_tertiary)),
                );
        }
        header_row = header_row
            .child(
                CreoIcon::new(CreoIconName::Sparkles)
                    .size(CreoIconSize::Xs)
                    .color(to_hsla(theme.text_tertiary)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_secondary))
                    .child(SharedString::from(format!("Recall · {recall_summary}"))),
            );
        let mut recall_box = div()
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .rounded(logical_px(tokens::RADIUS_S))
            .border_1()
            .border_color(to_rgba(theme.surface_border_subtle))
            .bg(to_rgba(theme.surface_bg_subtle))
            .flex()
            .flex_col()
            .child(header_row);
        if recall_expanded && has_items {
            let mut list = div()
                .w_full()
                .min_w_0()
                .px(logical_px(tokens::SPACING_S))
                .pb(logical_px(tokens::SPACING_XS))
                .pt(logical_px(2.0))
                .border_t_1()
                .border_color(to_rgba(theme.surface_border_subtle))
                .flex()
                .flex_col()
                .gap(logical_px(2.0));
            for item in &msg.recall_items {
                list = list.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .items_start()
                        .gap(logical_px(4.0))
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .child(
                            div()
                                .flex_shrink_0()
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(to_rgba(theme.text_secondary))
                                .child(SharedString::from(format!("{}:", item.label))),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(to_rgba(theme.text_primary))
                                .child(SharedString::from(item.value.clone())),
                        ),
                );
            }
            recall_box = recall_box.child(list);
        }
        card = card.child(recall_box);
    }

    if !msg.content.is_empty() {
        card = card.child(
            div()
                .w_full()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                .text_color(to_rgba(theme.text_primary))
                .whitespace_normal()
                .child(SharedString::from(msg.content.clone())),
        );
    } else if is_streaming {
        card = card.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("応答を待っています…"),
        );
    }

    if let Some(err) = msg.error.as_deref().filter(|s| !s.is_empty()) {
        card = card.child(
            div()
                .px(logical_px(tokens::SPACING_S))
                .py(logical_px(tokens::SPACING_XS))
                .rounded(logical_px(tokens::RADIUS_S))
                .border_1()
                .border_color(to_rgba(theme.surface_border_subtle))
                .bg(to_rgba(theme.surface_bg_subtle))
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    CreoIcon::new(CreoIconName::Warning)
                        .size(CreoIconSize::Xs)
                        .color(to_hsla(theme.text_secondary)),
                )
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_secondary))
                        .child(SharedString::from(err.to_string())),
                ),
        );
    }

    div()
        .w_full()
        .flex()
        .when(is_user, |d| d.justify_end())
        .when(!is_user, |d| d.justify_start())
        .child(card)
        .into_any_element()
}

fn render_composer(
    shell: &VpShell,
    generating: bool,
    generating_in_other_session: bool,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let input = shell.bokka_chat.input.clone();
    let is_composing = input.read(cx).is_composing();
    let draft_empty = input.read(cx).text().trim().is_empty();
    let send_disabled = is_composing || draft_empty;

    let hint_text = if generating_in_other_session {
        "別セッションで生成中… 停止または完了後に送信できます"
    } else if generating {
        "応答を生成中… 停止ボタンで中断できます"
    } else {
        "Enter 送信 · Shift+Enter 改行 · loopback のみ"
    };

    let action_btn = if generating {
        let stop_label = if generating_in_other_session {
            "生成を停止"
        } else {
            "停止"
        };
        CreoButton::new("bokka-chat-stop", stop_label)
            .variant(CreoButtonVariant::Secondary)
            .size(CreoButtonSize::S)
            .on_click(cx.listener(|shell, _ev, _win, cx| {
                shell.cancel_bokka_chat(cx);
            }))
    } else {
        CreoButton::new("bokka-chat-send", "送信")
            .variant(CreoButtonVariant::Primary)
            .size(CreoButtonSize::S)
            .disabled(send_disabled)
            .on_click(cx.listener(|shell, _ev, win, cx| {
                if shell.bokka_chat.input.read(cx).is_composing()
                    || shell.bokka_chat.is_generating()
                {
                    return;
                }
                let text = shell.bokka_chat.input.read(cx).text().to_string();
                if text.trim().is_empty() {
                    return;
                }
                shell.bokka_chat.input.update(cx, |ta, cx| {
                    ta.set_text("", win, cx);
                });
                shell.send_bokka_chat_message(text, cx);
            }))
    };

    div()
        .w_full()
        .flex_shrink_0()
        .px(logical_px(tokens::SPACING_L))
        .py(logical_px(tokens::SPACING_S))
        .border_t_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
        .child(input)
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(logical_px(tokens::SPACING_S))
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(if generating_in_other_session {
                            theme.text_secondary
                        } else {
                            theme.text_tertiary
                        }))
                        .child(hint_text),
                )
                .child(action_btn),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(id: &str, role: BokkaChatRole, content: &str, error: Option<&str>) -> BokkaChatMessage {
        BokkaChatMessage {
            id: id.to_string(),
            role,
            content: content.to_string(),
            created_at_ms: 0,
            model: None,
            elapsed_ms: Some(10),
            error: error.map(ToString::to_string),
            recall_summary: None,
            recall_items: Vec::new(),
        }
    }

    #[test]
    fn sse_parser_handles_chunks_multibyte_utf8_done_error_and_long_lines() {
        let mut parser = SseParser::new();

        // コメント・空行・不正 JSON はスキップ
        assert!(
            parser
                .push_bytes(b": keep-alive\n\ndata: {broken\n")
                .is_empty()
        );

        // 日本語 UTF-8 3 バイト文字がチャンク境界で割れても壊れない
        let line1 =
            b"data: {\"choices\":[{\"delta\":{\"content\":\"\xe3\x81\x93\xe3\x82\x93\"}}]}\n\n";
        let split = 41;
        assert!(parser.push_bytes(&line1[..split]).is_empty());
        assert_eq!(
            parser.push_bytes(&line1[split..]),
            vec![SseEvent::Delta("こん".to_string())]
        );

        // CRLF + `[DONE]` 後の余剰行は無視
        let tail = "data:{\"choices\":[{\"delta\":{\"content\":\"にちは\"}}]}\r\ndata: [DONE]\ndata: {\"choices\":[{\"delta\":{\"content\":\"ignored\"}}]}\n".as_bytes();
        assert_eq!(
            parser.push_bytes(tail),
            vec![SseEvent::Delta("にちは".to_string()), SseEvent::Done]
        );
        assert!(
            parser
                .push_bytes(b"data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n")
                .is_empty()
        );

        // 末尾改行なしは finish() で回収
        let mut p2 = SseParser::new();
        assert!(
            p2.push_bytes(b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}")
                .is_empty()
        );
        assert_eq!(p2.finish(), vec![SseEvent::Delta("ok".to_string())]);

        // SSE エラーペイロードは Error として終端
        let mut p3 = SseParser::new();
        assert_eq!(
            p3.push_bytes(b"data: {\"error\":{\"message\":\"context exceeded\"}}\n"),
            vec![SseEvent::Error("context exceeded".to_string())]
        );
        assert!(
            p3.push_bytes(b"data: {\"choices\":[{\"delta\":{\"content\":\"after\"}}]}\n")
                .is_empty()
        );

        // 1 行上限超過は破棄してメモリを圧迫せず、次行以降を正常に継続
        let mut p4 = SseParser::new();
        let huge = vec![b'a'; MAX_SSE_LINE_BYTES + 100];
        assert!(p4.push_bytes(&huge).is_empty());
        assert!(p4.pending.is_empty());
        assert_eq!(
            p4.push_bytes(b"rest\ndata: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n"),
            vec![SseEvent::Delta("ok".to_string())]
        );
    }

    #[test]
    fn strip_think_blocks_handles_closed_unclosed_partial_prefill_and_normal_lt() {
        assert_eq!(strip_think_blocks(""), "");
        assert_eq!(strip_think_blocks("こんにちは"), "こんにちは");
        assert_eq!(
            strip_think_blocks("<think>思考中...</think>\n\nこんにちは"),
            "こんにちは"
        );
        assert_eq!(
            strip_think_blocks("前<THINK>a</THINK>中<think>b</think>後"),
            "前中後"
        );
        // prefill 型: 開始 `<think>` なしで `</think>` のみ
        assert_eq!(
            strip_think_blocks("事前思考</think>\n\n本文です"),
            "本文です"
        );
        assert_eq!(
            strip_think_blocks("prefill</think>本文<think>追加</think>終"),
            "本文終"
        );
        // ストリーミング中の未閉じ `<think>`
        assert_eq!(strip_think_blocks("<think>まだ考え中"), "");
        assert_eq!(strip_think_blocks("本文<think>追加の思考"), "本文");
        // ストリーミング中の分割 `<thi`
        assert_eq!(strip_think_blocks("本文<thi"), "本文");
        // 通常の不等号は消さない
        assert_eq!(strip_think_blocks("1 < 2 なら真"), "1 < 2 なら真");
    }

    #[test]
    fn build_chat_request_body_drops_failed_pairs_trims_history_and_sets_max_tokens() {
        let history = vec![
            msg("u1", BokkaChatRole::User, "成功した質問", None),
            msg("a1", BokkaChatRole::Assistant, "成功した回答", None),
            msg("u2", BokkaChatRole::User, "失敗した質問", None),
            msg("a2", BokkaChatRole::Assistant, "", Some("停止しました")),
            msg("u3", BokkaChatRole::User, "最新質問", None),
        ];
        let body = build_chat_request_body("plamo-3-8b", &history);
        assert_eq!(body["max_tokens"], DEFAULT_MAX_TOKENS);
        assert_eq!(body["stream"], true);
        let roles: Vec<&str> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, vec!["system", "user", "assistant", "user"]);
        assert_eq!(body["messages"][1]["content"], "成功した質問");
        assert_eq!(body["messages"][3]["content"], "最新質問");

        // 履歴長上限トリミング
        let mut long_history = Vec::new();
        for i in 0..20 {
            long_history.push(msg(
                &format!("u-{i}"),
                BokkaChatRole::User,
                &"あ".repeat(400),
                None,
            ));
            long_history.push(msg(
                &format!("a-{i}"),
                BokkaChatRole::Assistant,
                &"い".repeat(400),
                None,
            ));
        }
        long_history.push(msg("u-last", BokkaChatRole::User, "最後の質問", None));
        let trimmed = build_chat_request_body("plamo-3-8b", &long_history);
        let msgs = trimmed["messages"].as_array().unwrap();
        // system + <= 12 往復 + latest user
        assert!(msgs.len() <= 1 + MAX_HISTORY_TURNS * 2 + 1);
        assert_eq!(msgs.last().unwrap()["content"], "最後の質問");
        let total_chars: usize = msgs[1..]
            .iter()
            .map(|m| m["content"].as_str().unwrap().chars().count())
            .sum();
        assert!(total_chars <= MAX_HISTORY_CHARS);
    }

    #[test]
    fn loopback_guard_blocks_non_loopback_urls() {
        assert_eq!(
            build_chat_completions_url("http://127.0.0.1:1234/"),
            Ok("http://127.0.0.1:1234/v1/chat/completions".to_string())
        );
        assert_eq!(
            build_chat_completions_url("http://localhost:39281"),
            Ok("http://localhost:39281/v1/chat/completions".to_string())
        );
        assert_eq!(
            build_chat_completions_url("http://[::1]:8080"),
            Ok("http://[::1]:8080/v1/chat/completions".to_string())
        );
        assert!(build_chat_completions_url("https://api.openai.com").is_err());
        assert!(build_chat_completions_url("http://user:pw@127.0.0.1:1234").is_err());
        assert!(build_chat_completions_url("http://127.0.0.1:1234?redirect=evil").is_err());
        assert!(build_chat_completions_url("ftp://127.0.0.1:1234").is_err());
    }

    #[test]
    fn session_persistence_roundtrip_symlink_guard_and_interrupted_normalization() {
        let tmp = tempfile::tempdir().unwrap();
        let path = sessions_path(tmp.path());

        // 未作成は空状態
        let empty = load_store_from(&path);
        assert!(empty.sessions.is_empty());
        assert!(empty.active_session_id.is_none());

        // 作成 → 発話 → 応答 → 保存 → 再読込
        let mut store = BokkaChatStore::from_file(empty);
        let s1 = store.create_session(1_000);
        let ticket = store
            .begin_turn("歩荷くんの設計について教えてください", 1_100)
            .unwrap();
        assert!(store.set_generation_model(ticket.generation, &s1, "plamo-3-8b".into()));
        assert!(store.apply_stream_delta(ticket.generation, &s1, "<think>整理</think>はい、"));
        assert!(store.apply_stream_delta(ticket.generation, &s1, "お話ししましょう。"));
        assert!(store.finish_generation(ticket.generation, &s1, None, 420, None, 1_520));

        // 進行中の空アシスタントメッセージが残ったまま保存されたケースも想定
        let mut raw_file = store.file.clone();
        raw_file.sessions[0].messages.push(BokkaChatMessage {
            id: "m-incomplete".into(),
            role: BokkaChatRole::Assistant,
            content: String::new(),
            created_at_ms: 1_600,
            model: None,
            elapsed_ms: None,
            error: None,
            recall_summary: None,
            recall_items: Vec::new(),
        });
        save_store_to(&path, &raw_file).unwrap();
        let loaded = load_store_from(&path);
        assert_eq!(loaded.sessions.len(), 1);
        assert_eq!(loaded.active_session_id.as_deref(), Some(s1.as_str()));
        assert_eq!(
            loaded.sessions[0].messages[1].content,
            "はい、お話ししましょう。"
        );
        assert_eq!(
            loaded.sessions[0].messages[2].error.as_deref(),
            Some(INTERRUPTED_ON_RESTART_MSG)
        );

        // 破損 JSON はパニックせず空状態に倒れる
        std::fs::write(&path, b"{not valid json").unwrap();
        let recovered = load_store_from(&path);
        assert!(recovered.sessions.is_empty());

        // symlink 拒否（Unix）
        #[cfg(unix)]
        {
            let target = tmp.path().join("outside.json");
            std::fs::write(&target, b"{}").unwrap();
            let sym_path = tmp.path().join("sym-sessions.json");
            std::os::unix::fs::symlink(&target, &sym_path).unwrap();
            assert!(load_store_from(&sym_path).sessions.is_empty());
            assert!(save_store_to(&sym_path, &BokkaChatStoreFile::default()).is_err());
        }
    }

    #[test]
    fn title_generation_id_collision_guard_and_session_lifecycle() {
        assert_eq!(generate_session_title("   "), DEFAULT_SESSION_TITLE);
        assert_eq!(
            generate_session_title("  一行目\n二行目  "),
            "一行目 二行目"
        );
        let long = "あ".repeat(30);
        let titled = generate_session_title(&long);
        assert_eq!(titled.chars().count(), MAX_SESSION_TITLE_CHARS + 1);
        assert!(titled.ends_with('…'));

        // 既存 ID と衝突しない
        let seeded = BokkaChatStoreFile {
            schema_version: SCHEMA_VERSION,
            active_session_id: Some("s-100-5".into()),
            sessions: vec![BokkaChatSession {
                id: "s-100-5".into(),
                title: "既存".into(),
                created_at_ms: 100,
                updated_at_ms: 100,
                messages: Vec::new(),
            }],
        };
        let mut store = BokkaChatStore::from_file(seeded);
        let s_new = store.create_session(100);
        assert_ne!(s_new, "s-100-5");

        let s2 = store.create_session(200);
        assert_eq!(store.sessions()[0].id, s2);
        assert!(store.select_session(&s_new));
        assert_eq!(store.delete_session(&s_new), (true, false));
        assert_eq!(store.file.active_session_id.as_deref(), Some(s2.as_str()));
    }

    #[test]
    fn streaming_guards_empty_response_truncation_and_cancel() {
        let mut store = BokkaChatStore::default();
        let s1 = store.create_session(100);
        let t1 = store.begin_turn("質問1", 110).unwrap();
        assert!(store.apply_stream_delta(t1.generation, &s1, "途中まで"));

        // 送信中に別セッションを作成・切替しても s1 へのチャンクは s2 へ混入しない
        let s2 = store.create_session(120);
        assert!(store.apply_stream_delta(t1.generation, &s1, "続き"));
        let s1_view = store.sessions().iter().find(|s| s.id == s1).unwrap();
        let s2_view = store.sessions().iter().find(|s| s.id == s2).unwrap();
        assert_eq!(s1_view.messages[1].content, "途中まで続き");
        assert!(s2_view.messages.is_empty());

        // `<think>` のみで完了したら空白ゾンビではなく案内エラーになる
        let t2 = store.begin_turn("質問2", 130).unwrap();
        assert!(t1.cancel.load(Ordering::Acquire));
        assert!(!store.apply_stream_delta(t1.generation, &s1, "混入不可"));
        assert!(store.apply_stream_delta(t2.generation, &s2, "<think>考え中</think>"));
        assert!(store.finish_generation(t2.generation, &s2, None, 100, None, 140));
        let s2_msg = &store
            .sessions()
            .iter()
            .find(|s| s.id == s2)
            .unwrap()
            .messages[1];
        assert!(s2_msg.content.is_empty());
        assert_eq!(s2_msg.error.as_deref(), Some(EMPTY_RESPONSE_MSG));

        // MAX_RESPONSE_BYTES 上限で切り上げ + 削除時 cancelled_stream == true
        let t3 = store.begin_turn("質問3", 150).unwrap();
        let big = "a".repeat(MAX_RESPONSE_BYTES + 50);
        assert!(store.apply_stream_delta(t3.generation, &s2, &big));
        assert!(!store.apply_stream_delta(t3.generation, &s2, "extra"));
        assert!(store.finish_generation(t3.generation, &s2, None, 200, None, 160));
        let s2_big = &store
            .sessions()
            .iter()
            .find(|s| s.id == s2)
            .unwrap()
            .messages[3];
        assert_eq!(s2_big.content.len(), MAX_RESPONSE_BYTES);
        assert_eq!(s2_big.error.as_deref(), Some(TRUNCATED_RESPONSE_MSG));

        let t4 = store.begin_turn("質問4", 170).unwrap();
        assert_eq!(store.delete_session(&s2), (true, true));
        assert!(t4.cancel.load(Ordering::Acquire));
        assert!(!store.is_generating());
    }

    #[test]
    fn resolve_chat_model_honors_override_and_propagates_to_turn_ticket() {
        let available = vec![
            "pfnet/plamo-embedding-1b".to_string(),
            "mmproj-model-f16.gguf".to_string(),
            "bge-reranker-base".to_string(),
            "Way-plamo3-Q4_K_M".to_string(),
            "plamo-3-0.8b-fin-instruct-Q4_K_M".to_string(),
            "Qwen3-1.7B-pfn-qfin".to_string(),
            "foo".to_string(),
        ];
        // override なしは通常の PLaMo-3 instruct 優先（embedding / mmproj / rerank は除外）
        assert_eq!(
            resolve_chat_model(&available, None).as_deref(),
            Ok("plamo-3-0.8b-fin-instruct-Q4_K_M")
        );
        // 1. 完全一致
        assert_eq!(
            resolve_chat_model(&available, Some("Qwen3-1.7B-pfn-qfin")).as_deref(),
            Ok("Qwen3-1.7B-pfn-qfin")
        );
        // 2. 小文字完全一致
        assert_eq!(
            resolve_chat_model(&available, Some("qwen3-1.7b-pfn-qfin")).as_deref(),
            Ok("Qwen3-1.7B-pfn-qfin")
        );
        // 3. 末尾セグメント完全一致（-gguf / .gguf 正規化含む）
        assert_eq!(
            resolve_chat_model(&available, Some("pfnet/Qwen3-1.7B-pfn-qfin-gguf")).as_deref(),
            Ok("Qwen3-1.7B-pfn-qfin")
        );
        // 4. 量子化サフィックスへの prefix 一致
        assert_eq!(
            resolve_chat_model(&available, Some("pfnet/plamo-3-0.8b-fin-instruct")).as_deref(),
            Ok("plamo-3-0.8b-fin-instruct-Q4_K_M")
        );
        // 短名横取り（"org/my-foo-model" が "foo" に誤マッチ）を拒否し、未ロード案内エラーを返す
        let err_short =
            resolve_chat_model(&available, Some("org/my-foo-model")).expect_err("must reject");
        assert!(err_short.contains("org/my-foo-model"));
        assert!(err_short.contains("Way-plamo3-Q4_K_M"));
        // mmproj / embedding / rerank への誤マッチを拒否
        assert!(resolve_chat_model(&available, Some("pfnet/plamo-embedding-1b")).is_err());
        assert!(resolve_chat_model(&available, Some("mmproj-model-f16")).is_err());
        assert!(resolve_chat_model(&available, Some("bge-reranker-base")).is_err());
        // 翻訳専用モデルは「未ロード」ではなく翻訳専用であることを明示して拒否
        let err_translate =
            resolve_chat_model(&available, Some("plamo-2-translate")).expect_err("must reject");
        assert!(err_translate.contains("翻訳専用モデル"));
        assert!(err_translate.contains("汎用チャットには使用できません"));
        // 空白のみは無効扱い（通常解決へフォールバック）
        assert_eq!(
            resolve_chat_model(&available, Some("   ")).as_deref(),
            Ok("plamo-3-0.8b-fin-instruct-Q4_K_M")
        );

        // Round 2 回帰: GGUF 親ディレクトリ名で LM Studio 側のモデル ID と照合
        assert_eq!(
            resolve_chat_model(
                &["way-sft-plamo-3-8b-chat".to_string()],
                Some("Way-sft-plamo-3-8b-chat-GGUF/Way-plamo3-Q4_K_M"),
            )
            .as_deref(),
            Ok("way-sft-plamo-3-8b-chat")
        );
        assert_eq!(
            resolve_chat_model(
                &["mmnga/way-sft-plamo-3-8b-chat".to_string()],
                Some("Way-sft-plamo-3-8b-chat-GGUF/Way-plamo3-Q4_K_M"),
            )
            .as_deref(),
            Ok("mmnga/way-sft-plamo-3-8b-chat")
        );
        // Round 2 回帰: llama-server のファイル stem 側にもそのまま一致
        assert_eq!(
            resolve_chat_model(
                &["Way-plamo3-Q4_K_M".to_string()],
                Some("Way-sft-plamo-3-8b-chat-GGUF/Way-plamo3-Q4_K_M"),
            )
            .as_deref(),
            Ok("Way-plamo3-Q4_K_M")
        );
        // Round 2 回帰: 量子化サフィックス付き GGUF 行 → LM Studio 非量子化 ID
        assert_eq!(
            resolve_chat_model(
                &["lmstudio-community/qwen2.5-7b-instruct".to_string()],
                Some("Qwen2.5-7B-Instruct-GGUF/Qwen2.5-7B-Instruct-Q4_K_M"),
            )
            .as_deref(),
            Ok("lmstudio-community/qwen2.5-7b-instruct")
        );
        assert_eq!(
            resolve_chat_model(
                &["lmstudio-community/qwen2.5-7b-instruct".to_string()],
                Some("models/Qwen2.5-7B-Instruct-Q4_K_M"),
            )
            .as_deref(),
            Ok("lmstudio-community/qwen2.5-7b-instruct")
        );
        // Round 2 回帰: Pass 4 境界チェック ("qwen3-1" が "qwen3-14b" に誤マッチしない)
        assert!(resolve_chat_model(&["qwen3-14b".to_string()], Some("org/qwen3-1")).is_err());

        let mut store = BokkaChatStore::default();
        let _s = store.create_session(1_000);
        let ticket = store
            .begin_turn_with_model(
                "テスト",
                Some("  pfnet/Qwen3-1.7B-pfn-qfin ".to_string()),
                1_010,
            )
            .unwrap();
        assert_eq!(
            ticket.preferred_model.as_deref(),
            Some("pfnet/Qwen3-1.7B-pfn-qfin")
        );
        assert_eq!(
            store
                .active_generation
                .as_ref()
                .and_then(|g| g.model.as_deref()),
            Some("pfnet/Qwen3-1.7B-pfn-qfin")
        );
    }

    #[test]
    fn create_session_from_lab_turn_seeds_prompt_response_and_model() {
        let mut store = BokkaChatStore::default();
        assert!(
            store
                .create_session_from_lab_turn("   ", "resp", Some("m1".into()), Some(100), 1_000)
                .is_none()
        );
        assert!(
            store
                .create_session_from_lab_turn("prompt", "   ", Some("m1".into()), Some(100), 1_000)
                .is_none()
        );
        assert!(store.sessions().is_empty());

        let sid = store
            .create_session_from_lab_turn(
                "要約してください",
                "3 行の要約です。",
                Some("  qwen3-8b ".into()),
                Some(420),
                2_000,
            )
            .expect("session created");
        assert_eq!(store.file.active_session_id.as_deref(), Some(sid.as_str()));
        let session = store.active_session().unwrap();
        assert_eq!(session.title, "要約してください");
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[0].role, BokkaChatRole::User);
        assert_eq!(session.messages[0].content, "要約してください");
        assert_eq!(session.messages[1].role, BokkaChatRole::Assistant);
        assert_eq!(session.messages[1].content, "3 行の要約です。");
        assert_eq!(session.messages[1].model.as_deref(), Some("qwen3-8b"));
        assert_eq!(session.messages[1].elapsed_ms, Some(420));
    }

    #[test]
    fn build_chat_request_body_with_recall_injects_context_into_system_prompt() {
        let history = vec![msg("u1", BokkaChatRole::User, "今の状態は？", None)];
        let without = build_chat_request_body("plamo-3-8b", &history);
        assert_eq!(without["messages"][0]["content"], SYSTEM_PROMPT);

        let block = "<vp_recall_context>\n- アクティブ: vantage-point / lead\n</vp_recall_context>";
        let with = build_chat_request_body_with_recall("plamo-3-8b", &history, Some(block));
        let sys = with["messages"][0]["content"].as_str().unwrap();
        assert!(sys.starts_with(SYSTEM_PROMPT));
        assert!(sys.contains(block));
        assert_eq!(with["messages"][1]["content"], "今の状態は？");
    }

    #[test]
    fn sessions_json_deserializes_legacy_messages_without_recall_fields() {
        let legacy_json = r#"{
            "schema_version": 1,
            "active_session_id": "s-1",
            "sessions": [{
                "id": "s-1",
                "title": "旧会話",
                "created_at_ms": 100,
                "updated_at_ms": 200,
                "messages": [{
                    "id": "m-1",
                    "role": "assistant",
                    "content": "こんにちは",
                    "created_at_ms": 200
                }]
            }]
        }"#;
        let parsed: BokkaChatStoreFile = serde_json::from_str(legacy_json).unwrap();
        let m = &parsed.sessions[0].messages[0];
        assert!(m.recall_summary.is_none());
        assert!(m.recall_items.is_empty());

        let serialized = serde_json::to_value(m).unwrap();
        assert!(serialized.get("recall_summary").is_none());
        assert!(serialized.get("recall_items").is_none());
    }

    #[test]
    fn begin_turn_with_recall_persists_summary_items_and_prompt_block() {
        let mut store = BokkaChatStore::default();
        let _s = store.create_session(100);
        let snap = RecallSnapshot {
            summary: "vantage-point · 2稼働 · モデル1件".to_string(),
            items: vec![RecallItem {
                label: "アクティブ".to_string(),
                value: "vantage-point / lead".to_string(),
            }],
            prompt_block:
                "<vp_recall_context>\n- アクティブ: vantage-point / lead\n</vp_recall_context>"
                    .to_string(),
        };
        let ticket = store
            .begin_turn_with_model_and_recall("確認して", None, Some(snap.clone()), 110)
            .unwrap();
        assert_eq!(
            ticket.recall_prompt_block.as_deref(),
            Some(snap.prompt_block.as_str())
        );
        let assistant = &store.active_session().unwrap().messages[1];
        assert_eq!(
            assistant.recall_summary.as_deref(),
            Some("vantage-point · 2稼働 · モデル1件")
        );
        assert_eq!(assistant.recall_items, snap.items);
    }

    #[test]
    fn save_store_to_trims_recall_items_and_old_sessions_and_preserves_existing_file_on_overflow() {
        let tmp = tempfile::tempdir().unwrap();
        let path = sessions_path(tmp.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();

        let make_msg = |id: &str, content: &str, recall_val: &str| BokkaChatMessage {
            id: id.to_string(),
            role: BokkaChatRole::Assistant,
            content: content.to_string(),
            created_at_ms: 100,
            model: None,
            elapsed_ms: Some(10),
            error: None,
            recall_summary: Some("sum".to_string()),
            recall_items: vec![RecallItem {
                label: "k".to_string(),
                value: recall_val.to_string(),
            }],
        };

        let file = BokkaChatStoreFile {
            schema_version: SCHEMA_VERSION,
            active_session_id: Some("s-active".to_string()),
            sessions: vec![
                BokkaChatSession {
                    id: "s-old".to_string(),
                    title: "old".to_string(),
                    created_at_ms: 10,
                    updated_at_ms: 10,
                    messages: vec![make_msg("m-old", "hi", &"x".repeat(400))],
                },
                BokkaChatSession {
                    id: "s-active".to_string(),
                    title: "active".to_string(),
                    created_at_ms: 20,
                    updated_at_ms: 20,
                    messages: vec![make_msg("m-act", "keep", &"y".repeat(200))],
                },
            ],
        };

        // recall_items 削減で収まる場合は古いセッションを残したまま保存できる
        save_store_to_with_limit(&path, &file, 1_100).expect("trim recall_items succeeds");
        let loaded = load_store_from(&path);
        assert_eq!(loaded.sessions.len(), 2);
        let old = loaded.sessions.iter().find(|s| s.id == "s-old").unwrap();
        assert!(old.messages[0].recall_items.is_empty());

        // それでも収まらない場合は古い非アクティブセッションを削る
        let huge_old = BokkaChatStoreFile {
            schema_version: SCHEMA_VERSION,
            active_session_id: Some("s-active".to_string()),
            sessions: vec![
                BokkaChatSession {
                    id: "s-old".to_string(),
                    title: "old".to_string(),
                    created_at_ms: 10,
                    updated_at_ms: 10,
                    messages: vec![make_msg("m-old", &"o".repeat(800), "r")],
                },
                BokkaChatSession {
                    id: "s-active".to_string(),
                    title: "active".to_string(),
                    created_at_ms: 20,
                    updated_at_ms: 20,
                    messages: vec![make_msg("m-act", "keep", "r")],
                },
            ],
        };
        save_store_to_with_limit(&path, &huge_old, 600).expect("drop old session succeeds");
        let loaded2 = load_store_from(&path);
        assert_eq!(loaded2.sessions.len(), 1);
        assert_eq!(loaded2.sessions[0].id, "s-active");

        // アクティブ単体でも超過なら Err を返し、既存ファイルを壊さない
        let before = std::fs::read(&path).unwrap();
        let err = save_store_to_with_limit(&path, &huge_old, 100);
        assert!(err.is_err());
        let after = std::fs::read(&path).unwrap();
        assert_eq!(before, after);
    }
}
