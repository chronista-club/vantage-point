use super::hub::Hub;
use crate::protocol::RepoMessage;
use std::collections::HashMap;

/// 掃除を [`PendingGuard`] の同期 `Drop` で行うため `std::sync::Mutex`。lock 中に await しない。
pub(crate) type EditorPending =
    std::sync::Mutex<HashMap<String, tokio::sync::oneshot::Sender<serde_json::Value>>>;

fn lock_pending(
    pending: &EditorPending,
) -> std::sync::MutexGuard<'_, HashMap<String, tokio::sync::oneshot::Sender<serde_json::Value>>> {
    pending.lock().unwrap_or_else(|e| e.into_inner())
}

/// 往路の future が timeout 前に drop されても entry を残さない（残ると遅延応答が別 request に誤配される）。
struct PendingGuard<'a> {
    pending: &'a EditorPending,
    request_id: String,
}

impl<'a> PendingGuard<'a> {
    fn register(
        pending: &'a EditorPending,
        request_id: String,
        tx: tokio::sync::oneshot::Sender<serde_json::Value>,
    ) -> Self {
        lock_pending(pending).insert(request_id.clone(), tx);
        Self {
            pending,
            request_id,
        }
    }
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        lock_pending(self.pending).remove(&self.request_id);
    }
}

#[derive(Clone, Copy)]
pub(crate) struct EditorContext<'a> {
    pub pending: &'a EditorPending,
    pub hub: &'a Hub,
}

/// MCP 側 outer timeout (5s) より短くすること。server が長く待つと channel reset → 空振りリトライになる。
const EDITOR_BRIDGE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

pub(crate) async fn handle_editor_command(
    ctx: EditorContext<'_>,
    method: &str,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let op = method.to_string();
    let field_id = payload.get("id").and_then(|v| v.as_str()).map(String::from);
    let value = payload.get("value").cloned();

    let request_id = format!("ed-{}", uuid::Uuid::new_v4());
    let (tx, rx) = tokio::sync::oneshot::channel::<serde_json::Value>();
    let _guard = PendingGuard::register(ctx.pending, request_id.clone(), tx);
    ctx.hub.broadcast(RepoMessage::EditorCommand {
        request_id,
        op,
        field_id,
        value,
    });

    match tokio::time::timeout(EDITOR_BRIDGE_TIMEOUT, rx).await {
        Ok(Ok(body)) => Ok(body),
        _ => Err(
            "editor bridge timeout — vp-app が起動して当該 repo を表示しているか確認".to_string(),
        ),
    }
}

pub(crate) async fn handle_editor_result(
    ctx: EditorContext<'_>,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let request_id = payload
        .get("request_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or("editor_result: request_id 必須")?;
    let body = payload
        .get("payload")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let tx = lock_pending(ctx.pending).remove(request_id);
    if let Some(tx) = tx {
        let _ = tx.send(body);
    }
    Ok(serde_json::json!({"status": "ok"}))
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn editor_handlers_need_only_the_editor_context() {
        use super::{EditorContext, EditorPending, handle_editor_command, handle_editor_result};
        use crate::protocol::RepoMessage;
        use crate::repo::hub::Hub;

        let pending: EditorPending = std::sync::Mutex::new(std::collections::HashMap::new());
        let hub = Hub::new();
        let ctx = EditorContext {
            pending: &pending,
            hub: &hub,
        };
        let mut hub_rx = hub.subscribe();

        let (cmd_res, ()) = tokio::join!(
            handle_editor_command(ctx, "layout_get", serde_json::json!({})),
            async {
                let msg = hub_rx.recv().await.expect("EditorCommand broadcast");
                let RepoMessage::EditorCommand { request_id, op, .. } = msg else {
                    panic!("EditorCommand 以外が broadcast された");
                };
                assert_eq!(
                    op, "layout_get",
                    "editor_ prefix が無い method は op = method"
                );
                handle_editor_result(
                    ctx,
                    serde_json::json!({ "request_id": request_id, "payload": { "layout": "L" } }),
                )
                .await
                .expect("editor_result ok");
            }
        );
        assert_eq!(cmd_res.expect("roundtrip")["layout"], "L");
        assert!(pending.lock().unwrap().is_empty(), "解決後の pending は空");
    }

    #[tokio::test]
    async fn editor_command_roundtrip_resolves_via_result() {
        use super::{handle_editor_command, handle_editor_result};
        use crate::protocol::RepoMessage;
        use crate::repo::state::build_test_app_state;

        let state = build_test_app_state().await;
        // broadcast より先に購読しておかないと EditorCommand を取りこぼす
        let mut hub_rx = state.hub.subscribe();

        let (cmd_res, ()) = tokio::join!(
            handle_editor_command(state.editor(), "layout_get", serde_json::json!({})),
            async {
                let msg = hub_rx.recv().await.expect("EditorCommand broadcast");
                let RepoMessage::EditorCommand { request_id, op, .. } = msg else {
                    panic!("EditorCommand 以外が broadcast された");
                };
                assert_eq!(op, "layout_get", "op は method のまま届く");
                handle_editor_result(
                    state.editor(),
                    serde_json::json!({
                        "request_id": request_id,
                        "payload": { "values": { "sb.text.base": 13 } }
                    }),
                )
                .await
                .expect("editor_result ok");
            }
        );
        let body = cmd_res.expect("roundtrip 成功");
        assert_eq!(body["values"]["sb.text.base"], 13);
        assert!(state.editor_pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn editor_result_with_unknown_request_id_is_noop_ok() {
        use super::handle_editor_result;
        use crate::repo::state::build_test_app_state;

        let state = build_test_app_state().await;
        let r = handle_editor_result(
            state.editor(),
            serde_json::json!({"request_id": "gone", "payload": {}}),
        )
        .await;
        assert!(r.is_ok());
    }

    #[tokio::test]
    async fn dropped_command_future_cleans_its_pending() {
        use super::{EditorContext, EditorPending, handle_editor_command};
        use crate::repo::hub::Hub;

        let pending: EditorPending = std::sync::Mutex::new(std::collections::HashMap::new());
        let hub = Hub::new();
        let ctx = EditorContext {
            pending: &pending,
            hub: &hub,
        };
        let mut hub_rx = hub.subscribe();

        let mut command = Box::pin(handle_editor_command(
            ctx,
            "layout_get",
            serde_json::json!({}),
        ));
        tokio::select! {
            _ = &mut command => panic!("GUI 応答なしに往路が終わった"),
            msg = hub_rx.recv() => { msg.expect("EditorCommand broadcast"); }
        }
        assert_eq!(
            pending.lock().unwrap().len(),
            1,
            "待っている間は pending が 1"
        );

        drop(command);
        assert!(
            pending.lock().unwrap().is_empty(),
            "往路の future を drop した時点で pending は掃除されている"
        );
    }
}
