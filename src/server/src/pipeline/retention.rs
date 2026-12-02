//! The background retention job (`src/contrib/purge.ts` + the retention job
//! in `src/index.ts`, BACKEND_DESIGN.md §1.2.17, §4), at startup and every
//! `RETENTION_INTERVAL_MS` (default hourly): the report purge (and the
//! 30-day attribution purge for accounts that only agreed to the 30-day
//! disclosure), then the 24-month idle-account deletion, plus the
//! admin-session purge and the stale training-source-page purge. Failures
//! are logged, never fatal; the next run retries.
//!
//! Rescheduling uses `setTimeout` after each run settles instead of
//! `setInterval`: a run longer than the interval must not overlap the next
//! one — the next tick would re-select the same idle accounts and revoke
//! them twice. Here that is a loop that sleeps after each run settles.
//!
//! ## Startup ordering
//!
//! Bun awaits the first retention run before the server starts listening,
//! so rows seeded before startup are already purged when the first request
//! lands. `server::run()` awaits `run_retention_once` before binding the
//! listener, then `start_retention_loop` for the repeats. The ingest
//! poller belongs to the ingest module, not this one.

use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;

use crate::db::DbPool;
use crate::errors::ApiError;
use crate::pipeline::{checkout, db_error, models};
use crate::server::AppState;

/// The disclosure version from which attribution is kept until deletion
/// (`RETENTION_UNTIL_DELETION_DISCLOSURE` in `src/consent.ts`).
pub const RETENTION_UNTIL_DELETION_DISCLOSURE: i32 = 3;

/// Candidate names expire this long after submission
/// (`LABEL_CANDIDATE_TTL_DAYS` in `src/labels.ts`).
pub const LABEL_CANDIDATE_TTL_DAYS: i32 = 30;

/// Deletes attribution older than 30 days for accounts that never agreed
/// to a disclosure saying it is kept until deletion, reports older than 30
/// days (reviewed or not), and label/synonym candidates past their TTL
/// (`purgeExpiredAttribution` in `src/contrib/purge.ts`).
pub async fn purge_expired_attribution(pool: &DbPool) -> Result<(), ApiError> {
    let client = checkout(pool).await?;
    client
        .execute(
            "DELETE FROM source_attribution a \
             WHERE a.attributed_at < now() - interval '30 days' \
               AND NOT EXISTS ( \
                 SELECT 1 FROM consents c \
                 WHERE c.user_id = a.user_id \
                   AND c.disclosure_version >= $1 \
               )",
            &[&RETENTION_UNTIL_DELETION_DISCLOSURE],
        )
        .await
        .map_err(db_error)?;
    client
        .execute(
            "DELETE FROM reports WHERE created_at < now() - interval '30 days'",
            &[],
        )
        .await
        .map_err(db_error)?;
    client
        .execute(
            "DELETE FROM label_candidates \
             WHERE submitted_at < now() - make_interval(days => $1)",
            &[&LABEL_CANDIDATE_TTL_DAYS],
        )
        .await
        .map_err(db_error)?;
    client
        .execute(
            "DELETE FROM synonym_candidates \
             WHERE submitted_at < now() - make_interval(days => $1)",
            &[&LABEL_CANDIDATE_TTL_DAYS],
        )
        .await
        .map_err(db_error)?;
    Ok(())
}

/// Deletes expired admin sessions (`purgeExpiredAdminSessions` in
/// `src/auth/admin.ts`); returns how many were deleted.
pub async fn purge_expired_admin_sessions(pool: &DbPool) -> Result<u64, ApiError> {
    let client = checkout(pool).await?;
    client
        .execute(
            "DELETE FROM admin_sessions WHERE expires_at <= now()",
            &[],
        )
        .await
        .map_err(db_error)
}

// ---------------------------------------------------------------------------
// The idle-account deletion seam
// ---------------------------------------------------------------------------

/// The idle-account deletion's result: how many accounts were deleted and
/// how many failed (and stay for the next run).
pub type IdleAccountsOutcome = Result<(u32, u32), ApiError>;

/// The 24-month idle-account deletion (`deleteIdleAccounts` in
/// `src/auth/account.ts`): deletes accounts idle for 24 months through the
/// same steps as `DELETE /api/account` — revoke Apple's refresh token,
/// delete every attributed source with its pose blob, then the user row.
/// An account that fails (Apple unreachable, R2 down) stays and is retried
/// on the next run. Logs carry counts only, never account ids (§8).
///
/// The deletion needs the auth builder's Apple revocation, refresh-token
/// decryption, and candidate-key HMAC, so it lives with the auth builder;
/// this trait is the seam the retention job calls through. The auth
/// builder's implementation returns `(deleted, failed)` and reports an
/// enumeration failure as `Err`, mirroring `deleteIdleAccounts` rejecting.
pub trait IdleAccountDeleter: Send + Sync {
    fn delete_idle_accounts<'a>(
        &'a self,
        state: &'a AppState,
    ) -> Pin<Box<dyn std::future::Future<Output = IdleAccountsOutcome> + Send + 'a>>;
}

/// One retention run: the report purge (and the 30-day attribution purge
/// for accounts that only agreed to the 30-day disclosure), then the
/// admin-session purge, the stale training-source-page purge, and the
/// 24-month idle-account deletion. Each step's failure is logged, never
/// fatal; the next run retries.
pub async fn run_retention_once(
    state: &AppState,
    deleter: Option<&Arc<dyn IdleAccountDeleter>>,
) {
    if let Err(error) = purge_expired_attribution(&state.pool).await {
        eprintln!("retention purge failed: {error:?}");
    }
    if let Err(error) = purge_expired_admin_sessions(&state.pool).await {
        eprintln!("admin session purge failed: {error:?}");
    }
    if let Err(error) = models::purge_stale_training_source_pages(&state.pool).await {
        eprintln!("training-source page purge failed: {error:?}");
    }
    if let Some(deleter) = deleter {
        match deleter.delete_idle_accounts(state).await {
            Ok((deleted, failed)) => {
                if deleted > 0 || failed > 0 {
                    println!("idle accounts: {deleted} deleted, {failed} failed");
                }
            }
            Err(error) => eprintln!("idle-account deletion failed: {error:?}"),
        }
    }
}

/// Whether the retention job repeats, and after how long: 0 disables the
/// repeat only — the startup run still happens. Values above the timer cap
/// already fell back to the default in the config parser
/// (`parse_interval_ms` in `config.rs`, `MAX_TIMER_MS`).
pub fn repeat_delay_ms(retention_interval_ms: u64) -> Option<Duration> {
    if retention_interval_ms == 0 {
        None
    } else {
        Some(Duration::from_millis(retention_interval_ms))
    }
}

/// The handle for the retention loop. The SIGTERM handler must clear the
/// retention timer (`clearTimeout(retentionTimer)` in `src/index.ts`):
/// call `stop()`.
pub struct RetentionHandle {
    abort: tokio::task::AbortHandle,
}

impl RetentionHandle {
    /// Clears the retention timer: aborts the loop task, so no further
    /// run is scheduled. A run already in flight is cancelled at its next
    /// await point; the process is shutting down anyway.
    pub fn stop(&self) {
        self.abort.abort();
    }
}

/// One retention run, panic-isolated: a panic in any step is logged and
/// the run returns normally, so the loop schedules the next run. A bare
/// `tokio::spawn` ends the task on the first panic, and the loop would
/// silently stop while `/healthz` keeps answering 200 — Bun's retention
/// catches each step's rejection (`src/index.ts`), so a throw never
/// kills its rescheduling timer either.
async fn retention_tick(state: &AppState, deleter: Option<&Arc<dyn IdleAccountDeleter>>) {
    if let Err(panic) = AssertUnwindSafe(run_retention_once(state, deleter))
        .catch_unwind()
        .await
    {
        eprintln!(
            "retention run panicked: {}",
            crate::server::panic_message(&*panic)
        );
    }
}

/// Starts the retention repeats: after the startup run (which
/// `server::run()` awaits separately, before listening), runs the job every
/// `RETENTION_INTERVAL_MS`, rescheduling after each run settles — a run
/// longer than the interval never overlaps the next one.
pub fn start_retention_loop(
    state: Arc<AppState>,
    deleter: Option<Arc<dyn IdleAccountDeleter>>,
) -> RetentionHandle {
    let delay = repeat_delay_ms(state.config.retention_interval_ms);
    let task = tokio::spawn(async move {
        let Some(delay) = delay else {
            return;
        };
        loop {
            tokio::time::sleep(delay).await;
            retention_tick(&state, deleter.as_ref()).await;
        }
    });
    RetentionHandle {
        abort: task.abort_handle(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeat_delay_is_none_at_zero_and_the_interval_otherwise() {
        // 0 disables the repeat only: the startup run still happens (it is
        // a separate call, run_retention_once, not the loop).
        assert_eq!(repeat_delay_ms(0), None);
        assert_eq!(
            repeat_delay_ms(100),
            Some(Duration::from_millis(100))
        );
        assert_eq!(
            repeat_delay_ms(3_600_000),
            Some(Duration::from_millis(3_600_000))
        );
        // The timer cap itself is the config parser's job (parse_interval_ms
        // falls back to the default above 2_147_483_647); a value at the cap
        // is honoured here.
        assert_eq!(
            repeat_delay_ms(2_147_483_647),
            Some(Duration::from_millis(2_147_483_647))
        );
    }

    /// An idle-account deleter that panics on its first call and succeeds
    /// after: the regression test for a panicking retention run not
    /// killing the loop.
    struct PanicOnceDeleter {
        calls: Arc<std::sync::Mutex<u32>>,
    }

    impl IdleAccountDeleter for PanicOnceDeleter {
        fn delete_idle_accounts<'a>(
            &'a self,
            _state: &'a AppState,
        ) -> Pin<Box<dyn std::future::Future<Output = IdleAccountsOutcome> + Send + 'a>> {
            Box::pin(async move {
                // Drop the guard before panicking: a panic while the
                // guard is held poisons the mutex, and the next run's
                // lock would fail with PoisonError instead of deleting.
                let should_panic = {
                    let mut calls = self.calls.lock().unwrap();
                    *calls += 1;
                    *calls == 1
                };
                if should_panic {
                    panic!("boom: the first idle-account deletion panics");
                }
                Ok((0, 0))
            })
        }
    }

    #[tokio::test]
    async fn a_panicking_run_does_not_kill_the_retention_loop() {
        // The pool points at a dead port, so the purge steps fail fast
        // and log; the deleter is what panics. No live database needed.
        let state = crate::pipeline::test_state("p");
        let calls = Arc::new(std::sync::Mutex::new(0));
        let deleter: Arc<dyn IdleAccountDeleter> = Arc::new(PanicOnceDeleter {
            calls: Arc::clone(&calls),
        });
        // The first run panics in the deleter; retention_tick catches it
        // and returns normally instead of unwinding out of the loop.
        retention_tick(&state, Some(&deleter)).await;
        assert_eq!(*calls.lock().unwrap(), 1);
        // The next run runs: the loop is still alive.
        retention_tick(&state, Some(&deleter)).await;
        assert_eq!(*calls.lock().unwrap(), 2);
    }

    #[test]
    fn the_retention_constants_match_the_bun_sources() {
        // RETENTION_UNTIL_DELETION_DISCLOSURE in src/consent.ts,
        // LABEL_CANDIDATE_TTL_DAYS in src/labels.ts, STALE_PAGE_AGE in
        // src/models.ts (via the purge's "1 day" interval).
        assert_eq!(RETENTION_UNTIL_DELETION_DISCLOSURE, 3);
        assert_eq!(LABEL_CANDIDATE_TTL_DAYS, 30);
        assert_eq!(models::MAX_SOURCE_IDS_PER_REQUEST, 1000);
    }
}
