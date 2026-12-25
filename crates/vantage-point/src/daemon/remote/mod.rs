//! LAN / Tailscale 越しの client を受ける Remote World listener（docs/design/103-remote-world-auth.md）。

pub(crate) mod auth;
pub(crate) mod pairing;
mod private_file;
pub(crate) mod tls;

use std::net::IpAddr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result};
use unison::ServerHandle;
use unison::network::context::ConnectionContext;
use unison::network::{
    AUTH_CHANNEL_NAME, MessageType, Principal, ProtocolServer, UnisonChannel, UnisonStream,
};

use self::auth::{HttpJwksProvider, RemotePrincipal, RemoteVerifier};
use self::tls::RemoteTls;
use super::server::DaemonState;

const PORT_ENV: &str = "VP_REMOTE_PORT";
/// 断る理由を返すために、未認証の相手の最初の request を待つ上限。
const REFUSAL_WAIT: Duration = Duration::from_secs(5);

/// 実際に待ち受けている値。CLI は自分の env から推測せず、これを daemon から受け取って表示する。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RemoteInfo {
    pub port: u16,
    pub cert_sha256: String,
}

pub(crate) type RemoteInfoCell = Arc<OnceLock<RemoteInfo>>;

fn resolve_port(local_port: u16, override_value: Option<&str>) -> Result<u16> {
    let port = match override_value.map(str::trim).filter(|v| !v.is_empty()) {
        Some(value) => value
            .parse()
            .with_context(|| format!("{PORT_ENV}={value:?} は port 番号ではありません"))?,
        None => local_port
            .checked_add(1)
            .context("local port + 1 が範囲外です")?,
    };
    anyhow::ensure!(
        port != 0 && port != local_port,
        "Remote port {port} は使えません（local port {local_port} と別の値が必要）"
    );
    Ok(port)
}

pub(crate) fn remote_port(local_port: u16) -> Result<u16> {
    resolve_port(local_port, std::env::var(PORT_ENV).ok().as_deref())
}

/// 待ち受け中の listener。落とすと止まる。
pub(crate) struct RemoteListener {
    pub(crate) info: RemoteInfo,
    handles: Vec<ServerHandle>,
}

impl RemoteListener {
    pub(crate) async fn shutdown(self) {
        for handle in self.handles {
            if let Err(e) = handle.shutdown().await {
                tracing::warn!("Remote listener の停止に失敗: {e}");
            }
        }
    }
}

/// 起動できなくても daemon は止めない（ローカル面は無関係に動く）。失敗時は待ち受けず `None`。
pub(crate) async fn start(state: &Arc<DaemonState>, local_port: u16) -> Option<RemoteListener> {
    let started = async {
        let dir = vp_paths::vp_state_dir();
        let port = remote_port(local_port)?;
        let tls = tls::load_or_create(&dir)?;
        let verifier = RemoteVerifier::new(
            Arc::new(auth::local_owner_sub),
            Arc::new(HttpJwksProvider::new()?),
            pairing::path(&dir),
        );
        listen(state, &format!("[::]:{port}"), &tls, verifier).await
    }
    .await;
    match started {
        Ok(listener) => {
            tracing::info!(
                "Remote World listener 起動: port={} cert_sha256={}",
                listener.info.port,
                listener.info.cert_sha256
            );
            let _ = state.remote.set(listener.info.clone());
            Some(listener)
        }
        Err(e) => {
            tracing::error!("Remote World listener を起動できません（ローカル面は継続）: {e:#}");
            None
        }
    }
}

async fn listen(
    state: &Arc<DaemonState>,
    addr: &str,
    tls: &RemoteTls,
    verifier: RemoteVerifier,
) -> Result<RemoteListener> {
    let server = Arc::new(gated_server(state, Arc::new(verifier)).await?);
    let main = server
        .clone()
        .listener(addr)
        .cert(tls.cert_source())
        .spawn()
        .await?;
    let port = main.local_addr().port();
    #[allow(unused_mut)]
    let mut handles = vec![main];
    // Windows の `[::]` は IPv6 専用なので、IPv4 の LAN / Tailscale 用にもう 1 本要る。
    #[cfg(windows)]
    handles.push(
        server
            .listener(&format!("0.0.0.0:{port}"))
            .cert(tls.cert_source())
            .spawn()
            .await?,
    );
    Ok(RemoteListener {
        info: RemoteInfo {
            port,
            cert_sha256: tls.cert_sha256.clone(),
        },
        handles,
    })
}

/// `enable_auth` は principal を立てるだけでチャネルを塞がない。そこで業務チャネルは公開しない server に
/// 登録し、gate で包んだものだけを写す。写し忘れたチャネルは漏れるのではなく Remote に存在しない。
async fn gated_server(
    state: &Arc<DaemonState>,
    verifier: Arc<RemoteVerifier>,
) -> Result<ProtocolServer> {
    let inner = ProtocolServer::new();
    inner
        .enable_discovery(include_str!("../../../schema/vp-daemon.kdl"))
        .await?;
    super::server::register_daemon_channels(&inner, state).await;

    let remote =
        ProtocolServer::with_identity("vp-daemon", env!("CARGO_PKG_VERSION"), "vantage-point");
    for channel in inner.build_identity().await.channels {
        anyhow::ensure!(
            channel.name != AUTH_CHANNEL_NAME,
            "業務チャネルが {AUTH_CHANNEL_NAME} を名乗っています"
        );
        let Some(handler) = inner.get_channel_handler(&channel.name).await else {
            continue;
        };
        let verifier = Arc::clone(&verifier);
        let name = channel.name.clone();
        remote
            .register_channel(&channel.name, move |ctx, stream| {
                let handler = Arc::clone(&handler);
                let verifier = Arc::clone(&verifier);
                let name = name.clone();
                async move {
                    if is_authorized(&ctx, &verifier).await {
                        return handler(ctx, stream).await;
                    }
                    tracing::warn!(
                        "Remote: 未認証の {name} を拒否 (peer={:?})",
                        ctx.remote_address().await
                    );
                    refuse(stream).await;
                    Ok(())
                }
            })
            .await;
    }

    remote
        .enable_auth(move |credential: Vec<u8>| {
            let verifier = Arc::clone(&verifier);
            async move {
                let principal = verifier.verify(&credential).await?;
                Some(Arc::new(principal) as Principal)
            }
        })
        .await;
    Ok(remote)
}

async fn is_authorized(ctx: &ConnectionContext, verifier: &RemoteVerifier) -> bool {
    ctx.principal()
        .await
        .and_then(|p| p.downcast::<RemotePrincipal>().ok())
        .is_some_and(|p| verifier.is_current(&p))
}

/// library は handler より先に open_ack を返すので、open の時点では断れない。最初の request に理由を返して閉じる。
async fn refuse(stream: UnisonStream) {
    let channel = UnisonChannel::new(stream);
    if let Ok(Ok(msg)) = tokio::time::timeout(REFUSAL_WAIT, channel.recv()).await
        && msg.msg_type == MessageType::Request
    {
        let _ = super::server::send_refusal(&channel, msg.id, &msg.method, "unauthenticated").await;
    }
}

/// 端末に表示する接続先。Hub には載せない（LAN / Tailscale の番地を公開しない）。
pub(crate) fn local_endpoints(port: u16) -> Vec<String> {
    let addrs = match if_addrs::get_if_addrs() {
        Ok(interfaces) => interfaces.iter().map(|i| i.ip()).collect(),
        Err(e) => {
            tracing::warn!("network interface を列挙できません: {e}");
            Vec::new()
        }
    };
    let mut endpoints = reachable_ipv4(addrs)
        .into_iter()
        .map(|ip| format!("{ip}:{port}"))
        .collect::<Vec<_>>();
    endpoints.extend(crate::node::endpoint::local_ipv6_endpoint(port));
    endpoints
}

/// LAN を先、Tailscale（100.64.0.0/10）を後に並べる。
fn reachable_ipv4(addrs: Vec<IpAddr>) -> Vec<std::net::Ipv4Addr> {
    let mut v4: Vec<_> = addrs
        .into_iter()
        .filter_map(|ip| match ip {
            IpAddr::V4(v4) => Some(v4),
            IpAddr::V6(_) => None,
        })
        .filter(|ip| !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified())
        .collect();
    v4.sort_by_key(|ip| {
        let [a, b, ..] = ip.octets();
        (a == 100 && (64..128).contains(&b), *ip)
    });
    v4.dedup();
    v4
}

#[cfg(test)]
mod tests;
