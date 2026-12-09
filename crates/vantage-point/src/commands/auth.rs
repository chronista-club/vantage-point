//! Auth0 は loopback でも port の完全一致を要求するため、callback は登録済みの 32800 に固定する。

use anyhow::{Context, Result};
use base64::Engine;
use clap::Subcommand;
use rand::RngExt;
use rand::distr::Alphanumeric;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use url::form_urlencoded;

pub const DEFAULT_AUTHORIZE_ENDPOINT: &str = "https://id.creo-memories.in/authorize";

pub const DEFAULT_TOKEN_ENDPOINT: &str = "https://id.creo-memories.in/oauth/token";

// refresh_token の発行には offline_access scope に加え、Auth0 API 側の許可も必要。
pub const DEFAULT_SCOPE: &str = "openid profile email offline_access";

// Native app の client_id は公開識別子であり、secret ではない。
pub const DEFAULT_CLIENT_ID: &str = "KF9BRED9ZVWEI7YDqbncNQ0LhX9QoUYm";

// audience を省くと Auth0 は JWE を返し、hub の JWS 検証を通らない。
pub const DEFAULT_AUDIENCE: &str = "https://hub.chronista.club";

pub const DEFAULT_CREO_AUDIENCE: &str = "https://id.anycreative.tech";

pub fn creo_audience() -> String {
    std::env::var("VP_CREO_AUDIENCE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_CREO_AUDIENCE.to_string())
}

const VERIFIER_LEN: usize = 64;

const STATE_LEN: usize = 32;

const CALLBACK_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// token の宛先（= Auth0 の API audience）。
///
/// identity は 1 つ（Creo ID）だが、access_token は `aud` claim で宛先が固定されるので
/// **宛先ごとに 1 本ずつ持つ**。`--for` で選ぶ。
#[derive(clap::ValueEnum, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AuthTarget {
    /// chronista-hub federation（既定）
    #[default]
    Hub,
    /// creo-memories（ACTIONS の同期先）
    Creo,
}

impl AuthTarget {
    pub fn audience(self) -> String {
        match self {
            Self::Hub => DEFAULT_AUDIENCE.to_string(),
            Self::Creo => creo_audience(),
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Hub => "hub",
            Self::Creo => "creo",
        }
    }
}

/// `vp auth` subcommand 一覧。 A2c/d で AuthCommands を更に拡張予定 (= Logout 追加)。
#[derive(Subcommand, Debug)]
pub enum AuthCommands {
    /// Creo ID で login (= loopback OAuth Native App + PKCE flow)
    Login {
        /// browser を spawn せず authorize URL を print のみ (= headless / debug 用)
        #[arg(long)]
        no_browser: bool,

        /// token の宛先。identity は共通なので、2 本目以降は Auth0 の session で素通りする
        #[arg(long = "for", value_enum, default_value_t = AuthTarget::Hub)]
        target: AuthTarget,
    },

    /// 認証情報を削除して logout（local credentials を消すだけ。network を叩かない）
    Logout {
        /// 宛先を指定するとその token だけ捨てる。省略時は**全部**捨てる（= 完全 logout）
        #[arg(long = "for", value_enum)]
        target: Option<AuthTarget>,
    },

    /// 宛先ごとの login 状態を一覧（token の有無と期限）。network を叩かない
    Status,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Credentials {
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

impl Credentials {
    pub fn is_expired(&self, skew_secs: u64) -> bool {
        let Some(exp) = self.expires_at else {
            return false;
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        exp <= now + skew_secs
    }

    pub fn has_refresh_token(&self) -> bool {
        self.usable_refresh_token().is_some()
    }

    fn usable_refresh_token(&self) -> Option<&str> {
        self.refresh_token
            .as_deref()
            .filter(|s| !s.trim().is_empty())
    }
}

#[derive(Debug, Clone)]
pub struct OidcConfig {
    pub client_id: String,
    pub authorize_endpoint: String,
    pub token_endpoint: String,
    pub scope: String,
    pub audience: Option<String>,
}

impl OidcConfig {
    pub fn from_env() -> Result<Self> {
        let client_id = std::env::var("VP_OIDC_CLIENT_ID")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_CLIENT_ID.to_string());
        let authorize_endpoint = std::env::var("VP_OIDC_AUTHORIZE_ENDPOINT")
            .unwrap_or_else(|_| DEFAULT_AUTHORIZE_ENDPOINT.to_string());
        let token_endpoint = std::env::var("VP_OIDC_TOKEN_ENDPOINT")
            .unwrap_or_else(|_| DEFAULT_TOKEN_ENDPOINT.to_string());
        let scope = std::env::var("VP_OIDC_SCOPE").unwrap_or_else(|_| DEFAULT_SCOPE.to_string());
        let audience = match std::env::var("VP_OIDC_AUDIENCE") {
            Err(_) => Some(DEFAULT_AUDIENCE.to_string()),
            Ok(s) => {
                let s = s.trim().to_string();
                if s.is_empty() { None } else { Some(s) }
            }
        };
        Ok(Self {
            client_id,
            authorize_endpoint,
            token_endpoint,
            scope,
            audience,
        })
    }
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    token_type: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    scope: Option<String>,
}

impl TokenResponse {
    fn into_credentials(self) -> Credentials {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let expires_at = self.expires_in.map(|e| now + e);
        Credentials {
            access_token: self.access_token,
            token_type: self.token_type,
            expires_at,
            refresh_token: self.refresh_token,
            scope: self.scope,
        }
    }

    /// Rotation OFF の応答は refresh_token を含まない（RFC 6749 §6: 元の値を使い続ける）。
    /// 応答に無い項目は既存値を引き継ぎ、refresh が自分の refresh_token を消さないようにする。
    fn into_refreshed_credentials(self, prev: &Credentials) -> Credentials {
        let mut creds = self.into_credentials();
        if !creds.has_refresh_token() {
            creds.refresh_token = prev.refresh_token.clone();
        }
        if creds.token_type.is_none() {
            creds.token_type = prev.token_type.clone();
        }
        if creds.scope.is_none() {
            creds.scope = prev.scope.clone();
        }
        creds
    }
}

/// refresh_token 自体の失効・取消（RFC 6749 §5.2 の `invalid_grant`）だけを恒久失効とみなす。
/// 通信断・5xx・429・その他の error は一時障害で、refresh_token を残して次回に再試行する。
fn is_revoked_refresh_failure(status: u16, body: &str) -> bool {
    if !matches!(status, 400 | 401 | 403) {
        return false;
    }
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("error")?.as_str().map(|e| e == "invalid_grant"))
        .unwrap_or(false)
}

#[derive(Debug)]
enum RefreshError {
    Revoked(String),
    Transient(anyhow::Error),
}

impl std::fmt::Display for RefreshError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Revoked(body) => {
                write!(f, "refresh_token が失効しています (invalid_grant): {body}")
            }
            Self::Transient(e) => write!(f, "{e:#}"),
        }
    }
}

pub fn credentials_path() -> Result<PathBuf> {
    if let Ok(p) = std::env::var("VP_CREDENTIALS_PATH") {
        return Ok(PathBuf::from(p));
    }
    // Windows では HOME が無い場合があるため、home_dir の OS 固有解決を使う。
    let home = dirs::home_dir().context("could not determine home directory")?;
    Ok(home.join(".vp").join("credentials.json"))
}

// flat な旧 credential は hub 向けとして読み、既存の federation 認証を保つ。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CredentialStore {
    #[serde(default)]
    pub by_audience: std::collections::BTreeMap<String, Credentials>,
}

impl CredentialStore {
    pub fn get(&self, audience: &str) -> Option<&Credentials> {
        self.by_audience.get(audience)
    }
    pub fn set(&mut self, audience: &str, creds: Credentials) {
        self.by_audience.insert(audience.to_string(), creds);
    }
    pub fn is_empty(&self) -> bool {
        self.by_audience.is_empty()
    }
}

pub fn read_store() -> Result<CredentialStore> {
    let path = credentials_path()?;
    if !path.exists() {
        return Ok(CredentialStore::default());
    }
    let content = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    parse_store(&content).with_context(|| format!("failed to parse {}", path.display()))
}

fn parse_store(content: &str) -> Result<CredentialStore> {
    // 新形式を先に試す。旧形式には `by_audience` が無いので空 store としてしか読めず、
    // その場合は flat として読み直す（順序を逆にすると新形式が flat parse で落ちて紛らわしい）。
    if let Ok(store) = serde_json::from_str::<CredentialStore>(content)
        && !store.is_empty()
    {
        return Ok(store);
    }
    let legacy: Credentials = serde_json::from_str(content)?;
    let mut store = CredentialStore::default();
    store.set(DEFAULT_AUDIENCE, legacy);
    Ok(store)
}

pub fn read_credentials_for(audience: &str) -> Result<Option<Credentials>> {
    Ok(read_store()?.get(audience).cloned())
}

pub fn save_credentials_for(audience: &str, creds: &Credentials) -> Result<()> {
    let mut store = read_store().unwrap_or_default();
    store.set(audience, creds.clone());
    save_store(&store)
}

pub fn save_store(store: &CredentialStore) -> Result<()> {
    let path = credentials_path()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to mkdir {}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = std::fs::Permissions::from_mode(0o700);
            std::fs::set_permissions(parent, perms)
                .with_context(|| format!("failed to chmod 700 {}", parent.display()))?;
        }
    }
    let json = serde_json::to_string_pretty(store).context("failed to serialize credentials")?;

    let tmp_path = path.with_extension("json.tmp");
    std::fs::write(&tmp_path, &json)
        .with_context(|| format!("failed to write {}", tmp_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o600);
        std::fs::set_permissions(&tmp_path, perms)
            .with_context(|| format!("failed to chmod 600 {}", tmp_path.display()))?;
    }
    std::fs::rename(&tmp_path, &path).with_context(|| {
        format!(
            "failed to rename {} → {}",
            tmp_path.display(),
            path.display()
        )
    })?;
    Ok(())
}

pub fn delete_credentials() -> Result<()> {
    let path = credentials_path()?;
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("failed to delete {}", path.display())),
    }
}

fn pkce_pair() -> (String, String) {
    let chars = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~";
    let mut rng = rand::rng();
    let verifier: String = (0..VERIFIER_LEN)
        .map(|_| {
            let idx = rng.random_range(0..chars.len());
            chars[idx] as char
        })
        .collect();
    let mut hasher = Sha256::new();
    hasher.update(verifier.as_bytes());
    let digest = hasher.finalize();
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
    (verifier, challenge)
}

fn random_state() -> String {
    rand::rng()
        .sample_iter(&Alphanumeric)
        .take(STATE_LEN)
        .map(char::from)
        .collect()
}

#[derive(Debug)]
struct CallbackResult {
    code: String,
}

async fn wait_for_callback(listener: &TcpListener, expected_state: &str) -> Result<CallbackResult> {
    let (mut socket, _) = tokio::time::timeout(CALLBACK_TIMEOUT, listener.accept())
        .await
        .context("timed out waiting for OAuth callback (5 min)")?
        .context("failed to accept OAuth callback")?;

    let mut buf = vec![0u8; 8192];
    let n = socket
        .read(&mut buf)
        .await
        .context("failed to read OAuth callback request")?;
    let req =
        std::str::from_utf8(&buf[..n]).context("OAuth callback request is not valid UTF-8")?;

    let first_line = req
        .lines()
        .next()
        .context("OAuth callback request is empty")?;
    let (code, state) = parse_callback_request_line(first_line)?;

    if state != expected_state {
        anyhow::bail!("OAuth state mismatch (= CSRF check failed)");
    }

    let body = "<!DOCTYPE html><html><body style=\"font-family:sans-serif;text-align:center;padding:3em;\"><h1>✓ Logged in</h1><p>Close this tab and return to your terminal.</p></body></html>";
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = socket.write_all(response.as_bytes()).await;
    let _ = socket.shutdown().await;

    Ok(CallbackResult { code })
}

fn parse_callback_request_line(line: &str) -> Result<(String, String)> {
    let mut parts = line.split_whitespace();
    let _method = parts.next().context("no method in request line")?;
    let path = parts.next().context("no path in request line")?;
    let query = path
        .split_once('?')
        .map(|(_, q)| q)
        .context("no query string in callback path")?;

    let mut code = None;
    let mut state = None;
    for (k, v) in form_urlencoded::parse(query.as_bytes()) {
        match k.as_ref() {
            "code" => code = Some(v.into_owned()),
            "state" => state = Some(v.into_owned()),
            _ => {}
        }
    }
    let code = code.context("OAuth callback missing `code` param")?;
    let state = state.context("OAuth callback missing `state` param")?;
    Ok((code, state))
}

async fn exchange_token(
    config: &OidcConfig,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<TokenResponse> {
    let body = form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "authorization_code")
        .append_pair("client_id", &config.client_id)
        .append_pair("code", code)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("code_verifier", verifier)
        .finish();

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .context("failed to build HTTP client")?;
    let resp = client
        .post(&config.token_endpoint)
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(body)
        .send()
        .await
        .with_context(|| format!("failed to call {}", config.token_endpoint))?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        anyhow::bail!("token endpoint returned {status}: {body}");
    }
    resp.json::<TokenResponse>()
        .await
        .context("failed to parse token endpoint JSON response")
}

async fn refresh_tokens(
    config: &OidcConfig,
    refresh_token: &str,
) -> std::result::Result<TokenResponse, RefreshError> {
    let body = form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "refresh_token")
        .append_pair("client_id", &config.client_id)
        .append_pair("refresh_token", refresh_token)
        .finish();

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .context("failed to build HTTP client")
        .map_err(RefreshError::Transient)?;
    let resp = client
        .post(&config.token_endpoint)
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(body)
        .send()
        .await
        .with_context(|| format!("failed to call {}", config.token_endpoint))
        .map_err(RefreshError::Transient)?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        if is_revoked_refresh_failure(status.as_u16(), &body) {
            return Err(RefreshError::Revoked(body));
        }
        return Err(RefreshError::Transient(anyhow::anyhow!(
            "refresh endpoint returned {status}: {body}"
        )));
    }
    resp.json::<TokenResponse>()
        .await
        .context("failed to parse refresh endpoint JSON response")
        .map_err(RefreshError::Transient)
}

#[derive(Debug)]
pub enum CredentialState {
    Valid(Credentials),
    /// access_token は切れたが、refresh が一時障害（通信断 / 5xx / 429 等）で失敗した。refresh_token は残っており、
    /// 次の呼び出しで再試行する。利用側は「未ログイン」ではなく「一時的な取得失敗」として扱う。
    RefreshDeferred,
    ExpiredUnrecoverable,
    Absent,
}

/// hub / creo の refresh が `credentials.json` の read-modify-write を同時に走らせると、片方の更新を
/// 巻き戻しうる。process 内の check-refresh-save をこの lock で直列化する（process 間は対象外）。
static REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub async fn credentials_refreshed_if_needed(
    audience: &str,
    skew_secs: u64,
) -> Result<CredentialState> {
    let Some(creds) = read_credentials_for(audience)? else {
        return Ok(CredentialState::Absent);
    };
    if !creds.is_expired(skew_secs) {
        return Ok(CredentialState::Valid(creds));
    }

    let _guard = REFRESH_LOCK.lock().await;
    // 待っている間に他の呼び出しが更新した可能性があるので読み直す（同じ refresh を 2 回叩かない）。
    let Some(creds) = read_credentials_for(audience)? else {
        return Ok(CredentialState::Absent);
    };
    if !creds.is_expired(skew_secs) {
        return Ok(CredentialState::Valid(creds));
    }
    let Some(refresh) = creds.usable_refresh_token() else {
        return Ok(unrefreshable_state(creds));
    };
    let config = OidcConfig::from_env().context("refresh: OidcConfig 構築に失敗")?;
    match refresh_tokens(&config, refresh).await {
        Ok(new_tokens) => {
            let new_creds = new_tokens.into_refreshed_credentials(&creds);
            save_credentials_for(audience, &new_creds)?;
            Ok(CredentialState::Valid(new_creds))
        }
        Err(e @ RefreshError::Revoked(_)) => {
            tracing::warn!(
                "{audience} の refresh_token が失効したため破棄します（`vp auth login` で再ログイン）: {e}"
            );
            // 無限リトライを防ぐため、失効が確定した refresh_token だけを落として保存する。
            let dead = Credentials {
                refresh_token: None,
                ..creds
            };
            save_credentials_for(audience, &dead)?;
            Ok(unrefreshable_state(dead))
        }
        Err(e @ RefreshError::Transient(_)) => {
            tracing::warn!(
                "{audience} の credential refresh に一時的に失敗（refresh_token は保持し次回再試行）: {e}"
            );
            Ok(if creds.is_expired(0) {
                CredentialState::RefreshDeferred
            } else {
                // skew 内でも寿命は残っているので、今の token をそのまま使わせる。
                CredentialState::Valid(creds)
            })
        }
    }
}

// skew 内でも寿命は残っているため、refresh 失敗だけで有効 token を捨てない。完全失効とは区別する。
fn unrefreshable_state(creds: Credentials) -> CredentialState {
    if creds.is_expired(0) {
        CredentialState::ExpiredUnrecoverable
    } else {
        CredentialState::Valid(creds)
    }
}

pub async fn execute(cmd: AuthCommands) -> Result<()> {
    match cmd {
        AuthCommands::Login { no_browser, target } => login(no_browser, target).await,
        AuthCommands::Logout { target } => logout(target),
        AuthCommands::Status => status(),
    }
}

fn status() -> Result<()> {
    let store = read_store()?;
    if store.is_empty() {
        println!("not logged in (= run `vp auth login`)");
        return Ok(());
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    for target in [AuthTarget::Hub, AuthTarget::Creo] {
        let aud = target.audience();
        match store.get(&aud) {
            None => println!("{:<6} —        (no token)  {aud}", target.label()),
            Some(c) => println!("{:<6} {}  {aud}", target.label(), status_label(c, now)),
        }
    }
    for aud in store.by_audience.keys() {
        if aud != &AuthTarget::Hub.audience() && aud != &AuthTarget::Creo.audience() {
            println!("{:<6} valid   (other)  {aud}", "-");
        }
    }
    Ok(())
}

fn status_label(c: &Credentials, now: u64) -> String {
    match c.expires_at {
        None => "valid   (expiry unknown)".to_string(),
        // access_token は切れても refresh_token があれば次の利用時に自動で巻き直す。
        Some(exp) if exp <= now && c.has_refresh_token() => "valid   (refresh pending)".to_string(),
        Some(exp) if exp <= now => "EXPIRED".to_string(),
        Some(exp) => format!("valid   ({}m left)", (exp - now) / 60),
    }
}

fn logout(target: Option<AuthTarget>) -> Result<()> {
    let mut store = read_store()?;
    if store.is_empty() {
        println!("already logged out (= no credentials to delete)");
        return Ok(());
    }
    if let Some(t) = target
        && store.get(&t.audience()).is_none()
    {
        println!("already logged out for {} (= no token)", t.label());
        return Ok(());
    }

    let path = credentials_path()?;
    match target {
        Some(t) => {
            store.by_audience.remove(&t.audience());
            if store.is_empty() {
                delete_credentials()?;
            } else {
                save_store(&store)?;
            }
            println!("✓ Logged out for {} ({})", t.label(), t.audience());
        }
        None => {
            delete_credentials()?;
            println!("✓ Logged out. Credentials removed from {}", path.display());
        }
    }
    Ok(())
}

async fn login(no_browser: bool, target: AuthTarget) -> Result<()> {
    let mut config = OidcConfig::from_env()?;
    config.audience = Some(target.audience());
    let (verifier, challenge) = pkce_pair();
    let state = random_state();

    let port = std::env::var("VP_OIDC_CALLBACK_PORT")
        .ok()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(32800);
    let listener = TcpListener::bind(("127.0.0.1", port))
        .await
        .with_context(|| {
            format!(
                "callback port {port} を bind できません（他プロセスが使用中なら \
             VP_OIDC_CALLBACK_PORT で変更し、Auth0 app の Allowed Callback URLs にも \
             同じ port の URL を追加してください）"
            )
        })?;
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");

    let mut qs = form_urlencoded::Serializer::new(String::new());
    qs.append_pair("response_type", "code")
        .append_pair("client_id", &config.client_id)
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("scope", &config.scope)
        .append_pair("state", &state)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256");
    if let Some(aud) = &config.audience {
        qs.append_pair("audience", aud);
    }
    let query = qs.finish();
    let authorize_url = format!("{}?{}", config.authorize_endpoint, query);

    if no_browser {
        println!("Open this URL in your browser:");
        println!("{authorize_url}");
        println!();
        println!("Waiting for callback on {redirect_uri} ...");
    } else {
        println!("Opening browser for Creo ID login ...");
        println!("(if browser does not open, copy this URL manually:)");
        println!("{authorize_url}");
        println!();
        if let Err(e) = webbrowser::open(&authorize_url) {
            eprintln!("warning: failed to launch browser: {e}");
            eprintln!("         open the URL above manually.");
        }
        println!("Waiting for callback on {redirect_uri} ...");
    }

    let callback = wait_for_callback(&listener, &state).await?;
    let tokens = exchange_token(&config, &callback.code, &verifier, &redirect_uri).await?;
    let creds = tokens.into_credentials();
    save_credentials_for(&target.audience(), &creds)?;

    let path = credentials_path()?;
    println!("✓ Logged in. Credentials saved to {}", path.display());
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn creds(token: &str) -> Credentials {
        Credentials {
            access_token: token.to_string(),
            token_type: Some("Bearer".to_string()),
            expires_at: Some(2_000_000_000),
            refresh_token: Some(format!("{token}-refresh")),
            scope: None,
        }
    }

    // 旧 flat 形式の credential も hub の席として読み、更新だけで未ログイン扱いにしない。
    #[test]
    fn legacy_flat_credentials_load_as_hub() {
        let legacy = r#"{"access_token":"old-token","refresh_token":"old-r"}"#;
        let store = parse_store(legacy).expect("legacy parse");
        let hub = store.get(DEFAULT_AUDIENCE).expect("hub entry");
        assert_eq!(hub.access_token, "old-token");
        assert_eq!(hub.refresh_token.as_deref(), Some("old-r"));
        assert!(store.get(DEFAULT_CREO_AUDIENCE).is_none());
    }

    #[test]
    fn new_store_round_trips() {
        let mut store = CredentialStore::default();
        store.set(DEFAULT_AUDIENCE, creds("hub-token"));
        store.set(DEFAULT_CREO_AUDIENCE, creds("creo-token"));
        let json = serde_json::to_string(&store).expect("ser");
        let back = parse_store(&json).expect("de");
        assert_eq!(
            back.get(DEFAULT_AUDIENCE).unwrap().access_token,
            "hub-token"
        );
        assert_eq!(
            back.get(DEFAULT_CREO_AUDIENCE).unwrap().access_token,
            "creo-token"
        );
    }

    #[test]
    fn saving_one_audience_keeps_the_other() {
        let _g = env_guard();
        let dir = std::env::temp_dir().join("vp-auth-multi-aud-test");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("credentials.json");
        let _ = std::fs::remove_file(&path);
        unsafe {
            std::env::set_var("VP_CREDENTIALS_PATH", path.to_string_lossy().to_string());
        }

        save_credentials_for(DEFAULT_AUDIENCE, &creds("hub-token")).expect("save hub");
        save_credentials_for(DEFAULT_CREO_AUDIENCE, &creds("creo-token")).expect("save creo");

        let store = read_store().expect("read");
        assert_eq!(
            store.get(DEFAULT_AUDIENCE).unwrap().access_token,
            "hub-token"
        );
        assert_eq!(
            store.get(DEFAULT_CREO_AUDIENCE).unwrap().access_token,
            "creo-token"
        );

        let _ = std::fs::remove_file(&path);
        unsafe {
            std::env::remove_var("VP_CREDENTIALS_PATH");
        }
    }

    #[test]
    fn auth_target_resolves_audience() {
        let _g = env_guard();
        unsafe {
            std::env::remove_var("VP_CREO_AUDIENCE");
        }
        assert_eq!(AuthTarget::Hub.audience(), DEFAULT_AUDIENCE);
        assert_eq!(AuthTarget::Creo.audience(), DEFAULT_CREO_AUDIENCE);
        unsafe {
            std::env::set_var("VP_CREO_AUDIENCE", "https://staging.example");
        }
        assert_eq!(AuthTarget::Creo.audience(), "https://staging.example");
        unsafe {
            std::env::remove_var("VP_CREO_AUDIENCE");
        }
    }

    // 環境変数は process-global なので、sync / async の test は同じ lock で直列化する。
    static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn env_guard() -> tokio::sync::MutexGuard<'static, ()> {
        ENV_LOCK.blocking_lock()
    }

    pub(crate) async fn env_guard_async() -> tokio::sync::MutexGuard<'static, ()> {
        ENV_LOCK.lock().await
    }

    #[test]
    fn credentials_deserialize_minimal() {
        let json = r#"{"access_token": "test-token"}"#;
        let creds: Credentials = serde_json::from_str(json).expect("should parse");
        assert_eq!(creds.access_token, "test-token");
        assert!(creds.token_type.is_none());
        assert!(creds.expires_at.is_none());
        assert!(creds.refresh_token.is_none());
        assert!(creds.scope.is_none());
    }

    #[test]
    fn credentials_deserialize_full() {
        let json = r#"{
            "access_token": "test-token",
            "token_type": "Bearer",
            "expires_at": 1764412800,
            "refresh_token": "refresh-xyz",
            "scope": "openid profile email"
        }"#;
        let creds: Credentials = serde_json::from_str(json).expect("should parse");
        assert_eq!(creds.access_token, "test-token");
        assert_eq!(creds.token_type.as_deref(), Some("Bearer"));
        assert_eq!(creds.expires_at, Some(1764412800));
        assert_eq!(creds.refresh_token.as_deref(), Some("refresh-xyz"));
        assert_eq!(creds.scope.as_deref(), Some("openid profile email"));
    }

    #[test]
    fn credentials_serialize_skips_none() {
        let creds = Credentials {
            access_token: "tok".to_string(),
            token_type: None,
            expires_at: None,
            refresh_token: None,
            scope: None,
        };
        let json = serde_json::to_string(&creds).expect("should serialize");
        assert_eq!(json, r#"{"access_token":"tok"}"#);
    }

    #[test]
    fn credentials_path_uses_env_override() {
        let _g = env_guard();
        unsafe {
            std::env::set_var("VP_CREDENTIALS_PATH", "/tmp/test-vp-creds.json");
        }
        let path = credentials_path().expect("path resolved");
        assert_eq!(path, PathBuf::from("/tmp/test-vp-creds.json"));
        unsafe {
            std::env::remove_var("VP_CREDENTIALS_PATH");
        }
    }

    #[test]
    fn credentials_path_is_home_env_independent() {
        let _g = env_guard();
        let saved_home = std::env::var_os("HOME");
        unsafe {
            std::env::remove_var("VP_CREDENTIALS_PATH");
            std::env::remove_var("HOME");
        }
        // HOME 未設定のまま結果を確保し、 assert 前に HOME を復元
        // (panic で他テストへ unset を漏らさない)。
        let resolved = credentials_path();
        let home_fallback = dirs::home_dir();
        unsafe {
            if let Some(home) = saved_home {
                std::env::set_var("HOME", home);
            }
        }
        match home_fallback {
            Some(home) => assert_eq!(
                resolved.expect("HOME 未設定でも dirs::home_dir() で解決できること"),
                home.join(".vp").join("credentials.json"),
            ),
            None => assert!(
                resolved.is_err(),
                "getpwuid フォールバックも無い環境では解決不可で旧新一致",
            ),
        }
    }

    #[test]
    fn pkce_pair_produces_s256_challenge() {
        let (verifier, challenge) = pkce_pair();
        assert_eq!(verifier.len(), VERIFIER_LEN);
        assert!(
            verifier
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~'))
        );
        let mut hasher = Sha256::new();
        hasher.update(verifier.as_bytes());
        let expected = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(hasher.finalize());
        assert_eq!(challenge, expected);
        assert!(!challenge.contains('='));
    }

    #[test]
    fn pkce_pair_produces_unique_verifiers() {
        let (v1, _) = pkce_pair();
        let (v2, _) = pkce_pair();
        assert_ne!(v1, v2);
    }

    #[test]
    fn random_state_alphanumeric_length() {
        let s = random_state();
        assert_eq!(s.len(), STATE_LEN);
        assert!(s.chars().all(|c| c.is_ascii_alphanumeric()));
        let s2 = random_state();
        assert_ne!(s, s2);
    }

    // env を使う両ケースを別 test に分けると並列 runner で競合するため、順に検証する。
    #[test]
    fn oidc_config_from_env_resolution() {
        let _g = env_guard();
        unsafe {
            std::env::remove_var("VP_OIDC_CLIENT_ID");
            std::env::remove_var("VP_OIDC_AUTHORIZE_ENDPOINT");
            std::env::remove_var("VP_OIDC_TOKEN_ENDPOINT");
            std::env::remove_var("VP_OIDC_SCOPE");
            std::env::remove_var("VP_OIDC_AUDIENCE");
        }
        let config = OidcConfig::from_env().expect("should load with defaults");
        assert_eq!(config.client_id, DEFAULT_CLIENT_ID);
        assert_eq!(config.authorize_endpoint, DEFAULT_AUTHORIZE_ENDPOINT);
        assert_eq!(config.token_endpoint, DEFAULT_TOKEN_ENDPOINT);
        assert_eq!(config.scope, DEFAULT_SCOPE);
        assert_eq!(config.audience.as_deref(), Some(DEFAULT_AUDIENCE));

        unsafe {
            std::env::set_var("VP_OIDC_CLIENT_ID", "test-cid");
            std::env::set_var("VP_OIDC_AUDIENCE", "https://api.example.test");
        }
        let config = OidcConfig::from_env().expect("should load");
        assert_eq!(config.client_id, "test-cid");
        assert_eq!(config.audience.as_deref(), Some("https://api.example.test"));

        unsafe {
            std::env::set_var("VP_OIDC_AUDIENCE", "");
        }
        let config = OidcConfig::from_env().expect("should load");
        assert_eq!(config.audience, None);

        unsafe {
            std::env::remove_var("VP_OIDC_CLIENT_ID");
            std::env::remove_var("VP_OIDC_AUDIENCE");
        }
    }

    #[test]
    fn parse_callback_request_line_extracts_code_and_state() {
        let line = "GET /callback?code=abc123&state=xyz789 HTTP/1.1";
        let (code, state) = parse_callback_request_line(line).expect("should parse");
        assert_eq!(code, "abc123");
        assert_eq!(state, "xyz789");
    }

    #[test]
    fn parse_callback_request_line_url_decodes_values() {
        let line = "GET /callback?code=ab%20c&state=xyz HTTP/1.1";
        let (code, state) = parse_callback_request_line(line).expect("should parse");
        assert_eq!(code, "ab c");
        assert_eq!(state, "xyz");
    }

    #[test]
    fn parse_callback_request_line_errors_on_missing_query() {
        let line = "GET /callback HTTP/1.1";
        assert!(parse_callback_request_line(line).is_err());
    }

    #[test]
    fn parse_callback_request_line_errors_on_missing_code() {
        let line = "GET /callback?state=xyz HTTP/1.1";
        assert!(parse_callback_request_line(line).is_err());
    }

    #[test]
    fn parse_callback_request_line_errors_on_missing_state() {
        let line = "GET /callback?code=abc HTTP/1.1";
        assert!(parse_callback_request_line(line).is_err());
    }

    // VP_CREDENTIALS_PATH を使う操作を別 test に分けると競合するため、順に検証する。
    #[test]
    fn credential_store_round_trip() {
        let _g = env_guard();
        let tmp = tempfile::tempdir().expect("tempdir");
        let creds_dir = tmp.path().join(".vp");
        let creds_path = creds_dir.join("credentials.json");
        let path_str = creds_path.to_string_lossy().to_string();

        unsafe {
            std::env::set_var("VP_CREDENTIALS_PATH", &path_str);
        }

        assert!(
            read_credentials_for(DEFAULT_AUDIENCE)
                .expect("read")
                .is_none()
        );

        let orig = Credentials {
            access_token: "a-token".to_string(),
            token_type: Some("Bearer".to_string()),
            expires_at: Some(2_000_000_000),
            refresh_token: Some("r-token".to_string()),
            scope: Some("openid".to_string()),
        };
        save_credentials_for(DEFAULT_AUDIENCE, &orig).expect("save");
        let loaded = read_credentials_for(DEFAULT_AUDIENCE)
            .expect("read")
            .expect("some");
        assert_eq!(loaded.access_token, orig.access_token);
        assert_eq!(loaded.refresh_token.as_deref(), Some("r-token"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = std::fs::metadata(&creds_path)
                .expect("stat file")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600, "credentials file should be 0600");
            let dir_mode = std::fs::metadata(&creds_dir)
                .expect("stat dir")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700, "credentials dir should be 0700");
        }

        let tmp_path = creds_path.with_extension("json.tmp");
        assert!(
            !tmp_path.exists(),
            "atomic tmp file should be removed after rename"
        );

        delete_credentials().expect("delete");
        assert!(
            read_credentials_for(DEFAULT_AUDIENCE)
                .expect("read")
                .is_none()
        );

        delete_credentials().expect("delete idempotent");

        unsafe {
            std::env::remove_var("VP_CREDENTIALS_PATH");
        }
    }

    #[test]
    fn is_expired_returns_false_when_no_expires_at() {
        let creds = Credentials {
            access_token: "x".to_string(),
            token_type: None,
            expires_at: None,
            refresh_token: None,
            scope: None,
        };
        assert!(!creds.is_expired(60));
    }

    #[test]
    fn is_expired_returns_true_when_past_or_within_skew() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let past = Credentials {
            access_token: "x".to_string(),
            token_type: None,
            expires_at: Some(now - 100),
            refresh_token: None,
            scope: None,
        };
        assert!(past.is_expired(60));

        let soon = Credentials {
            access_token: "x".to_string(),
            token_type: None,
            expires_at: Some(now + 30),
            refresh_token: None,
            scope: None,
        };
        assert!(soon.is_expired(60));
    }

    #[test]
    fn is_expired_returns_false_when_future_beyond_skew() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let creds = Credentials {
            access_token: "x".to_string(),
            token_type: None,
            expires_at: Some(now + 3600),
            refresh_token: None,
            scope: None,
        };
        assert!(!creds.is_expired(60));
    }

    #[test]
    fn token_response_into_credentials_computes_expires_at() {
        let resp = TokenResponse {
            access_token: "at".to_string(),
            token_type: Some("Bearer".to_string()),
            expires_in: Some(3600),
            refresh_token: Some("rt".to_string()),
            scope: Some("openid".to_string()),
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let creds = resp.into_credentials();
        let expires = creds.expires_at.expect("expires_at should be set");
        assert!(expires >= now + 3598 && expires <= now + 3602);
        assert_eq!(creds.access_token, "at");
        assert_eq!(creds.refresh_token.as_deref(), Some("rt"));
        assert_eq!(creds.scope.as_deref(), Some("openid"));
    }

    fn write_temp_creds(name: &str, json: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("credentials.json");
        std::fs::write(&path, json).unwrap();
        path
    }

    #[tokio::test]
    async fn refreshed_returns_none_when_not_logged_in() {
        let _g = env_guard_async().await;
        let missing = std::env::temp_dir().join("vp-refresh-absent/credentials.json");
        // SAFETY: env_guard で直列化済み。
        unsafe {
            std::env::set_var("VP_CREDENTIALS_PATH", &missing);
        }
        let got = credentials_refreshed_if_needed(DEFAULT_AUDIENCE, 300)
            .await
            .expect("ok");
        assert!(matches!(got, CredentialState::Absent));
        unsafe {
            std::env::remove_var("VP_CREDENTIALS_PATH");
        }
    }

    #[tokio::test]
    async fn refreshed_passes_through_valid_token_without_http() {
        let _g = env_guard_async().await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let json = format!(
            r#"{{"access_token": "still-valid", "expires_at": {}}}"#,
            now + 3600
        );
        let path = write_temp_creds("vp-refresh-valid", &json);
        // SAFETY: env_guard で直列化済み。
        unsafe {
            std::env::set_var("VP_CREDENTIALS_PATH", &path);
        }
        let got = credentials_refreshed_if_needed(DEFAULT_AUDIENCE, 300)
            .await
            .expect("ok");
        let CredentialState::Valid(c) = got else {
            panic!("Valid を期待: {got:?}");
        };
        assert_eq!(c.access_token, "still-valid");
        unsafe {
            std::env::remove_var("VP_CREDENTIALS_PATH");
        }
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn refreshed_reports_unrecoverable_when_fully_expired_without_refresh_token() {
        let _g = env_guard_async().await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let json = format!(
            r#"{{"access_token": "long-dead", "expires_at": {}}}"#,
            now - 100
        );
        let path = write_temp_creds("vp-refresh-dead", &json);
        // SAFETY: env_guard で直列化済み。
        unsafe {
            std::env::set_var("VP_CREDENTIALS_PATH", &path);
        }
        let got = credentials_refreshed_if_needed(DEFAULT_AUDIENCE, 300)
            .await
            .expect("ok");
        assert!(
            matches!(got, CredentialState::ExpiredUnrecoverable),
            "完全失効 + 巻き直し不能は Valid で返さない: {got:?}"
        );
        unsafe {
            std::env::remove_var("VP_CREDENTIALS_PATH");
        }
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn refreshed_returns_existing_when_expiring_but_no_refresh_token() {
        let _g = env_guard_async().await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let json = format!(
            r#"{{"access_token": "expiring-no-refresh", "expires_at": {}}}"#,
            now + 10
        );
        let path = write_temp_creds("vp-refresh-norefresh", &json);
        // SAFETY: env_guard で直列化済み。
        unsafe {
            std::env::set_var("VP_CREDENTIALS_PATH", &path);
        }
        let got = credentials_refreshed_if_needed(DEFAULT_AUDIENCE, 300)
            .await
            .expect("ok");
        let CredentialState::Valid(c) = got else {
            panic!("Valid を期待: {got:?}");
        };
        assert_eq!(c.access_token, "expiring-no-refresh");
        unsafe {
            std::env::remove_var("VP_CREDENTIALS_PATH");
        }
        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(test)]
#[path = "auth_refresh_tests.rs"]
pub(crate) mod refresh_tests;
