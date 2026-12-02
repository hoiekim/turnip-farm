//! The HTTP transport behind the R2 modules.
//!
//! `R2Client` / `R2BlobStore` never touch `reqwest` directly: they send
//! `HttpRequest`s through an `HttpTransport`. Production uses
//! `ReqwestTransport` (a `reqwest::Client`, rustls + system proxy);
//! unit tests substitute a stub transport
//! that records requests and returns canned responses — the Rust analogue
//! of the Bun tests' injected `fetch`.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use bytes::Bytes;
use futures::Stream;

use crate::r2::R2Error;
use crate::server::{HTTP_CONNECT_TIMEOUT, HTTP_READ_TIMEOUT};

/// Base allowance in the total timeout for an R2 PUT: the connect +
/// response time a small upload needs. The per-byte allowance below is
/// added on top, so a PUT with an empty body gets the 30 s base.
pub const PUT_TIMEOUT_BASE: Duration = Duration::from_secs(30);

/// Slowest sustained uplink an R2 PUT is budgeted for: 256 KiB/s. A
/// 64 MiB canonical blob at that rate takes 256 s to upload, so its
/// total timeout is 30 s + 256 s = 286 s. A real uplink is far faster
/// (2.2 MB/s uploads 64 MiB in ~30 s), so the bound has wide margin
/// while still capping a hung upload at under five minutes.
pub const PUT_MIN_UPLOAD_BYTES_PER_SEC: u64 = 256 * 1024;

/// The total timeout for an R2 PUT of `content_len` bytes: a 30 s base
/// plus one second per 256 KiB of body (rounded up, so any non-empty
/// body gets at least one extra second). `reqwest`'s per-request
/// `timeout` is a total deadline from connecting until the response
/// headers arrive, which is exactly the window an upload occupies —
/// R2 answers a PUT only after the whole body arrives.
pub fn put_timeout_for(content_len: u64) -> Duration {
    PUT_TIMEOUT_BASE + Duration::from_secs(content_len.div_ceil(PUT_MIN_UPLOAD_BYTES_PER_SEC))
}

/// A chunked response body: each item is one chunk, or a transport error.
pub type BodyStream = Pin<Box<dyn Stream<Item = Result<Bytes, R2Error>> + Send>>;

#[derive(Debug)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
}

impl HttpRequest {
    pub fn new(method: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            method: method.into(),
            url: url.into(),
            headers: Vec::new(),
            body: None,
        }
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: BodyStream,
}

// The body stream has no `Debug`; report the head only, like
// `CappedStream` does.
impl std::fmt::Debug for HttpResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpResponse")
            .field("status", &self.status)
            .field("headers", &self.headers)
            .finish_non_exhaustive()
    }
}

impl HttpResponse {
    /// Build a response from whole bytes (test helper / small bodies).
    pub fn from_bytes(status: u16, headers: Vec<(String, String)>, bytes: Vec<u8>) -> Self {
        Self::from_chunks(status, headers, vec![bytes])
    }

    /// Build a response from chunks (test helper for chunked bodies).
    pub fn from_chunks(status: u16, headers: Vec<(String, String)>, chunks: Vec<Vec<u8>>) -> Self {
        use futures::stream;
        let body: BodyStream =
            Box::pin(stream::iter(chunks.into_iter().map(|c| Ok(Bytes::from(c)))));
        Self {
            status,
            headers,
            body,
        }
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// Collect the whole body (used for error bodies, which are small).
    pub async fn bytes(self) -> Result<Vec<u8>, R2Error> {
        use futures::StreamExt;
        let mut out = Vec::new();
        let mut body = self.body;
        while let Some(chunk) = body.next().await {
            out.extend_from_slice(&chunk?);
        }
        Ok(out)
    }

    /// Collect the whole body as UTF-8, lossily.
    pub async fn text(self) -> Result<String, R2Error> {
        Ok(String::from_utf8_lossy(&self.bytes().await?).into_owned())
    }
}

/// One HTTP round-trip. Object-safe so clients can hold
/// `Arc<dyn HttpTransport>`.
pub trait HttpTransport: Send + Sync {
    fn send(
        &self,
        req: HttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, R2Error>> + Send + '_>>;
}

/// `HttpTransport` over a `reqwest::Client`.
///
/// The client is built with reqwest defaults (rustls + system proxy, so
/// `HTTPS_PROXY` — which the conformance harness uses to route R2 hosts
/// to the fakes — is honoured), plus the connect/read timeouts in
/// `server.rs`. Pass a custom client via `ReqwestTransport::new` when the
/// caller must configure TLS (e.g. the harness's throwaway CA).
///
/// Two clients, split by direction. `client` carries `read_timeout`
/// and serves GETs/DELETEs/LISTs: the timeout resets after each
/// successful read, so a stalled download times out without cutting off
/// a slow-but-moving download. `put_client` has no `read_timeout` and
/// serves PUTs only: reqwest's read-timeout timer is created once per
/// request and never resets while the body is uploading, so it would
/// cap every upload at 30 s no matter how fast the bytes move — R2
/// answers a PUT only after the whole body arrives. Each PUT instead
/// gets a per-request total timeout scaled to its content-length
/// (`put_timeout_for`).
pub struct ReqwestTransport {
    client: reqwest::Client,
    put_client: reqwest::Client,
}

impl ReqwestTransport {
    /// A transport whose PUTs use the default PUT client (connect
    /// timeout only, no `read_timeout`).
    pub fn new(client: reqwest::Client) -> Self {
        Self {
            client,
            put_client: Self::default_put_client(),
        }
    }

    /// A transport with an explicit PUT client, for callers whose
    /// download client carries custom TLS (e.g. a throwaway CA): the
    /// PUT client must trust the same roots, so it cannot be the
    /// default one.
    pub fn with_put_client(client: reqwest::Client, put_client: reqwest::Client) -> Self {
        Self { client, put_client }
    }

    /// A default client for R2 downloads: the server's connect timeout
    /// plus a 30 s idle-per-read bound (`HTTP_READ_TIMEOUT` in
    /// `server.rs`), so a stalled R2 read times out without cutting off
    /// a slow-but-moving 64 MiB download.
    pub fn default_client() -> reqwest::Client {
        reqwest::Client::builder()
            .connect_timeout(HTTP_CONNECT_TIMEOUT)
            .read_timeout(HTTP_READ_TIMEOUT)
            .build()
            .expect("reqwest default client builds")
    }

    /// A default client for R2 PUTs (uploads) only: the server's
    /// connect timeout, but NO `read_timeout` and no total timeout of
    /// its own. Uploads are bounded per request instead, by
    /// `put_timeout_for` applied in `send`, because a `read_timeout`
    /// would impose a fixed 30 s cap on the whole upload (it never
    /// resets while the body is uploading) while a per-request total
    /// scaled to the content-length lets a slow-but-moving 64 MiB
    /// upload finish.
    pub fn default_put_client() -> reqwest::Client {
        reqwest::Client::builder()
            .connect_timeout(HTTP_CONNECT_TIMEOUT)
            .build()
            .expect("reqwest PUT client builds")
    }
}

impl HttpTransport for ReqwestTransport {
    fn send(
        &self,
        req: HttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, R2Error>> + Send + '_>> {
        let client = self.client.clone();
        let put_client = self.put_client.clone();
        Box::pin(async move {
            let method = reqwest::Method::from_bytes(req.method.as_bytes())
                .map_err(|e| R2Error::Transport(e.to_string()))?;
            // PUTs (uploads) go through the PUT client with a total
            // timeout scaled to the body: the download client's
            // `read_timeout` never resets while the body uploads, so
            // routing a PUT through it would cap every upload at 30 s.
            // Everything else keeps the download client and its
            // idle-per-read bound.
            let (client, put_timeout) = if method == reqwest::Method::PUT {
                let content_len = req.body.as_ref().map(|b| b.len() as u64).unwrap_or(0);
                (put_client, Some(put_timeout_for(content_len)))
            } else {
                (client, None)
            };
            let mut builder = client.request(method, req.url.as_str());
            if let Some(timeout) = put_timeout {
                builder = builder.timeout(timeout);
            }
            for (name, value) in &req.headers {
                builder = builder.header(name.as_str(), value.as_str());
            }
            if let Some(body) = req.body {
                builder = builder.body(body);
            }
            let res = builder
                .send()
                .await
                .map_err(|e| R2Error::Transport(e.to_string()))?;
            let status = res.status().as_u16();
            let headers = res
                .headers()
                .iter()
                .map(|(n, v)| (n.to_string(), v.to_str().unwrap_or("").to_string()))
                .collect();
            use futures::StreamExt;
            let body: BodyStream = Box::pin(
                res.bytes_stream()
                    .map(|r| r.map_err(|e| R2Error::Transport(e.to_string()))),
            );
            Ok(HttpResponse {
                status,
                headers,
                body,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration as StdDuration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn response_helpers_round_trip() {
        let res = HttpResponse::from_chunks(
            200,
            vec![("Content-Length".to_string(), "7".to_string())],
            vec![b"abc".to_vec(), b"defg".to_vec()],
        );
        assert!(res.is_success());
        assert_eq!(res.header("content-length"), Some("7"));
        assert_eq!(res.text().await.unwrap(), "abcdefg");
    }

    #[test]
    fn put_timeout_scales_with_content_length() {
        // Empty body: the base alone — an empty body gets the 30 s base.
        assert_eq!(put_timeout_for(0), StdDuration::from_secs(30));
        // Any non-empty body rounds up to one extra second.
        assert_eq!(put_timeout_for(1), StdDuration::from_secs(31));
        assert_eq!(put_timeout_for(256 * 1024), StdDuration::from_secs(31));
        assert_eq!(put_timeout_for(256 * 1024 + 1), StdDuration::from_secs(32));
        assert_eq!(put_timeout_for(1024 * 1024), StdDuration::from_secs(34));
        // A near-cap 64 MiB canonical blob on a 256 KiB/s uplink takes
        // 256 s to upload; the 30 s base covers connect + response.
        assert_eq!(
            put_timeout_for(64 * 1024 * 1024),
            StdDuration::from_secs(286)
        );
    }

    /// How the fake server paces a request: either it reads the body
    /// slowly (the upload takes seconds even on loopback), or it delays
    /// answering (the response headers are late).
    #[derive(Clone, Copy)]
    enum SlowMode {
        SlowUpload,
        SlowResponse,
    }

    /// Read the request headers, then pace the rest per `mode`, then
    /// answer 200. Returns on any client abort.
    async fn handle_slow_conn(mut socket: tokio::net::TcpStream, mode: SlowMode) {
        use tokio::io::AsyncBufReadExt;
        use tokio::io::BufReader;
        let mut reader = BufReader::new(&mut socket);
        let mut content_len: u64 = 0;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).await.is_err() || line.is_empty() {
                return;
            }
            if line == "\r\n" {
                break;
            }
            if let Some(v) = line.strip_prefix("content-length:") {
                content_len = v.trim().parse().unwrap_or(0);
            } else if let Some(v) = line.strip_prefix("Content-Length:") {
                content_len = v.trim().parse().unwrap_or(0);
            }
        }
        match mode {
            SlowMode::SlowUpload => {
                // 16 KiB per 150 ms: a 256 KiB body takes ~2.4 s to
                // arrive — far past a 100 ms read timeout, far inside
                // the 31 s scaled PUT timeout.
                let mut remaining = content_len;
                while remaining > 0 {
                    tokio::time::sleep(StdDuration::from_millis(150)).await;
                    let want = remaining.min(16 * 1024) as usize;
                    let mut buf = vec![0u8; want];
                    if reader.read_exact(&mut buf).await.is_err() {
                        return;
                    }
                    remaining -= want as u64;
                }
            }
            SlowMode::SlowResponse => {
                tokio::time::sleep(StdDuration::from_millis(2000)).await;
            }
        }
        let _ = reader
            .into_inner()
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
            .await;
    }

    /// A listener that serves `connections` slow connections, then
    /// stops accepting. Returns the bound port.
    async fn serve_slow(mode: SlowMode, connections: usize) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            for _ in 0..connections {
                let Ok((socket, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(handle_slow_conn(socket, mode));
            }
        });
        port
    }

    fn short_read_timeout_client() -> reqwest::Client {
        reqwest::Client::builder()
            .read_timeout(StdDuration::from_millis(100))
            .build()
            .unwrap()
    }

    /// A PUT to a server that reads the body slowly must complete
    /// through the PUT client — and must fail fast when the PUT is
    /// (wrongly) routed through a client with a 100 ms read timeout,
    /// proving the routing is what saves it, not the test setup.
    /// The timeout is asserted on timing, not on the error string:
    /// reqwest's timeout error displays as "error sending request for
    /// url (...)" — the "timed out" cause is only in its source chain,
    /// which the transport's `String` error mapping drops.
    #[tokio::test]
    async fn put_bypasses_the_download_clients_read_timeout() {
        let port = serve_slow(SlowMode::SlowUpload, 2).await;
        let url = format!("http://127.0.0.1:{port}/put");
        let body = vec![0u8; 256 * 1024];

        // The production shape: download client with a read timeout,
        // PUT client without one. The slow upload completes — and it
        // really was paced by the slow reader (~2.4 s), not waved
        // through some other way.
        let transport = ReqwestTransport::new(short_read_timeout_client());
        let mut req = HttpRequest::new("PUT", url.clone());
        req.body = Some(body.clone());
        let start = std::time::Instant::now();
        let res = transport.send(req).await.unwrap();
        assert_eq!(res.status, 200);
        assert!(
            start.elapsed() >= StdDuration::from_millis(1500),
            "PUT finished in {:?}, too fast to have gone through the slow reader",
            start.elapsed()
        );

        // The counter-case: the PUT routed through a read-timeout
        // client. The same slow upload fails partway through the 2.4 s
        // upload — the 100 ms read timeout fires mid-body.
        let transport = ReqwestTransport::with_put_client(
            short_read_timeout_client(),
            short_read_timeout_client(),
        );
        let mut req = HttpRequest::new("PUT", url);
        req.body = Some(body);
        let start = std::time::Instant::now();
        let err = transport.send(req).await.unwrap_err();
        assert!(
            err.to_string().contains("error sending request"),
            "expected a send error, got {err}"
        );
        assert!(
            start.elapsed() < StdDuration::from_millis(2000),
            "old-shape PUT took {:?} to fail, so no read timeout fired: {err}",
            start.elapsed()
        );
    }

    /// A GET to a server that answers late must still time out under
    /// the download client's read timeout: the PUT exemption does not
    /// leak into downloads. The server answers after 2 s; the 100 ms
    /// read timeout must fire first.
    #[tokio::test]
    async fn get_still_bound_by_read_timeout() {
        let port = serve_slow(SlowMode::SlowResponse, 1).await;
        let transport = ReqwestTransport::new(short_read_timeout_client());
        let start = std::time::Instant::now();
        let err = transport
            .send(HttpRequest::new(
                "GET",
                format!("http://127.0.0.1:{port}/get"),
            ))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("error sending request"),
            "expected a send error, got {err}"
        );
        assert!(
            start.elapsed() < StdDuration::from_millis(1500),
            "GET took {:?} to fail, so no read timeout fired: {err}",
            start.elapsed()
        );
    }
}
