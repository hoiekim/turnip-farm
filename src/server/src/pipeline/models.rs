//! Model registry (`src/models.ts`, BACKEND_DESIGN.md §7.3).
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

use crate::errors::{ApiError, Body, ErrorCode};
use crate::pipeline::{
    authenticate_pipeline, build_vocabulary, checkout, db_error, is_video_id, js_len, js_trim,
    json_response_headers, r2_client, run_handler, TaxonomyRow,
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
/// (`validatePublishInput` in `src/models.ts`.)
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

/// Serializes a JSON value the way Bun's `${JSON.stringify(v)}::jsonb`
/// stores it (`src/models.ts`): bun:sql sends a string template value
/// JSON-encoded, so the column holds a jsonb STRING of the JSON text, not
/// the object — `input_desc` reads back as the string
/// `{"keypoints":17}`, which the conformance suite JSON.parses. A plain
/// `::text::jsonb` bind of the JSON text would store the object instead,
/// and the suite (and `compare-databases.ts`) would see a different row.
fn json_string(value: &serde_json::Value) -> Result<String, ApiError> {
    let text = serde_json::to_string(value).map_err(|_| ApiError::internal())?;
    serde_json::to_string(&text).map_err(|_| ApiError::internal())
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
    let mut client = checkout(&state.pool).await?;
    let tx = client.transaction().await.map_err(db_error)?;
    // A published version is immutable (§4): the unique version is the
    // conflict target, and a re-publish records nothing — not even the
    // training sources (§7.3).
    let published = tx
        .query_opt(
            "INSERT INTO models ( \
               version, taxonomy_version, r2_key, sha256, byte_size, \
               min_client_version, input_desc, output_desc, \
               holdout_report_r2_key, training_run_id, \
               val_metrics, name_metrics, promoted_at \
             ) VALUES ( \
               $1, $2, $3, $4, $5, $6, \
               $7::text::jsonb, $8::text::jsonb, $9, $10, \
               $11::text::jsonb, $12::text::jsonb, now() \
             ) \
             ON CONFLICT (version) DO NOTHING \
             RETURNING id::text AS id, \
               to_char(promoted_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') AS promoted_at",
            &[
                &input.version,
                &input.taxonomy_version,
                &input.r2_key,
                &input.sha256,
                &input.byte_size,
                &input.min_client_version,
                // Bound as JSON text through ::text::jsonb: tokio-postgres
                // has no ToSql for serde_json::Value without the
                // with-serde_json-1 feature, and a bare ::jsonb cast still
                // requires a jsonb-encodable Rust type. json_string
                // double-encodes, matching Bun's storage (see its docs).
                &json_string(&input.input_desc)?,
                &json_string(&input.output_desc)?,
                &input.holdout_report_r2_key,
                &input.training_run_id,
                &json_string(&input.val_metrics)?,
                &json_string(&input.name_metrics)?,
            ],
        )
        .await
        .map_err(db_error)?;
    let Some(published) = published else {
        // Dropping the transaction rolls it back; nothing was recorded.
        return Err(ApiError::with_details(
            ErrorCode::VersionExists,
            "version is already published; bump the version instead",
            serde_json::json!({}),
        )
        .into());
    };
    let id: String = published.get("id");
    let promoted_at: String = published.get("promoted_at");
    // §1.2.20: ids of sources deleted between the training run and the
    // publish match no row and are skipped, not rejected (§4's shape).
    let inline = tx
        .execute(
            "INSERT INTO model_training_sources (model_version, source_id) \
             SELECT $1, s.id FROM sources s \
             WHERE s.id = ANY($2::char(64)[]) \
             ON CONFLICT DO NOTHING",
            &[&input.version, &input.training_source_ids],
        )
        .await
        .map_err(db_error)?;
    // The pages sent ahead for this artifact join in the same transaction.
    let paged = tx
        .execute(
            "INSERT INTO model_training_sources (model_version, source_id) \
             SELECT model_version, source_id FROM model_training_source_pages \
             WHERE model_version = $1 AND model_sha256 = $2 \
             ON CONFLICT DO NOTHING",
            &[&input.version, &input.sha256],
        )
        .await
        .map_err(db_error)?;
    // PINNED (conformance/README.md "Deviations"): the publish consumes
    // EVERY staged page for the version — it deletes all
    // model_training_source_pages for the version, not only the pages whose
    // sha256 matches the published model.
    tx.execute(
        "DELETE FROM model_training_source_pages WHERE model_version = $1",
        &[&input.version],
    )
    .await
    .map_err(db_error)?;
    tx.commit().await.map_err(db_error)?;
    Ok(crate::errors::json_response(
        http::StatusCode::CREATED,
        serde_json::json!({
            "id": id,
            "version": input.version,
            "promoted_at": promoted_at,
            "training_sources_recorded": inline + paged,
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
    let client = checkout(&state.pool).await?;
    let published = client
        .query_opt("SELECT 1 FROM models WHERE version = $1", &[&version])
        .await
        .map_err(db_error)?;
    if published.is_some() {
        return Err(ApiError::new(
            ErrorCode::VersionExists,
            "version is already published; bump the version instead",
        )
        .into());
    }
    let staged = client
        .execute(
            "INSERT INTO model_training_source_pages (model_version, model_sha256, source_id) \
             SELECT $1, $2, s.id FROM sources s \
             WHERE s.id = ANY($3::char(64)[]) \
             ON CONFLICT DO NOTHING",
            &[&version, &sha256, &ids],
        )
        .await
        .map_err(db_error)?;
    Ok(crate::errors::json_response(
        http::StatusCode::OK,
        serde_json::json!({ "version": version, "training_sources_staged": staged }),
    ))
}

/// Deletes training-source pages no publish consumed; run with the retention jobs.
pub async fn purge_stale_training_source_pages(pool: &crate::db::DbPool) -> Result<u64, ApiError> {
    let client = checkout(pool).await?;
    client
        .execute(
            // The "1 day" is a literal: tokio-postgres has no Rust type for
            // an interval, so a bound &str is rejected.
            "DELETE FROM model_training_source_pages \
             WHERE staged_at < now() - INTERVAL '1 day'",
            &[],
        )
        .await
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
    let client = checkout(&state.pool).await?;
    let model = client
        .query_opt(
            "SELECT version, model_type, taxonomy_version, r2_key, sha256, byte_size, \
                    min_client_version, input_desc::text AS input_desc, \
                    output_desc::text AS output_desc, holdout_report_r2_key, \
                    training_run_id, val_metrics::text AS val_metrics, \
                    name_metrics::text AS name_metrics, \
                    to_char(promoted_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') AS promoted_at \
             FROM models \
             WHERE promoted_at IS NOT NULL \
             ORDER BY promoted_at DESC \
             LIMIT 1",
            &[],
        )
        .await
        .map_err(db_error)?;
    let Some(model) = model else {
        return Err(ApiError::new(
            ErrorCode::NoModel,
            "no model has been promoted yet",
        ));
    };
    let version: String = model.get("version");
    let taxonomy_version: i32 = model.get("taxonomy_version");
    // The vocabulary the model trained on: each raw resolves through its
    // greatest mapping at or below the model's taxonomy_version — the same
    // buildVocabulary assembly as GET /api/taxonomy/current (§7.3), scoped
    // to the model's version rather than the farm's current one.
    let rows = client
        .query(
            "SELECT raw, canonical, taxonomy_version \
             FROM ( \
               SELECT DISTINCT ON (raw) raw, canonical, taxonomy_version \
               FROM label_taxonomy \
               WHERE taxonomy_version <= $1 \
               ORDER BY raw, taxonomy_version DESC \
             ) AS resolved \
             ORDER BY raw ASC",
            &[&taxonomy_version],
        )
        .await
        .map_err(db_error)?;
    let rows: Vec<TaxonomyRow> = rows
        .iter()
        .map(|row| TaxonomyRow {
            raw: row.get("raw"),
            canonical: row.get("canonical"),
            taxonomy_version: row.get("taxonomy_version"),
        })
        .collect();
    let jsonb = |value: Option<String>| -> serde_json::Value {
        value
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or(serde_json::Value::Null)
    };
    let r2_key: String = model.get("r2_key");
    let url = r2_client(&state).presign_get(&r2_key).url;
    Ok(json_response_headers(
        http::StatusCode::OK,
        serde_json::json!({
            "version": version,
            "model_type": model.get::<_, String>("model_type"),
            "taxonomy_version": taxonomy_version,
            "r2_key": r2_key,
            "url": url,
            "sha256": model.get::<_, String>("sha256"),
            "byte_size": model.get::<_, Option<i64>>("byte_size"),
            "min_client_version": model.get::<_, Option<String>>("min_client_version"),
            "input_desc": jsonb(model.get("input_desc")),
            "output_desc": jsonb(model.get("output_desc")),
            "holdout_report_r2_key": model.get::<_, Option<String>>("holdout_report_r2_key"),
            "training_run_id": model.get::<_, Option<String>>("training_run_id"),
            "val_metrics": jsonb(model.get("val_metrics")),
            "name_metrics": jsonb(model.get("name_metrics")),
            "vocabulary": build_vocabulary(&rows),
            "promoted_at": model.get::<_, String>("promoted_at"),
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
