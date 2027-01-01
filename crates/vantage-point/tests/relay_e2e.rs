use std::time::Duration;

use serde_json::json;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use vantage_point::daemon::hub_client::{self, HubClient};

#[tokio::test]
#[ignore = "実 chronista-hub の起動が前提（CHRONISTA_HUB_ADDR で addr 指定）"]
async fn relay_source_to_target_roundtrip() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let addr = hub_client::hub_addr()
        .expect("CHRONISTA_HUB_ADDR を設定して hub を起動した状態で実行すること");

    let target_node = "nd_relay-target";
    let source_node = "nd_relay-source";

    let (tx, mut rx) = mpsc::unbounded_channel();
    let target = HubClient::connect_with_inbound(&addr, 5, move |inbound| {
        let tx = tx.clone();
        async move {
            let _ = tx.send(inbound);
        }
    })
    .await
    .expect("target: connect_with_inbound 失敗");
    target
        .register(target_node, &[], "vp-relay-target", "VP relay target")
        .await
        .expect("target: register 失敗");

    // hub が target を引けるよう、register の応答を待ってから dial する。
    let source = HubClient::connect(&addr, 5)
        .await
        .expect("source: connect 失敗");
    source
        .register(source_node, &[], "vp-relay-source", "VP relay source")
        .await
        .expect("source: register 失敗");

    let dial = source
        .dial_relay(target_node, source_node)
        .await
        .expect("source: dial_relay 失敗（target が registry に居て established を返すこと）");
    assert_eq!(dial.target(), target_node);

    let payload = json!({ "kind": "ping", "n": 42 });
    dial.send(&payload)
        .await
        .expect("source: relay data 送信失敗");

    let got = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("target が relay data を受信しなかった（タイムアウト）")
        .expect("inbound channel が閉じた");

    assert_eq!(got.from, source_node, "送信元 node_id が一致しない");
    assert_eq!(got.payload, payload, "forward された payload が一致しない");

    println!(
        "✅ relay e2e OK: {} → hub → {} （payload={}）",
        source_node, target_node, got.payload
    );
}

#[tokio::test]
#[ignore = "実 chronista-hub の起動が前提（CHRONISTA_HUB_ADDR で addr 指定）"]
async fn run_hub_federation_resident_relay_target() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let addr = hub_client::hub_addr()
        .expect("CHRONISTA_HUB_ADDR を設定して hub を起動した状態で実行すること");

    let target_node = "nd_resident-target";
    let target_handle = "vp-resident-target";

    let shutdown = CancellationToken::new();
    let status = hub_client::HubFederationStatus::new();
    let daemons_cache = hub_client::HubNodesCache::new();
    let auth = hub_client::HubAuthStatus::new();
    let driver = tokio::spawn(hub_client::run_hub_federation(
        addr.clone(),
        target_node.to_string(),
        vec![],
        target_handle.to_string(),
        "VP resident target".to_string(),
        status.clone(),
        daemons_cache.clone(),
        auth,
        vantage_point::daemon::hub_relay::HubRelaySession::new(),
        shutdown.clone(),
        |_inbound| async {},
        None,
    ));

    let source_node = "nd_resident-source";
    let source = HubClient::connect(&addr, 5)
        .await
        .expect("source: connect 失敗");
    source
        .register(source_node, &[], "vp-resident-source", "VP resident source")
        .await
        .expect("source: register 失敗");

    let mut seen = false;
    for _ in 0..50 {
        let nodes = source.discover().await.expect("source: discover 失敗");
        if nodes.iter().any(|w| w.handle == target_handle) {
            seen = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        seen,
        "常駐 target が registry に現れなかった（run_hub_federation の register 未完）"
    );

    assert_eq!(
        status.get(),
        hub_client::HubFederationState::Connected,
        "run_hub_federation の status が Connected に遷移していない"
    );

    // available nodes cache に**自 daemon は決して混入しない**（available_nodes の意味論 =
    // 「hub の向こうに誰がいるか」）。cache が空か populated かは discover tick の timing 次第
    // なので断定しない（初回 discover は接続直後、以降 45s 周期）。
    assert!(
        daemons_cache
            .get()
            .iter()
            .all(|w| w.handle != target_handle),
        "nodes cache に自 daemon (handle={target_handle}) が混入している"
    );

    let dial = source
        .dial_relay(target_node, source_node)
        .await
        .expect("常駐 target への dial_relay が established を返さなかった");
    assert_eq!(dial.target(), target_node);
    dial.send(&json!({ "resident": true }))
        .await
        .expect("relay data 送信失敗");

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), driver).await;

    println!(
        "✅ resident relay target OK: run_hub_federation が {} を register + relay target inbound を常駐提供",
        target_handle
    );
}
