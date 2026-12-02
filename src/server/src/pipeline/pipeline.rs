//! Pipeline service-key auth (`src/pipeline.ts`, BACKEND_DESIGN.md §7.1):
//! the training pipeline's endpoints (`GET /api/labels/export`,
//! `POST /api/models*`, `POST /api/quarantine*`) authenticate with the
//! pre-shared `TURNIP_PIPELINE_KEY` as `Authorization: Bearer <key>` —
//! never a Sign in with Apple session (§1.2.7).
//!
//! The contrib builder needs this too, for `GET /api/labels/export`: the
//! helper lives here so both slices share the one implementation.

use subtle::ConstantTimeEq;

use crate::errors::{ApiError, Body, ErrorCode};
use crate::server::{AppState, Request};
use hyper::Response;

/// `None` when the request may proceed. A 401 here means "fix the
/// pipeline key", never "sign in again" — this surface has no users.
/// The comparison is constant-time (`timingSafeEqual` in the Bun code),
/// after the length check.
pub fn authenticate_pipeline(state: &AppState, request: &Request) -> Option<Response<Body>> {
    let header = request
        .headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .trim();
    let token = bearer_token(header);
    let a = token.as_bytes();
    let b = state.config.pipeline_key.as_bytes();
    if a.len() != b.len() || !bool::from(a.ct_eq(b)) {
        let mut response = ApiError::new(ErrorCode::Unauthenticated, "Invalid pipeline key")
            .into_response();
        response.headers_mut().insert(
            http::header::WWW_AUTHENTICATE,
            http::header::HeaderValue::from_static("Bearer"),
        );
        return Some(response);
    }
    None
}

/// The token in a `Bearer <token>` header: `/^Bearer (\S+)$/i` on the
/// trimmed header, so anything else — a missing header, a wrong scheme,
/// a token with whitespace in it — is no token at all.
fn bearer_token(header: &str) -> &str {
    let header = header.trim();
    if header.len() > 7 && header[..7].eq_ignore_ascii_case("bearer ") {
        let rest = &header[7..];
        if !rest.is_empty() && rest.bytes().all(|b| !b.is_ascii_whitespace()) {
            return rest;
        }
    }
    ""
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::test_state;
    use http::HeaderMap;
    use std::collections::HashMap;

    fn request_with(auth: Option<&str>) -> Request {
        let mut headers = HeaderMap::new();
        if let Some(value) = auth {
            headers.insert(
                http::header::AUTHORIZATION,
                http::header::HeaderValue::from_str(value).unwrap(),
            );
        }
        Request {
            method: http::Method::POST,
            path: "/api/models".to_string(),
            query: String::new(),
            headers,
            peer: None,
            body: None,
            params: HashMap::new(),
        }
    }

    #[test]
    fn bearer_token_parsing_matches_the_bun_regex() {
        assert_eq!(bearer_token("Bearer abc"), "abc");
        assert_eq!(bearer_token("bearer abc"), "abc");
        assert_eq!(bearer_token("BEARER abc"), "abc");
        assert_eq!(bearer_token("  Bearer abc  "), "abc");
        assert_eq!(bearer_token("Bearer"), "");
        assert_eq!(bearer_token("Bearer "), "");
        assert_eq!(bearer_token("Bearer  abc"), "");
        assert_eq!(bearer_token("Bearer a b"), "");
        assert_eq!(bearer_token("Basic abc"), "");
        assert_eq!(bearer_token(""), "");
    }

    #[test]
    fn the_right_key_passes_and_everything_else_is_401() {
        let state = test_state("pipeline-key");
        assert!(authenticate_pipeline(&state, &request_with(Some("Bearer pipeline-key"))).is_none());
        // Bun trims the header before the regex, so surrounding
        // whitespace around a right key still passes.
        assert!(authenticate_pipeline(&state, &request_with(Some("Bearer pipeline-key "))).is_none());
        assert!(authenticate_pipeline(&state, &request_with(Some("  Bearer pipeline-key  "))).is_none());
        for auth in [None, Some("Bearer wrong"), Some("Basic pipeline-key")] {
            let response = authenticate_pipeline(&state, &request_with(auth)).unwrap();
            assert_eq!(response.status(), http::StatusCode::UNAUTHORIZED);
            assert_eq!(
                response.headers().get(http::header::WWW_AUTHENTICATE).unwrap(),
                "Bearer"
            );
        }
    }
}
