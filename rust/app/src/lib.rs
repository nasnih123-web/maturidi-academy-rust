//! Maturidi Academy API — Rust front door (Wave 1) + Wave 2 modules.
//!
//! Natively implements `GET /health` and `GET /ready` (Wave 1) plus the
//! Wave 2 modules — meta, activity, api_keys, users, auth — exactly like
//! the Python FastAPI server (`apps/api/app/main.py`), and every later
//! wave's modules the same way. Since the Wave 8 lift (ADR-133) there
//! is no proxy fallback: anything no route matches is a native 404 in
//! Python's error envelope, and the 8 routes that need the Python
//! toolchain forward explicitly to `SIDECAR_URL` (ADR-134).
//!
//! Kill switches are retired at the lift: `RUST_ANYTHING_UNIT_<NAME>=original`
//! (`META`, `ACTIVITY`, `API_KEYS`, `USERS`, `AUTH`, `HOME`, `CONTENT`,
//! `ARTICLES`, `FATWA`, `VIDEOS`, `VOICE`, ...) no longer has an origin
//! to fall back to, so the env var is only logged once per module
//! ("kill switch retired at lift; ignoring") and the routes stay
//! native (ADR-133).

use std::{
    collections::HashSet,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, OnceLock,
    },
    time::Duration,
};

use axum::{
    extract::{DefaultBodyLimit, State},
    http::StatusCode,
    middleware,
    response::Json,
    routing::{delete, get, patch, post, put},
    Router,
};
use serde_json::{json, Value};

mod adhan;
pub mod arq_worker;
mod audit;
mod auth_service;
mod authn;
pub mod boot_checks;
mod calc_decimal;
mod calc_engines;
mod calc_mosaref;
mod captcha;
mod countries;
pub mod crons;
mod crypto;
mod db;
pub mod dispatcher;
pub mod embeddings;
mod errors;
mod hifz_logic;
mod hifz_mutashabihat;
mod hijri;
pub mod http_layers;
pub mod jobs;
pub mod jobs_ai;
pub mod jobs_telegram;
mod jwt;
mod library_visibility;
pub mod llm;
mod localized;
pub mod mail;
pub mod mail_templates;
pub mod maintenance;
pub mod net;
pub mod pdf;
pub mod pickle;
pub mod pyjson;
mod quran_data;
mod quran_providers;
mod ratelimit;
mod routes_activity;
mod routes_admin;
mod routes_admin_content;
mod routes_api_keys;
mod routes_articles;
mod routes_auth;
mod routes_calculators;
mod routes_children;
mod routes_content;
mod routes_fatwa;
mod routes_fatwa_ask;
mod routes_finance;
mod routes_hifz;
mod routes_home;
mod routes_library;
mod routes_lift;
mod routes_lms;
mod routes_meta;
mod routes_places;
pub mod routes_projects;
mod routes_quran;
mod routes_social;
mod routes_sync;
mod routes_telegram;
mod routes_users;
mod routes_videos;
mod routes_voice;
mod routes_widgets;
mod settings;
pub mod sigv4;
pub mod storage;
mod subtitles;
mod sync;
pub mod telegram_bot;
pub mod telegram_mtproto;
mod totp;
mod upload_scan;
pub mod usage_counter;
mod validate;
mod video_links;
mod voice_intents;
mod voice_tts;
pub mod worker;
mod workflow;

pub use db::{
    init_test_schema, parse_pool_max, Arg, Db, IntoArg, Tx, DEFAULT_POOL_MAX, TEST_SCHEMA,
};
use errors::ApiError;
/// Distributed rate limiter — public so integration tests (Wave 9 PR-2)
/// can exercise its Redis path directly: the limiter is the only
/// component besides /ready that talks to Redis, and its behaviour
/// (allow → deny at the limit, fail-closed auth in production, memory
/// fallback in dev) is only observable through this type.
pub use ratelimit::RateLimiter;
/// API-key guards (Wave 7 widget routes) — public so later waves and
/// integration tests can call them directly.
pub use routes_api_keys::{
    issue_embed_token, validate_embed_token, validate_key, verify_embed_token,
};
/// Settings encryption envelope — public so tests (and later admin waves)
/// can seed stored settings exactly as the app writes them.
pub use settings::{decrypt_value, encrypt_value};
/// Signed-URL builder — public so tests can mint valid download URLs
/// exactly as the app does.
pub use storage::presigned_url;

/// Runtime configuration, read from the environment.
///
/// Mirrors `app/core/config.py` where it applies: `APP_ENV` (default
/// `dev`), `DATABASE_URL` (no default — unset means the DB is
/// unavailable), `REDIS_URL` (default `redis://localhost:6379/0`),
/// `SIDECAR_URL` (no default — unset means the sidecar is unavailable,
/// ADR-134), `CORS_ALLOW_ORIGINS` (default empty), `PORT` (8000), plus
/// the Wave 2 auth settings: `JWT_SECRET`, `ACCESS_TOKEN_EXPIRE_MINUTES`
/// (15), `ENCRYPTION_KEY` / `ENCRYPTION_KEY_VERSION` / `ENCRYPTION_KEYS`,
/// `STORAGE_SIGNING_SECRET` (+ `_PREVIOUS`), `APP_BASE_URL`,
/// `CAPTCHA_ENABLED` (true), `TURNSTILE_SITE_KEY` /
/// `TURNSTILE_SECRET_KEY`, `TRUSTED_PROXIES`, `STORAGE_PROVIDER`
/// (`local`), `STORAGE_LOCAL_DIR` (`./storage`), the S3 settings
/// `S3_ENDPOINT` / `S3_ENDPOINT_PUBLIC` / `S3_ACCESS_KEY` /
/// `S3_SECRET_KEY` / `S3_BUCKET` / `S3_REGION` (ADR-162), the mail
/// settings `RESEND_API_KEY` / `SMTP_HOST` / `SMTP_PORT` / `SMTP_USER` /
/// `SMTP_PASSWORD` / `SMTP_FROM` and the SMS settings `SMS_API_KEY` /
/// `SMS_SENDER` / `SMS_PROVIDER` (ADR-158), `SIDECAR_TIMEOUT_SECS` (0,
/// ADR-159), and the realtime settings `WS_HEARTBEAT_INTERVAL` (25) /
/// `WS_HEARTBEAT_TIMEOUT` (60) / `DISPATCHER_POLL_INTERVAL` (1.0).
///
/// `CLAMAV_ALLOW_INSECURE_DEV_BYPASS` was removed in Wave 9 PR-3
/// (ADR-164): the last ClamAV gate is gone, so the flag has no
/// consumer.
///
/// `ORIGIN_URL` was removed at the Wave 8 lift (ADR-133): there is no
/// origin to proxy to any more.
///
/// `Debug` is hand-written (audit L-3): secrets print as `<redacted>`
/// (or `<empty>`) and credentials inside URLs are masked, so a
/// `{:?}` of the config or of `AppState` in a log line or panic message
/// never leaks key material.
#[derive(Clone)]
pub struct Config {
    pub app_env: String,
    pub database_url: Option<String>,
    pub redis_url: String,
    pub sidecar_url: Option<String>,
    pub cors_allow_origins: String,
    pub ws_heartbeat_interval: u64,
    pub ws_heartbeat_timeout: u64,
    pub dispatcher_poll_interval: f64,
    pub port: u16,
    pub jwt_secret: String,
    pub access_token_expire_minutes: i64,
    pub encryption_key: String,
    pub encryption_key_version: i64,
    pub encryption_keys: String,
    pub storage_signing_secret: String,
    pub storage_signing_secret_previous: String,
    pub app_base_url: String,
    pub captcha_enabled: bool,
    pub turnstile_site_key: String,
    pub turnstile_secret_key: String,
    /// `TRUSTED_PROXIES` (IPs/CIDRs) + `TRUSTED_PROXY_HOPS` — see `net.rs`.
    pub trusted_proxies: net::TrustedProxies,
    pub storage_provider: String,
    pub storage_dir: String,
    /// S3-compatible storage (ADR-162): endpoint, public endpoint for
    /// browser presigned URLs, credentials, bucket, region. Empty
    /// strings mean "not configured" — production refuses to boot
    /// without them when `storage_provider` is `s3` (see
    /// `storage::validate_storage_config`).
    pub s3_endpoint: String,
    pub s3_endpoint_public: String,
    pub s3_access_key: String,
    pub s3_secret_key: String,
    pub s3_bucket: String,
    pub s3_region: String,
    /// Real mail/SMS (ADR-158): Resend key (preferred) or SMTP host
    /// for email; Kavenegar key/sender for SMS. All `Option`/empty
    /// when unset — the mailer then fails honestly, never fakes a
    /// send.
    pub resend_api_key: Option<String>,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_user: String,
    pub smtp_password: String,
    pub smtp_from: String,
    pub sms_api_key: Option<String>,
    pub sms_sender: String,
    pub sms_provider: String,
    /// Sidecar forwarder (ADR-159): overrides every route's timeout
    /// at once when > 0; 0 (default) means the per-route values.
    pub sidecar_timeout_secs: u64,
    /// Sidecar forwarder: the longest silence allowed between two
    /// body chunks once the upstream headers have arrived (an idle
    /// timeout, not a total one — a long SSE answer that keeps
    /// producing is never cut). 0 (default) means 120 s.
    pub sidecar_stream_idle_secs: u64,
    /// Sidecar forwarder: TCP connect timeout, separate from the
    /// time-to-headers timeout. 0 (default) means 5 s.
    pub sidecar_connect_timeout_secs: u64,
    /// Job enqueue bridge (ADR-188): `arq` writes ARQ-compatible jobs
    /// to Redis for the Python workers; anything else (default empty)
    /// keeps every trigger's honest `enqueued: false`.
    pub job_bridge: String,
    /// Telegram Bot API base URL (ADR-192). Default
    /// `https://api.telegram.org`; tests point it at a mock server.
    /// Requests go to `{base}/bot{token}/{method}`.
    pub telegram_api_base: String,
}

/// `<redacted>` for a set secret, `<empty>` for an unset one — the
/// value itself never reaches `Debug` output.
fn redacted(value: &str) -> &'static str {
    if value.trim().is_empty() {
        "<empty>"
    } else {
        "<redacted>"
    }
}

fn redacted_opt(value: Option<&str>) -> &'static str {
    match value {
        Some(v) => redacted(v),
        None => "<unset>",
    }
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use crate::ratelimit::redact_url;
        f.debug_struct("Config")
            .field("app_env", &self.app_env)
            .field(
                "database_url",
                &self.database_url.as_deref().map(redact_url),
            )
            .field("redis_url", &redact_url(&self.redis_url))
            .field("sidecar_url", &self.sidecar_url.as_deref().map(redact_url))
            .field("cors_allow_origins", &self.cors_allow_origins)
            .field("ws_heartbeat_interval", &self.ws_heartbeat_interval)
            .field("ws_heartbeat_timeout", &self.ws_heartbeat_timeout)
            .field("dispatcher_poll_interval", &self.dispatcher_poll_interval)
            .field("port", &self.port)
            .field("jwt_secret", &redacted(&self.jwt_secret))
            .field(
                "access_token_expire_minutes",
                &self.access_token_expire_minutes,
            )
            .field("encryption_key", &redacted(&self.encryption_key))
            .field("encryption_key_version", &self.encryption_key_version)
            .field("encryption_keys", &redacted(&self.encryption_keys))
            .field(
                "storage_signing_secret",
                &redacted(&self.storage_signing_secret),
            )
            .field(
                "storage_signing_secret_previous",
                &redacted(&self.storage_signing_secret_previous),
            )
            .field("app_base_url", &self.app_base_url)
            .field("captcha_enabled", &self.captcha_enabled)
            .field("turnstile_site_key", &self.turnstile_site_key)
            .field(
                "turnstile_secret_key",
                &redacted(&self.turnstile_secret_key),
            )
            .field("trusted_proxies", &self.trusted_proxies)
            .field("storage_provider", &self.storage_provider)
            .field("storage_dir", &self.storage_dir)
            .field("s3_endpoint", &redact_url(&self.s3_endpoint))
            .field("s3_endpoint_public", &redact_url(&self.s3_endpoint_public))
            .field("s3_access_key", &redacted(&self.s3_access_key))
            .field("s3_secret_key", &redacted(&self.s3_secret_key))
            .field("s3_bucket", &self.s3_bucket)
            .field("s3_region", &self.s3_region)
            .field(
                "resend_api_key",
                &redacted_opt(self.resend_api_key.as_deref()),
            )
            .field("smtp_host", &self.smtp_host)
            .field("smtp_port", &self.smtp_port)
            .field("smtp_user", &self.smtp_user)
            .field("smtp_password", &redacted(&self.smtp_password))
            .field("smtp_from", &self.smtp_from)
            .field("sms_api_key", &redacted_opt(self.sms_api_key.as_deref()))
            .field("sms_sender", &self.sms_sender)
            .field("sms_provider", &self.sms_provider)
            .field("sidecar_timeout_secs", &self.sidecar_timeout_secs)
            .field("sidecar_stream_idle_secs", &self.sidecar_stream_idle_secs)
            .field(
                "sidecar_connect_timeout_secs",
                &self.sidecar_connect_timeout_secs,
            )
            .field("job_bridge", &self.job_bridge)
            .field("telegram_api_base", &self.telegram_api_base)
            .finish()
    }
}

fn env_str(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn env_bool(name: &str, default: bool) -> bool {
    match std::env::var(name) {
        Ok(v) => match v.trim().to_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => default,
        },
        Err(_) => default,
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            app_env: "dev".to_string(),
            database_url: None,
            redis_url: "redis://localhost:6379/0".to_string(),
            sidecar_url: None,
            cors_allow_origins: String::new(),
            ws_heartbeat_interval: 25,
            ws_heartbeat_timeout: 60,
            dispatcher_poll_interval: 1.0,
            port: 8000,
            jwt_secret: "CHANGE_ME".to_string(),
            access_token_expire_minutes: 15,
            encryption_key: "CHANGE_ME".to_string(),
            encryption_key_version: 1,
            encryption_keys: String::new(),
            storage_signing_secret: String::new(),
            storage_signing_secret_previous: String::new(),
            app_base_url: "http://localhost:8000".to_string(),
            captcha_enabled: true,
            turnstile_site_key: String::new(),
            turnstile_secret_key: String::new(),
            trusted_proxies: net::TrustedProxies::default(),
            storage_provider: "local".to_string(),
            storage_dir: "./storage".to_string(),
            s3_endpoint: "http://localhost:9000".to_string(),
            s3_endpoint_public: String::new(),
            s3_access_key: "minioadmin".to_string(),
            s3_secret_key: "minioadmin".to_string(),
            s3_bucket: "maturidi-media".to_string(),
            s3_region: "us-east-1".to_string(),
            resend_api_key: None,
            smtp_host: String::new(),
            smtp_port: 587,
            smtp_user: String::new(),
            smtp_password: String::new(),
            smtp_from: "noreply@example.com".to_string(),
            sms_api_key: None,
            sms_sender: String::new(),
            sms_provider: "kavenegar".to_string(),
            sidecar_timeout_secs: 0,
            sidecar_stream_idle_secs: 0,
            sidecar_connect_timeout_secs: 0,
            job_bridge: String::new(),
            telegram_api_base: "https://api.telegram.org".to_string(),
        }
    }
}

impl Config {
    pub fn from_env() -> Self {
        let app_env = env_str("APP_ENV", "dev");
        let database_url = std::env::var("DATABASE_URL")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let redis_url = env_str("REDIS_URL", "redis://localhost:6379/0");
        let sidecar_url = std::env::var("SIDECAR_URL")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let cors_allow_origins = std::env::var("CORS_ALLOW_ORIGINS").ok().unwrap_or_default();
        let ws_heartbeat_interval = std::env::var("WS_HEARTBEAT_INTERVAL")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(25);
        let ws_heartbeat_timeout = std::env::var("WS_HEARTBEAT_TIMEOUT")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(60);
        let dispatcher_poll_interval = std::env::var("DISPATCHER_POLL_INTERVAL")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(1.0);
        let port = std::env::var("PORT")
            .ok()
            .and_then(|v| v.trim().parse::<u16>().ok())
            .unwrap_or(8000);
        let trusted_proxies = net::TrustedProxies::from_env();
        Self {
            app_env,
            database_url,
            redis_url,
            sidecar_url,
            cors_allow_origins,
            ws_heartbeat_interval,
            ws_heartbeat_timeout,
            dispatcher_poll_interval,
            port,
            jwt_secret: env_str("JWT_SECRET", "CHANGE_ME"),
            access_token_expire_minutes: std::env::var("ACCESS_TOKEN_EXPIRE_MINUTES")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(15),
            encryption_key: env_str("ENCRYPTION_KEY", "CHANGE_ME"),
            encryption_key_version: std::env::var("ENCRYPTION_KEY_VERSION")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(1),
            encryption_keys: std::env::var("ENCRYPTION_KEYS").ok().unwrap_or_default(),
            storage_signing_secret: std::env::var("STORAGE_SIGNING_SECRET")
                .ok()
                .unwrap_or_default(),
            storage_signing_secret_previous: std::env::var("STORAGE_SIGNING_SECRET_PREVIOUS")
                .ok()
                .unwrap_or_default(),
            app_base_url: env_str("APP_BASE_URL", "http://localhost:8000"),
            captcha_enabled: env_bool("CAPTCHA_ENABLED", true),
            turnstile_site_key: std::env::var("TURNSTILE_SITE_KEY").ok().unwrap_or_default(),
            turnstile_secret_key: std::env::var("TURNSTILE_SECRET_KEY")
                .ok()
                .unwrap_or_default(),
            trusted_proxies,
            storage_provider: env_str("STORAGE_PROVIDER", "local"),
            storage_dir: env_str("STORAGE_LOCAL_DIR", "./storage"),
            s3_endpoint: env_str("S3_ENDPOINT", "http://localhost:9000"),
            s3_endpoint_public: std::env::var("S3_ENDPOINT_PUBLIC").ok().unwrap_or_default(),
            s3_access_key: env_str("S3_ACCESS_KEY", "minioadmin"),
            s3_secret_key: env_str("S3_SECRET_KEY", "minioadmin"),
            s3_bucket: env_str("S3_BUCKET", "maturidi-media"),
            s3_region: env_str("S3_REGION", "us-east-1"),
            resend_api_key: std::env::var("RESEND_API_KEY")
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty()),
            smtp_host: std::env::var("SMTP_HOST").ok().unwrap_or_default(),
            smtp_port: std::env::var("SMTP_PORT")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(587),
            smtp_user: std::env::var("SMTP_USER").ok().unwrap_or_default(),
            smtp_password: std::env::var("SMTP_PASSWORD").ok().unwrap_or_default(),
            smtp_from: env_str("SMTP_FROM", "noreply@example.com"),
            sms_api_key: std::env::var("SMS_API_KEY")
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty()),
            sms_sender: std::env::var("SMS_SENDER").ok().unwrap_or_default(),
            sms_provider: env_str("SMS_PROVIDER", "kavenegar"),
            sidecar_timeout_secs: std::env::var("SIDECAR_TIMEOUT_SECS")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0),
            sidecar_stream_idle_secs: std::env::var("SIDECAR_STREAM_IDLE_SECS")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0),
            sidecar_connect_timeout_secs: std::env::var("SIDECAR_CONNECT_TIMEOUT_SECS")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0),
            job_bridge: std::env::var("JOB_BRIDGE").unwrap_or_default(),
            telegram_api_base: std::env::var("TELEGRAM_API_BASE")
                .ok()
                .map(|v| v.trim().trim_end_matches('/').to_string())
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| "https://api.telegram.org".to_string()),
        }
    }
}

/// Shared application state.
#[derive(Debug, Clone)]
pub struct AppState {
    pub config: Config,
    pub client: reqwest::Client,
    /// Client for the sidecar forwarder only: a connect timeout and an
    /// idle-pool bound but NO total timeout (the forwarder bounds
    /// time-to-headers and per-chunk idle itself, so a long stream is
    /// not cut), and no env proxy — the sidecar is a private-network
    /// service, never reached through an egress proxy.
    pub sidecar_client: reqwest::Client,
    pub db: Option<Db>,
    pub limiter: Arc<RateLimiter>,
    /// Real request counters for `GET /metrics` (Wave 8 lift).
    pub metrics: Arc<routes_lift::Metrics>,
    /// Realtime hub: broadcast channel fed by the outbox poller.
    pub ws_hub: Arc<routes_lift::WsHub>,
    /// Minimal OpenAPI spec, generated from the built router in
    /// `build_router` (empty until then).
    pub openapi_json: Arc<String>,
    settings_version: Arc<AtomicU64>,
    api_key_usage: Arc<usage_counter::UsageCounter>,
}

impl AppState {
    /// Build state, connecting to the DB when `DATABASE_URL` is set.
    /// A failed connection is a warning, not a crash — native routes
    /// then answer 500, like Python's `get_db` failing (ADR-013).
    pub async fn new(config: Config) -> Self {
        let db = match &config.database_url {
            Some(url) => match Db::connect(url).await {
                Ok(db) => Some(db),
                Err(err) => {
                    tracing::warn!("database unavailable at startup: {err}");
                    None
                }
            },
            None => None,
        };
        Self::with_db(config, db)
    }

    /// Build state with an explicit DB handle (tests).
    pub fn with_db(config: Config, db: Option<Db>) -> Self {
        let connect_timeout = Duration::from_secs(match config.sidecar_connect_timeout_secs {
            0 => 5,
            n => n,
        });
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .connect_timeout(connect_timeout)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let sidecar_client = reqwest::Client::builder()
            .connect_timeout(connect_timeout)
            .pool_idle_timeout(Duration::from_secs(90))
            .no_proxy()
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let limiter = Arc::new(RateLimiter::new(config.redis_url.clone()));
        let redis_url_for_usage = config.redis_url.clone();
        Self {
            config,
            client,
            sidecar_client,
            db,
            limiter,
            metrics: Arc::new(routes_lift::Metrics::new()),
            ws_hub: Arc::new(routes_lift::WsHub::new()),
            openapi_json: Arc::new(String::new()),
            settings_version: Arc::new(AtomicU64::new(0)),
            api_key_usage: Arc::new(usage_counter::UsageCounter::new(redis_url_for_usage)),
        }
    }

    /// The DB handle, or 500 when no database is configured/connected.
    pub fn db_or_500(&self) -> Result<&Db, ApiError> {
        self.db.as_ref().ok_or_else(ApiError::internal)
    }

    /// `get_settings_version()` — process-local counter, starts at 0.
    pub fn settings_version(&self) -> u64 {
        self.settings_version.load(Ordering::Relaxed)
    }

    /// `bump_settings_version()` — called after a settings write
    /// (voice settings update, Wave 5); the counter only ever grows.
    pub fn bump_settings_version(&self) {
        self.settings_version.fetch_add(1, Ordering::Relaxed);
    }

    /// Monthly API-key usage counter (`counter.hit`): the live total for
    /// `(key_hash, period)`, seeded from the stored `used_this_month` on
    /// first use in the period. Redis-backed with the original's keys,
    /// in-process fallback; persisted by the flush loop (ADR-190).
    pub async fn api_key_usage_hit(&self, key_hash: &str, period: &str, seed: i64) -> i64 {
        self.api_key_usage.hit(key_hash, period, seed).await
    }

    pub async fn api_key_usage_refund(&self, key_hash: &str, period: &str) {
        self.api_key_usage.refund(key_hash, period).await
    }

    /// The shared usage counter (flush loop, tests).
    pub fn usage_counter(&self) -> Arc<usage_counter::UsageCounter> {
        self.api_key_usage.clone()
    }
}

/// Kill switch, retired at the Wave 8 lift (ADR-133):
/// `RUST_ANYTHING_UNIT_<NAME>=original` no longer has an origin to
/// fall back to. The env var is still read, and the first time a
/// module is seen set to `original` one warning is logged ("kill
/// switch retired at lift; ignoring"); the routes always stay native.
fn unit_native(name: &'static str) -> bool {
    static WARNED: OnceLock<std::sync::Mutex<HashSet<&'static str>>> = OnceLock::new();
    let retired = std::env::var(format!("RUST_ANYTHING_UNIT_{name}"))
        .map(|v| v.trim().eq_ignore_ascii_case("original"))
        .unwrap_or(false);
    if retired {
        let warned = WARNED.get_or_init(|| std::sync::Mutex::new(HashSet::new()));
        if let Ok(mut set) = warned.lock() {
            if set.insert(name) {
                tracing::warn!(
                    "kill switch RUST_ANYTHING_UNIT_{name}=original retired at lift; ignoring, routes stay native"
                );
            }
        }
    }
    true
}

/// Build the router: native `/health`, `/ready`, every ported module,
/// and the Wave 8 lift routes (`/metrics`, `/api/v1/health`,
/// `/openapi.json`, `/static/*`, `/ws/events`, the 8 sidecar routes).
/// Anything else is a native 404 in Python's envelope.
pub fn build_router(state: AppState) -> Router {
    let mut router = Router::new()
        .route("/health", get(health))
        .route("/ready", get(ready));

    if unit_native("HOME") {
        router = router
            .route("/api/v1/home/sections", get(routes_home::home_sections))
            .route("/api/v1/search", get(routes_home::search))
            .route(
                "/api/v1/admin/home/sections/{key}/data",
                put(routes_home::put_section_data),
            );
    }
    if unit_native("ARTICLES") {
        router = router
            .route("/api/v1/articles", get(routes_articles::public_list))
            .route(
                "/api/v1/articles/categories",
                get(routes_articles::public_categories),
            )
            .route(
                "/api/v1/articles/{slug}/meta",
                get(routes_articles::public_meta),
            )
            .route(
                "/api/v1/articles/{slug}",
                get(routes_articles::public_detail),
            )
            .route(
                "/api/v1/articles/{slug}/share",
                post(routes_articles::public_share),
            )
            .route(
                "/api/v1/admin/articles",
                get(routes_articles::admin_list).post(routes_articles::admin_create),
            )
            .route(
                "/api/v1/admin/articles/{article_id}",
                put(routes_articles::admin_update),
            )
            .route(
                "/api/v1/admin/articles/{article_id}/status",
                patch(routes_articles::admin_set_status),
            )
            .route(
                "/api/v1/admin/articles/categories",
                get(routes_articles::admin_category_list)
                    .post(routes_articles::admin_category_create),
            )
            .route(
                "/api/v1/admin/articles/categories/{category_id}",
                put(routes_articles::admin_category_update)
                    .delete(routes_articles::admin_category_delete),
            );
    }
    if unit_native("FATWA") {
        router = router
            // Public.
            .route("/api/v1/fatwa/categories", get(routes_fatwa::categories))
            .route("/api/v1/fatwa/topics", get(routes_fatwa::public_topic_list))
            .route(
                "/api/v1/fatwa/topics/categories",
                get(routes_fatwa::public_topic_categories),
            )
            .route(
                "/api/v1/fatwa/topics/{topic_id}",
                get(routes_fatwa::public_topic_detail),
            )
            .route(
                "/api/v1/fatwa/topics/{topic_id}/share",
                post(routes_fatwa::public_topic_share),
            )
            .route(
                "/api/v1/fatwa/compare/{topic_id}",
                get(routes_fatwa::compare),
            )
            .route(
                "/api/v1/fatwa/quiz/generate",
                post(routes_fatwa::quiz_generate),
            )
            .route("/api/v1/fatwa/quiz/submit", post(routes_fatwa::quiz_submit))
            .route("/api/v1/verify/check", post(routes_fatwa::verify_check))
            // Admin: chunks + ingestion.
            .route(
                "/api/v1/admin/fatwa/chunks",
                get(routes_fatwa::admin_chunk_list).post(routes_fatwa::admin_chunk_create),
            )
            .route(
                "/api/v1/admin/fatwa/chunks/{chunk_id}/status",
                patch(routes_fatwa::admin_chunk_set_status),
            )
            .route(
                "/api/v1/admin/fatwa/ingest",
                post(routes_fatwa::admin_ingest_trigger),
            )
            .route(
                "/api/v1/admin/fatwa/ingest/{run_id}",
                get(routes_fatwa::admin_ingest_status),
            )
            // Admin: topics + positions.
            .route(
                "/api/v1/admin/fatwa/topics",
                get(routes_fatwa::admin_topic_list).post(routes_fatwa::admin_topic_create),
            )
            .route(
                "/api/v1/admin/fatwa/topics/{topic_id}",
                put(routes_fatwa::admin_topic_update),
            )
            .route(
                "/api/v1/admin/fatwa/topics/{topic_id}/status",
                patch(routes_fatwa::admin_topic_set_status),
            )
            .route(
                "/api/v1/admin/fatwa/topics/{topic_id}/positions",
                post(routes_fatwa::admin_position_create),
            )
            .route(
                "/api/v1/admin/fatwa/positions",
                post(routes_fatwa::admin_position_create_flat),
            )
            .route(
                "/api/v1/admin/fatwa/positions/{position_id}/status",
                patch(routes_fatwa::admin_position_set_status),
            )
            .route(
                "/api/v1/admin/fatwa/quiz/questions",
                post(routes_fatwa::admin_quiz_question_create),
            )
            // Admin: categories.
            .route(
                "/api/v1/admin/fatwa/categories",
                get(routes_fatwa::admin_category_list).post(routes_fatwa::admin_category_create),
            )
            .route(
                "/api/v1/admin/fatwa/categories/{category_id}",
                put(routes_fatwa::admin_category_update)
                    .delete(routes_fatwa::admin_category_delete),
            )
            // Admin: trusted sources + audit.
            .route(
                "/api/v1/admin/fatwa/trusted-sources",
                get(routes_fatwa::admin_trusted_source_list)
                    .post(routes_fatwa::admin_trusted_source_create),
            )
            .route(
                "/api/v1/admin/fatwa/trusted-sources/{source_id}",
                patch(routes_fatwa::admin_trusted_source_update)
                    .delete(routes_fatwa::admin_trusted_source_delete),
            )
            .route(
                "/api/v1/admin/fatwa/trusted-sources/{source_id}/check",
                post(routes_fatwa::admin_trusted_source_check),
            )
            .route(
                "/api/v1/admin/fatwa/audit",
                get(routes_fatwa::admin_fatwa_audit),
            )
            // Submissions (author panel).
            .route(
                "/api/v1/fatwa/submissions",
                get(routes_fatwa::submission_list).post(routes_fatwa::submission_create),
            )
            .route(
                "/api/v1/fatwa/submissions/{submission_id}",
                get(routes_fatwa::submission_get),
            )
            .route(
                "/api/v1/fatwa/submissions/{submission_id}/submit",
                post(routes_fatwa::submission_submit),
            )
            .route(
                "/api/v1/fatwa/submissions/{submission_id}/approve",
                post(routes_fatwa::submission_approve),
            )
            .route(
                "/api/v1/fatwa/submissions/{submission_id}/publish",
                post(routes_fatwa::submission_publish),
            )
            .route(
                "/api/v1/fatwa/submissions/{submission_id}/reject",
                post(routes_fatwa::submission_reject),
            )
            .route(
                "/api/v1/fatwa/submissions/{submission_id}/add-to-rag",
                post(routes_fatwa::submission_add_to_rag),
            )
            // Clusters.
            .route(
                "/api/v1/fatwa/questions",
                post(routes_fatwa::submit_question),
            )
            .route("/api/v1/fatwa/clusters", get(routes_fatwa::cluster_list))
            .route(
                "/api/v1/fatwa/clusters/{cluster_id}",
                get(routes_fatwa::cluster_get),
            )
            .route(
                "/api/v1/fatwa/clusters/{cluster_id}/answer",
                post(routes_fatwa::cluster_answer),
            )
            // Saved fatwas (bookmarks).
            .route("/api/v1/fatwas/saved", get(routes_fatwa::saved_list))
            .route(
                "/api/v1/fatwas/{fatwa_id}/saved",
                get(routes_fatwa::saved_get)
                    .post(routes_fatwa::saved_save)
                    .delete(routes_fatwa::saved_unsave),
            );
    }
    if unit_native("CONTENT") {
        router = router
            // Control center (adapter registry is empty — see routes_content).
            .route("/api/v1/content/items", get(routes_content::content_items))
            .route(
                "/api/v1/content/items/{content_type}/{item_id}/preview",
                get(routes_content::content_preview),
            )
            .route(
                "/api/v1/content/policies/{content_type}/{item_id}",
                get(routes_content::content_policies),
            )
            // CMS admin (generic resource router).
            .route(
                "/api/v1/content/{resource}",
                get(routes_content::cms_list).post(routes_content::cms_create),
            )
            .route(
                "/api/v1/content/{resource}/{item_id}",
                get(routes_content::cms_get)
                    .patch(routes_content::cms_update)
                    .delete(routes_content::cms_delete),
            )
            .route(
                "/api/v1/content/{resource}/{item_id}/transition",
                post(routes_content::cms_transition),
            )
            // CMS public reads.
            .route(
                "/api/v1/content/public/nav",
                get(routes_content::public_nav),
            )
            .route(
                "/api/v1/content/public/banners",
                get(routes_content::public_banners),
            )
            .route(
                "/api/v1/content/public/announcements",
                get(routes_content::public_announcements),
            )
            .route(
                "/api/v1/content/public/pages",
                get(routes_content::public_pages),
            )
            .route(
                "/api/v1/content/public/pages/slug/{slug}",
                get(routes_content::public_page_slug),
            )
            .route(
                "/api/v1/content/public/events",
                get(routes_content::public_events),
            )
            .route(
                "/api/v1/content/public/quotes",
                get(routes_content::public_quotes),
            )
            .route(
                "/api/v1/content/public/calendar/theme",
                get(routes_content::public_calendar_theme),
            );
    }
    if unit_native("ADMIN_CONTENT") {
        router = router
            .route(
                "/api/v1/admin/content/adapters",
                get(routes_admin_content::list_adapters),
            )
            .route(
                "/api/v1/admin/content/items",
                get(routes_admin_content::list_items),
            )
            .route(
                "/api/v1/admin/content/items/{domain}/{content_type}/{item_id}",
                get(routes_admin_content::get_item_detail),
            )
            .route(
                "/api/v1/admin/content/bulk",
                post(routes_admin_content::bulk_action),
            )
            .route(
                "/api/v1/admin/content/placements",
                get(routes_admin_content::list_placements)
                    .put(routes_admin_content::upsert_placement_route),
            )
            .route(
                "/api/v1/admin/content/placements/{placement_id}",
                delete(routes_admin_content::delete_placement)
                    .patch(routes_admin_content::patch_placement),
            )
            .route(
                "/api/v1/admin/content/distribution",
                get(routes_admin_content::get_distribution)
                    .put(routes_admin_content::set_distribution),
            )
            .route(
                "/api/v1/admin/content/calendar",
                get(routes_admin_content::calendar_feed),
            )
            .route(
                "/api/v1/admin/content/items/{domain}/{content_type}/{item_id}/transition",
                post(routes_admin_content::transition_item),
            )
            .route(
                "/api/v1/admin/content/placements/reorder",
                post(routes_admin_content::reorder_placements),
            )
            .route(
                "/api/v1/admin/content/items/{domain}/{content_type}/{item_id}/distribution",
                patch(routes_admin_content::set_distribution_policy),
            )
            .route(
                "/api/v1/admin/content/audit",
                get(routes_admin_content::audit_feed),
            )
            .route(
                "/api/v1/admin/content/ai-sources",
                get(routes_admin_content::list_ai_sources),
            )
            .route(
                "/api/v1/admin/content/ai-sources/{domain}/{content_type}/{item_id}/reindex",
                post(routes_admin_content::reindex_ai_source),
            );
    }
    if unit_native("QURAN") {
        router = router
            .route("/api/v1/quran/surahs", get(routes_quran::list_surahs))
            .route("/api/v1/quran/surah/{number}", get(routes_quran::get_surah))
            .route(
                "/api/v1/quran/ayah/{surah}/{ayah}",
                get(routes_quran::get_ayah),
            )
            .route(
                "/api/v1/quran/recitation/reciters",
                get(routes_quran::list_recitation_reciters),
            )
            .route(
                "/api/v1/quran/recitation/timing/generated",
                get(routes_quran::get_generated_timing),
            )
            .route(
                "/api/v1/quran/recitation/timing",
                get(routes_quran::get_recitation_timing),
            )
            .route("/api/v1/quran/providers", get(routes_quran::get_providers))
            .route(
                "/api/v1/quran/registry/custom-providers/{provider_id}/key",
                put(routes_quran::set_custom_provider_key),
            )
            .route(
                "/api/v1/quran/munajat/status",
                get(routes_quran::munajat_status),
            )
            .route(
                "/api/v1/quran/notes",
                post(routes_quran::create_note).get(routes_quran::list_notes),
            )
            .route(
                "/api/v1/quran/notes/{note_id}",
                put(routes_quran::update_note).delete(routes_quran::delete_note),
            )
            .route(
                "/api/v1/quran/reading-state",
                get(routes_quran::get_reading_state).put(routes_quran::put_reading_state),
            )
            .route("/api/v1/tasbih/sessions", post(routes_quran::tasbih_start))
            .route(
                "/api/v1/tasbih/sessions/{session_id}/count",
                post(routes_quran::tasbih_count),
            )
            .route("/api/v1/tasbih/today", get(routes_quran::tasbih_today))
            .route("/api/v1/adhan/times", get(routes_quran::adhan_times))
            .route("/api/v1/adhan/range", get(routes_quran::adhan_range))
            .route("/api/v1/adhan/options", get(routes_quran::adhan_options))
            .route("/api/v1/adhan/geocode", get(routes_quran::adhan_geocode))
            .route("/api/v1/adhan/reverse", get(routes_quran::adhan_reverse));
    }
    if unit_native("HIFZ") {
        router = router
            .route("/api/v1/quran/hifz/status", get(routes_hifz::hifz_status))
            .route(
                "/api/v1/quran/hifz/attempts",
                post(routes_hifz::create_attempt).get(routes_hifz::list_attempts),
            )
            .route(
                "/api/v1/quran/hifz/attempts/resume",
                get(routes_hifz::resume_attempt_lookup),
            )
            .route(
                "/api/v1/quran/hifz/attempts/{attempt_id}",
                get(routes_hifz::get_attempt).delete(routes_hifz::delete_attempt),
            )
            .route(
                "/api/v1/quran/hifz/attempts/{attempt_id}/complete",
                post(routes_hifz::complete_attempt),
            )
            .route(
                "/api/v1/quran/hifz/attempts/{attempt_id}/position",
                patch(routes_hifz::update_position),
            )
            .route(
                "/api/v1/quran/hifz/attempts/{attempt_id}/pause",
                post(routes_hifz::pause_attempt),
            )
            .route(
                "/api/v1/quran/hifz/attempts/{attempt_id}/resume",
                post(routes_hifz::resume_attempt),
            )
            .route(
                "/api/v1/quran/hifz/attempts/{attempt_id}/mistakes",
                get(routes_hifz::attempt_mistakes),
            )
            .route(
                "/api/v1/quran/hifz/attempts/{attempt_id}/peek",
                post(routes_hifz::peek_word),
            )
            .route(
                "/api/v1/quran/hifz/attempts/{attempt_id}/dispute",
                post(routes_hifz::dispute_word),
            )
            .route(
                "/api/v1/quran/hifz/attempts/{attempt_id}/stream",
                get(routes_hifz::hifz_stream),
            )
            .route(
                "/api/v1/quran/hifz/mistakes/{mistake_id}",
                delete(routes_hifz::delete_mistake),
            )
            .route(
                "/api/v1/quran/hifz/settings",
                get(routes_hifz::get_settings).put(routes_hifz::put_settings),
            )
            .route(
                "/api/v1/quran/hifz/listen-position",
                get(routes_hifz::get_listen_position)
                    .put(routes_hifz::put_listen_position)
                    .delete(routes_hifz::delete_listen_position),
            )
            .route("/api/v1/quran/hifz/stats", get(routes_hifz::hifz_stats))
            .route("/api/v1/quran/hifz/review", get(routes_hifz::hifz_review))
            .route(
                "/api/v1/quran/hifz/admin/attempts",
                get(routes_hifz::admin_list_attempts),
            )
            .route(
                "/api/v1/quran/hifz/admin/attempts/{attempt_id}",
                delete(routes_hifz::admin_delete_attempt),
            )
            .route(
                "/api/v1/quran/hifz/reviews",
                post(routes_hifz::record_review),
            )
            .route(
                "/api/v1/quran/hifz/reviews/due",
                get(routes_hifz::due_reviews),
            )
            .route(
                "/api/v1/quran/hifz/plans",
                post(routes_hifz::create_plan).get(routes_hifz::list_plans_handler),
            )
            .route(
                "/api/v1/quran/hifz/plans/{plan_id}",
                get(routes_hifz::get_plan)
                    .patch(routes_hifz::set_plan_status)
                    .delete(routes_hifz::delete_plan),
            )
            .route(
                "/api/v1/quran/hifz/plans/{plan_id}/items/{item_id}",
                patch(routes_hifz::set_plan_item),
            )
            .route("/api/v1/quran/hifz/dashboard", get(routes_hifz::hifz_dashboard))
            .route("/api/v1/quran/hifz/activity", get(routes_hifz::hifz_activity))
            .route("/api/v1/quran/hifz/suggested", get(routes_hifz::hifz_suggested))
            .route(
                "/api/v1/quran/hifz/tests",
                post(routes_hifz::create_test).get(routes_hifz::list_tests),
            )
            .route(
                "/api/v1/quran/hifz/tests/{test_id}",
                get(routes_hifz::get_test).delete(routes_hifz::delete_test),
            )
            .route(
                "/api/v1/quran/hifz/tests/{test_id}/complete",
                post(routes_hifz::complete_test),
            )
            .route(
                "/api/v1/quran/hifz/tests/{test_id}/questions/{question_id}/skip",
                post(routes_hifz::skip_test_question),
            )
            .route(
                "/api/v1/quran/hifz/tests/{test_id}/questions/{question_id}/peek",
                post(routes_hifz::peek_test_question),
            )
            .route(
                "/api/v1/quran/hifz/tests/{test_id}/questions/{question_id}/events/{event_index}/remove",
                post(routes_hifz::remove_test_event),
            )
            .route(
                "/api/v1/quran/hifz/mutashabihat",
                get(routes_hifz::mutashabihat),
            )
            .route(
                "/api/v1/quran/hifz/mutashabihat/phrase",
                get(routes_hifz::mutashabihat_phrase),
            )
            .route(
                "/api/v1/quran/hifz/mutashabihat/count",
                get(routes_hifz::mutashabihat_count),
            )
            .route(
                "/api/v1/quran/hifz/tasmi/sessions",
                post(routes_hifz::create_tasmi).get(routes_hifz::list_tasmi),
            )
            .route(
                "/api/v1/quran/hifz/tasmi/sessions/{session_id}",
                get(routes_hifz::get_tasmi)
                    .patch(routes_hifz::patch_tasmi)
                    .delete(routes_hifz::delete_tasmi),
            )
            .route(
                "/api/v1/quran/hifz/data/preview",
                get(routes_hifz::data_preview),
            )
            .route(
                "/api/v1/quran/hifz/data/purge",
                post(routes_hifz::data_purge),
            );
    }
    // Quran children section — original PR #205 (ADR-182): 8 public /
    // authenticated routes + 7 CRM routes (platform.settings).
    if unit_native("QURAN") {
        router = router
            .route(
                "/api/v1/quran/children/surahs/{surah}/videos",
                get(routes_children::list_surah_videos),
            )
            .route(
                "/api/v1/quran/children/surahs/{surah}/quiz",
                get(routes_children::list_surah_quiz),
            )
            .route(
                "/api/v1/quran/children/offline-pack",
                get(routes_children::offline_pack),
            )
            .route(
                "/api/v1/quran/children/offline-pack/whole-quran",
                get(routes_children::whole_quran_pack),
            )
            .route(
                "/api/v1/quran/children/surahs/{surah}/quiz/submit",
                post(routes_children::submit_quiz),
            )
            .route(
                "/api/v1/quran/children/progress/listen",
                post(routes_children::record_listen),
            )
            .route(
                "/api/v1/quran/children/progress",
                get(routes_children::get_progress),
            )
            .route(
                "/api/v1/quran/children/dashboard",
                get(routes_children::dashboard),
            )
            .route(
                "/api/v1/admin/quran/children/surahs/{surah}/videos",
                post(routes_children::link_video),
            )
            .route(
                "/api/v1/admin/quran/children/surahs/{surah}/videos/order",
                put(routes_children::reorder_videos),
            )
            .route(
                "/api/v1/admin/quran/children/surahs/{surah}/videos/{item_id}",
                delete(routes_children::unlink_video),
            )
            .route(
                "/api/v1/admin/quran/children/questions",
                get(routes_children::list_admin_questions).post(routes_children::create_question),
            )
            .route(
                "/api/v1/admin/quran/children/questions/{question_id}",
                patch(routes_children::update_question).delete(routes_children::delete_question),
            );
    }
    if unit_native("PLACES") {
        router = router
            .route("/api/v1/places", get(routes_places::list_public_places))
            .route(
                "/api/v1/places/submissions",
                post(routes_places::submit_place),
            )
            .route(
                "/api/v1/places/{place_id}",
                get(routes_places::get_public_place),
            )
            .route(
                "/api/v1/admin/places",
                get(routes_places::admin_list_places).post(routes_places::admin_create_place),
            )
            .route(
                "/api/v1/admin/places/{place_id}",
                get(routes_places::admin_get_place)
                    .patch(routes_places::admin_update_place)
                    .delete(routes_places::admin_delete_place),
            )
            .route(
                "/api/v1/admin/places/{place_id}/transition",
                post(routes_places::admin_transition_place),
            );
    }
    if unit_native("WIDGETS") {
        router = router
            .route(
                "/api/v1/widgets/prayer-times",
                get(routes_widgets::prayer_times),
            )
            .route(
                "/api/v1/widgets/ayah-of-day",
                get(routes_widgets::ayah_of_day),
            )
            .route(
                "/api/v1/widgets/latest-fatwa",
                get(routes_widgets::latest_fatwa),
            )
            .route(
                "/api/v1/widgets/zakat-mini",
                get(routes_widgets::zakat_mini),
            );
    }
    if unit_native("SYNC") {
        router = router
            .route("/api/v1/sync/push", post(routes_sync::push_batch))
            .route("/api/v1/sync/pull", get(routes_sync::pull_changes))
            .route("/api/v1/sync/cursor", get(routes_sync::get_cursor))
            .route("/api/v1/sync/devices", get(routes_sync::list_devices))
            .route("/api/v1/sync/conflicts", get(routes_sync::list_conflicts))
            .route(
                "/api/v1/sync/conflicts/{conflict_id}/resolve",
                post(routes_sync::resolve_conflict),
            )
            .route("/api/v1/sync/offline-pack", get(routes_sync::offline_pack));
    }
    if unit_native("TELEGRAM") {
        router = router
            .route(
                "/api/v1/telegram/webhook",
                post(routes_telegram::telegram_webhook),
            )
            .route(
                "/api/v1/telegram/status/public",
                get(routes_telegram::bot_status),
            )
            .route(
                "/api/v1/telegram/connect/request-code",
                post(routes_telegram::connect_request_code),
            )
            .route(
                "/api/v1/telegram/connect/confirm-code",
                post(routes_telegram::connect_confirm_code),
            )
            .route(
                "/api/v1/telegram/connect/status",
                get(routes_telegram::connect_status_handler),
            )
            .route(
                "/api/v1/telegram/connect/disconnect",
                post(routes_telegram::connect_disconnect),
            )
            .route(
                "/api/v1/telegram/import",
                post(routes_telegram::import_channel),
            )
            .route(
                "/api/v1/telegram/distribute/policies",
                get(routes_telegram::list_policies),
            )
            .route(
                "/api/v1/telegram/distribute/policies/{content_type}",
                put(routes_telegram::set_policy),
            )
            .route(
                "/api/v1/telegram/distribute/publish",
                post(routes_telegram::request_publish),
            )
            .route(
                "/api/v1/telegram/distribute/log",
                get(routes_telegram::publish_log),
            )
            .route(
                "/api/v1/telegram/distribute/retry/{published_id}",
                post(routes_telegram::retry_publish),
            )
            .route(
                "/api/v1/telegram/distribute/revoke/{published_id}",
                post(routes_telegram::revoke_publish),
            )
            .route(
                "/api/v1/telegram/distribute/approve/{published_id}",
                post(routes_telegram::approve_publish),
            )
            .route(
                "/api/v1/telegram/distribute/reject/{published_id}",
                post(routes_telegram::reject_publish),
            );
    }
    if unit_native("LIBRARY") {
        router = router
            .route("/api/v1/library/items", get(routes_library::public_list))
            .route("/api/v1/library/search", get(routes_library::search_items))
            .route(
                "/api/v1/library/items/{item_id}/stream",
                get(routes_library::stream_item),
            )
            .route(
                "/api/v1/library/items/{item_id}",
                get(routes_library::public_get),
            )
            .route(
                "/api/v1/library/download-by-ref",
                get(routes_library::download_by_ref),
            )
            .route(
                "/api/v1/admin/library/items",
                // The Multipart extractor defaults to a 2 MB body
                // limit; the handler caps library files at 512 MB
                // (ADR-161), so the extractor limit is disabled for
                // this route only — the GET on the same path has no
                // body and is unaffected.
                get(routes_library::admin_list)
                    .post(routes_library::admin_create)
                    .layer(DefaultBodyLimit::disable()),
            )
            .route(
                "/api/v1/admin/library/items/{item_id}",
                get(routes_library::admin_get)
                    .put(routes_library::admin_update)
                    .delete(routes_library::admin_delete)
                    .layer(DefaultBodyLimit::disable()),
            )
            .route(
                "/api/v1/admin/library/items/{item_id}/permanent",
                delete(routes_library::purge_item),
            )
            .route(
                "/api/v1/admin/library/items/{item_id}/transition",
                post(routes_library::transition_item),
            )
            .route(
                "/api/v1/admin/library/items/{item_id}/versions",
                get(routes_library::list_versions),
            )
            .route(
                "/api/v1/admin/library/items/{item_id}/versions/{version}/revert",
                post(routes_library::revert_version),
            )
            .route(
                "/api/v1/admin/library/import",
                post(routes_library::import_item),
            )
            .route(
                "/api/v1/admin/library/items/{item_id}/reprocess",
                post(routes_library::reprocess_item),
            )
            .route(
                "/api/v1/admin/library/items/{item_id}/index-ai",
                post(routes_library::index_ai),
            );
    }
    if unit_native("VIDEOS") {
        router = router
            .route("/api/v1/videos", get(routes_videos::public_list))
            .route(
                "/api/v1/videos/playlists",
                get(routes_videos::public_playlist_list),
            )
            .route(
                "/api/v1/videos/playlists/{playlist_id}",
                get(routes_videos::public_playlist_get),
            )
            .route("/api/v1/videos/saved", get(routes_videos::saved_list))
            .route(
                "/api/v1/videos/{item_id}/saved",
                get(routes_videos::saved_get)
                    .post(routes_videos::saved_save)
                    .delete(routes_videos::saved_unsave),
            )
            .route("/api/v1/videos/{item_id}", get(routes_videos::watch_get))
            .route(
                // matchit allows only one capture per segment, so the
                // `.vtt` suffix is captured whole (`{lang_vtt}`) and
                // stripped in the handler — 404 for a non-`.vtt` name.
                "/api/v1/videos/{item_id}/subtitles/{lang_vtt}",
                get(routes_videos::subtitle_vtt_get),
            )
            .route(
                "/api/v1/videos/{item_id}/progress",
                get(routes_videos::progress_get).put(routes_videos::progress_put),
            )
            .route(
                "/api/v1/admin/videos/playlists",
                get(routes_videos::admin_playlist_list).post(routes_videos::admin_playlist_create),
            )
            .route(
                "/api/v1/admin/videos/playlists/{playlist_id}",
                patch(routes_videos::admin_playlist_update)
                    .delete(routes_videos::admin_playlist_delete),
            )
            .route(
                "/api/v1/admin/videos/playlists/{playlist_id}/items",
                post(routes_videos::admin_playlist_item_add),
            )
            .route(
                "/api/v1/admin/videos/playlists/{playlist_id}/items/{item_id}",
                delete(routes_videos::admin_playlist_item_remove),
            )
            .route(
                "/api/v1/admin/videos/playlists/{playlist_id}/items/order",
                put(routes_videos::admin_playlist_reorder),
            )
            .route(
                "/api/v1/admin/videos/subtitles",
                get(routes_videos::admin_subtitle_statuses),
            )
            .route(
                "/api/v1/admin/videos/{item_id}/subtitles/generate",
                post(routes_videos::admin_subtitle_generate),
            )
            .route(
                "/api/v1/admin/videos/{item_id}/subtitles/{lang}",
                get(routes_videos::admin_subtitle_cues_get)
                    .put(routes_videos::admin_subtitle_cues_put),
            )
            .route(
                "/api/v1/admin/videos/candidates",
                get(routes_videos::admin_candidates),
            );
    }
    if unit_native("SOCIAL") {
        router = router
            .route(
                "/api/v1/social/groups",
                post(routes_social::create_group).get(routes_social::list_groups),
            )
            .route(
                "/api/v1/social/groups/{group_id}",
                get(routes_social::get_group),
            )
            .route(
                "/api/v1/social/groups/{group_id}/join",
                post(routes_social::join_group),
            )
            .route(
                "/api/v1/social/groups/{group_id}/leave",
                post(routes_social::leave_group),
            )
            .route("/api/v1/social/feed", get(routes_social::feed))
            .route(
                "/api/v1/social/groups/{group_id}/posts",
                get(routes_social::group_posts),
            )
            .route("/api/v1/social/posts", post(routes_social::create_post))
            .route(
                "/api/v1/social/posts/{post_id}",
                get(routes_social::get_post),
            )
            .route(
                "/api/v1/social/posts/{post_id}/like",
                post(routes_social::like_post).delete(routes_social::unlike_post),
            )
            .route(
                "/api/v1/social/posts/{post_id}/comments",
                post(routes_social::create_comment).get(routes_social::list_comments),
            )
            .route("/api/v1/social/follows", post(routes_social::follow))
            .route(
                "/api/v1/social/follows/{followed_id}",
                delete(routes_social::unfollow),
            )
            .route("/api/v1/social/report", post(routes_social::create_report))
            .route(
                "/api/v1/social/notifications",
                get(routes_social::list_notifications),
            )
            .route(
                "/api/v1/social/notifications/{notif_id}/read",
                post(routes_social::notification_read),
            )
            .route(
                "/api/v1/social/notifications/unread-count",
                get(routes_social::notifications_unread_count),
            )
            .route(
                "/api/v1/admin/social/reports",
                get(routes_social::report_queue),
            )
            .route(
                "/api/v1/admin/social/reports/{report_id}/action",
                post(routes_social::report_action),
            )
            .route(
                "/api/v1/moderation/banned-words",
                get(routes_social::list_banned_words).post(routes_social::add_banned_word),
            )
            .route(
                "/api/v1/moderation/banned-words/{word_id}",
                delete(routes_social::delete_banned_word),
            );
    }
    if unit_native("LMS") {
        router = router
            .route("/api/v1/lms/courses", get(routes_lms::list_courses))
            .route(
                "/api/v1/lms/courses/{course_id}",
                get(routes_lms::get_course),
            )
            .route(
                "/api/v1/lms/lessons/{lesson_id}",
                get(routes_lms::get_lesson),
            )
            .route(
                "/api/v1/lms/lessons/{lesson_id}/progress",
                post(routes_lms::update_progress),
            )
            .route(
                "/api/v1/lms/quiz/submit",
                post(routes_lms::submit_lesson_quiz),
            )
            .route(
                "/api/v1/lms/quiz/{lesson_id}",
                post(routes_lms::generate_lesson_quiz),
            )
            .route("/api/v1/lms/reports/me", get(routes_lms::study_report))
            .route(
                "/api/v1/lms/recommendations",
                get(routes_lms::recommendations),
            )
            .route("/api/v1/lms/cohorts", get(routes_lms::list_cohorts))
            .route(
                "/api/v1/lms/cohorts/{cohort_id}/enroll",
                post(routes_lms::enroll_cohort),
            )
            .route(
                "/api/v1/lms/certificates/mine",
                get(routes_lms::my_certificate),
            )
            .route(
                "/api/v1/lms/certificates/{code}/download",
                get(routes_lms::download_certificate),
            )
            .route(
                "/api/v1/lms/certificates/download-by-ref",
                get(routes_lms::download_certificate_by_ref),
            )
            .route(
                "/api/v1/lms/certificates/{code}/verify",
                get(routes_lms::verify_certificate),
            )
            .route(
                "/api/v1/certificates/{code}/verify",
                get(routes_lms::verify_certificate),
            )
            .route(
                "/api/v1/admin/lms/curricula",
                post(routes_lms::admin_create_curriculum).get(routes_lms::admin_list_curricula),
            )
            .route(
                "/api/v1/admin/lms/curricula/{mid}",
                patch(routes_lms::admin_update_curriculum)
                    .delete(routes_lms::admin_delete_curriculum),
            )
            .route(
                "/api/v1/admin/lms/courses",
                post(routes_lms::admin_create_course).get(routes_lms::admin_list_courses),
            )
            .route(
                "/api/v1/admin/lms/courses/{mid}",
                patch(routes_lms::admin_update_course).delete(routes_lms::admin_delete_course),
            )
            .route(
                "/api/v1/admin/lms/courses/{course_id}/lessons",
                get(routes_lms::admin_list_lessons),
            )
            .route(
                "/api/v1/admin/lms/lessons",
                post(routes_lms::admin_create_lesson),
            )
            .route(
                "/api/v1/admin/lms/lessons/{mid}",
                patch(routes_lms::admin_update_lesson).delete(routes_lms::admin_delete_lesson),
            )
            .route(
                "/api/v1/admin/lms/cohorts",
                post(routes_lms::admin_create_cohort).get(routes_lms::admin_list_cohorts),
            )
            .route(
                "/api/v1/admin/lms/cohorts/{mid}",
                patch(routes_lms::admin_update_cohort).delete(routes_lms::admin_delete_cohort),
            )
            .route(
                "/api/v1/admin/lms/cohorts/{cohort_id}/enrollments",
                get(routes_lms::admin_list_cohort_enrollments),
            )
            .route(
                "/api/v1/admin/lms/prerequisites",
                post(routes_lms::admin_add_prerequisite)
                    .get(routes_lms::admin_list_prerequisites)
                    .delete(routes_lms::admin_remove_prerequisite),
            )
            .route(
                "/api/v1/admin/lms/users/{user_id}/progress",
                get(routes_lms::admin_user_progress),
            )
            .route(
                "/api/v1/admin/lms/certificates",
                get(routes_lms::admin_list_certificates),
            );
    }
    if unit_native("VOICE") {
        router = router
            .route(
                "/api/v1/voice/tts-audio-by-ref",
                get(routes_voice::tts_audio_by_ref),
            )
            .route(
                "/api/v1/admin/voice/settings",
                get(routes_voice::get_voice_settings)
                    .put(routes_voice::admin_update_voice_settings),
            )
            .route(
                "/api/v1/admin/voice/usage",
                get(routes_voice::list_voice_usage),
            );
    }
    if unit_native("CALCULATORS") {
        router = router
            // Public.
            .route(
                "/api/v1/calculators/inheritance",
                post(routes_calculators::inheritance_calculate),
            )
            .route(
                "/api/v1/calculators/inheritance/cases",
                post(routes_calculators::inheritance_calculate)
                    .get(routes_calculators::inheritance_cases_list),
            )
            .route(
                "/api/v1/calculators/zakat",
                post(routes_calculators::zakat_calculate),
            )
            .route(
                "/api/v1/calculators/zakat/nisab-rate",
                get(routes_calculators::nisab_rate),
            )
            .route(
                "/api/v1/calculators/zakat/extended",
                post(routes_calculators::zakat_extended),
            )
            .route(
                "/api/v1/calculators/inheritance/miras",
                post(routes_calculators::inheritance_miras),
            )
            .route(
                "/api/v1/calculators/mosaref",
                post(routes_calculators::mosaref_conjugate),
            )
            // Admin: rule configs + audit.
            .route(
                "/api/v1/admin/calculators/rules",
                get(routes_calculators::rule_list).post(routes_calculators::rule_create),
            )
            .route(
                "/api/v1/admin/calculators/rules/{rule_id}",
                get(routes_calculators::rule_get).patch(routes_calculators::rule_update),
            )
            .route(
                "/api/v1/admin/calculators/rules/{rule_id}/submit",
                post(routes_calculators::rule_submit),
            )
            .route(
                "/api/v1/admin/calculators/rules/{rule_id}/review",
                post(routes_calculators::rule_review),
            )
            .route(
                "/api/v1/admin/calculators/rules/{rule_id}/history",
                get(routes_calculators::rule_history),
            )
            .route(
                "/api/v1/admin/calculators/audit",
                get(routes_calculators::calculator_audit),
            );
    }
    if unit_native("FINANCE") {
        router = router
            // Public.
            .route("/api/v1/finance/donate", post(routes_finance::donate))
            .route(
                "/api/v1/finance/callback",
                get(routes_finance::payment_callback),
            )
            .route(
                "/api/v1/finance/webhook/{gateway}",
                post(routes_finance::payment_webhook),
            )
            .route(
                "/api/v1/finance/callback/idpay",
                post(routes_finance::idpay_callback),
            )
            .route(
                "/api/v1/finance/donation-methods",
                get(routes_finance::donation_methods),
            )
            .route(
                "/api/v1/finance/donate/manual",
                // The Multipart extractor defaults to a 2 MB body
                // limit; the receipt field is capped at 5 MB by the
                // handler itself (413 receipt_too_large), so the
                // extractor limit is disabled for this route only.
                post(routes_finance::donate_manual).layer(DefaultBodyLimit::disable()),
            )
            .route(
                "/api/v1/finance/campaigns",
                get(routes_finance::list_campaigns),
            )
            .route(
                "/api/v1/finance/campaigns/{campaign_id}",
                get(routes_finance::get_campaign),
            )
            .route(
                "/api/v1/finance/recurring",
                post(routes_finance::create_recurring),
            )
            // Admin.
            .route(
                "/api/v1/admin/finance/campaigns",
                post(routes_finance::admin_create_campaign)
                    .get(routes_finance::admin_list_campaigns),
            )
            .route(
                "/api/v1/admin/finance/campaigns/{campaign_id}",
                put(routes_finance::admin_update_campaign)
                    .patch(routes_finance::admin_update_campaign)
                    .delete(routes_finance::admin_delete_campaign),
            )
            .route(
                "/api/v1/admin/finance/donations",
                get(routes_finance::admin_list_donations),
            )
            .route(
                "/api/v1/admin/finance/ledger",
                get(routes_finance::admin_list_ledger),
            )
            .route(
                "/api/v1/admin/finance/reconcile",
                get(routes_finance::admin_reconcile),
            )
            .route(
                "/api/v1/admin/finance/gateways",
                get(routes_finance::admin_gateway_statuses),
            )
            .route(
                "/api/v1/admin/finance/manual-donations",
                get(routes_finance::admin_list_manual_donations),
            )
            .route(
                "/api/v1/admin/finance/manual-donations/{proof_id}/proof-image",
                get(routes_finance::admin_manual_proof_image),
            )
            .route(
                "/api/v1/admin/finance/fx-rate",
                get(routes_finance::admin_fx_rate),
            )
            .route(
                "/api/v1/admin/finance/manual-donations/{proof_id}/approve",
                post(routes_finance::approve_manual_donation),
            )
            .route(
                "/api/v1/admin/finance/manual-donations/{proof_id}/reject",
                post(routes_finance::reject_manual_donation),
            );
    }
    if unit_native("META") {
        router = router
            .route("/api/v1/themes/active", get(routes_meta::themes_active))
            .route("/api/v1/settings/public", get(routes_meta::settings_public))
            .route("/api/v1/i18n/detect", get(routes_meta::i18n_detect));
    }
    if unit_native("ACTIVITY") {
        router = router.route(
            "/api/v1/activity/events",
            post(routes_activity::post_activity_event),
        );
    }
    if unit_native("API_KEYS") {
        router = router
            .route(
                "/api/v1/api-keys",
                post(routes_api_keys::create_key).get(routes_api_keys::list_keys),
            )
            .route(
                "/api/v1/api-keys/{key_id}",
                get(routes_api_keys::get_key).patch(routes_api_keys::update_key),
            )
            .route(
                "/api/v1/api-keys/{key_id}/revoke",
                post(routes_api_keys::revoke_key),
            )
            .route(
                "/api/v1/api-keys/{key_id}/usage",
                get(routes_api_keys::usage_stats),
            )
            .route(
                "/api/v1/api-keys/{key_id}/embed-snippet",
                get(routes_api_keys::embed_snippet),
            );
    }
    if unit_native("USERS") {
        router = router
            .route(
                "/api/v1/users/me",
                get(routes_users::get_me)
                    .patch(routes_users::update_me)
                    .delete(routes_users::delete_me),
            )
            .route(
                "/api/v1/users/me/avatar",
                post(routes_users::upload_avatar).layer(DefaultBodyLimit::disable()),
            )
            .route(
                "/api/v1/users/me/sessions",
                get(routes_users::list_sessions),
            )
            .route(
                "/api/v1/users/me/sessions/{session_id}",
                delete(routes_users::revoke_session),
            )
            .route("/api/v1/users/me/consent", get(routes_users::list_consents))
            .route("/api/v1/users/me/export", post(routes_users::export_data))
            .route("/api/v1/admin/users", get(routes_users::admin_list_users))
            .route(
                "/api/v1/users/me/devices",
                post(routes_users::register_device),
            )
            .route(
                "/api/v1/notifications/web-push/vapid-key",
                get(routes_users::vapid_key),
            )
            .route(
                "/api/v1/users/me/web-push/subscriptions",
                post(routes_users::subscribe_web_push).delete(routes_users::unsubscribe_web_push),
            )
            .route(
                "/api/v1/users/me/notifications",
                get(routes_users::list_my_notifications),
            )
            .route(
                "/api/v1/users/me/notifications/{notification_id}/read",
                post(routes_users::mark_notification_read),
            )
            .route(
                "/api/v1/users/avatar-by-ref",
                get(routes_users::avatar_by_ref),
            );
    }
    if unit_native("AUTH") {
        router = router
            .route("/api/v1/auth/register", post(routes_auth::register))
            .route("/api/v1/auth/login", post(routes_auth::login))
            .route("/api/v1/auth/refresh", post(routes_auth::refresh))
            .route("/api/v1/auth/logout", post(routes_auth::logout))
            .route("/api/v1/auth/logout-all", post(routes_auth::logout_all))
            .route("/api/v1/auth/verify-email", post(routes_auth::verify_email))
            .route(
                "/api/v1/auth/register/verify-email",
                post(routes_auth::register_verify_email),
            )
            .route(
                "/api/v1/auth/register/phone-code/request",
                post(routes_auth::register_phone_code_request),
            )
            .route(
                "/api/v1/auth/register/phone-code/verify",
                post(routes_auth::register_phone_code_verify),
            )
            .route(
                "/api/v1/auth/register/set-password",
                post(routes_auth::register_set_password),
            )
            .route(
                "/api/v1/auth/register/resend",
                post(routes_auth::register_resend),
            )
            .route(
                "/api/v1/auth/verify-phone/request",
                post(routes_auth::verify_phone_request),
            )
            .route("/api/v1/auth/verify-phone", post(routes_auth::verify_phone))
            .route(
                "/api/v1/auth/password-reset/request",
                post(routes_auth::password_reset_request),
            )
            .route(
                "/api/v1/auth/password-reset/confirm",
                post(routes_auth::password_reset_confirm),
            )
            .route("/api/v1/auth/2fa/setup", post(routes_auth::twofa_setup))
            .route("/api/v1/auth/2fa/enable", post(routes_auth::twofa_enable))
            .route("/api/v1/auth/2fa/recover", post(routes_auth::twofa_recover))
            .route("/api/v1/auth/2fa/status", get(routes_auth::twofa_status))
            .route("/api/v1/auth/2fa/disable", post(routes_auth::twofa_disable))
            .route(
                "/api/v1/auth/2fa/recovery/regenerate",
                post(routes_auth::twofa_regenerate),
            )
            .route("/api/v1/auth/ws-ticket", post(routes_auth::ws_ticket));
    }
    if unit_native("ADMIN") {
        router = router
            .route("/api/v1/admin/settings", get(routes_admin::get_settings))
            .route("/api/v1/admin/settings", put(routes_admin::put_settings))
            .route(
                "/api/v1/admin/settings/reencrypt",
                post(routes_admin::reencrypt_secrets),
            )
            .route(
                "/api/v1/admin/events/dead-letter",
                get(routes_admin::list_dead_letter),
            )
            .route(
                "/api/v1/admin/events/dead-letter/{event_id}/retry",
                post(routes_admin::retry_dead_letter),
            )
            .route(
                "/api/v1/admin/fonts",
                post(routes_admin::upload_font).layer(DefaultBodyLimit::disable()),
            )
            .route(
                "/api/v1/admin/fonts/{locale}",
                delete(routes_admin::delete_font),
            )
            .route(
                "/api/v1/admin/sync/devices",
                get(routes_admin::list_sync_devices),
            )
            .route(
                "/api/v1/admin/builds/releases",
                get(routes_admin::list_releases),
            )
            .route(
                "/api/v1/admin/builds/prereqs",
                get(routes_admin::get_prereqs),
            )
            .route(
                "/api/v1/admin/builds/rebuild",
                post(routes_admin::post_rebuild),
            )
            .route(
                "/api/v1/admin/builds/requests",
                get(routes_admin::list_requests),
            )
            .route(
                "/api/v1/admin/builds/releases",
                post(routes_admin::create_release),
            )
            .route(
                "/api/v1/admin/connections/status",
                get(routes_admin::get_connections_status),
            )
            .route(
                "/api/v1/admin/connections/test/{service}",
                post(routes_admin::test_connection),
            )
            .route(
                "/api/v1/admin/notifications/broadcast",
                post(routes_admin::create_broadcast),
            )
            .route(
                "/api/v1/admin/notifications/broadcasts",
                get(routes_admin::list_broadcasts),
            )
            .route(
                "/api/v1/admin/notifications/broadcasts/{broadcast_id}",
                get(routes_admin::get_broadcast),
            )
            .route(
                "/api/v1/admin/notifications/delivery-stats",
                get(routes_admin::get_delivery_stats),
            )
            .route(
                "/api/v1/admin/notifications/channels",
                get(routes_admin::get_channels),
            )
            .route(
                "/api/v1/admin/notifications/preview",
                post(routes_admin::post_broadcast_preview),
            )
            .route("/api/v1/admin/roles", get(routes_admin::list_roles))
            .route("/api/v1/admin/roles", post(routes_admin::create_role))
            .route(
                "/api/v1/admin/roles/permissions",
                get(routes_admin::list_permissions),
            )
            .route(
                "/api/v1/admin/roles/{role_id}",
                put(routes_admin::update_role),
            )
            .route(
                "/api/v1/admin/roles/{role_id}",
                delete(routes_admin::delete_role),
            )
            .route(
                "/api/v1/admin/users/dashboard",
                get(routes_admin::get_users_dashboard),
            )
            .route(
                "/api/v1/admin/users/stats",
                get(routes_admin::get_users_stats),
            )
            .route(
                "/api/v1/admin/users/trash",
                get(routes_admin::get_users_trash),
            )
            .route(
                "/api/v1/admin/users/{user_id}/overview",
                get(routes_admin::get_user_overview),
            )
            .route(
                "/api/v1/admin/users/{user_id}/roles",
                patch(routes_admin::patch_user_roles),
            )
            .route(
                "/api/v1/admin/users/{user_id}/sessions/revoke",
                post(routes_admin::revoke_user_sessions),
            )
            .route(
                "/api/v1/admin/users/{user_id}/suspend",
                post(routes_admin::suspend_user),
            )
            .route(
                "/api/v1/admin/users/{user_id}/activate",
                post(routes_admin::activate_user),
            )
            .route(
                "/api/v1/admin/users/{user_id}",
                delete(routes_admin::soft_delete_user),
            )
            .route(
                "/api/v1/admin/users/{user_id}/restore",
                post(routes_admin::restore_user),
            )
            .route(
                "/api/v1/admin/users/{user_id}/permanent",
                delete(routes_admin::permanent_delete_user),
            );
    }

    // ---- Wave 8 projects (ADR-141) --------------------------------------
    if unit_native("PROJECTS") {
        router = router
            .route(
                "/api/v1/projects",
                get(routes_projects::list_projects).post(routes_projects::create_project),
            )
            .route(
                "/api/v1/projects/tasks/by-entity",
                get(routes_projects::tasks_by_entity),
            )
            .route(
                "/api/v1/projects/{project_id}",
                get(routes_projects::get_project)
                    .patch(routes_projects::update_project)
                    .delete(routes_projects::delete_project),
            )
            .route(
                "/api/v1/projects/{project_id}/tasks",
                get(routes_projects::list_tasks).post(routes_projects::create_task),
            )
            .route(
                "/api/v1/projects/tasks/{task_id}",
                get(routes_projects::get_task)
                    .patch(routes_projects::update_task)
                    .delete(routes_projects::delete_task),
            )
            .route(
                "/api/v1/projects/tasks/{task_id}/move",
                post(routes_projects::move_task),
            )
            .route(
                "/api/v1/staff",
                get(routes_projects::list_staff).post(routes_projects::create_staff),
            )
            .route(
                "/api/v1/staff/{staff_id}",
                get(routes_projects::get_staff)
                    .patch(routes_projects::update_staff)
                    .delete(routes_projects::delete_staff),
            )
            .route(
                "/api/v1/admin/projects/due-soon-cycle",
                post(routes_projects::due_soon_cycle),
            );
    }

    // ---- Wave 8 lift (ADR-133 – ADR-140) --------------------------------
    // Native metrics / health / openapi / static / realtime, plus the
    // explicit sidecar contract for the 8 routes that need the Python
    // toolchain. No catch-all proxy remains: anything unmatched is a
    // native 404, and a wrong method on a known path is a native 405.
    router = router
        .route("/metrics", get(routes_lift::metrics_handler))
        .route("/api/v1/health", get(routes_lift::health_v1))
        .route("/openapi.json", get(routes_lift::openapi_handler))
        .route("/static/{*path}", get(routes_lift::static_file))
        .route("/ws/events", get(routes_lift::ws_events))
        // `POST /api/v1/fatwa/ask` (+ SSE) is native since P6
        // (ADR-194, routes_fatwa_ask) — it left the sidecar contract.
        .route("/api/v1/fatwa/ask", post(routes_fatwa_ask::ask))
        // The remaining sidecar routes (ADR-159): the router's 2 MB
        // default body limit is disabled so the forwarder's own caps
        // govern (audio 32 MB → 413 `hifz_audio_too_large` / 422
        // `audio_too_large`) and the client gets the proper envelope
        // code instead of a bare 413.
        .route(
            "/api/v1/finance/receipts/{donation_id}",
            get(routes_finance::receipt_pdf),
        )
        .route(
            "/api/v1/quran/hifz/attempts/{attempt_id}/grade",
            post(routes_lift::sidecar_hifz_grade).layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/api/v1/quran/hifz/attempts/{attempt_id}/grade-word",
            post(routes_lift::sidecar_hifz_grade_word).layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/api/v1/quran/hifz/tests/{test_id}/questions/{question_id}/answer",
            post(routes_lift::sidecar_hifz_test_answer).layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/api/v1/quran/hifz/voice-search",
            post(routes_lift::sidecar_hifz_voice_search).layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/api/v1/voice/transcribe",
            post(routes_lift::sidecar_voice_transcribe).layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/api/v1/voice/ask",
            post(routes_lift::sidecar_voice_ask).layer(DefaultBodyLimit::disable()),
        );

    // The OpenAPI spec is generated from the router just built (see
    // routes_lift::openapi_spec); the realtime poller fans the outbox
    // out to live WebSocket subscribers. The spec is cached
    // process-wide: since the lift the registered routes no longer
    // depend on env or config (the kill switches are retired), so
    // every router builds the same spec.
    static OPENAPI_CACHE: OnceLock<String> = OnceLock::new();
    let spec = OPENAPI_CACHE
        .get_or_init(|| routes_lift::openapi_spec(&router))
        .clone();
    let mut state = state;
    state.openapi_json = Arc::new(spec);
    routes_lift::spawn_realtime_poller(&state);
    // Middleware stack (security hardening, see http_layers.rs). In
    // axum the last `.layer` is the outermost: request id + access log
    // → widget CORS → app CORS → security headers → gzip → metrics →
    // panic catcher → routes.
    let hsts = boot_checks::is_strict_env(&state.config.app_env);
    let cors = http_layers::cors_layer(&state.config.cors_allow_origins);
    router
        .fallback(routes_lift::not_found)
        .method_not_allowed_fallback(routes_lift::method_not_allowed)
        .layer(http_layers::catch_panic_layer())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            routes_lift::metrics_middleware,
        ))
        .layer(http_layers::compression_layer())
        .layer(middleware::from_fn_with_state(
            hsts,
            http_layers::security_headers,
        ))
        .layer(tower::util::option_layer(cors))
        .layer(middleware::from_fn(http_layers::widget_cors))
        .layer(middleware::from_fn(http_layers::request_id_and_access_log))
        .with_state(state)
}

/// Liveness, pure: the process is alive. Exactly `{"status":"ok","env":...}`,
/// like the Python `GET /health`.
async fn health(State(state): State<AppState>) -> Json<Value> {
    Json(json!({"status": "ok", "env": state.config.app_env}))
}

/// Readiness, mirroring the Python `GET /ready` exactly:
/// DB probed with `SELECT 1` and a 3-second timeout; Redis only reported
/// (`ok` / `unavailable`, 2-second PING timeout) and never fails readiness.
/// DB failure → 503 `not_ready`; DB ok → 200 `ready`.
async fn ready(State(state): State<AppState>) -> (StatusCode, Json<Value>) {
    let db_ok = probe_db(state.config.database_url.as_deref()).await;
    let redis_status = probe_redis(&state.limiter).await;
    if !db_ok {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "not_ready",
                "env": state.config.app_env,
                "db": "unavailable",
                "redis": redis_status,
            })),
        );
    }
    (
        StatusCode::OK,
        Json(json!({
            "status": "ready",
            "env": state.config.app_env,
            "db": "ok",
            "redis": redis_status,
        })),
    )
}

/// Probe the database with `SELECT 1` under a 3-second timeout.
/// Postgres via `PgPool`, `sqlite://` (and `sqlite+aiosqlite://`, the
/// Python dialect form) via a sqlite pool. Unset, empty or invalid URLs,
/// and any error or timeout, mean unavailable — never a panic.
async fn probe_db(database_url: Option<&str>) -> bool {
    let Some(url) = database_url.map(str::trim).filter(|u| !u.is_empty()) else {
        return false;
    };
    let check = async {
        if url.starts_with("sqlite") {
            let normalized = normalize_sqlite_url(url);
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect(&normalized)
                .await
                .ok()?;
            let ok = sqlx::query("SELECT 1").fetch_one(&pool).await.is_ok();
            pool.close().await;
            if ok {
                Some(())
            } else {
                None
            }
        } else if url.starts_with("postgres://") || url.starts_with("postgresql://") {
            let pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .connect(url)
                .await
                .ok()?;
            let ok = sqlx::query("SELECT 1").fetch_one(&pool).await.is_ok();
            pool.close().await;
            if ok {
                Some(())
            } else {
                None
            }
        } else {
            None
        }
    };
    tokio::time::timeout(Duration::from_secs(3), check)
        .await
        .ok()
        .flatten()
        .is_some()
}

/// Normalize sqlite URL forms sqlx understands: `sqlite://:memory:` becomes
/// the canonical `sqlite::memory:`, and the Python SQLAlchemy form
/// `sqlite+aiosqlite://...` becomes plain `sqlite://...`.
fn normalize_sqlite_url(url: &str) -> String {
    if url == "sqlite://:memory:" {
        return "sqlite::memory:".to_string();
    }
    url.replace("sqlite+aiosqlite://", "sqlite://")
}

/// PING Redis under a 2-second timeout through the rate limiter's
/// pooled connection (one multiplexed connection per process, instead
/// of a new TCP connection per `/ready` probe). Returns `"ok"` or
/// `"unavailable"`.
async fn probe_redis(limiter: &RateLimiter) -> &'static str {
    if limiter.ping(Duration::from_secs(2)).await {
        "ok"
    } else {
        "unavailable"
    }
}
