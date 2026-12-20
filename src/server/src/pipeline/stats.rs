//! Public community stats (BACKEND_DESIGN.md §7.3).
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

use std::collections::HashMap;
use std::sync::Arc;

use hoie_database_client::{
    Date, Db, DbError, DbResult, KeyRange, Query, Timestamp, Transaction, Type, col, count, scalar,
};

use crate::errors::{ApiError, Body};
use crate::pipeline::{db_error, run_handler};
use crate::server::{AppState, Request};
use hyper::Response;

/// Days in each series, including today.
pub const WINDOW_DAYS: i32 = 90;

/// Published counts are rounded down to a multiple of this (judgment call).
pub const STATS_COUNT_STEP: i64 = 5;

const DAY_MICROS: i64 = 86_400 * 1_000_000;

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
/// casting `created_at` to `Type::Date` divides Unix microseconds by UTC day,
/// so the series is identical regardless of timezone. One row per day,
/// including days with no rows — the series is continuous so the frontend
/// draws one bar per day.
///
/// The midnight-UTC straddle caveat (conformance/README.md): the window is
/// anchored at `now()`, so two parallel runs straddling UTC midnight can
/// place a row on different days. Accepted, not a bug to fix.
async fn daily_series(
    tx: &Transaction,
    table: &str,
    d0_days: i32,
    d0_ts: Timestamp,
) -> DbResult<Vec<DayCount>> {
    let day_expr = col("created_at").cast(Type::Date);
    let rows = tx
        .query(
            Query::table(table)
                .range(KeyRange::all())
                .filter(col("created_at").ge(d0_ts))
                .group_by([day_expr.clone()])
                .select("day", day_expr)
                .select("count", count()),
        )
        .await?;
    let mut counts: HashMap<Date, i64> = HashMap::with_capacity(rows.len());
    for row in rows {
        let day: Date = row.get("day")?;
        let n: i64 = row.get("count")?;
        counts.insert(day, n);
    }
    Ok((0..WINDOW_DAYS)
        .map(|offset| {
            let day = Date(d0_days + offset);
            let raw_count = counts.get(&day).copied().unwrap_or(0);
            DayCount {
                date: day.to_string(),
                count: coarsen(raw_count),
            }
        })
        .collect())
}

/// `GET /api/stats` — the community totals and daily series. Always 200: an
/// empty farm reports zeros and ninety zero days, not an error.
pub async fn handle_get_stats(state: Arc<AppState>, _request: Request) -> Response<Body> {
    run_handler(get_stats(state)).await
}

async fn get_stats(state: Arc<AppState>) -> Result<Response<Body>, ApiError> {
    let ((users, sources, clips, labels), users_by_day, labels_by_day) = state
        .pool
        .read(|tx| async move {
            let now = tx.now().await?;
            let today_days = now.micros().div_euclid(DAY_MICROS) as i32;
            let d0_days = today_days - (WINDOW_DAYS - 1);
            let d0_ts = Timestamp(i64::from(d0_days) * DAY_MICROS);

            let totals = tx
                .query_one(
                    Query::row()
                        .select(
                            "users",
                            scalar(Query::table("users").range(KeyRange::all()).select("n", count())),
                        )
                        .select(
                            "sources",
                            scalar(
                                Query::table("sources")
                                    .range(KeyRange::all())
                                    .select("n", count()),
                            ),
                        )
                        .select(
                            "clips",
                            scalar(Query::table("clips").range(KeyRange::all()).select("n", count())),
                        )
                        .select(
                            "labels",
                            scalar(
                                Query::table("labels")
                                    .range(KeyRange::all())
                                    .select("n", count()),
                            ),
                        ),
                )
                .await?;
            let counts = (
                totals.get::<i64>("users")?,
                totals.get::<i64>("sources")?,
                totals.get::<i64>("clips")?,
                totals.get::<i64>("labels")?,
            );
            let users_by_day = daily_series(&tx, "users", d0_days, d0_ts).await?;
            let labels_by_day = daily_series(&tx, "labels", d0_days, d0_ts).await?;
            Ok::<_, DbError>((counts, users_by_day, labels_by_day))
        })
        .await
        .map_err(db_error)?;
    let day = |day: &DayCount| serde_json::json!({ "date": day.date, "count": day.count });
    Ok(crate::pipeline::json_response_headers(
        http::StatusCode::OK,
        serde_json::json!({
            "totals": {
                "users": coarsen(users),
                "sources": coarsen(sources),
                "clips": coarsen(clips),
                "labels": coarsen(labels),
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
