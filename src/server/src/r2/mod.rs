//! R2 (S3-compatible) access: SigV4 signing, presigned URLs, the
//! contribution-endpoint client, and the HTTP transport behind both.
//!
//! Ported from `src/r2/client.ts`, `src/r2/presign.ts`, `src/r2/keys.ts`
//! and the signing half of `src/ingest/store.ts`. The modules take plain
//! constructor params (`R2Config` strings plus a transport) and never
//! import a server config, DB, or HTTP type.

pub mod client;
pub mod error;
pub mod keys;
pub mod presign;
pub mod sigv4;
pub mod transport;

pub use client::{R2Client, MAX_CANONICAL_BLOB_BYTES};
pub use error::R2Error;
pub use keys::{canonical_key_for, staging_key_for, STAGING_PREFIX};
pub use presign::{presign_get, presign_put, presign_url, r2_host, PresignedUrl, PRESIGN_TTL_SEC};
pub use transport::{HttpRequest, HttpResponse, HttpTransport, ReqwestTransport};

/// R2 credentials and bucket. Plain strings only — no server config type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct R2Config {
    pub account_id: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub bucket: String,
}

impl R2Config {
    pub fn new(
        account_id: impl Into<String>,
        access_key_id: impl Into<String>,
        secret_access_key: impl Into<String>,
        bucket: impl Into<String>,
    ) -> Self {
        Self {
            account_id: account_id.into(),
            access_key_id: access_key_id.into(),
            secret_access_key: secret_access_key.into(),
            bucket: bucket.into(),
        }
    }
}
