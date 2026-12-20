//! Model registry (BACKEND_DESIGN.md §7.3).
//!
//! `POST /api/models` — the training pipeline publishes a new champion
//! (service-key auth, never a user session, §1.2.7). The model insert and
//! the training-source membership land in one transaction; an existing
//! version is a 409 VERSION_EXISTS with nothing recorded, because a version
//! is immutable once published (§4).
//!
//! `POST /api/models/training-sources` — a model that trained on more
//! sources than one publish carries sends the rest first, in pages. They
//! wait in `model_training_source_pages` until the publish moves them into
//! `model_training_sources`, so the model is never current with part of its
//! list.
//!
//! `GET /api/models/current` — the public trick-model manifest: the current
//! champion's artifact pointer, descriptors, metrics, and the vocabulary
//! the model trained on. Public like `GET /api/taxonomy/current` (§1.2.19):
//! no session, per-IP rate limited in the server before routing, an ETag
//! of the model version, Cache-Control: max-age=300. 404 NO_MODEL before
//! the first promotion.

use std::sync::Arc;

use hoie_database_client::{
    Bound, Db, DbError, Delete, Insert, KeyRange, Query, Timestamp, Uuid, Value, col, days, now,
    val,
};

use crate::db::format_timestamp_ms;
use crate::errors::{ApiError, Body, ErrorCode};
use crate::pipeline::taxonomy::latest_taxonomy_rows;
use crate::pipeline::{
    TxError, authenticate_pipeline, build_vocabulary, db_error, is_video_id, js_len, js_trim,
    json_response_headers, r2_client, run_handler,
};
use crate::server::{body_cap_for, read_json_body, AppState, BodyError, Request};
use hyper::Response;

const MAX_VERSION_LEN: usize = 200;
const MAX_KEY_LEN: usize = 1024;
const MAX_CLIENT_VERSION_LEN: usize = 50;
const MAX_REPORT_KEY_LEN: usize = 1024;
const MAX_RUN_ID_LEN: usize = 200;
/// Training-source ids per request; more go ahead of the publish in pages.
pub const MAX_SOURCE_IDS_PER_REQUEST: usize = 1000;
/// A publish with MAX_SOURCE_IDS_PER_REQUEST ids (67 KB of them) and
/// name_metrics for about 650 tricks; a page of ids alone is 67 KB.
pub const MAX_PUBLISH_BODY_BYTES: usize = 128 * 1024;

/// A validated publish body.
#[derive(Debug, Clone, PartialEq)]
pub struct PublishInput {
    pub version: String,
    pub taxonomy_version: i32,
    pub r2_key: String,
    pub sha256: String,
    pub byte_size: Option<i64>,
    pub min_client_version: Option<String>,
    pub input_desc: serde_json::Value,
    pub output_desc: serde_json::Value,
    pub holdout_report_r2_key: Option<String>,
    pub training_run_id: Option<String>,
    pub val_metrics: serde_json::Value,
    pub name_metrics: serde_json::Value,
    pub training_source_ids: Vec<String>,
}

fn invalid(message: impl Into<String>) -> ApiError {
    ApiError::new(ErrorCode::ValidationError, message)
}

/// A JSON number as JavaScript sees it: an integer in the safe range.
/// `serde_json` keeps integers exact, so a float that is mathematically an
/// integer (1.0) still counts, the way `Number.isInteger` counts it.
fn js_integer(value: &serde_json::Value) -> Option<i64> {
    if let Some(int) = value.as_i64() {
        Some(int)
    } else if let Some(uint) = value.as_u64() {
        i64::try_from(uint).ok()
    } else if let Some(float) = value.as_f64() {
        if float.is_finite() && float.fract() == 0.0 && float.abs() <= 9_007_199_254_740_991.0 {
            Some(float as i64)
        } else {
            None
        }
    } else {
        None
    }
}

/// Pure validation for the publish body; the handler maps the error to 422.
pub fn validate_publish_input(body: &serde_json::Value) -> Result<PublishInput, String> {
    let object = body.as_object().ok_or("body must be a JSON object")?;
    let get = |name: &str| object.get(name);

    let version = match get("version") {
        Some(serde_json::Value::String(version))
            if !js_trim(version).is_empty() && js_len(version) <= MAX_VERSION_LEN =>
        {
            version.clone()
        }
        _ => return Err("version must be a non-empty string".to_string()),
    };
    let taxonomy_version = match get("taxonomy_version").and_then(js_integer) {
        Some(version) if version >= 1 => version as i32,
        _ => return Err("taxonomy_version must be a positive integer".to_string()),
    };
    let r2_key = match get("r2_key") {
        Some(serde_json::Value::String(key)) if !key.is_empty() && js_len(key) <= MAX_KEY_LEN => {
            key.clone()
        }
        _ => return Err("r2_key must be a non-empty string".to_string()),
    };
    let sha256 = match get("sha256") {
        Some(serde_json::Value::String(sha)) if is_video_id(sha) => sha.clone(),
        _ => return Err("sha256 must be a 64-char lowercase hex digest".to_string()),
    };
    let byte_size = match get("byte_size") {
        None => None,
        Some(value) => match js_integer(value) {
            Some(size) if (0..=9_007_199_254_740_991).contains(&size) => Some(size),
            _ => {
                return Err(
                    "byte_size must be a non-negative integer when present".to_string(),
                );
            }
        },
    };
    let optional_string = |name: &str, max_len: usize| -> Result<Option<String>, String> {
        match get(name) {
            None => Ok(None),
            Some(serde_json::Value::String(value)) if js_len(value) <= max_len => {
                Ok(Some(value.clone()))
            }
            Some(_) => Err(format!("{name} must be a string when present")),
        }
    };
    let min_client_version = optional_string("min_client_version", MAX_CLIENT_VERSION_LEN)?;
    for name in ["input_desc", "output_desc", "val_metrics", "name_metrics"] {
        if let Some(value) = get(name) {
            if !value.is_object() {
                return Err(format!("{name} must be a JSON object when present"));
            }
        }
    }
    let holdout_report_r2_key = optional_string("holdout_report_r2_key", MAX_REPORT_KEY_LEN)?;
    let training_run_id = optional_string("training_run_id", MAX_RUN_ID_LEN)?;
    let object_or_empty = |name: &str| -> serde_json::Value {
        get(name).cloned().unwrap_or(serde_json::json!({}))
    };
    let training_source_ids = match get("training_source_ids") {
        None => Vec::new(),
        Some(value) => read_source_ids(value)?,
    };
    Ok(PublishInput {
        version,
        taxonomy_version,
        r2_key,
        sha256,
        byte_size,
        min_client_version,
        input_desc: object_or_empty("input_desc"),
        output_desc: object_or_empty("output_desc"),
        holdout_report_r2_key,
        training_run_id,
        val_metrics: object_or_empty("val_metrics"),
        name_metrics: object_or_empty("name_metrics"),
        training_source_ids,
    })
}

fn read_source_ids(raw: &serde_json::Value) -> Result<Vec<String>, String> {
    let array = match raw.as_array() {
        Some(array) if array.len() <= MAX_SOURCE_IDS_PER_REQUEST => array,
        _ => {
            return Err(format!(
                "training_source_ids must be an array of at most {MAX_SOURCE_IDS_PER_REQUEST}; \
                 send the rest first with POST /api/models/training-sources"
            ));
        }
    };
    let mut ids = Vec::with_capacity(array.len());
    for id in array {
        match id.as_str() {
            Some(id) if is_video_id(id) => {
                if !ids.contains(&id.to_string()) {
                    ids.push(id.to_string());
                }
            }
            _ => {
                return Err(
                    "training_source_ids must be 64-char lowercase hex source ids".to_string(),
                );
            }
        }
    }
    Ok(ids)
}

/// `POST /api/models` — the pipeline publishes the champion (service key).
pub async fn handle_post_models(state: Arc<AppState>, request: Request) -> Response<Body> {
    if let Some(response) = authenticate_pipeline(&state, &request) {
        return response;
    }
    run_handler(post_models(state, request)).await
}

async fn post_models(state: Arc<AppState>, mut request: Request) -> Result<Response<Body>, BodyError> {
    let cap = body_cap_for(&request.method, &request.path);
    let body = read_json_body(&mut request, cap).await?;
    let input = validate_publish_input(&body).map_err(invalid)?;
    let input_ref = &input;
    let (id, promoted_at, recorded) = state
        .pool
        .transaction(|tx| async move {
            // A published version is immutable (§4): the unique version is the
            // conflict target, and a re-publish records nothing — not even the
            // training sources (§7.3).
            let published = tx
                .insert(
                    Insert::into("models")
                        .set("version", input_ref.version.as_str())
                        .set("taxonomy_version", input_ref.taxonomy_version)
                        .set("r2_key", input_ref.r2_key.as_str())
                        .set("sha256", input_ref.sha256.as_str())
                        .set("byte_size", input_ref.byte_size)
                        .set("min_client_version", input_ref.min_client_version.clone())
                        .set("input_desc", Value::Json(input_ref.input_desc.clone().into()))
                        .set("output_desc", Value::Json(input_ref.output_desc.clone().into()))
                        .set(
                            "holdout_report_r2_key",
                            input_ref.holdout_report_r2_key.clone(),
                        )
                        .set("training_run_id", input_ref.training_run_id.clone())
                        .set("val_metrics", Value::Json(input_ref.val_metrics.clone().into()))
                        .set("name_metrics", Value::Json(input_ref.name_metrics.clone().into()))
                        .set("promoted_at", now())
                        .on_conflict_do_nothing_on("models_version_key")
                        .returning(["id", "promoted_at"]),
                )
                .await?
                .opt();
            let Some(published) = published else {
                return Err(TxError::Api(ApiError::with_details(
                    ErrorCode::VersionExists,
                    "version is already published; bump the version instead",
                    serde_json::json!({}),
                )));
            };
            let id: Uuid = published.get("id")?;
            let promoted_at: Timestamp = published.get("promoted_at")?;
            // §1.2.20: ids of sources deleted between the training run and the
            // publish match no row and are skipped, not rejected (§4's shape).
            let inline = if input_ref.training_source_ids.is_empty() {
                0
            } else {
                tx.insert(
                    Insert::into("model_training_sources")
                        .columns(["model_version", "source_id"])
                        .from_query(
                            Query::table("sources")
                                .keys(input_ref.training_source_ids.iter().map(|id| [id.as_str()]))
                                .select("model_version", val(input_ref.version.as_str()))
                                .select("source_id", col("id")),
                        )
                        .on_conflict_do_nothing(),
                )
                .await?
                .affected()
            };
            // The pages sent ahead for this artifact join in the same transaction.
            let paged = tx
                .insert(
                    Insert::into("model_training_sources")
                        .columns(["model_version", "source_id"])
                        .from_query(
                            Query::table("model_training_source_pages")
                                .range(KeyRange::eq([
                                    input_ref.version.as_str(),
                                    input_ref.sha256.as_str(),
                                ]))
                                .columns(["model_version", "source_id"]),
                        )
                        .on_conflict_do_nothing(),
                )
                .await?
                .affected();
            // PINNED (conformance/README.md "Deviations"): the publish consumes
            // EVERY staged page for the version — it deletes all
            // model_training_source_pages for the version, not only the pages whose
            // sha256 matches the published model.
            tx.delete(
                Delete::from("model_training_source_pages")
                    .range(KeyRange::eq([input_ref.version.as_str()])),
            )
            .await?;
            Ok::<_, TxError>((id.to_string(), format_timestamp_ms(promoted_at), inline + paged))
        })
        .await
        .map_err(ApiError::from)?;
    Ok(crate::errors::json_response(
        http::StatusCode::CREATED,
        serde_json::json!({
            "id": id,
            "version": input.version,
            "promoted_at": promoted_at,
            "training_sources_recorded": recorded,
        }),
    ))
}

/// `POST /api/models/training-sources` — one page of a model's training
/// sources, sent before its publish (service key).
pub async fn handle_post_training_sources(
    state: Arc<AppState>,
    request: Request,
) -> Response<Body> {
    if let Some(response) = authenticate_pipeline(&state, &request) {
        return response;
    }
    run_handler(post_training_sources(state, request)).await
}

async fn post_training_sources(
    state: Arc<AppState>,
    mut request: Request,
) -> Result<Response<Body>, BodyError> {
    let cap = body_cap_for(&request.method, &request.path);
    let body = read_json_body(&mut request, cap).await?;
    let object = body.as_object().ok_or_else(|| invalid("body must be a JSON object"))?;
    let version = match object.get("version") {
        Some(serde_json::Value::String(version))
            if !js_trim(version).is_empty() && js_len(version) <= MAX_VERSION_LEN =>
        {
            version.clone()
        }
        _ => return Err(invalid("version must be a non-empty string").into()),
    };
    let sha256 = match object.get("sha256") {
        Some(serde_json::Value::String(sha)) if is_video_id(sha) => sha.clone(),
        _ => return Err(invalid("sha256 must be a 64-char lowercase hex digest").into()),
    };
    let ids = match object.get("training_source_ids") {
        Some(value) => read_source_ids(value).map_err(invalid)?,
        None => {
            return Err(invalid(format!(
                "training_source_ids must be an array of at most {MAX_SOURCE_IDS_PER_REQUEST}; \
                 send the rest first with POST /api/models/training-sources"
            ))
            .into());
        }
    };
    let published = state
        .pool
        .query_opt(
            Query::table("models")
                .index("models_version_key", KeyRange::eq([version.as_str()]))
                .columns(["id"]),
        )
        .await
        .map_err(db_error)?;
    if published.is_some() {
        return Err(ApiError::new(
            ErrorCode::VersionExists,
            "version is already published; bump the version instead",
        )
        .into());
    }
    let staged = if ids.is_empty() {
        0
    } else {
        state
            .pool
            .insert(
                Insert::into("model_training_source_pages")
                    .columns(["model_version", "model_sha256", "source_id"])
                    .from_query(
                        Query::table("sources")
                            .keys(ids.iter().map(|id| [id.as_str()]))
                            .select("model_version", val(version.as_str()))
                            .select("model_sha256", val(sha256.as_str()))
                            .select("source_id", col("id")),
                    )
                    .on_conflict_do_nothing(),
            )
            .await
            .map_err(db_error)?
            .affected()
    };
    Ok(crate::errors::json_response(
        http::StatusCode::OK,
        serde_json::json!({ "version": version, "training_sources_staged": staged }),
    ))
}

/// Deletes training-source pages no publish consumed; run with the retention jobs.
pub async fn purge_stale_training_source_pages(pool: &crate::db::DbPool) -> Result<u64, ApiError> {
    pool.delete(Delete::from("model_training_source_pages").index(
        "model_training_source_pages_staged_at_idx",
        KeyRange::new(Bound::Unbounded, Bound::excluded([now() - days(1)])),
    ))
    .await
    .map(|rows| rows.affected())
    .map_err(db_error)
}

/// `GET /api/models/current` — the current champion's manifest.
pub async fn handle_get_models_current(
    state: Arc<AppState>,
    _request: Request,
) -> Response<Body> {
    run_handler(get_models_current(state)).await
}

async fn get_models_current(state: Arc<AppState>) -> Result<Response<Body>, ApiError> {
    // The current model is the row with the greatest non-null promoted_at
    // (§4). The endpoint is public: no auth, no session (§1.2.19).
    let current = state
        .pool
        .read(|tx| async move {
            let model = tx
                .query_opt(
                    Query::table("models")
                        .index("models_promoted_at_idx", KeyRange::all())
                        .columns([
                            "version",
                            "model_type",
                            "taxonomy_version",
                            "r2_key",
                            "sha256",
                            "byte_size",
                            "min_client_version",
                            "input_desc",
                            "output_desc",
                            "holdout_report_r2_key",
                            "training_run_id",
                            "val_metrics",
                            "name_metrics",
                            "promoted_at",
                        ])
                        .limit(1),
                )
                .await?;
            let Some(model) = model else {
                return Ok::<_, DbError>(None);
            };
            let taxonomy_version: i32 = model.get("taxonomy_version")?;
            // The vocabulary the model trained on: scan `label_taxonomy_lookup_idx`
            // filtered to `taxonomy_version <= v` and keep the first row per raw —
            // the same `build_vocabulary` assembly as `GET /api/taxonomy/current` (§7.3).
            let tax_rows = tx
                .query(
                    Query::table("label_taxonomy")
                        .index("label_taxonomy_lookup_idx", KeyRange::all())
                        .filter(col("taxonomy_version").le(taxonomy_version))
                        .columns(["raw", "canonical", "taxonomy_version"]),
                )
                .await?;
            let rows = latest_taxonomy_rows(tax_rows)?;
            Ok(Some((model, taxonomy_version, rows)))
        })
        .await
        .map_err(db_error)?;
    let Some((model, taxonomy_version, rows)) = current else {
        return Err(ApiError::new(
            ErrorCode::NoModel,
            "no model has been promoted yet",
        ));
    };
    let (
        version,
        model_type,
        r2_key,
        sha256,
        byte_size,
        min_client_version,
        input_desc,
        output_desc,
        holdout_report_r2_key,
        training_run_id,
        val_metrics,
        name_metrics,
        promoted_at,
    ) = (|| -> hoie_database_client::DbResult<_> {
        let json_or_null = |name: &str| -> hoie_database_client::DbResult<serde_json::Value> {
            Ok(model
                .get::<Option<serde_json::Value>>(name)?
                .unwrap_or(serde_json::Value::Null))
        };
        let promoted_at: Timestamp = model.get("promoted_at")?;
        Ok((
            model.get::<String>("version")?,
            model.get::<String>("model_type")?,
            model.get::<String>("r2_key")?,
            model.get::<String>("sha256")?,
            model.get::<Option<i64>>("byte_size")?,
            model.get::<Option<String>>("min_client_version")?,
            json_or_null("input_desc")?,
            json_or_null("output_desc")?,
            model.get::<Option<String>>("holdout_report_r2_key")?,
            model.get::<Option<String>>("training_run_id")?,
            json_or_null("val_metrics")?,
            json_or_null("name_metrics")?,
            format_timestamp_ms(promoted_at),
        ))
    })()
    .map_err(db_error)?;
    let url = r2_client(&state).presign_get(&r2_key).url;
    Ok(json_response_headers(
        http::StatusCode::OK,
        serde_json::json!({
            "version": version,
            "model_type": model_type,
            "taxonomy_version": taxonomy_version,
            "r2_key": r2_key,
            "url": url,
            "sha256": sha256,
            "byte_size": byte_size,
            "min_client_version": min_client_version,
            "input_desc": input_desc,
            "output_desc": output_desc,
            "holdout_report_r2_key": holdout_report_r2_key,
            "training_run_id": training_run_id,
            "val_metrics": val_metrics,
            "name_metrics": name_metrics,
            "vocabulary": build_vocabulary(&rows),
            "promoted_at": promoted_at,
        }),
        &[
            ("etag", &format!("\"{version}\"")),
            ("cache-control", "max-age=300"),
        ],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(json: serde_json::Value) -> serde_json::Value {
        json
    }

    fn base() -> serde_json::Value {
        serde_json::json!({
            "version": "trick-v1",
            "taxonomy_version": 1,
            "r2_key": "models/trick-v1.onnx",
            "sha256": "a".repeat(64),
            "byte_size": 12345,
            "min_client_version": "1.2.0",
            "input_desc": { "keypoints": 17 },
            "output_desc": { "tricks": ["cork"] },
            "val_metrics": { "accuracy": 0.9 },
            "name_metrics": { "cork": 0.95 },
            "holdout_report_r2_key": "reports/trick-v1.json",
            "training_run_id": "run-1",
            "training_source_ids": [],
        })
    }

    #[test]
    fn publish_validation_accepts_a_full_body_and_defaults_the_rest() {
        let input = validate_publish_input(&base()).unwrap();
        assert_eq!(input.version, "trick-v1");
        assert_eq!(input.taxonomy_version, 1);
        assert_eq!(input.byte_size, Some(12345));
        assert_eq!(input.training_source_ids, Vec::<String>::new());
        let minimal = serde_json::json!({
            "version": "v",
            "taxonomy_version": 1,
            "r2_key": "k",
            "sha256": "b".repeat(64),
        });
        let input = validate_publish_input(&minimal).unwrap();
        assert_eq!(input.byte_size, None);
        assert_eq!(input.min_client_version, None);
        assert_eq!(input.input_desc, serde_json::json!({}));
        assert_eq!(input.holdout_report_r2_key, None);
    }

    #[test]
    fn publish_validation_matrix() {
        let cases: Vec<(serde_json::Value, &str)> = vec![
            (serde_json::json!({"version": ""}), "version must be a non-empty string"),
            (serde_json::json!({"version": "   "}), "version must be a non-empty string"),
            (serde_json::json!({"version": "v".repeat(201)}), "version must be a non-empty string"),
            (serde_json::json!({"taxonomy_version": 0}), "taxonomy_version must be a positive integer"),
            (serde_json::json!({"taxonomy_version": 1.5}), "taxonomy_version must be a positive integer"),
            (serde_json::json!({"taxonomy_version": "1"}), "taxonomy_version must be a positive integer"),
            (serde_json::json!({"r2_key": ""}), "r2_key must be a non-empty string"),
            (serde_json::json!({"sha256": "abc"}), "sha256 must be a 64-char lowercase hex digest"),
            (serde_json::json!({"sha256": "A".repeat(64)}), "sha256 must be a 64-char lowercase hex digest"),
            (serde_json::json!({"byte_size": -1}), "byte_size must be a non-negative integer when present"),
            (serde_json::json!({"byte_size": 1.5}), "byte_size must be a non-negative integer when present"),
            (serde_json::json!({"byte_size": "100"}), "byte_size must be a non-negative integer when present"),
            (serde_json::json!({"byte_size": null}), "byte_size must be a non-negative integer when present"),
            (serde_json::json!({"min_client_version": 12}), "min_client_version must be a string when present"),
            (serde_json::json!({"input_desc": []}), "input_desc must be a JSON object when present"),
            (serde_json::json!({"name_metrics": null}), "name_metrics must be a JSON object when present"),
        ];
        for (overrides, message) in cases {
            let mut candidate = base();
            for (key, value) in overrides.as_object().unwrap() {
                candidate[key] = value.clone();
            }
            // A null override means "present as null" only when the key was
            // set by the case; json!({"byte_size": null}) does that.
            assert_eq!(
                validate_publish_input(&candidate).unwrap_err(),
                message,
                "case {overrides:?}"
            );
        }
        // Missing fields fail the same way.
        let mut missing = base();
        missing.as_object_mut().unwrap().remove("version");
        assert_eq!(
            validate_publish_input(&missing).unwrap_err(),
            "version must be a non-empty string"
        );
        let mut missing = base();
        missing.as_object_mut().unwrap().remove("taxonomy_version");
        assert_eq!(
            validate_publish_input(&missing).unwrap_err(),
            "taxonomy_version must be a positive integer"
        );
        // A non-object body is the same 422.
        assert_eq!(
            validate_publish_input(&body(serde_json::json!([1]))).unwrap_err(),
            "body must be a JSON object"
        );
    }

    #[test]
    fn source_ids_dedupe_and_reject_bad_ids() {
        let good = "a".repeat(64);
        assert_eq!(
            read_source_ids(&serde_json::json!([good, good, "b".repeat(64)])).unwrap(),
            vec![good.clone(), "b".repeat(64)]
        );
        assert_eq!(
            read_source_ids(&serde_json::json!("x")).unwrap_err(),
            "training_source_ids must be an array of at most 1000; send the rest first with POST /api/models/training-sources"
        );
        assert_eq!(
            read_source_ids(&serde_json::json!(["bad"])).unwrap_err(),
            "training_source_ids must be 64-char lowercase hex source ids"
        );
    }
}
