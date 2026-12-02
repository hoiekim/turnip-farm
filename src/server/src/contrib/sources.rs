//! Contribution: sources (BACKEND_DESIGN.md §7.3), a port of
//! `src/contrib/sources.ts`. Ownership is a per-source key (§1.2.13); a
//! missing or wrong key is 404, never 403, so source IDs are not an
//! ownership oracle (§7.2). Every write upserts source_attribution in the
//! same transaction (§4). Logs never carry user/session IDs next to source
//! IDs, nor source keys (§8).

use std::collections::HashMap;
use std::sync::Arc;

use http::StatusCode;
use serde_json::{json, Value};

use crate::errors::{json_response, ApiError, Body, ErrorCode};
use crate::pipeline::db_error;
use crate::r2::{canonical_key_for, staging_key_for};
use crate::server::{AppState, Request, MAX_JSON_BODY_BYTES};
use hyper::Response;

use super::consent::require_consent;
use super::region::{invalid_storefront_country, refuse_storefront};
use super::validate::{
    as_js_integer, is_source_key, is_source_key_value, is_video_id, is_video_id_value,
};
use super::{
    authenticate_client, empty_response, invalid, json_ok, log_internal, not_found,
    parse_body_lenient, pool_client, r2_client, sha256_hex, take_user_rate_limit, to_iso_ms,
};

fn source_key_hash(req: &Request) -> Option<String> {
    let key = req.headers.get("source-key")?.to_str().ok()?;
    if is_source_key(key) {
        Some(sha256_hex(key))
    } else {
        None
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
    if let Some(storefront) = invalid_storefront_country(body.as_ref()) {
        return storefront;
    }

    let key_hash = sha256_hex(source_key);
    let r2_key = canonical_key_for(video_id);
    let mut client = match pool_client(&state).await {
        Ok(client) => client,
        Err(error) => return error.into_response(),
    };
    let tx = match client.transaction().await {
        Ok(tx) => tx,
        Err(error) => return db_error(error).into_response(),
    };
    // §4: full replace on re-contribution, except ownership (first writer
    // wins) and sha256 (owned by ingest). No row → claimed under another
    // key → 409.
    let row = tx
        .query_opt(
            "INSERT INTO sources \
               (id, source_key_hash, frame_count, sample_rate, keypoint_format, r2_key, updated_at) \
             VALUES ($1, $2, $3, $4, 'tkp1', $5, now()) \
             ON CONFLICT (id) DO UPDATE SET \
               frame_count = EXCLUDED.frame_count, \
               sample_rate = EXCLUDED.sample_rate, \
               keypoint_format = EXCLUDED.keypoint_format, \
               r2_key = EXCLUDED.r2_key, \
               updated_at = now() \
             WHERE sources.source_key_hash = EXCLUDED.source_key_hash \
             RETURNING (xmax = 0) AS inserted, sha256",
            &[
                &video_id,
                &key_hash,
                &(frame_count as i32),
                &(sample_rate as f32),
                &r2_key,
            ],
        )
        .await;
    let row = match row {
        Ok(row) => row,
        Err(error) => return db_error(error).into_response(),
    };
    let Some(row) = row else {
        return ApiError::new(
            ErrorCode::SourceAlreadyClaimed,
            "This source is already claimed under another key",
        )
        .into_response();
    };
    let inserted: bool = row.get("inserted");
    let sha256: Option<String> = row.get("sha256");
    if let Err(error) = tx
        .execute(
            "INSERT INTO source_attribution (source_id, user_id) VALUES ($1, $2) \
             ON CONFLICT (source_id) DO UPDATE SET user_id = EXCLUDED.user_id, attributed_at = now()",
            &[&video_id, &user_id],
        )
        .await
    {
        return db_error(error).into_response();
    }
    if let Err(error) = tx.commit().await {
        return db_error(error).into_response();
    }

    // Cross-PR contract with the ingest worker: the presigned upload URL
    // MUST target the staging key it polls.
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
    start_frame: i32,
    end_frame: i32,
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
    let client = match pool_client(&state).await {
        Ok(client) => client,
        Err(error) => return error.into_response(),
    };
    let source = client
        .query_opt(
            "SELECT id, frame_count, sample_rate, keypoint_format, sha256, \
             to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') AS created_at, \
             to_char(updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') AS updated_at \
             FROM sources WHERE id = $1 AND source_key_hash = $2",
            &[&source_id, &key_hash],
        )
        .await;
    let source = match source {
        Ok(Some(row)) => row,
        Ok(None) => return not_found().into_response(),
        Err(error) => return db_error(error).into_response(),
    };

    let rows = client
        .query(
            "SELECT c.id::text AS id, c.start_frame, c.end_frame, c.auto_detected, \
             c.proposal_model_version, c.suggested_names, c.suggestions_withheld, \
             l.trick_name, l.origin, l.taxonomy_version, \
             to_char(l.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') AS label_created_at \
             FROM clips c LEFT JOIN labels l ON l.clip_id = c.id \
             WHERE c.source_id = $1 \
             ORDER BY c.created_at, c.id, l.created_at, lower(l.trick_name)",
            &[&source_id],
        )
        .await;
    let rows = match rows {
        Ok(rows) => rows,
        Err(error) => return db_error(error).into_response(),
    };
    let mut clips: Vec<ClipRow> = Vec::new();
    // Clip id → position in `clips`, so the per-row lookup is
    // constant-time instead of scanning the clips once per joined row.
    let mut clip_index: HashMap<String, usize> = HashMap::new();
    for r in &rows {
        let id: String = r.get("id");
        let idx = match clip_index.get(&id) {
            Some(&idx) => idx,
            None => {
                clip_index.insert(id.clone(), clips.len());
                clips.push(ClipRow {
                    id,
                    start_frame: r.get("start_frame"),
                    end_frame: r.get("end_frame"),
                    auto_detected: r.get("auto_detected"),
                    proposal_model_version: r.get("proposal_model_version"),
                    suggested_names: r.get("suggested_names"),
                    suggestions_withheld: r.get("suggestions_withheld"),
                    labels: Vec::new(),
                });
                clips.len() - 1
            }
        };
        if let Some(trick_name) = r.get::<_, Option<String>>("trick_name") {
            clips[idx].labels.push(json!({
                "name": trick_name,
                "origin": r.get::<_, String>("origin"),
                "taxonomy_version": r.get::<_, i32>("taxonomy_version"),
                "created_at": r.get::<_, Option<String>>("label_created_at"),
            }));
        }
    }

    // The impact read (§7.3, §1.2.20): promoted model versions whose
    // training set held this source, oldest first; [] until a model
    // trains on it. Promoted = non-null promoted_at.
    let trained = client
        .query(
            "SELECT m.version FROM model_training_sources mts \
             JOIN models m ON m.version = mts.model_version \
             WHERE mts.source_id = $1 AND m.promoted_at IS NOT NULL \
             ORDER BY m.promoted_at ASC",
            &[&source_id],
        )
        .await;
    let trained = match trained {
        Ok(rows) => rows
            .iter()
            .map(|r| r.get::<_, String>("version"))
            .collect::<Vec<_>>(),
        Err(error) => return db_error(error).into_response(),
    };

    let sample_rate: f32 = source.get("sample_rate");
    json_ok(json!({
        "source": {
            "id": source.get::<_, String>("id"),
            "frame_count": source.get::<_, i32>("frame_count"),
            "sample_rate": sample_rate,
            "keypoint_format": source.get::<_, String>("keypoint_format"),
            "sha256": source.get::<_, Option<String>>("sha256"),
            "trained_in": trained,
            "created_at": source.get::<_, String>("created_at"),
            "updated_at": source.get::<_, String>("updated_at"),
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
    }))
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
    let client = match pool_client(&state).await {
        Ok(client) => client,
        Err(error) => return error.into_response(),
    };
    let source = client
        .query_opt(
            "SELECT r2_key, sha256 FROM sources WHERE id = $1 AND source_key_hash = $2",
            &[&source_id, &key_hash],
        )
        .await;
    let source = match source {
        Ok(Some(row)) => row,
        Ok(None) => return not_found().into_response(),
        Err(error) => return db_error(error).into_response(),
    };
    if source.get::<_, Option<String>>("sha256").is_none() {
        return ApiError::new(ErrorCode::BlobMissing, "The pose blob is not ingested yet")
            .into_response();
    }
    let download = r2_client(&state).presign_get(&source.get::<_, String>("r2_key"));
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
    let client = match pool_client(&state).await {
        Ok(client) => client,
        Err(error) => return error.into_response(),
    };
    // R2 first, then the row (§7.3 DELETE /api/account order): if either
    // delete throws, the source row survives so the client can retry the
    // whole delete — DELETE is idempotent, so the retry deletes both blobs
    // and then the row.
    let source = client
        .query_opt(
            "SELECT r2_key FROM sources WHERE id = $1 AND source_key_hash = $2",
            &[&source_id, &key_hash],
        )
        .await;
    let source = match source {
        Ok(Some(row)) => row,
        Ok(None) => return not_found().into_response(),
        Err(error) => return db_error(error).into_response(),
    };
    let r2_key: String = source.get("r2_key");
    // Release the first checkout before the R2 deletes and the second
    // checkout below: holding it would hold two pooled connections at
    // once while the R2 deletes run, and enough concurrent deletes could
    // exhaust the pool.
    drop(client);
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
    let mut client = match pool_client(&state).await {
        Ok(client) => client,
        Err(error) => return error.into_response(),
    };
    let tx = match client.transaction().await {
        Ok(tx) => tx,
        Err(error) => return db_error(error).into_response(),
    };
    if let Err(error) = tx
        .execute("DELETE FROM sources WHERE id = $1", &[&source_id])
        .await
    {
        return db_error(error).into_response();
    }
    if let Err(error) = tx.commit().await {
        return db_error(error).into_response();
    }
    empty_response(StatusCode::NO_CONTENT)
}
