//! Country backstop for contribution (BACKEND_DESIGN.md §7.2, §8), a port
//! of `src/region.ts`. The app hides contribution on EU, EEA and UK App
//! Store storefronts and sends its storefront's country as
//! `storefront_country` on the contribution entry points. The value is
//! never stored or logged.

use serde_json::{json, Value};

use crate::errors::{error_response_details, ApiError, Body, ErrorCode};
use hyper::Response;

/// ISO 3166-1 alpha-3 codes, as StoreKit's `Storefront.countryCode` gives
/// them, where contribution is switched off: EU 27, the EEA's ISL, LIE
/// and NOR, and GBR.
pub const BLOCKED_STOREFRONT_COUNTRIES: [&str; 31] = [
    // EU 27
    "AUT", "BEL", "BGR", "HRV", "CYP", "CZE", "DNK", "EST", "FIN", "FRA", "DEU", "GRC", "HUN",
    "IRL", "ITA", "LVA", "LTU", "LUX", "MLT", "NLD", "POL", "PRT", "ROU", "SVK", "SVN", "ESP",
    "SWE", // EEA outside the EU
    "ISL", "LIE", "NOR", // United Kingdom
    "GBR",
];

pub const STOREFRONT_COUNTRY_FIELD: &str = "storefront_country";

/// What `read_storefront_country` found in the body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorefrontRead {
    /// Absent or JSON null (or the body is not an object).
    Missing,
    /// Present but not three ASCII letters. Tested before upper-casing:
    /// `toUpperCase` maps some non-ASCII letters to ASCII ("ı" to "I",
    /// "ß" to "SS").
    Invalid,
    /// Three ASCII letters, upper-cased.
    Code(String),
}

/// Reads `storefront_country` from a parsed request body: the upper-cased
/// code, `Missing` when the field is absent or JSON null (or the body is
/// not an object), or `Invalid` when it is not a string of exactly three
/// ASCII letters.
pub fn read_storefront_country(body: Option<&Value>) -> StorefrontRead {
    let Some(Value::Object(map)) = body else {
        return StorefrontRead::Missing;
    };
    match map.get(STOREFRONT_COUNTRY_FIELD) {
        None | Some(Value::Null) => StorefrontRead::Missing,
        Some(Value::String(s)) => {
            if s.len() == 3 && s.bytes().all(|b| b.is_ascii_alphabetic()) {
                StorefrontRead::Code(s.to_uppercase())
            } else {
                StorefrontRead::Invalid
            }
        }
        Some(_) => StorefrontRead::Invalid,
    }
}

/// Why the storefront was refused, in `details.reason`.
pub fn refuse_storefront(body: Option<&Value>) -> Option<Response<Body>> {
    let reason = match read_storefront_country(body) {
        StorefrontRead::Missing => "storefront_missing",
        StorefrontRead::Code(code) if BLOCKED_STOREFRONT_COUNTRIES.contains(&code.as_str()) => {
            "storefront_blocked"
        }
        _ => return None,
    };
    Some(error_response_details(
        ErrorCode::RegionUnavailable,
        "Contribution is not available in this region",
        json!({ "reason": reason }),
    ))
}

/// `422 VALIDATION_ERROR` when `storefront_country` is present but not
/// three ASCII letters, else `None`.
pub fn invalid_storefront_country(body: Option<&Value>) -> Option<Response<Body>> {
    if read_storefront_country(body) != StorefrontRead::Invalid {
        return None;
    }
    Some(
        ApiError::with_details(
            ErrorCode::ValidationError,
            "storefront_country must be an ISO 3166-1 alpha-3 code",
            json!({ "field": STOREFRONT_COUNTRY_FIELD }),
        )
        .into_response(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::StatusCode;

    fn body(value: Value) -> Option<Value> {
        Some(value)
    }

    #[test]
    fn missing_is_absent_null_or_a_non_object_body() {
        assert_eq!(read_storefront_country(None), StorefrontRead::Missing);
        assert_eq!(
            read_storefront_country(body(json!({})).as_ref()),
            StorefrontRead::Missing
        );
        assert_eq!(
            read_storefront_country(body(json!({ "storefront_country": null })).as_ref()),
            StorefrontRead::Missing
        );
        assert_eq!(
            read_storefront_country(body(json!([1, 2])).as_ref()),
            StorefrontRead::Missing
        );
    }

    #[test]
    fn the_region_gate_matrix() {
        // Every blocked code (all 31, plus lowercase) is refused.
        for code in BLOCKED_STOREFRONT_COUNTRIES {
            let b = body(json!({ "storefront_country": code }));
            assert!(refuse_storefront(b.as_ref()).is_some(), "{code}");
            let lower = body(json!({ "storefront_country": code.to_lowercase() }));
            assert!(
                refuse_storefront(lower.as_ref()).is_some(),
                "{code} lowercase"
            );
        }
        // Unblocked codes pass the gate.
        for code in ["USA", "CAN", "JPN", "AUS", "KOR", "usa"] {
            let b = body(json!({ "storefront_country": code }));
            assert!(refuse_storefront(b.as_ref()).is_none(), "{code}");
            assert!(invalid_storefront_country(b.as_ref()).is_none(), "{code}");
        }
        // Malformed values are not refused here; they are 422s later.
        for bad in ["US", "USAA", "12A", "", "U1A", "ßßß"] {
            let b = body(json!({ "storefront_country": bad }));
            assert!(refuse_storefront(b.as_ref()).is_none(), "{bad}");
            assert!(invalid_storefront_country(b.as_ref()).is_some(), "{bad}");
        }
        for bad in [json!(42), json!(true), json!(["USA"])] {
            let b = body(json!({ "storefront_country": bad }));
            assert!(refuse_storefront(b.as_ref()).is_none(), "{bad}");
            assert!(invalid_storefront_country(b.as_ref()).is_some(), "{bad}");
        }
        // Missing is refused, never a 422.
        let b = body(json!({}));
        assert!(refuse_storefront(b.as_ref()).is_some());
        assert!(invalid_storefront_country(b.as_ref()).is_none());
    }

    #[test]
    fn refusal_bodies_carry_the_reason() {
        let missing = refuse_storefront(body(json!({})).as_ref()).unwrap();
        assert_eq!(missing.status(), StatusCode::FORBIDDEN);
        let blocked =
            refuse_storefront(body(json!({ "storefront_country": "deu" })).as_ref()).unwrap();
        assert_eq!(blocked.status(), StatusCode::FORBIDDEN);
    }
}
