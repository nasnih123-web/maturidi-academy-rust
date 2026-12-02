//! Distributed rate limiting — mirrors `app/core/rate_limit.py`.
//!
//! Primary path: Redis, one pooled multiplexed connection
//! (`redis::aio::ConnectionManager`, created lazily and reused by every
//! request; audit M-3 — this used to open a new TCP connection per
//! call). The window is set atomically: `SET key 0 PX window NX` +
//! `INCR` in one `MULTI`, so a crash between the two can never leave a
//! counter without a TTL (a permanent lockout).
//!
//! On Redis failure: auth endpoints fail **closed** in production and
//! fall back to an in-memory sliding window in dev/staging/test;
//! non-auth endpoints always fall back to memory. After a Redis error
//! the limiter stays degraded for 30 s (`redis_retry_cooldown_s`) before
//! probing Redis again, so a dead Redis does not add latency to every
//! request and a recovered Redis cannot reset quotas.
//!
//! The in-memory map is bounded (audit M-4): idle keys are swept once
//! it passes [`MEM_SWEEP_AT`] keys, and it never holds more than
//! [`MEM_MAX_KEYS`] — spoofed or random keys cannot grow it forever.

use std::{
    collections::{HashMap, VecDeque},
    hash::Hash,
    sync::atomic::{AtomicI64, Ordering},
    time::{Duration, Instant},
};

use redis::aio::{ConnectionManager, ConnectionManagerConfig};
use tokio::sync::Mutex;

/// Sweep idle in-memory keys once the map holds this many.
pub const MEM_SWEEP_AT: usize = 10_000;
/// Hard cap on in-memory keys; the stalest keys are dropped past it.
pub const MEM_MAX_KEYS: usize = 50_000;

/// Bound an in-process map of per-key sliding windows (audit M-4,
/// applied to the fatwa / hifz / quran quota maps too). Call it before
/// inserting a **new** key. Once `map` holds `sweep_at` keys, every key
/// whose window is empty after `live` prunes it is dropped; if it still
/// holds `max_keys` or more, the keys with the oldest last activity are
/// dropped until half the cap is left — random or spoofed keys can
/// never grow the map without limit.
pub(crate) fn bound_window_map<K, V>(
    map: &mut HashMap<K, V>,
    sweep_at: usize,
    max_keys: usize,
    mut live: impl FnMut(&mut V) -> bool,
    last_seen: impl Fn(&V) -> Option<Instant>,
) where
    K: Eq + Hash + Clone,
{
    if map.len() < sweep_at {
        return;
    }
    map.retain(|_, v| live(v));
    if map.len() >= max_keys {
        let now = Instant::now();
        let mut by_age: Vec<(Instant, K)> = map
            .iter()
            .map(|(k, v)| (last_seen(v).unwrap_or(now), k.clone()))
            .collect();
        by_age.sort_by_key(|(t, _)| *t);
        let excess = map.len().saturating_sub(max_keys / 2);
        for (_, k) in by_age.into_iter().take(excess) {
            map.remove(&k);
        }
    }
}

const REDIS_OP_TIMEOUT: Duration = Duration::from_millis(1000);
const REDIS_COOLDOWN_S: i64 = 30;

struct MemEntry {
    window: Duration,
    hits: VecDeque<Instant>,
}

impl MemEntry {
    fn prune(&mut self, now: Instant) {
        while let Some(front) = self.hits.front() {
            if now.duration_since(*front) > self.window {
                self.hits.pop_front();
            } else {
                break;
            }
        }
    }

    fn last_hit(&self) -> Option<Instant> {
        self.hits.back().copied()
    }
}

pub struct RateLimiter {
    mem_hits: Mutex<HashMap<String, MemEntry>>,
    redis_url: String,
    redis_dead_since: AtomicI64,
    /// The pooled connection; `None` until first use or after an error
    /// (it is then rebuilt after the cooldown).
    redis_conn: Mutex<Option<ConnectionManager>>,
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// `redis://user:password@host` → `redis://user:***@host` for logs and
/// `Debug` (audit L-3).
pub fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let (authority, tail) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    match authority.rsplit_once('@') {
        Some((userinfo, host)) => {
            let user = userinfo.split(':').next().unwrap_or("");
            if userinfo.contains(':') {
                format!("{scheme}://{user}:***@{host}{tail}")
            } else {
                format!("{scheme}://***@{host}{tail}")
            }
        }
        None => url.to_string(),
    }
}

impl RateLimiter {
    pub fn new(redis_url: String) -> Self {
        Self {
            mem_hits: Mutex::new(HashMap::new()),
            redis_url,
            redis_dead_since: AtomicI64::new(0),
            redis_conn: Mutex::new(None),
        }
    }

    fn redis_cooling_down(&self) -> bool {
        let dead = self.redis_dead_since.load(Ordering::Relaxed);
        if dead == 0 {
            return false;
        }
        now_secs() - dead < REDIS_COOLDOWN_S
    }

    async fn mark_redis_dead(&self) {
        self.redis_dead_since.store(now_secs(), Ordering::Relaxed);
        // Drop the pooled connection: it may belong to a runtime that
        // is gone, or to a server that restarted. Rebuilt on next use.
        *self.redis_conn.lock().await = None;
    }

    /// The pooled connection, connecting on first use. `None` when
    /// Redis is cooling down or cannot be reached.
    async fn conn(&self) -> Option<ConnectionManager> {
        if self.redis_cooling_down() {
            return None;
        }
        let mut slot = self.redis_conn.lock().await;
        if let Some(conn) = slot.as_ref() {
            return Some(conn.clone());
        }
        let client = redis::Client::open(self.redis_url.as_str()).ok()?;
        let config = ConnectionManagerConfig::new()
            .set_number_of_retries(1)
            .set_connection_timeout(REDIS_OP_TIMEOUT)
            .set_response_timeout(REDIS_OP_TIMEOUT);
        let conn = match tokio::time::timeout(
            REDIS_OP_TIMEOUT * 2,
            ConnectionManager::new_with_config(client, config),
        )
        .await
        {
            Ok(Ok(conn)) => conn,
            _ => {
                drop(slot);
                self.mark_redis_dead().await;
                return None;
            }
        };
        *slot = Some(conn.clone());
        Some(conn)
    }

    async fn redis_is_allowed(&self, key: &str, limit: u32, window_s: u64) -> Option<bool> {
        let mut conn = self.conn().await?;
        let full_key = format!("rl:maturidi:{key}");
        let check = async {
            // MULTI: create the key with its TTL only if absent, then
            // count. Both run or neither does.
            let (count,): (i64,) = redis::pipe()
                .atomic()
                .cmd("SET")
                .arg(&full_key)
                .arg(0)
                .arg("PX")
                .arg(window_s.max(1) * 1000)
                .arg("NX")
                .ignore()
                .cmd("INCR")
                .arg(&full_key)
                .query_async(&mut conn)
                .await
                .ok()?;
            Some(count <= limit as i64)
        };
        match tokio::time::timeout(REDIS_OP_TIMEOUT, check).await {
            Ok(Some(allowed)) => Some(allowed),
            _ => {
                self.mark_redis_dead().await;
                None
            }
        }
    }

    /// `PING` over the pooled connection, bounded by `timeout` (used by
    /// `/ready`, so readiness probes reuse the limiter's one connection
    /// instead of opening a new TCP connection each time). False when
    /// Redis is unreachable, answers anything but `PONG`, or is in its
    /// post-error cooldown.
    pub async fn ping(&self, timeout: Duration) -> bool {
        let check = async {
            let Some(mut conn) = self.conn().await else {
                // `conn` already recorded the failure (or Redis is
                // cooling down after an earlier one).
                return Some(false);
            };
            let pong = redis::cmd("PING")
                .query_async::<String>(&mut conn)
                .await
                .ok()?;
            Some(pong == "PONG")
        };
        match tokio::time::timeout(timeout, check).await {
            Ok(Some(ok)) => ok,
            _ => {
                self.mark_redis_dead().await;
                false
            }
        }
    }

    async fn mem_is_allowed(&self, key: &str, limit: u32, window_s: u64) -> bool {
        let mut map = self.mem_hits.lock().await;
        let now = Instant::now();
        if map.len() >= MEM_SWEEP_AT && !map.contains_key(key) {
            Self::sweep(&mut map, now);
        }
        let entry = map.entry(key.to_string()).or_insert_with(|| MemEntry {
            window: Duration::from_secs(window_s),
            hits: VecDeque::new(),
        });
        entry.window = Duration::from_secs(window_s);
        entry.prune(now);
        if entry.hits.len() >= limit as usize {
            return false;
        }
        entry.hits.push_back(now);
        true
    }

    /// Drop keys with no hit inside their window; if the map is still
    /// over the hard cap, drop the stalest keys until it fits.
    fn sweep(map: &mut HashMap<String, MemEntry>, now: Instant) {
        map.retain(|_, e| {
            e.prune(now);
            !e.hits.is_empty()
        });
        if map.len() >= MEM_MAX_KEYS {
            let mut by_age: Vec<(Instant, String)> = map
                .iter()
                .map(|(k, e)| (e.last_hit().unwrap_or(now), k.clone()))
                .collect();
            by_age.sort();
            let excess = map.len() + 1 - MEM_MAX_KEYS / 2;
            for (_, k) in by_age.into_iter().take(excess) {
                map.remove(&k);
            }
        }
    }

    /// Number of keys the in-memory fallback currently holds (tests).
    pub async fn mem_len(&self) -> usize {
        self.mem_hits.lock().await.len()
    }

    async fn mem_reset(&self, key: &str) {
        let mut map = self.mem_hits.lock().await;
        map.remove(key);
    }

    async fn mem_refund(&self, key: &str) {
        let mut map = self.mem_hits.lock().await;
        if let Some(e) = map.get_mut(key) {
            e.hits.pop_back();
        }
    }

    /// `is_allowed(key, limit, window_s, auth=True)` — see module docs.
    pub async fn is_allowed(
        &self,
        key: &str,
        limit: u32,
        window_s: u64,
        auth: bool,
        app_env: &str,
    ) -> bool {
        if let Some(allowed) = self.redis_is_allowed(key, limit, window_s).await {
            return allowed;
        }
        if auth && app_env == "production" {
            return false;
        }
        self.mem_is_allowed(key, limit, window_s).await
    }

    /// `reset(key)` — clears one counter (e.g. the account's own login
    /// counter after it logs in). Bounded by a timeout: a hung Redis
    /// must not hang a successful login.
    pub async fn reset(&self, key: &str) {
        self.mem_reset(key).await;
        let Some(mut conn) = self.conn().await else {
            return;
        };
        let full_key = format!("rl:maturidi:{key}");
        let del = async {
            redis::cmd("DEL")
                .arg(&full_key)
                .query_async::<i64>(&mut conn)
                .await
        };
        if !matches!(tokio::time::timeout(REDIS_OP_TIMEOUT, del).await, Ok(Ok(_))) {
            self.mark_redis_dead().await;
        }
    }

    /// Give back the single hit this request just took on `key`
    /// (never below zero, never touching the TTL). Used so a
    /// *successful* login does not consume the shared per-IP budget —
    /// without wiping the failures other requests recorded there.
    pub async fn refund(&self, key: &str) {
        self.mem_refund(key).await;
        let Some(mut conn) = self.conn().await else {
            return;
        };
        let full_key = format!("rl:maturidi:{key}");
        let script = "local v = redis.call('GET', KEYS[1]) \
             if v and tonumber(v) > 0 then return redis.call('DECR', KEYS[1]) end \
             return 0";
        let op = async {
            redis::cmd("EVAL")
                .arg(script)
                .arg(1)
                .arg(&full_key)
                .query_async::<i64>(&mut conn)
                .await
        };
        if !matches!(tokio::time::timeout(REDIS_OP_TIMEOUT, op).await, Ok(Ok(_))) {
            self.mark_redis_dead().await;
        }
    }
}

impl std::fmt::Debug for RateLimiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RateLimiter")
            .field("redis_url", &redact_url(&self.redis_url))
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Port 6399 has no Redis in CI's `rust` job: every call takes the
    // in-memory path.
    fn limiter() -> RateLimiter {
        RateLimiter::new("redis://127.0.0.1:6399/0".to_string())
    }

    #[tokio::test]
    async fn memory_window_allows_then_denies() {
        let l = limiter();
        for _ in 0..3 {
            assert!(l.is_allowed("k", 3, 60, false, "test").await);
        }
        assert!(!l.is_allowed("k", 3, 60, false, "test").await);
        l.reset("k").await;
        assert!(l.is_allowed("k", 3, 60, false, "test").await);
    }

    #[tokio::test]
    async fn refund_gives_back_one_hit_only() {
        let l = limiter();
        for _ in 0..3 {
            assert!(l.is_allowed("ip", 3, 60, false, "test").await);
        }
        l.refund("ip").await;
        assert!(l.is_allowed("ip", 3, 60, false, "test").await);
        assert!(!l.is_allowed("ip", 3, 60, false, "test").await);
    }

    #[tokio::test]
    async fn auth_fails_closed_in_production_without_redis() {
        let l = limiter();
        assert!(!l.is_allowed("k", 100, 60, true, "production").await);
        assert!(l.is_allowed("k", 100, 60, false, "production").await);
    }

    #[tokio::test]
    async fn memory_map_is_bounded() {
        let l = limiter();
        // Expired keys are swept once the map reaches MEM_SWEEP_AT.
        {
            let mut map = l.mem_hits.lock().await;
            let then = Instant::now();
            for i in 0..MEM_SWEEP_AT {
                map.insert(
                    format!("old{i}"),
                    MemEntry {
                        window: Duration::from_millis(1),
                        hits: VecDeque::from(vec![then]),
                    },
                );
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(l.is_allowed("fresh", 5, 60, false, "test").await);
        assert_eq!(l.mem_len().await, 1);
        // Live keys beyond the hard cap are trimmed too.
        {
            let mut map = l.mem_hits.lock().await;
            let now = Instant::now();
            for i in 0..MEM_MAX_KEYS {
                map.insert(
                    format!("live{i}"),
                    MemEntry {
                        window: Duration::from_secs(600),
                        hits: VecDeque::from(vec![now]),
                    },
                );
            }
        }
        assert!(l.is_allowed("another", 5, 60, false, "test").await);
        assert!(l.mem_len().await <= MEM_MAX_KEYS);
    }

    #[test]
    fn bound_window_map_sweeps_and_caps() {
        let now = Instant::now();
        let mut map: HashMap<String, Vec<Instant>> = HashMap::new();
        // Under the sweep threshold nothing is touched.
        map.insert("a".to_string(), Vec::new());
        bound_window_map(&mut map, 10, 20, |v| !v.is_empty(), |v| v.last().copied());
        assert_eq!(map.len(), 1);
        // At the threshold, empty windows go.
        for i in 0..10 {
            map.insert(format!("idle{i}"), Vec::new());
        }
        map.insert("live".to_string(), vec![now]);
        bound_window_map(&mut map, 10, 20, |v| !v.is_empty(), |v| v.last().copied());
        assert_eq!(map.len(), 1);
        assert!(map.contains_key("live"));
        // Past the hard cap, the stalest live keys go (down to cap / 2).
        for i in 0..30 {
            map.insert(format!("k{i}"), vec![now + Duration::from_millis(i)]);
        }
        bound_window_map(&mut map, 10, 20, |v| !v.is_empty(), |v| v.last().copied());
        assert_eq!(map.len(), 10);
        assert!(map.contains_key("k29"));
        assert!(!map.contains_key("live"));
    }

    #[tokio::test]
    async fn ping_without_redis_is_false_and_bounded() {
        let l = limiter();
        let start = Instant::now();
        assert!(!l.ping(Duration::from_secs(2)).await);
        assert!(start.elapsed() < Duration::from_secs(3));
        // In the cooldown the probe answers at once.
        assert!(!l.ping(Duration::from_secs(2)).await);
    }

    #[test]
    fn redis_url_is_redacted() {
        assert_eq!(
            redact_url("redis://default:hunter2@redis.internal:6379/0"),
            "redis://default:***@redis.internal:6379/0"
        );
        assert_eq!(
            redact_url("redis://localhost:6379/0"),
            "redis://localhost:6379/0"
        );
        let l = RateLimiter::new("redis://:pw@h:1/0".to_string());
        assert!(!format!("{l:?}").contains("pw"));
    }
}
