//! Domain-event dispatcher — the Rust port of `app/core/dispatcher.py`
//! (ADR-190). Since P2 this is the ONLY dispatcher: the Python
//! sidecar's copy is parked (`scripts/sidecar-park.py`).
//!
//! Semantics, verbatim from the original at `LOCKED_COMMIT`:
//! - each cycle claims at most [`CLAIM_BATCH`] (200) events with
//!   `processed_at IS NULL AND failed_at IS NULL AND (claimed_at IS NULL
//!   OR claimed_at < now - 120 s)`, oldest `created_at` first — on
//!   PostgreSQL with `SELECT … FOR UPDATE SKIP LOCKED` inside the claim
//!   transaction, elsewhere (SQLite) with the portable guarded
//!   `UPDATE … RETURNING` (migration `f3c4d5e6a7b8`, ADR-0035);
//! - an event whose retry is not due yet (`min(2**retry_count, 300)` s
//!   after `last_attempt_at`, else `created_at`) only has its claim
//!   released;
//! - publish = `PUBLISH maturidi:events <json.dumps(message,
//!   ensure_ascii=False)>` (byte-identical, see [`crate::pyjson`]);
//!   success stamps `processed_at`; failure bumps `retry_count`, stamps
//!   `last_attempt_at` and dead-letters (`failed_at`) at
//!   [`MAX_RETRIES`] (5); every outcome releases the claim;
//! - the bus is Redis; without Redis only `APP_ENV=dev` may fall back to
//!   an in-memory bus (FIX2-05), any other env refuses to start.

use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use redis::aio::{ConnectionManager, ConnectionManagerConfig};
use uuid::Uuid;

use crate::db::{Arg, Db, DynRow, IntoArg};
use crate::pyjson::{self, PyJson};

pub const BUS_CHANNEL: &str = "maturidi:events";
pub const MAX_RETRIES: i64 = 5;
pub const MAX_BACKOFF_SECONDS: i64 = 300;
/// `CLAIM_BATCH` — the per-cycle batch cap (M-04).
pub const CLAIM_BATCH: i64 = 200;
/// `CLAIM_TTL_SECONDS` — a dead dispatcher's claim expires.
pub const CLAIM_TTL_SECONDS: i64 = 120;

const PUBLISH_TIMEOUT: Duration = Duration::from_secs(5);
const MEMORY_BUS_CAP: usize = 10_000;

/// One `ConnectionManager` with bounded connect/response timeouts,
/// shared by every runtime loop (ADR-190).
pub async fn redis_manager(url: &str, timeout: Duration) -> Result<ConnectionManager, String> {
    let client = redis::Client::open(url).map_err(|e| format!("redis url: {e}"))?;
    let config = ConnectionManagerConfig::new()
        .set_number_of_retries(1)
        .set_connection_timeout(timeout)
        .set_response_timeout(timeout);
    let mut conn = tokio::time::timeout(
        timeout * 2,
        ConnectionManager::new_with_config(client, config),
    )
    .await
    .map_err(|_| "redis connect timed out".to_string())?
    .map_err(|e| format!("redis connect: {e}"))?;
    let pong: String = tokio::time::timeout(timeout, redis::cmd("PING").query_async(&mut conn))
        .await
        .map_err(|_| "redis PING timed out".to_string())?
        .map_err(|e| format!("redis PING: {e}"))?;
    if pong != "PONG" {
        return Err(format!("redis PING answered {pong:?}"));
    }
    Ok(conn)
}

/// The event bus (`EventBus`): Redis pub/sub, or the dev-only memory
/// fallback. `Failing` publishes nothing and always errors — it exists
/// for the retry / dead-letter tests.
#[derive(Clone)]
pub enum Bus {
    Redis(ConnectionManager),
    Memory(Arc<StdMutex<Vec<String>>>),
    Failing,
}

impl std::fmt::Debug for Bus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Bus::Redis(_) => f.write_str("Bus::Redis"),
            Bus::Memory(_) => f.write_str("Bus::Memory"),
            Bus::Failing => f.write_str("Bus::Failing"),
        }
    }
}

impl Bus {
    pub fn memory() -> Self {
        Bus::Memory(Arc::new(StdMutex::new(Vec::new())))
    }

    /// Messages published on a memory bus (tests; empty otherwise).
    pub fn published(&self) -> Vec<String> {
        match self {
            Bus::Memory(m) => m.lock().map(|v| v.clone()).unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    /// `RedisBus.publish` / `InMemoryBus.publish`.
    pub async fn publish(&self, message: &str) -> Result<(), String> {
        match self {
            Bus::Redis(conn) => {
                let mut conn = conn.clone();
                let mut cmd = redis::cmd("PUBLISH");
                cmd.arg(BUS_CHANNEL).arg(message.as_bytes());
                let fut = cmd.query_async::<i64>(&mut conn);
                match tokio::time::timeout(PUBLISH_TIMEOUT, fut).await {
                    Ok(Ok(_)) => Ok(()),
                    Ok(Err(e)) => Err(format!("{e}")),
                    Err(_) => Err("publish timed out".to_string()),
                }
            }
            Bus::Memory(m) => {
                let mut v = m.lock().map_err(|_| "memory bus poisoned".to_string())?;
                if v.len() >= MEMORY_BUS_CAP {
                    v.remove(0);
                }
                v.push(message.to_string());
                Ok(())
            }
            Bus::Failing => Err("bus unavailable".to_string()),
        }
    }
}

/// `create_event_bus()`: Redis (2 s connect + PING); outside `dev` a
/// missing Redis is fatal (FIX2-05), in `dev` it is the memory bus.
pub async fn create_event_bus(app_env: &str, redis_url: &str) -> Result<Bus, String> {
    match redis_manager(redis_url, Duration::from_secs(2)).await {
        Ok(conn) => {
            tracing::info!(
                "event bus: redis ({})",
                crate::ratelimit::redact_url(redis_url)
            );
            Ok(Bus::Redis(conn))
        }
        Err(err) if app_env != "dev" => {
            tracing::error!(
                "event bus: redis unavailable in env={app_env} ({err}) — refusing to start with a silent in-memory fallback"
            );
            Err(format!(
                "event bus: redis unavailable in env={app_env}; in-memory fallback is dev-only (FIX2-05)"
            ))
        }
        Err(err) => {
            tracing::warn!(
                "event bus: redis unavailable ({err}) — using in-memory bus (dev fallback); events remain durable in domain_events table"
            );
            Ok(Bus::memory())
        }
    }
}

/// One claimed `domain_events` row.
#[derive(Debug, Clone)]
pub struct EventRow {
    pub event_id: Uuid,
    pub event_type: String,
    pub aggregate_type: String,
    pub aggregate_id: String,
    /// The stored JSON text (`CAST(payload AS TEXT)`), never re-encoded
    /// through serde.
    pub payload_text: String,
    pub schema_version: i64,
    pub source_client: Option<String>,
    pub created_at: DateTime<Utc>,
    pub retry_count: i64,
    pub last_attempt_at: Option<DateTime<Utc>>,
}

const EVENT_COLUMNS: &str = "event_id, event_type, aggregate_type, aggregate_id, \
     CAST(payload AS TEXT) AS payload_text, schema_version, source_client, created_at, \
     retry_count, last_attempt_at";

const CLAIM_PREDICATE: &str = "processed_at IS NULL AND failed_at IS NULL \
     AND (claimed_at IS NULL OR claimed_at < ?)";

impl EventRow {
    fn from_row(row: &DynRow) -> Result<Self, crate::errors::ApiError> {
        Ok(Self {
            event_id: row.try_get("event_id")?,
            event_type: row.try_get("event_type")?,
            aggregate_type: row.try_get("aggregate_type")?,
            aggregate_id: row.try_get("aggregate_id")?,
            payload_text: row
                .try_get::<Option<String>, _>("payload_text")?
                .unwrap_or_else(|| "null".to_string()),
            schema_version: row.try_get::<i64, _>("schema_version")?,
            source_client: row.try_get("source_client")?,
            created_at: row.try_get("created_at")?,
            retry_count: row.try_get::<i64, _>("retry_count")?,
            last_attempt_at: row.try_get("last_attempt_at")?,
        })
    }
}

/// `datetime.isoformat()` of an aware UTC datetime: microseconds only
/// when non-zero, offset `+00:00`.
pub fn py_isoformat(dt: &DateTime<Utc>) -> String {
    let micros = dt.timestamp_subsec_micros();
    let base = dt.format("%Y-%m-%dT%H:%M:%S").to_string();
    if micros == 0 {
        format!("{base}+00:00")
    } else {
        format!("{base}.{micros:06}+00:00")
    }
}

/// `serialize_event(event)` dumped with `json.dumps(…,
/// ensure_ascii=False)` — the exact PUBLISH payload.
pub fn serialize_event(event: &EventRow) -> Result<String, pyjson::ParseError> {
    let payload = pyjson::loads(&event.payload_text)?;
    let message = PyJson::Dict(vec![
        ("event_id".into(), PyJson::str(event.event_id.to_string())),
        ("event_type".into(), PyJson::str(&event.event_type)),
        ("aggregate_type".into(), PyJson::str(&event.aggregate_type)),
        ("aggregate_id".into(), PyJson::str(&event.aggregate_id)),
        ("payload".into(), payload),
        ("schema_version".into(), PyJson::int(event.schema_version)),
        (
            "source_client".into(),
            PyJson::opt_str(event.source_client.as_deref()),
        ),
        (
            "created_at".into(),
            PyJson::str(py_isoformat(&event.created_at)),
        ),
    ]);
    Ok(pyjson::dumps(&message))
}

/// `_backoff_eligible(event, now)`.
pub fn backoff_eligible(event: &EventRow, now: DateTime<Utc>) -> bool {
    if event.retry_count <= 0 {
        return true;
    }
    let delay = 2_i64
        .checked_pow(event.retry_count.min(62) as u32)
        .unwrap_or(i64::MAX)
        .min(MAX_BACKOFF_SECONDS);
    let anchor = event.last_attempt_at.unwrap_or(event.created_at);
    now >= anchor + chrono::Duration::seconds(delay)
}

/// `_default_worker_id()`: `<hostname>:<pid>:<8 hex>`.
pub fn default_worker_id() -> String {
    let host = std::env::var("HOSTNAME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|h| h.trim().to_string())
        })
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "localhost".to_string());
    let rand = Uuid::new_v4().simple().to_string();
    format!("{host}:{}:{}", std::process::id(), &rand[..8])
}

fn placeholders(n: usize) -> String {
    vec!["?"; n].join(", ")
}

/// `_claim_batch(db, worker_id, now)`.
pub async fn claim_batch(db: &Db, worker_id: &str, now: DateTime<Utc>) -> Vec<EventRow> {
    let stale_before = now - chrono::Duration::seconds(CLAIM_TTL_SECONDS);
    match db {
        Db::Pg(_) => match claim_batch_pg(db, worker_id, now, stale_before).await {
            Ok(rows) => rows,
            Err(err) => {
                tracing::warn!("dispatcher claim failed: {err:?}");
                Vec::new()
            }
        },
        Db::Sqlite(_) => claim_batch_portable(db, worker_id, now, stale_before).await,
    }
}

async fn claim_batch_pg(
    db: &Db,
    worker_id: &str,
    now: DateTime<Utc>,
    stale_before: DateTime<Utc>,
) -> Result<Vec<EventRow>, crate::errors::ApiError> {
    let mut tx = db.begin().await?;
    let rows = tx
        .fetch_all(
            &format!(
                "SELECT {EVENT_COLUMNS} FROM domain_events WHERE {CLAIM_PREDICATE} \
                 ORDER BY created_at ASC LIMIT {CLAIM_BATCH} FOR UPDATE SKIP LOCKED"
            ),
            &[stale_before.into_arg()],
        )
        .await?;
    let events = rows
        .iter()
        .map(EventRow::from_row)
        .collect::<Result<Vec<_>, _>>()?;
    if !events.is_empty() {
        let mut args: Vec<Arg> = vec![worker_id.into_arg(), now.into_arg()];
        args.extend(events.iter().map(|e| e.event_id.into_arg()));
        tx.execute(
            &format!(
                "UPDATE domain_events SET claimed_by = ?, claimed_at = ? WHERE event_id IN ({})",
                placeholders(events.len())
            ),
            &args,
        )
        .await?;
    }
    tx.commit().await?;
    Ok(events)
}

async fn claim_batch_portable(
    db: &Db,
    worker_id: &str,
    now: DateTime<Utc>,
    stale_before: DateTime<Utc>,
) -> Vec<EventRow> {
    let candidates = match db
        .fetch_all(
            &format!(
                "SELECT event_id FROM domain_events WHERE {CLAIM_PREDICATE} \
                 ORDER BY created_at ASC LIMIT {CLAIM_BATCH}"
            ),
            &[stale_before.into_arg()],
        )
        .await
    {
        Ok(rows) => rows
            .iter()
            .filter_map(|r| r.try_get::<Uuid, _>("event_id").ok())
            .collect::<Vec<_>>(),
        Err(err) => {
            tracing::warn!("dispatcher candidate scan failed: {err:?}");
            return Vec::new();
        }
    };
    if candidates.is_empty() {
        return Vec::new();
    }
    let mut args: Vec<Arg> = vec![worker_id.into_arg(), now.into_arg()];
    args.extend(candidates.iter().map(|id| id.into_arg()));
    args.push(stale_before.into_arg());
    let claimed = match db
        .fetch_all(
            &format!(
                "UPDATE domain_events SET claimed_by = ?, claimed_at = ? \
                 WHERE event_id IN ({}) AND {CLAIM_PREDICATE} RETURNING event_id",
                placeholders(candidates.len())
            ),
            &args,
        )
        .await
    {
        Ok(rows) => rows
            .iter()
            .filter_map(|r| r.try_get::<Uuid, _>("event_id").ok())
            .collect::<Vec<_>>(),
        Err(_) => {
            tracing::warn!("dispatcher claim lost a lock race; retrying next cycle");
            return Vec::new();
        }
    };
    if claimed.is_empty() {
        return Vec::new();
    }
    let args: Vec<Arg> = claimed.iter().map(|id| id.into_arg()).collect();
    match db
        .fetch_all(
            &format!(
                "SELECT {EVENT_COLUMNS} FROM domain_events WHERE event_id IN ({}) \
                 ORDER BY created_at ASC",
                placeholders(claimed.len())
            ),
            &args,
        )
        .await
    {
        Ok(rows) => rows
            .iter()
            .filter_map(|r| EventRow::from_row(r).ok())
            .collect(),
        Err(err) => {
            tracing::warn!("dispatcher claimed-row read failed: {err:?}");
            Vec::new()
        }
    }
}

/// `dispatch_once(session_factory, bus, worker_id)` — the number of
/// events published in this cycle.
pub async fn dispatch_once(
    db: &Db,
    bus: &Bus,
    worker_id: &str,
) -> Result<usize, crate::errors::ApiError> {
    let now = Utc::now();
    let events = claim_batch(db, worker_id, now).await;
    let mut processed = 0;
    for event in events {
        if !backoff_eligible(&event, now) {
            db.execute(
                "UPDATE domain_events SET claimed_by = NULL, claimed_at = NULL WHERE event_id = ?",
                &[event.event_id.into_arg()],
            )
            .await?;
            continue;
        }
        let published = match serialize_event(&event) {
            Ok(message) => bus.publish(&message).await,
            // Python could not even have loaded such a row; count it as a
            // failed attempt so it ends in the dead-letter view.
            Err(err) => Err(err.to_string()),
        };
        if let Err(err) = published {
            let retry_count = event.retry_count + 1;
            if retry_count >= MAX_RETRIES {
                db.execute(
                    "UPDATE domain_events SET retry_count = ?, last_attempt_at = ?, \
                     claimed_by = NULL, claimed_at = NULL, failed_at = ? WHERE event_id = ?",
                    &[
                        retry_count.into_arg(),
                        now.into_arg(),
                        now.into_arg(),
                        event.event_id.into_arg(),
                    ],
                )
                .await?;
                tracing::error!(
                    "event dead-lettered: {} ({}) after {} retries",
                    event.event_id,
                    event.event_type,
                    retry_count
                );
            } else {
                db.execute(
                    "UPDATE domain_events SET retry_count = ?, last_attempt_at = ?, \
                     claimed_by = NULL, claimed_at = NULL WHERE event_id = ?",
                    &[
                        retry_count.into_arg(),
                        now.into_arg(),
                        event.event_id.into_arg(),
                    ],
                )
                .await?;
                tracing::warn!(
                    "event publish failed ({}), retry {}/{} ({err:?})",
                    event.event_id,
                    retry_count,
                    MAX_RETRIES
                );
            }
            continue;
        }
        db.execute(
            "UPDATE domain_events SET processed_at = ?, claimed_by = NULL, claimed_at = NULL \
             WHERE event_id = ?",
            &[now.into_arg(), event.event_id.into_arg()],
        )
        .await?;
        processed += 1;
    }
    Ok(processed)
}

/// `run_dispatcher(stop_event, …)` — one cycle, then wait
/// `poll_interval` (or until `stop` flips).
pub async fn run_dispatcher(
    db: Db,
    bus: Bus,
    poll_interval: Duration,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    let worker_id = default_worker_id();
    tracing::info!(
        "event dispatcher started (poll_interval={}s, worker={worker_id})",
        poll_interval.as_secs_f64()
    );
    while !*stop.borrow() {
        if let Err(err) = dispatch_once(&db, &bus, &worker_id).await {
            tracing::error!("dispatcher cycle failed: {err:?}");
        }
        tokio::select! {
            _ = tokio::time::sleep(poll_interval) => {}
            _ = stop.changed() => {}
        }
    }
    tracing::info!("event dispatcher stopped");
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn ev(payload: &str, created: DateTime<Utc>) -> EventRow {
        EventRow {
            event_id: Uuid::parse_str("0b9f8c7e-1d2a-4c3b-9e8f-7a6b5c4d3e2f").unwrap(),
            event_type: "task.due_soon".into(),
            aggregate_type: "task".into(),
            aggregate_id: "42".into(),
            payload_text: payload.into(),
            schema_version: 1,
            source_client: Some("cron".into()),
            created_at: created,
            retry_count: 0,
            last_attempt_at: None,
        }
    }

    /// Expected bytes produced by CPython 3.12:
    /// `json.dumps(serialize_event(e), ensure_ascii=False)` for the same row.
    #[test]
    fn publish_payload_is_python_json() {
        let created = Utc.with_ymd_and_hms(2026, 12, 4, 9, 30, 0).unwrap()
            + chrono::Duration::microseconds(1234);
        let e = ev(
            r#"{"title": "سلام", "n": 1.0, "big": 1e20, "ok": true}"#,
            created,
        );
        assert_eq!(
            serialize_event(&e).unwrap(),
            "{\"event_id\": \"0b9f8c7e-1d2a-4c3b-9e8f-7a6b5c4d3e2f\", \"event_type\": \"task.due_soon\", \
             \"aggregate_type\": \"task\", \"aggregate_id\": \"42\", \"payload\": {\"title\": \"سلام\", \
             \"n\": 1.0, \"big\": 1e+20, \"ok\": true}, \"schema_version\": 1, \"source_client\": \"cron\", \
             \"created_at\": \"2026-12-04T09:30:00.001234+00:00\"}"
        );
        let whole = ev("{}", Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap());
        assert!(serialize_event(&whole)
            .unwrap()
            .ends_with("\"created_at\": \"2026-01-02T03:04:05+00:00\"}"));
    }

    #[test]
    fn backoff_uses_last_attempt_and_caps_at_300s() {
        let t0 = Utc.with_ymd_and_hms(2026, 12, 4, 0, 0, 0).unwrap();
        let mut e = ev("{}", t0);
        assert!(backoff_eligible(&e, t0));
        e.retry_count = 3; // 8 s
        e.last_attempt_at = Some(t0 + chrono::Duration::seconds(100));
        assert!(!backoff_eligible(&e, t0 + chrono::Duration::seconds(107)));
        assert!(backoff_eligible(&e, t0 + chrono::Duration::seconds(108)));
        e.retry_count = 9; // 512 → 300
        assert!(backoff_eligible(&e, t0 + chrono::Duration::seconds(400)));
        e.last_attempt_at = None; // anchor falls back to created_at
        assert!(!backoff_eligible(&e, t0 + chrono::Duration::seconds(299)));
    }
}
