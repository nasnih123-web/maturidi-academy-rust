//! ARQ-compatible queue consumer (ADR-192): `maturidi-api-rs worker <queue>`.
//!
//! The Python workers ran `arq.Worker` (arq 0.28.0) with the per-queue
//! settings of `app/core/queues.py: QUEUES`. This module consumes the
//! same Redis keys with the same protocol, so a job enqueued by the
//! Rust bridge (`jobs.rs`, ADR-188) or by any leftover Python producer
//! is picked up unchanged, and a Python worker could still run beside
//! it during a rollout:
//!
//! - poll every 0.5 s: `ZRANGEBYSCORE <queue> -inf <now_ms> LIMIT 0
//!   <read_limit>` (`queue_read_limit = max(max_jobs * 5, 100)`);
//! - claim: `WATCH arq:in-progress:<id>`, skip when it exists or the
//!   job's score is gone / in the future, then `MULTI; PSETEX
//!   arq:in-progress:<id> <(timeout+10) s>; EXEC` (a WatchError means
//!   another worker won);
//! - run: `GET arq:job:<id>` + `INCR arq:retry:<id>` (+ `EXPIRE 88400`)
//!   in one transaction; a missing job is `job expired`; an unknown
//!   function is `function '<f>' not found`; `job_try > max_tries` is
//!   `max <n> retries exceeded` — each a failed result, exactly arq's
//!   `job_failed` / `finish_failed_job`;
//! - a job error (any `Err`) or a timeout finishes the job as failed
//!   (arq only re-runs on `Retry`/cancellation — a worker killed
//!   mid-job leaves the in-progress key to expire and the job runs
//!   again with `job_try + 1`, which is how `max_tries` bites);
//! - finish: `SET arq:result:<id> <pickle> PX 3600000` (keep_result
//!   3600 s), `DEL arq:retry:<id> arq:in-progress:<id> arq:job:<id>`,
//!   `ZREM arq:abort <id>`, `ZREM <queue> <id>`, one transaction;
//! - health: `PSETEX <queue>:health-check 3601000 "<info>"` hourly.
//!
//! Concurrency is a semaphore of `max_jobs`; each job runs under
//! `tokio::time::timeout(job_timeout)`.
//!
//! Job handlers are plain async functions registered by name in a
//! [`Registry`]; each domain module exposes a `register(&mut Registry)`
//! hook (`jobs_telegram::register`). The runtime is queue-agnostic so
//! other queues (P2's crons and loops, built in parallel) can plug in
//! their own handlers with the same hook.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value};
use tokio::sync::Semaphore;

use crate::AppState;

pub const JOB_KEY_PREFIX: &str = "arq:job:";
pub const IN_PROGRESS_KEY_PREFIX: &str = "arq:in-progress:";
pub const RESULT_KEY_PREFIX: &str = "arq:result:";
pub const RETRY_KEY_PREFIX: &str = "arq:retry:";
pub const ABORT_JOBS_SS: &str = "arq:abort";
pub const HEALTH_CHECK_SUFFIX: &str = ":health-check";

/// One queue's worker settings (`QUEUES[name]` + arq defaults).
#[derive(Debug, Clone)]
pub struct QueueSettings {
    pub name: &'static str,
    pub max_jobs: usize,
    pub max_tries: i64,
    pub job_timeout: Duration,
    pub keep_result: Duration,
    pub poll_delay: Duration,
    pub health_check_interval: Duration,
}

impl QueueSettings {
    /// `app/core/queues.py: QUEUES` — the six queues.
    pub fn for_queue(name: &str) -> Option<Self> {
        let (name, max_jobs, max_tries, timeout): (&'static str, usize, i64, u64) = match name {
            "critical" => ("critical", 10, 5, 300),
            "ai" => ("ai", 2, 3, 600),
            "media" => ("media", 4, 3, 1800),
            "telegram" => ("telegram", 4, 5, 300),
            "notifications" => ("notifications", 8, 5, 120),
            "analytics" => ("analytics", 4, 3, 120),
            _ => return None,
        };
        Some(Self {
            name,
            max_jobs,
            max_tries,
            job_timeout: Duration::from_secs(timeout),
            keep_result: Duration::from_secs(3600),
            poll_delay: Duration::from_millis(500),
            health_check_interval: Duration::from_secs(3600),
        })
    }

    /// `queue_read_limit` default: `max(max_jobs * 5, 100)`.
    pub fn read_limit(&self) -> usize {
        (self.max_jobs * 5).max(100)
    }

    /// `in_progress_timeout_s = max_timeout + 10`.
    pub fn in_progress_ms(&self) -> u64 {
        self.job_timeout.as_millis() as u64 + 10_000
    }
}

/// A decoded job: `function(*args, **kwargs)`.
#[derive(Debug, Clone)]
pub struct JobCall {
    pub job_id: String,
    pub job_try: i64,
    pub function: String,
    pub args: Vec<Value>,
    pub kwargs: Map<String, Value>,
    pub enqueue_time_ms: i64,
}

impl JobCall {
    /// A keyword argument as a string (job kwargs are JSON-ish values).
    pub fn kw_str(&self, key: &str) -> Result<String, JobError> {
        match self.kwargs.get(key) {
            Some(Value::String(s)) => Ok(s.clone()),
            Some(other) => Ok(other.to_string()),
            None => Err(JobError::new(
                "TypeError",
                format!(
                    "{}() missing required keyword argument: '{key}'",
                    self.function
                ),
            )),
        }
    }

    pub fn kw_int(&self, key: &str) -> Result<i64, JobError> {
        match self.kwargs.get(key) {
            Some(Value::Number(n)) if n.as_i64().is_some() => Ok(n.as_i64().unwrap()),
            Some(Value::String(s)) => s
                .trim()
                .parse()
                .map_err(|_| JobError::new("TypeError", format!("{key} must be an int"))),
            Some(_) => Err(JobError::new("TypeError", format!("{key} must be an int"))),
            None => Err(JobError::new(
                "TypeError",
                format!(
                    "{}() missing required keyword argument: '{key}'",
                    self.function
                ),
            )),
        }
    }
}

/// A failed job: the Python exception class name and its message.
#[derive(Debug, Clone)]
pub struct JobError {
    pub class: String,
    pub message: String,
}

impl JobError {
    pub fn new(class: &str, message: impl Into<String>) -> Self {
        Self {
            class: class.to_string(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for JobError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

impl From<crate::errors::ApiError> for JobError {
    fn from(e: crate::errors::ApiError) -> Self {
        JobError::new("APIError", e.to_string())
    }
}

pub type JobFuture = Pin<Box<dyn Future<Output = Result<Value, JobError>> + Send>>;
pub type JobHandler = Arc<dyn Fn(AppState, JobCall) -> JobFuture + Send + Sync>;

/// Function name → handler, per queue (`register_task(queue)`).
#[derive(Default, Clone)]
pub struct Registry {
    handlers: HashMap<(String, String), JobHandler>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// `@register_task(queue)` for one function.
    pub fn register<F, Fut>(&mut self, queue: &str, function: &str, f: F)
    where
        F: Fn(AppState, JobCall) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, JobError>> + Send + 'static,
    {
        let handler: JobHandler = Arc::new(move |s, c| Box::pin(f(s, c)));
        self.handlers
            .insert((queue.to_string(), function.to_string()), handler);
    }

    pub fn get(&self, queue: &str, function: &str) -> Option<JobHandler> {
        self.handlers
            .get(&(queue.to_string(), function.to_string()))
            .cloned()
    }

    /// The functions registered for `queue`, sorted (the registry probe).
    pub fn functions(&self, queue: &str) -> Vec<String> {
        let mut out: Vec<String> = self
            .handlers
            .keys()
            .filter(|(q, _)| q == queue)
            .map(|(_, f)| f.clone())
            .collect();
        out.sort();
        out
    }
}

/// Every domain's registration hook. P2's runtime adds its own here.
pub fn default_registry() -> Registry {
    let mut r = Registry::new();
    crate::jobs_telegram::register(&mut r);
    r
}

// --- pickle -------------------------------------------------------------------

pub mod pickle {
    //! The subset of Python pickle arq job payloads use: protocols 2–5,
    //! dict/tuple/list/str/bytes/int/float/bool/None, memo opcodes.
    //! Reading returns JSON values (tuples and lists both become arrays,
    //! bytes become a latin-1 string); writing emits protocol 2.

    use serde_json::{Map, Number, Value};

    #[derive(Debug)]
    pub struct PickleError(pub String);

    #[derive(Debug, Clone)]
    enum Item {
        Mark,
        Val(Value),
    }

    pub fn loads(data: &[u8]) -> Result<Value, PickleError> {
        let mut stack: Vec<Item> = Vec::new();
        let mut memo: Vec<Option<Value>> = Vec::new();
        let mut i = 0usize;
        let err = |m: &str| PickleError(m.to_string());
        let take = |i: &mut usize, n: usize| -> Result<&[u8], PickleError> {
            if *i + n > data.len() {
                return Err(PickleError("truncated pickle".to_string()));
            }
            let s = &data[*i..*i + n];
            *i += n;
            Ok(s)
        };
        fn pop_val(stack: &mut Vec<Item>) -> Result<Value, PickleError> {
            match stack.pop() {
                Some(Item::Val(v)) => Ok(v),
                _ => Err(PickleError("stack underflow".to_string())),
            }
        }
        fn pop_mark(stack: &mut Vec<Item>) -> Result<Vec<Value>, PickleError> {
            let mut items = Vec::new();
            loop {
                match stack.pop() {
                    Some(Item::Mark) => break,
                    Some(Item::Val(v)) => items.push(v),
                    None => return Err(PickleError("mark not found".to_string())),
                }
            }
            items.reverse();
            Ok(items)
        }
        fn key_of(v: &Value) -> String {
            match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            }
        }
        fn set_items(target: &mut Value, pairs: Vec<Value>) -> Result<(), PickleError> {
            let Value::Object(map) = target else {
                return Err(PickleError("SETITEMS on non-dict".to_string()));
            };
            let mut it = pairs.into_iter();
            while let Some(k) = it.next() {
                let v = it
                    .next()
                    .ok_or_else(|| PickleError("odd SETITEMS".to_string()))?;
                map.insert(key_of(&k), v);
            }
            Ok(())
        }
        loop {
            let op = *take(&mut i, 1)?.first().unwrap();
            match op {
                0x80 => {
                    take(&mut i, 1)?;
                }
                0x95 => {
                    take(&mut i, 8)?;
                }
                b'.' => break,
                b'(' => stack.push(Item::Mark),
                b'}' => stack.push(Item::Val(Value::Object(Map::new()))),
                b']' => stack.push(Item::Val(Value::Array(Vec::new()))),
                b')' => stack.push(Item::Val(Value::Array(Vec::new()))),
                b'N' => stack.push(Item::Val(Value::Null)),
                0x88 => stack.push(Item::Val(Value::Bool(true))),
                0x89 => stack.push(Item::Val(Value::Bool(false))),
                b'J' => {
                    let b = take(&mut i, 4)?;
                    let n = i32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                    stack.push(Item::Val(Value::from(n)));
                }
                b'K' => {
                    let b = take(&mut i, 1)?[0];
                    stack.push(Item::Val(Value::from(b)));
                }
                b'M' => {
                    let b = take(&mut i, 2)?;
                    stack.push(Item::Val(Value::from(u16::from_le_bytes([b[0], b[1]]))));
                }
                0x8a => {
                    let n = take(&mut i, 1)?[0] as usize;
                    let b = take(&mut i, n)?;
                    if n > 8 {
                        return Err(err("LONG1 too large"));
                    }
                    let mut buf = if b.last().is_some_and(|x| x & 0x80 != 0) {
                        [0xffu8; 8]
                    } else {
                        [0u8; 8]
                    };
                    buf[..n].copy_from_slice(b);
                    stack.push(Item::Val(Value::from(i64::from_le_bytes(buf))));
                }
                b'G' => {
                    let b = take(&mut i, 8)?;
                    let f = f64::from_be_bytes(b.try_into().unwrap());
                    stack.push(Item::Val(
                        Number::from_f64(f)
                            .map(Value::Number)
                            .unwrap_or(Value::Null),
                    ));
                }
                b'X' | 0x8c | 0x8d => {
                    let n = match op {
                        b'X' => {
                            let b = take(&mut i, 4)?;
                            u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize
                        }
                        0x8c => take(&mut i, 1)?[0] as usize,
                        _ => {
                            let b = take(&mut i, 8)?;
                            u64::from_le_bytes(b.try_into().unwrap()) as usize
                        }
                    };
                    let s = take(&mut i, n)?;
                    let s = String::from_utf8(s.to_vec()).map_err(|_| err("bad utf-8"))?;
                    stack.push(Item::Val(Value::String(s)));
                }
                b'C' | b'B' | 0x8e => {
                    let n = match op {
                        b'C' => take(&mut i, 1)?[0] as usize,
                        b'B' => {
                            let b = take(&mut i, 4)?;
                            u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize
                        }
                        _ => {
                            let b = take(&mut i, 8)?;
                            u64::from_le_bytes(b.try_into().unwrap()) as usize
                        }
                    };
                    let s = take(&mut i, n)?;
                    stack.push(Item::Val(Value::String(
                        s.iter().map(|&c| c as char).collect(),
                    )));
                }
                b't' => {
                    let items = pop_mark(&mut stack)?;
                    stack.push(Item::Val(Value::Array(items)));
                }
                0x85 | 0x86 | 0x87 => {
                    let n = (op - 0x84) as usize;
                    let mut items = Vec::with_capacity(n);
                    for _ in 0..n {
                        items.push(pop_val(&mut stack)?);
                    }
                    items.reverse();
                    stack.push(Item::Val(Value::Array(items)));
                }
                b'l' => {
                    let items = pop_mark(&mut stack)?;
                    stack.push(Item::Val(Value::Array(items)));
                }
                b'd' => {
                    let items = pop_mark(&mut stack)?;
                    let mut v = Value::Object(Map::new());
                    set_items(&mut v, items)?;
                    stack.push(Item::Val(v));
                }
                b's' => {
                    let v = pop_val(&mut stack)?;
                    let k = pop_val(&mut stack)?;
                    match stack.last_mut() {
                        Some(Item::Val(target)) => set_items(target, vec![k, v])?,
                        _ => return Err(err("SETITEM without dict")),
                    }
                }
                b'u' => {
                    let items = pop_mark(&mut stack)?;
                    match stack.last_mut() {
                        Some(Item::Val(target)) => set_items(target, items)?,
                        _ => return Err(err("SETITEMS without dict")),
                    }
                }
                b'a' => {
                    let v = pop_val(&mut stack)?;
                    match stack.last_mut() {
                        Some(Item::Val(Value::Array(a))) => a.push(v),
                        _ => return Err(err("APPEND without list")),
                    }
                }
                b'e' => {
                    let items = pop_mark(&mut stack)?;
                    match stack.last_mut() {
                        Some(Item::Val(Value::Array(a))) => a.extend(items),
                        _ => return Err(err("APPENDS without list")),
                    }
                }
                0x94 => {
                    let top = match stack.last() {
                        Some(Item::Val(v)) => v.clone(),
                        _ => return Err(err("MEMOIZE without value")),
                    };
                    memo.push(Some(top));
                }
                b'q' | b'r' => {
                    let idx = if op == b'q' {
                        take(&mut i, 1)?[0] as usize
                    } else {
                        let b = take(&mut i, 4)?;
                        u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize
                    };
                    let top = match stack.last() {
                        Some(Item::Val(v)) => v.clone(),
                        _ => return Err(err("PUT without value")),
                    };
                    if memo.len() <= idx {
                        memo.resize(idx + 1, None);
                    }
                    memo[idx] = Some(top);
                }
                b'h' | b'j' => {
                    let idx = if op == b'h' {
                        take(&mut i, 1)?[0] as usize
                    } else {
                        let b = take(&mut i, 4)?;
                        u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize
                    };
                    let v = memo
                        .get(idx)
                        .cloned()
                        .flatten()
                        .ok_or_else(|| err("bad memo index"))?;
                    stack.push(Item::Val(v));
                }
                other => {
                    return Err(PickleError(format!(
                        "unsupported pickle opcode 0x{other:02x}"
                    )))
                }
            }
        }
        pop_val(&mut stack)
    }

    fn w_str(out: &mut Vec<u8>, s: &str) {
        out.push(b'X');
        out.extend_from_slice(&(s.len() as u32).to_le_bytes());
        out.extend_from_slice(s.as_bytes());
    }

    fn w_int(out: &mut Vec<u8>, n: i64) {
        if let Ok(small) = i32::try_from(n) {
            out.push(b'J');
            out.extend_from_slice(&small.to_le_bytes());
            return;
        }
        let mut bytes = n.to_le_bytes().to_vec();
        while bytes.len() > 1 {
            let last = bytes[bytes.len() - 1];
            let prev_sign = bytes[bytes.len() - 2] & 0x80;
            if (last == 0x00 && prev_sign == 0) || (last == 0xff && prev_sign != 0) {
                bytes.pop();
            } else {
                break;
            }
        }
        out.push(0x8a);
        out.push(bytes.len() as u8);
        out.extend_from_slice(&bytes);
    }

    /// Write a JSON value as a pickle (arrays as tuples when `tuple`).
    pub fn write_value(out: &mut Vec<u8>, v: &Value, tuple: bool) {
        match v {
            Value::Null => out.push(b'N'),
            Value::Bool(true) => out.push(0x88),
            Value::Bool(false) => out.push(0x89),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    w_int(out, i);
                } else {
                    out.push(b'G');
                    out.extend_from_slice(&n.as_f64().unwrap_or(0.0).to_be_bytes());
                }
            }
            Value::String(s) => w_str(out, s),
            Value::Array(a) => {
                if tuple {
                    out.push(b'(');
                    for x in a {
                        write_value(out, x, false);
                    }
                    out.push(b't');
                } else {
                    out.push(b']');
                    if !a.is_empty() {
                        out.push(b'(');
                        for x in a {
                            write_value(out, x, false);
                        }
                        out.push(b'e');
                    }
                }
            }
            Value::Object(m) => {
                out.push(b'}');
                if !m.is_empty() {
                    out.push(b'(');
                    for (k, x) in m {
                        w_str(out, k);
                        write_value(out, x, false);
                    }
                    out.push(b'u');
                }
            }
        }
    }

    /// A Python exception instance: `<module>.<class>(message)`.
    pub fn write_exception(out: &mut Vec<u8>, module: &str, class: &str, message: &str) {
        out.push(b'c');
        out.extend_from_slice(module.as_bytes());
        out.push(b'\n');
        out.extend_from_slice(class.as_bytes());
        out.push(b'\n');
        out.push(b'(');
        w_str(out, message);
        out.push(b't');
        out.push(b'R');
    }

    pub enum ResultValue<'a> {
        Ok(&'a Value),
        /// (module, class, message)
        Err(&'a str, &'a str, &'a str),
    }

    /// `arq.jobs.serialize_result` — `{t, f, a, k, et, s, r, st, ft, q, id}`.
    #[allow(clippy::too_many_arguments)]
    pub fn serialize_result(
        function: &str,
        args: &[Value],
        kwargs: &Map<String, Value>,
        job_try: i64,
        enqueue_time_ms: i64,
        success: bool,
        result: ResultValue<'_>,
        start_ms: i64,
        finished_ms: i64,
        queue_name: &str,
        job_id: &str,
    ) -> Vec<u8> {
        let mut out = vec![0x80, 2, b'}', b'('];
        w_str(&mut out, "t");
        w_int(&mut out, job_try);
        w_str(&mut out, "f");
        w_str(&mut out, function);
        w_str(&mut out, "a");
        write_value(&mut out, &Value::Array(args.to_vec()), true);
        w_str(&mut out, "k");
        write_value(&mut out, &Value::Object(kwargs.clone()), false);
        w_str(&mut out, "et");
        w_int(&mut out, enqueue_time_ms);
        w_str(&mut out, "s");
        out.push(if success { 0x88 } else { 0x89 });
        w_str(&mut out, "r");
        match result {
            ResultValue::Ok(v) => write_value(&mut out, v, false),
            ResultValue::Err(m, c, msg) => write_exception(&mut out, m, c, msg),
        }
        w_str(&mut out, "st");
        w_int(&mut out, start_ms);
        w_str(&mut out, "ft");
        w_int(&mut out, finished_ms);
        w_str(&mut out, "q");
        w_str(&mut out, queue_name);
        w_str(&mut out, "id");
        w_str(&mut out, job_id);
        out.push(b'u');
        out.push(b'.');
        out
    }
}

/// `deserialize_job_raw` — `(f, a, k, t, et)` out of the job pickle.
pub fn decode_job(job_id: &str, raw: &[u8]) -> Result<JobCall, JobError> {
    let v = pickle::loads(raw).map_err(|e| {
        JobError::new(
            "DeserializationError",
            format!("unable to deserialize job: {}", e.0),
        )
    })?;
    let bad = || JobError::new("DeserializationError", "unable to deserialize job");
    let obj = v.as_object().ok_or_else(bad)?;
    let function = obj
        .get("f")
        .and_then(Value::as_str)
        .ok_or_else(bad)?
        .to_string();
    let args = match obj.get("a") {
        Some(Value::Array(a)) => a.clone(),
        _ => Vec::new(),
    };
    let kwargs = match obj.get("k") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    let enqueue_try = obj.get("t").and_then(Value::as_i64).unwrap_or(0);
    let et = obj.get("et").and_then(Value::as_i64).unwrap_or(0);
    Ok(JobCall {
        job_id: job_id.to_string(),
        job_try: enqueue_try,
        function,
        args,
        kwargs,
        enqueue_time_ms: et,
    })
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// One worker process for one queue.
pub struct Worker {
    pub state: AppState,
    pub settings: QueueSettings,
    pub registry: Registry,
    client: redis::Client,
}

#[derive(Default)]
struct Counters {
    complete: std::sync::atomic::AtomicU64,
    failed: std::sync::atomic::AtomicU64,
    retried: std::sync::atomic::AtomicU64,
}

impl Worker {
    pub fn new(
        state: AppState,
        settings: QueueSettings,
        registry: Registry,
    ) -> Result<Self, String> {
        let client = redis::Client::open(state.config.redis_url.as_str())
            .map_err(|e| format!("redis url: {e}"))?;
        Ok(Self {
            state,
            settings,
            registry,
            client,
        })
    }

    async fn conn(&self) -> redis::RedisResult<redis::aio::MultiplexedConnection> {
        self.client.get_multiplexed_async_connection().await
    }

    /// Claim one job id (arq `start_jobs`): the job's score when this
    /// worker now owns it. arq WATCHes the in-progress key and sets it
    /// in MULTI/EXEC; `SET NX PX` on that same key gives the same
    /// exclusivity in one command (a second claimer gets nil).
    async fn claim(&self, job_id: &str) -> redis::RedisResult<Option<i64>> {
        let mut c = self.client.get_multiplexed_async_connection().await?;
        let in_progress = format!("{IN_PROGRESS_KEY_PREFIX}{job_id}");
        // Optimistic check-then-set: SET NX gives the same exclusivity
        // as WATCH/MULTI on the in-progress key.
        let score: Option<f64> = redis::cmd("ZSCORE")
            .arg(self.settings.name)
            .arg(job_id)
            .query_async(&mut c)
            .await?;
        let Some(score) = score else { return Ok(None) };
        if score as i64 > now_ms() {
            return Ok(None);
        }
        let set: Option<String> = redis::cmd("SET")
            .arg(&in_progress)
            .arg(b"1".as_slice())
            .arg("NX")
            .arg("PX")
            .arg(self.settings.in_progress_ms())
            .query_async(&mut c)
            .await?;
        if set.is_none() {
            return Ok(None);
        }
        Ok(Some(score as i64))
    }

    /// arq `finish_failed_job`.
    async fn finish_failed(&self, job_id: &str, result: Option<Vec<u8>>) -> redis::RedisResult<()> {
        let mut c = self.conn().await?;
        let mut p = redis::pipe();
        p.atomic()
            .cmd("DEL")
            .arg(format!("{RETRY_KEY_PREFIX}{job_id}"))
            .arg(format!("{IN_PROGRESS_KEY_PREFIX}{job_id}"))
            .arg(format!("{JOB_KEY_PREFIX}{job_id}"))
            .ignore()
            .cmd("ZREM")
            .arg(ABORT_JOBS_SS)
            .arg(job_id)
            .ignore()
            .cmd("ZREM")
            .arg(self.settings.name)
            .arg(job_id)
            .ignore();
        if let Some(r) = result {
            p.cmd("SET")
                .arg(format!("{RESULT_KEY_PREFIX}{job_id}"))
                .arg(r)
                .arg("PX")
                .arg(self.settings.keep_result.as_millis() as u64)
                .ignore();
        }
        p.query_async::<()>(&mut c).await
    }

    /// arq `finish_job` with `finish=True`.
    async fn finish(&self, job_id: &str, result: Vec<u8>) -> redis::RedisResult<()> {
        let mut c = self.conn().await?;
        redis::pipe()
            .atomic()
            .cmd("SET")
            .arg(format!("{RESULT_KEY_PREFIX}{job_id}"))
            .arg(result)
            .arg("PX")
            .arg(self.settings.keep_result.as_millis() as u64)
            .ignore()
            .cmd("ZREM")
            .arg(ABORT_JOBS_SS)
            .arg(job_id)
            .ignore()
            .cmd("ZREM")
            .arg(self.settings.name)
            .arg(job_id)
            .ignore()
            .cmd("DEL")
            .arg(format!("{IN_PROGRESS_KEY_PREFIX}{job_id}"))
            .arg(format!("{RETRY_KEY_PREFIX}{job_id}"))
            .arg(format!("{JOB_KEY_PREFIX}{job_id}"))
            .ignore()
            .query_async::<()>(&mut c)
            .await
    }

    /// arq `run_job` for one claimed id.
    async fn run_job(&self, job_id: String, counters: &Counters) {
        use std::sync::atomic::Ordering::Relaxed;
        let start_ms = now_ms();
        let q = self.settings.name;
        let fetched: redis::RedisResult<(Option<Vec<u8>>, i64)> = async {
            let mut c = self.conn().await?;
            let (v, t, _): (Option<Vec<u8>>, i64, i64) = redis::pipe()
                .atomic()
                .cmd("GET")
                .arg(format!("{JOB_KEY_PREFIX}{job_id}"))
                .cmd("INCR")
                .arg(format!("{RETRY_KEY_PREFIX}{job_id}"))
                .cmd("EXPIRE")
                .arg(format!("{RETRY_KEY_PREFIX}{job_id}"))
                .arg(88400)
                .query_async(&mut c)
                .await?;
            Ok((v, t))
        }
        .await;
        let (raw, mut job_try) = match fetched {
            Ok(x) => x,
            Err(e) => {
                tracing::error!("worker {q}: redis error reading job {job_id}: {e}");
                return;
            }
        };
        let empty = Map::new();
        let fail = |function: &str,
                    args: &[Value],
                    kwargs: &Map<String, Value>,
                    job_try: i64,
                    et: i64,
                    class: &str,
                    msg: &str| {
            pickle::serialize_result(
                function,
                args,
                kwargs,
                job_try,
                et,
                false,
                pickle::ResultValue::Err("arq.worker", class, msg),
                start_ms,
                now_ms(),
                q,
                &job_id,
            )
        };
        let Some(raw) = raw else {
            tracing::warn!("job {job_id} expired");
            counters.failed.fetch_add(1, Relaxed);
            let r = fail(
                "<unknown>",
                &[],
                &empty,
                job_try,
                0,
                "JobExecutionFailed",
                "job expired",
            );
            let _ = self.finish_failed(&job_id, Some(r)).await;
            return;
        };
        let call = match decode_job(&job_id, &raw) {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("deserializing job {job_id} failed: {e}");
                counters.failed.fetch_add(1, Relaxed);
                let r = fail(
                    "<unknown>",
                    &[],
                    &empty,
                    job_try,
                    0,
                    "JobExecutionFailed",
                    &e.message,
                );
                let _ = self.finish_failed(&job_id, Some(r)).await;
                return;
            }
        };
        let Some(handler) = self.registry.get(q, &call.function) else {
            tracing::warn!("job {job_id}, function {:?} not found", call.function);
            counters.failed.fetch_add(1, Relaxed);
            let msg = format!("function '{}' not found", call.function);
            let r = fail(
                &call.function,
                &call.args,
                &call.kwargs,
                job_try,
                call.enqueue_time_ms,
                "JobExecutionFailed",
                &msg,
            );
            let _ = self.finish_failed(&job_id, Some(r)).await;
            return;
        };
        if call.job_try > job_try {
            job_try = call.job_try;
            if let Ok(mut c) = self.conn().await {
                let _: redis::RedisResult<()> = redis::cmd("SETEX")
                    .arg(format!("{RETRY_KEY_PREFIX}{job_id}"))
                    .arg(88400)
                    .arg(job_try.to_string())
                    .query_async(&mut c)
                    .await;
            }
        }
        let ref_ = format!("{job_id}:{}", call.function);
        if job_try > self.settings.max_tries {
            tracing::warn!("{ref_} max retries {} exceeded", self.settings.max_tries);
            counters.failed.fetch_add(1, Relaxed);
            let msg = format!("max {} retries exceeded", self.settings.max_tries);
            let r = fail(
                &call.function,
                &call.args,
                &call.kwargs,
                job_try,
                call.enqueue_time_ms,
                "JobExecutionFailed",
                &msg,
            );
            let _ = self.finish_failed(&job_id, Some(r)).await;
            return;
        }
        let mut call = call;
        call.job_try = job_try;
        tracing::info!("→ {ref_} try={job_try}");
        let started = now_ms();
        let outcome = tokio::time::timeout(
            self.settings.job_timeout,
            handler(self.state.clone(), call.clone()),
        )
        .await;
        let finished = now_ms();
        let bytes = match &outcome {
            Ok(Ok(value)) => {
                counters.complete.fetch_add(1, Relaxed);
                tracing::info!("← {ref_} ● ok ({} ms)", finished - started);
                pickle::serialize_result(
                    &call.function,
                    &call.args,
                    &call.kwargs,
                    job_try,
                    call.enqueue_time_ms,
                    true,
                    pickle::ResultValue::Ok(value),
                    started,
                    finished,
                    q,
                    &job_id,
                )
            }
            Ok(Err(e)) => {
                counters.failed.fetch_add(1, Relaxed);
                tracing::error!("! {ref_} failed, {e}");
                pickle::serialize_result(
                    &call.function,
                    &call.args,
                    &call.kwargs,
                    job_try,
                    call.enqueue_time_ms,
                    false,
                    pickle::ResultValue::Err("builtins", "RuntimeError", &e.to_string()),
                    started,
                    finished,
                    q,
                    &job_id,
                )
            }
            Err(_) => {
                counters.failed.fetch_add(1, Relaxed);
                tracing::error!("! {ref_} failed, TimeoutError");
                pickle::serialize_result(
                    &call.function,
                    &call.args,
                    &call.kwargs,
                    job_try,
                    call.enqueue_time_ms,
                    false,
                    pickle::ResultValue::Err("builtins", "TimeoutError", ""),
                    started,
                    finished,
                    q,
                    &job_id,
                )
            }
        };
        if let Err(e) = self.finish(&job_id, bytes).await {
            tracing::error!("worker {q}: redis error finishing {job_id}: {e}");
        }
    }

    async fn record_health(&self, counters: &Counters, ongoing: usize) {
        use std::sync::atomic::Ordering::Relaxed;
        let Ok(mut c) = self.conn().await else { return };
        let queued: i64 = redis::cmd("ZCARD")
            .arg(self.settings.name)
            .query_async(&mut c)
            .await
            .unwrap_or(0);
        let info = format!(
            "{} j_complete={} j_failed={} j_retried={} j_ongoing={} queued={}",
            chrono::Local::now().format("%b-%d %H:%M:%S"),
            counters.complete.load(Relaxed),
            counters.failed.load(Relaxed),
            counters.retried.load(Relaxed),
            ongoing,
            queued
        );
        let _: redis::RedisResult<()> = redis::cmd("PSETEX")
            .arg(format!("{}{HEALTH_CHECK_SUFFIX}", self.settings.name))
            .arg(self.settings.health_check_interval.as_millis() as u64 + 1000)
            .arg(info)
            .query_async(&mut c)
            .await;
    }

    /// Poll once and start every claimable job (bounded by `max_jobs`).
    /// Returns the number of jobs started.
    pub async fn poll_once(
        self: &Arc<Self>,
        sem: &Arc<Semaphore>,
        tasks: &mut tokio::task::JoinSet<()>,
        counters: &Arc<Counters>,
    ) -> usize {
        let ids: Vec<String> = match self.conn().await {
            Ok(mut c) => redis::cmd("ZRANGEBYSCORE")
                .arg(self.settings.name)
                .arg("-inf")
                .arg(now_ms())
                .arg("LIMIT")
                .arg(0)
                .arg(self.settings.read_limit())
                .query_async(&mut c)
                .await
                .unwrap_or_default(),
            Err(e) => {
                tracing::warn!("worker {}: redis unavailable: {e}", self.settings.name);
                return 0;
            }
        };
        let mut started = 0;
        for id in ids {
            let Ok(permit) = sem.clone().try_acquire_owned() else {
                break;
            };
            match self.claim(&id).await {
                Ok(Some(_score)) => {
                    let me = self.clone();
                    let counters = counters.clone();
                    tasks.spawn(async move {
                        me.run_job(id, &counters).await;
                        drop(permit);
                    });
                    started += 1;
                }
                Ok(None) => drop(permit),
                Err(e) => {
                    drop(permit);
                    tracing::warn!("worker {}: claim {id} failed: {e}", self.settings.name);
                }
            }
        }
        started
    }

    /// Run until `shutdown` resolves (SIGTERM/SIGINT in `main`), then
    /// wait for the running jobs.
    pub async fn run(self, shutdown: impl Future<Output = ()>) {
        let me = Arc::new(self);
        let sem = Arc::new(Semaphore::new(me.settings.max_jobs));
        let counters = Arc::new(Counters::default());
        let mut tasks = tokio::task::JoinSet::new();
        tracing::info!(
            "worker {} started: functions {:?}, max_jobs={}, max_tries={}, timeout={}s",
            me.settings.name,
            me.registry.functions(me.settings.name),
            me.settings.max_jobs,
            me.settings.max_tries,
            me.settings.job_timeout.as_secs()
        );
        let mut last_health: Option<std::time::Instant> = None;
        tokio::pin!(shutdown);
        loop {
            while tasks.try_join_next().is_some() {}
            me.poll_once(&sem, &mut tasks, &counters).await;
            if last_health.is_none_or(|t| t.elapsed() >= me.settings.health_check_interval) {
                me.record_health(&counters, tasks.len()).await;
                last_health = Some(std::time::Instant::now());
            }
            tokio::select! {
                _ = &mut shutdown => break,
                _ = tokio::time::sleep(me.settings.poll_delay) => {}
            }
        }
        tracing::info!(
            "worker {} shutting down, waiting for {} job(s)",
            me.settings.name,
            tasks.len()
        );
        while tasks.join_next().await.is_some() {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_the_bridge_pickle() {
        let raw = crate::jobs::serialize_job(
            "telegram_publish_message",
            &[],
            &[("published_id", crate::jobs::ArqArg::Str("abc".into()))],
            1_700_000_000_000,
        );
        let call = decode_job("j1", &raw).unwrap();
        assert_eq!(call.function, "telegram_publish_message");
        assert_eq!(call.kwargs.get("published_id"), Some(&json!("abc")));
        assert_eq!(call.enqueue_time_ms, 1_700_000_000_000);
        assert_eq!(call.job_try, 0);
    }

    #[test]
    fn reads_python_protocol4_pickle() {
        // pickle.dumps({'t': None, 'f': 'telegram_import_channel', 'a': (),
        //   'k': {'channel': '@c', 'limit': 10, 'actor_id': 'u'}, 'et': 1700000000000})
        let raw: &[u8] = b"\x80\x04\x95j\x00\x00\x00\x00\x00\x00\x00}\x94(\x8c\x01t\x94N\x8c\x01f\x94\x8c\x17telegram_import_channel\x94\x8c\x01a\x94)\x8c\x01k\x94}\x94(\x8c\x07channel\x94\x8c\x02@c\x94\x8c\x05limit\x94K\x0a\x8c\x08actor_id\x94\x8c\x01u\x94u\x8c\x02et\x94\x8a\x06\x00h\xe5\xcf\x8b\x01u.";
        let call = decode_job("j2", raw).unwrap();
        assert_eq!(call.function, "telegram_import_channel");
        assert_eq!(call.kwargs.get("limit"), Some(&json!(10)));
        assert_eq!(call.kwargs.get("channel"), Some(&json!("@c")));
        assert_eq!(call.enqueue_time_ms, 1_700_000_000_000);
    }

    #[test]
    fn result_pickle_round_trips() {
        let mut k = Map::new();
        k.insert("published_id".into(), json!("x"));
        let bytes = pickle::serialize_result(
            "f",
            &[],
            &k,
            1,
            5,
            true,
            pickle::ResultValue::Ok(&json!({"status": "sent", "n": 3, "ok": true, "e": null})),
            6,
            7,
            "telegram",
            "id1",
        );
        let v = pickle::loads(&bytes).unwrap();
        assert_eq!(v["s"], json!(true));
        assert_eq!(v["r"]["status"], json!("sent"));
        assert_eq!(v["q"], json!("telegram"));
        assert_eq!(v["k"]["published_id"], json!("x"));
    }

    #[test]
    fn telegram_settings_match_queues_py() {
        let s = QueueSettings::for_queue("telegram").unwrap();
        assert_eq!(s.max_jobs, 4);
        assert_eq!(s.max_tries, 5);
        assert_eq!(s.job_timeout, Duration::from_secs(300));
        assert_eq!(s.in_progress_ms(), 310_000);
        assert_eq!(s.read_limit(), 100);
        assert!(QueueSettings::for_queue("nope").is_none());
    }
}
