//! Hermetic integration tests for the GPQA direct-execution vertical slice.
//!
//! The MMLU slice's tests (`mmlu_execution.rs`) are the pattern; this file
//! is GPQA's, and touches neither the MMLU tests nor their paths. What is
//! exercised, end to end where noted:
//!
//! - the zero-shot CoT prompt shape (synthetic fixture: the four lettered
//!   choices A–D, the step-by-step instruction, the final-letter format the
//!   grader parses, no exemplars);
//! - the letter-family grading (synthetic fixture: correct letter →
//!   Correct, wrong letter → Wrong, garbage → Unparseable, a letter outside
//!   A–D rejected — never clamped);
//! - `parse_letter`'s four-choice boundary;
//! - the embedded pool accessor (the real bundle, like the sweb/exercises
//!   precedent tests): 198 questions, unique ids, valid answer indices;
//! - executor dispatch: a `Category::Gpqa` session runs the GPQA path
//!   against an in-process mock OpenAI-compatible endpoint (no real model
//!   server) — a graded answer saves a result and completes, a graded-wrong
//!   answer is the measurement, an unparseable reply is graded wrong, an
//!   unknown id fails without calling the endpoint, and every QA category
//!   routes to its execution arm, never the agent path;
//! - result-field plumbing: `qa_graded = Some(true)`, `qa_shots = Some(0)`,
//!   `qa_seed`/`qa_year`/`qa_part` unset (the additive-only wire format
//!   skips them);
//! - the scheduler: `schedule_qa` with the GPQA category schedules the full
//!   embedded 198 — no stratified sampling.
//!
//! Prompts and raw model replies never reach the session output or the
//! saved result — only the concise verdict.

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
use benchmark_web::services::session_manager::SessionManager;
use benchmark_web::services::{QueueConfig, QueueProcessor, ResultService};
use std::sync::atomic::{AtomicUsize, Ordering};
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
}

/// Shared mock state: the reply script (last entry repeats), the call count,
/// every prompt the endpoint received (for prompt-shape assertions), and
/// every request body (for the issue-#44 `reasoning_effort` assertions).
#[derive(Clone)]
struct MockState {
    script: Arc<Mutex<Vec<MockReply>>>,
    calls: Arc<AtomicUsize>,
    prompts: Arc<Mutex<Vec<String>>>,
    bodies: Arc<Mutex<Vec<serde_json::Value>>>,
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
    state.bodies.lock().unwrap().push(body);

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
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": "boom"})),
        ),
    }
}

/// Spawn the mock endpoint on a loopback port. Returns its base URL and a
/// handle to the shared state (call count, received prompts and bodies).
async fn spawn_mock(script: Vec<MockReply>) -> (String, MockState) {
    let state = MockState {
        script: Arc::new(Mutex::new(script)),
        calls: Arc::new(AtomicUsize::new(0)),
        prompts: Arc::new(Mutex::new(Vec::new())),
        bodies: Arc::new(Mutex::new(Vec::new())),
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

/// A direct GPQA session for one question, registered with the manager (so
/// its cancellation token exists). No seed/shots run parameters: GPQA
/// samples nothing at runtime, and the executor never reads them.
fn gpqa_session(sm: &SessionManager, question_id: &str, domain: &str) -> BenchmarkSession {
    sm.create_session(
        "direct".to_string(),
        vec![domain.to_string()],
        MODEL.to_string(),
        None,
        Some(question_id.to_string()),
        false,
        300_000,
    )
    .with_category_value(Category::Gpqa)
}

/// The result file the executor must have written for one question.
fn result_path(
    results_dir: &std::path::Path,
    domain: &str,
    question_id: &str,
) -> std::path::PathBuf {
    results_dir
        .join(benchmark_types::util::result_directory("direct", MODEL))
        .join(Category::Gpqa.to_string())
        .join(format!("result_direct_{domain}_{question_id}.json"))
}

/// Run one GPQA session to completion and return the final session state.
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
        .expect("GPQA execution completes");
    sm.get_session(&id).expect("session present")
}

/// A QueueProcessor whose executor answers at `endpoint` — hermetic like
/// `harness`. Scheduling never calls the endpoint; the processor exists so
/// the scheduler test runs the real queue code.
async fn queue_processor(endpoint: &str, results_dir: &std::path::Path) -> QueueProcessor {
    let config_dir = tempfile::tempdir().expect("tempdir");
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
    QueueProcessor::new(
        SessionManager::new(),
        ResultService::empty(results_dir.to_path_buf()),
        Arc::new(executor),
        ExerciseRunner::new(Arc::new(Config::default())),
        QueueConfig { parallelism: 2 },
    )
}

/// A synthetic GPQA question for the fixture-level tests: no network, no
/// embedded-bundle dependency.
fn fixture(answer: u8) -> benchmark_qa::gpqa::GpqaQuestion {
    benchmark_qa::gpqa::GpqaQuestion {
        id: "test_domain-001".to_string(),
        domain: "Test Domain".to_string(),
        subdomain: "Test Domain".to_string(),
        question: "What is the value of X?".to_string(),
        choices: [
            "alpha".to_string(),
            "beta".to_string(),
            "gamma".to_string(),
            "delta".to_string(),
        ],
        answer,
    }
}

// =============================================================================
// Prompt shape + grading + parse boundary (synthetic fixtures, no endpoint)
// =============================================================================

/// The prompt the dispatch surface builds for a GPQA item is the zero-shot
/// CoT shape: the question verbatim, the four choices lettered A–D, the
/// step-by-step instruction, and the final-letter format the grader parses —
/// and nothing else (no exemplars, no example answers).
#[test]
fn gpqa_prompt_shape_is_zero_shot_cot() {
    let q = fixture(2);
    let item = benchmark_qa::QaItem::Gpqa(q.clone());
    let prompt = benchmark_qa::qa_build_prompt(&item, 0, &[]);

    // The question text, verbatim.
    assert!(prompt.contains("What is the value of X?"));
    // The four choices, lettered A–D in display order.
    assert!(prompt.contains("A. alpha"));
    assert!(prompt.contains("B. beta"));
    assert!(prompt.contains("C. gamma"));
    assert!(prompt.contains("D. delta"));
    // The CoT instruction and the final-answer format the grader parses.
    assert!(prompt.contains("step by step"));
    assert!(prompt.contains("Answer: X"));
    assert!(prompt.contains("A, B, C, or D"));
    // Zero-shot: no few-shot exemplar header, and exactly one choice per
    // letter — no exemplar blocks.
    assert!(!prompt.contains("with answers"), "no exemplar header");
    for letter in ['A', 'B', 'C', 'D'] {
        assert_eq!(
            prompt.matches(&format!("{letter}. ")).count(),
            1,
            "exactly one `{letter}. ` choice"
        );
    }
    // The dispatch surface routes the GPQA variant to this builder, and the
    // builder is deterministic.
    assert_eq!(prompt, benchmark_qa::gpqa::build_gpqa_prompt(&q));
}

/// The grading glue on the dispatch surface: the letter family. The recorded
/// post-shuffle answer index is the expected letter; correct → Correct,
/// wrong → Wrong, garbage → Unparseable (counted wrong downstream), and a
/// letter outside A–D is rejected — never clamped.
#[test]
fn gpqa_grading_is_the_letter_family() {
    use benchmark_qa::{grade, QaExpected, QaGrade, QaItem, QaParsed};

    // Correct letter (answer index 1 = B).
    let item = QaItem::Gpqa(fixture(1));
    assert_eq!(
        grade(&item, "Answer: B"),
        QaGrade::Correct {
            parsed: QaParsed::Letter(1),
            expected: QaExpected::Letter(1),
        }
    );

    // A letter that parses but is not the expected one: wrong.
    let item = QaItem::Gpqa(fixture(1));
    assert_eq!(
        grade(&item, "Answer: D"),
        QaGrade::Wrong {
            parsed: QaParsed::Letter(3),
            expected: QaExpected::Letter(1),
        }
    );

    // No parseable letter: unparseable (counted wrong downstream).
    let item = QaItem::Gpqa(fixture(1));
    assert_eq!(
        grade(&item, "I do not know."),
        QaGrade::Unparseable {
            expected: QaExpected::Letter(1),
        }
    );

    // A letter outside the 0..4 range: rejected, never clamped to D.
    let item = QaItem::Gpqa(fixture(1));
    assert_eq!(
        grade(&item, "Answer: E"),
        QaGrade::Unparseable {
            expected: QaExpected::Letter(1),
        }
    );
}

/// `parse_letter`'s four-choice boundary: A–D accepted, E and beyond
/// rejected (never clamped), the lone-letter and garbage branches behave.
#[test]
fn parse_letter_with_four_choices_accepts_a_d_only() {
    assert_eq!(benchmark_qa::parse_letter("Answer: A", 4), Some(0));
    assert_eq!(benchmark_qa::parse_letter("Answer: D", 4), Some(3));
    assert_eq!(
        benchmark_qa::parse_letter("Answer: E", 4),
        None,
        "E is outside the A–D range: rejected, never clamped"
    );
    assert_eq!(
        benchmark_qa::parse_letter("Some reasoning here.\nB", 4),
        Some(1),
        "a lone letter on the last line"
    );
    assert_eq!(
        benchmark_qa::parse_letter("The value is complex.", 4),
        None,
        "no letter to extract"
    );
}

// =============================================================================
// Embedded pool (the real bundle — like the sweb/exercises precedent tests)
// =============================================================================

/// The pool accessor returns the full embedded 198: unique ids, four
/// non-empty choices, an answer index in `0..4`.
#[test]
fn pool_accessor_returns_198_unique_ids_with_valid_answers() {
    let pool = benchmark_qa::gpqa::gpqa_questions();
    assert_eq!(pool.len(), 198, "the GPQA Diamond pool is 198 questions");
    let mut ids: std::collections::HashSet<&str> =
        std::collections::HashSet::with_capacity(pool.len());
    for q in pool {
        assert!(ids.insert(&q.id), "duplicate question id `{}`", q.id);
        assert_eq!(q.choices.len(), 4, "{}: four choices", q.id);
        for (i, choice) in q.choices.iter().enumerate() {
            assert!(!choice.trim().is_empty(), "{}: choice {i} is empty", q.id);
        }
        assert!(q.answer < 4, "{}: answer {} outside 0..4", q.id, q.answer);
    }
    assert_eq!(ids.len(), 198);
}

// =============================================================================
// Executor dispatch + result plumbing (mock endpoint, real pool question)
// =============================================================================

/// The happy path — and the dispatch proof: a `Category::Gpqa` session runs
/// the GPQA path (not the MMLU path, not an agent path) against the endpoint.
/// A correct answer saves a graded result and leaves the session COMPLETED;
/// the result carries the GPQA plumbing (`qa_graded = Some(true)`,
/// `qa_shots = Some(0)`, no seed/year/part; no MMLU fields), the concise
/// verdict; the session output streams the reply text itself (the preview's
/// product), but never the prompt.
#[tokio::test]
async fn gpqa_correct_answer_completes_and_saves_a_graded_result() {
    let question = &benchmark_qa::gpqa::gpqa_questions()[0];
    let letter = (b'A' + question.answer) as char;
    let filler = "After careful consideration,";
    let (endpoint, mock) = spawn_mock(vec![MockReply::ok(&format!(
        "{filler} the answer is {letter}."
    ))])
    .await;
    let harness = harness(&endpoint).await;
    let sm = SessionManager::new();
    let session = gpqa_session(&sm, &question.id, &question.domain);

    let final_session = run(&harness, &sm, session).await;

    assert_eq!(final_session.status, RunStatus::COMPLETED);
    assert_eq!(final_session.completed_exercises, 1);

    // The result file: real persister output, deserializable as AgentResult.
    let path = result_path(&harness.results_dir, &question.domain, &question.id);
    assert!(
        path.exists(),
        "result file must be saved at {}",
        path.display()
    );
    let raw = std::fs::read_to_string(&path).unwrap();
    let saved: AgentResult = serde_json::from_str(&raw).expect("parses");
    assert_eq!(saved.category, Category::Gpqa);
    assert_eq!(saved.exercise_name, question.id);
    assert_eq!(saved.language, question.domain);
    assert!(saved.success, "the correct letter is a success");

    // Result-field plumbing: graded inline, zero-shot, no runtime seed (the
    // choice shuffle is frozen at build time — its provenance lives in
    // qa.lock.yaml, not the result file), no AIME fields.
    assert_eq!(saved.qa_graded, Some(true));
    assert_eq!(saved.qa_shots, Some(0));
    assert_eq!(saved.qa_seed, None);
    assert_eq!(saved.qa_year, None);
    assert_eq!(saved.qa_part, None);
    // MMLU keeps its own fields; GPQA results never carry them.
    assert_eq!(saved.mmlu_graded, None);
    assert_eq!(saved.mmlu_seed, None);
    assert_eq!(saved.mmlu_shots, None);
    // The additive-only wire format: the set fields serialize, the unset
    // ones are skipped entirely (checked on the parsed JSON — the persister
    // pretty-prints, so the exact spacing is not the contract).
    let wire: serde_json::Value = serde_json::from_str(&raw).expect("the result is JSON");
    assert_eq!(wire["qa_graded"], serde_json::json!(true));
    assert_eq!(wire["qa_shots"], serde_json::json!(0));
    assert!(
        wire.get("qa_seed").is_none(),
        "qa_seed is skipped when unset"
    );
    assert!(
        wire.get("qa_year").is_none(),
        "qa_year is skipped when unset"
    );
    assert!(
        wire.get("qa_part").is_none(),
        "qa_part is skipped when unset"
    );

    // The verdict is the only GPQA content in the result or the output.
    assert_eq!(
        saved.output,
        format!("{}: correct ({})", question.id, letter)
    );
    let output = final_session.get_accumulated_output();
    assert!(output.contains("correct"), "verdict in session output");
    assert!(output.contains("zero-shot"), "the run banner");
    assert!(
        !output.contains(question.question.as_str()),
        "the prompt must never be emitted"
    );
    // The reply text IS the preview's product: it streams verbatim.
    assert!(
        output.contains(filler),
        "the streamed reply reaches the preview; got: {output}"
    );

    // The prompt the endpoint received: the zero-shot CoT shape over the
    // real question.
    let prompts = mock.prompts.lock().unwrap();
    assert_eq!(prompts.len(), 1, "one call per question");
    assert!(
        prompts[0].contains(question.question.as_str()),
        "the question text, verbatim"
    );
    for (i, choice) in question.choices.iter().enumerate() {
        assert!(
            prompts[0].contains(&format!("{}. {}", (b'A' + i as u8) as char, choice)),
            "choice {} rendered as a lettered line",
            i
        );
    }
    assert!(prompts[0].contains("step by step"));
    assert!(prompts[0].contains("Answer: X"));
    assert!(
        !prompts[0].contains("with answers"),
        "zero-shot: no exemplar header"
    );

    // Issue #44's byte-identical default: no thinking level on the session,
    // so the request body carries NO `reasoning_effort` key and the saved
    // result records none.
    let bodies = mock.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    assert!(
        bodies[0].get("reasoning_effort").is_none(),
        "an unselected run must not add the key"
    );
    drop(bodies);
    assert_eq!(
        saved.thinking_level, None,
        "an unselected run records no level"
    );
    assert!(
        wire.get("thinking_level").is_none(),
        "the unset level is skipped in the saved result"
    );
}

/// Issue #44 (executor leg, end to end): a GPQA session carrying a thinking
/// level sends it to the endpoint as `reasoning_effort` — verbatim, the
/// serving side does the alias handling — and the saved result records the
/// level, so the effort behind the score is part of the result.
#[tokio::test]
async fn gpqa_thinking_level_reaches_the_endpoint_and_the_result() {
    let question = &benchmark_qa::gpqa::gpqa_questions()[0];
    let letter = (b'A' + question.answer) as char;
    let (endpoint, mock) = spawn_mock(vec![MockReply::ok(&format!("Answer: {letter}"))]).await;
    let harness = harness(&endpoint).await;
    let sm = SessionManager::new();
    let mut session = gpqa_session(&sm, &question.id, &question.domain);
    session.thinking_level = Some("high".to_string());

    let final_session = run(&harness, &sm, session).await;

    assert_eq!(final_session.status, RunStatus::COMPLETED);

    // The request body: `reasoning_effort` carries the selected level
    // verbatim, and the rest of the well-formed request is untouched.
    let bodies = mock.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["reasoning_effort"], serde_json::json!("high"));
    assert_eq!(bodies[0]["model"], serde_json::json!(MODEL));
    assert_eq!(bodies[0]["temperature"], serde_json::json!(0.0));
    // Streamed since issue #43; the reasoning-effort field is orthogonal.
    assert_eq!(bodies[0]["stream"], serde_json::json!(true));
    drop(bodies);

    // The saved result records the level.
    let path = result_path(&harness.results_dir, &question.domain, &question.id);
    let raw = std::fs::read_to_string(&path).unwrap();
    let saved: AgentResult = serde_json::from_str(&raw).expect("parses");
    assert_eq!(saved.thinking_level.as_deref(), Some("high"));
    let wire: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(wire["thinking_level"], serde_json::json!("high"));
}

/// A graded-wrong answer is the measurement, not a failure: the result is
/// saved (success=false, graded) and the session stays COMPLETED.
#[tokio::test]
async fn gpqa_graded_wrong_answer_completes_the_session() {
    let question = &benchmark_qa::gpqa::gpqa_questions()[0];
    let wrong = if question.answer == 0 { 1 } else { 0 };
    let wrong_letter = (b'A' + wrong) as char;
    let (endpoint, _mock) =
        spawn_mock(vec![MockReply::ok(&format!("Answer: {wrong_letter}"))]).await;
    let harness = harness(&endpoint).await;
    let sm = SessionManager::new();
    let session = gpqa_session(&sm, &question.id, &question.domain);

    let final_session = run(&harness, &sm, session).await;

    assert_eq!(final_session.status, RunStatus::COMPLETED);
    assert_eq!(final_session.completed_exercises, 1);

    let path = result_path(&harness.results_dir, &question.domain, &question.id);
    let saved: AgentResult =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).expect("parses");
    assert!(!saved.success, "a wrong letter is not a success");
    assert_eq!(saved.exit_code, 1);
    // Graded — just graded wrong.
    assert_eq!(saved.qa_graded, Some(true));
    assert_eq!(saved.qa_shots, Some(0));
    assert_eq!(
        saved.output,
        format!(
            "{}: wrong (answered {}, expected {})",
            question.id,
            wrong_letter,
            (b'A' + question.answer) as char
        )
    );
}

/// An unparseable reply is graded wrong, not failed: the session completes
/// with a saved, graded-wrong result naming the expected letter.
#[tokio::test]
async fn gpqa_unparseable_reply_is_graded_wrong() {
    let question = &benchmark_qa::gpqa::gpqa_questions()[0];
    let (endpoint, _mock) = spawn_mock(vec![MockReply::ok(
        "I cannot determine that from the information given.",
    )])
    .await;
    let harness = harness(&endpoint).await;
    let sm = SessionManager::new();
    let session = gpqa_session(&sm, &question.id, &question.domain);

    let final_session = run(&harness, &sm, session).await;

    assert_eq!(final_session.status, RunStatus::COMPLETED);
    let path = result_path(&harness.results_dir, &question.domain, &question.id);
    let saved: AgentResult =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).expect("parses");
    assert!(!saved.success);
    assert_eq!(saved.qa_graded, Some(true), "graded, just unparseable");
    assert_eq!(
        saved.output,
        format!(
            "{}: unparseable reply, graded wrong (expected {})",
            question.id,
            (b'A' + question.answer) as char
        )
    );
}

/// An unknown question id is a protocol failure of the queue, not of the
/// model: the session ends FAILED with the concrete error, the endpoint is
/// never called, and nothing is saved.
#[tokio::test]
async fn gpqa_unknown_question_fails_without_calling_the_endpoint() {
    let (endpoint, mock) = spawn_mock(vec![MockReply::ok("Answer: A")]).await;
    let harness = harness(&endpoint).await;
    let sm = SessionManager::new();
    let session = gpqa_session(&sm, "not_a_question-999", "Physics");

    let final_session = run(&harness, &sm, session).await;

    assert_eq!(final_session.status, RunStatus::FAILED);
    let output = final_session.get_accumulated_output();
    assert!(
        output.contains("GPQA question not found in the dataset: not_a_question-999"),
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
        .join(Category::Gpqa.to_string());
    let saved_count = std::fs::read_dir(&category_dir)
        .map(|rd| rd.count())
        .unwrap_or(0);
    assert_eq!(saved_count, 0, "nothing is saved for an unknown question");
}

/// Dispatch precision — the no-fallthrough contract, restructured.
///
/// History: this test used to prove a QA category WITHOUT an execution path
/// fails loudly. It used `Category::MmluPro` while MMLU-Pro had no execution
/// path; Task 10c gave MMLU-Pro one (see `mmlupro_execution.rs`) and repointed
/// the test at `Category::Aime`; Task 13a gave AIME one (see
/// `aime_execution.rs`). After 13a EVERY QA category (`mmlu`/`gpqa`/
/// `mmlupro`/`aime`) has an execution path, so there is no real pathless QA
/// category left to point at, and the original premise is falsified.
///
/// The contract it protected is preserved and strengthened here: a QA session
/// must never silently fall into an agent path it cannot run. Every QA category
/// routes to its own `execute_qa_*` arm — proven by giving each category an
/// unknown id and asserting the category-specific "question not found" error
/// (only that category's QA arm produces it; the agent path would never, and
/// the pathless fallback would produce a different error). `execute` gates on
/// `Category::is_qa` BEFORE agent construction, so a QA session can never
/// reach the ClaudeAgent fallback; the executor's `execute_qa` fallback arm
/// remains the guard for any FUTURE category added to `is_qa` without an arm.
#[tokio::test]
async fn every_qa_category_routes_to_its_execution_path_never_the_agent_path() {
    let (endpoint, mock) = spawn_mock(vec![MockReply::ok("Answer: A")]).await;
    let harness = harness(&endpoint).await;

    // (category, the error substring only that category's QA arm produces).
    let cases: [(Category, &str); 4] = [
        (Category::Mmlu, "MMLU question not found in the dataset"),
        (Category::Gpqa, "GPQA question not found in the dataset"),
        (
            Category::MmluPro,
            "MMLU-Pro question not found in the dataset",
        ),
        (Category::Aime, "AIME question not found in the dataset"),
    ];

    for (category, expected) in cases {
        let sm = SessionManager::new();
        let session = sm
            .create_session(
                "direct".to_string(),
                vec!["unknown".to_string()],
                MODEL.to_string(),
                None,
                Some("unknown-question-999".to_string()),
                false,
                300_000,
            )
            .with_category_value(category);

        let final_session = run(&harness, &sm, session).await;

        assert_eq!(final_session.status, RunStatus::FAILED, "{category}");
        let output = final_session.get_accumulated_output();
        assert!(
            output.contains(expected),
            "{category}: the category-specific QA not-found error, got: {output}"
        );
        assert!(
            !output.contains("no QA execution path"),
            "{category}: must route to its arm, not the pathless fallback"
        );
    }

    assert_eq!(
        mock.calls.load(Ordering::SeqCst),
        0,
        "an unknown id fails before any request, in every QA arm"
    );
}

// =============================================================================
// Scheduler: the full pool, no sampling
// =============================================================================

/// `schedule_qa` with the GPQA category schedules the FULL embedded pool —
/// all 198 questions, one queue item each (no stratified sampling: the
/// choice shuffle is frozen at build time). GPQA has no runtime seed: the
/// scheduler's seed parameter is the frozen queue-format field; the recorded
/// value is a placeholder the GPQA executor ignores (the result records
/// `qa_seed = None`). Scheduling never calls the endpoint.
#[tokio::test]
async fn schedule_qa_schedules_the_full_gpqa_pool_without_sampling() {
    let (endpoint, mock) = spawn_mock(vec![MockReply::ok("Answer: A")]).await;
    let results = tempfile::tempdir().expect("tempdir");
    let processor = queue_processor(&endpoint, results.path()).await;

    let items: Vec<benchmark_qa::QaItem> = benchmark_qa::gpqa::gpqa_questions()
        .iter()
        .map(|q| benchmark_qa::QaItem::Gpqa(q.clone()))
        .collect();
    let scheduled = processor.schedule_qa(
        Category::Gpqa,
        items,
        MODEL.to_string(),
        0, // zero-shot
        0, // placeholder: GPQA has no runtime seed (see the test docs)
        false,
        None,
        None,
    );

    assert_eq!(
        scheduled.len(),
        198,
        "the full embedded pool: no stratified sampling"
    );
    assert!(
        scheduled.iter().all(|i| i.category == Category::Gpqa),
        "every item carries the GPQA category"
    );
    assert!(
        scheduled.iter().all(|i| i.agent_name == "direct"),
        "QA runs bypass agents: every item is a direct run"
    );
    assert!(
        scheduled.iter().all(|i| i.mmlu_shots == Some(0)),
        "zero-shot recorded on every item"
    );
    let ids: std::collections::HashSet<&str> =
        scheduled.iter().map(|i| i.exercise.as_str()).collect();
    assert_eq!(ids.len(), 198, "one item per distinct question id");
    assert!(
        scheduled
            .iter()
            .all(|i| benchmark_qa::gpqa::gpqa_questions()
                .iter()
                .any(|q| q.id == i.exercise && q.domain == i.language)),
        "exercise = question id, language = question domain"
    );
    assert_eq!(
        mock.calls.load(Ordering::SeqCst),
        0,
        "scheduling never calls the endpoint"
    );
}
