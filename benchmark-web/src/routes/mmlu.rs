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
//! `services::benchmark_executor::BenchmarkExecutor::execute_qa`.

use super::queue::FlexibleForm;
use super::{validate_qa_thinking_level, AppState, TemplateEngine};
use crate::services::queue_processor::MMLU_MAX_PARALLELISM;
use crate::services::result_service::mmlu::MmluRanking;
use axum::http::StatusCode;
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
    /// Map a service-level ranking onto the wire response.
    ///
    /// `pub` so the ranking golden test (`tests/qa_ranking_golden.rs`) can
    /// drive this exact wire path: the fixture in that test is the frozen
    /// pre-extraction `/api/mmlu-ranking` output, and the test asserts the
    /// current code reproduces it byte-for-byte.
    pub fn from_ranking(ranking: &MmluRanking) -> Self {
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
/// No agent selector: MMLU runs are direct chat-completions calls against
/// the model under test. The form carries the issue-#44 thinking-level
/// selector, whose Default ("") option is the selection — an unselected run
/// sends no `thinking_level` and stays byte-identical to a run from before
/// the field existed.
pub async fn run_mmlu_form(
    Extension(state): Extension<AppState>,
    Extension(templates): Extension<TemplateEngine>,
) -> impl axum::response::IntoResponse {
    let models = state.service.fetch_models().await.unwrap_or_default();
    let mut ctx = tera::Context::new();
    ctx.insert("title", &"Run MMLU Benchmark");
    ctx.insert("models", &models);
    ctx.insert(
        "question_pool_size",
        &benchmark_mmlu::test_questions().len(),
    );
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
    /// Few-shot exemplars per prompt: 0 (zero-shot) or 5 (five-shot) — the
    /// endpoint accepts exactly these two.
    #[serde(default)]
    pub shots: u8,
    /// Optional sampling seed; blank generates and records a fresh one.
    #[serde(default)]
    pub seed: Option<String>,
    /// Optional per-run concurrency override for this MMLU batch: blank (or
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
struct ValidatedSchedule {
    model: String,
    n: usize,
    shots: u8,
    seed: Option<u64>,
    parallelism: Option<u8>,
    retry: bool,
}

/// Validate a form payload into schedule parameters. The `Err` string is
/// user-facing (shown by the run form as-is), so every message names the
/// field and the accepted values.
fn validate_schedule(request: &ScheduleMmluRequest) -> Result<ValidatedSchedule, String> {
    let model = request.model.trim().to_string();
    if model.is_empty() {
        return Err("model is required".to_string());
    }
    if request.n == 0 {
        return Err("n must be at least 1".to_string());
    }
    // The draw comes from the embedded test pool: asking for more questions
    // than exist would silently draw duplicates at best.
    let pool = benchmark_mmlu::test_questions().len();
    if request.n > pool {
        return Err(format!(
            "n must not exceed the MMLU test pool ({pool} questions)"
        ));
    }
    // The form offers 0 and 5; the endpoint accepts exactly those two — no
    // clamping, so a hand-crafted payload cannot smuggle in a third value.
    if request.shots != 0 && request.shots != 5 {
        return Err("shots must be 0 or 5".to_string());
    }

    // The seed arrives as form text: blank means "generate one", anything
    // else must parse.
    let seed = match request
        .seed
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => None,
        Some(text) => match text.parse::<u64>() {
            Ok(seed) => Some(seed),
            Err(_) => return Err("seed must be a number, or blank to generate one".to_string()),
        },
    };

    // The parallelism override arrives as form text: blank (or absent)
    // inherits the global queue parallelism; anything else must parse into
    // the allowed range. The override may exceed the global limit — that is
    // the point of it — so only the range bound applies here.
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

    Ok(ValidatedSchedule {
        model,
        n: request.n,
        shots: request.shots,
        seed,
        parallelism,
        retry: request.retry,
    })
}

/// Schedule an MMLU run: /api/mmlu/queue/schedule.
///
/// Draws `n` questions with the seeded stratified sampler and queues one
/// direct item per question. The response reports the seed the draw used —
/// generated by the service when the form left it blank — even when every
/// question was skipped and no item was queued, so a scheduled run can be
/// reproduced or audited from it alone.
///
/// The optional `thinking_level` field (issue #44) is recorded on every
/// queue item and echoed in the response (`null` = no level): the run's
/// chat-completions requests then carry it as `reasoning_effort`. An invalid
/// value is a real HTTP 400 naming the field and the accepted values; the
/// other fields keep the historical 200 + error-JSON shape.
pub async fn schedule_mmlu(
    Extension(state): Extension<AppState>,
    FlexibleForm(request): FlexibleForm<ScheduleMmluRequest>,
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

    let result = state.service.schedule_mmlu(
        validated.model,
        validated.n,
        validated.shots,
        validated.seed,
        validated.retry,
        validated.parallelism,
        thinking_level.clone(),
    );

    let items_map: Vec<HashMap<String, String>> =
        result.items.iter().map(mmlu_item_to_map).collect();
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "status": "scheduled",
            "count": result.items.len(),
            // The seed the draw used — generated when the form left it blank —
            // reported even when every question was skipped and `items` is empty.
            "seed": result.seed,
            // The per-run concurrency override in effect (null = global limit).
            "parallelism": validated.parallelism,
            // The reasoning-effort level in effect (null = no level; the
            // request body then stays byte-identical).
            "thinking_level": thinking_level,
            "items": items_map,
        })),
    )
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

#[cfg(test)]
mod tests {
    use super::*;

    fn request(parallelism: Option<&str>, shots: u8, n: usize) -> ScheduleMmluRequest {
        ScheduleMmluRequest {
            model: "test-model".to_string(),
            n,
            shots,
            seed: None,
            parallelism: parallelism.map(str::to_string),
            thinking_level: None,
            retry: false,
        }
    }

    /// Blank (or absent) parallelism inherits the global queue parallelism;
    /// whitespace counts as blank, as the form sends it.
    #[test]
    fn blank_parallelism_inherits_global() {
        assert_eq!(
            validate_schedule(&request(None, 5, 50))
                .unwrap()
                .parallelism,
            None
        );
        assert_eq!(
            validate_schedule(&request(Some(""), 0, 1))
                .unwrap()
                .parallelism,
            None
        );
        assert_eq!(
            validate_schedule(&request(Some("   "), 5, 1))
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
            validate_schedule(&request(Some("4"), 5, 50))
                .unwrap()
                .parallelism,
            Some(4)
        );
        assert_eq!(
            validate_schedule(&request(Some("64"), 5, 50))
                .unwrap()
                .parallelism,
            Some(MMLU_MAX_PARALLELISM)
        );
    }

    /// Zero, above-range and unparsable parallelism values are rejected with
    /// a message naming the accepted range.
    #[test]
    fn parallelism_out_of_range_or_unparsable_is_rejected() {
        for bad in ["0", "65", "256", "abc", "-1", "1.5"] {
            let err = validate_schedule(&request(Some(bad), 5, 50)).unwrap_err();
            assert!(
                err.contains("parallelism"),
                "the message names the field for {bad:?}: {err}"
            );
        }
    }

    /// Shots accepts exactly 0 and 5 — no clamping of other values.
    #[test]
    fn shots_accept_only_zero_or_five() {
        assert_eq!(validate_schedule(&request(None, 0, 10)).unwrap().shots, 0);
        assert_eq!(validate_schedule(&request(None, 5, 10)).unwrap().shots, 5);
        for bad in [1, 2, 3, 4, 7, 100] {
            let err = validate_schedule(&request(None, bad, 10)).unwrap_err();
            assert!(err.contains("shots"), "the message names the field: {err}");
        }
    }

    /// N is bounded by the embedded test pool: 0 and above-pool rejected,
    /// pool size accepted, and the pool size is named in the error.
    #[test]
    fn n_is_bounded_by_the_test_pool() {
        let pool = benchmark_mmlu::test_questions().len();
        assert!(validate_schedule(&request(None, 5, 0)).is_err());
        assert!(validate_schedule(&request(None, 5, 1)).is_ok());
        assert!(validate_schedule(&request(None, 5, pool)).is_ok());
        let err = validate_schedule(&request(None, 5, pool + 1)).unwrap_err();
        assert!(
            err.contains(&pool.to_string()),
            "the pool size is named: {err}"
        );
    }

    /// Model, seed validation and the passthrough of the other fields.
    #[test]
    fn model_seed_and_passthrough_validation() {
        let mut r = request(None, 5, 10);
        r.model = "   ".to_string();
        assert_eq!(validate_schedule(&r).unwrap_err(), "model is required");

        r = request(None, 5, 10);
        r.seed = Some("abc".to_string());
        assert!(validate_schedule(&r).is_err());
        r.seed = Some("  ".to_string());
        assert_eq!(validate_schedule(&r).unwrap().seed, None);
        r.seed = Some("123".to_string());
        assert_eq!(validate_schedule(&r).unwrap().seed, Some(123));

        r = request(None, 5, 10);
        r.model = "  test-model  ".to_string();
        r.retry = true;
        let validated = validate_schedule(&r).unwrap();
        assert_eq!(validated.model, "test-model", "the model is trimmed");
        assert!(validated.retry, "retry passes through");
    }

    /// Issue #44: the schedule payload parses the `thinking_level` form
    /// field; an absent field is `None` (the byte-identical default), a blank
    /// one is `Some("")` — both resolve to "no level" in validation.
    #[test]
    fn schedule_request_parses_the_thinking_level_field() {
        let parsed: ScheduleMmluRequest =
            serde_urlencoded::from_str("model=m&thinking_level=high").unwrap();
        assert_eq!(parsed.thinking_level.as_deref(), Some("high"));

        let absent: ScheduleMmluRequest = serde_urlencoded::from_str("model=m").unwrap();
        assert_eq!(absent.thinking_level, None);

        let blank: ScheduleMmluRequest =
            serde_urlencoded::from_str("model=m&thinking_level=").unwrap();
        assert_eq!(blank.thinking_level.as_deref(), Some(""));
    }
}
