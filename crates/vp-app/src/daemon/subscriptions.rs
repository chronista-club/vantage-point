use crate::event_proxy::EventLoopProxy;

use crate::daemon::conn::{SharedDaemonConn, SubscriptionOutcome};
use crate::events::AppEvent;

pub(crate) fn spawn_lanes_subscription(
    rt_handle: &tokio::runtime::Handle,
    proxy: EventLoopProxy<AppEvent>,
    repo_path: String,
    conn: SharedDaemonConn,
) {
    rt_handle.spawn(lanes_subscription_loop(proxy, repo_path, conn));
}

const LANES_STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(12);

async fn lanes_subscription_loop(
    proxy: EventLoopProxy<AppEvent>,
    repo_path: String,
    mut conn: SharedDaemonConn,
) {
    loop {
        // daemon 不在だと wait_client が永久に待ち「loading lanes」が黙って滞留するので timeout で LanesError を出す。
        let client = match tokio::select! {
            biased;
            _ = proxy.closed() => return,
            result = tokio::time::timeout(LANES_STALL_TIMEOUT, conn.wait_client()) => result,
        } {
            Ok(Some(c)) => c,
            Ok(None) => return,
            Err(_) => {
                let _ = proxy.send_event(AppEvent::LanesError {
                    repo_path: repo_path.clone(),
                    message: "daemon QUIC 未接続 (wait_client timeout)".to_string(),
                });
                continue;
            }
        };
        match run_lanes_session(&proxy, &repo_path, &client).await {
            Ok(SubscriptionOutcome::AppClosing) => return,
            Ok(SubscriptionOutcome::Disconnected) => {}
            Err(e) => {
                tracing::warn!("lanes subscription error: repo={}: {}", repo_path, e);
                let _ = proxy.send_event(AppEvent::LanesError {
                    repo_path: repo_path.clone(),
                    message: e,
                });
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        }
    }
}

async fn run_lanes_session(
    proxy: &EventLoopProxy<AppEvent>,
    repo_path: &str,
    client: &unison::ProtocolClient,
) -> Result<SubscriptionOutcome, String> {
    let channel = tokio::select! {
        biased;
        _ = proxy.closed() => return Ok(SubscriptionOutcome::AppClosing),
        result = async { tokio::time::timeout(LANES_STALL_TIMEOUT, client.open_channel("lanes"))
        .await
        .map_err(|_| "open lanes channel: timeout".to_string())?
        .map_err(|e| format!("open lanes channel: {}", e)) } => result?,
    };

    // ここから先は確立済み channel を必ず `channel.close()` で閉じる。drop だと recv_task と QUIC stream が
    // リークし、retry ごとに積み上がって MAX_STREAMS が枯渇する。
    let outcome = tokio::select! {
        biased;
        _ = proxy.closed() => Ok(SubscriptionOutcome::AppClosing),
        result = lanes_session_after_open(proxy, repo_path, &channel) => result,
    };
    let _ = channel.close().await;
    outcome
}

async fn lanes_session_after_open(
    proxy: &EventLoopProxy<AppEvent>,
    repo_path: &str,
    channel: &unison::network::UnisonChannel,
) -> Result<SubscriptionOutcome, String> {
    use unison::network::MessageType;

    tokio::time::timeout(
        LANES_STALL_TIMEOUT,
        channel.request::<serde_json::Value, serde_json::Value>(
            "subscribe",
            &serde_json::json!({ "repo_path": repo_path }),
        ),
    )
    .await
    .map_err(|_| "lanes subscribe handshake: timeout".to_string())?
    .map_err(|e| format!("lanes subscribe handshake: {}", e))?;
    tracing::info!(
        "lanes subscription connected (via Daemon): repo={}",
        repo_path
    );

    let mut first_snapshot_deadline = Some(tokio::time::Instant::now() + LANES_STALL_TIMEOUT);
    loop {
        let msg = match first_snapshot_deadline {
            Some(deadline) => match tokio::time::timeout_at(deadline, channel.recv()).await {
                Ok(Ok(m)) => m,
                Ok(Err(_)) => return Ok(SubscriptionOutcome::Disconnected),
                Err(_) => return Err("lanes first snapshot timeout".to_string()),
            },
            None => match channel.recv().await {
                Ok(m) => m,
                Err(_) => return Ok(SubscriptionOutcome::Disconnected),
            },
        };
        if msg.msg_type != MessageType::Event || msg.method != "snapshot" {
            continue;
        }
        let payload = match msg.payload_as_value() {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("lanes snapshot payload parse failed: {}", e);
                continue;
            }
        };
        if payload.get("type").and_then(|t| t.as_str()) != Some("lanes_snapshot") {
            continue;
        }
        let lanes: Vec<crate::daemon_wire::LaneInfo> =
            match serde_json::from_value(payload.get("lanes").cloned().unwrap_or_default()) {
                Ok(lanes) => lanes,
                Err(e) => {
                    tracing::warn!("lanes snapshot decode failed: {}", e);
                    continue;
                }
            };
        // 欠落 = 旧 server → None のまま送り、受け手が前回値を保つ。
        let origin = payload
            .get("origin")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        first_snapshot_deadline = None;
        if proxy
            .send_event(AppEvent::LanesLoaded {
                repo_path: repo_path.to_string(),
                lanes,
                origin,
            })
            .is_err()
        {
            return Ok(SubscriptionOutcome::AppClosing);
        }
    }
}

pub(crate) fn spawn_canvas_subscription(
    rt_handle: &tokio::runtime::Handle,
    proxy: EventLoopProxy<AppEvent>,
    repo_path: String,
    conn: SharedDaemonConn,
) {
    rt_handle.spawn(canvas_subscription_loop(proxy, repo_path, conn));
}

async fn canvas_subscription_loop(
    proxy: EventLoopProxy<AppEvent>,
    repo_path: String,
    mut conn: SharedDaemonConn,
) {
    loop {
        let client = match tokio::select! {
            biased;
            _ = proxy.closed() => return,
            client = conn.wait_client() => client,
        } {
            Some(c) => c,
            None => return,
        };
        match run_canvas_session(&proxy, &repo_path, &client).await {
            Ok(SubscriptionOutcome::AppClosing) => return,
            Ok(SubscriptionOutcome::Disconnected) => {}
            Err(e) => {
                tracing::warn!("canvas subscription error: repo={}: {}", repo_path, e);
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        }
    }
}

async fn run_canvas_session(
    proxy: &EventLoopProxy<AppEvent>,
    repo_path: &str,
    client: &unison::ProtocolClient,
) -> Result<SubscriptionOutcome, String> {
    use unison::network::MessageType;

    let channel = tokio::select! {
        biased;
        _ = proxy.closed() => return Ok(SubscriptionOutcome::AppClosing),
        result = async { client
        .open_channel("gui")
        .await
        .map_err(|e| format!("open gui channel: {}", e)) } => result?,
    };
    let work = async {
        channel
            .request::<serde_json::Value, serde_json::Value>(
                "subscribe",
                &serde_json::json!({ "repo_path": repo_path }),
            )
            .await
            .map_err(|e| format!("canvas subscribe handshake: {}", e))?;
        tracing::info!(
            "canvas subscription connected (via Daemon): repo={}",
            repo_path
        );

        loop {
            let msg = match channel.recv().await {
                Ok(m) => m,
                Err(_) => return Ok(SubscriptionOutcome::Disconnected),
            };
            if msg.msg_type != MessageType::Event || msg.method != "pane" {
                continue;
            }
            let payload = match msg.payload_as_value() {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!("canvas payload parse failed: {}", e);
                    continue;
                }
            };
            // editor command の評価待ち（2.5s）と editor_result 送信の await 中、この repo の canvas event は止まる（人間操作の頻度なので許容）。
            if payload.get("type").and_then(|v| v.as_str()) == Some("editor_command") {
                let request_id = payload
                    .get("request_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if request_id.is_empty() {
                    continue;
                }
                let op = payload
                    .get("op")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
                if proxy
                    .send_event(AppEvent::EditorCommand {
                        op,
                        field_id: payload
                            .get("field_id")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        value: payload.get("value").cloned(),
                        resp: tx,
                    })
                    .is_err()
                {
                    return Ok(SubscriptionOutcome::AppClosing);
                }
                // daemon 側の待ち (3s) より短く切る — 内側が先に諦める。
                let body =
                    match tokio::time::timeout(std::time::Duration::from_millis(2500), rx.recv())
                        .await
                    {
                        Ok(Some(raw)) => serde_json::from_str::<serde_json::Value>(&raw)
                            .unwrap_or(serde_json::Value::String(raw)),
                        _ => serde_json::json!({"error": "webview 評価 timeout"}),
                    };
                if let Err(e) = channel
                    .request::<serde_json::Value, serde_json::Value>(
                        "editor_result",
                        &serde_json::json!({ "request_id": request_id, "payload": body }),
                    )
                    .await
                {
                    tracing::warn!("editor bridge: editor_result 送信失敗: {}", e);
                }
                continue;
            }
            if proxy
                .send_event(AppEvent::CanvasMessage {
                    repo_path: repo_path.to_string(),
                    message: payload,
                })
                .is_err()
            {
                return Ok(SubscriptionOutcome::AppClosing);
            }
        }
    };
    let outcome = tokio::select! {
        biased;
        _ = proxy.closed() => Ok(SubscriptionOutcome::AppClosing),
        result = work => result,
    };
    let _ = channel.close().await;
    outcome
}

pub(crate) fn spawn_device_subscription(
    rt_handle: &tokio::runtime::Handle,
    proxy: EventLoopProxy<AppEvent>,
    conn: SharedDaemonConn,
    fleet_rx: tokio::sync::watch::Receiver<serde_json::Value>,
) {
    rt_handle.spawn(device_subscription_loop(proxy, conn, fleet_rx));
}

async fn device_subscription_loop(
    proxy: EventLoopProxy<AppEvent>,
    mut conn: SharedDaemonConn,
    fleet_rx: tokio::sync::watch::Receiver<serde_json::Value>,
) {
    const MAX_FAILURES: u32 = 10;
    let mut failures: u32 = 0;

    loop {
        let client = match tokio::select! {
            biased;
            _ = proxy.closed() => return,
            client = conn.wait_client() => client,
        } {
            Some(c) => c,
            None => return,
        };
        match run_device_session(&proxy, &client, fleet_rx.clone()).await {
            Ok(SubscriptionOutcome::AppClosing) => return,
            Ok(SubscriptionOutcome::Disconnected) => {
                failures = 0;
            }
            Err(e) => {
                failures += 1;
                if failures >= MAX_FAILURES {
                    tracing::warn!(
                        "daemon-device subscription giving up (no midi / device registry absent): {}",
                        e
                    );
                    return;
                }
                let delay_ms = std::cmp::min(500u64 << (failures - 1), 16_000);
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            }
        }
    }
}

async fn forward_fleet_feedback<F, Fut>(
    mut fleet_rx: tokio::sync::watch::Receiver<serde_json::Value>,
    mut send: F,
) where
    F: FnMut(serde_json::Value) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let initial = fleet_rx.borrow_and_update().clone();
    if !initial.is_null() && !send(initial).await {
        return;
    }
    while fleet_rx.changed().await.is_ok() {
        let value = fleet_rx.borrow_and_update().clone();
        if value.is_null() {
            continue;
        }
        if !send(value).await {
            return;
        }
    }
}

async fn run_device_session(
    proxy: &EventLoopProxy<AppEvent>,
    client: &unison::ProtocolClient,
    fleet_rx: tokio::sync::watch::Receiver<serde_json::Value>,
) -> Result<SubscriptionOutcome, String> {
    use unison::network::MessageType;

    let channel = tokio::select! {
        biased;
        _ = proxy.closed() => return Ok(SubscriptionOutcome::AppClosing),
        result = client.open_channel("daemon-device") => std::sync::Arc::new(
            result.map_err(|e| format!("open daemon-device channel: {}", e))?
        ),
    };
    tracing::info!("daemon-device subscription connected");

    // 素の tokio::spawn は禁止（tao main thread 規約）なので Handle::current 経由で spawn する。
    let feedback_channel = channel.clone();
    let feedback_task = tokio::runtime::Handle::current().spawn(async move {
        forward_fleet_feedback(fleet_rx, |value| {
            let ch = feedback_channel.clone();
            async move { ch.send_event("feedback", &value).await.is_ok() }
        })
        .await;
    });

    let work = async {
        loop {
            let msg = match channel.recv().await {
                Ok(m) => m,
                Err(_) => break Ok(SubscriptionOutcome::Disconnected),
            };
            if msg.msg_type != MessageType::Event || msg.method != "event" {
                continue;
            }
            let payload = match msg.payload_as_value() {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!("daemon-device payload parse failed: {}", e);
                    continue;
                }
            };
            if proxy.send_event(AppEvent::DeviceEvent { payload }).is_err() {
                break Ok(SubscriptionOutcome::AppClosing);
            }
        }
    };
    let outcome = tokio::select! {
        biased;
        _ = proxy.closed() => Ok(SubscriptionOutcome::AppClosing),
        result = work => result,
    };
    feedback_task.abort();
    let _ = channel.close().await;
    outcome
}

pub(crate) fn spawn_repos_subscription(
    rt_handle: &tokio::runtime::Handle,
    proxy: EventLoopProxy<AppEvent>,
    conn: SharedDaemonConn,
) {
    rt_handle.spawn(repos_subscription_loop(proxy, conn));
}

/// `daemon-repo` を持たない古い daemon に繋いだ時に warn を連打しないよう指数 backoff する（give-up はしない）。
async fn repos_subscription_loop(proxy: EventLoopProxy<AppEvent>, mut conn: SharedDaemonConn) {
    let mut failures: u32 = 0;
    loop {
        let client = match tokio::select! {
            biased;
            _ = proxy.closed() => return,
            client = conn.wait_client() => client,
        } {
            Some(c) => c,
            None => return,
        };
        match run_repos_session(&proxy, &conn, &client).await {
            Ok(SubscriptionOutcome::AppClosing) => return,
            Ok(SubscriptionOutcome::Disconnected) => {
                failures = 0;
            }
            Err(e) => {
                failures += 1;
                let delay_ms = std::cmp::min(500u64 << (failures - 1).min(5), 16_000);
                tracing::warn!(
                    "daemon-repo subscription error, retrying in {} ms: {}",
                    delay_ms,
                    e
                );
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            }
        }
    }
}

const REPOS_CHANGED_COALESCE: std::time::Duration = std::time::Duration::from_millis(50);

async fn run_repos_session(
    proxy: &EventLoopProxy<AppEvent>,
    conn: &SharedDaemonConn,
    client: &unison::ProtocolClient,
) -> Result<SubscriptionOutcome, String> {
    use unison::network::MessageType;

    let channel = tokio::select! {
        biased;
        _ = proxy.closed() => return Ok(SubscriptionOutcome::AppClosing),
        result = async { client
        .open_channel("daemon-repo")
        .await
        .map_err(|e| format!("open daemon-repo channel: {}", e)) } => result?,
    };
    let work = async {
        channel
            .request::<serde_json::Value, serde_json::Value>("subscribe", &serde_json::json!({}))
            .await
            .map_err(|e| format!("daemon-repo subscribe: {}", e))?;
        tracing::info!("daemon-repo subscription connected");

        loop {
            let msg = match channel.recv().await {
                Ok(m) => m,
                Err(_) => return Ok(SubscriptionOutcome::Disconnected),
            };
            if msg.msg_type != MessageType::Event || msg.method != "event" {
                continue;
            }
            let kind = msg
                .payload_as_value()
                .ok()
                .and_then(|v| v.get("kind").and_then(|k| k.as_str()).map(String::from));
            if kind.as_deref() != Some("repos_changed") {
                continue;
            }
            loop {
                match tokio::time::timeout(REPOS_CHANGED_COALESCE, channel.recv()).await {
                    Ok(Ok(_)) => continue,
                    Ok(Err(_)) => return Ok(SubscriptionOutcome::Disconnected),
                    Err(_elapsed) => break,
                }
            }
            let repos = match conn.control().await {
                Ok(control) => match crate::daemon::pollers::fetch_repos(&control).await {
                    Ok(r) => r,
                    Err(e) => {
                        tracing::warn!("ReposChanged 後の repos 再 fetch 失敗: {}", e);
                        continue;
                    }
                },
                Err(e) => {
                    tracing::warn!("ReposChanged 後の control 取得失敗: {}", e);
                    continue;
                }
            };
            if proxy.send_event(AppEvent::ReposLoaded(repos)).is_err() {
                return Ok(SubscriptionOutcome::AppClosing);
            }
        }
    };
    let outcome = tokio::select! {
        biased;
        _ = proxy.closed() => Ok(SubscriptionOutcome::AppClosing),
        result = work => result,
    };
    let _ = channel.close().await;
    outcome
}

pub(crate) fn spawn_usage_subscription(
    rt_handle: &tokio::runtime::Handle,
    proxy: EventLoopProxy<AppEvent>,
    conn: SharedDaemonConn,
    refresh_rx: tokio::sync::watch::Receiver<u64>,
) {
    rt_handle.spawn(usage_subscription_loop(proxy, conn, refresh_rx));
}

async fn usage_subscription_loop(
    proxy: EventLoopProxy<AppEvent>,
    mut conn: SharedDaemonConn,
    refresh_rx: tokio::sync::watch::Receiver<u64>,
) {
    const MAX_FAILURES: u32 = 10;
    let mut failures: u32 = 0;
    loop {
        let client = match tokio::select! {
            biased;
            _ = proxy.closed() => return,
            client = conn.wait_client() => client,
        } {
            Some(c) => c,
            None => return,
        };
        match run_usage_session(&proxy, &client, refresh_rx.clone()).await {
            Ok(SubscriptionOutcome::AppClosing) => return,
            Ok(SubscriptionOutcome::Disconnected) => failures = 0,
            Err(e) => {
                failures += 1;
                if failures >= MAX_FAILURES {
                    tracing::warn!("daemon-usage subscription giving up (古い daemon?): {}", e);
                    return;
                }
                let delay_ms = std::cmp::min(500u64 << (failures - 1), 16_000);
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            }
        }
    }
}

async fn run_usage_session(
    proxy: &EventLoopProxy<AppEvent>,
    client: &unison::ProtocolClient,
    mut refresh_rx: tokio::sync::watch::Receiver<u64>,
) -> Result<SubscriptionOutcome, String> {
    use unison::network::MessageType;

    let channel = tokio::select! {
        biased;
        _ = proxy.closed() => return Ok(SubscriptionOutcome::AppClosing),
        result = client.open_channel("daemon-usage") => std::sync::Arc::new(
            result.map_err(|e| format!("open daemon-usage channel: {}", e))?
        ),
    };
    tracing::info!("daemon-usage subscription connected");

    refresh_rx.borrow_and_update();
    let refresh_channel = channel.clone();
    let refresh_task = tokio::runtime::Handle::current().spawn(async move {
        while refresh_rx.changed().await.is_ok() {
            refresh_rx.borrow_and_update();
            if refresh_channel
                .send_event("refresh", &serde_json::json!({}))
                .await
                .is_err()
            {
                return;
            }
        }
    });

    let work = async {
        loop {
            let msg = match channel.recv().await {
                Ok(m) => m,
                Err(_) => break Ok(SubscriptionOutcome::Disconnected),
            };
            if msg.msg_type != MessageType::Event || msg.method != "snapshot" {
                continue;
            }
            let snapshot = match msg
                .payload_as_value()
                .map_err(|e| e.to_string())
                .and_then(|v| {
                    serde_json::from_value::<crate::usage::UsageSnapshot>(v)
                        .map_err(|e| e.to_string())
                }) {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!("daemon-usage snapshot decode failed: {}", e);
                    continue;
                }
            };
            if proxy.send_event(AppEvent::UsageUpdated(snapshot)).is_err() {
                break Ok(SubscriptionOutcome::AppClosing);
            }
        }
    };
    let outcome = tokio::select! {
        biased;
        _ = proxy.closed() => Ok(SubscriptionOutcome::AppClosing),
        result = work => result,
    };
    refresh_task.abort();
    let _ = channel.close().await;
    outcome
}

#[cfg(test)]
mod tests {
    use super::forward_fleet_feedback;
    use serde_json::{Value, json};

    #[tokio::test]
    async fn forward_fleet_feedback_sends_initial_non_null_snapshot_immediately() {
        let initial = json!({"active_lane": "vp/lane/lead", "currents": []});
        let updated = json!({"active_lane": "vp/lane/sub", "currents": []});
        let (tx, rx) = tokio::sync::watch::channel(initial.clone());
        let (sent_tx, mut sent_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();

        let task = tokio::runtime::Handle::current().spawn(async move {
            forward_fleet_feedback(rx, move |val| {
                let sent_tx = sent_tx.clone();
                async move { sent_tx.send(val).is_ok() }
            })
            .await;
        });

        assert_eq!(sent_rx.recv().await, Some(initial));
        tx.send(Value::Null).unwrap();
        tx.send(updated.clone()).unwrap();
        assert_eq!(sent_rx.recv().await, Some(updated));
        drop(tx);
        task.await.unwrap();
        assert!(sent_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn forward_fleet_feedback_skips_initial_null_and_stops_on_send_error() {
        let (tx, rx) = tokio::sync::watch::channel(Value::Null);
        let (sent_tx, mut sent_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();

        let task = tokio::runtime::Handle::current().spawn(async move {
            forward_fleet_feedback(rx, move |val| {
                let sent_tx = sent_tx.clone();
                async move {
                    let _ = sent_tx.send(val);
                    false
                }
            })
            .await;
        });

        tokio::task::yield_now().await;
        assert!(sent_rx.try_recv().is_err());

        let first = json!({"active_lane": "vp/lane/a"});
        tx.send(first.clone()).unwrap();
        assert_eq!(sent_rx.recv().await, Some(first));
        task.await.unwrap();
        assert!(sent_rx.try_recv().is_err());
    }
}
