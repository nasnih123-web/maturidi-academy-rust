use std::net::SocketAddr;

use maturidi_api_rs::{build_router, AppState, Config};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let config = Config::from_env();
    // `maturidi-api-rs worker <queue>` — the ARQ-compatible queue
    // consumer (ADR-192); it replaces `python -m app.worker <queue>`.
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("worker") {
        let queue = args.get(2).cloned().unwrap_or_default();
        std::process::exit(run_worker(config, &queue).await);
    }
    // Secret boot guard (audit C-1): production/staging refuse to start
    // with missing, placeholder (CHANGE_ME), weak, short or reused
    // JWT / encryption / storage-signing secrets. Only setting names
    // are printed, never values.
    let secret_problems = maturidi_api_rs::boot_checks::validate_production_secrets(&config);
    if !secret_problems.is_empty() {
        eprintln!(
            "refusing to start: insecure secrets for APP_ENV={}:",
            config.app_env
        );
        for problem in &secret_problems {
            eprintln!("  - {problem}");
        }
        std::process::exit(1);
    }
    // Storage boot validation (ADR-162): in production a bad storage
    // config refuses to start — the 2026-11-19 receipt loss was a
    // local-disk deployment, and the binary must never boot into one
    // silently. Dev/test never refuse (the validator returns empty
    // there).
    let storage_problems = maturidi_api_rs::storage::validate_storage_config(&config);
    if !storage_problems.is_empty() {
        eprintln!("storage configuration problems (production):");
        for problem in &storage_problems {
            eprintln!("  - {problem}");
        }
        std::process::exit(1);
    }
    for warning in maturidi_api_rs::boot_checks::production_warnings(&config) {
        tracing::warn!("{warning}");
    }
    // `maturidi-api-rs worker` — the background runtime (ADR-190):
    // dispatcher, arq notifications/analytics consumer + crons,
    // maintenance loops. No HTTP listener.
    match std::env::args().nth(1).as_deref() {
        None | Some("serve") => {}
        Some("worker") => std::process::exit(maturidi_api_rs::worker::run(config).await),
        Some(other) => {
            eprintln!("unknown subcommand {other:?} (usage: maturidi-api-rs [serve|worker])");
            std::process::exit(2);
        }
    }
    let addr = SocketAddr::from(([0, 0, 0, 0], config.port));
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(err) => {
            eprintln!("failed to bind {addr}: {err}");
            std::process::exit(1);
        }
    };
    tracing::info!(
        "maturidi-api-rs listening on {addr} (env={})",
        config.app_env
    );
    let state = AppState::new(config).await;
    // C-06/F2: periodic flush of the widget usage counters (the API owns
    // the in-process fallback buffer, so the flush runs here — ADR-190).
    if let Some(db) = state.db.clone() {
        tokio::spawn(maturidi_api_rs::usage_counter::run_usage_flush_loop(
            state.usage_counter(),
            db,
            maturidi_api_rs::usage_counter::FLUSH_INTERVAL,
        ));
    }
    let service = build_router(state).into_make_service_with_connect_info::<SocketAddr>();
    if let Err(err) = axum::serve(listener, service).await {
        eprintln!("server error: {err}");
        std::process::exit(1);
    }
}

/// Run one queue's worker until SIGTERM/SIGINT. Exit code 2 for an
/// unknown queue or a queue with no Rust jobs registered.
async fn run_worker(config: Config, queue: &str) -> i32 {
    use maturidi_api_rs::arq_worker::{default_registry, QueueSettings, Worker};
    let Some(settings) = QueueSettings::for_queue(queue) else {
        eprintln!("unknown queue: {queue:?} (expected one of critical, ai, media, telegram, notifications, analytics)");
        return 2;
    };
    let registry = default_registry();
    if registry.functions(settings.name).is_empty() {
        eprintln!("queue {queue:?} has no Rust jobs registered");
        return 2;
    }
    // Same secret/storage guards as the API: jobs decrypt settings and
    // write to storage.
    let problems = maturidi_api_rs::boot_checks::validate_production_secrets(&config);
    if !problems.is_empty() {
        eprintln!(
            "refusing to start: insecure secrets for APP_ENV={}:",
            config.app_env
        );
        for p in &problems {
            eprintln!("  - {p}");
        }
        return 1;
    }
    let storage_problems = maturidi_api_rs::storage::validate_storage_config(&config);
    if !storage_problems.is_empty() {
        eprintln!("storage configuration problems (production):");
        for p in &storage_problems {
            eprintln!("  - {p}");
        }
        return 1;
    }
    let state = AppState::new(config).await;
    let worker = match Worker::new(state, settings, registry) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("worker: {e}");
            return 1;
        }
    };
    let shutdown = async {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    };
    worker.run(shutdown).await;
    0
}
