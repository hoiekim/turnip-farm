//! Public vocabulary (BACKEND_DESIGN.md §7.3).
//! `GET /api/taxonomy/current` — the farm's current vocabulary, independent
//! of any model, so the app can suggest and group names before the first
//! promotion and pick up curation between promotions. Public: no session
//! (§7.1, §1.2.19); a session-bearing request is not tied to an account.
//! The per-IP rate limit (30/min, §7.2) runs in the server before routing.
//! Served with an ETag of the taxonomy_version and Cache-Control:
//! max-age=3600. Always 200: the seed migration defines version 1.

use std::collections::BTreeMap;
use std::sync::Arc;

use hoie_database_client::{Db, DbResult, KeyRange, Query, Rows};
use serde::Serialize;

use crate::errors::{ApiError, Body};
use crate::pipeline::{db_error, json_response_headers, run_handler};
use crate::server::{AppState, Request};
use hyper::Response;

/// One vocabulary entry: a canonical name and every raw that maps to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VocabularyEntry {
    pub canonical: String,
    pub aliases: Vec<String>,
}

/// One greatest-version taxonomy mapping, as the queries below return it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaxonomyRow {
    pub raw: String,
    pub canonical: String,
    pub taxonomy_version: i32,
}

/// Keeps the first row for each `raw` from a scan ordered by
/// `(raw ASC, taxonomy_version DESC)` (`label_taxonomy_lookup_idx`).
pub(crate) fn latest_taxonomy_rows(rows: Rows) -> DbResult<Vec<TaxonomyRow>> {
    let mut resolved: Vec<TaxonomyRow> = Vec::new();
    for row in rows {
        let raw: String = row.get("raw")?;
        if resolved.last().is_some_and(|prev| prev.raw == raw) {
            continue;
        }
        resolved.push(TaxonomyRow {
            raw,
            canonical: row.get("canonical")?,
            taxonomy_version: row.get("taxonomy_version")?,
        });
    }
    Ok(resolved)
}

/// Assemble the vocabulary from greatest-version taxonomy mappings, one
/// row per raw string. Each raw resolves through its greatest
/// taxonomy_version mapping (§3 "renames resolve forward": a rename adds,
/// at the new version, a row for every raw that mapped to the old canonical
/// pointing at the new one), then raws group by canonical. Entries and
/// aliases sort ascending, so the body is deterministic.
pub fn build_vocabulary(rows: &[TaxonomyRow]) -> Vec<VocabularyEntry> {
    let mut by_canonical: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for row in rows {
        by_canonical.entry(row.canonical.as_str()).or_default().push(row.raw.as_str());
    }
    by_canonical
        .into_iter()
        .map(|(canonical, mut aliases)| {
            aliases.sort_unstable();
            VocabularyEntry {
                canonical: canonical.to_string(),
                aliases: aliases.into_iter().map(str::to_string).collect(),
            }
        })
        .collect()
}

/// `GET /api/taxonomy/current` — the current vocabulary.
pub async fn handle_get_taxonomy_current(
    state: Arc<AppState>,
    _request: Request,
) -> Response<Body> {
    run_handler(get_taxonomy_current(state)).await
}

async fn get_taxonomy_current(state: Arc<AppState>) -> Result<Response<Body>, ApiError> {
    // One query: scan `label_taxonomy_lookup_idx` (`raw ASC, taxonomy_version DESC`)
    // and keep the first row per raw. The current version is the max over them —
    // every table row belongs to some raw, so the max over greatest-version rows
    // is the max over the table (§1.2.8).
    let rows = state
        .pool
        .query(
            Query::table("label_taxonomy")
                .index("label_taxonomy_lookup_idx", KeyRange::all())
                .columns(["raw", "canonical", "taxonomy_version"]),
        )
        .await
        .map_err(db_error)?;
    let rows = latest_taxonomy_rows(rows).map_err(db_error)?;
    // The seed migration defines version 1, so the table is never empty
    // (§7.3). Over no rows the version is null with an ETag of
    // "-Infinity", kept as is (conformance/harness/header-policy.ts pins
    // it) rather than inventing a version.
    let version = rows.iter().map(|row| row.taxonomy_version).max();
    let (version_json, etag) = match version {
        Some(version) => (
            serde_json::json!(version),
            format!("\"{version}\""),
        ),
        None => (serde_json::Value::Null, "\"-Infinity\"".to_string()),
    };
    Ok(json_response_headers(
        http::StatusCode::OK,
        serde_json::json!({
            "taxonomy_version": version_json,
            "vocabulary": build_vocabulary(&rows),
        }),
        &[("etag", &etag), ("cache-control", "max-age=3600")],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(pairs: &[(&str, &str, i32)]) -> Vec<TaxonomyRow> {
        pairs
            .iter()
            .map(|(raw, canonical, version)| TaxonomyRow {
                raw: (*raw).to_string(),
                canonical: (*canonical).to_string(),
                taxonomy_version: *version,
            })
            .collect()
    }

    #[test]
    fn vocabulary_groups_by_canonical_and_sorts() {
        let vocabulary = build_vocabulary(&rows(&[
            ("corkscrew", "cork", 1),
            ("cork", "cork", 1),
            ("cartfull", "cartfull", 1),
            ("gainer", "gainer", 1),
        ]));
        assert_eq!(
            vocabulary,
            vec![
                VocabularyEntry {
                    canonical: "cartfull".to_string(),
                    aliases: vec!["cartfull".to_string()],
                },
                VocabularyEntry {
                    canonical: "cork".to_string(),
                    aliases: vec!["cork".to_string(), "corkscrew".to_string()],
                },
                VocabularyEntry {
                    canonical: "gainer".to_string(),
                    aliases: vec!["gainer".to_string()],
                },
            ]
        );
    }

    #[test]
    fn a_rename_repoints_the_raw_to_the_new_canonical() {
        // The query hands the handler greatest-version rows only, so a v2
        // rename arrives as ("corkscrew", "corkflip") and "cork" alone.
        let vocabulary = build_vocabulary(&rows(&[
            ("cork", "cork", 1),
            ("corkscrew", "corkflip", 2),
        ]));
        assert_eq!(
            vocabulary,
            vec![
                VocabularyEntry {
                    canonical: "cork".to_string(),
                    aliases: vec!["cork".to_string()],
                },
                VocabularyEntry {
                    canonical: "corkflip".to_string(),
                    aliases: vec!["corkscrew".to_string()],
                },
            ]
        );
    }
}
