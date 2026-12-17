//! draw.io（`.drawio`）対応の純粋ロジックと、draw.io デスクトップ版 CLI / アプリ起動の薄い I/O。
//!
//! - **data / calculation**: パス判定、`<mxfile>` のページ抽出、キャッシュキー、CLI 候補、書き出し引数、
//!   チャットリンクの振り分け、Board ステージの HTML 生成
//! - **actions**: CLI での SVG 書き出し（呼び出し側がバックグラウンドで走らせる）、キャッシュの剪定、外部アプリ起動
//!
//! VP 自身は外へ通信しない。draw.io CLI は書き出し時に図の外部参照（画像 URL・Web フォント等）を取りに行くので、
//! `has_external_resource`（許可リスト型・fail-closed）が少しでも疑わしい図は CLI に渡さない。
//! SVG は Board の子 WebView に `<img src="data:image/svg+xml;base64,…">` として渡すので、SVG 内のスクリプト・外部参照は
//! 実行・取得されない（CSP `connect-src 'none'` も維持）。設計は docs/design/100-drawio-board.md。

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Board 用の書き出しキャッシュに残すファイル数の上限。超えたら古いもの（mtime 順）から消す。
pub const RENDER_CACHE_KEEP: usize = 64;

/// 書き出し設定の版（`render_cache_key` に混ぜる）。v2 = `--theme light`。
pub const EXPORT_SETTINGS_VERSION: &str = "v2";

/// CLI 書き出し 1 回の上限秒（draw.io CLI の `--timeout`）。
pub const EXPORT_TIMEOUT_SECS: u32 = 60;

/// `.drawio` 系のファイル名か（`.drawio` / `.drawio.svg` / `.drawio.xml`、大文字小文字を問わない）。
#[must_use]
pub fn is_drawio_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let base = lower.rsplit(['/', '\\']).next().unwrap_or("");
    [".drawio", ".drawio.svg", ".drawio.xml"]
        .iter()
        .any(|ext| base.len() > ext.len() && base.ends_with(ext))
}

/// DTD を拒否して parse する（外部エンティティ・entity 展開の入口を最初から塞ぐ）。
/// draw.io の `.drawio.svg` が持つ `<!DOCTYPE svg PUBLIC "…" "…">`（外部 DTD の参照だけで、
/// 内部 subset も entity も無い）だけは読み飛ばす。roxmltree は DTD を一律に拒否するため。
/// 読み飛ばしは [`strip_public_doctype`] で呼び出し側が先に済ませる（Document は入力を借用するため）。
fn parse_document(xml: &str) -> Result<roxmltree::Document<'_>, String> {
    let opts = roxmltree::ParsingOptions {
        allow_dtd: false,
        ..roxmltree::ParsingOptions::default()
    };
    roxmltree::Document::parse_with_options(xml, opts).map_err(|e| format!("XML を読めません: {e}"))
}

/// `<!DOCTYPE name PUBLIC "…" "…">` を空白に置き換える（内部 subset `[` を持つもの・SYSTEM は残し、parse で拒否させる）。
/// 置き換えは同じ長さの空白なので、エラー位置もずれない。
fn strip_public_doctype(xml: &str) -> std::borrow::Cow<'_, str> {
    let Some(start) = xml.find("<!DOCTYPE") else {
        return std::borrow::Cow::Borrowed(xml);
    };
    let Some(len) = xml[start..].find('>') else {
        return std::borrow::Cow::Borrowed(xml);
    };
    let decl = &xml[start..=start + len];
    let mut words = decl.split_whitespace();
    let is_public = words.nth(2) == Some("PUBLIC");
    if !is_public || decl.contains('[') {
        return std::borrow::Cow::Borrowed(xml);
    }
    let mut out = String::with_capacity(xml.len());
    out.push_str(&xml[..start]);
    out.push_str(&" ".repeat(decl.len()));
    out.push_str(&xml[start + decl.len()..]);
    std::borrow::Cow::Owned(out)
}

/// 外部起動・見張り・隣の SVG 読みの前に通す path の検査。source_path は agent が MCP で渡せる値なので、
/// 「実在する `.drawio` 系の通常ファイル」以外は触らない（`.command` / `.app` を OS の関連付けで開かせない）。
/// symlink は辿った先で判定する。戻り値は正規化した path。
pub fn validate_source_path(path: &Path) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err(format!("絶対 path ではありません: {}", path.display()));
    }
    let canonical = dunce::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !is_drawio_path(&canonical.to_string_lossy()) {
        return Err(format!(
            "draw.io のファイルではありません: {}",
            canonical.display()
        ));
    }
    let meta =
        std::fs::metadata(&canonical).map_err(|e| format!("{}: {e}", canonical.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "通常ファイルではありません: {}",
            canonical.display()
        ));
    }
    Ok(canonical)
}

/// draw.io CLI に渡すと外から何かを取りに行く恐れがあるか（true なら CLI で書き出さない）。
///
/// 許可リスト型・fail-closed。CLI は Electron の別プロセスで、Board の CSP が効かないため。
/// - 図（圧縮形式は展開した中身も）の**全属性と全テキスト**を調べる。除外は `link` 属性（クリック時の遷移先で、書き出しでは取得されない）だけ
/// - 値は HTML 実体参照・URL エンコード・CSS エスケープを戻し、小文字化して空白を除いてから判定する。`data:` の埋め込み本体は除く
/// - `//`（`://` と protocol-relative）・取得系スキーム・`@import`・`fontSource`・`javascript:`・取得や実行のできるタグ・
///   `on…=` のイベントハンドラのどれかがあれば true。本文中の URL 文字列も区別せず true（保守側に倒す）
/// - XML を読めない・圧縮図を展開できない時は判定できないので true
#[must_use]
pub fn has_external_resource(xml: &str) -> bool {
    let Ok(mxfile) = normalize_mxfile(xml) else {
        return true;
    };
    let Ok(doc) = parse_document(&mxfile) else {
        return true;
    };
    !tree_is_offline_safe(&doc)
}

/// XML 木の全属性・全テキストが外部参照を持たないか（圧縮図は展開して再帰）。
fn tree_is_offline_safe(doc: &roxmltree::Document<'_>) -> bool {
    doc.descendants().all(|node| {
        if node.is_text() {
            return node.text().is_none_or(value_is_offline_safe);
        }
        if !node.is_element() {
            return true;
        }
        let attrs_ok = node
            .attributes()
            .filter(|a| a.name() != "link")
            .all(|a| value_is_offline_safe(a.value()));
        if !attrs_ok {
            return false;
        }
        let compressed = node.tag_name().name() == "diagram"
            && !node.children().any(|c| c.is_element())
            && node.text().is_some_and(|t| !t.trim().is_empty());
        if !compressed {
            return true;
        }
        // 圧縮図: 展開できなければ判定できない → 止める
        let Some(inner) = node.text().and_then(inflate_drawio_diagram) else {
            return false;
        };
        let Ok(inner_doc) = parse_document(&inner) else {
            return false;
        };
        tree_is_offline_safe(&inner_doc)
    })
}

/// 1 つの値（属性値・テキスト）が外部参照を持たないか（calculation）。
fn value_is_offline_safe(value: &str) -> bool {
    let decoded = css_unescape(&percent_decode(&decode_html_entities(value))).to_ascii_lowercase();
    if has_event_handler(&decoded) {
        return false;
    }
    let compact: String = decoded
        .chars()
        .filter(|c| !c.is_whitespace() && !c.is_control())
        .collect();
    let compact = strip_data_uris(&compact);
    const DENY: [&str; 18] = [
        "//",
        "http:",
        "https:",
        "ftp:",
        "file:",
        "ws:",
        "wss:",
        "blob:",
        "javascript:",
        "@import",
        "fontsource=",
        "<script",
        "<iframe",
        "<object",
        "<embed",
        "<link",
        "<base",
        "<meta",
    ];
    !DENY.iter().any(|d| compact.contains(d)) && !compact.contains("<frame")
}

/// `on<文字>=`（イベントハンドラ属性）があるか。HTML ラベルのスクリプトは URL を組み立てて取得し得る。
fn has_event_handler(lower: &str) -> bool {
    let b = lower.as_bytes();
    let mut i = 0;
    while let Some(pos) = lower[i..].find("on") {
        let at = i + pos;
        let boundary = at == 0
            || matches!(
                b[at - 1],
                b' ' | b'\t' | b'\n' | b'\r' | b'/' | b'"' | b'\'' | b'<'
            );
        let mut j = at + 2;
        while j < b.len() && b[j].is_ascii_alphabetic() {
            j += 1;
        }
        let mut k = j;
        while k < b.len() && b[k].is_ascii_whitespace() {
            k += 1;
        }
        if boundary && j > at + 2 && k < b.len() && b[k] == b'=' {
            return true;
        }
        i = at + 2;
    }
    false
}

/// `data:<mediatype>,<payload>` の本体を取り除く（base64 の `/` を `//` と取り違えないため）。
/// 本体は `;` `"` `'` `)` `<` `>` で終わる。`,` が無い `data:` は残す（判定に回す）。
fn strip_data_uris(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find("data:") {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 5..];
        let Some(comma) = after.find(',') else {
            out.push_str(&rest[pos..]);
            return out;
        };
        // mediatype に終端文字が出たら data URI ではない
        if after[..comma].contains(['"', '\'', ')', '<', '>']) {
            out.push_str("data:");
            rest = after;
            continue;
        }
        let payload = &after[comma + 1..];
        let end = payload
            .find([';', '"', '\'', ')', '<', '>'])
            .unwrap_or(payload.len());
        rest = &payload[end..];
    }
    out.push_str(rest);
    out
}

/// HTML の実体参照（`&#104;` / `&#x68;` / `&amp;` `&lt;` `&gt;` `&quot;` `&apos;` `&colon;` `&sol;` `&period;`）を戻す。
/// 不明な名前はそのまま残す。二重 escape も戻せるよう、変化が止まるまで（最大 3 回）繰り返す。
fn decode_html_entities(s: &str) -> String {
    let mut cur = s.to_string();
    for _ in 0..3 {
        let next = decode_html_entities_once(&cur);
        if next == cur {
            break;
        }
        cur = next;
    }
    cur
}

fn decode_html_entities_once(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let tail = &rest[amp..];
        let Some(semi) = tail[..tail.len().min(12)].find(';') else {
            out.push('&');
            rest = &tail[1..];
            continue;
        };
        let name = &tail[1..semi];
        let decoded = if let Some(num) = name.strip_prefix('#') {
            let code = match num.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok(),
                None => num.parse::<u32>().ok(),
            };
            code.and_then(char::from_u32)
        } else {
            match name.to_ascii_lowercase().as_str() {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "colon" => Some(':'),
                "sol" => Some('/'),
                "period" => Some('.'),
                _ => None,
            }
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &tail[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// CSS のエスケープ（`\68` + 任意の空白 1 つ、`\:` 等）を戻す。
fn css_unescape(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '\\' || i + 1 >= chars.len() {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let mut j = i + 1;
        let mut hex = String::new();
        while j < chars.len() && hex.len() < 6 && chars[j].is_ascii_hexdigit() {
            hex.push(chars[j]);
            j += 1;
        }
        if hex.is_empty() {
            out.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if let Some(c) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
            out.push(c);
        }
        if j < chars.len() && chars[j].is_whitespace() {
            j += 1;
        }
        i = j;
    }
    out
}

/// draw.io の圧縮図を展開する（base64 → raw inflate → percent decode）。失敗は None。
fn inflate_drawio_diagram(text: &str) -> Option<String> {
    use base64::Engine as _;
    use std::io::Read as _;
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.starts_with('<') {
        return None;
    }
    let raw = base64::engine::general_purpose::STANDARD
        .decode(trimmed.as_bytes())
        .ok()?;
    let mut inflated = Vec::new();
    flate2::read::DeflateDecoder::new(raw.as_slice())
        .take(16 * 1024 * 1024)
        .read_to_end(&mut inflated)
        .ok()?;
    let encoded = String::from_utf8(inflated).ok()?;
    Some(percent_decode(&encoded))
}

/// `%XX` を戻す（不正な並びはそのまま残す）。
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Some(b) = std::str::from_utf8(&bytes[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(b);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `<mxfile>` の 1 ページ（`<diagram>`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawioPage {
    pub id: Option<String>,
    pub name: String,
}

/// `<mxfile>` XML（または `.drawio.svg` の埋め込み）からページ一覧を取り出す。
pub fn parse_drawio_pages(xml: &str) -> Result<Vec<DrawioPage>, String> {
    let mxfile = normalize_mxfile(xml)?;
    let doc = parse_document(&mxfile)?;
    let root = doc.root_element();
    match root.tag_name().name() {
        "mxGraphModel" => Ok(vec![DrawioPage {
            id: None,
            name: "Page-1".to_string(),
        }]),
        "mxfile" => Ok(root
            .children()
            .filter(|n| n.is_element() && n.tag_name().name() == "diagram")
            .enumerate()
            .map(|(i, n)| DrawioPage {
                id: n.attribute("id").map(str::to_string),
                name: n
                    .attribute("name")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map_or_else(|| format!("Page-{}", i + 1), str::to_string),
            })
            .collect()),
        other => Err(format!("draw.io の図ではありません（root = <{other}>）")),
    }
}

/// `.drawio.svg` なら埋め込まれた `<mxfile>` XML を、それ以外は入力をそのまま返す。
pub fn normalize_mxfile(xml: &str) -> Result<String, String> {
    let text = strip_public_doctype(xml);
    let doc = parse_document(&text)?;
    let root = doc.root_element();
    if root.tag_name().name() != "svg" {
        return Ok(text.into_owned());
    }
    // `.drawio.svg` は root の `content` 属性に `<mxfile>` を（属性値として escape して）持つ。
    let inner = root
        .attribute("content")
        .filter(|c| !c.trim().is_empty())
        .ok_or_else(|| "SVG に draw.io の図が埋め込まれていません".to_string())?;
    Ok(inner.to_string())
}

/// 書き出しキャッシュのキー（入力内容の SHA-256 + ページ番号）。
#[must_use]
pub fn render_cache_key(content: &str, page_index: usize) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    // 書き出し設定の版。引数を変えたら上げて、古い設定の SVG をキャッシュから拾わない。
    hasher.update(EXPORT_SETTINGS_VERSION.as_bytes());
    hasher.update(b"\0");
    hasher.update(content.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64 + 8);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    format!("{hex}-p{page_index}")
}

/// CLI 探索に使う環境（テストで差し替えられるよう値で渡す）。
#[derive(Debug, Clone, Default)]
pub struct CliEnv {
    pub home: Option<PathBuf>,
    pub path_dirs: Vec<PathBuf>,
    pub program_files: Vec<PathBuf>,
    pub local_app_data: Option<PathBuf>,
}

impl CliEnv {
    #[must_use]
    pub fn from_process() -> Self {
        let mut program_files = Vec::new();
        for key in ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"] {
            if let Some(v) = std::env::var_os(key) {
                program_files.push(PathBuf::from(v));
            }
        }
        Self {
            home: std::env::var_os("HOME").map(PathBuf::from),
            path_dirs: std::env::var_os("PATH")
                .map(|p| std::env::split_paths(&p).collect())
                .unwrap_or_default(),
            program_files,
            local_app_data: std::env::var_os("LOCALAPPDATA").map(PathBuf::from),
        }
    }
}

/// draw.io デスクトップ版の実行ファイル候補（優先順）。
#[must_use]
pub fn drawio_cli_candidates(env: &CliEnv) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if cfg!(target_os = "macos") {
        out.push(PathBuf::from(
            "/Applications/draw.io.app/Contents/MacOS/draw.io",
        ));
        if let Some(home) = &env.home {
            out.push(home.join("Applications/draw.io.app/Contents/MacOS/draw.io"));
        }
    }
    if cfg!(windows) {
        for pf in &env.program_files {
            out.push(pf.join("draw.io").join("draw.io.exe"));
        }
        if let Some(local) = &env.local_app_data {
            out.push(local.join("Programs").join("draw.io").join("draw.io.exe"));
        }
    }
    let names: &[&str] = if cfg!(windows) {
        &["draw.io.exe", "drawio.exe"]
    } else {
        &["drawio", "draw.io"]
    };
    for dir in &env.path_dirs {
        for name in names {
            out.push(dir.join(name));
        }
    }
    out
}

/// 候補のうち最初に存在するもの。
#[must_use]
pub fn find_drawio_cli(env: &CliEnv, exists: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    drawio_cli_candidates(env).into_iter().find(|p| exists(p))
}

/// `draw.io --export` の引数（page_index は 0 始まりで受け、CLI の 1 始まりへ直す）。
#[must_use]
pub fn export_svg_args(input: &Path, output: &Path, page_index: usize) -> Vec<OsString> {
    vec![
        "--export".into(),
        "--format".into(),
        "svg".into(),
        "--page-index".into(),
        (page_index + 1).to_string().into(),
        // 既定の auto は SVG を見る側の配色（`light-dark()`）に任せる。Board は白い紙に載せるので light に固定する。
        "--theme".into(),
        "light".into(),
        "--timeout".into(),
        EXPORT_TIMEOUT_SECS.to_string().into(),
        "--output".into(),
        output.as_os_str().to_owned(),
        input.as_os_str().to_owned(),
    ]
}

/// 元ファイルの隣にある閲覧用 SVG の候補（優先順: `<stem>.drawio.svg` → `<stem>.svg`）。
#[must_use]
pub fn sibling_svg_candidates(source: &Path) -> Vec<PathBuf> {
    let Some(name) = source.file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".drawio.svg") {
        return vec![source.to_path_buf()];
    }
    let stem_len = if lower.ends_with(".drawio.xml") {
        name.len() - ".drawio.xml".len()
    } else if lower.ends_with(".drawio") {
        name.len() - ".drawio".len()
    } else {
        return Vec::new();
    };
    let stem = &name[..stem_len];
    vec![
        source.with_file_name(format!("{stem}.drawio.svg")),
        source.with_file_name(format!("{stem}.svg")),
    ]
}

/// チャット / Markdown の `file://` リンクをどこで開くか。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileLinkAction {
    /// `.drawio` で行指定なし → Board に図版として貼る
    PinDrawioToBoard,
    /// それ以外 → R-Rail `Code` で本文を見る
    OpenCode,
}

#[must_use]
pub fn file_link_action(path: &Path, line: Option<u32>) -> FileLinkAction {
    if line.is_none() && is_drawio_path(&path.to_string_lossy()) {
        FileLinkAction::PinDrawioToBoard
    } else {
        FileLinkAction::OpenCode
    }
}

/// 1 ページの描画結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrawioRender {
    /// 書き出し中
    Pending,
    /// SVG 本文
    Svg(String),
    /// 描けない（理由を案内カードに出す）
    Unavailable(String),
}

/// 1 ページを SVG にする（I/O あり。UI スレッドで呼ばない）。
/// CLI があれば書き出し（キャッシュ有効）、無ければ元ファイル隣の SVG、それも無ければ Unavailable。
pub fn render_page(
    content: &str,
    page_index: usize,
    source_path: Option<&Path>,
    cli: Option<&Path>,
    cache_dir: &Path,
) -> DrawioRender {
    let key = render_cache_key(content, page_index);
    let out = cache_dir.join(format!("{key}.svg"));
    if let Ok(svg) = std::fs::read_to_string(&out) {
        return DrawioRender::Svg(svg);
    }
    let cli_error = match cli {
        Some(_) if has_external_resource(content) => Some(
            "外部参照の恐れ（URL・スクリプト等）があるか中身を確かめられないため、オフラインでの書き出しを止めました。draw.io で開いて確認してください"
                .to_string(),
        ),
        Some(cli) => match export_with_cli(cli, content, page_index, &key, cache_dir) {
            Ok(svg) => return DrawioRender::Svg(svg),
            Err(e) => Some(e),
        },
        None => None,
    };
    // 隣の閲覧用 SVG は 1 ページ目の絵なので、1 ページ目にだけ使う。
    if page_index == 0
        && let Some(src) = source_path
        && let Ok(src) = validate_source_path(src)
    {
        for cand in sibling_svg_candidates(&src) {
            if let Ok(svg) = std::fs::read_to_string(&cand) {
                return DrawioRender::Svg(svg);
            }
        }
    }
    DrawioRender::Unavailable(cli_error.unwrap_or_else(|| {
        "draw.io デスクトップアプリが見つかりません（入れると各ページを SVG で表示できます）"
            .to_string()
    }))
}

/// CLI で 1 ページを書き出してキャッシュに置く。入力は内容ハッシュ名の一時 `.drawio` に書く。
fn export_with_cli(
    cli: &Path,
    content: &str,
    page_index: usize,
    key: &str,
    cache_dir: &Path,
) -> Result<String, String> {
    let mxfile = normalize_mxfile(content)?;
    std::fs::create_dir_all(cache_dir).map_err(|e| format!("キャッシュを作れません: {e}"))?;
    let input = cache_dir.join(format!("{key}.drawio"));
    let output = cache_dir.join(format!("{key}.svg"));
    std::fs::write(&input, mxfile).map_err(|e| format!("一時ファイルを書けません: {e}"))?;
    let result = std::process::Command::new(cli)
        .args(export_svg_args(&input, &output, page_index))
        .stdin(std::process::Stdio::null())
        .output();
    let _ = std::fs::remove_file(&input);
    let status = result.map_err(|e| format!("draw.io CLI を起動できません: {e}"))?;
    if !status.status.success() {
        let stderr = String::from_utf8_lossy(&status.stderr);
        return Err(format!(
            "draw.io CLI の書き出しに失敗しました: {}",
            stderr.lines().last().unwrap_or("").trim()
        ));
    }
    let svg = std::fs::read_to_string(&output)
        .map_err(|e| format!("書き出した SVG を読めません: {e}"))?;
    prune_cache(cache_dir, RENDER_CACHE_KEEP);
    Ok(svg)
}

/// キャッシュディレクトリのファイルを新しい順に `keep` 個だけ残す。
pub fn prune_cache(dir: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            meta.is_file()
                .then(|| (meta.modified().unwrap_or(std::time::UNIX_EPOCH), e.path()))
        })
        .collect();
    if files.len() <= keep {
        return;
    }
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    for (_, path) in files.into_iter().skip(keep) {
        let _ = std::fs::remove_file(path);
    }
}

/// 元ファイルが前回の mtime から変わっていれば (mtime, 本文) を返す。変わっていなければ None。
/// 外部の draw.io で保存された内容に Board を追従させる（UI スレッドで呼ばない）。
pub fn read_source_if_changed(
    path: &Path,
    last_mtime: Option<std::time::SystemTime>,
) -> Result<Option<(std::time::SystemTime, String)>, String> {
    let path = &validate_source_path(path)?;
    let meta = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mtime = meta.modified().map_err(|e| format!("mtime: {e}"))?;
    if last_mtime == Some(mtime) {
        return Ok(None);
    }
    let body = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(Some((mtime, body)))
}

/// 外部で開く手段の 1 つ（実行ファイルと引数）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenStep {
    pub program: OsString,
    pub args: Vec<OsString>,
}

/// 外部の draw.io で開く段取り（上から順に試し、成功した所で止める）。
/// 専用アプリ → OS の既定の関連付け、の順。
#[must_use]
pub fn external_open_plan(
    path: &Path,
    env: &CliEnv,
    exists: impl Fn(&Path) -> bool,
) -> Vec<OpenStep> {
    let target: OsString = path.as_os_str().to_owned();
    let mut steps = Vec::new();
    if cfg!(target_os = "macos") {
        steps.push(OpenStep {
            program: "open".into(),
            args: vec!["-a".into(), "draw.io".into(), target.clone()],
        });
        steps.push(OpenStep {
            program: "open".into(),
            args: vec![target],
        });
    } else if cfg!(windows) {
        if let Some(exe) = find_drawio_cli(env, &exists) {
            steps.push(OpenStep {
                program: exe.into_os_string(),
                args: vec![target.clone()],
            });
        }
        // `cmd /C start` は path の `&` 等を解釈するので使わない。explorer は path を 1 引数で受けて関連付けで開く。
        steps.push(OpenStep {
            program: "explorer.exe".into(),
            args: vec![target],
        });
    } else {
        if let Some(exe) = find_drawio_cli(env, &exists) {
            steps.push(OpenStep {
                program: exe.into_os_string(),
                args: vec![target.clone()],
            });
        }
        steps.push(OpenStep {
            program: "xdg-open".into(),
            args: vec![target],
        });
    }
    steps
}

/// 段取りを順に試す（I/O。UI スレッドで呼ばない）。`open -a` はアプリ不在で非 0 終了するので次へ進む。
pub fn open_externally(path: &Path) -> Result<(), String> {
    let path = validate_source_path(path)?;
    let plan = external_open_plan(&path, &CliEnv::from_process(), Path::is_file);
    let mut last_err = String::from("開く手段がありません");
    for step in plan {
        match std::process::Command::new(&step.program)
            .args(&step.args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
        {
            Ok(status) if status.success() => return Ok(()),
            Ok(status) => last_err = format!("{:?} が {status} で終了", step.program),
            Err(e) => last_err = format!("{:?} を起動できません: {e}", step.program),
        }
    }
    Err(last_err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_path_must_be_an_existing_absolute_drawio_file() {
        let dir = tempfile::tempdir().unwrap();
        let ok = dir.path().join("a.drawio");
        std::fs::write(&ok, "<mxfile/>").unwrap();
        assert!(validate_source_path(&ok).is_ok());

        let script = dir.path().join("evil.command");
        std::fs::write(&script, "echo pwned").unwrap();
        assert!(
            validate_source_path(&script).is_err(),
            "drawio 以外は開かない"
        );
        assert!(
            validate_source_path(Path::new("a.drawio")).is_err(),
            "相対 path は拒否"
        );
        assert!(validate_source_path(&dir.path().join("missing.drawio")).is_err());
        let as_dir = dir.path().join("dir.drawio");
        std::fs::create_dir(&as_dir).unwrap();
        assert!(
            validate_source_path(&as_dir).is_err(),
            "ディレクトリ（.app 等）は拒否"
        );
        #[cfg(unix)]
        {
            let link = dir.path().join("link.drawio");
            std::os::unix::fs::symlink(&script, &link).unwrap();
            assert!(
                validate_source_path(&link).is_err(),
                "symlink の先が drawio でなければ拒否"
            );
        }
    }

    #[test]
    fn external_resources_are_detected_in_plain_and_compressed_diagrams() {
        let plain_img = r#"<mxfile><diagram><mxGraphModel><root><mxCell style="shape=image;image=https://evil.example/x.png;"/></root></mxGraphModel></diagram></mxfile>"#;
        assert!(has_external_resource(plain_img));
        let html_label = r#"<mxfile><diagram><mxGraphModel><root><mxCell value="&lt;img src=&quot;http://x/y.png&quot;&gt;"/></root></mxGraphModel></diagram></mxfile>"#;
        assert!(has_external_resource(html_label));
        let file_ref = r#"<mxfile><diagram><mxGraphModel><root><mxCell style="image=file:///etc/x.png"/></root></mxGraphModel></diagram></mxfile>"#;
        assert!(has_external_resource(file_ref));

        // リンク（link 属性）や本文の URL 文字列は取得されないので止めない
        // link 属性（クリック時の遷移先）は書き出しで取得されないので止めない
        let link_only = r#"<mxfile><diagram><mxGraphModel><root><mxCell value="see docs" link="https://example.com"/></root></mxGraphModel></diagram></mxfile>"#;
        assert!(!has_external_resource(link_only));
        // 本文の URL 文字列は区別せず止める（保守側。案内カードと隣の SVG で見せる）
        let url_text = r#"<mxfile><diagram><mxGraphModel><root><mxCell value="see https://example.com"/></root></mxGraphModel></diagram></mxfile>"#;
        assert!(has_external_resource(url_text));
        // data: の埋め込み画像はオフラインで描ける
        let svg_image = r#"<mxfile><diagram><mxGraphModel><root><mxCell value="&lt;svg&gt;&lt;image xlink:href=&quot;https://x/y.png&quot;/&gt;&lt;/svg&gt;"/></root></mxGraphModel></diagram></mxfile>"#;
        assert!(
            has_external_resource(svg_image),
            "<image href> は取得される"
        );
        let anchor = r#"<mxfile><diagram><mxGraphModel><root><mxCell value="&lt;a href=&quot;https://x&quot;&gt;x&lt;/a&gt;"/></root></mxGraphModel></diagram></mxfile>"#;
        assert!(
            has_external_resource(anchor),
            "ラベル内の URL は区別せず止める"
        );
        let data_img = r#"<mxfile><diagram><mxGraphModel><root><mxCell style="image=data:image/png,AAAA;"/></root></mxGraphModel></diagram></mxfile>"#;
        assert!(!has_external_resource(data_img));

        // フォントの取得元（URL エンコードされて style に入る）
        let font = r#"<mxfile><diagram><mxGraphModel><root><mxCell style="fontFamily=Roboto;fontSource=https%3A%2F%2Ffonts.googleapis.com%2Fcss%3Ffamily%3DRoboto;"/></root></mxGraphModel></diagram></mxfile>"#;
        assert!(has_external_resource(font));
        let encoded_img = r#"<mxfile><diagram><mxGraphModel><root><mxCell style="image=https%3A%2F%2Fevil.example%2Fx.png"/></root></mxGraphModel></diagram></mxfile>"#;
        assert!(has_external_resource(encoded_img));

        // draw.io の圧縮形式（encodeURIComponent → raw deflate → base64）の中も見る
        let inner = r#"<mxGraphModel><root><mxCell style="image=https://evil.example/x.png"/></root></mxGraphModel>"#;
        let compressed = compress_like_drawio(inner);
        let packed = format!(r#"<mxfile><diagram name="p">{compressed}</diagram></mxfile>"#);
        assert!(has_external_resource(&packed));
        let clean = compress_like_drawio("<mxGraphModel><root/></mxGraphModel>");
        assert!(!has_external_resource(&format!(
            r#"<mxfile><diagram>{clean}</diagram></mxfile>"#
        )));
    }

    #[test]
    fn known_detector_bypasses_are_caught() {
        let wrap = |cell: &str| {
            format!(
                r#"<mxfile><diagram><mxGraphModel><root>{cell}</root></mxGraphModel></diagram></mxfile>"#
            )
        };
        let cases = [
            // HTML ラベルの別の取得口
            r#"<mxCell value="&lt;object data=&quot;http://x/a&quot;&gt;"/>"#,
            r#"<mxCell value="&lt;link rel=stylesheet href=&quot;x.css&quot;&gt;"/>"#,
            r#"<mxCell value="&lt;iframe srcdoc=&quot;x&quot;&gt;"/>"#,
            r#"<mxCell value="&lt;script&gt;fetch('ht'+'tp:')&lt;/script&gt;"/>"#,
            r#"<mxCell value="&lt;img src=x onerror=&quot;fetch(location)&quot;&gt;"/>"#,
            r#"<mxCell value="&lt;a href=&quot;javascript:void(0)&quot;&gt;x&lt;/a&gt;"/>"#,
            // `=` の前後の空白・実体参照・CSS エスケープ・URL エンコードした斜線
            r#"<mxCell value="&lt;img src = &quot;http://x/a.png&quot;&gt;"/>"#,
            r#"<mxCell value="&lt;img src=&quot;&amp;#104;ttp:&amp;#47;&amp;#47;x/a.png&quot;&gt;"/>"#,
            r#"<mxCell value="&lt;div style=&quot;background:url(8ttpsa ff x/a.png)&quot;&gt;"/>"#,
            r#"<mxCell style="image=https%3A%2F%2Fx%2Fa.png"/>"#,
            // protocol-relative
            r#"<mxCell style="image=//x/a.png"/>"#,
        ];
        for cell in cases {
            assert!(has_external_resource(&wrap(cell)), "すり抜け: {cell}");
        }
        // base64 の `//` を含む data: 画像は止めない
        let data_b64 = wrap(
            r#"<mxCell value="&lt;img src=&quot;data:image/png;base64,iVBO//8AAA//+/=&quot;&gt;"/>"#,
        );
        assert!(!has_external_resource(&data_b64));
        let data_style = wrap(r#"<mxCell style="image=data:image/png,iVBO//8AAA//;"/>"#);
        assert!(!has_external_resource(&data_style));
    }

    #[test]
    fn unverifiable_diagrams_fail_closed() {
        assert!(has_external_resource("<mxfile"), "読めない XML は止める");
        assert!(
            has_external_resource(r#"<mxfile><diagram>not-base64-deflate!!</diagram></mxfile>"#),
            "展開できない圧縮図は止める"
        );
        assert!(
            !has_external_resource(
                r#"<mxfile><diagram name="p"><mxGraphModel><root/></mxGraphModel></diagram></mxfile>"#
            ),
            "外部参照の無い図は通す"
        );
    }

    #[test]
    fn external_resources_stop_the_cli_export() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let xml = r#"<mxfile><diagram><mxGraphModel><root><mxCell style="image=https://evil.example/x.png"/></root></mxGraphModel></diagram></mxfile>"#;
        // CLI を渡しても実行しない（実在しない path なので、実行すれば起動失敗の理由になる）
        let bogus = dir.path().join("no-such-drawio");
        match render_page(xml, 0, None, Some(&bogus), &cache) {
            DrawioRender::Unavailable(reason) => {
                assert!(reason.contains("外部参照"), "理由: {reason}")
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    /// テスト用: draw.io の圧縮形式を作る。
    fn compress_like_drawio(xml: &str) -> String {
        use base64::Engine as _;
        use std::io::Write as _;
        let encoded: String = xml
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
                    (b as char).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect();
        let mut enc =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(encoded.as_bytes()).unwrap();
        base64::engine::general_purpose::STANDARD.encode(enc.finish().unwrap())
    }

    #[test]
    fn source_change_is_detected_by_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("a.drawio");
        std::fs::write(&f, "<mxfile>1</mxfile>").unwrap();
        let (m1, body) = read_source_if_changed(&f, None)
            .unwrap()
            .expect("初回は読む");
        assert_eq!(body, "<mxfile>1</mxfile>");
        assert!(
            read_source_if_changed(&f, Some(m1)).unwrap().is_none(),
            "同じ mtime は読まない"
        );

        std::fs::write(&f, "<mxfile>2</mxfile>").unwrap();
        let later = m1 + std::time::Duration::from_secs(5);
        std::fs::File::options()
            .write(true)
            .open(&f)
            .unwrap()
            .set_modified(later)
            .unwrap();
        let (m2, body) = read_source_if_changed(&f, Some(m1))
            .unwrap()
            .expect("変化を拾う");
        assert_eq!((m2, body.as_str()), (later, "<mxfile>2</mxfile>"));
        assert!(read_source_if_changed(&dir.path().join("gone.drawio"), None).is_err());
    }

    #[test]
    fn external_open_tries_the_app_then_the_os_default() {
        let plan = external_open_plan(Path::new("/r/a.drawio"), &CliEnv::default(), |_| false);
        assert!(!plan.is_empty());
        let last = plan.last().unwrap();
        assert_eq!(
            last.args.last().unwrap(),
            "/r/a.drawio",
            "最後は既定の関連付け"
        );
        #[cfg(windows)]
        assert!(
            plan.iter().all(|st| st.program != "cmd"),
            "path を cmd に解釈させない"
        );
        #[cfg(target_os = "macos")]
        {
            assert_eq!(plan[0].program, "open");
            assert_eq!(
                plan[0].args[..2],
                ["-a".into(), "draw.io".into()] as [OsString; 2]
            );
            assert_eq!(plan[1].args, vec![OsString::from("/r/a.drawio")]);
        }
    }

    const TWO_PAGES: &str = r#"<mxfile host="app.diagrams.net"><diagram id="a1" name="Overview"><mxGraphModel/></diagram><diagram id="b2" name="Detail">compressed==</diagram></mxfile>"#;

    #[test]
    fn drawio_paths_are_recognized() {
        assert!(is_drawio_path("docs/a.drawio"));
        assert!(is_drawio_path("A.DRAWIO"));
        assert!(is_drawio_path("x/a.drawio.svg"));
        assert!(is_drawio_path("a.drawio.xml"));
        assert!(!is_drawio_path("a.svg"));
        assert!(!is_drawio_path("a.xml"));
        assert!(!is_drawio_path(".drawio"));
        assert!(!is_drawio_path("drawio"));
    }

    #[test]
    fn pages_are_extracted_in_order_with_ids_and_names() {
        let pages = parse_drawio_pages(TWO_PAGES).unwrap();
        assert_eq!(
            pages,
            vec![
                DrawioPage {
                    id: Some("a1".into()),
                    name: "Overview".into()
                },
                DrawioPage {
                    id: Some("b2".into()),
                    name: "Detail".into()
                },
            ]
        );
    }

    #[test]
    fn unnamed_pages_get_page_n_and_bare_graph_model_is_one_page() {
        let pages =
            parse_drawio_pages(r#"<mxfile><diagram/><diagram name="  "/></mxfile>"#).unwrap();
        assert_eq!(pages[0].name, "Page-1");
        assert_eq!(pages[1].name, "Page-2");
        let bare = parse_drawio_pages("<mxGraphModel><root/></mxGraphModel>").unwrap();
        assert_eq!(bare.len(), 1);
        assert_eq!(bare[0].name, "Page-1");
    }

    #[test]
    fn invalid_or_foreign_xml_is_an_error_not_a_panic() {
        assert!(parse_drawio_pages("").is_err());
        assert!(parse_drawio_pages("<mxfile><diagram>").is_err());
        assert!(parse_drawio_pages("<html><body/></html>").is_err());
        assert!(parse_drawio_pages("not xml at all").is_err());
    }

    #[test]
    fn dtd_and_entities_are_rejected() {
        let xxe = r#"<?xml version="1.0"?><!DOCTYPE m [<!ENTITY x SYSTEM "file:///etc/passwd">]><mxfile><diagram name="&x;"/></mxfile>"#;
        assert!(parse_drawio_pages(xxe).is_err(), "DTD は受け付けない");
    }

    #[test]
    fn drawio_svg_exposes_embedded_mxfile() {
        let inner = TWO_PAGES
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;");
        let svg =
            format!(r#"<svg xmlns="http://www.w3.org/2000/svg" content="{inner}"><g/></svg>"#);
        assert_eq!(parse_drawio_pages(&svg).unwrap().len(), 2);
        assert_eq!(normalize_mxfile(&svg).unwrap(), TWO_PAGES);
        assert_eq!(normalize_mxfile(TWO_PAGES).unwrap(), TWO_PAGES);
        assert!(normalize_mxfile(r#"<svg xmlns="http://www.w3.org/2000/svg"/>"#).is_err());
    }

    /// draw.io 32.8 が `--embed-diagram` で書き出す `.drawio.svg` の先頭そのまま（XML 宣言・コメント・外部 DTD 参照）。
    const REAL_DRAWIO_SVG_HEAD: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!-- Do not edit this file with editors other than draw.io -->\n<!DOCTYPE svg PUBLIC \"-//W3C//DTD SVG 1.1//EN\" \"http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd\">\n";

    #[test]
    fn real_drawio_svg_with_external_doctype_is_parsed() {
        let svg = format!(
            r#"{REAL_DRAWIO_SVG_HEAD}<svg xmlns="http://www.w3.org/2000/svg" content="&lt;mxfile host=&quot;Electron&quot; pages=&quot;2&quot;&gt;&#10;  &lt;diagram id=&quot;a&quot; name=&quot;P1&quot;&gt;&lt;mxGraphModel/&gt;&lt;/diagram&gt;&lt;diagram id=&quot;b&quot; name=&quot;P2&quot;&gt;&lt;mxGraphModel/&gt;&lt;/diagram&gt;&lt;/mxfile&gt;"><g/></svg>"#
        );
        let pages = parse_drawio_pages(&svg).expect("外部 DTD 参照だけの DOCTYPE は読み飛ばす");
        assert_eq!(
            pages.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["P1", "P2"]
        );
        assert!(normalize_mxfile(&svg).unwrap().starts_with("<mxfile"));
    }

    #[test]
    fn internal_dtd_subset_is_still_rejected() {
        let svg = r#"<!DOCTYPE svg PUBLIC "x" "y" [<!ENTITY e "boom">]><svg content="&e;"/>"#;
        assert!(parse_drawio_pages(svg).is_err());
        let sneaky = r#"<!DOCTYPE svg SYSTEM "file:///etc/passwd"><svg/>"#;
        assert!(
            parse_drawio_pages(sneaky).is_err(),
            "SYSTEM は取得の意図があるので受けない"
        );
    }

    #[test]
    fn cache_key_depends_on_content_and_page() {
        let a0 = render_cache_key("A", 0);
        assert_eq!(a0, render_cache_key("A", 0));
        assert_ne!(a0, render_cache_key("A", 1));
        assert_ne!(a0, render_cache_key("B", 0));
        assert!(
            a0.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
            "ファイル名に使える: {a0}"
        );
        assert!(a0.ends_with("-p0"));
    }

    #[test]
    fn cli_candidates_cover_mac_app_path_and_windows() {
        let env = CliEnv {
            home: Some("/Users/u".into()),
            path_dirs: vec!["/opt/homebrew/bin".into()],
            program_files: vec![r"C:\Program Files".into()],
            local_app_data: Some(r"C:\Users\u\AppData\Local".into()),
        };
        let c = drawio_cli_candidates(&env);
        #[cfg(target_os = "macos")]
        {
            assert_eq!(
                c[0],
                PathBuf::from("/Applications/draw.io.app/Contents/MacOS/draw.io")
            );
            assert!(c.contains(&PathBuf::from(
                "/Users/u/Applications/draw.io.app/Contents/MacOS/draw.io"
            )));
        }
        #[cfg(windows)]
        assert!(c.contains(&PathBuf::from(r"C:\Program Files\draw.io\draw.io.exe")));
        assert!(c.iter().any(|p| p.starts_with("/opt/homebrew/bin")));

        let found = find_drawio_cli(&env, |p| p.starts_with("/opt/homebrew/bin"));
        assert!(found.is_some_and(|p| p.starts_with("/opt/homebrew/bin")));
        assert!(find_drawio_cli(&env, |_| false).is_none(), "不在なら None");
    }

    #[test]
    fn export_args_use_one_based_page_index() {
        let args = export_svg_args(Path::new("/c/in.drawio"), Path::new("/c/out.svg"), 1);
        let args: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let pos = args.iter().position(|a| a == "--page-index").unwrap();
        assert_eq!(args[pos + 1], "2");
        assert!(args.contains(&"--export".to_string()));
        assert!(args.windows(2).any(|w| w == ["--format", "svg"]));
        assert!(args.windows(2).any(|w| w == ["--output", "/c/out.svg"]));
        assert_eq!(args.last().unwrap(), "/c/in.drawio", "入力は最後");
        assert!(
            args.windows(2).any(|w| w == ["--theme", "light"]),
            "白い紙に載せるので light 固定"
        );
    }

    #[test]
    fn sibling_svgs_are_derived_from_stem() {
        assert_eq!(
            sibling_svg_candidates(Path::new("/d/flow.drawio")),
            vec![
                PathBuf::from("/d/flow.drawio.svg"),
                PathBuf::from("/d/flow.svg")
            ]
        );
        assert_eq!(
            sibling_svg_candidates(Path::new("/d/flow.drawio.xml")),
            vec![
                PathBuf::from("/d/flow.drawio.svg"),
                PathBuf::from("/d/flow.svg")
            ]
        );
        assert_eq!(
            sibling_svg_candidates(Path::new("/d/flow.drawio.svg")),
            vec![PathBuf::from("/d/flow.drawio.svg")]
        );
    }

    #[test]
    fn chat_links_pin_drawio_unless_a_line_is_given() {
        assert_eq!(
            file_link_action(Path::new("/r/a.drawio"), None),
            FileLinkAction::PinDrawioToBoard
        );
        assert_eq!(
            file_link_action(Path::new("/r/a.drawio"), Some(10)),
            FileLinkAction::OpenCode
        );
        assert_eq!(
            file_link_action(Path::new("/r/a.rs"), None),
            FileLinkAction::OpenCode
        );
    }

    #[test]
    fn without_cli_page_zero_falls_back_to_sibling_svg() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("flow.drawio");
        std::fs::write(&src, TWO_PAGES).unwrap();
        let cache = dir.path().join("cache");

        // 隣の SVG が無い → 案内
        assert!(matches!(
            render_page(TWO_PAGES, 0, Some(&src), None, &cache),
            DrawioRender::Unavailable(_)
        ));

        std::fs::write(dir.path().join("flow.svg"), "<svg id='sib'/>").unwrap();
        assert_eq!(
            render_page(TWO_PAGES, 0, Some(&src), None, &cache),
            DrawioRender::Svg("<svg id='sib'/>".into())
        );
        // 2 ページ目は隣の SVG（= 1 ページ目の絵）で代用しない
        assert!(matches!(
            render_page(TWO_PAGES, 1, Some(&src), None, &cache),
            DrawioRender::Unavailable(_)
        ));
        // 元 path が無ければ CLI 無しでは描けない
        assert!(matches!(
            render_page(TWO_PAGES, 0, None, None, &cache),
            DrawioRender::Unavailable(_)
        ));
    }

    #[test]
    fn cached_svg_is_reused_without_running_cli() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let key = render_cache_key(TWO_PAGES, 1);
        std::fs::write(cache.join(format!("{key}.svg")), "<svg id='cached'/>").unwrap();
        // 存在しない CLI を渡しても、キャッシュがあれば実行しない
        let bogus = dir.path().join("no-such-drawio");
        assert_eq!(
            render_page(TWO_PAGES, 1, None, Some(&bogus), &cache),
            DrawioRender::Svg("<svg id='cached'/>".into())
        );
    }

    #[test]
    fn failing_cli_reports_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let bogus = dir.path().join("no-such-drawio");
        assert!(matches!(
            render_page(TWO_PAGES, 0, None, Some(&bogus), &cache),
            DrawioRender::Unavailable(_)
        ));
    }

    /// 実物の draw.io CLI との往復（CLI がある Mac で手動: `cargo test -p vp-app --lib drawio::tests::real_cli -- --ignored`）。
    /// 自作の入力だけでは実物の形（`.drawio.svg` の DOCTYPE、配色）を取りこぼすため。
    #[test]
    #[ignore = "draw.io デスクトップアプリが要る"]
    fn real_cli_roundtrip_with_embedded_svg_and_light_theme() {
        let Some(cli) = find_drawio_cli(&CliEnv::from_process(), Path::is_file) else {
            eprintln!("draw.io CLI なし — skip");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("two.drawio");
        std::fs::write(&src, r#"<mxfile><diagram id="a" name="One"><mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/><mxCell id="2" value="Hello" vertex="1" parent="1"><mxGeometry x="0" y="0" width="80" height="40" as="geometry"/></mxCell></root></mxGraphModel></diagram><diagram id="b" name="Two"><mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/><mxCell id="3" value="Second" vertex="1" parent="1"><mxGeometry x="0" y="0" width="80" height="40" as="geometry"/></mxCell></root></mxGraphModel></diagram></mxfile>"#).unwrap();

        // 1) 実物の .drawio.svg（--embed-diagram）からページを読める
        let embedded = dir.path().join("two.drawio.svg");
        let status = std::process::Command::new(&cli)
            .args(["--export", "--format", "svg", "--embed-diagram", "--output"])
            .arg(&embedded)
            .arg(&src)
            .output()
            .unwrap();
        assert!(status.status.success(), "{status:?}");
        let svg_text = std::fs::read_to_string(&embedded).unwrap();
        assert!(svg_text.contains("<!DOCTYPE"), "実物は DOCTYPE を持つ");
        let pages = parse_drawio_pages(&svg_text).expect("実物の .drawio.svg を読める");
        assert_eq!(
            pages.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["One", "Two"]
        );

        // 2) render_page は 2 ページ目を light で書き出し、.drawio.svg を入力にしても描ける
        let cache = dir.path().join("cache");
        for input in [std::fs::read_to_string(&src).unwrap(), svg_text] {
            match render_page(&input, 1, None, Some(&cli), &cache) {
                DrawioRender::Svg(svg) => {
                    assert!(svg.contains("Second"), "2 ページ目");
                    assert!(!svg.contains("light-dark("), "auto 配色で書き出していない");
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    #[test]
    fn prune_keeps_the_newest_files() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..5 {
            let p = dir.path().join(format!("f{i}.svg"));
            std::fs::write(&p, "x").unwrap();
            let t = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1000 + i);
            std::fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(t)
                .unwrap();
        }
        prune_cache(dir.path(), 2);
        let mut left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, vec!["f3.svg", "f4.svg"]);
        prune_cache(&dir.path().join("missing"), 2); // 無いディレクトリでも panic しない
    }
}
