//! GPQA routes — the accuracy ranking page (`/gpqa`) and its JSON API, plus
//! the direct-run form (`/run/gpqa`) and its scheduling endpoint.
//!
//! GPQA is a correctness benchmark, so this view ranks models by accuracy over
//! distinct completed GPQA Diamond questions (Wilson 95% CI included) and
//! nothing else: speed and token metrics belong to `/scoring`, side-by-side
//! runs to `/compare`, and GPQA stays out of both. The aggregation is the
//! generic QA ranking (`services::result_service::qa::qa_ranking`) reached
//! with `Category::Gpqa` — the same service the MMLU ranking uses with
//! `Category::Mmlu` — with the per-domain breakdown (the result's `language`)
//! and the dataset provenance notes the `/gpqa` page carries.
//!
//! The run side schedules `Category::Gpqa` queue items that the executor
//! answers with direct chat-completions calls — no agent, no sandbox. Unlike
//! MMLU there are no shots and no seed: the prompts are zero-shot CoT and the
//! choice shuffle is frozen at build time (pinned in `qa.lock.yaml`). The
//! pool is the full embedded 198 questions by default, with an optional
//! batch size (`n` form field): a number draws a stratified sample of that
//! size across the three domains at a pinned seed (reproducible); blank
//! schedules the full pool (see [`schedule_gpqa`]). The form's selectors are
//! the model, the batch size, the reasoning-effort (thinking) level
//! (issue #44), the per-run parallelism override and retry. See
//! `services::benchmark_executor::BenchmarkExecutor::execute_qa`.

use super::queue::FlexibleForm;
use super::{validate_qa_thinking_level, AppState, TemplateEngine};
use crate::services::queue_processor::MMLU_MAX_PARALLELISM;
use crate::services::result_service::qa::QaRanking;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// One ranked model in the JSON API response.
#[derive(Debug, Serialize)]
pub struct GpqaModelView {
    pub model: String,
    /// Distinct completed questions (the ranking denominator).
    pub questions: usize,
    pub correct: usize,
    /// correct / questions, in `[0, 1]`.
    pub accuracy: f64,
    pub ci_lower: f64,
    pub ci_upper: f64,
    /// `false` when below the eligibility floor: listed, unranked,
    /// "insufficient data".
    pub eligible: bool,
    pub rank: Option<usize>,
    pub domains: Vec<GpqaDomainView>,
}

/// One domain row of a model's breakdown (Biology / Chemistry / Physics —
/// the question's domain, recorded as the result's `language`).
#[derive(Debug, Serialize)]
pub struct GpqaDomainView {
    pub domain: String,
    pub questions: usize,
    pub correct: usize,
    pub accuracy: f64,
}

/// One row of the embedded pool's per-domain composition (the denominator
/// context for a model's domain breakdown: the full GPQA Diamond pool is
/// Biology 19 / Chemistry 93 / Physics 86).
#[derive(Debug, Serialize)]
pub struct GpqaPoolDomainView {
    pub domain: String,
    pub questions: usize,
}

/// JSON response for `/api/gpqa-ranking`.
#[derive(Debug, Serialize)]
pub struct GpqaRankingResponse {
    pub models: Vec<GpqaModelView>,
    /// The eligibility floor: distinct completed questions required to rank.
    pub min_questions: usize,
    pub ranked_count: usize,
    pub insufficient_count: usize,
}

impl GpqaRankingResponse {
    /// Map a generic QA ranking onto the GPQA wire response.
    ///
    /// `pub` so the ranking surface tests can drive this exact wire path.
    pub fn from_ranking(ranking: &QaRanking) -> Self {
        Self {
            models: ranking
                .models
                .iter()
                .map(|m| GpqaModelView {
                    model: m.model.clone(),
                    questions: m.questions,
                    correct: m.correct,
                    accuracy: m.accuracy,
                    ci_lower: m.ci_lower,
                    ci_upper: m.ci_upper,
                    eligible: m.eligible,
                    rank: m.rank,
                    domains: m
                        .groups
                        .iter()
                        .map(|g| GpqaDomainView {
                            domain: g.group.clone(),
                            questions: g.questions,
                            correct: g.correct,
                            accuracy: g.accuracy,
                        })
                        .collect(),
                })
                .collect(),
            min_questions: ranking.min_questions,
            ranked_count: ranking.ranked_count,
            insufficient_count: ranking.insufficient_count,
        }
    }
}

/// The embedded pool's per-domain composition, computed from the dataset at
/// request time (never hardcoded): Biology 19 / Chemistry 93 / Physics 86.
fn pool_domain_composition() -> Vec<GpqaPoolDomainView> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for q in benchmark_qa::gpqa::gpqa_questions() {
        *counts.entry(q.domain.as_str()).or_default() += 1;
    }
    let mut rows: Vec<GpqaPoolDomainView> = counts
        .into_iter()
        .map(|(domain, questions)| GpqaPoolDomainView {
            domain: domain.to_string(),
            questions,
        })
        .collect();
    rows.sort_by(|a, b| a.domain.cmp(&b.domain));
    rows
}

/// GPQA ranking page: /gpqa
pub async fn qa_dashboard(
    Extension(state): Extension<AppState>,
    Extension(templates): Extension<TemplateEngine>,
) -> axum::response::Html<String> {
    let ranking = state.service.get_gpqa_ranking();
    let response = GpqaRankingResponse::from_ranking(&ranking);

    let mut ctx = tera::Context::new();
    ctx.insert("title", &"GPQA Accuracy Ranking");
    // Pre-formatted view structs so the template stays presentation-only.
    ctx.insert("models", &response.models);
    ctx.insert("min_questions", &response.min_questions);
    ctx.insert("ranked_count", &response.ranked_count);
    ctx.insert("insufficient_count", &response.insufficient_count);
    ctx.insert("pool_domains", &pool_domain_composition());

    axum::response::Html(templates.render("qa-ranking.tera", &ctx))
}

/// Get the GPQA ranking as JSON: /api/gpqa-ranking
pub async fn get_gpqa_ranking(Extension(state): Extension<AppState>) -> Json<GpqaRankingResponse> {
    let ranking = state.service.get_gpqa_ranking();
    Json(GpqaRankingResponse::from_ranking(&ranking))
}

// =============================================================================
// Direct-run form and scheduling
// =============================================================================

/// GPQA run form page: /run/gpqa.
///
/// No agent selector: GPQA runs are direct chat-completions calls against
/// the model under test. The form carries the issue-#44 thinking-level
/// selector, whose Default ("") option is the selection — an unselected run
/// sends no `thinking_level` and stays byte-identical to a run from before
/// the field existed. No shots or seed either: the prompts are zero-shot CoT
/// and the choice shuffle is frozen at build time (`qa.lock.yaml`). The
/// form's selectors are the model, the optional batch size `n` (blank = the
/// full embedded pool; a number = a stratified sample across the three
/// domains at a pinned seed), the thinking level, the per-run parallelism
/// override and retry.
pub async fn run_gpqa_form(
    Extension(state): Extension<AppState>,
    Extension(templates): Extension<TemplateEngine>,
) -> impl axum::response::IntoResponse {
    let models = state.service.fetch_models().await.unwrap_or_default();
    let mut ctx = tera::Context::new();
    ctx.insert("title", &"Run GPQA Benchmark");
    ctx.insert("models", &models);
    ctx.insert(
        "question_pool_size",
        &benchmark_qa::gpqa::gpqa_questions().len(),
    );
    axum::response::Html(templates.render("run-gpqa.tera", &ctx))
}

/// Form payload for `/api/gpqa/queue/schedule`.
///
/// Deliberately smaller than the MMLU schedule payload: no `shots` (zero-shot
/// CoT always) and no `seed` (the choice shuffle is frozen at build time; there
/// is no runtime seed). The optional `n` asks for a stratified batch size;
/// blank (or absent) schedules the full embedded pool.
#[derive(Debug, Deserialize)]
pub struct ScheduleGpqaRequest {
    /// The model under test — the only question-set selector GPQA has.
    #[serde(default)]
    pub model: String,
    /// Optional batch size: blank (or absent) schedules the FULL embedded
    /// pool; a whole number `n` schedules a stratified sample of `n` questions
    /// spanning the three domains at a pinned seed (reproducible — the same
    /// `n` always draws the same subset). `0` and anything above the pool
    /// size are user-facing errors; `n` above the pool is rejected, not
    /// clamped.
    #[serde(default)]
    pub n: Option<String>,
    /// Optional per-run concurrency override for this GPQA batch: blank (or
    /// absent) inherits the global queue parallelism; a number in
    /// `1..=MMLU_MAX_PARALLELISM` runs the batch under its own batch-scoped
    /// semaphore, which may exceed the global limit.
    #[serde(default)]
    pub parallelism: Option<String>,
    /// Optional reasoning-effort level (issue #44): blank (or absent) leaves
    /// the run's inference request byte-identical to one without the field;
    /// one of [`QA_THINKING_LEVELS`] otherwise — anything else is a 400
    /// naming the field and the accepted values (see
    /// [`validate_qa_thinking_level`]).
    #[serde(default)]
    pub thinking_level: Option<String>,
    #[serde(default)]
    pub retry: bool,
}

/// The schedule parameters a form payload resolves to, after validation.
#[derive(Debug, PartialEq)]
struct ValidatedGpqaSchedule {
    model: String,
    /// The resolved batch size: `None` = the FULL embedded pool, `Some(n)` =
    /// the stratified sample of `n` questions.
    n: Option<usize>,
    parallelism: Option<u8>,
    retry: bool,
}

/// Validate a form payload into schedule parameters. The `Err` string is
/// user-facing (shown by the run form as-is), so every message names the
/// field and the accepted values.
fn validate_schedule(request: &ScheduleGpqaRequest) -> Result<ValidatedGpqaSchedule, String> {
    let model = request.model.trim().to_string();
    if model.is_empty() {
        return Err("model is required".to_string());
    }

    // The batch size arrives as form text: blank (or absent) schedules the
    // FULL embedded pool; anything else must parse into a whole number.
    let n = match request
        .n
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => None,
        Some(text) => {
            // The draw comes from the embedded pool: 0 is meaningless and
            // above the pool a hand-crafted payload would silently draw
            // duplicates at best — both are errors naming the field.
            let pool = benchmark_qa::gpqa::gpqa_questions().len();
            match text.parse::<usize>() {
                Ok(0) => return Err("n must be at least 1".to_string()),
                Ok(v) if v > pool => {
                    return Err(format!(
                        "n must not exceed the GPQA question pool ({pool} questions)"
                    ))
                }
                Ok(v) => Some(v),
                Err(_) => {
                    return Err(format!(
                        "n must be a whole number (e.g. 50), or blank for the full pool \u{2014} \
                         got {text:?}"
                    ))
                }
            }
        }
    };

    // The parallelism override arrives as form text: blank (or absent)
    // inherits the global queue parallelism; anything else must parse into
    // the allowed range. The override may exceed the global limit — that is
    // the point of it — so only the range bound applies here. (The bound is
    // the QA lane's shared limit, exported under its historical MMLU name.)
    let parallelism = match request
        .parallelism
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => None,
        Some(text) => match text.parse::<u8>() {
            Ok(p) if (1..=MMLU_MAX_PARALLELISM).contains(&p) => Some(p),
            _ => {
                return Err(format!(
                    "parallelism must be a number between 1 and {MMLU_MAX_PARALLELISM}, \
                     or blank to use the global limit"
                ))
            }
        },
    };

    Ok(ValidatedGpqaSchedule {
        model,
        n,
        parallelism,
        retry: request.retry,
    })
}

/// Schedule a GPQA run: /api/gpqa/queue/schedule.
///
/// Queues one direct item per question of the FULL embedded pool by default
/// (the choice shuffle is frozen at build time). An optional `n` form field
/// instead schedules a stratified subset of that many questions, drawn by
/// benchmark-qa's stratified sampler (grouped by the question's domain) at a
/// fixed seed: the same `n` always draws the same subset. The response echoes
/// the resolved selection (`n`, `null` = the full pool). The response carries
/// no seed: GPQA has no runtime seed (the recorded queue value is the
/// frozen-format placeholder the executor ignores), so there is nothing to
/// report or reproduce beyond the pool and the resolved subset.
///
/// The optional `thinking_level` field (issue #44) is recorded on every
/// queue item and echoed in the response (`null` = no level): the run's
/// chat-completions requests then carry it as `reasoning_effort`. An invalid
/// value is a real HTTP 400 naming the field and the accepted values; the
/// other fields keep the historical 200 + error-JSON shape.
pub async fn schedule_gpqa(
    Extension(state): Extension<AppState>,
    FlexibleForm(request): FlexibleForm<ScheduleGpqaRequest>,
) -> (StatusCode, Json<serde_json::Value>) {
    // The thinking-level field (issue #44) answers an invalid value with a
    // real HTTP 400 — the form's selector cannot produce one, so it only
    // arrives hand-crafted, and a silent 200 would hide it. Route validation
    // is the guard: a level is never silently dropped on the way to the
    // endpoint. Every other field keeps the historical 200 + error-JSON
    // shape below.
    let thinking_level = match validate_qa_thinking_level(request.thinking_level.as_deref()) {
        Ok(level) => level,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "status": "error",
                    "error": error,
                })),
            )
        }
    };

    let validated = match validate_schedule(&request) {
        Ok(validated) => validated,
        Err(error) => {
            return (
                StatusCode::OK,
                Json(serde_json::json!({
                    "status": "error",
                    "error": error,
                })),
            )
        }
    };

    let items = state.service.schedule_gpqa(
        validated.model,
        validated.retry,
        validated.parallelism,
        validated.n,
        thinking_level.clone(),
    );

    let items_map: Vec<HashMap<String, String>> = items.iter().map(gpqa_item_to_map).collect();
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "status": "scheduled",
            "count": items.len(),
            // The resolved batch size (null = the FULL embedded pool).
            "n": validated.n,
            // The per-run concurrency override in effect (null = global limit).
            // No seed key: GPQA has no runtime seed (see the handler docs).
            "parallelism": validated.parallelism,
            // The reasoning-effort level in effect (null = no level; the
            // request body then stays byte-identical).
            "thinking_level": thinking_level,
            "items": items_map,
        })),
    )
}

/// Map a GPQA queue item to a simple serializable shape (the same wire shape
/// the MMLU schedule endpoint reports).
fn gpqa_item_to_map(
    item: &crate::models::queue_item::BenchmarkQueueItem,
) -> HashMap<String, String> {
    let mut m = HashMap::new();
    m.insert("id".to_string(), item.id.clone());
    m.insert("agent".to_string(), item.agent_name.clone());
    m.insert("model".to_string(), item.model.clone());
    m.insert("exercise".to_string(), item.exercise.clone());
    m.insert("language".to_string(), item.language.clone());
    m.insert("status".to_string(), item.status.to_string());
    m.insert("category".to_string(), item.category.to_string());
    m
}

/// Register GPQA routes.
pub fn register(app: Router<()>) -> Router<()> {
    app.route("/gpqa", get(qa_dashboard))
        .route("/api/gpqa-ranking", get(get_gpqa_ranking))
        .route("/run/gpqa", get(run_gpqa_form))
        .route("/api/gpqa/queue/schedule", post(schedule_gpqa))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(parallelism: Option<&str>) -> ScheduleGpqaRequest {
        ScheduleGpqaRequest {
            model: "test-model".to_string(),
            n: None,
            parallelism: parallelism.map(str::to_string),
            thinking_level: None,
            retry: false,
        }
    }

    /// Blank (or absent) parallelism inherits the global queue parallelism;
    /// whitespace counts as blank, as the form sends it.
    #[test]
    fn blank_parallelism_inherits_global() {
        assert_eq!(validate_schedule(&request(None)).unwrap().parallelism, None);
        assert_eq!(
            validate_schedule(&request(Some(""))).unwrap().parallelism,
            None
        );
        assert_eq!(
            validate_schedule(&request(Some("   ")))
                .unwrap()
                .parallelism,
            None
        );
    }

    /// A numeric override is accepted in `1..=64` — and may sit above any
    /// global limit, which is the point of the override.
    #[test]
    fn numeric_parallelism_overrides_and_may_exceed_global() {
        assert_eq!(
            validate_schedule(&request(Some("4"))).unwrap().parallelism,
            Some(4)
        );
        assert_eq!(
            validate_schedule(&request(Some("64"))).unwrap().parallelism,
            Some(MMLU_MAX_PARALLELISM)
        );
    }

    /// Zero, above-range and unparsable parallelism values are rejected with
    /// a message naming the accepted range.
    #[test]
    fn parallelism_out_of_range_or_unparsable_is_rejected() {
        for bad in ["0", "65", "256", "abc", "-1", "1.5"] {
            let err = validate_schedule(&request(Some(bad))).unwrap_err();
            assert!(
                err.contains("parallelism"),
                "the message names the field for {bad:?}: {err}"
            );
        }
    }

    /// Model is required and trimmed; retry passes through.
    #[test]
    fn model_required_and_retry_passthrough() {
        let mut r = request(None);
        r.model = "   ".to_string();
        assert_eq!(validate_schedule(&r).unwrap_err(), "model is required");

        r = request(None);
        r.model = "  test-model  ".to_string();
        r.retry = true;
        let validated = validate_schedule(&r).unwrap();
        assert_eq!(validated.model, "test-model", "the model is trimmed");
        assert!(validated.retry, "retry passes through");
        assert_eq!(validated.parallelism, None);
        assert_eq!(validated.n, None);
    }

    /// Blank (or absent) `n` schedules the FULL embedded pool (`None`);
    /// whitespace counts as blank, as the form sends it.
    #[test]
    fn blank_n_schedules_the_full_pool() {
        assert_eq!(validate_schedule(&request(None)).unwrap().n, None);
        let mut r = request(None);
        r.n = Some(String::new());
        assert_eq!(validate_schedule(&r).unwrap().n, None);
        let mut r = request(None);
        r.n = Some("   ".to_string());
        assert_eq!(validate_schedule(&r).unwrap().n, None);
    }

    /// A normal whole number resolves to `Some(n)` — trimmed, as the form
    /// sends it.
    #[test]
    fn whole_number_n_resolves_to_the_sample_size() {
        let mut r = request(None);
        r.n = Some(" 50 ".to_string());
        assert_eq!(validate_schedule(&r).unwrap().n, Some(50));
        let pool = benchmark_qa::gpqa::gpqa_questions().len();
        let mut r = request(None);
        r.n = Some(pool.to_string());
        assert_eq!(
            validate_schedule(&r).unwrap().n,
            Some(pool),
            "exactly the pool size is accepted"
        );
    }

    /// `0`, unparsable and above-pool `n` values are rejected with messages
    /// naming the field (and, above the pool, the computed pool size).
    #[test]
    fn n_zero_unparsable_or_above_pool_is_rejected() {
        let mut r = request(None);
        r.n = Some("0".to_string());
        let err = validate_schedule(&r).unwrap_err();
        assert!(
            err.contains("n") && err.contains("at least 1"),
            "got: {err}"
        );

        for bad in ["abc", "-1", "1.5", "50 questions"] {
            let mut r = request(None);
            r.n = Some(bad.to_string());
            let err = validate_schedule(&r).unwrap_err();
            assert!(
                err.contains("n"),
                "the message names the field for {bad:?}: {err}"
            );
        }

        let pool = benchmark_qa::gpqa::gpqa_questions().len();
        let mut r = request(None);
        r.n = Some((pool + 1).to_string());
        let err = validate_schedule(&r).unwrap_err();
        assert!(err.contains("n"), "the message names the field: {err}");
        assert!(
            err.contains(&pool.to_string()),
            "the message names the computed pool size: {err}"
        );
    }

    /// Issue #44: the schedule payload parses the `thinking_level` form
    /// field; an absent field is `None` (the byte-identical default), a blank
    /// one is `Some("")` — both resolve to "no level" in validation.
    #[test]
    fn schedule_request_parses_the_thinking_level_field() {
        let parsed: ScheduleGpqaRequest =
            serde_urlencoded::from_str("model=m&thinking_level=high").unwrap();
        assert_eq!(parsed.thinking_level.as_deref(), Some("high"));

        let absent: ScheduleGpqaRequest = serde_urlencoded::from_str("model=m").unwrap();
        assert_eq!(absent.thinking_level, None);

        let blank: ScheduleGpqaRequest =
            serde_urlencoded::from_str("model=m&thinking_level=").unwrap();
        assert_eq!(blank.thinking_level.as_deref(), Some(""));
    }
}
