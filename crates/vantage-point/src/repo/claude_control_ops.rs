//! 稼働中の `ClaudeHost` へ turn を起こさずに問い合わせる RPC（`@` / `/` の候補、MCP の状態と操作、背景の shell、
//! 順番を待つ発話の取り消し、ファイルの巻き戻し）。
use serde_json::{Value, json};

use super::lane::LaneAddress;
use super::state::RepoState;
use crate::conversation::progress::ProgressPhase;
use crate::conversation::{ClaudeConfigHandle, RewindFilesResult};
use crate::lane::session_registry::SessionKey;

fn target(method: &str, payload: &Value) -> Result<(LaneAddress, SessionKey), String> {
    let lane = payload["lane"].as_str().unwrap_or_default();
    let addr = crate::repo::lane::parse_address(lane)
        .ok_or_else(|| format!("{method}: lane が不正: {lane:?}"))?;
    let session = super::unison_server::payload_session_key(method, payload)?
        .ok_or_else(|| format!("{method}: session 未指定"))?;
    Ok((addr, session))
}

/// 応答待ちの間 pool の lock を握らないよう、handle だけ取り出す。眠っている engine は起こさない。
async fn live_host(
    state: &RepoState,
    method: &str,
    payload: &Value,
) -> Result<ClaudeConfigHandle, String> {
    let (addr, session) = target(method, payload)?;
    state
        .lane_pool
        .read()
        .await
        .claude_live_config_handle(&addr, session)
        .ok_or_else(|| "Claude が起動していません（メッセージを送ると再開します）".to_string())
}

fn required<'a>(method: &str, payload: &'a Value, key: &str) -> Result<&'a str, String> {
    payload[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("{method}: {key} 未指定"))
}

pub(crate) async fn handle_file_suggestions(
    state: &RepoState,
    payload: Value,
) -> Result<Value, String> {
    let method = "conversation_file_suggestions";
    let query = payload["query"]
        .as_str()
        .ok_or_else(|| format!("{method}: query 未指定"))?;
    let host = live_host(state, method, &payload).await?;
    Ok(json!({ "paths": host.file_suggestions(query).await? }))
}

/// 直近に観測した一覧を返す。眠っている session でも、同じ repo の Claude が一度起きていれば候補が出る。
pub(crate) async fn handle_commands(state: &RepoState, payload: Value) -> Result<Value, String> {
    let (addr, session) = target("conversation_commands", &payload)?;
    let pool = state.lane_pool.read().await;
    let catalog = pool
        .claude_live_config_handle(&addr, session)
        .and_then(|host| host.catalog())
        .or_else(|| pool.claude_catalog(&addr));
    let commands = catalog.map(|c| c.commands).unwrap_or_default();
    Ok(json!({ "commands": &commands[..] }))
}

pub(crate) async fn handle_mcp_status(state: &RepoState, payload: Value) -> Result<Value, String> {
    let host = live_host(state, "conversation_mcp_status", &payload).await?;
    Ok(json!({ "servers": host.mcp_status().await? }))
}

pub(crate) async fn handle_mcp_reconnect(
    state: &RepoState,
    payload: Value,
) -> Result<Value, String> {
    let method = "conversation_mcp_reconnect";
    let server = required(method, &payload, "server")?;
    let host = live_host(state, method, &payload).await?;
    host.mcp_reconnect(server).await?;
    Ok(json!({ "status": "ok" }))
}

pub(crate) async fn handle_mcp_toggle(state: &RepoState, payload: Value) -> Result<Value, String> {
    let method = "conversation_mcp_toggle";
    let server = required(method, &payload, "server")?;
    let enabled = payload["enabled"]
        .as_bool()
        .ok_or_else(|| format!("{method}: enabled 未指定"))?;
    let host = live_host(state, method, &payload).await?;
    host.mcp_toggle(server, enabled).await?;
    Ok(json!({ "status": "ok" }))
}

pub(crate) async fn handle_task_output(state: &RepoState, payload: Value) -> Result<Value, String> {
    let method = "conversation_task_output";
    let task_id = required(method, &payload, "task_id")?;
    let host = live_host(state, method, &payload).await?;
    Ok(json!(host.task_output(task_id).await?))
}

pub(crate) async fn handle_task_stop(state: &RepoState, payload: Value) -> Result<Value, String> {
    let method = "conversation_task_stop";
    let task_id = required(method, &payload, "task_id")?;
    let host = live_host(state, method, &payload).await?;
    host.stop_task(task_id).await?;
    Ok(json!({ "status": "ok" }))
}

/// `cancelled: false` は失敗ではなく、もう Claude に渡っていたことを表す。
pub(crate) async fn handle_cancel_queued(
    state: &RepoState,
    payload: Value,
) -> Result<Value, String> {
    let method = "conversation_cancel_queued";
    let message_id = required(method, &payload, "message_id")?;
    let host = live_host(state, method, &payload).await?;
    Ok(json!({ "cancelled": host.cancel_queued(message_id).await? }))
}

/// `can_rewind: false` は失敗ではなく、戻せない理由を表す。`dry_run` の省略は、下見にも実行にも倒さず断る。
pub(crate) async fn handle_rewind_files(
    state: &RepoState,
    payload: Value,
) -> Result<Value, String> {
    let method = "conversation_rewind_files";
    let message_id = required(method, &payload, "user_message_id")?;
    let dry_run = payload["dry_run"]
        .as_bool()
        .ok_or_else(|| format!("{method}: dry_run 未指定"))?;
    let host = live_host(state, method, &payload).await?;
    let (addr, session) = target(method, &payload)?;
    // 確認を出した後に、wire や別の client が turn を始めていることがある。
    let phase = state
        .topic_router
        .conversation_progress
        .view(&addr.canonical(), session)
        .map(|view| view.phase);
    if !dry_run
        && matches!(
            phase,
            Some(ProgressPhase::Working | ProgressPhase::Requesting)
        )
    {
        return Ok(json!(RewindFilesResult::refused(
            "Claude が作業中です。終わってからもう一度試してください"
        )));
    }
    Ok(json!(host.rewind_files(message_id, dry_run).await?))
}
