//! daemon の HTTP `/api/health` probe。Unison 層が wedge しても診断できるよう意図的に HTTP のまま置く。
//! 既定は IPv4 loopback — `[::1]` は WSL2 → Windows の localhost 転送を通らない。

use anyhow::Result;

use crate::daemon::default_daemon_port;
use crate::daemon_wire::DaemonHealthInfo;

fn default_base_url() -> String {
    std::env::var("VP_DAEMON_URL")
        .unwrap_or_else(|_| format!("http://127.0.0.1:{}", default_daemon_port()))
}

pub struct HealthProbe {
    base_url: String,
    client: reqwest::Client,
}

impl HealthProbe {
    pub fn with_base_url(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(10))
                .build()
                .expect("reqwest client"),
        }
    }

    pub async fn daemon_health(&self) -> Result<DaemonHealthInfo> {
        let url = format!("{}/api/health", self.base_url);
        // 別サーバが非 200 / 空 `{}` を返しても成功扱いにしない（DaemonHealthInfo は全 field が default 付きで、
        // loopback :32000 を横取りした別プロセスの応答を「daemon 生存」と誤認するため）。
        let info: DaemonHealthInfo = self
            .client
            .get(&url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        if info.status.is_empty() {
            anyhow::bail!("{url}: daemon の health 応答ではない（status が空）");
        }
        Ok(info)
    }
}

impl Default for HealthProbe {
    fn default() -> Self {
        Self::with_base_url(default_base_url())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// 1 回だけ固定応答を返す最小 HTTP サーバ。base URL を返す。
    async fn serve_once(status_line: &'static str, body: &'static str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::runtime::Handle::current().spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn ok_response_with_status_is_accepted() {
        let url = serve_once("200 OK", r#"{"status":"ok","version":"1.2.3"}"#).await;
        let info = HealthProbe::with_base_url(url)
            .daemon_health()
            .await
            .unwrap();
        assert_eq!(info.status, "ok");
        assert_eq!(info.version, "1.2.3");
    }

    #[tokio::test]
    async fn non_200_response_is_an_error() {
        let url = serve_once("503 Service Unavailable", r#"{"status":"ok"}"#).await;
        assert!(
            HealthProbe::with_base_url(url)
                .daemon_health()
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn empty_json_object_is_an_error() {
        let url = serve_once("200 OK", "{}").await;
        assert!(
            HealthProbe::with_base_url(url)
                .daemon_health()
                .await
                .is_err()
        );
    }
}
