//! Hermetic integration tests for the AIME direct-execution vertical slice
//! (Task 13a).
//!
//! The MMLU-Pro slice's tests (`mmlupro_execution.rs`) are the pattern; this
//! file is AIME's, and touches neither the MMLU-Pro tests nor their paths.
//! What is exercised, end to end where noted:
//!
//! - the zero-shot CoT prompt shape (the step-by-step instruction, the
//!   single-integer 0–999 `Answer: N` format the grader parses, the problem
//!   statement verbatim, no exemplars — AIME is always zero-shot);
//! - the integer-family grading through the dispatch surface
//!   (`benchmark_qa::grade` with `QaItem::Aime`): boxed / answer-marker /
//!   last-line correct; a parses-but-not-accepted value wrong; out-of-range
//!   and garbage unparseable (counted wrong downstream, never clamped); and
//!   the multi-answer acceptance of the real 2022 AIME II #8 row (both 80 and
//!   81 accepted);
//! - the embedded pool accessor (the real bundle): 1,020 problems, unique ids,
//!   4-digit years, non-empty accepted-answer sets within 0–999;
//! - executor dispatch: a `Category::Aime` session runs the AIME path against
//!   an in-process mock OpenAI-compatible endpoint (no real model server) — a
//!   graded answer saves a result and completes, a graded-wrong answer is the
//!   measurement, an unparseable reply is graded wrong, a cancellation
//!   mid-request saves nothing, a transport failure saves nothing, and an
//!   unknown id fails without calling the endpoint;
//! - result-field plumbing: `qa_graded = Some(true)`, `qa_shots = Some(0)`
//!   (zero-shot), `qa_seed` unset, `qa_year` = the parsed 4-digit year (the
//!   String→i32 bridge), `qa_part` = the sitting's group label;
//! - the scheduler: `schedule_aime` with no year subset schedules the full
//!   embedded 1,020 — deterministic, no sampling, no seed — and a year subset
//!   filters to exactly the selected years' problems.
//!
//! Prompts and raw model replies never reach the session output or the saved
//! result — only the concise verdict.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use benchmark_core::exercise_runner::ExerciseRunner;
use benchmark_types::agent::AgentResult;
use benchmark_types::config::Config;
use benchmark_types::Category;
use benchmark_web::models::session::BenchmarkSession;
use benchmark_web::models::status::RunStatus;
use benchmark_web::services::benchmark_executor::{BenchmarkExecutor, ExecutorConfig};
use benchmark_web::services::{
    BenchmarkService, QueueConfig, QueueProcessor, ResultService, SessionManager,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

// =============================================================================
// Mock OpenAI-compatible endpoint
// =============================================================================

/// One scripted endpoint reply: HTTP status and assistant content (200s).
#[derive(Clone)]
struct MockReply {
    status: u16,
    content: String,
}

impl MockReply {
    fn ok(content: &str) -> Self {
        Self {
            status: 200,
            content: content.to_string(),
        }
    }
    fn status(status: u16) -> Self {
        Self {
            status,
            content: String::new(),
        }
    }
}

/// Shared mock state: the reply script (last entry repeats), the call count,
/// every prompt the endpoint received (for prompt-shape assertions), and the
/// optional real cancellation path the mid-request test fires before it
/// answers.
#[derive(Clone)]
struct MockState {
    script: Arc<Mutex<Vec<MockReply>>>,
    calls: Arc<AtomicUsize>,
    prompts: Arc<Mutex<Vec<String>>>,
    /// `(SessionManager, session id)`: the handler fires `cancel_session` on
    /// it right before answering, so the token is set by the time the reply
    /// reaches the executor. `None` for every other test.
    cancel: Option<(SessionManager, String)>,
    /// Set once the handler's `cancel_session` actually fired, so the test can
    /// assert its premise.
    cancellation_fired: Arc<AtomicBool>,
}

async fn chat_handler(
    State(state): State<MockState>,
    Json(body): Json<serde_json::Value>,
) -> impl IntoResponse {
    let prompt = body["messages"][0]["content"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    state.prompts.lock().unwrap().push(prompt);

    // Cancellation-race test: fire the real cancellation before the answer
    // goes out. Whether the client aborts on its way or hands the complete
    // reply to the executor, a fired token must end with no result saved.
    if let Some((sm, id)) = &state.cancel {
        if sm.cancel_session(id) {
            state.cancellation_fired.store(true, Ordering::SeqCst);
        }
    }

    let n = state.calls.fetch_add(1, Ordering::SeqCst);
    let reply = {
        let script = state.script.lock().unwrap();
        script[n.min(script.len() - 1)].clone()
    };
    match reply.status {
        200 => (
            StatusCode::OK,
            Json(serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": reply.content}}]
            })),
        ),
        other => {
            // Echo the scripted status so a non-transient one (e.g. 400) is
            // not retried; an unknown code falls back to 500.
            let status = StatusCode::from_u16(other).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            (status, Json(serde_json::json!({"error": "boom"})))
        }
    }
}

/// Spawn the mock endpoint on a loopback port. Returns its base URL and a
/// handle to the shared state (call count, received prompts).
async fn spawn_mock(script: Vec<MockReply>) -> (String, MockState) {
    spawn_mock_with_cancellation(script, None).await
}

/// [`spawn_mock`] whose handler additionally fires
/// `SessionManager::cancel_session` for `cancel` right before it answers — the
/// cancellation that races a delivered answer (mid-request).
async fn spawn_mock_with_cancellation(
    script: Vec<MockReply>,
    cancel: Option<(SessionManager, String)>,
) -> (String, MockState) {
    let state = MockState {
        script: Arc::new(Mutex::new(script)),
        calls: Arc::new(AtomicUsize::new(0)),
        prompts: Arc::new(Mutex::new(Vec::new())),
        cancel,
        cancellation_fired: Arc::new(AtomicBool::new(false)),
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
/// DNS), results redirected into a fresh temp dir.
struct Harness {
    executor: BenchmarkExecutor,
    results_dir: std::path::PathBuf,
    _results_keepalive: tempfile::TempDir,
    _config_dir: tempfile::TempDir,
}

async fn harness(endpoint: &str) -> Harness {
    let config_dir = tempfile::tempdir().expect("tempdir");
    let results = tempfile::tempdir().expect("tempdir");
    let results_dir = results.path().to_path_buf();
    let config_path = config_dir.path().join("config.yaml");
    std::fs::write(
        &config_path,
        format!(
            "inference_endpoint: \"{endpoint}\"\ndocker:\n  httpbin:\n    enabled: false\nqa:\n  request_timeout_secs: 10\n"
        ),
    )
    .expect("write test config");
    let executor = BenchmarkExecutor::new(ExecutorConfig {
        config_path: config_path.to_str().unwrap().to_string(),
        results_dir_override: Some(results_dir.to_path_buf()),
        web_port: 0,
    })
    .await
    .expect("hermetic executor construction");
    Harness {
        executor,
        results_dir,
        _results_keepalive: results,
        _config_dir: config_dir,
    }
}

/// A direct AIME session for one question, registered with the manager (so its
/// cancellation token exists). No seed/shots run parameters: AIME samples
/// nothing at runtime and is always zero-shot, and the executor never reads
/// them. `year` is the question's competition year (the `QaPoolItem::group`
/// the queue item's language carries).
fn aime_session(sm: &SessionManager, question_id: &str, year: &str) -> BenchmarkSession {
    sm.create_session(
        "direct".to_string(),
        vec![year.to_string()],
        MODEL.to_string(),
        None,
        Some(question_id.to_string()),
        false,
        300_000,
    )
    .with_category_value(Category::Aime)
}

/// The result file the executor must have written for one question. `year` is
/// the question's competition year — the result's `language` (the
/// `QaPoolItem::group` every QA category namespaces by).
fn result_path(results_dir: &std::path::Path, year: &str, question_id: &str) -> std::path::PathBuf {
    results_dir
        .join(benchmark_types::util::result_directory("direct", MODEL))
        .join(Category::Aime.to_string())
        .join(format!("result_direct_{year}_{question_id}.json"))
}

/// Run one AIME session to completion and return the final session state.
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
        .expect("AIME execution completes");
    sm.get_session(&id).expect("session present")
}

/// A BenchmarkService wired against `endpoint` (the hermetic pattern): the
/// executor points at it, so a scheduler test that spawns a mock and passes
/// its endpoint can assert scheduling never calls it. Nothing here executes a
/// run.
async fn aime_test_service(endpoint: &str, results_dir: &std::path::Path) -> BenchmarkService {
    let dir = tempfile::tempdir().expect("tempdir");
    let config_path = dir.path().join("config.yaml");
    std::fs::write(
        &config_path,
        format!("inference_endpoint: \"{endpoint}\"\n"),
    )
    .expect("write test config");
    let executor = BenchmarkExecutor::new(ExecutorConfig {
        config_path: config_path.to_str().unwrap().to_string(),
        results_dir_override: Some(results_dir.to_path_buf()),
        web_port: 0,
    })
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

// =============================================================================
// Prompt shape + grading + pool (real bundle, no endpoint)
// =============================================================================

/// The zero-shot prompt the dispatch surface builds for an AIME item is the
/// CoT shape for an answer-less integer problem: the step-by-step instruction
/// naming the single-integer 0–999 `Answer: N` format the grader parses, the
/// problem statement verbatim after a blank line — and nothing else (no
/// choices, no completion marker, no exemplars). AIME is always zero-shot.
#[test]
fn aime_zero_shot_prompt_is_cot_integer_format() {
    let q = &benchmark_qa::aime::aime_questions()[0];
    let item = benchmark_qa::QaItem::Aime(q.clone());
    let prompt = benchmark_qa::qa_build_prompt(&item, 0, &[]);

    // The CoT instruction and the final-answer format the grader parses.
    assert!(prompt.contains("step by step"));
    assert!(prompt.contains("Answer: N"));
    assert!(prompt.contains("single integer"));
    assert!(prompt.contains("between 0 and 999"));
    // The problem statement, verbatim, ending the prompt.
    assert!(
        prompt.ends_with(q.problem.as_str()),
        "the problem ends the prompt verbatim"
    );
    // Zero-shot: no few-shot exemplar header, no example answers.
    assert!(!prompt.contains("with answers"), "no exemplar header");
    // The dispatch surface routes the Aime variant to the builder, and the
    // builder is deterministic.
    assert_eq!(prompt, benchmark_qa::aime::build_aime_prompt(q));
    assert_eq!(prompt, benchmark_qa::qa_build_prompt(&item, 0, &[]));
}

/// The grading glue on the dispatch surface: the integer family. `grade` with
/// `QaItem::Aime` parses the reply (`parse_integer_answer`: boxed-first, the
/// last valid `answer` marker, the last non-empty line) and decides correctness
/// by `answer_accepted` set membership. Correct on every parse shape, wrong on
/// a parses-but-not-accepted value, unparseable on out-of-range and garbage
/// (never clamped). Graded against the REAL pool.
#[test]
fn aime_grading_is_the_integer_family() {
    use benchmark_qa::{grade, QaExpected, QaGrade, QaItem, QaParsed};

    let q = benchmark_qa::aime::aime_questions()
        .iter()
        .find(|q| q.id == "1983-01")
        .expect("1983-01 is in the pool");
    let answer = q.accepted_answers[0];
    let item = QaItem::Aime(q.clone());
    let expected = QaExpected::Integer(answer);
    let correct = || QaGrade::Correct {
        parsed: QaParsed::Integer(answer),
        expected,
    };

    // Boxed-first: `\boxed{N}`.
    assert_eq!(grade(&item, &format!("\\boxed{{{answer}}}")), correct());
    // Answer-marker: the last valid "answer" marker's integer.
    assert_eq!(
        grade(&item, &format!("The final answer is {answer}.")),
        correct()
    );
    // Last-line: no marker, the last non-empty line is the integer.
    assert_eq!(
        grade(&item, &format!("After careful calculation,\n{answer}")),
        correct()
    );

    // Parses but not accepted: wrong, verdict carries both values.
    let wrong = (0..=999u16)
        .find(|v| !q.accepted_answers.contains(v))
        .expect("an in-range value outside the accepted set");
    assert_eq!(
        grade(&item, &format!("Answer: {wrong}")),
        QaGrade::Wrong {
            parsed: QaParsed::Integer(wrong),
            expected,
        }
    );

    // Out-of-range: unparseable (never clamped); `\boxed{1234}` is a committed
    // answer — no fall-through to a later marker or line.
    assert_eq!(
        grade(&item, r"\boxed{1234}"),
        QaGrade::Unparseable { expected },
        "out-of-range is unparseable, never clamped"
    );
    // No parseable integer: unparseable (counted wrong downstream).
    assert_eq!(
        grade(&item, "I do not know."),
        QaGrade::Unparseable { expected }
    );
}

/// The multi-answer acceptance through the dispatch surface: the real 2022 AIME
/// II #8 row accepts BOTH 80 and 81 (`answer_accepted` set membership); 82 is
/// wrong. Graded against the REAL pool row, not a fixture.
#[test]
fn aime_grading_multi_answer_accepts_both_on_the_real_row() {
    use benchmark_qa::{grade, QaExpected, QaGrade, QaItem, QaParsed};

    let row = benchmark_qa::aime::aime_questions()
        .iter()
        .find(|q| q.id == "2022-ii08")
        .expect("2022-ii08 is in the pool");
    assert_eq!(row.accepted_answers, vec![80, 81]);
    let item = QaItem::Aime(row.clone());
    let expected = QaExpected::Integer(80);

    for accepted in [80u16, 81] {
        assert_eq!(
            grade(&item, &format!("Answer: {accepted}")),
            QaGrade::Correct {
                parsed: QaParsed::Integer(accepted),
                expected,
            },
            "{accepted} is accepted"
        );
    }
    assert_eq!(
        grade(&item, "Answer: 82"),
        QaGrade::Wrong {
            parsed: QaParsed::Integer(82),
            expected,
        }
    );
}

/// The pool accessor returns the full embedded 1,020: unique ids, 4-digit
/// years, and a non-empty accepted-answer set within 0–999 on every row.
#[test]
fn pool_accessor_returns_1020_unique_ids_with_valid_answers() {
    let pool = benchmark_qa::aime::aime_questions();
    assert_eq!(pool.len(), 1_020, "the AIME pool is 1,020 problems");
    let mut ids: std::collections::HashSet<&str> =
        std::collections::HashSet::with_capacity(pool.len());
    for q in pool {
        assert!(ids.insert(&q.id), "duplicate question id `{}`", q.id);
        assert!(
            q.year.len() == 4 && q.year.chars().all(|c| c.is_ascii_digit()),
            "{}: year `{}` is not 4 ascii digits",
            q.id,
            q.year
        );
        assert!(
            !q.accepted_answers.is_empty(),
            "{}: empty accepted_answers",
            q.id
        );
        assert!(
            q.accepted_answers.iter().all(|a| *a <= 999),
            "{}: an accepted answer is outside 0..=999",
            q.id
        );
    }
    assert_eq!(ids.len(), 1_020);
}

// =============================================================================
// Executor dispatch + result plumbing (mock endpoint, real pool questions)
// =============================================================================

/// The happy path — and the dispatch proof: a `Category::Aime` session runs
/// the AIME path (not the MMLU/MMLU-Pro path, not an agent path) against the
/// endpoint. A correct answer saves a graded result and leaves the session
/// COMPLETED; the result carries the AIME plumbing (`qa_graded = Some(true)`,
/// `qa_shots = Some(0)`, no seed, `qa_year` = the parsed year, `qa_part` = the
/// sitting label), the concise verdict; the session output streams the reply
/// text itself (the preview's product), but never the prompt.
#[tokio::test]
async fn aime_correct_answer_completes_and_saves_a_graded_result() {
    let question = benchmark_qa::aime::aime_questions()
        .iter()
        .find(|q| q.id == "1983-01")
        .expect("1983-01 is in the pool");
    let answer = question.accepted_answers[0];
    let filler = "After careful consideration,";
    let (endpoint, mock) = spawn_mock(vec![MockReply::ok(&format!(
        "{filler} the answer is {answer}."
    ))])
    .await;
    let harness = harness(&endpoint).await;
    let sm = SessionManager::new();
    let session = aime_session(&sm, &question.id, &question.year);

    let final_session = run(&harness, &sm, session).await;

    assert_eq!(final_session.status, RunStatus::COMPLETED);
    assert_eq!(final_session.completed_exercises, 1);

    // The result file: real persister output, deserializable as AgentResult.
    let path = result_path(&harness.results_dir, &question.year, &question.id);
    assert!(
        path.exists(),
        "result file must be saved at {}",
        path.display()
    );
    let raw = std::fs::read_to_string(&path).unwrap();
    let saved: AgentResult = serde_json::from_str(&raw).expect("parses");
    assert_eq!(saved.category, Category::Aime);
    assert_eq!(saved.exercise_name, question.id);
    assert_eq!(saved.language, question.year);
    assert!(saved.success, "the correct integer is a success");

    // Result-field plumbing: graded inline, zero-shot, no runtime seed, and
    // the year/sitting bridge across the String→i32 boundary.
    assert_eq!(saved.qa_graded, Some(true));
    assert_eq!(saved.qa_shots, Some(0), "AIME is zero-shot");
    assert_eq!(saved.qa_seed, None, "no runtime seed");
    assert_eq!(saved.qa_year, Some(1983), "the parsed year");
    assert_eq!(
        saved.qa_part.as_deref(),
        Some("single_sitting"),
        "the sitting's group label"
    );
    // The additive-only wire format: the set fields serialize, the unset ones
    // are skipped entirely.
    let wire: serde_json::Value = serde_json::from_str(&raw).expect("the result is JSON");
    assert_eq!(wire["qa_graded"], serde_json::json!(true));
    assert_eq!(wire["qa_shots"], serde_json::json!(0));
    assert_eq!(wire["qa_year"], serde_json::json!(1983));
    assert_eq!(wire["qa_part"], serde_json::json!("single_sitting"));
    assert!(
        wire.get("qa_seed").is_none(),
        "qa_seed is skipped when unset"
    );

    // The verdict is the only AIME content in the result or the output.
    assert_eq!(
        saved.output,
        format!("{}: correct ({})", question.id, answer)
    );
    let output = final_session.get_accumulated_output();
    assert!(output.contains("correct"), "verdict in session output");
    assert!(output.contains("zero-shot"), "the run banner");
    assert!(
        !output.contains(question.problem.as_str()),
        "the prompt must never be emitted"
    );
    // The reply text IS the preview's product: it streams verbatim.
    assert!(
        output.contains(filler),
        "the streamed reply reaches the preview; got: {output}"
    );

    // The prompt the endpoint received: the zero-shot CoT shape over the real
    // problem (the problem verbatim, the integer answer format).
    let prompts = mock.prompts.lock().unwrap();
    assert_eq!(prompts.len(), 1, "one call per question");
    assert!(
        prompts[0].contains(question.problem.as_str()),
        "the problem text, verbatim"
    );
    assert!(prompts[0].contains("step by step"));
    assert!(prompts[0].contains("Answer: N"));
    assert!(
        !prompts[0].contains("with answers"),
        "zero-shot: no exemplar header"
    );
}

/// A graded-wrong answer is the measurement, not a failure: the result is
/// saved (success=false, graded) and the session stays COMPLETED.
#[tokio::test]
async fn aime_graded_wrong_answer_completes_the_session() {
    let question = benchmark_qa::aime::aime_questions()
        .iter()
        .find(|q| q.id == "1983-01")
        .expect("1983-01 is in the pool");
    // An in-range integer outside the accepted set.
    let wrong = (0..=999u16)
        .find(|v| !question.accepted_answers.contains(v))
        .expect("an in-range value outside the accepted set");
    let expected = question.accepted_answers[0];
    let (endpoint, _mock) = spawn_mock(vec![MockReply::ok(&format!("Answer: {wrong}"))]).await;
    let harness = harness(&endpoint).await;
    let sm = SessionManager::new();
    let session = aime_session(&sm, &question.id, &question.year);

    let final_session = run(&harness, &sm, session).await;

    assert_eq!(final_session.status, RunStatus::COMPLETED);
    assert_eq!(final_session.completed_exercises, 1);

    let path = result_path(&harness.results_dir, &question.year, &question.id);
    let saved: AgentResult =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).expect("parses");
    assert!(!saved.success, "a wrong integer is not a success");
    assert_eq!(saved.exit_code, 1);
    // Graded — just graded wrong.
    assert_eq!(saved.qa_graded, Some(true));
    assert_eq!(saved.qa_shots, Some(0));
    assert_eq!(
        saved.output,
        format!(
            "{}: wrong (answered {}, expected {})",
            question.id, wrong, expected
        )
    );
}

/// An unparseable reply is graded wrong, not failed: the session completes
/// with a saved, graded-wrong result naming the expected integer. An
/// out-of-range boxed answer is unparseable (never clamped).
#[tokio::test]
async fn aime_unparseable_reply_is_graded_wrong() {
    let question = benchmark_qa::aime::aime_questions()
        .iter()
        .find(|q| q.id == "1983-01")
        .expect("1983-01 is in the pool");
    let expected = question.accepted_answers[0];
    let (endpoint, _mock) = spawn_mock(vec![MockReply::ok(
        "I cannot determine that from the information given.",
    )])
    .await;
    let harness = harness(&endpoint).await;
    let sm = SessionManager::new();
    let session = aime_session(&sm, &question.id, &question.year);

    let final_session = run(&harness, &sm, session).await;

    assert_eq!(final_session.status, RunStatus::COMPLETED);
    let path = result_path(&harness.results_dir, &question.year, &question.id);
    let saved: AgentResult =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).expect("parses");
    assert!(!saved.success);
    assert_eq!(saved.qa_graded, Some(true), "graded, just unparseable");
    assert_eq!(
        saved.output,
        format!(
            "{}: unparseable reply, graded wrong (expected {})",
            question.id, expected
        )
    );
}

/// The multi-answer problem through the real executor path: 2022 AIME II #8
/// accepts BOTH 80 and 81. Run once per accepted value (fresh harnesses — the
/// result file is per-question), each grades correct, and the verdict names the
/// PARSED value (the `QaGrade::Correct` record) — 81 when the reply parsed to
/// 81, not the canonical first accepted 80.
#[tokio::test]
async fn aime_multi_answer_accepts_either_and_verdict_names_parsed() {
    for accepted in [80u16, 81] {
        let (endpoint, _mock) =
            spawn_mock(vec![MockReply::ok(&format!("Answer: {accepted}"))]).await;
        let harness = harness(&endpoint).await;
        let sm = SessionManager::new();
        let session = aime_session(&sm, "2022-ii08", "2022");

        let final_session = run(&harness, &sm, session).await;

        assert_eq!(final_session.status, RunStatus::COMPLETED);
        let path = result_path(&harness.results_dir, "2022", "2022-ii08");
        let saved: AgentResult =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).expect("parses");
        assert!(saved.success, "{accepted} is accepted");
        // The verdict names the PARSED value, not the canonical first.
        assert_eq!(saved.output, format!("2022-ii08: correct ({accepted})"));
        assert_eq!(saved.qa_year, Some(2022));
        assert_eq!(saved.qa_part.as_deref(), Some("AIME II"));
    }
}

/// A cancellation mid-request — the session is cancelled through the real
/// manager path while the 200 reply is being sent — must not save a result:
/// the session ends CANCELLED with completed at 0.
///
/// The endpoint fires the cancellation right before answering, so the token is
/// guaranteed to be set by the time the reply reaches the executor. The exact
/// interleaving inside the client — aborting the request/body read vs. handing
/// the complete reply to the executor — is a race the client resolves either
/// way, and both outcomes must end with nothing saved: the client aborts, or
/// the executor's post-answer cancellation check catches the fired token before
/// grading and saving.
#[tokio::test]
async fn aime_cancellation_mid_request_saves_nothing() {
    let question = benchmark_qa::aime::aime_questions()
        .iter()
        .find(|q| q.id == "1983-01")
        .expect("1983-01 is in the pool");
    let answer = question.accepted_answers[0];
    let sm = SessionManager::new();
    let session = aime_session(&sm, &question.id, &question.year);
    let (endpoint, mock) = spawn_mock_with_cancellation(
        vec![MockReply::ok(&format!("Answer: {answer}"))],
        Some((sm.clone(), session.id.clone())),
    )
    .await;
    let harness = harness(&endpoint).await;

    let final_session = run(&harness, &sm, session).await;

    assert!(
        mock.cancellation_fired.load(Ordering::SeqCst),
        "the mock must have fired the cancellation mid-reply"
    );
    assert_eq!(final_session.status, RunStatus::CANCELLED);
    assert_eq!(
        final_session.completed_exercises, 0,
        "a cancelled run must not count as completed"
    );
    let output = final_session.get_accumulated_output();
    assert!(output.contains("Benchmark cancelled"), "got: {output}");
    let path = result_path(&harness.results_dir, &question.year, &question.id);
    assert!(!path.exists(), "a cancelled run saves nothing");
    assert_eq!(mock.calls.load(Ordering::SeqCst), 1);
}

/// A transport/protocol failure is not graded and saves nothing: the session
/// ends FAILED with the concrete error (a non-transient HTTP status, so no
/// retry), and no result file appears.
#[tokio::test]
async fn aime_transport_failure_saves_nothing() {
    let question = benchmark_qa::aime::aime_questions()
        .iter()
        .find(|q| q.id == "1983-01")
        .expect("1983-01 is in the pool");
    // 400 is non-transient (not retried): one call, then FAILED.
    let (endpoint, mock) = spawn_mock(vec![MockReply::status(400)]).await;
    let harness = harness(&endpoint).await;
    let sm = SessionManager::new();
    let session = aime_session(&sm, &question.id, &question.year);

    let final_session = run(&harness, &sm, session).await;

    assert_eq!(final_session.status, RunStatus::FAILED);
    let error = final_session.error_message.expect("concrete error set");
    assert!(error.contains("AIME request failed"), "got: {error}");
    assert_eq!(mock.calls.load(Ordering::SeqCst), 1, "400 is not retried");
    let path = result_path(&harness.results_dir, &question.year, &question.id);
    assert!(!path.exists(), "an ungraded run saves nothing");
}

/// An unknown question id is a protocol failure of the queue, not of the
/// model: the session ends FAILED with the concrete error, the endpoint is
/// never called, and nothing is saved.
#[tokio::test]
async fn aime_unknown_question_fails_without_calling_the_endpoint() {
    let (endpoint, mock) = spawn_mock(vec![MockReply::ok("Answer: 1")]).await;
    let harness = harness(&endpoint).await;
    let sm = SessionManager::new();
    let session = aime_session(&sm, "not_a_problem-99", "2025");

    let final_session = run(&harness, &sm, session).await;

    assert_eq!(final_session.status, RunStatus::FAILED);
    let output = final_session.get_accumulated_output();
    assert!(
        output.contains("AIME question not found in the dataset: not_a_problem-99"),
        "the concrete error: {output}"
    );
    assert_eq!(
        mock.calls.load(Ordering::SeqCst),
        0,
        "the endpoint is never called for an unknown question"
    );
    let category_dir = harness
        .results_dir
        .join(benchmark_types::util::result_directory("direct", MODEL))
        .join(Category::Aime.to_string());
    let saved_count = std::fs::read_dir(&category_dir)
        .map(|rd| rd.count())
        .unwrap_or(0);
    assert_eq!(saved_count, 0, "nothing is saved for an unknown question");
}

// =============================================================================
// Scheduler: the full pool by default; the year subset filters deterministically
// =============================================================================

/// `schedule_aime` with no year subset schedules the FULL embedded pool — all
/// 1,020 problems, one queue item each (deterministic, no sampling, no seed).
/// Every item is a `direct` AIME run carrying the problem id as the exercise
/// and the year as the language; the placeholder seed is the frozen queue-format
/// field the AIME executor ignores. Scheduling never calls the endpoint.
#[tokio::test]
async fn schedule_aime_schedules_the_full_pool_by_default() {
    let (endpoint, mock) = spawn_mock(vec![MockReply::ok("Answer: 1")]).await;
    let results = tempfile::tempdir().expect("tempdir");
    let service = aime_test_service(&endpoint, results.path()).await;

    let items = service.schedule_aime(MODEL.to_string(), false, None, None, None, None);
    let pool = benchmark_qa::aime::aime_questions();

    assert_eq!(items.len(), 1_020, "the full embedded pool: no sampling");
    assert!(
        items.iter().all(|i| i.category == Category::Aime),
        "every item carries the AIME category"
    );
    assert!(
        items.iter().all(|i| i.agent_name == "direct"),
        "QA runs bypass agents: every item is a direct run"
    );
    let ids: std::collections::HashSet<&str> = items.iter().map(|i| i.exercise.as_str()).collect();
    assert_eq!(ids.len(), 1_020, "one item per distinct problem id");
    assert!(
        items.iter().all(|i| pool
            .iter()
            .any(|q| q.id == i.exercise && q.year == i.language)),
        "exercise = problem id, language = the problem's year"
    );
    assert_eq!(
        mock.calls.load(Ordering::SeqCst),
        0,
        "scheduling never calls the endpoint"
    );
}

/// `schedule_aime` with a year subset filters the pool to exactly the selected
/// years' problems — deterministic pool selection, no sampling, no seed. The
/// subset is a membership filter, so the list's order and any duplicates are
/// irrelevant; the scheduled items stay in the pool's deterministic order and
/// every item's year is in the subset.
#[tokio::test]
async fn schedule_aime_year_subset_filters_to_exactly_the_selected_years() {
    let (endpoint, mock) = spawn_mock(vec![MockReply::ok("Answer: 1")]).await;
    let results = tempfile::tempdir().expect("tempdir");
    let service = aime_test_service(&endpoint, results.path()).await;

    // A two-year subset, deliberately in non-sorted order with a duplicate to
    // prove the filter is pure membership.
    let subset = vec!["2025".to_string(), "2024".to_string(), "2025".to_string()];
    let items = service.schedule_aime(
        MODEL.to_string(),
        false,
        Some(2),
        Some(subset.clone()),
        None,
        None,
    );
    let pool = benchmark_qa::aime::aime_questions();

    let expected: Vec<&benchmark_qa::aime::AimeQuestion> =
        pool.iter().filter(|q| subset.contains(&q.year)).collect();
    assert_eq!(
        items.len(),
        expected.len(),
        "exactly the selected years' problems ({} = 2024+2025)",
        expected.len()
    );
    assert!(
        !items.is_empty(),
        "the subset is non-empty (2024 and 2025 are in the pool)"
    );
    assert!(
        items.iter().all(|i| i.category == Category::Aime),
        "every item carries the AIME category"
    );
    // Every scheduled item's year is in the subset, and the language carries
    // it; the exercise is the problem id.
    for item in &items {
        let q = pool
            .iter()
            .find(|q| q.id == item.exercise)
            .unwrap_or_else(|| panic!("{} is in the pool", item.exercise));
        assert!(
            subset.contains(&q.year),
            "item {} has year {} outside the subset",
            item.exercise,
            q.year
        );
        assert_eq!(item.language, q.year, "language = the problem's year");
    }
    // The subset's years are exactly 2024 + 2025's problems.
    let scheduled_years: std::collections::HashSet<&str> =
        items.iter().map(|i| i.language.as_str()).collect();
    assert_eq!(scheduled_years.len(), 2, "exactly two years selected");
    assert!(scheduled_years.contains("2024"));
    assert!(scheduled_years.contains("2025"));
    assert_eq!(
        mock.calls.load(Ordering::SeqCst),
        0,
        "scheduling never calls the endpoint"
    );
}
