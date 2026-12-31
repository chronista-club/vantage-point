//! Pure Rust conversation state machine (`ChatState`) for GPUI Agent Chat.
//!
//! Folds raw `serde_json::Value` `ConversationEvent` payloads (all 31+ variants from
//! `vendor/agent-chat/crates/protocol/src/event.rs` plus legacy aliases) into a structured
//! timeline, interactive request queue, subagent dock, step plan, and engine config view.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::thumb_cache::{
    ThumbCacheStore, ThumbReplayCursor, build_thumbnail_png, gpui_image_from_png,
    strip_codex_omitted_placeholders,
};
use crate::pane::{NewPanePrefs, PaneSlot};

/// Maximum attachment size per image (5 MiB, matching `vendor/agent-chat/packages/chat/src/images.tsx`).
pub const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;

/// Maximum number of images that can be attached to a single composer message.
pub const MAX_ATTACHED_IMAGES: usize = 10;

/// Engines that support mid-turn steer (`ConversationSubmit` while streaming), matching
/// `crates/vantage-point/src/conversation/acp_host.rs` and `ClaudeHost`.
pub const STEER_AGENTS: &[&str] = &["claude", "agy", "grok"];

/// Returns `true` if `agent` supports immediate mid-turn steer via `ConversationSubmit`.
#[must_use]
pub fn supports_steer(agent: &str) -> bool {
    STEER_AGENTS.contains(&agent)
}

/// 会話の分岐（`conversation_session_fork`）に対応する engine。daemon 側の判定と揃える。
#[must_use]
pub fn supports_fork(agent: &str) -> bool {
    agent == "agy"
}

/// Event kinds that close a turn and allow flushing the next queued follow-up message.
/// Intentionally excludes `question`, `permission_request`, `replay_start`, and `error`.
#[must_use]
pub fn is_turn_closing_for_followup(kind: &str) -> bool {
    matches!(kind, "turn_completed" | "engine_exited")
}

/// Maximum displayed characters for expanded tool input/output before truncation.
pub const MAX_TOOL_DISPLAY_CHARS: usize = 12_000;

/// Maximum chat items retained per session to bound memory on long sessions.
pub const MAX_CHAT_ITEMS: usize = 600;

/// 履歴を省いて再生した時の通知文。daemon の `conversation_pump.rs`（`replay_batch`）が送る文言と
/// 一致させる（ずれるとバナーの「+ 新しいセッション」が出なくなる）。
pub(crate) const TRUNCATED_HISTORY_NOTICE: &str =
    "会話が長いため、古い部分と長い出力の一部を省いて表示しています";

/// 履歴省略の通知か（バナーに「+ 新しいセッション」を出す判定）。
#[must_use]
pub(crate) fn is_truncated_history_notice(msg: &str) -> bool {
    msg == TRUNCATED_HISTORY_NOTICE
}

/// Internal sentinel for "Other" free-text choice in `ask_question` cards (never sent to engine).
pub const OTHER_LABEL: &str = "__vp_other__";

/// Tool names recognized as subagent runners (matching `chat-model.ts`).
pub const AGENT_TOOL_NAMES: &[&str] = &["Agent", "Task", "invoke_subagent", "Run invoke_subagent"];

/// Wire image payload matching `vendor/agent-chat/packages/chat/src/images.tsx::toWirePayload`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireImage {
    pub media_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub data: String,
    /// 画像以外のファイル。中身（`data`）は空で、送信の時に daemon が読む。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
}

/// Composer attachment awaiting submission. Images carry their bytes; other files carry `path`
/// (see [`super::attachments`]).
#[derive(Debug, Clone)]
pub struct AttachedImage {
    pub id: u64,
    pub filename: String,
    pub media_type: String,
    pub data_base64: String,
    pub bytes: usize,
    pub thumb_png: Option<Arc<[u8]>>,
    pub path: Option<PathBuf>,
    thumb_image: Option<Arc<gpui::Image>>,
}

impl PartialEq for AttachedImage {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.filename == other.filename
            && self.media_type == other.media_type
            && self.data_base64 == other.data_base64
            && self.bytes == other.bytes
            && self.path == other.path
    }
}

impl Eq for AttachedImage {}

impl AttachedImage {
    #[must_use]
    pub fn new(
        id: u64,
        filename: String,
        media_type: String,
        data_base64: String,
        bytes: usize,
        thumb_png: Option<Arc<[u8]>>,
    ) -> Self {
        let thumb_image = thumb_png.as_ref().map(gpui_image_from_png);
        Self {
            id,
            filename,
            media_type,
            data_base64,
            bytes,
            thumb_png,
            path: None,
            thumb_image,
        }
    }

    #[must_use]
    pub fn from_wire_image(id: u64, filename: String, wire: WireImage) -> Self {
        if let Some(path) = wire.path {
            let bytes = std::fs::metadata(&path).map_or(0, |meta| meta.len() as usize);
            return super::attachments::file_attachment(id, &path, wire.media_type, bytes);
        }
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&wire.data)
            .ok();
        let bytes = decoded
            .as_ref()
            .map_or_else(|| wire.data.len() * 3 / 4, Vec::len);
        let thumb_png = decoded.as_deref().and_then(build_thumbnail_png);
        Self::new(id, filename, wire.media_type, wire.data, bytes, thumb_png)
    }

    #[must_use]
    pub fn thumbnail(&self) -> Option<&Arc<gpui::Image>> {
        self.thumb_image.as_ref()
    }

    #[must_use]
    pub fn to_wire(&self) -> WireImage {
        WireImage {
            media_type: self.media_type.clone(),
            data: self.data_base64.clone(),
            path: self.path.clone(),
        }
    }

    #[must_use]
    pub fn to_wire_json(&self) -> Value {
        serde_json::to_value(self.to_wire()).unwrap_or_default()
    }
}

/// Pure Rust RFC 4648 standard Base64 encoder (zero external crate dependencies).
#[must_use]
pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Returns `true` if `media_type` is one of the 4 supported wire image formats.
#[must_use]
pub fn is_supported_image_media_type(media_type: &str) -> bool {
    matches!(
        media_type,
        "image/png" | "image/jpeg" | "image/webp" | "image/gif"
    )
}

/// Resolve supported image MIME type from a file extension.
#[must_use]
pub fn media_type_for_path(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        _ => None,
    }
}

/// Validate and base64-encode raw image bytes (e.g. from clipboard or file) with 5 MiB limit enforcement.
pub fn read_attached_image_from_bytes(
    id: u64,
    filename: String,
    media_type: &str,
    bytes: &[u8],
) -> Result<AttachedImage, String> {
    if !is_supported_image_media_type(media_type) {
        return Err("対応していない画像形式です（PNG / JPEG / WebP / GIF のみ）".to_string());
    }
    if bytes.is_empty() {
        return Err("画像データが空です".to_string());
    }
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(format!(
            "画像サイズが上限（5 MB）を超えています（{:.1} MB）",
            bytes.len() as f64 / (1024.0 * 1024.0)
        ));
    }
    let thumb_png = build_thumbnail_png(bytes);
    Ok(AttachedImage::new(
        id,
        filename,
        media_type.to_string(),
        base64_encode(bytes),
        bytes.len(),
        thumb_png,
    ))
}

/// Load and base64-encode a local image file with 5 MiB limit enforcement.
pub fn read_attached_image(id: u64, path: &Path) -> Result<AttachedImage, String> {
    let media_type = media_type_for_path(path)
        .ok_or_else(|| "対応していない画像形式です（PNG / JPEG / WebP / GIF のみ）".to_string())?;
    let meta =
        std::fs::metadata(path).map_err(|e| format!("画像ファイルの確認に失敗しました: {e}"))?;
    if !meta.is_file() {
        return Err("通常ファイルではありません".to_string());
    }
    if meta.len() > MAX_IMAGE_BYTES as u64 {
        return Err(format!(
            "画像サイズが上限（5 MB）を超えています（{:.1} MB）",
            meta.len() as f64 / (1024.0 * 1024.0)
        ));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("画像の読み込みに失敗しました: {e}"))?;
    let filename = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("image")
        .to_string();
    read_attached_image_from_bytes(id, filename, media_type, &bytes)
}

/// Format a byte size compactly for attachment chips.
#[must_use]
pub fn format_bytes(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Clamp display text cleanly on a UTF-8 char boundary.
#[must_use]
pub fn clamp_display_text(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}\n…（長文のため省略しました）")
    } else {
        prefix
    }
}

/// Extract a compact first-line summary capped to `max_chars`.
#[must_use]
pub fn head_line(text: &str, max_chars: usize) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    let mut chars = line.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

/// Normalize any text (including multi-line strings with `\r`, `\n`, tabs, and repeated
/// whitespace) into a single clean line and clamp it to at most `max_chars` Unicode scalar values
/// (appending `…` when truncated).
///
/// Invariants:
/// - Output never contains `\n`, `\r`, or `\t`.
/// - `output.chars().count() <= max_chars`.
/// - Returns `""` when `max_chars == 0` or `text` is blank.
#[must_use]
pub fn format_one_liner(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }

    // Stream at most `max_chars + 1` normalized characters so large thinking/tool
    // payloads stay O(max_chars) per render frame.
    let mut out = String::new();
    let mut count = 0usize;
    let mut truncated = false;

    'words: for word in text.split_whitespace() {
        if count > 0 {
            if count == max_chars {
                truncated = true;
                break;
            }
            out.push(' ');
            count += 1;
        }
        for ch in word.chars() {
            if count == max_chars {
                truncated = true;
                break 'words;
            }
            out.push(ch);
            count += 1;
        }
    }

    if !truncated {
        return out;
    }
    if max_chars == 1 {
        return "…".to_string();
    }

    // Drop the last character so appending `…` keeps `chars().count() <= max_chars`.
    out.pop();
    while out.ends_with(' ') {
        out.pop();
    }
    out.push('…');
    out
}

fn first_non_empty_line(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
}

/// Shorten a file path to its last two segments (matching `chatview.tsx::shortenPath`).
#[must_use]
pub fn shorten_path(path: &str) -> String {
    let segs: Vec<&str> = path.split(['/', '\\']).filter(|s| !s.is_empty()).collect();
    if segs.len() <= 2 {
        segs.join("/")
    } else {
        segs[segs.len() - 2..].join("/")
    }
}

/// Derive a 1-line summary for a tool call capped to 80 characters
/// (matching `chatview.tsx::toolOneLiner`).
#[must_use]
pub fn tool_one_liner(name: &str, input: &Value) -> Option<String> {
    tool_one_liner_with_max(name, input, 80)
}

/// Derive a 1-line summary for a tool call capped to `max_chars` characters.
#[must_use]
pub fn tool_one_liner_with_max(name: &str, input: &Value, max_chars: usize) -> Option<String> {
    if max_chars == 0 {
        return None;
    }
    let clamp_first_line = |s: &str| {
        let formatted = format_one_liner(first_non_empty_line(s), max_chars);
        (!formatted.is_empty()).then_some(formatted)
    };
    if let Some(s) = input.as_str() {
        return clamp_first_line(s);
    }
    let obj = input.as_object()?;
    let str_field = |key: &str| -> Option<String> {
        obj.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    match name {
        "Bash" | "run_command" => str_field("description")
            .or_else(|| str_field("command"))
            .or_else(|| str_field("CommandLine"))
            .and_then(|s| clamp_first_line(&s)),
        "Edit" | "Write" | "Read" | "read_file" | "write_file" | "edit_file" => {
            str_field("file_path")
                .or_else(|| str_field("Path"))
                .map(|p| format_one_liner(&shorten_path(&p), max_chars))
                .filter(|s| !s.is_empty())
        }
        "NotebookEdit" => str_field("notebook_path")
            .or_else(|| str_field("file_path"))
            .map(|p| format_one_liner(&shorten_path(&p), max_chars))
            .filter(|s| !s.is_empty()),
        "Grep" | "Glob" => str_field("pattern").and_then(|s| clamp_first_line(&s)),
        "Agent" | "Task" => str_field("description")
            .or_else(|| str_field("prompt"))
            .and_then(|s| clamp_first_line(&s)),
        "invoke_subagent" | "Run invoke_subagent" => str_field("Role")
            .or_else(|| str_field("TypeName"))
            .or_else(|| str_field("Prompt"))
            .and_then(|s| clamp_first_line(&s)),
        "Skill" => str_field("skill").and_then(|s| clamp_first_line(&s)),
        "WebFetch" => str_field("url").and_then(|s| clamp_first_line(&s)),
        "WebSearch" => str_field("query").and_then(|s| clamp_first_line(&s)),
        _ => {
            // Deterministic key order regardless of serde_json preserve_order feature.
            let mut keys: Vec<&String> = obj.keys().collect();
            keys.sort();
            for key in keys {
                if let Some(s) = obj.get(key).and_then(Value::as_str)
                    && let Some(formatted) = clamp_first_line(s)
                {
                    return Some(formatted);
                }
            }
            None
        }
    }
}

/// Resolve selected labels + free-text "Other" input into the final answer string
/// (matching `chatview.tsx::resolveAnswer` 1:1).
#[must_use]
pub fn resolve_answer(labels: &[String], other_text: &str, multi_select: bool) -> String {
    let kept: Vec<&str> = labels
        .iter()
        .map(|label| {
            if label == OTHER_LABEL {
                other_text.trim()
            } else {
                label.as_str()
            }
        })
        .filter(|s| !s.is_empty())
        .collect();
    if multi_select {
        kept.join(", ")
    } else {
        kept.first().copied().unwrap_or("").to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub label: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionSpec {
    pub question: String,
    #[serde(default)]
    pub header: String,
    #[serde(default)]
    pub options: Vec<QuestionOption>,
    #[serde(default, alias = "multiSelect", alias = "is_multi_select")]
    pub multi_select: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanEntry {
    pub content: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub active_form: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentEntry {
    pub role: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SubagentTaskView {
    pub task_id: String,
    pub status: String,
    pub description: Option<String>,
    pub subagent_type: Option<String>,
    pub backgrounded: Option<bool>,
    pub last_tool_name: Option<String>,
    pub total_tokens: Option<u64>,
    pub tool_uses: Option<u64>,
    pub duration_ms: Option<u64>,
    pub summary: Option<String>,
}

impl SubagentTaskView {
    #[must_use]
    pub fn summary_line(&self) -> String {
        let mut parts = Vec::new();
        if let Some(t) = self.subagent_type.as_deref().filter(|s| !s.is_empty()) {
            parts.push(t.to_string());
        }
        if let Some(d) = self.description.as_deref().filter(|s| !s.is_empty()) {
            parts.push(head_line(d, 60));
        }
        if let Some(tool) = self.last_tool_name.as_deref().filter(|s| !s.is_empty()) {
            parts.push(tool.to_string());
        }
        if let Some(n) = self.tool_uses {
            parts.push(format!("{n} tool{}", if n == 1 { "" } else { "s" }));
        }
        if let Some(tok) = self.total_tokens {
            let formatted = if tok >= 1000 {
                format!("{:.1}k tok", tok as f64 / 1000.0)
            } else {
                format!("{tok} tok")
            };
            parts.push(formatted);
        }
        if let Some(ms) = self.duration_ms {
            let sec = ms as f64 / 1000.0;
            let formatted = if sec < 60.0 {
                format!("{sec:.1}s")
            } else {
                let total = sec.round() as u64;
                format!("{}m {}s", total / 60, total % 60)
            };
            parts.push(formatted);
        }
        if self.backgrounded == Some(true) {
            parts.push("background".to_string());
        }
        parts.join(" · ")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningSubagent {
    pub call_id: String,
    pub title: String,
    pub task: Option<SubagentTaskView>,
}

/// Subagents タブの表示範囲。既定は稼働中のみ（mako 裁定 2026-12-13）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SubagentListFilter {
    #[default]
    Running,
    History,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentRunStatus {
    Running,
    Completed,
    Error,
    /// turn 中断などで閉じられた（完了報告なし）
    Stopped,
}

impl SubagentRunStatus {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Running => "Running",
            Self::Completed => "Completed",
            Self::Error => "Error",
            Self::Stopped => "Stopped",
        }
    }
}

/// Subagents タブの 1 カード分。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentOverview {
    pub call_id: String,
    pub title: String,
    pub subagent_type: Option<String>,
    pub status: SubagentRunStatus,
    pub task: Option<SubagentTaskView>,
    pub log: Vec<SubagentEntry>,
}

/// subagent tool の状態判定（calculation）。Running の条件は旧 `running_subagents` と同一。
fn subagent_run_status(
    name: &str,
    done: bool,
    error: bool,
    task: Option<&SubagentTaskView>,
    interrupted: bool,
    is_streaming: bool,
) -> SubagentRunStatus {
    if !interrupted {
        let bg = task.and_then(|t| t.backgrounded) == Some(true);
        let running = match task {
            Some(t) => t.status == "running" && (bg || (!done && is_streaming)),
            None => AGENT_TOOL_NAMES.contains(&name) && !done && is_streaming,
        };
        if running {
            return SubagentRunStatus::Running;
        }
    }
    let task_failed = task.is_some_and(|t| matches!(t.status.as_str(), "failed" | "error"));
    // background 起動は即 tool result が返る（done == true）ので、停止系 status は done より先に見る
    let task_stopped =
        task.is_some_and(|t| matches!(t.status.as_str(), "killed" | "stopped" | "cancelled"));
    if error || task_failed {
        SubagentRunStatus::Error
    } else if interrupted || task_stopped {
        SubagentRunStatus::Stopped
    } else if done || task.is_some_and(|t| t.status == "completed") {
        SubagentRunStatus::Completed
    } else {
        SubagentRunStatus::Stopped
    }
}

/// subagent の表示タイトル（description → Role → task.description → TypeName → tool 名）。
fn subagent_title(name: &str, input: &Value, task: Option<&SubagentTaskView>) -> String {
    let input_str = |key: &str| -> Option<String> {
        input
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    input_str("description")
        .or_else(|| input_str("Role"))
        .or_else(|| {
            task.and_then(|t| t.description.clone())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| input_str("TypeName"))
        .unwrap_or_else(|| name.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptDecision {
    Allow,
    AllowSession,
    Deny,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PermissionPrompt {
    pub tool_name: String,
    pub input: Value,
    pub display_name: Option<String>,
    pub description: Option<String>,
    pub can_allow_session: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexQuestion {
    pub id: String,
    #[serde(default)]
    pub header: String,
    pub question: String,
    #[serde(default)]
    pub options: Vec<QuestionOption>,
    #[serde(default, alias = "isSecret")]
    pub is_secret: bool,
    #[serde(default, alias = "isOther")]
    pub is_other: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexElicitationOption {
    pub value: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexElicitationField {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub options: Vec<CodexElicitationOption>,
    #[serde(default)]
    pub default_value: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexElicitation {
    #[serde(default)]
    pub server_name: String,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub fields: Vec<CodexElicitationField>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexInteraction {
    #[serde(default)]
    pub elicitation: Option<CodexElicitation>,
    #[serde(default)]
    pub cancel_on_deny: Option<bool>,
    #[serde(default)]
    pub item_id: Option<String>,
    pub request_id: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub details: String,
    #[serde(default)]
    pub questions: Vec<CodexQuestion>,
    #[serde(default)]
    pub blocking: bool,
    #[serde(default = "default_true")]
    pub can_accept: bool,
    #[serde(default)]
    pub can_remember: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodexInteractionState {
    pub requests: Vec<CodexInteraction>,
    pub sending: HashSet<String>,
    pub errors: HashMap<String, String>,
    pub drafts: HashMap<String, BTreeMap<String, String>>,
}

impl CodexInteractionState {
    pub fn begin_response(&mut self, request_id: &str) -> bool {
        if !self.requests.iter().any(|r| r.request_id == request_id)
            || self.sending.contains(request_id)
        {
            return false;
        }
        self.sending.insert(request_id.to_string());
        self.errors.remove(request_id);
        true
    }

    pub fn set_draft(&mut self, request_id: &str, key: &str, value: String) {
        self.drafts
            .entry(request_id.to_string())
            .or_default()
            .insert(key.to_string(), value);
    }

    #[must_use]
    pub fn draft_for(&self, request_id: &str) -> BTreeMap<String, String> {
        self.drafts.get(request_id).cloned().unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexQueuedInput {
    pub id: String,
    #[serde(default)]
    pub client_id: String,
    pub text: String,
    #[serde(default)]
    pub editable: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexQueueView {
    #[serde(default)]
    pub thread_id: String,
    #[serde(default)]
    pub turn_id: Option<String>,
    #[serde(default)]
    pub ready: bool,
    #[serde(default)]
    pub items: Vec<CodexQueuedInput>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexModel {
    pub model: String,
    pub label: String,
    #[serde(default)]
    pub efforts: Vec<String>,
    #[serde(default)]
    pub default_effort: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexSelection {
    pub model: String,
    pub effort: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexPermissionChoice {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub disabled_reason: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexRuntime {
    #[serde(default)]
    pub approval: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub reviewer: Option<String>,
    #[serde(default)]
    pub preset: Option<String>,
    #[serde(default)]
    pub sandbox: String,
    #[serde(default)]
    pub network_access: Option<bool>,
    #[serde(default)]
    pub writable_roots: Vec<String>,
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexConfigView {
    #[serde(default)]
    pub models: Vec<CodexModel>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub selection: Option<CodexSelection>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub runtime: Option<Box<CodexRuntime>>,
    #[serde(default)]
    pub permission_choices: Option<Vec<CodexPermissionChoice>>,
}

impl CodexConfigView {
    /// Resolve the active Codex permission choice ID from `runtime.preset` or `runtime.profile`
    /// (`Codex` does not emit `permission_mode` events).
    #[must_use]
    pub fn current_permission_choice_id(&self) -> Option<&str> {
        let rt = self.runtime.as_deref()?;
        if let Some(preset) = rt.preset.as_deref().filter(|s| !s.is_empty()) {
            return Some(preset);
        }
        match rt.profile.as_deref() {
            Some(":read-only") => Some("read-only"),
            Some(":workspace") => {
                if rt.reviewer.as_deref() == Some("auto_review") {
                    Some("auto-review")
                } else {
                    Some("standard")
                }
            }
            Some(":danger-full-access") => Some("full-access"),
            Some(other) if !other.is_empty() => Some(other),
            _ => None,
        }
    }
}

/// Evaluate MCP elicitation form fields into `(answers, can_submit)`.
/// Optional unentered fields (empty string) are omitted so JSON Schema validation
/// (`format`, `minLength`, `enum`) on the daemon does not reject `""`.
#[must_use]
pub fn evaluate_mcp_elicitation(
    elic: &CodexElicitation,
    drafts: &BTreeMap<String, String>,
    can_accept: bool,
) -> (BTreeMap<String, String>, bool) {
    let mut answers = BTreeMap::new();
    let mut can_submit = can_accept;
    if elic.url.is_some() {
        can_submit &= drafts.get("url-complete").map(String::as_str) == Some("true");
    }
    for field in &elic.fields {
        let cur_val = drafts
            .get(&field.id)
            .cloned()
            .or_else(|| field.default_value.clone())
            .unwrap_or_default();
        if field.required && cur_val.trim().is_empty() {
            can_submit = false;
        }
        if field.required || !cur_val.is_empty() {
            answers.insert(field.id.clone(), cur_val);
        }
    }
    (answers, can_submit)
}

/// ACP dynamic configuration option mirrored from `crates/vantage-point/src/conversation/acp_config.rs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpConfigChoice {
    pub value: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpConfigOption {
    pub id: String,
    pub name: String,
    pub current_value: String,
    #[serde(default)]
    pub choices: Vec<AcpConfigChoice>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpConfigNotice {
    pub message: String,
    #[serde(default)]
    pub occurred_at_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpConfigView {
    #[serde(default)]
    pub options: Vec<AcpConfigOption>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub notice: Option<AcpConfigNotice>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmissionStatus {
    Sending,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Submission {
    pub id: String,
    pub text: String,
    pub images: Vec<WireImage>,
    pub status: SubmissionStatus,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnconfirmedCodexInput {
    pub id: String,
    pub text: String,
    pub images: Vec<WireImage>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ChatItem {
    User {
        id: u64,
        text: String,
        submission_id: Option<String>,
        client_id: Option<String>,
        /// この発話の直前までファイルを戻せる時の id（Claude）。
        checkpoint: Option<String>,
        image_count: usize,
        images: Vec<WireImage>,
        thumbnails: Vec<Arc<gpui::Image>>,
    },
    Assistant {
        id: u64,
        text: String,
        sealed: bool,
        /// engine 側の応答の id（`message_anchor`）。会話を分岐する起点に使う。
        anchor: Option<String>,
        codex_item_id: Option<String>,
        codex_questions: Vec<CodexQuestion>,
    },
    Thinking {
        id: u64,
        text: String,
    },
    Tool {
        id: u64,
        call_id: String,
        name: String,
        done: bool,
        error: bool,
        input: Value,
        result: Option<String>,
        subagent: Vec<SubagentEntry>,
        task: Option<SubagentTaskView>,
        interrupted: bool,
    },
    Prompt {
        id: u64,
        request_id: String,
        questions: Vec<QuestionSpec>,
        answered: bool,
        answers: BTreeMap<String, String>,
        permission: Option<PermissionPrompt>,
        decision: Option<PromptDecision>,
        expired: bool,
    },
    Error {
        id: u64,
        message: String,
    },
}

impl ChatItem {
    #[must_use]
    pub const fn item_id(&self) -> u64 {
        match self {
            Self::User { id, .. }
            | Self::Assistant { id, .. }
            | Self::Thinking { id, .. }
            | Self::Tool { id, .. }
            | Self::Prompt { id, .. }
            | Self::Error { id, .. } => *id,
        }
    }

    #[must_use]
    pub const fn is_activity(&self) -> bool {
        matches!(self, Self::Thinking { .. } | Self::Tool { .. })
    }
}

/// Timeline grouping role for consecutive Thinking/Tool activity runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivitySegment {
    Single(usize),
    Group { indices: Vec<usize> },
}

impl ActivitySegment {
    /// この区切りの最後の item の位置。
    #[must_use]
    pub fn last_index(&self) -> usize {
        match self {
            Self::Single(idx) => *idx,
            Self::Group { indices } => indices.last().copied().unwrap_or_default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivitySummary {
    pub running: bool,
    pub done_tools: usize,
    pub total_tools: usize,
    pub agents: usize,
    /// `error == true` だったツールの件数。
    pub error_tools: usize,
    /// グループ内の最後のツールが `error == true` か（ツール 0 件なら `false`）。
    pub last_tool_error: bool,
    pub liner: Option<String>,
}

/// Partition `items` into standalone items and grouped Thinking/Tool activity trees.
#[must_use]
pub fn segment_timeline(items: &[ChatItem]) -> Vec<ActivitySegment> {
    let mut segments = Vec::new();
    let mut i = 0;
    while i < items.len() {
        if !items[i].is_activity() {
            segments.push(ActivitySegment::Single(i));
            i += 1;
            continue;
        }
        let start = i;
        let mut has_tool = false;
        while i < items.len() && items[i].is_activity() {
            if matches!(items[i], ChatItem::Tool { .. }) {
                has_tool = true;
            }
            i += 1;
        }
        let len = i - start;
        if len >= 2 && has_tool {
            segments.push(ActivitySegment::Group {
                indices: (start..i).collect(),
            });
        } else {
            for idx in start..i {
                segments.push(ActivitySegment::Single(idx));
            }
        }
    }
    segments
}

/// Summarize an activity group for collapsed display (capped to `DEFAULT_CHAT_ACTIVITY_MAX_CHARS`).
#[must_use]
pub fn summarize_activity_group(
    items: &[ChatItem],
    indices: &[usize],
    tail_streaming: bool,
) -> ActivitySummary {
    summarize_activity_group_with_max(
        items,
        indices,
        tail_streaming,
        crate::ui::editor_host::DEFAULT_CHAT_ACTIVITY_MAX_CHARS,
    )
}

/// Summarize an activity group for collapsed display with a caller-configured `max_chars` limit.
#[must_use]
pub fn summarize_activity_group_with_max(
    items: &[ChatItem],
    indices: &[usize],
    tail_streaming: bool,
    max_chars: usize,
) -> ActivitySummary {
    let mut done_tools = 0;
    let mut total_tools = 0;
    let mut agents = 0;
    let mut error_tools = 0;
    let mut last_tool_error = false;
    let mut active_liner = None;
    let mut last_tool_liner = None;

    for &idx in indices {
        if let Some(ChatItem::Tool {
            name,
            done,
            error,
            input,
            ..
        }) = items.get(idx)
        {
            total_tools += 1;
            let liner = tool_one_liner_with_max(name, input, max_chars)
                .unwrap_or_else(|| format_one_liner(name, max_chars));
            if *done {
                done_tools += 1;
            } else {
                active_liner = Some(liner.clone());
            }
            if *error {
                error_tools += 1;
            }
            last_tool_error = *error;
            if AGENT_TOOL_NAMES.contains(&name.as_str()) {
                agents += 1;
            }
            last_tool_liner = Some(liner);
        }
    }

    let running = done_tools < total_tools || tail_streaming;
    let liner = if running {
        active_liner.or_else(|| {
            indices.last().and_then(|&idx| match items.get(idx) {
                Some(ChatItem::Thinking { text, .. }) => Some(format_one_liner(text, max_chars)),
                Some(ChatItem::Tool { name, input, .. }) => Some(
                    tool_one_liner_with_max(name, input, max_chars)
                        .unwrap_or_else(|| format_one_liner(name, max_chars)),
                ),
                _ => None,
            })
        })
    } else {
        last_tool_liner
    };

    ActivitySummary {
        running,
        done_tools,
        total_tools,
        agents,
        error_tools,
        last_tool_error,
        liner,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversationStatusKind {
    Idle,
    Streaming,
    Thinking,
    Tool,
    Awaiting,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationStatus {
    pub kind: ConversationStatusKind,
    pub label: String,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingFollowup {
    pub id: u64,
    pub text: String,
    pub images: Vec<AttachedImage>,
}

/// Snapshot of a Codex `steer` / `add` input kept until server ack so a rejected RPC
/// (e.g. turn-end race or `queue_busy`) never loses the user's text or attached images.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingCodexInputDraft {
    pub request_id: String,
    pub text: String,
    pub images: Vec<AttachedImage>,
}

/// Composer operating mode derived from the active session's agent and streaming/queue state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerMode {
    /// Idle (not streaming, no active Codex turn): single primary "送信" button.
    Idle,
    /// Steer-capable engine (`claude` / `agy` / `grok`) mid-turn:
    /// "停止" / "応答後に送信" / "今すぐ送信".
    SteerStreaming,
    /// Codex mid-turn (`is_streaming || codex_queue.turn_id.is_some()`):
    /// "停止" / "応答後に送信" (`add`) / "今すぐ送信" (`steer`).
    CodexStreaming,
    /// Non-steer engine (`opencode`, `muse`, `vpcode`, etc.) mid-turn:
    /// "停止" / "応答後に送信".
    QueueOnlyStreaming,
}

/// User intent when invoking submission from the composer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitIntent {
    /// Primary submit (`Enter`, "送信", or "今すぐ送信").
    Primary,
    /// Explicit "応答後に送信" button click (or `Alt+Enter`).
    QueueAfterTurn,
}

/// Pure routing decision for a composer submission attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposerDispatch {
    /// Submission is temporarily blocked (in-flight `Sending`, Codex RPC busy, or Codex steer unavailable).
    Blocked,
    /// Immediately dispatch `ConversationSubmit` (idle send or mid-turn steer for claude/agy/grok).
    SubmitNow,
    /// Enqueue into client-side `pending_followups` to flush after `turn_completed` / `engine_exited`.
    EnqueueFollowup,
    /// Send Codex native mid-turn steer (`{ kind: "steer", ... }`).
    CodexSteer { thread_id: String, turn_id: String },
    /// Send Codex native queue add (`{ kind: "add", ... }`).
    CodexQueueAdd { thread_id: String },
}

/// Derive the active composer button layout and key semantics for `(agent, chat)`.
#[must_use]
pub fn resolve_composer_mode(agent: &str, chat: &ChatState) -> ComposerMode {
    let codex_turn_active = agent == "codex"
        && (chat.is_streaming
            || chat
                .codex_queue
                .as_ref()
                .is_some_and(|q| q.turn_id.as_deref().is_some_and(|t| !t.is_empty())));
    if codex_turn_active {
        return ComposerMode::CodexStreaming;
    }
    if chat.is_streaming {
        if supports_steer(agent) {
            return ComposerMode::SteerStreaming;
        }
        return ComposerMode::QueueOnlyStreaming;
    }
    ComposerMode::Idle
}

/// Determine how a composer submission should be dispatched for `(agent, chat, intent)`.
#[must_use]
pub fn decide_composer_dispatch(
    agent: &str,
    chat: &ChatState,
    intent: SubmitIntent,
) -> ComposerDispatch {
    let sending = chat
        .submission
        .as_ref()
        .is_some_and(|s| s.status == SubmissionStatus::Sending);
    let codex_busy = chat.codex_input_request.is_some();

    match resolve_composer_mode(agent, chat) {
        ComposerMode::Idle => {
            if sending || codex_busy {
                ComposerDispatch::Blocked
            } else {
                ComposerDispatch::SubmitNow
            }
        }
        ComposerMode::SteerStreaming => match intent {
            SubmitIntent::Primary => {
                if sending {
                    ComposerDispatch::Blocked
                } else {
                    ComposerDispatch::SubmitNow
                }
            }
            SubmitIntent::QueueAfterTurn => ComposerDispatch::EnqueueFollowup,
        },
        ComposerMode::CodexStreaming => {
            if sending || codex_busy {
                return ComposerDispatch::Blocked;
            }
            let Some(q) = chat
                .codex_queue
                .as_ref()
                .filter(|q| q.ready && !q.thread_id.is_empty())
            else {
                return ComposerDispatch::Blocked;
            };
            match intent {
                SubmitIntent::Primary => match q.turn_id.as_deref().filter(|t| !t.is_empty()) {
                    Some(turn_id) => ComposerDispatch::CodexSteer {
                        thread_id: q.thread_id.clone(),
                        turn_id: turn_id.to_string(),
                    },
                    None => ComposerDispatch::Blocked,
                },
                SubmitIntent::QueueAfterTurn => ComposerDispatch::CodexQueueAdd {
                    thread_id: q.thread_id.clone(),
                },
            }
        }
        ComposerMode::QueueOnlyStreaming => ComposerDispatch::EnqueueFollowup,
    }
}

#[derive(Debug, Clone)]
struct BoundThumbCache {
    store: ThumbCacheStore,
    lane: String,
    session_key: u32,
}

#[derive(Debug, Clone)]
struct PendingClientThumbnails {
    client_id: String,
    text_trimmed: String,
    image_count: usize,
    thumbnails: Vec<Arc<gpui::Image>>,
}

/// turn の token の内訳。engine が報告した項目だけを持つ。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
pub struct TurnUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub thought_tokens: Option<u64>,
    pub cached_read_tokens: Option<u64>,
}

/// Context の内訳の 1 行（daemon の `ContextCategory`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
pub struct ContextCategory {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    pub tokens: u64,
    #[serde(default)]
    pub kind: String,
}

#[derive(Debug, Clone)]
struct QueuedCodexSubmission {
    client_id: String,
    text_trimmed: String,
    image_count: usize,
    thumb_pngs: Vec<Option<Arc<[u8]>>>,
    thumbnails: Vec<Arc<gpui::Image>>,
}

/// Complete per-`(lane, session)` pure Rust conversation state machine.
#[derive(Debug, Clone, Default)]
pub struct ChatState {
    pub items: Vec<ChatItem>,
    next_item_id: u64,
    /// 次に来る応答の id（`message_anchor` は本文の前に届く）。
    pending_anchor: Option<String>,
    /// 前のターンで結果が届かなかったツールを、新しい活動として拾わないための境界。
    last_closed_item: u64,
    pub header_model: Option<String>,
    pub header_session_id: Option<String>,
    pub permission_mode: Option<String>,
    pub slash_commands: Vec<String>,
    pub command_docs: HashMap<String, String>,
    pub plan: Vec<PlanEntry>,
    pub is_streaming: bool,
    pub cost_usd: Option<f64>,
    pub context_tokens: Option<u64>,
    pub context_window: Option<u64>,
    /// 直近の turn の token の内訳（engine が報告した時だけ）。
    pub turn_usage: Option<TurnUsage>,
    /// Context の内訳（engine が報告した時だけ）。
    pub context_breakdown: Vec<ContextCategory>,
    pub now_line: Option<String>,
    /// Claude の今だけの状態（状態行・背景の shell）。
    pub claude_live: super::claude_tasks::ClaudeLive,
    /// Claude の中で順番を待っている発話。
    pub(super) claude_queue: super::claude_queue::ClaudeQueue,
    /// 発話の前までファイルを戻す操作の確認と結果。
    pub(super) claude_rewind: super::claude_rewind::ClaudeRewind,
    /// Claude が出した次の発話の候補。出してよいかは [`Self::offered_suggestion`] が決める。
    prompt_suggestion: Option<String>,
    pub replaying: bool,
    /// Monotonic counter incremented each time a bulk history load completes
    /// (`replay_end` or `codex_history`), used by the UI to snap to bottom
    /// unless the user is reading history.
    pub history_load_seq: u64,
    /// Monotonic counter incremented on every timeline/dock content mutation
    /// (messages, chunks, parallel tool updates, merged subagent text, Codex
    /// interactions/queue, notices, plan, submissions), used for auto-scroll.
    pub content_rev: u64,
    pub notice_replay_active: bool,
    pub replay_notices: Vec<String>,
    pub live_notices: Vec<String>,
    pub submission: Option<Submission>,
    pub pending_followups: Vec<PendingFollowup>,
    next_followup_id: u64,
    /// Armed strictly on live `turn_completed` or `engine_exited` events so `question`,
    /// `permission_request`, `replay_start`, and `error` never prematurely flush the queue.
    pub followup_flush_armed: bool,
    pub interrupt_requested: bool,
    pub last_event: Option<String>,
    pub codex_queue: Option<CodexQueueView>,
    pub codex_config: Option<CodexConfigView>,
    pub codex_interactions: CodexInteractionState,
    pub history_truncated: bool,
    pub history_thread_id: Option<String>,
    pub unconfirmed_codex_inputs: Vec<UnconfirmedCodexInput>,
    pub codex_settings_request: Option<String>,
    pub codex_settings_error: Option<String>,
    pub codex_input_request: Option<String>,
    pub codex_input_error: Option<String>,
    pub pending_codex_input: Option<PendingCodexInputDraft>,
    pub failed_codex_input: Option<PendingCodexInputDraft>,
    pub mcp_statuses: BTreeMap<String, String>,
    thumb_cache: Option<BoundThumbCache>,
    replay_thumb_cursor: Option<ThumbReplayCursor>,
    pending_client_thumbnails: Vec<PendingClientThumbnails>,
    queued_codex_submissions: Vec<QueuedCodexSubmission>,
    pending_codex_client_id: Option<String>,
    pending_codex_delete_client_id: Option<String>,
}

impl ChatState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Construct a [`ChatState`] bound to a [`ThumbCacheStore`] for `(lane, session_key)`.
    #[must_use]
    pub fn with_thumb_cache(
        store: ThumbCacheStore,
        lane: impl Into<String>,
        session_key: u32,
    ) -> Self {
        Self {
            thumb_cache: Some(BoundThumbCache {
                store,
                lane: lane.into(),
                session_key,
            }),
            ..Self::default()
        }
    }

    /// Bind `(store, lane, session_key)` if not already bound, and retroactively reconcile any
    /// initial replay `ChatItem::User` items that arrived before binding.
    pub fn ensure_thumb_cache_bound(
        &mut self,
        store: &ThumbCacheStore,
        lane: &str,
        session_key: u32,
    ) {
        let already_bound = self.thumb_cache.as_ref().is_some_and(|b| {
            b.lane == lane
                && b.session_key == session_key
                && b.store.base_dir() == store.base_dir()
                && b.store.boot_id() == store.boot_id()
        });
        if already_bound {
            return;
        }
        self.thumb_cache = Some(BoundThumbCache {
            store: store.clone(),
            lane: lane.to_string(),
            session_key,
        });
        if !self.replaying && self.history_load_seq == 0 {
            return;
        }
        let mut cursor = store.begin_replay(lane, session_key);
        let mut changed = false;
        for item in &mut self.items {
            if let ChatItem::User {
                text,
                submission_id: None,
                client_id,
                image_count,
                thumbnails,
                ..
            } = item
                && thumbnails.is_empty()
                && let Some(restored) = cursor.match_next(text, client_id.as_deref(), store)
            {
                let (stripped, placeholder_count) = strip_codex_omitted_placeholders(text);
                *image_count = (*image_count)
                    .max(restored.image_count)
                    .max(placeholder_count);
                if !restored.thumbnails.is_empty() && placeholder_count > 0 {
                    *text = stripped.to_string();
                }
                *thumbnails = restored.thumbnails;
                changed = true;
            }
        }
        self.replay_thumb_cursor = self.replaying.then_some(cursor);
        if changed {
            self.bump_content_rev();
        }
    }

    /// Attach downscaled GPUI thumbnails to an optimistic `ChatItem::User` matching `request_id`.
    pub fn set_submission_thumbnails(
        &mut self,
        request_id: &str,
        thumbnails: Vec<Arc<gpui::Image>>,
    ) {
        if request_id.is_empty() || thumbnails.is_empty() {
            return;
        }
        if let Some(ChatItem::User {
            thumbnails: dst, ..
        }) = self.items.iter_mut().rev().find(|item| {
            matches!(
                item,
                ChatItem::User {
                    submission_id,
                    client_id,
                    ..
                } if submission_id.as_deref() == Some(request_id)
                    || client_id.as_deref() == Some(request_id)
            )
        }) {
            *dst = thumbnails;
            self.bump_content_rev();
        }
    }

    /// Register thumbnails for a Codex mid-turn `steer` / `add` action (which does not create an
    /// optimistic `ChatItem::User` via `begin_submission`) so the echoed `user_message` receives them.
    pub fn register_pending_client_thumbnails(
        &mut self,
        client_id: String,
        text: &str,
        image_count: usize,
        thumbnails: Vec<Arc<gpui::Image>>,
    ) {
        self.pending_codex_client_id = Some(client_id.clone());
        if image_count == 0 {
            return;
        }
        const MAX_PENDING_CLIENT_THUMBS: usize = 32;
        if self.pending_client_thumbnails.len() >= MAX_PENDING_CLIENT_THUMBS {
            self.pending_client_thumbnails.remove(0);
        }
        self.pending_client_thumbnails
            .push(PendingClientThumbnails {
                client_id,
                text_trimmed: text.trim().to_string(),
                image_count,
                thumbnails,
            });
    }

    /// Record thumbnails for a `CodexQueueAdd` item in memory until Codex confirms execution
    /// (via `codex_history`'s `user_message_ids` or live `user_message`), so unexecuted queue items
    /// never desynchronize `manifest.json` against `CodexSteer`, `SubmitNow`, `reorder`, or `start`.
    pub fn enqueue_codex_submission_thumbnails(
        &mut self,
        client_id: String,
        text: &str,
        image_count: usize,
        thumb_pngs: Vec<Option<Arc<[u8]>>>,
        thumbnails: Vec<Arc<gpui::Image>>,
    ) {
        self.pending_codex_client_id = Some(client_id.clone());
        if image_count == 0 {
            return;
        }
        const MAX_QUEUED_CODEX_THUMBS: usize = 32;
        if self.queued_codex_submissions.len() >= MAX_QUEUED_CODEX_THUMBS {
            self.queued_codex_submissions.remove(0);
        }
        self.queued_codex_submissions.push(QueuedCodexSubmission {
            client_id,
            text_trimmed: text.trim().to_string(),
            image_count,
            thumb_pngs,
            thumbnails,
        });
    }

    /// Record a pending Codex queue mutation (`delete`) so `fold_codex_queue` can drop cancelled
    /// drafts from memory when the RPC succeeds.
    pub fn note_codex_queue_action(&mut self, action: &Value) {
        self.pending_codex_delete_client_id = None;
        if action.get("kind").and_then(Value::as_str) != Some("delete") {
            return;
        }
        let Some(id) = action.get("id").and_then(Value::as_str) else {
            return;
        };
        if let Some(cid) = self
            .codex_queue
            .as_ref()
            .and_then(|q| q.items.iter().find(|item| item.id == id))
            .map(|item| item.client_id.as_str())
            .filter(|cid| !cid.is_empty())
        {
            self.pending_codex_delete_client_id = Some(cid.to_string());
        }
    }

    fn take_matching_pending_client_thumbnails(
        &mut self,
        text: &str,
        echo_client_id: Option<&str>,
    ) -> Option<PendingClientThumbnails> {
        if let Some(cid) = echo_client_id.filter(|s| !s.is_empty()) {
            if let Some(pos) = self
                .queued_codex_submissions
                .iter()
                .position(|q| q.client_id == cid)
            {
                let executed = self.queued_codex_submissions.remove(pos);
                if let Some(bound) = self.thumb_cache.as_ref() {
                    bound.store.record_submission(
                        &bound.lane,
                        bound.session_key,
                        Some(&executed.client_id),
                        &executed.text_trimmed,
                        executed.image_count,
                        &executed.thumb_pngs,
                    );
                }
                return Some(PendingClientThumbnails {
                    client_id: executed.client_id,
                    text_trimmed: executed.text_trimmed,
                    image_count: executed.image_count,
                    thumbnails: executed.thumbnails,
                });
            }
            let pos = self
                .pending_client_thumbnails
                .iter()
                .position(|p| p.client_id == cid)?;
            return Some(self.pending_client_thumbnails.remove(pos));
        }
        if self.pending_client_thumbnails.is_empty() {
            return None;
        }
        let trimmed = text.trim();
        let (stripped, placeholder_count) = strip_codex_omitted_placeholders(trimmed);
        let pos = self.pending_client_thumbnails.iter().position(|p| {
            p.text_trimmed == trimmed || (placeholder_count > 0 && p.text_trimmed == stripped)
        })?;
        Some(self.pending_client_thumbnails.remove(pos))
    }

    fn bump_content_rev(&mut self) {
        self.content_rev = self.content_rev.wrapping_add(1);
    }

    pub(crate) fn current_turn_items(&self) -> impl Iterator<Item = &ChatItem> {
        self.items
            .iter()
            .rev()
            .take_while(|item| item.item_id() > self.last_closed_item)
    }

    fn alloc_id(&mut self) -> u64 {
        self.next_item_id += 1;
        self.next_item_id
    }

    fn push_item(&mut self, item: ChatItem) {
        self.items.push(item);
        if self.items.len() > MAX_CHAT_ITEMS {
            let overflow = self.items.len() - MAX_CHAT_ITEMS;
            self.items.drain(0..overflow);
        }
    }

    /// `client_id` の発話を会話から外す。受付待ちの印と添付の中身は落とす。
    pub(super) fn take_user_item(&mut self, client: &str) -> Option<ChatItem> {
        let at = self.items.iter().position(
            |item| matches!(item, ChatItem::User { client_id: Some(id), .. } if id == client),
        )?;
        let mut item = self.items.remove(at);
        if let ChatItem::User {
            submission_id,
            images,
            ..
        } = &mut item
        {
            *submission_id = None;
            images.clear();
        }
        Some(item)
    }

    /// 発話を会話の末尾へ足す。
    pub(super) fn push_user_item(&mut self, mut item: ChatItem) {
        if let ChatItem::User { id, .. } = &mut item {
            *id = self.alloc_id();
        }
        self.push_item(item);
    }

    pub(super) fn forget_thumbnails(&self, client_id: &str) {
        if let Some(bound) = self.thumb_cache.as_ref() {
            bound
                .store
                .remove_by_client_id(&bound.lane, bound.session_key, client_id);
        }
    }

    fn seal_last_assistant(&mut self) {
        if let Some(ChatItem::Assistant { sealed, .. }) = self.items.last_mut() {
            *sealed = true;
        }
    }

    fn close_open_subagents(&mut self) {
        for item in &mut self.items {
            if let ChatItem::Tool {
                name,
                done,
                task,
                interrupted,
                ..
            } = item
            {
                if *interrupted {
                    continue;
                }
                let is_open = match task {
                    Some(t) => t.status == "running",
                    None => AGENT_TOOL_NAMES.contains(&name.as_str()) && !*done,
                };
                if is_open {
                    *interrupted = true;
                }
            }
        }
    }

    fn expire_open_prompts(&mut self, request_id: Option<&str>) {
        for item in &mut self.items {
            if let ChatItem::Prompt {
                request_id: item_req,
                answered,
                expired,
                ..
            } = item
                && !*answered
                && request_id.is_none_or(|id| id == item_req)
            {
                *answered = true;
                *expired = true;
            }
        }
    }

    /// Record an optimistic user submission before server ack (`submit_result`).
    pub fn begin_submission(
        &mut self,
        request_id: String,
        text: String,
        images: Vec<WireImage>,
        is_codex: bool,
    ) -> bool {
        if self.submission.is_some() {
            return false;
        }
        self.prompt_suggestion = None;
        self.claude_queue.clear_error();
        self.claude_rewind.withdraw();
        // UUID の id は Claude への発話だけ（`VpShell::next_submission_id`）。
        if !images.is_empty()
            && (self.is_streaming || self.has_unanswered_prompt())
            && uuid::Uuid::parse_str(&request_id).is_ok()
        {
            self.claude_queue.remember_images(&request_id, &images);
        }
        self.followup_flush_armed = false;
        self.codex_input_error = None;
        self.failed_codex_input = None;
        if is_codex {
            self.unconfirmed_codex_inputs.push(UnconfirmedCodexInput {
                id: request_id.clone(),
                text: text.clone(),
                images: images.clone(),
            });
        }
        self.submission = Some(Submission {
            id: request_id.clone(),
            text: text.clone(),
            images: images.clone(),
            status: SubmissionStatus::Sending,
            error: None,
        });
        let id = self.alloc_id();
        let image_count = images.len();
        self.push_item(ChatItem::User {
            id,
            text,
            submission_id: Some(request_id.clone()),
            client_id: Some(request_id),
            checkpoint: None,
            image_count,
            images,
            thumbnails: Vec::new(),
        });
        self.bump_content_rev();
        true
    }

    /// 会話が止まっている: 応答中でも、送信中でも、回答待ちでも、読み直し中でもない。
    pub(super) fn between_turns(&self) -> bool {
        !self.is_streaming
            && !self.replaying
            && self.submission.is_none()
            && !self.has_unanswered_prompt()
            && !self.prompted_in_open_turn()
    }

    /// 今の turn で質問や許可の確認が出た。答えた後も、次の出力が届くまで `is_streaming` は立たない。
    fn prompted_in_open_turn(&self) -> bool {
        self.items
            .iter()
            .rev()
            .take_while(|item| item.item_id() > self.last_closed_item)
            .any(|item| matches!(item, ChatItem::Prompt { .. }))
    }

    /// 今出してよい候補。入力を始めたら隠し、消して空に戻せばまた出す。
    #[must_use]
    pub fn offered_suggestion(&self, draft_empty: bool) -> Option<&str> {
        self.prompt_suggestion
            .as_deref()
            .filter(|_| draft_empty && self.between_turns())
    }

    /// 候補を取り出して閉じる（入力欄へ入れる時・✕ で閉じる時）。
    pub fn take_prompt_suggestion(&mut self) -> Option<String> {
        self.prompt_suggestion.take()
    }

    /// Append a follow-up message (with optional image attachments) to the post-turn queue.
    pub fn enqueue_followup(&mut self, text: String, images: Vec<AttachedImage>) -> u64 {
        self.next_followup_id += 1;
        let id = self.next_followup_id;
        self.pending_followups
            .push(PendingFollowup { id, text, images });
        self.bump_content_rev();
        id
    }

    /// Remove and return a queued follow-up item by ID (used for cancel and pull-back-to-edit).
    pub fn remove_followup(&mut self, id: u64) -> Option<PendingFollowup> {
        let pos = self.pending_followups.iter().position(|f| f.id == id)?;
        let item = self.pending_followups.remove(pos);
        if self.pending_followups.is_empty() {
            self.followup_flush_armed = false;
        }
        self.bump_content_rev();
        Some(item)
    }

    /// Move a queued follow-up item by `delta` (`-1` for up, `+1` for down).
    pub fn move_followup(&mut self, id: u64, delta: isize) -> bool {
        let Some(pos) = self.pending_followups.iter().position(|f| f.id == id) else {
            return false;
        };
        let Ok(target) = usize::try_from(pos as isize + delta) else {
            return false;
        };
        if target >= self.pending_followups.len() || target == pos {
            return false;
        }
        self.pending_followups.swap(pos, target);
        self.bump_content_rev();
        true
    }

    /// Returns `true` if there is any open unanswered interactive prompt or blocking Codex interaction.
    #[must_use]
    pub fn has_unanswered_prompt(&self) -> bool {
        self.codex_interactions.requests.iter().any(|r| r.blocking)
            || self.items.iter().any(|item| {
                matches!(
                    item,
                    ChatItem::Prompt {
                        answered: false,
                        ..
                    }
                )
            })
    }

    /// Pop the next queued follow-up when a live `turn_completed` or `engine_exited` has armed
    /// flushing and the session is idle without an in-flight submission or open prompt.
    pub fn take_ready_followup(&mut self) -> Option<PendingFollowup> {
        if !self.followup_flush_armed
            || self.is_streaming
            || self.replaying
            || self.submission.is_some()
            || self.has_unanswered_prompt()
            || self.pending_followups.is_empty()
        {
            return None;
        }
        self.followup_flush_armed = false;
        let next = self.pending_followups.remove(0);
        self.bump_content_rev();
        Some(next)
    }

    /// Mark an interactive prompt as answered (optimistic UI update right as RPC dispatches).
    pub fn mark_prompt_answered(
        &mut self,
        request_id: &str,
        answers: Option<BTreeMap<String, String>>,
        decision: Option<PromptDecision>,
    ) {
        if let Some(ChatItem::Prompt {
            answered,
            answers: dst_answers,
            decision: dst_decision,
            ..
        }) = self.items.iter_mut().find(
            |item| matches!(item, ChatItem::Prompt { request_id: id, .. } if id == request_id),
        ) {
            *answered = true;
            if let Some(a) = answers {
                *dst_answers = a;
            }
            if let Some(d) = decision {
                *dst_decision = Some(d);
            }
            self.bump_content_rev();
        }
    }

    /// Dismiss a live notice banner.
    pub fn dismiss_notice(&mut self, message: &str) {
        let before = self.live_notices.len() + self.replay_notices.len();
        self.live_notices.retain(|m| m != message);
        self.replay_notices.retain(|m| m != message);
        if self.live_notices.len() + self.replay_notices.len() != before {
            self.bump_content_rev();
        }
    }

    /// Clear a failed submission after recovering its text/images into the composer.
    pub fn take_failed_submission(&mut self) -> Option<Submission> {
        if self
            .submission
            .as_ref()
            .is_some_and(|s| s.status == SubmissionStatus::Failed)
        {
            self.bump_content_rev();
            self.submission.take()
        } else {
            None
        }
    }

    /// Record an in-flight Codex `steer`/`add` draft so it can be recovered if the RPC fails.
    pub fn begin_codex_input_draft(
        &mut self,
        request_id: String,
        text: String,
        images: Vec<AttachedImage>,
    ) {
        self.failed_codex_input = None;
        self.pending_codex_input = Some(PendingCodexInputDraft {
            request_id,
            text,
            images,
        });
    }

    /// Take a failed Codex `steer`/`add` draft for composer recovery and clear its error banner.
    pub fn take_failed_codex_input(&mut self) -> Option<PendingCodexInputDraft> {
        let draft = self.failed_codex_input.take()?;
        self.codex_input_error = None;
        self.bump_content_rev();
        Some(draft)
    }

    /// Compute live running subagents for `SubagentDock` (matching `chat-model.ts::runningSubagents`).
    #[must_use]
    pub fn running_subagents(&self) -> Vec<RunningSubagent> {
        self.subagent_overviews(SubagentListFilter::Running)
            .into_iter()
            .map(|o| RunningSubagent {
                call_id: o.call_id,
                title: o.title,
                task: o.task,
            })
            .collect()
    }

    /// Right EdgeRail の Subagents タブ用一覧。
    /// - `Running`: 稼働中だけ（timeline 順）。完了したら消える
    /// - `History`: 同セッション内の subagent 全件（新しい順）+ 状態
    #[must_use]
    pub fn subagent_overviews(&self, filter: SubagentListFilter) -> Vec<SubagentOverview> {
        let mut out = Vec::new();
        for item in &self.items {
            let ChatItem::Tool {
                call_id,
                name,
                done,
                error,
                input,
                subagent,
                task,
                interrupted,
                ..
            } = item
            else {
                continue;
            };
            let is_subagent =
                AGENT_TOOL_NAMES.contains(&name.as_str()) || task.is_some() || !subagent.is_empty();
            if !is_subagent {
                continue;
            }
            let status = subagent_run_status(
                name,
                *done,
                *error,
                task.as_ref(),
                *interrupted,
                self.is_streaming,
            );
            if filter == SubagentListFilter::Running && status != SubagentRunStatus::Running {
                continue;
            }
            out.push(SubagentOverview {
                call_id: call_id.clone(),
                title: subagent_title(name, input, task.as_ref()),
                subagent_type: task
                    .as_ref()
                    .and_then(|t| t.subagent_type.clone())
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        input
                            .get("subagent_type")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    }),
                status,
                task: task.clone(),
                log: subagent.clone(),
            });
        }
        if filter == SubagentListFilter::History {
            out.reverse();
        }
        out
    }

    /// Derive compact conversation status pill (matching `chat-model.ts::deriveStatus`).
    #[must_use]
    pub fn derive_status(&self) -> ConversationStatus {
        if let Some(waiting) = self.codex_interactions.requests.iter().find(|r| r.blocking) {
            return ConversationStatus {
                kind: ConversationStatusKind::Awaiting,
                label: if waiting.kind == "question" {
                    "質問待ち".into()
                } else {
                    "承認待ち".into()
                },
                detail: Some(waiting.title.clone()),
            };
        }
        if let Some(ChatItem::Prompt { permission, .. }) = self.items.iter().find(|i| {
            matches!(
                i,
                ChatItem::Prompt {
                    answered: false,
                    ..
                }
            )
        }) {
            return ConversationStatus {
                kind: ConversationStatusKind::Awaiting,
                label: if permission.is_some() {
                    "承認待ち".into()
                } else {
                    "質問待ち".into()
                },
                detail: permission.as_ref().map(|p| p.tool_name.clone()),
            };
        }
        if self.is_streaming {
            return match self.items.last() {
                Some(ChatItem::Thinking { .. }) => ConversationStatus {
                    kind: ConversationStatusKind::Thinking,
                    label: "考え中…".into(),
                    detail: None,
                },
                Some(ChatItem::Tool {
                    name, done: false, ..
                }) => ConversationStatus {
                    kind: ConversationStatusKind::Tool,
                    label: "実行中".into(),
                    detail: Some(name.clone()),
                },
                _ => ConversationStatus {
                    kind: ConversationStatusKind::Streaming,
                    label: "応答中…".into(),
                    detail: None,
                },
            };
        }
        match self.last_event.as_deref() {
            Some("engine_exited") => ConversationStatus {
                kind: ConversationStatusKind::Idle,
                label: "休眠".into(),
                detail: None,
            },
            Some("error") => ConversationStatus {
                kind: ConversationStatusKind::Error,
                label: "エラー".into(),
                detail: None,
            },
            _ => ConversationStatus {
                kind: ConversationStatusKind::Idle,
                label: "待機中".into(),
                detail: None,
            },
        }
    }

    /// 分岐の起点にできる応答の `item_id`。turn（次の発話まで）ごとに、id を持つ最後の応答 1 つ。
    /// engine は「その応答を含む turn の直後」で分岐するので、同じ turn の途中の応答には出さない。
    #[must_use]
    pub fn fork_points(&self) -> HashSet<u64> {
        let mut points = HashSet::new();
        if self.is_streaming || self.replaying {
            return points;
        }
        let mut last = None;
        for item in &self.items {
            match item {
                ChatItem::User { .. } => points.extend(last.take()),
                ChatItem::Assistant {
                    id,
                    anchor: Some(_),
                    ..
                } => last = Some(*id),
                _ => {}
            }
        }
        points.extend(last);
        points
    }

    /// Context window usage percentage (`0..=100`) if both tokens and window are known.
    #[must_use]
    pub fn context_pct(&self) -> Option<u8> {
        let tokens = self.context_tokens?;
        let window = self.context_window.filter(|&w| w > 0)?;
        let pct = ((tokens as f64 / window as f64) * 100.0).round() as u64;
        Some(pct.min(100) as u8)
    }

    /// Fold a single `ConversationEvent` JSON payload into this session's state.
    pub fn fold_event(&mut self, ev: &Value) {
        let kind = ev.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind.is_empty() {
            return;
        }

        if self.claude_live.fold(kind, ev) {
            return;
        }
        if matches!(
            kind,
            "turn_completed" | "error" | "engine_exited" | "replay_start"
        ) {
            self.last_closed_item = self.next_item_id;
        }
        match kind {
            "codex_interactions" => {
                self.fold_codex_interactions(ev);
                self.bump_content_rev();
                return;
            }
            "codex_interaction_result" => {
                self.fold_codex_interaction_result(ev);
                self.bump_content_rev();
                return;
            }
            "codex_requests" => {
                self.fold_codex_legacy_requests(ev);
                self.bump_content_rev();
                return;
            }
            "codex_response" => {
                self.fold_codex_interaction_result(ev);
                self.bump_content_rev();
                return;
            }
            "codex_queue" => {
                self.fold_codex_queue(ev);
                self.bump_content_rev();
                return;
            }
            "codex_config" => {
                self.fold_codex_config(ev);
                return;
            }
            "submit_result" => {
                self.fold_submit_result(ev);
                self.bump_content_rev();
                return;
            }
            "codex_permission_applied" => {
                if let Some(mode) = ev.get("mode").and_then(Value::as_str) {
                    self.permission_mode = Some(mode.to_string());
                }
                return;
            }
            "codex_permission_state" => {
                if let Some(mode) = ev
                    .get("effective")
                    .or_else(|| ev.get("selected"))
                    .and_then(Value::as_str)
                {
                    self.permission_mode = Some(mode.to_string());
                }
                return;
            }
            "permission_mode" => {
                if let Some(mode) = ev.get("mode").and_then(Value::as_str) {
                    self.permission_mode = Some(mode.to_string());
                }
                return;
            }
            // ゲージだけの状態。会話の中身ではないので、content_rev（自動スクロール）も
            // 応答中の表示も動かさない。
            "context_usage" => {
                if let (Some(tokens), Some(window)) = (
                    ev.get("context_tokens").and_then(Value::as_u64),
                    ev.get("context_window").and_then(Value::as_u64),
                ) {
                    self.context_tokens = Some(tokens);
                    self.context_window = Some(window);
                    self.turn_usage = ev
                        .get("turn_usage")
                        .and_then(|v| serde_json::from_value(v.clone()).ok());
                    self.context_breakdown = ev
                        .get("context_breakdown")
                        .and_then(|v| serde_json::from_value(v.clone()).ok())
                        .unwrap_or_default();
                }
                return;
            }
            // 会話の中身ではないので、content_rev も応答中の表示も動かさない。
            "prompt_suggestion" => {
                self.prompt_suggestion = ev
                    .get("suggestion")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .filter(|_| !self.is_streaming && !self.replaying && self.submission.is_none())
                    .map(str::to_string);
                return;
            }
            "claude_send_queue" => {
                self.fold_claude_queue(ev);
                self.bump_content_rev();
                return;
            }
            "mcp_status" => {
                if let (Some(server), Some(status)) = (
                    ev.get("server").and_then(Value::as_str),
                    ev.get("status").and_then(Value::as_str),
                ) {
                    self.mcp_statuses
                        .insert(server.to_string(), status.to_string());
                }
                return;
            }
            _ => {}
        }

        self.last_event = Some(kind.to_string());
        self.bump_content_rev();
        if withdraws_prompt_suggestion(kind) {
            self.prompt_suggestion = None;
        }

        match kind {
            "codex_history" => self.fold_codex_history(ev),
            "notice" => {
                if let Some(msg) = ev.get("message").and_then(Value::as_str) {
                    if self.notice_replay_active {
                        if !self.live_notices.iter().any(|m| m == msg)
                            && !self.replay_notices.iter().any(|m| m == msg)
                        {
                            self.replay_notices.push(msg.to_string());
                        }
                    } else {
                        self.replay_notices.retain(|m| m != msg);
                        if !self.live_notices.iter().any(|m| m == msg) {
                            self.live_notices.push(msg.to_string());
                        }
                    }
                }
            }
            "replay_start" => {
                self.items.clear();
                self.claude_queue.reset();
                self.pending_anchor = None;
                self.history_truncated = false;
                self.replay_notices.clear();
                self.notice_replay_active = true;
                self.plan.clear();
                self.is_streaming = false;
                self.followup_flush_armed = false;
                self.cost_usd = None;
                self.turn_usage = None;
                self.context_breakdown.clear();
                self.replaying = true;
                self.replay_thumb_cursor = self
                    .thumb_cache
                    .as_ref()
                    .map(|b| b.store.begin_replay(&b.lane, b.session_key));
            }
            "replay_end" => {
                self.notice_replay_active = false;
                self.replaying = false;
                self.replay_thumb_cursor = None;
                self.history_load_seq = self.history_load_seq.wrapping_add(1);
                self.is_streaming = ev
                    .get("in_flight")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if !self.is_streaming {
                    self.last_closed_item = self.next_item_id;
                }
            }
            "user_message" | "user" => {
                let mut text = pick_text(ev, &["text", "prompt", "content"]).unwrap_or_default();
                let echo_client_id = ev
                    .get("client_user_message_id")
                    .or_else(|| ev.get("client_id"))
                    .and_then(Value::as_str);
                // Deduplicate against optimistic submission when not replaying.
                if !self.replaying && self.matches_optimistic_user(&text, echo_client_id) {
                    return;
                }
                self.close_open_subagents();
                let mut image_count = ev
                    .get("images")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                let mut thumbnails = Vec::new();
                let (stripped, placeholder_count) = strip_codex_omitted_placeholders(&text);
                let stripped_owned = (placeholder_count > 0).then(|| stripped.to_string());
                if self.replaying {
                    if let (Some(bound), Some(cursor)) =
                        (self.thumb_cache.as_ref(), self.replay_thumb_cursor.as_mut())
                        && let Some(restored) =
                            cursor.match_next(&text, echo_client_id, &bound.store)
                    {
                        image_count = image_count.max(restored.image_count).max(placeholder_count);
                        thumbnails = restored.thumbnails;
                    }
                } else if let Some(pending) =
                    self.take_matching_pending_client_thumbnails(&text, echo_client_id)
                {
                    image_count = image_count.max(pending.image_count).max(placeholder_count);
                    thumbnails = pending.thumbnails;
                }
                if !thumbnails.is_empty()
                    && let Some(clean_text) = stripped_owned
                {
                    text = clean_text;
                }
                let id = self.alloc_id();
                self.push_item(ChatItem::User {
                    id,
                    text,
                    submission_id: None,
                    client_id: echo_client_id.map(str::to_string),
                    checkpoint: ev
                        .get("checkpoint")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    image_count,
                    images: Vec::new(),
                    thumbnails,
                });
            }
            "session_init" => {
                if let Some(model) = ev.get("model").and_then(Value::as_str) {
                    self.header_model = Some(model.to_string());
                }
                if let Some(sid) = ev.get("session_id").and_then(Value::as_str) {
                    self.header_session_id = Some(sid.to_string());
                }
                if let Some(pm) = ev.get("permission_mode").and_then(Value::as_str) {
                    self.permission_mode = Some(pm.to_string());
                }
                if let Some(cmds) = ev.get("slash_commands").and_then(Value::as_array) {
                    self.slash_commands = cmds
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect();
                }
                if let Some(docs) = ev.get("command_docs").and_then(Value::as_object) {
                    self.command_docs = docs
                        .iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                        .collect();
                }
                if let Some(servers) = ev.get("mcp_servers").and_then(Value::as_array) {
                    for s in servers {
                        if let Some(name) = s.as_str() {
                            self.mcp_statuses.entry(name.to_string()).or_default();
                        } else if let Some(name) = s.get("name").and_then(Value::as_str) {
                            let status = s
                                .get("status")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            self.mcp_statuses.insert(name.to_string(), status);
                        }
                    }
                }
            }
            "codex_message" => {
                let append = ev.get("append").and_then(Value::as_bool).unwrap_or(false);
                // 確定文は turn の終わりの後にも届きうる。そこで応答中にすると、戻す event が来ない。
                if append {
                    self.is_streaming = true;
                }
                self.followup_flush_armed = false;
                let item_id = ev
                    .get("item_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let text = ev.get("text").and_then(Value::as_str).unwrap_or("");
                let questions: Vec<CodexQuestion> = ev
                    .get("questions")
                    .cloned()
                    .and_then(|v| serde_json::from_value(v).ok())
                    .unwrap_or_default();
                if let Some(ChatItem::Assistant {
                    text: existing,
                    sealed,
                    codex_questions,
                    ..
                }) = self.items.iter_mut().find(|i| {
                    matches!(i, ChatItem::Assistant { codex_item_id: Some(id), .. } if *id == item_id)
                }) {
                    if append {
                        existing.push_str(text);
                    } else {
                        *existing = text.to_string();
                        *codex_questions = questions;
                    }
                    *sealed = !append;
                } else {
                    let id = self.alloc_id();
                    self.push_item(ChatItem::Assistant {
                        id,
                        text: text.to_string(),
                        sealed: !append,
                        anchor: None,
                        codex_item_id: Some(item_id),
                        codex_questions: questions,
                    });
                }
            }
            "message_chunk" | "text_delta" | "assistant_text" | "assistant_message" | "message" => {
                let Some(text) = pick_text_raw(ev, &["text", "delta", "content"]) else {
                    return;
                };
                let is_complete_msg = kind == "assistant_message";
                self.is_streaming = !is_complete_msg || self.is_streaming;
                self.followup_flush_armed = false;
                let next_anchor = self.pending_anchor.take();
                if let Some(ChatItem::Assistant {
                    text: existing,
                    sealed: false,
                    anchor,
                    ..
                }) = self.items.last_mut()
                {
                    existing.push_str(&text);
                    if next_anchor.is_some() {
                        *anchor = next_anchor;
                    }
                    if is_complete_msg {
                        self.seal_last_assistant();
                    }
                } else {
                    let id = self.alloc_id();
                    self.push_item(ChatItem::Assistant {
                        id,
                        text,
                        sealed: is_complete_msg,
                        anchor: next_anchor,
                        codex_item_id: None,
                        codex_questions: Vec::new(),
                    });
                }
            }
            "message_anchor" => {
                self.pending_anchor = ev
                    .get("message_id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string);
            }
            "thought_chunk" | "thinking" | "thinking_delta" => {
                let Some(text) = pick_text_raw(ev, &["text", "delta", "content"]) else {
                    return;
                };
                self.is_streaming = true;
                self.followup_flush_armed = false;
                if let Some(ChatItem::Thinking { id, text: existing }) = self.items.last_mut()
                    && *id > self.last_closed_item
                {
                    existing.push_str(&text);
                } else {
                    let id = self.alloc_id();
                    self.push_item(ChatItem::Thinking { id, text });
                }
            }
            "tool_call" | "tool_use" => {
                self.is_streaming = true;
                self.followup_flush_armed = false;
                let call_id = ev
                    .get("id")
                    .or_else(|| ev.get("call_id"))
                    .or_else(|| ev.get("tool_use_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = ev
                    .get("name")
                    .or_else(|| ev.get("tool"))
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                let input = ev.get("input").cloned().unwrap_or(Value::Null);
                let id = self.alloc_id();
                self.push_item(ChatItem::Tool {
                    id,
                    call_id,
                    name,
                    done: false,
                    error: false,
                    input,
                    result: None,
                    subagent: Vec::new(),
                    task: None,
                    interrupted: false,
                });
            }
            "tool_call_update" | "tool_result" => {
                let tool_use_id = ev
                    .get("tool_use_id")
                    .or_else(|| ev.get("call_id"))
                    .or_else(|| ev.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let content = ev
                    .get("content")
                    .or_else(|| ev.get("output"))
                    .map(value_to_display_string)
                    .unwrap_or_default();
                let is_error = ev.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                if let Some(ChatItem::Tool {
                    done,
                    error,
                    result,
                    task,
                    ..
                }) = self.items.iter_mut().rev().find(|i| {
                    matches!(i, ChatItem::Tool { call_id, .. } if !tool_use_id.is_empty() && call_id == tool_use_id)
                }) {
                    *done = true;
                    *error = is_error;
                    *result = Some(content);
                    if let Some(t) = task.as_mut()
                        && t.status == "running"
                    {
                        if is_error {
                            t.status = "failed".to_string();
                        } else if t.backgrounded != Some(true) {
                            t.status = "completed".to_string();
                        }
                    }
                }
            }
            "subagent_message" => {
                let parent_id = ev
                    .get("parent_tool_use_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let role = ev
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or("text")
                    .to_string();
                let text = ev
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if let Some(ChatItem::Tool { subagent, .. }) =
                    self.items.iter_mut().rev().find(
                        |i| matches!(i, ChatItem::Tool { call_id, .. } if call_id == parent_id),
                    )
                {
                    let mergeable = role != "tool_use" && role != "tool_result";
                    if mergeable
                        && let Some(last) = subagent.last_mut()
                        && last.role == role
                    {
                        last.text.push('\n');
                        last.text.push_str(&text);
                    } else {
                        subagent.push(SubagentEntry { role, text });
                    }
                }
            }
            "subagent_task" => {
                let parent_id = ev
                    .get("parent_tool_use_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Some(ChatItem::Tool {
                    task, interrupted, ..
                }) =
                    self.items.iter_mut().rev().find(
                        |i| matches!(i, ChatItem::Tool { call_id, .. } if call_id == parent_id),
                    )
                {
                    let mut next = task.clone().unwrap_or_default();
                    if let Some(tid) = ev.get("task_id").and_then(Value::as_str) {
                        next.task_id = tid.to_string();
                    }
                    if let Some(st) = ev.get("status").and_then(Value::as_str) {
                        next.status = st.to_string();
                    }
                    if let Some(v) = ev.get("description").and_then(Value::as_str) {
                        next.description = Some(v.to_string());
                    }
                    if let Some(v) = ev.get("subagent_type").and_then(Value::as_str) {
                        next.subagent_type = Some(v.to_string());
                    }
                    if let Some(v) = ev.get("backgrounded").and_then(Value::as_bool) {
                        next.backgrounded = Some(v);
                    }
                    if let Some(v) = ev.get("last_tool_name").and_then(Value::as_str) {
                        next.last_tool_name = Some(v.to_string());
                    }
                    if let Some(v) = ev.get("total_tokens").and_then(Value::as_u64) {
                        next.total_tokens = Some(v);
                    }
                    if let Some(v) = ev.get("tool_uses").and_then(Value::as_u64) {
                        next.tool_uses = Some(v);
                    }
                    if let Some(v) = ev.get("duration_ms").and_then(Value::as_u64) {
                        next.duration_ms = Some(v);
                    }
                    if let Some(v) = ev.get("summary").and_then(Value::as_str) {
                        next.summary = Some(v.to_string());
                    }
                    *task = Some(next);
                    *interrupted = false;
                }
            }
            "plan" | "update_steps" | "todo" => {
                if let Some(entries_val) = ev.get("entries").or_else(|| ev.get("steps"))
                    && let Ok(entries) =
                        serde_json::from_value::<Vec<PlanEntry>>(entries_val.clone())
                {
                    self.plan = entries;
                } else if let Some(arr) = ev.get("steps").and_then(Value::as_array) {
                    self.plan = arr
                        .iter()
                        .filter_map(|v| {
                            let content = v
                                .get("content")
                                .or_else(|| v.get("title"))
                                .and_then(Value::as_str)?
                                .to_string();
                            let status = v
                                .get("status")
                                .and_then(Value::as_str)
                                .unwrap_or("pending")
                                .to_string();
                            Some(PlanEntry {
                                content,
                                status,
                                active_form: v
                                    .get("active_form")
                                    .and_then(Value::as_str)
                                    .map(str::to_string),
                            })
                        })
                        .collect();
                }
            }
            "now_line" => {
                if let Some(text) = ev.get("text").and_then(Value::as_str) {
                    self.now_line = (!text.trim().is_empty()).then(|| text.to_string());
                }
            }
            "turn_completed" => {
                self.is_streaming = false;
                self.claude_queue.turn_ended();
                if !self.replaying
                    && let Some(queue) = self.codex_queue.as_mut()
                {
                    queue.turn_id = None;
                    queue.ready = false;
                }
                if let Some(cost) = ev.get("cost_usd").and_then(Value::as_f64) {
                    self.cost_usd = Some(cost);
                }
                if let Some(tok) = ev.get("context_tokens").and_then(Value::as_u64) {
                    // 合計だけが進むと内訳と食い違う。次の `context_usage` が新しい内訳を運ぶ。
                    if self.context_tokens != Some(tok) {
                        self.context_breakdown.clear();
                    }
                    self.context_tokens = Some(tok);
                }
                if let Some(win) = ev.get("context_window").and_then(Value::as_u64) {
                    self.context_window = Some(win);
                }
                self.now_line = None;
                self.seal_last_assistant();
                if self.interrupt_requested {
                    self.interrupt_requested = false;
                    let id = self.alloc_id();
                    self.push_item(ChatItem::Assistant {
                        id,
                        text: "_停止しました_".to_string(),
                        sealed: true,
                        anchor: None,
                        codex_item_id: None,
                        codex_questions: Vec::new(),
                    });
                    self.close_open_subagents();
                }
                if is_turn_closing_for_followup(kind)
                    && !self.replaying
                    && self.submission.is_none()
                    && !self.pending_followups.is_empty()
                {
                    self.followup_flush_armed = true;
                }
            }
            "error" => {
                self.close_open_subagents();
                self.interrupt_requested = false;
                self.is_streaming = false;
                self.followup_flush_armed = false;
                self.replaying = false;
                self.replay_thumb_cursor = None;
                self.seal_last_assistant();
                let message =
                    pick_text(ev, &["message", "error"]).unwrap_or_else(|| "Unknown error".into());
                let id = self.alloc_id();
                self.push_item(ChatItem::Error { id, message });
            }
            "engine_exited" => {
                let was_replaying = self.replaying;
                self.is_streaming = false;
                self.replaying = false;
                self.replay_thumb_cursor = None;
                self.notice_replay_active = false;
                if let Some(queue) = self.codex_queue.as_mut() {
                    queue.ready = false;
                    queue.turn_id = None;
                }
                self.expire_open_prompts(None);
                self.seal_last_assistant();
                if self.interrupt_requested {
                    self.interrupt_requested = false;
                    let id = self.alloc_id();
                    self.push_item(ChatItem::Assistant {
                        id,
                        text: "_停止しました_".to_string(),
                        sealed: true,
                        anchor: None,
                        codex_item_id: None,
                        codex_questions: Vec::new(),
                    });
                }
                self.close_open_subagents();
                if is_turn_closing_for_followup(kind)
                    && !was_replaying
                    && self.submission.is_none()
                    && !self.pending_followups.is_empty()
                {
                    self.followup_flush_armed = true;
                }
            }
            "question" => {
                self.is_streaming = false;
                self.followup_flush_armed = false;
                let request_id = ev
                    .get("request_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let questions: Vec<QuestionSpec> = ev
                    .get("questions")
                    .cloned()
                    .and_then(|v| serde_json::from_value(v).ok())
                    .unwrap_or_default();
                let id = self.alloc_id();
                self.push_item(ChatItem::Prompt {
                    id,
                    request_id,
                    questions,
                    answered: false,
                    answers: BTreeMap::new(),
                    permission: None,
                    decision: None,
                    expired: false,
                });
            }
            "permission_cancelled" => {
                let req = ev.get("request_id").and_then(Value::as_str);
                self.expire_open_prompts(req);
            }
            "permission_request" => {
                self.is_streaming = false;
                self.followup_flush_armed = false;
                let request_id = ev
                    .get("request_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let tool_name = ev
                    .get("tool_name")
                    .or_else(|| ev.get("tool"))
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                let input = ev.get("input").cloned().unwrap_or(Value::Null);
                let display_name = ev
                    .get("display_name")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let description = ev
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let can_allow_session = ev
                    .get("suggestions")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| !arr.is_empty());
                let id = self.alloc_id();
                self.push_item(ChatItem::Prompt {
                    id,
                    request_id,
                    questions: Vec::new(),
                    answered: false,
                    answers: BTreeMap::new(),
                    permission: Some(PermissionPrompt {
                        tool_name,
                        input,
                        display_name,
                        description,
                        can_allow_session,
                    }),
                    decision: None,
                    expired: false,
                });
            }
            _ => {}
        }
        self.review_rewind();
    }

    fn matches_optimistic_user(&self, text: &str, client_id: Option<&str>) -> bool {
        if let Some(cid) = client_id
            && self.items.iter().any(|item| {
                matches!(item, ChatItem::User { client_id: Some(existing), .. } if existing == cid)
            })
        {
            return true;
        }
        if let Some(ChatItem::User {
            text: last_text,
            client_id: Some(_),
            ..
        }) = self.items.last()
            && last_text == text
        {
            return true;
        }
        false
    }

    fn fold_submit_result(&mut self, ev: &Value) {
        let request_id = ev.get("request_id").and_then(Value::as_str).unwrap_or("");
        let Some(sub) = self.submission.as_mut() else {
            return;
        };
        if sub.id != request_id || sub.status != SubmissionStatus::Sending {
            return;
        }
        let error = ev.get("error").and_then(Value::as_str).map(str::to_string);
        self.followup_flush_armed = false;
        if let Some(err) = error {
            sub.status = SubmissionStatus::Failed;
            sub.error = Some(err);
            self.replaying = false;
            self.replay_thumb_cursor = None;
            self.items.retain(|item| {
                !matches!(
                    item,
                    ChatItem::User {
                        submission_id: Some(sid),
                        ..
                    } if sid == request_id
                )
            });
            self.unconfirmed_codex_inputs
                .retain(|input| input.id != request_id);
            self.claude_queue.forget_images(request_id);
            self.forget_thumbnails(request_id);
        } else {
            for item in &mut self.items {
                if let ChatItem::User {
                    submission_id,
                    images,
                    ..
                } = item
                    && submission_id.as_deref() == Some(request_id)
                {
                    *submission_id = None;
                    images.clear();
                }
            }
            for input in &mut self.unconfirmed_codex_inputs {
                if input.id == request_id {
                    input.images.clear();
                }
            }
            self.submission = None;
        }
    }

    fn fold_codex_history(&mut self, ev: &Value) {
        let thread_id = ev
            .get("thread_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let ordered_ids: Vec<String> = ev
            .get("user_message_ids")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let included: HashSet<String> = ordered_ids.iter().cloned().collect();

        let mut local: BTreeMap<String, UnconfirmedCodexInput> = self
            .unconfirmed_codex_inputs
            .iter()
            .cloned()
            .map(|i| (i.id.clone(), i))
            .collect();
        for item in &self.items {
            if let ChatItem::User {
                client_id: Some(cid),
                text,
                images,
                ..
            } = item
            {
                local
                    .entry(cid.clone())
                    .or_insert_with(|| UnconfirmedCodexInput {
                        id: cid.clone(),
                        text: text.clone(),
                        images: images.clone(),
                    });
            }
        }
        self.unconfirmed_codex_inputs = if self
            .history_thread_id
            .as_deref()
            .is_some_and(|prev| prev != thread_id)
        {
            self.pending_client_thumbnails.clear();
            self.queued_codex_submissions.clear();
            Vec::new()
        } else {
            // Commit any newly executed `CodexQueueAdd` items to `ThumbCacheStore` in the exact
            // execution order reported by `user_message_ids` BEFORE `replay_start` loads manifest.json.
            for cid in &ordered_ids {
                if let Some(pos) = self
                    .queued_codex_submissions
                    .iter()
                    .position(|q| &q.client_id == cid)
                {
                    let executed = self.queued_codex_submissions.remove(pos);
                    if let Some(bound) = self.thumb_cache.as_ref() {
                        bound.store.record_submission(
                            &bound.lane,
                            bound.session_key,
                            Some(&executed.client_id),
                            &executed.text_trimmed,
                            executed.image_count,
                            &executed.thumb_pngs,
                        );
                    }
                }
            }
            self.pending_client_thumbnails
                .retain(|p| !included.contains(&p.client_id));
            local
                .into_values()
                .filter(|input| !included.contains(&input.id))
                .collect()
        };

        self.fold_event(&serde_json::json!({ "kind": "replay_start" }));
        if let Some(events) = ev.get("events").and_then(Value::as_array) {
            for sub_ev in events {
                let k = sub_ev.get("kind").and_then(Value::as_str).unwrap_or("");
                if matches!(
                    k,
                    "user_message"
                        | "message_chunk"
                        | "codex_message"
                        | "thought_chunk"
                        | "tool_call"
                        | "subagent_task"
                        | "tool_call_update"
                        | "turn_completed"
                ) {
                    self.fold_event(sub_ev);
                }
            }
        }
        let in_flight = ev
            .get("in_flight")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.fold_event(&serde_json::json!({ "kind": "replay_end", "in_flight": in_flight }));
        self.history_thread_id = Some(thread_id.clone());
        self.header_session_id = Some(thread_id);
        self.history_truncated = ev
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.last_event = Some("codex_history".to_string());
    }

    fn fold_codex_interactions(&mut self, ev: &Value) {
        let requests: Vec<CodexInteraction> = ev
            .get("requests")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        let ids: HashSet<String> = requests.iter().map(|r| r.request_id.clone()).collect();
        self.codex_interactions.requests = requests;
        let reqs_ref = &self.codex_interactions.requests;
        self.codex_interactions.sending.retain(|id| {
            reqs_ref
                .iter()
                .find(|r| r.request_id == *id)
                .is_some_and(|r| !(r.kind == "async_question" && !r.can_accept))
        });
        self.codex_interactions
            .drafts
            .retain(|id, _| ids.contains(id));
        self.codex_interactions
            .errors
            .retain(|id, _| ids.contains(id));
    }

    fn fold_codex_legacy_requests(&mut self, ev: &Value) {
        let Some(arr) = ev.get("requests").and_then(Value::as_array) else {
            return;
        };
        let mut requests = Vec::new();
        for item in arr {
            let Some(request_id) = item.get("request_id").and_then(Value::as_str) else {
                continue;
            };
            let kind = item
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("approval")
                .to_string();
            let title = item
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Codex 要求")
                .to_string();
            let details = item
                .get("detail")
                .map(value_to_display_string)
                .unwrap_or_default();
            let questions: Vec<CodexQuestion> = item
                .get("questions")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            let can_accept = item
                .get("can_accept")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let can_remember = item
                .get("can_remember")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            requests.push(CodexInteraction {
                elicitation: None,
                cancel_on_deny: None,
                item_id: None,
                request_id: request_id.to_string(),
                kind,
                title,
                details,
                questions,
                blocking: true,
                can_accept,
                can_remember,
            });
        }
        let ids: HashSet<String> = requests.iter().map(|r| r.request_id.clone()).collect();
        self.codex_interactions.requests = requests;
        self.codex_interactions
            .sending
            .retain(|id| ids.contains(id));
        self.codex_interactions
            .drafts
            .retain(|id, _| ids.contains(id));
        self.codex_interactions
            .errors
            .retain(|id, _| ids.contains(id));
    }

    fn fold_codex_interaction_result(&mut self, ev: &Value) {
        let request_id = ev.get("request_id").and_then(Value::as_str).unwrap_or("");
        if !self.codex_interactions.sending.remove(request_id) {
            return;
        }
        if let Some(err) = ev.get("error").and_then(Value::as_str) {
            self.codex_interactions
                .errors
                .insert(request_id.to_string(), err.to_string());
        } else {
            self.codex_interactions
                .requests
                .retain(|r| r.request_id != request_id);
            self.codex_interactions.drafts.remove(request_id);
        }
    }

    fn fold_codex_queue(&mut self, ev: &Value) {
        let req_id = ev.get("request_id").and_then(Value::as_str);
        if req_id.is_none()
            && let Some(queue_val) = ev.get("queue").filter(|v| !v.is_null())
            && let Ok(queue) = serde_json::from_value::<CodexQueueView>(queue_val.clone())
        {
            self.codex_queue = Some(queue);
        }
        if let Some(req_id) = req_id
            && self.codex_input_request.as_deref() == Some(req_id)
        {
            self.codex_input_request = None;
            let pending_cid = self.pending_codex_client_id.take();
            let delete_cid = self.pending_codex_delete_client_id.take();
            let err = ev.get("error").and_then(Value::as_str).map(str::to_string);
            self.codex_input_error = err.clone();
            if err.is_none()
                && let Some(client_id) = delete_cid
            {
                self.queued_codex_submissions
                    .retain(|q| q.client_id != client_id);
                self.pending_client_thumbnails
                    .retain(|p| p.client_id != client_id);
                if let Some(bound) = self.thumb_cache.as_ref() {
                    bound
                        .store
                        .remove_by_client_id(&bound.lane, bound.session_key, &client_id);
                }
            }
            if let Some(pending) = self.pending_codex_input.take() {
                if pending.request_id == req_id && err.is_some() {
                    if let Some(cid) = pending_cid {
                        self.queued_codex_submissions.retain(|q| q.client_id != cid);
                        self.pending_client_thumbnails
                            .retain(|p| p.client_id != cid);
                        if let Some(bound) = self.thumb_cache.as_ref() {
                            bound
                                .store
                                .remove_by_client_id(&bound.lane, bound.session_key, &cid);
                        }
                    }
                    self.failed_codex_input = Some(pending);
                } else {
                    self.failed_codex_input = None;
                }
            }
        }
    }

    fn fold_codex_config(&mut self, ev: &Value) {
        let req_id = ev.get("request_id").and_then(Value::as_str);
        if let Some(req_id) = req_id
            && self.codex_settings_request.as_deref() != Some(req_id)
        {
            return;
        }
        if let Some(cfg_val) = ev.get("config").filter(|v| !v.is_null())
            && let Ok(cfg) = serde_json::from_value::<CodexConfigView>(cfg_val.clone())
        {
            self.codex_config = Some(cfg);
        }
        if req_id.is_some() {
            self.codex_settings_request = None;
            self.codex_settings_error = ev.get("error").and_then(Value::as_str).map(str::to_string);
        }
    }
}

/// 会話が先へ進んだので、前の turn の後に出た候補はもう合わない。
fn withdraws_prompt_suggestion(kind: &str) -> bool {
    matches!(
        kind,
        "user_message"
            | "message_chunk"
            | "thought_chunk"
            | "tool_call"
            | "question"
            | "permission_request"
            | "turn_completed"
            | "error"
            | "engine_exited"
            | "replay_start"
    )
}

fn pick_text(ev: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(s) = ev.get(*key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn pick_text_raw(ev: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(s) = ev.get(*key).and_then(Value::as_str)
            && !s.is_empty()
        {
            return Some(s.to_string());
        }
    }
    None
}

fn value_to_display_string(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string()),
    }
}

// ---------------------------------------------------------------------------
// Engine Settings JSON Builders (daemon `conversation_set_settings` contract)
// ---------------------------------------------------------------------------

/// Build an `EngineSettings` JSON payload for an ACP engine (`agy`, `muse`, `grok`)
/// updating a single option id (`model`, `thought_level`, `mode`, `reasoning_effort`, `profile`).
///
/// Only engine-accepted keys are emitted (crucial for `GrokSettings`, which has
/// `#[serde(deny_unknown_fields)]` and accepts only `model` and `reasoning_effort`).
/// For `grok` and `bokka`, only the changed axis is sent so daemon-side effort normalization
/// (`grok`) and profile `preferred_model` / explicit `model` intent separation (`bokka`) work cleanly.
#[must_use]
pub fn build_acp_settings_payload(
    agent: &str,
    current_options: &[AcpConfigOption],
    changed_id: &str,
    changed_value: &str,
) -> Option<Value> {
    let (key, allowed_keys): (&str, &[&str]) = match agent {
        "agy" => ("agy", &["model", "thought_level", "mode"]),
        "muse" => ("muse", &["model", "mode"]),
        "bokka" => ("bokka", &["model", "profile"]),
        "grok" => ("grok", &["model", "reasoning_effort"]),
        _ => return None,
    };
    if !allowed_keys.contains(&changed_id) || changed_value.is_empty() {
        return None;
    }

    let mut map = serde_json::Map::new();
    if matches!(agent, "grok" | "bokka") {
        // Send only the changed axis so daemon-side effort normalization (Grok) and
        // profile preferred_model vs. explicit model intent separation (Bokka) stay clean,
        // and unknown ACP config options never trigger `deny_unknown_fields`.
        map.insert(
            changed_id.to_string(),
            Value::String(changed_value.to_string()),
        );
    } else {
        for opt in current_options {
            if !allowed_keys.contains(&opt.id.as_str()) {
                continue;
            }
            let val = if opt.id == changed_id {
                changed_value
            } else {
                opt.current_value.as_str()
            };
            if !val.is_empty() {
                map.insert(opt.id.clone(), Value::String(val.to_string()));
            }
        }
        map.entry(changed_id.to_string())
            .or_insert_with(|| Value::String(changed_value.to_string()));
    }
    Some(serde_json::json!({ key: Value::Object(map) }))
}

/// Build `EngineSettings::Claude` JSON payload: `key` だけを変え、保存済みの他の項目は残す。
/// 空文字はその項目を既定に戻す。
#[must_use]
pub fn build_claude_settings_payload(
    current_settings: Option<&Value>,
    key: &str,
    value: &str,
) -> Value {
    let mut next = current_settings
        .and_then(|v| v.get("claude"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if value.is_empty() {
        next.remove(key);
    } else {
        next.insert(key.into(), value.into());
    }
    serde_json::json!({ "claude": next })
}

/// Build `EngineSettings::Codex` JSON payload (`{"codex": {"model": ..., "effort": ...}}`).
#[must_use]
pub fn build_codex_settings_payload(model: &str, effort: &str) -> Value {
    serde_json::json!({
        "codex": {
            "model": model,
            "effort": effort,
        }
    })
}

/// Build `EngineSettings::Vpcode` JSON payload.
#[must_use]
pub fn build_vpcode_settings_payload(model: &str) -> Value {
    serde_json::json!({ "vpcode": { "model": model } })
}

// ---------------------------------------------------------------------------
// Codex Native Queue Action JSON Builders (daemon `conversation_codex_input`)
// ---------------------------------------------------------------------------

/// Build Codex `steer` action payload for immediate mid-turn injection.
#[must_use]
pub fn build_codex_queue_steer_payload(
    text: &str,
    turn_id: &str,
    client_id: &str,
    images: Vec<Value>,
) -> Value {
    serde_json::json!({
        "kind": "steer",
        "text": text,
        "turn_id": turn_id,
        "client_id": client_id,
        "images": images,
    })
}

/// Build Codex `add` action payload to append to the native server queue.
#[must_use]
pub fn build_codex_queue_add_payload(text: &str, client_id: &str, images: Vec<Value>) -> Value {
    serde_json::json!({
        "kind": "add",
        "text": text,
        "client_id": client_id,
        "images": images,
    })
}

/// Build Codex `reorder` action payload swapping item at `index` with `index + delta`.
#[must_use]
pub fn build_codex_queue_reorder_payload(
    items: &[CodexQueuedInput],
    index: usize,
    delta: isize,
) -> Option<Value> {
    if index >= items.len() {
        return None;
    }
    let target = usize::try_from(index as isize + delta).ok()?;
    if target >= items.len() || target == index {
        return None;
    }
    let mut ids: Vec<&str> = items.iter().map(|item| item.id.as_str()).collect();
    ids.swap(index, target);
    Some(serde_json::json!({
        "kind": "reorder",
        "ids": ids,
    }))
}

/// Build Codex `update` action payload to save an edited queued input.
#[must_use]
pub fn build_codex_queue_update_payload(id: &str, text: &str) -> Option<Value> {
    if id.is_empty() || text.trim().is_empty() {
        return None;
    }
    Some(serde_json::json!({
        "kind": "update",
        "id": id,
        "text": text,
    }))
}

/// Build Codex `refresh` action payload to reload queue state after an error.
#[must_use]
pub fn build_codex_queue_refresh_payload() -> Value {
    serde_json::json!({ "kind": "refresh" })
}

// ---------------------------------------------------------------------------
// Workspace `+` New-Pane Choice & `Cmd+D` Quick-Pane Resolution
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneAgentSpec {
    pub name: String,
    pub label: String,
    pub chat_capable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewPaneChoice {
    pub engine: String,
    pub engine_label: String,
    pub mode: &'static str,
    pub quick: bool,
}

/// Built-in fallback engine catalog when `agents_list` hasn't returned yet.
#[must_use]
pub fn default_pane_agents() -> Vec<PaneAgentSpec> {
    vec![
        PaneAgentSpec {
            name: "claude".into(),
            label: "Claude".into(),
            chat_capable: true,
        },
        PaneAgentSpec {
            name: "codex".into(),
            label: "Codex".into(),
            chat_capable: true,
        },
        PaneAgentSpec {
            name: "grok".into(),
            label: "Grok".into(),
            chat_capable: true,
        },
        PaneAgentSpec {
            name: "opencode".into(),
            label: "OpenCode".into(),
            chat_capable: true,
        },
        PaneAgentSpec {
            name: "agy".into(),
            label: "Antigravity".into(),
            chat_capable: true,
        },
        PaneAgentSpec {
            name: "muse".into(),
            label: "Muse".into(),
            chat_capable: true,
        },
        PaneAgentSpec {
            name: "bokka".into(),
            label: "Bokka".into(),
            chat_capable: true,
        },
        PaneAgentSpec {
            name: "shell".into(),
            label: "Shell".into(),
            chat_capable: false,
        },
    ]
}

/// Default `Cmd+D` quick slot when daemon `new_pane` has not been fetched yet.
#[must_use]
pub fn default_quick_slot() -> PaneSlot {
    PaneSlot {
        engine: "shell".to_string(),
        mode: "tui".to_string(),
    }
}

/// Resolve the effective `NewPanePrefs` from daemon settings or activity snapshot.
#[must_use]
pub fn resolve_new_pane_prefs(
    daemon_new_pane: Option<&Value>,
    activity_new_pane: Option<&NewPanePrefs>,
) -> NewPanePrefs {
    if let Some(raw) = daemon_new_pane
        && let Ok(parsed) = serde_json::from_value::<NewPanePrefs>(raw.clone())
    {
        return parsed;
    }
    if let Some(prefs) = activity_new_pane {
        return prefs.clone();
    }
    NewPanePrefs {
        order: Vec::new(),
        hidden: Vec::new(),
        quick: Some(default_quick_slot()),
    }
}

/// Compute the ordered, filtered `+` menu entries matching `lane-panes.ts::newPaneChoices`.
#[must_use]
pub fn build_new_pane_choices(
    agents: &[PaneAgentSpec],
    prefs: &NewPanePrefs,
) -> Vec<NewPaneChoice> {
    let mut ordered: Vec<&PaneAgentSpec> = agents.iter().collect();
    if !prefs.order.is_empty() {
        ordered.sort_by_key(|a| {
            prefs
                .order
                .iter()
                .position(|name| name == &a.name)
                .unwrap_or(usize::MAX)
        });
    }

    let is_hidden = |engine: &str, mode: &str| {
        prefs
            .hidden
            .iter()
            .any(|slot| slot.engine == engine && slot.mode == mode)
    };
    let is_quick = |engine: &str, mode: &str| {
        prefs
            .quick
            .as_ref()
            .is_some_and(|slot| slot.engine == engine && slot.mode == mode)
    };

    let mut out = Vec::new();
    for agent in ordered {
        if agent.name.is_empty() {
            continue;
        }
        let label = if agent.label.is_empty() {
            agent.name.clone()
        } else {
            agent.label.clone()
        };
        let tui_capable = !matches!(agent.name.as_str(), "bokka" | "vpcode");
        if tui_capable && !is_hidden(&agent.name, "tui") {
            out.push(NewPaneChoice {
                engine: agent.name.clone(),
                engine_label: label.clone(),
                mode: "tui",
                quick: is_quick(&agent.name, "tui"),
            });
        }
        if agent.chat_capable && !is_hidden(&agent.name, "gui") {
            out.push(NewPaneChoice {
                engine: agent.name.clone(),
                engine_label: label,
                mode: "gui",
                quick: is_quick(&agent.name, "gui"),
            });
        }
    }
    out
}

// ── Chat ピルの Settle（`vp-rhythm` の一段遷移） ─────────────────────────────────────────────

/// 稼働中（Figure）→ 落ち着いた面（Ground）へ一段で落ちる時間（秒）。
pub const PILL_SETTLE_SECS: f64 = 0.29;

/// Settle の対象になるピル（session の中での識別）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PillId {
    /// Status Header の状態ピル
    Status,
    /// Activity グループ（先頭 item の id）
    ActivityGroup(u64),
    /// Tool 行のバッジ
    Tool(u64),
    /// Thinking 行
    Thinking(u64),
    /// Plan の `done/total`
    Plan,
}

/// どのペインのどのピルか（`(lane, session, pill)`）。
pub type PillSettleKey = (String, u32, PillId);

#[derive(Debug, Clone, Copy, PartialEq)]
enum PillPhase {
    /// 稼働中として最後に描いたペインの描画回（epoch）
    Active { epoch: u64 },
    /// 完了を観測して Settle 中（開始時刻は `ambient_elapsed_secs`）
    Settling { started_at: f64 },
}

/// Chat ピルの Settle の状態（data）と、その進め方（calculation）。
///
/// - 稼働中として観測したピルだけを覚える。初めて見た時に既に完了していたピル（過去ログ・
///   開いた瞬間の履歴）は覚えず、最初から Settled（`1.0`）で静止させる
/// - 稼働中 → 完了の切り替わりを、そのペインの直前の描画回で稼働中を見ていた時だけ Settle させる
///   （折り畳み中に終わった Tool を後で開いても動かさない）
/// - Settle が終わったら即座に忘れる。残るのは稼働中のピルだけなので、描画の要求（RAF）は
///   [`Self::has_live_settle`] が真の間だけで、静止時は 0
#[derive(Debug, Default)]
pub struct PillSettleTracker {
    phases: HashMap<PillSettleKey, PillPhase>,
    /// ペイン（`(lane, session)`）ごとの描画回
    pane_epochs: HashMap<(String, u32), u64>,
}

impl PillSettleTracker {
    /// ペインを描き始める時に呼ぶ。描画回を進め、そのペインの古い記録を捨てる
    /// （直前の描画回より前に稼働中だったもの = 見えていなかったもの、終わった Settle）。
    pub fn begin_pane(&mut self, lane: &str, session: u32, now: f64) {
        let epoch = {
            let e = self
                .pane_epochs
                .entry((lane.to_string(), session))
                .or_insert(0);
            *e = e.wrapping_add(1);
            *e
        };
        self.phases.retain(|(l, s, _), phase| {
            if l != lane || *s != session {
                return match phase {
                    PillPhase::Settling { started_at } => now - *started_at < PILL_SETTLE_SECS,
                    PillPhase::Active { .. } => true,
                };
            }
            match phase {
                PillPhase::Active { epoch: seen } => epoch.wrapping_sub(*seen) <= 2,
                PillPhase::Settling { started_at } => now - *started_at < PILL_SETTLE_SECS,
            }
        });
    }

    /// ピルを 1 つ観測して、Settle の線形の進み `t`（`0.0` = Figure、`1.0` = Settled）を返す。
    /// 稼働中は常に `0.0`。`reduced_motion` では遷移せず即 `1.0`。
    pub fn observe(
        &mut self,
        key: PillSettleKey,
        active: bool,
        now: f64,
        reduced_motion: bool,
    ) -> f32 {
        let epoch = self
            .pane_epochs
            .get(&(key.0.clone(), key.1))
            .copied()
            .unwrap_or(0);
        if active {
            self.phases.insert(key, PillPhase::Active { epoch });
            return 0.0;
        }
        match self.phases.get(&key).copied() {
            None => 1.0,
            Some(PillPhase::Active { epoch: seen }) => {
                // 直前の描画回（並列表示で同じ session を 2 枚描く分の余裕を見て 2 回前まで）に
                // 稼働中を見ていたライブのピルだけ Settle させる
                if reduced_motion || epoch.wrapping_sub(seen) > 2 {
                    self.phases.remove(&key);
                    1.0
                } else {
                    self.phases
                        .insert(key, PillPhase::Settling { started_at: now });
                    0.0
                }
            }
            Some(PillPhase::Settling { started_at }) => {
                let t = ((now - started_at) / PILL_SETTLE_SECS) as f32;
                if reduced_motion || !t.is_finite() || t >= 1.0 {
                    self.phases.remove(&key);
                    1.0
                } else {
                    t.max(0.0)
                }
            }
        }
    }

    /// まだ終わっていない Settle があるか（描画を要求し続けるのはこの間だけ）。
    #[must_use]
    pub fn has_live_settle(&self, now: f64) -> bool {
        self.phases.values().any(|phase| {
            matches!(phase, PillPhase::Settling { started_at } if now - *started_at < PILL_SETTLE_SECS)
        })
    }

    #[cfg(test)]
    fn tracked(&self) -> usize {
        self.phases.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Subagent 一覧テスト用: Agent 2 本（1 本は完了・1 本は稼働中）+ エラー 1 本 + 通常 tool 1 本。
    fn subagent_fixture() -> ChatState {
        let mut state = ChatState::new();
        state.fold_event(&json!({"kind": "thought_chunk", "text": "go"}));
        // 1) 完了する Agent
        state.fold_event(&json!({
            "kind": "tool_call", "id": "call-a", "name": "Agent",
            "input": {"description": "Explore codebase"}
        }));
        state.fold_event(&json!({
            "kind": "subagent_task", "parent_tool_use_id": "call-a",
            "task_id": "t-a", "status": "running", "subagent_type": "Explore"
        }));
        state.fold_event(&json!({
            "kind": "subagent_message", "parent_tool_use_id": "call-a",
            "role": "text", "text": "found 2 files"
        }));
        state.fold_event(&json!({
            "kind": "tool_call_update", "tool_use_id": "call-a",
            "content": "done", "is_error": false
        }));
        // 2) 失敗する Task
        state.fold_event(&json!({
            "kind": "tool_call", "id": "call-b", "name": "Task",
            "input": {"description": "Broken run"}
        }));
        state.fold_event(&json!({
            "kind": "tool_call_update", "tool_use_id": "call-b",
            "content": "boom", "is_error": true
        }));
        // 3) subagent ではない通常 tool（一覧に出ない）
        state.fold_event(&json!({
            "kind": "tool_call", "id": "call-read", "name": "Read",
            "input": {"file_path": "/tmp/x"}
        }));
        state.fold_event(&json!({
            "kind": "tool_call_update", "tool_use_id": "call-read",
            "content": "ok", "is_error": false
        }));
        // 4) 稼働中の Agent
        state.fold_event(&json!({
            "kind": "tool_call", "id": "call-c", "name": "Agent",
            "input": {"description": "Review diff"}
        }));
        state.fold_event(&json!({
            "kind": "subagent_task", "parent_tool_use_id": "call-c",
            "task_id": "t-c", "status": "running", "subagent_type": "moody-blues",
            "tool_uses": 4
        }));
        state
    }

    #[test]
    fn subagent_overviews_running_filter_lists_only_live_subagents() {
        let state = subagent_fixture();
        let running = state.subagent_overviews(SubagentListFilter::Running);
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].call_id, "call-c");
        assert_eq!(running[0].title, "Review diff");
        assert_eq!(running[0].status, SubagentRunStatus::Running);
        assert_eq!(running[0].subagent_type.as_deref(), Some("moody-blues"));
        // running_subagents() と件数が一致する（バッジ・チップと一覧の数が食い違わない）
        assert_eq!(running.len(), state.running_subagents().len());
    }

    #[test]
    fn subagent_overviews_history_lists_all_subagents_newest_first_with_status() {
        let state = subagent_fixture();
        let all = state.subagent_overviews(SubagentListFilter::History);
        let ids: Vec<&str> = all.iter().map(|o| o.call_id.as_str()).collect();
        // 通常 tool (Read) は除外、新しい順
        assert_eq!(ids, vec!["call-c", "call-b", "call-a"]);
        assert_eq!(all[0].status, SubagentRunStatus::Running);
        assert_eq!(all[1].status, SubagentRunStatus::Error);
        assert_eq!(all[2].status, SubagentRunStatus::Completed);
        assert_eq!(all[2].log.len(), 1);
        assert_eq!(all[2].log[0].text, "found 2 files");
        assert_eq!(all[2].subagent_type.as_deref(), Some("Explore"));
    }

    #[test]
    fn subagent_overviews_recognizes_unknown_tool_with_task_or_log_and_marks_interrupted_stopped() {
        let mut state = ChatState::new();
        state.fold_event(&json!({"kind": "thought_chunk", "text": "go"}));
        state.fold_event(&json!({
            "kind": "tool_call", "id": "call-x", "name": "spawn_worker",
            "input": {"Role": "Worker"}
        }));
        state.fold_event(&json!({
            "kind": "subagent_message", "parent_tool_use_id": "call-x",
            "role": "text", "text": "hi"
        }));
        state.fold_event(&json!({
            "kind": "tool_call", "id": "call-y", "name": "Agent",
            "input": {"description": "Long run"}
        }));
        // turn 中断で開いている subagent は interrupted になる
        state.close_open_subagents();
        let all = state.subagent_overviews(SubagentListFilter::History);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].call_id, "call-y");
        assert_eq!(all[0].status, SubagentRunStatus::Stopped);
        assert_eq!(all[1].title, "Worker");
        assert!(
            state
                .subagent_overviews(SubagentListFilter::Running)
                .is_empty()
        );
    }

    #[test]
    fn subagent_overviews_killed_background_task_is_stopped_not_completed() {
        let mut state = ChatState::new();
        state.fold_event(&json!({"kind": "thought_chunk", "text": "go"}));
        state.fold_event(&json!({
            "kind": "tool_call", "id": "call-bg", "name": "Agent",
            "input": {"description": "Background run"}
        }));
        state.fold_event(&json!({
            "kind": "subagent_task", "parent_tool_use_id": "call-bg",
            "task_id": "t-bg", "status": "running", "backgrounded": true
        }));
        // background 起動は即 tool result が返る（done == true）
        state.fold_event(&json!({
            "kind": "tool_call_update", "tool_use_id": "call-bg",
            "content": "launched", "is_error": false
        }));
        state.fold_event(&json!({
            "kind": "subagent_task", "parent_tool_use_id": "call-bg",
            "task_id": "t-bg", "status": "killed"
        }));
        let all = state.subagent_overviews(SubagentListFilter::History);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].status, SubagentRunStatus::Stopped);
        assert!(state.running_subagents().is_empty());
    }

    #[test]
    fn subagent_run_status_labels_are_compact() {
        assert_eq!(SubagentRunStatus::Running.label(), "Running");
        assert_eq!(SubagentRunStatus::Completed.label(), "Completed");
        assert_eq!(SubagentRunStatus::Error.label(), "Error");
        assert_eq!(SubagentRunStatus::Stopped.label(), "Stopped");
    }

    #[test]
    fn base64_encode_matches_rfc4648_test_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode(&[0x89, 0x50, 0x4E, 0x47]), "iVBORw==");
    }

    #[test]
    fn read_attached_image_enforces_type_and_size_limit() {
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("shot.png");
        std::fs::write(&png, b"\x89PNG\r\n\x1a\n").unwrap();
        let att = read_attached_image(1, &png).expect("png ok");
        assert_eq!(att.media_type, "image/png");
        assert_eq!(att.filename, "shot.png");
        assert_eq!(att.to_wire_json()["media_type"], "image/png");
        assert!(!att.data_base64.is_empty());

        let txt = dir.path().join("notes.txt");
        std::fs::write(&txt, b"hello").unwrap();
        assert!(read_attached_image(2, &txt).is_err());

        let big = dir.path().join("huge.png");
        std::fs::write(&big, vec![0u8; MAX_IMAGE_BYTES + 1]).unwrap();
        assert!(read_attached_image(3, &big).is_err());
    }

    #[test]
    fn optimistic_submission_deduplicates_server_echo_and_handles_failure() {
        let mut state = ChatState::new();
        assert!(state.begin_submission("req-1".into(), "こんにちは".into(), vec![], false));
        assert_eq!(state.items.len(), 1);

        // Server echo with matching client_user_message_id should not duplicate.
        state.fold_event(&json!({
            "kind": "user_message",
            "text": "こんにちは",
            "client_user_message_id": "req-1"
        }));
        assert_eq!(state.items.len(), 1);

        // Ack clears pending submission while keeping the user bubble.
        state.fold_event(&json!({
            "kind": "submit_result",
            "request_id": "req-1",
            "error": null
        }));
        assert!(state.submission.is_none());
        assert_eq!(state.items.len(), 1);

        // Failed submission removes optimistic bubble and allows recovery.
        assert!(state.begin_submission("req-2".into(), "retry me".into(), vec![], false));
        assert_eq!(state.items.len(), 2);
        state.fold_event(&json!({
            "kind": "submit_result",
            "request_id": "req-2",
            "error": "network timeout"
        }));
        assert_eq!(state.items.len(), 1);
        let failed = state.take_failed_submission().expect("failed submission");
        assert_eq!(failed.text, "retry me");
        assert_eq!(failed.error.as_deref(), Some("network timeout"));
    }

    #[test]
    fn streaming_thinking_tools_subagents_plan_and_turn_completion() {
        let mut state = ChatState::new();
        state.fold_event(&json!({
            "kind": "session_init",
            "session_id": "sess-1",
            "model": "claude-opus-4",
            "permission_mode": "default"
        }));
        assert_eq!(state.header_model.as_deref(), Some("claude-opus-4"));
        assert_eq!(state.permission_mode.as_deref(), Some("default"));

        state.fold_event(&json!({"kind": "thought_chunk", "text": "step 1 "}));
        state.fold_event(&json!({"kind": "thought_chunk", "text": "step 2"}));
        assert!(state.is_streaming);
        assert_eq!(state.derive_status().kind, ConversationStatusKind::Thinking);

        state.fold_event(&json!({
            "kind": "tool_call",
            "id": "call-agent-1",
            "name": "Agent",
            "input": {"description": "Explore codebase"}
        }));
        state.fold_event(&json!({
            "kind": "subagent_task",
            "parent_tool_use_id": "call-agent-1",
            "task_id": "task-42",
            "status": "running",
            "subagent_type": "research",
            "tool_uses": 3,
            "total_tokens": 1500
        }));
        state.fold_event(&json!({
            "kind": "subagent_message",
            "parent_tool_use_id": "call-agent-1",
            "role": "text",
            "text": "found 2 files"
        }));
        let running = state.running_subagents();
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].title, "Explore codebase");
        assert!(
            running[0]
                .task
                .as_ref()
                .unwrap()
                .summary_line()
                .contains("1.5k tok")
        );

        state.fold_event(&json!({
            "kind": "tool_call_update",
            "tool_use_id": "call-agent-1",
            "content": "done",
            "is_error": false
        }));
        assert!(state.running_subagents().is_empty());

        state.fold_event(&json!({
            "kind": "plan",
            "entries": [
                {"content": "Build state machine", "status": "completed"},
                {"content": "Build view", "status": "in_progress", "active_form": "Building view"}
            ]
        }));
        assert_eq!(state.plan.len(), 2);

        state.fold_event(&json!({"kind": "message_chunk", "text": "Hello "}));
        state.fold_event(&json!({"kind": "message_chunk", "text": "world!"}));
        state.fold_event(&json!({
            "kind": "turn_completed",
            "session_id": "sess-1",
            "cost_usd": 0.042,
            "context_tokens": 50_000,
            "context_window": 200_000
        }));
        assert!(!state.is_streaming);
        assert_eq!(state.context_pct(), Some(25));
        assert_eq!(state.cost_usd, Some(0.042));

        let segments = segment_timeline(&state.items);
        // Thinking + Tool should group into one ActivitySegment::Group, followed by Assistant Single.
        assert_eq!(segments.len(), 2);
        assert!(
            matches!(segments[0], ActivitySegment::Group { ref indices } if indices.len() == 2)
        );
        assert!(matches!(segments[1], ActivitySegment::Single(2)));
    }

    /// agy: 完了した子に親が続きを頼むと、共有 chat が同じ call に `running` を出し直す。
    /// 中断で止めた子でも、再び動き出したら Dock に戻る。
    #[test]
    fn resumed_agy_subagent_returns_to_the_dock() {
        let mut state = ChatState::new();
        let task = |status: &str, summary: Value| {
            json!({"kind": "subagent_task", "parent_tool_use_id": "s1", "task_id": "s1", "status": status,
                "description": "Reviewer", "subagent_type": "research", "backgrounded": true, "summary": summary})
        };
        state.fold_event(
            &json!({"kind": "tool_call", "id": "s1", "name": "Run invoke_subagent",
            "input": {"Role": "Reviewer", "TypeName": "research", "Prompt": "見て"}}),
        );
        state.fold_event(&task("running", Value::Null));
        state.fold_event(
            &json!({"kind": "tool_call_update", "tool_use_id": "s1", "content": "completed"}),
        );
        state.fold_event(&json!({"kind": "turn_completed"}));
        assert_eq!(state.running_subagents().len(), 1, "親の turn を跨いで動く");
        state.fold_event(&task("completed", json!("1 回目")));
        assert!(state.running_subagents().is_empty());

        state.fold_event(&task("running", Value::Null));
        let running = state.running_subagents();
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].title, "Reviewer");
        state.close_open_subagents();
        assert!(state.running_subagents().is_empty());
        state.fold_event(&task("running", Value::Null));
        assert_eq!(state.running_subagents().len(), 1);
        state.fold_event(&task("completed", json!("2 回目")));
        let all = state.subagent_overviews(SubagentListFilter::History);
        assert_eq!(all.len(), 1, "同じ子は 1 件のまま");
        assert_eq!(all[0].status, SubagentRunStatus::Completed);
        assert_eq!(
            all[0].task.as_ref().unwrap().summary.as_deref(),
            Some("2 回目")
        );
    }

    /// agy の `run_workflow`: tool の開始〜終了と一緒に動く 1 つの task。終わりが来なくても turn の終わりで消える。
    #[test]
    fn run_workflow_is_one_task_in_the_dock() {
        let start = |state: &mut ChatState, id: &str| {
            state.fold_event(
                &json!({"kind": "tool_call", "id": id, "name": "Run run_workflow",
                "input": {"Description": "監査", "Script": "phase('x')"}}),
            );
            state.fold_event(&json!({"kind": "subagent_task", "parent_tool_use_id": id, "task_id": id,
                "status": "running", "description": "監査", "subagent_type": "workflow", "backgrounded": false}));
        };
        let mut state = ChatState::new();
        start(&mut state, "w1");
        let running = state.running_subagents();
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].title, "監査");
        state.fold_event(
            &json!({"kind": "tool_call_update", "tool_use_id": "w1", "content": "completed"}),
        );
        assert!(state.running_subagents().is_empty());

        start(&mut state, "w2");
        assert_eq!(state.running_subagents().len(), 1);
        state.fold_event(&json!({"kind": "turn_completed"}));
        assert!(state.running_subagents().is_empty());
    }

    #[test]
    fn context_usage_moves_the_gauge_without_touching_the_conversation() {
        let mut state = ChatState::new();
        state.fold_event(&json!({"kind": "message_chunk", "text": "作業中"}));
        let (rev, last) = (state.content_rev, state.last_event.clone());

        state.fold_event(&json!({
            "kind": "context_usage",
            "context_tokens": 262_144,
            "context_window": 1_048_576,
            "turn_usage": {"input_tokens": 11_000, "cached_read_tokens": 8_000}
        }));
        assert_eq!(state.context_pct(), Some(25));
        assert_eq!(
            state.turn_usage,
            Some(TurnUsage {
                input_tokens: Some(11_000),
                cached_read_tokens: Some(8_000),
                ..TurnUsage::default()
            })
        );
        assert!(state.is_streaming, "turn はまだ続いている");
        assert_eq!((state.content_rev, state.last_event.clone()), (rev, last));

        // turn の終わりは内訳を残し、内訳の無い次の通知で消える。
        state.fold_event(&json!({"kind": "turn_completed", "context_tokens": 262_144, "context_window": 1_048_576}));
        assert!(state.turn_usage.is_some());
        state.fold_event(&json!({"kind": "replay_start"}));
        assert_eq!(
            state.turn_usage, None,
            "内訳を出さない engine に替わっても残さない"
        );
        state.fold_event(&json!({"kind": "context_usage", "context_tokens": 524_288, "context_window": 1_048_576}));
        state.fold_event(&json!({"kind": "replay_end", "in_flight": false}));
        assert_eq!(state.context_pct(), Some(50));
        assert_eq!(state.turn_usage, None);
        assert!(!state.is_streaming);
    }

    #[test]
    fn context_breakdown_never_outlives_its_total() {
        let usage = |tokens: u64| {
            json!({
                "kind": "context_usage", "context_tokens": tokens, "context_window": 1_000,
                "context_breakdown": [{"id": "messages", "name": "Messages", "tokens": tokens, "kind": "used"}]
            })
        };
        let mut state = ChatState::new();
        state.fold_event(&usage(100));
        assert_eq!(state.context_breakdown[0].tokens, 100);
        state.fold_event(&json!({"kind": "turn_completed", "context_tokens": 100}));
        assert_eq!(state.context_breakdown.len(), 1, "合計が同じなら残す");
        state.fold_event(&json!({"kind": "turn_completed", "context_tokens": 200}));
        assert!(state.context_breakdown.is_empty());
        state.fold_event(&usage(200));
        state.fold_event(&json!({"kind": "replay_start"}));
        assert!(state.context_breakdown.is_empty());
        state.fold_event(&usage(200));
        state.fold_event(
            &json!({"kind": "context_usage", "context_tokens": 1, "context_window": 2}),
        );
        assert!(state.context_breakdown.is_empty(), "内訳の無い通知で消える");
    }

    #[test]
    fn replay_resets_state_and_sets_streaming_from_in_flight() {
        let mut state = ChatState::new();
        state.fold_event(&json!({"kind": "message_chunk", "text": "old"}));
        state.fold_event(&json!({"kind": "replay_start"}));
        assert!(state.items.is_empty());
        assert!(state.replaying);

        state.fold_event(&json!({"kind": "user_message", "text": "q"}));
        state.fold_event(&json!({"kind": "message_chunk", "text": "a"}));
        state.fold_event(&json!({"kind": "replay_end", "in_flight": false}));
        assert!(!state.replaying);
        assert!(!state.is_streaming);
        assert_eq!(state.items.len(), 2);
    }

    fn suggested() -> ChatState {
        let mut st = ChatState::new();
        for ev in [
            json!({"kind":"message_chunk","text":"done"}),
            json!({"kind":"turn_completed"}),
            json!({"kind":"prompt_suggestion","suggestion":" run the tests "}),
        ] {
            st.fold_event(&ev);
        }
        st
    }

    #[test]
    fn suggestion_is_offered_after_the_turn_only_while_the_draft_is_empty() {
        let mut st = suggested();
        assert_eq!(st.offered_suggestion(true), Some("run the tests"));
        assert_eq!(st.offered_suggestion(false), None, "打ち始めたら隠す");
        let (rev, items) = (st.content_rev, st.items.len());
        st.fold_event(&json!({"kind":"prompt_suggestion","suggestion":"again"}));
        assert_eq!((st.content_rev, st.items.len()), (rev, items));
        assert!(!st.is_streaming);
        assert_eq!(st.last_event.as_deref(), Some("turn_completed"));
        assert_eq!(st.take_prompt_suggestion().as_deref(), Some("again"));
        assert_eq!(st.offered_suggestion(true), None, "使うか閉じたら出さない");
    }

    #[test]
    fn suggestion_is_ignored_when_blank_or_not_between_turns() {
        for before in [
            json!({"kind":"replay_start"}),
            json!({"kind":"message_chunk","text":"応答中"}),
        ] {
            let mut st = ChatState::new();
            st.fold_event(&before);
            st.fold_event(&json!({"kind":"prompt_suggestion","suggestion":"old"}));
            st.fold_event(&json!({"kind":"replay_end","in_flight":false}));
            assert_eq!(st.offered_suggestion(true), None, "{before}");
        }
        let mut st = suggested();
        st.fold_event(&json!({"kind":"prompt_suggestion","suggestion":"  "}));
        assert_eq!(st.offered_suggestion(true), None);

        let mut sending = suggested();
        sending.begin_submission("r".into(), "hi".into(), Vec::new(), false);
        sending.fold_event(&json!({"kind":"prompt_suggestion","suggestion":"late"}));
        sending.fold_event(&json!({"kind":"submit_result","request_id":"r"}));
        assert_eq!(sending.offered_suggestion(true), None);
    }

    #[test]
    fn suggestion_is_withdrawn_when_the_conversation_moves_on() {
        for next in [
            json!({"kind":"prompt_suggestion","suggestion":null}),
            json!({"kind":"user_message","text":"別の client から"}),
            json!({"kind":"message_chunk","text":"a"}),
            json!({"kind":"thought_chunk","text":"a"}),
            json!({"kind":"tool_call","id":"t","name":"Bash","input":{}}),
            json!({"kind":"question","request_id":"q","questions":[]}),
            json!({"kind":"permission_request","request_id":"p","tool_name":"Bash"}),
            json!({"kind":"turn_completed"}),
            json!({"kind":"error","message":"x"}),
            json!({"kind":"engine_exited","message":"x"}),
            json!({"kind":"replay_start"}),
        ] {
            let mut st = suggested();
            st.fold_event(&next);
            // 後ろに別の event を足さない（それ自体が候補を消すと、`next` の故障が隠れる）。
            assert_eq!(st.take_prompt_suggestion(), None, "{next}");
        }
        let mut st = suggested();
        st.fold_event(&json!({"kind":"notice","message":"n"}));
        // model の変更は turn の外でも `session_init` を配り直す。
        st.fold_event(&json!({"kind":"session_init","session_id":"s","model":"m"}));
        st.fold_event(&json!({"kind":"context_usage","context_tokens":1,"context_window":2}));
        assert!(st.offered_suggestion(true).is_some());
        assert!(st.begin_submission("r".into(), "hi".into(), Vec::new(), false));
        assert_eq!(st.take_prompt_suggestion(), None);
    }

    #[test]
    fn finished_codex_message_neither_starts_nor_ends_a_turn() {
        let after = |events: &[Value]| {
            let mut st = ChatState::new();
            for ev in events {
                st.fold_event(ev);
            }
            st
        };
        let delta =
            json!({"kind": "codex_message", "item_id": "t/i", "text": "途", "append": true});
        let done =
            json!({"kind": "codex_message", "item_id": "t/i", "text": "完成", "append": false});
        let end = json!({"kind": "turn_completed"});
        let history = |in_flight: bool| {
            json!({"kind": "codex_history", "thread_id": "t", "in_flight": in_flight,
                "events": [done.clone()]})
        };

        assert!(after(std::slice::from_ref(&delta)).is_streaming);
        assert!(
            after(&[delta.clone(), done.clone()]).is_streaming,
            "turn の途中の確定文では応答中のまま"
        );
        assert!(!after(&[delta.clone(), done.clone(), end.clone()]).is_streaming);
        assert!(after(&[history(true), done.clone()]).is_streaming);
        assert!(!after(&[history(false), done.clone()]).is_streaming);

        let late = after(&[delta, end, done]);
        assert!(
            !late.is_streaming,
            "turn の後の確定文で停止ボタンを戻さない"
        );
        assert_eq!(resolve_composer_mode("codex", &late), ComposerMode::Idle);
        assert!(matches!(
            late.items.as_slice(),
            [ChatItem::Assistant { text, sealed: true, .. }] if text == "完成"
        ));
    }

    #[test]
    fn interactive_question_permission_and_codex_interactions() {
        let mut state = ChatState::new();
        state.fold_event(&json!({
            "kind": "question",
            "request_id": "q-1",
            "questions": [{
                "header": "Approach",
                "question": "Which option?",
                "multi_select": true,
                "options": [
                    {"label": "A", "description": "Fast"},
                    {"label": "B", "description": "Safe"}
                ]
            }]
        }));
        assert_eq!(state.derive_status().kind, ConversationStatusKind::Awaiting);

        let resolved = resolve_answer(&["A".into(), OTHER_LABEL.into()], "Custom note", true);
        assert_eq!(resolved, "A, Custom note");
        assert_eq!(resolve_answer(&[OTHER_LABEL.into()], "   ", false), "");

        state.mark_prompt_answered(
            "q-1",
            Some(BTreeMap::from([("Which option?".into(), resolved)])),
            Some(PromptDecision::Allow),
        );
        assert_eq!(state.derive_status().kind, ConversationStatusKind::Idle);

        state.fold_event(&json!({
            "kind": "permission_request",
            "request_id": "p-1",
            "tool_name": "Bash",
            "input": {"command": "cargo test"},
            "suggestions": [{"type": "allow_session"}]
        }));
        assert_eq!(state.derive_status().label, "承認待ち");
        state.fold_event(&json!({"kind": "permission_cancelled", "request_id": "p-1"}));
        assert_eq!(state.derive_status().kind, ConversationStatusKind::Idle);

        // Codex interactions lifecycle
        state.fold_event(&json!({
            "kind": "codex_interactions",
            "requests": [{
                "request_id": "codex:1",
                "kind": "approval",
                "title": "Run command",
                "details": "ls -la",
                "questions": [],
                "blocking": true,
                "can_accept": true
            }]
        }));
        assert_eq!(state.derive_status().kind, ConversationStatusKind::Awaiting);
        assert!(state.codex_interactions.begin_response("codex:1"));
        state.fold_event(&json!({
            "kind": "codex_interaction_result",
            "request_id": "codex:1",
            "error": null
        }));
        assert!(state.codex_interactions.requests.is_empty());
    }

    #[test]
    fn tool_one_liner_and_settings_builders_match_contracts() {
        assert_eq!(
            tool_one_liner("Read", &json!({"file_path": "/a/b/c/model.rs"})).as_deref(),
            Some("c/model.rs")
        );
        assert_eq!(
            tool_one_liner("Bash", &json!({"command": "git status\nmore"})).as_deref(),
            Some("git status")
        );
        assert_eq!(
            build_claude_settings_payload(
                Some(
                    &json!({"claude": {"model": "opus", "effort": "low", "output_style": "Concise"}})
                ),
                "effort",
                "high",
            ),
            json!({"claude": {"model": "opus", "effort": "high", "output_style": "Concise"}})
        );
        assert_eq!(
            build_claude_settings_payload(
                Some(&json!({"claude": {"model": "opus", "output_style": "Concise"}})),
                "output_style",
                "",
            ),
            json!({"claude": {"model": "opus"}})
        );
        assert_eq!(
            build_codex_settings_payload("gpt-5", "medium"),
            json!({"codex": {"model": "gpt-5", "effort": "medium"}})
        );
        let opts = vec![
            AcpConfigOption {
                id: "thought_level".into(),
                name: "Thinking".into(),
                current_value: "low".into(),
                choices: vec![],
            },
            AcpConfigOption {
                id: "unknown_extra".into(),
                name: "Extra".into(),
                current_value: "foo".into(),
                choices: vec![],
            },
        ];
        assert_eq!(
            build_acp_settings_payload("agy", &opts, "thought_level", "high"),
            Some(json!({"agy": {"thought_level": "high"}}))
        );
        // Grok uses `#[serde(deny_unknown_fields)]`: only `model` and `reasoning_effort` are allowed.
        let grok_opts = vec![
            AcpConfigOption {
                id: "model".into(),
                name: "Model".into(),
                current_value: "grok-4".into(),
                choices: vec![],
            },
            AcpConfigOption {
                id: "mode".into(),
                name: "Mode".into(),
                current_value: "auto".into(),
                choices: vec![],
            },
        ];
        assert_eq!(
            build_acp_settings_payload("grok", &grok_opts, "reasoning_effort", "high"),
            Some(json!({"grok": {"reasoning_effort": "high"}}))
        );
        assert_eq!(
            build_acp_settings_payload("grok", &grok_opts, "mode", "plan"),
            None
        );
        let bokka_opts = vec![
            AcpConfigOption {
                id: "model".into(),
                name: "Model".into(),
                current_value: "plamo-3-chat".into(),
                choices: vec![],
            },
            AcpConfigOption {
                id: "profile".into(),
                name: "Profile".into(),
                current_value: "default".into(),
                choices: vec![],
            },
        ];
        assert_eq!(
            build_acp_settings_payload("bokka", &bokka_opts, "model", "qwen3-8b"),
            Some(json!({"bokka": {"model": "qwen3-8b"}}))
        );
        assert_eq!(
            build_acp_settings_payload("bokka", &bokka_opts, "profile", "namer"),
            Some(json!({"bokka": {"profile": "namer"}}))
        );
        assert_eq!(
            build_acp_settings_payload("bokka", &bokka_opts, "mode", "plan"),
            None
        );
    }

    #[test]
    fn codex_config_runtime_resolves_active_permission_choice() {
        let cfg: CodexConfigView = serde_json::from_value(json!({
            "models": [],
            "runtime": {
                "approval": "on-request",
                "sandbox": "workspace-write",
                "profile": ":workspace",
                "reviewer": "auto_review"
            }
        }))
        .unwrap();
        assert_eq!(cfg.current_permission_choice_id(), Some("auto-review"));

        let preset_cfg: CodexConfigView = serde_json::from_value(json!({
            "models": [],
            "runtime": {
                "approval": "never",
                "sandbox": "danger-full-access",
                "preset": "full-access",
                "profile": ":danger-full-access"
            }
        }))
        .unwrap();
        assert_eq!(
            preset_cfg.current_permission_choice_id(),
            Some("full-access")
        );
    }

    #[test]
    fn mcp_elicitation_omits_optional_empty_string_fields() {
        let elic = CodexElicitation {
            server_name: "demo".into(),
            message: "fill form".into(),
            url: None,
            fields: vec![
                CodexElicitationField {
                    id: "req_name".into(),
                    title: "Name".into(),
                    description: String::new(),
                    kind: "string".into(),
                    required: true,
                    options: vec![],
                    default_value: None,
                },
                CodexElicitationField {
                    id: "opt_email".into(),
                    title: "Email".into(),
                    description: String::new(),
                    kind: "string".into(),
                    required: false,
                    options: vec![],
                    default_value: None,
                },
            ],
        };
        let mut drafts = BTreeMap::new();
        drafts.insert("req_name".into(), "Alice".into());
        let (answers, can_submit) = evaluate_mcp_elicitation(&elic, &drafts, true);
        assert!(can_submit);
        assert_eq!(answers.get("req_name").map(String::as_str), Some("Alice"));
        assert!(
            !answers.contains_key("opt_email"),
            "optional empty string must be omitted"
        );
    }

    #[test]
    fn new_pane_choices_respects_order_hidden_and_quick() {
        let agents = default_pane_agents();
        let prefs = NewPanePrefs {
            order: vec!["shell".into(), "agy".into()],
            hidden: vec![PaneSlot {
                engine: "agy".into(),
                mode: "tui".into(),
            }],
            quick: Some(PaneSlot {
                engine: "agy".into(),
                mode: "gui".into(),
            }),
        };
        let choices = build_new_pane_choices(&agents, &prefs);
        assert_eq!(choices[0].engine, "shell");
        assert_eq!(choices[0].mode, "tui");
        assert!(!choices[0].quick);
        assert_eq!(choices[1].engine, "agy");
        assert_eq!(choices[1].mode, "gui");
        assert!(choices[1].quick);
        assert!(!choices.iter().any(|c| c.engine == "agy" && c.mode == "tui"));
    }

    #[test]
    fn truncated_history_notice_matches_only_the_exact_message() {
        assert!(is_truncated_history_notice(TRUNCATED_HISTORY_NOTICE));
        assert!(is_truncated_history_notice(
            "会話が長いため、古い部分と長い出力の一部を省いて表示しています"
        ));
        assert!(!is_truncated_history_notice(""));
        assert!(!is_truncated_history_notice("会話が長いため"));
        assert!(!is_truncated_history_notice(&format!(
            "{TRUNCATED_HISTORY_NOTICE}。"
        )));
    }

    #[test]
    fn replay_end_and_codex_history_increment_history_load_seq() {
        let mut state = ChatState::new();
        assert_eq!(state.history_load_seq, 0);

        state.fold_event(&json!({"kind": "replay_start"}));
        state.fold_event(&json!({"kind": "user_message", "text": "hello"}));
        state.fold_event(&json!({"kind": "message_chunk", "text": "world"}));
        assert_eq!(state.history_load_seq, 0);

        state.fold_event(&json!({"kind": "replay_end", "in_flight": false}));
        assert_eq!(state.history_load_seq, 1);

        state.fold_event(&json!({
            "kind": "codex_history",
            "thread_id": "t-1",
            "in_flight": false,
            "events": [
                {"kind": "user_message", "text": "q"},
                {"kind": "message_chunk", "text": "a"}
            ]
        }));
        assert_eq!(state.history_load_seq, 2);
    }

    #[test]
    fn read_attached_image_from_bytes_validates_format_empty_and_size() {
        let png = read_attached_image_from_bytes(1, "clip.png".into(), "image/png", b"\x89PNG")
            .expect("png ok");
        assert_eq!(png.media_type, "image/png");
        assert_eq!(png.bytes, 4);
        assert_eq!(png.data_base64, base64_encode(b"\x89PNG"));

        for (mt, ext) in [
            ("image/jpeg", "jpg"),
            ("image/webp", "webp"),
            ("image/gif", "gif"),
        ] {
            let ok = read_attached_image_from_bytes(2, format!("a.{ext}"), mt, b"data")
                .expect("supported format");
            assert_eq!(ok.media_type, mt);
        }

        assert!(
            read_attached_image_from_bytes(3, "a.tiff".into(), "image/tiff", b"II*").is_err(),
            "unsupported image/tiff must be rejected"
        );
        assert!(
            read_attached_image_from_bytes(4, "empty.png".into(), "image/png", b"").is_err(),
            "empty image bytes must be rejected"
        );
        assert!(
            read_attached_image_from_bytes(
                5,
                "huge.png".into(),
                "image/png",
                &vec![0u8; MAX_IMAGE_BYTES + 1]
            )
            .is_err(),
            "bytes over 5 MiB must be rejected"
        );
    }

    #[test]
    fn steer_engines_dispatch_submit_now_on_primary_and_enqueue_on_queue_intent() {
        for agent in ["claude", "agy", "grok"] {
            assert!(supports_steer(agent), "{agent} must support steer");
            let mut st = ChatState::new();
            st.fold_event(&json!({"kind": "message_chunk", "text": "working"}));
            assert!(st.is_streaming);

            assert_eq!(
                resolve_composer_mode(agent, &st),
                ComposerMode::SteerStreaming
            );
            assert_eq!(
                decide_composer_dispatch(agent, &st, SubmitIntent::Primary),
                ComposerDispatch::SubmitNow,
                "{agent}: Enter / 今すぐ送信 must submit immediately while streaming"
            );
            assert_eq!(
                decide_composer_dispatch(agent, &st, SubmitIntent::QueueAfterTurn),
                ComposerDispatch::EnqueueFollowup,
                "{agent}: 応答後に送信 must enqueue into pending_followups"
            );

            // While waiting on server ack (`SubmissionStatus::Sending`), block duplicate Primary steer,
            // while QueueAfterTurn remains available.
            assert!(st.begin_submission("req-1".into(), "steer 1".into(), vec![], false));
            assert_eq!(
                decide_composer_dispatch(agent, &st, SubmitIntent::Primary),
                ComposerDispatch::Blocked
            );
            assert_eq!(
                decide_composer_dispatch(agent, &st, SubmitIntent::QueueAfterTurn),
                ComposerDispatch::EnqueueFollowup
            );

            // Once acked, immediate steer is unlocked again even mid-turn.
            st.fold_event(&json!({"kind": "submit_result", "request_id": "req-1", "error": null}));
            assert_eq!(
                decide_composer_dispatch(agent, &st, SubmitIntent::Primary),
                ComposerDispatch::SubmitNow
            );
        }
    }

    #[test]
    fn non_steer_engines_queue_on_enter_and_flush_only_on_turn_completed_or_engine_exited() {
        for agent in ["opencode", "muse", "bokka", "vpcode"] {
            assert!(!supports_steer(agent), "{agent} must not support steer");
            let mut st = ChatState::new();
            st.fold_event(&json!({"kind": "message_chunk", "text": "working"}));
            assert_eq!(
                resolve_composer_mode(agent, &st),
                ComposerMode::QueueOnlyStreaming
            );
            assert_eq!(
                decide_composer_dispatch(agent, &st, SubmitIntent::Primary),
                ComposerDispatch::EnqueueFollowup
            );
            assert_eq!(
                decide_composer_dispatch(agent, &st, SubmitIntent::QueueAfterTurn),
                ComposerDispatch::EnqueueFollowup
            );
        }

        // Verify flush gating against question, permission_request, replay_start, error vs turn_completed & engine_exited.
        let mut st = ChatState::new();
        st.fold_event(&json!({"kind": "message_chunk", "text": "working"}));
        let img = AttachedImage::new(
            1,
            "shot.png".into(),
            "image/png".into(),
            "AAAA".into(),
            3,
            None,
        );
        st.enqueue_followup("first follow-up".into(), vec![img.clone()]);
        st.enqueue_followup("second follow-up".into(), vec![]);

        // `permission_request` sets `is_streaming = false`, MUST NOT flush.
        st.fold_event(&json!({
            "kind": "permission_request",
            "request_id": "perm-1",
            "tool_name": "Bash",
            "input": {"command": "ls"}
        }));
        assert!(!st.is_streaming);
        assert!(st.take_ready_followup().is_none());

        // `question` sets `is_streaming = false`, MUST NOT flush.
        st.mark_prompt_answered("perm-1", None, Some(PromptDecision::Allow));
        st.fold_event(&json!({
            "kind": "question",
            "request_id": "q-1",
            "questions": [{"question": "Continue?"}]
        }));
        assert!(st.take_ready_followup().is_none());

        // `replay_start` + historical `turn_completed` + `replay_end` MUST NOT flush.
        st.fold_event(&json!({"kind": "replay_start"}));
        st.fold_event(&json!({"kind": "turn_completed"}));
        st.fold_event(&json!({"kind": "replay_end", "in_flight": false}));
        assert!(st.take_ready_followup().is_none());

        // `error` MUST NOT auto-flush.
        st.fold_event(&json!({"kind": "error", "message": "boom"}));
        assert!(st.take_ready_followup().is_none());

        // Live `turn_completed` flushes ONLY the first item (preserving images).
        st.fold_event(&json!({"kind": "message_chunk", "text": "done"}));
        st.fold_event(&json!({"kind": "turn_completed"}));
        let first = st
            .take_ready_followup()
            .expect("first follow-up ready on turn_completed");
        assert_eq!(first.text, "first follow-up");
        assert_eq!(first.images, vec![img]);
        // Second item stays queued until the next turn completes.
        assert!(st.take_ready_followup().is_none());
        assert_eq!(st.pending_followups.len(), 1);

        // Live `engine_exited` flushes the remaining item (triggers respawn on submit).
        st.fold_event(&json!({"kind": "engine_exited", "message": "idle"}));
        let second = st
            .take_ready_followup()
            .expect("second follow-up ready on engine_exited");
        assert_eq!(second.text, "second follow-up");
        assert!(st.pending_followups.is_empty());
    }

    #[test]
    fn steer_sending_race_with_turn_completed_before_submit_result_does_not_double_fire_followup() {
        let mut st = ChatState::new();
        st.fold_event(&json!({"kind": "message_chunk", "text": "working"}));
        st.enqueue_followup("queued A".into(), vec![]);

        // User sends immediate steer B while turn 1 is still active.
        assert!(st.begin_submission("steer-b".into(), "steer B".into(), vec![], false));

        // Previous turn finishes BEFORE `submit_result(steer-b)` arrives.
        st.fold_event(&json!({"kind": "turn_completed"}));
        assert!(
            !st.followup_flush_armed,
            "turn_completed while a steer submission is in-flight must not arm queued followups"
        );
        assert!(st.take_ready_followup().is_none());

        // Now `submit_result(steer-b, ok)` arrives before B's first chunk: still must NOT flush A!
        st.fold_event(&json!({"kind": "submit_result", "request_id": "steer-b", "error": null}));
        assert!(st.submission.is_none());
        assert!(!st.followup_flush_armed);
        assert!(
            st.take_ready_followup().is_none(),
            "queued A must wait for steer B's own turn_completed"
        );

        // Once steer B's turn completes, queued A flushes cleanly.
        st.fold_event(&json!({"kind": "message_chunk", "text": "handling B"}));
        st.fold_event(&json!({"kind": "turn_completed"}));
        let flushed = st.take_ready_followup().expect("queued A ready after B");
        assert_eq!(flushed.text, "queued A");
    }

    #[test]
    fn mid_turn_steer_chunks_land_in_new_assistant_bubble_after_steered_user_message() {
        let mut st = ChatState::new();
        st.fold_event(&json!({"kind": "message_chunk", "text": "DONE"}));
        assert!(st.begin_submission("id-2".into(), "second".into(), vec![], false));
        st.fold_event(&json!({"kind": "submit_result", "request_id": "id-2", "error": null}));
        st.fold_event(&json!({"kind": "message_chunk", "text": "1"}));
        st.fold_event(&json!({"kind": "message_chunk", "text": " STEERED"}));
        st.fold_event(&json!({"kind": "turn_completed"}));

        assert!(!st.is_streaming);
        assert_eq!(st.items.len(), 3);
        assert!(matches!(&st.items[0], ChatItem::Assistant { text, .. } if text == "DONE"));
        assert!(matches!(&st.items[1], ChatItem::User { text, .. } if text == "second"));
        assert!(matches!(&st.items[2], ChatItem::Assistant { text, .. } if text == "1 STEERED"));
    }

    #[test]
    fn pending_followup_queue_supports_edit_pull_reorder_and_cancel() {
        let mut st = ChatState::new();
        let id1 = st.enqueue_followup("one".into(), vec![]);
        let id2 = st.enqueue_followup("two".into(), vec![]);
        let id3 = st.enqueue_followup("three".into(), vec![]);

        // Reorder: move id2 up, id3 up, boundary moves return false.
        assert!(!st.move_followup(id1, -1));
        assert!(!st.move_followup(id3, 1));
        assert!(st.move_followup(id2, -1));
        let texts: Vec<&str> = st
            .pending_followups
            .iter()
            .map(|f| f.text.as_str())
            .collect();
        assert_eq!(texts, vec!["two", "one", "three"]);

        assert!(st.move_followup(id2, 1));
        let texts: Vec<&str> = st
            .pending_followups
            .iter()
            .map(|f| f.text.as_str())
            .collect();
        assert_eq!(texts, vec!["one", "two", "three"]);

        // Pull-back / cancel by id.
        let removed = st.remove_followup(id2).expect("removed id2");
        assert_eq!(removed.text, "two");
        assert!(st.remove_followup(999).is_none());
        let texts: Vec<&str> = st
            .pending_followups
            .iter()
            .map(|f| f.text.as_str())
            .collect();
        assert_eq!(texts, vec!["one", "three"]);
    }

    #[test]
    fn codex_composer_dispatch_and_queue_action_payloads() {
        let mut st = ChatState::new();
        st.codex_queue = Some(CodexQueueView {
            thread_id: "th-1".into(),
            turn_id: Some("turn-42".into()),
            ready: true,
            items: vec![
                CodexQueuedInput {
                    id: "q1".into(),
                    client_id: "c1".into(),
                    text: "first".into(),
                    editable: true,
                },
                CodexQueuedInput {
                    id: "q2".into(),
                    client_id: "c2".into(),
                    text: "second".into(),
                    editable: false,
                },
            ],
            error: None,
        });

        assert_eq!(
            resolve_composer_mode("codex", &st),
            ComposerMode::CodexStreaming
        );
        assert_eq!(
            decide_composer_dispatch("codex", &st, SubmitIntent::Primary),
            ComposerDispatch::CodexSteer {
                thread_id: "th-1".into(),
                turn_id: "turn-42".into(),
            }
        );
        assert_eq!(
            decide_composer_dispatch("codex", &st, SubmitIntent::QueueAfterTurn),
            ComposerDispatch::CodexQueueAdd {
                thread_id: "th-1".into(),
            }
        );

        // When queue is not ready, both Codex steer and add are safely blocked.
        st.codex_queue.as_mut().unwrap().ready = false;
        assert_eq!(
            decide_composer_dispatch("codex", &st, SubmitIntent::Primary),
            ComposerDispatch::Blocked
        );
        assert_eq!(
            decide_composer_dispatch("codex", &st, SubmitIntent::QueueAfterTurn),
            ComposerDispatch::Blocked
        );

        // When streaming without turn_id yet, steer is blocked while queue add works if ready.
        st.is_streaming = true;
        st.codex_queue.as_mut().unwrap().ready = true;
        st.codex_queue.as_mut().unwrap().turn_id = None;
        assert_eq!(
            decide_composer_dispatch("codex", &st, SubmitIntent::Primary),
            ComposerDispatch::Blocked
        );
        assert_eq!(
            decide_composer_dispatch("codex", &st, SubmitIntent::QueueAfterTurn),
            ComposerDispatch::CodexQueueAdd {
                thread_id: "th-1".into(),
            }
        );

        // Codex queue payload builders.
        let items = &st.codex_queue.as_ref().unwrap().items;
        assert_eq!(
            build_codex_queue_reorder_payload(items, 0, 1),
            Some(json!({"kind": "reorder", "ids": ["q2", "q1"]}))
        );
        assert_eq!(
            build_codex_queue_reorder_payload(items, 1, -1),
            Some(json!({"kind": "reorder", "ids": ["q2", "q1"]}))
        );
        assert_eq!(build_codex_queue_reorder_payload(items, 0, -1), None);
        assert_eq!(build_codex_queue_reorder_payload(items, 1, 1), None);

        assert_eq!(
            build_codex_queue_update_payload("q1", "updated text"),
            Some(json!({"kind": "update", "id": "q1", "text": "updated text"}))
        );
        assert_eq!(build_codex_queue_update_payload("q1", "   "), None);
        assert_eq!(build_codex_queue_update_payload("", "ok"), None);

        assert_eq!(
            build_codex_queue_steer_payload("now", "turn-42", "cid-1", vec![]),
            json!({
                "kind": "steer",
                "text": "now",
                "turn_id": "turn-42",
                "client_id": "cid-1",
                "images": []
            })
        );
        assert_eq!(
            build_codex_queue_add_payload("later", "cid-2", vec![]),
            json!({
                "kind": "add",
                "text": "later",
                "client_id": "cid-2",
                "images": []
            })
        );
        assert_eq!(
            build_codex_queue_refresh_payload(),
            json!({"kind": "refresh"})
        );
    }

    #[test]
    fn live_turn_completed_clears_stale_codex_turn_id_and_failed_codex_input_is_recoverable() {
        let mut st = ChatState::new();
        st.is_streaming = true;
        st.codex_queue = Some(CodexQueueView {
            thread_id: "th-1".into(),
            turn_id: Some("turn-old".into()),
            ready: true,
            items: vec![],
            error: None,
        });

        // Live `turn_completed` clears `turn_id` and `ready` immediately so stale `turn-old`
        // can never be steered while `thread/queue/list` refresh is still in flight.
        st.fold_event(&json!({"kind": "turn_completed"}));
        let q = st.codex_queue.as_ref().unwrap();
        assert!(q.turn_id.is_none());
        assert!(!q.ready);
        assert_eq!(resolve_composer_mode("codex", &st), ComposerMode::Idle);

        // Failed `codex_input` RPC retains the user's draft text + attached images for recovery.
        let img = AttachedImage::new(
            7,
            "clip.png".into(),
            "image/png".into(),
            "AAAA".into(),
            3,
            None,
        );
        st.codex_input_request = Some("codex-q-1".into());
        st.begin_codex_input_draft("codex-q-1".into(), "save me".into(), vec![img.clone()]);
        st.fold_event(&json!({
            "kind": "codex_queue",
            "queue": null,
            "request_id": "codex-q-1",
            "error": "宛先ターンは終了または変更されています。入力は送信されていません。"
        }));
        assert!(st.codex_input_request.is_none());
        assert!(st.codex_input_error.is_some());
        let recovered = st
            .take_failed_codex_input()
            .expect("failed codex input draft must be preserved for recovery");
        assert_eq!(recovered.text, "save me");
        assert_eq!(recovered.images, vec![img]);
        assert!(st.codex_input_error.is_none());

        // Successful `codex_input` RPC discards the pending draft cleanly.
        st.codex_input_request = Some("codex-q-2".into());
        st.begin_codex_input_draft("codex-q-2".into(), "ok".into(), vec![]);
        st.fold_event(&json!({
            "kind": "codex_queue",
            "queue": null,
            "request_id": "codex-q-2",
            "error": null
        }));
        assert!(st.pending_codex_input.is_none());
        assert!(st.failed_codex_input.is_none());

        // `engine_exited` also clears `turn_id` and `ready` so Codex returns to `Idle`
        // and the next submit can respawn the host via `ConversationSubmit`.
        st.is_streaming = true;
        st.codex_queue = Some(CodexQueueView {
            thread_id: "th-1".into(),
            turn_id: Some("turn-2".into()),
            ready: true,
            items: vec![],
            error: None,
        });
        st.fold_event(&json!({"kind": "engine_exited", "message": "exited"}));
        let q = st.codex_queue.as_ref().unwrap();
        assert!(q.turn_id.is_none());
        assert!(!q.ready);
        assert_eq!(resolve_composer_mode("codex", &st), ComposerMode::Idle);
        assert_eq!(
            decide_composer_dispatch("codex", &st, SubmitIntent::Primary),
            ComposerDispatch::SubmitNow
        );
    }

    // mem_1Chw1tU86rXHVqTEfSNYhA: single-line sanitization & UTF-8 max_chars clamping
    #[test]
    fn format_one_liner_normalizes_multiline_whitespace_and_clamps_utf8_boundaries() {
        assert_eq!(format_one_liner("hello", 0), "");
        assert_eq!(format_one_liner("  \r\n\t  \n ", 32), "");
        assert_eq!(
            format_one_liner("line1\nline2\r\n\t  line3   line4", 64),
            "line1 line2 line3 line4"
        );
        // Never contains CR/LF/TAB.
        let sanitized = format_one_liner("first\r\nsecond\tthird\nfourth", 12);
        assert!(!sanitized.contains('\n'));
        assert!(!sanitized.contains('\r'));
        assert!(!sanitized.contains('\t'));
        assert!(sanitized.chars().count() <= 12);
        assert!(sanitized.ends_with('…'));

        // Exact UTF-8 Japanese character count boundaries.
        assert_eq!(format_one_liner("あいうえお", 5), "あいうえお");
        assert_eq!(format_one_liner("あいうえおか", 5), "あいうえ…");
        assert_eq!(format_one_liner("あいうえおか", 1), "…");
        assert_eq!(format_one_liner("あ", 1), "あ");

        // Dynamic max_chars resizing follows the requested limit cleanly.
        let long_jp =
            "ステータス詳細の\n複数行テキストを\t1行に正規化して切り詰めるテスト文字列です";
        let short = format_one_liner(long_jp, 16);
        let wide = format_one_liner(long_jp, 40);
        assert_eq!(short.chars().count(), 16);
        assert!(short.ends_with('…'));
        assert_eq!(
            wide,
            "ステータス詳細の 複数行テキストを 1行に正規化して切り詰めるテスト文字列です"
        );
    }

    #[test]
    fn activity_one_liners_respect_dynamic_max_chars_beyond_80() {
        let long_cmd = format!("cargo test {}", "a".repeat(120));
        let narrow = tool_one_liner_with_max("Bash", &json!({"command": long_cmd}), 24)
            .expect("narrow one-liner");
        assert!(narrow.chars().count() <= 24);
        assert!(narrow.ends_with('…'));

        let wide = tool_one_liner_with_max("Bash", &json!({"command": long_cmd}), 160)
            .expect("wide one-liner");
        assert_eq!(wide, long_cmd);

        let items = vec![ChatItem::Thinking {
            id: 1,
            text: format!("思考メモ\n2行目 {}", "あ".repeat(120)),
        }];
        let summary_narrow = summarize_activity_group_with_max(&items, &[0], true, 20);
        let liner_narrow = summary_narrow.liner.expect("narrow summary liner");
        assert!(!liner_narrow.contains('\n'));
        assert!(liner_narrow.chars().count() <= 20);
        assert!(liner_narrow.ends_with('…'));

        let summary_wide = summarize_activity_group_with_max(&items, &[0], true, 160);
        let liner_wide = summary_wide.liner.expect("wide summary liner");
        assert!(!liner_wide.contains('\n'));
        assert!(liner_wide.chars().count() > 80);
        assert!(liner_wide.chars().count() <= 160);
    }

    #[test]
    fn summarize_counts_error_tools_and_tracks_last_tool_error() {
        let tool = |id: u64, error: bool| ChatItem::Tool {
            id,
            call_id: format!("c{id}"),
            name: "Bash".to_string(),
            done: true,
            error,
            input: json!({"command": "ls"}),
            result: None,
            subagent: Vec::new(),
            task: None,
            interrupted: false,
        };
        // 途中 1 件エラー・最終成功
        let items = vec![tool(1, false), tool(2, true), tool(3, false)];
        let s = summarize_activity_group_with_max(&items, &[0, 1, 2], false, 80);
        assert_eq!((s.error_tools, s.last_tool_error), (1, false));
        // 最終エラー（複数）
        let items = vec![tool(1, true), tool(2, false), tool(3, true)];
        let s = summarize_activity_group_with_max(&items, &[0, 1, 2], false, 80);
        assert_eq!((s.error_tools, s.last_tool_error), (2, true));
        // 末尾の Thinking は last_tool_error を上書きしない
        let items = vec![
            tool(1, true),
            ChatItem::Thinking {
                id: 2,
                text: "考え中".to_string(),
            },
        ];
        let s = summarize_activity_group_with_max(&items, &[0, 1], false, 80);
        assert_eq!((s.error_tools, s.last_tool_error), (1, true));
        // ツール 0 件
        let s = summarize_activity_group_with_max(&[], &[], false, 80);
        assert_eq!((s.error_tools, s.last_tool_error), (0, false));
    }

    // ── PillSettleTracker ──

    fn pill(id: PillId) -> PillSettleKey {
        ("vp/lane/lead".to_string(), 1, id)
    }

    #[test]
    fn already_completed_pills_start_settled_without_motion() {
        let mut t = PillSettleTracker::default();
        t.begin_pane("vp/lane/lead", 1, 10.0);
        // 過去ログの完了済みピルは初回から 1.0 で、何も覚えない（RAF 0）
        for id in [PillId::Tool(1), PillId::ActivityGroup(2), PillId::Status] {
            assert_eq!(t.observe(pill(id), false, 10.0, false), 1.0);
        }
        assert_eq!(t.tracked(), 0);
        assert!(!t.has_live_settle(10.0));
    }

    #[test]
    fn live_pill_settles_once_then_forgets_and_stops_requesting_frames() {
        let mut t = PillSettleTracker::default();
        let key = pill(PillId::Tool(7));
        t.begin_pane("vp/lane/lead", 1, 0.0);
        assert_eq!(t.observe(key.clone(), true, 0.0, false), 0.0);
        assert!(
            !t.has_live_settle(0.0),
            "稼働中は Settle の描画要求をしない"
        );

        // 次の描画回で完了を観測 → Settle 開始（まだ Figure）
        t.begin_pane("vp/lane/lead", 1, 1.0);
        assert_eq!(t.observe(key.clone(), false, 1.0, false), 0.0);
        assert!(t.has_live_settle(1.0));

        // 途中は 0 < t < 1 で単調に進む
        t.begin_pane("vp/lane/lead", 1, 1.1);
        let mid = t.observe(key.clone(), false, 1.1, false);
        assert!(mid > 0.0 && mid < 1.0, "{mid}");
        t.begin_pane("vp/lane/lead", 1, 1.2);
        let later = t.observe(key.clone(), false, 1.2, false);
        assert!(later > mid, "{later} > {mid}");

        // 時間を過ぎたら 1.0 で確定して忘れる → RAF 0
        t.begin_pane("vp/lane/lead", 1, 1.0 + PILL_SETTLE_SECS);
        assert_eq!(
            t.observe(key.clone(), false, 1.0 + PILL_SETTLE_SECS, false),
            1.0
        );
        assert_eq!(t.tracked(), 0);
        assert!(!t.has_live_settle(1.0 + PILL_SETTLE_SECS));
        // 以後は静止のまま
        assert_eq!(t.observe(key, false, 5.0, false), 1.0);
    }

    #[test]
    fn reduced_motion_snaps_to_settled_immediately() {
        let mut t = PillSettleTracker::default();
        let key = pill(PillId::Status);
        t.begin_pane("vp/lane/lead", 1, 0.0);
        assert_eq!(t.observe(key.clone(), true, 0.0, true), 0.0);
        t.begin_pane("vp/lane/lead", 1, 0.5);
        assert_eq!(t.observe(key, false, 0.5, true), 1.0);
        assert_eq!(t.tracked(), 0);
        assert!(!t.has_live_settle(0.5));
    }

    #[test]
    fn pill_hidden_while_completing_does_not_animate_when_shown_again() {
        let mut t = PillSettleTracker::default();
        let key = pill(PillId::Tool(3));
        t.begin_pane("vp/lane/lead", 1, 0.0);
        t.observe(key.clone(), true, 0.0, false);
        // グループを畳んでいる間（Tool は描かれない）に描画回が進む
        for i in 1..=3 {
            t.begin_pane("vp/lane/lead", 1, f64::from(i));
        }
        assert_eq!(t.tracked(), 0, "見えていない稼働中の記録は捨てる");
        // 開き直した時には既に完了 → 静止
        assert_eq!(t.observe(key, false, 4.0, false), 1.0);
        assert!(!t.has_live_settle(4.0));
    }

    #[test]
    fn reactivated_pill_returns_to_figure_and_other_panes_are_isolated() {
        let mut t = PillSettleTracker::default();
        let key = pill(PillId::Status);
        t.begin_pane("vp/lane/lead", 1, 0.0);
        t.observe(key.clone(), true, 0.0, false);
        t.begin_pane("vp/lane/lead", 1, 0.1);
        assert_eq!(t.observe(key.clone(), false, 0.1, false), 0.0);
        // Settle の途中で再び稼働 → Figure に戻る
        t.begin_pane("vp/lane/lead", 1, 0.15);
        assert_eq!(t.observe(key.clone(), true, 0.15, false), 0.0);
        assert!(!t.has_live_settle(0.15));

        // 別ペイン（別 session）の同じ PillId は混ざらない
        let other: PillSettleKey = ("vp/lane/lead".to_string(), 2, PillId::Status);
        t.begin_pane("vp/lane/lead", 2, 0.2);
        assert_eq!(t.observe(other, false, 0.2, false), 1.0);
        // 他ペインの描画は lead/1 の稼働中の記録を捨てない
        assert_eq!(t.tracked(), 1);
    }

    fn real_png_bytes(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba(rgba));
        let mut out = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn attached_image_caches_gpui_thumbnail_once_and_preserves_value_equality() {
        let png = real_png_bytes(320, 240, [40, 120, 240, 255]);
        let a = read_attached_image_from_bytes(1, "shot.png".into(), "image/png", &png).unwrap();
        let b = read_attached_image_from_bytes(1, "shot.png".into(), "image/png", &png).unwrap();
        assert!(a.thumb_png.is_some());
        let thumb_ref_1 = a.thumbnail().expect("cached gpui::Image");
        let thumb_ref_2 = a.thumbnail().expect("cached gpui::Image");
        assert!(
            Arc::ptr_eq(thumb_ref_1, thumb_ref_2),
            "thumbnail() must return the same Arc<gpui::Image> across frames"
        );
        // Manual PartialEq compares attachment identity/payload, unaffected by gpui::Image atomic ID.
        assert_eq!(a, b);

        // Wire round-trip recovery reconstructs thumbnail cleanly.
        let recovered = AttachedImage::from_wire_image(9, "recovered.png".into(), a.to_wire());
        assert_eq!(recovered.bytes, png.len());
        assert!(recovered.thumbnail().is_some());
    }

    #[test]
    fn chat_state_retains_thumbnails_after_releasing_wire_base64_and_restores_on_replay() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ThumbCacheStore::new(tmp.path().join("chat-thumbs"));
        let png1 = real_png_bytes(200, 100, [240, 50, 50, 255]);
        let png2 = real_png_bytes(100, 200, [50, 200, 90, 255]);
        let att1 = read_attached_image_from_bytes(1, "one.png".into(), "image/png", &png1).unwrap();
        let att2 = read_attached_image_from_bytes(2, "two.png".into(), "image/png", &png2).unwrap();

        // 1) Live optimistic submission -> submit_result(ok) drops WireImage base64 but keeps thumbnails.
        let mut live = ChatState::with_thumb_cache(store.clone(), "vp/lane/lead", 1);
        store.record_submission(
            "vp/lane/lead",
            1,
            Some("req-1"),
            "スクショ見て",
            1,
            std::slice::from_ref(&att1.thumb_png),
        );
        assert!(live.begin_submission(
            "req-1".into(),
            "スクショ見て".into(),
            vec![att1.to_wire()],
            false,
        ));
        live.set_submission_thumbnails("req-1", vec![Arc::clone(att1.thumbnail().unwrap())]);
        live.fold_event(&json!({"kind": "submit_result", "request_id": "req-1", "error": null}));
        // Live echo must deduplicate without wiping thumbnails.
        live.fold_event(&json!({"kind": "user_message", "text": "スクショ見て"}));
        match &live.items[0] {
            ChatItem::User {
                image_count,
                images,
                thumbnails,
                ..
            } => {
                assert_eq!(*image_count, 1);
                assert!(
                    images.is_empty(),
                    "full base64 WireImage payload must be released after submit_result"
                );
                assert_eq!(thumbnails.len(), 1);
            }
            other => panic!("expected ChatItem::User, got {other:?}"),
        }

        // Record a second message with the SAME prompt text and 2 images (2nd having None thumb).
        store.record_submission(
            "vp/lane/lead",
            1,
            Some("req-2"),
            "スクショ見て",
            2,
            &[att2.thumb_png.clone(), None],
        );

        // Failed submission recorded before RPC error must be auto-removed from ThumbCacheStore.
        store.record_submission(
            "vp/lane/lead",
            1,
            Some("req-fail"),
            "失敗する送信",
            1,
            std::slice::from_ref(&att1.thumb_png),
        );
        assert!(live.begin_submission(
            "req-fail".into(),
            "失敗する送信".into(),
            vec![att1.to_wire()],
            false,
        ));
        live.fold_event(&json!({
            "kind": "submit_result",
            "request_id": "req-fail",
            "error": "daemon unavailable"
        }));
        assert_eq!(store.load_manifest("vp/lane/lead", 1).entries.len(), 2);

        // 2) Simulated vp-app restart: bound ChatState folds ReplayStart -> UserMessages -> ReplayEnd.
        let mut restarted = ChatState::with_thumb_cache(store.clone(), "vp/lane/lead", 1);
        restarted.fold_event(&json!({"kind": "replay_start"}));
        restarted.fold_event(&json!({"kind": "user_message", "text": "スクショ見て"}));
        restarted.fold_event(&json!({"kind": "message_chunk", "text": "1枚目確認"}));
        restarted.fold_event(&json!({"kind": "turn_completed"}));
        restarted.fold_event(&json!({"kind": "user_message", "text": "画像なしの質問"}));
        restarted.fold_event(&json!({"kind": "message_chunk", "text": "回答"}));
        restarted.fold_event(&json!({"kind": "turn_completed"}));
        restarted.fold_event(&json!({"kind": "user_message", "text": "スクショ見て"}));
        restarted.fold_event(&json!({"kind": "replay_end", "in_flight": false}));

        let users: Vec<(&str, usize, usize)> = restarted
            .items
            .iter()
            .filter_map(|item| match item {
                ChatItem::User {
                    text,
                    image_count,
                    thumbnails,
                    ..
                } => Some((text.as_str(), *image_count, thumbnails.len())),
                _ => None,
            })
            .collect();
        assert_eq!(
            users,
            vec![
                ("スクショ見て", 1, 1),
                ("画像なしの質問", 0, 0),
                ("スクショ見て", 2, 1),
            ]
        );
        if let ChatItem::User { thumbnails: t0, .. } = &restarted.items[0] {
            assert_eq!(t0[0].bytes(), &**att1.thumb_png.as_ref().unwrap());
        }
        if let ChatItem::User { thumbnails: t2, .. } = &restarted.items[4] {
            assert_eq!(t2[0].bytes(), &**att2.thumb_png.as_ref().unwrap());
        }

        // 3) Cold-start batch where ChatState::default() folded replay BEFORE ensure_thumb_cache_bound.
        let mut unbound_first = ChatState::new();
        unbound_first.fold_event(&json!({"kind": "replay_start"}));
        unbound_first.fold_event(&json!({"kind": "user_message", "text": "スクショ見て"}));
        unbound_first.fold_event(&json!({"kind": "user_message", "text": "画像なしの質問"}));
        unbound_first.fold_event(&json!({"kind": "user_message", "text": "スクショ見て"}));
        unbound_first.fold_event(&json!({"kind": "replay_end", "in_flight": false}));
        unbound_first.ensure_thumb_cache_bound(&store, "vp/lane/lead", 1);

        let cold_users: Vec<(&str, usize, usize)> = unbound_first
            .items
            .iter()
            .filter_map(|item| match item {
                ChatItem::User {
                    text,
                    image_count,
                    thumbnails,
                    ..
                } => Some((text.as_str(), *image_count, thumbnails.len())),
                _ => None,
            })
            .collect();
        assert_eq!(
            cold_users,
            vec![
                ("スクショ見て", 1, 1),
                ("画像なしの質問", 0, 0),
                ("スクショ見て", 2, 1),
            ]
        );
    }

    #[test]
    fn codex_submit_releases_unconfirmed_base64_restores_placeholder_history_and_syncs_queue_delete_reorder()
     {
        let tmp = tempfile::tempdir().unwrap();
        let store = ThumbCacheStore::new(tmp.path().join("chat-thumbs"));
        let png_a = real_png_bytes(180, 120, [240, 40, 40, 255]);
        let png_b = real_png_bytes(120, 180, [40, 120, 240, 255]);
        let att_a = read_attached_image_from_bytes(1, "a.png".into(), "image/png", &png_a).unwrap();
        let att_b = read_attached_image_from_bytes(2, "b.png".into(), "image/png", &png_b).unwrap();

        // 1) Codex optimistic SubmitNow (`is_codex == true`): `submit_result(ok)` must release
        //    base64 WireImage bytes from `unconfirmed_codex_inputs` as well as `ChatItem::User`.
        let mut st = ChatState::with_thumb_cache(store.clone(), "vp/lane/codex", 1);
        store.record_submission(
            "vp/lane/codex",
            1,
            Some("req-cx-1"),
            "スクショ見て",
            1,
            std::slice::from_ref(&att_a.thumb_png),
        );
        assert!(st.begin_submission(
            "req-cx-1".into(),
            "スクショ見て".into(),
            vec![att_a.to_wire()],
            true,
        ));
        st.set_submission_thumbnails("req-cx-1", vec![Arc::clone(att_a.thumbnail().unwrap())]);
        assert_eq!(st.unconfirmed_codex_inputs[0].images.len(), 1);
        st.fold_event(&json!({"kind": "submit_result", "request_id": "req-cx-1", "error": null}));
        assert!(
            st.unconfirmed_codex_inputs[0].images.is_empty(),
            "unconfirmed_codex_inputs must release multi-MB WireImage base64 payloads on submit_result ack"
        );

        // 2) Record an empty-text 2-image Codex turn, then fold real `codex_history` containing
        //    CodexHistory's `［テキスト以外の入力は省略されています］` placeholder lines.
        store.record_submission(
            "vp/lane/codex",
            1,
            Some("req-cx-2"),
            "",
            2,
            &[att_b.thumb_png.clone(), att_a.thumb_png.clone()],
        );
        st.fold_event(&json!({
            "kind": "codex_history",
            "thread_id": "th-cx",
            "user_message_ids": ["req-cx-1", "req-cx-2"],
            "in_flight": false,
            "events": [
                {
                    "kind": "user_message",
                    "text": "スクショ見て\n［テキスト以外の入力は省略されています］"
                },
                {"kind": "codex_message", "item_id": "m1", "text": "見えました", "append": false},
                {
                    "kind": "user_message",
                    "text": "［テキスト以外の入力は省略されています］\n［テキスト以外の入力は省略されています］"
                }
            ]
        }));

        let replayed_users: Vec<(&str, usize, usize)> = st
            .items
            .iter()
            .filter_map(|item| match item {
                ChatItem::User {
                    text,
                    image_count,
                    thumbnails,
                    ..
                } => Some((text.as_str(), *image_count, thumbnails.len())),
                _ => None,
            })
            .collect();
        assert_eq!(
            replayed_users,
            vec![("スクショ見て", 1, 1), ("", 2, 2)],
            "codex_history placeholder lines must match manifest entries and strip synthetic placeholder text"
        );

        // 3) CodexQueueAdd -> Delete drops q-1 before execution, and q-2 commits only on execution.
        st.enqueue_codex_submission_thumbnails(
            "codex-in-1".into(),
            "待機1",
            1,
            vec![att_a.thumb_png.clone()],
            vec![Arc::clone(att_a.thumbnail().unwrap())],
        );
        st.enqueue_codex_submission_thumbnails(
            "codex-in-2".into(),
            "待機2",
            1,
            vec![att_b.thumb_png.clone()],
            vec![Arc::clone(att_b.thumbnail().unwrap())],
        );
        st.fold_event(&json!({
            "kind": "codex_queue",
            "queue": {
                "thread_id": "th-cx",
                "turn_id": "turn-1",
                "ready": true,
                "items": [
                    {"id": "q-1", "client_id": "codex-in-1", "text": "待機1", "editable": false},
                    {"id": "q-2", "client_id": "codex-in-2", "text": "待機2", "editable": false}
                ]
            }
        }));

        // Delete q-1 ("取り消す").
        st.codex_input_request = Some("rpc-del".into());
        st.note_codex_queue_action(&json!({"kind": "delete", "id": "q-1"}));
        st.fold_event(
            &json!({"kind": "codex_queue", "queue": null, "request_id": "rpc-del", "error": null}),
        );

        // Execute q-2 via codex_history.
        st.fold_event(&json!({
            "kind": "codex_history",
            "thread_id": "th-cx",
            "user_message_ids": ["req-cx-1", "req-cx-2", "codex-in-2"],
            "in_flight": false,
            "events": [
                {"kind": "user_message", "text": "スクショ見て\n［テキスト以外の入力は省略されています］"},
                {"kind": "user_message", "text": "［テキスト以外の入力は省略されています］\n［テキスト以外の入力は省略されています］"},
                {"kind": "user_message", "text": "待機2\n［テキスト以外の入力は省略されています］"}
            ]
        }));

        let manifest = store.load_manifest("vp/lane/codex", 1);
        let texts: Vec<&str> = manifest
            .entries
            .iter()
            .map(|e| e.text_trimmed.as_str())
            .collect();
        assert_eq!(texts, vec!["スクショ見て", "", "待機2"]);
    }

    #[test]
    fn codex_queue_commits_to_manifest_strictly_in_execution_order_across_steer_and_non_head_start()
    {
        let tmp = tempfile::tempdir().unwrap();
        let store = ThumbCacheStore::new(tmp.path().join("chat-thumbs"));
        let png_q1 = real_png_bytes(40, 40, [240, 20, 20, 255]);
        let png_q2 = real_png_bytes(40, 40, [20, 240, 20, 255]);
        let png_s1 = real_png_bytes(40, 40, [20, 20, 240, 255]);
        let att_q1 =
            read_attached_image_from_bytes(1, "q1.png".into(), "image/png", &png_q1).unwrap();
        let att_q2 =
            read_attached_image_from_bytes(2, "q2.png".into(), "image/png", &png_q2).unwrap();
        let att_s1 =
            read_attached_image_from_bytes(3, "s1.png".into(), "image/png", &png_s1).unwrap();

        let mut st = ChatState::with_thumb_cache(store.clone(), "vp/lane/codex-order", 1);

        // Enqueue Q1 and Q2 with the EXACT SAME text ("これ見て") via CodexQueueAdd.
        st.enqueue_codex_submission_thumbnails(
            "cid-q1".into(),
            "これ見て",
            1,
            vec![att_q1.thumb_png.clone()],
            vec![Arc::clone(att_q1.thumbnail().unwrap())],
        );
        st.enqueue_codex_submission_thumbnails(
            "cid-q2".into(),
            "これ見て",
            1,
            vec![att_q2.thumb_png.clone()],
            vec![Arc::clone(att_q2.thumbnail().unwrap())],
        );
        // Unexecuted queue items must NOT pollute manifest.json before execution!
        assert!(
            store
                .load_manifest("vp/lane/codex-order", 1)
                .entries
                .is_empty(),
            "queued Codex items must not write to manifest.json before execution"
        );

        // Now user sends immediate CodexSteer S1 (also "これ見て"!) while Q1 & Q2 are still queued.
        store.record_submission(
            "vp/lane/codex-order",
            1,
            Some("cid-s1"),
            "これ見て",
            1,
            std::slice::from_ref(&att_s1.thumb_png),
        );
        st.register_pending_client_thumbnails(
            "cid-s1".into(),
            "これ見て",
            1,
            vec![Arc::clone(att_s1.thumbnail().unwrap())],
        );

        // CodexHistory for S1 arrives BEFORE codex_queue RPC ack: S1 must get png_s1 (NOT steal Q1!).
        st.fold_event(&json!({
            "kind": "codex_history",
            "thread_id": "th-order",
            "user_message_ids": ["cid-s1"],
            "in_flight": true,
            "events": [
                {"kind": "user_message", "text": "これ見て\n［テキスト以外の入力は省略されています］"}
            ]
        }));
        if let ChatItem::User { thumbnails, .. } = &st.items[0] {
            assert_eq!(thumbnails[0].bytes(), &**att_s1.thumb_png.as_ref().unwrap());
        } else {
            panic!("expected User item for S1");
        }

        // Next, user clicks "開始" (`start`) on non-head Q2 ahead of Q1, and CodexHistory arrives
        // BEFORE the `codex_queue` RPC ack!
        st.fold_event(&json!({
            "kind": "codex_history",
            "thread_id": "th-order",
            "user_message_ids": ["cid-s1", "cid-q2"],
            "in_flight": true,
            "events": [
                {"kind": "user_message", "text": "これ見て\n［テキスト以外の入力は省略されています］"},
                {"kind": "user_message", "text": "これ見て\n［テキスト以外の入力は省略されています］"}
            ]
        }));
        if let ChatItem::User { thumbnails, .. } = &st.items[1] {
            assert_eq!(thumbnails[0].bytes(), &**att_q2.thumb_png.as_ref().unwrap());
        } else {
            panic!("expected User item for Q2");
        }

        // Finally Q1 executes.
        st.fold_event(&json!({
            "kind": "codex_history",
            "thread_id": "th-order",
            "user_message_ids": ["cid-s1", "cid-q2", "cid-q1"],
            "in_flight": false,
            "events": [
                {"kind": "user_message", "text": "これ見て\n［テキスト以外の入力は省略されています］"},
                {"kind": "user_message", "text": "これ見て\n［テキスト以外の入力は省略されています］"},
                {"kind": "user_message", "text": "これ見て\n［テキスト以外の入力は省略されています］"}
            ]
        }));

        // Cold restart replay from disk must restore [S1, Q2, Q1] in true execution order!
        let mut restarted = ChatState::with_thumb_cache(store, "vp/lane/codex-order", 1);
        restarted.fold_event(&json!({"kind": "replay_start"}));
        for _ in 0..3 {
            restarted.fold_event(&json!({
                "kind": "user_message",
                "text": "これ見て\n［テキスト以外の入力は省略されています］"
            }));
        }
        restarted.fold_event(&json!({"kind": "replay_end", "in_flight": false}));
        let restored_bytes: Vec<&[u8]> = restarted
            .items
            .iter()
            .map(|item| match item {
                ChatItem::User { thumbnails, .. } => thumbnails[0].bytes(),
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(
            restored_bytes,
            vec![
                &**att_s1.thumb_png.as_ref().unwrap(),
                &**att_q2.thumb_png.as_ref().unwrap(),
                &**att_q1.thumb_png.as_ref().unwrap(),
            ]
        );
    }

    #[test]
    fn message_anchor_marks_the_reply_and_only_the_last_reply_of_a_turn_is_a_fork_point() {
        let mut st = ChatState::new();
        for ev in [
            serde_json::json!({"kind": "replay_start"}),
            serde_json::json!({"kind": "user_message", "text": "q1"}),
            serde_json::json!({"kind": "message_anchor", "message_id": "step-1"}),
            serde_json::json!({"kind": "message_chunk", "text": "a"}),
            serde_json::json!({"kind": "tool_call", "id": "t", "name": "Bash", "input": {}}),
            serde_json::json!({"kind": "message_anchor", "message_id": "step-3"}),
            serde_json::json!({"kind": "message_chunk", "text": "b"}),
            serde_json::json!({"kind": "message_chunk", "text": "c"}),
            serde_json::json!({"kind": "user_message", "text": "q2"}),
            serde_json::json!({"kind": "message_chunk", "text": "id なし"}),
            serde_json::json!({"kind": "replay_end", "in_flight": false}),
        ] {
            st.fold_event(&ev);
        }
        let anchors: Vec<_> = st
            .items
            .iter()
            .filter_map(|i| match i {
                ChatItem::Assistant { text, anchor, .. } => {
                    Some((text.as_str(), anchor.as_deref()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            anchors,
            [
                ("a", Some("step-1")),
                ("bc", Some("step-3")),
                ("id なし", None)
            ]
        );
        let id_of = |wanted: &str| {
            st.items
                .iter()
                .find(|i| matches!(i, ChatItem::Assistant { text, .. } if text == wanted))
                .map(ChatItem::item_id)
                .unwrap()
        };
        assert_eq!(st.fork_points(), HashSet::from([id_of("bc")]));

        // 応答の途中は、どこからも分岐させない。
        st.fold_event(&serde_json::json!({"kind": "message_chunk", "text": "続き"}));
        assert!(st.is_streaming);
        assert!(st.fork_points().is_empty());
        assert!(supports_fork("agy") && !supports_fork("claude"));
    }
}
