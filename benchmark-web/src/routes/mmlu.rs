//! MMLU routes — the accuracy ranking page (`/mmlu`) and its JSON API.
//!
//! MMLU is a correctness benchmark, so this view ranks models by accuracy over
//! distinct completed MMLU questions (Wilson 95% CI included) and nothing else:
//! speed and token metrics belong to `/scoring`, side-by-side runs to
//! `/compare`, and MMLU stays out of both. See
//! `services::result_service::mmlu` for the aggregation and the eligibility
//! floor.

use super::{AppState, TemplateEngine};
use crate::services::result_service::mmlu::MmluRanking;
use axum::routing::get;
use axum::{Extension, Json, Router};
use serde::Serialize;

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

/// Register MMLU routes.
pub fn register(app: Router<()>) -> Router<()> {
    app.route("/mmlu", get(mmlu_dashboard))
        .route("/api/mmlu-ranking", get(get_mmlu_ranking))
}
