//! `maturidi-api-rs worker` — the Rust background runtime (ADR-190).
//!
//! One process runs:
//! - the domain-event dispatcher (the only one: the Python sidecar's is
//!   parked), `DISPATCHER_POLL_INTERVAL` (default 1 s);
//! - the arq-compatible consumers + cron scheduler for the queues in
//!   `WORKER_QUEUES` (default `notifications,analytics`; `telegram` and
//!   `ai` may be added — compose runs those as their own
//!   `worker <queue>` services), crons on the `pg_try_advisory_lock`
//!   leader only;
//! - the ws_tickets cleanup (hourly) and hifz retention (daily, first
//!   pass dry-run) loops of the original API lifespan.
//!
//! The widget usage flush stays in the API process (it owns the
//! in-process fallback buffer); see `usage_counter.rs`.
//!
//! Exit codes: 0 after SIGTERM/SIGINT, 1 when the database is missing or
//! Redis is unavailable outside `APP_ENV=dev` (FIX2-05 fail-fast).

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use crate::arq_worker::{self, JobCtx, QueueSpec, QueueWorker};
use crate::db::Db;
use crate::dispatcher::{self, Bus};
use crate::maintenance;
use crate::Config;

/// Queues selected by `WORKER_QUEUES` (comma list; `none` = no consumer).
pub fn selected_queues(raw: Option<&str>) -> Result<Vec<QueueSpec>, String> {
    let raw = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("notifications,analytics");
    if raw.eq_ignore_ascii_case("none") {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for name in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let spec = match name {
            "notifications" => arq_worker::NOTIFICATIONS,
            "analytics" => arq_worker::ANALYTICS,
            "telegram" => arq_worker::TELEGRAM,
            "ai" => arq_worker::AI,
            other => {
                return Err(format!(
                    "WORKER_QUEUES: unknown or non-Rust queue {other:?} (Rust runs notifications, analytics, telegram, ai)"
                ))
            }
        };
        if !out.iter().any(|q: &QueueSpec| q.name == spec.name) {
            out.push(spec);
        }
    }
    Ok(out)
}

/// Run the worker until a shutdown signal. Returns the exit code.
pub async fn run(config: Config) -> i32 {
    let queues = match selected_queues(std::env::var("WORKER_QUEUES").ok().as_deref()) {
        Ok(q) => q,
        Err(err) => {
            eprintln!("refusing to start worker: {err}");
            return 2;
        }
    };
    let Some(url) = config.database_url.clone() else {
        eprintln!("refusing to start worker: DATABASE_URL is not set");
        return 1;
    };
    let db = match Db::connect(&url).await {
        Ok(db) => db,
        Err(err) => {
            eprintln!("refusing to start worker: database unavailable: {err}");
            return 1;
        }
    };
    let bus = match dispatcher::create_event_bus(&config.app_env, &config.redis_url).await {
        Ok(bus) => bus,
        Err(err) => {
            eprintln!("refusing to start worker: {err}");
            return 1;
        }
    };
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let mut handles = Vec::new();

    let poll = Duration::from_secs_f64(config.dispatcher_poll_interval.max(0.05));
    handles.push(tokio::spawn(dispatcher::run_dispatcher(
        db.clone(),
        bus.clone(),
        poll,
        stop_rx.clone(),
    )));

    match (&bus, queues.is_empty()) {
        (_, true) => tracing::info!("arq consumer: WORKER_QUEUES=none — no queue consumed"),
        (Bus::Redis(conn), false) => {
            let leader = Arc::new(AtomicBool::new(false));
            handles.push(tokio::spawn(arq_worker::run_leader_election(
                db.clone(),
                config.database_url.clone(),
                leader.clone(),
                stop_rx.clone(),
            )));
            let ctx = JobCtx {
                db: db.clone(),
                config: config.clone(),
                http: reqwest::Client::builder()
                    .timeout(Duration::from_secs(20))
                    .build()
                    .unwrap_or_else(|_| reqwest::Client::new()),
                github_api_base: crate::crons::GITHUB_API_BASE.to_string(),
            };
            // Plain-function handlers (telegram, ai) take the AppState.
            let state = crate::AppState::with_db(config.clone(), Some(db.clone()));
            let registry = arq_worker::default_registry();
            for spec in queues {
                let w = QueueWorker::new(spec, conn.clone(), ctx.clone(), leader.clone())
                    .with_jobs(state.clone(), registry.clone());
                handles.push(tokio::spawn(w.run(stop_rx.clone())));
            }
        }
        (_, false) => tracing::warn!(
            "arq consumer: no Redis (dev memory bus) — queued jobs and crons are not run"
        ),
    }

    let ws_db = db.clone();
    let ws_task = tokio::spawn(maintenance::run_ws_ticket_cleanup_loop(
        ws_db,
        maintenance::WS_TICKET_CLEANUP_INTERVAL,
    ));
    let hifz_task = tokio::spawn(maintenance::run_hifz_retention_loop(
        db.clone(),
        config.clone(),
        maintenance::HIFZ_RETENTION_INTERVAL,
        true,
    ));

    tracing::info!("maturidi-api-rs worker started (env={})", config.app_env);
    arq_worker::shutdown_signal().await;
    tracing::info!("worker: shutdown requested");
    let _ = stop_tx.send(true);
    ws_task.abort();
    hifz_task.abort();
    for h in handles {
        let _ = tokio::time::timeout(Duration::from_secs(130), h).await;
    }
    tracing::info!("worker: stopped");
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_selection() {
        let names = |v: Vec<QueueSpec>| v.into_iter().map(|q| q.name).collect::<Vec<_>>();
        assert_eq!(
            names(selected_queues(None).unwrap()),
            vec!["notifications", "analytics"]
        );
        assert_eq!(
            names(selected_queues(Some("analytics")).unwrap()),
            vec!["analytics"]
        );
        assert!(selected_queues(Some("none")).unwrap().is_empty());
        assert_eq!(
            names(selected_queues(Some("telegram,ai")).unwrap()),
            vec!["telegram", "ai"]
        );
        assert!(selected_queues(Some("media")).is_err());
    }
}
