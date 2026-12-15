//! Env-based configuration, including the two background-job intervals.
//! Every variable is checked at startup and all problems are reported
//! together, so a misconfigured deploy fails fast with one actionable
//! message instead of crashing on first use.

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;

use crate::ratelimit::{ProxyRange, parse_proxy_range};

/// The required variables, in the order the problems are listed.
pub const REQUIRED_ENV: [&str; 11] = [
    "DATABASE_URL",
    "R2_ACCOUNT_ID",
    "R2_ACCESS_KEY_ID",
    "R2_SECRET_ACCESS_KEY",
    "R2_BUCKET",
    "APP_BUNDLE_ID",
    "APPLE_TEAM_ID",
    "APPLE_KEY_ID",
    "APPLE_PRIVATE_KEY",
    "APPLE_REFRESH_TOKEN_KEY",
    "TURNIP_PIPELINE_KEY",
];

pub const DEFAULT_PORT: u16 = 3000;

/// Default `CURRENT_DISCLOSURE_VERSION`: the app's disclosure that says
/// attribution is kept until deletion.
pub const DEFAULT_DISCLOSURE_VERSION: u32 = 3;

/// Default `INGEST_POLL_INTERVAL_MS`.
pub const DEFAULT_INGEST_INTERVAL_MS: u64 = 30_000;

/// Default `RETENTION_INTERVAL_MS`.
pub const DEFAULT_RETENTION_INTERVAL_MS: u64 = 60 * 60 * 1000;

/// The interval cap, 2^31-1 ms (~24.8 days): anything larger falls back to
/// the default, as `docs/DEPLOYMENT.md` §2 documents for both intervals.
pub const MAX_TIMER_MS: u64 = 2_147_483_647;

/// The farm's own callback route; `AUTH_REDIRECT_URI` must point at it.
pub const ADMIN_CALLBACK_PATH: &str = "/auth/callback";

/// What every Google OAuth client ID ends in.
pub const GOOGLE_CLIENT_ID_SUFFIX: &str = ".apps.googleusercontent.com";

/// The required `AUTH_*` variables: set together or not at all.
pub const ADMIN_AUTH_ENV: [&str; 4] = [
    "AUTH_ISSUER",
    "AUTH_CLIENT_ID",
    "AUTH_CLIENT_SECRET",
    "AUTH_REDIRECT_URI",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct R2Config {
    pub account_id: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub bucket: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppleConfig {
    pub team_id: String,
    pub key_id: String,
    /// PKCS#8 PEM of the .p8 key, with literal `\n` escapes resolved.
    pub private_key_pem: String,
    /// AES-256-GCM key for `users.apple_refresh_token`: exactly 32 bytes.
    pub refresh_token_key: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminAuthConfig {
    pub issuer: String,
    pub back_channel_url: Option<String>,
    pub client_id: String,
    pub client_secret: String,
    pub redirect_uri: String,
    pub audience: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub port: u16,
    pub database_url: String,
    pub r2: R2Config,
    /// Sign in with Apple `aud` claim and client_id.
    pub app_bundle_id: String,
    pub apple: AppleConfig,
    /// Service key for the pipeline endpoints.
    pub pipeline_key: String,
    /// The `aud` of the Google ID tokens `POST /api/auth/google` accepts:
    /// the OAuth client ID the Android app asks Google for
    /// (`GOOGLE_CLIENT_ID`). `None` when unset: Google sign-in is off.
    pub google_client_id: Option<String>,
    /// The `aud` of the Apple identity tokens the `/forget-me` page sends
    /// (`APPLE_WEB_CLIENT_ID`): a Services ID grouped with the app's App ID
    /// (BACKEND_DESIGN.md §7.1 "Apple on the web"). `None` when unset: the
    /// page offers no Apple sign-in.
    pub apple_web_client_id: Option<String>,
    /// The maintainer's sign-in through the auth service. `None` when the
    /// `AUTH_*` variables are unset: the admin endpoints are off.
    pub admin_auth: Option<AdminAuthConfig>,
    /// Proxies, besides loopback, whose X-Forwarded-For the per-IP rate
    /// limits read through. Empty when unset.
    pub trusted_proxies: Vec<ProxyRange>,
    /// The contribution disclosure version the app must have recorded.
    pub current_disclosure_version: u32,
    /// The ingest poll interval (`INGEST_POLL_INTERVAL_MS`); 0 disables.
    pub ingest_interval_ms: u64,
    /// The retention repeat interval (`RETENTION_INTERVAL_MS`); 0 disables.
    pub retention_interval_ms: u64,
    /// Directory holding the built web client (`CLIENT_DIR`).
    pub client_dir: Option<PathBuf>,
}

/// Every configuration problem found, printed as
/// `Invalid configuration:\n  - ...`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError(pub Vec<String>);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "Invalid configuration:")?;
        for problem in &self.0 {
            writeln!(f, "  - {problem}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ConfigError {}

/// Loads the configuration from `env`, collecting every problem before
/// failing.
pub fn load_config(env: &HashMap<String, String>) -> Result<Config, ConfigError> {
    let mut problems: Vec<String> = Vec::new();

    let get = |name: &str| env.get(name).map(String::as_str);

    let mut required: HashMap<&str, &str> = HashMap::new();
    for name in REQUIRED_ENV {
        match get(name) {
            Some(value) if !value.trim().is_empty() => {
                required.insert(name, value);
            }
            _ => problems.push(format!("{name} is required")),
        }
    }

    let port = parse_port(get("PORT"));
    if port.is_none() {
        problems.push(format!(
            "PORT must be an integer between 1 and 65535 (got \"{}\")",
            get("PORT").unwrap_or("")
        ));
    }

    // .env files often carry the PEM on one line with literal \n escapes.
    let private_key_pem = required
        .get("APPLE_PRIVATE_KEY")
        .map(|pem| pem.replace("\\n", "\n").trim().to_string());
    if let Some(pem) = &private_key_pem {
        if !pem.starts_with("-----BEGIN PRIVATE KEY-----") {
            problems.push(
                "APPLE_PRIVATE_KEY must be the PKCS#8 PEM contents of the .p8 key".to_string(),
            );
        } else if !is_valid_es256_pkcs8(pem) {
            // The .p8 key passes the PEM shape check but can still be
            // malformed; importing it here fails fast in the same error
            // format.
            problems.push("APPLE_PRIVATE_KEY is not a valid ES256 PKCS#8 key".to_string());
        }
    }

    let refresh_token_key = required
        .get("APPLE_REFRESH_TOKEN_KEY")
        .and_then(|raw| parse_refresh_token_key(raw));
    if required.contains_key("APPLE_REFRESH_TOKEN_KEY") && refresh_token_key.is_none() {
        problems.push("APPLE_REFRESH_TOKEN_KEY must be 32 random bytes, base64-encoded".to_string());
    }

    let mut trusted_proxies: Vec<ProxyRange> = Vec::new();
    for entry in get("TRUSTED_PROXIES").unwrap_or("").split(',') {
        if entry.trim().is_empty() {
            continue;
        }
        match parse_proxy_range(entry) {
            Some(range) => trusted_proxies.push(range),
            None => problems.push(format!(
                "TRUSTED_PROXIES entry \"{}\" is not an IP address or CIDR range",
                entry.trim()
            )),
        }
    }

    let google_client_id = parse_google_client_id(get("GOOGLE_CLIENT_ID"), &mut problems);
    let apple_web_client_id = parse_apple_web_client_id(
        get("APPLE_WEB_CLIENT_ID"),
        required.get("APP_BUNDLE_ID").map(|value| value.trim()),
        &mut problems,
    );

    let admin_auth = parse_admin_auth(env, &mut problems);

    let current_disclosure_version = parse_disclosure_version(get("CURRENT_DISCLOSURE_VERSION"));
    if current_disclosure_version.is_none() {
        problems.push(format!(
            "CURRENT_DISCLOSURE_VERSION must be a positive integer (got \"{}\")",
            get("CURRENT_DISCLOSURE_VERSION").unwrap_or("")
        ));
    }

    if !problems.is_empty()
        || port.is_none()
        || current_disclosure_version.is_none()
        || private_key_pem.is_none()
        || refresh_token_key.is_none()
    {
        return Err(ConfigError(problems));
    }

    Ok(Config {
        port: port.unwrap(),
        database_url: required["DATABASE_URL"].to_string(),
        r2: R2Config {
            account_id: required["R2_ACCOUNT_ID"].to_string(),
            access_key_id: required["R2_ACCESS_KEY_ID"].to_string(),
            secret_access_key: required["R2_SECRET_ACCESS_KEY"].to_string(),
            bucket: required["R2_BUCKET"].to_string(),
        },
        app_bundle_id: required["APP_BUNDLE_ID"].to_string(),
        apple: AppleConfig {
            team_id: required["APPLE_TEAM_ID"].to_string(),
            key_id: required["APPLE_KEY_ID"].to_string(),
            private_key_pem: private_key_pem.unwrap(),
            refresh_token_key: refresh_token_key.unwrap(),
        },
        pipeline_key: required["TURNIP_PIPELINE_KEY"].to_string(),
        google_client_id,
        apple_web_client_id,
        admin_auth,
        trusted_proxies,
        current_disclosure_version: current_disclosure_version.unwrap(),
        ingest_interval_ms: parse_interval_ms(
            get("INGEST_POLL_INTERVAL_MS"),
            DEFAULT_INGEST_INTERVAL_MS,
        ),
        retention_interval_ms: parse_interval_ms(
            get("RETENTION_INTERVAL_MS"),
            DEFAULT_RETENTION_INTERVAL_MS,
        ),
        client_dir: get("CLIENT_DIR")
            .map(str::trim)
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from),
    })
}

/// An https URL, or http on a loopback host (local development), with no
/// query or fragment.
fn is_web_url(raw: &str) -> Option<url::Url> {
    let url = url::Url::parse(raw).ok()?;
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "::1"));
    let ok = url.scheme() == "https" || (url.scheme() == "http" && loopback);
    if ok && url.query().is_none() && url.fragment().is_none() {
        Some(url)
    } else {
        None
    }
}

/// `GOOGLE_CLIENT_ID`: unset or blank turns Google sign-in off; set, it must
/// look like a Google OAuth client ID, so a pasted secret or project number
/// fails the boot instead of every sign-in.
fn parse_google_client_id(raw: Option<&str>, problems: &mut Vec<String>) -> Option<String> {
    let value = raw.map(str::trim).filter(|value| !value.is_empty())?;
    let well_formed = value.len() > GOOGLE_CLIENT_ID_SUFFIX.len()
        && value.ends_with(GOOGLE_CLIENT_ID_SUFFIX)
        && value.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.');
    if !well_formed {
        problems.push(format!(
            "GOOGLE_CLIENT_ID must be a Google OAuth client ID ending in {GOOGLE_CLIENT_ID_SUFFIX}"
        ));
        return None;
    }
    Some(value.to_string())
}

/// `APPLE_WEB_CLIENT_ID`: optional; a Services ID is a reverse-DNS
/// identifier, and it can't be the app's own bundle ID, whose tokens the
/// web page must not be able to pass off as its own.
fn parse_apple_web_client_id(
    raw: Option<&str>,
    app_bundle_id: Option<&str>,
    problems: &mut Vec<String>,
) -> Option<String> {
    let value = raw.map(str::trim).filter(|value| !value.is_empty())?;
    let well_formed = value.contains('.')
        && !value.starts_with('.')
        && !value.ends_with('.')
        && value.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.');
    if !well_formed || Some(value) == app_bundle_id {
        problems.push(
            "APPLE_WEB_CLIENT_ID must be a Services ID (letters, digits, - and ., with a .) other than APP_BUNDLE_ID"
                .to_string(),
        );
        return None;
    }
    Some(value.to_string())
}

fn parse_admin_auth(env: &HashMap<String, String>, problems: &mut Vec<String>) -> Option<AdminAuthConfig> {
    let value = |name: &str| {
        env.get(name)
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    let set: Vec<&str> = ADMIN_AUTH_ENV
        .iter()
        .copied()
        .filter(|name| value(name).is_some())
        .collect();
    let optional: Vec<&str> = ["AUTH_BACKCHANNEL_URL", "AUTH_AUDIENCE"]
        .iter()
        .copied()
        .filter(|name| value(name).is_some())
        .collect();
    if set.is_empty() && optional.is_empty() {
        return None;
    }
    if set.len() < ADMIN_AUTH_ENV.len() {
        let missing: Vec<&str> = ADMIN_AUTH_ENV
            .iter()
            .copied()
            .filter(|name| value(name).is_none())
            .collect();
        problems.push(format!(
            "{} must be set with the other AUTH_* variables, or none of them",
            missing.join(", ")
        ));
        return None;
    }
    let issuer = value("AUTH_ISSUER").unwrap();
    let redirect_uri = value("AUTH_REDIRECT_URI").unwrap();
    let back_channel_url = value("AUTH_BACKCHANNEL_URL");
    let before = problems.len();
    if is_web_url(&issuer).is_none() {
        problems.push("AUTH_ISSUER must be an https URL (http only for localhost)".to_string());
    }
    match is_web_url(&redirect_uri) {
        Some(redirect) if redirect.path() == ADMIN_CALLBACK_PATH => {}
        _ => problems.push(format!(
            "AUTH_REDIRECT_URI must be this farm's https URL ending in {ADMIN_CALLBACK_PATH}"
        )),
    }
    if let Some(back) = &back_channel_url {
        let valid = url::Url::parse(back).is_ok_and(|url| {
            (url.scheme() == "https" || url.scheme() == "http")
                && url.query().is_none()
                && url.fragment().is_none()
        });
        if !valid {
            problems.push("AUTH_BACKCHANNEL_URL must be an http or https URL with no query".to_string());
        }
    }
    if problems.len() > before {
        return None;
    }
    Some(AdminAuthConfig {
        issuer,
        back_channel_url,
        client_id: value("AUTH_CLIENT_ID").unwrap(),
        client_secret: value("AUTH_CLIENT_SECRET").unwrap(),
        redirect_uri,
        audience: value("AUTH_AUDIENCE"),
    })
}

fn parse_disclosure_version(raw: Option<&str>) -> Option<u32> {
    let Some(raw) = raw else {
        return Some(DEFAULT_DISCLOSURE_VERSION);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some(DEFAULT_DISCLOSURE_VERSION);
    }
    if !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let version: u64 = trimmed.parse().ok()?;
    if (1..=2_147_483_647).contains(&version) {
        Some(version as u32)
    } else {
        None
    }
}

fn parse_refresh_token_key(raw: &str) -> Option<[u8; 32]> {
    use base64::Engine;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // The shape check (`^[A-Za-z0-9+/]+={0,2}$`): base64 characters, then
    // at most two `=` padding characters.
    let unpadded = trimmed.trim_end_matches('=');
    if unpadded.is_empty()
        || !unpadded
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '/')
        || trimmed.len() - unpadded.len() > 2
    {
        return None;
    }
    // Missing padding is accepted, so an unpadded 43-char key is valid;
    // pad it back before the strict decode.
    let mut padded = unpadded.to_string();
    while padded.len() % 4 != 0 {
        padded.push('=');
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(padded)
        .ok()?;
    if bytes.len() == 32 {
        let mut key = [0u8; 32];
        key.copy_from_slice(&bytes);
        Some(key)
    } else {
        None
    }
}

fn parse_port(raw: Option<&str>) -> Option<u16> {
    let Some(raw) = raw else {
        return Some(DEFAULT_PORT);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some(DEFAULT_PORT);
    }
    if !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port: u32 = trimmed.parse().ok()?;
    if (1..=65535).contains(&port) {
        Some(port as u16)
    } else {
        None
    }
}

/// Parses an interval env var: empty means the default; a non-integer,
/// negative, or over-`MAX_TIMER_MS` value also falls back to the default
/// (silently — this is not a configuration problem).
pub fn parse_interval_ms(raw: Option<&str>, default_ms: u64) -> u64 {
    let Some(raw) = raw else { return default_ms };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return default_ms;
    }
    let Ok(ms) = trimmed.parse::<f64>() else {
        return default_ms;
    };
    if ms.is_finite() && ms.fract() == 0.0 && ms >= 0.0 && ms <= MAX_TIMER_MS as f64 {
        ms as u64
    } else {
        default_ms
    }
}

// ---------------------------------------------------------------------------
// ES256 PKCS#8 validation
// ---------------------------------------------------------------------------

/// Whether `pem` is a valid ES256 (P-256) PKCS#8 private key: the PEM shape
/// check in `load_config` only proves the header; this parses the DER the
/// way importing the key would, without keeping any key material around.
/// `auth` imports the key for real when it needs to sign.
pub fn is_valid_es256_pkcs8(pem: &str) -> bool {
    let body: String = pem
        .lines()
        .filter(|line| {
            let line = line.trim();
            !line.starts_with("-----BEGIN") && !line.starts_with("-----END")
        })
        .collect::<Vec<_>>()
        .join("");
    use base64::Engine;
    let Ok(der) = base64::engine::general_purpose::STANDARD.decode(body.as_bytes()) else {
        return false;
    };
    let mut reader = DerReader(&der);
    // SEQUENCE { INTEGER 0, SEQUENCE { OID ecPublicKey, OID prime256v1 },
    //            OCTET STRING { SEQUENCE { INTEGER 1, OCTET STRING 32, ... } } }
    let Ok(top) = reader.read_tlv(0x30) else {
        return false;
    };
    if !reader.at_end() {
        return false;
    }
    let mut top = DerReader(top);
    let Ok(version) = top.read_tlv(0x02) else {
        return false;
    };
    if version != [0] {
        return false;
    }
    let Ok(alg) = top.read_tlv(0x30) else {
        return false;
    };
    let mut alg = DerReader(alg);
    // 1.2.840.10045.2.1 (ecPublicKey)
    if alg.read_tlv(0x06).ok() != Some([0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01].as_slice()) {
        return false;
    }
    // 1.2.840.10045.3.1.7 (prime256v1)
    if alg.read_tlv(0x06).ok() != Some([0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07].as_slice()) {
        return false;
    }
    let Ok(private) = top.read_tlv(0x04) else {
        return false;
    };
    let mut key = DerReader(private);
    // The octet string holds the ECPrivateKey SEQUENCE itself.
    let Ok(ec_key) = key.read_tlv(0x30) else {
        return false;
    };
    let mut key = DerReader(ec_key);
    let Ok(key_version) = key.read_tlv(0x02) else {
        return false;
    };
    if key_version != [1] {
        return false;
    }
    let Ok(secret) = key.read_tlv(0x04) else {
        return false;
    };
    secret.len() == 32
}

/// A minimal DER reader: tag + length + content, no indefinite lengths.
struct DerReader<'a>(&'a [u8]);

impl<'a> DerReader<'a> {
    fn at_end(&self) -> bool {
        self.0.is_empty()
    }

    fn read_tlv(&mut self, tag: u8) -> Result<&'a [u8], ()> {
        let [actual, len_byte, rest @ ..] = self.0 else {
            return Err(());
        };
        if *actual != tag {
            return Err(());
        }
        let (len, rest) = if len_byte & 0x80 == 0 {
            (*len_byte as usize, rest)
        } else {
            let count = (len_byte & 0x7f) as usize;
            if count == 0 || count > 4 || rest.len() < count {
                return Err(());
            }
            let mut len = 0usize;
            for byte in &rest[..count] {
                len = (len << 8) | (*byte as usize);
            }
            (len, &rest[count..])
        };
        if rest.len() < len {
            return Err(());
        }
        let (content, rest) = rest.split_at(len);
        self.0 = rest;
        Ok(content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    /// A real P-256 PKCS#8 key, generated once with openssl for the tests
    /// (never a production key): `openssl ecparam -genkey -name prime256v1
    /// -noout -out key.pem` then `openssl pkcs8 -topk8 -nocrypt`.
    const TEST_PEM: &str = "-----BEGIN PRIVATE KEY-----\nMIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgfPA9DdrpCk6IS6Jw\nhI+Mpq8Pbatraebq8WemMHcQwZehRANCAASpaCrUH0sGH9ywhWF2CgWK7YjJahaB\nm5UxhA4dpeH4Cf2zAELtJ8YjbqqiMO0HbqNtj6eZvEWdMG2zmc+VHi1U\n-----END PRIVATE KEY-----";

    fn valid_env() -> HashMap<String, String> {
        env(&[
            ("DATABASE_URL", "postgres://postgres:postgres@127.0.0.1:5432/farm"),
            ("R2_ACCOUNT_ID", "account"),
            ("R2_ACCESS_KEY_ID", "access"),
            ("R2_SECRET_ACCESS_KEY", "secret"),
            ("R2_BUCKET", "bucket"),
            ("APP_BUNDLE_ID", "kim.hoie.turnip"),
            ("APPLE_TEAM_ID", "TEAM123456"),
            ("APPLE_KEY_ID", "KEY1234567"),
            ("APPLE_PRIVATE_KEY", TEST_PEM),
            ("APPLE_REFRESH_TOKEN_KEY", &base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                [7u8; 32],
            )),
            ("TURNIP_PIPELINE_KEY", "pipeline-key"),
        ])
    }

    #[test]
    fn accepts_a_valid_environment() {
        let config = load_config(&valid_env()).expect("the valid env loads");
        assert_eq!(config.port, 3000);
        assert_eq!(config.current_disclosure_version, 3);
        assert_eq!(config.ingest_interval_ms, 30_000);
        assert_eq!(config.retention_interval_ms, 3_600_000);
        assert_eq!(config.admin_auth, None);
        assert_eq!(config.google_client_id, None);
        assert_eq!(config.apple_web_client_id, None);
        assert!(config.trusted_proxies.is_empty());
        assert_eq!(config.client_dir, None);
    }

    #[test]
    fn google_client_id_is_optional_and_must_be_a_client_id() {
        let client_id = "123456789012-abc123def456.apps.googleusercontent.com";
        for (raw, expected) in [
            (client_id.to_string(), Some(client_id)),
            (format!("  {client_id}\n"), Some(client_id)),
            ("".to_string(), None),
            ("   ".to_string(), None),
        ] {
            let mut env = valid_env();
            env.insert("GOOGLE_CLIENT_ID".to_string(), raw.clone());
            let config = load_config(&env).expect("the env loads");
            assert_eq!(config.google_client_id.as_deref(), expected, "{raw:?}");
        }
        for raw in [
            "123456789012",
            ".apps.googleusercontent.com",
            "GOCSPX-secret",
            "123-abc.apps.googleusercontent.com.evil.test",
            "123 abc.apps.googleusercontent.com",
        ] {
            let mut env = valid_env();
            env.insert("GOOGLE_CLIENT_ID".to_string(), raw.to_string());
            let error = load_config(&env).expect_err(raw);
            assert_eq!(
                error.0,
                vec!["GOOGLE_CLIENT_ID must be a Google OAuth client ID ending in .apps.googleusercontent.com".to_string()],
                "{raw}"
            );
        }
    }

    #[test]
    fn apple_web_client_id_is_optional_and_must_be_a_services_id() {
        for (raw, expected) in [
            ("com.example.turnip.web", Some("com.example.turnip.web")),
            ("  com.example.turnip.web\n", Some("com.example.turnip.web")),
            ("", None),
            ("   ", None),
        ] {
            let mut env = valid_env();
            env.insert("APPLE_WEB_CLIENT_ID".to_string(), raw.to_string());
            let config = load_config(&env).expect("the env loads");
            assert_eq!(config.apple_web_client_id.as_deref(), expected, "{raw:?}");
        }
        let bundle_id = valid_env()["APP_BUNDLE_ID"].clone();
        for raw in ["turnipweb", ".com.example", "com.example.", "com.example turnip", "com.example/turnip", bundle_id.as_str()] {
            let mut env = valid_env();
            env.insert("APPLE_WEB_CLIENT_ID".to_string(), raw.to_string());
            let error = load_config(&env).expect_err(raw);
            assert_eq!(
                error.0,
                vec!["APPLE_WEB_CLIENT_ID must be a Services ID (letters, digits, - and ., with a .) other than APP_BUNDLE_ID".to_string()],
                "{raw}"
            );
        }
    }

    #[test]
    fn lists_every_missing_required_variable() {
        let error = load_config(&HashMap::new()).unwrap_err();
        for name in REQUIRED_ENV {
            assert!(
                error.0.iter().any(|p| p == &format!("{name} is required")),
                "missing {name} in {error}"
            );
        }
        assert!(error.to_string().starts_with("Invalid configuration:\n  - "));
    }

    #[test]
    fn empty_required_values_count_as_missing() {
        let mut env = valid_env();
        env.insert("R2_BUCKET".to_string(), "   ".to_string());
        let error = load_config(&env).unwrap_err();
        assert!(error.0.contains(&"R2_BUCKET is required".to_string()));
    }

    #[test]
    fn port_must_be_an_integer_from_1_to_65535() {
        for port in ["0", "65536", "abc", "3000.5"] {
            let mut env = valid_env();
            env.insert("PORT".to_string(), port.to_string());
            let error = load_config(&env).unwrap_err();
            assert!(
                error
                    .0
                    .contains(&format!("PORT must be an integer between 1 and 65535 (got \"{port}\")")),
                "{port}: {error}"
            );
        }
        let mut env = valid_env();
        env.insert("PORT".to_string(), "4000".to_string());
        assert_eq!(load_config(&env).unwrap().port, 4000);
    }

    #[test]
    fn private_key_must_be_a_pkcs8_pem_and_a_valid_es256_key() {
        let mut env = valid_env();
        env.insert("APPLE_PRIVATE_KEY".to_string(), "not a pem".to_string());
        let error = load_config(&env).unwrap_err();
        assert!(error
            .0
            .contains(&"APPLE_PRIVATE_KEY must be the PKCS#8 PEM contents of the .p8 key".to_string()));
        // The right shape but not a key: 32 zero bytes are not DER.
        let garbage = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [0u8; 32])
        );
        env.insert("APPLE_PRIVATE_KEY".to_string(), garbage);
        let error = load_config(&env).unwrap_err();
        assert!(error
            .0
            .contains(&"APPLE_PRIVATE_KEY is not a valid ES256 PKCS#8 key".to_string()));
    }

    #[test]
    fn refresh_token_key_must_be_32_bytes_base64() {
        for key in [
            "AAAA".to_string(),
            "not-base64!!".to_string(),
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [0u8; 16]),
        ] {
            let mut env = valid_env();
            env.insert("APPLE_REFRESH_TOKEN_KEY".to_string(), key.clone());
            let error = load_config(&env).unwrap_err();
            assert!(
                error
                    .0
                    .contains(&"APPLE_REFRESH_TOKEN_KEY must be 32 random bytes, base64-encoded".to_string()),
                "{key}: {error}"
            );
        }
    }

    #[test]
    fn refresh_token_key_accepts_missing_padding() {
        // 32 bytes base64-encode to 44 chars with one `=`; the unpadded
        // 43-char form is a valid key too, so it must boot.
        let padded = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            [7u8; 32],
        );
        assert_eq!(padded.len(), 44);
        let unpadded = padded.trim_end_matches('=').to_string();
        assert_eq!(unpadded.len(), 43);
        let mut env = valid_env();
        env.insert("APPLE_REFRESH_TOKEN_KEY".to_string(), unpadded);
        let config = load_config(&env).expect("the unpadded key loads");
        assert_eq!(config.apple.refresh_token_key, [7u8; 32]);
        // A body whose length is 1 mod 4 can never decode, padded or not.
        let mut env = valid_env();
        env.insert("APPLE_REFRESH_TOKEN_KEY".to_string(), "AAAAA".to_string());
        assert!(load_config(&env).is_err());
    }

    #[test]
    fn partial_auth_set_names_the_missing_variables() {
        let mut env = valid_env();
        env.insert("AUTH_ISSUER".to_string(), "https://auth.example.test".to_string());
        let error = load_config(&env).unwrap_err();
        assert!(error.0.contains(
            &"AUTH_CLIENT_ID, AUTH_CLIENT_SECRET, AUTH_REDIRECT_URI must be set with the other AUTH_* variables, or none of them"
                .to_string()
        ));
    }

    #[test]
    fn auth_urls_are_validated() {
        let mut env = valid_env();
        env.insert("AUTH_ISSUER".to_string(), "not-a-url".to_string());
        env.insert("AUTH_CLIENT_ID".to_string(), "turnip-farm".to_string());
        env.insert("AUTH_CLIENT_SECRET".to_string(), "secret".to_string());
        env.insert(
            "AUTH_REDIRECT_URI".to_string(),
            "https://auth.example.test/auth/callback".to_string(),
        );
        let error = load_config(&env).unwrap_err();
        assert!(error
            .0
            .contains(&"AUTH_ISSUER must be an https URL (http only for localhost)".to_string()));

        let mut env = valid_env();
        env.insert("AUTH_ISSUER".to_string(), "https://auth.example.test".to_string());
        env.insert("AUTH_CLIENT_ID".to_string(), "turnip-farm".to_string());
        env.insert("AUTH_CLIENT_SECRET".to_string(), "secret".to_string());
        env.insert(
            "AUTH_REDIRECT_URI".to_string(),
            "https://auth.example.test/login".to_string(),
        );
        let error = load_config(&env).unwrap_err();
        assert!(error.0.contains(
            &"AUTH_REDIRECT_URI must be this farm's https URL ending in /auth/callback".to_string()
        ));

        let mut env = valid_env();
        env.insert("AUTH_ISSUER".to_string(), "https://auth.example.test".to_string());
        env.insert("AUTH_CLIENT_ID".to_string(), "turnip-farm".to_string());
        env.insert("AUTH_CLIENT_SECRET".to_string(), "secret".to_string());
        env.insert(
            "AUTH_REDIRECT_URI".to_string(),
            "http://127.0.0.1:3000/auth/callback".to_string(),
        );
        assert!(load_config(&env).unwrap().admin_auth.is_some());
    }

    #[test]
    fn disclosure_version_must_be_a_positive_integer_in_range() {
        for version in ["0", "-1", "abc", "2147483648"] {
            let mut env = valid_env();
            env.insert("CURRENT_DISCLOSURE_VERSION".to_string(), version.to_string());
            let error = load_config(&env).unwrap_err();
            assert!(
                error.0.contains(&format!(
                    "CURRENT_DISCLOSURE_VERSION must be a positive integer (got \"{version}\")"
                )),
                "{version}: {error}"
            );
        }
    }

    #[test]
    fn trusted_proxies_entries_must_be_ips_or_cidrs() {
        let mut env = valid_env();
        env.insert(
            "TRUSTED_PROXIES".to_string(),
            "10.0.0.0/8, not-an-ip".to_string(),
        );
        let error = load_config(&env).unwrap_err();
        assert!(error.0.contains(
            &"TRUSTED_PROXIES entry \"not-an-ip\" is not an IP address or CIDR range".to_string()
        ));
    }

    #[test]
    fn interval_values_above_the_timer_cap_fall_back_to_the_default() {
        // The documented cap (DEPLOYMENT.md §2): a value above 2^31-1 ms
        // falls back to the default instead of being honoured.
        assert_eq!(parse_interval_ms(Some("2147483647"), 30_000), 2_147_483_647);
        assert_eq!(parse_interval_ms(Some("2147483648"), 30_000), 30_000);
        assert_eq!(parse_interval_ms(Some("99999999999"), 3_600_000), 3_600_000);
        assert_eq!(parse_interval_ms(Some("abc"), 30_000), 30_000);
        assert_eq!(parse_interval_ms(Some("-5"), 30_000), 30_000);
        assert_eq!(parse_interval_ms(Some("30.5"), 30_000), 30_000);
        assert_eq!(parse_interval_ms(Some(""), 30_000), 30_000);
        assert_eq!(parse_interval_ms(None, 30_000), 30_000);
        assert_eq!(parse_interval_ms(Some("0"), 30_000), 0);
        assert_eq!(parse_interval_ms(Some("100"), 30_000), 100);
    }
}
