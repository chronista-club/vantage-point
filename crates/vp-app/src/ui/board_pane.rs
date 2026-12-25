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
    CreoIconSize, CreoInput, CreoListGap, CreoPill, CreoPillShape, CreoPillSize, CreoPillVariant,
    CreoScrollList, CreoSurface, CreoTheme, PresenceDot, SurfaceElevation, SurfacePadding,
    logical_px, readable_brand_text, to_hsla, to_rgba, tokens,
};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, AppContext as _, Bounds, ClipboardItem, Context, Entity, Focusable,
    InteractiveElement, IntoElement, ObjectFit, ParentElement, Pixels, Role, ScrollHandle,
    SharedString, StatefulInteractiveElement, Styled, StyledImage, Window, canvas, div, img,
    relative,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::board_kanban::{KanbanCardCache, KanbanCardView};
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
    /// `browser` / `url` アイテム専用の分離 Browser WebView（`http(s)://` 遷移を許可）
    Browser,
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
/// Twin-Leg Billboard（自作、256×256）。2 本支柱とベースの看板。線幅は Phosphor Regular と同じ 16 で、
/// 看板の面と脚の間を `evenodd` で抜く。
const SVG_BILLBOARD_BYTES: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256"><path fill="#000000" fill-rule="evenodd" d="M40,40H216a16,16,0,0,1,16,16V144a16,16,0,0,1-16,16H192V200H208a8,8,0,0,1,0,16H48a8,8,0,0,1,0-16H64V160H40a16,16,0,0,1-16-16V56A16,16,0,0,1,40,40ZM40,56H216V144H40ZM80,160H176V200H80Z"/></svg>"##;
/// 全体カンバン Grid のトグル（自作、256×256）。2×2 の枠。
const SVG_KANBAN_GRID_BYTES: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256"><path fill="#000000" fill-rule="evenodd" d="M56,40H104a16,16,0,0,1,16,16V104a16,16,0,0,1-16,16H56a16,16,0,0,1-16-16V56A16,16,0,0,1,56,40ZM56,56H104V104H56ZM152,40H200a16,16,0,0,1,16,16V104a16,16,0,0,1-16,16H152a16,16,0,0,1-16-16V56A16,16,0,0,1,152,40ZM152,56H200V104H152ZM56,136H104a16,16,0,0,1,16,16V200a16,16,0,0,1-16,16H56a16,16,0,0,1-16-16V152A16,16,0,0,1,56,136ZM56,152H104V200H56ZM152,136H200a16,16,0,0,1,16,16V200a16,16,0,0,1-16,16H152a16,16,0,0,1-16-16V152A16,16,0,0,1,152,136ZM152,152H200V200H152Z"/></svg>"##;
/// Phosphor `terminal-window`（Pane Header の Open in Terminal）
const SVG_TERMINAL_WINDOW_BYTES: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256"><path fill="#000000" d="M128 128a8 8 0 0 1-3 6.25l-40 32a8 8 0 1 1-10-12.5L107.19 128L75 102.25a8 8 0 1 1 10-12.5l40 32a8 8 0 0 1 3 6.25m48 24h-40a8 8 0 0 0 0 16h40a8 8 0 0 0 0-16m56-96v144a16 16 0 0 1-16 16H40a16 16 0 0 1-16-16V56a16 16 0 0 1 16-16h176a16 16 0 0 1 16 16m-16 144V56H40v144z"/></svg>"##;
static SVG_BILLBOARD: LazyLock<Arc<[u8]>> = LazyLock::new(|| Arc::from(SVG_BILLBOARD_BYTES));
static SVG_KANBAN_GRID: LazyLock<Arc<[u8]>> = LazyLock::new(|| Arc::from(SVG_KANBAN_GRID_BYTES));
static SVG_TERMINAL_WINDOW: LazyLock<Arc<[u8]>> =
    LazyLock::new(|| Arc::from(SVG_TERMINAL_WINDOW_BYTES));

/// Board アイコン（Twin-Leg Billboard、テーマ色で tint するアルファマスク）。
#[must_use]
pub(crate) fn board_icon_svg() -> Arc<[u8]> {
    Arc::clone(&SVG_BILLBOARD)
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
pub fn is_browser_content_type(ct: &str) -> bool {
    matches!(ct.trim().to_ascii_lowercase().as_str(), "browser" | "url")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserItemSpec {
    pub url: String,
    pub title: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserSchemeTag {
    Local,
    Https,
    Http,
}

impl BrowserSchemeTag {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Local => "LOCAL",
            Self::Https => "HTTPS",
            Self::Http => "HTTP",
        }
    }
}

const MAX_BROWSER_URL_BYTES: usize = 4096;

/// `localhost` / `127.0.0.1` / `[::1]` が直後に区切り文字か終端で続くかを判定する（`localhost.evil.com` を除外）。
fn starts_with_loopback_host(s: &str) -> bool {
    for prefix in ["localhost", "127.0.0.1", "[::1]"] {
        if s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
            let next = s.as_bytes().get(prefix.len()).copied();
            if matches!(
                next,
                None | Some(b':') | Some(b'/') | Some(b'?') | Some(b'#')
            ) {
                return true;
            }
        }
    }
    false
}

/// Browser アイテムの URL を正規化・検証する（calculation）。
/// - 前後空白を除去し、空・制御文字（NUL / 改行等）・4096 bytes 超は拒否。
/// - スキーム省略時: `localhost` / `127.0.0.1` / `[::1]` なら `http://` を補完、
///   それ以外で空白を含まずホスト部に `.` を含み `:` を含まない場合（例 `docs.rs/gpui`）は `https://` を補完。
/// - `http://` / `https://` かつ非空ホストのみ許可（`file:`, `javascript:`, `data:`, `blob:`, `about:`, `mailto:` 等は拒否）。
pub fn normalize_browser_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("URL を入力してください".to_string());
    }
    if trimmed.len() > MAX_BROWSER_URL_BYTES {
        return Err("URL が長すぎます（4096 バイト以内）".to_string());
    }
    if trimmed.chars().any(char::is_control) {
        return Err("URL に制御文字は含められません".to_string());
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_string()
    } else if starts_with_loopback_host(trimmed) {
        format!("http://{trimmed}")
    } else {
        let authority_end = trimmed.find(['/', '?', '#']).unwrap_or(trimmed.len());
        let authority = &trimmed[..authority_end];
        let valid_bare_host = !trimmed.chars().any(char::is_whitespace)
            && authority.contains('.')
            && !authority.contains(':')
            && authority.starts_with(|c: char| c.is_ascii_alphanumeric())
            && !authority.split('.').any(str::is_empty);
        if valid_bare_host {
            format!("https://{trimmed}")
        } else {
            trimmed.to_string()
        }
    };
    let parsed = reqwest::Url::parse(&candidate)
        .map_err(|_| "有効な http:// または https:// URL を入力してください".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "許可されていないスキームです（{}:// は開けません）",
            parsed.scheme()
        ));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err("ホスト名が空の URL は開けません".to_string());
    }
    Ok(parsed.to_string())
}

/// `browser` / `url` アイテムの `content` を解釈する（素の URL 文字列または JSON `{"url":..., "title":...}`）。
pub fn parse_browser_item_spec(content: &str) -> Result<BrowserItemSpec, String> {
    let trimmed = content.trim();
    if trimmed.starts_with('{') {
        let val: Value = serde_json::from_str(trimmed)
            .map_err(|e| format!("Browser アイテムの JSON を解析できません: {e}"))?;
        let obj = val.as_object().ok_or_else(|| {
            "Browser アイテムの JSON はオブジェクトである必要があります".to_string()
        })?;
        let raw_url = obj
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| "Browser アイテムの JSON に文字列の 'url' がありません".to_string())?;
        let title = obj
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let url = normalize_browser_url(raw_url)?;
        return Ok(BrowserItemSpec { url, title });
    }
    Ok(BrowserItemSpec {
        url: normalize_browser_url(trimmed)?,
        title: None,
    })
}

/// URL バー先頭のスキームピルを分類する（`LOCAL` / `HTTPS` / `HTTP`）。
#[must_use]
pub fn browser_scheme_tag(url: &str) -> BrowserSchemeTag {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return BrowserSchemeTag::Http;
    };
    let host = parsed
        .host_str()
        .unwrap_or("")
        .trim_start_matches('[')
        .trim_end_matches(']');
    if host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
    {
        return BrowserSchemeTag::Local;
    }
    if parsed.scheme() == "https" {
        BrowserSchemeTag::Https
    } else {
        BrowserSchemeTag::Http
    }
}

/// サムネサブラベル・チップ向けのコンパクトな `host[:port][/path]` 表示。
#[must_use]
pub fn format_browser_host_label(url: &str) -> String {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return truncate_label(url.trim(), 32);
    };
    let Some(host) = parsed.host_str().filter(|h| !h.is_empty()) else {
        return truncate_label(url.trim(), 32);
    };
    let mut out = match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    };
    let path = parsed.path();
    if !path.is_empty() && path != "/" {
        out.push_str(path);
    }
    truncate_label(&out, 36)
}

/// Browser 専用 WebView のナビゲーション判定。
/// `http://` / `https://`（非空ホスト）および `about:blank` のみ内部遷移を許可し、
/// `mailto:` は外部ブラウザ、それ以外（`file:`, `javascript:`, `data:`, `blob:`, カスタムスキーム等）は拒否。
#[must_use]
pub fn classify_browser_navigation_url(url: &str) -> NavigationDecision {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_BROWSER_URL_BYTES
        || trimmed.chars().any(char::is_control)
    {
        return NavigationDecision::Deny;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower == "about:blank" || lower.starts_with("about:blank#") {
        return NavigationDecision::AllowInWebView;
    }
    let Ok(parsed) = reqwest::Url::parse(trimmed) else {
        return NavigationDecision::Deny;
    };
    match parsed.scheme() {
        "http" | "https" if parsed.host_str().is_some_and(|h| !h.is_empty()) => {
            NavigationDecision::AllowInWebView
        }
        "mailto" => NavigationDecision::OpenExternalBrowser,
        _ => NavigationDecision::Deny,
    }
}

/// `target="_blank"` / `window.open` で外部ブラウザへ逃がしてよい URL か判定する。
#[must_use]
pub fn should_open_browser_popup_externally(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_BROWSER_URL_BYTES
        || trimmed.chars().any(char::is_control)
    {
        return false;
    }
    reqwest::Url::parse(trimmed).is_ok_and(|parsed| match parsed.scheme() {
        "http" | "https" => parsed.host_str().is_some_and(|h| !h.is_empty()),
        "mailto" => true,
        _ => false,
    })
}

const BROWSER_EXTERNAL_OPEN_COOLDOWN: std::time::Duration = std::time::Duration::from_millis(1500);
const URL_BAR_EDIT_GRACE: std::time::Duration = std::time::Duration::from_millis(800);

/// `BoardWebViewHost` のロード世代とアイテム ID がイベントと一致するか検証する（遅延/キャンセル誤帰属の防止）。
#[must_use]
pub(crate) fn accept_browser_nav_event(
    current_epoch: u64,
    loaded_item_id: Option<&str>,
    event_epoch: u64,
    event_item_id: &str,
) -> bool {
    event_epoch == current_epoch && loaded_item_id == Some(event_item_id)
}

/// 2 つの URL が同一オリジン（scheme + host + port）か判定する。
#[must_use]
pub(crate) fn same_browser_origin(a: &str, b: &str) -> bool {
    let (Ok(ua), Ok(ub)) = (reqwest::Url::parse(a), reqwest::Url::parse(b)) else {
        return false;
    };
    ua.origin().is_tuple() && ua.origin() == ub.origin()
}

/// 外部ブラウザ起動（`mailto:` / `target="_blank"`）の連打・JS ループスパムをクールダウンで抑止する。
#[must_use]
fn allow_external_open_with_cooldown(
    last_at: &mut Option<std::time::Instant>,
    now: std::time::Instant,
    cooldown: std::time::Duration,
) -> bool {
    if let Some(prev) = *last_at
        && now.saturating_duration_since(prev) < cooldown
    {
        return false;
    }
    *last_at = Some(now);
    true
}

/// URL バーがフォーカス残留・IME 固着状態でも、直近のキー編集猶予を過ぎていれば子 WebView の遷移 URL へ強制追従する。
#[must_use]
pub(crate) fn should_force_sync_url_bar_from_webview(
    last_edit_elapsed: Option<std::time::Duration>,
) -> bool {
    last_edit_elapsed.is_none_or(|d| d >= URL_BAR_EDIT_GRACE)
}

/// `+ Browser` / Local URL チップで追加した直後に、当該 Lane 先頭の新規アイテム到着へ切り替えるか判定する。
#[must_use]
pub(crate) fn should_follow_new_browser_item(
    pending: Option<&(String, Option<String>)>,
    lane_addr: &str,
    current_first_id: Option<&str>,
) -> bool {
    let Some((target_lane, prev_first_id)) = pending else {
        return false;
    };
    if target_lane != lane_addr {
        return false;
    }
    match current_first_id {
        Some(cur) => prev_first_id.as_deref() != Some(cur),
        None => false,
    }
}

/// `item.content` の変化検知用ハッシュ。
#[must_use]
pub fn browser_content_signature(content: &str) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    content.hash(&mut hasher);
    hasher.finish()
}

/// Browser アイテムの署名と表示 URL を 3 分岐で解決する（calculation）。
/// 1. 中間フレーム (`prev_sig == Some(sig)`): `source_sig` / `pending` を維持し `last_url`（送信済みの新 URL や 302 先）を返す。
/// 2. 自己 `board_update` エコー到着 (`pending_self_sig == Some(sig)`): `source_sig` を進め `pending` を消し、`last_url` を維持する。
/// 3. 外部 `board_update` / 初回観測: `pending` を消し、`source_sig = sig` / `last_url = spec_url` に切り替える。
#[must_use]
pub(crate) fn apply_browser_source_update(
    source_sig_by_item: &mut std::collections::HashMap<String, u64>,
    pending_self_update_sig_by_item: &mut std::collections::HashMap<String, u64>,
    last_url_by_item: &mut std::collections::HashMap<String, String>,
    item_id: &str,
    spec_url: &str,
    sig: u64,
) -> String {
    let prev_sig = source_sig_by_item.get(item_id).copied();
    let pending_self_sig = pending_self_update_sig_by_item.get(item_id).copied();
    if prev_sig == Some(sig) {
        return last_url_by_item
            .get(item_id)
            .filter(|u| !u.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| spec_url.to_string());
    }
    if pending_self_sig == Some(sig) {
        pending_self_update_sig_by_item.remove(item_id);
        source_sig_by_item.insert(item_id.to_string(), sig);
        return last_url_by_item
            .get(item_id)
            .filter(|u| !u.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| spec_url.to_string());
    }
    pending_self_update_sig_by_item.remove(item_id);
    source_sig_by_item.insert(item_id.to_string(), sig);
    last_url_by_item.insert(item_id.to_string(), spec_url.to_string());
    spec_url.to_string()
}

/// `item.content` が外部 `board_update` で書き換わっていなければ直近の表示 URL（ページ内遷移先）を優先し、
/// 書き換わっていれば新しい `spec_url` を優先する。
#[must_use]
pub fn resolve_browser_display_url(
    spec_url: &str,
    source_sig: u64,
    prev_source_sig: Option<u64>,
    last_url: Option<&str>,
) -> String {
    if prev_source_sig == Some(source_sig)
        && let Some(last) = last_url.filter(|u| !u.trim().is_empty())
    {
        return last.to_string();
    }
    spec_url.to_string()
}

/// URL バー確定時に `board_update` へ送る新しい `content` を組み立てる（JSON 形式なら `title` 等を保持）。
#[must_use]
pub fn browser_updated_content(existing_content: &str, new_url: &str) -> String {
    let trimmed = existing_content.trim();
    if trimmed.starts_with('{')
        && let Ok(mut val) = serde_json::from_str::<Value>(trimmed)
        && let Some(obj) = val.as_object_mut()
    {
        obj.insert("url".to_string(), Value::String(new_url.to_string()));
        if let Ok(serialized) = serde_json::to_string(&val) {
            return serialized;
        }
    }
    new_url.to_string()
}

/// daemon `show` に渡す browser（`Content::Url`）の RepoMessage。
#[must_use]
pub fn browser_show_body(url: &str, title: Option<String>, lane: Option<String>) -> Value {
    let mut body = serde_json::json!({
        "type": "show",
        "pane_id": "main",
        "content": { "url": url },
        "append": false,
    });
    if let Some(title) = title.filter(|t| !t.trim().is_empty()) {
        body["title"] = Value::String(title);
    }
    if let Some(lane) = lane {
        body["lane"] = Value::String(lane);
    }
    body
}

#[must_use]
pub fn classify_render_mode(item: &BoardItem) -> BoardRenderMode {
    match item.content_type.trim().to_ascii_lowercase().as_str() {
        "html" => BoardRenderMode::ChildWebView(BoardWebViewKind::Html),
        "svg" => BoardRenderMode::ChildWebView(BoardWebViewKind::Svg),
        "mermaid" => BoardRenderMode::ChildWebView(BoardWebViewKind::Mermaid),
        "drawio" => BoardRenderMode::ChildWebView(BoardWebViewKind::Drawio),
        "browser" | "url" => BoardRenderMode::ChildWebView(BoardWebViewKind::Browser),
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

/// 子 WebView を見せてよいか。native の view は GPUI の要素より手前に描かれるので、浮き要素
/// （`overlay_open`）や全体カンバン Grid（`grid_open`）を出している間は隠す。
#[must_use]
pub fn should_show_child_webview(
    board_open: bool,
    active_section: NavSection,
    has_active_lane: bool,
    overlay_open: bool,
    grid_open: bool,
    render_mode: Option<BoardRenderMode>,
) -> bool {
    board_open
        && active_section == NavSection::Lanes
        && has_active_lane
        && !overlay_open
        && !grid_open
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
        "browser" | "url" => "Browser",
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

/// ヘッダに出す Creo の状態（data）。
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

/// daemon の経路情報（`repo dispatch 失敗 (key=…): `）を剥がした理由。
#[must_use]
pub(crate) fn dispatch_reason(error: &str) -> &str {
    error
        .find("repo dispatch 失敗 (key=")
        .and_then(|at| error[at..].split_once("): "))
        .map_or(error, |(_, reason)| reason)
}

/// Board 操作の失敗を通知の 1 行に（calculation）。Creo 操作は何をしようとしたかを言い、
/// daemon の経路情報は剥がして理由だけを見せる。
#[must_use]
pub fn board_failure_notice(method: &str, error: &str) -> String {
    let reason = dispatch_reason(error);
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
// カンバンカード: 構造シルエット分類と配色（純関数。タイトル・サマリは `board_kanban`）
// ---------------------------------------------------------------------------

/// サムネ左のミニ図版が表す構造シルエット。本文を縮小描画せず、形だけを伝える。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoardThumbnailKind {
    Diff,
    Table,
    Diagram,
    Image,
    Browser,
    UiLayout,
    Code,
    Log,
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
pub(super) fn contains_diff_hunk(src: &str) -> bool {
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
/// （Diff → Table → Image → Browser → Diagram → UiLayout → Log → Code → Document）。
#[must_use]
pub fn classify_board_thumbnail(item: &BoardItem) -> BoardThumbnailKind {
    let ct = item.content_type.trim().to_ascii_lowercase();
    // html / svg / mermaid / drawio / image / browser / url は型そのものが形を決めるので、本文の行頭パターンでは Diff にしない。
    let markup = matches!(
        ct.as_str(),
        "html" | "svg" | "mermaid" | "drawio" | "image" | "browser" | "url"
    );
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
    if matches!(ct.as_str(), "browser" | "url") {
        return BoardThumbnailKind::Browser;
    }
    if matches!(ct.as_str(), "mermaid" | "svg" | "drawio") || has_mermaid_fence {
        return BoardThumbnailKind::Diagram;
    }
    if ct == "html" {
        return BoardThumbnailKind::UiLayout;
    }
    if ct == "log" {
        return BoardThumbnailKind::Log;
    }
    if matches!(ct.as_str(), "json" | "code") {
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

/// カードの眉に出す種別（入れ物 · 構造）。Markdown は構造を、その他は型名を示す。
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
            | BoardThumbnailKind::Log
            | BoardThumbnailKind::Image
            | BoardThumbnailKind::Browser
            | BoardThumbnailKind::Document => "Markdown",
        }
        .to_string();
    }
    if is_browser_content_type(&ct) {
        if let Ok(spec) = parse_browser_item_spec(&item.content) {
            return format_browser_host_label(&spec.url);
        }
        return "Browser".to_string();
    }
    // 型名は content_type_badge と揃え、そちらが Text に丸める diff / patch / log だけ名乗り直す。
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
const THUMB_IDLE_OPACITY: f32 = 0.8;
/// 非選択カードを hover した時の減光率（押せる手触りを出す）。
const THUMB_HOVER_OPACITY: f32 = 0.94;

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

/// 種別のアクセント色（カード左端の帯・ミニ図版の要所）。`brand_primary` は未読と操作の色なので使わない。
/// Diff は図版自体が増減の色を持ち、文章・コード・ログは中立色にして、図と表と画面を先に目に入れる。
#[must_use]
pub fn board_thumbnail_accent(kind: BoardThumbnailKind, theme: &CreoTheme) -> Rgb {
    match kind {
        BoardThumbnailKind::UiLayout => theme.semantic_info,
        BoardThumbnailKind::Diagram => theme.brand_secondary,
        BoardThumbnailKind::Table => theme.semantic_success,
        BoardThumbnailKind::Image => theme.semantic_warning,
        BoardThumbnailKind::Browser => theme.brand_tertiary,
        BoardThumbnailKind::Diff
        | BoardThumbnailKind::Code
        | BoardThumbnailKind::Log
        | BoardThumbnailKind::Document => theme.text_tertiary,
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
        BoardWebViewKind::Browser => match parse_browser_item_spec(&item.content) {
            Ok(spec) => {
                let escaped = escape_html(&spec.url);
                format!(
                    r#"<!DOCTYPE html><html><head><meta charset="utf-8">{csp}<style>{vars}{BOARD_BASE_STYLE}</style></head><body><div class="vp-drawio-notice"><h3>Browser</h3><p><a href="{escaped}">{escaped}</a></p></div></body></html>"#
                )
            }
            Err(reason) => format!(
                r#"<!DOCTYPE html><html><head><meta charset="utf-8">{csp}<style>{vars}{BOARD_BASE_STYLE}</style></head><body><div class="vp-drawio-notice"><h3>Browser</h3><p>{}</p></div></body></html>"#,
                escape_html(&reason)
            ),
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
    browser_webview: Option<wry::WebView>,
    browser_visible: bool,
    browser_last_bounds: Option<LogicalRect>,
    browser_loaded_item_id: Option<String>,
    browser_loaded_url: Option<String>,
    browser_init_error: Option<String>,
    browser_nav_epoch: Arc<std::sync::atomic::AtomicU64>,
    browser_current_url: Arc<std::sync::Mutex<Option<(String, u64, String)>>>,
    browser_external_open_last_at: Arc<std::sync::Mutex<Option<std::time::Instant>>>,
    event_proxy: Option<crate::event_proxy::EventLoopProxy<crate::events::AppEvent>>,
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
            browser_webview: None,
            browser_visible: false,
            browser_last_bounds: None,
            browser_loaded_item_id: None,
            browser_loaded_url: None,
            browser_init_error: None,
            browser_nav_epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            browser_current_url: Arc::new(std::sync::Mutex::new(None)),
            browser_external_open_last_at: Arc::new(std::sync::Mutex::new(None)),
            event_proxy: None,
            rt_handle,
        }
    }

    pub(crate) fn set_event_proxy(
        &mut self,
        proxy: crate::event_proxy::EventLoopProxy<crate::events::AppEvent>,
    ) {
        self.event_proxy = Some(proxy);
    }

    pub(crate) fn browser_epoch(&self) -> u64 {
        self.browser_nav_epoch
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(crate) fn browser_loaded_item_id(&self) -> Option<&str> {
        self.browser_loaded_item_id.as_deref()
    }

    /// 子 WebView（静的・Browser とも）が握った NSWindow.firstResponder / HWND フォーカスを親 GPUIView へ返す。
    /// GPUIView は acceptsFirstResponder を持たないため、返さないとキー入力・IME が止まる。
    pub(crate) fn focus_parent(&self) {
        if let Some(wv) = self.webview.as_ref()
            && let Err(err) = wv.focus_parent()
        {
            tracing::warn!(%err, "board child webview focus_parent failed");
        }
        if let Some(wv) = self.browser_webview.as_ref()
            && let Err(err) = wv.focus_parent()
        {
            tracing::warn!(%err, "board browser webview focus_parent failed");
        }
    }

    fn hide_static(&mut self) {
        if self.visible
            && let Some(wv) = self.webview.as_ref()
        {
            if let Err(err) = wv.focus_parent() {
                tracing::warn!(%err, "board child webview focus_parent failed");
            }
            if let Err(err) = wv.set_visible(false) {
                tracing::warn!(%err, "board child webview set_visible(false) failed");
            }
        }
        self.visible = false;
    }

    pub(crate) fn hide_browser(&mut self) {
        if self.browser_visible
            && let Some(wv) = self.browser_webview.as_ref()
        {
            if let Err(err) = wv.focus_parent() {
                tracing::warn!(%err, "board browser webview focus_parent failed");
            }
            if let Err(err) = wv.set_visible(false) {
                tracing::warn!(%err, "board browser webview set_visible(false) failed");
            }
        }
        self.browser_visible = false;
    }

    /// Browser WebView を完全にアンロードして破棄する（音声・動画・WebSocket・JS タイマー停止＋履歴隔離）。
    pub(crate) fn teardown_browser(&mut self) {
        self.browser_nav_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(wv) = self.browser_webview.take() {
            let _ = wv.focus_parent();
            let _ = wv.set_visible(false);
            let _ = wv.load_url("about:blank");
            drop(wv);
        }
        self.browser_visible = false;
        self.browser_last_bounds = None;
        self.browser_loaded_item_id = None;
        self.browser_loaded_url = None;
        self.browser_init_error = None;
        if let Ok(mut guard) = self.browser_current_url.lock() {
            *guard = None;
        }
    }

    pub(crate) fn hide(&mut self) {
        // visible が既に false でも focus が残っている可能性があるので、webview があれば常に返す
        self.focus_parent();
        self.hide_static();
        self.hide_browser();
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

        self.teardown_browser();
    }

    pub(crate) fn clear_init_error(&mut self) {
        self.init_error = None;
        self.browser_init_error = None;
    }

    pub(crate) fn browser_go_back(&self) {
        if let Some(wv) = self.browser_webview.as_ref()
            && let Err(err) = wv.go_back()
        {
            tracing::warn!(%err, "board browser webview go_back failed");
        }
    }

    pub(crate) fn browser_go_forward(&self) {
        if let Some(wv) = self.browser_webview.as_ref()
            && let Err(err) = wv.go_forward()
        {
            tracing::warn!(%err, "board browser webview go_forward failed");
        }
    }

    pub(crate) fn browser_reload(&self) {
        if let Some(wv) = self.browser_webview.as_ref()
            && let Err(err) = wv.reload()
        {
            tracing::warn!(%err, "board browser webview reload failed");
        }
    }

    /// URL バー確定時の強制遷移。別オリジンまたは別アイテムなら WebView を破棄して作り直し、
    /// `ECONNREFUSED` 時に直前の別サイトが居座ることと履歴の混線を防ぐ。
    pub(crate) fn browser_reset_and_load(&mut self, item_id: &str, url: &str) {
        let same_item = self.browser_loaded_item_id.as_deref() == Some(item_id);
        let same_origin = self
            .browser_loaded_url
            .as_deref()
            .is_some_and(|prev| same_browser_origin(prev, url));
        if !same_item || !same_origin {
            self.teardown_browser();
            return;
        }
        if let Ok(mut guard) = self.browser_current_url.lock() {
            *guard = None;
        }
        if let Some(wv) = self.browser_webview.as_ref() {
            if let Err(err) = wv.load_url(url) {
                tracing::warn!(url = %url, %err, "board browser webview load_url failed");
            } else {
                self.browser_loaded_item_id = Some(item_id.to_string());
                self.browser_loaded_url = Some(url.to_string());
            }
        }
    }

    pub(crate) fn sync(
        &mut self,
        window: &Window,
        rect: LogicalRect,
        content_key: &str,
        html: &str,
    ) {
        self.teardown_browser();
        if !rect.is_valid() {
            self.hide_static();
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

    pub(crate) fn sync_browser(
        &mut self,
        window: &Window,
        rect: LogicalRect,
        item_id: &str,
        url: &str,
    ) {
        self.hide_static();
        if !rect.is_valid() {
            self.hide_browser();
            return;
        }
        // アイテム切替または別オリジンへの外部/強制遷移時は既存 Browser WebView を破棄して新世代で作り直す。
        // 1) 未起動ポート（ECONNREFUSED）時に前サイトが画面に残らない
        // 2) 別アイテム・別オリジンの履歴が「戻る」で混線しない
        // 3) 各 WebView が不変 (bound_item_id, bound_epoch) を握るため遅延イベントを誤帰属しない
        let item_changed = self.browser_webview.is_some()
            && self.browser_loaded_item_id.as_deref() != Some(item_id);
        let cur_epoch = self.browser_epoch();
        let already_navigated_here = self
            .browser_current_url
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .is_some_and(|(cur_id, ev_epoch, cur_url)| {
                ev_epoch == cur_epoch && cur_id == item_id && cur_url == url
            });
        let cross_origin_replace = self.browser_webview.is_some()
            && !already_navigated_here
            && self
                .browser_loaded_url
                .as_deref()
                .is_some_and(|prev| !same_browser_origin(prev, url));
        if item_changed || cross_origin_replace {
            self.teardown_browser();
        }
        if self.browser_webview.is_none() {
            if self.browser_init_error.is_some() {
                return;
            }
            let bound_epoch = self
                .browser_nav_epoch
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .wrapping_add(1);
            let bound_item_id = item_id.to_string();
            let nav_rt = self.rt_handle.clone();
            let win_rt = self.rt_handle.clone();
            let nav_cooldown = Arc::clone(&self.browser_external_open_last_at);
            let win_cooldown = Arc::clone(&self.browser_external_open_last_at);
            let epoch_for_load = Arc::clone(&self.browser_nav_epoch);
            let current_url_for_load = Arc::clone(&self.browser_current_url);
            let notify_proxy = self.event_proxy.clone();
            let builder = wry::WebViewBuilder::new()
                .with_bounds(rect.to_wry_rect())
                .with_visible(true)
                .with_url(url)
                .with_navigation_handler(move |target_url| {
                    match classify_browser_navigation_url(&target_url) {
                        NavigationDecision::AllowInWebView => true,
                        NavigationDecision::OpenExternalBrowser => {
                            let allowed = nav_cooldown.lock().ok().is_some_and(|mut last| {
                                allow_external_open_with_cooldown(
                                    &mut last,
                                    std::time::Instant::now(),
                                    BROWSER_EXTERNAL_OPEN_COOLDOWN,
                                )
                            });
                            if allowed {
                                let target = target_url.clone();
                                nav_rt.spawn_blocking(move || {
                                    if let Err(err) = webbrowser::open(&target) {
                                        tracing::warn!(url = %target, %err, "failed to open browser mailto externally");
                                    }
                                });
                            } else {
                                tracing::debug!(url = %target_url, "throttled browser mailto external open");
                            }
                            false
                        }
                        NavigationDecision::Deny => {
                            tracing::debug!(url = %target_url, "blocked board browser webview navigation");
                            false
                        }
                    }
                })
                .with_new_window_req_handler(move |target_url, _features| {
                    if should_open_browser_popup_externally(&target_url) {
                        let allowed = win_cooldown.lock().ok().is_some_and(|mut last| {
                            allow_external_open_with_cooldown(
                                &mut last,
                                std::time::Instant::now(),
                                BROWSER_EXTERNAL_OPEN_COOLDOWN,
                            )
                        });
                        if allowed {
                            let target = target_url.clone();
                            win_rt.spawn_blocking(move || {
                                if let Err(err) = webbrowser::open(&target) {
                                    tracing::warn!(url = %target, %err, "failed to open browser popup link externally");
                                }
                            });
                        } else {
                            tracing::debug!(url = %target_url, "throttled browser popup external open");
                        }
                    }
                    wry::NewWindowResponse::Deny
                })
                .with_on_page_load_handler(move |_event, loaded_url| {
                    if epoch_for_load.load(std::sync::atomic::Ordering::SeqCst) != bound_epoch {
                        return;
                    }
                    if classify_browser_navigation_url(&loaded_url)
                        != NavigationDecision::AllowInWebView
                    {
                        return;
                    }
                    let Ok(normalized) = normalize_browser_url(&loaded_url) else {
                        return;
                    };
                    if let Ok(mut guard) = current_url_for_load.lock() {
                        *guard = Some((bound_item_id.clone(), bound_epoch, normalized.clone()));
                    }
                    if let Some(ref proxy) = notify_proxy {
                        let _ = proxy.send_event(crate::events::AppEvent::BoardBrowserNavigated {
                            item_id: bound_item_id.clone(),
                            epoch: bound_epoch,
                            url: normalized,
                        });
                    }
                });

            match builder.build_as_child(window) {
                Ok(wv) => {
                    tracing::info!(
                        ?rect,
                        item_id,
                        bound_epoch,
                        "mounted lazy board browser webview"
                    );
                    self.browser_webview = Some(wv);
                    self.browser_visible = true;
                    self.browser_last_bounds = Some(rect);
                    self.browser_loaded_item_id = Some(item_id.to_string());
                    self.browser_loaded_url = Some(url.to_string());
                    self.browser_init_error = None;
                }
                Err(err) => {
                    tracing::warn!(%err, "failed to mount board browser webview");
                    self.browser_init_error = Some(err.to_string());
                }
            }
            return;
        }

        if let Some(wv) = self.browser_webview.as_ref() {
            let cur_epoch = self.browser_epoch();
            let url_changed = self.browser_loaded_url.as_deref() != Some(url);
            let already_navigated_here = self
                .browser_current_url
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .is_some_and(|(cur_id, ev_epoch, cur_url)| {
                    ev_epoch == cur_epoch && cur_id == item_id && cur_url == url
                });
            if url_changed && already_navigated_here {
                // ページ内遷移で既にこの URL にいる場合は load_url を再送せず、SPA 状態・履歴を守る。
                self.browser_loaded_url = Some(url.to_string());
            } else if url_changed {
                if let Err(err) = wv.load_url(url) {
                    tracing::warn!(url = %url, %err, "board browser webview load_url failed");
                } else {
                    self.browser_loaded_url = Some(url.to_string());
                }
            }
            if self.browser_last_bounds != Some(rect) {
                if let Err(err) = wv.set_bounds(rect.to_wry_rect()) {
                    tracing::warn!(%err, "board browser webview set_bounds failed");
                } else {
                    self.browser_last_bounds = Some(rect);
                }
            }
            if !self.browser_visible {
                if let Err(err) = wv.set_visible(true) {
                    tracing::warn!(%err, "board browser webview set_visible(true) failed");
                } else {
                    self.browser_visible = true;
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
    /// カンバンの棚（横 1 列）の横スクロール位置。
    pub(crate) history_scroll: ScrollHandle,
    /// 最後に棚を寄せた先（lane + item id）。選択が変わった時だけ scroll_to_item する。
    pub(crate) history_scrolled_to: Option<String>,
    /// 全体カンバン Grid を開いているか（開いている間は棚と本文の代わりに Grid を出す）
    pub(crate) grid_open: bool,
    /// カードの表示内容（タイトル・サマリ）の保持
    pub(crate) kanban_cards: KanbanCardCache,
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
    /// Browser アイテムの追加バーと URL 同期状態
    pub(crate) browser: BoardBrowserState,
}

/// Board の Browser アイテム（`browser` / `url`）の UI 状態。
#[derive(Default)]
pub(crate) struct BoardBrowserState {
    pub(crate) add_open: bool,
    pub(crate) add_input: Option<Entity<CreoInput>>,
    pub(crate) url_input: Option<Entity<CreoInput>>,
    /// item id → 最後に確認した `item.content` の署名（外部 `board_update` で変わったら新 URL を優先）
    pub(crate) source_sig_by_item: std::collections::HashMap<String, u64>,
    /// item id → URL バーから送信済みで自己 `board_update` エコー待ちの署名（中間フレームの巻き戻し防止）
    pub(crate) pending_self_update_sig_by_item: std::collections::HashMap<String, u64>,
    /// item id → 直近に表示した正規化 URL（同じ Lane 内で別アイテムへ切り替えて戻った時に復元）
    pub(crate) last_url_by_item: std::collections::HashMap<String, String>,
    /// URL 入力欄に最後にプログラムから同期した `(item_id, url)`
    pub(crate) url_input_synced: Option<(String, String)>,
    /// ユーザーが URL 入力欄を最後に編集（文字変更 or IME 変換開始）した時刻
    pub(crate) last_url_input_edit_at: Option<std::time::Instant>,
    /// 子 WebView 側で実際に発生した最新遷移。編集猶予を過ぎていればフォーカス残留や IME 固着中でも追従同期する
    pub(crate) pending_webview_nav_sync: Option<(String, String)>,
    /// `+ Browser` / Local URL チップで追加した直後の追従先 `(lane_addr, 追加前の先頭 item_id)`
    pub(crate) follow_newest_for_lane: Option<(String, Option<String>)>,
}

impl BoardBrowserState {
    pub(crate) fn retain_items(&mut self, alive: &std::collections::HashSet<&str>) {
        self.source_sig_by_item
            .retain(|id, _| alive.contains(id.as_str()));
        self.pending_self_update_sig_by_item
            .retain(|id, _| alive.contains(id.as_str()));
        self.last_url_by_item
            .retain(|id, _| alive.contains(id.as_str()));
        if self
            .url_input_synced
            .as_ref()
            .is_some_and(|(id, _)| !alive.contains(id.as_str()))
        {
            self.url_input_synced = None;
        }
    }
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
            grid_open: false,
            kanban_cards: KanbanCardCache::default(),
            text_cache: SelectableTextCache::default(),
            webview_host: Rc::new(RefCell::new(BoardWebViewHost::new(rt_handle))),
            drawio: DrawioBoardState::default(),
            image_viewer: BoardImageState::default(),
            notice: None,
            creo_menu_item: None,
            creo_pending: std::collections::HashMap::new(),
            creo_copied_item: None,
            browser: BoardBrowserState::default(),
        }
    }

    pub(crate) fn set_event_proxy(
        &mut self,
        proxy: crate::event_proxy::EventLoopProxy<crate::events::AppEvent>,
    ) {
        self.webview_host.borrow_mut().set_event_proxy(proxy);
    }

    /// 棚 ⇔ Grid を切り替える。
    pub(crate) fn toggle_grid(&mut self) {
        self.grid_open = !self.grid_open;
        if self.grid_open {
            // Grid の上に WebView が残らないよう、この frame で先に隠す。
            self.hide_webview();
        }
    }

    /// カードを選ぶ。Grid を開いていれば畳んで、選んだ item を見せる。
    pub(crate) fn select_item(&mut self, lane_addr: &str, item_id: &str) {
        self.selected_item_by_lane
            .insert(lane_addr.to_string(), item_id.to_string());
        self.confirm_clear = false;
        self.grid_open = false;
    }

    pub(crate) fn focus_parent(&self) {
        self.webview_host.borrow().focus_parent();
    }

    pub(crate) fn hide_webview(&self) {
        self.webview_host.borrow_mut().hide();
    }

    pub(crate) fn teardown_browser(&self) {
        self.webview_host.borrow_mut().teardown_browser();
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

/// カンバンカードの外寸。棚は縦幅を節約し、Grid はサマリを 2 行見せる。
const CARD_W: f32 = 208.0;
const SHELF_CARD_H: f32 = 60.0;
const GRID_CARD_H: f32 = 76.0;
/// 眉・サマリ / タイトルの行高。既定の行高（文字の約 1.6 倍）だと 3 行が棚カードからはみ出す。
const CARD_SMALL_LINE_H: f32 = 14.0;
const CARD_TITLE_LINE_H: f32 = 18.0;
/// カードの上下の内側余白。
const CARD_PAD_Y: f32 = 5.0;
/// 左ミニ図版ステージの外寸。
const THUMB_STAGE_W: f32 = 42.0;
const THUMB_STAGE_H: f32 = 34.0;
/// 棚の高さ（カード + 上下の余白）。
const SHELF_HEIGHT: f32 = SHELF_CARD_H + 12.0;

/// カードの置き場所（data）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KanbanLayout {
    /// 普段の横 1 列
    Shelf,
    /// 全体一覧
    Grid,
}

/// ヘッダの Creo 操作（未保存 = `Creorize` ボタン / 保存済み = `mem_…` チップ + 共有メニュー）。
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
                    .hover(|s| s.bg(to_rgba(theme.surface_bg_emphasis)))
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
        .when(menu_open, |d| d.bg(to_rgba(theme.surface_bg_emphasis)))
        .cursor_pointer()
        .hover(|s| s.bg(to_rgba(theme.surface_bg_emphasis)))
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
    let accent = board_thumbnail_accent(kind, theme);
    let ink = with_alpha(accent, 190);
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
        BoardThumbnailKind::Browser => div()
            .w(logical_px(30.0))
            .h(logical_px(22.0))
            .rounded(logical_px(2.5))
            .border_1()
            .border_color(to_rgba(ink))
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(
                div()
                    .w_full()
                    .h(logical_px(6.0))
                    .px(logical_px(2.5))
                    .bg(to_rgba(faint))
                    .flex()
                    .items_center()
                    .gap(logical_px(1.5))
                    .child(
                        div()
                            .w(logical_px(2.5))
                            .h(logical_px(2.5))
                            .rounded_full()
                            .bg(to_rgba(ink)),
                    )
                    .child(thumb_bar(14.0, 1.5, ink)),
            )
            .child(
                div()
                    .flex_1()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        CreoIcon::new(CreoIconName::Globe)
                            .size(CreoIconSize::Xs)
                            .color(to_hsla(accent)),
                    ),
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
        BoardThumbnailKind::Log => {
            // 時刻の列 + 本文の列（コードの字下げと見分ける）
            let entry = |w: f32| {
                div()
                    .flex()
                    .gap(logical_px(3.0))
                    .child(thumb_bar(6.0, 2.5, ink))
                    .child(thumb_bar(w, 2.5, faint))
            };
            col()
                .child(entry(20.0))
                .child(entry(14.0))
                .child(entry(22.0))
                .child(entry(17.0))
        }
        BoardThumbnailKind::Document => col()
            .child(thumb_bar(22.0, 4.0, ink))
            .child(thumb_bar(30.0, 2.5, faint))
            .child(thumb_bar(26.0, 2.5, faint)),
    }
}

/// カンバンカード。左にアクセント帯と構造シルエット、右に 眉（種別 · 接頭辞）/ 固有タイトル / サマリ、
/// 右上にカード hover・選択中・削除ボタン自身のキーボードフォーカス時だけ浮き出る削除ボタン。
#[allow(clippy::too_many_arguments)]
fn render_kanban_card(
    item: &BoardItem,
    view: &KanbanCardView,
    idx: usize,
    is_selected: bool,
    layout: KanbanLayout,
    lane_addr: &str,
    lane_name: &str,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let style = board_thumbnail_card_style(theme, is_selected, false);
    let hover_style = board_thumbnail_card_style(theme, is_selected, true);
    let group = SharedString::from(format!("board-thumb-{idx}"));
    let accent = board_thumbnail_accent(view.kind, theme);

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
        .child(render_thumbnail_figure(view.kind, theme));

    let eyebrow = match view.prefix.as_deref() {
        Some(prefix) => format!("{} · {prefix}", view.type_label),
        None => view.type_label.clone(),
    };
    let summary = div()
        .w_full()
        .text_size(logical_px(10.0))
        .line_height(logical_px(CARD_SMALL_LINE_H))
        .text_color(to_rgba(theme.text_secondary))
        .child(SharedString::from(view.summary.clone()));
    let text = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .child(
            div()
                .w_full()
                // 右上の削除ボタンと重ならない余白
                .pr(logical_px(14.0))
                .truncate()
                .text_size(logical_px(10.0))
                .line_height(logical_px(CARD_SMALL_LINE_H))
                .text_color(to_rgba(theme.text_tertiary))
                .child(SharedString::from(eyebrow)),
        )
        .child(
            div()
                .w_full()
                .truncate()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .line_height(logical_px(CARD_TITLE_LINE_H))
                .font_weight(style.title_weight)
                .text_color(to_rgba(style.title_color))
                .child(SharedString::from(view.title.clone())),
        )
        .child(match layout {
            KanbanLayout::Shelf => summary.truncate(),
            KanbanLayout::Grid => summary.line_clamp(2),
        });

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
        .aria_label(SharedString::from(view.full_title.clone()))
        .focusable()
        .tab_stop(true)
        .relative()
        .flex_shrink_0()
        .w(logical_px(CARD_W))
        .h(logical_px(match layout {
            KanbanLayout::Shelf => SHELF_CARD_H,
            KanbanLayout::Grid => GRID_CARD_H,
        }))
        .py(logical_px(CARD_PAD_Y))
        .pl(logical_px(9.0))
        .pr(logical_px(6.0))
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
        .child(
            div()
                .absolute()
                .left(logical_px(2.0))
                .top(logical_px(8.0))
                .bottom(logical_px(8.0))
                .w(logical_px(3.0))
                .rounded(logical_px(1.5))
                .bg(to_rgba(accent)),
        )
        .child(stage)
        .child(text)
        .child(delete_btn)
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            shell.select_board_item(&sel_lane, &sel_lane_name, &sel_id, cx);
        }))
        .into_any_element()
}

/// 棚 ⇔ Grid のトグル。開いている間は選択ハイライト。
fn render_grid_toggle(
    grid_open: bool,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> impl IntoElement {
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let focus_ring = to_rgba(theme.focus_ring_color);
    div()
        .id("board-grid-btn")
        .role(Role::Button)
        .aria_label(if grid_open {
            "カンバンを横 1 列の棚に戻す"
        } else {
            "カンバンを全体一覧に展開する"
        })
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
        .when(grid_open, |d| d.bg(hover_bg))
        .hover(move |s| s.bg(hover_bg))
        .focus_visible(move |s| s.border_2().border_color(focus_ring))
        .child(
            CreoIcon::from_svg_bytes(Arc::clone(&SVG_KANBAN_GRID))
                .size(CreoIconSize::S)
                .color(to_hsla(if grid_open {
                    theme.text_primary
                } else {
                    theme.text_secondary
                })),
        )
        .on_click(cx.listener(|shell, _ev, _win, cx| {
            shell.board_ui.toggle_grid();
            cx.notify();
        }))
}

fn render_add_browser_drawer(
    shell: &mut VpShell,
    repo_path: &str,
    lane_addr: &str,
    lane_name: &str,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let add_input = shell.ensure_add_browser_input(cx);
    let lane_key = (repo_path.to_string(), lane_addr.to_string());
    let local_entries: Vec<(String, String, String, creo_ui_gpui::PresenceState)> = shell
        .lanes_panel
        .local_urls_by_lane
        .get(&lane_key)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| {
                    let normalized = normalize_browser_url(&entry.url).ok()?;
                    let probe = shell.lanes_panel.local_url_probes.get(&(
                        repo_path.to_string(),
                        lane_addr.to_string(),
                        entry.id.clone(),
                    ));
                    let dot = super::lanes_panel::probe_presence_state(probe);
                    Some((entry.id.clone(), entry.label.clone(), normalized, dot))
                })
                .collect()
        })
        .unwrap_or_default();

    let row = div()
        .w_full()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .child(div().flex_1().min_w_0().child(add_input))
        .child(
            CreoButton::new("board-add-browser-submit", "追加")
                .variant(CreoButtonVariant::Primary)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(|shell, _ev, win, cx| {
                    shell.submit_add_browser_input(win, cx);
                })),
        )
        .child(
            CreoButton::new("board-add-browser-close", "閉じる")
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(|shell, _ev, _win, cx| {
                    shell.close_add_browser_drawer(cx);
                })),
        );

    let mut drawer = div()
        .id("board-add-browser-drawer")
        .w_full()
        .flex_shrink_0()
        .px(logical_px(tokens::SPACING_S))
        .py(logical_px(tokens::SPACING_XS))
        .bg(to_rgba(theme.surface_bg_subtle))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
        .child(row);

    if !local_entries.is_empty() {
        let mut chips = div()
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(logical_px(tokens::SPACING_XS))
            .child(
                div()
                    .text_size(logical_px(10.0))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child("Local URLs:"),
            );
        for (idx, (id, label, url, dot_state)) in local_entries.into_iter().enumerate() {
            let chip_lane_addr = lane_addr.to_string();
            let chip_lane_name = lane_name.to_string();
            let chip_url = url.clone();
            let chip_title = Some(label.clone());
            let host_label = format_browser_host_label(&url);
            let display = if label.trim().is_empty() || label == id {
                host_label
            } else {
                format!("{label} · {host_label}")
            };
            chips = chips.child(
                div()
                    .id(SharedString::from(format!("board-local-url-chip-{idx}")))
                    .role(Role::Button)
                    .aria_label(SharedString::from(format!("{display} を Browser で開く")))
                    .flex()
                    .items_center()
                    .gap(logical_px(4.0))
                    .px(logical_px(6.0))
                    .py(logical_px(2.0))
                    .rounded(logical_px(tokens::RADIUS_XS))
                    .bg(to_rgba(theme.surface_surface))
                    .border_1()
                    .border_color(to_rgba(theme.surface_border_subtle))
                    .cursor_pointer()
                    .hover({
                        let border = to_rgba(theme.surface_border);
                        move |s| s.border_color(border)
                    })
                    .child(
                        PresenceDot::new(
                            SharedString::from(format!("board-local-url-dot-{idx}")),
                            dot_state,
                        )
                        .diameter(6.0),
                    )
                    .child(
                        div()
                            .max_w(logical_px(220.0))
                            .truncate()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .text_color(to_rgba(theme.text_primary))
                            .child(SharedString::from(display)),
                    )
                    .on_click(cx.listener(move |shell, _ev, win, cx| {
                        shell.pin_browser_url(
                            &chip_lane_addr,
                            &chip_lane_name,
                            &chip_url,
                            chip_title.clone(),
                            win,
                            cx,
                        );
                    })),
            );
        }
        drawer = drawer.child(chips);
    }

    drawer.into_any_element()
}

fn browser_nav_icon_btn(
    id: &'static str,
    aria_label: &'static str,
    icon: CreoIconName,
    enabled: bool,
    theme: &CreoTheme,
) -> gpui::Stateful<gpui::Div> {
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let icon_color = to_hsla(if enabled {
        theme.text_secondary
    } else {
        theme.text_tertiary
    });
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(aria_label)
        .flex_shrink_0()
        .w(logical_px(24.0))
        .h(logical_px(24.0))
        .rounded(logical_px(tokens::RADIUS_XS))
        .flex()
        .items_center()
        .justify_center()
        .when(enabled, |d| {
            d.cursor_pointer().hover(move |s| s.bg(hover_bg))
        })
        .when(!enabled, |d| d.opacity(0.45))
        .child(CreoIcon::new(icon).size(CreoIconSize::Xs).color(icon_color))
}

fn render_browser_bar(
    shell: &mut VpShell,
    item_id: &str,
    effective_url: Option<&str>,
    theme: &CreoTheme,
    window: &mut Window,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let mut url_input = shell.ensure_browser_url_input(cx);
    let target_text = effective_url.unwrap_or("");
    let is_focused = url_input.read(cx).focus_handle(cx).is_focused(window);
    let is_composing = url_input.read(cx).is_composing();
    let sync_key = (item_id.to_string(), target_text.to_string());

    let pending_force = shell
        .board_ui
        .browser
        .pending_webview_nav_sync
        .as_ref()
        .is_some_and(|(id, u)| id == item_id && u == target_text);
    let force_sync = pending_force
        && should_force_sync_url_bar_from_webview(
            shell
                .board_ui
                .browser
                .last_url_input_edit_at
                .map(|t| t.elapsed()),
        );
    if force_sync {
        shell.board_ui.browser.pending_webview_nav_sync = None;
        if is_composing {
            // 子 WebView 側へ直接クリックして遷移した後に IME 変換状態が固着している場合は
            // エンティティごと作り直して marked_range とフォーカスを確実に解除する。
            shell.board_ui.browser.url_input = None;
            url_input = shell.ensure_browser_url_input(cx);
        }
        shell.board_ui.browser.url_input_synced = Some(sync_key);
        shell.board_ui.browser.last_url_input_edit_at = None;
        url_input.update(cx, |inp, cx| {
            inp.set_text(target_text.to_string(), window, cx)
        });
        if is_focused {
            window.focus(&shell.focus_handle, cx);
        }
    } else if !is_focused
        && !is_composing
        && shell.board_ui.browser.url_input_synced.as_ref() != Some(&sync_key)
    {
        shell.board_ui.browser.url_input_synced = Some(sync_key);
        shell.board_ui.browser.last_url_input_edit_at = None;
        url_input.update(cx, |inp, cx| {
            inp.set_text(target_text.to_string(), window, cx)
        });
    }

    let has_valid_url = effective_url.is_some();
    let scheme_pill = effective_url.map(|url| {
        let tag = browser_scheme_tag(url);
        let variant = match tag {
            BrowserSchemeTag::Local => CreoPillVariant::Brand,
            BrowserSchemeTag::Https => CreoPillVariant::Success,
            BrowserSchemeTag::Http => CreoPillVariant::Warning,
        };
        CreoPill::new(tag.label())
            .variant(variant)
            .shape(CreoPillShape::Square)
            .size(CreoPillSize::S)
    });

    let back_btn = browser_nav_icon_btn(
        "board-browser-back",
        "戻る",
        CreoIconName::ArrowLeft,
        has_valid_url,
        theme,
    )
    .when(has_valid_url, |d| {
        d.on_click(cx.listener(|shell, _ev, _win, _cx| {
            shell.browser_go_back();
        }))
    });
    let forward_btn = browser_nav_icon_btn(
        "board-browser-forward",
        "進む",
        CreoIconName::ArrowRight,
        has_valid_url,
        theme,
    )
    .when(has_valid_url, |d| {
        d.on_click(cx.listener(|shell, _ev, _win, _cx| {
            shell.browser_go_forward();
        }))
    });
    let reload_btn = browser_nav_icon_btn(
        "board-browser-reload",
        "リロード",
        CreoIconName::Refresh,
        has_valid_url,
        theme,
    )
    .when(has_valid_url, |d| {
        d.on_click(cx.listener(|shell, _ev, _win, _cx| {
            shell.browser_reload();
        }))
    });
    let external_url = effective_url.map(str::to_string);
    let external_btn = browser_nav_icon_btn(
        "board-browser-open-external",
        "外部ブラウザで開く",
        CreoIconName::ExternalLink,
        has_valid_url,
        theme,
    )
    .when_some(external_url, |d, url| {
        d.on_click(cx.listener(move |shell, _ev, _win, _cx| {
            shell.open_external_url(url.clone());
        }))
    });

    let mut bar = div()
        .id("board-browser-bar")
        .w_full()
        .flex_shrink_0()
        .px(logical_px(tokens::SPACING_S))
        .py(logical_px(4.0))
        .bg(to_rgba(theme.surface_bg_subtle))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .child(back_btn)
        .child(forward_btn)
        .child(reload_btn);
    if let Some(pill) = scheme_pill {
        bar = bar.child(pill);
    }
    bar.child(div().flex_1().min_w_0().child(url_input))
        .child(external_btn)
        .into_any_element()
}

pub(crate) fn render_board_pane(
    shell: &mut VpShell,
    repo_path: &str,
    lane: &LaneInfo,
    window: &mut Window,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let lane_addr = lane.address.key();
    let lane_name = lane.address.name.clone();
    let snapshot = active_lane_board_snapshot(shell, repo_path, lane);
    if should_follow_new_browser_item(
        shell.board_ui.browser.follow_newest_for_lane.as_ref(),
        &lane_addr,
        snapshot.items.first().map(|it| it.id.as_str()),
    ) && let Some(newest) = snapshot.items.first()
    {
        shell.board_ui.browser.follow_newest_for_lane = None;
        shell
            .board_ui
            .selected_item_by_lane
            .insert(lane_addr.clone(), newest.id.clone());
        crate::app::dispatch_window_event(
            crate::events::AppEvent::BoardMutate {
                method: "board_set_cursor".to_string(),
                body: serde_json::json!({
                    "scope": "lane",
                    "lane": board_rpc_lane_arg(&lane_name),
                    "item_id": newest.id,
                }),
            },
            &mut shell.ui,
            &shell.runtime,
        );
    }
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
        shell.board_ui.browser.retain_items(&alive);
        shell.board_ui.kanban_cards.retain_items(&alive);
    }
    // browser: 選択中アイテムの URL を検証し、有効なら直近遷移 URL または item.content 由来の URL を決める。
    let browser_view: Option<Result<String, String>> = match selected.as_ref() {
        Some(item)
            if render_mode == Some(BoardRenderMode::ChildWebView(BoardWebViewKind::Browser)) =>
        {
            let sig = browser_content_signature(&item.content);
            match parse_browser_item_spec(&item.content) {
                Ok(spec) => {
                    let effective = apply_browser_source_update(
                        &mut shell.board_ui.browser.source_sig_by_item,
                        &mut shell.board_ui.browser.pending_self_update_sig_by_item,
                        &mut shell.board_ui.browser.last_url_by_item,
                        &item.id,
                        &spec.url,
                        sig,
                    );
                    Some(Ok(effective))
                }
                Err(reason) => {
                    shell
                        .board_ui
                        .browser
                        .pending_self_update_sig_by_item
                        .remove(&item.id);
                    shell
                        .board_ui
                        .browser
                        .source_sig_by_item
                        .insert(item.id.clone(), sig);
                    shell.board_ui.browser.last_url_by_item.remove(&item.id);
                    Some(Err(reason))
                }
            }
        }
        _ => None,
    };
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
    if snapshot.items.is_empty() {
        // 空の Grid を残さない（トグルも出ないので戻れなくなる）。
        shell.board_ui.grid_open = false;
    }
    let grid_open = shell.board_ui.grid_open;
    let can_show_webview = should_show_child_webview(
        shell.board_ui.open,
        shell.active_section,
        true,
        overlay_open,
        grid_open,
        render_mode,
    );
    let browser_invalid = matches!(browser_view.as_ref(), Some(Err(_)));
    let viewing_browser_item =
        render_mode == Some(BoardRenderMode::ChildWebView(BoardWebViewKind::Browser));
    if !shell.board_ui.open
        || shell.active_section != NavSection::Lanes
        || !viewing_browser_item
        || browser_invalid
    {
        // Board 閉鎖・他セクション・Browser 以外のアイテム・不正 URL へ離れたら完全破棄して裏実行を止める。
        shell.board_ui.teardown_browser();
    }
    if !can_show_webview || browser_invalid {
        // 一時ポップオーバー（overlay_open）表示中などは非表示＋フォーカス返還に留め、復帰時に状態を保つ。
        shell.board_ui.hide_webview();
    }

    let width_mode = shell.board_ui.width_mode;
    let item_count = snapshot.items.len();

    // 1. Header toolbar — item への操作は幅が足りなければ折り返す（最小幅 320px でも切れない）。
    let mut actions = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_end()
        .gap(logical_px(tokens::SPACING_XS));

    if let Some(ref item) = selected {
        let freshness = format_freshness(item);
        if !freshness.is_empty() {
            actions = actions.child(
                div()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child(SharedString::from(freshness)),
            );
        }
        if is_creorizable(item) {
            actions = actions.child(render_creo_control(shell, item, &lane_name, &theme, cx));
        }
    }

    {
        let add_repo_path = repo_path.to_string();
        let add_lane_addr = lane_addr.clone();
        let add_open = shell.board_ui.browser.add_open;
        actions = actions.child(
            CreoButton::new("board-add-browser-btn", "+ Browser")
                .variant(if add_open {
                    CreoButtonVariant::Secondary
                } else {
                    CreoButtonVariant::Ghost
                })
                .size(CreoButtonSize::S)
                .on_click(cx.listener(move |shell, _ev, win, cx| {
                    shell.toggle_add_browser_drawer(&add_repo_path, &add_lane_addr, win, cx);
                })),
        );
    }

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
        let is_browser = is_browser_content_type(&item.content_type);
        let copy_target = if is_image {
            item.source_path.clone()
        } else if is_browser {
            match browser_view.as_ref() {
                Some(Ok(url)) => Some(url.clone()),
                _ => Some(item.content.clone()),
            }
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

        if !is_browser {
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

    // 表示の切替と閉じるは、折り返しに巻き込まず右端に固定する。
    let view_controls = div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .when(item_count > 0, |d| {
            d.child(render_grid_toggle(grid_open, &theme, cx))
        })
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
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    CreoIcon::from_svg_bytes(board_icon_svg())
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
        .child(actions)
        .child(view_controls);

    // 2. カンバン — 普段は高さ固定・横 1 列スクロールの棚。Grid 展開中は棚の代わりに本文の場所へ全カードを並べる。
    let selected_idx = selected
        .as_ref()
        .and_then(|sel| snapshot.items.iter().position(|it| it.id == sel.id));
    let layout = if grid_open {
        KanbanLayout::Grid
    } else {
        KanbanLayout::Shelf
    };
    let mut cards = Vec::with_capacity(item_count);
    for (idx, item) in snapshot.items.iter().enumerate() {
        let view = shell.board_ui.kanban_cards.view(item);
        cards.push(render_kanban_card(
            item,
            &view,
            idx,
            selected_idx == Some(idx),
            layout,
            &lane_addr,
            &lane_name,
            &theme,
            cx,
        ));
    }
    if grid_open {
        let grid = div()
            .id("board-kanban-grid")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .child(
                div()
                    .w_full()
                    .p(logical_px(tokens::SPACING_S))
                    .flex()
                    .flex_wrap()
                    .gap(logical_px(tokens::SPACING_S))
                    .children(cards),
            );
        return board_pane_frame(shell, header, repo_path, &lane_addr, &lane_name, &theme, cx)
            .child(grid)
            .into_any_element();
    }
    let shelf = (!cards.is_empty()).then(|| {
        // 選択（新着への cursor 追従を含む）が変わった時だけ、そのカードを見える位置へ寄せる。
        let key = selected
            .as_ref()
            .map(|sel| format!("{lane_addr}\u{1f}{}", sel.id));
        if key != shell.board_ui.history_scrolled_to {
            if let Some(idx) = selected_idx {
                shell.board_ui.history_scroll.scroll_to_item(idx);
            }
            shell.board_ui.history_scrolled_to = key;
        }
        // カードは棚の直下に並べる（ScrollHandle::scroll_to_item は直下の子を item として数える）。
        div()
            .id("board-kanban-shelf")
            .w_full()
            .h(logical_px(SHELF_HEIGHT))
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
            .track_scroll(&shell.board_ui.history_scroll)
            .children(cards)
    });

    // 3b. Browser のミニマルナビゲーションバー（選択中が browser / url の時だけ）
    let browser_bar = match (selected.as_ref(), browser_view.as_ref()) {
        (Some(item), Some(view)) => {
            let eff = view.as_ref().ok().map(String::as_str);
            Some(render_browser_bar(shell, &item.id, eff, &theme, window, cx))
        }
        _ => None,
    };

    // 3c. draw.io のページ切替（複数ページの時だけ）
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
            BoardRenderMode::ChildWebView(BoardWebViewKind::Browser) => {
                match browser_view.as_ref() {
                    Some(Err(reason)) => div()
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
                                    d.max_w(logical_px(420.0))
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
                                            CreoIcon::new(CreoIconName::Warning)
                                                .size(CreoIconSize::S)
                                                .color(to_hsla(theme.semantic_warning)),
                                        )
                                        .child(
                                            div()
                                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(to_rgba(theme.text_primary))
                                                .child("無効な Browser URL"),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                        .text_color(to_rgba(theme.text_secondary))
                                        .child(SharedString::from(reason.clone())),
                                )
                                .child(
                                    div()
                                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                        .text_color(to_rgba(theme.text_tertiary))
                                        .child("上部の URL バーに有効な http:// または https:// URL を入力して Enter で修正できます。"),
                                ),
                        )
                        .into_any_element(),
                    Some(Ok(effective_url)) => {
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
                            let init_err = shell
                                .board_ui
                                .webview_host
                                .borrow()
                                .browser_init_error
                                .clone();
                            let host = shell.board_ui.webview_host.clone();
                            let item_id = item.id.clone();
                            let url = effective_url.clone();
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
                                            host.borrow_mut().sync_browser(
                                                window, rect, &item_id, &url,
                                            );
                                        },
                                    )
                                    .size_full(),
                                );
                            if let Some(err) = init_err {
                                stage = stage.child(
                                    div().p(logical_px(tokens::SPACING_M)).child(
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
                    None => div().flex_1().min_h_0().w_full().into_any_element(),
                }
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

    let mut container =
        board_pane_frame(shell, header, repo_path, &lane_addr, &lane_name, &theme, cx);
    if let Some(shelf) = shelf {
        container = container.child(shelf);
    }
    if let Some(bar) = browser_bar {
        container = container.child(bar);
    }
    if let Some(bar) = page_bar {
        container = container.child(bar);
    }
    container.child(body).into_any_element()
}

/// 棚・Grid に共通の外枠（幅・ヘッダ・Browser 追加欄・通知）。中身は呼び出し側が足す。
fn board_pane_frame(
    shell: &mut VpShell,
    header: gpui::Div,
    repo_path: &str,
    lane_addr: &str,
    lane_name: &str,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> gpui::Div {
    let mut container = div()
        .h_full()
        .min_h_0()
        .min_w(logical_px(320.0))
        .bg(to_rgba(theme.surface_bg_base))
        .flex()
        .flex_col()
        .overflow_hidden();

    container = match shell.board_ui.width_mode {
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
    if shell.board_ui.browser.add_open {
        let drawer = render_add_browser_drawer(shell, repo_path, lane_addr, lane_name, theme, cx);
        container = container.child(drawer);
    }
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
    container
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
        // 「Board へ送る」もここを通る。送った item を Grid で覆わない。
        self.board_ui.grid_open = false;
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
        self.board_ui.teardown_browser();
        self.board_ui.hide_webview();
        // 開いたままのメニューを持ち越すと、次に開いた時に WebView が隠れ続ける。
        self.board_ui.creo_menu_item = None;
        self.board_ui.creo_copied_item = None;
        self.board_ui.browser.add_open = false;
        cx.notify();
    }

    pub(crate) fn ensure_add_browser_input(&mut self, cx: &mut Context<Self>) -> Entity<CreoInput> {
        if let Some(existing) = self.board_ui.browser.add_input.as_ref() {
            return existing.clone();
        }
        let shell_weak = cx.weak_entity();
        let entity = cx.new(|cx| {
            CreoInput::new("http://localhost:3000 または https://...", cx).on_submit(
                move |_text, window, cx| {
                    let shell_weak = shell_weak.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = shell_weak.update(cx, |shell, cx| {
                            shell.submit_add_browser_input(window, cx);
                        });
                    });
                },
            )
        });
        self.board_ui.browser.add_input = Some(entity.clone());
        entity
    }

    pub(crate) fn ensure_browser_url_input(&mut self, cx: &mut Context<Self>) -> Entity<CreoInput> {
        if let Some(existing) = self.board_ui.browser.url_input.as_ref() {
            return existing.clone();
        }
        let shell_weak = cx.weak_entity();
        let entity = cx.new(|cx| {
            CreoInput::new("http://localhost:3000 または https://...", cx).on_submit(
                move |_text, window, cx| {
                    let shell_weak = shell_weak.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = shell_weak.update(cx, |shell, cx| {
                            shell.submit_browser_url_bar(window, cx);
                        });
                    });
                },
            )
        });
        cx.observe(&entity, |shell, input, cx| {
            let inp = input.read(cx);
            let synced = shell
                .board_ui
                .browser
                .url_input_synced
                .as_ref()
                .map(|(_, text)| text.as_str());
            if inp.is_composing() || synced != Some(inp.text()) {
                shell.board_ui.browser.last_url_input_edit_at = Some(std::time::Instant::now());
            }
        })
        .detach();
        self.board_ui.browser.url_input = Some(entity.clone());
        entity
    }

    pub(crate) fn toggle_add_browser_drawer(
        &mut self,
        repo_path: &str,
        lane_addr: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.board_ui.browser.add_open {
            self.board_ui.browser.add_open = false;
            cx.notify();
            return;
        }
        self.board_ui.browser.add_open = true;
        self.board_ui.notice = None;
        let input = self.ensure_add_browser_input(cx);
        window.focus(&input.read(cx).focus_handle(cx), cx);
        super::lanes_panel::load_local_urls(self, repo_path.to_string(), lane_addr.to_string(), cx);
        cx.notify();
    }

    pub(crate) fn close_add_browser_drawer(&mut self, cx: &mut Context<Self>) {
        self.board_ui.browser.add_open = false;
        cx.notify();
    }

    pub(crate) fn submit_add_browser_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(input) = self.board_ui.browser.add_input.clone() else {
            return;
        };
        if input.read(cx).is_composing() {
            return;
        }
        let raw = input.read(cx).text().to_string();
        let Some((_, lane)) = super::workspace::find_active_lane_in(&self.ui.sidebar_state)
            .map(|(r, l)| (r.to_string(), l.clone()))
        else {
            self.board_ui.notice = Some("アクティブな lane が見つかりません".to_string());
            cx.notify();
            return;
        };
        self.pin_browser_url(
            &lane.address.key(),
            &lane.address.name,
            &raw,
            None,
            window,
            cx,
        );
    }

    pub(crate) fn pin_browser_url(
        &mut self,
        lane_addr: &str,
        lane_name: &str,
        raw_url: &str,
        title: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let normalized = match normalize_browser_url(raw_url) {
            Ok(url) => url,
            Err(reason) => {
                self.board_ui.notice = Some(reason);
                cx.notify();
                return;
            }
        };
        self.board_ui.notice = None;
        self.board_ui.grid_open = false;
        self.board_ui.browser.add_open = false;
        if let Some(input) = self.board_ui.browser.add_input.clone() {
            input.update(cx, |inp, cx| inp.set_text("", window, cx));
        }
        // 過去アイテム閲覧中でも daemon は scrollback 保護で cursor を動かさないため、
        // GUI から追加したときだけ新着先頭アイテム到着への追従を予約する。
        let prev_first_id = super::workspace::find_active_lane_in(&self.ui.sidebar_state)
            .filter(|(_, lane)| lane.address.key() == lane_addr)
            .and_then(|(repo_path, lane)| {
                active_lane_board_snapshot(self, repo_path, lane)
                    .items
                    .first()
                    .map(|it| it.id.clone())
            });
        self.board_ui.browser.follow_newest_for_lane = Some((lane_addr.to_string(), prev_first_id));
        self.board_ui.selected_item_by_lane.remove(lane_addr);
        let body = browser_show_body(&normalized, title, board_rpc_lane_arg(lane_name));
        crate::app::dispatch_window_event(
            crate::events::AppEvent::BoardMutate {
                method: "show".to_string(),
                body,
            },
            &mut self.ui,
            &self.runtime,
        );
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    pub(crate) fn submit_browser_url_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(input) = self.board_ui.browser.url_input.clone() else {
            return;
        };
        if input.read(cx).is_composing() {
            return;
        }
        let raw = input.read(cx).text().to_string();
        let normalized = match normalize_browser_url(&raw) {
            Ok(url) => url,
            Err(reason) => {
                self.board_ui.notice = Some(reason);
                cx.notify();
                return;
            }
        };
        let Some((repo_path, lane)) = super::workspace::find_active_lane_in(&self.ui.sidebar_state)
            .map(|(r, l)| (r.to_string(), l.clone()))
        else {
            return;
        };
        let lane_addr = lane.address.key();
        let snapshot = active_lane_board_snapshot(self, &repo_path, &lane);
        let override_id = self
            .board_ui
            .selected_item_by_lane
            .get(&lane_addr)
            .map(String::as_str);
        let Some(item) = resolve_selected_item(&snapshot, override_id).cloned() else {
            return;
        };
        if !is_browser_content_type(&item.content_type) {
            return;
        }
        self.board_ui.notice = None;
        let updated_content = browser_updated_content(&item.content, &normalized);
        // `source_sig_by_item` はまだ進めず pending に記録する。
        // これにより ①エコー到着前の中間フレームでも新 URL を維持し、②即時 302 リダイレクト後の
        // 自己エコー到着でも 302 先から巻き戻らず、③外部 board_update 到着時だけ切り替わる。
        self.board_ui
            .browser
            .pending_self_update_sig_by_item
            .insert(item.id.clone(), browser_content_signature(&updated_content));
        self.board_ui
            .browser
            .last_url_by_item
            .insert(item.id.clone(), normalized.clone());
        self.board_ui.browser.url_input_synced = Some((item.id.clone(), normalized.clone()));
        self.board_ui.browser.last_url_input_edit_at = None;
        self.board_ui.browser.pending_webview_nav_sync = None;
        input.update(cx, |inp, cx| inp.set_text(normalized.clone(), window, cx));
        self.board_ui
            .webview_host
            .borrow_mut()
            .browser_reset_and_load(&item.id, &normalized);

        crate::app::dispatch_window_event(
            crate::events::AppEvent::BoardMutate {
                method: "board_update".to_string(),
                body: serde_json::json!({
                    "scope": "lane",
                    "lane": board_rpc_lane_arg(&lane.address.name),
                    "id": item.id,
                    "content": updated_content,
                    "content_type": item.content_type,
                }),
            },
            &mut self.ui,
            &self.runtime,
        );
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    pub(crate) fn on_board_browser_navigated(&mut self, item_id: &str, epoch: u64, url: &str) {
        let accepted = {
            let host = self.board_ui.webview_host.borrow();
            accept_browser_nav_event(
                host.browser_epoch(),
                host.browser_loaded_item_id(),
                epoch,
                item_id,
            )
        };
        if !accepted {
            return;
        }
        if classify_browser_navigation_url(url) != NavigationDecision::AllowInWebView {
            return;
        }
        let Ok(normalized) = normalize_browser_url(url) else {
            return;
        };
        let changed = self
            .board_ui
            .browser
            .last_url_by_item
            .get(item_id)
            .map(String::as_str)
            != Some(normalized.as_str());
        self.board_ui
            .browser
            .last_url_by_item
            .insert(item_id.to_string(), normalized.clone());
        if changed {
            self.board_ui.browser.pending_webview_nav_sync =
                Some((item_id.to_string(), normalized));
        }
    }

    pub(crate) fn browser_go_back(&self) {
        self.board_ui.webview_host.borrow().browser_go_back();
    }

    pub(crate) fn browser_go_forward(&self) {
        self.board_ui.webview_host.borrow().browser_go_forward();
    }

    pub(crate) fn browser_reload(&self) {
        self.board_ui.webview_host.borrow().browser_reload();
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
        self.board_ui.select_item(lane_addr, item_id);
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
        if self.board_ui.webview_host.borrow().browser_loaded_item_id() == Some(item_id) {
            self.board_ui.teardown_browser();
        }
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
        self.board_ui.teardown_browser();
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
    use super::super::board_kanban::board_item_title;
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
    fn pane_header_icons_are_tintable_alpha_masks() {
        for svg in [
            board_icon_svg(),
            terminal_icon_svg(),
            Arc::clone(&SVG_KANBAN_GRID),
        ] {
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
    fn kanban_grid_hides_the_child_webview_for_every_webview_kind() {
        for kind in [
            BoardWebViewKind::Html,
            BoardWebViewKind::Svg,
            BoardWebViewKind::Mermaid,
            BoardWebViewKind::MarkdownWithMermaid,
            BoardWebViewKind::Drawio,
            BoardWebViewKind::Browser,
        ] {
            let mode = Some(BoardRenderMode::ChildWebView(kind));
            let show =
                |grid| should_show_child_webview(true, NavSection::Lanes, true, false, grid, mode);
            assert!(show(false), "{kind:?}");
            assert!(!show(true), "{kind:?}");
        }
    }

    #[test]
    fn picking_a_card_closes_the_grid_and_selects_it() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let mut state = BoardUiState::new(rt.handle().clone());
        assert!(!state.grid_open, "普段は横 1 列の棚");
        state.confirm_clear = true;
        state.toggle_grid();
        assert!(state.grid_open);
        state.select_item("vp/lane/a", "item-2");
        assert!(!state.grid_open);
        assert!(!state.confirm_clear);
        assert_eq!(
            state
                .selected_item_by_lane
                .get("vp/lane/a")
                .map(String::as_str),
            Some("item-2")
        );
        state.toggle_grid();
        state.toggle_grid();
        assert!(!state.grid_open, "もう一度押すと棚に戻る");
    }

    #[test]
    fn kanban_card_text_fits_in_both_layouts() {
        // 上下の枠線 1px ずつを含む。棚はサマリ 1 行、Grid は 2 行。
        let need = |summary_lines: f32| {
            2.0 + CARD_PAD_Y * 2.0 + CARD_TITLE_LINE_H + CARD_SMALL_LINE_H * (1.0 + summary_lines)
        };
        assert!(need(1.0) <= SHELF_CARD_H);
        assert!(need(2.0) <= GRID_CARD_H);
    }

    #[test]
    fn board_icon_is_a_billboard_on_two_legs() {
        let svg = board_icon_svg();
        let text = std::str::from_utf8(&svg).unwrap();
        // 看板の枠・脚の間は抜く（evenodd）
        assert!(text.contains(r#"fill-rule="evenodd""#));
        for part in ["M40,56H216V144H40Z", "M80,160H176V200H80Z"] {
            assert!(text.contains(part), "{part}");
        }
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
            false,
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
            false,
            wv
        ));
        assert!(!should_show_child_webview(
            false,
            NavSection::Lanes,
            true,
            false,
            false,
            wv
        ));
        assert!(!should_show_child_webview(
            true,
            NavSection::Devices,
            true,
            false,
            false,
            wv
        ));
        assert!(!should_show_child_webview(
            true,
            NavSection::Settings,
            true,
            false,
            false,
            wv
        ));
        assert!(!should_show_child_webview(
            true,
            NavSection::Lanes,
            false,
            false,
            false,
            wv
        ));
        assert!(!should_show_child_webview(
            true,
            NavSection::Lanes,
            true,
            true,
            false,
            wv
        ));
        assert!(!should_show_child_webview(
            true,
            NavSection::Lanes,
            true,
            false,
            false,
            gpui
        ));
        assert!(!should_show_child_webview(
            true,
            NavSection::Lanes,
            true,
            false,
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
    // カンバンカード: 構造シルエット分類・サブラベル・Cursor 減光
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
        let label = board_item_title(&item);
        assert_eq!(label, "01-dark.png");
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

        assert_eq!(
            classify_board_thumbnail(&sample_item("6", "log", "started")),
            Log
        );
        for ct in ["json", "code"] {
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
        // 同じ item でカードの種別と content_type_badge の表記がずれない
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
    fn browser_url_normalization_accepts_http_https_and_safe_shorthands() {
        assert_eq!(
            normalize_browser_url("http://localhost:3000").as_deref(),
            Ok("http://localhost:3000/")
        );
        assert_eq!(
            normalize_browser_url("  localhost:5173/app?a=1  ").as_deref(),
            Ok("http://localhost:5173/app?a=1")
        );
        assert_eq!(
            normalize_browser_url("localhost").as_deref(),
            Ok("http://localhost/")
        );
        assert_eq!(
            normalize_browser_url("127.0.0.1:8080/health").as_deref(),
            Ok("http://127.0.0.1:8080/health")
        );
        assert_eq!(
            normalize_browser_url("[::1]:3000/test").as_deref(),
            Ok("http://[::1]:3000/test")
        );
        assert_eq!(
            normalize_browser_url("docs.rs/gpui").as_deref(),
            Ok("https://docs.rs/gpui")
        );
        assert_eq!(
            normalize_browser_url("localhost.evil.com").as_deref(),
            Ok("https://localhost.evil.com/")
        );
        assert_eq!(
            normalize_browser_url("https://example.com/a/b").as_deref(),
            Ok("https://example.com/a/b")
        );
    }

    #[test]
    fn browser_url_normalization_rejects_dangerous_or_malformed_inputs() {
        let too_long = format!("https://example.com/{}", "a".repeat(4096));
        for bad in [
            "",
            "   ",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "javascript:alert(1.2)",
            "data:text/html,<script>alert(1)</script>",
            "blob:null/1234",
            "about:blank",
            "mailto:user@example.com",
            "ftp://example.com/file",
            "custom://host/path",
            "http://",
            "http://localhost:3000\nfoo",
            "http://localhost:3000\0",
            "http://foo bar.com",
            "/etc/passwd",
            too_long.as_str(),
        ] {
            assert!(
                normalize_browser_url(bad).is_err(),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn parse_browser_item_spec_supports_plain_url_and_json_object() {
        assert_eq!(
            parse_browser_item_spec("localhost:5173"),
            Ok(BrowserItemSpec {
                url: "http://localhost:5173/".to_string(),
                title: None,
            })
        );
        assert_eq!(
            parse_browser_item_spec(r#"{"url":"http://localhost:3000","title":"  Vite  "}"#),
            Ok(BrowserItemSpec {
                url: "http://localhost:3000/".to_string(),
                title: Some("Vite".to_string()),
            })
        );
        assert_eq!(
            parse_browser_item_spec(r#"{"url":"docs.rs/gpui","title":""}"#),
            Ok(BrowserItemSpec {
                url: "https://docs.rs/gpui".to_string(),
                title: None,
            })
        );
        assert!(parse_browser_item_spec(r#"{"url":"javascript:alert(1)"}"#).is_err());
        assert!(parse_browser_item_spec(r#"{"title":"no url"}"#).is_err());
        assert!(parse_browser_item_spec(r#"{not-json"#).is_err());
    }

    #[test]
    fn browser_items_route_to_separated_browser_webview_and_metadata() {
        for ct in ["browser", "BROWSER", "url", "Url"] {
            let item = sample_item("b1", ct, "http://localhost:3000");
            assert_eq!(
                classify_render_mode(&item),
                BoardRenderMode::ChildWebView(BoardWebViewKind::Browser)
            );
            assert_eq!(content_type_badge(&item), "Browser");
            assert_eq!(classify_board_thumbnail(&item), BoardThumbnailKind::Browser);
            assert_eq!(board_thumbnail_sublabel(&item), "localhost:3000");
            assert_eq!(board_item_title(&item), "localhost:3000");
            assert!(!is_creorizable(&item));
            assert!(should_show_child_webview(
                true,
                NavSection::Lanes,
                true,
                false,
                false,
                Some(classify_render_mode(&item))
            ));
            assert!(!should_show_child_webview(
                true,
                NavSection::Lanes,
                true,
                true,
                false,
                Some(classify_render_mode(&item))
            ));
        }

        let json_item = sample_item(
            "b2",
            "browser",
            r#"{"url":"https://docs.rs/gpui","title":"GPUI Docs"}"#,
        );
        assert_eq!(board_item_title(&json_item), "GPUI Docs");
        assert_eq!(board_thumbnail_sublabel(&json_item), "docs.rs/gpui");

        let invalid_item = sample_item("b3", "url", "file:///etc/passwd");
        assert_eq!(
            classify_board_thumbnail(&invalid_item),
            BoardThumbnailKind::Browser
        );
        assert_eq!(board_thumbnail_sublabel(&invalid_item), "Browser");
        assert_eq!(board_item_title(&invalid_item), "Browser");
    }

    #[test]
    fn browser_navigation_policy_allows_http_https_about_blank_and_blocks_dangerous_schemes() {
        assert_eq!(
            classify_browser_navigation_url("http://localhost:3000/app"),
            NavigationDecision::AllowInWebView
        );
        assert_eq!(
            classify_browser_navigation_url("https://example.com/docs"),
            NavigationDecision::AllowInWebView
        );
        assert_eq!(
            classify_browser_navigation_url("about:blank"),
            NavigationDecision::AllowInWebView
        );
        assert_eq!(
            classify_browser_navigation_url("mailto:team@example.com"),
            NavigationDecision::OpenExternalBrowser
        );
        for blocked in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,<h1>x</h1>",
            "blob:null/123",
            "custom://app",
            "http://",
        ] {
            assert_eq!(
                classify_browser_navigation_url(blocked),
                NavigationDecision::Deny,
                "expected deny for {blocked}"
            );
        }

        assert!(should_open_browser_popup_externally("https://example.com"));
        assert!(should_open_browser_popup_externally(
            "http://localhost:3000"
        ));
        assert!(should_open_browser_popup_externally("mailto:a@example.com"));
        assert!(!should_open_browser_popup_externally("about:blank"));
        assert!(!should_open_browser_popup_externally("file:///etc/passwd"));
        assert!(!should_open_browser_popup_externally("javascript:alert(1)"));
    }

    #[test]
    fn browser_scheme_tag_and_display_url_resolution_work_as_expected() {
        assert_eq!(
            browser_scheme_tag("http://localhost:3000/"),
            BrowserSchemeTag::Local
        );
        assert_eq!(
            browser_scheme_tag("http://127.0.0.1:8080/"),
            BrowserSchemeTag::Local
        );
        assert_eq!(
            browser_scheme_tag("http://[::1]:5173/"),
            BrowserSchemeTag::Local
        );
        assert_eq!(
            browser_scheme_tag("https://docs.rs/gpui"),
            BrowserSchemeTag::Https
        );
        assert_eq!(
            browser_scheme_tag("http://example.com/"),
            BrowserSchemeTag::Http
        );

        let sig_a = browser_content_signature("http://localhost:3000/");
        let sig_b = browser_content_signature("http://localhost:5173/");
        // 初回: spec URL を使用
        assert_eq!(
            resolve_browser_display_url("http://localhost:3000/", sig_a, None, None),
            "http://localhost:3000/"
        );
        // 同じ item.content のままページ遷移後: last_url を優先
        assert_eq!(
            resolve_browser_display_url(
                "http://localhost:3000/",
                sig_a,
                Some(sig_a),
                Some("http://localhost:3000/about")
            ),
            "http://localhost:3000/about"
        );
        // 外部 board_update で item.content が変わったら新しい spec URL を優先
        assert_eq!(
            resolve_browser_display_url(
                "http://localhost:5173/",
                sig_b,
                Some(sig_a),
                Some("http://localhost:3000/about")
            ),
            "http://localhost:5173/"
        );

        assert_eq!(
            browser_updated_content("http://localhost:3000/", "http://localhost:5173/"),
            "http://localhost:5173/"
        );
        let updated_json = browser_updated_content(
            r#"{"url":"http://localhost:3000/","title":"Dev"}"#,
            "http://localhost:5173/",
        );
        let parsed: Value = serde_json::from_str(&updated_json).unwrap();
        assert_eq!(parsed["url"], "http://localhost:5173/");
        assert_eq!(parsed["title"], "Dev");
    }

    #[test]
    fn browser_show_body_uses_content_url_wire_contract() {
        let body = browser_show_body(
            "http://localhost:3000/",
            Some("Vite".to_string()),
            Some("feat".to_string()),
        );
        assert_eq!(body["type"], "show");
        assert_eq!(body["content"]["url"], "http://localhost:3000/");
        assert_eq!(body["title"], "Vite");
        assert_eq!(body["lane"], "feat");
    }

    #[test]
    fn browser_and_static_webview_slots_stay_isolated_in_host() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let mut host = BoardWebViewHost::new(rt.handle().clone());
        assert!(host.webview.is_none());
        assert!(host.browser_webview.is_none());
        assert!(!host.visible);
        assert!(!host.browser_visible);
        assert_eq!(host.browser_epoch(), 0);
        host.browser_go_back();
        host.browser_go_forward();
        host.browser_reload();
        host.browser_reset_and_load("b1", "http://localhost:3000/");
        // teardown_browser advances epoch so stale PageLoadEvents are always dropped.
        assert_eq!(host.browser_epoch(), 1);
        assert!(host.browser_loaded_item_id().is_none());
        host.hide_browser();
        host.hide_static();
        host.hide();
        host.teardown_browser();
        assert_eq!(host.browser_epoch(), 2);
        host.teardown();
        assert_eq!(host.browser_epoch(), 3);
    }

    #[test]
    fn browser_nav_event_validation_and_origin_check_guard_stale_callbacks() {
        assert!(accept_browser_nav_event(3, Some("b2"), 3, "b2"));
        assert!(!accept_browser_nav_event(4, Some("b2"), 3, "b2"));
        assert!(!accept_browser_nav_event(3, Some("b2"), 3, "b1"));
        assert!(!accept_browser_nav_event(3, None, 3, "b2"));

        assert!(same_browser_origin(
            "http://localhost:3000/a",
            "http://localhost:3000/b?x=1"
        ));
        assert!(!same_browser_origin(
            "http://localhost:3000/",
            "http://localhost:5173/"
        ));
        assert!(!same_browser_origin(
            "https://docs.rs/gpui",
            "http://localhost:3000/"
        ));
        assert!(!same_browser_origin("not-a-url", "http://localhost:3000/"));
    }

    #[test]
    fn browser_external_open_cooldown_throttles_spam_and_recovers() {
        let start = std::time::Instant::now();
        let cooldown = std::time::Duration::from_millis(1500);
        let mut last = None;
        assert!(allow_external_open_with_cooldown(
            &mut last, start, cooldown
        ));
        assert!(!allow_external_open_with_cooldown(
            &mut last,
            start + std::time::Duration::from_millis(200),
            cooldown
        ));
        assert!(!allow_external_open_with_cooldown(
            &mut last,
            start + std::time::Duration::from_millis(1499),
            cooldown
        ));
        assert!(allow_external_open_with_cooldown(
            &mut last,
            start + std::time::Duration::from_millis(1500),
            cooldown
        ));
    }

    #[test]
    fn browser_url_bar_force_sync_and_follow_new_item_and_302_echo_work() {
        // 編集猶予（800ms）内はユーザー編集を尊重し、経過後・未編集時は子 WebView 遷移へ追従する。
        assert!(should_force_sync_url_bar_from_webview(None));
        assert!(!should_force_sync_url_bar_from_webview(Some(
            std::time::Duration::from_millis(100)
        )));
        assert!(should_force_sync_url_bar_from_webview(Some(
            std::time::Duration::from_millis(800)
        )));

        // #2 閲覧中の `+ Browser` 追加後、先頭が新しい item_id に変わった時だけ追従発火する。
        let pending = ("vp/lane/lead".to_string(), Some("old-head".to_string()));
        assert!(!should_follow_new_browser_item(
            Some(&pending),
            "vp/lane/lead",
            Some("old-head")
        ));
        assert!(!should_follow_new_browser_item(
            Some(&pending),
            "vp/lane/other",
            Some("new-head")
        ));
        assert!(should_follow_new_browser_item(
            Some(&pending),
            "vp/lane/lead",
            Some("new-head")
        ));
        let pending_empty = ("vp/lane/lead".to_string(), None);
        assert!(should_follow_new_browser_item(
            Some(&pending_empty),
            "vp/lane/lead",
            Some("first-item")
        ));

        // 6 ステップ遷移検証:
        // ① 初期 old_sig → ② URL バー確定 (pending_self_sig = new_sig, last_url = new_url)
        // → ③ 中間描画フレーム (snapshot はまだ old_sig) でも new_url 維持
        // → ④ 即時 302 リダイレクト (last_url = login_url)
        // → ⑤ 自己エコー到着 (new_sig) でも login_url 維持 & pending 解消
        // → ⑥ 外部 board_update (ext_sig) 到着で ext_url へ切替
        let mut source_sig_by_item = std::collections::HashMap::new();
        let mut pending_self_update_sig_by_item = std::collections::HashMap::new();
        let mut last_url_by_item = std::collections::HashMap::new();

        let item_id = "b1";
        let old_url = "http://localhost:3000/";
        let old_sig = browser_content_signature(old_url);
        let new_url = "http://localhost:3000/dashboard";
        let new_content = browser_updated_content(old_url, new_url);
        let new_sig = browser_content_signature(&new_content);
        let login_url = "http://localhost:3000/login";
        let ext_url = "http://localhost:5173/";
        let ext_sig = browser_content_signature(ext_url);

        // ① 初期描画
        assert_eq!(
            apply_browser_source_update(
                &mut source_sig_by_item,
                &mut pending_self_update_sig_by_item,
                &mut last_url_by_item,
                item_id,
                old_url,
                old_sig,
            ),
            old_url
        );
        // ② URL バー確定（submit_browser_url_bar 相当）
        pending_self_update_sig_by_item.insert(item_id.to_string(), new_sig);
        last_url_by_item.insert(item_id.to_string(), new_url.to_string());
        // ③ 直後の中間描画フレーム（board_snapshots がまだ old_sig）
        assert_eq!(
            apply_browser_source_update(
                &mut source_sig_by_item,
                &mut pending_self_update_sig_by_item,
                &mut last_url_by_item,
                item_id,
                old_url,
                old_sig,
            ),
            new_url
        );
        assert_eq!(pending_self_update_sig_by_item.get(item_id), Some(&new_sig));
        // ④ 即時 302 リダイレクト
        last_url_by_item.insert(item_id.to_string(), login_url.to_string());
        // ⑤ 自己 board_update エコー到着（new_sig）
        assert_eq!(
            apply_browser_source_update(
                &mut source_sig_by_item,
                &mut pending_self_update_sig_by_item,
                &mut last_url_by_item,
                item_id,
                new_url,
                new_sig,
            ),
            login_url
        );
        assert_eq!(source_sig_by_item.get(item_id), Some(&new_sig));
        assert!(!pending_self_update_sig_by_item.contains_key(item_id));
        // ⑥ 外部 board_update 到着（ext_sig）
        assert_eq!(
            apply_browser_source_update(
                &mut source_sig_by_item,
                &mut pending_self_update_sig_by_item,
                &mut last_url_by_item,
                item_id,
                ext_url,
                ext_sig,
            ),
            ext_url
        );
        assert_eq!(source_sig_by_item.get(item_id), Some(&ext_sig));
        assert_eq!(
            last_url_by_item.get(item_id).map(String::as_str),
            Some(ext_url)
        );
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
