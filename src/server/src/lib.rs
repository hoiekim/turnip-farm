//! The turnip farm's backend: the HTTP API (BACKEND_DESIGN.md §7) over the
//! `hoie-database` schema in `schema`. The modules:
//!
//! - `config`: env-based configuration (plus the two background-job
//!   intervals)
//! - `errors`: the API error shape
//! - `db`: the database pool
//! - `schema`: declarative tables, constraints, indexes, and migration runner
//! - `auth`: Apple sign-in, sessions, account, notifications, admin OIDC
//! - `contrib`: sources, clips, labels, consent, region, reports, and the
//!   training export (the bounded blob-verification concurrency lives here
//!   as a semaphore)
//! - `pipeline`: pipeline-key auth, models, quarantine, taxonomy, stats,
//!   admin, retention
//! - `ratelimit`: the per-user and per-IP token buckets
//! - `r2`: presigned URLs, SigV4, blob fetch/delete
//! - `ingest`: R2 blob store, TKP1 codec, canonical gzip, ingest worker
//! - `server`: routing, startup and shutdown
//! - `static_files`: the built client at `/`
//!
//! See `src/server/README.md` for the `AppState` / `Handler` interface
//! the routes use.

pub mod auth;
pub mod config;
pub mod contrib;
pub mod db;
pub mod errors;
pub mod ingest;
pub mod pipeline;
pub mod r2;
pub mod ratelimit;
pub mod schema;
pub mod server;
pub mod static_files;
