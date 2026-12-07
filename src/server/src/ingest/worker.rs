//! The ingest worker (BACKEND_DESIGN.md §1.2.10): turns a staged upload
//! into the canonical stored blob.
//!
//! Pipeline per staged source:
//!   1. Read the staged `.tkp1.gz` (capped at 64 MiB), verify the staged
//!      transport checksum when the object carries one (R2 enforced a
//!      checksum at PUT time), canonicalize to 10 Hz
//!      (`canonicalize_staged`, gunzip cap 64 MiB; canonical size checked
//!      against the same cap) and hash the canonical bytes.
//!   2. PUT the canonical bytes to `r2_key`, declaring that size and
//!      digest, so R2 refuses any byte that differs. The S3 PUT is
//!      atomic, so a failed PUT leaves no partial blob. Then set
//!      `sources.sha256` to the digest. The canonical bytes are produced
//!      once (step 1) and reused as the PUT body — the staged object is
//!      never read or canonicalized a second time.
//!   3. Delete the staged object (best-effort; a failed delete is retried
//!      by the next poll — re-ingest is byte-identical, hence idempotent).
//!
//! Failure promise: a failed ingest leaves `sources.sha256` NULL
//! (untouched on re-ingest) and stores no partial blob at `r2_key`. The
//! client keeps polling `blob_present`; clip submission answers 422
//! BLOB_MISSING until ingest completes. A digest of the as-sent bytes is
//! never stored.
//!
//! The whole ingest runs under the heavy-jobs permit (`heavy_jobs` in
//! `crate::contrib`), serialized with the training export's peaks.

use std::fmt;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use futures::FutureExt;
use hoie_database_client::{Db, DbError, Query, Update, now};
use regex::Regex;
use sha2::{Digest, Sha256};
use tokio::task::JoinHandle;

use crate::contrib::{heavy_jobs, r2_config};
use crate::db::DbPool;
use crate::ingest::store::{BlobStore, BlobUpload, R2BlobStore};
use crate::ingest::tkp1::canonicalize_staged;
use crate::ingest::tkp1_codec::Tkp1Error;
use crate::r2::{staging_key_for, R2Error, MAX_CANONICAL_BLOB_BYTES, STAGING_PREFIX};
use crate::server::AppState;

/// From this many R2 5xx answers in a row on, the poll failure is logged
/// as an error with R2's whole answer; fewer are one warning each.
pub const R2_5XX_IN_A_ROW_FOR_ERROR: u32 = 3;

/// A failed ingest, in the worker's failure contract: `ingest failed
/// [<reason>]` with an optional detail.
#[derive(Debug)]
pub struct IngestError {
    pub reason: String,
    pub detail: Option<String>,
}

impl IngestError {
    pub fn new(reason: impl Into<String>, detail: Option<String>) -> Self {
        IngestError {
            reason: reason.into(),
            detail,
        }
    }
}

impl fmt::Display for IngestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.detail {
            Some(detail) => write!(f, "ingest failed [{}]: {detail}", self.reason),
            None => write!(f, "ingest failed [{}]", self.reason),
        }
    }
}

impl std::error::Error for IngestError {}

/// What a single staged-source ingest can fail with: an `IngestError` for
/// worker-contract failures, or an R2/DB error passed through raw; the
/// poller logs either one's message verbatim.
#[derive(Debug)]
pub enum IngestFailure {
    Ingest(IngestError),
    R2(R2Error),
    Db(String),
}

impl fmt::Display for IngestFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IngestFailure::Ingest(error) => write!(f, "{error}"),
            IngestFailure::R2(error) => write!(f, "{error}"),
            IngestFailure::Db(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for IngestFailure {}

impl From<IngestError> for IngestFailure {
    fn from(error: IngestError) -> Self {
        IngestFailure::Ingest(error)
    }
}

impl From<R2Error> for IngestFailure {
    fn from(error: R2Error) -> Self {
        IngestFailure::R2(error)
    }
}

impl From<DbError> for IngestFailure {
    fn from(error: DbError) -> Self {
        IngestFailure::Db(error.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngestResult {
    Ingested { sha256: String },
    NothingStaged,
}

fn staged_key(source_id: &str) -> String {
    staging_key_for(source_id)
}

async fn read_staged(
    store: &dyn BlobStore,
    source_id: &str,
) -> Result<Option<(Vec<u8>, Option<String>)>, IngestFailure> {
    // A declared-length over-cap on the staged GET is an ingest failure,
    // not a raw R2 error: route it through `ingest_failure` so the poll
    // logs `ingest failed [staged-too-large]`, the same as a staged blob
    // that expands past the cap while being collected below.
    let staged = store
        .get(&staged_key(source_id))
        .await
        .map_err(|error| ingest_failure(error, source_id))?;
    let Some(staged) = staged else {
        return Ok(None);
    };
    let checksum = staged.checksum_sha256.clone();
    let bytes = match staged.body.collect_bytes().await {
        Ok(bytes) => bytes,
        Err(error) => return Err(ingest_failure(error, source_id)),
    };
    Ok(Some((bytes, checksum)))
}

// An oversized or invalid staged upload is a failed ingest, not a crash:
// keep it in the worker's failure contract so poll_staging_once records it
// and moves on to the next source instead of stalling the poll.
fn ingest_failure(error: R2Error, source_id: &str) -> IngestFailure {
    match &error {
        R2Error::BlobTooLarge(blob) => IngestFailure::Ingest(IngestError::new(
            "staged-too-large",
            Some(format!(
                "{} exceeds {} bytes",
                staged_key(source_id),
                blob.max_bytes
            )),
        )),
        _ => IngestFailure::R2(error),
    }
}

fn tkp1_failure(error: Tkp1Error) -> IngestFailure {
    IngestFailure::Ingest(IngestError::new("invalid-staged-blob", Some(error.0)))
}

/// Ingest one staged source: read, verify, canonicalize, PUT, record the
/// digest, delete the staged object. Runs under the heavy-jobs permit.
pub async fn ingest_staged_source(
    store: &dyn BlobStore,
    pool: &DbPool,
    source_id: &str,
) -> Result<IngestResult, IngestFailure> {
    let _heavy = heavy_jobs().clone().acquire_owned().await.ok();
    ingest(store, pool, source_id).await
}

async fn ingest(
    store: &dyn BlobStore,
    pool: &DbPool,
    source_id: &str,
) -> Result<IngestResult, IngestFailure> {
    if !is_source_id(source_id) {
        return Err(IngestError::new("bad-source-id", Some(source_id.to_string())).into());
    }
    let row = pool
        .query_opt(Query::table("sources").key([source_id]).columns(["r2_key"]))
        .await?;
    let Some(mut row) = row else {
        return Err(IngestError::new("unknown-source", Some(source_id.to_string())).into());
    };
    let r2_key: String = row.take("r2_key")?;

    let staged = read_staged(store, source_id).await?;
    let Some((staged_bytes, staged_checksum)) = staged else {
        return Ok(IngestResult::NothingStaged);
    };
    // Both digests are computed inside the blocking closure below,
    // alongside canonicalization: hashing up to 64 MiB on the async
    // runtime would block every request. The staged object is never
    // held twice — the canonical bytes are the PUT body, bounded by
    // the canonical cap below.
    // `canonicalize_staged` is pure CPU work (gunzip + resample + deflate
    // over up to 64 MiB): run it on the blocking pool, not the async
    // runtime. The production container has half a CPU, so the runtime
    // has a single worker — a synchronous canonicalize would block every
    // request for the whole ingest. A panic in the blocking task is a
    // per-source ingest failure, not a dead poller (see `poll_tick`).
    let (canonical, staged_digest_b64, sha256_bytes) = tokio::task::spawn_blocking(move || {
        let staged_digest_b64 = BASE64_STANDARD.encode(Sha256::digest(&staged_bytes));
        let canonical = canonicalize_staged(&staged_bytes, MAX_CANONICAL_BLOB_BYTES)?;
        let sha256_bytes: [u8; 32] = Sha256::digest(&canonical).into();
        Ok::<_, Tkp1Error>((canonical, staged_digest_b64, sha256_bytes))
    })
    .await
    .map_err(|error| {
        IngestFailure::Ingest(IngestError::new(
            "canonicalize-panicked",
            Some(error.to_string()),
        ))
    })?
    .map_err(tkp1_failure)?;
    if canonical.len() as u64 > MAX_CANONICAL_BLOB_BYTES {
        return Err(IngestError::new(
            "canonical-too-large",
            Some(format!("exceeds {MAX_CANONICAL_BLOB_BYTES} bytes")),
        )
        .into());
    }
    if let Some(checksum) = &staged_checksum {
        if staged_digest_b64 != *checksum {
            return Err(IngestError::new(
                "staged-checksum-mismatch",
                Some(format!("object carries {checksum}")),
            )
            .into());
        }
    }
    let sha256_hex = hex::encode(sha256_bytes);

    // PUT the canonical bytes produced above, declaring that size and
    // digest: the digest is computed from this same `canonical`, so the
    // PUT body and the stored digest stay consistent.
    store
        .put(
            &r2_key,
            BlobUpload::with_sha256(canonical, sha256_bytes),
            "application/gzip",
        )
        .await?;
    // Set ONLY on successful ingest, and only here: the registration
    // upsert deliberately never overwrites sha256 (§1.2.10), and
    // updated_at is set explicitly — no triggers (§1.2.11). ingested_at
    // records this ingest, so a re-contribution moves it.
    let updated = pool
        .update(
            Update::table("sources")
                .key([source_id])
                .set("sha256", sha256_hex.as_str())
                .set("ingested_at", now())
                .set("updated_at", now()),
        )
        .await?
        .affected();
    if updated != 1 {
        return Err(IngestError::new("source-vanished", Some(source_id.to_string())).into());
    }

    if let Err(error) = store.delete(&staged_key(source_id)).await {
        // The blob is stored and sha256 committed; the staged object will
        // be picked up and deleted by the next poll.
        eprintln!("ingest: staged delete failed for {source_id}, retrying next poll: {error}");
    }
    Ok(IngestResult::Ingested { sha256: sha256_hex })
}

fn is_source_id(source_id: &str) -> bool {
    source_id.len() == 64
        && source_id
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn staged_key_re() -> &'static Regex {
    use std::sync::OnceLock;
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^staging/([0-9a-f]{64})\.tkp1\.gz$").unwrap())
}

#[derive(Debug, Default)]
pub struct PollSummary {
    pub checked: usize,
    pub ingested: usize,
    pub failed: usize,
    pub failures: Vec<(String, String)>,
}

/// One poll pass over the staging prefix. Per-source failures are
/// collected, never thrown: one poisoned upload must not stall the rest.
/// The listing is consumed one page at a time: a page is ingested before
/// the next is fetched, so memory per poll is bounded by one page, not by
/// the whole prefix. A LIST failure aborts the poll and propagates to the
/// tick, which logs it as skipped/failed.
pub async fn poll_staging_once(
    store: &dyn BlobStore,
    pool: &DbPool,
) -> Result<PollSummary, R2Error> {
    let mut summary = PollSummary::default();
    let mut continuation: Option<String> = None;
    loop {
        let page = store
            .list_page(STAGING_PREFIX, continuation.as_deref())
            .await?;
        for key in &page.keys {
            let Some(captures) = staged_key_re().captures(key) else {
                continue; // not a staged upload — leave it alone
            };
            let source_id = captures[1].to_string();
            summary.checked += 1;
            match ingest_staged_source(store, pool, &source_id).await {
                Ok(IngestResult::Ingested { .. }) => summary.ingested += 1,
                Ok(IngestResult::NothingStaged) => {}
                Err(error) => {
                    summary.failed += 1;
                    summary.failures.push((source_id, error.to_string()));
                }
            }
        }
        match page.next_continuation_token {
            Some(token) => continuation = Some(token),
            None => break,
        }
    }
    Ok(summary)
}

fn r2_error_code(message: &str) -> String {
    use std::sync::OnceLock;
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"<Code>([^<]*)</Code>").unwrap());
    re.captures(message)
        .map(|c| c[1].to_string())
        .unwrap_or_else(|| "no code".to_string())
}

/// One poller tick, panic-isolated: a panic anywhere in the poll is
/// logged and the tick returns normally, so the loop keeps ticking. A
/// bare `tokio::spawn` ends the task on the first panic, and the poller
/// would silently stop while `/healthz` keeps answering 200.
async fn poll_tick(
    store: &dyn BlobStore,
    pool: &DbPool,
    r2_server_errors_in_a_row: &mut u32,
    interval_ms: u64,
) {
    let tick = AssertUnwindSafe(poll_staging_once(store, pool))
        .catch_unwind()
        .await;
    match tick {
        Ok(Ok(summary)) => {
            *r2_server_errors_in_a_row = 0;
            if summary.checked > 0 {
                println!(
                    "ingest poll: {} ingested, {} failed of {} staged",
                    summary.ingested, summary.failed, summary.checked
                );
            }
            for (source_id, error) in &summary.failures {
                eprintln!("ingest failed for {source_id}: {error}");
            }
        }
        Ok(Err(error)) => {
            let is_5xx =
                matches!(&error, R2Error::StoreFailed { status, .. } if *status >= 500);
            *r2_server_errors_in_a_row = if is_5xx {
                *r2_server_errors_in_a_row + 1
            } else {
                0
            };
            if is_5xx && *r2_server_errors_in_a_row < R2_5XX_IN_A_ROW_FOR_ERROR {
                // R2 answers the odd 5xx; the next tick lists again.
                if let R2Error::StoreFailed {
                    status,
                    operation,
                    message,
                } = &error
                {
                    let code = r2_error_code(message);
                    eprintln!(
                        "ingest poll skipped: R2 {operation} answered HTTP {status} ({code}), next try in {interval_ms}ms"
                    );
                }
            } else {
                eprintln!("ingest poll failed: {error}");
            }
        }
        Err(panic) => {
            // A panicking tick is not an R2 outage: reset the 5xx streak
            // and keep ticking.
            *r2_server_errors_in_a_row = 0;
            eprintln!(
                "ingest poll panicked: {}",
                crate::server::panic_message(&*panic)
            );
        }
    }
}

/// The "or poll" trigger: runs `poll_staging_once` immediately and then
/// every `interval_ms`. One poll at a time — a tick never overlaps the
/// previous one. Returns `None` when the interval is 0 (disabled).
/// The caller (`server::run`) owns the returned handle and drops it at
/// shutdown.
pub fn start_ingest_poller(state: Arc<AppState>) -> Option<JoinHandle<()>> {
    let interval_ms = state.config.ingest_interval_ms;
    if interval_ms == 0 {
        return None;
    }
    let store = Arc::new(R2BlobStore::with_http_client(
        r2_config(&state),
        state.http_client.clone(),
    ));
    let pool = state.pool.clone();
    Some(tokio::spawn(async move {
        // tokio::time::interval ticks immediately on first poll, then
        // every interval; the tick itself is awaited, so polls never overlap.
        // Missed ticks are skipped, not burst: after a long ingest the
        // missed LIST polls must not fire back to back.
        let mut timer = tokio::time::interval(Duration::from_millis(interval_ms));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut r2_server_errors_in_a_row: u32 = 0;
        loop {
            timer.tick().await;
            poll_tick(
                store.as_ref(),
                &pool,
                &mut r2_server_errors_in_a_row,
                interval_ms,
            )
            .await;
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::store::{ListPage, StoredObject};
    use crate::r2::client::CappedStream;
    use crate::r2::transport::HttpResponse;
    use std::collections::HashMap;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Mutex;

    type StoreFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, R2Error>> + Send + 'a>>;
    /// A staged object: its bytes plus the base64 SHA-256 it carries, if any.
    type StagedObject = (Vec<u8>, Option<String>);

    /// An in-memory blob store for worker tests: staged objects keyed by
    /// their R2 key, plus a record of every PUT and DELETE.
    struct StubStore {
        objects: Mutex<HashMap<String, StagedObject>>,
        puts: Mutex<Vec<(String, Vec<u8>)>>,
        deletes: Mutex<Vec<String>>,
        list_keys: Vec<String>,
    }

    impl StubStore {
        fn new(list_keys: Vec<String>) -> Self {
            StubStore {
                objects: Mutex::new(HashMap::new()),
                puts: Mutex::new(Vec::new()),
                deletes: Mutex::new(Vec::new()),
                list_keys,
            }
        }

        fn stage(&self, key: &str, bytes: Vec<u8>, checksum: Option<String>) {
            self.objects
                .lock()
                .unwrap()
                .insert(key.to_string(), (bytes, checksum));
        }
    }

    impl BlobStore for StubStore {
        fn get<'a>(&'a self, key: &'a str) -> StoreFuture<'a, Option<StoredObject>> {
            let key = key.to_string();
            Box::pin(async move {
                let entry = self.objects.lock().unwrap().get(&key).cloned();
                match entry {
                    None => Ok(None),
                    Some((bytes, checksum)) => {
                        let body = HttpResponse::from_bytes(200, vec![], bytes).body;
                        Ok(Some(StoredObject {
                            body: CappedStream::new(body, key, MAX_CANONICAL_BLOB_BYTES),
                            checksum_sha256: checksum,
                        }))
                    }
                }
            })
        }

        fn put<'a>(
            &'a self,
            key: &'a str,
            upload: BlobUpload,
            _content_type: &'a str,
        ) -> StoreFuture<'a, ()> {
            let key = key.to_string();
            let body = upload.body.clone();
            Box::pin(async move {
                self.puts.lock().unwrap().push((key, body));
                Ok(())
            })
        }

        fn delete<'a>(&'a self, key: &'a str) -> StoreFuture<'a, ()> {
            let key = key.to_string();
            Box::pin(async move {
                self.deletes.lock().unwrap().push(key);
                Ok(())
            })
        }

        fn list_page<'a>(
            &'a self,
            _prefix: &'a str,
            _continuation_token: Option<&'a str>,
        ) -> StoreFuture<'a, ListPage> {
            let keys = self.list_keys.clone();
            Box::pin(async move {
                Ok(ListPage {
                    keys,
                    next_continuation_token: None,
                })
            })
        }
    }

    fn staged_checksum(bytes: &[u8]) -> String {
        BASE64_STANDARD.encode(Sha256::digest(bytes))
    }

    /// A store whose staged GET always fails over-cap: the conformance
    /// fake cannot send a Content-Length, so the declared-length
    /// `staged-too-large` path is only reachable through a store like this.
    struct TooLargeStore;

    impl BlobStore for TooLargeStore {
        fn get<'a>(&'a self, key: &'a str) -> StoreFuture<'a, Option<StoredObject>> {
            let key = key.to_string();
            Box::pin(async move {
                Err(R2Error::blob_too_large(key, MAX_CANONICAL_BLOB_BYTES))
            })
        }

        fn put<'a>(
            &'a self,
            _key: &'a str,
            _upload: BlobUpload,
            _content_type: &'a str,
        ) -> StoreFuture<'a, ()> {
            Box::pin(async move { Ok(()) })
        }

        fn delete<'a>(&'a self, _key: &'a str) -> StoreFuture<'a, ()> {
            Box::pin(async move { Ok(()) })
        }

        fn list_page<'a>(
            &'a self,
            _prefix: &'a str,
            _continuation_token: Option<&'a str>,
        ) -> StoreFuture<'a, ListPage> {
            Box::pin(async move {
                Ok(ListPage {
                    keys: Vec::new(),
                    next_continuation_token: None,
                })
            })
        }
    }

    /// A store whose first LIST panics and whose later LISTs are empty:
    /// the regression test for a panicking tick not killing the poller.
    struct PanicOnceStore {
        lists: Mutex<u32>,
    }

    impl BlobStore for PanicOnceStore {
        fn get<'a>(&'a self, _key: &'a str) -> StoreFuture<'a, Option<StoredObject>> {
            Box::pin(async move { Ok(None) })
        }

        fn put<'a>(
            &'a self,
            _key: &'a str,
            _upload: BlobUpload,
            _content_type: &'a str,
        ) -> StoreFuture<'a, ()> {
            Box::pin(async move { Ok(()) })
        }

        fn delete<'a>(&'a self, _key: &'a str) -> StoreFuture<'a, ()> {
            Box::pin(async move { Ok(()) })
        }

        fn list_page<'a>(
            &'a self,
            _prefix: &'a str,
            _continuation_token: Option<&'a str>,
        ) -> StoreFuture<'a, ListPage> {
            Box::pin(async move {
                // Drop the guard before panicking: a panic while the
                // guard is held poisons the mutex, and the next tick's
                // lock would fail with PoisonError instead of listing.
                let should_panic = {
                    let mut lists = self.lists.lock().unwrap();
                    *lists += 1;
                    *lists == 1
                };
                if should_panic {
                    panic!("boom: the first LIST panics");
                }
                Ok(ListPage {
                    keys: Vec::new(),
                    next_continuation_token: None,
                })
            })
        }
    }

    #[tokio::test]
    async fn a_panicking_tick_does_not_kill_the_poller() {
        // The pool is never used (the LIST panics before any database call on
        // the first tick, and the second tick lists nothing), so a
        // never-reachable URL keeps this test off the database.
        let pool = crate::db::create_pool("database://turnip:turnip@127.0.0.1:1").unwrap();
        let store = PanicOnceStore {
            lists: Mutex::new(0),
        };
        let mut errors_in_a_row = 0;
        // The first tick panics inside the LIST; poll_tick catches it and
        // returns normally instead of unwinding out of the loop.
        poll_tick(&store, &pool, &mut errors_in_a_row, 100).await;
        assert_eq!(*store.lists.lock().unwrap(), 1);
        // The next tick runs: the loop is still alive.
        poll_tick(&store, &pool, &mut errors_in_a_row, 100).await;
        assert_eq!(*store.lists.lock().unwrap(), 2);
    }

    #[tokio::test]
    async fn read_staged_maps_a_too_large_staged_get_to_ingest_failure() {
        let id = "a".repeat(64);
        let error = read_staged(&TooLargeStore, &id).await.unwrap_err();
        assert!(
            matches!(error, IngestFailure::Ingest(ref e) if e.reason == "staged-too-large"),
            "{error}"
        );
        assert_eq!(
            error.to_string(),
            format!("ingest failed [staged-too-large]: staging/{id}.tkp1.gz exceeds 67108864 bytes")
        );
    }

    /// The worker end to end, against a stub store and an ephemeral database:
    /// a staged upload is canonicalized, PUT at the canonical key, its
    /// digest recorded, and the staged object deleted; the failure
    /// contract holds for a checksum mismatch, a non-gzip upload, and an
    /// unknown source. Needs a local `hoie-database` server
    /// (`TEST_DATABASE_ADMIN_URL`, `TEST_DATABASE_URL`, or default
    /// `database://turnip@127.0.0.1:5454`); skipped when no database is up
    /// so `cargo test` stays green without one.
    #[tokio::test]
    async fn ingest_worker_happy_path_and_failure_contract() {
        use hoie_database_client::{Client, Config, Insert, col};

        let admin_config = match std::env::var("TEST_DATABASE_ADMIN_URL")
            .ok()
            .filter(|v| !v.trim().is_empty())
        {
            Some(url) => Config::from_url(&url)
                .expect("TEST_DATABASE_ADMIN_URL must be a valid hoie-database URL"),
            None => {
                let fallback = std::env::var("TEST_DATABASE_URL")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
                    .unwrap_or_else(|| "database://turnip@127.0.0.1:5454".to_string());
                let mut cfg = Config::from_url(&fallback)
                    .expect("TEST_DATABASE_URL must be a valid hoie-database URL");
                cfg.database.clear();
                cfg.role = None;
                cfg
            }
        };
        let admin = match Client::connect(admin_config.clone()).await {
            Ok(client) => client,
            Err(error) => {
                eprintln!("skipping ingest worker test: no local database ({error})");
                return;
            }
        };

        let db_name = format!("contrib_ingest_test_{}", uuid::Uuid::new_v4().simple());
        let db_password = "turnip-ingest-test";
        admin
            .admin()
            .create_database(&db_name, db_password)
            .await
            .unwrap();
        let mut db_config = admin_config;
        db_config.database = db_name.clone();
        db_config.password = db_password.to_string();
        let pool = Client::connect(db_config).await.unwrap();

        let test_result = AssertUnwindSafe(async {
            crate::schema::migrate(&pool).await.unwrap();

            let staged: &[u8] = include_bytes!("../../tests/fixtures/staged-small.gz");
            let canonical: &[u8] = include_bytes!("../../tests/fixtures/canon-small.bin");
            // The fixture canonicalizes to itself (3 frames @10 Hz), so the
            // expected digest is the SHA-256 of the canonical fixture.
            let expected_sha256 = hex::encode(Sha256::digest(canonical));
            assert_eq!(
                canonicalize_staged(staged, MAX_CANONICAL_BLOB_BYTES).unwrap(),
                canonical
            );

            let good_id = "b".repeat(64);
            let bad_checksum_id = "c".repeat(64);
            let bad_gzip_id = "d".repeat(64);
            let unknown_id = "e".repeat(64);
            let key_hash = "0".repeat(64);
            for id in [&good_id, &bad_checksum_id, &bad_gzip_id] {
                pool.insert(
                    Insert::into("sources")
                        .set("id", id.as_str())
                        .set("frame_count", 3_i64)
                        .set("sample_rate", 10.0_f64)
                        .set("r2_key", format!("poses/{id}.tkp1.gz"))
                        .set("source_key_hash", key_hash.as_str()),
                )
                .await
                .unwrap();
            }
            let store = StubStore::new(vec![
                staging_key_for(&good_id),
                "staging/not-a-source.txt".to_string(),
            ]);
            store.stage(
                &staging_key_for(&good_id),
                staged.to_vec(),
                Some(staged_checksum(staged)),
            );
            store.stage(
                &staging_key_for(&bad_checksum_id),
                staged.to_vec(),
                Some("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".to_string()),
            );
            store.stage(
                &staging_key_for(&bad_gzip_id),
                b"not gzip at all".to_vec(),
                None,
            );
            store.stage(
                &staging_key_for(&unknown_id),
                staged.to_vec(),
                Some(staged_checksum(staged)),
            );

            // The poll: one staged key ingested, the non-matching key ignored.
            let summary = poll_staging_once(&store, &pool).await.unwrap();
            assert_eq!(summary.checked, 1);
            assert_eq!(summary.ingested, 1);
            assert_eq!(summary.failed, 0);
            assert!(summary.failures.is_empty());

            let row = pool
                .query_one(
                    Query::table("sources")
                        .key([good_id.as_str()])
                        .select("sha256", col("sha256"))
                        .select("ingested", col("ingested_at").is_not_null()),
                )
                .await
                .unwrap();
            assert_eq!(
                row.get::<Option<String>>("sha256").unwrap().as_deref(),
                Some(expected_sha256.as_str())
            );
            assert!(row.get::<bool>("ingested").unwrap());
            {
                let puts = store.puts.lock().unwrap();
                assert_eq!(puts.len(), 1);
                assert_eq!(puts[0].0, format!("poses/{good_id}.tkp1.gz"));
                assert_eq!(puts[0].1, canonical);
            }
            {
                let deletes = store.deletes.lock().unwrap();
                assert_eq!(deletes.as_slice(), [staging_key_for(&good_id)]);
            }

            // A staged checksum mismatch fails: sha256 stays NULL, no PUT.
            let error = ingest_staged_source(&store, &pool, &bad_checksum_id)
                .await
                .unwrap_err();
            assert!(
                matches!(error, IngestFailure::Ingest(ref e) if e.reason == "staged-checksum-mismatch"),
                "{error}"
            );
            let row = pool
                .query_one(
                    Query::table("sources")
                        .key([bad_checksum_id.as_str()])
                        .columns(["sha256"]),
                )
                .await
                .unwrap();
            assert_eq!(row.get::<Option<String>>("sha256").unwrap(), None);

            // A non-gzip upload fails the same way.
            let error = ingest_staged_source(&store, &pool, &bad_gzip_id)
                .await
                .unwrap_err();
            assert!(
                matches!(error, IngestFailure::Ingest(ref e) if e.reason == "invalid-staged-blob"),
                "{error}"
            );

            // A staged key with no source row fails as unknown-source.
            let error = ingest_staged_source(&store, &pool, &unknown_id)
                .await
                .unwrap_err();
            assert!(
                matches!(error, IngestFailure::Ingest(ref e) if e.reason == "unknown-source"),
                "{error}"
            );
        })
        .catch_unwind()
        .await;

        pool.close();
        let _ = admin.admin().drop_database_if_exists(&db_name).await;
        admin.close();
        if let Err(payload) = test_result {
            std::panic::resume_unwind(payload);
        }
    }
}
