//! benchmark-web - Rust port of the Java benchmark web application.
//! Axum-based web server with REST API and SSE streaming.

mod assets;
pub mod cluster;
mod config;
mod metrics;
/// Data models (sessions, queue items, statuses). Public so integration tests
/// and downstream tooling can name them; nothing here owns behaviour beyond
/// the plain data operations the dashboard needs.
pub mod models;
pub mod routes;
pub mod services;

use anyhow::Context;
use config::AppConfig;
pub use config::WebOverrides;
use services::{
    BenchmarkExecutor, BenchmarkService, QueueConfig, QueueProcessor, ResultService, SessionManager,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tower_http::services::ServeDir;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

use routes::TemplateEngine;

/// Run the web server.
///
/// Configuration resolves in layers, highest first: the explicit [`WebOverrides`] a
/// caller passes (the `web` subcommand's flags), then the environment — `CONFIG_PATH`,
/// `SERVER_PORT`, `RESULTS_DIR`, `PARALLELISM` — then `config.yaml`, then the built-in
/// defaults. Pass [`WebOverrides::default`] when there are no flags, as the standalone
/// `benchmark-web` binary does.
pub async fn run_web_server(overrides: WebOverrides) -> anyhow::Result<()> {
    // Initialize tracing
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                "benchmark_web=debug,benchmark_core=debug,tower_http=debug,axum=trace".into()
            }),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    // Initialize reasoning registry with built-in defaults
    benchmark_types::reasoning::ReasoningRegistry::register_defaults();

    // =============================================================================
    // Configuration
    // =============================================================================

    let app_config = AppConfig::load_with(&overrides);

    // Orphan sweep (grading-overlap plan, task 8): grading now runs in tasks detached from the
    // queue worker, and a detached task's pod teardown relies on Drop — which a crash never
    // runs. Sweep the exercise Jobs a previous process left behind before anything else starts.
    // Non-fatal by design: a sweep failure (unreachable API server, RBAC, timeout) is logged and
    // startup continues — a leaked Job is still bounded by its own activeDeadlineSeconds and TTL,
    // and the next startup sweeps again.
    //
    // Single-server assumption: one benchmark-web instance owns the benchmark namespace. A second
    // server sharing the cluster would have its own running Jobs exposed to the sweep — protected
    // only by the 30-minute age threshold. Do not run two servers against one namespace.
    if let Err(e) = cluster::sweep_orphaned_exercise_jobs(&app_config.config_path).await {
        tracing::warn!("Orphan sweep did not complete (continuing with startup): {e}");
    }

    // =============================================================================
    // Initialize Services
    // =============================================================================

    // SessionManager manages benchmark session lifecycle
    let session_manager = SessionManager::new();

    // ResultService loads and caches result files
    let result_service = ResultService::new(app_config.results_dir.clone());

    // BenchmarkExecutor handles actual execution. Both values come from the already
    // resolved AppConfig: reading CONFIG_PATH/RESULTS_DIR again here meant a `--config`
    // flag reached the port and parallelism but not the executor.
    let executor_config = services::benchmark_executor::ExecutorConfig {
        config_path: app_config.config_path.clone(),
        results_dir_override: app_config.results_dir_override.clone(),
        web_port: app_config.server_port,
    };
    // Propagate rather than panic: a bad executor configuration is a startup error the
    // caller should report cleanly, not an abort that bypasses logging and cleanup.
    let mut benchmark_executor = BenchmarkExecutor::new(executor_config)
        .await
        .context("Failed to create BenchmarkExecutor")?;
    // Wire up result service so saved results are immediately visible in the in-memory cache
    benchmark_executor.set_result_service(std::sync::Arc::new(result_service.clone()));
    let benchmark_executor = std::sync::Arc::new(benchmark_executor);

    // QueueProcessor manages the benchmark queue
    let queue_config = QueueConfig {
        parallelism: app_config.parallelism,
    };
    let exercise_runner = benchmark_executor.get_exercise_runner();
    let queue_processor = QueueProcessor::new(
        session_manager.clone(),
        result_service.clone(),
        benchmark_executor.clone(),
        exercise_runner,
        queue_config,
    );

    // Create a separate exercise runner for BenchmarkService (needed for dynamic discovery)
    let exercise_runner_for_service = benchmark_executor.get_exercise_runner();

    // BenchmarkService is the facade
    let benchmark_service = BenchmarkService::new(
        session_manager,
        queue_processor,
        result_service,
        exercise_runner_for_service,
    );

    // Start the queue worker
    benchmark_service
        .get_queue_processor()
        .start_queue_worker()
        .await;

    // =============================================================================
    // Build Router
    // =============================================================================

    // Create a shared shutdown flag — SSE streams check this to exit promptly
    // during shutdown, even if broadcast channel senders are still alive.
    let shutdown_flag = Arc::new(AtomicBool::new(false));

    // Templates are compiled into the binary; TEMPLATES_DIR overrides with a directory.
    let templates = TemplateEngine::new().context("Failed to load templates")?;

    let state = routes::AppState {
        service: benchmark_service.clone(),
        shutdown_flag: shutdown_flag.clone(),
        metrics: crate::metrics::Metrics::new(),
    };

    let app = routes::build_router(state, templates);

    // =============================================================================
    // Start Server
    // =============================================================================

    let addr = format!("0.0.0.0:{}", app_config.server_port);
    tracing::info!("Starting benchmark-web server on {}", addr);

    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .expect("Failed to bind to address");

    // Static files are embedded too; STATIC_DIR points at an on-disk directory instead,
    // for development. There is no filesystem probing to do: nothing is read from disk
    // on the default path.
    let app = match std::env::var("STATIC_DIR") {
        Ok(dir) => app.fallback_service(ServeDir::new(dir)),
        Err(_) => app.fallback(assets::serve_static),
    };

    // Start the server using axum's serve with a timeout so we don't hang forever
    let service_clone = benchmark_service.clone();
    let shutdown_flag_clone = shutdown_flag.clone();
    let handle = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal(service_clone, shutdown_flag_clone))
        .await;

    // Signal to any stuck SSE streams that they should exit
    shutdown_flag.store(true, Ordering::SeqCst);

    if let Err(e) = handle {
        tracing::error!("Server failed: {}", e);
    }

    tracing::info!("Server shut down gracefully");

    Ok(())
}

/// Handle graceful shutdown - kill containers, abort running tasks, and exit.
async fn shutdown_signal(service: BenchmarkService, shutdown_flag: Arc<AtomicBool>) {
    tokio::signal::ctrl_c()
        .await
        .expect("Failed to install CTRL+C handler");

    tracing::info!("Shutdown signal received, killing Docker containers...");
    service.cleanup_containers().await;

    // Drop the queue processor first — this aborts the queue worker task and
    // prevents any new sessions from being created.
    tracing::info!("Stopping queue processor...");
    service.shutdown().await;

    // Drop all session broadcast senders so SSE receivers close immediately.
    tracing::info!("Dropping all session broadcasters...");
    let sessions = service.get_all_sessions();
    for (_id, session) in sessions {
        drop(session);
    }

    // Signal to SSE streams that shutdown is happening so they exit even if
    // broadcast channel senders are still alive (held by SSE handler clones).
    shutdown_flag.store(true, Ordering::SeqCst);

    tracing::info!("Cleanup complete.");
}
