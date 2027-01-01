// Action Memory: mem_1ChqooXgc1iFTuXYMvxdWR
use super::*;
use crate::capability::{WireNotifier, WiremsgStore};
use crate::daemon::hub_relay::HubRoute;
use crate::daemon::wire_ops::{deliver_prepared, prepare_wire_message};
use std::sync::Arc;

async fn store() -> WiremsgStore {
    let db = crate::db::VpDb::connect_mem().await.unwrap();
    db.define_schema().await.unwrap();
    WiremsgStore::new(Arc::new(db.inner().clone()))
        .await
        .unwrap()
}

#[test]
fn federation_delivery_address_boundaries() {
    for (input, expected) in [
        ("agent@world", "agent@mba.local/world"),
        ("agent@b.local/main", "agent@b.local/main"),
        ("agent@b.local/lead", "agent@b.local/lead"),
        ("agent@daemon/lane/main", "agent@mba.local/world"),
        ("agent@vp/sub/work", "agent@mba.local/vp/work"),
        (
            "agent@other.local/vp/lane/work",
            "agent@other.local/vp/work",
        ),
        ("vp-cli", "vp-cli@mba.local"),
        ("", "vp-cli@mba.local"),
        ("anonymous", "vp-cli@mba.local"),
        ("vp-cli@other.local", "vp-cli@other.local"),
    ] {
        assert_eq!(qualify_address(input, "mba.local"), expected, "{input}");
    }
    assert_eq!(
        localize_address("agent@mac.local/daemon/lane/lead", "mac.local"),
        "agent@world"
    );
    assert_eq!(
        localize_address("agent@mba.local/world", "mac.local"),
        "agent@mba.local/world"
    );
}

#[tokio::test]
async fn federation_delivery_roundtrip_preserves_thread_and_mixed_participants() {
    let a = store().await;
    let b = store().await;
    let root = prepare_wire_message(&a, json!({
        "from": "agent@world", "to": ["agent@b.local/world", "local/worker", "agent@c.local/world"],
        "body": {"message": "root"}
    }), "a.local").await.unwrap();
    assert_eq!(
        remote_hosts(&root, "a.local"),
        BTreeSet::from(["b.local".into(), "c.local".into()])
    );
    let (sent, _) = deliver_prepared(
        &a,
        &WireNotifier::new(),
        None,
        root.clone(),
        "a.local",
        &Default::default(),
    )
    .await
    .unwrap();
    assert_eq!(sent["notified"], 1);
    let received = prepare_wire_message(&b, envelope(&root, "a.local"), "b.local")
        .await
        .unwrap();
    let (incoming, _) = deliver_prepared(
        &b,
        &WireNotifier::new(),
        None,
        received,
        "b.local",
        &Default::default(),
    )
    .await
    .unwrap();
    assert_eq!(incoming["id"], root.id);
    assert_eq!(incoming["notified"], 1);
    let reply = prepare_wire_message(
        &b,
        json!({"from": "agent@world", "to": [],
        "reply_to": root.id, "body": {"message": "reply"}}),
        "b.local",
    )
    .await
    .unwrap();
    assert_eq!(reply.prev.as_deref(), Some(root.id.as_str()));
    assert_eq!(
        remote_hosts(&reply, "b.local"),
        BTreeSet::from(["a.local".into(), "c.local".into()])
    );
    assert!(reply.to.contains(&"agent@a.local/local/worker".to_string()));
    let reply_wire = envelope(&reply, "b.local");
    b.save_prepared(reply.clone()).await.unwrap();
    let back = prepare_wire_message(&a, reply_wire, "a.local")
        .await
        .unwrap();
    assert_eq!(back.prev, Some(root.id.clone()));
    assert_eq!(back.id, reply.id);
    let (delivered, _) = deliver_prepared(
        &a,
        &WireNotifier::new(),
        None,
        back,
        "a.local",
        &Default::default(),
    )
    .await
    .unwrap();
    assert_eq!(delivered["notified"], 2);
    assert_eq!(a.recv("agent@local/worker").await.unwrap().len(), 2);
    let thread = a.ancestor_chain(&reply.id).await.unwrap();
    assert_eq!(thread.len(), 2);
    assert_eq!(thread[0].id, root.id);
}

#[tokio::test]
async fn federation_delivery_collision_and_concurrent_redelivery() {
    let store = store().await;
    let id = uuid::Uuid::now_v7().to_string();
    let payload = json!({"id": id, "federation_from": "a.local",
        "from": "agent@world", "to": ["agent@world"], "body": {"message": "once"}});
    let first = prepare_wire_message(&store, payload.clone(), "b.local")
        .await
        .unwrap();
    let second = prepare_wire_message(&store, payload.clone(), "b.local")
        .await
        .unwrap();
    let (a, b) = tokio::join!(store.save_prepared(first), store.save_prepared(second));
    assert_ne!(a.unwrap().1, b.unwrap().1);
    let mut changed = payload;
    changed["body"]["message"] = "overwrite".into();
    let changed = prepare_wire_message(&store, changed, "b.local")
        .await
        .unwrap();
    assert!(
        store
            .save_prepared(changed)
            .await
            .unwrap_err()
            .to_string()
            .contains("collision")
    );
    let inbox = store.recv("agent@world").await.unwrap();
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].body["message"], "once");
}

#[tokio::test]
async fn federation_delivery_missing_parent_preserves_body_and_late_parent_deduplicates() {
    let store = store().await;
    let parent = WireMessage::new_root(
        "agent@peer.local/world",
        vec!["agent@world".into()],
        json!({}),
    );
    let payload = json!({"id": uuid::Uuid::now_v7().to_string(), "from": "agent@peer.local/world",
        "to": ["agent@world"], "reply_to": parent.id,
        "body": {"message": "keep", "reply_to_missing_prev": "user value"}});
    let rescued = prepare_wire_message(&store, payload.clone(), "own.local")
        .await
        .unwrap();
    assert_eq!(rescued.body["reply_to_missing_prev"], "user value");
    assert_eq!(rescued.body["reply_to_missing_prev_"], parent.id);
    store.save_prepared(rescued).await.unwrap();
    store.save_prepared(parent).await.unwrap();
    let duplicate = prepare_wire_message(&store, payload, "own.local")
        .await
        .unwrap();
    assert!(!store.save_prepared(duplicate).await.unwrap().1);
}

#[tokio::test]
async fn federation_delivery_local_self_send_remains_excluded() {
    let store = store().await;
    for from in ["agent@world", "agent@own.local/world"] {
        let response = send(
            &store,
            &WireNotifier::new(),
            &tokio::sync::Notify::new(),
            None,
            json!({"from":from, "to":["agent@daemon", "agent@own.local/world"], "body":{}}),
            "own.local",
            None,
        )
        .await
        .unwrap();
        assert_eq!(response["notified"], 0);
    }
    assert!(store.recv("agent@world").await.unwrap().is_empty());
}

async fn wire_peer(store: WiremsgStore, own: &'static str) -> unison::ServerHandle {
    use unison::network::channel::UnisonChannel;
    let server = unison::ProtocolServer::with_identity(own, "1", "test");
    server
        .register_channel("wire", move |_ctx, stream| {
            let store = store.clone();
            async move {
                let channel = UnisonChannel::new(stream);
                while let Ok(request) = channel.recv().await {
                    let payload = request.payload_as_value().unwrap();
                    let prepared = prepare_wire_message(&store, payload, own).await.unwrap();
                    let (response, _) = deliver_prepared(
                        &store,
                        &WireNotifier::new(),
                        None,
                        prepared,
                        own,
                        &Default::default(),
                    )
                    .await
                    .unwrap();
                    channel
                        .send_response(request.id, &request.method, &response)
                        .await?;
                }
                Ok(())
            }
        })
        .await;
    Arc::new(server).listener("[::1]:0").spawn().await.unwrap()
}

async fn discovery_hub(entries: Value) -> unison::ServerHandle {
    use unison::network::channel::UnisonChannel;
    let server = unison::ProtocolServer::with_identity("hub", "1", "test");
    server
        .register_channel("nodes", move |_ctx, stream| {
            let entries = entries.clone();
            async move {
                let channel = UnisonChannel::new(stream);
                while let Ok(request) = channel.recv().await {
                    channel
                        .send_response(request.id, &request.method, &json!({"nodes": entries}))
                        .await?;
                }
                Ok(())
            }
        })
        .await;
    Arc::new(server).listener("[::1]:0").spawn().await.unwrap()
}

#[tokio::test]
async fn federation_delivery_routes_over_quic_and_records_partial_failure() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let source = store().await;
    let target = store().await;
    let peer = wire_peer(target.clone(), "b.local").await;
    let hub = discovery_hub(json!([{
        "node_id": "b", "handle": "b.local", "name": "b", "registered_at": "",
        "endpoints": [peer.local_addr().to_string()], "connected": true
    }]))
    .await;
    let addr = hub.local_addr().to_string();
    let result = send(&source, &WireNotifier::new(), &tokio::sync::Notify::new(), None,
        json!({"from":"agent@world", "to":["agent@b.local/world", "agent@b.local/main", "agent@local", "agent@missing.local/world"],
            "body":{"message":"mixed"}}), "a.local", Some(HubRoute::detached(&addr))).await.unwrap();
    assert_eq!(result["status"], "partial");
    assert_eq!(result["notified"], 1);
    assert_eq!(result["federated"][0]["status"], "sent");
    assert_eq!(result["federated"][1]["status"], "unknown_or_failed");
    assert!(
        result["federated"][1]["error"]
            .as_str()
            .unwrap()
            .contains("registry")
    );
    assert_eq!(target.recv("agent@main").await.unwrap().len(), 1);
    let inbox = target.recv("agent@world").await.unwrap();
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].id, result["id"]);
    assert_eq!(inbox[0].from, "agent@a.local/world");
    assert_eq!(
        source
            .ancestor_chain(result["id"].as_str().unwrap())
            .await
            .unwrap()
            .len(),
        1
    );
    hub.shutdown().await.unwrap();
    peer.shutdown().await.unwrap();
}

#[tokio::test]
async fn federation_delivery_explicit_short_handle_retains_destination() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let source = store().await;
    let target = store().await;
    let peer = wire_peer(target.clone(), "short-peer").await;
    let hub = discovery_hub(json!([{
        "node_id": "b", "handle": "short-peer", "name": "b", "registered_at": "",
        "endpoints": [peer.local_addr().to_string()], "connected": true
    }]))
    .await;
    let addr = hub.local_addr().to_string();
    let result = send(
        &source,
        &WireNotifier::new(),
        &tokio::sync::Notify::new(),
        None,
        json!({"node":"short-peer", "from":"agent@world", "to":["agent@world", "agent@main"],
            "body":{"message":"explicit", "category":"command"}}),
        "short-source",
        Some(HubRoute::detached(&addr)),
    )
    .await
    .unwrap();
    assert_eq!(result["status"], "ok");
    assert_eq!(result["notified"], 0);
    let inbox = target.recv("agent@world").await.unwrap();
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].id, result["id"]);
    assert!(
        source
            .recv("agent@short-peer/world")
            .await
            .unwrap()
            .is_empty(),
        "送信控えを local inbox に配送しない"
    );
    assert!(
        source.unacked_commands().await.unwrap().is_empty(),
        "送信控えを local delivery actor に渡さない"
    );
    assert_eq!(target.recv("agent@main").await.unwrap().len(), 1);
    let reply = prepare_wire_message(
        &target,
        json!({"from":"agent@world", "to":[],
        "reply_to":result["id"], "body":{}}),
        "short-peer",
    )
    .await
    .unwrap();
    assert_eq!(
        remote_hosts(&reply, "short-peer"),
        BTreeSet::from(["short-source".into()])
    );
    let back = prepare_wire_message(
        &source,
        envelope_for_node(&reply, "short-peer", "short-source"),
        "short-source",
    )
    .await
    .unwrap();
    assert_eq!(back.prev.as_deref(), result["id"].as_str());
    assert!(back.to.contains(&"agent@world".to_string()));
    hub.shutdown().await.unwrap();
    peer.shutdown().await.unwrap();
}

#[tokio::test]
async fn federation_delivery_body_annotation_cannot_fake_missing_parent_provenance() {
    let store = store().await;
    let parent = store
        .send_root("agent@peer.local/world", &["agent@world".into()], json!({}))
        .await
        .unwrap();
    let mut root = WireMessage::new_root(
        "agent@peer.local/world",
        vec!["agent@world".into()],
        json!({"message": "m", "reply_to_missing_prev": parent.id}),
    );
    let id = root.id.clone();
    root.local_seq = 0;
    store.save_prepared(root).await.unwrap();
    let collision = prepare_wire_message(
        &store,
        json!({"id":id, "from":"agent@peer.local/world",
        "to":["agent@world"], "reply_to":parent.id, "body":{"message":"m"}}),
        "own.local",
    )
    .await
    .unwrap();
    assert!(
        store.save_prepared(collision).await.is_err(),
        "通常 root と救済 root の由来は異なる"
    );
}

#[tokio::test]
async fn federation_delivery_duplicate_outgoing_does_not_claim_remote_success() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let source = store().await;
    let hub = discovery_hub(json!([])).await;
    let addr = hub.local_addr().to_string();
    let payload = json!({"id":uuid::Uuid::now_v7().to_string(), "from":"agent@world",
        "to":["agent@missing.local/world"], "body":{}});
    let first = send(
        &source,
        &WireNotifier::new(),
        &tokio::sync::Notify::new(),
        None,
        payload.clone(),
        "own.local",
        Some(HubRoute::detached(&addr)),
    )
    .await
    .unwrap();
    assert_eq!(first["status"], "partial");
    let duplicate = send(
        &source,
        &WireNotifier::new(),
        &tokio::sync::Notify::new(),
        None,
        payload,
        "own.local",
        Some(HubRoute::detached(&addr)),
    )
    .await
    .unwrap();
    assert_ne!(duplicate["status"], "ok");
    assert_eq!(duplicate["duplicate"], true);
    hub.shutdown().await.unwrap();
}

#[tokio::test]
async fn federation_delivery_relay_legacy_sender_uses_transport_handle() {
    let store = store().await;
    let notifier = WireNotifier::new();
    let notify = tokio::sync::Notify::new();
    let own = super::super::hub_client::resolve_handle(None);
    let inbound = super::super::hub_client::RelayInbound {
        from: "peer.local".into(),
        payload: json!({"from":"agent@daemon", "to":[format!("agent@{own}/world")],
            "reply_to":"old-db-parent", "body":{"message":"legacy"}}),
    };
    let result = super::super::wire_ops::dispatch_relay(
        &store,
        &notifier,
        &notify,
        &inbound,
        &Default::default(),
        &Default::default(),
    )
    .await
    .unwrap();
    assert_eq!(result["notified"], 1);
    let messages = store.recv("agent@world").await.unwrap();
    assert_eq!(messages[0].from, "agent@peer.local/world");
    assert_eq!(messages[0].body["reply_to_missing_prev"], "old-db-parent");
    let invalid = super::super::hub_client::RelayInbound {
        from: "peer.local".into(),
        payload: json!("invalid"),
    };
    assert!(
        super::super::wire_ops::dispatch_relay(
            &store,
            &notifier,
            &notify,
            &invalid,
            &Default::default(),
            &Default::default()
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn federation_delivery_late_parent_reverse_save_order_is_idempotent() {
    let store = store().await;
    let parent = WireMessage::new_root(
        "agent@peer.local/world",
        vec!["agent@world".into()],
        json!({}),
    );
    let payload = json!({"id":uuid::Uuid::now_v7().to_string(), "from":"agent@peer.local/world",
        "to":["agent@world"], "reply_to":parent.id, "body":{"message":"same"}});
    let before = prepare_wire_message(&store, payload.clone(), "own.local")
        .await
        .unwrap();
    store.save_prepared(parent).await.unwrap();
    let after = prepare_wire_message(&store, payload, "own.local")
        .await
        .unwrap();
    store.save_prepared(after).await.unwrap();
    assert!(!store.save_prepared(before).await.unwrap().1);
}
