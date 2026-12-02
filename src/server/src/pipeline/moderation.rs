//! Maintainer moderation (BACKEND_DESIGN.md §1.2.16, §1.2.17, §8; master
//! plan §6). Nothing here is reachable over HTTP: the admin endpoints never
//! resolve a source to an account. The maintainer's CLIs
//! (`scripts/source-account.ts`, `scripts/block-account.ts`) make the same
//! read and write against the database directly
//! (`scripts/lib/moderation.ts`).
//!
//! During quarantine review the maintainer resolves a source to the account
//! that last wrote it, then decides whether to block that account. Blocking
//! stops future contributions (403 ACCOUNT_BLOCKED from authenticate_client);
//! sources already contributed are removed by a quarantine purge (§1.2.3).
//! A blocked account keeps its sessions so it can still sign out and delete
//! itself (§1.2.16).
//!
//! §8 forbids an account id from sitting next to anything that outlives the
//! attribution, so the CLI prints the account id without the source id or
//! anything else about the source.

use crate::db::DbPool;
use crate::errors::ApiError;
use crate::pipeline::{checkout, db_error};

/// The account that last wrote a source, and whether it is blocked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributedAccount {
    pub user_id: String,
    pub is_blocked: bool,
}

/// The account that last wrote the source, or `None` when the source is
/// unknown or has no attribution (its account was deleted, or the 30-day
/// purge removed it, §1.2.17).
pub async fn attributed_account(
    pool: &DbPool,
    source_id: &str,
) -> Result<Option<AttributedAccount>, ApiError> {
    let client = checkout(pool).await?;
    let row = client
        .query_opt(
            "SELECT a.user_id, u.is_blocked \
             FROM source_attribution a \
             JOIN users u ON u.id = a.user_id \
             WHERE a.source_id = $1",
            &[&source_id],
        )
        .await
        .map_err(db_error)?;
    Ok(row.map(|row| AttributedAccount {
        user_id: row.get("user_id"),
        is_blocked: row.get("is_blocked"),
    }))
}

/// What setting or clearing the block did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockOutcome {
    /// The flag moved.
    Changed,
    /// The account was already in that state.
    Unchanged,
    /// There is no such account.
    Unknown,
}

/// Sets or clears `users.is_blocked`.
pub async fn set_blocked(
    pool: &DbPool,
    user_id: &str,
    blocked: bool,
) -> Result<BlockOutcome, ApiError> {
    let client = checkout(pool).await?;
    let updated = client
        .query_opt(
            "UPDATE users SET is_blocked = $1, updated_at = now() \
             WHERE id = $2 AND is_blocked <> $1 \
             RETURNING id",
            &[&blocked, &user_id],
        )
        .await
        .map_err(db_error)?;
    if updated.is_some() {
        return Ok(BlockOutcome::Changed);
    }
    let existing = client
        .query_opt("SELECT id FROM users WHERE id = $1", &[&user_id])
        .await
        .map_err(db_error)?;
    Ok(if existing.is_some() {
        BlockOutcome::Unchanged
    } else {
        BlockOutcome::Unknown
    })
}
