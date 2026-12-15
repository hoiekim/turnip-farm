//! The pipeline / admin slice of the farm's backend: the training
//! pipeline's endpoints (pipeline-key auth, models, quarantine), the public
//! read endpoints (taxonomy, stats), the maintainer's admin endpoints (with
//! their helpers: holdout, moderation, the synonym/merge functions), the
//! background retention job, and the small shared helpers.
//!
//! The modules are wired in `lib.rs` (`pub mod pipeline`), the `routes()`
//! entries in `server.rs`, the `admin_authenticator` field on `AppState`,
//! and the retention start + SIGTERM clearing in `server::run()`.

pub mod admin;
pub mod holdout;
pub mod models;
pub mod moderation;
// The submodule (pipeline-key auth) has the same name as this directory
// module, which clippy's module-inception lint dislikes.
#[allow(clippy::module_inception)]
pub mod pipeline;
pub mod quarantine;
pub mod retention;
pub mod stats;
pub mod taxonomy;

pub use admin::{AdminAuthenticator, AdminSession, DbAdminAuthenticator, require_admin};
pub use models::purge_stale_training_source_pages;
pub use pipeline::authenticate_pipeline;
pub use retention::{IdleAccountDeleter, RetentionHandle, run_retention_once, start_retention_loop};
pub use stats::{DayCount, coarsen};
pub use taxonomy::{TaxonomyRow, VocabularyEntry, build_vocabulary};

use crate::errors::{ApiError, Body};
use crate::r2::{R2Client, R2Config};
use crate::server::{AppState, Request};
use hoie_database_client::DbError;
use hyper::Response;

/// A database failure is a 500, never a dropped connection (handlers
/// return responses, never errors).
pub fn db_error(error: DbError) -> ApiError {
    // A 500 with no log line is undebuggable in production.
    eprintln!("database error: {error:?}");
    ApiError::internal()
}

/// Error type for database transactions that may abort with a domain
/// `ApiError` in addition to a `DbError`.
pub(crate) enum TxError {
    Db(DbError),
    Api(ApiError),
}

impl From<DbError> for TxError {
    fn from(error: DbError) -> Self {
        TxError::Db(error)
    }
}

impl From<ApiError> for TxError {
    fn from(error: ApiError) -> Self {
        TxError::Api(error)
    }
}

impl From<TxError> for ApiError {
    fn from(error: TxError) -> Self {
        match error {
            TxError::Db(error) => db_error(error),
            TxError::Api(error) => error,
        }
    }
}

/// The R2 client for this request, built from the server config and the
/// shared HTTP client (which trusts the harness CA through `SSL_CERT_FILE`
/// and honours `HTTPS_PROXY`).
pub fn r2_client(state: &AppState) -> R2Client {
    R2Client::with_http_client(
        R2Config::new(
            state.config.r2.account_id.clone(),
            state.config.r2.access_key_id.clone(),
            state.config.r2.secret_access_key.clone(),
            state.config.r2.bucket.clone(),
        ),
        state.http_client.clone(),
    )
}

/// A JSON response with extra headers (ETag / Cache-Control). Header
/// names are static; values may be computed.
pub fn json_response_headers(
    status: http::StatusCode,
    value: serde_json::Value,
    headers: &[(&'static str, &str)],
) -> Response<Body> {
    let mut response = crate::errors::json_response(status, value);
    for (name, value) in headers {
        response.headers_mut().insert(
            http::header::HeaderName::from_static(name),
            http::header::HeaderValue::from_str(value)
                .expect("a header value from the handlers is valid"),
        );
    }
    response
}

/// `Cache-Control: no-store`, on every admin response.
pub const NO_STORE: (&str, &str) = ("cache-control", "no-store");

/// Whether `s` is a video id: 64-char lowercase hex.
pub fn is_video_id(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `String.prototype.length`: UTF-16 code units, not chars or bytes.
pub fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Whether `c` is whitespace to JavaScript's `String.prototype.trim`:
/// WhiteSpace plus LineTerminator (TAB, LF, VT, FF, CR, space, NBSP,
/// ZWNBSP U+FEFF, and the Unicode spaces). Rust's `str::trim` strips a
/// different set — it keeps U+FEFF and strips U+0085, which JS keeps —
/// so a string of only U+FEFF is empty to JS and non-empty to Rust.
pub fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{9}'..='\u{d}'
            | '\u{20}'
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    )
}

/// `String.prototype.trim`: strips JS whitespace from both ends.
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_whitespace)
}

/// A label name's comparison form (`normalizeName` in
/// `scripts/lib/labels.ts`): trimmed, runs of ASCII whitespace collapsed to
/// one space, lowercased. ASCII whitespace is space plus `\t \n \v \f \r`
/// only — a no-break space is part of the name.
pub fn normalize_name(name: &str) -> String {
    let is_ws = |c: char| matches!(c, ' ' | '\t' | '\n' | '\u{0b}' | '\u{0c}' | '\r');
    let trimmed = name.trim_matches(is_ws);
    let mut out = String::with_capacity(trimmed.len());
    let mut last_ws = false;
    for ch in trimmed.chars() {
        if is_ws(ch) {
            if !last_ws {
                out.push(' ');
            }
            last_ws = true;
        } else {
            out.push(ch);
            last_ws = false;
        }
    }
    out.to_lowercase()
}

/// One query parameter from the request's query string, percent-decoded.
pub fn query_param(request: &Request, name: &str) -> Option<String> {
    url::form_urlencoded::parse(request.query.as_bytes())
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

/// Runs a handler body that returns `Result<_, E>`, converting a failure
/// to its response — handlers never return an error. `E` is `ApiError` on
/// most handlers and `BodyError` on the ones that read a JSON body (a bare
/// 413 / 408 cannot be an `ApiError`); both convert into a response.
/// Route entries wrap their handler with this: `handler(|state, request|
/// async move { run_handler(handle_x(state, request)).await })`.
pub async fn run_handler<Fut, E>(future: Fut) -> Response<Body>
where
    Fut: std::future::Future<Output = Result<Response<Body>, E>>,
    E: Into<Response<Body>>,
{
    match future.await {
        Ok(response) => response,
        Err(error) => error.into(),
    }
}

#[cfg(test)]
pub use test_support::test_state;

#[cfg(test)]
mod test_support {
    use super::*;
    use crate::server::{JwksCache, RateLimits};
    use tokio::sync::RwLock;

    /// An `AppState` for unit tests: a pool that is never used (building it
    /// opens no connections) and the given pipeline key. Update this one
    /// builder when `AppState` gains a field instead of every test that
    /// builds a state.
    pub fn test_state(pipeline_key: &str) -> AppState {
        AppState {
            config: std::sync::Arc::new(crate::config::Config {
                port: 3000,
                database_url: "database://turnip:turnip@127.0.0.1:1".to_string(),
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
                pipeline_key: pipeline_key.to_string(),
                google_client_id: None,
                apple_web_client_id: None,
                admin_auth: None,
                trusted_proxies: vec![],
                current_disclosure_version: 3,
                ingest_interval_ms: 0,
                retention_interval_ms: 3_600_000,
                client_dir: None,
            }),
            pool: crate::db::create_pool("database://turnip:turnip@127.0.0.1:1").unwrap(),
            http_client: crate::server::build_http_client(),
            admin_http_client: crate::server::build_admin_http_client(),
            limits: RateLimits::new(vec![]),
            jwks_cache: RwLock::new(JwksCache::default()),
            notification_jwks_cache: RwLock::new(JwksCache::default()),
            google_jwks_cache: RwLock::new(JwksCache::default()),
            admin_authenticator: std::sync::Arc::new(
                crate::pipeline::admin::DbAdminAuthenticator,
            ),
        }
    }
}
