//! AIME routes — the accuracy ranking page (`/aime`) and its JSON API,
//! plus the direct-run form (`/run/aime`) and its scheduling endpoint.
//!
//! AIME is a correctness benchmark, so this view ranks models by accuracy
//! over distinct completed AIME problems (Wilson 95% CI included, both
//! overall and per competition year) and nothing else: speed and token
//! metrics belong to `/scoring`, side-by-side runs to `/compare`, and AIME
//! stays out of both. The aggregation is the generic QA ranking
//! (`services::result_service::qa::qa_ranking`) reached with
//! `Category::Aime` — the same service the `/gpqa` page uses with
//! `Category::Gpqa` and the `/mmlupro` page with `Category::MmluPro` — with
//! the per-year breakdown (the question's `year`, recorded as the result's
//! `language` — `AimeQuestion`'s `QaPoolItem::group`) and the dataset
//! provenance/attribution notes the `/aime` page carries (MAA copyright via
//! the AoPS Wiki, research/internal-use-only, the 1,035 → 1,020 exclusion)
//! plus the contamination-vintage footnote (problems span 1983–2025).
//!
//! The run side schedules `Category::Aime` queue items that the executor
//! answers with direct chat-completions calls — no agent, no sandbox. Unlike
//! MMLU there are no shots and no seed: the prompts are zero-shot CoT and the
//! accepted-answer sets are frozen in the dataset (so nothing is drawn or
//! shuffled at run time). The pool is the full embedded 1,020 problems by
//! default, with an optional batch size (`n` form field): a number draws a
//! stratified sample across the competition years at a pinned seed
//! (reproducible); blank schedules the full pool (see [`schedule_aime`]). The
//! optional deterministic YEAR SUBSET (`?years=…` query parameter — a pure
//! membership filter) stays query-only; when both are given the years filter
//! applies FIRST and the sample is drawn from the filtered pool. The form's
//! selectors are the model, the batch size, the reasoning-effort (thinking)
//! level (issue #44), the per-run parallelism override and retry. See
//! `services::benchmark_executor::BenchmarkExecutor::execute_qa_aime`.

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
pub struct AimeModelView {
    pub model: String,
    /// Distinct completed problems (the ranking denominator).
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
    pub years: Vec<AimeYearView>,
}

/// One year row of a model's breakdown (the competition year — the question's
/// `year`, recorded as the result's `language` and `AimeQuestion`'s
/// `QaPoolItem::group`). Unlike the GPQA domain rows, every year row carries
/// its own Wilson 95% CI: a year holds only 12–30 problems, so a point
/// estimate alone would overstate its precision (the MMLU-Pro per-category
/// rationale, one-to-one).
#[derive(Debug, Serialize)]
pub struct AimeYearView {
    pub year: String,
    pub questions: usize,
    pub correct: usize,
    pub accuracy: f64,
    pub ci_lower: f64,
    pub ci_upper: f64,
}

/// One row of the embedded pool's per-year composition (the denominator
/// context for the per-year breakdown: computed from the dataset at request
/// time, never hardcoded — 43 competition years, 1,020 problems; the lock
/// records the same counts under `groups.years`).
#[derive(Debug, Serialize)]
pub struct AimePoolYearView {
    pub year: String,
    pub questions: usize,
}

/// JSON response for `/api/aime-ranking`.
#[derive(Debug, Serialize)]
pub struct AimeRankingResponse {
    pub models: Vec<AimeModelView>,
    /// The eligibility floor: distinct completed problems required to rank.
    pub min_questions: usize,
    pub ranked_count: usize,
    pub insufficient_count: usize,
}

impl AimeRankingResponse {
    /// Map a generic QA ranking onto the AIME wire response.
    ///
    /// `pub` so the ranking surface tests can drive this exact wire path.
    /// The per-year Wilson 95% CI is computed here from the group's own
    /// (correct, questions) counts — the shared [`qa::wilson_interval`], the
    /// same interval the overall row carries.
    pub fn from_ranking(ranking: &QaRanking) -> Self {
        Self {
            models: ranking
                .models
                .iter()
                .map(|m| {
                    let (ci_lower, ci_upper) = qa::wilson_interval(m.correct, m.questions);
                    AimeModelView {
                        model: m.model.clone(),
                        questions: m.questions,
                        correct: m.correct,
                        accuracy: m.accuracy,
                        ci_lower,
                        ci_upper,
                        eligible: m.eligible,
                        rank: m.rank,
                        years: m
                            .groups
                            .iter()
                            .map(|g| {
                                let (year_lo, year_hi) =
                                    qa::wilson_interval(g.correct, g.questions);
                                AimeYearView {
                                    year: g.group.clone(),
                                    questions: g.questions,
                                    correct: g.correct,
                                    accuracy: g.accuracy,
                                    ci_lower: year_lo,
                                    ci_upper: year_hi,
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

/// The embedded pool's per-year composition, computed from the dataset at
/// request time (never hardcoded): the 43 competition years 1983–2025 and
/// their problem counts (the lock records the same values under
/// `groups.years`). Sorted ascending by year — every year is a 4-digit
/// string, so the string order is the chronological order.
fn pool_year_composition() -> Vec<AimePoolYearView> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for q in benchmark_qa::aime::aime_questions() {
        *counts.entry(q.year.as_str()).or_default() += 1;
    }
    let mut rows: Vec<AimePoolYearView> = counts
        .into_iter()
        .map(|(year, questions)| AimePoolYearView {
            year: year.to_string(),
            questions,
        })
        .collect();
    rows.sort_by(|a, b| a.year.cmp(&b.year));
    rows
}

/// AIME ranking page: /aime
pub async fn aime_dashboard(
    Extension(state): Extension<AppState>,
    Extension(templates): Extension<TemplateEngine>,
) -> axum::response::Html<String> {
    let ranking = state.service.get_aime_ranking();
    let response = AimeRankingResponse::from_ranking(&ranking);

    let mut ctx = tera::Context::new();
    ctx.insert("title", &"AIME Accuracy Ranking");
    // Pre-formatted view structs so the template stays presentation-only.
    ctx.insert("models", &response.models);
    ctx.insert("min_questions", &response.min_questions);
    ctx.insert("ranked_count", &response.ranked_count);
    ctx.insert("insufficient_count", &response.insufficient_count);
    ctx.insert("pool_years", &pool_year_composition());
    ctx.insert("pool_total", &benchmark_qa::aime::aime_questions().len());

    axum::response::Html(templates.render("aime-ranking.tera", &ctx))
}

/// Get the AIME ranking as JSON: /api/aime-ranking
pub async fn get_aime_ranking(Extension(state): Extension<AppState>) -> Json<AimeRankingResponse> {
    let ranking = state.service.get_aime_ranking();
    Json(AimeRankingResponse::from_ranking(&ranking))
}

// =============================================================================
// Direct-run form and scheduling
// =============================================================================

/// AIME run form page: /run/aime.
///
/// No agent selector: AIME runs are direct chat-completions calls
/// against the model under test. The form carries the issue-#44
/// thinking-level selector, whose Default ("") option is the selection — an
/// unselected run sends no `thinking_level` and stays byte-identical to a run
/// from before the field existed. No shots or seed either: the prompts are
/// zero-shot CoT and the accepted-answer sets are frozen in the dataset
/// (pinned in `qa.lock.yaml`). The form's selectors are the model, the
/// optional batch size `n` (blank = the full embedded pool; a number = a
/// stratified sample across the competition years at a pinned seed), the
/// per-run parallelism override and retry. There is deliberately NO
/// year-selector field: the year subset is a query parameter of the schedule
/// API (`?years=…`; see [`schedule_aime`]).
pub async fn run_aime_form(
    Extension(state): Extension<AppState>,
    Extension(templates): Extension<TemplateEngine>,
) -> impl axum::response::IntoResponse {
    let models = state.service.fetch_models().await.unwrap_or_default();
    let mut ctx = tera::Context::new();
    ctx.insert("title", &"Run AIME Benchmark");
    ctx.insert("models", &models);
    ctx.insert(
        "question_pool_size",
        &benchmark_qa::aime::aime_questions().len(),
    );
    axum::response::Html(templates.render("run-aime.tera", &ctx))
}

/// Form payload for `/api/aime/queue/schedule`.
///
/// Deliberately smaller than the MMLU schedule payload: no `shots` (AIME is
/// always zero-shot CoT) and no `seed` (the accepted-answer sets are frozen in
/// the dataset — there is no runtime seed, and the year subset is a
/// deterministic membership filter, not a draw). The optional `n` asks for a
/// stratified batch size; blank (or absent) schedules the full embedded pool.
/// The year subset rides on the `years` QUERY parameter (see
/// [`ScheduleAimeQuery`]), never on the form payload — when both are given,
/// the years filter applies first and the sample is drawn from the filtered
/// pool (see [`schedule_aime`]).
#[derive(Debug, Deserialize)]
pub struct ScheduleAimeRequest {
    /// The model under test — the only question-set selector the form has.
    #[serde(default)]
    pub model: String,
    /// Optional batch size: blank (or absent) schedules the FULL embedded
    /// pool; a whole number `n` schedules a stratified sample of `n` problems
    /// spanning the competition years at a pinned seed (reproducible — the
    /// same `n` always draws the same subset). `0` and anything above the
    /// pool size are user-facing errors; `n` above the pool is rejected, not
    /// clamped.
    #[serde(default)]
    pub n: Option<String>,
    /// Optional per-run concurrency override for this AIME batch: blank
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

/// Query payload for `/api/aime/queue/schedule`: the optional deterministic
/// year subset, carried as a query parameter (`?years=2024,2025`) — the year
/// subset stays query-only (the MMLU-Pro `sample_n` pattern: no year-selector
/// form field). The value is taken as a string and parsed leniently by
/// [`parse_years`], so a malformed value gets the endpoint's JSON error shape
/// instead of an extractor rejection.
#[derive(Debug, Deserialize, Default)]
pub struct ScheduleAimeQuery {
    /// Optional year subset: absent (or blank) schedules the FULL embedded
    /// pool (every year 1983–2025); a comma-separated
    /// list of 4-digit competition years schedules exactly the problems in
    /// those years (a pure membership filter over the pool's deterministic
    /// order — no sampling, no seed; a year not in the pool contributes
    /// nothing). When combined with the form's `n` field the filter applies
    /// FIRST and the sample is drawn from the filtered pool.
    #[serde(default)]
    pub years: Option<String>,
}

/// Parse the optional `years` query parameter into the schedule parameter.
///
/// **Format (documented here and on the endpoint):** a single comma-separated
/// list in one `years` parameter — `?years=2024,2025` (repeated parameters
/// are NOT bound; the query extractor takes one value). Each comma-separated
/// token is trimmed and must be exactly 4 ASCII digits — the format
/// `AimeQuestion.year` carries (review decision N1), so the tokens are the
/// filter keys themselves.
///
/// Absent or blank → `None` (the FULL embedded pool — all 1,020); a valid
/// list → `Some(vec![…])` with the trimmed tokens (order and duplicates are
/// irrelevant — the filter is pure set membership and the scheduled items
/// stay in the pool's deterministic order); anything else (a non-4-digit
/// token, an empty token such as a trailing comma) → a user-facing error
/// naming the field. A well-formed year that is not in the pool is NOT an
/// error: per `BenchmarkService::schedule_aime`'s contract it simply
/// contributes nothing.
fn parse_years(raw: Option<&str>) -> Result<Option<Vec<String>>, String> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(text) => {
            let mut years: Vec<String> = Vec::new();
            for token in text.split(',') {
                let token = token.trim();
                if token.len() == 4 && token.chars().all(|c| c.is_ascii_digit()) {
                    years.push(token.to_string());
                } else {
                    return Err(format!(
                        "years must be a comma-separated list of 4-digit competition years \
                         (e.g. 2024,2025), or absent for the full pool — got {text:?}"
                    ));
                }
            }
            Ok(Some(years))
        }
    }
}

/// The schedule parameters a form payload resolves to, after validation.
#[derive(Debug, PartialEq)]
struct ValidatedAimeSchedule {
    model: String,
    /// The resolved batch size: `None` = the FULL embedded pool, `Some(n)` =
    /// the stratified sample of `n` problems (drawn from the years-filtered
    /// pool when `?years=` is also given — filter first, sample second).
    n: Option<usize>,
    parallelism: Option<u8>,
    retry: bool,
}

/// Validate a form payload into schedule parameters. The `Err` string is
/// user-facing (shown by the run form as-is), so every message names the
/// field and the accepted values. The payload has no `shots` or `seed` to
/// validate — the fields do not exist (AIME is zero-shot and the pool is
/// deterministic); the year subset rides on the query parameter.
fn validate_schedule(request: &ScheduleAimeRequest) -> Result<ValidatedAimeSchedule, String> {
    let model = request.model.trim().to_string();
    if model.is_empty() {
        return Err("model is required".to_string());
    }

    // The batch size arrives as form text: blank (or absent) schedules the
    // FULL embedded pool; anything else must parse into a whole number. The
    // bound is the FULL pool size: when a `?years=` filter is also given the
    // sampler clamps n to the filtered pool, so a larger n stays legal here
    // (the route-level error names the full pool).
    let n = match request
        .n
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => None,
        Some(text) => {
            // 0 is meaningless and above the pool a hand-crafted payload
            // would silently draw duplicates at best — both are errors
            // naming the field.
            let pool = benchmark_qa::aime::aime_questions().len();
            match text.parse::<usize>() {
                Ok(0) => return Err("n must be at least 1".to_string()),
                Ok(v) if v > pool => {
                    return Err(format!(
                        "n must not exceed the AIME problem pool ({pool} problems)"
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

    Ok(ValidatedAimeSchedule {
        model,
        n,
        parallelism,
        retry: request.retry,
    })
}

/// Schedule an AIME run: /api/aime/queue/schedule.
///
/// Queues one direct item per problem of the FULL embedded pool (every year
/// 1983–2025) by default. An optional `?years=…` query parameter
/// (comma-separated 4-digit competition years — see [`parse_years`]) instead
/// schedules a deterministic YEAR SUBSET: a pure membership filter over the
/// pool's deterministic order (ordered by year, then sitting, then index), so
/// the same subset always yields the same items in the same order, and a year
/// not present in the pool contributes nothing. An optional `n` form field
/// instead (or additionally) schedules a stratified batch-size sample: when
/// BOTH are given the years filter applies FIRST and the sample is drawn from
/// the filtered pool (filter first, sample second), at a fixed seed — the same
/// (`years`, `n`) always draws the same subset. There is NO runtime seed
/// (the recorded queue seed value is the frozen-format placeholder the AIME
/// executor ignores). The response's `count` reflects the selection;
/// `years` echoes the parsed filter and `n` the resolved batch size (`null`
/// each = the full pool / no sampling).
///
/// The optional `thinking_level` field (issue #44) is recorded on every
/// queue item and echoed in the response (`null` = no level): the run's
/// chat-completions requests then carry it as `reasoning_effort`. An invalid
/// value is a real HTTP 400 naming the field and the accepted values; the
/// other fields keep the historical 200 + error-JSON shape.
pub async fn schedule_aime(
    Extension(state): Extension<AppState>,
    Query(query): Query<ScheduleAimeQuery>,
    FlexibleForm(request): FlexibleForm<ScheduleAimeRequest>,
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

    let years = match parse_years(query.years.as_deref()) {
        Ok(years) => years,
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

    let items = state.service.schedule_aime(
        validated.model,
        validated.retry,
        validated.parallelism,
        years.clone(),
        validated.n,
        thinking_level.clone(),
    );

    let items_map: Vec<HashMap<String, String>> = items.iter().map(aime_item_to_map).collect();
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "status": "scheduled",
            "count": items.len(),
            // The year subset in effect (null = the FULL embedded pool — every
            // year 1983–2025). Order/duplicates are irrelevant to the filter;
            // the echo shows what was requested.
            "years": years,
            // The resolved batch size (null = the FULL — or years-filtered —
            // pool, no sampling).
            "n": validated.n,
            // The per-run concurrency override in effect (null = global limit).
            // No seed key: AIME has no runtime seed (see the handler docs).
            "parallelism": validated.parallelism,
            // The reasoning-effort level in effect (null = no level; the
            // request body then stays byte-identical).
            "thinking_level": thinking_level,
            "items": items_map,
        })),
    )
}

/// Map an AIME queue item to a simple serializable shape (the same wire
/// shape the MMLU, GPQA and MMLU-Pro schedule endpoints report).
fn aime_item_to_map(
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

/// Register AIME routes.
pub fn register(app: Router<()>) -> Router<()> {
    app.route("/aime", get(aime_dashboard))
        .route("/api/aime-ranking", get(get_aime_ranking))
        .route("/run/aime", get(run_aime_form))
        .route("/api/aime/queue/schedule", post(schedule_aime))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(parallelism: Option<&str>) -> ScheduleAimeRequest {
        ScheduleAimeRequest {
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

    /// Model is required and trimmed; retry passes through. The payload has
    /// no shots/seed to validate — the fields do not exist — and no year
    /// field either: the year subset rides on the query parameter.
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

    /// Blank (or absent) `n` schedules the FULL (or years-filtered) pool
    /// (`None`); whitespace counts as blank, as the form sends it.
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
        let pool = benchmark_qa::aime::aime_questions().len();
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

        let pool = benchmark_qa::aime::aime_questions().len();
        let mut r = request(None);
        r.n = Some((pool + 1).to_string());
        let err = validate_schedule(&r).unwrap_err();
        assert!(err.contains("n"), "the message names the field: {err}");
        assert!(
            err.contains(&pool.to_string()),
            "the message names the computed pool size: {err}"
        );
    }

    /// The `years` query parameter: absent or blank → the full pool
    /// (`None` — all 1,020 problems); a comma-separated list of 4-digit
    /// years (tokens trimmed) → `Some(vec![…])`; anything else → an error
    /// naming the field. The subset is a query parameter, never a form
    /// field, so the form payload and its template stay untouched.
    #[test]
    fn years_query_absent_blank_or_4_digit_list() {
        assert_eq!(parse_years(None).unwrap(), None);
        assert_eq!(parse_years(Some("")).unwrap(), None);
        assert_eq!(parse_years(Some("   ")).unwrap(), None);
        assert_eq!(
            parse_years(Some("2024")).unwrap(),
            Some(vec!["2024".to_string()])
        );
        assert_eq!(
            parse_years(Some(" 2024 ")).unwrap(),
            Some(vec!["2024".to_string()])
        );
        assert_eq!(
            parse_years(Some("2024,2025")).unwrap(),
            Some(vec!["2024".to_string(), "2025".to_string()])
        );
        // Tokens are trimmed; the list order is preserved verbatim (the
        // filter is pure membership, so order/duplicates cannot change the
        // scheduled items — the echo shows what was requested).
        assert_eq!(
            parse_years(Some("2025, 1983 ,2025")).unwrap(),
            Some(vec![
                "2025".to_string(),
                "1983".to_string(),
                "2025".to_string()
            ])
        );
    }

    /// Malformed `years` values are rejected with a message naming the
    /// field: non-4-digit tokens, empty tokens (trailing/double commas),
    /// and prose. A well-formed year OUTSIDE the pool (e.g. 1900) is NOT an
    /// error — per the schedule contract it contributes nothing.
    #[test]
    fn years_query_rejects_malformed_tokens_naming_the_field() {
        for bad in [
            "abc",
            "24",
            "20245",
            "20x4",
            "2024 questions",
            "2024,",
            ",2024",
            "2024,,2025",
            "2024, xy",
            "-2024",
        ] {
            let err = parse_years(Some(bad)).unwrap_err();
            assert!(
                err.contains("years"),
                "the message names the field for {bad:?}: {err}"
            );
        }
        // A well-formed year outside the pool passes the format gate — the
        // membership filter simply matches nothing for it.
        assert_eq!(
            parse_years(Some("1900")).unwrap(),
            Some(vec!["1900".to_string()])
        );
    }

    /// The pool's per-year composition the page renders is computed from the
    /// embedded dataset and matches the values `qa.lock.yaml` records
    /// (`groups.years`): 43 competition years over 1,020 problems; the
    /// exclusion years are 1989→12, 2000→28, 2008/2010/2013/2023/2024→29.
    /// The contamination footnote quotes the 1983–2025 span, so a drift
    /// between the computed composition and the lock fails here.
    #[test]
    fn pool_year_composition_matches_the_lock_record() {
        let years = pool_year_composition();
        assert_eq!(years.len(), 43, "the pool spans 43 competition years");
        let total: usize = years.iter().map(|y| y.questions).sum();
        assert_eq!(total, 1_020, "the embedded AIME pool is 1,020 problems");
        // Sorted ascending by year — the string order is the chronological
        // order (every year is 4 digits).
        assert_eq!(years.first().unwrap().year, "1983");
        assert_eq!(years.last().unwrap().year, "2025");
        let by_year: HashMap<&str, usize> = years
            .iter()
            .map(|y| (y.year.as_str(), y.questions))
            .collect();
        // Spot-check the lock's recorded values (full years and exclusion
        // years alike).
        assert_eq!(by_year.get("1983"), Some(&15));
        assert_eq!(by_year.get("1989"), Some(&12), "1989 excludes 3 rows");
        assert_eq!(by_year.get("2000"), Some(&28), "2000 excludes 2 rows");
        assert_eq!(by_year.get("2024"), Some(&29), "2024 excludes 1 row");
        assert_eq!(by_year.get("2025"), Some(&30));
        for year in years.iter() {
            assert!(
                (12..=30).contains(&year.questions),
                "{}: per-year count {} is outside the pool's 12..=30 range",
                year.year,
                year.questions
            );
        }
    }

    /// Issue #44: the schedule payload parses the `thinking_level` form
    /// field; an absent field is `None` (the byte-identical default), a blank
    /// one is `Some("")` — both resolve to "no level" in validation.
    #[test]
    fn schedule_request_parses_the_thinking_level_field() {
        let parsed: ScheduleAimeRequest =
            serde_urlencoded::from_str("model=m&thinking_level=high").unwrap();
        assert_eq!(parsed.thinking_level.as_deref(), Some("high"));

        let absent: ScheduleAimeRequest = serde_urlencoded::from_str("model=m").unwrap();
        assert_eq!(absent.thinking_level, None);

        let blank: ScheduleAimeRequest =
            serde_urlencoded::from_str("model=m&thinking_level=").unwrap();
        assert_eq!(blank.thinking_level.as_deref(), Some(""));
    }
}
