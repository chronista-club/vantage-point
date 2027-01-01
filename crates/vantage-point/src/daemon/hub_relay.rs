//! Hub relay の transport 層。Hub が接続ごとに検証する `node_id`（`nd_...`）だけを扱い、
//! 論理アドレスの `handle` との対応付けは受信側の [`resolve_peer_handle`] に閉じる（docs/guide/messaging.md §3.5）。

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Value, json};

use super::hub_client::{
    HubAuthState, HubClient, HubNodesCache, NodeEntry, RelayDialError, RelayInbound,
    TRANSIENT_DISCO_HANDLE,
};

/// 常駐接続が wedge した時に一時接続へ切り替えるまでの上限（どちらも payload 送信前の処理だけに使う）。
pub(crate) const RELAY_SETUP_TIMEOUT: Duration = Duration::from_secs(10);
/// 受信した `node_id` を cache から引けない時の、その場の discover の上限。
const PEER_LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);
/// QUIC の close は未送達のデータを捨てるので、一時接続は送信後この時間だけ残してから閉じる。
const TRANSIENT_LINGER: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub(crate) struct RegisteredHubSession {
    addr: String,
    pub(crate) node_id: String,
    pub(crate) client: Arc<HubClient>,
}

/// `run_hub_federation` が Register 済みの接続を、relay の送り手と共有する。
#[derive(Clone, Default)]
pub struct HubRelaySession(Arc<RwLock<Option<RegisteredHubSession>>>);

impl HubRelaySession {
    pub fn new() -> Self {
        Self::default()
    }

    /// 返した guard が生きている間だけ共有する。
    #[must_use]
    pub(crate) fn publish(
        &self,
        addr: &str,
        node_id: &str,
        client: Arc<HubClient>,
    ) -> HubRelaySessionGuard {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = Some(RegisteredHubSession {
            addr: addr.to_string(),
            node_id: node_id.to_string(),
            client: client.clone(),
        });
        HubRelaySessionGuard {
            session: self.clone(),
            client,
        }
    }

    #[cfg(test)]
    pub(crate) fn shares_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub(crate) async fn current(&self) -> Option<RegisteredHubSession> {
        let session = self.0.read().unwrap_or_else(|e| e.into_inner()).clone()?;
        session.client.is_connected().await.then_some(session)
    }

    /// 別の Hub への誤送信を防ぐため、接続先が一致する時だけ返す。
    async fn current_for(&self, addr: &str) -> Option<RegisteredHubSession> {
        self.current().await.filter(|s| s.addr == addr)
    }
}

pub(crate) struct HubRelaySessionGuard {
    session: HubRelaySession,
    client: Arc<HubClient>,
}

impl Drop for HubRelaySessionGuard {
    fn drop(&mut self) {
        let mut slot = self.session.0.write().unwrap_or_else(|e| e.into_inner());
        if slot
            .as_ref()
            .is_some_and(|s| Arc::ptr_eq(&s.client, &self.client))
        {
            *slot = None;
        }
    }
}

/// relay の送信に使う Hub と、あれば共有中の常駐接続。
#[derive(Clone, Copy)]
pub struct HubRoute<'a> {
    pub addr: &'a str,
    pub session: Option<&'a HubRelaySession>,
}

impl<'a> HubRoute<'a> {
    pub fn shared(addr: &'a str, session: &'a HubRelaySession) -> Self {
        Self {
            addr,
            session: Some(session),
        }
    }

    /// 常駐接続を持たない単発の呼び出し用。
    pub fn detached(addr: &'a str) -> Self {
        Self {
            addr,
            session: None,
        }
    }
}

/// 一時 node を 1 つだけ登録できる短命の接続。drop で登録と接続を回収する（どちらも自然には消えない:
/// Hub は切断後も登録の行を残し、club-unison の background task は `HubClient` の drop 後も接続を握る）。
pub(crate) struct TransientHub {
    client: Arc<HubClient>,
    node_id: std::sync::OnceLock<String>,
}

impl TransientHub {
    pub(crate) fn new(client: HubClient) -> Self {
        Self {
            client: Arc::new(client),
            node_id: std::sync::OnceLock::new(),
        }
    }

    pub(crate) fn client(&self) -> &HubClient {
        &self.client
    }

    /// 一覧ノイズにならないよう、旧 peer の `available_nodes` も除外する handle で登録する。
    pub(crate) async fn register(&self, prefix: &str, name: &str) -> Result<String> {
        // 応答前に破棄されても回収できるよう、要求より先に控える。
        let node_id = self
            .node_id
            .get_or_init(|| format!("{prefix}-{}", uuid::Uuid::new_v4().simple()));
        self.client
            .register(node_id, &[], TRANSIENT_DISCO_HANDLE, name)
            .await
            .context("一時 register に失敗")?;
        Ok(node_id.clone())
    }
}

impl Drop for TransientHub {
    fn drop(&mut self) {
        let client = self.client.clone();
        let node_id = self.node_id.take();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                tokio::time::sleep(TRANSIENT_LINGER).await;
                if let Some(node_id) = node_id {
                    let removed = client.unregister(&node_id);
                    match tokio::time::timeout(RELAY_SETUP_TIMEOUT, removed).await {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => tracing::warn!("一時 node {node_id} の登録が残る: {e:#}"),
                        Err(_) => tracing::warn!("一時 node {node_id} の登録が残る: timeout"),
                    }
                }
                client.disconnect().await;
            });
        }
    }
}

/// payload を送り始めた後の失敗は相手に届いた可能性があるので、`AfterSend` は絶対に再送しない。
#[derive(Debug, thiserror::Error)]
pub(crate) enum RelaySendError {
    #[error("{0:#}")]
    Offline(#[source] anyhow::Error),
    #[error("{0:#}")]
    BeforeSend(#[source] anyhow::Error),
    #[error("{0:#}")]
    AfterSend(#[source] anyhow::Error),
}

impl RelaySendError {
    pub(crate) fn into_inner(self) -> anyhow::Error {
        match self {
            Self::Offline(e) | Self::BeforeSend(e) | Self::AfterSend(e) => e,
        }
    }
}

/// `from_node` は `client` と同じ接続で Register 済みの `node_id` でなければ Hub に拒否される。
pub(crate) async fn relay_send_on(
    client: &HubClient,
    target_node: &str,
    from_node: &str,
    envelope: &Value,
) -> Result<(), RelaySendError> {
    let dial = client
        .dial_relay(target_node, from_node)
        .await
        .map_err(|e| {
            let offline = e
                .downcast_ref::<RelayDialError>()
                .is_some_and(|e| matches!(e, RelayDialError::Offline(_)));
            // Hub は所有者の無い Register を検証済みにしないので、匿名では必ず拒否される。
            let hint = match client.auth_state() {
                HubAuthState::Anonymous => "、Hub に匿名で接続中 — `vp auth login` が必要",
                _ => "",
            };
            let e = e.context(format!("relay 確立に失敗（to={target_node}{hint}）"));
            if offline {
                RelaySendError::Offline(e)
            } else {
                RelaySendError::BeforeSend(e)
            }
        })?;
    dial.send(envelope)
        .await
        .context("relay envelope 送信に失敗")
        .map_err(RelaySendError::AfterSend)
}

pub(crate) enum RelayLink {
    Resident(RegisteredHubSession),
    Transient(TransientHub),
}

impl RelayLink {
    pub(crate) async fn open(route: HubRoute<'_>) -> Result<Self> {
        if let Some(session) = route.session
            && let Some(live) = session.current_for(route.addr).await
        {
            return Ok(Self::Resident(live));
        }
        Self::transient(route.addr).await
    }

    async fn transient(addr: &str) -> Result<Self> {
        let client = HubClient::connect(addr, 3)
            .await
            .context("hub 接続に失敗")?;
        Ok(Self::Transient(TransientHub::new(client)))
    }

    fn client(&self) -> &HubClient {
        match self {
            Self::Resident(session) => &session.client,
            Self::Transient(hub) => hub.client(),
        }
    }

    /// 常駐接続で一覧を取れなければ一時接続へ張り替える（まだ何も送っていないので安全）。
    pub(crate) async fn discover(&mut self, addr: &str) -> Result<Vec<NodeEntry>> {
        if let Self::Resident(session) = self {
            match tokio::time::timeout(RELAY_SETUP_TIMEOUT, session.client.discover()).await {
                Ok(Ok(nodes)) => return Ok(nodes),
                Ok(Err(e)) => tracing::warn!("常駐 hub 接続の discover 失敗 → 一時接続へ: {e:#}"),
                Err(_) => tracing::warn!("常駐 hub 接続の discover timeout → 一時接続へ"),
            }
            *self = Self::transient(addr).await?;
        }
        self.client().discover().await.context("discover に失敗")
    }

    async fn send_once(&self, target_node: &str, envelope: &Value) -> Result<(), RelaySendError> {
        let hub = match self {
            Self::Resident(session) => {
                return relay_send_on(&session.client, target_node, &session.node_id, envelope)
                    .await;
            }
            Self::Transient(hub) => hub,
        };
        let node_id = hub
            .register("nd_relay", "VP relay (transient)")
            .await
            .map_err(RelaySendError::BeforeSend)?;
        relay_send_on(hub.client(), target_node, &node_id, envelope).await
    }

    pub(crate) async fn send(self, addr: &str, target_node: &str, envelope: &Value) -> Result<()> {
        match self.send_once(target_node, envelope).await {
            Err(RelaySendError::BeforeSend(e)) if matches!(self, Self::Resident(_)) => {
                tracing::warn!("常駐 hub 接続での relay 確立に失敗 → 一時接続で送る: {e:#}");
                let link = Self::transient(addr).await?;
                link.send_once(target_node, envelope).await
            }
            sent => sent,
        }
        .map_err(RelaySendError::into_inner)
    }
}

/// Hub が検証した `node_id` から論理 `handle` を引く。一時ノードと未知のノードは `None`。
pub(crate) async fn resolve_peer_handle(
    node_id: &str,
    nodes: &HubNodesCache,
    session: &HubRelaySession,
) -> Option<String> {
    let handle_in = |list: Vec<NodeEntry>| {
        list.into_iter()
            .find(|n| n.node_id == node_id)
            .map(|n| n.handle)
    };
    let handle = match handle_in(nodes.get()) {
        Some(handle) => handle,
        None => {
            let live = session.current().await?;
            let list = tokio::time::timeout(PEER_LOOKUP_TIMEOUT, live.client.discover())
                .await
                .ok()?
                .ok()?;
            handle_in(list)?
        }
    };
    (!handle.trim().is_empty() && handle != TRANSIENT_DISCO_HANDLE).then_some(handle)
}

type LaneRegistry = Arc<tokio::sync::RwLock<HashMap<String, Vec<crate::repo::lane::LaneInfo>>>>;

/// 常駐接続に届いた relay の受け口（`lanes-query` への応答と wire の配送）。
#[derive(Clone)]
pub(crate) struct RelayReceiver {
    pub store: Option<crate::capability::WiremsgStore>,
    pub notifier: crate::capability::WireNotifier,
    pub delivery_notify: Arc<tokio::sync::Notify>,
    pub lane_registry: LaneRegistry,
    pub hub_addr: String,
    pub session: HubRelaySession,
    pub nodes: HubNodesCache,
}

impl RelayReceiver {
    pub(crate) async fn handle(self, inbound: RelayInbound) {
        if inbound.payload.get("kind").and_then(Value::as_str) == Some("lanes-query") {
            self.reply_lanes(&inbound.payload).await;
            return;
        }
        let Some(store) = &self.store else {
            tracing::warn!(
                from = %inbound.from,
                "federation relay 受信したが wire store 不在（db なし）— drop"
            );
            return;
        };
        match super::wire_ops::dispatch_relay(
            store,
            &self.notifier,
            &self.delivery_notify,
            &inbound,
            &self.nodes,
            &self.session,
        )
        .await
        {
            Ok(_) => tracing::info!(
                from = %inbound.from,
                "federation relay → VP wire 配送成功"
            ),
            Err(e) => tracing::warn!(
                from = %inbound.from,
                "federation relay → VP wire 配送失敗: {}", e
            ),
        }
    }

    async fn reply_lanes(&self, query: &Value) {
        let Some(reply_to) = query.get("reply_to").and_then(Value::as_str) else {
            tracing::warn!("lanes-query に reply_to が無い — drop");
            return;
        };
        // 未認証の相手にも返り得るので {address, kind, name, state} の allow-list に絞る。
        let lanes: Vec<Value> = {
            let reg = self.lane_registry.read().await;
            reg.values()
                .flatten()
                .filter_map(|l| serde_json::to_value(l).ok())
                .map(|v| {
                    json!({
                        "address": v.get("address"),
                        "kind": v.get("kind"),
                        "name": v.get("name"),
                        "state": v.get("state"),
                    })
                })
                .collect()
        };
        let n = lanes.len();
        let reply = json!({
            "kind": "lanes-reply",
            "request_id": query.get("request_id").cloned().unwrap_or(Value::Null),
            "lanes": lanes,
        });
        let route = HubRoute::shared(&self.hub_addr, &self.session);
        match super::hub_client::relay_send_to_node(route, reply_to, &reply).await {
            Ok(()) => tracing::info!("lanes-query に応答: {n} lanes → {reply_to}"),
            Err(e) => tracing::warn!("lanes-reply 返信に失敗（to={reply_to}）: {e:#}"),
        }
    }
}

#[cfg(test)]
#[path = "hub_relay_tests.rs"]
mod tests;
