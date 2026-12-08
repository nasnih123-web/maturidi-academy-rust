//! Wave 9 PR-4 tests: the three real bugs the local full-stack battery
//! found (PR-4 local run, 2026-11-24) plus the int-type audit they
//! triggered (ADR-169/170/171).
//!
//! * Fernet interop (ADR-169): covered by unit tests in `crypto.rs`
//!   (a real Python-generated padded token fixture). This file covers
//!   the HTTP-level regressions.
//! * Registration (ADR-170): register must return 201 and write the 15
//!   notification-preference rows. The bug hid because TEST_SCHEMA
//!   itself declared the phantom `created_at` column; the schema is
//!   fixed in the same change, and the battery re-run against the real
//!   alembic schema is the Postgres proof.
//! * TOTP lockout (ADR-171): on real Postgres (INT4 `totp_last_step`)
//!   enabling 2FA then logging in must work. PG-gated, like the
//!   wave8 smokes; the SQLite suite cannot see this (SQLite integers
//!   are 64-bit).
//! * Donations amount (ADR-171 audit): `donations.amount` is BigInteger
//!   in production; a row above i32 range must read back through the
//!   user data export on real Postgres.

use axum::{
    body::Body,
    extract::ConnectInfo,
    http::{Method, Request, StatusCode},
};
use chrono::Utc;
use hmac::{Hmac, Mac};
use maturidi_api_rs::{build_router, init_test_schema, AppState, Config, Db, IntoArg, TEST_SCHEMA};
use serde_json::{json, Value};
use sha1::Sha1;
use std::net::SocketAddr;
use tower::ServiceExt;
use uuid::Uuid;

fn test_config() -> Config {
    Config {
        app_env: "test".to_string(),
        database_url: Some("sqlite://:memory:".to_string()),
        redis_url: "redis://127.0.0.1:6399/0".to_string(),
        jwt_secret: "test-jwt-secret-wave9-pr4".to_string(),
        encryption_key: "test-encryption-key-wave9-pr4".to_string(),
        captcha_enabled: false,
        storage_dir: format!(
            "{}/wave9-pr4-storage-{}",
            std::env::temp_dir().display(),
            std::process::id()
        ),
        ..Default::default()
    }
}

struct Env {
    state: AppState,
    db: Db,
}

impl Env {
    async fn sqlite() -> Self {
        let db = Db::connect("sqlite://:memory:")
            .await
            .expect("sqlite connect");
        init_test_schema(&db).await.expect("test schema");
        let state = AppState::with_db(test_config(), Some(db.clone()));
        Self { state, db }
    }

    fn router(&self) -> axum::Router {
        build_router(self.state.clone())
    }

    async fn call(&self, req: Request<Body>) -> (StatusCode, Value) {
        let res = self.router().oneshot(req).await.expect("oneshot");
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .expect("read body");
        let value: Value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).to_string()));
        (status, value)
    }
}

fn req(method: Method, uri: &str, body: Option<Value>) -> Request<Body> {
    let builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 43111))));
    match body {
        Some(v) => builder
            .body(Body::from(serde_json::to_string(&v).unwrap()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    }
}

fn authed(request: Request<Body>, token: &str) -> Request<Body> {
    let mut request = request;
    request
        .headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    request
}

fn err_code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or("<no error code>")
}

/// Register (email + password) then log in. Returns (user_id, access, refresh).
async fn register_user(env: &Env, email: &str) -> (String, String, String) {
    let (status, body) = env
        .call(req(
            Method::POST,
            "/api/v1/auth/register",
            Some(json!({
                "full_name": "Test User",
                "email": email,
                "password": "correct-horse-battery",
                "accept_terms": true,
            })),
        ))
        .await;
    assert_eq!(status, StatusCode::CREATED, "register {email}: {body}");
    let user_id = body["id"].as_str().expect("register id").to_string();
    let (status, body) = env
        .call(req(
            Method::POST,
            "/api/v1/auth/login",
            Some(json!({"identifier": email, "password": "correct-horse-battery"})),
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "login {email}: {body}");
    (
        user_id,
        body["access_token"].as_str().unwrap().to_string(),
        body["refresh_token"].as_str().unwrap().to_string(),
    )
}

// --- TOTP helpers (independent HOTP, copied from wave2) ---

fn b32_decode(secret: &str) -> Vec<u8> {
    let mut bits: u32 = 0;
    let mut nbits = 0;
    let mut out = Vec::new();
    for ch in secret.chars() {
        let v = match ch {
            'A'..='Z' => ch as u32 - 'A' as u32,
            '2'..='7' => ch as u32 - '2' as u32 + 26,
            '=' => break,
            _ => continue,
        };
        bits = (bits << 5) | v;
        nbits += 5;
        if nbits >= 8 {
            nbits -= 8;
            out.push((bits >> nbits) as u8);
        }
    }
    out
}

fn totp_code(secret: &str, unix: i64) -> String {
    totp_code_at(secret, unix / 30)
}

fn totp_code_at(secret: &str, step: i64) -> String {
    let key = b32_decode(secret);
    let mut mac = Hmac::<Sha1>::new_from_slice(&key).expect("hmac key");
    mac.update(&(step as u64).to_be_bytes());
    let hash = mac.finalize().into_bytes();
    let off = (hash[19] & 0x0f) as usize;
    let code = ((u32::from(hash[off] & 0x7f) << 24)
        | (u32::from(hash[off + 1]) << 16)
        | (u32::from(hash[off + 2]) << 8)
        | u32::from(hash[off + 3]))
        % 1_000_000;
    format!("{code:06}")
}

/// Sleep until the TOTP step rolls over: the server claims each step
/// atomically, so a second code in the same 30 s window is `code_reused`.
async fn sleep_until_next_totp_step() {
    let step = Utc::now().timestamp() / 30;
    loop {
        if Utc::now().timestamp() / 30 != step {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

// --- ADR-170: registration ---

#[tokio::test]
async fn register_creates_user_and_notification_prefs() {
    let env = Env::sqlite().await;
    let (status, body) = env
        .call(req(
            Method::POST,
            "/api/v1/auth/register",
            Some(json!({
                "full_name": "Test User",
                "email": "pr4-register@example.com",
                "password": "correct-horse-battery",
                "accept_terms": true,
            })),
        ))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let user_id = body["id"].as_str().expect("register id").to_string();
    // 5 channels x 3 types, no created_at column anywhere.
    let row = env
        .db
        .fetch_one(
            "SELECT COUNT(*) as n FROM notification_preferences WHERE user_id = ?",
            &[Uuid::parse_str(&user_id).unwrap().into_arg()],
        )
        .await
        .expect("count prefs");
    let n: i64 = row.try_get("n").expect("count");
    assert_eq!(n, 15, "5 channels x 3 notification types");
    // And the new account can log in.
    let (status, _) = env
        .call(req(
            Method::POST,
            "/api/v1/auth/login",
            Some(json!({"identifier": "pr4-register@example.com", "password": "correct-horse-battery"})),
        ))
        .await;
    assert_eq!(status, StatusCode::OK);
}

// --- ADR-171 audit: INTEGER share_count read as i32 ---

#[tokio::test]
async fn article_share_increments() {
    let env = Env::sqlite().await;
    let now = Utc::now();
    env.db
        .execute(
            "INSERT INTO articles (id, title, body, slug, workflow_status, share_count, published_at, created_at, updated_at) VALUES (?, ?, ?, ?, 'published', 0, ?, ?, ?)",
            &[
                Uuid::new_v4().into_arg(),
                json!({"fa": "مقاله تست"}).into_arg(),
                json!({"fa": "متن"}).into_arg(),
                "pr4-share-article".into_arg(),
                now.into_arg(),
                now.into_arg(),
                now.into_arg(),
            ],
        )
        .await
        .expect("seed article");
    for expected in [1, 2] {
        let (status, body) = env
            .call(req(
                Method::POST,
                "/api/v1/articles/pr4-share-article/share",
                None,
            ))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["share_count"], json!(expected), "{body}");
    }
}

#[tokio::test]
async fn fatwa_topic_share_increments() {
    let env = Env::sqlite().await;
    let now = Utc::now();
    let topic_id = Uuid::new_v4();
    env.db
        .execute(
            "INSERT INTO fiqh_topics (id, title, workflow_status, share_count, published_at, created_at, updated_at) VALUES (?, ?, 'published', 0, ?, ?, ?)",
            &[
                topic_id.into_arg(),
                json!({"fa": "موضوع تست"}).into_arg(),
                now.into_arg(),
                now.into_arg(),
                now.into_arg(),
            ],
        )
        .await
        .expect("seed topic");
    let (status, body) = env
        .call(req(
            Method::POST,
            &format!("/api/v1/fatwa/topics/{topic_id}/share"),
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["share_count"], json!(1), "{body}");
}

// --- Postgres-gated: ADR-171 TOTP + donations amount ---

/// Serializes the Postgres tests in this file: they share one DB and
/// both drop/re-create the schema (same pattern as wave8_lift).
static PG_SMOKE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn pg_env() -> Env {
    let url = std::env::var("WAVE2_PG_URL").expect("WAVE2_PG_URL");
    let db = Db::connect(&url).await.expect("pg connect");
    let mut tables = Vec::new();
    for part in TEST_SCHEMA.split("CREATE TABLE") {
        let name: String = part
            .trim_start()
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if !name.is_empty() {
            tables.push(name);
        }
    }
    for table in tables {
        db.execute(&format!("DROP TABLE IF EXISTS {table} CASCADE"), &[])
            .await
            .unwrap();
    }
    init_test_schema(&db).await.expect("pg test schema");
    let state = AppState::with_db(test_config(), Some(db.clone()));
    Env { state, db }
}

/// Run with WAVE2_PG_URL set; skipped otherwise (like the wave8 smokes).
/// Before ADR-171 this failed on Postgres: enabling 2FA claims
/// `totp_last_step` (INT4), and every later `load_user` decoded it as
/// i64 and 500d — on SQLite the same code passes (64-bit integers).
#[tokio::test]
async fn pg_smoke_totp_login_after_enable() {
    if std::env::var("WAVE2_PG_URL").is_err() {
        return;
    }
    let _pg_guard = PG_SMOKE_LOCK.lock().await;
    let env = pg_env().await;
    let (_uid, access, _refresh) = register_user(&env, "pr4-twofa@example.com").await;

    let (status, body) = env
        .call(authed(
            req(Method::POST, "/api/v1/auth/2fa/setup", None),
            &access,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let secret = body["secret"].as_str().unwrap().to_string();

    let code = totp_code(&secret, Utc::now().timestamp());
    let (status, body) = env
        .call(authed(
            req(
                Method::POST,
                "/api/v1/auth/2fa/enable",
                Some(json!({"secret": secret, "code": code})),
            ),
            &access,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["recovery_codes"].as_array().unwrap().len(), 10);

    // Login without a code -> 401 requires_2fa (not a 500).
    let (status, body) = env
        .call(req(
            Method::POST,
            "/api/v1/auth/login",
            Some(
                json!({"identifier": "pr4-twofa@example.com", "password": "correct-horse-battery"}),
            ),
        ))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(err_code(&body), "requires_2fa");

    // Login with a fresh code works, and the authenticated user loads.
    sleep_until_next_totp_step().await;
    let code = totp_code(&secret, Utc::now().timestamp());
    let (status, body) = env
        .call(req(
            Method::POST,
            "/api/v1/auth/login",
            Some(json!({
                "identifier": "pr4-twofa@example.com",
                "password": "correct-horse-battery",
                "totp_code": code,
            })),
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let token = body["access_token"].as_str().unwrap().to_string();
    let (status, body) = env
        .call(authed(req(Method::GET, "/api/v1/users/me", None), &token))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["email"], json!("pr4-twofa@example.com"));
}

/// `donations.amount` is BigInteger in production; a row above the i32
/// range must read back through the user data export on real Postgres.
/// Before ADR-171 the export decoded it as i32 and 500d.
#[tokio::test]
async fn pg_smoke_export_reads_bigint_donation_amount() {
    if std::env::var("WAVE2_PG_URL").is_err() {
        return;
    }
    let _pg_guard = PG_SMOKE_LOCK.lock().await;
    let env = pg_env().await;
    let (uid, access, _refresh) = register_user(&env, "pr4-donor@example.com").await;
    env.db
        .execute(
            "INSERT INTO donations (id, donor_id, amount, currency, status, created_at) VALUES (?, ?, ?, 'IRR', 'succeeded', ?)",
            &[
                Uuid::new_v4().into_arg(),
                Uuid::parse_str(&uid).unwrap().into_arg(),
                (5_000_000_000i64).into_arg(),
                Utc::now().into_arg(),
            ],
        )
        .await
        .expect("seed donation");
    let (status, body) = env
        .call(authed(
            req(Method::POST, "/api/v1/users/me/export", None),
            &access,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let donations = body["donations"].as_array().expect("donations array");
    assert_eq!(donations.len(), 1, "{body}");
    assert_eq!(
        donations[0]["amount"].as_f64(),
        Some(5_000_000_000.0),
        "{body}"
    );
}
