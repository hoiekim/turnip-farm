//! Minimal R2 client for the contribution endpoints (ported from
//! `src/r2/client.ts`, BACKEND_DESIGN.md §7.3): presigned upload/download
//! URLs plus the two farm-side object operations the endpoints need — blob
//! fetch for the §1.2.10 digest re-verification on clip submission, and
//! blob delete on source delete.
//!
//! Reads/writes on the contribution endpoints go through presigned URLs
//! (`presign.rs`). The ingest worker signs header-authenticated requests
//! separately, in `ingest/store.rs` — that is the second SigV4 path.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures::Stream;

use crate::r2::error::BlobTooLargeError;
use crate::r2::presign::{self, PresignMethod, PresignedUrl};
use crate::r2::transport::{HttpRequest, HttpTransport, ReqwestTransport};
use crate::r2::{R2Config, R2Error};

/// Largest canonical blob the farm reads or stores. Judgment call,
/// grounded in POSE_FORMAT.md §8: a canonical blob is ~2,040 bytes/s at
/// 10 Hz (≈122 KB for a 60-second session, gzip shrinking a further
/// 5–25%), so 64 MiB is roughly ten hours of tricking footage — two
/// orders of magnitude above any legit session. Anything larger is never
/// legit. Blobs are streamed, never held whole, so the cap bounds bytes
/// moved, not memory.
pub const MAX_CANONICAL_BLOB_BYTES: u64 = 64 * 1024 * 1024;

/// A response body capped at `max_bytes` without buffering it: the stream
/// errors with `BlobTooLargeError` once more than `max_bytes` pass
/// through, and then ends (the underlying body is dropped, which cancels
/// the fetch — the Rust analogue of `capStream` cancelling `body`).
pub struct CappedStream {
    inner: crate::r2::transport::BodyStream,
    total: u64,
    max_bytes: u64,
    key: String,
    done: bool,
}

impl std::fmt::Debug for CappedStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CappedStream")
            .field("total", &self.total)
            .field("max_bytes", &self.max_bytes)
            .field("key", &self.key)
            .field("done", &self.done)
            .finish()
    }
}

impl CappedStream {
    pub fn new(
        body: crate::r2::transport::BodyStream,
        key: impl Into<String>,
        max_bytes: u64,
    ) -> Self {
        Self {
            inner: body,
            total: 0,
            max_bytes,
            key: key.into(),
            done: false,
        }
    }

    /// Collect the whole capped body (convenience for callers that need
    /// bytes, e.g. the digest re-verification).
    pub async fn collect_bytes(self) -> Result<Vec<u8>, R2Error> {
        use futures::StreamExt;
        let mut out = Vec::new();
        let mut stream = self;
        while let Some(chunk) = stream.next().await {
            out.extend_from_slice(&chunk?);
        }
        Ok(out)
    }
}

impl Stream for CappedStream {
    type Item = Result<Bytes, R2Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.done {
            return Poll::Ready(None);
        }
        match self.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                self.total += chunk.len() as u64;
                if self.total > self.max_bytes {
                    self.done = true;
                    Poll::Ready(Some(Err(R2Error::BlobTooLarge(BlobTooLargeError::new(
                        self.key.clone(),
                        self.max_bytes,
                    )))))
                } else {
                    Poll::Ready(Some(Ok(chunk)))
                }
            }
            Poll::Ready(Some(Err(e))) => {
                self.done = true;
                Poll::Ready(Some(Err(e)))
            }
            Poll::Ready(None) => {
                self.done = true;
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Reject before reading when the declared `content-length` is already
/// over the cap. Headers can lie, so the bytes are still counted as they
/// pass (`CappedStream`); this is only the fast path. An unparseable
/// declared length is ignored, matching `Number(declared) > maxBytes`
/// (NaN compares false) in `cappedBody`.
pub fn check_declared_length(
    content_length: Option<&str>,
    key: &str,
    max_bytes: u64,
) -> Result<(), R2Error> {
    if let Some(declared) = content_length {
        // `Number(declared)` semantics: non-numeric is NaN and compares
        // false; fractional values compare as reals.
        if let Ok(n) = declared.trim().parse::<f64>() {
            if n > max_bytes as f64 {
                return Err(R2Error::blob_too_large(key, max_bytes));
            }
        }
    }
    Ok(())
}

pub struct R2Client {
    cfg: R2Config,
    transport: Arc<dyn HttpTransport>,
    now: fn() -> DateTime<Utc>,
}

impl R2Client {
    /// Production constructor: default reqwest transport, real clock.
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
            now: Utc::now,
        }
    }

    /// Constructor with a caller-built `reqwest::Client` (e.g. one trusting
    /// an extra CA, as the conformance harness requires).
    pub fn with_http_client(cfg: R2Config, client: reqwest::Client) -> Self {
        Self::with_transport(cfg, Arc::new(ReqwestTransport::new(client)))
    }

    /// Test constructor with a frozen clock.
    pub fn with_clock(mut self, now: fn() -> DateTime<Utc>) -> Self {
        self.now = now;
        self
    }

    /// Presigned upload URL (15-minute TTL, `presign.ts`).
    pub fn presign_put(&self, key: &str) -> PresignedUrl {
        presign::presign_put(&self.cfg, key, (self.now)())
    }

    /// Presigned download URL (15-minute TTL, `presign.ts`).
    pub fn presign_get(&self, key: &str) -> PresignedUrl {
        presign::presign_get(&self.cfg, key, (self.now)())
    }

    /// The object's bytes as a capped stream, or `None` when the key does
    /// not exist. Hard-capped at `max_bytes` (default
    /// `MAX_CANONICAL_BLOB_BYTES`): a key-holding contributor can PUT an
    /// arbitrarily large blob to their presigned staging URL (presigned
    /// PUTs cannot enforce content-length). Rejects with
    /// `BlobTooLargeError` when the declared length is over the cap, and
    /// errors the stream with it once the bytes read pass the cap.
    ///
    /// PINNED QUIRK (conformance/README.md): `Bun.serve` rewrites a
    /// stream Response's Content-Length to the actual body length, so a
    /// fake cannot lie about a blob's length through a header —
    /// `FakeR2.lieAboutLength` streams the declared number of zero bytes
    /// with NO Content-Length, and the counted-bytes cap rejects past
    /// 64 MiB. This method counts streamed bytes against the cap and
    /// never trusts a header alone.
    pub async fn get_stream(
        &self,
        key: &str,
        max_bytes: Option<u64>,
    ) -> Result<Option<CappedStream>, R2Error> {
        let max_bytes = max_bytes.unwrap_or(MAX_CANONICAL_BLOB_BYTES);
        let PresignedUrl { url, .. } =
            presign::presign_url(&self.cfg, PresignMethod::Get, key, 60, (self.now)());
        let res = self.transport.send(HttpRequest::new("GET", url)).await?;
        if res.status == 404 {
            return Ok(None);
        }
        if !res.is_success() {
            return Err(R2Error::GetFailed {
                key: key.to_string(),
                status: res.status,
            });
        }
        check_declared_length(res.header("content-length"), key, max_bytes)?;
        Ok(Some(CappedStream::new(res.body, key, max_bytes)))
    }

    /// Deleting a missing key is a no-op.
    pub async fn delete_object(&self, key: &str) -> Result<(), R2Error> {
        let PresignedUrl { url, .. } =
            presign::presign_url(&self.cfg, PresignMethod::Delete, key, 60, (self.now)());
        let res = self.transport.send(HttpRequest::new("DELETE", url)).await?;
        if res.is_success() || res.status == 404 {
            Ok(())
        } else {
            Err(R2Error::DeleteFailed {
                key: key.to_string(),
                status: res.status,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::r2::transport::HttpResponse;
    use chrono::TimeZone;
    use std::future::Future;
    use std::sync::Mutex;

    // Synthetic credentials (never live), same as src/r2/client.test.ts.
    fn cfg() -> R2Config {
        R2Config::new(
            "123456789012",
            "test-access-key-id",
            "test-secret-access-key",
            "turnip-farm",
        )
    }

    fn frozen_now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, 14, 8, 0, 0).unwrap()
    }

    /// A stub transport returning one canned response per request and
    /// recording every request (the `capturingFetch` analogue).
    type RespondFn = Box<dyn Fn(&HttpRequest) -> HttpResponse + Send + Sync>;

    struct Stub {
        respond: RespondFn,
        calls: Mutex<Vec<HttpRequest>>,
    }

    impl Stub {
        fn new(
            respond: impl Fn(&HttpRequest) -> HttpResponse + Send + Sync + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                respond: Box::new(respond),
                calls: Mutex::new(Vec::new()),
            })
        }

        fn calls(&self) -> Vec<(String, String)> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .map(|r| (r.method.clone(), r.url.clone()))
                .collect()
        }
    }

    impl HttpTransport for Stub {
        fn send(
            &self,
            req: HttpRequest,
        ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, R2Error>> + Send + '_>> {
            self.calls.lock().unwrap().push(HttpRequest {
                method: req.method.clone(),
                url: req.url.clone(),
                headers: req.headers.clone(),
                body: req.body.clone(),
            });
            let res = (self.respond)(&req);
            Box::pin(async move { Ok(res) })
        }
    }

    fn client_with(stub: Arc<Stub>) -> R2Client {
        R2Client::with_transport(cfg(), stub).with_clock(frozen_now)
    }

    const KEY: &str = "poses/abcd.tkp1.gz";

    #[tokio::test]
    async fn streams_the_bytes_when_under_the_cap() {
        let stub = Stub::new(|_| HttpResponse::from_bytes(200, vec![], vec![1, 2, 3, 4]));
        let r2 = client_with(stub);
        let got = r2.get_stream(KEY, Some(10)).await.unwrap().unwrap();
        assert_eq!(got.collect_bytes().await.unwrap(), vec![1, 2, 3, 4]);
    }

    #[tokio::test]
    async fn streams_chunked_bodies_without_a_content_length() {
        let stub =
            Stub::new(|_| HttpResponse::from_chunks(200, vec![], vec![vec![0; 3], vec![0; 4]]));
        let r2 = client_with(stub);
        let got = r2.get_stream(KEY, Some(10)).await.unwrap().unwrap();
        assert_eq!(got.collect_bytes().await.unwrap(), vec![0; 7]);
    }

    #[tokio::test]
    async fn fast_rejects_when_content_length_already_exceeds_the_cap() {
        let stub = Stub::new(|_| {
            HttpResponse::from_bytes(
                200,
                vec![("content-length".to_string(), "100".to_string())],
                vec![],
            )
        });
        let r2 = client_with(stub);
        let err = r2.get_stream(KEY, Some(10)).await.unwrap_err();
        match err {
            R2Error::BlobTooLarge(e) => {
                assert_eq!(e.key, KEY);
                assert_eq!(e.max_bytes, 10);
            }
            other => panic!("expected BlobTooLarge, got {other}"),
        }
    }

    #[tokio::test]
    async fn errors_the_stream_when_the_declared_length_lies() {
        // Declared 4, actually streams 16: the counted-bytes cap must fire.
        let stub = Stub::new(|_| {
            HttpResponse::from_chunks(
                200,
                vec![("content-length".to_string(), "4".to_string())],
                vec![vec![0; 8], vec![0; 8]],
            )
        });
        let r2 = client_with(stub);
        let got = r2.get_stream(KEY, Some(10)).await.unwrap().unwrap();
        let err = got.collect_bytes().await.unwrap_err();
        assert!(matches!(err, R2Error::BlobTooLarge(_)), "got {err}");
    }

    #[tokio::test]
    async fn accepts_a_blob_exactly_at_the_cap() {
        let stub = Stub::new(|_| HttpResponse::from_bytes(200, vec![], vec![0; 10]));
        let r2 = client_with(stub);
        let got = r2.get_stream(KEY, Some(10)).await.unwrap().unwrap();
        assert_eq!(got.collect_bytes().await.unwrap(), vec![0; 10]);
    }

    #[tokio::test]
    async fn defaults_to_max_canonical_blob_bytes() {
        assert_eq!(MAX_CANONICAL_BLOB_BYTES, 64 * 1024 * 1024);
        let stub = Stub::new(|_| {
            HttpResponse::from_bytes(
                200,
                vec![(
                    "content-length".to_string(),
                    (MAX_CANONICAL_BLOB_BYTES + 1).to_string(),
                )],
                vec![],
            )
        });
        let r2 = client_with(stub);
        assert!(matches!(
            r2.get_stream(KEY, None).await,
            Err(R2Error::BlobTooLarge(_))
        ));
    }

    #[tokio::test]
    async fn returns_none_on_404() {
        let stub = Stub::new(|_| HttpResponse::from_bytes(404, vec![], vec![]));
        let r2 = client_with(stub);
        assert!(r2.get_stream(KEY, None).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn throws_on_non_404_error_statuses() {
        let stub = Stub::new(|_| HttpResponse::from_bytes(500, vec![], vec![]));
        let r2 = client_with(stub);
        let err = r2.get_stream(KEY, None).await.unwrap_err();
        assert_eq!(err.to_string(), format!("R2 GET {KEY} failed: 500"));
    }

    #[tokio::test]
    async fn get_uses_a_60s_presigned_get_url() {
        let stub = Stub::new(|_| HttpResponse::from_bytes(404, vec![], vec![]));
        let r2 = client_with(Arc::clone(&stub));
        let _ = r2.get_stream(KEY, None).await.unwrap();
        let calls = stub.calls();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].0 == "GET");
        assert!(calls[0].1.contains("X-Amz-Expires=60"), "{}", calls[0].1);
        assert!(calls[0].1.starts_with(
            "https://turnip-farm.123456789012.r2.cloudflarestorage.com/poses/abcd.tkp1.gz?"
        ));
    }

    #[tokio::test]
    async fn delete_is_a_noop_on_404_and_throws_otherwise() {
        let stub = Stub::new(|req| {
            if req.url.contains("gone") {
                HttpResponse::from_bytes(404, vec![], vec![])
            } else {
                HttpResponse::from_bytes(500, vec![], vec![])
            }
        });
        let r2 = client_with(Arc::clone(&stub));
        r2.delete_object("poses/gone.tkp1.gz").await.unwrap();
        let err = r2.delete_object("poses/bad.tkp1.gz").await.unwrap_err();
        assert_eq!(err.to_string(), "R2 DELETE poses/bad.tkp1.gz failed: 500");
        let calls = stub.calls();
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|(m, _)| m == "DELETE"));
        assert!(calls[0].1.contains("X-Amz-Expires=60"));
    }

    #[tokio::test]
    async fn presign_put_and_get_use_the_15_minute_ttl() {
        let stub = Stub::new(|_| HttpResponse::from_bytes(404, vec![], vec![]));
        let r2 = client_with(stub);
        assert!(
            r2.presign_put("staging/x.tkp1.gz")
                .url
                .contains("X-Amz-Expires=900"),
            "{}",
            r2.presign_put("staging/x.tkp1.gz").url
        );
        assert!(r2.presign_get(KEY).url.contains("X-Amz-Expires=900"));
    }
}
