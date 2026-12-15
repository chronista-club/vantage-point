//! Chat / Board / R-Rail 向け Markdown 互換ファサード。
//!
//! 実装の正本は [`crate::ui::buffer`]（3 層バッファ骨格 + `pulldown-cmark` GFM AST +
//! GPUI 複数 `TextRun` [`crate::ui::buffer::RichSelectableText`]）。
//! 本モジュールは既存呼び出し元（`rrail.rs` の `SelectableTextCache` や `board_pane.rs` の
//! Mermaid 検出・HTML 書き出し）向けの互換型・関数を [`crate::ui::buffer`] へ委譲する。

use gpui::{AnyElement, Context};

pub use crate::ui::buffer::{
    BufferRenderContext, ContentBuffer, MarkdownBuffer, MarkdownNode, SelectableTextCache,
    extract_memory_refs, parse_markdown_ast,
};

/// 互換ブロック表現（`board_pane.rs` の Mermaid 検出・HTML 書き出し等で参照）。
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

/// GFM Markdown を互換 [`MarkdownBlock`] 列へ変換する（内部実装は [`parse_markdown_ast`]）。
#[must_use]
pub fn parse_markdown(src: &str) -> Vec<MarkdownBlock> {
    parse_markdown_ast(src)
        .into_iter()
        .map(project_node_to_block)
        .collect()
}

fn project_node_to_block(node: MarkdownNode) -> MarkdownBlock {
    match node {
        MarkdownNode::Heading { level, content } => MarkdownBlock::Heading {
            level: level.min(4),
            text: content.text,
        },
        MarkdownNode::Paragraph(content) => MarkdownBlock::Paragraph(content.text),
        MarkdownNode::List { start, items } => MarkdownBlock::List {
            ordered: start.is_some(),
            items: items
                .into_iter()
                .map(|item| {
                    let prefix = match item.task {
                        Some(true) => "[x] ",
                        Some(false) => "[ ] ",
                        None => "",
                    };
                    let body = flatten_nodes_plain(&item.blocks);
                    if prefix.is_empty() {
                        body
                    } else {
                        format!("{prefix}{body}")
                    }
                })
                .collect(),
        },
        MarkdownNode::Blockquote(children) => {
            MarkdownBlock::Blockquote(flatten_nodes_plain(&children))
        }
        MarkdownNode::Table { headers, rows, .. } => MarkdownBlock::Table {
            headers: headers.into_iter().map(|c| c.text).collect(),
            rows: rows
                .into_iter()
                .map(|row| row.into_iter().map(|c| c.text).collect())
                .collect(),
        },
        MarkdownNode::CodeBlock { lang, code } => MarkdownBlock::CodeBlock { lang, code },
        MarkdownNode::ThematicBreak => MarkdownBlock::ThematicBreak,
    }
}

fn flatten_nodes_plain(nodes: &[MarkdownNode]) -> String {
    let mut parts = Vec::new();
    for node in nodes {
        match node {
            MarkdownNode::Heading { content, .. } | MarkdownNode::Paragraph(content) => {
                if !content.is_empty() {
                    parts.push(content.text.clone());
                }
            }
            MarkdownNode::List { start, items } => {
                for (idx, item) in items.iter().enumerate() {
                    let marker = match (item.task, start) {
                        (Some(true), _) => "[x] ".to_string(),
                        (Some(false), _) => "[ ] ".to_string(),
                        (None, Some(s)) => format!("{}. ", s.saturating_add(idx as u64)),
                        (None, None) => "- ".to_string(),
                    };
                    let body = flatten_nodes_plain(&item.blocks);
                    parts.push(format!("{marker}{body}"));
                }
            }
            MarkdownNode::Blockquote(children) => {
                let text = flatten_nodes_plain(children);
                if !text.is_empty() {
                    parts.push(text);
                }
            }
            MarkdownNode::Table { headers, rows, .. } => {
                if !headers.is_empty() {
                    parts.push(
                        headers
                            .iter()
                            .map(|c| c.text.as_str())
                            .collect::<Vec<_>>()
                            .join(" | "),
                    );
                }
                for row in rows {
                    parts.push(
                        row.iter()
                            .map(|c| c.text.as_str())
                            .collect::<Vec<_>>()
                            .join(" | "),
                    );
                }
            }
            MarkdownNode::CodeBlock { code, .. } => {
                if !code.is_empty() {
                    parts.push(code.clone());
                }
            }
            MarkdownNode::ThematicBreak => {
                parts.push("---".to_string());
            }
        }
    }
    parts.join("\n")
}

/// 互換エントリポイント: [`MarkdownBuffer`] へ委譲して GFM Markdown を描画する。
pub fn render_markdown<V: 'static>(
    key_prefix: &str,
    src: &str,
    cache: &mut SelectableTextCache,
    copied_key: Option<&str>,
    on_copy: impl Fn(&mut V, String, String, &mut Context<V>) + Clone + 'static,
    cx: &mut Context<V>,
) -> AnyElement {
    let buffer = MarkdownBuffer::parse(src);
    let mut ctx = BufferRenderContext::new(key_prefix, cache)
        .with_copied_key(copied_key)
        .with_on_copy(on_copy);
    buffer.render(&mut ctx, cx)
}

#[cfg(test)]
mod tests {
    use gpui::{Styled, div};

    use super::*;
    use crate::ui::buffer::markdown::{md_block, md_table_cell};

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
        assert_eq!(st.overflow.y, None);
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

    #[test]
    fn facade_keeps_loose_ordered_list_items_in_single_ordered_list() {
        let md = "\
1. Alpha

2. Beta
   - Nested child

3. Gamma
";
        let blocks = parse_markdown(md);
        assert_eq!(blocks.len(), 1);
        assert!(matches!(
            &blocks[0],
            MarkdownBlock::List { ordered: true, items } if items.len() == 3
        ));
    }
}
