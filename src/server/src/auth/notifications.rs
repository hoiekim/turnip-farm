//! Apple server-to-server notifications (BACKEND_DESIGN.md §7.3
//! `POST /api/auth/apple/notifications`).
//!
//! Apple posts here when a user changes their Sign in with Apple account;
//! the URL is registered for the App ID in the Apple Developer account.
//! No session: authenticity comes from Apple's RS256 signature on the
//! `payload` JWT, verified the §7.1 way (no `exp` on notifications).
//!
//! The handler never logs the payload or the parsed events: notification
//! bodies carry the user's email address, which the farm never stores or
//! logs (§8).
//!
//! A port of `src/auth/notifications.ts`.

use std::sync::Arc;

use http::StatusCode;
use hyper::Response;
use serde_json::Value;

use crate::auth::account::delete_account_data;
use crate::auth::apple::{self, AppleError};
use crate::contrib::{internal, log_internal};
use crate::errors::{empty, ApiError, Body, ErrorCode};
use crate::pipeline::{checkout, db_error};
use crate::server::{body_cap_for, AppState, Request};

/// What a parsed notification event dispatches to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationAction {
    /// Delete the user's sessions and clear the stored refresh token.
    /// Contributions stay.
    ConsentRevoked,
    /// Delete everything, as `DELETE /api/account` steps 2–3 — without
    /// calling Apple's revoke endpoint.
    AccountDeleted,
    /// `email-enabled`, `email-disabled`, and anything unknown: 200, and
    /// nothing is stored.
    Ignored,
}

/// The dispatch table for a notification event type.
pub fn action_for_event_type(event_type: &str) -> NotificationAction {
    match event_type {
        "consent-revoked" => NotificationAction::ConsentRevoked,
        "account-deleted" => NotificationAction::AccountDeleted,
        _ => NotificationAction::Ignored,
    }
}

/// The `events` claim, which Apple documents as an object but may arrive as
/// a JSON-encoded string (§7.3). Returns `None` when the type or sub cannot
/// be determined — the caller treats that as a no-op.
pub fn parse_event(events: &Value) -> Option<(String, String)> {
    let value: Value = match events {
        Value::String(text) => serde_json::from_str(text).ok()?,
        Value::Object(_) => events.clone(),
        _ => return None,
    };
    let object = value.as_object()?;
    let event_type = match object.get("type") {
        Some(Value::String(text)) if !text.is_empty() => text.clone(),
        _ => return None,
    };
    let sub = match object.get("sub") {
        Some(Value::String(text)) if !text.is_empty() => text.clone(),
        _ => return None,
    };
    Some((event_type, sub))
}

fn payload_validation_error() -> Response<Body> {
    ApiError::new(
        ErrorCode::ValidationError,
        "payload must be a non-empty string",
    )
    .into_response()
}

pub async fn handle_apple_notifications(state: Arc<AppState>, mut request: Request) -> Response<Body> {
    let cap = body_cap_for(&request.method, &request.path);
    // The body carries the signed payload: there is no earlier auth to
    // run, so this is the first step, capped at the route cap.
    let bytes = match request.read_body(cap).await {
        Ok(bytes) => bytes,
        Err(error) => return error.into_body_error(cap).into_response(),
    };
    let body: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(_) => return payload_validation_error(),
    };
    let payload = match body.get("payload") {
        Some(Value::String(text)) if !text.is_empty() => text.clone(),
        _ => return payload_validation_error(),
    };

    let claims = match apple::verify_notification_payload(&state, &payload).await {
        Ok(claims) => claims,
        Err(error) => {
            // A forged or malformed payload is the sender's fault (401); a
            // JWKS outage is the farm's (500), since whether Apple
            // redelivers is undocumented (§7.3).
            return match error {
                AppleError::InvalidToken => {
                    ApiError::new(ErrorCode::Unauthenticated, "Invalid notification signature")
                        .into_response()
                }
                // A JWKS outage is the farm's fault (500): log it the
                // way the other 500s are, so a silent outage behind a
                // notification is debuggable.
                error => internal(error).into_response(),
            };
        }
    };

    let Some(events) = claims.get("events") else {
        return ok_200();
    };
    let Some((event_type, sub)) = parse_event(events) else {
        return ok_200(); // Unknown type: no-op.
    };
    let client = match checkout(&state.pool).await {
        Ok(client) => client,
        Err(error) => return error.into_response(),
    };
    let known = match client
        .query_opt("SELECT id FROM users WHERE id = $1", &[&sub])
        .await
    {
        Ok(row) => row.is_some(),
        Err(error) => return db_error(error).into_response(),
    };
    // Release the lookup checkout before the branches below: the
    // consent-revoked branch checks out a second connection, and the
    // account-deleted branch runs `delete_account_data`, which checks
    // out its own connections and deletes R2 blobs — holding this one
    // across either would hold two pooled connections at once.
    drop(client);
    if !known {
        return ok_200(); // Unknown sub: no-op.
    }

    match action_for_event_type(&event_type) {
        NotificationAction::ConsentRevoked => {
            // The user stopped using Sign in with Apple for the app; Apple
            // has already invalidated the refresh token, so the stored
            // ciphertext is cleared. Contributions stay; the user can sign
            // in again, or delete the account.
            let client = match checkout(&state.pool).await {
                Ok(client) => client,
                Err(error) => return error.into_response(),
            };
            if let Err(error) = client
                .execute("DELETE FROM sessions WHERE user_id = $1", &[&sub])
                .await
            {
                return db_error(error).into_response();
            }
            if let Err(error) = client
                .execute(
                    "UPDATE users SET apple_refresh_token = NULL WHERE id = $1",
                    &[&sub],
                )
                .await
            {
                return db_error(error).into_response();
            }
            ok_200()
        }
        NotificationAction::AccountDeleted => {
            // The user deleted their Apple Account and can never sign in
            // again to delete their data: run `DELETE /api/account` steps
            // 2 and 3.
            match delete_account_data(&state, &sub).await {
                Ok(()) => ok_200(),
                Err(error) => {
                    // Log the failure the way the other 500s are logged:
                    // without the log line a database or R2 outage behind
                    // a deletion is undebuggable.
                    log_internal(error);
                    ApiError::new(
                        ErrorCode::Internal,
                        "Could not delete the account data; retry later",
                    )
                    .into_response()
                }
            }
        }
        NotificationAction::Ignored => ok_200(),
    }
}

fn ok_200() -> Response<Body> {
    let mut response = Response::new(empty());
    *response.status_mut() = StatusCode::OK;
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_dispatch_covers_the_known_types() {
        assert_eq!(
            action_for_event_type("consent-revoked"),
            NotificationAction::ConsentRevoked
        );
        assert_eq!(
            action_for_event_type("account-deleted"),
            NotificationAction::AccountDeleted
        );
        for ignored in [
            "email-enabled",
            "email-disabled",
            "something-new",
            "",
            "CONSENT-REVOKED",
        ] {
            assert_eq!(
                action_for_event_type(ignored),
                NotificationAction::Ignored,
                "{ignored}"
            );
        }
    }

    #[test]
    fn parse_event_accepts_an_object_or_a_json_string() {
        let object = serde_json::json!({ "type": "consent-revoked", "sub": "user-1" });
        assert_eq!(
            parse_event(&object),
            Some(("consent-revoked".to_string(), "user-1".to_string()))
        );
        let string = Value::String(r#"{"type":"account-deleted","sub":"user-2"}"#.to_string());
        assert_eq!(
            parse_event(&string),
            Some(("account-deleted".to_string(), "user-2".to_string()))
        );
        // Extra fields are ignored.
        let extra =
            serde_json::json!({ "type": "email-enabled", "sub": "user-3", "email": "a@b.c" });
        assert_eq!(
            parse_event(&extra),
            Some(("email-enabled".to_string(), "user-3".to_string()))
        );
    }

    #[test]
    fn parse_event_rejects_anything_without_type_and_sub() {
        for events in [
            serde_json::json!({ "type": "consent-revoked" }),
            serde_json::json!({ "sub": "user-1" }),
            serde_json::json!({}),
            serde_json::json!({ "type": "", "sub": "user-1" }),
            serde_json::json!({ "type": "consent-revoked", "sub": "" }),
            serde_json::json!({ "type": 42, "sub": "user-1" }),
            serde_json::json!("not json"),
            serde_json::json!([1, 2]),
            serde_json::json!(null),
        ] {
            assert_eq!(parse_event(&events), None, "{events}");
        }
        // A JSON string that isn't an object.
        assert_eq!(parse_event(&Value::String("[1]".to_string())), None);
    }
}
