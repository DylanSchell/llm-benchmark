//! Issue #44: the QA reasoning-effort (thinking-level) selector, proven at
//! the HTTP surface of every QA schedule endpoint (GPQA, MMLU, MMLU-Pro,
//! AIME):
//!
//! - an invalid `thinking_level` value is a real HTTP 400 whose error names
//!   the field AND the accepted values (the route-level guard: a level is
//!   never silently dropped, and an unknown one never reaches the queue);
//! - a valid level is carried onto EVERY queue item the schedule produces
//!   (route → service → queue item), and survives the item's serde round
//!   trip — the persisted queue format records the level;
//! - blank (or absent) leaves every item's level at `None` — the
//!   byte-identical default: an unselected QA run behaves exactly as it did
//!   before the field existed.
//!
//! Scheduling never calls the inference endpoint: each endpoint gets its own
//! hermetic service (the `qa_web_surface.rs` pattern — an unreachable
//! endpoint, results redirected into a temp dir), and the tests only inspect
//! the responses and the queue items.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use benchmark_core::exercise_runner::ExerciseRunner;
use benchmark_types::config::Config;
use benchmark_web::models::queue_item::BenchmarkQueueItem;
use benchmark_web::routes::{build_router_with_shutdown, TemplateEngine};
use benchmark_web::services::{
    BenchmarkService, QueueConfig, QueueProcessor, ResultService, SessionManager,
};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tower::ServiceExt;

/// The accepted set — must match the route validator's (issue #44).
const ACCEPTED_LEVELS: [&str; 6] = ["off", "minimal", "low", "medium", "high", "xhigh"];

/// The four QA schedule endpoints with a small form body (a stratified draw
/// of 3 where the endpoint has a batch-size field, so the tests queue a
/// handful of items, not a full pool).
fn endpoints() -> Vec<(&'static str, &'static str)> {
    vec![
        ("/api/gpqa/queue/schedule", "model=m&n=3"),
        ("/api/mmlu/queue/schedule", "model=m&n=3"),
        ("/api/mmlupro/queue/schedule", "model=m&sample_n=3"),
        ("/api/aime/queue/schedule", "model=m&n=3"),
    ]
}

/// A BenchmarkService wired against an unreachable endpoint: scheduling never
/// calls the endpoint (the `qa_web_surface.rs` hermetic pattern).
async fn hermetic_service(results_dir: &Path) -> BenchmarkService {
    let dir = tempfile::tempdir().expect("tempdir");
    let config_path = dir.path().join("config.yaml");
    std::fs::write(
        &config_path,
        "inference_endpoint: \"http://127.0.0.1:9/v1\"\n",
    )
    .unwrap();
    let executor = benchmark_web::services::benchmark_executor::BenchmarkExecutor::new(
        benchmark_web::services::benchmark_executor::ExecutorConfig {
            config_path: config_path.to_str().unwrap().to_string(),
            results_dir_override: Some(results_dir.to_path_buf()),
            web_port: 0,
        },
    )
    .await
    .expect("hermetic executor construction");
    let result_service = ResultService::empty(results_dir.to_path_buf());
    let queue_processor = QueueProcessor::new(
        SessionManager::new(),
        result_service.clone(),
        Arc::new(executor),
        ExerciseRunner::new(Arc::new(Config::default())),
        QueueConfig { parallelism: 1 },
    );
    BenchmarkService::new(
        SessionManager::new(),
        queue_processor,
        result_service,
        ExerciseRunner::new(Arc::new(Config::default())),
    )
}

/// The full router over the hermetic service (the real app wiring, so the
/// test drives the actual handlers and extractors).
fn app(service: BenchmarkService) -> Router<()> {
    let templates = TemplateEngine::from_embedded().expect("embedded templates load");
    build_router_with_shutdown(service, templates, Arc::new(AtomicBool::new(false)))
}

/// POST one urlencoded form body to `path` and return the status + JSON body.
async fn post_form(app: Router<()>, path: &str, body: &str) -> (StatusCode, serde_json::Value) {
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value: serde_json::Value =
        serde_json::from_slice(&bytes).expect("the schedule endpoints answer JSON");
    (status, value)
}

/// An invalid `thinking_level` is a real HTTP 400 on every QA schedule
/// endpoint, and the error names the field AND every accepted value. The
/// accepted set is exact: no aliases (`min`/`max`), no case folding.
#[tokio::test]
async fn invalid_thinking_level_is_a_400_naming_field_and_values() {
    for (path, base) in endpoints() {
        for bad in [
            "bogus", "MEDIUM", "Max", "min", "med", "maximum", "2", "high ",
        ] {
            // "high " is only invalid-looking: it trims to an accepted
            // level, so it must schedule (200), not 400. Everything else
            // in the list is genuinely outside the accepted set.
            let trimmed_valid = bad.trim() == "high";
            let extra = format!("{base}&thinking_level={bad}");
            let results = tempfile::tempdir().expect("tempdir");
            let service = hermetic_service(results.path()).await;
            let (status, body) = post_form(app(service.clone()), path, &extra).await;

            if trimmed_valid {
                assert_eq!(
                    status,
                    StatusCode::OK,
                    "{path}: {bad:?} trims to an accepted level"
                );
                assert_eq!(body["status"], "scheduled", "{path}: {bad:?}");
                assert!(
                    service
                        .get_queue_items()
                        .iter()
                        .all(|i| i.thinking_level.as_deref() == Some("high")),
                    "{path}: {bad:?} trims to `high` and lands on every item"
                );
                continue;
            }

            assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {bad:?}");
            assert_eq!(body["status"], "error", "{path}: {bad:?}");
            let error = body["error"].as_str().unwrap_or_default();
            assert!(
                error.contains("thinking_level"),
                "{path}: the message names the field for {bad:?}: {error}"
            );
            for level in ACCEPTED_LEVELS {
                assert!(
                    error.contains(level),
                    "{path}: the message names {level} for {bad:?}: {error}"
                );
            }
        }
    }
}

/// A valid level is scheduled (200), carried onto EVERY queue item, and
/// survives the item's serde round trip — on every QA schedule endpoint.
#[tokio::test]
async fn valid_thinking_level_is_carried_onto_every_queue_item() {
    for (path, base) in endpoints() {
        let results = tempfile::tempdir().expect("tempdir");
        let service = hermetic_service(results.path()).await;

        let (status, body) = post_form(
            app(service.clone()),
            path,
            &format!("{base}&thinking_level=high"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(body["status"], "scheduled", "{path}");
        assert!(body["count"].as_u64().unwrap_or(0) >= 1, "{path}");

        let items = service.get_queue_items();
        assert!(!items.is_empty(), "{path}: the schedule queued items");
        assert!(
            items
                .iter()
                .all(|i| i.thinking_level.as_deref() == Some("high")),
            "{path}: every queued item carries the selected level"
        );

        // The persisted queue format records the level: the item's JSON
        // round trip preserves it.
        for item in &items {
            let wire = serde_json::to_string(item).unwrap();
            let back: BenchmarkQueueItem = serde_json::from_str(&wire).unwrap();
            assert_eq!(
                back.thinking_level.as_deref(),
                Some("high"),
                "{path}: the queue-item round trip carries the level"
            );
        }

        // Every accepted level schedules cleanly too (the route's accepted
        // set is exactly the forms' set).
        for level in ACCEPTED_LEVELS {
            let results = tempfile::tempdir().expect("tempdir");
            let service = hermetic_service(results.path()).await;
            let (status, body) = post_form(
                app(service.clone()),
                path,
                &format!("{base}&thinking_level={level}"),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{path}: {level}");
            assert_eq!(body["status"], "scheduled", "{path}: {level}");
            assert!(
                service
                    .get_queue_items()
                    .iter()
                    .all(|i| i.thinking_level.as_deref() == Some(level)),
                "{path}: {level} lands on every item"
            );
        }
    }
}

/// Blank (or absent) `thinking_level` leaves every queued item's level at
/// `None` — the byte-identical default: an unselected QA run is queued
/// exactly as it was before the field existed.
#[tokio::test]
async fn blank_or_absent_thinking_level_leaves_items_null() {
    for (path, base) in endpoints() {
        for suffix in ["", "&thinking_level=", "&thinking_level=%20%20"] {
            let results = tempfile::tempdir().expect("tempdir");
            let service = hermetic_service(results.path()).await;
            let (status, body) =
                post_form(app(service.clone()), path, &format!("{base}{suffix}")).await;
            assert_eq!(status, StatusCode::OK, "{path}: {suffix:?}");
            assert_eq!(body["status"], "scheduled", "{path}: {suffix:?}");
            let items = service.get_queue_items();
            assert!(!items.is_empty(), "{path}: {suffix:?}");
            assert!(
                items.iter().all(|i| i.thinking_level.is_none()),
                "{path}: {suffix:?} leaves every item's level unset"
            );
        }
    }
}
