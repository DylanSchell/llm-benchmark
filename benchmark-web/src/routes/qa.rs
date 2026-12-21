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
//! MMLU there is no N, no shots and no seed: the pool is the full embedded
//! 198 questions, the prompts are zero-shot CoT, and the choice shuffle is
//! frozen at build time (pinned in `qa.lock.yaml`), so the form's only
//! selectors are the model, the per-run parallelism override and retry. See
//! `services::benchmark_executor::BenchmarkExecutor::execute_qa`.

use super::queue::FlexibleForm;
use super::{AppState, TemplateEngine};
use crate::services::queue_processor::MMLU_MAX_PARALLELISM;
use crate::services::result_service::qa::QaRanking;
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
/// No agent or thinking selector: GPQA runs are direct chat-completions calls
/// against the model under test. No N, shots or seed either: the pool is the
/// full embedded 198 questions, the prompts are zero-shot CoT, and the choice
/// shuffle is frozen at build time (`qa.lock.yaml`), so the model is the only
/// choice the form makes.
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
/// Deliberately smaller than the MMLU schedule payload: no `n` (the pool is
/// the full embedded 198), no `shots` (zero-shot CoT always), no `seed` (the
/// choice shuffle is frozen at build time; there is no runtime seed).
#[derive(Debug, Deserialize)]
pub struct ScheduleGpqaRequest {
    /// The model under test — the only question-set selector GPQA has.
    #[serde(default)]
    pub model: String,
    /// Optional per-run concurrency override for this GPQA batch: blank (or
    /// absent) inherits the global queue parallelism; a number in
    /// `1..=MMLU_MAX_PARALLELISM` runs the batch under its own batch-scoped
    /// semaphore, which may exceed the global limit.
    #[serde(default)]
    pub parallelism: Option<String>,
    #[serde(default)]
    pub retry: bool,
}

/// The schedule parameters a form payload resolves to, after validation.
#[derive(Debug, PartialEq)]
struct ValidatedGpqaSchedule {
    model: String,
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
        parallelism,
        retry: request.retry,
    })
}

/// Schedule a GPQA run: /api/gpqa/queue/schedule.
///
/// Queues one direct item per question of the FULL embedded pool (198
/// questions — no stratified sampling; the choice shuffle is frozen at build
/// time). The response carries no seed: GPQA has no runtime seed (the
/// recorded queue value is the frozen-format placeholder the executor
/// ignores), so there is nothing to report or reproduce beyond the pool
/// itself.
pub async fn schedule_gpqa(
    Extension(state): Extension<AppState>,
    FlexibleForm(request): FlexibleForm<ScheduleGpqaRequest>,
) -> Json<serde_json::Value> {
    let validated = match validate_schedule(&request) {
        Ok(validated) => validated,
        Err(error) => {
            return Json(serde_json::json!({
                "status": "error",
                "error": error,
            }))
        }
    };

    let items =
        state
            .service
            .schedule_gpqa(validated.model, validated.retry, validated.parallelism);

    let items_map: Vec<HashMap<String, String>> = items.iter().map(gpqa_item_to_map).collect();
    Json(serde_json::json!({
        "status": "scheduled",
        "count": items.len(),
        // The per-run concurrency override in effect (null = global limit).
        // No seed key: GPQA has no runtime seed (see the handler docs).
        "parallelism": validated.parallelism,
        "items": items_map,
    }))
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
            parallelism: parallelism.map(str::to_string),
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

    /// Model is required and trimmed; retry passes through. The GPQA payload
    /// has no n/shots/seed to validate — the fields do not exist.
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
    }
}
