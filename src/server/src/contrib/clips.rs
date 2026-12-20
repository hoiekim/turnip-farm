//! Contribution: clips + labels (BACKEND_DESIGN.md §4, §5, §7.3). Batch and
//! single-clip writes converge on one primitive: replace the label set of a
//! clip, inside the same transaction as the clip upserts, so a batch is
//! all-or-nothing (§5). Blob verification is per distinct source in the
//! batch (§1.2.10) and runs BEFORE the transaction: the R2 fetch is network
//! I/O that must not hold a DB connection. The blob is hashed as it
//! streams, never held whole, and the read stops at
//! MAX_CANONICAL_BLOB_BYTES. NULL digest → 422 BLOB_MISSING, digest
//! mismatch against the stored bytes → 422 BLOB_DIGEST_MISMATCH, blob over
//! the cap → 422 BLOB_TOO_LARGE.
//!
//! **Serialized label replacement:** a replace is DELETE + INSERT, so
//! concurrent identical label replaces on one clip run inside an exclusive
//! write transaction, serializing them so every one answers 200 without
//! colliding on `labels_clip_trick_uniq`.

use std::collections::BTreeMap;
use std::sync::Arc;

use futures::StreamExt;
use hoie_database_client::{
    Db, DbError, Delete, Insert, KeyRange, PRIMARY, Query, Uuid, Value as DbValue, col, excluded,
    max, now,
};
use hyper::Response;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::errors::{ApiError, Body, ErrorCode};
use crate::r2::{R2Error, MAX_CANONICAL_BLOB_BYTES};
use crate::server::{AppState, Request, MAX_CLIPS_BODY_BYTES, MAX_JSON_BODY_BYTES};

use super::consent::require_consent;
use super::labels::{unknown_label_response, unknown_names, vocabulary};
use super::validate::{
    as_js_integer, is_source_key_value, is_uuid, is_uuid_value, is_video_id_value,
    provenance_problem, read_labels, read_provenance, Label, Provenance,
};
use super::{
    authenticate_client, db_error, internal, invalid, json_ok, not_found, parse_body_lenient, pool,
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
/// INSERT the new one. Callers run inside an exclusive write transaction so
/// two concurrent replaces on one clip serialize instead of colliding on
/// `labels_clip_trick_uniq`.
async fn replace_label_set(
    tx: &impl Db,
    clip_uuid: Uuid,
    labels: &[Label],
    taxonomy_version: i64,
) -> Result<(), DbError> {
    tx.delete(
        Delete::from("labels").index("labels_clip_trick_uniq", KeyRange::eq([clip_uuid])),
    )
    .await?;
    if !labels.is_empty() {
        let mut insert =
            Insert::into("labels").columns(["clip_id", "trick_name", "origin", "taxonomy_version"]);
        for label in labels {
            insert = insert.values([
                DbValue::from(clip_uuid),
                DbValue::from(label.name.as_str()),
                DbValue::from(label.origin.as_str()),
                DbValue::from(taxonomy_version),
            ]);
        }
        tx.insert(insert).await?;
    }
    Ok(())
}

async fn record_attribution(
    tx: &impl Db,
    source_id: &str,
    user_id: &str,
) -> Result<(), DbError> {
    tx.insert(
        Insert::into("source_attribution")
            .set("source_id", source_id)
            .set("user_id", user_id)
            .on_conflict_update(PRIMARY)
            .update("user_id", excluded("user_id"))
            .update("attributed_at", now()),
    )
    .await?;
    Ok(())
}

struct SourceInfo {
    frame_count: i64,
    sha256: Option<String>,
    r2_key: String,
}

enum ClipsTxError {
    NotFound,
    EmptyTaxonomy,
    Db(DbError),
}

impl From<DbError> for ClipsTxError {
    fn from(error: DbError) -> Self {
        ClipsTxError::Db(error)
    }
}

enum ClipLabelsTxError {
    NotFound,
    Invalid(String, String),
    EmptyTaxonomy,
    Db(DbError),
}

impl From<DbError> for ClipLabelsTxError {
    fn from(error: DbError) -> Self {
        ClipLabelsTxError::Db(error)
    }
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
    let db = pool(&state);
    for clip in &inputs {
        if !sources.contains_key(&clip.source_id) {
            let row = db
                .query_opt(
                    Query::table("sources")
                        .key([clip.source_id.as_str()])
                        .columns(["frame_count", "sha256", "r2_key", "source_key_hash"]),
                )
                .await;
            let row = match row {
                Ok(Some(row)) => row,
                Ok(None) => return not_found().into_response(),
                Err(error) => return db_error(error).into_response(),
            };
            let stored_hash: String = match row.get("source_key_hash") {
                Ok(value) => value,
                Err(error) => return db_error(error).into_response(),
            };
            if stored_hash != sha256_hex(&clip.source_key) {
                return not_found().into_response();
            }
            let frame_count: i64 = match row.get("frame_count") {
                Ok(value) => value,
                Err(error) => return db_error(error).into_response(),
            };
            let sha256: Option<String> = match row.get("sha256") {
                Ok(value) => value,
                Err(error) => return db_error(error).into_response(),
            };
            let r2_key: String = match row.get("r2_key") {
                Ok(value) => value,
                Err(error) => return db_error(error).into_response(),
            };
            sources.insert(
                clip.source_id.clone(),
                SourceInfo {
                    frame_count,
                    sha256,
                    r2_key,
                },
            );
            source_order.push(clip.source_id.clone());
        }
        let clip_uuid = Uuid::parse(&clip.clip_id)
            .expect("clip ids are validated UUIDs by read_clip_input");
        let existing = db
            .query_opt(
                Query::table("clips")
                    .key([clip_uuid])
                    .columns(["source_id"]),
            )
            .await;
        let existing = match existing {
            Ok(existing) => existing,
            Err(error) => return db_error(error).into_response(),
        };
        if let Some(existing) = existing {
            let existing_source_id: String = match existing.get("source_id") {
                Ok(value) => value,
                Err(error) => return db_error(error).into_response(),
            };
            if existing_source_id != clip.source_id {
                return not_found().into_response();
            }
        }
    }

    // 2. Frame windows are validated against the source's canonical count.
    for (i, clip) in inputs.iter().enumerate() {
        let frame_count = sources.get(&clip.source_id).unwrap().frame_count;
        if !(clip.start_frame < clip.end_frame && clip.end_frame <= frame_count) {
            return invalid(
                format!(
                    "clips[{i}]: end_frame must be > start_frame and <= source frame_count ({frame_count})"
                ),
                json!({ "index": i, "field": "end_frame" }),
            )
            .into_response();
        }
    }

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

    // 4–6. All-or-nothing writes in one exclusive transaction. The source rows
    //    are re-read inside the transaction: the loads above race a concurrent
    //    source delete, so the row must still exist under the same key hash
    //    for the writes below to be valid.
    let inputs_ref = &inputs;
    let source_order_ref = &source_order;
    let user_id_ref = user_id.as_str();
    let tx_result = pool(&state)
        .exclusive(|tx| async move {
            for clip in inputs_ref {
                let row = tx
                    .query_opt(
                        Query::table("sources")
                            .key([clip.source_id.as_str()])
                            .filter(col("source_key_hash").eq(sha256_hex(&clip.source_key)))
                            .columns(["frame_count"]),
                    )
                    .await?;
                if row.is_none() {
                    return Err(ClipsTxError::NotFound);
                }
                let clip_uuid = Uuid::parse(&clip.clip_id)
                    .expect("clip ids are validated UUIDs by read_clip_input");
                let existing = tx
                    .query_opt(
                        Query::table("clips")
                            .key([clip_uuid])
                            .columns(["source_id"]),
                    )
                    .await?;
                if let Some(existing) = existing {
                    if existing.get::<String>("source_id")? != clip.source_id {
                        return Err(ClipsTxError::NotFound);
                    }
                }
            }

            // 4–5. Clip upserts (§4) + label-set replacement (§5).
            let tax = tx
                .query_one(
                    Query::table("label_taxonomy")
                        .whole()
                        .select("v", max(col("taxonomy_version"))),
                )
                .await?;
            let Some(taxonomy_version) = tax.get::<Option<i64>>("v")? else {
                return Err(ClipsTxError::EmptyTaxonomy);
            };
            for clip in inputs_ref {
                let clip_uuid = Uuid::parse(&clip.clip_id)
                    .expect("clip ids are validated UUIDs by read_clip_input");
                let suggested_names = DbValue::List(
                    clip.suggested_names
                        .iter()
                        .cloned()
                        .map(DbValue::Text)
                        .collect(),
                );
                tx.insert(
                    Insert::into("clips")
                        .set("id", clip_uuid)
                        .set("source_id", clip.source_id.as_str())
                        .set("start_frame", clip.start_frame)
                        .set("end_frame", clip.end_frame)
                        .set("auto_detected", clip.auto_detected)
                        .set(
                            "proposal_model_version",
                            clip.proposal_model_version.clone(),
                        )
                        .set("suggested_names", suggested_names)
                        .set("suggestions_withheld", clip.suggestions_withheld)
                        .set("updated_at", now())
                        .on_conflict_update(PRIMARY)
                        .update_excluded([
                            "source_id",
                            "start_frame",
                            "end_frame",
                            "auto_detected",
                            "proposal_model_version",
                            "suggested_names",
                            "suggestions_withheld",
                        ])
                        .update("updated_at", now()),
                )
                .await?;
                replace_label_set(&tx, clip_uuid, &clip.labels, taxonomy_version).await?;
            }

            // 6. Attribution for each distinct source (§4).
            for source_id in source_order_ref {
                record_attribution(&tx, source_id, user_id_ref).await?;
            }
            Ok::<_, ClipsTxError>(taxonomy_version)
        })
        .await;

    let taxonomy_version = match tx_result {
        Ok(version) => version,
        Err(ClipsTxError::NotFound) => return not_found().into_response(),
        Err(ClipsTxError::EmptyTaxonomy) => {
            return internal("label_taxonomy is empty").into_response()
        }
        Err(ClipsTxError::Db(error)) => return db_error(error).into_response(),
    };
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

    let clip_uuid = Uuid::parse(&clip_id).expect("clip_id passed is_uuid above");
    let source_key_hash = sha256_hex(source_key);
    let labels_ref = &labels;
    let user_id_ref = user_id.as_str();
    let tx_result = pool(&state)
        .exclusive(|tx| async move {
            let clip = tx
                .query_opt(
                    Query::table("clips")
                        .alias("c")
                        .key([clip_uuid])
                        .join(
                            Query::table("sources")
                                .alias("s")
                                .key([col("c.source_id")])
                                .filter(col("s.source_key_hash").eq(source_key_hash.as_str())),
                        )
                        .select("source_id", col("c.source_id"))
                        .select("proposal_model_version", col("c.proposal_model_version"))
                        .select("suggested_names", col("c.suggested_names"))
                        .select("suggestions_withheld", col("c.suggestions_withheld")),
                )
                .await?;
            let Some(clip) = clip else {
                return Err(ClipLabelsTxError::NotFound);
            };
            // The labels answer to the provenance the clip was contributed with (§7.3).
            let provenance = Provenance {
                proposal_model_version: clip.get("proposal_model_version")?,
                suggested_names: clip.get("suggested_names")?,
                suggestions_withheld: clip.get("suggestions_withheld")?,
            };
            if let Some((field, error)) = provenance_problem(&provenance, labels_ref) {
                return Err(ClipLabelsTxError::Invalid(field, error));
            }
            let tax = tx
                .query_one(
                    Query::table("label_taxonomy")
                        .whole()
                        .select("v", max(col("taxonomy_version"))),
                )
                .await?;
            let Some(taxonomy_version) = tax.get::<Option<i64>>("v")? else {
                return Err(ClipLabelsTxError::EmptyTaxonomy);
            };
            replace_label_set(&tx, clip_uuid, labels_ref, taxonomy_version).await?;
            let source_id: String = clip.get("source_id")?;
            record_attribution(&tx, &source_id, user_id_ref).await?;
            Ok::<_, ClipLabelsTxError>(taxonomy_version)
        })
        .await;

    let taxonomy_version = match tx_result {
        Ok(version) => version,
        Err(ClipLabelsTxError::NotFound) => return not_found().into_response(),
        Err(ClipLabelsTxError::Invalid(field, error)) => {
            return invalid(format!("{field}: {error}"), json!({ "field": field })).into_response();
        }
        Err(ClipLabelsTxError::EmptyTaxonomy) => {
            return internal("label_taxonomy is empty").into_response()
        }
        Err(ClipLabelsTxError::Db(error)) => return db_error(error).into_response(),
    };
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

    /// The concurrent-replace behaviour: five concurrent replaces of the SAME
    /// label set on one clip must all succeed and leave exactly that set — no
    /// 500s from `labels_clip_trick_uniq`, no dupes, no dropped label. Needs a
    /// local database server; skipped anywhere else so `cargo test` stays green
    /// without a database.
    #[tokio::test]
    async fn concurrent_same_label_replaces_all_succeed() {
        let admin_url = std::env::var("TEST_DATABASE_ADMIN_URL")
            .or_else(|_| std::env::var("DATABASE_ADMIN_URL"))
            .or_else(|_| std::env::var("TEST_DATABASE_URL"))
            .unwrap_or_else(|_| "database://turnip@127.0.0.1:5454".to_string());
        let mut admin_config = match hoie_database_client::Config::from_url(&admin_url) {
            Ok(config) => config,
            Err(error) => {
                eprintln!("skipping label-lock test: invalid database URL ({error})");
                return;
            }
        };
        admin_config.database.clear();
        admin_config.role = None;
        let admin = match hoie_database_client::Client::connect(admin_config.clone()).await {
            Ok(client) => client,
            Err(error) => {
                eprintln!("skipping label-lock test: no local database ({error})");
                return;
            }
        };

        let db_name = format!("contrib_lock_test_{}", uuid::Uuid::new_v4().simple());
        let db_pass = "testpass";
        if admin.admin().create_database(&db_name, db_pass).await.is_err() {
            eprintln!("skipping label-lock test: cannot create a scratch database");
            return;
        }

        let mut db_config = admin_config;
        db_config.database = db_name.clone();
        db_config.password = db_pass.to_string();
        let db = hoie_database_client::Client::connect(db_config)
            .await
            .unwrap();
        crate::schema::migrate(&db).await.unwrap();

        let source_id = "a".repeat(64);
        let key_hash = "b".repeat(64);
        db.insert(
            Insert::into("sources")
                .set("id", source_id.as_str())
                .set("frame_count", 100_i64)
                .set("sample_rate", 30.0_f64)
                .set("r2_key", "sources/a.tkp1")
                .set("source_key_hash", key_hash.as_str()),
        )
        .await
        .unwrap();

        let clip_id = "11111111-1111-4111-8111-111111111111";
        let clip_uuid = Uuid::parse(clip_id).unwrap();
        db.insert(
            Insert::into("clips")
                .set("id", clip_uuid)
                .set("source_id", source_id.as_str())
                .set("start_frame", 0_i64)
                .set("end_frame", 30_i64),
        )
        .await
        .unwrap();

        let labels = vec![Label {
            name: "cork".to_string(),
            origin: "typed".to_string(),
        }];
        let mut tasks = Vec::new();
        for _ in 0..5 {
            let task_db = db.clone();
            let labels = labels.clone();
            let task_uuid = clip_uuid;
            tasks.push(tokio::spawn(async move {
                task_db
                    .exclusive(|tx| async move {
                        let existing = tx.get("clips", [task_uuid]).await?;
                        assert!(existing.is_some());
                        replace_label_set(&tx, task_uuid, &labels, 1).await?;
                        Ok::<_, DbError>(())
                    })
                    .await
                    .unwrap();
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        let rows = db
            .query(
                Query::table("labels")
                    .index("labels_clip_trick_uniq", KeyRange::eq([clip_uuid]))
                    .columns(["trick_name", "origin"]),
            )
            .await
            .unwrap();

        db.close();
        let _ = admin.admin().drop_database_if_exists(&db_name).await;

        assert_eq!(rows.len(), 1);
        let first = rows.first().unwrap();
        assert_eq!(first.get::<String>("trick_name").unwrap(), "cork");
        assert_eq!(first.get::<String>("origin").unwrap(), "typed");
    }
}
