//! R-Peek `Code` タブ向けの軽量シンタックスハイライタ（pure calculation）。
//!
//! 外部クレートを使わず、GPUI にも依存しない。入力は 1 ファイル分のテキスト、出力は
//! `(バイト範囲, TokenKind)` の列（昇順・非重複・UTF-8 境界上）。色への写像は描画側
//! （`buffer::rich_text` の `syntax_token_color`）が `CreoTheme` から引く。
//!
//! 不変条件の要: スパンの境界は常に ASCII バイトの位置か行末にだけ置く。
//! 非 ASCII バイト（>= 0x80）は識別子の一部として run ごと読み飛ばすので、
//! 日本語のコメント・文字列でも文字境界を割らない。
//!
//! 安全弁: 1 行が [`MAX_LINE_BYTES`] を超える行は `Plain`、全体が [`MAX_TOTAL_BYTES`] を
//! 超えるファイルは全体を `Plain` にする（minified 行や巨大ファイルで UI を止めない）。

use std::ops::Range;

/// これを超える行は色分けしない（minified / 1 行 JSON 等）。
pub const MAX_LINE_BYTES: usize = 4_000;
/// これを超えるファイルは全体を色分けしない。
pub const MAX_TOTAL_BYTES: usize = 512 * 1024;

/// セマンティックなトークン種別。`as u8` が `InlineStyle::token` の値（0 = `Plain`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum TokenKind {
    #[default]
    Plain = 0,
    Comment = 1,
    Keyword = 2,
    /// 型名、KDL のノード名、セクション見出し、リンク文字列など「名前の主役」。
    TypeOrNode = 3,
    AttributeKey = 4,
    String = 5,
    /// 数値・`true`/`false`/`null`・定数。
    NumberOrLiteral = 6,
    /// マクロ・属性・ライフタイム・タグ名・変数展開。
    MacroOrTag = 7,
    Punctuation = 8,
}

impl TokenKind {
    pub const COUNT: usize = 9;

    #[must_use]
    pub fn from_index(i: u8) -> Self {
        match i {
            1 => Self::Comment,
            2 => Self::Keyword,
            3 => Self::TypeOrNode,
            4 => Self::AttributeKey,
            5 => Self::String,
            6 => Self::NumberOrLiteral,
            7 => Self::MacroOrTag,
            8 => Self::Punctuation,
            _ => Self::Plain,
        }
    }
}

/// 対応言語。未知の拡張子は `Plain`（色分けなし）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Plain,
    Rust,
    Kdl,
    Luau,
    Js,
    Json,
    Toml,
    Markdown,
    Xml,
    Shell,
    Yaml,
    Css,
}

/// 拡張子 / ファイル名から言語を決める。
#[must_use]
pub fn detect_lang(path: &str) -> Lang {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let lower = name.to_ascii_lowercase();
    let ext = lower.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    match ext {
        "rs" => Lang::Rust,
        "kdl" => Lang::Kdl,
        "luau" | "lua" => Lang::Luau,
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "mts" | "cts" => Lang::Js,
        "json" | "jsonc" | "json5" => Lang::Json,
        "toml" => Lang::Toml,
        "lock" if lower == "cargo.lock" => Lang::Toml,
        "md" | "markdown" => Lang::Markdown,
        "xml" | "svg" | "drawio" | "html" | "htm" | "plist" => Lang::Xml,
        "sh" | "bash" | "zsh" => Lang::Shell,
        "yml" | "yaml" => Lang::Yaml,
        "css" => Lang::Css,
        _ => Lang::Plain,
    }
}

/// 行をまたぐ状態（複数行コメント・複数行文字列など）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BlockState {
    #[default]
    None,
    /// ブロックコメントの中。値は Luau の long bracket レベル（他言語は 0）。
    Block(u8),
    /// 通常文字列の中（引用符のバイト）。
    Str(u8),
    /// raw 文字列の中（`#` の数）。
    RawStr(u8),
    /// TOML の三連引用符文字列の中（引用符のバイト）。
    Triple(u8),
    /// Markdown のコードフェンスの中。
    Fence,
    /// XML タグの中。
    InTag,
    /// XML 属性値の中（引用符のバイト）。
    TagStr(u8),
}

pub type Span = (Range<usize>, TokenKind);

/// ファイル全体を色分けして、全体オフセットのスパン列を返す。
#[must_use]
pub fn highlight_document(lang: Lang, text: &str) -> Vec<Span> {
    if lang == Lang::Plain || text.len() > MAX_TOTAL_BYTES {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut state = BlockState::None;
    let mut base = 0usize;
    for line in text.split('\n') {
        // 長い行は無着色のまま状態だけ引き継ぐ（フェンスや複数行コメントの前後を反転させない）。
        if line.len() <= MAX_LINE_BYTES {
            state = scan_line(lang, line, state, base, &mut out);
        }
        base += line.len() + 1;
    }
    out
}

/// 1 行を色分けし、行内オフセットのスパン列と次行へ引き継ぐ状態を返す。
#[must_use]
pub fn highlight_line(lang: Lang, line: &str, state: BlockState) -> (Vec<Span>, BlockState) {
    let mut out = Vec::new();
    if lang == Lang::Plain || line.len() > MAX_LINE_BYTES {
        return (out, BlockState::None);
    }
    let next = scan_line(lang, line, state, 0, &mut out);
    (out, next)
}

// ---------------------------------------------------------------------------
// 共通ヘルパー
// ---------------------------------------------------------------------------

fn push(out: &mut Vec<Span>, base: usize, s: usize, e: usize, k: TokenKind) {
    if s >= e || k == TokenKind::Plain {
        return;
    }
    let (s, e) = (base + s, base + e);
    if let Some((last, lk)) = out.last_mut()
        && last.end == s
        && *lk == k
    {
        last.end = e;
        return;
    }
    out.push((s..e, k));
}

fn is_ident_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || c >= 0x80
}

fn is_ident_continue(c: u8) -> bool {
    is_ident_start(c) || c.is_ascii_digit()
}

fn ident_end(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && is_ident_continue(b[i]) {
        i += 1;
    }
    i
}

fn number_end(b: &[u8], mut i: usize) -> usize {
    while i < b.len() {
        let c = b[i];
        let is_fraction_dot = c == b'.' && b.get(i + 1).is_some_and(u8::is_ascii_digit);
        if c.is_ascii_alphanumeric() || c == b'_' || is_fraction_dot {
            i += 1;
        } else {
            break;
        }
    }
    i
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && (b[i] == b' ' || b[i] == b'\t' || b[i] == b'\r') {
        i += 1;
    }
    i
}

fn word(b: &[u8], s: usize, e: usize) -> &str {
    // 境界は ASCII か行端なので常に有効。万一に備え失敗時は空文字。
    std::str::from_utf8(&b[s..e]).unwrap_or("")
}

/// `i` は開き引用符の次。`esc` が真なら `\` で 1 文字飛ばす。戻り値は (終端, 閉じたか)。
fn string_end(b: &[u8], i: usize, q: u8, esc: bool) -> (usize, bool) {
    let mut j = i;
    while j < b.len() {
        if esc && b[j] == b'\\' {
            j += 2;
        } else if b[j] == q {
            return (j + 1, true);
        } else {
            j += 1;
        }
    }
    (b.len(), false)
}

/// `"` + `#` * h を探す（raw 文字列の終端）。戻り値は終端の次。
fn raw_end(b: &[u8], from: usize, h: usize) -> Option<usize> {
    let mut j = from;
    while j < b.len() {
        if b[j] == b'"' && (1..=h).all(|k| b.get(j + k) == Some(&b'#')) {
            return Some(j + 1 + h);
        }
        j += 1;
    }
    None
}

fn find_seq(b: &[u8], from: usize, pat: &[u8]) -> Option<usize> {
    if from >= b.len() {
        return None;
    }
    b[from..]
        .windows(pat.len())
        .position(|w| w == pat)
        .map(|p| from + p + pat.len())
}

/// ブロックコメントの終端（終端の次）。
fn block_end(lang: Lang, b: &[u8], from: usize, level: u8) -> Option<usize> {
    match lang {
        Lang::Luau => {
            let mut pat = vec![b']'];
            pat.extend(std::iter::repeat_n(b'=', level as usize));
            pat.push(b']');
            find_seq(b, from, &pat)
        }
        Lang::Xml => find_seq(b, from, b"-->"),
        _ => find_seq(b, from, b"*/"),
    }
}

fn is_all_caps(w: &str) -> bool {
    w.bytes().any(|c| c.is_ascii_uppercase())
        && w.bytes()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
}

fn is_pascal(w: &str) -> bool {
    w.as_bytes().first().is_some_and(u8::is_ascii_uppercase)
        && w.bytes().any(|c| c.is_ascii_lowercase())
}

// ---------------------------------------------------------------------------
// 行スキャナ本体
// ---------------------------------------------------------------------------

fn scan_line(
    lang: Lang,
    line: &str,
    state: BlockState,
    base: usize,
    out: &mut Vec<Span>,
) -> BlockState {
    let b = line.as_bytes();
    let n = b.len();

    // 言語専用で状態を扱うもの。
    match lang {
        Lang::Markdown => return scan_markdown(b, state, base, out),
        Lang::Xml => return scan_xml(b, state, base, out),
        _ => {}
    }

    // 共通の継続状態（ブロックコメント・文字列・raw 文字列・三連引用符）。
    let mut i = 0usize;
    match state {
        BlockState::Block(level) => match block_end(lang, b, 0, level) {
            Some(e) => {
                push(out, base, 0, e, TokenKind::Comment);
                i = e;
            }
            None => {
                push(out, base, 0, n, TokenKind::Comment);
                return state;
            }
        },
        BlockState::Str(q) => {
            let (e, closed) = string_end(b, 0, q, q != b'\'' || lang != Lang::Shell);
            push(out, base, 0, e, TokenKind::String);
            if !closed {
                return state;
            }
            i = e;
        }
        BlockState::RawStr(h) => match raw_end(b, 0, h as usize) {
            Some(e) => {
                push(out, base, 0, e, TokenKind::String);
                i = e;
            }
            None => {
                push(out, base, 0, n, TokenKind::String);
                return state;
            }
        },
        BlockState::Triple(q) => match find_seq(b, 0, &[q, q, q]) {
            Some(e) => {
                push(out, base, 0, e, TokenKind::String);
                i = e;
            }
            None => {
                push(out, base, 0, n, TokenKind::String);
                return state;
            }
        },
        _ => {}
    }

    match lang {
        Lang::Rust => scan_rust(b, i, base, out),
        Lang::Js => scan_js(b, i, base, out),
        Lang::Luau => scan_luau(b, i, base, out),
        Lang::Kdl => scan_kdl(b, i, base, out),
        Lang::Json => scan_json(b, i, base, out),
        Lang::Toml => scan_toml(b, i, base, out),
        Lang::Shell => scan_shell(b, i, base, out),
        Lang::Yaml => scan_yaml(b, i, base, out),
        Lang::Css => scan_css(b, i, base, out),
        Lang::Plain | Lang::Markdown | Lang::Xml => BlockState::None,
    }
}

// ----- Rust -----------------------------------------------------------------

const RUST_KEYWORDS: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern",
    "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref",
    "return", "self", "Self", "static", "struct", "super", "trait", "type", "unsafe", "use",
    "where", "while",
];
const RUST_PRIMITIVES: &[&str] = &[
    "u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32", "i64", "i128", "isize", "f32",
    "f64", "bool", "str", "char",
];

fn scan_rust(b: &[u8], mut i: usize, base: usize, out: &mut Vec<Span>) -> BlockState {
    let n = b.len();
    while i < n {
        let c = b[i];
        let next = b.get(i + 1).copied();
        if c == b'/' && next == Some(b'/') {
            push(out, base, i, n, TokenKind::Comment);
            return BlockState::None;
        } else if c == b'/' && next == Some(b'*') {
            match block_end(Lang::Rust, b, i + 2, 0) {
                Some(e) => {
                    push(out, base, i, e, TokenKind::Comment);
                    i = e;
                }
                None => {
                    push(out, base, i, n, TokenKind::Comment);
                    return BlockState::Block(0);
                }
            }
        } else if c == b'#'
            && (next == Some(b'[') || (next == Some(b'!') && b.get(i + 2) == Some(&b'[')))
        {
            // 属性: 対応する `]` まで。
            let mut depth = 0i32;
            let mut j = i;
            while j < n {
                match b[j] {
                    b'[' => depth += 1,
                    b']' => {
                        depth -= 1;
                        if depth == 0 {
                            j += 1;
                            break;
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            push(out, base, i, j.min(n), TokenKind::MacroOrTag);
            i = j.min(n);
        } else if c == b'"' {
            let (e, closed) = string_end(b, i + 1, b'"', true);
            push(out, base, i, e, TokenKind::String);
            if !closed {
                return BlockState::Str(b'"');
            }
            i = e;
        } else if c == b'\'' {
            if next.is_some_and(is_ident_start) {
                let k = ident_end(b, i + 1);
                if b.get(k) == Some(&b'\'') {
                    push(out, base, i, k + 1, TokenKind::String);
                    i = k + 1;
                } else {
                    push(out, base, i, k, TokenKind::MacroOrTag);
                    i = k;
                }
            } else {
                let (e, closed) = string_end(b, i + 1, b'\'', true);
                if closed {
                    push(out, base, i, e, TokenKind::String);
                    i = e;
                } else {
                    i += 1;
                }
            }
        } else if c.is_ascii_digit() {
            let e = number_end(b, i);
            push(out, base, i, e, TokenKind::NumberOrLiteral);
            i = e;
        } else if is_ident_start(c) {
            let e = ident_end(b, i);
            let w = word(b, i, e);
            // raw 文字列 r"..." / r#"..."# / br#"..."#
            if (w == "r" || w == "br") && matches!(b.get(e), Some(b'"' | b'#')) {
                let h = b[e..].iter().take_while(|&&x| x == b'#').count();
                if b.get(e + h) == Some(&b'"') {
                    match raw_end(b, e + h + 1, h) {
                        Some(end) => {
                            push(out, base, i, end, TokenKind::String);
                            i = end;
                        }
                        None => {
                            push(out, base, i, n, TokenKind::String);
                            return BlockState::RawStr(h.min(255) as u8);
                        }
                    }
                    continue;
                }
            }
            if b.get(e) == Some(&b'!') && b.get(e + 1) != Some(&b'=') {
                push(out, base, i, e + 1, TokenKind::MacroOrTag);
                i = e + 1;
                continue;
            }
            let kind = if RUST_KEYWORDS.contains(&w) {
                TokenKind::Keyword
            } else if w == "true" || w == "false" || is_all_caps(w) {
                TokenKind::NumberOrLiteral
            } else if RUST_PRIMITIVES.contains(&w) || is_pascal(w) {
                TokenKind::TypeOrNode
            } else {
                TokenKind::Plain
            };
            push(out, base, i, e, kind);
            i = e;
        } else {
            i += 1;
        }
    }
    BlockState::None
}

// ----- JS / TS --------------------------------------------------------------

const JS_KEYWORDS: &[&str] = &[
    "const",
    "let",
    "var",
    "function",
    "return",
    "if",
    "else",
    "for",
    "while",
    "do",
    "switch",
    "case",
    "default",
    "break",
    "continue",
    "new",
    "delete",
    "typeof",
    "instanceof",
    "in",
    "of",
    "class",
    "extends",
    "super",
    "this",
    "import",
    "export",
    "from",
    "as",
    "async",
    "await",
    "yield",
    "try",
    "catch",
    "finally",
    "throw",
    "interface",
    "type",
    "enum",
    "implements",
    "public",
    "private",
    "protected",
    "readonly",
    "static",
    "abstract",
    "declare",
    "namespace",
    "void",
    "keyof",
    "satisfies",
];
const JS_TYPES: &[&str] = &[
    "string", "number", "boolean", "any", "unknown", "never", "object", "symbol", "bigint",
];

fn scan_js(b: &[u8], mut i: usize, base: usize, out: &mut Vec<Span>) -> BlockState {
    let n = b.len();
    while i < n {
        let c = b[i];
        let next = b.get(i + 1).copied();
        if c == b'/' && next == Some(b'/') {
            push(out, base, i, n, TokenKind::Comment);
            return BlockState::None;
        } else if c == b'/' && next == Some(b'*') {
            match block_end(Lang::Js, b, i + 2, 0) {
                Some(e) => {
                    push(out, base, i, e, TokenKind::Comment);
                    i = e;
                }
                None => {
                    push(out, base, i, n, TokenKind::Comment);
                    return BlockState::Block(0);
                }
            }
        } else if c == b'"' || c == b'\'' || c == b'`' {
            let (e, closed) = string_end(b, i + 1, c, true);
            push(out, base, i, e, TokenKind::String);
            if !closed && c == b'`' {
                return BlockState::Str(b'`');
            }
            i = e;
        } else if c.is_ascii_digit() {
            let e = number_end(b, i);
            push(out, base, i, e, TokenKind::NumberOrLiteral);
            i = e;
        } else if is_ident_start(c) || c == b'$' {
            let mut e = i + 1;
            while e < n && (is_ident_continue(b[e]) || b[e] == b'$') {
                e += 1;
            }
            let w = word(b, i, e);
            let kind = if JS_KEYWORDS.contains(&w) {
                TokenKind::Keyword
            } else if matches!(
                w,
                "true" | "false" | "null" | "undefined" | "NaN" | "Infinity"
            ) {
                TokenKind::NumberOrLiteral
            } else if JS_TYPES.contains(&w) || is_pascal(w) {
                TokenKind::TypeOrNode
            } else {
                TokenKind::Plain
            };
            push(out, base, i, e, kind);
            i = e;
        } else {
            i += 1;
        }
    }
    BlockState::None
}

// ----- Luau / Lua -----------------------------------------------------------

const LUAU_KEYWORDS: &[&str] = &[
    "local", "function", "end", "if", "then", "elseif", "else", "for", "in", "do", "while",
    "repeat", "until", "return", "and", "or", "not", "break", "continue", "export", "type",
];

/// `[` + `=` * level + `[` の開きを読む。戻り値は (level, 開きの次)。
fn long_bracket(b: &[u8], i: usize) -> Option<(u8, usize)> {
    if b.get(i) != Some(&b'[') {
        return None;
    }
    let eq = b[i + 1..].iter().take_while(|&&x| x == b'=').count();
    (b.get(i + 1 + eq) == Some(&b'[')).then(|| (eq.min(255) as u8, i + 2 + eq))
}

fn scan_luau(b: &[u8], mut i: usize, base: usize, out: &mut Vec<Span>) -> BlockState {
    let n = b.len();
    while i < n {
        let c = b[i];
        if c == b'-' && b.get(i + 1) == Some(&b'-') {
            if let Some((level, after)) = long_bracket(b, i + 2) {
                match block_end(Lang::Luau, b, after, level) {
                    Some(e) => {
                        push(out, base, i, e, TokenKind::Comment);
                        i = e;
                        continue;
                    }
                    None => {
                        push(out, base, i, n, TokenKind::Comment);
                        return BlockState::Block(level);
                    }
                }
            }
            push(out, base, i, n, TokenKind::Comment);
            return BlockState::None;
        } else if c == b'"' || c == b'\'' || c == b'`' {
            let (e, _) = string_end(b, i + 1, c, true);
            push(out, base, i, e, TokenKind::String);
            i = e;
        } else if c.is_ascii_digit() {
            let e = number_end(b, i);
            push(out, base, i, e, TokenKind::NumberOrLiteral);
            i = e;
        } else if c == b':' {
            // 型注釈 (`x: number` / `x :: number`)。`obj:method(` は呼び出しなので型にしない。
            let double = b.get(i + 1) == Some(&b':');
            let mut j = skip_ws(b, i + if double { 2 } else { 1 });
            if j < n && is_ident_start(b[j]) {
                let e = ident_end(b, j);
                let after = skip_ws(b, e);
                let is_call = !double && matches!(b.get(after), Some(b'(' | b'"' | b'\'' | b'{'));
                if !is_call {
                    push(out, base, j, e, TokenKind::TypeOrNode);
                    j = e;
                }
            }
            i = j.max(i + 1);
        } else if is_ident_start(c) {
            let e = ident_end(b, i);
            let w = word(b, i, e);
            let kind = if LUAU_KEYWORDS.contains(&w) {
                TokenKind::Keyword
            } else if matches!(w, "true" | "false" | "nil") {
                TokenKind::NumberOrLiteral
            } else {
                TokenKind::Plain
            };
            push(out, base, i, e, kind);
            i = e;
        } else {
            i += 1;
        }
    }
    BlockState::None
}

// ----- KDL ------------------------------------------------------------------

fn kdl_ident_end(b: &[u8], mut i: usize) -> usize {
    while i < b.len()
        && !matches!(
            b[i],
            b' ' | b'\t'
                | b'\r'
                | b'\\'
                | b'/'
                | b'('
                | b')'
                | b'{'
                | b'}'
                | b';'
                | b'['
                | b']'
                | b'"'
                | b'#'
                | b'='
        )
    {
        i += 1;
    }
    i
}

fn scan_kdl(b: &[u8], mut i: usize, base: usize, out: &mut Vec<Span>) -> BlockState {
    let n = b.len();
    let mut node_start = true;
    while i < n {
        let c = b[i];
        let next = b.get(i + 1).copied();
        match c {
            b' ' | b'\t' | b'\r' => i += 1,
            b'/' if next == Some(b'/') => {
                push(out, base, i, n, TokenKind::Comment);
                return BlockState::None;
            }
            b'/' if next == Some(b'*') => match block_end(Lang::Kdl, b, i + 2, 0) {
                Some(e) => {
                    push(out, base, i, e, TokenKind::Comment);
                    i = e;
                }
                None => {
                    push(out, base, i, n, TokenKind::Comment);
                    return BlockState::Block(0);
                }
            },
            b'/' if next == Some(b'-') => {
                push(out, base, i, i + 2, TokenKind::Comment);
                i += 2;
            }
            b'{' | b'}' | b';' => {
                push(out, base, i, i + 1, TokenKind::Punctuation);
                node_start = true;
                i += 1;
            }
            b'=' | b'\\' => {
                push(out, base, i, i + 1, TokenKind::Punctuation);
                i += 1;
            }
            b'(' => {
                push(out, base, i, i + 1, TokenKind::Punctuation);
                let close = b[i + 1..]
                    .iter()
                    .position(|&x| x == b')')
                    .map(|p| i + 1 + p);
                let end = close.unwrap_or(n);
                push(out, base, i + 1, end, TokenKind::TypeOrNode);
                if let Some(cl) = close {
                    push(out, base, cl, cl + 1, TokenKind::Punctuation);
                    i = cl + 1;
                } else {
                    i = n;
                }
            }
            b'"' => {
                let (e, closed) = string_end(b, i + 1, b'"', true);
                let kind = if b.get(e) == Some(&b'=') {
                    TokenKind::AttributeKey
                } else if node_start {
                    TokenKind::TypeOrNode
                } else {
                    TokenKind::String
                };
                push(out, base, i, e, kind);
                node_start = false;
                i = e;
                if !closed {
                    return BlockState::None;
                }
            }
            b'#' => {
                let h = b[i..].iter().take_while(|&&x| x == b'#').count();
                if b.get(i + h) == Some(&b'"') {
                    match raw_end(b, i + h + 1, h) {
                        Some(e) => {
                            push(out, base, i, e, TokenKind::String);
                            i = e;
                        }
                        None => {
                            push(out, base, i, n, TokenKind::String);
                            return BlockState::RawStr(h.min(255) as u8);
                        }
                    }
                } else {
                    // #true / #false / #null / #inf / #-inf / #nan
                    let mut e = i + 1;
                    if b.get(e) == Some(&b'-') {
                        e += 1;
                    }
                    e = ident_end(b, e);
                    push(out, base, i, e, TokenKind::NumberOrLiteral);
                    i = e.max(i + 1);
                }
                node_start = false;
            }
            _ if c.is_ascii_digit()
                || ((c == b'-' || c == b'+') && next.is_some_and(|x| x.is_ascii_digit())) =>
            {
                let e = number_end(b, i + 1);
                push(out, base, i, e, TokenKind::NumberOrLiteral);
                node_start = false;
                i = e;
            }
            _ => {
                let e = kdl_ident_end(b, i).max(i + 1);
                let kind = if b.get(e) == Some(&b'=') {
                    TokenKind::AttributeKey
                } else if node_start {
                    TokenKind::TypeOrNode
                } else {
                    TokenKind::Plain
                };
                push(out, base, i, e, kind);
                node_start = false;
                i = e;
            }
        }
    }
    BlockState::None
}

// ----- JSON -----------------------------------------------------------------

fn scan_json(b: &[u8], mut i: usize, base: usize, out: &mut Vec<Span>) -> BlockState {
    let n = b.len();
    while i < n {
        let c = b[i];
        let next = b.get(i + 1).copied();
        if c == b'/' && next == Some(b'/') {
            push(out, base, i, n, TokenKind::Comment);
            return BlockState::None;
        } else if c == b'/' && next == Some(b'*') {
            match block_end(Lang::Json, b, i + 2, 0) {
                Some(e) => {
                    push(out, base, i, e, TokenKind::Comment);
                    i = e;
                }
                None => {
                    push(out, base, i, n, TokenKind::Comment);
                    return BlockState::Block(0);
                }
            }
        } else if c == b'"' {
            let (e, _) = string_end(b, i + 1, b'"', true);
            let k = skip_ws(b, e);
            let kind = if b.get(k) == Some(&b':') {
                TokenKind::AttributeKey
            } else {
                TokenKind::String
            };
            push(out, base, i, e, kind);
            i = e;
        } else if c.is_ascii_digit() || (c == b'-' && next.is_some_and(|x| x.is_ascii_digit())) {
            let e = number_end(b, i + 1);
            push(out, base, i, e, TokenKind::NumberOrLiteral);
            i = e;
        } else if c.is_ascii_alphabetic() {
            let e = ident_end(b, i);
            if matches!(word(b, i, e), "true" | "false" | "null") {
                push(out, base, i, e, TokenKind::NumberOrLiteral);
            }
            i = e;
        } else {
            i += 1;
        }
    }
    BlockState::None
}

// ----- TOML -----------------------------------------------------------------

/// TOML の値部分を `i` から行末まで走査する。
fn scan_toml_value(b: &[u8], mut i: usize, base: usize, out: &mut Vec<Span>) -> BlockState {
    let n = b.len();
    while i < n {
        let c = b[i];
        if c == b'#' {
            push(out, base, i, n, TokenKind::Comment);
            return BlockState::None;
        } else if (c == b'"' || c == b'\'') && b.get(i + 1) == Some(&c) && b.get(i + 2) == Some(&c)
        {
            match find_seq(b, i + 3, &[c, c, c]) {
                Some(e) => {
                    push(out, base, i, e, TokenKind::String);
                    i = e;
                }
                None => {
                    push(out, base, i, n, TokenKind::String);
                    return BlockState::Triple(c);
                }
            }
        } else if c == b'"' || c == b'\'' {
            let (e, _) = string_end(b, i + 1, c, c == b'"');
            push(out, base, i, e, TokenKind::String);
            i = e;
        } else if c.is_ascii_digit()
            || ((c == b'-' || c == b'+') && b.get(i + 1).is_some_and(u8::is_ascii_digit))
        {
            let e = number_end(b, i + 1);
            push(out, base, i, e, TokenKind::NumberOrLiteral);
            i = e;
        } else if c.is_ascii_alphabetic() {
            let e = ident_end(b, i);
            if matches!(word(b, i, e), "true" | "false" | "inf" | "nan") {
                push(out, base, i, e, TokenKind::NumberOrLiteral);
            }
            i = e;
        } else {
            i += 1;
        }
    }
    BlockState::None
}

fn scan_toml(b: &[u8], i: usize, base: usize, out: &mut Vec<Span>) -> BlockState {
    let n = b.len();
    let s = skip_ws(b, i);
    if s >= n {
        return BlockState::None;
    }
    if b[s] == b'#' {
        push(out, base, s, n, TokenKind::Comment);
        return BlockState::None;
    }
    if b[s] == b'[' {
        let close = b[s..].iter().position(|&x| x == b']').map_or(n, |p| s + p);
        let mut e = close;
        while e < n && b[e] == b']' {
            e += 1;
        }
        push(out, base, s, e, TokenKind::TypeOrNode);
        return scan_toml_value(b, e, base, out);
    }
    // `key = value`: 引用符の外の最初の `=` を探す。
    let mut j = s;
    let mut eq = None;
    while j < n {
        match b[j] {
            b'"' | b'\'' => j = string_end(b, j + 1, b[j], b[j] == b'"').0,
            b'=' => {
                eq = Some(j);
                break;
            }
            b'#' => break,
            _ => j += 1,
        }
    }
    match eq {
        Some(e) => {
            let mut ke = e;
            while ke > s && matches!(b[ke - 1], b' ' | b'\t') {
                ke -= 1;
            }
            push(out, base, s, ke, TokenKind::AttributeKey);
            push(out, base, e, e + 1, TokenKind::Punctuation);
            scan_toml_value(b, e + 1, base, out)
        }
        None => scan_toml_value(b, s, base, out),
    }
}

// ----- Shell ----------------------------------------------------------------

const SHELL_KEYWORDS: &[&str] = &[
    "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done", "case", "esac",
    "in", "function", "return", "export", "local", "set", "unset", "readonly", "exit", "break",
    "continue", "source",
];

fn scan_shell(b: &[u8], mut i: usize, base: usize, out: &mut Vec<Span>) -> BlockState {
    let n = b.len();
    while i < n {
        let c = b[i];
        let prev_ws = i == 0 || matches!(b[i - 1], b' ' | b'\t');
        if c == b'#' && prev_ws {
            push(out, base, i, n, TokenKind::Comment);
            return BlockState::None;
        } else if c == b'"' || c == b'\'' {
            let (e, closed) = string_end(b, i + 1, c, c == b'"');
            push(out, base, i, e, TokenKind::String);
            if !closed {
                return BlockState::Str(c);
            }
            i = e;
        } else if c == b'$' {
            let e = match b.get(i + 1) {
                Some(b'{') => b[i..]
                    .iter()
                    .position(|&x| x == b'}')
                    .map_or(n, |p| i + p + 1),
                Some(&x) if is_ident_start(x) => ident_end(b, i + 1),
                Some(&x) if x.is_ascii_digit() || matches!(x, b'@' | b'*' | b'?' | b'#' | b'$') => {
                    i + 2
                }
                _ => i + 1,
            };
            push(out, base, i, e, TokenKind::MacroOrTag);
            i = e;
        } else if c == b'-'
            && prev_ws
            && b.get(i + 1)
                .is_some_and(|&x| x == b'-' || x.is_ascii_alphabetic())
        {
            let mut e = i + 1;
            while e < n && (is_ident_continue(b[e]) || b[e] == b'-') {
                e += 1;
            }
            push(out, base, i, e, TokenKind::AttributeKey);
            i = e;
        } else if c.is_ascii_digit() {
            let e = number_end(b, i);
            push(out, base, i, e, TokenKind::NumberOrLiteral);
            i = e;
        } else if is_ident_start(c) {
            let e = ident_end(b, i);
            if SHELL_KEYWORDS.contains(&word(b, i, e)) {
                push(out, base, i, e, TokenKind::Keyword);
            }
            i = e;
        } else {
            i += 1;
        }
    }
    BlockState::None
}

// ----- YAML -----------------------------------------------------------------

fn scan_yaml(b: &[u8], i: usize, base: usize, out: &mut Vec<Span>) -> BlockState {
    let n = b.len();
    let mut s = skip_ws(b, i);
    if s >= n {
        return BlockState::None;
    }
    if b[s] == b'#' {
        push(out, base, s, n, TokenKind::Comment);
        return BlockState::None;
    }
    if (b[s..].starts_with(b"---") || b[s..].starts_with(b"...")) && s + 3 >= n.min(s + 4) {
        push(out, base, s, s + 3, TokenKind::Punctuation);
        s += 3;
    }
    if s < n && b[s] == b'-' && b.get(s + 1).is_none_or(|&x| x == b' ') {
        push(out, base, s, s + 1, TokenKind::Punctuation);
        s = skip_ws(b, s + 1);
    }
    // `key:`（引用符の外で、後ろが空白か行末の `:`）
    let mut j = s;
    let mut colon = None;
    while j < n {
        match b[j] {
            b'"' | b'\'' => j = string_end(b, j + 1, b[j], b[j] == b'"').0,
            b':' if b.get(j + 1).is_none_or(|&x| x == b' ' || x == b'\r') => {
                colon = Some(j);
                break;
            }
            b'#' if j > s && b[j - 1] == b' ' => break,
            _ => j += 1,
        }
    }
    let mut i = s;
    if let Some(cp) = colon {
        push(out, base, s, cp, TokenKind::AttributeKey);
        push(out, base, cp, cp + 1, TokenKind::Punctuation);
        i = cp + 1;
    }
    while i < n {
        let c = b[i];
        if c == b'#' && (i == 0 || b[i - 1] == b' ') {
            push(out, base, i, n, TokenKind::Comment);
            return BlockState::None;
        } else if c == b'"' || c == b'\'' {
            let (e, _) = string_end(b, i + 1, c, c == b'"');
            push(out, base, i, e, TokenKind::String);
            i = e;
        } else if matches!(c, b'&' | b'*' | b'!')
            && b.get(i + 1).is_some_and(|&x| is_ident_start(x))
        {
            let e = ident_end(b, i + 1);
            push(out, base, i, e, TokenKind::MacroOrTag);
            i = e;
        } else if c.is_ascii_digit() {
            let e = number_end(b, i);
            push(out, base, i, e, TokenKind::NumberOrLiteral);
            i = e;
        } else if is_ident_start(c) {
            let e = ident_end(b, i);
            if matches!(word(b, i, e), "true" | "false" | "null" | "yes" | "no") {
                push(out, base, i, e, TokenKind::NumberOrLiteral);
            }
            i = e;
        } else {
            i += 1;
        }
    }
    BlockState::None
}

// ----- CSS ------------------------------------------------------------------

fn scan_css(b: &[u8], mut i: usize, base: usize, out: &mut Vec<Span>) -> BlockState {
    let n = b.len();
    while i < n {
        let c = b[i];
        let next = b.get(i + 1).copied();
        if c == b'/' && next == Some(b'*') {
            match block_end(Lang::Css, b, i + 2, 0) {
                Some(e) => {
                    push(out, base, i, e, TokenKind::Comment);
                    i = e;
                }
                None => {
                    push(out, base, i, n, TokenKind::Comment);
                    return BlockState::Block(0);
                }
            }
        } else if c == b'"' || c == b'\'' {
            let (e, _) = string_end(b, i + 1, c, true);
            push(out, base, i, e, TokenKind::String);
            i = e;
        } else if c == b'@' && next.is_some_and(is_ident_start) {
            let e = ident_end(b, i + 1);
            push(out, base, i, e, TokenKind::MacroOrTag);
            i = e;
        } else if c == b'#' && next.is_some_and(|x| x.is_ascii_alphanumeric()) {
            let e = ident_end(b, i + 1);
            let hex = e - i - 1;
            let is_color =
                matches!(hex, 3 | 4 | 6 | 8) && b[i + 1..e].iter().all(u8::is_ascii_hexdigit);
            push(
                out,
                base,
                i,
                e,
                if is_color {
                    TokenKind::NumberOrLiteral
                } else {
                    TokenKind::TypeOrNode
                },
            );
            i = e;
        } else if c == b'.' && next.is_some_and(is_ident_start) {
            let e = ident_end(b, i + 1);
            push(out, base, i, e, TokenKind::TypeOrNode);
            i = e;
        } else if c == b'!' && b[i + 1..].starts_with(b"important") {
            push(out, base, i, i + 10, TokenKind::Keyword);
            i += 10;
        } else if c.is_ascii_digit()
            || ((c == b'-' || c == b'.') && next.is_some_and(|x| x.is_ascii_digit()))
        {
            let mut e = number_end(b, i + 1);
            if b.get(e) == Some(&b'%') {
                e += 1;
            }
            push(out, base, i, e, TokenKind::NumberOrLiteral);
            i = e;
        } else if is_ident_start(c)
            || (c == b'-' && next.is_some_and(|x| x == b'-' || is_ident_start(x)))
        {
            let mut e = i + 1;
            while e < n && (is_ident_continue(b[e]) || b[e] == b'-') {
                e += 1;
            }
            // プロパティ判定: `name:` の後ろが英字でない（`a:hover` を除く）
            let is_prop = b.get(e) == Some(&b':')
                && b.get(e + 1)
                    .is_none_or(|&x| !x.is_ascii_alphabetic() && x != b':');
            if is_prop {
                push(out, base, i, e, TokenKind::AttributeKey);
            }
            i = e;
        } else {
            i += 1;
        }
    }
    BlockState::None
}

// ----- XML / HTML / SVG / drawio -------------------------------------------

fn xml_name_end(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && (is_ident_continue(b[i]) || matches!(b[i], b':' | b'-' | b'.')) {
        i += 1;
    }
    i
}

fn scan_xml(b: &[u8], state: BlockState, base: usize, out: &mut Vec<Span>) -> BlockState {
    let n = b.len();
    let mut i = 0usize;
    let mut in_tag = false;
    match state {
        BlockState::Block(level) => match block_end(Lang::Xml, b, 0, level) {
            Some(e) => {
                push(out, base, 0, e, TokenKind::Comment);
                i = e;
            }
            None => {
                push(out, base, 0, n, TokenKind::Comment);
                return state;
            }
        },
        BlockState::TagStr(q) => {
            let (e, closed) = string_end(b, 0, q, false);
            push(out, base, 0, e, TokenKind::String);
            if !closed {
                return state;
            }
            i = e;
            in_tag = true;
        }
        BlockState::InTag => in_tag = true,
        _ => {}
    }
    while i < n {
        let c = b[i];
        if !in_tag {
            if c == b'<' {
                if b[i..].starts_with(b"<!--") {
                    match block_end(Lang::Xml, b, i + 4, 0) {
                        Some(e) => {
                            push(out, base, i, e, TokenKind::Comment);
                            i = e;
                        }
                        None => {
                            push(out, base, i, n, TokenKind::Comment);
                            return BlockState::Block(0);
                        }
                    }
                    continue;
                }
                let mut j = i + 1;
                if matches!(b.get(j), Some(b'/' | b'?' | b'!')) {
                    j += 1;
                }
                push(out, base, i, j, TokenKind::Punctuation);
                let e = xml_name_end(b, j);
                push(out, base, j, e, TokenKind::MacroOrTag);
                i = e.max(j);
                in_tag = true;
            } else if c == b'&' {
                let e = b[i..]
                    .iter()
                    .take(12)
                    .position(|&x| x == b';')
                    .map_or(i + 1, |p| i + p + 1);
                push(
                    out,
                    base,
                    i,
                    e,
                    if e > i + 1 {
                        TokenKind::NumberOrLiteral
                    } else {
                        TokenKind::Plain
                    },
                );
                i = e;
            } else {
                i += 1;
            }
        } else if c == b'>' {
            push(out, base, i, i + 1, TokenKind::Punctuation);
            in_tag = false;
            i += 1;
        } else if matches!(c, b'/' | b'?' | b'=') {
            push(out, base, i, i + 1, TokenKind::Punctuation);
            i += 1;
        } else if c == b'"' || c == b'\'' {
            let (e, closed) = string_end(b, i + 1, c, false);
            push(out, base, i, e, TokenKind::String);
            if !closed {
                return BlockState::TagStr(c);
            }
            i = e;
        } else if is_ident_start(c) {
            let e = xml_name_end(b, i);
            push(out, base, i, e, TokenKind::AttributeKey);
            i = e;
        } else {
            i += 1;
        }
    }
    if in_tag {
        BlockState::InTag
    } else {
        BlockState::None
    }
}

// ----- Markdown -------------------------------------------------------------

fn is_fence(b: &[u8], s: usize) -> bool {
    b[s..].starts_with(b"```") || b[s..].starts_with(b"~~~")
}

fn scan_markdown(b: &[u8], state: BlockState, base: usize, out: &mut Vec<Span>) -> BlockState {
    let n = b.len();
    let s = skip_ws(b, 0);
    if state == BlockState::Fence {
        if s < n && is_fence(b, s) {
            push(out, base, s, n, TokenKind::MacroOrTag);
            return BlockState::None;
        }
        return BlockState::Fence;
    }
    if s < n && is_fence(b, s) {
        push(out, base, s, n, TokenKind::MacroOrTag);
        return BlockState::Fence;
    }
    if s < n && b[s] == b'#' {
        let hashes = b[s..].iter().take_while(|&&x| x == b'#').count();
        if hashes <= 6 && b.get(s + hashes).is_none_or(|&x| x == b' ') {
            push(out, base, s, n, TokenKind::Keyword);
            return BlockState::None;
        }
    }
    let mut i = s;
    // 引用 / 箇条書きマーカー
    if i < n && b[i] == b'>' {
        push(out, base, i, i + 1, TokenKind::Punctuation);
        i = skip_ws(b, i + 1);
    }
    if i < n && matches!(b[i], b'-' | b'*' | b'+') && b.get(i + 1) == Some(&b' ') {
        push(out, base, i, i + 1, TokenKind::Punctuation);
        i += 1;
    } else {
        let d = b[i..].iter().take_while(|x| x.is_ascii_digit()).count();
        if d > 0 && matches!(b.get(i + d), Some(b'.' | b')')) && b.get(i + d + 1) == Some(&b' ') {
            push(out, base, i, i + d + 1, TokenKind::Punctuation);
            i += d + 1;
        }
    }
    while i < n {
        let c = b[i];
        match c {
            b'`' => {
                let run = b[i..].iter().take_while(|&&x| x == b'`').count();
                let pat = vec![b'`'; run];
                match find_seq(b, i + run, &pat) {
                    Some(e) => {
                        push(out, base, i, e, TokenKind::String);
                        i = e;
                    }
                    None => i += run,
                }
            }
            b'*' | b'_' => {
                let run = if b.get(i + 1) == Some(&c) { 2 } else { 1 };
                let prev_alnum = i > 0 && b[i - 1].is_ascii_alphanumeric();
                let opens = b.get(i + run).is_some_and(|&x| x != b' ');
                if opens && !(c == b'_' && prev_alnum) {
                    let pat = vec![c; run];
                    if let Some(e) = find_seq(b, i + run + 1, &pat) {
                        push(out, base, i, e, TokenKind::AttributeKey);
                        i = e;
                        continue;
                    }
                }
                i += run;
            }
            b'[' => {
                let close = b[i + 1..]
                    .iter()
                    .position(|&x| x == b']')
                    .map(|p| i + 1 + p);
                let link = close.filter(|&cl| b.get(cl + 1) == Some(&b'('));
                match link.and_then(|cl| {
                    b[cl + 2..]
                        .iter()
                        .position(|&x| x == b')')
                        .map(|p| (cl, cl + 2 + p))
                }) {
                    Some((cl, pe)) => {
                        push(out, base, i, cl + 1, TokenKind::TypeOrNode);
                        push(out, base, cl + 1, pe + 1, TokenKind::Comment);
                        i = pe + 1;
                    }
                    None => i += 1,
                }
            }
            _ => i += 1,
        }
    }
    BlockState::None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// スパン列を (切り出した文字列, 種別) に直す。
    fn toks(lang: Lang, text: &str) -> Vec<(String, TokenKind)> {
        highlight_document(lang, text)
            .into_iter()
            .map(|(r, k)| (text[r].to_string(), k))
            .collect()
    }

    fn has(t: &[(String, TokenKind)], s: &str, k: TokenKind) -> bool {
        t.iter().any(|(x, kk)| x == s && *kk == k)
    }

    /// 全言語共通の不変条件: 昇順・非重複・UTF-8 境界・範囲内。
    fn assert_invariants(lang: Lang, text: &str) {
        let spans = highlight_document(lang, text);
        let mut prev_end = 0;
        for (r, k) in &spans {
            assert_ne!(*k, TokenKind::Plain);
            assert!(r.start < r.end, "空スパン {r:?}");
            assert!(r.start >= prev_end, "重複/逆順 {r:?} (prev_end {prev_end})");
            assert!(r.end <= text.len());
            assert!(text.is_char_boundary(r.start), "start 境界 {r:?}");
            assert!(text.is_char_boundary(r.end), "end 境界 {r:?}");
            prev_end = r.end;
        }
    }

    #[test]
    fn detect_lang_by_extension() {
        assert_eq!(detect_lang("a/b/main.rs"), Lang::Rust);
        assert_eq!(detect_lang(".vp.kdl"), Lang::Kdl);
        assert_eq!(detect_lang("x.LUAU"), Lang::Luau);
        assert_eq!(detect_lang("x.tsx"), Lang::Js);
        assert_eq!(detect_lang("diagram.drawio"), Lang::Xml);
        assert_eq!(detect_lang("Cargo.lock"), Lang::Toml);
        assert_eq!(detect_lang("bun.lock"), Lang::Plain);
        assert_eq!(detect_lang("README"), Lang::Plain);
        assert_eq!(detect_lang("a.unknownext"), Lang::Plain);
    }

    #[test]
    fn rust_tokens() {
        let src = "#[derive(Debug)]\npub fn f<'a>(x: u8) -> Foo {\n    let s = \"hi\"; // c\n    println!(\"{}\", 42);\n}";
        let t = toks(Lang::Rust, src);
        assert!(has(&t, "#[derive(Debug)]", TokenKind::MacroOrTag));
        assert!(has(&t, "pub", TokenKind::Keyword));
        assert!(has(&t, "fn", TokenKind::Keyword));
        assert!(has(&t, "'a", TokenKind::MacroOrTag));
        assert!(has(&t, "u8", TokenKind::TypeOrNode));
        assert!(has(&t, "Foo", TokenKind::TypeOrNode));
        assert!(has(&t, "let", TokenKind::Keyword));
        assert!(has(&t, "\"hi\"", TokenKind::String));
        assert!(has(&t, "// c", TokenKind::Comment));
        assert!(has(&t, "println!", TokenKind::MacroOrTag));
        assert!(has(&t, "42", TokenKind::NumberOrLiteral));
        assert_invariants(Lang::Rust, src);
    }

    #[test]
    fn rust_block_comment_spans_lines_and_raw_string() {
        let src = "/* a\nb */ let x = 1;\nlet r = r#\"q\"#;\n'x'";
        let t = toks(Lang::Rust, src);
        assert!(has(&t, "/* a", TokenKind::Comment));
        assert!(has(&t, "b */", TokenKind::Comment));
        assert!(has(&t, "let", TokenKind::Keyword));
        assert!(has(&t, "r#\"q\"#", TokenKind::String));
        assert!(has(&t, "'x'", TokenKind::String));
        assert_invariants(Lang::Rust, src);
    }

    #[test]
    fn rust_constants_and_literals() {
        let t = toks(Lang::Rust, "const MAX_LEN: usize = 4; let b = true;");
        assert!(has(&t, "MAX_LEN", TokenKind::NumberOrLiteral));
        assert!(has(&t, "true", TokenKind::NumberOrLiteral));
        assert!(has(&t, "usize", TokenKind::TypeOrNode));
    }

    #[test]
    fn kdl_tokens() {
        let src = "node title=\"VP\" on=#true count=3 {\n    child 1.5 // c\n    /- skipped\n    (u8)typed 7\n}";
        let t = toks(Lang::Kdl, src);
        assert!(has(&t, "node", TokenKind::TypeOrNode));
        assert!(has(&t, "title", TokenKind::AttributeKey));
        assert!(has(&t, "\"VP\"", TokenKind::String));
        assert!(has(&t, "#true", TokenKind::NumberOrLiteral));
        assert!(has(&t, "3", TokenKind::NumberOrLiteral));
        assert!(has(&t, "child", TokenKind::TypeOrNode));
        assert!(has(&t, "1.5", TokenKind::NumberOrLiteral));
        assert!(has(&t, "// c", TokenKind::Comment));
        assert!(has(&t, "/-", TokenKind::Comment));
        assert!(has(&t, "u8", TokenKind::TypeOrNode));
        assert!(has(&t, "typed", TokenKind::TypeOrNode));
        assert!(
            t.iter()
                .any(|(s, k)| s.contains('{') && *k == TokenKind::Punctuation)
        );
        assert_invariants(Lang::Kdl, src);
    }

    #[test]
    fn kdl_raw_string_multiline_and_block_comment() {
        let src = "a #\"x\ny\"# 1\n/* c\nd */ b";
        let t = toks(Lang::Kdl, src);
        assert!(has(&t, "#\"x", TokenKind::String));
        assert!(has(&t, "y\"#", TokenKind::String));
        assert!(has(&t, "/* c", TokenKind::Comment));
        assert!(has(&t, "d */", TokenKind::Comment));
        assert_invariants(Lang::Kdl, src);
    }

    #[test]
    fn luau_tokens() {
        let src = "local function f(x: number): string\n  -- c\n  return \"s\" .. 1 end\n--[[ a\nb ]] local y = nil";
        let t = toks(Lang::Luau, src);
        assert!(has(&t, "local", TokenKind::Keyword));
        assert!(has(&t, "function", TokenKind::Keyword));
        assert!(has(&t, "number", TokenKind::TypeOrNode));
        assert!(has(&t, "string", TokenKind::TypeOrNode));
        assert!(has(&t, "-- c", TokenKind::Comment));
        assert!(has(&t, "\"s\"", TokenKind::String));
        assert!(has(&t, "1", TokenKind::NumberOrLiteral));
        assert!(has(&t, "--[[ a", TokenKind::Comment));
        assert!(has(&t, "b ]]", TokenKind::Comment));
        assert!(has(&t, "nil", TokenKind::NumberOrLiteral));
        assert_invariants(Lang::Luau, src);
    }

    #[test]
    fn luau_method_call_is_not_a_type() {
        let t = toks(Lang::Luau, "obj:method(1)");
        assert!(!has(&t, "method", TokenKind::TypeOrNode));
    }

    #[test]
    fn json_keys_and_values() {
        let src = "{\"a\": [1, -2.5, true, null], \"b\": \"x\"} // c";
        let t = toks(Lang::Json, src);
        assert!(has(&t, "\"a\"", TokenKind::AttributeKey));
        assert!(has(&t, "\"b\"", TokenKind::AttributeKey));
        assert!(has(&t, "\"x\"", TokenKind::String));
        assert!(has(&t, "1", TokenKind::NumberOrLiteral));
        assert!(has(&t, "-2.5", TokenKind::NumberOrLiteral));
        assert!(has(&t, "true", TokenKind::NumberOrLiteral));
        assert!(has(&t, "null", TokenKind::NumberOrLiteral));
        assert!(has(&t, "// c", TokenKind::Comment));
        assert_invariants(Lang::Json, src);
    }

    #[test]
    fn toml_tokens() {
        let src = "# c\n[package]\nname = \"vp\"\nn = 3 # t\n[[bin]]\nok = true";
        let t = toks(Lang::Toml, src);
        assert!(has(&t, "# c", TokenKind::Comment));
        assert!(has(&t, "[package]", TokenKind::TypeOrNode));
        assert!(has(&t, "name", TokenKind::AttributeKey));
        assert!(has(&t, "\"vp\"", TokenKind::String));
        assert!(has(&t, "3", TokenKind::NumberOrLiteral));
        assert!(has(&t, "# t", TokenKind::Comment));
        assert!(has(&t, "[[bin]]", TokenKind::TypeOrNode));
        assert!(has(&t, "true", TokenKind::NumberOrLiteral));
        assert_invariants(Lang::Toml, src);
    }

    #[test]
    fn xml_drawio_tokens() {
        let src = "<!-- c -->\n<mxCell id=\"2\" value=\"a&amp;b\" vertex=\"1\">\n  <mxGeometry as=\"geometry\"/>\n</mxCell>";
        let t = toks(Lang::Xml, src);
        assert!(has(&t, "<!-- c -->", TokenKind::Comment));
        assert!(has(&t, "mxCell", TokenKind::MacroOrTag));
        assert!(has(&t, "id", TokenKind::AttributeKey));
        assert!(has(&t, "\"2\"", TokenKind::String));
        assert!(has(&t, "vertex", TokenKind::AttributeKey));
        assert!(has(&t, "mxGeometry", TokenKind::MacroOrTag));
        assert!(has(&t, "as", TokenKind::AttributeKey));
        assert_invariants(Lang::Xml, src);
    }

    #[test]
    fn xml_comment_and_attr_span_lines() {
        let src = "<!-- a\nb -->\n<x a=\"1\n2\" b=\"c\">";
        let t = toks(Lang::Xml, src);
        assert!(has(&t, "<!-- a", TokenKind::Comment));
        assert!(has(&t, "b -->", TokenKind::Comment));
        assert!(has(&t, "\"1", TokenKind::String));
        assert!(has(&t, "2\"", TokenKind::String));
        assert!(has(&t, "b", TokenKind::AttributeKey));
        assert_invariants(Lang::Xml, src);
    }

    #[test]
    fn markdown_tokens() {
        let src = "# Title\n- item `code` **bold** [t](http://x)\n```rust\nlet x;\n```\nplain";
        let t = toks(Lang::Markdown, src);
        assert!(has(&t, "# Title", TokenKind::Keyword));
        assert!(has(&t, "`code`", TokenKind::String));
        assert!(has(&t, "**bold**", TokenKind::AttributeKey));
        assert!(has(&t, "[t]", TokenKind::TypeOrNode));
        assert!(has(&t, "(http://x)", TokenKind::Comment));
        assert!(has(&t, "```rust", TokenKind::MacroOrTag));
        // フェンス内は色分けしない（`let x;` は出てこない）。
        assert!(!t.iter().any(|(s, _)| s.contains("let x")));
        assert_invariants(Lang::Markdown, src);
    }

    #[test]
    fn js_shell_yaml_css_basics() {
        let js = toks(Lang::Js, "const a: string = `t`; // c\n/* x */ let n = 1;");
        assert!(has(&js, "const", TokenKind::Keyword));
        assert!(has(&js, "string", TokenKind::TypeOrNode));
        assert!(has(&js, "`t`", TokenKind::String));
        assert!(has(&js, "// c", TokenKind::Comment));
        assert!(has(&js, "/* x */", TokenKind::Comment));

        let sh = toks(
            Lang::Shell,
            "if [ -f \"$X\" ]; then echo $HOME --flag # c\nfi",
        );
        assert!(has(&sh, "if", TokenKind::Keyword));
        assert!(has(&sh, "$HOME", TokenKind::MacroOrTag));
        assert!(has(&sh, "--flag", TokenKind::AttributeKey));
        assert!(has(&sh, "# c", TokenKind::Comment));
        assert!(has(&sh, "fi", TokenKind::Keyword));

        let y = toks(Lang::Yaml, "# c\nname: vp\nitems:\n  - on: true\n    n: 3");
        assert!(has(&y, "# c", TokenKind::Comment));
        assert!(has(&y, "name", TokenKind::AttributeKey));
        assert!(has(&y, "on", TokenKind::AttributeKey));
        assert!(has(&y, "true", TokenKind::NumberOrLiteral));
        assert!(has(&y, "3", TokenKind::NumberOrLiteral));

        let css = toks(Lang::Css, ".a { color: #fff; margin: 0 10px; } a:hover {}");
        assert!(has(&css, ".a", TokenKind::TypeOrNode));
        assert!(has(&css, "color", TokenKind::AttributeKey));
        assert!(has(&css, "#fff", TokenKind::NumberOrLiteral));
        assert!(has(&css, "10px", TokenKind::NumberOrLiteral));
        assert!(!has(&css, "a", TokenKind::AttributeKey));
    }

    #[test]
    fn multibyte_never_splits_char_boundaries() {
        let cases: &[(Lang, &str)] = &[
            (
                Lang::Rust,
                "// 日本語コメント\nlet s = \"あいう\"; /* 複数\n行 */ let 変数 = 'あ';",
            ),
            (
                Lang::Kdl,
                "ノード 名前=\"値\" // 日本語\n子 #\"生\n文字列\"#",
            ),
            (
                Lang::Luau,
                "local 変数 = \"文字列\" -- コメント\n--[[ 複数\n行 ]]",
            ),
            (Lang::Json, "{\"キー\": \"値\", \"n\": 1}"),
            (Lang::Toml, "キー = \"値\" # コメント\n[見出し]"),
            (
                Lang::Xml,
                "<タグ 属性=\"値\">本文&amp;日本語</タグ><!-- コメント -->",
            ),
            (
                Lang::Markdown,
                "# 見出し\n- **強調** `コード` [リンク](http://例)",
            ),
            (Lang::Yaml, "キー: 値 # コメント\n- あ: \"い\""),
            (Lang::Css, ".クラス { color: red; } /* コメント */"),
            (Lang::Shell, "echo \"日本語\" # コメント $変数"),
            (Lang::Js, "const 名前 = `テンプレ`; // コメント"),
        ];
        for (lang, src) in cases {
            assert_invariants(*lang, src);
        }
    }

    #[test]
    fn spans_are_ascending_and_non_overlapping_for_garbage_input() {
        let garbage = "\"unterminated\n'x\n/* open\n<!-- open\n#\"raw\n--[==[ open\n[[\n```\n\\\\\n\u{3042}\"\u{3042}";
        for lang in [
            Lang::Rust,
            Lang::Kdl,
            Lang::Luau,
            Lang::Js,
            Lang::Json,
            Lang::Toml,
            Lang::Markdown,
            Lang::Xml,
            Lang::Shell,
            Lang::Yaml,
            Lang::Css,
        ] {
            assert_invariants(lang, garbage);
        }
    }

    #[test]
    fn very_long_line_falls_back_to_plain() {
        let long = format!("let s = \"{}\";", "x".repeat(MAX_LINE_BYTES + 10));
        assert!(highlight_document(Lang::Rust, &long).is_empty());
        // 長い行の前後の通常行は色分けされる。
        let src = format!("let a = 1;\n{long}\nlet b = 2;");
        let t = toks(Lang::Rust, &src);
        assert!(has(&t, "let", TokenKind::Keyword));
        assert!(t.iter().filter(|(s, _)| s == "let").count() == 2);
        assert!(!t.iter().any(|(s, _)| s.len() > MAX_LINE_BYTES));
    }

    #[test]
    fn long_line_keeps_fence_state_for_following_lines() {
        let src = format!(
            "```json\n{}\n```\n# Heading",
            "x".repeat(MAX_LINE_BYTES + 1)
        );
        let t = toks(Lang::Markdown, &src);
        assert!(has(&t, "# Heading", TokenKind::Keyword));
    }

    #[test]
    fn huge_file_and_plain_lang_return_no_spans() {
        let huge = "let a = 1;\n".repeat(MAX_TOTAL_BYTES / 10);
        assert!(huge.len() > MAX_TOTAL_BYTES);
        assert!(highlight_document(Lang::Rust, &huge).is_empty());
        assert!(highlight_document(Lang::Plain, "let a = 1;").is_empty());
    }

    #[test]
    fn highlight_line_carries_block_state() {
        let (s1, st1) = highlight_line(Lang::Rust, "/* open", BlockState::None);
        assert_eq!(s1, vec![(0..7, TokenKind::Comment)]);
        assert_eq!(st1, BlockState::Block(0));
        let (s2, st2) = highlight_line(Lang::Rust, "close */ fn", st1);
        assert_eq!(s2[0], (0..8, TokenKind::Comment));
        assert!(
            s2.iter()
                .any(|(r, k)| *r == (9..11) && *k == TokenKind::Keyword)
        );
        assert_eq!(st2, BlockState::None);
    }

    #[test]
    fn token_kind_index_round_trips() {
        for i in 0..TokenKind::COUNT as u8 {
            assert_eq!(TokenKind::from_index(i) as u8, i);
        }
        assert_eq!(TokenKind::from_index(200), TokenKind::Plain);
    }
}
