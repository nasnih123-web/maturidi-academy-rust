//! Production boot guard for secrets (audit C-1) — the Rust port of
//! `assert_production_secrets_ok` in `app/core/config.py`.
//!
//! In `production` and `staging` the binary refuses to start (see
//! `main.rs`) when `JWT_SECRET`, `ENCRYPTION_KEY`,
//! `STORAGE_SIGNING_SECRET` (and the optional `_PREVIOUS` key and the
//! `ENCRYPTION_KEYS` rotation map) are empty, a `CHANGE_ME*`
//! placeholder, a known weak value, shorter than 32 characters, or
//! reused across purposes. A deploy that forgot `JWT_SECRET` would
//! otherwise sign HS256 tokens with the public string `CHANGE_ME`, so
//! anyone could mint an admin token.
//!
//! Messages name only the setting, never its value. `dev` and `test`
//! never refuse, so local runs and the test suite stay light.

use crate::Config;

/// Minimum length of every secret in production (Python
/// `_MIN_SECRET_CHARS`).
pub const MIN_SECRET_CHARS: usize = 32;

/// Known weak/default values (Python `_KNOWN_WEAK_SECRETS`), compared
/// case-insensitively.
const KNOWN_WEAK: &[&str] = &[
    "password",
    "secret",
    "changeme",
    "12345678",
    "qwerty",
    "letmein",
    "admin",
    "minioadmin",
    "test",
    "dev",
    "development",
];

/// True for the environments that must run with real secrets.
pub fn is_strict_env(app_env: &str) -> bool {
    matches!(app_env.trim(), "production" | "staging")
}

/// Problems with one secret; empty means acceptable.
fn secret_problems(name: &str, value: &str, must_differ: &[(&str, &str)]) -> Vec<String> {
    let mut problems = Vec::new();
    let v = value.trim();
    if v.is_empty() || v == "CHANGE_ME" {
        problems.push(format!("{name}: placeholder/empty"));
        return problems;
    }
    if v.to_ascii_lowercase().contains("change_me") {
        problems.push(format!("{name}: contains placeholder pattern 'CHANGE_ME'"));
    }
    let chars = v.chars().count();
    if chars < MIN_SECRET_CHARS {
        problems.push(format!(
            "{name}: too short ({chars} < {MIN_SECRET_CHARS} chars)"
        ));
    }
    if KNOWN_WEAK.contains(&v.to_ascii_lowercase().as_str()) {
        problems.push(format!("{name}: known weak/default value"));
    }
    for (other_name, other) in must_differ {
        if !other.trim().is_empty() && v == other.trim() {
            problems.push(format!(
                "{name}: must not equal {other_name} (secret reuse)"
            ));
        }
    }
    problems
}

/// Every secret problem that must stop a production/staging boot.
/// Always empty outside `production`/`staging`.
pub fn validate_production_secrets(config: &Config) -> Vec<String> {
    if !is_strict_env(&config.app_env) {
        return Vec::new();
    }
    let mut bad = Vec::new();
    bad.extend(secret_problems(
        "JWT_SECRET",
        &config.jwt_secret,
        &[("ENCRYPTION_KEY", &config.encryption_key)],
    ));
    bad.extend(secret_problems(
        "ENCRYPTION_KEY",
        &config.encryption_key,
        &[],
    ));
    // Signed download / embed URLs must have their own key: without it
    // `storage_signing_keys` would have to reuse another secret.
    bad.extend(secret_problems(
        "STORAGE_SIGNING_SECRET",
        &config.storage_signing_secret,
        &[
            ("JWT_SECRET", &config.jwt_secret),
            ("ENCRYPTION_KEY", &config.encryption_key),
        ],
    ));
    let previous = config.storage_signing_secret_previous.trim();
    if !previous.is_empty() {
        bad.extend(secret_problems(
            "STORAGE_SIGNING_SECRET_PREVIOUS",
            previous,
            &[
                ("STORAGE_SIGNING_SECRET", &config.storage_signing_secret),
                ("JWT_SECRET", &config.jwt_secret),
            ],
        ));
    }
    // Key rotation map (`{"1": "...", "2": "..."}`): every key must be
    // real, and the current version must be reachable.
    if !config.encryption_keys.trim().is_empty() {
        match serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(
            &config.encryption_keys,
        ) {
            Ok(map) => {
                let mut has_current = false;
                for (version, material) in &map {
                    let material = material.as_str().unwrap_or("");
                    bad.extend(secret_problems(
                        &format!("ENCRYPTION_KEYS[{version}]"),
                        material,
                        &[],
                    ));
                    if version.trim().parse::<i64>().ok() == Some(config.encryption_key_version) {
                        has_current = true;
                    }
                }
                if !has_current && config.encryption_key.trim().is_empty() {
                    bad.push(
                        "ENCRYPTION_KEY_VERSION: current key not in ENCRYPTION_KEYS and ENCRYPTION_KEY empty"
                            .to_string(),
                    );
                }
            }
            Err(_) => bad.push("ENCRYPTION_KEYS: invalid JSON map".to_string()),
        }
    }
    let invalid = config.trusted_proxies.invalid_entries();
    if !invalid.is_empty() {
        bad.push(format!(
            "TRUSTED_PROXIES: {} entr{} not an IP or CIDR",
            invalid.len(),
            if invalid.len() == 1 {
                "y is"
            } else {
                "ies are"
            }
        ));
    }
    bad
}

/// Non-fatal boot warnings (logged, never refuse).
pub fn production_warnings(config: &Config) -> Vec<String> {
    let mut warnings = Vec::new();
    if is_strict_env(&config.app_env) && config.trusted_proxies.is_empty() {
        warnings.push(
            "TRUSTED_PROXIES and TRUSTED_PROXY_HOPS are both unset: X-Forwarded-For is ignored, so behind a reverse proxy every client shares the proxy's rate-limit bucket"
                .to_string(),
        );
    }
    warnings
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD_JWT: &str = "jwt-0123456789abcdef0123456789abcdef";
    const GOOD_ENC: &str = "enc-0123456789abcdef0123456789abcdef";
    const GOOD_SIGN: &str = "sig-0123456789abcdef0123456789abcdef";

    fn prod() -> Config {
        Config {
            app_env: "production".to_string(),
            jwt_secret: GOOD_JWT.to_string(),
            encryption_key: GOOD_ENC.to_string(),
            storage_signing_secret: GOOD_SIGN.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn dev_and_test_never_refuse() {
        for env in ["dev", "test"] {
            let c = Config {
                app_env: env.to_string(),
                ..Default::default()
            };
            assert!(validate_production_secrets(&c).is_empty(), "{env}");
        }
    }

    #[test]
    fn defaults_refuse_in_production_and_staging() {
        for env in ["production", "staging"] {
            let c = Config {
                app_env: env.to_string(),
                ..Default::default()
            };
            let p = validate_production_secrets(&c);
            assert!(p.iter().any(|m| m.starts_with("JWT_SECRET")), "{p:?}");
            assert!(p.iter().any(|m| m.starts_with("ENCRYPTION_KEY")), "{p:?}");
            assert!(
                p.iter().any(|m| m.starts_with("STORAGE_SIGNING_SECRET")),
                "{p:?}"
            );
        }
    }

    #[test]
    fn strong_distinct_secrets_pass() {
        assert!(validate_production_secrets(&prod()).is_empty());
    }

    #[test]
    fn placeholder_short_weak_and_reuse_are_rejected() {
        let mut c = prod();
        c.jwt_secret = "CHANGE_ME__generate_a_random_secret_please".to_string();
        assert!(validate_production_secrets(&c)
            .iter()
            .any(|m| m.contains("placeholder pattern")));

        let mut c = prod();
        c.encryption_key = "short".to_string();
        assert!(validate_production_secrets(&c)
            .iter()
            .any(|m| m.starts_with("ENCRYPTION_KEY: too short")));

        let mut c = prod();
        c.jwt_secret = GOOD_ENC.to_string();
        assert!(validate_production_secrets(&c)
            .iter()
            .any(|m| m.contains("secret reuse")));

        let mut c = prod();
        c.storage_signing_secret = GOOD_JWT.to_string();
        assert!(validate_production_secrets(&c)
            .iter()
            .any(|m| m.starts_with("STORAGE_SIGNING_SECRET: must not equal JWT_SECRET")));
    }

    #[test]
    fn messages_never_contain_secret_values() {
        let mut c = prod();
        c.jwt_secret = "CHANGE_ME_but_long_enough_to_pass_length_check".to_string();
        for m in validate_production_secrets(&c) {
            assert!(!m.contains(&c.jwt_secret), "{m}");
        }
    }

    #[test]
    fn encryption_keys_map_is_checked() {
        let mut c = prod();
        c.encryption_keys = r#"{"1": "CHANGE_ME"}"#.to_string();
        assert!(validate_production_secrets(&c)
            .iter()
            .any(|m| m.starts_with("ENCRYPTION_KEYS[1]")));
        c.encryption_keys = "not json".to_string();
        assert!(validate_production_secrets(&c)
            .iter()
            .any(|m| m.contains("invalid JSON")));
    }

    #[test]
    fn invalid_trusted_proxy_entries_refuse() {
        let mut c = prod();
        c.trusted_proxies = crate::net::TrustedProxies::new("10.0.0.0/8, nonsense", 0);
        assert!(validate_production_secrets(&c)
            .iter()
            .any(|m| m.starts_with("TRUSTED_PROXIES")));
        assert!(production_warnings(&prod())
            .iter()
            .any(|m| m.starts_with("TRUSTED_PROXIES")));
    }
}
