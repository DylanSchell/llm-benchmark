//! Results routes - mirrors Java ResultsController.java
//! REST API for results browsing and statistics.

use super::{AppState, TemplateEngine};
use axum::extract::{Path, Query};
use axum::routing::get;
use axum::Extension;
use axum::Json;
use axum::Router;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

// =============================================================================
// Request/Response types
// =============================================================================

#[derive(Debug, Deserialize)]
pub struct StatsQuery {
    pub language: Option<String>,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub exercise: Option<String>,
    /// Benchmark category (e.g. `aoc2015`). Empty = all categories.
    pub category: Option<String>,
    #[serde(alias = "quick", default)]
    pub quick_only: bool,
    /// 1-based page of the results table. Out-of-range values clamp.
    #[serde(default)]
    pub page: Option<u32>,
    /// Sort column; see `SORT_KEYS`. Unknown values fall back to `timestamp`.
    #[serde(default)]
    pub sort: Option<String>,
    /// `asc` or `desc` (default per column; see `default_order`).
    #[serde(default)]
    pub order: Option<String>,
}

impl StatsQuery {
    /// Convert empty string query params to None ("all" selection).
    pub fn cleaned(&self) -> StatsQuery {
        StatsQuery {
            language: self.language.as_ref().filter(|s| !s.is_empty()).cloned(),
            agent: self.agent.as_ref().filter(|s| !s.is_empty()).cloned(),
            model: self.model.as_ref().filter(|s| !s.is_empty()).cloned(),
            exercise: self.exercise.as_ref().filter(|s| !s.is_empty()).cloned(),
            category: self.category.as_ref().filter(|s| !s.is_empty()).cloned(),
            quick_only: self.quick_only,
            page: self.page,
            sort: self.sort.as_ref().filter(|s| !s.is_empty()).cloned(),
            order: self.order.as_ref().filter(|s| !s.is_empty()).cloned(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct TableFragmentQuery {
    pub language: Option<String>,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub exercise: Option<String>,
    pub category: Option<String>,
    #[serde(default)]
    pub quick_only: bool,
}

#[derive(Debug, Serialize)]
pub struct ResultsTable {
    pub results: Vec<HashMap<String, String>>,
    pub total: usize,
}

// =============================================================================
// Helpers
// =============================================================================

/// Rows per page of the results table.
///
/// The table used to render every result in one response — ~20k rows, tens of MB
/// of HTML, built while the cache already held most of the pod's memory budget.
/// Pagination bounds both the response and the render.
const PAGE_SIZE: usize = 200;

/// Sortable columns of the results table, as accepted by the `sort` query param.
const SORT_KEYS: &[&str] = &[
    "timestamp",
    "agent",
    "model",
    "category",
    "language",
    "exercise",
    "duration",
    "model_time",
    "tool_time",
    "grading",
    "success",
    "tokens",
    "tps",
];

/// Default direction when a column is first clicked: newest and best-performing
/// first (desc) for timestamp/tokens/tps/success, fastest and alphabetical first
/// (asc) for the time columns and text columns.
fn default_order(key: &str) -> &'static str {
    match key {
        "timestamp" | "success" | "tokens" | "tps" => "desc",
        _ => "asc",
    }
}

fn cmp_str(a: &str, b: &str, asc: bool) -> std::cmp::Ordering {
    let ord = a.to_lowercase().cmp(&b.to_lowercase());
    if asc {
        ord
    } else {
        ord.reverse()
    }
}

/// Numeric ordering over optional values; `None` sorts last in both directions.
fn cmp_opt(a: Option<f64>, b: Option<f64>, asc: bool) -> std::cmp::Ordering {
    match (a, b) {
        (Some(x), Some(y)) => {
            let ord = x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal);
            if asc {
                ord
            } else {
                ord.reverse()
            }
        }
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

/// Sort the full result list by a table column.
///
/// Sorting happens server-side *before* pagination: with a paginated table the
/// old client-side DOM sort could only ever reorder the current page.
fn sort_individual_results(
    results: &mut [crate::services::result_service::IndividualResult],
    key: &str,
    asc: bool,
) {
    match key {
        "agent" => results.sort_by(|a, b| cmp_str(&a.agent, &b.agent, asc)),
        "model" => results.sort_by(|a, b| cmp_str(&a.model, &b.model, asc)),
        "category" => results.sort_by(|a, b| cmp_str(&a.category, &b.category, asc)),
        "language" => results.sort_by(|a, b| cmp_str(&a.language, &b.language, asc)),
        "exercise" => results.sort_by(|a, b| cmp_str(&a.exercise, &b.exercise, asc)),
        "duration" => results.sort_by(|a, b| cmp_opt(a.sort_duration, b.sort_duration, asc)),
        "model_time" => results.sort_by(|a, b| cmp_opt(a.sort_model_time, b.sort_model_time, asc)),
        "tool_time" => results.sort_by(|a, b| cmp_opt(a.sort_tool_time, b.sort_tool_time, asc)),
        "grading" => results.sort_by(|a, b| {
            cmp_opt(
                a.grading_duration_ms.map(|ms| ms as f64),
                b.grading_duration_ms.map(|ms| ms as f64),
                asc,
            )
        }),
        "success" => results.sort_by(|a, b| {
            cmp_opt(
                Some(a.success as u8 as f64),
                Some(b.success as u8 as f64),
                asc,
            )
        }),
        "tokens" => results.sort_by(|a, b| {
            cmp_opt(
                Some(a.total_tokens as f64),
                Some(b.total_tokens as f64),
                asc,
            )
        }),
        "tps" => results.sort_by(|a, b| cmp_opt(a.tokens_per_sec, b.tokens_per_sec, asc)),
        // "timestamp" falls through: the service already orders by timestamp desc;
        // ascending reverses that order.
        _ => {
            if !asc {
                return;
            }
            results.sort_by(|a, b| cmp_opt(a.timestamp_epoch, b.timestamp_epoch, true));
        }
    }
}

/// Rebuild a `/results` href from the active filters plus the given overrides, so
/// sort headers and pagination links never drop the current filter selection.
fn results_href(q: &StatsQuery, overrides: &[(&str, String)]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let add = |k: &str, v: &str, parts: &mut Vec<String>| {
        if !v.is_empty() {
            parts.push(format!("{k}={}", urlencoding::encode(v)));
        }
    };
    add("category", q.category.as_deref().unwrap_or(""), &mut parts);
    add("language", q.language.as_deref().unwrap_or(""), &mut parts);
    add("agent", q.agent.as_deref().unwrap_or(""), &mut parts);
    add("model", q.model.as_deref().unwrap_or(""), &mut parts);
    add("exercise", q.exercise.as_deref().unwrap_or(""), &mut parts);
    if q.quick_only {
        parts.push("quick=true".to_string());
    }
    for (k, v) in overrides {
        add(k, v, &mut parts);
    }
    if parts.is_empty() {
        "/results".to_string()
    } else {
        format!("/results?{}", parts.join("&"))
    }
}

fn result_to_map(r: &crate::services::result_service::IndividualResult) -> HashMap<String, String> {
    let mut map = HashMap::new();
    map.insert("filename".to_string(), r.filename.clone());
    map.insert("detail_url".to_string(), r.detail_url.clone());
    map.insert("trace_url".to_string(), r.trace_url.clone());
    map.insert("agent".to_string(), r.agent.clone());
    map.insert("language".to_string(), r.language.clone());
    map.insert("model".to_string(), r.model.clone());
    map.insert("exercise".to_string(), r.exercise.clone());
    map.insert("success".to_string(), r.success.to_string());
    map.insert(
        "timestamp".to_string(),
        r.timestamp.clone().unwrap_or_default(),
    );
    map.insert(
        "timestamp_epoch".to_string(),
        r.timestamp_epoch.map(|e| e.to_string()).unwrap_or_default(),
    );
    map.insert("has_trace_file".to_string(), r.has_trace_file.to_string());
    map.insert("category".to_string(), r.category.clone());
    map.insert(
        "duration".to_string(),
        r.duration.clone().unwrap_or_default(),
    );
    map.insert(
        "model_time".to_string(),
        r.model_time.clone().unwrap_or_default(),
    );
    map.insert(
        "tool_time".to_string(),
        r.tool_time.clone().unwrap_or_default(),
    );
    map.insert("model_time_ms".to_string(), r.model_time_ms.to_string());
    map.insert("tool_time_ms".to_string(), r.tool_time_ms.to_string());
    // Grading phase timing — present only on phased runs; absent (not "-") when
    // the result never measured grading separately.
    if let Some(ref gt) = r.grading_time {
        map.insert("grading_time".to_string(), gt.clone());
    }
    if let Some(ms) = r.grading_duration_ms {
        map.insert("grading_time_ms".to_string(), ms.to_string());
    }
    map
}

// =============================================================================
// Handlers
// =============================================================================

/// Results page.
pub async fn results_page(
    Extension(state): Extension<AppState>,
    Extension(templates): Extension<TemplateEngine>,
    Query(params): Query<StatsQuery>,
) -> impl axum::response::IntoResponse {
    let q = params.cleaned();
    let category = q.category.as_deref();
    let stats = state.service.get_statistics_by_category(
        category,
        q.language.as_deref(),
        q.agent.as_deref(),
        q.model.as_deref(),
        q.exercise.as_deref(),
        q.quick_only,
    );
    let mut results = state.service.list_individual_results_by_category(
        category,
        q.language.as_deref(),
        q.agent.as_deref(),
        q.model.as_deref(),
        q.exercise.as_deref(),
        q.quick_only,
    );

    // Server-side sort over the full list, then paginate: the rendered page and
    // the sort must agree, and the response must stay bounded.
    let sort = q
        .sort
        .as_deref()
        .filter(|s| SORT_KEYS.contains(s))
        .unwrap_or("timestamp")
        .to_string();
    let ascending = match q.order.as_deref() {
        Some("asc") => true,
        Some("desc") => false,
        _ => default_order(&sort) == "asc",
    };
    sort_individual_results(&mut results, &sort, ascending);

    let total = results.len();
    let page_count = if total == 0 {
        1
    } else {
        total.div_ceil(PAGE_SIZE)
    };
    let page = q.page.unwrap_or(1).clamp(1, page_count as u32) as usize;
    let start = (page - 1) * PAGE_SIZE;
    let page_results: Vec<_> = results.iter().skip(start).take(PAGE_SIZE).collect();

    // Sort-header links: clicking the active column toggles its direction, any
    // other column sorts by its default direction. Both reset to page 1.
    let mut sort_links: HashMap<&str, String> = HashMap::new();
    for key in SORT_KEYS {
        let order = if *key == sort {
            if ascending {
                "desc"
            } else {
                "asc"
            }
        } else {
            default_order(key)
        };
        sort_links.insert(
            key,
            results_href(
                &q,
                &[("sort", key.to_string()), ("order", order.to_string())],
            ),
        );
    }
    let order_str = if ascending { "asc" } else { "desc" };

    // Pagination links keep the current sort and filters.
    let page_override = |p: usize| ("page", p.to_string());
    let prev_href = (page > 1).then(|| {
        results_href(
            &q,
            &[
                ("sort", sort.clone()),
                ("order", order_str.to_string()),
                page_override(page - 1),
            ],
        )
    });
    let next_href = (page < page_count).then(|| {
        results_href(
            &q,
            &[
                ("sort", sort.clone()),
                ("order", order_str.to_string()),
                page_override(page + 1),
            ],
        )
    });
    // A window of up to five pages around the current one.
    let window_start = page.saturating_sub(2).max(1);
    let window_end = (window_start + 4).min(page_count);
    let page_links: Vec<(usize, String)> = (window_start..=window_end)
        .map(|p| {
            (
                p,
                results_href(
                    &q,
                    &[
                        ("sort", sort.clone()),
                        ("order", order_str.to_string()),
                        page_override(p),
                    ],
                ),
            )
        })
        .collect();

    let models = state.service.get_models();
    let languages = state.service.get_languages();
    let exercises = state.service.get_exercises(q.language.as_deref());
    let categories = state.service.get_categories();

    let mut ctx = tera::Context::new();
    ctx.insert("title", &"Results");
    ctx.insert("stats", &stats);
    ctx.insert("individual_results", &page_results);
    ctx.insert("models", &models);
    ctx.insert("languages", &languages);
    ctx.insert("exercises", &exercises);
    ctx.insert("categories", &categories);
    ctx.insert("filter_language", &q.language.as_deref().unwrap_or(""));
    ctx.insert("filter_agent", &q.agent.as_deref().unwrap_or(""));
    ctx.insert("filter_model", &q.model.as_deref().unwrap_or(""));
    ctx.insert("filter_exercise", &q.exercise.as_deref().unwrap_or(""));
    ctx.insert("filter_category", category.unwrap_or(""));
    ctx.insert("filter_quick", &q.quick_only);
    ctx.insert("total", &total);
    ctx.insert("page", &page);
    ctx.insert("page_count", &page_count);
    ctx.insert("sort_key", &sort);
    ctx.insert("sort_order", &order_str);
    ctx.insert("sort_links", &sort_links);
    ctx.insert("prev_href", &prev_href);
    ctx.insert("next_href", &next_href);
    ctx.insert("page_links", &page_links);

    axum::response::Html(templates.render("results.tera", &ctx))
}

/// API endpoint for the results list.
pub async fn get_results_api(
    Extension(state): Extension<AppState>,
    Query(params): Query<StatsQuery>,
) -> Json<ResultsTable> {
    let q = params.cleaned();
    let results = state.service.list_individual_results_by_category(
        q.category.as_deref(),
        q.language.as_deref(),
        q.agent.as_deref(),
        q.model.as_deref(),
        q.exercise.as_deref(),
        q.quick_only,
    );
    let result_maps: Vec<HashMap<String, String>> = results.iter().map(result_to_map).collect();
    Json(ResultsTable {
        results: result_maps,
        total: results.len(),
    })
}

/// Get results by language/exercise: /results/{lang}/{ex}
pub async fn get_results_by_lang_ex(
    Extension(state): Extension<AppState>,
    Path((lang, ex)): Path<(String, String)>,
) -> Json<Vec<HashMap<String, String>>> {
    let results = state
        .service
        .list_individual_results(Some(&lang), None, None, Some(&ex), false);
    let result_maps: Vec<HashMap<String, String>> = results
        .iter()
        .map(|r| {
            let mut map = HashMap::new();
            map.insert("filename".to_string(), r.filename.clone());
            map.insert("detail_url".to_string(), r.detail_url.clone());
            map.insert("agent".to_string(), r.agent.clone());
            map.insert("model".to_string(), r.model.clone());
            map.insert("success".to_string(), r.success.to_string());
            map.insert(
                "timestamp".to_string(),
                r.timestamp.clone().unwrap_or_default(),
            );
            map
        })
        .collect();
    Json(result_maps)
}

/// API endpoint: /results/api/{agent}/{lang}/{ex}
pub async fn get_results_api_agent_lang_ex(
    Extension(state): Extension<AppState>,
    Path((_agent, lang, ex)): Path<(String, String, String)>,
) -> Json<Vec<HashMap<String, String>>> {
    let results =
        state
            .service
            .list_individual_results(Some(&lang), Some(&_agent), None, Some(&ex), false);
    let result_maps: Vec<HashMap<String, String>> = results
        .iter()
        .map(|r| {
            let mut map = HashMap::new();
            map.insert("filename".to_string(), r.filename.clone());
            map.insert("detail_url".to_string(), r.detail_url.clone());
            map.insert("model".to_string(), r.model.clone());
            map.insert("success".to_string(), r.success.to_string());
            map.insert(
                "timestamp".to_string(),
                r.timestamp.clone().unwrap_or_default(),
            );
            map
        })
        .collect();
    Json(result_maps)
}

/// Get aggregate statistics: /results/api/stats
pub async fn get_stats(
    Extension(state): Extension<AppState>,
    Query(params): Query<StatsQuery>,
) -> Json<crate::services::result_service::Statistics> {
    let q = params.cleaned();
    let stats = state.service.get_statistics_by_category(
        q.category.as_deref(),
        q.language.as_deref(),
        q.agent.as_deref(),
        q.model.as_deref(),
        q.exercise.as_deref(),
        q.quick_only,
    );
    Json(stats)
}

/// Results table fragment (for HTMX): /results/table-fragment
pub async fn table_fragment(
    Extension(state): Extension<AppState>,
    Query(params): Query<TableFragmentQuery>,
) -> Json<ResultsTable> {
    let results = state.service.list_individual_results_by_category(
        params.category.as_deref(),
        params.language.as_deref(),
        params.agent.as_deref(),
        params.model.as_deref(),
        params.exercise.as_deref(),
        params.quick_only,
    );
    let result_maps: Vec<HashMap<String, String>> = results.iter().map(result_to_map).collect();
    Json(ResultsTable {
        results: result_maps,
        total: results.len(),
    })
}

// =============================================================================
// Router
// =============================================================================

/// Register results routes.
pub fn register(app: Router<()>) -> Router<()> {
    app.route("/results", get(results_page))
        .route("/results/api/results", get(get_results_api))
        // More specific routes must come before parameterized ones
        .route(
            "/results/{agent}/{dir}/{lang}/{ex}/trace",
            get(super::result::result_detail_trace),
        )
        .route(
            "/results/{agent}/{dir}/{lang}/{ex}",
            get(super::result::result_detail_page),
        )
        .route("/results/{lang}/{ex}", get(get_results_by_lang_ex))
        .route(
            "/results/api/{agent}/{lang}/{ex}",
            get(get_results_api_agent_lang_ex),
        )
        .route("/results/api/stats", get(get_stats))
        .route("/results/table-fragment", get(table_fragment))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::result_service::ResultService;

    fn query(category: Option<&str>, language: Option<&str>, quick: bool) -> StatsQuery {
        StatsQuery {
            language: language.map(str::to_string),
            agent: None,
            model: None,
            exercise: None,
            category: category.map(str::to_string),
            quick_only: quick,
            page: None,
            sort: None,
            order: None,
        }
    }

    /// Sort headers and pagination links must never drop the active filter
    /// selection, and must percent-encode values (models contain `/`).
    #[test]
    fn results_href_preserves_filters_and_appends_overrides() {
        let q = query(Some("aoc2015"), Some("rust"), true);
        let href = results_href(
            &q,
            &[
                ("sort", "duration".to_string()),
                ("order", "asc".to_string()),
            ],
        );
        assert_eq!(
            href,
            "/results?category=aoc2015&language=rust&quick=true&sort=duration&order=asc"
        );

        // No filters at all: a bare path, with only the overrides attached.
        let bare = query(None, None, false);
        assert_eq!(
            results_href(&bare, &[("page", "2".to_string())]),
            "/results?page=2"
        );
        assert_eq!(results_href(&bare, &[]), "/results");

        // A model with a slash stays one (encoded) segment.
        let q = StatsQuery {
            model: Some("desktop/splash-qwen4-35b".to_string()),
            ..query(None, None, false)
        };
        assert!(results_href(&q, &[("page", "3".to_string())])
            .contains("model=desktop%2Fsplash-qwen4-35b"));
    }

    /// The table is paginated, so sorting must happen over the full list before
    /// the slice — and in both directions, with missing numerics last.
    #[test]
    fn sorting_covers_every_table_column_in_both_directions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let run_dir = dir.path().join("pi-m1");
        std::fs::create_dir_all(&run_dir).unwrap();
        for (exercise, duration, end, grading_ms) in [
            ("ex-a", 10.0, "2026-01-01T00:00:00Z", Some(10_000)),
            ("ex-b", 5.0, "2026-01-02T00:00:00Z", Some(50_000)),
            ("ex-c", 30.0, "2026-01-03T00:00:00Z", None),
        ] {
            let grading_field = match grading_ms {
                Some(ms) => format!(r#", "grading_duration_ms": {ms}"#),
                None => String::new(),
            };
            std::fs::write(
                run_dir.join(format!("result_pi_rust_{exercise}.json")),
                format!(
                    r#"{{"exerciseName": "{exercise}", "language": "rust", "success": true,
                        "exitCode": 0, "duration": {duration}, "model": "m1",
                        "startTime": "{end}", "endTime": "{end}"{grading_field}}}"#
                ),
            )
            .unwrap();
        }
        let service = ResultService::empty(dir.path().to_path_buf());
        service.load_all_results();

        let mut results = service.list_individual_results(None, None, None, None, false, None);
        assert_eq!(results.len(), 3);
        // Default order: newest first.
        assert_eq!(
            results
                .iter()
                .map(|r| r.exercise.as_str())
                .collect::<Vec<_>>(),
            vec!["ex-c", "ex-b", "ex-a"]
        );

        sort_individual_results(&mut results, "duration", true);
        assert_eq!(
            results
                .iter()
                .map(|r| r.exercise.as_str())
                .collect::<Vec<_>>(),
            vec!["ex-b", "ex-a", "ex-c"],
            "fastest first when ascending"
        );
        sort_individual_results(&mut results, "duration", false);
        assert_eq!(
            results
                .iter()
                .map(|r| r.exercise.as_str())
                .collect::<Vec<_>>(),
            vec!["ex-c", "ex-a", "ex-b"],
            "slowest first when descending"
        );

        sort_individual_results(&mut results, "timestamp", true);
        assert_eq!(
            results
                .iter()
                .map(|r| r.exercise.as_str())
                .collect::<Vec<_>>(),
            vec!["ex-a", "ex-b", "ex-c"],
            "timestamp ascending reverses the service default"
        );

        sort_individual_results(&mut results, "model", true);
        assert_eq!(results.len(), 3, "a uniform column keeps every row");

        // Grading time sorts on the raw duration; results without one go last.
        sort_individual_results(&mut results, "grading", true);
        assert_eq!(
            results
                .iter()
                .map(|r| r.exercise.as_str())
                .collect::<Vec<_>>(),
            vec!["ex-a", "ex-b", "ex-c"],
            "10s before 50s, and the unmeasured result last"
        );
        sort_individual_results(&mut results, "grading", false);
        assert_eq!(
            results
                .iter()
                .map(|r| r.exercise.as_str())
                .collect::<Vec<_>>(),
            vec!["ex-b", "ex-a", "ex-c"],
            "descending flips the measured ones, None still last"
        );
    }

    /// The results template contract: the route's context (sort links, pagination
    /// state) must render — the macro resolves `sort_links[key]`, the active
    /// column shows its direction arrow, and the page window links correctly.
    #[test]
    fn the_results_template_renders_sort_links_and_pagination() {
        let engine =
            super::super::TemplateEngine::from_embedded().expect("embedded templates load");
        let ctx_value = serde_json::json!({
            "title": "Results",
            "stats": {
                "total_runs": 3, "total_exercises": 3, "successful_exercises": 2,
                "success_rate_formatted": "66.7",
                "total_duration_formatted": "45s",
                "wall_clock_duration_formatted": "30s",
                "category_stats": [], "language_stats": []
            },
            "individual_results": [{
                "agent": "pi", "model": "m1", "category": "polyglot", "language": "rust",
                "exercise": "ex-a", "success": true,
                "timestamp": "2026-01-01T00:00:00Z", "timestamp_epoch": 1767225600.0,
                "duration": "10s", "model_time": "8s", "tool_time": "2s",
                "uncached_input_tokens": 100, "cached_input_tokens": 0,
                "output_tokens": 50, "tokens_per_sec": 5.0,
                "detail_url": "/results/pi/m1/rust/ex-a",
                "trace_url": "/results/pi/m1/rust/ex-a/trace", "has_trace_file": true
            }],
            "models": ["m1"], "languages": ["rust"], "exercises": ["ex-a"],
            "categories": {"polyglot": "Exercism / Polyglot"},
            "filter_language": "", "filter_agent": "", "filter_model": "",
            "filter_exercise": "", "filter_category": "", "filter_quick": false,
            "total": 450, "page": 2, "page_count": 3,
            "sort_key": "duration", "sort_order": "asc",
            "sort_links": {
                "timestamp": "/results?sort=timestamp&order=desc",
                "agent": "/results?sort=agent&order=asc",
                "model": "/results?sort=model&order=asc",
                "category": "/results?sort=category&order=asc",
                "language": "/results?sort=language&order=asc",
                "exercise": "/results?sort=exercise&order=asc",
                "duration": "/results?sort=duration&order=desc",
                "model_time": "/results?sort=model_time&order=asc",
                "tool_time": "/results?sort=tool_time&order=asc",
                "grading": "/results?sort=grading&order=asc",
                "success": "/results?sort=success&order=desc",
                "tokens": "/results?sort=tokens&order=desc",
                "tps": "/results?sort=tps&order=desc"
            },
            "prev_href": "/results?sort=duration&order=asc&page=1",
            "next_href": "/results?sort=duration&order=asc&page=3",
            "page_links": [[1, "/results?page=1"], [2, "/results?page=2"], [3, "/results?page=3"]]
        });
        let ctx = tera::Context::from_value(ctx_value).expect("context from json");

        let html = engine
            .tera
            .render("results.tera", &ctx)
            .expect("results.tera must render with the route's context");

        // Row data renders.
        assert!(html.contains("ex-a"), "the result row must render");
        assert!(html.contains("450 results"), "the total must render");
        // The active sort column shows its direction; others show the neutral arrow.
        assert!(
            html.contains("/results?sort=duration&order=desc"),
            "clicking the active column must offer the opposite direction"
        );
        assert!(
            html.contains("&#x2191;"),
            "the ascending active column must show the up arrow"
        );
        assert!(
            html.contains("&#x2195;"),
            "inactive columns must show the neutral arrow"
        );
        // Pagination: prev/next plus the page window, current page marked active.
        assert!(
            html.contains("/results?sort=duration&order=asc&page=1"),
            "prev link must keep the sort and filters"
        );
        assert!(
            html.contains("/results?sort=duration&order=asc&page=3"),
            "next link must keep the sort and filters"
        );
        assert!(
            html.contains("btn-primary"),
            "the current page must be marked"
        );
    }
}
