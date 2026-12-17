use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::timeout;
use unison::network::MessageType;
use unison::network::channel::UnisonChannel;
use unison::{ProtocolServer, ServerHandle};
use vantage_point::daemon::dialer;
use vantage_point::daemon::hub_client::NodeEntry;

async fn start_wire_target(tx: mpsc::Sender<Value>) -> anyhow::Result<(ServerHandle, u16)> {
    let server = ProtocolServer::with_identity("direct-e2e-target", "1.0.0", "test");
    server
        .register_channel("wire", move |_ctx, stream| {
            let tx = tx.clone();
            async move {
                let channel: UnisonChannel = UnisonChannel::new(stream);
                loop {
                    let msg = match channel.recv().await {
                        Ok(msg) => msg,
                        Err(_) => break,
                    };
                    if msg.msg_type != MessageType::Request {
                        continue;
                    }
                    let payload = msg.payload_as_value().unwrap_or_default();
                    let sent = if msg.method == "wire/send" {
                        let _ = tx.send(payload).await;
                        channel
                            .send_response(msg.id, &msg.method, &json!({ "ok": true }))
                            .await
                    } else {
                        let reason = format!("unknown method: {}", msg.method);
                        channel
                            .send_error(msg.id, &msg.method, &json!({ "error": reason }))
                            .await
                    };
                    if sent.is_err() {
                        break;
                    }
                }
                Ok(())
            }
        })
        .await;
    let handle = std::sync::Arc::new(server)
        .listener("[::1]:0")
        .spawn()
        .await?;
    let port = handle.local_addr().port();
    Ok((handle, port))
}

#[tokio::test]
#[ignore = "medium: 実 QUIC/UDP loopback を張る（hub は不要）"]
async fn direct_race_delivers_wire_envelope_despite_dead_decoy() -> anyhow::Result<()> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();

    let (rx_tx, mut rx) = mpsc::channel::<Value>(4);
    let (handle, port) = start_wire_target(rx_tx).await?;

    let entry = NodeEntry {
        node_id: "nd_direct-e2e".to_string(),
        endpoints: vec!["[::1]:1".to_string(), format!("[::1]:{port}")],
        handle: "direct-e2e".to_string(),
        name: "direct e2e target".to_string(),
        registered_at: String::new(),
        connected: false,
        ..Default::default()
    };
    let envelope = json!({ "from": "lane@src", "to": "lane@dst", "body": "hello via direct" });

    let t0 = Instant::now();
    dialer::wire_send_direct(&entry, &envelope).await?;
    let elapsed = t0.elapsed();

    let received = timeout(Duration::from_secs(5), rx.recv())
        .await?
        .expect("target が wire/send payload を受信するはず");
    assert_eq!(received, envelope, "envelope が direct 経路で無変形に届く");
    assert!(
        elapsed < Duration::from_millis(1500),
        "race は deadline 内に live を掴む（elapsed={elapsed:?}）"
    );

    handle.shutdown().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "medium: 実 QUIC/UDP loopback を張る（hub は不要）"]
async fn direct_all_dead_fails_bounded() -> anyhow::Result<()> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();

    let entry = NodeEntry {
        node_id: "nd_direct-dead".to_string(),
        endpoints: vec!["[::1]:1".to_string()],
        handle: "direct-dead".to_string(),
        name: "dead target".to_string(),
        registered_at: String::new(),
        connected: false,
        ..Default::default()
    };
    let envelope = json!({ "body": "never delivered" });

    let t0 = Instant::now();
    let res = dialer::wire_send_direct(&entry, &envelope).await;
    let elapsed = t0.elapsed();

    assert!(res.is_err(), "全滅は Err（caller が relay floor に落とす）");
    assert!(
        elapsed < Duration::from_secs(3),
        "全滅判定は有界（elapsed={elapsed:?}）"
    );
    Ok(())
}
