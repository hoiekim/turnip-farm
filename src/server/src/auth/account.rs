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
//! A port of `src/auth/account.ts`.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use http::StatusCode;
use hyper::Response;

use crate::auth::apple::{self, AppleError};
use crate::auth::sessions::authenticate_client;
use crate::auth::tokens::{candidate_account_hash, decrypt_refresh_token, derive_candidate_key};
use crate::contrib::{internal, log_internal};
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
    match delete_account(&state, &user_id).await {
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
/// farm holds one: Apple answers 200 both when it revokes and when the token
/// was already invalid, and any other answer means the farm is misconfigured
/// and must not block the deletion. Apple unreachable → `AppleUnavailable`
/// with nothing deleted, so the retry revokes before it deletes.
pub async fn delete_account(state: &AppState, user_id: &str) -> anyhow::Result<AccountDeletion> {
    // Read the stored ciphertext (if any). A database failure here is the
    // farm's fault (500), not a blob failure: the Bun code lets it throw
    // out of `deleteAccount` instead of catching it with step 2.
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
    let client = state.pool.get().await?;
    let row = client
        .query_opt(
            "SELECT apple_refresh_token FROM users WHERE id = $1",
            &[&user_id],
        )
        .await?;
    Ok(match row {
        Some(row) => row.get::<_, Option<Vec<u8>>>(0),
        None => None,
    })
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
    // The source list is read and the checkout released before any R2
    // delete runs: the blob deletes are network I/O, and holding a
    // pooled connection across them while a second checkout follows
    // would hold two connections at once.
    let rows: Vec<(String, String)> = {
        let client = state.pool.get().await?;
        let rows = client
            .query(
                "SELECT s.id, s.r2_key
                 FROM source_attribution a
                 JOIN sources s ON s.id = a.source_id
                 WHERE a.user_id = $1",
                &[&user_id],
            )
            .await?;
        rows.iter()
            .map(|row| (row.get::<_, String>(0), row.get::<_, String>(1)))
            .collect()
    };
    for (source_id, r2_key) in &rows {
        r2.delete_object(r2_key).await?;
        r2.delete_object(&staging_key_for(source_id)).await?;
    }
    let candidate_key = derive_candidate_key(&state.config.apple.refresh_token_key);
    let account_hash = candidate_account_hash(&candidate_key, user_id);
    let mut client = state.pool.get().await?;
    let tx = client.transaction().await?;
    tx.execute(
        "DELETE FROM sources
         WHERE id IN (SELECT source_id FROM source_attribution WHERE user_id = $1)",
        &[&user_id],
    )
    .await?;
    tx.execute(
        "DELETE FROM label_candidates WHERE account_hash = $1",
        &[&account_hash],
    )
    .await?;
    tx.execute(
        "DELETE FROM synonym_candidates WHERE account_hash = $1",
        &[&account_hash],
    )
    .await?;
    tx.execute("DELETE FROM users WHERE id = $1", &[&user_id])
        .await?;
    tx.commit().await?;
    Ok(())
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
    let mut idle: Vec<String> = match state.pool.get().await {
        Ok(client) => match client
            .query(
                "SELECT id FROM users
                 WHERE last_active_at < now() - make_interval(months => $1)
                 ORDER BY last_active_at, id
                 LIMIT $2",
                &[&IDLE_ACCOUNT_MONTHS, &IDLE_ACCOUNT_BATCH],
            )
            .await
        {
            Ok(rows) => rows.iter().map(|row| row.get::<_, String>(0)).collect(),
            Err(error) => {
                eprintln!("idle-account lookup failed: {error}");
                return (0, 0);
            }
        },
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
