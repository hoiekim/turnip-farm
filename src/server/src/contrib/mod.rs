//! Contribution endpoints (`src/contrib/*`, `src/consent.ts`,
//! `src/labels.ts`, `src/reports.ts`, `src/export.ts`, `src/pipeline.ts`)
//! plus the ingest worker's HTTP-adjacent half. The modules mirror the
//! Bun sources file for file; this module holds what they share:
//!
//! - session auth (`authenticate_client`, a port of
//!   `src/auth/sessions.ts:authenticateClient` — the auth builder owns
//!   sign-in; these routes only verify the bearer session),
//! - the per-user rate-limit take and the consent gate,
//! - the pipeline service-key auth (`authenticate_pipeline`, a port of
//!   `src/pipeline.ts` — shared with the models/quarantine builder, which
//!   should import it from here rather than reimplementing it),
//! - the heavy-jobs semaphore (one export page or one source ingest at a
//!   time, `src/heavy-jobs.ts`) and the blob-verification slots
//!   (`src/contrib/clips.ts`, `src/slots.ts`),
//! - the lenient body parse the contribution entry points need
//!   (`readJsonObject` returns null for a non-object body, so the region
//!   gate answers 403 rather than the strict "body must be a JSON object"
//!   422 — see `parse_body_lenient`).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;

use chrono::{DateTime, SecondsFormat, Utc};
use http::StatusCode;
use hyper::Response;
use serde_json::{json, Value};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::db::DbPool;
use crate::errors::{empty, error_response_details, json_response, ApiError, Body, ErrorCode};
use crate::ingest::R2BlobStore;
use crate::pipeline::{checkout, db_error};
use crate::r2::{R2Client, R2Config};
use crate::server::{AppState, BodyError, Request};

pub mod clips;
pub mod consent;
pub mod labels;
pub mod region;
pub mod reports;
pub mod sources;
pub mod validate;

// ---------------------------------------------------------------------------
// Small shared helpers
// ---------------------------------------------------------------------------

/// Lowercase hex SHA-256 of a string's UTF-8 bytes
/// (`src/auth/tokens.ts:sha256Hex`).
pub fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    hex::encode(hasher.finalize())
}

/// RFC 3339 with milliseconds and `Z`, the way `Date.toISOString()`
/// writes it.
pub fn to_iso_ms(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn not_found() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "Not found")
}

pub fn invalid(message: impl Into<String>, details: Value) -> ApiError {
    ApiError::with_details(ErrorCode::ValidationError, message, details)
}

/// An empty-body response at `status` (204/202 answers).
pub fn empty_response(status: StatusCode) -> Response<Body> {
    let mut response = Response::new(empty());
    *response.status_mut() = status;
    response
}

/// A checked-out pool client; a checkout failure is a per-request 500,
/// never a startup failure. Routes through the pipeline's `checkout`,
/// so the failure is logged the way the pipeline routes log it.
pub async fn pool_client(state: &AppState) -> Result<deadpool_postgres::Client, ApiError> {
    checkout(&state.pool).await
}

/// Log an error that becomes a 500. The log line carries only the error
/// itself — never request data (§8) — the way the Bun server logs each
/// one (`src/app.ts` error handler) and the pipeline routes log theirs
/// (`crate::pipeline::db_error`).
pub fn log_internal(error: impl std::fmt::Debug) {
    eprintln!("internal error: {error:?}");
}

/// A 500 from an error that is not a database failure (an R2 error, a
/// value the database returned that cannot parse): log the error, then
/// the bare 500. Database failures go through `crate::pipeline::db_error`
/// instead, which logs them the same way.
pub fn internal(error: impl std::fmt::Debug) -> ApiError {
    log_internal(error);
    ApiError::internal()
}

pub fn pool(state: &AppState) -> &DbPool {
    &state.pool
}

/// Reads and parses a JSON object body of at most `max_bytes`, the way
/// `readJsonObject` in `src/contrib/validate.ts` does — except that a
/// body that is not a JSON object is `Ok(None)` here, not an error. The
/// read happens at the handler's read point, after authentication —
/// except on the contribution entry points (consent, sources), where the
/// region gate needs the body before auth, so those two read at most the
/// route cap first. The other callers (clips, labels) map a null body to
/// their own validation error, so only the over-cap case is an `Err`
/// (422 with `details.maxBytes`); a body that never arrives is the bare
/// 408. The bare 413 only fires on a 1 MiB route (past the cap there) or
/// on a declared `Content-Length` past 1 MiB, which the server answers
/// before reading; on a smaller route a body past the cap is the 422.
pub async fn parse_body_lenient(
    req: &mut Request,
    max_bytes: usize,
) -> Result<Option<Value>, BodyError> {
    let bytes = req
        .read_body(max_bytes)
        .await
        .map_err(|error| error.into_body_error(max_bytes))?;
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(map)) => Ok(Some(Value::Object(map))),
        _ => Ok(None),
    }
}

// ---------------------------------------------------------------------------
// Session auth (src/auth/sessions.ts:authenticateClient)
// ---------------------------------------------------------------------------

/// The bearer token of a request: `Authorization: Bearer <token>`, the
/// scheme matched case-insensitively, one or more spaces, a token with no
/// whitespace.
fn bearer_token(req: &Request) -> Option<String> {
    let raw = req.headers.get("authorization")?.to_str().ok()?.trim();
    let prefix = raw.get(..6)?;
    if !prefix.eq_ignore_ascii_case("bearer") || raw.as_bytes().get(6) != Some(&b' ') {
        return None;
    }
    let token = raw[7..].trim_start_matches(' ');
    if token.is_empty() || token.bytes().any(|b| (b as char).is_whitespace()) {
        return None;
    }
    Some(token.to_string())
}

/// A 401 always means "sign in again": `WWW-Authenticate: Bearer`.
fn unauthenticated(message: &str) -> Response<Body> {
    let mut response = error_response_details(ErrorCode::Unauthenticated, message, json!({}));
    response.headers_mut().insert(
        http::header::WWW_AUTHENTICATE,
        http::header::HeaderValue::from_static("Bearer"),
    );
    response
}

/// Authenticates a client request by its session token: returns the
/// caller's user ID, or the error response to send. A blocked account gets
/// 403 `ACCOUNT_BLOCKED`. The session slides its expiry at most once a
/// day and the account's activity is touched at most hourly, with the SQL
/// guards keeping concurrent requests from doing either twice.
pub async fn authenticate_client(
    state: &AppState,
    req: &Request,
) -> Result<String, Response<Body>> {
    let Some(token) = bearer_token(req) else {
        return Err(unauthenticated("Missing session token"));
    };
    let client = match pool_client(state).await {
        Ok(client) => client,
        Err(error) => return Err(error.into_response()),
    };
    let row = client
        .query_opt(
            "SELECT s.id::text AS session_id, s.user_id, \
             (now() - s.last_used_at > interval '1 day') AS slide, \
             (now() - u.last_active_at > interval '1 hour') AS touch, \
             u.is_blocked \
             FROM sessions s JOIN users u ON u.id = s.user_id \
             WHERE s.token_hash = $1 AND s.expires_at > now()",
            &[&sha256_hex(&token)],
        )
        .await
        .map_err(db_error)?;
    let Some(row) = row else {
        return Err(unauthenticated("Invalid or expired session"));
    };
    let user_id: String = row.get("user_id");
    if row.get::<_, bool>("is_blocked") {
        return Err(ApiError::new(ErrorCode::AccountBlocked, "Account blocked").into_response());
    }
    if row.get::<_, bool>("slide") {
        let session_id: String = row.get("session_id");
        // Sessions are UUIDs; bind the parsed value (a &str cannot bind
        // to a uuid parameter, even with with-uuid-1).
        let Ok(session_uuid) = uuid::Uuid::parse_str(&session_id) else {
            return Err(internal("session id in the database is not a UUID").into_response());
        };
        if let Err(error) = client
            .execute(
                "UPDATE sessions SET last_used_at = now(), expires_at = now() + interval '90 days' \
                 WHERE id = $1::uuid AND last_used_at < now() - interval '1 day'",
                &[&session_uuid],
            )
            .await
        {
            return Err(db_error(error).into_response());
        }
    }
    if row.get::<_, bool>("touch") {
        if let Err(error) = client
            .execute(
                "UPDATE users SET last_active_at = now() \
                 WHERE id = $1 AND last_active_at < now() - interval '1 hour'",
                &[&user_id],
            )
            .await
        {
            return Err(db_error(error).into_response());
        }
    }
    Ok(user_id)
}

// ---------------------------------------------------------------------------
// Consent gate (src/consent.ts:requireConsent)
// ---------------------------------------------------------------------------

/// `403 CONSENT_REQUIRED` unless the account agreed to the current
/// disclosure version or a later one, else `Ok(())`.
pub async fn require_consent(state: &AppState, user_id: &str) -> Result<(), Response<Body>> {
    let client = match pool_client(state).await {
        Ok(client) => client,
        Err(error) => return Err(error.into_response()),
    };
    let found = client
        .query_opt(
            "SELECT 1 FROM consents WHERE user_id = $1 AND disclosure_version >= $2 LIMIT 1",
            &[&user_id, &(state.config.current_disclosure_version as i32)],
        )
        .await
        .map_err(db_error)?;
    if found.is_some() {
        return Ok(());
    }
    Err(ApiError::with_details(
        ErrorCode::ConsentRequired,
        "Agree to the current contribution disclosure first",
        json!({ "disclosure_version": state.config.current_disclosure_version }),
    )
    .into_response())
}

// ---------------------------------------------------------------------------
// Per-user rate limit (§7.2)
// ---------------------------------------------------------------------------

/// Takes one token from the per-user bucket (60/min, shared across the
/// contribution POSTs and `POST /api/reports`). `Some(response)` is the
/// 429 to send, with `Retry-After`.
pub fn take_user_rate_limit(state: &AppState, user_id: &str) -> Option<Response<Body>> {
    if state.limits.user.take(user_id) {
        return None;
    }
    Some(ApiError::rate_limited(state.limits.user.retry_after_secs(user_id)).into_response())
}

// ---------------------------------------------------------------------------
// Pipeline service-key auth (src/pipeline.ts)
// ---------------------------------------------------------------------------

/// `None` when the request may proceed. A 401 here means "fix the
/// pipeline key", never "sign in again" — this surface has no users.
/// The single implementation lives in `crate::pipeline::pipeline`;
/// this re-export keeps `crate::contrib::authenticate_pipeline` working
/// for the labels export without a second copy.
pub use crate::pipeline::authenticate_pipeline;

// ---------------------------------------------------------------------------
// R2 clients (share the foundation's HTTP client: proxy + harness CA)
// ---------------------------------------------------------------------------

pub fn r2_config(state: &AppState) -> R2Config {
    R2Config::new(
        state.config.r2.account_id.clone(),
        state.config.r2.access_key_id.clone(),
        state.config.r2.secret_access_key.clone(),
        state.config.r2.bucket.clone(),
    )
}

/// The contribution-endpoint R2 client (presigned URLs, blob fetch/delete).
pub fn r2_client(state: &AppState) -> R2Client {
    R2Client::with_http_client(r2_config(state), state.http_client.clone())
}

/// The ingest store (header-signed requests, staging prefix).
pub fn r2_blob_store(state: &AppState) -> R2BlobStore {
    R2BlobStore::with_http_client(r2_config(state), state.http_client.clone())
}

// ---------------------------------------------------------------------------
// Heavy jobs (src/heavy-jobs.ts) — one export page or one source ingest
// ---------------------------------------------------------------------------

static HEAVY_JOBS: OnceLock<std::sync::Arc<Semaphore>> = OnceLock::new();

/// The single heavy-job permit, shared by the export and the ingest
/// worker (and, by the same import, the models/quarantine builder's
/// heavy paths). The machine-driven jobs each hold tens of MiB at their
/// caps; they take turns, so their peaks never add up.
pub fn heavy_jobs() -> &'static std::sync::Arc<Semaphore> {
    HEAVY_JOBS.get_or_init(|| std::sync::Arc::new(Semaphore::new(1)))
}

// ---------------------------------------------------------------------------
// Blob-verification slots (src/contrib/clips.ts, src/slots.ts)
// ---------------------------------------------------------------------------

/// Source blobs verified at once across all submissions; the rest wait.
pub const BLOB_VERIFICATION_CONCURRENT: usize = 2;
/// Verifications that may wait for a slot; past that a submission answers
/// 429. Bounding the shared wait, rather than the sources in one batch,
/// bounds what any one contributor can make everyone else wait.
pub const BLOB_VERIFICATION_QUEUED: usize = 8;
/// Eight cap-size verifications took 2.8 s through the two slots at the
/// deployment's CPU share, so a full queue drains in about 4 s.
pub const BLOB_VERIFICATION_RETRY_AFTER_S: u64 = 5;

struct BlobSlots {
    permits: std::sync::Arc<Semaphore>,
    waiting: AtomicUsize,
}

static BLOB_SLOTS: OnceLock<BlobSlots> = OnceLock::new();

fn blob_slots() -> &'static BlobSlots {
    BLOB_SLOTS.get_or_init(|| BlobSlots {
        permits: std::sync::Arc::new(Semaphore::new(BLOB_VERIFICATION_CONCURRENT)),
        waiting: AtomicUsize::new(0),
    })
}

/// A held blob-verification slot; dropping it frees the slot.
pub struct BlobSlotGuard {
    _permit: OwnedSemaphorePermit,
}

/// A held place in the blob-verification wait list; dropping it gives the
/// place back. The wait runs behind an `.await`, so a disconnected client
/// can drop this future mid-wait — the decrement must happen on drop, not
/// after the wait returns, or the counter would leak and the queue would
/// shrink by one slot per cancelled wait.
struct WaitingGuard {
    slots: &'static BlobSlots,
}

impl Drop for WaitingGuard {
    fn drop(&mut self) {
        self.slots.waiting.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Takes a blob-verification slot, in arrival order, waiting behind at
/// most `BLOB_VERIFICATION_QUEUED` others. `Err(())` when every slot is
/// taken and the wait list is full — the caller answers 429 with
/// `Retry-After: BLOB_VERIFICATION_RETRY_AFTER_S`.
pub async fn take_blob_verification_slot() -> Result<BlobSlotGuard, ()> {
    let slots = blob_slots();
    if let Ok(permit) = std::sync::Arc::clone(&slots.permits).try_acquire_owned() {
        return Ok(BlobSlotGuard { _permit: permit });
    }
    if slots.waiting.fetch_add(1, Ordering::SeqCst) >= BLOB_VERIFICATION_QUEUED {
        slots.waiting.fetch_sub(1, Ordering::SeqCst);
        return Err(());
    }
    let _waiting = WaitingGuard { slots };
    let acquired = std::sync::Arc::clone(&slots.permits).acquire_owned().await;
    match acquired {
        Ok(permit) => Ok(BlobSlotGuard { _permit: permit }),
        // The semaphore only closes at shutdown, when no request is served.
        Err(_) => Err(()),
    }
}

/// Convenience: a 200 JSON response.
pub fn json_ok(value: Value) -> Response<Body> {
    json_response(StatusCode::OK, value)
}
