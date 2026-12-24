//! Hermetic integration tests for the MMLU-Pro direct-execution vertical
//! slice (Task 10c).
//!
//! The GPQA slice's tests (`gpqa_execution.rs`) are the pattern; this file is
//! MMLU-Pro's, and touches neither the GPQA tests nor their paths. What is
//! exercised, end to end where noted:
//!
//! - the 0-shot CoT prompt shape (synthetic fixture: the dynamic lettered
//!   choices, the step-by-step instruction, the final-letter format the
//!   grader parses, no exemplars) and the 5-shot CoT shape (real pool
//!   question + real validation-split exemplars: subject header, verbatim
//!   CoT exemplars, the MMLU-family `Answer:` completion);
//! - the letter-family grading bounded by the choice count (synthetic
//!   fixture: correct letter → Correct, wrong letter → Wrong, garbage →
//!   Unparseable, a letter beyond the choice count rejected — never clamped;
//!   the 10-option boundary reaches J and stops there);
//! - the embedded pool accessor (the real bundle, like the sweb/exercises
//!   precedent tests): 12,032 questions, unique ids, 3..=10 valid options;
//! - executor dispatch: a `Category::MmluPro` session runs the MMLU-Pro path
//!   against an in-process mock OpenAI-compatible endpoint (no real model
//!   server) — a graded answer saves a result and completes, a graded-wrong
//!   answer is the measurement, an unparseable reply is graded wrong, an
//!   unknown id fails without calling the endpoint, and a 5-shot run renders
//!   the validation-split exemplars into the prompt;
//! - result-field plumbing: `qa_graded = Some(true)`, `qa_shots` = the shots
//!   mode run, `qa_seed`/`qa_year`/`qa_part` unset (the additive-only wire
//!   format skips them), and no MMLU fields;
//! - the scheduler: `schedule_qa` with the MMLU-Pro category schedules the
//!   full embedded 12,032 — no stratified sampling — and the service-level
//!   `schedule_mmlupro` records the `shots` parameter on every item.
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
use benchmark_web::services::{
    BenchmarkService, QueueConfig, QueueProcessor, ResultService, SessionManager,
};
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
/// and every prompt the endpoint received (for prompt-shape assertions).
#[derive(Clone)]
struct MockState {
    script: Arc<Mutex<Vec<MockReply>>>,
    calls: Arc<AtomicUsize>,
    prompts: Arc<Mutex<Vec<String>>>,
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
/// handle to the shared state (call count, received prompts).
async fn spawn_mock(script: Vec<MockReply>) -> (String, MockState) {
    let state = MockState {
        script: Arc::new(Mutex::new(script)),
        calls: Arc::new(AtomicUsize::new(0)),
        prompts: Arc::new(Mutex::new(Vec::new())),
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

/// A direct MMLU-Pro session for one question, registered with the manager
/// (so its cancellation token exists). The shots run parameter is recorded on
/// the session exactly as the queue processor records it from the queue item
/// (the frozen `mmlu_` field names serve every QA category): 0 zero-shot,
/// 5 five-shot CoT.
fn mmlupro_session(
    sm: &SessionManager,
    question_id: &str,
    category: &str,
    shots: u8,
) -> BenchmarkSession {
    sm.create_session(
        "direct".to_string(),
        vec![category.to_string()],
        MODEL.to_string(),
        None,
        Some(question_id.to_string()),
        false,
        300_000,
    )
    .with_category_value(Category::MmluPro)
    .with_mmlu_shots(Some(shots))
}

/// The result file the executor must have written for one question.
fn result_path(
    results_dir: &std::path::Path,
    category: &str,
    question_id: &str,
) -> std::path::PathBuf {
    results_dir
        .join(benchmark_types::util::result_directory("direct", MODEL))
        .join(Category::MmluPro.to_string())
        .join(format!("result_direct_{category}_{question_id}.json"))
}

/// Run one MMLU-Pro session to completion and return the final session state.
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
        .expect("MMLU-Pro execution completes");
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

/// A BenchmarkService wired against an unreachable endpoint (the
/// `qa_web_surface.rs` hermetic pattern): scheduling never calls the
/// endpoint, and nothing here executes a run.
async fn mmlupro_test_service(results_dir: &std::path::Path) -> BenchmarkService {
    let dir = tempfile::tempdir().expect("tempdir");
    let config_path = dir.path().join("config.yaml");
    std::fs::write(
        &config_path,
        "inference_endpoint: \"http://127.0.0.1:9/v1\"\n",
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

/// A synthetic MMLU-Pro question for the fixture-level tests: no network, no
/// embedded-bundle dependency. `answer_index` and the answer letter always
/// agree (the pool's load guard pins that contract).
fn fixture(options: usize, answer_index: u8) -> benchmark_qa::mmlupro::MmluProQuestion {
    benchmark_qa::mmlupro::MmluProQuestion {
        question_id: "test-question".to_string(),
        question: "What is the value of X?".to_string(),
        options: (0..options).map(|i| format!("opt{i}")).collect(),
        answer: ((b'A' + answer_index) as char).to_string(),
        answer_index,
        category: "math".to_string(),
        src: "test-source".to_string(),
    }
}

// =============================================================================
// Prompt shape + grading + pool (synthetic fixtures + real bundle, no endpoint)
// =============================================================================

/// The prompt the dispatch surface builds for a zero-shot MMLU-Pro item is
/// the CoT shape with the dynamic letter range: the question verbatim, the
/// choices lettered A–D, the step-by-step instruction, the final-letter
/// format the grader parses — and nothing else (no exemplars, no example
/// answers).
#[test]
fn mmlupro_zero_shot_prompt_is_cot_with_dynamic_letters() {
    let q = fixture(4, 1);
    let item = benchmark_qa::QaItem::Mmlupro(q.clone());
    let prompt = benchmark_qa::qa_build_prompt(&item, 0, &[]);

    // The question text, verbatim.
    assert!(prompt.contains("What is the value of X?"));
    // The choices, lettered A–D in display order.
    assert!(prompt.contains("A. opt0"));
    assert!(prompt.contains("B. opt1"));
    assert!(prompt.contains("C. opt2"));
    assert!(prompt.contains("D. opt3"));
    // The CoT instruction and the final-answer format the grader parses —
    // with the letter range built from the choice count.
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
    // The dispatch surface routes the Mmlupro variant to this builder, and
    // the builder is deterministic.
    assert_eq!(
        prompt,
        benchmark_qa::mmlupro::build_mmlupro_zero_shot_prompt(&q)
    );
}

/// The 5-shot prompt the dispatch surface builds from the REAL embedded
/// validation split: the subject header naming the target's category, each
/// category exemplar's question + lettered choices + verbatim `cot_content`
/// worked solution, then the target question with the MMLU-family `Answer:`
/// completion.
#[test]
fn mmlupro_five_shot_prompt_carries_validation_exemplars() {
    // A real pool question and its category's five validation exemplars.
    let q = &benchmark_qa::mmlupro::mmlupro_questions()[0];
    let exemplars = benchmark_qa::mmlupro::exemplars_for(&q.category, 5);
    assert_eq!(exemplars.len(), 5, "every category holds 5 exemplars");

    let item = benchmark_qa::QaItem::Mmlupro(q.clone());
    let prompt = benchmark_qa::qa_build_prompt(&item, 5, &[]);

    // The subject header names the target's category.
    assert!(
        prompt.contains(&format!("(with answers) about {}.", q.category)),
        "subject header"
    );
    // Every exemplar's question and CoT worked solution appear verbatim.
    for ex in &exemplars {
        assert!(
            prompt.contains(ex.question.as_str()),
            "exemplar {} question present",
            ex.question_id
        );
        assert!(
            prompt.contains(ex.cot_content.as_str()),
            "exemplar {} cot_content embedded verbatim",
            ex.question_id
        );
    }
    // The target question and the MMLU-family completion marker.
    assert!(prompt.contains(q.question.as_str()), "target question");
    assert!(prompt.ends_with("Answer:"), "MMLU-family Answer: ending");
    // The dispatch surface reproduces the pure renderer exactly.
    assert_eq!(
        prompt,
        benchmark_qa::mmlupro::build_mmlupro_few_shot_prompt(q, &exemplars)
    );
}

/// The grading glue on the dispatch surface: the letter family bounded by
/// the question's choice count. The recorded answer index is the expected
/// letter; correct → Correct, wrong → Wrong, garbage → Unparseable (counted
/// wrong downstream), and a letter beyond the choice count is rejected —
/// never clamped. The 10-option boundary reaches J and stops there.
#[test]
fn mmlupro_grading_is_the_letter_family_bounded_by_choice_count() {
    use benchmark_qa::{grade, QaExpected, QaGrade, QaItem, QaParsed};

    // Correct letter (answer index 1 = B).
    let item = QaItem::Mmlupro(fixture(4, 1));
    assert_eq!(
        grade(&item, "Answer: B"),
        QaGrade::Correct {
            parsed: QaParsed::Letter(1),
            expected: QaExpected::Letter(1),
        }
    );

    // A letter that parses but is not the expected one: wrong.
    let item = QaItem::Mmlupro(fixture(4, 1));
    assert_eq!(
        grade(&item, "Answer: D"),
        QaGrade::Wrong {
            parsed: QaParsed::Letter(3),
            expected: QaExpected::Letter(1),
        }
    );

    // No parseable letter: unparseable (counted wrong downstream).
    let item = QaItem::Mmlupro(fixture(4, 1));
    assert_eq!(
        grade(&item, "I do not know."),
        QaGrade::Unparseable {
            expected: QaExpected::Letter(1),
        }
    );

    // A letter outside the 0..4 range: rejected, never clamped to D.
    let item = QaItem::Mmlupro(fixture(4, 1));
    assert_eq!(
        grade(&item, "Answer: E"),
        QaGrade::Unparseable {
            expected: QaExpected::Letter(1),
        }
    );

    // The 10-option boundary: J is accepted, K is rejected — never clamped.
    let ten = fixture(10, 9);
    let item = QaItem::Mmlupro(ten);
    assert_eq!(
        grade(&item, "Answer: J"),
        QaGrade::Correct {
            parsed: QaParsed::Letter(9),
            expected: QaExpected::Letter(9),
        }
    );
    let item = QaItem::Mmlupro(fixture(10, 9));
    assert_eq!(
        grade(&item, "Answer: K"),
        QaGrade::Unparseable {
            expected: QaExpected::Letter(9),
        },
        "K is outside the A–J range for 10 options: rejected, never clamped"
    );
}

/// The pool accessor returns the full embedded 12,032: unique question ids,
/// 3..=10 non-empty options, an answer index in range, and the answer letter
/// within the option range agreeing with the index.
#[test]
fn pool_accessor_returns_12032_unique_ids_with_valid_answers() {
    let pool = benchmark_qa::mmlupro::mmlupro_questions();
    assert_eq!(
        pool.len(),
        12_032,
        "the MMLU-Pro test pool is 12,032 questions"
    );
    let mut ids: std::collections::HashSet<&str> =
        std::collections::HashSet::with_capacity(pool.len());
    for q in pool {
        assert!(
            ids.insert(&q.question_id),
            "duplicate question id `{}`",
            q.question_id
        );
        assert!(
            (3..=10).contains(&q.options.len()),
            "{}: option count {} outside 3..=10",
            q.question_id,
            q.options.len()
        );
        for (i, option) in q.options.iter().enumerate() {
            assert!(
                !option.trim().is_empty(),
                "{}: option {i} is empty",
                q.question_id
            );
        }
        assert!(
            (q.answer_index as usize) < q.options.len(),
            "{}: answer_index {} outside 0..{}",
            q.question_id,
            q.answer_index,
            q.options.len()
        );
        assert_eq!(
            q.answer.as_bytes()[0],
            b'A' + q.answer_index,
            "{}: answer `{}` disagrees with answer_index {}",
            q.question_id,
            q.answer,
            q.answer_index
        );
    }
    assert_eq!(ids.len(), 12_032);
}

// =============================================================================
// Executor dispatch + result plumbing (mock endpoint, real pool question)
// =============================================================================

/// The happy path — and the dispatch proof: a `Category::MmluPro` session
/// runs the MMLU-Pro path (not the MMLU path, not an agent path) against the
/// endpoint. A correct answer saves a graded result and leaves the session
/// COMPLETED; the result carries the MMLU-Pro plumbing (`qa_graded =
/// Some(true)`, `qa_shots = Some(0)`, no seed/year/part; no MMLU fields),
/// the concise verdict; the session output streams the reply text itself
/// (the preview's product), but never the prompt.
#[tokio::test]
async fn mmlupro_zero_shot_correct_answer_completes_and_saves_a_graded_result() {
    let question = &benchmark_qa::mmlupro::mmlupro_questions()[0];
    let letter = (b'A' + question.answer_index) as char;
    let filler = "After careful consideration,";
    let (endpoint, mock) = spawn_mock(vec![MockReply::ok(&format!(
        "{filler} the answer is {letter}."
    ))])
    .await;
    let harness = harness(&endpoint).await;
    let sm = SessionManager::new();
    let session = mmlupro_session(&sm, &question.question_id, &question.category, 0);

    let final_session = run(&harness, &sm, session).await;

    assert_eq!(final_session.status, RunStatus::COMPLETED);
    assert_eq!(final_session.completed_exercises, 1);

    // The result file: real persister output, deserializable as AgentResult.
    let path = result_path(
        &harness.results_dir,
        &question.category,
        &question.question_id,
    );
    assert!(
        path.exists(),
        "result file must be saved at {}",
        path.display()
    );
    let raw = std::fs::read_to_string(&path).unwrap();
    let saved: AgentResult = serde_json::from_str(&raw).expect("parses");
    assert_eq!(saved.category, Category::MmluPro);
    assert_eq!(saved.exercise_name, question.question_id);
    assert_eq!(saved.language, question.category);
    assert!(saved.success, "the correct letter is a success");

    // Result-field plumbing: graded inline, the zero-shot mode recorded, no
    // runtime seed (the answer letters are frozen in the dataset), no AIME
    // fields.
    assert_eq!(saved.qa_graded, Some(true));
    assert_eq!(saved.qa_shots, Some(0));
    assert_eq!(saved.qa_seed, None);
    assert_eq!(saved.qa_year, None);
    assert_eq!(saved.qa_part, None);
    // MMLU keeps its own fields; MMLU-Pro results never carry them.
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

    // The verdict is the only MMLU-Pro content in the result or the output.
    assert_eq!(
        saved.output,
        format!("{}: correct ({})", question.question_id, letter)
    );
    let output = final_session.get_accumulated_output();
    assert!(output.contains("correct"), "verdict in session output");
    assert!(output.contains("0 shot"), "the run banner");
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
    // real question (the letter range is dynamic — 3..=10 options).
    let prompts = mock.prompts.lock().unwrap();
    assert_eq!(prompts.len(), 1, "one call per question");
    assert!(
        prompts[0].contains(question.question.as_str()),
        "the question text, verbatim"
    );
    for (i, option) in question.options.iter().enumerate() {
        assert!(
            prompts[0].contains(&format!("{}. {}", (b'A' + i as u8) as char, option)),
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
}

/// A graded-wrong answer is the measurement, not a failure: the result is
/// saved (success=false, graded) and the session stays COMPLETED.
#[tokio::test]
async fn mmlupro_zero_shot_graded_wrong_answer_completes_the_session() {
    let question = &benchmark_qa::mmlupro::mmlupro_questions()[0];
    // Any in-range letter other than the answer (3..=10 options ≥ 3).
    let wrong = if question.answer_index == 0 { 1 } else { 0 };
    let wrong_letter = (b'A' + wrong) as char;
    let (endpoint, _mock) =
        spawn_mock(vec![MockReply::ok(&format!("Answer: {wrong_letter}"))]).await;
    let harness = harness(&endpoint).await;
    let sm = SessionManager::new();
    let session = mmlupro_session(&sm, &question.question_id, &question.category, 0);

    let final_session = run(&harness, &sm, session).await;

    assert_eq!(final_session.status, RunStatus::COMPLETED);
    assert_eq!(final_session.completed_exercises, 1);

    let path = result_path(
        &harness.results_dir,
        &question.category,
        &question.question_id,
    );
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
            question.question_id,
            wrong_letter,
            (b'A' + question.answer_index) as char
        )
    );
}

/// An unparseable reply is graded wrong, not failed: the session completes
/// with a saved, graded-wrong result naming the expected letter.
#[tokio::test]
async fn mmlupro_zero_shot_unparseable_reply_is_graded_wrong() {
    let question = &benchmark_qa::mmlupro::mmlupro_questions()[0];
    let (endpoint, _mock) = spawn_mock(vec![MockReply::ok(
        "I cannot determine that from the information given.",
    )])
    .await;
    let harness = harness(&endpoint).await;
    let sm = SessionManager::new();
    let session = mmlupro_session(&sm, &question.question_id, &question.category, 0);

    let final_session = run(&harness, &sm, session).await;

    assert_eq!(final_session.status, RunStatus::COMPLETED);
    let path = result_path(
        &harness.results_dir,
        &question.category,
        &question.question_id,
    );
    let saved: AgentResult =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).expect("parses");
    assert!(!saved.success);
    assert_eq!(saved.qa_graded, Some(true), "graded, just unparseable");
    assert_eq!(
        saved.output,
        format!(
            "{}: unparseable reply, graded wrong (expected {})",
            question.question_id,
            (b'A' + question.answer_index) as char
        )
    );
}

/// The 5-shot mode end to end: the session's shots run parameter reaches the
/// prompt (the category's validation-split exemplars render into it — subject
/// header, verbatim CoT worked solutions) and the graded result records the
/// mode (`qa_shots = Some(5)`). A correct 5-shot answer completes the run.
#[tokio::test]
async fn mmlupro_five_shot_run_renders_exemplars_and_records_qa_shots() {
    let question = &benchmark_qa::mmlupro::mmlupro_questions()[0];
    let exemplars = benchmark_qa::mmlupro::exemplars_for(&question.category, 5);
    assert_eq!(exemplars.len(), 5);
    let letter = (b'A' + question.answer_index) as char;
    let (endpoint, mock) = spawn_mock(vec![MockReply::ok(&format!("Answer: {letter}"))]).await;
    let harness = harness(&endpoint).await;
    let sm = SessionManager::new();
    let session = mmlupro_session(&sm, &question.question_id, &question.category, 5);

    let final_session = run(&harness, &sm, session).await;

    assert_eq!(final_session.status, RunStatus::COMPLETED);

    // The shots parameter flowed through to the result.
    let path = result_path(
        &harness.results_dir,
        &question.category,
        &question.question_id,
    );
    let saved: AgentResult =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).expect("parses");
    assert!(saved.success);
    assert_eq!(saved.qa_graded, Some(true));
    assert_eq!(saved.qa_shots, Some(5), "the 5-shot mode is recorded");
    assert_eq!(saved.qa_seed, None, "still no runtime seed");

    // The run banner names the mode.
    let output = final_session.get_accumulated_output();
    assert!(output.contains("5 shot"), "the run banner: {output}");

    // The prompt the endpoint received: the 5-shot CoT shape — subject
    // header, the category's exemplars verbatim (question + CoT), the target
    // question, and the MMLU-family completion marker.
    let prompts = mock.prompts.lock().unwrap();
    assert_eq!(prompts.len(), 1, "one call per question");
    assert!(
        prompts[0].contains(&format!("(with answers) about {}.", question.category)),
        "the subject header names the category"
    );
    for ex in &exemplars {
        assert!(
            prompts[0].contains(ex.question.as_str()),
            "exemplar {} question in the prompt",
            ex.question_id
        );
        assert!(
            prompts[0].contains(ex.cot_content.as_str()),
            "exemplar {} CoT worked solution verbatim in the prompt",
            ex.question_id
        );
    }
    assert!(
        prompts[0].contains(question.question.as_str()),
        "the target question, verbatim"
    );
    assert!(
        prompts[0].trim_end().ends_with("Answer:"),
        "the MMLU-family completion marker"
    );
}

/// An unknown question id is a protocol failure of the queue, not of the
/// model: the session ends FAILED with the concrete error, the endpoint is
/// never called, and nothing is saved.
#[tokio::test]
async fn mmlupro_unknown_question_fails_without_calling_the_endpoint() {
    let (endpoint, mock) = spawn_mock(vec![MockReply::ok("Answer: A")]).await;
    let harness = harness(&endpoint).await;
    let sm = SessionManager::new();
    let session = mmlupro_session(&sm, "not_a_question-999", "math", 0);

    let final_session = run(&harness, &sm, session).await;

    assert_eq!(final_session.status, RunStatus::FAILED);
    let output = final_session.get_accumulated_output();
    assert!(
        output.contains("MMLU-Pro question not found in the dataset: not_a_question-999"),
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
        .join(Category::MmluPro.to_string());
    let saved_count = std::fs::read_dir(&category_dir)
        .map(|rd| rd.count())
        .unwrap_or(0);
    assert_eq!(saved_count, 0, "nothing is saved for an unknown question");
}

// =============================================================================
// Scheduler: the full pool, no sampling; the shots parameter recorded
// =============================================================================

/// `schedule_qa` with the MMLU-Pro category schedules the FULL embedded pool —
/// all 12,032 questions, one queue item each (no stratified sampling: the
/// answer letters are frozen in the dataset). MMLU-Pro has no runtime seed:
/// the scheduler's seed parameter is the frozen queue-format field; the
/// recorded value is a placeholder the MMLU-Pro executor ignores (the result
/// records `qa_seed = None`). Scheduling never calls the endpoint.
#[tokio::test]
async fn schedule_qa_schedules_the_full_mmlupro_pool_without_sampling() {
    let (endpoint, mock) = spawn_mock(vec![MockReply::ok("Answer: A")]).await;
    let results = tempfile::tempdir().expect("tempdir");
    let processor = queue_processor(&endpoint, results.path()).await;

    let items: Vec<benchmark_qa::QaItem> = benchmark_qa::mmlupro::mmlupro_questions()
        .iter()
        .map(|q| benchmark_qa::QaItem::Mmlupro(q.clone()))
        .collect();
    let scheduled = processor.schedule_qa(
        Category::MmluPro,
        items,
        MODEL.to_string(),
        0, // zero-shot
        0, // placeholder: MMLU-Pro has no runtime seed (see the test docs)
        false,
        None,
        None,
    );

    assert_eq!(
        scheduled.len(),
        12_032,
        "the full embedded pool: no stratified sampling"
    );
    assert!(
        scheduled.iter().all(|i| i.category == Category::MmluPro),
        "every item carries the MMLU-Pro category"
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
    assert_eq!(ids.len(), 12_032, "one item per distinct question id");
    assert!(
        scheduled
            .iter()
            .all(|i| benchmark_qa::mmlupro::mmlupro_questions()
                .iter()
                .any(|q| q.question_id == i.exercise && q.category == i.language)),
        "exercise = question id, language = question category"
    );
    assert_eq!(
        mock.calls.load(Ordering::SeqCst),
        0,
        "scheduling never calls the endpoint"
    );
}

/// The service-level wrapper: `schedule_mmlupro` records the `shots`
/// parameter (a required argument — the product default is the run form's
/// call, not the scheduler's) on every queue item, alongside the model and
/// the parallelism override, with the placeholder seed. Scheduling never
/// calls the endpoint.
#[tokio::test]
async fn schedule_mmlupro_records_the_shots_parameter_on_every_item() {
    let results = tempfile::tempdir().expect("tempdir");
    let service = mmlupro_test_service(results.path()).await;

    let items = service.schedule_mmlupro("m".to_string(), 5, false, Some(3), None, None);
    let pool = benchmark_qa::mmlupro::mmlupro_questions();

    assert_eq!(items.len(), pool.len(), "the full embedded pool");
    assert!(
        items.iter().all(|i| i.category == Category::MmluPro),
        "every item carries the MMLU-Pro category"
    );
    assert!(
        items.iter().all(|i| i.agent_name == "direct"),
        "QA runs bypass agents: every item is a direct run"
    );
    assert!(
        items.iter().all(|i| i.mmlu_shots == Some(5)),
        "the shots parameter is recorded on every item"
    );
    assert!(
        items.iter().all(|i| i.mmlu_seed == Some(0)),
        "the seed is the frozen-format placeholder on every item"
    );
    assert!(
        items
            .iter()
            .all(|i| i.model == "m" && i.mmlu_parallelism == Some(3)),
        "the model and the parallelism override land on every item"
    );
    let ids: std::collections::HashSet<&str> = items.iter().map(|i| i.exercise.as_str()).collect();
    assert_eq!(ids.len(), pool.len(), "one item per distinct question id");
}
