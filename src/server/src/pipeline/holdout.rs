//! The curated holdout (BACKEND_DESIGN.md §1.2.28): the maintainer flags
//! their own footage as holdout, and the training export carries the flag
//! on every row so turnip-ml evaluates on it and never trains on it.
//! `set_holdout` is the admin endpoints' write (`admin.rs`), over HTTP;
//! `scripts/source-holdout.ts` makes the same write against the database
//! directly (`setHoldout` in `scripts/lib/holdout.ts`).

use crate::db::DbPool;
use crate::errors::ApiError;
use crate::pipeline::{checkout, db_error};

/// What setting or clearing the flag did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldoutOutcome {
    /// The flag moved.
    Changed,
    /// The source was already in that state.
    Unchanged,
    /// There is no such source.
    Unknown,
}

/// Sets or clears `sources.holdout`. `updated_at` moves with it, so the
/// change reaches the export's row cursor (§6) like any other source write.
pub async fn set_holdout(
    pool: &DbPool,
    source_id: &str,
    holdout: bool,
) -> Result<HoldoutOutcome, ApiError> {
    let client = checkout(pool).await?;
    let updated = client
        .query_opt(
            "UPDATE sources SET holdout = $1, updated_at = now() \
             WHERE id = $2 AND holdout <> $1 \
             RETURNING id",
            &[&holdout, &source_id],
        )
        .await
        .map_err(db_error)?;
    if updated.is_some() {
        return Ok(HoldoutOutcome::Changed);
    }
    let existing = client
        .query_opt("SELECT id FROM sources WHERE id = $1", &[&source_id])
        .await
        .map_err(db_error)?;
    Ok(if existing.is_some() {
        HoldoutOutcome::Unchanged
    } else {
        HoldoutOutcome::Unknown
    })
}
