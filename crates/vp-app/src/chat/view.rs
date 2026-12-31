//! Full GPUI Agent Chat View (Wave 2-A):
//! - Engine settings & status bar (ACP dynamic options, Claude/Codex/Vpcode model/effort/permission)
//! - PlanWidget, Notices, ActivityTree grouped Thinking/Tool cards, GFM Markdown + `CreoSelectableText`
//! - Interactive cards: `ask_question` (`PromptCard`), `PermissionCard`, `PlanCard` (`ExitPlanMode`),
//!   `CodexInteractionCard` (approvals, questions, MCP elicitation)
//! - `SubagentDock`, `CodexQueue` bar, and multi-line `CreoTextarea` composer with image attachment & voice.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName,
    CreoIconSize, CreoInput, CreoInspectableExt, CreoListGap, CreoPill, CreoPillSize,
    CreoPillVariant, CreoScrollList, CreoSegmentOption, CreoSegmented, CreoSegmentedSize,
    CreoTextarea, CreoTheme, SurfacePadding, logical_px,
    primitives::textarea::{
        Down as TextareaDown, EnterAction as TextareaEnterAction, Paste as TextareaPaste,
        Up as TextareaUp,
    },
    to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, App, AppContext, ClipboardEntry, ClipboardItem, Context, Entity,
    EntityInputHandler, ExternalPaths, Focusable, ImageFormat, InteractiveElement, IntoElement,
    KeyDownEvent, Keystroke, MouseButton, ObjectFit, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, StyledImage, Window, div, img,
};

use super::attachments::{AttachCaps, chip_icon, join_errors, pending_label, sent_label};
use super::guided_button::{GuidedButton, GuidedVariant};
use super::interaction_cards::{
    ChoiceDisplay, ChoiceIndicator, card_action_bar, card_detail_surface, choice_list_col,
    choice_option_row, effective_selected_count, multi_select_hint, parse_choice_display,
};
use super::markdown::SelectableTextCache;
use super::model::{
    ActivitySegment, ActivitySummary, AttachedImage, ChatItem, ChatState, CodexInteraction,
    CodexQueueView, ComposerDispatch, ComposerMode, MAX_ATTACHED_IMAGES, MAX_TOOL_DISPLAY_CHARS,
    OTHER_LABEL, PendingFollowup, PermissionPrompt, PillId, PillSettleTracker, PromptDecision,
    QuestionSpec, SubmitIntent, build_codex_queue_add_payload, build_codex_queue_refresh_payload,
    build_codex_queue_reorder_payload, build_codex_queue_steer_payload,
    build_codex_queue_update_payload, clamp_display_text, decide_composer_dispatch,
    evaluate_mcp_elicitation, format_bytes, format_one_liner, head_line,
    is_truncated_history_notice, read_attached_image_from_bytes, resolve_answer,
    resolve_composer_mode, segment_timeline, summarize_activity_group_with_max,
    tool_one_liner_with_max,
};
use super::slash::{
    MAX_VISIBLE_SLASH_ITEMS, SlashCommandCandidate, SlashFallbackCache, SlashPaneState,
    apply_completion, filter_slash_commands, move_selection, needs_fallback_scan,
    parse_rename_command, resolve_composer_slash_candidates, slash_query, visible_len,
};
use super::thumb_cache::ThumbCacheStore;
use crate::daemon_wire::LaneSessionEntryWire;
use crate::ui::VpShell;
use crate::ui::buffer::{BufferRenderContext, ContentBuffer, MarkdownBuffer};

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

/// Chat 面の左右インセット（フラット・ストリーム）。タイムラインの各要素・Status Header・Notices・
/// Plan・Dock・Engine Strip・Composer のテキスト開始位置をこの 1 本の縦ラインに揃える。
/// `tokens::SPACING_M` は 16px なので使えず、実値 12px を持つ（`SPACING_S` は 8px）。
pub(super) const CHAT_CONTENT_PAD_X_PX: f32 = 12.0;
/// 左端アクセント線（User 帯・HITL の図・作業の縦ガイド）の太さ。
const CHAT_ACCENT_W_PX: f32 = 2.0;
/// タイムライン上端の余白。外側ガターを撤去したので 0（各要素が自分の縦 padding を持つ）。
const CHAT_TIMELINE_PAD_TOP_PX: f32 = 0.0;
/// タイムライン最下端の余白。Composer 上縁の区切り線との隙間だけ残す。
const CHAT_TIMELINE_PAD_BOTTOM_PX: f32 = 6.0;
/// Composer 添付チップ内の角丸サムネイルの一辺（px）。
const COMPOSER_THUMB_SIZE_PX: f32 = 36.0;
/// タイムライン（`ChatItem::User`）およびフォローアップ待機行のサムネイルタイル一辺（px）。
const TIMELINE_THUMB_SIZE_PX: f32 = 64.0;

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
/// When the clipboard has no image entries and no path the session can attach
/// ([`AttachCaps::claims_path`]), returns
/// `should_stop_propagation: false` so `CreoTextarea`'s standard text paste runs untouched.
#[must_use]
pub(crate) fn extract_clipboard_paste(
    item: &ClipboardItem,
    start_id: u64,
    existing_count: usize,
    caps: &AttachCaps,
) -> ClipboardPasteExtraction {
    let mut raw_images = Vec::new();
    let mut all_external_paths: Vec<PathBuf> = Vec::new();
    let mut has_attachable_path = false;
    let mut explicit_text = String::new();

    for entry in item.entries() {
        match entry {
            ClipboardEntry::Image(img) => raw_images.push(img),
            ClipboardEntry::ExternalPaths(paths) => {
                for p in paths.paths() {
                    all_external_paths.push(p.clone());
                    has_attachable_path |= caps.claims_path(p);
                }
            }
            ClipboardEntry::String(s) => {
                explicit_text.push_str(s.text());
            }
        }
    }

    let has_image_content = !raw_images.is_empty() || has_attachable_path;
    if !has_image_content {
        return ClipboardPasteExtraction {
            has_image_content: false,
            images: Vec::new(),
            error: None,
            text_to_insert: None,
            should_stop_propagation: false,
        };
    }

    if !caps.any() {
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
            error.get_or_insert_with(|| format!("添付は最大 {MAX_ATTACHED_IMAGES} 件までです"));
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

    // 1 つでも添付できるなら全部を読み、受け付けないファイルの理由を出す（黙って落とさない）。
    for path in &all_external_paths {
        if remaining == 0 {
            error.get_or_insert_with(|| format!("添付は最大 {MAX_ATTACHED_IMAGES} 件までです"));
            break;
        }
        match caps.read(next_id, path) {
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

/// Per-frame scroll action computed by [`ChatAutoScrollState::sync_frame`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChatScrollDecision {
    pub scroll_to_bottom: bool,
    /// Put the handle back to this offset (a history replay just finished rebuilding the items).
    pub restore_offset_y: Option<f32>,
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
    was_inactive: bool,
    replaying: bool,
    held_offset_y: Option<f32>,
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
            was_inactive: false,
            replaying: false,
            held_offset_y: None,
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

    /// Note that this pane was not rendered this frame. Its pin state and reading position are kept;
    /// the next [`Self::sync_frame`] only learns that the metrics it sees are from before the gap.
    pub fn mark_inactive(&mut self) {
        self.was_inactive = true;
    }

    /// Tell the next [`Self::sync_frame`] whether a history replay is in progress. A replay clears the
    /// items and re-adds them event by event, so frames drawn meanwhile have a short timeline on which
    /// GPUI clamps the offset; the reading position is held until the replay ends.
    pub fn set_replaying(&mut self, replaying: bool) {
        self.replaying = replaying;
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
        let returned = std::mem::take(&mut self.was_inactive);

        let fingerprint_changed = self.last_fingerprint.is_none_or(|prev| prev != fingerprint);

        let mut should_scroll = false;
        let mut restore_offset_y = None;

        if target_changed || forced {
            self.held_offset_y = None;
        } else if self.replaying && !self.pinned_to_bottom {
            // The first replaying frame still sees the offset from before the items were cleared.
            self.held_offset_y.get_or_insert(clamped_offset_y);
        } else {
            restore_offset_y = self.held_offset_y.take();
        }
        let holding = self.held_offset_y.is_some() || restore_offset_y.is_some();

        if holding {
            // Metrics describe a partially rebuilt timeline: neither a user scroll nor "at bottom".
        } else if target_changed || populated_from_empty || forced {
            self.pinned_to_bottom = true;
            should_scroll = true;
        } else if self.pinned_to_bottom && (history_loaded || returned) {
            should_scroll = true;
        } else if !returned {
            // On the return frame the handle still holds metrics from before the pane was hidden,
            // so they are only re-anchored below, never read as a user scroll.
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
        if target_changed || history_loaded || returned || holding || should_scroll {
            self.last_offset_y = Some(restore_offset_y.unwrap_or(clamped_offset_y));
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

        // `near_bottom` is not trustworthy on frames whose metrics predate the content being drawn.
        let show_jump_to_bottom = !self.pinned_to_bottom
            && (!near_bottom || returned || holding)
            && !should_scroll
            && (fingerprint.item_count > 0 || holding);

        ChatScrollDecision {
            scroll_to_bottom: should_scroll,
            restore_offset_y,
            show_jump_to_bottom,
        }
    }
}

/// Chat ペインを識別する `(lane address key, session key)`。
pub(crate) type ChatPaneKey = (String, u32);

/// このフレームで描く Chat ペインを伝える。描かないペインはスクロールに印を付け、ファイルを戻す確認を取り下げる。
/// chat を描かない画面でも、空の一覧で呼ぶ。
pub(crate) fn sync_rendered_chats(
    scrolls: &mut ChatPaneScrolls,
    chats: &mut HashMap<String, HashMap<u32, ChatState>>,
    rendered: &[ChatPaneKey],
) {
    scrolls.sync_inactive(rendered);
    super::claude_rewind::withdraw_hidden(chats, rendered);
}

/// Chat ペインごとの自動スクロール状態。並列表示で 2 つの Chat を同時に描いても、
/// 片方のスクロール位置・最下部追従がもう片方に漏れないよう `(lane, session)` で分ける。
#[derive(Debug, Default)]
pub struct ChatPaneScrolls {
    states: HashMap<ChatPaneKey, ChatAutoScrollState>,
}

impl ChatPaneScrolls {
    pub fn state_mut(&mut self, lane: &str, session_key: u32) -> &mut ChatAutoScrollState {
        self.states
            .entry((lane.to_string(), session_key))
            .or_default()
    }

    #[must_use]
    pub fn get(&self, lane: &str, session_key: u32) -> Option<&ChatAutoScrollState> {
        self.states.get(&(lane.to_string(), session_key))
    }

    /// そのペインだけ、次のフレームで最下部へ戻す。
    pub fn request_scroll_to_bottom(&mut self, lane: &str, session_key: u32) {
        self.state_mut(lane, session_key).request_scroll_to_bottom();
    }

    /// このフレームで描かない Chat ペインに印を付ける。読んでいた位置と最下部追従は保ち、
    /// 追従中だったペインだけが次に表示されたとき最下部へ進む。
    fn sync_inactive(&mut self, rendered: &[ChatPaneKey]) {
        for (key, state) in &mut self.states {
            if !rendered.contains(key) {
                state.mark_inactive();
            }
        }
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.states.is_empty()
    }

    /// `lane` の消えた session の状態を捨てる。
    pub fn retain_sessions(&mut self, lane: &str, live_keys: &[u32]) {
        self.states
            .retain(|(l, s), _| l != lane || live_keys.contains(s));
    }
}

/// UI-only transient state owned by `VpShell` for the Agent Chat view.
pub struct ChatUiState {
    pub text_cache: SelectableTextCache,
    pub scrolls: ChatPaneScrolls,
    pub copied_code_key: Option<String>,
    /// 展開状態は `(lane, session, item id)`。item id は session ごとに 1 から振られるので、
    /// id だけで持つと並列表示の別ペインに展開状態が漏れる。
    pub expanded_thinking: HashSet<(String, u32, u64)>,
    pub expanded_tools: HashSet<(String, u32, u64)>,
    pub expanded_activity_groups: HashSet<(String, u32, u64)>,
    /// Plan を畳んでいる Chat ペイン（既定は開いている）。ペインごとに持ち、並列表示で連動させない。
    pub plan_collapsed: HashSet<ChatPaneKey>,
    /// Engine Control Strip で選択肢を開いているチップ（`(lane, session, chip_id)`）。
    pub engine_strip_open: Option<(String, u32, String)>,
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
    /// 分岐先の選択を開いている所（lane・session・起点の応答。応答が無ければヘッダの Fork）。
    pub fork_menu: Option<(String, u32, Option<String>)>,
    pub pending_codex_full_access: Option<(String, u32, String)>,
    /// Slash Commands 補完の選択行と Esc 閉鎖（ペインごと。並列表示で連動させない）。
    pub slash_panes: HashMap<ChatPaneKey, SlashPaneState>,
    /// Claude の CLI が報告した command 一覧（ペインごと）。
    pub engine_commands: HashMap<ChatPaneKey, Vec<SlashCommandCandidate>>,
    pub at_mentions: HashMap<ChatPaneKey, super::at_mention::AtMentionState>,
    pub mcp_panes: HashMap<ChatPaneKey, super::mcp_panel::McpPaneState>,
    pub shell_docks: HashMap<ChatPaneKey, super::claude_tasks::ShellDockState>,
    pub agy_quota_refusals: HashMap<ChatPaneKey, Vec<super::agy_quota::QuotaRefusal>>,
    /// live の候補が無い engine 向けの Skills スキャン結果（ペインごと）。
    pub slash_fallback: HashMap<ChatPaneKey, SlashFallbackCache>,
    /// 入力欄に直近で掛けた最大行数（ペインごと）。window の高さが変わった時だけ掛け直す。
    /// 入力欄 entity が作り直されたら掛け直すため、entity id も一緒に持つ。
    pub composer_max_rows: HashMap<ChatPaneKey, (gpui::EntityId, usize)>,
    /// Chat ピルの Figure → Ground の Settle（稼働中として見たピルだけを覚える）。
    pub pill_settle: PillSettleTracker,
    /// `vp-app` 再起動・`app:swap` 後の Replay でも添付画像サムネイルを復元する軽量キャッシュ。
    pub thumb_cache: ThumbCacheStore,
    /// ライトボックスで拡大中のローカル画像（開いている間だけ原寸を持ち、閉じたら解放する）。
    pub media_lightbox: Option<super::media_view::MediaLightboxState>,
    /// ライトボックスの非同期読み込み世代（連打・閉じ後の stale 完了を無視）。
    pub media_lightbox_gen: u64,
    /// ライトボックスが Esc を受けるためのフォーカス（開いている間だけ持つ）。
    pub media_lightbox_focus: Option<gpui::FocusHandle>,
    /// 本文ごとのメディア棚（本文が変わった時だけ取り直す）。
    pub media_shelf_cache: super::media_view::MediaShelfCache,
    /// メディア棚カードの縮小サムネイルキャッシュ（有界・UI スレッド外生成）。
    pub media_thumb_cache: super::media_view::MediaThumbCache,
    /// 添付画像タイルの拡大段（key = タイルの element id。無ければ Tile）。
    pub thumb_zoom: HashMap<String, super::media_view::ThumbZoom>,
    /// 送信した添付画像の元画像（タイルを拡大した時に使う。新しい順に件数・総容量上限付き）。
    pub original_images: super::media_view::OriginalImageStore,
    /// agy の Artifact の `metadata.json` と、Board へ投影中の印。
    pub(crate) agy_artifacts: super::agy_artifacts::ArtifactUiState,
}

impl Default for ChatUiState {
    fn default() -> Self {
        Self {
            text_cache: SelectableTextCache::default(),
            scrolls: ChatPaneScrolls::default(),
            copied_code_key: None,
            expanded_thinking: HashSet::new(),
            expanded_tools: HashSet::new(),
            expanded_activity_groups: HashSet::new(),
            plan_collapsed: HashSet::new(),
            engine_strip_open: None,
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
            fork_menu: None,
            pending_codex_full_access: None,
            slash_panes: HashMap::new(),
            engine_commands: HashMap::new(),
            at_mentions: HashMap::new(),
            mcp_panes: HashMap::new(),
            shell_docks: HashMap::new(),
            agy_quota_refusals: HashMap::new(),
            slash_fallback: HashMap::new(),
            composer_max_rows: HashMap::new(),
            pill_settle: PillSettleTracker::default(),
            thumb_cache: ThumbCacheStore::default_state_dir(),
            media_lightbox: None,
            media_lightbox_gen: 0,
            media_lightbox_focus: None,
            media_shelf_cache: HashMap::new(),
            media_thumb_cache: super::media_view::MediaThumbCache::default(),
            thumb_zoom: HashMap::new(),
            original_images: super::media_view::OriginalImageStore::default(),
            agy_artifacts: super::agy_artifacts::ArtifactUiState::default(),
        }
    }
}

impl ChatUiState {
    /// ウィンドウ終了時に Chat 側の画像アセットを GPUI の `App::loading_assets` から解放する。
    pub(crate) fn clear_media_assets(&mut self, cx: &mut gpui::App) {
        if let Some(mut lb) = self.media_lightbox.take()
            && let Some(img) = lb.take_image()
        {
            img.remove_asset(cx);
        }
        self.media_lightbox_focus = None;
        for img in self.media_thumb_cache.clear() {
            img.remove_asset(cx);
        }
        for img in self.original_images.clear() {
            img.remove_asset(cx);
        }
    }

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
                shell.set_codex_draft(&req, &fid, val, cx);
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

    /// Composer に添付を足す唯一の口。件数と合計の上限に収まるものだけを足し、足せなかったものがあれば
    /// その理由を返す（1 件が収まらなくても、後ろの収まるものは足す）。
    pub fn add_attachments(
        &mut self,
        lane: &str,
        session_key: u32,
        caps: &AttachCaps,
        attachments: impl IntoIterator<Item = AttachedImage>,
    ) -> Option<String> {
        let mut first_error = None;
        let mut refused = 0;
        for attached in attachments {
            if let Err(err) = self.push_attached_image(lane, session_key, caps, attached) {
                first_error.get_or_insert(err);
                refused += 1;
            }
        }
        first_error.map(|err| match refused {
            1 => err,
            n => format!("{err}（ほか {} 件も添付していません）", n - 1),
        })
    }

    /// 失敗した発話を Composer へ戻してよいか。戻す側と今の Composer の両方に添付がある時は、上限で入りきらない
    /// 分の行き場が無くなるので断り、案内を出す（失敗した発話は残るので、添付を外してから戻せる）。
    pub(super) fn may_restore(&mut self, lane: &str, session_key: u32, restoring: usize) -> bool {
        let ok = restoring == 0 || self.attached_images_for(lane, session_key).is_empty();
        if !ok {
            self.set_attachment_error(
                lane,
                session_key,
                Some("入力欄の添付を外すと、送れなかった発話を戻せます".to_string()),
            );
        }
        ok
    }

    fn push_attached_image(
        &mut self,
        lane: &str,
        session_key: u32,
        caps: &AttachCaps,
        mut img: AttachedImage,
    ) -> Result<(), String> {
        caps.check_total(self.attached_images_for(lane, session_key), &img)?;
        let key = (lane.to_string(), session_key);
        let current_len = self
            .attached_images_by_session
            .get(&key)
            .map_or(0, Vec::len);
        if current_len >= MAX_ATTACHED_IMAGES {
            return Err(format!("添付は最大 {MAX_ATTACHED_IMAGES} 件までです"));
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

    #[cfg(test)]
    fn scroll_states_are_empty_for_test(&self) -> bool {
        self.scrolls.is_empty()
    }

    /// `lane` の消えた session の添付・エラー・展開状態・Codex 編集欄を捨てる。
    pub fn retain_sessions(&mut self, lane: &str, live_keys: &[u32]) {
        let keep = |l: &str, s: u32| l != lane || live_keys.contains(&s);
        self.attached_images_by_session
            .retain(|(l, s), _| keep(l, *s));
        self.attachment_errors_by_session
            .retain(|(l, s), _| keep(l, *s));
        self.pending_codex_edit_close
            .retain(|(l, s), _| keep(l, *s));
        self.codex_queue_edit_inputs
            .retain(|(l, s, _), _| keep(l, *s));
        self.expanded_thinking.retain(|(l, s, _)| keep(l, *s));
        self.expanded_tools.retain(|(l, s, _)| keep(l, *s));
        self.expanded_activity_groups
            .retain(|(l, s, _)| keep(l, *s));
        self.plan_collapsed.retain(|(l, s)| keep(l, *s));
        self.fork_menu.take_if(|(l, s, _)| !keep(l, *s));
        self.slash_panes.retain(|(l, s), _| keep(l, *s));
        self.engine_commands.retain(|(l, s), _| keep(l, *s));
        self.at_mentions.retain(|(l, s), _| keep(l, *s));
        self.mcp_panes.retain(|(l, s), _| keep(l, *s));
        self.shell_docks.retain(|(l, s), _| keep(l, *s));
        self.agy_quota_refusals.retain(|(l, s), _| keep(l, *s));
        self.slash_fallback.retain(|(l, s), _| keep(l, *s));
        self.composer_max_rows.retain(|(l, s), _| keep(l, *s));
    }

    /// そのペインの Slash 補完状態（無ければ初期値）。
    #[must_use]
    pub fn slash_pane(&self, lane: &str, session_key: u32) -> SlashPaneState {
        self.slash_panes
            .get(&(lane.to_string(), session_key))
            .cloned()
            .unwrap_or_default()
    }

    fn update_slash_pane(
        &mut self,
        lane: &str,
        session_key: u32,
        f: impl FnOnce(&mut SlashPaneState),
    ) {
        let key = (lane.to_string(), session_key);
        let mut st = self.slash_panes.remove(&key).unwrap_or_default();
        f(&mut st);
        if !st.is_default() {
            self.slash_panes.insert(key, st);
        }
    }

    /// 入力の絞り込み語が変わった（選択を先頭へ、違う語なら Esc 閉鎖を解く）。
    pub fn slash_query_changed(&mut self, lane: &str, session_key: u32, query: Option<&str>) {
        self.update_slash_pane(lane, session_key, |st| st.on_query_changed(query));
    }

    /// Esc: 入力は変えず、この語の間だけポップアップを閉じる。
    pub fn slash_dismiss(&mut self, lane: &str, session_key: u32, query: &str) {
        self.update_slash_pane(lane, session_key, |st| {
            st.dismissed_query = Some(query.to_string());
        });
    }

    /// 選択行を `from`（画面上の選択行）から `dir` だけ動かす（端で巻く。`len` は画面に出ている件数）。
    pub fn slash_move(
        &mut self,
        lane: &str,
        session_key: u32,
        from: usize,
        dir: isize,
        len: usize,
    ) {
        self.update_slash_pane(lane, session_key, |st| {
            st.selected = move_selection(from, dir, len);
        });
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

/// Codex の対話要求 `request_id` を持っている `(lane, session)`（無ければ `None`）。
#[must_use]
fn codex_request_owner(
    chat_models: &HashMap<String, HashMap<u32, ChatState>>,
    request_id: &str,
) -> Option<(String, u32)> {
    chat_models.iter().find_map(|(lane, sessions)| {
        sessions.iter().find_map(|(session, st)| {
            st.codex_interactions
                .requests
                .iter()
                .any(|r| r.request_id == request_id)
                .then(|| (lane.clone(), *session))
        })
    })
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
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_chat_view(
    shell: &mut VpShell,
    lane: &str,
    session_key: u32,
    session_entry: Option<&LaneSessionEntryWire>,
    lane_awaiting: bool,
    cwd: &str,
    window: &mut Window,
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
    let attach_caps = AttachCaps::of(session_entry);

    let timeline_fp = ChatTimelineFingerprint::from_state(&chat);
    let chat_scroll = shell.chat_scroll_for(lane, session_key);
    let scroll_state = shell.chat_ui.scrolls.state_mut(lane, session_key);
    scroll_state.set_replaying(chat.replaying);
    let scroll_decision = scroll_state.sync_frame(
        lane,
        session_key,
        timeline_fp,
        chat.history_load_seq,
        f32::from(chat_scroll.offset().y),
        f32::from(chat_scroll.max_offset().y),
    );
    if let Some(y) = scroll_decision.restore_offset_y {
        chat_scroll.set_offset(gpui::point(chat_scroll.offset().x, gpui::px(y)));
    }
    if scroll_decision.scroll_to_bottom {
        chat_scroll.scroll_to_bottom();
    }
    let chat_input = shell.chat_input_for(lane, session_key, cx);
    sync_composer_max_rows(shell, lane, session_key, &chat_input, window, cx);
    shell.sync_at_mention(lane, session_key, &chat_input, window, cx);

    // ピルの Settle: このペインの描画回を進める（見えていなかったピルの稼働中の記録はここで捨てる）
    let settle_now = crate::ui::ambient_path::ambient_elapsed_secs();
    shell
        .chat_ui
        .pill_settle
        .begin_pane(lane, session_key, settle_now);

    // 1. 軽量 Status Header（英語共通活動語彙 + `$cost` + now line ｜ Lead の印）
    let status_header = render_status_header(
        shell,
        lane,
        session_key,
        session_entry,
        lane_awaiting,
        &chat,
        is_attached,
        cwd,
        cx,
    );

    // 2. Notices Banner
    let notices_el = render_notices(shell, lane, session_key, &chat, cx);

    // 3. PlanWidget
    let plan_el = super::plan_checklist::render_plan_widget(shell, lane, session_key, &chat, cx);

    // 4. Conversation Timeline (`CreoScrollList`)
    let timeline_elements = render_timeline_items(shell, lane, session_key, &chat, cx);
    // Settle の途中のピルがある間だけ次のコマを要求する（終われば 0 RAF で静止）
    if shell.chat_ui.pill_settle.has_live_settle(settle_now) {
        window.request_animation_frame();
    }
    // 余白は上下で非対称（下だけ詰める）にするため、スクロールリスト自体の padding は None にして
    // 内側ラッパー div に持たせる。空のときは empty_text を効かせるためラッパーで包まない。
    let timeline_children: Vec<AnyElement> = if timeline_elements.is_empty() {
        Vec::new()
    } else {
        vec![
            timeline_inner()
                .children(timeline_elements)
                .into_any_element(),
        ]
    };
    let chat_list = CreoScrollList::new("ws-chat-scroll")
        .gap(CreoListGap::S)
        .padding(SurfacePadding::None)
        .aria_label("Agent Conversation Timeline")
        .track_scroll(&chat_scroll)
        .empty_text("会話イベント待機中 — 下の入力欄からメッセージを送信できます（Enter 送信 / Shift+Enter 改行）")
        .children(timeline_children);

    // 4.5. Jump-to-bottom bar when user scrolled up to read history
    let jump_to_bottom_bar = scroll_decision
        .show_jump_to_bottom
        .then(|| render_jump_to_bottom_bar(shell, lane, session_key, &chat, cx));

    // 5. Subagent 連動チップ（Rsidebar の Subagents タブを見ていない時だけ）
    let subagent_dock = render_subagent_dock(shell, &chat, cx);
    let shell_dock = super::claude_tasks::render_shell_dock(shell, lane, session_key, &chat, cx);

    // 6. Codex Interactions (unmatched requests) & CodexQueue
    shell
        .chat_ui
        .prune_stale_codex_queue_edits(lane, session_key, &chat);
    let codex_dock = render_codex_dock(shell, lane, session_key, &chat, cx);

    // 6.5. Generic Pending Follow-up Queue Dock (shown immediately above the Composer)
    let pending_followup_dock = render_pending_followup_dock(shell, lane, session_key, &chat, cx);

    // 6.8. Composer 直上の Engine Control Strip（Context スピードメーター + engine 設定チップ）。
    // Codex の permission 候補は自動では取りに行かない。要求は composer と同じ送信中の枠
    // （`codex_input_request`）を使い、返答まで composer を止めるので、ユーザーが
    // 「読み込む」チップを押したときだけ取りに行く。
    let engine_strip = super::engine_strip::render_engine_strip(
        shell,
        lane,
        session_key,
        session_entry,
        &chat,
        cx,
    );

    // 7. Composer — Pattern B の 2 段デッキ（上段 `CreoTextarea` / 下段 Image・Voice・Send/Steer/Queue/Stop）
    let composer = render_composer(
        shell,
        &chat_input,
        lane,
        session_key,
        session_entry,
        &chat,
        &attach_caps,
        window,
        cx,
    );

    let mut root = div()
        .flex_1()
        .min_h_0()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .child(status_header);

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
    if let Some(sh) = shell_dock {
        root = root.child(sh);
    }
    if let Some(cd) = codex_dock {
        root = root.child(cd);
    }
    // 先に Claude へ渡るものを上に置く。
    if let Some(queue) =
        super::claude_queue::render_claude_queue(shell, lane, session_key, &chat, cx)
    {
        root = root.child(queue);
    }
    if let Some(pf) = pending_followup_dock {
        root = root.child(pf);
    }
    if let Some(advice) =
        super::agy_quota::render_agy_advice(shell, lane, session_key, session_entry, &chat, cx)
    {
        root = root.child(advice);
    }
    if let Some(suggestion) =
        super::prompt_suggestion::render_prompt_suggestion(shell, lane, session_key, &chat, cx)
    {
        root = root.child(suggestion);
    }
    if let Some(rewind) =
        super::claude_rewind::render_claude_rewind(shell, lane, session_key, &chat, cwd, cx)
    {
        root = root.child(rewind);
    }
    // Composer 固定エリア: 上縁の極細帯（稼働中・応答待ちだけシングルスイープ。応答待ちは引力で
    // 加速）+ Engine Strip + 入力欄を、落ち着いた面の 1 ブロックとして静かに区切る
    let sweep_band = super::engine_strip::render_composer_sweep_band(shell, lane, &chat, cx);
    let pane_theme = cx.creo_theme_for_window(window);
    let composer_area = div()
        .w_full()
        .flex_shrink_0()
        .bg(to_rgba(pane_theme.surface_bg_subtle))
        .flex()
        .flex_col()
        .child(sweep_band)
        .child(engine_strip)
        .child(composer);
    root.child(composer_area)
        .controls(
            "vp-chat",
            "Main Chat Status",
            &crate::ui::editor_host::vp_chat_controls(),
            window,
            cx,
        )
        .into_any_element()
}

fn render_jump_to_bottom_bar(
    shell: &VpShell,
    lane: &str,
    session_key: u32,
    chat: &ChatState,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = shell.creo_theme(cx);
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
        .px(logical_px(CHAT_CONTENT_PAD_X_PX))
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
                .on_click({
                    let lane = lane.to_string();
                    cx.listener(move |shell, _ev, _win, cx| {
                        shell.scroll_chat_to_bottom(&lane, session_key, cx);
                    })
                }),
        )
        .into_any_element()
}

// ── Chat ピル: [2 色ソリッドのアイコン + テキスト] と Figure → Ground の一段 Settle ────────────

/// ピルの落ち着き先（Ground）の色調。稼働中（Figure）は種別を問わずブランド色。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PillTone {
    Neutral,
    Warning,
    Error,
}

/// Figure（`u = 0`）の第 2 色の影のずらし（px）。前面のアイコンを浮かせて見せる。
const PILL_FIGURE_SHADOW_PX: (f32, f32) = (1.8, 2.0);
/// Ground（`u = 1`）の影のずらし（px）。控えめに残す。
const PILL_GROUND_SHADOW_PX: (f32, f32) = (0.4, 0.4);
/// ピル先頭のアイコンの一辺（px）。
const PILL_ICON_PX: f32 = 10.0;

/// ピル 1 つの塗り（calculation の結果）。どれも不透明（ぼかし・透明に逃げない）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SettlePillPaint {
    pub(crate) bg: gpui::Rgba,
    pub(crate) fg: gpui::Rgba,
    pub(crate) shadow: gpui::Rgba,
    pub(crate) offset: (f32, f32),
}

fn mix_rgba(a: gpui::Rgba, b: gpui::Rgba, t: f32) -> gpui::Rgba {
    gpui::Rgba {
        r: a.r + (b.r - a.r) * t,
        g: a.g + (b.g - a.g) * t,
        b: a.b + (b.b - a.b) * t,
        a: a.a + (b.a - a.a) * t,
    }
}

/// Settle の線形の進み `t` を `vp-rhythm` の Settle 重力（`gravity = -1`、粘性減速）で曲げる。
#[must_use]
pub(crate) fn settle_u(t: f32) -> f32 {
    crate::ui::ambient_path::gravity_progress(t, -1.0)
}

/// `u`（`0` = Figure、`1` = Ground）でのピルの塗り（calculation）。色はすべてテーマのトークンから
/// 導くので Light / Dark の両方で成り立つ。Error / Warning の Ground はその色調を保つ。
#[must_use]
pub(crate) fn settle_pill_paint(theme: &CreoTheme, tone: PillTone, u: f32) -> SettlePillPaint {
    let u = if u.is_finite() {
        u.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let figure_bg = theme.brand_primary_subtle;
    let figure = (
        to_rgba(figure_bg),
        creo_ui_gpui::readable_brand_text(theme, figure_bg),
        to_rgba(theme.brand_primary),
    );
    let ground = match tone {
        PillTone::Neutral => (
            to_rgba(theme.surface_bg_emphasis),
            to_rgba(theme.text_secondary),
            to_rgba(theme.text_tertiary),
        ),
        PillTone::Warning => (
            to_rgba(theme.semantic_warning_subtle),
            to_rgba(theme.semantic_warning_text),
            to_rgba(theme.semantic_warning),
        ),
        PillTone::Error => (
            to_rgba(theme.semantic_error_subtle),
            to_rgba(theme.semantic_error_text),
            to_rgba(theme.semantic_error),
        ),
    };
    // `u = 0 / 1` は端点そのもの。`a + (b - a) * 1` は f32 で `0.4` が `0.39999998` になる。
    if u == 0.0 {
        return SettlePillPaint {
            bg: figure.0,
            fg: figure.1,
            shadow: figure.2,
            offset: PILL_FIGURE_SHADOW_PX,
        };
    }
    if u == 1.0 {
        return SettlePillPaint {
            bg: ground.0,
            fg: ground.1,
            shadow: ground.2,
            offset: PILL_GROUND_SHADOW_PX,
        };
    }
    let lerp = |a: f32, b: f32| a + (b - a) * u;
    SettlePillPaint {
        bg: mix_rgba(figure.0, ground.0, u),
        fg: mix_rgba(figure.1, ground.1, u),
        shadow: mix_rgba(figure.2, ground.2, u),
        offset: (
            lerp(PILL_FIGURE_SHADOW_PX.0, PILL_GROUND_SHADOW_PX.0),
            lerp(PILL_FIGURE_SHADOW_PX.1, PILL_GROUND_SHADOW_PX.1),
        ),
    }
}

/// `[2 色ソリッドのアイコン + テキスト]` のピル。前面のアイコン（`0, 0`）の右下背面に、第 2 色の
/// ハードオフセット影のアイコンを重ねる。アイコンの箱は Figure の影の分まで確保し、Settle 中も幅が揺れない。
pub(crate) fn render_settle_pill(
    label: impl Into<SharedString>,
    icon: CreoIconName,
    tone: PillTone,
    u: f32,
    theme: &CreoTheme,
) -> AnyElement {
    let paint = settle_pill_paint(theme, tone, u);
    let (dx, dy) = paint.offset;
    let glyph_size = CreoIconSize::Custom(logical_px(PILL_ICON_PX));
    let glyph = div()
        .relative()
        .flex_shrink_0()
        .w(logical_px(PILL_ICON_PX + PILL_FIGURE_SHADOW_PX.0))
        .h(logical_px(PILL_ICON_PX + PILL_FIGURE_SHADOW_PX.1))
        .child(
            div()
                .absolute()
                .left(logical_px(dx))
                .top(logical_px(dy))
                .child(
                    CreoIcon::new(icon)
                        .size(glyph_size)
                        .color(gpui::Hsla::from(paint.shadow)),
                ),
        )
        .child(
            div().absolute().left_0().top_0().child(
                CreoIcon::new(icon)
                    .size(glyph_size)
                    .color(gpui::Hsla::from(paint.fg)),
            ),
        );
    div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(logical_px(4.0))
        .px(logical_px(tokens::SPACING_S))
        .py(logical_px(2.0))
        .rounded_full()
        .bg(paint.bg)
        .text_size(logical_px(11.0))
        .text_color(paint.fg)
        .whitespace_nowrap()
        .child(glyph)
        .child(label.into())
        .into_any_element()
}

/// Activity グループのピルの文言と色調（calculation）。完了の印（`✓`）は付けない。
#[must_use]
pub(crate) fn activity_group_pill(summary: &ActivitySummary) -> (String, PillTone) {
    if summary.running {
        (
            format!("{}/{} 実行中", summary.done_tools, summary.total_tools),
            PillTone::Neutral,
        )
    } else if summary.error_tools > 0 {
        // 色は最終ツールの状態で決め、途中エラーの存在は件数で伝える。
        let tone = if summary.last_tool_error {
            PillTone::Error
        } else {
            PillTone::Neutral
        };
        (
            format!(
                "{} tools · {} err",
                summary.total_tools, summary.error_tools
            ),
            tone,
        )
    } else {
        (format!("{} tools", summary.total_tools), PillTone::Neutral)
    }
}

/// Tool 行のバッジの文言・色調・稼働中か（calculation）。完了は `✓` でなく `done`。
#[must_use]
pub(crate) const fn tool_badge_pill(
    done: bool,
    error: bool,
    interrupted: bool,
) -> (&'static str, PillTone, bool) {
    if interrupted {
        ("中断", PillTone::Warning, false)
    } else if !done {
        ("実行中", PillTone::Neutral, true)
    } else if error {
        ("error", PillTone::Error, false)
    } else {
        ("done", PillTone::Neutral, false)
    }
}

/// いまの時刻と reduced motion で 1 つのピルを観測し、描く `u` を返す（Settle の状態を進める）。
pub(super) fn observe_pill(
    shell: &mut VpShell,
    lane: &str,
    session_key: u32,
    pill: PillId,
    active: bool,
    cx: &Context<VpShell>,
) -> f32 {
    let now = crate::ui::ambient_path::ambient_elapsed_secs();
    let reduced_motion = cx.creo_reduced_motion();
    let t = shell.chat_ui.pill_settle.observe(
        (lane.to_string(), session_key, pill),
        active,
        now,
        reduced_motion,
    );
    settle_u(t)
}

/// Status 行先頭の活動ピルを観測し、Settle の `u` を返す（Chat / Console 共通）。
pub(crate) fn observe_status_pill(
    shell: &mut VpShell,
    lane: &str,
    session_key: u32,
    active: bool,
    cx: &Context<VpShell>,
) -> f32 {
    observe_pill(shell, lane, session_key, PillId::Status, active, cx)
}

/// 会話の分岐の操作。閉じている時はチップ 1 つで、押すと分岐先（新タブ / 新 Sub-lane）を並べる。
fn render_fork_chips(
    shell: &VpShell,
    lane: &str,
    session_key: u32,
    message_id: Option<&str>,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    use crate::ui::workspace::render_ground_chip;
    use gpui::prelude::FluentBuilder as _;
    let target = (
        lane.to_string(),
        session_key,
        message_id.map(str::to_string),
    );
    let id = format!(
        "chat-fork-{lane}-{session_key}-{}",
        message_id.unwrap_or("latest")
    );
    let busy = shell
        .ui
        .forks_in_flight
        .contains(&(lane.to_string(), session_key));
    let open = !busy && shell.chat_ui.fork_menu.as_ref() == Some(&target);
    let label = match (busy, message_id) {
        (true, None) => "Fork 中…",
        (_, None) => "Fork",
        (_, Some(_)) => "ここから Fork",
    };
    let toggle_target = target.clone();
    let mut row = div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            render_ground_chip(
                SharedString::from(id.clone()),
                label,
                Some(CreoIconName::GitBranch),
                open,
                busy,
                theme,
            )
            .when(!busy, |chip| {
                chip.on_click(cx.listener(move |shell, _ev, _win, cx| {
                    let menu = &mut shell.chat_ui.fork_menu;
                    *menu = (menu.as_ref() != Some(&toggle_target)).then(|| toggle_target.clone());
                    cx.notify();
                }))
            }),
        );
    if open {
        for (suffix, label, to_lane) in
            [("tab", "新タブへ", false), ("lane", "新 Sub-lane へ", true)]
        {
            let (lane, session, message_id) = target.clone();
            row = row.child(
                render_ground_chip(
                    SharedString::from(format!("{id}-{suffix}")),
                    label,
                    None,
                    true,
                    false,
                    theme,
                )
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.fork_conversation(lane.clone(), session, message_id.clone(), to_lane, cx);
                })),
            );
        }
    }
    row.into_any_element()
}

/// 軽量 1 行の Status Header: `[working / implementing / you / idle …]` + `$cost` + now line ｜ 右端 `Lead` の印 / `Lead に昇格` チップ（どちらも地側の `Compass` アイコン付き）。
/// Model / Permission / Context と engine 設定は Composer 直上の Engine Control Strip が持つ。
#[allow(clippy::too_many_arguments)]
fn render_status_header(
    shell: &mut VpShell,
    lane: &str,
    session_key: u32,
    session_entry: Option<&LaneSessionEntryWire>,
    lane_awaiting: bool,
    chat: &ChatState,
    is_attached: bool,
    cwd: &str,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let editor_metrics = crate::ui::editor_host::read_editor_metrics(&shell.editor_host, cx);
    let status_max = editor_metrics.chat_status_max_chars;
    let pill = crate::ui::workspace_panes::resolve_session_status_pill(
        session_entry,
        Some(chat),
        lane_awaiting,
        is_attached,
    );
    let status_u = observe_status_pill(shell, lane, session_key, pill.active, cx);
    let status_text = pill.format_text(status_max);

    let mut left_pills = div()
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .child(render_settle_pill(
            status_text,
            pill.icon,
            pill.tone,
            status_u,
            &theme,
        ));

    if let Some(cost) = chat.cost_usd {
        left_pills = left_pills.child(
            div().flex_shrink_0().whitespace_nowrap().child(
                CreoPill::new(SharedString::from(format!("${cost:.3}")))
                    .variant(CreoPillVariant::Neutral)
                    .size(CreoPillSize::S),
            ),
        );
    }
    if let Some(line) = chat.claude_live.status_line() {
        left_pills = left_pills.child(
            div()
                .flex_shrink_0()
                .whitespace_nowrap()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(format_one_liner(&line, status_max))),
        );
    }
    if let Some(now) =
        crate::ui::workspace_panes::resolve_session_status_now(session_entry, Some(chat), None)
    {
        let clamped_now = format_one_liner(&now, status_max);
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
        .gap(logical_px(tokens::SPACING_XS));

    if let Some(short_addr) =
        session_entry.and_then(crate::ui::workspace_panes::session_short_address)
    {
        let mono_font = creo_ui_gpui::build_mono_font_for_platform(
            cx.creo_mono_font_family(),
            creo_ui_gpui::FontPlatform::current(),
        );
        right_row = right_row.child(crate::ui::workspace::render_session_address_chip(
            SharedString::from(format!("chat-session-addr-{lane}-{session_key}")),
            short_addr,
            mono_font,
            &theme,
        ));
    }

    if super::model::supports_fork(&shell.session_agent(lane, session_key))
        && !chat.items.is_empty()
        && !chat.is_streaming
    {
        right_row = right_row.child(render_fork_chips(
            shell,
            lane,
            session_key,
            None,
            &theme,
            cx,
        ));
    }

    if let Some(reg) = crate::ui::workspace::find_lane_sessions(&shell.ui.sidebar_state, lane) {
        if crate::ui::workspace::can_promote_session_to_lead(reg, session_key) {
            let promote_lane = lane.to_string();
            let promote_label = crate::ui::workspace::promote_lead_button_label(
                shell.ui.settings.show_shortcut_hints_enabled(),
                cfg!(target_os = "macos"),
            );
            // 地側チップ（Engine Control Strip と同じトーン）。浮き出たボタンにしない
            right_row = right_row.child(
                crate::ui::workspace::render_ground_chip(
                    "chat-promote-lead-btn",
                    promote_label,
                    Some(CreoIconName::Compass),
                    false,
                    false,
                    &theme,
                )
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.promote_session_to_lead(promote_lane.clone(), session_key, cx);
                })),
            );
        } else if crate::ui::workspace::should_show_lead_badge(reg, session_key) {
            right_row = right_row.child(crate::ui::workspace::render_ground_badge(
                "Lead",
                Some(CreoIconName::Compass),
                &theme,
            ));
        }
    }

    let mut wrapper = div()
        .w_full()
        .px(logical_px(CHAT_CONTENT_PAD_X_PX))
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

    if !cwd.is_empty() && chat.items.is_empty() {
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

// ── 長文の横溢れ防止（layout 契約） ──────────────────────────────────────
// GPUI（taffy）の flex item は既定で `min-width: auto` ＝ 中身の min-content 幅より縮まない。
// しかも GPUI のテキストは min-content を測る時に折り返さない（`elements/text.rs` で
// available space が Definite 以外なら `wrap_width = None`）ため、min-content ＝ 1 行ぶんの幅になる。
// 長文を横並びの行に置くと親を突き抜け、隣のボタンも画面外へ押し出される。
// そこで行・長文・固定部品・カード面の 4 役に分け、役ごとの style を下のヘルパに固定する。
// 1 行で切る契約のヘッダ（status / Thinking / Tool / ActivityGroup）は対象外で、
// 従来どおり `.whitespace_nowrap().truncate()` を使う。

/// 親の幅に収め、横のはみ出しを切るブロック（カード面・列）。（`CreoSurface` を使う面にも渡せる）。
/// overflow 指定は x だけ（layout 上 y は Visible のまま。描画マスクは要素の範囲で掛かる）。
/// `overflow_hidden()`（x/y 両方）にすると、flex item の自動最小高さが 0 になり、
/// 高さが確定した `CreoScrollList` や root 列の中で縦に潰れてスクロールできなくなる。
pub(super) fn bounded_block(d: gpui::Div) -> gpui::Div {
    d.w_full().min_w_0().overflow_x_hidden()
}

/// 横並びの行。子が縮めるよう幅を拘束し、長文が折り返して高さが揃わない時は上揃えにする。
/// `flex_col()` 済みの面（`flat_figure` / `flat_quiet_band` 等）に重ねても横並びになるよう `flex_row()` を明示する。
pub(super) fn wrap_row(d: gpui::Div) -> gpui::Div {
    d.w_full().min_w_0().flex().flex_row().items_start()
}

/// 行の中の長文。残り幅を取り、中身より狭くなれる（＝折り返す）。
pub(super) fn wrap_text_slot(d: gpui::Div) -> gpui::Div {
    d.flex_1().min_w_0()
}

/// 行の中で縮ませない部品（ボタン・短いバッジ）。長文に押し出されない。
pub(super) fn fixed_slot(d: gpui::Div) -> gpui::Div {
    d.flex_shrink_0()
}

/// 行頭の見出しピル（Question の header 等）。縮ませないが、異常に長い header でも
/// 行幅の 4 割で止めて切る（`CreoPill` の中身は 1 行のまま縮まないので、枠側で切る）。
fn header_pill_slot(d: gpui::Div) -> gpui::Div {
    fixed_slot(d)
        .max_w(gpui::relative(0.4))
        .min_w_0()
        .overflow_x_hidden()
}

// ── フラット・ストリーム（Q5 案 A）──
// タイムライン・各 Dock の角丸 `CreoSurface` カードを撤去し、役割を「図と地」で表す。
//   地 = Assistant 本文・作業の節・回答済みの帯 … 枠なしで流れる
//   図 = User 帯・未回答 HITL・Error … 左右エッジまで届く面 + 左端 2px のアクセント線
// 左端アクセント線を持つ面は、線の幅ぶん左 padding を詰めて、テキスト開始を常に 12px に揃える。
// 全て `min_w_0` + `overflow_x_hidden`（幅 100% の面は `bounded_block`、左マージン付きの展開部は幅 auto）
// の上に載せ、横溢れ防止契約（x のみ overflow hidden）を保つ。

/// 左アクセント線ありの面の左 padding（線を含めてテキストが 12px に乗る）。
const CHAT_ACCENT_PAD_L_PX: f32 = CHAT_CONTENT_PAD_X_PX - CHAT_ACCENT_W_PX;

/// タイムライン内側ラッパー。外側ガター（左右 px）とカード間 gap を持たず、
/// 各要素の背景帯・アクセント線が左右エッジまで届く。上下は余白定数だけ。
fn timeline_inner() -> gpui::Div {
    bounded_block(div())
        .pt(logical_px(CHAT_TIMELINE_PAD_TOP_PX))
        .pb(logical_px(CHAT_TIMELINE_PAD_BOTTOM_PX))
        .flex()
        .flex_col()
}

/// 地: Assistant 本文（幹）。`surface_bg_base` にそのまま流し、枠・角丸なし。
fn flat_trunk(theme: &CreoTheme) -> gpui::Div {
    bounded_block(div())
        .px(logical_px(CHAT_CONTENT_PAD_X_PX))
        .py(logical_px(tokens::SPACING_S))
        .bg(to_rgba(theme.surface_bg_base))
        .text_color(to_rgba(theme.text_primary))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
}

/// 図: User 発言。エッジ到達の薄い帯 + 左端 2px の `brand_primary`。
fn flat_user_band(theme: &CreoTheme) -> gpui::Div {
    bounded_block(div())
        .pl(logical_px(CHAT_ACCENT_PAD_L_PX))
        .pr(logical_px(CHAT_CONTENT_PAD_X_PX))
        .py(logical_px(tokens::SPACING_S))
        .bg(to_rgba(theme.surface_bg_subtle))
        .text_color(to_rgba(theme.text_primary))
        .border_l(logical_px(CHAT_ACCENT_W_PX))
        .border_color(to_rgba(theme.brand_primary))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
}

/// 地: 作業の節（ActivityGroup / Thinking / Tool）の 1 行ヘッダ。枠なし、ホバー時だけうっすら面。
/// 呼び出し側が `.id(..)` を付けるので、そこで `.hover(..)` も足す（`flat_hover` を使う）。
fn flat_work_header() -> gpui::Div {
    bounded_block(div())
        .px(logical_px(CHAT_CONTENT_PAD_X_PX))
        .py(logical_px(4.0))
}

/// 作業ヘッダのホバー面。`.id` 付き要素にだけ掛けられる。
fn flat_hover(theme: &CreoTheme) -> impl Fn(gpui::StyleRefinement) -> gpui::StyleRefinement {
    let bg = to_rgba(theme.surface_bg_subtle);
    move |s| s.bg(bg)
}

/// 作業の節（ActivityGroup）の展開コンテナ。箱の中の箱にせず、左の縦ガイド線 1 本 + インデントだけ。
/// `ml(12px)` を持つため `w_full()`（100%）は付けず、親 `flex_col` の `stretch` で残り幅に収める。
/// 子の `flat_work_header` / `flat_work_detail` が自前で右 `12px` padding を持つため、ここでは `pr` を足さない。
fn flat_work_group(theme: &CreoTheme) -> gpui::Div {
    div()
        .min_w_0()
        .overflow_x_hidden()
        .ml(logical_px(CHAT_CONTENT_PAD_X_PX))
        .pl(logical_px(tokens::SPACING_S))
        .border_l(logical_px(CHAT_ACCENT_W_PX))
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
}

/// 作業の節（Thinking / Tool）の展開本文。縦ガイド線 + 右端 `12px` インセット。
fn flat_work_detail(theme: &CreoTheme) -> gpui::Div {
    flat_work_group(theme).pr(logical_px(CHAT_CONTENT_PAD_X_PX))
}

/// 左端アクセント線。GPUI の枠色は 1 要素 1 色なので、hairline と色を分けたい「図」では
/// 親（`relative`）の左端に絶対配置する細いバーとして持つ。
fn accent_bar(accent: creo_ui::tokens::Rgb) -> gpui::Div {
    div()
        .absolute()
        .left_0()
        .top_0()
        .bottom_0()
        .w(logical_px(CHAT_ACCENT_W_PX))
        .bg(to_rgba(accent))
}

/// 図: 未回答 HITL / Error / 送信失敗。エッジ到達の面 + 左端 2px のセマンティック線（`accent_bar`）
/// + 上下の 1px hairline。
fn flat_figure(theme: &CreoTheme, accent: creo_ui::tokens::Rgb) -> gpui::Div {
    bounded_block(div())
        .relative()
        .px(logical_px(CHAT_CONTENT_PAD_X_PX))
        .py(logical_px(tokens::SPACING_S))
        .bg(to_rgba(theme.surface_bg_emphasis))
        .text_color(to_rgba(theme.text_primary))
        .border_t(logical_px(1.0))
        .border_b(logical_px(1.0))
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
        .child(accent_bar(accent))
}

/// Dock（Codex queue / Pending follow-up）の中身。枠・角丸なしで、12px インセットと縦 padding は
/// 外側の dock wrapper（`codex_dock_band` / `render_pending_followup_dock`）が持つ。
fn flat_dock() -> gpui::Div {
    bounded_block(div()).flex().flex_col().gap(logical_px(4.0))
}

/// Codex dock 外側コンテナ。未紐付けの対話要求（`flat_figure`）が左右エッジまで届くよう、
/// 外側には左右ガターを持たせない。
fn codex_dock_outer() -> gpui::Div {
    bounded_block(div()).flex().flex_col()
}

/// Codex dock の地側バンド（入力エラー・送信キュー）。`12px` インセットと上境界線を持つ。
fn codex_dock_band(theme: &CreoTheme) -> gpui::Div {
    bounded_block(div())
        .px(logical_px(CHAT_CONTENT_PAD_X_PX))
        .py(logical_px(tokens::SPACING_XS))
        .border_t_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
}

/// 地: 回答済み Question / Permission / Plan の静かな 1 行帯。
fn flat_quiet_band() -> gpui::Div {
    bounded_block(div())
        .px(logical_px(CHAT_CONTENT_PAD_X_PX))
        .py(logical_px(4.0))
        .flex()
        .flex_col()
        .gap(logical_px(4.0))
}

/// 折り返しバナーの色調。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BannerTone {
    Info,
    Error,
}

/// バナーの (背景, 文字色)。テーマトークンだけを使う。
fn banner_colors(tone: BannerTone, theme: &CreoTheme) -> (gpui::Rgba, gpui::Rgba) {
    match tone {
        BannerTone::Info => (
            to_rgba(theme.semantic_info_subtle),
            to_rgba(theme.semantic_info_text),
        ),
        BannerTone::Error => (
            to_rgba(theme.semantic_error_subtle),
            to_rgba(theme.semantic_error_text),
        ),
    }
}

/// 長文メッセージ用の折り返しバナー。本文は折り返し、右端に足すボタンは
/// 呼び出し側で `fixed_slot` に包んで `.child()` する（`CreoPill` は短いラベル向けで、
/// 中身のテキストが 1 行幅より縮まないので長文に使わない）。
pub(super) fn wrapping_banner(
    tone: BannerTone,
    text: impl Into<SharedString>,
    theme: &CreoTheme,
) -> gpui::Div {
    let (bg, fg) = banner_colors(tone, theme);
    bounded_block(wrap_row(div()))
        .justify_between()
        .gap(logical_px(tokens::SPACING_S))
        .px(logical_px(tokens::SPACING_S))
        .py(logical_px(tokens::SPACING_XS))
        .rounded(logical_px(tokens::RADIUS_S))
        .bg(bg)
        .text_color(fg)
        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
        .font_weight(gpui::FontWeight::MEDIUM)
        .child(wrap_text_slot(div()).child(text.into()))
}

/// 長い選択肢用の折り返す選択ボタン。`CreoButton`（Secondary / S）と同じ配色・寸法で、
/// 行幅を超えずにラベルを折り返す（`CreoButton` は単一行のまま横に溢れるため）。
pub(super) fn wrapping_choice_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    selected: bool,
    theme: &CreoTheme,
) -> gpui::Stateful<gpui::Div> {
    let label: SharedString = label.into();
    let (bg, fg, border) = if selected {
        (
            to_rgba(theme.brand_primary_subtle),
            creo_ui_gpui::readable_brand_text(theme, theme.brand_primary_subtle),
            to_rgba(theme.brand_primary),
        )
    } else {
        (
            to_rgba(theme.surface_surface),
            to_rgba(theme.text_primary),
            to_rgba(theme.surface_border),
        )
    };
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let active_bg = to_rgba(theme.surface_bg_subtle);
    let focus_ring = to_rgba(theme.focus_ring_color);
    div()
        .max_w_full()
        .min_w_0()
        .flex()
        .items_center()
        .min_h(logical_px(tokens::LAYOUT_TARGET_FOCUS))
        .px(logical_px(10.0))
        .py(logical_px(tokens::SPACING_XS))
        .rounded(logical_px(tokens::RADIUS_XS))
        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
        .font_weight(gpui::FontWeight::MEDIUM)
        .bg(bg)
        .text_color(fg)
        .border_1()
        .border_color(border)
        // ボタンは幅 auto なので、ラベルは basis auto（中身の幅）のまま、行幅で縮んだ時だけ折り返す
        .child(div().min_w_0().child(label.clone()))
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(label)
        .focusable()
        .tab_stop(true)
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .active(move |s| s.bg(active_bg))
        .focus_visible(move |s| s.border_2().border_color(focus_ring))
}

/// session の engine 名。session が見つからない・agent が空なら `None`（作成側の既定に任せる）。
fn session_agent_for_new_session(
    state: &crate::pane::SidebarState,
    lane: &str,
    session_key: u32,
) -> Option<String> {
    crate::ui::workspace::find_lane_sessions(state, lane)?
        .sessions
        .iter()
        .find(|s| s.key == session_key)
        .map(|s| s.agent.clone())
        .filter(|agent| !agent.is_empty())
}

fn render_notices(
    shell: &VpShell,
    lane: &str,
    session_key: u32,
    chat: &ChatState,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    if chat.live_notices.is_empty() && chat.replay_notices.is_empty() {
        return None;
    }
    let theme = shell.creo_theme(cx);
    let mut stack = bounded_block(div())
        .px(logical_px(CHAT_CONTENT_PAD_X_PX))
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
        let mut actions = fixed_slot(div())
            .flex()
            .items_center()
            .gap(logical_px(tokens::SPACING_XS));
        if is_truncated_history_notice(msg) {
            let new_session_lane = lane.to_string();
            actions = actions.child(
                CreoButton::new(
                    SharedString::from(format!("notice-new-session-{idx}")),
                    "+ 新しいセッション",
                )
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    let agent = session_agent_for_new_session(
                        &shell.ui.sidebar_state,
                        &new_session_lane,
                        session_key,
                    );
                    shell.create_new_session(
                        new_session_lane.clone(),
                        agent,
                        Some("gui".to_string()),
                        cx,
                    );
                })),
            );
        }
        actions = actions.child(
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
        );
        stack = stack.child(wrapping_banner(BannerTone::Info, msg.clone(), &theme).child(actions));
    }
    Some(stack.into_any_element())
}

fn render_timeline_items(
    shell: &mut VpShell,
    lane: &str,
    session_key: u32,
    chat: &ChatState,
    cx: &mut Context<VpShell>,
) -> Vec<AnyElement> {
    let theme = shell.creo_theme(cx);
    let editor_metrics = crate::ui::editor_host::read_editor_metrics(&shell.editor_host, cx);
    let activity_max = editor_metrics.chat_activity_max_chars;
    let segments = segment_timeline(&chat.items);
    // 仮想スクロール無しのタイムラインで MAX_SHELF_THUMB_CACHE (64) 超の画像が並んでも
    // 追い出し→再読込スラッシングが起きないよう、新しい順に最大 64 パスだけをサムネイルロード対象にする。
    let newest_first_shelves: Vec<std::rc::Rc<Vec<super::media::LocalFileRef>>> = chat
        .items
        .iter()
        .rev()
        .filter_map(|item| match item {
            ChatItem::User {
                id,
                text,
                thumbnails,
                ..
            } if !text.trim().is_empty() || thumbnails.is_empty() => {
                let prefix = format!("user:{lane}:{session_key}:{id}");
                Some(super::media_view::shelf_refs_for(
                    &mut shell.chat_ui.media_shelf_cache,
                    &prefix,
                    text,
                ))
            }
            ChatItem::Assistant { id, text, .. } => {
                let prefix = format!("asst:{lane}:{session_key}:{id}");
                Some(super::media_view::shelf_refs_for(
                    &mut shell.chat_ui.media_shelf_cache,
                    &prefix,
                    text,
                ))
            }
            _ => None,
        })
        .collect();
    let hydrated_images = super::media_view::select_hydrated_image_paths(
        newest_first_shelves.iter().map(|r| r.as_slice()),
        super::media_view::MAX_SHELF_THUMB_CACHE,
    );
    let fork_points = if super::model::supports_fork(&shell.session_agent(lane, session_key)) {
        chat.fork_points()
    } else {
        HashSet::new()
    };
    let item_ctx = TimelineItemCtx {
        lane,
        session_key,
        chat,
        hydrated_images: &hydrated_images,
        fork_points: &fork_points,
        editor_metrics,
    };
    let mut elements = Vec::with_capacity(segments.len() + 3);
    let artifacts = super::agy_artifacts::artifact_writes(&chat.items);
    let mut next_index = 0;

    for (seg_idx, segment) in segments.into_iter().enumerate() {
        let segment_end = segment.last_index();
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
                let group_key = (lane.to_string(), session_key, group_id);
                let expanded = shell.chat_ui.expanded_activity_groups.contains(&group_key);

                let (status_label, status_tone) = activity_group_pill(&summary);
                let group_u = observe_pill(
                    shell,
                    lane,
                    session_key,
                    PillId::ActivityGroup(group_id),
                    summary.running,
                    cx,
                );

                let mut header = flat_work_header()
                    .id(SharedString::from(format!("act-grp-{group_id}")))
                    .cursor_pointer()
                    .hover(flat_hover(&theme))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(logical_px(tokens::SPACING_S))
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        if !shell.chat_ui.expanded_activity_groups.remove(&group_key) {
                            shell
                                .chat_ui
                                .expanded_activity_groups
                                .insert(group_key.clone());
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
                            .child(render_settle_pill(
                                status_label,
                                CreoIconName::Wrench,
                                status_tone,
                                group_u,
                                &theme,
                            ))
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

                let mut card = bounded_block(div()).flex().flex_col().child(header);

                if expanded {
                    let mut nested = flat_work_group(&theme);
                    for idx in indices {
                        nested = nested.child(render_single_item(
                            shell,
                            &item_ctx,
                            &chat.items[idx],
                            cx,
                        ));
                    }
                    card = card.child(nested);
                }
                elements.push(card.into_any_element());
            }
            ActivitySegment::Single(idx) => {
                let _ = seg_idx;
                elements.push(render_single_item(shell, &item_ctx, &chat.items[idx], cx));
            }
        }
        // 書き込みは Activity に畳まれるので、カードはその外（直後）に出す
        let start = std::mem::replace(&mut next_index, segment_end + 1);
        elements.extend(super::agy_artifacts::render_artifact_cards(
            shell,
            lane,
            session_key,
            artifacts
                .iter()
                .filter(|a| (start..=segment_end).contains(&a.index)),
            cx,
        ));
    }

    // Streaming indicator
    if chat.is_streaming {
        elements.push(
            div()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .px(logical_px(CHAT_CONTENT_PAD_X_PX))
                .py(logical_px(4.0))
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
            wrap_row(flat_figure(&theme, theme.semantic_error))
                .justify_between()
                .gap(logical_px(tokens::SPACING_S))
                .child(wrapping_banner(BannerTone::Error, err_text, &theme).flex_1())
                .child(
                    fixed_slot(div()).child(
                        CreoButton::new("chat-recover-submission", "入力欄に戻す")
                            .variant(CreoButtonVariant::Secondary)
                            .size(CreoButtonSize::S)
                            .on_click(cx.listener(move |shell, _ev, window, cx| {
                                shell.recover_failed_submission(
                                    &lane_owned,
                                    session_key,
                                    window,
                                    cx,
                                );
                            })),
                    ),
                )
                .into_any_element(),
        );
    }

    elements
}

fn render_thumbnail_tile(
    thumb: &Arc<gpui::Image>,
    tile_px: f32,
    radius_px: f32,
    theme: &CreoTheme,
) -> gpui::Div {
    div()
        .size(logical_px(tile_px))
        .flex_shrink_0()
        .overflow_hidden()
        .rounded(logical_px(radius_px))
        .bg(to_rgba(theme.surface_bg_subtle))
        .border_1()
        .border_color(to_rgba(theme.surface_border))
        .child(
            img(Arc::clone(thumb))
                .size_full()
                .object_fit(ObjectFit::Cover)
                .rounded(logical_px(radius_px)),
        )
}

fn render_thumbnail_strip(
    thumbnails: &[Arc<gpui::Image>],
    tile_px: f32,
    theme: &CreoTheme,
) -> gpui::Div {
    let mut strip = bounded_block(div())
        .flex()
        .flex_wrap()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS));
    for thumb in thumbnails {
        strip = strip.child(render_thumbnail_tile(
            thumb,
            tile_px,
            tokens::RADIUS_S,
            theme,
        ));
    }
    strip
}

/// タイムラインの添付画像。押すたびに タイル → ほどほど → Chat の横幅いっぱい → タイル と巡る。
/// 拡大段では送信時の元画像を覚えていればそれを、無ければ（再起動後など）縮小版を広げる。
fn render_zoomable_thumbnail_strip(
    shell: &mut VpShell,
    thumbnails: &[Arc<gpui::Image>],
    id_prefix: &str,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> gpui::Div {
    use super::media_view::{ThumbZoom, image_aspect_ratio, render_zoomed_attachment};
    for old in shell.chat_ui.original_images.drain_evicted() {
        old.remove_asset(cx);
    }
    let mut strip = bounded_block(div())
        .flex()
        .flex_wrap()
        .items_start()
        .gap(logical_px(tokens::SPACING_XS));
    for (idx, thumb) in thumbnails.iter().enumerate() {
        let key = format!("thumb-zoom:{id_prefix}:{idx}");
        let zoom = shell
            .chat_ui
            .thumb_zoom
            .get(&key)
            .copied()
            .unwrap_or_default();
        let aspect = image_aspect_ratio(thumb);
        let visual: AnyElement = match (zoom, aspect) {
            (ThumbZoom::Medium | ThumbZoom::Full, Some(aspect)) => {
                let source = shell
                    .chat_ui
                    .original_images
                    .original_for(thumb)
                    .unwrap_or_else(|| Arc::clone(thumb));
                render_zoomed_attachment(source, aspect, zoom, theme).into_any_element()
            }
            _ => render_thumbnail_tile(thumb, TIMELINE_THUMB_SIZE_PX, tokens::RADIUS_S, theme)
                .into_any_element(),
        };
        let label = match zoom {
            ThumbZoom::Tile => "添付画像を拡大",
            ThumbZoom::Medium => "添付画像を横幅いっぱいに拡大",
            ThumbZoom::Full => "添付画像を元の大きさに戻す",
        };
        let mut item = div()
            .id(SharedString::from(key.clone()))
            .role(gpui::Role::Button)
            .aria_label(label)
            .min_w_0()
            .cursor_pointer()
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                let next = shell
                    .chat_ui
                    .thumb_zoom
                    .get(&key)
                    .copied()
                    .unwrap_or_default()
                    .next();
                if next == ThumbZoom::Tile {
                    shell.chat_ui.thumb_zoom.remove(&key);
                } else {
                    shell.chat_ui.thumb_zoom.insert(key.clone(), next);
                }
                cx.notify();
            }));
        // Full は 1 行を占有する（flex-wrap の中で横幅いっぱい）
        item = if zoom == ThumbZoom::Full && aspect.is_some() {
            item.w_full()
        } else {
            item.flex_shrink_0().max_w(gpui::relative(1.0))
        };
        strip = strip.child(item.child(visual));
    }
    strip
}

struct TimelineItemCtx<'a> {
    lane: &'a str,
    session_key: u32,
    chat: &'a ChatState,
    hydrated_images: &'a HashSet<PathBuf>,
    /// 「ここから Fork」を出す応答（[`ChatState::fork_points`]）。
    fork_points: &'a HashSet<u64>,
    editor_metrics: crate::ui::editor_host::EditorMetrics,
}

fn render_single_item(
    shell: &mut VpShell,
    item_ctx: &TimelineItemCtx<'_>,
    item: &ChatItem,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let TimelineItemCtx {
        lane,
        session_key,
        chat,
        hydrated_images,
        fork_points,
        editor_metrics,
    } = *item_ctx;
    let theme = shell.creo_theme(cx);
    let status_max = editor_metrics.chat_status_max_chars;
    let activity_max = editor_metrics.chat_activity_max_chars;
    match item {
        ChatItem::User {
            id,
            text,
            image_count,
            submission_id,
            checkpoint,
            thumbnails,
            ..
        } => {
            let prefix = format!("user:{lane}:{session_key}:{id}");
            let copied_key = shell.chat_ui.copied_code_key.clone();
            let on_link = VpShell::markdown_link_handler(Some(lane.to_string()), cx);
            let mut header = div()
                .min_w_0()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .child(super::user_icon::render_user_chat_badge(
                    shell.ui.settings.user_chat_icon(),
                    super::user_icon::user_chat_badge_id(lane, session_key, *id),
                    &theme,
                ));
            if *image_count > 0 {
                header = header.child(
                    CreoPill::new(SharedString::from(sent_label(
                        *image_count,
                        thumbnails.len(),
                    )))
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
            header = header.children(super::claude_rewind::render_rewind_chip(
                shell,
                lane,
                session_key,
                chat,
                checkpoint.as_deref(),
                &theme,
                cx,
            ));
            let mut band = flat_user_band(&theme).child(header);
            if !thumbnails.is_empty() {
                band = band.child(render_zoomable_thumbnail_strip(
                    shell, thumbnails, &prefix, &theme, cx,
                ));
            }
            if !text.trim().is_empty() || thumbnails.is_empty() {
                let shelf_refs = super::media_view::shelf_refs_for(
                    &mut shell.chat_ui.media_shelf_cache,
                    &prefix,
                    text,
                );
                let win_id = shell.gpui_window_id;
                let mut buf_ctx = BufferRenderContext::new(&prefix, &mut shell.chat_ui.text_cache)
                    .with_window_id(win_id)
                    .with_copied_key(copied_key.as_deref())
                    .with_on_copy(|shell: &mut VpShell, block_id, _code, cx| {
                        shell.chat_ui.copied_code_key = Some(block_id);
                        cx.notify();
                    })
                    .with_on_link(on_link);
                let body = MarkdownBuffer::parse(text)
                    .with_font_size(editor_metrics.chat_font_size)
                    .render(&mut buf_ctx, cx);
                band = band.child(body);
                band = band.children(super::media_view::render_media_shelf(
                    shell,
                    &shelf_refs,
                    hydrated_images,
                    &prefix,
                    &theme,
                    cx,
                ));
            }
            band.into_any_element()
        }
        ChatItem::Assistant {
            id,
            text,
            anchor,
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

            // BufferRenderContext が shell を可変で借りる前に取っておく
            let agent = shell.session_display_agent(lane, session_key);
            let agent_model = shell.session_display_model(lane, session_key, chat);
            let prefix = format!("asst:{lane}:{session_key}:{id}");
            let copied_key = shell.chat_ui.copied_code_key.clone();
            let on_link = VpShell::markdown_link_handler(Some(lane.to_string()), cx);

            // Engine に連動した Agent バッジ（User バッジの対）。文字は添えずアイコンだけ
            let header =
                div()
                    .flex()
                    .items_center()
                    .gap(logical_px(tokens::SPACING_XS))
                    .child(super::user_icon::render_agent_chat_badge(
                        &agent,
                        agent_model.as_deref(),
                        super::user_icon::agent_chat_badge_id(lane, session_key, *id),
                        &theme,
                    ))
                    .children(anchor.as_deref().filter(|_| fork_points.contains(id)).map(
                        |anchor| {
                            div().ml_auto().child(render_fork_chips(
                                shell,
                                lane,
                                session_key,
                                Some(anchor),
                                &theme,
                                cx,
                            ))
                        },
                    ));

            let shelf_refs = super::media_view::shelf_refs_for(
                &mut shell.chat_ui.media_shelf_cache,
                &prefix,
                text,
            );
            let win_id = shell.gpui_window_id;
            let mut buf_ctx = BufferRenderContext::new(&prefix, &mut shell.chat_ui.text_cache)
                .with_window_id(win_id)
                .with_copied_key(copied_key.as_deref())
                .with_on_copy(|shell: &mut VpShell, block_id, _code, cx| {
                    shell.chat_ui.copied_code_key = Some(block_id);
                    cx.notify();
                })
                .with_on_link(on_link);
            let md = MarkdownBuffer::parse(text)
                .with_font_size(editor_metrics.chat_font_size)
                .render(&mut buf_ctx, cx);
            let mut card = flat_trunk(&theme).child(header).child(md).children(
                super::media_view::render_media_shelf(
                    shell,
                    &shelf_refs,
                    hydrated_images,
                    &prefix,
                    &theme,
                    cx,
                ),
            );

            if !codex_questions.is_empty() {
                let mut q_box = bounded_block(div())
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
                        bounded_block(div())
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
            let think_key = (lane.to_string(), session_key, item_id);
            let expanded = shell.chat_ui.expanded_thinking.contains(&think_key);
            let preview = format_one_liner(text, activity_max);
            // 稼働中 = いま流れている最後の item が自分
            let thinking_live =
                chat.is_streaming && chat.items.last().map(ChatItem::item_id) == Some(item_id);
            let think_u = observe_pill(
                shell,
                lane,
                session_key,
                PillId::Thinking(item_id),
                thinking_live,
                cx,
            );
            let mut box_el = bounded_block(div()).flex().flex_col().child(
                flat_work_header()
                    .id(SharedString::from(format!("think-hdr-{item_id}")))
                    .cursor_pointer()
                    .hover(flat_hover(&theme))
                    .flex()
                    .items_center()
                    .gap(logical_px(tokens::SPACING_XS))
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        if !shell.chat_ui.expanded_thinking.remove(&think_key) {
                            shell.chat_ui.expanded_thinking.insert(think_key.clone());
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
                    .child(render_settle_pill(
                        "Thinking",
                        CreoIconName::Sparkles,
                        PillTone::Neutral,
                        think_u,
                        &theme,
                    ))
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
                let prefix = format!("think:{lane}:{session_key}:{item_id}");
                let copied_key = shell.chat_ui.copied_code_key.clone();
                let on_link = VpShell::markdown_link_handler(Some(lane.to_string()), cx);
                let clamped = clamp_display_text(text, MAX_TOOL_DISPLAY_CHARS);
                let win_id = shell.gpui_window_id;
                let mut buf_ctx = BufferRenderContext::new(&prefix, &mut shell.chat_ui.text_cache)
                    .with_window_id(win_id)
                    .with_copied_key(copied_key.as_deref())
                    .with_on_copy(|shell: &mut VpShell, block_id, _code, cx| {
                        shell.chat_ui.copied_code_key = Some(block_id);
                        cx.notify();
                    })
                    .with_on_link(on_link);
                let detail = MarkdownBuffer::parse(&clamped)
                    .with_font_size(tokens::TYPOGRAPHY_SIZE_XS)
                    .with_text_color(theme.text_secondary)
                    .render(&mut buf_ctx, cx);
                box_el = box_el.child(flat_work_detail(&theme).child(detail));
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
            let tool_key = (lane.to_string(), session_key, item_id);
            let expanded = shell.chat_ui.expanded_tools.contains(&tool_key);
            let raw_one_liner =
                tool_one_liner_with_max(name, input, activity_max).unwrap_or_default();
            let one_liner = format_one_liner(&raw_one_liner, activity_max);
            let (badge_label, badge_tone, badge_active) =
                tool_badge_pill(*done, *error, *interrupted);
            let badge_u = observe_pill(
                shell,
                lane,
                session_key,
                PillId::Tool(item_id),
                badge_active,
                cx,
            );

            let mut header = flat_work_header()
                .id(SharedString::from(format!("tool-hdr-{item_id}")))
                .cursor_pointer()
                .hover(flat_hover(&theme))
                .flex()
                .items_center()
                .justify_between()
                .gap(logical_px(tokens::SPACING_XS))
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    if !shell.chat_ui.expanded_tools.remove(&tool_key) {
                        shell.chat_ui.expanded_tools.insert(tool_key.clone());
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
                .child(render_settle_pill(
                    badge_label,
                    CreoIconName::Wrench,
                    badge_tone,
                    badge_u,
                    &theme,
                ));

            if let Some(t) = task.as_ref() {
                let t_line = format_one_liner(&t.summary_line(), status_max);
                if !t_line.is_empty() {
                    // 1 行 truncate の契約は保ったまま縮めるようにし、ヘッダ行（ステータスバッジ含む）を突き抜けない
                    header = header.child(
                        div()
                            .flex_shrink(1.)
                            .min_w_0()
                            .max_w(gpui::relative(0.4))
                            .whitespace_nowrap()
                            .truncate()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .text_color(to_rgba(theme.text_tertiary))
                            .child(SharedString::from(t_line)),
                    );
                }
            }

            let mut card = bounded_block(div()).flex().flex_col().child(header);

            if expanded {
                let mut detail = flat_work_detail(&theme);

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
            flat_figure(&theme, theme.semantic_error)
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
    let theme = shell.creo_theme(cx);

    if answered {
        let mut summary = flat_quiet_band();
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
                    wrap_row(div())
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(
                            header_pill_slot(div()).child(
                                CreoPill::new(SharedString::from(q.header.clone()))
                                    .variant(CreoPillVariant::Neutral)
                                    .size(CreoPillSize::S),
                            ),
                        )
                        .child(
                            wrap_text_slot(div())
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                                .text_color(to_rgba(theme.text_primary))
                                .child(SharedString::from(ans)),
                        ),
                );
            }
        }
        return summary.into_any_element();
    }

    let mono_font = cx.resolve_creo_mono_font().family;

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
        let selected_count = effective_selected_count(&selected_labels, OTHER_LABEL, &other_text);
        resolved_map.insert(q.question.clone(), resolved);

        let indicator = if q.multi_select {
            ChoiceIndicator::Checkbox
        } else {
            ChoiceIndicator::Radio
        };
        let mut opts_col = choice_list_col();

        for (o_idx, opt) in q.options.iter().enumerate() {
            let is_sel = selected_labels.iter().any(|l| l == &opt.label);
            let req_owned = request_id.to_string();
            let q_key = q.question.clone();
            let lbl = opt.label.clone();
            let multi = q.multi_select;
            let display = parse_choice_display(&opt.label, &opt.description);
            opts_col = opts_col.child(
                choice_option_row(
                    SharedString::from(format!("q-opt-{request_id}-{q_idx}-{o_idx}")),
                    indicator,
                    Some(o_idx + 1),
                    &display,
                    is_sel,
                    false,
                    &mono_font,
                    &theme,
                )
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

        // "Other" option row + inline input directly underneath when selected
        {
            let req_owned = request_id.to_string();
            let q_key = q.question.clone();
            let multi = q.multi_select;
            let other_display = parse_choice_display("Other — 自分で書く", "");
            opts_col = opts_col.child(
                choice_option_row(
                    SharedString::from(format!("q-other-{request_id}-{q_idx}")),
                    indicator,
                    Some(q.options.len() + 1),
                    &other_display,
                    other_selected,
                    false,
                    &mono_font,
                    &theme,
                )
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
            if let Some(input_entity) = other_entity {
                opts_col = opts_col.child(bounded_block(div()).child(input_entity));
            }
        }

        let header_row = wrap_row(div())
            .gap(logical_px(tokens::SPACING_XS))
            .child(
                header_pill_slot(div()).child(
                    CreoPill::new(SharedString::from(if q.header.is_empty() {
                        "質問".to_string()
                    } else {
                        q.header.clone()
                    }))
                    .variant(CreoPillVariant::Brand)
                    .size(CreoPillSize::S),
                ),
            )
            .child(
                wrap_text_slot(div())
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(to_rgba(theme.text_primary))
                    .child(SharedString::from(q.question.clone())),
            );

        let mut q_el = bounded_block(div())
            .flex()
            .flex_col()
            .gap(logical_px(tokens::SPACING_XS))
            .child(header_row);

        if q.multi_select {
            q_el = q_el.child(
                bounded_block(div())
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child(SharedString::from(multi_select_hint(selected_count))),
            );
        }

        q_el = q_el.child(opts_col);

        question_blocks.push(q_el);
    }

    let lane_confirm = lane.to_string();
    let req_confirm = request_id.to_string();
    let answers_for_confirm = resolved_map;

    let lane_cancel = lane.to_string();
    let req_cancel = request_id.to_string();

    let mut card = flat_figure(&theme, theme.brand_primary).gap(logical_px(tokens::SPACING_S));

    for qb in question_blocks {
        card = card.child(qb);
    }

    card.child(
        card_action_bar(&theme)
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
    let theme = shell.creo_theme(cx);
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
        return wrap_row(flat_quiet_band())
            .gap(logical_px(tokens::SPACING_XS))
            .child(
                header_pill_slot(div()).child(
                    CreoPill::new(SharedString::from(title.to_string()))
                        .variant(CreoPillVariant::Neutral)
                        .size(CreoPillSize::S),
                ),
            )
            .child(
                wrap_text_slot(div())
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

    let mut actions = card_action_bar(&theme).child(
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

    let mut header = bounded_block(div())
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            wrap_row(div())
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    fixed_slot(div()).child(
                        CreoPill::new("Tool 承認")
                            .variant(CreoPillVariant::Warning)
                            .size(CreoPillSize::S),
                    ),
                )
                .child(
                    wrap_text_slot(div())
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(to_rgba(theme.text_primary))
                        .child(SharedString::from(format!(
                            "{title} の実行を許可しますか？"
                        ))),
                ),
        );

    if let Some(desc) = perm.description.as_deref().filter(|s| !s.is_empty()) {
        header = header.child(
            bounded_block(div())
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_secondary))
                .child(SharedString::from(desc.to_string())),
        );
    }

    flat_figure(&theme, theme.semantic_warning)
        .gap(logical_px(tokens::SPACING_S))
        .child(header)
        .child(card_detail_surface(SurfacePadding::S).child(input_entity))
        .child(actions)
        .into_any_element()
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
    let theme = shell.creo_theme(cx);
    if answered {
        let verdict = if expired {
            "回答の前に打ち切られました"
        } else if decision == Some(PromptDecision::Deny) {
            "✗ 却下"
        } else {
            "✓ 承認"
        };
        return wrap_row(flat_quiet_band())
            .gap(logical_px(tokens::SPACING_XS))
            .child(
                fixed_slot(div()).child(
                    CreoPill::new("Plan")
                        .variant(CreoPillVariant::Brand)
                        .size(CreoPillSize::S),
                ),
            )
            .child(
                wrap_text_slot(div())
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
    let on_link = VpShell::markdown_link_handler(Some(lane.to_string()), cx);

    let lane_allow = lane.to_string();
    let req_allow = request_id.to_string();
    let lane_deny = lane.to_string();
    let req_deny = request_id.to_string();

    let win_id = shell.gpui_window_id;
    let mut buf_ctx = BufferRenderContext::new(&prefix, &mut shell.chat_ui.text_cache)
        .with_window_id(win_id)
        .with_copied_key(copied_key.as_deref())
        .with_on_copy(|shell: &mut VpShell, block_id, _code, cx| {
            shell.chat_ui.copied_code_key = Some(block_id);
            cx.notify();
        })
        .with_on_link(on_link);
    let editor_metrics = crate::ui::editor_host::read_editor_metrics(&shell.editor_host, cx);
    let body = MarkdownBuffer::parse(&plan_text)
        .with_font_size(editor_metrics.chat_font_size)
        .render(&mut buf_ctx, cx);

    flat_figure(&theme, theme.brand_primary)
        .gap(logical_px(tokens::SPACING_S))
        .child(
            wrap_row(div()).gap(logical_px(tokens::SPACING_XS)).child(
                fixed_slot(div()).child(
                    CreoPill::new("Plan 承認")
                        .variant(CreoPillVariant::Brand)
                        .size(CreoPillSize::S),
                ),
            ),
        )
        .child(card_detail_surface(SurfacePadding::M).child(body))
        .child(
            card_action_bar(&theme)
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

/// Composer 直上の Subagent 連動チップ（1 行・地トーン）。
/// Rsidebar で Subagents タブを見ている間は重複するので出さない。クリックで同タブを開く。
fn render_subagent_dock(
    shell: &VpShell,
    chat: &ChatState,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    let running = chat.running_subagents();
    if !crate::ui::rrail::composer_subagent_chip_visible(
        shell
            .rrail_ui
            .expanded(crate::ui::rrail::RrailTab::Subagents),
        running.len(),
    ) {
        return None;
    }
    let theme = shell.creo_theme(cx);
    let label = crate::ui::rrail_subagents::subagent_chip_label(&running);
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    Some(
        div()
            .id("ws-subagent-chip")
            .role(gpui::Role::Button)
            .aria_label("Subagents パネルを開く")
            .cursor_pointer()
            .w_full()
            .flex_shrink_0()
            .px(logical_px(CHAT_CONTENT_PAD_X_PX))
            .py(logical_px(4.0))
            .bg(to_rgba(theme.surface_bg_subtle))
            .border_t_1()
            .border_color(to_rgba(theme.surface_border_subtle))
            .hover(move |s| s.bg(hover_bg))
            .flex()
            .items_center()
            .gap(logical_px(6.0))
            .on_click(cx.listener(|shell, _ev, _win, cx| {
                shell.open_rrail_subagents(cx);
            }))
            .child(
                CreoIcon::new(CreoIconName::Cpu)
                    .size(CreoIconSize::Xs)
                    .rgb(theme.brand_primary),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_secondary))
                    .child(SharedString::from(label)),
            )
            .child(
                CreoIcon::new(CreoIconName::ChevronRight)
                    .size(CreoIconSize::Xs)
                    .rgb(theme.text_tertiary),
            )
            .into_any_element(),
    )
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

    let theme = shell.creo_theme(cx);
    let mut col = codex_dock_outer();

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

    if chat.codex_input_error.is_some() || has_queue {
        let mut band = codex_dock_band(&theme);
        if let Some(err) = chat.codex_input_error.as_deref() {
            let mut err_row = bounded_block(wrap_row(div()))
                .justify_between()
                .gap(logical_px(tokens::SPACING_S))
                .child(wrapping_banner(BannerTone::Error, err.to_string(), &theme).flex_1());
            if chat.failed_codex_input.is_some() {
                let lane_rec = lane.to_string();
                err_row = err_row.child(
                    fixed_slot(div()).child(
                        CreoButton::new("cx-recover-input", "入力欄に戻す")
                            .variant(CreoButtonVariant::Secondary)
                            .size(CreoButtonSize::S)
                            .on_click(cx.listener(move |shell, _ev, window, cx| {
                                shell.recover_failed_codex_input(
                                    &lane_rec,
                                    session_key,
                                    window,
                                    cx,
                                );
                            })),
                    ),
                );
            }
            band = band.child(err_row);
        }

        if let Some(queue) = chat.codex_queue.as_ref()
            && (!queue.items.is_empty() || queue.error.is_some())
        {
            band = band.child(render_codex_queue_bar(
                shell,
                lane,
                session_key,
                chat,
                queue,
                cx,
            ));
        }
        col = col.child(band);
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
    let theme = shell.creo_theme(cx);
    let mono_font = cx.resolve_creo_mono_font().family;
    let sending = chat.codex_interactions.sending.contains(&req.request_id);
    let error = chat.codex_interactions.errors.get(&req.request_id).cloned();
    let drafts = chat.codex_interactions.draft_for(&req.request_id);

    let mut card = flat_figure(&theme, theme.semantic_warning)
        .gap(logical_px(tokens::SPACING_S))
        .child(
            wrap_row(div())
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    header_pill_slot(div()).child(
                        CreoPill::new(SharedString::from(if req.kind.is_empty() {
                            "Codex".to_string()
                        } else {
                            req.kind.clone()
                        }))
                        .variant(CreoPillVariant::Warning)
                        .size(CreoPillSize::S),
                    ),
                )
                .child(
                    wrap_text_slot(div())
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
        card = card.child(card_detail_surface(SurfacePadding::S).child(det_entity));
    }

    // MCP Elicitation form
    if req.kind == "mcp_elicitation"
        && let Some(elic) = req.elicitation.as_ref()
    {
        if !elic.server_name.is_empty() || !elic.message.is_empty() {
            card = card.child(
                bounded_block(div())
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
            let done_display = parse_choice_display("外部ページで手続きを完了しました", "");
            card = card
                .child(
                    wrapping_choice_button(
                        SharedString::from(format!("mcp-url-{}", req.request_id)),
                        format!("外部ページを開く: {}", head_line(&url, 48)),
                        false,
                        &theme,
                    )
                    .on_click(cx.listener(move |shell, _ev, _win, _cx| {
                        shell.open_external_url(open_url.clone());
                    })),
                )
                .child(
                    choice_option_row(
                        SharedString::from(format!("mcp-done-{}", req.request_id)),
                        ChoiceIndicator::Checkbox,
                        None,
                        &done_display,
                        completed,
                        sending,
                        &mono_font,
                        &theme,
                    )
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        if sending {
                            return;
                        }
                        shell.set_codex_draft(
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
                bounded_block(div())
                    .flex()
                    .flex_col()
                    .gap(logical_px(2.0))
                    .child(
                        bounded_block(div())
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
            card_action_bar(&theme)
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

        if is_permissions {
            let mut perm_rows = choice_list_col();
            let mut has_perm_rows = false;
            for q in &req.questions {
                let req_id = req.request_id.clone();
                let q_id = q.id.clone();
                if q.id == "scope" {
                    let cur_scope = drafts.get("scope").map(String::as_str).unwrap_or("turn");
                    let selected_idx = usize::from(cur_scope == "session");
                    let weak = cx.weak_entity();
                    card = card.child(
                        bounded_block(div())
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(logical_px(tokens::SPACING_S))
                            .child(
                                fixed_slot(div())
                                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                    .text_color(to_rgba(theme.text_secondary))
                                    .child("適用範囲"),
                            )
                            .child(
                                CreoSegmented::new(
                                    SharedString::from(format!("cx-scope-{}", req.request_id)),
                                    [
                                        CreoSegmentOption::new("このターン"),
                                        CreoSegmentOption::new("このセッション"),
                                    ],
                                    selected_idx,
                                )
                                .size(CreoSegmentedSize::S)
                                .disabled(sending)
                                .aria_label("適用範囲")
                                .on_select(move |idx, _win, cx| {
                                    let value = if *idx == 1 { "session" } else { "turn" };
                                    let _ = weak.update(cx, |shell, cx| {
                                        shell.set_codex_draft(&req_id, "scope", value.into(), cx);
                                    });
                                }),
                            ),
                    );
                } else {
                    has_perm_rows = true;
                    let checked = drafts.get(&q.id).map(String::as_str) == Some("allow");
                    // Permission targets may be raw file paths containing " — " / " – ";
                    // display them verbatim without parse_choice_display splitting or stripping.
                    let perm_display = ChoiceDisplay {
                        title: q.question.clone(),
                        description: None,
                        recommended: false,
                    };
                    perm_rows = perm_rows.child(
                        choice_option_row(
                            SharedString::from(format!("cx-perm-{}-{}", req.request_id, q.id)),
                            ChoiceIndicator::Checkbox,
                            None,
                            &perm_display,
                            checked,
                            sending,
                            &mono_font,
                            &theme,
                        )
                        .on_click(cx.listener(
                            move |shell, _ev, _win, cx| {
                                if sending {
                                    return;
                                }
                                shell.set_codex_draft(
                                    &req_id,
                                    &q_id,
                                    if checked { "deny" } else { "allow" }.into(),
                                    cx,
                                );
                            },
                        )),
                    );
                }
            }
            if has_perm_rows {
                card = card.child(perm_rows);
            }
        } else {
            for q in &req.questions {
                let cur = drafts.get(&q.id).cloned().unwrap_or_default();
                let mut q_box = bounded_block(div())
                    .flex()
                    .flex_col()
                    .gap(logical_px(tokens::SPACING_XS))
                    .child(
                        bounded_block(div())
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(to_rgba(theme.text_primary))
                            .child(SharedString::from(q.question.clone())),
                    );
                if !q.options.is_empty() {
                    let mut opts = choice_list_col();
                    for (idx, opt) in q.options.iter().enumerate() {
                        let req_id = req.request_id.clone();
                        let q_id = q.id.clone();
                        let lbl = opt.label.clone();
                        let is_sel = cur == opt.label;
                        let display = parse_choice_display(&opt.label, &opt.description);
                        opts = opts.child(
                            choice_option_row(
                                SharedString::from(format!(
                                    "cx-qopt-{}-{}-{idx}",
                                    req.request_id, q.id
                                )),
                                ChoiceIndicator::Radio,
                                Some(idx + 1),
                                &display,
                                is_sel,
                                sending,
                                &mono_font,
                                &theme,
                            )
                            .on_click(cx.listener(
                                move |shell, _ev, win, cx| {
                                    if sending {
                                        return;
                                    }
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
                                    shell.set_codex_draft(&req_id, &q_id, lbl.clone(), cx);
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
            card_action_bar(&theme)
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
        card = card.child(wrapping_banner(BannerTone::Error, err, &theme));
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
    let theme = shell.creo_theme(cx);
    let codex_busy = chat.codex_input_request.is_some();
    let queue_disabled = codex_busy || !queue.ready;

    let mut title_group = wrap_text_slot(wrap_row(div()))
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            fixed_slot(div()).child(
                CreoPill::new(SharedString::from(format!(
                    "応答後に送信 · {}件",
                    queue.items.len()
                )))
                .variant(CreoPillVariant::Info)
                .size(CreoPillSize::S),
            ),
        );
    if !queue.ready {
        title_group = title_group.child(
            wrap_text_slot(div())
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("一覧を更新中…"),
        );
    }

    let mut heading = wrap_row(div())
        .justify_between()
        .gap(logical_px(tokens::SPACING_XS))
        .child(title_group);

    if queue.error.is_some() {
        let lane_ref = lane.to_string();
        let thread_ref = queue.thread_id.clone();
        heading = heading.child(
            fixed_slot(div()).child(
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
            ),
        );
    }

    let mut box_el = flat_dock().child(heading);

    if let Some(err) = queue.error.as_deref() {
        box_el = box_el.child(wrapping_banner(BannerTone::Error, err.to_string(), &theme));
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
                bounded_block(div())
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(logical_px(tokens::SPACING_XS))
                    .child(wrap_text_slot(div()).overflow_x_hidden().child(edit_entity))
                    .child(
                        fixed_slot(div())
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

        let mut actions = fixed_slot(div())
            .flex()
            .items_center()
            .gap(logical_px(4.0))
            .child(
                CreoButton::new(SharedString::from(format!("cxq-start-{}", item.id)), "開始")
                    .variant(CreoButtonVariant::Secondary)
                    .size(CreoButtonSize::S)
                    .disabled(!can_start)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.request_chat_scroll_to_bottom(&lane_start, session_key);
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
            bounded_block(div())
                .flex()
                .items_center()
                .justify_between()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    wrap_text_slot(div())
                        .overflow_x_hidden()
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
    let theme = shell.creo_theme(cx);
    let total = chat.pending_followups.len();
    let composer_has_draft = !shell
        .chat_input_text(lane, session_key, cx)
        .trim()
        .is_empty()
        || !shell
            .chat_ui
            .attached_images_for(lane, session_key)
            .is_empty();

    let mut header_row = wrap_row(div())
        .justify_between()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            fixed_slot(div()).child(
                CreoPill::new(SharedString::from(format!("応答後に送信 · {total}件")))
                    .variant(CreoPillVariant::Warning)
                    .size(CreoPillSize::S),
            ),
        );
    if composer_has_draft {
        header_row = header_row.child(
            wrap_text_slot(div())
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("入力欄が空のとき「編集」で戻せます"),
        );
    }

    let mut card = flat_dock().child(header_row);

    for (idx, item) in chat.pending_followups.iter().enumerate() {
        let item_id = item.id;
        let lane_edit = lane.to_string();
        let lane_up = lane.to_string();
        let lane_down = lane.to_string();
        let lane_del = lane.to_string();

        let mut summary = wrap_text_slot(div())
            .overflow_x_hidden()
            .flex()
            .items_center()
            .gap(logical_px(tokens::SPACING_XS))
            .child(
                wrap_text_slot(div())
                    .overflow_x_hidden()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_primary))
                    .child(SharedString::from(head_line(&item.text, 100))),
            );

        if !item.images.is_empty() {
            summary = summary.child(
                fixed_slot(div()).child(
                    CreoPill::new(SharedString::from(pending_label(&item.images)))
                        .variant(CreoPillVariant::Info)
                        .size(CreoPillSize::S),
                ),
            );
        }

        let mut actions = fixed_slot(div())
            .flex()
            .items_center()
            .gap(logical_px(4.0))
            .child(
                CreoButton::new(SharedString::from(format!("pf-edit-{item_id}")), "編集")
                    .variant(CreoButtonVariant::Ghost)
                    .size(CreoButtonSize::S)
                    .disabled(composer_has_draft)
                    .on_click(cx.listener(move |shell, _ev, window, cx| {
                        shell.edit_pending_followup_item(
                            &lane_edit,
                            session_key,
                            item_id,
                            window,
                            cx,
                        );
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

        let thumbs: Vec<Arc<gpui::Image>> = item
            .images
            .iter()
            .filter_map(|img| img.thumbnail().cloned())
            .collect();

        let mut item_row = bounded_block(div())
            .flex()
            .flex_col()
            .gap(logical_px(tokens::SPACING_XS))
            .child(
                bounded_block(div())
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(logical_px(tokens::SPACING_XS))
                    .child(summary)
                    .child(actions),
            );
        if !thumbs.is_empty() {
            item_row = item_row.child(render_thumbnail_strip(
                &thumbs,
                TIMELINE_THUMB_SIZE_PX,
                &theme,
            ));
        }

        card = card.child(item_row);
    }

    Some(
        bounded_block(div())
            .px(logical_px(CHAT_CONTENT_PAD_X_PX))
            .py(logical_px(tokens::SPACING_XS))
            .border_t_1()
            .border_color(to_rgba(theme.surface_border_subtle))
            .child(card)
            .into_any_element(),
    )
}

/// Slash 補完のカード。行は mouse_down で確定する（click だと先に textarea の blur が走る）。
fn render_slash_popup(
    popup: &SlashPopup,
    lane: &str,
    session_key: u32,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let mut card = div()
        .id("chat-slash-popup")
        .w_full()
        .flex()
        .flex_col()
        // 全幅の行の地が角丸の外へ出ないだけ、上下を空ける
        .py(logical_px(tokens::SPACING_XS + 2.0))
        .rounded(logical_px(tokens::RADIUS_M))
        .bg(to_rgba(theme.surface_surface))
        .border_1()
        .border_color(to_rgba(theme.surface_border));
    for (i, cand) in popup.visible().iter().enumerate() {
        let selected = i == popup.selected;
        let lane_pick = lane.to_string();
        let mut row = div()
            .id(("chat-slash-item", i))
            .w_full()
            .flex()
            .items_center()
            .gap(logical_px(tokens::SPACING_S))
            .px(logical_px(tokens::SPACING_S))
            .py(logical_px(3.0))
            .cursor_pointer()
            .hover(move |s| s.bg(to_rgba(theme.surface_bg_subtle)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |shell, _ev, window, cx| {
                    cx.stop_propagation();
                    shell.slash_accept(&lane_pick, session_key, Some(i), window, cx);
                }),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(to_rgba(theme.text_primary))
                    .child(SharedString::from(format!("/{}", cand.name))),
            );
        if let Some(hint) = &cand.argument_hint {
            row = row.child(
                div()
                    .flex_shrink(1.0)
                    .min_w_0()
                    .truncate()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_secondary))
                    .child(SharedString::from(hint.clone())),
            );
        }
        if let Some(desc) = &cand.description {
            row = row.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child(SharedString::from(desc.clone())),
            );
        }
        if selected {
            row = row.bg(to_rgba(theme.surface_bg_emphasis));
        }
        card = card.child(row);
    }
    let hidden = popup.hidden_count();
    if hidden > 0 {
        card = card.child(
            div()
                .px(logical_px(tokens::SPACING_S))
                .pt(logical_px(2.0))
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(format!("ほか {hidden} 件"))),
        );
    }
    card.into_any_element()
}

/// 開いている Slash 補完ポップアップの中身。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashPopup {
    /// 絞り込み後の全候補（表示は先頭 [`MAX_VISIBLE_SLASH_ITEMS`] 件）。
    pub hits: Vec<SlashCommandCandidate>,
    /// 選択行（常に表示範囲内）。
    pub selected: usize,
}

impl SlashPopup {
    #[must_use]
    pub fn visible(&self) -> &[SlashCommandCandidate] {
        &self.hits[..visible_len(self.hits.len())]
    }

    #[must_use]
    pub fn hidden_count(&self) -> usize {
        self.hits.len().saturating_sub(MAX_VISIBLE_SLASH_ITEMS)
    }

    #[must_use]
    pub fn picked(&self) -> Option<&SlashCommandCandidate> {
        self.visible().get(self.selected)
    }
}

/// 入力文字列・会話状態・ペイン状態・フォールバック結果から、ポップアップを開くか決める。
/// 行頭 `/` で、Esc 閉鎖中でなく、候補が 1 件以上あるときだけ `Some`。
#[must_use]
pub fn compute_slash_popup(
    text: &str,
    engine_commands: &[SlashCommandCandidate],
    chat: Option<&ChatState>,
    pane: Option<&SlashPaneState>,
    fallback: Option<&crate::ui::agent_skills::AgentSkillsSnapshot>,
) -> Option<SlashPopup> {
    let query = slash_query(text)?;
    if pane.is_some_and(|p| p.is_dismissed(query)) {
        return None;
    }
    let chat = chat?;
    let all = resolve_composer_slash_candidates(
        engine_commands,
        &chat.slash_commands,
        &chat.command_docs,
        fallback,
    );
    let hits = filter_slash_commands(&all, query);
    if hits.is_empty() {
        return None;
    }
    let len = visible_len(hits.len());
    let selected = pane.map_or(0, |p| p.selected).min(len - 1);
    Some(SlashPopup { hits, selected })
}

#[allow(clippy::too_many_arguments)]
fn render_composer(
    shell: &VpShell,
    chat_input: &Entity<CreoTextarea>,
    lane: &str,
    session_key: u32,
    session_entry: Option<&LaneSessionEntryWire>,
    chat: &ChatState,
    caps: &AttachCaps,
    window: &Window,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    use gpui::prelude::FluentBuilder as _;

    let theme = cx.creo_theme_for_window(window);
    let is_composing = chat_input.read(cx).is_composing();
    let prompt_empty = chat_input.read(cx).text().trim().is_empty();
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
        .px(logical_px(CHAT_CONTENT_PAD_X_PX))
        .py(logical_px(tokens::SPACING_S))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS));

    // Slash Commands 補完（行頭 `/`）。添付・入力欄の上に出す。
    if let Some(popup) = shell.slash_popup(lane, session_key, cx) {
        wrapper = wrapper.child(render_slash_popup(&popup, lane, session_key, &theme, cx));
    }
    if let Some(popup) = shell
        .chat_ui
        .at_mentions
        .get(&(lane.to_string(), session_key))
        .and_then(|st| {
            super::claude_control::render_at_mention_popup(st, lane, session_key, &theme, cx)
        })
    {
        wrapper = wrapper.child(popup);
    }

    // Attachment chips row (scoped to the active `(lane, session)`).
    let session_images = shell.chat_ui.attached_images_for(lane, session_key);
    if !session_images.is_empty() {
        let mut chips = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(logical_px(tokens::SPACING_XS));
        for att in session_images {
            let img_id = att.id;
            let lane_rm = lane.to_string();
            let lead_visual: AnyElement = if let Some(thumb) = att.thumbnail() {
                render_thumbnail_tile(thumb, COMPOSER_THUMB_SIZE_PX, tokens::RADIUS_XS, &theme)
                    .into_any_element()
            } else {
                CreoIcon::new(chip_icon(&att.media_type))
                    .size(CreoIconSize::Xs)
                    .rgb(theme.brand_primary)
                    .into_any_element()
            };
            chips = chips.child(
                div()
                    .flex()
                    .items_center()
                    .gap(logical_px(6.0))
                    .px(logical_px(tokens::SPACING_XS))
                    .py(logical_px(3.0))
                    .rounded(logical_px(tokens::RADIUS_S))
                    .bg(to_rgba(theme.surface_surface))
                    .border_1()
                    .border_color(to_rgba(theme.surface_border))
                    .child(lead_visual)
                    .child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .text_color(to_rgba(theme.text_primary))
                            .child(SharedString::from(format!(
                                "{} ({})",
                                att.filename,
                                format_bytes(att.bytes)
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
        wrapper = wrapper.child(wrapping_banner(BannerTone::Error, err.to_string(), &theme));
    }
    if let Some(err) = shell.chat_ui.voice_error.as_deref() {
        wrapper = wrapper.child(wrapping_banner(
            BannerTone::Error,
            format!("音声: {err}"),
            &theme,
        ));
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

    // 下段のボタンはすべて 2 要素ガイド枠ボタン（受け皿 + キートップ）。element id は既存のまま。
    // GuidedButton は focusable なので、クリックでボタンがフォーカスを取る。画像・マイクは押した後も
    // 入力を続ける操作なので、処理の後に入力欄へフォーカスを戻す（戻さないと、続けて押した
    // Enter / Space がボタンをキーボードで押し直し、録音停止やファイル選択の再表示が起きる）。

    let (attach_label, attach_aria) = caps.button_label();
    let attach_disabled = !caps.any() || is_transcribing;
    let lane_pick = lane.to_string();
    let attach_btn = GuidedButton::new(
        "chat-attach-image",
        attach_aria,
        GuidedVariant::Secondary,
        &theme,
    )
    .icon(CreoIconName::Plus)
    .label(attach_label)
    .disabled(attach_disabled)
    .on_click({
        let input = chat_input.clone();
        cx.listener(move |shell, _ev, window, cx| {
            shell.pick_chat_attachments(lane_pick.clone(), session_key, cx);
            refocus_composer_input(&input, window, cx);
        })
    });

    let voice_disabled = is_transcribing || is_composing;
    let mut voice_btn = GuidedButton::new(
        "chat-voice-toggle",
        if is_recording {
            "音声録音を停止"
        } else {
            "音声入力を開始"
        },
        if is_recording {
            GuidedVariant::Danger
        } else {
            GuidedVariant::Secondary
        },
        &theme,
    )
    .icon(CreoIconName::Microphone)
    .disabled(voice_disabled)
    .on_click({
        let input = chat_input.clone();
        cx.listener(move |shell, _ev, window, cx| {
            shell.toggle_voice_recording(lane_voice.clone(), session_key, cx);
            refocus_composer_input(&input, window, cx);
        })
    });
    if is_recording {
        voice_btn = voice_btn.label("停止");
    }

    // 全ボタン右寄せの 1 塊（狭い split pane で streaming 時の 5 ボタンがデッキ外へはみ出さないよう折り返す）
    let mut action_row = div()
        .w_full()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_end()
        .gap(logical_px(tokens::SPACING_XS))
        .px(logical_px(tokens::SPACING_S))
        .py(logical_px(tokens::SPACING_XS))
        .child(attach_btn)
        .child(voice_btn);

    let make_stop_btn = |cx: &Context<VpShell>| {
        GuidedButton::new("chat-stop-stream", "停止", GuidedVariant::Danger, &theme)
            .label("停止")
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                shell.interrupt_chat(lane_stop.clone(), session_key, cx);
            }))
    };

    match composer_mode {
        ComposerMode::Idle => {
            action_row = action_row.child(
                GuidedButton::new("ws-chat-send", "送信", GuidedVariant::Primary, &theme)
                    .label("送信")
                    .disabled(base_disabled || primary_blocked)
                    .on_click(composer_submit_listener(
                        chat_input,
                        lane,
                        session_key,
                        SubmitIntent::Primary,
                        cx,
                    )),
            );
        }
        ComposerMode::SteerStreaming | ComposerMode::CodexStreaming => {
            action_row = action_row
                .child(make_stop_btn(cx))
                .child(
                    GuidedButton::new(
                        "chat-queue-after-turn",
                        "応答後に送信",
                        GuidedVariant::Secondary,
                        &theme,
                    )
                    .label("応答後に送信")
                    .disabled(base_disabled || queue_blocked)
                    .on_click(composer_submit_listener(
                        chat_input,
                        lane,
                        session_key,
                        SubmitIntent::QueueAfterTurn,
                        cx,
                    )),
                )
                .child(
                    GuidedButton::new(
                        "chat-send-now",
                        "今すぐ送信",
                        GuidedVariant::Primary,
                        &theme,
                    )
                    .label("今すぐ送信")
                    .disabled(base_disabled || primary_blocked)
                    .on_click(composer_submit_listener(
                        chat_input,
                        lane,
                        session_key,
                        SubmitIntent::Primary,
                        cx,
                    )),
                );
        }
        ComposerMode::QueueOnlyStreaming => {
            action_row = action_row.child(make_stop_btn(cx)).child(
                GuidedButton::new(
                    "chat-queue-after-turn",
                    "応答後に送信",
                    GuidedVariant::Primary,
                    &theme,
                )
                .label("応答後に送信")
                .disabled(base_disabled || queue_blocked)
                .on_click(composer_submit_listener(
                    chat_input,
                    lane,
                    session_key,
                    SubmitIntent::QueueAfterTurn,
                    cx,
                )),
            );
        }
    }

    let lane_paste_action = lane.to_string();
    let lane_paste_key = lane.to_string();
    let input_paste_action = chat_input.clone();
    let input_paste_key = chat_input.clone();
    // GPUI 0.3.0 dispatches bound actions (`cmd-v` / `ctrl-v` -> `CreoTextarea::Paste`) BEFORE
    // `capture_key_down`, so we intercept `TextareaPaste` in the action Capture phase here while
    // keeping `capture_key_down` for unbound `Shift+Insert` paste and `Alt+Enter` queue submit.
    // Slash 補完: ↑↓ / Enter は CreoTextarea の Action（`Up` / `Down` / `EnterAction`）なので、
    // capture_key_down より先に走る capture_action で奪う。IME 変換中・音声入力中は絶対に奪わない。
    let slash_guard = {
        let input = chat_input.clone();
        move |shell: &VpShell, cx: &App| {
            !input.read(cx).is_composing() && shell.chat_ui.voice_phase == VoiceUiPhase::Idle
        }
    };
    let (lane_up, lane_down, lane_enter) = (lane.to_string(), lane.to_string(), lane.to_string());
    let (guard_up, guard_down, guard_enter) = (
        slash_guard.clone(),
        slash_guard.clone(),
        slash_guard.clone(),
    );
    // 上段 = 入力欄。`CreoTextarea` 自前の枠（1px・角丸）を、overflow_hidden の器（gpui のクリップは矩形）の
    // 外へ押し出して切る。textarea の地は `surface_bg_base` でデッキの地と同色なので、切った縁は見えない。
    // 器を上と左右に `COMPOSER_INPUT_INSET_PX` だけ内側へ入れるのは、矩形で切られた地の上 2 隅を
    // デッキの角丸（半径 RADIUS_S）の枠の内縁に収めるため（足りないと、地が隅で枠線にかかる・はみ出す）。
    let input_wrapper = div()
        .min_w_0()
        .mt(logical_px(super::composer_input::COMPOSER_INPUT_INSET_PX))
        .mx(logical_px(super::composer_input::COMPOSER_INPUT_INSET_PX))
        .overflow_hidden()
        .capture_action::<TextareaUp>(cx.listener(move |shell, _: &TextareaUp, _window, cx| {
            if !guard_up(shell, cx) {
                return;
            }
            if shell.at_mention_move(&lane_up, session_key, -1) {
                cx.notify();
                cx.stop_propagation();
            } else if let Some(popup) = shell.slash_popup(&lane_up, session_key, cx) {
                let len = popup.visible().len();
                shell
                    .chat_ui
                    .slash_move(&lane_up, session_key, popup.selected, -1, len);
                cx.notify();
                cx.stop_propagation();
            }
        }))
        .capture_action::<TextareaDown>(cx.listener(move |shell, _: &TextareaDown, _window, cx| {
            if !guard_down(shell, cx) {
                return;
            }
            if shell.at_mention_move(&lane_down, session_key, 1) {
                cx.notify();
                cx.stop_propagation();
            } else if let Some(popup) = shell.slash_popup(&lane_down, session_key, cx) {
                let len = popup.visible().len();
                shell
                    .chat_ui
                    .slash_move(&lane_down, session_key, popup.selected, 1, len);
                cx.notify();
                cx.stop_propagation();
            }
        }))
        .capture_action::<TextareaEnterAction>(cx.listener(
            move |shell, _: &TextareaEnterAction, window, cx| {
                if !guard_enter(shell, cx) {
                    return;
                }
                // 確定したら on_submit（誤送信）へ流さない。
                if shell.at_mention_accept(&lane_enter, session_key, None, window, cx)
                    || shell.slash_accept(&lane_enter, session_key, None, window, cx)
                {
                    cx.stop_propagation();
                }
            },
        ))
        .capture_action::<TextareaPaste>(cx.listener(
            move |shell, _action: &TextareaPaste, window, cx| {
                if input_paste_action.read(cx).is_composing() {
                    return;
                }
                if shell.handle_composer_paste(&lane_paste_action, session_key, window, cx) {
                    cx.stop_propagation();
                }
            },
        ))
        .capture_key_down(cx.listener(move |shell, ev: &KeyDownEvent, window, cx| {
            if input_paste_key.read(cx).is_composing() {
                return;
            }
            // Tab / Esc は CreoTextarea に bind が無いので key_down で受ける（修飾キー無しのみ）。
            if shell.chat_ui.voice_phase == VoiceUiPhase::Idle
                && !ev.keystroke.modifiers.modified()
                && match ev.keystroke.key.as_str() {
                    "tab" => {
                        shell.at_mention_accept(&lane_paste_key, session_key, None, window, cx)
                    }
                    "escape" => shell.at_mention_dismiss(&lane_paste_key, session_key),
                    _ => false,
                }
            {
                cx.notify();
                cx.stop_propagation();
                return;
            }
            if shell.chat_ui.voice_phase == VoiceUiPhase::Idle
                && !ev.keystroke.modifiers.modified()
                && matches!(ev.keystroke.key.as_str(), "tab" | "escape")
                && shell
                    .slash_popup(&lane_paste_key, session_key, cx)
                    .is_some()
            {
                if ev.keystroke.key == "tab" {
                    shell.slash_accept(&lane_paste_key, session_key, None, window, cx);
                } else {
                    let text = input_paste_key.read(cx).text().to_string();
                    if let Some(q) = slash_query(&text) {
                        shell.chat_ui.slash_dismiss(&lane_paste_key, session_key, q);
                    }
                    cx.notify();
                }
                cx.stop_propagation();
                return;
            }
            if is_paste_keystroke(&ev.keystroke, cfg!(target_os = "macos")) {
                if shell.handle_composer_paste(&lane_paste_key, session_key, window, cx) {
                    cx.stop_propagation();
                }
                return;
            }
            if is_queue_submit_keystroke(&ev.keystroke)
                && shell.chat_ui.voice_phase == VoiceUiPhase::Idle
                && input_paste_key.read(cx).can_submit()
            {
                cx.stop_propagation();
                let text = input_paste_key.read(cx).text().to_string();
                shell.submit_chat_prompt_for(
                    &lane_paste_key,
                    session_key,
                    text,
                    SubmitIntent::QueueAfterTurn,
                    window,
                    cx,
                );
            }
        }))
        .child(
            div()
                .mx(logical_px(
                    -super::composer_input::COMPOSER_TEXTAREA_BLEED_X_PX,
                ))
                .my(logical_px(
                    -super::composer_input::COMPOSER_TEXTAREA_BLEED_Y_PX,
                ))
                .child(chat_input.clone()),
        );

    // Pattern B の一体型デッキ: 外枠は 1 本だけで、入力欄にフォーカスがある間だけ点灯する
    let input_focused = chat_input.read(cx).focus_handle(cx).is_focused(window);
    let deck_border = if input_focused {
        to_rgba(theme.focus_ring_color)
    } else {
        to_rgba(theme.surface_border)
    };
    let deck = div()
        .w_full()
        .flex()
        .flex_col()
        .rounded(logical_px(tokens::RADIUS_S))
        .bg(to_rgba(theme.surface_bg_base))
        .border_1()
        .border_color(deck_border)
        .when(caps.any() && !is_transcribing, |deck| {
            let lane = lane.to_string();
            let highlight = to_rgba(theme.focus_ring_color);
            deck.drag_over::<ExternalPaths>(move |style, _, _, _| style.border_color(highlight))
                .on_drop(
                    cx.listener(move |shell, paths: &ExternalPaths, _window, cx| {
                        shell.drop_chat_attachments(lane.clone(), session_key, paths, cx);
                    }),
                )
        })
        .child(input_wrapper)
        .child(
            div()
                .w_full()
                .h(logical_px(1.0))
                .bg(to_rgba(theme.surface_border_subtle)),
        )
        .child(action_row);

    wrapper.child(deck).into_any_element()
}

/// 入力欄へフォーカスを戻す（ボタンを押した後も入力を続ける操作用）。
fn refocus_composer_input(input: &Entity<CreoTextarea>, window: &mut Window, cx: &mut App) {
    let focus_handle = input.read(cx).focus_handle(cx);
    window.focus(&focus_handle, cx);
}

/// 送信系ボタン（送信・応答後に送信・今すぐ送信）の click。IME 変換中など送れない時は何もしない。
fn composer_submit_listener(
    chat_input: &Entity<CreoTextarea>,
    lane: &str,
    session_key: u32,
    intent: SubmitIntent,
    cx: &Context<VpShell>,
) -> impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static {
    let input = chat_input.clone();
    let lane = lane.to_string();
    cx.listener(move |shell, _ev: &gpui::ClickEvent, window, cx| {
        if !input.read(cx).can_submit() {
            return;
        }
        let text = input.read(cx).text().to_string();
        shell.submit_chat_prompt_for(&lane, session_key, text, intent, window, cx);
    })
}

/// 入力欄の最大行数を window の高さ（約 50%）に合わせる。値が変わった時・入力欄が作り直された時だけ掛け直す
/// （毎 frame 掛けると使い捨ての focus handle を作り続けるため）。
fn sync_composer_max_rows(
    shell: &mut VpShell,
    lane: &str,
    session_key: u32,
    chat_input: &Entity<CreoTextarea>,
    window: &Window,
    cx: &mut Context<VpShell>,
) {
    use super::composer_input::{
        COMPOSER_DECK_CHROME_BUDGET_PX, COMPOSER_LINE_HEIGHT_PX, apply_composer_rows,
        compute_composer_max_rows,
    };
    let rows = compute_composer_max_rows(
        f32::from(window.viewport_size().height),
        COMPOSER_LINE_HEIGHT_PX,
        COMPOSER_DECK_CHROME_BUDGET_PX,
    );
    let next = (chat_input.entity_id(), rows);
    let key = (lane.to_string(), session_key);
    if shell.chat_ui.composer_max_rows.get(&key) != Some(&next) {
        apply_composer_rows(chat_input, rows, cx);
        shell.chat_ui.composer_max_rows.insert(key, next);
    }
}

// ---------------------------------------------------------------------------
// VpShell Chat Actions (co-located to keep `ui/mod.rs` edits minimal)
// ---------------------------------------------------------------------------

impl VpShell {
    /// active lane と、その UI の focus（Workspace が強調しているペイン）の session。
    pub(crate) fn active_lane_and_session(&self) -> Option<(String, u32)> {
        let lane = self.ui.sidebar_state.active_lane_address.clone()?;
        let session = self
            .ui
            .sidebar_state
            .lanes_by_repo
            .values()
            .flatten()
            .find(|l| l.address.key() == lane)
            .map_or(1, |l| {
                crate::ui::workspace::ui_focus_for_lane(&self.ui_focused_session, l)
            });
        Some((lane, session))
    }

    /// session が受け付ける添付（表示側の `AttachCaps::of(session_entry)` と同じ元から引く）。
    pub(super) fn session_attach_caps(&self, lane: &str, session: u32) -> AttachCaps {
        AttachCaps::of(self.session_entry(lane, session))
    }

    fn session_entry(&self, lane: &str, session: u32) -> Option<&LaneSessionEntryWire> {
        self.ui
            .sidebar_state
            .lanes_by_repo
            .values()
            .flatten()
            .find(|l| l.address.key() == lane)
            .and_then(|l| l.sessions.as_ref())
            .and_then(|reg| reg.sessions.iter().find(|s| s.key == session))
    }

    pub(crate) fn session_agent(&self, lane: &str, session: u32) -> String {
        self.session_entry(lane, session)
            .map(|s| s.agent.clone())
            .unwrap_or_default()
    }

    /// 表示用（Agent バッジ）の session の agent。[`Self::session_agent`] と違い、session の agent が空・
    /// 未到着なら lane の agent に倒す。Composer の dispatch は表示側（`render_composer`）と同じ生の値で
    /// 判定するので、こちらを dispatch に使ってはいけない（表示と送信がずれる）。
    pub(crate) fn session_display_agent(&self, lane: &str, session: u32) -> String {
        self.ui
            .sidebar_state
            .lanes_by_repo
            .values()
            .flatten()
            .find(|l| l.address.key() == lane)
            .map(|l| crate::ui::lanes_panel::resolve_lane_session_agent(l, session).to_string())
            .unwrap_or_default()
    }

    /// Chat の Agent バッジに渡す model 名（モデル名優先のブランド色アイコン用）。live の会話
    /// （`header_model` / `codex_config`）→ session の ACP options → 保存済み settings の順に見る。
    pub(crate) fn session_display_model(
        &self,
        lane: &str,
        session: u32,
        chat: &ChatState,
    ) -> Option<String> {
        let lane_info = self
            .ui
            .sidebar_state
            .lanes_by_repo
            .values()
            .flatten()
            .find(|l| l.address.key() == lane);
        let entry = lane_info
            .and_then(|l| l.sessions.as_ref())
            .and_then(|reg| reg.sessions.iter().find(|s| s.key == session));
        let agent = lane_info
            .map(|l| crate::ui::lanes_panel::resolve_lane_session_agent(l, session))
            .filter(|a| !a.is_empty());
        crate::ui::lanes_panel::resolve_session_model_label(agent, entry, Some(chat))
    }

    /// Slash 補完のフォールバック候補（Skills スキャン結果）。Rrail Skills タブが同じペイン・agent を
    /// 既にスキャン済みならそれを使い、無ければ Chat 側のキャッシュを見る。
    fn slash_fallback_snapshot(
        &self,
        lane: &str,
        session: u32,
        agent: &str,
    ) -> Option<&crate::ui::agent_skills::AgentSkillsSnapshot> {
        let rrail = self
            .rrail_ui
            .skills_target
            .as_ref()
            .filter(|t| t.lane_addr == lane && t.session_key == session && t.agent == agent)
            .and(self.rrail_ui.skills_snapshot.as_ref());
        rrail.or_else(|| {
            self.chat_ui
                .slash_fallback
                .get(&(lane.to_string(), session))
                .and_then(|c| c.snapshot_for(agent))
        })
    }

    /// `(lane, session)` の Slash 補完ポップアップ（閉じていれば `None`）。
    pub(crate) fn slash_popup(&self, lane: &str, session: u32, cx: &App) -> Option<SlashPopup> {
        let text = self.chat_input_text(lane, session, cx);
        slash_query(&text)?;
        let chat = self
            .ui
            .chat_models
            .get(lane)
            .and_then(|sessions| sessions.get(&session));
        let agent = self.session_display_agent(lane, session);
        // live が空なら候補そのもの、live があれば説明の補助として使う（候補は増やさない）。
        let fallback = self.slash_fallback_snapshot(lane, session, &agent);
        let key = (lane.to_string(), session);
        let engine_commands = self
            .chat_ui
            .engine_commands
            .get(&key)
            .filter(|_| agent == "claude")
            .map_or(&[][..], Vec::as_slice);
        compute_slash_popup(
            &text,
            engine_commands,
            chat,
            self.chat_ui.slash_panes.get(&key),
            fallback,
        )
    }

    /// composer の文字列が変わって絞り込み語が変わった時に呼ぶ（`chat_input_for` の observe から）。
    pub(crate) fn on_chat_slash_query_changed(
        &mut self,
        lane: &str,
        session: u32,
        query: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        self.chat_ui.slash_query_changed(lane, session, query);
        match query {
            None => {}
            // 開いた時に取り直す。続きの打鍵では、まだ取れていない時だけ。
            Some(q) if self.session_display_agent(lane, session) == "claude" => {
                let key = (lane.to_string(), session);
                if q.is_empty() || !self.chat_ui.engine_commands.contains_key(&key) {
                    self.refresh_engine_commands(lane, session, cx);
                }
            }
            Some(_) => self.ensure_slash_fallback_scan(lane, session, cx),
        }
    }

    /// live の slash 候補が無い engine のために、Skills スキャンを 1 回だけ裏で起こす。
    /// `discover_agent_skills` は同期 FS スキャンなので UI スレッドでは呼ばない（spawn_blocking）。
    pub(super) fn ensure_slash_fallback_scan(
        &mut self,
        lane: &str,
        session: u32,
        cx: &mut Context<Self>,
    ) {
        let live = self
            .ui
            .chat_models
            .get(lane)
            .and_then(|sessions| sessions.get(&session))
            .map(|c| c.slash_commands.clone())
            .unwrap_or_default();
        let agent = self.session_display_agent(lane, session);
        let key = (lane.to_string(), session);
        if !needs_fallback_scan(&live, true, &agent, self.chat_ui.slash_fallback.get(&key)) {
            return;
        }
        if self
            .slash_fallback_snapshot(lane, session, &agent)
            .is_some()
        {
            return;
        }
        let repo_cwd = self
            .ui
            .sidebar_state
            .lanes_by_repo
            .iter()
            .find_map(|(repo_path, lanes)| {
                let l = lanes.iter().find(|l| l.address.key() == lane)?;
                let cwd = if l.cwd.trim().is_empty() {
                    repo_path.trim()
                } else {
                    l.cwd.trim()
                };
                (!cwd.is_empty()).then(|| PathBuf::from(cwd))
            });
        let ctx = crate::ui::agent_skills::SkillDiscoveryContext {
            agent: agent.clone(),
            repo_cwd,
            live_slash_commands: Vec::new(),
            live_command_docs: HashMap::new(),
        };
        self.chat_ui.slash_fallback.insert(
            key.clone(),
            SlashFallbackCache::Scanning {
                agent: agent.clone(),
            },
        );
        let rt = self.runtime.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            let result = rt
                .spawn_blocking(move || crate::ui::agent_skills::discover_agent_skills(&ctx))
                .await;
            let _ = this.update(cx, |shell, cx| {
                // スキャン中に agent が変わった / session が消えた結果は捨てる。
                let still_ours = shell.chat_ui.slash_fallback.get(&key).is_some_and(
                    |c| matches!(c, SlashFallbackCache::Scanning { agent: a } if *a == agent),
                );
                if !still_ours {
                    return;
                }
                match result {
                    Ok(snapshot) => {
                        shell
                            .chat_ui
                            .slash_fallback
                            .insert(key, SlashFallbackCache::Ready { agent, snapshot });
                    }
                    Err(_) => {
                        shell.chat_ui.slash_fallback.remove(&key);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 候補を確定して入力欄を `/<name> ` にする（`index` 省略時は選択行）。確定したら `true`。
    pub(crate) fn slash_accept(
        &mut self,
        lane: &str,
        session: u32,
        index: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(popup) = self.slash_popup(lane, session, cx) else {
            return false;
        };
        let pick = match index {
            Some(i) => popup.visible().get(i),
            None => popup.picked(),
        };
        let Some(pick) = pick else {
            return false;
        };
        let Some(input) = self.chat_inputs.get(&(lane.to_string(), session)).cloned() else {
            return false;
        };
        let next = apply_completion(&pick.name);
        input.update(cx, |ta, cx| ta.set_text(next, window, cx));
        let focus_handle = input.focus_handle(cx);
        window.focus(&focus_handle, cx);
        cx.notify();
        true
    }

    pub(crate) fn handle_composer_paste(
        &mut self,
        lane: &str,
        session: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(item) = cx.read_from_clipboard() else {
            return false;
        };
        let caps = self.session_attach_caps(lane, session);
        let existing_count = self.chat_ui.attached_images_for(lane, session).len();
        let extraction =
            extract_clipboard_paste(&item, self.chat_ui.next_image_id, existing_count, &caps);
        if !extraction.should_stop_propagation {
            return false;
        }
        let refused = self
            .chat_ui
            .add_attachments(lane, session, &caps, extraction.images);
        let final_error = join_errors(extraction.error, refused);
        self.chat_ui
            .set_attachment_error(lane, session, final_error);
        if let Some(text) = extraction.text_to_insert {
            self.chat_input_for(lane, session, cx)
                .update(cx, |textarea, cx| {
                    textarea.replace_text_in_range(None, &text, window, cx);
                });
        }
        cx.notify();
        true
    }

    /// `(lane, session)` の composer から送る。送信先は必ず呼び出し側が明示する
    /// （並列表示では focused 以外の Chat ペインからも送るので、active session に頼らない）。
    pub(crate) fn submit_chat_prompt_for(
        &mut self,
        lane: &str,
        session: u32,
        prompt: String,
        intent: SubmitIntent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let lane = lane.to_string();
        let trimmed = prompt.trim().to_string();
        if trimmed.is_empty() {
            if !self.chat_ui.attached_images_for(&lane, session).is_empty() {
                self.chat_ui.set_attachment_error(
                    &lane,
                    session,
                    Some("添付とあわせてメッセージを入力してください".to_string()),
                );
                cx.notify();
            }
            return;
        }

        // `/rename` は VP の組み込み。engine へは送らず session 名を変える（画像添付時は通常送信）。
        if self.chat_ui.attached_images_for(&lane, session).is_empty()
            && let Some(title) = parse_rename_command(&trimmed)
        {
            self.chat_input_for(&lane, session, cx)
                .update(cx, |input, cx| {
                    input.set_text("", window, cx);
                });
            self.set_session_title(lane, Some(session), title, cx);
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

        self.chat_input_for(&lane, session, cx)
            .update(cx, |input, cx| {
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
                self.request_chat_scroll_to_bottom(&lane, session);
                let client_id = self.next_chat_request_id("codex-in");
                let action =
                    build_codex_queue_steer_payload(&trimmed, &turn_id, &client_id, images_json);
                let image_count = attached_images.len();
                let sent = self.send_codex_input_with_draft(
                    lane.clone(),
                    session,
                    thread_id,
                    action,
                    Some((trimmed.clone(), attached_images.clone())),
                    cx,
                );
                if sent.is_some() {
                    if let Some(st) = self
                        .ui
                        .chat_models
                        .get_mut(&lane)
                        .and_then(|m| m.get_mut(&session))
                    {
                        st.ensure_thumb_cache_bound(&self.chat_ui.thumb_cache, &lane, session);
                    }
                    let thumbnails = self.record_attached_images_to_cache(
                        &lane,
                        session,
                        &client_id,
                        &trimmed,
                        &attached_images,
                    );
                    if let Some(st) = self
                        .ui
                        .chat_models
                        .get_mut(&lane)
                        .and_then(|m| m.get_mut(&session))
                    {
                        st.register_pending_client_thumbnails(
                            client_id,
                            &trimmed,
                            image_count,
                            thumbnails,
                        );
                    }
                }
            }
            ComposerDispatch::CodexQueueAdd { thread_id } => {
                let client_id = self.next_chat_request_id("codex-in");
                let action = build_codex_queue_add_payload(&trimmed, &client_id, images_json);
                let image_count = attached_images.len();
                let sent = self.send_codex_input_with_draft(
                    lane.clone(),
                    session,
                    thread_id,
                    action,
                    Some((trimmed.clone(), attached_images.clone())),
                    cx,
                );
                if sent.is_some()
                    && let Some(st) = self
                        .ui
                        .chat_models
                        .get_mut(&lane)
                        .and_then(|m| m.get_mut(&session))
                {
                    st.ensure_thumb_cache_bound(&self.chat_ui.thumb_cache, &lane, session);
                    let thumb_pngs: Vec<Option<Arc<[u8]>>> = attached_images
                        .iter()
                        .map(|img| img.thumb_png.clone())
                        .collect();
                    let thumbnails: Vec<Arc<gpui::Image>> = attached_images
                        .iter()
                        .filter_map(|img| img.thumbnail().cloned())
                        .collect();
                    st.enqueue_codex_submission_thumbnails(
                        client_id,
                        &trimmed,
                        image_count,
                        thumb_pngs,
                        thumbnails,
                    );
                }
            }
            ComposerDispatch::SubmitNow => {
                self.request_chat_scroll_to_bottom(&lane, session);
                if let Some(st) = self
                    .ui
                    .chat_models
                    .get_mut(&lane)
                    .and_then(|m| m.get_mut(&session))
                {
                    st.ensure_thumb_cache_bound(&self.chat_ui.thumb_cache, &lane, session);
                    if has_failed_submission {
                        st.submission = None;
                    }
                }
                let request_id = self.next_submission_id(&lane, session, "gpui-req");
                let thumbnails = self.record_attached_images_to_cache(
                    &lane,
                    session,
                    &request_id,
                    &trimmed,
                    &attached_images,
                );
                crate::app::dispatch_window_event(
                    crate::events::AppEvent::ConversationSubmit {
                        request_id: request_id.clone(),
                        lane: lane.clone(),
                        prompt: trimmed,
                        session: Some(session),
                        images: images_json,
                    },
                    &mut self.ui,
                    &self.runtime,
                );
                if let Some(st) = self
                    .ui
                    .chat_models
                    .get_mut(&lane)
                    .and_then(|m| m.get_mut(&session))
                {
                    st.ensure_thumb_cache_bound(&self.chat_ui.thumb_cache, &lane, session);
                    st.set_submission_thumbnails(&request_id, thumbnails);
                }
                cx.notify();
            }
        }
    }

    /// 送る発話の id。Claude には UUID を渡し、手元の発話と CLI の発話を同じ id で指す。
    fn next_submission_id(&self, lane: &str, session: u32, prefix: &str) -> String {
        if self.session_display_agent(lane, session) == "claude" {
            uuid::Uuid::new_v4().to_string()
        } else {
            self.next_chat_request_id(prefix)
        }
    }

    fn record_attached_images_to_cache(
        &mut self,
        lane: &str,
        session: u32,
        client_id: &str,
        text: &str,
        attached: &[AttachedImage],
    ) -> Vec<Arc<gpui::Image>> {
        if attached.is_empty() {
            return Vec::new();
        }
        let thumb_pngs: Vec<Option<Arc<[u8]>>> =
            attached.iter().map(|img| img.thumb_png.clone()).collect();
        self.chat_ui.thumb_cache.record_submission(
            lane,
            session,
            Some(client_id),
            text,
            attached.len(),
            &thumb_pngs,
        );
        let mut thumbs = Vec::with_capacity(attached.len());
        for img in attached {
            let Some(thumb) = img.thumbnail().cloned() else {
                continue;
            };
            // タイルを拡大した時に元画像で見られるよう、サムネイルの Arc に結びつけて覚える
            if let Some(original) = super::media_view::original_image_from_attachment(img) {
                self.chat_ui
                    .original_images
                    .remember(Arc::clone(&thumb), original);
            }
            thumbs.push(thumb);
        }
        thumbs
    }

    pub(crate) fn flush_pending_followups(&mut self) {
        let mut ready_to_send: Vec<(String, u32, PendingFollowup)> = Vec::new();
        for (lane, sessions) in &mut self.ui.chat_models {
            for (&session, state) in sessions.iter_mut() {
                state.ensure_thumb_cache_bound(&self.chat_ui.thumb_cache, lane, session);
                if let Some(followup) = state.take_ready_followup() {
                    ready_to_send.push((lane.clone(), session, followup));
                }
            }
        }
        for (lane, session, followup) in ready_to_send {
            // 送った follow-up のペインだけ最下部へ戻す（ペインごとの状態なので他のペインは動かない）
            self.request_chat_scroll_to_bottom(&lane, session);
            let images: Vec<serde_json::Value> = followup
                .images
                .iter()
                .map(AttachedImage::to_wire_json)
                .collect();
            let request_id = self.next_submission_id(&lane, session, "gpui-followup");
            let thumbnails = self.record_attached_images_to_cache(
                &lane,
                session,
                &request_id,
                &followup.text,
                &followup.images,
            );
            crate::app::dispatch_window_event(
                crate::events::AppEvent::ConversationSubmit {
                    request_id: request_id.clone(),
                    lane: lane.clone(),
                    prompt: followup.text,
                    session: Some(session),
                    images,
                },
                &mut self.ui,
                &self.runtime,
            );
            if let Some(st) = self
                .ui
                .chat_models
                .get_mut(&lane)
                .and_then(|m| m.get_mut(&session))
            {
                st.ensure_thumb_cache_bound(&self.chat_ui.thumb_cache, &lane, session);
                st.set_submission_thumbnails(&request_id, thumbnails);
            }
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

    pub(crate) fn pick_chat_attachments(
        &mut self,
        lane: String,
        session: u32,
        cx: &mut Context<Self>,
    ) {
        let caps = self.session_attach_caps(&lane, session);
        let picker = caps.clone();
        self.load_attachments(lane, session, caps, cx, move || {
            rfd::FileDialog::new()
                .set_title(picker.picker_title())
                .add_filter("Attachments", &picker.picker_extensions())
                .pick_files()
                .unwrap_or_default()
        });
    }

    /// Composer に落としたファイルを添付する。
    fn drop_chat_attachments(
        &mut self,
        lane: String,
        session: u32,
        paths: &ExternalPaths,
        cx: &mut Context<Self>,
    ) {
        let caps = self.session_attach_caps(&lane, session);
        let paths = paths.paths().to_vec();
        self.load_attachments(lane, session, caps, cx, move || paths);
    }

    /// `paths` を blocking スレッドで求めて読み、Composer に足す。
    fn load_attachments(
        &self,
        lane: String,
        session: u32,
        caps: AttachCaps,
        cx: &Context<Self>,
        paths: impl FnOnce() -> Vec<PathBuf> + Send + 'static,
    ) {
        let (tx, rx) = async_channel::bounded::<Vec<Result<AttachedImage, String>>>(1);
        self.runtime.rt_handle.spawn_blocking(move || {
            let results = caps.read_all(&paths(), MAX_ATTACHED_IMAGES);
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
        let caps = self.session_attach_caps(lane, session);
        let mut read_error = None;
        let readable: Vec<_> = results
            .into_iter()
            .filter_map(|result| result.map_err(|err| read_error = Some(err)).ok())
            .collect();
        let refused = self.chat_ui.add_attachments(lane, session, &caps, readable);
        let last_error = join_errors(read_error, refused);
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
        let Some((lane, session, res)) = self.ui.last_voice_result.take() else {
            return;
        };
        self.chat_ui.voice_phase = VoiceUiPhase::Idle;
        match res {
            Ok(transcript) => {
                let text = transcript.trim();
                if !text.is_empty() {
                    self.chat_input_for(&lane, session, cx)
                        .update(cx, |textarea, cx| {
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

    /// Codex の対話要求（質問・権限・elicitation）の下書きを、その要求を出した session に書く。
    /// 宛先は request id から引くので、並列表示でキーボードや UI の focus が別のペインにあってもずれない。
    pub(crate) fn set_codex_draft(
        &mut self,
        request_id: &str,
        key: &str,
        value: String,
        cx: &mut Context<Self>,
    ) {
        if let Some((lane, session)) = codex_request_owner(&self.ui.chat_models, request_id)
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
            st.note_codex_queue_action(&action);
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

    pub(crate) fn fork_conversation(
        &mut self,
        lane: String,
        session: u32,
        message_id: Option<String>,
        to_lane: bool,
        cx: &mut Context<Self>,
    ) {
        self.chat_ui.fork_menu = None;
        crate::app::dispatch_window_event(
            crate::events::AppEvent::ConversationFork {
                lane,
                session,
                message_id,
                to_lane,
            },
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
        let restoring = self
            .ui
            .chat_models
            .get(lane)
            .and_then(|m| m.get(&session))
            .and_then(|st| st.submission.as_ref().map(|s| s.images.len()))
            .unwrap_or(0);
        if !self.chat_ui.may_restore(lane, session, restoring) {
            cx.notify();
            return;
        }
        let Some(failed) = self
            .ui
            .chat_models
            .get_mut(lane)
            .and_then(|m| m.get_mut(&session))
            .and_then(|st| st.take_failed_submission())
        else {
            return;
        };
        self.chat_input_for(lane, session, cx)
            .update(cx, |textarea, cx| {
                textarea.set_text(failed.text, window, cx);
            });
        let caps = self.session_attach_caps(lane, session);
        let images = failed
            .images
            .into_iter()
            .zip(self.chat_ui.next_image_id..)
            .map(|(img, id)| AttachedImage::from_wire_image(id, format!("image-{id}"), img));
        let error = self.chat_ui.add_attachments(lane, session, &caps, images);
        self.chat_ui.set_attachment_error(lane, session, error);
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
        let input = self.chat_input_for(lane, session, cx);
        let composer_has_draft = !input.read(cx).text().trim().is_empty()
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
        input.update(cx, |textarea, cx| {
            textarea.set_text(item.text, window, cx);
        });
        let caps = self.session_attach_caps(lane, session);
        let error = self
            .chat_ui
            .add_attachments(lane, session, &caps, item.images);
        self.chat_ui.set_attachment_error(lane, session, error);
        let focus_handle = input.read(cx).focus_handle(cx);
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
        let restoring = self
            .ui
            .chat_models
            .get(lane)
            .and_then(|m| m.get(&session))
            .and_then(|st| st.failed_codex_input.as_ref().map(|s| s.images.len()))
            .unwrap_or(0);
        if !self.chat_ui.may_restore(lane, session, restoring) {
            cx.notify();
            return;
        }
        let Some(failed) = self
            .ui
            .chat_models
            .get_mut(lane)
            .and_then(|m| m.get_mut(&session))
            .and_then(|st| st.take_failed_codex_input())
        else {
            return;
        };
        let input = self.chat_input_for(lane, session, cx);
        input.update(cx, |textarea, cx| {
            textarea.set_text(failed.text, window, cx);
        });
        let caps = self.session_attach_caps(lane, session);
        let error = self
            .chat_ui
            .add_attachments(lane, session, &caps, failed.images);
        self.chat_ui.set_attachment_error(lane, session, error);
        let focus_handle = input.read(cx).focus_handle(cx);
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

    // ── 長文の横溢れ防止: layout 契約 ──
    fn zero_min_width(s: &gpui::StyleRefinement) -> bool {
        s.min_size.width == Some(gpui::px(0.).into())
    }
    fn full_width(s: &gpui::StyleRefinement) -> bool {
        s.size.width == Some(gpui::relative(1.).into())
    }

    #[test]
    fn bounded_block_constrains_width_and_clips_overflow() {
        let mut d = bounded_block(div());
        let s = d.style();
        assert!(full_width(s));
        assert!(zero_min_width(s));
        assert_eq!(s.overflow.x, Some(gpui::Overflow::Hidden));
        assert_eq!(s.overflow.y, None);
    }

    #[test]
    fn wrap_row_lets_children_shrink_and_top_aligns_wrapped_lines() {
        let mut d = wrap_row(div());
        let s = d.style();
        assert!(full_width(s));
        assert!(zero_min_width(s));
        assert_eq!(s.display, Some(gpui::Display::Flex));
        assert_eq!(s.flex_direction, Some(gpui::FlexDirection::Row));
        assert_eq!(s.align_items, Some(gpui::AlignItems::FlexStart));
    }

    #[test]
    fn wrap_row_sets_horizontal_direction_even_over_flex_col_bands() {
        let theme = creo_ui_gpui::CreoTheme::MINT_DARK;
        let mut quiet = wrap_row(flat_quiet_band());
        assert_eq!(quiet.style().flex_direction, Some(gpui::FlexDirection::Row));
        let mut fig = wrap_row(flat_figure(&theme, theme.semantic_error));
        assert_eq!(fig.style().flex_direction, Some(gpui::FlexDirection::Row));
    }

    #[test]
    fn wrap_text_slot_takes_remaining_width_and_can_shrink_below_content() {
        let mut d = wrap_text_slot(div());
        let s = d.style();
        assert_eq!(s.flex_grow, Some(1.));
        assert_eq!(s.flex_shrink, Some(1.));
        assert!(zero_min_width(s));
        // 折り返しを殺す nowrap を付けない（1 行ヘッダの truncate 契約とは別物）
        assert_ne!(s.text.white_space, Some(gpui::WhiteSpace::Nowrap));
    }

    #[test]
    fn header_pill_slot_does_not_shrink_but_caps_very_long_headers() {
        let mut d = header_pill_slot(div());
        let s = d.style();
        assert_eq!(s.flex_shrink, Some(0.));
        assert_eq!(s.max_size.width, Some(gpui::relative(0.4).into()));
        assert!(zero_min_width(s));
        assert_eq!(s.overflow.x, Some(gpui::Overflow::Hidden));
        assert_eq!(s.overflow.y, None);
    }

    #[test]
    fn session_agent_for_new_session_resolves_only_known_sessions() {
        let lane: crate::daemon_wire::LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"kind": "lead", "repo": "vp", "name": "lead"},
            "agent": "claude",
            "sessions": {"root": 1, "focused": 1, "sessions": [
                {"key": 1, "agent": "claude"},
                {"key": 2, "agent": "agy"},
                {"key": 3}
            ]}
        }))
        .expect("lane");
        let addr = lane.address.key();
        let mut state = crate::pane::SidebarState::default();
        state.lanes_by_repo.insert("/repos/vp".into(), vec![lane]);

        let resolve = |lane: &str, key| session_agent_for_new_session(&state, lane, key);
        assert_eq!(resolve(&addr, 2).as_deref(), Some("agy"));
        assert_eq!(resolve(&addr, 3), None, "agent が空");
        assert_eq!(resolve(&addr, 9), None, "session なし");
        assert_eq!(resolve("vp/lane/none", 2), None, "lane なし");
    }

    #[test]
    fn fixed_slot_never_shrinks_so_buttons_stay_on_screen() {
        let mut d = fixed_slot(div());
        assert_eq!(d.style().flex_shrink, Some(0.));
    }

    #[test]
    fn wrapping_banner_is_bounded_row_with_tone_colors() {
        let theme = creo_ui_gpui::CreoTheme::MINT_DARK;
        for (tone, bg) in [
            (BannerTone::Info, theme.semantic_info_subtle),
            (BannerTone::Error, theme.semantic_error_subtle),
        ] {
            let mut d = wrapping_banner(tone, "長い長いエラー文", &theme);
            let s = d.style();
            assert!(full_width(s));
            assert!(zero_min_width(s));
            assert_eq!(s.overflow.x, Some(gpui::Overflow::Hidden));
            assert_eq!(s.overflow.y, None);
            assert_eq!(s.align_items, Some(gpui::AlignItems::FlexStart));
            assert_eq!(
                s.background,
                Some(gpui::Fill::from(to_rgba(bg))),
                "{tone:?} の背景はテーマの subtle トークン"
            );
        }
    }

    #[test]
    fn banner_tone_text_colors_come_from_theme_tokens() {
        let theme = creo_ui_gpui::CreoTheme::MINT_DARK;
        assert_eq!(
            banner_colors(BannerTone::Info, &theme),
            (
                to_rgba(theme.semantic_info_subtle),
                to_rgba(theme.semantic_info_text)
            )
        );
        assert_eq!(
            banner_colors(BannerTone::Error, &theme),
            (
                to_rgba(theme.semantic_error_subtle),
                to_rgba(theme.semantic_error_text)
            )
        );
    }

    #[test]
    fn wrapping_choice_button_is_width_bounded_and_mirrors_secondary_colors() {
        let theme = creo_ui_gpui::CreoTheme::MINT_DARK;
        let mut off = wrapping_choice_button("c-off", "とても長い選択肢 — 説明", false, &theme);
        let s = off.style();
        assert_eq!(s.max_size.width, Some(gpui::relative(1.).into()));
        assert!(zero_min_width(s));
        assert_eq!(
            s.background,
            Some(gpui::Fill::from(to_rgba(theme.surface_surface)))
        );
        let mut on = wrapping_choice_button("c-on", "選択済み", true, &theme);
        assert_eq!(
            on.style().background,
            Some(gpui::Fill::from(to_rgba(theme.brand_primary_subtle)))
        );
    }

    // ── フラット・ストリーム: layout 契約（外側ガター 0・12px インセット統一・枠なし） ──
    fn pad_left(s: &gpui::StyleRefinement) -> Option<gpui::DefiniteLength> {
        s.padding.left
    }
    fn px_len(v: f32) -> Option<gpui::DefiniteLength> {
        Some(gpui::px(v).into())
    }
    fn border_left(s: &gpui::StyleRefinement) -> Option<gpui::AbsoluteLength> {
        s.border_widths.left
    }
    fn no_rounding_or_box_border(s: &gpui::StyleRefinement) -> bool {
        s.corner_radii.top_left.is_none()
            && s.corner_radii.top_right.is_none()
            && s.corner_radii.bottom_left.is_none()
            && s.corner_radii.bottom_right.is_none()
            && s.border_widths.right.is_none()
    }

    #[test]
    fn chat_timeline_has_no_outer_gutter_and_content_inset_is_12px() {
        // 外側ガターは撤去済み（各要素が自分で 12px を持つ）。縦の 1 本線は 12px に揃える
        assert_eq!(std::hint::black_box(CHAT_CONTENT_PAD_X_PX), 12.0);
        assert_eq!(std::hint::black_box(CHAT_TIMELINE_PAD_TOP_PX), 0.0);
        assert!(std::hint::black_box(CHAT_TIMELINE_PAD_BOTTOM_PX) > 0.0);
    }

    #[test]
    fn timeline_inner_has_zero_side_gutter_and_zero_gap_so_items_reach_edges() {
        let mut d = timeline_inner();
        let s = d.style();
        assert!(full_width(s));
        assert_eq!(s.overflow.y, None);
        assert_eq!(s.padding.left, None);
        assert_eq!(s.padding.right, None);
        assert_eq!(s.gap.height, None);
        assert_eq!(s.padding.top, px_len(CHAT_TIMELINE_PAD_TOP_PX));
        assert_eq!(s.padding.bottom, px_len(CHAT_TIMELINE_PAD_BOTTOM_PX));
    }

    #[test]
    fn flat_trunk_has_no_card_chrome_and_flows_on_base_surface() {
        let theme = creo_ui_gpui::CreoTheme::MINT_DARK;
        let mut d = flat_trunk(&theme);
        let s = d.style();
        assert!(full_width(s));
        assert!(zero_min_width(s));
        assert_eq!(s.overflow.x, Some(gpui::Overflow::Hidden));
        assert_eq!(s.overflow.y, None);
        assert_eq!(pad_left(s), px_len(CHAT_CONTENT_PAD_X_PX));
        assert_eq!(s.padding.right, px_len(CHAT_CONTENT_PAD_X_PX));
        assert_eq!(
            s.background,
            Some(gpui::Fill::from(to_rgba(theme.surface_bg_base)))
        );
        assert!(no_rounding_or_box_border(s));
        assert_eq!(border_left(s), None);
    }

    #[test]
    fn flat_user_band_reaches_edges_with_left_accent_and_aligned_text() {
        let theme = creo_ui_gpui::CreoTheme::MINT_DARK;
        let mut d = flat_user_band(&theme);
        let s = d.style();
        assert!(full_width(s));
        assert_eq!(s.overflow.y, None);
        assert_eq!(
            s.background,
            Some(gpui::Fill::from(to_rgba(theme.surface_bg_subtle)))
        );
        assert_eq!(s.border_color, Some(to_rgba(theme.brand_primary).into()));
        assert_eq!(border_left(s), Some(gpui::px(CHAT_ACCENT_W_PX).into()));
        // アクセント線の幅ぶん詰めて、テキスト開始は 12px の縦ラインに乗る
        assert_eq!(
            pad_left(s),
            px_len(CHAT_CONTENT_PAD_X_PX - CHAT_ACCENT_W_PX)
        );
        assert!(no_rounding_or_box_border(s));
    }

    #[test]
    fn flat_work_header_is_quiet_row_with_12px_inset_and_no_chrome() {
        let mut d = flat_work_header();
        let s = d.style();
        assert!(full_width(s));
        assert_eq!(s.overflow.y, None);
        assert_eq!(pad_left(s), px_len(CHAT_CONTENT_PAD_X_PX));
        assert_eq!(s.padding.right, px_len(CHAT_CONTENT_PAD_X_PX));
        assert_eq!(s.background, None);
        assert!(no_rounding_or_box_border(s));
    }

    #[test]
    fn flat_work_detail_is_guide_line_plus_indent_not_a_nested_box() {
        let theme = creo_ui_gpui::CreoTheme::MINT_DARK;
        let mut grp = flat_work_group(&theme);
        let gs = grp.style();
        assert_eq!(gs.size.width, None);
        assert!(zero_min_width(gs));
        assert_eq!(gs.overflow.x, Some(gpui::Overflow::Hidden));
        assert_eq!(gs.overflow.y, None);
        assert_eq!(gs.margin.left, Some(gpui::px(CHAT_CONTENT_PAD_X_PX).into()));
        assert_eq!(pad_left(gs), px_len(tokens::SPACING_S));
        assert_eq!(gs.padding.right, None);
        assert_eq!(border_left(gs), Some(gpui::px(CHAT_ACCENT_W_PX).into()));

        let mut d = flat_work_detail(&theme);
        let s = d.style();
        // ml(12px) と w_full(100%) を同時に持つと右へ 12px 溢れるため、幅は auto（flex_col で残り幅に stretch）
        assert_eq!(s.size.width, None);
        assert!(zero_min_width(s));
        assert_eq!(s.overflow.x, Some(gpui::Overflow::Hidden));
        assert_eq!(s.overflow.y, None);
        // 左の縦ガイド線 1 本 + インデント（12px 内側へ、線の右に 8px）、右端も 12px インセット
        assert_eq!(s.margin.left, Some(gpui::px(CHAT_CONTENT_PAD_X_PX).into()));
        assert_eq!(pad_left(s), px_len(tokens::SPACING_S));
        assert_eq!(s.padding.right, px_len(CHAT_CONTENT_PAD_X_PX));
        assert_eq!(border_left(s), Some(gpui::px(CHAT_ACCENT_W_PX).into()));
        assert_eq!(
            s.border_color,
            Some(to_rgba(theme.surface_border_subtle).into())
        );
        assert_eq!(s.background, None);
        assert!(no_rounding_or_box_border(s));
    }

    #[test]
    fn codex_dock_outer_has_no_side_gutter_so_unmatched_figures_reach_edges() {
        let theme = creo_ui_gpui::CreoTheme::MINT_DARK;
        let mut d = codex_dock_outer();
        let s = d.style();
        assert!(full_width(s));
        assert_eq!(s.overflow.y, None);
        assert_eq!(s.padding.left, None);
        assert_eq!(s.padding.right, None);

        let mut band = codex_dock_band(&theme);
        let bs = band.style();
        assert!(full_width(bs));
        assert_eq!(bs.overflow.y, None);
        assert_eq!(pad_left(bs), px_len(CHAT_CONTENT_PAD_X_PX));
        assert_eq!(bs.padding.right, px_len(CHAT_CONTENT_PAD_X_PX));
    }

    #[test]
    fn flat_figure_is_edge_reaching_with_hairlines_and_12px_inset() {
        let theme = creo_ui_gpui::CreoTheme::MINT_DARK;
        for accent in [
            theme.brand_primary,
            theme.semantic_warning,
            theme.semantic_error,
        ] {
            let mut d = flat_figure(&theme, accent);
            let s = d.style();
            assert!(full_width(s));
            assert!(zero_min_width(s));
            assert_eq!(s.overflow.x, Some(gpui::Overflow::Hidden));
            assert_eq!(s.overflow.y, None);
            assert_eq!(
                s.background,
                Some(gpui::Fill::from(to_rgba(theme.surface_bg_emphasis)))
            );
            assert_eq!(s.border_widths.top, Some(gpui::px(1.).into()));
            assert_eq!(s.border_widths.bottom, Some(gpui::px(1.).into()));
            assert_eq!(s.border_widths.left, None);
            assert_eq!(pad_left(s), px_len(CHAT_CONTENT_PAD_X_PX));
            assert_eq!(s.padding.right, px_len(CHAT_CONTENT_PAD_X_PX));
            assert!(no_rounding_or_box_border(s));
        }
    }

    #[test]
    fn accent_bar_is_2px_semantic_line_pinned_to_left_edge() {
        let theme = creo_ui_gpui::CreoTheme::MINT_DARK;
        for accent in [
            theme.brand_primary,
            theme.semantic_warning,
            theme.semantic_error,
        ] {
            let mut d = accent_bar(accent);
            let s = d.style();
            assert_eq!(s.position, Some(gpui::Position::Absolute));
            assert_eq!(s.size.width, Some(gpui::px(CHAT_ACCENT_W_PX).into()));
            // 親の左端・上端・下端に貼り付く
            assert_eq!(s.inset.left, Some(gpui::px(0.).into()));
            assert_eq!(s.inset.top, Some(gpui::px(0.).into()));
            assert_eq!(s.inset.bottom, Some(gpui::px(0.).into()));
            assert_eq!(s.background, Some(gpui::Fill::from(to_rgba(accent))));
        }
    }

    #[test]
    fn flat_quiet_band_is_quiet_band_with_12px_inset() {
        let mut d = flat_quiet_band();
        let s = d.style();
        assert!(full_width(s));
        assert_eq!(s.overflow.y, None);
        assert_eq!(pad_left(s), px_len(CHAT_CONTENT_PAD_X_PX));
        assert_eq!(s.padding.right, px_len(CHAT_CONTENT_PAD_X_PX));
        assert!(no_rounding_or_box_border(s));
    }

    #[test]
    fn voice_ui_phase_defaults_to_idle() {
        assert_eq!(VoiceUiPhase::default(), VoiceUiPhase::Idle);
    }

    #[test]
    fn chat_ui_state_defaults_plan_open_and_empty_attachments() {
        let st = ChatUiState::default();
        assert!(st.plan_collapsed.is_empty());
        assert!(st.engine_strip_open.is_none());
        assert!(st.attached_images_by_session.is_empty());
        assert!(st.attachment_errors_by_session.is_empty());
        assert!(!st.new_pane_menu_open);
        assert!(st.scroll_states_are_empty_for_test());
    }

    /// 貼り付け・選択・ドロップ・復元のどの経路も、同じ上限を通る。
    #[test]
    fn add_attachments_enforces_total_and_count_and_reports_what_was_left_out() {
        const MIB: usize = 1024 * 1024;
        let caps = AttachCaps {
            images: true,
            files: Some(crate::daemon_wire::AttachmentSupportWire {
                media_types: vec!["application/pdf".into()],
                max_bytes: 20 * MIB as u64,
                max_total_bytes: 30 * MIB as u64,
            }),
        };
        let pdf = |name: &str, mib: usize| {
            super::super::attachments::file_attachment(
                0,
                &PathBuf::from("/").join(name),
                "application/pdf".into(),
                mib * MIB,
            )
        };
        let mut st = ChatUiState::default();
        assert!(
            st.add_attachments("a", 1, &caps, [pdf("a.pdf", 18)])
                .is_none()
        );
        // 収まらない b を飛ばして、後ろの c は付く。
        let error = st
            .add_attachments("a", 1, &caps, [pdf("b.pdf", 15), pdf("c.pdf", 1)])
            .unwrap();
        assert!(
            error.contains("b.pdf") && !error.contains("ほか"),
            "{error}"
        );
        let names: Vec<_> = st
            .attached_images_for("a", 1)
            .iter()
            .map(|a| a.filename.as_str())
            .collect();
        assert_eq!(names, ["a.pdf", "c.pdf"]);

        let many = (0..MAX_ATTACHED_IMAGES).map(|_| pdf("s.pdf", 0));
        let error = st.add_attachments("a", 1, &caps, many).unwrap();
        assert!(error.contains("ほか 1 件"), "{error}");
        assert_eq!(st.attached_images_for("a", 1).len(), MAX_ATTACHED_IMAGES);
    }

    /// 送れなかった発話は、添付の残る Composer へは戻さない（入りきらない添付を失わない）。
    #[test]
    fn restore_waits_until_the_composer_has_no_attachments() {
        let mut st = ChatUiState::default();
        let image = AttachedImage::new(
            0,
            "a.png".into(),
            "image/png".into(),
            "AAAA".into(),
            3,
            None,
        );
        assert!(st.may_restore("a", 1, 2));
        st.add_attachments("a", 1, &AttachCaps::images_only(), [image]);
        assert!(!st.may_restore("a", 1, 2));
        assert!(st.attachment_error_for("a", 1).is_some());
        assert!(
            st.may_restore("a", 1, 0),
            "本文だけの発話は今までどおり戻せる"
        );
        let id = st.attached_images_for("a", 1)[0].id;
        st.remove_attached_image_for("a", 1, id);
        assert!(st.may_restore("a", 1, 2));
    }

    #[test]
    fn chat_ui_state_isolates_attachments_and_errors_per_lane_and_session() {
        let mut st = ChatUiState::default();
        let make_img = |name: &str| {
            AttachedImage::new(0, name.into(), "image/png".into(), "AAAA".into(), 3, None)
        };

        assert!(
            st.add_attachments("lane-a", 1, &AttachCaps::images_only(), [make_img("a.png")])
                .is_none()
        );
        st.set_attachment_error("lane-a", 1, Some("err-a".into()));

        assert_eq!(st.attached_images_for("lane-a", 1).len(), 1);
        assert_eq!(st.attachment_error_for("lane-a", 1), Some("err-a"));
        assert!(st.attached_images_for("lane-b", 1).is_empty());
        assert!(st.attachment_error_for("lane-b", 1).is_none());
        assert!(st.attached_images_for("lane-a", 2).is_empty());

        // Pushing another image allocates a strictly distinct ID even if input id was 0.
        assert!(
            st.add_attachments("lane-b", 1, &AttachCaps::images_only(), [make_img("b.png")])
                .is_none()
        );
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
    fn autoscroll_return_while_pinned_scrolls_to_bottom_even_without_new_items() {
        let mut sc = ChatAutoScrollState::default();
        let fp = make_fp(50, 50, false);
        let _ = sc.sync_frame("lane-a", 1, fp, 1, 0.0, 2400.0);
        let _ = sc.sync_frame("lane-a", 1, fp, 1, -2400.0, 2400.0);
        assert!(sc.pinned_to_bottom);

        // 離席中は handle の値が更新されないので、復帰フレームの値だけでは伸びたと分からない。
        sc.mark_inactive();
        let back = sc.sync_frame("lane-a", 1, fp, 1, -2400.0, 2400.0);
        assert!(back.scroll_to_bottom);
        assert!(!back.show_jump_to_bottom);
        assert!(sc.pinned_to_bottom);

        // 復帰の印は 1 度だけ効く。
        let next = sc.sync_frame("lane-a", 1, fp, 1, -2400.0, 2400.0);
        assert!(!next.scroll_to_bottom);
    }

    #[test]
    fn autoscroll_return_while_reading_history_keeps_the_position() {
        let mut sc = ChatAutoScrollState::default();
        let _ = sc.sync_frame("lane-a", 1, make_fp(50, 50, false), 1, -2400.0, 2400.0);
        let _ = sc.sync_frame("lane-a", 1, make_fp(50, 50, false), 1, -900.0, 2400.0);
        assert!(!sc.pinned_to_bottom);

        // 離席中に新着と履歴の再読込が来ても、読んでいた位置のまま「最新へ」を出す。
        sc.mark_inactive();
        sc.mark_inactive();
        let fp = make_fp(60, 60, false);
        let back = sc.sync_frame("lane-a", 1, fp, 2, -900.0, 2400.0);
        assert!(!back.scroll_to_bottom);
        assert!(back.show_jump_to_bottom);
        assert!(!sc.pinned_to_bottom);

        // 次のフレームで実寸（伸びた後の max）に変わっても引き戻さない。
        let settled = sc.sync_frame("lane-a", 1, fp, 2, -900.0, 3600.0);
        assert!(!settled.scroll_to_bottom);
        assert!(settled.show_jump_to_bottom);
        assert!(!sc.pinned_to_bottom);

        // 自分で最下部まで戻れば追従を再開する。
        let _ = sc.sync_frame("lane-a", 1, fp, 2, -3600.0, 3600.0);
        assert!(sc.pinned_to_bottom);
    }

    #[test]
    fn autoscroll_return_reanchors_so_remount_metrics_are_not_read_as_user_scroll() {
        // 復帰フレームの値が離席前と違っても、下スクロール（48px 帯での再 pin）と読まない。
        let mut sc = ChatAutoScrollState::default();
        let fp = make_fp(50, 50, false);
        let _ = sc.sync_frame("lane-a", 1, fp, 1, -1000.0, 1000.0);
        let _ = sc.sync_frame("lane-a", 1, fp, 1, -900.0, 1000.0);
        assert!(!sc.pinned_to_bottom);
        sc.mark_inactive();
        let back = sc.sync_frame("lane-a", 1, fp, 1, -970.0, 1000.0);
        assert!(!back.scroll_to_bottom);
        assert!(
            back.show_jump_to_bottom,
            "離席中に伸びていても古い寸法では最下部付近に見えるので、復帰フレームでは必ず出す"
        );
        assert!(!sc.pinned_to_bottom);
        let next = sc.sync_frame("lane-a", 1, fp, 1, -970.0, 1000.0);
        assert!(!next.scroll_to_bottom);
        assert!(!sc.pinned_to_bottom);

        // max が一時的に 0 でも「スクロール不要」と読んで追従へ戻さない。
        sc.mark_inactive();
        let _ = sc.sync_frame("lane-a", 1, fp, 1, 0.0, 0.0);
        assert!(!sc.pinned_to_bottom);
    }

    /// タブを戻すと daemon が履歴を 1 件ずつ送り直す。途中のフレームが描かれても読んでいた位置へ戻る。
    #[test]
    fn autoscroll_replay_drawn_midway_restores_the_reading_position() {
        // 途中のフレーム: 空のまま / 数件で収まる / 数件で少しはみ出す（offset は GPUI が切り詰める）
        for midway in [
            vec![(0, -900.0, 2400.0), (0, 0.0, 0.0)],
            vec![(5, -900.0, 2400.0), (5, 0.0, 0.0), (9, -120.0, 120.0)],
        ] {
            let mut sc = ChatAutoScrollState::default();
            let fp = make_fp(50, 50, false);
            let _ = sc.sync_frame("lane-a", 1, fp, 1, -2400.0, 2400.0);
            let _ = sc.sync_frame("lane-a", 1, fp, 1, -900.0, 2400.0);
            sc.mark_inactive();
            let _ = sc.sync_frame("lane-a", 1, fp, 1, -900.0, 2400.0);

            sc.set_replaying(true);
            let mut last = (0.0, 0.0);
            for &(items, offset, max) in &midway {
                let d = sc.sync_frame("lane-a", 1, make_fp(items, 1, false), 1, offset, max);
                assert!(!d.scroll_to_bottom && d.restore_offset_y.is_none());
                assert!(d.show_jump_to_bottom, "再送中も最下部へ戻る操作を残す");
                last = (offset, max);
            }
            sc.set_replaying(false);
            let end = sc.sync_frame("lane-a", 1, fp, 2, last.0, last.1);
            assert_eq!(end.restore_offset_y, Some(-900.0));
            assert!(!end.scroll_to_bottom && end.show_jump_to_bottom);

            let settled = sc.sync_frame("lane-a", 1, fp, 2, -900.0, 2400.0);
            assert!(!settled.scroll_to_bottom && settled.show_jump_to_bottom);
            assert_eq!(settled.restore_offset_y, None, "戻すのは 1 度だけ");
            assert!(!sc.pinned_to_bottom);
        }
    }

    #[test]
    fn autoscroll_replay_while_pinned_or_with_a_jump_request_ends_at_bottom() {
        let fp = make_fp(50, 50, false);
        for reading in [false, true] {
            let mut sc = ChatAutoScrollState::default();
            let _ = sc.sync_frame("lane-a", 1, fp, 1, -2400.0, 2400.0);
            let offset = if reading { -900.0 } else { -2400.0 };
            let _ = sc.sync_frame("lane-a", 1, fp, 1, offset, 2400.0);
            sc.set_replaying(true);
            let _ = sc.sync_frame("lane-a", 1, make_fp(0, 0, false), 1, offset, 2400.0);
            if reading {
                sc.request_scroll_to_bottom();
            }
            let _ = sc.sync_frame("lane-a", 1, make_fp(3, 3, false), 1, 0.0, 0.0);
            sc.set_replaying(false);
            let end = sc.sync_frame("lane-a", 1, fp, 2, 0.0, 0.0);
            assert!(end.scroll_to_bottom && end.restore_offset_y.is_none());
            assert!(sc.pinned_to_bottom);
        }
    }

    #[test]
    fn autoscroll_request_while_hidden_wins_over_the_kept_position() {
        let mut sc = ChatAutoScrollState::default();
        let fp = make_fp(50, 50, false);
        let _ = sc.sync_frame("lane-a", 1, fp, 1, -2400.0, 2400.0);
        let _ = sc.sync_frame("lane-a", 1, fp, 1, -200.0, 2400.0);
        sc.mark_inactive();
        sc.request_scroll_to_bottom();
        let back = sc.sync_frame("lane-a", 1, fp, 1, -200.0, 2400.0);
        assert!(back.scroll_to_bottom);
        assert!(sc.pinned_to_bottom);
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

        // A replay_end / codex_history reload must not yank a user who is reading history.
        let fp510 = make_fp(510, 510, false);
        let d3 = sc.sync_frame("lane-a", 1, fp510, 1, -1000.0, 5000.0);
        assert!(!d3.scroll_to_bottom);
        assert!(d3.show_jump_to_bottom);
        assert!(!sc.pinned_to_bottom);

        // The same reload while pinned scrolls to bottom.
        let _ = sc.sync_frame("lane-a", 1, fp510, 1, -5000.0, 5000.0);
        assert!(sc.pinned_to_bottom);
        let d4 = sc.sync_frame("lane-a", 1, fp510, 2, -5000.0, 5000.0);
        assert!(d4.scroll_to_bottom);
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
    fn chat_ui_state_retain_sessions_drops_pane_state_of_removed_sessions_only() {
        let mut st = ChatUiState::default();
        for key in [1, 2] {
            st.plan_collapsed.insert(("lane-a".to_string(), key));
            st.expanded_tools.insert(("lane-a".to_string(), key, 7));
            st.set_attachment_error("lane-a", key, Some("e".into()));
        }
        st.plan_collapsed.insert(("lane-b".to_string(), 2));
        st.retain_sessions("lane-a", &[1]);
        assert!(st.plan_collapsed.contains(&("lane-a".to_string(), 1)));
        assert!(!st.plan_collapsed.contains(&("lane-a".to_string(), 2)));
        assert!(st.plan_collapsed.contains(&("lane-b".to_string(), 2)));
        assert!(st.expanded_tools.contains(&("lane-a".to_string(), 1, 7)));
        assert!(!st.expanded_tools.contains(&("lane-a".to_string(), 2, 7)));
        assert!(st.attachment_error_for("lane-a", 1).is_some());
        assert!(st.attachment_error_for("lane-a", 2).is_none());
    }

    #[test]
    fn chat_ui_state_retain_sessions_drops_slash_state_of_removed_sessions_only() {
        let mut st = ChatUiState::default();
        for key in [1, 2] {
            st.slash_dismiss("lane-a", key, "co");
            st.slash_fallback.insert(
                ("lane-a".to_string(), key),
                SlashFallbackCache::Scanning {
                    agent: "codex".to_string(),
                },
            );
            st.composer_max_rows.insert(
                ("lane-a".to_string(), key),
                (gpui::EntityId::from(u64::from(key)), 8),
            );
        }
        st.slash_dismiss("lane-b", 2, "co");
        st.composer_max_rows
            .insert(("lane-b".to_string(), 2), (gpui::EntityId::from(99u64), 8));
        st.retain_sessions("lane-a", &[1]);
        assert!(st.slash_panes.contains_key(&("lane-a".to_string(), 1)));
        assert!(!st.slash_panes.contains_key(&("lane-a".to_string(), 2)));
        assert!(st.slash_panes.contains_key(&("lane-b".to_string(), 2)));
        assert!(st.slash_fallback.contains_key(&("lane-a".to_string(), 1)));
        assert!(!st.slash_fallback.contains_key(&("lane-a".to_string(), 2)));
        assert!(
            st.composer_max_rows
                .contains_key(&("lane-a".to_string(), 1))
        );
        assert!(
            !st.composer_max_rows
                .contains_key(&("lane-a".to_string(), 2))
        );
        assert!(
            st.composer_max_rows
                .contains_key(&("lane-b".to_string(), 2))
        );
    }

    #[test]
    fn slash_move_starts_from_the_on_screen_selection() {
        let mut st = ChatUiState::default();
        // 候補が減って保存値（15）が画面外に残っていても、画面上の選択行（11）から動く。
        st.update_slash_pane("lane-a", 1, |p| p.selected = 15);
        st.slash_move("lane-a", 1, 11, 1, 12);
        assert_eq!(st.slash_pane("lane-a", 1).selected, 0);
        st.slash_move("lane-a", 1, 0, -1, 12);
        assert_eq!(st.slash_pane("lane-a", 1).selected, 11);
    }

    #[test]
    fn slash_state_is_per_pane_and_query_change_reopens() {
        let mut st = ChatUiState::default();
        st.slash_dismiss("lane-a", 1, "co");
        assert!(st.slash_pane("lane-a", 1).is_dismissed("co"));
        assert!(!st.slash_pane("lane-a", 2).is_dismissed("co"));
        st.slash_query_changed("lane-a", 1, Some("com"));
        assert!(!st.slash_pane("lane-a", 1).is_dismissed("co"));
        // 状態が初期値に戻ったペインは map から消える
        assert!(!st.slash_panes.contains_key(&("lane-a".to_string(), 1)));
    }

    fn chat_with_commands(cmds: &[&str]) -> ChatState {
        let mut chat = ChatState::default();
        chat.slash_commands = cmds.iter().map(|c| (*c).to_string()).collect();
        chat
    }

    #[test]
    fn slash_popup_opens_only_on_leading_slash_with_hits() {
        let chat = chat_with_commands(&["compact", "clear"]);
        let popup = compute_slash_popup("/co", &[], Some(&chat), None, None).expect("open");
        assert_eq!(popup.hits[0].name, "compact");
        assert_eq!(popup.selected, 0);
        assert!(compute_slash_popup("co", &[], Some(&chat), None, None).is_none());
        assert!(compute_slash_popup("/zzz", &[], Some(&chat), None, None).is_none());
        assert!(compute_slash_popup("/co", &[], None, None, None).is_none());
    }

    #[test]
    fn slash_popup_stays_closed_for_dismissed_query() {
        let chat = chat_with_commands(&["compact"]);
        let st = SlashPaneState {
            selected: 0,
            dismissed_query: Some("co".to_string()),
        };
        assert!(compute_slash_popup("/co", &[], Some(&chat), Some(&st), None).is_none());
        assert!(compute_slash_popup("/com", &[], Some(&chat), Some(&st), None).is_some());
    }

    #[test]
    fn slash_popup_clamps_selection_into_visible_rows() {
        let names: Vec<String> = (0..20).map(|i| format!("cmd{i:02}")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let chat = chat_with_commands(&refs);
        let st = SlashPaneState {
            selected: 15,
            dismissed_query: None,
        };
        let popup = compute_slash_popup("/", &[], Some(&chat), Some(&st), None).expect("open");
        // engine の 20 件 + VP 組み込みの `/rename`
        assert_eq!(popup.hits.len(), 21);
        assert_eq!(popup.hits[0].name, "rename");
        assert!(popup.selected < MAX_VISIBLE_SLASH_ITEMS);
        assert_eq!(popup.hidden_count(), 9);
    }

    #[test]
    fn codex_draft_goes_to_the_session_that_owns_the_request() {
        let interaction = |id: &str| -> crate::chat::model::CodexInteraction {
            serde_json::from_value(serde_json::json!({ "request_id": id })).unwrap()
        };
        let mut models: HashMap<String, HashMap<u32, ChatState>> = HashMap::new();
        let mut a = ChatState::default();
        a.codex_interactions.requests.push(interaction("req-a"));
        let mut b = ChatState::default();
        b.codex_interactions.requests.push(interaction("req-b"));
        models.entry("lane-x".into()).or_default().insert(1, a);
        models.entry("lane-x".into()).or_default().insert(2, b);

        // 並列表示でキーボードや UI の focus がどこにあっても、要求を出した session に書く
        assert_eq!(
            codex_request_owner(&models, "req-a"),
            Some(("lane-x".to_string(), 1))
        );
        assert_eq!(
            codex_request_owner(&models, "req-b"),
            Some(("lane-x".to_string(), 2))
        );
        assert_eq!(codex_request_owner(&models, "req-gone"), None);
    }

    #[test]
    fn chat_pane_scrolls_keep_each_pane_independent() {
        let fp = ChatTimelineFingerprint {
            item_count: 10,
            ..ChatTimelineFingerprint::default()
        };
        let mut scrolls = ChatPaneScrolls::default();
        // 2 つの Chat ペインを同じフレームで描く: 片方を上へスクロールしても、もう片方は最下部追従のまま
        let _ = scrolls
            .state_mut("lane-a", 1)
            .sync_frame("lane-a", 1, fp, 1, -2400.0, 2400.0);
        let _ = scrolls
            .state_mut("lane-a", 2)
            .sync_frame("lane-a", 2, fp, 1, -2400.0, 2400.0);
        let up = scrolls
            .state_mut("lane-a", 1)
            .sync_frame("lane-a", 1, fp, 1, -200.0, 2400.0);
        let other = scrolls
            .state_mut("lane-a", 2)
            .sync_frame("lane-a", 2, fp, 1, -2400.0, 2400.0);
        assert!(up.show_jump_to_bottom);
        assert!(!scrolls.get("lane-a", 1).unwrap().pinned_to_bottom);
        assert!(!other.show_jump_to_bottom);
        assert!(scrolls.get("lane-a", 2).unwrap().pinned_to_bottom);

        // 送信で最下部へ戻すのは送信先のペインだけ
        scrolls.request_scroll_to_bottom("lane-a", 2);
        let still_up = scrolls
            .state_mut("lane-a", 1)
            .sync_frame("lane-a", 1, fp, 1, -200.0, 2400.0);
        assert!(!still_up.scroll_to_bottom);
        let jumped = scrolls
            .state_mut("lane-a", 2)
            .sync_frame("lane-a", 2, fp, 1, -2400.0, 2400.0);
        assert!(jumped.scroll_to_bottom);
    }

    #[test]
    fn chat_pane_scrolls_sync_inactive_keeps_each_hidden_pane_as_it_was_left() {
        let fp = ChatTimelineFingerprint {
            item_count: 10,
            ..ChatTimelineFingerprint::default()
        };
        let mut scrolls = ChatPaneScrolls::default();
        for key in [1, 2, 3] {
            let st = scrolls.state_mut("lane-a", key);
            let _ = st.sync_frame("lane-a", key, fp, 1, -2400.0, 2400.0);
            // pane 3 だけ最下部に留まる
            let offset = if key == 3 { -2400.0 } else { -200.0 };
            let _ = st.sync_frame("lane-a", key, fp, 1, offset, 2400.0);
        }
        scrolls.sync_inactive(&[("lane-a".to_string(), 1)]);
        let mut frame = |key: u32, offset: f32| {
            scrolls
                .state_mut("lane-a", key)
                .sync_frame("lane-a", key, fp, 1, offset, 2400.0)
        };
        let visible = frame(1, -200.0);
        assert!(!visible.scroll_to_bottom && visible.show_jump_to_bottom);
        let reading = frame(2, -200.0);
        assert!(!reading.scroll_to_bottom && reading.show_jump_to_bottom);
        let following = frame(3, -2400.0);
        assert!(following.scroll_to_bottom && !following.show_jump_to_bottom);
    }

    #[test]
    fn chat_pane_scrolls_retain_sessions_drops_only_removed_sessions_of_that_lane() {
        let mut scrolls = ChatPaneScrolls::default();
        let _ = scrolls.state_mut("lane-a", 1);
        let _ = scrolls.state_mut("lane-a", 2);
        let _ = scrolls.state_mut("lane-b", 2);
        scrolls.retain_sessions("lane-a", &[1]);
        assert!(scrolls.get("lane-a", 1).is_some());
        assert!(scrolls.get("lane-a", 2).is_none());
        assert!(scrolls.get("lane-b", 2).is_some());
    }

    #[test]
    fn chat_pane_scrolls_a_lane_recreated_under_the_same_name_opens_at_the_bottom() {
        let fp = ChatTimelineFingerprint {
            item_count: 10,
            ..ChatTimelineFingerprint::default()
        };
        let mut scrolls = ChatPaneScrolls::default();
        for lane in ["lane-a", "lane-b"] {
            let st = scrolls.state_mut(lane, 1);
            let _ = st.sync_frame(lane, 1, fp, 1, -2400.0, 2400.0);
            let _ = st.sync_frame(lane, 1, fp, 1, -900.0, 2400.0);
        }
        scrolls.sync_inactive(&[]);
        scrolls.retain_sessions("lane-a", &[]);
        let mut open = |lane: &str| {
            scrolls
                .state_mut(lane, 1)
                .sync_frame(lane, 1, fp, 1, -900.0, 2400.0)
        };
        assert!(open("lane-a").scroll_to_bottom);
        assert!(!open("lane-b").scroll_to_bottom, "他の lane の位置は保つ");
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
            let out = extract_clipboard_paste(&item, 1, 0, &AttachCaps::images_only());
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
        let tiff_out = extract_clipboard_paste(&tiff_item, 1, 0, &AttachCaps::images_only());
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
        let big_out = extract_clipboard_paste(&big_item, 1, 0, &AttachCaps::images_only());
        assert!(big_out.should_stop_propagation);
        assert!(big_out.images.is_empty());
        assert!(big_out.error.as_deref().is_some_and(|e| e.contains("5 MB")));

        // Non-image-capable engine rejects pasted images with guidance and stops propagation.
        let png_item = ClipboardItem::new_image(&gpui::Image {
            format: ImageFormat::Png,
            bytes: vec![0x89, b'P', b'N', b'G'],
            id: 400,
        });
        let no_cap = extract_clipboard_paste(&png_item, 1, 0, &AttachCaps::default());
        assert!(no_cap.has_image_content);
        assert!(no_cap.should_stop_propagation);
        assert!(no_cap.images.is_empty());
        assert_eq!(
            no_cap.error.as_deref(),
            Some("このエンジンは画像添付に対応していません")
        );

        // Exceeding MAX_ATTACHED_IMAGES rejects cleanly.
        let full_out = extract_clipboard_paste(
            &png_item,
            1,
            MAX_ATTACHED_IMAGES,
            &AttachCaps::images_only(),
        );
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
        let out = extract_clipboard_paste(&finder_item, 10, 0, &AttachCaps::images_only());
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
        let out_full =
            extract_clipboard_paste(&full_path_mirror, 10, 0, &AttachCaps::images_only());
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
        let mixed = extract_clipboard_paste(&mixed_item, 20, 0, &AttachCaps::images_only());
        assert!(mixed.should_stop_propagation);
        assert_eq!(mixed.images.len(), 1);
        assert_eq!(mixed.text_to_insert.as_deref(), Some("この画面を確認して"));

        // Plain text clipboard passes straight through untouched.
        let plain = ClipboardItem::new_string("hello world".to_string());
        let plain_out = extract_clipboard_paste(&plain, 1, 0, &AttachCaps::images_only());
        assert!(!plain_out.has_image_content);
        assert!(!plain_out.should_stop_propagation);
        assert!(plain_out.images.is_empty());
        assert!(plain_out.text_to_insert.is_none());

        // 添付できるものと一緒に貼った、受け付けないファイルは、黙って落とさずに知らせる。
        let zip_path = dir.path().join("b.zip");
        std::fs::write(&zip_path, b"PK").unwrap();
        let partly = ClipboardItem {
            entries: vec![ClipboardEntry::ExternalPaths(gpui::ExternalPaths(
                [zip_path, png_path.clone()].into_iter().collect(),
            ))],
        };
        let partly_out = extract_clipboard_paste(&partly, 1, 0, &AttachCaps::images_only());
        assert_eq!(partly_out.images.len(), 1);
        assert!(
            partly_out
                .error
                .as_deref()
                .is_some_and(|e| e.contains("b.zip")),
            "{:?}",
            partly_out.error
        );

        // Non-image ExternalPaths also passes through untouched.
        let txt_path = dir.path().join("readme.txt");
        std::fs::write(&txt_path, b"hi").unwrap();
        let non_img_paths = ClipboardItem {
            entries: vec![ClipboardEntry::ExternalPaths(gpui::ExternalPaths(
                [txt_path].into_iter().collect(),
            ))],
        };
        let non_img_out = extract_clipboard_paste(&non_img_paths, 1, 0, &AttachCaps::images_only());
        assert!(!non_img_out.has_image_content);
        assert!(!non_img_out.should_stop_propagation);
    }

    // ── Chat ピル: ✓ 廃止 / 2 色ソリッド / Settle ──

    fn summary(
        running: bool,
        done: usize,
        total: usize,
        error_tools: usize,
        last_tool_error: bool,
    ) -> ActivitySummary {
        ActivitySummary {
            running,
            done_tools: done,
            total_tools: total,
            agents: 0,
            error_tools,
            last_tool_error,
            liner: None,
        }
    }

    #[test]
    fn activity_pill_color_follows_last_tool_count_shows_errors() {
        // 1. 実行中
        assert_eq!(
            activity_group_pill(&summary(true, 3, 10, 0, false)),
            ("3/10 実行中".to_string(), PillTone::Neutral)
        );
        // 2. 全成功
        assert_eq!(
            activity_group_pill(&summary(false, 10, 10, 0, false)),
            ("10 tools".to_string(), PillTone::Neutral)
        );
        // 3. 途中 1 件エラー・最終成功 → 通常色 + 件数
        assert_eq!(
            activity_group_pill(&summary(false, 10, 10, 1, false)),
            ("10 tools · 1 err".to_string(), PillTone::Neutral)
        );
        // 4. 最終エラー（複数エラー）→ 赤 + 件数
        assert_eq!(
            activity_group_pill(&summary(false, 10, 10, 2, true)),
            ("10 tools · 2 err".to_string(), PillTone::Error)
        );
    }

    #[test]
    fn activity_and_tool_pills_never_carry_a_check_mark() {
        assert_eq!(
            activity_group_pill(&summary(false, 3, 3, 0, false)),
            ("3 tools".to_string(), PillTone::Neutral)
        );
        assert_eq!(
            activity_group_pill(&summary(true, 1, 3, 0, false)),
            ("1/3 実行中".to_string(), PillTone::Neutral)
        );
        assert_eq!(
            activity_group_pill(&summary(false, 3, 3, 1, true)),
            ("3 tools · 1 err".to_string(), PillTone::Error)
        );
        assert_eq!(
            tool_badge_pill(true, false, false),
            ("done", PillTone::Neutral, false)
        );
        assert_eq!(
            tool_badge_pill(false, false, false),
            ("実行中", PillTone::Neutral, true)
        );
        assert_eq!(
            tool_badge_pill(true, true, false),
            ("error", PillTone::Error, false)
        );
        assert_eq!(
            tool_badge_pill(false, false, true),
            ("中断", PillTone::Warning, false)
        );
        for s in [
            summary(false, 3, 3, 0, false),
            summary(true, 0, 1, 0, false),
            summary(false, 1, 1, 1, true),
        ] {
            assert!(!activity_group_pill(&s).0.contains('✓'));
        }
        for (d, e, i) in [
            (true, false, false),
            (false, false, false),
            (true, true, false),
            (false, false, true),
        ] {
            assert!(!tool_badge_pill(d, e, i).0.contains('✓'));
        }
    }

    #[test]
    fn settle_pill_paint_moves_from_brand_figure_to_toned_ground_on_every_theme() {
        for theme in CreoTheme::ALL {
            for tone in [PillTone::Neutral, PillTone::Warning, PillTone::Error] {
                let figure = settle_pill_paint(&theme, tone, 0.0);
                assert_eq!(
                    figure.bg,
                    to_rgba(theme.brand_primary_subtle),
                    "{}",
                    theme.id
                );
                assert_eq!(figure.shadow, to_rgba(theme.brand_primary), "{}", theme.id);
                assert_eq!(
                    figure.fg,
                    creo_ui_gpui::readable_brand_text(&theme, theme.brand_primary_subtle)
                );
                assert_eq!(figure.offset, PILL_FIGURE_SHADOW_PX);

                let ground = settle_pill_paint(&theme, tone, 1.0);
                assert_eq!(ground.offset, PILL_GROUND_SHADOW_PX);
                let expect_bg = match tone {
                    PillTone::Neutral => theme.surface_bg_emphasis,
                    PillTone::Warning => theme.semantic_warning_subtle,
                    PillTone::Error => theme.semantic_error_subtle,
                };
                assert_eq!(ground.bg, to_rgba(expect_bg), "{} {tone:?}", theme.id);
                if tone == PillTone::Error {
                    assert_eq!(ground.fg, to_rgba(theme.semantic_error_text));
                    assert_eq!(ground.shadow, to_rgba(theme.semantic_error));
                }

                // 不透明（ぼかし・透明に逃げない）
                for paint in [figure, ground, settle_pill_paint(&theme, tone, 0.5)] {
                    assert!(paint.bg.a > 0.99 && paint.fg.a > 0.99 && paint.shadow.a > 0.99);
                }
                // 範囲外・非有限は Ground に倒す
                assert_eq!(settle_pill_paint(&theme, tone, f32::NAN), ground);
                assert_eq!(settle_pill_paint(&theme, tone, 3.0), ground);
            }
        }
    }

    #[test]
    fn settle_u_uses_settle_gravity_and_pins_the_ends() {
        assert_eq!(settle_u(0.0), 0.0);
        assert_eq!(settle_u(1.0), 1.0);
        // Settle（粘性減速）は等速より先に進む
        assert!(settle_u(0.3) > 0.3);
        let mut prev = 0.0;
        for i in 1..=10 {
            let u = settle_u(i as f32 / 10.0);
            assert!(u >= prev);
            prev = u;
        }
    }

    #[test]
    fn thumbnail_tile_and_strip_enforce_rounded_bordered_wrapping_layout_and_real_paste_thumbs() {
        let theme = CreoTheme::MINT_DARK;
        let mut png_bytes = Vec::new();
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            240,
            180,
            image::Rgba([30, 160, 220, 255]),
        ))
        .write_to(
            &mut std::io::Cursor::new(&mut png_bytes),
            image::ImageFormat::Png,
        )
        .unwrap();

        let item = ClipboardItem::new_image(&gpui::Image {
            format: ImageFormat::Png,
            bytes: png_bytes,
            id: 901,
        });
        let extracted = extract_clipboard_paste(&item, 1, 0, &AttachCaps::images_only());
        assert_eq!(extracted.images.len(), 1);
        let thumb = extracted.images[0]
            .thumbnail()
            .expect("real pasted PNG must populate cached gpui::Image thumbnail");

        let mut tile =
            render_thumbnail_tile(thumb, TIMELINE_THUMB_SIZE_PX, tokens::RADIUS_S, &theme);
        let ts = tile.style();
        assert_eq!(ts.size.width, Some(gpui::px(TIMELINE_THUMB_SIZE_PX).into()));
        assert_eq!(
            ts.size.height,
            Some(gpui::px(TIMELINE_THUMB_SIZE_PX).into())
        );
        assert_eq!(ts.flex_shrink, Some(0.));
        assert_eq!(ts.overflow.x, Some(gpui::Overflow::Hidden));
        assert_eq!(ts.overflow.y, Some(gpui::Overflow::Hidden));
        assert_eq!(
            ts.background,
            Some(gpui::Fill::from(to_rgba(theme.surface_bg_subtle)))
        );
        assert_eq!(ts.border_widths.top, Some(gpui::px(1.).into()));
        assert_eq!(ts.border_color, Some(to_rgba(theme.surface_border).into()));

        let mut strip =
            render_thumbnail_strip(std::slice::from_ref(thumb), TIMELINE_THUMB_SIZE_PX, &theme);
        let ss = strip.style();
        assert!(full_width(ss));
        assert!(zero_min_width(ss));
        assert_eq!(ss.flex_wrap, Some(gpui::FlexWrap::Wrap));
    }
}
