//! Hermetic integration tests for the MMLU direct-execution vertical slice.
//!
//! Every test runs the real `BenchmarkExecutor` MMLU path against an
//! in-process mock OpenAI-compatible endpoint: no Docker, no network, no real
//! model server. What is exercised end to end:
//!
//! - a graded answer (correct or wrong) saves a result and leaves the session
//!   COMPLETED — with the MMLU fields (seed, shots, graded) recorded;
//! - an unparseable reply is graded wrong, not failed;
//! - a protocol failure (non-retryable HTTP status) sets FAILED with the
//!   concrete error and saves nothing;
//! - a transient 429 is retried and the run still completes;
//! - a cancelled session ends CANCELLED without touching the endpoint;
//! - prompts carry the frozen few-shot shape, and neither prompts nor raw
//!   replies ever reach the session output or the saved result.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use benchmark_core::exercise_runner::ExerciseRunner;
use benchmark_types::agent::AgentResult;
use benchmark_types::config::Config;
use benchmark_types::Category;
use benchmark_web::models::queue_item::QueueItemStatus;
use benchmark_web::models::session::BenchmarkSession;
use benchmark_web::models::status::RunStatus;
use benchmark_web::services::benchmark_executor::{BenchmarkExecutor, ExecutorConfig};
use benchmark_web::services::session_manager::SessionManager;
use benchmark_web::services::{QueueConfig, QueueProcessor, ResultService};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

// =============================================================================
// Mock OpenAI-compatible endpoint
// =============================================================================

/// One scripted endpoint reply: HTTP status, assistant content (for 200s),
/// and an optional delay before answering.
#[derive(Clone)]
struct MockReply {
    status: u16,
    content: String,
    delay: Duration,
}

impl MockReply {
    fn ok(content: &str) -> Self {
        Self {
            status: 200,
            content: content.to_string(),
            delay: Duration::ZERO,
        }
    }
    /// A 200 reply that holds the connection for `delay` — the concurrency
    /// tests need overlapping requests to observe effective parallelism.
    fn ok_delayed(content: &str, delay: Duration) -> Self {
        Self {
            status: 200,
            content: content.to_string(),
            delay,
        }
    }
    fn status(status: u16) -> Self {
        Self {
            status,
            content: String::new(),
            delay: Duration::ZERO,
        }
    }
}

/// Shared mock state: the reply script (last entry repeats), the call count,
/// every prompt the endpoint received (for prompt-shape assertions), and the
/// request-concurrency counters the queue tests read (`max_in_flight` is the
/// high-water mark of requests being handled at once).
#[derive(Clone)]
struct MockState {
    script: Arc<Mutex<Vec<MockReply>>>,
    calls: Arc<AtomicUsize>,
    prompts: Arc<Mutex<Vec<String>>>,
    in_flight: Arc<AtomicUsize>,
    max_in_flight: Arc<AtomicUsize>,
}

async fn chat_handler(
    State(state): State<MockState>,
    Json(body): Json<serde_json::Value>,
) -> impl IntoResponse {
    // Concurrency accounting: the counter rises when a request arrives and
    // falls when the reply is ready to go out, so the delay below is held
    // while the request counts as in flight.
    let now_in_flight = state.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
    state
        .max_in_flight
        .fetch_max(now_in_flight, Ordering::SeqCst);

    let prompt = body["messages"][0]["content"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    state.prompts.lock().unwrap().push(prompt);

    let n = state.calls.fetch_add(1, Ordering::SeqCst);
    let reply = {
        let script = state.script.lock().unwrap();
        script[n.min(script.len() - 1)].clone()
    };
    if !reply.delay.is_zero() {
        tokio::time::sleep(reply.delay).await;
    }
    let response = match reply.status {
        200 => (
            StatusCode::OK,
            Json(serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": reply.content}}]
            })),
        ),
        400 => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "bad request"})),
        ),
        429 => (
            StatusCode::TOO_MANY_REQUESTS,
            Json(serde_json::json!({"error": "rate limited"})),
        ),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": "boom"})),
        ),
    };
    state.in_flight.fetch_sub(1, Ordering::SeqCst);
    response
}

/// Spawn the mock endpoint on a loopback port. Returns its base URL and a
/// handle to the shared state (call count, received prompts, concurrency
/// high-water mark).
async fn spawn_mock(script: Vec<MockReply>) -> (String, MockState) {
    let state = MockState {
        script: Arc::new(Mutex::new(script)),
        calls: Arc::new(AtomicUsize::new(0)),
        prompts: Arc::new(Mutex::new(Vec::new())),
        in_flight: Arc::new(AtomicUsize::new(0)),
        max_in_flight: Arc::new(AtomicUsize::new(0)),
    };
    let app = Router::new()
        .route("/v1/chat/completions", post(chat_handler))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("mock endpoint binds");
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("mock endpoint serves");
    });
    (format!("http://{addr}/v1"), state)
}

// =============================================================================
// Harness
// =============================================================================

const MODEL: &str = "test-model";

/// The executor under test plus the directories backing it. The config is
/// hermetic: an explicit endpoint (no startup probing), httpbin disabled (no
/// DNS), results redirected into a temp dir.
struct Harness {
    executor: BenchmarkExecutor,
    results_dir: tempfile::TempDir,
    _config_dir: tempfile::TempDir,
}

async fn harness(endpoint: &str) -> Harness {
    let config_dir = tempfile::tempdir().expect("tempdir");
    let config_path = config_dir.path().join("config.yaml");
    std::fs::write(
        &config_path,
        format!(
            "inference_endpoint: \"{endpoint}\"\ndocker:\n  httpbin:\n    enabled: false\nmmlu:\n  request_timeout_secs: 10\n"
        ),
    )
    .expect("write test config");
    let results_dir = tempfile::tempdir().expect("tempdir");
    let executor = BenchmarkExecutor::new(ExecutorConfig {
        config_path: config_path.to_str().unwrap().to_string(),
        results_dir_override: Some(results_dir.path().to_path_buf()),
        web_port: 0,
    })
    .await
    .expect("hermetic executor construction");
    Harness {
        executor,
        results_dir,
        _config_dir: config_dir,
    }
}

/// A direct MMLU session for one question, registered with the manager (so
/// its cancellation token exists) and carrying the recorded seed/shots.
fn mmlu_session(
    sm: &SessionManager,
    question_id: &str,
    subject: &str,
    seed: u64,
    shots: u8,
) -> BenchmarkSession {
    sm.create_session(
        "direct".to_string(),
        vec![subject.to_string()],
        MODEL.to_string(),
        None,
        Some(question_id.to_string()),
        false,
        300_000,
    )
    .with_category_value(Category::Mmlu)
    .with_mmlu_seed(Some(seed))
    .with_mmlu_shots(Some(shots))
}

/// The result file the executor must have written for one question.
fn result_path(
    results_dir: &std::path::Path,
    subject: &str,
    question_id: &str,
) -> std::path::PathBuf {
    results_dir
        .join(benchmark_types::util::result_directory("direct", MODEL))
        .join(Category::Mmlu.to_string())
        .join(format!("result_direct_{subject}_{question_id}.json"))
}

/// Run one MMLU session to completion and return the final session state.
async fn run(
    harness: &Harness,
    sm: &SessionManager,
    mut session: BenchmarkSession,
) -> BenchmarkSession {
    let id = session.id.clone();
    harness
        .executor
        .execute(&mut session, Some(sm), None)
        .await
        .expect("MMLU execution completes");
    sm.get_session(&id).expect("session present")
}

/// A letter different from `answer`, for wrong-answer replies.
fn wrong_letter(answer: u8) -> char {
    if answer == 0 {
        'B'
    } else {
        'A'
    }
}

// =============================================================================
// Tests
// =============================================================================

/// The happy path: a correct answer saves a graded result and leaves the
/// session COMPLETED. The saved result carries the MMLU fields, the concise
/// verdict, and nothing of the prompt or the raw reply.
#[tokio::test]
async fn correct_answer_completes_and_saves_a_graded_result() {
    let question = &benchmark_mmlu::test_questions()[0];
    let (endpoint, mock) = spawn_mock(vec![MockReply::ok(&format!(
        "Answer: {}",
        question.answer_letter()
    ))])
    .await;
    let harness = harness(&endpoint).await;
    let sm = SessionManager::new();
    let session = mmlu_session(&sm, &question.id, &question.subject, 123, 5);

    let final_session = run(&harness, &sm, session).await;

    assert_eq!(final_session.status, RunStatus::COMPLETED);
    assert_eq!(final_session.completed_exercises, 1);

    // The result file: real persister output, deserializable as AgentResult.
    let path = result_path(harness.results_dir.path(), &question.subject, &question.id);
    assert!(
        path.exists(),
        "result file must be saved at {}",
        path.display()
    );
    let saved: AgentResult =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).expect("parses");
    assert_eq!(saved.category, Category::Mmlu);
    assert_eq!(saved.exercise_name, question.id);
    assert_eq!(saved.language, question.subject);
    assert!(saved.success, "the correct letter is a success");
    assert_eq!(saved.mmlu_graded, Some(true));
    assert_eq!(saved.mmlu_seed, Some(123));
    assert_eq!(saved.mmlu_shots, Some(5));
    assert_eq!(
        saved.output,
        format!("{}: correct ({})", question.id, question.answer_letter())
    );

    // The session output carries the verdict — never the prompt or the reply.
    let output = final_session.get_accumulated_output();
    assert!(output.contains("correct"), "verdict in session output");
    assert!(
        !output.contains("The following are multiple choice questions"),
        "the prompt must never be emitted"
    );

    // The prompt the endpoint received is the frozen 5-shot shape.
    let prompts = mock.prompts.lock().unwrap();
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("The following are multiple choice questions (with answers) about"));
    assert!(prompts[0].contains(&question.question), "the question text");
    assert!(
        prompts[0].trim_end().ends_with("Answer:"),
        "completion anchor"
    );
    assert_eq!(
        prompts[0].matches("Answer: ").count(),
        5,
        "5 exemplar answers; the target's anchor is the trailing 'Answer:' with no content"
    );
}

/// A graded-wrong answer is the measurement, not a failure: the result is
/// saved (success=false, graded) and the session stays COMPLETED. The raw
/// reply's distinctive filler must not leak anywhere.
#[tokio::test]
async fn graded_wrong_answer_completes_the_session() {
    let question = &benchmark_mmlu::test_questions()[0];
    let wrong = wrong_letter(question.answer);
    let filler = "ZZDISTINCTIVE-FILLER-THE-RAW-REPLY-MUST-NOT-LEAK";
    let (endpoint, _mock) = spawn_mock(vec![MockReply::ok(&format!(
        "I think {filler} the answer is {wrong}"
    ))])
    .await;
    let harness = harness(&endpoint).await;
    let sm = SessionManager::new();
    let session = mmlu_session(&sm, &question.id, &question.subject, 7, 0);

    let final_session = run(&harness, &sm, session).await;

    assert_eq!(
        final_session.status,
        RunStatus::COMPLETED,
        "a wrong answer is a measurement, not a failure"
    );

    let path = result_path(harness.results_dir.path(), &question.subject, &question.id);
    let saved: AgentResult =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).expect("parses");
    assert!(!saved.success);
    assert_eq!(saved.mmlu_graded, Some(true));
    assert_eq!(saved.mmlu_shots, Some(0));
    assert_eq!(
        saved.output,
        format!(
            "{}: wrong (answered {}, expected {})",
            question.id,
            wrong,
            question.answer_letter()
        )
    );

    let output = final_session.get_accumulated_output();
    assert!(
        !output.contains(filler),
        "the raw reply must not be emitted"
    );
    assert!(!std::fs::read_to_string(&path).unwrap().contains(filler));
}

/// An unparseable reply is graded wrong — the session completes with a saved
/// result saying so; it is not a transport failure.
#[tokio::test]
async fn unparseable_reply_is_graded_wrong() {
    let question = &benchmark_mmlu::test_questions()[0];
    let (endpoint, _mock) = spawn_mock(vec![MockReply::ok("I do not know.")]).await;
    let harness = harness(&endpoint).await;
    let sm = SessionManager::new();
    let session = mmlu_session(&sm, &question.id, &question.subject, 9, 0);

    let final_session = run(&harness, &sm, session).await;

    assert_eq!(final_session.status, RunStatus::COMPLETED);
    let path = result_path(harness.results_dir.path(), &question.subject, &question.id);
    let saved: AgentResult =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).expect("parses");
    assert!(!saved.success);
    assert_eq!(saved.mmlu_graded, Some(true));
    assert!(saved.output.contains("unparseable reply, graded wrong"));
}

/// A non-retryable protocol failure (HTTP 400) is not graded: the session
/// ends FAILED with the concrete error and no result file is written.
#[tokio::test]
async fn protocol_failure_sets_failed_and_saves_nothing() {
    let question = &benchmark_mmlu::test_questions()[0];
    let (endpoint, mock) = spawn_mock(vec![MockReply::status(400)]).await;
    let harness = harness(&endpoint).await;
    let sm = SessionManager::new();
    let session = mmlu_session(&sm, &question.id, &question.subject, 3, 0);

    let final_session = run(&harness, &sm, session).await;

    assert_eq!(final_session.status, RunStatus::FAILED);
    let error = final_session.error_message.expect("concrete error set");
    assert!(error.contains("MMLU request failed"), "got: {error}");
    assert!(error.contains("400"), "the status is named: {error}");
    assert_eq!(mock.calls.load(Ordering::SeqCst), 1, "400 is not retried");
    let path = result_path(harness.results_dir.path(), &question.subject, &question.id);
    assert!(!path.exists(), "an ungraded run saves nothing");
}

/// A transient 429 is retried; the second attempt's correct answer completes
/// the run.
#[tokio::test]
async fn retry_recovers_from_transient_429() {
    let question = &benchmark_mmlu::test_questions()[0];
    let (endpoint, mock) = spawn_mock(vec![
        MockReply::status(429),
        MockReply::ok(&format!("Answer: {}", question.answer_letter())),
    ])
    .await;
    let harness = harness(&endpoint).await;
    let sm = SessionManager::new();
    let session = mmlu_session(&sm, &question.id, &question.subject, 11, 0);

    let final_session = run(&harness, &sm, session).await;

    assert_eq!(final_session.status, RunStatus::COMPLETED);
    assert_eq!(mock.calls.load(Ordering::SeqCst), 2, "429 retried once");
    let path = result_path(harness.results_dir.path(), &question.subject, &question.id);
    let saved: AgentResult =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).expect("parses");
    assert!(saved.success);
}

/// A session cancelled before execution ends CANCELLED: the endpoint is never
/// called and nothing is saved.
#[tokio::test]
async fn cancelled_session_ends_cancelled_without_calling_the_endpoint() {
    let question = &benchmark_mmlu::test_questions()[0];
    let (endpoint, mock) = spawn_mock(vec![MockReply::ok("Answer: A")]).await;
    let harness = harness(&endpoint).await;
    let sm = SessionManager::new();
    let session = mmlu_session(&sm, &question.id, &question.subject, 5, 0);

    // Cancel while PENDING: the token fires; execute observes it at the first
    // boundary.
    assert!(sm.cancel_session(&session.id));

    let final_session = run(&harness, &sm, session).await;

    assert_eq!(final_session.status, RunStatus::CANCELLED);
    assert_eq!(mock.calls.load(Ordering::SeqCst), 0);
    let path = result_path(harness.results_dir.path(), &question.subject, &question.id);
    assert!(!path.exists(), "a cancelled run saves nothing");
}

/// The zero-shot prompt carries no exemplar header — the 0/5 choice reaches
/// the endpoint as the frozen prompt shape.
#[tokio::test]
async fn zero_shot_prompt_carries_no_exemplars() {
    let question = &benchmark_mmlu::test_questions()[0];
    let (endpoint, mock) = spawn_mock(vec![MockReply::ok(&format!(
        "Answer: {}",
        question.answer_letter()
    ))])
    .await;
    let harness = harness(&endpoint).await;
    let sm = SessionManager::new();
    let session = mmlu_session(&sm, &question.id, &question.subject, 13, 0);

    let final_session = run(&harness, &sm, session).await;

    assert_eq!(final_session.status, RunStatus::COMPLETED);
    let prompts = mock.prompts.lock().unwrap();
    assert_eq!(prompts.len(), 1);
    assert!(
        !prompts[0].contains("with answers"),
        "zero-shot prompts carry no exemplar header"
    );
    assert!(prompts[0].contains(&question.question));
}

// =============================================================================
// Queue-level concurrency: per-run parallelism overrides
// =============================================================================

/// A QueueProcessor whose executor answers at `endpoint`, with the given
/// global parallelism. Hermetic like `harness`: explicit endpoint (no startup
/// probing), httpbin disabled, results redirected into `results_dir`.
async fn queue_processor(
    endpoint: &str,
    results_dir: &std::path::Path,
    parallelism: usize,
) -> QueueProcessor {
    let config_dir = tempfile::tempdir().expect("tempdir");
    let config_path = config_dir.path().join("config.yaml");
    std::fs::write(
        &config_path,
        format!(
            "inference_endpoint: \"{endpoint}\"\ndocker:\n  httpbin:\n    enabled: false\nmmlu:\n  request_timeout_secs: 10\n"
        ),
    )
    .expect("write test config");
    // The executor parses the config at construction; the file is not needed
    // afterwards, so the temp dir may go out of scope here.
    let executor = BenchmarkExecutor::new(ExecutorConfig {
        config_path: config_path.to_str().unwrap().to_string(),
        results_dir_override: Some(results_dir.to_path_buf()),
        web_port: 0,
    })
    .await
    .expect("hermetic executor construction");
    QueueProcessor::new(
        SessionManager::new(),
        ResultService::empty(results_dir.to_path_buf()),
        Arc::new(executor),
        ExerciseRunner::new(Arc::new(Config::default())),
        QueueConfig { parallelism },
    )
}

/// The first `n` questions of the frozen pool — six distinct, known ids.
fn first_questions(n: usize) -> Vec<benchmark_mmlu::MmluQuestion> {
    benchmark_mmlu::test_questions()[..n].to_vec()
}

/// Wait until every scheduled item reaches a terminal status (or panic after
/// `timeout`): the liveness half of the concurrency tests — a batch must
/// drain, never wedge at capacity.
async fn wait_for_terminal(processor: &QueueProcessor, expected: usize, timeout: Duration) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let items = processor.get_queue_items();
        let done = items.iter().filter(|i| i.status.is_terminal()).count();
        if items.len() >= expected && done >= expected {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "queue items never reached a terminal status: {}/{} done",
            done,
            expected
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The per-run parallelism override moves the batch onto its own lane: with a
/// global limit of 2 and an override of 4, more than 2 questions must be in
/// flight at once — and never more than the override allows — while the whole
/// batch still drains.
#[tokio::test]
async fn mmlu_parallelism_override_exceeds_the_global_limit() {
    let question = &benchmark_mmlu::test_questions()[0];
    let (endpoint, mock) = spawn_mock(vec![MockReply::ok_delayed(
        &format!("Answer: {}", question.answer_letter()),
        Duration::from_millis(250),
    )])
    .await;
    let results = tempfile::tempdir().expect("tempdir");
    let processor = queue_processor(&endpoint, results.path(), 2).await;

    let items = processor.schedule_mmlu_with_parallelism(
        first_questions(6),
        MODEL.to_string(),
        0,
        999,
        false,
        Some(4),
    );
    assert_eq!(items.len(), 6);
    assert!(processor.start_queue_worker().await);

    wait_for_terminal(&processor, 6, Duration::from_secs(60)).await;

    let max_in_flight = mock.max_in_flight.load(Ordering::SeqCst);
    assert!(
        max_in_flight > 2,
        "the override must run beyond the global limit of 2 (max in flight: {max_in_flight})"
    );
    assert!(
        max_in_flight <= 4,
        "the batch semaphore caps the batch at its override of 4 (max in flight: {max_in_flight})"
    );
    let statuses: Vec<QueueItemStatus> = processor
        .get_queue_items()
        .iter()
        .map(|i| i.status)
        .collect();
    assert!(
        statuses.iter().all(|s| *s == QueueItemStatus::COMPLETED),
        "every question completes: {statuses:?}"
    );
    assert_eq!(
        mock.calls.load(Ordering::SeqCst),
        6,
        "one call per question"
    );
}

/// Without an override the batch stays on the global lane — the path every
/// non-MMLU category still uses — so the global parallelism keeps capping it:
/// the batch must never exceed the global limit, and it must still drain.
#[tokio::test]
async fn mmlu_batch_without_override_respects_the_global_limit() {
    let question = &benchmark_mmlu::test_questions()[0];
    let (endpoint, mock) = spawn_mock(vec![MockReply::ok_delayed(
        &format!("Answer: {}", question.answer_letter()),
        Duration::from_millis(250),
    )])
    .await;
    let results = tempfile::tempdir().expect("tempdir");
    let processor = queue_processor(&endpoint, results.path(), 2).await;

    let items = processor.schedule_mmlu(first_questions(6), MODEL.to_string(), 0, 999, false);
    assert_eq!(items.len(), 6);
    assert!(items.iter().all(|i| !i.is_mmlu_override()));
    assert!(processor.start_queue_worker().await);

    wait_for_terminal(&processor, 6, Duration::from_secs(60)).await;

    let max_in_flight = mock.max_in_flight.load(Ordering::SeqCst);
    assert!(
        max_in_flight <= 2,
        "the global limit of 2 must cap the batch (max in flight: {max_in_flight})"
    );
    assert!(
        max_in_flight >= 1,
        "the endpoint must actually have been called (max in flight: {max_in_flight})"
    );
    let statuses: Vec<QueueItemStatus> = processor
        .get_queue_items()
        .iter()
        .map(|i| i.status)
        .collect();
    assert!(
        statuses.iter().all(|s| *s == QueueItemStatus::COMPLETED),
        "every question completes: {statuses:?}"
    );
    assert_eq!(
        mock.calls.load(Ordering::SeqCst),
        6,
        "one call per question"
    );
}
