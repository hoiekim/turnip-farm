//! Vocabulary-only labels (BACKEND_DESIGN.md §1.2.25, §7.3), a port of
//! `src/labels.ts`, plus the training export (`src/export.ts`, §6, §7.3).
//! Clip writes accept only names in label_taxonomy (422 UNKNOWN_LABEL),
//! so no free text reaches `labels`. A name the vocabulary lacks goes to
//! POST /api/labels/candidates instead: kept for 30 days, counted per
//! account by an HMAC of the account id under a server key, and promoted
//! into the taxonomy by the maintainer. Two names an app user marks as one
//! trick go to POST /api/labels/synonyms (§1.2.29), kept the same way.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{DateTime, NaiveDate, NaiveDateTime};
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;

use crate::errors::{ApiError, Body, ErrorCode};
use crate::pipeline::db_error;
use crate::server::{AppState, Request, MAX_JSON_BODY_BYTES};
use hyper::Response;

use super::validate::{collapse_ascii_whitespace, js_len, normalize_name, trim_ascii_whitespace};
use super::{
    authenticate_client, authenticate_pipeline, empty_response, heavy_jobs, invalid,
    parse_body_lenient, pool_client, take_user_rate_limit,
};
use http::StatusCode;

/// Candidate names expire this long after an account first submits them.
pub const LABEL_CANDIDATE_TTL_DAYS: u32 = 30;
/// Most names one POST /api/labels/candidates may carry.
pub const MAX_CANDIDATES_PER_REQUEST: usize = 20;
/// Longest candidate name, in characters after trimming.
pub const MAX_CANDIDATE_LENGTH: usize = 64;
/// Most pairs one POST /api/labels/synonyms may carry.
pub const MAX_SYNONYMS_PER_REQUEST: usize = 20;

/// The fewest distinct contributors a trick needs before turnip-ml trains
/// on it (§1.2.27).
pub const HOLD_BACK_MIN_CONTRIBUTORS: i32 = 5;

/// A page is 10,000 rows in production (§7.3).
pub const EXPORT_PAGE_LIMIT: i64 = 10_000;
/// A page is read from a server-side cursor this many rows at a time.
pub const EXPORT_FETCH_ROWS: i64 = 1000;

// ---------------------------------------------------------------------------
// Vocabulary
// ---------------------------------------------------------------------------

/// The vocabulary, normalized: every raw string and every canonical name
/// in label_taxonomy, at any version. A canonical counts even with no raw
/// row of its own, since the app lists it.
pub async fn vocabulary(state: &AppState) -> Result<HashSet<String>, ApiError> {
    let client = pool_client(state).await?;
    let rows = client
        .query(
            "SELECT raw AS name FROM label_taxonomy UNION SELECT canonical FROM label_taxonomy",
            &[],
        )
        .await
        .map_err(db_error)?;
    Ok(rows
        .iter()
        .map(|r| normalize_name(&r.get::<_, String>("name")))
        .collect())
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
/// name (§6, `src/export.ts`): each normalized raw through its
/// greatest-version mapping (§3 "renames resolve forward"), and each
/// normalized canonical at any version that no raw spells, mapped to
/// itself.
async fn current_mappings(state: &AppState) -> Result<Vec<Mapping>, ApiError> {
    let client = pool_client(state).await?;
    let rows = client
        .query(
            "SELECT raw, canonical FROM label_taxonomy ORDER BY taxonomy_version DESC, raw",
            &[],
        )
        .await
        .map_err(db_error)?;
    Ok(mappings_from_rows(rows))
}

fn mappings_from_rows(rows: Vec<tokio_postgres::Row>) -> Vec<Mapping> {
    let mut by_raw: HashMap<String, Mapping> = HashMap::new();
    let mut canonicals: HashMap<String, String> = HashMap::new();
    let mut ordered: Vec<Mapping> = Vec::new();
    for row in &rows {
        let raw: String = row.get("raw");
        let canonical: String = row.get("canonical");
        let raw_key = normalize_name(&raw);
        if let std::collections::hash_map::Entry::Vacant(entry) = by_raw.entry(raw_key) {
            let mapping = Mapping {
                raw: raw.clone(),
                canonical: canonical.clone(),
            };
            entry.insert(mapping.clone());
            ordered.push(mapping);
        }
        let canonical_key = normalize_name(&canonical);
        canonicals.entry(canonical_key).or_insert(canonical);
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

// ---------------------------------------------------------------------------
// Candidate HMAC (src/labels.ts:115-131)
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
    let client = match pool_client(&state).await {
        Ok(client) => client,
        Err(error) => return error.into_response(),
    };
    for name in &fresh {
        if let Err(error) = client
            .execute(
                "INSERT INTO label_candidates (name, account_hash) VALUES ($1, $2) \
                 ON CONFLICT (lower(name), account_hash) DO NOTHING",
                &[&name, &account_hash],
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
    let client = match pool_client(&state).await {
        Ok(client) => client,
        Err(error) => return error.into_response(),
    };
    for (name, same_as) in &pairs {
        let trick = resolve.get(&normalize_name(name));
        if trick.is_some() && trick == resolve.get(&normalize_name(same_as)) {
            continue;
        }
        if let Err(error) = client
            .execute(
                "INSERT INTO synonym_candidates (name, same_as, account_hash) VALUES ($1, $2, $3) \
                 ON CONFLICT (lower(name), lower(same_as), account_hash) DO NOTHING",
                &[&name, &same_as, &account_hash],
            )
            .await
        {
            return db_error(error).into_response();
        }
    }
    empty_response(StatusCode::ACCEPTED)
}

// ---------------------------------------------------------------------------
// Training export (src/export.ts)
// ---------------------------------------------------------------------------

/// Opaque cursor: base64url of the JSON triple. The pipeline treats it as
/// opaque. rowCursor is row_cursor_iso, formatted by Postgres at full
/// microsecond precision: updated_at comes from now(), and a JS Date
/// (milliseconds) would truncate it, so the keyset predicate would match
/// the page's last row again.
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
    if !is_parseable_date(iso) {
        return None;
    }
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

/// Whether `s` parses as a date the way `Date.parse` would accept it, for
/// the cursor's ISO string. The cursors the server mints are RFC 3339
/// with microseconds; anything else is rejected.
fn is_parseable_date(s: &str) -> bool {
    if DateTime::parse_from_rfc3339(s).is_ok() {
        return true;
    }
    if NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f").is_ok() {
        return true;
    }
    NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok()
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
    let mut cursor = Cursor {
        row_cursor: "-infinity".to_string(),
        clip_id: "00000000-0000-0000-0000-000000000000".to_string(),
        trick_name: String::new(),
    };
    if let Some(since) = since_raw.filter(|s| !s.is_empty()) {
        match decode_cursor(&since) {
            Some(decoded) => cursor = decoded,
            None => {
                return invalid(
                    "since must be the opaque cursor from a previous next_cursor",
                    json!({}),
                )
                .into_response();
            }
        }
    }
    export_page(&state, cursor).await
}

const DECLARE_ROW_CURSOR: &str = r#"
    DECLARE export_rows NO SCROLL CURSOR FOR
    WITH raw_map AS (
      SELECT DISTINCT ON (n) n, canonical
      FROM (SELECT lower(regexp_replace(btrim(raw, E' \t\n\x0B\f\r'), E'[ \t\n\x0B\f\r]+', ' ', 'g')) AS n,
                   canonical, taxonomy_version
            FROM label_taxonomy) r
      ORDER BY n, taxonomy_version DESC
    ),
    canonical_map AS (
      SELECT DISTINCT ON (n) n, canonical
      FROM (SELECT lower(regexp_replace(btrim(canonical, E' \t\n\x0B\f\r'), E'[ \t\n\x0B\f\r]+', ' ', 'g')) AS n,
                   canonical, taxonomy_version
            FROM label_taxonomy) c
      ORDER BY n, taxonomy_version DESC
    )
    SELECT s.id            AS source_id,
           s.r2_key,
           s.sha256        AS blob_sha256,
           s.holdout,
           c.id::text      AS clip_id,
           c.start_frame,
           c.end_frame,
           c.proposal_model_version,
           c.suggested_names,
           c.suggestions_withheld,
           l.trick_name,
           COALESCE(rm.canonical, cm.canonical) AS canonical,
           l.origin,
           l.taxonomy_version,
           GREATEST(s.updated_at, c.updated_at, l.updated_at) AS row_cursor,
           to_char(GREATEST(s.updated_at, c.updated_at, l.updated_at) AT TIME ZONE 'UTC',
                   'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS row_cursor_iso
    FROM sources s
    JOIN clips  c ON c.source_id = s.id
    JOIN labels l ON l.clip_id   = c.id
    LEFT JOIN data_quarantine q
           ON q.source_id = s.id AND q.resolved_at IS NULL
    LEFT JOIN raw_map rm
           ON rm.n = lower(regexp_replace(btrim(l.trick_name, E' \t\n\x0B\f\r'), E'[ \t\n\x0B\f\r]+', ' ', 'g'))
    LEFT JOIN canonical_map cm
           ON cm.n = lower(regexp_replace(btrim(l.trick_name, E' \t\n\x0B\f\r'), E'[ \t\n\x0B\f\r]+', ' ', 'g'))
    WHERE q.id IS NULL
      AND s.sha256 IS NOT NULL
      AND (GREATEST(s.updated_at, c.updated_at, l.updated_at), c.id, l.trick_name)
          > ($1::text::timestamptz, $2::uuid, $3)
    ORDER BY row_cursor ASC, clip_id ASC, trick_name ASC
    LIMIT $4"#;

const CONTRIBUTORS_QUERY: &str = r#"
    WITH raw_map AS (
      SELECT DISTINCT ON (n) n, canonical
      FROM (SELECT lower(regexp_replace(btrim(raw, E' \t\n\x0B\f\r'), E'[ \t\n\x0B\f\r]+', ' ', 'g')) AS n,
                   canonical, taxonomy_version
            FROM label_taxonomy) r
      ORDER BY n, taxonomy_version DESC
    ),
    canonical_map AS (
      SELECT DISTINCT ON (n) n, canonical
      FROM (SELECT lower(regexp_replace(btrim(canonical, E' \t\n\x0B\f\r'), E'[ \t\n\x0B\f\r]+', ' ', 'g')) AS n,
                   canonical, taxonomy_version
            FROM label_taxonomy) c
      ORDER BY n, taxonomy_version DESC
    )
    SELECT COALESCE(rm.canonical, cm.canonical,
                    lower(regexp_replace(btrim(l.trick_name, E' \t\n\x0B\f\r'), E'[ \t\n\x0B\f\r]+', ' ', 'g'))) AS canonical,
           count(DISTINCT a.user_id)::int AS contributors
    FROM sources s
    JOIN clips  c ON c.source_id = s.id
    JOIN labels l ON l.clip_id   = c.id
    JOIN source_attribution a ON a.source_id = s.id
    LEFT JOIN data_quarantine q ON q.source_id = s.id AND q.resolved_at IS NULL
    LEFT JOIN raw_map rm
           ON rm.n = lower(regexp_replace(btrim(l.trick_name, E' \t\n\x0B\f\r'), E'[ \t\n\x0B\f\r]+', ' ', 'g'))
    LEFT JOIN canonical_map cm
           ON cm.n = lower(regexp_replace(btrim(l.trick_name, E' \t\n\x0B\f\r'), E'[ \t\n\x0B\f\r]+', ' ', 'g'))
    WHERE q.id IS NULL
      AND s.sha256 IS NOT NULL
      AND NOT s.holdout
    GROUP BY 1
    ORDER BY 1"#;

async fn export_page(state: &AppState, cursor: Cursor) -> Response<Body> {
    // The page is read from a server-side cursor this many rows at a time
    // and kept only as JSON text, so the page's row objects are never all
    // alive — here collected as values, which the 10,000-row page bounds.
    // The heavy job serializes this with the ingest worker's peaks.
    let _heavy = heavy_jobs().clone().acquire_owned().await;
    let mut client = match pool_client(state).await {
        Ok(client) => client,
        Err(error) => return error.into_response(),
    };
    let tx = match client.transaction().await {
        Ok(tx) => tx,
        Err(error) => return db_error(error).into_response(),
    };
    // The cursor's clip_id is a validated UUID v4 (or the all-zero
    // default, which parses); the Uuid value is what tokio-postgres
    // binds to a uuid parameter.
    let cursor_uuid =
        uuid::Uuid::parse_str(&cursor.clip_id).expect("the export cursor holds a UUID");
    if let Err(error) = tx
        .execute(
            DECLARE_ROW_CURSOR,
            &[
                &cursor.row_cursor,
                &cursor_uuid,
                &cursor.trick_name,
                &EXPORT_PAGE_LIMIT,
            ],
        )
        .await
    {
        return db_error(error).into_response();
    }
    let mut rows: Vec<Value> = Vec::new();
    let mut last: Option<(String, String, String)> = None;
    loop {
        let fetched = tx
            .query(&format!("FETCH {EXPORT_FETCH_ROWS} FROM export_rows"), &[])
            .await;
        let fetched = match fetched {
            Ok(rows) => rows,
            Err(error) => return db_error(error).into_response(),
        };
        if fetched.is_empty() {
            break;
        }
        for r in &fetched {
            let row_cursor_iso: String = r.get("row_cursor_iso");
            let clip_id: String = r.get("clip_id");
            let trick_name: String = r.get("trick_name");
            last = Some((row_cursor_iso, clip_id, trick_name.clone()));
            rows.push(json!({
                "source_id": r.get::<_, String>("source_id"),
                "r2_key": r.get::<_, String>("r2_key"),
                "blob_sha256": r.get::<_, Option<String>>("blob_sha256"),
                "holdout": r.get::<_, bool>("holdout"),
                "clip_id": r.get::<_, String>("clip_id"),
                "start_frame": r.get::<_, i32>("start_frame"),
                "end_frame": r.get::<_, i32>("end_frame"),
                "proposal_model_version": r.get::<_, Option<String>>("proposal_model_version"),
                "suggested_names": r.get::<_, Vec<String>>("suggested_names"),
                "suggestions_withheld": r.get::<_, bool>("suggestions_withheld"),
                "trick_name": trick_name,
                "canonical": r.get::<_, Option<String>>("canonical"),
                "origin": r.get::<_, String>("origin"),
                "taxonomy_version": r.get::<_, i32>("taxonomy_version"),
            }));
        }
    }
    if let Err(error) = tx.execute("CLOSE export_rows", &[]).await {
        return db_error(error).into_response();
    }
    if let Err(error) = tx.commit().await {
        return db_error(error).into_response();
    }
    drop(_heavy);
    // Release the transaction's checkout before the taxonomy and
    // contributor reads below: they check out a second connection, and
    // holding this one across them would hold two at once.
    drop(client);

    // The whole label_taxonomy table, not just the versions present in rows.
    let client = match pool_client(state).await {
        Ok(client) => client,
        Err(error) => return error.into_response(),
    };
    let taxonomy = client
        .query(
            "SELECT raw, canonical, taxonomy_version FROM label_taxonomy \
             ORDER BY taxonomy_version ASC, raw ASC",
            &[],
        )
        .await;
    let taxonomy = match taxonomy {
        Ok(rows) => rows
            .iter()
            .map(|r| {
                json!({
                    "raw": r.get::<_, String>("raw"),
                    "canonical": r.get::<_, String>("canonical"),
                    "taxonomy_version": r.get::<_, i32>("taxonomy_version"),
                })
            })
            .collect::<Vec<_>>(),
        Err(error) => return db_error(error).into_response(),
    };

    // Distinct contributing accounts per canonical trick (§1.2.27), for
    // the pipeline's hold-back. Counted over every exported row's source
    // (not just this page's) through its attribution.
    let contributors = client.query(CONTRIBUTORS_QUERY, &[]).await;
    let contributors = match contributors {
        Ok(rows) => rows
            .iter()
            .map(|r| {
                json!({
                    "canonical": r.get::<_, String>("canonical"),
                    "contributors": r.get::<_, i32>("contributors"),
                })
            })
            .collect::<Vec<_>>(),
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
    fn candidate_hmac_matches_the_bun_harness() {
        // Golden values computed with the harness's own deriveCandidateKey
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
