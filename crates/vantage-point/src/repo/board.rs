use super::hub::Hub;
use crate::db::SharedVpDb;
use crate::protocol::{BoardItem, Content, RepoMessage};

#[derive(Clone, Copy)]
pub(crate) struct BoardContext<'a> {
    /// board の永続 key（生パス。`lane_db_key` と違って正規化しない）
    pub repo_dir: &'a str,
    pub vpdb: Option<&'a SharedVpDb>,
    pub hub: &'a Hub,
}

const BOARD_PANE_ID: &str = "board";
const BOARD_CAPACITY: usize = 50;
/// 1 lane の Board で wire に載せる `image` thumb の合計上限（4 MiB）。
/// Unison の 1 メッセージ 8 MiB 上限を複数画像ピンでも絶対に超えさせないための予算。
/// 新しい item を優先して thumb を残し、予算超過分の古い image item は `source_path` を保ったまま thumb を落とす。
const MAX_BOARD_IMAGE_THUMBS_TOTAL_BYTES: usize = 4 * 1024 * 1024;

fn board_key(scope: Option<&str>, lane: Option<&str>) -> (String, String, Option<String>) {
    if scope == Some("proj") {
        return ("proj".to_string(), String::new(), None);
    }
    let lane_name = lane
        .map(vp_paths::canonical_lane_name)
        .filter(|s| *s != crate::repo::lane::ROOT_LANE_NAME)
        .unwrap_or("")
        .to_string();
    let broadcast_lane = if lane_name.is_empty() {
        None
    } else {
        Some(lane_name.clone())
    };
    ("lane".to_string(), lane_name, broadcast_lane)
}

/// board item の (content_type, 本文, 元ファイル path)。url は board に貼らない。
fn content_to_parts(content: &Content) -> Option<(&'static str, String, Option<String>)> {
    match content {
        Content::Markdown(s) => Some(("markdown", s.clone(), None)),
        Content::Html(s) => Some(("html", s.clone(), None)),
        Content::Log(s) => Some(("text", s.clone(), None)),
        Content::Drawio { xml, source_path } => Some(("drawio", xml.clone(), source_path.clone())),
        Content::Image { source_path, thumb } => {
            Some(("image", thumb.clone(), source_path.clone()))
        }
        Content::Url(_) => None,
    }
}

fn normalize_board_content_type(ct: &str) -> Option<&'static str> {
    match ct {
        "markdown" => Some("markdown"),
        "html" => Some("html"),
        "log" | "text" => Some("text"),
        "drawio" => Some("drawio"),
        "image" => Some("image"),
        _ => None,
    }
}

/// wire 送出前に `image` item の thumb 合計バイト数を `max_bytes` 以内へ収める（calculation）。
/// 先頭（最新）から順に予算を割り当て、収まらない古い image item は `source_path` を残して `content` を空にする。
fn cap_image_thumbs(items: &mut [BoardItem], max_bytes: usize) {
    let mut used = 0usize;
    for item in items.iter_mut() {
        if item.content_type != "image" || item.content.is_empty() {
            continue;
        }
        let len = item.content.len();
        if used.saturating_add(len) <= max_bytes {
            used += len;
        } else {
            item.content.clear();
        }
    }
}

fn extract_stack(rec: Option<&serde_json::Value>) -> (Vec<BoardItem>, Option<String>) {
    let Some(rec) = rec else {
        return (Vec::new(), None);
    };
    let stack = rec.get("stack");
    let mut items = stack
        .and_then(|s| s.get("items"))
        .and_then(|v| serde_json::from_value::<Vec<BoardItem>>(v.clone()).ok())
        .unwrap_or_default();
    cap_image_thumbs(&mut items, MAX_BOARD_IMAGE_THUMBS_TOTAL_BYTES);
    let cursor = stack
        .and_then(|s| s.get("cursor"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    (items, cursor)
}

async fn broadcast_board(
    ctx: BoardContext<'_>,
    board_scope: &str,
    lane_name: &str,
    broadcast_lane: Option<String>,
) -> Result<(), String> {
    let Some(vpdb) = ctx.vpdb else {
        return Ok(());
    };
    let rec = vpdb
        .load_board(ctx.repo_dir, board_scope, lane_name, BOARD_PANE_ID)
        .await
        .map_err(|e| format!("board load: {}", e))?;
    let (items, cursor) = extract_stack(rec.as_ref());
    ctx.hub.broadcast(RepoMessage::BoardUpdated {
        scope: board_scope.to_string(),
        lane: broadcast_lane,
        items,
        cursor,
    });
    Ok(())
}

pub(crate) async fn handle_canvas_command(
    ctx: BoardContext<'_>,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let Some(vpdb) = ctx.vpdb else {
        return Err("canvas_command: vpdb 未初期化".to_string());
    };
    let msg: RepoMessage =
        serde_json::from_value(payload).map_err(|e| format!("Invalid RepoMessage: {}", e))?;
    match msg {
        RepoMessage::Show {
            content,
            title,
            lane,
            scope,
            ..
        } => {
            let Some((content_type, content_str, source_path)) = content_to_parts(&content) else {
                return Ok(
                    serde_json::json!({"status": "skipped", "reason": "unsupported content"}),
                );
            };
            match content_type {
                "drawio" => {
                    if let Some(path) = source_path.as_deref() {
                        crate::commands::pane::check_drawio_source_path(path)?;
                    }
                }
                "image" => {
                    if let Some(path) = source_path.as_deref() {
                        crate::commands::pane::check_image_source_path(path)?;
                    }
                    crate::commands::pane::check_image_thumb(&content_str)?;
                }
                _ => {}
            }
            let (board_scope, lane_name, bc_lane) = board_key(scope.as_deref(), lane.as_deref());
            let created_at = chrono::Utc::now().to_rfc3339();
            let id = uuid::Uuid::new_v4().to_string();
            let mut item = serde_json::json!({
                "id": id,
                "content": content_str,
                "contentType": content_type,
                "title": title,
                "createdAt": created_at,
                "updatedAt": created_at,
            });
            if let Some(path) = source_path {
                item["sourcePath"] = serde_json::Value::String(path);
            }
            vpdb.append_board_item(
                ctx.repo_dir,
                &board_scope,
                &lane_name,
                BOARD_PANE_ID,
                &item,
                BOARD_CAPACITY,
            )
            .await
            .map_err(|e| format!("board append: {}", e))?;
            broadcast_board(ctx, &board_scope, &lane_name, bc_lane).await?;
            Ok(serde_json::json!({"status": "ok", "id": id}))
        }
        RepoMessage::Clear { lane, scope, .. } => {
            let (board_scope, lane_name, bc_lane) = board_key(scope.as_deref(), lane.as_deref());
            vpdb.clear_board(ctx.repo_dir, &board_scope, &lane_name, BOARD_PANE_ID)
                .await
                .map_err(|e| format!("board clear: {}", e))?;
            broadcast_board(ctx, &board_scope, &lane_name, bc_lane).await?;
            Ok(serde_json::json!({"status": "ok"}))
        }
        _ => Err("canvas_command: show/clear 以外のメッセージ".to_string()),
    }
}

pub(crate) async fn handle_board_delete_item(
    ctx: BoardContext<'_>,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let Some(vpdb) = ctx.vpdb else {
        return Err("board_delete_item: vpdb 未初期化".to_string());
    };
    let item_id = payload
        .get("item_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or("board_delete_item: item_id 必須")?
        .to_string();
    let (board_scope, lane_name, bc_lane) = board_key(
        payload.get("scope").and_then(|v| v.as_str()),
        payload.get("lane").and_then(|v| v.as_str()),
    );
    vpdb.delete_board_item(
        ctx.repo_dir,
        &board_scope,
        &lane_name,
        BOARD_PANE_ID,
        &item_id,
    )
    .await
    .map_err(|e| format!("board delete: {}", e))?;
    broadcast_board(ctx, &board_scope, &lane_name, bc_lane).await?;
    Ok(serde_json::json!({"status": "ok"}))
}

pub(crate) async fn handle_board_clear(
    ctx: BoardContext<'_>,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let Some(vpdb) = ctx.vpdb else {
        return Err("board_clear: vpdb 未初期化".to_string());
    };
    let (board_scope, lane_name, bc_lane) = board_key(
        payload.get("scope").and_then(|v| v.as_str()),
        payload.get("lane").and_then(|v| v.as_str()),
    );
    vpdb.clear_board(ctx.repo_dir, &board_scope, &lane_name, BOARD_PANE_ID)
        .await
        .map_err(|e| format!("board clear: {}", e))?;
    broadcast_board(ctx, &board_scope, &lane_name, bc_lane).await?;
    Ok(serde_json::json!({"status": "ok"}))
}

pub(crate) async fn handle_board_update(
    ctx: BoardContext<'_>,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let Some(vpdb) = ctx.vpdb else {
        return Err("board_update: vpdb 未初期化".to_string());
    };
    let item_id = payload
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or("board_update: id 必須")?
        .to_string();
    let content = payload
        .get("content")
        .and_then(|v| v.as_str())
        .ok_or("board_update: content 必須")?
        .to_string();
    // 省略時は既存 item の type を保つ。markdown 既定だと html item が silent に降格し、
    // webview の trust 境界（html=sandbox iframe / markdown=innerHTML）が崩れる。
    let content_type_arg = payload
        .get("content_type")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let (board_scope, lane_name, bc_lane) = board_key(
        payload.get("scope").and_then(|v| v.as_str()),
        payload.get("lane").and_then(|v| v.as_str()),
    );
    let rec = vpdb
        .load_board(ctx.repo_dir, &board_scope, &lane_name, BOARD_PANE_ID)
        .await
        .map_err(|e| format!("board load: {}", e))?;
    let (items, _) = extract_stack(rec.as_ref());
    let Some(existing) = items.iter().find(|it| it.id == item_id) else {
        return Err(format!(
            "board_update: id '{}' が board に無い（read_board で現在の id を確認してください）",
            item_id
        ));
    };
    let content_type = match content_type_arg.as_deref() {
        None => existing.content_type.clone(),
        Some(ct) => normalize_board_content_type(ct)
            .ok_or_else(|| {
                format!(
                    "board_update: content_type '{}' は board 非対応（markdown / html / log / drawio / image のみ）",
                    ct
                )
            })?
            .to_string(),
    };
    if content_type == "image" {
        crate::commands::pane::check_image_thumb(&content)?;
    }
    vpdb.update_board_item(
        ctx.repo_dir,
        &board_scope,
        &lane_name,
        BOARD_PANE_ID,
        &item_id,
        &content,
        &content_type,
    )
    .await
    .map_err(|e| format!("board update: {}", e))?;
    broadcast_board(ctx, &board_scope, &lane_name, bc_lane).await?;
    Ok(serde_json::json!({"status": "ok"}))
}

pub(crate) async fn handle_board_set_cursor(
    ctx: BoardContext<'_>,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let Some(vpdb) = ctx.vpdb else {
        return Err("board_set_cursor: vpdb 未初期化".to_string());
    };
    let item_id = payload
        .get("item_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or("board_set_cursor: item_id 必須")?
        .to_string();
    let (board_scope, lane_name, bc_lane) = board_key(
        payload.get("scope").and_then(|v| v.as_str()),
        payload.get("lane").and_then(|v| v.as_str()),
    );
    let rec = vpdb
        .load_board(ctx.repo_dir, &board_scope, &lane_name, BOARD_PANE_ID)
        .await
        .map_err(|e| format!("board load: {}", e))?;
    let (items, _) = extract_stack(rec.as_ref());
    if !items.iter().any(|it| it.id == item_id) {
        return Err(format!(
            "board_set_cursor: id '{}' が board に無い",
            item_id
        ));
    }
    vpdb.set_board_cursor(
        ctx.repo_dir,
        &board_scope,
        &lane_name,
        BOARD_PANE_ID,
        &item_id,
    )
    .await
    .map_err(|e| format!("board set_cursor: {}", e))?;
    broadcast_board(ctx, &board_scope, &lane_name, bc_lane).await?;
    Ok(serde_json::json!({"status": "ok"}))
}

pub(crate) async fn handle_board_read(
    ctx: BoardContext<'_>,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let Some(vpdb) = ctx.vpdb else {
        return Err("read_board: vpdb 未初期化".to_string());
    };
    let (board_scope, lane_name, _) = board_key(
        payload.get("scope").and_then(|v| v.as_str()),
        payload.get("lane").and_then(|v| v.as_str()),
    );
    let rec = vpdb
        .load_board(ctx.repo_dir, &board_scope, &lane_name, BOARD_PANE_ID)
        .await
        .map_err(|e| format!("board load: {}", e))?;
    let (items, cursor) = extract_stack(rec.as_ref());
    Ok(serde_json::json!({ "items": items, "cursor": cursor }))
}

pub(crate) async fn seed_boards(ctx: BoardContext<'_>) {
    let Some(vpdb) = ctx.vpdb else {
        return;
    };
    let rows = match vpdb.list_pane_contents(ctx.repo_dir).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("board seed: pane_contents list 失敗: {}", e);
            return;
        }
    };
    let mut seeded = 0usize;
    for rec in rows {
        if rec.get("pane_id").and_then(|v| v.as_str()) != Some(BOARD_PANE_ID) {
            continue;
        }
        let (items, cursor) = extract_stack(Some(&rec));
        if items.is_empty() {
            continue;
        }
        let scope = rec
            .get("scope")
            .and_then(|v| v.as_str())
            .unwrap_or("lane")
            .to_string();
        let lane_name = rec.get("lane_name").and_then(|v| v.as_str()).unwrap_or("");
        let bc_lane = if lane_name.is_empty() {
            None
        } else {
            Some(lane_name.to_string())
        };
        ctx.hub.broadcast(RepoMessage::BoardUpdated {
            scope,
            lane: bc_lane,
            items,
            cursor,
        });
        seeded += 1;
    }
    if seeded > 0 {
        tracing::info!("board seed: {} board を retained に投入", seeded);
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn board_handlers_need_only_the_board_context() {
        use super::*;
        use crate::db::VpDb;
        use std::sync::Arc;

        let db: SharedVpDb = Arc::new(VpDb::connect_mem().await.unwrap());
        let hub = Hub::new();
        let mut rx = hub.subscribe();
        let ctx = BoardContext {
            repo_dir: "/repos/vp",
            vpdb: Some(&db),
            hub: &hub,
        };

        handle_canvas_command(
            ctx,
            serde_json::json!({
                "type": "show", "pane_id": "main",
                "content": { "markdown": "leaf" }, "append": false, "title": "t"
            }),
        )
        .await
        .expect("show");

        let read = handle_board_read(ctx, serde_json::json!({}))
            .await
            .expect("read_board");
        assert_eq!(read["items"][0]["content"], "leaf");

        match rx
            .try_recv()
            .expect("show は BoardUpdated を broadcast する")
        {
            RepoMessage::BoardUpdated { scope, items, .. } => {
                assert_eq!(scope, "lane");
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].content, "leaf");
            }
            other => panic!("BoardUpdated 以外が流れた: {other:?}"),
        }

        let degraded = BoardContext {
            repo_dir: "/repos/vp",
            vpdb: None,
            hub: &hub,
        };
        assert!(
            handle_board_read(degraded, serde_json::json!({}))
                .await
                .is_err()
        );
        seed_boards(degraded).await;
        assert!(
            rx.try_recv().is_err(),
            "degrade では何も broadcast しない（no-op）"
        );
    }

    /// drawio は XML 本文と元ファイルの path を持って貼られ、board_update を経ても path を失わない。
    #[tokio::test]
    async fn drawio_show_keeps_source_path_through_update() {
        use crate::db::VpDb;
        use crate::repo::state::build_test_app_state_with;
        use crate::repo::unison_server::dispatch_repo_method;
        use std::sync::Arc;

        let db = Arc::new(VpDb::connect_mem().await.unwrap());
        let state = build_test_app_state_with("/repos/vp", Some(db)).await;

        let show = serde_json::json!({
            "type": "show", "pane_id": "main",
            "content": { "drawio": { "xml": "<mxfile/>", "source_path": "/repos/vp/docs/a.drawio" } },
            "append": false, "title": "a.drawio"
        });
        let res = dispatch_repo_method(&state, "show", show)
            .await
            .expect("show drawio");
        let id = res["id"].as_str().expect("id").to_string();

        let read = dispatch_repo_method(&state, "read_board", serde_json::json!({}))
            .await
            .expect("read_board");
        assert_eq!(read["items"][0]["contentType"], "drawio");
        assert_eq!(read["items"][0]["content"], "<mxfile/>");
        assert_eq!(read["items"][0]["sourcePath"], "/repos/vp/docs/a.drawio");

        dispatch_repo_method(
            &state,
            "board_update",
            serde_json::json!({ "id": id, "content": "<mxfile><diagram/></mxfile>", "content_type": "drawio" }),
        )
        .await
        .expect("board_update drawio");
        let read2 = dispatch_repo_method(&state, "read_board", serde_json::json!({}))
            .await
            .expect("read_board 2");
        assert_eq!(read2["items"][0]["contentType"], "drawio");
        assert_eq!(
            read2["items"][0]["sourcePath"], "/repos/vp/docs/a.drawio",
            "board_update は元ファイルの path を落とさない"
        );
    }

    /// source_path は絶対 path の `.drawio` 系だけ受ける（agent が任意の path を Board 経由で GUI に開かせない）。
    #[tokio::test]
    async fn drawio_show_rejects_non_drawio_or_relative_source_path() {
        use crate::db::VpDb;
        use crate::repo::state::build_test_app_state_with;
        use crate::repo::unison_server::dispatch_repo_method;
        use std::sync::Arc;

        let db = Arc::new(VpDb::connect_mem().await.unwrap());
        let state = build_test_app_state_with("/repos/vp", Some(db)).await;
        let ok = serde_json::json!({
            "type": "show", "pane_id": "main",
            "content": { "markdown": "keep" }, "append": false
        });
        dispatch_repo_method(&state, "show", ok)
            .await
            .expect("show markdown");
        for bad in ["/Applications/Evil.app", "/tmp/x.command", "docs/a.drawio"] {
            let show = serde_json::json!({
                "type": "show", "pane_id": "main",
                "content": { "drawio": { "xml": "<mxfile/>", "source_path": bad } },
                "append": false
            });
            assert!(
                dispatch_repo_method(&state, "show", show).await.is_err(),
                "{bad} は拒否する"
            );
        }
        let read = dispatch_repo_method(&state, "read_board", serde_json::json!({}))
            .await
            .expect("read_board");
        assert_eq!(
            read["items"].as_array().map(Vec::len),
            Some(1),
            "拒否した item は残さない"
        );
    }

    #[tokio::test]
    async fn image_show_persists_and_reads_back() {
        use crate::db::VpDb;
        use crate::repo::state::build_test_app_state_with;
        use crate::repo::unison_server::dispatch_repo_method;
        use std::sync::Arc;

        let db = Arc::new(VpDb::connect_mem().await.unwrap());
        let state = build_test_app_state_with("/repos/vp", Some(db)).await;

        let show = serde_json::json!({
            "type": "show", "pane_id": "main",
            "content": { "image": {
                "source_path": "/tmp/shot.png",
                "thumb": "data:image/png;base64,AAAA"
            } },
            "append": false, "title": "shot.png"
        });
        let res = dispatch_repo_method(&state, "show", show)
            .await
            .expect("show image");
        assert!(res["id"].as_str().is_some());

        let read = dispatch_repo_method(&state, "read_board", serde_json::json!({}))
            .await
            .expect("read_board");
        assert_eq!(read["items"][0]["contentType"], "image");
        assert_eq!(read["items"][0]["content"], "data:image/png;base64,AAAA");
        assert_eq!(read["items"][0]["sourcePath"], "/tmp/shot.png");
    }

    #[tokio::test]
    async fn image_show_rejects_bad_source_path_or_oversized_thumb() {
        use crate::db::VpDb;
        use crate::repo::state::build_test_app_state_with;
        use crate::repo::unison_server::dispatch_repo_method;
        use std::sync::Arc;

        let db = Arc::new(VpDb::connect_mem().await.unwrap());
        let state = build_test_app_state_with("/repos/vp", Some(db)).await;

        let bad_cases = [
            serde_json::json!({
                "type": "show", "pane_id": "main",
                "content": { "image": { "source_path": "rel/shot.png", "thumb": "data:image/png;base64,AAAA" } },
                "append": false
            }),
            serde_json::json!({
                "type": "show", "pane_id": "main",
                "content": { "image": { "source_path": "/tmp/evil.command", "thumb": "data:image/png;base64,AAAA" } },
                "append": false
            }),
            serde_json::json!({
                "type": "show", "pane_id": "main",
                "content": { "image": { "source_path": "/tmp/shot.png", "thumb": "not-a-data-uri" } },
                "append": false
            }),
            serde_json::json!({
                "type": "show", "pane_id": "main",
                "content": { "image": {
                    "source_path": "/tmp/shot.png",
                    "thumb": format!("data:image/png;base64,{}", "A".repeat(crate::commands::pane::MAX_BOARD_IMAGE_THUMB_BYTES))
                } },
                "append": false
            }),
        ];
        for bad in bad_cases {
            assert!(
                dispatch_repo_method(&state, "show", bad).await.is_err(),
                "不正な image show は拒否する"
            );
        }
    }

    #[test]
    fn cap_image_thumbs_keeps_newest_within_budget_and_preserves_source_path() {
        use super::{BoardItem, cap_image_thumbs};
        let mut items = vec![
            BoardItem {
                id: "new".into(),
                content: "a".repeat(300),
                content_type: "image".into(),
                title: None,
                created_at: "t3".into(),
                updated_at: None,
                source_path: Some("/tmp/new.png".into()),
            },
            BoardItem {
                id: "md".into(),
                content: "x".repeat(500),
                content_type: "markdown".into(),
                title: None,
                created_at: "t2".into(),
                updated_at: None,
                source_path: None,
            },
            BoardItem {
                id: "old".into(),
                content: "b".repeat(300),
                content_type: "image".into(),
                title: None,
                created_at: "t1".into(),
                updated_at: None,
                source_path: Some("/tmp/old.png".into()),
            },
        ];
        cap_image_thumbs(&mut items, 400);
        assert_eq!(items[0].content.len(), 300, "新しい image thumb は残す");
        assert_eq!(items[1].content.len(), 500, "markdown は触らない");
        assert!(
            items[2].content.is_empty(),
            "予算超過の古い image thumb は落とす"
        );
        assert_eq!(
            items[2].source_path.as_deref(),
            Some("/tmp/old.png"),
            "source_path は保つ"
        );
    }

    /// path 無しの markdown item は sourcePath を wire に出さない（旧 consumer の形を保つ）。
    #[tokio::test]
    async fn markdown_item_omits_source_path() {
        use crate::db::VpDb;
        use crate::repo::state::build_test_app_state_with;
        use crate::repo::unison_server::dispatch_repo_method;
        use std::sync::Arc;

        let db = Arc::new(VpDb::connect_mem().await.unwrap());
        let state = build_test_app_state_with("/repos/vp", Some(db)).await;
        let show = serde_json::json!({
            "type": "show", "pane_id": "main",
            "content": { "markdown": "x" }, "append": false
        });
        dispatch_repo_method(&state, "show", show)
            .await
            .expect("show");
        let read = dispatch_repo_method(&state, "read_board", serde_json::json!({}))
            .await
            .expect("read_board");
        assert!(read["items"][0].get("sourcePath").is_none());
    }

    #[tokio::test]
    async fn show_returns_the_item_id() {
        use crate::db::VpDb;
        use crate::repo::state::build_test_app_state_with;
        use crate::repo::unison_server::dispatch_repo_method;
        use std::sync::Arc;

        let db = Arc::new(VpDb::connect_mem().await.unwrap());
        let state = build_test_app_state_with("/repos/vp", Some(db)).await;

        let show = serde_json::json!({
            "type": "show", "pane_id": "main",
            "content": { "markdown": "first" }, "append": false, "title": "t"
        });
        let res = dispatch_repo_method(&state, "show", show)
            .await
            .expect("show");
        let id = res["id"].as_str().expect("show は貼った item の id を返す");
        assert_eq!(res["status"], "ok");

        let read = dispatch_repo_method(&state, "read_board", serde_json::json!({}))
            .await
            .expect("read_board");
        assert_eq!(
            read["items"][0]["id"], id,
            "返した id は board 上の item と一致する"
        );
    }

    #[tokio::test]
    async fn board_read_and_update_roundtrip() {
        use crate::db::VpDb;
        use crate::repo::state::build_test_app_state_with;
        use crate::repo::unison_server::dispatch_repo_method;
        use std::sync::Arc;

        let db = Arc::new(VpDb::connect_mem().await.unwrap());
        let state = build_test_app_state_with("/repos/vp", Some(db)).await;

        let show = serde_json::json!({
            "type": "show", "pane_id": "main",
            "content": { "markdown": "original" }, "append": false, "title": "t"
        });
        dispatch_repo_method(&state, "show", show)
            .await
            .expect("show");

        let read = dispatch_repo_method(&state, "read_board", serde_json::json!({}))
            .await
            .expect("read_board");
        let items = read["items"].as_array().expect("items array");
        assert_eq!(items.len(), 1);
        let id = items[0]["id"].as_str().expect("id").to_string();
        assert_eq!(items[0]["content"], "original");

        dispatch_repo_method(
            &state,
            "board_update",
            serde_json::json!({ "id": id, "content": "revised", "content_type": "html" }),
        )
        .await
        .expect("board_update");

        let read2 = dispatch_repo_method(&state, "read_board", serde_json::json!({}))
            .await
            .expect("read_board 2");
        assert_eq!(read2["items"][0]["content"], "revised", "in-place で反映");
        assert_eq!(read2["items"][0]["contentType"], "html");
        assert_eq!(read2["items"][0]["id"], id, "id 不変");
        assert_eq!(
            read2["items"].as_array().unwrap().len(),
            1,
            "item 数は増えない（重複を作らない）"
        );

        dispatch_repo_method(
            &state,
            "board_update",
            serde_json::json!({ "id": id, "content": "revised-2" }),
        )
        .await
        .expect("board_update (content_type 省略)");
        let read3 = dispatch_repo_method(&state, "read_board", serde_json::json!({}))
            .await
            .expect("read_board 3");
        assert_eq!(read3["items"][0]["content"], "revised-2");
        assert_eq!(
            read3["items"][0]["contentType"], "html",
            "content_type 省略で既存 type(html) が保たれる"
        );

        let bad_ct = dispatch_repo_method(
            &state,
            "board_update",
            serde_json::json!({ "id": id, "content": "x", "content_type": "url" }),
        )
        .await;
        assert!(
            bad_ct.is_err(),
            "url content_type の update は error: {bad_ct:?}"
        );

        let err = dispatch_repo_method(
            &state,
            "board_update",
            serde_json::json!({ "id": "no-such", "content": "x" }),
        )
        .await;
        assert!(err.is_err(), "未知 id の update は error: {err:?}");
    }

    #[tokio::test]
    async fn board_cursor_follow_and_freshness() {
        use crate::db::VpDb;
        use crate::repo::state::build_test_app_state_with;
        use crate::repo::unison_server::dispatch_repo_method;
        use std::sync::Arc;

        let db = Arc::new(VpDb::connect_mem().await.unwrap());
        // UNIQUE index を定義しないと show ごとに新 row になり、item が蓄積されない。
        db.define_schema().await.unwrap();
        let state = build_test_app_state_with("/repos/vp", Some(db)).await;

        let show = |body: &str| {
            serde_json::json!({
                "type": "show", "pane_id": "main",
                "content": { "markdown": body }, "append": false, "title": body
            })
        };

        dispatch_repo_method(&state, "show", show("A"))
            .await
            .expect("show A");
        let r1 = dispatch_repo_method(&state, "read_board", serde_json::json!({}))
            .await
            .expect("read 1");
        let id_a = r1["items"][0]["id"].as_str().unwrap().to_string();
        assert_eq!(r1["cursor"], id_a, "貼った直後は cursor が新 item");
        assert_eq!(
            r1["items"][0]["updatedAt"], r1["items"][0]["createdAt"],
            "新規 item は updatedAt = createdAt"
        );

        dispatch_repo_method(&state, "show", show("B"))
            .await
            .expect("show B");
        let r2 = dispatch_repo_method(&state, "read_board", serde_json::json!({}))
            .await
            .expect("read 2");
        let id_b = r2["items"][0]["id"].as_str().unwrap().to_string();
        assert_eq!(r2["cursor"], id_b, "head を見ていたら新着に follow");

        dispatch_repo_method(
            &state,
            "board_set_cursor",
            serde_json::json!({ "item_id": id_a }),
        )
        .await
        .expect("set_cursor A");
        let r_click = dispatch_repo_method(&state, "read_board", serde_json::json!({}))
            .await
            .expect("read after click");
        assert_eq!(r_click["cursor"], id_a, "cursor が A に移った");

        dispatch_repo_method(&state, "show", show("C"))
            .await
            .expect("show C");
        let r3 = dispatch_repo_method(&state, "read_board", serde_json::json!({}))
            .await
            .expect("read 3");
        assert_eq!(r3["cursor"], id_a, "古い item を見ていたら新着に流されない");
        assert_eq!(r3["items"].as_array().unwrap().len(), 3, "item は 3 件");

        let created_a = r3["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|it| it["id"] == serde_json::json!(id_a))
            .unwrap()["createdAt"]
            .as_str()
            .unwrap()
            .to_string();
        dispatch_repo_method(
            &state,
            "board_update",
            serde_json::json!({ "id": id_a, "content": "A-updated" }),
        )
        .await
        .expect("update A");
        let r4 = dispatch_repo_method(&state, "read_board", serde_json::json!({}))
            .await
            .expect("read 4");
        let item_a = r4["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|it| it["id"] == serde_json::json!(id_a))
            .unwrap();
        assert_eq!(
            item_a["createdAt"],
            serde_json::json!(created_a),
            "createdAt は保たれる"
        );
        assert_ne!(
            item_a["updatedAt"], item_a["createdAt"],
            "update で updatedAt が進む"
        );

        let err = dispatch_repo_method(
            &state,
            "board_set_cursor",
            serde_json::json!({ "item_id": "no-such" }),
        )
        .await;
        assert!(err.is_err(), "未知 id の set_cursor は error: {err:?}");
    }
}
