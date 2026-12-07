use crate::daemon::conn::SharedDaemonConn;
use crate::lane_address::lane_key_to_wire_agent;

/// wire/recv は使わない — per-agent 単一 cursor を GUI が進めると lane の claude から未読を横取りする。
pub(crate) async fn wire_fetch_payload(
    mut conn: SharedDaemonConn,
    address: String,
    ack_message_id: Option<String>,
) -> serde_json::Value {
    let Some(agent) = lane_key_to_wire_agent(&address) else {
        return serde_json::json!({ "address": address, "error": "wire address を持たない lane" });
    };
    let Some(client) = conn.wait_client().await else {
        return serde_json::json!({ "address": address, "error": "Daemon 未接続" });
    };
    let channel = match client.open_channel("wire").await {
        Ok(c) => c,
        Err(e) => {
            return serde_json::json!({ "address": address, "error": format!("wire channel: {e}") });
        }
    };
    if let Some(id) = ack_message_id {
        let _ = channel
            .request::<serde_json::Value, serde_json::Value>(
                "wire/ack",
                &serde_json::json!({ "message_id": id, "agent": agent }),
            )
            .await;
    }
    let history = channel
        .request::<serde_json::Value, serde_json::Value>(
            "wire/history",
            &serde_json::json!({ "agent": agent }),
        )
        .await
        .unwrap_or_else(|e| serde_json::json!({ "error": format!("wire/history: {e}") }));
    let unread = channel
        .request::<serde_json::Value, serde_json::Value>(
            "wire/unread-count",
            &serde_json::json!({ "agent": agent }),
        )
        .await
        .unwrap_or_else(|e| serde_json::json!({ "error": format!("wire/unread-count: {e}") }));
    serde_json::json!({ "address": address, "agent": agent, "history": history, "unread": unread })
}
