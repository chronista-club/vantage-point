use std::time::Duration;

pub(crate) enum SubscriptionOutcome {
    Disconnected,
    AppClosing,
}

#[derive(Clone)]
pub(crate) struct SharedDaemonConn {
    current: tokio::sync::watch::Receiver<Option<std::sync::Arc<unison::ProtocolClient>>>,
}

pub(crate) const CONTROL_WAIT: Duration = Duration::from_secs(5);

/// 初回 fetch は daemon の auto-launch と競合するので待ちを伸ばす。ここで諦めると、
/// activity poller の再 fetch は「値の変化」でしか発火しないため sidebar が空のまま残る。
pub(crate) const BOOT_CONTROL_WAIT: Duration = Duration::from_secs(30);

impl SharedDaemonConn {
    pub(crate) async fn wait_client(&mut self) -> Option<std::sync::Arc<unison::ProtocolClient>> {
        loop {
            if let Some(client) = self.current.borrow().clone() {
                return Some(client);
            }
            if self.current.changed().await.is_err() {
                return None;
            }
        }
    }

    pub(crate) async fn control_within(
        &self,
        wait: Duration,
    ) -> anyhow::Result<crate::daemon::control::DaemonControl> {
        let mut conn = self.clone();
        match tokio::time::timeout(wait, conn.wait_client()).await {
            Ok(Some(client)) => Ok(crate::daemon::control::DaemonControl::new(client)),
            Ok(None) => anyhow::bail!("app 終了中 (daemon conn manager 停止)"),
            Err(_) => anyhow::bail!("Daemon QUIC 未接続 (daemon 未起動?)"),
        }
    }

    pub(crate) async fn control(&self) -> anyhow::Result<crate::daemon::control::DaemonControl> {
        self.control_within(CONTROL_WAIT).await
    }

    #[cfg(test)]
    pub(crate) fn disconnected_for_test() -> Self {
        let (_tx, rx) = tokio::sync::watch::channel(None);
        Self { current: rx }
    }
}

pub(crate) fn spawn_daemon_conn_manager(
    rt_handle: &tokio::runtime::Handle,
    daemon_port: u16,
) -> SharedDaemonConn {
    let (current_tx, current_rx) =
        tokio::sync::watch::channel::<Option<std::sync::Arc<unison::ProtocolClient>>>(None);

    rt_handle.spawn(async move {
        use unison::ProtocolClient;
        use unison::network::ClientConnectionEvent;
        use unison::network::TrustAnchors;
        use unison::network::quic::QuicClient;

        let addr = format!("[::1]:{}", daemon_port);
        const INITIAL_BACKOFF: std::time::Duration = std::time::Duration::from_millis(500);
        const MAX_BACKOFF: std::time::Duration = std::time::Duration::from_secs(16);
        let mut backoff = INITIAL_BACKOFF;
        let mut generation: u64 = 0;

        loop {
            let transport = match QuicClient::builder()
                .trust_anchors(TrustAnchors::SkipVerification)
                .build()
            {
                Ok(t) => t,
                Err(e) => {
                    tracing::error!("daemon conn: QUIC client build 失敗: {} (リトライ)", e);
                    tokio::time::sleep(backoff).await;
                    backoff = std::cmp::min(backoff * 2, MAX_BACKOFF);
                    continue;
                }
            };
            let client = std::sync::Arc::new(ProtocolClient::new(transport));

            match client.connect(&addr).await {
                Ok(()) => {
                    backoff = INITIAL_BACKOFF;
                    generation += 1;
                    tracing::info!(
                        "daemon conn: 共有 connection 確立 (gen={}, addr={})",
                        generation,
                        addr
                    );
                    let mut conn_events = client.subscribe_connection_events();
                    // vp-app は受信待ちだけなので、能動 ping が無いと切断を QUIC idle timeout (60s) まで検知できない。
                    let heartbeat = client.open_channel("daemon-control").await.ok();
                    if current_tx.send(Some(client.clone())).is_err() {
                        return;
                    }
                    let mut hb_tick = tokio::time::interval(std::time::Duration::from_secs(15));
                    hb_tick.tick().await;
                    loop {
                        tokio::select! {
                            conn_ev = conn_events.recv() => {
                                match conn_ev {
                                    Ok(ClientConnectionEvent::Disconnected { reason }) => {
                                        tracing::warn!("daemon conn: 切断検知 ({}) → 再接続", reason);
                                        break;
                                    }
                                    Ok(_) => {}
                                    Err(_) => break,
                                }
                            }
                            _ = hb_tick.tick() => {
                                if let Some(hb) = &heartbeat {
                                    let pong = tokio::time::timeout(
                                        std::time::Duration::from_secs(5),
                                        hb.request::<serde_json::Value, serde_json::Value>("ping", &serde_json::json!({})),
                                    )
                                    .await;
                                    if !matches!(pong, Ok(Ok(_))) {
                                        tracing::warn!("daemon conn: heartbeat 応答なし → 再接続");
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    if current_tx.send(None).is_err() {
                        return;
                    }
                    drop(heartbeat);
                    // session は同じ Arc<ProtocolClient> を握って recv() 中なので drop では閉じない。明示 disconnect で
                    // session の recv() を即 Err にし、次の client へ移らせる。
                    let _ = client.disconnect().await;
                    drop(client);
                }
                Err(e) => {
                    tracing::debug!(
                        "daemon conn: 接続失敗 ({}), {}ms 後 retry",
                        e,
                        backoff.as_millis()
                    );
                    tokio::time::sleep(backoff).await;
                    backoff = std::cmp::min(backoff * 2, MAX_BACKOFF);
                }
            }
        }
    });

    SharedDaemonConn {
        current: current_rx,
    }
}

pub(crate) async fn daemon_repo_request_with_timeout(
    conn: &SharedDaemonConn,
    repo_path: &str,
    method: &str,
    payload: serde_json::Value,
    timeout: std::time::Duration,
) -> Result<serde_json::Value, String> {
    let control = conn.control().await.map_err(|e| e.to_string())?;
    control
        .repo_request_with_timeout(repo_path, method, payload, timeout)
        .await
        .map_err(|e| e.to_string())
}

pub(crate) async fn daemon_repo_request(
    conn: &SharedDaemonConn,
    repo_path: &str,
    method: &str,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let control = conn.control().await.map_err(|e| e.to_string())?;
    control
        .repo_request(repo_path, method, payload)
        .await
        .map_err(|e| e.to_string())
}
