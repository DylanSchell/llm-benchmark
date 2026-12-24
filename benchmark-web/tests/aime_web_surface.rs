//! Hermetic tests for the AIME web surface (Task 13b): the `/aime` ranking
//! page and `/run/aime` form templates, the ranking wire mapping's per-year
//! grouping, the `years` query-parameter parsing, and the service-level AIME
//! schedule (full pool by default; deterministic year subset).
//!
//! The MMLU-Pro surface's tests (`mmlupro_web_surface.rs`) are the pattern;
//! this file is AIME's and touches neither the MMLU-Pro tests nor the frozen
//! MMLU wire gate (`tests/qa_ranking_golden.rs` + `tests/fixtures/
//! mmlu_ranking_golden.json`, which stay byte-identical and are not
//! re-proven here). The generic QA ranking's own rules are covered by
//! `result_service/qa.rs` and the golden gate; what is covered here is AIME's
//! wiring over them: the year grouping (the result's `language`), the
//! per-year wire rows with their Wilson CIs, the contamination-vintage
//! footnote and the MAA attribution the page carries, and the schedule's
//! subset contract.
//!
//! Scheduling never calls the endpoint: the service is constructed against an
//! unreachable port (the hermetic pattern from `qa_web_surface.rs`), and the
//! tests only inspect the queue items it produces.

use benchmark_core::exercise_runner::ExerciseRunner;
use benchmark_types::agent::AgentResult;
use benchmark_types::config::Config;
use benchmark_types::util::result_directory;
use benchmark_types::Category;
use benchmark_web::routes::aime::AimeRankingResponse;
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
// Template rendering (the mmlupro_web_surface.rs pattern)
// =============================================================================

fn engine() -> TemplateEngine {
    TemplateEngine::new().expect("template engine")
}

/// Collapse whitespace so a rendered sentence can be asserted verbatim
/// despite the template's line wrapping.
fn collapse(html: &str) -> String {
    html.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The percentage string the template renders for a fraction: the template's
/// `(v * 1000 | round / 10)` with Tera's `round` (Rust's half-away-from-zero
/// `f64::round`), formatted the way Tera renders the number.
fn pct(v: f64) -> String {
    format!("{}%", (v * 1000.0).round() / 10.0)
}

#[test]
fn aime_ranking_template_compiles() {
    let engine = engine();
    let result = engine.tera.get_template("aime-ranking.tera");
    assert!(
        result.is_ok(),
        "aime-ranking template failed to load: {:?}",
        result.err()
    );
}

#[test]
fn aime_ranking_renders_with_minimal_context() {
    use serde_json::json;
    let mut ctx = tera::Context::new();
    ctx.insert("title", &"AIME Accuracy Ranking");
    ctx.insert("models", &json!([]));
    ctx.insert("min_questions", &100usize);
    ctx.insert("ranked_count", &0usize);
    ctx.insert("insufficient_count", &0usize);
    ctx.insert("pool_years", &json!([]));
    ctx.insert("pool_total", &1_020usize);
    let rendered = engine().tera.render("aime-ranking.tera", &ctx);
    assert!(
        rendered.is_ok(),
        "aime-ranking template failed to render: {:?}",
        rendered.err()
    );
    assert!(
        rendered.unwrap().contains("No AIME results yet"),
        "the empty state must be visible"
    );
}

/// The `/aime` page must carry, per model: the overall accuracy + Wilson 95%
/// CI AND the LEADING per-year table (decision 16 — the per-year lead comes
/// first on the page, so contamination age is the first thing seen), with
/// every year row carrying its own Wilson CI (a year holds only 12–30
/// problems); the pool's per-year composition; the contamination-vintage
/// footnote (GPQA's, adapted for AIME); and the MAA attribution (the lock's
/// recorded provenance — copyright MAA via the AoPS Wiki, no open license,
/// research/internal use only — none softened).
#[test]
fn aime_ranking_renders_per_year_tables_and_provenance() {
    use serde_json::json;

    // The per-year CIs the template must render, computed the same way the
    // wire mapping computes them (the shared Wilson interval).
    let (y83_lo, y83_hi) = qa::wilson_interval(15, 20);
    let (y25_lo, y25_hi) = qa::wilson_interval(24, 30);
    let (t_lo, t_hi) = qa::wilson_interval(50, 50);

    let mut ctx = tera::Context::new();
    ctx.insert("title", &"AIME Accuracy Ranking");
    ctx.insert(
        "models",
        &json!([
            {
                "model": "good", "questions": 120, "correct": 96, "accuracy": 0.8,
                "ci_lower": 0.7249, "ci_upper": 0.8521, "eligible": true, "rank": 1,
                "years": [
                    {"year": "1983", "questions": 20, "correct": 15, "accuracy": 0.75,
                     "ci_lower": y83_lo, "ci_upper": y83_hi},
                    {"year": "2025", "questions": 30, "correct": 24, "accuracy": 0.8,
                     "ci_lower": y25_lo, "ci_upper": y25_hi}
                ]
            },
            {
                // Below the floor: numbers shown, no rank, insufficient badge.
                "model": "tiny", "questions": 50, "correct": 50, "accuracy": 1.0,
                "ci_lower": t_lo, "ci_upper": t_hi, "eligible": false, "rank": null,
                "years": [
                    {"year": "1983", "questions": 50, "correct": 50, "accuracy": 1.0,
                     "ci_lower": 1.0, "ci_upper": 1.0}
                ]
            }
        ]),
    );
    ctx.insert("min_questions", &100usize);
    ctx.insert("ranked_count", &1usize);
    ctx.insert("insufficient_count", &1usize);
    ctx.insert(
        "pool_years",
        &json!([
            {"year": "1983", "questions": 15},
            {"year": "2025", "questions": 30}
        ]),
    );
    ctx.insert("pool_total", &1_020usize);
    let rendered = engine().tera.render("aime-ranking.tera", &ctx);
    assert!(
        rendered.is_ok(),
        "aime-ranking template failed to render: {:?}",
        rendered.err()
    );
    let html = rendered.unwrap();
    let collapsed = collapse(&html);

    // (a) The per-year table LEADS (decision 16): the per-year section comes
    // before the model rankings on the page.
    let per_year_at = html
        .find("Per-year accuracy")
        .expect("the per-year section heading must render");
    let rankings_at = html
        .find("Model Rankings")
        .expect("the model rankings heading must render");
    assert!(
        per_year_at < rankings_at,
        "the per-year table must lead the page (decision 16)"
    );

    // (b) Per-model overall row: accuracy + Wilson CI + N + correct.
    // (Raw-HTML substrings: the percentage lives inside <strong>, and the
    // CI range's dash is the &ndash; entity.)
    assert!(html.contains(">80%<"), "the overall accuracy must render");
    assert!(
        collapsed.contains("(95% CI 72.5% &ndash; 85.2%) over 120 problems, 96 correct"),
        "the overall row's CI + N + correct must render: {collapsed}"
    );

    // (c) Per-year rows: year, accuracy, and the year's own Wilson CI, with
    // the questions/correct cells behind them (raw-HTML chain; the CI dash
    // is the &ndash; entity).
    assert!(
        collapsed.contains(&format!(
            "1983</td> <td>75%</td> <td>{} &ndash; {}</td> <td style=\"text-align: right;\">20</td> <td style=\"text-align: right;\">15</td>",
            pct(y83_lo),
            pct(y83_hi)
        )),
        "the 1983 year row must render: {collapsed}"
    );
    assert!(
        collapsed.contains(&format!(
            "2025</td> <td>80%</td> <td>{} &ndash; {}</td> <td style=\"text-align: right;\">30</td> <td style=\"text-align: right;\">24</td>",
            pct(y25_lo),
            pct(y25_hi)
        )),
        "the 2025 year row must render: {collapsed}"
    );

    // (d) Eligibility structure, mirrored from MMLU-Pro: only the below-floor
    // model is badged "insufficient data" (the ranked model carries rank 1).
    assert!(
        collapsed.contains("rank 1"),
        "the ranked model's per-year card carries its rank"
    );
    assert_eq!(
        html.matches(r#"class="insufficient-badge""#).count(),
        2,
        "the below-floor model is badged in both the per-year card and the \
         rankings table"
    );
    assert!(html.contains("insufficient data"));
    assert!(collapsed.contains("ranked"));

    // (e) The pool's per-year composition renders from the supplied context.
    assert!(
        collapsed.contains("1983 15 / 2025 30"),
        "the pool composition must render from the supplied context: {collapsed}"
    );
    assert!(
        collapsed.contains("2 competition years / 1020 problems"),
        "the pool header must render from the context: {collapsed}"
    );

    // (f) The contamination-vintage footnote — GPQA's, adapted for AIME
    // (raw-HTML substrings: the dashes are the &ndash;/&mdash; entities).
    assert!(
        collapsed.contains(
            "AIME problems span competition years 1983&ndash;2025 (the pinned \
             pool's vintage): older competition problems are widely circulated \
             and may appear in model training data &mdash; scores may reflect \
             contamination, most plausibly for the older years."
        ),
        "the contamination footnote must render: {collapsed}"
    );
    assert!(
        collapsed.contains(
            "The per-year table below makes the contamination age visible, so \
             the vintage can be judged year by year."
        ),
        "the footnote's per-year pointer must render: {collapsed}"
    );

    // (g) The MAA attribution — the lock's recorded provenance, none softened.
    assert!(
        collapsed.contains(
            "AIME problems are property of the Mathematical Association of \
             America (MAA); there is no open license."
        ),
        "the copyright sentence: {collapsed}"
    );
    assert!(
        collapsed.contains("declares NO license tag"),
        "the no-license-tag fact: {collapsed}"
    );
    assert!(
        collapsed.contains("AoPS Wiki"),
        "the AoPS provenance: {collapsed}"
    );
    assert!(
        collapsed.contains("Research/internal use only; not for redistribution."),
        "the research-use note: {collapsed}"
    );
    assert!(
        collapsed.contains("15 truncated statements are excluded"),
        "the exclusion note: {collapsed}"
    );
    assert!(
        collapsed.contains("1020 of 1,035 raw rows"),
        "the shipped denominator: {collapsed}"
    );

    // The nav integration must be present in the layout the page extends.
    assert!(html.contains(r#"href="/aime""#));
    assert!(html.contains(r#"href="/run/aime""#));
}

#[test]
fn run_aime_template_compiles() {
    let engine = engine();
    let result = engine.tera.get_template("run-aime.tera");
    assert!(
        result.is_ok(),
        "run-aime template failed to load: {:?}",
        result.err()
    );
}

/// The AIME run form mirrors the GPQA direct-run form (model, optional
/// batch size `n`, optional parallelism, retry — no shots, no seed, no agent)
/// and carries the issue-#44 thinking-level selector, whose Default ("")
/// option is the selection — no level is pre-selected. The year subset is
/// deliberately NOT a form field: it is a query parameter of the schedule API
/// (`?years=…`); when both are given the years filter applies first and the
/// sample is drawn from the filtered pool.
#[test]
fn run_aime_renders_the_run_form_without_a_year_selector() {
    let mut ctx = tera::Context::new();
    ctx.insert("title", &"Run AIME Benchmark");
    ctx.insert("models", &vec!["model1".to_string(), "model2".to_string()]);
    // Synthetic pool size: the template must read it from the context, not
    // hardcode the real 1,020.
    ctx.insert("question_pool_size", &999usize);

    let result = engine().tera.render("run-aime.tera", &ctx);
    assert!(
        result.is_ok(),
        "run-aime template failed to render: {:?}",
        result.err()
    );

    let html = result.unwrap();
    assert!(html.contains("Start AIME Benchmark"), "the submit button");
    assert!(html.contains(r#"name="model""#), "the model selector");
    assert!(
        html.contains("model1") && html.contains("model2"),
        "the model list"
    );
    assert!(
        html.contains("999 problems"),
        "the pool description uses the supplied question pool size"
    );
    assert!(
        !html.contains("1020") && !html.contains("1,020"),
        "no hardcoded pool count in the template"
    );

    // No shots, no seed: the form's fields are exactly
    // model/n/parallelism/retry.
    assert!(
        html.contains(r#"name="n""#),
        "the optional batch-size field on the AIME form"
    );
    assert!(
        !html.contains(r#"name="shots""#),
        "no shots field on the AIME form (always zero-shot)"
    );
    assert!(
        !html.contains(r#"name="seed""#),
        "no seed field on the AIME form"
    );
    // The year subset is API-only — NO year-selector form field.
    assert!(
        !html.contains(r#"name="years""#),
        "no year-selector field on the AIME form (the subset is an API query \
         parameter for now)"
    );
    assert!(
        html.contains(r#"name="parallelism""#),
        "the optional per-run parallelism field"
    );
    assert!(html.contains(r#"name="retry""#), "the retry checkbox");
    assert!(
        html.contains("/api/aime/queue/schedule"),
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
        "no agent selector on the AIME form"
    );
    assert!(
        html.contains(r#"name="thinking_level""#),
        "the issue-#44 thinking-level selector on the AIME form"
    );
    assert!(
        html.contains(r#"<option value="">Default (model/endpoint default)</option>"#),
        "the Default option must exist and be the selection"
    );
    for level in ["off", "minimal", "low", "medium", "high", "xhigh"] {
        assert!(
            html.contains(&format!(r#"<option value="{level}">"#)),
            "the {level} option must be offered on the AIME form"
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
        html.contains(r#"href="/run/aime""#),
        "nav links to the AIME run form"
    );
}

// =============================================================================
// Schedule (the mmlupro_web_surface.rs hermetic pattern)
// =============================================================================

/// A BenchmarkService wired against an unreachable endpoint: scheduling never
/// calls the endpoint, and nothing here executes a run.
async fn aime_test_service(results_dir: &Path) -> BenchmarkService {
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

/// `schedule_aime` with no year subset queues the FULL embedded pool — one
/// direct item per problem, `category = aime`, `language = the problem's
/// year`, `exercise = problem id`, the zero-shot mode recorded on every item,
/// the placeholder seed, and the per-run parallelism override threaded onto
/// every item.
#[tokio::test]
async fn schedule_aime_schedules_the_full_pool_with_namespace_fields() {
    let results = tempfile::tempdir().expect("tempdir");
    let service = aime_test_service(results.path()).await;

    let items = service.schedule_aime("m".to_string(), false, Some(4), None, None, None);
    let pool = benchmark_qa::aime::aime_questions();

    assert_eq!(items.len(), pool.len(), "the full embedded pool");
    assert_eq!(
        pool.len(),
        1_020,
        "the embedded AIME pool is 1,020 problems"
    );
    assert!(
        items.iter().all(|i| i.category == Category::Aime),
        "every item carries the AIME category"
    );
    assert!(
        items.iter().all(|i| i.agent_name == "direct"),
        "QA runs bypass agents: every item is a direct run"
    );
    assert!(
        items.iter().all(|i| i.mmlu_shots == Some(0)),
        "AIME is always zero-shot: the shots field records 0 on every item"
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
    assert_eq!(ids.len(), pool.len(), "one item per distinct problem id");
    assert!(
        items.iter().all(|i| pool
            .iter()
            .any(|q| q.id == i.exercise && q.year == i.language)),
        "exercise = problem id, language = the problem's year"
    );
}

/// `years = Some([...])` schedules a deterministic YEAR SUBSET: exactly the
/// selected years' problems, in the pool's deterministic order (the filter is
/// pure membership, so the list's order and duplicates are irrelevant), the
/// AIME direct-run namespace fields intact — and the same subset drawn by an
/// independent service yields the same items in the same order.
#[tokio::test]
async fn schedule_aime_year_subset_schedules_exactly_those_years_in_pool_order() {
    let results_a = tempfile::tempdir().expect("tempdir");
    let results_b = tempfile::tempdir().expect("tempdir");
    let service = aime_test_service(results_a.path()).await;
    let other = aime_test_service(results_b.path()).await;

    // A two-year subset, deliberately in non-sorted order with a duplicate to
    // prove the filter is pure membership.
    let subset = vec!["2025".to_string(), "2024".to_string(), "2025".to_string()];
    let items = service.schedule_aime(
        "m".to_string(),
        false,
        None,
        Some(subset.clone()),
        None,
        None,
    );
    let pool = benchmark_qa::aime::aime_questions();

    let expected: Vec<&str> = pool
        .iter()
        .filter(|q| subset.contains(&q.year))
        .map(|q| q.id.as_str())
        .collect();
    assert_eq!(
        items.len(),
        expected.len(),
        "exactly the selected years' problems ({} = 2024+2025)",
        expected.len()
    );
    assert!(
        items.iter().all(|i| i.category == Category::Aime),
        "every item carries the AIME category"
    );
    assert!(
        items.iter().all(|i| i.agent_name == "direct"),
        "the subset keeps the direct-run namespace"
    );
    assert!(
        items
            .iter()
            .all(|i| i.mmlu_shots == Some(0) && i.mmlu_seed == Some(0)),
        "the zero-shot mode and the placeholder seed land on every subset item"
    );
    let scheduled: Vec<&str> = items.iter().map(|i| i.exercise.as_str()).collect();
    assert_eq!(
        scheduled, expected,
        "the subset keeps the pool's deterministic order"
    );
    let years: HashSet<&str> = items.iter().map(|i| i.language.as_str()).collect();
    assert_eq!(
        years,
        HashSet::from(["2024", "2025"]),
        "exactly the selected years"
    );

    // Determinism: an independent service draws the same subset, in order.
    let again = other.schedule_aime("m".to_string(), false, None, Some(subset), None, None);
    let again_ids: Vec<&str> = again.iter().map(|i| i.exercise.as_str()).collect();
    assert_eq!(
        scheduled, again_ids,
        "the same year subset yields the same items, in order"
    );
}

/// A well-formed year that is not in the pool contributes nothing (the
/// membership filter matches no problem) — and a subset mixing a pool year
/// with an absent one schedules only the pool year's problems.
#[tokio::test]
async fn schedule_aime_years_outside_the_pool_contribute_nothing() {
    let results = tempfile::tempdir().expect("tempdir");
    let service = aime_test_service(results.path()).await;

    let items = service.schedule_aime(
        "m".to_string(),
        false,
        None,
        Some(vec!["1900".to_string()]),
        None,
        None,
    );
    assert!(
        items.is_empty(),
        "a year outside the pool contributes nothing"
    );

    let items = service.schedule_aime(
        "m".to_string(),
        false,
        None,
        Some(vec!["1983".to_string(), "1900".to_string()]),
        None,
        None,
    );
    let pool_1983 = benchmark_qa::aime::aime_questions()
        .iter()
        .filter(|q| q.year == "1983")
        .count();
    assert_eq!(
        items.len(),
        pool_1983,
        "only the pool year's problems are scheduled"
    );
    assert!(
        items.iter().all(|i| i.language == "1983"),
        "every scheduled item is a 1983 problem"
    );
}

// =============================================================================
// Ranking aggregation: the generic qa_ranking over Category::Aime groups by
// the competition year (the result's `language`), with the eligibility floor,
// the qa_graded exclusion and the category isolation.
// =============================================================================

/// One AIME problem run, persisted the way the executor writes it
/// (`{agent}-{model}/aime/`, `language` = the year).
fn aime_run(
    model: &str,
    year: &str,
    exercise: &str,
    success: bool,
    qa_graded: Option<bool>,
) -> AgentResult {
    AgentResult::builder()
        .category(Category::Aime)
        .exercise_name(exercise.to_string())
        .language(year.to_string())
        .success(success)
        .duration_ms(1_000)
        .model(model.to_string())
        .qa_graded(qa_graded)
        .qa_shots(Some(0))
        .build()
}

/// Write AIME runs into a fresh results dir and return a loaded service.
fn aime_fixture(runs: &[AgentResult]) -> (ResultService, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    for r in runs {
        let run_dir = dir
            .path()
            .join(result_directory("direct", &r.model))
            .join("aime");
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

/// The AIME ranking groups by the competition year (the result's `language`),
/// applies the same eligibility floor and ranking rules as the other QA
/// categories, and excludes results explicitly marked ungraded via
/// `qa_graded`. A GPQA result for the same model must not leak in.
#[test]
fn aime_ranking_groups_by_year_and_applies_the_qa_rules() {
    let mut runs: Vec<AgentResult> = Vec::new();
    // "strong": 120 AIME problems — 1983: 30 (20 correct), 2024: 45 (35
    // correct), 2025: 45 (35 correct) — 90/120 overall.
    for i in 0..30 {
        runs.push(aime_run(
            "strong",
            "1983",
            &format!("1983-{i:02}"),
            i < 20,
            Some(true),
        ));
    }
    for i in 0..45 {
        runs.push(aime_run(
            "strong",
            "2024",
            &format!("2024-i{i:02}"),
            i < 35,
            Some(true),
        ));
    }
    for i in 0..45 {
        runs.push(aime_run(
            "strong",
            "2025",
            &format!("2025-i{i:02}"),
            i < 35,
            Some(true),
        ));
    }
    // A result explicitly marked ungraded carries no verdict — excluded even
    // when it says success.
    runs.push(aime_run("strong", "2025", "2025-i99", true, Some(false)));
    // A GPQA result for the same model: a different category namespace, it
    // must not enter the AIME ranking.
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
    // "weak": 120 problems, exactly 36 correct -> ranked below strong.
    for i in 0..120 {
        runs.push(aime_run(
            "weak",
            "2024",
            &format!("weak-2024-{i:03}"),
            i < 36,
            Some(true),
        ));
    }
    // "tiny": 50 problems all correct -> below the floor, unranked.
    for i in 0..50 {
        runs.push(aime_run(
            "tiny",
            "1983",
            &format!("tiny-1983-{i:03}"),
            true,
            Some(true),
        ));
    }

    let (service, _dir) = aime_fixture(&runs);
    let ranking = service.qa_ranking(Category::Aime);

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
    assert_eq!(strong.correct, 90);
    // Per-year breakdown over the same distinct questions, sorted by year
    // (the string order is the chronological order): 1983, 2024, 2025.
    assert_eq!(strong.groups.len(), 3);
    assert_eq!(strong.groups[0].group, "1983");
    assert_eq!(strong.groups[0].questions, 30);
    assert_eq!(strong.groups[0].correct, 20);
    assert_eq!(strong.groups[1].group, "2024");
    assert_eq!(strong.groups[1].questions, 45);
    assert_eq!(strong.groups[1].correct, 35);
    assert_eq!(strong.groups[2].group, "2025");
    assert_eq!(strong.groups[2].questions, 45);
    assert_eq!(strong.groups[2].correct, 35);
    let (lo, hi) = qa::wilson_interval(90, 120);
    assert!((strong.ci_lower - lo).abs() < 1e-12);
    assert!((strong.ci_upper - hi).abs() < 1e-12);
}

/// The wire mapping the `/api/aime-ranking` response serves: the generic
/// ranking's groups become year rows, each carrying its own Wilson 95% CI
/// (computed from the group's own counts — a year holds only 12–30 problems,
/// so the point estimate alone would overstate precision).
#[test]
fn aime_ranking_wire_mapping_carries_per_year_ci() {
    let ranking = QaRanking {
        models: vec![QaModelRanking {
            model: "m".to_string(),
            questions: 120,
            correct: 90,
            accuracy: 90.0 / 120.0,
            ci_lower: 0.0,
            ci_upper: 0.0,
            eligible: true,
            rank: Some(1),
            groups: vec![
                QaGroupStats {
                    group: "1983".to_string(),
                    questions: 30,
                    correct: 20,
                    accuracy: 20.0 / 30.0,
                },
                QaGroupStats {
                    group: "2025".to_string(),
                    questions: 90,
                    correct: 70,
                    accuracy: 70.0 / 90.0,
                },
            ],
        }],
        min_questions: qa::MIN_DISTINCT_QUESTIONS,
        ranked_count: 1,
        insufficient_count: 0,
    };

    let response = AimeRankingResponse::from_ranking(&ranking);
    assert_eq!(response.models.len(), 1);
    let model = &response.models[0];
    assert_eq!(model.model, "m");
    assert_eq!(model.questions, 120);
    assert_eq!(model.correct, 90);
    let (lo, hi) = qa::wilson_interval(90, 120);
    assert!((model.ci_lower - lo).abs() < 1e-12);
    assert!((model.ci_upper - hi).abs() < 1e-12);

    // The year rows, in the service's group order, each with its own Wilson
    // interval over the group's own counts.
    assert_eq!(model.years.len(), 2);
    assert_eq!(model.years[0].year, "1983");
    let (y83_lo, y83_hi) = qa::wilson_interval(20, 30);
    assert!((model.years[0].ci_lower - y83_lo).abs() < 1e-12);
    assert!((model.years[0].ci_upper - y83_hi).abs() < 1e-12);
    assert_eq!(model.years[1].year, "2025");
    let (y25_lo, y25_hi) = qa::wilson_interval(70, 90);
    assert!((model.years[1].ci_lower - y25_lo).abs() < 1e-12);
    assert!((model.years[1].ci_upper - y25_hi).abs() < 1e-12);
}
