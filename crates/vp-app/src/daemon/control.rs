//! daemon control plane クライアント (Unison `daemon-control` / `registry`)。
//! daemon 側 handler は 1 stream 内で逐次処理するので、call ごとに stream を開閉する（長い restart と poll の
//! head-of-line blocking を避ける）。stream は必ず `close()` する — drop 任せだと MAX_STREAMS が枯渇する。

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};

use crate::daemon_wire::{RepoInfo, RunningRepo};

const RPC_TIMEOUT: Duration = Duration::from_secs(10);

/// repo-proxy ask の上限。`RPC_TIMEOUT` (10s) に畳むと lane 操作（restart / slot_new 等）が途中で切られる。
const REPO_ASK_TIMEOUT: Duration = Duration::from_secs(30);

/// daemon は stop → grace → start → 起動確認まで返さないので桁違いに長い。短いと再起動は進むのに失敗が返る。
const RESTART_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct DaemonControl {
    client: Arc<unison::ProtocolClient>,
}

impl DaemonControl {
    pub fn new(client: Arc<unison::ProtocolClient>) -> Self {
        Self { client }
    }

    async fn call_on(
        &self,
        channel_name: &str,
        method: &str,
        payload: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value> {
        let channel = tokio::time::timeout(timeout, self.client.open_channel(channel_name))
            .await
            .map_err(|_| anyhow!("{channel_name} channel open: timeout"))?
            .map_err(|e| anyhow!("{channel_name} channel open: {e}"))?;
        let result = tokio::time::timeout(
            timeout,
            channel.request::<serde_json::Value, serde_json::Value>(method, &payload),
        )
        .await;
        let _ = channel.close().await;

        let resp = result
            .map_err(|_| anyhow!("{channel_name}.{method}: timeout"))?
            .map_err(|e| anyhow!("{channel_name}.{method}: {e}"))?;
        if let Some(err) = control_response_error(channel_name, method, &resp) {
            bail!("{channel_name}.{method}: {err}");
        }
        Ok(resp)
    }

    async fn control(&self, method: &str, payload: serde_json::Value) -> Result<serde_json::Value> {
        self.call_on("daemon-control", method, payload, RPC_TIMEOUT)
            .await
    }

    pub(crate) async fn midi_use(&self, payload: serde_json::Value) -> Result<serde_json::Value> {
        self.control("devices/midi-use", payload).await
    }

    /// 応答を失った更新を再送すると二重実行になるので自動再送しない。
    /// Error frame 以前の daemon は失敗を `{"error"}` 付きの成功応答で返すため [`rpc_error`] で Err に戻す。
    pub async fn repo_request(
        &self,
        repo_path: &str,
        method: &str,
        payload: serde_json::Value,
    ) -> Result<serde_json::Value> {
        self.repo_request_with_timeout(repo_path, method, payload, REPO_ASK_TIMEOUT)
            .await
    }

    /// 応答を待つ上限を変えた [`Self::repo_request`]（worktree の作成など、長くかかる操作用）。
    pub async fn repo_request_with_timeout(
        &self,
        repo_path: &str,
        method: &str,
        payload: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value> {
        let channel =
            tokio::time::timeout(REPO_ASK_TIMEOUT, self.client.open_channel("repo-proxy"))
                .await
                .map_err(|_| anyhow!("repo-proxy channel open: timeout"))?
                .map_err(|e| anyhow!("repo-proxy channel open: {e}"))?
                // channel は既定で 30 秒の期限を持つ。外から長い期限で包んでも、先に切れてしまう。
                .with_request_timeout(timeout);
        let result: Result<serde_json::Value> = async {
            tokio::time::timeout(
                REPO_ASK_TIMEOUT,
                channel.request::<serde_json::Value, serde_json::Value>(
                    "subscribe",
                    &serde_json::json!({ "repo_path": repo_path }),
                ),
            )
            .await
            .map_err(|_| anyhow!("repo-proxy handshake: timeout"))?
            .map_err(|e| anyhow!("repo-proxy handshake: {e}"))?;
            channel
                .request::<serde_json::Value, serde_json::Value>(method, &payload)
                .await
                .map_err(|e| anyhow!("repo-proxy {method}: {e}"))
        }
        .await;
        let _ = channel.close().await;

        let resp = result?;
        if let Some(err) = rpc_error(&resp) {
            bail!("repo-proxy {method}: {err}");
        }
        Ok(resp)
    }

    /// HTTP `/api/health` と同一の応答を Unison で読む。loopback TCP が横取りされた時のフォールバック。
    pub async fn daemon_health(&self) -> Result<crate::daemon_wire::DaemonHealthInfo> {
        let resp = self.control("health", serde_json::json!({})).await?;
        let info: crate::daemon_wire::DaemonHealthInfo =
            serde_json::from_value(resp).context("daemon-control.health のパースに失敗")?;
        if info.status.is_empty() {
            bail!("daemon-control.health: status が空");
        }
        Ok(info)
    }

    pub async fn list_repos(&self) -> Result<Vec<RepoInfo>> {
        let resp = self.control("repos/list", serde_json::json!({})).await?;
        decode_repos(resp)
    }

    pub async fn list_processes(&self) -> Result<Vec<RunningRepo>> {
        let resp = self
            .call_on("registry", "list", serde_json::json!({}), RPC_TIMEOUT)
            .await?;
        decode_processes(resp)
    }

    pub async fn add_repo(&self, name: &str, path: &str) -> Result<()> {
        self.control(
            "repos/add",
            serde_json::json!({ "name": name, "path": path }),
        )
        .await?;
        Ok(())
    }

    pub async fn start_process(&self, repo_name: &str) -> Result<()> {
        self.control("repos/start", serde_json::json!({ "name": repo_name }))
            .await?;
        Ok(())
    }

    pub async fn restart_process(&self, repo_name: &str) -> Result<()> {
        self.call_on(
            "daemon-control",
            "repos/restart",
            serde_json::json!({ "name": repo_name }),
            RESTART_TIMEOUT,
        )
        .await?;
        Ok(())
    }

    /// autostart は enabled だけを見るので、これを書かない停止は daemon 再起動で生き返る。
    pub async fn set_repo_enabled(&self, repo_path: &str, enabled: bool) -> Result<()> {
        self.control(
            "repos/set_enabled",
            serde_json::json!({ "path": repo_path, "enabled": enabled }),
        )
        .await?;
        Ok(())
    }

    /// Lanes `ATLASES` 昇格のローカル設定（`None` = `.vp.kdl` に戻す、`Some("")` = 解除、それ以外 = 昇格）。
    pub async fn set_repo_atlas(&self, repo_path: &str, atlas: Option<&str>) -> Result<()> {
        self.control(
            "repos/set_atlas",
            serde_json::json!({ "path": repo_path, "atlas": atlas }),
        )
        .await?;
        Ok(())
    }

    pub async fn stop_process(&self, repo_name: &str) -> Result<()> {
        self.control("repos/stop", serde_json::json!({ "name": repo_name }))
            .await?;
        Ok(())
    }

    pub async fn hub_reconnect(&self) -> Result<()> {
        self.control("hub/reconnect", serde_json::json!({})).await?;
        Ok(())
    }

    pub async fn lane_prs(&self, path: &str) -> Result<serde_json::Value> {
        self.control("lane/prs", serde_json::json!({ "path": path }))
            .await
    }

    pub async fn settings_get(&self) -> Result<serde_json::Value> {
        self.control("settings/get", serde_json::json!({})).await
    }

    /// 書き手は daemon だけ — GUI が file を直接書くと CLI との同時書き込みで片方が消える。
    pub async fn settings_set(&self, payload: serde_json::Value) -> Result<serde_json::Value> {
        self.control("settings/set", payload).await
    }

    pub async fn refresh_actions(&self) -> Result<()> {
        self.call_on(
            "daemon-control",
            "actions/refresh",
            serde_json::json!({}),
            Duration::from_secs(60),
        )
        .await?;
        Ok(())
    }

    /// daemon が cache と一緒に書く（直書きだと直後の `/api/health` が古い一覧を返し編集が戻って見える）。
    /// `removed` に明示した id だけが消える — `items` に無いことを削除と読まない。
    pub async fn save_actions(
        &self,
        items: Vec<serde_json::Value>,
        removed: Vec<String>,
        scope: Option<String>,
        import_legacy: Option<bool>,
    ) -> Result<()> {
        self.control(
            "actions/save",
            serde_json::json!({ "items": items, "removed": removed, "scope": scope, "import_legacy": import_legacy.unwrap_or(false) }),
        )
        .await?;
        Ok(())
    }

    /// daemon は稼働中の repo の remove をエラーにするので、先に `stop_process` を呼ぶこと。
    pub async fn remove_repo(&self, path: &str) -> Result<()> {
        self.control("repos/remove", serde_json::json!({ "path": path }))
            .await?;
        Ok(())
    }

    pub async fn reorder_repos(&self, paths: Vec<String>) -> Result<()> {
        self.control("repos/reorder", serde_json::json!({ "paths": paths }))
            .await?;
        Ok(())
    }

    pub async fn set_active_lane(&self, path: String, address: String) -> Result<()> {
        self.control(
            "lanes/set_active",
            serde_json::json!({ "path": path, "address": address }),
        )
        .await?;
        Ok(())
    }

    pub async fn create_sub_lane(
        &self,
        repo_path: &str,
        name: &str,
        branch: Option<&str>,
        agent: Option<&str>,
    ) -> Result<()> {
        let mut payload = serde_json::json!({ "path": repo_path, "name": name });
        for (key, value) in [("branch", branch), ("agent", agent)] {
            if let Some(value) = value {
                payload[key] = serde_json::Value::String(value.to_string());
            }
        }
        self.control("lanes/create", payload).await?;
        Ok(())
    }
}

/// `enabled` は判定に使わない — 現行 daemon は旧 vp-app 互換の定数 `true` を返すだけで、省かれる可能性がある。
/// `connected` / `snapshot` が揃っていれば状態応答として扱う。
fn control_response_error(channel: &str, method: &str, resp: &serde_json::Value) -> Option<String> {
    if channel == "daemon-control"
        && method == "devices/midi-use"
        && resp
            .get("connected")
            .is_some_and(serde_json::Value::is_boolean)
        && resp
            .get("snapshot")
            .is_some_and(|v| v.is_object() || v.is_null())
    {
        return None;
    }
    rpc_error(resp)
}

/// 旧 daemon は失敗を成功 frame の `{"error": ...}` で返す。拾わないと silent success になる。
pub fn rpc_error(resp: &serde_json::Value) -> Option<String> {
    resp.get("error").map(|e| match e.as_str() {
        Some(s) => s.to_string(),
        None => e.to_string(),
    })
}

pub fn decode_repos(resp: serde_json::Value) -> Result<Vec<RepoInfo>> {
    serde_json::from_value(resp).context("repos/list レスポンスのパースに失敗")
}

pub fn decode_processes(resp: serde_json::Value) -> Result<Vec<RunningRepo>> {
    let processes = resp
        .get("processes")
        .cloned()
        .ok_or_else(|| anyhow!("registry.list に processes field が無い"))?;
    serde_json::from_value(processes).context("registry.list レスポンスのパースに失敗")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn midi_status_preserves_service_errors_and_rpc_failures() {
        for error in [
            serde_json::Value::Null,
            serde_json::json!("service disconnected"),
        ] {
            for status in [
                serde_json::json!({"connected": false, "snapshot": null, "error": error}),
                serde_json::json!({
                    "connected": false, "enabled": true, "snapshot": null, "error": error
                }),
            ] {
                assert_eq!(
                    control_response_error("daemon-control", "devices/midi-use", &status),
                    None,
                    "{status}"
                );
                assert!(control_response_error("daemon-control", "repos/list", &status).is_some());
            }
        }
        for error in [serde_json::json!("stale revision"), serde_json::Value::Null] {
            let failure = serde_json::json!({"error": error});
            assert!(
                control_response_error("daemon-control", "devices/midi-use", &failure).is_some()
            );
        }
    }

    /// 待つ上限は channel の期限そのもの。channel の既定（30 秒）が残っていると、長い指定は効かない。
    #[tokio::test]
    async fn repo_request_timeout_reaches_the_channel() {
        use unison::network::MessageType;
        use unison::network::channel::UnisonChannel;
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let server = Arc::new(unison::ProtocolServer::with_identity("t", "1", "test"));
        server
            .register_channel("repo-proxy", |_ctx, stream| async move {
                let ch: UnisonChannel = UnisonChannel::new(stream);
                while let Ok(msg) = ch.recv().await {
                    // 本題の要求には答えない。
                    if msg.msg_type == MessageType::Request && msg.method == "subscribe" {
                        ch.send_response(msg.id, &msg.method, &serde_json::json!({}))
                            .await?;
                    }
                }
                Ok(())
            })
            .await;
        let handle = server.listener("[::1]:0").spawn().await.unwrap();
        let transport = unison::network::quic::QuicClient::insecure_localhost().unwrap();
        let client = Arc::new(unison::ProtocolClient::new(transport));
        client
            .connect(&handle.local_addr().to_string())
            .await
            .unwrap();
        let control = DaemonControl::new(client);
        let asked = control.repo_request_with_timeout(
            "/repo",
            "never",
            serde_json::json!({}),
            Duration::from_millis(100),
        );
        let result = tokio::time::timeout(Duration::from_secs(5), asked)
            .await
            .expect("指定した上限で戻る（channel の既定の 30 秒ではなく）");
        assert!(result.is_err(), "{result:?}");
    }

    #[tokio::test]
    #[ignore = "requires running VP daemon and Midistage; read-only"]
    async fn midi_use_live_status_is_not_an_rpc_error() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let transport = unison::network::quic::QuicClient::builder()
            .trust_anchors(unison::network::TrustAnchors::SkipVerification)
            .build()
            .expect("QUIC client");
        let client = Arc::new(unison::ProtocolClient::new(transport));
        client.connect("[::1]:32000").await.expect("running daemon");
        let control = DaemonControl::new(client);
        let status = control
            .midi_use(serde_json::json!({}))
            .await
            .expect("MIDI status is data, including its nullable service error");
        assert!(status["connected"].is_boolean());
        assert!(status["enabled"].is_boolean());
        assert!(status.get("snapshot").is_some());
    }

    #[derive(serde::Deserialize)]
    struct LegacyReposResponse {
        repos: Vec<RepoInfo>,
    }

    #[derive(serde::Deserialize)]
    struct LegacyProcessesResponse {
        #[serde(default)]
        processes: Vec<RunningRepo>,
    }

    fn sample_repos() -> serde_json::Value {
        serde_json::json!([
            {
                "name": "vp",
                "path": "/repos/vp",
                "process_status": "running",
                "active_lane": "vp:lane:lead",
            },
            { "name": "nexus", "path": "/repos/nexus" },
        ])
    }

    #[test]
    fn repos_list_decodes_same_as_http_shape() {
        let unison = sample_repos();
        let http = serde_json::json!({ "repos": sample_repos() });

        let via_unison = decode_repos(unison).expect("unison decode");
        let via_http: LegacyReposResponse = serde_json::from_value(http).expect("http decode");

        assert_eq!(via_unison.len(), via_http.repos.len());
        for (u, h) in via_unison.iter().zip(via_http.repos.iter()) {
            assert_eq!(u.name, h.name);
            assert_eq!(u.path, h.path);
            assert_eq!(u.state, h.state, "process_status alias が両面で効くこと");
            assert_eq!(u.active_lane, h.active_lane);
        }
        assert_eq!(via_unison[0].name, "vp");
        assert_eq!(
            via_unison[0].state,
            crate::daemon_wire::RepoStatus::Running,
            "process_status が state に載ること"
        );
    }

    #[test]
    fn processes_list_decodes_same_as_http_shape() {
        let wire = serde_json::json!({
            "processes": [
                { "repo_name": "vp", "port": 33000, "pid": 1234, "repo_path": "/repos/vp" },
            ]
        });

        let via_unison = decode_processes(wire.clone()).expect("unison decode");
        let via_http: LegacyProcessesResponse = serde_json::from_value(wire).expect("http decode");

        assert_eq!(via_unison.len(), 1);
        assert_eq!(via_unison.len(), via_http.processes.len());
        assert_eq!(via_unison[0].repo_name, via_http.processes[0].repo_name);
        assert_eq!(via_unison[0].port, via_http.processes[0].port);
    }

    #[test]
    fn processes_list_accepts_empty() {
        let wire = serde_json::json!({ "processes": [] });
        assert!(decode_processes(wire).expect("decode").is_empty());
    }

    #[test]
    fn rpc_error_detects_error_frame() {
        assert_eq!(
            rpc_error(&serde_json::json!({ "error": "path is required" })).as_deref(),
            Some("path is required")
        );
        assert!(rpc_error(&serde_json::json!({ "status": "ok" })).is_none());
        assert!(rpc_error(&serde_json::json!([{ "name": "vp" }])).is_none());
        assert_eq!(
            rpc_error(&serde_json::json!({ "error": null })).as_deref(),
            Some("null")
        );
        assert_eq!(
            rpc_error(&serde_json::json!({ "error": 42 })).as_deref(),
            Some("42")
        );
    }
}
