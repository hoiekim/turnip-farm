//! Account deletion (BACKEND_DESIGN.md §7.3 `DELETE /api/account`), and
//! the idle-account job that runs the same steps (§1.2.17).
//!
//! App Review guideline 5.1.1(v): the endpoint revokes Apple's refresh
//! token, deletes every source attributed to the account with its pose blob,
//! clips and labels, then the account's label candidates and the user row
//! (sessions, consents, attribution and reports cascade). Nothing is kept
//! de-linked. Steps run in order so a retry after a partial failure
//! finishes the job.
//!
//! A Google account (the Android app's, `users.id` = `google:<keyed hash>`) takes
//! the same steps without the first: the farm keeps nothing of Google's past
//! sign-in, so there is no token to revoke, and the account's
//! `apple_refresh_token` is always NULL. Google Play's account-deletion
//! policy asks for the rest: the account and its data, deleted.

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use hoie_database_client::{Bound, Db, DbError, Delete, KeyRange, Query, Timestamp, col};
use http::StatusCode;
use hyper::Response;

use crate::auth::apple::{self, AppleError};
use crate::auth::sessions::authenticate_client;
use crate::auth::tokens::{candidate_account_hash, decrypt_refresh_token, derive_candidate_key};
use crate::contrib::{internal, log_internal};
use crate::db::sub_calendar_months;
use crate::errors::{empty, ApiError, Body, ErrorCode};
use crate::r2::client::R2Client;
use crate::r2::{staging_key_for, R2Config};
use crate::server::{AppState, Request};

fn r2_client(state: &AppState) -> R2Client {
    R2Client::with_http_client(
        R2Config::new(
            state.config.r2.account_id.clone(),
            state.config.r2.access_key_id.clone(),
            state.config.r2.secret_access_key.clone(),
            state.config.r2.bucket.clone(),
        ),
        state.http_client.clone(),
    )
}

/// DELETE /api/account: session required; allowed for blocked users
/// (§1.2.16). Deletes the account and every contribution attributed to it.
/// The `contributions` query parameter older app builds send (keep|delete)
/// is ignored: both mean the full deletion. 204 once deleted. A retry after
/// success gets 401 — the session is gone.
pub async fn handle_delete_account(state: Arc<AppState>, request: Request) -> Response<Body> {
    let user_id = match authenticate_client(&state, &request, true).await {
        Ok(user_id) => user_id,
        Err(response) => return response,
    };
    account_deletion_response(delete_account(&state, &user_id).await)
}

/// The answer to a finished `delete_account`, shared with the web deletion
/// (`POST /api/account/forget`, §7.3): 204 once deleted, 503 with nothing
/// deleted while Apple is unreachable, 500 when a blob or row delete failed.
pub fn account_deletion_response(result: anyhow::Result<AccountDeletion>) -> Response<Body> {
    match result {
        Ok(AccountDeletion::Deleted) => {
            let mut response = Response::new(empty());
            *response.status_mut() = StatusCode::NO_CONTENT;
            response
        }
        Ok(AccountDeletion::AppleUnavailable) => ApiError::new(
            ErrorCode::AppleUnavailable,
            "Apple is unreachable; retry later",
        )
        .into_response(),
        Ok(AccountDeletion::BlobDeleteFailed) => ApiError::new(
            ErrorCode::Internal,
            "Could not delete the stored blobs; retry later",
        )
        .into_response(),
        Err(error) => internal(error).into_response(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountDeletion {
    Deleted,
    AppleUnavailable,
    BlobDeleteFailed,
}

/// Every step of `DELETE /api/account` after authentication, shared with the
/// idle-account job (§1.2.17). Step 1 revokes Apple's refresh token, if the
/// farm holds one (a Google account never does): Apple answers 200 both when it revokes and when the token
/// was already invalid, and any other answer means the farm is misconfigured
/// and must not block the deletion. Apple unreachable → `AppleUnavailable`
/// with nothing deleted, so the retry revokes before it deletes.
pub async fn delete_account(state: &AppState, user_id: &str) -> anyhow::Result<AccountDeletion> {
    // Read the stored ciphertext (if any). A database failure here is the
    // farm's fault (500), not a blob failure: it propagates out of
    // `delete_account` instead of being caught with step 2.
    let sealed = read_refresh_token(state, user_id).await?;
    if let Some(sealed) = sealed {
        let mut refresh_token = String::new();
        match decrypt_refresh_token(&state.config.apple.refresh_token_key, user_id, &sealed) {
            Ok(token) => refresh_token = token,
            Err(error) => {
                // Corrupt ciphertext: there is no usable token to revoke.
                eprintln!(
                    "decrypting the Apple refresh token failed; deleting the account anyway: {error}"
                );
            }
        }
        if !refresh_token.is_empty() {
            match apple::revoke_refresh_token(state, &refresh_token).await {
                Ok(()) => {}
                Err(AppleError::Unavailable) => {
                    return Ok(AccountDeletion::AppleUnavailable);
                }
                Err(error) => {
                    eprintln!(
                        "revoking the Apple refresh token failed; deleting the account anyway: {error}"
                    );
                }
            }
        }
    }

    match delete_account_data(state, user_id).await {
        Ok(()) => Ok(AccountDeletion::Deleted),
        // Log the failure the way the other 500s are logged: without
        // the log line a database or R2 outage behind a deletion is
        // undebuggable.
        Err(error) => {
            log_internal(error);
            Ok(AccountDeletion::BlobDeleteFailed)
        }
    }
}

async fn read_refresh_token(state: &AppState, user_id: &str) -> anyhow::Result<Option<Vec<u8>>> {
    let row = state
        .pool
        .query_opt(
            Query::table("users")
                .key([user_id])
                .columns(["apple_refresh_token"]),
        )
        .await?;
    match row {
        Some(mut row) => Ok(row.take::<Option<Vec<u8>>>("apple_refresh_token")?),
        None => Ok(None),
    }
}

/// Steps 2–3 of `DELETE /api/account`, shared with the `account-deleted`
/// server-to-server notification (which has no session and no token left to
/// revoke): delete every source attributed to the user, then the user row.
/// R2 blobs go before the rows, mirroring `DELETE /api/sources/:id`: if a
/// blob delete throws, the rows survive and the retry finishes the job.
/// Attribution is kept until deletion (§1.2.17), so this reaches every
/// source the account last wrote. Deleting the user row cascades sessions,
/// consents and reports (§3).
pub async fn delete_account_data(state: &AppState, user_id: &str) -> anyhow::Result<()> {
    let r2 = r2_client(state);
    // Read the source list before any R2 delete runs so no database
    // connection is held across blob-store network I/O.
    let rows: Vec<(String, String)> = state
        .pool
        .query(
            Query::table("source_attribution")
                .alias("a")
                .index("source_attribution_user_id_idx", KeyRange::eq([user_id]))
                .join(Query::table("sources").alias("s").key([col("a.source_id")]))
                .select("id", col("s.id"))
                .select("r2_key", col("s.r2_key")),
        )
        .await?
        .map()?;
    for (source_id, r2_key) in &rows {
        r2.delete_object(r2_key).await?;
        r2.delete_object(&staging_key_for(source_id)).await?;
    }
    let candidate_key = derive_candidate_key(&state.config.apple.refresh_token_key);
    let account_hash = candidate_account_hash(&candidate_key, user_id);
    let account_hash = account_hash.as_str();
    state
        .pool
        .transaction(|tx| async move {
            let source_ids: Vec<String> = tx
                .query(
                    Query::table("source_attribution")
                        .index("source_attribution_user_id_idx", KeyRange::eq([user_id]))
                        .columns(["source_id"]),
                )
                .await?
                .column()?;
            if !source_ids.is_empty() {
                tx.delete(Delete::rows(
                    Query::table("sources").keys(source_ids.iter().map(|id| [id.as_str()])),
                ))
                .await?;
            }
            tx.delete(Delete::from("label_candidates").index(
                "label_candidates_account_hash_idx",
                KeyRange::eq([account_hash]),
            ))
            .await?;
            tx.delete(Delete::from("synonym_candidates").index(
                "synonym_candidates_account_hash_idx",
                KeyRange::eq([account_hash]),
            ))
            .await?;
            tx.delete(Delete::from("users").key([user_id])).await?;
            Ok::<_, DbError>(())
        })
        .await?;
    Ok(())
}

/// Deletes what an account contributed in a period, keeping the account
/// (`POST /api/account/forget` with `delete: contributions`, §7.3): every
/// source attributed to it with `attributed_at >= since`, whole, and its
/// label and synonym candidates submitted since then. `since = None` is all
/// time. Blobs go first, as in `delete_account_data`; the transaction then
/// deletes only sources whose blobs went and that are still the account's.
/// So a source first attributed to the account after the list was read
/// keeps its blob and rows, while one another account took over in between
/// keeps its rows but has already lost its blob. Returns the number of
/// sources deleted.
pub async fn delete_contributions(
    state: &AppState,
    user_id: &str,
    since: Option<Timestamp>,
) -> anyhow::Result<usize> {
    let attributed = |alias: &str| {
        let mut query = Query::table("source_attribution")
            .alias(alias)
            .index("source_attribution_user_id_idx", KeyRange::eq([user_id]));
        if let Some(since) = since {
            query = query.filter(col(&format!("{alias}.attributed_at")).ge(since));
        }
        query
    };
    let r2 = r2_client(state);
    let rows: Vec<(String, String)> = state
        .pool
        .query(
            attributed("a")
                .join(Query::table("sources").alias("s").key([col("a.source_id")]))
                .select("id", col("s.id"))
                .select("r2_key", col("s.r2_key")),
        )
        .await?
        .map()?;
    for (source_id, r2_key) in &rows {
        r2.delete_object(r2_key).await?;
        r2.delete_object(&staging_key_for(source_id)).await?;
    }
    let blobs_deleted: HashSet<String> = rows.into_iter().map(|(id, _)| id).collect();
    let candidate_key = derive_candidate_key(&state.config.apple.refresh_token_key);
    let account_hash = candidate_account_hash(&candidate_key, user_id);
    let account_hash = account_hash.as_str();
    let candidates = |table: &str, index: &str| {
        let mut query = Query::table(table).index(index, KeyRange::eq([account_hash]));
        if let Some(since) = since {
            query = query.filter(col("submitted_at").ge(since));
        }
        Delete::rows(query)
    };
    let attributed = &attributed;
    let blobs_deleted = &blobs_deleted;
    let deleted = state
        .pool
        .transaction(|tx| async move {
            let still_attributed: Vec<String> = tx
                .query(attributed("a").select("source_id", col("a.source_id")))
                .await?
                .column()?;
            let source_ids: Vec<&String> = still_attributed
                .iter()
                .filter(|id| blobs_deleted.contains(*id))
                .collect();
            if !source_ids.is_empty() {
                tx.delete(Delete::rows(
                    Query::table("sources").keys(source_ids.iter().map(|id| [id.as_str()])),
                ))
                .await?;
            }
            tx.delete(candidates("label_candidates", "label_candidates_account_hash_idx"))
                .await?;
            tx.delete(candidates("synonym_candidates", "synonym_candidates_account_hash_idx"))
                .await?;
            Ok::<_, DbError>(source_ids.len())
        })
        .await?;
    Ok(deleted)
}

/// Accounts with no authenticated request or sign-in for this long are deleted (§1.2.17).
pub const IDLE_ACCOUNT_MONTHS: i32 = 24;

/// Most idle accounts one run deletes; the next retention run picks up the rest.
pub const IDLE_ACCOUNT_BATCH: i64 = 100;

/// The idle-account job (§1.2.17): deletes accounts idle for
/// `IDLE_ACCOUNT_MONTHS` through the same steps as `DELETE /api/account`.
/// An account that fails (Apple unreachable, R2 down) stays and is retried
/// on the next run. Logs carry counts only, never account ids (§8).
pub async fn delete_idle_accounts(state: &AppState) -> (usize, usize) {
    let mut deleted = 0;
    let mut failed = 0;
    let cutoff = match state.pool.now().await {
        Ok(now) => sub_calendar_months(now, IDLE_ACCOUNT_MONTHS as u32),
        Err(error) => {
            eprintln!("idle-account lookup failed: {error}");
            return (0, 0);
        }
    };
    let mut idle: Vec<String> = match state
        .pool
        .query(
            Query::table("users")
                .index(
                    "users_last_active_at_idx",
                    KeyRange::new(Bound::Unbounded, Bound::excluded([cutoff])),
                )
                .columns(["id"])
                .order_by(col("last_active_at"))
                .order_by(col("id"))
                .limit(IDLE_ACCOUNT_BATCH as u64),
        )
        .await
        .and_then(|rows| rows.column::<String>())
    {
        Ok(ids) => ids,
        Err(error) => {
            eprintln!("idle-account lookup failed: {error}");
            return (0, 0);
        }
    };
    for id in idle.drain(..) {
        if matches!(
            delete_account(state, &id).await,
            Ok(AccountDeletion::Deleted)
        ) {
            deleted += 1;
        } else {
            failed += 1;
        }
    }
    (deleted, failed)
}

/// The `IdleAccountDeleter` for the retention job: it runs
/// `delete_idle_accounts` (the same 24-month idle-account deletion the
/// pipeline's `run_retention_once` calls) and reports the counts. The
/// free function never errors — a failed account is counted, not
/// returned — so this always answers `Ok`.
pub struct AccountIdleDeleter;

impl crate::pipeline::retention::IdleAccountDeleter for AccountIdleDeleter {
    fn delete_idle_accounts<'a>(
        &'a self,
        state: &'a AppState,
    ) -> Pin<Box<dyn Future<Output = crate::pipeline::retention::IdleAccountsOutcome> + Send + 'a>>
    {
        Box::pin(async move {
            let (deleted, failed) = delete_idle_accounts(state).await;
            Ok((deleted as u32, failed as u32))
        })
    }
}
