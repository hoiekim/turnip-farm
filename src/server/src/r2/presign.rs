//! AWS SigV4 presigned URLs for R2 (ported from `src/r2/presign.ts`).
//! R2 is S3-compatible; region is `auto`. Only the `host` header is signed,
//! so the client may attach the checksum header the transport-integrity
//! layer requires. Virtual-host style:
//! `https://<bucket>.<account>.r2.cloudflarestorage.com/<key>?…`
//!
//! TTLs follow the Bun code exactly: `presign_put` / `presign_get` use
//! `PRESIGN_TTL_SEC` (15 minutes, per the endpoint specs); the
//! `R2Client::get_stream` / `delete_object` paths call `presign_url`
//! directly with 60 seconds.

use chrono::{DateTime, Duration, Utc};

use super::sigv4;
use crate::r2::R2Config;

/// 15 minutes, per the endpoint specs (§7.3 POST /api/sources,
/// GET /api/sources/:id/pose).
pub const PRESIGN_TTL_SEC: u64 = 15 * 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresignedUrl {
    pub url: String,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresignMethod {
    Get,
    Put,
    Delete,
}

impl PresignMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Put => "PUT",
            Self::Delete => "DELETE",
        }
    }
}

pub fn r2_host(cfg: &R2Config) -> String {
    format!("{}.{}.r2.cloudflarestorage.com", cfg.bucket, cfg.account_id)
}

/// The canonical request `presign.ts` signs, exposed for unit tests so
/// the construction can be compared against the Bun code's for fixed
/// inputs without going through the whole URL.
pub fn canonical_request_for_presign(
    method: PresignMethod,
    host: &str,
    key: &str,
    canonical_query: &str,
) -> String {
    let canonical_uri = format!("/{}", sigv4::encode_path_segments(key));
    [
        method.as_str(),
        &canonical_uri,
        canonical_query,
        &format!("host:{host}"),
        "",
        "host",
        "UNSIGNED-PAYLOAD",
    ]
    .join("\n")
}

pub fn presign_url(
    cfg: &R2Config,
    method: PresignMethod,
    key: &str,
    expires_in_sec: u64,
    now: DateTime<Utc>,
) -> PresignedUrl {
    let host = r2_host(cfg);
    let (amz_date, date_stamp) = sigv4::amz_dates(now);
    let scope = sigv4::credential_scope(&date_stamp);
    let canonical_uri = format!("/{}", sigv4::encode_path_segments(key));

    // Listed order is also sorted order; the fake re-sorts when verifying.
    let query: [(&str, String); 5] = [
        ("X-Amz-Algorithm", sigv4::ALGORITHM.to_string()),
        (
            "X-Amz-Credential",
            format!("{}/{}", cfg.access_key_id, scope),
        ),
        ("X-Amz-Date", amz_date.clone()),
        ("X-Amz-Expires", expires_in_sec.to_string()),
        ("X-Amz-SignedHeaders", "host".to_string()),
    ];
    let query_refs: Vec<(&str, &str)> = query.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let canonical_query = sigv4::encode_query(&query_refs);

    let canonical_request = canonical_request_for_presign(method, &host, key, &canonical_query);
    let string_to_sign = sigv4::string_to_sign(&amz_date, &scope, &canonical_request);
    let signing_key = sigv4::signing_key(&cfg.secret_access_key, &date_stamp);
    let signature = sigv4::sign_string_to_sign(&signing_key, &string_to_sign);

    let expires_at = now + Duration::seconds(expires_in_sec as i64);
    PresignedUrl {
        url: format!("https://{host}{canonical_uri}?{canonical_query}&X-Amz-Signature={signature}"),
        expires_at,
    }
}

pub fn presign_put(cfg: &R2Config, key: &str, now: DateTime<Utc>) -> PresignedUrl {
    presign_url(cfg, PresignMethod::Put, key, PRESIGN_TTL_SEC, now)
}

pub fn presign_get(cfg: &R2Config, key: &str, now: DateTime<Utc>) -> PresignedUrl {
    presign_url(cfg, PresignMethod::Get, key, PRESIGN_TTL_SEC, now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    /// Minimal query parsing for tests (no `url` dependency): returns the
    /// percent-decoded value of `name` in `url`'s query string.
    fn query_param(url: &str, name: &str) -> Option<String> {
        let query = url.split_once('?')?.1;
        for pair in query.split('&') {
            let (k, v) = pair.split_once('=')?;
            if k == name {
                return Some(percent_decode(v));
            }
        }
        None
    }

    fn percent_decode(s: &str) -> String {
        let bytes = s.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len() {
                if let Ok(b) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
            }
            out.push(bytes[i]);
            i += 1;
        }
        String::from_utf8(out).unwrap()
    }

    fn url_parts(url: &str) -> (String, String) {
        let without_scheme = url.strip_prefix("https://").unwrap();
        let (host, rest) = without_scheme.split_once('/').unwrap();
        (
            host.to_string(),
            format!("/{rest}").split('?').next().unwrap().to_string(),
        )
    }

    // Synthetic credentials (never live), same as src/r2/presign.test.ts.
    fn cfg() -> R2Config {
        R2Config::new(
            "123456789012",
            "test-access-key-id",
            "test-secret-access-key",
            "turnip-farm",
        )
    }

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, 14, 8, 0, 0).unwrap()
    }

    #[test]
    fn put_url_carries_sigv4_params_and_15_minute_ttl() {
        let PresignedUrl { url, expires_at } = presign_put(&cfg(), "staging/abcd.tkp1.gz", now());
        assert!(url.starts_with("https://"));
        let (host, path) = url_parts(&url);
        assert_eq!(host, r2_host(&cfg()));
        assert_eq!(path, "/staging/abcd.tkp1.gz");
        assert_eq!(
            query_param(&url, "X-Amz-Algorithm").as_deref(),
            Some("AWS4-HMAC-SHA256")
        );
        assert_eq!(
            query_param(&url, "X-Amz-Credential").as_deref(),
            Some("test-access-key-id/20261014/auto/s3/aws4_request")
        );
        assert_eq!(
            query_param(&url, "X-Amz-Date").as_deref(),
            Some("20261014T080000Z")
        );
        assert_eq!(query_param(&url, "X-Amz-Expires").as_deref(), Some("900"));
        assert_eq!(
            query_param(&url, "X-Amz-SignedHeaders").as_deref(),
            Some("host")
        );
        let sig = query_param(&url, "X-Amz-Signature").unwrap();
        assert_eq!(sig.len(), 64);
        assert!(sig.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(expires_at.to_rfc3339(), "2026-10-14T08:15:00+00:00");
    }

    #[test]
    fn signature_is_stable_for_fixed_inputs_regression_pin() {
        // Golden value from src/r2/presign.test.ts, produced by the Bun
        // implementation; the SigV4 construction itself was verified
        // against AWS's documented query-string example there.
        let PresignedUrl { url, .. } = presign_get(&cfg(), "poses/abcd.tkp1.gz", now());
        assert_eq!(
            query_param(&url, "X-Amz-Signature").as_deref(),
            Some("6315e2bed89e090156ea1d688947d476d8c8d260842fbd538b35fbe2d5f7ad3c")
        );
    }

    #[test]
    fn full_presigned_url_is_byte_exact_for_fixed_inputs() {
        let PresignedUrl { url, .. } = presign_get(&cfg(), "poses/abcd.tkp1.gz", now());
        assert_eq!(
            url,
            "https://turnip-farm.123456789012.r2.cloudflarestorage.com/poses/abcd.tkp1.gz\
             ?X-Amz-Algorithm=AWS4-HMAC-SHA256\
             &X-Amz-Credential=test-access-key-id%2F20261014%2Fauto%2Fs3%2Faws4_request\
             &X-Amz-Date=20261014T080000Z&X-Amz-Expires=900&X-Amz-SignedHeaders=host\
             &X-Amz-Signature=6315e2bed89e090156ea1d688947d476d8c8d260842fbd538b35fbe2d5f7ad3c"
                .replace(['\n', ' '], "")
        );
    }

    #[test]
    fn method_feeds_the_signature_put_and_get_differ() {
        let put = presign_url(&cfg(), PresignMethod::Put, "poses/k.tkp1.gz", 900, now());
        let get = presign_url(&cfg(), PresignMethod::Get, "poses/k.tkp1.gz", 900, now());
        assert_ne!(put.url, get.url);
    }

    #[test]
    fn canonical_request_matches_the_bun_construction() {
        // Rebuilt by hand from presign.ts for the golden vector above:
        // method, uri, canonical query, "host:…", "", "host",
        // "UNSIGNED-PAYLOAD", joined with "\n".
        let host = r2_host(&cfg());
        let query = "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=test-access-key-id%2F20261014%2Fauto%2Fs3%2Faws4_request&X-Amz-Date=20261014T080000Z&X-Amz-Expires=900&X-Amz-SignedHeaders=host";
        let canonical =
            canonical_request_for_presign(PresignMethod::Get, &host, "poses/abcd.tkp1.gz", query);
        assert_eq!(
            canonical,
            "GET\n/poses/abcd.tkp1.gz\n".to_string()
                + query
                + "\nhost:turnip-farm.123456789012.r2.cloudflarestorage.com\n\nhost\nUNSIGNED-PAYLOAD"
        );
    }
}
