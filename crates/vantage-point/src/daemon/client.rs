use anyhow::{Context, Result};
use unison::network::MessageType;
use unison::{ProtocolClient, UnisonChannel};

use super::protocol::*;

pub fn daemon_quic_port() -> u16 {
    crate::cli::daemon_port()
}

pub struct DaemonClient {
    daemon_repo_ch: Option<UnisonChannel>,
    events_ch: Option<UnisonChannel>,
}

impl DaemonClient {
    pub async fn connect(port: u16, retries: u32) -> Result<Self> {
        let addr = format!("[::1]:{}", port);
        let transport = unison::network::quic::QuicClient::builder()
            .trust_anchors(unison::network::TrustAnchors::SkipVerification)
            .build()
            .context("QUIC クライアントの作成に失敗")?;
        let client = ProtocolClient::new(transport);

        for attempt in 0..retries {
            match client.connect(&addr).await {
                Ok(_) => {
                    tracing::info!("Daemon に接続 ({})", addr);

                    let daemon_repo_ch = match client.open_channel("daemon-repo").await {
                        Ok(ch) => Some(ch),
                        Err(e) => {
                            tracing::debug!(
                                "daemon-repo チャネル不在 (古い daemon バイナリ?): {}",
                                e
                            );
                            None
                        }
                    };

                    let events_ch = match client.open_channel("events").await {
                        Ok(ch) => Some(ch),
                        Err(e) => {
                            tracing::debug!("events チャネル不在 (古い daemon バイナリ?): {}", e);
                            None
                        }
                    };

                    return Ok(Self {
                        daemon_repo_ch,
                        events_ch,
                    });
                }
                Err(_) if attempt < retries - 1 => {
                    tracing::debug!(
                        "Daemon 接続リトライ ({}/{}): {}",
                        attempt + 1,
                        retries,
                        addr
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
                Err(e) => {
                    return Err(anyhow::anyhow!(
                        "Daemon 接続失敗 ({}回リトライ後): {} - {}",
                        retries,
                        addr,
                        e
                    ));
                }
            }
        }

        anyhow::bail!("Daemon 接続失敗: {}", addr)
    }

    pub async fn daemon_processes_list(&self) -> Result<Vec<ProcessSnapshot>> {
        let ch = self.daemon_repo_ch.as_ref().ok_or_else(|| {
            anyhow::anyhow!("daemon-repo チャネル不在 (= daemon バイナリが古い、 PR-2 未反映)")
        })?;
        let resp = ch
            .request::<serde_json::Value, serde_json::Value>("list", &serde_json::json!({}))
            .await
            .map_err(|e| anyhow::anyhow!("daemon-repo.list 失敗: {}", e))?;
        let processes: Vec<ProcessSnapshot> = serde_json::from_value(resp["processes"].clone())
            .context("daemon-repo.list レスポンスの processes パースに失敗")?;
        Ok(processes)
    }

    pub async fn events_emit(
        &self,
        kind: &str,
        source: Option<&str>,
        data: serde_json::Value,
    ) -> Result<u64> {
        let ch = self.events_ch.as_ref().ok_or_else(|| {
            anyhow::anyhow!("events チャネル不在 (= daemon バイナリが古い、 event log 未対応)")
        })?;
        let payload = serde_json::json!({ "kind": kind, "source": source, "data": data });
        let resp = ch
            .request::<serde_json::Value, serde_json::Value>("emit", &payload)
            .await
            .map_err(|e| anyhow::anyhow!("events.emit 失敗: {}", e))?;
        resp["seq"]
            .as_u64()
            .context("events.emit レスポンスに seq なし")
    }

    pub async fn events_query(
        &self,
        since: u64,
        limit: usize,
    ) -> Result<Vec<super::event_log::LoggedEvent>> {
        let ch = self.events_ch.as_ref().ok_or_else(|| {
            anyhow::anyhow!("events チャネル不在 (= daemon バイナリが古い、 event log 未対応)")
        })?;
        let payload = serde_json::json!({ "since": since, "limit": limit });
        let resp = ch
            .request::<serde_json::Value, serde_json::Value>("query", &payload)
            .await
            .map_err(|e| anyhow::anyhow!("events.query 失敗: {}", e))?;
        serde_json::from_value(resp["events"].clone())
            .context("events.query レスポンスの events パースに失敗")
    }

    pub async fn daemon_processes_subscribe(&self) -> Result<&UnisonChannel> {
        let ch = self.daemon_repo_ch.as_ref().ok_or_else(|| {
            anyhow::anyhow!("daemon-repo チャネル不在 (= daemon バイナリが古い、 PR-2 未反映)")
        })?;
        ch.request::<serde_json::Value, serde_json::Value>("subscribe", &serde_json::json!({}))
            .await
            .map_err(|e| anyhow::anyhow!("daemon-repo.subscribe 失敗: {}", e))?;
        Ok(ch)
    }

    pub async fn daemon_processes_recv_event(ch: &UnisonChannel) -> Result<ProcessLifecycleEvent> {
        loop {
            let msg = ch
                .recv()
                .await
                .map_err(|e| anyhow::anyhow!("daemon-repo recv 失敗: {}", e))?;
            if msg.msg_type != MessageType::Event {
                tracing::debug!("daemon-repo 想定外 msg_type を skip: {:?}", msg.msg_type);
                continue;
            }
            if msg.method != "event" {
                tracing::warn!("daemon-repo 想定外 event method を skip: {}", msg.method);
                continue;
            }
            let payload = msg
                .payload_as_value()
                .map_err(|e| anyhow::anyhow!("event payload パース失敗: {}", e))?;
            let event: ProcessLifecycleEvent =
                serde_json::from_value(payload).context("ProcessLifecycleEvent decode に失敗")?;
            return Ok(event);
        }
    }
}

pub struct DaemonControlClient {
    ch: UnisonChannel,
    registry_ch: Option<UnisonChannel>,
}

impl DaemonControlClient {
    pub async fn connect(port: u16, retries: u32) -> Result<Self> {
        let addr = format!("[::1]:{}", port);
        let transport = unison::network::quic::QuicClient::builder()
            .trust_anchors(unison::network::TrustAnchors::SkipVerification)
            .build()
            .context("QUIC クライアントの作成に失敗")?;
        let client = ProtocolClient::new(transport);

        for attempt in 0..retries {
            match client.connect(&addr).await {
                Ok(_) => {
                    let ch = client.open_channel("daemon-control").await.map_err(|e| {
                        anyhow::anyhow!("daemon-control チャネルオープン失敗: {}", e)
                    })?;
                    let registry_ch = client.open_channel("registry").await.ok();
                    return Ok(Self { ch, registry_ch });
                }
                Err(_) if attempt < retries - 1 => {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
                Err(e) => {
                    return Err(anyhow::anyhow!(
                        "daemon 接続失敗 ({}回リトライ後): {} - {}",
                        retries,
                        addr,
                        e
                    ));
                }
            }
        }
        anyhow::bail!("daemon 接続失敗: {}", addr)
    }

    /// Error frame 移行前の daemon は失敗を success frame の `{"error": ...}` で返すので、それも `Err` 化する。
    async fn call(&self, method: &str, payload: serde_json::Value) -> Result<serde_json::Value> {
        let resp = self
            .ch
            .request::<serde_json::Value, serde_json::Value>(method, &payload)
            .await
            .map_err(|e| anyhow::anyhow!("daemon-control.{} 失敗: {}", method, e))?;
        if let Some(err) = resp.get("error").and_then(|e| e.as_str()) {
            anyhow::bail!("{}", err);
        }
        Ok(resp)
    }

    pub async fn midi_use(&self, payload: serde_json::Value) -> Result<serde_json::Value> {
        self.call("devices/midi-use", payload).await
    }

    pub async fn midi_nanokontrol(&self, payload: serde_json::Value) -> Result<serde_json::Value> {
        self.call("devices/midi-nanokontrol", payload).await
    }

    pub async fn repos_list(&self) -> Result<Vec<serde_json::Value>> {
        let resp = self.call("repos/list", serde_json::json!({})).await?;
        serde_json::from_value(resp).context("repos/list レスポンスのパースに失敗")
    }

    pub async fn repos_add(&self, name: &str, path: &str) -> Result<serde_json::Value> {
        self.call(
            "repos/add",
            serde_json::json!({ "name": name, "path": path }),
        )
        .await
    }

    pub async fn repos_remove(&self, path: &str) -> Result<()> {
        self.call("repos/remove", serde_json::json!({ "path": path }))
            .await?;
        Ok(())
    }

    pub async fn repos_rename(&self, path: &str, name: &str) -> Result<()> {
        self.call(
            "repos/rename",
            serde_json::json!({ "path": path, "name": name }),
        )
        .await?;
        Ok(())
    }

    pub async fn repos_set_enabled(&self, path: &str, enabled: bool) -> Result<()> {
        self.call(
            "repos/set_enabled",
            serde_json::json!({ "path": path, "enabled": enabled }),
        )
        .await?;
        Ok(())
    }

    /// repo の Atlas 昇格のローカル設定（`None` = `.vp.kdl` に戻す、`Some("")` = 解除、それ以外 = 昇格）。
    pub async fn repos_set_atlas(&self, path: &str, atlas: Option<&str>) -> Result<()> {
        self.call(
            "repos/set_atlas",
            serde_json::json!({ "path": path, "atlas": atlas }),
        )
        .await?;
        Ok(())
    }

    pub async fn repos_reorder(&self, paths: &[String]) -> Result<()> {
        self.call("repos/reorder", serde_json::json!({ "paths": paths }))
            .await?;
        Ok(())
    }

    pub async fn repos_start(&self, name: &str) -> Result<serde_json::Value> {
        self.call("repos/start", serde_json::json!({ "name": name }))
            .await
    }

    pub async fn repos_stop(&self, name: &str) -> Result<()> {
        self.call("repos/stop", serde_json::json!({ "name": name }))
            .await?;
        Ok(())
    }

    pub async fn repos_update(
        &self,
        path: &str,
        name: Option<&str>,
        enabled: Option<bool>,
    ) -> Result<()> {
        let mut payload = serde_json::json!({ "path": path });
        if let Some(name) = name {
            payload["name"] = serde_json::Value::String(name.to_string());
        }
        if let Some(enabled) = enabled {
            payload["enabled"] = serde_json::Value::Bool(enabled);
        }
        self.call("repos/update", payload).await?;
        Ok(())
    }

    pub async fn repos_sync(&self) -> Result<Vec<String>> {
        let resp = self.call("repos/sync", serde_json::json!({})).await?;
        Ok(resp
            .get("removed")
            .and_then(|r| r.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|e| e.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default())
    }

    pub async fn repos_reload(&self) -> Result<()> {
        self.call("repos/reload", serde_json::json!({})).await?;
        Ok(())
    }

    pub async fn repos_restart(&self, name: &str) -> Result<serde_json::Value> {
        self.call("repos/restart", serde_json::json!({ "name": name }))
            .await
    }

    pub async fn lanes_list(&self) -> Result<Vec<serde_json::Value>> {
        self.lanes_list_filtered(None, None, None).await
    }

    pub async fn lanes_list_filtered(
        &self,
        repo: Option<&str>,
        lane: Option<&str>,
        agent: Option<&str>,
    ) -> Result<Vec<serde_json::Value>> {
        let mut payload = serde_json::json!({});
        for (key, value) in [("repo", repo), ("lane", lane), ("agent", agent)] {
            if let Some(value) = value {
                payload[key] = serde_json::Value::String(value.to_string());
            }
        }
        let resp = self.call("lanes/list", payload).await?;
        Ok(resp
            .get("lanes")
            .and_then(|l| l.as_array())
            .cloned()
            .unwrap_or_default())
    }

    pub async fn settings_get(&self) -> Result<serde_json::Value> {
        self.call("settings/get", serde_json::json!({})).await
    }

    /// 書き手は daemon だけ — GUI / CLI がそれぞれ file を書くと同時実行で片方の変更が消える。
    pub async fn settings_set(&self, payload: serde_json::Value) -> Result<serde_json::Value> {
        self.call("settings/set", payload).await
    }

    pub async fn lanes_create(
        &self,
        path: &str,
        name: &str,
        branch: Option<&str>,
        agent: Option<&str>,
    ) -> Result<serde_json::Value> {
        let mut payload = serde_json::json!({ "path": path, "name": name });
        for (key, value) in [("branch", branch), ("agent", agent)] {
            if let Some(value) = value {
                payload[key] = serde_json::Value::String(value.to_string());
            }
        }
        self.call("lanes/create", payload).await
    }

    pub async fn lanes_set_active(&self, path: &str, address: &str) -> Result<()> {
        self.call(
            "lanes/set_active",
            serde_json::json!({ "path": path, "address": address }),
        )
        .await?;
        Ok(())
    }

    pub async fn processes_list(&self) -> Result<Vec<serde_json::Value>> {
        let ch = self
            .registry_ch
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("registry チャネル不在 (daemon バイナリが古い)"))?;
        let resp = ch
            .request::<serde_json::Value, serde_json::Value>("list", &serde_json::json!({}))
            .await
            .map_err(|e| anyhow::anyhow!("registry.list 失敗: {}", e))?;
        Ok(resp
            .get("processes")
            .and_then(|p| p.as_array())
            .cloned()
            .unwrap_or_default())
    }

    pub async fn farewell_observe(
        &self,
        repo_path: &str,
        observations: &[crate::host::ledger::FarewellObservation],
    ) -> Result<Vec<crate::host::ledger::FarewellEntry>> {
        let resp = self
            .call(
                "host/farewell_observe",
                serde_json::json!({ "path": repo_path, "observations": observations }),
            )
            .await?;
        let pending = resp.get("pending").cloned().unwrap_or_default();
        serde_json::from_value(pending).context("host/farewell_observe レスポンスのパースに失敗")
    }

    pub async fn farewell_reclaimed(
        &self,
        repo_path: &str,
        lanes: &[crate::host::ledger::FarewellObservation],
    ) -> Result<usize> {
        let resp = self
            .call(
                "host/farewell_reclaimed",
                serde_json::json!({ "path": repo_path, "lanes": lanes }),
            )
            .await?;
        Ok(resp.get("recorded").and_then(|r| r.as_u64()).unwrap_or(0) as usize)
    }

    pub async fn farewell_log(
        &self,
        repo_path: &str,
        limit: usize,
    ) -> Result<Vec<crate::host::ledger::FarewellEntry>> {
        let resp = self
            .call(
                "host/farewell_log",
                serde_json::json!({ "path": repo_path, "limit": limit }),
            )
            .await?;
        let entries = resp.get("entries").cloned().unwrap_or_default();
        serde_json::from_value(entries).context("host/farewell_log レスポンスのパースに失敗")
    }

    pub async fn hub_discover(&self) -> Result<Vec<serde_json::Value>> {
        let resp = self.call("hub/discover", serde_json::json!({})).await?;
        // 新 daemon は `{ "nodes": [...] }`、旧 daemon は bare array を返すので両対応する。
        let nodes = match resp.get("nodes") {
            Some(w) => w.clone(),
            None => resp,
        };
        serde_json::from_value(nodes).context("hub/discover レスポンスのパースに失敗")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_daemon_quic_port() {
        // 32000 固定 assert だと VP_PROFILE=dev 環境で偽陽性に落ちる。
        assert_eq!(daemon_quic_port(), vp_paths::default_daemon_port());
    }

    #[test]
    fn test_addr_format() {
        let port: u16 = 32000;
        let addr = format!("[::1]:{}", port);
        assert_eq!(addr, "[::1]:32000");
    }

    #[tokio::test]
    #[ignore] // QUIC ハンドシェイクタイムアウトが長い（~60秒）ため CI ではスキップ
    async fn test_connect_fails_without_daemon() {
        let result = DaemonClient::connect(39999, 1).await;
        assert!(result.is_err());
    }
}
