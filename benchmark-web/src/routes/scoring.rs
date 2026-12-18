//! Scoring routes - visualization and ranking of benchmark results.

use super::{AppState, TemplateEngine};
use axum::extract::Query;
use axum::routing::get;
use axum::Extension;
use axum::Json;
use axum::Router;
use serde::{Deserialize, Serialize};
#[derive(Debug, Deserialize)]
pub struct ScoreFilterQuery {
    pub language: Option<String>,
    pub agent: Option<String>,
    pub quick: Option<bool>,
    /// Scoring category: `exercism` (default), `aoc2015`, or `sweb`.
    pub category: Option<String>,
}

/// Normalize a category query value to the scoring category key:
/// `None` is Exercism, `Some("aoc2015")` and `Some("sweb")` are their own
/// categories. Anything unrecognized falls back to Exercism.
pub(crate) fn normalize_score_category(category: Option<&str>) -> Option<&'static str> {
    match category.map(str::trim).map(str::to_ascii_lowercase) {
        Some(ref c) if c == "aoc2015" || c == "aoc" => Some("aoc2015"),
        Some(ref c) if c == "sweb" || c == "swe-bench" || c == "swebench" => Some("sweb"),
        _ => None,
    }
}

/// The label shown in the category selector for the normalized category.
pub(crate) fn score_category_label(category: Option<&str>) -> &'static str {
    match category {
        Some("aoc2015") => "AoC 2015",
        Some("sweb") => "SWE-bench Lite",
        _ => "Exercism",
    }
}

#[derive(Debug, Serialize)]
pub struct ScoredResultsResponse {
    pub results: Vec<ScoredResultView>,
    pub total: usize,
    pub filters: ScoreFilters,
}

#[derive(Debug, Serialize)]
pub struct ScoredResultView {
    pub agent: String,
    pub model: String,
    pub language: String,
    pub exercise: String,
    pub success: bool,
    pub success_rate: f64,
    pub speed_score: f64,
    pub token_score: f64,
    pub composite_score: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_time_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_time_seconds: Option<f64>,
    pub output_tokens: u64,
    pub input_chars: u64,
    pub output_chars: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens_per_sec: Option<f64>,
    pub detail_url: String,
}

#[derive(Debug, Serialize)]
pub struct ModelScoresResponse {
    pub scores: Vec<ModelScoreView>,
    pub filters: ScoreFilters,
}

#[derive(Debug, Serialize)]
pub struct ModelScoreView {
    pub name: String,
    /// Passed every expected exercise, which ranks it above every model that did
    /// not. `avg_composite_score` is compared within a tier only.
    pub perfect: bool,
    pub avg_composite_score: f64,
    pub avg_success_rate: f64,
    pub avg_speed_score: f64,
    pub avg_token_score: f64,
    /// Wall-clock across every attempt, failures included.
    pub total_duration: f64,
    pub total_duration_formatted: String,
    pub total_model_time: f64,
    pub total_model_time_formatted: String,
    pub total_tool_time: f64,
    pub total_tool_time_formatted: String,
    pub total_tokens: u64,
    pub total_chars: u64,
    pub total_runs: u32,
}

#[derive(Debug, Serialize)]
pub struct ScoreFilters {
    pub language: Option<String>,
    pub agent: Option<String>,
    pub quick_only: bool,
    /// Normalized scoring category (`"exercism"`, `"aoc2015"`, `"sweb"`).
    pub category: String,
}

/// Scoring dashboard page: /scoring
pub async fn scoring_dashboard(
    Extension(state): Extension<AppState>,
    Extension(templates): Extension<TemplateEngine>,
    Query(params): Query<ScoreFilterQuery>,
) -> axum::response::Html<String> {
    let scored_results = state.service.calculate_scores(
        params.language.as_deref(),
        params.agent.as_deref(),
        None,
        None,
        params.quick.unwrap_or(false),
        normalize_score_category(params.category.as_deref()),
    );

    // Sort by composite score descending
    let mut sorted_results = scored_results.clone();
    sorted_results.sort_by(|a, b| {
        b.composite_score
            .partial_cmp(&a.composite_score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    // In rank order already: perfect tier first, then composite. Sorting by
    // composite alone here would put a fast model that failed exercises above a
    // flawless one, which is the guarantee the tier exists to keep.
    let model_scores = state.service.get_model_scores(
        params.language.as_deref(),
        params.agent.as_deref(),
        params.quick.unwrap_or(false),
        normalize_score_category(params.category.as_deref()),
    );

    let mut ctx = tera::Context::new();
    ctx.insert("title", &"Scoring Dashboard");
    ctx.insert("results", &sorted_results);
    ctx.insert("model_scores", &model_scores);
    ctx.insert("total_results", &sorted_results.len());
    ctx.insert("filter_language", &params.language);
    ctx.insert("filter_agent", &params.agent);
    ctx.insert("filter_quick", &params.quick.unwrap_or(false));
    ctx.insert(
        "filter_category",
        &score_category_label(normalize_score_category(params.category.as_deref())),
    );
    ctx.insert(
        "category",
        &normalize_score_category(params.category.as_deref()).unwrap_or("exercism"),
    );

    axum::response::Html(templates.render("scoring.tera", &ctx))
}

/// Get scored results as JSON API
pub async fn get_scored_results(
    Extension(state): Extension<AppState>,
    Query(params): Query<ScoreFilterQuery>,
) -> Json<ScoredResultsResponse> {
    let results = state.service.calculate_scores(
        params.language.as_deref(),
        params.agent.as_deref(),
        None,
        None,
        params.quick.unwrap_or(false),
        normalize_score_category(params.category.as_deref()),
    );

    // Sort by composite score descending
    let mut sorted = results.clone();
    sorted.sort_by(|a, b| {
        b.composite_score
            .partial_cmp(&a.composite_score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let total = sorted.len();

    Json(ScoredResultsResponse {
        results: sorted
            .into_iter()
            .map(|r| ScoredResultView {
                agent: r.agent,
                model: r.model,
                language: r.language,
                exercise: r.exercise,
                success: r.success,
                success_rate: r.success_rate,
                speed_score: r.speed_score,
                token_score: r.token_score,
                composite_score: r.composite_score,
                duration: r.duration,
                duration_seconds: r.duration_seconds,
                model_time: r.model_time,
                model_time_seconds: r.model_time_seconds,
                tool_time: r.tool_time,
                tool_time_seconds: r.tool_time_seconds,
                output_tokens: r.output_tokens,
                input_chars: r.input_chars,
                output_chars: r.output_chars,
                tokens_per_sec: r.tokens_per_sec,
                detail_url: r.detail_url,
            })
            .collect(),
        total,
        filters: ScoreFilters {
            language: params.language,
            agent: params.agent,
            quick_only: params.quick.unwrap_or(false),
            category: normalize_score_category(params.category.as_deref())
                .unwrap_or("exercism")
                .to_string(),
        },
    })
}

/// Get model scores as JSON API
pub async fn get_model_scores(
    Extension(state): Extension<AppState>,
    Query(params): Query<ScoreFilterQuery>,
) -> Json<ModelScoresResponse> {
    // In rank order already; see `scoring_dashboard`.
    let scores = state.service.get_model_scores(
        params.language.as_deref(),
        params.agent.as_deref(),
        params.quick.unwrap_or(false),
        normalize_score_category(params.category.as_deref()),
    );

    Json(ModelScoresResponse {
        scores: scores
            .into_iter()
            .map(|s| ModelScoreView {
                name: s.name,
                perfect: s.perfect,
                avg_composite_score: s.avg_composite_score,
                avg_success_rate: s.avg_success_rate,
                avg_speed_score: s.avg_speed_score,
                avg_token_score: s.avg_token_score,
                total_duration: s.total_duration,
                total_duration_formatted: s.total_duration_formatted,
                total_model_time: s.total_model_time,
                total_model_time_formatted: s.total_model_time_formatted,
                total_tool_time: s.total_tool_time,
                total_tool_time_formatted: s.total_tool_time_formatted,
                total_tokens: s.total_tokens,
                total_chars: s.total_chars,
                total_runs: s.total_runs,
            })
            .collect(),
        filters: ScoreFilters {
            language: params.language,
            agent: params.agent,
            quick_only: params.quick.unwrap_or(false),
            category: normalize_score_category(params.category.as_deref())
                .unwrap_or("exercism")
                .to_string(),
        },
    })
}

/// Register scoring routes.
pub fn register(app: Router<()>) -> Router<()> {
    app.route("/scoring", get(scoring_dashboard))
        .route("/api/scored-results", get(get_scored_results))
        .route("/api/model-scores", get(get_model_scores))
}
