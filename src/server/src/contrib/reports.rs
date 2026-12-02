//! Reports (BACKEND_DESIGN.md §7.3), a port of
//! `src/reports.ts`. POST /api/reports — a signed-in user reports a bad
//! source, clip, or label: `{target_type, target_id, reason}` → 201
//! `{id}`. Reports are a moderation queue; they change no training data
//! by themselves. The target is NOT looked up: `reports.target_id` has no
//! foreign key, and an existence check would make source and clip ids an
//! existence oracle (§7.2 ownership privacy). Nothing about the request
//! is logged: a database failure logs only the database error itself,
//! never a user id next to a target id (§8).

use std::sync::Arc;

use http::StatusCode;
use serde_json::json;

use crate::errors::{json_response, Body};
use crate::pipeline::db_error;
use crate::server::{read_json_body, AppState, Request, MAX_JSON_BODY_BYTES};
use hyper::Response;

use super::validate::{is_uuid, is_video_id, js_len, js_trim};
use super::{authenticate_client, invalid, pool_client, take_user_rate_limit};

const MAX_REASON_LEN: usize = 1000;

/// POST /api/reports.
pub async fn handle_post_report(state: Arc<AppState>, mut req: Request) -> Response<Body> {
    let user_id = match authenticate_client(&state, &req).await {
        Ok(user_id) => user_id,
        Err(response) => return response,
    };
    if let Some(limited) = take_user_rate_limit(&state, &user_id) {
        return limited;
    }
    let body = match read_json_body(&mut req, MAX_JSON_BODY_BYTES).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };

    let target_type = body.get("target_type").and_then(|v| v.as_str());
    let Some(target_type) = target_type.filter(|t| matches!(*t, "source" | "clip" | "label"))
    else {
        return invalid(
            "target_type must be source, clip, or label",
            json!({ "allowed": ["source", "clip", "label"] }),
        )
        .into_response();
    };
    let target_id = body.get("target_id").and_then(|v| v.as_str());
    let valid_id = match target_type {
        "source" => target_id.is_some_and(is_video_id),
        _ => target_id.is_some_and(is_uuid),
    };
    if !valid_id {
        let message = if target_type == "source" {
            "target_id must be a 64-char lowercase hex video id for a source".to_string()
        } else {
            format!("target_id must be a UUID for a {target_type}")
        };
        return invalid(message, json!({})).into_response();
    }
    let target_id = target_id.unwrap();
    let reason = body.get("reason").and_then(|v| v.as_str());
    let Some(reason) = reason else {
        return invalid(
            "reason must be a non-empty string",
            json!({ "maxLength": MAX_REASON_LEN }),
        )
        .into_response();
    };
    if js_trim(reason).is_empty() || js_len(reason) > MAX_REASON_LEN {
        return invalid(
            "reason must be a non-empty string",
            json!({ "maxLength": MAX_REASON_LEN }),
        )
        .into_response();
    }
    // UUIDs are matched case-insensitively; store them as Postgres prints
    // them. The reason is stored trimmed; the length check above is on
    // the untrimmed string, as in the Bun code.
    let target_id = target_id.to_lowercase();
    let reason = js_trim(reason);

    let client = match pool_client(&state).await {
        Ok(client) => client,
        Err(error) => return error.into_response(),
    };
    let row = client
        .query_one(
            "INSERT INTO reports (reporter_user_id, target_type, target_id, reason) \
             VALUES ($1, $2, $3, $4) RETURNING id::text AS id",
            &[&user_id, &target_type, &target_id, &reason],
        )
        .await;
    let row = match row {
        Ok(row) => row,
        Err(error) => return db_error(error).into_response(),
    };
    json_response(
        StatusCode::CREATED,
        json!({ "id": row.get::<_, String>("id") }),
    )
}
