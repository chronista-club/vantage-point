use super::auth::tests::{OWNER, TestIdp, claims, verifier};
use super::*;
use serde_json::{Value, json};
use unison::ProtocolClient;
use unison::network::NetworkError;

struct Fixture {
    listener: RemoteListener,
    idp: Arc<TestIdp>,
    dir: tempfile::TempDir,
}

async fn fixture() -> Fixture {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    let state = crate::daemon::server::build_test_daemon_state().await;
    let idp = TestIdp::new("k1");
    let tls = tls::load_or_create(dir.path()).unwrap();
    let listener = listen(&state, "[::1]:0", &tls, verifier(&idp, dir.path()))
        .await
        .unwrap();
    Fixture { listener, idp, dir }
}

impl Fixture {
    fn url(&self) -> String {
        format!("quic://[::1]:{}", self.listener.info.port)
    }

    async fn authenticated(&self, credential: &str) -> Result<ProtocolClient, NetworkError> {
        let client = ProtocolClient::insecure_localhost().unwrap();
        client
            .connect_with_credential(&self.url(), credential.as_bytes())
            .await?;
        Ok(client)
    }
}

async fn request(client: &ProtocolClient, channel: &str, method: &str) -> Result<Value, String> {
    let channel = client
        .open_channel(channel)
        .await
        .map_err(|e| e.to_string())?;
    tokio::time::timeout(Duration::from_secs(5), channel.request(method, &json!({})))
        .await
        .expect("拒否は timeout ではなく応答で返る")
        .map_err(|e: NetworkError| e.to_string())
}

#[tokio::test]
async fn unauthenticated_client_is_refused_on_every_channel() {
    let fx = fixture().await;
    let client = ProtocolClient::insecure_localhost().unwrap();
    client.connect(&fx.url()).await.unwrap();
    let identity = client.server_identity().await.unwrap();
    let names: Vec<_> = identity
        .channels
        .iter()
        .map(|c| c.name.as_str())
        .filter(|name| *name != AUTH_CHANNEL_NAME)
        .collect();
    for expected in [
        "daemon-control",
        "wire",
        "gui",
        "repo-proxy",
        "unison.discovery",
    ] {
        assert!(names.contains(&expected), "{expected} が無い: {names:?}");
    }
    for name in names {
        let error = request(&client, name, "lanes/list").await.unwrap_err();
        assert!(error.contains("unauthenticated"), "{name}: {error}");
    }
}

#[tokio::test]
async fn owner_jwt_opens_daemon_control() {
    let fx = fixture().await;
    let token = fx.idp.sign("k1", &claims(OWNER));
    let client = fx.authenticated(&token).await.unwrap();
    request(&client, "daemon-control", "lanes/list")
        .await
        .unwrap();
}

#[tokio::test]
async fn failed_authentication_leaves_the_connection_locked() {
    let fx = fixture().await;
    let token = fx.idp.sign("k1", &claims("auth0|other"));
    let client = ProtocolClient::insecure_localhost().unwrap();
    let denied = client
        .connect_with_credential(&fx.url(), token.as_bytes())
        .await;
    assert!(denied.is_err());
    let error = request(&client, "daemon-control", "lanes/list")
        .await
        .unwrap_err();
    assert!(error.contains("unauthenticated"), "{error}");

    // 同じ接続のまま認証し直せる（期限切れの JWT を更新する client の道）。
    let token = fx.idp.sign("k1", &claims(OWNER));
    let auth = client.open_channel(AUTH_CHANNEL_NAME).await.unwrap();
    let result: Value = auth
        .request(
            unison::network::AUTHENTICATE_METHOD,
            &json!({"credential": token.as_bytes()}),
        )
        .await
        .unwrap();
    assert_eq!(result["ok"], true);
    request(&client, "daemon-control", "lanes/list")
        .await
        .unwrap();
}

#[tokio::test]
async fn revoked_pairing_cannot_open_new_channels_on_a_live_connection() {
    let fx = fixture().await;
    let path = pairing::path(fx.dir.path());
    let credential = pairing::load_or_create(&path).unwrap().credential();
    let client = fx.authenticated(&credential).await.unwrap();
    request(&client, "daemon-control", "lanes/list")
        .await
        .unwrap();
    pairing::revoke(&path).unwrap();
    let error = request(&client, "daemon-control", "lanes/list")
        .await
        .unwrap_err();
    assert!(error.contains("unauthenticated"), "{error}");
    assert!(fx.authenticated(&credential).await.is_err());
}

#[tokio::test]
async fn presented_certificate_matches_the_advertised_fingerprint() {
    use rustls::pki_types::pem::PemObject;
    let fx = fixture().await;
    let cert =
        rustls::pki_types::CertificateDer::from_pem_file(fx.dir.path().join("remote-tls.crt.pem"))
            .unwrap();
    assert_eq!(tls::cert_sha256(&cert), fx.listener.info.cert_sha256);
    // この証明書だけを信頼する client で handshake が通る = listener が実際に提示している。
    let transport = unison::network::quic::QuicClient::builder()
        .trust_anchors(unison::network::TrustAnchors::Custom(vec![cert]))
        .build()
        .unwrap();
    ProtocolClient::new(transport)
        .connect(&fx.url())
        .await
        .unwrap();
}

#[test]
fn remote_port_defaults_to_next_and_rejects_collisions() {
    assert_eq!(resolve_port(32000, None).unwrap(), 32001);
    assert_eq!(resolve_port(32100, Some(" ")).unwrap(), 32101);
    assert_eq!(resolve_port(32000, Some("40000")).unwrap(), 40000);
    for bad in ["32000", "0", "abc", "70000"] {
        assert!(resolve_port(32000, Some(bad)).is_err(), "{bad}");
    }
    assert!(resolve_port(u16::MAX, None).is_err());
}

#[test]
fn endpoints_put_lan_before_tailscale_and_drop_unreachable() {
    let addrs = [
        "127.0.0.1",
        "169.254.1.1",
        "100.100.1.2",
        "192.168.1.5",
        "fe80::1",
        "192.168.1.5",
    ];
    let got = reachable_ipv4(addrs.iter().map(|a| a.parse().unwrap()).collect());
    let got: Vec<_> = got.iter().map(ToString::to_string).collect();
    assert_eq!(got, ["192.168.1.5", "100.100.1.2"]);
}
