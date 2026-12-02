//! Public community stats (`src/stats.ts`, BACKEND_DESIGN.md §7.3).
//! `GET /api/stats` — aggregate-only totals and daily series for the public
//! site's stats section: user signups and labeling contributions over the
//! last 90 UTC days. Public: no session (§7.1, §1.2.19); the per-IP rate
//! limit runs in the server before routing. Served with Cache-Control:
//! max-age=60 and no ETag — the payload has no single version to hash, and
//! counts move slowly.
//!
//! Aggregate-only by construction: the queries count rows and bucket by
//! day. They never join source_attribution or any other per-account link,
//! so no response can tie a contribution to an account (§1, §1.2.17).
//! Counts include every row, quarantined or not: this is community
//! activity, not the training set, so §6's quarantine exclusion does not
//! apply.
//!
//! Small counts are not published exactly (§1.2.26): every count, totals
//! included, is rounded down to a multiple of `STATS_COUNT_STEP`, so a day
//! with 1–4 signups or labels reads 0 and nobody can tell from the series,
//! or from the totals moving, when one person signed up or labeled.

use std::sync::Arc;

use crate::errors::{ApiError, Body};
use crate::pipeline::{checkout, db_error, run_handler};
use crate::server::{AppState, Request};
use hyper::Response;

/// Days in each series, including today.
pub const WINDOW_DAYS: i32 = 90;

/// Published counts are rounded down to a multiple of this (judgment call).
pub const STATS_COUNT_STEP: i64 = 5;

/// Rounds a count down to a multiple of `STATS_COUNT_STEP`, so 1–4 reads 0.
pub fn coarsen(count: i64) -> i64 {
    count.div_euclid(STATS_COUNT_STEP) * STATS_COUNT_STEP
}

/// One day of a series.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DayCount {
    pub date: String,
    pub count: i64,
}

/// The 90 UTC days ending today, for one table. Bucketing is UTC-explicit:
/// `(created_at AT TIME ZONE 'UTC')::date`, so the series is identical
/// regardless of the session timezone. One row per day, including days with
/// no rows — the series is continuous so the frontend draws one bar per day.
///
/// The midnight-UTC straddle caveat (conformance/README.md): the window is
/// anchored at `now()`, so two parallel runs straddling UTC midnight can
/// place a row on different days. Accepted, not a bug to fix.
async fn daily_series(
    client: &deadpool_postgres::Client,
    table: &str,
) -> Result<Vec<DayCount>, ApiError> {
    // The table name is never interpolated from input: the caller passes one
    // of two literals, following the Bun code's written-out queries.
    // `INTERVAL '1 day' * $1` infers the parameter as float8 (the only
    // `interval * <n>` operator), so the span is bound as an f64.
    let span = (WINDOW_DAYS - 1) as f64;
    let sql = format!(
        "WITH bounds AS ( \
           SELECT (now() AT TIME ZONE 'UTC')::date - INTERVAL '1 day' * $1 AS d0 \
         ), \
         days AS ( \
           SELECT generate_series(d0, d0 + INTERVAL '1 day' * $1, INTERVAL '1 day')::date AS day \
           FROM bounds \
         ) \
         SELECT to_char(days.day, 'YYYY-MM-DD') AS date, COUNT(t.id)::int AS count \
         FROM days \
         LEFT JOIN {table} t ON (t.created_at AT TIME ZONE 'UTC')::date = days.day \
         GROUP BY days.day \
         ORDER BY days.day ASC"
    );
    let rows = client.query(&sql, &[&span]).await.map_err(db_error)?;
    Ok(rows
        .iter()
        .map(|row| DayCount {
            date: row.get("date"),
            count: coarsen(row.get::<_, i32>("count") as i64),
        })
        .collect())
}

/// `GET /api/stats` — the community totals and daily series. Always 200: an
/// empty farm reports zeros and ninety zero days, not an error.
pub async fn handle_get_stats(state: Arc<AppState>, _request: Request) -> Response<Body> {
    run_handler(get_stats(state)).await
}

async fn get_stats(state: Arc<AppState>) -> Result<Response<Body>, ApiError> {
    let client = checkout(&state.pool).await?;
    let totals = client
        .query_one(
            "SELECT (SELECT COUNT(*)::int FROM users) AS users, \
                    (SELECT COUNT(*)::int FROM sources) AS sources, \
                    (SELECT COUNT(*)::int FROM clips) AS clips, \
                    (SELECT COUNT(*)::int FROM labels) AS labels",
            &[],
        )
        .await
        .map_err(db_error)?;
    let users_by_day = daily_series(&client, "users").await?;
    let labels_by_day = daily_series(&client, "labels").await?;
    let day = |day: &DayCount| serde_json::json!({ "date": day.date, "count": day.count });
    Ok(crate::pipeline::json_response_headers(
        http::StatusCode::OK,
        serde_json::json!({
            "totals": {
                "users": coarsen(totals.get::<_, i32>("users") as i64),
                "sources": coarsen(totals.get::<_, i32>("sources") as i64),
                "clips": coarsen(totals.get::<_, i32>("clips") as i64),
                "labels": coarsen(totals.get::<_, i32>("labels") as i64),
            },
            "users_by_day": users_by_day.iter().map(day).collect::<Vec<_>>(),
            "labels_by_day": labels_by_day.iter().map(day).collect::<Vec<_>>(),
        }),
        &[("cache-control", "max-age=60")],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    #[test]
    fn coarsen_rounds_down_to_multiples_of_five() {
        assert_eq!(coarsen(0), 0);
        assert_eq!(coarsen(1), 0);
        assert_eq!(coarsen(4), 0);
        assert_eq!(coarsen(5), 5);
        assert_eq!(coarsen(9), 5);
        assert_eq!(coarsen(10), 10);
        assert_eq!(coarsen(13), 10);
        assert_eq!(coarsen(100), 100);
    }

    /// The 90-day window the SQL builds, computed in Rust: 89 days back
    /// from today's UTC date through today, one entry per day, ascending.
    /// (The SQL itself is exercised by the conformance suite; this pins the
    /// window arithmetic the query must reproduce.)
    #[test]
    fn the_window_is_ninety_utc_days_ending_today() {
        let today = Utc::now().date_naive();
        let first = today - chrono::Duration::days((WINDOW_DAYS - 1) as i64);
        let days: Vec<_> = (0..WINDOW_DAYS)
            .map(|i| first + chrono::Duration::days(i as i64))
            .collect();
        assert_eq!(days.len(), 90);
        assert_eq!(*days.first().unwrap(), first);
        assert_eq!(*days.last().unwrap(), today);
        // Consecutive days, no gaps.
        for pair in days.windows(2) {
            assert_eq!(pair[1] - pair[0], chrono::Duration::days(1));
        }
    }
}
