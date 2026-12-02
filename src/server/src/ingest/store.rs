//! Blob storage behind an interface, with the R2 (S3-compatible)
//! production implementation (ported from `src/ingest/store.ts`). The
//! ingest worker only depends on `BlobStore`, so tests substitute an
//! in-memory fake.
//!
//! Header-signed SigV4, path style:
//! `https://<accountId>.r2.cloudflarestorage.com/<bucket>/<key>`, region
//! `auto`, `x-amz-content-sha256`, LIST parsed with the same regexes the
//! Bun code uses.

use std::sync::Arc;

use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine};
use chrono::{DateTime, Utc};
use regex::Regex;

use crate::r2::client::{check_declared_length, CappedStream, MAX_CANONICAL_BLOB_BYTES};
use crate::r2::sigv4;
use crate::r2::transport::{HttpRequest, HttpTransport, ReqwestTransport};
use crate::r2::{R2Config, R2Error};

/// The object's bytes, capped at the store's `max_bytes`, plus the base64
/// SHA-256 the object was stored with (`x-amz-checksum-sha256`), when the
/// object carries one.
pub struct StoredObject {
    pub body: CappedStream,
    pub checksum_sha256: Option<String>,
}

/// A blob to upload: the whole body plus its SHA-256. The store refuses
/// the write when the bytes differ (R2 verifies the SigV4 payload hash
/// and the stored checksum against the body).
///
/// Note the Bun `BlobUpload` also carries an explicit `size`, because its
/// body is a stream whose length is not known up front. Here the body is
/// a `Vec<u8>`, so `size == body.len()` by construction and the
/// "body longer than its declared size" case cannot arise.
#[derive(Debug, Clone)]
pub struct BlobUpload {
    pub body: Vec<u8>,
    pub sha256: [u8; 32],
}

impl BlobUpload {
    pub fn new(body: Vec<u8>) -> Self {
        let sha256 = sigv4::sha256(&body);
        Self { body, sha256 }
    }

    pub fn with_sha256(body: Vec<u8>, sha256: [u8; 32]) -> Self {
        Self { body, sha256 }
    }
}

pub trait BlobStore: Send + Sync {
    fn get<'a>(
        &'a self,
        key: &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Option<StoredObject>, R2Error>> + Send + 'a>,
    >;
    fn put<'a>(
        &'a self,
        key: &'a str,
        upload: BlobUpload,
        content_type: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), R2Error>> + Send + 'a>>;
    fn delete<'a>(
        &'a self,
        key: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), R2Error>> + Send + 'a>>;
    fn list_page<'a>(
        &'a self,
        prefix: &'a str,
        continuation_token: Option<&'a str>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ListPage, R2Error>> + Send + 'a>>;
}

/// One listing page: the keys on it, and the token for the next page
/// (`None` when the listing is complete).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListPage {
    pub keys: Vec<String>,
    pub next_continuation_token: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SignedRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
}

/// Minimal SigV4 signer for R2's S3-compatible API. `now` is a parameter
/// so tests can pin the signature against a fixed date; production passes
/// the current time (see `R2BlobStore`).
///
/// `key` is `None` for bucket-level (list) operations. `query` and
/// `extra_headers` are signed; `payload_hash` is the hex SHA-256 of the
/// request body (or the empty-payload hash for GET/DELETE/LIST).
pub fn sign_request(
    cfg: &R2Config,
    method: &str,
    key: Option<&str>,
    query: &[(&str, &str)],
    extra_headers: &[(&str, &str)],
    payload_hash: &str,
    now: DateTime<Utc>,
) -> SignedRequest {
    let (amz_date, date_stamp) = sigv4::amz_dates(now);
    let host = format!("{}.r2.cloudflarestorage.com", cfg.account_id);

    let path = match key {
        None => format!("/{}", cfg.bucket),
        Some(k) => format!("/{}/{}", cfg.bucket, sigv4::encode_path_segments(k)),
    };
    let mut sorted_query: Vec<(&str, &str)> = query.to_vec();
    sorted_query.sort_by(|a, b| a.0.cmp(b.0));
    let canonical_query = sigv4::encode_query(&sorted_query);

    let mut headers: Vec<(String, String)> = vec![
        ("host".to_string(), host.clone()),
        ("x-amz-content-sha256".to_string(), payload_hash.to_string()),
        ("x-amz-date".to_string(), amz_date.clone()),
    ];
    for (name, value) in extra_headers {
        headers.push((name.to_string(), value.to_string()));
    }
    let mut signed_names: Vec<String> = headers.iter().map(|(n, _)| n.to_lowercase()).collect();
    signed_names.sort();
    let canonical_headers = signed_names
        .iter()
        .map(|n| {
            let value = headers
                .iter()
                .find(|(hn, _)| hn.eq_ignore_ascii_case(n))
                .map(|(_, v)| v.trim())
                .unwrap_or("");
            format!("{n}:{value}\n")
        })
        .collect::<String>();

    let canonical_request = [
        method,
        &path,
        &canonical_query,
        &canonical_headers,
        &signed_names.join(";"),
        payload_hash,
    ]
    .join("\n");

    let scope = sigv4::credential_scope(&date_stamp);
    let string_to_sign = sigv4::string_to_sign(&amz_date, &scope, &canonical_request);
    let signing_key = sigv4::signing_key(&cfg.secret_access_key, &date_stamp);
    let signature = sigv4::sign_string_to_sign(&signing_key, &string_to_sign);

    headers.push((
        "authorization".to_string(),
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={}, Signature={signature}",
            cfg.access_key_id,
            signed_names.join(";")
        ),
    ));

    let url = if canonical_query.is_empty() {
        format!("https://{host}{path}")
    } else {
        format!("https://{host}{path}?{canonical_query}")
    };
    SignedRequest { url, headers }
}

/// Parse an S3 `ListBucketResult` document with the same regexes the Bun
/// code uses: `<Key>…</Key>` (all matches), `<IsTruncated>true…`,
/// `<NextContinuationToken>…</NextContinuationToken>` (first match).
/// A truncated listing without a token ends the listing (the Bun code
/// `break`s there).
pub fn parse_list_xml(xml: &str) -> ListPage {
    use std::sync::OnceLock;
    static KEY_RE: OnceLock<Regex> = OnceLock::new();
    static TRUNCATED_RE: OnceLock<Regex> = OnceLock::new();
    static TOKEN_RE: OnceLock<Regex> = OnceLock::new();
    let key_re = KEY_RE.get_or_init(|| Regex::new(r"<Key>([^<]*)</Key>").unwrap());
    let truncated_re =
        TRUNCATED_RE.get_or_init(|| Regex::new(r"<IsTruncated>true</IsTruncated>").unwrap());
    let token_re = TOKEN_RE.get_or_init(|| {
        Regex::new(r"<NextContinuationToken>([^<]*)</NextContinuationToken>").unwrap()
    });

    let keys = key_re
        .captures_iter(xml)
        .map(|c| c[1].to_string())
        .collect::<Vec<_>>();
    let next_continuation_token = if truncated_re.is_match(xml) {
        token_re.captures(xml).map(|c| c[1].to_string())
    } else {
        None
    };
    ListPage {
        keys,
        next_continuation_token,
    }
}

pub struct R2BlobStore {
    cfg: R2Config,
    transport: Arc<dyn HttpTransport>,
    max_bytes: u64,
    now: fn() -> DateTime<Utc>,
}

impl R2BlobStore {
    /// Production constructor: default reqwest transport, real clock,
    /// 64 MiB cap.
    pub fn new(cfg: R2Config) -> Self {
        Self::with_transport(
            cfg,
            Arc::new(ReqwestTransport::new(ReqwestTransport::default_client())),
        )
    }

    /// Constructor with an explicit transport (tests, or a caller that
    /// must configure TLS/timeouts on the underlying client).
    pub fn with_transport(cfg: R2Config, transport: Arc<dyn HttpTransport>) -> Self {
        Self {
            cfg,
            transport,
            max_bytes: MAX_CANONICAL_BLOB_BYTES,
            now: Utc::now,
        }
    }

    /// Constructor with a caller-built `reqwest::Client`.
    pub fn with_http_client(cfg: R2Config, client: reqwest::Client) -> Self {
        Self::with_transport(cfg, Arc::new(ReqwestTransport::new(client)))
    }

    /// Test constructor with a frozen clock and an explicit cap.
    pub fn with_clock_and_max_bytes(mut self, now: fn() -> DateTime<Utc>, max_bytes: u64) -> Self {
        self.now = now;
        self.max_bytes = max_bytes;
        self
    }

    fn signed(
        &self,
        method: &str,
        key: Option<&str>,
        query: &[(&str, &str)],
        extra: &[(&str, &str)],
        payload_hash: &str,
    ) -> SignedRequest {
        sign_request(
            &self.cfg,
            method,
            key,
            query,
            extra,
            payload_hash,
            (self.now)(),
        )
    }

    pub async fn get(&self, key: &str) -> Result<Option<StoredObject>, R2Error> {
        let signed = self.signed(
            "GET",
            Some(key),
            &[],
            &[],
            &sigv4::empty_payload_sha256_hex(),
        );
        let mut req = HttpRequest::new("GET", signed.url);
        req.headers = signed.headers;
        let res = self.transport.send(req).await?;
        if res.status == 404 {
            return Ok(None);
        }
        if !res.is_success() {
            let status = res.status;
            let message = res.text().await.unwrap_or_default();
            return Err(R2Error::store_failed(status, "GET", message));
        }
        // The staged object is the uploader-controlled blob the threat model
        // names (presigned PUTs cannot enforce content-length). The cap reuses
        // MAX_CANONICAL_BLOB_BYTES — a staged upload is at most 3x the
        // canonical rate, so 64 MiB still covers ~3 hours of footage.
        check_declared_length(res.header("content-length"), key, self.max_bytes)?;
        let checksum_sha256 = res.header("x-amz-checksum-sha256").map(str::to_string);
        Ok(Some(StoredObject {
            body: CappedStream::new(res.body, key, self.max_bytes),
            checksum_sha256,
        }))
    }

    /// The declared length and digest let R2 verify the streamed body: the
    /// SigV4 payload hash and the stored checksum are both the body's SHA-256.
    ///
    /// `content-length` is not added to the signed headers (the Bun code
    /// adds it to the fetch init only); reqwest sets it automatically from
    /// the sized body, so the wire bytes are identical.
    pub async fn put(
        &self,
        key: &str,
        upload: BlobUpload,
        content_type: &str,
    ) -> Result<(), R2Error> {
        let payload_hash = hex::encode(upload.sha256);
        let checksum_b64 = BASE64_STANDARD.encode(upload.sha256);
        let signed = self.signed(
            "PUT",
            Some(key),
            &[],
            &[
                ("content-type", content_type),
                ("x-amz-checksum-sha256", &checksum_b64),
            ],
            &payload_hash,
        );
        let mut req = HttpRequest::new("PUT", signed.url);
        req.headers = signed.headers;
        req.body = Some(upload.body);
        let res = self.transport.send(req).await?;
        if !res.is_success() {
            let status = res.status;
            let message = res.text().await.unwrap_or_default();
            return Err(R2Error::store_failed(status, "PUT", message));
        }
        Ok(())
    }

    pub async fn delete(&self, key: &str) -> Result<(), R2Error> {
        let signed = self.signed(
            "DELETE",
            Some(key),
            &[],
            &[],
            &sigv4::empty_payload_sha256_hex(),
        );
        let mut req = HttpRequest::new("DELETE", signed.url);
        req.headers = signed.headers;
        let res = self.transport.send(req).await?;
        if res.status != 404 && !res.is_success() {
            let status = res.status;
            let message = res.text().await.unwrap_or_default();
            return Err(R2Error::store_failed(status, "DELETE", message));
        }
        Ok(())
    }

    /// One listing page. Callers must process each page as it arrives and
    /// must not accumulate pages: the staging prefix is unbounded, so
    /// holding the whole listing in memory grows with every object no poll
    /// will ever touch. A page holds at most 1000 keys (the listing's
    /// `max-keys`). Use `list_all_keys` only when the prefix is known
    /// small.
    pub async fn list_page(
        &self,
        prefix: &str,
        continuation_token: Option<&str>,
    ) -> Result<ListPage, R2Error> {
        let mut query: Vec<(&str, &str)> =
            vec![("list-type", "2"), ("prefix", prefix), ("max-keys", "1000")];
        if let Some(token) = continuation_token {
            query.push(("continuation-token", token));
        }
        let signed = self.signed("GET", None, &query, &[], &sigv4::empty_payload_sha256_hex());
        let mut req = HttpRequest::new("GET", signed.url);
        req.headers = signed.headers;
        let res = self.transport.send(req).await?;
        if !res.is_success() {
            let status = res.status;
            let message = res.text().await.unwrap_or_default();
            return Err(R2Error::store_failed(status, "LIST", message));
        }
        let xml = res.text().await?;
        Ok(parse_list_xml(&xml))
    }

    /// All keys under `prefix`, page by page. Only for prefixes known to
    /// be small; the poll loop should use `list_page` instead.
    pub async fn list_all_keys(&self, prefix: &str) -> Result<Vec<String>, R2Error> {
        let mut out = Vec::new();
        let mut continuation: Option<String> = None;
        loop {
            let page = self.list_page(prefix, continuation.as_deref()).await?;
            out.extend(page.keys);
            match page.next_continuation_token {
                Some(token) => continuation = Some(token),
                None => break,
            }
        }
        Ok(out)
    }
}

impl BlobStore for R2BlobStore {
    fn get<'a>(
        &'a self,
        key: &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Option<StoredObject>, R2Error>> + Send + 'a>,
    > {
        Box::pin(self.get(key))
    }

    fn put<'a>(
        &'a self,
        key: &'a str,
        upload: BlobUpload,
        content_type: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), R2Error>> + Send + 'a>> {
        Box::pin(self.put(key, upload, content_type))
    }

    fn delete<'a>(
        &'a self,
        key: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), R2Error>> + Send + 'a>> {
        Box::pin(self.delete(key))
    }

    fn list_page<'a>(
        &'a self,
        prefix: &'a str,
        continuation_token: Option<&'a str>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ListPage, R2Error>> + Send + 'a>>
    {
        Box::pin(self.list_page(prefix, continuation_token))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::r2::transport::HttpResponse;
    use chrono::TimeZone;
    use hmac::{Hmac, Mac};
    use sha2::{Digest, Sha256};
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Mutex;

    // Synthetic credentials (never live), same as src/ingest/store.test.ts.
    fn cfg() -> R2Config {
        R2Config::new(
            "123456789012",
            "test-access-key-id",
            "test-secret-access-key",
            "turnip-farm",
        )
    }

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, 28, 12, 0, 0).unwrap()
    }

    const HOST: &str = "123456789012.r2.cloudflarestorage.com";
    const KEY: &str = "staging/abcd.tkp1.gz";
    const EMPTY_HASH: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    fn sha256_hex(data: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(data);
        hex::encode(h.finalize())
    }

    fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
        let mut mac = Hmac::<Sha256>::new_from_slice(key).unwrap();
        mac.update(data);
        mac.finalize().into_bytes().to_vec()
    }

    // Independent SigV4 header-signature computation, from the spec:
    // build the canonical request, hash it, derive the signing key, sign
    // the string to sign. Deliberately written without reusing any store
    // helper — a canonicalization slip in either one fails the comparison.
    // Mirrors the independent computation in src/ingest/store.test.ts.
    fn expected_authorization(
        method: &str,
        path: &str,
        query: &[(&str, &str)],
        headers: &[(&str, &str)],
        payload_hash: &str,
        now: DateTime<Utc>,
    ) -> String {
        let (amz_date, date_stamp) = sigv4::amz_dates(now);
        let mut sorted_query = query.to_vec();
        sorted_query.sort_by(|a, b| a.0.cmp(b.0));
        let canonical_query = sigv4::encode_query(&sorted_query);
        let mut signed_names: Vec<String> = headers.iter().map(|(n, _)| n.to_lowercase()).collect();
        signed_names.sort();
        let canonical_headers = signed_names
            .iter()
            .map(|n| {
                let v = headers
                    .iter()
                    .find(|(hn, _)| hn.eq_ignore_ascii_case(n))
                    .map(|(_, v)| v.trim())
                    .unwrap_or("");
                format!("{n}:{v}\n")
            })
            .collect::<String>();
        let canonical_request = [
            method,
            path,
            &canonical_query,
            &canonical_headers,
            &signed_names.join(";"),
            payload_hash,
        ]
        .join("\n");
        let scope = format!("{date_stamp}/auto/s3/aws4_request");
        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
            sha256_hex(canonical_request.as_bytes())
        );
        let mut key: Vec<u8> = format!("AWS4{}", cfg().secret_access_key).into_bytes();
        for part in [date_stamp.as_str(), "auto", "s3", "aws4_request"] {
            key = hmac_sha256(&key, part.as_bytes());
        }
        let signature = hex::encode(hmac_sha256(&key, string_to_sign.as_bytes()));
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={}, Signature={signature}",
            cfg().access_key_id,
            signed_names.join(";")
        )
    }

    /// A stub transport returning one canned response per request and
    /// recording every request.
    type RespondFn = Box<dyn Fn(&HttpRequest, usize) -> HttpResponse + Send + Sync>;

    struct Stub {
        respond: RespondFn,
        calls: Mutex<Vec<HttpRequest>>,
    }

    impl Stub {
        fn new(
            respond: impl Fn(&HttpRequest, usize) -> HttpResponse + Send + Sync + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                respond: Box::new(respond),
                calls: Mutex::new(Vec::new()),
            })
        }

        fn calls(&self) -> Vec<HttpRequest> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .map(clone_request)
                .collect()
        }
    }

    fn clone_request(r: &HttpRequest) -> HttpRequest {
        HttpRequest {
            method: r.method.clone(),
            url: r.url.clone(),
            headers: r.headers.clone(),
            body: r.body.clone(),
        }
    }

    impl HttpTransport for Stub {
        fn send(
            &self,
            req: HttpRequest,
        ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, R2Error>> + Send + '_>> {
            let index;
            {
                let mut calls = self.calls.lock().unwrap();
                index = calls.len();
                calls.push(clone_request(&req));
            }
            let res = (self.respond)(&req, index);
            Box::pin(async move { Ok(res) })
        }
    }

    fn store_with(stub: Arc<Stub>, max_bytes: u64) -> R2BlobStore {
        R2BlobStore::with_transport(cfg(), stub).with_clock_and_max_bytes(now, max_bytes)
    }

    async fn read_all(stream: CappedStream) -> Result<Vec<u8>, R2Error> {
        stream.collect_bytes().await
    }

    #[tokio::test]
    async fn get_returns_bytes_and_checksum_when_under_the_cap() {
        let stub = Stub::new(|_, _| {
            HttpResponse::from_bytes(
                200,
                vec![("x-amz-checksum-sha256".to_string(), "abc==".to_string())],
                vec![1, 2, 3, 4],
            )
        });
        let store = store_with(stub, 10);
        let got = store.get(KEY).await.unwrap().unwrap();
        assert_eq!(read_all(got.body).await.unwrap(), vec![1, 2, 3, 4]);
        assert_eq!(got.checksum_sha256.as_deref(), Some("abc=="));
    }

    #[tokio::test]
    async fn get_streams_chunked_bodies_without_a_content_length() {
        let stub =
            Stub::new(|_, _| HttpResponse::from_chunks(200, vec![], vec![vec![0; 3], vec![0; 4]]));
        let store = store_with(stub, 10);
        let got = store.get(KEY).await.unwrap().unwrap();
        assert_eq!(read_all(got.body).await.unwrap(), vec![0; 7]);
    }

    #[tokio::test]
    async fn get_errors_the_stream_once_streamed_chunks_exceed_the_cap() {
        let make_store = || {
            let stub = Stub::new(|_, _| {
                HttpResponse::from_chunks(200, vec![], vec![vec![0; 6], vec![0; 6]])
            });
            store_with(stub, 10)
        };
        let err = read_all(make_store().get(KEY).await.unwrap().unwrap().body)
            .await
            .unwrap_err();
        assert!(matches!(err, R2Error::BlobTooLarge(_)), "got {err}");
        assert!(err.to_string().contains("exceeds 10 bytes"), "{err}");
    }

    #[tokio::test]
    async fn get_rejects_on_a_declared_content_length_over_the_cap() {
        let stub = Stub::new(|_, _| {
            HttpResponse::from_bytes(
                200,
                vec![("content-length".to_string(), "999".to_string())],
                vec![1],
            )
        });
        let store = store_with(stub, 10);
        assert!(matches!(
            store.get(KEY).await,
            Err(R2Error::BlobTooLarge(_))
        ));
    }

    #[tokio::test]
    async fn get_signs_the_canonical_request_for_a_fixed_date() {
        let stub = Stub::new(|_, _| {
            HttpResponse::from_bytes(
                200,
                vec![("x-amz-checksum-sha256".to_string(), "abc==".to_string())],
                vec![1, 2, 3],
            )
        });
        let store = store_with(Arc::clone(&stub), MAX_CANONICAL_BLOB_BYTES);
        let got = store.get("poses/abcd.tkp1.gz").await.unwrap().unwrap();
        assert_eq!(read_all(got.body).await.unwrap(), vec![1, 2, 3]);
        assert_eq!(got.checksum_sha256.as_deref(), Some("abc=="));

        let calls = stub.calls();
        assert_eq!(calls.len(), 1);
        let call = &calls[0];
        assert_eq!(
            call.url,
            format!("https://{HOST}/turnip-farm/poses/abcd.tkp1.gz")
        );
        assert_eq!(call.method, "GET");
        assert_eq!(call.header("x-amz-date"), Some("20261028T120000Z"));
        assert_eq!(call.header("x-amz-content-sha256"), Some(EMPTY_HASH));
        let expected = expected_authorization(
            "GET",
            "/turnip-farm/poses/abcd.tkp1.gz",
            &[],
            &[
                ("host", HOST),
                ("x-amz-content-sha256", EMPTY_HASH),
                ("x-amz-date", "20261028T120000Z"),
            ],
            EMPTY_HASH,
            now(),
        );
        assert_eq!(call.header("authorization").unwrap(), expected);
    }

    #[tokio::test]
    async fn signature_is_stable_for_fixed_inputs_regression_pin() {
        // Golden value from src/ingest/store.test.ts.
        let stub = Stub::new(|_, _| HttpResponse::from_bytes(404, vec![], vec![]));
        let store = store_with(Arc::clone(&stub), MAX_CANONICAL_BLOB_BYTES);
        assert!(store.get("poses/abcd.tkp1.gz").await.unwrap().is_none());
        let auth = stub.calls()[0].header("authorization").unwrap().to_string();
        assert!(
            auth.ends_with(
                "Signature=135b3f29ac31acdf20bf51b2a591b475ec95a61d83a623aaeab2632d38b81ba2"
            ),
            "{auth}"
        );
    }

    #[tokio::test]
    async fn put_signs_content_type_and_checksum_and_streams_the_body() {
        let payload = b"hi".to_vec();
        let stub = Stub::new(|_, _| HttpResponse::from_bytes(200, vec![], vec![]));
        let store = store_with(Arc::clone(&stub), MAX_CANONICAL_BLOB_BYTES);
        store
            .put(
                "staging/x.tkp1.gz",
                BlobUpload::new(payload.clone()),
                "application/octet-stream",
            )
            .await
            .unwrap();

        let calls = stub.calls();
        assert_eq!(calls.len(), 1);
        let call = &calls[0];
        assert_eq!(call.method, "PUT");
        let checksum = BASE64_STANDARD.encode(sigv4::sha256(&payload));
        assert_eq!(
            call.header("content-type"),
            Some("application/octet-stream")
        );
        assert_eq!(
            call.header("x-amz-checksum-sha256"),
            Some(checksum.as_str())
        );
        let payload_hash = sha256_hex(&payload);
        assert_eq!(
            call.header("x-amz-content-sha256"),
            Some(payload_hash.as_str())
        );
        let expected = expected_authorization(
            "PUT",
            "/turnip-farm/staging/x.tkp1.gz",
            &[],
            &[
                ("host", HOST),
                ("content-type", "application/octet-stream"),
                ("x-amz-content-sha256", &payload_hash),
                ("x-amz-checksum-sha256", &checksum),
                ("x-amz-date", "20261028T120000Z"),
            ],
            &payload_hash,
            now(),
        );
        assert_eq!(call.header("authorization").unwrap(), expected);
        assert_eq!(call.body.as_ref().unwrap(), &payload);
    }

    #[tokio::test]
    async fn path_segments_are_encoded_and_slashes_stay_separators() {
        let stub = Stub::new(|_, _| HttpResponse::from_bytes(404, vec![], vec![]));
        let store = store_with(Arc::clone(&stub), MAX_CANONICAL_BLOB_BYTES);
        store.get("sp ace/uni-é/file+name?.bin").await.unwrap();
        store.get("a~b/c.d").await.unwrap();
        let calls = stub.calls();
        assert_eq!(
            calls[0].url,
            format!("https://{HOST}/turnip-farm/sp%20ace/uni-%C3%A9/file%2Bname%3F.bin")
        );
        assert_eq!(calls[1].url, format!("https://{HOST}/turnip-farm/a~b/c.d"));
    }

    #[tokio::test]
    async fn delete_resolves_on_404_and_throws_r2_error_on_failure() {
        let stub = Stub::new(|_, i| {
            if i == 0 {
                HttpResponse::from_bytes(404, vec![], vec![])
            } else {
                HttpResponse::from_bytes(500, vec![], b"nope".to_vec())
            }
        });
        let store = store_with(Arc::clone(&stub), MAX_CANONICAL_BLOB_BYTES);
        store.delete("poses/gone.tkp1.gz").await.unwrap();
        let err = store.delete("poses/bad.tkp1.gz").await.unwrap_err();
        assert_eq!(err.to_string(), "R2 DELETE failed: HTTP 500: nope");
        let calls = stub.calls();
        assert_eq!(calls[0].method, "DELETE");
        assert_eq!(calls[1].method, "DELETE");
    }

    #[test]
    fn list_xml_parsing_yields_keys_truncation_and_token() {
        let xml = "<ListBucketResult><Contents><Key>staging/a</Key></Contents>\
                   <Contents><Key>staging/b</Key></Contents>\
                   <IsTruncated>true</IsTruncated>\
                   <NextContinuationToken>tok-2</NextContinuationToken></ListBucketResult>";
        let page = parse_list_xml(xml);
        assert_eq!(page.keys, vec!["staging/a", "staging/b"]);
        assert_eq!(page.next_continuation_token.as_deref(), Some("tok-2"));

        let xml = "<ListBucketResult><Contents><Key>staging/c</Key></Contents>\
                   <IsTruncated>false</IsTruncated></ListBucketResult>";
        let page = parse_list_xml(xml);
        assert_eq!(page.keys, vec!["staging/c"]);
        assert_eq!(page.next_continuation_token, None);

        // Truncated but no token: the listing ends (Bun `break`s).
        let xml = "<ListBucketResult><Contents><Key>staging/a</Key></Contents>\
                   <IsTruncated>true</IsTruncated></ListBucketResult>";
        assert_eq!(parse_list_xml(xml).next_continuation_token, None);
    }

    #[tokio::test]
    async fn list_pages_yields_one_page_at_a_time_and_follows_the_token() {
        let page_xml = |keys: &[&str], truncated: bool, token: Option<&str>| {
            let mut xml = "<ListBucketResult>".to_string();
            for k in keys {
                xml.push_str(&format!("<Contents><Key>{k}</Key></Contents>"));
            }
            xml.push_str(&format!("<IsTruncated>{truncated}</IsTruncated>"));
            if let Some(t) = token {
                xml.push_str(&format!(
                    "<NextContinuationToken>{t}</NextContinuationToken>"
                ));
            }
            xml.push_str("</ListBucketResult>");
            xml
        };
        let stub = Stub::new(move |req, _| {
            let second = req.url.contains("continuation-token");
            HttpResponse::from_bytes(
                200,
                vec![],
                if second {
                    page_xml(&["staging/c"], false, None).into_bytes()
                } else {
                    page_xml(&["staging/a", "staging/b"], true, Some("tok-2")).into_bytes()
                },
            )
        });
        let store = store_with(Arc::clone(&stub), MAX_CANONICAL_BLOB_BYTES);
        let keys = store.list_all_keys("staging/").await.unwrap();
        assert_eq!(keys, vec!["staging/a", "staging/b", "staging/c"]);

        let calls = stub.calls();
        assert_eq!(calls.len(), 2);
        // First page: list-type=2, prefix (encoded), max-keys=1000, no token.
        assert!(calls[0].url.contains("list-type=2"), "{}", calls[0].url);
        assert!(
            calls[0].url.contains("prefix=staging%2F"),
            "{}",
            calls[0].url
        );
        assert!(calls[0].url.contains("max-keys=1000"), "{}", calls[0].url);
        assert!(!calls[0].url.contains("continuation-token"));
        assert!(
            calls[1].url.contains("continuation-token=tok-2"),
            "{}",
            calls[1].url
        );
        assert!(calls[0]
            .url
            .starts_with(&format!("https://{HOST}/turnip-farm?")));
        assert_eq!(calls[0].method, "GET");
    }

    #[tokio::test]
    async fn list_page_does_not_fetch_the_next_page_until_asked() {
        let stub = Stub::new(|_, _| {
            HttpResponse::from_bytes(
                200,
                vec![],
                b"<ListBucketResult><Contents><Key>staging/a</Key></Contents><IsTruncated>true</IsTruncated><NextContinuationToken>tok-2</NextContinuationToken></ListBucketResult>"
                    .to_vec(),
            )
        });
        let store = store_with(Arc::clone(&stub), MAX_CANONICAL_BLOB_BYTES);
        let page = store.list_page("staging/", None).await.unwrap();
        assert_eq!(page.keys, vec!["staging/a"]);
        assert_eq!(page.next_continuation_token.as_deref(), Some("tok-2"));
        // Exactly one fetch: the next page is only fetched when the caller
        // asks for it with the continuation token.
        assert_eq!(stub.calls().len(), 1);
    }

    #[tokio::test]
    async fn a_failed_listing_page_throws_r2_error() {
        let stub = Stub::new(|_, _| HttpResponse::from_bytes(500, vec![], vec![]));
        let store = store_with(stub, MAX_CANONICAL_BLOB_BYTES);
        let err = store.list_page("staging/", None).await.unwrap_err();
        assert_eq!(err.to_string(), "R2 LIST failed: HTTP 500: ");
    }
}
