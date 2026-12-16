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
use gpui::{
    AnyElement, Bounds, ClipboardItem, Context, InteractiveElement, IntoElement, ParentElement,
    Pixels, Role, ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Window, canvas,
    div, relative,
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
                    Some(BoardItem {
                        id,
                        content,
                        content_type,
                        title,
                        created_at,
                        updated_at,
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
        "markdown" | "md" => "Markdown",
        "json" => "JSON",
        "code" => "Code",
        _ => "Text",
    }
}

#[must_use]
pub fn item_label(item: &BoardItem, index: usize) -> String {
    if let Some(title) = item.title.as_deref().filter(|s| !s.trim().is_empty()) {
        return format!("#{} {}", index + 1, truncate_label(title.trim(), 24));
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
    }
}

#[must_use]
pub fn build_export_html(item: &BoardItem, theme: &CreoTheme) -> String {
    match classify_render_mode(item) {
        BoardRenderMode::ChildWebView(kind) => wrap_board_html(item, kind, theme),
        BoardRenderMode::NativeGpui => {
            let vars = theme_css_variables(theme);
            let body = if matches!(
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
    pub(crate) text_cache: SelectableTextCache,
    pub(crate) webview_host: Rc<RefCell<BoardWebViewHost>>,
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
            text_cache: SelectableTextCache::default(),
            webview_host: Rc::new(RefCell::new(BoardWebViewHost::new(rt_handle))),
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

pub(crate) fn render_board_pane(
    shell: &mut VpShell,
    repo_path: &str,
    lane: &LaneInfo,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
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

    let overlay_open = shell.chat_ui.new_pane_menu_open
        || shell.lane_switcher.open
        || shell.settings_panel.is_open();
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

    if let Some(ref item) = selected {
        let copy_id = item.id.clone();
        let copy_content = item.content.clone();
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

        let export_item = item.clone();
        actions = actions.child(
            CreoButton::new("board-browser-btn", "Browser")
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    let theme = cx.creo_theme();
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

    // 2. History Stack Strip (when items exist)
    let history_strip = if !snapshot.items.is_empty() {
        let selected_id = selected.as_ref().map(|it| it.id.as_str());
        let mut strip = div()
            .w_full()
            .px(logical_px(tokens::SPACING_S))
            .py(logical_px(tokens::SPACING_XS))
            .bg(to_rgba(theme.surface_bg_subtle))
            .border_b_1()
            .border_color(to_rgba(theme.surface_border_subtle))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(logical_px(4.0));

        for (idx, item) in snapshot.items.iter().enumerate() {
            let is_selected = selected_id == Some(item.id.as_str());
            let sel_lane = lane_addr.clone();
            let sel_lane_name = lane_name.clone();
            let sel_id = item.id.clone();
            let del_lane_name = lane_name.clone();
            let del_id = item.id.clone();
            let label = item_label(item, idx);

            strip = strip.child(
                div()
                    .flex()
                    .items_center()
                    .gap(logical_px(2.0))
                    .p(logical_px(2.0))
                    .rounded(logical_px(tokens::RADIUS_S))
                    .bg(to_rgba(if is_selected {
                        theme.brand_primary_subtle
                    } else {
                        theme.surface_surface
                    }))
                    .border_1()
                    .border_color(to_rgba(if is_selected {
                        theme.brand_primary
                    } else {
                        theme.surface_border_subtle
                    }))
                    .child(
                        CreoButton::new(
                            SharedString::from(format!("board-item-{idx}")),
                            SharedString::from(label),
                        )
                        .variant(CreoButtonVariant::Ghost)
                        .size(CreoButtonSize::S)
                        .selected(is_selected)
                        .on_click(cx.listener(
                            move |shell, _ev, _win, cx| {
                                shell.select_board_item(&sel_lane, &sel_lane_name, &sel_id, cx);
                            },
                        )),
                    )
                    .child(
                        CreoButton::new(SharedString::from(format!("board-del-{idx}")), "✕")
                            .variant(CreoButtonVariant::Ghost)
                            .size(CreoButtonSize::S)
                            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                                shell.delete_board_item(&del_lane_name, &del_id, cx);
                            })),
                    ),
            );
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
        let mut bar = div()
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
        if !freshness.is_empty() {
            bar = bar.child(
                div()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child(SharedString::from(freshness)),
            );
        }
        bar
    });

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
                            .child("Agent が show ツールで Markdown / HTML / SVG / Mermaid を送るとここに表示されます。"),
                    ),
            )
            .into_any_element(),
        Some(item) => match classify_render_mode(&item) {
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
                    let content_key = content_fingerprint(theme.id, &item);
                    let wrapped_html = wrap_board_html(&item, kind, &theme);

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
    if let Some(strip) = history_strip {
        container = container.child(strip);
    }
    if let Some(meta) = meta_bar {
        container = container.child(meta);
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
        self.board_ui.hide_webview();
        cx.notify();
    }

    pub(crate) fn cycle_board_width_mode(&mut self, cx: &mut Context<Self>) {
        self.board_ui.width_mode = self.board_ui.width_mode.next();
        cx.notify();
    }

    pub(crate) fn ensure_active_board_loaded(&mut self) {
        if !self.board_ui.open {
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
}
