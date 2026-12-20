//! GPUI 複数 [`TextRun`] + `creo_ui_gpui::SelectableBuffer` によるリッチテキスト描画。
//!
//! 1 段落・1 見出し・1 リスト項目・1 表セルを単一の [`RichSelectableText`] エンティティで
//! 描画するため、`**bold**` / `*italic*` / `~~strike~~` / `` `code` `` / リンクが混在しても
//! ドラッグ範囲選択と `Cmd+C` / `Ctrl+C` コピーが途切れない。

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use creo_ui_gpui::{
    CreoAppThemeExt, CreoSelectableText, CreoTheme, FontPlatform, SelectableBuffer,
    build_mono_font_for_platform, logical_px, readable_brand_text, resolve_ui_font_with_style,
    to_hsla, tokens,
};
use gpui::{
    App, AppContext, AvailableSpace, Bounds, ClipboardItem, Context, CursorStyle, Element,
    ElementId, Entity, FocusHandle, Focusable, Font, FontStyle, FontWeight, GlobalElementId, Hsla,
    InteractiveElement, IntoElement, KeyBinding, LayoutId, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render, SharedString,
    StatefulInteractiveElement, StrikethroughStyle, Style, Styled, TextAlign, TextRun,
    UnderlineStyle, Window, WrappedLine, actions, div, point, px, relative, size,
};

use super::LinkClickHandler;
use crate::ui::code_highlight::TokenKind;

/// [`RichSelectableText`] のキーコンテキスト名。
pub const RICH_TEXT_KEY_CONTEXT: &str = "VpRichSelectableText";

actions!(vp_rich_selectable_text, [Copy, SelectAll]);

/// [`RichSelectableText`] 用のコピー / 全選択キーバインドを登録する。
pub fn bind_rich_text_keys(cx: &mut App) {
    cx.bind_keys([
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-c", Copy, Some(RICH_TEXT_KEY_CONTEXT)),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-a", SelectAll, Some(RICH_TEXT_KEY_CONTEXT)),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-c", Copy, Some(RICH_TEXT_KEY_CONTEXT)),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-a", SelectAll, Some(RICH_TEXT_KEY_CONTEXT)),
    ]);
}

/// インラインテキストのスタイル属性（直交フラグで重ね合わせ可能）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct InlineStyle {
    pub bold: bool,
    pub italic: bool,
    pub strikethrough: bool,
    pub code: bool,
    pub is_link: bool,
    /// シンタックスハイライトのトークン種別（`code_highlight::TokenKind as u8`、0 = なし）。
    pub token: u8,
}

/// `RichText.text` 上のバイト範囲に対応するスタイルスパン。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RichSpan {
    pub range: Range<usize>,
    pub style: InlineStyle,
}

/// `RichText.text` 上のクリック可能リンク範囲。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkSpan {
    pub range: Range<usize>,
    pub url: String,
}

/// プレーン文字列 + 非重複スタイルスパン + クリック可能リンク範囲。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RichText {
    pub text: String,
    pub spans: Vec<RichSpan>,
    pub links: Vec<LinkSpan>,
}

impl RichText {
    #[must_use]
    pub fn plain(text: impl Into<String>) -> Self {
        let text = text.into();
        let spans = if text.is_empty() {
            Vec::new()
        } else {
            vec![RichSpan {
                range: 0..text.len(),
                style: InlineStyle::default(),
            }]
        };
        Self {
            text,
            spans,
            links: Vec::new(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    #[must_use]
    pub fn plain_text(&self) -> &str {
        &self.text
    }

    /// バイトオフセットがリンク範囲内なら対象 URL を返す（終端は含まない）。
    #[must_use]
    pub fn link_at(&self, byte_offset: usize) -> Option<&str> {
        self.links
            .iter()
            .find(|link| link.range.start <= byte_offset && byte_offset < link.range.end)
            .map(|link| link.url.as_str())
    }
}

/// [`RichText`] をインクリメンタルに組み立てるビルダー。
///
/// 隣接する同一スタイル・同一 URL スパンを自動で結合し、
/// バイト範囲の不変条件（UTF-8 文字境界・単調増加・非空）を保証する。
#[derive(Debug, Default)]
pub struct RichTextBuilder {
    text: String,
    spans: Vec<RichSpan>,
    links: Vec<LinkSpan>,
}

impl RichTextBuilder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn push(&mut self, fragment: &str, style: InlineStyle, link_url: Option<&str>) {
        if fragment.is_empty() {
            return;
        }
        let start = self.text.len();
        self.text.push_str(fragment);
        let end = self.text.len();

        let effective_style = InlineStyle {
            is_link: style.is_link || link_url.is_some(),
            ..style
        };

        if let Some(last) = self.spans.last_mut()
            && last.range.end == start
            && last.style == effective_style
        {
            last.range.end = end;
        } else {
            self.spans.push(RichSpan {
                range: start..end,
                style: effective_style,
            });
        }

        if let Some(url) = link_url
            && !url.is_empty()
        {
            if let Some(last_link) = self.links.last_mut()
                && last_link.range.end == start
                && last_link.url == url
            {
                last_link.range.end = end;
            } else {
                self.links.push(LinkSpan {
                    range: start..end,
                    url: url.to_string(),
                });
            }
        }
    }

    /// 末尾の空白（スペース・タブ）を削って [`RichText`] を確定させる（`spans` / `links` の終端も同期して詰める）。
    #[must_use]
    pub fn finish(mut self) -> RichText {
        let trimmed_len = self.text.trim_end_matches([' ', '\t']).len();
        self.text.truncate(trimmed_len);
        self.spans.retain_mut(|span| {
            span.range.end = span.range.end.min(trimmed_len);
            span.range.start < span.range.end
        });
        self.links.retain_mut(|link| {
            link.range.end = link.range.end.min(trimmed_len);
            link.range.start < link.range.end
        });
        RichText {
            text: self.text,
            spans: self.spans,
            links: self.links,
        }
    }
}

/// [`compose_text_runs`] に渡す描画スタイルパレット。
#[derive(Debug, Clone)]
pub struct RichRunPalette {
    pub ui_font: Font,
    pub mono_font: Font,
    pub base_bold: bool,
    pub base_monospace: bool,
    pub base_color: Hsla,
    pub link_color: Hsla,
    pub code_bg: Hsla,
    pub selection_bg: Hsla,
    /// `InlineStyle::token` で引くトークン色（index 0 は未使用）。
    pub token_colors: [Hsla; TokenKind::COUNT],
}

/// ファイル本文 + ハイライトスパンから、本文を一切変えない [`RichText`] を組み立てる（pure）。
///
/// `highlights` は昇順・非重複・UTF-8 境界上（`code_highlight` の不変条件）。隙間は `Plain`。
/// `RichTextBuilder::finish` のような末尾空白の削除はしない（Copy 結果と選択範囲を原文と一致させる）。
#[must_use]
pub fn rich_text_from_highlights(text: &str, highlights: &[(Range<usize>, TokenKind)]) -> RichText {
    let mut spans: Vec<RichSpan> = Vec::with_capacity(highlights.len() * 2 + 1);
    let mut cursor = 0usize;
    let mut push = |range: Range<usize>, token: u8| {
        if range.start >= range.end {
            return;
        }
        let style = InlineStyle {
            token,
            ..Default::default()
        };
        if let Some(last) = spans.last_mut()
            && last.range.end == range.start
            && last.style == style
        {
            last.range.end = range.end;
        } else {
            spans.push(RichSpan { range, style });
        }
    };
    for (range, kind) in highlights {
        let start = range.start.max(cursor).min(text.len());
        let end = range.end.min(text.len());
        if start >= end || !text.is_char_boundary(start) || !text.is_char_boundary(end) {
            continue;
        }
        push(cursor..start, 0);
        push(start..end, *kind as u8);
        cursor = end;
    }
    push(cursor..text.len(), 0);
    RichText {
        text: text.to_string(),
        spans,
        links: Vec::new(),
    }
}

/// `TokenKind` → `CreoTheme` の色（pure calculation）。ハードコード色を使わず、
/// ライト／ダーク両テーマで読めるよう `*_text` 系のセマンティックトークンを使う。
#[must_use]
pub fn syntax_token_color(kind: TokenKind, theme: &CreoTheme) -> Hsla {
    match kind {
        TokenKind::Plain => to_hsla(theme.text_primary),
        TokenKind::Comment => to_hsla(theme.text_tertiary),
        TokenKind::Keyword => Hsla::from(readable_brand_text(theme, theme.surface_surface)),
        TokenKind::TypeOrNode => to_hsla(theme.semantic_info_text),
        TokenKind::AttributeKey => to_hsla(theme.text_secondary),
        TokenKind::String => to_hsla(theme.semantic_success_text),
        TokenKind::NumberOrLiteral | TokenKind::MacroOrTag => to_hsla(theme.semantic_warning_text),
        TokenKind::Punctuation => to_hsla(theme.text_secondary),
    }
}

#[inline]
#[must_use]
fn floor_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// `RichText` と `selected_range` から GPUI の `Vec<TextRun>` を合成する純粋計算。
///
/// 不変条件:
/// - `rich.text.is_empty()` なら空 `Vec` を返す。
/// - 非空なら `runs.iter().all(|r| r.len > 0)` かつ `runs.iter().map(|r| r.len).sum::<usize>() == rich.text.len()`。
/// - すべての分割点は `rich.text` の有効な UTF-8 文字境界上にある。
#[must_use]
pub fn compose_text_runs(
    rich: &RichText,
    selected_range: Range<usize>,
    palette: &RichRunPalette,
) -> Vec<TextRun> {
    let text_len = rich.text.len();
    if text_len == 0 {
        return Vec::new();
    }

    let sel_start = floor_char_boundary(&rich.text, selected_range.start);
    let sel_end = floor_char_boundary(&rich.text, selected_range.end);
    let has_selection = sel_start < sel_end;

    let mut cuts = Vec::with_capacity(rich.spans.len() * 2 + 4);
    cuts.push(0);
    cuts.push(text_len);
    for span in &rich.spans {
        let a = floor_char_boundary(&rich.text, span.range.start);
        let b = floor_char_boundary(&rich.text, span.range.end);
        if a < b {
            cuts.push(a);
            cuts.push(b);
        }
    }
    if has_selection {
        cuts.push(sel_start);
        cuts.push(sel_end);
    }
    cuts.sort_unstable();
    cuts.dedup();

    let mut runs = Vec::with_capacity(cuts.len().saturating_sub(1));
    let mut span_cursor = 0usize;
    for pair in cuts.windows(2) {
        let a = pair[0];
        let b = pair[1];
        if a >= b {
            continue;
        }
        while span_cursor < rich.spans.len() && rich.spans[span_cursor].range.end <= a {
            span_cursor += 1;
        }
        let style = rich
            .spans
            .get(span_cursor)
            .filter(|s| s.range.start <= a && b <= s.range.end)
            .map(|s| s.style)
            .unwrap_or_default();

        let in_selection = has_selection && a >= sel_start && b <= sel_end;

        let mut font = if palette.base_monospace || style.code {
            palette.mono_font.clone()
        } else {
            palette.ui_font.clone()
        };
        if palette.base_bold || style.bold {
            font.weight = FontWeight::BOLD;
        }
        if style.italic {
            font.style = FontStyle::Italic;
        }

        let color = if style.is_link {
            palette.link_color
        } else if style.token != 0 {
            palette
                .token_colors
                .get(style.token as usize)
                .copied()
                .unwrap_or(palette.base_color)
        } else {
            palette.base_color
        };
        if style.token == TokenKind::AttributeKey as u8 {
            font.weight = FontWeight::MEDIUM;
        }

        let background_color = if in_selection {
            Some(palette.selection_bg)
        } else if style.code {
            Some(palette.code_bg)
        } else {
            None
        };

        let underline = style.is_link.then_some(UnderlineStyle {
            thickness: logical_px(1.0),
            color: Some(palette.link_color),
            wavy: false,
        });

        let strikethrough = style.strikethrough.then_some(StrikethroughStyle {
            thickness: logical_px(1.0),
            color: Some(color),
        });

        runs.push(TextRun {
            len: b - a,
            font,
            color,
            background_color,
            underline,
            strikethrough,
        });
    }

    runs
}

#[must_use]
fn paragraph_byte_ranges(text: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut start = 0;
    for part in text.split('\n') {
        let end = start + part.len();
        ranges.push(start..end);
        start = end + 1;
    }
    ranges
}

struct ShapedParagraph {
    line: WrappedLine,
    byte_range: Range<usize>,
    y_offset: Pixels,
    height: Pixels,
}

/// GPUI `WrappedLine::paint` が適用する水平揃えシフト量（`gpui::line::aligned_origin_x` と一致）。
#[must_use]
pub(crate) fn aligned_x_offset(
    align: TextAlign,
    align_width: Pixels,
    line_width: Pixels,
) -> Pixels {
    match align {
        TextAlign::Left => px(0.0),
        TextAlign::Center => (align_width - line_width) * 0.5,
        TextAlign::Right => align_width - line_width,
    }
}

/// 折り返し行 `wrapped_line_ix` の描画幅を `WrappedLine` のレイアウトから取得する。
#[must_use]
fn wrapped_subline_width(line: &WrappedLine, wrapped_line_ix: usize) -> Pixels {
    let layout = &line.unwrapped_layout;
    let boundaries = &line.wrap_boundaries;
    let visual_count = boundaries.len() + 1;
    let ix = wrapped_line_ix.min(visual_count - 1);
    let start_x = if ix == 0 {
        px(0.0)
    } else {
        let b = boundaries[ix - 1];
        layout.runs[b.run_ix].glyphs[b.glyph_ix].position.x
    };
    let end_x = if ix < boundaries.len() {
        let b = boundaries[ix];
        layout.runs[b.run_ix].glyphs[b.glyph_ix].position.x
    } else {
        layout.width
    };
    (end_x - start_x).max(px(0.0))
}

#[must_use]
fn unalign_para_point(
    local_x: Pixels,
    para_y: Pixels,
    line: &WrappedLine,
    line_height: Pixels,
    align: TextAlign,
    align_width: Pixels,
) -> Point<Pixels> {
    if align == TextAlign::Left || line_height <= px(0.0) {
        return point(local_x, para_y);
    }
    let wrapped_line_ix = (f32::from(para_y) / f32::from(line_height))
        .floor()
        .max(0.0) as usize;
    let line_width = wrapped_subline_width(line, wrapped_line_ix);
    let offset = aligned_x_offset(align, align_width, line_width);
    point(local_x - offset, para_y)
}

fn hit_test_paragraphs_closest(
    local_pt: Point<Pixels>,
    paragraphs: &[ShapedParagraph],
    line_height: Pixels,
    align: TextAlign,
    align_width: Pixels,
    total_len: usize,
) -> usize {
    if total_len == 0 || paragraphs.is_empty() || local_pt.y < px(0.0) {
        return 0;
    }
    for para in paragraphs {
        if local_pt.y < para.y_offset + para.height {
            if para.line.len() == 0 {
                return para.byte_range.start;
            }
            let para_y = (local_pt.y - para.y_offset).max(px(0.0));
            let para_pt = unalign_para_point(
                local_pt.x,
                para_y,
                &para.line,
                line_height,
                align,
                align_width,
            );
            let rel_idx = match para.line.closest_index_for_position(para_pt, line_height) {
                Ok(i) | Err(i) => i,
            };
            return para.byte_range.start + rel_idx.min(para.line.len());
        }
    }
    total_len
}

fn hit_test_paragraphs_exact(
    local_pt: Point<Pixels>,
    paragraphs: &[ShapedParagraph],
    line_height: Pixels,
    align: TextAlign,
    align_width: Pixels,
) -> Option<usize> {
    if local_pt.y < px(0.0) || local_pt.x < px(0.0) {
        return None;
    }
    for para in paragraphs {
        if local_pt.y < para.y_offset + para.height {
            if para.line.len() == 0 {
                return None;
            }
            let para_y = (local_pt.y - para.y_offset).max(px(0.0));
            let para_pt = unalign_para_point(
                local_pt.x,
                para_y,
                &para.line,
                line_height,
                align,
                align_width,
            );
            if para_pt.x < px(0.0) {
                return None;
            }
            let rel_idx = para.line.index_for_position(para_pt, line_height).ok()?;
            return Some(para.byte_range.start + rel_idx.min(para.line.len()));
        }
    }
    None
}

/// 複数 [`TextRun`]・リンククリック・ドラッグ範囲選択・`Cmd+C` コピーを備えた GPUI テキストエンティティ。
pub struct RichSelectableText {
    focus_handle: FocusHandle,
    buffer: SelectableBuffer,
    rich: RichText,
    font_size_px: f32,
    monospace: bool,
    bold: bool,
    text_align: TextAlign,
    text_color: Option<Hsla>,
    on_link: Option<LinkClickHandler>,
    pressed_link: Option<String>,
    hovering_link: bool,
    last_paragraphs: Vec<ShapedParagraph>,
    last_bounds: Option<Bounds<Pixels>>,
    last_line_height: Pixels,
}

impl RichSelectableText {
    pub fn new(rich: RichText, font_size_px: f32, cx: &mut Context<Self>) -> Self {
        let buffer = SelectableBuffer::new(rich.text.clone());
        Self {
            focus_handle: cx.focus_handle(),
            buffer,
            rich,
            font_size_px,
            monospace: false,
            bold: false,
            text_align: TextAlign::Left,
            text_color: None,
            on_link: None,
            pressed_link: None,
            hovering_link: false,
            last_paragraphs: Vec::new(),
            last_bounds: None,
            last_line_height: logical_px(font_size_px * tokens::TYPOGRAPHY_LINE_HEIGHT_NORMAL),
        }
    }

    /// テキスト・スパン・描画設定を同期する。テキスト変更時もストリーミング追記なら選択範囲を維持する。
    #[allow(clippy::too_many_arguments)]
    pub fn sync(
        &mut self,
        rich: &RichText,
        font_size_px: f32,
        monospace: bool,
        bold: bool,
        text_align: TextAlign,
        text_color: Option<Hsla>,
        on_link: Option<LinkClickHandler>,
        cx: &mut Context<Self>,
    ) {
        self.on_link = on_link;
        let style_changed = (self.font_size_px - font_size_px).abs() > f32::EPSILON
            || self.monospace != monospace
            || self.bold != bold
            || self.text_align != text_align
            || self.text_color != text_color;
        let content_changed = self.rich != *rich;
        let mut hover_cleared = false;

        if content_changed {
            self.buffer.set_content(rich.text.clone());
            self.rich = rich.clone();
            self.last_paragraphs.clear();
            self.pressed_link = None;
            if self.rich.links.is_empty() && self.hovering_link {
                self.hovering_link = false;
                hover_cleared = true;
            }
        }
        if self.on_link.is_none() && self.hovering_link {
            self.hovering_link = false;
            hover_cleared = true;
        }
        if style_changed {
            self.font_size_px = font_size_px;
            self.monospace = monospace;
            self.bold = bold;
            self.text_align = text_align;
            self.text_color = text_color;
        }
        if content_changed || style_changed || hover_cleared {
            cx.notify();
        }
    }

    #[must_use]
    pub fn text(&self) -> &str {
        &self.buffer.content
    }

    #[must_use]
    pub fn selected_text(&self) -> &str {
        self.buffer.selected_text()
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        let selected = self.buffer.selected_text();
        if !selected.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(selected.to_owned()));
        }
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.buffer.select_all();
        cx.notify();
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        let Some(bounds) = self.last_bounds else {
            return 0;
        };
        let local_pt = point(position.x - bounds.left(), position.y - bounds.top());
        hit_test_paragraphs_closest(
            local_pt,
            &self.last_paragraphs,
            self.last_line_height,
            self.text_align,
            bounds.size.width,
            self.buffer.content.len(),
        )
    }

    fn link_at_mouse_position(&self, position: Point<Pixels>) -> Option<&str> {
        if self.rich.links.is_empty() || self.on_link.is_none() {
            return None;
        }
        let bounds = self.last_bounds?;
        if !bounds.contains(&position) {
            return None;
        }
        let local_pt = point(position.x - bounds.left(), position.y - bounds.top());
        let exact_idx = hit_test_paragraphs_exact(
            local_pt,
            &self.last_paragraphs,
            self.last_line_height,
            self.text_align,
            bounds.size.width,
        )?;
        self.rich.link_at(exact_idx)
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        let idx = self.index_for_mouse_position(event.position);
        self.pressed_link = if event.click_count == 1 && !event.modifiers.shift {
            self.link_at_mouse_position(event.position)
                .map(str::to_string)
        } else {
            None
        };

        if event.click_count >= 3 {
            self.buffer.select_all();
        } else if event.click_count == 2 {
            self.buffer.select_word_at(idx);
        } else {
            self.buffer.start_selection(idx, event.modifiers.shift);
        }
        cx.notify();
    }

    fn on_mouse_up(&mut self, event: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.end_selection();
        if let Some(pressed_url) = self.pressed_link.take()
            && self.buffer.selected_range.is_empty()
            && self.link_at_mouse_position(event.position) == Some(pressed_url.as_str())
            && let Some(on_link) = self.on_link.clone()
        {
            on_link(&pressed_url, window, cx);
        }
    }

    fn on_mouse_up_out(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.buffer.end_selection();
        self.pressed_link = None;
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.buffer.is_selecting {
            let idx = self.index_for_mouse_position(event.position);
            self.buffer.update_selection(idx);
            if !self.buffer.selected_range.is_empty() {
                self.pressed_link = None;
                self.hovering_link = false;
            }
            cx.notify();
        } else {
            let over_link = self.on_link.is_some()
                && !self.rich.links.is_empty()
                && self.link_at_mouse_position(event.position).is_some();
            if over_link != self.hovering_link {
                self.hovering_link = over_link;
                cx.notify();
            }
        }
    }

    fn on_hover(&mut self, &hovered: &bool, _: &mut Window, cx: &mut Context<Self>) {
        if !hovered && self.hovering_link {
            self.hovering_link = false;
            cx.notify();
        }
    }

    fn resolve_palette(&self, window: &Window, cx: &App) -> (RichRunPalette, Pixels, Pixels) {
        let theme = cx.creo_theme_for_window(window);
        let style = window.text_style();
        let platform = FontPlatform::current();
        let ui_font = resolve_ui_font_with_style(&style, cx.creo_ui_font_family(), platform);
        let mut mono_font = build_mono_font_for_platform(cx.creo_mono_font_family(), platform);
        mono_font.weight = style.font_weight;
        mono_font.style = style.font_style;

        let font_size = logical_px(self.font_size_px);
        let line_height = font_size * tokens::TYPOGRAPHY_LINE_HEIGHT_NORMAL;
        let palette = build_palette(
            &theme,
            ui_font,
            mono_font,
            self.bold,
            self.monospace,
            self.text_color,
        );
        (palette, font_size, line_height)
    }
}

#[must_use]
fn build_palette(
    theme: &CreoTheme,
    ui_font: Font,
    mono_font: Font,
    base_bold: bool,
    base_monospace: bool,
    text_color: Option<Hsla>,
) -> RichRunPalette {
    let base_color = text_color.unwrap_or_else(|| to_hsla(theme.text_primary));
    let link_color = Hsla::from(readable_brand_text(theme, theme.surface_surface));
    let code_bg = to_hsla(theme.surface_bg_emphasis);
    let selection_bg = to_hsla(theme.focus_ring_color).opacity(0.28);
    RichRunPalette {
        ui_font,
        mono_font,
        base_bold,
        base_monospace,
        base_color,
        link_color,
        code_bg,
        selection_bg,
        token_colors: std::array::from_fn(|i| {
            syntax_token_color(TokenKind::from_index(i as u8), theme)
        }),
    }
}

impl Focusable for RichSelectableText {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

struct RichSelectableTextElement {
    view: Entity<RichSelectableText>,
}

struct RichSelectableTextPrepaint {
    paragraphs: Vec<ShapedParagraph>,
    line_height: Pixels,
    text_align: TextAlign,
}

impl Element for RichSelectableTextElement {
    type RequestLayoutState = ();
    type PrepaintState = RichSelectableTextPrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        _cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.0).into();
        style.min_size.width = px(0.0).into();

        let view = self.view.clone();
        let layout_id = window.request_measured_layout(
            style,
            move |known_dimensions, available_space, window, cx| {
                let wrap_width = known_dimensions.width.or(match available_space.width {
                    AvailableSpace::Definite(w) => Some(w),
                    _ => None,
                });

                let (rich, palette, font_size, line_height) = {
                    let state = view.read(cx);
                    let (palette, fs, lh) = state.resolve_palette(window, cx);
                    (state.rich.clone(), palette, fs, lh)
                };

                if rich.text.is_empty() {
                    let w = wrap_width.unwrap_or(px(0.0));
                    let h = known_dimensions.height.unwrap_or(line_height);
                    return size(w, h);
                }

                let runs = compose_text_runs(&rich, 0..0, &palette);
                let lines = window
                    .text_system()
                    .shape_text(
                        SharedString::from(rich.text),
                        font_size,
                        &runs,
                        wrap_width,
                        None,
                    )
                    .unwrap_or_default();

                let mut total_height = px(0.0);
                let mut max_width = px(0.0);
                for line in &lines {
                    let sz = line.size(line_height);
                    total_height += sz.height;
                    if sz.width > max_width {
                        max_width = sz.width;
                    }
                }
                if total_height <= px(0.0) {
                    total_height = line_height;
                }

                let width = wrap_width.unwrap_or(max_width);
                let height = known_dimensions.height.unwrap_or(total_height);
                size(width, height)
            },
        );

        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let (rich, selected_range, palette, font_size, line_height, text_align) = {
            let state = self.view.read(cx);
            let (palette, fs, lh) = state.resolve_palette(window, cx);
            (
                state.rich.clone(),
                state.buffer.selected_range.clone(),
                palette,
                fs,
                lh,
                state.text_align,
            )
        };

        if rich.text.is_empty() {
            return RichSelectableTextPrepaint {
                paragraphs: Vec::new(),
                line_height,
                text_align,
            };
        }

        let runs = compose_text_runs(&rich, selected_range, &palette);
        let byte_ranges = paragraph_byte_ranges(&rich.text);
        let wrap_width = (bounds.size.width > px(0.0)).then_some(bounds.size.width);

        let wrapped_lines = window
            .text_system()
            .shape_text(
                SharedString::from(rich.text),
                font_size,
                &runs,
                wrap_width,
                None,
            )
            .unwrap_or_default();

        let mut paragraphs = Vec::with_capacity(wrapped_lines.len());
        let mut y_offset = px(0.0);
        for (line, byte_range) in wrapped_lines.into_iter().zip(byte_ranges) {
            let h = line.size(line_height).height;
            paragraphs.push(ShapedParagraph {
                line,
                byte_range,
                y_offset,
                height: h,
            });
            y_offset += h;
        }

        RichSelectableTextPrepaint {
            paragraphs,
            line_height,
            text_align,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let line_height = prepaint.line_height;
        let align = prepaint.text_align;
        let paint_bounds = (bounds.size.width > px(0.0)).then_some(bounds);
        let mut origin = bounds.origin;
        for para in &prepaint.paragraphs {
            let _ =
                para.line
                    .paint_background(origin, line_height, align, paint_bounds, window, cx);
            let _ = para
                .line
                .paint(origin, line_height, align, paint_bounds, window, cx);
            origin.y += para.height;
        }

        let paragraphs = std::mem::take(&mut prepaint.paragraphs);
        self.view.update(cx, |state, _cx| {
            state.last_paragraphs = paragraphs;
            state.last_bounds = Some(bounds);
            state.last_line_height = line_height;
        });
    }
}

impl Render for RichSelectableText {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let cursor = if self.hovering_link {
            CursorStyle::PointingHand
        } else {
            CursorStyle::IBeam
        };
        div()
            .id(("rich-text", cx.entity_id()))
            .w_full()
            .min_w_0()
            .key_context(RICH_TEXT_KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .cursor(cursor)
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::select_all))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up_out))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_hover(cx.listener(Self::on_hover))
            .child(RichSelectableTextElement { view: cx.entity() })
    }
}

// ---------------------------------------------------------------------------
// SelectableTextCache（CreoSelectableText + RichSelectableText の共有キャッシュ）
// ---------------------------------------------------------------------------

const MAX_SELECTABLE_CACHE: usize = 600;

/// 描画フレームをまたいで選択状態を保持するエンティティキャッシュ。
///
/// 既存の `CreoSelectableText`（[`Self::get_or_sync`]）と、
/// 複数 `TextRun` 対応の [`RichSelectableText`]（[`Self::get_or_sync_rich`]）の両方を管理する。
#[derive(Default)]
pub struct SelectableTextCache {
    entities: HashMap<String, Entity<CreoSelectableText>>,
    touched: HashSet<String>,
    rich_entities: HashMap<String, Entity<RichSelectableText>>,
    rich_touched: HashSet<String>,
}

impl SelectableTextCache {
    pub fn begin_frame(&mut self) {
        self.touched.clear();
        self.rich_touched.clear();
    }

    pub fn end_frame(&mut self) {
        if self.entities.len() > MAX_SELECTABLE_CACHE {
            let touched = &self.touched;
            self.entities.retain(|k, _| touched.contains(k));
        }
        if self.rich_entities.len() > MAX_SELECTABLE_CACHE {
            let touched = &self.rich_touched;
            self.rich_entities.retain(|k, _| touched.contains(k));
        }
    }

    /// 既存呼び出し元（R-Rail Code ビューア、Tool 出力、Board 生テキスト等）向けプレーンテキスト同期。
    pub fn get_or_sync<V: 'static>(
        &mut self,
        key: &str,
        text: &str,
        font_size_px: f32,
        monospace: bool,
        text_color: Option<Hsla>,
        cx: &mut Context<V>,
    ) -> Entity<CreoSelectableText> {
        self.touched.insert(key.to_string());
        if let Some(existing) = self.entities.get(key) {
            let needs_update = existing.read(cx).text() != text;
            if needs_update {
                existing.update(cx, |st, cx| {
                    st.set_text(text, cx);
                });
            }
            return existing.clone();
        }
        let owned = text.to_string();
        let entity = cx.new(|cx| {
            let mut st = CreoSelectableText::new(owned, cx)
                .with_font_size(logical_px(font_size_px))
                .with_monospace(monospace);
            if let Some(color) = text_color {
                st = st.with_text_color(color);
            }
            st
        });
        self.entities.insert(key.to_string(), entity.clone());
        entity
    }

    /// 複数 `TextRun` + クリック可能リンク対応の [`RichSelectableText`] を取得または同期する。
    #[allow(clippy::too_many_arguments)]
    pub fn get_or_sync_rich<V: 'static>(
        &mut self,
        key: &str,
        rich: &RichText,
        font_size_px: f32,
        monospace: bool,
        bold: bool,
        text_align: TextAlign,
        text_color: Option<Hsla>,
        on_link: Option<LinkClickHandler>,
        cx: &mut Context<V>,
    ) -> Entity<RichSelectableText> {
        self.rich_touched.insert(key.to_string());
        if let Some(existing) = self.rich_entities.get(key) {
            existing.update(cx, |st, cx| {
                st.sync(
                    rich,
                    font_size_px,
                    monospace,
                    bold,
                    text_align,
                    text_color,
                    on_link,
                    cx,
                );
            });
            return existing.clone();
        }
        let rich_owned = rich.clone();
        let entity = cx.new(|cx| {
            let mut st = RichSelectableText::new(rich_owned, font_size_px, cx);
            st.monospace = monospace;
            st.bold = bold;
            st.text_align = text_align;
            st.text_color = text_color;
            st.on_link = on_link;
            st
        });
        self.rich_entities.insert(key.to_string(), entity.clone());
        entity
    }
}

#[cfg(test)]
mod tests {
    use gpui::hsla;

    use super::*;

    fn test_palette() -> RichRunPalette {
        RichRunPalette {
            ui_font: gpui::font("Inter"),
            mono_font: gpui::font("Menlo"),
            base_bold: false,
            base_monospace: false,
            base_color: hsla(0.0, 0.0, 0.9, 1.0),
            link_color: hsla(0.6, 0.8, 0.6, 1.0),
            code_bg: hsla(0.0, 0.0, 0.2, 1.0),
            selection_bg: hsla(0.55, 0.9, 0.5, 0.3),
            token_colors: [hsla(0.0, 0.0, 0.9, 1.0); TokenKind::COUNT],
        }
    }

    #[test]
    fn rich_text_from_highlights_covers_text_exactly_and_tints_tokens() {
        let text = "fn あ() {} // 日本語 ";
        let hl = crate::ui::code_highlight::highlight_document(
            crate::ui::code_highlight::Lang::Rust,
            text,
        );
        let rich = rich_text_from_highlights(text, &hl);
        assert_eq!(rich.text, text, "本文は変えない（末尾空白も保持）");
        let mut prev = 0;
        for sp in &rich.spans {
            assert_eq!(sp.range.start, prev, "隙間なく連続");
            prev = sp.range.end;
        }
        assert_eq!(prev, text.len());
        assert!(
            rich.spans
                .iter()
                .any(|s| s.style.token == TokenKind::Keyword as u8)
        );
        assert!(
            rich.spans
                .iter()
                .any(|s| s.style.token == TokenKind::Comment as u8)
        );

        let mut palette = test_palette();
        palette.token_colors[TokenKind::Keyword as usize] = hsla(0.1, 1.0, 0.5, 1.0);
        let runs = compose_text_runs(&rich, 0..0, &palette);
        assert_eq!(runs.iter().map(|r| r.len).sum::<usize>(), text.len());
        assert_eq!(
            runs[0].color,
            hsla(0.1, 1.0, 0.5, 1.0),
            "`fn` はキーワード色"
        );
    }

    #[test]
    fn compose_text_runs_preserves_full_byte_len_and_styles_with_selection() {
        let mut b = RichTextBuilder::new();
        b.push("通常 ", InlineStyle::default(), None);
        b.push(
            "太字",
            InlineStyle {
                bold: true,
                ..Default::default()
            },
            None,
        );
        b.push(" ", InlineStyle::default(), None);
        b.push(
            "code()",
            InlineStyle {
                code: true,
                ..Default::default()
            },
            None,
        );
        b.push(" ", InlineStyle::default(), None);
        b.push(
            "取り消し",
            InlineStyle {
                strikethrough: true,
                italic: true,
                ..Default::default()
            },
            None,
        );
        b.push(" ", InlineStyle::default(), None);
        b.push(
            "リンク",
            InlineStyle::default(),
            Some("https://example.com"),
        );
        let rich = b.finish();
        let palette = test_palette();

        // 選択なし: 合計長 == rich.text.len()、inline code は mono + code_bg、link は underline + link_color
        let runs = compose_text_runs(&rich, 0..0, &palette);
        assert_eq!(runs.iter().map(|r| r.len).sum::<usize>(), rich.text.len());
        assert!(runs.iter().all(|r| r.len > 0));
        assert!(runs.iter().any(|r| {
            r.font.family == palette.mono_font.family && r.background_color == Some(palette.code_bg)
        }));
        assert!(runs.iter().any(|r| r.font.weight == FontWeight::BOLD));
        assert!(
            runs.iter()
                .any(|r| { r.font.style == FontStyle::Italic && r.strikethrough.is_some() })
        );
        assert!(
            runs.iter()
                .any(|r| { r.color == palette.link_color && r.underline.is_some() })
        );

        // 選択範囲が inline code と日本語文字の途中バイトに跨っても安全に分割される
        let code_start = rich.text.find("code()").unwrap();
        let runs_sel = compose_text_runs(&rich, (code_start + 2)..(code_start + 9), &palette);
        assert_eq!(
            runs_sel.iter().map(|r| r.len).sum::<usize>(),
            rich.text.len()
        );
        assert!(runs_sel.iter().all(|r| r.len > 0));
        assert!(
            runs_sel
                .iter()
                .any(|r| r.background_color == Some(palette.selection_bg))
        );
    }

    #[test]
    fn rich_text_builder_merges_adjacent_spans_and_finds_links() {
        let mut b = RichTextBuilder::new();
        b.push("See ", InlineStyle::default(), None);
        b.push("foo", InlineStyle::default(), Some("https://a.test"));
        b.push("bar", InlineStyle::default(), Some("https://a.test"));
        b.push(" end", InlineStyle::default(), None);
        let rich = b.finish();

        assert_eq!(rich.text, "See foobar end");
        assert_eq!(rich.links.len(), 1);
        assert_eq!(rich.links[0].range, 4..10);
        assert_eq!(rich.link_at(3), None);
        assert_eq!(rich.link_at(4), Some("https://a.test"));
        assert_eq!(rich.link_at(9), Some("https://a.test"));
        assert_eq!(rich.link_at(10), None);
    }

    #[test]
    fn empty_rich_text_produces_no_runs() {
        let rich = RichText::plain("");
        let runs = compose_text_runs(&rich, 0..0, &test_palette());
        assert!(runs.is_empty());
    }

    #[test]
    fn aligned_x_offset_matches_gpui_left_center_right_alignment() {
        let cell_width = px(200.0);
        let text_width = px(28.0);
        assert_eq!(
            aligned_x_offset(TextAlign::Left, cell_width, text_width),
            px(0.0)
        );
        assert_eq!(
            aligned_x_offset(TextAlign::Center, cell_width, text_width),
            px(86.0)
        );
        assert_eq!(
            aligned_x_offset(TextAlign::Right, cell_width, text_width),
            px(172.0)
        );
        // 右揃えセル（x=172..200 に描画）で x=185 をクリックすると unaligned x=13、
        // 左の余白 x=10 をクリックすると unaligned x=-162（< 0 → ヒットしない）
        let right_offset = aligned_x_offset(TextAlign::Right, cell_width, text_width);
        assert_eq!(px(185.0) - right_offset, px(13.0));
        assert!((px(10.0) - right_offset) < px(0.0));
    }
}
