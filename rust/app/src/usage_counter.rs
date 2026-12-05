//! Widget API-key usage counter with periodic flush — the Rust port of
//! `app/modules/api_keys/counter.py` (C-06 / F2, Pass 4 / A6; ADR-190).
//!
//! Same Redis keys and encodings as the original, so the Python sidecar
//! and the Rust API can share one Redis during the cutover:
//! - `widget_usage:<key_hash>:<period>` — live total, seeded with
//!   `SET … NX` from the durable `used_this_month`, then `INCR`
//!   (no TTL, like Python);
//! - `widget_usage:pending` — hash `key_hash → delta` (`HINCRBY`);
//! - `widget_usage:last_used` — hash `key_hash → "<period>|<time.time()>"`
//!   (`repr(float)` seconds).
//!
//! Without Redis (or after a Redis error mid-flight) a buffered
//! in-process counter with the same flush semantics takes over; the
//! flush re-probes Redis after a 30 s cooldown and, on recovery, first
//! persists the in-process deltas and then switches back. A render never
//! writes to the database; the flush (every 60 s) does.
//!
//! One deliberate hardening: the drain reads both hashes and deletes
//! `pending` inside one `MULTI`, so two flushers (several API replicas)
//! can never apply the same delta twice — Python's HGETALL-then-DEL had
//! that window.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use redis::aio::ConnectionManager;
use tokio::sync::Mutex;

use crate::db::{Db, IntoArg};
use crate::errors::ApiError;

pub const FLUSH_INTERVAL: Duration = Duration::from_secs(60);
pub const COUNT_PREFIX: &str = "widget_usage";
pub const PENDING_KEY: &str = "widget_usage:pending";
pub const LAST_USED_KEY: &str = "widget_usage:last_used";
const RETRY_COOLDOWN: Duration = Duration::from_secs(30);
const OP_TIMEOUT: Duration = Duration::from_secs(2);

pub fn count_key(key_hash: &str, period: &str) -> String {
    format!("{COUNT_PREFIX}:{key_hash}:{period}")
}

/// `key_hash → (period, delta, last_used_ts)`.
pub type Pending = HashMap<String, (String, i64, f64)>;

#[derive(Default)]
struct InProcess {
    totals: HashMap<(String, String), i64>,
    pending: Pending,
}

enum Backend {
    Unset,
    Redis(ConnectionManager),
    InProcess(InProcess),
}

struct Inner {
    backend: Backend,
    failed_since: Option<Instant>,
}

pub struct UsageCounter {
    redis_url: String,
    inner: Mutex<Inner>,
}

impl std::fmt::Debug for UsageCounter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("UsageCounter")
    }
}

fn now_ts() -> f64 {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    // time.time() has microsecond resolution on Linux.
    (d.as_micros() as f64) / 1_000_000.0
}

async fn try_redis(url: &str) -> Option<ConnectionManager> {
    crate::dispatcher::redis_manager(url, OP_TIMEOUT).await.ok()
}

async fn redis_hit(
    conn: &mut ConnectionManager,
    key_hash: &str,
    period: &str,
    seed: i64,
) -> redis::RedisResult<i64> {
    let ck = count_key(key_hash, period);
    let fut = async {
        redis::cmd("SET")
            .arg(&ck)
            .arg(seed)
            .arg("NX")
            .query_async::<()>(conn)
            .await?;
        let total: i64 = redis::cmd("INCR").arg(&ck).query_async(conn).await?;
        redis::cmd("HINCRBY")
            .arg(PENDING_KEY)
            .arg(key_hash)
            .arg(1)
            .query_async::<()>(conn)
            .await?;
        let stamp = format!("{period}|{}", crate::pyjson::float_repr(now_ts()));
        redis::cmd("HSET")
            .arg(LAST_USED_KEY)
            .arg(key_hash)
            .arg(stamp)
            .query_async::<()>(conn)
            .await?;
        Ok(total)
    };
    match tokio::time::timeout(OP_TIMEOUT * 2, fut).await {
        Ok(r) => r,
        Err(_) => Err(redis::RedisError::from((
            redis::ErrorKind::IoError,
            "widget usage hit timed out",
        ))),
    }
}

fn inprocess_hit(c: &mut InProcess, key_hash: &str, period: &str, seed: i64) -> i64 {
    let total = c
        .totals
        .entry((key_hash.to_string(), period.to_string()))
        .or_insert(seed);
    *total += 1;
    let total = *total;
    let (p_period, p_delta, _) = c
        .pending
        .get(key_hash)
        .cloned()
        .unwrap_or_else(|| (period.to_string(), 0, 0.0));
    c.pending
        .insert(key_hash.to_string(), (p_period, p_delta + 1, now_ts()));
    total
}

fn parse_stamp(s: &str) -> (String, f64) {
    let (period, ts) = s.split_once('|').unwrap_or((s, ""));
    (period.to_string(), ts.parse::<f64>().unwrap_or(0.0))
}

impl UsageCounter {
    pub fn new(redis_url: String) -> Self {
        Self {
            redis_url,
            inner: Mutex::new(Inner {
                backend: Backend::Unset,
                failed_since: None,
            }),
        }
    }

    /// `get_usage_counter()` — lazily Redis (with PING), else in-process.
    async fn ensure(&self, inner: &mut Inner) {
        if matches!(inner.backend, Backend::Unset) {
            match try_redis(&self.redis_url).await {
                Some(conn) => {
                    tracing::info!("widget usage counter: redis");
                    inner.backend = Backend::Redis(conn);
                    inner.failed_since = None;
                }
                None => {
                    tracing::warn!(
                        "widget usage counter: redis unavailable — in-process buffered fallback (flush still applies; recovery is probed on the next flush after the cooldown)"
                    );
                    inner.backend = Backend::InProcess(InProcess::default());
                    inner.failed_since = Some(Instant::now());
                }
            }
        }
    }

    /// The Redis connection when Redis is the backend (lock released
    /// before any network round trip, so renders never queue on it).
    async fn redis_conn(&self) -> Option<ConnectionManager> {
        let mut inner = self.inner.lock().await;
        self.ensure(&mut inner).await;
        match &inner.backend {
            Backend::Redis(conn) => Some(conn.clone()),
            _ => None,
        }
    }

    /// `switch_to_inprocess_after_redis_failure()`.
    async fn degrade(&self, err: &redis::RedisError) {
        let mut inner = self.inner.lock().await;
        if matches!(inner.backend, Backend::InProcess(_)) {
            return;
        }
        tracing::warn!(
            "widget usage counter: redis failed mid-flight ({err}) — degraded in-process mode (bounded; recovery on next flush)"
        );
        inner.backend = Backend::InProcess(InProcess::default());
        inner.failed_since = Some(Instant::now());
    }

    /// `counter.hit(key_hash, period, seed=…)` → the live total.
    pub async fn hit(&self, key_hash: &str, period: &str, seed: i64) -> i64 {
        if let Some(mut conn) = self.redis_conn().await {
            match redis_hit(&mut conn, key_hash, period, seed).await {
                Ok(total) => return total,
                Err(err) => self.degrade(&err).await,
            }
        }
        let mut inner = self.inner.lock().await;
        if !matches!(inner.backend, Backend::InProcess(_)) {
            inner.backend = Backend::InProcess(InProcess::default());
            inner.failed_since = Some(Instant::now());
        }
        match &mut inner.backend {
            Backend::InProcess(c) => inprocess_hit(c, key_hash, period, seed),
            _ => seed + 1,
        }
    }

    /// `counter.refund(key_hash, period)`.
    pub async fn refund(&self, key_hash: &str, period: &str) {
        if let Some(mut conn) = self.redis_conn().await {
            let ck = count_key(key_hash, period);
            let fut = async {
                redis::cmd("DECR")
                    .arg(&ck)
                    .query_async::<()>(&mut conn)
                    .await?;
                redis::cmd("HINCRBY")
                    .arg(PENDING_KEY)
                    .arg(key_hash)
                    .arg(-1)
                    .query_async::<()>(&mut conn)
                    .await
            };
            match tokio::time::timeout(OP_TIMEOUT * 2, fut).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => tracing::warn!("widget usage refund failed: {err}"),
                Err(_) => tracing::warn!("widget usage refund timed out"),
            }
            return;
        }
        let mut inner = self.inner.lock().await;
        if let Backend::InProcess(c) = &mut inner.backend {
            if let Some(t) = c
                .totals
                .get_mut(&(key_hash.to_string(), period.to_string()))
            {
                *t -= 1;
            }
            if let Some(p) = c.pending.get_mut(key_hash) {
                p.1 -= 1;
            }
        }
    }

    async fn drain_redis(conn: &mut ConnectionManager) -> redis::RedisResult<Pending> {
        let (raw, last): (HashMap<String, i64>, HashMap<String, String>) = redis::pipe()
            .atomic()
            .cmd("HGETALL")
            .arg(PENDING_KEY)
            .cmd("HGETALL")
            .arg(LAST_USED_KEY)
            .cmd("DEL")
            .arg(PENDING_KEY)
            .ignore()
            .query_async(conn)
            .await?;
        let mut out = Pending::new();
        for (kh, delta) in raw {
            if delta == 0 {
                continue;
            }
            let (period, ts) = last.get(&kh).map(|s| parse_stamp(s)).unwrap_or_default();
            out.insert(kh, (period, delta, ts));
        }
        Ok(out)
    }

    /// `drain_pending()` of the current backend.
    pub async fn drain_pending(&self) -> Pending {
        let mut inner = self.inner.lock().await;
        self.ensure(&mut inner).await;
        match &mut inner.backend {
            Backend::Redis(conn) => match Self::drain_redis(conn).await {
                Ok(p) => p,
                Err(err) => {
                    tracing::warn!("widget usage drain failed: {err}");
                    Pending::new()
                }
            },
            Backend::InProcess(c) => {
                let out: Pending = c.pending.drain().filter(|(_, v)| v.1 != 0).collect();
                out
            }
            Backend::Unset => Pending::new(),
        }
    }

    /// `flush_usage_counters(db)` → rows updated.
    pub async fn flush(&self, db: &Db) -> Result<usize, ApiError> {
        let recovered = {
            let mut inner = self.inner.lock().await;
            self.ensure(&mut inner).await;
            let cooled = matches!(inner.backend, Backend::InProcess(_))
                && inner
                    .failed_since
                    .is_some_and(|t| t.elapsed() >= RETRY_COOLDOWN);
            if cooled {
                match try_redis(&self.redis_url).await {
                    Some(conn) => {
                        // First flush the in-process deltas, then switch:
                        // the next hit seeds from a DB that includes them.
                        let pending = match &mut inner.backend {
                            Backend::InProcess(c) => {
                                c.pending.drain().filter(|(_, v)| v.1 != 0).collect()
                            }
                            _ => Pending::new(),
                        };
                        Some((pending, conn))
                    }
                    None => {
                        inner.failed_since = Some(Instant::now());
                        None
                    }
                }
            } else {
                None
            }
        };
        if let Some((pending, conn)) = recovered {
            let updated = apply_pending(db, &pending).await?;
            let mut inner = self.inner.lock().await;
            inner.backend = Backend::Redis(conn);
            inner.failed_since = None;
            tracing::info!("widget usage counter: recovered to redis");
            return Ok(updated);
        }
        let pending = self.drain_pending().await;
        apply_pending(db, &pending).await
    }
}

/// `_apply_pending(db, pending)`.
pub async fn apply_pending(db: &Db, pending: &Pending) -> Result<usize, ApiError> {
    let mut updated = 0;
    for (key_hash, (period, delta, last_ts)) in pending {
        let Some(row) = db
            .fetch_optional(
                "SELECT quota_period, used_this_month FROM api_keys WHERE key_hash = ?",
                &[key_hash.as_str().into_arg()],
            )
            .await?
        else {
            continue;
        };
        let row_period: Option<String> = row.try_get("quota_period")?;
        let used: Option<i64> = row.try_get("used_this_month")?;
        let (new_period, new_used) =
            if !period.is_empty() && row_period.as_deref() != Some(period.as_str()) {
                (period.clone(), *delta)
            } else {
                (row_period.unwrap_or_default(), used.unwrap_or(0) + delta)
            };
        let last_used: Option<DateTime<Utc>> = if *last_ts != 0.0 {
            let micros = (*last_ts * 1_000_000.0).round() as i64;
            DateTime::from_timestamp_micros(micros)
        } else {
            None
        };
        match last_used {
            Some(ts) => {
                db.execute(
                    "UPDATE api_keys SET quota_period = ?, used_this_month = ?, last_used_at = ? WHERE key_hash = ?",
                    &[new_period.into_arg(), new_used.into_arg(), ts.into_arg(), key_hash.as_str().into_arg()],
                )
                .await?
            }
            None => {
                db.execute(
                    "UPDATE api_keys SET quota_period = ?, used_this_month = ? WHERE key_hash = ?",
                    &[new_period.into_arg(), new_used.into_arg(), key_hash.as_str().into_arg()],
                )
                .await?
            }
        };
        updated += 1;
    }
    Ok(updated)
}

/// `run_usage_flush_loop()` — every 60 s, from the API process (it owns
/// the in-process fallback buffer).
pub async fn run_usage_flush_loop(
    counter: std::sync::Arc<UsageCounter>,
    db: Db,
    interval: Duration,
) {
    loop {
        tokio::time::sleep(interval).await;
        match counter.flush(&db).await {
            Ok(0) => {}
            Ok(n) => tracing::info!("widget usage flush: {n} keys persisted"),
            Err(err) => tracing::warn!("widget usage flush failed: {err:?}"),
        }
    }
}
