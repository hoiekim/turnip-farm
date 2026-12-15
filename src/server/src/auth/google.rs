//! Sign in with Google (BACKEND_DESIGN.md §7.1): verifying the ID token the
//! Android app gets from Credential Manager.
//!
//! Google's JWKS is the only Google endpoint the farm calls. There is no
//! code exchange and no token to keep: the ID token is checked once, at
//! sign-in, and the farm holds nothing of Google's afterwards, so deleting
//! the account has nothing at Google to revoke (§7.3).
//! The JWKS cache is `AppState::google_jwks_cache` (`auth/jwks.rs`). Google
//! being unreachable is `GoogleError::Unavailable` (503 `GOOGLE_UNAVAILABLE`),
//! never the token's fault (401): a 401 would send every client back to
//! sign-in during an outage.

use std::collections::HashSet;
use std::time::Duration;

use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use jsonwebtoken::{decode, decode_header, Algorithm, Validation};
use serde_json::Value;
use sha2::Sha256;

use crate::auth::jwks::{self, now_secs, JwksError, JwksSource, CLOCK_TOLERANCE_SECONDS};
use crate::server::AppState;

/// Both spellings Google's ID tokens carry as `iss`.
pub const GOOGLE_ISSUERS: [&str; 2] = ["https://accounts.google.com", "accounts.google.com"];
pub const GOOGLE_JWKS_URL: &str = "https://www.googleapis.com/oauth2/v3/certs";

/// `users.id` of a Google account is this prefix and a keyed hash of
/// Google's `sub` (§3, `user_id`). Apple's `sub` is digits, letters and dots,
/// so the two never collide, and Apple's notifications can never name a
/// Google account.
pub const GOOGLE_USER_ID_PREFIX: &str = "google:";

/// The timeout on JWKS fetches.
const GOOGLE_TIMEOUT: Duration = Duration::from_secs(10);

const GOOGLE_JWKS: JwksSource = JwksSource {
    url: GOOGLE_JWKS_URL,
    provider: "Google",
    timeout: GOOGLE_TIMEOUT,
};

/// What the farm reads from a verified Google ID token, and nothing else:
/// Google's tokens also carry the account's email, name and picture, which
/// the farm never keeps or logs (§8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoogleIdentity {
    pub sub: String,
    pub nonce: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoogleError {
    /// A malformed, forged, expired or misaddressed token → 401.
    InvalidToken,
    /// Google's JWKS endpoint is unreachable, timed out, or answered 5xx →
    /// 503 `GOOGLE_UNAVAILABLE`.
    Unavailable(String),
    /// Anything else (the JWKS endpoint answering something that isn't a
    /// key set) → 500.
    Internal(String),
}

impl std::fmt::Display for GoogleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GoogleError::InvalidToken => write!(f, "Invalid ID token"),
            GoogleError::Unavailable(message) | GoogleError::Internal(message) => {
                write!(f, "{message}")
            }
        }
    }
}

impl std::error::Error for GoogleError {}

/// The HMAC key for Google account ids, derived from the 32-byte
/// `APPLE_REFRESH_TOKEN_KEY` with HKDF-SHA-256 under its own label, as the
/// candidate key is (`tokens::derive_candidate_key`): the farm needs no
/// second secret and no two uses share a key (empty salt, info
/// "turnip-farm google accounts v1").
pub fn derive_account_key(secret: &[u8; 32]) -> [u8; 32] {
    let hkdf = Hkdf::<Sha256>::new(None, secret);
    let mut key = [0u8; 32];
    hkdf.expand(b"turnip-farm google accounts v1", &mut key)
        .expect("a 32-byte HKDF expansion cannot fail");
    key
}

/// The `users.id` of the Google account `sub`: `google:` and the lowercase
/// hex HMAC-SHA-256 of `sub` under `key` (`derive_account_key`). Google's
/// `sub` is the account's one ID across every app and Google's own public
/// pages (a Maps contributor link carries it), unlike Apple's per-team
/// pseudonym, so the farm stores only this keyed hash (§1.2.31, §8).
pub fn user_id(key: &[u8; 32], sub: &str) -> String {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key)
        .expect("an HMAC key of any length is accepted");
    mac.update(sub.as_bytes());
    format!("{GOOGLE_USER_ID_PREFIX}{}", hex::encode(mac.finalize().into_bytes()))
}

/// Verifies a Google ID token the §7.1 way — RS256 against Google's JWKS,
/// `iss` one of `GOOGLE_ISSUERS`, `aud` = `client_id` (`GOOGLE_CLIENT_ID`,
/// the server client ID the app asks Google for), `exp` and `sub`, with a
/// 60-second clock-skew leeway — and returns what the farm reads from it.
pub async fn verify_id_token(
    state: &AppState,
    client_id: &str,
    token: &str,
) -> Result<GoogleIdentity, GoogleError> {
    let header = decode_header(token).map_err(|_| GoogleError::InvalidToken)?;
    if header.alg != Algorithm::RS256 {
        return Err(GoogleError::InvalidToken);
    }
    let kid = match header.kid {
        Some(kid) if !kid.is_empty() => kid,
        _ => return Err(GoogleError::InvalidToken),
    };
    let key = match jwks::decoding_key(state, &GOOGLE_JWKS, &state.google_jwks_cache, &kid).await {
        Ok(Some(key)) => key,
        Ok(None) => return Err(GoogleError::InvalidToken),
        Err(JwksError::Unavailable(message)) => return Err(GoogleError::Unavailable(message)),
        Err(JwksError::Invalid(message)) => return Err(GoogleError::Internal(message)),
    };
    let mut validation = Validation::new(Algorithm::RS256);
    validation.leeway = CLOCK_TOLERANCE_SECONDS;
    validation.validate_nbf = true;
    validation.set_issuer(&GOOGLE_ISSUERS);
    validation.set_audience(&[client_id]);
    validation.required_spec_claims = ["exp", "sub", "iss", "aud"]
        .iter()
        .map(|claim| (*claim).to_string())
        .collect::<HashSet<String>>();
    let claims = decode::<Value>(token, &key, &validation)
        .map_err(|_| GoogleError::InvalidToken)?
        .claims;
    // Reject an `iat` more than the clock tolerance in the future.
    if let Some(Value::Number(iat)) = claims.get("iat") {
        if let Some(iat) = iat.as_u64() {
            if iat > now_secs().saturating_add(CLOCK_TOLERANCE_SECONDS) {
                return Err(GoogleError::InvalidToken);
            }
        }
    }
    let sub = match claims.get("sub") {
        Some(Value::String(sub)) if !sub.is_empty() => sub.clone(),
        _ => return Err(GoogleError::InvalidToken),
    };
    let nonce = match claims.get("nonce") {
        Some(Value::String(nonce)) => Some(nonce.clone()),
        _ => None,
    };
    Ok(GoogleIdentity { sub, nonce })
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{encode, EncodingKey, Header};
    use serde_json::json;

    /// A 2048-bit RSA PKCS#8 key, generated once with openssl for these
    /// tests (never a production key), and its public half as a JWK.
    const TEST_RSA_PEM: &str = "-----BEGIN PRIVATE KEY-----\nMIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQDRStKyQ5K66vmv\nitMvZsqsBu6R1styRPXUGe2qnUIvXjKQj/b5mwiS3Zr9ir8v2O5/Hg/ZxrdJ7iwR\niHbSzSbyKySe5C2hWxafbDck33xJ1P6COn6fCAVzHOdKzVgm9efrZ4Wh35IKTROl\nbb/gW1wbTLFTiTPO0IsP3VFglrURH1U4nbsKpDLyb1SWsrUk/d2KnuaIm//4HmdE\nUHy4WN37KaonjGpWSNTHaN3+M49zkXSS4qtEIuRhme+jVi5frlu6kcS1rMPZGJMt\nSwFr7BJHhZHkUZFoDOGQVjMhig67/iXqtlGINhqxIaWEGZ8f+ESUk3EDz1e6KFr+\nRUv0B5t7AgMBAAECggEADvcbh21R2yASgteu5SH5AQGtN8FqTRKa71577OoPbE//\nK/DCDLQQvLZa2aFSWBYEwRMsYqU/wD9nEvPf5zqN0TLTjLGtL5n8oqFRdMdZiEqn\neOFnjMXn5ITJvG1gIx0MnHu2Wvj1D4aBDqBWituNg6g2uniXkJoUhNRi+BXz/t7O\nSMzFJ6WoyziKQpib9QMT4YoEw06ncSc3AhwBd3AKnvOyz6NUqu72yJJg+DFdPNbJ\nEC9Q/j1ZUg8O6+mB6v9GdtYLuw2JHlvn9yndWcM8yQ/FqqRw+PKLCYPefwqgd7/r\ndfZUcYFt2yXayyqnyZ7oeRbwPBIkB0WVdzNEI5b5hQKBgQD9WY/1heyTg3igHyNe\nvpEmeeGwQZmHGel3h/7moRlQwmYmaAv1+HS4EqO9MGHf3GV0/k9DIXmHa+6XNK8b\n8nN2TVH5NKgGBYt6GPSoUUG1kRcyJRYg7yc4Ev4kwJOc8N2koT2SVqEKFi5gJ7yV\n4p1pe1fxyFIkTvX0BFg6dQEsXwKBgQDTe0fA43swMoj3N1B77GsVAvW8hOZMHohm\ni3h6V6oTIrsYtjKxHhsb1IJ4NM24Ue2zEK5UP1dcpWFvA4d/JaDc9ASg0wd7VvWm\nJUW9d/nTipjx20mN/K3nsMXntNatZCYJ0fIu0Y07sbNnZLcfIXlxYfnAbB2V9wNq\n5N9GM+UmZQKBgHaxrzBoPh4eSjU6YWfSAE72azYYhcU17puBq3qBn0qmyRTVSkVC\n0ewrT2sjb7dhmmblfl0FIdrARlew5xlAzbdvIiiO8ulfT6k0Z+szpoVaJHPpzCRB\n5y3uOAMf9ghhEHZA1Ifq7ie7nJ6P/1p5gSYaE2nDYDiChdh88JjymEohAoGBAJpY\nlFLT87mGeG4tYcFAGBsasOyo9kfB1P06d3CbAJa8t15ew3p/JXvXSm2e5DHNIbWZ\nzBHStNj6HrVeFwsWFGSOd75EpmY/XkOnWlHg+WWJ9vw1dmZ5bxb07kugsTmVKSnr\nn1zKNdDGbdBdMkU3MiItRpFIlwM3Z7ghWE8tWuX9AoGBAOY9tgsgYY+sLmVuJZ/V\nMyE/nwDTVzg3C0rJ4811PkJKr1Rw1q1LOImyst+EbW0iNm9wr1y8pCjkTI30sX7u\nrMKx2+bNWH9TH/jquVa3j8EWuIfrLXjhvUzopofqiK0uxFNJcEeHsclIbvs0GKNA\nWo4EsHwJ4BdCY43P29mI6R6J\n-----END PRIVATE KEY-----";
    const TEST_RSA_N: &str = "0UrSskOSuur5r4rTL2bKrAbukdbLckT11Bntqp1CL14ykI_2-ZsIkt2a_Yq_L9jufx4P2ca3Se4sEYh20s0m8isknuQtoVsWn2w3JN98SdT-gjp-nwgFcxznSs1YJvXn62eFod-SCk0TpW2_4FtcG0yxU4kzztCLD91RYJa1ER9VOJ27CqQy8m9UlrK1JP3dip7miJv_-B5nRFB8uFjd-ymqJ4xqVkjUx2jd_jOPc5F0kuKrRCLkYZnvo1YuX65bupHEtazD2RiTLUsBa-wSR4WR5FGRaAzhkFYzIYoOu_4l6rZRiDYasSGlhBmfH_hElJNxA89Xuiha_kVL9Aebew";
    const CLIENT_ID: &str = "123-test.apps.googleusercontent.com";

    async fn state_with_key(kid: &str) -> AppState {
        let state = crate::pipeline::test_state("p");
        jwks::prime_cache(
            &state.google_jwks_cache,
            vec![json!({ "kid": kid, "kty": "RSA", "alg": "RS256", "use": "sig", "n": TEST_RSA_N, "e": "AQAB" })],
        )
        .await;
        state
    }

    fn token(kid: &str, claims: Value) -> String {
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some(kid.to_string());
        let key = EncodingKey::from_rsa_pem(TEST_RSA_PEM.as_bytes()).expect("the test key parses");
        encode(&header, &claims, &key).expect("the test token signs")
    }

    fn claims(overrides: Value) -> Value {
        let now = now_secs();
        let mut claims = json!({
            "iss": "https://accounts.google.com",
            "azp": "456-android.apps.googleusercontent.com",
            "aud": CLIENT_ID,
            "sub": "110169484474386276334",
            "email": "someone@gmail.com",
            "email_verified": true,
            "name": "Some One",
            "picture": "https://lh3.googleusercontent.com/a/x",
            "nonce": "abc",
            "iat": now,
            "exp": now + 3600,
        });
        for (key, value) in overrides.as_object().unwrap() {
            if value.is_null() {
                claims.as_object_mut().unwrap().remove(key);
            } else {
                claims[key] = value.clone();
            }
        }
        claims
    }

    #[tokio::test]
    async fn a_google_token_verifies_under_either_issuer_spelling() {
        let state = state_with_key("g1").await;
        for issuer in GOOGLE_ISSUERS {
            let identity = verify_id_token(&state, CLIENT_ID, &token("g1", claims(json!({ "iss": issuer }))))
                .await
                .expect("a well-formed token verifies");
            assert_eq!(
                identity,
                GoogleIdentity {
                    sub: "110169484474386276334".to_string(),
                    nonce: Some("abc".to_string()),
                }
            );
        }
    }

    #[tokio::test]
    async fn a_token_without_a_nonce_verifies_with_none() {
        let state = state_with_key("g1").await;
        let identity = verify_id_token(&state, CLIENT_ID, &token("g1", claims(json!({ "nonce": null }))))
            .await
            .expect("the nonce is the caller's to require");
        assert_eq!(identity.nonce, None);
    }

    #[tokio::test]
    async fn bad_tokens_are_invalid() {
        let state = state_with_key("g1").await;
        let now = now_secs();
        let cases = [
            ("wrong aud", token("g1", claims(json!({ "aud": "456-android.apps.googleusercontent.com" })))),
            ("wrong iss", token("g1", claims(json!({ "iss": "https://appleid.apple.com" })))),
            ("expired", token("g1", claims(json!({ "exp": now - 120 })))),
            ("no exp", token("g1", claims(json!({ "exp": null })))),
            ("iat ahead", token("g1", claims(json!({ "iat": now + 600 })))),
            ("no sub", token("g1", claims(json!({ "sub": null })))),
            ("empty sub", token("g1", claims(json!({ "sub": "" })))),
            // Fetched under a second ago, so the cooldown keeps the unknown
            // kid from refetching: no network in a unit test.
            ("unknown kid", token("g2", claims(json!({})))),
            ("malformed", "not-a-jwt".to_string()),
        ];
        for (name, token) in cases {
            assert_eq!(
                verify_id_token(&state, CLIENT_ID, &token).await,
                Err(GoogleError::InvalidToken),
                "{name}"
            );
        }
        let hs256 = encode(
            &Header::new(Algorithm::HS256),
            &claims(json!({})),
            &EncodingKey::from_secret(b"secret"),
        )
        .unwrap();
        assert_eq!(verify_id_token(&state, CLIENT_ID, &hs256).await, Err(GoogleError::InvalidToken));
    }

    #[test]
    fn a_google_user_id_is_a_keyed_hash_of_the_sub() {
        // Vectors computed outside the farm (Python's hmac and an RFC 5869
        // HKDF), over the conformance key (32 x 0x07) and the zero key.
        let sub = "110169484474386276334";
        assert_eq!(
            user_id(&derive_account_key(&[7u8; 32]), sub),
            "google:3749cde0be6e6ed106fce774a6664a875f6de7c32c6c07a1e102e0d60dd375e7"
        );
        assert_eq!(
            user_id(&derive_account_key(&[0u8; 32]), sub),
            "google:0fc42ff9d26ab2a958f0270cde18e1bad09f26b146310d367eb6c3936c6821b5"
        );
        // Not the candidate key: the two uses never share one.
        assert_ne!(
            derive_account_key(&[7u8; 32]),
            crate::auth::tokens::derive_candidate_key(&[7u8; 32])
        );
    }
}
