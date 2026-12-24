//! Hermetic tests for the GPQA web surface (Task 9): the `/gpqa` ranking
//! page and `/run/gpqa` form templates, and the service-level GPQA schedule.
//!
//! The MMLU surface's tests (`template_rendering.rs` for the templates,
//! `benchmark_service.rs` for the schedule, `mmlu_execution.rs` for the
//! execution path) are the pattern; this file is GPQA's and touches neither
//! of them. The MMLU ranking wire output stays frozen under
//! `tests/qa_ranking_golden.rs` and is not re-proven here.
//!
//! Scheduling never calls the endpoint: the service is constructed against an
//! unreachable port (the hermetic pattern from `benchmark_service.rs`), and
//! the tests only inspect the queue items it produces.

use benchmark_core::exercise_runner::ExerciseRunner;
use benchmark_types::config::Config;
use benchmark_types::util::result_directory;
use benchmark_types::Category;
use benchmark_web::routes::TemplateEngine;
use benchmark_web::services::benchmark_executor::{BenchmarkExecutor, ExecutorConfig};
use benchmark_web::services::{
    BenchmarkService, QueueConfig, QueueProcessor, ResultService, SessionManager,
};
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;

// =============================================================================
// Template rendering (the template_rendering.rs pattern)
// =============================================================================

fn engine() -> TemplateEngine {
    TemplateEngine::new().expect("template engine")
}

/// Collapse whitespace so a rendered sentence can be asserted verbatim
/// despite the template's line wrapping.
fn collapse(html: &str) -> String {
    html.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[test]
fn qa_ranking_template_compiles() {
    let engine = engine();
    let result = engine.tera.get_template("qa-ranking.tera");
    assert!(
        result.is_ok(),
        "qa-ranking template failed to load: {:?}",
        result.err()
    );
}

#[test]
fn qa_ranking_renders_with_minimal_context() {
    use serde_json::json;
    let mut ctx = tera::Context::new();
    ctx.insert("title", &"GPQA Accuracy Ranking");
    ctx.insert("models", &json!([]));
    ctx.insert("min_questions", &100usize);
    ctx.insert("ranked_count", &0usize);
    ctx.insert("insufficient_count", &0usize);
    ctx.insert(
        "pool_domains",
        &json!([
            {"domain": "Biology", "questions": 19},
            {"domain": "Chemistry", "questions": 93},
            {"domain": "Physics", "questions": 86}
        ]),
    );
    let rendered = engine().tera.render("qa-ranking.tera", &ctx);
    assert!(
        rendered.is_ok(),
        "qa-ranking template failed to render: {:?}",
        rendered.err()
    );
    assert!(
        rendered.unwrap().contains("No GPQA results yet"),
        "the empty state must be visible"
    );
}

/// The `/gpqa` page must carry, per model: accuracy + Wilson 95% CI and the
/// per-domain breakdown; and the two provenance notes: the contamination
/// vintage footnote and the frozen build-time shuffle constant. The MMLU
/// template tests are the pattern; GPQA adds the domain rows and the notes.
#[test]
fn qa_ranking_renders_ranking_domains_and_provenance() {
    use serde_json::json;
    let mut ctx = tera::Context::new();
    ctx.insert("title", &"GPQA Accuracy Ranking");
    ctx.insert(
        "models",
        &json!([
            {
                "model": "good", "questions": 120, "correct": 96, "accuracy": 0.8,
                "ci_lower": 0.7249, "ci_upper": 0.8521, "eligible": true, "rank": 1,
                "domains": [
                    {"domain": "Biology", "questions": 19, "correct": 15, "accuracy": 0.7895},
                    {"domain": "Chemistry", "questions": 93, "correct": 75, "accuracy": 0.8065},
                    {"domain": "Physics", "questions": 8, "correct": 6, "accuracy": 0.75}
                ]
            },
            {
                // Below the floor: numbers shown, no rank, insufficient badge.
                "model": "tiny", "questions": 50, "correct": 50, "accuracy": 1.0,
                "ci_lower": 0.9286, "ci_upper": 1.0, "eligible": false, "rank": null,
                "domains": [
                    {"domain": "Physics", "questions": 50, "correct": 50, "accuracy": 1.0}
                ]
            }
        ]),
    );
    ctx.insert("min_questions", &100usize);
    ctx.insert("ranked_count", &1usize);
    ctx.insert("insufficient_count", &1usize);
    ctx.insert(
        "pool_domains",
        &json!([
            {"domain": "Biology", "questions": 19},
            {"domain": "Chemistry", "questions": 93},
            {"domain": "Physics", "questions": 86}
        ]),
    );
    let rendered = engine().tera.render("qa-ranking.tera", &ctx);
    assert!(
        rendered.is_ok(),
        "qa-ranking template failed to render: {:?}",
        rendered.err()
    );
    let html = rendered.unwrap();
    let collapsed = collapse(&html);

    // (a) accuracy + Wilson 95% CI, as /mmlu does.
    assert_eq!(
        html.matches(r#"class="insufficient-badge""#).count(),
        1,
        "only the below-floor model is badged"
    );
    assert!(html.contains("insufficient data"));
    assert!(html.contains("80%"), "accuracy must be shown");
    assert!(html.contains("72.5%"), "CI lower bound must be shown");

    // (b) per-domain breakdown: the model's rows and the pool composition.
    assert!(html.contains("Biology") && html.contains("Chemistry") && html.contains("Physics"));
    assert!(
        collapsed.contains("Biology 19 / Chemistry 93 / Physics 86"),
        "the pool composition must render from the supplied context: {collapsed}"
    );

    // (c) contamination-vintage footnote — verbatim.
    assert!(
        collapsed.contains(
            "GPQA Diamond dataset vintage November 2023: models trained on corpora \
             after that date may have seen these questions; scores may reflect contamination."
        ),
        "the contamination footnote must render verbatim"
    );

    // (d) the recorded shuffle constant — verbatim text + the lock pointer.
    assert!(
        html.contains("20261221"),
        "the shuffle constant must render"
    );
    assert!(html.contains("qa.lock.yaml"), "the lock must be named");
    assert!(
        collapsed.contains(
            "choice order of every question was shuffled once at build time with a \
             documented constant seed"
        ),
        "the frozen-shuffle note must render"
    );

    // The nav integration must be present in the layout the page extends.
    assert!(html.contains(r#"href="/gpqa""#));
}

#[test]
fn run_gpqa_template_compiles() {
    let engine = engine();
    let result = engine.tera.get_template("run-gpqa.tera");
    assert!(
        result.is_ok(),
        "run-gpqa template failed to load: {:?}",
        result.err()
    );
}

/// The GPQA run form must offer the direct-run choices — model, optional
/// batch size `n`, optional parallelism, retry — and nothing else: no shots
/// (zero-shot CoT always), no seed (the shuffle is frozen at build time), no
/// agent. It DOES carry the issue-#44 thinking-level selector, whose Default
/// ("") option is the selection — no level is pre-selected.
#[test]
fn run_gpqa_renders_the_direct_run_form() {
    let mut ctx = tera::Context::new();
    ctx.insert("title", &"Run GPQA Benchmark");
    ctx.insert("models", &vec!["model1".to_string(), "model2".to_string()]);
    // Synthetic pool size: the template must read it from the context, not
    // hardcode the real 198.
    ctx.insert("question_pool_size", &999usize);

    let result = engine().tera.render("run-gpqa.tera", &ctx);
    assert!(
        result.is_ok(),
        "run-gpqa template failed to render: {:?}",
        result.err()
    );

    let html = result.unwrap();
    assert!(html.contains("Start GPQA Benchmark"), "the submit button");
    assert!(html.contains(r#"name="model""#), "the model selector");
    assert!(
        html.contains("model1") && html.contains("model2"),
        "the model list"
    );
    assert!(
        html.contains("999 questions"),
        "the pool description uses the supplied question pool size"
    );
    assert!(
        !html.contains("198"),
        "no hardcoded pool count in the template"
    );
    // No shots, no seed: the GPQA form has exactly these fields — plus the
    // optional batch size.
    assert!(
        html.contains(r#"name="n""#),
        "the optional batch-size field on the GPQA form"
    );
    assert!(
        !html.contains(r#"name="shots""#),
        "no shots field on the GPQA form"
    );
    assert!(
        !html.contains(r#"name="seed""#),
        "no seed field on the GPQA form"
    );
    assert!(
        html.contains(r#"name="parallelism""#),
        "the optional per-run parallelism field"
    );
    assert!(html.contains(r#"name="retry""#), "the retry checkbox");
    assert!(
        html.contains("/api/gpqa/queue/schedule"),
        "the form posts to the scheduling endpoint"
    );
    // The direct-run form has no agent selector; it DOES carry the
    // issue-#44 thinking-level selector. The Default ("") option is the
    // selection and NO level is pre-selected (the agent forms' medium default
    // does NOT carry over): an unselected run sends no thinking_level, and
    // its request body stays byte-identical to a run from before the field
    // existed.
    assert!(
        !html.contains(r#"name="agent""#),
        "no agent selector on the GPQA form"
    );
    assert!(
        html.contains(r#"name="thinking_level""#),
        "the issue-#44 thinking-level selector on the GPQA form"
    );
    assert!(
        html.contains(r#"<option value="">Default (model/endpoint default)</option>"#),
        "the Default option must exist and be the selection"
    );
    for level in ["off", "minimal", "low", "medium", "high", "xhigh"] {
        assert!(
            html.contains(&format!(r#"<option value="{level}">"#)),
            "the {level} option must be offered on the GPQA form"
        );
    }
    assert!(
        !html.contains(r#"<option value="medium" selected>"#),
        "no level is pre-selected — the default stays \"\""
    );
    assert!(
        html.contains("params.append('thinking_level', thinkingLevel)"),
        "the JS appends thinking_level only when set"
    );
    // The nav integration must be present in the layout the page extends.
    assert!(
        html.contains(r#"href="/run/gpqa""#),
        "nav links to the GPQA run form"
    );
}

// =============================================================================
// Schedule (the benchmark_service.rs hermetic pattern)
// =============================================================================

/// A BenchmarkService wired against an unreachable endpoint: scheduling never
/// calls the endpoint, and nothing here executes a run.
async fn gpqa_test_service(results_dir: &Path) -> BenchmarkService {
    let dir = tempfile::tempdir().expect("tempdir");
    let config_path = dir.path().join("config.yaml");
    fs::write(
        &config_path,
        "inference_endpoint: \"http://127.0.0.1:9/v1\"\n",
    )
    .unwrap();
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

/// A saved GPQA result under the `direct` agent namespace — the way the
/// executor writes it: `{results_dir}/direct-{model}/gpqa/`.
fn write_gpqa_result(results_dir: &Path, model: &str, domain: &str, exercise: &str, success: bool) {
    let dir = results_dir
        .join(result_directory("direct", model))
        .join("gpqa");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join(format!("result_direct_{domain}_{exercise}.json")),
        format!(
            r#"{{"success": {}, "category": "gpqa", "language": "{}", "exerciseName": "{}"}}"#,
            success, domain, exercise
        ),
    )
    .unwrap();
}

/// `schedule_gpqa` queues the FULL embedded pool — one direct item per
/// question, `category = gpqa`, `language = question domain`, `exercise =
/// question id`, zero-shot recorded, no runtime seed semantics — and threads
/// the per-run parallelism override onto every item.
#[tokio::test]
async fn schedule_gpqa_schedules_the_full_pool_with_namespace_fields() {
    let results = tempfile::tempdir().expect("tempdir");
    let service = gpqa_test_service(results.path()).await;

    let items = service.schedule_gpqa("m".to_string(), false, Some(4), None, None);
    let pool = benchmark_qa::gpqa::gpqa_questions();

    assert_eq!(items.len(), pool.len(), "the full embedded pool");
    assert_eq!(pool.len(), 198, "the embedded GPQA Diamond pool is 198");
    assert!(
        items.iter().all(|i| i.category == Category::Gpqa),
        "every item carries the GPQA category"
    );
    assert!(
        items.iter().all(|i| i.agent_name == "direct"),
        "QA runs bypass agents: every item is a direct run"
    );
    assert!(
        items.iter().all(|i| i.mmlu_shots == Some(0)),
        "zero-shot recorded on every item"
    );
    assert!(
        items
            .iter()
            .all(|i| i.model == "m" && i.mmlu_parallelism == Some(4)),
        "the model and the parallelism override land on every item"
    );
    let ids: HashSet<&str> = items.iter().map(|i| i.exercise.as_str()).collect();
    assert_eq!(ids.len(), pool.len(), "one item per distinct question id");
    assert!(
        items.iter().all(|i| pool
            .iter()
            .any(|q| q.id == i.exercise && q.domain == i.language)),
        "exercise = question id, language = question domain"
    );
}

/// The skip rule works through the GPQA namespace: a completed GPQA result
/// under `direct-{model}/gpqa/` makes the scheduler skip that question
/// (197 items), and `retry` re-queues it (198). A GRADED-WRONG result
/// (`success: false`) is skipped the same way — in QA categories a saved
/// result file means the question was answered (a transport/infra failure
/// saves nothing), and a wrong answer still counts in the ranking — and
/// `retry` re-queues it too. This is the schedule-side
/// proof that the `results/direct-{model}/gpqa/` namespace is the one the
/// queue reads — the executor-side proof is `gpqa_execution.rs`.
///
/// Each case gets a fresh service: `schedule_qa`'s already-in-queue check is
/// shared across models (a pending item suppresses the same question for any
/// model), which is pre-existing category-generic behaviour this test does
/// not touch.
#[tokio::test]
async fn schedule_gpqa_skips_completed_questions_unless_retry() {
    let pool = benchmark_qa::gpqa::gpqa_questions();
    let q = &pool[0];

    // A completed GPQA result under the model's namespace is skipped.
    let results = tempfile::tempdir().expect("tempdir");
    let service = gpqa_test_service(results.path()).await;
    write_gpqa_result(results.path(), "m", &q.domain, &q.id, true);
    let skipped = service.schedule_gpqa("m".to_string(), false, None, None, None);
    assert_eq!(
        skipped.len(),
        pool.len() - 1,
        "the completed question is skipped, the rest are queued"
    );
    assert!(
        !skipped.iter().any(|i| i.exercise == q.id),
        "the completed question is not queued"
    );

    // A fresh model (nothing completed, nothing queued) gets the full pool.
    let results = tempfile::tempdir().expect("tempdir");
    let service = gpqa_test_service(results.path()).await;
    let fresh = service.schedule_gpqa("fresh".to_string(), false, None, None, None);
    assert_eq!(
        fresh.len(),
        pool.len(),
        "a fresh model queues the full pool"
    );

    // Retry re-queues the completed question too.
    let results = tempfile::tempdir().expect("tempdir");
    let service = gpqa_test_service(results.path()).await;
    write_gpqa_result(results.path(), "m", &q.domain, &q.id, true);
    let retried = service.schedule_gpqa("m".to_string(), true, None, None, None);
    assert_eq!(
        retried.len(),
        pool.len(),
        "retry re-queues the completed question too"
    );

    // A graded-WRONG result (success = false) is skipped just the same:
    // in QA categories a saved result file means the question was answered
    // (a transport/infra failure saves no file), and a wrong answer is a
    // valid measurement that still counts in the ranking.
    let results = tempfile::tempdir().expect("tempdir");
    let service = gpqa_test_service(results.path()).await;
    write_gpqa_result(results.path(), "m", &q.domain, &q.id, false);
    let skipped = service.schedule_gpqa("m".to_string(), false, None, None, None);
    assert_eq!(
        skipped.len(),
        pool.len() - 1,
        "the graded-wrong question is skipped without retry"
    );
    assert!(
        !skipped.iter().any(|i| i.exercise == q.id),
        "the graded-wrong question is not queued"
    );

    // ... and retry re-queues it.
    let results = tempfile::tempdir().expect("tempdir");
    let service = gpqa_test_service(results.path()).await;
    write_gpqa_result(results.path(), "m", &q.domain, &q.id, false);
    let retried = service.schedule_gpqa("m".to_string(), true, None, None, None);
    assert_eq!(
        retried.len(),
        pool.len(),
        "retry re-queues the graded-wrong question too"
    );
}
