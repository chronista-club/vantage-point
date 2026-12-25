//! `unison.auth` の credential 検証。通す理由が揃わない限り `None`（fail-closed）。

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use jsonwebtoken::jwk::{AlgorithmParameters, Jwk, JwkSet, KeyAlgorithm, PublicKeyUse};
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use tokio::sync::{Mutex, RwLock};
use tokio::time::Instant;

use super::pairing;
use crate::commands::auth::{DEFAULT_AUDIENCE, creo_audience, read_credentials_for};

// 認証の根拠なので env では差し替えさせない。test は `JwksProvider` を注入する。
const ISSUER: &str = "https://id.creo-memories.in/";
const JWKS_URL: &str = "https://id.creo-memories.in/.well-known/jwks.json";

const MAX_CREDENTIAL_BYTES: usize = 16 * 1024;
const CLOCK_SKEW_SECS: u64 = 60;
const JWKS_TIMEOUT: Duration = Duration::from_secs(5);
const JWKS_MAX_AGE: Duration = Duration::from_secs(60 * 60);
/// 未認証の相手がでたらめな `kid` で叩いても、IdP への fetch はこの間隔に 1 回まで。
const JWKS_MIN_INTERVAL: Duration = Duration::from_secs(10);

pub(crate) trait JwksProvider: Send + Sync {
    fn fetch(&self) -> Pin<Box<dyn Future<Output = Result<JwkSet>> + Send + '_>>;
}

pub(crate) struct HttpJwksProvider {
    client: reqwest::Client,
}

impl HttpJwksProvider {
    pub(crate) fn new() -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(JWKS_TIMEOUT)
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self { client })
    }
}

impl JwksProvider for HttpJwksProvider {
    fn fetch(&self) -> Pin<Box<dyn Future<Output = Result<JwkSet>> + Send + '_>> {
        Box::pin(async move {
            let response = self.client.get(JWKS_URL).send().await?;
            Ok(response.error_for_status()?.json().await?)
        })
    }
}

#[derive(Default)]
struct CachedKeys {
    by_kid: HashMap<String, DecodingKey>,
    fetched_at: Option<Instant>,
}

struct JwksCache {
    provider: Arc<dyn JwksProvider>,
    keys: RwLock<CachedKeys>,
    /// 最後に fetch を試みた時刻。fetch 中は握るが、`keys` は塞がないので、期限内の鍵にある `kid` は待たされない。
    last_attempt: Mutex<Option<Instant>>,
}

impl JwksCache {
    fn new(provider: Arc<dyn JwksProvider>) -> Self {
        Self {
            provider,
            keys: RwLock::default(),
            last_attempt: Mutex::default(),
        }
    }

    async fn key(&self, kid: &str) -> Option<DecodingKey> {
        {
            let keys = self.keys.read().await;
            let fresh = keys
                .fetched_at
                .is_some_and(|at| at.elapsed() < JWKS_MAX_AGE);
            if fresh && let Some(key) = keys.by_kid.get(kid) {
                return Some(key.clone());
            }
        }
        self.refresh().await;
        // 期限切れでも取り直せなかった時は手元の鍵を使う（IdP に届かない間も LAN 内で使えるように）。
        self.keys.read().await.by_kid.get(kid).cloned()
    }

    async fn refresh(&self) {
        let mut last_attempt = self.last_attempt.lock().await;
        if last_attempt.is_some_and(|at| at.elapsed() < JWKS_MIN_INTERVAL) {
            return;
        }
        *last_attempt = Some(Instant::now());
        match self.provider.fetch().await {
            Ok(set) => {
                let by_kid: HashMap<_, _> = set.keys.iter().filter_map(rs256_key).collect();
                if by_kid.is_empty() {
                    tracing::warn!("Creo ID の JWKS に RS256 の鍵がありません");
                    return;
                }
                *self.keys.write().await = CachedKeys {
                    by_kid,
                    fetched_at: Some(Instant::now()),
                };
            }
            Err(e) => tracing::warn!("Creo ID の JWKS を取得できません: {e:#}"),
        }
    }
}

fn rs256_key(jwk: &Jwk) -> Option<(String, DecodingKey)> {
    let usable = matches!(jwk.algorithm, AlgorithmParameters::RSA(_))
        && matches!(jwk.common.key_algorithm, None | Some(KeyAlgorithm::RS256))
        && matches!(
            jwk.common.public_key_use,
            None | Some(PublicKeyUse::Signature)
        );
    if !usable {
        return None;
    }
    Some((jwk.common.key_id.clone()?, DecodingKey::from_jwk(jwk).ok()?))
}

/// 認証を通った相手。以後のチャネル open のたびに、まだ有効かを引き直すための根拠を持つ。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RemotePrincipal {
    Owner { sub: String, exp: u64 },
    Paired { digest: [u8; 32] },
}

type OwnerSub = Arc<dyn Fn() -> Option<String> + Send + Sync>;

pub(crate) struct RemoteVerifier {
    owner_sub: OwnerSub,
    jwks: JwksCache,
    pair_path: PathBuf,
}

impl RemoteVerifier {
    pub(crate) fn new(
        owner_sub: OwnerSub,
        provider: Arc<dyn JwksProvider>,
        pair_path: PathBuf,
    ) -> Self {
        Self {
            owner_sub,
            jwks: JwksCache::new(provider),
            pair_path,
        }
    }

    pub(crate) async fn verify(&self, credential: &[u8]) -> Option<RemotePrincipal> {
        if credential.len() > MAX_CREDENTIAL_BYTES {
            return None;
        }
        let credential = std::str::from_utf8(credential).ok()?;
        if let Some(secret) = credential.strip_prefix(pairing::CREDENTIAL_PREFIX) {
            let digest = pairing::secret_digest(secret);
            return self
                .pairing_is_current(&digest)
                .then_some(RemotePrincipal::Paired { digest });
        }
        match self.verify_jwt(credential).await {
            Ok(principal) => Some(principal),
            Err(e) => {
                tracing::warn!("Remote: Creo ID JWT を拒否: {e:#}");
                None
            }
        }
    }

    /// JWT の期限切れ / logout / 別アカウントへの login / `vp remote revoke` の後に、残った接続から新しいチャネルを開かせない。
    pub(crate) fn is_current(&self, principal: &RemotePrincipal) -> bool {
        match principal {
            RemotePrincipal::Owner { sub, exp } => {
                (self.owner_sub)().as_ref() == Some(sub)
                    && jsonwebtoken::get_current_timestamp() <= exp.saturating_add(CLOCK_SKEW_SECS)
            }
            RemotePrincipal::Paired { digest } => self.pairing_is_current(digest),
        }
    }

    fn pairing_is_current(&self, digest: &[u8; 32]) -> bool {
        match pairing::load(&self.pair_path) {
            Ok(Some(pairing)) => {
                aws_lc_rs::constant_time::verify_slices_are_equal(digest, &pairing.digest()).is_ok()
            }
            Ok(None) => false,
            Err(e) => {
                tracing::warn!("Remote: ペアリングトークンを読めないので拒否: {e:#}");
                false
            }
        }
    }

    async fn verify_jwt(&self, token: &str) -> Result<RemotePrincipal> {
        let owner = (self.owner_sub)()
            .context("この Mac は未ログイン（`vp auth login` で本人を登録してください）")?;
        let header = jsonwebtoken::decode_header(token)?;
        anyhow::ensure!(header.alg == Algorithm::RS256, "alg が RS256 ではない");
        let kid = header.kid.context("kid が無い")?;
        let key = self
            .jwks
            .key(&kid)
            .await
            .context("kid に合う公開鍵が無い")?;

        let mut validation = Validation::new(Algorithm::RS256);
        validation.leeway = CLOCK_SKEW_SECS;
        validation.validate_nbf = true;
        validation.set_issuer(&[ISSUER]);
        validation.set_audience(&[DEFAULT_AUDIENCE]);
        validation.sub = Some(owner);
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);

        #[derive(serde::Deserialize)]
        struct Claims {
            sub: String,
            exp: u64,
        }
        let claims = jsonwebtoken::decode::<Claims>(token, &key, &validation)?.claims;
        Ok(RemotePrincipal::Owner {
            sub: claims.sub,
            exp: claims.exp,
        })
    }
}

/// この Mac に login 済みの本人。自分の credentials ファイルの中身なので署名は見ない。
pub(crate) fn local_owner_sub() -> Option<String> {
    [DEFAULT_AUDIENCE.to_string(), creo_audience()]
        .iter()
        .find_map(|audience| {
            let credentials = read_credentials_for(audience).ok().flatten()?;
            unverified_sub(&credentials.access_token)
        })
}

fn unverified_sub(token: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Claims {
        sub: String,
    }
    let claims = jsonwebtoken::dangerous::insecure_decode::<Claims>(token)
        .ok()?
        .claims;
    (!claims.sub.is_empty()).then_some(claims.sub)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use aws_lc_rs::encoding::AsDer;
    use aws_lc_rs::rsa::{KeyPair, KeySize};
    use aws_lc_rs::signature::KeyPair as _;
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use jsonwebtoken::{EncodingKey, Header};
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicUsize, Ordering};

    pub(crate) const OWNER: &str = "auth0|owner";

    pub(crate) struct TestIdp {
        key: EncodingKey,
        jwks: std::sync::Mutex<Option<JwkSet>>,
        pub(crate) fetches: AtomicUsize,
    }

    impl TestIdp {
        pub(crate) fn new(kid: &str) -> Arc<Self> {
            let pair = KeyPair::generate(KeySize::Rsa2048).unwrap();
            let b64 = |bytes: &[u8]| URL_SAFE_NO_PAD.encode(bytes);
            let public = pair.public_key();
            let jwks = json!({"keys": [{
                "kty": "RSA", "alg": "RS256", "use": "sig", "kid": kid,
                "n": b64(public.modulus().big_endian_without_leading_zero()),
                "e": b64(public.exponent().big_endian_without_leading_zero()),
            }]});
            // jsonwebtoken は PKCS#1 DER を取るので、PKCS#8 PEM 経由で渡す。
            let der = pair.as_der().unwrap();
            let pem = format!(
                "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
                base64::engine::general_purpose::STANDARD.encode(der.as_ref())
            );
            Arc::new(Self {
                key: EncodingKey::from_rsa_pem(pem.as_bytes()).unwrap(),
                jwks: std::sync::Mutex::new(Some(serde_json::from_value(jwks).unwrap())),
                fetches: AtomicUsize::new(0),
            })
        }

        pub(crate) fn sign(&self, kid: &str, claims: &Value) -> String {
            let mut header = Header::new(Algorithm::RS256);
            header.kid = Some(kid.into());
            jsonwebtoken::encode(&header, claims, &self.key).unwrap()
        }
    }

    impl JwksProvider for TestIdp {
        fn fetch(&self) -> Pin<Box<dyn Future<Output = Result<JwkSet>> + Send + '_>> {
            self.fetches.fetch_add(1, Ordering::SeqCst);
            let result = self.jwks.lock().unwrap().clone().context("offline");
            Box::pin(async move { result })
        }
    }

    pub(crate) fn claims(sub: &str) -> Value {
        json!({
            "iss": ISSUER,
            "aud": [DEFAULT_AUDIENCE, "https://example.invalid/userinfo"],
            "sub": sub,
            "exp": chrono::Utc::now().timestamp() + 3600,
        })
    }

    pub(crate) fn verifier(idp: &Arc<TestIdp>, dir: &std::path::Path) -> RemoteVerifier {
        RemoteVerifier::new(
            Arc::new(|| Some(OWNER.to_string())),
            idp.clone(),
            pairing::path(dir),
        )
    }

    fn with(mut claims: Value, key: &str, value: Value) -> Value {
        claims[key] = value;
        claims
    }

    fn without(mut claims: Value, key: &str) -> Value {
        claims.as_object_mut().unwrap().remove(key);
        claims
    }

    #[tokio::test]
    async fn jwt_passes_only_for_the_local_owner_with_valid_claims() {
        let dir = tempfile::tempdir().unwrap();
        let idp = TestIdp::new("k1");
        let verifier = verifier(&idp, dir.path());
        let now = chrono::Utc::now().timestamp();
        let ok = claims(OWNER);
        let cases = [
            ("本人", ok.clone(), true),
            (
                "aud が単一文字列",
                with(ok.clone(), "aud", json!(DEFAULT_AUDIENCE)),
                true,
            ),
            (
                "skew 内の期限切れ",
                with(ok.clone(), "exp", json!(now - 30)),
                true,
            ),
            ("別人", claims("auth0|other"), false),
            ("期限切れ", with(ok.clone(), "exp", json!(now - 120)), false),
            (
                "未来の nbf",
                with(ok.clone(), "nbf", json!(now + 600)),
                false,
            ),
            (
                "別 aud",
                with(ok.clone(), "aud", json!("https://evil.example")),
                false,
            ),
            (
                "別 iss",
                with(ok.clone(), "iss", json!("https://evil.example/")),
                false,
            ),
            ("exp なし", without(ok.clone(), "exp"), false),
            ("aud なし", without(ok.clone(), "aud"), false),
            ("iss なし", without(ok.clone(), "iss"), false),
            ("sub なし", without(ok.clone(), "sub"), false),
        ];
        for (name, claims, expected) in cases {
            let token = idp.sign("k1", &claims);
            let got = verifier.verify(token.as_bytes()).await;
            assert_eq!(got.is_some(), expected, "{name}");
        }
    }

    #[tokio::test]
    async fn forged_signatures_and_algorithms_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let idp = TestIdp::new("k1");
        let attacker = TestIdp::new("k1");
        let verifier = verifier(&idp, dir.path());
        let good = idp.sign("k1", &claims(OWNER));
        assert!(verifier.verify(good.as_bytes()).await.is_some(), "前提");

        let encode = |v: Value| URL_SAFE_NO_PAD.encode(v.to_string());
        let parts: Vec<&str> = good.split('.').collect();
        let swapped = format!("{}.{}.{}", parts[0], encode(claims("auth0|x")), parts[2]);
        let none = format!(
            "{}.{}.",
            encode(json!({"alg": "none", "kid": "k1"})),
            parts[1]
        );
        let mut hs = Header::new(Algorithm::HS256);
        hs.kid = Some("k1".into());
        let hs256 =
            jsonwebtoken::encode(&hs, &claims(OWNER), &EncodingKey::from_secret(b"k")).unwrap();
        let no_kid =
            jsonwebtoken::encode(&Header::new(Algorithm::RS256), &claims(OWNER), &idp.key).unwrap();
        for (name, token) in [
            ("別の鍵の署名", attacker.sign("k1", &claims(OWNER))),
            ("payload 差し替え", swapped),
            ("alg none", none),
            ("HS256", hs256),
            ("kid なし", no_kid),
            ("署名なし", format!("{}.{}", parts[0], parts[1])),
            ("空", String::new()),
            (
                "署名は正しいが上限超え",
                idp.sign(
                    "k1",
                    &with(
                        claims(OWNER),
                        "pad",
                        json!("x".repeat(MAX_CREDENTIAL_BYTES)),
                    ),
                ),
            ),
        ] {
            assert!(verifier.verify(token.as_bytes()).await.is_none(), "{name}");
        }
        assert!(verifier.verify(&[0xff, 0xfe]).await.is_none(), "非 UTF-8");
    }

    #[tokio::test]
    async fn logged_out_mac_rejects_jwt_without_contacting_idp() {
        let dir = tempfile::tempdir().unwrap();
        let idp = TestIdp::new("k1");
        let verifier =
            RemoteVerifier::new(Arc::new(|| None), idp.clone(), pairing::path(dir.path()));
        let token = idp.sign("k1", &claims(OWNER));
        assert!(verifier.verify(token.as_bytes()).await.is_none());
        assert_eq!(idp.fetches.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn owner_principal_dies_on_logout_or_account_switch() {
        let dir = tempfile::tempdir().unwrap();
        let idp = TestIdp::new("k1");
        let owner = Arc::new(std::sync::Mutex::new(Some(OWNER.to_string())));
        let current = owner.clone();
        let verifier = RemoteVerifier::new(
            Arc::new(move || current.lock().unwrap().clone()),
            idp.clone(),
            pairing::path(dir.path()),
        );
        let token = idp.sign("k1", &claims(OWNER));
        let principal = verifier.verify(token.as_bytes()).await.unwrap();
        assert!(verifier.is_current(&principal));
        for changed in [None, Some("auth0|other".to_string())] {
            *owner.lock().unwrap() = changed;
            assert!(!verifier.is_current(&principal));
        }
    }

    #[tokio::test]
    async fn owner_principal_expires_with_its_jwt() {
        let dir = tempfile::tempdir().unwrap();
        let idp = TestIdp::new("k1");
        let verifier = verifier(&idp, dir.path());
        let now = jsonwebtoken::get_current_timestamp();
        let token = idp.sign("k1", &with(claims(OWNER), "exp", json!(now + 600)));
        assert_eq!(
            verifier.verify(token.as_bytes()).await,
            Some(RemotePrincipal::Owner {
                sub: OWNER.to_string(),
                exp: now + 600
            })
        );
        for (exp, expected) in [(now + 600, true), (now - 30, true), (now - 120, false)] {
            let sub = OWNER.to_string();
            let principal = RemotePrincipal::Owner { sub, exp };
            assert_eq!(verifier.is_current(&principal), expected, "{exp} / {now}");
        }
    }

    #[tokio::test]
    async fn pairing_token_matches_exactly_and_dies_on_revoke() {
        let dir = tempfile::tempdir().unwrap();
        let idp = TestIdp::new("k1");
        let verifier = verifier(&idp, dir.path());
        assert!(verifier.verify(b"pair:").await.is_none(), "未発行");

        let path = pairing::path(dir.path());
        let credential = pairing::load_or_create(&path).unwrap().credential();
        let principal = verifier.verify(credential.as_bytes()).await.unwrap();
        assert!(verifier.is_current(&principal));
        let secret = credential.strip_prefix("pair:").unwrap();
        for wrong in ["pair:", &credential[..credential.len() - 1], secret] {
            assert!(verifier.verify(wrong.as_bytes()).await.is_none(), "{wrong}");
        }
        assert!(
            verifier
                .verify(format!("{credential}0").as_bytes())
                .await
                .is_none()
        );

        pairing::revoke(&path).unwrap();
        assert!(verifier.verify(credential.as_bytes()).await.is_none());
        assert!(!verifier.is_current(&principal));
    }

    #[tokio::test(start_paused = true)]
    async fn unknown_kid_refetches_at_most_once_per_interval() {
        let dir = tempfile::tempdir().unwrap();
        let idp = TestIdp::new("k1");
        let rotated = TestIdp::new("k2");
        let verifier = verifier(&idp, dir.path());
        let old = idp.sign("k1", &claims(OWNER));
        let new = rotated.sign("k2", &claims(OWNER));
        assert!(verifier.verify(old.as_bytes()).await.is_some());
        for _ in 0..5 {
            assert!(verifier.verify(new.as_bytes()).await.is_none());
        }
        assert_eq!(
            idp.fetches.load(Ordering::SeqCst),
            1,
            "間隔内は取り直さない"
        );

        let next = rotated.jwks.lock().unwrap().clone();
        *idp.jwks.lock().unwrap() = next;
        tokio::time::advance(JWKS_MIN_INTERVAL).await;
        assert!(
            verifier.verify(new.as_bytes()).await.is_some(),
            "鍵の交代に追従"
        );
        assert!(
            verifier.verify(old.as_bytes()).await.is_none(),
            "消えた鍵は拒否"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stale_keys_survive_an_idp_outage() {
        let dir = tempfile::tempdir().unwrap();
        let idp = TestIdp::new("k1");
        let verifier = verifier(&idp, dir.path());
        let token = idp.sign("k1", &claims(OWNER));
        assert!(verifier.verify(token.as_bytes()).await.is_some());
        *idp.jwks.lock().unwrap() = None;
        tokio::time::advance(JWKS_MAX_AGE).await;
        assert!(verifier.verify(token.as_bytes()).await.is_some());
        assert_eq!(
            idp.fetches.load(Ordering::SeqCst),
            2,
            "期限後は取り直しを試す"
        );
    }
}
