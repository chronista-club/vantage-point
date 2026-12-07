use vantage_point::daemon::hub_client::{self, HubClient};

#[tokio::test]
#[ignore = "実 chronista-hub の起動が前提（CHRONISTA_HUB_ADDR で addr 指定）"]
async fn register_then_discover_roundtrip() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let addr = hub_client::hub_addr()
        .expect("CHRONISTA_HUB_ADDR を設定して hub を起動した状態で実行すること");

    let handle = "vp-e2e-daemon";
    let name = "VP e2e Daemon";
    let node_id = "nd_e2e-test";
    let endpoints = vec!["[2001:db8::1]:32000".to_string()];

    let client = HubClient::connect(&addr, 5).await.expect("hub 接続に失敗");

    let entry = client
        .register(node_id, &endpoints, handle, name)
        .await
        .expect("register 失敗");
    assert_eq!(entry.handle, handle, "register が返す handle が一致しない");
    assert!(
        !entry.registered_at.is_empty(),
        "registered_at が空（hub が timestamp を返していない）"
    );

    let nodes = client.discover().await.expect("discover 失敗");
    assert!(
        nodes.iter().any(|w| w.handle == handle),
        "discover 結果に自身の handle が見つからない: {nodes:?}"
    );

    println!(
        "✅ e2e OK: handle={handle} registered_at={} discover={} 件",
        entry.registered_at,
        nodes.len()
    );
}
