//! Board 上部の Visual Kanban カードに出す内容を [`BoardItem`] から決定論的に取り出す（calculation）。
//!
//! 本文を実レンダリングせず、構造シルエット（[`BoardThumbnailKind`]）・接頭辞を分けたタイトル・
//! 1 行サマリだけを作る。描画は `board_pane.rs`。

use std::collections::{HashMap, HashSet};
use std::hash::{Hash as _, Hasher as _};
use std::rc::Rc;

use super::board_pane::{
    BoardItem, BoardThumbnailKind, board_thumbnail_sublabel, classify_board_thumbnail,
    contains_diff_hunk, content_type_badge, format_browser_host_label, is_browser_content_type,
    parse_browser_item_spec,
};
use crate::chat::markdown::{MarkdownBlock, parse_markdown};

/// カード 1 枚の表示内容（data）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KanbanCardView {
    pub kind: BoardThumbnailKind,
    /// 眉（1 行目）に出す種別（`MD · Table` など）。
    pub type_label: String,
    /// タイトルから分けた接頭辞。捨てずに眉へ添える。
    pub prefix: Option<String>,
    /// 接頭辞を除いた固有タイトル。
    pub title: String,
    /// 元のタイトル全文（読み上げ用）。
    pub full_title: String,
    /// 1 行サマリ。取り出せるものが無ければ空。
    pub summary: String,
}

/// 接頭辞とみなす最大文字数。これより長い前半は文の一部とみなして分けない。
const PREFIX_MAX_CHARS: usize = 24;

/// タイトルを「接頭辞」と「固有タイトル」に分ける。`[Design] …` / `【調査】…` と、
/// 最初に現れる区切り（` — ` / `: ` / `：` など）の前を接頭辞とみなす。
#[must_use]
pub fn split_title_prefix(title: &str) -> (Option<&str>, &str) {
    let whole = title.trim();
    let is_split = |prefix: &str, rest: &str| {
        let (prefix, rest) = (prefix.trim(), rest.trim());
        !prefix.is_empty() && !rest.is_empty() && prefix.chars().count() <= PREFIX_MAX_CHARS
    };
    for (open, close) in [('[', ']'), ('【', '】'), ('［', '］')] {
        if let Some((inner, rest)) = whole
            .strip_prefix(open)
            .and_then(|tail| tail.split_once(close))
            // `[text](url)` は Markdown のリンクで、接頭辞ではない
            && !rest.starts_with('(')
            && is_split(inner, rest)
        {
            return (Some(inner.trim()), rest.trim());
        }
    }
    // `12:30` / `http://` / `std::mem` を割らないよう、半角の区切りは空白を伴うものだけを見る。
    let first = [" — ", " – ", " - ", " | ", ": ", "："]
        .into_iter()
        .filter_map(|sep| whole.find(sep).map(|at| (at, sep)))
        .min_by_key(|(at, _)| *at);
    if let Some((at, sep)) = first {
        let (prefix, rest) = (&whole[..at], &whole[at + sep.len()..]);
        if is_split(prefix, rest) {
            return (Some(prefix.trim()), rest.trim());
        }
    }
    (None, whole)
}

/// 空白・改行の並びを 1 つの空白に畳む。
fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 文の途中に現れる要素。これ以外のタグは行の切れ目として扱う。
const INLINE_TAGS: &[&str] = &[
    "a", "abbr", "b", "code", "em", "font", "i", "kbd", "label", "mark", "s", "small", "span",
    "strong", "sub", "sup", "tspan", "u",
];
/// 中身ごと読み飛ばす要素（画面に出る文ではない）。
const SKIPPED_TAGS: &[&str] = &["head", "script", "style", "template"];

/// HTML / SVG からタグを剥がし、見える文だけを行ごとに返す。正確な構文解析はせず、
/// 壊れた入力でも落ちずに読める分を返す。
#[must_use]
pub fn markup_plain_lines(src: &str) -> Vec<String> {
    // ASCII だけを小文字化するので、byte 位置は src と一致する。
    let lower = src.to_ascii_lowercase();
    let mut out = String::new();
    let mut at = 0;
    while let Some(lt) = src[at..].find('<').map(|i| at + i) {
        push_text(&mut out, &src[at..lt]);
        if lower[lt..].starts_with("<!--") {
            at = lower[lt..].find("-->").map_or(src.len(), |i| lt + i + 3);
            continue;
        }
        let is_tag = src[lt + 1..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || matches!(c, '/' | '!' | '?'));
        if !is_tag {
            out.push('<');
            at = lt + 1;
            continue;
        }
        let Some(end) = tag_end(src, lt) else {
            at = src.len();
            break;
        };
        let body = &lower[lt + 1..end - 1];
        let closing = body.starts_with('/');
        let name: &str = body
            .trim_start_matches('/')
            .split(|c: char| !c.is_ascii_alphanumeric())
            .next()
            .unwrap_or_default();
        at = end;
        if !closing && !body.ends_with('/') && SKIPPED_TAGS.contains(&name) {
            match lower[end..].find(&format!("</{name}")) {
                Some(i) => at = end + i,
                // 閉じていない `<head>` は HTML として正しい（省略可）ので中身を読む。
                None if name == "head" => {}
                None => at = src.len(),
            }
        }
        if !INLINE_TAGS.contains(&name) {
            out.push('\n');
        }
    }
    push_text(&mut out, &src[at..]);
    out.lines()
        .map(|line| collapse_whitespace(&decode_entities(line)))
        .filter(|line| !line.is_empty())
        .collect()
}

/// ソース上の改行は空白でしかないので、行の切れ目（ブロック要素）と混ざらないよう空白にする。
fn push_text(out: &mut String, text: &str) {
    out.extend(
        text.chars()
            .map(|c| if matches!(c, '\n' | '\r') { ' ' } else { c }),
    );
}

/// `lt` で始まるタグの直後の位置。引用符の中の `>` では閉じない。
fn tag_end(src: &str, lt: usize) -> Option<usize> {
    let mut quote = None;
    for (i, &b) in src.as_bytes().iter().enumerate().skip(lt + 1) {
        match (quote, b) {
            (Some(q), _) if q == b => quote = None,
            (None, b'"' | b'\'') => quote = Some(b),
            (None, b'>') => return Some(i + 1),
            _ => {}
        }
    }
    None
}

fn decode_entities(s: &str) -> String {
    // `&amp;lt;` を二重に復号しないよう `&amp;` は最後。
    s.replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

fn is_type(item: &BoardItem, names: &[&str]) -> bool {
    let ct = item.content_type.trim();
    names.iter().any(|name| ct.eq_ignore_ascii_case(name))
}

fn is_markdown(item: &BoardItem) -> bool {
    is_type(item, &["markdown", "md"])
}

/// Markdown の本文を、記法を剥がした行にする。文章を先、コードは後（文章が無い時の控え）。
fn markdown_plain_lines(blocks: &[MarkdownBlock]) -> Vec<String> {
    let mut prose = Vec::new();
    let mut code_lines = Vec::new();
    for block in blocks {
        match block {
            MarkdownBlock::Heading { text, .. }
            | MarkdownBlock::Paragraph(text)
            | MarkdownBlock::Blockquote(text) => prose.push(text.clone()),
            MarkdownBlock::List { items, .. } => prose.extend(items.iter().cloned()),
            MarkdownBlock::Table { headers, .. } => prose.push(headers.join(" / ")),
            MarkdownBlock::CodeBlock { code, .. } => {
                code_lines.extend(code.lines().map(str::to_string));
            }
            MarkdownBlock::ThematicBreak => {}
        }
    }
    prose
        .into_iter()
        .map(|text| markup_plain_lines(&text).join(" "))
        .chain(code_lines.iter().map(|line| collapse_whitespace(line)))
        .filter(|line| !line.is_empty())
        .collect()
}

fn plain_lines(item: &BoardItem) -> Vec<String> {
    if is_markdown(item) {
        markdown_plain_lines(&parse_markdown(&item.content))
    } else if is_type(item, &["html", "svg"]) {
        markup_plain_lines(&item.content)
    } else {
        item.content
            .lines()
            .map(collapse_whitespace)
            .filter(|line| !line.is_empty())
            .collect()
    }
}

fn source_path(item: &BoardItem) -> Option<&std::path::Path> {
    item.source_path
        .as_deref()
        .filter(|p| !p.is_empty())
        .map(std::path::Path::new)
}

/// item のタイトル全文。付いていなければ URL・ファイル名・本文の先頭行・型名の順で補う。
#[must_use]
pub fn board_item_title(item: &BoardItem) -> String {
    if let Some(title) = item.title.as_deref().filter(|t| !t.trim().is_empty()) {
        return collapse_whitespace(title);
    }
    let derived = if is_browser_content_type(&item.content_type) {
        parse_browser_item_spec(&item.content).ok().map(|spec| {
            spec.title
                .unwrap_or_else(|| format_browser_host_label(&spec.url))
        })
    } else if is_type(item, &["image", "drawio"]) {
        source_path(item)
            .and_then(|p| p.file_name())
            .map(|name| name.to_string_lossy().into_owned())
    } else {
        plain_lines(item).into_iter().next()
    };
    derived
        .filter(|t| !t.trim().is_empty())
        .map_or_else(|| content_type_badge(item).to_string(), |t| clip(&t))
}

/// 本文が何かを 1 行で伝えるサマリ。型ごとに一番手がかりになる所を選び、タイトルの繰り返しは避ける。
#[must_use]
pub fn board_item_summary(item: &BoardItem, full_title: &str) -> String {
    let first_new = |lines: Vec<String>| {
        lines
            .into_iter()
            .find(|line| !full_title.contains(line.as_str()))
    };
    let summary = if is_browser_content_type(&item.content_type) {
        parse_browser_item_spec(&item.content)
            .ok()
            .map(|spec| spec.url)
    } else if is_type(item, &["image"]) {
        source_path(item)
            .and_then(|p| p.parent())
            .map(|dir| dir.to_string_lossy().into_owned())
    } else if is_type(item, &["drawio"]) {
        crate::drawio::parse_drawio_pages(&item.content)
            .ok()
            .map(|pages| join_labels(pages.into_iter().map(|page| page.name)))
    } else if is_type(item, &["mermaid"]) {
        mermaid_summary(&item.content)
    } else if is_type(item, &["log"]) {
        // 末尾が最新の状態。
        plain_lines(item).pop()
    } else if is_type(item, &["json"]) {
        Some(collapse_whitespace(&item.content))
    } else if is_markdown(item) {
        let blocks = parse_markdown(&item.content);
        table_summary(&blocks).or_else(|| first_new(markdown_plain_lines(&blocks)))
    } else if is_type(item, &["diff", "patch"])
        || (!is_type(item, &["html", "svg"]) && contains_diff_hunk(&item.content))
    {
        Some(diff_summary(&item.content))
    } else {
        first_new(plain_lines(item))
    };
    summary
        .map(|s| clip(&collapse_whitespace(&s)))
        .unwrap_or_default()
}

fn clip(s: &str) -> String {
    let mut chars = s.chars();
    let head: String = chars.by_ref().take(SUMMARY_MAX_CHARS).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// 名前を数個だけ並べる。
fn join_labels(labels: impl Iterator<Item = String>) -> String {
    labels.take(5).collect::<Vec<_>>().join(" · ")
}

fn table_summary(blocks: &[MarkdownBlock]) -> Option<String> {
    blocks.iter().find_map(|block| match block {
        MarkdownBlock::Table { headers, rows } => {
            Some(format!("{}（{} 行）", headers.join(" / "), rows.len()))
        }
        _ => None,
    })
}

fn diff_summary(src: &str) -> String {
    let count = |mark: char, header: &str| {
        src.lines()
            .filter(|l| l.starts_with(mark) && !l.starts_with(header))
            .count()
    };
    format!("+{} −{}", count('+', "+++ "), count('-', "--- "))
}

/// 図の中のラベル（`[…]` / `{…}` / `(…)`）を出現順に並べる。無ければ宣言の次の行。
fn mermaid_summary(src: &str) -> Option<String> {
    let body: Vec<&str> = src
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("%%"))
        .skip(1)
        .collect();
    let mut labels = Vec::new();
    for line in &body {
        let mut rest = *line;
        while let Some(open) = rest.find(['[', '{', '(']) {
            let inner = rest[open..].trim_start_matches(['[', '{', '(']);
            let Some(close) = inner.find([']', '}', ')']) else {
                break;
            };
            let label = markup_plain_lines(inner[..close].trim_matches('"')).join(" ");
            if !label.is_empty() {
                labels.push(label);
            }
            rest = inner[close..].trim_start_matches([']', '}', ')']);
        }
    }
    if labels.is_empty() {
        body.first().map(|l| (*l).to_string())
    } else {
        Some(join_labels(labels.into_iter()))
    }
}

#[must_use]
pub fn kanban_card_view(item: &BoardItem) -> KanbanCardView {
    let full_title = board_item_title(item);
    let (prefix, title) = split_title_prefix(&full_title);
    KanbanCardView {
        kind: classify_board_thumbnail(item),
        type_label: board_thumbnail_sublabel(item),
        prefix: prefix.map(str::to_string),
        title: title.to_string(),
        summary: board_item_summary(item, &full_title),
        full_title: full_title.clone(),
    }
}

/// サマリの最大文字数。1 行に切り詰めて描くので、これより長い分は見えない。
const SUMMARY_MAX_CHARS: usize = 160;

/// 再描画のたびに全 item の本文を解析しないための保持。内容が変わった item だけ作り直す。
#[derive(Default)]
pub(crate) struct KanbanCardCache {
    views: HashMap<String, (u64, Rc<KanbanCardView>)>,
}

impl KanbanCardCache {
    pub(crate) fn view(&mut self, item: &BoardItem) -> Rc<KanbanCardView> {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (
            &item.content,
            &item.content_type,
            &item.title,
            &item.source_path,
        )
            .hash(&mut hasher);
        let sig = hasher.finish();
        if let Some((cached, view)) = self.views.get(&item.id)
            && *cached == sig
        {
            return Rc::clone(view);
        }
        let view = Rc::new(kanban_card_view(item));
        self.views.insert(item.id.clone(), (sig, Rc::clone(&view)));
        view
    }

    /// Board から消えた item の分を捨てる。
    pub(crate) fn retain_items(&mut self, alive: &HashSet<&str>) {
        self.views.retain(|id, _| alive.contains(id.as_str()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(ct: &str, title: Option<&str>, content: &str) -> BoardItem {
        BoardItem {
            id: "i".to_string(),
            content: content.to_string(),
            content_type: ct.to_string(),
            title: title.map(str::to_string),
            created_at: "2026-12-26T00:00:00Z".to_string(),
            updated_at: None,
            source_path: None,
            memory_id: None,
            memory_sync_error: None,
        }
    }

    fn summary(ct: &str, title: Option<&str>, content: &str) -> String {
        kanban_card_view(&item(ct, title, content)).summary
    }

    #[test]
    fn title_prefix_is_split_at_the_first_separator() {
        for (src, prefix, title) in [
            (
                "mise タスク — ミニマムから始め直した結果",
                Some("mise タスク"),
                "ミニマムから始め直した結果",
            ),
            (
                "LPD8 → creo-ui: 中継をどこに置くか",
                Some("LPD8 → creo-ui"),
                "中継をどこに置くか",
            ),
            ("Task 5：看板", Some("Task 5"), "看板"),
            ("[Design] Board 刷新", Some("Design"), "Board 刷新"),
            ("【調査】起動が遅い", Some("調査"), "起動が遅い"),
            ("A — B: C", Some("A"), "B: C"),
        ] {
            assert_eq!(split_title_prefix(src), (prefix, title), "{src}");
        }
    }

    #[test]
    fn title_without_a_real_prefix_is_kept_whole() {
        for src in [
            "Web UI 改修キュー",
            "12:30 の記録",
            "http://localhost:3000",
            "std::mem::take の話",
            "結論:",
            "[Design]",
            "[link](https://example.com) の件",
            "これはとても長い前置きなので接頭辞とは呼べない一文である — 続き",
            "",
        ] {
            assert_eq!(split_title_prefix(src), (None, src), "{src}");
        }
    }

    #[test]
    fn markup_lines_drop_tags_scripts_comments_and_decode_entities() {
        let html = "<!doctype html><html><head><title>t</title><style>a > b {}</style></head>\
            <body><!-- 秘密 --><script>if (a < b) { x(); }</script>\
            <h1 title=\"a > b\">見出し <em>強調</em></h1>\n<p>1 &lt; 2 &amp;&nbsp;3</p></body></html>";
        assert_eq!(markup_plain_lines(html), vec!["見出し 強調", "1 < 2 & 3"]);
        // 二重に復号しない / タグでない `<` は残す / 閉じていないタグで落ちない
        assert_eq!(markup_plain_lines("&amp;lt;"), vec!["&lt;"]);
        assert_eq!(markup_plain_lines("a < b"), vec!["a < b"]);
        assert_eq!(markup_plain_lines("本文<div class=\"x"), vec!["本文"]);
        assert_eq!(markup_plain_lines("本文<style>é"), vec!["本文"]);
        // `<header>` を `<head>` と取り違えない
        assert_eq!(
            markup_plain_lines("<header>上</header><p>下</p>"),
            vec!["上", "下"]
        );
    }

    #[test]
    fn fallback_title_comes_from_the_content() {
        assert_eq!(
            board_item_title(&item("markdown", None, "\n## 設計メモ\n\n本文")),
            "設計メモ"
        );
        assert_eq!(
            board_item_title(&item("html", Some("  "), "<div>\n<h1>画面案</h1></div>")),
            "画面案"
        );
        assert_eq!(
            board_item_title(&item("text", None, "\n\n起動した\n次")),
            "起動した"
        );
        assert_eq!(board_item_title(&item("svg", None, "<svg/>")), "SVG");
        assert_eq!(board_item_title(&item("text", None, "")), "Text");
        assert_eq!(
            board_item_title(&item("url", None, "http://localhost:3000/a")),
            "localhost:3000/a"
        );
        let mut img = item("image", None, "data:image/png;base64,AAAA");
        assert_eq!(board_item_title(&img), "Image");
        img.source_path = Some("/tmp/shots/shot.png".to_string());
        assert_eq!(board_item_title(&img), "shot.png");
    }

    #[test]
    fn markdown_summary_is_plain_and_does_not_repeat_the_title() {
        assert_eq!(
            summary(
                "markdown",
                Some("設計 — 案（2026-11-04）"),
                "# 設計 — 案\n\n**太字** と `code` と [リンク](https://example.com)。\n続き"
            ),
            "太字 と code と リンク。 続き"
        );
        assert_eq!(summary("markdown", None, "# T\n\n- 一\n- 二"), "一");
        assert_eq!(
            summary("markdown", Some("T"), "<div><b>生</b> HTML</div>"),
            "生 HTML"
        );
        assert_eq!(summary("markdown", Some("T"), "# T"), "");
    }

    #[test]
    fn table_summary_names_columns_and_row_count() {
        assert_eq!(
            summary(
                "markdown",
                Some("端末"),
                "前置き\n\n| 端末 | 結果 |\n|---|---|\n| Mac | ok |\n| iPad | ok |\n"
            ),
            "端末 / 結果（2 行）"
        );
    }

    #[test]
    fn summary_follows_the_content_type() {
        assert_eq!(
            summary("html", Some("案"), "<h1>案</h1><p>左に <b>一覧</b></p>"),
            "左に 一覧"
        );
        assert_eq!(
            summary(
                "mermaid",
                Some("流れ"),
                "%% memo\nflowchart LR\nA[受付] --> B{\"判定<br/>する\"}\nB --> C[(DB)]"
            ),
            "受付 · 判定 する · DB"
        );
        assert_eq!(
            summary("mermaid", Some("列"), "sequenceDiagram\nA->>B: hi"),
            "A->>B: hi"
        );
        assert_eq!(
            summary(
                "drawio",
                Some("図"),
                "<mxfile><diagram name=\"全体\"/><diagram name=\"詳細\"/></mxfile>"
            ),
            "全体 · 詳細"
        );
        assert_eq!(summary("drawio", Some("図"), "壊れた"), "");
        assert_eq!(
            summary("browser", Some("Docs"), "https://example.com/a?b=1"),
            "https://example.com/a?b=1"
        );
        // log は末尾が最新
        assert_eq!(summary("log", Some("起動"), "start\n  ready\n\n"), "ready");
        assert_eq!(
            summary(
                "diff",
                Some("修正"),
                "--- a\n+++ b\n@@ -1 +1,2 @@\n-x\n+y\n+z"
            ),
            "+2 −1"
        );
        assert_eq!(
            summary("json", Some("応答"), "{\n  \"ok\": true\n}"),
            "{ \"ok\": true }"
        );
        let mut img = item("image", None, "data:image/png;base64,AAAA");
        assert_eq!(kanban_card_view(&img).summary, "", "data URI を出さない");
        img.source_path = Some("/tmp/shots/shot.png".to_string());
        assert_eq!(kanban_card_view(&img).summary, "/tmp/shots");
    }

    #[test]
    fn title_only_diff_keeps_the_content_summary() {
        // タイトルの `diff` は図版を Diff にするが、本文が diff でなければ増減数は出さない
        for (ct, content) in [
            ("html", "<h1>案</h1><p>左に一覧</p>"),
            ("text", "左に一覧"),
            ("code", "左に一覧"),
        ] {
            let v = kanban_card_view(&item(ct, Some("画面案 before/after diff"), content));
            assert_eq!(v.kind, BoardThumbnailKind::Diff, "{ct}");
            assert_eq!(v.summary, "左に一覧", "{ct}");
        }
        assert_eq!(summary("text", Some("T"), "@@ -1 +1 @@\n-a\n+b"), "+1 −1");
        assert_eq!(summary("patch", Some("T"), "-a\n+b\n+c"), "+2 −1");
    }

    #[test]
    fn summary_is_one_bounded_line() {
        let s = summary("text", Some("T"), &"あ".repeat(5_000));
        assert_eq!(s.chars().count(), SUMMARY_MAX_CHARS + 1);
        assert!(s.ends_with('…'));
        assert!(!summary("html", Some("T"), "<p>a\r\nb\tc</p>").contains(['\n', '\r', '\t']));
    }

    #[test]
    fn card_view_combines_kind_label_prefix_and_title() {
        let v = kanban_card_view(&item("log", Some("起動: 二回目"), "ok"));
        assert_eq!(v.kind, BoardThumbnailKind::Log);
        assert_eq!(v.type_label, "Log");
        assert_eq!(v.prefix.as_deref(), Some("起動"));
        assert_eq!(v.title, "二回目");
        assert_eq!(v.full_title, "起動: 二回目");
    }

    #[test]
    fn cache_reuses_until_the_item_changes_and_forgets_removed_items() {
        let mut cache = KanbanCardCache::default();
        let mut it = item("text", Some("T"), "一");
        let first = cache.view(&it);
        assert!(Rc::ptr_eq(&first, &cache.view(&it)));
        it.content = "二".to_string();
        assert_eq!(cache.view(&it).summary, "二");
        it.title = Some("U".to_string());
        assert_eq!(cache.view(&it).title, "U");
        it.content_type = "log".to_string();
        assert_eq!(cache.view(&it).kind, BoardThumbnailKind::Log);
        cache.retain_items(&HashSet::new());
        assert!(cache.views.is_empty());
    }
}
