//! MMLU-Pro routes — the accuracy ranking page (`/mmlupro`) and its JSON API,
//! plus the direct-run form (`/run/mmlupro`) and its scheduling endpoint.
//!
//! MMLU-Pro is a correctness benchmark, so this view ranks models by accuracy
//! over distinct completed MMLU-Pro questions (Wilson 95% CI included, both
//! overall and per category) and nothing else: speed and token metrics belong
//! to `/scoring`, side-by-side runs to `/compare`, and MMLU-Pro stays out of
//! both. The aggregation is the generic QA ranking
//! (`services::result_service::qa::qa_ranking`) reached with
//! `Category::MmluPro` — the same service the `/gpqa` page uses with
//! `Category::Gpqa` — with the per-category breakdown (the question's
//! `category`, recorded as the result's `language`) and the dataset
//! provenance/attribution notes the `/mmlupro` page carries (the lock's
//! per-source buckets and the binding stemez caveat).
//!
//! The run side schedules `Category::MmluPro` queue items that the executor
//! answers with direct chat-completions calls — no agent, no sandbox. Unlike
//! MMLU there is no runtime seed: the pool is the full embedded 12,032
//! questions by default (the answer letters are frozen in the dataset, so
//! nothing is drawn or shuffled at run time), with an optional stratified
//! subset size — the `sample_n` form field, or the `?sample_n=…` query
//! parameter kept for API compatibility (the CP3 validation enabler; the
//! form-body key takes precedence when present; see [`schedule_mmlupro`]).
//! The form's selectors are the model, the shots mode (0-shot / 5-shot CoT —
//! the operator decision pre-selects 5-shot), the subset size, the
//! reasoning-effort (thinking) level (issue #44), the per-run parallelism
//! override and retry. See
//! `services::benchmark_executor::BenchmarkExecutor::execute_qa_mmlupro`.

use super::queue::FlexibleForm;
use super::{validate_qa_thinking_level, AppState, TemplateEngine};
use crate::services::queue_processor::MMLU_MAX_PARALLELISM;
use crate::services::result_service::qa::{self, QaRanking};
use axum::extract::Query;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// One ranked model in the JSON API response.
#[derive(Debug, Serialize)]
pub struct MmluProModelView {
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
    pub categories: Vec<MmluProCategoryView>,
}

/// One category row of a model's breakdown (the MMLU-Pro `category` field —
/// `math`, `physics`, … — recorded as the result's `language`). Unlike the
/// GPQA domain rows, every category row carries its own Wilson 95% CI: the
/// per-category samples are small enough that a point estimate alone would
/// overstate their precision.
#[derive(Debug, Serialize)]
pub struct MmluProCategoryView {
    pub category: String,
    pub questions: usize,
    pub correct: usize,
    pub accuracy: f64,
    pub ci_lower: f64,
    pub ci_upper: f64,
}

/// One row of the embedded pool's per-category composition (the denominator
/// context for a model's category breakdown: computed from the dataset at
/// request time, never hardcoded — 14 categories, 12,032 questions).
#[derive(Debug, Serialize)]
pub struct MmluProPoolCategoryView {
    pub category: String,
    pub questions: usize,
}

/// One row of the embedded pool's per-source attribution composition: the
/// upstream source bucket of each question (`src` before the first `-`),
/// computed from the dataset at request time. The counts are recorded in
/// `qa.lock.yaml` (`groups.sources`): ori_mmlu 6810, stemez 4083,
/// theoremQA 598, scibench 541.
#[derive(Debug, Serialize)]
pub struct MmluProPoolSourceView {
    pub source: String,
    pub questions: usize,
    /// Share of the full pool, in `[0, 1]` (stemez: 4083 / 12032 ≈ 0.3393).
    pub share: f64,
}

/// JSON response for `/api/mmlupro-ranking`.
#[derive(Debug, Serialize)]
pub struct MmluProRankingResponse {
    pub models: Vec<MmluProModelView>,
    /// The eligibility floor: distinct completed questions required to rank.
    pub min_questions: usize,
    pub ranked_count: usize,
    pub insufficient_count: usize,
}

impl MmluProRankingResponse {
    /// Map a generic QA ranking onto the MMLU-Pro wire response.
    ///
    /// `pub` so the ranking surface tests can drive this exact wire path.
    /// The per-category Wilson 95% CI is computed here from the group's own
    /// (correct, questions) counts — the shared [`qa::wilson_interval`], the
    /// same interval the overall row carries.
    pub fn from_ranking(ranking: &QaRanking) -> Self {
        Self {
            models: ranking
                .models
                .iter()
                .map(|m| {
                    let (ci_lower, ci_upper) = qa::wilson_interval(m.correct, m.questions);
                    MmluProModelView {
                        model: m.model.clone(),
                        questions: m.questions,
                        correct: m.correct,
                        accuracy: m.accuracy,
                        ci_lower,
                        ci_upper,
                        eligible: m.eligible,
                        rank: m.rank,
                        categories: m
                            .groups
                            .iter()
                            .map(|g| {
                                let (cat_lo, cat_hi) = qa::wilson_interval(g.correct, g.questions);
                                MmluProCategoryView {
                                    category: g.group.clone(),
                                    questions: g.questions,
                                    correct: g.correct,
                                    accuracy: g.accuracy,
                                    ci_lower: cat_lo,
                                    ci_upper: cat_hi,
                                }
                            })
                            .collect(),
                    }
                })
                .collect(),
            min_questions: ranking.min_questions,
            ranked_count: ranking.ranked_count,
            insufficient_count: ranking.insufficient_count,
        }
    }
}

/// The embedded pool's per-category composition, computed from the dataset at
/// request time (never hardcoded): the 14 MMLU-Pro categories and their
/// question counts (the lock records the same values under
/// `groups.categories`).
fn pool_category_composition() -> Vec<MmluProPoolCategoryView> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for q in benchmark_qa::mmlupro::mmlupro_questions() {
        *counts.entry(q.category.as_str()).or_default() += 1;
    }
    let mut rows: Vec<MmluProPoolCategoryView> = counts
        .into_iter()
        .map(|(category, questions)| MmluProPoolCategoryView {
            category: category.to_string(),
            questions,
        })
        .collect();
    rows.sort_by(|a, b| a.category.cmp(&b.category));
    rows
}

/// The embedded pool's per-source attribution composition, computed from the
/// dataset at request time (never hardcoded): each question's `src` is an
/// upstream `<source>-<mmlu-subject>` tag and the bucket before the first `-`
/// is the attribution source. The counts are recorded in `qa.lock.yaml`
/// (`groups.sources`): ori_mmlu 6810, stemez 4083, theoremQA 598,
/// scibench 541 — the stemez bucket carries the binding ranking-page caveat
/// (surfaced on the page itself, sourced from the lock and the spec).
fn pool_source_composition() -> Vec<MmluProPoolSourceView> {
    let pool = benchmark_qa::mmlupro::mmlupro_questions();
    let total = pool.len();
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for q in pool {
        let source = q.src.split('-').next().unwrap_or(q.src.as_str());
        *counts.entry(source).or_default() += 1;
    }
    let mut rows: Vec<MmluProPoolSourceView> = counts
        .into_iter()
        .map(|(source, questions)| MmluProPoolSourceView {
            source: source.to_string(),
            questions,
            share: if total > 0 {
                questions as f64 / total as f64
            } else {
                0.0
            },
        })
        .collect();
    rows.sort_by(|a, b| a.source.cmp(&b.source));
    rows
}

/// MMLU-Pro ranking page: /mmlupro
pub async fn mmlupro_dashboard(
    Extension(state): Extension<AppState>,
    Extension(templates): Extension<TemplateEngine>,
) -> axum::response::Html<String> {
    let ranking = state.service.get_mmlupro_ranking();
    let response = MmluProRankingResponse::from_ranking(&ranking);

    let mut ctx = tera::Context::new();
    ctx.insert("title", &"MMLU-Pro Accuracy Ranking");
    // Pre-formatted view structs so the template stays presentation-only.
    ctx.insert("models", &response.models);
    ctx.insert("min_questions", &response.min_questions);
    ctx.insert("ranked_count", &response.ranked_count);
    ctx.insert("insufficient_count", &response.insufficient_count);
    ctx.insert("pool_categories", &pool_category_composition());
    ctx.insert("pool_sources", &pool_source_composition());
    ctx.insert(
        "pool_total",
        &benchmark_qa::mmlupro::mmlupro_questions().len(),
    );

    axum::response::Html(templates.render("mmlupro-ranking.tera", &ctx))
}

/// Get the MMLU-Pro ranking as JSON: /api/mmlupro-ranking
pub async fn get_mmlupro_ranking(
    Extension(state): Extension<AppState>,
) -> Json<MmluProRankingResponse> {
    let ranking = state.service.get_mmlupro_ranking();
    Json(MmluProRankingResponse::from_ranking(&ranking))
}

// =============================================================================
// Direct-run form and scheduling
// =============================================================================

/// The form's default shots mode: 5-shot CoT (the operator decision — the
/// run form pre-selects it and an absent `shots` field resolves to it).
fn default_mmlupro_shots() -> u8 {
    5
}

/// MMLU-Pro run form page: /run/mmlupro.
///
/// No agent selector: MMLU-Pro runs are direct chat-completions calls
/// against the model under test. The form carries the issue-#44
/// thinking-level selector, whose Default ("") option is the selection — an
/// unselected run sends no `thinking_level` and stays byte-identical to a run
/// from before the field existed. No runtime seed either: the answer
/// letters are frozen in the dataset (pinned in `qa.lock.yaml`). The pool is
/// the full embedded 12,032 questions by default, with the optional `sample_n`
/// batch size (blank = the full pool; a number = a stratified subset across
/// the 14 categories at a pinned seed). The form's selectors are the model,
/// the shots mode (0-shot / 5-shot CoT, 5 pre-selected), the subset size,
/// the thinking level and the per-run parallelism override.
pub async fn run_mmlupro_form(
    Extension(state): Extension<AppState>,
    Extension(templates): Extension<TemplateEngine>,
) -> impl axum::response::IntoResponse {
    let models = state.service.fetch_models().await.unwrap_or_default();
    let mut ctx = tera::Context::new();
    ctx.insert("title", &"Run MMLU-Pro Benchmark");
    ctx.insert("models", &models);
    ctx.insert(
        "question_pool_size",
        &benchmark_qa::mmlupro::mmlupro_questions().len(),
    );
    axum::response::Html(templates.render("run-mmlupro.tera", &ctx))
}

/// Form payload for `/api/mmlupro/queue/schedule`.
///
/// Deliberately smaller than the MMLU schedule payload: no `seed`
/// (MMLU-Pro samples nothing at run time). The optional `sample_n` asks for a
/// stratified batch size; blank (or absent) schedules the full embedded pool.
/// The pre-existing `?sample_n=…` QUERY parameter keeps working for API
/// compatibility: a form-body `sample_n` key — even a blank one — takes
/// precedence; the query parameter is used only when the body key is absent
/// (see [`resolve_sample_n`]). The one MMLU-family field this payload shares
/// is `shots` — and its default is the operator decision, 5-shot CoT (the form
/// pre-selects 5; an absent field resolves to 5 as well).
#[derive(Debug, Deserialize)]
pub struct ScheduleMmluProRequest {
    /// The model under test — the only question-set selector MMLU-Pro has.
    #[serde(default)]
    pub model: String,
    /// Few-shot exemplars per prompt: 0 (zero-shot CoT) or 5 (five-shot CoT
    /// with the question's category's validation-split exemplars). The
    /// endpoint accepts exactly these two; the default is 5 (the operator
    /// decision the form pre-selects).
    #[serde(default = "default_mmlupro_shots")]
    pub shots: u8,
    /// Optional stratified batch size: blank (or absent) schedules the FULL
    /// embedded pool; a whole number `n` schedules a stratified sample of `n`
    /// questions spanning the 14 categories at a pinned seed (reproducible —
    /// the same `sample_n` always draws the same subset; `n` above the pool
    /// size clamps to the pool per the sampler's contract). When this key is
    /// present in the form body it takes precedence over the `?sample_n=`
    /// query parameter, even when blank.
    #[serde(default)]
    pub sample_n: Option<String>,
    /// Optional per-run concurrency override for this MMLU-Pro batch: blank
    /// (or absent) inherits the global queue parallelism; a number in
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

/// Query payload for `/api/mmlupro/queue/schedule`: the optional
/// stratified-subset size (the CP3 validation enabler), carried as a query
/// parameter (`?sample_n=50`) for API compatibility with the pre-form-field
/// surface. The form body's own `sample_n` key takes precedence when present;
/// this query parameter is the fallback (see [`resolve_sample_n`]). The value
/// is taken as a string and parsed leniently by [`parse_sample_n`], so a
/// malformed value gets the endpoint's JSON error shape instead of an
/// extractor rejection.
#[derive(Debug, Deserialize, Default)]
pub struct ScheduleMmluProQuery {
    /// Optional stratified subset size: absent (or blank) schedules the FULL
    /// embedded pool; a whole number `n` schedules a stratified sample of `n`
    /// questions spanning the 14 categories (clamped to the pool size per the
    /// sampler's contract).
    #[serde(default)]
    pub sample_n: Option<String>,
}

/// Parse the optional `sample_n` value into a schedule parameter.
///
/// Absent or blank → `None` (the FULL embedded pool — the previous
/// behavior); a whole number → `Some(n)` (the stratified subset; `n` above
/// the pool size clamps to the pool per the sampler's contract); anything
/// else → a user-facing error naming the field.
fn parse_sample_n(raw: Option<&str>) -> Result<Option<usize>, String> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(text) => match text.parse::<usize>() {
            Ok(n) => Ok(Some(n)),
            Err(_) => Err(format!(
                "sample_n must be a whole number (e.g. 50), or absent for the full pool — \
                 got {text:?}"
            )),
        },
    }
}

/// Resolve the stratified-subset size across its two carriers, with the
/// documented precedence: a form-body `sample_n` key — even a blank one —
/// takes precedence over the `?sample_n=` query parameter; when the body key
/// is absent the query parameter is used. Blank in either place resolves to
/// the FULL embedded pool (`None`).
fn resolve_sample_n(body: Option<&str>, query: Option<&str>) -> Result<Option<usize>, String> {
    parse_sample_n(body.or(query))
}

/// The schedule parameters a form payload resolves to, after validation.
#[derive(Debug, PartialEq)]
struct ValidatedMmluProSchedule {
    model: String,
    shots: u8,
    parallelism: Option<u8>,
    retry: bool,
}

/// Validate a form payload into schedule parameters. The `Err` string is
/// user-facing (shown by the run form as-is), so every message names the
/// field and the accepted values.
fn validate_schedule(request: &ScheduleMmluProRequest) -> Result<ValidatedMmluProSchedule, String> {
    let model = request.model.trim().to_string();
    if model.is_empty() {
        return Err("model is required".to_string());
    }
    // The form offers 0 and 5; the endpoint accepts exactly those two — no
    // clamping, so a hand-crafted payload cannot smuggle in a third value.
    // (Same rule as the MMLU endpoint; the default differs: 5, the operator
    // decision, not 0.)
    if request.shots != 0 && request.shots != 5 {
        return Err("shots must be 0 or 5".to_string());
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

    Ok(ValidatedMmluProSchedule {
        model,
        shots: request.shots,
        parallelism,
        retry: request.retry,
    })
}

/// Schedule an MMLU-Pro run: /api/mmlupro/queue/schedule.
///
/// Queues one direct item per question of the FULL embedded pool by default
/// — no stratified sampling; the answer letters are frozen in the dataset. An
/// optional `sample_n` — the form-body field, or the `?sample_n=…` query
/// parameter kept for API compatibility (a body key present, even blank,
/// takes precedence; see [`resolve_sample_n`]) — instead schedules a
/// stratified subset of that many questions (the CP3 validation enabler),
/// drawn by benchmark-qa's stratified sampler (grouped by the question's
/// category) at a fixed seed: the same `sample_n` always draws the same
/// subset, and `n` above the pool size clamps to the pool. The response echoes
/// the resolved selection (`sample_n`, `null` = the full pool). The
/// `shots` mode (0 or 5, default 5 per the operator decision) is recorded on
/// every queue item and reported in the response. The response carries no
/// seed: MMLU-Pro has no runtime seed (the recorded queue value is the
/// frozen-format placeholder the executor ignores), so there is nothing to
/// report or reproduce beyond the subset and the shots mode.
///
/// The optional `thinking_level` field (issue #44) is recorded on every
/// queue item and echoed in the response (`null` = no level): the run's
/// chat-completions requests then carry it as `reasoning_effort`. An invalid
/// value is a real HTTP 400 naming the field and the accepted values; the
/// other fields keep the historical 200 + error-JSON shape.
pub async fn schedule_mmlupro(
    Extension(state): Extension<AppState>,
    Query(query): Query<ScheduleMmluProQuery>,
    FlexibleForm(request): FlexibleForm<ScheduleMmluProRequest>,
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

    let sample_n = match resolve_sample_n(request.sample_n.as_deref(), query.sample_n.as_deref()) {
        Ok(sample_n) => sample_n,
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

    let items = state.service.schedule_mmlupro(
        validated.model,
        validated.shots,
        validated.retry,
        validated.parallelism,
        sample_n,
        thinking_level.clone(),
    );

    let items_map: Vec<HashMap<String, String>> = items.iter().map(mmlupro_item_to_map).collect();
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "status": "scheduled",
            "count": items.len(),
            // The shots mode the run will use (0 or 5; the form's default is 5).
            "shots": validated.shots,
            // The resolved stratified subset size (null = the FULL embedded pool).
            "sample_n": sample_n,
            // The per-run concurrency override in effect (null = global limit).
            // No seed key: MMLU-Pro has no runtime seed (see the handler docs).
            "parallelism": validated.parallelism,
            // The reasoning-effort level in effect (null = no level; the
            // request body then stays byte-identical).
            "thinking_level": thinking_level,
            "items": items_map,
        })),
    )
}

/// Map an MMLU-Pro queue item to a simple serializable shape (the same wire
/// shape the MMLU and GPQA schedule endpoints report).
fn mmlupro_item_to_map(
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

/// Register MMLU-Pro routes.
pub fn register(app: Router<()>) -> Router<()> {
    app.route("/mmlupro", get(mmlupro_dashboard))
        .route("/api/mmlupro-ranking", get(get_mmlupro_ranking))
        .route("/run/mmlupro", get(run_mmlupro_form))
        .route("/api/mmlupro/queue/schedule", post(schedule_mmlupro))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(parallelism: Option<&str>, shots: u8) -> ScheduleMmluProRequest {
        ScheduleMmluProRequest {
            model: "test-model".to_string(),
            shots,
            sample_n: None,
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
            validate_schedule(&request(None, 5)).unwrap().parallelism,
            None
        );
        assert_eq!(
            validate_schedule(&request(Some(""), 5))
                .unwrap()
                .parallelism,
            None
        );
        assert_eq!(
            validate_schedule(&request(Some("   "), 5))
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
            validate_schedule(&request(Some("4"), 5))
                .unwrap()
                .parallelism,
            Some(4)
        );
        assert_eq!(
            validate_schedule(&request(Some("64"), 0))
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
            let err = validate_schedule(&request(Some(bad), 5)).unwrap_err();
            assert!(
                err.contains("parallelism"),
                "the message names the field for {bad:?}: {err}"
            );
        }
    }

    /// Shots accepts exactly 0 and 5 — no clamping of other values — and the
    /// deserialization default is 5, the operator decision the form
    /// pre-selects (an absent `shots` field resolves to 5, not 0).
    #[test]
    fn shots_accept_only_zero_or_five_and_default_is_five() {
        assert_eq!(validate_schedule(&request(None, 0)).unwrap().shots, 0);
        assert_eq!(validate_schedule(&request(None, 5)).unwrap().shots, 5);
        for bad in [1, 2, 3, 4, 7, 100] {
            let err = validate_schedule(&request(None, bad)).unwrap_err();
            assert!(err.contains("shots"), "the message names the field: {err}");
        }

        // The serde default: a payload without `shots` resolves to 5.
        let parsed: ScheduleMmluProRequest =
            serde_json::from_str(r#"{"model": "m"}"#).expect("payload deserializes");
        assert_eq!(parsed.shots, default_mmlupro_shots());
        assert_eq!(default_mmlupro_shots(), 5, "the product default is 5-shot");
    }

    /// Model is required and trimmed; retry passes through. The payload has
    /// no seed to validate — the field does not exist.
    #[test]
    fn model_required_and_retry_passthrough() {
        let mut r = request(None, 5);
        r.model = "   ".to_string();
        assert_eq!(validate_schedule(&r).unwrap_err(), "model is required");

        r = request(None, 5);
        r.model = "  test-model  ".to_string();
        r.retry = true;
        let validated = validate_schedule(&r).unwrap();
        assert_eq!(validated.model, "test-model", "the model is trimmed");
        assert!(validated.retry, "retry passes through");
        assert_eq!(validated.shots, 5);
        assert_eq!(validated.parallelism, None);
    }

    /// The `sample_n` value (from either carrier): absent or blank → the full
    /// pool (`None` — the previous behavior); a whole number (trimmed) →
    /// `Some(n)`; anything else → an error naming the field.
    #[test]
    fn sample_n_query_absent_blank_or_whole_number() {
        assert_eq!(parse_sample_n(None).unwrap(), None);
        assert_eq!(parse_sample_n(Some("")).unwrap(), None);
        assert_eq!(parse_sample_n(Some("   ")).unwrap(), None);
        assert_eq!(parse_sample_n(Some("50")).unwrap(), Some(50));
        assert_eq!(parse_sample_n(Some(" 7 ")).unwrap(), Some(7));
        for bad in ["abc", "-1", "1.5", "50 questions", "50.0"] {
            let err = parse_sample_n(Some(bad)).unwrap_err();
            assert!(
                err.contains("sample_n"),
                "the message names the field for {bad:?}: {err}"
            );
        }
    }

    /// The carrier precedence: a form-body `sample_n` key — even a blank one —
    /// takes precedence over the `?sample_n=` query parameter; when the body
    /// key is absent the query parameter is used; blank in either place
    /// resolves to the full pool.
    #[test]
    fn sample_n_body_takes_precedence_over_query() {
        // Both present, differing values → the body wins.
        assert_eq!(resolve_sample_n(Some("10"), Some("50")).unwrap(), Some(10));
        // Body present but blank → full pool, even with a query value.
        assert_eq!(resolve_sample_n(Some(""), Some("50")).unwrap(), None);
        assert_eq!(resolve_sample_n(Some("   "), Some("50")).unwrap(), None);
        // Body absent → the query parameter is used.
        assert_eq!(resolve_sample_n(None, Some("50")).unwrap(), Some(50));
        assert_eq!(resolve_sample_n(None, None).unwrap(), None);
        // A malformed body value errors (the body wins, so the query's valid
        // value cannot rescue it).
        let err = resolve_sample_n(Some("abc"), Some("50")).unwrap_err();
        assert!(
            err.contains("sample_n"),
            "the message names the field: {err}"
        );
    }

    /// The pool compositions the page renders are computed from the embedded
    /// dataset and match the values `qa.lock.yaml` records (`groups.categories`
    /// and `groups.sources`): 14 categories over 12,032 questions; sources
    /// ori_mmlu 6810 / stemez 4083 / theoremQA 598 / scibench 541. The
    /// stemez caveat text on the page quotes these counts, so a drift
    /// between the computed composition and the lock fails here.
    #[test]
    fn pool_composition_matches_the_lock_record() {
        let categories = pool_category_composition();
        assert_eq!(
            categories.len(),
            14,
            "the pool stratifies over 14 categories"
        );
        let total: usize = categories.iter().map(|c| c.questions).sum();
        assert_eq!(total, 12_032, "the embedded test pool is 12,032 questions");
        // Sorted by category name; spot-check the lock's recorded values.
        let math = categories.iter().find(|c| c.category == "math").unwrap();
        assert_eq!(math.questions, 1351);
        let history = categories.iter().find(|c| c.category == "history").unwrap();
        assert_eq!(history.questions, 381);

        let sources = pool_source_composition();
        let by_name: HashMap<&str, usize> = sources
            .iter()
            .map(|s| (s.source.as_str(), s.questions))
            .collect();
        assert_eq!(by_name.get("ori_mmlu"), Some(&6810));
        assert_eq!(by_name.get("stemez"), Some(&4083));
        assert_eq!(by_name.get("theoremQA"), Some(&598));
        assert_eq!(by_name.get("scibench"), Some(&541));
        assert_eq!(sources.len(), 4, "exactly the four recorded sources");
        let stemez = sources.iter().find(|s| s.source == "stemez").unwrap();
        assert!(
            (stemez.share - 4083.0 / 12032.0).abs() < 1e-12,
            "the stemez share is its pool fraction (33.93%)"
        );
    }

    /// Issue #44: the schedule payload parses the `thinking_level` form
    /// field; an absent field is `None` (the byte-identical default), a blank
    /// one is `Some("")` — both resolve to "no level" in validation.
    #[test]
    fn schedule_request_parses_the_thinking_level_field() {
        let parsed: ScheduleMmluProRequest =
            serde_urlencoded::from_str("model=m&thinking_level=high").unwrap();
        assert_eq!(parsed.thinking_level.as_deref(), Some("high"));

        let absent: ScheduleMmluProRequest = serde_urlencoded::from_str("model=m").unwrap();
        assert_eq!(absent.thinking_level, None);

        let blank: ScheduleMmluProRequest =
            serde_urlencoded::from_str("model=m&thinking_level=").unwrap();
        assert_eq!(blank.thinking_level.as_deref(), Some(""));
    }
}
