//! draw.io（`.drawio`）対応の純粋ロジックと、draw.io デスクトップ版 CLI / アプリ起動の薄い I/O。
//!
//! - **data / calculation**: パス判定、`<mxfile>` のページ抽出、キャッシュキー、CLI 候補、書き出し引数、
//!   チャットリンクの振り分け、Board ステージの HTML 生成
//! - **actions**: CLI での SVG 書き出し（呼び出し側がバックグラウンドで走らせる）、キャッシュの剪定、外部アプリ起動
//!
//! 外部ネットワークには一切出ない。SVG は Board の子 WebView に `<img src="data:image/svg+xml;base64,…">` として
//! 渡すので、SVG 内のスクリプトは実行されない（CSP `connect-src 'none'` も維持）。設計は docs/design/100-drawio-board.md。

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Board 用の書き出しキャッシュに残すファイル数の上限。超えたら古いもの（mtime 順）から消す。
pub const RENDER_CACHE_KEEP: usize = 64;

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
fn parse_document(xml: &str) -> Result<roxmltree::Document<'_>, String> {
    let opts = roxmltree::ParsingOptions {
        allow_dtd: false,
        ..roxmltree::ParsingOptions::default()
    };
    roxmltree::Document::parse_with_options(xml, opts).map_err(|e| format!("XML を読めません: {e}"))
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
    let doc = parse_document(xml)?;
    let root = doc.root_element();
    if root.tag_name().name() != "svg" {
        return Ok(xml.to_string());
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
    let digest = Sha256::digest(content.as_bytes());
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
        "--timeout".into(),
        EXPORT_TIMEOUT_SECS.to_string().into(),
        "--output".into(),
        output.as_os_str().to_owned(),
        input.as_os_str().to_owned(),
    ]
}

/// 元ファイルの隣にある閲覧用 SVG の候補（`<stem>.svg` / `<stem>.drawio.svg`）。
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
        Some(cli) => match export_with_cli(cli, content, page_index, &key, cache_dir) {
            Ok(svg) => return DrawioRender::Svg(svg),
            Err(e) => Some(e),
        },
        None => None,
    };
    // 隣の閲覧用 SVG は 1 ページ目の絵なので、1 ページ目にだけ使う。
    if page_index == 0
        && let Some(src) = source_path
    {
        for cand in sibling_svg_candidates(src) {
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
        steps.push(OpenStep {
            program: "cmd".into(),
            args: vec!["/C".into(), "start".into(), "".into(), target],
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
    let plan = external_open_plan(path, &CliEnv::from_process(), Path::is_file);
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
