//! Contribution consent (BACKEND_DESIGN.md §1.2.17, §7.3 POST
//! /api/consent), a port of `src/consent.ts`. The app records each
//! agreement to its contribution disclosure here, and the contribution
//! writes refuse an account that has not agreed to the current version,
//! so a disclosure change asks everyone again once.

use std::sync::Arc;

use http::StatusCode;
use serde_json::{json, Value};

use super::region::{invalid_storefront_country, refuse_storefront};
use super::validate::as_js_integer;
use super::{
    authenticate_client, empty_response, invalid, parse_body_lenient,
    require_consent as require_consent_shared, take_user_rate_limit,
};
use crate::errors::Body;
use crate::pipeline::db_error;
use crate::server::{AppState, Request, MAX_JSON_BODY_BYTES};
use hyper::Response;

/// The first disclosure version that tells users attribution is kept until
/// they delete it. A historical fact, not a setting.
pub const RETENTION_UNTIL_DELETION_DISCLOSURE: u32 = 3;

// Postgres INTEGER.
const MAX_DISCLOSURE_VERSION: i64 = 2_147_483_647;

/// `403 CONSENT_REQUIRED` unless the account agreed to the current
/// disclosure version or a later one, else `Ok(())`. The contribution
/// writes call it after authentication and rate limiting, before any
/// other work.
pub async fn require_consent(state: &AppState, user_id: &str) -> Result<(), Response<Body>> {
    require_consent_shared(state, user_id).await
}

// POST /api/consent {"disclosure_version": int, "age_confirmed": true,
// "storefront_country": alpha-3} → 204.
pub async fn handle_post_consent(state: Arc<AppState>, mut req: Request) -> Response<Body> {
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

    let version = body.as_ref().and_then(|b| b.get("disclosure_version"));
    let version = version.and_then(as_js_integer);
    let Some(version) = version.filter(|v| (1..=MAX_DISCLOSURE_VERSION).contains(v)) else {
        return invalid(
            "disclosure_version must be a positive integer",
            json!({ "field": "disclosure_version" }),
        )
        .into_response();
    };
    let age_confirmed = body
        .as_ref()
        .and_then(|b| b.get("age_confirmed"))
        .is_some_and(|v| *v == Value::Bool(true));
    if !age_confirmed {
        return invalid(
            "age_confirmed must be true",
            json!({ "field": "age_confirmed" }),
        )
        .into_response();
    }
    if let Some(storefront) = invalid_storefront_country(body.as_ref()) {
        return storefront;
    }

    let client = match super::pool_client(&state).await {
        Ok(client) => client,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = client
        .execute(
            "INSERT INTO consents (user_id, disclosure_version) VALUES ($1, $2) \
             ON CONFLICT (user_id, disclosure_version) DO NOTHING",
            &[&user_id, &(version as i32)],
        )
        .await
    {
        return db_error(error).into_response();
    }
    empty_response(StatusCode::NO_CONTENT)
}
