//! Contribution: clips + labels (BACKEND_DESIGN.md §4, §5, §7.3), a port
//! of `src/contrib/clips.ts`. Batch and single-clip writes converge on one
//! primitive: replace the label set of a clip, inside the same transaction
//! as the clip upserts, so a batch is all-or-nothing (§5). Blob
//! verification is per distinct source in the batch (§1.2.10) and runs
//! BEFORE the transaction: the R2 fetch is network I/O that must not hold
//! a DB connection. The blob is hashed as it streams, never held whole,
//! and the read stops at MAX_CANONICAL_BLOB_BYTES. NULL digest → 422
//! BLOB_MISSING, digest mismatch against the stored bytes → 422
//! BLOB_DIGEST_MISMATCH, blob over the cap → 422 BLOB_TOO_LARGE.
//!
//! **Clip-row lock (Rust only):** the Bun `replaceLabelSet` does DELETE +
//! INSERT with no clip-row lock, so concurrent identical label replaces
//! on one clip collide on `labels_clip_trick_uniq` and the losers answer
//! 500. The Rust implementation locks the clip row (`SELECT ... FOR
//! UPDATE` on the clip, inside the transaction) before the DELETE, so
//! concurrent replaces serialize and every one answers 200.

use std::collections::BTreeMap;
use std::sync::Arc;

use futures::StreamExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio_postgres::Transaction;

use crate::errors::{ApiError, Body, ErrorCode};
use crate::pipeline::db_error;
use crate::r2::{R2Error, MAX_CANONICAL_BLOB_BYTES};
use crate::server::{AppState, Request, MAX_CLIPS_BODY_BYTES, MAX_JSON_BODY_BYTES};
use hyper::Response;

use super::consent::require_consent;
use super::labels::{unknown_label_response, unknown_names, vocabulary};
use super::validate::{
    as_js_integer, is_source_key_value, is_uuid, is_uuid_value, is_video_id_value,
    provenance_problem, read_labels, read_provenance, Label, Provenance,
};
use super::{
    authenticate_client, internal, invalid, json_ok, not_found, parse_body_lenient, pool_client,
    r2_client, sha256_hex, take_blob_verification_slot, take_user_rate_limit,
    BLOB_VERIFICATION_RETRY_AFTER_S,
};

fn rate_limited_slots() -> Response<Body> {
    ApiError::rate_limited(BLOB_VERIFICATION_RETRY_AFTER_S).into_response()
}

struct ClipInput {
    clip_id: String,
    source_id: String,
    source_key: String,
    start_frame: i64,
    end_frame: i64,
    auto_detected: bool,
    proposal_model_version: Option<String>,
    suggested_names: Vec<String>,
    suggestions_withheld: bool,
    labels: Vec<Label>,
}

fn clip_invalid(index: usize, field: &str, message: &str) -> ApiError {
    invalid(
        format!("clips[{index}].{field}: {message}"),
        json!({ "index": index, "field": field }),
    )
}

fn read_clip_input(raw: &Value, index: usize) -> Result<ClipInput, ApiError> {
    let fail = |field: &str, message: &str| clip_invalid(index, field, message);
    let Some(c) = raw.as_object() else {
        return Err(fail("", "must be an object"));
    };
    let clip_id = c.get("clip_id");
    if !clip_id.is_some_and(is_uuid_value) {
        return Err(fail("clip_id", "must be a uuid"));
    }
    let source_id = c.get("source_id");
    if !source_id.is_some_and(is_video_id_value) {
        return Err(fail("source_id", "must be 64-char lowercase hex"));
    }
    let source_key = c.get("source_key");
    if !source_key.is_some_and(is_source_key_value) {
        return Err(fail("source_key", "must be 43-char base64url"));
    }
    let start_frame = c.get("start_frame").and_then(as_js_integer);
    let Some(start_frame) = start_frame.filter(|n| *n >= 0) else {
        return Err(fail("start_frame", "must be an integer >= 0"));
    };
    let end_frame = c.get("end_frame").and_then(as_js_integer);
    let Some(end_frame) = end_frame.filter(|n| *n > start_frame) else {
        return Err(fail("end_frame", "must be an integer > start_frame"));
    };
    let auto_detected = c.get("auto_detected").and_then(Value::as_bool);
    let Some(auto_detected) = auto_detected else {
        return Err(fail("auto_detected", "must be a boolean"));
    };
    // `labels` is optional per clip and may be [] (clears the set).
    let labels = match c.get("labels") {
        None => Vec::new(),
        Some(raw_labels) => match read_labels(raw_labels) {
            Ok(labels) => labels,
            Err((path, error)) => {
                return Err(fail(&format!("labels{path}"), &error));
            }
        },
    };
    let provenance = match read_provenance(c) {
        Ok(provenance) => provenance,
        Err((field, error)) => return Err(fail(&field, &error)),
    };
    if let Some((field, error)) = provenance_problem(&provenance, &labels) {
        return Err(fail(&field, &error));
    }
    Ok(ClipInput {
        clip_id: clip_id.and_then(Value::as_str).unwrap().to_string(),
        source_id: source_id.and_then(Value::as_str).unwrap().to_string(),
        source_key: source_key.and_then(Value::as_str).unwrap().to_string(),
        start_frame,
        end_frame,
        auto_detected,
        proposal_model_version: provenance.proposal_model_version,
        suggested_names: provenance.suggested_names,
        suggestions_withheld: provenance.suggestions_withheld,
        labels,
    })
}

/// Replace one clip's label set inside `tx`: DELETE the stored set, then
/// INSERT the new one. Callers hold the clip-row lock (the batch upsert
/// takes it via `INSERT ... ON CONFLICT DO UPDATE`; the single-clip
/// endpoint takes it with `SELECT ... FOR UPDATE`), so two concurrent
/// replaces on one clip serialize instead of colliding on
/// `labels_clip_trick_uniq`.
async fn replace_label_set(
    tx: &Transaction<'_>,
    clip_id: &str,
    labels: &[Label],
    taxonomy_version: i32,
) -> Result<(), ApiError> {
    // Clip ids are validated as UUID v4 before any call here, so this
    // parse cannot fail; the Uuid value is what tokio-postgres binds to a
    // uuid parameter (a &str cannot — WrongType — without with-uuid-1).
    let clip_uuid = uuid::Uuid::parse_str(clip_id)
        .expect("clip ids are validated UUIDs before replace_label_set");
    tx.execute("DELETE FROM labels WHERE clip_id = $1::uuid", &[&clip_uuid])
        .await
        .map_err(db_error)?;
    for label in labels {
        tx.execute(
            "INSERT INTO labels (clip_id, trick_name, origin, taxonomy_version) \
             VALUES ($1::uuid, $2, $3, $4)",
            &[&clip_uuid, &label.name, &label.origin, &taxonomy_version],
        )
        .await
        .map_err(db_error)?;
    }
    Ok(())
}

async fn record_attribution(
    tx: &Transaction<'_>,
    source_id: &str,
    user_id: &str,
) -> Result<(), ApiError> {
    tx.execute(
        "INSERT INTO source_attribution (source_id, user_id) VALUES ($1, $2) \
         ON CONFLICT (source_id) DO UPDATE SET user_id = EXCLUDED.user_id, attributed_at = now()",
        &[&source_id, &user_id],
    )
    .await
    .map_err(db_error)?;
    Ok(())
}

struct SourceInfo {
    frame_count: i32,
    sha256: Option<String>,
    r2_key: String,
}

// POST /api/clips — batch upsert clips + replace their label sets (§7.3).
pub async fn handle_post_clips(state: Arc<AppState>, mut req: Request) -> Response<Body> {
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

    let body = match parse_body_lenient(&mut req, MAX_CLIPS_BODY_BYTES).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    let Some(clips_raw) = body
        .as_ref()
        .and_then(|b| b.get("clips"))
        .and_then(Value::as_array)
    else {
        return invalid("clips must be an array", json!({})).into_response();
    };
    let mut inputs: Vec<ClipInput> = Vec::with_capacity(clips_raw.len());
    for (i, raw) in clips_raw.iter().enumerate() {
        match read_clip_input(raw, i) {
            Ok(clip) => inputs.push(clip),
            Err(error) => return error.into_response(),
        }
    }

    // Only vocabulary names (§1.2.25): the first clip with an unknown name
    // fails the batch, before anything is read or written.
    let vocab = match vocabulary(&state).await {
        Ok(vocab) => vocab,
        Err(error) => return error.into_response(),
    };
    for (i, input) in inputs.iter().enumerate() {
        let names: Vec<&str> = input.labels.iter().map(|l| l.name.as_str()).collect();
        let unknown = unknown_names(&vocab, &names);
        if !unknown.is_empty() {
            return unknown_label_response(unknown, json!({ "index": i })).into_response();
        }
    }

    // 1. Sources exist and keys match; existing clips stay on their source.
    //    Read-only and outside any transaction: step 3 fetches blob bytes
    //    over the network, and that I/O must not hold a DB connection.
    let mut sources: BTreeMap<String, SourceInfo> = BTreeMap::new();
    // First-seen source order (BTreeMap sorts; the blob loop needs
    // insertion order, tracked separately).
    let mut source_order: Vec<String> = Vec::new();
    let client = match pool_client(&state).await {
        Ok(client) => client,
        Err(error) => return error.into_response(),
    };
    for clip in &inputs {
        if !sources.contains_key(&clip.source_id) {
            let row = client
                .query_opt(
                    "SELECT frame_count, sha256, r2_key, source_key_hash FROM sources WHERE id = $1",
                    &[&clip.source_id],
                )
                .await;
            let row = match row {
                Ok(Some(row)) => row,
                Ok(None) => return not_found().into_response(),
                Err(error) => return db_error(error).into_response(),
            };
            if row.get::<_, String>("source_key_hash") != sha256_hex(&clip.source_key) {
                return not_found().into_response();
            }
            sources.insert(
                clip.source_id.clone(),
                SourceInfo {
                    frame_count: row.get("frame_count"),
                    sha256: row.get("sha256"),
                    r2_key: row.get("r2_key"),
                },
            );
            source_order.push(clip.source_id.clone());
        }
        let clip_uuid = uuid::Uuid::parse_str(&clip.clip_id)
            .expect("clip ids are validated UUIDs by read_clip_input");
        let existing = client
            .query_opt(
                "SELECT source_id FROM clips WHERE id = $1::uuid",
                &[&clip_uuid],
            )
            .await;
        let existing = match existing {
            Ok(existing) => existing,
            Err(error) => return db_error(error).into_response(),
        };
        if let Some(existing) = existing {
            if existing.get::<_, String>("source_id") != clip.source_id {
                return not_found().into_response();
            }
        }
    }

    // 2. Frame windows are validated against the source's canonical count.
    for (i, clip) in inputs.iter().enumerate() {
        let frame_count = sources.get(&clip.source_id).unwrap().frame_count;
        if !(clip.start_frame < clip.end_frame && clip.end_frame <= frame_count as i64) {
            return invalid(
                format!(
                    "clips[{i}]: end_frame must be > start_frame and <= source frame_count ({frame_count})"
                ),
                json!({ "index": i, "field": "end_frame" }),
            )
            .into_response();
        }
    }
    // Release the step-1 checkout before the blob verification below:
    // the R2 fetch is network I/O that must not hold a DB connection,
    // and the transaction step re-checks out its own connection.
    drop(client);

    // 3. Blob verification, once per distinct source (§1.2.10), still
    //    outside the transaction. The read is bounded at
    //    MAX_CANONICAL_BLOB_BYTES (POSE_FORMAT.md §8 sizing).
    let r2 = r2_client(&state);
    for source_id in &source_order {
        let s = sources.get(source_id).unwrap();
        let Some(sha256) = &s.sha256 else {
            return ApiError::with_details(
                ErrorCode::BlobMissing,
                format!("source {source_id}: blob not ingested yet"),
                json!({}),
            )
            .into_response();
        };
        let digest = {
            let _slot = match take_blob_verification_slot().await {
                Ok(slot) => slot,
                Err(()) => return rate_limited_slots(),
            };
            let stream = match r2.get_stream(&s.r2_key, None).await {
                Ok(stream) => stream,
                Err(R2Error::BlobTooLarge(_)) => {
                    return ApiError::with_details(
                        ErrorCode::BlobTooLarge,
                        format!(
                            "source {source_id}: blob exceeds {MAX_CANONICAL_BLOB_BYTES} bytes"
                        ),
                        json!({}),
                    )
                    .into_response();
                }
                Err(error) => return internal(error).into_response(),
            };
            let Some(stream) = stream else {
                return ApiError::with_details(
                    ErrorCode::BlobMissing,
                    format!("source {source_id}: blob not found at {}", s.r2_key),
                    json!({}),
                )
                .into_response();
            };
            // Hash chunk-by-chunk as the stream arrives, never holding
            // the blob whole: the cap is 64 MiB, and two concurrent
            // verifications would otherwise hold ~128 MiB.
            let mut hasher = Sha256::new();
            let mut stream = stream;
            loop {
                match stream.next().await {
                    None => break,
                    Some(Ok(chunk)) => hasher.update(&chunk),
                    Some(Err(R2Error::BlobTooLarge(_))) => {
                        return ApiError::with_details(
                            ErrorCode::BlobTooLarge,
                            format!(
                                "source {source_id}: blob exceeds {MAX_CANONICAL_BLOB_BYTES} bytes"
                            ),
                            json!({}),
                        )
                        .into_response();
                    }
                    Some(Err(error)) => return internal(error).into_response(),
                }
            }
            hex::encode(hasher.finalize())
        };
        if digest != *sha256 {
            return ApiError::with_details(
                ErrorCode::BlobDigestMismatch,
                format!("source {source_id}: stored blob digest mismatch"),
                json!({}),
            )
            .into_response();
        }
    }

    // 4–6. All-or-nothing writes in one transaction. The source rows are
    //    re-read inside the transaction: the loads above race a concurrent
    //    source delete, so the row must still exist under the same key hash
    //    for the writes below to be valid.
    let mut client = match pool_client(&state).await {
        Ok(client) => client,
        Err(error) => return error.into_response(),
    };
    let tx = match client.transaction().await {
        Ok(tx) => tx,
        Err(error) => return db_error(error).into_response(),
    };
    for clip in &inputs {
        let row = tx
            .query_opt(
                "SELECT frame_count FROM sources WHERE id = $1 AND source_key_hash = $2",
                &[&clip.source_id, &sha256_hex(&clip.source_key)],
            )
            .await;
        let row = match row {
            Ok(row) => row,
            Err(error) => return db_error(error).into_response(),
        };
        if row.is_none() {
            return not_found().into_response();
        }
        let clip_uuid = uuid::Uuid::parse_str(&clip.clip_id)
            .expect("clip ids are validated UUIDs by read_clip_input");
        let existing = tx
            .query_opt(
                "SELECT source_id FROM clips WHERE id = $1::uuid",
                &[&clip_uuid],
            )
            .await;
        let existing = match existing {
            Ok(existing) => existing,
            Err(error) => return db_error(error).into_response(),
        };
        if let Some(existing) = existing {
            if existing.get::<_, String>("source_id") != clip.source_id {
                return not_found().into_response();
            }
        }
    }

    // 4–5. Clip upserts (§4) + label-set replacement (§5).
    let tax = tx
        .query_one("SELECT max(taxonomy_version) AS v FROM label_taxonomy", &[])
        .await;
    let tax = match tax {
        Ok(row) => row,
        Err(error) => return db_error(error).into_response(),
    };
    let Some(taxonomy_version) = tax.get::<_, Option<i32>>("v") else {
        return internal("label_taxonomy is empty").into_response();
    };
    for clip in &inputs {
        let clip_uuid = uuid::Uuid::parse_str(&clip.clip_id)
            .expect("clip ids are validated UUIDs by read_clip_input");
        let upsert = tx
            .execute(
                "INSERT INTO clips \
                   (id, source_id, start_frame, end_frame, auto_detected, \
                    proposal_model_version, suggested_names, suggestions_withheld, updated_at) \
                 VALUES ($1::uuid, $2, $3, $4, $5, $6, $7, $8, now()) \
                 ON CONFLICT (id) DO UPDATE SET \
                   source_id = EXCLUDED.source_id, \
                   start_frame = EXCLUDED.start_frame, \
                   end_frame = EXCLUDED.end_frame, \
                   auto_detected = EXCLUDED.auto_detected, \
                   proposal_model_version = EXCLUDED.proposal_model_version, \
                   suggested_names = EXCLUDED.suggested_names, \
                   suggestions_withheld = EXCLUDED.suggestions_withheld, \
                   updated_at = now()",
                &[
                    &clip_uuid,
                    &clip.source_id,
                    &(clip.start_frame as i32),
                    &(clip.end_frame as i32),
                    &clip.auto_detected,
                    &clip.proposal_model_version,
                    &clip.suggested_names,
                    &clip.suggestions_withheld,
                ],
            )
            .await;
        if let Err(error) = upsert {
            return db_error(error).into_response();
        }
        // The upsert above holds the clip-row lock for this transaction,
        // so the DELETE + INSERT below cannot race another writer.
        if let Err(error) =
            replace_label_set(&tx, &clip.clip_id, &clip.labels, taxonomy_version).await
        {
            return error.into_response();
        }
    }

    // 6. Attribution for each distinct source (§4).
    for source_id in &source_order {
        if let Err(error) = record_attribution(&tx, source_id, &user_id).await {
            return error.into_response();
        }
    }
    if let Err(error) = tx.commit().await {
        return db_error(error).into_response();
    }
    json_ok(json!({
        "clips": inputs.iter().map(|c| json!({
            "clip_id": c.clip_id,
            "labels": c.labels.iter().map(|l| json!({ "name": l.name, "origin": l.origin })).collect::<Vec<_>>(),
            "taxonomy_version": taxonomy_version,
        })).collect::<Vec<_>>(),
    }))
}

// POST /api/clips/:id/labels — replace one clip's label set (§7.3).
pub async fn handle_post_clip_labels(state: Arc<AppState>, mut req: Request) -> Response<Body> {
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
    let Some(clip_id) = req.params.get("id").cloned() else {
        return not_found().into_response();
    };
    if !is_uuid(&clip_id) {
        return not_found().into_response();
    }

    let body = match parse_body_lenient(&mut req, MAX_JSON_BODY_BYTES).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    let source_key = body.as_ref().and_then(|b| b.get("source_key"));
    if !source_key.is_some_and(is_source_key_value) {
        return invalid("source_key must be 43-char base64url", json!({})).into_response();
    }
    let source_key = source_key.and_then(Value::as_str).unwrap();
    let labels = match body.as_ref().and_then(|b| b.get("labels")) {
        None => Vec::new(),
        Some(raw) => match read_labels(raw) {
            Ok(labels) => labels,
            Err((path, error)) => {
                return invalid(
                    format!("labels{path}: {error}"),
                    json!({ "field": format!("labels{path}") }),
                )
                .into_response();
            }
        },
    };
    let vocab = match vocabulary(&state).await {
        Ok(vocab) => vocab,
        Err(error) => return error.into_response(),
    };
    let names: Vec<&str> = labels.iter().map(|l| l.name.as_str()).collect();
    let unknown = unknown_names(&vocab, &names);
    if !unknown.is_empty() {
        return unknown_label_response(unknown, json!({})).into_response();
    }

    let mut client = match pool_client(&state).await {
        Ok(client) => client,
        Err(error) => return error.into_response(),
    };
    let tx = match client.transaction().await {
        Ok(tx) => tx,
        Err(error) => return db_error(error).into_response(),
    };
    // Lock the clip row before the DELETE + INSERT below, so
    // concurrent replaces on one clip serialize instead of colliding on
    // labels_clip_trick_uniq.
    let clip_uuid = uuid::Uuid::parse_str(&clip_id).expect("clip_id passed is_uuid above");
    let clip = tx
        .query_opt(
            "SELECT c.id, c.source_id, c.proposal_model_version, c.suggested_names, c.suggestions_withheld \
             FROM clips c JOIN sources s ON s.id = c.source_id \
             WHERE c.id = $1::uuid AND s.source_key_hash = $2 FOR UPDATE OF c",
            &[&clip_uuid, &sha256_hex(source_key)],
        )
        .await;
    let clip = match clip {
        Ok(Some(row)) => row,
        Ok(None) => return not_found().into_response(),
        Err(error) => return db_error(error).into_response(),
    };
    // The labels answer to the provenance the clip was contributed with (§7.3).
    let provenance = Provenance {
        proposal_model_version: clip.get("proposal_model_version"),
        suggested_names: clip.get("suggested_names"),
        suggestions_withheld: clip.get("suggestions_withheld"),
    };
    if let Some((field, error)) = provenance_problem(&provenance, &labels) {
        return invalid(format!("{field}: {error}"), json!({ "field": field })).into_response();
    }
    let tax = tx
        .query_one("SELECT max(taxonomy_version) AS v FROM label_taxonomy", &[])
        .await;
    let tax = match tax {
        Ok(row) => row,
        Err(error) => return db_error(error).into_response(),
    };
    let Some(taxonomy_version) = tax.get::<_, Option<i32>>("v") else {
        return internal("label_taxonomy is empty").into_response();
    };
    if let Err(error) = replace_label_set(&tx, &clip_id, &labels, taxonomy_version).await {
        return error.into_response();
    }
    let source_id: String = clip.get("source_id");
    if let Err(error) = record_attribution(&tx, &source_id, &user_id).await {
        return error.into_response();
    }
    if let Err(error) = tx.commit().await {
        return db_error(error).into_response();
    }
    json_ok(json!({
        "clip_id": clip_id,
        "labels": labels.iter().map(|l| json!({ "name": l.name, "origin": l.origin })).collect::<Vec<_>>(),
        "taxonomy_version": taxonomy_version,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contrib::validate::Label;

    /// The concurrent-replace behaviour, at the SQL level: five concurrent replaces of
    /// the SAME label set on one clip must all succeed and leave exactly
    /// that set — no 500s from `labels_clip_trick_uniq`, no dupes, no
    /// dropped label. Needs the local Postgres the conformance suite
    /// uses (`postgres:postgres@127.0.0.1:5432`); skipped anywhere else
    /// so `cargo test` stays green without a database.
    #[tokio::test]
    async fn concurrent_same_label_replaces_all_succeed() {
        let url = "postgres://postgres:postgres@127.0.0.1:5432/postgres";
        let (client, connection) = match tokio_postgres::connect(url, tokio_postgres::NoTls).await {
            Ok(pair) => pair,
            Err(error) => {
                eprintln!("skipping label-lock test: no local postgres ({error})");
                return;
            }
        };
        tokio::spawn(async move {
            if let Err(error) = connection.await {
                eprintln!("postgres connection error: {error}");
            }
        });
        if client
            .execute("DROP DATABASE IF EXISTS contrib_lock_test", &[])
            .await
            .is_err()
        {
            eprintln!("skipping label-lock test: cannot create a scratch database");
            return;
        }
        client
            .execute("CREATE DATABASE contrib_lock_test", &[])
            .await
            .unwrap();
        let db_url = "postgres://postgres:postgres@127.0.0.1:5432/contrib_lock_test";
        let (db, db_conn) = tokio_postgres::connect(db_url, tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = db_conn.await;
        });
        let db = std::sync::Arc::new(db);
        db.execute(
            "CREATE TABLE clips (id UUID PRIMARY KEY, source_id CHAR(64) NOT NULL)",
            &[],
        )
        .await
        .unwrap();
        db.execute(
            "CREATE TABLE labels (id UUID PRIMARY KEY DEFAULT gen_random_uuid(), \
             clip_id UUID NOT NULL REFERENCES clips(id) ON DELETE CASCADE, \
             trick_name TEXT NOT NULL, origin TEXT NOT NULL, taxonomy_version INTEGER NOT NULL)",
            &[],
        )
        .await
        .unwrap();
        db.execute(
            "CREATE UNIQUE INDEX labels_clip_trick_uniq ON labels (clip_id, lower(trick_name))",
            &[],
        )
        .await
        .unwrap();
        let clip_id = "11111111-1111-4111-8111-111111111111";
        let clip_uuid = uuid::Uuid::parse_str(clip_id).unwrap();
        let source_id = "a".repeat(64);
        db.execute(
            "INSERT INTO clips (id, source_id) VALUES ($1::uuid, $2)",
            &[&clip_uuid, &source_id],
        )
        .await
        .unwrap();

        let labels = vec![Label {
            name: "cork".to_string(),
            origin: "typed".to_string(),
        }];
        let mut tasks = Vec::new();
        for _ in 0..5 {
            let labels = labels.clone();
            let task_uuid = clip_uuid;
            tasks.push(tokio::spawn(async move {
                // A fresh connection per task: one transaction per replace.
                let (mut conn, connection) = tokio_postgres::connect(db_url, tokio_postgres::NoTls)
                    .await
                    .unwrap();
                tokio::spawn(async move {
                    let _ = connection.await;
                });
                let tx = conn.transaction().await.unwrap();
                // The clip-row lock: FOR UPDATE on the clip row, as the handler does.
                let locked = tx
                    .query_opt(
                        "SELECT id FROM clips WHERE id = $1::uuid FOR UPDATE",
                        &[&task_uuid],
                    )
                    .await
                    .unwrap();
                assert!(locked.is_some());
                replace_label_set(&tx, clip_id, &labels, 1).await.unwrap();
                tx.commit().await.unwrap();
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        let rows = db
            .query(
                "SELECT trick_name, origin FROM labels WHERE clip_id = $1::uuid",
                &[&clip_uuid],
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get::<_, String>("trick_name"), "cork");
        assert_eq!(rows[0].get::<_, String>("origin"), "typed");
    }
}
