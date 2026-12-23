use super::*;

// GUI は lane 以外の scope を無視するため、未知 scope を成功扱いにしない。
fn validate_board_scope(scope: Option<&str>) -> Result<Option<String>, McpError> {
    match scope {
        None | Some("lane") => Ok(None),
        Some(other) => Err(McpError::invalid_params(
            format!(
                "未対応の board scope: '{}'。board は 'lane'(既定) のみです（'proj' は 2026-07-23 に撤去）",
                other
            ),
            None,
        )),
    }
}

/// Parameters for the show tool
///
/// doc 52 §7: `pane_id` は撤去（board は per-lane の 1 枚 = board 固定で、pane_id は
/// dead field だった）。`append` も omit のまま（show は board に新 item を push する semantic）。
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ShowParams {
    /// Content to display
    #[schemars(
        description = "Content to display (markdown, html, plain text, a URL or JSON {\"url\":...,\"title\":...} for content_type='browser'/'url', draw.io <mxfile> XML, or an image data: URI thumbnail for content_type='image'). For content_type='drawio' you may pass an empty string together with source_path to read the file."
    )]
    pub content: String,

    /// Content type (markdown, html, log, browser, url, drawio, image)
    #[schemars(
        description = "Content type: 'markdown' (default), 'html', 'log', 'browser' (or 'url'; display an http(s) web page or localhost dev server inside the board's dedicated Browser WebView with navigation bar), 'drawio' (a draw.io <mxfile> XML diagram; the board shows its pages as SVG and can open the source file in the draw.io app), or 'image' (a local image rendered natively in GPUI; pass a downscaled data:image/*;base64,... thumbnail up to 1 MiB in content and an optional absolute image file path in source_path). Use 'markdown' for reports, tables and documents (rendered natively in GPUI). Use 'html' for a UI-First Blueprint / interactive visual mock: Vantage Point auto-injects the `--color-*` theme variables, so <style>, <script> and inline SVG are all allowed."
    )]
    pub content_type: Option<String>,

    /// Board item title
    #[schemars(description = "Title for this board item (shown in the history strip).")]
    pub title: Option<String>,

    /// board scope（board モデル）: どの board に貼るか。
    #[schemars(
        description = "Board to pin this content to. Only 'lane' (default; the current lane's board) is supported."
    )]
    pub scope: Option<String>,

    /// drawio / image の元ファイル（絶対 path）
    #[schemars(
        description = "For content_type='drawio' or 'image': absolute path of the source file. For drawio, the board keeps it to open in draw.io and track edits (and reads from it if content is empty). For image, the board loads the original from this path while displayed and falls back to the thumbnail in content if missing."
    )]
    #[serde(default)]
    pub source_path: Option<String>,
}

/// show の params から board に貼る [`crate::protocol::Content`] を作る（data + calculation、I/O は drawio の file 読みだけ）。
fn show_content(params: ShowParams) -> Result<crate::protocol::Content, McpError> {
    let content_type = params.content_type.as_deref().unwrap_or("markdown");
    if content_type == "image" {
        if let Some(path) = params.source_path.as_deref() {
            crate::commands::pane::check_image_source_path(path)
                .map_err(|e| McpError::invalid_params(e, None))?;
        }
        crate::commands::pane::check_image_thumb(&params.content)
            .map_err(|e| McpError::invalid_params(e, None))?;
        return Ok(crate::protocol::Content::Image {
            source_path: params.source_path,
            thumb: params.content,
        });
    }
    if content_type != "drawio" {
        return Ok(crate::commands::pane::content_from_format(
            content_type,
            params.content,
            None,
        ));
    }
    if let Some(path) = params.source_path.as_deref() {
        crate::commands::pane::check_drawio_source_path(path)
            .map_err(|e| McpError::invalid_params(e, None))?;
    }
    let xml = if params.content.trim().is_empty() {
        let Some(path) = params.source_path.as_deref() else {
            return Err(McpError::invalid_params(
                "content_type='drawio' には content（<mxfile> XML）か source_path が必要です"
                    .to_string(),
                None,
            ));
        };
        if !std::path::Path::new(path).is_absolute() {
            return Err(McpError::invalid_params(
                format!("source_path は絶対 path で指定してください: {path}"),
                None,
            ));
        }
        let body = std::fs::read_to_string(path).map_err(|e| {
            McpError::invalid_params(format!("source_path {path} を読めません: {e}"), None)
        })?;
        if !crate::commands::pane::looks_like_drawio(&body) {
            return Err(McpError::invalid_params(
                format!(
                    "source_path {path} は draw.io の図ではありません（<mxfile> がありません）"
                ),
                None,
            ));
        }
        body
    } else {
        params.content
    };
    Ok(crate::protocol::Content::Drawio {
        xml,
        source_path: params.source_path,
    })
}

/// Parameters for the clear tool
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ClearParams {
    /// board scope to clear
    #[schemars(description = "Board to clear. Only 'lane' (default) is supported.")]
    pub scope: Option<String>,
}

/// Parameters for the update tool（doc 52 §5: id 指定 in-place 置換）
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct UpdateParams {
    /// Board item id（read_board で取得した現在の id）
    #[schemars(
        description = "The id of the board item to replace. Obtain it from read_board first."
    )]
    pub id: String,

    /// New content
    #[schemars(
        description = "The new content (markdown, html, plain text, or URL / JSON {\"url\":...,\"title\":...} for browser/url)"
    )]
    pub content: String,

    /// Content type
    #[schemars(
        description = "Content type: 'markdown', 'html', 'log', 'browser', 'url', 'drawio', or 'image'. Omit to keep the item's current type (only pass this when you intend to change how the content is rendered). 'markdown' is for reports, tables and documents; 'html' is for a UI-First Blueprint / interactive visual mock (the `--color-*` theme variables are auto-injected; <style>, <script> and inline SVG are allowed); 'browser' (or 'url') renders an http(s) URL or local dev server inside the dedicated Browser WebView."
    )]
    pub content_type: Option<String>,

    /// board scope
    #[schemars(description = "Board to update. Only 'lane' (default) is supported.")]
    pub scope: Option<String>,
}

/// Parameters for the read_board tool（doc 52 §4 中継台 + §5 identity）
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ReadBoardParams {
    /// board scope
    #[schemars(description = "Board to read. Only 'lane' (default) is supported.")]
    pub scope: Option<String>,
}

/// Parameters for the capture_window tool
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct CaptureWindowParams {
    /// Save path
    #[schemars(
        description = "Save path for the PNG screenshot (default: <VP state dir>/scratch/shots/vp-canvas-{timestamp}.png, auto-removed after 7 days)"
    )]
    pub path: Option<String>,
}

/// `read_board` の 1 item 分の表示テキストを組み立てる（calculation）。
///
/// `image` item は base64 の縮小版 `thumb` を agent の context へ流さず、`sourcePath` だけを返す。
fn format_board_item_for_read_board(it: &serde_json::Value, cursor: Option<&str>) -> String {
    let id = it.get("id").and_then(|v| v.as_str()).unwrap_or("?");
    let title = it
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("(untitled)");
    let ct = it
        .get("contentType")
        .and_then(|v| v.as_str())
        .unwrap_or("?");
    let updated = it
        .get("updatedAt")
        .or_else(|| it.get("createdAt"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let viewing = if cursor == Some(id) {
        " ★ 今表示中"
    } else {
        ""
    };
    let stamp = if updated.is_empty() {
        String::new()
    } else {
        format!(" · 更新 {}", updated)
    };
    let body = if ct == "image" {
        match it
            .get("sourcePath")
            .or_else(|| it.get("source_path"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            Some(path) => format!("image: {path}"),
            None => "(image: source_path なし)".to_string(),
        }
    } else {
        it.get("content")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    format!(
        "\n\n─── id={} [{}] {}{}{} ───\n{}",
        id, ct, title, stamp, viewing, body
    )
}

#[tool_router(router = canvas_router, vis = "pub(crate)")]
impl VantageMcp {
    /// Show content in the browser viewer
    #[tool(
        description = "Pin content to the current lane's board. Use 'markdown' for reports, tables and documents (pure GPUI rendering) and 'html' for a UI-First Blueprint / interactive visual mock (Vantage Point auto-injects the `--color-*` theme variables; <style>, <script> and inline SVG are allowed). Use content_type='browser' (or 'url') to open an http(s) web page or local dev server in the board's dedicated Browser WebView, and content_type='drawio' (with source_path when it comes from a file) for draw.io diagrams."
    )]
    async fn show(
        &self,
        rmcp::handler::server::wrapper::Parameters(params): rmcp::handler::server::wrapper::Parameters<ShowParams>,
    ) -> Result<CallToolResult, McpError> {
        let scope = validate_board_scope(params.scope.as_deref())?;
        let title = params.title.clone();
        let content = show_content(params)?;

        // 古い wire consumer との互換のため pane_id と append は残し、MCP では main に固定する。
        let msg = RepoMessage::Show {
            pane_id: "main".to_string(),
            content,
            append: false,
            title,
            lane: Some(SelfLane::detect().lane_name),
            scope,
        };

        let res = self.process_call("show", &msg).await?;

        let text = match res.get("id").and_then(|v| v.as_str()) {
            Some(id) => format!("Content pinned to the board. id={id}"),
            None => "Content pinned to the board.".to_string(),
        };
        Ok(CallToolResult::success(vec![
            rmcp::model::ContentBlock::text(text),
        ]))
    }

    /// Clear content in a pane
    #[tool(description = "Clear content in a specific pane of the browser viewer")]
    async fn clear(
        &self,
        rmcp::handler::server::wrapper::Parameters(params): rmcp::handler::server::wrapper::Parameters<ClearParams>,
    ) -> Result<CallToolResult, McpError> {
        let scope = validate_board_scope(params.scope.as_deref())?;
        let msg = RepoMessage::Clear {
            pane_id: "main".to_string(),
            lane: Some(SelfLane::detect().lane_name),
            scope,
        };
        self.process_call("clear", &msg).await?;
        Ok(CallToolResult::success(vec![
            rmcp::model::ContentBlock::text("Board cleared.".to_string()),
        ]))
    }

    /// board item を id 指定で in-place 置換する（doc 52 §5）。
    #[tool(
        description = "Update (replace in place) a board item by id, keeping its position and title. Obtain the id from read_board first — updating by an unknown id fails loudly on purpose, so you never silently create a duplicate. Use this to keep a pinned item current (a progress table, test results, a design's current form): read_board → recognize the item by its title/content → update it by id."
    )]
    async fn update(
        &self,
        rmcp::handler::server::wrapper::Parameters(params): rmcp::handler::server::wrapper::Parameters<UpdateParams>,
    ) -> Result<CallToolResult, McpError> {
        let scope = validate_board_scope(params.scope.as_deref())?;
        let payload = serde_json::json!({
            "id": params.id,
            "content": params.content,
            "content_type": params.content_type,
            "lane": SelfLane::detect().lane_name,
            "scope": scope,
        });
        self.quic_call("board_update", payload).await?;
        Ok(CallToolResult::success(vec![
            rmcp::model::ContentBlock::text(format!("Board item {} updated.", params.id)),
        ]))
    }

    /// 呼び出し元 Lane の board を id 付き全文で読む（doc 52 §4 中継台 + §5 identity）。
    #[tool(
        description = "Read the current lane's board — every item with its id, title, content_type, and full content (newest first). Use this to (a) get an item's id before calling update, or (b) pull an item's full content to save it elsewhere (e.g. mcp__creo-memories__remember). The id is the stable handle: recognize the item you mean by its title/content, then mode on it by id."
    )]
    async fn read_board(
        &self,
        rmcp::handler::server::wrapper::Parameters(params): rmcp::handler::server::wrapper::Parameters<ReadBoardParams>,
    ) -> Result<CallToolResult, McpError> {
        let scope = validate_board_scope(params.scope.as_deref())?;
        let payload = serde_json::json!({
            "lane": SelfLane::detect().lane_name,
            "scope": scope,
        });
        let resp = self.quic_call("read_board", payload).await?;
        let items = resp
            .get("items")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let cursor = resp.get("cursor").and_then(|v| v.as_str());
        if items.is_empty() {
            return Ok(CallToolResult::success(vec![
                rmcp::model::ContentBlock::text("Board is empty.".to_string()),
            ]));
        }
        let mut out = format!("Board ({} items, newest first):", items.len());
        for it in &items {
            out.push_str(&format_board_item_for_read_board(it, cursor));
        }
        Ok(CallToolResult::success(vec![
            rmcp::model::ContentBlock::text(out),
        ]))
    }

    /// Capture the Vantage Point GUI window as a PNG screenshot
    ///
    /// ネイティブ screenshot backend（`vp shot` と同じ `screenshot::default_backend()`）で
    /// "Vantage Point" window を直接キャプチャする。旧設計（webview html2canvas を
    /// Daemon→WS 往復で回収）は往復の両端が移行時に撤去されて機能停止していたため、
    /// 往復依存を排して `vp shot` と機構を統一した（bug: canvas 可観測性の複合故障 B）。
    /// window 全体（sidebar + console + board）を撮るので、board が非表示なら「非表示のまま」が
    /// 正直に写る（= GUI の実可視状態が ground truth になる）。保存ファイルは Read ツールで確認可能。
    #[tool(
        description = "Capture the Vantage Point GUI window as a PNG screenshot (the whole window — sidebar, console, and board as actually visible). The saved file can be viewed with the Read tool."
    )]
    async fn capture_window(
        &self,
        rmcp::handler::server::wrapper::Parameters(params): rmcp::handler::server::wrapper::Parameters<CaptureWindowParams>,
    ) -> Result<CallToolResult, McpError> {
        use crate::screenshot::{CaptureFilter, default_backend};

        let output = params
            .path
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                let ts = chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string();
                crate::screenshot::default_window_capture_path(&ts)
            });

        let result = tokio::task::spawn_blocking(move || {
            let backend = default_backend();
            let filter = CaptureFilter {
                owner: "vp-app".into(),
                index: None,
                title_match: None,
            };
            backend.capture(&filter, Some(output))
        })
        .await
        .map_err(|e| McpError::internal_error(format!("capture task join 失敗: {}", e), None))?
        .map_err(|e| {
            McpError::internal_error(
                format!("Canvas capture 失敗: {}. GUI (vp-app) は起動している？", e),
                None,
            )
        })?;

        Ok(CallToolResult::success(vec![
            rmcp::model::ContentBlock::text(format!(
                "Screenshot saved: {}\nSize: {}x{} ({}ms)\nUse the Read tool to view this image.",
                result.path.display(),
                result.width,
                result.height,
                result.elapsed_ms
            )),
        ]))
    }
}

#[cfg(test)]
mod show_params_tests {
    use super::*;

    #[test]
    fn show_params_silently_ignores_append_true() {
        let json = r#"{"content":"hello","append":true}"#;
        let params: ShowParams = serde_json::from_str(json).expect("deserialize 失敗");
        assert_eq!(params.content, "hello");
        assert!(params.content_type.is_none());
        assert!(params.title.is_none());
    }

    #[test]
    fn show_params_silently_ignores_removed_pane_id() {
        let json = r#"{"content":"test","pane_id":"lead","append":false}"#;
        let params: ShowParams = serde_json::from_str(json).expect("deserialize 失敗");
        assert_eq!(params.content, "test");
    }

    #[test]
    fn show_params_deserializes_without_append() {
        let json = r#"{"content":"world","content_type":"html","title":"My Page"}"#;
        let params: ShowParams = serde_json::from_str(json).expect("deserialize 失敗");
        assert_eq!(params.content, "world");
        assert_eq!(params.content_type.as_deref(), Some("html"));
        assert_eq!(params.title.as_deref(), Some("My Page"));
    }

    #[test]
    fn show_params_accepts_drawio_with_source_path() {
        let json = r#"{"content":"<mxfile/>","content_type":"drawio","source_path":"/r/a.drawio"}"#;
        let params: ShowParams = serde_json::from_str(json).expect("deserialize 失敗");
        assert_eq!(params.source_path.as_deref(), Some("/r/a.drawio"));
        match show_content(params).expect("drawio") {
            crate::protocol::Content::Drawio { xml, source_path } => {
                assert_eq!(xml, "<mxfile/>");
                assert_eq!(source_path.as_deref(), Some("/r/a.drawio"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn drawio_with_empty_content_reads_source_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.drawio");
        std::fs::write(&file, "<mxfile><diagram name=\"p\"/></mxfile>").unwrap();
        let params = ShowParams {
            content: String::new(),
            content_type: Some("drawio".into()),
            title: None,
            scope: None,
            source_path: Some(file.to_string_lossy().into_owned()),
        };
        match show_content(params).expect("file 読み込み") {
            crate::protocol::Content::Drawio { xml, .. } => assert!(xml.contains("<diagram")),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn drawio_with_relative_or_missing_source_path_is_rejected_when_content_is_empty() {
        for path in ["a.drawio", "/definitely/missing/a.drawio"] {
            let params = ShowParams {
                content: String::new(),
                content_type: Some("drawio".into()),
                title: None,
                scope: None,
                source_path: Some(path.into()),
            };
            assert!(show_content(params).is_err(), "{path} は拒否する");
        }
    }

    #[test]
    fn drawio_source_path_must_be_a_drawio_file_with_mxfile_content() {
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("id_rsa");
        std::fs::write(&secret, "-----BEGIN PRIVATE KEY-----").unwrap();
        let fake = dir.path().join("fake.drawio");
        std::fs::write(&fake, "not a diagram").unwrap();
        for path in [&secret, &fake] {
            let params = ShowParams {
                content: String::new(),
                content_type: Some("drawio".into()),
                title: None,
                scope: None,
                source_path: Some(path.to_string_lossy().into_owned()),
            };
            assert!(
                show_content(params).is_err(),
                "{} は読まない",
                path.display()
            );
        }
        // content 直渡しでも、source_path が drawio でなければ拒否する
        let params = ShowParams {
            content: "<mxfile/>".into(),
            content_type: Some("drawio".into()),
            title: None,
            scope: None,
            source_path: Some("/tmp/x.command".into()),
        };
        assert!(show_content(params).is_err());
    }

    #[test]
    fn read_board_formats_image_with_source_path_and_omits_base64() {
        let item = serde_json::json!({
            "id": "img-1",
            "title": "shot.png",
            "contentType": "image",
            "content": "data:image/png;base64,VERYSECRETBASE64PAYLOAD",
            "sourcePath": "/tmp/shot.png",
            "createdAt": "2026-12-18T00:00:00Z"
        });
        let formatted = format_board_item_for_read_board(&item, Some("img-1"));
        assert!(formatted.contains("id=img-1 [image] shot.png"));
        assert!(formatted.contains("image: /tmp/shot.png"));
        assert!(
            !formatted.contains("VERYSECRETBASE64PAYLOAD"),
            "base64 thumb を agent context に流さない: {formatted}"
        );

        let no_path = serde_json::json!({
            "id": "img-2",
            "title": "shot2.png",
            "contentType": "image",
            "content": "data:image/png;base64,AAAA",
            "createdAt": "2026-12-18T00:00:00Z"
        });
        let formatted2 = format_board_item_for_read_board(&no_path, None);
        assert!(formatted2.contains("(image: source_path なし)"));
        assert!(!formatted2.contains("AAAA"));
    }

    #[test]
    fn show_params_requires_content_field() {
        let json = r#"{"content_type":"markdown"}"#;
        let result: Result<ShowParams, _> = serde_json::from_str(json);
        assert!(result.is_err(), "content が無くても成功してしまう");
    }
}
