//! MMLU routes — the accuracy ranking page (`/mmlu`) and its JSON API, plus
//! the direct-run form (`/run/mmlu`) and its scheduling endpoint.
//!
//! MMLU is a correctness benchmark, so this view ranks models by accuracy over
//! distinct completed MMLU questions (Wilson 95% CI included) and nothing else:
//! speed and token metrics belong to `/scoring`, side-by-side runs to
//! `/compare`, and MMLU stays out of both. See
//! `services::result_service::mmlu` for the aggregation and the eligibility
//! floor.
//!
//! The run side schedules `Category::Mmlu` queue items that the executor
//! answers with direct chat-completions calls — no agent, no sandbox. See
//! `services::benchmark_executor::BenchmarkExecutor::execute_mmlu`.

use super::queue::FlexibleForm;
use super::{AppState, TemplateEngine};
use crate::services::result_service::mmlu::MmluRanking;
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// One ranked model in the JSON API response.
#[derive(Debug, Serialize)]
pub struct MmluModelView {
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
    pub subjects: Vec<MmluSubjectView>,
}

/// One subject row of a model's breakdown.
#[derive(Debug, Serialize)]
pub struct MmluSubjectView {
    pub subject: String,
    pub questions: usize,
    pub correct: usize,
    pub accuracy: f64,
}

/// JSON response for `/api/mmlu-ranking`.
#[derive(Debug, Serialize)]
pub struct MmluRankingResponse {
    pub models: Vec<MmluModelView>,
    /// The eligibility floor: distinct completed questions required to rank.
    pub min_questions: usize,
    pub ranked_count: usize,
    pub insufficient_count: usize,
}

impl MmluRankingResponse {
    fn from_ranking(ranking: &MmluRanking) -> Self {
        Self {
            models: ranking
                .models
                .iter()
                .map(|m| MmluModelView {
                    model: m.model.clone(),
                    questions: m.questions,
                    correct: m.correct,
                    accuracy: m.accuracy,
                    ci_lower: m.ci_lower,
                    ci_upper: m.ci_upper,
                    eligible: m.eligible,
                    rank: m.rank,
                    subjects: m
                        .subjects
                        .iter()
                        .map(|s| MmluSubjectView {
                            subject: s.subject.clone(),
                            questions: s.questions,
                            correct: s.correct,
                            accuracy: s.accuracy,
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

/// MMLU ranking page: /mmlu
pub async fn mmlu_dashboard(
    Extension(state): Extension<AppState>,
    Extension(templates): Extension<TemplateEngine>,
) -> axum::response::Html<String> {
    let ranking = state.service.get_mmlu_ranking();

    let mut ctx = tera::Context::new();
    ctx.insert("title", &"MMLU Accuracy Ranking");
    // Pre-formatted view structs so the template stays presentation-only.
    let rows: Vec<MmluModelView> = ranking
        .models
        .iter()
        .map(|m| MmluModelView {
            model: m.model.clone(),
            questions: m.questions,
            correct: m.correct,
            accuracy: m.accuracy,
            ci_lower: m.ci_lower,
            ci_upper: m.ci_upper,
            eligible: m.eligible,
            rank: m.rank,
            subjects: m
                .subjects
                .iter()
                .map(|s| MmluSubjectView {
                    subject: s.subject.clone(),
                    questions: s.questions,
                    correct: s.correct,
                    accuracy: s.accuracy,
                })
                .collect(),
        })
        .collect();
    ctx.insert("models", &rows);
    ctx.insert("min_questions", &ranking.min_questions);
    ctx.insert("ranked_count", &ranking.ranked_count);
    ctx.insert("insufficient_count", &ranking.insufficient_count);

    axum::response::Html(templates.render("mmlu.tera", &ctx))
}

/// Get the MMLU ranking as JSON: /api/mmlu-ranking
pub async fn get_mmlu_ranking(Extension(state): Extension<AppState>) -> Json<MmluRankingResponse> {
    let ranking = state.service.get_mmlu_ranking();
    Json(MmluRankingResponse::from_ranking(&ranking))
}

// =============================================================================
// Direct-run form and scheduling
// =============================================================================

/// The form's default draw size.
fn default_mmlu_n() -> usize {
    50
}

/// MMLU run form page: /run/mmlu.
///
/// No agent or thinking selector: MMLU runs are direct chat-completions calls
/// against the model under test, so the model is the only choice the form
/// makes.
pub async fn run_mmlu_form(
    Extension(state): Extension<AppState>,
    Extension(templates): Extension<TemplateEngine>,
) -> impl axum::response::IntoResponse {
    let models = state.service.fetch_models().await.unwrap_or_default();
    let mut ctx = tera::Context::new();
    ctx.insert("title", &"Run MMLU Benchmark");
    ctx.insert("models", &models);
    axum::response::Html(templates.render("run-mmlu.tera", &ctx))
}

/// Form payload for `/api/mmlu/queue/schedule`.
#[derive(Debug, Deserialize)]
pub struct ScheduleMmluRequest {
    /// The model under test — the only selector MMLU has.
    #[serde(default)]
    pub model: String,
    /// How many questions to draw from the frozen pool.
    #[serde(default = "default_mmlu_n")]
    pub n: usize,
    /// Few-shot exemplars per prompt: 0 (zero-shot) or 5 (five-shot).
    #[serde(default)]
    pub shots: u8,
    /// Optional sampling seed; blank generates and records a fresh one.
    #[serde(default)]
    pub seed: Option<String>,
    #[serde(default)]
    pub retry: bool,
}

/// Schedule an MMLU run: /api/mmlu/queue/schedule.
///
/// Draws `n` questions with the seeded stratified sampler and queues one
/// direct item per question. The response reports the recorded seed, so a
/// scheduled run can be reproduced or audited from it alone.
pub async fn schedule_mmlu(
    Extension(state): Extension<AppState>,
    FlexibleForm(request): FlexibleForm<ScheduleMmluRequest>,
) -> Json<serde_json::Value> {
    let model = request.model.trim().to_string();
    if model.is_empty() {
        return Json(serde_json::json!({
            "status": "error",
            "error": "model is required",
        }));
    }
    if request.n == 0 {
        return Json(serde_json::json!({
            "status": "error",
            "error": "n must be at least 1",
        }));
    }

    // The seed arrives as form text: blank means "generate one", anything
    // else must parse.
    let seed_text = request
        .seed
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let seed = match seed_text {
        None => None,
        Some(text) => match text.parse::<u64>() {
            Ok(seed) => Some(seed),
            Err(_) => {
                return Json(serde_json::json!({
                    "status": "error",
                    "error": "seed must be a number, or blank to generate one",
                }))
            }
        },
    };

    // The form offers 0 and 5; anything above the paper standard clamps to 5
    // (the exemplar pool holds exactly 5 per subject anyway).
    let shots = request.shots.min(5);

    let items = state
        .service
        .schedule_mmlu(model, request.n, shots, seed, request.retry);

    let items_map: Vec<HashMap<String, String>> = items.iter().map(mmlu_item_to_map).collect();
    Json(serde_json::json!({
        "status": "scheduled",
        "count": items.len(),
        // The recorded seed — generated by the service when the form left it
        // blank — so the draw behind this schedule is reproducible.
        "seed": items.first().and_then(|i| i.mmlu_seed).unwrap_or(0),
        "items": items_map,
    }))
}

/// Map an MMLU queue item to a simple serializable shape.
fn mmlu_item_to_map(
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

/// Register MMLU routes.
pub fn register(app: Router<()>) -> Router<()> {
    app.route("/mmlu", get(mmlu_dashboard))
        .route("/api/mmlu-ranking", get(get_mmlu_ranking))
        .route("/run/mmlu", get(run_mmlu_form))
        .route("/api/mmlu/queue/schedule", post(schedule_mmlu))
}
