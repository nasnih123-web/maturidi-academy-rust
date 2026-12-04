//! Rust consumer for an arq queue — `maturidi-api-rs worker ai`
//! (P6, ADR-194). It replaces the Python `worker-ai` service
//! (`python -m app.worker ai`) and speaks arq 0.28's Redis protocol, so
//! the job bridge (`jobs.rs`, ADR-188) — or any arq producer — feeds it
//! unchanged:
//!
//! - poll every 0.5 s: `ZRANGEBYSCORE <queue> -inf <now_ms> LIMIT 0
//!   <queue_read_limit>` (`max(max_jobs*5, 100)`), at most `max_jobs`
//!   running at once;
//! - claim: `arq:in-progress:<id>` must not exist and the job's score
//!   must be due, then `PSETEX arq:in-progress:<id> (timeout+10)s 1` —
//!   arq does this with WATCH/MULTI; here one Lua script does the same
//!   check-and-set atomically;
//! - run: `GET arq:job:<id>`, `INCR` + `EXPIRE 88400` `arq:retry:<id>`
//!   (one MULTI), unpickle `{t, f, a, k, et}`; expired job, unknown
//!   function and `job_try > max_tries` fail like arq
//!   (`JobExecutionFailed`); the job runs with `job_timeout`;
//! - finish (MULTI): store the pickled result `{t, f, a, k, et, s, r,
//!   st, ft, q, id}` at `arq:result:<id>` for 3600 s, delete the
//!   in-progress / retry / job keys, `ZREM` the queue and `arq:abort`;
//! - on SIGTERM/SIGINT running jobs are cancelled and left queued (arq
//!   cancels → "will be run again": only the in-progress key goes);
//! - `<queue>:health-check` is refreshed every hour.
//!
//! The job functions come from the registration hook
//! ([`crate::jobs_ai::register`]).

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use serde_json::{Map, Value};

use crate::{
    jobs::ARQ_JOB_KEY_PREFIX,
    jobs_ai::{JobError, JobRegistrar, JobSpec},
    AppState,
};

pub const IN_PROGRESS_PREFIX: &str = "arq:in-progress:";
pub const RESULT_PREFIX: &str = "arq:result:";
pub const RETRY_PREFIX: &str = "arq:retry:";
pub const ABORT_SS: &str = "arq:abort";
pub const HEALTH_SUFFIX: &str = ":health-check";
const KEEP_RESULT_MS: u64 = 3_600_000;
const POLL_DELAY: Duration = Duration::from_millis(500);
const HEALTH_INTERVAL_S: u64 = 3600;

/// `app/core/queues.py: QUEUES[name]`.
#[derive(Debug, Clone, Copy)]
pub struct QueueSettings {
    pub name: &'static str,
    pub max_jobs: usize,
    pub max_tries: i64,
    pub job_timeout_s: u64,
}

pub fn queue_settings(name: &str) -> Option<QueueSettings> {
    let (name, max_jobs, max_tries, job_timeout_s) = match name {
        "critical" => ("critical", 10, 5, 300),
        "ai" => ("ai", 2, 3, 600),
        "media" => ("media", 4, 3, 1800),
        "telegram" => ("telegram", 4, 5, 300),
        "notifications" => ("notifications", 8, 5, 120),
        "analytics" => ("analytics", 4, 3, 120),
        _ => return None,
    };
    Some(QueueSettings {
        name,
        max_jobs,
        max_tries,
        job_timeout_s,
    })
}

// ---------------------------------------------------------------------------
// pickle (the subset arq jobs use)
// ---------------------------------------------------------------------------

/// A decoded pickle value. Tuples become arrays; an object built by
/// GLOBAL + REDUCE becomes `{"__class__": "mod.Name", "args": [...]}`.
pub fn unpickle(data: &[u8]) -> Result<Value, String> {
    let mut stack: Vec<Value> = Vec::new();
    let mut marks: Vec<usize> = Vec::new();
    let mut memo: HashMap<u64, Value> = HashMap::new();
    let mut i = 0usize;
    let take = |i: &mut usize, n: usize| -> Result<&[u8], String> {
        if *i + n > data.len() {
            return Err("pickle: truncated".into());
        }
        let s = &data[*i..*i + n];
        *i += n;
        Ok(s)
    };
    fn pop_mark(stack: &mut Vec<Value>, marks: &mut Vec<usize>) -> Result<Vec<Value>, String> {
        let m = marks.pop().ok_or("pickle: no mark")?;
        Ok(stack.split_off(m))
    }
    fn le_uint(b: &[u8]) -> u64 {
        let mut v = 0u64;
        for (k, x) in b.iter().enumerate() {
            v |= (*x as u64) << (8 * k);
        }
        v
    }
    loop {
        let op = *take(&mut i, 1)?.first().ok_or("pickle: eof")?;
        match op {
            0x80 => {
                take(&mut i, 1)?;
            } // PROTO
            0x95 => {
                take(&mut i, 8)?;
            } // FRAME
            b'.' => break, // STOP
            b'}' => stack.push(Value::Object(Map::new())),
            b']' => stack.push(Value::Array(vec![])),
            b')' => stack.push(Value::Array(vec![])),
            b'(' => marks.push(stack.len()),
            b'N' => stack.push(Value::Null),
            0x88 => stack.push(Value::Bool(true)),
            0x89 => stack.push(Value::Bool(false)),
            b'J' => {
                let b = take(&mut i, 4)?;
                stack.push(Value::from(i32::from_le_bytes([b[0], b[1], b[2], b[3]])));
            }
            b'K' => {
                let b = take(&mut i, 1)?;
                stack.push(Value::from(b[0]));
            }
            b'M' => {
                let b = take(&mut i, 2)?;
                stack.push(Value::from(u16::from_le_bytes([b[0], b[1]])));
            }
            0x8a => {
                // LONG1
                let n = take(&mut i, 1)?[0] as usize;
                let b = take(&mut i, n)?;
                if n > 8 {
                    return Err("pickle: long too large".into());
                }
                let mut buf = if b.last().is_some_and(|x| x & 0x80 != 0) {
                    [0xffu8; 8]
                } else {
                    [0u8; 8]
                };
                buf[..n].copy_from_slice(b);
                stack.push(Value::from(i64::from_le_bytes(buf)));
            }
            b'G' => {
                let b = take(&mut i, 8)?;
                let f = f64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
                stack.push(
                    serde_json::Number::from_f64(f)
                        .map(Value::Number)
                        .unwrap_or(Value::Null),
                );
            }
            0x8c | b'X' | 0x8d => {
                let n = match op {
                    0x8c => take(&mut i, 1)?[0] as usize,
                    b'X' => le_uint(take(&mut i, 4)?) as usize,
                    _ => le_uint(take(&mut i, 8)?) as usize,
                };
                let b = take(&mut i, n)?;
                stack.push(Value::String(
                    String::from_utf8(b.to_vec()).map_err(|_| "pickle: bad utf-8")?,
                ));
            }
            b'C' | b'B' | 0x8e => {
                // SHORT_BINBYTES / BINBYTES / BINBYTES8 → hex string
                let n = match op {
                    b'C' => take(&mut i, 1)?[0] as usize,
                    b'B' => le_uint(take(&mut i, 4)?) as usize,
                    _ => le_uint(take(&mut i, 8)?) as usize,
                };
                let b = take(&mut i, n)?;
                stack.push(Value::String(
                    b.iter().map(|x| format!("{x:02x}")).collect(),
                ));
            }
            0x94 => {
                // MEMOIZE
                let top = stack.last().cloned().ok_or("pickle: memoize on empty")?;
                let k = memo.len() as u64;
                memo.insert(k, top);
            }
            b'q' | b'r' => {
                let k = if op == b'q' {
                    take(&mut i, 1)?[0] as u64
                } else {
                    le_uint(take(&mut i, 4)?)
                };
                let top = stack.last().cloned().ok_or("pickle: put on empty")?;
                memo.insert(k, top);
            }
            b'h' | b'j' => {
                let k = if op == b'h' {
                    take(&mut i, 1)?[0] as u64
                } else {
                    le_uint(take(&mut i, 4)?)
                };
                stack.push(memo.get(&k).cloned().ok_or("pickle: bad memo")?);
            }
            b't' => {
                let items = pop_mark(&mut stack, &mut marks)?;
                stack.push(Value::Array(items));
            }
            0x85 | 0x86 | 0x87 => {
                let n = (op - 0x84) as usize;
                if stack.len() < n {
                    return Err("pickle: tuple underflow".into());
                }
                let items = stack.split_off(stack.len() - n);
                stack.push(Value::Array(items));
            }
            b'a' => {
                let v = stack.pop().ok_or("pickle: append underflow")?;
                match stack.last_mut() {
                    Some(Value::Array(a)) => a.push(v),
                    _ => return Err("pickle: append to non-list".into()),
                }
            }
            b'e' => {
                let items = pop_mark(&mut stack, &mut marks)?;
                match stack.last_mut() {
                    Some(Value::Array(a)) => a.extend(items),
                    _ => return Err("pickle: appends to non-list".into()),
                }
            }
            b's' => {
                let v = stack.pop().ok_or("pickle: setitem underflow")?;
                let k = stack.pop().ok_or("pickle: setitem underflow")?;
                let key = match k {
                    Value::String(s) => s,
                    other => other.to_string(),
                };
                match stack.last_mut() {
                    Some(Value::Object(o)) => {
                        o.insert(key, v);
                    }
                    _ => return Err("pickle: setitem on non-dict".into()),
                }
            }
            b'u' => {
                let items = pop_mark(&mut stack, &mut marks)?;
                if items.len() % 2 != 0 {
                    return Err("pickle: odd setitems".into());
                }
                let Some(Value::Object(o)) = stack.last_mut() else {
                    return Err("pickle: setitems on non-dict".into());
                };
                let mut it = items.into_iter();
                while let (Some(k), Some(v)) = (it.next(), it.next()) {
                    let key = match k {
                        Value::String(s) => s,
                        other => other.to_string(),
                    };
                    o.insert(key, v);
                }
            }
            b'c' => {
                // GLOBAL "module\nname\n"
                let rest = &data[i..];
                let nl1 = rest
                    .iter()
                    .position(|b| *b == b'\n')
                    .ok_or("pickle: bad global")?;
                let nl2 = rest[nl1 + 1..]
                    .iter()
                    .position(|b| *b == b'\n')
                    .ok_or("pickle: bad global")?;
                let module = String::from_utf8_lossy(&rest[..nl1]).into_owned();
                let name = String::from_utf8_lossy(&rest[nl1 + 1..nl1 + 1 + nl2]).into_owned();
                i += nl1 + nl2 + 2;
                stack.push(Value::String(format!("{module}.{name}")));
            }
            0x93 => {
                // STACK_GLOBAL
                let name = stack.pop().ok_or("pickle: stack_global underflow")?;
                let module = stack.pop().ok_or("pickle: stack_global underflow")?;
                stack.push(Value::String(format!(
                    "{}.{}",
                    module.as_str().unwrap_or(""),
                    name.as_str().unwrap_or("")
                )));
            }
            b'R' => {
                let args = stack.pop().ok_or("pickle: reduce underflow")?;
                let callable = stack.pop().ok_or("pickle: reduce underflow")?;
                let mut o = Map::new();
                o.insert("__class__".into(), callable);
                o.insert("args".into(), args);
                stack.push(Value::Object(o));
            }
            other => return Err(format!("pickle: unsupported opcode 0x{other:02x}")),
        }
    }
    stack.pop().ok_or_else(|| "pickle: empty".to_string())
}

fn p_str(out: &mut Vec<u8>, s: &str) {
    out.push(b'X');
    out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}

fn p_int(out: &mut Vec<u8>, n: i64) {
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

/// Pickle (protocol 2) a JSON value: dict, list, str, int, float, bool,
/// None.
pub fn pickle_value(out: &mut Vec<u8>, v: &Value) {
    match v {
        Value::Null => out.push(b'N'),
        Value::Bool(true) => out.push(0x88),
        Value::Bool(false) => out.push(0x89),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                p_int(out, i);
            } else {
                out.push(b'G');
                out.extend_from_slice(&n.as_f64().unwrap_or(0.0).to_be_bytes());
            }
        }
        Value::String(s) => p_str(out, s),
        Value::Array(a) => {
            out.push(b']');
            if !a.is_empty() {
                out.push(b'(');
                for x in a {
                    pickle_value(out, x);
                }
                out.push(b'e');
            }
        }
        Value::Object(o) => {
            out.push(b'}');
            if !o.is_empty() {
                out.push(b'(');
                for (k, x) in o {
                    p_str(out, k);
                    pickle_value(out, x);
                }
                out.push(b'u');
            }
        }
    }
}

/// Pickle an exception instance `module.Name(message)`.
fn pickle_exception(out: &mut Vec<u8>, module: &str, name: &str, message: &str) {
    out.push(b'c');
    out.extend_from_slice(module.as_bytes());
    out.push(b'\n');
    out.extend_from_slice(name.as_bytes());
    out.push(b'\n');
    out.push(b'(');
    p_str(out, message);
    out.push(b't');
    out.push(b'R');
}

/// The result `r` of a job.
pub enum JobOutcome {
    Ok(Value),
    /// `arq.jobs.JobExecutionFailed(message)`.
    ExecutionFailed(String),
    /// An exception raised by the job.
    Raised(JobError),
}

/// `serialize_result(...)` with `pickle.dumps`.
#[allow(clippy::too_many_arguments)]
pub fn serialize_result(
    function: &str,
    args: &Value,
    kwargs: &Value,
    job_try: i64,
    enqueue_time_ms: i64,
    outcome: &JobOutcome,
    start_ms: i64,
    finished_ms: i64,
    queue_name: &str,
    job_id: &str,
) -> Vec<u8> {
    let mut out = vec![0x80, 2, b'}', b'('];
    p_str(&mut out, "t");
    p_int(&mut out, job_try);
    p_str(&mut out, "f");
    p_str(&mut out, function);
    p_str(&mut out, "a");
    // args is a tuple in arq
    out.push(b'(');
    if let Value::Array(a) = args {
        for x in a {
            pickle_value(&mut out, x);
        }
    }
    out.push(b't');
    p_str(&mut out, "k");
    pickle_value(&mut out, kwargs);
    p_str(&mut out, "et");
    p_int(&mut out, enqueue_time_ms);
    p_str(&mut out, "s");
    out.push(if matches!(outcome, JobOutcome::Ok(_)) {
        0x88
    } else {
        0x89
    });
    p_str(&mut out, "r");
    match outcome {
        JobOutcome::Ok(v) => pickle_value(&mut out, v),
        JobOutcome::ExecutionFailed(m) => {
            pickle_exception(&mut out, "arq.jobs", "JobExecutionFailed", m)
        }
        JobOutcome::Raised(e) => match e.kind.as_str() {
            k @ ("ValueError" | "TypeError" | "KeyError" | "RuntimeError" | "TimeoutError") => {
                pickle_exception(&mut out, "builtins", k, &e.message)
            }
            _ => pickle_exception(&mut out, "builtins", "RuntimeError", &e.to_string()),
        },
    }
    p_str(&mut out, "st");
    p_int(&mut out, start_ms);
    p_str(&mut out, "ft");
    p_int(&mut out, finished_ms);
    p_str(&mut out, "q");
    p_str(&mut out, queue_name);
    p_str(&mut out, "id");
    p_str(&mut out, job_id);
    out.push(b'u');
    out.push(b'.');
    out
}

// ---------------------------------------------------------------------------
// Worker
// ---------------------------------------------------------------------------

/// The registry the hook fills.
#[derive(Default)]
pub struct Registry {
    pub functions: HashMap<&'static str, JobSpec>,
}

impl JobRegistrar for Registry {
    fn register(&mut self, spec: JobSpec) {
        self.functions.insert(spec.name, spec);
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

const CLAIM_LUA: &str = r#"
if redis.call('EXISTS', KEYS[1]) == 1 then return false end
local s = redis.call('ZSCORE', KEYS[2], ARGV[1])
if not s then return false end
if tonumber(s) > tonumber(ARGV[2]) then return false end
if tonumber(s) == 0 then return false end
redis.call('PSETEX', KEYS[1], ARGV[3], '1')
return s
"#;

#[derive(Default)]
struct Counters {
    complete: AtomicU64,
    failed: AtomicU64,
    retried: AtomicU64,
}

struct Ctx {
    state: AppState,
    settings: QueueSettings,
    registry: Registry,
    counters: Counters,
}

/// Run one job to completion (`Worker.run_job` + `finish_job`).
async fn run_job(
    ctx: Arc<Ctx>,
    mut con: redis::aio::ConnectionManager,
    job_id: String,
    score: i64,
) -> redis::RedisResult<()> {
    let q = ctx.settings;
    let start_ms = now_ms();
    let (v, mut job_try): (Option<Vec<u8>>, i64) = {
        let (v, t, _): (Option<Vec<u8>>, i64, i64) = redis::pipe()
            .atomic()
            .cmd("GET")
            .arg(format!("{ARQ_JOB_KEY_PREFIX}{job_id}"))
            .cmd("INCR")
            .arg(format!("{RETRY_PREFIX}{job_id}"))
            .cmd("EXPIRE")
            .arg(format!("{RETRY_PREFIX}{job_id}"))
            .arg(88400)
            .query_async(&mut con)
            .await?;
        (v, t)
    };
    let mut function_name = "<unknown>".to_string();
    let mut args = Value::Array(vec![]);
    let mut kwargs = Value::Object(Map::new());
    let mut enqueue_time_ms = 0i64;

    let fail_early = |message: String| JobOutcome::ExecutionFailed(message);
    let early: Option<JobOutcome> = match &v {
        None => {
            tracing::warn!("job {job_id} expired");
            Some(fail_early("job expired".into()))
        }
        Some(bytes) => match unpickle(bytes) {
            Err(e) => {
                tracing::error!("deserializing job {job_id} failed: {e}");
                Some(fail_early(format!("unable to deserialize job: {e}")))
            }
            Ok(job) => {
                function_name = job
                    .get("f")
                    .and_then(Value::as_str)
                    .unwrap_or("<unknown>")
                    .to_string();
                args = job.get("a").cloned().unwrap_or(Value::Array(vec![]));
                kwargs = job.get("k").cloned().unwrap_or(Value::Object(Map::new()));
                enqueue_time_ms = job.get("et").and_then(Value::as_i64).unwrap_or(0);
                let enqueue_try = job.get("t").and_then(Value::as_i64);
                if !ctx.registry.functions.contains_key(function_name.as_str()) {
                    tracing::warn!("job {job_id}, function '{function_name}' not found");
                    Some(fail_early(format!("function '{function_name}' not found")))
                } else {
                    if let Some(t) = enqueue_try {
                        if t > job_try {
                            job_try = t;
                            redis::cmd("SETEX")
                                .arg(format!("{RETRY_PREFIX}{job_id}"))
                                .arg(88400)
                                .arg(job_try.to_string())
                                .query_async::<()>(&mut con)
                                .await?;
                        }
                    }
                    if job_try > q.max_tries {
                        tracing::warn!(
                            "{job_id}:{function_name} max retries {} exceeded",
                            q.max_tries
                        );
                        Some(fail_early(format!("max {} retries exceeded", q.max_tries)))
                    } else {
                        None
                    }
                }
            }
        },
    };

    if let Some(outcome) = early {
        // finish_failed_job
        ctx.counters.failed.fetch_add(1, Ordering::Relaxed);
        let data = serialize_result(
            &function_name,
            &args,
            &kwargs,
            job_try,
            enqueue_time_ms,
            &outcome,
            start_ms,
            now_ms(),
            q.name,
            &job_id,
        );
        redis::pipe()
            .atomic()
            .cmd("DEL")
            .arg(format!("{RETRY_PREFIX}{job_id}"))
            .arg(format!("{IN_PROGRESS_PREFIX}{job_id}"))
            .arg(format!("{ARQ_JOB_KEY_PREFIX}{job_id}"))
            .ignore()
            .cmd("ZREM")
            .arg(ABORT_SS)
            .arg(&job_id)
            .ignore()
            .cmd("ZREM")
            .arg(q.name)
            .arg(&job_id)
            .ignore()
            .cmd("SET")
            .arg(format!("{RESULT_PREFIX}{job_id}"))
            .arg(data)
            .arg("PX")
            .arg(KEEP_RESULT_MS)
            .ignore()
            .query_async::<()>(&mut con)
            .await?;
        return Ok(());
    }

    let spec = ctx.registry.functions[function_name.as_str()];
    let pos_args: Vec<Value> = match &args {
        Value::Array(a) => a.clone(),
        _ => vec![],
    };
    let kw: Map<String, Value> = match &kwargs {
        Value::Object(o) => o.clone(),
        _ => Map::new(),
    };
    let extra = if job_try > 1 {
        format!(" try={job_try}")
    } else {
        String::new()
    };
    let start_ms = now_ms();
    tracing::info!(
        "{:6.2}s → {job_id}:{function_name}({}){extra} (delayed {} ms)",
        (start_ms - enqueue_time_ms) as f64 / 1000.0,
        args,
        start_ms - score
    );
    let fut = (spec.run)(ctx.state.clone(), pos_args, kw);
    let outcome = match tokio::time::timeout(Duration::from_secs(q.job_timeout_s), fut).await {
        Ok(Ok(v)) => {
            ctx.counters.complete.fetch_add(1, Ordering::Relaxed);
            tracing::info!(
                "{:6.2}s ← {job_id}:{function_name} ● {}",
                (now_ms() - start_ms) as f64 / 1000.0,
                truncate(&v.to_string(), 300)
            );
            JobOutcome::Ok(v)
        }
        Ok(Err(e)) => {
            ctx.counters.failed.fetch_add(1, Ordering::Relaxed);
            tracing::error!(
                "{:6.2}s ! {job_id}:{function_name} failed, {}",
                (now_ms() - start_ms) as f64 / 1000.0,
                e
            );
            JobOutcome::Raised(e)
        }
        Err(_) => {
            ctx.counters.failed.fetch_add(1, Ordering::Relaxed);
            tracing::error!("{job_id}:{function_name} failed, TimeoutError");
            JobOutcome::Raised(JobError::new("TimeoutError", ""))
        }
    };
    let finished_ms = now_ms();
    let data = serialize_result(
        &function_name,
        &args,
        &kwargs,
        job_try,
        enqueue_time_ms,
        &outcome,
        start_ms,
        finished_ms,
        q.name,
        &job_id,
    );
    // finish_job(finish=True)
    redis::pipe()
        .atomic()
        .cmd("SET")
        .arg(format!("{RESULT_PREFIX}{job_id}"))
        .arg(data)
        .arg("PX")
        .arg(KEEP_RESULT_MS)
        .ignore()
        .cmd("ZREM")
        .arg(ABORT_SS)
        .arg(&job_id)
        .ignore()
        .cmd("ZREM")
        .arg(q.name)
        .arg(&job_id)
        .ignore()
        .cmd("DEL")
        .arg(format!("{IN_PROGRESS_PREFIX}{job_id}"))
        .arg(format!("{RETRY_PREFIX}{job_id}"))
        .arg(format!("{ARQ_JOB_KEY_PREFIX}{job_id}"))
        .ignore()
        .query_async::<()>(&mut con)
        .await?;
    Ok(())
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(n).collect();
        t.push('…');
        t
    }
}

/// Run the consumer for `queue` until SIGTERM/SIGINT. Returns the exit
/// code.
pub async fn run(state: AppState, queue: &str) -> i32 {
    let Some(settings) = queue_settings(queue) else {
        eprintln!("unknown queue: {queue}");
        return 2;
    };
    let mut registry = Registry::default();
    crate::jobs_ai::register(&mut registry);
    registry.functions.retain(|_, s| s.queue == settings.name);
    if registry.functions.is_empty() {
        // arq: "at least one function or cron_job must be registered"
        eprintln!("queue {queue}: at least one function or cron_job must be registered");
        return 1;
    }
    let client = match redis::Client::open(state.config.redis_url.as_str()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("worker {queue}: bad REDIS_URL: {e}");
            return 1;
        }
    };
    let con = loop {
        match redis::aio::ConnectionManager::new(client.clone()).await {
            Ok(c) => break c,
            Err(e) => {
                tracing::warn!("worker {queue}: redis not reachable ({e}); retrying in 1s");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    };
    let mut names: Vec<&str> = registry.functions.keys().copied().collect();
    names.sort();
    tracing::info!(
        "Starting worker for {} functions: {} (queue={}, max_jobs={}, max_tries={}, job_timeout={}s)",
        names.len(),
        names.join(", "),
        settings.name,
        settings.max_jobs,
        settings.max_tries,
        settings.job_timeout_s
    );
    let ctx = Arc::new(Ctx {
        state,
        settings,
        registry,
        counters: Counters::default(),
    });
    let in_progress_ms = (settings.job_timeout_s + 10) * 1000;
    let read_limit = std::cmp::max(settings.max_jobs * 5, 100);
    let claim = redis::Script::new(CLAIM_LUA);
    let mut tasks: HashMap<String, tokio::task::JoinHandle<()>> = HashMap::new();
    let mut last_health = std::time::Instant::now() - Duration::from_secs(HEALTH_INTERVAL_S + 1);
    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);
    let mut con_poll = con.clone();
    loop {
        tasks.retain(|_, t| !t.is_finished());
        if tasks.len() < settings.max_jobs {
            let ids: redis::RedisResult<Vec<String>> = redis::cmd("ZRANGEBYSCORE")
                .arg(settings.name)
                .arg("-inf")
                .arg(now_ms())
                .arg("LIMIT")
                .arg(0)
                .arg(read_limit)
                .query_async(&mut con_poll)
                .await;
            match ids {
                Ok(ids) => {
                    for job_id in ids {
                        if tasks.len() >= settings.max_jobs {
                            break;
                        }
                        if tasks.contains_key(&job_id) {
                            continue;
                        }
                        let claimed: redis::RedisResult<Option<String>> = claim
                            .key(format!("{IN_PROGRESS_PREFIX}{job_id}"))
                            .key(settings.name)
                            .arg(&job_id)
                            .arg(now_ms())
                            .arg(in_progress_ms)
                            .invoke_async(&mut con_poll)
                            .await;
                        let score = match claimed {
                            Ok(Some(s)) => s.parse::<f64>().unwrap_or(0.0) as i64,
                            Ok(None) => continue,
                            Err(e) => {
                                tracing::warn!("claim {job_id}: {e}");
                                continue;
                            }
                        };
                        let c = ctx.clone();
                        let con_job = con.clone();
                        let id = job_id.clone();
                        tasks.insert(
                            job_id,
                            tokio::spawn(async move {
                                if let Err(e) = run_job(c, con_job, id.clone(), score).await {
                                    tracing::error!("job {id}: redis error while running: {e}");
                                }
                            }),
                        );
                    }
                }
                Err(e) => tracing::warn!("worker poll failed: {e}"),
            }
        }
        if last_health.elapsed() >= Duration::from_secs(HEALTH_INTERVAL_S) {
            let info = format!(
                "{} j_complete={} j_failed={} j_retried={} j_ongoing={} queued={}",
                chrono::Utc::now().format("%b-%d %H:%M:%S"),
                ctx.counters.complete.load(Ordering::Relaxed),
                ctx.counters.failed.load(Ordering::Relaxed),
                ctx.counters.retried.load(Ordering::Relaxed),
                tasks.len(),
                redis::cmd("ZCARD")
                    .arg(settings.name)
                    .query_async::<i64>(&mut con_poll)
                    .await
                    .unwrap_or(0)
            );
            let _ = redis::cmd("PSETEX")
                .arg(format!("{}{HEALTH_SUFFIX}", settings.name))
                .arg((HEALTH_INTERVAL_S + 1) * 1000)
                .arg(&info)
                .query_async::<()>(&mut con_poll)
                .await;
            tracing::info!("recording health: {info}");
            last_health = std::time::Instant::now();
        }
        tokio::select! {
            _ = &mut shutdown => break,
            _ = tokio::time::sleep(POLL_DELAY) => {}
        }
    }
    // arq on a signal: running jobs are cancelled and run again later
    // (CancelledError → retry: only the in-progress key is removed).
    let running: Vec<String> = tasks.keys().cloned().collect();
    for (_, t) in tasks.drain() {
        t.abort();
    }
    for job_id in running {
        ctx.counters.retried.fetch_add(1, Ordering::Relaxed);
        let _ = redis::cmd("DEL")
            .arg(format!("{IN_PROGRESS_PREFIX}{job_id}"))
            .query_async::<()>(&mut con_poll)
            .await;
        tracing::info!("{job_id} cancelled, will be run again");
    }
    tracing::info!("shutdown on signal");
    0
}

async fn shutdown_signal() {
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unpickles_bridge_job() {
        let b = crate::jobs::serialize_job(
            "ingest_knowledge_run",
            &[crate::jobs::ArqArg::from("r1")],
            &[("limit", crate::jobs::ArqArg::Int(1_764_765_000_000))],
            1_764_765_000_000,
        );
        let v = unpickle(&b).unwrap();
        assert_eq!(
            v,
            json!({"t": null, "f": "ingest_knowledge_run", "a": ["r1"],
                   "k": {"limit": 1_764_765_000_000_i64}, "et": 1_764_765_000_000_i64})
        );
    }

    /// `pickle.dumps({'t': None, 'f': 'ingest_knowledge_run', 'a': ('x',),
    /// 'k': {}, 'et': 5}, protocol=5)` from CPython 3.12.
    #[test]
    fn unpickles_cpython_protocol5() {
        let hex = "8005953c000000000000007d94288c0174944e8c0166948c14696e676573745f6b6e6f776c656467655f72756e948c0161948c01789485948c016b947d948c026574944b05752e";
        let bytes: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect();
        let v = unpickle(&bytes).unwrap();
        assert_eq!(v["f"], json!("ingest_knowledge_run"));
        assert_eq!(v["a"], json!(["x"]));
        assert_eq!(v["et"], json!(5));
    }

    #[test]
    fn result_roundtrips_through_own_reader() {
        let data = serialize_result(
            "ingest_knowledge_run",
            &json!(["r"]),
            &json!({}),
            1,
            10,
            &JobOutcome::Ok(json!({"ok": true, "stats": {"n": 1.5, "l": [1, "a"]}})),
            11,
            12,
            "ai",
            "abc",
        );
        let v = unpickle(&data).unwrap();
        assert_eq!(
            v["r"],
            json!({"ok": true, "stats": {"n": 1.5, "l": [1, "a"]}})
        );
        assert_eq!(v["s"], json!(true));
        assert_eq!(v["q"], json!("ai"));
    }
}
