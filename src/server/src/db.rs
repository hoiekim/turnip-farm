//! The `hoie-database` client pool and value conversion helpers.
//!
//! The server does NOT run migrations on `run()`: the harness and the
//! production container entrypoint run `turnip-farm-server migrate` first.
//! The client is created lazily via `Client::lazy` — building it opens no
//! connections — so a server with an unreachable database still starts and
//! answers `/healthz` (see `conformance/tests/boot.test.ts`).

use std::time::Duration;

use anyhow::Context as _;
use chrono::{DateTime, Months, SecondsFormat, Utc};
use hoie_database_client::{Client, Config, Timestamp, Uuid};

/// The pooled client handle route handlers share through `AppState`.
pub type DbPool = Client;

/// Default connection pool size when the URL does not pass `?pool=`.
pub const DEFAULT_POOL_SIZE: usize = 20;

/// Default TCP connect timeout when the URL does not pass `?connect_timeout=`.
pub const DB_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

fn url_has_query_param(url: &str, name: &str) -> bool {
    let Some((_, query)) = url.split_once('?') else {
        return false;
    };
    query
        .split('&')
        .any(|pair| pair.split_once('=').map_or(pair, |(k, _)| k) == name)
}

/// Parses `DATABASE_URL` into a client `Config`, applying the server's
/// default pool size and connect timeout unless the URL sets them.
pub fn parse_config(database_url: &str) -> anyhow::Result<Config> {
    let mut config = Config::from_url(database_url)
        .map_err(|e| anyhow::anyhow!("{e}"))
        .context("DATABASE_URL is not a valid hoie-database connection URL")?;
    if !url_has_query_param(database_url, "pool") {
        config.pool_size = DEFAULT_POOL_SIZE;
    }
    if !url_has_query_param(database_url, "connect_timeout") {
        config.connect_timeout = DB_CONNECT_TIMEOUT;
    }
    if !url_has_query_param(database_url, "name") {
        config.name = "turnip-farm".to_string();
    }
    Ok(config)
}

/// Builds the lazy client pool from `DATABASE_URL`. Opens no connections:
/// the first request does that, and a failure there is a per-request error,
/// not a startup failure.
pub fn create_pool(database_url: &str) -> anyhow::Result<DbPool> {
    Ok(Client::lazy(parse_config(database_url)?))
}

/// Formats a database timestamp in UTC with full microsecond precision
/// (`YYYY-MM-DDTHH:MM:SS.uuuuuuZ`), matching `to_char(..., 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"')`.
pub fn format_timestamp_us(ts: Timestamp) -> String {
    ts.to_rfc3339()
}

/// Formats a database timestamp in UTC with millisecond precision
/// (`YYYY-MM-DDTHH:MM:SS.mmmZ`), matching `to_char(..., 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"')`.
pub fn format_timestamp_ms(ts: Timestamp) -> String {
    if let Some(dt) = DateTime::<Utc>::from_timestamp_micros(ts.micros()) {
        dt.to_rfc3339_opts(SecondsFormat::Millis, true)
    } else {
        let full = ts.to_rfc3339();
        format!("{}Z", &full[..full.len().saturating_sub(4)])
    }
}

/// Converts a `Timestamp` to a `chrono::DateTime<Utc>`.
pub fn timestamp_to_chrono(ts: Timestamp) -> DateTime<Utc> {
    DateTime::<Utc>::from_timestamp_micros(ts.micros())
        .unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
}

/// Subtracts `months` calendar months from a UTC `Timestamp`, matching
/// PostgreSQL `ts - make_interval(months => n)`.
pub fn sub_calendar_months(ts: Timestamp, months: u32) -> Timestamp {
    let dt = timestamp_to_chrono(ts);
    let earlier = dt
        .checked_sub_months(Months::new(months))
        .unwrap_or(DateTime::<Utc>::UNIX_EPOCH);
    Timestamp(earlier.timestamp_micros())
}

/// Parses a UUID string into `hoie_database_client::Uuid`.
pub fn parse_db_uuid(raw: &str) -> Option<Uuid> {
    Uuid::parse(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hoie_database_client::Db;

    #[test]
    fn defaults_apply_unless_explicitly_set_in_url() {
        let plain = parse_config("database://turnip:secret@127.0.0.1:5454").unwrap();
        assert_eq!(plain.pool_size, DEFAULT_POOL_SIZE);
        assert_eq!(plain.connect_timeout, DB_CONNECT_TIMEOUT);
        assert_eq!(plain.name, "turnip-farm");

        let explicit = parse_config(
            "database://turnip:secret@127.0.0.1:5454?pool=4&connect_timeout=3&name=custom",
        )
        .unwrap();
        assert_eq!(explicit.pool_size, 4);
        assert_eq!(explicit.connect_timeout, Duration::from_secs(3));
        assert_eq!(explicit.name, "custom");
    }

    #[test]
    fn invalid_url_is_rejected_synchronously() {
        assert!(create_pool("not-a-database-url").is_err());
        assert!(create_pool("postgres://user:pass@localhost:5432/db").is_err());
    }

    #[test]
    fn timestamp_formatting_and_calendar_month_subtraction() {
        let ts = Timestamp::parse("2026-03-31T12:34:56.789123Z").unwrap();
        assert_eq!(format_timestamp_us(ts), "2026-03-31T12:34:56.789123Z");
        assert_eq!(format_timestamp_ms(ts), "2026-03-31T12:34:56.789Z");
        assert_eq!(
            format_timestamp_us(sub_calendar_months(ts, 1)),
            "2026-02-28T12:34:56.789123Z"
        );
        assert_eq!(
            format_timestamp_us(sub_calendar_months(ts, 24)),
            "2024-03-31T12:34:56.789123Z"
        );
    }

    #[tokio::test]
    async fn pool_connects_lazily_and_answers_now_when_database_is_up() {
        let url = std::env::var("TEST_DATABASE_URL")
            .unwrap_or_else(|_| "database://turnip:turnip@127.0.0.1:5454".to_string());
        let pool = create_pool(&url).expect("lazy pool builds from valid URL");
        if pool.ping().await.is_err() {
            eprintln!("skipping pool_connects_lazily_and_answers_now_when_database_is_up: no database at {url}");
            return;
        }
        let now = pool.now().await.expect("now() answers");
        assert!(now.micros() > 0);
    }
}
