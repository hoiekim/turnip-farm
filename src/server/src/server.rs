//! The HTTP server: routing, rate limits, body caps, static serving,
//! startup, the listen log line, and SIGTERM shutdown.
//!
//! The router matches `(method, path)` exactly: a wrong method on a known
//! path is 404 in the API error shape (never 405), and HEAD on a GET route
//! is 404 — hyper does not synthesize HEAD answers from GET routes, and
//! neither does the farm's router.

use std::collections::HashMap;
use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use bytes::Bytes;
use futures::FutureExt;
use http::header::{CONNECTION, CONTENT_LENGTH};
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request as HyperRequest, Response};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{RwLock, watch};

use crate::config::{Config, load_config};
use crate::db::{DbPool, create_pool};
use crate::errors::{ApiError, Body, ErrorCode, empty, json_response};
use crate::ratelimit::{TokenBucket, client_address};
use crate::static_files::serve_client_file;

/// The largest request body any route reads: the largest route cap
/// (1 MiB). A body over it never reaches the handler: the answer is a bare
/// 413 — empty body, `connection: close` — not the route's 422
/// (conformance/README.md "Pinned behaviours").
pub const MAX_REQUEST_BODY_BYTES: usize = 1024 * 1024;

/// The largest request body a route reads unless it names its own cap.
pub const MAX_JSON_BODY_BYTES: usize = 64 * 1024;

/// The body cap on `POST /api/clips`.
pub const MAX_CLIPS_BODY_BYTES: usize = 1024 * 1024;

/// The body cap on `POST /api/models*`.
pub const MAX_MODELS_BODY_BYTES: usize = 128 * 1024;

/// The body cap on `POST /api/quarantine`.
pub const MAX_QUARANTINE_BODY_BYTES: usize = 1024 * 1024;

/// How long a client has to send request headers, and how long an idle
/// keep-alive connection is held before it is closed. This is a
/// header-read timeout,
/// not a handler timeout: a request whose handler runs long (a poll the
/// client waits on) is unaffected once its headers are in.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a request body has to arrive in full once its headers are in.
/// A body that trickles past this deadline is answered 408 and the
/// connection closed, instead of holding the read open indefinitely.
pub const BODY_READ_TIMEOUT: Duration = Duration::from_secs(10);

// ---------------------------------------------------------------------------
// AppState
// ---------------------------------------------------------------------------

/// The rate-limit buckets.
pub struct RateLimits {
    /// Per-user token bucket for the contribution POSTs and `POST /api/reports` (§7.2).
    pub user: TokenBucket,
    /// Per-IP token bucket for `POST /api/auth/apple`,
    /// `POST /api/auth/google`, `POST /api/auth/apple/notifications` and
    /// `POST /api/account/forget` (§7.2).
    pub ip: TokenBucket,
    /// Per-IP token bucket for the public GET endpoints (§7.2).
    pub public_ip: TokenBucket,
    /// Per-IP token bucket for every `/api/admin/*` and `/auth/*` request,
    /// before any session lookup (§7.2).
    pub admin_ip: TokenBucket,
    /// Proxies, besides loopback, whose X-Forwarded-For the per-IP buckets
    /// read through (§7.2).
    pub trusted_proxies: Vec<crate::ratelimit::ProxyRange>,
}

impl RateLimits {
    pub fn new(trusted_proxies: Vec<crate::ratelimit::ProxyRange>) -> Self {
        RateLimits {
            user: TokenBucket::new(60, 60),
            ip: TokenBucket::new(10, 10),
            public_ip: TokenBucket::new(30, 30),
            admin_ip: TokenBucket::new(60, 60),
            trusted_proxies,
        }
    }
}

/// A cached JWKS: Apple's for identity tokens (`jwks_cache`) or for
/// notifications (`notification_jwks_cache`), or Google's
/// (`google_jwks_cache`). `auth/jwks.rs` owns the fetch/refresh logic;
/// this struct only reserves the slot so the cache is shared across
/// requests instead of fetched per request. A refetch replaces the key set
/// wholesale (`fetch_jwks` assigns `cache.keys`), never merging by `kid`.
/// The admin auth service does not use a JWKS cache here at all — its
/// keys live in its own per-process registry in `auth/auth_client.rs`.
#[derive(Default)]
pub struct JwksCache {
    /// The keys, as decoded JSON, in the order the JWKS listed them.
    pub keys: Vec<Value>,
    /// Unix-epoch milliseconds of the last successful fetch; 0 when never.
    pub fetched_at_ms: u64,
}

/// Everything a handler needs, shared across requests.
pub struct AppState {
    pub config: Arc<Config>,
    pub pool: DbPool,
    /// Outbound HTTP client (Apple, Google, R2). Built with the system proxy, so
    /// it honours `HTTPS_PROXY` — the conformance harness points it at a
    /// CONNECT proxy for the fakes — and with the system roots, so it
    /// trusts the harness CA through `SSL_CERT_FILE`. Bounded by
    /// `HTTP_CONNECT_TIMEOUT` / `HTTP_READ_TIMEOUT` (see
    /// `build_http_client`).
    pub http_client: reqwest::Client,
    /// Outbound HTTP client for the admin auth service only: the same
    /// connect timeout as `http_client`, plus a 30 s total deadline
    /// (`HTTP_REQUEST_TIMEOUT`), but it never follows redirects, so a 3xx
    /// from the auth service is answered as-is instead of followed to
    /// wherever it points. The Apple and R2 clients keep reqwest's
    /// default redirect policy.
    pub admin_http_client: reqwest::Client,
    pub limits: RateLimits,
    pub jwks_cache: RwLock<JwksCache>,
    /// The JWKS cache for Apple server-to-server notifications, separate
    /// from `jwks_cache` (identity tokens): one cache per verifier, so
    /// each fetches the JWKS once on first use — two GET /auth/keys in a
    /// run that uses both. The admin auth service does not use either
    /// slot (it has its own JWKS handling in `auth_client.rs`).
    pub notification_jwks_cache: RwLock<JwksCache>,
    /// The JWKS cache for Google ID tokens (`POST /api/auth/google`).
    pub google_jwks_cache: RwLock<JwksCache>,
    /// The admin-session lookup the `/api/admin/*`
    /// routes use: the refresh-capable implementation
    /// (`AuthAdminAuthenticator`, which delegates to
    /// `require_admin_session`). The DB-only
    /// `DbAdminAuthenticator` is the fallback it ships, not the one
    /// wired here — a due re-check must refresh, not answer as if the
    /// auth service were unreachable.
    pub admin_authenticator: Arc<dyn crate::pipeline::AdminAuthenticator>,
}

// ---------------------------------------------------------------------------
// Requests and handlers
// ---------------------------------------------------------------------------

/// One request, as a handler sees it: the body stream is still unread —
/// the server never reads it (see `handle_request_inner`); a handler
/// reads it, after authenticating, through `read_body` (or the JSON
/// readers built on it), capped at its route cap. The path is normalized
/// (see `normalize_path`), and `params` holds the `:name` captures from
/// the route pattern that matched.
pub struct Request {
    pub method: Method,
    pub path: String,
    pub query: String,
    pub headers: HeaderMap,
    pub peer: Option<SocketAddr>,
    /// The unread request body, if any. `None` on a request built without
    /// one (tests); a handler that reads it takes it, so a second read
    /// sees an empty body.
    pub body: Option<Incoming>,
    pub params: HashMap<String, String>,
}

impl Request {
    /// Reads the unread body, stopping past `max_bytes` (see
    /// `read_body_capped`): at most the route cap is ever held, and a
    /// body that does not arrive within `BODY_READ_TIMEOUT` is
    /// `BodyReadError::Timeout`. A request with no body reads as empty.
    pub async fn read_body(&mut self, max_bytes: usize) -> Result<Bytes, BodyReadError> {
        match self.body.take() {
            Some(body) => read_body_capped(body, max_bytes).await,
            None => Ok(Bytes::new()),
        }
    }

    /// The path segments: the pathname split on `/`, empty segments
    /// dropped.
    pub fn segments(&self) -> Vec<&str> {
        self.path.split('/').filter(|segment| !segment.is_empty()).collect()
    }
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A route handler: it takes the shared state and one request and answers
/// with a response. Handlers never return an error — they convert failures
/// to responses (`ApiError::into_response`), so an unexpected failure in a
/// handler is a 500, never a dropped connection.
pub type Handler = Arc<
    dyn Fn(Arc<AppState>, Request) -> BoxFuture<'static, Response<Body>> + Send + Sync,
>;

/// Wraps an `async fn` as a `Handler`.
pub fn handler<F, Fut>(f: F) -> Handler
where
    F: Fn(Arc<AppState>, Request) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Response<Body>> + Send + 'static,
{
    Arc::new(move |state, request| Box::pin(f(state, request)))
}

/// One route: a method and a path pattern. A pattern segment starting with
/// `:` captures one path segment into `Request::params` under that name.
pub struct Route {
    pub method: Method,
    pub pattern: &'static [&'static str],
    pub handler: Handler,
}

impl Route {
    fn matches(&self, method: &Method, segments: &[&str]) -> Option<HashMap<String, String>> {
        if self.method != *method || self.pattern.len() != segments.len() {
            return None;
        }
        let mut params = HashMap::new();
        for (pattern, segment) in self.pattern.iter().zip(segments.iter()) {
            if let Some(name) = pattern.strip_prefix(':') {
                params.insert(name.to_string(), (*segment).to_string());
            } else if pattern != segment {
                return None;
            }
        }
        Some(params)
    }
}

/// The routes.
pub fn routes() -> Vec<Route> {
    vec![
        Route {
            method: Method::GET,
            pattern: &["healthz"],
            handler: handler(|_state, _request| async {
                json_response(StatusCode::OK, json!({ "status": "ok" }))
            }),
        },
        // App auth: Apple and Google sign-in, sign-out, Apple
        // notifications, account deletion.
        Route {
            method: Method::POST,
            pattern: &["api", "auth", "apple"],
            handler: handler(crate::auth::sessions::handle_sign_in),
        },
        Route {
            method: Method::POST,
            pattern: &["api", "auth", "google"],
            handler: handler(crate::auth::sessions::handle_google_sign_in),
        },
        Route {
            method: Method::POST,
            pattern: &["api", "auth", "signout"],
            handler: handler(crate::auth::sessions::handle_sign_out),
        },
        Route {
            method: Method::POST,
            pattern: &["api", "auth", "apple", "notifications"],
            handler: handler(crate::auth::notifications::handle_apple_notifications),
        },
        Route {
            method: Method::DELETE,
            pattern: &["api", "account"],
            handler: handler(crate::auth::account::handle_delete_account),
        },
        // The /forget-me page: deletion from the web, without the app.
        Route {
            method: Method::GET,
            pattern: &["api", "auth", "web"],
            handler: handler(crate::auth::forget::handle_web_config),
        },
        Route {
            method: Method::POST,
            pattern: &["api", "account", "forget"],
            handler: handler(crate::auth::forget::handle_forget),
        },
        // Admin OIDC: login, callback, logout, events,
        // session.
        Route {
            method: Method::GET,
            pattern: &["auth", "login"],
            handler: handler(crate::auth::admin::handle_admin_login),
        },
        Route {
            method: Method::GET,
            pattern: &["auth", "callback"],
            handler: handler(crate::auth::admin::handle_admin_callback),
        },
        Route {
            method: Method::POST,
            pattern: &["auth", "logout"],
            handler: handler(crate::auth::admin::handle_admin_logout),
        },
        Route {
            method: Method::POST,
            pattern: &["auth", "events"],
            handler: handler(crate::auth::admin::handle_auth_events),
        },
        Route {
            method: Method::GET,
            pattern: &["api", "admin", "session"],
            handler: handler(crate::auth::admin::handle_admin_session),
        },
        // Contrib: consent, sources, clips, labels,
        // reports.
        Route {
            method: Method::POST,
            pattern: &["api", "consent"],
            handler: handler(crate::contrib::consent::handle_post_consent),
        },
        Route {
            method: Method::POST,
            pattern: &["api", "sources"],
            handler: handler(crate::contrib::sources::handle_register_source),
        },
        Route {
            method: Method::GET,
            pattern: &["api", "sources", ":id"],
            handler: handler(crate::contrib::sources::handle_get_source),
        },
        Route {
            method: Method::DELETE,
            pattern: &["api", "sources", ":id"],
            handler: handler(crate::contrib::sources::handle_delete_source),
        },
        Route {
            method: Method::GET,
            pattern: &["api", "sources", ":id", "pose"],
            handler: handler(crate::contrib::sources::handle_get_source_pose),
        },
        Route {
            method: Method::POST,
            pattern: &["api", "clips"],
            handler: handler(crate::contrib::clips::handle_post_clips),
        },
        Route {
            method: Method::POST,
            pattern: &["api", "clips", ":id", "labels"],
            handler: handler(crate::contrib::clips::handle_post_clip_labels),
        },
        Route {
            method: Method::POST,
            pattern: &["api", "labels", "candidates"],
            handler: handler(crate::contrib::labels::handle_post_label_candidates),
        },
        Route {
            method: Method::POST,
            pattern: &["api", "labels", "synonyms"],
            handler: handler(crate::contrib::labels::handle_post_label_synonyms),
        },
        Route {
            method: Method::GET,
            pattern: &["api", "labels", "export"],
            handler: handler(crate::contrib::labels::handle_get_labels_export),
        },
        Route {
            method: Method::POST,
            pattern: &["api", "reports"],
            handler: handler(crate::contrib::reports::handle_post_report),
        },
        // Pipeline / admin: taxonomy, models, stats,
        // quarantine, admin sources, holdout, synonyms, merges. The
        // holdout PUT/DELETE share one handler with a `bool`.
        Route {
            method: Method::GET,
            pattern: &["api", "taxonomy", "current"],
            handler: handler(|state, request| async move {
                crate::pipeline::taxonomy::handle_get_taxonomy_current(state, request).await
            }),
        },
        Route {
            method: Method::GET,
            pattern: &["api", "models", "current"],
            handler: handler(|state, request| async move {
                crate::pipeline::models::handle_get_models_current(state, request).await
            }),
        },
        Route {
            method: Method::GET,
            pattern: &["api", "stats"],
            handler: handler(|state, request| async move {
                crate::pipeline::stats::handle_get_stats(state, request).await
            }),
        },
        Route {
            method: Method::POST,
            pattern: &["api", "models"],
            handler: handler(|state, request| async move {
                crate::pipeline::models::handle_post_models(state, request).await
            }),
        },
        Route {
            method: Method::POST,
            pattern: &["api", "models", "training-sources"],
            handler: handler(|state, request| async move {
                crate::pipeline::models::handle_post_training_sources(state, request).await
            }),
        },
        Route {
            method: Method::POST,
            pattern: &["api", "quarantine"],
            handler: handler(|state, request| async move {
                crate::pipeline::quarantine::handle_post_quarantine(state, request).await
            }),
        },
        Route {
            method: Method::POST,
            pattern: &["api", "quarantine", ":id", "release"],
            handler: handler(|state, request| async move {
                crate::pipeline::quarantine::handle_release_quarantine(state, request).await
            }),
        },
        Route {
            method: Method::POST,
            pattern: &["api", "quarantine", ":id", "purge"],
            handler: handler(|state, request| async move {
                crate::pipeline::quarantine::handle_purge_quarantine(state, request).await
            }),
        },
        Route {
            method: Method::GET,
            pattern: &["api", "admin", "sources"],
            handler: handler(|state, request| async move {
                crate::pipeline::admin::handle_list_admin_sources(state, request).await
            }),
        },
        Route {
            method: Method::PUT,
            pattern: &["api", "admin", "sources", ":id", "holdout"],
            handler: handler(|state, request| async move {
                crate::pipeline::admin::handle_set_admin_holdout(state, request, true).await
            }),
        },
        Route {
            method: Method::DELETE,
            pattern: &["api", "admin", "sources", ":id", "holdout"],
            handler: handler(|state, request| async move {
                crate::pipeline::admin::handle_set_admin_holdout(state, request, false).await
            }),
        },
        Route {
            method: Method::GET,
            pattern: &["api", "admin", "sources", ":id", "pose"],
            handler: handler(|state, request| async move {
                crate::pipeline::admin::handle_get_admin_source_pose(state, request).await
            }),
        },
        Route {
            method: Method::GET,
            pattern: &["api", "admin", "synonyms"],
            handler: handler(|state, request| async move {
                crate::pipeline::admin::handle_list_admin_synonyms(state, request).await
            }),
        },
        Route {
            method: Method::POST,
            pattern: &["api", "admin", "merges"],
            handler: handler(|state, request| async move {
                crate::pipeline::admin::handle_post_admin_merge(state, request).await
            }),
        },
        Route {
            method: Method::GET,
            pattern: &["api", "admin", "label-candidates"],
            handler: handler(|state, request| async move {
                crate::pipeline::admin::handle_list_admin_label_candidates(state, request).await
            }),
        },
        Route {
            method: Method::POST,
            pattern: &["api", "admin", "label-candidates", "promote"],
            handler: handler(|state, request| async move {
                crate::pipeline::admin::handle_post_admin_promote_label(state, request).await
            }),
        },
        Route {
            method: Method::PUT,
            pattern: &["api", "admin", "sources", ":id", "eval-clips"],
            handler: handler(|state, request| async move {
                crate::pipeline::admin::handle_put_admin_eval_clips(state, request).await
            }),
        },
        Route {
            method: Method::GET,
            pattern: &["api", "admin", "labels-export"],
            handler: handler(|state, request| async move {
                crate::pipeline::admin::handle_get_admin_labels_export(state, request).await
            }),
        },
    ]
}

// ---------------------------------------------------------------------------
// Paths and bodies
// ---------------------------------------------------------------------------

/// Normalizes a request path before the handler sees it
/// (conformance/README.md "Pinned behaviours"): `..` and `%2e%2e`
/// segments resolve lexically, so `/../package.json` answers like
/// `/package.json`. Other percent-encodings stay encoded — in particular
/// `%2f` is NOT a slash here, so `/..%2f…` survives to the static handler,
/// which decodes it and answers 404.
pub fn normalize_path(raw_path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for (index, segment) in raw_path.split('/').enumerate() {
        if index == 0 {
            continue; // the empty segment before the leading '/'
        }
        // WHATWG URL treats a segment as a dot segment when it is `.` or
        // `..` after percent-decoding `%2e` (any case, in any position).
        let dot_decoded = segment.replace("%2e", ".").replace("%2E", ".");
        match dot_decoded.as_str() {
            "." => {}
            ".." => {
                out.pop();
            }
            _ => out.push(segment),
        }
    }
    format!("/{}", out.join("/"))
}

/// The body cap for a route: 1 MiB on `POST /api/clips` and
/// `POST /api/quarantine`, 128 KiB on `POST /api/models*`, 64 KiB
/// everywhere else.
pub fn body_cap_for(method: &Method, path: &str) -> usize {
    if *method != Method::POST {
        return MAX_JSON_BODY_BYTES;
    }
    match path {
        "/api/clips" | "/api/quarantine" => MAX_CLIPS_BODY_BYTES,
        "/api/models" | "/api/models/training-sources" => MAX_MODELS_BODY_BYTES,
        _ if path.starts_with("/api/models/") => MAX_MODELS_BODY_BYTES,
        _ => MAX_JSON_BODY_BYTES,
    }
}

/// Why reading a request body failed. Distinct from `ApiError`: a body
/// past the 1 MiB global cap and a body that never arrives are bare
/// responses (413 / 408, `connection: close`), not farm error shapes.
pub enum BodyReadError {
    /// The body passed the route's cap (`max_bytes`).
    OverCap,
    /// The body passed the 1 MiB global cap.
    TooLarge,
    /// The body did not arrive within `BODY_READ_TIMEOUT`.
    Timeout,
    /// The stream itself failed.
    Failed,
}

impl BodyReadError {
    /// The handler's answer for a failed read at the route's cap: over
    /// the route cap is the route's 422, over the global cap is the bare
    /// 413, a timeout is the bare 408, a stream failure is a 500.
    pub fn into_body_error(self, max_bytes: usize) -> BodyError {
        match self {
            BodyReadError::OverCap => BodyError::Api(ApiError::body_too_large(max_bytes)),
            BodyReadError::TooLarge => BodyError::TooLarge,
            BodyReadError::Timeout => BodyError::Timeout,
            BodyReadError::Failed => BodyError::Api(ApiError::internal()),
        }
    }
}

/// Why a JSON body read failed, as the handler answers it: an `ApiError`
/// renders in the farm error shape; the other two are the bare 413 / 408.
pub enum BodyError {
    Api(ApiError),
    TooLarge,
    Timeout,
}

impl BodyError {
    pub fn into_response(self) -> Response<Body> {
        match self {
            BodyError::Api(error) => error.into_response(),
            BodyError::TooLarge => too_large_response(),
            BodyError::Timeout => body_timeout_response(),
        }
    }
}

impl From<ApiError> for BodyError {
    fn from(error: ApiError) -> Self {
        BodyError::Api(error)
    }
}

impl From<BodyError> for Response<Body> {
    fn from(error: BodyError) -> Self {
        error.into_response()
    }
}

/// Reads the request body, stopping past `max_bytes`: the read is
/// abandoned as soon as the running total passes the cap, so an oversized
/// body is never held whole, and the whole read has `BODY_READ_TIMEOUT`
/// to arrive. Past
/// the route cap is `OverCap`; past the 1 MiB global cap — which only a
/// 1 MiB route can reach, since every other route abandons first — is
/// `TooLarge`, the bare 413.
async fn read_body_capped(mut body: Incoming, max_bytes: usize) -> Result<Bytes, BodyReadError> {
    let read = async {
        let mut bytes = Vec::new();
        loop {
            match body.frame().await {
                None => break,
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data() {
                        if bytes.len() + data.len() > max_bytes {
                            return Err(if max_bytes >= MAX_REQUEST_BODY_BYTES {
                                BodyReadError::TooLarge
                            } else {
                                BodyReadError::OverCap
                            });
                        }
                        bytes.extend_from_slice(&data);
                    }
                }
                Some(Err(_)) => return Err(BodyReadError::Failed),
            }
        }
        Ok(Bytes::from(bytes))
    };
    match tokio::time::timeout(BODY_READ_TIMEOUT, read).await {
        Ok(result) => result,
        Err(_) => Err(BodyReadError::Timeout),
    }
}

/// Parses a JSON object body of at most `max_bytes`: over the cap is a
/// 422 with `details.maxBytes`; anything that is not a JSON object is a
/// 422 "body must be a JSON object". Pure: the caller has already read
/// the bytes (capped), this only parses them.
pub fn parse_json_body(bytes: &[u8], max_bytes: usize) -> Result<Value, ApiError> {
    if bytes.len() > max_bytes {
        return Err(ApiError::body_too_large(max_bytes));
    }
    match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::Object(_)) => Ok(serde_json::from_slice(bytes)
            .expect("the body just parsed as a JSON object")),
        _ => Err(ApiError::new(
            ErrorCode::ValidationError,
            "body must be a JSON object",
        )),
    }
}

/// Reads a request's JSON object body, capped at `max_bytes` and wrapped
/// in `BODY_READ_TIMEOUT` — the async step that reads the stream, so the
/// handler authenticates before any body byte is read. Over the route cap
/// is a 422 with `details.maxBytes`; over the 1 MiB global cap is the bare
/// 413; a body that does not arrive in time is the bare 408; anything
/// that is not a JSON object is a 422 "body must be a JSON object".
pub async fn read_json_body(
    request: &mut Request,
    max_bytes: usize,
) -> Result<Value, BodyError> {
    let bytes = request
        .read_body(max_bytes)
        .await
        .map_err(|error| error.into_body_error(max_bytes))?;
    parse_json_body(&bytes, max_bytes).map_err(BodyError::Api)
}

// ---------------------------------------------------------------------------
// Routing
// ---------------------------------------------------------------------------

/// Dispatches one request: the route table first, then the built client for
/// a non-API, non-auth GET, then 404 in the API error shape. `/api/*` and
/// `/auth/*` never fall through to the client.
pub async fn dispatch(state: Arc<AppState>, mut request: Request) -> Response<Body> {
    let segments = request.segments();
    for route in routes() {
        if let Some(params) = route.matches(&request.method, &segments) {
            request.params = params;
            return (route.handler)(Arc::clone(&state), request).await;
        }
    }
    if request.method == Method::GET
        && !matches!(segments.first(), Some(&"api" | &"auth"))
    {
        if let Some(client_dir) = &state.config.client_dir {
            if let Some(response) = serve_client_file(client_dir, &request.path).await {
                return response;
            }
        }
    }
    ApiError::new(ErrorCode::NotFound, "Not found").into_response()
}

/// The pre-route per-IP rate limits, applied before routing (and before any session lookup for the admin
/// bucket): 10/min on Apple and Google sign-in, Apple notifications and
/// web deletion, shared, 30/min on the public
/// GETs, 60/min on every `/api/admin/*` and `/auth/*` request. `GET
/// /healthz` is in no bucket.
fn rate_limit_response(
    state: &AppState,
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
    method: &Method,
    path: &str,
) -> Option<Response<Body>> {
    let peer = peer.map(|addr| addr.ip().to_string());
    // Join every X-Forwarded-For line with ", ", in order, before the
    // trusted-proxy walk: a client or proxy may send the header on
    // repeated lines, and the walk reads the entries right to left.
    let mut forwarded_for = String::new();
    for value in headers.get_all("x-forwarded-for") {
        if let Ok(text) = value.to_str() {
            if !forwarded_for.is_empty() {
                forwarded_for.push_str(", ");
            }
            forwarded_for.push_str(text);
        }
    }
    let forwarded_for = if forwarded_for.is_empty() {
        None
    } else {
        Some(forwarded_for)
    };
    let client = client_address(
        peer.as_deref(),
        forwarded_for.as_deref(),
        &state.limits.trusted_proxies,
    );
    let check = |bucket: &TokenBucket| -> Option<Response<Body>> {
        if bucket.take(&client) {
            None
        } else {
            Some(ApiError::rate_limited(bucket.retry_after_secs(&client)).into_response())
        }
    };
    if *method == Method::POST
        && (path == "/api/auth/apple"
            || path == "/api/auth/google"
            || path == "/api/auth/apple/notifications"
            || path == "/api/account/forget")
    {
        if let Some(response) = check(&state.limits.ip) {
            return Some(response);
        }
    }
    if *method == Method::GET
        && (path == "/api/taxonomy/current"
            || path == "/api/models/current"
            || path == "/api/stats"
            || path == "/api/auth/web")
    {
        if let Some(response) = check(&state.limits.public_ip) {
            return Some(response);
        }
    }
    if path == "/api/admin"
        || path.starts_with("/api/admin/")
        || path == "/auth"
        || path.starts_with("/auth/")
    {
        if let Some(response) = check(&state.limits.admin_ip) {
            return Some(response);
        }
    }
    None
}

/// The bare 413 for a body over 1 MiB: empty body, `connection: close`,
/// no farm error shape.
fn too_large_response() -> Response<Body> {
    let mut response = Response::new(empty());
    *response.status_mut() = StatusCode::PAYLOAD_TOO_LARGE;
    response.headers_mut().insert(
        CONNECTION,
        HeaderValue::from_static("close"),
    );
    response
}

/// The bare 408 for a body that does not arrive within
/// `BODY_READ_TIMEOUT`: empty body, `connection: close`, no farm error
/// shape.
fn body_timeout_response() -> Response<Body> {
    let mut response = Response::new(empty());
    *response.status_mut() = StatusCode::REQUEST_TIMEOUT;
    response.headers_mut().insert(
        CONNECTION,
        HeaderValue::from_static("close"),
    );
    response
}

/// The panic boundary for a whole request: rate limiting and dispatch
/// are all caught here, so a panic anywhere in request handling answers
/// 500 instead of dropping the connection (a dropped connection surfaces
/// on the client as ECONNRESET). The inner `catch_unwind` around
/// `dispatch` stays so a handler panic is still logged with its method
/// and path.
async fn handle_request(
    state: Arc<AppState>,
    peer: Option<SocketAddr>,
    request: HyperRequest<Incoming>,
) -> Result<Response<Body>, std::convert::Infallible> {
    match AssertUnwindSafe(handle_request_inner(state, peer, request))
        .catch_unwind()
        .await
    {
        Ok(response) => response,
        Err(_) => {
            eprintln!("request handler panicked outside dispatch");
            Ok(ApiError::internal().into_response())
        }
    }
}

async fn handle_request_inner(
    state: Arc<AppState>,
    peer: Option<SocketAddr>,
    request: HyperRequest<Incoming>,
) -> Result<Response<Body>, std::convert::Infallible> {
    let (parts, body) = request.into_parts();
    let path = normalize_path(parts.uri.path());
    // The per-IP rate limit runs before any body byte is read: a request
    // over its bucket is refused without buffering any body first.
    if let Some(response) =
        rate_limit_response(&state, peer, &parts.headers, &parts.method, &path)
    {
        return Ok(response);
    }
    // A declared length over the cap is a 413 without reading the body.
    if let Some(length) = parts
        .headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.parse::<u64>().ok())
    {
        if length > MAX_REQUEST_BODY_BYTES as u64 {
            return Ok(too_large_response());
        }
    }
    // The body is NOT read here: it stays unread on the request, and each
    // handler reads it — after authenticating — capped at its route cap
    // (`read_json_body` / `parse_body_lenient`, wrapped in
    // `BODY_READ_TIMEOUT`). An unauthenticated request with an over-cap
    // body therefore answers 401 without the server ever reading the
    // body. The contribution entry points are the exception: their region
    // gate needs the body before auth
    // (`refuse_storefront` runs before authentication, so a refused
    // request touches nothing), so they read at most the 64 KiB route cap
    // before authenticating. Sign-in, Apple notifications, and auth events
    // likewise read first — the body carries the credential, or the signed
    // payload, and there is no earlier auth to run. Routes that never read
    // the body (GETs, no-body routes) simply drop the unread stream.
    let request = Request {
        method: parts.method,
        path,
        query: parts.uri.query().unwrap_or("").to_string(),
        headers: parts.headers,
        peer,
        body: Some(body),
        params: HashMap::new(),
    };
    // A handler panic answers 500 instead of resetting the connection:
    // the dispatch future is caught here, so a panic in a handler is a
    // response, never a dropped connection.
    let method = request.method.clone();
    let path = request.path.clone();
    let response = match AssertUnwindSafe(dispatch(state, request))
        .catch_unwind()
        .await
    {
        Ok(response) => response,
        Err(_) => {
            eprintln!("handler panicked for {method} {path}");
            ApiError::internal().into_response()
        }
    };
    Ok(response)
}

// ---------------------------------------------------------------------------
// Startup and shutdown
// ---------------------------------------------------------------------------

/// The number of connections still open, watched so shutdown can wait for
/// the in-flight requests to finish.
struct InFlight {
    count: watch::Receiver<usize>,
    count_tx: watch::Sender<usize>,
}

impl InFlight {
    fn new() -> Self {
        let (count_tx, count) = watch::channel(0);
        InFlight { count, count_tx }
    }

    fn add(&self) {
        self.count_tx.send_modify(|count| *count += 1);
    }

    fn done(&self) {
        self.count_tx.send_modify(|count| *count = count.saturating_sub(1));
    }

    async fn wait_until_empty(&self) {
        let mut count = self.count.clone();
        loop {
            if *count.borrow() == 0 {
                return;
            }
            if count.changed().await.is_err() {
                return;
            }
        }
    }
}

/// Decrements the in-flight count when dropped, so the count cannot leak
/// when a connection task panics or is cancelled mid-request: shutdown's
/// `wait_until_empty` would otherwise wait forever and every later
/// SIGTERM would hit the SIGKILL grace timeout.
struct InFlightGuard {
    in_flight: Arc<InFlight>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.in_flight.done();
    }
}

/// The message carried by a caught panic, for the background-loop logs:
/// a panic payload is usually a `&str` or a `String`; anything else is
/// reported as unknown rather than silently dropping the message.
pub(crate) fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic".to_string()
    }
}

/// How long an outbound call may take to connect: a blackholed host
/// hangs the TCP handshake for the OS timeout (minutes) without this.
pub const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long an outbound call may take in total, from connecting until
/// the response body has finished (reqwest's `timeout` is a total
/// deadline, not a per-read idle timeout). Only the admin auth-service
/// client uses this as its backstop: Apple's calls carry a tighter
/// per-request 10 s timeout (`APPLE_TIMEOUT` in `auth/apple.rs`) and
/// the auth service's a 5 s one (`TIMEOUT_MS` in
/// `auth/auth_client.rs`), each overriding this one. R2 downloads bound
/// idle reads instead (`HTTP_READ_TIMEOUT`); R2 uploads use a
/// content-length-scaled total timeout (`put_timeout_for` in
/// `r2/transport.rs`).
pub const HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// How long an R2 download may stay idle: reqwest's `read_timeout`
/// bounds each read and resets after a successful one, so a stalled
/// download times out but a slow-but-moving 64 MiB download is not cut
/// off. Uploads do NOT use this: the read-timeout timer is created once
/// per request and never resets while the body is uploading, so it would
/// cap every upload at 30 s no matter how fast the bytes move. PUTs go
/// through a separate client with a content-length-scaled total timeout
/// instead (see `ReqwestTransport` in `r2/transport.rs`).
pub const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// The outbound HTTP client (Apple, R2 downloads): system proxy +
/// system roots. R2 downloads up to 64 MiB, so the client bounds idle
/// reads instead of imposing a total deadline (`HTTP_READ_TIMEOUT`);
/// Apple's calls carry their own 10 s per-request timeout. R2 uploads
/// do NOT use this client: `ReqwestTransport` routes PUTs to a separate
/// client without `read_timeout`, with a per-request total timeout
/// scaled to the content-length (`put_timeout_for` in
/// `r2/transport.rs`).
pub(crate) fn build_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(HTTP_CONNECT_TIMEOUT)
        .read_timeout(HTTP_READ_TIMEOUT)
        .build()
        .expect("the outbound HTTP client builds")
}

/// The admin auth-service client: a 10 s connect timeout plus a 30 s
/// total deadline (`HTTP_REQUEST_TIMEOUT`) — NOT the same timeouts as
/// `build_http_client`, which bounds idle reads (`HTTP_READ_TIMEOUT`)
/// and imposes no total deadline. It also never follows redirects, so a
/// 3xx from the auth service is answered as-is instead of followed to
/// wherever it points. Only the admin client differs; Apple and R2 keep reqwest's
/// default redirect policy.
pub(crate) fn build_admin_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(HTTP_CONNECT_TIMEOUT)
        .timeout(HTTP_REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("the admin HTTP client builds")
}

/// Starts the server the way production starts it: reads the config (exits
/// 1 with `Invalid configuration:\n  - ...` when it is invalid), builds
/// the pool and the HTTP client, runs the retention job once, starts the
/// retention loop and the ingest poller, listens, and serves until SIGTERM.
///
/// The pool opens no connections here, so an unreachable database does not
/// stop startup — `/healthz` still answers. The retention startup run
/// never fails the boot (each step catches its own error and logs it);
/// the ingest poller is off when `INGEST_POLL_INTERVAL_MS` is 0.
pub async fn run() -> anyhow::Result<()> {
    let env: HashMap<String, String> = std::env::vars().collect();
    let config = match load_config(&env) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(1);
        }
    };
    let http_client = build_http_client();
    let admin_http_client = build_admin_http_client();
    let pool = create_pool(&config.database_url).context("could not build the database pool")?;
    let state = Arc::new(AppState {
        limits: RateLimits::new(config.trusted_proxies.clone()),
        config: Arc::new(config),
        pool,
        http_client,
        admin_http_client,
        jwks_cache: RwLock::new(JwksCache::default()),
        notification_jwks_cache: RwLock::new(JwksCache::default()),
        google_jwks_cache: RwLock::new(JwksCache::default()),
        admin_authenticator: Arc::new(crate::auth::admin::AuthAdminAuthenticator),
    });
    // The retention run completes before the server listens, then repeats
    // on a timer. The idle-account
    // deleter is `auth`'s `delete_idle_accounts`. The Arc is
    // typed as the trait object so both the borrow (startup run) and the
    // move (the loop) coerce.
    let idle_deleter: Arc<dyn crate::pipeline::retention::IdleAccountDeleter> =
        Arc::new(crate::auth::account::AccountIdleDeleter);
    crate::pipeline::retention::run_retention_once(&state, Some(&idle_deleter)).await;
    let retention =
        crate::pipeline::retention::start_retention_loop(Arc::clone(&state), Some(idle_deleter));
    let ingest_poller = crate::ingest::worker::start_ingest_poller(Arc::clone(&state));
    let port = state.config.port;
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port))
        .await
        .context("could not bind the listen socket")?;
    println!("turnip-farm listening on http://localhost:{port}");
    {
        use std::io::Write;
        let _ = std::io::stdout().flush();
    }

    let (shutdown_tx, _) = watch::channel(false);
    let in_flight = Arc::new(InFlight::new());
    #[cfg(unix)]
    {
        let shutdown_tx = shutdown_tx.clone();
        tokio::spawn(async move {
            let mut sigterm = tokio::signal::unix::signal(
                tokio::signal::unix::SignalKind::terminate(),
            )
            .expect("the SIGTERM handler installs");
            sigterm.recv().await;
            let _ = shutdown_tx.send(true);
        });
    }
    let mut shutdown = shutdown_tx.subscribe();
    loop {
        tokio::select! {
            biased;
            _ = shutdown.changed() => break,
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(pair) => pair,
                    Err(error) => {
                        eprintln!("accept failed: {error}");
                        continue;
                    }
                };
                let state = Arc::clone(&state);
                let in_flight = Arc::clone(&in_flight);
                let mut conn_shutdown = shutdown_tx.subscribe();
                in_flight.add();
                tokio::spawn(async move {
                    // Held for the whole task: the count is decremented on
                    // every exit path, including a panic or cancellation.
                    let _in_flight_guard = InFlightGuard { in_flight };
                    let io = TokioIo::new(stream);
                    let service = service_fn(move |request| {
                        let state = Arc::clone(&state);
                        handle_request(state, Some(peer), request)
                    });
                    let connection = http1::Builder::new()
                        .timer(hyper_util::rt::TokioTimer::default())
                        .header_read_timeout(IDLE_TIMEOUT)
                        .serve_connection(io, service);
                    tokio::pin!(connection);
                    let mut shutdown_fired = false;
                    tokio::select! {
                        result = &mut connection => {
                            // The connection's own error (a client reset,
                            // a malformed request) used to be discarded
                            // here, hiding why connections died; log it.
                            if let Err(error) = result {
                                eprintln!("connection error: {error}");
                            }
                        }
                        _ = conn_shutdown.changed() => {
                            shutdown_fired = true;
                            connection.as_mut().graceful_shutdown();
                        }
                    }
                    // After `graceful_shutdown` the connection must still
                    // be polled until the in-flight requests finish; a
                    // connection that ended on its own is not polled again.
                    if shutdown_fired {
                        if let Err(error) = connection.await {
                            eprintln!("connection error: {error}");
                        }
                    }
                });
            }
        }
    }

    // Graceful shutdown on SIGTERM, the way `docker stop` and `systemctl
    // restart` stop the server: stop accepting connections, let
    // in-flight requests finish, then close the database pool. The
    // background jobs stop first: the retention timer is cleared and the
    // ingest poller aborted, so no new work starts while draining.
    println!("turnip-farm shutting down");
    retention.stop();
    if let Some(poller) = &ingest_poller {
        poller.abort();
    }
    in_flight.wait_until_empty().await;
    state.pool.close();
    drop(state);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::errors::Body;
    use http_body_util::BodyExt;

    async fn body_text(response: Response<Body>) -> String {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[test]
    fn normalize_path_resolves_dot_segments() {
        assert_eq!(normalize_path("/../package.json"), "/package.json");
        assert_eq!(normalize_path("/%2e%2e/package.json"), "/package.json");
        assert_eq!(normalize_path("/%2E%2E/package.json"), "/package.json");
        assert_eq!(normalize_path("/a/./b/../c"), "/a/c");
        assert_eq!(normalize_path("/a/b/"), "/a/b/");
        assert_eq!(normalize_path("/healthz"), "/healthz");
        assert_eq!(normalize_path("/"), "/");
        // Encoded slashes are NOT slashes here: they survive to the static
        // handler, which decodes them and answers 404.
        assert_eq!(normalize_path("/..%2fpackage.json"), "/..%2fpackage.json");
        assert_eq!(normalize_path("/..%00/package.json"), "/..%00/package.json");
    }

    #[test]
    fn body_cap_for_matches_the_route_caps() {
        assert_eq!(body_cap_for(&Method::POST, "/api/clips"), 1_048_576);
        assert_eq!(body_cap_for(&Method::POST, "/api/quarantine"), 1_048_576);
        assert_eq!(body_cap_for(&Method::POST, "/api/models"), 131_072);
        assert_eq!(
            body_cap_for(&Method::POST, "/api/models/training-sources"),
            131_072
        );
        assert_eq!(body_cap_for(&Method::POST, "/api/sources"), 65_536);
        assert_eq!(body_cap_for(&Method::GET, "/api/clips"), 65_536);
    }

    #[tokio::test]
    async fn admin_http_client_does_not_follow_redirects() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // A two-endpoint server: /redirect answers 302 to /target,
        // /target answers 200. The admin client must surface the 302;
        // the shared client follows it
        // to the 200. If the two clients are ever merged back into one,
        // this fails.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let serve = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let path = String::from_utf8_lossy(&buf[..n])
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("")
                        .to_string();
                    let response = if path == "/redirect" {
                        format!(
                            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port}/target\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                    } else {
                        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                            .to_string()
                    };
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        let url = format!("http://127.0.0.1:{port}/redirect");
        let admin = build_admin_http_client()
            .get(&url)
            .send()
            .await
            .unwrap();
        assert_eq!(admin.status().as_u16(), 302);
        let shared = build_http_client().get(&url).send().await.unwrap();
        assert_eq!(shared.status().as_u16(), 200);
        serve.abort();
    }

    #[test]
    fn parse_json_body_enforces_the_cap_and_the_object_shape() {
        let ok = parse_json_body(br#"{"a":1}"#, 65_536).unwrap();
        assert_eq!(ok, json!({ "a": 1 }));
        let err = parse_json_body(b"[1, 2]", 65_536).unwrap_err();
        assert_eq!(err.code, ErrorCode::ValidationError);
        assert_eq!(err.message, "body must be a JSON object");
        let err = parse_json_body(b"not json", 65_536).unwrap_err();
        assert_eq!(err.message, "body must be a JSON object");
        let err = parse_json_body(b"", 65_536).unwrap_err();
        assert_eq!(err.message, "body must be a JSON object");
        let big = vec![b'x'; 65_537];
        let err = parse_json_body(&big, 65_536).unwrap_err();
        assert_eq!(err.message, "The request body exceeds 65536 bytes");
        assert_eq!(err.details, json!({ "maxBytes": 65_536 }));
    }

    #[tokio::test]
    async fn dispatch_answers_healthz_and_404s_everything_else() {
        // A state with no client dir and a pool that is never used: the
        // pool build opens no connections.
        let state = test_state(None);
        let request = |method: Method, path: &str| Request {
            method,
            path: path.to_string(),
            query: String::new(),
            headers: HeaderMap::new(),
            peer: None,
            body: None,
            params: HashMap::new(),
        };
        let healthz = dispatch(Arc::clone(&state), request(Method::GET, "/healthz")).await;
        assert_eq!(healthz.status(), StatusCode::OK);
        assert_eq!(body_text(healthz).await, r#"{"status":"ok"}"#);

        // HEAD on a GET route is 404: the router matches the method exactly.
        let head = dispatch(Arc::clone(&state), request(Method::HEAD, "/healthz")).await;
        assert_eq!(head.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            body_text(head).await,
            r#"{"error":{"code":"NOT_FOUND","message":"Not found","details":{}}}"#
        );

        // Unknown /api paths 404 in the API shape, never the SPA shell.
        let nope = dispatch(Arc::clone(&state), request(Method::GET, "/api/nope")).await;
        assert_eq!(nope.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            body_text(nope).await,
            r#"{"error":{"code":"NOT_FOUND","message":"Not found","details":{}}}"#
        );

        // A wrong method on a known path is 404, never 405.
        let wrong = dispatch(Arc::clone(&state), request(Method::GET, "/reports")).await;
        assert_eq!(wrong.status(), StatusCode::NOT_FOUND);
    }

    fn test_state(client_dir: Option<std::path::PathBuf>) -> Arc<AppState> {
        let mut env = HashMap::new();
        env.insert(
            "DATABASE_URL".to_string(),
            "database://turnip:secret@127.0.0.1:1/farm".to_string(),
        );
        // The config is only read for its client dir and rate limits here;
        // the pool is never used, so the database need not exist.
        let config = crate::config::Config {
            port: 3000,
            database_url: env["DATABASE_URL"].clone(),
            r2: crate::config::R2Config {
                account_id: "a".to_string(),
                access_key_id: "b".to_string(),
                secret_access_key: "c".to_string(),
                bucket: "d".to_string(),
            },
            app_bundle_id: "kim.hoie.turnip".to_string(),
            apple: crate::config::AppleConfig {
                team_id: "T".to_string(),
                key_id: "K".to_string(),
                private_key_pem: String::new(),
                refresh_token_key: [0; 32],
            },
            pipeline_key: "p".to_string(),
            google_client_id: None,
            apple_web_client_id: None,
            admin_auth: None,
            trusted_proxies: vec![],
            current_disclosure_version: 3,
            ingest_interval_ms: 0,
            retention_interval_ms: 3_600_000,
            client_dir,
        };
        Arc::new(AppState {
            config: Arc::new(config),
            pool: create_pool("database://turnip:secret@127.0.0.1:1/farm").unwrap(),
            http_client: build_http_client(),
            admin_http_client: build_admin_http_client(),
            limits: RateLimits::new(vec![]),
            jwks_cache: RwLock::new(JwksCache::default()),
            notification_jwks_cache: RwLock::new(JwksCache::default()),
            google_jwks_cache: RwLock::new(JwksCache::default()),
            admin_authenticator: Arc::new(crate::auth::admin::AuthAdminAuthenticator),
        })
    }
}
