//! `pulldown-cmark` ベースの GFM AST パーサ + GPUI [`MarkdownBuffer`] 描画。
//!
//! 責務の分離:
//! - **データ**: [`MarkdownNode`] / [`ListItem`] / [`TableAlignment`] / [`MarkdownBuffer`]
//! - **純粋計算**: [`parse_markdown_ast`] / [`list_marker`] / [`list_indent_px`] / [`extract_memory_refs`]
//! - **描画**: `impl ContentBuffer for MarkdownBuffer`

use creo_ui::tokens::Rgb;
use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName,
    CreoIconSize, CreoPill, CreoPillSize, CreoPillVariant, CreoSurface, SurfaceElevation,
    SurfacePadding, logical_px, readable_brand_text, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, ClipboardItem, Context, Hsla, IntoElement, ParentElement, SharedString, Styled,
    TextAlign, div,
};
use pulldown_cmark::{
    Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd, TextMergeStream,
};

use super::rich_text::{InlineStyle, RichText, RichTextBuilder};
use super::{BufferRenderContext, ContentBuffer, MarkdownLinkTarget, classify_markdown_link};

/// GFM テーブルの列揃え。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableAlignment {
    None,
    Left,
    Center,
    Right,
}

impl From<Alignment> for TableAlignment {
    fn from(value: Alignment) -> Self {
        match value {
            Alignment::None => Self::None,
            Alignment::Left => Self::Left,
            Alignment::Center => Self::Center,
            Alignment::Right => Self::Right,
        }
    }
}

impl TableAlignment {
    #[must_use]
    const fn to_gpui(self) -> TextAlign {
        match self {
            Self::None | Self::Left => TextAlign::Left,
            Self::Center => TextAlign::Center,
            Self::Right => TextAlign::Right,
        }
    }
}

/// GFM Markdown のブロック AST ノード。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkdownNode {
    Heading {
        level: u8,
        content: RichText,
    },
    Paragraph(RichText),
    List {
        /// `Some(start)` は順序付きリスト（開始番号付き）、`None` は箇条書き。
        start: Option<u64>,
        items: Vec<ListItem>,
    },
    Blockquote(Vec<MarkdownNode>),
    Table {
        alignments: Vec<TableAlignment>,
        headers: Vec<RichText>,
        rows: Vec<Vec<RichText>>,
    },
    CodeBlock {
        lang: Option<String>,
        code: String,
    },
    ThematicBreak,
}

/// リスト項目（任意のネストブロック・タスクリストチェック状態を持つ）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListItem {
    /// `- [ ]` なら `Some(false)`、`- [x]` なら `Some(true)`、通常項目は `None`。
    pub task: Option<bool>,
    /// 項目配下のブロック列（先頭テキスト・後続段落・ネストした子リスト・コードブロック等）。
    pub blocks: Vec<MarkdownNode>,
}

/// リスト項目の先頭マーカー表現。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListMarker {
    Ordered(String),
    Bullet(&'static str),
    TaskChecked,
    TaskUnchecked,
}

/// 開始番号・項目インデックス・ネスト深さ・タスクリスト状態から先頭マーカーを計算する。
#[must_use]
pub fn list_marker(
    start: Option<u64>,
    item_index: usize,
    depth: usize,
    task: Option<bool>,
) -> ListMarker {
    if let Some(checked) = task {
        return if checked {
            ListMarker::TaskChecked
        } else {
            ListMarker::TaskUnchecked
        };
    }
    if let Some(base) = start {
        let num = base.saturating_add(item_index as u64);
        return ListMarker::Ordered(format!("{num}."));
    }
    let sym = match depth % 3 {
        0 => "•",
        1 => "◦",
        _ => "▪",
    };
    ListMarker::Bullet(sym)
}

/// ネスト深さごとの左インデント（px）。
///
/// 子リストは親 `ListItem` の本文スロット内に描画されるため、各階層で一定幅ずつ
/// インデントが積み上がる。極端に深いネストで幅が潰れないよう深さ 8 以降は加算を止める。
#[must_use]
pub const fn list_indent_px(depth: usize) -> f32 {
    if depth <= 8 { tokens::SPACING_S } else { 0.0 }
}

/// テキスト中の `[[memory]]` 参照を出現順に重複排除して抽出する。
#[must_use]
pub fn extract_memory_refs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("[[") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("]]") else {
            break;
        };
        let candidate = after[..end].trim();
        if !candidate.is_empty()
            && !candidate.contains('\n')
            && !candidate.contains('[')
            && !out.iter().any(|existing| existing == candidate)
        {
            out.push(candidate.to_string());
        }
        rest = &after[end + 2..];
    }
    out
}

// ---------------------------------------------------------------------------
// pulldown-cmark -> GFM AST 構築（純粋計算）
// ---------------------------------------------------------------------------

enum AstFrame {
    Document(Vec<MarkdownNode>),
    Blockquote(Vec<MarkdownNode>),
    List {
        start: Option<u64>,
        items: Vec<ListItem>,
    },
    ListItem {
        task: Option<bool>,
        blocks: Vec<MarkdownNode>,
        pending_inline: RichTextBuilder,
    },
    Heading {
        level: u8,
        inline: RichTextBuilder,
    },
    Paragraph(RichTextBuilder),
    CodeBlock {
        lang: Option<String>,
        code: String,
    },
    Table {
        alignments: Vec<TableAlignment>,
        headers: Vec<RichText>,
        rows: Vec<Vec<RichText>>,
        in_head: bool,
        current_row: Vec<RichText>,
        current_cell: Option<RichTextBuilder>,
    },
}

struct ImageFrame {
    fallback: String,
    emitted_alt: bool,
}

#[derive(Default)]
struct InlineTracker {
    bold_depth: usize,
    italic_depth: usize,
    strike_depth: usize,
    link_stack: Vec<Option<String>>,
    image_stack: Vec<ImageFrame>,
}

impl InlineTracker {
    fn style(&self, code: bool) -> InlineStyle {
        InlineStyle {
            bold: self.bold_depth > 0,
            italic: self.italic_depth > 0,
            strikethrough: self.strike_depth > 0,
            code,
            is_link: self.current_link().is_some(),
            token: 0,
        }
    }

    fn current_link(&self) -> Option<&str> {
        self.link_stack.iter().rev().find_map(Option::as_deref)
    }

    fn in_link_tag(&self) -> bool {
        !self.link_stack.is_empty()
    }

    fn note_alt_text(&mut self, s: &str) {
        if !s.is_empty()
            && let Some(img) = self.image_stack.last_mut()
        {
            img.emitted_alt = true;
        }
    }
}

/// `pulldown-cmark`（Tables / Strikethrough / Tasklists 有効）で GFM AST を構築する。
#[must_use]
pub fn parse_markdown_ast(src: &str) -> Vec<MarkdownNode> {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let parser = TextMergeStream::new(Parser::new_ext(src, options));

    let mut stack: Vec<AstFrame> = vec![AstFrame::Document(Vec::new())];
    let mut inline = InlineTracker::default();

    for event in parser {
        match event {
            Event::Start(tag) => match tag {
                Tag::Paragraph => {
                    flush_item_pending_inline(&mut stack);
                    stack.push(AstFrame::Paragraph(RichTextBuilder::new()));
                }
                Tag::Heading { level, .. } => {
                    flush_item_pending_inline(&mut stack);
                    stack.push(AstFrame::Heading {
                        level: heading_level_to_u8(level),
                        inline: RichTextBuilder::new(),
                    });
                }
                Tag::BlockQuote => {
                    flush_item_pending_inline(&mut stack);
                    stack.push(AstFrame::Blockquote(Vec::new()));
                }
                Tag::CodeBlock(kind) => {
                    flush_item_pending_inline(&mut stack);
                    let lang = match kind {
                        CodeBlockKind::Fenced(info) => info
                            .split_whitespace()
                            .next()
                            .filter(|s| !s.is_empty())
                            .map(str::to_string),
                        CodeBlockKind::Indented => None,
                    };
                    stack.push(AstFrame::CodeBlock {
                        lang,
                        code: String::new(),
                    });
                }
                Tag::List(start) => {
                    flush_item_pending_inline(&mut stack);
                    stack.push(AstFrame::List {
                        start,
                        items: Vec::new(),
                    });
                }
                Tag::Item => {
                    stack.push(AstFrame::ListItem {
                        task: None,
                        blocks: Vec::new(),
                        pending_inline: RichTextBuilder::new(),
                    });
                }
                Tag::Table(alignments) => {
                    flush_item_pending_inline(&mut stack);
                    stack.push(AstFrame::Table {
                        alignments: alignments.into_iter().map(TableAlignment::from).collect(),
                        headers: Vec::new(),
                        rows: Vec::new(),
                        in_head: false,
                        current_row: Vec::new(),
                        current_cell: None,
                    });
                }
                Tag::TableHead => {
                    if let Some(AstFrame::Table {
                        in_head,
                        current_row,
                        ..
                    }) = stack.last_mut()
                    {
                        *in_head = true;
                        current_row.clear();
                    }
                }
                Tag::TableRow => {
                    if let Some(AstFrame::Table {
                        in_head,
                        current_row,
                        ..
                    }) = stack.last_mut()
                    {
                        *in_head = false;
                        current_row.clear();
                    }
                }
                Tag::TableCell => {
                    if let Some(AstFrame::Table { current_cell, .. }) = stack.last_mut() {
                        *current_cell = Some(RichTextBuilder::new());
                    }
                }
                Tag::Strong => inline.bold_depth += 1,
                Tag::Emphasis => inline.italic_depth += 1,
                Tag::Strikethrough => inline.strike_depth += 1,
                Tag::Link { dest_url, .. } => {
                    let url = dest_url.into_string();
                    let supported = !matches!(
                        classify_markdown_link(&url),
                        MarkdownLinkTarget::Unsupported
                    );
                    inline.link_stack.push(supported.then_some(url));
                }
                Tag::Image {
                    dest_url, title, ..
                } => {
                    let fallback = if !title.is_empty() {
                        title.into_string()
                    } else {
                        dest_url.into_string()
                    };
                    inline.image_stack.push(ImageFrame {
                        fallback,
                        emitted_alt: false,
                    });
                }
                Tag::HtmlBlock => {
                    flush_item_pending_inline(&mut stack);
                }
                Tag::FootnoteDefinition(_) | Tag::MetadataBlock(_) => {}
            },
            Event::End(tag_end) => match tag_end {
                TagEnd::Paragraph => {
                    if let Some(AstFrame::Paragraph(builder)) =
                        pop_matching(&mut stack, |f| matches!(f, AstFrame::Paragraph(_)))
                    {
                        let rich = builder.finish();
                        if !rich.is_empty() {
                            push_node(&mut stack, MarkdownNode::Paragraph(rich));
                        }
                    }
                }
                TagEnd::Heading(_) => {
                    if let Some(AstFrame::Heading { level, inline: b }) =
                        pop_matching(&mut stack, |f| matches!(f, AstFrame::Heading { .. }))
                    {
                        let content = b.finish();
                        if !content.is_empty() {
                            push_node(&mut stack, MarkdownNode::Heading { level, content });
                        }
                    }
                }
                TagEnd::BlockQuote => {
                    if let Some(AstFrame::Blockquote(children)) =
                        pop_matching(&mut stack, |f| matches!(f, AstFrame::Blockquote(_)))
                        && !children.is_empty()
                    {
                        push_node(&mut stack, MarkdownNode::Blockquote(children));
                    }
                }
                TagEnd::CodeBlock => {
                    if let Some(AstFrame::CodeBlock { lang, mut code }) =
                        pop_matching(&mut stack, |f| matches!(f, AstFrame::CodeBlock { .. }))
                    {
                        if code.ends_with("\r\n") {
                            code.truncate(code.len() - 2);
                        } else if code.ends_with('\n') {
                            code.pop();
                        }
                        push_node(&mut stack, MarkdownNode::CodeBlock { lang, code });
                    }
                }
                TagEnd::Item => {
                    flush_item_pending_inline(&mut stack);
                    if let Some(AstFrame::ListItem { task, blocks, .. }) =
                        pop_matching(&mut stack, |f| matches!(f, AstFrame::ListItem { .. }))
                        && let Some(AstFrame::List { items, .. }) = stack.last_mut()
                    {
                        items.push(ListItem { task, blocks });
                    }
                }
                TagEnd::List(_) => {
                    if let Some(AstFrame::List { start, items }) =
                        pop_matching(&mut stack, |f| matches!(f, AstFrame::List { .. }))
                        && !items.is_empty()
                    {
                        push_node(&mut stack, MarkdownNode::List { start, items });
                    }
                }
                TagEnd::TableCell => {
                    if let Some(AstFrame::Table {
                        in_head,
                        headers,
                        current_row,
                        current_cell,
                        ..
                    }) = stack.last_mut()
                    {
                        let cell = current_cell
                            .take()
                            .map(RichTextBuilder::finish)
                            .unwrap_or_default();
                        if *in_head {
                            headers.push(cell);
                        } else {
                            current_row.push(cell);
                        }
                    }
                }
                TagEnd::TableHead => {
                    if let Some(AstFrame::Table { in_head, .. }) = stack.last_mut() {
                        *in_head = false;
                    }
                }
                TagEnd::TableRow => {
                    if let Some(AstFrame::Table {
                        headers,
                        rows,
                        current_row,
                        ..
                    }) = stack.last_mut()
                    {
                        let mut row = std::mem::take(current_row);
                        if !headers.is_empty() {
                            row.resize(headers.len(), RichText::default());
                        }
                        rows.push(row);
                    }
                }
                TagEnd::Table => {
                    if let Some(AstFrame::Table {
                        alignments,
                        headers,
                        rows,
                        ..
                    }) = pop_matching(&mut stack, |f| matches!(f, AstFrame::Table { .. }))
                        && (!headers.is_empty() || !rows.is_empty())
                    {
                        push_node(
                            &mut stack,
                            MarkdownNode::Table {
                                alignments,
                                headers,
                                rows,
                            },
                        );
                    }
                }
                TagEnd::Strong => inline.bold_depth = inline.bold_depth.saturating_sub(1),
                TagEnd::Emphasis => inline.italic_depth = inline.italic_depth.saturating_sub(1),
                TagEnd::Strikethrough => {
                    inline.strike_depth = inline.strike_depth.saturating_sub(1);
                }
                TagEnd::Link => {
                    inline.link_stack.pop();
                }
                TagEnd::Image => {
                    if let Some(img) = inline.image_stack.pop()
                        && !img.emitted_alt
                        && !img.fallback.is_empty()
                    {
                        let style = inline.style(false);
                        let link = inline.current_link().map(str::to_string);
                        push_inline_plain(&mut stack, &img.fallback, style, link.as_deref());
                    }
                }
                TagEnd::HtmlBlock | TagEnd::FootnoteDefinition | TagEnd::MetadataBlock(_) => {}
            },
            Event::Text(text) => {
                if let Some(AstFrame::CodeBlock { code, .. }) = stack.last_mut() {
                    code.push_str(&text);
                } else {
                    inline.note_alt_text(&text);
                    let style = inline.style(false);
                    if let Some(link) = inline.current_link() {
                        let link_owned = link.to_string();
                        push_inline_plain(&mut stack, &text, style, Some(&link_owned));
                    } else if inline.in_link_tag() {
                        push_inline_plain(&mut stack, &text, style, None);
                    } else {
                        push_inline_with_autolinks(&mut stack, &text, style);
                    }
                }
            }
            Event::Code(code_str) => {
                inline.note_alt_text(&code_str);
                let style = inline.style(true);
                let link = inline.current_link().map(str::to_string);
                push_inline_plain(&mut stack, &code_str, style, link.as_deref());
            }
            Event::SoftBreak | Event::HardBreak => {
                let style = inline.style(false);
                let link = inline.current_link().map(str::to_string);
                push_inline_plain(&mut stack, "\n", style, link.as_deref());
            }
            Event::Rule => {
                flush_item_pending_inline(&mut stack);
                push_node(&mut stack, MarkdownNode::ThematicBreak);
            }
            Event::TaskListMarker(checked) => {
                for frame in stack.iter_mut().rev() {
                    if let AstFrame::ListItem { task, .. } = frame {
                        *task = Some(checked);
                        break;
                    }
                }
            }
            Event::Html(html) => {
                let trimmed = html.trim_end_matches(['\r', '\n']);
                if !trimmed.is_empty() {
                    flush_item_pending_inline(&mut stack);
                    push_node(
                        &mut stack,
                        MarkdownNode::Paragraph(RichText::plain(trimmed)),
                    );
                }
            }
            Event::InlineHtml(html) => {
                let trimmed = html.trim_end_matches(['\r', '\n']);
                if !trimmed.is_empty() {
                    let style = inline.style(false);
                    let link = inline.current_link().map(str::to_string);
                    if active_inline_builder(&mut stack).is_some() {
                        push_inline_plain(&mut stack, trimmed, style, link.as_deref());
                    } else {
                        push_node(
                            &mut stack,
                            MarkdownNode::Paragraph(RichText::plain(trimmed)),
                        );
                    }
                }
            }
            Event::FootnoteReference(label) => {
                let text = format!("[^{label}]");
                let style = inline.style(false);
                let link = inline.current_link().map(str::to_string);
                push_inline_plain(&mut stack, &text, style, link.as_deref());
            }
        }
    }

    // 末尾に残った未閉鎖フレームを安全に回収する（ストリーミング途中テキスト対策）。
    while stack.len() > 1 {
        match stack.pop() {
            Some(AstFrame::Paragraph(b)) => {
                let r = b.finish();
                if !r.is_empty() {
                    push_node(&mut stack, MarkdownNode::Paragraph(r));
                }
            }
            Some(AstFrame::Heading { level, inline: b }) => {
                let c = b.finish();
                if !c.is_empty() {
                    push_node(&mut stack, MarkdownNode::Heading { level, content: c });
                }
            }
            Some(AstFrame::CodeBlock { lang, mut code }) => {
                if code.ends_with("\r\n") {
                    code.truncate(code.len() - 2);
                } else if code.ends_with('\n') {
                    code.pop();
                }
                push_node(&mut stack, MarkdownNode::CodeBlock { lang, code });
            }
            Some(AstFrame::Blockquote(children)) => {
                if !children.is_empty() {
                    push_node(&mut stack, MarkdownNode::Blockquote(children));
                }
            }
            Some(AstFrame::ListItem {
                task,
                mut blocks,
                pending_inline,
            }) => {
                let r = pending_inline.finish();
                if !r.is_empty() {
                    blocks.push(MarkdownNode::Paragraph(r));
                }
                if let Some(AstFrame::List { items, .. }) = stack.last_mut() {
                    items.push(ListItem { task, blocks });
                }
            }
            Some(AstFrame::List { start, items }) => {
                if !items.is_empty() {
                    push_node(&mut stack, MarkdownNode::List { start, items });
                }
            }
            Some(AstFrame::Table {
                alignments,
                headers,
                rows,
                ..
            }) => {
                if !headers.is_empty() || !rows.is_empty() {
                    push_node(
                        &mut stack,
                        MarkdownNode::Table {
                            alignments,
                            headers,
                            rows,
                        },
                    );
                }
            }
            Some(AstFrame::Document(nodes)) => return nodes,
            None => break,
        }
    }

    match stack.pop() {
        Some(AstFrame::Document(nodes)) => nodes,
        _ => Vec::new(),
    }
}

const fn heading_level_to_u8(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn pop_matching(stack: &mut Vec<AstFrame>, pred: impl Fn(&AstFrame) -> bool) -> Option<AstFrame> {
    if stack.len() > 1 && stack.last().is_some_and(pred) {
        stack.pop()
    } else {
        None
    }
}

fn flush_item_pending_inline(stack: &mut [AstFrame]) {
    if let Some(AstFrame::ListItem {
        blocks,
        pending_inline,
        ..
    }) = stack.last_mut()
        && !pending_inline.is_empty()
    {
        let taken = std::mem::take(pending_inline).finish();
        if !taken.is_empty() {
            blocks.push(MarkdownNode::Paragraph(taken));
        }
    }
}

fn push_node(stack: &mut [AstFrame], node: MarkdownNode) {
    for frame in stack.iter_mut().rev() {
        match frame {
            AstFrame::Document(nodes)
            | AstFrame::Blockquote(nodes)
            | AstFrame::ListItem { blocks: nodes, .. } => {
                nodes.push(node);
                return;
            }
            _ => {}
        }
    }
}

fn active_inline_builder(stack: &mut [AstFrame]) -> Option<&mut RichTextBuilder> {
    match stack.last_mut()? {
        AstFrame::Paragraph(b)
        | AstFrame::Heading { inline: b, .. }
        | AstFrame::ListItem {
            pending_inline: b, ..
        } => Some(b),
        AstFrame::Table { current_cell, .. } => current_cell.as_mut(),
        _ => None,
    }
}

fn push_inline_plain(
    stack: &mut [AstFrame],
    fragment: &str,
    style: InlineStyle,
    link_url: Option<&str>,
) {
    if let Some(builder) = active_inline_builder(stack) {
        builder.push(fragment, style, link_url);
    }
}

/// 明示的な `[label](url)` の外に現れる素の `https://` / `http://` / `file:///` URL を
/// 自動検出してクリック可能リンクスパンに変換する。
fn push_inline_with_autolinks(stack: &mut [AstFrame], text: &str, style: InlineStyle) {
    let Some(builder) = active_inline_builder(stack) else {
        return;
    };
    let mut cursor = 0usize;
    while cursor < text.len() {
        let rest = &text[cursor..];
        let Some((rel_start, scheme_len)) = find_next_bare_url_start(rest) else {
            builder.push(rest, style, None);
            return;
        };
        let url_start = cursor + rel_start;
        // 直前文字が ASCII 英数字や識別子記号なら URL 途中とみなして誤爆を避ける
        // （日本語助詞・漢字の直後に続く素の URL は自動リンクする）
        if let Some(prev) = text[..url_start].chars().next_back()
            && (prev.is_ascii_alphanumeric() || matches!(prev, '_' | '/' | '@'))
        {
            let advance = url_start + scheme_len;
            builder.push(&text[cursor..advance], style, None);
            cursor = advance;
            continue;
        }
        if url_start > cursor {
            builder.push(&text[cursor..url_start], style, None);
        }
        let url_end = scan_bare_url_end(text, url_start, scheme_len);
        if url_end > url_start + scheme_len {
            let url = &text[url_start..url_end];
            let link = (!matches!(classify_markdown_link(url), MarkdownLinkTarget::Unsupported))
                .then_some(url);
            builder.push(url, style, link);
            cursor = url_end;
        } else {
            let advance = url_start + scheme_len;
            builder.push(&text[url_start..advance], style, None);
            cursor = advance;
        }
    }
}

fn find_next_bare_url_start(s: &str) -> Option<(usize, usize)> {
    const SCHEMES: &[&str] = &["https://", "http://", "file:///"];
    let mut best: Option<(usize, usize)> = None;
    for &scheme in SCHEMES {
        if let Some(pos) = s.find(scheme) {
            match best {
                None => best = Some((pos, scheme.len())),
                Some((best_pos, _)) if pos < best_pos => best = Some((pos, scheme.len())),
                _ => {}
            }
        }
    }
    best
}

fn scan_bare_url_end(text: &str, start: usize, scheme_len: usize) -> usize {
    let slice = &text[start..];
    let mut end = slice.len();
    for (idx, ch) in slice.char_indices() {
        // 素の URL は印字可能 ASCII 文字のみ消費し、制御文字（ANSI 等）や日本語本文を巻き込まない
        if !ch.is_ascii_graphic() || matches!(ch, '<' | '>' | '"' | '`') {
            end = idx;
            break;
        }
    }
    let mut candidate = &slice[..end];
    // 末尾の句読点や対応しない閉じ括弧を剥がす（Wikipedia 等の均衡 `(...)` は保持）
    while let Some(last) = candidate.chars().next_back() {
        let should_trim = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' => true,
            ')' => {
                let opens = candidate.chars().filter(|&c| c == '(').count();
                let closes = candidate.chars().filter(|&c| c == ')').count();
                closes > opens
            }
            ']' => {
                let opens = candidate.chars().filter(|&c| c == '[').count();
                let closes = candidate.chars().filter(|&c| c == ']').count();
                closes > opens
            }
            _ => false,
        };
        if should_trim && candidate.len() > scheme_len {
            candidate = &candidate[..candidate.len() - last.len_utf8()];
        } else {
            break;
        }
    }
    start + candidate.len()
}

/// 本文中の素の `file:///` URL を、自動リンク化（[`push_inline_with_autolinks`]）と
/// 同じ境界規則で拾う。Chat のメディア棚が「本文でリンクになっているもの」と同じ集合を見るため。
#[must_use]
pub fn find_bare_file_urls(text: &str) -> Vec<&str> {
    const SCHEME: &str = "file:///";
    let mut out = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel) = text[cursor..].find(SCHEME) {
        let url_start = cursor + rel;
        let prev_blocks = text[..url_start]
            .chars()
            .next_back()
            .is_some_and(|prev| prev.is_ascii_alphanumeric() || matches!(prev, '_' | '/' | '@'));
        let url_end = scan_bare_url_end(text, url_start, SCHEME.len());
        if !prev_blocks && url_end > url_start + SCHEME.len() {
            out.push(&text[url_start..url_end]);
            cursor = url_end;
        } else {
            cursor = url_start + SCHEME.len();
        }
    }
    out
}

// ---------------------------------------------------------------------------
// MarkdownBuffer（ContentBuffer 実装）
// ---------------------------------------------------------------------------

/// `pulldown-cmark` GFM AST を保持し、GPUI 複数 `TextRun` で描画するバッファ。
#[derive(Debug, Clone, PartialEq)]
pub struct MarkdownBuffer {
    pub nodes: Vec<MarkdownNode>,
    pub base_font_size_px: f32,
    pub text_color: Option<Rgb>,
}

impl MarkdownBuffer {
    #[must_use]
    pub fn parse(src: &str) -> Self {
        Self {
            nodes: parse_markdown_ast(src),
            base_font_size_px: tokens::TYPOGRAPHY_SIZE_S,
            text_color: None,
        }
    }

    #[must_use]
    pub const fn with_font_size(mut self, size_px: f32) -> Self {
        self.base_font_size_px = size_px;
        self
    }

    #[must_use]
    pub const fn with_text_color(mut self, color: Rgb) -> Self {
        self.text_color = Some(color);
        self
    }
}

impl ContentBuffer for MarkdownBuffer {
    fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    fn render<V: 'static>(
        &self,
        ctx: &mut BufferRenderContext<'_, V>,
        cx: &mut Context<V>,
    ) -> AnyElement {
        if self.nodes.is_empty() {
            return div().into_any_element();
        }
        let base_color = self.text_color.map(to_hsla);
        render_node_list(&self.nodes, self.base_font_size_px, base_color, 0, ctx, cx)
    }
}

/// Markdown ブロックの共通コンテナ（親幅いっぱいに広がり、長い語でも親を突き抜けない）。
pub(crate) fn md_block(d: gpui::Div) -> gpui::Div {
    d.w_full().min_w_0()
}

/// 表のセル（均等配分で折り返し・長語はクリップ）。
pub(crate) fn md_table_cell(d: gpui::Div) -> gpui::Div {
    d.flex_1().min_w_0().overflow_x_hidden()
}

fn render_node_list<V: 'static>(
    nodes: &[MarkdownNode],
    base_font_size_px: f32,
    base_color: Option<Hsla>,
    list_depth: usize,
    ctx: &mut BufferRenderContext<'_, V>,
    cx: &mut Context<V>,
) -> AnyElement {
    let mut col = md_block(div())
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS));

    for (idx, node) in nodes.iter().enumerate() {
        let mut node_ctx = ctx.child_scope(&format!("b{idx}"));
        col = col.child(render_node(
            node,
            base_font_size_px,
            base_color,
            list_depth,
            &mut node_ctx,
            cx,
        ));
    }

    col.into_any_element()
}

fn render_node<V: 'static>(
    node: &MarkdownNode,
    base_font_size_px: f32,
    base_color: Option<Hsla>,
    list_depth: usize,
    ctx: &mut BufferRenderContext<'_, V>,
    cx: &mut Context<V>,
) -> AnyElement {
    let theme = ctx
        .window_id
        .map_or_else(|| cx.creo_theme(), |wid| cx.creo_theme_for_window_id(wid));
    let block_key = ctx.key_prefix.clone();

    match node {
        MarkdownNode::Heading { level, content } => {
            let size_px = match level {
                1 => tokens::TYPOGRAPHY_SIZE_XL,
                2 => tokens::TYPOGRAPHY_SIZE_L,
                3 => tokens::TYPOGRAPHY_SIZE_M,
                _ => base_font_size_px,
            };
            let refs = extract_memory_refs(content.plain_text());
            let entity = ctx.cache.get_or_sync_rich(
                &block_key,
                content,
                size_px,
                false,
                true,
                TextAlign::Left,
                base_color,
                ctx.on_link.clone(),
                cx,
            );
            let mut head_box = md_block(div())
                .pt(logical_px(tokens::SPACING_XS))
                .flex()
                .flex_col()
                .gap(logical_px(4.0))
                .child(entity);
            if !refs.is_empty() {
                head_box = head_box.child(render_memory_chips(&refs));
            }
            head_box.into_any_element()
        }
        MarkdownNode::Paragraph(content) => {
            let refs = extract_memory_refs(content.plain_text());
            let entity = ctx.cache.get_or_sync_rich(
                &block_key,
                content,
                base_font_size_px,
                false,
                false,
                TextAlign::Left,
                base_color,
                ctx.on_link.clone(),
                cx,
            );
            let mut para = md_block(div())
                .flex()
                .flex_col()
                .gap(logical_px(4.0))
                .child(entity);
            if !refs.is_empty() {
                para = para.child(render_memory_chips(&refs));
            }
            para.into_any_element()
        }
        MarkdownNode::List { start, items } => {
            let indent = list_indent_px(list_depth);
            let mut list_col = md_block(div())
                .pl(logical_px(indent))
                .flex()
                .flex_col()
                .gap(logical_px(4.0));

            for (li_idx, item) in items.iter().enumerate() {
                let marker = list_marker(*start, li_idx, list_depth, item.task);
                let marker_el = match marker {
                    ListMarker::Ordered(label) => div()
                        .flex_shrink_0()
                        .text_size(logical_px(base_font_size_px))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(label)),
                    ListMarker::Bullet(sym) => div()
                        .flex_shrink_0()
                        .text_size(logical_px(base_font_size_px))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(SharedString::from(sym)),
                    ListMarker::TaskChecked => div()
                        .flex_shrink_0()
                        .text_size(logical_px(base_font_size_px))
                        .text_color(readable_brand_text(&theme, theme.surface_surface))
                        .child("☑"),
                    ListMarker::TaskUnchecked => div()
                        .flex_shrink_0()
                        .text_size(logical_px(base_font_size_px))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child("☐"),
                };

                let mut item_ctx = ctx.child_scope(&format!("li{li_idx}"));
                let body_el = if item.blocks.is_empty() {
                    div().flex_1().min_w_0().into_any_element()
                } else {
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(render_node_list(
                            &item.blocks,
                            base_font_size_px,
                            base_color,
                            list_depth + 1,
                            &mut item_ctx,
                            cx,
                        ))
                        .into_any_element()
                };

                list_col = list_col.child(
                    md_block(div())
                        .flex()
                        .items_start()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(marker_el)
                        .child(body_el),
                );
            }
            list_col.into_any_element()
        }
        MarkdownNode::Blockquote(children) => {
            let quote_color = base_color.or_else(|| Some(to_hsla(theme.text_secondary)));
            let mut quote_ctx = ctx.child_scope("q");
            let inner = render_node_list(
                children,
                base_font_size_px,
                quote_color,
                list_depth,
                &mut quote_ctx,
                cx,
            );
            md_block(div())
                .pl(logical_px(tokens::SPACING_S))
                .py(logical_px(2.0))
                .border_l_2()
                .border_color(to_rgba(theme.brand_primary))
                .bg(to_rgba(theme.surface_bg_subtle))
                .rounded_r(logical_px(tokens::RADIUS_XS))
                .child(inner)
                .into_any_element()
        }
        MarkdownNode::Table {
            alignments,
            headers,
            rows,
        } => {
            let mut table = md_block(div())
                .flex()
                .flex_col()
                .rounded(logical_px(tokens::RADIUS_S))
                .border_1()
                .border_color(to_rgba(theme.surface_border))
                .overflow_hidden();

            let cell_color = base_color.or_else(|| Some(to_hsla(theme.text_primary)));
            if !headers.is_empty() {
                let mut head_row = md_block(div())
                    .flex()
                    .flex_row()
                    .bg(to_rgba(theme.surface_bg_emphasis))
                    .border_b_1()
                    .border_color(to_rgba(theme.surface_border));
                for (c_idx, cell) in headers.iter().enumerate() {
                    let align = alignments
                        .get(c_idx)
                        .copied()
                        .unwrap_or(TableAlignment::None)
                        .to_gpui();
                    let cell_key = format!("{block_key}:th{c_idx}");
                    let entity = ctx.cache.get_or_sync_rich(
                        &cell_key,
                        cell,
                        tokens::TYPOGRAPHY_SIZE_XS,
                        false,
                        true,
                        align,
                        cell_color,
                        ctx.on_link.clone(),
                        cx,
                    );
                    head_row = head_row.child(
                        md_table_cell(div())
                            .px(logical_px(tokens::SPACING_S))
                            .py(logical_px(tokens::SPACING_XS))
                            .child(entity),
                    );
                }
                let (top, bottom) = md_table_row_radii(true, rows.is_empty());
                table = table.child(
                    head_row
                        .rounded_t(logical_px(top))
                        .rounded_b(logical_px(bottom)),
                );
            }

            for (r_idx, row) in rows.iter().enumerate() {
                let row_bg = if r_idx % 2 == 1 {
                    to_rgba(theme.surface_bg_subtle)
                } else {
                    to_rgba(theme.surface_surface)
                };
                let mut body_row = md_block(div())
                    .flex()
                    .flex_row()
                    .bg(row_bg)
                    .border_b_1()
                    .border_color(to_rgba(theme.surface_border_subtle));
                for (c_idx, cell) in row.iter().enumerate() {
                    let align = alignments
                        .get(c_idx)
                        .copied()
                        .unwrap_or(TableAlignment::None)
                        .to_gpui();
                    let cell_key = format!("{block_key}:r{r_idx}:c{c_idx}");
                    let entity = ctx.cache.get_or_sync_rich(
                        &cell_key,
                        cell,
                        tokens::TYPOGRAPHY_SIZE_XS,
                        false,
                        false,
                        align,
                        cell_color,
                        ctx.on_link.clone(),
                        cx,
                    );
                    body_row = body_row.child(
                        md_table_cell(div())
                            .px(logical_px(tokens::SPACING_S))
                            .py(logical_px(tokens::SPACING_XS))
                            .child(entity),
                    );
                }
                let (top, bottom) =
                    md_table_row_radii(headers.is_empty() && r_idx == 0, r_idx + 1 == rows.len());
                let body_row = body_row
                    .rounded_t(logical_px(top))
                    .rounded_b(logical_px(bottom));
                table = table.child(body_row);
            }

            table.into_any_element()
        }
        MarkdownNode::CodeBlock { lang, code } => {
            let code_rich = RichText::plain(code.as_str());
            let code_entity = ctx.cache.get_or_sync_rich(
                &block_key,
                &code_rich,
                tokens::TYPOGRAPHY_SIZE_XS,
                true,
                false,
                TextAlign::Left,
                None,
                None,
                cx,
            );
            let is_copied = ctx.copied_key == Some(block_key.as_str());
            let lang_label = lang.clone().unwrap_or_else(|| "code".to_string());
            let copy_label = if is_copied { "Copied ✓" } else { "Copy" };
            let copy_code = code.clone();
            let copy_id = block_key.clone();
            let on_copy_cb = ctx.on_copy.clone();

            let header = md_block(div())
                .px(logical_px(tokens::SPACING_S))
                .py(logical_px(4.0))
                .bg(to_rgba(theme.surface_bg_emphasis))
                .rounded_t(logical_px(tokens::RADIUS_S - 1.0))
                .border_b_1()
                .border_color(to_rgba(theme.surface_border_subtle))
                .flex()
                .items_center()
                .justify_between()
                .gap(logical_px(tokens::SPACING_S))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_x_hidden()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(
                            div().flex_shrink_0().child(
                                CreoIcon::new(CreoIconName::File)
                                    .size(CreoIconSize::Xs)
                                    .rgb(theme.text_tertiary),
                            ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(to_rgba(theme.text_secondary))
                                .child(SharedString::from(lang_label)),
                        ),
                )
                .child(
                    div().flex_shrink_0().child(
                        CreoButton::new(
                            SharedString::from(format!("md-copy-{block_key}")),
                            SharedString::from(copy_label),
                        )
                        .variant(CreoButtonVariant::Ghost)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(
                            move |view, _ev, _win, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(copy_code.clone()));
                                if let Some(cb) = on_copy_cb.as_ref() {
                                    cb(view, copy_id.clone(), copy_code.clone(), cx);
                                }
                            },
                        )),
                    ),
                );

            CreoSurface::new()
                .elevation(SurfaceElevation::Subtle)
                .padding(SurfacePadding::None)
                .map_div(|d| md_block(d).flex().flex_col().overflow_hidden())
                .child(header)
                .child(
                    md_block(div())
                        .overflow_x_hidden()
                        .p(logical_px(tokens::SPACING_S))
                        .child(code_entity),
                )
                .into_any_element()
        }
        MarkdownNode::ThematicBreak => div()
            .w_full()
            .h(logical_px(1.0))
            .my(logical_px(tokens::SPACING_XS))
            .bg(to_rgba(theme.surface_border_subtle))
            .into_any_element(),
    }
}

fn render_memory_chips(refs: &[String]) -> AnyElement {
    let mut row = div()
        .min_w_0()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS));
    for r in refs {
        row = row.child(
            CreoPill::new(SharedString::from(format!("[[{r}]]")))
                .variant(CreoPillVariant::Brand)
                .size(CreoPillSize::S),
        );
    }
    row.into_any_element()
}

/// 表の行の地に付ける角丸 `(上, 下)`。表の枠は `RADIUS_S` だが、gpui の切り抜きは矩形なので、
/// 隅に接する行は枠の内縁の半径で自分の地を丸める。
fn md_table_row_radii(is_first: bool, is_last: bool) -> (f32, f32) {
    let inner = tokens::RADIUS_S - 1.0;
    let radius = |edge: bool| if edge { inner } else { 0.0 };
    (radius(is_first), radius(is_last))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_table_rows_touching_the_border_get_the_inner_radius() {
        let inner = tokens::RADIUS_S - 1.0;
        assert_eq!(md_table_row_radii(true, false), (inner, 0.0));
        assert_eq!(md_table_row_radii(false, false), (0.0, 0.0));
        assert_eq!(md_table_row_radii(false, true), (0.0, inner));
        assert_eq!(md_table_row_radii(true, true), (inner, inner));
    }

    #[test]
    fn loose_ordered_list_and_nested_children_preserve_numbering() {
        let md = "\
1. First item

2. Second item
   - Nested bullet A
   - Nested bullet B

3. Third item
   1. Inner ordered one
   2. Inner ordered two
";
        let nodes = parse_markdown_ast(md);
        assert_eq!(nodes.len(), 1, "loose ordered list must stay a single list");
        let MarkdownNode::List { start, items } = &nodes[0] else {
            panic!("expected List, got {:?}", nodes[0]);
        };
        assert_eq!(*start, Some(1));
        assert_eq!(items.len(), 3);

        // 番号が 1., 2., 3. と連番になる（1. にリセットされない）
        assert_eq!(
            list_marker(*start, 0, 0, None),
            ListMarker::Ordered("1.".into())
        );
        assert_eq!(
            list_marker(*start, 1, 0, None),
            ListMarker::Ordered("2.".into())
        );
        assert_eq!(
            list_marker(*start, 2, 0, None),
            ListMarker::Ordered("3.".into())
        );

        // 2 番目の項目配下にネストした箇条書きがある
        assert_eq!(items[1].blocks.len(), 2);
        let MarkdownNode::List {
            start: nested_start,
            items: nested_items,
        } = &items[1].blocks[1]
        else {
            panic!("expected nested bullet list");
        };
        assert_eq!(*nested_start, None);
        assert_eq!(nested_items.len(), 2);

        // 3 番目の項目配下にネストした順序付きリストがある
        assert_eq!(items[2].blocks.len(), 2);
        let MarkdownNode::List {
            start: inner_start,
            items: inner_items,
        } = &items[2].blocks[1]
        else {
            panic!("expected nested ordered list");
        };
        assert_eq!(*inner_start, Some(1));
        assert_eq!(inner_items.len(), 2);
    }

    #[test]
    fn interrupted_ordered_list_honors_explicit_start_number() {
        let md = "\
1. Step one

Standalone explanation paragraph.

2. Step two

Another interruption.

5. Jump to five
6. Six
";
        let nodes = parse_markdown_ast(md);
        assert_eq!(nodes.len(), 5);
        assert!(matches!(
            &nodes[0],
            MarkdownNode::List { start: Some(1), items } if items.len() == 1
        ));
        assert!(matches!(&nodes[1], MarkdownNode::Paragraph(_)));
        assert!(matches!(
            &nodes[2],
            MarkdownNode::List { start: Some(2), items } if items.len() == 1
        ));
        assert!(matches!(&nodes[3], MarkdownNode::Paragraph(_)));
        assert!(matches!(
            &nodes[4],
            MarkdownNode::List { start: Some(5), items } if items.len() == 2
        ));
        assert_eq!(
            list_marker(Some(5), 1, 0, None),
            ListMarker::Ordered("6.".into())
        );
    }

    #[test]
    fn parses_nested_blockquote_with_list_and_code_and_mixed_link_styles() {
        let md = "\
> Quote intro with [**bold** `code`](https://example.com/path)
>
> - Quoted item A
> - Quoted item B
>
> ```rs
> let x = 1;
> ```
";
        let nodes = parse_markdown_ast(md);
        assert_eq!(nodes.len(), 1);
        let MarkdownNode::Blockquote(children) = &nodes[0] else {
            panic!("expected blockquote");
        };
        assert_eq!(children.len(), 3);
        let MarkdownNode::Paragraph(p) = &children[0] else {
            panic!("expected paragraph in blockquote");
        };
        assert_eq!(p.links.len(), 1);
        assert_eq!(p.links[0].url, "https://example.com/path");
        assert_eq!(&p.text[p.links[0].range.clone()], "bold code");
        assert!(p.spans.iter().any(|s| s.style.bold && s.style.is_link));
        assert!(p.spans.iter().any(|s| s.style.code && s.style.is_link));
        assert!(
            matches!(&children[1], MarkdownNode::List { start: None, items } if items.len() == 2)
        );
        assert!(matches!(
            &children[2],
            MarkdownNode::CodeBlock { lang: Some(l), code } if l == "rs" && code == "let x = 1;"
        ));
    }

    #[test]
    fn multi_level_nested_bullets_cycle_markers_and_indent() {
        let md = "\
- Level 0
  - Level 1
    - Level 2
      - Level 3
";
        let nodes = parse_markdown_ast(md);
        assert_eq!(nodes.len(), 1);
        let MarkdownNode::List { start: None, items } = &nodes[0] else {
            panic!("expected level 0 list");
        };
        assert_eq!(items[0].blocks.len(), 2);
        let MarkdownNode::List { items: l1, .. } = &items[0].blocks[1] else {
            panic!("expected level 1 list");
        };
        let MarkdownNode::List { items: l2, .. } = &l1[0].blocks[1] else {
            panic!("expected level 2 list");
        };
        let MarkdownNode::List { items: l3, .. } = &l2[0].blocks[1] else {
            panic!("expected level 3 list");
        };
        assert_eq!(l3.len(), 1);

        assert_eq!(list_marker(None, 0, 0, None), ListMarker::Bullet("•"));
        assert_eq!(list_marker(None, 0, 1, None), ListMarker::Bullet("◦"));
        assert_eq!(list_marker(None, 0, 2, None), ListMarker::Bullet("▪"));
        assert_eq!(list_marker(None, 0, 3, None), ListMarker::Bullet("•"));
        assert!(list_indent_px(0) > 0.0);
        assert!(list_indent_px(3) > 0.0);
        assert_eq!(list_indent_px(9), 0.0);
    }

    #[test]
    fn parses_task_lists_with_checked_and_unchecked_states() {
        let md = "\
- [ ] Todo item
- [x] Done item
  - [ ] Nested todo
";
        let nodes = parse_markdown_ast(md);
        let MarkdownNode::List { items, .. } = &nodes[0] else {
            panic!("expected task list");
        };
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].task, Some(false));
        assert_eq!(items[1].task, Some(true));
        assert_eq!(
            list_marker(None, 0, 0, items[0].task),
            ListMarker::TaskUnchecked
        );
        assert_eq!(
            list_marker(None, 1, 0, items[1].task),
            ListMarker::TaskChecked
        );

        let MarkdownNode::List { items: nested, .. } = &items[1].blocks[1] else {
            panic!("expected nested task list");
        };
        assert_eq!(nested[0].task, Some(false));
    }

    #[test]
    fn parses_inline_gfm_runs_links_and_bare_autolinks() {
        let md = "Normal **bold** *italic* ~~gone~~ `code()` [docs](https://example.com) and [file](file:///tmp/a.rs#L10) plus https://rust-lang.org/.";
        let nodes = parse_markdown_ast(md);
        let MarkdownNode::Paragraph(rich) = &nodes[0] else {
            panic!("expected paragraph");
        };
        assert_eq!(
            rich.text,
            "Normal bold italic gone code() docs and file plus https://rust-lang.org/."
        );
        assert!(
            rich.spans
                .iter()
                .any(|s| s.style.bold && &rich.text[s.range.clone()] == "bold")
        );
        assert!(
            rich.spans
                .iter()
                .any(|s| s.style.italic && &rich.text[s.range.clone()] == "italic")
        );
        assert!(
            rich.spans
                .iter()
                .any(|s| s.style.strikethrough && &rich.text[s.range.clone()] == "gone")
        );
        assert!(
            rich.spans
                .iter()
                .any(|s| s.style.code && &rich.text[s.range.clone()] == "code()")
        );

        assert_eq!(rich.links.len(), 3);
        assert_eq!(rich.links[0].url, "https://example.com");
        assert_eq!(&rich.text[rich.links[0].range.clone()], "docs");
        assert_eq!(rich.links[1].url, "file:///tmp/a.rs#L10");
        assert_eq!(&rich.text[rich.links[1].range.clone()], "file");
        assert_eq!(rich.links[2].url, "https://rust-lang.org/");
        assert_eq!(
            &rich.text[rich.links[2].range.clone()],
            "https://rust-lang.org/"
        );
    }

    #[test]
    fn bare_autolinks_work_inside_japanese_prose_without_absorbing_trailing_text() {
        let md = "詳細はhttps://example.com/docsを参照してください。";
        let nodes = parse_markdown_ast(md);
        let MarkdownNode::Paragraph(rich) = &nodes[0] else {
            panic!("expected paragraph");
        };
        assert_eq!(rich.links.len(), 1);
        assert_eq!(rich.links[0].url, "https://example.com/docs");
        assert_eq!(
            &rich.text[rich.links[0].range.clone()],
            "https://example.com/docs"
        );
    }

    #[test]
    fn html_block_inside_tight_list_item_flushes_preceding_text() {
        let md = "- intro\n  <div>\n  line\n  </div>\n";
        let nodes = parse_markdown_ast(md);
        let MarkdownNode::List { items, .. } = &nodes[0] else {
            panic!("expected list");
        };
        assert_eq!(items.len(), 1);
        assert!(
            items[0].blocks.len() >= 2,
            "HTML block must not concatenate onto preceding inline text: {:?}",
            items[0].blocks
        );
        assert!(matches!(
            &items[0].blocks[0],
            MarkdownNode::Paragraph(p) if p.text == "intro"
        ));
    }

    #[test]
    fn bare_autolinks_survive_pulldown_delimiter_characters_via_text_merge_stream() {
        let md = "\
Home https://example.com/~alice/docs \
and file:///Users/mako/repo/src/_internal.rs \
and file:///Users/mako/app/routes/[id]/page.tsx \
and https://example.com/a?x=1&amp;y=2 \
and foo _https://ignored.example/nope.";
        let nodes = parse_markdown_ast(md);
        let MarkdownNode::Paragraph(rich) = &nodes[0] else {
            panic!("expected paragraph");
        };
        let urls: Vec<&str> = rich.links.iter().map(|l| l.url.as_str()).collect();
        assert_eq!(
            urls,
            vec![
                "https://example.com/~alice/docs",
                "file:///Users/mako/repo/src/_internal.rs",
                "file:///Users/mako/app/routes/[id]/page.tsx",
                "https://example.com/a?x=1&y=2",
            ]
        );
    }

    #[test]
    fn bare_autolinks_stop_before_control_chars_and_reject_unsupported_urls() {
        let md = "See https://example.com\x1b[0m and bad file:////evil.example/share/foo \
                  file:///%00bad.rs file:///%2fevil/share file:///%5c%5cevil%5cshare https:///bad";
        let nodes = parse_markdown_ast(md);
        let MarkdownNode::Paragraph(rich) = &nodes[0] else {
            panic!("expected paragraph");
        };
        assert_eq!(rich.links.len(), 1);
        assert_eq!(rich.links[0].url, "https://example.com");
        assert_eq!(
            &rich.text[rich.links[0].range.clone()],
            "https://example.com"
        );
        // 拒否された裸 URL にリンク装飾（is_link）が付かないこと
        let link_spans: Vec<&str> = rich
            .spans
            .iter()
            .filter(|s| s.style.is_link)
            .map(|s| &rich.text[s.range.clone()])
            .collect();
        assert_eq!(link_spans, vec!["https://example.com"]);
    }

    #[test]
    fn unsupported_or_empty_markdown_links_do_not_get_clickable_styling() {
        let md = "Skip [bad](javascript:alert(1)) and [empty]().";
        let nodes = parse_markdown_ast(md);
        let MarkdownNode::Paragraph(rich) = &nodes[0] else {
            panic!("expected paragraph");
        };
        assert_eq!(rich.text, "Skip bad and empty.");
        assert!(rich.links.is_empty());
        assert!(rich.spans.iter().all(|s| !s.style.is_link));
    }

    #[test]
    fn inline_code_does_not_autolink_bare_urls() {
        let md = "Run `https://example.com` literally.";
        let nodes = parse_markdown_ast(md);
        let MarkdownNode::Paragraph(rich) = &nodes[0] else {
            panic!("expected paragraph");
        };
        assert!(rich.links.is_empty());
        assert!(
            rich.spans
                .iter()
                .any(|s| s.style.code && &rich.text[s.range.clone()] == "https://example.com")
        );
    }

    #[test]
    fn parses_gfm_table_with_alignments_and_inline_styles() {
        let md = "\
| Name | Value | Notes |
| :--- | :---: | ---: |
| **Chat** | `ok` | [link](https://a.test) |
| Board | ~~old~~ | ready |
";
        let nodes = parse_markdown_ast(md);
        let MarkdownNode::Table {
            alignments,
            headers,
            rows,
        } = &nodes[0]
        else {
            panic!("expected table");
        };
        assert_eq!(
            alignments,
            &vec![
                TableAlignment::Left,
                TableAlignment::Center,
                TableAlignment::Right
            ]
        );
        assert_eq!(headers.len(), 3);
        assert_eq!(headers[0].text, "Name");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][0].text, "Chat");
        assert!(rows[0][0].spans.iter().any(|s| s.style.bold));
        assert!(rows[0][1].spans.iter().any(|s| s.style.code));
        assert_eq!(rows[0][2].links[0].url, "https://a.test");
        assert!(rows[1][1].spans.iter().any(|s| s.style.strikethrough));
    }

    #[test]
    fn handles_streaming_unclosed_code_fence_and_memory_refs() {
        let md = "See [[mem-1]] and [[mem-2]] and [[mem-1]]:\n```rust\nfn main() {}";
        let nodes = parse_markdown_ast(md);
        assert_eq!(nodes.len(), 2);
        let MarkdownNode::Paragraph(p) = &nodes[0] else {
            panic!("expected paragraph");
        };
        assert_eq!(
            extract_memory_refs(p.plain_text()),
            vec!["mem-1".to_string(), "mem-2".to_string()]
        );
        assert_eq!(
            nodes[1],
            MarkdownNode::CodeBlock {
                lang: Some("rust".into()),
                code: "fn main() {}".into(),
            }
        );
    }
}
