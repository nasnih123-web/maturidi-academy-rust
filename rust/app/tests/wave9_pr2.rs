//! Wave 9 PR-2 tests: the CI gates' runtime side — real Redis and the
//! Postgres extensions the CI services provide (ADR-149).
//!
//! * Redis (gated on `REDIS_URL`): PING, SET/GET round-trip with unique
//!   keys, and the distributed `RateLimiter` against real Redis
//!   (allow → deny at the limit → `reset` → allow again), plus the
//!   fail-closed auth behaviour with a dead Redis in production and the
//!   memory fallback in dev. Skipped with a clear message when
//!   `REDIS_URL` is unset — but CI always sets it to the Redis service,
//!   so a skip there means the gate is miswired, not green.
//! * `/ready` against real and dead Redis (sqlite DB): `redis: "ok"`
//!   with a live server, `"unavailable"` with a dead one, 200 either
//!   way — Redis never fails readiness.
//! * Postgres extensions (PG smoke, gated on `WAVE2_PG_URL`):
//!   `CREATE EXTENSION vector` + `pg_trgm`, a `vector(3)` round-trip
//!   with cosine distance, and a `pg_trgm` similarity check. This is
//!   the same pair the Alembic migration e2b3c4d5f6a7 creates, so the
//!   smoke proves the extensions are installable on the test Postgres,
//!   not just named in a migration file.

use axum::{
    body::Body,
    extract::ConnectInfo,
    http::{Method, Request, StatusCode},
};
use maturidi_api_rs::{build_router, AppState, Config, Db, RateLimiter};
use serde_json::Value;
use std::net::SocketAddr;
use tower::ServiceExt;

fn redis_url() -> Option<String> {
    std::env::var("REDIS_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn test_config(redis_url: &str) -> Config {
    Config {
        app_env: "test".to_string(),
        // /ready probes config.database_url itself (lib.rs probe_db),
        // not the test pool — so the config must name a reachable DB,
        // the same in-memory sqlite URL the pool uses (wave9_pr1 does
        // the same for its /ready tests).
        database_url: Some("sqlite://:memory:".to_string()),
        redis_url: redis_url.to_string(),
        jwt_secret: "test-secret-wave9-pr2".to_string(),
        encryption_key: "test-encryption-key-wave9-pr2".to_string(),
        captcha_enabled: false,
        storage_dir: format!(
            "{}/wave9-pr2-storage-{}",
            std::env::temp_dir().display(),
            std::process::id()
        ),
        ..Default::default()
    }
}

async fn sqlite_env(redis_url: &str) -> AppState {
    let db = Db::connect("sqlite://:memory:")
        .await
        .expect("sqlite connect");
    maturidi_api_rs::init_test_schema(&db)
        .await
        .expect("test schema");
    AppState::with_db(test_config(redis_url), Some(db))
}

async fn call_ready(state: AppState) -> (StatusCode, Value) {
    let res = build_router(state)
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/ready")
                .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 43111))))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("oneshot");
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .expect("read body");
    let value: Value = serde_json::from_slice(&bytes).expect("ready body is JSON");
    (status, value)
}

async fn redis_conn(url: &str) -> redis::aio::MultiplexedConnection {
    let client = redis::Client::open(url).expect("redis client");
    client
        .get_multiplexed_async_connection()
        .await
        .expect("redis connect")
}

// ============================ Redis ============================

/// PING against the Redis `REDIS_URL` points at. Skipped when unset.
#[tokio::test]
async fn wave9_pr2_redis_ping() {
    let Some(url) = redis_url() else {
        eprintln!("wave9_pr2_redis_ping: REDIS_URL unset, skipping (CI must set it)");
        return;
    };
    let mut conn = redis_conn(&url).await;
    let pong: String = redis::cmd("PING")
        .query_async(&mut conn)
        .await
        .expect("PING");
    assert_eq!(pong, "PONG");
}

/// SET/GET round-trip (plus SETEX + TTL + DEL) on unique keys, so the
/// test is safe under parallel test binaries. Skipped when unset.
#[tokio::test]
async fn wave9_pr2_redis_set_get() {
    let Some(url) = redis_url() else {
        eprintln!("wave9_pr2_redis_set_get: REDIS_URL unset, skipping (CI must set it)");
        return;
    };
    let mut conn = redis_conn(&url).await;
    let key = format!("pr2:setget:{}", std::process::id());
    let val = format!("hello-{}", std::process::id());
    let ok: String = redis::cmd("SET")
        .arg(&key)
        .arg(&val)
        .query_async(&mut conn)
        .await
        .expect("SET");
    assert_eq!(ok, "OK");
    let got: Option<String> = redis::cmd("GET")
        .arg(&key)
        .query_async(&mut conn)
        .await
        .expect("GET");
    assert_eq!(got.as_deref(), Some(val.as_str()));
    let ok: String = redis::cmd("SETEX")
        .arg(format!("{key}:ex"))
        .arg(60)
        .arg(&val)
        .query_async(&mut conn)
        .await
        .expect("SETEX");
    assert_eq!(ok, "OK");
    let ttl: i64 = redis::cmd("TTL")
        .arg(format!("{key}:ex"))
        .query_async(&mut conn)
        .await
        .expect("TTL");
    assert!(
        ttl > 0 && ttl <= 60,
        "TTL must be within the 60 s window, got {ttl}"
    );
    let deleted: i64 = redis::cmd("DEL")
        .arg(&key)
        .arg(format!("{key}:ex"))
        .query_async(&mut conn)
        .await
        .expect("DEL");
    assert_eq!(deleted, 2);
    let gone: Option<String> = redis::cmd("GET")
        .arg(&key)
        .query_async(&mut conn)
        .await
        .expect("GET after DEL");
    assert!(gone.is_none());
}

/// The distributed `RateLimiter` against real Redis: two hits allowed at
/// limit 2, the third denied, `reset` clears the counter. Then the dead
/// Redis contract: auth endpoints fail closed in production, non-auth
/// falls back to the in-memory window in dev. Skipped when unset.
#[tokio::test]
async fn wave9_pr2_redis_rate_limiter() {
    let Some(url) = redis_url() else {
        eprintln!("wave9_pr2_redis_rate_limiter: REDIS_URL unset, skipping (CI must set it)");
        return;
    };
    let limiter = RateLimiter::new(url.clone());
    let key = format!("pr2-rl-{}", std::process::id());
    assert!(limiter.is_allowed(&key, 2, 60, false, "dev").await);
    assert!(limiter.is_allowed(&key, 2, 60, false, "dev").await);
    assert!(!limiter.is_allowed(&key, 2, 60, false, "dev").await);
    limiter.reset(&key).await;
    assert!(limiter.is_allowed(&key, 2, 60, false, "dev").await);

    let dead = RateLimiter::new("redis://127.0.0.1:6399/0".to_string());
    let dead_key = format!("pr2-rl-dead-{}", std::process::id());
    assert!(
        !dead.is_allowed(&dead_key, 5, 60, true, "production").await,
        "auth + production + dead Redis must fail closed"
    );
    assert!(
        dead.is_allowed(&dead_key, 5, 60, false, "dev").await,
        "non-auth + dev + dead Redis must fall back to memory"
    );
}

// ============================ /ready ============================

/// /ready reports `redis: "ok"` with a live Redis (sqlite DB, 200).
/// Skipped when `REDIS_URL` is unset.
#[tokio::test]
async fn wave9_pr2_ready_redis_ok() {
    let Some(url) = redis_url() else {
        eprintln!("wave9_pr2_ready_redis_ok: REDIS_URL unset, skipping (CI must set it)");
        return;
    };
    let state = sqlite_env(&url).await;
    let (status, body) = call_ready(state).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"].as_str(), Some("ready"));
    assert_eq!(body["db"].as_str(), Some("ok"));
    assert_eq!(body["redis"].as_str(), Some("ok"));
}

/// /ready reports `redis: "unavailable"` with a dead Redis — and is
/// still 200, because Redis never fails readiness. Always runs.
#[tokio::test]
async fn wave9_pr2_ready_redis_dead() {
    let state = sqlite_env("redis://127.0.0.1:6399/0").await;
    let (status, body) = call_ready(state).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"].as_str(), Some("ready"));
    assert_eq!(body["db"].as_str(), Some("ok"));
    assert_eq!(body["redis"].as_str(), Some("unavailable"));
}

// ============================ Postgres smoke ============================

/// The `vector` + `pg_trgm` extensions on Postgres: creatable, present,
/// and functional (vector cosine distance + trigram similarity). Gated
/// on `WAVE2_PG_URL`; the CI sequential step runs it against the
/// pgvector service image.
#[tokio::test]
async fn wave9_pr2_pg_smoke() {
    let Some(url) = std::env::var("WAVE2_PG_URL").ok().filter(|u| !u.is_empty()) else {
        eprintln!("wave9_pr2_pg_smoke: WAVE2_PG_URL unset, skipping");
        return;
    };
    let db = Db::connect(&url).await.expect("postgres connect");
    db.execute("CREATE EXTENSION IF NOT EXISTS vector", &[])
        .await
        .expect("CREATE EXTENSION vector");
    db.execute("CREATE EXTENSION IF NOT EXISTS pg_trgm", &[])
        .await
        .expect("CREATE EXTENSION pg_trgm");
    let row = db
        .fetch_one(
            "SELECT count(*) AS n FROM pg_extension WHERE extname IN ('vector', 'pg_trgm')",
            &[],
        )
        .await
        .expect("count extensions");
    assert_eq!(
        row.try_get::<i64, _>("n").expect("n"),
        2,
        "both vector and pg_trgm must be installed"
    );
    db.execute("DROP TABLE IF EXISTS pr2_vec_smoke", &[])
        .await
        .expect("drop leftover");
    db.execute(
        "CREATE TABLE pr2_vec_smoke (id integer PRIMARY KEY, e vector(3))",
        &[],
    )
    .await
    .expect("create vector table");
    db.execute("INSERT INTO pr2_vec_smoke VALUES (1, '[1,2,3]')", &[])
        .await
        .expect("insert vector");
    let row = db
        .fetch_one(
            "SELECT (e <=> '[1,2,3]'::vector)::float8 AS dist FROM pr2_vec_smoke WHERE id = 1",
            &[],
        )
        .await
        .expect("cosine distance");
    let dist = row.try_get::<f64, _>("dist").expect("dist");
    assert!(
        dist.abs() < 1e-9,
        "cosine distance of a vector to itself must be 0, got {dist}"
    );
    let row = db
        .fetch_one(
            "SELECT similarity('maturidi', 'maturidi')::float8 AS sim",
            &[],
        )
        .await
        .expect("trigram similarity");
    let sim = row.try_get::<f64, _>("sim").expect("sim");
    assert!(
        (sim - 1.0).abs() < 1e-9,
        "similarity of identical strings must be 1, got {sim}"
    );
    db.execute("DROP TABLE pr2_vec_smoke", &[])
        .await
        .expect("drop vector table");
}

/// ADR-188 — the ARQ bridge writes `arq:job:<id>` (pickle, 1-day TTL)
/// and `ZADD <queue> <ms> <id>` exactly as `ArqRedis.enqueue_job`.
/// Off by default: `JOB_BRIDGE` unset -> no write, `None`.
#[tokio::test]
async fn wave9_pr2_arq_bridge_enqueue() {
    let Some(url) = redis_url() else {
        eprintln!("wave9_pr2_arq_bridge_enqueue: REDIS_URL unset, skipping (CI must set it)");
        return;
    };
    let off = AppState::with_db(test_config(&url), None);
    assert!(
        maturidi_api_rs::jobs::enqueue(&off, "analytics", "noop", &[], &[])
            .await
            .is_none()
    );

    let mut cfg = test_config(&url);
    cfg.job_bridge = "arq".to_string();
    let on = AppState::with_db(cfg, None);
    // An unknown queue is refused, never written.
    assert!(
        maturidi_api_rs::jobs::enqueue(&on, "nope", "noop", &[], &[])
            .await
            .is_none()
    );
    let id = maturidi_api_rs::jobs::enqueue(
        &on,
        "analytics",
        "wave9_pr2_probe",
        &[maturidi_api_rs::jobs::ArqArg::Str("x".into())],
        &[],
    )
    .await
    .expect("enqueued");
    assert_eq!(id.len(), 32);
    let mut conn = redis_conn(&url).await;
    let key = format!("arq:job:{id}");
    let raw: Vec<u8> = redis::cmd("GET")
        .arg(&key)
        .query_async(&mut conn)
        .await
        .expect("GET");
    assert_eq!(&raw[..2], &[0x80, 0x02]);
    assert!(raw.windows(15).any(|w| w == b"wave9_pr2_probe"));
    let pttl: i64 = redis::cmd("PTTL")
        .arg(&key)
        .query_async(&mut conn)
        .await
        .expect("PTTL");
    assert!(pttl > 86_000_000 && pttl <= 86_400_000, "pttl {pttl}");
    let score: Option<f64> = redis::cmd("ZSCORE")
        .arg("analytics")
        .arg(&id)
        .query_async(&mut conn)
        .await
        .expect("ZSCORE");
    assert!(score.unwrap_or(0.0) > 1.7e12);
    let _: () = redis::cmd("ZREM")
        .arg("analytics")
        .arg(&id)
        .query_async(&mut conn)
        .await
        .expect("ZREM");
    let _: () = redis::cmd("DEL")
        .arg(&key)
        .query_async(&mut conn)
        .await
        .expect("DEL");
}

/// ADR-192: the Rust ARQ consumer (`maturidi-api-rs worker telegram`)
/// picks a bridge-enqueued `telegram_publish_message` job off the real
/// Redis queue, runs `send_pending`, stores an arq result pickle and
/// clears the job keys; an unknown function finishes as failed.
#[tokio::test]
async fn wave9_pr2_rust_worker_consumes_telegram_queue() {
    use maturidi_api_rs::arq_worker::{self, default_registry};
    use maturidi_api_rs::pickle::{self, Pv};
    use maturidi_api_rs::jobs::{enqueue, ArqArg};
    use maturidi_api_rs::IntoArg;
    let Some(url) = redis_url() else {
        eprintln!("wave9_pr2_rust_worker_consumes_telegram_queue: REDIS_URL unset, skipping");
        return;
    };
    let db = Db::connect("sqlite://:memory:").await.expect("sqlite");
    maturidi_api_rs::init_test_schema(&db)
        .await
        .expect("schema");
    let mut cfg = test_config(&url);
    cfg.job_bridge = "arq".to_string();
    let state = AppState::with_db(cfg, Some(db.clone()));
    let published_id = uuid::Uuid::new_v4();
    db.execute(
        "INSERT INTO telegram_published (id, source_content_type, source_content_id, \
         distribution_target, idempotency_key, status, retry_count, created_at) \
         VALUES (?, 'religious_place', ?, '@w', ?, 'pending', 0, ?)",
        &[
            published_id.into_arg(),
            uuid::Uuid::new_v4().to_string().into_arg(),
            format!("wave9-pr2-{published_id}").into_arg(),
            chrono::Utc::now().into_arg(),
        ],
    )
    .await
    .expect("insert");
    let job_id = enqueue(
        &state,
        "telegram",
        "telegram_publish_message",
        &[],
        &[("published_id", ArqArg::Str(published_id.to_string()))],
    )
    .await
    .expect("enqueued");
    let bogus_id = enqueue(&state, "telegram", "no_such_function", &[], &[])
        .await
        .expect("enqueued");

    let mut conn = redis_conn(&url).await;
    let probe_url = url.clone();
    let (probe_job, probe_bogus) = (job_id.clone(), bogus_id.clone());
    let shutdown = async move {
        let mut c = redis_conn(&probe_url).await;
        for _ in 0..200 {
            let a: bool = redis::cmd("EXISTS")
                .arg(format!("arq:result:{probe_job}"))
                .query_async(&mut c)
                .await
                .unwrap_or(false);
            let b: bool = redis::cmd("EXISTS")
                .arg(format!("arq:result:{probe_bogus}"))
                .query_async(&mut c)
                .await
                .unwrap_or(false);
            if a && b {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    };
    let code = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        arq_worker::run_until(state.clone(), "telegram", default_registry(), shutdown),
    )
    .await
    .expect("worker finished");
    assert_eq!(code, 0);

    // send_pending ran: unknown content → failed / content not found.
    let row = db
        .fetch_one(
            "SELECT status, error FROM telegram_published WHERE id = ?",
            &[published_id.into_arg()],
        )
        .await
        .unwrap();
    assert_eq!(row.try_get::<String, _>("status").unwrap(), "failed");
    assert_eq!(
        row.try_get::<Option<String>, _>("error")
            .unwrap()
            .as_deref(),
        Some("content not found")
    );
    let raw: Vec<u8> = redis::cmd("GET")
        .arg(format!("arq:result:{job_id}"))
        .query_async(&mut conn)
        .await
        .expect("result");
    let result = pickle::loads(&raw).expect("result pickle");
    assert!(matches!(result.get("s"), Some(Pv::Bool(true))), "{result:?}");
    assert_eq!(
        result.get("f").and_then(Pv::as_str),
        Some("telegram_publish_message")
    );
    assert_eq!(result.get("q").and_then(Pv::as_str), Some("telegram"));
    assert_eq!(
        result
            .get("r")
            .and_then(|r| r.get("status"))
            .and_then(Pv::as_str),
        Some("failed")
    );
    assert_eq!(result.get("t").and_then(Pv::as_i64), Some(1));
    for key in [
        format!("arq:job:{job_id}"),
        format!("arq:in-progress:{job_id}"),
        format!("arq:retry:{job_id}"),
    ] {
        let exists: bool = redis::cmd("EXISTS")
            .arg(&key)
            .query_async(&mut conn)
            .await
            .unwrap();
        assert!(!exists, "{key} cleared");
    }
    let score: Option<f64> = redis::cmd("ZSCORE")
        .arg("telegram")
        .arg(&job_id)
        .query_async(&mut conn)
        .await
        .unwrap();
    assert!(score.is_none());
    // The unknown function finished as a failed result.
    let raw: Vec<u8> = redis::cmd("GET")
        .arg(format!("arq:result:{bogus_id}"))
        .query_async(&mut conn)
        .await
        .expect("bogus result");
    assert_eq!(&raw[..2], &[0x80, 0x02]);
    assert!(raw.windows(9).any(|w| w == b"not found"));
}
