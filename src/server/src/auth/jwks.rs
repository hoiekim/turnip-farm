//! The JWKS caches behind the sign-in verifiers (BACKEND_DESIGN.md §7.1):
//! Apple's identity tokens and notifications (`auth/apple.rs`) and Google's
//! ID tokens (`auth/google.rs`).
//!
//! Each verifier owns one cache in `AppState`. A cache is fetched on first
//! use, refetched (rate-limited to one refetch per 30 s) when a token names
//! a `kid` the cache doesn't have, and trusted for at most 10 minutes —
//! past that age the cached keys are not used, and a refetch replaces the
//! whole set, so the provider's key rotation (and withdrawal) is picked up.
//! What a failed fetch means is each verifier's to say: Apple's answers
//! 500, Google's 503 when Google is unreachable (§7.3).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jsonwebtoken::DecodingKey;
use serde_json::Value;
use tokio::sync::RwLock;

use crate::server::{AppState, JwksCache};

/// "exp within a 60-second clock-skew leeway" (§7.1), for every verifier.
pub const CLOCK_TOLERANCE_SECONDS: u64 = 60;

/// How long a JWKS refetch is suppressed after the last successful fetch.
pub const JWKS_REFETCH_COOLDOWN_MS: u64 = 30_000;

/// How long a cached JWKS set is trusted (a refetch replaces the whole
/// set): past this age the keys are not used, so a key the provider
/// withdrew stops being accepted even when the fetch that would replace it
/// hasn't run yet.
pub const JWKS_MAX_AGE_MS: u64 = 10 * 60 * 1000;

/// Where a provider publishes its keys.
pub struct JwksSource {
    pub url: &'static str,
    /// The provider's name, for the error messages.
    pub provider: &'static str,
    pub timeout: Duration,
}

/// Why a JWKS fetch failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JwksError {
    /// The endpoint is unreachable, timed out, answered 5xx, or cut its
    /// answer off after the headers.
    Unavailable(String),
    /// The endpoint answered, but not with a key set: a 4xx, a body that
    /// isn't JSON, or JSON without `keys`.
    Invalid(String),
}

impl JwksError {
    pub fn into_message(self) -> String {
        match self {
            JwksError::Unavailable(message) | JwksError::Invalid(message) => message,
        }
    }
}

pub fn now_secs() -> u64 {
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

/// The RS256 key for `kid` from `cache`, refetching (rate-limited) when the
/// cache doesn't know the `kid`. `Ok(None)` means the token names a key the
/// provider doesn't publish — the token's fault (401); `Err` means the
/// refetch failed.
pub async fn decoding_key(
    state: &AppState,
    source: &JwksSource,
    cache: &RwLock<JwksCache>,
    kid: &str,
) -> Result<Option<DecodingKey>, JwksError> {
    if let Some(key) = key_from_cache(cache, kid).await {
        return Ok(Some(key));
    }
    // Unknown kid: refetch unless the cooldown hasn't elapsed since the
    // last successful fetch — then the token is simply unknown.
    let cooled_down = {
        let cache = cache.read().await;
        now_ms().saturating_sub(cache.fetched_at_ms) >= JWKS_REFETCH_COOLDOWN_MS
            || cache.fetched_at_ms == 0
    };
    if cooled_down {
        fetch_jwks(state, source, cache).await?;
        if let Some(key) = key_from_cache(cache, kid).await {
            return Ok(Some(key));
        }
    }
    Ok(None)
}

/// The cached key for `kid`, if the cache holds a usable RSA key for it
/// and the cached set is still within its 10-minute trust window. A set
/// past that age answers `None` even for a `kid` it names, so the caller
/// refetches instead of trusting a key the provider may have withdrawn.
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

/// Fetches the provider's JWKS and replaces the cached set wholesale: keys
/// the fetch doesn't name are gone, so a withdrawn key stops being
/// accepted.
async fn fetch_jwks(
    state: &AppState,
    source: &JwksSource,
    cache: &RwLock<JwksCache>,
) -> Result<(), JwksError> {
    let provider = source.provider;
    let response = state
        .http_client
        .get(source.url)
        .timeout(source.timeout)
        .send()
        .await
        .map_err(|_| JwksError::Unavailable(format!("{provider}'s JWKS endpoint is unreachable")))?;
    let status = response.status();
    if !status.is_success() {
        let message = format!("{provider}'s JWKS endpoint answered {status}");
        return Err(if status.is_server_error() {
            JwksError::Unavailable(message)
        } else {
            JwksError::Invalid(message)
        });
    }
    // The body is read whole before it is parsed: a connection that drops
    // or stalls past the timeout after the headers is an outage, not a
    // malformed answer.
    let bytes = response
        .bytes()
        .await
        .map_err(|_| JwksError::Unavailable(format!("{provider}'s JWKS answer was cut off")))?;
    let body: Value = serde_json::from_slice(&bytes)
        .map_err(|_| JwksError::Invalid(format!("{provider}'s JWKS endpoint answered non-JSON")))?;
    let keys = match body.get("keys") {
        Some(Value::Array(keys)) => keys.clone(),
        _ => {
            return Err(JwksError::Invalid(format!(
                "{provider}'s JWKS endpoint answered without keys"
            )));
        }
    };
    let mut cache = cache.write().await;
    cache.keys = keys;
    cache.fetched_at_ms = now_ms();
    Ok(())
}

/// Fills `cache` with `keys` as if they had just been fetched (unit tests).
#[cfg(test)]
pub async fn prime_cache(cache: &RwLock<JwksCache>, keys: Vec<Value>) {
    let mut cache = cache.write().await;
    cache.keys = keys;
    cache.fetched_at_ms = now_ms();
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Serves one connection: reads the request, writes `response`, holds
    /// the socket for `hold`, then closes it. Returns the URL.
    async fn serve_once(response: &'static [u8], hold: Duration) -> &'static str {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut request = [0u8; 4096];
                let _ = socket.read(&mut request).await;
                let _ = socket.write_all(response).await;
                tokio::time::sleep(hold).await;
            }
        });
        Box::leak(format!("http://127.0.0.1:{port}/certs").into_boxed_str())
    }

    async fn fetch(response: &'static [u8], hold: Duration) -> Result<(), JwksError> {
        let state = crate::pipeline::test_state("p");
        let source = JwksSource {
            url: serve_once(response, hold).await,
            provider: "Test",
            timeout: Duration::from_millis(300),
        };
        fetch_jwks(&state, &source, &RwLock::new(JwksCache::default())).await
    }

    const CUT_OFF: &[u8] =
        b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 4096\r\n\r\n{\"keys\":[{\"kty\":";

    #[tokio::test]
    async fn a_connection_dropped_after_the_headers_is_an_outage() {
        assert_eq!(
            fetch(CUT_OFF, Duration::ZERO).await,
            Err(JwksError::Unavailable("Test's JWKS answer was cut off".into()))
        );
    }

    #[tokio::test]
    async fn an_answer_that_stalls_past_the_timeout_is_an_outage() {
        assert_eq!(
            fetch(CUT_OFF, Duration::from_secs(5)).await,
            Err(JwksError::Unavailable("Test's JWKS answer was cut off".into()))
        );
    }

    #[tokio::test]
    async fn a_whole_answer_that_is_not_json_is_invalid() {
        assert_eq!(
            fetch(
                b"HTTP/1.1 200 OK\r\ncontent-length: 13\r\nconnection: close\r\n\r\n<html></html>",
                Duration::ZERO
            )
            .await,
            Err(JwksError::Invalid("Test's JWKS endpoint answered non-JSON".into()))
        );
    }
}
