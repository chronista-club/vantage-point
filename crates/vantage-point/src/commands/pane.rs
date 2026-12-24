use anyhow::Result;
use clap::Subcommand;

use crate::commands::process_client::{
    daemon_repo_request_blocking, resolve_repo_path_from_target,
};
use crate::config::Config;
use crate::protocol::{Content, RepoMessage};

/// Pane サブコマンド
#[derive(Subcommand)]
pub enum PaneCommands {
    /// ペインにコンテンツを表示
    Show {
        /// 表示するコンテンツ（`--file` を使う時は省く）
        content: Option<String>,
        /// 本文をファイルから読む。`.drawio` / `.drawio.svg` / `.drawio.xml` は format 省略時に drawio とみなし、
        /// Board が元ファイルを draw.io で開けるよう絶対 path も渡す
        #[arg(long, value_name = "PATH")]
        file: Option<std::path::PathBuf>,
        /// コンテンツ形式: markdown（デフォルト）, html, log, browser, url, drawio
        #[arg(long, short)]
        format: Option<String>,
        /// 表示先ペインID（デフォルト: main）
        #[arg(long)]
        pane_id: Option<String>,
        /// 既存コンテンツに追記
        #[arg(long)]
        append: bool,
        /// ペインタブのタイトル
        #[arg(long)]
        title: Option<String>,
        /// 接続先repo名またはインデックス
        #[arg(long)]
        target: Option<String>,
    },
    /// ペインをクリア
    Clear {
        /// クリアするペインID（デフォルト: main）
        #[arg(long)]
        pane_id: Option<String>,
        /// 接続先repo名またはインデックス
        #[arg(long)]
        target: Option<String>,
    },
    /// board の item を 1 枚消す（= GUI の thumbnail ✕ と同じ `board_delete_item`）。
    /// id は `vp pane show` の応答 `(id=…)` か MCP `read_board` で取る
    Delete {
        /// 消す board item の id
        item_id: String,
        /// 接続先repo名またはインデックス
        #[arg(long)]
        target: Option<String>,
    },
}

/// `.drawio` 系のファイル名か（`.drawio` / `.drawio.svg` / `.drawio.xml`、大文字小文字を問わない）。
/// vp-app 側の `drawio::is_drawio_path` と同じ規則（vp-app は本 crate に依存しないので写しを持つ）。
pub fn is_drawio_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let base = lower.rsplit(['/', '\\']).next().unwrap_or("");
    [".drawio", ".drawio.svg", ".drawio.xml"]
        .iter()
        .any(|ext| base.len() > ext.len() && base.ends_with(ext))
}

/// drawio item に保存してよい source_path か（絶対 path かつ `.drawio` 系）。daemon の `show` と MCP `show` が使う。
/// GUI はさらに実在・通常ファイルかを開く直前に確かめる（vp-app `drawio::validate_source_path`）。
pub fn check_drawio_source_path(path: &str) -> Result<(), String> {
    if !std::path::Path::new(path).is_absolute() {
        return Err(format!(
            "source_path は絶対 path で指定してください: {path}"
        ));
    }
    if !is_drawio_path(path) {
        return Err(format!(
            "source_path は .drawio / .drawio.svg / .drawio.xml のファイルに限ります: {path}"
        ));
    }
    Ok(())
}

/// Board に載せる image thumb（data URI）の 1 枚あたり最大バイト数（1 MiB）。
/// app↔daemon の Unison 1 メッセージ 8 MiB 上限に対して余裕を保つ。
pub const MAX_BOARD_IMAGE_THUMB_BYTES: usize = 1024 * 1024;

/// Board で扱う画像ファイル拡張子か（`.png` / `.jpg` / `.jpeg` / `.webp` / `.svg`、大文字小文字不問）。
/// `.drawio.svg` は draw.io 側を優先して除外する。
pub fn is_image_path(path: &str) -> bool {
    if is_drawio_path(path) {
        return false;
    }
    let lower = path.to_ascii_lowercase();
    let base = lower.rsplit(['/', '\\']).next().unwrap_or("");
    let Some((stem, ext)) = base.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty() && matches!(ext, "png" | "jpg" | "jpeg" | "webp" | "svg")
}

/// image item に保存してよい source_path か（絶対 path・UNC 禁止・制御文字無し・画像拡張子）。
/// daemon の `show` と MCP `show` が使う。
pub fn check_image_source_path(path: &str) -> Result<(), String> {
    if path.chars().any(char::is_control) {
        return Err("source_path に制御文字は使えません".to_string());
    }
    if path.starts_with("//")
        || path.starts_with("\\\\")
        || path.starts_with("/\\")
        || path.starts_with("\\/")
    {
        return Err(format!(
            "UNC / ネットワーク path は許可されていません: {path}"
        ));
    }
    if !std::path::Path::new(path).is_absolute() {
        return Err(format!(
            "source_path は絶対 path で指定してください: {path}"
        ));
    }
    if !is_image_path(path) {
        return Err(format!(
            "source_path は画像ファイル（png / jpg / jpeg / webp / svg）に限ります: {path}"
        ));
    }
    Ok(())
}

/// image item の縮小版 `thumb` が安全な data URI かつ上限以内か検証する。
pub fn check_image_thumb(thumb: &str) -> Result<(), String> {
    if thumb.len() > MAX_BOARD_IMAGE_THUMB_BYTES {
        return Err(format!(
            "image thumb が上限（{} バイト）を超えています: {} バイト",
            MAX_BOARD_IMAGE_THUMB_BYTES,
            thumb.len()
        ));
    }
    const ALLOWED_PREFIXES: &[&str] = &[
        "data:image/png;base64,",
        "data:image/jpeg;base64,",
        "data:image/webp;base64,",
        "data:image/gif;base64,",
        "data:image/svg+xml;base64,",
    ];
    let Some(rest) = ALLOWED_PREFIXES
        .iter()
        .find_map(|prefix| thumb.strip_prefix(prefix))
    else {
        return Err(
            "image thumb は許可された data:image/<type>;base64,... 形式に限ります".to_string(),
        );
    };
    if rest.is_empty()
        || !rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
    {
        return Err("image thumb の base64 部分が不正です".to_string());
    }
    Ok(())
}

/// draw.io の図らしい本文か（`<mxfile` / `<mxGraphModel` を含む）。ファイルを読んで貼る時の取り違え防止。
pub fn looks_like_drawio(body: &str) -> bool {
    body.contains("<mxfile") || body.contains("<mxGraphModel")
}

/// CLI `--format` / MCP `content_type` の語から [`Content`] を作る。未知の語は markdown。
pub fn content_from_format(format: &str, body: String, source_path: Option<String>) -> Content {
    match format {
        "html" => Content::Html(body),
        "log" => Content::Log(body),
        "url" | "browser" => Content::Url(body),
        "drawio" => Content::Drawio {
            xml: body,
            source_path,
        },
        "image" => Content::Image {
            source_path,
            thumb: body,
        },
        _ => Content::Markdown(body),
    }
}

/// `vp pane show` の入力を (format, 本文, 元ファイルの絶対 path) にそろえる。
/// 本文は位置引数か `--file` のどちらか一方。format 省略時は `--file` の拡張子から drawio を推定し、他は markdown。
pub fn resolve_show_input(
    content: Option<String>,
    file: Option<&std::path::Path>,
    format: Option<&str>,
) -> Result<(String, String, Option<String>)> {
    match (content, file) {
        (Some(_), Some(_)) => anyhow::bail!("content と --file は同時に指定できません"),
        (None, None) => anyhow::bail!("表示する content か --file <PATH> を指定してください"),
        (Some(body), None) => Ok((format.unwrap_or("markdown").to_string(), body, None)),
        (None, Some(path)) => {
            let abs = dunce::canonicalize(path)
                .map_err(|e| anyhow::anyhow!("--file {} を開けません: {e}", path.display()))?;
            let body = std::fs::read_to_string(&abs)
                .map_err(|e| anyhow::anyhow!("--file {} を読めません: {e}", abs.display()))?;
            let abs_str = abs.to_string_lossy().into_owned();
            let format = match format {
                Some(f) => f.to_string(),
                None if is_drawio_path(&abs_str) => "drawio".to_string(),
                None => "markdown".to_string(),
            };
            Ok((format, body, Some(abs_str)))
        }
    }
}

pub fn execute(cmd: PaneCommands, config: &Config) -> Result<()> {
    match cmd {
        PaneCommands::Show {
            content,
            file,
            format,
            pane_id,
            append,
            title,
            target,
        } => {
            let repo_path = resolve_repo_path_from_target(target.as_deref(), config)?;
            let pane_id = pane_id.unwrap_or_else(|| "main".to_string());

            let (format, body, source_path) =
                resolve_show_input(content, file.as_deref(), format.as_deref())?;
            let content_enum = content_from_format(&format, body, source_path);

            let msg = RepoMessage::Show {
                pane_id: pane_id.clone(),
                content: content_enum,
                append,
                title,
                lane: Some(crate::mcp::SelfLane::detect().lane_name),
                scope: None,
            };
            let res = daemon_repo_request_blocking(
                crate::cli::daemon_port(),
                &repo_path,
                "show",
                serde_json::to_value(&msg)?,
            )?;

            match res.get("id").and_then(|v| v.as_str()) {
                Some(id) => println!("Content displayed in pane '{}' (id={})", pane_id, id),
                None => println!("Content displayed in pane '{}'", pane_id),
            }
            Ok(())
        }
        PaneCommands::Clear { pane_id, target } => {
            let repo_path = resolve_repo_path_from_target(target.as_deref(), config)?;
            let pane_id = pane_id.unwrap_or_else(|| "main".to_string());

            let msg = RepoMessage::Clear {
                pane_id: pane_id.clone(),
                lane: Some(crate::mcp::SelfLane::detect().lane_name),
                scope: None,
            };
            daemon_repo_request_blocking(
                crate::cli::daemon_port(),
                &repo_path,
                "clear",
                serde_json::to_value(&msg)?,
            )?;
            println!("Pane '{}' cleared", pane_id);
            Ok(())
        }
        PaneCommands::Delete { item_id, target } => {
            let repo_path = resolve_repo_path_from_target(target.as_deref(), config)?;
            let payload = serde_json::json!({
                "item_id": item_id,
                "lane": crate::mcp::SelfLane::detect().lane_name,
            });
            daemon_repo_request_blocking(
                crate::cli::daemon_port(),
                &repo_path,
                "board_delete_item",
                payload,
            )?;
            println!("Board item '{}' deleted", item_id);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drawio_paths_are_recognized_case_insensitively() {
        assert!(is_drawio_path("docs/a.drawio"));
        assert!(is_drawio_path("A.DRAWIO"));
        assert!(is_drawio_path("a.drawio.svg"));
        assert!(is_drawio_path("a.drawio.xml"));
        assert!(!is_drawio_path("a.svg"));
        assert!(!is_drawio_path("a.xml"));
        assert!(!is_drawio_path(".drawio"));
    }

    #[test]
    fn content_from_format_maps_known_kinds_and_defaults_to_markdown() {
        assert!(matches!(
            content_from_format("html", "x".into(), None),
            Content::Html(_)
        ));
        assert!(matches!(
            content_from_format("log", "x".into(), None),
            Content::Log(_)
        ));
        assert!(matches!(
            content_from_format("url", "x".into(), None),
            Content::Url(_)
        ));
        assert!(matches!(
            content_from_format("browser", "http://localhost:3000".into(), None),
            Content::Url(_)
        ));
        assert!(matches!(
            content_from_format("nope", "x".into(), None),
            Content::Markdown(_)
        ));
        match content_from_format("drawio", "<mxfile/>".into(), Some("/a.drawio".into())) {
            Content::Drawio { xml, source_path } => {
                assert_eq!(xml, "<mxfile/>");
                assert_eq!(source_path.as_deref(), Some("/a.drawio"));
            }
            other => panic!("unexpected {other:?}"),
        }
        match content_from_format(
            "image",
            "data:image/png;base64,AAAA".into(),
            Some("/tmp/a.png".into()),
        ) {
            Content::Image { source_path, thumb } => {
                assert_eq!(source_path.as_deref(), Some("/tmp/a.png"));
                assert_eq!(thumb, "data:image/png;base64,AAAA");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn image_source_path_and_thumb_validation() {
        assert!(is_image_path("/tmp/shot.png"));
        assert!(is_image_path("/tmp/SHOT.WEBP"));
        assert!(!is_image_path("/tmp/a.drawio.svg"));
        assert!(!is_image_path("/tmp/.png"));
        assert!(!is_image_path("/tmp/a.html"));

        assert!(check_image_source_path("/tmp/shot.png").is_ok());
        assert!(check_image_source_path("rel/shot.png").is_err());
        assert!(check_image_source_path("//evil/share/shot.png").is_err());
        assert!(check_image_source_path(r"\\evil\share\shot.png").is_err());
        assert!(check_image_source_path(r"/\evil/share/shot.png").is_err());
        assert!(check_image_source_path(r"\/evil/share/shot.png").is_err());
        assert!(check_image_source_path("/tmp/evil.command").is_err());
        assert!(check_image_source_path("/tmp/a\0b.png").is_err());

        assert!(check_image_thumb("data:image/png;base64,AAAA").is_ok());
        assert!(check_image_thumb("data:image/jpeg;base64,abcd1234+/=").is_ok());
        assert!(check_image_thumb("data:text/html;base64,AAAA").is_err());
        assert!(check_image_thumb("data:image/png;base64,").is_err());
        assert!(check_image_thumb("data:image/png;base64,bad!char").is_err());
        let oversized = format!(
            "data:image/png;base64,{}",
            "A".repeat(MAX_BOARD_IMAGE_THUMB_BYTES)
        );
        assert!(check_image_thumb(&oversized).is_err());
    }

    #[test]
    fn resolve_show_input_reads_file_and_infers_drawio() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("flow.drawio");
        std::fs::write(&file, "<mxfile><diagram name=\"p1\"/></mxfile>").unwrap();

        let (format, body, source) = resolve_show_input(None, Some(&file), None).unwrap();
        assert_eq!(format, "drawio");
        assert!(body.starts_with("<mxfile>"));
        let source = source.expect("file 指定時は絶対 path を持つ");
        assert!(std::path::Path::new(&source).is_absolute());
        assert!(source.ends_with("flow.drawio"));

        // 明示 format は推定より優先する
        let (format, _, _) = resolve_show_input(None, Some(&file), Some("log")).unwrap();
        assert_eq!(format, "log");
    }

    #[test]
    fn resolve_show_input_keeps_positional_content_and_defaults() {
        let (format, body, source) = resolve_show_input(Some("# hi".into()), None, None).unwrap();
        assert_eq!((format.as_str(), body.as_str()), ("markdown", "# hi"));
        assert!(source.is_none());

        let (format, body, source) =
            resolve_show_input(Some("<mxfile/>".into()), None, Some("drawio")).unwrap();
        assert_eq!((format.as_str(), body.as_str()), ("drawio", "<mxfile/>"));
        assert!(source.is_none(), "XML 直渡しは元 path を持たない");
    }

    #[test]
    fn resolve_show_input_rejects_missing_or_double_input() {
        assert!(resolve_show_input(None, None, None).is_err());
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.md");
        std::fs::write(&file, "x").unwrap();
        assert!(resolve_show_input(Some("x".into()), Some(&file), None).is_err());
        assert!(resolve_show_input(None, Some(&dir.path().join("missing.drawio")), None).is_err());
    }
}
