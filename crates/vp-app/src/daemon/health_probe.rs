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
        let info: DaemonHealthInfo = self.client.get(&url).send().await?.json().await?;
        Ok(info)
    }
}

impl Default for HealthProbe {
    fn default() -> Self {
        Self::with_base_url(default_base_url())
    }
}
