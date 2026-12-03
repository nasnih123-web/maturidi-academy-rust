//! ARQ-compatible job enqueue bridge (ADR-188).
//!
//! The background workers stay Python (`python -m app.worker <queue>`,
//! arq 0.28.0 pinned in the original repo's `apps/api/requirements.txt`).
//! This module writes jobs exactly the way `arq.ArqRedis.enqueue_job`
//! does, so a Python worker picks them up unchanged:
//!
//! - `PSETEX arq:job:<job_id> <expires_ms> <pickle>` where the pickle is
//!   `{'t': None, 'f': <function>, 'a': (<args>,), 'k': {<kwargs>},
//!   'et': <enqueue_ms>}` (`arq/jobs.py: serialize_job`, default
//!   serializer `pickle.dumps`);
//! - `ZADD <queue_name> <enqueue_ms> <job_id>` (no defer: score is the
//!   enqueue time);
//! - `expires_ms` = `expires_extra_ms` = 86 400 000 (1 day,
//!   `arq/constants.py`);
//! - job id = `uuid4().hex` (32 lowercase hex chars).
//!
//! Both commands run in one `MULTI`/`EXEC`, like arq's pipeline. arq
//! also `WATCH`es the key to refuse a duplicate `_job_id`; Rust never
//! passes a caller-chosen id (always a fresh uuid4), so the watch has
//! nothing to guard and is omitted.
//!
//! The bridge is OFF unless `JOB_BRIDGE=arq`: every trigger then keeps
//! its earlier honest `enqueued: false` (the Redis-down path Python
//! itself takes). With the bridge on, a Redis error is still an honest
//! `false`, never a 5xx — the Python `except Exception: enqueued = False`.

use std::time::Duration;

use crate::AppState;

/// `arq/constants.py: expires_extra_ms`.
pub const ARQ_EXPIRES_MS: u64 = 86_400_000;
/// `arq/constants.py: job_key_prefix`.
pub const ARQ_JOB_KEY_PREFIX: &str = "arq:job:";

/// The six queues of `app/core/queues.py: QUEUES`. The ZADD key is the
/// bare name (WorkerSettings.queue_name = the QUEUES key).
pub const QUEUES: &[&str] = &[
    "critical",
    "ai",
    "media",
    "telegram",
    "notifications",
    "analytics",
];

const ENQUEUE_TIMEOUT: Duration = Duration::from_secs(3);

/// A job argument value. Only what the six triggers need.
#[derive(Debug, Clone, PartialEq)]
pub enum ArqArg {
    Str(String),
    Int(i64),
}

impl From<&str> for ArqArg {
    fn from(s: &str) -> Self {
        ArqArg::Str(s.to_string())
    }
}
impl From<String> for ArqArg {
    fn from(s: String) -> Self {
        ArqArg::Str(s)
    }
}
impl From<i64> for ArqArg {
    fn from(n: i64) -> Self {
        ArqArg::Int(n)
    }
}

// --- minimal pickle writer (protocol 2) ------------------------------------
// Opcodes from CPython Lib/pickle.py.
const PROTO: u8 = 0x80;
const STOP: u8 = b'.';
const NONE: u8 = b'N';
const EMPTY_DICT: u8 = b'}';
const EMPTY_TUPLE: u8 = b')';
const MARK: u8 = b'(';
const TUPLE: u8 = b't';
const SETITEMS: u8 = b'u';
const BINUNICODE: u8 = b'X';
const BININT: u8 = b'J';
const LONG1: u8 = 0x8a;

fn p_str(out: &mut Vec<u8>, s: &str) {
    out.push(BINUNICODE);
    out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}

fn p_int(out: &mut Vec<u8>, n: i64) {
    if let Ok(small) = i32::try_from(n) {
        out.push(BININT);
        out.extend_from_slice(&small.to_le_bytes());
        return;
    }
    // LONG1: minimal little-endian two's complement.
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
    out.push(LONG1);
    out.push(bytes.len() as u8);
    out.extend_from_slice(&bytes);
}

fn p_arg(out: &mut Vec<u8>, a: &ArqArg) {
    match a {
        ArqArg::Str(s) => p_str(out, s),
        ArqArg::Int(n) => p_int(out, *n),
    }
}

/// `arq.jobs.serialize_job(function, args, kwargs, job_try=None,
/// enqueue_time_ms)` with the default `pickle.dumps` serializer — the
/// exact dict shape and key order arq writes. `pickle.loads` of the
/// result equals `{'t': None, 'f': function, 'a': tuple(args),
/// 'k': dict(kwargs), 'et': enqueue_time_ms}`.
pub fn serialize_job(
    function: &str,
    args: &[ArqArg],
    kwargs: &[(&str, ArqArg)],
    enqueue_time_ms: i64,
) -> Vec<u8> {
    let mut out = vec![PROTO, 2, EMPTY_DICT, MARK];
    p_str(&mut out, "t");
    out.push(NONE);
    p_str(&mut out, "f");
    p_str(&mut out, function);
    p_str(&mut out, "a");
    if args.is_empty() {
        out.push(EMPTY_TUPLE);
    } else {
        out.push(MARK);
        for a in args {
            p_arg(&mut out, a);
        }
        out.push(TUPLE);
    }
    p_str(&mut out, "k");
    out.push(EMPTY_DICT);
    if !kwargs.is_empty() {
        out.push(MARK);
        for (k, v) in kwargs {
            p_str(&mut out, k);
            p_arg(&mut out, v);
        }
        out.push(SETITEMS);
    }
    p_str(&mut out, "et");
    p_int(&mut out, enqueue_time_ms);
    out.push(SETITEMS);
    out.push(STOP);
    out
}

/// `JOB_BRIDGE=arq` turns the bridge on.
pub fn bridge_enabled(state: &AppState) -> bool {
    state.config.job_bridge.trim().eq_ignore_ascii_case("arq")
}

/// Enqueue `function(*args, **kwargs)` on `queue` the way
/// `ArqRedis.enqueue_job(..., _queue_name=queue)` does. Returns the job
/// id, or `None` when the bridge is off, the queue is unknown, or Redis
/// fails (the caller reports `enqueued: false`).
pub async fn enqueue(
    state: &AppState,
    queue: &str,
    function: &str,
    args: &[ArqArg],
    kwargs: &[(&str, ArqArg)],
) -> Option<String> {
    if !bridge_enabled(state) || !QUEUES.contains(&queue) {
        return None;
    }
    let job_id = uuid::Uuid::new_v4().simple().to_string();
    let et = chrono::Utc::now().timestamp_millis();
    let payload = serialize_job(function, args, kwargs, et);
    let key = format!("{ARQ_JOB_KEY_PREFIX}{job_id}");
    let url = state.config.redis_url.clone();
    let id = job_id.clone();
    let queue = queue.to_string();
    let fut = async move {
        let client = redis::Client::open(url.as_str()).ok()?;
        let mut conn = client.get_multiplexed_async_connection().await.ok()?;
        redis::pipe()
            .atomic()
            .cmd("PSETEX")
            .arg(&key)
            .arg(ARQ_EXPIRES_MS)
            .arg(payload)
            .ignore()
            .cmd("ZADD")
            .arg(&queue)
            .arg(et)
            .arg(&id)
            .ignore()
            .query_async::<()>(&mut conn)
            .await
            .ok()?;
        Some(())
    };
    match tokio::time::timeout(ENQUEUE_TIMEOUT, fut).await {
        Ok(Some(())) => {
            tracing::info!(job_id = %job_id, function, "arq job enqueued");
            Some(job_id)
        }
        _ => {
            tracing::warn!(function, "arq enqueue failed — enqueued=false");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bytes verified with CPython 3.12 `pickle.loads`:
    /// `{'t': None, 'f': 'ingest_knowledge_run', 'a': ('r1',), 'k': {},
    /// 'et': 1764765000000}`.
    #[test]
    fn serialize_positional_job() {
        let b = serialize_job(
            "ingest_knowledge_run",
            &[ArqArg::from("r1")],
            &[],
            1_764_765_000_000,
        );
        let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
        assert_eq!(hex, POSITIONAL_HEX);
    }

    /// `{'t': None, 'f': 'telegram_import_channel', 'a': (), 'k':
    /// {'channel': 'c', 'limit': 100, 'actor_id': 'u'}, 'et': 5}`.
    #[test]
    fn serialize_kwargs_job() {
        let b = serialize_job(
            "telegram_import_channel",
            &[],
            &[
                ("channel", ArqArg::from("c")),
                ("limit", ArqArg::Int(100)),
                ("actor_id", ArqArg::from("u")),
            ],
            5,
        );
        let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
        assert_eq!(hex, KWARGS_HEX);
    }

    #[test]
    fn long1_encoding_is_minimal() {
        let mut v = Vec::new();
        p_int(&mut v, 1_764_765_000_000);
        assert_eq!(v[0], LONG1);
        assert_eq!(v[1], 6);
        let mut v = Vec::new();
        p_int(&mut v, -3_000_000_000);
        assert_eq!(v, vec![LONG1, 5, 0x00, 0xa2, 0x2f, 0x4d, 0xff]);
    }

    /// When a python3 is on PATH, `pickle.loads` the bytes and compare
    /// with the dict arq itself would build. Skipped without python3.
    #[test]
    fn python_pickle_roundtrip_when_available() {
        let b = serialize_job(
            "telegram_publish_message",
            &[],
            &[("published_id", ArqArg::from("abc"))],
            1_764_765_000_123,
        );
        let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
        let script = format!(
            "import pickle,sys; d=pickle.loads(bytes.fromhex('{hex}')); \
             e={{'t': None, 'f': 'telegram_publish_message', 'a': (), \
             'k': {{'published_id': 'abc'}}, 'et': 1764765000123}}; \
             sys.exit(0 if d==e and list(d)==list(e) else 1)"
        );
        match std::process::Command::new("python3")
            .arg("-c")
            .arg(&script)
            .status()
        {
            Ok(s) => assert!(s.success(), "python pickle.loads mismatch"),
            Err(_) => eprintln!("python3 not found — round-trip skipped"),
        }
    }

    const POSITIONAL_HEX: &str = "80027d285801000000744e5801000000665814000000696e676573745f6b6e6f776c656467655f72756e58010000006128580200000072317458010000006b7d580200000065748a0640e130e49a01752e";
    const KWARGS_HEX: &str = "80027d285801000000744e580100000066581700000074656c656772616d5f696d706f72745f6368616e6e656c5801000000612958010000006b7d2858070000006368616e6e656c58010000006358050000006c696d69744a6400000058080000006163746f725f696458010000007575580200000065744a05000000752e";
}
