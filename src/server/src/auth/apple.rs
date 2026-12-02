//! Talking to Sign in with Apple (BACKEND_DESIGN.md §7.1): verifying
//! Apple's JWTs, and exchanging an authorization code for Apple's tokens.
//!
//! A port of `src/auth/apple.ts`. The JWKS lives in `AppState`, one cache
//! per verifier — `jwks_cache` for identity tokens, `notification_jwks_cache`
//! for server-to-server notifications — because Bun creates one
//! `createRemoteJWKSet` per verifier (`src/index.ts`), so each fetches
//! once on first use. A single shared cache would fetch only once and the
//! transcript would differ. Each cache is fetched on first use, refetched
//! (rate-limited to one refetch per 30 s, the `jose` cooldown) when a token
//! names a `kid` the cache doesn't have, and trusted for at most 10 minutes
//! — past that age the cached keys are not used, and a refetch replaces
//! the whole set, so Apple's key rotation (and withdrawal) is picked up.
//! A JWKS fetch failure is the farm's fault (500), never the token's (401):
//! a 401 would send every client back to sign-in during an outage.

use std::collections::HashSet;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use http::header::CONTENT_TYPE;
use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};
use serde_json::Value;
use tokio::sync::RwLock;

use crate::server::{AppState, JwksCache};

pub const APPLE_ISSUER: &str = "https://appleid.apple.com";
pub const APPLE_JWKS_URL: &str = "https://appleid.apple.com/auth/keys";
pub const APPLE_TOKEN_URL: &str = "https://appleid.apple.com/auth/token";
pub const APPLE_REVOKE_URL: &str = "https://appleid.apple.com/auth/revoke";

/// "exp within a 60-second clock-skew leeway" (§7.1).
pub const CLOCK_TOLERANCE_SECONDS: u64 = 60;

/// How long a JWKS refetch is suppressed after the last successful fetch
/// (`jose`'s `createRemoteJWKSet` cooldown).
pub const JWKS_REFETCH_COOLDOWN_MS: u64 = 30_000;

/// How long a cached JWKS set is trusted (`jose`'s `createRemoteJWKSet`
/// reloads after 10 minutes and replaces the whole set): past this age
/// the keys are not used, so a key Apple withdrew stops being accepted
/// even when the fetch that would replace it hasn't run yet.
pub const JWKS_MAX_AGE_MS: u64 = 10 * 60 * 1000;

/// The client-secret JWT lives at most 5 minutes past its issue time.
const CLIENT_SECRET_TTL_SECS: u64 = 300;

/// The timeout on Apple's token and revoke endpoints, and on JWKS fetches.
const APPLE_TIMEOUT: Duration = Duration::from_secs(10);

/// What the farm reads from a verified Apple token, and nothing else: Apple
/// tokens also carry email and real-user claims, which the farm never keeps
/// (§8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppleIdentity {
    pub sub: String,
    pub nonce: Option<String>,
}

/// The request's fault: a malformed, forged, expired, or replayed token, or
/// an authorization code Apple rejects. The client gets 401 and signs in
/// again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppleError {
    /// The token or code itself is bad → 401.
    InvalidToken,
    /// Apple's endpoint is unreachable, timed out, or answered 5xx → 503
    /// `APPLE_UNAVAILABLE`.
    Unavailable,
    /// Anything else (a misconfigured farm, a JWKS outage) → 500.
    Internal(String),
}

impl std::fmt::Display for AppleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AppleError::InvalidToken => write!(f, "Invalid identity token"),
            AppleError::Unavailable => write!(f, "Apple is unavailable"),
            AppleError::Internal(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for AppleError {}

/// The tokens a successful code exchange returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppleTokens {
    pub id_token: String,
    pub refresh_token: String,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// JWT verification
// ---------------------------------------------------------------------------

/// Verifies an Apple identity token the §7.1 way — RS256 against Apple's
/// JWKS, iss, aud, exp, sub, and a 60-second clock-skew leeway — and
/// returns what the farm reads from it. A malformed, forged, or expired
/// token is `AppleError::InvalidToken`; anything else, such as the JWKS
/// being unreachable, is `AppleError::Internal`, so callers can answer 500
/// instead of blaming the token.
pub async fn verify_identity_token(
    state: &AppState,
    token: &str,
) -> Result<AppleIdentity, AppleError> {
    let claims = verify_apple_jwt(state, token, true, &state.jwks_cache).await?;
    let sub = match claims.get("sub") {
        Some(Value::String(sub)) if !sub.is_empty() => sub.clone(),
        _ => return Err(AppleError::InvalidToken),
    };
    let nonce = match claims.get("nonce") {
        Some(Value::String(nonce)) => Some(nonce.clone()),
        _ => None,
    };
    Ok(AppleIdentity { sub, nonce })
}

/// Verifies an Apple server-to-server notification payload the §7.1 way
/// (no `exp` on notifications): RS256 against Apple's JWKS, iss, aud. A
/// present `exp` is always validated. Returns the claims. The subject
/// lives inside `events` (§7.3) — no top-level `sub` is required.
pub async fn verify_notification_payload(
    state: &AppState,
    token: &str,
) -> Result<Value, AppleError> {
    verify_apple_jwt(state, token, false, &state.notification_jwks_cache).await
}

async fn verify_apple_jwt(
    state: &AppState,
    token: &str,
    require_exp: bool,
    cache: &RwLock<JwksCache>,
) -> Result<Value, AppleError> {
    let header = decode_header(token).map_err(|_| AppleError::InvalidToken)?;
    if header.alg != Algorithm::RS256 {
        return Err(AppleError::InvalidToken);
    }
    let kid = match header.kid {
        Some(kid) if !kid.is_empty() => kid,
        _ => return Err(AppleError::InvalidToken),
    };
    let key = decoding_key_for(state, &kid, cache).await?;
    let mut validation = Validation::new(Algorithm::RS256);
    validation.leeway = CLOCK_TOLERANCE_SECONDS;
    validation.validate_nbf = true;
    validation.set_issuer(&[APPLE_ISSUER]);
    validation.set_audience(&[state.config.app_bundle_id.as_str()]);
    validation.required_spec_claims = if require_exp {
        ["exp", "sub", "iss", "aud"]
            .iter()
            .map(|claim| (*claim).to_string())
            .collect::<HashSet<String>>()
    } else {
        // Notifications carry no `exp`; a present one is checked below.
        // `validate_exp` must be off or a missing `exp` fails validation.
        validation.validate_exp = false;
        ["iss", "aud"]
            .iter()
            .map(|claim| (*claim).to_string())
            .collect::<HashSet<String>>()
    };
    let claims = decode::<Value>(token, &key, &validation)
        .map_err(|_| AppleError::InvalidToken)?
        .claims;
    // `jose` checks a future `iat` only when `maxTokenAge` is passed, and
    // `src/auth/apple.ts` doesn't pass it, so Bun accepts one. This server
    // still rejects an `iat` more than the tolerance in the future; that
    // stricter check is intentional and stays.
    if let Some(Value::Number(iat)) = claims.get("iat") {
        if let Some(iat) = iat.as_u64() {
            if iat > now_secs().saturating_add(CLOCK_TOLERANCE_SECONDS) {
                return Err(AppleError::InvalidToken);
            }
        }
    }
    if !require_exp {
        if let Some(Value::Number(exp)) = claims.get("exp") {
            if let Some(exp) = exp.as_u64() {
                if exp < now_secs().saturating_sub(CLOCK_TOLERANCE_SECONDS) {
                    return Err(AppleError::InvalidToken);
                }
            }
        }
    }
    Ok(claims)
}

/// The RS256 key for `kid` from the JWKS cache this verifier owns,
/// refetching (rate-limited) when the cache doesn't know the `kid`. A
/// refetch that still doesn't know the `kid` is the token's fault (401);
/// a refetch that fails is the farm's (500).
async fn decoding_key_for(
    state: &AppState,
    kid: &str,
    cache: &RwLock<JwksCache>,
) -> Result<DecodingKey, AppleError> {
    if let Some(key) = key_from_cache(cache, kid).await {
        return Ok(key);
    }
    // Unknown kid: refetch unless the cooldown hasn't elapsed since the
    // last successful fetch — then the token is simply unknown.
    let cooled_down = {
        let cache = cache.read().await;
        now_ms().saturating_sub(cache.fetched_at_ms) >= JWKS_REFETCH_COOLDOWN_MS
            || cache.fetched_at_ms == 0
    };
    if cooled_down {
        fetch_jwks(state, cache).await?;
        if let Some(key) = key_from_cache(cache, kid).await {
            return Ok(key);
        }
    }
    Err(AppleError::InvalidToken)
}

/// The cached key for `kid`, if the cache holds a usable RSA key for it
/// and the cached set is still within its 10-minute trust window. A set
/// past that age answers `None` even for a `kid` it names, so the caller
/// refetches instead of trusting a key Apple may have withdrawn.
async fn key_from_cache(cache: &RwLock<JwksCache>, kid: &str) -> Option<DecodingKey> {
    let cache = cache.read().await;
    if cache.fetched_at_ms == 0 || now_ms().saturating_sub(cache.fetched_at_ms) > JWKS_MAX_AGE_MS {
        return None;
    }
    let jwk = cache
        .keys
        .iter()
        .find(|key| key.get("kid").and_then(Value::as_str) == Some(kid))?;
    let n = jwk.get("n")?.as_str()?;
    let e = jwk.get("e")?.as_str()?;
    DecodingKey::from_rsa_components(n, e).ok()
}

/// Fetches Apple's JWKS and replaces the cached set wholesale: keys the
/// fetch doesn't name are gone, so a withdrawn key stops being accepted.
async fn fetch_jwks(state: &AppState, cache: &RwLock<JwksCache>) -> Result<(), AppleError> {
    let response = state
        .http_client
        .get(APPLE_JWKS_URL)
        .timeout(APPLE_TIMEOUT)
        .send()
        .await
        .map_err(|_| AppleError::Internal("Apple's JWKS endpoint is unreachable".to_string()))?;
    if !response.status().is_success() {
        return Err(AppleError::Internal(format!(
            "Apple's JWKS endpoint answered {}",
            response.status()
        )));
    }
    let body: Value = response
        .json()
        .await
        .map_err(|_| AppleError::Internal("Apple's JWKS endpoint answered non-JSON".to_string()))?;
    let keys = match body.get("keys") {
        Some(Value::Array(keys)) => keys.clone(),
        _ => {
            return Err(AppleError::Internal(
                "Apple's JWKS endpoint answered without keys".to_string(),
            ));
        }
    };
    let mut cache = cache.write().await;
    cache.keys = keys;
    cache.fetched_at_ms = now_ms();
    Ok(())
}

// ---------------------------------------------------------------------------
// The client secret: an ES256 JWT minted per call (§7.1)
// ---------------------------------------------------------------------------

/// The client secret Apple's token endpoints require: an ES256 JWT with
/// `kid` = the key id, `iss` = the team id, `sub` = the bundle id,
/// `aud` = Apple's issuer, expiring 5 minutes after `iat`. Minted per call,
/// so it needs no caching.
pub fn mint_client_secret(
    team_id: &str,
    key_id: &str,
    client_id: &str,
    private_key_pem: &str,
) -> Result<String, AppleError> {
    use p256::ecdsa::{signature::Signer, SigningKey};
    use p256::pkcs8::DecodePrivateKey;

    let der = pem_to_der(private_key_pem).ok_or_else(|| {
        AppleError::Internal("APPLE_PRIVATE_KEY is not a valid ES256 PKCS#8 key".to_string())
    })?;
    let signing_key = SigningKey::from_pkcs8_der(&der).map_err(|_| {
        AppleError::Internal("APPLE_PRIVATE_KEY is not a valid ES256 PKCS#8 key".to_string())
    })?;
    let iat = now_secs();
    let header = serde_json::json!({ "alg": "ES256", "kid": key_id, "typ": "JWT" });
    let payload = serde_json::json!({
        "iss": team_id,
        "sub": client_id,
        "aud": APPLE_ISSUER,
        "iat": iat,
        "exp": iat + CLIENT_SECRET_TTL_SECS,
    });
    let header_b64 = crate::auth::tokens::b64url_encode(
        serde_json::to_vec(&header)
            .expect("the client-secret header serializes")
            .as_slice(),
    );
    let payload_b64 = crate::auth::tokens::b64url_encode(
        serde_json::to_vec(&payload)
            .expect("the client-secret payload serializes")
            .as_slice(),
    );
    let signing_input = format!("{header_b64}.{payload_b64}");
    let signature: p256::ecdsa::Signature = signing_key.sign(signing_input.as_bytes());
    let signature_b64 = crate::auth::tokens::b64url_encode(signature.to_bytes().as_slice());
    Ok(format!("{signing_input}.{signature_b64}"))
}

fn pem_to_der(pem: &str) -> Option<Vec<u8>> {
    let body: String = pem
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with("-----BEGIN") && !line.starts_with("-----END"))
        .collect();
    base64::engine::general_purpose::STANDARD.decode(body).ok()
}

/// The client secret for this server: `sub`/`client_id` is the bundle id.
fn client_secret_for(state: &AppState) -> Result<String, AppleError> {
    mint_client_secret(
        &state.config.apple.team_id,
        &state.config.apple.key_id,
        &state.config.app_bundle_id,
        &state.config.apple.private_key_pem,
    )
}

// ---------------------------------------------------------------------------
// Token exchange and revocation
// ---------------------------------------------------------------------------

/// The result of posting a form to an Apple endpoint: the status, and the
/// parsed JSON body when the answer was JSON.
struct AppleFormAnswer {
    status: u16,
    body: Option<Value>,
}

/// Posts a form to an Apple endpoint with the 10 s timeout. A transport
/// failure (unreachable, timeout) is `AppleError::Unavailable`; the status
/// mapping is the caller's — the body is `None` when the answer wasn't
/// JSON, exactly as `res.json().catch(() => null)` in the Bun code.
async fn post_apple_form(
    state: &AppState,
    url: &str,
    form: &[(&str, String)],
) -> Result<AppleFormAnswer, AppleError> {
    // Encode the form by hand instead of reqwest's `.form()`: `.form()`
    // sets `Content-Type: application/x-www-form-urlencoded` and a later
    // `.header()` appends rather than replaces, so the request would
    // carry a doubled value. Bun's fetch sends
    // `application/x-www-form-urlencoded;charset=UTF-8`; the body bytes
    // are the same form encoding either way.
    // `finish` borrows the serializer (`&mut self`), so the serializer
    // stays in scope unless it is dropped in a block first — and it is
    // not `Send`, so it must not be alive across the `.send().await`.
    let body = {
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        for (key, value) in form {
            serializer.append_pair(key, value);
        }
        serializer.finish()
    };
    let response = state
        .http_client
        .post(url)
        .timeout(APPLE_TIMEOUT)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded;charset=UTF-8")
        .body(body)
        .send()
        .await
        .map_err(|_| AppleError::Unavailable)?;
    let status = response.status().as_u16();
    let text = response.text().await.unwrap_or_default();
    let body = serde_json::from_str::<Value>(&text).ok();
    Ok(AppleFormAnswer { status, body })
}

fn form_error(body: &Option<Value>) -> String {
    match body {
        Some(Value::Object(map)) => match map.get("error") {
            Some(Value::String(error)) => error.clone(),
            _ => String::new(),
        },
        _ => String::new(),
    }
}

/// Exchanges an authorization code for Apple's tokens (§7.1). `invalid_grant`
/// is the token's fault (401); any other 4xx (e.g. `invalid_client`) means
/// the farm is misconfigured (500); 5xx/unreachable/timeout is 503.
pub async fn exchange_code(
    state: &AppState,
    authorization_code: &str,
) -> Result<AppleTokens, AppleError> {
    let client_secret = client_secret_for(state)?;
    let answer = post_apple_form(
        state,
        APPLE_TOKEN_URL,
        &[
            ("client_id", state.config.app_bundle_id.clone()),
            ("client_secret", client_secret),
            ("code", authorization_code.to_string()),
            ("grant_type", "authorization_code".to_string()),
        ],
    )
    .await?;
    if answer.status >= 500 {
        return Err(AppleError::Unavailable);
    }
    if !(200..300).contains(&answer.status) {
        // invalid_grant: the code expired, was already used, or was revoked.
        if form_error(&answer.body) == "invalid_grant" {
            return Err(AppleError::InvalidToken);
        }
        return Err(AppleError::Internal(format!(
            "Apple's token endpoint answered {} {}",
            answer.status,
            form_error(&answer.body)
        )));
    }
    // The refresh token's only job is revocation on account deletion
    // (§1.2.15); a sign-in without one could never be revoked.
    match &answer.body {
        Some(Value::Object(map)) => {
            let id_token = map.get("id_token").and_then(Value::as_str);
            let refresh_token = map.get("refresh_token").and_then(Value::as_str);
            match (id_token, refresh_token) {
                (Some(id_token), Some(refresh_token)) => Ok(AppleTokens {
                    id_token: id_token.to_string(),
                    refresh_token: refresh_token.to_string(),
                }),
                _ => Err(AppleError::Internal(
                    "Apple's token response lacks id_token or refresh_token".to_string(),
                )),
            }
        }
        _ => Err(AppleError::Internal(
            "Apple's token response lacks id_token or refresh_token".to_string(),
        )),
    }
}

/// Revokes an Apple refresh token (§1.2.15, §7.3): the farm's ES256 client
/// secret goes with the token. Apple answers 200 both when it revokes the
/// token and when the token was already invalid. Unreachable, timeout, or
/// 5xx is `AppleError::Unavailable` — the caller answers 503 with nothing
/// deleted. Any other answer is `AppleError::Internal`: the caller logs it
/// and deletes the account anyway, since the user's right to delete does
/// not depend on Apple's answer.
pub async fn revoke_refresh_token(state: &AppState, refresh_token: &str) -> Result<(), AppleError> {
    let client_secret = client_secret_for(state)?;
    let answer = post_apple_form(
        state,
        APPLE_REVOKE_URL,
        &[
            ("client_id", state.config.app_bundle_id.clone()),
            ("client_secret", client_secret),
            ("token", refresh_token.to_string()),
            ("token_type_hint", "refresh_token".to_string()),
        ],
    )
    .await?;
    if answer.status >= 500 {
        return Err(AppleError::Unavailable);
    }
    if !(200..300).contains(&answer.status) {
        return Err(AppleError::Internal(format!(
            "Apple's revoke endpoint answered {}",
            answer.status
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::{signature::Verifier, VerifyingKey};

    /// A real P-256 PKCS#8 key, generated once with openssl for the tests
    /// (never a production key) — the same test key `config.rs` uses.
    const TEST_PEM: &str = "-----BEGIN PRIVATE KEY-----\nMIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgfPA9DdrpCk6IS6Jw\nhI+Mpq8Pbatraebq8WemMHcQwZehRANCAASpaCrUH0sGH9ywhWF2CgWK7YjJahaB\nm5UxhA4dpeH4Cf2zAELtJ8YjbqqiMO0HbqNtj6eZvEWdMG2zmc+VHi1U\n-----END PRIVATE KEY-----";

    #[test]
    fn client_secret_has_the_apple_shape() {
        let secret = mint_client_secret("TEAM123456", "KEY1234567", "kim.hoie.turnip", TEST_PEM)
            .expect("the test key mints");
        let parts: Vec<&str> = secret.split('.').collect();
        assert_eq!(parts.len(), 3, "{secret}");
        let header: Value =
            serde_json::from_slice(&crate::auth::tokens::b64url_decode(parts[0]).unwrap()).unwrap();
        let payload: Value =
            serde_json::from_slice(&crate::auth::tokens::b64url_decode(parts[1]).unwrap()).unwrap();
        assert_eq!(header["alg"], "ES256");
        assert_eq!(header["kid"], "KEY1234567");
        assert_eq!(payload["iss"], "TEAM123456");
        assert_eq!(payload["sub"], "kim.hoie.turnip");
        assert_eq!(payload["aud"], "https://appleid.apple.com");
        let iat = payload["iat"].as_u64().expect("iat is a number");
        let exp = payload["exp"].as_u64().expect("exp is a number");
        assert_eq!(exp - iat, 300);
        assert!(iat <= now_secs() && now_secs() - iat < 60);
        // The signature verifies against the key's public half.
        let der = pem_to_der(TEST_PEM).unwrap();
        use p256::pkcs8::DecodePrivateKey;
        let signing_key =
            p256::ecdsa::SigningKey::from_pkcs8_der(&der).expect("the test key parses");
        let verifying_key = VerifyingKey::from(&signing_key);
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        let signature_bytes =
            crate::auth::tokens::b64url_decode(parts[2]).expect("the signature is base64url");
        assert_eq!(signature_bytes.len(), 64);
        let signature = p256::ecdsa::Signature::from_bytes(signature_bytes.as_slice().into())
            .expect("64 bytes are a P-256 signature");
        verifying_key
            .verify(signing_input.as_bytes(), &signature)
            .expect("the client secret verifies");
    }

    #[test]
    fn client_secret_rejects_a_garbage_key() {
        let err = mint_client_secret("T", "K", "kim.hoie.turnip", "not a pem")
            .expect_err("a garbage key cannot mint");
        assert_eq!(
            err,
            AppleError::Internal("APPLE_PRIVATE_KEY is not a valid ES256 PKCS#8 key".to_string())
        );
    }
}
