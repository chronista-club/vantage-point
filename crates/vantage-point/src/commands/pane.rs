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
        /// コンテンツ形式: markdown（デフォルト）, html, log, url, drawio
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

/// draw.io の図らしい本文か（`<mxfile` / `<mxGraphModel` を含む）。ファイルを読んで貼る時の取り違え防止。
pub fn looks_like_drawio(body: &str) -> bool {
    body.contains("<mxfile") || body.contains("<mxGraphModel")
}

/// CLI `--format` / MCP `content_type` の語から [`Content`] を作る。未知の語は markdown。
pub fn content_from_format(format: &str, body: String, source_path: Option<String>) -> Content {
    match format {
        "html" => Content::Html(body),
        "log" => Content::Log(body),
        "url" => Content::Url(body),
        "drawio" => Content::Drawio {
            xml: body,
            source_path,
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
