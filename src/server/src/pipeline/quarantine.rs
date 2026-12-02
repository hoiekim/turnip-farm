//! Anti-poisoning quarantine (`src/quarantine.ts`, BACKEND_DESIGN.md §3, §6;
//! TRAINING_DESIGN.md §7).
//!
//! `POST /api/quarantine` — the pipeline reports the sources a regressing
//! nightly run ingested: {source_ids, reason, metrics}. Ids that already
//! have an open quarantine are a no-op (the data_quarantine_open_uniq
//! partial index enforces one open row per source), so resubmission is
//! safe. The id list comes from a since=<watermark> export pull the
//! pipeline takes after the dataset pull — the farm doesn't know the
//! pipeline's watermark, so a farm-side time window would disagree with
//! the Discord alert (maintainer decision 2026-10-14).
//!
//! `POST /api/quarantine/:source_id/release` — the maintainer's review queue
//! marks a row released: the source rejoins the export on the next pull.
//! `POST /api/quarantine/:source_id/purge` — marks it purged AND hard-deletes
//! the source row (cascades to clips/labels; the R2 blob is deleted too,
//! §1.2.3), so poisoned data is gone entirely rather than merely excluded.

use std::sync::Arc;

use crate::errors::{ApiError, Body, ErrorCode};
use crate::pipeline::{
    authenticate_pipeline, checkout, db_error, is_video_id, js_len, js_trim, r2_client,
    run_handler,
};
use crate::r2::staging_key_for;
use crate::server::{body_cap_for, read_json_body, AppState, BodyError, Request};
use hyper::Response;

const MAX_SOURCE_IDS: usize = 10_000;
/// MAX_SOURCE_IDS quoted ids at 67 bytes each, plus the reason and metrics.
pub const MAX_QUARANTINE_BODY_BYTES: usize = 1024 * 1024;
const MAX_REASON_LEN: usize = 1000;

fn not_found() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "Not found")
}

fn invalid(message: impl Into<String>, details: serde_json::Value) -> ApiError {
    ApiError::with_details(ErrorCode::ValidationError, message, details)
}

struct QuarantineInput {
    source_ids: Vec<String>,
    reason: String,
    metrics: serde_json::Value,
}

fn read_quarantine_input(body: &serde_json::Value) -> Result<QuarantineInput, ApiError> {
    let object = body
        .as_object()
        .ok_or_else(|| invalid("body must be a JSON object", serde_json::json!({})))?;
    let source_ids = match object.get("source_ids") {
        Some(serde_json::Value::Array(ids))
            if !ids.is_empty() && ids.len() <= MAX_SOURCE_IDS =>
        {
            let mut seen: Vec<String> = Vec::with_capacity(ids.len());
            for id in ids {
                match id.as_str() {
                    Some(id) if is_video_id(id) => {
                        if !seen.iter().any(|seen| seen == id) {
                            seen.push(id.to_string());
                        }
                    }
                    _ => {
                        return Err(invalid(
                            "source_ids must be 64-char lowercase hex video ids",
                            serde_json::json!({ "id": id }),
                        ));
                    }
                }
            }
            seen
        }
        _ => {
            return Err(invalid(
                "source_ids must be a non-empty array",
                serde_json::json!({ "max": MAX_SOURCE_IDS }),
            ));
        }
    };
    let reason = match object.get("reason") {
        Some(serde_json::Value::String(reason))
            if !js_trim(reason).is_empty() && js_len(reason) <= MAX_REASON_LEN =>
        {
            js_trim(reason).to_string()
        }
        _ => {
            return Err(invalid(
                "reason must be a non-empty string",
                serde_json::json!({ "maxLength": MAX_REASON_LEN }),
            ));
        }
    };
    let metrics = match object.get("metrics") {
        None => serde_json::Value::Null,
        Some(value) if value.is_null() || value.is_object() => value.clone(),
        Some(_) => {
            return Err(invalid(
                "metrics must be a JSON object or null",
                serde_json::json!({}),
            ));
        }
    };
    Ok(QuarantineInput {
        source_ids,
        reason,
        metrics,
    })
}

/// `POST /api/quarantine` — quarantine the reported sources.
pub async fn handle_post_quarantine(state: Arc<AppState>, request: Request) -> Response<Body> {
    if let Some(response) = authenticate_pipeline(&state, &request) {
        return response;
    }
    run_handler(post_quarantine(state, request)).await
}

async fn post_quarantine(state: Arc<AppState>, mut request: Request) -> Result<Response<Body>, BodyError> {
    let cap = body_cap_for(&request.method, &request.path);
    let body = read_json_body(&mut request, cap).await?;
    let input = read_quarantine_input(&body)?;
    // The JSON text, null included: Bun stores `${metricsJson}::text::jsonb`
    // (`src/quarantine.ts`), so null metrics is the jsonb value `null`
    // (`metrics::text` reads back as "null"), not SQL NULL.
    let metrics_json = serde_json::to_string(&input.metrics).map_err(|_| ApiError::internal())?;
    let mut client = checkout(&state.pool).await?;
    let tx = client.transaction().await.map_err(db_error)?;
    let mut quarantined: Vec<String> = Vec::new();
    let mut already_open: Vec<String> = Vec::new();
    let mut unknown: Vec<String> = Vec::new();
    for id in &input.source_ids {
        let source = tx
            .query_opt("SELECT id FROM sources WHERE id = $1", &[id])
            .await
            .map_err(db_error)?;
        if source.is_none() {
            // Reported, not fatal: a source can be owner-deleted between the
            // pipeline's export pull and this call, and quarantining a deleted
            // source is meaningless.
            unknown.push(id.clone());
            continue;
        }
        let inserted = tx
            .query_opt(
                "INSERT INTO data_quarantine (source_id, reason, metrics) \
                 VALUES ($1, $2, $3::text::jsonb) \
                 ON CONFLICT (source_id) WHERE resolved_at IS NULL DO NOTHING \
                 RETURNING id",
                &[id, &input.reason, &metrics_json],
            )
            .await
            .map_err(db_error)?;
        if inserted.is_some() {
            quarantined.push(id.clone());
        } else {
            already_open.push(id.clone());
        }
    }
    tx.commit().await.map_err(db_error)?;
    Ok(crate::errors::json_response(
        http::StatusCode::OK,
        serde_json::json!({
            "quarantined": quarantined,
            "already_open": already_open,
            "unknown": unknown,
        }),
    ))
}

/// `POST /api/quarantine/:id/release` — mark the open row released.
pub async fn handle_release_quarantine(state: Arc<AppState>, request: Request) -> Response<Body> {
    // The id shape is checked before the pipeline key: a bad id is not a
    // route the pipeline knows, so it answers 404 even without a key.
    if !request.params.get("id").is_some_and(|id| is_video_id(id)) {
        return not_found().into_response();
    }
    if let Some(response) = authenticate_pipeline(&state, &request) {
        return response;
    }
    run_handler(release_quarantine(state, request)).await
}

async fn release_quarantine(
    state: Arc<AppState>,
    request: Request,
) -> Result<Response<Body>, ApiError> {
    let source_id = request.params.get("id").cloned().unwrap_or_default();
    if !is_video_id(&source_id) {
        return Err(not_found());
    }
    let client = checkout(&state.pool).await?;
    let row = client
        .query_opt(
            "UPDATE data_quarantine \
             SET resolved_at = now(), resolution = 'released' \
             WHERE source_id = $1 AND resolved_at IS NULL \
             RETURNING id",
            &[&source_id],
        )
        .await
        .map_err(db_error)?;
    if row.is_none() {
        return Err(not_found());
    }
    Ok(crate::errors::json_response(
        http::StatusCode::OK,
        serde_json::json!({ "source_id": source_id, "resolution": "released" }),
    ))
}

/// `POST /api/quarantine/:id/purge` — mark the row purged and hard-delete
/// the source (cascades to clips/labels; both R2 blobs deleted too).
pub async fn handle_purge_quarantine(state: Arc<AppState>, request: Request) -> Response<Body> {
    // The id shape is checked before the pipeline key: a bad id is not a
    // route the pipeline knows, so it answers 404 even without a key.
    if !request.params.get("id").is_some_and(|id| is_video_id(id)) {
        return not_found().into_response();
    }
    if let Some(response) = authenticate_pipeline(&state, &request) {
        return response;
    }
    run_handler(purge_quarantine(state, request)).await
}

async fn purge_quarantine(
    state: Arc<AppState>,
    request: Request,
) -> Result<Response<Body>, ApiError> {
    let source_id = request.params.get("id").cloned().unwrap_or_default();
    if !is_video_id(&source_id) {
        return Err(not_found());
    }
    let mut client = checkout(&state.pool).await?;
    let quarantine = client
        .query_opt(
            "SELECT id FROM data_quarantine WHERE source_id = $1 AND resolved_at IS NULL",
            &[&source_id],
        )
        .await
        .map_err(db_error)?;
    if quarantine.is_none() {
        return Err(not_found());
    }
    let source = client
        .query_opt("SELECT r2_key FROM sources WHERE id = $1", &[&source_id])
        .await
        .map_err(db_error)?;
    let Some(source) = source else {
        return Err(not_found());
    };
    let r2_key: String = source.get("r2_key");

    // R2 first, then the row (the DELETE /api/sources/:id order): if either
    // delete throws, the source row survives so the call can be retried.
    let r2 = r2_client(&state);
    if r2.delete_object(&r2_key).await.is_err()
        || r2.delete_object(&staging_key_for(&source_id)).await.is_err()
    {
        return Err(ApiError::new(
            ErrorCode::Internal,
            "Could not delete the stored blob; retry later",
        ));
    }
    let tx = client.transaction().await.map_err(db_error)?;
    // The purge transition, then the hard delete (§1.2.3): the source row
    // is gone entirely, and the quarantine row cascades with it — a purged
    // source has nothing left to exclude.
    tx.execute(
        "UPDATE data_quarantine \
         SET resolved_at = now(), resolution = 'purged' \
         WHERE source_id = $1 AND resolved_at IS NULL",
        &[&source_id],
    )
    .await
    .map_err(db_error)?;
    tx.execute("DELETE FROM sources WHERE id = $1", &[&source_id])
        .await
        .map_err(db_error)?;
    tx.commit().await.map_err(db_error)?;
    let mut response = Response::new(crate::errors::empty());
    *response.status_mut() = http::StatusCode::NO_CONTENT;
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn good_id() -> String {
        "a".repeat(64)
    }

    fn expect_err(body: serde_json::Value) -> (String, serde_json::Value) {
        match read_quarantine_input(&body) {
            Ok(_) => panic!("expected a validation error for {body:?}"),
            Err(error) => (error.message, error.details),
        }
    }

    #[test]
    fn quarantine_input_validation() {
        let id = good_id();
        assert_eq!(
            expect_err(serde_json::json!({ "source_ids": [], "reason": "x" })),
            (
                "source_ids must be a non-empty array".to_string(),
                serde_json::json!({ "max": 10000 })
            )
        );
        assert_eq!(
            expect_err(serde_json::json!({ "reason": "x" })),
            (
                "source_ids must be a non-empty array".to_string(),
                serde_json::json!({ "max": 10000 })
            )
        );
        assert_eq!(
            expect_err(serde_json::json!({ "source_ids": ["not-an-id"], "reason": "x" })),
            (
                "source_ids must be 64-char lowercase hex video ids".to_string(),
                serde_json::json!({ "id": "not-an-id" })
            )
        );
        assert_eq!(
            expect_err(serde_json::json!({ "source_ids": [id], "reason": "   " })),
            (
                "reason must be a non-empty string".to_string(),
                serde_json::json!({ "maxLength": 1000 })
            )
        );
        assert_eq!(
            expect_err(serde_json::json!({ "source_ids": [id], "reason": "x", "metrics": "nope" })),
            (
                "metrics must be a JSON object or null".to_string(),
                serde_json::json!({})
            )
        );
        assert_eq!(
            expect_err(serde_json::json!({ "source_ids": [id], "reason": "x", "metrics": [1] })),
            (
                "metrics must be a JSON object or null".to_string(),
                serde_json::json!({})
            )
        );
        // Dupes dedupe, the reason is trimmed, metrics default to null.
        let input = read_quarantine_input(
            &serde_json::json!({ "source_ids": [id, id], "reason": "  regression  " }),
        )
        .unwrap();
        assert_eq!(input.source_ids, vec![good_id()]);
        assert_eq!(input.reason, "regression");
        assert_eq!(input.metrics, serde_json::Value::Null);
        // The length cap counts UTF-16 code units, not bytes: 600 é's
        // are 1200 bytes but 600 chars, so they fit in the 1000 cap.
        let input = read_quarantine_input(
            &serde_json::json!({ "source_ids": [id], "reason": "é".repeat(600) }),
        )
        .unwrap();
        assert_eq!(input.reason.chars().count(), 600);
        // A reason of only U+FEFF is blank to JS trim, so it is rejected.
        assert_eq!(
            expect_err(
                serde_json::json!({ "source_ids": [id], "reason": "\u{feff}" })
            ),
            (
                "reason must be a non-empty string".to_string(),
                serde_json::json!({ "maxLength": 1000 })
            )
        );
    }
}
