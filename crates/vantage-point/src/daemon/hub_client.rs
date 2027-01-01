//! rustls の CryptoProvider は VP 既存経路（aws_lc_rs）で install 済みなので、ここでは install しない。

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use unison::ProtocolClient;
use unison::network::channel::UnisonChannel;
use unison::network::{ClientConnectionEvent, ClientConnectionEventReceiver, NetworkError};

use super::hub_relay::{
    HubRelaySession, HubRoute, RELAY_SETUP_TIMEOUT, RelayLink, TransientHub, relay_send_on,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HubFederationState {
    Disabled,
    Connecting,
    Connected,
    Disconnected,
}

impl HubFederationState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Connecting => "connecting",
            Self::Connected => "connected",
            Self::Disconnected => "disconnected",
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Connecting,
            2 => Self::Connected,
            3 => Self::Disconnected,
            _ => Self::Disabled,
        }
    }

    fn to_u8(self) -> u8 {
        match self {
            Self::Disabled => 0,
            Self::Connecting => 1,
            Self::Connected => 2,
            Self::Disconnected => 3,
        }
    }
}

#[derive(Clone, Default)]
pub struct HubFederationStatus(Arc<AtomicU8>);

impl HubFederationStatus {
    pub fn new() -> Self {
        Self(Arc::new(AtomicU8::new(
            HubFederationState::Disabled.to_u8(),
        )))
    }

    pub fn set(&self, state: HubFederationState) {
        self.0.store(state.to_u8(), Ordering::Relaxed);
    }

    pub fn get(&self) -> HubFederationState {
        HubFederationState::from_u8(self.0.load(Ordering::Relaxed))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HubAuthState {
    Unknown,
    Credentialed,
    Anonymous,
}

impl HubAuthState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "",
            Self::Credentialed => "credentialed",
            Self::Anonymous => "anonymous",
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Credentialed,
            2 => Self::Anonymous,
            _ => Self::Unknown,
        }
    }

    fn to_u8(self) -> u8 {
        match self {
            Self::Unknown => 0,
            Self::Credentialed => 1,
            Self::Anonymous => 2,
        }
    }
}

#[derive(Clone, Default)]
pub struct HubAuthStatus(Arc<AtomicU8>);

impl HubAuthStatus {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, state: HubAuthState) {
        self.0.store(state.to_u8(), Ordering::Relaxed);
    }

    pub fn get(&self) -> HubAuthState {
        HubAuthState::from_u8(self.0.load(Ordering::Relaxed))
    }
}

/// `notify_one` は待ち手不在でも permit を 1 つ積むので、ループが connect 処理中でも要求は失われない。
static HUB_RECONNECT_REQUEST: tokio::sync::Notify = tokio::sync::Notify::const_new();

pub fn request_hub_reconnect() {
    HUB_RECONNECT_REQUEST.notify_one();
}

/// 読み書きとも await を跨がない短い critical section なので `std::sync::RwLock` で足りる。
#[derive(Clone, Default)]
pub struct HubNodesCache(Arc<std::sync::RwLock<Vec<NodeEntry>>>);

impl HubNodesCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, nodes: Vec<NodeEntry>) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = nodes;
    }

    pub fn clear(&self) {
        self.set(Vec::new());
    }

    pub fn get(&self) -> Vec<NodeEntry> {
        self.0.read().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

pub const HUB_ADDR_ENV: &str = "CHRONISTA_HUB_ADDR";

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct NodeEntry {
    #[serde(default)]
    pub node_id: String,
    #[serde(default)]
    pub endpoints: Vec<String>,
    pub handle: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub registered_at: String,
    #[serde(default)]
    pub connected: bool,
    #[serde(
        default,
        alias = "organization",
        skip_serializing_if = "String::is_empty"
    )]
    pub org: String,
    #[serde(
        default,
        alias = "room",
        alias = "location",
        skip_serializing_if = "String::is_empty"
    )]
    pub place: String,
    /// Register 応答の所有者（`vp auth login` した本人の `usr_`）。Room 返信 bridge が「誰の発言を通すか」に使う。
    /// 未認証の Register では Hub が `null` を返すので Option（`String` + default は null を読めない）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

/// env > config.kdl。launchd 起動の daemon は shell env を持たないので、常設は config 側で ON にする。
pub fn hub_addr() -> Option<String> {
    let env_val = std::env::var(HUB_ADDR_ENV).ok();
    let config_val = crate::config::Config::load().ok().and_then(|c| c.hub_addr);
    resolve_hub_addr(env_val, config_val)
}

fn resolve_hub_addr(env_val: Option<String>, config_val: Option<String>) -> Option<String> {
    let clean = |v: Option<String>| v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    clean(env_val).or_else(|| clean(config_val))
}

/// connect 経路の refresh と常駐ループの proactive 再接続は必ず同じ値を使う。別値だと再接続しても
/// token が skew 外で refresh されず、同じ deadline で即再接続する storm になる。
const HUB_REFRESH_SKEW_SECS: u64 = 30 * 60;

/// 既に skew 内なら `None` を返し、「再接続 → refresh 失敗 → 即再々接続」の storm を防ぐ。
fn proactive_reconnect_delay(
    expires_at: Option<u64>,
    now: u64,
    skew_secs: u64,
) -> Option<Duration> {
    let deadline = expires_at?.checked_sub(skew_secs)?;
    let remaining = deadline.checked_sub(now)?;
    (remaining > 0).then(|| Duration::from_secs(remaining))
}

/// 一時的な refresh 失敗（スリープ復帰直後のオフライン等）で匿名に降格した接続を、自動で Credentialed に戻す周期。
/// 匿名のままが続くなら倍々に広げ、hub 側が token を拒む状態でも再接続を打ち続けない。
const ANONYMOUS_AUTH_RETRY: Duration = Duration::from_secs(60);
const ANONYMOUS_AUTH_RETRY_MAX: Duration = Duration::from_secs(15 * 60);

/// refresh_token が無い（未ログイン / 恒久失効）なら巻き直せないので `None`（再接続ループを起こさない）。
fn anonymous_auth_retry_delay(
    auth: HubAuthState,
    has_refresh_token: bool,
    streak: u32,
) -> Option<Duration> {
    if auth != HubAuthState::Anonymous || !has_refresh_token {
        return None;
    }
    let factor = 1u32.checked_shl(streak).unwrap_or(u32::MAX);
    Some(
        ANONYMOUS_AUTH_RETRY
            .checked_mul(factor)
            .map_or(ANONYMOUS_AUTH_RETRY_MAX, |d| {
                d.min(ANONYMOUS_AUTH_RETRY_MAX)
            }),
    )
}

fn hub_credential_has_refresh_token() -> bool {
    crate::commands::auth::read_credentials_for(crate::commands::auth::DEFAULT_AUDIENCE)
        .ok()
        .flatten()
        .is_some_and(|c| c.has_refresh_token())
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn hub_credential_expires_at() -> Option<u64> {
    // credential は audience ごと。hub の token の期限だけを見る。
    crate::commands::auth::read_credentials_for(crate::commands::auth::DEFAULT_AUDIENCE)
        .ok()
        .flatten()
        .and_then(|c| c.expires_at)
}

async fn sleep_until_optional(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(t) => tokio::time::sleep_until(t).await,
        None => std::future::pending::<()>().await,
    }
}

async fn hub_credential() -> Option<Vec<u8>> {
    match crate::commands::auth::credentials_refreshed_if_needed(
        crate::commands::auth::DEFAULT_AUDIENCE,
        HUB_REFRESH_SKEW_SECS,
    )
    .await
    {
        Ok(crate::commands::auth::CredentialState::Valid(creds)) => {
            credential_from_creds(Some(creds))
        }
        // 失効 token を提示すると毎接続で拒否 → 降格の 2 手を踏むので、最初から匿名で繋ぐ。
        // 復帰は run_hub_federation の匿名リトライ（anonymous_auth_retry_delay）が担う。
        Ok(crate::commands::auth::CredentialState::RefreshDeferred) => {
            tracing::warn!(
                "hub credential が失効していて今は巻き直せません（refresh の一時的な失敗）— \
                 匿名で接続し、後で自動的に再試行します"
            );
            None
        }
        Ok(crate::commands::auth::CredentialState::ExpiredUnrecoverable) => {
            tracing::warn!(
                "hub credential が失効していて巻き直せません（refresh_token 不在 / 失効）— \
                 匿名で接続します。`vp auth login` で再ログインしてください"
            );
            None
        }
        Ok(crate::commands::auth::CredentialState::Absent) => None,
        Err(e) => {
            tracing::debug!(
                "hub credential 読み込み失敗（credential なしで接続）: {}",
                e
            );
            None
        }
    }
}

/// hub の auth 拒否は protocol error でなく通常 Response の `{"error": ...}` で返るため、
/// 型変換の前にこれで判定しないと parse 失敗や空配列に化ける。
fn hub_reply_error(resp: &Value) -> Option<&str> {
    resp.get("error").and_then(Value::as_str)
}

fn credential_from_creds(creds: Option<crate::commands::auth::Credentials>) -> Option<Vec<u8>> {
    let token = creds?.access_token;
    let token = token.trim();
    if token.is_empty() {
        None
    } else {
        Some(token.as_bytes().to_vec())
    }
}

pub fn resolve_handle(override_handle: Option<&str>) -> String {
    if let Some(h) = override_handle.map(str::trim).filter(|s| !s.is_empty()) {
        return h.to_string();
    }
    hostname::get()
        .ok()
        .and_then(|s| s.into_string().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "vp-node".to_string())
}

fn is_loopback_hub(addr: &str) -> bool {
    let host = addr.rsplit_once(':').map(|(h, _)| h).unwrap_or(addr);
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
}

/// System trust は SNI↔SAN を照合するので、公開 hub は必ず hostname で dial する（生 IP 不可）。
fn hub_trust_anchors(addr: &str) -> unison::network::TrustAnchors {
    if is_loopback_hub(addr) {
        unison::network::TrustAnchors::SkipVerification
    } else {
        unison::network::TrustAnchors::System
    }
}

/// relay 受信の accept loop は `client` 生存中だけ動くので、drop すると受信が止まる。保持し続ける。
pub struct HubClient {
    client: ProtocolClient,
    ch: UnisonChannel,
    credentialed: bool,
}

impl HubClient {
    pub async fn connect(addr: &str, retries: u32) -> Result<Self> {
        let client = build_hub_client(addr)?;
        let (ch, credentialed) = connect_and_open_nodes(&client, addr, retries).await?;
        Ok(Self {
            client,
            ch,
            credentialed,
        })
    }

    /// server-initiated stream を受けるため、`relay` handler は connect 前に登録しておく必要がある。
    pub async fn connect_with_inbound<F, Fut>(addr: &str, retries: u32, on_msg: F) -> Result<Self>
    where
        F: Fn(RelayInbound) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let client = build_hub_client(addr)?;

        let on_msg = std::sync::Arc::new(on_msg);
        client
            .register_server_channel("relay", move |stream| {
                let on_msg = on_msg.clone();
                async move {
                    let from = match stream.recv_frame().await {
                        Ok(m) => m
                            .payload_as_value()
                            .ok()
                            .and_then(|v| v.get("from").and_then(Value::as_str).map(str::to_string))
                            .unwrap_or_default(),
                        Err(_) => return Ok::<(), NetworkError>(()),
                    };
                    while let Ok(msg) = stream.recv_frame().await {
                        let payload = msg.payload_as_value().unwrap_or(Value::Null);
                        on_msg(RelayInbound {
                            from: from.clone(),
                            payload,
                        })
                        .await;
                    }
                    Ok(())
                }
            })
            .await;

        let (ch, credentialed) = connect_and_open_nodes(&client, addr, retries).await?;
        Ok(Self {
            client,
            ch,
            credentialed,
        })
    }

    pub fn auth_state(&self) -> HubAuthState {
        if self.credentialed {
            HubAuthState::Credentialed
        } else {
            HubAuthState::Anonymous
        }
    }

    /// `from_node_id` は、この接続で [`Self::register`] 済みの `node_id`（Hub が接続ごとに検証する）。
    pub async fn dial_relay(&self, to_node_id: &str, from_node_id: &str) -> Result<RelayDial> {
        let ch = tokio::time::timeout(RELAY_SETUP_TIMEOUT, self.client.open_channel("relay"))
            .await
            .context("relay チャネル open が timeout")?
            .map_err(|e| anyhow::anyhow!("relay チャネル open 失敗: {}", e))?;
        let dial = RelayDial {
            ch: Arc::new(ch),
            to: to_node_id.to_string(),
        };
        dial.establish(from_node_id).await?;
        Ok(dial)
    }

    pub async fn register(
        &self,
        node_id: &str,
        endpoints: &[String],
        handle: &str,
        name: &str,
    ) -> Result<NodeEntry> {
        let resp: serde_json::Value = self
            .ch
            .request(
                "Register",
                &json!({ "node_id": node_id, "endpoints": endpoints, "handle": handle, "name": name }),
            )
            .await
            .map_err(|e| anyhow::anyhow!("nodes.Register 失敗: {}", e))?;
        if let Some(err) = hub_reply_error(&resp) {
            anyhow::bail!(
                "hub が Register を拒否しました（FEDERATION_AUTH=required 下では token 失効 / 未ログイン\
                 が主因 — `vp auth login` で再ログインを検討）: {err}"
            );
        }
        serde_json::from_value::<NodeEntry>(resp.clone())
            .with_context(|| format!("Register レスポンスのパースに失敗（応答: {resp}）"))
    }

    pub(crate) async fn unregister(&self, node_id: &str) -> Result<()> {
        let resp: serde_json::Value = self
            .ch
            .request("Unregister", &json!({ "node_id": node_id }))
            .await
            .map_err(|e| anyhow::anyhow!("nodes.Unregister 失敗: {}", e))?;
        if let Some(err) = hub_reply_error(&resp) {
            anyhow::bail!("hub が Unregister を拒否しました: {err}");
        }
        Ok(())
    }

    pub async fn discover(&self) -> Result<Vec<NodeEntry>> {
        let resp: serde_json::Value = self
            .ch
            .request("Discover", &json!({}))
            .await
            .map_err(|e| anyhow::anyhow!("nodes.Discover 失敗: {}", e))?;
        // Discover は "nodes" キー欠落を空配列に潰すので、判定しないと auth 拒否が「0 件」に化ける。
        if let Some(err) = hub_reply_error(&resp) {
            anyhow::bail!(
                "hub が Discover を拒否しました（FEDERATION_AUTH=required 下では token 失効 / 未ログイン\
                 が主因 — `vp auth login` で再ログインを検討）: {err}"
            );
        }
        let nodes = resp.get("nodes").cloned().unwrap_or_else(|| json!([]));
        serde_json::from_value(nodes).context("Discover レスポンスのパースに失敗")
    }

    /// Register と同じ接続で別 channel を開く（hub の Machine verified は接続単位なので、rooms はここから開く）。
    pub(crate) async fn open_channel(&self, name: &str) -> Result<UnisonChannel> {
        self.client
            .open_channel(name)
            .await
            .map_err(|e| anyhow::anyhow!("{name} チャネル open 失敗: {e}"))
    }

    /// club-unison は自動 reconnect しない（caller 責務）ので、この event が再接続のトリガ。
    pub fn subscribe_connection_events(&self) -> ClientConnectionEventReceiver {
        self.client.subscribe_connection_events()
    }

    pub async fn is_connected(&self) -> bool {
        self.client.is_connected().await
    }

    /// drop では接続が閉じない（club-unison の background task が接続を握る）ので、回収したい接続はこれで切る。
    pub(crate) async fn disconnect(&self) {
        if let Err(e) = self.client.disconnect().await {
            tracing::debug!("hub 切断に失敗: {e}");
        }
    }
}

fn build_hub_client(addr: &str) -> Result<ProtocolClient> {
    let transport = unison::network::quic::QuicClient::builder()
        .trust_anchors(hub_trust_anchors(addr))
        .build()
        .context("hub QUIC クライアントの作成に失敗")?;
    Ok(ProtocolClient::new(transport))
}

/// club-unison の「auth channel は他 channel より先」制約は `connect_with_credential` が内部で満たす。
async fn connect_and_open_nodes(
    client: &ProtocolClient,
    addr: &str,
    retries: u32,
) -> Result<(UnisonChannel, bool)> {
    let mut credential = hub_credential().await;
    let attempts = retries.max(1);
    let mut last_err: Option<String> = None;
    for attempt in 0..attempts {
        let connected = match &credential {
            Some(cred) => client.connect_with_credential(addr, cred).await,
            None => client.connect(addr).await,
        };
        match connected {
            Ok(_) => {
                return client
                    .open_channel("nodes")
                    .await
                    .map(|ch| (ch, credential.is_some()))
                    .map_err(|e| anyhow::anyhow!("nodes チャネル open 失敗: {}", e));
            }
            Err(e) => {
                // 失敗は原因を問わず credential なしに降格する。失敗モードが複数あり、error 文言での選別は
                // club-unison の内部文言に依存して取りこぼす。credential は次回の呼び出しで再評価される。
                if credential.take().is_some() {
                    tracing::warn!(
                        "hub への credential 付き接続に失敗 — credential なしに降格して再試行します\
                         （verifier 拒否 = token 期限切れ / audience 不一致、または hub が auth \
                         未対応の可能性。`vp auth login` での再ログインも検討）: {}",
                        e
                    );
                }
                last_err = Some(e.to_string());
                if attempt + 1 < attempts {
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                }
            }
        }
    }
    anyhow::bail!(
        "hub 接続失敗 ({} 回リトライ後): {} - {}",
        attempts,
        addr,
        last_err.unwrap_or_default()
    )
}

#[derive(Debug, Clone)]
pub struct RelayInbound {
    pub from: String,
    pub payload: Value,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RelayDialError {
    #[error("relay target offline（reconcile 対象 D3-c）: {0}")]
    Offline(String),
}

pub struct RelayDial {
    ch: Arc<UnisonChannel>,
    to: String,
}

/// `UnisonChannel` は drop しても受信 task が stream を握り続ける。閉じないと、共有中の常駐接続に送信の
/// たび stream が残り、QUIC の同時 stream 上限で送信できなくなる。送信 future が途中で破棄されても
/// 回収できるよう、明示 close でなく drop で閉じる。
impl Drop for RelayDial {
    fn drop(&mut self) {
        let ch = self.ch.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Err(e) = ch.close().await {
                    tracing::debug!("relay stream の close に失敗: {e}");
                }
            });
        }
    }
}

impl RelayDial {
    async fn establish(&self, from_node_id: &str) -> Result<()> {
        self.ch
            .send_event("open", &json!({ "to": self.to, "from": from_node_id }))
            .await
            .map_err(|e| anyhow::anyhow!("relay open 宣言の送信に失敗: {}", e))?;
        let status = tokio::time::timeout(RELAY_SETUP_TIMEOUT, self.ch.recv())
            .await
            .context("relay status 待ちが timeout")?
            .map_err(|e| anyhow::anyhow!("relay status 受信に失敗: {}", e))?;
        let v = status
            .payload_as_value()
            .map_err(|e| anyhow::anyhow!("relay status の parse に失敗: {}", e))?;
        let detail = v.get("detail").and_then(Value::as_str).unwrap_or_default();
        match v.get("status").and_then(Value::as_str) {
            Some("established") => Ok(()),
            Some("offline") => Err(RelayDialError::Offline(self.to.clone()).into()),
            other => anyhow::bail!(
                "relay 確立失敗: status={:?} detail={} to={}",
                other,
                detail,
                self.to
            ),
        }
    }

    pub async fn send(&self, payload: &Value) -> Result<()> {
        self.ch
            .send_event("data", payload)
            .await
            .map_err(|e| anyhow::anyhow!("relay data 送信に失敗 (to={}): {}", self.to, e))
    }

    pub fn target(&self) -> &str {
        &self.to
    }
}

fn entry_by_handle(nodes: &[NodeEntry], handle: &str) -> Result<NodeEntry> {
    let target = pick_latest_by_handle(nodes, handle).ok_or_else(|| {
        anyhow::anyhow!(
            "daemon '{}' が hub registry に居ない（discover {} 件）",
            handle,
            nodes.len()
        )
    })?;
    if target.node_id.is_empty() {
        anyhow::bail!(
            "daemon '{}' の node_id が空（hub が node_id を index していない）",
            handle
        );
    }
    Ok(target.clone())
}

/// registry には同一 handle の stale entry が残り得るので、先頭一致でなく registered_at 最新を選ぶ。
/// `registered_at` は ISO 8601 なので辞書順比較 = 時系列比較。
fn pick_latest_by_handle<'a>(nodes: &'a [NodeEntry], handle: &str) -> Option<&'a NodeEntry> {
    nodes
        .iter()
        .filter(|w| w.handle == handle)
        .max_by(|a, b| a.registered_at.cmp(&b.registered_at))
}

pub const TRANSIENT_DISCO_HANDLE: &str = "vp-disco";

pub fn available_nodes(nodes: Vec<NodeEntry>, own_handle: &str) -> Vec<NodeEntry> {
    let mut by_handle: std::collections::BTreeMap<String, NodeEntry> =
        std::collections::BTreeMap::new();
    for w in nodes {
        if w.handle.is_empty() || w.handle == own_handle || w.handle == TRANSIENT_DISCO_HANDLE {
            continue;
        }
        match by_handle.get(&w.handle) {
            Some(cur) if cur.registered_at >= w.registered_at => {}
            _ => {
                by_handle.insert(w.handle.clone(), w);
            }
        }
    }
    by_handle.into_values().collect()
}

pub async fn relay_send_to_node(
    route: HubRoute<'_>,
    target_node: &str,
    envelope: &Value,
) -> Result<()> {
    let link = RelayLink::open(route).await.context("relay-send")?;
    link.send(route.addr, target_node, envelope)
        .await
        .context("relay-send")
}

pub async fn federate_wire_send(
    route: HubRoute<'_>,
    target_node_handle: &str,
    envelope: &Value,
) -> Result<()> {
    let link = RelayLink::open(route).await.context("federate-send")?;
    federate_wire_send_on(
        link,
        route.addr,
        target_node_handle,
        envelope,
        super::dialer::direct_enabled(),
    )
    .await
}

async fn federate_wire_send_on(
    mut link: RelayLink,
    hub_addr: &str,
    target_node_handle: &str,
    envelope: &Value,
    direct_enabled: bool,
) -> Result<()> {
    let nodes = link.discover(hub_addr).await.context("federate-send")?;
    let entry = entry_by_handle(&nodes, target_node_handle).context("federate-send")?;
    if direct_enabled && !entry.endpoints.is_empty() {
        match super::dialer::wire_send_direct(&entry, envelope).await {
            Ok(()) => {
                tracing::info!(node_id = %entry.node_id, "federation send via=direct");
                return Ok(());
            }
            Err(super::dialer::DirectSendError::BeforeSend(e)) => {
                tracing::info!(node_id = %entry.node_id, "direct 送信前の失敗 → relay floor へ: {e:#}");
            }
            Err(super::dialer::DirectSendError::AfterSend(e)) => return Err(e),
        }
    }
    link.send(hub_addr, &entry.node_id, envelope)
        .await
        .context("federate-send")?;
    tracing::info!(node_id = %entry.node_id, "federation send via=relay");
    Ok(())
}

/// 永続接続の registration を clobber しないよう、一時 node_id の別接続で temp-register して応答を受ける。
pub async fn federate_discover_lanes(
    hub_addr: &str,
    target_node_handle: &str,
) -> Result<Vec<Value>> {
    let request_id = uuid::Uuid::new_v4().to_string();

    let (tx, rx) = tokio::sync::oneshot::channel::<Value>();
    let slot = Arc::new(std::sync::Mutex::new(Some(tx)));
    let want = request_id.clone();
    let on_reply = move |inbound: RelayInbound| {
        let slot = slot.clone();
        let want = want.clone();
        async move {
            let p = &inbound.payload;
            let is_reply = p.get("kind").and_then(Value::as_str) == Some("lanes-reply")
                && p.get("request_id").and_then(Value::as_str) == Some(want.as_str());
            if !is_reply {
                return;
            }
            if let Some(tx) = slot.lock().ok().and_then(|mut g| g.take()) {
                let _ = tx.send(p.get("lanes").cloned().unwrap_or(Value::Null));
            }
        }
    };

    let hub = TransientHub::new(
        HubClient::connect_with_inbound(hub_addr, 3, on_reply)
            .await
            .context("discover-lanes: hub 接続に失敗")?,
    );
    let client = hub.client();
    let temp_node = hub
        .register("nd_disco", "VP discovery (transient)")
        .await
        .context("discover-lanes")?;

    let nodes = client.discover().await.context("discover-lanes")?;
    let target_node = entry_by_handle(&nodes, target_node_handle)
        .context("discover-lanes")?
        .node_id;
    let query = json!({
        "kind": "lanes-query",
        "request_id": request_id,
        "reply_to": temp_node,
    });
    relay_send_on(client, &target_node, &temp_node, &query)
        .await
        .map_err(|e| e.into_inner().context("discover-lanes: query 送信に失敗"))?;

    // 一時 register と接続は `hub` の drop が回収する。
    let lanes = tokio::time::timeout(Duration::from_secs(10), rx)
        .await
        .map_err(|_| {
            anyhow::anyhow!("discover-lanes: 応答 timeout（target が lanes-reply を返さない）")
        })?
        .map_err(|_| anyhow::anyhow!("discover-lanes: 応答 channel が閉じた"))?;
    Ok(lanes.as_array().cloned().unwrap_or_default())
}

/// Room 返信 bridge の起動条件: 依存が渡されていて、user 認証済み（rooms は匿名不可）で、Register 済み。
async fn start_room_bridge(
    client: &Arc<HubClient>,
    deps: Option<&Arc<super::hub_rooms::RoomBridgeDeps>>,
    owner: &str,
    cancel: &CancellationToken,
) -> Option<tokio::task::JoinHandle<()>> {
    let deps = deps?;
    if owner.is_empty() {
        // 所有者が分からないと「誰の発言を Machine Agent に渡すか」を決められない。閉じる側に倒す。
        tracing::warn!("Register 応答に owner が無い — Room 返信 bridge は起動しない");
        return None;
    }
    if client.auth_state() != HubAuthState::Credentialed {
        tracing::info!("chronista-hub に匿名で接続中 — Room 返信 bridge は起動しない");
        return None;
    }
    if deps.node_id.is_empty() {
        tracing::warn!("node_id が空 — Room 返信 bridge は起動しない（as_machine を名乗れない）");
        return None;
    }
    match super::hub_rooms::UnisonRoomsApi::open(client.clone()).await {
        Ok(api) => Some(tokio::spawn(super::hub_rooms::run_room_bridge(
            Arc::new(api),
            deps.clone(),
            owner.to_string(),
            cancel.clone(),
            super::hub_rooms::ROOM_SYNC_INTERVAL,
        ))),
        Err(e) => {
            tracing::warn!("rooms チャネルを開けない — Room 返信 bridge は次の接続で再試行: {e:#}");
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_hub_federation<F, Fut>(
    addr: String,
    node_id: String,
    endpoints: Vec<String>,
    handle: String,
    name: String,
    status: HubFederationStatus,
    nodes: HubNodesCache,
    auth: HubAuthStatus,
    relay_session: HubRelaySession,
    shutdown: CancellationToken,
    on_relay: F,
    rooms: Option<Arc<super::hub_rooms::RoomBridgeDeps>>,
) where
    F: Fn(RelayInbound) -> Fut + Clone + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    const RECONNECT_BACKOFF: Duration = Duration::from_secs(5);
    const HEALTH_POLL: Duration = Duration::from_secs(30);
    const DISCOVER_INTERVAL: Duration = Duration::from_secs(45);
    // QUIC が wedge して discover が返らなくても select loop（= Disconnected 検知）を塞がないための上限。
    const DISCOVER_TIMEOUT: Duration = Duration::from_secs(10);
    // 匿名のまま繋がった連続回数。Credentialed に戻ったら 0 に戻す。
    let mut anonymous_streak: u32 = 0;

    while !shutdown.is_cancelled() {
        let mut planned_reconnect = false;
        status.set(HubFederationState::Connecting);
        auth.set(HubAuthState::Unknown);
        // connect と register は数秒かかり得るので cancel と競わせる（待つと `stop_all` の timeout を食う）。
        let connected = tokio::select! {
            _ = shutdown.cancelled() => return,
            r = HubClient::connect_with_inbound(&addr, 5, on_relay.clone()) => r,
        };
        match connected {
            Ok(client) => {
                let client = Arc::new(client);
                auth.set(client.auth_state());
                let registered = tokio::select! {
                    _ = shutdown.cancelled() => return,
                    r = client.register(&node_id, &endpoints, &handle, &name) => r,
                };
                // Room 購読はこの接続の寿命に従う（切断・再接続・shutdown で止まり、次の接続で張り直す）。
                let rooms_cancel = shutdown.child_token();
                let mut room_bridge = None;
                // 切断・早期 return・task の drop のどれでも共有を止める。
                let mut relay_guard = None;
                match registered {
                    Ok(entry) => {
                        if !node_id.is_empty() {
                            relay_guard =
                                Some(relay_session.publish(&addr, &node_id, client.clone()));
                        }
                        status.set(HubFederationState::Connected);
                        room_bridge = start_room_bridge(
                            &client,
                            rooms.as_ref(),
                            entry.owner.as_deref().unwrap_or(""),
                            &rooms_cancel,
                        )
                        .await;
                        tracing::info!(
                            "chronista-hub 常駐 register 成功: node_id={} endpoints={:?} handle={} registered_at={}",
                            node_id,
                            endpoints,
                            entry.handle,
                            entry.registered_at
                        );
                    }
                    Err(e) => tracing::warn!(
                        "chronista-hub register 失敗（接続は維持、再接続で再試行）: {}",
                        e
                    ),
                }
                let mut events = client.subscribe_connection_events();
                // refresh 点を connect 経路の 1 つに保つため、ここでは refresh せず失効 skew 前の再接続を促すだけ。
                let expiry_deadline = proactive_reconnect_delay(
                    hub_credential_expires_at(),
                    unix_now(),
                    HUB_REFRESH_SKEW_SECS,
                );
                // 一時的な refresh 失敗で匿名に降格したら、ネット復帰後に張り直して Credentialed に戻る。
                // 判定に CredentialState でなく保存済み refresh_token を使うのは、credential 付き接続の
                // 一時失敗（connect_and_open_nodes の降格）で匿名になった場合も同じく拾うため。
                let anonymous_retry = anonymous_auth_retry_delay(
                    client.auth_state(),
                    hub_credential_has_refresh_token(),
                    anonymous_streak,
                );
                anonymous_streak = if anonymous_retry.is_some() {
                    anonymous_streak.saturating_add(1)
                } else {
                    0
                };
                let retrying_anonymous = anonymous_retry.is_some();
                let proactive_deadline = match (expiry_deadline, anonymous_retry) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                }
                .map(|d| tokio::time::Instant::now() + d);
                let mut discover_tick = tokio::time::interval(DISCOVER_INTERVAL);
                loop {
                    tokio::select! {
                        _ = shutdown.cancelled() => return,
                        ev = events.recv_skip_lagged() => match ev {
                            Ok(ClientConnectionEvent::Connected { .. }) => continue,
                            Ok(ClientConnectionEvent::Disconnected { reason }) => {
                                tracing::warn!("chronista-hub connection 切断（再接続する）: {reason}");
                                break;
                            }
                            Err(_) => break,
                        },
                        _ = tokio::time::sleep(HEALTH_POLL) => {
                            if !client.is_connected().await {
                                tracing::warn!("chronista-hub connection dead（health poll 検知、再接続する）");
                                break;
                            }
                        }
                        _ = sleep_until_optional(proactive_deadline) => {
                            if retrying_anonymous {
                                tracing::info!(
                                    "chronista-hub に匿名で接続中 — refresh_token があるので再接続して認証の復帰を試みる"
                                );
                            } else {
                                tracing::info!(
                                    "chronista-hub credential 失効が近い — proactive に再接続して token を巻き直す"
                                );
                            }
                            planned_reconnect = true;
                            break;
                        }
                        _ = HUB_RECONNECT_REQUEST.notified() => {
                            tracing::info!(
                                "hub 再接続要求（daemon-control.hub/reconnect）— credential を読み直して張り直す"
                            );
                            planned_reconnect = true;
                            break;
                        }
                        _ = discover_tick.tick() => {
                            match tokio::time::timeout(DISCOVER_TIMEOUT, client.discover()).await {
                                Ok(Ok(list)) => {
                                    let total = list.len();
                                    let avail = available_nodes(list, &handle);
                                    tracing::debug!(
                                        "hub discover: registry {} 件 → available {} 件",
                                        total,
                                        avail.len()
                                    );
                                    nodes.set(avail);
                                }
                                // 一過性 error では cache を消さない（真の切断は Disconnected / health poll 側で clear する）。
                                Ok(Err(e)) => tracing::warn!(
                                    "hub discover 失敗（cache 維持、次周期で再試行）: {}",
                                    e
                                ),
                                Err(_) => tracing::warn!(
                                    "hub discover timeout（{}s、cache 維持、次周期で再試行）",
                                    DISCOVER_TIMEOUT.as_secs()
                                ),
                            }
                        }
                    }
                }
                drop(relay_guard);
                rooms_cancel.cancel();
                if let Some(bridge) = room_bridge {
                    let _ = tokio::time::timeout(Duration::from_secs(2), bridge).await;
                }
                status.set(HubFederationState::Disconnected);
                nodes.clear();
                auth.set(HubAuthState::Unknown);
            }
            Err(e) => tracing::warn!(
                "chronista-hub 接続失敗（{}秒後に再試行、machine-local で継続）: {} (addr={})",
                RECONNECT_BACKOFF.as_secs(),
                e,
                addr
            ),
        }

        // planned な再接続は hub 健全が前提なので backoff を挟まない。再接続要求は backoff を打ち切る。
        if !planned_reconnect {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = tokio::time::sleep(RECONNECT_BACKOFF) => {}
                _ = HUB_RECONNECT_REQUEST.notified() => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hub_auth_status_roundtrips_all_states() {
        let auth = HubAuthStatus::new();
        assert_eq!(auth.get(), HubAuthState::Unknown);
        assert_eq!(auth.get().as_str(), "");
        for (state, s) in [
            (HubAuthState::Credentialed, "credentialed"),
            (HubAuthState::Anonymous, "anonymous"),
            (HubAuthState::Unknown, ""),
        ] {
            auth.set(state);
            assert_eq!(auth.get(), state);
            assert_eq!(auth.get().as_str(), s);
        }
    }

    #[test]
    fn proactive_reconnect_delay_arms_only_with_future_headroom() {
        let skew = HUB_REFRESH_SKEW_SECS;
        let now = 1_000_000;
        assert_eq!(proactive_reconnect_delay(None, now, skew), None);
        assert_eq!(
            proactive_reconnect_delay(Some(now + skew + 3600), now, skew),
            Some(Duration::from_secs(3600))
        );
        assert_eq!(proactive_reconnect_delay(Some(now + skew), now, skew), None);
        assert_eq!(proactive_reconnect_delay(Some(now + 60), now, skew), None);
        assert_eq!(proactive_reconnect_delay(Some(now - 10), now, skew), None);
    }

    #[test]
    fn anonymous_auth_retry_arms_only_when_refresh_can_restore_credentials() {
        let base = ANONYMOUS_AUTH_RETRY;
        assert_eq!(
            anonymous_auth_retry_delay(HubAuthState::Anonymous, true, 0),
            Some(base),
            "一時的な refresh 失敗で匿名降格したら、ネット復帰を待って自動で張り直す"
        );
        assert_eq!(
            anonymous_auth_retry_delay(HubAuthState::Anonymous, true, 1),
            Some(base * 2),
            "連続して匿名のままなら間隔を広げる"
        );
        assert_eq!(
            anonymous_auth_retry_delay(HubAuthState::Anonymous, true, 64),
            Some(ANONYMOUS_AUTH_RETRY_MAX),
            "上限で頭打ち（桁あふれしない）"
        );
        assert_eq!(
            anonymous_auth_retry_delay(HubAuthState::Anonymous, false, 0),
            None,
            "未ログイン / refresh_token なしの失効では再接続ループを起こさない"
        );
        assert_eq!(
            anonymous_auth_retry_delay(HubAuthState::Credentialed, true, 0),
            None
        );
        assert_eq!(
            anonymous_auth_retry_delay(HubAuthState::Unknown, true, 0),
            None
        );
    }

    #[test]
    fn hub_reply_error_detects_in_band_rejection() {
        let rejected = json!({ "error": "authentication required (scope 'federation.register')" });
        assert_eq!(
            hub_reply_error(&rejected),
            Some("authentication required (scope 'federation.register')")
        );
        let ok = json!({ "handle": "mito-mba.local", "registered_at": "2026-07-11T14:55:16Z" });
        assert_eq!(hub_reply_error(&ok), None);
        assert_eq!(hub_reply_error(&json!({ "error": 42 })), None);
    }

    #[test]
    fn hub_addr_env_name() {
        assert_eq!(HUB_ADDR_ENV, "CHRONISTA_HUB_ADDR");
    }

    #[test]
    fn resolve_hub_addr_precedence() {
        let s = |v: &str| Some(v.to_string());
        assert_eq!(resolve_hub_addr(s("env:1"), s("cfg:1")), s("env:1"));
        assert_eq!(resolve_hub_addr(None, s("cfg:1")), s("cfg:1"));
        assert_eq!(resolve_hub_addr(s("   "), s("cfg:1")), s("cfg:1"));
        assert_eq!(resolve_hub_addr(None, None), None);
        assert_eq!(
            resolve_hub_addr(s(" hub.example:7879 "), None),
            s("hub.example:7879")
        );
        assert_eq!(
            resolve_hub_addr(None, s(" hub.example:7879 ")),
            s("hub.example:7879")
        );
    }

    fn creds_with_token(token: &str) -> crate::commands::auth::Credentials {
        crate::commands::auth::Credentials {
            access_token: token.to_string(),
            token_type: None,
            expires_at: None,
            refresh_token: None,
            scope: None,
        }
    }

    #[test]
    fn credential_from_creds_maps_token_to_bytes() {
        assert_eq!(
            credential_from_creds(Some(creds_with_token("jwt.abc.def"))),
            Some(b"jwt.abc.def".to_vec())
        );
    }

    #[test]
    fn credential_from_creds_none_when_absent_or_blank() {
        assert_eq!(credential_from_creds(None), None);
        assert_eq!(credential_from_creds(Some(creds_with_token("   "))), None);
        assert_eq!(credential_from_creds(Some(creds_with_token(""))), None);
    }

    #[test]
    fn credential_from_creds_trims_surrounding_whitespace() {
        assert_eq!(
            credential_from_creds(Some(creds_with_token("  jwt.abc.def  "))),
            Some(b"jwt.abc.def".to_vec())
        );
    }

    fn entry(handle: &str, node_id: &str, registered_at: &str) -> NodeEntry {
        NodeEntry {
            node_id: node_id.to_string(),
            endpoints: vec![],
            handle: handle.to_string(),
            name: String::new(),
            registered_at: registered_at.to_string(),
            connected: false,
            ..Default::default()
        }
    }

    #[test]
    fn pick_latest_by_handle_prefers_newest_registration() {
        let nodes = vec![
            entry("mba.local", "nd_stale", "2026-07-03T10:38:33.760655172Z"),
            entry("other.local", "nd_other", "2026-07-03T23:15:30.389430772Z"),
            entry("mba.local", "nd_live", "2026-07-03T23:00:07.784137934Z"),
        ];
        assert_eq!(
            pick_latest_by_handle(&nodes, "mba.local").map(|w| w.node_id.as_str()),
            Some("nd_live")
        );
        assert_eq!(
            pick_latest_by_handle(&nodes, "other.local").map(|w| w.node_id.as_str()),
            Some("nd_other")
        );
        assert!(pick_latest_by_handle(&nodes, "nowhere.local").is_none());
    }

    #[test]
    fn available_daemons_excludes_self_and_transient_noise() {
        let nodes = vec![
            entry("mito-mba.local", "nd_self", "2026-07-12T00:00:00Z"),
            entry("other.local", "nd_other", "2026-07-12T00:00:01Z"),
            entry(TRANSIENT_DISCO_HANDLE, "nd_disco", "2026-07-12T00:00:02Z"),
            entry("", "nd_anon", "2026-07-12T00:00:03Z"),
        ];
        let avail = available_nodes(nodes, "mito-mba.local");
        assert_eq!(
            avail.iter().map(|w| w.handle.as_str()).collect::<Vec<_>>(),
            vec!["other.local"]
        );
    }

    #[test]
    fn available_daemons_dedups_by_handle_keeping_latest() {
        let nodes = vec![
            entry("b.local", "nd_b_stale", "2026-07-10T00:00:00Z"),
            entry("a.local", "nd_a", "2026-07-11T00:00:00Z"),
            entry("b.local", "nd_b_live", "2026-07-12T00:00:00Z"),
        ];
        let avail = available_nodes(nodes, "self.local");
        assert_eq!(
            avail
                .iter()
                .map(|w| (w.handle.as_str(), w.node_id.as_str()))
                .collect::<Vec<_>>(),
            vec![("a.local", "nd_a"), ("b.local", "nd_b_live")]
        );
    }

    #[test]
    fn hub_daemons_cache_set_get_clear() {
        let cache = HubNodesCache::new();
        assert!(cache.get().is_empty());
        cache.set(vec![entry("a.local", "nd_a", "2026-07-12T00:00:00Z")]);
        assert_eq!(cache.get().len(), 1);
        cache.clear();
        assert!(cache.get().is_empty());
    }

    #[test]
    fn loopback_hub_detection() {
        assert!(is_loopback_hub("127.0.0.1:7879"));
        assert!(is_loopback_hub("[::1]:7879"));
        assert!(is_loopback_hub("localhost:7879"));
        assert!(!is_loopback_hub("hub.chronista.club:12879"));
        assert!(!is_loopback_hub("163.43.117.17:12879"));
    }

    #[test]
    fn resolve_handle_prefers_override() {
        assert_eq!(resolve_handle(Some("mito-mac")), "mito-mac");
        assert_ne!(resolve_handle(Some("   ")), "   ");
        assert!(!resolve_handle(None).is_empty());
    }

    #[test]
    fn register_reply_carries_owner() {
        // chronista-hub の Register 応答（unison_server.rs の nodes.Register）の形。
        let e: NodeEntry = serde_json::from_value(json!({
            "node_id": "nd_a", "handle": "mito-mac.local", "registered_at": "t",
            "endpoints": [], "visibility": "private", "name": "VP", "owner": "usr_me",
            "audience": {}
        }))
        .unwrap();
        assert_eq!(e.owner.as_deref(), Some("usr_me"));
        // 未認証の Register 応答（owner: null）でも Register 自体のパースは成功する（匿名 daemon の回帰防止）。
        let anon: NodeEntry = serde_json::from_value(json!({
            "node_id": "nd_a", "handle": "h", "registered_at": "t", "endpoints": [],
            "visibility": "public", "name": "h", "owner": null, "audience": {}
        }))
        .unwrap();
        assert_eq!(anon.owner, None);
    }

    #[test]
    fn daemon_entry_parses_partial() {
        let e: NodeEntry = serde_json::from_value(json!({ "handle": "daemon-a" })).unwrap();
        assert_eq!(e.handle, "daemon-a");
        assert_eq!(e.name, "");
        assert_eq!(e.registered_at, "");
    }

    #[tokio::test]
    #[ignore = "実 chronista-hub の起動が前提（CHRONISTA_HUB_ADDR）"]
    async fn relay_to_wire_delivery() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let addr = hub_addr().expect("CHRONISTA_HUB_ADDR を設定して hub を起動して実行すること");

        let db = crate::db::VpDb::connect_mem().await.expect("connect_mem");
        db.define_schema().await.expect("define_schema");
        let store = crate::capability::WiremsgStore::new(std::sync::Arc::new(db.inner().clone()))
            .await
            .expect("WiremsgStore::new");
        let notifier = crate::capability::WireNotifier::new();
        let notify = std::sync::Arc::new(tokio::sync::Notify::new());

        let target_node = "nd_wire-target";
        let on_relay = {
            let store = store.clone();
            let notifier = notifier.clone();
            let notify = notify.clone();
            move |inbound: RelayInbound| {
                let store = store.clone();
                let notifier = notifier.clone();
                let notify = notify.clone();
                async move {
                    let _ = crate::daemon::wire_ops::dispatch_wire(
                        &store,
                        &notifier,
                        &notify,
                        "send",
                        inbound.payload,
                    )
                    .await;
                }
            }
        };
        let receiver = HubClient::connect_with_inbound(&addr, 5, on_relay)
            .await
            .expect("receiver: connect_with_inbound");
        receiver
            .register(target_node, &[], "vp-wire-target", "VP wire target")
            .await
            .expect("receiver: register");

        let envelope = json!({
            "from": "agent@vp-wire-source/proj/lead",
            "to": ["agent@nostos/lead"],
            "body": { "kind": "event", "text": "遠方 node からの wire" }
        });
        federate_wire_send(HubRoute::detached(&addr), "vp-wire-target", &envelope)
            .await
            .expect("federate_wire_send");

        let mut delivered = None;
        for _ in 0..50 {
            let recvd = crate::daemon::wire_ops::dispatch_wire(
                &store,
                &notifier,
                &notify,
                "recv",
                json!({ "agent": "agent@nostos/lead", "timeout": 0 }),
            )
            .await
            .expect("wire recv");
            if recvd.get("count").and_then(|c| c.as_i64()).unwrap_or(0) > 0 {
                delivered = Some(recvd);
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let recvd = delivered.expect("relay→wire 配送されなかった（タイムアウト）");
        assert_eq!(recvd["count"], 1, "1 件配送されるはず: {recvd}");

        println!(
            "✅ federate_wire_send e2e OK: vp-wire-source → relay → {target_node}(vp-wire-target) の agent@nostos/main inbox に配送"
        );
    }

    #[tokio::test]
    #[ignore = "実 chronista-hub の起動が前提（CHRONISTA_HUB_ADDR）"]
    async fn discover_lanes_roundtrip() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let addr = hub_addr().expect("CHRONISTA_HUB_ADDR を設定して hub を起動して実行すること");

        let target_node = "nd_disco-target";
        let addr_for_target = addr.clone();
        let on_query = move |inbound: RelayInbound| {
            let hub_addr = addr_for_target.clone();
            async move {
                if inbound.payload.get("kind").and_then(Value::as_str) != Some("lanes-query") {
                    return;
                }
                let Some(reply_to) = inbound.payload.get("reply_to").and_then(Value::as_str) else {
                    return;
                };
                let request_id = inbound
                    .payload
                    .get("request_id")
                    .cloned()
                    .unwrap_or(Value::Null);
                let reply = json!({
                    "kind": "lanes-reply",
                    "request_id": request_id,
                    "lanes": [
                        { "address": "agent@nostos", "kind": "root", "state": "running" },
                        { "address": "agent@nostos/wing-a", "kind": "sub", "state": "running" },
                    ],
                });
                let _ = relay_send_to_node(HubRoute::detached(&hub_addr), reply_to, &reply).await;
            }
        };
        let target = HubClient::connect_with_inbound(&addr, 5, on_query)
            .await
            .expect("target: connect_with_inbound");
        target
            .register(target_node, &[], "vp-disco-target", "VP discovery target")
            .await
            .expect("target: register");

        let lanes = federate_discover_lanes(&addr, "vp-disco-target")
            .await
            .expect("federate_discover_lanes");

        assert_eq!(lanes.len(), 2, "lane 2 件返るはず: {lanes:?}");
        assert_eq!(lanes[0]["address"], "agent@nostos");
        assert_eq!(lanes[1]["address"], "agent@nostos/wing-a");

        println!(
            "✅ discover-lanes e2e OK: vp-disco-target の lane {} 件を取得",
            lanes.len()
        );
    }
}

#[cfg(test)]
#[path = "federation_no_resend_tests.rs"]
mod no_resend_tests;
