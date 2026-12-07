use crate::event_proxy::EventLoopProxy;

use crate::daemon::conn::{SharedDaemonConn, SubscriptionOutcome};
use crate::events::AppEvent;

#[derive(Debug)]
pub(crate) enum TermCmd {
    Write(u32, String),
    Resize(u32, u16, u16),
}

pub(crate) struct LaneTerminal {
    pub(crate) cmd_tx: tokio::sync::mpsc::UnboundedSender<TermCmd>,
}

pub(crate) fn spawn_terminal_session(
    rt_handle: &tokio::runtime::Handle,
    proxy: EventLoopProxy<AppEvent>,
    conn: SharedDaemonConn,
    repo_path: String,
    lane_key: String,
) -> LaneTerminal {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
    rt_handle.spawn(terminal_session_loop(
        proxy, conn, repo_path, lane_key, cmd_rx,
    ));
    LaneTerminal { cmd_tx }
}

async fn terminal_session_loop(
    proxy: EventLoopProxy<AppEvent>,
    mut conn: SharedDaemonConn,
    repo_path: String,
    lane_key: String,
    mut cmd_rx: tokio::sync::mpsc::UnboundedReceiver<TermCmd>,
) {
    loop {
        let client = match conn.wait_client().await {
            Some(c) => c,
            None => return,
        };
        match run_terminal_session(&proxy, &repo_path, &lane_key, &client, &mut cmd_rx).await {
            Ok(SubscriptionOutcome::AppClosing) => return,
            Ok(SubscriptionOutcome::Disconnected) => {}
            Err(e) => {
                tracing::warn!("terminal session error: lane={}: {}", lane_key, e);
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        }
    }
}

/// `request` の応答は pending map で解決され `recv()` には来ず、`recv()` は cancel-safe なので、
/// 同じ select! で cmd 分岐が recv future を drop しても出力は欠落しない。
async fn run_terminal_session(
    proxy: &EventLoopProxy<AppEvent>,
    repo_path: &str,
    lane_key: &str,
    client: &unison::ProtocolClient,
    cmd_rx: &mut tokio::sync::mpsc::UnboundedReceiver<TermCmd>,
) -> Result<SubscriptionOutcome, String> {
    use unison::network::MessageType;

    let channel = client
        .open_channel("gui")
        .await
        .map_err(|e| format!("open gui channel: {}", e))?;
    let topic = format!("repo/terminal/data/{}/out", lane_key.replace('/', "~"));
    channel
        .request::<serde_json::Value, serde_json::Value>(
            "subscribe",
            &serde_json::json!({ "repo_path": repo_path, "pattern": topic }),
        )
        .await
        .map_err(|e| format!("terminal subscribe handshake: {}", e))?;
    tracing::info!(
        "terminal session connected: lane={} topic={}",
        lane_key,
        topic
    );

    loop {
        tokio::select! {
            recvd = channel.recv() => {
                let msg = match recvd {
                    Ok(m) => m,
                    Err(_) => return Ok(SubscriptionOutcome::Disconnected),
                };
                if msg.msg_type != MessageType::Event || msg.method != "pane" {
                    continue;
                }
                let payload = match msg.payload_as_value() {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if let Some(data) = payload.get("data").and_then(|v| v.as_str())
                    && proxy
                        .send_event(AppEvent::TerminalOutput {
                            lane: lane_key.to_string(),
                            session: payload
                                .get("session")
                                .and_then(serde_json::Value::as_u64)
                                .and_then(|n| u32::try_from(n).ok())
                                .unwrap_or(1),
                            data: data.to_string(),
                            live: payload.get("live").and_then(serde_json::Value::as_bool).unwrap_or(false),
                        })
                        .is_err()
                {
                    return Ok(SubscriptionOutcome::AppClosing);
                }
            }
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(TermCmd::Write(session, data)) => {
                        let mut payload = serde_json::json!({ "lane": lane_key, "data": data });
                        if session > 0 {
                            payload["session"] = serde_json::Value::from(session);
                        }
                        let _ = channel
                            .request::<serde_json::Value, serde_json::Value>(
                                "terminal_write",
                                &payload,
                            )
                            .await;
                    }
                    Some(TermCmd::Resize(session, cols, rows)) => {
                        let mut payload =
                            serde_json::json!({ "lane": lane_key, "cols": cols, "rows": rows });
                        if session > 0 {
                            payload["session"] = serde_json::Value::from(session);
                        }
                        // 応答は捨ててよい: repo は slot 未登録でも intent を預かり登録時に適用する（`LanePool::desired_size`）。
                        let _ = channel
                            .request::<serde_json::Value, serde_json::Value>(
                                "terminal_resize",
                                &payload,
                            )
                            .await;
                    }
                    None => return Ok(SubscriptionOutcome::AppClosing),
                }
            }
        }
    }
}
