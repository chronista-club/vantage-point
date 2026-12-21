//! Board pane (GPUI Wave 3): pure GPUI Markdown/Text + lazy `wry::build_as_child` child WebView.
//!
//! - **Native pure-GPUI mode** (`markdown` without ` ```mermaid `, `text`, `log`, `json`, `code`, or closed):
//!   zero child WebView allocation; renders via `crate::ui::buffer::MarkdownBuffer` + `RichSelectableText`.
//! - **Lazy child WebView mode** (`html`, `svg`, `mermaid`, or `markdown` containing ` ```mermaid `):
//!   mounts `wry::WebViewBuilder::build_as_child(window)` only on first need, synchronizes bounds
//!   via `gpui::canvas` logical coordinates, blocks arbitrary remote navigation (delegating `http(s)://`
//!   to OS browser), and enforces `set_visible(false)` whenever closed, switched to native content,
//!   switched away from Lanes, or occluded by a GPUI popover.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, LazyLock};

use creo_ui::tokens::Rgb;
use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName,
    CreoIconSize, CreoListGap, CreoPill, CreoPillShape, CreoPillSize, CreoPillVariant,
    CreoScrollList, CreoSurface, CreoTheme, SurfaceElevation, SurfacePadding, logical_px,
    readable_brand_text, to_hsla, to_rgba, tokens,
};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Bounds, ClipboardItem, Context, InteractiveElement, IntoElement, ObjectFit,
    ParentElement, Pixels, Role, ScrollHandle, SharedString, StatefulInteractiveElement, Styled,
    StyledImage, Window, canvas, div, img, relative,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::buffer::{BufferRenderContext, ContentBuffer, MarkdownBuffer};
use super::{NavSection, VpShell};
use crate::chat::markdown::{MarkdownBlock, SelectableTextCache, parse_markdown};
use crate::daemon_wire::LaneInfo;

const BOARD_EXPORT_DIR: &str = "vp-board-export";
const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; img-src data: blob:; font-src data:; connect-src 'none'; frame-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none';";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardItem {
    pub id: String,
    pub content: String,
    pub content_type: String,
    pub title: Option<String>,
    pub created_at: String,
    pub updated_at: Option<String>,
    /// 元ファイルの絶対 path（drawio / image item が持つ。旧 daemon / 旧 item は None）
    pub source_path: Option<String>,
    /// Creorize 済みなら参照する Creo memory の EntId（`mem_…`）。未保存・旧 daemon は None
    pub memory_id: Option<String>,
    /// Board → Creo の最後の同期が失敗した理由（None = 同期済み）
    pub memory_sync_error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BoardSnapshotView {
    pub items: Vec<BoardItem>,
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoardWebViewKind {
    Html,
    Svg,
    Mermaid,
    MarkdownWithMermaid,
    /// draw.io（`<mxfile>`）。ページの SVG を `<img>` で載せ、ズーム・パンを付ける
    Drawio,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoardRenderMode {
    NativeGpui,
    ChildWebView(BoardWebViewKind),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BoardWidthMode {
    #[default]
    Split,
    Wide,
    Maximized,
}

impl BoardWidthMode {
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Split => Self::Wide,
            Self::Wide => Self::Maximized,
            Self::Maximized => Self::Split,
        }
    }
    /// ズーム率（%）。Split = 50、Wide = 65、Maximized = 100。
    #[must_use]
    pub const fn zoom_percent(self) -> u8 {
        match self {
            Self::Split => 50,
            Self::Wide => 65,
            Self::Maximized => 100,
        }
    }

    /// アイコンボタンの aria-label（現在の段階と、クリックで次に何が起きるか）。
    #[must_use]
    pub const fn aria_label(self) -> &'static str {
        match self {
            Self::Split => "Board ズーム: 50% (標準分割 — クリックで 65% に拡大)",
            Self::Wide => "Board ズーム: 65% (ワイド — クリックで最大化)",
            Self::Maximized => "Board ズーム: 100% (最大化 — クリックで 50% に戻す)",
        }
    }

    /// 段階を示すレンズアイコン（Phosphor）。Split = 標準、Wide = ＋、Maximized = −（クリックで戻す）。
    #[must_use]
    pub fn icon_svg(self) -> Arc<[u8]> {
        match self {
            Self::Split => Arc::clone(&SVG_ZOOM_SPLIT),
            Self::Wide => Arc::clone(&SVG_ZOOM_WIDE),
            Self::Maximized => Arc::clone(&SVG_ZOOM_MAXIMIZED),
        }
    }
}

// Phosphor Icons Regular（MIT、256×256）。`chat/user_icon.rs` と同じく `fill="#000000"` の
// アルファマスクにして、テーマ色で tint する。
/// Phosphor `magnifying-glass`
const SVG_ZOOM_SPLIT_BYTES: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256" fill="#000000"><path d="M229.66,218.34l-50.07-50.06a88.11,88.11,0,1,0-11.31,11.31l50.06,50.07a8,8,0,0,0,11.32-11.32ZM40,112a72,72,0,1,1,72,72A72.08,72.08,0,0,1,40,112Z"/></svg>"##;
/// Phosphor `magnifying-glass-plus`
const SVG_ZOOM_WIDE_BYTES: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256" fill="#000000"><path d="M152,112a8,8,0,0,1-8,8H120v24a8,8,0,0,1-16,0V120H80a8,8,0,0,1,0-16h24V80a8,8,0,0,1,16,0v24h24A8,8,0,0,1,152,112Zm77.66,117.66a8,8,0,0,1-11.32,0l-50.06-50.07a88.11,88.11,0,1,1,11.31-11.31l50.07,50.06A8,8,0,0,1,229.66,229.66ZM112,184a72,72,0,1,0-72-72A72.08,72.08,0,0,0,112,184Z"/></svg>"##;
/// Phosphor `magnifying-glass-minus`
const SVG_ZOOM_MAXIMIZED_BYTES: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256" fill="#000000"><path d="M152,112a8,8,0,0,1-8,8H80a8,8,0,0,1,0-16h64A8,8,0,0,1,152,112Zm77.66,117.66a8,8,0,0,1-11.32,0l-50.06-50.07a88.11,88.11,0,1,1,11.31-11.31l50.07,50.06A8,8,0,0,1,229.66,229.66ZM112,184a72,72,0,1,0-72-72A72.08,72.08,0,0,0,112,184Z"/></svg>"##;
/// Phosphor `chalkboard-simple`（Pane Header の Board トグル）
const SVG_CHALKBOARD_SIMPLE_BYTES: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256"><path fill="#000000" d="M240 192h-8v-24a8 8 0 0 0-8-8h-64a8 8 0 0 0-8 8v24H40V56h176v80a8 8 0 0 0 16 0V56a16 16 0 0 0-16-16H40a16 16 0 0 0-16 16v136h-8a8 8 0 0 0 0 16h224a8 8 0 0 0 0-16m-72-16h48v16h-48Z"/></svg>"##;
/// Phosphor `terminal-window`（Pane Header の Open in Terminal）
const SVG_TERMINAL_WINDOW_BYTES: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256"><path fill="#000000" d="M128 128a8 8 0 0 1-3 6.25l-40 32a8 8 0 1 1-10-12.5L107.19 128L75 102.25a8 8 0 1 1 10-12.5l40 32a8 8 0 0 1 3 6.25m48 24h-40a8 8 0 0 0 0 16h40a8 8 0 0 0 0-16m56-96v144a16 16 0 0 1-16 16H40a16 16 0 0 1-16-16V56a16 16 0 0 1 16-16h176a16 16 0 0 1 16 16m-16 144V56H40v144z"/></svg>"##;
static SVG_CHALKBOARD_SIMPLE: LazyLock<Arc<[u8]>> =
    LazyLock::new(|| Arc::from(SVG_CHALKBOARD_SIMPLE_BYTES));
static SVG_TERMINAL_WINDOW: LazyLock<Arc<[u8]>> =
    LazyLock::new(|| Arc::from(SVG_TERMINAL_WINDOW_BYTES));

/// Board アイコン（Phosphor `chalkboard-simple`、テーマ色で tint するアルファマスク）。
#[must_use]
pub(crate) fn board_icon_svg() -> Arc<[u8]> {
    Arc::clone(&SVG_CHALKBOARD_SIMPLE)
}

/// Terminal アイコン（Phosphor `terminal-window`、テーマ色で tint するアルファマスク）。
#[must_use]
pub(crate) fn terminal_icon_svg() -> Arc<[u8]> {
    Arc::clone(&SVG_TERMINAL_WINDOW)
}

/// Pane Header の Board トグルのアイコン色。未読があって閉じている = ブランド色、
/// 開いている = 主文字色、通常 = 地の文字色。
#[must_use]
pub(crate) fn board_toggle_icon_color(theme: &CreoTheme, open: bool, unread: u32) -> Rgb {
    if open {
        theme.text_primary
    } else if unread > 0 {
        theme.brand_primary
    } else {
        theme.text_tertiary
    }
}

static SVG_ZOOM_SPLIT: LazyLock<Arc<[u8]>> = LazyLock::new(|| Arc::from(SVG_ZOOM_SPLIT_BYTES));
static SVG_ZOOM_WIDE: LazyLock<Arc<[u8]>> = LazyLock::new(|| Arc::from(SVG_ZOOM_WIDE_BYTES));
static SVG_ZOOM_MAXIMIZED: LazyLock<Arc<[u8]>> =
    LazyLock::new(|| Arc::from(SVG_ZOOM_MAXIMIZED_BYTES));

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavigationDecision {
    AllowInWebView,
    OpenExternalBrowser,
    Deny,
}

/// Quantized logical rectangle in window-relative coordinates (1 logical px precision).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogicalRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl LogicalRect {
    #[must_use]
    pub fn from_gpui_bounds(bounds: Bounds<Pixels>) -> Self {
        let x = f32::from(bounds.origin.x).round().max(0.0) as i32;
        let y = f32::from(bounds.origin.y).round().max(0.0) as i32;
        let width = f32::from(bounds.size.width).round().max(0.0) as i32;
        let height = f32::from(bounds.size.height).round().max(0.0) as i32;
        Self {
            x,
            y,
            width,
            height,
        }
    }

    #[must_use]
    pub const fn is_valid(self) -> bool {
        self.width >= 2 && self.height >= 2
    }

    #[must_use]
    pub fn to_wry_rect(self) -> wry::Rect {
        wry::Rect {
            position: wry::dpi::LogicalPosition::new(self.x, self.y).into(),
            size: wry::dpi::LogicalSize::new(self.width, self.height).into(),
        }
    }
}

// ---------------------------------------------------------------------------
// Pure Board Snapshot & Mode Classification
// ---------------------------------------------------------------------------

#[must_use]
pub fn parse_board_snapshot(value: &Value) -> BoardSnapshotView {
    let cursor = value
        .get("cursor")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let items = value
        .get("items")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|raw| {
                    let id = raw
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())?
                        .to_string();
                    let content = raw
                        .get("content")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let content_type = raw
                        .get("contentType")
                        .or_else(|| raw.get("content_type"))
                        .and_then(Value::as_str)
                        .unwrap_or("markdown")
                        .trim()
                        .to_ascii_lowercase();
                    let title = raw
                        .get("title")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_string);
                    let created_at = raw
                        .get("createdAt")
                        .or_else(|| raw.get("created_at"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let updated_at = raw
                        .get("updatedAt")
                        .or_else(|| raw.get("updated_at"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let source_path = raw
                        .get("sourcePath")
                        .or_else(|| raw.get("source_path"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let text_field = |camel: &str, snake: &str| {
                        raw.get(camel)
                            .or_else(|| raw.get(snake))
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                            .map(str::to_string)
                    };
                    let memory_id = text_field("memoryId", "memory_id");
                    let memory_sync_error = text_field("memorySyncError", "memory_sync_error");
                    Some(BoardItem {
                        id,
                        content,
                        content_type,
                        title,
                        created_at,
                        updated_at,
                        source_path,
                        memory_id,
                        memory_sync_error,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    BoardSnapshotView { items, cursor }
}

#[must_use]
pub fn resolve_selected_item<'a>(
    snapshot: &'a BoardSnapshotView,
    local_override: Option<&str>,
) -> Option<&'a BoardItem> {
    if let Some(id) = local_override
        && let Some(item) = snapshot.items.iter().find(|it| it.id == id)
    {
        return Some(item);
    }
    if let Some(id) = snapshot.cursor.as_deref()
        && let Some(item) = snapshot.items.iter().find(|it| it.id == id)
    {
        return Some(item);
    }
    snapshot.items.first()
}

#[must_use]
pub fn contains_mermaid_fence(src: &str) -> bool {
    parse_markdown(src).iter().any(|block| {
        matches!(
            block,
            MarkdownBlock::CodeBlock { lang: Some(lang), .. }
                if lang.trim().eq_ignore_ascii_case("mermaid")
        )
    })
}

#[must_use]
pub fn classify_render_mode(item: &BoardItem) -> BoardRenderMode {
    match item.content_type.trim().to_ascii_lowercase().as_str() {
        "html" => BoardRenderMode::ChildWebView(BoardWebViewKind::Html),
        "svg" => BoardRenderMode::ChildWebView(BoardWebViewKind::Svg),
        "mermaid" => BoardRenderMode::ChildWebView(BoardWebViewKind::Mermaid),
        "drawio" => BoardRenderMode::ChildWebView(BoardWebViewKind::Drawio),
        "image" => BoardRenderMode::NativeGpui,
        "markdown" | "md" => {
            if contains_mermaid_fence(&item.content) {
                BoardRenderMode::ChildWebView(BoardWebViewKind::MarkdownWithMermaid)
            } else {
                BoardRenderMode::NativeGpui
            }
        }
        _ => BoardRenderMode::NativeGpui,
    }
}

#[must_use]
pub fn should_show_child_webview(
    board_open: bool,
    active_section: NavSection,
    has_active_lane: bool,
    overlay_open: bool,
    render_mode: Option<BoardRenderMode>,
) -> bool {
    board_open
        && active_section == NavSection::Lanes
        && has_active_lane
        && !overlay_open
        && matches!(render_mode, Some(BoardRenderMode::ChildWebView(_)))
}

#[must_use]
pub fn classify_navigation_url(url: &str) -> NavigationDecision {
    let trimmed = url.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower == "about:blank"
        || lower == "about:srcdoc"
        || lower.starts_with("about:blank#")
        || lower.starts_with("about:srcdoc#")
        || lower.starts_with("blob:")
    {
        return NavigationDecision::AllowInWebView;
    }
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:")
    {
        return NavigationDecision::OpenExternalBrowser;
    }
    NavigationDecision::Deny
}

#[must_use]
pub fn board_snapshot_keys(repo_path: &str, lane: &LaneInfo) -> (String, String) {
    let proj = std::path::Path::new(repo_path)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(lane.address.repo.as_str())
        .to_string();
    let lane_key = vp_paths::canonical_lane_name(&lane.address.name).to_string();
    (proj, lane_key)
}

#[must_use]
pub fn board_rpc_lane_arg(lane_name: &str) -> Option<String> {
    let canonical = vp_paths::canonical_lane_name(lane_name);
    if canonical == vp_paths::ROOT_LANE_NAME {
        None
    } else {
        Some(canonical.to_string())
    }
}

#[must_use]
pub fn format_freshness(item: &BoardItem) -> String {
    let stamp = item.updated_at.as_deref().unwrap_or(&item.created_at);
    let Ok(dt) = chrono::DateTime::parse_from_rfc3339(stamp) else {
        return String::new();
    };
    let local = dt.with_timezone(&chrono::Local);
    format!("更新 {}", local.format("%H:%M:%S"))
}

#[must_use]
pub fn content_type_badge(item: &BoardItem) -> &'static str {
    match item.content_type.trim().to_ascii_lowercase().as_str() {
        "html" => "HTML",
        "svg" => "SVG",
        "mermaid" => "Mermaid",
        "drawio" => "Draw.io",
        "image" => "Image",
        "markdown" | "md" => "Markdown",
        "json" => "JSON",
        "code" => "Code",
        _ => "Text",
    }
}

// ---------------------------------------------------------------------------
// Creorize（Board item → Creo memory）— calculation
// ---------------------------------------------------------------------------

/// 未保存 item の `Creorize` ボタン（単色 Phosphor）。
pub(crate) const CREORIZE_ICON: CreoIconName = CreoIconName::Tray;
/// 保存済み item の `mem_…` チップ（参照 = リンク、単色 Phosphor）。
pub(crate) const MEMORY_CHIP_ICON: CreoIconName = CreoIconName::Link;

/// daemon の Creo 操作（`board_*` 命名）。
pub(crate) const METHOD_CREORIZE: &str = "board_creorize";
pub(crate) const METHOD_CREO_PUSH: &str = "board_creo_push";
pub(crate) const METHOD_CREO_PULL: &str = "board_creo_pull";

/// メタ情報ラインに出す Creo の状態（data）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreoChipState {
    /// 未保存（`Creorize` ボタン）
    Unsaved,
    /// Creorize / 同期 / 再読込を実行中（押せない・ローディング表示）
    Busy,
    /// 保存済みで同期済み
    Synced,
    /// 保存済みだが最後の同期が失敗（控えめな警告ドット）
    Unsynced,
}

#[must_use]
pub fn creo_chip_state(item: &BoardItem, pending: bool) -> CreoChipState {
    if pending {
        return CreoChipState::Busy;
    }
    match (&item.memory_id, &item.memory_sync_error) {
        (None, _) => CreoChipState::Unsaved,
        (Some(_), Some(_)) => CreoChipState::Unsynced,
        (Some(_), None) => CreoChipState::Synced,
    }
}

/// 共有メニューが今の選択に対して開いているか（calculation）。別 item のメニューは開いていない扱い。
/// 開いている間は GPUI の浮き要素なので、子 WebView を隠す（[`should_show_child_webview`] の overlay）。
#[must_use]
pub fn creo_menu_open_for(menu_item: Option<&str>, selected: Option<&str>) -> bool {
    menu_item.is_some() && menu_item == selected
}

/// Creorize できる種類か（daemon の対象 6 形式: markdown / text / log / html / drawio / image）。
#[must_use]
pub fn is_creorizable(item: &BoardItem) -> bool {
    matches!(
        item.content_type.trim().to_ascii_lowercase().as_str(),
        "markdown" | "md" | "text" | "log" | "html" | "drawio" | "image"
    )
}

/// チップに出す短い `mem_…`（calculation）。`mem_` + 先頭 4 文字 + `…`。
#[must_use]
pub fn short_memory_id(id: &str) -> String {
    const KEEP: usize = 8;
    if id.chars().count() <= KEEP + 1 {
        return id.to_string();
    }
    let head: String = id.chars().take(KEEP).collect();
    format!("{head}…")
}

/// Board 操作の失敗を通知の 1 行に（calculation）。Creo 操作は何をしようとしたかを言い、
/// daemon の経路情報（`repo dispatch 失敗 (key=…): `）は剥がして理由だけを見せる。
#[must_use]
pub fn board_failure_notice(method: &str, error: &str) -> String {
    const DISPATCH_PREFIX: &str = "repo dispatch 失敗 (key=";
    let reason = match error.find(DISPATCH_PREFIX) {
        Some(at) => error[at..]
            .split_once("): ")
            .map_or(error, |(_, rest)| rest),
        None => error,
    };
    match method {
        METHOD_CREORIZE => format!("Creorize できませんでした: {reason}"),
        METHOD_CREO_PUSH => format!("Creo へ同期できませんでした: {reason}"),
        METHOD_CREO_PULL => format!("Creo から再読込できませんでした: {reason}"),
        "board_creo_url" => format!("Creo で開けませんでした: {reason}"),
        _ => format!("Board 操作（{method}）に失敗しました: {reason}"),
    }
}

/// 実行中の Creo 操作を、その操作の完了・失敗でだけ解く（calculation）。同じ item への別の操作
/// （`board_set_cursor` 等）の完了で「保存中…」が途中で外れないようにする。
pub fn settle_creo_pending(
    pending: &mut std::collections::HashMap<String, String>,
    method: &str,
    item_id: &str,
) {
    if pending.get(item_id).map(String::as_str) == Some(method) {
        pending.remove(item_id);
    }
}

/// 本文・並び・cursor のどれかが変わる `board_updated` か（calculation）。Creo の参照・同期状態
/// （`memoryId` / `memorySyncError`）だけの変化は false。前回が無ければ true。
#[must_use]
pub fn board_update_changes_view(prev: Option<&Value>, next: &Value) -> bool {
    let Some(prev) = prev else {
        return true;
    };
    fn view_of(v: &Value) -> (Value, Value) {
        let items = v
            .get("items")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|it| {
                        let mut it = it.clone();
                        if let Some(obj) = it.as_object_mut() {
                            obj.remove("memoryId");
                            obj.remove("memorySyncError");
                        }
                        it
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let cursor = v.get("cursor").cloned().unwrap_or(Value::Null);
        (Value::Array(items), cursor)
    }
    view_of(prev) != view_of(next)
}

/// `board_updated` に対応する前回の snapshot（calculation。保存側 `app::on_board` と同じ鍵）。
#[must_use]
pub fn board_snapshot_for_message<'a>(
    snapshots: &'a std::collections::HashMap<String, std::collections::HashMap<String, Value>>,
    repo_path: &str,
    message: &Value,
) -> Option<&'a Value> {
    let proj = std::path::Path::new(repo_path).file_name()?.to_str()?;
    let lane_key = message
        .get("lane")
        .and_then(Value::as_str)
        .map(vp_paths::canonical_lane_name)
        .unwrap_or(vp_paths::ROOT_LANE_NAME);
    snapshots.get(proj)?.get(lane_key)
}

/// 共有メニューの項目（data）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreoMenuAction {
    CopyId,
    OpenInCreo,
    Push,
    Pull,
}

impl CreoMenuAction {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::CopyId => "ID をコピー",
            Self::OpenInCreo => "Creo で開く",
            Self::Push => "Creo へ同期",
            Self::Pull => "Creo から再読込",
        }
    }

    #[must_use]
    pub const fn icon(self) -> CreoIconName {
        match self {
            Self::CopyId => CreoIconName::Copy,
            Self::OpenInCreo => CreoIconName::ExternalLink,
            Self::Push => CreoIconName::ArrowUp,
            Self::Pull => CreoIconName::ArrowDown,
        }
    }
}

/// 保存済み item の共有メニュー（calculation）。再読込は daemon が断る item には出さない — 画像（Creo 側は
/// 説明文 + 添付）と、元ファイルのある draw.io（元ファイルが正本）。
#[must_use]
pub fn creo_menu_actions(item: &BoardItem) -> Vec<CreoMenuAction> {
    let mut actions = vec![
        CreoMenuAction::CopyId,
        CreoMenuAction::OpenInCreo,
        CreoMenuAction::Push,
    ];
    let image = item.content_type.eq_ignore_ascii_case("image");
    let drawio_with_source = item.content_type.eq_ignore_ascii_case("drawio")
        && item.source_path.as_deref().is_some_and(|p| !p.is_empty());
    if !image && !drawio_with_source {
        actions.push(CreoMenuAction::Pull);
    }
    actions
}

/// 実行中の Creo 操作の文言（calculation）。
#[must_use]
pub fn creo_busy_label(method: &str) -> &'static str {
    match method {
        METHOD_CREORIZE => "保存中…",
        METHOD_CREO_PULL => "再読込中…",
        _ => "同期中…",
    }
}

#[must_use]
pub fn item_label(item: &BoardItem, index: usize) -> String {
    if let Some(title) = item.title.as_deref().filter(|s| !s.trim().is_empty()) {
        return format!("#{} {}", index + 1, truncate_label(title.trim(), 24));
    }
    if item.content_type.trim().eq_ignore_ascii_case("image") {
        if let Some(name) = item
            .source_path
            .as_deref()
            .and_then(|p| std::path::Path::new(p).file_name())
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
        {
            return format!("#{} {}", index + 1, truncate_label(name, 24));
        }
        return format!("#{} {}", index + 1, content_type_badge(item));
    }
    let first_line = item
        .content
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("<!") && !l.starts_with("<html"))
        .map(|l| l.trim_start_matches('#').trim())
        .filter(|l| !l.is_empty());
    match first_line {
        Some(line) => format!("#{} {}", index + 1, truncate_label(line, 20)),
        None => format!("#{} {}", index + 1, content_type_badge(item)),
    }
}

fn truncate_label(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

// ---------------------------------------------------------------------------
// History サムネ帯（フィルムストリップ）: 構造シルエット分類と Cursor 配色（純関数）
// ---------------------------------------------------------------------------

/// サムネ左のミニ図版が表す構造シルエット。本文を縮小描画せず、形だけを伝える。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoardThumbnailKind {
    Diff,
    Table,
    Diagram,
    Image,
    UiLayout,
    Code,
    Document,
}

fn is_markdown_type(ct: &str) -> bool {
    matches!(ct, "markdown" | "md")
}

/// タイトルに単語として `diff` を含むか（`difficulty` のような部分一致は除く）。
/// 区切りは ASCII 英数字以外。和文に直接続く `のdiff` / `diffレビュー` も単語として拾う。
fn title_names_diff(item: &BoardItem) -> bool {
    item.title.as_deref().is_some_and(|t| {
        t.split(|c: char| !c.is_ascii_alphanumeric())
            .any(|w| w.eq_ignore_ascii_case("diff"))
    })
}

/// unified diff の hunk 見出し（`@@ … @@`）か、`--- ` 行の直後に `+++ ` 行が続く行対を含むか。
/// Markdown の区切り線 `---` は後ろに空白と path を持たないので行対にならない。
fn contains_diff_hunk(src: &str) -> bool {
    let mut prev_minus = false;
    for line in src.lines() {
        if line.starts_with("@@ ") && line[3..].contains(" @@") {
            return true;
        }
        if prev_minus && line.starts_with("+++ ") {
            return true;
        }
        prev_minus = line.starts_with("--- ");
    }
    false
}

/// Board item の構造シルエットを決める。判定は上から順に優先する
/// （Diff → Table → Diagram → UiLayout → Code → Document）。
#[must_use]
pub fn classify_board_thumbnail(item: &BoardItem) -> BoardThumbnailKind {
    let ct = item.content_type.trim().to_ascii_lowercase();
    // html / svg / mermaid / drawio / image は型そのものが形を決めるので、本文の行頭パターンでは Diff にしない。
    let markup = matches!(ct.as_str(), "html" | "svg" | "mermaid" | "drawio" | "image");
    let blocks = if is_markdown_type(&ct) {
        parse_markdown(&item.content)
    } else {
        Vec::new()
    };
    let fence_is_diff = blocks.iter().any(|b| {
        matches!(b, MarkdownBlock::CodeBlock { lang: Some(lang), .. }
            if lang.trim().eq_ignore_ascii_case("diff") || lang.trim().eq_ignore_ascii_case("patch"))
    });
    if matches!(ct.as_str(), "diff" | "patch")
        || title_names_diff(item)
        || fence_is_diff
        || (!markup && contains_diff_hunk(&item.content))
    {
        return BoardThumbnailKind::Diff;
    }
    if blocks
        .iter()
        .any(|b| matches!(b, MarkdownBlock::Table { .. }))
    {
        return BoardThumbnailKind::Table;
    }
    let has_mermaid_fence = blocks.iter().any(|b| {
        matches!(b, MarkdownBlock::CodeBlock { lang: Some(lang), .. }
            if lang.trim().eq_ignore_ascii_case("mermaid"))
    });
    if ct == "image" {
        return BoardThumbnailKind::Image;
    }
    if matches!(ct.as_str(), "mermaid" | "svg" | "drawio") || has_mermaid_fence {
        return BoardThumbnailKind::Diagram;
    }
    if ct == "html" {
        return BoardThumbnailKind::UiLayout;
    }
    if matches!(ct.as_str(), "json" | "code" | "log") {
        return BoardThumbnailKind::Code;
    }
    // Markdown は本文の半分以上がコードブロックなら Code 主体とみなす。
    let code_chars: usize = blocks
        .iter()
        .filter_map(|b| match b {
            MarkdownBlock::CodeBlock { code, .. } => Some(code.trim().chars().count()),
            _ => None,
        })
        .sum();
    let total_chars = item.content.trim().chars().count();
    if code_chars > 0 && code_chars * 2 >= total_chars {
        return BoardThumbnailKind::Code;
    }
    BoardThumbnailKind::Document
}

/// サムネ下段の種別サブラベル（入れ物 · 構造）。Markdown は構造を、その他は型名を示す。
#[must_use]
pub fn board_thumbnail_sublabel(item: &BoardItem) -> String {
    let ct = item.content_type.trim().to_ascii_lowercase();
    let kind = classify_board_thumbnail(item);
    if is_markdown_type(&ct) {
        return match kind {
            BoardThumbnailKind::Diff => "MD · Diff",
            BoardThumbnailKind::Table => "MD · Table",
            BoardThumbnailKind::Diagram => "MD · Mermaid",
            BoardThumbnailKind::Code => "MD · Code",
            BoardThumbnailKind::UiLayout
            | BoardThumbnailKind::Image
            | BoardThumbnailKind::Document => "Markdown",
        }
        .to_string();
    }
    // 型名は 3 段目のピル（content_type_badge）と揃え、ピルが Text に丸める diff / patch / log だけ名乗り直す。
    let type_label = match ct.as_str() {
        "diff" | "patch" => return "Diff".to_string(),
        "log" => "Log",
        _ => content_type_badge(item),
    };
    if kind == BoardThumbnailKind::Diff {
        format!("{type_label} · Diff")
    } else {
        type_label.to_string()
    }
}

/// サムネカードの配色。Cursor（選択中）は brand 色を使わない中立の surface / text token で、一段浮いた面にする。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BoardThumbnailCardStyle {
    pub bg: Rgb,
    pub border: Rgb,
    pub title_color: Rgb,
    pub title_weight: gpui::FontWeight,
    /// カード全体の明瞭度（1.0 = 減光なし）。非選択は地に沈める。
    pub opacity: f32,
    /// 左ミニ図版ステージの背景。
    pub stage_bg: Rgb,
}

/// 非選択カードの減光率。
const THUMB_IDLE_OPACITY: f32 = 0.62;
/// 非選択カードを hover した時の減光率（押せる手触りを出す）。
const THUMB_HOVER_OPACITY: f32 = 0.88;

#[must_use]
pub fn board_thumbnail_card_style(
    theme: &CreoTheme,
    selected: bool,
    hovered: bool,
) -> BoardThumbnailCardStyle {
    if selected {
        return BoardThumbnailCardStyle {
            bg: theme.surface_surface,
            border: theme.surface_border,
            title_color: theme.text_primary,
            title_weight: gpui::FontWeight::SEMIBOLD,
            opacity: 1.0,
            stage_bg: theme.surface_bg_base,
        };
    }
    BoardThumbnailCardStyle {
        bg: theme.surface_bg_base,
        border: if hovered {
            theme.surface_border
        } else {
            theme.surface_border_subtle
        },
        title_color: theme.text_secondary,
        title_weight: gpui::FontWeight::NORMAL,
        opacity: if hovered {
            THUMB_HOVER_OPACITY
        } else {
            THUMB_IDLE_OPACITY
        },
        stage_bg: theme.surface_bg_subtle,
    }
}

// ---------------------------------------------------------------------------
// Theme-Synced HTML Wrapper (Zero Hardcoded Colors — Derived from CreoTheme)
// ---------------------------------------------------------------------------

#[must_use]
pub fn rgb_to_css(c: Rgb) -> String {
    if c.a == 255 {
        format!("#{:02x}{:02x}{:02x}", c.r, c.g, c.b)
    } else {
        format!(
            "rgba({}, {}, {}, {:.3})",
            c.r,
            c.g,
            c.b,
            f32::from(c.a) / 255.0
        )
    }
}

#[must_use]
pub fn theme_css_variables(theme: &CreoTheme) -> String {
    format!(
        ":root{{\
        --color-surface-bg-base:{bg_base};\
        --color-surface-bg-subtle:{bg_subtle};\
        --color-surface-bg-emphasis:{bg_emphasis};\
        --color-surface-surface:{surface};\
        --color-surface-border:{border};\
        --color-surface-border-subtle:{border_subtle};\
        --color-text-primary:{text_primary};\
        --color-text-secondary:{text_secondary};\
        --color-text-tertiary:{text_tertiary};\
        --color-brand-primary:{brand_primary};\
        --color-brand-primary-subtle:{brand_subtle};\
        --color-semantic-info:{sem_info};\
        --color-semantic-success:{sem_success};\
        --color-semantic-warning:{sem_warning};\
        --color-semantic-error:{sem_error};\
        }}",
        bg_base = rgb_to_css(theme.surface_bg_base),
        bg_subtle = rgb_to_css(theme.surface_bg_subtle),
        bg_emphasis = rgb_to_css(theme.surface_bg_emphasis),
        surface = rgb_to_css(theme.surface_surface),
        border = rgb_to_css(theme.surface_border),
        border_subtle = rgb_to_css(theme.surface_border_subtle),
        text_primary = rgb_to_css(theme.text_primary),
        text_secondary = rgb_to_css(theme.text_secondary),
        text_tertiary = rgb_to_css(theme.text_tertiary),
        brand_primary = rgb_to_css(theme.brand_primary),
        brand_subtle = rgb_to_css(theme.brand_primary_subtle),
        sem_info = rgb_to_css(theme.semantic_info),
        sem_success = rgb_to_css(theme.semantic_success),
        sem_warning = rgb_to_css(theme.semantic_warning),
        sem_error = rgb_to_css(theme.semantic_error),
    )
}

const BOARD_BASE_STYLE: &str = r#"
html,body{margin:0;padding:16px 20px;background:var(--color-surface-bg-base);
color:var(--color-text-primary);font-size:13px;line-height:1.6;
font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,sans-serif;}
h1{font-size:1.55rem;font-weight:600;margin:0 0 .5rem;color:var(--color-text-primary);}
h2{font-size:1.25rem;font-weight:600;margin:1.1rem 0 .45rem;}
h3{font-size:1.05rem;font-weight:600;margin:.9rem 0 .35rem;}
p{margin:.5rem 0;color:var(--color-text-secondary);}
code{background:var(--color-surface-surface);padding:1px 5px;border-radius:4px;
font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;font-size:.9em;}
pre{background:var(--color-surface-surface);padding:12px;border-radius:6px;overflow-x:auto;
border:1px solid var(--color-surface-border-subtle);}
pre code{background:transparent;padding:0;}
a{color:var(--color-brand-primary);}
ul,ol{padding-left:1.5em;margin:.5rem 0;}
blockquote{border-left:3px solid var(--color-brand-primary);margin:.5rem 0;padding:0 1em;
color:var(--color-text-tertiary);}
table{border-collapse:collapse;margin:.6rem 0;width:100%;}
th,td{border:1px solid var(--color-surface-border-subtle);padding:6px 10px;text-align:left;}
th{font-weight:600;color:var(--color-text-primary);background:var(--color-surface-bg-subtle);}
hr{border:0;border-top:1px solid var(--color-surface-border-subtle);margin:1rem 0;}
img,svg{max-width:100%;height:auto;}
.vp-svg-stage{min-height:calc(100vh - 32px);display:flex;align-items:center;justify-content:center;}
.vp-mermaid-card{margin:.75rem 0;border:1px solid var(--color-surface-border-subtle);
border-radius:8px;background:var(--color-surface-bg-subtle);overflow:hidden;}
.vp-mermaid-bar{display:flex;align-items:center;justify-content:space-between;padding:6px 12px;
border-bottom:1px solid var(--color-surface-border-subtle);font-size:11px;color:var(--color-text-tertiary);}
.vp-mermaid-bar button{background:var(--color-surface-surface);color:var(--color-text-primary);
border:1px solid var(--color-surface-border);border-radius:4px;padding:2px 8px;font-size:11px;cursor:pointer;}
.vp-mermaid-stage{padding:14px;overflow-x:auto;}
.vp-mermaid-src{margin:0;border:0;border-top:1px solid var(--color-surface-border-subtle);border-radius:0;}
"#;

const MERMAID_LITE_SCRIPT: &str = r#"
(function(){
  function esc(s){return String(s).replace(/&/g,'&amp;').replace(/</g,'&lt;').replace(/>/g,'&gt;').replace(/"/g,'&quot;');}
  function parseLabel(tok){
    var m=tok.match(/^([A-Za-z0-9_.-]+)\s*(?:\[\s*"?([^"\]]+)"?\s*\]|\(\s*"?([^"\)]+)"?\s*\)|\{\s*"?([^"\}]+)"?\s*\})?$/);
    if(!m) return null;
    return {id:m[1], label:(m[2]||m[3]||m[4]||m[1]).trim()};
  }
  function renderFlowchart(lines){
    var nodes=new Map(), edges=[], horizontal=false;
    var header=(lines[0]||'').toUpperCase();
    if(header.indexOf('LR')>=0||header.indexOf('RL')>=0) horizontal=true;
    for(var i=1;i<lines.length;i++){
      var line=lines[i].trim();
      if(!line||line.startsWith('%%')||line.startsWith('subgraph')||line==='end'||line.startsWith('classDef')||line.startsWith('style')) continue;
      var arrow=line.match(/^(.+?)\s*(?:-->|-.->|==>|---)\s*(?:\|([^|]+)\|\s*)?(.+)$/);
      if(arrow){
        var a=parseLabel(arrow[1].trim()), b=parseLabel(arrow[3].trim());
        if(a&&b){
          if(!nodes.has(a.id)||a.label!==a.id) nodes.set(a.id,a.label);
          if(!nodes.has(b.id)||b.label!==b.id) nodes.set(b.id,b.label);
          edges.push({from:a.id,to:b.id,label:(arrow[2]||'').trim()});
        }
      }
    }
    if(nodes.size===0) return null;
    var ids=Array.from(nodes.keys());
    var boxW=160, boxH=42, gap=46;
    var pos=new Map();
    ids.forEach(function(id,idx){
      var x=horizontal?20+idx*(boxW+gap):24+(idx%3)*(boxW+28);
      var y=horizontal?28+(idx%2)*76:20+Math.floor(idx/3)*(boxH+gap);
      pos.set(id,{x:x,y:y});
    });
    var maxX=0,maxY=0;
    pos.forEach(function(p){maxX=Math.max(maxX,p.x+boxW+24);maxY=Math.max(maxY,p.y+boxH+24);});
    var svg=['<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 '+maxX+' '+maxY+'" width="'+maxX+'" height="'+maxY+'">'];
    svg.push('<defs><marker id="vp-arr" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0,1 L10,5 L0,9 z" fill="var(--color-brand-primary)"/></marker></defs>');
    edges.forEach(function(e){
      var p1=pos.get(e.from), p2=pos.get(e.to);
      if(!p1||!p2) return;
      var x1=p1.x+boxW/2, y1=p1.y+boxH/2, x2=p2.x+boxW/2, y2=p2.y+boxH/2;
      svg.push('<line x1="'+x1+'" y1="'+y1+'" x2="'+x2+'" y2="'+y2+'" stroke="var(--color-brand-primary)" stroke-width="1.6" marker-end="url(#vp-arr)" opacity="0.85"/>');
      if(e.label){
        var mx=(x1+x2)/2, my=(y1+y2)/2-6;
        svg.push('<text x="'+mx+'" y="'+my+'" text-anchor="middle" font-size="11" fill="var(--color-text-secondary)">'+esc(e.label)+'</text>');
      }
    });
    ids.forEach(function(id){
      var p=pos.get(id), lbl=nodes.get(id)||id;
      svg.push('<rect x="'+p.x+'" y="'+p.y+'" width="'+boxW+'" height="'+boxH+'" rx="8" fill="var(--color-surface-surface)" stroke="var(--color-brand-primary)" stroke-width="1.4"/>');
      svg.push('<text x="'+(p.x+boxW/2)+'" y="'+(p.y+boxH/2+4)+'" text-anchor="middle" font-size="12" fill="var(--color-text-primary)">'+esc(lbl.slice(0,22))+'</text>');
    });
    svg.push('</svg>');
    return svg.join('');
  }
  function renderSequence(lines){
    var actors=[], msgs=[];
    for(var i=1;i<lines.length;i++){
      var l=lines[i].trim();
      var p=l.match(/^(?:participant|actor)\s+([A-Za-z0-9_.-]+)/);
      if(p&&actors.indexOf(p[1])<0){actors.push(p[1]);continue;}
      var m=l.match(/^([A-Za-z0-9_.-]+)\s*-+>>?\s*([A-Za-z0-9_.-]+)\s*:\s*(.*)$/);
      if(m){
        if(actors.indexOf(m[1])<0) actors.push(m[1]);
        if(actors.indexOf(m[2])<0) actors.push(m[2]);
        msgs.push({from:m[1],to:m[2],text:m[3].trim()});
      }
    }
    if(actors.length===0) return null;
    var colW=160, w=Math.max(340,actors.length*colW+40), h=90+msgs.length*44;
    var svg=['<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 '+w+' '+h+'" width="'+w+'" height="'+h+'">'];
    svg.push('<defs><marker id="vp-seq" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M0,1 L10,5 L0,9 z" fill="var(--color-brand-primary)"/></marker></defs>');
    var xOf=function(a){return 20+actors.indexOf(a)*colW+colW/2;};
    actors.forEach(function(a){
      var cx=xOf(a);
      svg.push('<rect x="'+(cx-56)+'" y="14" width="112" height="32" rx="6" fill="var(--color-surface-surface)" stroke="var(--color-brand-primary)"/>');
      svg.push('<text x="'+cx+'" y="34" text-anchor="middle" font-size="12" fill="var(--color-text-primary)">'+esc(a)+'</text>');
      svg.push('<line x1="'+cx+'" y1="46" x2="'+cx+'" y2="'+(h-16)+'" stroke="var(--color-surface-border)" stroke-dasharray="4 4"/>');
    });
    msgs.forEach(function(m,idx){
      var y=78+idx*42, x1=xOf(m.from), x2=xOf(m.to);
      svg.push('<line x1="'+x1+'" y1="'+y+'" x2="'+x2+'" y2="'+y+'" stroke="var(--color-brand-primary)" stroke-width="1.5" marker-end="url(#vp-seq)"/>');
      svg.push('<text x="'+((x1+x2)/2)+'" y="'+(y-6)+'" text-anchor="middle" font-size="11" fill="var(--color-text-secondary)">'+esc(m.text.slice(0,36))+'</text>');
    });
    svg.push('</svg>');
    return svg.join('');
  }
  document.querySelectorAll('.vp-mermaid-card').forEach(function(card){
    var srcEl=card.querySelector('.vp-mermaid-src code');
    var stage=card.querySelector('.vp-mermaid-stage');
    var toggle=card.querySelector('[data-toggle-src]');
    var pre=card.querySelector('.vp-mermaid-src');
    if(!srcEl||!stage) return;
    var text=srcEl.textContent||'';
    var lines=text.split(/\r?\n/).filter(function(l){return l.trim().length>0;});
    var first=(lines[0]||'').trim().toLowerCase();
    var svg=null;
    if(first.startsWith('flowchart')||first.startsWith('graph')) svg=renderFlowchart(lines);
    else if(first.startsWith('sequencediagram')) svg=renderSequence(lines);
    if(svg){
      stage.innerHTML=svg;
      if(pre) pre.hidden=true;
    }else{
      stage.innerHTML='<p style="margin:0;font-size:12px;color:var(--color-text-tertiary)">Mermaid ソース表示（オフライン描画フォールバック）</p>';
      if(pre) pre.hidden=false;
    }
    if(toggle&&pre){
      toggle.addEventListener('click',function(){pre.hidden=!pre.hidden;});
    }
  });
})();
"#;

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn is_full_html_document(src: &str) -> bool {
    let trimmed = src.trim_start();
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("<!doctype") || lower.starts_with("<html")
}

/// Locate the closing `>` of the first `<tag_name ...>` outside HTML comments,
/// requiring a tag-name boundary (`>` or ASCII whitespace) so `<header>` never matches `<head>`.
fn find_open_tag_end(src: &str, tag_name: &str) -> Option<usize> {
    let bytes = src.as_bytes();
    let tag_bytes = tag_name.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"<!--") {
            if let Some(end_rel) = src[i + 4..].find("-->") {
                i = i + 4 + end_rel + 3;
                continue;
            }
            return None;
        }
        if bytes[i] == b'<'
            && i + 1 + tag_bytes.len() < bytes.len()
            && bytes[i + 1..i + 1 + tag_bytes.len()].eq_ignore_ascii_case(tag_bytes)
        {
            let boundary = bytes[i + 1 + tag_bytes.len()];
            if boundary == b'>' || boundary.is_ascii_whitespace() {
                let mut j = i + 1 + tag_bytes.len();
                while j < bytes.len() {
                    if bytes[j] == b'>' {
                        return Some(j + 1);
                    }
                    j += 1;
                }
                return None;
            }
        }
        i += 1;
    }
    None
}

fn inject_into_full_html_document(src: &str, head_injection: &str) -> String {
    if let Some(insert_at) = find_open_tag_end(src, "head") {
        let mut out = String::with_capacity(src.len() + head_injection.len());
        out.push_str(&src[..insert_at]);
        out.push_str(head_injection);
        out.push_str(&src[insert_at..]);
        return out;
    }
    if let Some(insert_at) = find_open_tag_end(src, "html") {
        let mut out = String::with_capacity(src.len() + head_injection.len() + 13);
        out.push_str(&src[..insert_at]);
        out.push_str("<head>");
        out.push_str(head_injection);
        out.push_str("</head>");
        out.push_str(&src[insert_at..]);
        return out;
    }
    format!("{head_injection}{src}")
}

fn render_mermaid_card_html(code: &str) -> String {
    format!(
        r#"<div class="vp-mermaid-card"><div class="vp-mermaid-bar"><span>Mermaid Diagram</span><button type="button" data-toggle-src>Source</button></div><div class="vp-mermaid-stage"></div><pre class="vp-mermaid-src"><code>{}</code></pre></div>"#,
        escape_html(code)
    )
}

fn render_markdown_with_mermaid_body(src: &str) -> String {
    let blocks = parse_markdown(src);
    let mut body = String::new();
    for block in blocks {
        match block {
            MarkdownBlock::Heading { level, text } => {
                let tag = match level {
                    1 => "h1",
                    2 => "h2",
                    3 => "h3",
                    _ => "h4",
                };
                body.push_str(&format!("<{tag}>{}</{tag}>", escape_html(&text)));
            }
            MarkdownBlock::Paragraph(text) => {
                body.push_str(&format!("<p>{}</p>", escape_html(&text)));
            }
            MarkdownBlock::List { ordered, items } => {
                let tag = if ordered { "ol" } else { "ul" };
                body.push_str(&format!("<{tag}>"));
                for item in items {
                    body.push_str(&format!("<li>{}</li>", escape_html(&item)));
                }
                body.push_str(&format!("</{tag}>"));
            }
            MarkdownBlock::Blockquote(text) => {
                body.push_str(&format!(
                    "<blockquote>{}</blockquote>",
                    escape_html(&text).replace('\n', "<br>")
                ));
            }
            MarkdownBlock::Table { headers, rows } => {
                body.push_str("<table><thead><tr>");
                for h in headers {
                    body.push_str(&format!("<th>{}</th>", escape_html(&h)));
                }
                body.push_str("</tr></thead><tbody>");
                for row in rows {
                    body.push_str("<tr>");
                    for cell in row {
                        body.push_str(&format!("<td>{}</td>", escape_html(&cell)));
                    }
                    body.push_str("</tr>");
                }
                body.push_str("</tbody></table>");
            }
            MarkdownBlock::CodeBlock { lang, code } => {
                if lang
                    .as_deref()
                    .is_some_and(|l| l.trim().eq_ignore_ascii_case("mermaid"))
                {
                    body.push_str(&render_mermaid_card_html(&code));
                } else {
                    body.push_str(&format!("<pre><code>{}</code></pre>", escape_html(&code)));
                }
            }
            MarkdownBlock::ThematicBreak => {
                body.push_str("<hr>");
            }
        }
    }
    body
}

#[must_use]
pub fn wrap_board_html(item: &BoardItem, kind: BoardWebViewKind, theme: &CreoTheme) -> String {
    let vars = theme_css_variables(theme);
    let csp = format!(
        r#"<meta http-equiv="Content-Security-Policy" content="{CONTENT_SECURITY_POLICY}">"#
    );
    match kind {
        BoardWebViewKind::Html => {
            if is_full_html_document(&item.content) {
                let injection = format!(r#"{csp}<style data-vp-theme>{vars}</style>"#);
                inject_into_full_html_document(&item.content, &injection)
            } else {
                format!(
                    r#"<!DOCTYPE html><html><head><meta charset="utf-8">{csp}<style>{vars}{BOARD_BASE_STYLE}</style></head><body>{}</body></html>"#,
                    item.content
                )
            }
        }
        BoardWebViewKind::Svg => {
            format!(
                r#"<!DOCTYPE html><html><head><meta charset="utf-8">{csp}<style>{vars}{BOARD_BASE_STYLE}</style></head><body><div class="vp-svg-stage">{}</div></body></html>"#,
                item.content
            )
        }
        BoardWebViewKind::Mermaid => {
            let card = render_mermaid_card_html(&item.content);
            format!(
                r#"<!DOCTYPE html><html><head><meta charset="utf-8">{csp}<style>{vars}{BOARD_BASE_STYLE}</style></head><body>{card}<script>{MERMAID_LITE_SCRIPT}</script></body></html>"#
            )
        }
        BoardWebViewKind::MarkdownWithMermaid => {
            let body = render_markdown_with_mermaid_body(&item.content);
            format!(
                r#"<!DOCTYPE html><html><head><meta charset="utf-8">{csp}<style>{vars}{BOARD_BASE_STYLE}</style></head><body>{body}<script>{MERMAID_LITE_SCRIPT}</script></body></html>"#
            )
        }
        // 描画状態を持たない経路（Browser 書き出し等）はページ一覧の案内にする。
        // Board 上の表示は `drawio_stage_html` / `drawio_notice_html` を描画状態から選ぶ。
        BoardWebViewKind::Drawio => match crate::drawio::parse_drawio_pages(&item.content) {
            Ok(pages) => drawio_notice_html(
                &pages,
                "SVG は Board 上で draw.io デスクトップアプリから書き出して表示します",
                theme,
            ),
            Err(reason) => drawio_notice_html(&[], &reason, theme),
        },
    }
}

/// draw.io ステージ固有の見た目（白い「紙」・ズームバー）。Board の基本スタイルの後に足す。
const DRAWIO_STAGE_STYLE: &str = r#"
html,body.vp-drawio{padding:0;height:100%;overflow:hidden;}
.vp-drawio-toolbar{position:fixed;top:8px;right:8px;z-index:2;display:flex;gap:4px;align-items:center;
padding:4px;border-radius:6px;background:var(--color-surface-bg-subtle);
border:1px solid var(--color-surface-border-subtle);}
.vp-drawio-toolbar button{background:var(--color-surface-surface);color:var(--color-text-primary);
border:1px solid var(--color-surface-border);border-radius:4px;padding:2px 8px;font-size:11px;cursor:pointer;}
.vp-drawio-toolbar span{min-width:44px;text-align:center;font-size:11px;color:var(--color-text-secondary);}
#vp-drawio-viewport{position:absolute;inset:0;overflow:hidden;cursor:grab;touch-action:none;}
#vp-drawio-viewport.dragging{cursor:grabbing;}
#vp-drawio-paper{position:absolute;left:0;top:0;transform-origin:0 0;background:#fff;
border-radius:4px;box-shadow:0 1px 6px rgba(0,0,0,.35);padding:12px;}
#vp-drawio-paper img{display:block;max-width:none;height:auto;user-select:none;-webkit-user-drag:none;}
.vp-drawio-notice{max-width:520px;margin:32px auto;padding:16px 20px;border-radius:8px;
background:var(--color-surface-bg-subtle);border:1px solid var(--color-surface-border-subtle);}
.vp-drawio-notice ol{color:var(--color-text-secondary);}
"#;

/// ズーム（ボタン / Cmd・Ctrl + ホイール / キー）とパン（ドラッグ / ホイール）。外部通信なし。
const DRAWIO_STAGE_SCRIPT: &str = r#"
(function(){
var vp=document.getElementById('vp-drawio-viewport'),paper=document.getElementById('vp-drawio-paper'),
img=document.getElementById('vp-drawio-img'),label=document.getElementById('vp-zoom-label');
var s=1,tx=0,ty=0,MIN=0.1,MAX=8;
function apply(){paper.style.transform='translate('+tx+'px,'+ty+'px) scale('+s+')';
label.textContent=Math.round(s*100)+'%';}
function zoomAt(f,cx,cy){var n=Math.min(MAX,Math.max(MIN,s*f));tx=cx-(cx-tx)*n/s;ty=cy-(cy-ty)*n/s;s=n;apply();}
function center(){zoomAt(1,0,0);var r=vp.getBoundingClientRect();
tx=(r.width-paper.offsetWidth*s)/2;ty=(r.height-paper.offsetHeight*s)/2;apply();}
function fit(){var r=vp.getBoundingClientRect(),w=paper.offsetWidth||1,h=paper.offsetHeight||1;
s=Math.min(MAX,Math.max(MIN,Math.min((r.width-32)/w,(r.height-32)/h,1)));center();}
function reset(){s=1;center();}
function mid(){var r=vp.getBoundingClientRect();return [r.width/2,r.height/2];}
document.getElementById('vp-zoom-in').onclick=function(){var m=mid();zoomAt(1.25,m[0],m[1]);};
document.getElementById('vp-zoom-out').onclick=function(){var m=mid();zoomAt(0.8,m[0],m[1]);};
document.getElementById('vp-zoom-fit').onclick=fit;
document.getElementById('vp-zoom-reset').onclick=reset;
vp.addEventListener('wheel',function(e){e.preventDefault();var r=vp.getBoundingClientRect();
if(e.ctrlKey||e.metaKey){zoomAt(Math.exp(-e.deltaY*0.002),e.clientX-r.left,e.clientY-r.top);}
else{tx-=e.deltaX;ty-=e.deltaY;apply();}},{passive:false});
var drag=null;
vp.addEventListener('pointerdown',function(e){drag={x:e.clientX,y:e.clientY,tx:tx,ty:ty};
vp.setPointerCapture(e.pointerId);vp.classList.add('dragging');});
vp.addEventListener('pointermove',function(e){if(!drag)return;tx=drag.tx+e.clientX-drag.x;
ty=drag.ty+e.clientY-drag.y;apply();});
function end(){drag=null;vp.classList.remove('dragging');}
vp.addEventListener('pointerup',end);vp.addEventListener('pointercancel',end);
document.addEventListener('keydown',function(e){var m=mid();
if(e.key==='+'||e.key==='='){zoomAt(1.25,m[0],m[1]);}else if(e.key==='-'){zoomAt(0.8,m[0],m[1]);}
else if(e.key==='0'){reset();}else if(e.key==='f'||e.key==='F'){fit();}});
if(img.complete){fit();}else{img.addEventListener('load',fit);}
window.addEventListener('resize',fit);
})();
"#;

/// 書き出した 1 ページの SVG を、ズーム・パン付きのステージにする。
/// SVG は `<img>` の data URI として載せる（画像としての SVG はスクリプトを実行しない）。
#[must_use]
pub fn drawio_stage_html(render: &crate::drawio::DrawioRender, theme: &CreoTheme) -> String {
    use base64::Engine as _;
    let vars = theme_css_variables(theme);
    let csp = format!(
        r#"<meta http-equiv="Content-Security-Policy" content="{CONTENT_SECURITY_POLICY}">"#
    );
    match render {
        crate::drawio::DrawioRender::Svg(svg) => {
            let b64 = base64::engine::general_purpose::STANDARD.encode(svg.as_bytes());
            format!(
                r#"<!DOCTYPE html><html><head><meta charset="utf-8">{csp}<style>{vars}{BOARD_BASE_STYLE}{DRAWIO_STAGE_STYLE}</style></head><body class="vp-drawio"><div class="vp-drawio-toolbar" role="toolbar" aria-label="ズーム"><button id="vp-zoom-out" aria-label="縮小">−</button><span id="vp-zoom-label">100%</span><button id="vp-zoom-in" aria-label="拡大">＋</button><button id="vp-zoom-fit" aria-label="全体を表示">Fit</button><button id="vp-zoom-reset" aria-label="等倍">1:1</button></div><div id="vp-drawio-viewport"><div id="vp-drawio-paper"><img id="vp-drawio-img" alt="draw.io page" src="data:image/svg+xml;base64,{b64}"></div></div><script>{DRAWIO_STAGE_SCRIPT}</script></body></html>"#
            )
        }
        crate::drawio::DrawioRender::Pending => {
            drawio_notice_html(&[], "draw.io で SVG を書き出しています…", theme)
        }
        crate::drawio::DrawioRender::Unavailable(reason) => drawio_notice_html(&[], reason, theme),
    }
}

/// 描画状態とページ一覧から Board の本文 HTML を選ぶ（calculation）。
/// 描けた SVG は、ページ一覧が取れなくても優先する（隣の SVG での代用など）。
#[must_use]
pub fn drawio_body_html(
    render: &crate::drawio::DrawioRender,
    pages: &Result<Vec<crate::drawio::DrawioPage>, String>,
    theme: &CreoTheme,
) -> String {
    match (render, pages) {
        (crate::drawio::DrawioRender::Unavailable(reason), Ok(pages)) => {
            drawio_notice_html(pages, reason, theme)
        }
        (crate::drawio::DrawioRender::Unavailable(_), Err(reason)) => {
            drawio_notice_html(&[], reason, theme)
        }
        _ => drawio_stage_html(render, theme),
    }
}

/// SVG を出せない時の落ち着いた案内カード（理由とページ一覧）。
#[must_use]
pub fn drawio_notice_html(
    pages: &[crate::drawio::DrawioPage],
    reason: &str,
    theme: &CreoTheme,
) -> String {
    let vars = theme_css_variables(theme);
    let csp = format!(
        r#"<meta http-equiv="Content-Security-Policy" content="{CONTENT_SECURITY_POLICY}">"#
    );
    let mut list = String::new();
    if !pages.is_empty() {
        list.push_str("<p>ページ</p><ol>");
        for page in pages {
            list.push_str(&format!("<li>{}</li>", escape_html(&page.name)));
        }
        list.push_str("</ol>");
    }
    format!(
        r#"<!DOCTYPE html><html><head><meta charset="utf-8">{csp}<style>{vars}{BOARD_BASE_STYLE}{DRAWIO_STAGE_STYLE}</style></head><body><div class="vp-drawio-notice"><h3>Draw.io</h3><p>{}</p>{list}</div></body></html>"#,
        escape_html(reason)
    )
}

#[must_use]
pub fn build_export_html(item: &BoardItem, theme: &CreoTheme) -> String {
    match classify_render_mode(item) {
        BoardRenderMode::ChildWebView(kind) => wrap_board_html(item, kind, theme),
        BoardRenderMode::NativeGpui => {
            let vars = theme_css_variables(theme);
            let body = if item.content_type.trim().eq_ignore_ascii_case("image") {
                let caption = item
                    .title
                    .as_deref()
                    .or_else(|| {
                        item.source_path
                            .as_deref()
                            .and_then(|p| std::path::Path::new(p).file_name())
                            .and_then(|n| n.to_str())
                    })
                    .unwrap_or("Image");
                if item.content.starts_with("data:image/") {
                    format!(
                        "<figure style=\"margin:0;display:flex;flex-direction:column;align-items:center;gap:8px\">\
<img src=\"{}\" alt=\"{}\" style=\"display:block;max-width:100%;height:auto\">\
<figcaption style=\"opacity:.7;font-size:12px\">{}</figcaption></figure>",
                        escape_html(&item.content),
                        escape_html(caption),
                        escape_html(caption),
                    )
                } else {
                    format!(
                        "<p>{}</p>",
                        escape_html(item.source_path.as_deref().unwrap_or(caption))
                    )
                }
            } else if matches!(
                item.content_type.trim().to_ascii_lowercase().as_str(),
                "markdown" | "md"
            ) {
                render_markdown_with_mermaid_body(&item.content)
            } else {
                format!("<pre><code>{}</code></pre>", escape_html(&item.content))
            };
            format!(
                r#"<!DOCTYPE html><html><head><meta charset="utf-8"><style>{vars}{BOARD_BASE_STYLE}</style></head><body>{body}</body></html>"#
            )
        }
    }
}

#[must_use]
pub fn content_fingerprint(theme_id: &str, item: &BoardItem) -> String {
    let mut hasher = Sha256::new();
    hasher.update(theme_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(item.id.as_bytes());
    hasher.update(b"\0");
    hasher.update(item.content_type.as_bytes());
    hasher.update(b"\0");
    hasher.update(item.content.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(32);
    for byte in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn sanitize_filename_token(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(40)
        .collect();
    if clean.is_empty() {
        "item".to_string()
    } else {
        clean
    }
}

// ---------------------------------------------------------------------------
// Lazy wry::build_as_child Host (Main Thread Only)
// ---------------------------------------------------------------------------

pub(crate) struct BoardWebViewHost {
    webview: Option<wry::WebView>,
    visible: bool,
    last_bounds: Option<LogicalRect>,
    loaded_key: Option<String>,
    init_error: Option<String>,
    rt_handle: tokio::runtime::Handle,
}

impl BoardWebViewHost {
    pub(crate) fn new(rt_handle: tokio::runtime::Handle) -> Self {
        Self {
            webview: None,
            visible: false,
            last_bounds: None,
            loaded_key: None,
            init_error: None,
            rt_handle,
        }
    }

    /// 子 WKWebView が握った NSWindow.firstResponder を親 GPUIView へ返す。
    /// GPUIView は acceptsFirstResponder を持たないため、返さないとキー入力・IME が止まる。
    pub(crate) fn focus_parent(&self) {
        if let Some(wv) = self.webview.as_ref()
            && let Err(err) = wv.focus_parent()
        {
            tracing::warn!(%err, "board child webview focus_parent failed");
        }
    }

    pub(crate) fn hide(&mut self) {
        // visible が既に false でも focus が残っている可能性があるので、webview があれば常に返す
        self.focus_parent();
        if self.visible
            && let Some(wv) = self.webview.as_ref()
            && let Err(err) = wv.set_visible(false)
        {
            tracing::warn!(%err, "board child webview set_visible(false) failed");
        }
        self.visible = false;
    }

    pub(crate) fn teardown(&mut self) {
        if let Some(wv) = self.webview.take() {
            let _ = wv.focus_parent();
            let _ = wv.set_visible(false);
            drop(wv);
        }
        self.visible = false;
        self.last_bounds = None;
        self.loaded_key = None;
        self.init_error = None;
    }

    pub(crate) fn clear_init_error(&mut self) {
        self.init_error = None;
    }

    pub(crate) fn sync(
        &mut self,
        window: &Window,
        rect: LogicalRect,
        content_key: &str,
        html: &str,
    ) {
        if !rect.is_valid() {
            self.hide();
            return;
        }
        if self.webview.is_none() {
            if self.init_error.is_some() {
                return;
            }
            let nav_rt = self.rt_handle.clone();
            let win_rt = self.rt_handle.clone();
            let builder = wry::WebViewBuilder::new()
                .with_bounds(rect.to_wry_rect())
                .with_visible(true)
                .with_html(html)
                .with_navigation_handler(move |url| {
                    match classify_navigation_url(&url) {
                        NavigationDecision::AllowInWebView => true,
                        NavigationDecision::OpenExternalBrowser => {
                            let target = url.clone();
                            nav_rt.spawn_blocking(move || {
                                if let Err(err) = webbrowser::open(&target) {
                                    tracing::warn!(url = %target, %err, "failed to open board link externally");
                                }
                            });
                            false
                        }
                        NavigationDecision::Deny => {
                            tracing::debug!(url = %url, "blocked board webview navigation");
                            false
                        }
                    }
                })
                .with_new_window_req_handler(move |url, _features| {
                    if classify_navigation_url(&url) == NavigationDecision::OpenExternalBrowser {
                        let target = url.clone();
                        win_rt.spawn_blocking(move || {
                            if let Err(err) = webbrowser::open(&target) {
                                tracing::warn!(url = %target, %err, "failed to open board popup link externally");
                            }
                        });
                    }
                    wry::NewWindowResponse::Deny
                });

            match builder.build_as_child(window) {
                Ok(wv) => {
                    tracing::info!(?rect, "mounted lazy board child webview");
                    self.webview = Some(wv);
                    self.visible = true;
                    self.last_bounds = Some(rect);
                    self.loaded_key = Some(content_key.to_string());
                    self.init_error = None;
                }
                Err(err) => {
                    tracing::warn!(%err, "failed to mount board child webview");
                    self.init_error = Some(err.to_string());
                }
            }
            return;
        }

        if let Some(wv) = self.webview.as_ref() {
            if self.loaded_key.as_deref() != Some(content_key) {
                if let Err(err) = wv.load_html(html) {
                    tracing::warn!(%err, "board child webview load_html failed");
                } else {
                    self.loaded_key = Some(content_key.to_string());
                }
            }
            if self.last_bounds != Some(rect) {
                if let Err(err) = wv.set_bounds(rect.to_wry_rect()) {
                    tracing::warn!(%err, "board child webview set_bounds failed");
                } else {
                    self.last_bounds = Some(rect);
                }
            }
            if !self.visible {
                if let Err(err) = wv.set_visible(true) {
                    tracing::warn!(%err, "board child webview set_visible(true) failed");
                } else {
                    self.visible = true;
                }
            }
        }
    }
}

impl Drop for BoardWebViewHost {
    fn drop(&mut self) {
        self.teardown();
    }
}

// ---------------------------------------------------------------------------
// BoardUiState Owned by VpShell
// ---------------------------------------------------------------------------

pub(crate) struct BoardUiState {
    pub(crate) open: bool,
    pub(crate) width_mode: BoardWidthMode,
    pub(crate) selected_item_by_lane: std::collections::HashMap<String, String>,
    pub(crate) confirm_clear: bool,
    pub(crate) copied_item_id: Option<String>,
    pub(crate) last_fetched_lane: Option<String>,
    pub(crate) scroll: ScrollHandle,
    /// History サムネ帯（横 1 列フィルムストリップ）の横スクロール位置。
    pub(crate) history_scroll: ScrollHandle,
    /// 最後にサムネ帯を寄せた先（lane + item id）。選択が変わった時だけ scroll_to_item する。
    pub(crate) history_scrolled_to: Option<String>,
    pub(crate) text_cache: SelectableTextCache,
    pub(crate) webview_host: Rc<RefCell<BoardWebViewHost>>,
    pub(crate) drawio: DrawioBoardState,
    /// 現在 Board で表示中の image item（1 枚だけ保持し、切替・閉鎖時に原寸を解放する）
    pub(crate) image_viewer: BoardImageState,
    /// ピン失敗・daemon エラー等の控えめなインライン通知（閉じるか次の board_updated で消える）
    pub(crate) notice: Option<String>,
    /// `mem_…` チップの共有メニューを開いている item。開いている間は子 WebView を隠す（GPUI の浮き要素は
    /// native の WebView の下に潜るため）
    pub(crate) creo_menu_item: Option<String>,
    /// 実行中の Creo 操作（item id → daemon method）。連打抑止とローディング表示に使う
    pub(crate) creo_pending: std::collections::HashMap<String, String>,
    /// `ID をコピー` を押した直後の item（メニューの文言で知らせる）
    pub(crate) creo_copied_item: Option<String>,
}

/// Board の `image` item を GPUI で直接描く状態（表示中の 1 枚だけを保持）。
#[derive(Default)]
pub(crate) struct BoardImageState {
    pub(crate) item_id: Option<String>,
    /// `board_update` による `source_path` / `thumb` 変更を検知する署名 `(source_path, hash(content))`
    pub(crate) item_signature: Option<(Option<String>, u64)>,
    pub(crate) file_key: Option<crate::chat::media::ImageFileKey>,
    pub(crate) last_checked: Option<std::time::Instant>,
    pub(crate) generation: u64,
    pub(crate) loading: bool,
    pub(crate) status: BoardImageStatus,
}

#[derive(Default, Clone)]
pub(crate) enum BoardImageStatus {
    #[default]
    Empty,
    /// 元ファイルから原寸で表示中
    Original(Arc<gpui::Image>),
    /// 元ファイルが無いため縮小版 `thumb` で表示中
    ThumbFallback(Arc<gpui::Image>),
    /// 元ファイル・`thumb` のどちらも表示できない
    Unavailable(String),
}

impl BoardImageStatus {
    fn into_image(self) -> Option<Arc<gpui::Image>> {
        match self {
            Self::Original(img) | Self::ThumbFallback(img) => Some(img),
            Self::Empty | Self::Unavailable(_) => None,
        }
    }
}

fn board_image_item_signature(item: &BoardItem) -> (Option<String>, u64) {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    item.content.hash(&mut hasher);
    (item.source_path.clone(), hasher.finish())
}

impl BoardImageState {
    /// 保持している画像を返し、進行中の古いロードも世代更新で無効化する。
    /// 呼び出し側（[`BoardUiState::clear_image_viewer`]）は返った画像に `remove_asset(cx)` を呼ぶ。
    pub(crate) fn clear(&mut self) -> Option<Arc<gpui::Image>> {
        if self.item_id.is_none()
            && self.item_signature.is_none()
            && self.file_key.is_none()
            && !self.loading
            && matches!(self.status, BoardImageStatus::Empty)
        {
            return None;
        }
        self.item_id = None;
        self.item_signature = None;
        self.file_key = None;
        self.last_checked = None;
        self.loading = false;
        self.generation = self.generation.wrapping_add(1);
        std::mem::replace(&mut self.status, BoardImageStatus::Empty).into_image()
    }

    pub(crate) fn replace_status(&mut self, next: BoardImageStatus) -> Option<Arc<gpui::Image>> {
        std::mem::replace(&mut self.status, next).into_image()
    }
}

/// Board 画像の元ファイル更新チェック間隔（同パス上書きの反映）。
const BOARD_IMAGE_RECHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

enum BoardImageLoadOutcome {
    Unchanged,
    Loaded {
        file_key: Option<crate::chat::media::ImageFileKey>,
        status: BoardImageStatus,
    },
}

fn render_board_image_body(status: &BoardImageStatus, theme: &CreoTheme) -> AnyElement {
    let stage = |image: Arc<gpui::Image>, banner: Option<&'static str>| {
        let mut col = div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .overflow_hidden();
        if let Some(note) = banner {
            col = col.child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex_shrink_0()
                    .px(logical_px(tokens::SPACING_S))
                    .py(logical_px(4.0))
                    .bg(to_rgba(theme.surface_bg_subtle))
                    .border_b_1()
                    .border_color(to_rgba(theme.surface_border_subtle))
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child(note),
            );
        }
        col.child(
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .p(logical_px(tokens::SPACING_M))
                .flex()
                .items_center()
                .justify_center()
                .child(img(image).size_full().object_fit(ObjectFit::Contain)),
        )
        .into_any_element()
    };

    match status {
        BoardImageStatus::Original(image) => stage(Arc::clone(image), None),
        BoardImageStatus::ThumbFallback(image) => stage(
            Arc::clone(image),
            Some("元ファイルが見つからないため縮小版を表示しています"),
        ),
        BoardImageStatus::Unavailable(reason) => div()
            .flex_1()
            .min_h_0()
            .w_full()
            .p(logical_px(tokens::SPACING_L))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .min_w_0()
                    .max_w(logical_px(420.0))
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child(SharedString::from(reason.clone())),
            )
            .into_any_element(),
        BoardImageStatus::Empty => div()
            .flex_1()
            .min_h_0()
            .w_full()
            .p(logical_px(tokens::SPACING_L))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child("画像を読み込み中…"),
            )
            .into_any_element(),
    }
}

/// draw.io item の閲覧状態（ページ選択・書き出し結果・元ファイルの最新内容）。
#[derive(Default)]
pub(crate) struct DrawioBoardState {
    /// item id → 表示中のページ（0 始まり）
    pub(crate) page_by_item: std::collections::HashMap<String, usize>,
    /// `drawio::render_cache_key` → 書き出し結果
    pub(crate) renders: std::collections::HashMap<String, crate::drawio::DrawioRender>,
    /// item id → 元ファイルから読み直した最新の内容（外部の draw.io で保存された後の追従）
    pub(crate) live: std::collections::HashMap<String, DrawioLiveSource>,
    /// 元ファイルを見張っている item id と世代（選択が変われば古い見張りは止まる）
    pub(crate) watching: Option<String>,
    pub(crate) watch_gen: u64,
    /// 表示中の Creorize 済み drawio item（item id, lane 引数）。元ファイルの保存を Board と Creo に流す先
    pub(crate) creo_link: Option<(String, Option<String>)>,
}

pub(crate) struct DrawioLiveSource {
    /// None は「次の見張りで必ず読み直す」（Reload）
    pub(crate) mtime: Option<std::time::SystemTime>,
    pub(crate) content: String,
}

/// 書き出し結果を覚えておく上限。超えたら一旦捨てる（ディスクのキャッシュは残るので再取得は軽い）。
const DRAWIO_RENDER_MEMO_LIMIT: usize = 32;
/// 元ファイルの mtime を見に行く間隔。
const DRAWIO_WATCH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(1500);

/// 書き出しキャッシュの置き場（`<state>/scratch/` 配下。7 日より古いものは daemon が回収する）。
fn drawio_cache_dir() -> std::path::PathBuf {
    vp_paths::vp_scratch_dir().join("drawio-board")
}

impl BoardUiState {
    pub(crate) fn new(rt_handle: tokio::runtime::Handle) -> Self {
        Self {
            open: false,
            width_mode: BoardWidthMode::Split,
            selected_item_by_lane: std::collections::HashMap::new(),
            confirm_clear: false,
            copied_item_id: None,
            last_fetched_lane: None,
            scroll: ScrollHandle::new(),
            history_scroll: ScrollHandle::new(),
            history_scrolled_to: None,
            text_cache: SelectableTextCache::default(),
            webview_host: Rc::new(RefCell::new(BoardWebViewHost::new(rt_handle))),
            drawio: DrawioBoardState::default(),
            image_viewer: BoardImageState::default(),
            notice: None,
            creo_menu_item: None,
            creo_pending: std::collections::HashMap::new(),
            creo_copied_item: None,
        }
    }

    pub(crate) fn focus_parent(&self) {
        self.webview_host.borrow().focus_parent();
    }

    pub(crate) fn hide_webview(&self) {
        self.webview_host.borrow_mut().hide();
    }

    pub(crate) fn teardown(&self) {
        self.webview_host.borrow_mut().teardown();
    }

    /// 表示中の Board 画像と GPUI のデコード済みアセットキャッシュ（`App::loading_assets`）を解放する。
    pub(crate) fn clear_image_viewer(&mut self, cx: &mut gpui::App) {
        if let Some(old) = self.image_viewer.clear() {
            old.remove_asset(cx);
        }
    }
}

// ---------------------------------------------------------------------------
// GPUI Rendering
// ---------------------------------------------------------------------------

pub(crate) fn active_lane_board_snapshot(
    shell: &VpShell,
    repo_path: &str,
    lane: &LaneInfo,
) -> BoardSnapshotView {
    let (proj, lane_key) = board_snapshot_keys(repo_path, lane);
    shell
        .ui
        .board_snapshots
        .get(&proj)
        .and_then(|by_lane| by_lane.get(&lane_key))
        .map(parse_board_snapshot)
        .unwrap_or_default()
}

/// 幅トグル（50% → 65% → 100%）。固定正方形のアイコンボタンで、段階ごとにトーンを変えて現在位置を示す。
/// Split = Ghost、Wide = Secondary、Maximized = Selected。ボタン幅は段階で変わらない。
fn render_width_toggle(
    width_mode: BoardWidthMode,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> impl IntoElement {
    let (base_bg, border, hover_bg, active_bg, icon_color) = match width_mode {
        BoardWidthMode::Split => (
            None,
            None,
            theme.surface_bg_subtle,
            theme.surface_bg_emphasis,
            to_hsla(theme.text_secondary),
        ),
        BoardWidthMode::Wide => (
            Some(theme.surface_surface),
            Some(theme.surface_border),
            theme.surface_bg_emphasis,
            theme.surface_bg_subtle,
            to_hsla(theme.text_primary),
        ),
        BoardWidthMode::Maximized => (
            Some(theme.brand_primary_subtle),
            Some(theme.brand_primary),
            theme.surface_bg_emphasis,
            theme.surface_bg_subtle,
            readable_brand_text(theme, theme.brand_primary_subtle).into(),
        ),
    };
    let hover_bg = to_rgba(hover_bg);
    let active_bg = to_rgba(active_bg);
    let focus_ring = to_rgba(theme.focus_ring_color);

    let mut btn = div()
        .id("board-width-btn")
        .role(Role::Button)
        .aria_label(width_mode.aria_label())
        .focusable()
        .tab_stop(true)
        .flex_shrink_0()
        .w(logical_px(tokens::LAYOUT_TARGET_FOCUS))
        .h(logical_px(tokens::LAYOUT_TARGET_FOCUS))
        .rounded(logical_px(tokens::RADIUS_XS))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer();
    if let Some(bg) = base_bg {
        btn = btn.bg(to_rgba(bg));
    }
    if let Some(c) = border {
        btn = btn.border_1().border_color(to_rgba(c));
    }
    btn.hover(move |s| s.bg(hover_bg))
        .active(move |s| s.bg(active_bg))
        .focus_visible(move |s| s.border_2().border_color(focus_ring))
        .child(
            CreoIcon::from_svg_bytes(width_mode.icon_svg())
                .size(CreoIconSize::S)
                .color(icon_color),
        )
        .on_click(cx.listener(|shell, _ev, _win, cx| {
            shell.cycle_board_width_mode(cx);
        }))
}

/// サムネカードの基準外寸（横長コンパクト）。
const THUMB_CARD_W: f32 = 136.0;
const THUMB_CARD_H: f32 = 46.0;
/// 左ミニ図版ステージの外寸。
const THUMB_STAGE_W: f32 = 42.0;
const THUMB_STAGE_H: f32 = 34.0;
/// フィルムストリップの高さ（カード + 上下の余白）。
const THUMB_STRIP_HEIGHT: f32 = THUMB_CARD_H + 10.0;

/// メタ情報ラインの Creo 操作（未保存 = `Creorize` ボタン / 保存済み = `mem_…` チップ + 共有メニュー）。
fn render_creo_control(
    shell: &VpShell,
    item: &BoardItem,
    lane_name: &str,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let pending_method = shell
        .board_ui
        .creo_pending
        .get(&item.id)
        .map(String::as_str);
    let state = creo_chip_state(item, pending_method.is_some());
    let busy_label = creo_busy_label(pending_method.unwrap_or_default());
    let Some(memory_id) = item.memory_id.clone() else {
        // 未保存: バッジと同じ高さの枠付きボタン。実行中は文言で知らせ、押しても何もしない（連打抑止）。
        let item_id = item.id.clone();
        let lane = lane_name.to_string();
        let label = if state == CreoChipState::Busy {
            busy_label
        } else {
            "Creorize"
        };
        return div()
            .id("board-creorize")
            .role(Role::Button)
            .aria_label("この item を Creo Memories に保存する")
            .flex()
            .items_center()
            .gap(logical_px(4.0))
            .px(logical_px(6.0))
            .py(logical_px(1.0))
            .rounded(logical_px(tokens::RADIUS_XS))
            .border_1()
            .border_color(to_rgba(theme.surface_border_subtle))
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
            .text_color(to_rgba(theme.text_secondary))
            .when(state != CreoChipState::Busy, |d| {
                d.cursor_pointer()
                    .hover(|s| s.bg(to_rgba(theme.surface_bg_subtle)))
            })
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                shell.run_creo_op(METHOD_CREORIZE, &lane, &item_id, cx);
            }))
            .child(
                CreoIcon::new(CREORIZE_ICON)
                    .size(CreoIconSize::Xs)
                    .color(to_hsla(theme.text_secondary)),
            )
            .child(label)
            .into_any_element();
    };

    let item_id = item.id.clone();
    let menu_open = shell.board_ui.creo_menu_item.as_deref() == Some(item.id.as_str());
    let toggle_id = item.id.clone();
    let mut chip = div()
        .id("board-memory-chip")
        .role(Role::Button)
        .aria_label(SharedString::from(format!("Creo memory {memory_id}")))
        .flex()
        .items_center()
        .gap(logical_px(4.0))
        .px(logical_px(6.0))
        .py(logical_px(1.0))
        .rounded(logical_px(tokens::RADIUS_XS))
        .border_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .when(menu_open, |d| d.bg(to_rgba(theme.surface_bg_subtle)))
        .cursor_pointer()
        .hover(|s| s.bg(to_rgba(theme.surface_bg_subtle)))
        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
        .text_color(to_rgba(theme.text_secondary))
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            shell.toggle_creo_menu(&toggle_id, cx);
        }))
        .child(
            CreoIcon::new(MEMORY_CHIP_ICON)
                .size(CreoIconSize::Xs)
                .color(to_hsla(theme.text_secondary)),
        )
        .child(SharedString::from(if state == CreoChipState::Busy {
            busy_label.to_string()
        } else {
            short_memory_id(&memory_id)
        }));
    if state == CreoChipState::Unsynced {
        chip = chip.child(
            div()
                .size(logical_px(6.0))
                .rounded_full()
                .bg(to_rgba(theme.semantic_warning)),
        );
    }

    let mut wrap = div().flex().items_center().child(chip);
    if menu_open {
        let copied = shell.board_ui.creo_copied_item.as_deref() == Some(item_id.as_str());
        let mut menu = div()
            .id("board-creo-menu")
            .occlude()
            .mt(logical_px(14.0))
            .min_w(logical_px(220.0))
            .p(logical_px(3.0))
            .rounded(logical_px(tokens::RADIUS_S))
            .bg(to_rgba(theme.surface_surface))
            .border_1()
            .border_color(to_rgba(theme.surface_border))
            .shadow_sm()
            .flex()
            .flex_col()
            .on_mouse_down_out(cx.listener(|shell, _ev, _win, cx| {
                shell.board_ui.creo_menu_item = None;
                cx.notify();
            }));
        if let Some(error) = item.memory_sync_error.as_deref() {
            menu = menu.child(
                div()
                    .px(logical_px(8.0))
                    .py(logical_px(4.0))
                    .max_w(logical_px(320.0))
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.semantic_warning))
                    .child(SharedString::from(format!("未同期: {error}"))),
            );
        }
        for action in creo_menu_actions(item) {
            let label = if action == CreoMenuAction::CopyId && copied {
                "コピーしました"
            } else {
                action.label()
            };
            let mut row = div()
                .id(SharedString::from(format!("board-creo-menu-{action:?}")))
                .role(Role::Button)
                .aria_label(action.label())
                .px(logical_px(8.0))
                .py(logical_px(4.0))
                .rounded(logical_px(tokens::RADIUS_XS))
                .flex()
                .items_center()
                .gap(logical_px(6.0))
                .cursor_pointer()
                .hover(|s| s.bg(to_rgba(theme.surface_bg_subtle)))
                .child(
                    CreoIcon::new(action.icon())
                        .size(CreoIconSize::Xs)
                        .color(to_hsla(theme.text_secondary)),
                )
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_primary))
                        .child(label),
                );
            if action == CreoMenuAction::CopyId {
                row = row.child(
                    div()
                        .ml_auto()
                        .pl(logical_px(tokens::SPACING_S))
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(memory_id.clone())),
                );
            }
            let id = item_id.clone();
            let mem = memory_id.clone();
            let lane = lane_name.to_string();
            row = row.on_click(cx.listener(move |shell, _ev, _win, cx| {
                shell.run_creo_menu_action(action, &lane, &id, &mem, cx);
            }));
            menu = menu.child(row);
        }
        // native の子 WebView はこの浮き要素より上に描かれるので、開いている間は render 側で隠す
        // （`overlay_open` に `creo_menu_item` を含めている）。
        wrap = wrap.child(gpui::deferred(
            gpui::anchored()
                .anchor(gpui::Anchor::TopRight)
                .snap_to_window_with_margin(logical_px(8.0))
                .child(menu),
        ));
    }
    wrap.into_any_element()
}

/// 色の alpha だけを差し替える（ミニ図版の控えめなインク用）。
const fn with_alpha(c: Rgb, a: u8) -> Rgb {
    Rgb { a, ..c }
}

/// ミニ図版の 1 本のバー。
fn thumb_bar(w: f32, h: f32, color: Rgb) -> gpui::Div {
    div()
        .flex_shrink_0()
        .w(logical_px(w))
        .h(logical_px(h))
        .rounded(logical_px(1.0))
        .bg(to_rgba(color))
}

/// 構造シルエットのミニ図版（純 GPUI の矩形のみ。子 WebView は使わない）。
fn render_thumbnail_figure(kind: BoardThumbnailKind, theme: &CreoTheme) -> gpui::Div {
    let ink = with_alpha(theme.text_tertiary, 150);
    let faint = with_alpha(theme.text_tertiary, 80);
    let line = with_alpha(theme.text_tertiary, 110);
    let col = || div().flex().flex_col().gap(logical_px(3.0));
    match kind {
        BoardThumbnailKind::Diff => {
            let add = with_alpha(theme.semantic_success, 140);
            let del = with_alpha(theme.semantic_error, 140);
            col()
                .child(thumb_bar(24.0, 3.0, faint))
                .child(thumb_bar(28.0, 3.0, del))
                .child(thumb_bar(30.0, 3.0, add))
                .child(thumb_bar(20.0, 3.0, faint))
        }
        BoardThumbnailKind::Table => {
            let cell = |c: Rgb| thumb_bar(9.0, 5.0, c);
            let row = |c: Rgb| {
                div()
                    .flex()
                    .gap(logical_px(2.0))
                    .child(cell(c))
                    .child(cell(c))
                    .child(cell(c))
            };
            div()
                .flex()
                .flex_col()
                .gap(logical_px(2.0))
                .child(row(ink))
                .child(row(faint))
                .child(row(faint))
        }
        BoardThumbnailKind::Diagram => {
            let node = || {
                div()
                    .flex_shrink_0()
                    .w(logical_px(9.0))
                    .h(logical_px(6.0))
                    .rounded(logical_px(1.5))
                    .border_1()
                    .border_color(to_rgba(ink))
            };
            let edge = |w: f32| thumb_bar(w, 1.0, line);
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap(logical_px(2.0))
                .child(node())
                .child(thumb_bar(1.0, 3.0, line))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .child(node())
                        .child(edge(8.0))
                        .child(node()),
                )
        }
        BoardThumbnailKind::Image => div()
            .w(logical_px(28.0))
            .h(logical_px(20.0))
            .rounded(logical_px(2.0))
            .border_1()
            .border_color(to_rgba(ink))
            .p(logical_px(2.5))
            .flex()
            .flex_col()
            .justify_between()
            .child(
                div()
                    .w(logical_px(5.0))
                    .h(logical_px(5.0))
                    .rounded_full()
                    .bg(to_rgba(ink)),
            )
            .child(
                div()
                    .flex()
                    .items_end()
                    .gap(logical_px(2.0))
                    .child(thumb_bar(10.0, 5.0, faint))
                    .child(thumb_bar(9.0, 8.0, ink)),
            ),
        BoardThumbnailKind::UiLayout => div()
            .flex()
            .gap(logical_px(2.0))
            .w(logical_px(32.0))
            .h(logical_px(22.0))
            .child(
                div()
                    .w(logical_px(9.0))
                    .h_full()
                    .rounded(logical_px(1.5))
                    .bg(to_rgba(faint)),
            )
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .rounded(logical_px(1.5))
                    .border_1()
                    .border_color(to_rgba(ink))
                    .p(logical_px(2.0))
                    .child(thumb_bar(12.0, 2.0, ink)),
            ),
        BoardThumbnailKind::Code => {
            let indented = |indent: f32, w: f32, c: Rgb| {
                div()
                    .flex()
                    .child(div().w(logical_px(indent)))
                    .child(thumb_bar(w, 2.5, c))
            };
            col()
                .gap(logical_px(2.5))
                .child(indented(0.0, 20.0, ink))
                .child(indented(5.0, 22.0, faint))
                .child(indented(10.0, 14.0, faint))
                .child(indented(5.0, 16.0, faint))
                .child(indented(0.0, 6.0, ink))
        }
        BoardThumbnailKind::Document => col()
            .child(thumb_bar(22.0, 4.0, ink))
            .child(thumb_bar(30.0, 2.5, faint))
            .child(thumb_bar(26.0, 2.5, faint)),
    }
}

/// History サムネカード（横長コンパクト 136×46）。左に構造シルエット、右に 2 行テキスト、
/// 右上にカード hover・選択中・削除ボタン自身のキーボードフォーカス時だけ浮き出る削除ボタン。
fn render_board_thumbnail_card(
    item: &BoardItem,
    idx: usize,
    is_selected: bool,
    lane_addr: &str,
    lane_name: &str,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let style = board_thumbnail_card_style(theme, is_selected, false);
    let hover_style = board_thumbnail_card_style(theme, is_selected, true);
    let group = SharedString::from(format!("board-thumb-{idx}"));
    let kind = classify_board_thumbnail(item);

    let sel_lane = lane_addr.to_string();
    let sel_lane_name = lane_name.to_string();
    let sel_id = item.id.clone();
    let del_lane_name = lane_name.to_string();
    let del_id = item.id.clone();

    let stage = div()
        .flex_shrink_0()
        .w(logical_px(THUMB_STAGE_W))
        .h(logical_px(THUMB_STAGE_H))
        .rounded(logical_px(tokens::RADIUS_XS))
        .bg(to_rgba(style.stage_bg))
        .border_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .items_center()
        .justify_center()
        .overflow_hidden()
        .child(render_thumbnail_figure(kind, theme));

    let text = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(logical_px(1.0))
        // 右上の削除ボタンとタイトルが重ならない余白
        .pr(logical_px(12.0))
        .child(
            div()
                .w_full()
                .truncate()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .font_weight(style.title_weight)
                .text_color(to_rgba(style.title_color))
                .child(SharedString::from(item_label(item, idx))),
        )
        .child(
            div()
                .w_full()
                .truncate()
                .text_size(logical_px(10.0))
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(board_thumbnail_sublabel(item))),
        );

    // 削除ボタン: 非選択の平常時は透明、カード hover・選択中・削除ボタン自身のフォーカスで浮き出る。
    let del_hover_bg = to_rgba(theme.surface_bg_emphasis);
    let focus_ring = to_rgba(theme.focus_ring_color);
    let delete_btn = div()
        .id(SharedString::from(format!("board-del-{idx}")))
        .role(Role::Button)
        .aria_label("この Board item を削除")
        .focusable()
        .tab_stop(true)
        .absolute()
        .top(logical_px(3.0))
        .right(logical_px(3.0))
        .w(logical_px(14.0))
        .h(logical_px(14.0))
        .rounded(logical_px(tokens::RADIUS_XS))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .opacity(if is_selected { 0.7 } else { 0.0 })
        .group_hover(group.clone(), |s| s.opacity(1.0))
        .hover(move |s| s.bg(del_hover_bg).opacity(1.0))
        .focus_visible(move |s| s.opacity(1.0).border_1().border_color(focus_ring))
        .child(
            CreoIcon::new(CreoIconName::Close)
                .size(CreoIconSize::Xs)
                .color(to_hsla(theme.text_secondary)),
        )
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            // 親カードの select_board_item を発火させない。
            cx.stop_propagation();
            shell.delete_board_item(&del_lane_name, &del_id, cx);
        }));

    let hover_border = to_rgba(hover_style.border);
    let hover_opacity = hover_style.opacity;
    let focus_ring = to_rgba(theme.focus_ring_color);
    div()
        .id(SharedString::from(format!("board-item-{idx}")))
        .group(group)
        .role(Role::Button)
        .aria_label(SharedString::from(item_label(item, idx)))
        .focusable()
        .tab_stop(true)
        .relative()
        .flex_shrink_0()
        .w(logical_px(THUMB_CARD_W))
        .h(logical_px(THUMB_CARD_H))
        .p(logical_px(5.0))
        .rounded(logical_px(tokens::RADIUS_S))
        .bg(to_rgba(style.bg))
        .border_1()
        .border_color(to_rgba(style.border))
        .opacity(style.opacity)
        .flex()
        .items_center()
        .gap(logical_px(6.0))
        .cursor_pointer()
        .hover(move |s| s.border_color(hover_border).opacity(hover_opacity))
        .focus_visible(move |s| s.border_color(focus_ring).opacity(1.0))
        .child(stage)
        .child(text)
        .child(delete_btn)
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            shell.select_board_item(&sel_lane, &sel_lane_name, &sel_id, cx);
        }))
        .into_any_element()
}

pub(crate) fn render_board_pane(
    shell: &mut VpShell,
    repo_path: &str,
    lane: &LaneInfo,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let lane_addr = lane.address.key();
    let lane_name = lane.address.name.clone();
    let snapshot = active_lane_board_snapshot(shell, repo_path, lane);
    let override_id = shell
        .board_ui
        .selected_item_by_lane
        .get(&lane_addr)
        .map(String::as_str);
    let selected = resolve_selected_item(&snapshot, override_id).cloned();
    let render_mode = selected.as_ref().map(classify_render_mode);
    {
        let alive: std::collections::HashSet<&str> =
            snapshot.items.iter().map(|it| it.id.as_str()).collect();
        shell.board_ui.drawio.retain_items(&alive);
    }
    // draw.io: 選択中なら現在の姿（ページ・書き出しキー）を求め、書き出しと元ファイルの見張りを手配する。
    let drawio_view = match selected.as_ref() {
        Some(item)
            if render_mode == Some(BoardRenderMode::ChildWebView(BoardWebViewKind::Drawio)) =>
        {
            let view = shell.board_ui.drawio.view(item);
            if shell.board_ui.open {
                shell.ensure_drawio_render(item, &view, cx);
                shell.board_ui.drawio.creo_link = item
                    .memory_id
                    .is_some()
                    .then(|| (item.id.clone(), board_rpc_lane_arg(&lane_name)));
                if item.source_path.is_some() {
                    shell.ensure_drawio_watch(item, cx);
                } else {
                    shell.board_ui.drawio.stop_watch();
                }
            }
            Some(view)
        }
        _ => {
            shell.board_ui.drawio.stop_watch();
            None
        }
    };

    // image: 選択中かつ Board が開いていれば表示中 1 枚だけ原寸を読み（無ければ thumb）、離れたら即解放する。
    match selected.as_ref() {
        Some(item) if shell.board_ui.open && item.content_type.eq_ignore_ascii_case("image") => {
            shell.sync_board_image_for_item(item, cx);
        }
        _ => {
            shell.board_ui.clear_image_viewer(cx);
        }
    }

    // 選択が変わったら別 item のメニューは畳む（開いたまま隠れた WebView が戻らなくなるのを防ぐ）。
    let creo_menu_open = creo_menu_open_for(
        shell.board_ui.creo_menu_item.as_deref(),
        selected.as_ref().map(|it| it.id.as_str()),
    );
    if !creo_menu_open {
        shell.board_ui.creo_menu_item = None;
    }
    let overlay_open = shell.chat_ui.new_pane_menu_open
        || shell.chat_ui.media_lightbox.is_some()
        || shell.lane_switcher.open
        || shell.settings_panel.is_open()
        || creo_menu_open;
    let can_show_webview = should_show_child_webview(
        shell.board_ui.open,
        shell.active_section,
        true,
        overlay_open,
        render_mode,
    );
    if !can_show_webview {
        shell.board_ui.hide_webview();
    }

    let width_mode = shell.board_ui.width_mode;
    let item_count = snapshot.items.len();

    // 1. Header toolbar
    let mut actions = div()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS));

    if let Some(ref item) = selected
        && drawio_view.is_some()
        && let Some(path) = item.source_path.clone()
    {
        let open_path = std::path::PathBuf::from(path);
        let reload_id = item.id.clone();
        let reload_key = drawio_view
            .as_ref()
            .map(|v| v.render_key.clone())
            .unwrap_or_default();
        actions = actions
            .child(
                CreoButton::new("board-drawio-open", "draw.io")
                    .variant(CreoButtonVariant::Ghost)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(move |shell, _ev, _win, _cx| {
                        shell.open_in_drawio_app(open_path.clone());
                    })),
            )
            .child(
                CreoButton::new("board-drawio-reload", "Reload")
                    .variant(CreoButtonVariant::Ghost)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.reload_drawio_item(&reload_id, &reload_key, cx);
                    })),
            );
    }

    if let Some(ref item) = selected
        && item.content_type.eq_ignore_ascii_case("image")
        && let Some(path) = item.source_path.clone()
    {
        let open_path = std::path::PathBuf::from(path);
        actions = actions.child(
            CreoButton::new("board-image-open", "外部で開く")
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(move |shell, _ev, _win, _cx| {
                    shell.open_local_file_externally(open_path.clone());
                })),
        );
    }

    if let Some(ref item) = selected {
        let is_image = item.content_type.eq_ignore_ascii_case("image");
        let copy_target = if is_image {
            item.source_path.clone()
        } else {
            Some(item.content.clone())
        };
        if let Some(copy_content) = copy_target {
            let copy_id = item.id.clone();
            let copied = shell.board_ui.copied_item_id.as_deref() == Some(item.id.as_str());
            actions = actions.child(
                CreoButton::new("board-copy-btn", if copied { "Copied" } else { "Copy" })
                    .variant(CreoButtonVariant::Ghost)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy_content.clone()));
                        shell.board_ui.copied_item_id = Some(copy_id.clone());
                        cx.notify();
                    })),
            );
        }

        let export_item = item.clone();
        actions = actions.child(
            CreoButton::new("board-browser-btn", "Browser")
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(move |shell, _ev, win, cx| {
                    let theme = cx.creo_theme_for_window(win);
                    shell.open_board_item_in_browser(&export_item, &theme);
                })),
        );
    }

    if item_count > 0 {
        if shell.board_ui.confirm_clear {
            let clear_lane = lane_name.clone();
            actions = actions
                .child(
                    CreoButton::new("board-clear-confirm", "全削除")
                        .variant(CreoButtonVariant::Danger)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(move |shell, _ev, _win, cx| {
                            shell.clear_board_items(&clear_lane, cx);
                        })),
                )
                .child(
                    CreoButton::new("board-clear-cancel", "戻す")
                        .variant(CreoButtonVariant::Ghost)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(|shell, _ev, _win, cx| {
                            shell.board_ui.confirm_clear = false;
                            cx.notify();
                        })),
                );
        } else {
            actions = actions.child(
                CreoButton::new("board-clear-btn", "Clear")
                    .variant(CreoButtonVariant::Ghost)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(|shell, _ev, _win, cx| {
                        shell.board_ui.confirm_clear = true;
                        cx.notify();
                    })),
            );
        }
    }

    actions = actions
        .child(render_width_toggle(width_mode, &theme, cx))
        .child(
            div()
                .id("board-close-btn")
                .role(Role::Button)
                .aria_label("Board を閉じる")
                .focusable()
                .tab_stop(true)
                .flex_shrink_0()
                .w(logical_px(tokens::LAYOUT_TARGET_FOCUS))
                .h(logical_px(tokens::LAYOUT_TARGET_FOCUS))
                .rounded(logical_px(tokens::RADIUS_XS))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover({
                    let bg = to_rgba(theme.surface_bg_subtle);
                    move |s| s.bg(bg)
                })
                .active({
                    let bg = to_rgba(theme.surface_bg_emphasis);
                    move |s| s.bg(bg)
                })
                .focus_visible({
                    let ring = to_rgba(theme.focus_ring_color);
                    move |s| s.border_2().border_color(ring)
                })
                .child(
                    CreoIcon::new(CreoIconName::Close)
                        .size(CreoIconSize::S)
                        .color(to_hsla(theme.text_secondary)),
                )
                .on_click(cx.listener(|shell, _ev, _win, cx| {
                    shell.close_board(cx);
                })),
        );

    let header = div()
        .w_full()
        .px(logical_px(tokens::SPACING_S))
        .py(logical_px(tokens::SPACING_XS))
        .bg(to_rgba(theme.surface_bg_subtle))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .items_center()
        .justify_between()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            div()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    CreoIcon::new(CreoIconName::Sparkles)
                        .size(CreoIconSize::S)
                        .rgb(theme.brand_primary),
                )
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(to_rgba(theme.text_primary))
                        .child("Board"),
                )
                .child(
                    CreoPill::new(SharedString::from(format!("{item_count}")))
                        .variant(CreoPillVariant::Neutral)
                        .size(CreoPillSize::S),
                ),
        )
        .child(actions);

    // 2. History Stack Strip (when items exist) — 高さ固定・横 1 列スクロールのフィルムストリップ。
    //    件数が増えても縦に膨らまず、本文領域の縦幅を削らない。
    //    カードは帯の直下に並べる（ScrollHandle::scroll_to_item は直下の子を item として数える）。
    let history_strip = if !snapshot.items.is_empty() {
        let selected_id = selected.as_ref().map(|it| it.id.as_str());
        let selected_idx =
            selected_id.and_then(|id| snapshot.items.iter().position(|it| it.id == id));
        // 選択（新着への cursor 追従を含む）が変わった時だけ、そのカードを見える位置へ寄せる。
        let key = selected_id.map(|id| format!("{lane_addr}\u{1f}{id}"));
        if key != shell.board_ui.history_scrolled_to {
            if let Some(idx) = selected_idx {
                shell.board_ui.history_scroll.scroll_to_item(idx);
            }
            shell.board_ui.history_scrolled_to = key;
        }
        let mut strip = div()
            .id("board-history-strip")
            .w_full()
            .h(logical_px(THUMB_STRIP_HEIGHT))
            .flex_shrink_0()
            .px(logical_px(tokens::SPACING_S))
            .bg(to_rgba(theme.surface_bg_subtle))
            .border_b_1()
            .border_color(to_rgba(theme.surface_border_subtle))
            .flex()
            .flex_row()
            .flex_nowrap()
            .items_center()
            .gap(logical_px(tokens::SPACING_XS))
            .overflow_x_scroll()
            .track_scroll(&shell.board_ui.history_scroll);
        for (idx, item) in snapshot.items.iter().enumerate() {
            let is_selected = selected_idx == Some(idx);
            strip = strip.child(render_board_thumbnail_card(
                item,
                idx,
                is_selected,
                &lane_addr,
                &lane_name,
                &theme,
                cx,
            ));
        }
        Some(strip)
    } else {
        None
    };

    // 3. Item Metadata Bar (content type, render mode, freshness)
    let meta_bar = selected.as_ref().map(|item| {
        let mode_pill = match classify_render_mode(item) {
            BoardRenderMode::NativeGpui => ("GPUI", CreoPillVariant::Success),
            BoardRenderMode::ChildWebView(_) => ("WebView", CreoPillVariant::Brand),
        };
        let freshness = format_freshness(item);
        let bar = div()
            .w_full()
            .px(logical_px(tokens::SPACING_S))
            .py(logical_px(4.0))
            .border_b_1()
            .border_color(to_rgba(theme.surface_border_subtle))
            .flex()
            .items_center()
            .justify_between()
            .gap(logical_px(tokens::SPACING_XS))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(logical_px(tokens::SPACING_XS))
                    .child(
                        CreoPill::new(content_type_badge(item))
                            .variant(CreoPillVariant::Info)
                            .shape(CreoPillShape::Square)
                            .size(CreoPillSize::S),
                    )
                    .child(
                        CreoPill::new(mode_pill.0)
                            .variant(mode_pill.1)
                            .size(CreoPillSize::S),
                    ),
            );
        // 右側: Creo（`Creorize` / `mem_…` チップ）→「更新」の順。
        let mut right = div()
            .flex()
            .items_center()
            .gap(logical_px(tokens::SPACING_XS));
        if is_creorizable(item) {
            right = right.child(render_creo_control(shell, item, &lane_name, &theme, cx));
        }
        if !freshness.is_empty() {
            right = right.child(
                div()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child(SharedString::from(freshness)),
            );
        }
        bar.child(right)
    });

    // 3b. draw.io のページ切替（複数ページの時だけ）
    let page_bar = match (selected.as_ref(), drawio_view.as_ref()) {
        (Some(item), Some(view)) => match view.pages.as_ref() {
            Ok(pages) if pages.len() > 1 => {
                let mut bar = div()
                    .id("board-drawio-pages")
                    .w_full()
                    .flex_shrink_0()
                    .px(logical_px(tokens::SPACING_S))
                    .py(logical_px(4.0))
                    .border_b_1()
                    .border_color(to_rgba(theme.surface_border_subtle))
                    .flex()
                    .flex_row()
                    .flex_nowrap()
                    .items_center()
                    .gap(logical_px(tokens::SPACING_XS))
                    .overflow_x_scroll();
                for (idx, page) in pages.iter().enumerate() {
                    let item_id = item.id.clone();
                    let variant = if idx == view.page_index {
                        CreoButtonVariant::Secondary
                    } else {
                        CreoButtonVariant::Ghost
                    };
                    bar = bar.child(
                        CreoButton::new(
                            SharedString::from(format!("board-drawio-page-{idx}")),
                            SharedString::from(truncate_label(&page.name, 24)),
                        )
                        .variant(variant)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(
                            move |shell, _ev, _win, cx| {
                                shell.select_drawio_page(&item_id, idx, cx);
                            },
                        )),
                    );
                }
                Some(bar)
            }
            _ => None,
        },
        _ => None,
    };

    // 4. Body (Empty / Pure GPUI Markdown / Pure GPUI Text / Lazy Child WebView Canvas)
    let body: AnyElement = match selected {
        None => div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .items_center()
            .justify_center()
            .p(logical_px(tokens::SPACING_L))
            .child(
                CreoSurface::new()
                    .elevation(SurfaceElevation::Card)
                    .padding(SurfacePadding::M)
                    .map_div(|d| {
                        d.max_w(logical_px(360.0))
                            .flex()
                            .flex_col()
                            .gap(logical_px(tokens::SPACING_XS))
                    })
                    .child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(to_rgba(theme.text_primary))
                            .child("Board は空です"),
                    )
                    .child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .text_color(to_rgba(theme.text_secondary))
                            .child("Agent が show ツールで Markdown / HTML / SVG / Mermaid / draw.io を送るとここに表示されます。"),
                    ),
            )
            .into_any_element(),
        Some(item) => match classify_render_mode(&item) {
            BoardRenderMode::NativeGpui if item.content_type.eq_ignore_ascii_case("image") => {
                render_board_image_body(&shell.board_ui.image_viewer.status, &theme)
            }
            BoardRenderMode::NativeGpui => {
                shell.board_ui.text_cache.begin_frame();
                let content_el = if matches!(
                    item.content_type.trim().to_ascii_lowercase().as_str(),
                    "markdown" | "md"
                ) {
                    let key_prefix = format!("board:{lane_addr}:{}", item.id);
                    let copied_key = shell.board_ui.copied_item_id.clone();
                    let on_link = VpShell::markdown_link_handler(Some(lane_addr.clone()), cx);
                    let mut buf_ctx =
                        BufferRenderContext::new(&key_prefix, &mut shell.board_ui.text_cache)
                            .with_window_id(shell.gpui_window_id)
                            .with_copied_key(copied_key.as_deref())
                            .with_on_copy(|shell: &mut VpShell, key, _code, cx| {
                                shell.board_ui.copied_item_id = Some(key);
                                cx.notify();
                            })
                            .with_on_link(on_link);
                    MarkdownBuffer::parse(&item.content).render(&mut buf_ctx, cx)
                } else {
                    let key = format!("board-raw:{lane_addr}:{}", item.id);
                    let entity = shell.board_ui.text_cache.get_or_sync(
                        &key,
                        &item.content,
                        tokens::TYPOGRAPHY_SIZE_XS,
                        true,
                        Some(to_hsla(theme.text_primary)),
                        cx,
                    );
                    entity.into_any_element()
                };
                shell.board_ui.text_cache.end_frame();

                CreoScrollList::new("board-native-scroll")
                    .gap(CreoListGap::S)
                    .padding(SurfacePadding::M)
                    .track_scroll(&shell.board_ui.scroll)
                    .child(content_el)
                    .into_any_element()
            }
            BoardRenderMode::ChildWebView(kind) => {
                if !can_show_webview {
                    let reason = if overlay_open {
                        "ポップオーバー表示中は子 WebView を一時非表示にしています"
                    } else {
                        "Lanes セクションに戻ると子 WebView を再表示します"
                    };
                    div()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .p(logical_px(tokens::SPACING_L))
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .text_color(to_rgba(theme.text_tertiary))
                                .child(reason),
                        )
                        .into_any_element()
                } else {
                    let init_err = shell.board_ui.webview_host.borrow().init_error.clone();
                    let host = shell.board_ui.webview_host.clone();
                    let (content_key, wrapped_html) = match drawio_view.as_ref() {
                        Some(view) => {
                            let render = shell
                                .board_ui
                                .drawio
                                .renders
                                .get(&view.render_key)
                                .cloned()
                                .unwrap_or(crate::drawio::DrawioRender::Pending);
                            let html = drawio_body_html(&render, &view.pages, &theme);
                            let state_tag = match render {
                                crate::drawio::DrawioRender::Pending => "pending",
                                crate::drawio::DrawioRender::Svg(_) => "svg",
                                crate::drawio::DrawioRender::Unavailable(_) => "unavailable",
                            };
                            (
                                format!(
                                    "{}:{}:{state_tag}",
                                    content_fingerprint(theme.id, &item),
                                    view.render_key
                                ),
                                html,
                            )
                        }
                        None => (
                            content_fingerprint(theme.id, &item),
                            wrap_board_html(&item, kind, &theme),
                        ),
                    };

                    let mut stage = div()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .relative()
                        .bg(to_rgba(theme.surface_bg_base))
                        .child(
                            canvas(
                                |bounds, _window, _cx| bounds,
                                move |bounds, _, window, _cx| {
                                    let rect = LogicalRect::from_gpui_bounds(bounds);
                                    host.borrow_mut().sync(
                                        window,
                                        rect,
                                        &content_key,
                                        &wrapped_html,
                                    );
                                },
                            )
                            .size_full(),
                        );

                    if let Some(err) = init_err {
                        stage = stage.child(
                            div()
                                .p(logical_px(tokens::SPACING_M))
                                .child(
                                    CreoPill::new(SharedString::from(format!(
                                        "WebView 初期化エラー: {err}"
                                    )))
                                    .variant(CreoPillVariant::Error)
                                    .size(CreoPillSize::S),
                                ),
                        );
                    }
                    stage.into_any_element()
                }
            }
        },
    };

    let mut container = div()
        .h_full()
        .min_h_0()
        .min_w(logical_px(320.0))
        .bg(to_rgba(theme.surface_bg_base))
        .flex()
        .flex_col()
        .overflow_hidden();

    container = match width_mode {
        BoardWidthMode::Split => container
            .w(relative(0.5))
            .flex_shrink_0()
            .border_l_1()
            .border_color(to_rgba(theme.surface_border_subtle)),
        BoardWidthMode::Wide => container
            .w(relative(0.65))
            .flex_shrink_0()
            .border_l_1()
            .border_color(to_rgba(theme.surface_border_subtle)),
        BoardWidthMode::Maximized => container.flex_1().w_full(),
    };

    container = container.child(header);
    if let Some(notice) = shell.board_ui.notice.clone() {
        container = container.child(
            div()
                .w_full()
                .min_w_0()
                .px(logical_px(tokens::SPACING_S))
                .py(logical_px(tokens::SPACING_XS))
                .bg(to_rgba(theme.surface_bg_subtle))
                .border_b_1()
                .border_color(to_rgba(theme.semantic_error))
                .flex()
                .items_start()
                .justify_between()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.semantic_error))
                        .child(SharedString::from(notice)),
                )
                .child(
                    div()
                        .id("board-notice-dismiss")
                        .role(Role::Button)
                        .aria_label("通知を閉じる")
                        .flex_shrink_0()
                        .cursor_pointer()
                        .child(
                            CreoIcon::new(CreoIconName::Close)
                                .size(CreoIconSize::Xs)
                                .color(to_hsla(theme.text_tertiary)),
                        )
                        .on_click(cx.listener(|shell, _ev, _win, cx| {
                            shell.board_ui.notice = None;
                            cx.notify();
                        })),
                ),
        );
    }
    if let Some(strip) = history_strip {
        container = container.child(strip);
    }
    if let Some(meta) = meta_bar {
        container = container.child(meta);
    }
    if let Some(bar) = page_bar {
        container = container.child(bar);
    }
    container.child(body).into_any_element()
}

// ---------------------------------------------------------------------------
// VpShell Board Actions
// ---------------------------------------------------------------------------

impl VpShell {
    pub(crate) fn active_lane_board_unread(&self) -> u32 {
        self.ui
            .sidebar_state
            .active_lane_address
            .as_deref()
            .and_then(|addr| self.ui.sidebar_state.canvas_unread.get(addr).copied())
            .unwrap_or(0)
    }

    pub(crate) fn active_lane_board_count(&self) -> usize {
        let Some((repo_path, lane)) = super::workspace::find_active_lane_in(&self.ui.sidebar_state)
        else {
            return 0;
        };
        active_lane_board_snapshot(self, repo_path, lane)
            .items
            .len()
    }

    pub(crate) fn toggle_board(&mut self, cx: &mut Context<Self>) {
        if self.board_ui.open {
            self.close_board(cx);
        } else {
            self.open_board(cx);
        }
    }

    pub(crate) fn open_board(&mut self, cx: &mut Context<Self>) {
        self.board_ui.open = true;
        self.board_ui.confirm_clear = false;
        self.board_ui.last_fetched_lane = None;
        self.board_ui.webview_host.borrow_mut().clear_init_error();
        self.ui.board_open = true;
        if let Some(addr) = self.ui.sidebar_state.active_lane_address.clone() {
            self.ui.sidebar_state.canvas_unread.remove(&addr);
        }
        self.ensure_active_board_loaded();
        cx.notify();
    }

    pub(crate) fn close_board(&mut self, cx: &mut Context<Self>) {
        self.board_ui.open = false;
        self.board_ui.confirm_clear = false;
        self.ui.board_open = false;
        self.board_ui.clear_image_viewer(cx);
        self.board_ui.hide_webview();
        // 開いたままのメニューを持ち越すと、次に開いた時に WebView が隠れ続ける。
        self.board_ui.creo_menu_item = None;
        self.board_ui.creo_copied_item = None;
        cx.notify();
    }

    /// Board で選択中の `image` item について、表示中の 1 枚だけ原寸（元ファイル）または縮小版（thumb）を
    /// blocking pool で読み込む。同パス上書きや `board_update` 変更時は古い GPUI アセットを解放して差し替える。
    pub(crate) fn sync_board_image_for_item(&mut self, item: &BoardItem, cx: &mut Context<Self>) {
        let sig = board_image_item_signature(item);
        let same_item_and_sig = self.board_ui.image_viewer.item_id.as_deref()
            == Some(item.id.as_str())
            && self.board_ui.image_viewer.item_signature.as_ref() == Some(&sig);
        if same_item_and_sig {
            if self.board_ui.image_viewer.loading {
                return;
            }
            let due = self
                .board_ui
                .image_viewer
                .last_checked
                .is_none_or(|t| t.elapsed() >= BOARD_IMAGE_RECHECK_INTERVAL);
            if !due || item.source_path.is_none() {
                return;
            }
        } else {
            self.board_ui.clear_image_viewer(cx);
            self.board_ui.image_viewer.item_id = Some(item.id.clone());
            self.board_ui.image_viewer.item_signature = Some(sig);
        }

        self.board_ui.image_viewer.loading = true;
        self.board_ui.image_viewer.last_checked = Some(std::time::Instant::now());
        self.board_ui.image_viewer.generation =
            self.board_ui.image_viewer.generation.wrapping_add(1);
        let generation = self.board_ui.image_viewer.generation;
        let item_id = item.id.clone();
        let source_path = item.source_path.clone();
        let thumb = item.content.clone();
        let already_thumb_fallback = same_item_and_sig
            && matches!(
                self.board_ui.image_viewer.status,
                BoardImageStatus::ThumbFallback(_)
            );
        let prev_key = if same_item_and_sig
            && matches!(
                self.board_ui.image_viewer.status,
                BoardImageStatus::Original(_)
            ) {
            self.board_ui.image_viewer.file_key.clone()
        } else {
            None
        };

        let job = self.runtime.rt_handle.spawn_blocking(move || {
            if let Some(ref path_str) = source_path {
                let path = std::path::Path::new(path_str);
                if let Some(ref existing_key) = prev_key
                    && crate::chat::media::image_file_key(path).ok().as_ref() == Some(existing_key)
                {
                    return BoardImageLoadOutcome::Unchanged;
                }
                if let Ok((key, image)) = crate::chat::media::load_local_image_for_display(path) {
                    return BoardImageLoadOutcome::Loaded {
                        file_key: Some(key),
                        status: BoardImageStatus::Original(image),
                    };
                }
            }
            if already_thumb_fallback {
                return BoardImageLoadOutcome::Unchanged;
            }
            match crate::chat::media::decode_image_data_uri(&thumb) {
                Ok(image) => BoardImageLoadOutcome::Loaded {
                    file_key: None,
                    status: BoardImageStatus::ThumbFallback(image),
                },
                Err(reason) => BoardImageLoadOutcome::Loaded {
                    file_key: None,
                    status: BoardImageStatus::Unavailable(format!(
                        "画像を表示できません（元ファイル不在・縮小版なし: {reason}）"
                    )),
                },
            }
        });

        cx.spawn(async move |this, cx| {
            let outcome = job.await;
            let _ = this.update(cx, |shell, cx| {
                let viewer = &mut shell.board_ui.image_viewer;
                if viewer.generation != generation
                    || viewer.item_id.as_deref() != Some(item_id.as_str())
                {
                    return;
                }
                viewer.loading = false;
                viewer.last_checked = Some(std::time::Instant::now());
                match outcome {
                    Ok(BoardImageLoadOutcome::Unchanged) => {}
                    Ok(BoardImageLoadOutcome::Loaded { file_key, status }) => {
                        viewer.file_key = file_key;
                        if let Some(old) = viewer.replace_status(status) {
                            old.remove_asset(cx);
                        }
                        cx.notify();
                    }
                    Err(e) => {
                        viewer.file_key = None;
                        if let Some(old) = viewer.replace_status(BoardImageStatus::Unavailable(
                            format!("画像の読み込みが中断されました: {e}"),
                        )) {
                            old.remove_asset(cx);
                        }
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub(crate) fn cycle_board_width_mode(&mut self, cx: &mut Context<Self>) {
        self.board_ui.width_mode = self.board_ui.width_mode.next();
        cx.notify();
    }

    pub(crate) fn ensure_active_board_loaded(&mut self) {
        if !self.board_ui.open || self.active_section != super::NavSection::Lanes {
            return;
        }
        let Some((repo_path, lane)) = super::workspace::find_active_lane_in(&self.ui.sidebar_state)
            .map(|(r, l)| (r.to_string(), l.clone()))
        else {
            return;
        };
        let addr = lane.address.key();
        self.ui.sidebar_state.canvas_unread.remove(&addr);
        let (proj, lane_key) = board_snapshot_keys(&repo_path, &lane);
        let has_snapshot = self
            .ui
            .board_snapshots
            .get(&proj)
            .is_some_and(|m| m.contains_key(&lane_key));
        if !has_snapshot && self.board_ui.last_fetched_lane.as_deref() != Some(addr.as_str()) {
            self.board_ui.last_fetched_lane = Some(addr);
            crate::app::dispatch_window_event(
                crate::events::AppEvent::BoardRead {
                    repo_path,
                    lane: board_rpc_lane_arg(&lane.address.name),
                },
                &mut self.ui,
                &self.runtime,
            );
        }
    }

    pub(crate) fn select_board_item(
        &mut self,
        lane_addr: &str,
        lane_name: &str,
        item_id: &str,
        cx: &mut Context<Self>,
    ) {
        self.board_ui
            .selected_item_by_lane
            .insert(lane_addr.to_string(), item_id.to_string());
        self.board_ui.confirm_clear = false;
        crate::app::dispatch_window_event(
            crate::events::AppEvent::BoardMutate {
                method: "board_set_cursor".to_string(),
                body: serde_json::json!({
                    "scope": "lane",
                    "lane": board_rpc_lane_arg(lane_name),
                    "item_id": item_id,
                }),
            },
            &mut self.ui,
            &self.runtime,
        );
        cx.notify();
    }

    pub(crate) fn delete_board_item(
        &mut self,
        lane_name: &str,
        item_id: &str,
        cx: &mut Context<Self>,
    ) {
        crate::app::dispatch_window_event(
            crate::events::AppEvent::BoardMutate {
                method: "board_delete_item".to_string(),
                body: serde_json::json!({
                    "scope": "lane",
                    "lane": board_rpc_lane_arg(lane_name),
                    "item_id": item_id,
                }),
            },
            &mut self.ui,
            &self.runtime,
        );
        cx.notify();
    }

    pub(crate) fn clear_board_items(&mut self, lane_name: &str, cx: &mut Context<Self>) {
        self.board_ui.confirm_clear = false;
        if let Some(addr) = self.ui.sidebar_state.active_lane_address.as_deref() {
            self.board_ui.selected_item_by_lane.remove(addr);
        }
        self.board_ui.hide_webview();
        crate::app::dispatch_window_event(
            crate::events::AppEvent::BoardMutate {
                method: "board_clear".to_string(),
                body: serde_json::json!({
                    "scope": "lane",
                    "lane": board_rpc_lane_arg(lane_name),
                }),
            },
            &mut self.ui,
            &self.runtime,
        );
        cx.notify();
    }

    /// Creo 操作（Creorize / 同期 / 再読込）を daemon に頼む。実行中の item は押しても何もしない（連打抑止）。
    pub(crate) fn run_creo_op(
        &mut self,
        method: &str,
        lane_name: &str,
        item_id: &str,
        cx: &mut Context<Self>,
    ) {
        if self.board_ui.creo_pending.contains_key(item_id) {
            return;
        }
        self.board_ui
            .creo_pending
            .insert(item_id.to_string(), method.to_string());
        self.board_ui.creo_menu_item = None;
        self.board_ui.notice = None;
        crate::app::dispatch_window_event(
            crate::events::AppEvent::BoardMutate {
                method: method.to_string(),
                body: serde_json::json!({
                    "scope": "lane",
                    "lane": board_rpc_lane_arg(lane_name),
                    "item_id": item_id,
                }),
            },
            &mut self.ui,
            &self.runtime,
        );
        cx.notify();
    }

    pub(crate) fn toggle_creo_menu(&mut self, item_id: &str, cx: &mut Context<Self>) {
        if self.board_ui.creo_menu_item.as_deref() == Some(item_id) {
            self.board_ui.creo_menu_item = None;
        } else {
            self.board_ui.creo_menu_item = Some(item_id.to_string());
            self.board_ui.creo_copied_item = None;
            // 浮きメニューの下に WebView が残らないよう、この frame で先に隠す。
            self.board_ui.hide_webview();
        }
        cx.notify();
    }

    pub(crate) fn run_creo_menu_action(
        &mut self,
        action: CreoMenuAction,
        lane_name: &str,
        item_id: &str,
        memory_id: &str,
        cx: &mut Context<Self>,
    ) {
        match action {
            CreoMenuAction::CopyId => {
                cx.write_to_clipboard(ClipboardItem::new_string(memory_id.to_string()));
                // メニューは開いたまま「コピーしました」で知らせる（外をクリックで閉じる）。
                self.board_ui.creo_copied_item = Some(item_id.to_string());
                cx.notify();
            }
            CreoMenuAction::OpenInCreo => {
                self.board_ui.creo_menu_item = None;
                crate::app::dispatch_window_event(
                    crate::events::AppEvent::BoardCreoOpen {
                        memory_id: memory_id.to_string(),
                    },
                    &mut self.ui,
                    &self.runtime,
                );
                cx.notify();
            }
            CreoMenuAction::Push => self.run_creo_op(METHOD_CREO_PUSH, lane_name, item_id, cx),
            CreoMenuAction::Pull => self.run_creo_op(METHOD_CREO_PULL, lane_name, item_id, cx),
        }
    }

    pub(crate) fn open_board_item_in_browser(&self, item: &BoardItem, theme: &CreoTheme) {
        let html = build_export_html(item, theme);
        let token = sanitize_filename_token(&item.id);
        self.runtime.rt_handle.spawn_blocking(move || {
            let dir = std::env::temp_dir().join(BOARD_EXPORT_DIR);
            if let Err(err) = std::fs::create_dir_all(&dir) {
                tracing::warn!(%err, "failed to create board export dir");
                return;
            }
            let path = dir.join(format!("vp-board-{token}.html"));
            if let Err(err) = std::fs::write(&path, html) {
                tracing::warn!(%err, path = %path.display(), "failed to write board export html");
                return;
            }
            let target = path.to_string_lossy().into_owned();
            if let Err(err) = webbrowser::open(&target) {
                tracing::warn!(%err, path = %target, "failed to open board export in browser");
            }
        });
    }
}

// ---------------------------------------------------------------------------
// draw.io: 書き出し・元ファイル追従・外部起動・ピン留め（actions）
// ---------------------------------------------------------------------------

/// 表示する draw.io item の現在の姿（data）。元ファイルの最新内容があればそちらを使う。
pub(crate) struct DrawioView {
    pub(crate) content: String,
    pub(crate) pages: Result<Vec<crate::drawio::DrawioPage>, String>,
    pub(crate) page_index: usize,
    pub(crate) render_key: String,
}

impl DrawioBoardState {
    /// 元ファイルの見張りを止める（世代を進めると走っているループは次の周回で抜ける）。
    pub(crate) fn stop_watch(&mut self) {
        if self.watching.take().is_some() {
            self.watch_gen = self.watch_gen.wrapping_add(1);
        }
    }

    /// 書き出しを始めてよければ Pending を入れて true。書き出し中・済みのキーは false。
    /// memo が上限に達したら、書き出し中（Pending）以外を捨てる（同じキーの二重書き出しを防ぐ）。
    pub(crate) fn begin_render(&mut self, key: &str) -> bool {
        if self.renders.contains_key(key) {
            return false;
        }
        if self.renders.len() >= DRAWIO_RENDER_MEMO_LIMIT {
            self.renders
                .retain(|_, r| matches!(r, crate::drawio::DrawioRender::Pending));
        }
        self.renders
            .insert(key.to_string(), crate::drawio::DrawioRender::Pending);
        true
    }

    /// Reload: 最新内容は残したまま（古い item.content に戻して余分に書き出さない）、次の見張りで必ず読み直し、
    /// 今のページの書き出し結果（書き出し中を除く）を捨ててやり直す。
    pub(crate) fn invalidate(&mut self, item_id: &str, render_key: &str) {
        if let Some(live) = self.live.get_mut(item_id) {
            live.mtime = None;
        }
        if !matches!(
            self.renders.get(render_key),
            Some(crate::drawio::DrawioRender::Pending)
        ) {
            self.renders.remove(render_key);
        }
    }

    /// board に無くなった item の状態を捨てる（元ファイルの全文を抱え続けない）。
    pub(crate) fn retain_items(&mut self, alive: &std::collections::HashSet<&str>) {
        self.live.retain(|id, _| alive.contains(id.as_str()));
        self.page_by_item
            .retain(|id, _| alive.contains(id.as_str()));
    }

    pub(crate) fn view(&self, item: &BoardItem) -> DrawioView {
        let content = self
            .live
            .get(&item.id)
            .map_or_else(|| item.content.clone(), |l| l.content.clone());
        let pages = crate::drawio::parse_drawio_pages(&content);
        let count = pages.as_ref().map_or(1, |p| p.len().max(1));
        let page_index = self
            .page_by_item
            .get(&item.id)
            .copied()
            .unwrap_or(0)
            .min(count - 1);
        let render_key = crate::drawio::render_cache_key(&content, page_index);
        DrawioView {
            content,
            pages,
            page_index,
            render_key,
        }
    }
}

impl VpShell {
    /// まだ書き出していないページなら、バックグラウンドで SVG にする（UI スレッドは塞がない）。
    pub(crate) fn ensure_drawio_render(
        &mut self,
        item: &BoardItem,
        view: &DrawioView,
        cx: &mut Context<Self>,
    ) {
        if !self.board_ui.drawio.begin_render(&view.render_key) {
            return;
        }
        let key = view.render_key.clone();
        let content = view.content.clone();
        let page_index = view.page_index;
        let source = item.source_path.clone().map(std::path::PathBuf::from);
        let job = self.runtime.rt_handle.spawn_blocking(move || {
            let cli = crate::drawio::find_drawio_cli(
                &crate::drawio::CliEnv::from_process(),
                std::path::Path::is_file,
            );
            crate::drawio::render_page(
                &content,
                page_index,
                source.as_deref(),
                cli.as_deref(),
                &drawio_cache_dir(),
            )
        });
        cx.spawn(async move |this, cx| {
            let render = job.await.unwrap_or_else(|e| {
                crate::drawio::DrawioRender::Unavailable(format!("書き出しが中断されました: {e}"))
            });
            let _ = this.update(cx, |shell, cx| {
                shell.board_ui.drawio.renders.insert(key, render);
                cx.notify();
            });
        })
        .detach();
    }

    /// 元ファイルを持つ draw.io item を表示している間、mtime を定期的に見て内容の変化に追従する。
    pub(crate) fn ensure_drawio_watch(&mut self, item: &BoardItem, cx: &mut Context<Self>) {
        let Some(path) = item.source_path.clone() else {
            return;
        };
        let state = &mut self.board_ui.drawio;
        if state.watching.as_deref() == Some(item.id.as_str()) {
            return;
        }
        state.watching = Some(item.id.clone());
        state.watch_gen = state.watch_gen.wrapping_add(1);
        let generation = state.watch_gen;
        let item_id = item.id.clone();
        let rt = self.runtime.rt_handle.clone();
        cx.spawn(async move |this, cx| {
            loop {
                let last = this
                    .update(cx, |shell, _| {
                        let open = shell.board_ui.open;
                        let st = &mut shell.board_ui.drawio;
                        if st.watch_gen != generation {
                            return None;
                        }
                        if !open {
                            // 閉じたら見張りを畳む（再び開いた時に張り直せるよう watching も外す）。
                            st.watching = None;
                            return None;
                        }
                        Some(st.live.get(&item_id).and_then(|l| l.mtime))
                    })
                    .ok()
                    .flatten();
                let Some(last_mtime) = last else {
                    break;
                };
                let p = std::path::PathBuf::from(&path);
                let changed = rt
                    .spawn_blocking(move || crate::drawio::read_source_if_changed(&p, last_mtime))
                    .await;
                if let Ok(Ok(Some((mtime, content)))) = changed {
                    let id = item_id.clone();
                    let _ = this.update(cx, |shell, cx| {
                        // 見張り始め（前回の mtime 無し）の読み込みは保存ではないので流さない。
                        if last_mtime.is_some() {
                            shell.forward_drawio_save_to_creo(&id, &content);
                        }
                        shell.board_ui.drawio.live.insert(
                            id,
                            DrawioLiveSource {
                                mtime: Some(mtime),
                                content,
                            },
                        );
                        cx.notify();
                    });
                }
                cx.background_executor().timer(DRAWIO_WATCH_INTERVAL).await;
            }
        })
        .detach();
    }

    /// Creorize 済みの drawio item の元ファイルが保存されたら、Board の本文を最新にする（daemon の
    /// `board_update` が Creo への自動同期を予約する）。未保存の item は従来どおり表示だけ追従する。
    pub(crate) fn forward_drawio_save_to_creo(&mut self, item_id: &str, xml: &str) {
        let Some((linked_id, lane)) = self.board_ui.drawio.creo_link.clone() else {
            return;
        };
        if linked_id != item_id {
            return;
        }
        crate::app::dispatch_window_event(
            crate::events::AppEvent::BoardMutate {
                method: "board_update".to_string(),
                body: serde_json::json!({
                    "scope": "lane",
                    "lane": lane,
                    "id": item_id,
                    "content": xml,
                    "content_type": "drawio",
                }),
            },
            &mut self.ui,
            &self.runtime,
        );
    }

    /// Reload: 元ファイルを次の見張りで必ず読み直す。
    pub(crate) fn reload_drawio_item(
        &mut self,
        item_id: &str,
        render_key: &str,
        cx: &mut Context<Self>,
    ) {
        let state = &mut self.board_ui.drawio;
        state.invalidate(item_id, render_key);
        // 見張りを張り直して即時に読む（古い見張りは世代違いで止まる）。
        state.stop_watch();
        cx.notify();
    }

    pub(crate) fn select_drawio_page(
        &mut self,
        item_id: &str,
        page: usize,
        cx: &mut Context<Self>,
    ) {
        self.board_ui
            .drawio
            .page_by_item
            .insert(item_id.to_string(), page);
        cx.notify();
    }

    /// 外部の draw.io（無ければ OS の関連付け）で開く。
    pub(crate) fn open_in_drawio_app(&self, path: std::path::PathBuf) {
        self.runtime.rt_handle.spawn_blocking(move || {
            if let Err(err) = crate::drawio::open_externally(&path) {
                tracing::warn!(path = %path.display(), %err, "draw.io で開けませんでした");
            }
        });
    }

    /// `.drawio` ファイルをアクティブな lane の Board に図版として貼り、Board を開いて選択する。
    pub(crate) fn pin_drawio_file_to_board(
        &mut self,
        full_path: std::path::PathBuf,
        cx: &mut Context<Self>,
    ) {
        let Some((_, lane)) = super::workspace::find_active_lane_in(&self.ui.sidebar_state)
            .map(|(r, l)| (r.to_string(), l.clone()))
        else {
            tracing::debug!("drawio pin skip — active lane 無し");
            return;
        };
        let lane_addr = lane.address.key();
        let lane_arg = board_rpc_lane_arg(&lane.address.name);
        let read_path = full_path.clone();
        let job = self
            .runtime
            .rt_handle
            .spawn_blocking(move || prepare_drawio_pin(&read_path));
        cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |shell, cx| {
                let (canonical_path, xml) = match result {
                    Ok(Ok(pair)) => pair,
                    Ok(Err(e)) => {
                        tracing::warn!(path = %full_path.display(), %e, "drawio を読めません");
                        shell.board_ui.notice = Some(format!(
                            "Board へ送れませんでした（{}）: {e}",
                            crate::chat::media::display_file_name(&full_path)
                        ));
                        shell.open_board(cx);
                        return;
                    }
                    Err(e) => {
                        tracing::warn!(%e, "drawio 読み込みが中断されました");
                        shell.board_ui.notice =
                            Some(format!("draw.io の読み込みが中断されました: {e}"));
                        shell.open_board(cx);
                        return;
                    }
                };
                shell.board_ui.notice = None;
                let title = canonical_path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned());
                let body = drawio_show_body(&xml, &canonical_path, title, lane_arg);
                // 新しい item へ cursor が移るので、lane の手動選択は外して追従させる。
                shell.board_ui.selected_item_by_lane.remove(&lane_addr);
                crate::app::dispatch_window_event(
                    crate::events::AppEvent::BoardMutate {
                        method: "show".to_string(),
                        body,
                    },
                    &mut shell.ui,
                    &shell.runtime,
                );
                shell.open_board(cx);
            });
        })
        .detach();
    }
}

/// `.drawio` ピン前に UNC を拒否し、`drawio::validate_source_path` で canonicalize・種別検証してから読む。
fn prepare_drawio_pin(path: &std::path::Path) -> Result<(std::path::PathBuf, String), String> {
    if crate::chat::media::is_unc_path(path) {
        return Err(format!(
            "UNC / ネットワーク path は Board へ送れません: {}",
            path.display()
        ));
    }
    let canonical = crate::drawio::validate_source_path(path)?;
    if crate::chat::media::is_unc_path(&canonical) {
        return Err(format!(
            "UNC / ネットワーク path は Board へ送れません: {}",
            canonical.display()
        ));
    }
    let bytes =
        crate::chat::media::read_capped(&canonical, crate::chat::media::MAX_BOARD_HTML_BYTES)?;
    let xml = String::from_utf8(bytes)
        .map_err(|e| format!("UTF-8 として読めません（{}）: {e}", canonical.display()))?;
    Ok((canonical, xml))
}

/// daemon `show` に渡す drawio の RepoMessage（`protocol::RepoMessage::Show` + `Content::Drawio` の wire 形）。
#[must_use]
pub fn drawio_show_body(
    xml: &str,
    source_path: &std::path::Path,
    title: Option<String>,
    lane: Option<String>,
) -> Value {
    let mut body = serde_json::json!({
        "type": "show",
        "pane_id": "main",
        "content": { "drawio": {
            "xml": xml,
            "source_path": source_path.to_string_lossy(),
        } },
        "append": false,
    });
    if let Some(title) = title {
        body["title"] = Value::String(title);
    }
    if let Some(lane) = lane {
        body["lane"] = Value::String(lane);
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_item(id: &str, ct: &str, content: &str) -> BoardItem {
        BoardItem {
            id: id.into(),
            content: content.into(),
            content_type: ct.into(),
            title: None,
            created_at: "2026-12-10T10:00:00Z".into(),
            updated_at: None,
            source_path: None,
            memory_id: None,
            memory_sync_error: None,
        }
    }

    #[test]
    fn pane_header_icons_are_phosphor_alpha_masks() {
        for svg in [board_icon_svg(), terminal_icon_svg()] {
            let text = std::str::from_utf8(&svg).unwrap();
            assert!(text.starts_with("<svg"));
            assert!(text.contains(r#"viewBox="0 0 256 256""#));
            // テーマ色で tint するためのアルファマスク（黒塗り 1 色）
            assert!(text.contains(r##"fill="#000000""##));
        }
        assert_ne!(&*board_icon_svg(), &*terminal_icon_svg());
    }

    #[test]
    fn board_toggle_icon_color_prefers_open_then_unread_then_ground() {
        let theme = CreoTheme::MINT_DARK;
        // 開いている = 主文字色（未読があっても）
        assert!(board_toggle_icon_color(&theme, true, 0) == theme.text_primary);
        assert!(board_toggle_icon_color(&theme, true, 3) == theme.text_primary);
        // 閉じていて未読あり = ブランド色
        assert!(board_toggle_icon_color(&theme, false, 2) == theme.brand_primary);
        // 通常 = 地の文字色
        assert!(board_toggle_icon_color(&theme, false, 0) == theme.text_tertiary);
    }

    #[test]
    fn board_width_mode_cycles_and_exposes_distinct_zoom_metadata() {
        use BoardWidthMode::*;
        assert_eq!(Split.next(), Wide);
        assert_eq!(Wide.next(), Maximized);
        assert_eq!(Maximized.next(), Split);
        assert_eq!(
            [Split, Wide, Maximized].map(BoardWidthMode::zoom_percent),
            [50, 65, 100]
        );
        let labels = [Split, Wide, Maximized].map(BoardWidthMode::aria_label);
        assert!(labels.iter().all(|l| !l.is_empty()));
        assert!(labels[0] != labels[1] && labels[1] != labels[2] && labels[0] != labels[2]);
    }

    #[test]
    fn board_width_mode_zoom_icons_are_valid_distinct_phosphor_masks() {
        use BoardWidthMode::*;
        let icons = [Split, Wide, Maximized].map(BoardWidthMode::icon_svg);
        for bytes in &icons {
            let text = std::str::from_utf8(bytes).expect("utf-8");
            assert!(text.contains(r#"viewBox="0 0 256 256""#));
            assert!(text.contains(r##"fill="#000000""##));
            assert!(!text.contains("currentColor"));
        }
        assert!(icons[0] != icons[1] && icons[1] != icons[2] && icons[0] != icons[2]);
    }

    #[test]
    fn focus_parent_hide_teardown_are_noop_without_webview() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let state = BoardUiState::new(rt.handle().clone());
        state.focus_parent();
        state.hide_webview();
        state.teardown();
        state.focus_parent();
        assert!(!state.webview_host.borrow().visible);
    }

    #[test]
    fn snapshot_reads_memory_reference_and_sync_state() {
        let snap = parse_board_snapshot(&serde_json::json!({
            "items": [
                { "id": "a", "content": "x", "contentType": "markdown", "createdAt": "t",
                  "memoryId": "mem_1CiA9xyz", "memorySyncError": "offline" },
                { "id": "b", "content": "y", "contentType": "markdown", "createdAt": "t",
                  "memoryId": "  " }
            ]
        }));
        assert_eq!(snap.items[0].memory_id.as_deref(), Some("mem_1CiA9xyz"));
        assert_eq!(snap.items[0].memory_sync_error.as_deref(), Some("offline"));
        assert_eq!(snap.items[1].memory_id, None, "空の参照は未保存扱い");
    }

    #[test]
    fn creo_chip_state_follows_pending_then_reference_then_sync_error() {
        let mut item = sample_item("a", "markdown", "x");
        assert_eq!(creo_chip_state(&item, false), CreoChipState::Unsaved);
        assert_eq!(creo_chip_state(&item, true), CreoChipState::Busy);
        item.memory_id = Some("mem_1".into());
        assert_eq!(creo_chip_state(&item, false), CreoChipState::Synced);
        item.memory_sync_error = Some("offline".into());
        assert_eq!(creo_chip_state(&item, false), CreoChipState::Unsynced);
        assert_eq!(creo_chip_state(&item, true), CreoChipState::Busy);
    }

    #[test]
    fn creorize_targets_the_six_daemon_formats() {
        for ct in ["markdown", "text", "log", "html", "drawio", "image"] {
            assert!(is_creorizable(&sample_item("a", ct, "x")), "{ct}");
        }
        for ct in ["svg", "mermaid", "json"] {
            assert!(!is_creorizable(&sample_item("a", ct, "x")), "{ct}");
        }
    }

    #[test]
    fn short_memory_id_keeps_prefix_and_marks_cut() {
        assert_eq!(short_memory_id("mem_1CiBanU85aPtv1wYrZZH7A"), "mem_1CiB…");
        assert_eq!(short_memory_id("mem_1Ci"), "mem_1Ci");
    }

    #[test]
    fn creo_menu_offers_copy_open_push_and_pull_except_pull_for_images() {
        let md = sample_item("a", "markdown", "x");
        assert_eq!(
            creo_menu_actions(&md),
            vec![
                CreoMenuAction::CopyId,
                CreoMenuAction::OpenInCreo,
                CreoMenuAction::Push,
                CreoMenuAction::Pull
            ]
        );
        let img = sample_item("a", "image", "data:image/png;base64,AA==");
        assert!(!creo_menu_actions(&img).contains(&CreoMenuAction::Pull));
        let mut sourced = sample_item("a", "drawio", "<mxfile/>");
        assert!(creo_menu_actions(&sourced).contains(&CreoMenuAction::Pull));
        sourced.source_path = Some("/tmp/a.drawio".into());
        assert!(
            !creo_menu_actions(&sourced).contains(&CreoMenuAction::Pull),
            "元ファイルのある draw.io は再読込を出さない"
        );
        assert_eq!(creo_busy_label(METHOD_CREORIZE), "保存中…");
        assert_eq!(creo_busy_label(METHOD_CREO_PULL), "再読込中…");
        assert_eq!(creo_busy_label(METHOD_CREO_PUSH), "同期中…");
        let labels: Vec<&str> = creo_menu_actions(&md).iter().map(|a| a.label()).collect();
        assert_eq!(
            labels,
            [
                "ID をコピー",
                "Creo で開く",
                "Creo へ同期",
                "Creo から再読込"
            ]
        );
    }

    /// 共有メニューは GPUI の浮き要素なので、開いている間は子 WebView を隠す。
    #[test]
    fn open_creo_menu_hides_the_child_webview() {
        let html = Some(BoardRenderMode::ChildWebView(BoardWebViewKind::Html));
        let open = creo_menu_open_for(Some("a"), Some("a"));
        assert!(open);
        assert!(!should_show_child_webview(
            true,
            NavSection::Lanes,
            true,
            open,
            html
        ));
        assert!(
            !creo_menu_open_for(Some("a"), Some("b")),
            "別 item に移ったらメニューは閉じる"
        );
        assert!(!creo_menu_open_for(None, Some("a")));
    }

    #[test]
    fn creo_pending_is_settled_only_by_its_own_operation() {
        let mut pending = std::collections::HashMap::new();
        pending.insert("a".to_string(), METHOD_CREORIZE.to_string());
        settle_creo_pending(&mut pending, "board_set_cursor", "a");
        assert!(pending.contains_key("a"), "別の操作の完了では解かない");
        settle_creo_pending(&mut pending, METHOD_CREO_PUSH, "a");
        assert!(pending.contains_key("a"));
        settle_creo_pending(&mut pending, METHOD_CREORIZE, "a");
        assert!(pending.is_empty());
    }

    /// Creo の参照・同期状態だけの broadcast は「見た目の変化」に数えない（通知・選択を消さない）。
    #[test]
    fn creo_only_board_update_does_not_count_as_a_view_change() {
        let prev = serde_json::json!({ "cursor": "a", "items": [
            { "id": "a", "content": "x", "contentType": "markdown", "memoryId": "mem_1" }
        ]});
        let creo_only = serde_json::json!({ "cursor": "a", "items": [
            { "id": "a", "content": "x", "contentType": "markdown", "memoryId": "mem_1",
              "memorySyncError": "offline" }
        ]});
        assert!(!board_update_changes_view(Some(&prev), &creo_only));
        let edited = serde_json::json!({ "cursor": "a", "items": [
            { "id": "a", "content": "y", "contentType": "markdown", "memoryId": "mem_1" }
        ]});
        assert!(board_update_changes_view(Some(&prev), &edited));
        let moved = serde_json::json!({ "cursor": "b", "items": prev["items"].clone() });
        assert!(board_update_changes_view(Some(&prev), &moved));
        assert!(
            board_update_changes_view(None, &creo_only),
            "前回が無ければ変化扱い"
        );
    }

    #[test]
    fn snapshot_for_message_uses_the_same_keys_as_the_store() {
        let mut snapshots = std::collections::HashMap::new();
        let mut lanes = std::collections::HashMap::new();
        lanes.insert(
            vp_paths::ROOT_LANE_NAME.to_string(),
            serde_json::json!({ "n": 1 }),
        );
        lanes.insert("feat".to_string(), serde_json::json!({ "n": 2 }));
        snapshots.insert("vp".to_string(), lanes);
        let root = serde_json::json!({ "type": "board_updated" });
        assert_eq!(
            board_snapshot_for_message(&snapshots, "/repos/vp", &root),
            Some(&serde_json::json!({ "n": 1 }))
        );
        let feat = serde_json::json!({ "type": "board_updated", "lane": "feat" });
        assert_eq!(
            board_snapshot_for_message(&snapshots, "/repos/vp", &feat),
            Some(&serde_json::json!({ "n": 2 }))
        );
        assert_eq!(
            board_snapshot_for_message(&snapshots, "/repos/other", &feat),
            None
        );
    }

    #[test]
    fn failure_notice_names_the_creo_action_and_drops_dispatch_prefix() {
        let raw = "repo dispatch 失敗 (key=/Users/x/vp): Creo にログインしていません";
        assert_eq!(
            board_failure_notice(METHOD_CREORIZE, raw),
            "Creorize できませんでした: Creo にログインしていません"
        );
        assert!(board_failure_notice(METHOD_CREO_PUSH, "x").starts_with("Creo へ同期"));
        assert!(board_failure_notice(METHOD_CREO_PULL, "x").starts_with("Creo から再読込"));
        assert_eq!(
            board_failure_notice("board_clear", "boom"),
            "Board 操作（board_clear）に失敗しました: boom"
        );
    }

    #[test]
    fn classify_render_mode_keeps_plain_markdown_and_text_in_native_gpui() {
        let md = sample_item("1", "markdown", "# Title\n\nHello **world**");
        let code_md = sample_item("2", "markdown", "```rust\nfn main() {}\n```");
        let txt = sample_item("3", "text", "plain log output");
        let json_it = sample_item("4", "json", r#"{"ok": true}"#);
        let code_it = sample_item("5", "code", "let x = 1;");

        assert_eq!(classify_render_mode(&md), BoardRenderMode::NativeGpui);
        assert_eq!(classify_render_mode(&code_md), BoardRenderMode::NativeGpui);
        assert_eq!(classify_render_mode(&txt), BoardRenderMode::NativeGpui);
        assert_eq!(classify_render_mode(&json_it), BoardRenderMode::NativeGpui);
        assert_eq!(classify_render_mode(&code_it), BoardRenderMode::NativeGpui);
    }

    #[test]
    fn classify_render_mode_routes_html_svg_mermaid_and_mermaid_markdown_to_child_webview() {
        let html = sample_item("1", "html", "<div>hello</div>");
        let svg = sample_item("2", "svg", "<svg></svg>");
        let mmd = sample_item("3", "mermaid", "flowchart LR\nA-->B");
        let md_mmd = sample_item(
            "4",
            "markdown",
            "# Arch\n\n```mermaid\nflowchart TD\n  A --> B\n```\n",
        );

        assert_eq!(
            classify_render_mode(&html),
            BoardRenderMode::ChildWebView(BoardWebViewKind::Html)
        );
        assert_eq!(
            classify_render_mode(&svg),
            BoardRenderMode::ChildWebView(BoardWebViewKind::Svg)
        );
        assert_eq!(
            classify_render_mode(&mmd),
            BoardRenderMode::ChildWebView(BoardWebViewKind::Mermaid)
        );
        assert_eq!(
            classify_render_mode(&md_mmd),
            BoardRenderMode::ChildWebView(BoardWebViewKind::MarkdownWithMermaid)
        );
    }

    #[test]
    fn should_show_child_webview_hides_on_close_native_mode_section_change_or_popover() {
        let wv = Some(BoardRenderMode::ChildWebView(BoardWebViewKind::Html));
        let gpui = Some(BoardRenderMode::NativeGpui);

        assert!(should_show_child_webview(
            true,
            NavSection::Lanes,
            true,
            false,
            wv
        ));
        assert!(!should_show_child_webview(
            false,
            NavSection::Lanes,
            true,
            false,
            wv
        ));
        assert!(!should_show_child_webview(
            true,
            NavSection::Devices,
            true,
            false,
            wv
        ));
        assert!(!should_show_child_webview(
            true,
            NavSection::Settings,
            true,
            false,
            wv
        ));
        assert!(!should_show_child_webview(
            true,
            NavSection::Lanes,
            false,
            false,
            wv
        ));
        assert!(!should_show_child_webview(
            true,
            NavSection::Lanes,
            true,
            true,
            wv
        ));
        assert!(!should_show_child_webview(
            true,
            NavSection::Lanes,
            true,
            false,
            gpui
        ));
        assert!(!should_show_child_webview(
            true,
            NavSection::Lanes,
            true,
            false,
            None
        ));
    }

    #[test]
    fn navigation_guard_allows_local_loads_and_delegates_http_links_to_external_browser() {
        assert_eq!(
            classify_navigation_url("about:blank"),
            NavigationDecision::AllowInWebView
        );
        assert_eq!(
            classify_navigation_url("about:srcdoc#section"),
            NavigationDecision::AllowInWebView
        );
        assert_eq!(
            classify_navigation_url("data:text/html,<h1>ok</h1>"),
            NavigationDecision::Deny
        );
        assert_eq!(
            classify_navigation_url("blob:null/1234"),
            NavigationDecision::AllowInWebView
        );
        assert_eq!(
            classify_navigation_url("https://example.com/docs"),
            NavigationDecision::OpenExternalBrowser
        );
        assert_eq!(
            classify_navigation_url("http://localhost:8080"),
            NavigationDecision::OpenExternalBrowser
        );
        assert_eq!(
            classify_navigation_url("file:///etc/passwd"),
            NavigationDecision::Deny
        );
        assert_eq!(
            classify_navigation_url("javascript:alert(1)"),
            NavigationDecision::Deny
        );
    }

    #[test]
    fn parse_board_snapshot_and_resolve_selected_item_follow_override_then_cursor_then_last() {
        let payload = json!({
            "type": "board_updated",
            "scope": "lane",
            "items": [
                {"id": "a", "content": "# First", "contentType": "markdown", "title": "First", "createdAt": "2026-12-10T10:00:00Z"},
                {"id": "b", "content": "<div>Second</div>", "contentType": "html", "createdAt": "2026-12-10T10:05:00Z"}
            ],
            "cursor": "a"
        });
        let snap = parse_board_snapshot(&payload);
        assert_eq!(snap.items.len(), 2);
        assert_eq!(snap.cursor.as_deref(), Some("a"));
        assert_eq!(resolve_selected_item(&snap, None).unwrap().id, "a");
        assert_eq!(resolve_selected_item(&snap, Some("b")).unwrap().id, "b");
        assert_eq!(
            resolve_selected_item(&snap, Some("missing")).unwrap().id,
            "a"
        );
        let no_cursor = BoardSnapshotView {
            cursor: None,
            ..snap.clone()
        };
        assert_eq!(
            resolve_selected_item(&no_cursor, None).unwrap().id,
            "a",
            "fallback picks index 0 (newest item in DB stack)"
        );
    }

    #[test]
    fn inject_into_full_html_document_ignores_header_tag_and_html_comments() {
        let doc = "<!DOCTYPE html><html><!-- <head> --><header>Top</header><body>Ok</body></html>";
        let injected = inject_into_full_html_document(doc, "<meta name=\"vp\">");
        assert!(injected.starts_with("<!DOCTYPE html><html><head><meta name=\"vp\"></head>"));
        assert!(injected.contains("<header>Top</header>"));
    }

    #[test]
    fn wrap_board_html_injects_theme_vars_and_csp_for_fragments_and_full_documents() {
        let theme = CreoTheme::MINT_DARK;
        let frag = sample_item("1", "html", "<h1>Hi</h1>");
        let wrapped = wrap_board_html(&frag, BoardWebViewKind::Html, &theme);
        assert!(wrapped.contains("Content-Security-Policy"));
        assert!(wrapped.contains("--color-surface-bg-base:"));
        assert!(wrapped.contains("<h1>Hi</h1>"));

        let full = sample_item(
            "2",
            "html",
            "<!DOCTYPE html><html><head><title>Arch</title></head><body><svg></svg></body></html>",
        );
        let wrapped_full = wrap_board_html(&full, BoardWebViewKind::Html, &theme);
        assert!(wrapped_full.contains("<title>Arch</title>"));
        assert!(wrapped_full.contains("Content-Security-Policy"));
        assert!(wrapped_full.contains("--color-brand-primary:"));
    }

    #[test]
    fn wrap_board_html_escapes_markdown_with_mermaid_safely() {
        let theme = CreoTheme::MINT_DARK;
        let md = sample_item(
            "3",
            "markdown",
            "# Diagram <script>alert(1)</script>\n\n```mermaid\nflowchart LR\n  A --> B\n```",
        );
        let wrapped = wrap_board_html(&md, BoardWebViewKind::MarkdownWithMermaid, &theme);
        assert!(wrapped.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(wrapped.contains("vp-mermaid-card"));
        assert!(wrapped.contains("A --&gt; B"));
    }

    #[test]
    fn board_rpc_lane_arg_maps_root_aliases_to_none() {
        assert_eq!(board_rpc_lane_arg("lead"), None);
        assert_eq!(board_rpc_lane_arg("root"), None);
        assert_eq!(board_rpc_lane_arg("main"), None);
        assert_eq!(
            board_rpc_lane_arg("gpui-board-and-devices"),
            Some("gpui-board-and-devices".to_string())
        );
    }

    // -----------------------------------------------------------------------
    // サムネ帯（フィルムストリップ）: 構造シルエット分類・サブラベル・Cursor 減光
    // -----------------------------------------------------------------------

    // --- draw.io -----------------------------------------------------------

    const DRAWIO_XML: &str = r#"<mxfile><diagram id="a" name="Overview"/><diagram id="b" name="&lt;Detail&gt;"/></mxfile>"#;

    #[test]
    fn snapshot_keeps_drawio_source_path() {
        let snap = parse_board_snapshot(&serde_json::json!({
            "items": [
                {"id": "d", "content": DRAWIO_XML, "contentType": "drawio", "createdAt": "t",
                 "sourcePath": "/r/docs/flow.drawio"},
                {"id": "m", "content": "x", "contentType": "markdown", "createdAt": "t"}
            ]
        }));
        assert_eq!(
            snap.items[0].source_path.as_deref(),
            Some("/r/docs/flow.drawio")
        );
        assert!(snap.items[1].source_path.is_none(), "旧 item は path 無し");
    }

    #[test]
    fn drawio_items_render_in_webview_as_diagram_named_draw_io() {
        let item = sample_item("d", "drawio", DRAWIO_XML);
        assert_eq!(
            classify_render_mode(&item),
            BoardRenderMode::ChildWebView(BoardWebViewKind::Drawio)
        );
        assert_eq!(classify_board_thumbnail(&item), BoardThumbnailKind::Diagram);
        assert_eq!(content_type_badge(&item), "Draw.io");
        assert_eq!(board_thumbnail_sublabel(&item), "Draw.io");
        // XML 本文の `--- ` / `+++ ` 風の行で Diff に化けない
        let tricky = sample_item("d2", "drawio", "--- a\n+++ b\n<mxfile/>");
        assert_eq!(
            classify_board_thumbnail(&tricky),
            BoardThumbnailKind::Diagram
        );
    }

    #[test]
    fn drawio_stage_embeds_svg_as_image_not_inline_markup() {
        let theme = CreoTheme::MINT_DARK;
        let html = drawio_stage_html(
            &crate::drawio::DrawioRender::Svg("<svg><script>alert(1)</script></svg>".into()),
            &theme,
        );
        assert!(html.contains("data:image/svg+xml;base64,"));
        assert!(!html.contains("<svg><script>"), "SVG を DOM に直挿ししない");
        assert!(html.contains(CONTENT_SECURITY_POLICY), "CSP を保つ");
        for control in ["vp-zoom-in", "vp-zoom-out", "vp-zoom-fit", "vp-zoom-reset"] {
            assert!(html.contains(control), "{control} が無い");
        }
    }

    #[test]
    fn drawio_notice_lists_escaped_pages_and_reason() {
        let theme = CreoTheme::MINT_DARK;
        let html = drawio_notice_html(
            &crate::drawio::parse_drawio_pages(DRAWIO_XML).unwrap(),
            "draw.io デスクトップアプリが見つかりません",
            &theme,
        );
        assert!(html.contains("Overview"));
        assert!(html.contains("&lt;Detail&gt;"), "ページ名は escape する");
        assert!(html.contains("draw.io デスクトップアプリが見つかりません"));
        assert!(html.contains(CONTENT_SECURITY_POLICY));
    }

    #[test]
    fn drawio_show_body_matches_daemon_show_wire_shape() {
        let body = drawio_show_body(
            "<mxfile/>",
            std::path::Path::new("/r/docs/a.drawio"),
            Some("a.drawio".into()),
            Some("drawio-support".into()),
        );
        assert_eq!(body["type"], "show");
        assert_eq!(body["content"]["drawio"]["xml"], "<mxfile/>");
        assert_eq!(body["content"]["drawio"]["source_path"], "/r/docs/a.drawio");
        assert_eq!(body["title"], "a.drawio");
        assert_eq!(body["lane"], "drawio-support");
        let lead = drawio_show_body("<mxfile/>", std::path::Path::new("/a.drawio"), None, None);
        assert!(
            lead.get("lane").is_none(),
            "lead は lane を省く（旧 consumer の main 扱い）"
        );
    }

    #[test]
    fn drawio_view_prefers_live_source_and_clamps_page() {
        let mut state = DrawioBoardState::default();
        let item = sample_item("d", "drawio", DRAWIO_XML);
        let v = state.view(&item);
        assert_eq!(v.pages.as_ref().unwrap().len(), 2);
        assert_eq!(v.page_index, 0);

        state.page_by_item.insert("d".into(), 9);
        assert_eq!(
            state.view(&item).page_index,
            1,
            "範囲外のページは末尾に寄せる"
        );

        state.live.insert(
            "d".into(),
            DrawioLiveSource {
                mtime: Some(std::time::SystemTime::UNIX_EPOCH),
                content: r#"<mxfile><diagram name="only"/></mxfile>"#.into(),
            },
        );
        let v = state.view(&item);
        assert_eq!(
            v.pages.as_ref().unwrap()[0].name,
            "only",
            "元ファイルの最新内容を使う"
        );
        assert_eq!(v.page_index, 0);
        assert_ne!(
            v.render_key,
            crate::drawio::render_cache_key(DRAWIO_XML, 0),
            "内容が変われば書き出しキーも変わる"
        );

        let broken = sample_item("x", "drawio", "<mxfile");
        let v = DrawioBoardState::default().view(&broken);
        assert!(v.pages.is_err());
        assert_eq!(v.page_index, 0);
    }

    #[test]
    fn drawio_body_prefers_svg_even_if_pages_cannot_be_listed() {
        use crate::drawio::DrawioRender;
        let theme = CreoTheme::MINT_DARK;
        let svg = DrawioRender::Svg("<svg/>".into());
        let html = drawio_body_html(&svg, &Err("XML を読めません".into()), &theme);
        assert!(
            html.contains("data:image/svg+xml;base64,"),
            "描けた SVG を優先する"
        );

        let na = DrawioRender::Unavailable("CLI なし".into());
        let pages = crate::drawio::parse_drawio_pages(DRAWIO_XML);
        let html = drawio_body_html(&na, &pages, &theme);
        assert!(html.contains("CLI なし") && html.contains("Overview"));
        let html = drawio_body_html(&na, &Err("XML を読めません".into()), &theme);
        assert!(html.contains("XML を読めません"));
        let html = drawio_body_html(&DrawioRender::Pending, &pages, &theme);
        assert!(html.contains("書き出しています"));
    }

    #[test]
    fn render_memo_overflow_keeps_in_flight_exports() {
        use crate::drawio::DrawioRender;
        let mut state = DrawioBoardState::default();
        state.renders.insert("busy".into(), DrawioRender::Pending);
        for i in 0..DRAWIO_RENDER_MEMO_LIMIT {
            state
                .renders
                .insert(format!("done{i}"), DrawioRender::Svg(String::new()));
        }
        assert!(state.begin_render("new"), "新しいキーは書き出しを始める");
        assert_eq!(
            state.renders.get("busy"),
            Some(&DrawioRender::Pending),
            "書き出し中は消さない（同じキーの二重書き出しを防ぐ）"
        );
        assert!(!state.renders.contains_key("done0"));
        assert!(
            !state.begin_render("busy"),
            "書き出し中のキーは二度始めない"
        );
        assert!(!state.begin_render("new"));
    }

    #[test]
    fn reload_keeps_live_content_but_forces_reread_and_rerender() {
        use crate::drawio::DrawioRender;
        let mut state = DrawioBoardState::default();
        state.live.insert(
            "d".into(),
            DrawioLiveSource {
                mtime: Some(std::time::SystemTime::UNIX_EPOCH),
                content: "<mxfile>new</mxfile>".into(),
            },
        );
        state
            .renders
            .insert("k".into(), DrawioRender::Unavailable("失敗".into()));
        state.renders.insert("busy".into(), DrawioRender::Pending);
        state.invalidate("d", "k");
        let live = state
            .live
            .get("d")
            .expect("最新内容は残す（古い item.content に戻さない）");
        assert_eq!(live.content, "<mxfile>new</mxfile>");
        assert!(live.mtime.is_none(), "次の見張りで必ず読み直す");
        assert!(
            !state.renders.contains_key("k"),
            "失敗した書き出しをやり直す"
        );
        state.invalidate("d", "busy");
        assert_eq!(
            state.renders.get("busy"),
            Some(&DrawioRender::Pending),
            "書き出し中は消さない"
        );
    }

    #[test]
    fn drawio_state_forgets_items_that_left_the_board() {
        let mut state = DrawioBoardState::default();
        for id in ["keep", "gone"] {
            state.page_by_item.insert(id.into(), 1);
            state.live.insert(
                id.into(),
                DrawioLiveSource {
                    mtime: Some(std::time::SystemTime::UNIX_EPOCH),
                    content: "x".into(),
                },
            );
        }
        state.retain_items(&std::collections::HashSet::from(["keep"]));
        assert!(state.live.contains_key("keep") && !state.live.contains_key("gone"));
        assert!(
            state.page_by_item.contains_key("keep") && !state.page_by_item.contains_key("gone")
        );
    }

    #[test]
    fn image_board_item_renders_natively_and_never_uses_data_uri_as_label() {
        let mut item = sample_item("img-1", "image", "data:image/png;base64,AAAA");
        item.source_path = Some("/tmp/shots/01-dark.png".into());
        assert_eq!(classify_render_mode(&item), BoardRenderMode::NativeGpui);
        assert_eq!(content_type_badge(&item), "Image");
        assert_eq!(classify_board_thumbnail(&item), BoardThumbnailKind::Image);
        assert_eq!(board_thumbnail_sublabel(&item), "Image");
        let label = item_label(&item, 0);
        assert_eq!(label, "#1 01-dark.png");
        assert!(!label.contains("data:image"));

        let html = build_export_html(&item, &CreoTheme::MINT_DARK);
        assert!(html.contains("<img src=\"data:image/png;base64,AAAA\""));
        assert!(!html.contains("<pre><code>"));
    }

    #[test]
    fn board_image_state_clear_releases_image_and_advances_generation() {
        let mut state = BoardImageState::default();
        let before_gen = state.generation;
        let orig = Arc::new(gpui::Image::from_bytes(
            gpui::ImageFormat::Png,
            vec![1, 2, 3],
        ));
        state.item_id = Some("img-1".into());
        state.item_signature = Some((None, 42));
        state.loading = true;
        state.status = BoardImageStatus::Original(Arc::clone(&orig));
        let released = state.clear().expect("remove_asset 対象の画像を返す");
        assert!(Arc::ptr_eq(&released, &orig));
        assert!(state.item_id.is_none());
        assert!(state.item_signature.is_none());
        assert!(!state.loading);
        assert!(matches!(state.status, BoardImageStatus::Empty));
        assert_ne!(state.generation, before_gen);
        assert!(state.clear().is_none(), "2 回目の clear は no-op");

        // item_signature は thumb や source_path の変化を検出する
        let a = sample_item("img-1", "image", "data:image/png;base64,AAAA");
        let b = sample_item("img-1", "image", "data:image/png;base64,BBBB");
        assert_ne!(
            board_image_item_signature(&a),
            board_image_item_signature(&b)
        );
    }

    #[cfg(unix)]
    #[test]
    fn prepare_drawio_pin_rejects_symlink_to_non_drawio() {
        let dir = std::env::temp_dir().join(format!("vp-drawio-pin-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let secret = dir.join("secret.txt");
        std::fs::write(&secret, "TOP SECRET").unwrap();
        let fake = dir.join("evil.drawio");
        std::os::unix::fs::symlink(&secret, &fake).unwrap();
        assert!(prepare_drawio_pin(&fake).is_err());

        let real = dir.join("ok.drawio");
        std::fs::write(&real, DRAWIO_XML).unwrap();
        let (canonical, xml) = prepare_drawio_pin(&real).unwrap();
        assert!(canonical.ends_with("ok.drawio"));
        assert_eq!(xml, DRAWIO_XML);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn drawio_export_without_render_state_shows_page_notice() {
        let theme = CreoTheme::MINT_DARK;
        let html = build_export_html(&sample_item("d", "drawio", DRAWIO_XML), &theme);
        assert!(html.contains("Overview"));
        let broken = build_export_html(&sample_item("d", "drawio", "<mxfile"), &theme);
        assert!(
            broken.contains("XML を読めません"),
            "不正 XML でも panic しない"
        );
    }

    fn titled(mut item: BoardItem, title: &str) -> BoardItem {
        item.title = Some(title.into());
        item
    }

    #[test]
    fn thumbnail_diff_by_content_type_title_fence_and_hunk() {
        use BoardThumbnailKind::*;
        assert_eq!(
            classify_board_thumbnail(&sample_item("1", "diff", "x")),
            Diff
        );
        // タイトルの単語一致（大文字小文字無視）
        assert_eq!(
            classify_board_thumbnail(&titled(sample_item("2", "markdown", "本文"), "Review DIFF")),
            Diff
        );
        // 和文に直接続く diff も単語として拾う（CJK は区切り扱い）
        assert_eq!(
            classify_board_thumbnail(&titled(
                sample_item("2b", "markdown", "本文"),
                "PR #1428 のdiff"
            )),
            Diff
        );
        assert_eq!(
            classify_board_thumbnail(&titled(
                sample_item("2c", "markdown", "本文"),
                "diffレビュー"
            )),
            Diff
        );
        // 部分一致は単語ではないので Diff にしない
        assert_eq!(
            classify_board_thumbnail(&titled(sample_item("3", "markdown", "本文"), "difficulty")),
            Document
        );
        // fenced code block が diff / patch
        assert_eq!(
            classify_board_thumbnail(&sample_item(
                "4",
                "markdown",
                "変更点\n\n```diff\n-a\n+b\n```\n"
            )),
            Diff
        );
        assert_eq!(
            classify_board_thumbnail(&sample_item("5", "markdown", "```patch\n-a\n+b\n```\n")),
            Diff
        );
        // diff hunk（@@ 行 / --- と +++ の行対）
        assert_eq!(
            classify_board_thumbnail(&sample_item("6", "text", "@@ -1,2 +1,2 @@\n-a\n+b\n")),
            Diff
        );
        assert_eq!(
            classify_board_thumbnail(&sample_item("7", "log", "--- a/x.rs\n+++ b/x.rs\n")),
            Diff
        );
    }

    #[test]
    fn thumbnail_markdown_thematic_break_is_not_mistaken_for_diff() {
        // `---` 区切り線だけでは diff の行対にならない
        let md = sample_item("1", "markdown", "# 見出し\n\n本文\n\n---\n\n続き\n");
        assert_eq!(classify_board_thumbnail(&md), BoardThumbnailKind::Document);
    }

    #[test]
    fn thumbnail_table_diagram_layout_code_and_document() {
        use BoardThumbnailKind::*;
        let table = sample_item(
            "1",
            "markdown",
            "# 一覧\n\n| a | b |\n|---|---|\n| 1 | 2 |\n",
        );
        assert_eq!(classify_board_thumbnail(&table), Table);

        assert_eq!(
            classify_board_thumbnail(&sample_item("2", "mermaid", "flowchart LR\nA-->B")),
            Diagram
        );
        assert_eq!(
            classify_board_thumbnail(&sample_item("3", "svg", "<svg></svg>")),
            Diagram
        );
        let md_mmd = sample_item(
            "4",
            "markdown",
            "# Arch\n\n```mermaid\nflowchart TD\n  A --> B\n```\n",
        );
        assert_eq!(classify_board_thumbnail(&md_mmd), Diagram);

        assert_eq!(
            classify_board_thumbnail(&sample_item("5", "html", "<div>hi</div>")),
            UiLayout
        );

        for ct in ["json", "code", "log"] {
            assert_eq!(
                classify_board_thumbnail(&sample_item("6", ct, "{\"ok\": true}")),
                Code,
                "{ct}"
            );
        }
        let code_md = sample_item(
            "7",
            "markdown",
            "例\n\n```rust\nfn main() {\n    println!(\"hello\");\n    let x = 1 + 2;\n}\n```\n",
        );
        assert_eq!(classify_board_thumbnail(&code_md), Code);
        // 本文主体でコードが少しだけなら Document
        let prose_md = sample_item(
            "8",
            "markdown",
            "# 設計メモ\n\nこれは長めの本文です。設計の背景と理由を説明する段落がいくつも続きます。\n\nさらに詳しい説明が続きます。読み手のための補足です。\n\n```sh\nls\n```\n",
        );
        assert_eq!(classify_board_thumbnail(&prose_md), Document);

        assert_eq!(
            classify_board_thumbnail(&sample_item("9", "markdown", "# T\n\n本文")),
            Document
        );
        assert_eq!(
            classify_board_thumbnail(&sample_item("10", "text", "plain")),
            Document
        );
    }

    #[test]
    fn thumbnail_priority_diff_wins_over_table_and_diagram() {
        let both = sample_item(
            "1",
            "markdown",
            "| a | b |\n|---|---|\n| 1 | 2 |\n\n```diff\n-a\n+b\n```\n",
        );
        assert_eq!(classify_board_thumbnail(&both), BoardThumbnailKind::Diff);
        let table_and_mermaid = sample_item(
            "2",
            "markdown",
            "| a |\n|---|\n| 1 |\n\n```mermaid\nflowchart LR\nA-->B\n```\n",
        );
        assert_eq!(
            classify_board_thumbnail(&table_and_mermaid),
            BoardThumbnailKind::Table
        );
    }

    #[test]
    fn thumbnail_sublabel_names_container_and_structure() {
        let cases = [
            (
                sample_item("1", "markdown", "```diff\n-a\n+b\n```"),
                "MD · Diff",
            ),
            (
                sample_item("2", "markdown", "| a |\n|---|\n| 1 |\n"),
                "MD · Table",
            ),
            (
                sample_item("3", "markdown", "```mermaid\nflowchart LR\nA-->B\n```"),
                "MD · Mermaid",
            ),
            (
                sample_item("4", "markdown", "```rust\nfn main() {}\n```"),
                "MD · Code",
            ),
            (sample_item("5", "markdown", "# T\n\n本文"), "Markdown"),
            (
                sample_item("6", "mermaid", "flowchart LR\nA-->B"),
                "Mermaid",
            ),
            (sample_item("7", "html", "<p>x</p>"), "HTML"),
            (sample_item("8", "svg", "<svg/>"), "SVG"),
            (sample_item("9", "json", "{}"), "JSON"),
            (sample_item("10", "code", "let x = 1;"), "Code"),
            (sample_item("11", "log", "started"), "Log"),
            (sample_item("12", "text", "plain"), "Text"),
            (sample_item("13", "diff", "-a\n+b"), "Diff"),
            (
                sample_item("14", "text", "@@ -1 +1 @@\n-a\n+b"),
                "Text · Diff",
            ),
            (sample_item("15", "patch", "-a\n+b"), "Diff"),
            (sample_item("16", "md", "# T\n\n本文"), "Markdown"),
            (sample_item("17", "MarkDown", "# T\n\n本文"), "Markdown"),
        ];
        for (item, want) in cases {
            assert_eq!(
                board_thumbnail_sublabel(&item),
                want,
                "{}",
                item.content_type
            );
        }
    }

    #[test]
    fn thumbnail_sublabel_agrees_with_metadata_badge_for_non_markdown_types() {
        // 同じ item でサムネのサブラベルと 3 段目のピルの表記がずれない
        for ct in ["html", "svg", "mermaid", "json", "code", "text", "plain"] {
            let item = sample_item("1", ct, "x");
            assert_eq!(
                board_thumbnail_sublabel(&item),
                content_type_badge(&item),
                "{ct}"
            );
        }
    }

    #[test]
    fn thumbnail_card_style_selected_is_monotone_and_lifted() {
        let theme = CreoTheme::MINT_DARK;
        let sel = board_thumbnail_card_style(&theme, true, false);
        assert!(sel.bg == theme.surface_surface);
        assert!(sel.border == theme.surface_border);
        assert!(sel.title_color == theme.text_primary);
        assert_eq!(sel.title_weight, gpui::FontWeight::SEMIBOLD);
        assert!((sel.opacity - 1.0).abs() < f32::EPSILON);
        assert!(sel.stage_bg == theme.surface_bg_base);
        // 選択中は hover しても変わらない
        assert_eq!(board_thumbnail_card_style(&theme, true, true), sel);
    }

    #[test]
    fn thumbnail_card_style_unselected_sinks_and_hover_lifts_partially() {
        let theme = CreoTheme::MINT_DARK;
        let sel = board_thumbnail_card_style(&theme, true, false);
        let idle = board_thumbnail_card_style(&theme, false, false);
        let hover = board_thumbnail_card_style(&theme, false, true);

        assert!(idle.bg == theme.surface_bg_base);
        assert!(idle.border == theme.surface_border_subtle);
        assert!(idle.title_color == theme.text_secondary);
        assert_eq!(idle.title_weight, gpui::FontWeight::NORMAL);
        assert!(idle.stage_bg == theme.surface_bg_subtle);
        // 選択中は非選択より一段浮いた面（別の面色）で、減光されていない
        assert!(sel.bg != idle.bg);
        assert!(idle.opacity < hover.opacity && hover.opacity < sel.opacity);

        assert!(hover.border == theme.surface_border);
        assert!(hover.bg == idle.bg);
    }

    #[test]
    fn thumbnail_card_style_never_uses_brand_colors_in_any_theme() {
        for theme in [
            CreoTheme::MINT_DARK,
            CreoTheme::MINT_LIGHT,
            CreoTheme::CONTRAST_DARK,
            CreoTheme::CONTRAST_LIGHT,
            CreoTheme::SORA_DARK,
            CreoTheme::SORA_LIGHT,
            CreoTheme::OLDSCHOOL_DARK,
            CreoTheme::OLDSCHOOL_LIGHT,
        ] {
            let brand = [theme.brand_primary, theme.brand_primary_subtle];
            for (selected, hovered) in [(true, false), (true, true), (false, false), (false, true)]
            {
                let st = board_thumbnail_card_style(&theme, selected, hovered);
                for c in [st.bg, st.border, st.title_color, st.stage_bg] {
                    assert!(
                        !brand.contains(&c),
                        "brand color leaked: sel={selected} hover={hovered}"
                    );
                }
            }
        }
    }
}
