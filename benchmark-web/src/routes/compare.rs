//! Compare routes - side-by-side comparison of two benchmark runs (models).
//! Users select two models and see exercise execution times compared in a table.
//!
//! Only the Exercism/polyglot results are compared; see `comparable_results`.

use super::{AppState, TemplateEngine};
use crate::services::result_service::IndividualResult;
use axum::extract::Query;
use axum::routing::get;
use axum::Extension;
use axum::Router;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

// =============================================================================
// Request/Response types
// =============================================================================

#[derive(Debug, Deserialize)]
pub struct CompareQuery {
    pub a: Option<String>, // model key for run A (format: "agent - model")
    pub b: Option<String>, // model key for run B (format: "agent - model")
    #[serde(default)]
    pub metric: Option<String>, // which metric to compare: "speed" (default), "tokens", "turns", "toolcalls"
    /// Compared category: `exercism` (default), `aoc2015`, or `sweb`.
    #[serde(default)]
    pub category: Option<String>,
}

/// A single row in the comparison table — one exercise, two values for the selected metric.
#[derive(Debug, Serialize)]
pub struct CompareRow {
    pub language: String,
    pub exercise: String,
    /// Display value for A (depends on selected metric)
    pub a_display: String,
    /// Sort value for A
    pub sort_a: f64,
    /// Display value for B
    pub b_display: String,
    /// Sort value for B
    pub sort_b: f64,
    pub a_success: bool,
    pub b_success: bool,
    /// Which side is better: "a", "b", "tie"
    pub faster: String,
    /// Pre-formatted ratio string like "0.75x"
    pub ratio_fmt: String,
    /// Sortable ratio placeholder (999 for missing)
    pub sort_ratio: f64,
    /// Which side the ratio favors: "a", "b", or "tie"
    pub ratio_favor: String,
    /// Column label for the metric being compared
    pub metric_label: String,
    /// Display format: "duration" or "count"
    pub metric_fmt: String,
    // Legacy duration-specific fields (preserved for backward compatibility)
    pub a_duration: Option<String>,
    pub a_sort_duration: Option<f64>,
    pub b_duration: Option<String>,
    pub b_sort_duration: Option<f64>,
    pub a_tps: Option<f64>,
    pub tps_a_fmt: String,
    pub b_tps: Option<f64>,
    pub tps_b_fmt: String,
}

// =============================================================================
// Handlers
// =============================================================================

/// Comparison page.
pub async fn compare_page(
    Extension(state): Extension<AppState>,
    Extension(templates): Extension<TemplateEngine>,
    Query(params): Query<CompareQuery>,
) -> impl axum::response::IntoResponse {
    // Build full "agent - model" keys from individual results, restricted to the
    // selected category so categories never pair up with each other.
    let category = super::scoring::normalize_score_category(params.category.as_deref());
    let all_results = comparable_results(
        state
            .service
            .list_individual_results(None, None, None, None, false),
        category,
    );
    let model_keys = model_keys(&all_results);

    let a_key = params.a.clone().unwrap_or_default();
    let b_key = params.b.clone().unwrap_or_default();
    // `speed` is the pre-split name for wall time; keep old links working.
    let metric = match params.metric.as_deref() {
        Some("model") => "model",
        Some("tool") => "tool",
        Some("tokens") => "tokens",
        Some("turns") => "turns",
        Some("toolcalls") => "toolcalls",
        _ => "wall",
    }
    .to_string();

    let (metric_label, metric_fmt) = match metric.as_str() {
        "model" => ("Model Time", "duration"),
        "tool" => ("Tool Time", "duration"),
        "tokens" => ("Total Tokens", "count"),
        "turns" => ("Turns", "count"),
        "toolcalls" => ("Tool Calls", "count"),
        _ => ("Wall Time", "duration"),
    };

    let mut rows: Vec<CompareRow> = Vec::new();
    let mut a_total = String::new();
    let mut b_total = String::new();

    if !a_key.is_empty() && !b_key.is_empty() {
        // Parse agent/model from keys
        let (a_agent, a_model) = split_model_key(&a_key);
        let (b_agent, b_model) = split_model_key(&b_key);

        // Get all exercises for run A
        let a_results = comparable_results(
            state.service.list_individual_results(
                None,
                Some(&a_agent),
                Some(&a_model),
                None,
                false,
            ),
            category,
        );

        // Get all exercises for run B, index by (language, exercise)
        let b_results = comparable_results(
            state.service.list_individual_results(
                None,
                Some(&b_agent),
                Some(&b_model),
                None,
                false,
            ),
            category,
        );
        let b_map: HashMap<(String, String), &crate::services::result_service::IndividualResult> =
            b_results
                .iter()
                .map(|r| ((r.language.clone(), r.exercise.clone()), r))
                .collect();

        /// Extract (display_value, sort_value) for the selected metric.
        fn metric_values(
            r: &crate::services::result_service::IndividualResult,
            metric: &str,
        ) -> (String, Option<f64>) {
            match metric {
                "tokens" => {
                    let v = r.input_tokens + r.output_tokens;
                    let sort = if v > 0 { Some(v as f64) } else { None };
                    let disp = if v > 0 {
                        format_tokens_compact(v)
                    } else {
                        String::new()
                    };
                    (disp, sort)
                }
                "turns" => {
                    let v = r.turn_count;
                    let sort = if v > 0 { Some(v as f64) } else { None };
                    let disp = if v > 0 { v.to_string() } else { String::new() };
                    (disp, sort)
                }
                "toolcalls" => {
                    let v = r.tool_call_count;
                    let sort = if v > 0 { Some(v as f64) } else { None };
                    let disp = if v > 0 { v.to_string() } else { String::new() };
                    (disp, sort)
                }
                "model" => (
                    r.model_time.clone().unwrap_or_default(),
                    r.sort_model_time.filter(|d| *d > 0.0),
                ),
                "tool" => (
                    r.tool_time.clone().unwrap_or_default(),
                    r.sort_tool_time.filter(|d| *d > 0.0),
                ),
                _ => (
                    // wall time (default)
                    r.duration.clone().unwrap_or_default(),
                    r.sort_duration,
                ),
            }
        }

        /// Format the summed value for the summary header.
        fn format_total(metric: &str, total: f64) -> String {
            match metric {
                "tokens" => format_tokens_compact(total as u64),
                "turns" | "toolcalls" => format!("{:.0}", total),
                _ => crate::services::result_service::ResultService::format_duration(total),
            }
        }

        /// Format a raw u64 token count compactly (e.g. "12.3K", "1.2M").
        fn format_tokens_compact(n: u64) -> String {
            if n >= 1_000_000 {
                format!("{:.1}M", n as f64 / 1_000_000.0)
            } else if n >= 1_000 {
                format!("{:.1}K", n as f64 / 1_000.0)
            } else {
                n.to_string()
            }
        }

        // Build rows from A results, merging B data
        for a in &a_results {
            let b = b_map.get(&(a.language.clone(), a.exercise.clone()));

            let (a_disp, a_sort) = metric_values(a, &metric);
            let (b_disp, b_sort) = if let Some(b) = b {
                metric_values(b, &metric)
            } else {
                (String::new(), None)
            };

            // Lower is better for all current metrics
            let faster = match (a_sort, b_sort) {
                (Some(av), Some(bv)) if av < bv => "a".to_string(),
                (Some(av), Some(bv)) if av > bv => "b".to_string(),
                (Some(_), Some(_)) => "tie".to_string(),
                (Some(_), None) => "a".to_string(),
                (None, Some(_)) => "b".to_string(),
                (None, None) => "tie".to_string(),
            };

            let (ratio_fmt, sort_ratio, ratio_favor) = match (a_sort, b_sort) {
                (Some(av), Some(bv)) if bv > 0.0 => {
                    let r = av / bv;
                    let favor = if r < 1.0 {
                        "a"
                    } else if r > 1.0 {
                        "b"
                    } else {
                        "tie"
                    };
                    (format!("{:.2}x", r), r, favor.to_string())
                }
                _ => (String::new(), 999.0, String::new()),
            };

            // Legacy duration-specific fields (for template backward compat)
            let a_dur = a.sort_duration;
            let b_dur = b.and_then(|r| r.sort_duration);
            let a_tps = a.tokens_per_sec;
            let b_tps = b.and_then(|r| r.tokens_per_sec);
            let tps_a_fmt = a_tps.map(|v| format!("{:.1}t/s", v)).unwrap_or_default();
            let tps_b_fmt = b_tps.map(|v| format!("{:.1}t/s", v)).unwrap_or_default();

            rows.push(CompareRow {
                language: a.language.clone(),
                exercise: a.exercise.clone(),
                a_display: a_disp,
                sort_a: a_sort.unwrap_or(0.0),
                b_display: b_disp,
                sort_b: b_sort.unwrap_or(0.0),
                a_success: a.success,
                b_success: b.map(|r| r.success).unwrap_or(false),
                faster,
                ratio_fmt,
                sort_ratio,
                ratio_favor,
                metric_label: metric_label.to_string(),
                metric_fmt: metric_fmt.to_string(),
                a_duration: a.duration.clone(),
                a_sort_duration: a_dur,
                b_duration: b.and_then(|r| r.duration.clone()),
                b_sort_duration: b_dur,
                a_tps,
                tps_a_fmt,
                b_tps,
                tps_b_fmt,
            });
        }

        // Also add exercises that only B has (but A doesn't)
        let a_keys: std::collections::HashSet<(String, String)> = a_results
            .iter()
            .map(|r| (r.language.clone(), r.exercise.clone()))
            .collect();

        for b in &b_results {
            if !a_keys.contains(&(b.language.clone(), b.exercise.clone())) {
                let (b_disp, b_sort) = metric_values(b, &metric);
                let b_dur = b.sort_duration;
                let b_tps = b.tokens_per_sec;
                let tps_b_fmt = b_tps.map(|v| format!("{:.1}t/s", v)).unwrap_or_default();

                rows.push(CompareRow {
                    language: b.language.clone(),
                    exercise: b.exercise.clone(),
                    a_display: String::new(),
                    sort_a: 0.0,
                    b_display: b_disp,
                    sort_b: b_sort.unwrap_or(0.0),
                    a_success: false,
                    b_success: b.success,
                    faster: "b".to_string(),
                    ratio_fmt: String::new(),
                    sort_ratio: 999.0,
                    ratio_favor: String::new(),
                    metric_label: metric_label.to_string(),
                    metric_fmt: metric_fmt.to_string(),
                    a_duration: None,
                    a_sort_duration: None,
                    b_duration: b.duration.clone(),
                    b_sort_duration: b_dur,
                    a_tps: None,
                    tps_a_fmt: String::new(),
                    b_tps,
                    tps_b_fmt,
                });
            }
        }

        // Sort by language, then exercise
        rows.sort_by(|a, b| {
            a.language
                .cmp(&b.language)
                .then_with(|| a.exercise.cmp(&b.exercise))
        });

        let a_total_value: f64 = rows
            .iter()
            .filter(|r| r.sort_a > 0.0)
            .map(|r| r.sort_a)
            .sum();
        let b_total_value: f64 = rows
            .iter()
            .filter(|r| r.sort_b > 0.0)
            .map(|r| r.sort_b)
            .sum();
        a_total = format_total(&metric, a_total_value);
        b_total = format_total(&metric, b_total_value);
    }

    // Compute speed comparison counts (done in Rust, not Tera — Tera's {% set %}
    // is loop-scoped, so counter variables in for-loops never actually update).
    let a_faster_count = rows.iter().filter(|r| r.faster == "a").count();
    let b_faster_count = rows.iter().filter(|r| r.faster == "b").count();
    let tie_count = rows.iter().filter(|r| r.faster == "tie").count();

    // Also extract short model names for labels (e.g., "claude-sonnet-5" from "pi - claude-sonnet-5")
    let a_label = split_model_key(&a_key).1;
    let b_label = split_model_key(&b_key).1;

    let mut ctx = tera::Context::new();
    ctx.insert("title", &"Compare Models");
    ctx.insert("models", &model_keys);
    ctx.insert("a", &a_key);
    ctx.insert("a_label", &a_label);
    ctx.insert("b", &b_key);
    ctx.insert("b_label", &b_label);
    ctx.insert("rows", &rows);
    // Row count for display
    let row_count = rows.len();
    ctx.insert("row_count", &row_count);
    // Speed comparison counts
    ctx.insert("a_faster_count", &a_faster_count);
    ctx.insert("b_faster_count", &b_faster_count);
    ctx.insert("tie_count", &tie_count);
    // Totals were computed inside the comparison block; they are empty when no
    // two models are selected.
    ctx.insert("metric", &metric);
    ctx.insert("metric_label", &metric_label);
    ctx.insert("metric_fmt", &metric_fmt);
    ctx.insert("a_total", &a_total);
    ctx.insert("b_total", &b_total);
    ctx.insert("category", &category.unwrap_or("exercism"));
    ctx.insert(
        "filter_category",
        &super::scoring::score_category_label(category),
    );
    ctx.insert(
        "unit_label",
        match category {
            Some("aoc2015") => "Days",
            Some("sweb") => "Instances",
            _ => "Exercises",
        },
    );

    axum::response::Html(templates.render("compare.tera", &ctx))
}

/// Drop results that belong to another category than the selected one.
///
/// Categories never mix: the Exercism view excludes AoC 2015 days, SWE-bench
/// Lite instances and the QA-category questions (MMLU, GPQA, MMLU-Pro, AIME —
/// they have their own views), and the AoC/Sweb views keep only their own
/// category. SWE-bench instances marked not graded (the known-broken pyvista
/// oracle) are excluded everywhere.
fn comparable_results(
    results: Vec<IndividualResult>,
    category: Option<&str>,
) -> Vec<IndividualResult> {
    results
        .into_iter()
        .filter(|r| match category {
            None => !r.is_aoc2015() && !r.is_sweb() && !r.is_qa(),
            Some("aoc2015") => r.is_aoc2015(),
            Some("sweb") => r.is_sweb() && !benchmark_core::sweb_runner::is_not_graded(&r.exercise),
            Some(_) => false,
        })
        .collect()
}

/// Distinct, sorted "agent - model" keys for the model pickers.
fn model_keys(results: &[IndividualResult]) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for r in results {
        let key = format!("{} - {}", r.agent, r.model);
        if seen.insert(key.clone()) {
            keys.push(key);
        }
    }
    keys.sort();
    keys
}

/// Split "agent - model" into (agent, model).
fn split_model_key(key: &str) -> (String, String) {
    if let Some((agent, model)) = key.split_once(" - ") {
        (agent.to_string(), model.to_string())
    } else {
        (key.to_string(), key.to_string())
    }
}

// =============================================================================
// Router
// =============================================================================

/// Register compare routes.
pub fn register(app: Router<()>) -> Router<()> {
    app.route("/compare", get(compare_page))
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::result_service::ResultService;

    fn write_result(dir: &std::path::Path, filename: &str, body: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(filename), body).unwrap();
    }

    /// A minimal `AgentResult` JSON. `category: None` omits the key entirely,
    /// which is what result files written before categories existed look like.
    fn result_json(exercise: &str, language: &str, model: &str, category: Option<&str>) -> String {
        let category = match category {
            Some(c) => format!(", \"category\": \"{c}\""),
            None => String::new(),
        };
        format!(
            r#"{{ "exerciseName": "{exercise}", "language": "{language}",
                 "success": true, "exitCode": 0, "output": "", "duration": 1500,
                 "startTime": "2026-01-01T00:00:00+00:00",
                 "endTime": "2026-01-01T00:00:02+00:00",
                 "model": "{model}"{category} }}"#
        )
    }

    /// AoC 2015 days must not show up as comparison rows, and a model that ran
    /// nothing but AoC must not be offered in the model pickers.
    #[test]
    fn aoc_results_are_excluded_from_comparison() {
        let dir = std::env::temp_dir().join(format!(
            "compare-ignore-aoc-{}-{}",
            std::process::id(),
            std::time::UNIX_EPOCH
                .elapsed()
                .map(|d| d.subsec_nanos())
                .unwrap_or(0)
        ));
        // Exercism result written before categories existed (no "category" key).
        write_result(
            &dir.join("pi-sonnet"),
            "result_pi_rust_leap.json",
            &result_json("leap", "rust", "sonnet", None),
        );
        // An AoC day for the same model, nested under the category directory.
        write_result(
            &dir.join("pi-sonnet").join("aoc2015"),
            "result_pi_aoc2015_day07.json",
            &result_json("day07", "aoc2015", "sonnet", Some("aoc2015")),
        );
        // A model whose only results are AoC days.
        write_result(
            &dir.join("pi-puzzles").join("aoc2015"),
            "result_pi_aoc2015_day01.json",
            &result_json("day01", "aoc2015", "puzzles", Some("aoc2015")),
        );

        let service = ResultService::empty(dir.clone());
        service.load_all_results();
        let all = service.list_individual_results(None, None, None, None, false, None);
        assert_eq!(all.len(), 3, "fixture: both families load");

        let kept = comparable_results(all, None);
        let kept_rows: Vec<(&str, &str)> = kept
            .iter()
            .map(|r| (r.model.as_str(), r.exercise.as_str()))
            .collect();
        assert_eq!(
            kept_rows,
            vec![("sonnet", "leap")],
            "only the Exercism result reaches the comparison table"
        );

        assert_eq!(
            model_keys(&kept),
            vec!["pi - sonnet".to_string()],
            "an AoC-only model is not selectable"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// SWE-bench Lite instances must not show up as comparison rows either.
    #[test]
    fn sweb_results_are_excluded_from_comparison() {
        let dir = std::env::temp_dir().join(format!(
            "compare-ignore-sweb-{}-{}",
            std::process::id(),
            std::time::UNIX_EPOCH
                .elapsed()
                .map(|d| d.subsec_nanos())
                .unwrap_or(0)
        ));
        write_result(
            &dir.join("pi-sonnet"),
            "result_pi_rust_leap.json",
            &result_json("leap", "rust", "sonnet", None),
        );
        write_result(
            &dir.join("pi-sonnet").join("sweb"),
            "result_pi_sweb_astropy__astropy-6938.json",
            &result_json("astropy__astropy-6938", "sweb", "sonnet", Some("sweb")),
        );
        write_result(
            &dir.join("pi-sweb").join("sweb"),
            "result_pi_sweb_sympy__sympy-20590.json",
            &result_json("sympy__sympy-20590", "sweb", "sweb", Some("sweb")),
        );

        let service = ResultService::empty(dir.clone());
        service.load_all_results();
        let all = service.list_individual_results(None, None, None, None, false, None);
        assert_eq!(all.len(), 3, "fixture: both families load");

        let kept = comparable_results(all, None);
        let kept_rows: Vec<(&str, &str)> = kept
            .iter()
            .map(|r| (r.model.as_str(), r.exercise.as_str()))
            .collect();
        assert_eq!(
            kept_rows,
            vec![("sonnet", "leap")],
            "only the Exercism result reaches the comparison table"
        );
        assert_eq!(
            model_keys(&kept),
            vec!["pi - sonnet".to_string()],
            "a Sweb-only model is not selectable"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// MMLU questions must not show up as comparison rows: the MMLU ranking is
    /// a correctness-only view of its own, and a model that ran nothing but
    /// MMLU must not be offered in the model pickers.
    #[test]
    fn mmlu_results_are_excluded_from_comparison() {
        let dir = std::env::temp_dir().join(format!(
            "compare-ignore-mmlu-{}-{}",
            std::process::id(),
            std::time::UNIX_EPOCH
                .elapsed()
                .map(|d| d.subsec_nanos())
                .unwrap_or(0)
        ));
        // Exercism result written before categories existed (no "category" key).
        write_result(
            &dir.join("pi-sonnet"),
            "result_pi_rust_leap.json",
            &result_json("leap", "rust", "sonnet", None),
        );
        // An MMLU question for the same model, nested under the category dir.
        write_result(
            &dir.join("direct-sonnet").join("mmlu"),
            "result_direct_astronomy_college_biology-0001.json",
            &result_json(
                "college_biology-0001",
                "college_biology",
                "sonnet",
                Some("mmlu"),
            ),
        );
        // A model whose only results are MMLU questions.
        write_result(
            &dir.join("direct-mmlu-only").join("mmlu"),
            "result_direct_astronomy_astronomy-0000.json",
            &result_json("astronomy-0000", "astronomy", "mmlu-only", Some("mmlu")),
        );

        let service = ResultService::empty(dir.clone());
        service.load_all_results();
        let all = service.list_individual_results(None, None, None, None, false, None);
        assert_eq!(all.len(), 3, "fixture: all families load");

        let kept = comparable_results(all, None);
        let kept_rows: Vec<(&str, &str)> = kept
            .iter()
            .map(|r| (r.model.as_str(), r.exercise.as_str()))
            .collect();
        assert_eq!(
            kept_rows,
            vec![("sonnet", "leap")],
            "only the Exercism result reaches the comparison table"
        );

        assert_eq!(
            model_keys(&kept),
            vec!["pi - sonnet".to_string()],
            "an MMLU-only model is not selectable"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// GPQA, MMLU-Pro and AIME questions must not show up as comparison rows:
    /// each QA category ranks on its own accuracy page, and a model that ran
    /// nothing but QA questions must not be offered in the model pickers. MMLU
    /// stays excluded as well (the test above is the unmodified regression
    /// proof); this test covers the three new categories through the same
    /// `is_qa()` filter.
    #[test]
    fn qa_results_are_excluded_from_comparison() {
        let dir = std::env::temp_dir().join(format!(
            "compare-ignore-qa-{}-{}",
            std::process::id(),
            std::time::UNIX_EPOCH
                .elapsed()
                .map(|d| d.subsec_nanos())
                .unwrap_or(0)
        ));
        // Exercism result written before categories existed (no "category" key).
        write_result(
            &dir.join("pi-sonnet"),
            "result_pi_rust_leap.json",
            &result_json("leap", "rust", "sonnet", None),
        );
        // One result per new QA category for the same model, each nested
        // under its category directory like every QA run.
        write_result(
            &dir.join("direct-sonnet").join("gpqa"),
            "result_direct_organic_chemistry_organic_chemistry-017.json",
            &result_json(
                "organic_chemistry-017",
                "organic_chemistry",
                "sonnet",
                Some("gpqa"),
            ),
        );
        write_result(
            &dir.join("direct-sonnet").join("mmlupro"),
            "result_direct_math_math-4211.json",
            &result_json("math-4211", "math", "sonnet", Some("mmlupro")),
        );
        write_result(
            &dir.join("direct-sonnet").join("aime"),
            "result_direct_2025_2025-i-07.json",
            &result_json("2025-i-07", "2025", "sonnet", Some("aime")),
        );
        // An MMLU question for the same model: the pre-QA exclusion still
        // holds through the widened filter.
        write_result(
            &dir.join("direct-sonnet").join("mmlu"),
            "result_direct_astronomy_college_biology-0001.json",
            &result_json(
                "college_biology-0001",
                "college_biology",
                "sonnet",
                Some("mmlu"),
            ),
        );
        // A model whose only results are QA questions.
        write_result(
            &dir.join("direct-qa-only").join("gpqa"),
            "result_direct_physics_physics-001.json",
            &result_json("physics-001", "physics", "qa-only", Some("gpqa")),
        );

        let service = ResultService::empty(dir.clone());
        service.load_all_results();
        let all = service.list_individual_results(None, None, None, None, false, None);
        assert_eq!(all.len(), 6, "fixture: every family loads");

        let kept = comparable_results(all.clone(), None);
        let kept_rows: Vec<(&str, &str)> = kept
            .iter()
            .map(|r| (r.model.as_str(), r.exercise.as_str()))
            .collect();
        assert_eq!(
            kept_rows,
            vec![("sonnet", "leap")],
            "only the Exercism result reaches the comparison table"
        );

        assert_eq!(
            model_keys(&kept),
            vec!["pi - sonnet".to_string()],
            "a QA-only model is not selectable"
        );

        // Each QA category string selects no comparison rows at all (the same
        // `Some(_) => false` arm as an unknown category): QA categories are
        // excluded, never offered as a comparison view.
        for category in ["gpqa", "mmlupro", "aime", "mmlu"] {
            let kept_for = comparable_results(all.clone(), Some(category));
            assert!(
                kept_for.is_empty(),
                "category={category} must keep nothing in the Exercism comparison"
            );
        }

        std::fs::remove_dir_all(&dir).ok();
    }
}
