use anyhow::{Result, bail};

use crate::config::Config;
use crate::resolve::{self, ResolvedTarget};

pub async fn daemon_repo_request(
    daemon_port: u16,
    repo_path: &str,
    method: &str,
    payload: serde_json::Value,
) -> Result<serde_json::Value> {
    daemon_repo_request_with_timeout(
        daemon_port,
        repo_path,
        method,
        payload,
        std::time::Duration::from_secs(35),
    )
    .await
}

// lane 作成の外側 timeout は MCP と揃え、clone 完了前の rollback による orphan を避ける。
pub async fn daemon_repo_request_with_timeout(
    daemon_port: u16,
    repo_path: &str,
    method: &str,
    payload: serde_json::Value,
    timeout: std::time::Duration,
) -> Result<serde_json::Value> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let addr = format!("[::1]:{}", daemon_port);

    let work = async {
        let client = connect_daemon(&addr).await?;
        let channel = client
            .open_channel("repo-proxy")
            .await
            .map_err(|e| anyhow::anyhow!("open repo-proxy channel 失敗: {}", e))?;
        channel
            .request::<serde_json::Value, serde_json::Value>(
                "subscribe",
                &serde_json::json!({ "repo_path": repo_path }),
            )
            .await
            .map_err(|e| anyhow::anyhow!("repo-proxy handshake 失敗: {}", e))?;
        let resp: serde_json::Value = channel
            .request::<serde_json::Value, serde_json::Value>(method, &payload)
            .await
            .map_err(|e| anyhow::anyhow!("repo-proxy {} 失敗: {}", method, e))?;
        if let Some(err) = resp.get("error").and_then(|v| v.as_str()) {
            bail!("daemon repo-proxy error ({}): {}", method, err);
        }
        Ok::<serde_json::Value, anyhow::Error>(resp)
    };
    match tokio::time::timeout(timeout, work).await {
        Ok(result) => result,
        Err(_) => bail!(
            "Daemon ({}) repo-proxy.{} が {:?} 以内に応答しませんでした",
            addr,
            method,
            timeout
        ),
    }
}

/// Daemon (`[::1]:<port>`) への QUIC 接続を張る。 channel open は呼び出し側の役目。
///
/// 戻り値の `ProtocolClient` は **channel を生かすために保持し続ける**こと
/// (drop すると connection ごと閉じる)。
async fn connect_daemon(addr: &str) -> Result<unison::ProtocolClient> {
    let transport = unison::network::quic::QuicClient::builder()
        .trust_anchors(unison::network::TrustAnchors::SkipVerification)
        .build()
        .map_err(|e| anyhow::anyhow!("QUIC client build failed: {}", e))?;
    let client = unison::ProtocolClient::new(transport);
    client
        .connect(addr)
        .await
        .map_err(|e| anyhow::anyhow!("QUIC connect {} 失敗: {}", addr, e))?;
    Ok(client)
}

pub fn daemon_lanes_snapshot_blocking(daemon_port: u16) -> Result<serde_json::Value> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let addr = format!("[::1]:{}", daemon_port);
    let rt = tokio::runtime::Runtime::new()
        .map_err(|e| anyhow::anyhow!("tokio runtime build failed: {}", e))?;
    rt.block_on(async {
        let work = async {
            // client は channel を生かすため ask 完了まで保持する。
            let client = connect_daemon(&addr).await?;
            let channel = client
                .open_channel("daemon-repo")
                .await
                .map_err(|e| anyhow::anyhow!("open daemon-repo channel 失敗: {}", e))?;
            let resp: serde_json::Value = channel
                .request::<serde_json::Value, serde_json::Value>(
                    "list_all_lanes",
                    &serde_json::json!({}),
                )
                .await
                .map_err(|e| anyhow::anyhow!("daemon-repo list_all_lanes 失敗: {}", e))?;
            if let Some(err) = resp.get("error").and_then(|v| v.as_str()) {
                bail!("daemon-repo error (list_all_lanes): {}", err);
            }
            Ok::<serde_json::Value, anyhow::Error>(resp)
        };
        match tokio::time::timeout(std::time::Duration::from_secs(10), work).await {
            Ok(result) => result,
            Err(_) => bail!(
                "Daemon ({}) daemon-repo.list_all_lanes が 10 秒以内に応答しませんでした",
                addr
            ),
        }
    })
}

/// 同期版 (CLI 用入口)。 専用 runtime で `daemon_repo_request` を block_on する。
/// async context (flow.rs 等) からは runtime 内 runtime で panic するので `daemon_repo_request`
/// を直接 await すること。
pub fn daemon_repo_request_blocking(
    daemon_port: u16,
    repo_path: &str,
    method: &str,
    payload: serde_json::Value,
) -> Result<serde_json::Value> {
    let rt = tokio::runtime::Runtime::new()
        .map_err(|e| anyhow::anyhow!("tokio runtime build failed: {}", e))?;
    rt.block_on(daemon_repo_request(daemon_port, repo_path, method, payload))
}

pub fn resolve_repo_path_from_target(target: Option<&str>, config: &Config) -> Result<String> {
    Ok(match resolve::resolve_target(target, config)? {
        ResolvedTarget::Running { repo_dir, .. } => repo_dir,
        ResolvedTarget::Configured { path, .. } => path,
        ResolvedTarget::Cwd { path } => path,
    })
}
