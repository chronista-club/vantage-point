//! Chat 本文のローカルファイル参照（`file://` リンク・`![alt](path)`・素の `file:///` URL）を拾い、
//! メディア棚・ライトボックス・Board へのピン・外部で開く、を支える。
//!
//! - Calculations（純粋）:
//!   - [`classify_local_file_kind`]: 拡張子で Image / Drawio / Html / Other に分ける
//!   - [`local_path_from_reference`]: リンク先 / 画像 src をローカル絶対 path にする（UNC・NUL・遠隔 host を拒否）
//!   - [`extract_local_file_refs`]: Markdown 本文から参照を出現順・path 重複は先勝ちで集める
//!   - [`media_shelf_entries`]: 棚に出すもの（実在する Image / Drawio / Html）だけに絞る
//!   - [`image_board_html`] / [`html_show_body`]: Board の `show` に渡す形を作る
//!   - [`default_open_command`]: OS 既定アプリで開くコマンド
//! - Actions（I/O。UI スレッドで呼ばない）:
//!   - [`read_capped`] / [`open_with_default_app`]

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd, TextMergeStream};
use serde_json::Value;

use crate::ui::buffer::{MarkdownLinkTarget, classify_markdown_link, find_bare_file_urls};

/// 1 メッセージの棚に並べる上限（巨大なログ貼り付けで棚が画面を埋めないように）。
pub const MAX_SHELF_ENTRIES: usize = 12;

/// Board へ画像を送るときの元ファイル上限（base64 で約 4/3 倍になって daemon へ渡る）。
pub const MAX_BOARD_IMAGE_BYTES: u64 = 12 * 1024 * 1024;

/// Board へ HTML を送るときの上限。
pub const MAX_BOARD_HTML_BYTES: u64 = 4 * 1024 * 1024;

/// ローカルファイルの種類（Chat のメディア棚と Board 連携の振り分け）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LocalFileKind {
    /// `.png` / `.jpg` / `.jpeg` / `.webp` / `.svg`
    Image,
    /// `.drawio` / `.drawio.svg` / `.drawio.xml`（draw.io として扱う方を優先）
    Drawio,
    /// `.html` / `.htm`
    Html,
    /// 上記以外（棚に出さない・外部でも開かない）
    Other,
}

impl LocalFileKind {
    /// 棚・Board・外部で開く、の対象になる種類か。
    #[must_use]
    pub fn is_media(self) -> bool {
        !matches!(self, Self::Other)
    }
}

/// 拡張子で種類を決める（大文字小文字は区別しない）。
#[must_use]
pub fn classify_local_file_kind(path: &Path) -> LocalFileKind {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return LocalFileKind::Other;
    };
    if crate::drawio::is_drawio_path(name) {
        return LocalFileKind::Drawio;
    }
    let lower = name.to_ascii_lowercase();
    let Some((stem, ext)) = lower.rsplit_once('.') else {
        return LocalFileKind::Other;
    };
    if stem.is_empty() {
        // `.png` のような拡張子だけの名前は画像として扱わない
        return LocalFileKind::Other;
    }
    match ext {
        "png" | "jpg" | "jpeg" | "webp" | "svg" => LocalFileKind::Image,
        "html" | "htm" => LocalFileKind::Html,
        _ => LocalFileKind::Other,
    }
}

/// 画像の MIME（Board の data URI 用）。
#[must_use]
pub fn image_mime(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "svg" => Some("image/svg+xml"),
        _ => None,
    }
}

/// リンク先 / 画像 src をローカル絶対 path にする。
///
/// - `file://` は既存の [`classify_markdown_link`]（パーセントデコード・`#L..` 除去・NUL / UNC /
///   遠隔 host 拒否）にそのまま任せ、サニタイズ方針を二重に持たない
/// - スキーム無しの絶対 path（`![alt](/Users/me/a.png)`）はデコードせずに受ける
/// - 相対 path・他のスキーム（`https:` / `data:` / `javascript:` 等）は対象外
#[must_use]
pub fn local_path_from_reference(dest: &str) -> Option<PathBuf> {
    let t = dest.trim();
    if t.is_empty() || t.chars().any(char::is_control) {
        return None;
    }
    if t.get(..7)
        .is_some_and(|h| h.eq_ignore_ascii_case("file://"))
    {
        return match classify_markdown_link(t) {
            MarkdownLinkTarget::FilePath { path, .. } => Some(path),
            _ => None,
        };
    }
    if t.contains("://") || t.starts_with("//") || t.starts_with("\\\\") || t.starts_with("/\\") {
        return None;
    }
    // `C:` のような 1 文字以外のスキーム（`data:` / `javascript:` / `mailto:`）は弾く
    if let Some((scheme, _)) = t.split_once(':')
        && scheme.len() > 1
        && !scheme.contains(['/', '\\'])
    {
        return None;
    }
    let path = PathBuf::from(t);
    (path.is_absolute() && path.file_name().is_some()).then_some(path)
}

/// 本文で見つかったローカルファイル参照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalFileRef {
    pub path: PathBuf,
    pub kind: LocalFileKind,
}

/// Markdown 本文からローカルファイル参照を出現順に集める（path 重複は先勝ち）。
///
/// 拾うもの: `[label](file:///…)`、`![alt](file:///…)` / `![alt](/abs/path)`、本文中の素の `file:///…`。
/// コードブロック・インラインコードの中は拾わない（例示の path を棚に出さない）。
#[must_use]
pub fn extract_local_file_refs(md: &str) -> Vec<LocalFileRef> {
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut found: Vec<PathBuf> = Vec::new();
    let mut push = |path: PathBuf| {
        if !found.contains(&path) {
            found.push(path);
        }
    };
    let mut in_code_block = false;
    // 描画側（`parse_markdown_ast`）と同じく Text を結合してから見る。結合しないと `_` / `[` で
    // 分かれた断片ごとに素の URL を探し、`file:///s/_a.png` を `file:///s/` で切ってしまう。
    for event in TextMergeStream::new(Parser::new_ext(md, opts)) {
        match event {
            Event::Start(Tag::CodeBlock(_)) => in_code_block = true,
            Event::End(TagEnd::CodeBlock) => in_code_block = false,
            Event::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) => {
                if let Some(path) = local_path_from_reference(&dest_url) {
                    push(path);
                }
            }
            Event::Text(text) if !in_code_block => {
                for url in find_bare_file_urls(&text) {
                    if let Some(path) = local_path_from_reference(url) {
                        push(path);
                    }
                }
            }
            _ => {}
        }
    }
    found
        .into_iter()
        .map(|path| LocalFileRef {
            kind: classify_local_file_kind(&path),
            path,
        })
        .collect()
}

/// 棚に出すもの: 実在する（`exists` が真）Image / Drawio / Html だけ、上限 [`MAX_SHELF_ENTRIES`]。
/// 実在確認は呼び出し側から差し込む（テストでは fs に触れない）。
#[must_use]
pub fn media_shelf_entries(
    refs: Vec<LocalFileRef>,
    exists: impl Fn(&Path) -> bool,
) -> Vec<LocalFileRef> {
    refs.into_iter()
        .filter(|r| r.kind.is_media() && exists(&r.path))
        .take(MAX_SHELF_ENTRIES)
        .collect()
}

/// 表示用のファイル名（取れなければ path 全体）。
#[must_use]
pub fn display_file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.to_string_lossy().into_owned(),
        |n| n.to_string_lossy().into_owned(),
    )
}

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

/// Board に画像を出す HTML 断片。Board の HTML WebView の CSP は `img-src data: blob:` なので
/// `file://` ではなく data URI で埋め込む（native の Markdown 描画は画像を描かない）。
#[must_use]
pub fn image_board_html(file_name: &str, mime: &str, base64: &str) -> String {
    let name = escape_html(file_name);
    format!(
        "<figure style=\"margin:0;display:flex;flex-direction:column;align-items:center;gap:8px\">\
<img src=\"data:{mime};base64,{base64}\" alt=\"{name}\" style=\"display:block;max-width:100%;height:auto\">\
<figcaption style=\"font:12px system-ui,sans-serif;opacity:.7\">{name}</figcaption></figure>"
    )
}

/// daemon `show` に渡す HTML の RepoMessage（`protocol::RepoMessage::Show` + `Content::Html` の wire 形）。
#[must_use]
pub fn html_show_body(html: String, title: Option<String>, lane: Option<String>) -> Value {
    let mut body = serde_json::json!({
        "type": "show",
        "pane_id": "main",
        "content": { "html": html },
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

/// OS 既定アプリで開くコマンド（実行ファイルと引数）。path は 1 引数で渡し、shell は通さない。
#[must_use]
pub fn default_open_command(path: &Path) -> (OsString, Vec<OsString>) {
    let target = path.as_os_str().to_owned();
    if cfg!(target_os = "macos") {
        ("open".into(), vec![target])
    } else if cfg!(windows) {
        ("explorer.exe".into(), vec![target])
    } else {
        ("xdg-open".into(), vec![target])
    }
}

/// 上限付きで読む（I/O）。実在する通常ファイルで、`cap` 以下のときだけ中身を返す。
pub fn read_capped(path: &Path, cap: u64) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    let meta = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("通常ファイルではありません: {}", path.display()));
    }
    if meta.len() > cap {
        return Err(format!(
            "大きすぎます（{} bytes > {cap} bytes）: {}",
            meta.len(),
            path.display()
        ));
    }
    let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(cap + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if buf.len() as u64 > cap {
        return Err(format!("読み込み中に上限を超えました: {}", path.display()));
    }
    Ok(buf)
}

/// OS 既定アプリで開く（I/O。UI スレッドで呼ばない）。
///
/// 実在する通常ファイルで、種類が Image / Drawio / Html のときだけ開く。それ以外（`.command` /
/// `.app` / 実行ファイル等）は Chat のリンク 1 クリックで実行させないために拒否する。
/// draw.io は専用アプリを優先する既存の [`crate::drawio::open_externally`] に任せる。
pub fn open_with_default_app(path: &Path) -> Result<(), String> {
    if !path.is_absolute() {
        return Err(format!("絶対 path ではありません: {}", path.display()));
    }
    let canonical = dunce::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let kind = classify_local_file_kind(&canonical);
    match kind {
        LocalFileKind::Other => {
            return Err(format!(
                "外部で開く対象ではありません: {}",
                canonical.display()
            ));
        }
        LocalFileKind::Drawio => return crate::drawio::open_externally(&canonical),
        LocalFileKind::Image | LocalFileKind::Html => {}
    }
    let meta =
        std::fs::metadata(&canonical).map_err(|e| format!("{}: {e}", canonical.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "通常ファイルではありません: {}",
            canonical.display()
        ));
    }
    let (program, args) = default_open_command(&canonical);
    match std::process::Command::new(&program)
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
    {
        Ok(status) if status.success() => Ok(()),
        // explorer.exe は開けても終了コード 1 を返すことが多い。起動できた時点で成功とみなす。
        Ok(_) if program == "explorer.exe" => Ok(()),
        Ok(status) => Err(format!("{program:?} が {status} で終了")),
        Err(e) => Err(format!("{program:?} を起動できません: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    #[test]
    fn classify_kind_by_extension_case_insensitive() {
        for name in ["a.png", "a.PNG", "a.jpg", "a.JPEG", "a.webp", "a.svg"] {
            assert_eq!(
                classify_local_file_kind(&p(&format!("/x/{name}"))),
                LocalFileKind::Image,
                "{name}"
            );
        }
        assert_eq!(
            classify_local_file_kind(&p("/x/arch.drawio")),
            LocalFileKind::Drawio
        );
        // draw.io の閲覧用 SVG は draw.io として扱う（既存の Board ピンと同じ扱い）
        assert_eq!(
            classify_local_file_kind(&p("/x/arch.drawio.svg")),
            LocalFileKind::Drawio
        );
        assert_eq!(
            classify_local_file_kind(&p("/x/report.html")),
            LocalFileKind::Html
        );
        assert_eq!(
            classify_local_file_kind(&p("/x/report.HTM")),
            LocalFileKind::Html
        );
        for other in [
            "/x/lib.rs",
            "/x/run.command",
            "/x/Foo.app",
            "/x/.png",
            "/x/noext",
        ] {
            assert_eq!(
                classify_local_file_kind(&p(other)),
                LocalFileKind::Other,
                "{other}"
            );
        }
    }

    // `/s/..` を絶対 path として扱う前提（Windows の CI は compile check のみ）
    #[cfg(unix)]
    #[test]
    fn reference_file_url_strips_fragment_and_decodes() {
        assert_eq!(
            local_path_from_reference("file:///Users/me/shots/01%20dark.png#L10-L20"),
            Some(p("/Users/me/shots/01 dark.png"))
        );
        assert_eq!(
            local_path_from_reference("file://localhost/tmp/a.png"),
            Some(p("/tmp/a.png"))
        );
    }

    #[test]
    fn reference_rejects_unsafe_and_non_local() {
        for bad in [
            "",
            "file://evil.example/share/a.png",
            "file:////evil.example/share/a.png",
            "file:///%5c%5cevil%5cshare%5ca.png",
            "file:///tmp/bad%00name.png",
            "//evil.example/share/a.png",
            "\\\\evil\\share\\a.png",
            "https://example.com/a.png",
            "data:image/png;base64,AAAA",
            "javascript:alert(1)",
            "relative/a.png",
            "a.png",
            "/tmp/a\u{0}.png",
            "/",
        ] {
            assert_eq!(local_path_from_reference(bad), None, "{bad:?}");
        }
    }

    // `/s/..` を絶対 path として扱う前提（Windows の CI は compile check のみ）
    #[cfg(unix)]
    #[test]
    fn reference_accepts_plain_absolute_path() {
        assert_eq!(
            local_path_from_reference("/Users/me/a.png"),
            Some(p("/Users/me/a.png"))
        );
    }

    // `/s/..` を絶対 path として扱う前提（Windows の CI は compile check のみ）
    #[cfg(unix)]
    #[test]
    fn extract_collects_links_images_and_bare_urls_in_order_dedup_first_wins() {
        let md = "見て [01-dark.png](file:///s/01-dark.png) と ![shot](file:///s/02.png)\n\n\
                  素の file:///s/arch.drawio もある。もう一度 [again](file:///s/01-dark.png#L3)\n\n\
                  ![abs](/s/03.webp) [r](file:///s/report.html) [code](file:///s/lib.rs)";
        let refs = extract_local_file_refs(md);
        let got: Vec<(&str, LocalFileKind)> = refs
            .iter()
            .map(|r| (r.path.to_str().unwrap(), r.kind))
            .collect();
        assert_eq!(
            got,
            vec![
                ("/s/01-dark.png", LocalFileKind::Image),
                ("/s/02.png", LocalFileKind::Image),
                ("/s/arch.drawio", LocalFileKind::Drawio),
                ("/s/03.webp", LocalFileKind::Image),
                ("/s/report.html", LocalFileKind::Html),
                ("/s/lib.rs", LocalFileKind::Other),
            ]
        );
    }

    // pulldown-cmark は `_` / `[` 等の区切り文字で Text イベントを分けるので、素の URL が途中で切れないこと
    #[cfg(unix)]
    #[test]
    fn extract_bare_urls_survive_markdown_delimiter_characters() {
        let md = "保存先 file:///s/_internal/shot_01.png と file:///s/routes/[id]/view.html を見て";
        let paths: Vec<PathBuf> = extract_local_file_refs(md)
            .into_iter()
            .map(|r| r.path)
            .collect();
        assert_eq!(
            paths,
            vec![p("/s/_internal/shot_01.png"), p("/s/routes/[id]/view.html")]
        );
    }

    // `/s/..` を絶対 path として扱う前提（Windows の CI は compile check のみ）
    #[cfg(unix)]
    #[test]
    fn extract_ignores_code_blocks_inline_code_and_remote() {
        let md = "```\nfile:///s/in-block.png\n```\n\n`file:///s/inline.png` \
                  ![remote](https://example.com/a.png) [x](file://evil.example/a.png)";
        assert!(extract_local_file_refs(md).is_empty());
    }

    // `/s/..` を絶対 path として扱う前提（Windows の CI は compile check のみ）
    #[cfg(unix)]
    #[test]
    fn shelf_keeps_existing_media_only_and_caps() {
        let refs = extract_local_file_refs(
            "[a](file:///s/a.png) [b](file:///s/missing.png) [c](file:///s/c.rs) [d](file:///s/d.html)",
        );
        let shelf = media_shelf_entries(refs, |path| path != Path::new("/s/missing.png"));
        let paths: Vec<_> = shelf.iter().map(|r| r.path.clone()).collect();
        assert_eq!(paths, vec![p("/s/a.png"), p("/s/d.html")]);

        let many: String = (0..30)
            .map(|i| format!("[i](file:///s/{i}.png) "))
            .collect();
        let shelf = media_shelf_entries(extract_local_file_refs(&many), |_| true);
        assert_eq!(shelf.len(), MAX_SHELF_ENTRIES);
        assert_eq!(shelf[0].path, p("/s/0.png"));
    }

    #[test]
    fn image_board_html_embeds_data_uri_and_escapes_name() {
        let html = image_board_html("a\"<b>.png", "image/png", "QUJD");
        assert!(html.contains("src=\"data:image/png;base64,QUJD\""));
        assert!(html.contains("a&quot;&lt;b&gt;.png"));
        assert!(!html.contains("file://"));
        assert!(!html.contains("<b>"));
    }

    #[test]
    fn image_mime_maps_supported_extensions() {
        assert_eq!(image_mime(&p("/a.PNG")), Some("image/png"));
        assert_eq!(image_mime(&p("/a.jpeg")), Some("image/jpeg"));
        assert_eq!(image_mime(&p("/a.svg")), Some("image/svg+xml"));
        assert_eq!(image_mime(&p("/a.webp")), Some("image/webp"));
        assert_eq!(image_mime(&p("/a.gif")), None);
    }

    #[test]
    fn html_show_body_matches_repo_message_show_wire() {
        let body = html_show_body(
            "<p>x</p>".into(),
            Some("r.html".into()),
            Some("feat".into()),
        );
        assert_eq!(body["type"], "show");
        assert_eq!(body["pane_id"], "main");
        assert_eq!(body["content"]["html"], "<p>x</p>");
        assert_eq!(body["append"], false);
        assert_eq!(body["title"], "r.html");
        assert_eq!(body["lane"], "feat");
        let root = html_show_body("<p>x</p>".into(), None, None);
        assert!(root.get("lane").is_none());
        assert!(root.get("title").is_none());
    }

    // `/s/..` を絶対 path として扱う前提（Windows の CI は compile check のみ）
    #[cfg(unix)]
    #[test]
    fn default_open_command_passes_path_as_single_arg() {
        let (_program, args) = default_open_command(&p("/s/a b&c.png"));
        assert_eq!(args, vec![OsString::from("/s/a b&c.png")]);
    }

    // `/s/..` を絶対 path として扱う前提（Windows の CI は compile check のみ）
    #[cfg(unix)]
    #[test]
    fn open_with_default_app_refuses_non_media_and_missing() {
        assert!(open_with_default_app(&p("relative.png")).is_err());
        assert!(open_with_default_app(&p("/definitely/missing/a.png")).is_err());
        // 実在しても Other（実行され得る種類）は開かない
        let dir = std::env::temp_dir().join(format!("vp-media-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("run.command");
        std::fs::write(&script, "echo hi").unwrap();
        let err = open_with_default_app(&script).unwrap_err();
        assert!(err.contains("外部で開く対象ではありません"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_capped_rejects_oversize_and_non_file() {
        let dir = std::env::temp_dir().join(format!("vp-media-cap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.html");
        std::fs::write(&f, "0123456789").unwrap();
        assert_eq!(read_capped(&f, 10).unwrap().len(), 10);
        assert!(read_capped(&f, 9).is_err());
        assert!(read_capped(&dir, 100).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
