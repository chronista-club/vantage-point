//! chronista-hub（protocol 0.18.0 以降）の relay 契約を再現した Hub で、送信から受信側の保存までを通す。
// Action Memory: mem_1CibUnG6QjvubDSy6gwz8q
use super::*;
use crate::capability::{WireNotifier, WiremsgStore};
use crate::daemon::federation_wire;
use crate::daemon::hub_client::{
    HubAuthStatus, HubFederationStatus, federate_discover_lanes, federate_wire_send,
    relay_send_to_node, resolve_handle, run_hub_federation,
};
use std::collections::BTreeSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio_util::sync::CancellationToken;
use unison::network::channel::UnisonChannel;
use unison::network::context::ConnectionContext;
use unison::network::{MessageType, ProtocolMessage, UnisonStream};

const REJECTION: &str = "field 'from' must be a node_id registered on this connection";

/// この宛先への relay は `release_stalled` まで status を返さない。
const STALLED: &str = "nd_stalled";

#[derive(Default)]
struct HubState {
    /// 実物の `hub_resource`。切断では消えず、`Unregister` でだけ消える。
    rows: HashMap<String, Value>,
    /// 実物の `RelayRegistry`。切断で消える。
    live: HashMap<String, Arc<ConnectionContext>>,
    /// (接続, その接続で検証済みの node_id)
    verified: BTreeSet<(uuid::Uuid, String)>,
    registers: Vec<String>,
    /// 受け付けた relay の `open.from`。
    relayed_from: Vec<String>,
}

struct StrictHub {
    release_stalled: Arc<tokio::sync::Notify>,
    state: Arc<Mutex<HubState>>,
    open_relays: Arc<AtomicUsize>,
    handle: unison::ServerHandle,
    addr: String,
}

fn event(method: &str, payload: Value) -> ProtocolMessage {
    ProtocolMessage::new_with_json(0, method.into(), MessageType::Event, payload).unwrap()
}

/// `handle_relay`（chronista-hub の unison_server.rs）の送信元検証と在席判定を再現する。
/// scope の認可と宛先の可視性は、全 node が同じ所有者のものという前提で省く。
async fn relay(
    state: &Mutex<HubState>,
    release_stalled: &tokio::sync::Notify,
    ctx: &ConnectionContext,
    stream: &UnisonStream,
) {
    let status =
        |status: &str, detail: &str| event("status", json!({ "status": status, "detail": detail }));
    let Ok(open) = stream.recv_frame().await else {
        return;
    };
    let open = open.payload_as_value().unwrap();
    let from = open["from"].as_str().unwrap_or_default().to_string();
    let to = open["to"].as_str().unwrap_or_default().to_string();
    let target = {
        let mut state = state.lock().unwrap();
        if state.verified.contains(&(ctx.connection_id, from.clone())) {
            state.relayed_from.push(from.clone());
            Ok(state.live.get(&to).cloned())
        } else {
            Err(())
        }
    };
    let target = match target {
        Ok(Some(target)) => target,
        Ok(None) => {
            let _ = stream.send_frame(&status("offline", &to)).await;
            return;
        }
        Err(()) => {
            let _ = stream.send_frame(&status("error", REJECTION)).await;
            return;
        }
    };
    if to == STALLED {
        release_stalled.notified().await;
    }
    let out = target.open_server_stream("relay").await.unwrap();
    out.send_frame(&event("open", json!({ "from": from })))
        .await
        .unwrap();
    let _ = stream.send_frame(&status("established", &to)).await;
    while let Ok(msg) = stream.recv_frame().await {
        if out.send_frame(&msg).await.is_err() {
            break;
        }
    }
}

impl StrictHub {
    async fn start() -> Self {
        Self::start_as(Some("usr_test")).await
    }

    /// `owner` は接続の認証主体。匿名（`None`）の Register は受理されるが、検証済みにはならない。
    async fn start_as(owner: Option<&'static str>) -> Self {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let state = Arc::new(Mutex::new(HubState::default()));
        let open_relays = Arc::new(AtomicUsize::new(0));
        let release_stalled = Arc::new(tokio::sync::Notify::new());
        let server = unison::ProtocolServer::with_identity("strict-hub", "1", "test");
        let nodes_state = state.clone();
        server
            .register_channel("nodes", move |ctx, stream| {
                let state = nodes_state.clone();
                async move {
                    let channel: UnisonChannel = UnisonChannel::new(stream);
                    while let Ok(msg) = channel.recv().await {
                        let payload = msg.payload_as_value().unwrap();
                        let reply =
                            state
                                .lock()
                                .unwrap()
                                .nodes_request(&msg.method, payload, &ctx, owner);
                        channel.send_response(msg.id, &msg.method, &reply).await?;
                    }
                    let mut state = state.lock().unwrap();
                    state.verified.retain(|(id, _)| *id != ctx.connection_id);
                    state
                        .live
                        .retain(|_, live| live.connection_id != ctx.connection_id);
                    Ok(())
                }
            })
            .await;
        let (relay_state, relays) = (state.clone(), open_relays.clone());
        let stalled = release_stalled.clone();
        server
            .register_channel("relay", move |ctx, stream| {
                let (state, relays) = (relay_state.clone(), relays.clone());
                let stalled = stalled.clone();
                async move {
                    relays.fetch_add(1, Ordering::SeqCst);
                    relay(&state, &stalled, &ctx, &stream).await;
                    relays.fetch_sub(1, Ordering::SeqCst);
                    Ok(())
                }
            })
            .await;
        let handle = Arc::new(server).listener("[::1]:0").spawn().await.unwrap();
        let addr = handle.local_addr().to_string();
        Self {
            release_stalled,
            state,
            open_relays,
            handle,
            addr,
        }
    }

    fn registers(&self) -> Vec<String> {
        self.state.lock().unwrap().registers.clone()
    }

    fn relayed_from(&self) -> Vec<String> {
        self.state.lock().unwrap().relayed_from.clone()
    }

    /// 一時 node の登録の行と接続がどちらも残っていない。
    async fn wait_reclaimed(&self, prefix: &str) {
        wait_until("一時 node の登録の行が消える", || {
            let state = self.state.lock().unwrap();
            !state.rows.keys().any(|n| n.starts_with(prefix))
        })
        .await;
        wait_until("一時接続が閉じる", || {
            let state = self.state.lock().unwrap();
            !state.verified.iter().any(|(_, n)| n.starts_with(prefix))
        })
        .await;
    }

    async fn wait_relays_closed(&self) {
        wait_until("relay stream が閉じる", || {
            self.open_relays.load(Ordering::SeqCst) == 0
        })
        .await;
    }
}

impl HubState {
    fn nodes_request(
        &mut self,
        method: &str,
        payload: Value,
        ctx: &Arc<ConnectionContext>,
        owner: Option<&str>,
    ) -> Value {
        let node_id = payload["node_id"].as_str().unwrap_or_default().to_string();
        match method {
            "Register" => {
                let mut row = payload;
                row["registered_at"] = format!("{:04}", self.registers.len()).into();
                row["owner"] = owner.into();
                self.registers.push(node_id.clone());
                if owner.is_some() {
                    self.verified.insert((ctx.connection_id, node_id.clone()));
                }
                self.live.insert(node_id.clone(), ctx.clone());
                self.rows.insert(node_id, row.clone());
                row
            }
            "Unregister" => {
                // 接続の回収を別に観測するため、`verified` は切断まで残す（実物はここで外す）。
                let removed = self.rows.remove(&node_id).is_some();
                self.live.remove(&node_id);
                json!({ "node_id": node_id, "removed": usize::from(removed) })
            }
            _ => {
                let nodes: Vec<_> = self
                    .rows
                    .iter()
                    .map(|(id, row)| {
                        let mut row = row.clone();
                        row["connected"] = self.live.contains_key(id).into();
                        row
                    })
                    .collect();
                json!({ "nodes": nodes })
            }
        }
    }
}

async fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    for _ in 0..200 {
        if ready() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timeout: {what}");
}

async fn mem_store() -> WiremsgStore {
    let db = crate::db::VpDb::connect_mem().await.unwrap();
    db.define_schema().await.unwrap();
    WiremsgStore::new(Arc::new(db.inner().clone()))
        .await
        .unwrap()
}

/// 本番と同じ `run_hub_federation` + `RelayReceiver` で常駐する daemon。
struct Resident {
    store: WiremsgStore,
    session: HubRelaySession,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl Resident {
    async fn start(hub: &StrictHub, node_id: &str, handle: &str) -> Self {
        let store = mem_store().await;
        let session = HubRelaySession::new();
        let nodes = HubNodesCache::new();
        let shutdown = CancellationToken::new();
        let lane = crate::repo::lane::LaneInfo {
            id: Default::default(),
            address: crate::repo::lane::LaneAddress::root("vp"),
            state: crate::repo::lane::LaneState::Running,
            agent: "claude".into(),
            created_at: String::new(),
            pid: None,
            cwd: "/secret/path".into(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            engine_session_id: None,
            agent_name: None,
            sessions: None,
            flow_state: None,
        };
        let receiver = RelayReceiver {
            store: Some(store.clone()),
            notifier: WireNotifier::new(),
            delivery_notify: Default::default(),
            lane_registry: Arc::new(tokio::sync::RwLock::new(HashMap::from([(
                "/repo/vp".to_string(),
                vec![lane],
            )]))),
            hub_addr: hub.addr.clone(),
            session: session.clone(),
            nodes: nodes.clone(),
        };
        let task = tokio::spawn(run_hub_federation(
            hub.addr.clone(),
            node_id.into(),
            vec![],
            handle.into(),
            handle.into(),
            HubFederationStatus::new(),
            nodes,
            HubAuthStatus::new(),
            session.clone(),
            shutdown.clone(),
            move |inbound| receiver.clone().handle(inbound),
            None,
        ));
        for _ in 0..200 {
            if session.current().await.is_some() {
                return Self {
                    store,
                    session,
                    shutdown,
                    task,
                };
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{handle} の常駐 Register が完了しない");
    }

    async fn inbox(&self) -> Vec<crate::capability::wiremsg_store::WireMessage> {
        for _ in 0..100 {
            let messages = self.store.recv("agent@world").await.unwrap();
            if !messages.is_empty() {
                return messages;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Vec::new()
    }

    async fn stop(self) {
        self.shutdown.cancel();
        self.task.await.unwrap();
    }
}

async fn send_wire(route: HubRoute<'_>, from: &str, own: &str) -> Value {
    federation_wire::send(
        &mem_store().await,
        &WireNotifier::new(),
        &tokio::sync::Notify::new(),
        None,
        json!({"node": "target.local", "from": from, "to": ["agent@world"], "body": {"message": "hi"}}),
        own,
        Some(route),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn resident_session_relays_without_registering_again() {
    let hub = StrictHub::start().await;
    let target = Resident::start(&hub, "nd_target", "target.local").await;
    let source = Resident::start(&hub, "nd_source", "source.local").await;
    let sent = send_wire(
        HubRoute::shared(&hub.addr, &source.session),
        "vp-cli",
        "source.local",
    )
    .await;
    assert_eq!(sent["status"], "ok", "{sent}");
    let inbox = target.inbox().await;
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].from, "vp-cli@source.local");
    assert_eq!(inbox[0].id, sent["id"]);
    assert_eq!(hub.relayed_from(), ["nd_source"]);
    assert_eq!(hub.registers(), ["nd_target", "nd_source"]);
    source.stop().await;
    target.stop().await;
    hub.handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn resident_relay_streams_do_not_accumulate() {
    let hub = StrictHub::start().await;
    let target = Resident::start(&hub, "nd_target", "target.local").await;
    let source = Resident::start(&hub, "nd_source", "source.local").await;
    let route = HubRoute::shared(&hub.addr, &source.session);
    for _ in 0..5 {
        relay_send_to_node(route, "nd_target", &json!({"kind": "noise"}))
            .await
            .unwrap();
    }
    hub.wait_relays_closed().await;
    assert_eq!(hub.relayed_from().len(), 5);
    source.stop().await;
    target.stop().await;
    hub.handle.shutdown().await.unwrap();
}

/// 確立待ちの途中で送信側の future が破棄されても、共有中の常駐接続に stream を残さない。
#[tokio::test]
async fn cancelled_relay_does_not_leak_its_stream() {
    let hub = StrictHub::start().await;
    let target = Resident::start(&hub, STALLED, "target.local").await;
    let source = Resident::start(&hub, "nd_source", "source.local").await;
    let (addr, session) = (hub.addr.clone(), source.session.clone());
    let send = tokio::spawn(async move {
        relay_send_to_node(HubRoute::shared(&addr, &session), STALLED, &json!({})).await
    });
    wait_until("Hub が relay open を受け取る", || {
        !hub.relayed_from().is_empty()
    })
    .await;
    send.abort();
    assert!(send.await.unwrap_err().is_cancelled());
    hub.release_stalled.notify_one();
    hub.wait_relays_closed().await;
    source.stop().await;
    target.stop().await;
    hub.handle.shutdown().await.unwrap();
}

/// Hub は匿名の Register を検証済みにしないので、未ログインでは一時 Register をしても relay で送れない。
#[tokio::test]
async fn anonymous_connection_cannot_relay() {
    let hub = StrictHub::start_as(None).await;
    let error = relay_send_to_node(HubRoute::detached(&hub.addr), "nd_target", &json!({}))
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains(REJECTION), "{error:#}");
    assert!(format!("{error:#}").contains("vp auth login"), "{error:#}");
    hub.wait_reclaimed("nd_relay-").await;
    hub.handle.shutdown().await.unwrap();
}

/// 常駐接続が無い・切れている・別 Hub 宛て・この接続では未検証、のどれでも一時 Register で届く。
#[tokio::test]
async fn transient_registration_covers_missing_resident_session() {
    let hub = StrictHub::start().await;
    let target = Resident::start(&hub, "nd_target", "target.local").await;

    let dead = HubRelaySession::new();
    let client = Arc::new(HubClient::connect(&hub.addr, 3).await.unwrap());
    client
        .register("nd_dead", &[], "dead.local", "")
        .await
        .unwrap();
    client.disconnect().await;
    let _dead = dead.publish(&hub.addr, "nd_dead", client);

    let client = Arc::new(HubClient::connect(&hub.addr, 3).await.unwrap());
    let elsewhere = HubRelaySession::new();
    let _elsewhere = elsewhere.publish("other-hub:1", "nd_other", client.clone());
    let unverified = HubRelaySession::new();
    let _unverified = unverified.publish(&hub.addr, "nd_unverified", client);

    let routes = [
        HubRoute::detached(&hub.addr),
        HubRoute::shared(&hub.addr, &dead),
        HubRoute::shared(&hub.addr, &elsewhere),
        HubRoute::shared(&hub.addr, &unverified),
    ];
    for (i, route) in routes.into_iter().enumerate() {
        let sent = send_wire(route, "agent@lnx", "short-source").await;
        assert_eq!(sent["status"], "ok", "route {i}: {sent}");
        let inbox = target.inbox().await;
        assert_eq!(inbox.len(), 1, "route {i}");
        assert_eq!(inbox[0].from, "agent@short-source/lnx", "route {i}");
    }
    let from = hub.relayed_from();
    assert_eq!(from.len(), 4);
    assert!(from.iter().all(|f| f.starts_with("nd_relay-")), "{from:?}");
    hub.wait_reclaimed("nd_relay-").await;
    target.stop().await;
    hub.handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn discover_lanes_round_trips_through_resident_session() {
    let hub = StrictHub::start().await;
    let target = Resident::start(&hub, "nd_target", "target.local").await;
    let lanes = federate_discover_lanes(&hub.addr, "target.local")
        .await
        .unwrap();
    assert_eq!(lanes.len(), 1);
    assert_eq!(lanes[0]["state"], "running");
    assert!(lanes[0].get("cwd").is_none(), "allow-list の外は返さない");
    let from = hub.relayed_from();
    assert_eq!(from.len(), 2);
    assert!(from[0].starts_with("nd_disco-"), "{from:?}");
    assert_eq!(from[1], "nd_target", "返信は常駐接続から");
    hub.wait_reclaimed("nd_disco-").await;
    target.stop().await;
    hub.handle.shutdown().await.unwrap();
}

/// established の後の失敗は届いた可能性があるので、一時接続で送り直さない。
#[tokio::test]
async fn failure_after_established_is_not_resent() {
    let hub = StrictHub::start().await;
    let target = Resident::start(&hub, "nd_target", "target.local").await;
    let source = Resident::start(&hub, "nd_source", "source.local").await;
    // frame 上限（8 MiB）を超える圧縮の効かない payload は、established の後の送信で必ず失敗する。
    let noise: String = std::iter::repeat_with(|| uuid::Uuid::new_v4().simple().to_string())
        .take(1024 * 1024)
        .collect();
    let error = federate_wire_send(
        HubRoute::shared(&hub.addr, &source.session),
        "target.local",
        &json!({ "noise": noise }),
    )
    .await
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("relay envelope 送信に失敗"),
        "{error:#}"
    );
    assert_eq!(hub.relayed_from(), ["nd_source"]);
    assert_eq!(hub.registers(), ["nd_target", "nd_source"]);
    source.stop().await;
    target.stop().await;
    hub.handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn offline_target_is_reported_without_transient_retry() {
    let hub = StrictHub::start().await;
    let source = Resident::start(&hub, "nd_source", "source.local").await;
    let error = relay_send_to_node(
        HubRoute::shared(&hub.addr, &source.session),
        "nd_gone",
        &json!({}),
    )
    .await
    .unwrap_err();
    assert!(format!("{error:#}").contains("offline"), "{error:#}");
    assert_eq!(hub.registers(), ["nd_source"]);
    source.stop().await;
    hub.handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn session_is_cleared_on_shutdown_abort_and_only_by_its_own_guard() {
    let hub = StrictHub::start().await;
    let stopped = Resident::start(&hub, "nd_a", "a.local").await;
    let session = stopped.session.clone();
    stopped.stop().await;
    assert!(session.0.read().unwrap().is_none(), "shutdown");

    let aborted = Resident::start(&hub, "nd_b", "b.local").await;
    aborted.task.abort();
    let _ = aborted.task.await;
    assert!(aborted.session.0.read().unwrap().is_none(), "abort");

    let session = HubRelaySession::new();
    let old = Arc::new(HubClient::connect(&hub.addr, 3).await.unwrap());
    let new = Arc::new(HubClient::connect(&hub.addr, 3).await.unwrap());
    let old_guard = session.publish(&hub.addr, "nd_old", old);
    let new_guard = session.publish(&hub.addr, "nd_new", new);
    drop(old_guard);
    assert_eq!(session.current().await.unwrap().node_id, "nd_new");
    drop(new_guard);
    assert!(session.current().await.is_none());
    hub.handle.shutdown().await.unwrap();
}

fn node(node_id: &str, handle: &str) -> NodeEntry {
    NodeEntry {
        node_id: node_id.into(),
        handle: handle.into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn dispatch_relay_maps_transport_node_to_logical_handle() {
    let own = resolve_handle(None);
    let known = || vec![node("nd_peer123", "mito-mac.local")];
    let transient = || vec![node("nd_peer123", TRANSIENT_DISCO_HANDLE)];
    for (case, inbound_from, cached, envelope_host, from, expected) in [
        (
            "cache hit",
            "nd_peer123",
            known(),
            None,
            "vp-cli",
            "vp-cli@mito-mac.local",
        ),
        (
            "cache hit",
            "nd_peer123",
            known(),
            Some("spoofed.local"),
            "agent@daemon",
            "agent@mito-mac.local/world",
        ),
        (
            "miss",
            "nd_peer123",
            vec![],
            Some("mito-mac.local"),
            "agent@mito-mac.local/lnx",
            "agent@mito-mac.local/lnx",
        ),
        (
            "miss",
            "nd_peer123",
            vec![],
            Some("mito-mac"),
            "agent@mito-mac/lnx",
            "agent@mito-mac/lnx",
        ),
        (
            "miss",
            "nd_peer123",
            vec![],
            Some("mito-mac.local"),
            "vp-cli",
            "vp-cli@mito-mac.local",
        ),
        (
            "transient",
            "nd_peer123",
            transient(),
            Some("mito-mac"),
            "vp-cli",
            "vp-cli@mito-mac",
        ),
        (
            "no host at all",
            "nd_peer123",
            vec![],
            None,
            "vp-cli",
            "vp-cli@nd_peer123",
        ),
        (
            "blank host",
            "nd_peer123",
            vec![],
            Some(" "),
            "vp-cli",
            "vp-cli@nd_peer123",
        ),
        (
            "legacy",
            "peer.local",
            vec![],
            None,
            "agent@daemon",
            "agent@peer.local/world",
        ),
        (
            "unknown",
            "",
            vec![],
            Some("mito-mac"),
            "vp-cli",
            "vp-cli@mito-mac",
        ),
    ] {
        let store = mem_store().await;
        let nodes = HubNodesCache::new();
        nodes.set(cached);
        let mut payload =
            json!({"from": from, "to": [format!("agent@{own}/world")], "body": {"message": "m"}});
        if let Some(host) = envelope_host {
            payload["federation_from"] = host.into();
        }
        crate::daemon::wire_ops::dispatch_relay(
            &store,
            &WireNotifier::new(),
            &tokio::sync::Notify::new(),
            &RelayInbound {
                from: inbound_from.into(),
                payload,
            },
            &nodes,
            &HubRelaySession::new(),
        )
        .await
        .unwrap();
        let messages = store.recv("agent@world").await.unwrap();
        assert_eq!(
            messages[0].from, expected,
            "{case}: {from} / {envelope_host:?}"
        );
    }
}

/// 接続直後で cache が空でも、常駐接続の discover で実 handle を引く。
#[tokio::test]
async fn peer_handle_falls_back_to_on_demand_discover() {
    let hub = StrictHub::start().await;
    let client = Arc::new(HubClient::connect(&hub.addr, 3).await.unwrap());
    client
        .register("nd_peer", &[], "peer.local", "")
        .await
        .unwrap();
    client
        .register("nd_tmp", &[], TRANSIENT_DISCO_HANDLE, "")
        .await
        .unwrap();
    let session = HubRelaySession::new();
    let _guard = session.publish(&hub.addr, "nd_peer", client);
    let nodes = HubNodesCache::new();
    assert_eq!(
        resolve_peer_handle("nd_peer", &nodes, &session)
            .await
            .as_deref(),
        Some("peer.local")
    );
    assert_eq!(resolve_peer_handle("nd_tmp", &nodes, &session).await, None);
    assert_eq!(resolve_peer_handle("nd_gone", &nodes, &session).await, None);
    hub.handle.shutdown().await.unwrap();
}
