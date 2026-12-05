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
    // Subcommands (P6, ADR-194):
    //   maturidi-api-rs worker <queue>   — arq consumer (replaces worker-ai)
    //   maturidi-api-rs reindex [args]   — port of app.modules.fatwa.reindex
    let argv: Vec<String> = std::env::args().skip(1).collect();
    match argv.first().map(String::as_str) {
        Some("worker") => {
            let Some(queue) = argv.get(1) else {
                eprintln!("usage: maturidi-api-rs worker <queue>");
                std::process::exit(2);
            };
            let state = AppState::new(config).await;
            let code = maturidi_api_rs::arq_worker::run(state, queue).await;
            std::process::exit(code);
        }
        Some("reindex") => {
            let state = AppState::new(config).await;
            let code = maturidi_api_rs::jobs_ai::reindex_main(&state, &argv[1..]).await;
            std::process::exit(code);
        }
        Some(other) if !other.starts_with('-') => {
            eprintln!("unknown subcommand: {other} (expected: worker <queue> | reindex)");
            std::process::exit(2);
        }
        _ => {}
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
    let service = build_router(state).into_make_service_with_connect_info::<SocketAddr>();
    if let Err(err) = axum::serve(listener, service).await {
        eprintln!("server error: {err}");
        std::process::exit(1);
    }
}
