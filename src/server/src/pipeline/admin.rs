//! The maintainer's admin endpoints (BACKEND_DESIGN.md §7.1 "Admin", §7.3):
//! browse ingested sources, play one's pose blob, and set or clear the
//! curated-holdout flag (§1.2.28); list synonym candidates and merge two
//! tricks (§1.2.29). They back the /admin pages of the web client and need
//! an admin session, from a sign-in through the auth service
//! (`auth::admin`). With admin sign-in not configured, every route here
//! answers 404, as if it did not exist.
//!
//! Nothing here returns an account id, an account hash or anything from
//! source_attribution.
//!
//! ## The admin-session seam
//!
//! The session lookup + recheck/refresh logic lives in `auth::admin`;
//! this module calls into it through `AppState.admin_authenticator`, an
//! `AdminAuthenticator` implemented by `AuthAdminAuthenticator` in
//! `auth::admin`. `DbAdminAuthenticator` — the database-only half of that
//! lookup — is the fallback it ships: it is exact for every session whose
//! recheck is not due (the fast path), and on a due recheck behaves as if
//! the auth service were unreachable (a fresh last check passes the
//! session through, a stale one is 503 `AUTH_UNAVAILABLE`), which is the
//! `AuthError::Unavailable` branch.
//! `require_admin` is the one entry point the handlers use.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::pin::Pin;
use std::sync::Arc;

use base64::Engine;
use bytes::Bytes;
use futures::StreamExt;
use hoie_database_client::{
    Bound, Db, DbError, DbResult, Delete, Insert, KeyRange, Query, Row, Timestamp, Uuid, Value,
    col, count, hours, max, min, now,
};
use http_body_util::{BodyExt, StreamBody};
use hyper::body::Frame;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::contrib::{internal, log_internal};
use crate::db::{DbPool, format_timestamp_us};
use crate::errors::{ApiError, Body, ErrorCode};
use crate::pipeline::{
    TxError, db_error, is_video_id, json_response_headers, normalize_name, r2_client, run_handler,
};
use crate::r2::{MAX_CANONICAL_BLOB_BYTES, R2Error};
use crate::server::{AppState, BodyError, Request, body_cap_for, read_json_body};
use hyper::Response;

/// Page size of `GET /api/admin/sources`; tests lower it to cross pages cheaply.
pub const ADMIN_PAGE_LIMIT: i64 = 50;

/// Most pairs `GET /api/admin/synonyms` returns, those most accounts sent (§7.3).
pub const ADMIN_SYNONYM_LIMIT: i64 = 100;

/// Most label candidates `GET /api/admin/label-candidates` returns, those most accounts sent (§7.3).
pub const ADMIN_CANDIDATE_LIMIT: i64 = 100;

/// The cookie holding an admin session's token; `__Host-` keeps sibling hosts from setting it.
pub const ADMIN_COOKIE: &str = "__Host-turnip-admin";

/// The role on the farm's service that opens the admin endpoints.
pub const ADMIN_ROLE: &str = "admin";

/// Longest candidate name, in characters after trimming (`MAX_CANDIDATE_LENGTH` in `scripts/lib/labels.ts`).
pub const MAX_CANDIDATE_LENGTH: usize = 64;

// ---------------------------------------------------------------------------
// The admin-session seam
// ---------------------------------------------------------------------------

/// An authenticated admin session: the row the admin-session lookup returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminSession {
    pub id: String,
    pub username: String,
    pub role: String,
}

/// The admin-session lookup the auth module owns (`auth::admin`): 404 when
/// sign-in isn't configured, 401 without a live admin session, 403 for a
/// write from another origin, 503 when auth has been unreachable for longer
/// than the re-check window allows.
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

/// The database-only half of the admin-session lookup: the cookie, the
/// session row, the role check, and the recheck-due branches that need no
/// auth service. The refresh itself belongs to the auth builder; on a due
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
/// from it.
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
            let row = match state
                .pool
                .query_opt(
                    Query::table("admin_sessions")
                        .index(
                            "admin_sessions_token_hash_key",
                            KeyRange::eq([token_hash.as_str()]),
                        )
                        .filter(col("expires_at").gt(now()))
                        .select("id", col("id"))
                        .select("username", col("username"))
                        .select("role", col("role"))
                        .select("refresh_token", col("refresh_token"))
                        .select("due", col("recheck_at").le(now()))
                        .select("fresh", col("verified_at").gt(now() - hours(1))),
                )
                .await
            {
                Ok(row) => row,
                Err(error) => return Err(db_error(error).into_response()),
            };
            let Some(row) = row else {
                return Err(Self::unauthenticated());
            };
            let (session, due, fresh, refresh_token) = match (|| -> DbResult<_> {
                let id: Uuid = row.get("id")?;
                let session = AdminSession {
                    id: id.to_string(),
                    username: row.get("username")?,
                    role: row.get("role")?,
                };
                let due: bool = row.get("due")?;
                let fresh: bool = row.get("fresh")?;
                let refresh_token: Option<String> = row.get("refresh_token")?;
                Ok((session, due, fresh, refresh_token))
            })() {
                Ok(parsed) => parsed,
                Err(error) => return Err(db_error(error).into_response()),
            };
            if !due {
                return if session.role == ADMIN_ROLE {
                    Ok(session)
                } else {
                    Err(Self::unauthenticated())
                };
            }
            // The access token this session was issued with has expired.
            // No refresher is wired here, so this answers as if the auth
            // service were unreachable (the `AuthError::Unavailable` branch).
            if refresh_token.is_none() {
                let _ = state
                    .pool
                    .delete(Delete::from("admin_sessions").index(
                        "admin_sessions_token_hash_key",
                        KeyRange::eq([token_hash.as_str()]),
                    ))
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
    created_at: String, // UTC RFC 3339 timestamp with microseconds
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
    Timestamp::parse(created_at)?;
    if !is_video_id(id) {
        return None;
    }
    Some(Cursor {
        created_at: created_at.to_string(),
        id: id.to_string(),
    })
}

#[derive(Debug, Clone, Serialize)]
struct AdminClip {
    id: String,
    start_frame: i32,
    end_frame: i32,
    names: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct AdminEvalClip {
    id: String,
    start_frame: i32,
    end_frame: i32,
    names: Vec<String>,
    status: String,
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
    label_name: Option<String>,
    eval_group: Option<String>,
    engines: Vec<String>,
    eval_clips: Vec<AdminEvalClip>,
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
    let cursor: Option<(Timestamp, String)> =
        match crate::pipeline::query_param(&request, "cursor") {
            None => None,
            Some(raw) => {
                let decoded = decode_cursor(&raw).ok_or_else(|| {
                    ApiError::with_details(
                        ErrorCode::ValidationError,
                        "cursor must be a next_cursor from a previous page",
                        serde_json::json!({ "field": "cursor" }),
                    )
                })?;
                let ts = Timestamp::parse(&decoded.created_at).ok_or_else(|| {
                    ApiError::with_details(
                        ErrorCode::ValidationError,
                        "cursor must be a next_cursor from a previous page",
                        serde_json::json!({ "field": "cursor" }),
                    )
                })?;
                Some((ts, decoded.id))
            }
        };
    let holdout: Option<bool> = match filter.as_str() {
        "all" => None,
        "true" => Some(true),
        _ => Some(false),
    };
    let limit = ADMIN_PAGE_LIMIT;

    // Clip names are the clip's distinct label names; the clips array is
    // ordered by window so the player can list them in playback order.
    let (sources, has_more) = state
        .pool
        .read(|tx| async move {
            let range = match cursor {
                None => KeyRange::all(),
                Some((ts, id)) => KeyRange::new(
                    Bound::excluded([Value::from(ts), Value::from(id)]),
                    Bound::Unbounded,
                ),
            };
            let mut sources_query = Query::table("sources")
                .index("sources_created_id_idx", range)
                .columns([
                    "id",
                    "created_at",
                    "ingested_at",
                    "frame_count",
                    "sample_rate",
                    "sha256",
                    "holdout",
                ])
                .limit((limit + 1) as u64);
            if let Some(flag) = holdout {
                sources_query = sources_query.filter(col("holdout").eq(flag));
            }
            let source_rows = tx.query(sources_query).await?;
            let has_more = source_rows.len() as i64 > limit;
            let page_rows: Vec<Row> = source_rows.into_iter().take(limit as usize).collect();
            if page_rows.is_empty() {
                return Ok::<_, DbError>((Vec::new(), false));
            }

            let mut source_ids: Vec<String> = Vec::with_capacity(page_rows.len());
            for row in &page_rows {
                source_ids.push(row.get("id")?);
            }

            let clip_rows = tx
                .query(
                    Query::table("clips")
                        .index_ranges(
                            "clips_source_id_idx",
                            source_ids.iter().map(|id| KeyRange::eq([id.as_str()])),
                        )
                        .columns(["id", "source_id", "start_frame", "end_frame"])
                        .order_by(col("start_frame"))
                        .order_by(col("end_frame"))
                        .order_by(col("id")),
                )
                .await?;

            let mut clip_ids: Vec<Uuid> = Vec::with_capacity(clip_rows.len());
            let mut parsed_clips: Vec<(String, Uuid, i32, i32)> =
                Vec::with_capacity(clip_rows.len());
            for row in clip_rows {
                let clip_id: Uuid = row.get("id")?;
                let source_id: String = row.get("source_id")?;
                let start_frame: i32 = row.get("start_frame")?;
                let end_frame: i32 = row.get("end_frame")?;
                clip_ids.push(clip_id);
                parsed_clips.push((source_id, clip_id, start_frame, end_frame));
            }

            let mut names_by_clip: HashMap<Uuid, BTreeSet<String>> = HashMap::new();
            if !clip_ids.is_empty() {
                let label_rows = tx
                    .query(
                        Query::table("labels")
                            .index_ranges(
                                "labels_clip_trick_uniq",
                                clip_ids.iter().map(|id| KeyRange::eq([*id])),
                            )
                            .columns(["clip_id", "trick_name"]),
                    )
                    .await?;
                for row in label_rows {
                    let clip_id: Uuid = row.get("clip_id")?;
                    let trick_name: String = row.get("trick_name")?;
                    names_by_clip.entry(clip_id).or_default().insert(trick_name);
                }
            }

            let mut clips_by_source: HashMap<String, Vec<AdminClip>> = HashMap::new();
            for (source_id, clip_id, start_frame, end_frame) in parsed_clips {
                let names = names_by_clip
                    .remove(&clip_id)
                    .map(|set| set.into_iter().collect())
                    .unwrap_or_default();
                clips_by_source
                    .entry(source_id)
                    .or_default()
                    .push(AdminClip {
                        id: clip_id.to_string(),
                        start_frame,
                        end_frame,
                        names,
                    });
            }

            let quarantine_rows = tx
                .query(
                    Query::table("data_quarantine")
                        .index_ranges(
                            "data_quarantine_open_uniq",
                            source_ids.iter().map(|id| KeyRange::eq([id.as_str()])),
                        )
                        .columns(["source_id"]),
                )
                .await?;
            let mut quarantined_ids: HashSet<String> =
                HashSet::with_capacity(quarantine_rows.len());
            for row in quarantine_rows {
                quarantined_ids.insert(row.get("source_id")?);
            }

            let pose_rows = tx
                .query(
                    Query::table("source_poses")
                        .index_ranges(
                            "source_poses_source_id_idx",
                            source_ids.iter().map(|id| KeyRange::eq([id.as_str()])),
                        )
                        .columns(["source_id", "engine"]),
                )
                .await?;
            let mut engines_by_source: HashMap<String, BTreeSet<String>> = HashMap::new();
            for row in pose_rows {
                let source_id: String = row.get("source_id")?;
                let engine: String = row.get("engine")?;
                engines_by_source.entry(source_id).or_default().insert(engine);
            }

            let meta_rows = tx
                .query(
                    Query::table("source_eval_meta")
                        .keys(source_ids.iter().map(|id| [id.as_str()]))
                        .columns(["source_id", "label_name", "eval_group"]),
                )
                .await?;
            let mut meta_by_source: HashMap<String, (String, String)> = HashMap::new();
            for row in meta_rows {
                let source_id: String = row.get("source_id")?;
                let label_name: String = row.get("label_name")?;
                let eval_group: String = row.get("eval_group")?;
                meta_by_source.insert(source_id, (label_name, eval_group));
            }

            let eval_clip_rows = tx
                .query(
                    Query::table("eval_draft_clips")
                        .index_ranges(
                            "eval_draft_clips_source_id_idx",
                            source_ids.iter().map(|id| KeyRange::eq([id.as_str()])),
                        )
                        .columns(["id", "source_id", "start_frame", "end_frame", "names", "status"])
                        .order_by(col("start_frame"))
                        .order_by(col("end_frame"))
                        .order_by(col("id")),
                )
                .await?;
            let mut eval_clips_by_source: HashMap<String, Vec<AdminEvalClip>> = HashMap::new();
            for row in eval_clip_rows {
                let id: Uuid = row.get("id")?;
                let source_id: String = row.get("source_id")?;
                let start_frame: i32 = row.get("start_frame")?;
                let end_frame: i32 = row.get("end_frame")?;
                let names: Vec<String> = row.get("names")?;
                let status: String = row.get("status")?;
                eval_clips_by_source
                    .entry(source_id)
                    .or_default()
                    .push(AdminEvalClip {
                        id: id.to_string(),
                        start_frame,
                        end_frame,
                        names,
                        status,
                    });
            }

            let mut sources: Vec<AdminSource> = Vec::with_capacity(page_rows.len());
            for row in page_rows {
                let id: String = row.get("id")?;
                let created_at: Timestamp = row.get("created_at")?;
                let ingested_at: Option<Timestamp> = row.get("ingested_at")?;
                let sample_rate: f64 = row.get("sample_rate")?;
                let sha256: Option<String> = row.get("sha256")?;
                let quarantined = quarantined_ids.contains(&id);
                let clips = clips_by_source.remove(&id).unwrap_or_default();
                let engines = engines_by_source
                    .remove(&id)
                    .map(|set| set.into_iter().collect())
                    .unwrap_or_default();
                let (label_name, eval_group) = match meta_by_source.remove(&id) {
                    Some((ln, eg)) => (Some(ln), Some(eg)),
                    None => (None, None),
                };
                let eval_clips = eval_clips_by_source.remove(&id).unwrap_or_default();
                sources.push(AdminSource {
                    id,
                    created_at: format_timestamp_us(created_at),
                    ingested_at: ingested_at.map(format_timestamp_us),
                    frame_count: row.get("frame_count")?,
                    sample_rate: if sample_rate.fract() == 0.0 {
                        serde_json::json!(sample_rate as i64)
                    } else {
                        serde_json::json!(sample_rate)
                    },
                    ingested: sha256.is_some(),
                    holdout: row.get("holdout")?,
                    quarantined,
                    clips,
                    label_name,
                    eval_group,
                    engines,
                    eval_clips,
                });
            }
            Ok((sources, has_more))
        })
        .await
        .map_err(db_error)?;
    let next_cursor = if has_more {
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
/// The response body type (`errors::Body`, an
/// `UnsyncBoxBody<Bytes, Infallible>`) cannot carry a stream error, so the
/// blob is collected up to the 64 MiB cap first and then sent. A blob that
/// streams past the cap answers 200 and its body read fails after at most
/// one chunk past the cap (`conformance/tests/admin-sources.test.ts` pins
/// this): the response declares a Content-Length one byte past the
/// collected bytes, so the connection aborts once they are read. The buffer
/// is bounded by the cap on an admin-only endpoint.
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
    let engine = crate::pipeline::query_param(&request, "engine")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let format = crate::pipeline::query_param(&request, "format")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let wants_people = match format.as_deref() {
        None | Some("tkp1") => false,
        Some("people") => true,
        Some(_) => {
            return Err(ApiError::with_details(
                ErrorCode::ValidationError,
                "format must be 'tkp1' or 'people'",
                serde_json::json!({ "field": "format" }),
            ));
        }
    };

    let base_r2_key: String = if let Some(engine_name) = engine {
        if engine_name.len() > 64 {
            return Err(ApiError::with_details(
                ErrorCode::ValidationError,
                "engine must be at most 64 characters",
                serde_json::json!({ "field": "engine" }),
            ));
        }
        let pose_row = state
            .pool
            .query_opt(
                Query::table("source_poses")
                    .key([source_id.as_str(), engine_name.as_str()])
                    .columns(["r2_key"]),
            )
            .await
            .map_err(db_error)?;
        let Some(pose_row) = pose_row else {
            return Err(ApiError::new(ErrorCode::NotFound, "Not found"));
        };
        pose_row.get("r2_key").map_err(db_error)?
    } else {
        let source = state
            .pool
            .query_opt(
                Query::table("sources")
                    .key([source_id.as_str()])
                    .columns(["r2_key", "sha256"]),
            )
            .await
            .map_err(db_error)?;
        let Some(source) = source else {
            return Err(ApiError::new(ErrorCode::NotFound, "Not found"));
        };
        let sha256: Option<String> = source.get("sha256").map_err(db_error)?;
        if sha256.is_none() {
            return Err(ApiError::new(
                ErrorCode::BlobMissing,
                "The pose blob is not ingested yet",
            ));
        }
        source.get("r2_key").map_err(db_error)?
    };
    let r2_key = if wants_people {
        let Some(stem) = base_r2_key.strip_suffix(".tkp1.gz") else {
            return Err(ApiError::new(ErrorCode::NotFound, "Multi-person pose not available"));
        };
        format!("{stem}.people.jsonl.gz")
    } else {
        base_r2_key
    };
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
        if wants_people {
            return Err(ApiError::new(
                ErrorCode::NotFound,
                "Multi-person pose not available",
            ));
        }
        return Err(ApiError::new(
            ErrorCode::BlobMissing,
            "The pose blob is not in storage",
        ));
    };
    // A body over the cap that didn't declare its length errors mid-stream;
    // what was read by then is sent, cut short (below).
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
// GET /api/admin/synonyms + POST /api/admin/merges (as scripts/lib/labels.ts)
// ---------------------------------------------------------------------------

/// A raw name and the canonical it resolves to now, both as stored.
#[derive(Debug, Clone)]
struct Mapping {
    raw: String,
    canonical: String,
}

/// The vocabulary as it stands, resolved as the export resolves a label
/// name (§6): each normalized raw through its
/// greatest-version mapping (§3 "renames resolve forward"), and each
/// normalized canonical at any version that no raw spells, mapped to
/// itself, as the export's fallback reaches it. One entry per normalized
/// name, so `resolver` matches `COALESCE(raw_map, canonical_map)`.
async fn current_mappings(db: &impl Db) -> DbResult<Vec<Mapping>> {
    let rows = db
        .query(
            Query::table("label_taxonomy")
                .whole()
                .columns(["raw", "canonical"])
                .order_by(col("taxonomy_version").desc())
                .order_by(col("raw")),
        )
        .await?;
    let mut by_raw: Vec<Mapping> = Vec::new();
    let mut by_raw_keys: Vec<String> = Vec::new();
    let mut canonicals: Vec<(String, String)> = Vec::new();
    for row in rows {
        let raw: String = row.get("raw")?;
        let canonical: String = row.get("canonical")?;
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
    min_accounts: i64,
    limit: Option<i64>,
) -> Result<Vec<SynonymCandidate>, ApiError> {
    // `synonym_candidates_pair_account_uniq` guarantees distinct `account_hash`
    // per `(lower(name), lower(same_as))`, so `count()` is exact.
    let (rows, mappings) = pool
        .read(|tx| async move {
            let mut query = Query::table("synonym_candidates")
                .range(KeyRange::all())
                .group_by([col("name").lower(), col("same_as").lower()])
                .having(count().ge(min_accounts))
                .select("name", min(col("name")))
                .select("same_as", min(col("same_as")))
                .select("accounts", count())
                .select("first_submitted_at", min(col("submitted_at")))
                .order_by(col("accounts").desc())
                .order_by(col("name").lower())
                .order_by(col("same_as").lower());
            if let Some(limit) = limit {
                query = query.limit(limit.max(0) as u64);
            }
            let rows = tx.query(query).await?;
            let mappings = current_mappings(&tx).await?;
            Ok::<_, DbError>((rows, mappings))
        })
        .await
        .map_err(db_error)?;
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
    rows.into_iter()
        .map(|row| -> DbResult<SynonymCandidate> {
            let name: String = row.get("name")?;
            let same_as: String = row.get("same_as")?;
            let first_submitted_at: Timestamp = row.get("first_submitted_at")?;
            Ok(SynonymCandidate {
                name_canonical: canonical(&name),
                same_as_canonical: canonical(&same_as),
                name,
                same_as,
                accounts: row.get("accounts")?,
                first_submitted_at: format_timestamp_us(first_submitted_at),
            })
        })
        .collect::<DbResult<Vec<_>>>()
        .map_err(db_error)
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
/// (`read_merge_names`). One exclusive transaction, serialized with every
/// other version bump.
pub async fn merge_labels(
    pool: &DbPool,
    name: &str,
    into: &str,
) -> Result<MergeOutcome, ApiError> {
    pool.exclusive(|tx| async move {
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
                return Ok::<_, TxError>(MergeOutcome::AlreadyOne {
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
                Query::table("label_taxonomy")
                    .whole()
                    .select("version", max(col("taxonomy_version"))),
            )
            .await?;
        let max_version: Option<i32> = version_row.get("version")?;
        let Some(max_version) = max_version else {
            return Err(TxError::Api(internal("label_taxonomy is empty")));
        };
        let version = max_version + 1;
        for raw in &moved {
            tx.insert(
                Insert::into("label_taxonomy")
                    .set("raw", raw.as_str())
                    .set("canonical", target_canonical.as_str())
                    .set("taxonomy_version", version),
            )
            .await?;
        }
        for raw in &added {
            tx.insert(
                Insert::into("label_taxonomy")
                    .set("raw", raw.as_str())
                    .set("canonical", raw.as_str())
                    .set("taxonomy_version", version),
            )
            .await?;
        }
        let mut candidates = 0usize;
        for raw in moved.iter().chain(added.iter()) {
            let deleted = tx
                .delete(Delete::from("label_candidates").index(
                    "label_candidates_name_account_uniq",
                    KeyRange::eq([normalize_name(raw)]),
                ))
                .await?;
            candidates += deleted.affected() as usize;
        }
        let after = resolver(&current_mappings(&tx).await?);
        let pairs = tx
            .query(
                Query::table("synonym_candidates")
                    .range(KeyRange::all())
                    .select("name", col("name").lower())
                    .select("same_as", col("same_as").lower())
                    .distinct(),
            )
            .await?;
        let mut synonyms = 0usize;
        for pair in pairs {
            let pair_name: String = pair.get("name")?;
            let pair_same_as: String = pair.get("same_as")?;
            let trick = after.get(&normalize_name(&pair_name));
            if trick.is_none() || trick != after.get(&normalize_name(&pair_same_as)) {
                continue;
            }
            let deleted = tx
                .delete(Delete::from("synonym_candidates").index(
                    "synonym_candidates_pair_account_uniq",
                    KeyRange::eq([pair_name.as_str(), pair_same_as.as_str()]),
                ))
                .await?;
            synonyms += deleted.affected() as usize;
        }
        Ok(MergeOutcome::Merged {
            name: name.to_string(),
            canonical: target_canonical,
            taxonomy_version: version,
            remapped: moved.len(),
            synonyms_dropped: synonyms,
            candidates_dropped: candidates,
        })
    })
    .await
    .map_err(ApiError::from)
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

// ---------------------------------------------------------------------------
// GET /api/admin/label-candidates + POST /api/admin/label-candidates/promote
// ---------------------------------------------------------------------------

/// One open label candidate (§1.2.25).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LabelCandidate {
    pub name: String,
    pub accounts: i32,
    pub first_submitted_at: String,
}

/// The open label candidates (§1.2.25): one per name, case-insensitively,
/// that at least `min_accounts` distinct accounts sent, most accounts first,
/// ties in name order. At most `limit` of them when given. Counts only,
/// never an account hash.
pub async fn list_label_candidates(
    pool: &DbPool,
    min_accounts: i64,
    limit: Option<i64>,
) -> Result<Vec<LabelCandidate>, ApiError> {
    // `label_candidates_name_account_uniq` guarantees distinct `account_hash`
    // per `lower(name)`, so `count()` is exact.
    let rows = pool
        .read(|tx| async move {
            let mut query = Query::table("label_candidates")
                .range(KeyRange::all())
                .group_by([col("name").lower()])
                .having(count().ge(min_accounts))
                .select("name", min(col("name")))
                .select("accounts", count())
                .select("first_submitted_at", min(col("submitted_at")))
                .order_by(col("accounts").desc())
                .order_by(col("name").lower());
            if let Some(limit) = limit {
                query = query.limit(limit.max(0) as u64);
            }
            tx.query(query).await
        })
        .await
        .map_err(db_error)?;
    rows.into_iter()
        .map(|row| -> DbResult<LabelCandidate> {
            let first_submitted_at: Timestamp = row.get("first_submitted_at")?;
            Ok(LabelCandidate {
                name: row.get("name")?,
                accounts: row.get("accounts")?,
                first_submitted_at: format_timestamp_us(first_submitted_at),
            })
        })
        .collect::<DbResult<Vec<_>>>()
        .map_err(db_error)
}

/// `GET /api/admin/label-candidates?min=N` — what `bun run labels:candidates`
/// lists, for the labels admin page (§1.2.25): at most ADMIN_CANDIDATE_LIMIT
/// names, `truncated` when more meet `min`.
pub async fn handle_list_admin_label_candidates(
    state: Arc<AppState>,
    request: Request,
) -> Response<Body> {
    if let Err(response) = require_admin(&state, &request).await {
        return response;
    }
    run_handler(list_admin_label_candidates(state, request)).await
}

async fn list_admin_label_candidates(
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
    let limit = ADMIN_CANDIDATE_LIMIT;
    let rows = list_label_candidates(&state.pool, min, Some(limit + 1)).await?;
    let truncated = rows.len() as i64 > limit;
    let candidates: Vec<LabelCandidate> = rows.into_iter().take(limit as usize).collect();
    Ok(json_response_headers(
        http::StatusCode::OK,
        serde_json::json!({ "candidates": candidates, "truncated": truncated }),
        &[crate::pipeline::NO_STORE],
    ))
}

/// The name (and optional canonical) a promotion takes, normalized (§1.2.25),
/// or the invalid field name.
pub fn read_promote_names(
    name: Option<&serde_json::Value>,
    canonical: Option<&serde_json::Value>,
) -> Result<(String, String), &'static str> {
    let Some(raw_str) = name.and_then(|v| v.as_str()) else {
        return Err("name");
    };
    let raw = normalize_name(raw_str);
    if raw.is_empty() || raw.len() > MAX_CANDIDATE_LENGTH {
        return Err("name");
    }
    let canonical_norm = match canonical {
        None | Some(serde_json::Value::Null) => raw.clone(),
        Some(serde_json::Value::String(s)) => {
            let norm = normalize_name(s);
            if norm.is_empty() || norm.len() > MAX_CANDIDATE_LENGTH {
                return Err("canonical");
            }
            norm
        }
        Some(_) => return Err("canonical"),
    };
    Ok((raw, canonical_norm))
}

/// What a promotion did: nothing when the name was already in the vocabulary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromoteOutcome {
    AlreadyKnown {
        name: String,
        canonical: String,
    },
    Promoted {
        name: String,
        canonical: String,
        taxonomy_version: i32,
        candidates_dropped: usize,
        synonyms_dropped: usize,
    },
}

/// Adds `raw` to `label_taxonomy` pointing at `canonical` (resolved to its
/// existing canonical spelling when already known) at a new taxonomy version
/// (§1.2.25), then drops matching `label_candidates` rows and any
/// `synonym_candidates` pairs the promotion settles. One exclusive
/// transaction, serialized with every other version bump.
pub async fn promote_label(
    pool: &DbPool,
    raw: &str,
    canonical: &str,
) -> Result<PromoteOutcome, ApiError> {
    pool.exclusive(|tx| async move {
        let mappings = current_mappings(&tx).await?;
        let resolve = resolver(&mappings);
        if let Some(existing_key) = resolve.get(raw) {
            let existing_canonical = mappings
                .iter()
                .find(|m| normalize_name(&m.canonical) == *existing_key)
                .map(|m| m.canonical.clone())
                .unwrap_or_else(|| existing_key.clone());
            return Ok::<_, TxError>(PromoteOutcome::AlreadyKnown {
                name: raw.to_string(),
                canonical: existing_canonical,
            });
        }
        let target_canonical = match resolve.get(canonical) {
            None => canonical.to_string(),
            Some(target_key) => mappings
                .iter()
                .find(|m| normalize_name(&m.canonical) == *target_key)
                .map(|m| m.canonical.clone())
                .unwrap_or_else(|| target_key.clone()),
        };
        let version_row = tx
            .query_one(
                Query::table("label_taxonomy")
                    .whole()
                    .select("version", max(col("taxonomy_version"))),
            )
            .await?;
        let max_version: Option<i32> = version_row.get("version")?;
        let Some(max_version) = max_version else {
            return Err(TxError::Api(internal("label_taxonomy is empty")));
        };
        let version = max_version + 1;
        tx.insert(
            Insert::into("label_taxonomy")
                .set("raw", raw)
                .set("canonical", target_canonical.as_str())
                .set("taxonomy_version", version),
        )
        .await?;

        let mut candidates_dropped = 0usize;
        let deleted_raw = tx
            .delete(Delete::from("label_candidates").index(
                "label_candidates_name_account_uniq",
                KeyRange::eq([raw]),
            ))
            .await?;
        candidates_dropped += deleted_raw.affected() as usize;
        let target_norm = normalize_name(&target_canonical);
        if target_norm != raw {
            let deleted_target = tx
                .delete(Delete::from("label_candidates").index(
                    "label_candidates_name_account_uniq",
                    KeyRange::eq([target_norm.as_str()]),
                ))
                .await?;
            candidates_dropped += deleted_target.affected() as usize;
        }

        let after = resolver(&current_mappings(&tx).await?);
        let pairs = tx
            .query(
                Query::table("synonym_candidates")
                    .range(KeyRange::all())
                    .select("name", col("name").lower())
                    .select("same_as", col("same_as").lower())
                    .distinct(),
            )
            .await?;
        let mut synonyms_dropped = 0usize;
        for pair in pairs {
            let pair_name: String = pair.get("name")?;
            let pair_same_as: String = pair.get("same_as")?;
            let trick = after.get(&normalize_name(&pair_name));
            if trick.is_none() || trick != after.get(&normalize_name(&pair_same_as)) {
                continue;
            }
            let deleted = tx
                .delete(Delete::from("synonym_candidates").index(
                    "synonym_candidates_pair_account_uniq",
                    KeyRange::eq([pair_name.as_str(), pair_same_as.as_str()]),
                ))
                .await?;
            synonyms_dropped += deleted.affected() as usize;
        }

        Ok(PromoteOutcome::Promoted {
            name: raw.to_string(),
            canonical: target_canonical,
            taxonomy_version: version,
            candidates_dropped,
            synonyms_dropped,
        })
    })
    .await
    .map_err(ApiError::from)
}

/// `POST /api/admin/label-candidates/promote {"name", "canonical"?}` — the
/// `bun run labels:promote` write (§1.2.25). A name already in the
/// vocabulary answers `promoted: false` and changes nothing.
pub async fn handle_post_admin_promote_label(
    state: Arc<AppState>,
    request: Request,
) -> Response<Body> {
    if let Err(response) = require_admin(&state, &request).await {
        return response;
    }
    run_handler(post_admin_promote_label(state, request)).await
}

async fn post_admin_promote_label(
    state: Arc<AppState>,
    mut request: Request,
) -> Result<Response<Body>, BodyError> {
    let cap = body_cap_for(&request.method, &request.path);
    let body = read_json_body(&mut request, cap).await?;
    let (raw, canonical) = match read_promote_names(body.get("name"), body.get("canonical")) {
        Ok(pair) => pair,
        Err(field) => {
            return Err(ApiError::with_details(
                ErrorCode::ValidationError,
                "name (and optional canonical) must be 1 to 64 characters",
                serde_json::json!({ "field": field }),
            )
            .into());
        }
    };
    let outcome = promote_label(&state.pool, &raw, &canonical).await?;
    let body = match &outcome {
        PromoteOutcome::AlreadyKnown { name, canonical } => {
            serde_json::json!({ "promoted": false, "name": name, "canonical": canonical })
        }
        PromoteOutcome::Promoted {
            name,
            canonical,
            taxonomy_version,
            candidates_dropped,
            synonyms_dropped,
        } => serde_json::json!({
            "promoted": true,
            "name": name,
            "canonical": canonical,
            "taxonomy_version": taxonomy_version,
            "candidates_dropped": candidates_dropped,
            "synonyms_dropped": synonyms_dropped,
        }),
    };
    Ok(json_response_headers(
        http::StatusCode::OK,
        body,
        &[crate::pipeline::NO_STORE],
    ))
}

// ---------------------------------------------------------------------------
// PUT /api/admin/sources/:id/eval-clips
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ParsedEvalClipInput {
    start_frame: i32,
    end_frame: i32,
    names: Vec<String>,
    status: String,
}

#[derive(Debug, Clone)]
struct ParsedEvalClipsRequest {
    clips: Vec<ParsedEvalClipInput>,
    label_name: Option<String>,
    eval_group: Option<String>,
}

fn parse_eval_clips_body(body: &serde_json::Value) -> Result<ParsedEvalClipsRequest, ApiError> {
    let clips_arr = body
        .get("eval_clips")
        .and_then(|v| v.as_array())
        .ok_or_else(|| {
            ApiError::with_details(
                ErrorCode::ValidationError,
                "eval_clips must be an array",
                serde_json::json!({ "field": "eval_clips" }),
            )
        })?;
    if clips_arr.len() > 500 {
        return Err(ApiError::with_details(
            ErrorCode::ValidationError,
            "eval_clips may contain at most 500 items",
            serde_json::json!({ "field": "eval_clips" }),
        ));
    }
    let mut parsed = Vec::with_capacity(clips_arr.len());
    for item in clips_arr {
        let start_frame = item
            .get("start_frame")
            .and_then(|v| v.as_i64())
            .and_then(|v| i32::try_from(v).ok())
            .ok_or_else(|| {
                ApiError::with_details(
                    ErrorCode::ValidationError,
                    "start_frame must be an integer",
                    serde_json::json!({ "field": "start_frame" }),
                )
            })?;
        let end_frame = item
            .get("end_frame")
            .and_then(|v| v.as_i64())
            .and_then(|v| i32::try_from(v).ok())
            .ok_or_else(|| {
                ApiError::with_details(
                    ErrorCode::ValidationError,
                    "end_frame must be an integer",
                    serde_json::json!({ "field": "end_frame" }),
                )
            })?;
        if start_frame < 0 || end_frame <= start_frame {
            return Err(ApiError::with_details(
                ErrorCode::ValidationError,
                "start_frame must be >= 0 and end_frame must be > start_frame",
                serde_json::json!({ "field": "eval_clips" }),
            ));
        }
        let status = item
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("confirmed");
        if status != "draft" && status != "confirmed" {
            return Err(ApiError::with_details(
                ErrorCode::ValidationError,
                "status must be draft or confirmed",
                serde_json::json!({ "field": "status" }),
            ));
        }
        let names_arr = item
            .get("names")
            .and_then(|v| v.as_array())
            .ok_or_else(|| {
                ApiError::with_details(
                    ErrorCode::ValidationError,
                    "names must be an array of strings",
                    serde_json::json!({ "field": "names" }),
                )
            })?;
        let mut seen = BTreeSet::new();
        for name_val in names_arr {
            let Some(raw) = name_val.as_str() else {
                return Err(ApiError::with_details(
                    ErrorCode::ValidationError,
                    "each name must be a string",
                    serde_json::json!({ "field": "names" }),
                ));
            };
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.len() > MAX_CANDIDATE_LENGTH {
                return Err(ApiError::with_details(
                    ErrorCode::ValidationError,
                    "each name must be 1 to 64 characters after trimming",
                    serde_json::json!({ "field": "names" }),
                ));
            }
            seen.insert(trimmed.to_string());
        }
        parsed.push(ParsedEvalClipInput {
            start_frame,
            end_frame,
            names: seen.into_iter().collect(),
            status: status.to_string(),
        });
    }
    let label_name = match body.get("label_name") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() || trimmed.len() > 256 {
                return Err(ApiError::with_details(
                    ErrorCode::ValidationError,
                    "label_name must be 1 to 256 characters",
                    serde_json::json!({ "field": "label_name" }),
                ));
            }
            Some(trimmed.to_string())
        }
        _ => {
            return Err(ApiError::with_details(
                ErrorCode::ValidationError,
                "label_name must be a string",
                serde_json::json!({ "field": "label_name" }),
            ));
        }
    };
    let eval_group = match body.get("eval_group") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() || trimmed.len() > 64 {
                return Err(ApiError::with_details(
                    ErrorCode::ValidationError,
                    "eval_group must be 1 to 64 characters",
                    serde_json::json!({ "field": "eval_group" }),
                ));
            }
            Some(trimmed.to_string())
        }
        _ => {
            return Err(ApiError::with_details(
                ErrorCode::ValidationError,
                "eval_group must be a string",
                serde_json::json!({ "field": "eval_group" }),
            ));
        }
    };
    if label_name.is_some() != eval_group.is_some() {
        let missing = if label_name.is_none() {
            "label_name"
        } else {
            "eval_group"
        };
        return Err(ApiError::with_details(
            ErrorCode::ValidationError,
            "label_name and eval_group must be provided together",
            serde_json::json!({ "field": missing }),
        ));
    }
    Ok(ParsedEvalClipsRequest {
        clips: parsed,
        label_name,
        eval_group,
    })
}

/// `PUT /api/admin/sources/:id/eval-clips` — replace a source's draft/confirmed
/// evaluation trick windows and optional eval metadata in one transaction.
pub async fn handle_put_admin_eval_clips(
    state: Arc<AppState>,
    request: Request,
) -> Response<Body> {
    if let Err(response) = require_admin(&state, &request).await {
        return response;
    }
    run_handler(put_admin_eval_clips(state, request)).await
}

async fn put_admin_eval_clips(
    state: Arc<AppState>,
    mut request: Request,
) -> Result<Response<Body>, BodyError> {
    let source_id = request.params.get("id").cloned().unwrap_or_default();
    if !is_video_id(&source_id) {
        return Err(BodyError::Api(ApiError::new(
            ErrorCode::NotFound,
            "Not found",
        )));
    }
    let cap = body_cap_for(&request.method, &request.path);
    let body = read_json_body(&mut request, cap).await?;
    let ParsedEvalClipsRequest {
        clips,
        label_name,
        eval_group,
    } = parse_eval_clips_body(&body)?;
    let source_id_tx = source_id.clone();

    let saved = state
        .pool
        .exclusive(|tx| async move {
            let Some(source_row) = tx
                .query_opt(
                    Query::table("sources")
                        .key([source_id_tx.as_str()])
                        .columns(["frame_count"]),
                )
                .await?
            else {
                return Err(TxError::Api(ApiError::new(
                    ErrorCode::NotFound,
                    "Not found",
                )));
            };
            let frame_count: i32 = source_row.get("frame_count")?;
            for clip in &clips {
                if clip.end_frame > frame_count {
                    return Err(TxError::Api(ApiError::with_details(
                        ErrorCode::ValidationError,
                        format!("end_frame exceeds source frame_count ({frame_count})"),
                        serde_json::json!({ "field": "end_frame" }),
                    )));
                }
            }

            if let (Some(ln), Some(eg)) = (label_name, eval_group) {
                tx.delete(Delete::from("source_eval_meta").key([source_id_tx.as_str()]))
                    .await?;
                tx.insert(
                    Insert::into("source_eval_meta")
                        .set("source_id", source_id_tx.as_str())
                        .set("label_name", ln.as_str())
                        .set("eval_group", eg.as_str()),
                )
                .await?;
            }

            tx.delete(Delete::from("eval_draft_clips").index(
                "eval_draft_clips_source_id_idx",
                KeyRange::eq([source_id_tx.as_str()]),
            ))
            .await?;

            let mut out = Vec::with_capacity(clips.len());
            for clip in clips {
                let name_values = Value::List(
                    clip.names
                        .iter()
                        .map(|n| Value::from(n.as_str()))
                        .collect(),
                );
                let inserted = tx
                    .insert(
                        Insert::into("eval_draft_clips")
                            .set("source_id", source_id_tx.as_str())
                            .set("start_frame", clip.start_frame)
                            .set("end_frame", clip.end_frame)
                            .set("names", name_values)
                            .set("status", clip.status.as_str())
                            .returning(["id"]),
                    )
                    .await?;
                let id: Uuid = inserted
                    .into_iter()
                    .next()
                    .ok_or_else(|| TxError::Api(internal("insert eval_draft_clips returned no row")))?
                    .get("id")?;
                out.push(AdminEvalClip {
                    id: id.to_string(),
                    start_frame: clip.start_frame,
                    end_frame: clip.end_frame,
                    names: clip.names,
                    status: clip.status,
                });
            }
            out.sort_by_key(|c| (c.start_frame, c.end_frame));
            Ok::<_, TxError>(out)
        })
        .await
        .map_err(ApiError::from)?;

    Ok(json_response_headers(
        http::StatusCode::OK,
        serde_json::json!({
            "source_id": source_id,
            "eval_clips": saved,
        }),
        &[crate::pipeline::NO_STORE],
    ))
}

// ---------------------------------------------------------------------------
// GET /api/admin/labels-export
// ---------------------------------------------------------------------------

/// `GET /api/admin/labels-export?include_drafts=false|true` — exports the
/// `labels.json` format consumed by `TrickDetectionEvaluationTests` and
/// `PoseModels/spike/report_spike.py`.
pub async fn handle_get_admin_labels_export(
    state: Arc<AppState>,
    request: Request,
) -> Response<Body> {
    if let Err(response) = require_admin(&state, &request).await {
        return response;
    }
    run_handler(get_admin_labels_export(state, request)).await
}

async fn get_admin_labels_export(
    state: Arc<AppState>,
    request: Request,
) -> Result<Response<Body>, ApiError> {
    let include_drafts = match crate::pipeline::query_param(&request, "include_drafts") {
        None => false,
        Some(v) if v == "true" => true,
        Some(v) if v == "false" => false,
        Some(_) => {
            return Err(ApiError::with_details(
                ErrorCode::ValidationError,
                "include_drafts must be true or false",
                serde_json::json!({ "field": "include_drafts" }),
            ));
        }
    };

    let exported = state
        .pool
        .read(|tx| async move {
            let meta_rows = tx
                .query(
                    Query::table("source_eval_meta")
                        .range(KeyRange::all())
                        .columns(["source_id", "label_name", "eval_group"])
                        .order_by(col("label_name")),
                )
                .await?;
            let mut source_ids: Vec<String> = Vec::with_capacity(meta_rows.len());
            let mut metas: Vec<(String, String, String)> = Vec::with_capacity(meta_rows.len());
            for row in meta_rows {
                let source_id: String = row.get("source_id")?;
                let label_name: String = row.get("label_name")?;
                let eval_group: String = row.get("eval_group")?;
                source_ids.push(source_id.clone());
                metas.push((source_id, label_name, eval_group));
            }
            if source_ids.is_empty() {
                return Ok::<_, DbError>(Vec::new());
            }

            let source_rows = tx
                .query(
                    Query::table("sources")
                        .keys(source_ids.iter().map(|id| [id.as_str()]))
                        .columns(["id", "sample_rate"]),
                )
                .await?;
            let mut rates: HashMap<String, f64> = HashMap::new();
            for row in source_rows {
                let id: String = row.get("id")?;
                let sr: f64 = row.get("sample_rate")?;
                rates.insert(id, if sr > 0.0 { sr } else { 10.0 });
            }

            let clip_rows = tx
                .query(
                    Query::table("eval_draft_clips")
                        .index_ranges(
                            "eval_draft_clips_source_id_idx",
                            source_ids.iter().map(|id| KeyRange::eq([id.as_str()])),
                        )
                        .columns(["source_id", "start_frame", "end_frame", "names", "status"])
                        .order_by(col("start_frame"))
                        .order_by(col("end_frame")),
                )
                .await?;
            let mut tricks_by_source: HashMap<String, Vec<serde_json::Value>> = HashMap::new();
            for row in clip_rows {
                let status: String = row.get("status")?;
                if !include_drafts && status != "confirmed" {
                    continue;
                }
                let source_id: String = row.get("source_id")?;
                let start_frame: i32 = row.get("start_frame")?;
                let end_frame: i32 = row.get("end_frame")?;
                let names: Vec<String> = row.get("names")?;
                let hz = *rates.get(&source_id).unwrap_or(&10.0);
                let start_s = ((start_frame as f64 / hz) * 100.0).round() / 100.0;
                let end_s = ((end_frame as f64 / hz) * 100.0).round() / 100.0;
                let mut obj = serde_json::json!({
                    "window": [start_s, end_s],
                    "names": names,
                });
                if status == "draft" {
                    obj["draft"] = serde_json::json!(true);
                }
                tricks_by_source.entry(source_id).or_default().push(obj);
            }

            let mut out = Vec::with_capacity(metas.len());
            for (source_id, label_name, eval_group) in metas {
                let tricks = tricks_by_source.remove(&source_id).unwrap_or_default();
                out.push(serde_json::json!({
                    "video": label_name,
                    "group": eval_group,
                    "tricks": tricks,
                }));
            }
            Ok(out)
        })
        .await
        .map_err(db_error)?;

    Ok(json_response_headers(
        http::StatusCode::OK,
        serde_json::json!({ "clips": exported }),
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
    fn min_parameter_validation_matches_the_regex() {
        // /^[1-9]\d{0,5}$/ — implemented inline in list_admin_synonyms;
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

    #[test]
    fn parse_eval_clips_body_validates_clips_and_metadata_pairs() {
        let ok = parse_eval_clips_body(&serde_json::json!({
            "eval_clips": [
                { "start_frame": 10, "end_frame": 25, "names": [" cork ", "gainer", "cork"], "status": "draft" }
            ],
            "label_name": "IMG_7402.MOV",
            "eval_group": "camera-roll"
        }))
        .expect("valid payload");
        assert_eq!(ok.clips.len(), 1);
        assert_eq!(ok.clips[0].names, vec!["cork", "gainer"]);
        assert_eq!(ok.clips[0].status, "draft");
        assert_eq!(ok.label_name.as_deref(), Some("IMG_7402.MOV"));
        assert_eq!(ok.eval_group.as_deref(), Some("camera-roll"));

        // Partial metadata must be rejected with 422 rather than silently dropped.
        assert!(parse_eval_clips_body(&serde_json::json!({
            "eval_clips": [],
            "label_name": "IMG_7402.MOV"
        }))
        .is_err());
        assert!(parse_eval_clips_body(&serde_json::json!({
            "eval_clips": [],
            "eval_group": "camera-roll"
        }))
        .is_err());

        // Bad frame order, bad status, and blank name are rejected.
        assert!(parse_eval_clips_body(&serde_json::json!({
            "eval_clips": [{ "start_frame": 10, "end_frame": 10, "names": ["cork"] }]
        }))
        .is_err());
        assert!(parse_eval_clips_body(&serde_json::json!({
            "eval_clips": [{ "start_frame": 0, "end_frame": 5, "names": ["cork"], "status": "pending" }]
        }))
        .is_err());
        assert!(parse_eval_clips_body(&serde_json::json!({
            "eval_clips": [{ "start_frame": 0, "end_frame": 5, "names": ["   "] }]
        }))
        .is_err());
    }

    #[test]
    fn promote_names_validate_name_and_optional_canonical() {
        assert_eq!(
            read_promote_names(Some(&serde_json::json!("  Backflip  ")), None),
            Ok(("backflip".to_string(), "backflip".to_string()))
        );
        assert_eq!(
            read_promote_names(
                Some(&serde_json::json!("b twist")),
                Some(&serde_json::json!("B-Twist"))
            ),
            Ok(("b twist".to_string(), "b-twist".to_string()))
        );
        assert_eq!(
            read_promote_names(Some(&serde_json::json!("raiz")), Some(&serde_json::Value::Null)),
            Ok(("raiz".to_string(), "raiz".to_string()))
        );
        assert_eq!(read_promote_names(None, None), Err("name"));
        assert_eq!(read_promote_names(Some(&serde_json::json!("   ")), None), Err("name"));
        assert_eq!(
            read_promote_names(Some(&serde_json::json!("x".repeat(65))), None),
            Err("name")
        );
        assert_eq!(
            read_promote_names(Some(&serde_json::json!("raiz")), Some(&serde_json::json!(""))),
            Err("canonical")
        );
        assert_eq!(
            read_promote_names(
                Some(&serde_json::json!("raiz")),
                Some(&serde_json::json!("x".repeat(65)))
            ),
            Err("canonical")
        );
        assert_eq!(
            read_promote_names(Some(&serde_json::json!("raiz")), Some(&serde_json::json!(42))),
            Err("canonical")
        );
    }
}
