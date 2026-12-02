//! AWS SigV4 primitives shared by the presigned-URL signer
//! (`presign.rs`, ported from `src/r2/presign.ts`) and the header signer
//! (`ingest/store.rs`, ported from `src/ingest/store.ts`).
//!
//! Both use region `auto`, service `s3`, scope
//! `<date>/auto/s3/aws4_request`. The canonical-request construction here
//! follows the Bun code exactly, including its quirks:
//! - presigned URLs sign only `host` and use payload `UNSIGNED-PAYLOAD`;
//! - header-signed requests sign `host`, `x-amz-content-sha256`,
//!   `x-amz-date` plus any extra headers, lowercased and sorted.

use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

pub const REGION: &str = "auto";
pub const SERVICE: &str = "s3";
pub const ALGORITHM: &str = "AWS4-HMAC-SHA256";
pub const TERMINATOR: &str = "aws4_request";

/// SHA-256 digest of `data`.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize().into()
}

/// Hex SHA-256 of `data`.
pub fn sha256_hex(data: &[u8]) -> String {
    hex::encode(sha256(data))
}

/// Hex SHA-256 of the empty payload (`e3b0c442…`), for GET/DELETE/LIST.
pub fn empty_payload_sha256_hex() -> String {
    sha256_hex(&[])
}

/// HMAC-SHA-256 of `data` under `key`.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

/// The SigV4 signing key: `HMAC(HMAC(HMAC(HMAC("AWS4"+secret, date),
/// "auto"), "s3"), "aws4_request")`.
pub fn signing_key(secret_access_key: &str, date_stamp: &str) -> [u8; 32] {
    let k_date = hmac_sha256(
        format!("AWS4{secret_access_key}").as_bytes(),
        date_stamp.as_bytes(),
    );
    let k_region = hmac_sha256(&k_date, REGION.as_bytes());
    let k_service = hmac_sha256(&k_region, SERVICE.as_bytes());
    hmac_sha256(&k_service, TERMINATOR.as_bytes())
}

/// `(amz_date, date_stamp)` for `now`, i.e. `YYYYMMDDTHHMMSSZ` and
/// `YYYYMMDD`. Matches `toAmzDate` in `presign.ts` and `amzDates` in
/// `store.ts`.
pub fn amz_dates(now: DateTime<Utc>) -> (String, String) {
    let date_stamp = now.format("%Y%m%d").to_string();
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    (amz_date, date_stamp)
}

/// Credential scope for a date stamp: `<date>/auto/s3/aws4_request`.
pub fn credential_scope(date_stamp: &str) -> String {
    format!("{date_stamp}/{REGION}/{SERVICE}/{TERMINATOR}")
}

/// `encodeURIComponent` from JavaScript: leaves `A-Z a-z 0-9 - _ . ! ~ * ' ( )`
/// unescaped and percent-encodes every other UTF-8 byte with uppercase hex.
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        match b {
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
            | b')' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Encode each `/`-separated path segment; `/` stays a separator.
/// (S3 signs each path segment. `store.ts` additionally maps `%7E` back to
/// `~`, which is a no-op here because `~` is never escaped.)
pub fn encode_path_segments(key: &str) -> String {
    key.split('/')
        .map(encode_uri_component)
        .collect::<Vec<_>>()
        .join("/")
}

/// `k=v&k=v` with both sides `encodeURIComponent`-encoded, in the given
/// order (callers sort first when the canonical form requires it).
pub fn encode_query(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", encode_uri_component(k), encode_uri_component(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// The string to sign for a canonical request: algorithm, amz date, scope,
/// and the hex SHA-256 of the canonical request, joined with `\n`.
pub fn string_to_sign(amz_date: &str, scope: &str, canonical_request: &str) -> String {
    format!(
        "{ALGORITHM}\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    )
}

/// The hex signature for a string to sign under a signing key.
pub fn sign_string_to_sign(signing_key: &[u8; 32], string_to_sign: &str) -> String {
    hex::encode(hmac_sha256(signing_key, string_to_sign.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_uri_component_matches_js() {
        assert_eq!(
            encode_uri_component("sp ace/uni-é/file+name?.bin"),
            "sp%20ace%2Funi-%C3%A9%2Ffile%2Bname%3F.bin"
        );
        assert_eq!(encode_uri_component("a~b/c.d"), "a~b%2Fc.d");
        // Unreserved set stays bare, including ' ! * ( ).
        assert_eq!(encode_uri_component("AZaz09-_.!~*'()"), "AZaz09-_.!~*'()");
        assert_eq!(encode_uri_component("a/b"), "a%2Fb");
    }

    #[test]
    fn amz_dates_format() {
        use chrono::TimeZone;
        let now = Utc.with_ymd_and_hms(2026, 10, 14, 8, 0, 0).unwrap();
        assert_eq!(
            amz_dates(now),
            ("20261014T080000Z".to_string(), "20261014".to_string())
        );
    }

    #[test]
    fn empty_payload_hash_is_the_known_constant() {
        assert_eq!(
            empty_payload_sha256_hex(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }
}
