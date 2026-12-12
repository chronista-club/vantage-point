//! Full GPUI Agent Chat View (Wave 2-A):
//! - Engine settings & status bar (ACP dynamic options, Claude/Codex/Vpcode model/effort/permission)
//! - PlanWidget, Notices, ActivityTree grouped Thinking/Tool cards, GFM Markdown + `CreoSelectableText`
//! - Interactive cards: `ask_question` (`PromptCard`), `PermissionCard`, `PlanCard` (`ExitPlanMode`),
//!   `CodexInteractionCard` (approvals, questions, MCP elicitation)
//! - `SubagentDock`, `CodexQueue` bar, and multi-line `CreoTextarea` composer with image attachment & voice.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName,
    CreoIconSize, CreoInput, CreoListGap, CreoPill, CreoPillSize, CreoPillVariant, CreoScrollList,
    CreoSegmentOption, CreoSegmented, CreoSegmentedSize, CreoSelect, CreoSurface, SurfaceElevation,
    SurfacePadding, logical_px, primitives::textarea::Paste as TextareaPaste, to_hsla, to_rgba,
    tokens,
};
use gpui::{
    AnyElement, AppContext, ClipboardEntry, ClipboardItem, Context, Entity, EntityInputHandler,
    Focusable, ImageFormat, InteractiveElement, IntoElement, KeyDownEvent, Keystroke,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, div,
};

use super::markdown::{SelectableTextCache, render_markdown};
use super::model::{
    AcpConfigView, ActivitySegment, AttachedImage, ChatItem, ChatState, CodexInteraction,
    CodexQueueView, ComposerDispatch, ComposerMode, ConversationStatusKind, MAX_ATTACHED_IMAGES,
    MAX_TOOL_DISPLAY_CHARS, OTHER_LABEL, PendingFollowup, PermissionPrompt, PromptDecision,
    QuestionSpec, SubmitIntent, build_acp_settings_payload, build_claude_settings_payload,
    build_codex_queue_add_payload, build_codex_queue_refresh_payload,
    build_codex_queue_reorder_payload, build_codex_queue_steer_payload,
    build_codex_queue_update_payload, build_codex_settings_payload, build_vpcode_settings_payload,
    clamp_display_text, decide_composer_dispatch, evaluate_mcp_elicitation, format_bytes,
    format_one_liner, head_line, media_type_for_path, read_attached_image,
    read_attached_image_from_bytes, resolve_answer, resolve_composer_mode, segment_timeline,
    summarize_activity_group_with_max, tool_one_liner_with_max,
};
use crate::daemon_wire::LaneSessionEntryWire;
use crate::ui::VpShell;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VoiceUiPhase {
    #[default]
    Idle,
    Recording,
    Transcribing,
}

/// Distance from the bottom (in logical pixels) within which the chat timeline
/// is considered "near bottom" and eligible for automatic scroll follow.
pub const CHAT_AUTOSCROLL_THRESHOLD_PX: f32 = 48.0;

const CHAT_SCROLL_EPSILON_PX: f32 = 0.5;

/// Sanitize and clamp GPUI `ScrollHandle` vertical metrics to valid prepaint bounds:
/// - `max_offset_y`: clamped to `>= 0.0` (non-finite -> `0.0`)
/// - `offset_y`: clamped to `[-sanitized_max_offset_y, 0.0]` (`NaN` -> `0.0`; `+/-Inf` clamped into bounds)
///
/// GPUI's `ScrollEvent` handler (`gpui/src/elements/div.rs:3503-3507`) mutates
/// `scroll_offset.y += delta_y` unclamped and notifies the view before `prepaint`
/// clamps `scroll_offset.y` into `[-scroll_max.y, 0.0]` (`div.rs:2599`). Clamping
/// here prevents downward overscroll rebound from looking like an upward scroll.
#[must_use]
fn sanitize_scroll_metrics(offset_y: f32, max_offset_y: f32) -> (f32, f32) {
    let clamped_max = if max_offset_y.is_finite() && max_offset_y > 0.0 {
        max_offset_y
    } else {
        0.0
    };
    let clamped_offset = if offset_y.is_nan() {
        0.0
    } else {
        offset_y.clamp(-clamped_max, 0.0)
    };
    (clamped_offset, clamped_max)
}

/// Returns `true` when the GPUI `ScrollHandle` vertical offset is within
/// `threshold_px` of the bottom (or when the content is not vertically scrollable).
///
/// GPUI 0.3.0 `ScrollHandle` coordinate convention (`gpui/src/elements/div.rs`):
/// - `max_offset.y >= 0.0` (`(padded_content_size - bounds.size).max(0.0)`).
/// - `offset.y <= 0.0` at rest (`0.0` at top, `-max_offset.y` at bottom).
/// - Between a wheel event and the next `prepaint`, `offset.y` may momentarily
///   overshoot `0.0` or `-max_offset.y`, so we clamp it into `[-max_offset_y, 0.0]`.
#[must_use]
pub fn is_offset_near_bottom(offset_y: f32, max_offset_y: f32, threshold_px: f32) -> bool {
    let (clamped_offset_y, clamped_max_offset_y) = sanitize_scroll_metrics(offset_y, max_offset_y);
    if clamped_max_offset_y <= 1.0 {
        return true;
    }
    let distance_from_bottom = (clamped_max_offset_y + clamped_offset_y).max(0.0);
    let clamped_threshold = if threshold_px.is_finite() {
        threshold_px.max(0.0)
    } else if threshold_px == f32::INFINITY {
        f32::INFINITY
    } else {
        0.0
    };
    distance_from_bottom <= clamped_threshold
}

/// Compact fingerprint of rendered chat timeline content used to detect
/// streaming chunks, parallel tool/subagent updates, Codex interactions,
/// and tail card changes between frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ChatTimelineFingerprint {
    pub content_rev: u64,
    pub item_count: usize,
    pub is_streaming: bool,
    pub pending_followup_count: usize,
    pub pending_followup_len: usize,
}

impl ChatTimelineFingerprint {
    #[must_use]
    pub fn from_state(chat: &ChatState) -> Self {
        Self {
            content_rev: chat.content_rev,
            item_count: chat.items.len(),
            is_streaming: chat.is_streaming,
            pending_followup_count: chat.pending_followups.len(),
            pending_followup_len: chat.pending_followups.iter().map(|f| f.text.len()).sum(),
        }
    }
}

/// Result of inspecting a GPUI [`ClipboardItem`] for image attachments on paste (`⌘V` / `Ctrl+V`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClipboardPasteExtraction {
    /// Whether the clipboard contained any image entry or image-extension file path.
    pub has_image_content: bool,
    /// Successfully validated images ready to attach to the composer.
    pub images: Vec<AttachedImage>,
    /// User-facing validation error (e.g., unsupported format, >5 MiB, capacity exceeded).
    pub error: Option<String>,
    /// Explicit user text present alongside images (excluding Finder/Explorer auto-generated
    /// filename/path mirrors for `ExternalPaths`).
    pub text_to_insert: Option<String>,
    /// Whether the key event should stop propagating to `CreoTextarea`'s built-in Paste handler.
    pub should_stop_propagation: bool,
}

/// Returns `true` when `ks` matches the platform paste shortcut (`⌘V` on macOS,
/// `Ctrl+V` or `Shift+Insert` on non-macOS).
#[must_use]
pub(crate) fn is_paste_keystroke(ks: &Keystroke, is_macos: bool) -> bool {
    if is_macos {
        ks.modifiers.platform
            && !ks.modifiers.control
            && !ks.modifiers.alt
            && ks.key.eq_ignore_ascii_case("v")
    } else {
        let ctrl_v = ks.modifiers.control
            && !ks.modifiers.platform
            && !ks.modifiers.alt
            && !ks.modifiers.shift
            && ks.key.eq_ignore_ascii_case("v");
        let shift_insert = ks.modifiers.shift
            && !ks.modifiers.control
            && !ks.modifiers.platform
            && !ks.modifiers.alt
            && ks.key.eq_ignore_ascii_case("insert");
        ctrl_v || shift_insert
    }
}

/// Returns `true` when `ks` matches `Alt+Enter` (queue message for "応答後に送信").
#[must_use]
pub(crate) fn is_queue_submit_keystroke(ks: &Keystroke) -> bool {
    ks.modifiers.alt
        && !ks.modifiers.platform
        && !ks.modifiers.control
        && !ks.modifiers.shift
        && ks.key.eq_ignore_ascii_case("enter")
}

/// Detect whether `text` is merely Finder / Explorer's auto-generated filename or path mirror
/// accompanying `ClipboardEntry::ExternalPaths` (so image-file paste doesn't also dump filenames
/// into the composer textarea).
fn is_external_paths_mirror_text(text: &str, external_paths: &[PathBuf]) -> bool {
    if external_paths.is_empty() {
        return false;
    }
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return true;
    }
    lines.iter().all(|line| {
        let unquoted = line.trim_matches('"').trim_matches('\'');
        external_paths.iter().any(|path| {
            let full = path.display().to_string();
            let file_url = format!("file://{full}");
            let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let fstem = path.file_stem().and_then(|n| n.to_str()).unwrap_or("");
            unquoted == full
                || unquoted == file_url
                || (!fname.is_empty() && unquoted == fname)
                || (!fstem.is_empty() && unquoted == fstem)
        })
    })
}

/// Extract image attachments (and any non-mirror explicit text) from a GPUI [`ClipboardItem`].
///
/// When the clipboard has no image entries and no image-extension `ExternalPaths`, returns
/// `should_stop_propagation: false` so `CreoTextarea`'s standard text paste runs untouched.
#[must_use]
pub(crate) fn extract_clipboard_paste(
    item: &ClipboardItem,
    start_id: u64,
    existing_count: usize,
    image_capable: bool,
) -> ClipboardPasteExtraction {
    let mut raw_images = Vec::new();
    let mut all_external_paths: Vec<PathBuf> = Vec::new();
    let mut image_paths: Vec<PathBuf> = Vec::new();
    let mut explicit_text = String::new();

    for entry in item.entries() {
        match entry {
            ClipboardEntry::Image(img) => raw_images.push(img),
            ClipboardEntry::ExternalPaths(paths) => {
                for p in paths.paths() {
                    all_external_paths.push(p.clone());
                    if media_type_for_path(p).is_some() {
                        image_paths.push(p.clone());
                    }
                }
            }
            ClipboardEntry::String(s) => {
                explicit_text.push_str(s.text());
            }
        }
    }

    let has_image_content = !raw_images.is_empty() || !image_paths.is_empty();
    if !has_image_content {
        return ClipboardPasteExtraction {
            has_image_content: false,
            images: Vec::new(),
            error: None,
            text_to_insert: None,
            should_stop_propagation: false,
        };
    }

    if !image_capable {
        return ClipboardPasteExtraction {
            has_image_content: true,
            images: Vec::new(),
            error: Some("このエンジンは画像添付に対応していません".to_string()),
            text_to_insert: None,
            should_stop_propagation: true,
        };
    }

    let mut next_id = start_id;
    let mut remaining = MAX_ATTACHED_IMAGES.saturating_sub(existing_count);
    let mut images = Vec::new();
    let mut error: Option<String> = None;
    let mut seen_image_ids: HashSet<u64> = HashSet::new();

    for img in raw_images {
        if img.id != 0 && !seen_image_ids.insert(img.id) {
            continue;
        }
        if remaining == 0 {
            error.get_or_insert_with(|| {
                format!("画像は最大 {MAX_ATTACHED_IMAGES} 枚まで添付できます")
            });
            break;
        }
        match img.format {
            ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Webp | ImageFormat::Gif => {
                let filename = format!("clipboard-{next_id}.{}", img.format.extension());
                match read_attached_image_from_bytes(
                    next_id,
                    filename,
                    img.format.mime_type(),
                    &img.bytes,
                ) {
                    Ok(att) => {
                        images.push(att);
                        next_id += 1;
                        remaining -= 1;
                    }
                    Err(err) => {
                        error.get_or_insert(err);
                    }
                }
            }
            other => {
                error.get_or_insert_with(|| {
                    format!(
                        "対応していない画像形式です（{}。PNG / JPEG / WebP / GIF のみ対応）",
                        other.extension().to_ascii_uppercase()
                    )
                });
            }
        }
    }

    for path in &image_paths {
        if remaining == 0 {
            error.get_or_insert_with(|| {
                format!("画像は最大 {MAX_ATTACHED_IMAGES} 枚まで添付できます")
            });
            break;
        }
        match read_attached_image(next_id, path) {
            Ok(att) => {
                images.push(att);
                next_id += 1;
                remaining -= 1;
            }
            Err(err) => {
                error.get_or_insert(err);
            }
        }
    }

    let text_to_insert = if explicit_text.is_empty()
        || is_external_paths_mirror_text(&explicit_text, &all_external_paths)
    {
        None
    } else {
        Some(explicit_text)
    };

    ClipboardPasteExtraction {
        has_image_content: true,
        images,
        error,
        text_to_insert,
        should_stop_propagation: true,
    }
}

/// Returns `true` if a flushed pending follow-up belongs to the currently active `(lane, session)`.
#[must_use]
fn should_scroll_after_followup_flush(
    active: Option<&(String, u32)>,
    flushed_lane: &str,
    flushed_session: u32,
) -> bool {
    active.is_some_and(|(active_lane, active_session)| {
        active_lane == flushed_lane && *active_session == flushed_session
    })
}

/// Per-frame scroll action computed by [`ChatAutoScrollState::sync_frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChatScrollDecision {
    pub scroll_to_bottom: bool,
    pub show_jump_to_bottom: bool,
}

/// Pure state machine driving smart bottom-pinned auto-scroll for the GPUI chat timeline.
#[derive(Debug, Clone)]
pub struct ChatAutoScrollState {
    pub pinned_to_bottom: bool,
    pub active_scroll_target: Option<(String, u32)>,
    last_fingerprint: Option<ChatTimelineFingerprint>,
    last_history_load_seq: u64,
    last_offset_y: Option<f32>,
    last_max_offset_y: Option<f32>,
    force_scroll_next_frame: bool,
    just_scrolled_to_bottom: bool,
}

impl Default for ChatAutoScrollState {
    fn default() -> Self {
        Self {
            pinned_to_bottom: true,
            active_scroll_target: None,
            last_fingerprint: None,
            last_history_load_seq: 0,
            last_offset_y: None,
            last_max_offset_y: None,
            force_scroll_next_frame: false,
            just_scrolled_to_bottom: false,
        }
    }
}

impl ChatAutoScrollState {
    /// Unconditionally re-pin and request a scroll-to-bottom on the next render frame
    /// (used for user prompt submission, pending follow-up flush, and the jump button).
    pub fn request_scroll_to_bottom(&mut self) {
        self.pinned_to_bottom = true;
        self.force_scroll_next_frame = true;
    }

    /// Reconcile `active_scroll_target` on frames where `render_chat_view` does not run:
    /// - `None`: no Chat timeline is active (e.g. TUI session or no active lane) -> clear target
    ///   so returning to any Chat `(lane, session)` triggers a fresh scroll-to-bottom.
    /// - `Some((lane, session_key))`: a Chat `(lane, session)` is still active but temporarily
    ///   hidden (e.g. Board is maximized) -> preserve scroll state if it matches the existing
    ///   target, or clear target if the user switched lane/session while hidden.
    pub fn sync_inactive_target(&mut self, hidden_chat_target: Option<(&str, u32)>) {
        match hidden_chat_target {
            None => {
                self.active_scroll_target = None;
            }
            Some((lane, session_key)) => {
                if self
                    .active_scroll_target
                    .as_ref()
                    .is_some_and(|(prev_lane, prev_sess)| {
                        prev_lane != lane || *prev_sess != session_key
                    })
                {
                    self.active_scroll_target = None;
                }
            }
        }
    }

    /// Evaluate the current frame's target, timeline fingerprint, history load sequence,
    /// and `ScrollHandle` metrics (`offset().y`, `max_offset().y`).
    #[must_use]
    pub fn sync_frame(
        &mut self,
        lane: &str,
        session_key: u32,
        fingerprint: ChatTimelineFingerprint,
        history_load_seq: u64,
        offset_y: f32,
        max_offset_y: f32,
    ) -> ChatScrollDecision {
        let (clamped_offset_y, clamped_max_offset_y) =
            sanitize_scroll_metrics(offset_y, max_offset_y);
        let distance_from_bottom = (clamped_max_offset_y + clamped_offset_y).max(0.0);
        let near_bottom = is_offset_near_bottom(
            clamped_offset_y,
            clamped_max_offset_y,
            CHAT_AUTOSCROLL_THRESHOLD_PX,
        );

        let target_changed = self
            .active_scroll_target
            .as_ref()
            .is_none_or(|(prev_lane, prev_sess)| prev_lane != lane || *prev_sess != session_key);

        let prev_item_count = self.last_fingerprint.map_or(0, |fp| fp.item_count);
        let history_loaded = !target_changed && history_load_seq != self.last_history_load_seq;
        let populated_from_empty =
            !target_changed && prev_item_count == 0 && fingerprint.item_count > 0;
        let forced = std::mem::take(&mut self.force_scroll_next_frame);
        let was_just_scrolled = std::mem::take(&mut self.just_scrolled_to_bottom);

        let fingerprint_changed = self.last_fingerprint.is_none_or(|prev| prev != fingerprint);

        let mut should_scroll = false;

        if target_changed || history_loaded || populated_from_empty || forced {
            self.pinned_to_bottom = true;
            should_scroll = true;
        } else {
            if was_just_scrolled {
                // Previous frame's prepaint applied `scroll_offset.y = -scroll_max.y` (distance 0).
                // If the viewport is now away from exact bottom on a scrollable list, the user
                // scrolled upward after prepaint — unpin immediately so streaming won't trap them.
                let scrolled_up_after_jump =
                    clamped_max_offset_y > 1.0 && distance_from_bottom > CHAT_SCROLL_EPSILON_PX;
                self.pinned_to_bottom = !scrolled_up_after_jump;
            } else {
                let user_scrolled_up = distance_from_bottom > CHAT_SCROLL_EPSILON_PX
                    && self
                        .last_offset_y
                        .is_some_and(|prev_o| clamped_offset_y > prev_o + CHAT_SCROLL_EPSILON_PX);
                let user_scrolled_down = self
                    .last_offset_y
                    .is_some_and(|prev_o| clamped_offset_y + CHAT_SCROLL_EPSILON_PX < prev_o);
                let content_grew = self
                    .last_max_offset_y
                    .is_some_and(|prev_m| clamped_max_offset_y > prev_m);

                if clamped_max_offset_y <= 1.0 {
                    self.pinned_to_bottom = true;
                } else if user_scrolled_up {
                    // Any explicit upward user scroll unpins immediately (even within 48px)
                    // so fast streaming chunks cannot reset incremental scroll progress to 0px.
                    self.pinned_to_bottom = false;
                } else if near_bottom {
                    // Re-pin when the user scrolls back down into the bottom band or reaches
                    // exact bottom (not on partial layout shrink while paused unpinned).
                    if self.pinned_to_bottom
                        || user_scrolled_down
                        || distance_from_bottom <= CHAT_SCROLL_EPSILON_PX
                    {
                        self.pinned_to_bottom = true;
                    }
                } else if self.pinned_to_bottom {
                    // Pinned, not near bottom, and the user did NOT scroll up:
                    // if `max_offset_y` grew (long chunk / layout growth), stay pinned & catch up.
                    if content_grew {
                        should_scroll = true;
                    } else {
                        self.pinned_to_bottom = false;
                    }
                }
            }

            if fingerprint_changed && self.pinned_to_bottom {
                should_scroll = true;
            }
        }

        if target_changed {
            self.active_scroll_target = Some((lane.to_string(), session_key));
        }
        self.last_fingerprint = Some(fingerprint);
        self.last_history_load_seq = history_load_seq;
        // Treat `last_offset_y` as an anchor offset so repeated sub-epsilon ScrollEvents
        // (e.g. +0.4px/frame) accumulate past `CHAT_SCROLL_EPSILON_PX` instead of drifting
        // silently without tripping `user_scrolled_up` / `user_scrolled_down`.
        if target_changed || history_loaded || populated_from_empty || forced || should_scroll {
            self.last_offset_y = Some(clamped_offset_y);
        } else if was_just_scrolled {
            self.last_offset_y = Some(if distance_from_bottom <= CHAT_SCROLL_EPSILON_PX {
                -clamped_max_offset_y
            } else {
                clamped_offset_y
            });
        } else if self
            .last_offset_y
            .is_none_or(|prev_o| (clamped_offset_y - prev_o).abs() > CHAT_SCROLL_EPSILON_PX)
        {
            self.last_offset_y = Some(clamped_offset_y);
        } else if let Some(prev_o) = self.last_offset_y.as_mut() {
            *prev_o = prev_o.clamp(-clamped_max_offset_y, 0.0);
        }
        self.last_max_offset_y = Some(clamped_max_offset_y);
        if should_scroll {
            self.just_scrolled_to_bottom = true;
        }

        let show_jump_to_bottom =
            !self.pinned_to_bottom && !near_bottom && !should_scroll && fingerprint.item_count > 0;

        ChatScrollDecision {
            scroll_to_bottom: should_scroll,
            show_jump_to_bottom,
        }
    }
}

/// UI-only transient state owned by `VpShell` for the Agent Chat view.
pub struct ChatUiState {
    pub text_cache: SelectableTextCache,
    pub scroll: ChatAutoScrollState,
    pub copied_code_key: Option<String>,
    pub expanded_thinking: HashSet<u64>,
    pub expanded_tools: HashSet<u64>,
    pub expanded_activity_groups: HashSet<u64>,
    pub plan_expanded: bool,
    pub engine_bar_expanded: bool,
    pub prompt_selections: HashMap<String, HashMap<String, Vec<String>>>,
    pub prompt_other_inputs: HashMap<(String, String), Entity<CreoInput>>,
    pub codex_field_inputs: HashMap<(String, String), Entity<CreoInput>>,
    pub codex_queue_edit_inputs: HashMap<(String, u32, String), Entity<CreoInput>>,
    /// Tracks an in-flight Codex queue `update` RPC (`(lane, session) -> (request_id, item_id)`)
    /// so the inline edit box stays open if the RPC fails and closes cleanly on success.
    pub pending_codex_edit_close: HashMap<(String, u32), (String, String)>,
    /// Per-`(lane, session)` composer image attachments so switching lanes/sessions never leaks
    /// pending images into another conversation.
    pub attached_images_by_session: HashMap<(String, u32), Vec<AttachedImage>>,
    pub next_image_id: u64,
    /// Per-`(lane, session)` attachment validation error banner.
    pub attachment_errors_by_session: HashMap<(String, u32), String>,
    pub voice_phase: VoiceUiPhase,
    pub voice_error: Option<String>,
    pub new_pane_menu_open: bool,
    pub codex_perm_options_requested: HashSet<(String, u32)>,
    pub pending_codex_full_access: Option<(String, u32, String)>,
}

impl Default for ChatUiState {
    fn default() -> Self {
        Self {
            text_cache: SelectableTextCache::default(),
            scroll: ChatAutoScrollState::default(),
            copied_code_key: None,
            expanded_thinking: HashSet::new(),
            expanded_tools: HashSet::new(),
            expanded_activity_groups: HashSet::new(),
            plan_expanded: true,
            engine_bar_expanded: false,
            prompt_selections: HashMap::new(),
            prompt_other_inputs: HashMap::new(),
            codex_field_inputs: HashMap::new(),
            codex_queue_edit_inputs: HashMap::new(),
            pending_codex_edit_close: HashMap::new(),
            attached_images_by_session: HashMap::new(),
            next_image_id: 1,
            attachment_errors_by_session: HashMap::new(),
            voice_phase: VoiceUiPhase::Idle,
            voice_error: None,
            new_pane_menu_open: false,
            codex_perm_options_requested: HashSet::new(),
            pending_codex_full_access: None,
        }
    }
}

impl ChatUiState {
    pub fn ensure_prompt_other_input(
        &mut self,
        request_id: &str,
        question: &str,
        cx: &mut Context<VpShell>,
    ) -> Entity<CreoInput> {
        let key = (request_id.to_string(), question.to_string());
        if let Some(existing) = self.prompt_other_inputs.get(&key) {
            return existing.clone();
        }
        let entity = cx.new(|cx| CreoInput::new("回答を入力…", cx));
        cx.observe(&entity, |_shell, _input, cx| {
            cx.notify();
        })
        .detach();
        self.prompt_other_inputs.insert(key, entity.clone());
        entity
    }

    pub fn ensure_codex_field_input(
        &mut self,
        request_id: &str,
        field_id: &str,
        initial: &str,
        placeholder: &str,
        cx: &mut Context<VpShell>,
    ) -> Entity<CreoInput> {
        let key = (request_id.to_string(), field_id.to_string());
        if let Some(existing) = self.codex_field_inputs.get(&key) {
            return existing.clone();
        }
        let req = request_id.to_string();
        let fid = field_id.to_string();
        let init = initial.to_string();
        let mut last_seen = init.clone();
        let ph = placeholder.to_string();
        let entity = cx.new(|cx| CreoInput::new(ph, cx).with_text(init));
        cx.observe(&entity, move |shell, input, cx| {
            let val = input.read(cx).text().to_string();
            if val != last_seen {
                last_seen = val.clone();
                shell.set_active_codex_draft(&req, &fid, val, cx);
            }
        })
        .detach();
        self.codex_field_inputs.insert(key, entity.clone());
        entity
    }

    pub fn clear_prompt_state(&mut self, request_id: &str) {
        self.prompt_selections.remove(request_id);
        self.prompt_other_inputs
            .retain(|(rid, _), _| rid != request_id);
        self.codex_field_inputs
            .retain(|(rid, _), _| rid != request_id);
    }

    pub fn prune_stale_codex_queue_edits(
        &mut self,
        lane: &str,
        session_key: u32,
        chat: &ChatState,
    ) {
        let session_id = (lane.to_string(), session_key);
        if let Some((pending_req, item_id)) =
            self.pending_codex_edit_close.get(&session_id).cloned()
            && chat.codex_input_request.as_deref() != Some(pending_req.as_str())
        {
            self.pending_codex_edit_close.remove(&session_id);
            if chat.codex_input_error.is_none() {
                self.codex_queue_edit_inputs
                    .remove(&(lane.to_string(), session_key, item_id));
            }
        }
        let queue = chat.codex_queue.as_ref();
        self.codex_queue_edit_inputs.retain(|(l, s, item_id), _| {
            if l != lane || *s != session_key {
                return true;
            }
            queue.is_some_and(|q| {
                q.items
                    .iter()
                    .any(|item| item.id == *item_id && item.editable)
            })
        });
    }

    #[must_use]
    pub fn attached_images_for(&self, lane: &str, session_key: u32) -> &[AttachedImage] {
        self.attached_images_by_session
            .get(&(lane.to_string(), session_key))
            .map_or(&[], Vec::as_slice)
    }

    pub fn take_attached_images_for(&mut self, lane: &str, session_key: u32) -> Vec<AttachedImage> {
        self.attached_images_by_session
            .remove(&(lane.to_string(), session_key))
            .unwrap_or_default()
    }

    pub fn push_attached_image(
        &mut self,
        lane: &str,
        session_key: u32,
        mut img: AttachedImage,
    ) -> Result<(), String> {
        let key = (lane.to_string(), session_key);
        let current_len = self
            .attached_images_by_session
            .get(&key)
            .map_or(0, Vec::len);
        if current_len >= MAX_ATTACHED_IMAGES {
            return Err(format!(
                "画像は最大 {MAX_ATTACHED_IMAGES} 枚まで添付できます"
            ));
        }
        let id = self.next_image_id;
        self.next_image_id += 1;
        img.id = id;
        self.attached_images_by_session
            .entry(key)
            .or_default()
            .push(img);
        Ok(())
    }

    pub fn remove_attached_image_for(&mut self, lane: &str, session_key: u32, id: u64) {
        let key = (lane.to_string(), session_key);
        let empty = if let Some(list) = self.attached_images_by_session.get_mut(&key) {
            list.retain(|img| img.id != id);
            list.is_empty()
        } else {
            true
        };
        if empty {
            self.attached_images_by_session.remove(&key);
            self.attachment_errors_by_session.remove(&key);
        }
    }

    #[must_use]
    pub fn attachment_error_for(&self, lane: &str, session_key: u32) -> Option<&str> {
        self.attachment_errors_by_session
            .get(&(lane.to_string(), session_key))
            .map(String::as_str)
    }

    pub fn set_attachment_error(&mut self, lane: &str, session_key: u32, error: Option<String>) {
        let key = (lane.to_string(), session_key);
        match error {
            Some(msg) => {
                self.attachment_errors_by_session.insert(key, msg);
            }
            None => {
                self.attachment_errors_by_session.remove(&key);
            }
        }
    }
}

/// Pure guard validating whether a Codex queue item edit can be saved right now
/// (shared between the `保存` button and `CreoInput::on_submit` Enter handler).
#[must_use]
fn can_save_codex_queue_edit(chat: &ChatState, thread_id: &str, item_id: &str) -> bool {
    if chat.codex_input_request.is_some() {
        return false;
    }
    chat.codex_queue.as_ref().is_some_and(|q| {
        q.ready
            && q.thread_id == thread_id
            && q.items
                .iter()
                .any(|item| item.id == item_id && item.editable)
    })
}

/// Render the full GPUI Agent Chat workspace for `(lane, session)`.
pub(crate) fn render_chat_view(
    shell: &mut VpShell,
    lane: &str,
    session_key: u32,
    session_entry: Option<&LaneSessionEntryWire>,
    cwd: &str,
    _window: &mut Window,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let chat = shell
        .ui
        .chat_models
        .get(lane)
        .and_then(|sessions| sessions.get(&session_key))
        .cloned()
        .unwrap_or_default();

    let is_attached = shell.ui.sessions.conversation_sessions.contains_key(lane);
    let event_count = shell.ui.chat_event_counts.get(lane).copied().unwrap_or(0);
    let image_capable = session_entry.is_none_or(|s| s.image_capable);

    let timeline_fp = ChatTimelineFingerprint::from_state(&chat);
    let scroll_decision = shell.chat_ui.scroll.sync_frame(
        lane,
        session_key,
        timeline_fp,
        chat.history_load_seq,
        f32::from(shell.chat_scroll.offset().y),
        f32::from(shell.chat_scroll.max_offset().y),
    );
    if scroll_decision.scroll_to_bottom {
        shell.chat_scroll.scroll_to_bottom();
    }

    shell.chat_ui.text_cache.begin_frame();

    // 1. Compact Status & Engine Settings Bar
    let status_and_engine = render_status_and_engine_bar(
        shell,
        lane,
        session_key,
        session_entry,
        &chat,
        is_attached,
        event_count,
        cwd,
        cx,
    );

    // 2. Notices Banner
    let notices_el = render_notices(lane, session_key, &chat, cx);

    // 3. PlanWidget
    let plan_el = render_plan_widget(shell, &chat, cx);

    // 4. Conversation Timeline (`CreoScrollList`)
    let timeline_elements = render_timeline_items(shell, lane, session_key, &chat, cx);
    let chat_list = CreoScrollList::new("ws-chat-scroll")
        .gap(CreoListGap::S)
        .padding(SurfacePadding::M)
        .aria_label("Agent Conversation Timeline")
        .track_scroll(&shell.chat_scroll)
        .empty_text("会話イベント待機中 — 下の入力欄からメッセージを送信できます（Enter 送信 / Shift+Enter 改行）")
        .children(timeline_elements);

    // 4.5. Jump-to-bottom bar when user scrolled up to read history
    let jump_to_bottom_bar = scroll_decision
        .show_jump_to_bottom
        .then(|| render_jump_to_bottom_bar(&chat, cx));

    // 5. SubagentDock (running subagents)
    let subagent_dock = render_subagent_dock(&chat, cx);

    // 6. Codex Interactions (unmatched requests) & CodexQueue
    shell
        .chat_ui
        .prune_stale_codex_queue_edits(lane, session_key, &chat);
    let codex_dock = render_codex_dock(shell, lane, session_key, &chat, cx);

    // 6.5. Generic Pending Follow-up Queue Dock (shown immediately above the Composer)
    let pending_followup_dock = render_pending_followup_dock(shell, lane, session_key, &chat, cx);

    // 7. Composer (`CreoTextarea` + Image Attachments + Voice + Send/Steer/Queue/Stop)
    let composer = render_composer(
        shell,
        lane,
        session_key,
        session_entry,
        &chat,
        image_capable,
        cx,
    );

    shell.chat_ui.text_cache.end_frame();

    let mut root = div()
        .flex_1()
        .min_h_0()
        .w_full()
        .flex()
        .flex_col()
        .child(status_and_engine);

    if let Some(n) = notices_el {
        root = root.child(n);
    }
    if let Some(p) = plan_el {
        root = root.child(p);
    }
    root = root.child(chat_list);
    if let Some(jump) = jump_to_bottom_bar {
        root = root.child(jump);
    }
    if let Some(sd) = subagent_dock {
        root = root.child(sd);
    }
    if let Some(cd) = codex_dock {
        root = root.child(cd);
    }
    if let Some(pf) = pending_followup_dock {
        root = root.child(pf);
    }
    root.child(composer).into_any_element()
}

fn render_jump_to_bottom_bar(chat: &ChatState, cx: &mut Context<VpShell>) -> AnyElement {
    let theme = cx.creo_theme();
    let label = if chat.is_streaming {
        "↓ 応答中… 最新へ移動"
    } else {
        "↓ 最新のメッセージへ移動"
    };
    let variant = if chat.is_streaming {
        CreoButtonVariant::Primary
    } else {
        CreoButtonVariant::Secondary
    };
    div()
        .w_full()
        .flex_shrink_0()
        .px(logical_px(tokens::SPACING_M))
        .py(logical_px(tokens::SPACING_XS))
        .border_t_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .bg(to_rgba(theme.surface_bg_subtle))
        .flex()
        .items_center()
        .justify_center()
        .child(
            CreoButton::new("chat-scroll-to-bottom", label)
                .variant(variant)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(|shell, _ev, _win, cx| {
                    shell.scroll_chat_to_bottom(cx);
                })),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_status_and_engine_bar(
    shell: &VpShell,
    lane: &str,
    session_key: u32,
    session_entry: Option<&LaneSessionEntryWire>,
    chat: &ChatState,
    is_attached: bool,
    event_count: usize,
    cwd: &str,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let editor_metrics = crate::ui::editor_host::read_editor_metrics(&shell.editor_host, cx);
    let status_max = editor_metrics.chat_status_max_chars;
    let status = chat.derive_status();
    let status_variant = match status.kind {
        ConversationStatusKind::Streaming
        | ConversationStatusKind::Thinking
        | ConversationStatusKind::Tool => CreoPillVariant::Brand,
        ConversationStatusKind::Awaiting => CreoPillVariant::Warning,
        ConversationStatusKind::Error => CreoPillVariant::Error,
        ConversationStatusKind::Idle => {
            if is_attached {
                CreoPillVariant::Success
            } else {
                CreoPillVariant::Neutral
            }
        }
    };
    let status_text = match status.detail {
        Some(detail) => {
            let clamped_detail = format_one_liner(&detail, status_max);
            if clamped_detail.is_empty() {
                status.label
            } else {
                format!("{} · {clamped_detail}", status.label)
            }
        }
        None => status.label,
    };

    let has_engine_controls = session_has_engine_controls(session_entry, chat);
    let expanded = shell.chat_ui.engine_bar_expanded;

    let mut left_pills = div()
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            div().flex_shrink_0().whitespace_nowrap().child(
                CreoPill::new(SharedString::from(status_text))
                    .variant(status_variant)
                    .size(CreoPillSize::S),
            ),
        );

    if let Some(model) = chat.header_model.as_deref().filter(|s| !s.is_empty()) {
        left_pills = left_pills.child(
            div().flex_shrink_0().whitespace_nowrap().child(
                CreoPill::new(SharedString::from(model.to_string()))
                    .variant(CreoPillVariant::Info)
                    .size(CreoPillSize::S),
            ),
        );
    }
    if let Some(pm) = chat.permission_mode.as_deref().filter(|s| !s.is_empty()) {
        left_pills = left_pills.child(
            div().flex_shrink_0().whitespace_nowrap().child(
                CreoPill::new(SharedString::from(format!("perm: {pm}")))
                    .variant(CreoPillVariant::Neutral)
                    .size(CreoPillSize::S),
            ),
        );
    }
    if let Some(pct) = chat.context_pct() {
        let variant = if pct >= 85 {
            CreoPillVariant::Warning
        } else {
            CreoPillVariant::Neutral
        };
        left_pills = left_pills.child(
            div().flex_shrink_0().whitespace_nowrap().child(
                CreoPill::new(SharedString::from(format!("ctx {pct}%")))
                    .variant(variant)
                    .size(CreoPillSize::S),
            ),
        );
    }
    if let Some(cost) = chat.cost_usd {
        left_pills = left_pills.child(
            div().flex_shrink_0().whitespace_nowrap().child(
                CreoPill::new(SharedString::from(format!("${cost:.3}")))
                    .variant(CreoPillVariant::Neutral)
                    .size(CreoPillSize::S),
            ),
        );
    }
    if let Some(now) = chat.now_line.as_deref() {
        let clamped_now = format_one_liner(now, status_max);
        if !clamped_now.is_empty() {
            left_pills = left_pills.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .whitespace_nowrap()
                    .truncate()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_secondary))
                    .child(SharedString::from(clamped_now)),
            );
        }
    }

    let mut right_row = div()
        .flex_shrink_0()
        .whitespace_nowrap()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            CreoPill::new(SharedString::from(format!("ev {event_count}")))
                .variant(CreoPillVariant::Neutral)
                .size(CreoPillSize::S),
        );

    if let Some(reg) = crate::ui::workspace::find_lane_sessions(&shell.ui.sidebar_state, lane) {
        if crate::ui::workspace::can_promote_session_to_lead(reg, session_key) {
            let promote_lane = lane.to_string();
            let promote_label = crate::ui::workspace::promote_lead_button_label(
                shell.ui.settings.show_shortcut_hints_enabled(),
                cfg!(target_os = "macos"),
            );
            right_row = right_row.child(
                div().flex_shrink_0().whitespace_nowrap().child(
                    CreoButton::new("chat-promote-lead-btn", SharedString::from(promote_label))
                        .variant(CreoButtonVariant::Secondary)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(move |shell, _ev, _win, cx| {
                            shell.promote_session_to_lead(promote_lane.clone(), session_key, cx);
                        })),
                ),
            );
        } else if crate::ui::workspace::should_show_lead_badge(reg, session_key) {
            right_row = right_row.child(
                div().flex_shrink_0().whitespace_nowrap().child(
                    CreoPill::new("★ Lead")
                        .variant(CreoPillVariant::Brand)
                        .size(CreoPillSize::S),
                ),
            );
        }
    }

    if has_engine_controls {
        let toggle_lane = lane.to_string();
        let codex_needs_perm_options = chat
            .codex_config
            .as_ref()
            .is_some_and(|c| c.permission_choices.is_none());
        let codex_thread = chat
            .history_thread_id
            .clone()
            .or_else(|| chat.header_session_id.clone());
        right_row = right_row.child(
            CreoButton::new(
                "chat-toggle-engine-bar",
                if expanded {
                    "設定を閉じる"
                } else {
                    "Engine 設定"
                },
            )
            .variant(CreoButtonVariant::Ghost)
            .size(CreoButtonSize::S)
            .selected(expanded)
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                shell.chat_ui.engine_bar_expanded = !shell.chat_ui.engine_bar_expanded;
                if shell.chat_ui.engine_bar_expanded
                    && codex_needs_perm_options
                    && let Some(tid) = codex_thread.clone()
                    && shell
                        .chat_ui
                        .codex_perm_options_requested
                        .insert((toggle_lane.clone(), session_key))
                {
                    shell.send_codex_input(
                        toggle_lane.clone(),
                        session_key,
                        tid,
                        serde_json::json!({ "kind": "permission_options" }),
                        cx,
                    );
                    return;
                }
                cx.notify();
            })),
        );
    }

    let mut wrapper = div()
        .w_full()
        .px(logical_px(tokens::SPACING_M))
        .py(logical_px(tokens::SPACING_XS))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            div()
                .w_full()
                .min_w_0()
                .overflow_hidden()
                .flex()
                .items_center()
                .justify_between()
                .gap(logical_px(tokens::SPACING_S))
                .child(left_pills)
                .child(right_row),
        );

    if expanded
        && let Some(panel) =
            render_engine_controls(shell, lane, session_key, session_entry, chat, cx)
    {
        wrapper = wrapper.child(panel);
    } else if !cwd.is_empty() && chat.items.is_empty() {
        wrapper = wrapper.child(
            div()
                .w_full()
                .min_w_0()
                .whitespace_nowrap()
                .truncate()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(cwd.to_string())),
        );
    }

    wrapper.into_any_element()
}

fn session_has_engine_controls(entry: Option<&LaneSessionEntryWire>, chat: &ChatState) -> bool {
    let Some(entry) = entry else {
        return chat.codex_config.is_some();
    };
    entry.acp_config.is_some()
        || !entry.model_choices.is_empty()
        || !entry.effort_choices.is_empty()
        || !entry.permission_choices.is_empty()
        || chat.codex_config.is_some()
}

fn render_engine_controls(
    shell: &VpShell,
    lane: &str,
    session_key: u32,
    entry: Option<&LaneSessionEntryWire>,
    chat: &ChatState,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    let theme = cx.creo_theme();
    let mut controls = div()
        .w_full()
        .p(logical_px(tokens::SPACING_S))
        .rounded(logical_px(tokens::RADIUS_S))
        .bg(to_rgba(theme.surface_bg_subtle))
        .border_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_S));

    let mut any_added = false;
    let agent = entry.map(|e| e.agent.as_str()).unwrap_or("");

    // 1. ACP dynamic options (`agy`, `grok`, `opencode`, `muse`)
    if let Some(acp_val) = entry.and_then(|e| e.acp_config.as_ref())
        && let Ok(acp) = serde_json::from_value::<AcpConfigView>(acp_val.clone())
    {
        if let Some(err) = acp.error.as_deref() {
            controls = controls.child(
                CreoPill::new(SharedString::from(err.to_string()))
                    .variant(CreoPillVariant::Error)
                    .size(CreoPillSize::S),
            );
            any_added = true;
        }
        if let Some(notice) = acp.notice.as_ref() {
            controls = controls.child(
                CreoPill::new(SharedString::from(notice.message.clone()))
                    .variant(CreoPillVariant::Info)
                    .size(CreoPillSize::S),
            );
            any_added = true;
        }
        let all_options = acp.options.clone();
        for opt in &acp.options {
            if opt.choices.is_empty() {
                continue;
            }
            let selected_idx = opt
                .choices
                .iter()
                .position(|c| c.value == opt.current_value)
                .unwrap_or(0);
            let values: Vec<String> = opt.choices.iter().map(|c| c.value.clone()).collect();
            let labels: Vec<String> = opt.choices.iter().map(|c| c.name.clone()).collect();
            let lane_owned = lane.to_string();
            let agent_owned = agent.to_string();
            let opt_id = opt.id.clone();
            let snapshot_opts = all_options.clone();
            let weak = cx.weak_entity();

            let on_pick = move |idx: &usize, _win: &mut Window, cx: &mut gpui::App| {
                let Some(val) = values.get(*idx) else {
                    return;
                };
                if let Some(payload) =
                    build_acp_settings_payload(&agent_owned, &snapshot_opts, &opt_id, val)
                {
                    let _ = weak.update(cx, |shell, cx| {
                        shell.set_conversation_settings(
                            lane_owned.clone(),
                            session_key,
                            payload,
                            None,
                            cx,
                        );
                    });
                }
            };

            let widget: AnyElement = if labels.len() <= 3 {
                div()
                    .flex()
                    .flex_col()
                    .gap(logical_px(4.0))
                    .child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .text_color(to_rgba(theme.text_secondary))
                            .child(SharedString::from(opt.name.clone())),
                    )
                    .child(
                        CreoSegmented::new(
                            SharedString::from(format!("acp-seg-{session_key}-{}", opt.id)),
                            labels.into_iter().map(CreoSegmentOption::new),
                            selected_idx,
                        )
                        .size(CreoSegmentedSize::S)
                        .on_select(on_pick),
                    )
                    .into_any_element()
            } else {
                CreoSelect::new(
                    SharedString::from(format!("acp-sel-{session_key}-{}", opt.id)),
                    labels,
                    selected_idx,
                )
                .label(SharedString::from(opt.name.clone()))
                .on_select(on_pick)
                .into_any_element()
            };
            controls = controls.child(widget);
            any_added = true;
        }
    }

    // 2. Claude / Vpcode choices from session roster
    if let Some(entry) = entry {
        if !entry.model_choices.is_empty() && matches!(agent, "claude" | "vpcode") {
            let current_model = entry
                .settings
                .as_ref()
                .and_then(|v| v.get(agent))
                .and_then(|o| o.get("model"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let selected_idx = entry
                .model_choices
                .iter()
                .position(|c| c.value == current_model)
                .unwrap_or(0);
            let values: Vec<String> = entry
                .model_choices
                .iter()
                .map(|c| c.value.clone())
                .collect();
            let labels: Vec<String> = entry
                .model_choices
                .iter()
                .map(|c| c.label.clone())
                .collect();
            let current_settings = entry.settings.clone();
            let lane_owned = lane.to_string();
            let agent_owned = agent.to_string();
            let weak = cx.weak_entity();
            controls = controls.child(
                CreoSelect::new(
                    SharedString::from(format!("eng-model-{session_key}")),
                    labels,
                    selected_idx,
                )
                .label("Model")
                .on_select(move |idx, _win, cx| {
                    let Some(val) = values.get(*idx) else {
                        return;
                    };
                    let payload = if agent_owned == "vpcode" {
                        build_vpcode_settings_payload(val)
                    } else {
                        build_claude_settings_payload(
                            current_settings.as_ref(),
                            Some(Some(val.as_str())),
                            None,
                        )
                    };
                    let _ = weak.update(cx, |shell, cx| {
                        shell.set_conversation_settings(
                            lane_owned.clone(),
                            session_key,
                            payload,
                            None,
                            cx,
                        );
                    });
                }),
            );
            any_added = true;
        }

        if !entry.effort_choices.is_empty() && agent == "claude" {
            let current_effort = entry
                .settings
                .as_ref()
                .and_then(|v| v.get("claude"))
                .and_then(|o| o.get("effort"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let selected_idx = entry
                .effort_choices
                .iter()
                .position(|c| c.value == current_effort)
                .unwrap_or(0);
            let values: Vec<String> = entry
                .effort_choices
                .iter()
                .map(|c| c.value.clone())
                .collect();
            let labels: Vec<String> = entry
                .effort_choices
                .iter()
                .map(|c| c.label.clone())
                .collect();
            let current_settings = entry.settings.clone();
            let lane_owned = lane.to_string();
            let weak = cx.weak_entity();
            controls = controls.child(
                CreoSelect::new(
                    SharedString::from(format!("eng-effort-{session_key}")),
                    labels,
                    selected_idx,
                )
                .label("Thinking Effort")
                .on_select(move |idx, _win, cx| {
                    let Some(val) = values.get(*idx) else {
                        return;
                    };
                    let payload = build_claude_settings_payload(
                        current_settings.as_ref(),
                        None,
                        Some(Some(val.as_str())),
                    );
                    let _ = weak.update(cx, |shell, cx| {
                        shell.set_conversation_settings(
                            lane_owned.clone(),
                            session_key,
                            payload,
                            None,
                            cx,
                        );
                    });
                }),
            );
            any_added = true;
        }

        if !entry.permission_choices.is_empty() {
            let current_perm = chat.permission_mode.as_deref().unwrap_or("");
            let selected_idx = entry
                .permission_choices
                .iter()
                .position(|c| c.value == current_perm)
                .unwrap_or(0);
            let values: Vec<String> = entry
                .permission_choices
                .iter()
                .map(|c| c.value.clone())
                .collect();
            let labels: Vec<String> = entry
                .permission_choices
                .iter()
                .map(|c| c.label.clone())
                .collect();
            let lane_owned = lane.to_string();
            let weak = cx.weak_entity();
            controls = controls.child(
                CreoSelect::new(
                    SharedString::from(format!("eng-perm-{session_key}")),
                    labels,
                    selected_idx,
                )
                .label("Permission Mode")
                .on_select(move |idx, _win, cx| {
                    let Some(val) = values.get(*idx) else {
                        return;
                    };
                    let _ = weak.update(cx, |shell, cx| {
                        shell.set_permission_mode(lane_owned.clone(), session_key, val.clone(), cx);
                    });
                }),
            );
            any_added = true;
        }
    }

    // 3. Codex live config (models, efforts, permission choices)
    if let Some(cfg) = chat.codex_config.as_ref() {
        if let Some(err) = cfg
            .error
            .as_deref()
            .or(chat.codex_settings_error.as_deref())
        {
            controls = controls.child(
                CreoPill::new(SharedString::from(err.to_string()))
                    .variant(CreoPillVariant::Error)
                    .size(CreoPillSize::S),
            );
            any_added = true;
        }
        if !cfg.models.is_empty() {
            let cur_model = cfg
                .selection
                .as_ref()
                .map(|s| s.model.as_str())
                .or(cfg.model.as_deref())
                .unwrap_or(cfg.models[0].model.as_str());
            let selected_model_idx = cfg
                .models
                .iter()
                .position(|m| m.model == cur_model)
                .unwrap_or(0);
            let active_model = &cfg.models[selected_model_idx];
            let cur_effort = cfg
                .selection
                .as_ref()
                .map(|s| s.effort.as_str())
                .or(cfg.effort.as_deref())
                .unwrap_or(active_model.default_effort.as_str());

            let models_clone = cfg.models.clone();
            let model_labels: Vec<String> = cfg.models.iter().map(|m| m.label.clone()).collect();
            let lane_owned = lane.to_string();
            let weak = cx.weak_entity();
            controls = controls.child(
                CreoSelect::new(
                    SharedString::from(format!("codex-model-{session_key}")),
                    model_labels,
                    selected_model_idx,
                )
                .label("Codex Model")
                .on_select(move |idx, _win, cx| {
                    let Some(m) = models_clone.get(*idx) else {
                        return;
                    };
                    let payload = build_codex_settings_payload(&m.model, &m.default_effort);
                    let _ = weak.update(cx, |shell, cx| {
                        shell.set_codex_settings(lane_owned.clone(), session_key, payload, cx);
                    });
                }),
            );

            if !active_model.efforts.is_empty() {
                let selected_effort_idx = active_model
                    .efforts
                    .iter()
                    .position(|e| e == cur_effort)
                    .unwrap_or(0);
                let efforts_clone = active_model.efforts.clone();
                let model_name = active_model.model.clone();
                let lane_owned = lane.to_string();
                let weak = cx.weak_entity();
                controls = controls.child(
                    CreoSelect::new(
                        SharedString::from(format!("codex-effort-{session_key}")),
                        efforts_clone.clone(),
                        selected_effort_idx,
                    )
                    .label("Reasoning Effort")
                    .on_select(move |idx, _win, cx| {
                        let Some(eff) = efforts_clone.get(*idx) else {
                            return;
                        };
                        let payload = build_codex_settings_payload(&model_name, eff);
                        let _ = weak.update(cx, |shell, cx| {
                            shell.set_codex_settings(lane_owned.clone(), session_key, payload, cx);
                        });
                    }),
                );
            }
            any_added = true;
        }
        if let Some(thread_id) = chat
            .history_thread_id
            .clone()
            .or_else(|| chat.header_session_id.clone())
        {
            if let Some(choices) = cfg.permission_choices.as_ref()
                && !choices.is_empty()
            {
                let active_id = cfg.current_permission_choice_id();
                let mut perm_chips = div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(logical_px(tokens::SPACING_XS));
                let mut disabled_notes = Vec::new();
                for choice in choices {
                    let is_selected = active_id == Some(choice.id.as_str());
                    let is_disabled = choice.disabled_reason.is_some();
                    if let Some(reason) = choice.disabled_reason.as_deref() {
                        disabled_notes.push(format!("{}: {reason}", choice.label));
                    }
                    let choice_id = choice.id.clone();
                    let lane_owned = lane.to_string();
                    let tid = thread_id.clone();
                    perm_chips = perm_chips.child(
                        CreoButton::new(
                            SharedString::from(format!("codex-perm-{session_key}-{}", choice.id)),
                            SharedString::from(choice.label.clone()),
                        )
                        .variant(CreoButtonVariant::Secondary)
                        .size(CreoButtonSize::S)
                        .selected(is_selected)
                        .disabled(is_disabled)
                        .on_click(cx.listener(
                            move |shell, _ev, _win, cx| {
                                if choice_id == "full-access" {
                                    shell.chat_ui.pending_codex_full_access =
                                        Some((lane_owned.clone(), session_key, tid.clone()));
                                    cx.notify();
                                } else {
                                    shell.chat_ui.pending_codex_full_access = None;
                                    shell.send_codex_input(
                                        lane_owned.clone(),
                                        session_key,
                                        tid.clone(),
                                        serde_json::json!({
                                            "kind": "permissions",
                                            "choice": choice_id,
                                        }),
                                        cx,
                                    );
                                }
                            },
                        )),
                    );
                }

                let mut perm_section = div()
                    .flex()
                    .flex_col()
                    .gap(logical_px(4.0))
                    .child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .text_color(to_rgba(theme.text_secondary))
                            .child("Codex Permissions"),
                    )
                    .child(perm_chips);

                if !disabled_notes.is_empty() {
                    perm_section = perm_section.child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .text_color(to_rgba(theme.text_tertiary))
                            .child(SharedString::from(disabled_notes.join(" / "))),
                    );
                }

                if let Some((p_lane, p_sess, p_tid)) =
                    shell.chat_ui.pending_codex_full_access.as_ref()
                    && p_lane == lane
                    && *p_sess == session_key
                {
                    let confirm_lane = p_lane.clone();
                    let confirm_sess = *p_sess;
                    let confirm_tid = p_tid.clone();
                    perm_section = perm_section.child(
                        CreoSurface::new()
                            .elevation(SurfaceElevation::Emphasis)
                            .padding(SurfacePadding::Xs)
                            .map_div(|d| {
                                d.w_full()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .justify_between()
                                    .gap(logical_px(tokens::SPACING_XS))
                            })
                            .child(
                                CreoPill::new(
                                    "フルアクセスはファイルとネットワークの制限を外します。適用しますか？",
                                )
                                .variant(CreoPillVariant::Warning)
                                .size(CreoPillSize::S),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(logical_px(tokens::SPACING_XS))
                                    .child(
                                        CreoButton::new(
                                            SharedString::from(format!(
                                                "codex-full-access-confirm-{session_key}"
                                            )),
                                            "フルアクセスを適用",
                                        )
                                        .variant(CreoButtonVariant::Danger)
                                        .size(CreoButtonSize::S)
                                        .on_click(cx.listener(move |shell, _ev, _win, cx| {
                                            shell.chat_ui.pending_codex_full_access = None;
                                            shell.send_codex_input(
                                                confirm_lane.clone(),
                                                confirm_sess,
                                                confirm_tid.clone(),
                                                serde_json::json!({
                                                    "kind": "permissions",
                                                    "choice": "full-access",
                                                    "confirmed": true,
                                                }),
                                                cx,
                                            );
                                        })),
                                    )
                                    .child(
                                        CreoButton::new(
                                            SharedString::from(format!(
                                                "codex-full-access-cancel-{session_key}"
                                            )),
                                            "キャンセル",
                                        )
                                        .variant(CreoButtonVariant::Ghost)
                                        .size(CreoButtonSize::S)
                                        .on_click(cx.listener(|shell, _ev, _win, cx| {
                                            shell.chat_ui.pending_codex_full_access = None;
                                            cx.notify();
                                        })),
                                    ),
                            ),
                    );
                }

                controls = controls.child(perm_section);
                any_added = true;
            } else {
                let lane_load = lane.to_string();
                let tid_load = thread_id.clone();
                controls = controls.child(
                    CreoButton::new(
                        SharedString::from(format!("codex-load-perms-{session_key}")),
                        "Codex 権限候補を読み込む",
                    )
                    .variant(CreoButtonVariant::Secondary)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell
                            .chat_ui
                            .codex_perm_options_requested
                            .insert((lane_load.clone(), session_key));
                        shell.send_codex_input(
                            lane_load.clone(),
                            session_key,
                            tid_load.clone(),
                            serde_json::json!({ "kind": "permission_options" }),
                            cx,
                        );
                    })),
                );
                any_added = true;
            }
        }
    }

    any_added.then(|| controls.into_any_element())
}

fn render_notices(
    lane: &str,
    session_key: u32,
    chat: &ChatState,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    if chat.live_notices.is_empty() && chat.replay_notices.is_empty() {
        return None;
    }
    let theme = cx.creo_theme();
    let mut stack = div()
        .w_full()
        .px(logical_px(tokens::SPACING_M))
        .py(logical_px(tokens::SPACING_XS))
        .flex()
        .flex_col()
        .gap(logical_px(4.0))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle));

    for (idx, msg) in chat
        .live_notices
        .iter()
        .chain(chat.replay_notices.iter())
        .enumerate()
    {
        let lane_owned = lane.to_string();
        let msg_owned = msg.clone();
        stack = stack.child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(logical_px(tokens::SPACING_S))
                .child(
                    CreoPill::new(SharedString::from(msg.clone()))
                        .variant(CreoPillVariant::Info)
                        .size(CreoPillSize::S),
                )
                .child(
                    CreoButton::new(SharedString::from(format!("notice-dismiss-{idx}")), "✕")
                        .variant(CreoButtonVariant::Ghost)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(move |shell, _ev, _win, cx| {
                            if let Some(st) = shell
                                .ui
                                .chat_models
                                .get_mut(&lane_owned)
                                .and_then(|m| m.get_mut(&session_key))
                            {
                                st.dismiss_notice(&msg_owned);
                                cx.notify();
                            }
                        })),
                ),
        );
    }
    Some(stack.into_any_element())
}

fn render_plan_widget(
    shell: &VpShell,
    chat: &ChatState,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    if chat.plan.is_empty() {
        return None;
    }
    let theme = cx.creo_theme();
    let done = chat
        .plan
        .iter()
        .filter(|e| e.status == "completed" || e.status == "done")
        .count();
    let total = chat.plan.len();
    let expanded = shell.chat_ui.plan_expanded;

    let mut card = div()
        .w_full()
        .px(logical_px(tokens::SPACING_M))
        .py(logical_px(tokens::SPACING_XS))
        .bg(to_rgba(theme.surface_bg_subtle))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_col()
        .gap(logical_px(4.0))
        .child(
            div()
                .id("chat-plan-header")
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_between()
                .on_click(cx.listener(|shell, _ev, _win, cx| {
                    shell.chat_ui.plan_expanded = !shell.chat_ui.plan_expanded;
                    cx.notify();
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(
                            CreoIcon::new(if expanded {
                                CreoIconName::ChevronDown
                            } else {
                                CreoIconName::ChevronRight
                            })
                            .size(CreoIconSize::Xs)
                            .rgb(theme.text_secondary),
                        )
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(to_rgba(theme.text_primary))
                                .child("Plan"),
                        )
                        .child(
                            CreoPill::new(SharedString::from(format!("{done}/{total}")))
                                .variant(if done == total {
                                    CreoPillVariant::Success
                                } else {
                                    CreoPillVariant::Brand
                                })
                                .size(CreoPillSize::S),
                        ),
                ),
        );

    if expanded {
        let mut list = div()
            .pl(logical_px(tokens::SPACING_M))
            .flex()
            .flex_col()
            .gap(logical_px(3.0));
        for entry in &chat.plan {
            let (glyph, color) = match entry.status.as_str() {
                "completed" | "done" => ("✓", theme.semantic_success),
                "in_progress" => ("●", theme.brand_primary),
                "failed" => ("✗", theme.semantic_error),
                _ => ("○", theme.text_tertiary),
            };
            let text = if entry.status == "in_progress" {
                entry.active_form.as_deref().unwrap_or(&entry.content)
            } else {
                &entry.content
            };
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .gap(logical_px(tokens::SPACING_XS))
                    .child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .text_color(to_rgba(color))
                            .child(glyph),
                    )
                    .child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .text_color(to_rgba(if entry.status == "completed" {
                                theme.text_secondary
                            } else {
                                theme.text_primary
                            }))
                            .child(SharedString::from(text.to_string())),
                    ),
            );
        }
        card = card.child(list);
    }

    Some(card.into_any_element())
}

fn render_timeline_items(
    shell: &mut VpShell,
    lane: &str,
    session_key: u32,
    chat: &ChatState,
    cx: &mut Context<VpShell>,
) -> Vec<AnyElement> {
    let theme = cx.creo_theme();
    let editor_metrics = crate::ui::editor_host::read_editor_metrics(&shell.editor_host, cx);
    let activity_max = editor_metrics.chat_activity_max_chars;
    let segments = segment_timeline(&chat.items);
    let mut elements = Vec::with_capacity(segments.len() + 3);

    for (seg_idx, segment) in segments.into_iter().enumerate() {
        match segment {
            ActivitySegment::Group { indices } => {
                let tail_streaming =
                    chat.is_streaming && indices.last().copied() == chat.items.len().checked_sub(1);
                let summary = summarize_activity_group_with_max(
                    &chat.items,
                    &indices,
                    tail_streaming,
                    activity_max,
                );
                let summary_liner = summary
                    .liner
                    .as_deref()
                    .map(|line| format_one_liner(line, activity_max))
                    .filter(|line| !line.is_empty())
                    .unwrap_or_else(|| "Activity".into());
                let group_id = chat.items[indices[0]].item_id();
                let expanded = shell.chat_ui.expanded_activity_groups.contains(&group_id);

                let status_label = if summary.running {
                    format!("{}/{} 実行中", summary.done_tools, summary.total_tools)
                } else if summary.any_error {
                    format!("{}/{} error", summary.done_tools, summary.total_tools)
                } else {
                    format!("{} tools ✓", summary.total_tools)
                };
                let status_variant = if summary.running {
                    CreoPillVariant::Brand
                } else if summary.any_error {
                    CreoPillVariant::Error
                } else {
                    CreoPillVariant::Success
                };

                let mut header = div()
                    .id(SharedString::from(format!("act-grp-{group_id}")))
                    .cursor_pointer()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(logical_px(tokens::SPACING_S))
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        if !shell.chat_ui.expanded_activity_groups.remove(&group_id) {
                            shell.chat_ui.expanded_activity_groups.insert(group_id);
                        }
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .flex()
                            .items_center()
                            .gap(logical_px(tokens::SPACING_XS))
                            .child(
                                div().flex_shrink_0().child(
                                    CreoIcon::new(if expanded {
                                        CreoIconName::ChevronDown
                                    } else {
                                        CreoIconName::ChevronRight
                                    })
                                    .size(CreoIconSize::Xs)
                                    .rgb(theme.text_secondary),
                                ),
                            )
                            .child(
                                div().flex_shrink_0().whitespace_nowrap().child(
                                    CreoPill::new(SharedString::from(status_label))
                                        .variant(status_variant)
                                        .size(CreoPillSize::S),
                                ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .whitespace_nowrap()
                                    .truncate()
                                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                    .text_color(to_rgba(theme.text_secondary))
                                    .child(SharedString::from(summary_liner)),
                            ),
                    );

                if summary.agents > 0 {
                    header = header.child(
                        div().flex_shrink_0().whitespace_nowrap().child(
                            CreoPill::new(SharedString::from(format!(
                                "{} subagents",
                                summary.agents
                            )))
                            .variant(CreoPillVariant::Info)
                            .size(CreoPillSize::S),
                        ),
                    );
                }

                let mut card = CreoSurface::new()
                    .elevation(SurfaceElevation::Subtle)
                    .padding(SurfacePadding::S)
                    .map_div(|d| {
                        d.w_full()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(logical_px(tokens::SPACING_XS))
                    })
                    .child(header);

                if expanded {
                    let mut nested = div()
                        .pl(logical_px(tokens::SPACING_S))
                        .border_l_2()
                        .border_color(to_rgba(theme.surface_border))
                        .flex()
                        .flex_col()
                        .gap(logical_px(tokens::SPACING_XS));
                    for idx in indices {
                        nested = nested.child(render_single_item(
                            shell,
                            lane,
                            session_key,
                            chat,
                            &chat.items[idx],
                            editor_metrics,
                            cx,
                        ));
                    }
                    card = card.child(nested);
                }
                elements.push(card.into_any_element());
            }
            ActivitySegment::Single(idx) => {
                let _ = seg_idx;
                elements.push(render_single_item(
                    shell,
                    lane,
                    session_key,
                    chat,
                    &chat.items[idx],
                    editor_metrics,
                    cx,
                ));
            }
        }
    }

    // Streaming indicator
    if chat.is_streaming {
        elements.push(
            div()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .px(logical_px(tokens::SPACING_XS))
                .child(
                    CreoIcon::new(CreoIconName::Sparkles)
                        .size(CreoIconSize::S)
                        .rgb(theme.brand_primary),
                )
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_secondary))
                        .child("応答を生成中…"),
                )
                .into_any_element(),
        );
    }

    // Failed submission recovery card
    if let Some(sub) = chat.submission.as_ref()
        && sub.status == super::model::SubmissionStatus::Failed
    {
        let lane_owned = lane.to_string();
        let err_text = sub
            .error
            .clone()
            .unwrap_or_else(|| "送信に失敗しました".to_string());
        elements.push(
            CreoSurface::new()
                .elevation(SurfaceElevation::Emphasis)
                .padding(SurfacePadding::S)
                .map_div(|d| {
                    d.w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(logical_px(tokens::SPACING_S))
                })
                .child(
                    CreoPill::new(SharedString::from(err_text))
                        .variant(CreoPillVariant::Error)
                        .size(CreoPillSize::S),
                )
                .child(
                    CreoButton::new("chat-recover-submission", "入力欄に戻す")
                        .variant(CreoButtonVariant::Secondary)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(move |shell, _ev, window, cx| {
                            shell.recover_failed_submission(&lane_owned, session_key, window, cx);
                        })),
                )
                .into_any_element(),
        );
    }

    elements
}

fn render_single_item(
    shell: &mut VpShell,
    lane: &str,
    session_key: u32,
    chat: &ChatState,
    item: &ChatItem,
    editor_metrics: crate::ui::editor_host::EditorMetrics,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let status_max = editor_metrics.chat_status_max_chars;
    let activity_max = editor_metrics.chat_activity_max_chars;
    match item {
        ChatItem::User {
            id,
            text,
            image_count,
            submission_id,
            ..
        } => {
            let key = format!("user:{lane}:{session_key}:{id}");
            let body = shell.chat_ui.text_cache.get_or_sync(
                &key,
                text,
                tokens::TYPOGRAPHY_SIZE_S,
                false,
                None,
                cx,
            );
            let mut header = div()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    CreoPill::new("You")
                        .variant(CreoPillVariant::Brand)
                        .size(CreoPillSize::S),
                );
            if *image_count > 0 {
                header = header.child(
                    CreoPill::new(SharedString::from(format!("画像 {image_count} 枚")))
                        .variant(CreoPillVariant::Info)
                        .size(CreoPillSize::S),
                );
            }
            if submission_id.is_some() {
                header = header.child(
                    CreoPill::new("送信中…")
                        .variant(CreoPillVariant::Neutral)
                        .size(CreoPillSize::S),
                );
            }
            CreoSurface::new()
                .elevation(SurfaceElevation::Emphasis)
                .padding(SurfacePadding::S)
                .map_div(|d| {
                    d.w_full()
                        .border_l_2()
                        .border_color(to_rgba(theme.brand_primary))
                        .flex()
                        .flex_col()
                        .gap(logical_px(tokens::SPACING_XS))
                })
                .child(header)
                .child(body)
                .into_any_element()
        }
        ChatItem::Assistant {
            id,
            text,
            codex_item_id,
            codex_questions,
            ..
        } => {
            // Check if this Codex item has a live interactive question card
            if let Some(cid) = codex_item_id.as_deref()
                && let Some(req) = chat
                    .codex_interactions
                    .requests
                    .iter()
                    .find(|r| r.item_id.as_deref() == Some(cid))
            {
                return render_codex_interaction_card(shell, lane, session_key, chat, req, cx);
            }

            let prefix = format!("asst:{lane}:{session_key}:{id}");
            let copied_key = shell.chat_ui.copied_code_key.clone();
            let md = render_markdown(
                &prefix,
                text,
                &mut shell.chat_ui.text_cache,
                copied_key.as_deref(),
                |shell, block_id, _code, cx| {
                    shell.chat_ui.copied_code_key = Some(block_id);
                    cx.notify();
                },
                cx,
            );

            let mut card = CreoSurface::new()
                .elevation(SurfaceElevation::Card)
                .padding(SurfacePadding::S)
                .map_div(|d| {
                    d.w_full()
                        .flex()
                        .flex_col()
                        .gap(logical_px(tokens::SPACING_XS))
                })
                .child(md);

            if !codex_questions.is_empty() {
                let mut q_box = div()
                    .mt(logical_px(tokens::SPACING_XS))
                    .p(logical_px(tokens::SPACING_XS))
                    .rounded(logical_px(tokens::RADIUS_XS))
                    .bg(to_rgba(theme.surface_bg_subtle))
                    .flex()
                    .flex_col()
                    .gap(logical_px(4.0))
                    .child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(to_rgba(theme.text_secondary))
                            .child("質問の履歴"),
                    );
                for q in codex_questions {
                    q_box = q_box.child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .text_color(to_rgba(theme.text_primary))
                            .child(SharedString::from(q.question.clone())),
                    );
                }
                card = card.child(q_box);
            }

            card.into_any_element()
        }
        ChatItem::Thinking { id, text } => {
            let item_id = *id;
            let expanded = shell.chat_ui.expanded_thinking.contains(&item_id);
            let preview = format_one_liner(text, activity_max);
            let mut box_el = CreoSurface::new()
                .elevation(SurfaceElevation::Subtle)
                .padding(SurfacePadding::Xs)
                .map_div(|d| {
                    d.w_full()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(logical_px(tokens::SPACING_XS))
                })
                .child(
                    div()
                        .id(SharedString::from(format!("think-hdr-{item_id}")))
                        .cursor_pointer()
                        .w_full()
                        .min_w_0()
                        .overflow_hidden()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .on_click(cx.listener(move |shell, _ev, _win, cx| {
                            if !shell.chat_ui.expanded_thinking.remove(&item_id) {
                                shell.chat_ui.expanded_thinking.insert(item_id);
                            }
                            cx.notify();
                        }))
                        .child(
                            div().flex_shrink_0().child(
                                CreoIcon::new(if expanded {
                                    CreoIconName::ChevronDown
                                } else {
                                    CreoIconName::ChevronRight
                                })
                                .size(CreoIconSize::Xs)
                                .rgb(theme.text_tertiary),
                            ),
                        )
                        .child(
                            div().flex_shrink_0().whitespace_nowrap().child(
                                CreoPill::new("Thinking")
                                    .variant(CreoPillVariant::Neutral)
                                    .size(CreoPillSize::S),
                            ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .whitespace_nowrap()
                                .truncate()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .text_color(to_rgba(theme.text_tertiary))
                                .child(SharedString::from(preview)),
                        ),
                );

            if expanded {
                let key = format!("think:{lane}:{session_key}:{item_id}");
                let clamped = clamp_display_text(text, MAX_TOOL_DISPLAY_CHARS);
                let entity = shell.chat_ui.text_cache.get_or_sync(
                    &key,
                    &clamped,
                    tokens::TYPOGRAPHY_SIZE_XS,
                    false,
                    Some(to_hsla(theme.text_secondary)),
                    cx,
                );
                box_el = box_el.child(div().pl(logical_px(tokens::SPACING_M)).child(entity));
            }
            box_el.into_any_element()
        }
        ChatItem::Tool {
            id,
            name,
            done,
            error,
            input,
            result,
            subagent,
            task,
            interrupted,
            ..
        } => {
            let item_id = *id;
            let expanded = shell.chat_ui.expanded_tools.contains(&item_id);
            let raw_one_liner =
                tool_one_liner_with_max(name, input, activity_max).unwrap_or_default();
            let one_liner = format_one_liner(&raw_one_liner, activity_max);
            let (badge_label, badge_variant) = if *interrupted {
                ("中断", CreoPillVariant::Warning)
            } else if !*done {
                ("実行中", CreoPillVariant::Brand)
            } else if *error {
                ("error", CreoPillVariant::Error)
            } else {
                ("✓", CreoPillVariant::Success)
            };

            let mut header = div()
                .id(SharedString::from(format!("tool-hdr-{item_id}")))
                .cursor_pointer()
                .w_full()
                .min_w_0()
                .overflow_hidden()
                .flex()
                .items_center()
                .justify_between()
                .gap(logical_px(tokens::SPACING_XS))
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    if !shell.chat_ui.expanded_tools.remove(&item_id) {
                        shell.chat_ui.expanded_tools.insert(item_id);
                    }
                    cx.notify();
                }))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(
                            div().flex_shrink_0().child(
                                CreoIcon::new(if expanded {
                                    CreoIconName::ChevronDown
                                } else {
                                    CreoIconName::ChevronRight
                                })
                                .size(CreoIconSize::Xs)
                                .rgb(theme.text_tertiary),
                            ),
                        )
                        .child(
                            div().flex_shrink_0().whitespace_nowrap().child(
                                CreoPill::new(SharedString::from(name.clone()))
                                    .variant(CreoPillVariant::Neutral)
                                    .size(CreoPillSize::S),
                            ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .whitespace_nowrap()
                                .truncate()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .text_color(to_rgba(theme.text_secondary))
                                .child(SharedString::from(one_liner)),
                        ),
                )
                .child(
                    div().flex_shrink_0().whitespace_nowrap().child(
                        CreoPill::new(badge_label)
                            .variant(badge_variant)
                            .size(CreoPillSize::S),
                    ),
                );

            if let Some(t) = task.as_ref() {
                let t_line = format_one_liner(&t.summary_line(), status_max);
                if !t_line.is_empty() {
                    header = header.child(
                        div()
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .text_color(to_rgba(theme.text_tertiary))
                            .child(SharedString::from(t_line)),
                    );
                }
            }

            let mut card = CreoSurface::new()
                .elevation(SurfaceElevation::Subtle)
                .padding(SurfacePadding::Xs)
                .map_div(|d| {
                    d.w_full()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(logical_px(tokens::SPACING_XS))
                })
                .child(header);

            if expanded {
                let mut detail = div()
                    .w_full()
                    .pl(logical_px(tokens::SPACING_M))
                    .flex()
                    .flex_col()
                    .gap(logical_px(tokens::SPACING_XS));

                if !input.is_null() {
                    let raw =
                        serde_json::to_string_pretty(input).unwrap_or_else(|_| input.to_string());
                    let clamped = clamp_display_text(&raw, MAX_TOOL_DISPLAY_CHARS);
                    let in_key = format!("tool-in:{lane}:{session_key}:{item_id}");
                    let in_entity = shell.chat_ui.text_cache.get_or_sync(
                        &in_key,
                        &clamped,
                        tokens::TYPOGRAPHY_SIZE_XS,
                        true,
                        Some(to_hsla(theme.text_secondary)),
                        cx,
                    );
                    detail = detail
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(to_rgba(theme.text_tertiary))
                                .child("Input"),
                        )
                        .child(in_entity);
                }

                if let Some(res) = result.as_deref()
                    && !res.is_empty()
                {
                    let clamped = clamp_display_text(res, MAX_TOOL_DISPLAY_CHARS);
                    let out_key = format!("tool-out:{lane}:{session_key}:{item_id}");
                    let out_entity = shell.chat_ui.text_cache.get_or_sync(
                        &out_key,
                        &clamped,
                        tokens::TYPOGRAPHY_SIZE_XS,
                        true,
                        Some(to_hsla(if *error {
                            theme.semantic_error
                        } else {
                            theme.text_primary
                        })),
                        cx,
                    );
                    detail = detail
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(to_rgba(theme.text_tertiary))
                                .child(if *error { "Error Output" } else { "Output" }),
                        )
                        .child(out_entity);
                }

                if !subagent.is_empty() {
                    let combined = subagent
                        .iter()
                        .map(|e| format!("[{}] {}", e.role, e.text))
                        .collect::<Vec<_>>()
                        .join("\n");
                    let clamped = clamp_display_text(&combined, MAX_TOOL_DISPLAY_CHARS);
                    let sub_key = format!("tool-sub:{lane}:{session_key}:{item_id}");
                    let sub_entity = shell.chat_ui.text_cache.get_or_sync(
                        &sub_key,
                        &clamped,
                        tokens::TYPOGRAPHY_SIZE_XS,
                        false,
                        Some(to_hsla(theme.text_secondary)),
                        cx,
                    );
                    detail = detail
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(to_rgba(theme.text_tertiary))
                                .child("Subagent Log"),
                        )
                        .child(sub_entity);
                }

                card = card.child(detail);
            }

            card.into_any_element()
        }
        ChatItem::Prompt {
            request_id,
            questions,
            answered,
            answers,
            permission,
            decision,
            expired,
            ..
        } => match permission {
            None => render_question_prompt_card(
                shell,
                lane,
                session_key,
                request_id,
                questions,
                *answered,
                answers,
                *decision,
                *expired,
                cx,
            ),
            Some(perm) if perm.tool_name == "ExitPlanMode" => render_plan_approval_card(
                shell,
                lane,
                session_key,
                request_id,
                perm,
                *answered,
                *decision,
                *expired,
                cx,
            ),
            Some(perm) => render_permission_card(
                shell,
                lane,
                session_key,
                request_id,
                perm,
                *answered,
                *decision,
                *expired,
                cx,
            ),
        },
        ChatItem::Error { id, message } => {
            let key = format!("err:{lane}:{session_key}:{id}");
            let entity = shell.chat_ui.text_cache.get_or_sync(
                &key,
                message,
                tokens::TYPOGRAPHY_SIZE_S,
                false,
                Some(to_hsla(theme.semantic_error)),
                cx,
            );
            CreoSurface::new()
                .elevation(SurfaceElevation::Emphasis)
                .padding(SurfacePadding::S)
                .map_div(|d| {
                    d.w_full()
                        .border_l_2()
                        .border_color(to_rgba(theme.semantic_error))
                        .flex()
                        .flex_col()
                        .gap(logical_px(tokens::SPACING_XS))
                })
                .child(
                    CreoPill::new("Engine Error")
                        .variant(CreoPillVariant::Error)
                        .size(CreoPillSize::S),
                )
                .child(entity)
                .into_any_element()
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_question_prompt_card(
    shell: &mut VpShell,
    lane: &str,
    session_key: u32,
    request_id: &str,
    questions: &[QuestionSpec],
    answered: bool,
    answers: &BTreeMap<String, String>,
    decision: Option<PromptDecision>,
    expired: bool,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();

    if answered {
        let mut summary = CreoSurface::new()
            .elevation(SurfaceElevation::Subtle)
            .padding(SurfacePadding::S)
            .map_div(|d| d.w_full().flex().flex_col().gap(logical_px(4.0)));
        if expired || decision == Some(PromptDecision::Deny) {
            summary = summary.child(
                CreoPill::new(if expired {
                    "回答の前に打ち切られました"
                } else {
                    "キャンセルしました"
                })
                .variant(CreoPillVariant::Neutral)
                .size(CreoPillSize::S),
            );
        } else {
            for q in questions {
                let ans = answers.get(&q.question).cloned().unwrap_or_default();
                summary = summary.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(
                            CreoPill::new(SharedString::from(q.header.clone()))
                                .variant(CreoPillVariant::Neutral)
                                .size(CreoPillSize::S),
                        )
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                                .text_color(to_rgba(theme.text_primary))
                                .child(SharedString::from(ans)),
                        ),
                );
            }
        }
        return summary.into_any_element();
    }

    // Compute per-question resolved answers to decide if confirm button is enabled.
    let mut resolved_map = BTreeMap::new();
    let mut all_valid = !questions.is_empty();
    let mut question_blocks = Vec::with_capacity(questions.len());

    for (q_idx, q) in questions.iter().enumerate() {
        let selected_labels = shell
            .chat_ui
            .prompt_selections
            .get(request_id)
            .and_then(|m| m.get(&q.question))
            .cloned()
            .unwrap_or_default();
        let other_selected = selected_labels.iter().any(|l| l == OTHER_LABEL);
        let other_entity = if other_selected {
            Some(
                shell
                    .chat_ui
                    .ensure_prompt_other_input(request_id, &q.question, cx),
            )
        } else {
            None
        };
        let other_text = other_entity
            .as_ref()
            .map(|e| e.read(cx).text().to_string())
            .unwrap_or_default();
        let resolved = resolve_answer(&selected_labels, &other_text, q.multi_select);
        if resolved.is_empty() {
            all_valid = false;
        }
        resolved_map.insert(q.question.clone(), resolved);

        let mut opts_row = div().flex().flex_wrap().gap(logical_px(tokens::SPACING_XS));

        for (o_idx, opt) in q.options.iter().enumerate() {
            let is_sel = selected_labels.iter().any(|l| l == &opt.label);
            let req_owned = request_id.to_string();
            let q_key = q.question.clone();
            let lbl = opt.label.clone();
            let multi = q.multi_select;
            let btn_label = if opt.description.is_empty() {
                opt.label.clone()
            } else {
                format!("{} — {}", opt.label, opt.description)
            };
            opts_row = opts_row.child(
                CreoButton::new(
                    SharedString::from(format!("q-opt-{request_id}-{q_idx}-{o_idx}")),
                    SharedString::from(btn_label),
                )
                .variant(CreoButtonVariant::Secondary)
                .size(CreoButtonSize::S)
                .selected(is_sel)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    let entry = shell
                        .chat_ui
                        .prompt_selections
                        .entry(req_owned.clone())
                        .or_default()
                        .entry(q_key.clone())
                        .or_default();
                    if multi {
                        if let Some(pos) = entry.iter().position(|x| x == &lbl) {
                            entry.remove(pos);
                        } else {
                            entry.push(lbl.clone());
                        }
                    } else {
                        entry.clear();
                        entry.push(lbl.clone());
                    }
                    cx.notify();
                })),
            );
        }

        // "Other" option button
        {
            let req_owned = request_id.to_string();
            let q_key = q.question.clone();
            let multi = q.multi_select;
            opts_row = opts_row.child(
                CreoButton::new(
                    SharedString::from(format!("q-other-{request_id}-{q_idx}")),
                    "Other — 自分で書く",
                )
                .variant(CreoButtonVariant::Secondary)
                .size(CreoButtonSize::S)
                .selected(other_selected)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    let entry = shell
                        .chat_ui
                        .prompt_selections
                        .entry(req_owned.clone())
                        .or_default()
                        .entry(q_key.clone())
                        .or_default();
                    if multi {
                        if let Some(pos) = entry.iter().position(|x| x == OTHER_LABEL) {
                            entry.remove(pos);
                        } else {
                            entry.push(OTHER_LABEL.to_string());
                        }
                    } else {
                        entry.clear();
                        entry.push(OTHER_LABEL.to_string());
                    }
                    cx.notify();
                })),
            );
        }

        let mut q_el = div()
            .flex()
            .flex_col()
            .gap(logical_px(tokens::SPACING_XS))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(logical_px(tokens::SPACING_XS))
                    .child(
                        CreoPill::new(SharedString::from(if q.header.is_empty() {
                            "質問".to_string()
                        } else {
                            q.header.clone()
                        }))
                        .variant(CreoPillVariant::Brand)
                        .size(CreoPillSize::S),
                    )
                    .child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(to_rgba(theme.text_primary))
                            .child(SharedString::from(q.question.clone())),
                    ),
            )
            .child(opts_row);

        if let Some(input_entity) = other_entity {
            q_el = q_el.child(input_entity);
        }
        question_blocks.push(q_el);
    }

    let lane_confirm = lane.to_string();
    let req_confirm = request_id.to_string();
    let answers_for_confirm = resolved_map;

    let lane_cancel = lane.to_string();
    let req_cancel = request_id.to_string();

    let mut card = CreoSurface::new()
        .elevation(SurfaceElevation::Card)
        .padding(SurfacePadding::M)
        .map_div(|d| {
            d.w_full()
                .border_l_2()
                .border_color(to_rgba(theme.brand_primary))
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_S))
        });

    for qb in question_blocks {
        card = card.child(qb);
    }

    card.child(
        div()
            .flex()
            .items_center()
            .gap(logical_px(tokens::SPACING_S))
            .child(
                CreoButton::new(
                    SharedString::from(format!("q-confirm-{request_id}")),
                    "確定",
                )
                .variant(CreoButtonVariant::Primary)
                .size(CreoButtonSize::S)
                .disabled(!all_valid)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.respond_question_prompt(
                        lane_confirm.clone(),
                        session_key,
                        req_confirm.clone(),
                        answers_for_confirm.clone(),
                        cx,
                    );
                })),
            )
            .child(
                CreoButton::new(
                    SharedString::from(format!("q-cancel-{request_id}")),
                    "キャンセル",
                )
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.cancel_question_prompt(
                        lane_cancel.clone(),
                        session_key,
                        req_cancel.clone(),
                        cx,
                    );
                })),
            ),
    )
    .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_permission_card(
    shell: &mut VpShell,
    lane: &str,
    session_key: u32,
    request_id: &str,
    perm: &PermissionPrompt,
    answered: bool,
    decision: Option<PromptDecision>,
    expired: bool,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let title = perm.display_name.as_deref().unwrap_or(&perm.tool_name);

    if answered {
        let verdict = if expired {
            "回答の前に打ち切られました"
        } else {
            match decision {
                Some(PromptDecision::Deny) => "✗ 却下",
                Some(PromptDecision::AllowSession) => "✓ セッション許可",
                _ => "✓ 許可",
            }
        };
        return CreoSurface::new()
            .elevation(SurfaceElevation::Subtle)
            .padding(SurfacePadding::S)
            .map_div(|d| {
                d.w_full()
                    .flex()
                    .items_center()
                    .gap(logical_px(tokens::SPACING_XS))
            })
            .child(
                CreoPill::new(SharedString::from(title.to_string()))
                    .variant(CreoPillVariant::Neutral)
                    .size(CreoPillSize::S),
            )
            .child(
                div()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                    .text_color(to_rgba(theme.text_secondary))
                    .child(verdict),
            )
            .into_any_element();
    }

    let summary_raw =
        serde_json::to_string_pretty(&perm.input).unwrap_or_else(|_| perm.input.to_string());
    let summary = clamp_display_text(&summary_raw, 1200);
    let key = format!("perm-in:{lane}:{session_key}:{request_id}");
    let input_entity = shell.chat_ui.text_cache.get_or_sync(
        &key,
        &summary,
        tokens::TYPOGRAPHY_SIZE_XS,
        true,
        Some(to_hsla(theme.text_secondary)),
        cx,
    );

    let lane_allow = lane.to_string();
    let req_allow = request_id.to_string();
    let lane_sess = lane.to_string();
    let req_sess = request_id.to_string();
    let lane_deny = lane.to_string();
    let req_deny = request_id.to_string();

    let mut actions = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(logical_px(tokens::SPACING_S))
        .child(
            CreoButton::new(
                SharedString::from(format!("perm-allow-{request_id}")),
                "許可",
            )
            .variant(CreoButtonVariant::Primary)
            .size(CreoButtonSize::S)
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                shell.respond_permission_prompt(
                    lane_allow.clone(),
                    session_key,
                    req_allow.clone(),
                    PromptDecision::Allow,
                    false,
                    cx,
                );
            })),
        );

    if perm.can_allow_session {
        actions = actions.child(
            CreoButton::new(
                SharedString::from(format!("perm-sess-{request_id}")),
                "このセッションで許可",
            )
            .variant(CreoButtonVariant::Secondary)
            .size(CreoButtonSize::S)
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                shell.respond_permission_prompt(
                    lane_sess.clone(),
                    session_key,
                    req_sess.clone(),
                    PromptDecision::AllowSession,
                    false,
                    cx,
                );
            })),
        );
    }

    actions = actions.child(
        CreoButton::new(
            SharedString::from(format!("perm-deny-{request_id}")),
            "却下",
        )
        .variant(CreoButtonVariant::Danger)
        .size(CreoButtonSize::S)
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            shell.respond_permission_prompt(
                lane_deny.clone(),
                session_key,
                req_deny.clone(),
                PromptDecision::Deny,
                false,
                cx,
            );
        })),
    );

    let mut card = CreoSurface::new()
        .elevation(SurfaceElevation::Card)
        .padding(SurfacePadding::M)
        .map_div(|d| {
            d.w_full()
                .border_l_2()
                .border_color(to_rgba(theme.semantic_warning))
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_XS))
        })
        .child(
            div()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    CreoPill::new("Tool 承認")
                        .variant(CreoPillVariant::Warning)
                        .size(CreoPillSize::S),
                )
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(to_rgba(theme.text_primary))
                        .child(SharedString::from(format!(
                            "{title} の実行を許可しますか？"
                        ))),
                ),
        );

    if let Some(desc) = perm.description.as_deref().filter(|s| !s.is_empty()) {
        card = card.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_secondary))
                .child(SharedString::from(desc.to_string())),
        );
    }

    card.child(input_entity).child(actions).into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_plan_approval_card(
    shell: &mut VpShell,
    lane: &str,
    session_key: u32,
    request_id: &str,
    perm: &PermissionPrompt,
    answered: bool,
    decision: Option<PromptDecision>,
    expired: bool,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    if answered {
        let verdict = if expired {
            "回答の前に打ち切られました"
        } else if decision == Some(PromptDecision::Deny) {
            "✗ 却下"
        } else {
            "✓ 承認"
        };
        return CreoSurface::new()
            .elevation(SurfaceElevation::Subtle)
            .padding(SurfacePadding::S)
            .map_div(|d| {
                d.w_full()
                    .flex()
                    .items_center()
                    .gap(logical_px(tokens::SPACING_XS))
            })
            .child(
                CreoPill::new("Plan")
                    .variant(CreoPillVariant::Brand)
                    .size(CreoPillSize::S),
            )
            .child(
                div()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                    .text_color(to_rgba(theme.text_secondary))
                    .child(verdict),
            )
            .into_any_element();
    }

    let plan_text = perm
        .input
        .get("plan")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| {
            format!(
                "```json\n{}\n```",
                serde_json::to_string_pretty(&perm.input).unwrap_or_default()
            )
        });

    let prefix = format!("plan-card:{lane}:{session_key}:{request_id}");
    let copied_key = shell.chat_ui.copied_code_key.clone();
    let body = render_markdown(
        &prefix,
        &plan_text,
        &mut shell.chat_ui.text_cache,
        copied_key.as_deref(),
        |shell, block_id, _code, cx| {
            shell.chat_ui.copied_code_key = Some(block_id);
            cx.notify();
        },
        cx,
    );

    let lane_allow = lane.to_string();
    let req_allow = request_id.to_string();
    let lane_deny = lane.to_string();
    let req_deny = request_id.to_string();

    CreoSurface::new()
        .elevation(SurfaceElevation::Card)
        .padding(SurfacePadding::M)
        .map_div(|d| {
            d.w_full()
                .border_l_2()
                .border_color(to_rgba(theme.brand_primary))
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_S))
        })
        .child(
            CreoPill::new("Plan 承認")
                .variant(CreoPillVariant::Brand)
                .size(CreoPillSize::S),
        )
        .child(body)
        .child(
            div()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_S))
                .child(
                    CreoButton::new(
                        SharedString::from(format!("plan-allow-{request_id}")),
                        "承認して実行",
                    )
                    .variant(CreoButtonVariant::Primary)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.respond_permission_prompt(
                            lane_allow.clone(),
                            session_key,
                            req_allow.clone(),
                            PromptDecision::Allow,
                            true,
                            cx,
                        );
                    })),
                )
                .child(
                    CreoButton::new(
                        SharedString::from(format!("plan-deny-{request_id}")),
                        "却下",
                    )
                    .variant(CreoButtonVariant::Danger)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.respond_permission_prompt(
                            lane_deny.clone(),
                            session_key,
                            req_deny.clone(),
                            PromptDecision::Deny,
                            false,
                            cx,
                        );
                    })),
                ),
        )
        .into_any_element()
}

fn render_subagent_dock(chat: &ChatState, cx: &mut Context<VpShell>) -> Option<AnyElement> {
    let running = chat.running_subagents();
    if running.is_empty() {
        return None;
    }
    let theme = cx.creo_theme();
    let mut row = div()
        .w_full()
        .px(logical_px(tokens::SPACING_M))
        .py(logical_px(tokens::SPACING_XS))
        .bg(to_rgba(theme.surface_bg_subtle))
        .border_t_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_wrap()
        .items_center()
        .gap(logical_px(tokens::SPACING_S))
        .child(
            div()
                .flex()
                .items_center()
                .gap(logical_px(4.0))
                .child(
                    CreoIcon::new(CreoIconName::Cpu)
                        .size(CreoIconSize::Xs)
                        .rgb(theme.brand_primary),
                )
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(to_rgba(theme.text_secondary))
                        .child("Subagents"),
                ),
        );

    for agent in running {
        let detail = agent
            .task
            .as_ref()
            .map(|t| t.summary_line())
            .filter(|s| !s.is_empty());
        let label = match detail {
            Some(d) => format!("{} · {}", agent.title, d),
            None => agent.title,
        };
        row = row.child(
            CreoPill::new(SharedString::from(label))
                .variant(CreoPillVariant::Info)
                .size(CreoPillSize::S),
        );
    }

    Some(row.into_any_element())
}

fn render_codex_dock(
    shell: &mut VpShell,
    lane: &str,
    session_key: u32,
    chat: &ChatState,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    let unmatched_requests: Vec<CodexInteraction> = chat
        .codex_interactions
        .requests
        .iter()
        .filter(|r| {
            r.item_id.as_deref().is_none_or(|cid| {
                !chat.items.iter().any(|item| {
                    matches!(item, ChatItem::Assistant { codex_item_id: Some(id), .. } if id == cid)
                })
            })
        })
        .cloned()
        .collect();
    let has_queue = chat
        .codex_queue
        .as_ref()
        .is_some_and(|q| !q.items.is_empty() || q.error.is_some());

    if unmatched_requests.is_empty() && !has_queue && chat.codex_input_error.is_none() {
        return None;
    }

    let theme = cx.creo_theme();
    let mut col = div()
        .w_full()
        .px(logical_px(tokens::SPACING_M))
        .py(logical_px(tokens::SPACING_XS))
        .border_t_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS));

    for req in &unmatched_requests {
        col = col.child(render_codex_interaction_card(
            shell,
            lane,
            session_key,
            chat,
            req,
            cx,
        ));
    }

    if let Some(err) = chat.codex_input_error.as_deref() {
        let mut err_row = div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap(logical_px(tokens::SPACING_S))
            .child(
                CreoPill::new(SharedString::from(err.to_string()))
                    .variant(CreoPillVariant::Error)
                    .size(CreoPillSize::S),
            );
        if chat.failed_codex_input.is_some() {
            let lane_rec = lane.to_string();
            err_row = err_row.child(
                CreoButton::new("cx-recover-input", "入力欄に戻す")
                    .variant(CreoButtonVariant::Secondary)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(move |shell, _ev, window, cx| {
                        shell.recover_failed_codex_input(&lane_rec, session_key, window, cx);
                    })),
            );
        }
        col = col.child(err_row);
    }

    if let Some(queue) = chat.codex_queue.as_ref()
        && (!queue.items.is_empty() || queue.error.is_some())
    {
        col = col.child(render_codex_queue_bar(
            shell,
            lane,
            session_key,
            chat,
            queue,
            cx,
        ));
    }

    Some(col.into_any_element())
}

fn render_codex_interaction_card(
    shell: &mut VpShell,
    lane: &str,
    session_key: u32,
    chat: &ChatState,
    req: &CodexInteraction,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let sending = chat.codex_interactions.sending.contains(&req.request_id);
    let error = chat.codex_interactions.errors.get(&req.request_id).cloned();
    let drafts = chat.codex_interactions.draft_for(&req.request_id);

    let mut card = CreoSurface::new()
        .elevation(SurfaceElevation::Card)
        .padding(SurfacePadding::M)
        .map_div(|d| {
            d.w_full()
                .border_l_2()
                .border_color(to_rgba(theme.semantic_warning))
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_XS))
        })
        .child(
            div()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    CreoPill::new(SharedString::from(if req.kind.is_empty() {
                        "Codex".to_string()
                    } else {
                        req.kind.clone()
                    }))
                    .variant(CreoPillVariant::Warning)
                    .size(CreoPillSize::S),
                )
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(to_rgba(theme.text_primary))
                        .child(SharedString::from(req.title.clone())),
                ),
        );

    if !req.details.is_empty() {
        let det_key = format!("codex-det:{lane}:{session_key}:{}", req.request_id);
        let det_entity = shell.chat_ui.text_cache.get_or_sync(
            &det_key,
            &clamp_display_text(&req.details, 1500),
            tokens::TYPOGRAPHY_SIZE_XS,
            true,
            Some(to_hsla(theme.text_secondary)),
            cx,
        );
        card = card.child(det_entity);
    }

    // MCP Elicitation form
    if req.kind == "mcp_elicitation"
        && let Some(elic) = req.elicitation.as_ref()
    {
        if !elic.server_name.is_empty() || !elic.message.is_empty() {
            card = card.child(
                div()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                    .text_color(to_rgba(theme.text_primary))
                    .child(SharedString::from(format!(
                        "{}: {}",
                        elic.server_name, elic.message
                    ))),
            );
        }

        if let Some(url) = elic.url.clone() {
            let open_url = url.clone();
            let req_id = req.request_id.clone();
            let completed = drafts.get("url-complete").map(String::as_str) == Some("true");
            card = card
                .child(
                    CreoButton::new(
                        SharedString::from(format!("mcp-url-{}", req.request_id)),
                        SharedString::from(format!("外部ページを開く: {}", head_line(&url, 48))),
                    )
                    .variant(CreoButtonVariant::Secondary)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(move |shell, _ev, _win, _cx| {
                        shell.open_external_url(open_url.clone());
                    })),
                )
                .child(
                    CreoButton::new(
                        SharedString::from(format!("mcp-done-{}", req.request_id)),
                        if completed {
                            "☑ 外部ページで手続きを完了しました"
                        } else {
                            "☐ 外部ページで手続きを完了しました"
                        },
                    )
                    .variant(CreoButtonVariant::Ghost)
                    .size(CreoButtonSize::S)
                    .selected(completed)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.set_active_codex_draft(
                            &req_id,
                            "url-complete",
                            if completed { "false" } else { "true" }.to_string(),
                            cx,
                        );
                    })),
                );
        }

        let (field_answers, can_submit) = evaluate_mcp_elicitation(elic, &drafts, req.can_accept);
        for field in &elic.fields {
            let cur_val = drafts
                .get(&field.id)
                .cloned()
                .or_else(|| field.default_value.clone())
                .unwrap_or_default();
            let input_entity = shell.chat_ui.ensure_codex_field_input(
                &req.request_id,
                &field.id,
                &cur_val,
                &field.title,
                cx,
            );
            card = card.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(logical_px(2.0))
                    .child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .text_color(to_rgba(theme.text_secondary))
                            .child(SharedString::from(format!(
                                "{}（{}）",
                                field.title,
                                if field.required { "必須" } else { "任意" }
                            ))),
                    )
                    .child(input_entity),
            );
        }

        let lane_s = lane.to_string();
        let req_s = req.request_id.clone();
        let has_url = elic.url.is_some();
        let lane_d = lane.to_string();
        let req_d = req.request_id.clone();
        let lane_c = lane.to_string();
        let req_c = req.request_id.clone();

        card = card.child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(logical_px(tokens::SPACING_S))
                .child(
                    CreoButton::new(
                        SharedString::from(format!("mcp-submit-{}", req.request_id)),
                        if sending {
                            "送信中…"
                        } else if has_url {
                            "完了を伝える"
                        } else {
                            "回答する"
                        },
                    )
                    .variant(CreoButtonVariant::Primary)
                    .size(CreoButtonSize::S)
                    .disabled(sending || !can_submit)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        let ans = if has_url {
                            serde_json::json!({ "action": "accept" })
                        } else {
                            serde_json::to_value(&field_answers).unwrap_or_default()
                        };
                        shell.respond_codex_interaction(
                            lane_s.clone(),
                            session_key,
                            req_s.clone(),
                            "allow",
                            Some(ans),
                            cx,
                        );
                    })),
                )
                .child(
                    CreoButton::new(
                        SharedString::from(format!("mcp-decline-{}", req.request_id)),
                        "回答を辞退する",
                    )
                    .variant(CreoButtonVariant::Danger)
                    .size(CreoButtonSize::S)
                    .disabled(sending)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.respond_codex_interaction(
                            lane_d.clone(),
                            session_key,
                            req_d.clone(),
                            "deny",
                            None,
                            cx,
                        );
                    })),
                )
                .child(
                    CreoButton::new(
                        SharedString::from(format!("mcp-cancel-{}", req.request_id)),
                        "キャンセル",
                    )
                    .variant(CreoButtonVariant::Ghost)
                    .size(CreoButtonSize::S)
                    .disabled(sending)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.respond_codex_interaction(
                            lane_c.clone(),
                            session_key,
                            req_c.clone(),
                            "allow",
                            Some(serde_json::json!({ "action": "cancel" })),
                            cx,
                        );
                    })),
                ),
        );
    } else {
        // Standard Codex approval / question / permissions card
        let is_permissions = req.kind == "permissions";
        let mut can_accept = req.can_accept;

        if is_permissions {
            let any_allowed = req
                .questions
                .iter()
                .any(|q| q.id != "scope" && drafts.get(&q.id).map(String::as_str) == Some("allow"));
            can_accept &= any_allowed;
        } else {
            for q in &req.questions {
                if drafts
                    .get(&q.id)
                    .map(|s| s.trim().is_empty())
                    .unwrap_or(true)
                {
                    can_accept = false;
                }
            }
        }

        for q in &req.questions {
            if is_permissions {
                let req_id = req.request_id.clone();
                let q_id = q.id.clone();
                if q.id == "scope" {
                    let cur_scope = drafts.get("scope").map(String::as_str).unwrap_or("turn");
                    let req_t = req_id.clone();
                    let req_s = req_id.clone();
                    card = card.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(logical_px(tokens::SPACING_XS))
                            .child(
                                CreoButton::new(
                                    SharedString::from(format!("cx-scope-turn-{}", req.request_id)),
                                    "このターン",
                                )
                                .variant(CreoButtonVariant::Secondary)
                                .size(CreoButtonSize::S)
                                .selected(cur_scope == "turn")
                                .on_click(cx.listener(
                                    move |shell, _ev, _win, cx| {
                                        shell.set_active_codex_draft(
                                            &req_t,
                                            "scope",
                                            "turn".into(),
                                            cx,
                                        );
                                    },
                                )),
                            )
                            .child(
                                CreoButton::new(
                                    SharedString::from(format!("cx-scope-sess-{}", req.request_id)),
                                    "このセッション",
                                )
                                .variant(CreoButtonVariant::Secondary)
                                .size(CreoButtonSize::S)
                                .selected(cur_scope == "session")
                                .on_click(cx.listener(
                                    move |shell, _ev, _win, cx| {
                                        shell.set_active_codex_draft(
                                            &req_s,
                                            "scope",
                                            "session".into(),
                                            cx,
                                        );
                                    },
                                )),
                            ),
                    );
                } else {
                    let checked = drafts.get(&q.id).map(String::as_str) == Some("allow");
                    card = card.child(
                        CreoButton::new(
                            SharedString::from(format!("cx-perm-{}-{}", req.request_id, q.id)),
                            SharedString::from(format!(
                                "{} {}",
                                if checked { "☑" } else { "☐" },
                                q.question
                            )),
                        )
                        .variant(CreoButtonVariant::Secondary)
                        .size(CreoButtonSize::S)
                        .selected(checked)
                        .on_click(cx.listener(
                            move |shell, _ev, _win, cx| {
                                shell.set_active_codex_draft(
                                    &req_id,
                                    &q_id,
                                    if checked { "deny" } else { "allow" }.into(),
                                    cx,
                                );
                            },
                        )),
                    );
                }
            } else {
                let cur = drafts.get(&q.id).cloned().unwrap_or_default();
                let mut q_box = div().flex().flex_col().gap(logical_px(4.0)).child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                        .text_color(to_rgba(theme.text_primary))
                        .child(SharedString::from(q.question.clone())),
                );
                if !q.options.is_empty() {
                    let mut opts = div().flex().flex_wrap().gap(logical_px(tokens::SPACING_XS));
                    for (idx, opt) in q.options.iter().enumerate() {
                        let req_id = req.request_id.clone();
                        let q_id = q.id.clone();
                        let lbl = opt.label.clone();
                        let is_sel = cur == opt.label;
                        opts = opts.child(
                            CreoButton::new(
                                SharedString::from(format!(
                                    "cx-qopt-{}-{}-{idx}",
                                    req.request_id, q.id
                                )),
                                SharedString::from(opt.label.clone()),
                            )
                            .variant(CreoButtonVariant::Secondary)
                            .size(CreoButtonSize::S)
                            .selected(is_sel)
                            .on_click(cx.listener(
                                move |shell, _ev, win, cx| {
                                    if let Some(ent) = shell
                                        .chat_ui
                                        .codex_field_inputs
                                        .get(&(req_id.clone(), q_id.clone()))
                                        .cloned()
                                    {
                                        ent.update(cx, |input, cx| {
                                            input.set_text(lbl.clone(), win, cx);
                                        });
                                    }
                                    shell.set_active_codex_draft(&req_id, &q_id, lbl.clone(), cx);
                                },
                            )),
                        );
                    }
                    q_box = q_box.child(opts);
                }
                let input_entity = shell.chat_ui.ensure_codex_field_input(
                    &req.request_id,
                    &q.id,
                    &cur,
                    "回答を入力…",
                    cx,
                );
                q_box = q_box.child(input_entity);
                card = card.child(q_box);
            }
        }

        let lane_a = lane.to_string();
        let req_a = req.request_id.clone();
        let drafts_a = drafts.clone();
        let has_questions = !req.questions.is_empty();

        let lane_d = lane.to_string();
        let req_d = req.request_id.clone();

        let accept_label = if sending {
            "送信中…"
        } else if is_permissions {
            "選択した権限を許可"
        } else if has_questions {
            "回答する"
        } else {
            "今回のみ許可"
        };
        let deny_label = if req.cancel_on_deny == Some(true) {
            "許可せずターンを中断"
        } else if is_permissions {
            "許可しない"
        } else if has_questions {
            "回答を見送る"
        } else {
            "拒否"
        };

        card = card.child(
            div()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_S))
                .child(
                    CreoButton::new(
                        SharedString::from(format!("cx-accept-{}", req.request_id)),
                        accept_label,
                    )
                    .variant(CreoButtonVariant::Primary)
                    .size(CreoButtonSize::S)
                    .disabled(sending || !can_accept)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        let answers = if has_questions {
                            let mut map = drafts_a.clone();
                            if is_permissions {
                                map.entry("scope".into()).or_insert_with(|| "turn".into());
                            }
                            serde_json::to_value(map).ok()
                        } else {
                            None
                        };
                        shell.respond_codex_interaction(
                            lane_a.clone(),
                            session_key,
                            req_a.clone(),
                            "allow",
                            answers,
                            cx,
                        );
                    })),
                )
                .child(
                    CreoButton::new(
                        SharedString::from(format!("cx-deny-{}", req.request_id)),
                        deny_label,
                    )
                    .variant(CreoButtonVariant::Danger)
                    .size(CreoButtonSize::S)
                    .disabled(sending)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.respond_codex_interaction(
                            lane_d.clone(),
                            session_key,
                            req_d.clone(),
                            "deny",
                            None,
                            cx,
                        );
                    })),
                ),
        );
    }

    if let Some(err) = error {
        card = card.child(
            CreoPill::new(SharedString::from(err))
                .variant(CreoPillVariant::Error)
                .size(CreoPillSize::S),
        );
    }

    card.into_any_element()
}

fn render_codex_queue_bar(
    shell: &VpShell,
    lane: &str,
    session_key: u32,
    chat: &ChatState,
    queue: &CodexQueueView,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let codex_busy = chat.codex_input_request.is_some();
    let queue_disabled = codex_busy || !queue.ready;

    let mut title_group = div()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            CreoPill::new(SharedString::from(format!(
                "応答後に送信 · {}件",
                queue.items.len()
            )))
            .variant(CreoPillVariant::Info)
            .size(CreoPillSize::S),
        );
    if !queue.ready {
        title_group = title_group.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("一覧を更新中…"),
        );
    }

    let mut heading = div()
        .flex()
        .items_center()
        .justify_between()
        .gap(logical_px(tokens::SPACING_XS))
        .child(title_group);

    if queue.error.is_some() {
        let lane_ref = lane.to_string();
        let thread_ref = queue.thread_id.clone();
        heading = heading.child(
            CreoButton::new("cxq-refresh", "再取得")
                .variant(CreoButtonVariant::Secondary)
                .size(CreoButtonSize::S)
                .disabled(codex_busy)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.send_codex_input(
                        lane_ref.clone(),
                        session_key,
                        thread_ref.clone(),
                        build_codex_queue_refresh_payload(),
                        cx,
                    );
                })),
        );
    }

    let mut box_el = CreoSurface::new()
        .elevation(SurfaceElevation::Subtle)
        .padding(SurfacePadding::S)
        .map_div(|d| d.w_full().flex().flex_col().gap(logical_px(4.0)))
        .child(heading);

    if let Some(err) = queue.error.as_deref() {
        box_el = box_el.child(
            CreoPill::new(SharedString::from(err.to_string()))
                .variant(CreoPillVariant::Error)
                .size(CreoPillSize::S),
        );
    }

    let total = queue.items.len();
    for (idx, item) in queue.items.iter().enumerate() {
        let edit_key = (lane.to_string(), session_key, item.id.clone());
        let editing_input = shell
            .chat_ui
            .codex_queue_edit_inputs
            .get(&edit_key)
            .cloned();

        if let Some(edit_entity) = editing_input {
            let draft_text = edit_entity.read(cx).text().to_string();
            let can_save = !queue_disabled && !draft_text.trim().is_empty();
            let lane_save = lane.to_string();
            let thread_save = queue.thread_id.clone();
            let id_save = item.id.clone();

            let lane_cancel = lane.to_string();
            let id_cancel = item.id.clone();

            box_el = box_el.child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(logical_px(tokens::SPACING_XS))
                    .child(div().flex_1().min_w_0().child(edit_entity))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(logical_px(4.0))
                            .child(
                                CreoButton::new(
                                    SharedString::from(format!("cxq-save-{}", item.id)),
                                    "保存",
                                )
                                .variant(CreoButtonVariant::Primary)
                                .size(CreoButtonSize::S)
                                .disabled(!can_save)
                                .on_click(cx.listener(
                                    move |shell, _ev, _win, cx| {
                                        shell.save_codex_queue_edit(
                                            lane_save.clone(),
                                            session_key,
                                            thread_save.clone(),
                                            id_save.clone(),
                                            cx,
                                        );
                                    },
                                )),
                            )
                            .child(
                                CreoButton::new(
                                    SharedString::from(format!("cxq-cancel-{}", item.id)),
                                    "キャンセル",
                                )
                                .variant(CreoButtonVariant::Ghost)
                                .size(CreoButtonSize::S)
                                .on_click(cx.listener(
                                    move |shell, _ev, _win, cx| {
                                        shell.cancel_codex_queue_edit(
                                            &lane_cancel,
                                            session_key,
                                            &id_cancel,
                                            cx,
                                        );
                                    },
                                )),
                            ),
                    ),
            );
            continue;
        }

        let lane_start = lane.to_string();
        let thread_start = queue.thread_id.clone();
        let id_start = item.id.clone();

        let lane_edit = lane.to_string();
        let thread_edit = queue.thread_id.clone();
        let id_edit = item.id.clone();
        let text_edit = item.text.clone();

        let lane_up = lane.to_string();
        let thread_up = queue.thread_id.clone();
        let reorder_up = build_codex_queue_reorder_payload(&queue.items, idx, -1);

        let lane_down = lane.to_string();
        let thread_down = queue.thread_id.clone();
        let reorder_down = build_codex_queue_reorder_payload(&queue.items, idx, 1);

        let lane_del = lane.to_string();
        let thread_del = queue.thread_id.clone();
        let id_del = item.id.clone();

        let can_start = !queue_disabled && !chat.is_streaming && queue.turn_id.is_none();

        let mut actions = div()
            .flex()
            .items_center()
            .gap(logical_px(4.0))
            .child(
                CreoButton::new(SharedString::from(format!("cxq-start-{}", item.id)), "開始")
                    .variant(CreoButtonVariant::Secondary)
                    .size(CreoButtonSize::S)
                    .disabled(!can_start)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.request_chat_scroll_to_bottom();
                        shell.send_codex_input(
                            lane_start.clone(),
                            session_key,
                            thread_start.clone(),
                            serde_json::json!({ "kind": "start", "id": id_start }),
                            cx,
                        );
                    })),
            )
            .child(
                CreoButton::new(SharedString::from(format!("cxq-edit-{}", item.id)), "編集")
                    .variant(CreoButtonVariant::Ghost)
                    .size(CreoButtonSize::S)
                    .disabled(queue_disabled || !item.editable)
                    .on_click(cx.listener(move |shell, _ev, window, cx| {
                        shell.start_codex_queue_edit(
                            lane_edit.clone(),
                            session_key,
                            thread_edit.clone(),
                            id_edit.clone(),
                            text_edit.clone(),
                            window,
                            cx,
                        );
                    })),
            );

        if total > 1 {
            actions = actions
                .child(
                    CreoButton::new(SharedString::from(format!("cxq-up-{}", item.id)), "↑")
                        .variant(CreoButtonVariant::Ghost)
                        .size(CreoButtonSize::S)
                        .disabled(queue_disabled || reorder_up.is_none())
                        .on_click(cx.listener(move |shell, _ev, _win, cx| {
                            if let Some(payload) = reorder_up.clone() {
                                shell.send_codex_input(
                                    lane_up.clone(),
                                    session_key,
                                    thread_up.clone(),
                                    payload,
                                    cx,
                                );
                            }
                        })),
                )
                .child(
                    CreoButton::new(SharedString::from(format!("cxq-down-{}", item.id)), "↓")
                        .variant(CreoButtonVariant::Ghost)
                        .size(CreoButtonSize::S)
                        .disabled(queue_disabled || reorder_down.is_none())
                        .on_click(cx.listener(move |shell, _ev, _win, cx| {
                            if let Some(payload) = reorder_down.clone() {
                                shell.send_codex_input(
                                    lane_down.clone(),
                                    session_key,
                                    thread_down.clone(),
                                    payload,
                                    cx,
                                );
                            }
                        })),
                );
        }

        actions = actions.child(
            CreoButton::new(
                SharedString::from(format!("cxq-del-{}", item.id)),
                "取り消す",
            )
            .variant(CreoButtonVariant::Ghost)
            .size(CreoButtonSize::S)
            .disabled(queue_disabled)
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                shell.send_codex_input(
                    lane_del.clone(),
                    session_key,
                    thread_del.clone(),
                    serde_json::json!({ "kind": "delete", "id": id_del }),
                    cx,
                );
            })),
        );

        box_el = box_el.child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_primary))
                        .child(SharedString::from(head_line(&item.text, 100))),
                )
                .child(actions),
        );
    }

    box_el.into_any_element()
}

fn render_pending_followup_dock(
    shell: &VpShell,
    lane: &str,
    session_key: u32,
    chat: &ChatState,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    if chat.pending_followups.is_empty() {
        return None;
    }
    let theme = cx.creo_theme();
    let total = chat.pending_followups.len();
    let composer_has_draft = !shell.chat_input.read(cx).text().trim().is_empty()
        || !shell
            .chat_ui
            .attached_images_for(lane, session_key)
            .is_empty();

    let mut header_row = div()
        .flex()
        .items_center()
        .justify_between()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            CreoPill::new(SharedString::from(format!("応答後に送信 · {total}件")))
                .variant(CreoPillVariant::Warning)
                .size(CreoPillSize::S),
        );
    if composer_has_draft {
        header_row = header_row.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("入力欄が空のとき「編集」で戻せます"),
        );
    }

    let mut card = CreoSurface::new()
        .elevation(SurfaceElevation::Subtle)
        .padding(SurfacePadding::S)
        .map_div(|d| d.w_full().flex().flex_col().gap(logical_px(4.0)))
        .child(header_row);

    for (idx, item) in chat.pending_followups.iter().enumerate() {
        let item_id = item.id;
        let lane_edit = lane.to_string();
        let lane_up = lane.to_string();
        let lane_down = lane.to_string();
        let lane_del = lane.to_string();

        let mut summary = div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(logical_px(tokens::SPACING_XS))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_primary))
                    .child(SharedString::from(head_line(&item.text, 100))),
            );

        if !item.images.is_empty() {
            summary = summary.child(
                CreoPill::new(SharedString::from(format!("画像 {}枚", item.images.len())))
                    .variant(CreoPillVariant::Info)
                    .size(CreoPillSize::S),
            );
        }

        let mut actions = div().flex().items_center().gap(logical_px(4.0)).child(
            CreoButton::new(SharedString::from(format!("pf-edit-{item_id}")), "編集")
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .disabled(composer_has_draft)
                .on_click(cx.listener(move |shell, _ev, window, cx| {
                    shell.edit_pending_followup_item(&lane_edit, session_key, item_id, window, cx);
                })),
        );

        if total > 1 {
            actions = actions
                .child(
                    CreoButton::new(SharedString::from(format!("pf-up-{item_id}")), "↑")
                        .variant(CreoButtonVariant::Ghost)
                        .size(CreoButtonSize::S)
                        .disabled(idx == 0)
                        .on_click(cx.listener(move |shell, _ev, _win, cx| {
                            shell.move_pending_followup(&lane_up, session_key, item_id, -1, cx);
                        })),
                )
                .child(
                    CreoButton::new(SharedString::from(format!("pf-down-{item_id}")), "↓")
                        .variant(CreoButtonVariant::Ghost)
                        .size(CreoButtonSize::S)
                        .disabled(idx + 1 >= total)
                        .on_click(cx.listener(move |shell, _ev, _win, cx| {
                            shell.move_pending_followup(&lane_down, session_key, item_id, 1, cx);
                        })),
                );
        }

        actions = actions.child(
            CreoButton::new(SharedString::from(format!("pf-del-{item_id}")), "取り消す")
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.remove_pending_followup(&lane_del, session_key, item_id, cx);
                })),
        );

        card = card.child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(logical_px(tokens::SPACING_XS))
                .child(summary)
                .child(actions),
        );
    }

    Some(
        div()
            .w_full()
            .px(logical_px(tokens::SPACING_M))
            .py(logical_px(tokens::SPACING_XS))
            .border_t_1()
            .border_color(to_rgba(theme.surface_border_subtle))
            .child(card)
            .into_any_element(),
    )
}

#[allow(clippy::too_many_arguments)]
fn render_composer(
    shell: &VpShell,
    lane: &str,
    session_key: u32,
    session_entry: Option<&LaneSessionEntryWire>,
    chat: &ChatState,
    image_capable: bool,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let is_composing = shell.chat_input.read(cx).is_composing();
    let prompt_empty = shell.chat_input.read(cx).text().trim().is_empty();
    let voice_phase = shell.chat_ui.voice_phase;
    let is_recording = voice_phase == VoiceUiPhase::Recording;
    let is_transcribing = voice_phase == VoiceUiPhase::Transcribing;
    let base_disabled = is_composing || is_recording || is_transcribing || prompt_empty;

    let agent = session_entry.map_or("", |e| e.agent.as_str());
    let composer_mode = resolve_composer_mode(agent, chat);
    let primary_blocked = matches!(
        decide_composer_dispatch(agent, chat, SubmitIntent::Primary),
        ComposerDispatch::Blocked
    );
    let queue_blocked = matches!(
        decide_composer_dispatch(agent, chat, SubmitIntent::QueueAfterTurn),
        ComposerDispatch::Blocked
    );

    let mut wrapper = div()
        .w_full()
        .px(logical_px(tokens::SPACING_M))
        .py(logical_px(tokens::SPACING_S))
        .bg(to_rgba(theme.surface_bg_subtle))
        .border_t_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS));

    // Attachment chips row (scoped to the active `(lane, session)`).
    let session_images = shell.chat_ui.attached_images_for(lane, session_key);
    if !session_images.is_empty() {
        let mut chips = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(logical_px(tokens::SPACING_XS));
        for img in session_images {
            let img_id = img.id;
            let lane_rm = lane.to_string();
            chips = chips.child(
                div()
                    .flex()
                    .items_center()
                    .gap(logical_px(4.0))
                    .px(logical_px(tokens::SPACING_XS))
                    .py(logical_px(2.0))
                    .rounded(logical_px(tokens::RADIUS_S))
                    .bg(to_rgba(theme.surface_surface))
                    .border_1()
                    .border_color(to_rgba(theme.surface_border))
                    .child(
                        CreoIcon::new(CreoIconName::File)
                            .size(CreoIconSize::Xs)
                            .rgb(theme.brand_primary),
                    )
                    .child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .text_color(to_rgba(theme.text_primary))
                            .child(SharedString::from(format!(
                                "{} ({})",
                                img.filename,
                                format_bytes(img.bytes)
                            ))),
                    )
                    .child(
                        CreoButton::new(SharedString::from(format!("att-rm-{img_id}")), "✕")
                            .variant(CreoButtonVariant::Ghost)
                            .size(CreoButtonSize::S)
                            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                                shell.remove_attached_image(&lane_rm, session_key, img_id, cx);
                            })),
                    ),
            );
        }
        wrapper = wrapper.child(chips);
    }

    if let Some(err) = shell.chat_ui.attachment_error_for(lane, session_key) {
        wrapper = wrapper.child(
            CreoPill::new(SharedString::from(err.to_string()))
                .variant(CreoPillVariant::Error)
                .size(CreoPillSize::S),
        );
    }
    if let Some(err) = shell.chat_ui.voice_error.as_deref() {
        wrapper = wrapper.child(
            CreoPill::new(SharedString::from(format!("音声: {err}")))
                .variant(CreoPillVariant::Error)
                .size(CreoPillSize::S),
        );
    } else if is_recording || is_transcribing {
        wrapper = wrapper.child(
            CreoPill::new(if is_recording {
                "🎙 録音中…（もう一度押して停止・文字起こし）"
            } else {
                "🎙 Whisper 文字起こし中…"
            })
            .variant(CreoPillVariant::Brand)
            .size(CreoPillSize::S),
        );
    }

    let lane_voice = lane.to_string();
    let lane_stop = lane.to_string();

    let attach_disabled = !image_capable || is_transcribing;
    let attach_hover = to_rgba(theme.surface_bg_emphasis);
    let mut attach_btn = div()
        .id("chat-attach-image")
        .role(gpui::Role::Button)
        .aria_label("画像を添付")
        .flex()
        .items_center()
        .justify_center()
        .gap(logical_px(4.0))
        .min_h(logical_px(tokens::LAYOUT_TARGET_FOCUS))
        .px(logical_px(tokens::SPACING_S))
        .rounded(logical_px(tokens::RADIUS_XS))
        .bg(to_rgba(theme.surface_surface))
        .border_1()
        .border_color(to_rgba(theme.surface_border))
        .child(
            CreoIcon::new(CreoIconName::Plus)
                .size(CreoIconSize::S)
                .rgb(theme.text_primary),
        )
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_primary))
                .child("画像"),
        );
    let lane_pick = lane.to_string();
    if attach_disabled {
        attach_btn = attach_btn.opacity(0.5);
    } else {
        attach_btn = attach_btn
            .cursor_pointer()
            .hover(move |s| s.bg(attach_hover))
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                shell.pick_chat_images(lane_pick.clone(), session_key, cx);
            }));
    }

    let voice_disabled = is_transcribing || is_composing;
    let (voice_bg, voice_fg, voice_border) = if is_recording {
        (
            to_rgba(theme.semantic_error),
            creo_ui_gpui::on_solid_fill(theme.semantic_error),
            to_rgba(theme.semantic_error),
        )
    } else {
        (
            to_rgba(theme.surface_surface),
            to_rgba(theme.text_primary),
            to_rgba(theme.surface_border),
        )
    };
    let voice_hover = if is_recording {
        to_rgba(theme.semantic_error_hover)
    } else {
        to_rgba(theme.surface_bg_emphasis)
    };
    let mut voice_btn = div()
        .id("chat-voice-toggle")
        .role(gpui::Role::Button)
        .aria_label(if is_recording {
            "音声録音を停止"
        } else {
            "音声入力を開始"
        })
        .flex()
        .items_center()
        .justify_center()
        .gap(logical_px(4.0))
        .min_h(logical_px(tokens::LAYOUT_TARGET_FOCUS))
        .px(logical_px(tokens::SPACING_S))
        .rounded(logical_px(tokens::RADIUS_XS))
        .bg(voice_bg)
        .border_1()
        .border_color(voice_border)
        .text_color(voice_fg)
        .child(
            CreoIcon::new(CreoIconName::Microphone)
                .size(CreoIconSize::S)
                .color(voice_fg),
        );
    if is_recording {
        voice_btn = voice_btn.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .font_weight(gpui::FontWeight::MEDIUM)
                .child("停止"),
        );
    }
    if voice_disabled {
        voice_btn = voice_btn.opacity(0.5);
    } else {
        voice_btn = voice_btn
            .cursor_pointer()
            .hover(move |s| s.bg(voice_hover))
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                shell.toggle_voice_recording(lane_voice.clone(), session_key, cx);
            }));
    }

    let mut action_col = div()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .child(attach_btn)
        .child(voice_btn);

    match composer_mode {
        ComposerMode::Idle => {
            action_col = action_col.child(
                CreoButton::new("ws-chat-send", "送信")
                    .variant(CreoButtonVariant::Primary)
                    .size(CreoButtonSize::S)
                    .disabled(base_disabled || primary_blocked)
                    .on_click(cx.listener(|shell, _ev, window, cx| {
                        if !shell.chat_input.read(cx).can_submit() {
                            return;
                        }
                        let text = shell.chat_input.read(cx).text().to_string();
                        shell.submit_chat_prompt_with_intent(
                            text,
                            SubmitIntent::Primary,
                            window,
                            cx,
                        );
                    })),
            );
        }
        ComposerMode::SteerStreaming | ComposerMode::CodexStreaming => {
            action_col = action_col
                .child(
                    CreoButton::new("chat-stop-stream", "停止")
                        .variant(CreoButtonVariant::Danger)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(move |shell, _ev, _win, cx| {
                            shell.interrupt_chat(lane_stop.clone(), session_key, cx);
                        })),
                )
                .child(
                    CreoButton::new("chat-queue-after-turn", "応答後に送信")
                        .variant(CreoButtonVariant::Secondary)
                        .size(CreoButtonSize::S)
                        .disabled(base_disabled || queue_blocked)
                        .on_click(cx.listener(|shell, _ev, window, cx| {
                            if !shell.chat_input.read(cx).can_submit() {
                                return;
                            }
                            let text = shell.chat_input.read(cx).text().to_string();
                            shell.submit_chat_prompt_with_intent(
                                text,
                                SubmitIntent::QueueAfterTurn,
                                window,
                                cx,
                            );
                        })),
                )
                .child(
                    CreoButton::new("chat-send-now", "今すぐ送信")
                        .variant(CreoButtonVariant::Primary)
                        .size(CreoButtonSize::S)
                        .disabled(base_disabled || primary_blocked)
                        .on_click(cx.listener(|shell, _ev, window, cx| {
                            if !shell.chat_input.read(cx).can_submit() {
                                return;
                            }
                            let text = shell.chat_input.read(cx).text().to_string();
                            shell.submit_chat_prompt_with_intent(
                                text,
                                SubmitIntent::Primary,
                                window,
                                cx,
                            );
                        })),
                );
        }
        ComposerMode::QueueOnlyStreaming => {
            action_col = action_col
                .child(
                    CreoButton::new("chat-stop-stream", "停止")
                        .variant(CreoButtonVariant::Danger)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(move |shell, _ev, _win, cx| {
                            shell.interrupt_chat(lane_stop.clone(), session_key, cx);
                        })),
                )
                .child(
                    CreoButton::new("chat-queue-after-turn", "応答後に送信")
                        .variant(CreoButtonVariant::Primary)
                        .size(CreoButtonSize::S)
                        .disabled(base_disabled || queue_blocked)
                        .on_click(cx.listener(|shell, _ev, window, cx| {
                            if !shell.chat_input.read(cx).can_submit() {
                                return;
                            }
                            let text = shell.chat_input.read(cx).text().to_string();
                            shell.submit_chat_prompt_with_intent(
                                text,
                                SubmitIntent::QueueAfterTurn,
                                window,
                                cx,
                            );
                        })),
                );
        }
    }

    let lane_paste_action = lane.to_string();
    let lane_paste_key = lane.to_string();
    // GPUI 0.3.0 dispatches bound actions (`cmd-v` / `ctrl-v` -> `CreoTextarea::Paste`) BEFORE
    // `capture_key_down`, so we intercept `TextareaPaste` in the action Capture phase here while
    // keeping `capture_key_down` for unbound `Shift+Insert` paste and `Alt+Enter` queue submit.
    let input_wrapper = div()
        .flex_1()
        .min_w_0()
        .capture_action::<TextareaPaste>(cx.listener(
            move |shell, _action: &TextareaPaste, window, cx| {
                if shell.chat_input.read(cx).is_composing() {
                    return;
                }
                if shell.handle_composer_paste(
                    &lane_paste_action,
                    session_key,
                    image_capable,
                    window,
                    cx,
                ) {
                    cx.stop_propagation();
                }
            },
        ))
        .capture_key_down(cx.listener(move |shell, ev: &KeyDownEvent, window, cx| {
            if shell.chat_input.read(cx).is_composing() {
                return;
            }
            if is_paste_keystroke(&ev.keystroke, cfg!(target_os = "macos")) {
                if shell.handle_composer_paste(
                    &lane_paste_key,
                    session_key,
                    image_capable,
                    window,
                    cx,
                ) {
                    cx.stop_propagation();
                }
                return;
            }
            if is_queue_submit_keystroke(&ev.keystroke)
                && shell.chat_ui.voice_phase == VoiceUiPhase::Idle
                && shell.chat_input.read(cx).can_submit()
            {
                cx.stop_propagation();
                let text = shell.chat_input.read(cx).text().to_string();
                shell.submit_chat_prompt_with_intent(
                    text,
                    SubmitIntent::QueueAfterTurn,
                    window,
                    cx,
                );
            }
        }))
        .child(shell.chat_input.clone());

    let input_row = div()
        .w_full()
        .flex()
        .items_end()
        .gap(logical_px(tokens::SPACING_S))
        .child(input_wrapper)
        .child(action_col);

    wrapper.child(input_row).into_any_element()
}

// ---------------------------------------------------------------------------
// VpShell Chat Actions (co-located to keep `ui/mod.rs` edits minimal)
// ---------------------------------------------------------------------------

impl VpShell {
    pub(crate) fn active_lane_and_session(&self) -> Option<(String, u32)> {
        let lane = self.ui.sidebar_state.active_lane_address.clone()?;
        let session = self
            .ui
            .sidebar_state
            .lanes_by_repo
            .values()
            .flatten()
            .find(|l| l.address.key() == lane)
            .and_then(|l| l.sessions.as_ref().map(|s| s.focused))
            .unwrap_or(1);
        Some((lane, session))
    }

    pub(crate) fn session_agent(&self, lane: &str, session: u32) -> String {
        self.ui
            .sidebar_state
            .lanes_by_repo
            .values()
            .flatten()
            .find(|l| l.address.key() == lane)
            .and_then(|l| l.sessions.as_ref())
            .and_then(|reg| reg.sessions.iter().find(|s| s.key == session))
            .map(|s| s.agent.clone())
            .unwrap_or_default()
    }

    pub(crate) fn handle_composer_paste(
        &mut self,
        lane: &str,
        session: u32,
        image_capable: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(item) = cx.read_from_clipboard() else {
            return false;
        };
        let existing_count = self.chat_ui.attached_images_for(lane, session).len();
        let extraction = extract_clipboard_paste(
            &item,
            self.chat_ui.next_image_id,
            existing_count,
            image_capable,
        );
        if !extraction.should_stop_propagation {
            return false;
        }
        let mut final_error = extraction.error;
        for img in extraction.images {
            if let Err(err) = self.chat_ui.push_attached_image(lane, session, img) {
                final_error.get_or_insert(err);
                break;
            }
        }
        self.chat_ui
            .set_attachment_error(lane, session, final_error);
        if let Some(text) = extraction.text_to_insert {
            self.chat_input.update(cx, |textarea, cx| {
                textarea.replace_text_in_range(None, &text, window, cx);
            });
        }
        cx.notify();
        true
    }

    pub(crate) fn submit_chat_prompt_with_attachments(
        &mut self,
        prompt: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.submit_chat_prompt_with_intent(prompt, SubmitIntent::Primary, window, cx);
    }

    pub(crate) fn submit_chat_prompt_with_intent(
        &mut self,
        prompt: String,
        intent: SubmitIntent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((lane, session)) = self.active_lane_and_session() else {
            return;
        };
        let trimmed = prompt.trim().to_string();
        if trimmed.is_empty() {
            if !self.chat_ui.attached_images_for(&lane, session).is_empty() {
                self.chat_ui.set_attachment_error(
                    &lane,
                    session,
                    Some("画像とあわせてメッセージを入力してください".to_string()),
                );
                cx.notify();
            }
            return;
        }

        let agent = self.session_agent(&lane, session);
        let (dispatch, has_failed_submission) = {
            let chat_snapshot = self
                .ui
                .chat_models
                .get(&lane)
                .and_then(|m| m.get(&session))
                .cloned()
                .unwrap_or_default();
            let dispatch = decide_composer_dispatch(&agent, &chat_snapshot, intent);
            let failed = chat_snapshot
                .submission
                .as_ref()
                .is_some_and(|s| s.status == super::model::SubmissionStatus::Failed);
            (dispatch, failed)
        };

        if matches!(dispatch, ComposerDispatch::Blocked) {
            return;
        }

        let attached_images = self.chat_ui.take_attached_images_for(&lane, session);
        let images_json: Vec<serde_json::Value> = attached_images
            .iter()
            .map(AttachedImage::to_wire_json)
            .collect();

        self.chat_input.update(cx, |input, cx| {
            input.set_text("", window, cx);
        });
        self.chat_ui.set_attachment_error(&lane, session, None);

        match dispatch {
            ComposerDispatch::Blocked => unreachable!("returned early above"),
            ComposerDispatch::EnqueueFollowup => {
                let st = self
                    .ui
                    .chat_models
                    .entry(lane)
                    .or_default()
                    .entry(session)
                    .or_default();
                st.enqueue_followup(trimmed, attached_images);
                cx.notify();
            }
            ComposerDispatch::CodexSteer { thread_id, turn_id } => {
                self.request_chat_scroll_to_bottom();
                let client_id = self.next_chat_request_id("codex-in");
                let action =
                    build_codex_queue_steer_payload(&trimmed, &turn_id, &client_id, images_json);
                self.send_codex_input_with_draft(
                    lane,
                    session,
                    thread_id,
                    action,
                    Some((trimmed, attached_images)),
                    cx,
                );
            }
            ComposerDispatch::CodexQueueAdd { thread_id } => {
                let client_id = self.next_chat_request_id("codex-in");
                let action = build_codex_queue_add_payload(&trimmed, &client_id, images_json);
                self.send_codex_input_with_draft(
                    lane,
                    session,
                    thread_id,
                    action,
                    Some((trimmed, attached_images)),
                    cx,
                );
            }
            ComposerDispatch::SubmitNow => {
                self.request_chat_scroll_to_bottom();
                if has_failed_submission
                    && let Some(st) = self
                        .ui
                        .chat_models
                        .get_mut(&lane)
                        .and_then(|m| m.get_mut(&session))
                {
                    st.submission = None;
                }
                let request_id = self.next_chat_request_id("gpui-req");
                crate::app::dispatch_window_event(
                    crate::events::AppEvent::ConversationSubmit {
                        request_id,
                        lane,
                        prompt: trimmed,
                        session: Some(session),
                        images: images_json,
                    },
                    &mut self.ui,
                    &self.runtime,
                );
                cx.notify();
            }
        }
    }

    pub(crate) fn flush_pending_followups(&mut self) {
        let mut ready_to_send: Vec<(String, u32, PendingFollowup)> = Vec::new();
        for (lane, sessions) in &mut self.ui.chat_models {
            for (&session, state) in sessions.iter_mut() {
                if let Some(followup) = state.take_ready_followup() {
                    ready_to_send.push((lane.clone(), session, followup));
                }
            }
        }
        let active = self.active_lane_and_session();
        let mut flushed_active = false;
        for (lane, session, followup) in ready_to_send {
            if should_scroll_after_followup_flush(active.as_ref(), &lane, session) {
                flushed_active = true;
            }
            let images: Vec<serde_json::Value> = followup
                .images
                .iter()
                .map(AttachedImage::to_wire_json)
                .collect();
            let request_id = self.next_chat_request_id("gpui-followup");
            crate::app::dispatch_window_event(
                crate::events::AppEvent::ConversationSubmit {
                    request_id,
                    lane,
                    prompt: followup.text,
                    session: Some(session),
                    images,
                },
                &mut self.ui,
                &self.runtime,
            );
        }
        if flushed_active {
            self.request_chat_scroll_to_bottom();
        }
    }

    pub(crate) fn interrupt_chat(&mut self, lane: String, session: u32, cx: &mut Context<Self>) {
        if let Some(st) = self
            .ui
            .chat_models
            .get_mut(&lane)
            .and_then(|m| m.get_mut(&session))
        {
            st.interrupt_requested = true;
        }
        crate::app::dispatch_window_event(
            crate::events::AppEvent::ConversationInterrupt {
                lane,
                session: Some(session),
            },
            &mut self.ui,
            &self.runtime,
        );
        cx.notify();
    }

    pub(crate) fn pick_chat_images(&mut self, lane: String, session: u32, cx: &mut Context<Self>) {
        let (tx, rx) = async_channel::bounded::<Vec<Result<AttachedImage, String>>>(1);
        self.runtime.rt_handle.spawn_blocking(move || {
            let picked = rfd::FileDialog::new()
                .set_title("添付する画像を選択（PNG / JPEG / WebP / GIF、各 5MB まで）")
                .add_filter("Images", &["png", "jpg", "jpeg", "webp", "gif"])
                .pick_files();
            let Some(paths) = picked else {
                let _ = tx.send_blocking(Vec::new());
                return;
            };
            let mut results = Vec::with_capacity(paths.len());
            for path in paths {
                results.push(super::model::read_attached_image(0, &path));
            }
            let _ = tx.send_blocking(results);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(results) = rx.recv().await {
                let _ = this.update(cx, |shell, cx| {
                    shell.apply_picked_images(&lane, session, results, cx);
                });
            }
        })
        .detach();
    }

    fn apply_picked_images(
        &mut self,
        lane: &str,
        session: u32,
        results: Vec<Result<AttachedImage, String>>,
        cx: &mut Context<Self>,
    ) {
        if results.is_empty() {
            return;
        }
        let mut last_error: Option<String> = None;
        for res in results {
            match res {
                Ok(img) => {
                    if let Err(err) = self.chat_ui.push_attached_image(lane, session, img) {
                        last_error = Some(err);
                        break;
                    }
                }
                Err(err) => {
                    last_error = Some(err);
                }
            }
        }
        self.chat_ui.set_attachment_error(lane, session, last_error);
        cx.notify();
    }

    pub(crate) fn remove_attached_image(
        &mut self,
        lane: &str,
        session: u32,
        id: u64,
        cx: &mut Context<Self>,
    ) {
        self.chat_ui.remove_attached_image_for(lane, session, id);
        cx.notify();
    }

    pub(crate) fn toggle_voice_recording(
        &mut self,
        lane: String,
        session: u32,
        cx: &mut Context<Self>,
    ) {
        self.chat_ui.voice_error = None;
        match self.chat_ui.voice_phase {
            VoiceUiPhase::Idle => {
                self.chat_ui.voice_phase = VoiceUiPhase::Recording;
                crate::app::dispatch_window_event(
                    crate::events::AppEvent::VoiceStart { lane, session },
                    &mut self.ui,
                    &self.runtime,
                );
            }
            VoiceUiPhase::Recording => {
                self.chat_ui.voice_phase = VoiceUiPhase::Transcribing;
                crate::app::dispatch_window_event(
                    crate::events::AppEvent::VoiceStop { lane, session },
                    &mut self.ui,
                    &self.runtime,
                );
            }
            VoiceUiPhase::Transcribing => {}
        }
        cx.notify();
    }

    pub(crate) fn drain_voice_result(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some((_lane, _session, res)) = self.ui.last_voice_result.take() else {
            return;
        };
        self.chat_ui.voice_phase = VoiceUiPhase::Idle;
        match res {
            Ok(transcript) => {
                let text = transcript.trim();
                if !text.is_empty() {
                    self.chat_input.update(cx, |textarea, cx| {
                        let existing = textarea.text().to_string();
                        let combined = if existing.is_empty() {
                            text.to_string()
                        } else if existing.ends_with('\n') || existing.ends_with(' ') {
                            format!("{existing}{text}")
                        } else {
                            format!("{existing} {text}")
                        };
                        textarea.set_text(combined, window, cx);
                    });
                }
                self.chat_ui.voice_error = None;
            }
            Err(err) => {
                self.chat_ui.voice_error = Some(err);
            }
        }
    }

    pub(crate) fn respond_question_prompt(
        &mut self,
        lane: String,
        session: u32,
        request_id: String,
        answers: BTreeMap<String, String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(st) = self
            .ui
            .chat_models
            .get_mut(&lane)
            .and_then(|m| m.get_mut(&session))
        {
            st.mark_prompt_answered(
                &request_id,
                Some(answers.clone()),
                Some(PromptDecision::Allow),
            );
        }
        self.chat_ui.clear_prompt_state(&request_id);
        let answers_json = serde_json::to_value(answers).ok();
        crate::app::dispatch_window_event(
            crate::events::AppEvent::ConversationRespond {
                lane,
                request_id,
                session: Some(session),
                answers: answers_json,
                behavior: None,
                message: None,
            },
            &mut self.ui,
            &self.runtime,
        );
        cx.notify();
    }

    pub(crate) fn cancel_question_prompt(
        &mut self,
        lane: String,
        session: u32,
        request_id: String,
        cx: &mut Context<Self>,
    ) {
        if let Some(st) = self
            .ui
            .chat_models
            .get_mut(&lane)
            .and_then(|m| m.get_mut(&session))
        {
            st.mark_prompt_answered(&request_id, None, Some(PromptDecision::Deny));
        }
        self.chat_ui.clear_prompt_state(&request_id);
        crate::app::dispatch_window_event(
            crate::events::AppEvent::ConversationRespond {
                lane,
                request_id,
                session: Some(session),
                answers: None,
                behavior: Some("deny".to_string()),
                message: Some(
                    "ユーザーが質問をキャンセルしました（回答なしで進めてください）".into(),
                ),
            },
            &mut self.ui,
            &self.runtime,
        );
        cx.notify();
    }

    pub(crate) fn respond_permission_prompt(
        &mut self,
        lane: String,
        session: u32,
        request_id: String,
        decision: PromptDecision,
        is_plan: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(st) = self
            .ui
            .chat_models
            .get_mut(&lane)
            .and_then(|m| m.get_mut(&session))
        {
            st.mark_prompt_answered(&request_id, None, Some(decision));
        }
        let behavior = match decision {
            PromptDecision::Allow => "allow",
            PromptDecision::AllowSession => "allow_session",
            PromptDecision::Deny => "deny",
        };
        crate::app::dispatch_window_event(
            crate::events::AppEvent::ConversationRespond {
                lane: lane.clone(),
                request_id,
                session: Some(session),
                answers: None,
                behavior: Some(behavior.to_string()),
                message: None,
            },
            &mut self.ui,
            &self.runtime,
        );
        if is_plan && decision == PromptDecision::Allow {
            self.set_permission_mode(lane, session, "default".to_string(), cx);
        }
        cx.notify();
    }

    pub(crate) fn set_active_codex_draft(
        &mut self,
        request_id: &str,
        key: &str,
        value: String,
        cx: &mut Context<Self>,
    ) {
        if let Some((lane, session)) = self.active_lane_and_session()
            && let Some(st) = self
                .ui
                .chat_models
                .get_mut(&lane)
                .and_then(|m| m.get_mut(&session))
        {
            st.codex_interactions.set_draft(request_id, key, value);
            cx.notify();
        }
    }

    pub(crate) fn respond_codex_interaction(
        &mut self,
        lane: String,
        session: u32,
        request_id: String,
        behavior: &str,
        answers: Option<serde_json::Value>,
        cx: &mut Context<Self>,
    ) {
        let started = self
            .ui
            .chat_models
            .get_mut(&lane)
            .and_then(|m| m.get_mut(&session))
            .is_some_and(|st| st.codex_interactions.begin_response(&request_id));
        if !started {
            return;
        }
        crate::app::dispatch_window_event(
            crate::events::AppEvent::ConversationRespond {
                lane,
                request_id,
                session: Some(session),
                answers,
                behavior: Some(behavior.to_string()),
                message: None,
            },
            &mut self.ui,
            &self.runtime,
        );
        cx.notify();
    }

    pub(crate) fn send_codex_input(
        &mut self,
        lane: String,
        session: u32,
        thread_id: String,
        action: serde_json::Value,
        cx: &mut Context<Self>,
    ) {
        let _ = self.send_codex_input_with_draft(lane, session, thread_id, action, None, cx);
    }

    pub(crate) fn send_codex_input_with_draft(
        &mut self,
        lane: String,
        session: u32,
        thread_id: String,
        action: serde_json::Value,
        draft: Option<(String, Vec<AttachedImage>)>,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        let is_busy = self
            .ui
            .chat_models
            .get(&lane)
            .and_then(|m| m.get(&session))
            .is_some_and(|st| st.codex_input_request.is_some());
        if is_busy {
            return None;
        }
        let request_id = self.next_chat_request_id("codex-q");
        if let Some(st) = self
            .ui
            .chat_models
            .get_mut(&lane)
            .and_then(|m| m.get_mut(&session))
        {
            st.codex_input_request = Some(request_id.clone());
            st.codex_input_error = None;
            st.failed_codex_input = None;
            if let Some((text, images)) = draft {
                st.begin_codex_input_draft(request_id.clone(), text, images);
            }
        }
        crate::app::dispatch_window_event(
            crate::events::AppEvent::ConversationCodexInput {
                lane,
                session,
                thread_id,
                request_id: request_id.clone(),
                action,
            },
            &mut self.ui,
            &self.runtime,
        );
        cx.notify();
        Some(request_id)
    }

    pub(crate) fn set_conversation_settings(
        &mut self,
        lane: String,
        session: u32,
        settings: serde_json::Value,
        request_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        crate::app::dispatch_window_event(
            crate::events::AppEvent::ConversationSetSettings {
                lane,
                session: u64::from(session),
                settings,
                request_id,
            },
            &mut self.ui,
            &self.runtime,
        );
        cx.notify();
    }

    pub(crate) fn set_codex_settings(
        &mut self,
        lane: String,
        session: u32,
        settings: serde_json::Value,
        cx: &mut Context<Self>,
    ) {
        let req_id = self.next_chat_request_id("codex-cfg");
        if let Some(st) = self
            .ui
            .chat_models
            .get_mut(&lane)
            .and_then(|m| m.get_mut(&session))
        {
            st.codex_settings_request = Some(req_id.clone());
            st.codex_settings_error = None;
        }
        self.set_conversation_settings(lane, session, settings, Some(req_id), cx);
    }

    pub(crate) fn set_permission_mode(
        &mut self,
        lane: String,
        session: u32,
        mode: String,
        cx: &mut Context<Self>,
    ) {
        if let Some(st) = self
            .ui
            .chat_models
            .get_mut(&lane)
            .and_then(|m| m.get_mut(&session))
        {
            st.permission_mode = Some(mode.clone());
        }
        crate::app::dispatch_window_event(
            crate::events::AppEvent::ConversationSetPermissionMode {
                lane,
                mode,
                session: Some(session),
            },
            &mut self.ui,
            &self.runtime,
        );
        cx.notify();
    }

    pub(crate) fn set_session_mode(
        &mut self,
        lane: String,
        session: u32,
        mode: String,
        cx: &mut Context<Self>,
    ) {
        crate::app::dispatch_window_event(
            crate::events::AppEvent::SessionSetMode {
                lane,
                session,
                mode,
            },
            &mut self.ui,
            &self.runtime,
        );
        cx.notify();
    }

    pub(crate) fn remove_session(&mut self, lane: String, session: u32, cx: &mut Context<Self>) {
        crate::app::dispatch_window_event(
            crate::events::AppEvent::ConversationSessionRemove { lane, session },
            &mut self.ui,
            &self.runtime,
        );
        cx.notify();
    }

    pub(crate) fn toggle_new_pane_menu(&mut self, lane: String, cx: &mut Context<Self>) {
        self.chat_ui.new_pane_menu_open = !self.chat_ui.new_pane_menu_open;
        if self.chat_ui.new_pane_menu_open {
            crate::app::dispatch_window_event(
                crate::events::AppEvent::AgentsFetch { lane, req: None },
                &mut self.ui,
                &self.runtime,
            );
        }
        cx.notify();
    }

    pub(crate) fn create_new_session(
        &mut self,
        lane: String,
        engine: Option<String>,
        mode: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.chat_ui.new_pane_menu_open = false;
        crate::app::dispatch_window_event(
            crate::events::AppEvent::ConsoleNewSession { lane, engine, mode },
            &mut self.ui,
            &self.runtime,
        );
        cx.notify();
    }

    pub(crate) fn quick_new_pane(&mut self, cx: &mut Context<Self>) {
        let Some(lane) = self.ui.sidebar_state.active_lane_address.clone() else {
            return;
        };
        let prefs = super::model::resolve_new_pane_prefs(
            self.ui
                .last_daemon_settings
                .as_ref()
                .and_then(|d| d.new_pane.as_ref()),
            self.ui.sidebar_state.activity.new_pane.as_ref(),
        );
        let Some(slot) = prefs.quick else {
            return;
        };
        self.create_new_session(lane, Some(slot.engine), Some(slot.mode), cx);
    }

    pub(crate) fn recover_failed_submission(
        &mut self,
        lane: &str,
        session: u32,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(failed) = self
            .ui
            .chat_models
            .get_mut(lane)
            .and_then(|m| m.get_mut(&session))
            .and_then(|st| st.take_failed_submission())
        else {
            return;
        };
        self.chat_input.update(cx, |textarea, cx| {
            textarea.set_text(failed.text, window, cx);
        });
        for img in failed.images {
            let preview_id = self.chat_ui.next_image_id;
            let bytes = img.data.len() * 3 / 4;
            let _ = self.chat_ui.push_attached_image(
                lane,
                session,
                AttachedImage {
                    id: preview_id,
                    filename: format!("image-{preview_id}"),
                    media_type: img.media_type,
                    data_base64: img.data,
                    bytes,
                },
            );
        }
        cx.notify();
    }

    pub(crate) fn edit_pending_followup_item(
        &mut self,
        lane: &str,
        session: u32,
        followup_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let composer_has_draft = !self.chat_input.read(cx).text().trim().is_empty()
            || !self.chat_ui.attached_images_for(lane, session).is_empty();
        if composer_has_draft {
            return;
        }
        let Some(item) = self
            .ui
            .chat_models
            .get_mut(lane)
            .and_then(|m| m.get_mut(&session))
            .and_then(|st| st.remove_followup(followup_id))
        else {
            return;
        };
        self.chat_input.update(cx, |textarea, cx| {
            textarea.set_text(item.text, window, cx);
        });
        for img in item.images {
            let _ = self.chat_ui.push_attached_image(lane, session, img);
        }
        self.chat_ui.set_attachment_error(lane, session, None);
        let focus_handle = self.chat_input.read(cx).focus_handle(cx);
        window.focus(&focus_handle, cx);
        cx.notify();
    }

    pub(crate) fn move_pending_followup(
        &mut self,
        lane: &str,
        session: u32,
        followup_id: u64,
        delta: isize,
        cx: &mut Context<Self>,
    ) {
        if let Some(st) = self
            .ui
            .chat_models
            .get_mut(lane)
            .and_then(|m| m.get_mut(&session))
            && st.move_followup(followup_id, delta)
        {
            cx.notify();
        }
    }

    pub(crate) fn remove_pending_followup(
        &mut self,
        lane: &str,
        session: u32,
        followup_id: u64,
        cx: &mut Context<Self>,
    ) {
        if let Some(st) = self
            .ui
            .chat_models
            .get_mut(lane)
            .and_then(|m| m.get_mut(&session))
            && st.remove_followup(followup_id).is_some()
        {
            cx.notify();
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start_codex_queue_edit(
        &mut self,
        lane: String,
        session: u32,
        thread_id: String,
        item_id: String,
        initial_text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = (lane.clone(), session, item_id.clone());
        let weak = cx.weak_entity();
        let lane_submit = lane;
        let thread_submit = thread_id;
        let id_submit = item_id;
        let entity = cx.new(|cx| {
            CreoInput::new("待機入力を編集…", cx)
                .with_text(initial_text)
                .on_submit(move |_text, window, cx| {
                    let weak = weak.clone();
                    let lane = lane_submit.clone();
                    let thread_id = thread_submit.clone();
                    let item_id = id_submit.clone();
                    window.defer(cx, move |_window, cx| {
                        let _ = weak.update(cx, |shell, cx| {
                            shell.save_codex_queue_edit(lane, session, thread_id, item_id, cx);
                        });
                    });
                })
        });
        cx.observe(&entity, |_shell, _input, cx| {
            cx.notify();
        })
        .detach();
        let focus_handle = entity.read(cx).focus_handle(cx);
        self.chat_ui.codex_queue_edit_inputs.insert(key, entity);
        window.focus(&focus_handle, cx);
        cx.notify();
    }

    pub(crate) fn recover_failed_codex_input(
        &mut self,
        lane: &str,
        session: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(failed) = self
            .ui
            .chat_models
            .get_mut(lane)
            .and_then(|m| m.get_mut(&session))
            .and_then(|st| st.take_failed_codex_input())
        else {
            return;
        };
        self.chat_input.update(cx, |textarea, cx| {
            textarea.set_text(failed.text, window, cx);
        });
        for img in failed.images {
            let _ = self.chat_ui.push_attached_image(lane, session, img);
        }
        self.chat_ui.set_attachment_error(lane, session, None);
        let focus_handle = self.chat_input.read(cx).focus_handle(cx);
        window.focus(&focus_handle, cx);
        cx.notify();
    }

    pub(crate) fn save_codex_queue_edit(
        &mut self,
        lane: String,
        session: u32,
        thread_id: String,
        item_id: String,
        cx: &mut Context<Self>,
    ) {
        let can_save = self
            .ui
            .chat_models
            .get(&lane)
            .and_then(|m| m.get(&session))
            .is_some_and(|st| can_save_codex_queue_edit(st, &thread_id, &item_id));
        if !can_save {
            return;
        }
        let key = (lane.clone(), session, item_id.clone());
        let Some(entity) = self.chat_ui.codex_queue_edit_inputs.get(&key).cloned() else {
            return;
        };
        let text = entity.read(cx).text().to_string();
        let Some(payload) = build_codex_queue_update_payload(&item_id, &text) else {
            return;
        };
        if let Some(req_id) =
            self.send_codex_input_with_draft(lane.clone(), session, thread_id, payload, None, cx)
        {
            self.chat_ui
                .pending_codex_edit_close
                .insert((lane, session), (req_id, item_id));
        }
    }

    pub(crate) fn cancel_codex_queue_edit(
        &mut self,
        lane: &str,
        session: u32,
        item_id: &str,
        cx: &mut Context<Self>,
    ) {
        let key = (lane.to_string(), session, item_id.to_string());
        if self
            .chat_ui
            .pending_codex_edit_close
            .get(&(lane.to_string(), session))
            .is_some_and(|(_, id)| id == item_id)
        {
            self.chat_ui
                .pending_codex_edit_close
                .remove(&(lane.to_string(), session));
        }
        if self.chat_ui.codex_queue_edit_inputs.remove(&key).is_some() {
            cx.notify();
        }
    }

    pub(crate) fn open_external_url(&self, url: String) {
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return;
        }
        self.runtime.rt_handle.spawn_blocking(move || {
            if let Err(err) = webbrowser::open(&url) {
                tracing::warn!(url = %url, error = %err, "failed to open URL in browser");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_ui_phase_defaults_to_idle() {
        assert_eq!(VoiceUiPhase::default(), VoiceUiPhase::Idle);
    }

    #[test]
    fn chat_ui_state_defaults_plan_open_and_empty_attachments() {
        let st = ChatUiState::default();
        assert!(st.plan_expanded);
        assert!(!st.engine_bar_expanded);
        assert!(st.attached_images_by_session.is_empty());
        assert!(st.attachment_errors_by_session.is_empty());
        assert!(!st.new_pane_menu_open);
        assert!(st.scroll.pinned_to_bottom);
        assert!(st.scroll.active_scroll_target.is_none());
    }

    #[test]
    fn chat_ui_state_isolates_attachments_and_errors_per_lane_and_session() {
        let mut st = ChatUiState::default();
        let make_img = |name: &str| AttachedImage {
            id: 0,
            filename: name.into(),
            media_type: "image/png".into(),
            data_base64: "AAAA".into(),
            bytes: 3,
        };

        st.push_attached_image("lane-a", 1, make_img("a.png"))
            .unwrap();
        st.set_attachment_error("lane-a", 1, Some("err-a".into()));

        assert_eq!(st.attached_images_for("lane-a", 1).len(), 1);
        assert_eq!(st.attachment_error_for("lane-a", 1), Some("err-a"));
        assert!(st.attached_images_for("lane-b", 1).is_empty());
        assert!(st.attachment_error_for("lane-b", 1).is_none());
        assert!(st.attached_images_for("lane-a", 2).is_empty());

        // Pushing another image allocates a strictly distinct ID even if input id was 0.
        st.push_attached_image("lane-b", 1, make_img("b.png"))
            .unwrap();
        assert_ne!(
            st.attached_images_for("lane-a", 1)[0].id,
            st.attached_images_for("lane-b", 1)[0].id
        );

        let id_a = st.attached_images_for("lane-a", 1)[0].id;
        st.remove_attached_image_for("lane-a", 1, id_a);
        assert!(st.attached_images_for("lane-a", 1).is_empty());
        assert!(st.attachment_error_for("lane-a", 1).is_none());
        assert_eq!(st.attached_images_for("lane-b", 1).len(), 1);
    }

    #[test]
    fn can_save_codex_queue_edit_enforces_ready_busy_thread_and_editable_guards() {
        let mut chat = ChatState::new();
        chat.codex_queue = Some(CodexQueueView {
            thread_id: "th-1".into(),
            turn_id: Some("turn-1".into()),
            ready: true,
            items: vec![
                super::super::model::CodexQueuedInput {
                    id: "q1".into(),
                    client_id: "c1".into(),
                    text: "edit me".into(),
                    editable: true,
                },
                super::super::model::CodexQueuedInput {
                    id: "q2".into(),
                    client_id: "c2".into(),
                    text: "readonly".into(),
                    editable: false,
                },
            ],
            error: None,
        });

        assert!(can_save_codex_queue_edit(&chat, "th-1", "q1"));
        assert!(!can_save_codex_queue_edit(&chat, "th-1", "q2"));
        assert!(!can_save_codex_queue_edit(&chat, "th-other", "q1"));

        chat.codex_input_request = Some("codex-q-1".into());
        assert!(!can_save_codex_queue_edit(&chat, "th-1", "q1"));
        chat.codex_input_request = None;

        chat.codex_queue.as_mut().unwrap().ready = false;
        assert!(!can_save_codex_queue_edit(&chat, "th-1", "q1"));
    }

    fn make_fp(content_rev: u64, item_count: usize, is_streaming: bool) -> ChatTimelineFingerprint {
        ChatTimelineFingerprint {
            content_rev,
            item_count,
            is_streaming,
            pending_followup_count: 0,
            pending_followup_len: 0,
        }
    }

    #[test]
    fn is_offset_near_bottom_handles_gpui_negative_offset_and_positive_max_offset() {
        // Non-scrollable or sub-pixel max_offset is always considered near bottom,
        // even if a wheel event briefly pushed offset_y > 0 before prepaint clamps it.
        assert!(is_offset_near_bottom(0.0, 0.0, 48.0));
        assert!(is_offset_near_bottom(60.0, 0.0, 48.0));
        assert!(is_offset_near_bottom(0.0, 1.0, 48.0));
        assert!(is_offset_near_bottom(0.0, -5.0, 48.0));

        // Exact bottom: offset_y == -max_offset_y -> distance == 0.
        assert!(is_offset_near_bottom(-2400.0, 2400.0, 48.0));
        // Overscroll past bottom before prepaint clamp.
        assert!(is_offset_near_bottom(-2450.0, 2400.0, 48.0));
        // Exact threshold boundary (48px above bottom).
        assert!(is_offset_near_bottom(-2352.0, 2400.0, 48.0));
        // Just beyond threshold (48.1px above bottom).
        assert!(!is_offset_near_bottom(-2351.9, 2400.0, 48.0));
        // Scrolled to top (2400px above bottom).
        assert!(!is_offset_near_bottom(0.0, 2400.0, 48.0));
        // Overscroll past top before prepaint clamp.
        assert!(!is_offset_near_bottom(80.0, 2400.0, 48.0));
        // Small total overflow within threshold.
        assert!(is_offset_near_bottom(0.0, 20.0, 48.0));

        // Non-finite and negative threshold edge cases never panic.
        assert!(is_offset_near_bottom(f32::NAN, 0.0, 48.0));
        assert!(!is_offset_near_bottom(f32::NAN, 2400.0, 48.0));
        assert!(is_offset_near_bottom(-2400.0, f32::NAN, 48.0));
        assert!(is_offset_near_bottom(-2400.0, f32::INFINITY, 48.0));
        assert!(is_offset_near_bottom(f32::NEG_INFINITY, 2400.0, 48.0));
        assert!(!is_offset_near_bottom(f32::INFINITY, 2400.0, 48.0));
        assert!(is_offset_near_bottom(-2400.0, 2400.0, -10.0));
        assert!(!is_offset_near_bottom(-2399.0, 2400.0, -10.0));
        assert!(is_offset_near_bottom(0.0, 2400.0, f32::INFINITY));
        assert!(!is_offset_near_bottom(0.0, 2400.0, f32::NAN));
        assert!(is_offset_near_bottom(-2400.0, 2400.0, f32::NAN));
        assert!(!is_offset_near_bottom(0.0, 2400.0, f32::NEG_INFINITY));
    }

    #[test]
    fn autoscroll_initial_target_and_lane_or_session_switch_always_pins_and_scrolls() {
        let mut sc = ChatAutoScrollState::default();
        let fp = make_fp(50, 50, false);

        // Initial render for lane-a / session 1 forces scroll to bottom.
        let d1 = sc.sync_frame("lane-a", 1, fp, 1, 0.0, 2400.0);
        assert!(d1.scroll_to_bottom);
        assert!(!d1.show_jump_to_bottom);
        assert!(sc.pinned_to_bottom);
        assert_eq!(sc.active_scroll_target, Some(("lane-a".to_string(), 1)));

        // Prepaint jumped to bottom (-2400), then user scrolls up to -200.
        let d2 = sc.sync_frame("lane-a", 1, fp, 1, -200.0, 2400.0);
        assert!(!d2.scroll_to_bottom);
        assert!(d2.show_jump_to_bottom);
        assert!(!sc.pinned_to_bottom);

        // Switching lane unconditionally re-pins and scrolls to bottom.
        let d3 = sc.sync_frame("lane-b", 1, fp, 1, -200.0, 2400.0);
        assert!(d3.scroll_to_bottom);
        assert!(!d3.show_jump_to_bottom);
        assert!(sc.pinned_to_bottom);
        assert_eq!(sc.active_scroll_target, Some(("lane-b".to_string(), 1)));

        // Scroll up on lane-b / session 1.
        let d4 = sc.sync_frame("lane-b", 1, fp, 1, -300.0, 2400.0);
        assert!(!d4.scroll_to_bottom);
        assert!(d4.show_jump_to_bottom);
        assert!(!sc.pinned_to_bottom);

        // Switching session on the same lane also re-pins and scrolls to bottom.
        let d5 = sc.sync_frame("lane-b", 2, fp, 0, -300.0, 2400.0);
        assert!(d5.scroll_to_bottom);
        assert!(!d5.show_jump_to_bottom);
        assert!(sc.pinned_to_bottom);
        assert_eq!(sc.active_scroll_target, Some(("lane-b".to_string(), 2)));
    }

    #[test]
    fn autoscroll_inactive_target_invalidation_across_tui_no_lane_and_maximized_board() {
        let mut sc = ChatAutoScrollState::default();
        let fp = make_fp(50, 50, false);

        // User is scrolled up on Chat (lane-a, 1).
        let _ = sc.sync_frame("lane-a", 1, fp, 1, -2400.0, 2400.0);
        let d_up = sc.sync_frame("lane-a", 1, fp, 1, -200.0, 2400.0);
        assert!(!sc.pinned_to_bottom);
        assert!(d_up.show_jump_to_bottom);

        // Maximizing & un-maximizing Board on the SAME Chat (lane-a, 1) preserves scroll state.
        sc.sync_inactive_target(Some(("lane-a", 1)));
        let d_same = sc.sync_frame("lane-a", 1, fp, 1, -200.0, 2400.0);
        assert!(!sc.pinned_to_bottom);
        assert!(!d_same.scroll_to_bottom);
        assert!(d_same.show_jump_to_bottom);

        // Switching to a TUI lane/session or no-active-lane clears target so returning re-pins.
        sc.sync_inactive_target(None);
        let d_return_tui = sc.sync_frame("lane-a", 1, fp, 1, -200.0, 2400.0);
        assert!(sc.pinned_to_bottom);
        assert!(d_return_tui.scroll_to_bottom);
        assert!(!d_return_tui.show_jump_to_bottom);

        // Scroll up again, maximize Board, switch to (lane-b, 1) and back to (lane-a, 1) while
        // maximized, then un-maximize -> must re-pin and scroll to bottom!
        let _ = sc.sync_frame("lane-a", 1, fp, 1, -2400.0, 2400.0);
        let _ = sc.sync_frame("lane-a", 1, fp, 1, -200.0, 2400.0);
        assert!(!sc.pinned_to_bottom);
        sc.sync_inactive_target(Some(("lane-b", 1)));
        sc.sync_inactive_target(Some(("lane-a", 1)));
        let d_return_board = sc.sync_frame("lane-a", 1, fp, 1, -200.0, 2400.0);
        assert!(sc.pinned_to_bottom);
        assert!(d_return_board.scroll_to_bottom);
        assert!(!d_return_board.show_jump_to_bottom);
    }

    #[test]
    fn autoscroll_replay_end_and_empty_to_populated_scrolls_to_bottom() {
        let mut sc = ChatAutoScrollState::default();

        // Boot frame renders empty timeline before replay arrives.
        let d0 = sc.sync_frame("lane-a", 1, make_fp(0, 0, false), 0, 0.0, 0.0);
        assert!(d0.scroll_to_bottom);
        assert!(!d0.show_jump_to_bottom);

        // Isolated `0 -> N` item population WITHOUT history_load_seq changing must still scroll.
        let fp10 = make_fp(10, 10, false);
        let d_pop = sc.sync_frame("lane-a", 1, fp10, 0, 0.0, 0.0);
        assert!(d_pop.scroll_to_bottom);
        assert!(!d_pop.show_jump_to_bottom);
        assert!(sc.pinned_to_bottom);

        // Prepaint puts scroll at bottom (-5000, 5000), then user scrolls up.
        let d2 = sc.sync_frame("lane-a", 1, fp10, 0, -1000.0, 5000.0);
        assert!(!d2.scroll_to_bottom);
        assert!(d2.show_jump_to_bottom);
        assert!(!sc.pinned_to_bottom);

        // A subsequent replay_end / codex_history reload re-pins and scrolls to bottom.
        let fp510 = make_fp(510, 510, false);
        let d3 = sc.sync_frame("lane-a", 1, fp510, 1, -1000.0, 5000.0);
        assert!(d3.scroll_to_bottom);
        assert!(!d3.show_jump_to_bottom);
        assert!(sc.pinned_to_bottom);
    }

    #[test]
    fn autoscroll_long_chunk_growth_and_downward_overscroll_do_not_unpin() {
        let mut sc = ChatAutoScrollState::default();
        let fp1 = make_fp(10, 10, true);

        // Initial render + settled at bottom (-1000, 1000).
        let _ = sc.sync_frame("lane-a", 1, fp1, 1, 0.0, 1000.0);
        let settled = sc.sync_frame("lane-a", 1, fp1, 1, -1000.0, 1000.0);
        assert!(!settled.scroll_to_bottom);
        assert!(sc.pinned_to_bottom);

        // Downward trackpad overscroll at bottom before GPUI prepaint clamps (`-1120` vs max `1000`).
        let d_over = sc.sync_frame("lane-a", 1, fp1, 1, -1120.0, 1000.0);
        assert!(sc.pinned_to_bottom);
        assert!(!d_over.show_jump_to_bottom);

        // Next frame: prepaint clamped offset back to `-1000` AND a large code block jumped
        // `max_offset` by +300px (`1000 -> 1300`). Must NOT misclassify rebound as upward scroll!
        let fp2 = make_fp(11, 10, true);
        let d_chunk = sc.sync_frame("lane-a", 1, fp2, 1, -1000.0, 1300.0);
        assert!(sc.pinned_to_bottom);
        assert!(d_chunk.scroll_to_bottom);
        assert!(!d_chunk.show_jump_to_bottom);

        // Prepaint settles at (-1300, 1300).
        let settled2 = sc.sync_frame("lane-a", 1, fp2, 1, -1300.0, 1300.0);
        assert!(sc.pinned_to_bottom);
        assert!(!settled2.scroll_to_bottom);

        // Even if layout height grows (e.g. window resize / deferred layout) without fingerprint
        // change (`max_offset` 1300 -> 1500 while `offset_y` stays -1300), pin stays true.
        let d_grow = sc.sync_frame("lane-a", 1, fp2, 1, -1300.0, 1500.0);
        assert!(sc.pinned_to_bottom);
        assert!(d_grow.scroll_to_bottom);
        assert!(!d_grow.show_jump_to_bottom);

        // Prepaint settles at (-1500, 1500), then content shrinks (`max_offset` 1500 -> 900)
        // and GPUI clamps offset to -900: staying at exact bottom must NOT unpin!
        let _ = sc.sync_frame("lane-a", 1, fp2, 1, -1500.0, 1500.0);
        let d_shrink = sc.sync_frame("lane-a", 1, fp2, 1, -900.0, 900.0);
        assert!(sc.pinned_to_bottom);
        assert!(!d_shrink.show_jump_to_bottom);
    }

    #[test]
    fn autoscroll_non_scrollable_downward_overscroll_then_growth_stays_pinned() {
        let mut sc = ChatAutoScrollState::default();
        let fp1 = make_fp(1, 1, true);
        let _ = sc.sync_frame("lane-a", 1, fp1, 0, 0.0, 0.0);
        // Downward overscroll on a non-scrollable container (`-50` vs max `0`).
        let _ = sc.sync_frame("lane-a", 1, fp1, 0, -50.0, 0.0);
        assert!(sc.pinned_to_bottom);

        // Prepaint clamps offset back to 0.0 and content grows to max_offset=200.0.
        let fp2 = make_fp(2, 2, true);
        let d = sc.sync_frame("lane-a", 1, fp2, 0, 0.0, 200.0);
        assert!(sc.pinned_to_bottom);
        assert!(d.scroll_to_bottom);
        assert!(!d.show_jump_to_bottom);
    }

    #[test]
    fn autoscroll_incremental_scroll_up_during_streaming_is_not_trapped_in_48px_band() {
        let mut sc = ChatAutoScrollState::default();
        let fp1 = make_fp(10, 10, true);
        let _ = sc.sync_frame("lane-a", 1, fp1, 1, -1000.0, 1000.0);
        let _ = sc.sync_frame("lane-a", 1, fp1, 1, -1000.0, 1000.0);
        assert!(sc.pinned_to_bottom);

        // User scrolls up just +15px (still inside 48px band) while streaming.
        let d1 = sc.sync_frame("lane-a", 1, fp1, 1, -985.0, 1000.0);
        assert!(!sc.pinned_to_bottom);
        assert!(!d1.scroll_to_bottom);
        assert!(!d1.show_jump_to_bottom); // Still within 48px, so jump button does not flicker.

        // A streaming chunk arrives on the very next frame -> must NOT yank user back to -1000!
        let fp2 = make_fp(11, 10, true);
        let d2 = sc.sync_frame("lane-a", 1, fp2, 1, -985.0, 1015.0);
        assert!(!sc.pinned_to_bottom);
        assert!(!d2.scroll_to_bottom);

        // User continues scrolling up +30px (now 60px from bottom > 48px) -> jump button shows.
        let d3 = sc.sync_frame("lane-a", 1, fp2, 1, -955.0, 1015.0);
        assert!(!sc.pinned_to_bottom);
        assert!(!d3.scroll_to_bottom);
        assert!(d3.show_jump_to_bottom);
    }

    #[test]
    fn autoscroll_sub_epsilon_scroll_drift_accumulates_to_unpin_and_repin() {
        let mut sc = ChatAutoScrollState::default();
        let fp1 = make_fp(10, 10, true);
        let _ = sc.sync_frame("lane-a", 1, fp1, 1, -1000.0, 1000.0);
        let _ = sc.sync_frame("lane-a", 1, fp1, 1, -1000.0, 1000.0);
        assert!(sc.pinned_to_bottom);

        // Two sub-epsilon (+0.4px) upward steps accumulate to +0.8px > 0.5px -> must unpin.
        let _ = sc.sync_frame("lane-a", 1, fp1, 1, -999.6, 1000.0);
        let d_unpin = sc.sync_frame("lane-a", 1, fp1, 1, -999.2, 1000.0);
        assert!(!sc.pinned_to_bottom);
        assert!(!d_unpin.scroll_to_bottom);

        // Streaming chunk + growth must NOT yank back down once unpinned by accumulated drift.
        let fp2 = make_fp(11, 10, true);
        let d_stream = sc.sync_frame("lane-a", 1, fp2, 1, -999.2, 1060.0);
        assert!(!sc.pinned_to_bottom);
        assert!(!d_stream.scroll_to_bottom);
        assert!(d_stream.show_jump_to_bottom);

        // Scroll back into the 48px band via sub-epsilon (-0.4px) downward steps -> must re-pin.
        let _ = sc.sync_frame("lane-a", 1, fp2, 1, -1030.0, 1060.0);
        assert!(sc.pinned_to_bottom);
        // Unpin again inside the 48px band, then advance downward with -0.4px steps.
        let _ = sc.sync_frame("lane-a", 1, fp2, 1, -1028.0, 1060.0);
        assert!(!sc.pinned_to_bottom);
        let _ = sc.sync_frame("lane-a", 1, fp2, 1, -1028.4, 1060.0);
        assert!(!sc.pinned_to_bottom);
        let _ = sc.sync_frame("lane-a", 1, fp2, 1, -1028.8, 1060.0);
        assert!(sc.pinned_to_bottom);
    }

    #[test]
    fn autoscroll_partial_content_shrink_does_not_repin_paused_user() {
        let mut sc = ChatAutoScrollState::default();
        let fp1 = make_fp(10, 10, true);
        let _ = sc.sync_frame("lane-a", 1, fp1, 1, -1000.0, 1000.0);
        let _ = sc.sync_frame("lane-a", 1, fp1, 1, -1000.0, 1000.0);

        // User explicitly scrolls up 30px (paused inside 48px band).
        let _ = sc.sync_frame("lane-a", 1, fp1, 1, -970.0, 1000.0);
        assert!(!sc.pinned_to_bottom);

        // Partial shrink (e.g. notice dismissed or SubagentDock closed: max 1000 -> 980,
        // distance 10px) must NOT re-pin without downward user scroll.
        let fp2 = make_fp(11, 10, true);
        let d_shrink = sc.sync_frame("lane-a", 1, fp2, 1, -970.0, 980.0);
        assert!(!sc.pinned_to_bottom);
        assert!(!d_shrink.scroll_to_bottom);
    }

    #[test]
    fn autoscroll_simultaneous_scroll_up_and_content_growth_respects_user_scroll_up() {
        let mut sc = ChatAutoScrollState::default();
        let fp1 = make_fp(10, 10, true);
        let _ = sc.sync_frame("lane-a", 1, fp1, 1, -1000.0, 1000.0);
        let _ = sc.sync_frame("lane-a", 1, fp1, 1, -1000.0, 1000.0);

        // In the same frame: user scrolled up (-1000 -> -900) AND content grew (1000 -> 1200).
        let fp2 = make_fp(11, 10, true);
        let d = sc.sync_frame("lane-a", 1, fp2, 1, -900.0, 1200.0);
        assert!(!sc.pinned_to_bottom);
        assert!(!d.scroll_to_bottom);
        assert!(d.show_jump_to_bottom);
    }

    #[test]
    fn autoscroll_user_scroll_up_unpins_and_repins_when_returning_near_bottom() {
        let mut sc = ChatAutoScrollState::default();
        let fp1 = make_fp(10, 10, true);

        let _ = sc.sync_frame("lane-a", 1, fp1, 1, -1000.0, 1000.0);
        let _ = sc.sync_frame("lane-a", 1, fp1, 1, -1000.0, 1000.0);
        assert!(sc.pinned_to_bottom);

        // User scrolls up 200px (`offset_y` moves from -1000 toward 0 -> -800).
        let d_up = sc.sync_frame("lane-a", 1, fp1, 1, -800.0, 1000.0);
        assert!(!sc.pinned_to_bottom);
        assert!(!d_up.scroll_to_bottom);
        assert!(d_up.show_jump_to_bottom);

        // Streaming chunks arrive while user is reading history -> MUST NOT yank back down.
        let fp2 = make_fp(11, 10, true);
        let d_stream = sc.sync_frame("lane-a", 1, fp2, 1, -800.0, 1400.0);
        assert!(!sc.pinned_to_bottom);
        assert!(!d_stream.scroll_to_bottom);
        assert!(d_stream.show_jump_to_bottom);

        // User scrolls back down within 48px of bottom (-1370 vs max 1400 -> distance 30px).
        let d_back = sc.sync_frame("lane-a", 1, fp2, 1, -1370.0, 1400.0);
        assert!(sc.pinned_to_bottom);
        assert!(!d_back.show_jump_to_bottom);

        // Next streaming chunk automatically follows to bottom again.
        let fp3 = make_fp(12, 10, true);
        let d_follow = sc.sync_frame("lane-a", 1, fp3, 1, -1370.0, 1400.0);
        assert!(sc.pinned_to_bottom);
        assert!(d_follow.scroll_to_bottom);
        assert!(!d_follow.show_jump_to_bottom);
    }

    #[test]
    fn autoscroll_scroll_up_right_after_jump_including_back_to_pre_scroll_offset_unpins() {
        let mut sc = ChatAutoScrollState::default();
        let fp = make_fp(5, 5, false);

        // Short scrollable list (max_offset=60): user at top (0.0, 60.0) clicks Jump.
        let _ = sc.sync_frame("lane-a", 1, fp, 1, -60.0, 60.0);
        let _ = sc.sync_frame("lane-a", 1, fp, 1, 0.0, 60.0);
        assert!(!sc.pinned_to_bottom);

        sc.request_scroll_to_bottom();
        let d_jump = sc.sync_frame("lane-a", 1, fp, 1, 0.0, 60.0);
        assert!(d_jump.scroll_to_bottom);
        assert!(!d_jump.show_jump_to_bottom);

        // Prepaint moves to (-60.0, 60.0), then user scrolls right back up +60px to (0.0, 60.0).
        // Must NOT get stuck pinned just because (0.0, 60.0) matches the pre-jump metrics!
        let d_back_to_top = sc.sync_frame("lane-a", 1, fp, 1, 0.0, 60.0);
        assert!(!sc.pinned_to_bottom);
        assert!(!d_back_to_top.scroll_to_bottom);
        assert!(d_back_to_top.show_jump_to_bottom);
    }

    #[test]
    fn autoscroll_scroll_up_right_after_replay_scroll_to_bottom_unpins() {
        let mut sc = ChatAutoScrollState::default();
        let _ = sc.sync_frame("lane-a", 1, make_fp(0, 0, false), 0, 0.0, 0.0);

        // Replay loads 500 items while offset/max_offset are still (0, 0).
        let fp500 = make_fp(500, 500, false);
        let d_replay = sc.sync_frame("lane-a", 1, fp500, 1, 0.0, 0.0);
        assert!(d_replay.scroll_to_bottom);

        // Prepaint teleports to (-5000, 5000), then user immediately scrolls up 120px to -4880.
        let d_up = sc.sync_frame("lane-a", 1, fp500, 1, -4880.0, 5000.0);
        assert!(!sc.pinned_to_bottom);
        assert!(!d_up.scroll_to_bottom);
        assert!(d_up.show_jump_to_bottom);
    }

    #[test]
    fn autoscroll_request_scroll_to_bottom_repins_for_submit_and_jump_button() {
        let mut sc = ChatAutoScrollState::default();
        let fp = make_fp(20, 20, false);

        let _ = sc.sync_frame("lane-a", 1, fp, 1, -2400.0, 2400.0);
        let _ = sc.sync_frame("lane-a", 1, fp, 1, -2400.0, 2400.0);
        let d_up = sc.sync_frame("lane-a", 1, fp, 1, -200.0, 2400.0);
        assert!(!sc.pinned_to_bottom);
        assert!(d_up.show_jump_to_bottom);

        // User submits a message or clicks the "↓ 最新へ" button.
        sc.request_scroll_to_bottom();
        let d_req = sc.sync_frame("lane-a", 1, fp, 1, -200.0, 2400.0);
        assert!(sc.pinned_to_bottom);
        assert!(d_req.scroll_to_bottom);
        assert!(!d_req.show_jump_to_bottom);

        // Prepaint moves to bottom (-2400, 2400).
        let d_after = sc.sync_frame("lane-a", 1, fp, 1, -2400.0, 2400.0);
        assert!(sc.pinned_to_bottom);
        assert!(!d_after.scroll_to_bottom);
        assert!(!d_after.show_jump_to_bottom);
    }

    #[test]
    fn autoscroll_jump_button_hidden_when_timeline_empty() {
        let mut sc = ChatAutoScrollState::default();
        let empty = make_fp(0, 0, false);
        let _ = sc.sync_frame("lane-a", 1, empty, 0, 0.0, 0.0);
        sc.pinned_to_bottom = false;
        let d = sc.sync_frame("lane-a", 1, empty, 0, 0.0, 200.0);
        assert!(!d.show_jump_to_bottom);
    }

    #[test]
    fn followup_flush_only_scrolls_when_active_lane_and_session_match() {
        let active = Some(("lane-a".to_string(), 2));
        assert!(should_scroll_after_followup_flush(
            active.as_ref(),
            "lane-a",
            2
        ));
        assert!(!should_scroll_after_followup_flush(
            active.as_ref(),
            "lane-a",
            1
        ));
        assert!(!should_scroll_after_followup_flush(
            active.as_ref(),
            "lane-b",
            2
        ));
        assert!(!should_scroll_after_followup_flush(None, "lane-a", 2));
    }

    #[test]
    fn timeline_fingerprint_detects_streaming_parallel_tools_subagents_and_codex_interactions() {
        let mut st = ChatState::new();
        let fp0 = ChatTimelineFingerprint::from_state(&st);

        st.fold_event(&serde_json::json!({"kind": "message_chunk", "text": "Hello"}));
        let fp1 = ChatTimelineFingerprint::from_state(&st);
        assert_ne!(fp0, fp1);

        // Two parallel tool calls, then an update on the earlier (non-last) tool call.
        st.fold_event(&serde_json::json!({"kind": "tool_call", "call_id": "t1", "name": "Read"}));
        st.fold_event(&serde_json::json!({"kind": "tool_call", "call_id": "t2", "name": "Agent"}));
        let fp_tools = ChatTimelineFingerprint::from_state(&st);
        st.fold_event(&serde_json::json!({
            "kind": "tool_call_update",
            "call_id": "t1",
            "status": "completed",
            "result": "done"
        }));
        let fp_earlier_tool = ChatTimelineFingerprint::from_state(&st);
        assert_ne!(fp_tools, fp_earlier_tool);

        // Merged subagent_message text appended without growing subagent.len().
        st.fold_event(&serde_json::json!({
            "kind": "subagent_message",
            "parent_tool_use_id": "t2",
            "text": "part 1 "
        }));
        let fp_sub1 = ChatTimelineFingerprint::from_state(&st);
        st.fold_event(&serde_json::json!({
            "kind": "subagent_message",
            "parent_tool_use_id": "t2",
            "text": "part 2"
        }));
        let fp_sub2 = ChatTimelineFingerprint::from_state(&st);
        assert_ne!(fp_sub1, fp_sub2);

        // Codex interaction card arrival.
        st.fold_event(&serde_json::json!({
            "kind": "codex_interactions",
            "requests": []
        }));
        let fp_codex = ChatTimelineFingerprint::from_state(&st);
        assert_ne!(fp_sub2, fp_codex);

        st.enqueue_followup("next".to_string(), Vec::new());
        let fp_followup = ChatTimelineFingerprint::from_state(&st);
        assert_ne!(fp_codex, fp_followup);
    }

    #[test]
    fn paste_keystroke_matches_platform_shortcuts_and_rejects_non_paste() {
        let cmd_v = Keystroke::parse("cmd-v").unwrap();
        let ctrl_v = Keystroke::parse("ctrl-v").unwrap();
        let shift_insert = Keystroke::parse("shift-insert").unwrap();
        let ctrl_shift_v = Keystroke::parse("ctrl-shift-v").unwrap();
        let alt_v = Keystroke::parse("alt-v").unwrap();
        let plain_v = Keystroke::parse("v").unwrap();

        assert!(is_paste_keystroke(&cmd_v, true));
        assert!(!is_paste_keystroke(&ctrl_v, true));
        assert!(!is_paste_keystroke(&alt_v, true));
        assert!(!is_paste_keystroke(&plain_v, true));

        assert!(is_paste_keystroke(&ctrl_v, false));
        assert!(is_paste_keystroke(&shift_insert, false));
        assert!(!is_paste_keystroke(&cmd_v, false));
        assert!(!is_paste_keystroke(&ctrl_shift_v, false));
        assert!(!is_paste_keystroke(&plain_v, false));

        let alt_enter = Keystroke::parse("alt-enter").unwrap();
        let plain_enter = Keystroke::parse("enter").unwrap();
        assert!(is_queue_submit_keystroke(&alt_enter));
        assert!(!is_queue_submit_keystroke(&plain_enter));
    }

    #[test]
    fn extract_clipboard_paste_handles_supported_images_and_errors() {
        for (format, expected_mime, expected_ext) in [
            (ImageFormat::Png, "image/png", "png"),
            (ImageFormat::Jpeg, "image/jpeg", "jpg"),
            (ImageFormat::Webp, "image/webp", "webp"),
            (ImageFormat::Gif, "image/gif", "gif"),
        ] {
            let item = ClipboardItem::new_image(&gpui::Image {
                format,
                bytes: vec![1, 2, 3, 4],
                id: 100,
            });
            let out = extract_clipboard_paste(&item, 1, 0, true);
            assert!(out.has_image_content);
            assert!(out.should_stop_propagation);
            assert!(out.error.is_none());
            assert!(out.text_to_insert.is_none());
            assert_eq!(out.images.len(), 1);
            assert_eq!(out.images[0].media_type, expected_mime);
            assert_eq!(
                out.images[0].filename,
                format!("clipboard-1.{expected_ext}")
            );
            assert_eq!(out.images[0].bytes, 4);
        }

        // Unsupported image format (e.g. TIFF / BMP) surfaces clear error and stops propagation.
        let tiff_item = ClipboardItem::new_image(&gpui::Image {
            format: ImageFormat::Tiff,
            bytes: vec![1, 2, 3],
            id: 200,
        });
        let tiff_out = extract_clipboard_paste(&tiff_item, 1, 0, true);
        assert!(tiff_out.has_image_content);
        assert!(tiff_out.should_stop_propagation);
        assert!(tiff_out.images.is_empty());
        assert!(
            tiff_out
                .error
                .as_deref()
                .is_some_and(|e| e.contains("TIFF"))
        );

        // Over-5MB image returns size limit error.
        let big_item = ClipboardItem::new_image(&gpui::Image {
            format: ImageFormat::Png,
            bytes: vec![0u8; super::super::model::MAX_IMAGE_BYTES + 1],
            id: 300,
        });
        let big_out = extract_clipboard_paste(&big_item, 1, 0, true);
        assert!(big_out.should_stop_propagation);
        assert!(big_out.images.is_empty());
        assert!(big_out.error.as_deref().is_some_and(|e| e.contains("5 MB")));

        // Non-image-capable engine rejects pasted images with guidance and stops propagation.
        let png_item = ClipboardItem::new_image(&gpui::Image {
            format: ImageFormat::Png,
            bytes: vec![0x89, b'P', b'N', b'G'],
            id: 400,
        });
        let no_cap = extract_clipboard_paste(&png_item, 1, 0, false);
        assert!(no_cap.has_image_content);
        assert!(no_cap.should_stop_propagation);
        assert!(no_cap.images.is_empty());
        assert_eq!(
            no_cap.error.as_deref(),
            Some("このエンジンは画像添付に対応していません")
        );

        // Exceeding MAX_ATTACHED_IMAGES rejects cleanly.
        let full_out = extract_clipboard_paste(&png_item, 1, MAX_ATTACHED_IMAGES, true);
        assert!(full_out.should_stop_propagation);
        assert!(full_out.images.is_empty());
        assert!(
            full_out
                .error
                .as_deref()
                .is_some_and(|e| e.contains(&MAX_ATTACHED_IMAGES.to_string()))
        );
    }

    #[test]
    fn extract_clipboard_paste_handles_external_paths_and_suppresses_finder_filename_mirror() {
        let dir = tempfile::tempdir().unwrap();
        let png_path = dir.path().join("screenshot.png");
        std::fs::write(&png_path, b"\x89PNG\r\n\x1a\n").unwrap();

        // Simulate macOS Finder copy: ExternalPaths + String("screenshot.png") mirror.
        let finder_item = ClipboardItem {
            entries: vec![
                ClipboardEntry::ExternalPaths(gpui::ExternalPaths(
                    [png_path.clone()].into_iter().collect(),
                )),
                ClipboardEntry::String(gpui::ClipboardString::new("screenshot.png".to_string())),
            ],
        };
        let out = extract_clipboard_paste(&finder_item, 10, 0, true);
        assert!(out.has_image_content);
        assert!(out.should_stop_propagation);
        assert!(out.error.is_none());
        assert_eq!(out.images.len(), 1);
        assert_eq!(out.images[0].filename, "screenshot.png");
        assert_eq!(out.images[0].media_type, "image/png");
        assert!(
            out.text_to_insert.is_none(),
            "Finder filename mirror must not be duplicated into textarea"
        );

        // Full path string mirror is also suppressed.
        let full_path_mirror = ClipboardItem {
            entries: vec![
                ClipboardEntry::ExternalPaths(gpui::ExternalPaths(
                    [png_path.clone()].into_iter().collect(),
                )),
                ClipboardEntry::String(gpui::ClipboardString::new(png_path.display().to_string())),
            ],
        };
        let out_full = extract_clipboard_paste(&full_path_mirror, 10, 0, true);
        assert!(out_full.should_stop_propagation);
        assert!(out_full.text_to_insert.is_none());

        // Image + explicit user text preserves both image and text insertion.
        let mixed_item = ClipboardItem {
            entries: vec![
                ClipboardEntry::Image(gpui::Image {
                    format: ImageFormat::Png,
                    bytes: b"\x89PNG".to_vec(),
                    id: 500,
                }),
                ClipboardEntry::String(gpui::ClipboardString::new(
                    "この画面を確認して".to_string(),
                )),
            ],
        };
        let mixed = extract_clipboard_paste(&mixed_item, 20, 0, true);
        assert!(mixed.should_stop_propagation);
        assert_eq!(mixed.images.len(), 1);
        assert_eq!(mixed.text_to_insert.as_deref(), Some("この画面を確認して"));

        // Plain text clipboard passes straight through untouched.
        let plain = ClipboardItem::new_string("hello world".to_string());
        let plain_out = extract_clipboard_paste(&plain, 1, 0, true);
        assert!(!plain_out.has_image_content);
        assert!(!plain_out.should_stop_propagation);
        assert!(plain_out.images.is_empty());
        assert!(plain_out.text_to_insert.is_none());

        // Non-image ExternalPaths also passes through untouched.
        let txt_path = dir.path().join("readme.txt");
        std::fs::write(&txt_path, b"hi").unwrap();
        let non_img_paths = ClipboardItem {
            entries: vec![ClipboardEntry::ExternalPaths(gpui::ExternalPaths(
                [txt_path].into_iter().collect(),
            ))],
        };
        let non_img_out = extract_clipboard_paste(&non_img_paths, 1, 0, true);
        assert!(!non_img_out.has_image_content);
        assert!(!non_img_out.should_stop_propagation);
    }
}
