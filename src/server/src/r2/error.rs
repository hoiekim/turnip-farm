//! Errors for the R2 modules, mirroring the Bun error shapes:
//! - `BlobTooLargeError` (`src/r2/client.ts`): `R2 GET <key>: blob exceeds
//!   <max> bytes`, raised by the capped stream or by `get_stream` when the
//!   declared length is already over the cap.
//! - `Error("R2 GET/DELETE <key> failed: <status>")` (`src/r2/client.ts`):
//!   the contribution-endpoint client.
//! - `R2Error` (`src/ingest/store.ts`): `R2 <op> failed: HTTP <status>:
//!   <message>`, the ingest store.

use std::fmt;

/// Thrown, or raised by the stream, when a blob exceeds the reader's cap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobTooLargeError {
    pub key: String,
    pub max_bytes: u64,
}

impl BlobTooLargeError {
    pub fn new(key: impl Into<String>, max_bytes: u64) -> Self {
        Self {
            key: key.into(),
            max_bytes,
        }
    }
}

impl fmt::Display for BlobTooLargeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "R2 GET {}: blob exceeds {} bytes",
            self.key, self.max_bytes
        )
    }
}

impl std::error::Error for BlobTooLargeError {}

#[derive(Debug)]
pub enum R2Error {
    /// A blob exceeded the reader's `max_bytes` cap.
    BlobTooLarge(BlobTooLargeError),
    /// `R2Client::get_stream` on a non-404 error status.
    GetFailed { key: String, status: u16 },
    /// `R2Client::delete_object` on a non-404 error status.
    DeleteFailed { key: String, status: u16 },
    /// `R2BlobStore` operation on an error status, with the response body.
    StoreFailed {
        status: u16,
        operation: &'static str,
        message: String,
    },
    /// The HTTP transport itself failed (connection, TLS, invalid URL…).
    Transport(String),
}

impl R2Error {
    pub fn blob_too_large(key: impl Into<String>, max_bytes: u64) -> Self {
        Self::BlobTooLarge(BlobTooLargeError::new(key, max_bytes))
    }

    pub fn store_failed(status: u16, operation: &'static str, message: impl Into<String>) -> Self {
        Self::StoreFailed {
            status,
            operation,
            message: message.into(),
        }
    }
}

impl fmt::Display for R2Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BlobTooLarge(e) => write!(f, "{e}"),
            Self::GetFailed { key, status } => write!(f, "R2 GET {key} failed: {status}"),
            Self::DeleteFailed { key, status } => write!(f, "R2 DELETE {key} failed: {status}"),
            Self::StoreFailed {
                status,
                operation,
                message,
            } => {
                write!(f, "R2 {operation} failed: HTTP {status}: {message}")
            }
            Self::Transport(e) => write!(f, "R2 transport failed: {e}"),
        }
    }
}

impl std::error::Error for R2Error {}

impl From<BlobTooLargeError> for R2Error {
    fn from(e: BlobTooLargeError) -> Self {
        Self::BlobTooLarge(e)
    }
}
