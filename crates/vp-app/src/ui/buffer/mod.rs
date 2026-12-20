//! 共通コンテンツバッファ層（`ui::buffer` Wave 1）。
//!
//! 将来 `creo-ui-gpui` へ昇格できるよう `VpShell` に依存しない 3 層で構成する:
//! 1. **器の層 (Rust Generics)**: [`ContentBuffer`] trait と [`BufferFrame<B>`]。
//!    カードの枠・余白・左アクセント線・ヘッダ・フッタを中身 `B` の描画から分離する。
//! 2. **複数混在の受け口**: [`BufferStack`] と [`BufferItem`]。
//!    Wave 1 は `BufferItem::Markdown(MarkdownBuffer)` から始め、Wave 2 で
//!    `CodeFileBuffer` / `ViewBuffer` を差し込める拡張点を確保する。
//! 3. **リッチテキスト + 全面 Markdown**: [`RichSelectableText`]（GPUI `&[TextRun]` +
//!    `creo_ui_gpui::SelectableBuffer`）と [`MarkdownBuffer`]（`pulldown-cmark` GFM AST）。

pub mod markdown;
pub mod rich_text;

use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use creo_ui::tokens::Rgb;
use creo_ui_gpui::{CreoSurface, SurfaceElevation, SurfacePadding, logical_px, to_rgba, tokens};
use gpui::{AnyElement, App, Context, IntoElement, ParentElement, Styled, Window, div};

pub use markdown::{
    ListItem, ListMarker, MarkdownBuffer, MarkdownNode, TableAlignment, extract_memory_refs,
    find_bare_file_urls, list_indent_px, list_marker, parse_markdown_ast,
};
pub use rich_text::{
    InlineStyle, LinkSpan, RICH_TEXT_KEY_CONTEXT, RichSelectableText, RichSpan, RichText,
    RichTextBuilder, SelectableTextCache, bind_rich_text_keys, compose_text_runs,
    rich_text_from_highlights,
};

/// コードブロック等のコピー完了を親ビューへ伝えるハンドラ。
pub type CopyHandler<V> = Rc<dyn Fn(&mut V, String, String, &mut Context<V>)>;

/// リンククリック時に呼ばれるハンドラ。
pub type LinkClickHandler = Rc<dyn Fn(&str, &mut Window, &mut App)>;

/// [`ContentBuffer::render`] に渡す描画コンテキスト。
///
/// 特定のアプリビュー型（`VpShell` 等）に依存せず、エンティティキャッシュと
/// コールバックだけを運ぶ。
pub struct BufferRenderContext<'a, V: 'static> {
    pub key_prefix: String,
    pub cache: &'a mut SelectableTextCache,
    pub copied_key: Option<&'a str>,
    pub window_id: Option<gpui::WindowId>,
    pub on_copy: Option<CopyHandler<V>>,
    pub on_link: Option<LinkClickHandler>,
}

impl<'a, V: 'static> BufferRenderContext<'a, V> {
    #[must_use]
    pub fn new(key_prefix: impl Into<String>, cache: &'a mut SelectableTextCache) -> Self {
        Self {
            key_prefix: key_prefix.into(),
            cache,
            copied_key: None,
            window_id: None,
            on_copy: None,
            on_link: None,
        }
    }

    #[must_use]
    pub fn with_window_id(mut self, window_id: gpui::WindowId) -> Self {
        self.window_id = Some(window_id);
        self
    }

    #[must_use]
    pub fn with_copied_key(mut self, copied_key: Option<&'a str>) -> Self {
        self.copied_key = copied_key;
        self
    }

    #[must_use]
    pub fn with_on_copy(
        mut self,
        handler: impl Fn(&mut V, String, String, &mut Context<V>) + 'static,
    ) -> Self {
        self.on_copy = Some(Rc::new(handler));
        self
    }

    #[must_use]
    pub fn with_on_link(mut self, handler: LinkClickHandler) -> Self {
        self.on_link = Some(handler);
        self
    }

    /// 決定論的なサブキーを持つ子スコープを作る（[`BufferStack`] や再帰ブロック用）。
    pub fn child_scope(&mut self, suffix: &str) -> BufferRenderContext<'_, V> {
        BufferRenderContext {
            key_prefix: format!("{}:{suffix}", self.key_prefix),
            cache: self.cache,
            copied_key: self.copied_key,
            window_id: self.window_id,
            on_copy: self.on_copy.clone(),
            on_link: self.on_link.clone(),
        }
    }
}

/// バッファの中身を描画する共通 trait（第 1 層: 器の契約）。
pub trait ContentBuffer {
    /// 中身が空かどうか。`true` のとき [`BufferFrame`] は余分なボディスロットを省く。
    fn is_empty(&self) -> bool {
        false
    }

    /// 中身を GPUI 要素として描画する。
    fn render<V: 'static>(
        &self,
        ctx: &mut BufferRenderContext<'_, V>,
        cx: &mut Context<V>,
    ) -> AnyElement;
}

/// カードの枠・余白・ヘッダ・フッタを中身 `B: ContentBuffer` から分離する器。
pub struct BufferFrame<B: ContentBuffer> {
    body: B,
    elevation: SurfaceElevation,
    padding: SurfacePadding,
    gap_px: f32,
    accent_border: Option<Rgb>,
    header: Option<AnyElement>,
    footer: Option<AnyElement>,
    body_indent_px: Option<f32>,
}

impl<B: ContentBuffer> BufferFrame<B> {
    #[must_use]
    pub fn new(body: B) -> Self {
        Self {
            body,
            elevation: SurfaceElevation::Card,
            padding: SurfacePadding::S,
            gap_px: tokens::SPACING_XS,
            accent_border: None,
            header: None,
            footer: None,
            body_indent_px: None,
        }
    }

    #[must_use]
    pub const fn elevation(mut self, elevation: SurfaceElevation) -> Self {
        self.elevation = elevation;
        self
    }

    #[must_use]
    pub const fn padding(mut self, padding: SurfacePadding) -> Self {
        self.padding = padding;
        self
    }

    #[must_use]
    pub const fn gap_px(mut self, gap_px: f32) -> Self {
        self.gap_px = gap_px;
        self
    }

    #[must_use]
    pub const fn accent_border(mut self, color: Rgb) -> Self {
        self.accent_border = Some(color);
        self
    }

    #[must_use]
    pub fn header(mut self, header: impl IntoElement) -> Self {
        self.header = Some(header.into_any_element());
        self
    }

    #[must_use]
    pub fn footer(mut self, footer: impl IntoElement) -> Self {
        self.footer = Some(footer.into_any_element());
        self
    }

    #[must_use]
    pub fn maybe_footer(mut self, footer: Option<AnyElement>) -> Self {
        self.footer = footer;
        self
    }

    #[must_use]
    pub const fn body_indent_px(mut self, indent_px: f32) -> Self {
        self.body_indent_px = Some(indent_px);
        self
    }

    /// 枠（[`CreoSurface`]）と中身 `B` を合成して描画する。
    pub fn render<V: 'static>(
        self,
        ctx: &mut BufferRenderContext<'_, V>,
        cx: &mut Context<V>,
    ) -> AnyElement {
        let gap_px = self.gap_px;
        let accent_border = self.accent_border;
        let mut surface = CreoSurface::new()
            .elevation(self.elevation)
            .padding(self.padding)
            .map_div(move |d| {
                let d = d
                    .w_full()
                    .min_w_0()
                    .overflow_x_hidden()
                    .flex()
                    .flex_col()
                    .gap(logical_px(gap_px));
                if let Some(color) = accent_border {
                    d.border_l_2().border_color(to_rgba(color))
                } else {
                    d
                }
            });

        if let Some(header) = self.header {
            surface = surface.child(header);
        }

        if !self.body.is_empty() {
            let rendered_body = self.body.render(ctx, cx);
            if let Some(indent_px) = self.body_indent_px {
                surface = surface.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .overflow_x_hidden()
                        .pl(logical_px(indent_px))
                        .child(rendered_body),
                );
            } else {
                surface = surface.child(rendered_body);
            }
        }

        if let Some(footer) = self.footer {
            surface = surface.child(footer);
        }

        surface.into_any_element()
    }
}

/// 複数種類のバッファを同一スタックに積むための enum（第 2 層）。
///
/// Wave 1 は [`MarkdownBuffer`] のみ。Wave 2 で `CodeFileBuffer` / `ViewBuffer` を追加する。
#[derive(Debug, Clone, PartialEq)]
pub enum BufferItem {
    Markdown(MarkdownBuffer),
}

impl From<MarkdownBuffer> for BufferItem {
    fn from(value: MarkdownBuffer) -> Self {
        Self::Markdown(value)
    }
}

impl ContentBuffer for BufferItem {
    fn is_empty(&self) -> bool {
        match self {
            Self::Markdown(md) => md.is_empty(),
        }
    }

    fn render<V: 'static>(
        &self,
        ctx: &mut BufferRenderContext<'_, V>,
        cx: &mut Context<V>,
    ) -> AnyElement {
        match self {
            Self::Markdown(md) => md.render(ctx, cx),
        }
    }
}

/// 複数の [`BufferItem`] を縦に積むコンテナ（自身も [`ContentBuffer`] を実装）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BufferStack(pub Vec<BufferItem>);

impl BufferStack {
    #[must_use]
    pub const fn empty() -> Self {
        Self(Vec::new())
    }

    #[must_use]
    pub fn single(item: impl Into<BufferItem>) -> Self {
        Self(vec![item.into()])
    }

    pub fn push(&mut self, item: impl Into<BufferItem>) {
        self.0.push(item.into());
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty() || self.0.iter().all(ContentBuffer::is_empty)
    }
}

impl ContentBuffer for BufferStack {
    fn is_empty(&self) -> bool {
        Self::is_empty(self)
    }

    fn render<V: 'static>(
        &self,
        ctx: &mut BufferRenderContext<'_, V>,
        cx: &mut Context<V>,
    ) -> AnyElement {
        if self.is_empty() {
            return div().into_any_element();
        }
        if self.0.len() == 1 {
            let mut sub = ctx.child_scope("s0");
            return self.0[0].render(&mut sub, cx);
        }
        let mut col = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(logical_px(tokens::SPACING_S));
        for (idx, item) in self.0.iter().enumerate() {
            if item.is_empty() {
                continue;
            }
            let mut sub = ctx.child_scope(&format!("s{idx}"));
            col = col.child(item.render(&mut sub, cx));
        }
        col.into_any_element()
    }
}

// ---------------------------------------------------------------------------
// リンク分類・file:// 解決（純粋計算）
// ---------------------------------------------------------------------------

/// Markdown 内リンクの安全な遷移先分類。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkdownLinkTarget {
    /// `https://` / `http://` — OS の既定ブラウザ（`webbrowser::open`）へ渡す。
    ExternalUrl(String),
    /// `file://` — ローカルファイルパスと任意の先頭行番号（`#L123` / `#L123-L145`）。
    FilePath { path: PathBuf, line: Option<u32> },
    /// 許可しないスキーム（`javascript:`, `data:` 等）または不正な URL。
    Unsupported,
}

/// Markdown リンク URL を遷移先種別へ分類する。
#[must_use]
pub fn classify_markdown_link(url: &str) -> MarkdownLinkTarget {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return MarkdownLinkTarget::Unsupported;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("https://") {
        let rest = &trimmed[8..];
        if rest.is_empty() || rest.starts_with('/') || rest.chars().any(char::is_whitespace) {
            return MarkdownLinkTarget::Unsupported;
        }
        return MarkdownLinkTarget::ExternalUrl(format!("https://{rest}"));
    }
    if lower.starts_with("http://") {
        let rest = &trimmed[7..];
        if rest.is_empty() || rest.starts_with('/') || rest.chars().any(char::is_whitespace) {
            return MarkdownLinkTarget::Unsupported;
        }
        return MarkdownLinkTarget::ExternalUrl(format!("http://{rest}"));
    }
    if lower.starts_with("file://") {
        return parse_file_url(trimmed).unwrap_or(MarkdownLinkTarget::Unsupported);
    }
    MarkdownLinkTarget::Unsupported
}

fn parse_file_url(url: &str) -> Option<MarkdownLinkTarget> {
    // `file://` の 7 バイト（ASCII）を剥がす
    let after_scheme = url.get(7..)?;
    let (without_fragment, fragment) = match after_scheme.split_once('#') {
        Some((before, frag)) => (before, Some(frag)),
        None => (after_scheme, None),
    };
    let without_query = without_fragment
        .split_once('?')
        .map_or(without_fragment, |(before, _)| before);

    // ローカルファイルのみ受理する（`file:///path` または `file://localhost/path`）。
    // リモートホスト（`file://evil.example/share`）は拒否する。
    let raw_path = if without_query.starts_with('/') {
        without_query
    } else {
        let rest = strip_prefix_ignore_ascii_case(without_query, "localhost/")?;
        // 先頭の `/` を復元する
        let slash_idx = without_query.len() - rest.len() - 1;
        &without_query[slash_idx..]
    };

    let decoded = percent_decode_utf8(raw_path)?;
    // UNC / SMB ネットワークパス（`//host/share`, `/\\host`, `\\host`）やルート単独 `/` を
    // `canonicalize` に渡す前に拒否する（Windows での意図しない外部 SMB 参照を防ぐ）。
    if decoded.starts_with("//")
        || decoded.starts_with("\\\\")
        || decoded.starts_with("/\\")
        || decoded == "/"
    {
        return None;
    }
    // Windows ドライブレター付き URL（`file:///C:/foo/bar` → `C:/foo/bar`）を正規化する
    let normalized = strip_leading_slash_for_windows_drive(&decoded);
    if normalized.is_empty() || normalized.starts_with("\\\\") || normalized.starts_with("//") {
        return None;
    }

    let line = fragment.and_then(parse_line_fragment);
    Some(MarkdownLinkTarget::FilePath {
        path: PathBuf::from(normalized),
        line,
    })
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        s.get(prefix.len()..)
    } else {
        None
    }
}

fn strip_leading_slash_for_windows_drive(path: &str) -> &str {
    let bytes = path.as_bytes();
    if bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
        && (bytes.len() == 3 || bytes[3] == b'/' || bytes[3] == b'\\')
    {
        &path[1..]
    } else {
        path
    }
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let byte = if bytes[i] == b'%' {
            let hi = hex_nibble(*bytes.get(i + 1)?)?;
            let lo = hex_nibble(*bytes.get(i + 2)?)?;
            i += 3;
            (hi << 4) | lo
        } else {
            let b = bytes[i];
            i += 1;
            b
        };
        // パス文字列に NUL バイトを混入させない
        if byte == 0 {
            return None;
        }
        out.push(byte);
    }
    String::from_utf8(out).ok()
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_line_fragment(fragment: &str) -> Option<u32> {
    let trimmed = fragment.trim();
    let rest = trimmed
        .strip_prefix('L')
        .or_else(|| trimmed.strip_prefix('l'))?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<u32>().ok().filter(|&n| n > 0)
}

/// 絶対ファイルパス `target` が実体として `lane_cwd` 配下に収まっていれば、安全な `/` 区切り相対パスを返す。
///
/// 常に双方を `canonicalize` してから比較するため、以下を同時に保証する:
/// - `lane_cwd` 配下のシンボリックリンクによる workdir 外脱出を拒否する
/// - workdir 内の正当な `..`（例: `src/../README.md`）や macOS の `/var` → `/private/var` を正規化する
#[must_use]
pub fn resolve_path_within_workdir(lane_cwd: &Path, target: &Path) -> Option<String> {
    let canon_cwd = std::fs::canonicalize(lane_cwd).ok()?;
    let canon_target = std::fs::canonicalize(target).ok()?;
    if !canon_target.is_file() {
        return None;
    }
    let rel = canon_target.strip_prefix(&canon_cwd).ok()?;

    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => parts.push(seg.to_str()?.to_string()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_markdown_link_handles_http_https_file_and_rejects_unsafe_schemes() {
        assert_eq!(
            classify_markdown_link("https://example.com/docs"),
            MarkdownLinkTarget::ExternalUrl("https://example.com/docs".into())
        );
        assert_eq!(
            classify_markdown_link("  HTTP://localhost:3000/path "),
            MarkdownLinkTarget::ExternalUrl("http://localhost:3000/path".into())
        );
        assert_eq!(
            classify_markdown_link("HTTPS://Example.COM/Docs"),
            MarkdownLinkTarget::ExternalUrl("https://Example.COM/Docs".into())
        );
        assert_eq!(
            classify_markdown_link("file:///tmp/bad%00name.rs"),
            MarkdownLinkTarget::Unsupported
        );
        assert_eq!(
            classify_markdown_link("file:///Users/mako/repo/src/lib.rs#L42-L50"),
            MarkdownLinkTarget::FilePath {
                path: PathBuf::from("/Users/mako/repo/src/lib.rs"),
                line: Some(42),
            }
        );
        assert_eq!(
            classify_markdown_link("file://localhost/tmp/my%20file.md#l7"),
            MarkdownLinkTarget::FilePath {
                path: PathBuf::from("/tmp/my file.md"),
                line: Some(7),
            }
        );
        assert_eq!(
            classify_markdown_link("file:///C:/Users/mako/notes.md"),
            MarkdownLinkTarget::FilePath {
                path: PathBuf::from("C:/Users/mako/notes.md"),
                line: None,
            }
        );
        assert_eq!(
            classify_markdown_link("file://evil.example/etc/passwd"),
            MarkdownLinkTarget::Unsupported
        );
        assert_eq!(
            classify_markdown_link("file:////evil.example/share/foo"),
            MarkdownLinkTarget::Unsupported
        );
        assert_eq!(
            classify_markdown_link("file:///%2fevil.example/share/foo"),
            MarkdownLinkTarget::Unsupported
        );
        assert_eq!(
            classify_markdown_link("file:///%5c%5cevil.example%5cshare"),
            MarkdownLinkTarget::Unsupported
        );
        assert_eq!(
            classify_markdown_link("https://"),
            MarkdownLinkTarget::Unsupported
        );
        assert_eq!(
            classify_markdown_link("https://example.com/\r\nInjected"),
            MarkdownLinkTarget::Unsupported
        );
        assert_eq!(
            classify_markdown_link("javascript:alert(1)"),
            MarkdownLinkTarget::Unsupported
        );
        assert_eq!(
            classify_markdown_link("data:text/html,<script>alert(1)</script>"),
            MarkdownLinkTarget::Unsupported
        );
    }

    #[test]
    fn resolve_path_within_workdir_returns_safe_relative_path_and_blocks_escapes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let nested = dir.path().join("crates/vp-app/src");
        std::fs::create_dir_all(&nested).expect("mkdir");
        let file = nested.join("lib.rs");
        std::fs::write(&file, "").expect("write");

        assert_eq!(
            resolve_path_within_workdir(dir.path(), &file),
            Some("crates/vp-app/src/lib.rs".into())
        );
        assert_eq!(
            resolve_path_within_workdir(dir.path(), &nested.join("../src/lib.rs")),
            Some("crates/vp-app/src/lib.rs".into())
        );
        assert_eq!(
            resolve_path_within_workdir(dir.path(), &nested),
            None,
            "directories must not be resolved as readable code files"
        );
        assert_eq!(
            resolve_path_within_workdir(dir.path(), Path::new("/etc/passwd")),
            None
        );
        assert_eq!(
            resolve_path_within_workdir(dir.path(), &dir.path().join("../outside.rs")),
            None
        );

        #[cfg(unix)]
        {
            let outside_dir = tempfile::tempdir().expect("outside tempdir");
            let outside_file = outside_dir.path().join("secret.txt");
            std::fs::write(&outside_file, "secret").expect("write outside");
            let escape_link = dir.path().join("leak.txt");
            std::os::unix::fs::symlink(&outside_file, &escape_link).expect("symlink");
            assert_eq!(
                resolve_path_within_workdir(dir.path(), &escape_link),
                None,
                "symlink pointing outside lane_cwd must be rejected"
            );
        }
    }

    #[test]
    fn buffer_stack_tracks_emptiness_and_implements_content_buffer() {
        let mut stack = BufferStack::empty();
        assert!(stack.is_empty());
        assert_eq!(stack.len(), 0);

        stack.push(MarkdownBuffer::parse("   "));
        assert!(stack.is_empty());

        stack.push(MarkdownBuffer::parse("Hello **world**"));
        assert!(!stack.is_empty());
        assert_eq!(stack.len(), 2);
    }
}
