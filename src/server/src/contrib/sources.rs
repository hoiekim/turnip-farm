//! Contribution: sources (BACKEND_DESIGN.md §7.3). Ownership is a
//! per-source key (§1.2.13); a missing or wrong key is 404, never 403, so
//! source IDs are not an ownership oracle (§7.2). Every write upserts
//! source_attribution in the same transaction (§4). Logs never carry
//! user/session IDs next to source IDs, nor source keys (§8).

use std::collections::HashMap;
use std::sync::Arc;

use hoie_database_client::{
    Db, DbError, Delete, Insert, KeyRange, PRIMARY, Query, Timestamp, Update, Uuid, col, excluded,
    now,
};
use http::StatusCode;
use hyper::Response;
use serde_json::{json, Value};

use crate::db::format_timestamp_ms;
use crate::errors::{json_response, ApiError, Body, ErrorCode};
use crate::r2::{canonical_key_for, staging_key_for};
use crate::server::{AppState, Request, MAX_JSON_BODY_BYTES};

use super::consent::require_consent;
use super::region::{invalid_storefront_country, refuse_storefront};
use super::validate::{
    as_js_integer, is_source_key, is_source_key_value, is_video_id, is_video_id_value,
};
use super::{
    authenticate_client, db_error, empty_response, invalid, json_ok, log_internal, not_found,
    parse_body_lenient, pool, r2_client, sha256_hex, take_user_rate_limit, to_iso_ms,
};

fn source_key_hash(req: &Request) -> Option<String> {
    let key = req.headers.get("source-key")?.to_str().ok()?;
    if is_source_key(key) {
        Some(sha256_hex(key))
    } else {
        None
    }
}

enum RegisterError {
    AlreadyClaimed,
    Db(DbError),
}

impl From<DbError> for RegisterError {
    fn from(error: DbError) -> Self {
        RegisterError::Db(error)
    }
}

// POST /api/sources — register a source, get the blob upload URL (§7.3).
pub async fn handle_register_source(state: Arc<AppState>, mut req: Request) -> Response<Body> {
    let body = match parse_body_lenient(&mut req, MAX_JSON_BODY_BYTES).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    if let Some(region) = refuse_storefront(body.as_ref()) {
        return region;
    }
    let user_id = match authenticate_client(&state, &req).await {
        Ok(user_id) => user_id,
        Err(response) => return response,
    };
    if let Some(limited) = take_user_rate_limit(&state, &user_id) {
        return limited;
    }
    if let Err(response) = require_consent(&state, &user_id).await {
        return response;
    }

    let video_id = body.as_ref().and_then(|b| b.get("video_id"));
    if !video_id.is_some_and(is_video_id_value) {
        return invalid("video_id must be 64-char lowercase hex", json!({})).into_response();
    }
    let video_id = video_id.and_then(Value::as_str).unwrap();
    let source_key = body.as_ref().and_then(|b| b.get("source_key"));
    if !source_key.is_some_and(is_source_key_value) {
        return invalid("source_key must be 43-char base64url", json!({})).into_response();
    }
    let source_key = source_key.and_then(Value::as_str).unwrap();
    let frame_count = body
        .as_ref()
        .and_then(|b| b.get("frame_count"))
        .and_then(as_js_integer);
    let Some(frame_count) = frame_count.filter(|n| *n > 0 && *n <= i32::MAX as i64) else {
        return invalid("frame_count must be a positive integer", json!({})).into_response();
    };
    let sample_rate = body
        .as_ref()
        .and_then(|b| b.get("sample_rate"))
        .and_then(Value::as_f64);
    let Some(sample_rate) = sample_rate.filter(|r| (1.0..=30.0).contains(r)) else {
        return invalid("sample_rate must be a number in 1..30", json!({})).into_response();
    };
    let keypoint_format = body
        .as_ref()
        .and_then(|b| b.get("keypoint_format"))
        .and_then(Value::as_str);
    if keypoint_format != Some("tkp1") {
        return ApiError::new(ErrorCode::UnsupportedFormat, "keypoint_format must be tkp1")
            .into_response();
    }
    let pose_engine = match body.as_ref().and_then(|b| b.get("pose_engine")) {
        None | Some(Value::Null) => crate::schema::DEFAULT_POSE_ENGINE,
        Some(Value::String(s)) if crate::schema::ALLOWED_POSE_ENGINES.contains(&s.as_str()) => {
            s.as_str()
        }
        Some(_) => {
            return invalid(
                "pose_engine must be one of movenet-mp-lightning-384, rtmpose-t-256x192, rtmpose-s-256x192",
                json!({}),
            )
            .into_response();
        }
    };
    if let Some(storefront) = invalid_storefront_country(body.as_ref()) {
        return storefront;
    }

    let key_hash = sha256_hex(source_key);
    let r2_key = canonical_key_for(video_id);
    // §4: full replace on re-contribution, except ownership (first writer
    // wins) and sha256 / ingested_at (owned by ingest). Existing row under
    // another key → 409.
    let video_id_owned = video_id.to_string();
    let key_hash_owned = key_hash.clone();
    let r2_key_owned = r2_key.clone();
    let pose_engine_owned = pose_engine.to_string();
    let user_id_owned = user_id.clone();
    let result = pool(&state)
        .transaction(move |tx| {
            let video_id = video_id_owned.clone();
            let key_hash = key_hash_owned.clone();
            let r2_key = r2_key_owned.clone();
            let pose_engine = pose_engine_owned.clone();
            let user_id = user_id_owned.clone();
            async move {
                let existing = tx.get("sources", [video_id.as_str()]).await?;
                let (inserted, sha256) = match existing {
                    None => {
                        tx.insert(
                            Insert::into("sources")
                                .set("id", video_id.as_str())
                                .set("source_key_hash", key_hash.as_str())
                                .set("frame_count", frame_count)
                                .set("sample_rate", sample_rate)
                                .set("keypoint_format", "tkp1")
                                .set("pose_engine", pose_engine.as_str())
                                .set("r2_key", r2_key.as_str())
                                .set("updated_at", now()),
                        )
                        .await?;
                        (true, None)
                    }
                    Some(row) => {
                        let stored_hash: String = row.get("source_key_hash")?;
                        if stored_hash != key_hash {
                            return Err(RegisterError::AlreadyClaimed);
                        }
                        let sha256: Option<String> = row.get("sha256")?;
                        tx.update(
                            Update::table("sources")
                                .key([video_id.as_str()])
                                .set("frame_count", frame_count)
                                .set("sample_rate", sample_rate)
                                .set("keypoint_format", "tkp1")
                                .set("pose_engine", pose_engine.as_str())
                                .set("r2_key", r2_key.as_str())
                                .set("updated_at", now()),
                        )
                        .await?;
                        (false, sha256)
                    }
                };
                tx.insert(
                    Insert::into("source_attribution")
                        .set("source_id", video_id.as_str())
                        .set("user_id", user_id.as_str())
                        .on_conflict_update(PRIMARY)
                        .update("user_id", excluded("user_id"))
                        .update("attributed_at", now()),
                )
                .await?;
                Ok::<_, RegisterError>((inserted, sha256))
            }
        })
        .await;
    let (inserted, sha256) = match result {
        Ok(pair) => pair,
        Err(RegisterError::AlreadyClaimed) => {
            return ApiError::new(
                ErrorCode::SourceAlreadyClaimed,
                "This source is already claimed under another key",
            )
            .into_response();
        }
        Err(RegisterError::Db(error)) => return db_error(error).into_response(),
    };

    // Contract with the ingest worker: the presigned upload URL MUST target
    // the staging key it polls.
    let upload = r2_client(&state).presign_put(&staging_key_for(video_id));
    json_response(
        if inserted {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        json!({
            "source_id": video_id,
            "r2_key": r2_key,
            "upload_url": upload.url,
            "upload_expires_at": to_iso_ms(upload.expires_at),
            "blob_present": sha256.is_some(),
        }),
    )
}

struct ClipRow {
    id: String,
    start_frame: i64,
    end_frame: i64,
    auto_detected: bool,
    proposal_model_version: Option<String>,
    suggested_names: Vec<String>,
    suggestions_withheld: bool,
    labels: Vec<Value>,
}

// GET /api/sources/:id — source with confirmed clips + labels (§7.3).
pub async fn handle_get_source(state: Arc<AppState>, req: Request) -> Response<Body> {
    if let Err(response) = authenticate_client(&state, &req).await {
        return response;
    }
    let Some(source_id) = req.params.get("id").cloned() else {
        return not_found().into_response();
    };
    if !is_video_id(&source_id) {
        return not_found().into_response();
    }
    let Some(key_hash) = source_key_hash(&req) else {
        return not_found().into_response();
    };

    let source_id_ref = source_id.as_str();
    let key_hash_ref = key_hash.as_str();
    let loaded = pool(&state)
        .read(|tx| async move {
            let source = tx
                .query_opt(
                    Query::table("sources")
                        .key([source_id_ref])
                        .filter(col("source_key_hash").eq(key_hash_ref))
                        .columns([
                            "id",
                            "frame_count",
                            "sample_rate",
                            "keypoint_format",
                            "pose_engine",
                            "sha256",
                            "created_at",
                            "updated_at",
                        ]),
                )
                .await?;
            let Some(source) = source else {
                return Ok::<_, DbError>(None);
            };

            let rows = tx
                .query(
                    Query::table("clips")
                        .alias("c")
                        .index("clips_source_id_idx", KeyRange::eq([source_id_ref]))
                        .left_join(
                            Query::table("labels")
                                .alias("l")
                                .index("labels_clip_trick_uniq", KeyRange::eq([col("c.id")])),
                        )
                        .select("id", col("c.id"))
                        .select("start_frame", col("c.start_frame"))
                        .select("end_frame", col("c.end_frame"))
                        .select("auto_detected", col("c.auto_detected"))
                        .select("proposal_model_version", col("c.proposal_model_version"))
                        .select("suggested_names", col("c.suggested_names"))
                        .select("suggestions_withheld", col("c.suggestions_withheld"))
                        .select("trick_name", col("l.trick_name"))
                        .select("origin", col("l.origin"))
                        .select("taxonomy_version", col("l.taxonomy_version"))
                        .select("label_created_at", col("l.created_at"))
                        .order_by(col("c.created_at").asc())
                        .order_by(col("c.id").asc())
                        .order_by(col("l.created_at").asc())
                        .order_by(col("l.trick_name").lower().asc()),
                )
                .await?;

            let mut clips: Vec<ClipRow> = Vec::new();
            // Clip id → position in `clips`, so the per-row lookup is
            // constant-time instead of scanning the clips once per joined row.
            let mut clip_index: HashMap<String, usize> = HashMap::new();
            for r in &rows {
                let id = r.get::<Uuid>("id")?.to_string();
                let idx = match clip_index.get(&id) {
                    Some(&idx) => idx,
                    None => {
                        clip_index.insert(id.clone(), clips.len());
                        clips.push(ClipRow {
                            id,
                            start_frame: r.get("start_frame")?,
                            end_frame: r.get("end_frame")?,
                            auto_detected: r.get("auto_detected")?,
                            proposal_model_version: r.get("proposal_model_version")?,
                            suggested_names: r.get("suggested_names")?,
                            suggestions_withheld: r.get("suggestions_withheld")?,
                            labels: Vec::new(),
                        });
                        clips.len() - 1
                    }
                };
                if let Some(trick_name) = r.get::<Option<String>>("trick_name")? {
                    let label_created_at = r
                        .get::<Option<Timestamp>>("label_created_at")?
                        .map(format_timestamp_ms);
                    clips[idx].labels.push(json!({
                        "name": trick_name,
                        "origin": r.get::<String>("origin")?,
                        "taxonomy_version": r.get::<i64>("taxonomy_version")?,
                        "created_at": label_created_at,
                    }));
                }
            }

            // The impact read (§7.3, §1.2.20): promoted model versions whose
            // training set held this source, oldest first; [] until a model
            // trains on it. Promoted = non-null promoted_at.
            let trained_rows = tx
                .query(
                    Query::table("model_training_sources")
                        .alias("mts")
                        .range(KeyRange::eq([source_id_ref]))
                        .join(
                            Query::table("models")
                                .alias("m")
                                .index(
                                    "models_version_key",
                                    KeyRange::eq([col("mts.model_version")]),
                                )
                                .filter(col("m.promoted_at").is_not_null()),
                        )
                        .order_by(col("m.promoted_at").asc())
                        .select("version", col("m.version")),
                )
                .await?;
            let mut trained = Vec::with_capacity(trained_rows.len());
            for r in &trained_rows {
                trained.push(r.get::<String>("version")?);
            }

            let sample_rate: f64 = source.get("sample_rate")?;
            let created_at = format_timestamp_ms(source.get::<Timestamp>("created_at")?);
            let updated_at = format_timestamp_ms(source.get::<Timestamp>("updated_at")?);
            let payload = json!({
                "source": {
                    "id": source.get::<String>("id")?,
                    "frame_count": source.get::<i64>("frame_count")?,
                    "sample_rate": sample_rate,
                    "keypoint_format": source.get::<String>("keypoint_format")?,
                    "pose_engine": source.get::<String>("pose_engine")?,
                    "sha256": source.get::<Option<String>>("sha256")?,
                    "trained_in": trained,
                    "created_at": created_at,
                    "updated_at": updated_at,
                },
                "clips": clips.iter().map(|c| json!({
                    "id": c.id,
                    "start_frame": c.start_frame,
                    "end_frame": c.end_frame,
                    "auto_detected": c.auto_detected,
                    "proposal_model_version": c.proposal_model_version,
                    "suggested_names": c.suggested_names,
                    "suggestions_withheld": c.suggestions_withheld,
                    "labels": c.labels,
                })).collect::<Vec<_>>(),
            });
            Ok(Some(payload))
        })
        .await;

    match loaded {
        Ok(Some(payload)) => json_ok(payload),
        Ok(None) => not_found().into_response(),
        Err(error) => db_error(error).into_response(),
    }
}

// GET /api/sources/:id/pose — owner-only pose blob download (§7.3).
pub async fn handle_get_source_pose(state: Arc<AppState>, req: Request) -> Response<Body> {
    if let Err(response) = authenticate_client(&state, &req).await {
        return response;
    }
    let Some(source_id) = req.params.get("id").cloned() else {
        return not_found().into_response();
    };
    if !is_video_id(&source_id) {
        return not_found().into_response();
    }
    let Some(key_hash) = source_key_hash(&req) else {
        return not_found().into_response();
    };
    let source = pool(&state)
        .query_opt(
            Query::table("sources")
                .key([source_id.as_str()])
                .filter(col("source_key_hash").eq(key_hash.as_str()))
                .columns(["r2_key", "sha256"]),
        )
        .await;
    let source = match source {
        Ok(Some(row)) => row,
        Ok(None) => return not_found().into_response(),
        Err(error) => return db_error(error).into_response(),
    };
    let sha256: Option<String> = match source.get("sha256") {
        Ok(value) => value,
        Err(error) => return db_error(error).into_response(),
    };
    if sha256.is_none() {
        return ApiError::new(ErrorCode::BlobMissing, "The pose blob is not ingested yet")
            .into_response();
    }
    let r2_key: String = match source.get("r2_key") {
        Ok(value) => value,
        Err(error) => return db_error(error).into_response(),
    };
    let download = r2_client(&state).presign_get(&r2_key);
    json_ok(json!({
        "url": download.url,
        "expires_at": to_iso_ms(download.expires_at),
    }))
}

// DELETE /api/sources/:id — owner-only hard delete (§7.3).
pub async fn handle_delete_source(state: Arc<AppState>, req: Request) -> Response<Body> {
    if let Err(response) = authenticate_client(&state, &req).await {
        return response;
    }
    let Some(source_id) = req.params.get("id").cloned() else {
        return not_found().into_response();
    };
    if !is_video_id(&source_id) {
        return not_found().into_response();
    }
    let Some(key_hash) = source_key_hash(&req) else {
        return not_found().into_response();
    };
    // R2 first, then the row (§7.3 DELETE /api/account order): if either
    // delete throws, the source row survives so the client can retry the
    // whole delete — DELETE is idempotent, so the retry deletes both blobs
    // and then the row.
    let source = pool(&state)
        .query_opt(
            Query::table("sources")
                .key([source_id.as_str()])
                .filter(col("source_key_hash").eq(key_hash.as_str()))
                .columns(["r2_key"]),
        )
        .await;
    let source = match source {
        Ok(Some(row)) => row,
        Ok(None) => return not_found().into_response(),
        Err(error) => return db_error(error).into_response(),
    };
    let r2_key: String = match source.get("r2_key") {
        Ok(value) => value,
        Err(error) => return db_error(error).into_response(),
    };
    let r2 = r2_client(&state);
    // The second delete runs only when the first succeeded; either
    // failure is logged and keeps the row so the client can retry.
    let deleted = match r2.delete_object(&r2_key).await {
        Err(error) => Err(error),
        Ok(()) => r2.delete_object(&staging_key_for(&source_id)).await,
    };
    if let Err(error) = deleted {
        log_internal(error);
        return ApiError::new(
            ErrorCode::Internal,
            "Could not delete the stored blob; retry later",
        )
        .into_response();
    }
    if let Err(error) = pool(&state)
        .delete(Delete::from("sources").key([source_id.as_str()]))
        .await
    {
        return db_error(error).into_response();
    }
    empty_response(StatusCode::NO_CONTENT)
}
