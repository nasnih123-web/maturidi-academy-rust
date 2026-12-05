//! The original API lifespan's maintenance loops, ported (ADR-190):
//!
//! - `run_ws_ticket_cleanup_loop` (`auth/service.py`, P1-6): hourly
//!   `purge_expired_ws_tickets` — expired tickets, plus used tickets
//!   older than the 1 h grace;
//! - `run_hifz_retention_loop` (`quran/hifz_retention.py`, P1-4): daily
//!   `purge_expired_hifz_data`; the first pass is a dry run; every key
//!   defaults to null (unlimited), so nothing is deleted until an admin
//!   sets a policy.
//!
//! Both loops sleep FIRST (like Python) and only log on error.

use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::Value;
use uuid::Uuid;

use crate::db::{Arg, Db, IntoArg};
use crate::errors::ApiError;
use crate::Config;

pub const WS_TICKET_CLEANUP_INTERVAL: Duration = Duration::from_secs(3600);
pub const WS_TICKET_USED_GRACE_SECONDS: i64 = 3600;
pub const HIFZ_RETENTION_INTERVAL: Duration = Duration::from_secs(86_400);

/// `purge_expired_ws_tickets(db, used_grace_seconds=3600)` → rows deleted.
pub async fn purge_expired_ws_tickets(db: &Db, now: DateTime<Utc>) -> Result<u64, ApiError> {
    db.execute(
        "DELETE FROM ws_tickets WHERE expires_at <= ? \
         OR (used_at IS NOT NULL AND used_at <= ?)",
        &[
            now.into_arg(),
            (now - chrono::Duration::seconds(WS_TICKET_USED_GRACE_SECONDS)).into_arg(),
        ],
    )
    .await
}

pub async fn run_ws_ticket_cleanup_loop(db: Db, interval: Duration) {
    loop {
        tokio::time::sleep(interval).await;
        match purge_expired_ws_tickets(&db, Utc::now()).await {
            Ok(0) => {}
            Ok(n) => tracing::info!("ws ticket cleanup: {n} tickets purged"),
            Err(err) => tracing::warn!("ws ticket cleanup failed: {err:?}"),
        }
    }
}

pub const RETENTION_KEYS: [&str; 6] = [
    "quran.hifz_retention.attempts_days",
    "quran.hifz_retention.mistakes_days",
    "quran.hifz_retention.tests_days",
    "quran.hifz_retention.reviews_inactive_days",
    "quran.hifz_retention.tasmi_days",
    "quran.hifz_retention.plans_days",
];

/// `int(raw)` for a JSON-typed setting value (null = unlimited).
fn as_days(v: &Value) -> Result<Option<i64>, ApiError> {
    match v {
        Value::Null => Ok(None),
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f.trunc() as i64))
            .map(Some)
            .ok_or_else(ApiError::internal),
        Value::String(s) => s
            .trim()
            .parse::<i64>()
            .map(Some)
            .map_err(|_| ApiError::internal()),
        Value::Bool(b) => Ok(Some(*b as i64)),
        _ => Err(ApiError::internal()),
    }
}

/// `get_retention_policy(db)`.
pub async fn get_retention_policy(
    db: &Db,
    config: &Config,
) -> Result<BTreeMap<String, Option<i64>>, ApiError> {
    let mut policy = BTreeMap::new();
    for key in RETENTION_KEYS {
        let raw = crate::settings::get_typed_setting(db, config, key, Value::Null).await?;
        policy.insert(key.to_string(), as_days(&raw)?);
    }
    Ok(policy)
}

async fn ids(db: &Db, sql: &str, args: &[Arg]) -> Result<Vec<Uuid>, ApiError> {
    let rows = db.fetch_all(sql, args).await?;
    rows.iter().map(|r| r.try_get::<Uuid, _>("id")).collect()
}

fn in_list(n: usize) -> String {
    vec!["?"; n].join(", ")
}

fn id_args(ids: &[Uuid]) -> Vec<Arg> {
    ids.iter().map(|i| i.into_arg()).collect()
}

/// Ordered per-table counts, the keys and order of Python's `counts`.
pub type RetentionCounts = Vec<(&'static str, usize)>;

/// `purge_expired_hifz_data(db, policy, dry_run, now)`.
pub async fn purge_expired_hifz_data(
    db: &Db,
    policy: &BTreeMap<String, Option<i64>>,
    dry_run: bool,
    now: DateTime<Utc>,
) -> Result<RetentionCounts, ApiError> {
    let days = |k: &str| policy.get(k).copied().flatten();
    let cutoff = |d: i64| now - chrono::Duration::days(d);
    let mut attempt_ids = Vec::new();
    let mut mistake_ids = Vec::new();
    let mut test_ids = Vec::new();
    let mut plan_ids = Vec::new();
    let mut review_ids = Vec::new();
    let mut tasmi_ids = Vec::new();
    let mut score_ids = Vec::new();
    let mut question_ids = Vec::new();
    let mut item_ids = Vec::new();

    if let Some(d) = days("quran.hifz_retention.attempts_days") {
        attempt_ids = ids(
            db,
            "SELECT id FROM hifz_attempts WHERE status = 'completed' \
             AND COALESCE(completed_at, updated_at) <= ?",
            &[cutoff(d).into_arg()],
        )
        .await?;
        if !attempt_ids.is_empty() {
            let list = in_list(attempt_ids.len());
            score_ids = ids(
                db,
                &format!("SELECT id FROM hifz_word_scores WHERE attempt_id IN ({list})"),
                &id_args(&attempt_ids),
            )
            .await?;
            mistake_ids = ids(
                db,
                &format!("SELECT id FROM hifz_mistakes WHERE attempt_id IN ({list})"),
                &id_args(&attempt_ids),
            )
            .await?;
        }
    }
    if let Some(d) = days("quran.hifz_retention.mistakes_days") {
        let mut args = vec![cutoff(d).into_arg()];
        // `~attempt_id.in_([])` is always true in SQLAlchemy.
        let exclude = if attempt_ids.is_empty() {
            String::new()
        } else {
            args.extend(id_args(&attempt_ids));
            format!(" AND attempt_id NOT IN ({})", in_list(attempt_ids.len()))
        };
        let extra = ids(
            db,
            &format!(
                "SELECT id FROM hifz_mistakes WHERE created_at <= ? \
                 AND attempt_id IN (SELECT id FROM hifz_attempts WHERE status = 'completed'){exclude}"
            ),
            &args,
        )
        .await?;
        mistake_ids.extend(extra);
    }
    if let Some(d) = days("quran.hifz_retention.tests_days") {
        test_ids = ids(
            db,
            "SELECT id FROM hifz_tests WHERE status = 'completed' \
             AND COALESCE(completed_at, started_at) <= ?",
            &[cutoff(d).into_arg()],
        )
        .await?;
        if !test_ids.is_empty() {
            question_ids = ids(
                db,
                &format!(
                    "SELECT id FROM hifz_test_questions WHERE test_id IN ({})",
                    in_list(test_ids.len())
                ),
                &id_args(&test_ids),
            )
            .await?;
        }
    }
    if let Some(d) = days("quran.hifz_retention.plans_days") {
        plan_ids = ids(
            db,
            "SELECT id FROM hifz_plans WHERE status = 'completed' \
             AND COALESCE(completed_at, updated_at) <= ?",
            &[cutoff(d).into_arg()],
        )
        .await?;
        if !plan_ids.is_empty() {
            item_ids = ids(
                db,
                &format!(
                    "SELECT id FROM hifz_plan_items WHERE plan_id IN ({})",
                    in_list(plan_ids.len())
                ),
                &id_args(&plan_ids),
            )
            .await?;
        }
    }
    if let Some(d) = days("quran.hifz_retention.reviews_inactive_days") {
        review_ids = ids(
            db,
            "SELECT id FROM hifz_reviews WHERE COALESCE(last_reviewed_at, updated_at, created_at) <= ?",
            &[cutoff(d).into_arg()],
        )
        .await?;
    }
    if let Some(d) = days("quran.hifz_retention.tasmi_days") {
        tasmi_ids = ids(
            db,
            "SELECT id FROM hifz_tasmi_sessions WHERE status = 'completed' \
             AND COALESCE(completed_at, updated_at) <= ?",
            &[cutoff(d).into_arg()],
        )
        .await?;
    }

    let counts: RetentionCounts = vec![
        ("hifz_word_scores", score_ids.len()),
        ("hifz_mistakes", mistake_ids.len()),
        ("hifz_attempts", attempt_ids.len()),
        ("hifz_test_questions", question_ids.len()),
        ("hifz_tests", test_ids.len()),
        ("hifz_plan_items", item_ids.len()),
        ("hifz_plans", plan_ids.len()),
        ("hifz_reviews", review_ids.len()),
        ("hifz_tasmi_sessions", tasmi_ids.len()),
    ];
    if dry_run {
        tracing::info!(
            "hifz retention dry-run: would delete {}",
            fmt_counts(&counts)
        );
        return Ok(counts);
    }
    // One transaction, in the original's delete order.
    let mut tx = db.begin().await?;
    let plan: [(&str, &Vec<Uuid>); 9] = [
        ("hifz_word_scores", &score_ids),
        ("hifz_mistakes", &mistake_ids),
        ("hifz_attempts", &attempt_ids),
        ("hifz_test_questions", &question_ids),
        ("hifz_tests", &test_ids),
        ("hifz_plan_items", &item_ids),
        ("hifz_plans", &plan_ids),
        ("hifz_reviews", &review_ids),
        ("hifz_tasmi_sessions", &tasmi_ids),
    ];
    for (table, list) in plan {
        if list.is_empty() {
            continue;
        }
        tx.execute(
            &format!("DELETE FROM {table} WHERE id IN ({})", in_list(list.len())),
            &id_args(list),
        )
        .await?;
    }
    tx.commit().await?;
    if counts.iter().any(|(_, n)| *n > 0) {
        tracing::info!("hifz retention: deleted {}", fmt_counts(&counts));
    }
    Ok(counts)
}

/// Python's `%s` of the counts dict.
pub fn fmt_counts(counts: &RetentionCounts) -> String {
    format!(
        "{{{}}}",
        counts
            .iter()
            .map(|(k, n)| format!("'{k}': {n}"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

pub async fn run_hifz_retention_loop(
    db: Db,
    config: Config,
    interval: Duration,
    dry_run_first: bool,
) {
    let mut first = true;
    loop {
        tokio::time::sleep(interval).await;
        let dry = dry_run_first && first;
        let result = async {
            let policy = get_retention_policy(&db, &config).await?;
            purge_expired_hifz_data(&db, &policy, dry, Utc::now()).await
        }
        .await;
        match result {
            Ok(counts) if dry => {
                tracing::info!(
                    "hifz retention: first pass dry-run done {}",
                    fmt_counts(&counts)
                )
            }
            Ok(counts) if counts.iter().any(|(_, n)| *n > 0) => {
                tracing::info!("hifz retention: purged {}", fmt_counts(&counts))
            }
            Ok(_) => {}
            Err(err) => tracing::warn!("hifz retention loop failed: {err:?}"),
        }
        first = false;
    }
}
