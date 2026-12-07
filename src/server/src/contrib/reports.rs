//! Reports (BACKEND_DESIGN.md §7.3). POST /api/reports — a signed-in user
//! reports a bad source, clip, or label: `{target_type, target_id, reason}`
//! → 201 `{id}`. Reports are a moderation queue; they change no training
//! data by themselves. The target is NOT looked up: `reports.target_id` has
//! no foreign key, and an existence check would make source and clip ids an
//! existence oracle (§7.2 ownership privacy). Nothing about the request is
//! logged: a database failure logs only the database error itself, never a
//! user id next to a target id (§8).

use std::sync::Arc;

use hoie_database_client::{Db, Insert, Uuid};
use http::StatusCode;
use hyper::Response;
use serde_json::json;

use crate::errors::{json_response, Body};
use crate::server::{read_json_body, AppState, Request, MAX_JSON_BODY_BYTES};

use super::validate::{is_uuid, is_video_id, js_len, js_trim};
use super::{authenticate_client, db_error, invalid, pool, take_user_rate_limit};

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
    // UUIDs are matched case-insensitively; store them in canonical lowercase.
    // The reason is stored trimmed; the length check above is on the untrimmed
    // string.
    let target_id = target_id.to_lowercase();
    let reason = js_trim(reason);

    let inserted = pool(&state)
        .insert(
            Insert::into("reports")
                .set("reporter_user_id", user_id.as_str())
                .set("target_type", target_type)
                .set("target_id", target_id.as_str())
                .set("reason", reason)
                .returning(["id"]),
        )
        .await;
    let id: Uuid = match inserted.and_then(|rows| rows.one()?.get("id")) {
        Ok(id) => id,
        Err(error) => return db_error(error).into_response(),
    };
    json_response(StatusCode::CREATED, json!({ "id": id.to_string() }))
}
