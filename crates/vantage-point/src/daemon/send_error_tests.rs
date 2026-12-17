use super::*;
use serde_json::{Value, json};
use unison::{ProtocolClient, ServerHandle};

struct Fixture {
    handle: ServerHandle,
    client: ProtocolClient,
    port: u16,
}

impl Fixture {
    async fn start(state: Arc<DaemonState>) -> Self {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let server = ProtocolServer::with_identity("vp-daemon-test", "1.0.0", "test");
        register_daemon_channels(&server, &state).await;
        let handle = Arc::new(server).listener("[::1]:0").spawn().await.unwrap();
        let port = handle.local_addr().port();
        let client = ProtocolClient::insecure_localhost().unwrap();
        client
            .connect(&format!("quic://[::1]:{port}"))
            .await
            .unwrap();
        Self {
            handle,
            client,
            port,
        }
    }

    async fn channel(&self, name: &str) -> UnisonChannel {
        self.client.open_channel(name).await.unwrap()
    }

    async fn stop(self) {
        self.client.disconnect().await.unwrap();
        self.handle.shutdown().await.unwrap();
    }
}

async fn call(
    channel: &UnisonChannel,
    method: &str,
    payload: Value,
) -> Result<Value, NetworkError> {
    tokio::time::timeout(
        Duration::from_secs(5),
        channel.request::<Value, Value>(method, &payload),
    )
    .await
    .unwrap_or_else(|_| panic!("{method}: 応答が来ない（黙って捨てられた）"))
}

async fn refused(channel: &UnisonChannel, method: &str, payload: Value) -> String {
    match call(channel, method, payload).await {
        Ok(v) => panic!("{method}: 失敗が成功の frame で返った: {v}"),
        Err(NetworkError::Protocol(message)) => {
            assert!(
                message.starts_with("Request error: "),
                "{method}: Error frame でない Protocol error: {message}"
            );
            message
        }
        Err(e) => panic!("{method}: Error frame でない失敗: {e}"),
    }
}

fn error_frame_text(reason: &str) -> String {
    format!("Request error: {}", json!({ "error": reason }))
}

type FollowUp = Option<(&'static str, Value)>;

// Action Memory: mem_1ChqooXgc1iFTuXYMvxdWR
#[tokio::test]
async fn federation_delivery_direct_localizes_own_host_and_keeps_id() {
    let state = build_test_daemon_state_with_wire_store(Some(mem_wire_store().await)).await;
    let fx = Fixture::start(state.clone()).await;
    let channel = fx.channel("wire").await;
    let own = crate::daemon::hub_client::resolve_handle(None);
    let id = uuid::Uuid::now_v7().to_string();
    let response = call(
        &channel,
        "wire/send",
        json!({
            "id": id, "federation_from": "peer.local", "from": "agent@world",
            "to": [format!("agent@{own}/world")], "body": {"message": "direct"}
        }),
    )
    .await
    .unwrap();
    assert_eq!(response["id"], id);
    assert_eq!(response["notified"], 1);
    let messages = state
        .wiremsg_store
        .as_ref()
        .unwrap()
        .recv("agent@world")
        .await
        .unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].from, "agent@peer.local/world");
    fx.stop().await;
}

#[tokio::test]
async fn federation_delivery_auto_route_does_not_succeed_as_local_send() {
    let state = build_test_daemon_state_with_wire_store(Some(mem_wire_store().await)).await;
    let result = crate::daemon::federation_wire::send(
        state.wiremsg_store.as_ref().unwrap(),
        state.wire_notifier.as_ref().unwrap(),
        state.delivery_notify.as_ref().unwrap(),
        None,
        json!({
            "from": "agent@world", "to": ["agent@unregistered.invalid/world"],
            "body": {"message": "remote"}
        }),
        "own.local",
        None,
    )
    .await;
    assert!(
        result.is_err() || result.as_ref().unwrap()["status"] != "ok",
        "遠方配送の失敗をローカル保存成功に化けさせない: {result:?}"
    );
}

#[tokio::test]
async fn unknown_methods_are_refused_with_reason_and_the_channel_keeps_serving() {
    let fx = Fixture::start(build_test_daemon_state().await).await;
    let cases: Vec<(&str, String, FollowUp)> = vec![
        (
            "registry",
            "不明なメソッド: registry.no_such".into(),
            Some(("list", json!({}))),
        ),
        (
            "events",
            "不明なメソッド: events.no_such".into(),
            Some(("query", json!({}))),
        ),
        (
            "daemon-control",
            "不明なメソッド: daemon-control.no_such".into(),
            Some(("ping", json!({}))),
        ),
        (
            "link",
            "unknown link method: no_such".into(),
            Some(("surfaces", json!({}))),
        ),
        (
            "daemon-repo",
            "不明なメソッド: daemon-repo.no_such".into(),
            Some(("list", json!({}))),
        ),
        ("wire", "不明な wire channel method: no_such".into(), None),
    ];
    for (name, reason, follow_up) in cases {
        let channel = fx.channel(name).await;
        assert_eq!(
            refused(&channel, "no_such", json!({})).await,
            error_frame_text(&reason),
            "{name}"
        );
        if let Some((method, payload)) = follow_up {
            call(&channel, method, payload)
                .await
                .unwrap_or_else(|e| panic!("{name}.{method}: 断った後の request が通らない: {e}"));
        }
    }
    fx.stop().await;
}

#[tokio::test]
async fn handler_errors_are_refused_with_reason() {
    let fx = Fixture::start(build_test_daemon_state().await).await;
    let cases: Vec<(&str, &str, Value, &str)> = vec![
        ("events", "emit", json!({}), "kind は必須"),
        (
            "daemon-control",
            "repos/add",
            json!({ "path": "/tmp" }),
            "name is required",
        ),
        (
            "wire",
            "wire/send",
            json!({ "from": "agent@vp", "to": ["agent@nexus"], "body": {} }),
            "wire store not initialized",
        ),
        (
            "wire",
            "lane/session-changed",
            json!({}),
            "lane/session-changed: 'repo' (repo 名) required",
        ),
        (
            "link",
            "editor_set",
            json!({ "value": 1 }),
            "editor_set: id 必須",
        ),
    ];
    for (name, method, payload, reason) in cases {
        let channel = fx.channel(name).await;
        let message = refused(&channel, method, payload).await;
        assert!(
            message.contains(reason),
            "{name}.{method}: 理由が届かない: {message}"
        );
    }
    fx.stop().await;
}

#[tokio::test]
async fn repo_proxy_and_gui_relay_the_dispatch_failure_as_an_error_frame() {
    let fx = Fixture::start(build_test_daemon_state().await).await;
    let repo = tempfile::tempdir().unwrap();
    let key = crate::capability::normalize_path_key(repo.path());
    let not_started = error_frame_text(&format!("repo 未起動 (key={key})"));

    let channel = fx.channel("repo-proxy").await;
    assert_eq!(
        refused(&channel, "lanes_list", json!({})).await,
        error_frame_text("repo-proxy: non-empty repo_path required on first request")
    );

    let channel = fx.channel("repo-proxy").await;
    for _ in 0..2 {
        assert_eq!(
            refused(&channel, "lanes_list", json!({ "repo_path": repo.path() })).await,
            not_started
        );
    }

    let channel = fx.channel("gui").await;
    call(&channel, "subscribe", json!({ "repo_path": repo.path() }))
        .await
        .unwrap();
    for _ in 0..2 {
        assert_eq!(
            refused(
                &channel,
                "terminal_write",
                json!({ "lane": "x/lead", "data": "a" })
            )
            .await,
            not_started
        );
    }
    fx.stop().await;
}

async fn mem_wire_store() -> crate::capability::WiremsgStore {
    let db = crate::db::VpDb::connect_mem().await.expect("connect_mem");
    db.define_schema().await.expect("define_schema");
    crate::capability::WiremsgStore::new(Arc::new(db.inner().clone()))
        .await
        .expect("WiremsgStore::new")
}

async fn stored_messages(store: &crate::capability::WiremsgStore) -> usize {
    let mut res = store
        .db()
        .query("SELECT id FROM wire_messages")
        .await
        .expect("query");
    let rows: Vec<Value> = res.take(0).expect("take");
    rows.len()
}

/// 古い federation 相手は断られると同じ envelope を relay で送り直すので、
/// 断った時点で store に何も残っていないことが二重配送を防ぐ。
#[tokio::test]
async fn refused_wire_send_leaves_nothing_in_the_store() {
    let store = mem_wire_store().await;
    let fx =
        Fixture::start(build_test_daemon_state_with_wire_store(Some(store.clone())).await).await;
    let channel = fx.channel("wire").await;
    let rejected = [
        (
            json!({ "from": "agent", "to": ["agent@nexus"], "body": { "k": 1 } }),
            "bare",
        ),
        (
            json!({ "from": "agent@vp", "to": ["agent"], "body": { "k": 1 } }),
            "bare",
        ),
        (
            json!({ "to": ["agent@nexus"], "body": { "k": 1 } }),
            "'from' required",
        ),
        (
            json!({
                "from": "agent@vp", "to": ["agent@nexus"], "body": { "k": 1 },
                "id": "invalid-message-id"
            }),
            "UUID",
        ),
    ];
    for (envelope, reason) in rejected {
        let message = refused(&channel, "wire/send", envelope.clone()).await;
        assert!(message.contains(reason), "{envelope}: {message}");
    }
    assert_eq!(
        stored_messages(&store).await,
        0,
        "断った wire/send が残っている"
    );

    let sent = call(
        &channel,
        "wire/send",
        json!({ "from": "agent@vp", "to": ["agent@nexus"], "body": { "k": 1 } }),
    )
    .await
    .expect("正しい envelope は受け付ける");
    assert_eq!(sent["status"], "ok");
    assert_eq!(stored_messages(&store).await, 1);
    fx.stop().await;
}

async fn v088_direct_send(channel: &UnisonChannel, envelope: &Value) -> anyhow::Result<()> {
    use anyhow::Context;
    let resp: Value = channel
        .request("wire/send", envelope)
        .await
        .context("direct: wire/send request 失敗")?;
    if let Some(err) = resp.get("error") {
        anyhow::bail!("direct: 受信側 wire/send がエラー: {err}");
    }
    Ok(())
}

#[tokio::test]
async fn old_federation_peer_reads_the_refusal_as_err_with_reason() {
    let store = mem_wire_store().await;
    let fx =
        Fixture::start(build_test_daemon_state_with_wire_store(Some(store.clone())).await).await;
    let channel = fx.channel("wire").await;
    let error = v088_direct_send(
        &channel,
        &json!({ "from": "agent", "to": ["agent@nexus"], "body": { "k": 1 } }),
    )
    .await
    .expect_err("断られた送信は Err");
    assert!(format!("{error:#}").contains("bare"), "{error:#}");
    v088_direct_send(
        &channel,
        &json!({ "from": "agent@vp", "to": ["agent@nexus"], "body": { "k": 1 } }),
    )
    .await
    .expect("受け付けた送信は Ok");
    assert_eq!(stored_messages(&store).await, 1);
    fx.stop().await;
}

#[tokio::test]
async fn current_federation_direct_send_gets_after_send_with_reason() {
    let store = mem_wire_store().await;
    let fx =
        Fixture::start(build_test_daemon_state_with_wire_store(Some(store.clone())).await).await;
    let entry = crate::daemon::hub_client::NodeEntry {
        node_id: "target".into(),
        endpoints: vec![format!("[::1]:{}", fx.port)],
        handle: "target".into(),
        name: "target".into(),
        registered_at: String::new(),
        connected: true,
        ..Default::default()
    };
    let error = crate::daemon::dialer::wire_send_direct(
        &entry,
        &json!({ "from": "agent", "to": ["agent@nexus"], "body": { "k": 1 } }),
    )
    .await
    .expect_err("断られた送信は Err");
    assert!(
        matches!(error, crate::daemon::dialer::DirectSendError::AfterSend(_)),
        "{error:?}"
    );
    assert!(error.to_string().contains("bare"), "{error}");
    assert_eq!(stored_messages(&store).await, 0);
    fx.stop().await;
}

#[tokio::test]
async fn current_clients_receive_the_reason() {
    let fx = Fixture::start(build_test_daemon_state().await).await;
    let repo = tempfile::tempdir().unwrap();

    let error = crate::commands::process_client::daemon_repo_request(
        fx.port,
        repo.path().to_str().unwrap(),
        "lanes_list",
        json!({}),
    )
    .await
    .expect_err("未起動 repo は Err");
    assert!(format!("{error:#}").contains("repo 未起動"), "{error:#}");

    let control = crate::daemon::client::DaemonControlClient::connect(fx.port, 1)
        .await
        .unwrap();
    let error = control
        .repos_stop("no-such-repo-send-error-test")
        .await
        .expect_err("未登録 repo の停止は Err");
    assert!(
        format!("{error:#}").contains("Repo not found: no-such-repo-send-error-test"),
        "{error:#}"
    );

    let events = crate::daemon::client::DaemonClient::connect(fx.port, 1)
        .await
        .unwrap();
    let error = events
        .events_emit("", None, Value::Null)
        .await
        .expect_err("kind 無しの emit は Err");
    assert!(format!("{error:#}").contains("kind は必須"), "{error:#}");
    fx.stop().await;
}
