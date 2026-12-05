//! The one ARQ-compatible consumer of the Rust binary (ADR-190, ADR-192,
//! ADR-194; unified in the wave-1 integration): every Rust-served queue
//! — `notifications` + `analytics` (crons), `telegram` and `ai` (plain
//! functions) — runs on this module. It replaces `python -m app.worker
//! <queue>`; the Redis keys, scores, TTLs and pickles are arq 0.28.0's
//! (read from the released wheel), so a Python arq client or worker
//! sharing the Redis sees the same state:
//!
//! - poll every 0.5 s: `ZRANGEBYSCORE <queue> -inf <now_ms> LIMIT 0
//!   <queue_read_limit>` (`max(max_jobs * 5, 100)`), at most `max_jobs`
//!   running at once (a semaphore);
//! - claim: `arq:in-progress:<id>` must not exist and the job's score
//!   must be due, then `PSETEX arq:in-progress:<id> <timeout+10 s> 1` —
//!   arq does this with WATCH/MULTI; here one Lua script (atomic, and it
//!   invalidates a concurrent Python WATCH the same way);
//! - run: `MULTI GET arq:job:<id>; INCR arq:retry:<id>; EXPIRE … 88400`,
//!   unpickle `{t,f,a,k,et}` ([`crate::pickle`], the only pickle codec),
//!   look the function up — a cron of [`cron_specs`] or a job of the
//!   [`Registry`] (`@register_task(queue)`: [`default_registry`] holds
//!   `jobs_telegram` and `jobs_ai`) — enforce `max_tries` (crons: 1,
//!   functions: the queue's) and `job_timeout`;
//! - finish: crons keep `arq:in-progress:<id>` for 60 s
//!   (`keep_cronjob_progress`) and keep no result (`keep_result=0`);
//!   functions store `arq:result:<id>` (`{t,f,a,k,et,s,r,st,ft,q,id}`)
//!   for 3600 s, success or raised exception; both delete
//!   `arq:retry:`/`arq:job:` and `ZREM arq:abort` + `ZREM <queue>`; a
//!   job that cannot run (expired, unknown function, bad pickle, max
//!   tries) gets a `JobExecutionFailed` result like `finish_failed_job`;
//! - health: `PSETEX <queue>:health-check 3601000 "<Mon-DD HH:MM:SS>
//!   j_complete=… j_failed=… j_retried=… j_ongoing=… queued=…"` hourly;
//! - crons: `next_cron` of `arq/cron.py` (second=0,
//!   microsecond=123456, UTC — the containers' system zone), enqueued
//!   with `_job_id = "<name>:<unix_ms(next_run)>"` (unique) and
//!   `_defer_until` while in the future. Only the leader schedules:
//!   `pg_try_advisory_lock` on a dedicated Postgres session (SQLite =
//!   single node, always leader). The job id still dedupes, as in arq;
//! - shutdown (SIGTERM/SIGINT): stop polling, let running jobs finish
//!   within their timeout.
//!
//! Entry points: [`run`] (`maturidi-api-rs worker <queue>`, one queue,
//! consumer only) and `worker::run` (`maturidi-api-rs worker`, the full
//! background runtime: dispatcher + `WORKER_QUEUES` + maintenance).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::{NaiveDateTime, Timelike, Utc};
use redis::aio::ConnectionManager;
use serde_json::{Map, Value};
use tokio::sync::Semaphore;

use crate::db::Db;
use crate::pickle::{self, Pv};
use crate::{AppState, Config};

pub const JOB_KEY_PREFIX: &str = "arq:job:";
pub const IN_PROGRESS_KEY_PREFIX: &str = "arq:in-progress:";
pub const RESULT_KEY_PREFIX: &str = "arq:result:";
pub const RETRY_KEY_PREFIX: &str = "arq:retry:";
pub const ABORT_JOBS_SS: &str = "arq:abort";
pub const HEALTH_CHECK_SUFFIX: &str = ":health-check";
pub const KEEP_CRONJOB_PROGRESS_MS: i64 = 60_000;
pub const EXPIRES_EXTRA_MS: i64 = 86_400_000;
pub const KEEP_RESULT_MS: i64 = 3_600_000;
pub const HEALTH_CHECK_INTERVAL_S: u64 = 3600;
pub const POLL_DELAY: Duration = Duration::from_millis(500);
/// Advisory-lock key for the cron leader ("MATUCRON").
pub const LEADER_LOCK_KEY: i64 = 0x4d41_5455_4352_4f4e;

/// One queue's WorkerSettings (`app/core/queues.py: QUEUES`).
#[derive(Debug, Clone, Copy)]
pub struct QueueSpec {
    pub name: &'static str,
    pub max_jobs: usize,
    pub max_tries: i64,
    pub job_timeout_s: u64,
}

pub const NOTIFICATIONS: QueueSpec = QueueSpec {
    name: "notifications",
    max_jobs: 8,
    max_tries: 5,
    job_timeout_s: 120,
};
pub const ANALYTICS: QueueSpec = QueueSpec {
    name: "analytics",
    max_jobs: 4,
    max_tries: 3,
    job_timeout_s: 120,
};
pub const CRITICAL: QueueSpec = QueueSpec {
    name: "critical",
    max_jobs: 10,
    max_tries: 5,
    job_timeout_s: 300,
};
pub const AI: QueueSpec = QueueSpec {
    name: "ai",
    max_jobs: 2,
    max_tries: 3,
    job_timeout_s: 600,
};
pub const MEDIA: QueueSpec = QueueSpec {
    name: "media",
    max_jobs: 4,
    max_tries: 3,
    job_timeout_s: 1800,
};
pub const TELEGRAM: QueueSpec = QueueSpec {
    name: "telegram",
    max_jobs: 4,
    max_tries: 5,
    job_timeout_s: 300,
};

impl QueueSpec {
    /// `QUEUES[name]` — all six queues of `app/core/queues.py`.
    pub fn for_queue(name: &str) -> Option<Self> {
        [CRITICAL, AI, MEDIA, TELEGRAM, NOTIFICATIONS, ANALYTICS]
            .into_iter()
            .find(|q| q.name == name)
    }

    /// arq's `queue_read_limit` default: `max(max_jobs * 5, 100)`.
    pub fn read_limit(&self) -> usize {
        (self.max_jobs * 5).max(100)
    }
}

// --- plain function jobs (`@register_task(queue)`) ------------------------------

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
            Some(Value::Number(n)) if n.as_i64().is_some() => Ok(n.as_i64().unwrap_or_default()),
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

    /// The plain functions registered for `queue`, sorted.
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

/// `jobs_ai`'s registration hook ([`crate::jobs_ai::JobRegistrar`])
/// lands in the same registry: its `JobError { kind, message }` becomes
/// this module's `{ class, message }`.
impl crate::jobs_ai::JobRegistrar for Registry {
    fn register(&mut self, spec: crate::jobs_ai::JobSpec) {
        let run = spec.run;
        Registry::register(self, spec.queue, spec.name, move |state, call: JobCall| {
            let fut = run(state, call.args, call.kwargs);
            async move { fut.await.map_err(|e| JobError::new(&e.kind, e.message)) }
        });
    }
}

/// Every domain's registration hook: telegram (ADR-192) and ai
/// (ADR-194). The notifications/analytics queues register crons only
/// ([`cron_specs`]).
pub fn default_registry() -> Registry {
    let mut r = Registry::new();
    crate::jobs_telegram::register(&mut r);
    crate::jobs_ai::register(&mut r);
    r
}

/// Everything `queue` serves: its crons and its plain functions, sorted
/// (the registry probe; empty = arq refuses to start).
pub fn queue_functions(queue: &str, registry: &Registry) -> Vec<String> {
    let mut out: Vec<String> = cron_specs()
        .into_iter()
        .filter(|c| c.queue == queue)
        .map(|c| c.name.to_string())
        .collect();
    out.extend(registry.functions(queue));
    out.sort();
    out
}

/// The cron functions the notifications/analytics queues register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CronFn {
    IslamicCalendarDaily,
    TaskDueSoon,
    BuildStatusSync,
}

/// `arq.cron(...)` as registered by `@register_cron` (unique=True,
/// max_tries=1, keep_result=0, run_at_startup=False).
#[derive(Debug, Clone)]
pub struct CronSpec {
    pub name: &'static str,
    pub queue: &'static str,
    pub func: CronFn,
    pub hour: Option<Vec<u32>>,
    pub minute: Option<Vec<u32>>,
}

pub fn cron_specs() -> Vec<CronSpec> {
    vec![
        CronSpec {
            name: "islamic-calendar-daily",
            queue: "notifications",
            func: CronFn::IslamicCalendarDaily,
            hour: Some(vec![0]),
            minute: Some(vec![5]),
        },
        CronSpec {
            name: "task-due-soon",
            queue: "notifications",
            func: CronFn::TaskDueSoon,
            hour: Some(vec![0, 6, 12, 18]),
            minute: Some(vec![0]),
        },
        CronSpec {
            name: "build-status-sync",
            queue: "analytics",
            func: CronFn::BuildStatusSync,
            hour: None,
            minute: Some((0..60).step_by(2).collect()),
        },
    ]
}

// --- arq/cron.py: next_cron -------------------------------------------------

const CRON_SECOND: u32 = 0;
const CRON_MICROSECOND: i64 = 123_456;

fn micro(dt: &NaiveDateTime) -> i64 {
    (dt.nanosecond() / 1000) as i64
}

/// `_get_next_dt(dt, options)` for options month=day=weekday=None,
/// hour/minute as given, second=0, microsecond=123456.
fn get_next_dt(dt: NaiveDateTime, spec: &CronSpec) -> Option<NaiveDateTime> {
    let us = |n: i64| chrono::Duration::microseconds(n);
    let micro_adj = (micro(&dt) - CRON_MICROSECOND).max(0);
    if let Some(hours) = &spec.hour {
        if !hours.contains(&dt.hour()) {
            return Some(
                dt + chrono::Duration::hours(1)
                    - chrono::Duration::minutes(dt.minute() as i64)
                    - chrono::Duration::seconds(dt.second() as i64)
                    - us(micro_adj),
            );
        }
    }
    if let Some(minutes) = &spec.minute {
        if !minutes.contains(&dt.minute()) {
            return Some(
                dt + chrono::Duration::minutes(1)
                    - chrono::Duration::seconds(dt.second() as i64)
                    - us(micro_adj),
            );
        }
    }
    if dt.second() != CRON_SECOND {
        return Some(dt + chrono::Duration::seconds(1) - us(micro_adj));
    }
    if micro(&dt) != CRON_MICROSECOND {
        return Some(dt + us(CRON_MICROSECOND - micro(&dt)));
    }
    None
}

/// `next_cron(previous_dt, ...)`.
pub fn next_cron(previous: NaiveDateTime, spec: &CronSpec) -> NaiveDateTime {
    let mut dt = previous + chrono::Duration::seconds(1);
    while let Some(next) = get_next_dt(dt, spec) {
        dt = next;
    }
    dt
}

/// `to_unix_ms(dt)` = `int(round(dt.timestamp() * 1000))`.
pub fn to_unix_ms(dt: &NaiveDateTime) -> i64 {
    let t = dt.and_utc();
    let us = t.timestamp() as i128 * 1_000_000 + micro(dt) as i128;
    // round half to even like Python's round()
    let q = us / 1000;
    let r = us % 1000;
    let q = if r > 500 || (r == 500 && q % 2 != 0) {
        q + 1
    } else {
        q
    };
    q as i64
}

pub fn timestamp_ms() -> i64 {
    Utc::now().timestamp_millis()
}

// --- Redis scripts ------------------------------------------------------------

/// `start_jobs` claim: WATCH in-progress; exists? zscore due? PSETEX.
const CLAIM_SCRIPT: &str = r"
if redis.call('EXISTS', KEYS[1]) == 1 then return 0 end
local score = redis.call('ZSCORE', KEYS[2], ARGV[1])
if not score then return 0 end
if tonumber(score) > tonumber(ARGV[2]) then return 0 end
redis.call('PSETEX', KEYS[1], ARGV[3], '1')
return 1
";

/// `enqueue_job(_job_id=…)`: refuse when the job or its result exists.
const ENQUEUE_UNIQUE_SCRIPT: &str = r"
if redis.call('EXISTS', KEYS[1], KEYS[2]) > 0 then return 0 end
redis.call('PSETEX', KEYS[1], ARGV[1], ARGV[2])
redis.call('ZADD', KEYS[3], ARGV[3], ARGV[4])
return 1
";

/// `ArqRedis.enqueue_job(function, _job_id=job_id, _queue_name=queue,
/// _defer_until=…)` with no args. `None` when the id already exists.
pub async fn enqueue_unique(
    conn: &mut ConnectionManager,
    queue: &str,
    function: &str,
    job_id: &str,
    defer_until_ms: Option<i64>,
) -> redis::RedisResult<bool> {
    let enqueue_ms = timestamp_ms();
    let score = defer_until_ms.unwrap_or(enqueue_ms);
    let expires_ms = score - enqueue_ms + EXPIRES_EXTRA_MS;
    let payload = crate::jobs::serialize_job(function, &[], &[], enqueue_ms);
    let n: i64 = redis::Script::new(ENQUEUE_UNIQUE_SCRIPT)
        .key(format!("{JOB_KEY_PREFIX}{job_id}"))
        .key(format!("{RESULT_KEY_PREFIX}{job_id}"))
        .key(queue)
        .arg(expires_ms)
        .arg(payload)
        .arg(score)
        .arg(job_id)
        .invoke_async(conn)
        .await?;
    Ok(n == 1)
}

// --- results ------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn serialize_result(
    function: &str,
    args: &Pv,
    kwargs: &Pv,
    job_try: i64,
    enqueue_time_ms: i64,
    success: bool,
    result: Pv,
    start_ms: i64,
    finished_ms: i64,
    queue_name: &str,
    job_id: &str,
) -> Vec<u8> {
    pickle::dumps(&Pv::Dict(vec![
        (Pv::str("t"), Pv::Int(job_try)),
        (Pv::str("f"), Pv::str(function)),
        (Pv::str("a"), args.clone()),
        (Pv::str("k"), kwargs.clone()),
        (Pv::str("et"), Pv::Int(enqueue_time_ms)),
        (Pv::str("s"), Pv::Bool(success)),
        (Pv::str("r"), result),
        (Pv::str("st"), Pv::Int(start_ms)),
        (Pv::str("ft"), Pv::Int(finished_ms)),
        (Pv::str("q"), Pv::str(queue_name)),
        (Pv::str("id"), Pv::str(job_id)),
    ]))
}

fn arq_exc(name: &str, msg: &str) -> Pv {
    Pv::Instance {
        module: "arq.jobs".into(),
        name: name.into(),
        args: vec![Pv::str(msg)],
    }
}

/// `JSON → pickle` for a cron's return dict (only used if a result is
/// ever kept; crons keep none).
pub fn value_to_pv(v: &Value) -> Pv {
    match v {
        Value::Null => Pv::None,
        Value::Bool(b) => Pv::Bool(*b),
        Value::Number(n) => n
            .as_i64()
            .map(Pv::Int)
            .unwrap_or_else(|| Pv::Float(n.as_f64().unwrap_or(0.0))),
        Value::String(s) => Pv::str(s.clone()),
        Value::Array(a) => Pv::List(a.iter().map(value_to_pv).collect()),
        Value::Object(m) => Pv::Dict(
            m.iter()
                .map(|(k, v)| (Pv::str(k.clone()), value_to_pv(v)))
                .collect(),
        ),
    }
}

/// `pickle → JSON` for a job's args/kwargs (the handlers take JSON).
/// Tuples/sets become arrays; an object becomes `{"__class__":
/// "mod.Name", "args": [...]}`; bytes are decoded lossily.
pub fn pv_to_value(v: &Pv) -> Value {
    match v {
        Pv::None => Value::Null,
        Pv::Bool(b) => Value::Bool(*b),
        Pv::Int(n) => Value::from(*n),
        Pv::BigInt(_) => Value::String(v.repr()),
        Pv::Float(f) => serde_json::Number::from_f64(*f)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        Pv::Str(s) => Value::String(s.clone()),
        Pv::Bytes(b) => Value::String(String::from_utf8_lossy(b).into_owned()),
        Pv::Tuple(items) | Pv::List(items) | Pv::Set(items) => {
            Value::Array(items.iter().map(pv_to_value).collect())
        }
        Pv::Dict(items) => Value::Object(
            items
                .iter()
                .map(|(k, v)| {
                    let key = k.as_str().map(str::to_string).unwrap_or_else(|| k.repr());
                    (key, pv_to_value(v))
                })
                .collect(),
        ),
        Pv::Instance { module, name, args } => serde_json::json!({
            "__class__": format!("{module}.{name}"),
            "args": args.iter().map(pv_to_value).collect::<Vec<_>>(),
        }),
    }
}

/// A raised job error as the pickled exception arq stores in `r`.
fn job_exc(e: &JobError) -> Pv {
    match e.class.as_str() {
        k @ ("ValueError" | "TypeError" | "KeyError" | "RuntimeError" | "TimeoutError") => {
            Pv::Instance {
                module: "builtins".into(),
                name: k.into(),
                args: vec![Pv::str(e.message.clone())],
            }
        }
        _ => Pv::Instance {
            module: "builtins".into(),
            name: "RuntimeError".into(),
            args: vec![Pv::str(e.to_string())],
        },
    }
}

// --- the worker ---------------------------------------------------------------

/// Shared dependencies of the cron functions.
#[derive(Clone)]
pub struct JobCtx {
    pub db: Db,
    pub config: Config,
    pub http: reqwest::Client,
    pub github_api_base: String,
}

pub async fn run_cron_fn(ctx: &JobCtx, f: CronFn) -> Result<Value, String> {
    let out = match f {
        CronFn::IslamicCalendarDaily => {
            crate::crons::run_islamic_calendar_cycle(&ctx.db, &ctx.config, None).await
        }
        CronFn::TaskDueSoon => crate::crons::run_task_due_soon(&ctx.db, &ctx.config).await,
        CronFn::BuildStatusSync => {
            crate::crons::sync_build_requests(&ctx.db, &ctx.http, &ctx.github_api_base).await
        }
    };
    out.map_err(|e| format!("{e:?}"))
}

#[derive(Default)]
struct Counters {
    complete: AtomicU64,
    failed: AtomicU64,
    retried: AtomicU64,
    ongoing: AtomicU64,
}

pub struct QueueWorker {
    pub spec: QueueSpec,
    conn: ConnectionManager,
    ctx: JobCtx,
    functions: HashMap<&'static str, CronSpec>,
    jobs: Registry,
    state: Option<AppState>,
    sem: Arc<Semaphore>,
    counters: Arc<Counters>,
    leader: Arc<AtomicBool>,
    next_run: HashMap<&'static str, Option<NaiveDateTime>>,
    last_health: Option<std::time::Instant>,
    in_progress_timeout_ms: i64,
}

impl QueueWorker {
    pub fn new(
        spec: QueueSpec,
        conn: ConnectionManager,
        ctx: JobCtx,
        leader: Arc<AtomicBool>,
    ) -> Self {
        let crons = cron_specs()
            .into_iter()
            .filter(|c| c.queue == spec.name)
            .collect();
        Self::with_functions(spec, conn, ctx, leader, crons)
    }

    /// A worker with an explicit cron registry (tests use a unique queue).
    pub fn with_functions(
        spec: QueueSpec,
        conn: ConnectionManager,
        ctx: JobCtx,
        leader: Arc<AtomicBool>,
        crons: Vec<CronSpec>,
    ) -> Self {
        let functions: HashMap<&'static str, CronSpec> =
            crons.into_iter().map(|c| (c.name, c)).collect();
        let next_run = functions.keys().map(|k| (*k, None)).collect();
        tracing::info!("Starting worker for {} functions: {}", functions.len(), {
            let mut names: Vec<&str> = functions.keys().copied().collect();
            names.sort();
            names.join(", ")
        });
        Self {
            spec,
            conn,
            ctx,
            functions,
            jobs: Registry::new(),
            state: None,
            sem: Arc::new(Semaphore::new(spec.max_jobs)),
            counters: Arc::new(Counters::default()),
            leader,
            next_run,
            last_health: None,
            // max(function timeouts or job_timeout) + 10 s
            in_progress_timeout_ms: (spec.job_timeout_s as i64 + 10) * 1000,
        }
    }

    /// Serve this queue's plain functions from `jobs` too (telegram,
    /// ai); the handlers get `state`.
    pub fn with_jobs(mut self, state: AppState, jobs: Registry) -> Self {
        let names = jobs.functions(self.spec.name);
        if !names.is_empty() {
            tracing::info!(
                queue = self.spec.name,
                "plain functions: {} (max_jobs={}, max_tries={}, job_timeout={}s)",
                names.join(", "),
                self.spec.max_jobs,
                self.spec.max_tries,
                self.spec.job_timeout_s
            );
        }
        self.jobs = jobs;
        self.state = Some(state);
        self
    }

    pub async fn run(mut self, mut stop: tokio::sync::watch::Receiver<bool>) {
        while !*stop.borrow() {
            if let Err(err) = self.poll_iteration().await {
                tracing::warn!(queue = self.spec.name, "arq poll iteration failed: {err}");
            }
            tokio::select! {
                _ = tokio::time::sleep(POLL_DELAY) => {}
                _ = stop.changed() => {}
            }
        }
        // Let running jobs finish (bounded by their own timeout).
        let _ = tokio::time::timeout(
            Duration::from_secs(self.spec.job_timeout_s + 5),
            self.sem.acquire_many(self.spec.max_jobs as u32),
        )
        .await;
    }

    /// `_poll_iteration` + `heart_beat`.
    pub async fn poll_iteration(&mut self) -> redis::RedisResult<()> {
        if self.sem.available_permits() > 0 {
            let now = timestamp_ms();
            let ids: Vec<String> = redis::cmd("ZRANGEBYSCORE")
                .arg(self.spec.name)
                .arg("-inf")
                .arg(now)
                .arg("LIMIT")
                .arg(0)
                .arg(self.spec.read_limit())
                .query_async(&mut self.conn)
                .await?;
            for id in ids {
                let permit = match self.sem.clone().acquire_owned().await {
                    Ok(p) => p,
                    Err(_) => break,
                };
                let claimed: i64 = redis::Script::new(CLAIM_SCRIPT)
                    .key(format!("{IN_PROGRESS_KEY_PREFIX}{id}"))
                    .key(self.spec.name)
                    .arg(&id)
                    .arg(timestamp_ms())
                    .arg(self.in_progress_timeout_ms)
                    .invoke_async(&mut self.conn)
                    .await?;
                if claimed != 1 {
                    tracing::debug!("job {id} already running elsewhere");
                    drop(permit);
                    continue;
                }
                let score: Option<f64> = redis::cmd("ZSCORE")
                    .arg(self.spec.name)
                    .arg(&id)
                    .query_async(&mut self.conn)
                    .await
                    .unwrap_or(None);
                let runner = JobRunner {
                    spec: self.spec,
                    conn: self.conn.clone(),
                    ctx: self.ctx.clone(),
                    functions: self.functions.clone(),
                    jobs: self.jobs.clone(),
                    state: self.state.clone(),
                    counters: self.counters.clone(),
                };
                let counters = self.counters.clone();
                counters.ongoing.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    runner.run_job(&id, score.unwrap_or(0.0) as i64).await;
                    counters.ongoing.fetch_sub(1, Ordering::Relaxed);
                    drop(permit);
                });
            }
        }
        self.heart_beat().await
    }

    async fn heart_beat(&mut self) -> redis::RedisResult<()> {
        self.record_health().await?;
        // cron_window_size = max(poll_delay, 0.5) → cutoff = now + 1 s
        self.run_cron(Utc::now().naive_utc(), Duration::from_millis(500), 2)
            .await
    }

    async fn record_health(&mut self) -> redis::RedisResult<()> {
        if let Some(last) = self.last_health {
            if last.elapsed() < Duration::from_secs(HEALTH_CHECK_INTERVAL_S) {
                return Ok(());
            }
        }
        self.last_health = Some(std::time::Instant::now());
        let queued: i64 = redis::cmd("ZCARD")
            .arg(self.spec.name)
            .query_async(&mut self.conn)
            .await?;
        let info = format!(
            "{} j_complete={} j_failed={} j_retried={} j_ongoing={} queued={}",
            Utc::now().format("%b-%d %H:%M:%S"),
            self.counters.complete.load(Ordering::Relaxed),
            self.counters.failed.load(Ordering::Relaxed),
            self.counters.retried.load(Ordering::Relaxed),
            self.counters.ongoing.load(Ordering::Relaxed),
            queued
        );
        redis::cmd("PSETEX")
            .arg(format!("{}{HEALTH_CHECK_SUFFIX}", self.spec.name))
            .arg((HEALTH_CHECK_INTERVAL_S as i64 + 1) * 1000)
            .arg(info.as_bytes())
            .query_async::<()>(&mut self.conn)
            .await
    }

    /// `run_cron(n, delay, num_windows)` — leader only.
    pub async fn run_cron(
        &mut self,
        now: NaiveDateTime,
        delay: Duration,
        num_windows: u32,
    ) -> redis::RedisResult<()> {
        if !self.leader.load(Ordering::Relaxed) {
            // A node that is not (or no longer) leader forgets its
            // schedule, so a new leadership starts from `now`.
            for v in self.next_run.values_mut() {
                *v = None;
            }
            return Ok(());
        }
        let cutoff = now + chrono::Duration::from_std(delay * num_windows).unwrap_or_default();
        let mut names: Vec<&'static str> = self.functions.keys().copied().collect();
        names.sort();
        for name in names {
            let spec = self.functions[name].clone();
            let slot = self.next_run.entry(name).or_insert(None);
            let Some(next) = *slot else {
                *slot = Some(next_cron(now, &spec));
                continue;
            };
            if next < cutoff {
                let job_id = format!("{}:{}", spec.name, to_unix_ms(&next));
                let wall = Utc::now().naive_utc();
                let defer = if next > wall {
                    Some(to_unix_ms(&next))
                } else {
                    None
                };
                match enqueue_unique(&mut self.conn, self.spec.name, spec.name, &job_id, defer)
                    .await
                {
                    Ok(true) => tracing::info!(queue = self.spec.name, "cron enqueued {job_id}"),
                    Ok(false) => tracing::debug!("cron {job_id} already enqueued"),
                    Err(err) => tracing::warn!("cron enqueue {job_id} failed: {err}"),
                }
                *self.next_run.get_mut(name).expect("slot") = Some(next_cron(next, &spec));
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
struct JobRunner {
    spec: QueueSpec,
    conn: ConnectionManager,
    ctx: JobCtx,
    functions: HashMap<&'static str, CronSpec>,
    jobs: Registry,
    state: Option<AppState>,
    counters: Arc<Counters>,
}

/// What a job id resolves to.
enum Target {
    Cron(CronSpec),
    Function(JobHandler, AppState),
}

impl JobRunner {
    async fn finish_failed_job(&mut self, job_id: &str, result: Vec<u8>) {
        let r: redis::RedisResult<()> = redis::pipe()
            .atomic()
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
            .arg(self.spec.name)
            .arg(job_id)
            .ignore()
            .cmd("SET")
            .arg(format!("{RESULT_KEY_PREFIX}{job_id}"))
            .arg(result)
            .arg("PX")
            .arg(KEEP_RESULT_MS)
            .ignore()
            .query_async(&mut self.conn)
            .await;
        if let Err(err) = r {
            tracing::warn!("finish_failed_job {job_id}: {err}");
        }
    }

    async fn finish_job(&mut self, job_id: &str, keep_in_progress_ms: Option<i64>) {
        let mut pipe = redis::pipe();
        pipe.atomic();
        let mut delete = vec![
            format!("{RETRY_KEY_PREFIX}{job_id}"),
            format!("{JOB_KEY_PREFIX}{job_id}"),
        ];
        match keep_in_progress_ms {
            Some(ms) => {
                pipe.cmd("PEXPIRE")
                    .arg(format!("{IN_PROGRESS_KEY_PREFIX}{job_id}"))
                    .arg(ms)
                    .ignore();
            }
            None => delete.insert(0, format!("{IN_PROGRESS_KEY_PREFIX}{job_id}")),
        }
        pipe.cmd("ZREM").arg(ABORT_JOBS_SS).arg(job_id).ignore();
        pipe.cmd("ZREM").arg(self.spec.name).arg(job_id).ignore();
        pipe.cmd("DEL").arg(&delete).ignore();
        if let Err(err) = pipe.query_async::<()>(&mut self.conn).await {
            tracing::warn!("finish_job {job_id}: {err}");
        }
    }

    /// `Worker.run_job(job_id, score)`.
    async fn run_job(mut self, job_id: &str, score: i64) {
        let mut start_ms = timestamp_ms();
        let fetched: redis::RedisResult<(Option<Vec<u8>>, i64, i64)> = redis::pipe()
            .atomic()
            .cmd("GET")
            .arg(format!("{JOB_KEY_PREFIX}{job_id}"))
            .cmd("INCR")
            .arg(format!("{RETRY_KEY_PREFIX}{job_id}"))
            .cmd("EXPIRE")
            .arg(format!("{RETRY_KEY_PREFIX}{job_id}"))
            .arg(88_400)
            .query_async(&mut self.conn)
            .await;
        let (raw, mut job_try, _) = match fetched {
            Ok(v) => v,
            Err(err) => {
                tracing::warn!("job {job_id}: redis error before start: {err}");
                return;
            }
        };
        let empty = Pv::Tuple(Vec::new());
        let empty_k = Pv::Dict(Vec::new());
        let fail = |this: &Self,
                    jt: i64,
                    function: &str,
                    args: &Pv,
                    kwargs: &Pv,
                    et: i64,
                    exc: Pv,
                    start: i64| {
            this.counters.failed.fetch_add(1, Ordering::Relaxed);
            serialize_result(
                function,
                args,
                kwargs,
                jt,
                et,
                false,
                exc,
                start,
                timestamp_ms(),
                this.spec.name,
                job_id,
            )
        };
        let Some(raw) = raw else {
            tracing::warn!("job {job_id} expired");
            let data = fail(
                &self,
                job_try,
                "<unknown>",
                &empty,
                &empty_k,
                0,
                arq_exc("JobExecutionFailed", "job expired"),
                start_ms,
            );
            return self.finish_failed_job(job_id, data).await;
        };
        let parsed = pickle::loads(&raw).ok().and_then(|d| {
            let f = d.get("f")?.as_str()?.to_string();
            let a = d.get("a")?.clone();
            let k = d.get("k")?.clone();
            let t = d.get("t")?.as_i64();
            let et = d.get("et")?.as_i64()?;
            Some((f, a, k, t, et))
        });
        let Some((function, args, kwargs, enqueue_try, enqueue_ms)) = parsed else {
            tracing::error!("deserializing job {job_id} failed");
            let data = fail(
                &self,
                job_try,
                "<unknown>",
                &empty,
                &empty_k,
                0,
                arq_exc("DeserializationError", "unable to deserialize job"),
                start_ms,
            );
            return self.finish_failed_job(job_id, data).await;
        };
        let target = match self.functions.get(function.as_str()) {
            Some(c) => Some(Target::Cron(c.clone())),
            None => match (self.jobs.get(self.spec.name, &function), &self.state) {
                (Some(h), Some(st)) => Some(Target::Function(h, st.clone())),
                _ => None,
            },
        };
        let Some(target) = target else {
            tracing::warn!("job {job_id}, function '{function}' not found");
            let data = fail(
                &self,
                job_try,
                &function,
                &args,
                &kwargs,
                enqueue_ms,
                arq_exc(
                    "JobExecutionFailed",
                    &format!("function '{function}' not found"),
                ),
                start_ms,
            );
            return self.finish_failed_job(job_id, data).await;
        };
        let is_cron = matches!(target, Target::Cron(_));
        let reference = if is_cron {
            function.clone()
        } else {
            format!("{job_id}:{function}")
        };
        if let Some(t) = enqueue_try {
            if t > job_try {
                job_try = t;
                let _: redis::RedisResult<()> = redis::cmd("SETEX")
                    .arg(format!("{RETRY_KEY_PREFIX}{job_id}"))
                    .arg(88_400)
                    .arg(job_try.to_string())
                    .query_async(&mut self.conn)
                    .await;
            }
        }
        // cron(max_tries=1); functions: the queue's WorkerSettings.
        let max_tries = if is_cron { 1 } else { self.spec.max_tries };
        if job_try > max_tries {
            tracing::warn!(
                "{:6.2}s ! {reference} max retries {max_tries} exceeded",
                (timestamp_ms() - enqueue_ms) as f64 / 1000.0
            );
            let data = fail(
                &self,
                job_try,
                &function,
                &args,
                &kwargs,
                enqueue_ms,
                arq_exc(
                    "JobExecutionFailed",
                    &format!("max {max_tries} retries exceeded"),
                ),
                start_ms,
            );
            return self.finish_failed_job(job_id, data).await;
        }
        start_ms = timestamp_ms();
        let mut extra = if job_try > 1 {
            format!(" try={job_try}")
        } else {
            String::new()
        };
        if start_ms - score > 1200 {
            extra.push_str(&format!(
                " delayed={:.2}s",
                (start_ms - score) as f64 / 1000.0
            ));
        }
        tracing::info!(
            "{:6.2}s → {reference}(){extra}",
            (start_ms - enqueue_ms) as f64 / 1000.0
        );
        let timeout = Duration::from_secs(self.spec.job_timeout_s);
        let spec = match target {
            Target::Cron(spec) => spec,
            Target::Function(handler, state) => {
                let call = JobCall {
                    job_id: job_id.to_string(),
                    job_try,
                    function: function.clone(),
                    args: match pv_to_value(&args) {
                        Value::Array(a) => a,
                        _ => Vec::new(),
                    },
                    kwargs: match pv_to_value(&kwargs) {
                        Value::Object(o) => o,
                        _ => Map::new(),
                    },
                    enqueue_time_ms: enqueue_ms,
                };
                let outcome = tokio::time::timeout(timeout, handler(state, call)).await;
                let elapsed = (timestamp_ms() - start_ms) as f64 / 1000.0;
                let (success, result) = match outcome {
                    Ok(Ok(v)) => {
                        self.counters.complete.fetch_add(1, Ordering::Relaxed);
                        let shown = v.to_string();
                        let shown: String = shown.chars().take(300).collect();
                        tracing::info!("{elapsed:6.2}s ← {reference} ● {shown}");
                        (true, value_to_pv(&v))
                    }
                    Ok(Err(e)) => {
                        self.counters.failed.fetch_add(1, Ordering::Relaxed);
                        tracing::error!("{elapsed:6.2}s ! {reference} failed, {e}");
                        (false, job_exc(&e))
                    }
                    Err(_) => {
                        self.counters.failed.fetch_add(1, Ordering::Relaxed);
                        tracing::error!("{elapsed:6.2}s ! {reference} failed, TimeoutError");
                        (false, job_exc(&JobError::new("TimeoutError", "")))
                    }
                };
                // keep_result=3600 s: finish_job with the result pickle.
                let data = serialize_result(
                    &function,
                    &args,
                    &kwargs,
                    job_try,
                    enqueue_ms,
                    success,
                    result,
                    start_ms,
                    timestamp_ms(),
                    self.spec.name,
                    job_id,
                );
                return self.finish_failed_job(job_id, data).await;
            }
        };
        let keep_in_progress = Some(KEEP_CRONJOB_PROGRESS_MS);
        let outcome = tokio::time::timeout(
            timeout,
            run_cron_fn(&self.ctx, spec.func),
        )
        .await;
        let elapsed = (timestamp_ms() - start_ms) as f64 / 1000.0;
        match outcome {
            Ok(Ok(result)) => {
                self.counters.complete.fetch_add(1, Ordering::Relaxed);
                tracing::info!("{elapsed:6.2}s ← {reference} ● {result}");
            }
            Ok(Err(err)) => {
                self.counters.failed.fetch_add(1, Ordering::Relaxed);
                tracing::error!("{elapsed:6.2}s ! {reference} failed, {err}");
            }
            Err(_) => {
                self.counters.failed.fetch_add(1, Ordering::Relaxed);
                tracing::error!("{elapsed:6.2}s ! {reference} failed, TimeoutError");
            }
        }
        // keep_result=0 for crons: no arq:result:<id>.
        self.finish_job(job_id, keep_in_progress).await;
    }
}

// --- leader election ------------------------------------------------------------

/// Hold `pg_try_advisory_lock(LEADER_LOCK_KEY)` on a dedicated session
/// and keep `leader` in sync (re-checked every 5 s). SQLite: always
/// leader.
pub async fn run_leader_election(
    db: Db,
    database_url: Option<String>,
    leader: Arc<AtomicBool>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    use sqlx::Connection;
    if matches!(db, Db::Sqlite(_)) {
        leader.store(true, Ordering::Relaxed);
        return;
    }
    let Some(url) = database_url else {
        return;
    };
    let mut session: Option<sqlx::postgres::PgConnection> = None;
    while !*stop.borrow() {
        match session.as_mut() {
            Some(conn) => {
                let alive = sqlx::query_scalar::<_, i32>("SELECT 1")
                    .fetch_one(&mut *conn)
                    .await
                    .is_ok();
                if !alive {
                    tracing::warn!("cron leader: lock session lost — stepping down");
                    leader.store(false, Ordering::Relaxed);
                    session = None;
                }
            }
            None => {
                if let Ok(mut conn) = sqlx::postgres::PgConnection::connect(&url).await {
                    let got = sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock($1)")
                        .bind(LEADER_LOCK_KEY)
                        .fetch_one(&mut conn)
                        .await
                        .unwrap_or(false);
                    if got {
                        tracing::info!("cron leader: acquired pg advisory lock");
                        leader.store(true, Ordering::Relaxed);
                        session = Some(conn);
                    } else {
                        let _ = conn.close().await;
                    }
                }
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
            _ = stop.changed() => {}
        }
    }
    leader.store(false, Ordering::Relaxed);
    if let Some(conn) = session {
        let _ = conn.close().await;
    }
}

// --- `maturidi-api-rs worker <queue>` -------------------------------------------

/// SIGTERM / SIGINT.
pub async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term =
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(s) => s,
                Err(_) => {
                    let _ = tokio::signal::ctrl_c().await;
                    return;
                }
            };
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Consume one queue until SIGTERM/SIGINT (`maturidi-api-rs worker
/// <queue>`, consumer only — no dispatcher, no maintenance loops; those
/// are `worker::run`). Exit codes: 2 unknown queue, 1 nothing registered
/// for the queue (arq: "at least one function or cron_job must be
/// registered") or no database, 0 after a signal.
pub async fn run(state: AppState, queue: &str) -> i32 {
    run_until(state, queue, default_registry(), shutdown_signal()).await
}

/// [`run`] with an explicit registry and shutdown future (tests).
pub async fn run_until<S>(state: AppState, queue: &str, registry: Registry, shutdown: S) -> i32
where
    S: Future<Output = ()>,
{
    let Some(spec) = QueueSpec::for_queue(queue) else {
        eprintln!(
            "unknown queue: {queue:?} (expected one of critical, ai, media, telegram, notifications, analytics)"
        );
        return 2;
    };
    let names = queue_functions(spec.name, &registry);
    if names.is_empty() {
        eprintln!("queue {queue}: at least one function or cron_job must be registered");
        return 1;
    }
    let Some(db) = state.db.clone() else {
        eprintln!("worker {queue}: DATABASE_URL is not set");
        return 1;
    };
    let client = match redis::Client::open(state.config.redis_url.as_str()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("worker {queue}: bad REDIS_URL: {e}");
            return 1;
        }
    };
    let conn = loop {
        match ConnectionManager::new(client.clone()).await {
            Ok(c) => break c,
            Err(e) => {
                tracing::warn!("worker {queue}: redis not reachable ({e}); retrying in 1s");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    };
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let leader = Arc::new(AtomicBool::new(false));
    let has_crons = cron_specs().iter().any(|c| c.queue == spec.name);
    let election = has_crons.then(|| {
        tokio::spawn(run_leader_election(
            db.clone(),
            state.config.database_url.clone(),
            leader.clone(),
            stop_rx.clone(),
        ))
    });
    let ctx = JobCtx {
        db,
        config: state.config.clone(),
        http: reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new()),
        github_api_base: crate::crons::GITHUB_API_BASE.to_string(),
    };
    let worker = QueueWorker::new(spec, conn, ctx, leader).with_jobs(state, registry);
    let consumer = tokio::spawn(worker.run(stop_rx));
    shutdown.await;
    tracing::info!("worker {queue}: shutdown requested");
    let _ = stop_tx.send(true);
    let _ = consumer.await;
    if let Some(h) = election {
        let _ = h.await;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dt(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f").unwrap()
    }

    /// Expected values from arq 0.28.0 `next_cron` (CPython 3.12).
    #[test]
    fn next_cron_matches_arq() {
        let specs = cron_specs();
        let cal = &specs[0];
        let due = &specs[1];
        let builds = &specs[2];
        assert_eq!(
            next_cron(dt("2026-12-04 13:37:12.5"), cal),
            dt("2026-12-05 00:05:00.123456")
        );
        assert_eq!(
            next_cron(dt("2026-12-05 00:05:00.123456"), cal),
            dt("2026-12-06 00:05:00.123456")
        );
        assert_eq!(
            next_cron(dt("2026-12-04 13:37:12.5"), due),
            dt("2026-12-04 18:00:00.123456")
        );
        assert_eq!(
            next_cron(dt("2026-12-04 23:59:59.9"), due),
            dt("2026-12-05 00:00:00.123456")
        );
        assert_eq!(
            next_cron(dt("2026-12-04 13:37:12.5"), builds),
            dt("2026-12-04 13:38:00.123456")
        );
        assert_eq!(
            next_cron(dt("2026-12-04 13:38:00.123456"), builds),
            dt("2026-12-04 13:40:00.123456")
        );
        assert_eq!(
            to_unix_ms(&dt("2026-12-05 00:05:00.123456")),
            1_796_429_100_123
        );
    }
}
