//! The maintainer's sign-in for the /admin page, a port of
//! `src/auth/admin.ts`: the `/auth/login`, `/auth/callback`, `/auth/logout`
//! and `/auth/events` routes, a session row per sign-in with the refresh
//! token, a re-check of the role when the access token would have expired,
//! and `GET /api/admin/session`.
//!
//! The auth service's protocol lives in `auth_client.rs`; this file holds
//! the farm's side. An admin session is the `admin` role on the farm's
//! service in auth, signed in with a second factor. Nothing here touches
//! users, sources or attribution, and no token is logged.
//!
//! The session lookup is a shared seam: the pipeline module's
//! `/api/admin/*` routes use the same `require_admin_session` this file's
//! own `GET /api/admin/session` handler uses, so a session means the same
//! thing on every admin route. The response-header contract: the 401
//! carries `Cache-Control: no-store`; success responses of admin GETs
//! carry it too — the pipeline handlers add it themselves, as
//! `src/admin.ts` does.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use http::header::{CACHE_CONTROL, LOCATION, SET_COOKIE};
use http::{Method, StatusCode};
use hyper::Response;
use serde_json::json;

use crate::auth::auth_client::{AuthClient, AuthError};
use crate::auth::tokens::{new_session_token, sha256_hex};
use crate::contrib::internal;
use crate::db::DbPool;
use crate::errors::{empty, json_response, ApiError, Body, ErrorCode};
use crate::pipeline::{checkout, db_error};
use crate::server::{AppState, BodyError, BodyReadError, Request};

/// The role on the farm's service that opens the admin endpoints.
pub const ADMIN_ROLE: &str = "admin";

/// The cookie holding an admin session's token; `__Host-` keeps sibling hosts from setting it.
pub const ADMIN_COOKIE: &str = "__Host-turnip-admin";

/// A session ends this long after sign-in, whatever its re-checks say.
pub const ADMIN_SESSION_TTL_S: i64 = 12 * 60 * 60;

/// auth answers a sign-in older than a day with a fresh sign-in (`max_age`).
pub const ADMIN_MAX_AGE_S: i64 = 24 * 60 * 60;

/// The largest event body read; a Security Event Token is a few hundred bytes.
const MAX_EVENT_BYTES: usize = 64 * 1024;

const NO_STORE: &str = "no-store";

/// A live admin session, as the admin routes see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminSession {
    pub id: String,
    pub username: String,
    pub role: String,
}

/// Why the callback sent the browser back to /admin without a session; the page explains each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignInFailure {
    Failed,
    Unavailable,
    Forbidden,
    MfaRequired,
}

impl SignInFailure {
    fn as_str(self) -> &'static str {
        match self {
            SignInFailure::Failed => "failed",
            SignInFailure::Unavailable => "unavailable",
            SignInFailure::Forbidden => "forbidden",
            SignInFailure::MfaRequired => "mfa_required",
        }
    }
}

fn not_found() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "Not found")
}

/// The farm's public origin, from `AUTH_REDIRECT_URI`: writes must come
/// from it. `None` when admin sign-in isn't configured.
fn admin_origin(state: &AppState) -> Option<String> {
    let config = state.config.admin_auth.as_ref()?;
    url::Url::parse(&config.redirect_uri)
        .ok()
        .map(|url| url.origin().ascii_serialization())
}

fn session_cookie(token: &str, max_age_s: i64) -> String {
    format!("{ADMIN_COOKIE}={token}; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age={max_age_s}")
}

fn read_cookie(req: &Request, name: &str) -> Option<String> {
    let header = req.headers.get(http::header::COOKIE)?.to_str().ok()?;
    crate::auth::auth_client::read_cookie(Some(header), name)
}

fn redirect_response(location: &str, cookies: &[String], status: StatusCode) -> Response<Body> {
    let mut response = Response::new(empty());
    *response.status_mut() = status;
    response.headers_mut().insert(
        LOCATION,
        http::header::HeaderValue::from_str(location)
            .expect("the redirect location is a valid header value"),
    );
    response.headers_mut().insert(
        CACHE_CONTROL,
        http::header::HeaderValue::from_static(NO_STORE),
    );
    for cookie in cookies {
        response.headers_mut().append(
            SET_COOKIE,
            http::header::HeaderValue::from_str(cookie)
                .expect("the cookie is a valid header value"),
        );
    }
    response
}

/// Converts a `require_admin_session` failure to its response. The 401
/// carries `Cache-Control: no-store`, exactly as `authenticateAdmin`'s
/// `unauthenticated()` does in `src/auth/admin.ts`; the 403, 404 and 503
/// carry no extra header. The admin routes must use
/// this (not a bare `into_response`) for the same reason.
pub fn admin_auth_error_response(error: ApiError) -> Response<Body> {
    let mut response = error.into_response();
    if response.status() == StatusCode::UNAUTHORIZED {
        response.headers_mut().insert(
            CACHE_CONTROL,
            http::header::HeaderValue::from_static(NO_STORE),
        );
    }
    response
}

/// A write must come from the farm's own pages: the Origin header, which
/// page scripts can't set, names the farm's origin. SameSite=Lax already
/// keeps the cookie off cross-site writes; this is the second layer.
pub fn is_same_origin(req: &Request, origin: &str) -> bool {
    req.headers
        .get(http::header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        == Some(origin)
}

fn is_valid_session_token(token: &str) -> bool {
    token.len() == 43
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

async fn delete_session(pool: &DbPool, token_hash: &str) -> Result<Option<String>, ApiError> {
    let client = checkout(pool).await?;
    let rows = client
        .query(
            "DELETE FROM admin_sessions WHERE token_hash = $1 RETURNING refresh_token",
            &[&token_hash],
        )
        .await
        .map_err(db_error)?;
    Ok(rows
        .first()
        .and_then(|row| row.get::<_, Option<String>>("refresh_token")))
}

/// The admin session a request carries, or the refusal for it:
/// 404 when sign-in isn't configured, 401 without a live admin session,
/// 403 for a write from another origin, 503 when auth has been unreachable
/// for longer than the re-check window allows.
///
/// This is the one session lookup every admin route uses — the
/// `/api/admin/*` routes call it too, so a session means the
/// same thing everywhere. The caller turns an `Err` into a response with
/// `admin_auth_error_response` (the 401 needs `Cache-Control: no-store`)
/// and adds `Cache-Control: no-store` to its own success responses.
pub async fn require_admin_session(
    state: &AppState,
    req: &Request,
) -> Result<AdminSession, ApiError> {
    let origin = match admin_origin(state) {
        Some(origin) => origin,
        None => return Err(not_found()),
    };
    let client = match AuthClient::for_state(state) {
        Some(client) => client,
        None => return Err(not_found()),
    };
    if req.method != Method::GET && req.method != Method::HEAD && !is_same_origin(req, &origin) {
        return Err(ApiError::new(
            ErrorCode::Forbidden,
            "Admin writes must come from the farm's own pages",
        ));
    }
    let unauthenticated = || ApiError::new(ErrorCode::Unauthenticated, "Sign in at /auth/login");
    let token = match read_cookie(req, ADMIN_COOKIE) {
        Some(token) if is_valid_session_token(&token) => token,
        _ => return Err(unauthenticated()),
    };
    let token_hash = sha256_hex(&token);

    let pool_client = checkout(&state.pool).await?;
    let rows = pool_client
        .query(
            "SELECT id::text AS id, username, role, refresh_token,
                    recheck_at <= now() AS due,
                    verified_at > now() - interval '1 hour' AS fresh
             FROM admin_sessions
             WHERE token_hash = $1 AND expires_at > now()",
            &[&token_hash],
        )
        .await
        .map_err(db_error)?;
    let row = match rows.first() {
        Some(row) => row,
        None => return Err(unauthenticated()),
    };
    let session = AdminSession {
        id: row.get("id"),
        username: row.get("username"),
        role: row.get("role"),
    };
    let due: bool = row.get("due");
    let fresh: bool = row.get("fresh");
    let refresh_token: Option<String> = row.get("refresh_token");
    // Release this checkout before the refresh below: refreshing checks
    // out a second connection (and the failure paths check out a third
    // inside `delete_session`), and holding this one across them would
    // hold two pooled connections at once.
    drop(pool_client);
    if !due {
        return if session.role == ADMIN_ROLE {
            Ok(session)
        } else {
            Err(unauthenticated())
        };
    }

    // The access token this session was issued with has expired: refresh it
    // over the back channel, which carries the role auth holds now.
    let refresh_token = match refresh_token {
        Some(token) => token,
        None => {
            delete_session(&state.pool, &token_hash).await?;
            return Err(unauthenticated());
        }
    };
    match client.refresh(&refresh_token).await {
        Ok(refreshed) => {
            if refreshed.claims.role != ADMIN_ROLE {
                delete_session(&state.pool, &token_hash).await?;
                return Err(unauthenticated());
            }
            let pool_client = checkout(&state.pool).await?;
            pool_client
                .execute(
                    "UPDATE admin_sessions
                     SET role = $1, username = $2, refresh_token = $3,
                         recheck_at = to_timestamp($4), verified_at = now()
                     WHERE token_hash = $5",
                    &[
                        &refreshed.claims.role,
                        &refreshed.claims.username,
                        &refreshed
                            .refresh_token
                            .clone()
                            .unwrap_or_else(|| refresh_token.clone()),
                        &refreshed.claims.exp,
                        &token_hash,
                    ],
                )
                .await
                .map_err(db_error)?;
            Ok(AdminSession {
                id: session.id,
                username: refreshed.claims.username,
                role: refreshed.claims.role,
            })
        }
        Err(AuthError::InvalidGrant(_) | AuthError::InvalidToken(_)) => {
            delete_session(&state.pool, &token_hash).await?;
            Err(unauthenticated())
        }
        Err(AuthError::Unavailable(_)) => {
            // auth's rule: let the request through while the last good check
            // is recent, and try again on the next one.
            if fresh && session.role == ADMIN_ROLE {
                Ok(session)
            } else {
                Err(ApiError::new(
                    ErrorCode::AuthUnavailable,
                    "The sign-in service is unreachable; retry later",
                ))
            }
        }
        Err(error) => Err(internal(error)),
    }
}

/// GET /auth/login — start a sign-in at auth, landing back on /admin.
pub async fn handle_admin_login(state: Arc<AppState>, _req: Request) -> Response<Body> {
    let client = match AuthClient::for_state(&state) {
        Some(client) => client,
        None => return not_found().into_response(),
    };
    let options = crate::auth::auth_client::StartLoginOptions {
        return_to: Some("/admin".to_string()),
        max_age: Some(ADMIN_MAX_AGE_S),
        prompt: None,
        login_hint: None,
    };
    match client.start_login(&options).await {
        Ok(started) => redirect_response(
            &started.redirect_url,
            &[started.login_cookie],
            StatusCode::FOUND,
        ),
        Err(AuthError::Unavailable(_)) => {
            redirect_response("/admin?signin=unavailable", &[], StatusCode::FOUND)
        }
        Err(error) => internal(error).into_response(),
    }
}

/// Revokes a refresh token, swallowing every failure: a refused sign-in
/// must not fail the request that reports it.
async fn revoke_refresh(client: &AuthClient, refresh_token: Option<&str>) {
    if let Some(token) = refresh_token {
        let _ = client.revoke(token).await;
    }
}

/// GET /auth/callback — finish the sign-in and open an admin session. Every
/// failure lands back on /admin with a fixed reason the page explains.
pub async fn handle_admin_callback(state: Arc<AppState>, req: Request) -> Response<Body> {
    let client = match AuthClient::for_state(&state) {
        Some(client) => client,
        None => return not_found().into_response(),
    };
    let fail = |reason: SignInFailure| {
        redirect_response(
            &format!("/admin?signin={}", reason.as_str()),
            &[],
            StatusCode::FOUND,
        )
    };
    let cookie_header = req
        .headers
        .get(http::header::COOKIE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let login = match client
        .finish_login(&req.query, cookie_header.as_deref())
        .await
    {
        Ok(login) => login,
        Err(
            AuthError::LoginError(_, _) | AuthError::InvalidToken(_) | AuthError::InvalidGrant(_),
        ) => return fail(SignInFailure::Failed),
        Err(AuthError::Unavailable(_)) => return fail(SignInFailure::Unavailable),
        Err(error) => return internal(error).into_response(),
    };
    // The login cookie expires by itself within minutes; a new sign-in replaces it.
    if login.claims.role != ADMIN_ROLE {
        revoke_refresh(&client, login.refresh_token.as_deref()).await;
        return fail(SignInFailure::Forbidden);
    }
    if !login
        .id_claims
        .amr
        .as_deref()
        .unwrap_or(&[])
        .contains(&"mfa".to_string())
    {
        revoke_refresh(&client, login.refresh_token.as_deref()).await;
        return fail(SignInFailure::MfaRequired);
    }

    let token = new_session_token();
    let pool_client = match checkout(&state.pool).await {
        Ok(client) => client,
        Err(error) => return error.into_response(),
    };
    let inserted = pool_client
        .execute(
            "INSERT INTO admin_sessions
               (token_hash, auth_sub, auth_sid, username, role, refresh_token, recheck_at, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6, to_timestamp($7),
                     now() + ($8::bigint * interval '1 second'))",
            &[
                &sha256_hex(&token),
                &login.claims.sub,
                &login.claims.sid,
                &login.claims.username,
                &login.claims.role,
                &login.refresh_token,
                &login.claims.exp,
                &ADMIN_SESSION_TTL_S,
            ],
        )
        .await;
    if let Err(error) = inserted {
        return db_error(error).into_response();
    }
    redirect_response(
        &login.return_to,
        &[
            login.clear_cookie,
            session_cookie(&token, ADMIN_SESSION_TTL_S),
        ],
        StatusCode::FOUND,
    )
}

/// POST /auth/logout — end this session, revoke its refresh token, and end
/// the sign-in at auth too, returning to /admin.
pub async fn handle_admin_logout(state: Arc<AppState>, req: Request) -> Response<Body> {
    let (client, origin) = match (AuthClient::for_state(&state), admin_origin(&state)) {
        (Some(client), Some(origin)) => (client, origin),
        _ => return not_found().into_response(),
    };
    if !is_same_origin(&req, &origin) {
        return ApiError::new(ErrorCode::Forbidden, "Sign out from the farm's own pages")
            .into_response();
    }
    let cookies = vec![session_cookie("", 0)];
    let token = match read_cookie(&req, ADMIN_COOKIE) {
        Some(token) => token,
        None => return redirect_response("/admin", &cookies, StatusCode::SEE_OTHER),
    };
    let refresh_token = match delete_session(&state.pool, &sha256_hex(&token)).await {
        Ok(refresh_token) => refresh_token,
        Err(error) => return error.into_response(),
    };
    if let Some(refresh_token) = refresh_token {
        let _ = client.revoke(&refresh_token).await;
    }
    match client.logout_url(Some(&format!("{origin}/admin"))).await {
        Ok(url) => redirect_response(&url, &cookies, StatusCode::SEE_OTHER),
        Err(_) => redirect_response("/admin", &cookies, StatusCode::SEE_OTHER),
    }
}

/// POST /auth/events — auth's push events. Each is verified by the client
/// library; the farm ends the sessions an event names, so a sign-out, a
/// disabled account or a lost role takes effect at once rather than at the
/// next re-check. Delivery is at least once, and every handler here is
/// idempotent.
pub async fn handle_auth_events(state: Arc<AppState>, mut req: Request) -> Response<Body> {
    let client = match AuthClient::for_state(&state) {
        Some(client) => client,
        None => return not_found().into_response(),
    };
    // The body carries the signed event: there is no earlier auth to run,
    // so this is the first step, capped at the event cap.
    let bytes = match req.read_body(MAX_EVENT_BYTES).await {
        Ok(bytes) => bytes,
        Err(BodyReadError::OverCap) | Err(BodyReadError::TooLarge) => {
            return ApiError::new(ErrorCode::ValidationError, "Event too large").into_response();
        }
        Err(BodyReadError::Timeout) => return BodyError::Timeout.into_response(),
        Err(BodyReadError::Failed) => {
            return internal("auth event body stream failed").into_response();
        }
    };
    let body = match std::str::from_utf8(&bytes) {
        Ok(body) => body,
        Err(_) => {
            return ApiError::new(ErrorCode::ValidationError, "Invalid event").into_response();
        }
    };
    let event = match client.read_event(body).await {
        Ok(event) => event,
        Err(AuthError::InvalidToken(_)) => {
            return ApiError::new(ErrorCode::ValidationError, "Invalid event").into_response();
        }
        Err(AuthError::Unavailable(_)) => {
            return ApiError::new(ErrorCode::AuthUnavailable, "Can't verify the event yet")
                .into_response();
        }
        Err(error) => return internal(error).into_response(),
    };
    let pool_client = match checkout(&state.pool).await {
        Ok(client) => client,
        Err(error) => return error.into_response(),
    };
    let result = match event.event_type.as_str() {
        "session.ended" => {
            let sid = event.sid.clone().unwrap_or_default();
            pool_client
                .execute("DELETE FROM admin_sessions WHERE auth_sid = $1", &[&sid])
                .await
        }
        "user.disabled" | "user.deleted" => {
            let sub = event.sub.clone().unwrap_or_default();
            pool_client
                .execute("DELETE FROM admin_sessions WHERE auth_sub = $1", &[&sub])
                .await
        }
        "access.changed" => {
            let sub = event.sub.clone().unwrap_or_default();
            if event.role.as_deref() == Some(ADMIN_ROLE) {
                pool_client
                    .execute(
                        "UPDATE admin_sessions SET role = $1 WHERE auth_sub = $2",
                        &[&ADMIN_ROLE, &sub],
                    )
                    .await
            } else {
                pool_client
                    .execute("DELETE FROM admin_sessions WHERE auth_sub = $1", &[&sub])
                    .await
            }
        }
        // Not about sessions (invite.accepted, credential.revoked) or not
        // known: acknowledge.
        _ => Ok(0),
    };
    if let Err(error) = result {
        return db_error(error).into_response();
    }
    let mut response = Response::new(empty());
    *response.status_mut() = StatusCode::NO_CONTENT;
    response
}

/// GET /api/admin/session — who is signed in, for the page.
pub async fn handle_admin_session(state: Arc<AppState>, req: Request) -> Response<Body> {
    let session = match require_admin_session(&state, &req).await {
        Ok(session) => session,
        Err(error) => return admin_auth_error_response(error),
    };
    let mut response = json_response(
        StatusCode::OK,
        json!({ "username": session.username, "role": session.role }),
    );
    response.headers_mut().insert(
        CACHE_CONTROL,
        http::header::HeaderValue::from_static(NO_STORE),
    );
    response
}

/// Deletes expired admin sessions; run with the retention jobs.
pub async fn purge_expired_admin_sessions(pool: &DbPool) -> Result<u64, ApiError> {
    let client = checkout(pool).await?;
    client
        .execute("DELETE FROM admin_sessions WHERE expires_at <= now()", &[])
        .await
        .map_err(db_error)
}

/// The refresh-capable `AdminAuthenticator` for the pipeline builder's
/// `/api/admin/*` routes: it delegates to `require_admin_session` (the
/// same DB lookup + refresh + re-check this file's own
/// `GET /api/admin/session` uses) and converts the session into the
/// pipeline's `AdminSession` shape, or the refusal response (401 with
/// `Cache-Control: no-store`, via `admin_auth_error_response`).
pub struct AuthAdminAuthenticator;

impl crate::pipeline::AdminAuthenticator for AuthAdminAuthenticator {
    fn authenticate_admin<'a>(
        &'a self,
        state: &'a AppState,
        request: &'a Request,
    ) -> Pin<
        Box<dyn Future<Output = Result<crate::pipeline::AdminSession, Response<Body>>> + Send + 'a>,
    > {
        Box::pin(async move {
            match require_admin_session(state, request).await {
                Ok(session) => Ok(crate::pipeline::AdminSession {
                    id: session.id,
                    username: session.username,
                    role: session.role,
                }),
                Err(error) => Err(admin_auth_error_response(error)),
            }
        })
    }
}
