//! Pure Rust GFM Markdown block parser + GPUI renderer backed by `CreoSelectableText`.
//!
//! Supports headings (`#`–`####`), paragraphs, bullet/ordered lists, blockquotes (`>`),
//! GFM tables (`|...|`), fenced code blocks (```` ```lang ````) with one-click Copy buttons,
//! thematic breaks, and `[[memory]]` reference highlighting.

use std::collections::{HashMap, HashSet};

use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName,
    CreoIconSize, CreoPill, CreoPillSize, CreoPillVariant, CreoSelectableText, CreoSurface,
    SurfaceElevation, SurfacePadding, logical_px, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, AppContext, ClipboardItem, Context, Entity, Hsla, IntoElement, ParentElement,
    SharedString, Styled, div,
};

/// Parsed GFM Markdown block node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkdownBlock {
    Heading {
        level: u8,
        text: String,
    },
    Paragraph(String),
    List {
        ordered: bool,
        items: Vec<String>,
    },
    Blockquote(String),
    Table {
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    CodeBlock {
        lang: Option<String>,
        code: String,
    },
    ThematicBreak,
}

/// Extract unique `[[memory]]` wiki-link references from a Markdown text block.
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

/// Parse GFM Markdown text into structured blocks. Handles unclosed code fences gracefully
/// while an assistant message is actively streaming.
#[must_use]
pub fn parse_markdown(src: &str) -> Vec<MarkdownBlock> {
    let lines: Vec<&str> = src.lines().collect();
    let mut blocks = Vec::new();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // 1. Fenced code block (``` or ~~~)
        if let Some((fence_char, fence_len, lang)) = parse_fence_open(trimmed) {
            i += 1;
            let mut code_lines = Vec::new();
            while i < lines.len() {
                if is_fence_close(lines[i].trim(), fence_char, fence_len) {
                    i += 1;
                    break;
                }
                code_lines.push(lines[i]);
                i += 1;
            }
            blocks.push(MarkdownBlock::CodeBlock {
                lang,
                code: code_lines.join("\n"),
            });
            continue;
        }

        // 2. Thematic break (---, ***, ___)
        if is_thematic_break(trimmed) {
            blocks.push(MarkdownBlock::ThematicBreak);
            i += 1;
            continue;
        }

        // 3. ATX Heading (# to ####)
        if let Some((level, text)) = parse_heading(trimmed) {
            blocks.push(MarkdownBlock::Heading { level, text });
            i += 1;
            continue;
        }

        // 4. GFM Table (header row + |---|---| separator row)
        if i + 1 < lines.len()
            && looks_like_table_row(trimmed)
            && is_table_separator(lines[i + 1].trim())
        {
            let headers = split_table_row(trimmed);
            i += 2;
            let mut rows = Vec::new();
            while i < lines.len() {
                let row_trimmed = lines[i].trim();
                if row_trimmed.is_empty() || !looks_like_table_row(row_trimmed) {
                    break;
                }
                let mut cells = split_table_row(row_trimmed);
                cells.resize(headers.len(), String::new());
                rows.push(cells);
                i += 1;
            }
            blocks.push(MarkdownBlock::Table { headers, rows });
            continue;
        }

        // 5. Blockquote (> ...)
        if trimmed.starts_with('>') {
            let mut quote_lines = Vec::new();
            while i < lines.len() {
                let qt = lines[i].trim();
                if let Some(rest) = qt.strip_prefix('>') {
                    quote_lines.push(rest.strip_prefix(' ').unwrap_or(rest));
                    i += 1;
                } else {
                    break;
                }
            }
            blocks.push(MarkdownBlock::Blockquote(quote_lines.join("\n")));
            continue;
        }

        // 6. Unordered or ordered list
        if let Some((ordered, first_item)) = parse_list_item(line) {
            let mut items = vec![first_item];
            i += 1;
            while i < lines.len() {
                let next_line = lines[i];
                let next_trimmed = next_line.trim();
                if next_trimmed.is_empty() {
                    break;
                }
                if let Some((next_ordered, item_text)) = parse_list_item(next_line) {
                    if next_ordered == ordered {
                        items.push(item_text);
                        i += 1;
                        continue;
                    }
                    break;
                }
                // Indented continuation line belongs to current list item
                if (next_line.starts_with("  ") || next_line.starts_with('\t'))
                    && !starts_new_block(next_trimmed)
                    && let Some(last) = items.last_mut()
                {
                    last.push('\n');
                    last.push_str(next_trimmed);
                    i += 1;
                    continue;
                }
                break;
            }
            blocks.push(MarkdownBlock::List { ordered, items });
            continue;
        }

        // 7. Paragraph (coalesce consecutive non-block lines)
        let mut para_lines = vec![line];
        i += 1;
        while i < lines.len() {
            let next_line = lines[i];
            let next_trimmed = next_line.trim();
            if next_trimmed.is_empty()
                || starts_new_block(next_trimmed)
                || parse_list_item(next_line).is_some()
                || (i + 1 < lines.len()
                    && looks_like_table_row(next_trimmed)
                    && is_table_separator(lines[i + 1].trim()))
            {
                break;
            }
            para_lines.push(next_line);
            i += 1;
        }
        blocks.push(MarkdownBlock::Paragraph(para_lines.join("\n")));
    }

    blocks
}

fn starts_new_block(trimmed: &str) -> bool {
    parse_fence_open(trimmed).is_some()
        || is_thematic_break(trimmed)
        || parse_heading(trimmed).is_some()
        || trimmed.starts_with('>')
}

fn parse_fence_open(trimmed: &str) -> Option<(char, usize, Option<String>)> {
    let ch = trimmed.chars().next()?;
    if ch != '`' && ch != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == ch).count();
    if count < 3 {
        return None;
    }
    let info = trimmed[count..].trim();
    // Backtick fence info string cannot contain backticks per CommonMark.
    if ch == '`' && info.contains('`') {
        return None;
    }
    let lang = info
        .split_whitespace()
        .next()
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some((ch, count, lang))
}

fn is_fence_close(trimmed: &str, fence_char: char, min_len: usize) -> bool {
    let count = trimmed.chars().take_while(|&c| c == fence_char).count();
    count >= min_len && trimmed[count..].trim().is_empty()
}

fn is_thematic_break(trimmed: &str) -> bool {
    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.len() < 3 {
        return false;
    }
    let first = compact.chars().next().unwrap_or(' ');
    matches!(first, '-' | '*' | '_') && compact.chars().all(|c| c == first)
}

fn parse_heading(trimmed: &str) -> Option<(u8, String)> {
    let hashes = trimmed.chars().take_while(|&c| c == '#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &trimmed[hashes..];
    if !rest.is_empty() && !rest.starts_with(' ') && !rest.starts_with('\t') {
        return None;
    }
    let text = rest.trim().trim_end_matches('#').trim();
    if text.is_empty() {
        return None;
    }
    Some(((hashes as u8).min(4), text.to_string()))
}

fn parse_list_item(line: &str) -> Option<(bool, String)> {
    let trimmed = line.trim_start();
    for marker in ["- ", "* ", "+ "] {
        if let Some(rest) = trimmed.strip_prefix(marker) {
            return Some((false, rest.trim().to_string()));
        }
    }
    let digits = trimmed.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits > 0 && digits <= 6 {
        let after_digits = &trimmed[digits..];
        if let Some(rest) = after_digits
            .strip_prefix(". ")
            .or_else(|| after_digits.strip_prefix(") "))
        {
            return Some((true, rest.trim().to_string()));
        }
    }
    None
}

fn looks_like_table_row(trimmed: &str) -> bool {
    trimmed.contains('|') && trimmed.len() >= 3
}

fn is_table_separator(trimmed: &str) -> bool {
    if !trimmed.contains('|') || !trimmed.contains('-') {
        return false;
    }
    let cells = split_table_row(trimmed);
    !cells.is_empty()
        && cells.iter().all(|cell| {
            let c = cell.trim();
            !c.is_empty() && c.chars().all(|ch| matches!(ch, '-' | ':')) && c.contains('-')
        })
}

fn split_table_row(trimmed: &str) -> Vec<String> {
    let inner = trimmed
        .strip_prefix('|')
        .unwrap_or(trimmed)
        .strip_suffix('|')
        .unwrap_or(trimmed);
    inner
        .split('|')
        .map(|cell| cell.trim().to_string())
        .collect()
}

// ---------------------------------------------------------------------------
// Entity<CreoSelectableText> Cache (preserves drag selection across renders)
// ---------------------------------------------------------------------------

const MAX_SELECTABLE_CACHE: usize = 600;

/// Stable entity cache for `CreoSelectableText` instances keyed by deterministic UI path.
///
/// Updating an existing entity's text via `set_text` preserves mouse drag selection during
/// live streaming appends (`SelectableBuffer::set_content` keeps prefix selections intact).
#[derive(Default)]
pub struct SelectableTextCache {
    entities: HashMap<String, Entity<CreoSelectableText>>,
    touched: HashSet<String>,
}

impl SelectableTextCache {
    pub fn begin_frame(&mut self) {
        self.touched.clear();
    }

    pub fn end_frame(&mut self) {
        if self.entities.len() > MAX_SELECTABLE_CACHE {
            let touched = &self.touched;
            self.entities.retain(|k, _| touched.contains(k));
        }
    }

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
}

/// Markdown ブロックの共通の箱。親の幅いっぱいに広がり、長い行や語があっても
/// 親より狭くなれる（flex item 既定の `min-width: auto` で親を突き抜けないようにする）。
fn md_block(d: gpui::Div) -> gpui::Div {
    d.w_full().min_w_0()
}

/// 表のセル。列幅を均等に分け、折り返せない長い語ははみ出さずに切る。
fn md_table_cell(d: gpui::Div) -> gpui::Div {
    d.flex_1().min_w_0().overflow_x_hidden()
}

/// Render parsed GFM Markdown into GPUI elements using `CreoSelectableText` for text/code
/// selection & copy, one-click Copy buttons on code blocks, and `[[memory]]` chips.
pub fn render_markdown<V: 'static>(
    key_prefix: &str,
    src: &str,
    cache: &mut SelectableTextCache,
    copied_key: Option<&str>,
    on_copy: impl Fn(&mut V, String, String, &mut Context<V>) + Clone + 'static,
    cx: &mut Context<V>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let blocks = parse_markdown(src);
    if blocks.is_empty() {
        return div().into_any_element();
    }

    let mut col = md_block(div())
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS));

    for (idx, block) in blocks.into_iter().enumerate() {
        let block_key = format!("{key_prefix}:b{idx}");
        match block {
            MarkdownBlock::Heading { level, text } => {
                let size_px = match level {
                    1 => tokens::TYPOGRAPHY_SIZE_XL,
                    2 => tokens::TYPOGRAPHY_SIZE_L,
                    3 => tokens::TYPOGRAPHY_SIZE_M,
                    _ => tokens::TYPOGRAPHY_SIZE_S,
                };
                let refs = extract_memory_refs(&text);
                let entity = cache.get_or_sync(&block_key, &text, size_px, false, None, cx);
                let mut head_box = md_block(div())
                    .pt(logical_px(tokens::SPACING_XS))
                    .font_weight(gpui::FontWeight::BOLD)
                    .child(entity);
                if !refs.is_empty() {
                    head_box = head_box.child(render_memory_chips(&refs));
                }
                col = col.child(head_box);
            }
            MarkdownBlock::Paragraph(text) => {
                let refs = extract_memory_refs(&text);
                let entity = cache.get_or_sync(
                    &block_key,
                    &text,
                    tokens::TYPOGRAPHY_SIZE_S,
                    false,
                    None,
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
                col = col.child(para);
            }
            MarkdownBlock::List { ordered, items } => {
                let mut list_col = md_block(div())
                    .pl(logical_px(tokens::SPACING_S))
                    .flex()
                    .flex_col()
                    .gap(logical_px(4.0));
                for (li, item_text) in items.into_iter().enumerate() {
                    let item_key = format!("{block_key}:li{li}");
                    let bullet = if ordered {
                        format!("{}.", li + 1)
                    } else {
                        "•".to_string()
                    };
                    let refs = extract_memory_refs(&item_text);
                    let entity = cache.get_or_sync(
                        &item_key,
                        &item_text,
                        tokens::TYPOGRAPHY_SIZE_S,
                        false,
                        None,
                        cx,
                    );
                    let mut body = div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(logical_px(2.0))
                        .child(entity);
                    if !refs.is_empty() {
                        body = body.child(render_memory_chips(&refs));
                    }
                    list_col = list_col.child(
                        md_block(div())
                            .flex()
                            .items_start()
                            .gap(logical_px(tokens::SPACING_XS))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                                    .text_color(to_rgba(theme.text_tertiary))
                                    .child(SharedString::from(bullet)),
                            )
                            .child(body),
                    );
                }
                col = col.child(list_col);
            }
            MarkdownBlock::Blockquote(text) => {
                let entity = cache.get_or_sync(
                    &block_key,
                    &text,
                    tokens::TYPOGRAPHY_SIZE_S,
                    false,
                    Some(to_hsla(theme.text_secondary)),
                    cx,
                );
                col = col.child(
                    md_block(div())
                        .pl(logical_px(tokens::SPACING_S))
                        .py(logical_px(2.0))
                        .border_l_2()
                        .border_color(to_rgba(theme.brand_primary))
                        .bg(to_rgba(theme.surface_bg_subtle))
                        .rounded_r(logical_px(tokens::RADIUS_XS))
                        .child(entity),
                );
            }
            MarkdownBlock::Table { headers, rows } => {
                let mut table = md_block(div())
                    .flex()
                    .flex_col()
                    .rounded(logical_px(tokens::RADIUS_S))
                    .border_1()
                    .border_color(to_rgba(theme.surface_border))
                    .overflow_hidden();

                let mut head_row = md_block(div())
                    .flex()
                    .flex_row()
                    .bg(to_rgba(theme.surface_bg_emphasis))
                    .border_b_1()
                    .border_color(to_rgba(theme.surface_border));
                for cell in headers {
                    head_row = head_row.child(
                        md_table_cell(div())
                            .px(logical_px(tokens::SPACING_S))
                            .py(logical_px(tokens::SPACING_XS))
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(to_rgba(theme.text_primary))
                            .child(SharedString::from(cell)),
                    );
                }
                table = table.child(head_row);

                for (r_idx, row) in rows.into_iter().enumerate() {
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
                    for cell in row {
                        body_row = body_row.child(
                            md_table_cell(div())
                                .px(logical_px(tokens::SPACING_S))
                                .py(logical_px(tokens::SPACING_XS))
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .text_color(to_rgba(theme.text_primary))
                                .child(SharedString::from(cell)),
                        );
                    }
                    table = table.child(body_row);
                }
                col = col.child(table);
            }
            MarkdownBlock::CodeBlock { lang, code } => {
                let code_entity = cache.get_or_sync(
                    &block_key,
                    &code,
                    tokens::TYPOGRAPHY_SIZE_XS,
                    true,
                    None,
                    cx,
                );
                let is_copied = copied_key == Some(block_key.as_str());
                let lang_label = lang.unwrap_or_else(|| "code".to_string());
                let copy_label = if is_copied { "Copied ✓" } else { "Copy" };
                let copy_code = code.clone();
                let copy_id = block_key.clone();
                let on_copy_cb = on_copy.clone();

                let header = md_block(div())
                    .px(logical_px(tokens::SPACING_S))
                    .py(logical_px(4.0))
                    .bg(to_rgba(theme.surface_bg_emphasis))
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
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        copy_code.clone(),
                                    ));
                                    on_copy_cb(view, copy_id.clone(), copy_code.clone(), cx);
                                },
                            )),
                        ),
                    );

                let code_card = CreoSurface::new()
                    .elevation(SurfaceElevation::Subtle)
                    .padding(SurfacePadding::None)
                    .map_div(|d| md_block(d).flex().flex_col().overflow_hidden())
                    .child(header)
                    .child(
                        md_block(div())
                            .overflow_x_hidden()
                            .p(logical_px(tokens::SPACING_S))
                            .child(code_entity),
                    );
                col = col.child(code_card);
            }
            MarkdownBlock::ThematicBreak => {
                col = col.child(
                    div()
                        .w_full()
                        .h(logical_px(1.0))
                        .my(logical_px(tokens::SPACING_XS))
                        .bg(to_rgba(theme.surface_border_subtle)),
                );
            }
        }
    }

    col.into_any_element()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md_block_fills_width_and_can_shrink_below_long_content() {
        let mut d = md_block(div());
        let st = d.style();
        assert_eq!(st.size.width, Some(gpui::relative(1.).into()));
        assert_eq!(st.min_size.width, Some(gpui::px(0.).into()));
    }

    #[test]
    fn md_table_cell_shrinks_evenly_and_clips_long_words() {
        let mut d = md_table_cell(div());
        let st = d.style();
        assert_eq!(st.flex_grow, Some(1.));
        assert_eq!(st.min_size.width, Some(gpui::px(0.).into()));
        assert_eq!(st.overflow.x, Some(gpui::Overflow::Hidden));
        assert_ne!(st.overflow.y, Some(gpui::Overflow::Hidden));
    }

    #[test]
    fn parses_headings_paragraphs_lists_quotes_tables_and_code() {
        let md = "\
# Wave 2-A
#### Sub-heading

See [[vp-app-gpui-feasibility]] for details.

- Item one
- Item two

1. First
2. Second

> Quote line 1
> Quote line 2

| Name | Status |
| --- | :---: |
| Chat | Ready |
| Rrail | WIP |

```rust
fn hello() {
    println!(\"hi\");
}
```

---
";
        let blocks = parse_markdown(md);
        assert_eq!(
            blocks,
            vec![
                MarkdownBlock::Heading {
                    level: 1,
                    text: "Wave 2-A".into()
                },
                MarkdownBlock::Heading {
                    level: 4,
                    text: "Sub-heading".into()
                },
                MarkdownBlock::Paragraph("See [[vp-app-gpui-feasibility]] for details.".into()),
                MarkdownBlock::List {
                    ordered: false,
                    items: vec!["Item one".into(), "Item two".into()]
                },
                MarkdownBlock::List {
                    ordered: true,
                    items: vec!["First".into(), "Second".into()]
                },
                MarkdownBlock::Blockquote("Quote line 1\nQuote line 2".into()),
                MarkdownBlock::Table {
                    headers: vec!["Name".into(), "Status".into()],
                    rows: vec![
                        vec!["Chat".into(), "Ready".into()],
                        vec!["Rrail".into(), "WIP".into()]
                    ]
                },
                MarkdownBlock::CodeBlock {
                    lang: Some("rust".into()),
                    code: "fn hello() {\n    println!(\"hi\");\n}".into()
                },
                MarkdownBlock::ThematicBreak,
            ]
        );
    }

    #[test]
    fn handles_unclosed_streaming_code_fence_and_memory_refs() {
        let streaming = "Working on [[mem-a]] and [[mem-b]] and [[mem-a]]:\n```ts\nconst x = 1;";
        let blocks = parse_markdown(streaming);
        assert_eq!(blocks.len(), 2);
        assert!(matches!(
            &blocks[1],
            MarkdownBlock::CodeBlock { lang: Some(l), code } if l == "ts" && code == "const x = 1;"
        ));
        assert_eq!(
            extract_memory_refs("Refs [[mem-a]], [[mem-b]], [[mem-a]], [[]]"),
            vec!["mem-a".to_string(), "mem-b".to_string()]
        );
    }
}
