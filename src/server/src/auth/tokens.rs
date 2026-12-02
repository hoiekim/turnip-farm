//! Farm-side secrets (BACKEND_DESIGN.md §3, §7.1): session tokens, stored
//! only as SHA-256 hashes, and Apple refresh tokens, stored only encrypted.
//!
//! A port of `src/auth/tokens.ts` plus the candidate-key derivation from
//! `src/labels.ts` (`deriveCandidateKey` / `candidateAccountHash`), which
//! account deletion needs and no other Rust module owns yet.

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use base64::Engine;
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use rand::TryRngCore;
use sha2::{Digest, Sha256};

/// 32 bytes from a CSPRNG, base64url without padding: 43 characters.
pub fn new_session_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng
        .try_fill_bytes(&mut bytes)
        .expect("the OS RNG is available");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Lowercase hex SHA-256 of a string's UTF-8 bytes.
pub fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    hex::encode(digest)
}

/// Base64url without padding.
pub fn b64url_encode(data: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(data)
}

/// Base64url without padding; `None` when the input is not base64url.
pub fn b64url_decode(text: &str) -> Option<Vec<u8>> {
    if text.is_empty()
        || !text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(text)
        .ok()
}

const NONCE_BYTES: usize = 12;

/// AES-256-GCM with the user ID as additional authenticated data, so a
/// ciphertext only decrypts on its own user's row. Layout:
/// 12-byte nonce || ciphertext || 16-byte tag.
pub fn encrypt_refresh_token(
    key: &[u8; 32],
    user_id: &str,
    token: &str,
) -> Result<Vec<u8>, aes_gcm::Error> {
    // The key is statically 32 bytes, so this cannot fail.
    let cipher = Aes256Gcm::new_from_slice(key).expect("a 32-byte AES-256-GCM key");
    let mut nonce_bytes = [0u8; NONCE_BYTES];
    rand::rngs::OsRng
        .try_fill_bytes(&mut nonce_bytes)
        .expect("the OS RNG is available");
    let sealed = cipher.encrypt(
        Nonce::from_slice(&nonce_bytes),
        Payload {
            msg: token.as_bytes(),
            aad: user_id.as_bytes(),
        },
    )?;
    let mut out = Vec::with_capacity(NONCE_BYTES + sealed.len());
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&sealed);
    Ok(out)
}

pub fn decrypt_refresh_token(
    key: &[u8; 32],
    user_id: &str,
    blob: &[u8],
) -> Result<String, aes_gcm::Error> {
    if blob.len() < NONCE_BYTES {
        return Err(aes_gcm::Error);
    }
    // The key is statically 32 bytes, so this cannot fail.
    let cipher = Aes256Gcm::new_from_slice(key).expect("a 32-byte AES-256-GCM key");
    let plain = cipher.decrypt(
        Nonce::from_slice(&blob[..NONCE_BYTES]),
        Payload {
            msg: &blob[NONCE_BYTES..],
            aad: user_id.as_bytes(),
        },
    )?;
    String::from_utf8(plain).map_err(|_| aes_gcm::Error)
}

/// The HMAC key for candidate counts, derived from the 32-byte
/// `APPLE_REFRESH_TOKEN_KEY` with HKDF-SHA-256 under its own label, so the
/// farm needs no second secret and the two uses never share a key
/// (`deriveCandidateKey` in `src/labels.ts`: empty salt, info
/// "turnip-farm label candidates v1").
pub fn derive_candidate_key(secret: &[u8; 32]) -> [u8; 32] {
    let hkdf = Hkdf::<Sha256>::new(None, secret);
    let mut key = [0u8; 32];
    hkdf.expand(b"turnip-farm label candidates v1", &mut key)
        .expect("a 32-byte HKDF expansion cannot fail");
    key
}

/// Lowercase hex HMAC-SHA-256 of the account id: the only account trace on
/// a candidate (`candidateAccountHash` in `src/labels.ts`).
pub fn candidate_account_hash(key: &[u8; 32], user_id: &str) -> String {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key)
        .expect("an HMAC key of any length is accepted");
    mac.update(user_id.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_hex_matches_the_known_vector() {
        assert_eq!(
            sha256_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(sha256_hex(""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    }

    #[test]
    fn new_session_token_is_43_chars_base64url() {
        for _ in 0..100 {
            let token = new_session_token();
            assert_eq!(token.len(), 43, "{token}");
            assert!(
                token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
                "{token}"
            );
        }
        assert_ne!(new_session_token(), new_session_token());
    }

    #[test]
    fn session_token_hash_is_stable_lowercase_hex() {
        let token = new_session_token();
        let hash = sha256_hex(&token);
        assert_eq!(hash.len(), 64);
        assert!(hash.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
        assert_eq!(hash, sha256_hex(&token));
    }

    #[test]
    fn refresh_token_round_trips_and_is_bound_to_the_user() {
        let key = [7u8; 32];
        let sealed = encrypt_refresh_token(&key, "user-1", "refresh-token-abc").unwrap();
        // 12-byte nonce + plaintext + 16-byte tag.
        assert_eq!(sealed.len(), 12 + "refresh-token-abc".len() + 16);
        assert_eq!(decrypt_refresh_token(&key, "user-1", &sealed).unwrap(), "refresh-token-abc");
        // Another user's row cannot decrypt it (the user id is the AAD).
        assert!(decrypt_refresh_token(&key, "user-2", &sealed).is_err());
        // A truncated blob cannot decrypt.
        assert!(decrypt_refresh_token(&key, "user-1", &sealed[..20]).is_err());
        assert!(decrypt_refresh_token(&key, "user-1", &[]).is_err());
        // A fresh encryption of the same token differs (random nonce).
        let sealed2 = encrypt_refresh_token(&key, "user-1", "refresh-token-abc").unwrap();
        assert_ne!(sealed, sealed2);
    }

    #[test]
    fn candidate_hash_matches_the_bun_hkdf_vectors() {
        // Vectors computed with the harness's own HKDF derivation
        // (conformance/harness/seed/contrib.ts) over the 32 x 0x07 key.
        let key = derive_candidate_key(&[7u8; 32]);
        assert_eq!(
            candidate_account_hash(&key, "test-user"),
            "eda848b7618140384dc8ed4526cab31d8885b0c912c58cfea83be0191860f3e9"
        );
        assert_eq!(
            candidate_account_hash(&key, "001234.abcdef.01"),
            "5a3edebc9f0b28d18965ea82aad340ed51c1f5d834847c0d8f59ddebb9dc8607"
        );
    }

    #[test]
    fn b64url_round_trips() {
        assert_eq!(b64url_encode(b"\xfb\xff"), "-_8");
        assert_eq!(b64url_decode("-_8").unwrap(), b"\xfb\xff");
        assert_eq!(b64url_decode(""), None);
        assert_eq!(b64url_decode("a+b"), None);
        assert_eq!(b64url_decode("a=b"), None);
    }
}
