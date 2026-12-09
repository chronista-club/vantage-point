//! refresh_token の自動更新（Rotation OFF / ON、恒久失効と一時障害の分離、直列化）。

use super::tests::env_guard_async;
use super::*;

fn unix_now_for_test() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

pub(crate) fn expired_creds(access: &str, refresh: Option<&str>) -> Credentials {
    Credentials {
        access_token: access.to_string(),
        token_type: Some("Bearer".to_string()),
        expires_at: Some(unix_now_for_test() - 100),
        refresh_token: refresh.map(str::to_string),
        scope: Some("openid profile email offline_access".to_string()),
    }
}

/// Auth0 の Rotation OFF 時の実応答と同じ key 集合（refresh_token を含まない）。
const ROTATION_OFF_BODY: &str = r#"{"access_token":"new-at","expires_in":86400,"id_token":"idt","scope":"openid profile email offline_access","token_type":"Bearer"}"#;

pub(crate) struct MockTokenEndpoint {
    pub(crate) url: String,
    hits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

impl MockTokenEndpoint {
    fn hits(&self) -> usize {
        self.hits.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Drop for MockTokenEndpoint {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(crate) async fn mock_token_endpoint(status: u16, body: &'static str) -> MockTokenEndpoint {
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = hits.clone();
    let app = axum::Router::new().route(
        "/oauth/token",
        axum::routing::post(move || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                (
                    axum::http::StatusCode::from_u16(status).unwrap(),
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    body,
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    MockTokenEndpoint {
        url: format!("http://{addr}/oauth/token"),
        hits,
        task,
    }
}

/// credentials の置き場と token endpoint を test 用に差し替え、drop で戻す。ENV_LOCK 保持中に使う。
pub(crate) struct RefreshEnv {
    _dir: tempfile::TempDir,
}

impl RefreshEnv {
    pub(crate) fn new(token_endpoint: &str) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        // SAFETY: 呼び出し側が ENV_LOCK を保持している。
        unsafe {
            std::env::set_var("VP_CREDENTIALS_PATH", dir.path().join("credentials.json"));
            std::env::set_var("VP_OIDC_TOKEN_ENDPOINT", token_endpoint);
        }
        Self { _dir: dir }
    }
}

impl Drop for RefreshEnv {
    fn drop(&mut self) {
        // SAFETY: 呼び出し側が ENV_LOCK を保持している。
        unsafe {
            std::env::remove_var("VP_CREDENTIALS_PATH");
            std::env::remove_var("VP_OIDC_TOKEN_ENDPOINT");
        }
    }
}

fn stored(audience: &str) -> Credentials {
    read_credentials_for(audience)
        .expect("read")
        .expect("credential が残っている")
}

#[test]
fn has_refresh_token_rejects_missing_and_blank() {
    let mut c = expired_creds("at", Some("rt"));
    assert!(c.has_refresh_token());
    c.refresh_token = Some("   ".to_string());
    assert!(
        !c.has_refresh_token(),
        "空白だけの refresh_token は無いのと同じ"
    );
    c.refresh_token = None;
    assert!(!c.has_refresh_token());
}

#[test]
fn refreshed_credentials_inherit_omitted_fields_from_previous() {
    let prev = expired_creds("old-at", Some("rt-keep"));
    let omitted = TokenResponse {
        access_token: "new-at".to_string(),
        token_type: None,
        expires_in: Some(3600),
        refresh_token: None,
        scope: None,
    };
    let merged = omitted.into_refreshed_credentials(&prev);
    assert_eq!(merged.access_token, "new-at");
    assert_eq!(merged.refresh_token.as_deref(), Some("rt-keep"));
    assert_eq!(merged.token_type, prev.token_type);
    assert_eq!(merged.scope, prev.scope);
    assert!(merged.expires_at.unwrap() > unix_now_for_test());

    let blank = TokenResponse {
        access_token: "new-at".to_string(),
        token_type: None,
        expires_in: None,
        refresh_token: Some("  ".to_string()),
        scope: None,
    };
    assert_eq!(
        blank
            .into_refreshed_credentials(&prev)
            .refresh_token
            .as_deref(),
        Some("rt-keep"),
        "空白の refresh_token で既存を上書きしない"
    );

    let rotated = TokenResponse {
        access_token: "new-at".to_string(),
        token_type: Some("DPoP".to_string()),
        expires_in: None,
        refresh_token: Some("rt-rotated".to_string()),
        scope: Some("openid".to_string()),
    };
    let merged = rotated.into_refreshed_credentials(&prev);
    assert_eq!(merged.refresh_token.as_deref(), Some("rt-rotated"));
    assert_eq!(merged.token_type.as_deref(), Some("DPoP"));
    assert_eq!(merged.scope.as_deref(), Some("openid"));
}

#[test]
fn only_invalid_grant_with_client_error_status_counts_as_revoked() {
    let invalid_grant =
        r#"{"error":"invalid_grant","error_description":"Unknown or invalid refresh token."}"#;
    for status in [400, 401, 403] {
        assert!(
            is_revoked_refresh_failure(status, invalid_grant),
            "{status} + invalid_grant は恒久失効"
        );
    }
    for (status, body) in [
        (400, r#"{"error":"invalid_request"}"#),
        (401, r#"{"error":"invalid_client"}"#),
        (403, "<html>forbidden</html>"),
        (429, invalid_grant),
        (500, invalid_grant),
        (503, ""),
    ] {
        assert!(
            !is_revoked_refresh_failure(status, body),
            "{status} {body} は一時障害扱い（refresh_token を消さない）"
        );
    }
}

#[test]
fn status_label_distinguishes_refresh_pending_from_expired() {
    let now = unix_now_for_test();
    let refreshable = expired_creds("at", Some("rt"));
    assert_eq!(status_label(&refreshable, now), "valid   (refresh pending)");
    let dead = expired_creds("at", None);
    assert_eq!(status_label(&dead, now), "EXPIRED");
    let mut live = expired_creds("at", Some("rt"));
    live.expires_at = Some(now + 600);
    assert_eq!(status_label(&live, now), "valid   (10m left)");
}

// 回帰: Rotation OFF の応答で refresh_token: None に上書きし、2 回目の refresh が必ず EXPIRED になっていた。
#[tokio::test]
async fn refresh_without_rotation_keeps_refresh_token_across_two_cycles() {
    let _g = env_guard_async().await;
    let mock = mock_token_endpoint(200, ROTATION_OFF_BODY).await;
    let _env = RefreshEnv::new(&mock.url);
    save_credentials_for(DEFAULT_AUDIENCE, &expired_creds("old-at", Some("rt-keep")))
        .expect("seed");

    for cycle in 1..=2 {
        let got = credentials_refreshed_if_needed(DEFAULT_AUDIENCE, 300)
            .await
            .expect("ok");
        let CredentialState::Valid(c) = got else {
            panic!("{cycle} 回目の refresh は Valid を期待: {got:?}");
        };
        assert_eq!(c.access_token, "new-at");
        let saved = stored(DEFAULT_AUDIENCE);
        assert_eq!(
            saved.refresh_token.as_deref(),
            Some("rt-keep"),
            "{cycle} 回目の refresh 後も refresh_token を保持"
        );
        // 24h 後を模して、保存済み token を失効させる。
        let mut aged = saved;
        aged.expires_at = Some(unix_now_for_test() - 100);
        save_credentials_for(DEFAULT_AUDIENCE, &aged).expect("age");
    }
    assert_eq!(mock.hits(), 2);
}

#[tokio::test]
async fn refresh_with_rotation_adopts_new_refresh_token() {
    let _g = env_guard_async().await;
    let mock = mock_token_endpoint(
        200,
        r#"{"access_token":"new-at","expires_in":86400,"refresh_token":"rt-rotated","token_type":"Bearer"}"#,
    )
    .await;
    let _env = RefreshEnv::new(&mock.url);
    save_credentials_for(DEFAULT_AUDIENCE, &expired_creds("old-at", Some("rt-old"))).expect("seed");

    let got = credentials_refreshed_if_needed(DEFAULT_AUDIENCE, 300)
        .await
        .expect("ok");
    assert!(matches!(got, CredentialState::Valid(_)), "{got:?}");
    let saved = stored(DEFAULT_AUDIENCE);
    assert_eq!(saved.refresh_token.as_deref(), Some("rt-rotated"));
    assert_eq!(
        saved.scope.as_deref(),
        Some("openid profile email offline_access"),
        "応答に無い scope は既存値を引き継ぐ"
    );
}

#[tokio::test]
async fn refresh_invalid_grant_clears_refresh_token_and_stops_retrying() {
    let _g = env_guard_async().await;
    let mock = mock_token_endpoint(
        403,
        r#"{"error":"invalid_grant","error_description":"Unknown or invalid refresh token."}"#,
    )
    .await;
    let _env = RefreshEnv::new(&mock.url);
    save_credentials_for(
        DEFAULT_AUDIENCE,
        &expired_creds("old-at", Some("rt-revoked")),
    )
    .expect("seed");

    let got = credentials_refreshed_if_needed(DEFAULT_AUDIENCE, 300)
        .await
        .expect("ok");
    assert!(
        matches!(got, CredentialState::ExpiredUnrecoverable),
        "{got:?}"
    );
    let saved = stored(DEFAULT_AUDIENCE);
    assert_eq!(
        saved.refresh_token, None,
        "恒久失効した refresh_token は捨てる"
    );
    assert_eq!(saved.access_token, "old-at");

    let again = credentials_refreshed_if_needed(DEFAULT_AUDIENCE, 300)
        .await
        .expect("ok");
    assert!(matches!(again, CredentialState::ExpiredUnrecoverable));
    assert_eq!(
        mock.hits(),
        1,
        "失効が確定した後は token endpoint を叩かない"
    );
}

#[tokio::test]
async fn refresh_transient_failures_keep_refresh_token() {
    let _g = env_guard_async().await;
    for (status, body) in [
        (503, ""),
        (500, r#"{"error":"server_error"}"#),
        (429, r#"{"error":"too_many_requests"}"#),
        (400, r#"{"error":"invalid_request"}"#),
    ] {
        let mock = mock_token_endpoint(status, body).await;
        let _env = RefreshEnv::new(&mock.url);
        save_credentials_for(DEFAULT_AUDIENCE, &expired_creds("old-at", Some("rt-keep")))
            .expect("seed");
        let got = credentials_refreshed_if_needed(DEFAULT_AUDIENCE, 300)
            .await
            .expect("ok");
        assert!(
            matches!(got, CredentialState::RefreshDeferred),
            "{status}: 一時障害は恒久失効と区別して返す: {got:?}"
        );
        assert_eq!(
            stored(DEFAULT_AUDIENCE).refresh_token.as_deref(),
            Some("rt-keep"),
            "{status} は一時障害なので refresh_token を残す"
        );
        assert_eq!(mock.hits(), 1);
    }

    // 通信断（接続拒否）も一時障害。listen しない socket を bind したままにして、他の test に port を取らせない。
    let unlistened = tokio::net::TcpSocket::new_v4().unwrap();
    unlistened.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let closed = unlistened.local_addr().unwrap();
    let _env = RefreshEnv::new(&format!("http://{closed}/oauth/token"));
    save_credentials_for(DEFAULT_AUDIENCE, &expired_creds("old-at", Some("rt-keep")))
        .expect("seed");
    let got = credentials_refreshed_if_needed(DEFAULT_AUDIENCE, 300)
        .await
        .expect("ok");
    assert!(matches!(got, CredentialState::RefreshDeferred), "{got:?}");
    assert_eq!(
        stored(DEFAULT_AUDIENCE).refresh_token.as_deref(),
        Some("rt-keep"),
        "通信断で refresh_token を消さない"
    );
}

#[tokio::test]
async fn concurrent_refresh_of_same_audience_hits_endpoint_once() {
    let _g = env_guard_async().await;
    let mock = mock_token_endpoint(200, ROTATION_OFF_BODY).await;
    let _env = RefreshEnv::new(&mock.url);
    save_credentials_for(DEFAULT_AUDIENCE, &expired_creds("old-at", Some("rt-keep")))
        .expect("seed");

    let (a, b) = tokio::join!(
        credentials_refreshed_if_needed(DEFAULT_AUDIENCE, 300),
        credentials_refreshed_if_needed(DEFAULT_AUDIENCE, 300),
    );
    for got in [a.expect("ok"), b.expect("ok")] {
        let CredentialState::Valid(c) = got else {
            panic!("Valid を期待: {got:?}");
        };
        assert_eq!(c.access_token, "new-at");
    }
    assert_eq!(
        mock.hits(),
        1,
        "後続は lock 取得後に読み直し、更新済み token を使う"
    );
}

// 各 audience が自分の refresh_token を保ったまま両方更新されること。current_thread では同期の
// save が交錯しないので、lost update そのものではなく「並行に呼んでも結果が正しい」ことを固定する（lock の
// 有無は concurrent_refresh_of_same_audience_hits_endpoint_once が検出する）。
#[tokio::test]
async fn concurrent_refresh_of_hub_and_creo_keeps_both_updates() {
    let _g = env_guard_async().await;
    let mock = mock_token_endpoint(200, ROTATION_OFF_BODY).await;
    let _env = RefreshEnv::new(&mock.url);
    save_credentials_for(DEFAULT_AUDIENCE, &expired_creds("hub-old", Some("rt-hub")))
        .expect("seed hub");
    save_credentials_for(
        DEFAULT_CREO_AUDIENCE,
        &expired_creds("creo-old", Some("rt-creo")),
    )
    .expect("seed creo");

    let (hub, creo) = tokio::join!(
        credentials_refreshed_if_needed(DEFAULT_AUDIENCE, 300),
        credentials_refreshed_if_needed(DEFAULT_CREO_AUDIENCE, 300),
    );
    assert!(matches!(hub.expect("ok"), CredentialState::Valid(_)));
    assert!(matches!(creo.expect("ok"), CredentialState::Valid(_)));

    let hub = stored(DEFAULT_AUDIENCE);
    let creo = stored(DEFAULT_CREO_AUDIENCE);
    assert_eq!(hub.access_token, "new-at");
    assert_eq!(hub.refresh_token.as_deref(), Some("rt-hub"));
    assert_eq!(creo.access_token, "new-at");
    assert_eq!(creo.refresh_token.as_deref(), Some("rt-creo"));
    assert_eq!(mock.hits(), 2);
}
