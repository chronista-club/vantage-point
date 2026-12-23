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

/// board item の (content_type, 本文, 元ファイル path)。url は browser として保存する。
fn content_to_parts(content: &Content) -> Option<(&'static str, String, Option<String>)> {
    match content {
        Content::Markdown(s) => Some(("markdown", s.clone(), None)),
        Content::Html(s) => Some(("html", s.clone(), None)),
        Content::Log(s) => Some(("text", s.clone(), None)),
        Content::Drawio { xml, source_path } => Some(("drawio", xml.clone(), source_path.clone())),
        Content::Image { source_path, thumb } => {
            Some(("image", thumb.clone(), source_path.clone()))
        }
        Content::Url(url) => Some(("browser", url.clone(), None)),
    }
}

fn normalize_board_content_type(ct: &str) -> Option<&'static str> {
    match ct.trim().to_ascii_lowercase().as_str() {
        "markdown" => Some("markdown"),
        "html" => Some("html"),
        "log" | "text" => Some("text"),
        "drawio" => Some("drawio"),
        "image" => Some("image"),
        "url" => Some("url"),
        "browser" => Some("browser"),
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

/// DB の stack をそのまま読む（thumb の予算をかけない。Creo へ送る時は画像の本体を落とさない）。
fn stack_items(rec: Option<&serde_json::Value>) -> Vec<BoardItem> {
    rec.and_then(|r| r.get("stack"))
        .and_then(|s| s.get("items"))
        .and_then(|v| serde_json::from_value::<Vec<BoardItem>>(v.clone()).ok())
        .unwrap_or_default()
}

fn extract_stack(rec: Option<&serde_json::Value>) -> (Vec<BoardItem>, Option<String>) {
    let Some(rec) = rec else {
        return (Vec::new(), None);
    };
    let stack = rec.get("stack");
    let mut items = stack_items(Some(rec));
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
    let loc = BoardLoc {
        board_scope: board_scope.clone(),
        lane_name: lane_name.clone(),
        bc_lane: bc_lane.clone(),
    };
    // 読んでから書くまでを item の DB ロックで Creorize の確定と排他にする（DB の数 ms だけ、通信は持たない）。
    let db_lock = item_db_lock(&creo_key(ctx, &loc, &item_id));
    let db_guard = db_lock.lock().await;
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
                    "board_update: content_type '{}' は board 非対応（markdown / html / log / drawio / image / url / browser のみ）",
                    ct
                )
            })?
            .to_string(),
    };
    if content_type == "image" {
        crate::commands::pane::check_image_thumb(&content)?;
    }
    let creorized = existing.memory_id.is_some();
    if creorized
        && crate::creo::board_sync::changes_creo_type(&existing.content_type, &content_type)
    {
        return Err(format!(
            "board_update: {}",
            crate::creo::board_sync::TYPE_CHANGE_REFUSED
        ));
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
    drop(db_guard);
    broadcast_board(ctx, &board_scope, &lane_name, bc_lane).await?;
    if !creorized {
        return Ok(serde_json::json!({"status": "ok"}));
    }
    // Creorize 済みなら Creo へも背景で反映する。Board の更新は Creo の成否を待たない（失敗は item の
    // memorySyncError に残し、UI の「Creo へ同期」でやり直せる）。
    spawn_creo_auto_sync(ctx, loc, item_id);
    Ok(serde_json::json!({"status": "ok", "creo_sync": "scheduled"}))
}

// ---------------------------------------------------------------------------
// Creorize — Board item を Creo memory に永続化し、memoryId で参照・同期する
// ---------------------------------------------------------------------------

/// Board の置き場（data）。
#[derive(Clone)]
pub(crate) struct BoardLoc {
    board_scope: String,
    lane_name: String,
    bc_lane: Option<String>,
}

impl BoardLoc {
    fn of(payload: &serde_json::Value) -> Self {
        let (board_scope, lane_name, bc_lane) = board_key(
            payload.get("scope").and_then(|v| v.as_str()),
            payload.get("lane").and_then(|v| v.as_str()),
        );
        Self {
            board_scope,
            lane_name,
            bc_lane,
        }
    }
}

/// Creo とのやり取りを item ごとに直列にする（gate）。毎回 DB の最新の item を読んでから送るので、続けて
/// 更新されても先の PUT が後の PUT を追い越して古い本文が残ることはなく、同じ item を二重に Creorize もしない。
/// 別の item・別の repo の通信は待たない（遅い Creo の背後で無関係な操作が app の 30 秒上限に掛からない）。
static CREO_GATES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
> = std::sync::LazyLock::new(Default::default);

/// 自動同期を予約済みで、まだ item を読みに行っていない item。予約済みなら新しい task を起こさない
/// （task は走る時に最新の本文を読むので、間の更新はまとめて 1 回で届く）。
static CREO_SYNC_SCHEDULED: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<String>>,
> = std::sync::LazyLock::new(Default::default);

fn creo_key(ctx: BoardContext<'_>, loc: &BoardLoc, item_id: &str) -> String {
    format!(
        "{}\u{1f}{}\u{1f}{}\u{1f}{item_id}",
        ctx.repo_dir, loc.board_scope, loc.lane_name
    )
}

fn creo_gate(key: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    let mut gates = CREO_GATES.lock().unwrap_or_else(|e| e.into_inner());
    gates.entry(key.to_string()).or_default().clone()
}

/// item の DB の読み書きだけを直列にする短いロック（通信は一切持たない。保持は DB の load + write の間だけ）。
/// `board_update` と Creorize の確定（作成後に最新 item と送った版を比べて状態を書く）を排他にして、
/// どちらの順序でも後の側が前の側の結果を必ず見るようにする。
/// ロック順序は `creo_gate`（外側・通信を含む）→ この DB ロック（内側）の一方向に固定する。
static BOARD_ITEM_DB_LOCKS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
> = std::sync::LazyLock::new(Default::default);

fn item_db_lock(key: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    let mut locks = BOARD_ITEM_DB_LOCKS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    locks.entry(key.to_string()).or_default().clone()
}

/// 自動同期の予約（calculation 寄りの action）。既に予約済みなら false（task を起こさない）。
fn try_schedule_creo_sync(key: &str) -> bool {
    CREO_SYNC_SCHEDULED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key.to_string())
}

fn take_creo_sync_schedule(key: &str) {
    CREO_SYNC_SCHEDULED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(key);
}

fn required_item_id(payload: &serde_json::Value, ctx_name: &str) -> Result<String, String> {
    payload
        .get("item_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("{ctx_name}: item_id 必須"))
}

async fn load_item(
    ctx: BoardContext<'_>,
    loc: &BoardLoc,
    item_id: &str,
) -> Result<BoardItem, String> {
    let vpdb = ctx.vpdb.ok_or("board: vpdb 未初期化")?;
    let rec = vpdb
        .load_board(
            ctx.repo_dir,
            &loc.board_scope,
            &loc.lane_name,
            BOARD_PANE_ID,
        )
        .await
        .map_err(|e| format!("board load: {}", e))?;
    stack_items(rec.as_ref())
        .into_iter()
        .find(|it| it.id == item_id)
        .ok_or_else(|| format!("id '{item_id}' が board に無い"))
}

/// drawio item の元ファイルの最新 XML（読めた時だけ。Board に貼った後の編集・保存を Creo に載せる）。
/// symlink の先・種類・大きさを確かめてから読む。読めない時は Board の本文で代える（理由は log に残す）。
async fn drawio_source(item: &BoardItem) -> Option<String> {
    if !item.content_type.eq_ignore_ascii_case("drawio") {
        return None;
    }
    let path = item.source_path.as_deref()?;
    crate::commands::pane::check_drawio_source_path(path).ok()?;
    let read = crate::creo::board_sync::read_checked_file(
        path,
        crate::creo::board_sync::MAX_DRAWIO_SOURCE_BYTES,
        crate::commands::pane::is_drawio_path,
    )
    .await
    .and_then(|(_, bytes)| {
        String::from_utf8(bytes).map_err(|_| format!("UTF-8 ではありません: {path}"))
    });
    match read {
        Ok(xml) => Some(xml),
        Err(e) => {
            tracing::warn!(item = %item.id, "Creorize: draw.io の元ファイルを使いません: {e}");
            None
        }
    }
}

async fn record_creo_state(
    ctx: BoardContext<'_>,
    loc: &BoardLoc,
    item_id: &str,
    memory_id: &str,
    sync_error: Option<&str>,
) -> Result<(), String> {
    write_creo_state(ctx, loc, item_id, memory_id, sync_error).await?;
    broadcast_board(ctx, &loc.board_scope, &loc.lane_name, loc.bc_lane.clone()).await
}

/// Creo の参照と同期状態を DB に書くだけ（broadcast しない。DB ロックの中で使う）。
async fn write_creo_state(
    ctx: BoardContext<'_>,
    loc: &BoardLoc,
    item_id: &str,
    memory_id: &str,
    sync_error: Option<&str>,
) -> Result<(), String> {
    let vpdb = ctx.vpdb.ok_or("board: vpdb 未初期化")?;
    vpdb.set_board_item_creo(
        ctx.repo_dir,
        &loc.board_scope,
        &loc.lane_name,
        BOARD_PANE_ID,
        item_id,
        memory_id,
        sync_error,
    )
    .await
    .map_err(|e| format!("board creo: {}", e))
}

/// 本物の Creo への接続（action）。テストでは mako の credential で本物の Creo を叩かないよう、必ず失敗させる
/// （失敗時の経路 — 未同期の記録 — がそのまま検証できる）。
async fn connect_live() -> Result<crate::creo::board_sync::LiveCreo, String> {
    #[cfg(test)]
    {
        Err("test では本物の Creo に繋がない".to_string())
    }
    #[cfg(not(test))]
    {
        crate::creo::board_sync::LiveCreo::connect()
            .await
            .map_err(|e| format!("{e:#}"))
    }
}

/// `board_creorize`: item を Creo に新しい memory として保存し、返った `mem_…` を item の memoryId にする。
pub(crate) async fn handle_board_creorize(
    ctx: BoardContext<'_>,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let backend = connect_live().await?;
    let atlas = crate::creo::board_sync::resolve_primary_atlas(ctx.repo_dir);
    creorize_item(ctx, payload, &backend, atlas).await
}

pub(crate) async fn creorize_item(
    ctx: BoardContext<'_>,
    payload: serde_json::Value,
    backend: &dyn crate::creo::board_sync::CreoBoardBackend,
    atlas: Option<String>,
) -> Result<serde_json::Value, String> {
    use crate::creo::board_sync as sync;
    let item_id = required_item_id(&payload, "board_creorize")?;
    let loc = BoardLoc::of(&payload);
    let gate = creo_gate(&creo_key(ctx, &loc, &item_id));
    let _gate = gate.lock().await;
    let item = load_item(ctx, &loc, &item_id).await?;
    let web_base = backend.web_base();
    if let Some(id) = item.memory_id.as_deref() {
        // 連打・二重送信は新しい memory を作らず、今の参照を返す。
        return Ok(serde_json::json!({
            "status": "ok",
            "memory_id": id,
            "url": sync::memory_web_url(&web_base, id),
            "already": true,
        }));
    }
    let source = drawio_source(&item).await;
    let creo_payload = sync::creo_payload(&item, source.as_deref())?;
    // 作成の通信は DB ロックを持たずに行う（Board の更新を待たせない）。
    let memory_id = sync::creorize(backend, &item, &creo_payload, atlas.as_deref())
        .await
        .map_err(|e| format!("{e:#}"))?;
    // 確定: DB ロックの中で最新の item を読み、実際に送った版と比べて状態を 1 回だけ書く。
    // 通信中に来た board_update は、ここより前に書き終えている（その時点では memoryId が無いので同期の
    // 予約も種類の検査もしていない）か、ここより後に memoryId を見て通常の同期経路に入るかのどちらか。
    let needs_resync = {
        let lock = item_db_lock(&creo_key(ctx, &loc, &item_id));
        let _db = lock.lock().await;
        let latest = load_item(ctx, &loc, &item_id).await?;
        let (sync_error, needs_resync) =
            if sync::changes_creo_type(&item.content_type, &latest.content_type) {
                (Some(sync::TYPE_CHANGED_DURING_CREORIZE), false)
            } else {
                (None, latest.content != item.content)
            };
        write_creo_state(ctx, &loc, &item_id, &memory_id, sync_error).await?;
        needs_resync
    };
    broadcast_board(ctx, &loc.board_scope, &loc.lane_name, loc.bc_lane.clone()).await?;
    if needs_resync {
        spawn_creo_auto_sync(ctx, loc.clone(), item_id.clone());
    }
    Ok(serde_json::json!({
        "status": "ok",
        "memory_id": memory_id,
        "url": sync::memory_web_url(&web_base, &memory_id),
        "atlas": atlas,
    }))
}

/// `board_creo_push`: Board の今の本文で Creo の memory を上書きする（未同期の再送もこれ）。
pub(crate) async fn handle_board_creo_push(
    ctx: BoardContext<'_>,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let item_id = required_item_id(&payload, "board_creo_push")?;
    let loc = BoardLoc::of(&payload);
    let backend = connect_live().await;
    push_item(
        ctx,
        &loc,
        &item_id,
        backend
            .as_ref()
            .map(|b| b as &dyn crate::creo::board_sync::CreoBoardBackend)
            .map_err(String::clone),
    )
    .await?;
    Ok(serde_json::json!({"status": "ok"}))
}

/// Board → Creo の上書き（action）。成否を item の memorySyncError に残す。失敗しても Board の本文は変えない。
pub(crate) async fn push_item(
    ctx: BoardContext<'_>,
    loc: &BoardLoc,
    item_id: &str,
    backend: Result<&dyn crate::creo::board_sync::CreoBoardBackend, String>,
) -> Result<(), String> {
    let gate = creo_gate(&creo_key(ctx, loc, item_id));
    let _gate = gate.lock().await;
    push_item_locked(ctx, loc, item_id, backend).await
}

/// gate を握った後の本体（自動同期は gate を握ってから予約を外すので、ここを直接呼ぶ）。
async fn push_item_locked(
    ctx: BoardContext<'_>,
    loc: &BoardLoc,
    item_id: &str,
    backend: Result<&dyn crate::creo::board_sync::CreoBoardBackend, String>,
) -> Result<(), String> {
    use crate::creo::board_sync as sync;
    let item = load_item(ctx, loc, item_id).await?;
    let memory_id = item
        .memory_id
        .clone()
        .ok_or("この item はまだ Creorize されていません")?;
    if item.memory_sync_error.as_deref() == Some(sync::TYPE_CHANGED_DURING_CREORIZE) {
        return Err(sync::TYPE_CHANGED_DURING_CREORIZE.to_string());
    }
    let result = match backend {
        Err(e) => Err(e),
        Ok(backend) => {
            let source = drawio_source(&item).await;
            match sync::creo_payload(&item, source.as_deref()) {
                Err(e) => Err(e),
                Ok(p) => sync::push(backend, &memory_id, &p)
                    .await
                    .map_err(|e| format!("{e:#}")),
            }
        }
    };
    let error = result.as_ref().err().map(String::as_str);
    // 状態が変わらない時は書かない（更新のたびに Board 全体を broadcast しない）。
    if item.memory_sync_error.as_deref() != error {
        record_creo_state(ctx, loc, item_id, &memory_id, error).await?;
    }
    result
}

/// Creorize 済み item の更新を、背景で Creo へ反映する（board_update の応答は待たせない）。
fn spawn_creo_auto_sync(ctx: BoardContext<'_>, loc: BoardLoc, item_id: String) {
    let Some(vpdb) = ctx.vpdb.cloned() else {
        return;
    };
    let key = creo_key(ctx, &loc, &item_id);
    if !try_schedule_creo_sync(&key) {
        return;
    }
    let repo_dir = ctx.repo_dir.to_string();
    let hub = ctx.hub.clone();
    tokio::spawn(async move {
        let ctx = BoardContext {
            repo_dir: &repo_dir,
            vpdb: Some(&vpdb),
            hub: &hub,
        };
        let gate = creo_gate(&key);
        let _gate = gate.lock().await;
        // ここから先の更新は新しい予約になる（この task が読む本文より後の更新を取りこぼさない）。
        take_creo_sync_schedule(&key);
        let backend = connect_live().await;
        let result = push_item_locked(
            ctx,
            &loc,
            &item_id,
            backend
                .as_ref()
                .map(|b| b as &dyn crate::creo::board_sync::CreoBoardBackend)
                .map_err(String::clone),
        )
        .await;
        if let Err(e) = result {
            tracing::warn!(item = %item_id, "Board の自動同期（Creo）に失敗: {e}");
        }
    });
}

/// `board_creo_pull`: Creo の最新本文で Board item を置き換える。
pub(crate) async fn handle_board_creo_pull(
    ctx: BoardContext<'_>,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let backend = connect_live().await?;
    pull_item(ctx, payload, &backend).await
}

pub(crate) async fn pull_item(
    ctx: BoardContext<'_>,
    payload: serde_json::Value,
    backend: &dyn crate::creo::board_sync::CreoBoardBackend,
) -> Result<serde_json::Value, String> {
    use crate::creo::board_sync as sync;
    let vpdb = ctx.vpdb.ok_or("board_creo_pull: vpdb 未初期化")?;
    let item_id = required_item_id(&payload, "board_creo_pull")?;
    let loc = BoardLoc::of(&payload);
    let gate = creo_gate(&creo_key(ctx, &loc, &item_id));
    let _gate = gate.lock().await;
    let item = load_item(ctx, &loc, &item_id).await?;
    let memory_id = item
        .memory_id
        .clone()
        .ok_or("この item はまだ Creorize されていません")?;
    // 画像・元ファイルのある draw.io は、HTTP の前に断る。
    if let Some(reason) = sync::pull_refusal(&item) {
        return Err(reason.to_string());
    }
    let fetched = backend
        .fetch_memory(&memory_id)
        .await
        .map_err(|e| format!("{e:#}"))?;
    let (content, content_type) = sync::pulled_board_content(&item.content_type, &fetched)?;
    vpdb.update_board_item(
        ctx.repo_dir,
        &loc.board_scope,
        &loc.lane_name,
        BOARD_PANE_ID,
        &item_id,
        &content,
        content_type,
    )
    .await
    .map_err(|e| format!("board update: {}", e))?;
    // Creo と同じ本文になったので未同期の印も消す（broadcast もここで 1 回）。
    record_creo_state(ctx, &loc, &item_id, &memory_id, None).await?;
    Ok(serde_json::json!({"status": "ok", "content_type": content_type}))
}

/// `board_creo_url`: memory を Creo Web で開く URL。Creo の起点（`VP_CREO_URL`）は daemon が正本なので
/// app はここで引く。
pub(crate) fn handle_board_creo_url(
    payload: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let memory_id = payload
        .get("memory_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("board_creo_url: memory_id 必須")?;
    let base = crate::creo::client::creo_base_url();
    Ok(serde_json::json!({
        "url": crate::creo::board_sync::memory_web_url(&base, memory_id),
    }))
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
    use super::*;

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

    /// memoryId / memorySyncError の無い旧 item も読め、ある item は camelCase で往復する。
    #[test]
    fn board_item_memory_fields_are_backward_compatible() {
        use super::BoardItem;
        let old: BoardItem = serde_json::from_value(serde_json::json!({
            "id": "a", "content": "x", "contentType": "markdown", "createdAt": "t"
        }))
        .expect("旧 item");
        assert_eq!(old.memory_id, None);
        assert_eq!(old.memory_sync_error, None);
        let wire = serde_json::to_value(&old).unwrap();
        assert!(wire.get("memoryId").is_none(), "無い参照は wire に載せない");

        let new: BoardItem = serde_json::from_value(serde_json::json!({
            "id": "a", "content": "x", "contentType": "markdown", "createdAt": "t",
            "memoryId": "mem_1", "memorySyncError": "offline"
        }))
        .unwrap();
        assert_eq!(new.memory_id.as_deref(), Some("mem_1"));
        let wire = serde_json::to_value(&new).unwrap();
        assert_eq!(wire["memoryId"], "mem_1");
        assert_eq!(wire["memorySyncError"], "offline");
    }

    async fn creo_board() -> (std::sync::Arc<crate::db::VpDb>, Hub, String) {
        use crate::db::VpDb;
        let db = std::sync::Arc::new(VpDb::connect_mem().await.unwrap());
        let hub = Hub::new();
        let ctx = BoardContext {
            repo_dir: "/repos/vp",
            vpdb: Some(&db),
            hub: &hub,
        };
        let res = handle_canvas_command(
            ctx,
            serde_json::json!({
                "type": "show", "pane_id": "main",
                "content": { "markdown": "# 初版" }, "append": false, "title": "メモ"
            }),
        )
        .await
        .expect("show");
        let id = res["id"].as_str().unwrap().to_string();
        (db, hub, id)
    }

    async fn read_first(ctx: BoardContext<'_>) -> serde_json::Value {
        handle_board_read(ctx, serde_json::json!({})).await.unwrap()["items"][0].clone()
    }

    /// Creorize は memory を 1 つ作って memoryId を item に残し、連打しても 2 つ目を作らない。
    #[tokio::test]
    async fn creorize_records_memory_id_once_and_broadcasts() {
        use crate::creo::board_sync::fake::FakeCreo;
        let (db, hub, id) = creo_board().await;
        let mut rx = hub.subscribe();
        let ctx = BoardContext {
            repo_dir: "/repos/vp",
            vpdb: Some(&db),
            hub: &hub,
        };
        let fake = FakeCreo::new();
        let res = creorize_item(
            ctx,
            serde_json::json!({ "item_id": id }),
            &fake,
            Some("vantage-point".into()),
        )
        .await
        .expect("creorize");
        assert_eq!(res["memory_id"], "mem_fake");
        assert_eq!(res["url"], "https://creo.test/memories/mem_fake");
        let calls = fake.calls();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert!(
            calls[0].contains(r#""atlasId":"vantage-point""#),
            "{}",
            calls[0]
        );
        assert!(
            calls[0].contains(r#""contentType":"text/markdown""#),
            "{}",
            calls[0]
        );

        let item = read_first(ctx).await;
        assert_eq!(item["memoryId"], "mem_fake");
        assert_eq!(item["content"], "# 初版", "Creorize は本文に触らない");
        match rx.try_recv().expect("BoardUpdated") {
            RepoMessage::BoardUpdated { items, .. } => {
                assert_eq!(items[0].memory_id.as_deref(), Some("mem_fake"));
            }
            other => panic!("BoardUpdated 以外: {other:?}"),
        }

        let again = creorize_item(ctx, serde_json::json!({ "item_id": id }), &fake, None)
            .await
            .unwrap();
        assert_eq!(again["already"], true);
        assert_eq!(fake.calls().len(), 1, "2 つ目の memory を作らない");
    }

    /// Creo が落ちていても Creorize の失敗は item を壊さない（memoryId は付かない）。
    #[tokio::test]
    async fn creorize_failure_leaves_the_item_untouched() {
        use crate::creo::board_sync::fake::FakeCreo;
        let (db, hub, id) = creo_board().await;
        let ctx = BoardContext {
            repo_dir: "/repos/vp",
            vpdb: Some(&db),
            hub: &hub,
        };
        let err = creorize_item(
            ctx,
            serde_json::json!({ "item_id": id }),
            &FakeCreo::failing("create"),
            None,
        )
        .await
        .unwrap_err();
        assert!(err.contains("fake: create 失敗"), "{err}");
        let item = read_first(ctx).await;
        assert!(item.get("memoryId").is_none());
        assert_eq!(item["content"], "# 初版");
    }

    /// Creorize 済み item の board_update は Board を先に更新して自動同期を予約し、Creo が使えなくても
    /// Board の更新は成功のまま、item に「未同期」の理由が残る。memoryId も board_update で落ちない。
    #[tokio::test]
    async fn update_of_creorized_item_schedules_sync_and_survives_creo_failure() {
        use crate::creo::board_sync::fake::FakeCreo;
        let (db, hub, id) = creo_board().await;
        let ctx = BoardContext {
            repo_dir: "/repos/vp",
            vpdb: Some(&db),
            hub: &hub,
        };
        // 未保存の item の更新は同期を予約しない。
        let plain = handle_board_update(ctx, serde_json::json!({ "id": id, "content": "# 二版" }))
            .await
            .unwrap();
        assert!(plain.get("creo_sync").is_none(), "{plain}");

        creorize_item(
            ctx,
            serde_json::json!({ "item_id": id }),
            &FakeCreo::new(),
            None,
        )
        .await
        .unwrap();
        // test の connect_live は必ず失敗する = オフライン・未ログインと同じ経路。
        let res = handle_board_update(ctx, serde_json::json!({ "id": id, "content": "# 三版" }))
            .await
            .expect("Creo が使えなくても board_update は成功する");
        assert_eq!(res["creo_sync"], "scheduled");

        let mut item = read_first(ctx).await;
        for _ in 0..100 {
            if item.get("memorySyncError").is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            item = read_first(ctx).await;
        }
        assert_eq!(item["content"], "# 三版", "Board の本文は更新されたまま");
        assert_eq!(
            item["memoryId"], "mem_fake",
            "board_update は参照を落とさない"
        );
        assert!(
            item["memorySyncError"]
                .as_str()
                .is_some_and(|e| e.contains("本物の Creo に繋がない")),
            "{item}"
        );
    }

    /// Creorize 済み item は Creo の型が変わる種類変更を断る（Creo の型は作成時に決まる）。
    #[tokio::test]
    async fn creorized_item_refuses_a_creo_type_change() {
        use crate::creo::board_sync::fake::FakeCreo;
        let (db, hub, id) = creo_board().await;
        let ctx = BoardContext {
            repo_dir: "/repos/vp",
            vpdb: Some(&db),
            hub: &hub,
        };
        creorize_item(
            ctx,
            serde_json::json!({ "item_id": id }),
            &FakeCreo::new(),
            None,
        )
        .await
        .unwrap();
        let err = handle_board_update(
            ctx,
            serde_json::json!({ "id": id, "content": "<p>x</p>", "content_type": "html" }),
        )
        .await
        .unwrap_err();
        assert!(err.contains("種類は変えられません"), "{err}");
        let item = read_first(ctx).await;
        assert_eq!(item["contentType"], "markdown");
        assert_eq!(item["content"], "# 初版");
    }

    /// 元ファイルのある draw.io は、Creo から再読込しない（元ファイルが正本。HTTP の前に断る）。
    #[tokio::test]
    async fn pull_refuses_drawio_with_a_source_file_before_http() {
        use crate::creo::board_sync::fake::FakeCreo;
        let db = std::sync::Arc::new(crate::db::VpDb::connect_mem().await.unwrap());
        let hub = Hub::new();
        let ctx = BoardContext {
            repo_dir: "/repos/vp",
            vpdb: Some(&db),
            hub: &hub,
        };
        let res = handle_canvas_command(
            ctx,
            serde_json::json!({
                "type": "show", "pane_id": "main",
                "content": { "drawio": { "xml": "<mxfile/>", "source_path": "/repos/vp/docs/a.drawio" } },
                "append": false, "title": "a.drawio"
            }),
        )
        .await
        .unwrap();
        let id = res["id"].as_str().unwrap().to_string();
        let fake = FakeCreo::new();
        creorize_item(ctx, serde_json::json!({ "item_id": id }), &fake, None)
            .await
            .unwrap();
        let err = pull_item(ctx, serde_json::json!({ "item_id": id }), &fake)
            .await
            .unwrap_err();
        assert!(err.contains("元ファイル"), "{err}");
        assert!(
            !fake.calls().iter().any(|c| c.starts_with("fetch")),
            "{:?}",
            fake.calls()
        );
    }

    /// Creorize の POST 中に割り込んだ更新を取りこぼさない（本文の差は同期を予約、種類の変更は同期済みと書かない）。
    struct RacingCreo {
        db: std::sync::Arc<crate::db::VpDb>,
        hub: Hub,
        update: serde_json::Value,
    }

    #[async_trait::async_trait]
    impl crate::creo::board_sync::CreoBoardBackend for RacingCreo {
        async fn create_memory(
            &self,
            _body: serde_json::Value,
        ) -> anyhow::Result<crate::creo::board_sync::CreatedMemory> {
            let ctx = BoardContext {
                repo_dir: "/repos/vp",
                vpdb: Some(&self.db),
                hub: &self.hub,
            };
            handle_board_update(ctx, self.update.clone())
                .await
                .map_err(anyhow::Error::msg)?;
            Ok(crate::creo::board_sync::CreatedMemory {
                id: "mem_race".into(),
                atlas_id: None,
            })
        }
        async fn attach_image(
            &self,
            _: &str,
            _: &str,
            _: crate::creo::board_sync::ImageUpload,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn delete_memory(&self, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn update_content(&self, _: &str, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn fetch_memory(
            &self,
            _: &str,
        ) -> anyhow::Result<crate::creo::board_sync::FetchedMemory> {
            anyhow::bail!("unused")
        }
        fn web_base(&self) -> String {
            "https://creo.test".into()
        }
    }

    async fn wait_for_sync_error(ctx: BoardContext<'_>) -> serde_json::Value {
        let mut item = read_first(ctx).await;
        for _ in 0..100 {
            if item.get("memorySyncError").is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            item = read_first(ctx).await;
        }
        item
    }

    #[tokio::test]
    async fn update_during_creorize_is_synced_afterwards() {
        let (db, hub, id) = creo_board().await;
        let ctx = BoardContext {
            repo_dir: "/repos/vp",
            vpdb: Some(&db),
            hub: &hub,
        };
        let racing = RacingCreo {
            db: db.clone(),
            hub: hub.clone(),
            update: serde_json::json!({ "id": id, "content": "# 割り込み" }),
        };
        creorize_item(ctx, serde_json::json!({ "item_id": id }), &racing, None)
            .await
            .unwrap();
        // 予約された自動同期が走った印 = test の connect_live の失敗が未同期として残る。
        let item = wait_for_sync_error(ctx).await;
        assert_eq!(item["content"], "# 割り込み");
        assert_eq!(item["memoryId"], "mem_race");
        assert!(
            item["memorySyncError"]
                .as_str()
                .is_some_and(|e| e.contains("本物の Creo に繋がない")),
            "割り込んだ本文の同期が予約されていない: {item}"
        );
    }

    #[tokio::test]
    async fn type_change_during_creorize_is_not_recorded_as_synced() {
        use crate::creo::board_sync::{
            CreoBoardBackend, TYPE_CHANGED_DURING_CREORIZE, fake::FakeCreo,
        };
        let (db, hub, id) = creo_board().await;
        let ctx = BoardContext {
            repo_dir: "/repos/vp",
            vpdb: Some(&db),
            hub: &hub,
        };
        let racing = RacingCreo {
            db: db.clone(),
            hub: hub.clone(),
            update: serde_json::json!({ "id": id, "content": "<p>x</p>", "content_type": "html" }),
        };
        creorize_item(ctx, serde_json::json!({ "item_id": id }), &racing, None)
            .await
            .unwrap();
        let item = read_first(ctx).await;
        assert_eq!(item["memorySyncError"], TYPE_CHANGED_DURING_CREORIZE);
        // 以後の同期も断る（html の本文を markdown の memory に入れない）。
        let fake = FakeCreo::new();
        let loc = BoardLoc::of(&serde_json::json!({}));
        assert!(
            push_item(ctx, &loc, &id, Ok(&fake as &dyn CreoBoardBackend))
                .await
                .is_err()
        );
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    }

    /// 4 巡目の誤爆の再現: 種類を変えた後に Creorize した item は、送った種類と最新が同じなので
    /// 「保存中に種類が変わった」と記録しない（比べるのは実際に送った版）。
    #[tokio::test]
    async fn creorize_after_a_type_change_is_not_flagged() {
        use crate::creo::board_sync::fake::FakeCreo;
        let (db, hub, id) = creo_board().await;
        let ctx = BoardContext {
            repo_dir: "/repos/vp",
            vpdb: Some(&db),
            hub: &hub,
        };
        handle_board_update(
            ctx,
            serde_json::json!({ "id": id, "content": "<p>x</p>", "content_type": "html" }),
        )
        .await
        .unwrap();
        let fake = FakeCreo::new();
        creorize_item(ctx, serde_json::json!({ "item_id": id }), &fake, None)
            .await
            .unwrap();
        assert!(fake.calls()[0].contains(r#""contentType":"text/html""#));
        let item = read_first(ctx).await;
        assert_eq!(item["memoryId"], "mem_fake");
        assert!(item.get("memorySyncError").is_none(), "{item}");
    }

    /// board_update の読み書きは item の DB ロックと排他（Creorize の確定と交互に挟まらない）。
    #[tokio::test]
    async fn board_update_waits_for_the_item_db_lock() {
        let (db, hub, id) = creo_board().await;
        let ctx = BoardContext {
            repo_dir: "/repos/vp",
            vpdb: Some(&db),
            hub: &hub,
        };
        let loc = BoardLoc::of(&serde_json::json!({}));
        let lock = item_db_lock(&creo_key(ctx, &loc, &id));
        let guard = lock.lock().await;
        let (db2, hub2, id2) = (db.clone(), hub.clone(), id.clone());
        let task = tokio::spawn(async move {
            let ctx = BoardContext {
                repo_dir: "/repos/vp",
                vpdb: Some(&db2),
                hub: &hub2,
            };
            handle_board_update(ctx, serde_json::json!({ "id": id2, "content": "# 待った" })).await
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            read_first(ctx).await["content"],
            "# 初版",
            "ロック中は書かない"
        );
        drop(guard);
        task.await.unwrap().unwrap();
        assert_eq!(read_first(ctx).await["content"], "# 待った");
    }

    /// `a.drawio` という名前の symlink でも、辿った先が draw.io でなければ同期に使わない。
    #[cfg(unix)]
    #[tokio::test]
    async fn drawio_source_ignores_symlinks_to_other_files() {
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("secret.txt");
        std::fs::write(&secret, "SECRET").unwrap();
        let link = dir.path().join("a.drawio");
        std::os::unix::fs::symlink(&secret, &link).unwrap();
        let mut item = crate::creo::board_sync::tests::item("drawio", "<mxfile/>");
        item.source_path = Some(link.to_string_lossy().into_owned());
        assert_eq!(drawio_source(&item).await, None);

        let real = dir.path().join("b.drawio");
        std::fs::write(&real, "<mxfile>b</mxfile>").unwrap();
        item.source_path = Some(real.to_string_lossy().into_owned());
        assert_eq!(
            drawio_source(&item).await.as_deref(),
            Some("<mxfile>b</mxfile>")
        );
    }

    /// 自動同期は予約済みの item に 2 本目の task を起こさない（走る時に最新を読むので 1 回で足りる）。
    #[test]
    fn auto_sync_schedule_coalesces_per_item() {
        let key = "test-coalesce\u{1f}lane\u{1f}\u{1f}it";
        assert!(try_schedule_creo_sync(key));
        assert!(!try_schedule_creo_sync(key), "予約済みなら起こさない");
        assert!(
            try_schedule_creo_sync("test-coalesce-other"),
            "別 item は別の予約"
        );
        take_creo_sync_schedule(key);
        assert!(
            try_schedule_creo_sync(key),
            "読みに行った後の更新は新しい予約"
        );
        take_creo_sync_schedule(key);
        take_creo_sync_schedule("test-coalesce-other");
    }

    /// 同期済みのまま成功した同期は、DB にも書かず broadcast もしない（更新のたびに Board 全体を流さない）。
    #[tokio::test]
    async fn unchanged_sync_state_is_not_rebroadcast() {
        use crate::creo::board_sync::{CreoBoardBackend, fake::FakeCreo};
        let (db, hub, id) = creo_board().await;
        let ctx = BoardContext {
            repo_dir: "/repos/vp",
            vpdb: Some(&db),
            hub: &hub,
        };
        creorize_item(
            ctx,
            serde_json::json!({ "item_id": id }),
            &FakeCreo::new(),
            None,
        )
        .await
        .unwrap();
        let mut rx = hub.subscribe();
        let loc = BoardLoc::of(&serde_json::json!({}));
        let ok = FakeCreo::new();
        push_item(ctx, &loc, &id, Ok(&ok as &dyn CreoBoardBackend))
            .await
            .unwrap();
        assert_eq!(ok.calls().len(), 1, "PUT はする");
        assert!(
            rx.try_recv().is_err(),
            "状態が変わらないので broadcast しない"
        );
    }

    /// 手動の Creo へ同期: 成功で未同期の印を消し、失敗で理由を残す。どちらも本文は Board のまま。
    #[tokio::test]
    async fn push_records_success_and_failure_without_touching_board_content() {
        use crate::creo::board_sync::{CreoBoardBackend, fake::FakeCreo};
        let (db, hub, id) = creo_board().await;
        let ctx = BoardContext {
            repo_dir: "/repos/vp",
            vpdb: Some(&db),
            hub: &hub,
        };
        let loc = BoardLoc::of(&serde_json::json!({}));
        assert!(
            push_item(ctx, &loc, &id, Err("x".into())).await.is_err(),
            "未 Creorize の item は同期できない"
        );
        creorize_item(
            ctx,
            serde_json::json!({ "item_id": id }),
            &FakeCreo::new(),
            None,
        )
        .await
        .unwrap();

        let broken = FakeCreo::failing("update");
        let err = push_item(ctx, &loc, &id, Ok(&broken as &dyn CreoBoardBackend))
            .await
            .unwrap_err();
        assert!(err.contains("fake: update 失敗"), "{err}");
        let item = read_first(ctx).await;
        assert!(item["memorySyncError"].as_str().is_some(), "{item}");
        assert_eq!(item["content"], "# 初版");

        let ok = FakeCreo::new();
        push_item(ctx, &loc, &id, Ok(&ok as &dyn CreoBoardBackend))
            .await
            .unwrap();
        assert_eq!(ok.calls(), vec!["update mem_fake # 初版".to_string()]);
        let item = read_first(ctx).await;
        assert!(item.get("memorySyncError").is_none(), "{item}");
    }

    #[test]
    fn creo_url_requires_memory_id() {
        let res = handle_board_creo_url(&serde_json::json!({ "memory_id": "mem_1CiA" })).unwrap();
        assert!(
            res["url"].as_str().unwrap().ends_with("/memories/mem_1CiA"),
            "{res}"
        );
        assert!(handle_board_creo_url(&serde_json::json!({ "memory_id": " " })).is_err());
    }

    /// Creo から再読込: Creo の本文と型で item を置き換える。画像は HTTP の前に断る。
    #[tokio::test]
    async fn pull_replaces_board_content_from_creo() {
        use crate::creo::board_sync::{FetchedMemory, fake::FakeCreo};
        let (db, hub, id) = creo_board().await;
        let ctx = BoardContext {
            repo_dir: "/repos/vp",
            vpdb: Some(&db),
            hub: &hub,
        };
        let fake = FakeCreo::new();
        assert!(
            pull_item(ctx, serde_json::json!({ "item_id": id }), &fake)
                .await
                .is_err(),
            "未 Creorize の item は再読込できない"
        );
        creorize_item(ctx, serde_json::json!({ "item_id": id }), &fake, None)
            .await
            .unwrap();
        *fake.stored.lock().unwrap() = Some(FetchedMemory {
            content: "Creo で直した".into(),
            content_type: Some("text/plain".into()),
        });
        let res = pull_item(ctx, serde_json::json!({ "item_id": id }), &fake)
            .await
            .expect("pull");
        assert_eq!(res["content_type"], "text");
        let item = read_first(ctx).await;
        assert_eq!(item["content"], "Creo で直した");
        assert_eq!(item["contentType"], "text");
        assert_eq!(item["memoryId"], "mem_fake", "再読込でも参照は保つ");
    }

    /// wire 用の thumb 予算は broadcast / read_board だけに掛け、Creo へ送る item 読み込みには掛けない。
    #[test]
    fn creo_reads_are_not_cut_by_the_wire_thumb_budget() {
        let big = format!(
            "data:image/png;base64,{}",
            "A".repeat(MAX_BOARD_IMAGE_THUMBS_TOTAL_BYTES)
        );
        let rec = serde_json::json!({ "stack": { "items": [
            { "id": "new", "content": big, "contentType": "image", "createdAt": "t2" },
            { "id": "old", "content": big, "contentType": "image", "createdAt": "t1" },
        ]}});
        let (wire, _) = extract_stack(Some(&rec));
        assert!(wire[1].content.is_empty(), "wire には予算を掛ける");
        let raw = stack_items(Some(&rec));
        assert_eq!(
            raw[1].content.len(),
            big.len(),
            "Creo へ送る読み込みは落とさない"
        );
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
                memory_id: None,
                memory_sync_error: None,
            },
            BoardItem {
                id: "md".into(),
                content: "x".repeat(500),
                content_type: "markdown".into(),
                title: None,
                created_at: "t2".into(),
                updated_at: None,
                source_path: None,
                memory_id: None,
                memory_sync_error: None,
            },
            BoardItem {
                id: "old".into(),
                content: "b".repeat(300),
                content_type: "image".into(),
                title: None,
                created_at: "t1".into(),
                updated_at: None,
                source_path: Some("/tmp/old.png".into()),
                memory_id: None,
                memory_sync_error: None,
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

        dispatch_repo_method(
            &state,
            "board_update",
            serde_json::json!({ "id": id, "content": "http://localhost:3000", "content_type": "url" }),
        )
        .await
        .expect("url content_type の update が通る");
        let read_url = dispatch_repo_method(&state, "read_board", serde_json::json!({}))
            .await
            .expect("read_board url");
        assert_eq!(read_url["items"][0]["contentType"], "url");

        dispatch_repo_method(
            &state,
            "board_update",
            serde_json::json!({ "id": id, "content": "http://localhost:5173", "content_type": "browser" }),
        )
        .await
        .expect("browser content_type の update が通る");
        let read_browser = dispatch_repo_method(&state, "read_board", serde_json::json!({}))
            .await
            .expect("read_board browser");
        assert_eq!(read_browser["items"][0]["contentType"], "browser");

        let bad_ct = dispatch_repo_method(
            &state,
            "board_update",
            serde_json::json!({ "id": id, "content": "x", "content_type": "bogus" }),
        )
        .await;
        assert!(
            bad_ct.is_err(),
            "未対応 content_type の update は error: {bad_ct:?}"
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
    async fn show_url_saves_as_browser_item() {
        use crate::db::VpDb;
        use crate::repo::state::build_test_app_state_with;
        use crate::repo::unison_server::dispatch_repo_method;
        use std::sync::Arc;

        let db = Arc::new(VpDb::connect_mem().await.unwrap());
        db.define_schema().await.unwrap();
        let state = build_test_app_state_with("/repos/vp", Some(db)).await;

        let show = serde_json::json!({
            "type": "show",
            "pane_id": "main",
            "content": { "url": "http://localhost:3000/" },
            "append": false,
            "title": "Dev Server"
        });
        let res = dispatch_repo_method(&state, "show", show)
            .await
            .expect("show url");
        assert_eq!(res["status"], "ok");

        let read = dispatch_repo_method(&state, "read_board", serde_json::json!({}))
            .await
            .expect("read_board");
        let items = read["items"].as_array().expect("items array");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["contentType"], "browser");
        assert_eq!(items[0]["content"], "http://localhost:3000/");
        assert_eq!(items[0]["title"], "Dev Server");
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
