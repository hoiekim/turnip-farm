//! The maintainer's admin endpoints (`src/admin.ts`, BACKEND_DESIGN.md §7.1
//! "Admin", §7.3): browse ingested sources, play one's pose blob, and set
//! or clear the curated-holdout flag (§1.2.28); list synonym candidates and
//! merge two tricks (§1.2.29). They back the /admin pages of the web client
//! and need an admin session, from a sign-in through the auth service
//! (`src/auth/admin.ts`). With admin sign-in not configured, every route
//! here answers 404, as if it did not exist.
//!
//! Nothing here returns an account id, an account hash or anything from
//! source_attribution.
//!
//! ## The admin-session seam
//!
//! The session lookup + recheck/refresh logic lives in `auth::admin`
//! (a port of `src/auth/admin.ts`); this module calls into it through
//! `AppState.admin_authenticator`, an `AdminAuthenticator` implemented
//! by `AuthAdminAuthenticator` in `auth::admin` with Bun
//! `authenticateAdmin` semantics. `DbAdminAuthenticator` — the
//! database-only half of `authenticateAdmin` — is the fallback it
//! ships: it is exact for every session whose recheck is not due
//! (the fast path), and on a due recheck behaves as if the auth service
//! were unreachable (a fresh last check passes the session through, a stale
//! one is 503 `AUTH_UNAVAILABLE`), which is Bun's `Unavailable` branch.
//! `require_admin` is the one entry point the handlers use.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;

use base64::Engine;
use bytes::Bytes;
use futures::StreamExt;
use http_body_util::{BodyExt, StreamBody};
use hyper::body::Frame;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use deadpool_postgres::GenericClient;

use crate::contrib::{internal, log_internal};
use crate::db::DbPool;
use crate::errors::{ApiError, Body, ErrorCode};
use crate::pipeline::{
    checkout, db_error, is_video_id, json_response_headers, normalize_name, r2_client,
    run_handler,
};
use crate::r2::{MAX_CANONICAL_BLOB_BYTES, R2Error};
use crate::server::{AppState, BodyError, Request, body_cap_for, read_json_body};
use hyper::Response;

/// Page size of `GET /api/admin/sources`; tests lower it to cross pages cheaply.
pub const ADMIN_PAGE_LIMIT: i64 = 50;

/// Most pairs `GET /api/admin/synonyms` returns, those most accounts sent (§7.3).
pub const ADMIN_SYNONYM_LIMIT: i64 = 100;

/// The cookie holding an admin session's token; `__Host-` keeps sibling hosts from setting it.
pub const ADMIN_COOKIE: &str = "__Host-turnip-admin";

/// The role on the farm's service that opens the admin endpoints.
pub const ADMIN_ROLE: &str = "admin";

/// Longest candidate name, in characters after trimming (`MAX_CANDIDATE_LENGTH` in `src/labels.ts`).
pub const MAX_CANDIDATE_LENGTH: usize = 64;

// ---------------------------------------------------------------------------
// The admin-session seam
// ---------------------------------------------------------------------------

/// An authenticated admin session: the row `authenticateAdmin` returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminSession {
    pub id: String,
    pub username: String,
    pub role: String,
}

/// The admin-session lookup the auth builder owns (`authenticateAdmin` in
/// `src/auth/admin.ts`): 404 when sign-in isn't configured, 401 without a
/// live admin session, 403 for a write from another origin, 503 when auth
/// has been unreachable for longer than the re-check window allows.
pub trait AdminAuthenticator: Send + Sync {
    fn authenticate_admin<'a>(
        &'a self,
        state: &'a AppState,
        request: &'a Request,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<AdminSession, Response<Body>>> + Send + 'a>>;
}

/// The admin session a request carries, or the response refusing it.
/// Delegates to `AppState.admin_authenticator` when the auth builder has
/// wired its implementation; otherwise `DbAdminAuthenticator` answers
/// (see the module docs).
pub async fn require_admin(
    state: &AppState,
    request: &Request,
) -> Result<AdminSession, Response<Body>> {
    state
        .admin_authenticator
        .authenticate_admin(state, request)
        .await
}

/// The database-only half of `authenticateAdmin`: the cookie, the session
/// row, the role check, and the recheck-due branches that need no auth
/// service. The refresh itself belongs to the auth builder; on a due
/// recheck this answers as if the auth service were unreachable (see the
/// module docs). The auth builder may reuse this for its fast path and add
/// only the refresh attempt.
pub struct DbAdminAuthenticator;

impl DbAdminAuthenticator {
    fn unauthenticated() -> Response<Body> {
        let mut response = ApiError::new(ErrorCode::Unauthenticated, "Sign in at /auth/login")
            .into_response();
        response.headers_mut().insert(
            http::header::CACHE_CONTROL,
            http::header::HeaderValue::from_static("no-store"),
        );
        response
    }

    fn not_found() -> Response<Body> {
        ApiError::new(ErrorCode::NotFound, "Not found").into_response()
    }
}

fn read_cookie(request: &Request, name: &str) -> Option<String> {
    let cookies = request.headers.get("cookie")?.to_str().ok()?;
    for part in cookies.split(';') {
        let eq = part.find('=')?;
        if part[..eq].trim() == name {
            return Some(part[eq + 1..].trim().to_string());
        }
    }
    None
}

/// The farm's public origin, from `AUTH_REDIRECT_URI` — writes must come
/// from it (`isSameOrigin` in `src/auth/admin.ts`).
fn farm_origin(redirect_uri: &str) -> Option<String> {
    let url = url::Url::parse(redirect_uri).ok()?;
    Some(url[..url::Position::BeforePath].to_string())
}

fn is_valid_session_token(token: &str) -> bool {
    token.len() == 43
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl AdminAuthenticator for DbAdminAuthenticator {
    fn authenticate_admin<'a>(
        &'a self,
        state: &'a AppState,
        request: &'a Request,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<AdminSession, Response<Body>>> + Send + 'a>>
    {
        Box::pin(async move {
            let Some(auth) = &state.config.admin_auth else {
                return Err(Self::not_found());
            };
            if request.method != http::Method::GET
                && request.method != http::Method::HEAD
                && request
                    .headers
                    .get("origin")
                    .and_then(|value| value.to_str().ok())
                    != farm_origin(&auth.redirect_uri).as_deref()
            {
                return Err(ApiError::new(
                    ErrorCode::Forbidden,
                    "Admin writes must come from the farm's own pages",
                )
                .into_response());
            }
            let token = read_cookie(request, ADMIN_COOKIE);
            let Some(token) = token.filter(|token| is_valid_session_token(token)) else {
                return Err(Self::unauthenticated());
            };
            let token_hash = hex::encode(Sha256::digest(token.as_bytes()));
            let client = match checkout(&state.pool).await {
                Ok(client) => client,
                Err(error) => return Err(error.into_response()),
            };
            let row = match client
                .query_opt(
                    "SELECT id::text AS id, username, role, refresh_token, \
                            recheck_at <= now() AS due, \
                            verified_at > now() - interval '1 hour' AS fresh \
                     FROM admin_sessions \
                     WHERE token_hash = $1 AND expires_at > now()",
                    &[&token_hash],
                )
                .await
            {
                Ok(row) => row,
                Err(error) => return Err(db_error(error).into_response()),
            };
            let Some(row) = row else {
                return Err(Self::unauthenticated());
            };
            let session = AdminSession {
                id: row.get("id"),
                username: row.get("username"),
                role: row.get("role"),
            };
            let due: bool = row.get("due");
            let fresh: bool = row.get("fresh");
            if !due {
                return if session.role == ADMIN_ROLE {
                    Ok(session)
                } else {
                    Err(Self::unauthenticated())
                };
            }
            // The access token this session was issued with has expired.
            // No refresher is wired here, so this answers as if the auth
            // service were unreachable (Bun's `Unavailable` branch).
            let refresh_token: Option<String> = row.get("refresh_token");
            if refresh_token.is_none() {
                let _ = client
                    .execute(
                        "DELETE FROM admin_sessions WHERE token_hash = $1",
                        &[&token_hash],
                    )
                    .await;
                return Err(Self::unauthenticated());
            }
            if fresh && session.role == ADMIN_ROLE {
                Ok(session)
            } else {
                Err(ApiError::new(
                    ErrorCode::AuthUnavailable,
                    "The sign-in service is unreachable; retry later",
                )
                .into_response())
            }
        })
    }
}

// ---------------------------------------------------------------------------
// GET /api/admin/sources
// ---------------------------------------------------------------------------

struct Cursor {
    created_at: String, // created_at as Postgres formats it, microseconds included
    id: String,
}

fn encode_cursor(cursor: &Cursor) -> String {
    let json = serde_json::to_string(&[&cursor.created_at, &cursor.id])
        .expect("a cursor serializes");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json.as_bytes())
}

fn decode_cursor(raw: &str) -> Option<Cursor> {
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let decoded = engine
        .decode(raw)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(raw))
        .ok()?;
    let parsed: serde_json::Value = serde_json::from_slice(&decoded).ok()?;
    let pair = parsed.as_array()?;
    if pair.len() != 2 {
        return None;
    }
    let created_at = pair[0].as_str()?;
    let id = pair[1].as_str()?;
    // ^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{6}Z$
    let bytes = created_at.as_bytes();
    if bytes.len() != 27
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
        || bytes[19] != b'.'
        || bytes[26] != b'Z'
        || !bytes
            .iter()
            .enumerate()
            .filter(|(i, _)| ![4, 7, 10, 13, 16, 19, 26].contains(i))
            .all(|(_, b)| b.is_ascii_digit())
    {
        return None;
    }
    if !is_video_id(id) {
        return None;
    }
    Some(Cursor {
        created_at: created_at.to_string(),
        id: id.to_string(),
    })
}

// The first page's upper bound: every row sorts before it, so one query
// shape serves every page.
fn first_page_cursor() -> Cursor {
    Cursor {
        created_at: "infinity".to_string(),
        id: String::new(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AdminClip {
    id: String,
    start_frame: i32,
    end_frame: i32,
    names: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct AdminSource {
    id: String,
    created_at: String,
    ingested_at: Option<String>,
    frame_count: i32,
    sample_rate: serde_json::Value,
    ingested: bool,
    holdout: bool,
    quarantined: bool,
    clips: Vec<AdminClip>,
}

/// `GET /api/admin/sources?holdout=all|true|false&cursor=<opaque>`
/// Newest first, keyset-paged on (created_at, id): sources registered in
/// one transaction share created_at, so id breaks the tie.
pub async fn handle_list_admin_sources(
    state: Arc<AppState>,
    request: Request,
) -> Response<Body> {
    if let Err(response) = require_admin(&state, &request).await {
        return response;
    }
    run_handler(list_admin_sources(state, request)).await
}

async fn list_admin_sources(
    state: Arc<AppState>,
    request: Request,
) -> Result<Response<Body>, ApiError> {
    let filter = crate::pipeline::query_param(&request, "holdout").unwrap_or_else(|| "all".to_string());
    if filter != "all" && filter != "true" && filter != "false" {
        return Err(ApiError::with_details(
            ErrorCode::ValidationError,
            "holdout must be all, true or false",
            serde_json::json!({ "field": "holdout" }),
        ));
    }
    let mut cursor = first_page_cursor();
    if let Some(raw) = crate::pipeline::query_param(&request, "cursor") {
        cursor = decode_cursor(&raw).ok_or_else(|| {
            ApiError::with_details(
                ErrorCode::ValidationError,
                "cursor must be a next_cursor from a previous page",
                serde_json::json!({ "field": "cursor" }),
            )
        })?;
    }
    let holdout: Option<bool> = match filter.as_str() {
        "all" => None,
        "true" => Some(true),
        _ => Some(false),
    };
    let limit = ADMIN_PAGE_LIMIT;

    let client = checkout(&state.pool).await?;
    // Clip names are the clip's distinct label names; the clips array is
    // ordered by window so the player can list them in playback order.
    let rows = client
        .query(
            "SELECT s.id, \
                    to_char(s.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') AS created_at_iso, \
                    to_char(s.ingested_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') AS ingested_at_iso, \
                    s.frame_count, \
                    s.sample_rate, \
                    s.sha256 IS NOT NULL AS ingested, \
                    s.holdout, \
                    EXISTS (SELECT 1 FROM data_quarantine q \
                            WHERE q.source_id = s.id AND q.resolved_at IS NULL) AS quarantined, \
                    COALESCE(( \
                      SELECT json_agg(json_build_object( \
                               'id', c.id, \
                               'start_frame', c.start_frame, \
                               'end_frame', c.end_frame, \
                               'names', COALESCE((SELECT json_agg(DISTINCT l.trick_name ORDER BY l.trick_name) \
                                                  FROM labels l WHERE l.clip_id = c.id), '[]'::json)) \
                             ORDER BY c.start_frame, c.end_frame, c.id)::text \
                      FROM clips c WHERE c.source_id = s.id), '[]') AS clips_json \
             FROM sources s \
             WHERE ($1::boolean IS NULL OR s.holdout = $1::boolean) \
               AND (s.created_at, s.id) < ($2::text::timestamptz, $3::char(64)) \
             ORDER BY s.created_at DESC, s.id DESC \
             LIMIT $4",
            // The cursor timestamp binds as text and is cast in SQL: a
            // String does not encode as timestamptz even through a bare
            // ::timestamptz cast, and the first page's "infinity" casts to
            // Postgres' infinite timestamp, which sorts after every row.
            &[&holdout, &cursor.created_at, &cursor.id, &(limit + 1)],
        )
        .await
        .map_err(db_error)?;
    let page = rows.iter().take(limit as usize);
    let mut sources: Vec<AdminSource> = Vec::new();
    for row in page {
        let clips_json: String = row.get("clips_json");
        let clips: Vec<AdminClip> =
            serde_json::from_str(&clips_json).map_err(internal)?;
        let sample_rate: f32 = row.get("sample_rate");
        sources.push(AdminSource {
            id: row.get("id"),
            created_at: row.get("created_at_iso"),
            ingested_at: row.get("ingested_at_iso"),
            frame_count: row.get("frame_count"),
            sample_rate: if sample_rate.fract() == 0.0 {
                serde_json::json!(sample_rate as i64)
            } else {
                serde_json::json!(sample_rate)
            },
            ingested: row.get("ingested"),
            holdout: row.get("holdout"),
            quarantined: row.get("quarantined"),
            clips,
        });
    }
    let next_cursor = if rows.len() as i64 > limit {
        sources.last().map(|last| {
            encode_cursor(&Cursor {
                created_at: last.created_at.clone(),
                id: last.id.clone(),
            })
        })
    } else {
        None
    };
    Ok(json_response_headers(
        http::StatusCode::OK,
        serde_json::json!({ "sources": sources, "next_cursor": next_cursor }),
        &[crate::pipeline::NO_STORE],
    ))
}

// ---------------------------------------------------------------------------
// PUT / DELETE /api/admin/sources/:id/holdout
// ---------------------------------------------------------------------------

/// PUT (holdout = true) or DELETE (holdout = false)
/// `/api/admin/sources/:id/holdout`. The same write as
/// `bun run sources:holdout`, updated_at included, so the change reaches
/// the export cursor (§1.2.28).
pub async fn handle_set_admin_holdout(
    state: Arc<AppState>,
    request: Request,
    holdout: bool,
) -> Response<Body> {
    if let Err(response) = require_admin(&state, &request).await {
        return response;
    }
    run_handler(set_admin_holdout(state, request, holdout)).await
}

async fn set_admin_holdout(
    state: Arc<AppState>,
    request: Request,
    holdout: bool,
) -> Result<Response<Body>, ApiError> {
    let source_id = request.params.get("id").cloned().unwrap_or_default();
    if !is_video_id(&source_id) {
        return Err(ApiError::new(ErrorCode::NotFound, "Not found"));
    }
    let result = crate::pipeline::holdout::set_holdout(&state.pool, &source_id, holdout).await?;
    if result == crate::pipeline::holdout::HoldoutOutcome::Unknown {
        return Err(ApiError::new(ErrorCode::NotFound, "Not found"));
    }
    Ok(json_response_headers(
        http::StatusCode::OK,
        serde_json::json!({
            "source_id": source_id,
            "holdout": holdout,
            "changed": result == crate::pipeline::holdout::HoldoutOutcome::Changed,
        }),
        &[crate::pipeline::NO_STORE],
    ))
}

// ---------------------------------------------------------------------------
// GET /api/admin/sources/:id/pose
// ---------------------------------------------------------------------------

/// `GET /api/admin/sources/:id/pose` — the canonical .tkp1.gz bytes,
/// streamed through the farm rather than presigned: a browser fetch of a
/// presigned R2 URL needs a CORS rule on the bucket, which the app's
/// downloads do not.
///
/// The foundation's response body type cannot carry a stream error
/// (`UnsyncBoxBody<Bytes, Infallible>`), so the blob is collected up to the
/// 64 MiB cap first and then sent. The pinned behaviour is preserved
/// exactly: a blob that streams past the cap answers 200 and its body read
/// fails after at most one chunk past the cap — here by declaring a
/// Content-Length one byte past the collected bytes, so the connection
/// aborts once they are read. The buffer is bounded by the cap on an
/// admin-only endpoint.
pub async fn handle_get_admin_source_pose(
    state: Arc<AppState>,
    request: Request,
) -> Response<Body> {
    if let Err(response) = require_admin(&state, &request).await {
        return response;
    }
    run_handler(get_admin_source_pose(state, request)).await
}

async fn get_admin_source_pose(
    state: Arc<AppState>,
    request: Request,
) -> Result<Response<Body>, ApiError> {
    let source_id = request.params.get("id").cloned().unwrap_or_default();
    if !is_video_id(&source_id) {
        return Err(ApiError::new(ErrorCode::NotFound, "Not found"));
    }
    let client = checkout(&state.pool).await?;
    let source = client
        .query_opt(
            "SELECT r2_key, sha256 FROM sources WHERE id = $1",
            &[&source_id],
        )
        .await
        .map_err(db_error)?;
    let Some(source) = source else {
        return Err(ApiError::new(ErrorCode::NotFound, "Not found"));
    };
    let sha256: Option<String> = source.get("sha256");
    if sha256.is_none() {
        return Err(ApiError::new(
            ErrorCode::BlobMissing,
            "The pose blob is not ingested yet",
        ));
    }
    let r2_key: String = source.get("r2_key");
    let stream = match r2_client(&state)
        .get_stream(&r2_key, Some(MAX_CANONICAL_BLOB_BYTES))
        .await
    {
        Ok(stream) => stream,
        Err(R2Error::BlobTooLarge(_)) => {
            return Err(ApiError::new(
                ErrorCode::BlobTooLarge,
                format!("The pose blob exceeds {MAX_CANONICAL_BLOB_BYTES} bytes"),
            ));
        }
        Err(error) => return Err(internal(error)),
    };
    let Some(mut stream) = stream else {
        return Err(ApiError::new(
            ErrorCode::BlobMissing,
            "The pose blob is not in storage",
        ));
    };
    // The response pulls from R2 as the browser reads. A body over the cap
    // that didn't declare its length errors mid-stream, cutting the response short.
    let mut bytes: Vec<u8> = Vec::new();
    let mut truncated = false;
    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(chunk) => bytes.extend_from_slice(&chunk),
            Err(error) => {
                // No 500 here — the body ends early and the connection
                // aborts — but the failure is still logged, or a storage
                // outage behind a truncated download is undebuggable.
                log_internal(error);
                truncated = true;
                break;
            }
        }
    }
    // One byte past what was read: the body ends early, the connection
    // aborts, and the reader's next read fails.
    let content_length = truncated.then(|| bytes.len() + 1);
    let mut response = Response::new(
        StreamBody::new(futures::stream::iter(vec![Ok::<Frame<Bytes>, std::convert::Infallible>(
            Frame::data(Bytes::from(bytes)),
        )]))
        .boxed_unsync(),
    );
    *response.status_mut() = http::StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        http::header::CACHE_CONTROL,
        http::header::HeaderValue::from_static("no-store"),
    );
    headers.insert(
        http::header::CONTENT_TYPE,
        http::header::HeaderValue::from_static("application/gzip"),
    );
    headers.insert(
        "x-content-type-options",
        http::header::HeaderValue::from_static("nosniff"),
    );
    if let Some(content_length) = content_length {
        headers.insert(
            http::header::CONTENT_LENGTH,
            http::header::HeaderValue::from_str(&content_length.to_string())
                .expect("a byte count is a valid header value"),
        );
    }
    Ok(response)
}

// ---------------------------------------------------------------------------
// GET /api/admin/synonyms + POST /api/admin/merges (src/labels.ts)
// ---------------------------------------------------------------------------

/// A raw name and the canonical it resolves to now, both as stored.
#[derive(Debug, Clone)]
struct Mapping {
    raw: String,
    canonical: String,
}

/// The vocabulary as it stands, resolved as the export resolves a label
/// name (§6, `src/export.ts`): each normalized raw through its
/// greatest-version mapping (§3 "renames resolve forward"), and each
/// normalized canonical at any version that no raw spells, mapped to
/// itself, as the export's fallback reaches it. One entry per normalized
/// name, so `resolver` matches `COALESCE(raw_map, canonical_map)`.
async fn current_mappings<C: GenericClient>(client: &C) -> Result<Vec<Mapping>, ApiError> {
    let rows = client
        .query(
            "SELECT raw, canonical FROM label_taxonomy ORDER BY taxonomy_version DESC, raw",
            &[],
        )
        .await
        .map_err(db_error)?;
    let mut by_raw: Vec<Mapping> = Vec::new();
    let mut by_raw_keys: Vec<String> = Vec::new();
    let mut canonicals: Vec<(String, String)> = Vec::new();
    for row in &rows {
        let raw: String = row.get("raw");
        let canonical: String = row.get("canonical");
        let raw_key = normalize_name(&raw);
        if !by_raw_keys.contains(&raw_key) {
            by_raw_keys.push(raw_key);
            by_raw.push(Mapping {
                raw: raw.clone(),
                canonical: canonical.clone(),
            });
        }
        let canonical_key = normalize_name(&canonical);
        if !canonicals.iter().any(|(key, _)| *key == canonical_key) {
            canonicals.push((canonical_key, canonical));
        }
    }
    let mut mappings = by_raw;
    for (key, canonical) in canonicals {
        if !by_raw_keys.contains(&key) {
            mappings.push(Mapping {
                raw: canonical.clone(),
                canonical,
            });
        }
    }
    Ok(mappings)
}

/// Normalized name → the normalized canonical it resolves to now.
fn resolver(mappings: &[Mapping]) -> HashMap<String, String> {
    mappings
        .iter()
        .map(|mapping| {
            (
                normalize_name(&mapping.raw),
                normalize_name(&mapping.canonical),
            )
        })
        .collect()
}

/// One open synonym candidate (§1.2.29).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SynonymCandidate {
    pub name: String,
    pub same_as: String,
    pub accounts: i32,
    /// The canonical each name resolves to now, or null for a name the vocabulary lacks.
    pub name_canonical: Option<String>,
    pub same_as_canonical: Option<String>,
    pub first_submitted_at: String,
}

/// The open synonym candidates (§1.2.29): one per ordered pair,
/// case-insensitively, that at least `min` distinct accounts sent, the
/// pairs most accounts sent first, ties in name order. At most `limit` of
/// them when one is given (null: all). Counts only, never an account hash.
pub async fn list_synonym_candidates(
    pool: &DbPool,
    min: i64,
    limit: Option<i64>,
) -> Result<Vec<SynonymCandidate>, ApiError> {
    let client = checkout(pool).await?;
    // LIMIT NULL is no limit.
    let rows = client
        .query(
            "SELECT min(name) AS name, min(same_as) AS same_as, count(DISTINCT account_hash)::int AS accounts, \
                    to_char(min(submitted_at) AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') AS first_submitted_at \
             FROM synonym_candidates \
             GROUP BY lower(name), lower(same_as) \
             HAVING count(DISTINCT account_hash) >= $1 \
             ORDER BY accounts DESC, lower(name), lower(same_as) \
             LIMIT $2",
            &[&min, &limit],
        )
        .await
        .map_err(db_error)?;
    let mappings = current_mappings(&client).await?;
    let resolve = resolver(&mappings);
    let spelled: HashMap<String, String> = mappings
        .iter()
        .map(|mapping| {
            (
                normalize_name(&mapping.canonical),
                mapping.canonical.clone(),
            )
        })
        .collect();
    let canonical = |name: &str| -> Option<String> {
        let key = resolve.get(&normalize_name(name))?;
        Some(spelled.get(key).cloned().unwrap_or_else(|| key.clone()))
    };
    Ok(rows
        .iter()
        .map(|row| {
            let name: String = row.get("name");
            let same_as: String = row.get("same_as");
            SynonymCandidate {
                name_canonical: canonical(&name),
                same_as_canonical: canonical(&same_as),
                name,
                same_as,
                accounts: row.get("accounts"),
                first_submitted_at: row.get("first_submitted_at"),
            }
        })
        .collect())
}

/// `GET /api/admin/synonyms?min=N` — what `bun run labels:synonyms` lists,
/// with each name's current canonical, for the synonyms page (§1.2.29):
/// at most ADMIN_SYNONYM_LIMIT pairs, `truncated` when more meet `min`.
pub async fn handle_list_admin_synonyms(
    state: Arc<AppState>,
    request: Request,
) -> Response<Body> {
    if let Err(response) = require_admin(&state, &request).await {
        return response;
    }
    run_handler(list_admin_synonyms(state, request)).await
}

async fn list_admin_synonyms(
    state: Arc<AppState>,
    request: Request,
) -> Result<Response<Body>, ApiError> {
    let raw = crate::pipeline::query_param(&request, "min");
    if let Some(raw) = &raw {
        let valid = !raw.is_empty()
            && raw.len() <= 6
            && raw.bytes().all(|b| b.is_ascii_digit())
            && !raw.starts_with('0');
        if !valid {
            return Err(ApiError::with_details(
                ErrorCode::ValidationError,
                "min must be a whole number from 1",
                serde_json::json!({ "field": "min" }),
            ));
        }
    }
    let min: i64 = raw
        .as_deref()
        .and_then(|raw| raw.parse().ok())
        .unwrap_or(1);
    let limit = ADMIN_SYNONYM_LIMIT;
    let rows = list_synonym_candidates(&state.pool, min, Some(limit + 1)).await?;
    let truncated = rows.len() as i64 > limit;
    let synonyms: Vec<SynonymCandidate> = rows.into_iter().take(limit as usize).collect();
    Ok(json_response_headers(
        http::StatusCode::OK,
        serde_json::json!({ "synonyms": synonyms, "truncated": truncated }),
        &[crate::pipeline::NO_STORE],
    ))
}

/// The two names a merge takes, normalized (§1.2.25), or `None` when either
/// is blank or over MAX_CANDIDATE_LENGTH, or the two are the same name.
pub fn read_merge_names(
    name: Option<&serde_json::Value>,
    same_as: Option<&serde_json::Value>,
) -> Option<(String, String)> {
    let name = name?.as_str()?;
    let same_as = same_as?.as_str()?;
    let name = normalize_name(name);
    let into = normalize_name(same_as);
    if name.is_empty()
        || into.is_empty()
        || name == into
        || name.len() > MAX_CANDIDATE_LENGTH
        || into.len() > MAX_CANDIDATE_LENGTH
    {
        return None;
    }
    Some((name, into))
}

/// What a merge did: nothing when the two names were already one trick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    AlreadyOne { name: String, canonical: String },
    Merged {
        name: String,
        canonical: String,
        taxonomy_version: i32,
        remapped: usize,
        synonyms_dropped: usize,
        candidates_dropped: usize,
    },
}

/// Makes the trick `name` names part of the trick `into` names, at a new
/// taxonomy version (§1.2.29). Every raw that resolves to `name`'s canonical
/// (the canonical itself included) is remapped to `into`'s canonical, as a
/// rename is (§3 "renames resolve forward"); a name the vocabulary lacks is
/// added under it, and an `into` it lacks becomes a canonical of its own.
/// Then the candidates the merge settles are dropped: names now in the
/// vocabulary, and pairs now one trick. Both names come normalized
/// (`read_merge_names`). One transaction, serialized with every other version
/// bump by the table lock `labels:promote` also takes.
pub async fn merge_labels(
    pool: &DbPool,
    name: &str,
    into: &str,
) -> Result<MergeOutcome, ApiError> {
    let mut client = checkout(pool).await?;
    let tx = client.transaction().await.map_err(db_error)?;
    tx.execute("LOCK TABLE label_taxonomy IN SHARE ROW EXCLUSIVE MODE", &[])
        .await
        .map_err(db_error)?;
    let mappings = current_mappings(&tx).await?;
    let resolve = resolver(&mappings);
    let target = resolve.get(into).cloned();
    let target_canonical = match &target {
        None => into.to_string(),
        Some(target) => mappings
            .iter()
            .find(|mapping| normalize_name(&mapping.canonical) == *target)
            .map(|mapping| mapping.canonical.clone())
            .unwrap_or_else(|| target.clone()),
    };
    let source = resolve.get(name).cloned();
    if let Some(source) = &source {
        if Some(source) == target.as_ref() {
            return Ok(MergeOutcome::AlreadyOne {
                name: name.to_string(),
                canonical: target_canonical,
            });
        }
    }
    let moved: Vec<String> = match &source {
        None => vec![name.to_string()],
        Some(source) => mappings
            .iter()
            .filter(|mapping| normalize_name(&mapping.canonical) == *source)
            .map(|mapping| mapping.raw.clone())
            .collect(),
    };
    let added: Vec<String> = if target.is_none() {
        vec![into.to_string()]
    } else {
        Vec::new()
    };
    let version_row = tx
        .query_one(
            "SELECT max(taxonomy_version) + 1 AS version FROM label_taxonomy",
            &[],
        )
        .await
        .map_err(db_error)?;
    // max() over an INTEGER column stays INTEGER (verified against
    // Postgres: pg_typeof(max(taxonomy_version) + 1) is integer).
    let version: Option<i32> = version_row.get("version");
    let Some(version) = version else {
        return Err(internal("label_taxonomy is empty"));
    };
    for raw in &moved {
        tx.execute(
            "INSERT INTO label_taxonomy (raw, canonical, taxonomy_version) VALUES ($1, $2, $3)",
            &[raw, &target_canonical, &version],
        )
        .await
        .map_err(db_error)?;
    }
    for raw in &added {
        tx.execute(
            "INSERT INTO label_taxonomy (raw, canonical, taxonomy_version) VALUES ($1, $2, $3)",
            &[raw, raw, &version],
        )
        .await
        .map_err(db_error)?;
    }
    let mut candidates = 0usize;
    for raw in moved.iter().chain(added.iter()) {
        let rows = tx
            .query(
                "DELETE FROM label_candidates WHERE lower(name) = $1 RETURNING 1",
                &[&normalize_name(raw)],
            )
            .await
            .map_err(db_error)?;
        candidates += rows.len();
    }
    let after = resolver(&current_mappings(&tx).await?);
    let pairs = tx
        .query(
            "SELECT DISTINCT lower(name) AS name, lower(same_as) AS same_as FROM synonym_candidates",
            &[],
        )
        .await
        .map_err(db_error)?;
    let mut synonyms = 0usize;
    for pair in &pairs {
        let pair_name: String = pair.get("name");
        let pair_same_as: String = pair.get("same_as");
        let trick = after.get(&normalize_name(&pair_name));
        if trick.is_none() || trick != after.get(&normalize_name(&pair_same_as)) {
            continue;
        }
        let rows = tx
            .query(
                "DELETE FROM synonym_candidates \
                 WHERE lower(name) = $1 AND lower(same_as) = $2 \
                 RETURNING 1",
                &[&pair_name, &pair_same_as],
            )
            .await
            .map_err(db_error)?;
        synonyms += rows.len();
    }
    tx.commit().await.map_err(db_error)?;
    Ok(MergeOutcome::Merged {
        name: name.to_string(),
        canonical: target_canonical,
        taxonomy_version: version,
        remapped: moved.len(),
        synonyms_dropped: synonyms,
        candidates_dropped: candidates,
    })
}

/// `POST /api/admin/merges {"name", "same_as"}` — the
/// `bun run labels:merge` write (§1.2.29). Two names already one trick
/// answer merged: false and change nothing, as a holdout flag set twice does.
pub async fn handle_post_admin_merge(state: Arc<AppState>, request: Request) -> Response<Body> {
    if let Err(response) = require_admin(&state, &request).await {
        return response;
    }
    run_handler(post_admin_merge(state, request)).await
}

async fn post_admin_merge(
    state: Arc<AppState>,
    mut request: Request,
) -> Result<Response<Body>, BodyError> {
    let cap = body_cap_for(&request.method, &request.path);
    let body = read_json_body(&mut request, cap).await?;
    let names = read_merge_names(body.get("name"), body.get("same_as"));
    let Some((name, into)) = names else {
        // `same_as` when `name` alone is fine: it is the bad one, or the same name again.
        let name = match body.get("name") {
            Some(serde_json::Value::String(name)) => normalize_name(name),
            _ => String::new(),
        };
        let field = if name.is_empty() || name.len() > MAX_CANDIDATE_LENGTH {
            "name"
        } else {
            "same_as"
        };
        return Err(ApiError::with_details(
            ErrorCode::ValidationError,
            "name and same_as must be two different names of 1 to 64 characters",
            serde_json::json!({ "field": field }),
        )
        .into());
    };
    let outcome = merge_labels(&state.pool, &name, &into).await?;
    let body = match &outcome {
        MergeOutcome::AlreadyOne { name, canonical } => {
            serde_json::json!({ "merged": false, "name": name, "canonical": canonical })
        }
        MergeOutcome::Merged {
            name,
            canonical,
            taxonomy_version,
            remapped,
            synonyms_dropped,
            candidates_dropped,
        } => serde_json::json!({
            "merged": true,
            "name": name,
            "canonical": canonical,
            "taxonomy_version": taxonomy_version,
            "remapped": remapped,
            "synonyms_dropped": synonyms_dropped,
            "candidates_dropped": candidates_dropped,
        }),
    };
    Ok(json_response_headers(
        http::StatusCode::OK,
        body,
        &[crate::pipeline::NO_STORE],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_round_trips_and_rejects_garbage() {
        let cursor = Cursor {
            created_at: "2026-01-02T03:04:05.123456Z".to_string(),
            id: "a".repeat(64),
        };
        let encoded = encode_cursor(&cursor);
        let decoded = decode_cursor(&encoded).unwrap();
        assert_eq!(decoded.created_at, cursor.created_at);
        assert_eq!(decoded.id, cursor.id);
        assert!(decode_cursor("garbage").is_none());
        assert!(decode_cursor("").is_none());
        // Wrong shape: not an array of two.
        let bad = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::json!(["only-one"]).to_string().as_bytes());
        assert!(decode_cursor(&bad).is_none());
        // Bad timestamp shape.
        let bad = encode_cursor(&Cursor {
            created_at: "2026-01-02".to_string(),
            id: "a".repeat(64),
        });
        assert!(decode_cursor(&bad).is_none());
        // Bad id.
        let bad = encode_cursor(&Cursor {
            created_at: "2026-01-02T03:04:05.123456Z".to_string(),
            id: "not-an-id".to_string(),
        });
        assert!(decode_cursor(&bad).is_none());
    }

    #[test]
    fn merge_names_validate_both_sides() {
        assert_eq!(
            read_merge_names(
                Some(&serde_json::json!("Sideflip")),
                Some(&serde_json::json!("side flip"))
            ),
            Some(("sideflip".to_string(), "side flip".to_string()))
        );
        assert_eq!(
            read_merge_names(Some(&serde_json::json!("cork")), Some(&serde_json::json!("CORK"))),
            None
        );
        assert_eq!(
            read_merge_names(Some(&serde_json::json!("")), Some(&serde_json::json!("b"))),
            None
        );
        assert_eq!(
            read_merge_names(Some(&serde_json::json!("a")), Some(&serde_json::json!("x".repeat(65)))),
            None
        );
        assert_eq!(read_merge_names(None, Some(&serde_json::json!("b"))), None);
        assert_eq!(
            read_merge_names(Some(&serde_json::json!(12)), Some(&serde_json::json!("b"))),
            None
        );
    }

    #[test]
    fn min_parameter_validation_matches_the_bun_regex() {
        // /^[1-9]\d{0,5}$/ — reimplemented inline in list_admin_synonyms;
        // pin the boundary cases here through the same predicate shape.
        let valid = |raw: &str| {
            !raw.is_empty()
                && raw.len() <= 6
                && raw.bytes().all(|b| b.is_ascii_digit())
                && !raw.starts_with('0')
        };
        for raw in ["1", "9", "10", "999999"] {
            assert!(valid(raw), "{raw}");
        }
        for raw in ["0", "01", "abc", "1.5", "-1", "1000000", ""] {
            assert!(!valid(raw), "{raw}");
        }
    }
}
