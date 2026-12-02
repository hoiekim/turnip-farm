//! The turnip farm's backend, in Rust. Serves the same HTTP API, against the
//! same PostgreSQL schema, as the Bun backend in `src/`; the layout mirrors
//! it module for module:
//!
//! - `config` is `src/config.ts` (plus the two interval parsers from
//!   `src/index.ts`)
//! - `errors` is `src/errors.ts`
//! - `db` is the database pool (`src/db.ts` is only the transaction helper;
//!   the pool itself lives in `src/index.ts`)
//! - `auth` is `src/auth/` (Apple sign-in, sessions, account, notifications,
//!   admin OIDC)
//! - `contrib` is `src/contrib/` + `src/consent.ts` + `src/labels.ts` +
//!   `src/reports.ts` (sources, clips, labels, consent, region, reports)
//! - `pipeline` is `src/pipeline.ts` + `src/models.ts` + `src/quarantine.ts` +
//!   `src/taxonomy.ts` + `src/stats.ts` + `src/admin.ts` + `src/holdout.ts` +
//!   `src/moderation.ts` + `src/pack.ts` (pipeline-key auth,
//!   models, quarantine, taxonomy, stats, admin, retention).
//!   (`src/slots.ts`'s bounded concurrency lives in `contrib` as a
//!   semaphore, not here.)
//! - `ratelimit` is `src/ratelimit.ts`
//! - `r2` is `src/r2/` (presigned URLs, SigV4, blob fetch/delete)
//! - `ingest` is `src/ingest/` (R2 blob store, TKP1 codec, canonical gzip,
//!   ingest worker)
//! - `server` is `src/app.ts` plus `src/index.ts` (startup and shutdown)
//! - `static_files` is the client serving in `src/app.ts`
//!
//! See `src/server-rust/README.md` for the `AppState` / `Handler` interface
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
pub mod server;
pub mod static_files;
