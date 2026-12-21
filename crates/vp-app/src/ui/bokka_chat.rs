//! Bokka Chat — World Center 内の対話常駐型ローカル SLM チャット。
//!
//! - **推論先（loopback 厳守）**: `vp_bokka::resident::resolve_infer_base_url` /
//!   `probe_models` / `select_chat_model` でローカル常駐 SLM を解決し、送信前に必ず
//!   `vp_bokka::resident::validate_loopback_url` を通す（非 loopback へは絶対に送信しない）。
//! - **ストリーミング**: OpenAI 互換 `POST {base_url}/v1/chat/completions`（`stream: true`）を
//!   SSE で逐次受信し、`<think>...</think>`（未閉じのストリーミング途中を含む）を除去して表示する。
//! - **キャンセル / セッション分離**: 世代番号 `gen` + `AtomicBool` で中断し、送信中に
//!   別セッションへ切替・削除しても他セッションや次ターンへ混入しない。
//! - **永続化**: `<vp_state_dir>/bokka-chat/sessions.json` に atomic write
//!   （`vp_bokka::store::atomic_write_bytes`）で保存し、破損 JSON は空状態へ安全に倒す。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName,
    CreoIconSize, CreoListGap, CreoPill, CreoPillSize, CreoPillVariant, CreoScrollList,
    CreoSurface, CreoTextarea, CreoTheme, PresenceDot, PresenceState, SurfaceElevation,
    SurfacePadding, TextareaSubmitMode, logical_px, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder,
};
use serde::{Deserialize, Serialize};
use vp_bokka::resident::{
    ENV_INFER_URL, ResidentState, current_endpoint, normalized_base, probe_models, read_status,
    resolve_infer_base_url, select_chat_model, touch, validate_loopback_url,
};

use super::VpShell;
use super::bokka_bot::{self, BokkaMood, BokkaSignals, bokka_mood, bokka_pose, bokka_speech};
use super::world_center::WorldSelection;
use super::world_panel::{
    BOKKA_NODE_LABEL, bokka_resident_presence, bokka_resident_summary, bokka_title_activity,
    ensure_bokka_overview_fresh, ensure_bokka_tick, ensure_title_outcomes,
};

pub(crate) const BOKKA_CHAT_NODE_LABEL: &str = "Bokka Chat";
pub(crate) const SESSIONS_REL_PATH: &str = "bokka-chat/sessions.json";
pub(crate) const SCHEMA_VERSION: u32 = 1;
const DEFAULT_SESSION_TITLE: &str = "新しい会話";
const MAX_SESSION_TITLE_CHARS: usize = 24;
const MAX_ERROR_BODY_CHARS: usize = 240;
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const CHUNK_TIMEOUT: Duration = Duration::from_secs(120);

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

fn now_epoch_ms() -> u64 {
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

/// `<think>...</think>` ブロックを除去する（ストリーミング途中の未閉じタグ・分割タグにも対応）。
#[must_use]
pub(crate) fn strip_think_blocks(raw: &str) -> String {
    const OPEN: &str = "<think>";
    const CLOSE: &str = "</think>";

    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    let mut stripped_leading = false;

    while !rest.is_empty() {
        if let Some(open_pos) = find_ascii_ci(rest, OPEN) {
            out.push_str(&rest[..open_pos]);
            let after_open = &rest[open_pos + OPEN.len()..];
            if let Some(close_pos) = find_ascii_ci(after_open, CLOSE) {
                if out.trim().is_empty() {
                    stripped_leading = true;
                }
                rest = &after_open[close_pos + CLOSE.len()..];
            } else {
                // 未閉じ `<think>` — 閉じタグ到着まで以降を非表示にする
                return trim_after_leading_think(out, stripped_leading);
            }
        } else {
            // 末尾に `<thi` のような未完の開始タグが来ていたら表示を一時保留する
            if let Some(partial_start) = find_trailing_open_prefix(rest, OPEN) {
                out.push_str(&rest[..partial_start]);
            } else {
                out.push_str(rest);
            }
            break;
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

// ── SSE パーサ ──────────────────────────────────────────────────────────────────────────────

/// OpenAI 互換 SSE ストリームから抽出したイベント。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SseEvent {
    Delta(String),
    Done,
}

/// バイト境界・UTF-8 マルチバイト境界・改行分割に耐える SSE パーサ。
#[derive(Debug, Default)]
pub(crate) struct SseParser {
    pending: Vec<u8>,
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
        self.pending.extend_from_slice(chunk);
        let mut events = Vec::new();
        while let Some(nl_pos) = self.pending.iter().position(|&b| b == b'\n') {
            let mut line_bytes: Vec<u8> = self.pending.drain(..=nl_pos).collect();
            if line_bytes.last() == Some(&b'\n') {
                line_bytes.pop();
            }
            if line_bytes.last() == Some(&b'\r') {
                line_bytes.pop();
            }
            let line = String::from_utf8_lossy(&line_bytes);
            if let Some(ev) = self.parse_line(&line) {
                let is_done = matches!(ev, SseEvent::Done);
                events.push(ev);
                if is_done {
                    self.pending.clear();
                    break;
                }
            }
        }
        events
    }

    /// EOF 到達時に末尾の改行なし残余行を処理する。
    pub(crate) fn finish(&mut self) -> Vec<SseEvent> {
        if self.done || self.pending.is_empty() {
            self.pending.clear();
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

/// OpenAI 互換 chat completions リクエスト本体（`stream: true`）。
#[must_use]
pub(crate) fn build_chat_request_body(
    model: &str,
    history: &[BokkaChatMessage],
) -> serde_json::Value {
    let mut messages = Vec::with_capacity(history.len() + 1);
    messages.push(serde_json::json!({
        "role": "system",
        "content": SYSTEM_PROMPT,
    }));
    for msg in history {
        if msg.content.trim().is_empty() {
            continue;
        }
        let role = match msg.role {
            BokkaChatRole::User => "user",
            BokkaChatRole::Assistant => "assistant",
        };
        messages.push(serde_json::json!({
            "role": role,
            "content": msg.content,
        }));
    }
    serde_json::json!({
        "model": model,
        "messages": messages,
        "stream": true,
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

// ── 永続化 ──────────────────────────────────────────────────────────────────────────────────

/// `sessions.json` を読み込む。不在・読込失敗・破損 JSON はパニックせず空の初期状態へ戻す。
#[must_use]
pub(crate) fn load_store_from(path: &Path) -> BokkaChatStoreFile {
    let Ok(bytes) = std::fs::read(path) else {
        return BokkaChatStoreFile::default();
    };
    let Ok(mut file) = serde_json::from_slice::<BokkaChatStoreFile>(&bytes) else {
        tracing::warn!(
            path = %path.display(),
            "bokka-chat sessions.json の解析に失敗したため空状態で起動します"
        );
        return BokkaChatStoreFile::default();
    };
    file.schema_version = SCHEMA_VERSION;
    sort_sessions_desc(&mut file.sessions);
    if !file
        .active_session_id
        .as_deref()
        .is_some_and(|id| file.sessions.iter().any(|s| s.id == id))
    {
        file.active_session_id = file.sessions.first().map(|s| s.id.clone());
    }
    file
}

/// `sessions.json` を atomic write で保存する。
pub(crate) fn save_store_to(path: &Path, file: &BokkaChatStoreFile) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(file).map_err(|e| format!("JSON 生成失敗: {e}"))?;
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

/// `begin_turn` が返したストリーミング実行に必要なスナップショット。
#[derive(Debug, Clone)]
pub(crate) struct TurnTicket {
    pub(crate) generation: u64,
    pub(crate) session_id: String,
    pub(crate) history: Vec<BokkaChatMessage>,
    pub(crate) cancel: Arc<AtomicBool>,
}

impl BokkaChatStore {
    #[must_use]
    pub(crate) fn from_file(mut file: BokkaChatStoreFile) -> Self {
        sort_sessions_desc(&mut file.sessions);
        if !file
            .active_session_id
            .as_deref()
            .is_some_and(|id| file.sessions.iter().any(|s| s.id == id))
        {
            file.active_session_id = file.sessions.first().map(|s| s.id.clone());
        }
        Self {
            file,
            active_generation: None,
            next_gen: 1,
            next_seq: 1,
        }
    }

    fn alloc_id(&mut self, prefix: &str, now_ms: u64) -> String {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        format!("{prefix}-{now_ms}-{seq}")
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

    /// 既存セッションへ切り替える（ストリーミング中の他セッション状態は保持される）。
    pub(crate) fn select_session(&mut self, session_id: &str) -> bool {
        if self.file.sessions.iter().any(|s| s.id == session_id) {
            self.file.active_session_id = Some(session_id.to_string());
            true
        } else {
            false
        }
    }

    /// セッションを削除する。ストリーミング対象だった場合は安全に中断する。
    pub(crate) fn delete_session(&mut self, session_id: &str) -> bool {
        let Some(pos) = self.file.sessions.iter().position(|s| s.id == session_id) else {
            return false;
        };
        if self
            .active_generation
            .as_ref()
            .is_some_and(|g| g.session_id == session_id)
            && let Some(active) = self.active_generation.take()
        {
            active.cancel.store(true, Ordering::Release);
        }
        self.file.sessions.remove(pos);
        if self.file.active_session_id.as_deref() == Some(session_id) {
            self.file.active_session_id = self.file.sessions.first().map(|s| s.id.clone());
        }
        true
    }

    /// ユーザー発話を追加して新しいアシスタント応答ターンを開始する。
    /// 既存の進行中ターンがあれば先にキャンセルして世代番号を進める。
    pub(crate) fn begin_turn(&mut self, prompt: &str, now_ms: u64) -> Option<TurnTicket> {
        let trimmed = prompt.trim();
        if trimmed.is_empty() {
            return None;
        }
        let _ = self.cancel_active_generation(now_ms);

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
            model: None,
            started_at_ms: now_ms,
            cancel: Arc::clone(&cancel),
        });

        Some(TurnTicket {
            generation,
            session_id,
            history,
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

    /// ストリーミング差分を世代・セッション・キャンセル確認付きで反映する。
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
            {
                return false;
            }
            active.raw_content.push_str(chunk);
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

        if let Some(session) = self.file.sessions.iter_mut().find(|s| s.id == session_id) {
            if let Some(msg) = session
                .messages
                .iter_mut()
                .find(|m| m.id == active.assistant_msg_id)
            {
                msg.content = final_content;
                msg.model = final_model;
                msg.elapsed_ms = Some(elapsed_ms);
                msg.error = error;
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
                msg.error = Some("応答を停止しました".to_string());
            }
            session.updated_at_ms = now_ms;
        }
        sort_sessions_desc(&mut self.file.sessions);
        Some(active.session_id)
    }
}

// ── バックグラウンド SSE ストリーミング実行 ─────────────────────────────────────────────────

enum StreamEvent {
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
    let override_url = std::env::var(ENV_INFER_URL).ok();
    let in_process = current_endpoint();
    let status = read_status(&vp_paths::vp_state_dir());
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
    if ticket.cancel.load(Ordering::Acquire) {
        return Err((None, "応答を停止しました".to_string()));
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
    let model = select_chat_model(&probe.models).ok_or_else(|| {
        (
            None,
            "利用可能なチャットモデルが見つかりません。Bokka Base でモデル状態を確認してください。"
                .to_string(),
        )
    })?;
    let _ = tx.send(StreamEvent::Model(model.clone())).await;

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
    let body = build_chat_request_body(&model, &ticket.history);
    let mut resp = client
        .post(&completions_url)
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            (
                Some(model.clone()),
                format!("ローカル推論リクエストに失敗しました: {e}"),
            )
        })?;

    if !resp.status().is_success() {
        let code = resp.status();
        let text = resp.text().await.unwrap_or_default();
        let detail = truncate_error_body(&text);
        let msg = if detail.is_empty() {
            format!("推論サーバーがエラーを返しました (HTTP {code})")
        } else {
            format!("推論サーバーがエラーを返しました (HTTP {code}): {detail}")
        };
        return Err((Some(model), msg));
    }

    let mut parser = SseParser::new();
    loop {
        if ticket.cancel.load(Ordering::Acquire) {
            return Err((Some(model), "応答を停止しました".to_string()));
        }
        let next = tokio::time::timeout(CHUNK_TIMEOUT, resp.chunk()).await;
        match next {
            Ok(Ok(Some(bytes))) => {
                if ticket.cancel.load(Ordering::Acquire) {
                    return Err((Some(model), "応答を停止しました".to_string()));
                }
                for ev in parser.push_bytes(&bytes) {
                    match ev {
                        SseEvent::Delta(delta) => {
                            let _ = tx.send(StreamEvent::Delta(delta)).await;
                        }
                        SseEvent::Done => return Ok(model),
                    }
                }
            }
            Ok(Ok(None)) => {
                for ev in parser.finish() {
                    if let SseEvent::Delta(delta) = ev {
                        let _ = tx.send(StreamEvent::Delta(delta)).await;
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
    persist_path: PathBuf,
    scroll_pending: bool,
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
            persist_path,
            scroll_pending: false,
        }
    }

    #[must_use]
    pub(crate) fn is_generating(&self) -> bool {
        self.store.is_generating()
    }
}

impl VpShell {
    fn persist_bokka_chat(&self) {
        let path = self.bokka_chat.persist_path.clone();
        let snapshot = self.bokka_chat.store.file.clone();
        self.runtime.rt_handle.spawn_blocking(move || {
            if let Err(e) = save_store_to(&path, &snapshot) {
                tracing::warn!(path = %path.display(), error = %e, "bokka-chat 永続化に失敗");
            }
        });
    }

    pub(crate) fn new_bokka_chat_session(&mut self, cx: &mut Context<Self>) {
        let _ = self.bokka_chat.store.create_session(now_epoch_ms());
        self.bokka_chat.scroll_pending = true;
        self.persist_bokka_chat();
        cx.notify();
    }

    pub(crate) fn select_bokka_chat_session(&mut self, session_id: &str, cx: &mut Context<Self>) {
        if self.bokka_chat.store.select_session(session_id) {
            self.bokka_chat.scroll_pending = true;
            self.persist_bokka_chat();
            cx.notify();
        }
    }

    pub(crate) fn delete_bokka_chat_session(&mut self, session_id: &str, cx: &mut Context<Self>) {
        if self.bokka_chat.store.delete_session(session_id) {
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
            self.persist_bokka_chat();
            cx.notify();
        }
    }

    pub(crate) fn send_bokka_chat_message(&mut self, prompt: String, cx: &mut Context<Self>) {
        let Some(ticket) = self.bokka_chat.store.begin_turn(&prompt, now_epoch_ms()) else {
            return;
        };
        self.bokka_chat.scroll_pending = true;
        self.persist_bokka_chat();
        cx.notify();

        let (tx, rx) = async_channel::unbounded::<StreamEvent>();
        let generation = ticket.generation;
        let session_id = ticket.session_id.clone();

        self.runtime.rt_handle.spawn(run_chat_stream(ticket, tx));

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
    let resident = overview.resident.as_ref();
    let resident_dot = bokka_resident_presence(resident);
    let resident_ready = resident.is_some_and(|s| s.state == ResidentState::Ready);
    let resident_summary = bokka_resident_summary(resident);
    let active_model_label = resident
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
        });

    let wp = &shell.world_panel;
    let now = Instant::now();
    let title = bokka_title_activity(shell);
    let has_error = wp.last_bokka_error.is_some() || overview.config_error.is_some();
    let signals = BokkaSignals {
        resident,
        sync_in_flight: wp.sync_in_flight,
        title: &title,
        poked: wp.is_bokka_poked(now),
        has_error,
    };
    let (mood, speech_text, event_linked) = if wp.is_bokka_poked(now) {
        let sp = bokka_speech(&signals, wp.bokka_poke_count.saturating_sub(1));
        (BokkaMood::Reacting, sp.text, sp.event_linked)
    } else if generating {
        (BokkaMood::Working, "お返事を書いてます…".to_string(), true)
    } else {
        let m = bokka_mood(&signals);
        let sp = bokka_speech(&signals, wp.bokka_poke_count.saturating_sub(1));
        (m, sp.text, sp.event_linked)
    };
    let pose_beat = if cx.creo_reduced_motion() {
        1
    } else {
        wp.bokka_beat
    };
    let pose = bokka_pose(mood, pose_beat);
    ensure_bokka_tick(shell, mood, cx);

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

    let avatar = div()
        .id("bokka-chat-header-avatar")
        .flex_shrink_0()
        .cursor_pointer()
        .on_click(cx.listener(|shell, _ev, _win, cx| {
            shell.world_panel.poke_bokka(Instant::now());
            cx.notify();
        }))
        .child(bokka_bot::render_bokka_avatar(mood, pose, &theme));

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
    if let Some(model) = active_model_label {
        header_pills = header_pills.child(
            CreoPill::new(SharedString::from(model))
                .variant(CreoPillVariant::Neutral)
                .size(CreoPillSize::S),
        );
    }

    let mut header_right = div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS));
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
                                        .text_color(to_rgba(if event_linked {
                                            theme.text_primary
                                        } else {
                                            theme.text_secondary
                                        }))
                                        .truncate()
                                        .child(SharedString::from(speech_text)),
                                ),
                        ),
                )
                .child(header_right),
        );

    // セッション切替バー
    let session_bar = render_session_bar(shell, &theme, cx);

    // タイムライン
    if shell.bokka_chat.scroll_pending {
        shell.world_center.chat_scroll.scroll_to_bottom();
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
                    render_message_card(msg, is_streaming, &theme)
                })
                .collect();
            CreoScrollList::new("bokka-chat-timeline")
                .gap(CreoListGap::S)
                .padding(SurfacePadding::L)
                .track_scroll(&shell.world_center.chat_scroll)
                .children(items)
                .into_any_element()
        }
        _ => render_empty_state(mood, pose, resident_ready, &theme, cx),
    };

    // 入力エリア
    let composer = render_composer(shell, generating, &theme, cx);

    let mut page = div().size_full().flex().flex_col().min_h_0().child(header);
    if let Some(bar) = session_bar {
        page = page.child(bar);
    }
    page.child(div().flex_1().min_h_0().w_full().child(timeline))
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

    for (idx, session) in sessions.iter().enumerate() {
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
                    .id(SharedString::from(format!("bokka-chat-tab-{idx}")))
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
                                SharedString::from(format!("bokka-chat-tab-dot-{idx}")),
                                PresenceState::Reconnecting,
                            )
                            .diameter(5.5),
                        )
                    }),
            )
            .child(
                div()
                    .id(SharedString::from(format!("bokka-chat-tab-del-{idx}")))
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
    mood: BokkaMood,
    pose: bokka_bot::BokkaPose,
    resident_ready: bool,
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
        prompts = prompts.child(
            div()
                .id(SharedString::from(format!("bokka-chat-quick-{idx}")))
                .w_full()
                .px(logical_px(tokens::SPACING_S))
                .py(logical_px(tokens::SPACING_XS))
                .rounded(logical_px(tokens::RADIUS_S))
                .border_1()
                .border_color(to_rgba(theme.surface_border_subtle))
                .bg(to_rgba(theme.surface_surface))
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.send_bokka_chat_message(send_text.clone(), cx);
                }))
                .child(
                    CreoIcon::new(CreoIconName::Sparkles)
                        .size(CreoIconSize::Xs)
                        .color(to_hsla(theme.text_secondary)),
                )
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                        .text_color(to_rgba(theme.text_primary))
                        .child(*prompt),
                ),
        );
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
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .p(logical_px(tokens::SPACING_XL))
        .child(card)
        .into_any_element()
}

fn render_message_card(
    msg: &BokkaChatMessage,
    is_streaming: bool,
    theme: &CreoTheme,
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
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let input = shell.bokka_chat.input.clone();
    let is_composing = input.read(cx).is_composing();
    let draft_empty = input.read(cx).text().trim().is_empty();
    let send_disabled = is_composing || draft_empty;

    let action_btn = if generating {
        CreoButton::new("bokka-chat-stop", "停止")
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
                if shell.bokka_chat.input.read(cx).is_composing() {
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
                        .text_color(to_rgba(theme.text_tertiary))
                        .child("Enter 送信 · Shift+Enter 改行 · loopback のみ"),
                )
                .child(action_btn),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_parser_handles_chunks_multibyte_utf8_done_and_invalid_json() {
        let mut parser = SseParser::new();

        // コメント・空行・不正 JSON はスキップ
        let e0 = parser.push_bytes(b": keep-alive\n\ndata: {broken\n");
        assert!(e0.is_empty());

        // 日本語 UTF-8 3 バイト文字がチャンク境界で割れても壊れない
        let line1 =
            b"data: {\"choices\":[{\"delta\":{\"content\":\"\xe3\x81\x93\xe3\x82\x93\"}}]}\n\n";
        let split = 41; // `\xe3\x81` と `\x93` の間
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
    }

    #[test]
    fn strip_think_blocks_handles_closed_unclosed_partial_and_normal_lt() {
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
        // ストリーミング中の未閉じ `<think>`
        assert_eq!(strip_think_blocks("<think>まだ考え中"), "");
        assert_eq!(strip_think_blocks("本文<think>追加の思考"), "本文");
        // ストリーミング中の分割 `<thi`
        assert_eq!(strip_think_blocks("本文<thi"), "本文");
        // 通常の不等号は消さない
        assert_eq!(strip_think_blocks("1 < 2 なら真"), "1 < 2 なら真");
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
    fn session_persistence_roundtrip_and_corrupt_json_fallback() {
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

        save_store_to(&path, &store.file).unwrap();
        let loaded = load_store_from(&path);
        assert_eq!(loaded.sessions.len(), 1);
        assert_eq!(loaded.active_session_id.as_deref(), Some(s1.as_str()));
        assert_eq!(
            loaded.sessions[0].title,
            "歩荷くんの設計について教えてください"
        );
        assert_eq!(loaded.sessions[0].messages.len(), 2);
        assert_eq!(
            loaded.sessions[0].messages[1].content,
            "はい、お話ししましょう。"
        );
        assert_eq!(
            loaded.sessions[0].messages[1].model.as_deref(),
            Some("plamo-3-8b")
        );
        assert_eq!(loaded.sessions[0].messages[1].elapsed_ms, Some(420));

        // 破損 JSON はパニックせず空状態に倒れる
        std::fs::write(&path, b"{not valid json").unwrap();
        let recovered = load_store_from(&path);
        assert!(recovered.sessions.is_empty());
        assert!(recovered.active_session_id.is_none());
    }

    #[test]
    fn title_generation_and_session_lifecycle() {
        assert_eq!(generate_session_title("   "), DEFAULT_SESSION_TITLE);
        assert_eq!(
            generate_session_title("  一行目\n二行目  "),
            "一行目 二行目"
        );
        let long = "あ".repeat(30);
        let titled = generate_session_title(&long);
        assert_eq!(titled.chars().count(), MAX_SESSION_TITLE_CHARS + 1);
        assert!(titled.ends_with('…'));

        let mut store = BokkaChatStore::default();
        let s1 = store.create_session(100);
        let s2 = store.create_session(200);
        assert_eq!(store.sessions()[0].id, s2);
        assert_eq!(store.file.active_session_id.as_deref(), Some(s2.as_str()));
        assert!(store.select_session(&s1));
        assert_eq!(store.file.active_session_id.as_deref(), Some(s1.as_str()));
        assert!(store.delete_session(&s1));
        assert_eq!(store.sessions().len(), 1);
        assert_eq!(store.file.active_session_id.as_deref(), Some(s2.as_str()));
        assert!(store.delete_session(&s2));
        assert!(store.sessions().is_empty());
        assert!(store.file.active_session_id.is_none());
    }

    #[test]
    fn streaming_guards_isolate_session_switch_cancel_and_delete() {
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

        // s2 で新規ターンを始めると t1 は自動キャンセルされ、古い gen のチャンクは無視される
        let t2 = store.begin_turn("質問2", 130).unwrap();
        assert!(t1.cancel.load(Ordering::Acquire));
        assert!(!store.apply_stream_delta(t1.generation, &s1, "混入してはいけない"));
        assert!(!store.finish_generation(t1.generation, &s1, None, 999, None, 140));
        assert!(store.apply_stream_delta(t2.generation, &s2, "新しい回答"));

        // 進行中の s2 を削除するとキャンセルが立ち active_generation がクリアされる
        assert!(store.delete_session(&s2));
        assert!(t2.cancel.load(Ordering::Acquire));
        assert!(!store.is_generating());
    }
}
