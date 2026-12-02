//! Key conventions (ported from `src/r2/keys.ts`, BACKEND_DESIGN.md
//! §1.2.9, §7.3). Cross-PR contract with the ingest worker: the presigned
//! upload URL from POST /api/sources MUST target the staging key
//! `staging/<source_id>.tkp1.gz` — that is the exact key the ingest worker
//! polls. The canonical key is deterministic per the design doc.

pub const STAGING_PREFIX: &str = "staging/";

pub fn staging_key_for(source_id: &str) -> String {
    format!("{STAGING_PREFIX}{source_id}.tkp1.gz")
}

pub fn canonical_key_for(source_id: &str) -> String {
    format!("poses/{source_id}.tkp1.gz")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        assert_eq!(staging_key_for("abcd"), "staging/abcd.tkp1.gz");
        assert_eq!(canonical_key_for("abcd"), "poses/abcd.tkp1.gz");
    }
}
