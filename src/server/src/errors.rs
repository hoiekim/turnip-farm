//! The API error shape (BACKEND_DESIGN.md §7.2):
//! `{"error": {"code", "message", "details"}}`.

use bytes::Bytes;
use http::StatusCode;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Empty, Full};
use hyper::{Response};
use serde_json::{Value, json};
use std::convert::Infallible;

/// The body type of every response this server sends.
pub type Body = UnsyncBoxBody<Bytes, Infallible>;

/// A body holding `bytes` whole.
pub fn full(bytes: Bytes) -> Body {
    Full::new(bytes).map_err(|never: Infallible| match never {}).boxed_unsync()
}

/// An empty body.
pub fn empty() -> Body {
    Empty::new().map_err(|never: Infallible| match never {}).boxed_unsync()
}

/// A JSON response with `Content-Type: application/json;charset=utf-8`.
pub fn json_response(status: StatusCode, value: Value) -> Response<Body> {
    let mut response = Response::new(full(Bytes::from(
        serde_json::to_vec(&value).expect("the error body serializes"),
    )));
    *response.status_mut() = status;
    response.headers_mut().insert(
        http::header::CONTENT_TYPE,
        http::header::HeaderValue::from_static("application/json;charset=utf-8"),
    );
    response
}

/// The error codes from BACKEND_DESIGN.md §7.2, each with its HTTP status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    Unauthenticated,
    AccountBlocked,
    Forbidden,
    RegionUnavailable,
    ConsentRequired,
    NotFound,
    ValidationError,
    UnknownLabel,
    UnsupportedFormat,
    BlobMissing,
    BlobDigestMismatch,
    BlobTooLarge,
    SourceAlreadyClaimed,
    VersionExists,
    NoModel,
    RateLimited,
    Internal,
    AppleUnavailable,
    GoogleUnavailable,
    AuthUnavailable,
}

impl ErrorCode {
    pub fn name(self) -> &'static str {
        match self {
            ErrorCode::Unauthenticated => "UNAUTHENTICATED",
            ErrorCode::AccountBlocked => "ACCOUNT_BLOCKED",
            ErrorCode::Forbidden => "FORBIDDEN",
            ErrorCode::RegionUnavailable => "REGION_UNAVAILABLE",
            ErrorCode::ConsentRequired => "CONSENT_REQUIRED",
            ErrorCode::NotFound => "NOT_FOUND",
            ErrorCode::ValidationError => "VALIDATION_ERROR",
            ErrorCode::UnknownLabel => "UNKNOWN_LABEL",
            ErrorCode::UnsupportedFormat => "UNSUPPORTED_FORMAT",
            ErrorCode::BlobMissing => "BLOB_MISSING",
            ErrorCode::BlobDigestMismatch => "BLOB_DIGEST_MISMATCH",
            ErrorCode::BlobTooLarge => "BLOB_TOO_LARGE",
            ErrorCode::SourceAlreadyClaimed => "SOURCE_ALREADY_CLAIMED",
            ErrorCode::VersionExists => "VERSION_EXISTS",
            ErrorCode::NoModel => "NO_MODEL",
            ErrorCode::RateLimited => "RATE_LIMITED",
            ErrorCode::Internal => "INTERNAL",
            ErrorCode::AppleUnavailable => "APPLE_UNAVAILABLE",
            ErrorCode::GoogleUnavailable => "GOOGLE_UNAVAILABLE",
            ErrorCode::AuthUnavailable => "AUTH_UNAVAILABLE",
        }
    }

    pub fn status(self) -> StatusCode {
        match self {
            ErrorCode::Unauthenticated => StatusCode::UNAUTHORIZED,
            ErrorCode::AccountBlocked
            | ErrorCode::Forbidden
            | ErrorCode::RegionUnavailable
            | ErrorCode::ConsentRequired => StatusCode::FORBIDDEN,
            ErrorCode::NotFound | ErrorCode::NoModel => StatusCode::NOT_FOUND,
            ErrorCode::ValidationError
            | ErrorCode::UnknownLabel
            | ErrorCode::UnsupportedFormat
            | ErrorCode::BlobMissing
            | ErrorCode::BlobDigestMismatch
            | ErrorCode::BlobTooLarge => StatusCode::UNPROCESSABLE_ENTITY,
            ErrorCode::SourceAlreadyClaimed | ErrorCode::VersionExists => StatusCode::CONFLICT,
            ErrorCode::RateLimited => StatusCode::TOO_MANY_REQUESTS,
            ErrorCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
            ErrorCode::AppleUnavailable
            | ErrorCode::GoogleUnavailable
            | ErrorCode::AuthUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        }
    }
}

/// The error body: `{"error": {"code", "message", "details"}}`, keys in that
/// order (the conformance suite asserts the key set).
pub fn error_body(code: ErrorCode, message: &str, details: Value) -> Value {
    json!({ "error": { "code": code.name(), "message": message, "details": details } })
}

/// An error response in the API shape, with empty `details`.
pub fn error_response(code: ErrorCode, message: &str) -> Response<Body> {
    error_response_details(code, message, json!({}))
}

/// An error response in the API shape, with `details` and extra headers.
pub fn error_response_details(
    code: ErrorCode,
    message: &str,
    details: Value,
) -> Response<Body> {
    json_response(code.status(), error_body(code, message, details))
}

/// An error a handler returns instead of a success response.
#[derive(Debug, Clone)]
pub struct ApiError {
    pub code: ErrorCode,
    pub message: String,
    pub details: Value,
    /// Seconds for the `Retry-After` header; only `RATE_LIMITED` sets it.
    pub retry_after_secs: Option<u64>,
}

impl ApiError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        ApiError {
            code,
            message: message.into(),
            details: json!({}),
            retry_after_secs: None,
        }
    }

    pub fn with_details(code: ErrorCode, message: impl Into<String>, details: Value) -> Self {
        ApiError {
            code,
            message: message.into(),
            details,
            retry_after_secs: None,
        }
    }

    /// The 422 for a body past the route's cap.
    pub fn body_too_large(max_bytes: usize) -> Self {
        ApiError::with_details(
            ErrorCode::ValidationError,
            format!("The request body exceeds {max_bytes} bytes"),
            json!({ "maxBytes": max_bytes }),
        )
    }

    pub fn rate_limited(retry_after_secs: u64) -> Self {
        ApiError {
            code: ErrorCode::RateLimited,
            message: "Too many requests".to_string(),
            details: json!({}),
            retry_after_secs: Some(retry_after_secs),
        }
    }

    pub fn internal() -> Self {
        ApiError::new(ErrorCode::Internal, "Internal server error")
    }

    pub fn into_response(self) -> Response<Body> {
        let mut response = error_response_details(self.code, &self.message, self.details);
        if let Some(secs) = self.retry_after_secs {
            response.headers_mut().insert(
                http::header::RETRY_AFTER,
                http::header::HeaderValue::from_str(&secs.to_string())
                    .expect("a retry-after second count is a valid header value"),
            );
        }
        response
    }
}

impl From<ApiError> for Response<Body> {
    fn from(error: ApiError) -> Self {
        error.into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    async fn body_text(response: Response<Body>) -> String {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[test]
    fn every_code_maps_to_its_status() {
        assert_eq!(ErrorCode::Unauthenticated.status().as_u16(), 401);
        for code in [
            ErrorCode::AccountBlocked,
            ErrorCode::RegionUnavailable,
            ErrorCode::Forbidden,
            ErrorCode::ConsentRequired,
        ] {
            assert_eq!(code.status().as_u16(), 403, "{}", code.name());
        }
        for code in [ErrorCode::NotFound, ErrorCode::NoModel] {
            assert_eq!(code.status().as_u16(), 404, "{}", code.name());
        }
        for code in [
            ErrorCode::ValidationError,
            ErrorCode::UnknownLabel,
            ErrorCode::UnsupportedFormat,
            ErrorCode::BlobMissing,
            ErrorCode::BlobDigestMismatch,
            ErrorCode::BlobTooLarge,
        ] {
            assert_eq!(code.status().as_u16(), 422, "{}", code.name());
        }
        for code in [ErrorCode::SourceAlreadyClaimed, ErrorCode::VersionExists] {
            assert_eq!(code.status().as_u16(), 409, "{}", code.name());
        }
        assert_eq!(ErrorCode::RateLimited.status().as_u16(), 429);
        assert_eq!(ErrorCode::Internal.status().as_u16(), 500);
        for code in [
            ErrorCode::AppleUnavailable,
            ErrorCode::GoogleUnavailable,
            ErrorCode::AuthUnavailable,
        ] {
            assert_eq!(code.status().as_u16(), 503, "{}", code.name());
        }
    }

    #[test]
    fn the_body_has_exactly_error_with_code_message_details() {
        let body = error_body(ErrorCode::NotFound, "Not found", json!({}));
        assert_eq!(body, json!({ "error": { "code": "NOT_FOUND", "message": "Not found", "details": {} } }));
        // Key order, as the conformance suite asserts it.
        let text = serde_json::to_string(&body).unwrap();
        assert_eq!(
            text,
            r#"{"error":{"code":"NOT_FOUND","message":"Not found","details":{}}}"#
        );
    }

    #[tokio::test]
    async fn rate_limited_carries_retry_after() {
        let response = ApiError::rate_limited(7).into_response();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers().get(http::header::RETRY_AFTER).unwrap(), "7");
        assert_eq!(
            body_text(response).await,
            r#"{"error":{"code":"RATE_LIMITED","message":"Too many requests","details":{}}}"#
        );
    }

    #[tokio::test]
    async fn body_too_large_is_a_422_with_max_bytes() {
        let response = ApiError::body_too_large(65_536).into_response();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            body_text(response).await,
            r#"{"error":{"code":"VALIDATION_ERROR","message":"The request body exceeds 65536 bytes","details":{"maxBytes":65536}}}"#
        );
    }
}
