//! Farm sessions (BACKEND_DESIGN.md §7.1): Apple's identity token is
//! verified once, at sign-in; every other request carries an opaque farm
//! session token.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use hoie_database_client::{
    Batch, Bound, Db, DbError, Delete, Insert, KeyRange, PRIMARY, Query, Timestamp, Update, Uuid,
    col, days, excluded, hours, now,
};
use http::header::{HeaderValue, WWW_AUTHENTICATE};
use http::StatusCode;
use hyper::Response;
use serde_json::json;

use crate::auth::apple::{self, AppleError};
use crate::auth::tokens::{encrypt_refresh_token, new_session_token, sha256_hex};
use crate::contrib::internal;
use crate::db::timestamp_to_chrono;
use crate::errors::{empty, json_response, ApiError, Body, ErrorCode};
use crate::server::{body_cap_for, AppState, BodyError, BodyReadError, Request};

fn db_error(error: DbError) -> ApiError {
    eprintln!("database error: {error:?}");
    ApiError::internal()
}

/// A 401 always means "sign in again".
pub fn unauthenticated(message: &str) -> Response<Body> {
    let mut response = ApiError::new(ErrorCode::Unauthenticated, message).into_response();
    response
        .headers_mut()
        .insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    response
}

pub fn bearer_token(request: &Request) -> Option<String> {
    let value = request
        .headers
        .get(http::header::AUTHORIZATION)?
        .to_str()
        .ok()?;
    let trimmed = value.trim();
    // `^Bearer +(\S+)$`, case-insensitive, on the trimmed value: the
    // scheme, then at least one space, then a token with no whitespace.
    let scheme = trimmed.get(..6)?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let rest = &trimmed[6..];
    let token = rest.trim_start_matches(' ');
    if rest == token || token.is_empty() || token.contains(char::is_whitespace) {
        return None;
    }
    Some(token.to_string())
}

fn rfc3339(date: DateTime<Utc>) -> String {
    date.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn sign_in_validation_error() -> Response<Body> {
    ApiError::new(
        ErrorCode::ValidationError,
        "identity_token, authorization_code, and nonce must be non-empty strings",
    )
    .into_response()
}

struct SignInBody {
    identity_token: String,
    authorization_code: String,
    nonce: String,
}

/// Why a sign-in body was rejected (small, so it can ride in a `Result`).
/// `Timeout` is the bare 408 — the body never arrived — and `Internal` a
/// stream failure; neither carries the validation error shape.
enum SignInBodyError {
    Invalid,
    TooLarge(usize),
    Timeout,
    Internal,
}

async fn read_sign_in_body(request: &mut Request) -> Result<SignInBody, SignInBodyError> {
    let cap = body_cap_for(&request.method, &request.path);
    // The body is the credential material: there is no earlier auth to
    // run, so this is the first step, capped at the route cap.
    let bytes = request.read_body(cap).await.map_err(|error| match error {
        BodyReadError::OverCap | BodyReadError::TooLarge => SignInBodyError::TooLarge(cap),
        BodyReadError::Timeout => SignInBodyError::Timeout,
        BodyReadError::Failed => SignInBodyError::Internal,
    })?;
    let value: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| SignInBodyError::Invalid)?;
    let object = value.as_object().ok_or(SignInBodyError::Invalid)?;
    let field = |name: &str| match object.get(name) {
        Some(serde_json::Value::String(text)) if !text.is_empty() => Some(text.clone()),
        _ => None,
    };
    match (
        field("identity_token"),
        field("authorization_code"),
        field("nonce"),
    ) {
        (Some(identity_token), Some(authorization_code), Some(nonce)) => Ok(SignInBody {
            identity_token,
            authorization_code,
            nonce,
        }),
        _ => Err(SignInBodyError::Invalid),
    }
}

fn apple_error_response(error: AppleError) -> Response<Body> {
    match error {
        AppleError::InvalidToken => unauthenticated("Sign in with Apple failed"),
        AppleError::Unavailable => ApiError::new(
            ErrorCode::AppleUnavailable,
            "Sign in with Apple is unavailable; retry later",
        )
        .into_response(),
        AppleError::Internal(message) => internal(message).into_response(),
    }
}

/// POST /api/auth/apple (§7.3).
pub async fn handle_sign_in(state: Arc<AppState>, mut request: Request) -> Response<Body> {
    let body = match read_sign_in_body(&mut request).await {
        Ok(body) => body,
        Err(SignInBodyError::Invalid) => return sign_in_validation_error(),
        Err(SignInBodyError::TooLarge(cap)) => {
            return ApiError::body_too_large(cap).into_response();
        }
        Err(SignInBodyError::Timeout) => return BodyError::Timeout.into_response(),
        Err(SignInBodyError::Internal) => {
            return internal("sign-in body stream failed").into_response();
        }
    };

    // 1. The identity token, bound to this sign-in attempt by its nonce.
    let identity = match apple::verify_identity_token(&state, &body.identity_token).await {
        Ok(identity) => identity,
        Err(error) => return apple_error_response(error),
    };
    if identity.nonce.as_deref() != Some(sha256_hex(&body.nonce).as_str()) {
        return unauthenticated("Sign in with Apple failed");
    }

    // 2–3. The code exchange; Apple's own id_token must name the same user.
    let exchanged_tokens = match apple::exchange_code(&state, &body.authorization_code).await {
        Ok(tokens) => tokens,
        Err(error) => return apple_error_response(error),
    };
    let exchanged = match apple::verify_identity_token(&state, &exchanged_tokens.id_token).await {
        Ok(identity) => identity,
        Err(error) => return apple_error_response(error),
    };
    if exchanged.sub != identity.sub {
        return unauthenticated("Sign in with Apple failed");
    }

    // 4. User, purge, and session in one transaction (§4). A blocked user
    // still gets a session (§1.2.16); other endpoints answer 403.
    let user_id = identity.sub;
    let sealed = match encrypt_refresh_token(
        &state.config.apple.refresh_token_key,
        &user_id,
        &exchanged_tokens.refresh_token,
    ) {
        Ok(sealed) => sealed,
        Err(error) => return internal(error).into_response(),
    };
    let session_token = new_session_token();
    let token_hash = sha256_hex(&session_token);
    let expires_at = match create_session(&state, &user_id, sealed, &token_hash).await {
        Ok(expires_at) => expires_at,
        Err(error) => return internal(error).into_response(),
    };
    json_response(
        StatusCode::OK,
        json!({ "session_token": session_token, "expires_at": rfc3339(expires_at) }),
    )
}

/// Inserts (or refreshes) the user, purges every expired session, and
/// inserts the new 90-day session, in one transaction. Returns the new
/// session's `expires_at`.
async fn create_session(
    state: &AppState,
    user_id: &str,
    sealed_refresh_token: Vec<u8>,
    token_hash: &str,
) -> anyhow::Result<DateTime<Utc>> {
    let mut results = state
        .pool
        .batch(
            Batch::new()
                .add(
                    Insert::into("users")
                        .set("id", user_id)
                        .set("apple_refresh_token", sealed_refresh_token)
                        .on_conflict_update(PRIMARY)
                        .update("apple_refresh_token", excluded("apple_refresh_token"))
                        .update("last_active_at", now())
                        .update("updated_at", now()),
                )
                .add(Delete::from("sessions").index(
                    "sessions_expires_at_idx",
                    KeyRange::new(Bound::Unbounded, Bound::excluded([now()])),
                ))
                .add(
                    Insert::into("sessions")
                        .set("user_id", user_id)
                        .set("token_hash", token_hash)
                        .set("expires_at", now() + days(90))
                        .returning(["expires_at"]),
                ),
        )
        .await?;
    let expires_at: Timestamp = results
        .pop()
        .expect("session creation batch returns three results")
        .one()?
        .get("expires_at")?;
    Ok(timestamp_to_chrono(expires_at))
}

/// POST /api/auth/signout (§7.3): no auth check, so a client can always
/// sign out cleanly; 204 whether or not a session matched.
pub async fn handle_sign_out(state: Arc<AppState>, request: Request) -> Response<Body> {
    let Some(token) = bearer_token(&request) else {
        return no_content();
    };
    match state
        .pool
        .delete(Delete::from("sessions").index(
            "sessions_token_hash_key",
            KeyRange::eq([sha256_hex(&token)]),
        ))
        .await
    {
        Ok(_) => no_content(),
        Err(error) => db_error(error).into_response(),
    }
}

fn no_content() -> Response<Body> {
    let mut response = Response::new(empty());
    *response.status_mut() = StatusCode::NO_CONTENT;
    response
}

/// Authenticates a client request by its session token: returns the
/// caller's user ID, or the error response to send. Route handlers start
/// with
///
/// ```ignore
/// let user_id = match authenticate_client(&state, &request, false).await {
///     Ok(user_id) => user_id,
///     Err(response) => return response,
/// };
/// ```
///
/// Account data is then scoped with `user_id`; contributions are reached
/// only through source keys (§7.2). `allow_blocked` is for the endpoints
/// a blocked user may still use (§1.2.16).
pub async fn authenticate_client(
    state: &AppState,
    request: &Request,
    allow_blocked: bool,
) -> Result<String, Response<Body>> {
    let Some(token) = bearer_token(request) else {
        return Err(unauthenticated("Missing session token"));
    };
    let row = state
        .pool
        .query_opt(
            Query::table("sessions")
                .alias("s")
                .index("sessions_token_hash_key", KeyRange::eq([sha256_hex(&token)]))
                .join(Query::table("users").alias("u").key([col("s.user_id")]))
                .filter(col("s.expires_at").gt(now()))
                .select("id", col("s.id"))
                .select("user_id", col("s.user_id"))
                .select("is_blocked", col("u.is_blocked"))
                .select("slide_session", col("s.last_used_at").lt(now() - days(1)))
                .select("touch_user", col("u.last_active_at").lt(now() - hours(1))),
        )
        .await
        .map_err(|error| db_error(error).into_response())?;
    let Some(mut row) = row else {
        return Err(unauthenticated("Invalid or expired session"));
    };
    let session_id: Uuid = row
        .take("id")
        .map_err(|error| db_error(error).into_response())?;
    let user_id: String = row
        .take("user_id")
        .map_err(|error| db_error(error).into_response())?;
    let is_blocked: bool = row
        .take("is_blocked")
        .map_err(|error| db_error(error).into_response())?;
    let slide_session: bool = row
        .take("slide_session")
        .map_err(|error| db_error(error).into_response())?;
    let touch_user: bool = row
        .take("touch_user")
        .map_err(|error| db_error(error).into_response())?;
    if is_blocked && !allow_blocked {
        return Err(ApiError::new(ErrorCode::AccountBlocked, "Account blocked").into_response());
    }

    // Slide the idle expiry at most once a day, so reads don't become
    // writes. The filter guard keeps concurrent requests from sliding it
    // twice.
    if slide_session {
        let _ = state
            .pool
            .update(
                Update::table("sessions")
                    .key([session_id])
                    .filter(col("last_used_at").lt(now() - days(1)))
                    .set("last_used_at", now())
                    .set("expires_at", now() + days(90)),
            )
            .await;
    }
    // Account activity for the 24-month idle deletion (§1.2.17), at most
    // hourly for the same reason.
    if touch_user {
        let _ = state
            .pool
            .update(
                Update::table("users")
                    .key([user_id.as_str()])
                    .filter(col("last_active_at").lt(now() - hours(1)))
                    .set("last_active_at", now()),
            )
            .await;
    }
    Ok(user_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::Request as ServerRequest;
    use http::{HeaderMap, Method};
    use std::collections::HashMap;
    use std::time::{Duration, SystemTime};

    fn request_with_auth(header: Option<&str>) -> ServerRequest {
        let mut headers = HeaderMap::new();
        if let Some(value) = header {
            headers.insert(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(value).unwrap(),
            );
        }
        ServerRequest {
            method: Method::GET,
            path: "/api/account".to_string(),
            query: String::new(),
            headers,
            peer: None,
            body: None,
            params: HashMap::new(),
        }
    }

    #[test]
    fn bearer_token_parsing() {
        let token = "A".repeat(43);
        assert_eq!(
            bearer_token(&request_with_auth(Some(&format!("Bearer {token}")))),
            Some(token.clone())
        );
        // Case-insensitive scheme, extra spaces, surrounding whitespace.
        assert_eq!(
            bearer_token(&request_with_auth(Some(&format!("bearer  {token} ")))),
            Some(token.clone())
        );
        assert_eq!(bearer_token(&request_with_auth(Some("Bearer"))), None);
        assert_eq!(bearer_token(&request_with_auth(Some("Bearer "))), None);
        assert_eq!(bearer_token(&request_with_auth(Some("Bearertoken"))), None);
        assert_eq!(bearer_token(&request_with_auth(Some("Bearer a b"))), None);
        assert_eq!(bearer_token(&request_with_auth(Some("Basic abc"))), None);
        assert_eq!(bearer_token(&request_with_auth(None)), None);
    }

    #[test]
    fn rfc3339_drops_fractional_seconds() {
        let date =
            DateTime::<Utc>::from(SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000));
        assert_eq!(rfc3339(date), "2027-01-15T08:00:00Z");
    }
}
