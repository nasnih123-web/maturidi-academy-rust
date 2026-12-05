//! P2 background runtime (ADR-190): the Rust domain-event dispatcher,
//! the arq-compatible notifications/analytics consumer + crons, the
//! persisted widget usage counters and the maintenance loops.
//!
//! * SQLite (always): claim / backoff / dead-letter, the byte-identical
//!   PUBLISH payload (checked against live CPython `json.dumps` when
//!   `python3` is on PATH), the three crons, ws_tickets cleanup, hifz
//!   retention, the in-process usage counter + flush.
//! * Redis (gated on `REDIS_URL`, CI job `redis`): a real PUBLISH on
//!   `maturidi:events`, the arq consumer finishing a cron job and
//!   dead-lettering a Python-pickled job for an unknown function, cron
//!   enqueue with the unique job id, the Redis usage counter keys.
//! * Postgres (`pg_smoke`, gated on `WAVE2_PG_URL`): concurrent
//!   `FOR UPDATE SKIP LOCKED` claims never hand one event to two
//!   dispatchers; one `pg_try_advisory_lock` leader.

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use maturidi_api_rs::arq_worker::{self, CronFn, CronSpec, JobCtx, QueueSpec, QueueWorker};
use maturidi_api_rs::dispatcher::{self, Bus};
use maturidi_api_rs::pickle::{self, Pv};
use maturidi_api_rs::{crons, maintenance, pyjson, usage_counter};
use maturidi_api_rs::{Config, Db, IntoArg};
use serde_json::json;
use uuid::Uuid;

fn test_config() -> Config {
    Config {
        app_env: "test".to_string(),
        database_url: Some("sqlite://:memory:".to_string()),
        jwt_secret: "test-secret-p2-runtime".to_string(),
        encryption_key: "test-encryption-key-p2-runtime".to_string(),
        captcha_enabled: false,
        ..Default::default()
    }
}

async fn sqlite() -> Db {
    let db = Db::connect("sqlite://:memory:").await.expect("sqlite");
    maturidi_api_rs::init_test_schema(&db)
        .await
        .expect("schema");
    db
}

async fn insert_event(db: &Db, payload_text: &str, created_at: DateTime<Utc>) -> Uuid {
    let id = Uuid::new_v4();
    db.execute(
        "INSERT INTO domain_events (event_id, aggregate_type, aggregate_id, event_type, payload, \
         schema_version, source_client, created_at, retry_count) VALUES (?, 'task', 't-1', 'task.created', ?, 1, 'api', ?, 0)",
        &[id.into_arg(), payload_text.into_arg(), created_at.into_arg()],
    )
    .await
    .expect("insert event");
    id
}

async fn event_state(db: &Db, id: Uuid) -> (i64, bool, bool, bool) {
    let row = db
        .fetch_one(
            "SELECT retry_count, processed_at, failed_at, claimed_at FROM domain_events WHERE event_id = ?",
            &[id.into_arg()],
        )
        .await
        .expect("row");
    let retry: i64 = row.try_get("retry_count").unwrap();
    let processed: Option<DateTime<Utc>> = row.try_get("processed_at").unwrap();
    let failed: Option<DateTime<Utc>> = row.try_get("failed_at").unwrap();
    let claimed: Option<DateTime<Utc>> = row.try_get("claimed_at").unwrap();
    (
        retry,
        processed.is_some(),
        failed.is_some(),
        claimed.is_some(),
    )
}

/// Live CPython check: `json.dumps(json.loads(s), ensure_ascii=False)`.
fn cpython_dumps(s: &str) -> Option<String> {
    let out = std::process::Command::new("python3")
        .arg("-c")
        .arg("import json,sys; sys.stdout.write(json.dumps(json.loads(sys.stdin.read()), ensure_ascii=False))")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .ok()
        .and_then(|mut child| {
            use std::io::Write;
            child.stdin.take()?.write_all(s.as_bytes()).ok()?;
            child.wait_with_output().ok()
        })?;
    out.status
        .success()
        .then(|| String::from_utf8(out.stdout).ok())
        .flatten()
}

const TRICKY: &[&str] = &[
    r#"{"title": {"fa": "سلام", "en": "hi"}, "n": 1.0, "e": 1e20, "s": 1e-7, "big": 123456789012345678901234567890}"#,
    r#"{"z":1,"a":[true,false,null,-0,0.5,100,"\u0001\t\"\\/"],"dup":1,"dup":2}"#,
    r#"{"emoji": "\ud83d\ude00", "ls": "\u2028", "neg": -1.5E+300, "pi": 3.141592653589793}"#,
    "[]",
    "{}",
];

#[test]
fn p2_pyjson_matches_live_cpython() {
    let mut checked = 0;
    for s in TRICKY {
        let ours = pyjson::dumps(&pyjson::loads(s).expect("parse"));
        if let Some(theirs) = cpython_dumps(s) {
            assert_eq!(ours, theirs, "json.dumps mismatch for {s}");
            checked += 1;
        }
    }
    if checked == 0 {
        eprintln!("p2_pyjson_matches_live_cpython: python3 not available, live check skipped");
    }
}

#[tokio::test]
async fn p2_dispatch_publishes_python_bytes_and_marks_processed() {
    let db = sqlite().await;
    let created = Utc::now() - chrono::Duration::seconds(5);
    let id = insert_event(&db, TRICKY[0], created).await;
    let bus = Bus::memory();
    let n = dispatcher::dispatch_once(&db, &bus, "test-worker")
        .await
        .expect("dispatch");
    assert_eq!(n, 1);
    let published = bus.published();
    assert_eq!(published.len(), 1);
    let payload = pyjson::dumps(&pyjson::loads(TRICKY[0]).unwrap());
    let expected = format!(
        "{{\"event_id\": \"{id}\", \"event_type\": \"task.created\", \"aggregate_type\": \"task\", \
         \"aggregate_id\": \"t-1\", \"payload\": {payload}, \"schema_version\": 1, \"source_client\": \"api\", \
         \"created_at\": \"{}\"}}",
        dispatcher::py_isoformat(&created)
    );
    assert_eq!(published[0], expected);
    if let Some(py) = cpython_dumps(&expected) {
        assert_eq!(
            published[0], py,
            "whole message must survive a CPython round trip unchanged"
        );
    }
    let (retry, processed, failed, claimed) = event_state(&db, id).await;
    assert_eq!((retry, processed, failed, claimed), (0, true, false, false));
    // Processed events are never claimed again.
    assert_eq!(
        dispatcher::dispatch_once(&db, &bus, "test-worker")
            .await
            .unwrap(),
        0
    );
    assert_eq!(bus.published().len(), 1);
}

#[tokio::test]
async fn p2_publish_failure_backs_off_then_dead_letters() {
    let db = sqlite().await;
    let id = insert_event(&db, "{}", Utc::now() - chrono::Duration::hours(1)).await;
    let failing = Bus::Failing;
    assert_eq!(
        dispatcher::dispatch_once(&db, &failing, "w").await.unwrap(),
        0
    );
    assert_eq!(event_state(&db, id).await, (1, false, false, false));
    // Retry 1 is due 2 s after last_attempt_at, not after created_at
    // (Pass 4 / C1): an immediate second cycle only releases the claim.
    assert_eq!(
        dispatcher::dispatch_once(&db, &failing, "w").await.unwrap(),
        0
    );
    assert_eq!(event_state(&db, id).await, (1, false, false, false));
    // Walk the remaining attempts by moving last_attempt_at into the past.
    for expected_retry in 2..=5 {
        db.execute(
            "UPDATE domain_events SET last_attempt_at = ? WHERE event_id = ?",
            &[
                (Utc::now() - chrono::Duration::seconds(400)).into_arg(),
                id.into_arg(),
            ],
        )
        .await
        .unwrap();
        dispatcher::dispatch_once(&db, &failing, "w").await.unwrap();
        let (retry, processed, failed, claimed) = event_state(&db, id).await;
        assert_eq!(retry, expected_retry);
        assert!(!processed && !claimed);
        assert_eq!(
            failed,
            expected_retry >= dispatcher::MAX_RETRIES,
            "dead-letter exactly at 5"
        );
    }
    // A dead-lettered event is never claimed again, even by a healthy bus.
    let ok = Bus::memory();
    assert_eq!(dispatcher::dispatch_once(&db, &ok, "w").await.unwrap(), 0);
    assert!(ok.published().is_empty());
}

#[tokio::test]
async fn p2_claims_are_exclusive_until_the_ttl() {
    let db = sqlite().await;
    let now = Utc::now();
    for _ in 0..3 {
        insert_event(&db, "{}", now - chrono::Duration::seconds(1)).await;
    }
    let a = dispatcher::claim_batch(&db, "A", now).await;
    assert_eq!(a.len(), 3);
    assert!(
        dispatcher::claim_batch(&db, "B", now).await.is_empty(),
        "fresh claims are exclusive"
    );
    // A dead dispatcher's claim expires after CLAIM_TTL_SECONDS.
    let later = now + chrono::Duration::seconds(dispatcher::CLAIM_TTL_SECONDS + 1);
    assert_eq!(dispatcher::claim_batch(&db, "B", later).await.len(), 3);
}

#[tokio::test]
async fn p2_dev_without_redis_gets_memory_bus_other_envs_refuse() {
    let dead = "redis://127.0.0.1:1/0";
    assert!(matches!(
        dispatcher::create_event_bus("dev", dead).await,
        Ok(Bus::Memory(_))
    ));
    assert!(dispatcher::create_event_bus("production", dead)
        .await
        .is_err());
    assert!(dispatcher::create_event_bus("staging", dead).await.is_err());
}

#[tokio::test]
async fn p2_islamic_calendar_cycle_publishes_and_activates_theme() {
    let db = sqlite().await;
    let config = test_config();
    let today = Utc::now().date_naive();
    let (month, day) = crons::hijri_for(today);
    let theme = Uuid::new_v4();
    let auto = Uuid::new_v4();
    let waiting = Uuid::new_v4();
    let now = Utc::now();
    for (id, needs_confirmation) in [(auto, false), (waiting, true)] {
        db.execute(
            "INSERT INTO islamic_events (id, name, hijri_month, hijri_day, recurring, theme_id, auto_publish, \
             needs_admin_confirmation, created_at, updated_at, workflow_status, version) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'draft', 1)",
            &[
                id.into_arg(),
                json!({"fa": "مناسبت"}).into_arg(),
                (month as i64).into_arg(),
                (day as i64).into_arg(),
                true.into_arg(),
                theme.into_arg(),
                true.into_arg(),
                needs_confirmation.into_arg(),
                now.into_arg(),
                now.into_arg(),
            ],
        )
        .await
        .expect("insert islamic event");
    }
    let out = crons::run_islamic_calendar_cycle(&db, &config, None)
        .await
        .expect("cycle");
    assert_eq!(out["published"], json!([auto.to_string()]));
    assert_eq!(out["theme"]["action"], "activated");
    assert_eq!(out["theme"]["event_id"], auto.to_string());
    assert_eq!(out["hijri"], json!({"month": month, "day": day}));
    let row = db
        .fetch_one(
            "SELECT workflow_status, version, distribution FROM islamic_events WHERE id = ?",
            &[auto.into_arg()],
        )
        .await
        .unwrap();
    assert_eq!(
        row.try_get::<String, _>("workflow_status").unwrap(),
        "published"
    );
    assert_eq!(row.try_get::<i64, _>("version").unwrap(), 2);
    let waiting_status: String = db
        .fetch_one(
            "SELECT workflow_status FROM islamic_events WHERE id = ?",
            &[waiting.into_arg()],
        )
        .await
        .unwrap()
        .try_get("workflow_status")
        .unwrap();
    assert_eq!(
        waiting_status, "draft",
        "needs_admin_confirmation waits for an admin"
    );
    let events = db
        .fetch_all(
            "SELECT event_type, source_client FROM domain_events WHERE aggregate_type = 'islamic_event' ORDER BY created_at",
            &[],
        )
        .await
        .unwrap();
    let kinds: Vec<(String, String)> = events
        .iter()
        .map(|r| {
            (
                r.try_get("event_type").unwrap(),
                r.try_get("source_client").unwrap(),
            )
        })
        .collect();
    assert_eq!(
        kinds,
        vec![
            (
                "islamic_event.auto_published".to_string(),
                "cron".to_string()
            ),
            (
                "islamic_event.theme_activated".to_string(),
                "cron".to_string()
            ),
        ]
    );
    // Idempotent: a second run the same day changes nothing.
    let again = crons::run_islamic_calendar_cycle(&db, &config, None)
        .await
        .unwrap();
    assert_eq!(again["published"], json!([]));
    assert_eq!(again["theme"]["action"], "unchanged");
}

#[tokio::test]
async fn p2_task_due_soon_cron_returns_the_python_dict() {
    let db = sqlite().await;
    let out = crons::run_task_due_soon(&db, &test_config())
        .await
        .expect("due soon");
    assert_eq!(out, json!({"scanned": 0, "notified": 0}));
}

#[tokio::test]
async fn p2_build_status_sync_against_a_mock_github() {
    use axum::{extract::Path, routing::get, Json, Router};
    let app = Router::new()
        .route(
            "/repos/{owner}/{repo}/actions/runs/{id}",
            get(|Path((_o, _r, id)): Path<(String, String, String)>| async move {
                Json(json!({"id": id.parse::<i64>().unwrap(), "status": "completed", "conclusion": "success",
                            "html_url": format!("https://github.example/run/{id}")}))
            }),
        )
        .route(
            "/repos/{owner}/{repo}/actions/runs/{id}/artifacts",
            get(|| async { Json(json!({"artifacts": [{"name": "app-release"}]})) }),
        )
        .route(
            "/repos/{owner}/{repo}/actions/workflows/{wf}/runs",
            get(|| async {
                Json(json!({"workflow_runs": [
                    {"id": 900, "status": "in_progress", "html_url": "https://github.example/run/900",
                     "created_at": "2099-01-01T00:00:30Z"}
                ]}))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let db = sqlite().await;
    let client = reqwest::Client::new();
    // Unconfigured provider: nothing is touched.
    std::env::remove_var("GITHUB_DISPATCH_TOKEN");
    let out = crons::sync_build_requests(&db, &client, &base)
        .await
        .unwrap();
    assert_eq!(
        out,
        json!({"provider_configured": false, "checked": 0, "updated": 0})
    );
    std::env::set_var("GITHUB_DISPATCH_TOKEN", "test-token-not-real");
    std::env::set_var("GITHUB_REPO", "owner/repo");
    let with_run = Uuid::new_v4();
    let to_match = Uuid::new_v4();
    let dispatched: DateTime<Utc> = "2099-01-01T00:00:00Z".parse().unwrap();
    for (id, run_id) in [(with_run, Some("77")), (to_match, None)] {
        db.execute(
            "INSERT INTO build_requests (id, platform, status, branding, provider, provider_run_id, dispatched_at, created_at) \
             VALUES (?, 'android', 'queued', '{}', 'github_actions', ?, ?, ?)",
            &[id.into_arg(), run_id.map(str::to_string).into_arg(), dispatched.into_arg(), Utc::now().into_arg()],
        )
        .await
        .unwrap();
    }
    let out = crons::sync_build_requests(&db, &client, &base)
        .await
        .unwrap();
    assert_eq!(
        out,
        json!({"provider_configured": true, "checked": 2, "updated": 2})
    );
    let row = db
        .fetch_one(
            "SELECT status, provider_run_url, artifact_name, finished_at FROM build_requests WHERE id = ?",
            &[with_run.into_arg()],
        )
        .await
        .unwrap();
    assert_eq!(row.try_get::<String, _>("status").unwrap(), "completed");
    assert_eq!(
        row.try_get::<String, _>("artifact_name").unwrap(),
        "app-release"
    );
    assert!(row
        .try_get::<Option<DateTime<Utc>>, _>("finished_at")
        .unwrap()
        .is_some());
    let row = db
        .fetch_one(
            "SELECT status, provider_run_id FROM build_requests WHERE id = ?",
            &[to_match.into_arg()],
        )
        .await
        .unwrap();
    assert_eq!(row.try_get::<String, _>("status").unwrap(), "running");
    assert_eq!(row.try_get::<String, _>("provider_run_id").unwrap(), "900");
    std::env::remove_var("GITHUB_DISPATCH_TOKEN");
    std::env::remove_var("GITHUB_REPO");
}

#[tokio::test]
async fn p2_ws_ticket_cleanup_keeps_live_and_fresh_tickets() {
    let db = sqlite().await;
    let now = Utc::now();
    let rows = [
        ("expired", now - chrono::Duration::minutes(1), None),
        ("live", now + chrono::Duration::minutes(5), None),
        (
            "used-fresh",
            now + chrono::Duration::minutes(5),
            Some(now - chrono::Duration::minutes(10)),
        ),
        (
            "used-old",
            now + chrono::Duration::hours(5),
            Some(now - chrono::Duration::hours(2)),
        ),
    ];
    for (hash, expires, used) in rows {
        db.execute(
            "INSERT INTO ws_tickets (id, user_id, ticket_hash, expires_at, used_at, created_at) VALUES (?, ?, ?, ?, ?, ?)",
            &[
                Uuid::new_v4().into_arg(),
                Uuid::new_v4().into_arg(),
                hash.into_arg(),
                expires.into_arg(),
                used.into_arg(),
                now.into_arg(),
            ],
        )
        .await
        .unwrap();
    }
    assert_eq!(
        maintenance::purge_expired_ws_tickets(&db, now)
            .await
            .unwrap(),
        2
    );
    let left: HashSet<String> = db
        .fetch_all("SELECT ticket_hash FROM ws_tickets", &[])
        .await
        .unwrap()
        .iter()
        .map(|r| r.try_get("ticket_hash").unwrap())
        .collect();
    assert_eq!(
        left,
        HashSet::from(["live".to_string(), "used-fresh".to_string()])
    );
}

#[tokio::test]
async fn p2_hifz_retention_defaults_off_dry_run_then_purge() {
    let db = sqlite().await;
    let config = test_config();
    let policy = maintenance::get_retention_policy(&db, &config)
        .await
        .unwrap();
    assert!(
        policy.values().all(Option::is_none),
        "every key defaults to null (no deletion)"
    );
    let now = Utc::now();
    let old = now - chrono::Duration::days(40);
    let user = Uuid::new_v4();
    let done = Uuid::new_v4();
    let active = Uuid::new_v4();
    for (id, status) in [(done, "completed"), (active, "in_progress")] {
        db.execute(
            "INSERT INTO hifz_attempts (id, user_id, surah, status, engine, extra_words, created_at, updated_at, completed_at) \
             VALUES (?, ?, 1, ?, 'test', '[]', ?, ?, ?)",
            &[id.into_arg(), user.into_arg(), status.into_arg(), old.into_arg(), old.into_arg(), old.into_arg()],
        )
        .await
        .unwrap();
    }
    db.execute(
        "INSERT INTO hifz_mistakes (id, attempt_id, user_id, surah, ayah, mistake_type, expected_text, created_at) \
         VALUES (?, ?, ?, 1, 1, 'wrong', 'x', ?)",
        &[Uuid::new_v4().into_arg(), done.into_arg(), user.into_arg(), old.into_arg()],
    )
    .await
    .unwrap();
    let mut policy: BTreeMap<String, Option<i64>> = policy;
    policy.insert("quran.hifz_retention.attempts_days".to_string(), Some(30));
    let dry = maintenance::purge_expired_hifz_data(&db, &policy, true, now)
        .await
        .unwrap();
    let get = |c: &maintenance::RetentionCounts, k: &str| {
        c.iter().find(|(n, _)| *n == k).map(|(_, v)| *v).unwrap()
    };
    assert_eq!(get(&dry, "hifz_attempts"), 1);
    assert_eq!(get(&dry, "hifz_mistakes"), 1);
    let n: i64 = db
        .fetch_one("SELECT count(*) AS n FROM hifz_attempts", &[])
        .await
        .unwrap()
        .try_get("n")
        .unwrap();
    assert_eq!(n, 2, "dry run deletes nothing");
    let real = maintenance::purge_expired_hifz_data(&db, &policy, false, now)
        .await
        .unwrap();
    assert_eq!(real, dry);
    let left: Vec<Uuid> = db
        .fetch_all("SELECT id FROM hifz_attempts", &[])
        .await
        .unwrap()
        .iter()
        .map(|r| r.try_get("id").unwrap())
        .collect();
    assert_eq!(left, vec![active], "an in-progress attempt is never purged");
}

async fn seed_key(db: &Db, key_hash: &str, period: &str, used: i64) {
    db.execute(
        "INSERT INTO api_keys (id, key_hash, key_prefix, name, scopes, used_this_month, quota_period, created_at) \
         VALUES (?, ?, 'mk_test', 'test', '[]', ?, ?, ?)",
        &[Uuid::new_v4().into_arg(), key_hash.into_arg(), used.into_arg(), period.into_arg(), Utc::now().into_arg()],
    )
    .await
    .unwrap();
}

async fn key_usage(db: &Db, key_hash: &str) -> (String, i64, bool) {
    let row = db
        .fetch_one(
            "SELECT quota_period, used_this_month, last_used_at FROM api_keys WHERE key_hash = ?",
            &[key_hash.into_arg()],
        )
        .await
        .unwrap();
    let last: Option<DateTime<Utc>> = row.try_get("last_used_at").unwrap();
    (
        row.try_get("quota_period").unwrap(),
        row.try_get("used_this_month").unwrap(),
        last.is_some(),
    )
}

#[tokio::test]
async fn p2_inprocess_usage_counter_flushes_deltas() {
    let db = sqlite().await;
    seed_key(&db, "kh-inproc", "2026-12", 10).await;
    seed_key(&db, "kh-rollover", "2026-11", 99).await;
    let counter = usage_counter::UsageCounter::new("redis://127.0.0.1:1/0".to_string());
    assert_eq!(counter.hit("kh-inproc", "2026-12", 10).await, 11);
    assert_eq!(counter.hit("kh-inproc", "2026-12", 10).await, 12);
    assert_eq!(counter.hit("kh-inproc", "2026-12", 10).await, 13);
    counter.refund("kh-inproc", "2026-12").await;
    assert_eq!(counter.hit("kh-rollover", "2026-12", 0).await, 1);
    assert_eq!(counter.flush(&db).await.unwrap(), 2);
    assert_eq!(
        key_usage(&db, "kh-inproc").await,
        ("2026-12".to_string(), 12, true)
    );
    assert_eq!(
        key_usage(&db, "kh-rollover").await,
        ("2026-12".to_string(), 1, true)
    );
    // Drained: a second flush writes nothing.
    assert_eq!(counter.flush(&db).await.unwrap(), 0);
}

#[test]
fn p2_cron_registry_matches_the_original() {
    let specs = arq_worker::cron_specs();
    let names: Vec<(&str, &str)> = specs.iter().map(|c| (c.name, c.queue)).collect();
    assert_eq!(
        names,
        vec![
            ("islamic-calendar-daily", "notifications"),
            ("task-due-soon", "notifications"),
            ("build-status-sync", "analytics"),
        ]
    );
}

// --- Redis (REDIS_URL) --------------------------------------------------------

fn redis_url() -> Option<String> {
    std::env::var("REDIS_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn unique(prefix: &str) -> String {
    format!(
        "{prefix}-{}-{}",
        std::process::id(),
        Uuid::new_v4().simple()
    )
}

#[tokio::test]
async fn p2_redis_publish_reaches_a_subscriber_byte_identical() {
    let Some(url) = redis_url() else {
        eprintln!("p2_redis_publish_reaches_a_subscriber_byte_identical: REDIS_URL unset, skipping (CI must set it)");
        return;
    };
    use futures_util::StreamExt;
    let client = redis::Client::open(url.as_str()).unwrap();
    let mut pubsub = client.get_async_pubsub().await.expect("pubsub");
    pubsub.subscribe(dispatcher::BUS_CHANNEL).await.unwrap();
    let db = sqlite().await;
    let created = Utc::now() - chrono::Duration::seconds(3);
    insert_event(&db, TRICKY[2], created).await;
    let bus = dispatcher::create_event_bus("production", &url)
        .await
        .expect("redis bus");
    assert!(matches!(bus, Bus::Redis(_)));
    assert_eq!(
        dispatcher::dispatch_once(&db, &bus, "redis-test")
            .await
            .unwrap(),
        1
    );
    let mut stream = pubsub.on_message();
    let msg = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("message within 5 s")
        .expect("message");
    let got: Vec<u8> = msg.get_payload_bytes().to_vec();
    let text = String::from_utf8(got).unwrap();
    assert!(text.starts_with("{\"event_id\": \""));
    assert!(text.contains(&format!(
        "\"payload\": {}",
        pyjson::dumps(&pyjson::loads(TRICKY[2]).unwrap())
    )));
    if let Some(py) = cpython_dumps(&text) {
        assert_eq!(text, py);
    }
}

async fn redis_conn(url: &str) -> redis::aio::ConnectionManager {
    dispatcher::redis_manager(url, Duration::from_secs(2))
        .await
        .expect("redis")
}

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

async fn wait_gone(conn: &mut redis::aio::ConnectionManager, queue: &str, id: &str) {
    for _ in 0..100 {
        let score: Option<f64> = redis::cmd("ZSCORE")
            .arg(queue)
            .arg(id)
            .query_async(conn)
            .await
            .unwrap();
        if score.is_none() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("job {id} still queued after 10 s");
}

#[tokio::test]
async fn p2_redis_arq_consumer_runs_crons_and_fails_unknown_jobs() {
    let Some(url) = redis_url() else {
        eprintln!("p2_redis_arq_consumer_runs_crons_and_fails_unknown_jobs: REDIS_URL unset, skipping (CI must set it)");
        return;
    };
    let queue = leak(unique("p2q"));
    let cron_name = leak(unique("p2cron"));
    let mut conn = redis_conn(&url).await;
    let db = sqlite().await;
    let ctx = JobCtx {
        db: db.clone(),
        config: test_config(),
        http: reqwest::Client::new(),
        github_api_base: "http://127.0.0.1:1".to_string(),
    };
    // Consumer half first, as a follower (no cron scheduling in its heartbeats).
    let follower = Arc::new(AtomicBool::new(false));
    let spec = QueueSpec {
        name: queue,
        max_jobs: 2,
        max_tries: 5,
        job_timeout_s: 30,
    };
    let cron = CronSpec {
        name: cron_name,
        queue,
        func: CronFn::TaskDueSoon,
        hour: None,
        minute: None,
    };
    let mut worker = QueueWorker::with_functions(
        spec,
        conn.clone(),
        ctx.clone(),
        follower,
        vec![cron.clone()],
    );

    // 1) a cron job, enqueued exactly like arq's run_cron (unique id).
    let job_id = format!("{cron_name}:1");
    assert!(
        arq_worker::enqueue_unique(&mut conn, queue, cron_name, &job_id, None)
            .await
            .unwrap()
    );
    assert!(
        !arq_worker::enqueue_unique(&mut conn, queue, cron_name, &job_id, None)
            .await
            .unwrap(),
        "same _job_id is refused"
    );
    worker.poll_iteration().await.unwrap();
    wait_gone(&mut conn, queue, &job_id).await;
    let job_exists: bool = redis::cmd("EXISTS")
        .arg(format!("arq:job:{job_id}"))
        .query_async(&mut conn)
        .await
        .unwrap();
    assert!(!job_exists);
    let pttl: i64 = redis::cmd("PTTL")
        .arg(format!("arq:in-progress:{job_id}"))
        .query_async(&mut conn)
        .await
        .unwrap();
    assert!(
        pttl > 0 && pttl <= 60_000,
        "cron keeps in-progress for 60 s, got {pttl}"
    );
    let result_exists: bool = redis::cmd("EXISTS")
        .arg(format!("arq:result:{job_id}"))
        .query_async(&mut conn)
        .await
        .unwrap();
    assert!(!result_exists, "crons keep no result (keep_result=0)");
    let health: String = redis::cmd("GET")
        .arg(format!("{queue}:health-check"))
        .query_async(&mut conn)
        .await
        .unwrap();
    assert!(
        health.contains("j_complete=") && health.contains("queued="),
        "{health}"
    );

    // 2) a job written by CPython (protocol 4) for a function this queue lacks.
    let bad_id = unique("p2bad");
    let python_job: &[u8] = b"\x80\x04\x956\x00\x00\x00\x00\x00\x00\x00}\x94(\x8c\x01t\x94N\x8c\x01f\x94\x8c\x0dtask-due-soon\x94\x8c\x01a\x94)\x8c\x01k\x94}\x94\x8c\x02et\x94\x8a\x06{\x98\xa8\xe6\x9a\x01u.";
    let _: () = redis::cmd("PSETEX")
        .arg(format!("arq:job:{bad_id}"))
        .arg(60_000)
        .arg(python_job)
        .query_async(&mut conn)
        .await
        .unwrap();
    let _: () = redis::cmd("ZADD")
        .arg(queue)
        .arg(arq_worker::timestamp_ms())
        .arg(&bad_id)
        .query_async(&mut conn)
        .await
        .unwrap();
    worker.poll_iteration().await.unwrap();
    wait_gone(&mut conn, queue, &bad_id).await;
    let raw: Vec<u8> = redis::cmd("GET")
        .arg(format!("arq:result:{bad_id}"))
        .query_async(&mut conn)
        .await
        .unwrap();
    let result = pickle::loads(&raw).expect("result pickle");
    assert_eq!(result.get("s"), Some(&Pv::Bool(false)));
    assert_eq!(result.get("f").and_then(Pv::as_str), Some("task-due-soon"));
    assert_eq!(
        result.get("r"),
        Some(&Pv::Instance {
            module: "arq.jobs".into(),
            name: "JobExecutionFailed".into(),
            args: vec![Pv::str("function 'task-due-soon' not found")],
        })
    );

    // 3) the scheduler (a fresh leader on its own queue): the first
    // heartbeat only computes next_run, the next one inside the window
    // enqueues "<name>:<unix_ms(next_run)>".
    let queue = leak(unique("p2sched"));
    let cron = CronSpec { queue, ..cron };
    let leader = Arc::new(AtomicBool::new(true));
    let spec = QueueSpec {
        name: queue,
        ..spec
    };
    let mut worker =
        QueueWorker::with_functions(spec, conn.clone(), ctx, leader.clone(), vec![cron.clone()]);
    let t0 = Utc::now().naive_utc();
    worker
        .run_cron(t0, Duration::from_millis(500), 2)
        .await
        .unwrap();
    let next = arq_worker::next_cron(t0, &cron);
    worker
        .run_cron(
            next - chrono::Duration::milliseconds(200),
            Duration::from_millis(500),
            2,
        )
        .await
        .unwrap();
    let id = format!("{cron_name}:{}", arq_worker::to_unix_ms(&next));
    let score: Option<f64> = redis::cmd("ZSCORE")
        .arg(queue)
        .arg(&id)
        .query_async(&mut conn)
        .await
        .unwrap();
    assert!(score.is_some(), "cron {id} enqueued");
    // A follower never schedules.
    leader.store(false, Ordering::Relaxed);
    let before: i64 = redis::cmd("ZCARD")
        .arg(queue)
        .query_async(&mut conn)
        .await
        .unwrap();
    worker
        .run_cron(
            next + chrono::Duration::seconds(3),
            Duration::from_millis(500),
            2,
        )
        .await
        .unwrap();
    let after: i64 = redis::cmd("ZCARD")
        .arg(queue)
        .query_async(&mut conn)
        .await
        .unwrap();
    assert_eq!(before, after);
    let _: () = redis::cmd("DEL")
        .arg(queue)
        .query_async(&mut conn)
        .await
        .unwrap();
}

#[tokio::test]
async fn p2_redis_usage_counter_uses_the_original_keys() {
    let Some(url) = redis_url() else {
        eprintln!("p2_redis_usage_counter_uses_the_original_keys: REDIS_URL unset, skipping (CI must set it)");
        return;
    };
    let db = sqlite().await;
    let kh = unique("kh");
    seed_key(&db, &kh, "2026-12", 5).await;
    let counter = usage_counter::UsageCounter::new(url.clone());
    assert_eq!(counter.hit(&kh, "2026-12", 5).await, 6);
    assert_eq!(counter.hit(&kh, "2026-12", 5).await, 7);
    let mut conn = redis_conn(&url).await;
    let live: i64 = redis::cmd("GET")
        .arg(format!("widget_usage:{kh}:2026-12"))
        .query_async(&mut conn)
        .await
        .unwrap();
    assert_eq!(live, 7);
    let pending: i64 = redis::cmd("HGET")
        .arg("widget_usage:pending")
        .arg(&kh)
        .query_async(&mut conn)
        .await
        .unwrap();
    assert_eq!(pending, 2);
    let stamp: String = redis::cmd("HGET")
        .arg("widget_usage:last_used")
        .arg(&kh)
        .query_async(&mut conn)
        .await
        .unwrap();
    let (period, ts) = stamp.split_once('|').unwrap();
    assert_eq!(period, "2026-12");
    assert!(ts.parse::<f64>().unwrap() > 1.7e9);
    counter.refund(&kh, "2026-12").await;
    assert!(counter.flush(&db).await.unwrap() >= 1);
    assert_eq!(key_usage(&db, &kh).await, ("2026-12".to_string(), 6, true));
    let still: Option<i64> = redis::cmd("HGET")
        .arg("widget_usage:pending")
        .arg(&kh)
        .query_async(&mut conn)
        .await
        .unwrap();
    assert_eq!(still, None, "pending drained");
    let _: () = redis::cmd("DEL")
        .arg(format!("widget_usage:{kh}:2026-12"))
        .query_async(&mut conn)
        .await
        .unwrap();
    let _: () = redis::cmd("HDEL")
        .arg("widget_usage:last_used")
        .arg(&kh)
        .query_async(&mut conn)
        .await
        .unwrap();
}

// --- Postgres (WAVE2_PG_URL) ----------------------------------------------------

#[tokio::test]
async fn p2_pg_smoke_skip_locked_claims_and_leader() {
    let Some(url) = std::env::var("WAVE2_PG_URL").ok().filter(|u| !u.is_empty()) else {
        eprintln!("p2_pg_smoke_skip_locked_claims_and_leader: WAVE2_PG_URL unset, skipping");
        return;
    };
    let db = Db::connect(&url).await.expect("postgres connect");
    db.execute("DROP TABLE IF EXISTS domain_events CASCADE", &[])
        .await
        .expect("reset");
    // TEST_SCHEMA everywhere else; here only the outbox is needed (on the
    // migrated schema the reset above is a TRUNCATE and this is skipped).
    let exists = db
        .fetch_one(
            "SELECT count(*) AS n FROM information_schema.tables WHERE table_name = 'domain_events'",
            &[],
        )
        .await
        .unwrap()
        .try_get::<i64, _>("n")
        .unwrap();
    if exists == 0 {
        let schema = maturidi_api_rs::TEST_SCHEMA;
        let start = schema
            .find("CREATE TABLE domain_events")
            .expect("domain_events in TEST_SCHEMA");
        let end = start + schema[start..].find(");").unwrap() + 2;
        db.execute(&schema[start..end], &[])
            .await
            .expect("create domain_events");
    }
    let now = Utc::now();
    for i in 0..60 {
        db.execute(
            "INSERT INTO domain_events (event_id, aggregate_type, aggregate_id, event_type, payload, \
             schema_version, source_client, created_at, retry_count) VALUES (?, 'task', ?, 'task.created', ?, 1, 'api', ?, 0)",
            &[
                Uuid::new_v4().into_arg(),
                i.to_string().into_arg(),
                json!({"i": i, "f": 1.5}).into_arg(),
                (now - chrono::Duration::seconds(60 - i)).into_arg(),
            ],
        )
        .await
        .unwrap();
    }
    let mut tasks = Vec::new();
    for w in 0..4 {
        let db = db.clone();
        tasks.push(tokio::spawn(async move {
            let mut mine = Vec::new();
            loop {
                let batch = dispatcher::claim_batch(&db, &format!("w{w}"), Utc::now()).await;
                if batch.is_empty() {
                    break;
                }
                mine.extend(batch.into_iter().map(|e| e.event_id));
            }
            mine
        }));
    }
    let mut all = Vec::new();
    for t in tasks {
        all.extend(t.await.unwrap());
    }
    let distinct: HashSet<Uuid> = all.iter().copied().collect();
    assert_eq!(all.len(), 60, "every event claimed once");
    assert_eq!(distinct.len(), 60, "no event handed to two dispatchers");
    // Release and dispatch for real through a memory bus: JSONB/JSON text
    // keeps Python's `json.loads` → `json.dumps` bytes.
    db.execute(
        "UPDATE domain_events SET claimed_by = NULL, claimed_at = NULL",
        &[],
    )
    .await
    .unwrap();
    let bus = Bus::memory();
    assert_eq!(
        dispatcher::dispatch_once(&db, &bus, "pg").await.unwrap(),
        60
    );
    assert!(
        bus.published()[0].contains("\"payload\": {\"i\": 0, \"f\": 1.5}")
            || bus.published()[0].contains("\"payload\": {\"f\": 1.5, \"i\": 0}")
    );

    // Exactly one advisory-lock leader among two contenders.
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let a = Arc::new(AtomicBool::new(false));
    let b = Arc::new(AtomicBool::new(false));
    let ha = tokio::spawn(arq_worker::run_leader_election(
        db.clone(),
        Some(url.clone()),
        a.clone(),
        stop_rx.clone(),
    ));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let hb = tokio::spawn(arq_worker::run_leader_election(
        db.clone(),
        Some(url.clone()),
        b.clone(),
        stop_rx.clone(),
    ));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(a.load(Ordering::Relaxed), "first contender leads");
    assert!(!b.load(Ordering::Relaxed), "second contender follows");
    stop_tx.send(true).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(10), ha).await;
    let _ = tokio::time::timeout(Duration::from_secs(10), hb).await;
}
