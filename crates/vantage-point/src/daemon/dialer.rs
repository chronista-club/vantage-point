use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::Value;
use unison::network::RaceCfg;

use super::hub_client::NodeEntry;

pub fn direct_enabled() -> bool {
    match std::env::var("VP_FEDERATION_DIRECT") {
        Ok(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off"
        ),
        Err(_) => true,
    }
}

pub fn parse_endpoints(endpoints: &[String]) -> Vec<SocketAddr> {
    endpoints
        .iter()
        .filter_map(|s| match s.parse::<SocketAddr>() {
            Ok(a) => Some(a),
            Err(e) => {
                tracing::warn!("direct endpoint を無視（parse 不能）: {s:?} — {e}");
                None
            }
        })
        .collect()
}

/// `overall_deadline` を短く抑えるのが要 — 全候補が firewall drop でも relay floor への追加遅延がこの値で有界になる。
fn federation_race_cfg() -> RaceCfg {
    RaceCfg {
        stagger: Duration::from_millis(250),
        relay_handicap: Duration::from_millis(500),
        overall_deadline: Duration::from_millis(1500),
    }
}

/// caller は使用後 `disconnect()` を必ず呼ぶ（drop 任せだと quinn の UDP socket が解放されない）。
pub async fn dial_direct(entry: &NodeEntry) -> Result<unison::ProtocolClient> {
    let addrs = parse_endpoints(&entry.endpoints);
    if addrs.is_empty() {
        anyhow::bail!("direct 候補なし（endpoints が空 / 全 entry parse 不能）");
    }
    // 全候補 loopback なら SkipVerification。非 loopback は System で、dev cert だと fast-fail して caller が relay へ落とす。
    let all_loopback = addrs.iter().all(|a| a.ip().is_loopback());
    let trust = if all_loopback {
        unison::network::TrustAnchors::SkipVerification
    } else {
        unison::network::TrustAnchors::System
    };
    let transport = unison::network::quic::QuicClient::builder()
        .trust_anchors(trust)
        .build()
        .context("QUIC client build 失敗")?;
    let client = unison::ProtocolClient::new(transport);
    client
        .connect_race(addrs, &entry.node_id, federation_race_cfg())
        .await
        .with_context(|| {
            format!(
                "direct 全滅（node_id={}, endpoints={:?}）",
                entry.node_id, entry.endpoints
            )
        })?;
    Ok(client)
}

/// 業務 request の発行前と発行後を区別する。NetworkError の種類では送信済みか分からない。
#[derive(Debug, thiserror::Error)]
pub enum DirectSendError {
    #[error("{0:#}")]
    BeforeSend(#[source] anyhow::Error),
    #[error("{0:#}")]
    AfterSend(#[source] anyhow::Error),
}

/// `request` を呼んだ後の失敗は成否不明なので、relay で送り直さない（error envelope の拒否も同様）。
pub async fn wire_send_direct(entry: &NodeEntry, envelope: &Value) -> Result<(), DirectSendError> {
    let client = dial_direct(entry)
        .await
        .map_err(DirectSendError::BeforeSend)?;
    let result = async {
        let channel = client
            .open_channel("wire")
            .await
            .context("direct: wire channel open 失敗")
            .map_err(DirectSendError::BeforeSend)?;
        let resp: Value = channel
            .request("wire/send", envelope)
            .await
            .context("direct: wire/send request 失敗")
            .map_err(DirectSendError::AfterSend)?;
        if let Some(err) = resp.get("error") {
            return Err(DirectSendError::AfterSend(anyhow::anyhow!(
                "direct: 受信側 wire/send がエラー: {err}"
            )));
        }
        Ok(())
    }
    .await;
    let _ = client.disconnect().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_endpoints_accepts_bracketed_v6_and_skips_garbage() {
        let eps = vec![
            "[2001:db8::1]:32000".to_string(),
            "not-an-addr".to_string(),
            "[::1]:7879".to_string(),
            "".to_string(),
        ];
        let out = parse_endpoints(&eps);
        assert_eq!(out.len(), 2, "不正 entry は skip、正常 entry は保持");
        assert!(out.iter().all(|a| a.is_ipv6()));
    }

    #[test]
    fn parse_endpoints_empty_is_empty() {
        assert!(parse_endpoints(&[]).is_empty());
    }

    #[test]
    fn direct_enabled_env_semantics() {
        // env はプロセス共有なので、このテスト 1 つに集約し終了時に remove する。
        unsafe { std::env::remove_var("VP_FEDERATION_DIRECT") };
        assert!(direct_enabled(), "未設定は有効");
        for off in ["0", "false", "OFF", " off "] {
            unsafe { std::env::set_var("VP_FEDERATION_DIRECT", off) };
            assert!(!direct_enabled(), "{off:?} は無効化");
        }
        unsafe { std::env::set_var("VP_FEDERATION_DIRECT", "1") };
        assert!(direct_enabled(), "1 は有効");
        unsafe { std::env::remove_var("VP_FEDERATION_DIRECT") };
    }
}
