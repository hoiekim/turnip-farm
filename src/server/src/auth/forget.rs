//! The `/forget-me` page's endpoints (BACKEND_DESIGN.md §1.2.32, §7.3):
//! deleting an account, or what it contributed in a recent period, from the
//! web, without the app.
//!
//! `GET /api/auth/web` tells the page which providers it can offer.
//! `POST /api/account/forget` takes the provider's ID token together with
//! the action, so the farm verifies, acts and answers in one request. It
//! opens no session and creates no account.

use std::sync::Arc;

use hoie_database_client::{Db, Query, Timestamp};
use http::StatusCode;
use hyper::Response;
use serde_json::{json, Value};

use crate::auth::account::{account_deletion_response, delete_account, delete_contributions};
use crate::auth::apple;
use crate::auth::google;
use crate::auth::sessions::{apple_error_response, google_error_response, unauthenticated};
use crate::auth::tokens::sha256_hex;
use crate::contrib::{internal, log_internal};
use crate::errors::{json_response, ApiError, Body, ErrorCode};
use crate::pipeline::json_response_headers;
use crate::server::{body_cap_for, read_json_body, AppState, Request};

/// GET /api/auth/web (§7.3): the client IDs the page signs in with, `null`
/// for a provider that isn't configured. Public, like the manifest.
pub async fn handle_web_config(state: Arc<AppState>, _request: Request) -> Response<Body> {
    json_response_headers(
        StatusCode::OK,
        json!({
            "apple_client_id": state.config.apple_web_client_id,
            "google_client_id": state.config.google_client_id,
        }),
        &[("cache-control", "max-age=300")],
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Provider {
    Apple,
    Google,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Account,
    /// Contributions from the last `Some(days)` days, or all of them.
    Contributions(Option<i64>),
}

#[derive(Debug)]
struct ForgetRequest {
    provider: Provider,
    id_token: String,
    nonce: String,
    action: Action,
}

/// Reads the body's fields in order; the first bad one is the error, as
/// `(field, message)`.
fn parse_request(body: &Value) -> Result<ForgetRequest, (&'static str, &'static str)> {
    let text = |name: &str| match body.get(name) {
        Some(Value::String(text)) => Some(text.as_str()),
        _ => None,
    };
    let provider = match text("provider") {
        Some("apple") => Provider::Apple,
        Some("google") => Provider::Google,
        _ => return Err(("provider", "provider must be apple or google")),
    };
    let non_empty = |name: &'static str, message: &'static str| match text(name) {
        Some(value) if !value.is_empty() => Ok(value.to_string()),
        _ => Err((name, message)),
    };
    let id_token = non_empty("id_token", "id_token must be a non-empty string")?;
    let nonce = non_empty("nonce", "nonce must be a non-empty string")?;
    let action = match text("delete") {
        Some("account") => match body.get("period") {
            None | Some(Value::Null) => Action::Account,
            Some(_) => {
                return Err(("period", "period applies only when delete is contributions"));
            }
        },
        Some("contributions") => Action::Contributions(match text("period") {
            Some("day") => Some(1),
            Some("week") => Some(7),
            Some("month") => Some(30),
            Some("all") => None,
            _ => return Err(("period", "period must be day, week, month or all")),
        }),
        _ => return Err(("delete", "delete must be account or contributions")),
    };
    Ok(ForgetRequest { provider, id_token, nonce, action })
}

/// POST /api/account/forget (§7.3).
pub async fn handle_forget(state: Arc<AppState>, mut request: Request) -> Response<Body> {
    // The body is the credential, so it is read first, capped at the route
    // cap; there is no earlier authentication to run.
    let cap = body_cap_for(&request.method, &request.path);
    let body = match read_json_body(&mut request, cap).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    let forget = match parse_request(&body) {
        Ok(forget) => forget,
        Err((field, message)) => {
            return ApiError::with_details(
                ErrorCode::ValidationError,
                message,
                json!({ "field": field }),
            )
            .into_response();
        }
    };

    // 1–2. A configured provider, its ID token, and the nonce that binds the
    // token to this page's sign-in.
    let user_id = match forget.provider {
        Provider::Apple => {
            let Some(client_id) = state.config.apple_web_client_id.as_deref() else {
                return ApiError::new(ErrorCode::NotFound, "Not found").into_response();
            };
            let identity =
                match apple::verify_web_identity_token(&state, client_id, &forget.id_token).await {
                    Ok(identity) => identity,
                    Err(error) => return apple_error_response(error),
                };
            if identity.nonce.as_deref() != Some(sha256_hex(&forget.nonce).as_str()) {
                return unauthenticated("Sign in with Apple failed");
            }
            identity.sub
        }
        Provider::Google => {
            let Some(client_id) = state.config.google_client_id.as_deref() else {
                return ApiError::new(ErrorCode::NotFound, "Not found").into_response();
            };
            let identity =
                match google::verify_id_token(&state, client_id, &forget.id_token).await {
                    Ok(identity) => identity,
                    Err(error) => return google_error_response(error),
                };
            if identity.nonce.as_deref() != Some(sha256_hex(&forget.nonce).as_str()) {
                return unauthenticated("Sign in with Google failed");
            }
            let key = google::derive_account_key(&state.config.apple.refresh_token_key);
            google::user_id(&key, &identity.sub)
        }
    };

    // 3. The account must exist; this endpoint never creates one.
    match state
        .pool
        .query_opt(Query::table("users").key([user_id.as_str()]).columns(["id"]))
        .await
    {
        Ok(Some(_)) => {}
        Ok(None) => {
            return ApiError::with_details(
                ErrorCode::NotFound,
                "No Turnip account for this sign-in",
                json!({ "reason": "no_account" }),
            )
            .into_response();
        }
        Err(error) => return internal(error).into_response(),
    }

    // 4–5. The action.
    match forget.action {
        Action::Account => account_deletion_response(delete_account(&state, &user_id).await),
        Action::Contributions(within_days) => {
            let since = match within_days {
                None => None,
                Some(days) => match state.pool.now().await {
                    Ok(now) => Some(Timestamp(now.micros() - days * 86_400 * 1_000_000)),
                    Err(error) => return internal(error).into_response(),
                },
            };
            match delete_contributions(&state, &user_id, since).await {
                Ok(deleted) => json_response(StatusCode::OK, json!({ "sources_deleted": deleted })),
                Err(error) => {
                    log_internal(&error);
                    ApiError::new(
                        ErrorCode::Internal,
                        "Could not delete the contributions; retry later",
                    )
                    .into_response()
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(body: Value) -> Result<ForgetRequest, (&'static str, &'static str)> {
        parse_request(&body)
    }

    #[test]
    fn reads_each_action_and_period() {
        let base = json!({ "provider": "google", "id_token": "t", "nonce": "n" });
        let with = |extra: Value| {
            let mut body = base.clone();
            body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            parse(body)
        };
        assert_eq!(with(json!({ "delete": "account" })).unwrap().action, Action::Account);
        assert_eq!(
            with(json!({ "delete": "account", "period": null })).unwrap().action,
            Action::Account
        );
        for (period, days) in [("day", Some(1)), ("week", Some(7)), ("month", Some(30)), ("all", None)] {
            assert_eq!(
                with(json!({ "delete": "contributions", "period": period })).unwrap().action,
                Action::Contributions(days),
                "{period}"
            );
        }
        let apple = parse(json!({ "provider": "apple", "id_token": "t", "nonce": "n", "delete": "account" }));
        assert_eq!(apple.unwrap().provider, Provider::Apple);
    }

    #[test]
    fn names_the_first_bad_field() {
        for (body, field) in [
            (json!({}), "provider"),
            (json!({ "provider": "facebook" }), "provider"),
            (json!({ "provider": "apple" }), "id_token"),
            (json!({ "provider": "apple", "id_token": "" }), "id_token"),
            (json!({ "provider": "apple", "id_token": 1 }), "id_token"),
            (json!({ "provider": "apple", "id_token": "t" }), "nonce"),
            (json!({ "provider": "apple", "id_token": "t", "nonce": "n" }), "delete"),
            (json!({ "provider": "apple", "id_token": "t", "nonce": "n", "delete": "everything" }), "delete"),
            (json!({ "provider": "apple", "id_token": "t", "nonce": "n", "delete": "contributions" }), "period"),
            (json!({ "provider": "apple", "id_token": "t", "nonce": "n", "delete": "contributions", "period": "year" }), "period"),
            (json!({ "provider": "apple", "id_token": "t", "nonce": "n", "delete": "account", "period": "week" }), "period"),
        ] {
            assert_eq!(parse(body.clone()).unwrap_err().0, field, "{body}");
        }
    }
}
