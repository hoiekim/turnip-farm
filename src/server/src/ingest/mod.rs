//! Ingest worker support: the R2 blob store, the TKP1 codec, and the
//! canonical 10 Hz resampling + blocked-gzip transform.
//!
//! Ported from `src/ingest/store.ts`, `src/ingest/tkp1-codec.ts`, and
//! `src/ingest/tkp1.ts`. Self-contained: no server config, DB, or HTTP
//! types — the worker wires these to R2 and Postgres.

pub mod store;
pub mod tkp1;
pub mod tkp1_codec;
pub mod worker;

pub use store::{BlobStore, BlobUpload, ListPage, R2BlobStore, StoredObject};
pub use tkp1::{
    canonical_gzip, canonicalize_decoded, canonicalize_staged, gunzip_capped,
    resample_to_canonical_10hz, CanonicalResampler, GZIP_BLOCK_BYTES,
};
pub use tkp1_codec::{
    decode_tkp1, decode_tkp1_header, encode_tkp1, encode_tkp1_header, is_gap_frame, DecodedTkp1,
    Tkp1Error, CANONICAL_HZ, MAX_SOURCE_HZ, MIN_SOURCE_HZ, TKP1_FRAME_BYTES, TKP1_HEADER_BYTES,
    TKP1_KEYPOINT_COUNT, TKP1_MAGIC, TKP1_VERSION,
};
