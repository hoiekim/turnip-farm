//! Request validation for the contribution endpoints, a port of
//! `src/contrib/validate.ts` (BACKEND_DESIGN.md §7.2, §7.3). Pure functions;
//! handlers map the failures to 422 VALIDATION_ERROR (or 404 for
//! key-shaped-but-wrong ownership proofs, per the §7.2 ownership-privacy
//! rule).

use std::collections::HashMap;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

fn video_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-f]{64}$").unwrap())
}

fn source_key_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_-]{43}$").unwrap())
}

fn uuid_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$")
            .unwrap()
    })
}

/// Deterministic video_id: 64-char lowercase hex.
pub fn is_video_id(s: &str) -> bool {
    video_id_re().is_match(s)
}

/// Source key: 32 random bytes, base64url without padding.
pub fn is_source_key(s: &str) -> bool {
    source_key_re().is_match(s)
}

/// Clip/label ids are UUID **v4** specifically — version `4`, variant
/// `[89ab]` — so v1/v3/v5 UUIDs are rejected. Case-insensitive, as the
/// Bun regex carries the `i` flag.
pub fn is_uuid(s: &str) -> bool {
    uuid_re().is_match(s)
}

pub fn is_video_id_value(v: &Value) -> bool {
    v.as_str().is_some_and(is_video_id)
}

pub fn is_source_key_value(v: &Value) -> bool {
    v.as_str().is_some_and(is_source_key)
}

pub fn is_uuid_value(v: &Value) -> bool {
    v.as_str().is_some_and(is_uuid)
}

/// A JSON number as a JS integer (`Number.isInteger`): an i64/u64, or an
/// f64 with no fractional part. JSON `3.0` is an integer in JS; serde
/// parses it as f64, so the f64 branch matters.
pub fn as_js_integer(v: &Value) -> Option<i64> {
    if let Some(n) = v.as_i64() {
        return Some(n);
    }
    if let Some(n) = v.as_u64() {
        return i64::try_from(n).ok();
    }
    if let Some(f) = v.as_f64() {
        if f.fract() == 0.0 && f.is_finite() && f >= i64::MIN as f64 && f <= i64::MAX as f64 {
            return Some(f as i64);
        }
    }
    None
}

/// `String.prototype.length`: UTF-16 code units, not chars or bytes.
pub fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Whether `c` is whitespace to JavaScript's `String.prototype.trim`:
/// WhiteSpace plus LineTerminator (TAB, LF, VT, FF, CR, space, NBSP,
/// ZWNBSP U+FEFF, and the Unicode spaces). Rust's `str::trim` strips a
/// different set — it keeps U+FEFF and strips U+0085, which JS keeps —
/// so a string of only U+FEFF is empty to JS and non-empty to Rust.
pub fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{9}'..='\u{d}'
            | '\u{20}'
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    )
}

/// `String.prototype.trim`: strips JS whitespace from both ends.
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_whitespace)
}

/// ASCII whitespace only (space plus \t \n \v \f \r), as in
/// `src/contrib/validate.ts`: any other character, a no-break space
/// included, is part of the name.
pub fn is_ascii_whitespace(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\u{b}' | '\u{c}' | '\r')
}

/// Trims ASCII whitespace only (`str::trim` also strips Unicode spaces).
pub fn trim_ascii_whitespace(s: &str) -> &str {
    s.trim_matches(is_ascii_whitespace)
}

/// Collapses each run of ASCII whitespace to one space.
pub fn collapse_ascii_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_run = false;
    for c in s.chars() {
        if is_ascii_whitespace(c) {
            if !in_run {
                out.push(' ');
                in_run = true;
            }
        } else {
            out.push(c);
            in_run = false;
        }
    }
    out
}

// How a name was given (§1.2.18): typed by hand, picked from the vocabulary,
// or kept from the trick model's pre-fill.
pub const LABEL_ORIGINS: [&str; 3] = ["typed", "vocabulary", "model"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label {
    pub name: String,
    pub origin: String,
}

fn is_origin(s: &str) -> bool {
    LABEL_ORIGINS.contains(&s)
}

/// Reads a label set as §7.3 sends it — `[{"name": "cork", "origin":
/// "vocabulary"}]` — and dedupes it per §5: trim, drop blanks, collapse
/// case-insensitive duplicates keeping the alphabetically-first casing per
/// group and, for that casing, the alphabetically-first origin (mirrors
/// `DISTINCT ON (lower(trim(name))) ... ORDER BY lower(trim(name)),
/// trim(name), origin`). Order is first-seen, so the response echoes the
/// client's submission order. An entry that isn't a `{name, origin}`
/// object is an error, never skipped. On error returns
/// `(path, message)`; callers prefix the path with `labels`.
pub fn read_labels(raw: &Value) -> Result<Vec<Label>, (String, String)> {
    let Some(items) = raw.as_array() else {
        return Err((
            String::new(),
            "must be an array of {name, origin} objects".to_string(),
        ));
    };
    // Groups in first-seen order; a later duplicate replaces the stored
    // label in place, keeping the group's first-seen position. The index
    // map keeps the per-label lookup constant-time instead of scanning
    // the groups once per label.
    let mut groups: Vec<(String, Label)> = Vec::new();
    let mut group_index: HashMap<String, usize> = HashMap::new();
    for (i, entry) in items.iter().enumerate() {
        let Some(obj) = entry.as_object() else {
            return Err((
                format!("[{i}]"),
                "must be an object with a string name".to_string(),
            ));
        };
        let Some(name) = obj.get("name").and_then(Value::as_str) else {
            return Err((
                format!("[{i}]"),
                "must be an object with a string name".to_string(),
            ));
        };
        let Some(origin) = obj.get("origin").and_then(Value::as_str) else {
            return Err((
                format!("[{i}].origin"),
                format!("must be one of {}", LABEL_ORIGINS.join(", ")),
            ));
        };
        if !is_origin(origin) {
            return Err((
                format!("[{i}].origin"),
                format!("must be one of {}", LABEL_ORIGINS.join(", ")),
            ));
        }
        let name = trim_ascii_whitespace(name);
        if name.is_empty() {
            continue;
        }
        let key = name.to_lowercase();
        let candidate = Label {
            name: name.to_string(),
            origin: origin.to_string(),
        };
        match group_index.get(&key) {
            None => {
                group_index.insert(key.clone(), groups.len());
                groups.push((key, candidate));
            }
            Some(&idx) => {
                let cur = &mut groups[idx].1;
                if candidate.name < cur.name
                    || (candidate.name == cur.name && candidate.origin < cur.origin)
                {
                    *cur = candidate;
                }
            }
        }
    }
    Ok(groups.into_iter().map(|(_, label)| label).collect())
}

// A clip's provenance (§1.2.18), with the §7.3 defaults for a heuristic or
// hand-made clip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Provenance {
    pub proposal_model_version: Option<String>,
    pub suggested_names: Vec<String>,
    pub suggestions_withheld: bool,
}

/// Reads the provenance fields of a §7.3 clip; each is optional and
/// defaults as documented. On error returns `(field, message)`.
pub fn read_provenance(c: &serde_json::Map<String, Value>) -> Result<Provenance, (String, String)> {
    let version = c.get("proposal_model_version");
    let proposal_model_version = match version {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !js_trim(s).is_empty() => Some(s.clone()),
        Some(_) => {
            return Err((
                "proposal_model_version".to_string(),
                "must be a non-empty string or null".to_string(),
            ));
        }
    };
    let names = c.get("suggested_names");
    let suggested_names = match names {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Some(s) = item.as_str() else {
                    return Err((
                        "suggested_names".to_string(),
                        "must be an array of strings".to_string(),
                    ));
                };
                let trimmed = js_trim(s);
                if !trimmed.is_empty() {
                    out.push(trimmed.to_string());
                }
            }
            out
        }
        Some(_) => {
            return Err((
                "suggested_names".to_string(),
                "must be an array of strings".to_string(),
            ));
        }
    };
    let withheld = c.get("suggestions_withheld");
    let suggestions_withheld = match withheld {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Err((
                "suggestions_withheld".to_string(),
                "must be a boolean".to_string(),
            ));
        }
    };
    Ok(Provenance {
        proposal_model_version,
        suggested_names,
        suggestions_withheld,
    })
}

/// The §7.3 consistency rules between a clip's provenance and its labels:
/// suggested names, a blind sample, or a label kept from the model all
/// need the model that proposed the clip, and a blind sample showed no
/// names to keep. `None` when consistent, else `(field, message)`.
pub fn provenance_problem(p: &Provenance, labels: &[Label]) -> Option<(String, String)> {
    let from_model = labels.iter().any(|l| l.origin == "model");
    if p.proposal_model_version.is_none() {
        if !p.suggested_names.is_empty() {
            return Some((
                "suggested_names".to_string(),
                "needs a proposal_model_version".to_string(),
            ));
        }
        if p.suggestions_withheld {
            return Some((
                "suggestions_withheld".to_string(),
                "needs a proposal_model_version".to_string(),
            ));
        }
        if from_model {
            return Some((
                "labels".to_string(),
                "origin \"model\" needs a proposal_model_version".to_string(),
            ));
        }
    }
    if p.suggestions_withheld && from_model {
        return Some((
            "labels".to_string(),
            "origin \"model\" is impossible on a clip whose suggestions were withheld".to_string(),
        ));
    }
    None
}

/// A label name's comparison form, shared with the app:
/// trimmed, runs of whitespace collapsed to one space, lowercased, where
/// whitespace is ASCII only. Two names are the same vocabulary entry when
/// their normalized forms are equal.
pub fn normalize_name(name: &str) -> String {
    collapse_ascii_whitespace(trim_ascii_whitespace(name)).to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn video_id_is_64_char_lowercase_hex() {
        assert!(is_video_id(&"a".repeat(64)));
        assert!(is_video_id(&"0123456789abcdef".repeat(4)));
        assert!(!is_video_id("abc"));
        assert!(!is_video_id(&"A".repeat(64)));
        assert!(!is_video_id(&"g".repeat(64)));
        assert!(!is_video_id(&"a".repeat(63)));
        assert!(!is_video_id(&"a".repeat(65)));
    }

    #[test]
    fn source_key_is_43_char_base64url_without_padding() {
        assert!(is_source_key(&"A".repeat(43)));
        assert!(is_source_key("abcDEF012-_xyzABCDEFGHIJKLMNOPQRSTUVWX12345"));
        assert!(!is_source_key(&"A".repeat(42)));
        assert!(!is_source_key(&"A".repeat(44)));
        assert!(!is_source_key(&format!("{}=", "A".repeat(42))));
        assert!(!is_source_key(
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA+"
        ));
        assert!(!is_source_key(
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA/"
        ));
    }

    #[test]
    fn uuid_is_v4_only() {
        // v4, both variant nibbles, either case.
        assert!(is_uuid("11111111-1111-4111-8111-111111111111"));
        assert!(is_uuid("11111111-1111-4111-b111-111111111111"));
        assert!(is_uuid("11111111-1111-4111-A111-111111111111"));
        assert!(is_uuid("AAAAAAAA-AAAA-4AAA-AAAA-AAAAAAAAAAAA"));
        // v1, v3, v5 are rejected.
        assert!(!is_uuid("11111111-1111-1111-8111-111111111111"));
        assert!(!is_uuid("11111111-1111-3111-8111-111111111111"));
        assert!(!is_uuid("11111111-1111-5111-8111-111111111111"));
        // Variant nibble outside [89ab] is rejected.
        assert!(!is_uuid("11111111-1111-4111-0111-111111111111"));
        assert!(!is_uuid("11111111-1111-4111-c111-111111111111"));
        assert!(!is_uuid("not-a-uuid"));
    }

    #[test]
    fn as_js_integer_matches_number_is_integer() {
        assert_eq!(as_js_integer(&json!(3)), Some(3));
        assert_eq!(as_js_integer(&json!(3.0)), Some(3));
        assert_eq!(as_js_integer(&json!(-5)), Some(-5));
        assert_eq!(as_js_integer(&json!(1.5)), None);
        assert_eq!(as_js_integer(&json!("3")), None);
        assert_eq!(as_js_integer(&json!(null)), None);
    }

    #[test]
    fn js_trim_strips_the_js_set_and_keeps_nel() {
        // U+FEFF is whitespace to JS trim but not to Rust's str::trim.
        assert_eq!(js_trim("\u{feff}"), "");
        assert_eq!(js_trim("\u{feff}trick-v1\u{feff}"), "trick-v1");
        // U+0085 is whitespace to Rust's str::trim but not to JS trim.
        assert_eq!(js_trim("\u{85}cork\u{85}"), "\u{85}cork\u{85}");
        assert_eq!(js_trim("  cork  "), "cork");
        assert_eq!(js_trim("\u{a0}cork\u{a0}"), "cork");
    }

    #[test]
    fn js_len_counts_utf16_code_units() {
        assert_eq!(js_len("é"), 1);
        assert_eq!(js_len("😀"), 2);
        assert_eq!(js_len("abc"), 3);
        // 600 é's are 600 JS chars but 1200 bytes.
        assert_eq!(js_len(&"é".repeat(600)), 600);
    }

    #[test]
    fn read_provenance_rejects_a_feff_only_version() {
        let bad = json!({ "proposal_model_version": "\u{feff}" })
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(
            read_provenance(&bad),
            Err((
                "proposal_model_version".to_string(),
                "must be a non-empty string or null".to_string()
            ))
        );
        let ok = json!({ "suggested_names": ["\u{feff}cork\u{feff}", "\u{feff}"] })
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(
            read_provenance(&ok).unwrap().suggested_names,
            vec!["cork".to_string()]
        );
    }

    #[test]
    fn trim_and_collapse_use_ascii_whitespace_only() {
        assert_eq!(trim_ascii_whitespace("  cork  "), "cork");
        assert_eq!(trim_ascii_whitespace("\t\ncork\r\n"), "cork");
        // A no-break space is part of the name, not whitespace.
        assert_eq!(
            trim_ascii_whitespace("\u{a0}cork\u{a0}"),
            "\u{a0}cork\u{a0}"
        );
        assert_eq!(collapse_ascii_whitespace("back  flip"), "back flip");
        assert_eq!(collapse_ascii_whitespace("a\t\n b"), "a b");
        assert_eq!(normalize_name("  Back   FLIP  "), "back flip");
    }

    #[test]
    fn read_labels_dedupes_keeping_first_casing_then_origin_in_first_seen_order() {
        let labels = read_labels(&json!([
            { "name": "  CORK  ", "origin": "model" },
            { "name": "cork", "origin": "typed" },
            { "name": "gainer", "origin": "vocabulary" },
            { "name": "   ", "origin": "typed" },
        ]))
        .unwrap();
        assert_eq!(
            labels,
            vec![
                Label {
                    name: "CORK".to_string(),
                    origin: "model".to_string()
                },
                Label {
                    name: "gainer".to_string(),
                    origin: "vocabulary".to_string()
                },
            ]
        );
        // Alphabetically-first casing wins even when it arrives second.
        let labels = read_labels(&json!([
            { "name": "cork", "origin": "typed" },
            { "name": "CORK", "origin": "vocabulary" },
        ]))
        .unwrap();
        assert_eq!(
            labels,
            vec![Label {
                name: "CORK".to_string(),
                origin: "vocabulary".to_string()
            }]
        );
        // Same casing: alphabetically-first origin wins.
        let labels = read_labels(&json!([
            { "name": "cork", "origin": "vocabulary" },
            { "name": "cork", "origin": "typed" },
        ]))
        .unwrap();
        assert_eq!(
            labels,
            vec![Label {
                name: "cork".to_string(),
                origin: "typed".to_string()
            }]
        );
    }

    #[test]
    fn read_labels_rejects_bad_entries() {
        assert_eq!(
            read_labels(&json!("cork")),
            Err((
                String::new(),
                "must be an array of {name, origin} objects".to_string()
            ))
        );
        assert_eq!(
            read_labels(&json!([{ "origin": "typed" }])),
            Err((
                "[0]".to_string(),
                "must be an object with a string name".to_string()
            ))
        );
        assert_eq!(
            read_labels(&json!([{ "name": "cork", "origin": "guess" }])),
            Err((
                "[0].origin".to_string(),
                "must be one of typed, vocabulary, model".to_string()
            ))
        );
    }

    #[test]
    fn read_provenance_defaults_and_errors() {
        let empty = serde_json::Map::new();
        assert_eq!(
            read_provenance(&empty).unwrap(),
            Provenance {
                proposal_model_version: None,
                suggested_names: vec![],
                suggestions_withheld: false,
            }
        );
        let bad = json!({ "proposal_model_version": "" })
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(
            read_provenance(&bad),
            Err((
                "proposal_model_version".to_string(),
                "must be a non-empty string or null".to_string()
            ))
        );
        let bad = json!({ "suggested_names": [42] })
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(
            read_provenance(&bad),
            Err((
                "suggested_names".to_string(),
                "must be an array of strings".to_string()
            ))
        );
        let ok = json!({
            "proposal_model_version": "trick-v1",
            "suggested_names": [" cork ", "", "gainer"],
            "suggestions_withheld": true,
        })
        .as_object()
        .unwrap()
        .clone();
        assert_eq!(
            read_provenance(&ok).unwrap(),
            Provenance {
                proposal_model_version: Some("trick-v1".to_string()),
                suggested_names: vec!["cork".to_string(), "gainer".to_string()],
                suggestions_withheld: true,
            }
        );
    }

    #[test]
    fn provenance_problem_cases() {
        let no_model = Provenance {
            proposal_model_version: None,
            suggested_names: vec![],
            suggestions_withheld: false,
        };
        let model_label = vec![Label {
            name: "cork".to_string(),
            origin: "model".to_string(),
        }];
        assert_eq!(
            provenance_problem(&no_model, &model_label),
            Some((
                "labels".to_string(),
                "origin \"model\" needs a proposal_model_version".to_string()
            ))
        );
        let suggested = Provenance {
            proposal_model_version: None,
            suggested_names: vec!["cork".to_string()],
            suggestions_withheld: false,
        };
        assert_eq!(
            provenance_problem(&suggested, &[]),
            Some((
                "suggested_names".to_string(),
                "needs a proposal_model_version".to_string()
            ))
        );
        let withheld = Provenance {
            proposal_model_version: Some("trick-v1".to_string()),
            suggested_names: vec![],
            suggestions_withheld: true,
        };
        assert_eq!(
            provenance_problem(&withheld, &model_label),
            Some((
                "labels".to_string(),
                "origin \"model\" is impossible on a clip whose suggestions were withheld"
                    .to_string()
            ))
        );
        assert_eq!(provenance_problem(&no_model, &[]), None);
    }
}
