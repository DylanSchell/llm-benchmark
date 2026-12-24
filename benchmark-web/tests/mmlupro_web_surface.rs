//! Hermetic tests for the MMLU-Pro web surface (Task 11): the `/mmlupro`
//! ranking page and `/run/mmlupro` form templates, the service-level
//! MMLU-Pro schedule, and the ranking extraction's per-category grouping.
//!
//! The GPQA surface's tests (`tests/qa_web_surface.rs`) are the pattern; this
//! file is MMLU-Pro's and touches neither the GPQA tests nor the frozen MMLU
//! wire gate (`tests/qa_ranking_golden.rs` + `tests/fixtures/
//! mmlu_ranking_golden.json`, which stay byte-identical and are not
//! re-proven here).
//!
//! Scheduling never calls the endpoint: the service is constructed against an
//! unreachable port (the hermetic pattern from `qa_web_surface.rs`), and the
//! tests only inspect the queue items it produces.

use benchmark_core::exercise_runner::ExerciseRunner;
use benchmark_types::agent::AgentResult;
use benchmark_types::config::Config;
use benchmark_types::util::result_directory;
use benchmark_types::Category;
use benchmark_web::routes::mmlupro::MmluProRankingResponse;
use benchmark_web::routes::TemplateEngine;
use benchmark_web::services::benchmark_executor::{BenchmarkExecutor, ExecutorConfig};
use benchmark_web::services::result_service::qa::{self, QaGroupStats, QaModelRanking, QaRanking};
use benchmark_web::services::{
    BenchmarkService, QueueConfig, QueueProcessor, ResultService, SessionManager,
};
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;

// =============================================================================
// Template rendering (the qa_web_surface.rs pattern)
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
fn mmlupro_ranking_template_compiles() {
    let engine = engine();
    let result = engine.tera.get_template("mmlupro-ranking.tera");
    assert!(
        result.is_ok(),
        "mmlupro-ranking template failed to load: {:?}",
        result.err()
    );
}

#[test]
fn mmlupro_ranking_renders_with_minimal_context() {
    use serde_json::json;
    let mut ctx = tera::Context::new();
    ctx.insert("title", &"MMLU-Pro Accuracy Ranking");
    ctx.insert("models", &json!([]));
    ctx.insert("min_questions", &100usize);
    ctx.insert("ranked_count", &0usize);
    ctx.insert("insufficient_count", &0usize);
    ctx.insert("pool_categories", &json!([]));
    ctx.insert("pool_sources", &json!([]));
    ctx.insert("pool_total", &12_032usize);
    let rendered = engine().tera.render("mmlupro-ranking.tera", &ctx);
    assert!(
        rendered.is_ok(),
        "mmlupro-ranking template failed to render: {:?}",
        rendered.err()
    );
    assert!(
        rendered.unwrap().contains("No MMLU-Pro results yet"),
        "the empty state must be visible"
    );
}

/// The `/mmlupro` page must carry, per model: accuracy + Wilson 95% CI and
/// the per-category breakdown (accuracy + CI each); the pool composition;
/// the per-source attribution counts; the license note; and the binding
/// stemez caveat (the lock's binding sentence + the spec's provenance —
/// stemEZ.com, All-Rights-Reserved, 33.93%, Engineering ~93% — none
/// softened). The GPQA page's tests are the pattern; MMLU-Pro adds the
/// category rows, the source table and the caveat.
#[test]
fn mmlupro_ranking_renders_ranking_categories_and_provenance() {
    use serde_json::json;
    let mut ctx = tera::Context::new();
    ctx.insert("title", &"MMLU-Pro Accuracy Ranking");
    ctx.insert(
        "models",
        &json!([
            {
                "model": "good", "questions": 120, "correct": 96, "accuracy": 0.8,
                "ci_lower": 0.7249, "ci_upper": 0.8521, "eligible": true, "rank": 1,
                "categories": [
                    {"category": "engineering", "questions": 20, "correct": 15, "accuracy": 0.75,
                     "ci_lower": 0.5375, "ci_upper": 0.8825},
                    {"category": "math", "questions": 60, "correct": 48, "accuracy": 0.8,
                     "ci_lower": 0.6864, "ci_upper": 0.8758},
                    {"category": "physics", "questions": 40, "correct": 33, "accuracy": 0.825,
                     "ci_lower": 0.6714, "ci_upper": 0.9135}
                ]
            },
            {
                // Below the floor: numbers shown, no rank, insufficient badge.
                "model": "tiny", "questions": 50, "correct": 50, "accuracy": 1.0,
                "ci_lower": 0.9286, "ci_upper": 1.0, "eligible": false, "rank": null,
                "categories": [
                    {"category": "math", "questions": 50, "correct": 50, "accuracy": 1.0,
                     "ci_lower": 0.9286, "ci_upper": 1.0}
                ]
            }
        ]),
    );
    ctx.insert("min_questions", &100usize);
    ctx.insert("ranked_count", &1usize);
    ctx.insert("insufficient_count", &1usize);
    ctx.insert(
        "pool_categories",
        &json!([
            {"category": "math", "questions": 1351},
            {"category": "physics", "questions": 1299}
        ]),
    );
    ctx.insert(
        "pool_sources",
        &json!([
            {"source": "ori_mmlu", "questions": 6810, "share": 6810.0 / 12032.0},
            {"source": "scibench", "questions": 541, "share": 541.0 / 12032.0},
            {"source": "stemez", "questions": 4083, "share": 4083.0 / 12032.0},
            {"source": "theoremQA", "questions": 598, "share": 598.0 / 12032.0}
        ]),
    );
    ctx.insert("pool_total", &12_032usize);
    let rendered = engine().tera.render("mmlupro-ranking.tera", &ctx);
    assert!(
        rendered.is_ok(),
        "mmlupro-ranking template failed to render: {:?}",
        rendered.err()
    );
    let html = rendered.unwrap();
    let collapsed = collapse(&html);

    // (a) accuracy + Wilson 95% CI, as /gpqa does.
    assert_eq!(
        html.matches(r#"class="insufficient-badge""#).count(),
        1,
        "only the below-floor model is badged"
    );
    assert!(html.contains("insufficient data"));
    assert!(html.contains("80%"), "accuracy must be shown");
    assert!(html.contains("72.5%"), "CI lower bound must be shown");

    // (b) per-category breakdown: the model's rows carry accuracy + CI each.
    assert!(html.contains("Category breakdown (3)"));
    assert!(html.contains("engineering") && html.contains("math") && html.contains("physics"));
    assert!(
        html.contains("75%") && html.contains("53.8%"),
        "engineering row accuracy + CI"
    );
    assert!(
        collapsed.contains("math 1351 / physics 1299"),
        "the pool composition must render from the supplied context: {collapsed}"
    );

    // (c) the per-source attribution counts, rendered from the context: each
    // row's name / count / share (the share computed from the supplied
    // fraction: 6810/12032 -> 56.6%, 4083/12032 -> 33.93%, 598/12032 ->
    // 4.97%, 541/12032 -> 4.5%).
    assert!(
        collapsed.contains(
            r#"<td style="font-weight: 500;">ori_mmlu</td> <td style="text-align: right;">6810</td> <td style="text-align: right;">56.6%</td>"#
        ),
        "the ori_mmlu row: {collapsed}"
    );
    assert!(
        collapsed.contains(
            r#"<td style="font-weight: 500;">stemez</td> <td style="text-align: right;">4083</td> <td style="text-align: right;">33.93%</td>"#
        ),
        "the stemez row: {collapsed}"
    );
    assert!(
        collapsed.contains(
            r#"<td style="font-weight: 500;">theoremQA</td> <td style="text-align: right;">598</td> <td style="text-align: right;">4.97%</td>"#
        ),
        "the theoremQA row: {collapsed}"
    );
    assert!(
        collapsed.contains(
            r#"<td style="font-weight: 500;">scibench</td> <td style="text-align: right;">541</td> <td style="text-align: right;">4.5%</td>"#
        ),
        "the scibench row: {collapsed}"
    );

    // (d) the license note: MIT per the HF card, the upstream Apache-2.0
    // channel inconsistency — verbatim from the lock's attribution.
    assert!(
        collapsed.contains("MMLU-Pro (c) TIGER-Lab."),
        "the copyright line"
    );
    assert!(
        collapsed.contains(
            "Data license MIT per the HF dataset card (the pinned distribution channel)."
        ),
        "the MIT card claim: {collapsed}"
    );
    assert!(
        collapsed.contains("the upstream GitHub repo (TIGER-AI-Lab/MMLU-Pro, code and data) is"),
        "the upstream repo phrase: {collapsed}"
    );
    assert!(
        collapsed.contains("Apache-2.0")
            && collapsed.contains("a channel inconsistency, recorded not resolved"),
        "the Apache-2.0 channel inconsistency: {collapsed}"
    );

    // (e) the stemez caveat — the lock's BINDING sentence, verbatim.
    assert!(
        collapsed.contains("stemez caveat (binding for the ranking page):"),
        "the caveat heading must render"
    );
    assert!(
        collapsed.contains(
            "the stemez bucket (4083 test questions) originates from the STEMZ collection \
             and its provenance must be surfaced distinctly from the MIT card claim."
        ),
        "the lock's binding sentence must render verbatim: {collapsed}"
    );

    // (f) the spec's provenance synthesis — none of the figures softened
    // (the recorded text uses straight quotes, as does this page's).
    assert!(
        collapsed.contains(
            "stemEZ.com, a commercial subscription site whose footer asserts \"All Rights Reserved\""
        ),
        "the stemEZ.com All-Rights-Reserved provenance: {collapsed}"
    );
    assert!(
        collapsed.contains("33.93%"),
        "the stemez pool share must not be softened: {collapsed}"
    );
    assert!(
        collapsed.contains("Engineering category is ~93% stemez"),
        "the Engineering share must not be softened: {collapsed}"
    );
    assert!(
        collapsed.contains("\"Open-Licensed\""),
        "the paper's uncited claim must be quoted as recorded: {collapsed}"
    );
    assert!(
        collapsed.contains("qa.lock.yaml") && collapsed.contains("docs/specs/qa-benchmarks.md"),
        "both caveat sources must be cited: {collapsed}"
    );

    // The nav integration must be present in the layout the page extends.
    assert!(html.contains(r#"href="/mmlupro""#));
}

#[test]
fn run_mmlupro_template_compiles() {
    let engine = engine();
    let result = engine.tera.get_template("run-mmlupro.tera");
    assert!(
        result.is_ok(),
        "run-mmlupro template failed to load: {:?}",
        result.err()
    );
}

/// The MMLU-Pro run form mirrors the GPQA direct-run form (model, optional
/// batch size `sample_n`, optional parallelism, retry — no seed, no agent)
/// and adds the shots selector: 0-shot / 5-shot with
/// 5-SHOT PRE-SELECTED (the operator decision). It also carries the
/// issue-#44 thinking-level selector, whose Default ("") option is the
/// selection — no thinking level is pre-selected.
#[test]
fn run_mmlupro_renders_the_run_form_with_shots_selector_defaulting_to_five() {
    let mut ctx = tera::Context::new();
    ctx.insert("title", &"Run MMLU-Pro Benchmark");
    ctx.insert("models", &vec!["model1".to_string(), "model2".to_string()]);
    // Synthetic pool size: the template must read it from the context, not
    // hardcode the real 12,032.
    ctx.insert("question_pool_size", &999usize);

    let result = engine().tera.render("run-mmlupro.tera", &ctx);
    assert!(
        result.is_ok(),
        "run-mmlupro template failed to render: {:?}",
        result.err()
    );

    let html = result.unwrap();
    assert!(
        html.contains("Start MMLU-Pro Benchmark"),
        "the submit button"
    );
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
        !html.contains("12032") && !html.contains("12,032"),
        "no hardcoded pool count in the template"
    );

    // The shots selector: both modes offered, 5-SHOT PRE-SELECTED.
    assert!(html.contains(r#"name="shots""#), "the shots selector");
    assert!(
        html.contains(r#"<option value="5" selected>"#),
        "5-shot must be the pre-selected option (the operator decision)"
    );
    assert!(
        html.contains(r#"<option value="0">"#),
        "the 0-shot option must be offered"
    );

    // No seed: the form's fields are exactly model/shots/sample_n/
    // parallelism/retry.
    assert!(
        html.contains(r#"name="sample_n""#),
        "the optional batch-size field on the MMLU-Pro form"
    );
    assert!(
        !html.contains(r#"name="seed""#),
        "no seed field on the MMLU-Pro form"
    );
    assert!(
        html.contains(r#"name="parallelism""#),
        "the optional per-run parallelism field"
    );
    assert!(html.contains(r#"name="retry""#), "the retry checkbox");
    assert!(
        html.contains("/api/mmlupro/queue/schedule"),
        "the form posts to the scheduling endpoint"
    );
    // The direct-run form has no agent selector; it DOES carry the
    // issue-#44 thinking-level selector. The Default ("") option is the
    // selection and NO thinking level is pre-selected (the agent forms'
    // medium default does NOT carry over): an unselected run sends no
    // thinking_level, and its request body stays byte-identical to a run
    // from before the field existed.
    assert!(
        !html.contains(r#"name="agent""#),
        "no agent selector on the MMLU-Pro form"
    );
    assert!(
        html.contains(r#"name="thinking_level""#),
        "the issue-#44 thinking-level selector on the MMLU-Pro form"
    );
    assert!(
        html.contains(r#"<option value="">Default (model/endpoint default)</option>"#),
        "the Default option must exist and be the selection"
    );
    for level in ["off", "minimal", "low", "medium", "high", "xhigh"] {
        assert!(
            html.contains(&format!(r#"<option value="{level}">"#)),
            "the {level} option must be offered on the MMLU-Pro form"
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
        html.contains(r#"href="/run/mmlupro""#),
        "nav links to the MMLU-Pro run form"
    );
}

// =============================================================================
// Schedule (the qa_web_surface.rs hermetic pattern)
// =============================================================================

/// A BenchmarkService wired against an unreachable endpoint: scheduling never
/// calls the endpoint, and nothing here executes a run.
async fn mmlupro_test_service(results_dir: &Path) -> BenchmarkService {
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

/// `schedule_mmlupro` queues the FULL embedded pool — one direct item per
/// question, `category = mmlupro`, `language = question category`,
/// `exercise = question id`, the shots mode recorded on every item (the
/// operator default 5), the placeholder seed, and the per-run parallelism
/// override threaded onto every item.
#[tokio::test]
async fn schedule_mmlupro_schedules_the_full_pool_with_namespace_fields() {
    let results = tempfile::tempdir().expect("tempdir");
    let service = mmlupro_test_service(results.path()).await;

    let items = service.schedule_mmlupro("m".to_string(), 5, false, Some(4), None, None);
    let pool = benchmark_qa::mmlupro::mmlupro_questions();

    assert_eq!(items.len(), pool.len(), "the full embedded pool");
    assert_eq!(
        pool.len(),
        12_032,
        "the embedded MMLU-Pro test pool is 12,032"
    );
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
        "the shots mode (5, the form default) is recorded on every item"
    );
    assert!(
        items.iter().all(|i| i.mmlu_seed == Some(0)),
        "the seed is the frozen-format placeholder on every item"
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
            .any(|q| q.question_id == i.exercise && q.category == i.language)),
        "exercise = question id, language = question category"
    );
}

/// `sample_n = Some(n)` schedules a stratified SUBSET instead of the full
/// pool — the CP3 validation enabler: exactly `n` queue items, every one a
/// real pool question (exercise = question id, language = question category),
/// the MMLU-Pro direct-run namespace fields intact, and (n above the group
/// count) the subset spans all 14 categories — the sampler's floor-of-1-per-
/// group guarantee. The draw goes through benchmark-qa's stratified sampler
/// at a fixed seed, so the same `sample_n` always draws the same subset —
/// checked here against a second, independent service (schedule_qa skips
/// already-queued questions, so determinism needs a fresh queue).
#[tokio::test]
async fn schedule_mmlupro_sample_n_schedules_a_stratified_subset() {
    let results_a = tempfile::tempdir().expect("tempdir");
    let results_b = tempfile::tempdir().expect("tempdir");
    let service = mmlupro_test_service(results_a.path()).await;
    let other = mmlupro_test_service(results_b.path()).await;

    let items = service.schedule_mmlupro("m".to_string(), 5, false, None, Some(50), None);
    let pool = benchmark_qa::mmlupro::mmlupro_questions();

    assert_eq!(items.len(), 50, "sample_n = 50 draws exactly 50 questions");
    assert!(
        items.iter().all(|i| i.category == Category::MmluPro),
        "every item carries the MMLU-Pro category"
    );
    assert!(
        items.iter().all(|i| i.agent_name == "direct"),
        "the subset keeps the direct-run namespace"
    );
    assert!(
        items
            .iter()
            .all(|i| i.mmlu_shots == Some(5) && i.mmlu_seed == Some(0)),
        "the shots mode and the placeholder seed land on every subset item"
    );
    assert!(
        items.iter().all(|i| pool
            .iter()
            .any(|q| q.question_id == i.exercise && q.category == i.language)),
        "every subset item is a real pool question"
    );
    let categories: HashSet<&str> = items.iter().map(|i| i.language.as_str()).collect();
    assert_eq!(
        categories.len(),
        14,
        "n = 50 spans all 14 categories (floor of 1 per group)"
    );

    // Determinism: an independent service draws the same subset, in order.
    let again = other.schedule_mmlupro("m".to_string(), 5, false, None, Some(50), None);
    let ids: Vec<(&str, &str)> = items
        .iter()
        .map(|i| (i.exercise.as_str(), i.language.as_str()))
        .collect();
    let ids_again: Vec<(&str, &str)> = again
        .iter()
        .map(|i| (i.exercise.as_str(), i.language.as_str()))
        .collect();
    assert_eq!(
        ids, ids_again,
        "the same sample_n draws the same subset, in order"
    );
}

/// `sample_n` above the pool size clamps to the FULL pool — the sampler's
/// existing contract (`n` is clamped to `questions.len()`), surfaced through
/// the scheduler: every question queued exactly once.
#[tokio::test]
async fn schedule_mmlupro_sample_n_above_the_pool_clamps_to_the_full_pool() {
    let results = tempfile::tempdir().expect("tempdir");
    let service = mmlupro_test_service(results.path()).await;

    let items = service.schedule_mmlupro("m".to_string(), 5, false, None, Some(20_000), None);
    assert_eq!(
        items.len(),
        12_032,
        "n above the pool clamps to the pool size"
    );
    let ids: HashSet<&str> = items.iter().map(|i| i.exercise.as_str()).collect();
    assert_eq!(ids.len(), 12_032, "one item per distinct question id");
}

// =============================================================================
// Ranking extraction: the generic qa_ranking over Category::MmluPro groups by
// the question's category (the result's `language`), with the eligibility
// floor, the qa_graded exclusion and the category isolation.
// =============================================================================

/// One MMLU-Pro question run, persisted the way the executor writes it
/// (`{agent}-{model}/mmlupro/`).
fn mmlupro_run(
    model: &str,
    category: &str,
    question: &str,
    success: bool,
    qa_graded: Option<bool>,
) -> AgentResult {
    AgentResult::builder()
        .category(Category::MmluPro)
        .exercise_name(question.to_string())
        .language(category.to_string())
        .success(success)
        .duration_ms(1_000)
        .model(model.to_string())
        .qa_graded(qa_graded)
        .qa_shots(Some(5))
        .build()
}

/// Write MMLU-Pro runs into a fresh results dir and return a loaded service.
fn mmlupro_fixture(runs: &[AgentResult]) -> (ResultService, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    for r in runs {
        let run_dir = dir
            .path()
            .join(result_directory("direct", &r.model))
            .join("mmlupro");
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            run_dir.join(format!(
                "result_direct_{}_{}.json",
                r.language, r.exercise_name
            )),
            serde_json::to_string(r).unwrap(),
        )
        .unwrap();
    }
    let service = ResultService::empty(dir.path().to_path_buf());
    service.load_all_results();
    (service, dir)
}

/// The MMLU-Pro ranking groups by the question's category (the result's
/// `language`), applies the same eligibility floor and ranking rules as the
/// other QA categories, and excludes results explicitly marked ungraded via
/// `qa_graded`. A GPQA result for the same model must not leak in.
#[test]
fn mmlupro_ranking_groups_by_category_and_applies_the_qa_rules() {
    let mut runs: Vec<AgentResult> = Vec::new();
    // "strong": 120 MMLU-Pro questions — math 60 (40 correct), physics 40
    // (30 correct), engineering 20 (15 correct) — 85/120 overall.
    for i in 0..60 {
        runs.push(mmlupro_run(
            "strong",
            "math",
            &format!("math-{i:04}"),
            i < 40,
            Some(true),
        ));
    }
    for i in 0..40 {
        runs.push(mmlupro_run(
            "strong",
            "physics",
            &format!("physics-{i:04}"),
            i < 30,
            Some(true),
        ));
    }
    for i in 0..20 {
        runs.push(mmlupro_run(
            "strong",
            "engineering",
            &format!("engineering-{i:04}"),
            i < 15,
            Some(true),
        ));
    }
    // A result explicitly marked ungraded carries no verdict — excluded even
    // when it says success.
    runs.push(mmlupro_run(
        "strong",
        "math",
        "math-9999",
        true,
        Some(false),
    ));
    // A GPQA result for the same model: a different category namespace, it
    // must not enter the MMLU-Pro ranking.
    runs.push(
        AgentResult::builder()
            .category(Category::Gpqa)
            .exercise_name("organic_chemistry-001".to_string())
            .language("Biology".to_string())
            .success(true)
            .duration_ms(1_000)
            .model("strong".to_string())
            .qa_graded(Some(true))
            .build(),
    );
    // "weak": 120 questions, exactly 36 correct -> ranked below strong.
    for i in 0..120 {
        runs.push(mmlupro_run(
            "weak",
            "math",
            &format!("weak-math-{i:04}"),
            i < 36,
            Some(true),
        ));
    }
    // "tiny": 50 questions all correct -> below the floor, unranked.
    for i in 0..50 {
        runs.push(mmlupro_run(
            "tiny",
            "physics",
            &format!("tiny-phy-{i:04}"),
            true,
            Some(true),
        ));
    }

    let (service, _dir) = mmlupro_fixture(&runs);
    let ranking = service.qa_ranking(Category::MmluPro);

    assert_eq!(ranking.min_questions, qa::MIN_DISTINCT_QUESTIONS);
    assert_eq!(ranking.ranked_count, 2);
    assert_eq!(ranking.insufficient_count, 1);
    assert_eq!(ranking.models[0].model, "strong");
    assert_eq!(ranking.models[0].rank, Some(1));
    assert_eq!(ranking.models[1].model, "weak");
    assert_eq!(ranking.models[1].rank, Some(2));
    assert_eq!(ranking.models[2].model, "tiny");
    assert_eq!(ranking.models[2].rank, None);
    assert!(!ranking.models[2].eligible);

    let strong = &ranking.models[0];
    assert_eq!(
        strong.questions, 120,
        "the ungraded and GPQA results are excluded"
    );
    assert_eq!(strong.correct, 85);
    // Per-category breakdown over the same distinct questions, sorted by
    // category name: engineering, math, physics.
    assert_eq!(strong.groups.len(), 3);
    assert_eq!(strong.groups[0].group, "engineering");
    assert_eq!(strong.groups[0].questions, 20);
    assert_eq!(strong.groups[0].correct, 15);
    assert_eq!(strong.groups[1].group, "math");
    assert_eq!(strong.groups[1].questions, 60);
    assert_eq!(strong.groups[1].correct, 40);
    assert_eq!(strong.groups[2].group, "physics");
    assert_eq!(strong.groups[2].questions, 40);
    assert_eq!(strong.groups[2].correct, 30);
    let (lo, hi) = qa::wilson_interval(85, 120);
    assert!((strong.ci_lower - lo).abs() < 1e-12);
    assert!((strong.ci_upper - hi).abs() < 1e-12);
}

/// The wire mapping the `/api/mmlupro-ranking` response serves: the generic
/// ranking's groups become category rows, each carrying its own Wilson 95%
/// CI (computed from the group's own counts — the per-category samples are
/// small enough that the point estimate alone would overstate precision).
#[test]
fn mmlupro_ranking_wire_mapping_carries_per_category_ci() {
    let ranking = QaRanking {
        models: vec![QaModelRanking {
            model: "m".to_string(),
            questions: 120,
            correct: 85,
            accuracy: 85.0 / 120.0,
            ci_lower: 0.0,
            ci_upper: 0.0,
            eligible: true,
            rank: Some(1),
            groups: vec![
                QaGroupStats {
                    group: "math".to_string(),
                    questions: 60,
                    correct: 40,
                    accuracy: 40.0 / 60.0,
                },
                QaGroupStats {
                    group: "physics".to_string(),
                    questions: 60,
                    correct: 45,
                    accuracy: 45.0 / 60.0,
                },
            ],
        }],
        min_questions: qa::MIN_DISTINCT_QUESTIONS,
        ranked_count: 1,
        insufficient_count: 0,
    };

    let response = MmluProRankingResponse::from_ranking(&ranking);
    assert_eq!(response.models.len(), 1);
    let model = &response.models[0];
    assert_eq!(model.model, "m");
    assert_eq!(model.questions, 120);
    assert_eq!(model.correct, 85);
    let (lo, hi) = qa::wilson_interval(85, 120);
    assert!((model.ci_lower - lo).abs() < 1e-12);
    assert!((model.ci_upper - hi).abs() < 1e-12);

    // The category rows, sorted by the service's group order, each with its
    // own Wilson interval over the group's own counts.
    assert_eq!(model.categories.len(), 2);
    assert_eq!(model.categories[0].category, "math");
    let (math_lo, math_hi) = qa::wilson_interval(40, 60);
    assert!((model.categories[0].ci_lower - math_lo).abs() < 1e-12);
    assert!((model.categories[0].ci_upper - math_hi).abs() < 1e-12);
    assert_eq!(model.categories[1].category, "physics");
    let (phy_lo, phy_hi) = qa::wilson_interval(45, 60);
    assert!((model.categories[1].ci_lower - phy_lo).abs() < 1e-12);
    assert!((model.categories[1].ci_upper - phy_hi).abs() < 1e-12);
}
