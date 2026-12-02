//! The app side of the admin auth service, a port of `src/auth/auth-client.ts`
//! (vendored from hoiekim/auth at 2902830ecbf48706976b1996fa49e1f89771c2e0).
//!
//! Discovery, the code flow with PKCE, JWKS (Ed25519 only), the token
//! endpoint, revocation, end-session, and security-event tokens. Only the
//! parts the admin sign-in uses are ported: there is no introspection here
//! (no admin route uses it) and no introspection cache for SET handling to
//! forget — `read_event` verifies the token and dispatches its type, and
//! that is all.
//!
//! Caching, exactly as the Bun client does it:
//! - Discovery is fetched once per process and kept forever; a failed fetch
//!   is not cached, so the next call retries.
//! - JWKS keys live for an hour (`JWKS_TTL_MS`); a token signed with an
//!   unknown `kid`, or a key set older than the TTL, triggers one refetch,
//!   with at most one fetch per 30 s (`JWKS_MIN_INTERVAL_MS`) so made-up
//!   kids cannot make every request fetch. While auth is unreachable the
//!   keys already held keep verifying.
//!
//! The cache lives in a per-process registry keyed by the admin config
//! (`AuthClient::for_state`), because the foundation's `AppState` carries
//! no auth-client slot — the reserved `jwks_cache` slot stays with the
//! Apple builder. One server process has one admin config, so the registry
//! holds one entry in production; `AuthClient::new` (fresh cache, no
//! registry) is the constructor unit tests use.

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use http::header::{ACCEPT, AUTHORIZATION};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex as AsyncMutex;
use url::Url;

use crate::auth::tokens::{b64url_decode, b64url_encode, new_session_token};
use crate::config::AdminAuthConfig;
use crate::server::AppState;

/// Leeway, in seconds, for `iat` / `exp` checks.
const LEEWAY_S: f64 = 30.0;
/// The cookie holding the in-flight sign-in (`__Host-login`).
pub const LOGIN_COOKIE: &str = "__Host-login";
/// The login cookie lives for five minutes.
const LOGIN_TTL_S: u64 = 300;
/// Every call to auth times out after five seconds.
const TIMEOUT_MS: u64 = 5_000;
/// JWKS keys are trusted for an hour.
const JWKS_TTL_MS: i64 = 3_600_000;
/// At most one JWKS fetch per 30 s, whatever the kids ask for.
const JWKS_MIN_INTERVAL_MS: i64 = 30_000;
/// The `typ` values the three JWT kinds carry.
const ACCESS_TOKEN_TYP: &str = "at+jwt";
const ID_TOKEN_TYP: &str = "jwt";
const SET_TYP: &str = "secevent+jwt";

/// What went wrong talking to, or verifying a token from, the auth service.
/// The variants mirror the Bun client's error classes: `InvalidGrant`,
/// `Unavailable`, `InvalidToken`, `LoginError`. Anything else is
/// `Other` — the Bun client's plain `Error`, which the admin handlers
/// turn into a 500.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    /// The provider refused a code or refresh token: end the session.
    InvalidGrant(String),
    /// Auth could not be reached, timed out, or failed on its side.
    Unavailable(String),
    /// A token or event failed verification.
    InvalidToken(String),
    /// The callback can't complete this sign-in; start a new one.
    LoginError(LoginErrorCode, Option<String>),
    /// Any other failure (bad discovery document, missing endpoint, ...).
    Other(String),
}

impl AuthError {
    pub fn unavailable(message: impl Into<String>) -> Self {
        AuthError::Unavailable(message.into())
    }
    pub fn invalid_token(message: impl Into<String>) -> Self {
        AuthError::InvalidToken(message.into())
    }
    pub fn other(message: impl Into<String>) -> Self {
        AuthError::Other(message.into())
    }
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthError::InvalidGrant(message)
            | AuthError::Unavailable(message)
            | AuthError::InvalidToken(message)
            | AuthError::Other(message) => write!(f, "{message}"),
            AuthError::LoginError(code, Some(error)) => write!(f, "{}: {error}", code.as_str()),
            AuthError::LoginError(code, None) => write!(f, "{}", code.as_str()),
        }
    }
}

impl std::error::Error for AuthError {}

/// Why the callback can't complete the sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginErrorCode {
    NoLoginCookie,
    LoginExpired,
    StateMismatch,
    AuthorizationError,
    MissingCode,
}

impl LoginErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            LoginErrorCode::NoLoginCookie => "no_login_cookie",
            LoginErrorCode::LoginExpired => "login_expired",
            LoginErrorCode::StateMismatch => "state_mismatch",
            LoginErrorCode::AuthorizationError => "authorization_error",
            LoginErrorCode::MissingCode => "missing_code",
        }
    }
}

/// Options for one auth client, mirroring `AuthClientOptions`.
#[derive(Debug, Clone)]
pub struct AuthClientOptions {
    /// The issuer URL, exactly as tokens carry it in `iss`.
    pub issuer: String,
    /// A private-network URL for the same service, used for every
    /// server-to-server call.
    pub back_channel_url: Option<String>,
    pub client_id: String,
    /// Leave out for a public client.
    pub client_secret: Option<String>,
    pub redirect_uri: String,
    /// The `aud` of this app's access tokens and events: its service name.
    /// Defaults to `client_id`.
    pub audience: Option<String>,
}

impl AuthClientOptions {
    /// From the validated admin config (`config.rs`).
    pub fn from_admin_config(config: &AdminAuthConfig) -> Self {
        AuthClientOptions {
            issuer: config.issuer.clone(),
            back_channel_url: config.back_channel_url.clone(),
            client_id: config.client_id.clone(),
            client_secret: Some(config.client_secret.clone()),
            redirect_uri: config.redirect_uri.clone(),
            audience: config.audience.clone(),
        }
    }
}

/// The access token's claims. `sub`/`sid`/`username`/`name`/`role` are all
/// required — a token without one fails verification.
#[derive(Debug, Clone)]
pub struct AccessClaims {
    pub iss: String,
    pub sub: String,
    pub aud: Value,
    pub iat: f64,
    pub exp: f64,
    pub sid: String,
    pub username: String,
    pub name: String,
    pub role: String,
}

#[derive(Debug, Clone)]
pub struct IdClaims {
    pub iss: String,
    pub sub: String,
    pub aud: Value,
    pub iat: f64,
    pub exp: f64,
    pub nonce: Option<String>,
    pub auth_time: Option<f64>,
    pub amr: Option<Vec<String>>,
    pub email: Option<String>,
    pub email_verified: Option<bool>,
}

/// Options for `start_login`, mirroring `StartLoginOptions`.
#[derive(Debug, Clone, Default)]
pub struct StartLoginOptions {
    /// A local path to land on after sign-in. Anything else is replaced
    /// with "/".
    pub return_to: Option<String>,
    pub max_age: Option<i64>,
    pub prompt: Option<String>,
    pub login_hint: Option<String>,
}

#[derive(Debug, Clone)]
pub struct StartLogin {
    pub redirect_url: String,
    pub login_cookie: String,
}

/// A finished sign-in, mirroring `Login`.
#[derive(Debug, Clone)]
pub struct Login {
    pub claims: AccessClaims,
    pub id_claims: IdClaims,
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub return_to: String,
    /// A Set-Cookie value that deletes the login cookie.
    pub clear_cookie: String,
}

#[derive(Debug, Clone)]
pub struct Refreshed {
    pub claims: AccessClaims,
    pub access_token: String,
    /// Present when the provider rotated the refresh token (public clients).
    pub refresh_token: Option<String>,
}

/// A verified security event token, mirroring `AuthEvent`. Known types:
/// session.ended, access.changed, user.disabled, invite.accepted,
/// user.deleted, credential.revoked. Others are returned with `type` and
/// `jti` only, so the app can acknowledge and ignore them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthEvent {
    pub event_type: String,
    pub jti: String,
    pub sub: Option<String>,
    pub sid: Option<String>,
    /// On access.changed: the new role, or `None` when access was removed.
    pub role: Option<String>,
    pub id: Option<String>,
    pub invite: Option<String>,
}

/// What the login cookie carries, JSON-encoded and base64url'd: the
/// sign-in's state, nonce and PKCE verifier, plus what was asked of the
/// sign-in (the browser carries the request and can drop `max_age` or
/// `prompt` from it, so the ID token's `auth_time` is checked against them
/// at the callback).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoginState {
    state: String,
    nonce: String,
    verifier: String,
    return_to: String,
    iat: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_age: Option<i64>,
    fresh: bool,
}

#[derive(Debug, Clone)]
struct Discovery {
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
    revocation_endpoint: Option<String>,
    end_session_endpoint: Option<String>,
}

#[derive(Default)]
struct KeysState {
    keys: HashMap<String, VerifyingKey>,
    /// Milliseconds since the epoch of the last successful fetch; `None`
    /// when never.
    fetched_at_ms: Option<i64>,
    /// Milliseconds since the epoch of the last fetch attempt; `None` when
    /// never.
    last_attempt_ms: Option<i64>,
}

struct Inner {
    options: AuthClientOptions,
    http_client: reqwest::Client,
    now_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
    discovery: AsyncMutex<Option<Discovery>>,
    keys: AsyncMutex<KeysState>,
}

/// The auth-service client: discovery, PKCE code flow, JWKS, token
/// endpoint, revocation, end-session, SET verification.
#[derive(Clone)]
pub struct AuthClient {
    inner: Arc<Inner>,
}

fn default_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// One entry per admin config, for the whole process. See the module docs.
static REGISTRY: OnceLock<StdMutex<HashMap<String, Arc<AuthClient>>>> = OnceLock::new();

impl AuthClient {
    pub fn new(options: AuthClientOptions, http_client: reqwest::Client) -> Self {
        Self::new_with_clock(options, http_client, Arc::new(default_now_ms))
    }

    pub fn new_with_clock(
        options: AuthClientOptions,
        http_client: reqwest::Client,
        now_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Self {
        check_options(&options);
        AuthClient {
            inner: Arc::new(Inner {
                options,
                http_client,
                now_ms,
                discovery: AsyncMutex::new(None),
                keys: AsyncMutex::new(KeysState::default()),
            }),
        }
    }

    /// The client for this server's admin config, sharing one discovery /
    /// JWKS cache for the process. `None` when admin sign-in is off.
    pub fn for_state(state: &AppState) -> Option<Arc<AuthClient>> {
        let config = state.config.admin_auth.as_ref()?;
        let options = AuthClientOptions::from_admin_config(config);
        // The key names the config, not the secret: the secret itself never
        // lands in the registry key, only its SHA-256.
        let key = format!(
            "{}\0{}\0{}\0{}\0{}\0{}",
            options.issuer,
            options.client_id,
            options.redirect_uri,
            options.back_channel_url.as_deref().unwrap_or(""),
            options.audience.as_deref().unwrap_or(""),
            options
                .client_secret
                .as_deref()
                .map(crate::auth::tokens::sha256_hex)
                .unwrap_or_default(),
        );
        let registry = REGISTRY.get_or_init(|| StdMutex::new(HashMap::new()));
        let mut registry = registry
            .lock()
            .expect("the auth client registry is not poisoned");
        if let Some(client) = registry.get(&key) {
            return Some(Arc::clone(client));
        }
        // The admin client: a 30 s total deadline instead of the shared
        // client's idle-per-read bound, and it never follows redirects
        // (Bun sets `redirect: "manual"` in `src/auth/auth-client.ts`)
        // — a 3xx from the auth service must be answered as-is, not
        // followed.
        let client = Arc::new(AuthClient::new(options, state.admin_http_client.clone()));
        registry.insert(key, Arc::clone(&client));
        Some(client)
    }

    fn now_ms(&self) -> i64 {
        (self.inner.now_ms)()
    }

    fn audience(&self) -> &str {
        self.inner
            .options
            .audience
            .as_deref()
            .unwrap_or(&self.inner.options.client_id)
    }

    fn issuer_base(&self) -> String {
        self.inner.options.issuer.trim_end_matches('/').to_string()
    }

    /// Rewrites issuer-based URLs to `AUTH_BACKCHANNEL_URL` when set (only
    /// URLs starting with the issuer base).
    fn via_back_channel(&self, endpoint: &str) -> String {
        if let Some(back) = &self.inner.options.back_channel_url {
            let back_base = back.trim_end_matches('/');
            let issuer_base = self.issuer_base();
            if endpoint == issuer_base || endpoint.starts_with(&format!("{issuer_base}/")) {
                return format!("{back_base}{}", &endpoint[issuer_base.len()..]);
            }
        }
        endpoint.to_string()
    }

    /// One call to auth: a transport failure or a 5xx is `Unavailable`.
    async fn call(&self, request: reqwest::RequestBuilder) -> Result<reqwest::Response, AuthError> {
        let response = request
            .timeout(Duration::from_millis(TIMEOUT_MS))
            .send()
            .await
            .map_err(|_| AuthError::unavailable("auth is unreachable"))?;
        if response.status().as_u16() >= 500 {
            return Err(AuthError::unavailable(format!(
                "auth answered {}",
                response.status()
            )));
        }
        Ok(response)
    }

    /// Reads a response as a JSON object; anything else is `Unavailable`.
    async fn read_json(
        &self,
        response: reqwest::Response,
    ) -> Result<(http::StatusCode, Value), AuthError> {
        let status = response.status();
        let bytes = response.bytes().await.map_err(|_| {
            AuthError::unavailable(format!("auth answered {status} with a malformed body"))
        })?;
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(_)) => Ok((
                status,
                serde_json::from_slice(&bytes).expect("the body just parsed as a JSON object"),
            )),
            _ => Err(AuthError::unavailable(format!(
                "auth answered {status} with a malformed body"
            ))),
        }
    }

    /// The discovery document, cached forever per process; a failed fetch
    /// is not cached, so the next call retries.
    async fn discover(&self) -> Result<Discovery, AuthError> {
        let mut cached = self.inner.discovery.lock().await;
        if let Some(discovery) = cached.as_ref() {
            return Ok(discovery.clone());
        }
        let url = self.via_back_channel(&format!(
            "{}/.well-known/openid-configuration",
            self.issuer_base()
        ));
        let response = self
            .call(
                self.inner
                    .http_client
                    .get(url)
                    .header(ACCEPT, "application/json"),
            )
            .await?;
        if !response.status().is_success() {
            return Err(AuthError::unavailable(format!(
                "discovery answered {}",
                response.status()
            )));
        }
        let (_, doc) = self.read_json(response).await?;
        // OIDC Discovery §4.3: a document naming another issuer is refused.
        if doc.get("issuer").and_then(Value::as_str) != Some(self.inner.options.issuer.as_str()) {
            return Err(AuthError::other(
                "the discovery document names a different issuer",
            ));
        }
        let mut missing: Option<&str> = None;
        for field in ["authorization_endpoint", "token_endpoint", "jwks_uri"] {
            if doc.get(field).and_then(Value::as_str).is_none() {
                missing = Some(field);
                break;
            }
        }
        if let Some(field) = missing {
            return Err(AuthError::other(format!(
                "the discovery document has no {field}"
            )));
        }
        let discovery = Discovery {
            authorization_endpoint: doc["authorization_endpoint"].as_str().unwrap().to_string(),
            token_endpoint: doc["token_endpoint"].as_str().unwrap().to_string(),
            jwks_uri: doc["jwks_uri"].as_str().unwrap().to_string(),
            revocation_endpoint: doc
                .get("revocation_endpoint")
                .and_then(Value::as_str)
                .map(str::to_string),
            end_session_endpoint: doc
                .get("end_session_endpoint")
                .and_then(Value::as_str)
                .map(str::to_string),
        };
        *cached = Some(discovery.clone());
        Ok(discovery)
    }

    /// The Basic / body client authentication for the token endpoint.
    fn authenticate(
        &self,
        params: &mut Vec<(String, String)>,
        headers: &mut Vec<(String, String)>,
    ) {
        if let Some(secret) = &self.inner.options.client_secret {
            // RFC 6749 §2.3.1: each part is form-encoded before Basic encoding.
            let pair = format!(
                "{}:{}",
                form_encode(&self.inner.options.client_id),
                form_encode(secret)
            );
            headers.push((
                AUTHORIZATION.as_str().to_string(),
                format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD.encode(pair.as_bytes())
                ),
            ));
        } else {
            params.push((
                "client_id".to_string(),
                self.inner.options.client_id.clone(),
            ));
        }
    }

    async fn post(
        &self,
        endpoint: &str,
        params: &[(&str, &str)],
    ) -> Result<reqwest::Response, AuthError> {
        let mut form: Vec<(String, String)> = params
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let mut headers: Vec<(String, String)> = Vec::new();
        self.authenticate(&mut form, &mut headers);
        // The admin auth service's token endpoint: Bun's OIDC client sends
        // the form with a bare `application/x-www-form-urlencoded`
        // (no charset) — unlike Apple's token endpoint, where Bun's fetch
        // sends `;charset=UTF-8`. reqwest's `.form()` sends the bare
        // value, matching Bun here exactly.
        let mut request = self
            .inner
            .http_client
            .post(self.via_back_channel(endpoint))
            .header(ACCEPT, "application/json")
            .form(&form);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        self.call(request).await
    }

    async fn token_request(&self, params: &[(&str, &str)]) -> Result<Value, AuthError> {
        let token_endpoint = self.discover().await?.token_endpoint;
        let response = self.post(&token_endpoint, params).await?;
        let (status, answer) = self.read_json(response).await?;
        if status.is_success() {
            return Ok(answer);
        }
        if answer.get("error").and_then(Value::as_str) == Some("invalid_grant") {
            return Err(AuthError::InvalidGrant(
                "the provider refused the grant".to_string(),
            ));
        }
        if status.as_u16() == 429 {
            return Err(AuthError::unavailable(
                "the token endpoint is rate limiting this client",
            ));
        }
        Err(AuthError::other(format!(
            "the token endpoint refused the request ({})",
            error_code(&answer, status)
        )))
    }

    /// Fetches the JWKS, replacing the keys. The 30 s floor keeps tokens
    /// with made-up kids from making every request fetch.
    async fn load_keys(&self) -> Result<(), AuthError> {
        let mut state = self.inner.keys.lock().await;
        let now = self.now_ms();
        if let Some(last) = state.last_attempt_ms {
            if now - last < JWKS_MIN_INTERVAL_MS {
                return Ok(());
            }
        }
        state.last_attempt_ms = Some(now);
        let jwks_uri = self.discover().await?.jwks_uri;
        let response = self
            .call(
                self.inner
                    .http_client
                    .get(self.via_back_channel(&jwks_uri))
                    .header(ACCEPT, "application/json"),
            )
            .await?;
        if !response.status().is_success() {
            return Err(AuthError::unavailable(format!(
                "the key set answered {}",
                response.status()
            )));
        }
        let (_, doc) = self.read_json(response).await?;
        let mut next: HashMap<String, VerifyingKey> = HashMap::new();
        if let Some(keys) = doc.get("keys").and_then(Value::as_array) {
            for jwk in keys {
                if let Some((kid, key)) = import_key(jwk) {
                    next.insert(kid, key);
                }
            }
        }
        state.keys = next;
        state.fetched_at_ms = Some(now);
        Ok(())
    }

    async fn key_for(&self, kid: &str) -> Result<VerifyingKey, AuthError> {
        let (stale, has) = {
            let state = self.inner.keys.lock().await;
            let stale = match state.fetched_at_ms {
                Some(fetched) => self.now_ms() - fetched >= JWKS_TTL_MS,
                None => true,
            };
            (stale, state.keys.contains_key(kid))
        };
        if stale || !has {
            match self.load_keys().await {
                Ok(()) => {}
                Err(error) => {
                    // Keep verifying with the keys we have while auth is
                    // unreachable.
                    if !matches!(error, AuthError::Unavailable(_)) {
                        return Err(error);
                    }
                    let state = self.inner.keys.lock().await;
                    if state.fetched_at_ms.is_none() {
                        return Err(AuthError::unavailable(
                            "auth's signing keys are unavailable",
                        ));
                    }
                }
            }
        }
        let state = self.inner.keys.lock().await;
        state
            .keys
            .get(kid)
            .cloned()
            .ok_or_else(|| AuthError::invalid_token("signed with an unknown key"))
    }

    /// Verifies a JWT's signature and standard claims against `keys` — the
    /// pure core of `verify_jwt`, unit-testable without the network.
    fn verify_jwt_with_keys(
        &self,
        token: &str,
        typ: &str,
        aud: &str,
        check_exp: bool,
        keys: &HashMap<String, VerifyingKey>,
    ) -> Result<Value, AuthError> {
        let parts: Vec<&str> = token.split('.').collect();
        if parts.len() != 3
            || !parts.iter().all(|p| {
                !p.is_empty()
                    && p.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            })
        {
            return Err(AuthError::invalid_token("not a JWT"));
        }
        let (h, p, s) = (parts[0], parts[1], parts[2]);
        let header = parse_segment(h)?;
        let payload = parse_segment(p)?;
        // The algorithm is pinned: the header can only confirm it, never choose it.
        if header.get("alg").and_then(Value::as_str) != Some("EdDSA") {
            return Err(AuthError::invalid_token("unexpected alg"));
        }
        match header.get("typ").and_then(Value::as_str) {
            Some(header_typ) if header_typ.to_lowercase() == typ => {}
            _ => return Err(AuthError::invalid_token("unexpected typ")),
        }
        if header.get("crit").is_some() {
            return Err(AuthError::invalid_token("unsupported critical header"));
        }
        let kid = match header.get("kid").and_then(Value::as_str) {
            Some(kid) => kid.to_string(),
            None => return Err(AuthError::invalid_token("no kid")),
        };
        let key = keys
            .get(&kid)
            .ok_or_else(|| AuthError::invalid_token("signed with an unknown key"))?;
        let signature_bytes =
            b64url_decode(s).ok_or_else(|| AuthError::invalid_token("bad signature"))?;
        if signature_bytes.len() != 64 {
            return Err(AuthError::invalid_token("bad signature"));
        }
        let mut signature_array = [0u8; 64];
        signature_array.copy_from_slice(&signature_bytes);
        let signature = Signature::from_bytes(&signature_array);
        if key
            .verify(format!("{h}.{p}").as_bytes(), &signature)
            .is_err()
        {
            return Err(AuthError::invalid_token("bad signature"));
        }
        if payload.get("iss").and_then(Value::as_str) != Some(self.inner.options.issuer.as_str()) {
            return Err(AuthError::invalid_token("wrong issuer"));
        }
        let aud_ok = match payload.get("aud") {
            Some(Value::String(audience)) => audience == aud,
            Some(Value::Array(audiences)) => audiences.iter().any(|a| a.as_str() == Some(aud)),
            _ => false,
        };
        if !aud_ok {
            return Err(AuthError::invalid_token("wrong audience"));
        }
        let t = self.now_ms() as f64 / 1000.0;
        match claim_number(&payload, "iat") {
            Some(iat) if iat <= t + LEEWAY_S => {}
            _ => return Err(AuthError::invalid_token("issued in the future")),
        }
        if check_exp {
            match claim_number(&payload, "exp") {
                Some(exp) if t <= exp + LEEWAY_S => {}
                _ => return Err(AuthError::invalid_token("expired")),
            }
        }
        Ok(payload)
    }

    async fn verify_jwt(
        &self,
        token: &str,
        typ: &str,
        aud: &str,
        check_exp: bool,
    ) -> Result<Value, AuthError> {
        // Resolve the key first (fetching the JWKS when the kid is unknown
        // or the set is stale), then verify against the fetched keys.
        let header = {
            let parts: Vec<&str> = token.split('.').collect();
            if parts.len() != 3 {
                return Err(AuthError::invalid_token("not a JWT"));
            }
            parse_segment(parts[0])?
        };
        if header.get("alg").and_then(Value::as_str) != Some("EdDSA") {
            return Err(AuthError::invalid_token("unexpected alg"));
        }
        match header.get("typ").and_then(Value::as_str) {
            Some(header_typ) if header_typ.to_lowercase() == typ => {}
            _ => return Err(AuthError::invalid_token("unexpected typ")),
        }
        if header.get("crit").is_some() {
            return Err(AuthError::invalid_token("unsupported critical header"));
        }
        let kid = match header.get("kid").and_then(Value::as_str) {
            Some(kid) => kid.to_string(),
            None => return Err(AuthError::invalid_token("no kid")),
        };
        let _key = self.key_for(&kid).await?;
        let keys = {
            let state = self.inner.keys.lock().await;
            state.keys.clone()
        };
        self.verify_jwt_with_keys(token, typ, aud, check_exp, &keys)
    }

    pub async fn verify_access_token(&self, jwt: &str) -> Result<AccessClaims, AuthError> {
        let audience = self.audience().to_string();
        let claims = self
            .verify_jwt(jwt, ACCESS_TOKEN_TYP, &audience, true)
            .await?;
        access_claims(&claims)
    }

    /// Starts a sign-in: the authorize URL to redirect to, and the login
    /// cookie carrying the state / nonce / PKCE verifier.
    pub async fn start_login(&self, options: &StartLoginOptions) -> Result<StartLogin, AuthError> {
        if let Some(prompt) = &options.prompt {
            if prompt != "none" && prompt != "login" {
                return Err(AuthError::other("prompt must be none or login"));
            }
        }
        if let Some(max_age) = options.max_age {
            if max_age < 0 {
                return Err(AuthError::other("maxAge must be a whole number of seconds"));
            }
        }
        let discovery = self.discover().await?;
        let state = new_session_token();
        let nonce = new_session_token();
        let verifier = new_session_token();
        let redirect_url = authorize_url(
            &discovery.authorization_endpoint,
            &self.inner.options.client_id,
            &self.inner.options.redirect_uri,
            &state,
            &nonce,
            &verifier,
            options,
        );
        let login = LoginState {
            state,
            nonce,
            verifier,
            return_to: options
                .return_to
                .as_deref()
                .filter(|path| is_local_path(path))
                .unwrap_or("/")
                .to_string(),
            iat: self.now_ms() / 1000,
            max_age: options.max_age,
            fresh: options.prompt.as_deref() == Some("login"),
        };
        let value = b64url_encode(
            serde_json::to_string(&login)
                .expect("the login state serializes")
                .as_bytes(),
        );
        Ok(StartLogin {
            redirect_url,
            login_cookie: format!(
                "{LOGIN_COOKIE}={value}; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age={LOGIN_TTL_S}"
            ),
        })
    }

    /// Finishes a sign-in: `query` is the callback's raw query string,
    /// `cookie_header` the request's Cookie header.
    pub async fn finish_login(
        &self,
        query: &str,
        cookie_header: Option<&str>,
    ) -> Result<Login, AuthError> {
        let raw = read_cookie(cookie_header, LOGIN_COOKIE);
        let saved = match raw {
            Some(value) if is_b64url(&value) => Some(decode_login_cookie(&value)?),
            _ => None,
        };
        let login = match saved {
            Some(login)
                if !login.state.is_empty()
                    && !login.nonce.is_empty()
                    && !login.verifier.is_empty() =>
            {
                login
            }
            _ => return Err(AuthError::LoginError(LoginErrorCode::NoLoginCookie, None)),
        };
        let t = self.now_ms() as f64 / 1000.0;
        let iat = login.iat as f64;
        if t - iat > LOGIN_TTL_S as f64 || iat > t + LEEWAY_S {
            return Err(AuthError::LoginError(LoginErrorCode::LoginExpired, None));
        }
        let params = parse_query(query);
        if let Some(error) = params.get("error") {
            return Err(AuthError::LoginError(
                LoginErrorCode::AuthorizationError,
                Some(error.chars().take(64).collect()),
            ));
        }
        if !same_digest(
            params.get("state").map(String::as_str).unwrap_or(""),
            &login.state,
        ) {
            return Err(AuthError::LoginError(LoginErrorCode::StateMismatch, None));
        }
        let code = match params.get("code") {
            Some(code) if !code.is_empty() => code.clone(),
            _ => {
                return Err(AuthError::LoginError(LoginErrorCode::MissingCode, None));
            }
        };
        let answer = self
            .token_request(&[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", &self.inner.options.redirect_uri),
                ("code_verifier", &login.verifier),
            ])
            .await?;
        let access_token = match answer.get("access_token").and_then(Value::as_str) {
            Some(token) => token.to_string(),
            None => {
                return Err(AuthError::unavailable(
                    "the token endpoint answered without an access token or ID token",
                ))
            }
        };
        let id_token = match answer.get("id_token").and_then(Value::as_str) {
            Some(token) => token.to_string(),
            None => {
                return Err(AuthError::unavailable(
                    "the token endpoint answered without an access token or ID token",
                ))
            }
        };
        let claims = self.verify_access_token(&access_token).await?;
        let id_payload = self
            .verify_jwt(&id_token, ID_TOKEN_TYP, &self.inner.options.client_id, true)
            .await?;
        let id_claims = id_claims(&id_payload)?;
        if let Some(Value::Array(aud)) = id_payload.get("aud") {
            if aud.len() > 1
                && id_payload.get("azp").and_then(Value::as_str)
                    != Some(self.inner.options.client_id.as_str())
            {
                return Err(AuthError::invalid_token("wrong authorized party"));
            }
        }
        match &id_claims.nonce {
            Some(nonce) if same_digest(nonce, &login.nonce) => {}
            _ => return Err(AuthError::invalid_token("nonce mismatch")),
        }
        if id_claims.sub != claims.sub {
            return Err(AuthError::invalid_token(
                "the ID token names another subject",
            ));
        }
        // OIDC Core §3.1.3.7: with max_age or prompt=login, the sign-in
        // must be as recent as asked, whatever the authorization request
        // ended up as.
        if login.max_age.is_some() || login.fresh {
            let auth_time = match id_claims.auth_time {
                Some(auth_time) => auth_time,
                None => return Err(AuthError::invalid_token("no auth_time")),
            };
            if let Some(max_age) = login.max_age {
                if t - auth_time > max_age as f64 + LEEWAY_S {
                    return Err(AuthError::invalid_token(
                        "the sign-in is older than max_age",
                    ));
                }
            }
            if login.fresh && auth_time < iat - LEEWAY_S {
                return Err(AuthError::invalid_token(
                    "the sign-in is older than the login request",
                ));
            }
        }
        Ok(Login {
            claims,
            id_claims,
            access_token,
            refresh_token: answer
                .get("refresh_token")
                .and_then(Value::as_str)
                .map(str::to_string),
            return_to: if is_local_path(&login.return_to) {
                login.return_to.clone()
            } else {
                "/".to_string()
            },
            clear_cookie: format!(
                "{LOGIN_COOKIE}=; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=0"
            ),
        })
    }

    /// Refreshes an access token from a refresh token.
    pub async fn refresh(&self, refresh_token: &str) -> Result<Refreshed, AuthError> {
        let answer = self
            .token_request(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
            ])
            .await?;
        let access_token = match answer.get("access_token").and_then(Value::as_str) {
            Some(token) => token.to_string(),
            None => {
                return Err(AuthError::unavailable(
                    "the token endpoint answered without an access token",
                ))
            }
        };
        let claims = self.verify_access_token(&access_token).await?;
        Ok(Refreshed {
            claims,
            access_token,
            refresh_token: answer
                .get("refresh_token")
                .and_then(Value::as_str)
                .map(str::to_string),
        })
    }

    /// Revokes a refresh token. A missing revocation endpoint, or a
    /// refusal, is an `Other` error — callers that must not fail the
    /// request (logout, a refused callback) swallow it.
    pub async fn revoke(&self, refresh_token: &str) -> Result<(), AuthError> {
        let revocation_endpoint = match self.discover().await?.revocation_endpoint {
            Some(endpoint) => endpoint,
            None => return Err(AuthError::other("the provider has no revocation endpoint")),
        };
        let response = self
            .post(
                &revocation_endpoint,
                &[
                    ("token", refresh_token),
                    ("token_type_hint", "refresh_token"),
                ],
            )
            .await?;
        let status = response.status();
        let _ = response.bytes().await;
        if !status.is_success() {
            return Err(AuthError::other(format!(
                "revocation refused the request ({})",
                status.as_u16()
            )));
        }
        Ok(())
    }

    /// Verifies a security event token and dispatches its single event.
    pub async fn read_event(&self, body: &str) -> Result<AuthEvent, AuthError> {
        let audience = self.audience().to_string();
        let set = self
            .verify_jwt(body.trim(), SET_TYP, &audience, false)
            .await?;
        auth_event_from_payload(&set)
    }

    /// The end-session URL to send the browser to on logout.
    pub async fn logout_url(
        &self,
        post_logout_redirect: Option<&str>,
    ) -> Result<String, AuthError> {
        let end_session_endpoint = match self.discover().await?.end_session_endpoint {
            Some(endpoint) => endpoint,
            None => return Err(AuthError::other("the provider has no end_session_endpoint")),
        };
        let mut url = Url::parse(&end_session_endpoint)
            .map_err(|_| AuthError::other("the end_session_endpoint is not a URL"))?;
        url.query_pairs_mut()
            .append_pair("client_id", &self.inner.options.client_id);
        if let Some(redirect) = post_logout_redirect {
            url.query_pairs_mut()
                .append_pair("post_logout_redirect_uri", redirect);
        }
        Ok(url.to_string())
    }
}

/// The authorize URL for a sign-in: `response_type=code`,
/// `scope=openid profile email`, `state`, `nonce`, S256 `code_challenge`,
/// and `max_age` / `prompt` / `login_hint` when asked. Pure, so unit tests
/// can pin it without the network.
fn authorize_url(
    authorization_endpoint: &str,
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    nonce: &str,
    verifier: &str,
    options: &StartLoginOptions,
) -> String {
    let mut url = Url::parse(authorization_endpoint)
        .expect("the discovery document's authorization_endpoint is a URL");
    let challenge = b64url_encode(Sha256::digest(verifier.as_bytes()).as_slice());
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("response_type", "code");
        pairs.append_pair("client_id", client_id);
        pairs.append_pair("redirect_uri", redirect_uri);
        pairs.append_pair("scope", "openid profile email");
        pairs.append_pair("state", state);
        pairs.append_pair("nonce", nonce);
        pairs.append_pair("code_challenge", &challenge);
        pairs.append_pair("code_challenge_method", "S256");
        if let Some(prompt) = &options.prompt {
            pairs.append_pair("prompt", prompt);
        }
        if let Some(max_age) = options.max_age {
            pairs.append_pair("max_age", &max_age.to_string());
        }
        if let Some(login_hint) = &options.login_hint {
            pairs.append_pair("login_hint", login_hint);
        }
    }
    url.to_string()
}

/// The access token's claims, all five string claims required.
fn access_claims(payload: &Value) -> Result<AccessClaims, AuthError> {
    let get = |name: &str| -> Result<String, AuthError> {
        payload
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| AuthError::invalid_token(format!("no {name} claim")))
    };
    Ok(AccessClaims {
        iss: get("iss")?,
        sub: get("sub")?,
        aud: payload.get("aud").cloned().unwrap_or(Value::Null),
        iat: claim_number(payload, "iat").unwrap_or(0.0),
        exp: claim_number(payload, "exp").unwrap_or(0.0),
        sid: get("sid")?,
        username: get("username")?,
        name: get("name")?,
        role: get("role")?,
    })
}

fn id_claims(payload: &Value) -> Result<IdClaims, AuthError> {
    let get = |name: &str| -> Result<String, AuthError> {
        payload
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| AuthError::invalid_token(format!("no {name} claim")))
    };
    Ok(IdClaims {
        iss: get("iss")?,
        sub: get("sub")?,
        aud: payload.get("aud").cloned().unwrap_or(Value::Null),
        iat: claim_number(payload, "iat").unwrap_or(0.0),
        exp: claim_number(payload, "exp").unwrap_or(0.0),
        nonce: payload
            .get("nonce")
            .and_then(Value::as_str)
            .map(str::to_string),
        auth_time: claim_number(payload, "auth_time"),
        amr: payload.get("amr").and_then(Value::as_array).map(|array| {
            array
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        }),
        email: payload
            .get("email")
            .and_then(Value::as_str)
            .map(str::to_string),
        email_verified: payload.get("email_verified").and_then(Value::as_bool),
    })
}

/// A SET's payload to an `AuthEvent`: exactly one event type, with the
/// fields that type requires. Pure, so the dispatch is unit-testable.
fn auth_event_from_payload(set: &Value) -> Result<AuthEvent, AuthError> {
    let jti = match set.get("jti").and_then(Value::as_str) {
        Some(jti) if !jti.is_empty() => jti.to_string(),
        _ => return Err(AuthError::invalid_token("no jti")),
    };
    let events = set.get("events");
    let types: Vec<&str> = match events {
        Some(Value::Object(map)) => map.keys().map(String::as_str).collect(),
        _ => Vec::new(),
    };
    if types.len() != 1 {
        return Err(AuthError::invalid_token("a SET carries exactly one event"));
    }
    let event_type = types[0].to_string();
    let payload = match events.and_then(|e| e.get(&event_type)) {
        Some(Value::Object(_)) => events.unwrap().get(&event_type).unwrap(),
        _ => return Err(AuthError::invalid_token("malformed event payload")),
    };
    let mut event = AuthEvent {
        event_type: event_type.clone(),
        jti,
        sub: None,
        sid: None,
        role: None,
        id: None,
        invite: None,
    };
    let required: &[&str] = match event_type.as_str() {
        "session.ended" => &["sid"],
        "access.changed" => &["sub"],
        "user.disabled" => &["sub"],
        "invite.accepted" => &["invite", "sub"],
        "user.deleted" => &["sub"],
        "credential.revoked" => &["sub", "id"],
        _ => return Ok(event),
    };
    for field in required {
        match payload.get(*field).and_then(Value::as_str) {
            Some(value) => match *field {
                "sub" => event.sub = Some(value.to_string()),
                "sid" => event.sid = Some(value.to_string()),
                "id" => event.id = Some(value.to_string()),
                "invite" => event.invite = Some(value.to_string()),
                _ => {}
            },
            None => {
                return Err(AuthError::invalid_token(format!(
                    "{event_type} without {field}"
                )))
            }
        }
    }
    if event_type == "access.changed" {
        match payload.get("role") {
            Some(Value::Null) | None => event.role = None,
            Some(Value::String(role)) => event.role = Some(role.clone()),
            Some(_) => return Err(AuthError::invalid_token("access.changed without role")),
        }
    }
    Ok(event)
}

fn check_options(options: &AuthClientOptions) {
    fn parse_url(value: &str, name: &str) -> Url {
        Url::parse(value).unwrap_or_else(|_| panic!("{name} must be an absolute URL"))
    }
    let issuer = parse_url(&options.issuer, "issuer");
    let loopback = matches!(issuer.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    assert!(
        issuer.scheme() == "https" || (issuer.scheme() == "http" && loopback),
        "issuer must be an https URL (http only for localhost)"
    );
    assert!(
        issuer.query().is_none() && issuer.fragment().is_none(),
        "issuer must have no query or fragment"
    );
    if let Some(back) = &options.back_channel_url {
        let back_url = parse_url(back, "backChannelUrl");
        assert!(
            back_url.scheme() == "https" || back_url.scheme() == "http",
            "backChannelUrl must be an http or https URL"
        );
        assert!(
            back_url.query().is_none() && back_url.fragment().is_none(),
            "backChannelUrl must have no query or fragment"
        );
    }
    assert!(!options.client_id.is_empty(), "clientId is required");
    parse_url(&options.redirect_uri, "redirectUri");
    if let Some(secret) = &options.client_secret {
        assert!(
            !secret.is_empty(),
            "clientSecret must be a non-empty string when set"
        );
    }
    if let Some(audience) = &options.audience {
        assert!(
            !audience.is_empty(),
            "audience must be a non-empty string when set"
        );
    }
}

/// An Ed25519 JWK, or `None` when it is not one: only `OKP` / `Ed25519`
/// keys are accepted, anything else is refused.
fn import_key(jwk: &Value) -> Option<(String, VerifyingKey)> {
    if jwk.get("kty").and_then(Value::as_str) != Some("OKP") {
        return None;
    }
    if jwk.get("crv").and_then(Value::as_str) != Some("Ed25519") {
        return None;
    }
    if jwk.get("x").and_then(Value::as_str).is_none()
        || jwk.get("kid").and_then(Value::as_str).is_none()
    {
        return None;
    }
    if let Some(use_) = jwk.get("use").and_then(Value::as_str) {
        if use_ != "sig" {
            return None;
        }
    }
    if let Some(alg) = jwk.get("alg").and_then(Value::as_str) {
        if alg != "EdDSA" {
            return None;
        }
    }
    let x = b64url_decode(jwk.get("x").and_then(Value::as_str).unwrap())?;
    if x.len() != 32 {
        return None;
    }
    let mut bytes = [0u8; 32];
    bytes.copy_from_slice(&x);
    let key = VerifyingKey::from_bytes(&bytes).ok()?;
    Some((
        jwk.get("kid").and_then(Value::as_str).unwrap().to_string(),
        key,
    ))
}

/// A JWT segment decoded as a JSON object; anything else is `InvalidToken`.
fn parse_segment(segment: &str) -> Result<Value, AuthError> {
    let bytes =
        b64url_decode(segment).ok_or_else(|| AuthError::invalid_token("malformed segment"))?;
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(_)) => {
            Ok(serde_json::from_slice(&bytes).expect("the segment just parsed as a JSON object"))
        }
        _ => Err(AuthError::invalid_token("malformed segment")),
    }
}

fn decode_login_cookie(value: &str) -> Result<LoginState, AuthError> {
    let parsed = parse_segment(value)?;
    serde_json::from_value::<LoginState>(parsed)
        .map_err(|_| AuthError::invalid_token("malformed segment"))
}

/// A cookie's value, by name, from a Cookie header.
pub fn read_cookie(header: Option<&str>, name: &str) -> Option<String> {
    let header = header?;
    for part in header.split(';') {
        if let Some(eq) = part.find('=') {
            if part[..eq].trim() == name {
                return Some(part[eq + 1..].trim().to_string());
            }
        }
    }
    None
}

fn parse_query(query: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        map.entry(key.into_owned())
            .or_insert_with(|| value.into_owned());
    }
    map
}

fn claim_number(payload: &Value, name: &str) -> Option<f64> {
    payload.get(name).and_then(Value::as_f64)
}

/// A path on the app's own origin. Any control character, space or
/// backslash is refused, and the path must still resolve to the same origin.
fn is_local_path(path: &str) -> bool {
    if path.len() > 2048 || !path.starts_with('/') || path.starts_with("//") {
        return false;
    }
    if path
        .chars()
        .any(|c| c.is_control() || c == ' ' || c == '\u{7f}' || c == '\\')
    {
        return false;
    }
    let base = Url::parse("https://app.invalid").expect("the base URL parses");
    match base.join(path) {
        Ok(url) => url.origin().ascii_serialization() == "https://app.invalid",
        Err(_) => false,
    }
}

fn is_b64url(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The digest comparison for `state` and `nonce`: SHA-256 of each side,
/// compared in constant time, so the comparison leaks nothing about
/// where the strings differ.
fn same_digest(a: &str, b: &str) -> bool {
    use subtle::ConstantTimeEq;
    let digest = |s: &str| Sha256::digest(s.as_bytes());
    digest(a).as_slice().ct_eq(digest(b).as_slice()).unwrap_u8() == 1
}

/// `encodeURIComponent`, with spaces as `+` (the form encoding of the
/// Basic-auth pair, RFC 6749 §2.3.1).
fn form_encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(byte as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn error_code(answer: &Value, status: http::StatusCode) -> String {
    match answer.get("error").and_then(Value::as_str) {
        Some(error)
            if !error.is_empty()
                && error.len() <= 64
                && error
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'-') =>
        {
            error.to_string()
        }
        _ => status.as_u16().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use serde_json::json;

    fn test_options() -> AuthClientOptions {
        AuthClientOptions {
            issuer: "https://auth.example.test".to_string(),
            back_channel_url: Some("http://127.0.0.1:9".to_string()),
            client_id: "turnip-farm".to_string(),
            client_secret: Some("farm-secret".to_string()),
            redirect_uri: "http://127.0.0.1:1234/auth/callback".to_string(),
            audience: None,
        }
    }

    fn test_client(now_ms: i64) -> AuthClient {
        let client = reqwest::Client::new();
        AuthClient::new_with_clock(test_options(), client, Arc::new(move || now_ms))
    }

    /// A fresh Ed25519 keypair plus the one-key map the pure verifier takes.
    fn test_key() -> (SigningKey, HashMap<String, VerifyingKey>) {
        let signing = SigningKey::from_bytes(&[9u8; 32]);
        let mut keys = HashMap::new();
        keys.insert("k1".to_string(), signing.verifying_key());
        (signing, keys)
    }

    fn jwt(signing: &SigningKey, header: Value, payload: Value) -> String {
        let h = b64url_encode(serde_json::to_string(&header).unwrap().as_bytes());
        let p = b64url_encode(serde_json::to_string(&payload).unwrap().as_bytes());
        let signature = signing.sign(format!("{h}.{p}").as_bytes());
        format!("{h}.{p}.{}", b64url_encode(&signature.to_bytes()))
    }

    fn access_payload() -> Value {
        json!({
            "iss": "https://auth.example.test",
            "sub": "admin-sub-1",
            "aud": "turnip-farm",
            "iat": 1_700_000_000,
            "exp": 1_700_000_600,
            "sid": "admin-sid-1",
            "username": "maintainer",
            "name": "Maintainer",
            "role": "admin",
        })
    }

    fn access_token(signing: &SigningKey, payload: Value) -> String {
        jwt(
            signing,
            json!({"alg": "EdDSA", "typ": "at+jwt", "kid": "k1"}),
            payload,
        )
    }

    #[test]
    fn access_token_verifies_and_claims_are_required() {
        let client = test_client(1_700_000_100 * 1000);
        let (signing, keys) = test_key();
        let token = access_token(&signing, access_payload());
        let claims = client
            .verify_jwt_with_keys(&token, "at+jwt", "turnip-farm", true, &keys)
            .unwrap();
        assert_eq!(access_claims(&claims).unwrap().role, "admin");
        assert_eq!(access_claims(&claims).unwrap().username, "maintainer");

        // Each required claim missing is an InvalidToken.
        for claim in ["sub", "sid", "username", "name", "role"] {
            let mut payload = access_payload();
            payload.as_object_mut().unwrap().remove(claim);
            let token = access_token(&signing, payload);
            let claims = client
                .verify_jwt_with_keys(&token, "at+jwt", "turnip-farm", true, &keys)
                .unwrap();
            assert!(
                matches!(access_claims(&claims), Err(AuthError::InvalidToken(_))),
                "missing {claim} must fail"
            );
        }
    }

    #[test]
    fn jwt_rejects_wrong_alg_typ_issuer_audience_and_expiry() {
        let client = test_client(1_700_000_100 * 1000);
        let (signing, keys) = test_key();
        let check =
            |token: &str| client.verify_jwt_with_keys(token, "at+jwt", "turnip-farm", true, &keys);
        // Wrong alg.
        assert!(matches!(
            check(&jwt(
                &signing,
                json!({"alg": "RS256", "typ": "at+jwt", "kid": "k1"}),
                access_payload()
            )),
            Err(AuthError::InvalidToken(_))
        ));
        // Wrong typ (case-insensitive match is allowed: AT+JWT passes the
        // typ check but the token below also has the wrong audience path —
        // so use a plain wrong typ here).
        assert!(matches!(
            check(&jwt(
                &signing,
                json!({"alg": "EdDSA", "typ": "jwt", "kid": "k1"}),
                access_payload()
            )),
            Err(AuthError::InvalidToken(_))
        ));
        // Uppercase typ is accepted.
        assert!(check(&jwt(
            &signing,
            json!({"alg": "EdDSA", "typ": "AT+JWT", "kid": "k1"}),
            access_payload()
        ))
        .is_ok());
        // Unknown kid.
        assert!(matches!(
            check(&jwt(
                &signing,
                json!({"alg": "EdDSA", "typ": "at+jwt", "kid": "nope"}),
                access_payload()
            )),
            Err(AuthError::InvalidToken(_))
        ));
        // Wrong issuer.
        let mut payload = access_payload();
        payload["iss"] = json!("https://auth.evil.test");
        assert!(matches!(
            check(&access_token(&signing, payload)),
            Err(AuthError::InvalidToken(_))
        ));
        // Wrong audience.
        let mut payload = access_payload();
        payload["aud"] = json!("other-app");
        assert!(matches!(
            check(&access_token(&signing, payload)),
            Err(AuthError::InvalidToken(_))
        ));
        // Audience as an array containing ours passes.
        let mut payload = access_payload();
        payload["aud"] = json!(["other-app", "turnip-farm"]);
        assert!(check(&access_token(&signing, payload)).is_ok());
        // Expired.
        let mut payload = access_payload();
        payload["exp"] = json!(1_700_000_000);
        assert!(matches!(
            check(&access_token(&signing, payload)),
            Err(AuthError::InvalidToken(_))
        ));
        // Issued in the future (beyond leeway).
        let mut payload = access_payload();
        payload["iat"] = json!(1_700_000_200);
        assert!(matches!(
            check(&access_token(&signing, payload)),
            Err(AuthError::InvalidToken(_))
        ));
        // Tampered payload: the signature no longer matches.
        let token = access_token(&signing, access_payload());
        let mut parts: Vec<&str> = token.split('.').collect();
        let mut tampered = access_payload();
        tampered["role"] = json!("viewer");
        parts[1] = Box::leak(
            b64url_encode(serde_json::to_string(&tampered).unwrap().as_bytes()).into_boxed_str(),
        );
        assert!(matches!(
            check(&parts.join(".")),
            Err(AuthError::InvalidToken(_))
        ));
        // Not a JWT at all.
        assert!(matches!(
            check("not-a-jwt"),
            Err(AuthError::InvalidToken(_))
        ));
        assert!(matches!(check("a.b"), Err(AuthError::InvalidToken(_))));
    }

    #[test]
    fn id_token_typ_is_jwt_and_audience_is_the_client_id() {
        let client = test_client(1_700_000_100 * 1000);
        let (signing, keys) = test_key();
        let payload = json!({
            "iss": "https://auth.example.test",
            "sub": "admin-sub-1",
            "aud": "turnip-farm",
            "iat": 1_700_000_000,
            "exp": 1_700_000_600,
            "nonce": "n",
            "auth_time": 1_700_000_000,
            "amr": ["mfa"],
        });
        let token = jwt(
            &signing,
            json!({"alg": "EdDSA", "typ": "jwt", "kid": "k1"}),
            payload,
        );
        let verified = client
            .verify_jwt_with_keys(&token, "jwt", "turnip-farm", true, &keys)
            .unwrap();
        let claims = id_claims(&verified).unwrap();
        assert_eq!(claims.amr, Some(vec!["mfa".to_string()]));
        assert_eq!(claims.auth_time, Some(1_700_000_000.0));
        // The same token does not verify as an access token.
        assert!(matches!(
            client.verify_jwt_with_keys(&token, "at+jwt", "turnip-farm", true, &keys),
            Err(AuthError::InvalidToken(_))
        ));
    }

    #[test]
    fn set_event_dispatch_requires_exactly_one_typed_event() {
        // session.ended carries sid.
        let set = json!({
            "jti": "evt-1",
            "events": {"session.ended": {"sid": "sid-a"}},
        });
        let event = auth_event_from_payload(&set).unwrap();
        assert_eq!(event.event_type, "session.ended");
        assert_eq!(event.sid.as_deref(), Some("sid-a"));
        assert_eq!(event.sub, None);

        // access.changed to null means access removed.
        let set = json!({
            "jti": "evt-2",
            "events": {"access.changed": {"sub": "sub-x", "role": null}},
        });
        let event = auth_event_from_payload(&set).unwrap();
        assert_eq!(event.sub.as_deref(), Some("sub-x"));
        assert_eq!(event.role, None);

        // access.changed to a role carries it.
        let set = json!({
            "jti": "evt-3",
            "events": {"access.changed": {"sub": "sub-x", "role": "admin"}},
        });
        assert_eq!(
            auth_event_from_payload(&set).unwrap().role.as_deref(),
            Some("admin")
        );

        // user.disabled / user.deleted carry sub; invite.accepted carries
        // invite + sub; credential.revoked carries sub + id.
        for (event_type, fields) in [
            ("user.disabled", json!({"sub": "s"})),
            ("user.deleted", json!({"sub": "s"})),
            ("invite.accepted", json!({"invite": "inv-1", "sub": "s"})),
            ("credential.revoked", json!({"sub": "s", "id": "key_1"})),
        ] {
            let set = json!({"jti": "evt-4", "events": {event_type: fields}});
            let event = auth_event_from_payload(&set).unwrap();
            assert_eq!(event.event_type, event_type);
        }

        // An unknown type is returned with type + jti only.
        let set = json!({"jti": "evt-5", "events": {"something.else": {"sub": "s"}}});
        let event = auth_event_from_payload(&set).unwrap();
        assert_eq!(event.event_type, "something.else");
        assert_eq!(event.sub, None);

        // Two events, no events object, a missing jti, and a required
        // field missing are all InvalidToken.
        for set in [
            json!({"jti": "e", "events": {"a.b": {}, "c.d": {}}}),
            json!({"jti": "e"}),
            json!({"events": {"session.ended": {"sid": "s"}}}),
            json!({"jti": "e", "events": {"session.ended": {}}}),
            json!({"jti": "e", "events": {"session.ended": {"sid": 7}}}),
            json!({"jti": "e", "events": {"access.changed": {"sub": "s", "role": 7}}}),
            json!({"jti": "", "events": {"session.ended": {"sid": "s"}}}),
        ] {
            assert!(
                matches!(
                    auth_event_from_payload(&set),
                    Err(AuthError::InvalidToken(_))
                ),
                "must fail: {set}"
            );
        }
    }

    #[test]
    fn set_verification_checks_typ_audience_and_jti() {
        let client = test_client(1_700_000_100 * 1000);
        let (signing, keys) = test_key();
        let set_payload = json!({
            "iss": "https://auth.example.test",
            "aud": "turnip-farm",
            "iat": 1_700_000_000,
            "jti": "evt-9",
            "events": {"session.ended": {"sid": "sid-a"}},
        });
        // A SET has no exp requirement: an old iat still verifies.
        let token = jwt(
            &signing,
            json!({"alg": "EdDSA", "typ": "secevent+jwt", "kid": "k1"}),
            set_payload,
        );
        let verified = client
            .verify_jwt_with_keys(&token, "secevent+jwt", "turnip-farm", false, &keys)
            .unwrap();
        assert_eq!(
            auth_event_from_payload(&verified).unwrap().sid.as_deref(),
            Some("sid-a")
        );
        // Wrong typ for a SET.
        let token = jwt(
            &signing,
            json!({"alg": "EdDSA", "typ": "jwt", "kid": "k1"}),
            json!({
                "iss": "https://auth.example.test",
                "aud": "turnip-farm",
                "iat": 1_700_000_000,
                "jti": "evt-9",
                "events": {"session.ended": {"sid": "sid-a"}},
            }),
        );
        assert!(matches!(
            client.verify_jwt_with_keys(&token, "secevent+jwt", "turnip-farm", false, &keys),
            Err(AuthError::InvalidToken(_))
        ));
    }

    #[test]
    fn authorize_url_carries_the_code_flow_params_and_s256_challenge() {
        let options = StartLoginOptions {
            return_to: Some("/admin".to_string()),
            max_age: Some(86_400),
            prompt: None,
            login_hint: None,
        };
        let url = authorize_url(
            "https://auth.example.test/oauth/authorize",
            "turnip-farm",
            "http://127.0.0.1:1234/auth/callback",
            "state-1",
            "nonce-1",
            "verifier-1",
            &options,
        );
        let parsed = Url::parse(&url).unwrap();
        assert_eq!(parsed.host_str(), Some("auth.example.test"));
        let params: HashMap<String, String> = parsed
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(params["response_type"], "code");
        assert_eq!(params["client_id"], "turnip-farm");
        assert_eq!(params["scope"], "openid profile email");
        assert_eq!(params["state"], "state-1");
        assert_eq!(params["nonce"], "nonce-1");
        assert_eq!(params["code_challenge_method"], "S256");
        assert_eq!(params["max_age"], "86400");
        assert_eq!(
            params["redirect_uri"],
            "http://127.0.0.1:1234/auth/callback"
        );
        let expected_challenge = b64url_encode(Sha256::digest(b"verifier-1").as_slice());
        assert_eq!(params["code_challenge"], expected_challenge);
    }

    #[test]
    fn login_cookie_round_trips_and_rejects_non_local_return_paths() {
        assert!(is_local_path("/admin"));
        assert!(is_local_path("/"));
        assert!(!is_local_path("https://evil.example/admin"));
        assert!(!is_local_path("//evil.example/admin"));
        assert!(!is_local_path("/\\evil.example"));
        assert!(!is_local_path("/admin with space"));
        assert!(!is_local_path("admin"));
        assert!(!is_local_path("/\t/evil.example"));

        let login = LoginState {
            state: "s".to_string(),
            nonce: "n".to_string(),
            verifier: "v".to_string(),
            return_to: "/admin".to_string(),
            iat: 1_700_000_000,
            max_age: Some(86_400),
            fresh: false,
        };
        let value = b64url_encode(serde_json::to_string(&login).unwrap().as_bytes());
        let decoded = decode_login_cookie(&value).unwrap();
        assert_eq!(decoded.state, "s");
        assert_eq!(decoded.return_to, "/admin");
        assert_eq!(decoded.max_age, Some(86_400));
        assert!(!decoded.fresh);
        // A cookie that is not base64url, or not a JSON object, is invalid.
        assert!(matches!(
            decode_login_cookie("not json!!!"),
            Err(AuthError::InvalidToken(_))
        ));
        assert!(matches!(
            decode_login_cookie(&b64url_encode(b"[1,2]")),
            Err(AuthError::InvalidToken(_))
        ));
    }

    #[test]
    fn back_channel_rewrite_only_rewrites_issuer_urls() {
        let client = test_client(0);
        assert_eq!(
            client.via_back_channel("https://auth.example.test/.well-known/openid-configuration"),
            "http://127.0.0.1:9/.well-known/openid-configuration"
        );
        assert_eq!(
            client.via_back_channel("https://auth.example.test/oauth/token"),
            "http://127.0.0.1:9/oauth/token"
        );
        // A URL that merely shares a prefix is not rewritten.
        assert_eq!(
            client.via_back_channel("https://auth.example.test.evil.test/x"),
            "https://auth.example.test.evil.test/x"
        );
        // The issuer itself (no trailing path) rewrites to the bare base.
        assert_eq!(
            client.via_back_channel("https://auth.example.test"),
            "http://127.0.0.1:9"
        );
    }

    #[test]
    fn form_encode_matches_encode_uri_component_with_plus_spaces() {
        assert_eq!(form_encode("turnip-farm"), "turnip-farm");
        assert_eq!(form_encode("a b"), "a+b");
        assert_eq!(form_encode("a+b"), "a%2Bb");
        assert_eq!(form_encode("a/b?c"), "a%2Fb%3Fc");
    }

    #[test]
    fn same_digest_compares_by_hash_not_by_string() {
        assert!(same_digest("abc", "abc"));
        assert!(!same_digest("abc", "abd"));
        assert!(!same_digest("", "abc"));
    }

    #[test]
    fn jwk_import_accepts_only_ed25519_sig_keys() {
        let (_, keys) = test_key();
        let good = json!({
            "kty": "OKP", "crv": "Ed25519",
            "x": b64url_encode(keys["k1"].as_bytes()),
            "kid": "k1", "alg": "EdDSA", "use": "sig",
        });
        assert!(import_key(&good).is_some());
        // Wrong curve, wrong kty, wrong alg, wrong use, bad x length.
        for bad in [
            json!({"kty": "OKP", "crv": "P-256", "x": b64url_encode(keys["k1"].as_bytes()), "kid": "k1"}),
            json!({"kty": "RSA", "crv": "Ed25519", "x": b64url_encode(keys["k1"].as_bytes()), "kid": "k1"}),
            json!({"kty": "OKP", "crv": "Ed25519", "x": b64url_encode(keys["k1"].as_bytes()), "kid": "k1", "alg": "RS256"}),
            json!({"kty": "OKP", "crv": "Ed25519", "x": b64url_encode(keys["k1"].as_bytes()), "kid": "k1", "use": "enc"}),
            json!({"kty": "OKP", "crv": "Ed25519", "x": b64url_encode(b"short"), "kid": "k1"}),
            json!({"kty": "OKP", "crv": "Ed25519", "x": b64url_encode(keys["k1"].as_bytes())}),
        ] {
            assert!(import_key(&bad).is_none(), "must refuse: {bad}");
        }
    }
}
