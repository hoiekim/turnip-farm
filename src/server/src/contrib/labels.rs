//! Vocabulary-only labels (BACKEND_DESIGN.md §1.2.25, §7.3), plus the
//! training export (§6, §7.3). Clip writes accept only names in
//! label_taxonomy (422 UNKNOWN_LABEL), so no free text reaches `labels`. A
//! name the vocabulary lacks goes to POST /api/labels/candidates instead:
//! kept for 30 days, counted per account by an HMAC of the account id under
//! a server key, and promoted into the taxonomy by the maintainer. Two
//! names an app user marks as one trick go to POST /api/labels/synonyms
//! (§1.2.29), kept the same way.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{DateTime, NaiveDate, NaiveDateTime};
use hmac::{Hmac, Mac};
use hoie_database_client::{
    Db, DbError, Insert, KeyRange, Query, Timestamp, Uuid, col, exists, greatest, list, val,
};
use http::StatusCode;
use hyper::Response;
use serde_json::{json, Value};
use sha2::Sha256;

use crate::db::format_timestamp_us;
use crate::errors::{ApiError, Body, ErrorCode};
use crate::server::{AppState, Request, MAX_JSON_BODY_BYTES};

use super::validate::{collapse_ascii_whitespace, js_len, normalize_name, trim_ascii_whitespace};
use super::{
    authenticate_client, authenticate_pipeline, db_error, empty_response, heavy_jobs, invalid,
    parse_body_lenient, pool, take_user_rate_limit,
};

/// Candidate names expire this long after an account first submits them.
pub const LABEL_CANDIDATE_TTL_DAYS: u32 = 30;
/// Most names one POST /api/labels/candidates may carry.
pub const MAX_CANDIDATES_PER_REQUEST: usize = 20;
/// Longest candidate name, in characters after trimming.
pub const MAX_CANDIDATE_LENGTH: usize = 64;
/// Most pairs one POST /api/labels/synonyms may carry.
pub const MAX_SYNONYMS_PER_REQUEST: usize = 20;

/// The fewest distinct contributors a trick needs before turnip-ml trains
/// on it (§1.2.27). 0 turns the hold-back off: every trick trains. Off
/// while traffic is too low for any trick to reach 5; raise it to turn
/// the hold-back back on.
pub const HOLD_BACK_MIN_CONTRIBUTORS: i32 = 0;

/// A page is 10,000 rows in production (§7.3).
pub const EXPORT_PAGE_LIMIT: i64 = 10_000;

// ---------------------------------------------------------------------------
// Vocabulary
// ---------------------------------------------------------------------------

/// The vocabulary, normalized: every raw string and every canonical name
/// in label_taxonomy, at any version. A canonical counts even with no raw
/// row of its own, since the app lists it.
pub async fn vocabulary(state: &AppState) -> Result<HashSet<String>, ApiError> {
    let rows = pool(state)
        .query(
            Query::table("label_taxonomy")
                .whole()
                .columns(["raw", "canonical"]),
        )
        .await
        .map_err(db_error)?;
    let mut vocab = HashSet::with_capacity(rows.len() * 2);
    for row in &rows {
        let raw: String = row.get("raw").map_err(db_error)?;
        let canonical: String = row.get("canonical").map_err(db_error)?;
        vocab.insert(normalize_name(&raw));
        vocab.insert(normalize_name(&canonical));
    }
    Ok(vocab)
}

/// The names, in order and without duplicates, whose normalized form the
/// vocabulary lacks.
pub fn unknown_names(vocab: &HashSet<String>, names: &[&str]) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for name in names {
        if vocab.contains(&normalize_name(name)) {
            continue;
        }
        if seen.insert((*name).to_string()) {
            out.push((*name).to_string());
        }
    }
    out
}

pub fn unknown_label_response(names: Vec<String>, details: Value) -> ApiError {
    let mut details = details.as_object().cloned().unwrap_or_default();
    details.insert("field".to_string(), Value::String("labels".to_string()));
    details.insert(
        "names".to_string(),
        Value::Array(names.iter().map(|n| Value::String(n.clone())).collect()),
    );
    ApiError::with_details(
        ErrorCode::UnknownLabel,
        format!("Not in the vocabulary: {}", names.join(", ")),
        Value::Object(details),
    )
}

/// A raw name and the canonical it resolves to now, both as stored.
#[derive(Debug, Clone)]
struct Mapping {
    raw: String,
    canonical: String,
}

/// The vocabulary as it stands, resolved as the export resolves a label
/// name (§6): each normalized raw through its
/// greatest-version mapping (§3 "renames resolve forward"), and each
/// normalized canonical at any version that no raw spells, mapped to
/// itself.
async fn current_mappings(state: &AppState) -> Result<Vec<Mapping>, ApiError> {
    let rows = pool(state)
        .query(
            Query::table("label_taxonomy")
                .whole()
                .columns(["raw", "canonical"])
                .order_by(col("taxonomy_version").desc())
                .order_by(col("raw").asc()),
        )
        .await
        .map_err(db_error)?;
    let mut pairs = Vec::with_capacity(rows.len());
    for row in &rows {
        let raw: String = row.get("raw").map_err(db_error)?;
        let canonical: String = row.get("canonical").map_err(db_error)?;
        pairs.push((raw, canonical));
    }
    Ok(mappings_from_pairs(&pairs))
}

/// Expects `(raw, canonical)` pairs ordered by `taxonomy_version DESC, raw ASC`.
fn mappings_from_pairs(pairs: &[(String, String)]) -> Vec<Mapping> {
    let mut by_raw: HashMap<String, Mapping> = HashMap::new();
    let mut canonicals: HashMap<String, String> = HashMap::new();
    let mut ordered: Vec<Mapping> = Vec::new();
    for (raw, canonical) in pairs {
        let raw_key = normalize_name(raw);
        if let std::collections::hash_map::Entry::Vacant(entry) = by_raw.entry(raw_key) {
            let mapping = Mapping {
                raw: raw.clone(),
                canonical: canonical.clone(),
            };
            entry.insert(mapping.clone());
            ordered.push(mapping);
        }
        let canonical_key = normalize_name(canonical);
        canonicals
            .entry(canonical_key)
            .or_insert_with(|| canonical.clone());
    }
    // Canonicals no raw spells, mapped to themselves. Order is unspecified
    // (a HashMap walk); only the mapping matters, never the order.
    for (key, canonical) in &canonicals {
        if !by_raw.contains_key(key) {
            ordered.push(Mapping {
                raw: canonical.clone(),
                canonical: canonical.clone(),
            });
        }
    }
    ordered
}

/// Normalized name → the normalized canonical it resolves to now.
fn resolver(mappings: &[Mapping]) -> HashMap<String, String> {
    mappings
        .iter()
        .map(|m| (normalize_name(&m.raw), normalize_name(&m.canonical)))
        .collect()
}

/// Normalized name → the stored canonical spelling it resolves to now.
fn canonical_resolver(mappings: &[Mapping]) -> HashMap<String, String> {
    mappings
        .iter()
        .map(|m| (normalize_name(&m.raw), m.canonical.clone()))
        .collect()
}

// ---------------------------------------------------------------------------
// Candidate HMAC
// ---------------------------------------------------------------------------

/// The HMAC key for candidate counts, derived from the 32-byte
/// APPLE_REFRESH_TOKEN_KEY with HKDF-SHA-256 under its own label, so the
/// farm needs no second secret and the two uses never share a key.
/// HKDF is implemented directly on `hmac` (extract with an all-zero salt,
/// expand one block) — no extra dependency.
pub fn derive_candidate_key(secret: &[u8; 32]) -> [u8; 32] {
    // HKDF-Extract: PRK = HMAC-SHA-256(salt = 32 zero bytes, IKM).
    let mut extract = Hmac::<Sha256>::new_from_slice(&[0u8; 32]).expect("HMAC takes any key");
    extract.update(secret);
    let prk = extract.finalize().into_bytes();
    // HKDF-Expand: T(1) = HMAC-SHA-256(PRK, info || 0x01).
    let mut expand = Hmac::<Sha256>::new_from_slice(&prk).expect("HMAC takes any key");
    expand.update(b"turnip-farm label candidates v1");
    expand.update(&[0x01]);
    expand.finalize().into_bytes().into()
}

/// Lowercase hex HMAC-SHA-256 of the account id: the only account trace on
/// a candidate.
pub fn candidate_account_hash(key: &[u8; 32], user_id: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key");
    mac.update(user_id.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

/// A candidate name as sent: trimmed of ASCII whitespace with inner runs
/// collapsed to one space, so "back  flip" and "back flip" count as one
/// name. `None` when not a string, blank, or longer than
/// MAX_CANDIDATE_LENGTH.
fn read_candidate_name(value: &Value) -> Option<String> {
    let s = value.as_str()?;
    let name = collapse_ascii_whitespace(trim_ascii_whitespace(s));
    if name.is_empty() || js_len(&name) > MAX_CANDIDATE_LENGTH {
        return None;
    }
    Some(name)
}

// POST /api/labels/candidates {"names": [string]} → 202.
pub async fn handle_post_label_candidates(state: Arc<AppState>, mut req: Request) -> Response<Body> {
    let user_id = match authenticate_client(&state, &req).await {
        Ok(user_id) => user_id,
        Err(response) => return response,
    };
    if let Some(limited) = take_user_rate_limit(&state, &user_id) {
        return limited;
    }

    let body = match parse_body_lenient(&mut req, MAX_JSON_BODY_BYTES).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    let raw = body.as_ref().and_then(|b| b.get("names"));
    let Some(names_raw) = raw.and_then(Value::as_array) else {
        return invalid(
            format!("names must be an array of 1 to {MAX_CANDIDATES_PER_REQUEST} strings"),
            json!({ "field": "names" }),
        )
        .into_response();
    };
    if names_raw.is_empty() || names_raw.len() > MAX_CANDIDATES_PER_REQUEST {
        return invalid(
            format!("names must be an array of 1 to {MAX_CANDIDATES_PER_REQUEST} strings"),
            json!({ "field": "names" }),
        )
        .into_response();
    }
    let mut names: Vec<String> = Vec::with_capacity(names_raw.len());
    for (i, raw_name) in names_raw.iter().enumerate() {
        let Some(name) = read_candidate_name(raw_name) else {
            return invalid(
                format!(
                    "names[{i}] must be a non-empty string of at most {MAX_CANDIDATE_LENGTH} characters"
                ),
                json!({ "field": "names", "index": i }),
            )
            .into_response();
        };
        names.push(name);
    }

    // A name already in the vocabulary needs no candidate.
    let vocab = match vocabulary(&state).await {
        Ok(vocab) => vocab,
        Err(error) => return error.into_response(),
    };
    let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let fresh = unknown_names(&vocab, &name_refs);
    let account_hash = candidate_account_hash(
        &derive_candidate_key(&state.config.apple.refresh_token_key),
        &user_id,
    );
    let db = pool(&state);
    for name in &fresh {
        if let Err(error) = db
            .insert(
                Insert::into("label_candidates")
                    .set("name", name.as_str())
                    .set("account_hash", account_hash.as_str())
                    .on_conflict_do_nothing_on("label_candidates_name_account_uniq"),
            )
            .await
        {
            return db_error(error).into_response();
        }
    }
    empty_response(StatusCode::ACCEPTED)
}

// POST /api/labels/synonyms {"synonyms": [{"name": string, "same_as": string}]} → 202.
pub async fn handle_post_label_synonyms(state: Arc<AppState>, mut req: Request) -> Response<Body> {
    let user_id = match authenticate_client(&state, &req).await {
        Ok(user_id) => user_id,
        Err(response) => return response,
    };
    if let Some(limited) = take_user_rate_limit(&state, &user_id) {
        return limited;
    }

    let body = match parse_body_lenient(&mut req, MAX_JSON_BODY_BYTES).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    let raw = body.as_ref().and_then(|b| b.get("synonyms"));
    let Some(pairs_raw) = raw.and_then(Value::as_array) else {
        return invalid(
            format!(
                "synonyms must be an array of 1 to {MAX_SYNONYMS_PER_REQUEST} {{name, same_as}} objects"
            ),
            json!({ "field": "synonyms" }),
        )
        .into_response();
    };
    if pairs_raw.is_empty() || pairs_raw.len() > MAX_SYNONYMS_PER_REQUEST {
        return invalid(
            format!(
                "synonyms must be an array of 1 to {MAX_SYNONYMS_PER_REQUEST} {{name, same_as}} objects"
            ),
            json!({ "field": "synonyms" }),
        )
        .into_response();
    }
    let mut pairs: Vec<(String, String)> = Vec::with_capacity(pairs_raw.len());
    for (i, entry) in pairs_raw.iter().enumerate() {
        let obj = entry.as_object();
        let name = obj
            .and_then(|o| o.get("name"))
            .and_then(read_candidate_name);
        let same_as = obj
            .and_then(|o| o.get("same_as"))
            .and_then(read_candidate_name);
        let valid = match (&name, &same_as) {
            (Some(name), Some(same_as)) => normalize_name(name) != normalize_name(same_as),
            _ => false,
        };
        if !valid {
            return invalid(
                format!(
                    "synonyms[{i}] must have two different names of 1 to {MAX_CANDIDATE_LENGTH} characters"
                ),
                json!({ "field": "synonyms", "index": i }),
            )
            .into_response();
        }
        pairs.push((name.unwrap(), same_as.unwrap()));
    }

    // A pair the vocabulary already resolves to one trick needs no candidate.
    let mappings = match current_mappings(&state).await {
        Ok(mappings) => mappings,
        Err(error) => return error.into_response(),
    };
    let resolve = resolver(&mappings);
    let account_hash = candidate_account_hash(
        &derive_candidate_key(&state.config.apple.refresh_token_key),
        &user_id,
    );
    let db = pool(&state);
    for (name, same_as) in &pairs {
        let trick = resolve.get(&normalize_name(name));
        if trick.is_some() && trick == resolve.get(&normalize_name(same_as)) {
            continue;
        }
        if let Err(error) = db
            .insert(
                Insert::into("synonym_candidates")
                    .set("name", name.as_str())
                    .set("same_as", same_as.as_str())
                    .set("account_hash", account_hash.as_str())
                    .on_conflict_do_nothing_on("synonym_candidates_pair_account_uniq"),
            )
            .await
        {
            return db_error(error).into_response();
        }
    }
    empty_response(StatusCode::ACCEPTED)
}

// ---------------------------------------------------------------------------
// Training export
// ---------------------------------------------------------------------------

/// Opaque cursor: base64url of the JSON triple. The pipeline treats it as
/// opaque. `row_cursor` is formatted at full microsecond precision:
/// updated_at comes from now(), and a millisecond timestamp would truncate
/// it, so the keyset predicate would match the page's last row again.
pub fn encode_cursor(row_cursor: &str, clip_id: &str, trick_name: &str) -> String {
    let text = serde_json::to_string(&[row_cursor, clip_id, trick_name])
        .expect("a cursor triple serializes");
    URL_SAFE_NO_PAD.encode(text.as_bytes())
}

struct Cursor {
    row_cursor: String,
    clip_id: String,
    trick_name: String,
}

fn decode_cursor(since: &str) -> Option<Cursor> {
    let bytes = URL_SAFE_NO_PAD
        .decode(since)
        .or_else(|_| {
            use base64::engine::general_purpose::URL_SAFE;
            URL_SAFE.decode(since)
        })
        .ok()?;
    let parsed: Value = serde_json::from_slice(&bytes).ok()?;
    let items = parsed.as_array()?;
    if items.len() != 3 {
        return None;
    }
    let iso = items[0].as_str()?;
    parse_cursor_timestamp(iso)?;
    let clip_id = items[1].as_str()?;
    if !super::validate::is_uuid(clip_id) {
        return None;
    }
    let trick_name = items[2].as_str()?;
    if trick_name.is_empty() {
        return None;
    }
    Some(Cursor {
        row_cursor: iso.to_string(),
        clip_id: clip_id.to_string(),
        trick_name: trick_name.to_string(),
    })
}

/// Parses an ISO 8601 date or date-time into a database `Timestamp`. The
/// cursors the server mints are RFC 3339 with microseconds; anything else
/// is rejected.
fn parse_cursor_timestamp(s: &str) -> Option<Timestamp> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(Timestamp(dt.timestamp_micros()));
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f") {
        return Some(Timestamp(ndt.and_utc().timestamp_micros()));
    }
    if let Ok(nd) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return nd
            .and_hms_opt(0, 0, 0)
            .map(|ndt| Timestamp(ndt.and_utc().timestamp_micros()));
    }
    None
}

/// Parses the `since` query parameter: `key=value&...`, percent-decoded,
/// `+` as space.
fn query_param(query: &str, name: &str) -> Option<String> {
    for pair in query.split('&') {
        let (key, value) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        if key == name {
            return Some(percent_decode(value));
        }
    }
    None
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Percent-decodes `input`, treating `+` as a space (query-string form).
/// Malformed `%` sequences are left as-is.
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => match (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                (Some(h), Some(l)) => {
                    out.push(h * 16 + l);
                    i += 3;
                }
                _ => {
                    out.push(bytes[i]);
                    i += 1;
                }
            },
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

// GET /api/labels/export?since= — training pull (service key).
pub async fn handle_get_labels_export(state: Arc<AppState>, req: Request) -> Response<Body> {
    if let Some(response) = authenticate_pipeline(&state, &req) {
        return response;
    }
    let since_raw = query_param(&req.query, "since");
    let cursor = if let Some(since) = since_raw.filter(|s| !s.is_empty()) {
        match decode_cursor(&since) {
            Some(decoded) => Some(decoded),
            None => {
                return invalid(
                    "since must be the opaque cursor from a previous next_cursor",
                    json!({}),
                )
                .into_response();
            }
        }
    } else {
        None
    };
    export_page(&state, cursor).await
}

async fn export_page(state: &AppState, cursor: Option<Cursor>) -> Response<Body> {
    // The heavy job serializes this with the ingest worker's peaks.
    let _heavy = heavy_jobs().clone().acquire_owned().await;
    let cursor_key = cursor.map(|c| {
        let ts = parse_cursor_timestamp(&c.row_cursor)
            .expect("the export cursor holds a validated timestamp");
        let clip_uuid =
            Uuid::parse(&c.clip_id).expect("the export cursor holds a validated UUID");
        (ts, clip_uuid, c.trick_name)
    });

    let snapshot = pool(state)
        .read(|tx| async move {
            // The whole label_taxonomy table, not just the versions present in rows.
            let tax_rows = tx
                .query(
                    Query::table("label_taxonomy")
                        .whole()
                        .columns(["raw", "canonical", "taxonomy_version"])
                        .order_by(col("taxonomy_version").asc())
                        .order_by(col("raw").asc()),
                )
                .await?;
            let mut tax_entries: Vec<(String, String, i64)> = Vec::with_capacity(tax_rows.len());
            for r in &tax_rows {
                tax_entries.push((
                    r.get::<String>("raw")?,
                    r.get::<String>("canonical")?,
                    r.get::<i64>("taxonomy_version")?,
                ));
            }
            let taxonomy: Vec<Value> = tax_entries
                .iter()
                .map(|(raw, canonical, version)| {
                    json!({
                        "raw": raw,
                        "canonical": canonical,
                        "taxonomy_version": version,
                    })
                })
                .collect();

            // Resolve trick names through the greatest-version taxonomy mapping.
            tax_entries.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
            let pairs: Vec<(String, String)> = tax_entries
                .into_iter()
                .map(|(raw, canonical, _)| (raw, canonical))
                .collect();
            let canonical_lookup = canonical_resolver(&mappings_from_pairs(&pairs));

            let row_cursor_expr = greatest([
                col("s.updated_at"),
                col("c.updated_at"),
                col("l.updated_at"),
            ]);
            let not_quarantined = exists(
                Query::table("data_quarantine")
                    .alias("q")
                    .index("data_quarantine_open_uniq", KeyRange::eq([col("s.id")]))
                    .filter(col("q.resolved_at").is_null()),
            )
            .not();

            let mut export_query = Query::table("sources")
                .alias("s")
                .range(KeyRange::all())
                .filter(col("s.sha256").is_not_null())
                .filter(not_quarantined.clone())
                .join(
                    Query::table("clips")
                        .alias("c")
                        .index("clips_source_id_idx", KeyRange::eq([col("s.id")])),
                )
                .join(
                    Query::table("labels")
                        .alias("l")
                        .index("labels_clip_trick_uniq", KeyRange::eq([col("c.id")])),
                )
                .select("source_id", col("s.id"))
                .select("r2_key", col("s.r2_key"))
                .select("blob_sha256", col("s.sha256"))
                .select("pose_engine", col("s.pose_engine"))
                .select("holdout", col("s.holdout"))
                .select("clip_id", col("c.id"))
                .select("start_frame", col("c.start_frame"))
                .select("end_frame", col("c.end_frame"))
                .select("proposal_model_version", col("c.proposal_model_version"))
                .select("suggested_names", col("c.suggested_names"))
                .select("suggestions_withheld", col("c.suggestions_withheld"))
                .select("trick_name", col("l.trick_name"))
                .select("origin", col("l.origin"))
                .select("taxonomy_version", col("l.taxonomy_version"))
                .select("row_cursor", row_cursor_expr.clone())
                .order_by(row_cursor_expr.clone().asc())
                .order_by(col("c.id").asc())
                .order_by(col("l.trick_name").asc())
                .limit(EXPORT_PAGE_LIMIT as u64);

            if let Some((cursor_ts, cursor_uuid, cursor_trick)) = cursor_key {
                export_query = export_query.filter(
                    list([row_cursor_expr, col("c.id"), col("l.trick_name")]).gt(list([
                        val(cursor_ts),
                        val(cursor_uuid),
                        val(cursor_trick),
                    ])),
                );
            }

            let fetched = tx.query(export_query).await?;
            let mut rows: Vec<Value> = Vec::with_capacity(fetched.len());
            let mut last: Option<(String, String, String)> = None;
            for r in &fetched {
                let row_cursor_iso = format_timestamp_us(r.get::<Timestamp>("row_cursor")?);
                let clip_id = r.get::<Uuid>("clip_id")?.to_string();
                let trick_name: String = r.get("trick_name")?;
                let canonical = canonical_lookup.get(&normalize_name(&trick_name)).cloned();
                last = Some((row_cursor_iso, clip_id.clone(), trick_name.clone()));
                rows.push(json!({
                    "source_id": r.get::<String>("source_id")?,
                    "r2_key": r.get::<String>("r2_key")?,
                    "blob_sha256": r.get::<Option<String>>("blob_sha256")?,
                    "pose_engine": r.get::<String>("pose_engine")?,
                    "holdout": r.get::<bool>("holdout")?,
                    "clip_id": clip_id,
                    "start_frame": r.get::<i64>("start_frame")?,
                    "end_frame": r.get::<i64>("end_frame")?,
                    "proposal_model_version": r.get::<Option<String>>("proposal_model_version")?,
                    "suggested_names": r.get::<Vec<String>>("suggested_names")?,
                    "suggestions_withheld": r.get::<bool>("suggestions_withheld")?,
                    "trick_name": trick_name,
                    "canonical": canonical,
                    "origin": r.get::<String>("origin")?,
                    "taxonomy_version": r.get::<i64>("taxonomy_version")?,
                }));
            }

            // Distinct contributing accounts per canonical trick (§1.2.27), for
            // the pipeline's hold-back. Counted over every exported row's source
            // (not just this page's) through its attribution.
            let contrib_rows = tx
                .query(
                    Query::table("sources")
                        .alias("s")
                        .range(KeyRange::all())
                        .filter(col("s.sha256").is_not_null())
                        .filter(col("s.holdout").eq(false))
                        .filter(not_quarantined)
                        .join(
                            Query::table("source_attribution")
                                .alias("a")
                                .key([col("s.id")]),
                        )
                        .join(
                            Query::table("clips")
                                .alias("c")
                                .index("clips_source_id_idx", KeyRange::eq([col("s.id")])),
                        )
                        .join(
                            Query::table("labels")
                                .alias("l")
                                .index("labels_clip_trick_uniq", KeyRange::eq([col("c.id")])),
                        )
                        .select("trick_name", col("l.trick_name"))
                        .select("user_id", col("a.user_id"))
                        .distinct(),
                )
                .await?;
            let mut by_canonical: BTreeMap<String, HashSet<String>> = BTreeMap::new();
            for r in &contrib_rows {
                let trick_name: String = r.get("trick_name")?;
                let user_id: String = r.get("user_id")?;
                let norm = normalize_name(&trick_name);
                let canonical = canonical_lookup.get(&norm).cloned().unwrap_or(norm);
                by_canonical.entry(canonical).or_default().insert(user_id);
            }
            let contributors: Vec<Value> = by_canonical
                .into_iter()
                .map(|(canonical, users)| {
                    json!({
                        "canonical": canonical,
                        "contributors": users.len(),
                    })
                })
                .collect();

            Ok::<_, DbError>((rows, taxonomy, contributors, last))
        })
        .await;
    drop(_heavy);

    let (rows, taxonomy, contributors, last) = match snapshot {
        Ok(result) => result,
        Err(error) => return db_error(error).into_response(),
    };

    let next_cursor =
        last.map(|(iso, clip_id, trick_name)| encode_cursor(&iso, &clip_id, &trick_name));
    let body = json!({
        "rows": rows,
        "taxonomy": taxonomy,
        "trick_contributors": contributors,
        "contributor_minimum": HOLD_BACK_MIN_CONTRIBUTORS,
        "next_cursor": next_cursor,
    });
    let mut response = Response::new(crate::errors::full(bytes::Bytes::from(
        serde_json::to_vec(&body).expect("the export body serializes"),
    )));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        http::header::CONTENT_TYPE,
        http::header::HeaderValue::from_static("application/json;charset=utf-8"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_hmac_matches_the_harness() {
        // Golden values computed with the harness's own HKDF derivation
        // over the fixed conformance key (32 bytes of 0x07) — see
        // conformance/harness/seed/contrib.ts candidateHash.
        let key = derive_candidate_key(&[7u8; 32]);
        assert_eq!(
            candidate_account_hash(&key, "001234.abcdef"),
            "bc041978a2a9953cbae90e4f05950038aee5292866eb6d20dd9ce13271300d3d"
        );
        assert_eq!(
            candidate_account_hash(&key, "user-a"),
            "1ed4c94f5b4d1d8a80e739af3bb98fe9db39a733b280f32fd6ceee616d580aaa"
        );
        // A different key derives a different account hash.
        let other = derive_candidate_key(&[8u8; 32]);
        assert_ne!(
            candidate_account_hash(&other, "001234.abcdef"),
            candidate_account_hash(&key, "001234.abcdef")
        );
    }

    #[test]
    fn candidate_names_trim_collapse_and_reject() {
        assert_eq!(
            read_candidate_name(&json!("  raiz   flip  ")),
            Some("raiz flip".to_string())
        );
        assert_eq!(read_candidate_name(&json!("")), None);
        assert_eq!(read_candidate_name(&json!("   ")), None);
        assert_eq!(read_candidate_name(&json!(42)), None);
        assert_eq!(read_candidate_name(&json!("x".repeat(65))), None);
        assert_eq!(
            read_candidate_name(&json!("x".repeat(64))),
            Some("x".repeat(64))
        );
    }

    #[test]
    fn cursor_round_trips_and_rejects_bad_cursors() {
        let cursor = encode_cursor(
            "2026-01-02T00:00:00.000000Z",
            "11111111-1111-4111-8111-111111111111",
            "cork",
        );
        let decoded = decode_cursor(&cursor).unwrap();
        assert_eq!(decoded.row_cursor, "2026-01-02T00:00:00.000000Z");
        assert_eq!(decoded.clip_id, "11111111-1111-4111-8111-111111111111");
        assert_eq!(decoded.trick_name, "cork");
        assert!(decode_cursor("not-a-cursor").is_none());
        assert!(decode_cursor("").is_none());
        // Two-element array, bad UUID, empty trick name, bad date.
        for triple in [
            serde_json::to_string(&[
                "2026-01-02T00:00:00.000000Z",
                "11111111-1111-4111-8111-111111111111",
            ])
            .unwrap(),
            serde_json::to_string(&["2026-01-02T00:00:00.000000Z", "not-a-uuid", "cork"]).unwrap(),
            serde_json::to_string(&[
                "2026-01-02T00:00:00.000000Z",
                "11111111-1111-4111-8111-111111111111",
                "",
            ])
            .unwrap(),
            serde_json::to_string(&["not-a-date", "11111111-1111-4111-8111-111111111111", "cork"])
                .unwrap(),
        ] {
            assert!(
                decode_cursor(&URL_SAFE_NO_PAD.encode(triple.as_bytes())).is_none(),
                "{triple}"
            );
        }
    }

    #[test]
    fn unknown_names_dedupes_and_keeps_order() {
        let mut vocab = HashSet::new();
        vocab.insert("cork".to_string());
        assert_eq!(
            unknown_names(&vocab, &["raiz", "CORK", "raiz", "double backflip"]),
            vec!["raiz".to_string(), "double backflip".to_string()]
        );
    }
}
