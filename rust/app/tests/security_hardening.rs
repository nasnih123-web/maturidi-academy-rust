//! Security hardening integration tests (audit C-1, H-1, H-2, H-6,
//! M-8, M-9, L-3, L-9).
//!
//! Each test builds a fresh in-memory sqlite DB and a fresh `AppState`
//! and drives the real router with `oneshot`. The rate limiter points
//! at a closed port (6399), so every limiter call takes the in-memory
//! path even on a machine that runs a local Redis.
//!
//! Covered: security headers, HSTS only in production/staging,
//! `X-Request-ID` echo (and its use as the error envelope's
//! `request_id`), app CORS allow/deny, the widget wildcard CORS and
//! preflight, gzip, the panic catcher, the login lockout sequence (per
//! account across IPs, and a success not resetting the per-IP budget),
//! the 11th `verify-phone` attempt answering 429, sidecar header
//! hygiene against a mock sidecar, the storage signing-key fallback per
//! environment, and secret redaction in `Config`'s `Debug`.

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
};

use axum::{
    body::Body,
    extract::ConnectInfo,
    http::{HeaderMap, Method, Request, StatusCode},
    middleware,
    routing::{get, post},
    Json, Router,
};
use maturidi_api_rs::{
    build_router, http_layers, init_test_schema, net::TrustedProxies, storage, AppState, Config, Db,
};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tower::ServiceExt;

const LOCAL: [u8; 4] = [127, 0, 0, 1];
const PASSWORD: &str = "correct-horse-battery";

fn test_config() -> Config {
    Config {
        app_env: "test".to_string(),
        jwt_secret: "security-hardening-test-jwt-secret-long".to_string(),
        captcha_enabled: false,
        // Closed port: the limiter always uses its in-memory window.
        redis_url: "redis://127.0.0.1:6399/0".to_string(),
        storage_dir: format!(
            "{}/security-hardening-storage-{}",
            std::env::temp_dir().display(),
            std::process::id()
        ),
        ..Default::default()
    }
}

struct Env {
    state: AppState,
}

impl Env {
    async fn with(config: Config) -> Self {
        let db = Db::connect("sqlite://:memory:")
            .await
            .expect("sqlite connect");
        init_test_schema(&db).await.expect("test schema");
        Self {
            state: AppState::with_db(config, Some(db)),
        }
    }

    async fn sqlite() -> Self {
        Self::with(test_config()).await
    }

    async fn call_raw(&self, req: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
        let res = build_router(self.state.clone())
            .oneshot(req)
            .await
            .expect("oneshot");
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .expect("read body");
        (status, headers, bytes.to_vec())
    }

    async fn call(&self, req: Request<Body>) -> (StatusCode, Value) {
        let (status, _, bytes) = self.call_raw(req).await;
        let value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).to_string()));
        (status, value)
    }
}

fn req_from(method: Method, uri: &str, body: Option<Value>, ip: [u8; 4]) -> Request<Body> {
    let builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .extension(ConnectInfo(SocketAddr::from((ip, 43111))));
    match body {
        Some(v) => builder
            .body(Body::from(serde_json::to_string(&v).unwrap()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    }
}

fn req(method: Method, uri: &str, body: Option<Value>) -> Request<Body> {
    req_from(method, uri, body, LOCAL)
}

fn with_header(mut request: Request<Body>, name: &'static str, value: &str) -> Request<Body> {
    request
        .headers_mut()
        .append(name, value.parse().expect("header value"));
    request
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

fn err_code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or("<no error code>")
}

fn login_req(identifier: &str, password: &str, ip: [u8; 4]) -> Request<Body> {
    req_from(
        Method::POST,
        "/api/v1/auth/login",
        Some(json!({"identifier": identifier, "password": password})),
        ip,
    )
}

/// Register (email + password) then log in once from 127.0.0.1.
/// Returns the access token.
async fn register_user(env: &Env, email: &str) -> String {
    let (status, body) = env
        .call(req(
            Method::POST,
            "/api/v1/auth/register",
            Some(json!({
                "full_name": "Test User",
                "email": email,
                "password": PASSWORD,
                "accept_terms": true,
            })),
        ))
        .await;
    assert_eq!(status, StatusCode::CREATED, "register {email}: {body}");
    let (status, body) = env.call(login_req(email, PASSWORD, LOCAL)).await;
    assert_eq!(status, StatusCode::OK, "login {email}: {body}");
    body["access_token"].as_str().unwrap().to_string()
}

// ============================ headers ============================

const SECURITY_HEADERS: &[(&str, &str)] = &[
    ("x-content-type-options", "nosniff"),
    ("x-frame-options", "DENY"),
    ("referrer-policy", "strict-origin-when-cross-origin"),
    ("cross-origin-opener-policy", "same-origin"),
    (
        "permissions-policy",
        "camera=(), microphone=(), geolocation=()",
    ),
];

#[tokio::test]
async fn security_headers_on_success_and_error_responses() {
    let env = Env::sqlite().await;
    for uri in ["/health", "/no/such/route"] {
        let (status, headers, _) = env.call_raw(req(Method::GET, uri, None)).await;
        assert!(
            status == StatusCode::OK || status == StatusCode::NOT_FOUND,
            "{uri}: {status}"
        );
        for (name, value) in SECURITY_HEADERS {
            assert_eq!(header(&headers, name), Some(*value), "{uri}: {name}");
        }
        // dev/test never send HSTS (no TLS in front of a local run).
        assert!(
            headers.get("strict-transport-security").is_none(),
            "{uri}: HSTS outside production"
        );
    }
}

#[tokio::test]
async fn hsts_only_in_production_and_staging() {
    for (app_env, expect_hsts) in [
        ("production", true),
        ("staging", true),
        ("dev", false),
        ("test", false),
    ] {
        let config = Config {
            app_env: app_env.to_string(),
            ..test_config()
        };
        let state = AppState::with_db(config, None);
        let res = build_router(state)
            .oneshot(req(Method::GET, "/health", None))
            .await
            .expect("oneshot");
        assert_eq!(res.status(), StatusCode::OK, "{app_env}");
        let hsts = header(res.headers(), "strict-transport-security");
        if expect_hsts {
            assert_eq!(hsts, Some(http_layers::HSTS_VALUE), "{app_env}");
        } else {
            assert_eq!(hsts, None, "{app_env}");
        }
        assert_eq!(
            header(res.headers(), "x-frame-options"),
            Some("DENY"),
            "{app_env}"
        );
    }
}

// ============================ request id ============================

#[tokio::test]
async fn request_id_is_echoed_and_used_in_error_envelope() {
    let env = Env::sqlite().await;

    // A sane client id is kept, echoed, and is the envelope's id.
    let request = with_header(
        req(Method::GET, "/no/such/route", None),
        "x-request-id",
        "client-req-42.a:b_c",
    );
    let (status, headers, bytes) = env.call_raw(request).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        header(&headers, "x-request-id"),
        Some("client-req-42.a:b_c")
    );
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["request_id"], json!("client-req-42.a:b_c"));

    // A domain error (ApiError) carries the same id.
    let request = with_header(
        req(Method::GET, "/api/v1/users/me", None),
        "x-request-id",
        "domain-error-req",
    );
    let (status, headers, bytes) = env.call_raw(request).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(header(&headers, "x-request-id"), Some("domain-error-req"));
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["request_id"], json!("domain-error-req"));

    // An unsafe id is replaced by a fresh UUID.
    let request = with_header(
        req(Method::GET, "/health", None),
        "x-request-id",
        "has space; and=injection",
    );
    let (_, headers, _) = env.call_raw(request).await;
    let rid = header(&headers, "x-request-id").expect("request id header");
    assert_ne!(rid, "has space; and=injection");
    assert!(uuid::Uuid::parse_str(rid).is_ok(), "{rid}");

    // Too long: replaced as well.
    let long = "a".repeat(200);
    let request = with_header(req(Method::GET, "/health", None), "x-request-id", &long);
    let (_, headers, _) = env.call_raw(request).await;
    let rid = header(&headers, "x-request-id").expect("request id header");
    assert!(uuid::Uuid::parse_str(rid).is_ok(), "{rid}");

    // No header: a fresh UUID is generated and echoed.
    let (_, headers, _) = env.call_raw(req(Method::GET, "/health", None)).await;
    let rid = header(&headers, "x-request-id").expect("request id header");
    assert!(uuid::Uuid::parse_str(rid).is_ok(), "{rid}");
}

// ============================ CORS ============================

const CRM_ORIGIN: &str = "https://crm.example.org";

async fn cors_env() -> Env {
    Env::with(Config {
        cors_allow_origins: format!("{CRM_ORIGIN}, https://www.example.org/"),
        ..test_config()
    })
    .await
}

fn preflight(uri: &str, origin: &str) -> Request<Body> {
    let request = req(Method::OPTIONS, uri, None);
    let request = with_header(request, "origin", origin);
    let request = with_header(request, "access-control-request-method", "POST");
    with_header(request, "access-control-request-headers", "content-type")
}

#[tokio::test]
async fn cors_allows_configured_origins_with_credentials() {
    let env = cors_env().await;

    let (status, headers, _) = env
        .call_raw(preflight("/api/v1/auth/login", CRM_ORIGIN))
        .await;
    assert!(status.is_success(), "preflight: {status}");
    assert_eq!(
        header(&headers, "access-control-allow-origin"),
        Some(CRM_ORIGIN)
    );
    assert_eq!(
        header(&headers, "access-control-allow-credentials"),
        Some("true")
    );
    let methods = header(&headers, "access-control-allow-methods").unwrap_or("");
    assert!(methods.contains("POST"), "{methods}");

    // A trailing slash in the setting still matches the bare origin.
    let request = with_header(
        req(Method::GET, "/health", None),
        "origin",
        "https://www.example.org",
    );
    let (status, headers, _) = env.call_raw(request).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header(&headers, "access-control-allow-origin"),
        Some("https://www.example.org")
    );
    assert_eq!(
        header(&headers, "access-control-allow-credentials"),
        Some("true")
    );
    let exposed = header(&headers, "access-control-expose-headers").unwrap_or("");
    assert!(
        exposed.to_ascii_lowercase().contains("x-request-id"),
        "{exposed}"
    );
}

#[tokio::test]
async fn cors_denies_other_origins_and_is_off_when_unset() {
    let env = cors_env().await;
    let (_, headers, _) = env
        .call_raw(preflight("/api/v1/auth/login", "https://evil.example.net"))
        .await;
    // No allow-origin, so the browser refuses the response (tower-http
    // still sends a bare `allow-credentials`, which is inert alone).
    assert!(headers.get("access-control-allow-origin").is_none());

    let request = with_header(
        req(Method::GET, "/health", None),
        "origin",
        "https://evil.example.net",
    );
    let (status, headers, _) = env.call_raw(request).await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get("access-control-allow-origin").is_none());

    // CORS_ALLOW_ORIGINS unset: no CORS headers for anyone.
    let env = Env::sqlite().await;
    let request = with_header(req(Method::GET, "/health", None), "origin", CRM_ORIGIN);
    let (_, headers, _) = env.call_raw(request).await;
    assert!(headers.get("access-control-allow-origin").is_none());
}

#[tokio::test]
async fn widget_routes_answer_wildcard_cors_and_preflight() {
    // App CORS on too: the widget wildcard must still win, without
    // credentials.
    let env = cors_env().await;

    let (status, headers, bytes) = env
        .call_raw(preflight("/api/v1/widgets/prayer-times", CRM_ORIGIN))
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(bytes.is_empty());
    assert_eq!(header(&headers, "access-control-allow-origin"), Some("*"));
    assert_eq!(
        header(&headers, "access-control-allow-methods"),
        Some("GET, OPTIONS")
    );
    assert_eq!(
        header(&headers, "access-control-allow-headers"),
        Some("X-API-Key, Content-Type")
    );
    assert_eq!(header(&headers, "access-control-max-age"), Some("86400"));
    assert!(headers.get("access-control-allow-credentials").is_none());

    let request = with_header(
        req(Method::GET, "/api/v1/widgets/prayer-times", None),
        "origin",
        CRM_ORIGIN,
    );
    let (_, headers, _) = env.call_raw(request).await;
    assert_eq!(header(&headers, "access-control-allow-origin"), Some("*"));
    assert!(headers.get("access-control-allow-credentials").is_none());
}

// ============================ gzip ============================

#[tokio::test]
async fn gzip_for_large_responses_when_accepted() {
    let env = Env::sqlite().await;

    let request = with_header(
        req(Method::GET, "/openapi.json", None),
        "accept-encoding",
        "gzip",
    );
    let (status, headers, bytes) = env.call_raw(request).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header(&headers, "content-encoding"), Some("gzip"));
    assert!(bytes.starts_with(&[0x1f, 0x8b]), "gzip magic");
    let vary = headers
        .get_all("vary")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect::<Vec<_>>()
        .join(",")
        .to_ascii_lowercase();
    assert!(vary.contains("accept-encoding"), "{vary}");

    // Not accepted: plain JSON.
    let (status, headers, bytes) = env.call_raw(req(Method::GET, "/openapi.json", None)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get("content-encoding").is_none());
    let body: Value = serde_json::from_slice(&bytes).expect("plain JSON");
    assert_eq!(body["openapi"], json!("3.0.3"));
    assert!(bytes.len() >= 1000, "openapi.json is large enough to gzip");

    // Small responses are never compressed.
    let request = with_header(req(Method::GET, "/health", None), "accept-encoding", "gzip");
    let (_, headers, bytes) = env.call_raw(request).await;
    assert!(headers.get("content-encoding").is_none());
    assert!(serde_json::from_slice::<Value>(&bytes).is_ok());
}

// ============================ panic catcher ============================

async fn boom() -> &'static str {
    panic!("handler exploded on purpose (security_hardening test)")
}

#[tokio::test]
async fn panicking_handler_answers_500_envelope() {
    let app = Router::new()
        .route("/boom", get(boom))
        .layer(http_layers::catch_panic_layer())
        .layer(middleware::from_fn(http_layers::request_id_and_access_log));
    let request = Request::builder()
        .uri("/boom")
        .header("x-request-id", "panic-req-1")
        .body(Body::empty())
        .unwrap();
    let res = app.oneshot(request).await.expect("connection survives");
    assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(header(res.headers(), "x-request-id"), Some("panic-req-1"));
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).expect("JSON envelope");
    assert_eq!(err_code(&body), "internal_error");
    assert_eq!(body["request_id"], json!("panic-req-1"));
    // The panic message never reaches the client.
    assert!(!String::from_utf8_lossy(&bytes).contains("exploded"));
}

// ============================ login limits ============================

/// Audit H-2: the per-account limit (10 / 15 min) holds across IPs —
/// ten wrong guesses from ten addresses lock the account, and even
/// the right password is refused until the window passes.
#[tokio::test]
async fn login_locks_one_account_across_many_ips() {
    let env = Env::sqlite().await;
    let email = "victim@example.com";
    register_user(&env, email).await;

    for i in 1..=10u8 {
        let (status, body) = env
            .call(login_req(email, "wrong-password", [10, 0, 0, i]))
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "attempt {i}: {body}");
        assert_eq!(err_code(&body), "invalid_credentials");
    }
    let (status, body) = env.call(login_req(email, PASSWORD, [10, 0, 0, 11])).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(err_code(&body), "rate_limited");
    // Case and surrounding spaces do not open a second bucket.
    let (status, _) = env
        .call(login_req(" VICTIM@example.com ", PASSWORD, [10, 0, 0, 12]))
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);

    // Another account is unaffected.
    register_user(&env, "bystander@example.com").await;
}

/// Audit H-2: a successful login no longer wipes the per-IP counter
/// (Python reset `login:{ip}` on any success, so an attacker could log
/// in to their own account every 19 guesses and guess forever). The
/// success only gives back its own hit.
#[tokio::test]
async fn login_success_does_not_reset_ip_budget() {
    let env = Env::sqlite().await;
    let own = "attacker@example.com";
    register_user(&env, own).await;
    let ip = [198, 51, 100, 7];

    // 19 guesses at distinct (unknown) accounts: per-IP count 19.
    for i in 0..19 {
        let (status, body) = env
            .call(login_req(&format!("ghost{i}@example.com"), "guess", ip))
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "guess {i}: {body}");
    }
    // Own login succeeds (20th hit, then refunded).
    let (status, body) = env.call(login_req(own, PASSWORD, ip)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // One more guess fits (count 20) ...
    let (status, body) = env
        .call(login_req("ghost-a@example.com", "guess", ip))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    // ... and then the IP is out of budget.
    let (status, body) = env
        .call(login_req("ghost-b@example.com", "guess", ip))
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(err_code(&body), "rate_limited");
    // Even for the attacker's own, correct password.
    let (status, _) = env.call(login_req(own, PASSWORD, ip)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    // Other IPs are unaffected.
    let (status, _) = env.call(login_req(own, PASSWORD, [198, 51, 100, 8])).await;
    assert_eq!(status, StatusCode::OK);
}

/// Audit M-8: `POST /auth/verify-phone` allows 10 attempts per user
/// per hour; the 11th answers 429 before the code is even checked.
#[tokio::test]
async fn verify_phone_eleventh_attempt_is_429() {
    let env = Env::sqlite().await;
    let token = register_user(&env, "phone-owner@example.com").await;
    let attempt = || {
        with_header(
            req(
                Method::POST,
                "/api/v1/auth/verify-phone",
                Some(json!({"phone": "+989121234567", "code": "123456"})),
            ),
            "authorization",
            &format!("Bearer {token}"),
        )
    };
    for i in 1..=10 {
        let (status, body) = env.call(attempt()).await;
        assert_ne!(status, StatusCode::TOO_MANY_REQUESTS, "attempt {i}: {body}");
        assert!(status.is_client_error(), "attempt {i}: {status} {body}");
        assert_ne!(err_code(&body), "rate_limited", "attempt {i}");
    }
    let (status, body) = env.call(attempt()).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(err_code(&body), "rate_limited");
}

// ============================ sidecar header hygiene ============================

type Captured = Arc<Mutex<Option<HeaderMap>>>;

async fn mock_sidecar() -> (SocketAddr, Captured) {
    let captured: Captured = Arc::new(Mutex::new(None));
    let cap = captured.clone();
    let app = Router::new().route(
        "/api/v1/voice/ask",
        post(move |request: Request<Body>| {
            let cap = cap.clone();
            async move {
                *cap.lock().unwrap() = Some(request.headers().clone());
                (
                    StatusCode::OK,
                    [
                        ("x-sidecar-ok", "1"),
                        ("keep-alive", "timeout=5"),
                        ("proxy-x-debug", "1"),
                    ],
                    Json(json!({"ok": true})),
                )
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, captured)
}

fn hostile_sidecar_request(peer: [u8; 4]) -> Request<Body> {
    let mut request = req_from(
        Method::POST,
        "/api/v1/voice/ask",
        Some(json!({"question": "hi"})),
        peer,
    );
    for (name, value) in [
        ("x-test", "hello"),
        ("x-forwarded-for", "6.6.6.6, 203.0.113.9"),
        ("x-real-ip", "6.6.6.6"),
        ("x-forwarded-proto", "https"),
        ("x-forwarded-host", "evil.example.net"),
        ("forwarded", "for=6.6.6.6;proto=https"),
        ("proxy-authorization", "Basic dGVzdDp0ZXN0"),
        ("connection", "keep-alive, x-hop-secret"),
        ("x-hop-secret", "1"),
        ("keep-alive", "timeout=5"),
        ("te", "trailers"),
        ("transfer-encoding", "chunked"),
        ("expect", "100-continue"),
        ("upgrade", "h2c"),
    ] {
        request = with_header(request, name, value);
    }
    request
}

#[tokio::test]
async fn sidecar_forwarder_strips_hop_by_hop_and_forwarding_headers() {
    let (addr, captured) = mock_sidecar().await;
    let mut config = test_config();
    config.sidecar_url = Some(format!("http://{addr}"));
    let env = Env::with(config).await;

    let (status, headers, bytes) = env.call_raw(hostile_sidecar_request(LOCAL)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    // Response side: hop-by-hop / proxy-* headers from the sidecar are
    // dropped, ordinary ones kept.
    assert_eq!(header(&headers, "x-sidecar-ok"), Some("1"));
    assert!(headers.get("keep-alive").is_none());
    assert!(headers.get("proxy-x-debug").is_none());

    let seen = captured
        .lock()
        .unwrap()
        .clone()
        .expect("sidecar was called");
    assert_eq!(header(&seen, "x-test"), Some("hello"));
    // Untrusted peer, no TRUSTED_PROXIES: the client's forwarding
    // headers are replaced by the peer address.
    assert_eq!(header(&seen, "x-forwarded-for"), Some("127.0.0.1"));
    assert_eq!(header(&seen, "x-real-ip"), Some("127.0.0.1"));
    assert_eq!(header(&seen, "x-forwarded-proto"), Some("http"));
    assert_eq!(seen.get_all("x-forwarded-for").iter().count(), 1);
    for gone in [
        "forwarded",
        "x-forwarded-host",
        "proxy-authorization",
        "x-hop-secret",
        "keep-alive",
        "te",
        "transfer-encoding",
        "expect",
        "upgrade",
    ] {
        assert!(seen.get(gone).is_none(), "{gone} reached the sidecar");
    }
    // The body was re-buffered: a real length, never chunked framing.
    assert_eq!(
        header(&seen, "content-length"),
        Some(
            json!({"question": "hi"})
                .to_string()
                .len()
                .to_string()
                .as_str()
        )
    );
}

#[tokio::test]
async fn sidecar_forwarder_uses_verified_ip_behind_trusted_proxy() {
    let (addr, captured) = mock_sidecar().await;
    let mut config = test_config();
    config.sidecar_url = Some(format!("http://{addr}"));
    config.trusted_proxies = TrustedProxies::new("127.0.0.1", 0);
    let env = Env::with(config).await;

    let (status, _, _) = env.call_raw(hostile_sidecar_request(LOCAL)).await;
    assert_eq!(status, StatusCode::OK);
    let seen = captured
        .lock()
        .unwrap()
        .clone()
        .expect("sidecar was called");
    // Rightmost untrusted hop, never the spoofed left entry.
    assert_eq!(header(&seen, "x-forwarded-for"), Some("203.0.113.9"));
    assert_eq!(header(&seen, "x-real-ip"), Some("203.0.113.9"));
    assert_eq!(header(&seen, "x-forwarded-proto"), Some("https"));
    assert!(seen.get("forwarded").is_none());
}

// ============================ storage signing keys ============================

#[test]
fn storage_signing_key_fallback_per_env() {
    let jwt = "jwt-secret-for-storage-key-test-000000";
    for app_env in ["dev", "test"] {
        let config = Config {
            app_env: app_env.to_string(),
            jwt_secret: jwt.to_string(),
            storage_signing_secret: String::new(),
            ..Default::default()
        };
        assert_eq!(
            storage::storage_signing_keys(&config),
            vec![jwt.to_string()],
            "{app_env}: dev/test fall back to JWT_SECRET"
        );
    }

    for app_env in ["production", "staging"] {
        let config = Config {
            app_env: app_env.to_string(),
            jwt_secret: jwt.to_string(),
            storage_signing_secret: String::new(),
            ..Default::default()
        };
        let keys = storage::storage_signing_keys(&config);
        assert_eq!(keys.len(), 1, "{app_env}");
        assert_ne!(keys[0], jwt, "{app_env}: never the JWT secret");
        assert!(keys[0].len() >= 32, "{app_env}: random key");
        // Stable for the life of the process.
        assert_eq!(keys, storage::storage_signing_keys(&config), "{app_env}");
    }

    // A configured key always wins, previous key second.
    let config = Config {
        app_env: "production".to_string(),
        jwt_secret: jwt.to_string(),
        storage_signing_secret: "current-signing-key-0123456789abcdef".to_string(),
        storage_signing_secret_previous: "previous-signing-key-0123456789abcd".to_string(),
        ..Default::default()
    };
    assert_eq!(
        storage::storage_signing_keys(&config),
        vec![
            "current-signing-key-0123456789abcdef".to_string(),
            "previous-signing-key-0123456789abcd".to_string(),
        ]
    );
}

// ============================ Debug redaction ============================

#[tokio::test]
async fn config_debug_never_prints_secrets() {
    let marker = "zz-marker-do-not-log";
    let config = Config {
        jwt_secret: format!("{marker}-jwt"),
        encryption_key: format!("{marker}-enc"),
        encryption_keys: format!(r#"{{"1": "{marker}-map"}}"#),
        storage_signing_secret: format!("{marker}-sign"),
        storage_signing_secret_previous: format!("{marker}-prev"),
        turnstile_secret_key: format!("{marker}-turnstile"),
        s3_access_key: format!("{marker}-s3-access"),
        s3_secret_key: format!("{marker}-s3-secret"),
        resend_api_key: Some(format!("{marker}-resend")),
        smtp_password: format!("{marker}-smtp"),
        sms_api_key: Some(format!("{marker}-sms")),
        database_url: Some(format!("postgres://app:{marker}-db@db.internal:5432/app")),
        redis_url: format!("redis://default:{marker}-redis@redis.internal:6379/0"),
        ..test_config()
    };
    let printed = format!("{config:?}");
    assert!(!printed.contains(marker), "{printed}");
    assert!(printed.contains("<redacted>"), "{printed}");
    assert!(printed.contains("db.internal"), "{printed}");
    assert!(printed.contains("redis.internal"), "{printed}");

    let state = AppState::with_db(config, None);
    let printed = format!("{state:?}");
    assert!(!printed.contains(marker), "AppState: {printed}");
}
