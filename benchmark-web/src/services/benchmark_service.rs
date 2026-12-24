//! BenchmarkService - mirrors Java BenchmarkService.java
//! Facade service for benchmark operations.
//! Coordinates between SessionManager, BenchmarkExecutor, and QueueProcessor.

use crate::models::queue_item::BenchmarkQueueItem;
use crate::models::session::BenchmarkSession;
use crate::services::queue_processor::QueueProcessor;
use crate::services::result_service::ResultService;
use crate::services::session_manager::SessionManager;
use benchmark_core::exercise_runner::ExerciseRunner;
use benchmark_qa::QaItem;
use benchmark_types::sweb_source::SwebSource;
use benchmark_types::Category;
use std::collections::HashMap;
use std::sync::Arc;
use tracing::info;

/// The fixed seed for the optional MMLU-Pro stratified subset draw
/// (`schedule_mmlupro`'s `sample_n`). MMLU-Pro has no runtime seed (the
/// answer letters are frozen in the dataset), so the optional validation
/// subset is pinned to a fixed seed instead: the same `sample_n` always
/// draws the same subset — reproducible across runs and processes, and the
/// guarantee the CP3 validation runs rely on.
const MMLUPRO_SUBSET_SEED: u64 = 20_261_222;

/// The fixed seed for the optional GPQA stratified subset draw
/// (`schedule_gpqa`'s `sample_n`). GPQA has no runtime seed (the choice
/// shuffle is frozen at build time), so the optional batch-size draw is
/// pinned to a fixed seed instead: the same `sample_n` always draws the same
/// stratified subset across the three domains — reproducible across runs and
/// processes.
const GPQA_SUBSET_SEED: u64 = 20_261_223;

/// The fixed seed for the optional AIME stratified subset draw
/// (`schedule_aime`'s `sample_n`). AIME has no runtime seed (the pool is
/// deterministic), so the optional batch-size draw is pinned to a fixed seed
/// instead: the same `sample_n` always draws the same stratified subset
/// across the competition years — reproducible across runs and processes.
const AIME_SUBSET_SEED: u64 = 20_261_224;

/// Facade service for benchmark operations.
/// Coordinates between SessionManager, QueueProcessor, and ResultService.
#[derive(Clone)]
pub struct BenchmarkService {
    session_manager: SessionManager,
    queue_processor: Arc<QueueProcessor>,
    result_service: ResultService,
    exercise_runner: ExerciseRunner,
}

/// The outcome of scheduling one MMLU run.
///
/// The seed is the draw's seed — the one the form gave, or the fresh one the
/// service generated when the form left it blank. It is reported even when
/// every drawn question was skipped and `items` is empty, so a scheduled run
/// is always reproducible from its reported seed alone (the previous response
/// shape fell back to 0 whenever no item came back).
#[derive(Debug)]
pub struct MmluScheduleResult {
    /// The seed the draw used (generated when the form left it blank).
    pub seed: u64,
    /// The queue items the schedule produced (empty when every question was
    /// skipped — already completed, or already queued).
    pub items: Vec<BenchmarkQueueItem>,
}

impl BenchmarkService {
    /// Create a new BenchmarkService.
    pub fn new(
        session_manager: SessionManager,
        queue_processor: QueueProcessor,
        result_service: ResultService,
        exercise_runner: ExerciseRunner,
    ) -> Self {
        Self {
            session_manager,
            queue_processor: Arc::new(queue_processor),
            result_service,
            exercise_runner,
        }
    }

    // =============================================================================
    // Session Management
    // =============================================================================

    /// Get a session by ID.
    pub fn get_session(&self, session_id: &str) -> Option<BenchmarkSession> {
        self.session_manager.get_session(session_id)
    }

    /// Take the internal message receiver from a session.
    /// Used by SSE endpoint to connect to the session's message channel.
    /// Broadcast channels support multiple consumers — each call creates a fresh subscriber.
    pub fn take_session_receiver(
        &self,
        session_id: &str,
    ) -> Option<tokio::sync::broadcast::Receiver<String>> {
        self.session_manager.take_session_receiver(session_id)
    }

    /// Get all sessions.
    pub fn get_all_sessions(&self) -> HashMap<String, BenchmarkSession> {
        self.session_manager.get_all_sessions()
    }

    /// Cancel a running session.
    pub fn cancel_session(&self, session_id: &str) -> bool {
        self.session_manager.cancel_session(session_id)
    }

    /// Get active sessions.
    pub fn get_active_sessions(&self) -> Vec<BenchmarkSession> {
        self.session_manager.get_active_sessions()
    }

    /// Get active session count.
    pub fn get_active_session_count(&self) -> usize {
        self.session_manager.get_active_session_count()
    }

    // =============================================================
    // Queue Management - Delegates to QueueProcessor
    // =============================================================================

    /// Schedule a batch of benchmark runs with optional retry mode.
    pub fn schedule_batch_with_retry(
        &self,
        agent_name: String,
        languages: Vec<String>,
        model: String, // Required - no default model
        thinking_level: Option<String>,
        exercise: Option<String>,
        retry: bool,
    ) -> Vec<BenchmarkQueueItem> {
        self.queue_processor.schedule_batch(
            agent_name,
            languages,
            model,
            thinking_level,
            exercise,
            retry,
        )
    }

    /// Schedule an AoC 2015 run: one queue item per selected day, carrying the
    /// seed `user` so the executor can regenerate the input and build the
    /// validator URL.
    pub fn schedule_aoc(
        &self,
        agent_name: String,
        days: Vec<u32>,
        model: String,
        thinking_level: Option<String>,
        user: String,
        retry: bool,
    ) -> Vec<BenchmarkQueueItem> {
        self.queue_processor
            .schedule_aoc(agent_name, days, model, thinking_level, user, retry)
    }

    /// Schedule a SWE-bench Lite run: one queue item per selected instance.
    pub fn schedule_sweb(
        &self,
        agent_name: String,
        instances: Vec<String>,
        model: String,
        thinking_level: Option<String>,
        retry: bool,
    ) -> Vec<BenchmarkQueueItem> {
        self.queue_processor
            .schedule_sweb(agent_name, instances, model, thinking_level, retry)
    }

    /// Schedule an MMLU run: draw `n` questions from the frozen test pool
    /// with the seeded stratified sampler and queue one direct item per
    /// question. A blank (`None`) seed generates a fresh one and records it
    /// on every item — and therefore on every saved result — so the draw the
    /// run made stays reproducible; the generated seed is reported even when
    /// every question is skipped and no item is queued.
    ///
    /// `parallelism` is the per-run concurrency override: `Some(p)` gives the
    /// batch its own batch-scoped semaphore with `p` permits (which may
    /// exceed the global queue parallelism); `None` leaves the batch on the
    /// global semaphore. `thinking_level` is the optional reasoning-effort
    /// level (issue #44): `Some(level)` is recorded on every item and carried
    /// to the endpoint as `reasoning_effort`; `None` leaves the run
    /// byte-identical to one from before the field existed.
    #[allow(clippy::too_many_arguments)]
    pub fn schedule_mmlu(
        &self,
        model: String,
        n: usize,
        shots: u8,
        seed: Option<u64>,
        retry: bool,
        parallelism: Option<u8>,
        thinking_level: Option<String>,
    ) -> MmluScheduleResult {
        let seed = seed.unwrap_or_else(crate::services::queue_processor::generate_mmlu_seed);
        let questions =
            benchmark_mmlu::stratified_sample(benchmark_mmlu::test_questions(), n, seed);
        let items = self.queue_processor.schedule_mmlu_with_parallelism(
            questions,
            model,
            shots,
            seed,
            retry,
            parallelism,
            thinking_level,
        );
        MmluScheduleResult { seed, items }
    }

    /// Schedule a GPQA run, with an optional stratified batch size.
    ///
    /// `sample_n = None` schedules the FULL embedded pool, one queue item each
    /// — the previous behavior, exactly. `sample_n = Some(n)` draws a
    /// stratified subset of `n` questions instead, through benchmark-qa's
    /// stratified sampler ([`benchmark_qa::stratified_sample`]), stratified by
    /// the question's domain (`GpqaQuestion`'s `QaPoolItem::group`) at the
    /// fixed [`GPQA_SUBSET_SEED`]: the same `sample_n` always draws the same
    /// subset, and `n` is clamped to the pool size per the sampler's contract
    /// (n ≥ pool size → the full pool).
    ///
    /// There is no runtime seed either way: the choice shuffle is frozen at
    /// build time (pinned in `qa.lock.yaml`), the scheduler's seed parameter
    /// is the frozen queue-format field and the recorded value is a placeholder
    /// the GPQA executor ignores (saved results record `qa_seed = None` — the
    /// shuffle provenance lives in the lock and the ranking page, never the
    /// result). GPQA is zero-shot: `shots` is recorded as 0 on every item.
    /// `thinking_level` is the optional reasoning-effort level (issue #44):
    /// `Some(level)` is recorded on every item and carried to the endpoint as
    /// `reasoning_effort`; `None` leaves the run byte-identical to one from
    /// before the field existed.
    pub fn schedule_gpqa(
        &self,
        model: String,
        retry: bool,
        parallelism: Option<u8>,
        sample_n: Option<usize>,
        thinking_level: Option<String>,
    ) -> Vec<BenchmarkQueueItem> {
        let questions: Vec<QaItem> = match sample_n {
            // Stratified subset: benchmark-qa's sampler, grouped by the
            // question's domain, fixed seed for determinism. The sampler
            // clamps n to the pool size and its allocation always sums to
            // exactly min(n, pool).
            Some(n) => benchmark_qa::stratified_sample(
                benchmark_qa::gpqa::gpqa_questions(),
                n,
                GPQA_SUBSET_SEED,
            )
            .into_iter()
            .map(QaItem::Gpqa)
            .collect(),
            // None: the FULL embedded pool — the previous behavior, exactly.
            None => benchmark_qa::gpqa::gpqa_questions()
                .iter()
                .map(|q| QaItem::Gpqa(q.clone()))
                .collect(),
        };
        self.queue_processor.schedule_qa(
            Category::Gpqa,
            questions,
            model,
            0, // zero-shot
            0, // placeholder: GPQA has no runtime seed (see gpqa_execution.rs)
            retry,
            parallelism,
            thinking_level,
        )
    }

    /// Schedule an MMLU-Pro run, with an optional stratified subset size.
    ///
    /// `sample_n = None` schedules the FULL embedded pool (12,032 questions),
    /// one queue item each — no stratified sampling (the test split is the
    /// pinned, full pool: the answer letters are frozen in the dataset, so
    /// nothing is drawn or shuffled at run time). `sample_n = Some(n)` draws
    /// a stratified subset of `n` questions instead — the CP3 validation
    /// enabler — through benchmark-qa's stratified sampler
    /// ([`benchmark_qa::stratified_sample`]), stratified by the question's
    /// category (`MmluProQuestion`'s `QaPoolItem::group`), at the fixed
    /// [`MMLUPRO_SUBSET_SEED`]: the same `sample_n` always draws the same
    /// subset, and `n` is clamped to the pool size per the sampler's
    /// contract (n ≥ pool size → the full pool).
    ///
    /// There is no runtime seed either way: the scheduler's seed parameter is
    /// the frozen queue-format field and the recorded value is a placeholder
    /// the MMLU-Pro executor ignores (saved results record `qa_seed = None`).
    ///
    /// `shots` is the run's few-shot mode — 0 (zero-shot CoT) or 5 (five-shot
    /// CoT with the category's validation-split exemplars): it is recorded on
    /// every queue item (and therefore on every saved result's `qa_shots`)
    /// and read back by the executor to pick the prompt renderer. The product
    /// default — which mode the run form pre-selects — is deliberately NOT
    /// decided here; `shots` is a required parameter (the run-form wiring is
    /// the web task's call). `thinking_level` is the optional reasoning-effort
    /// level (issue #44): `Some(level)` is recorded on every item and carried
    /// to the endpoint as `reasoning_effort`; `None` leaves the run
    /// byte-identical to one from before the field existed.
    pub fn schedule_mmlupro(
        &self,
        model: String,
        shots: u8,
        retry: bool,
        parallelism: Option<u8>,
        sample_n: Option<usize>,
        thinking_level: Option<String>,
    ) -> Vec<BenchmarkQueueItem> {
        let questions: Vec<QaItem> = match sample_n {
            // Stratified subset (CP3 validation): benchmark-qa's sampler,
            // grouped by the question's category, fixed seed for
            // determinism. The sampler clamps n to the pool size and its
            // allocation always sums to exactly min(n, pool).
            Some(n) => benchmark_qa::stratified_sample(
                benchmark_qa::mmlupro::mmlupro_questions(),
                n,
                MMLUPRO_SUBSET_SEED,
            )
            .into_iter()
            .map(QaItem::Mmlupro)
            .collect(),
            // None: the FULL embedded pool — the previous behavior, exactly.
            None => benchmark_qa::mmlupro::mmlupro_questions()
                .iter()
                .map(|q| QaItem::Mmlupro(q.clone()))
                .collect(),
        };
        self.queue_processor.schedule_qa(
            Category::MmluPro,
            questions,
            model,
            shots,
            0, // placeholder: MMLU-Pro has no runtime seed (answers are frozen)
            retry,
            parallelism,
            thinking_level,
        )
    }

    /// Schedule an AIME run: the FULL embedded pool, one queue item each — or
    /// a deterministic YEAR SUBSET of it — or a stratified batch-size sample.
    ///
    /// `years = None` schedules the FULL embedded pool (every year), one queue
    /// item each. `years = Some(list)` filters the pool to the problems whose
    /// year is in `list` — a pure membership filter that preserves the pool's
    /// deterministic order (the pool loads once, ordered by year, then
    /// sitting, then index), so the same subset always yields the same items.
    /// A year not present in the pool contributes nothing.
    ///
    /// `sample_n = None` schedules the whole (possibly year-filtered) pool.
    /// `sample_n = Some(n)` draws a stratified subset of `n` problems from the
    /// pool AFTER the years filter has been applied — the order is filter
    /// first, sample second — through benchmark-qa's stratified sampler
    /// ([`benchmark_qa::stratified_sample`]), stratified by the problem's
    /// competition year (`AimeQuestion`'s `QaPoolItem::group`) at the fixed
    /// [`AIME_SUBSET_SEED`]: the same (`years`, `sample_n`) always draws the
    /// same subset, and `n` is clamped to the FILTERED pool size per the
    /// sampler's contract (n ≥ filtered pool size → the whole filtered pool).
    /// A years filter that yields an empty pool samples to empty — no special
    /// case. There is NO runtime seed either way: the subset is pool selection
    /// or a pinned-seed draw, and the scheduler's seed parameter is the frozen
    /// queue-format field whose recorded value the AIME executor ignores
    /// (saved results record `qa_seed = None`).
    ///
    /// AIME is zero-shot: there is no shots/seed run parameter. The
    /// scheduler's seed parameter is the frozen queue-format field and the
    /// recorded value is a placeholder the AIME executor ignores (saved
    /// results record `qa_seed = None`); `shots` is recorded as 0 (zero-shot)
    /// on every item. Queue items carry the problem id (e.g. `2025-i07`) as
    /// the exercise; the executor looks up the
    /// [`AimeQuestion`](benchmark_qa::aime::AimeQuestion) by id.
    ///
    /// `thinking_level` is the optional reasoning-effort level (issue #44):
    /// `Some(level)` is recorded on every item and carried to the endpoint as
    /// `reasoning_effort`; `None` leaves the run byte-identical to one from
    /// before the field existed.
    ///
    /// **Year-subset representation (the contract Task 13b's form sends):**
    /// `Option<Vec<String>>` of competition years — the same 4-digit strings
    /// `AimeQuestion.year` carries (review decision N1). `None` = the full
    /// pool; `Some(years)` = the problems in those years (e.g.
    /// `Some(vec!["2024".into(), "2025".into()])`). The filter is pure set
    /// membership, so the list's order and any duplicates are irrelevant; the
    /// scheduled items stay in pool order.
    pub fn schedule_aime(
        &self,
        model: String,
        retry: bool,
        parallelism: Option<u8>,
        years: Option<Vec<String>>,
        sample_n: Option<usize>,
        thinking_level: Option<String>,
    ) -> Vec<BenchmarkQueueItem> {
        let pool = benchmark_qa::aime::aime_questions();
        // Step 1: the years membership filter over the pool's deterministic
        // order. A year not in the pool matches nothing; no filter = the full
        // pool. An empty filtered pool samples to empty in step 2.
        let filtered: Vec<&benchmark_qa::aime::AimeQuestion> = match years {
            Some(years) => pool
                .iter()
                .filter(|q| years.iter().any(|y| y == &q.year))
                .collect(),
            None => pool.iter().collect(),
        };
        // Step 2: the optional stratified batch-size draw over the FILTERED
        // pool — filter first, sample second. The sampler clamps n to the
        // filtered pool size and its allocation always sums to exactly
        // min(n, filtered pool size).
        let questions: Vec<QaItem> = match sample_n {
            Some(n) => {
                let owned: Vec<benchmark_qa::aime::AimeQuestion> =
                    filtered.into_iter().cloned().collect();
                benchmark_qa::stratified_sample(&owned, n, AIME_SUBSET_SEED)
                    .into_iter()
                    .map(QaItem::Aime)
                    .collect()
            }
            // None: the whole (possibly year-filtered) pool — the previous
            // behavior, exactly.
            None => filtered
                .into_iter()
                .map(|q| QaItem::Aime(q.clone()))
                .collect(),
        };
        self.queue_processor.schedule_qa(
            Category::Aime,
            questions,
            model,
            0, // zero-shot: AIME has no few-shot mode
            0, // placeholder: AIME has no runtime seed (the pool is deterministic)
            retry,
            parallelism,
            thinking_level,
        )
    }

    /// Cancel a queue item.
    pub async fn cancel_queue_item(&self, item_id: &str) -> bool {
        self.queue_processor.cancel_queue_item(item_id).await
    }

    /// Get all queue items.
    pub fn get_queue_items(&self) -> Vec<BenchmarkQueueItem> {
        self.queue_processor.get_queue_items()
    }

    /// Number of detached grading tasks currently in flight.
    pub fn grading_active_count(&self) -> usize {
        self.queue_processor.grading_active_count()
    }

    /// Clear pending items from queue.
    pub fn clear_pending_queue(&self) {
        self.queue_processor.clear_pending_queue();
    }

    /// Clear completed and cancelled items from the queue.
    pub fn clear_completed_and_cancelled(&self) -> usize {
        self.queue_processor.clear_completed_and_cancelled()
    }

    /// Clear all items from the queue and cancel all active sessions.
    pub async fn clear_all(&self) -> usize {
        self.queue_processor.clear_all().await
    }

    /// Retry a failed queue item.
    pub fn retry_queue_item(&self, item_id: &str) -> Option<BenchmarkQueueItem> {
        self.queue_processor.retry_item(item_id)
    }

    /// Re-queue every failed queue item (any category), regardless of saved
    /// results — for QA categories this is the queue's own retry path and
    /// bypasses the scheduler's any-result skip. Returns the re-queued items.
    pub fn retry_failed_queue_items(&self) -> Vec<BenchmarkQueueItem> {
        self.queue_processor.retry_failed_queue()
    }

    /// Remove every failed queue item from the queue view (permanent for the
    /// queue; result files on disk are untouched). Returns the count removed.
    pub fn remove_failed_queue_items(&self) -> usize {
        self.queue_processor.remove_failed_queue()
    }

    /// Get the number of currently active workers.
    pub async fn get_active_worker_count(&self) -> usize {
        self.queue_processor.get_active_worker_count().await
    }

    /// Get the configured parallelism limit.
    pub fn get_parallelism_limit(&self) -> usize {
        self.queue_processor.get_parallelism_limit()
    }

    /// Get the queue processor (for starting the worker).
    pub fn get_queue_processor(&self) -> Arc<QueueProcessor> {
        Arc::clone(&self.queue_processor)
    }

    // =============================================================================
    // Result Service Access
    // =============================================================================

    /// Refreshes the result cache.
    pub fn refresh_result_cache(&self) {
        self.result_service.refresh_cache();
    }

    /// Get the ExerciseRunner for discovering exercises.
    pub fn get_exercise_runner(&self) -> &ExerciseRunner {
        &self.exercise_runner
    }

    /// Get all models.
    pub fn get_models(&self) -> Vec<String> {
        self.result_service.get_models()
    }

    /// Get all unique languages.
    pub fn get_languages(&self) -> Vec<String> {
        self.result_service.get_languages()
    }

    /// Get all exercises, optionally filtered by language.
    pub fn get_exercises(&self, language: Option<&str>) -> Vec<String> {
        self.result_service.get_exercises(language)
    }

    /// List individual results with filtering.
    pub fn list_individual_results(
        &self,
        language: Option<&str>,
        agent: Option<&str>,
        model: Option<&str>,
        exercise: Option<&str>,
        quick_only: bool,
    ) -> Vec<crate::services::result_service::IndividualResult> {
        self.result_service
            .list_individual_results(language, agent, model, exercise, quick_only, None)
    }

    /// List individual results filtered by benchmark category.
    pub fn list_individual_results_by_category(
        &self,
        category: Option<&str>,
        language: Option<&str>,
        agent: Option<&str>,
        model: Option<&str>,
        exercise: Option<&str>,
        quick_only: bool,
    ) -> Vec<crate::services::result_service::IndividualResult> {
        self.result_service
            .list_individual_results(language, agent, model, exercise, quick_only, category)
    }

    /// All benchmark categories present in the results, as a map of id → label.
    pub fn get_categories(&self) -> std::collections::BTreeMap<String, String> {
        self.result_service.get_categories()
    }

    /// Get a result by its cache key.
    pub fn get_result_by_key(&self, key: &str) -> Option<HashMap<String, String>> {
        self.result_service.get_result_by_key(key)
    }

    /// Get aggregate statistics.
    pub fn get_statistics(
        &self,
        language: Option<&str>,
        agent: Option<&str>,
        model: Option<&str>,
        exercise: Option<&str>,
        quick_only: bool,
    ) -> crate::services::result_service::Statistics {
        self.result_service
            .get_statistics(language, agent, model, exercise, quick_only, None)
    }

    /// Get aggregate statistics filtered by benchmark category.
    pub fn get_statistics_by_category(
        &self,
        category: Option<&str>,
        language: Option<&str>,
        agent: Option<&str>,
        model: Option<&str>,
        exercise: Option<&str>,
        quick_only: bool,
    ) -> crate::services::result_service::Statistics {
        self.result_service
            .get_statistics(language, agent, model, exercise, quick_only, category)
    }

    /// Get loading status of the result cache.
    pub fn get_loading_status(&self) -> crate::services::result_service::LoadingStatus {
        self.result_service.get_loading_status()
    }

    /// Get trace content for a result.
    pub fn get_trace_content(&self, key: &str) -> anyhow::Result<Option<String>> {
        self.result_service.get_trace_content(key)
    }

    /// Get trace content for a result identified by its public agent/model/language/exercise.
    pub fn get_trace_content_for(
        &self,
        agent: &str,
        model: &str,
        language: &str,
        exercise: &str,
    ) -> anyhow::Result<Option<String>> {
        self.result_service
            .get_trace_content_for(agent, model, language, exercise)
    }

    /// Calculate composite scores for results.
    pub fn calculate_scores(
        &self,
        language: Option<&str>,
        agent: Option<&str>,
        model: Option<&str>,
        exercise: Option<&str>,
        quick_only: bool,
        category: Option<&str>,
    ) -> Vec<crate::services::result_service::ScoredResult> {
        self.result_service
            .calculate_scores(language, agent, model, exercise, quick_only, category)
    }

    /// Get the MMLU accuracy ranking: models ranked by correctness over
    /// distinct completed MMLU questions, with the eligibility floor applied.
    /// MMLU has no speed/token scoring; this is its only ranking view.
    pub fn get_mmlu_ranking(&self) -> crate::services::result_service::mmlu::MmluRanking {
        self.result_service.mmlu_ranking()
    }

    /// Get the GPQA accuracy ranking: models ranked by correctness over
    /// distinct completed GPQA questions, with the eligibility floor applied
    /// and the per-domain breakdown the `/gpqa` page shows. GPQA has no
    /// speed/token scoring; this is its only ranking view. The aggregation is
    /// the generic QA ranking reached with `Category::Gpqa` (the same service
    /// the MMLU ranking uses with `Category::Mmlu`).
    pub fn get_gpqa_ranking(&self) -> crate::services::result_service::qa::QaRanking {
        self.result_service.qa_ranking(Category::Gpqa)
    }

    /// Get the MMLU-Pro accuracy ranking: models ranked by correctness over
    /// distinct completed MMLU-Pro questions, with the eligibility floor
    /// applied and the per-category breakdown the `/mmlupro` page shows.
    /// MMLU-Pro has no speed/token scoring; this is its only ranking view.
    /// The aggregation is the generic QA ranking reached with
    /// `Category::MmluPro` (the same service the MMLU and GPQA rankings use
    /// with `Category::Mmlu` and `Category::Gpqa`).
    pub fn get_mmlupro_ranking(&self) -> crate::services::result_service::qa::QaRanking {
        self.result_service.qa_ranking(Category::MmluPro)
    }

    /// Get the AIME accuracy ranking: models ranked by correctness over
    /// distinct completed AIME problems, with the eligibility floor applied
    /// and the per-year breakdown the `/aime` page shows (the page leads
    /// with the per-year table — spec decision 16 — so the contamination
    /// age is the first thing seen). AIME has no speed/token scoring; this
    /// is its only ranking view. The aggregation is the generic QA ranking
    /// reached with `Category::Aime` (the same service the MMLU, GPQA and
    /// MMLU-Pro rankings use); the group is the problem's competition year
    /// (`AimeQuestion`'s `QaPoolItem::group`, recorded as the result's
    /// `language`).
    pub fn get_aime_ranking(&self) -> crate::services::result_service::qa::QaRanking {
        self.result_service.qa_ranking(Category::Aime)
    }

    /// Get aggregated model scores for one category.
    ///
    /// The success-rate denominator is the complete expected set of the
    /// selected category, derived from its authoritative source (not from
    /// cached results), so a model that skips exercises is properly penalized.
    /// `category == None` is Exercism; `Some("aoc2015")` and `Some("sweb")`
    /// score their own category and never each other's. Mirrors
    /// get_completeness_info.
    pub fn get_model_scores(
        &self,
        language: Option<&str>,
        agent: Option<&str>,
        quick_only: bool,
        category: Option<&str>,
    ) -> Vec<crate::services::result_service::ModelScore> {
        let mut expected: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        match category {
            Some("aoc2015") => {
                // One expected entry per AoC 2015 puzzle day.
                let days: Vec<String> = benchmark_aoc2015::days()
                    .into_iter()
                    .map(|d| format!("day{d:02}"))
                    .collect();
                if !days.is_empty() {
                    expected.insert("aoc2015".to_string(), days);
                }
            }
            Some("sweb") => {
                // Every Lite instance except the ones explicitly not graded
                // (the known-broken pyvista oracle): they can never pass, so
                // counting them would make the perfect tier unreachable.
                let instances: Vec<String> = benchmark_sweb::EmbeddedSource::new()
                    .instance_ids()
                    .into_iter()
                    .filter(|id| !benchmark_core::sweb_runner::is_not_graded(id))
                    .collect();
                if !instances.is_empty() {
                    expected.insert(
                        benchmark_core::sweb_runner::SWEB_LANGUAGE.to_string(),
                        instances,
                    );
                }
            }
            _ => {
                // Build the authoritative expected exercise set from the exercise runner.
                for lang in self.exercise_runner.get_available_languages() {
                    let exercises = self.exercise_runner.get_exercises_for_language(&lang);
                    if !exercises.is_empty() {
                        expected.insert(lang, exercises);
                    }
                }
            }
        }
        self.result_service
            .get_model_scores(language, agent, quick_only, category, &expected)
    }

    /// Get completeness info for dashboard filtering.
    pub fn get_completeness_info(
        &self,
        quick_only: bool,
    ) -> Vec<crate::services::result_service::CompletenessInfo> {
        // Build the authoritative expected exercise set from the exercise runner
        let mut expected = std::collections::HashMap::new();
        for lang in self.exercise_runner.get_available_languages() {
            let exercises = self.exercise_runner.get_exercises_for_language(&lang);
            if !exercises.is_empty() {
                expected.insert(lang, exercises);
            }
        }
        tracing::info!(
            "Completeness check: {} languages with {} total exercises",
            expected.len(),
            expected.values().map(|v| v.len()).sum::<usize>()
        );
        self.result_service
            .get_completeness_info(quick_only, Some(expected))
    }

    // =============================================================================
    // Model Management
    // =============================================================================

    /// Fetch available models from the inference endpoint.
    pub async fn fetch_models(&self) -> anyhow::Result<Vec<String>> {
        self.exercise_runner.fetch_models().await
    }

    // =============================================================================
    // Shutdown
    // =============================================================================

    /// Gracefully shut down all services.
    pub async fn shutdown(&self) {
        info!("Shutting down benchmark service...");
        self.session_manager.shutdown();
        self.queue_processor.shutdown().await;
    }

    /// Clean up all Docker containers (orphaned containers from crashed runs).
    pub async fn cleanup_containers(&self) {
        info!("Cleaning up Docker containers...");
        self.exercise_runner.cleanup_all_containers().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::benchmark_executor::{BenchmarkExecutor, ExecutorConfig};
    use crate::services::queue_processor::{QueueConfig, MMLU_AGENT};
    use benchmark_types::config::Config;
    use benchmark_types::util::result_directory;
    use std::fs;
    use std::path::Path;
    use tempfile::tempdir;

    /// A BenchmarkService whose executor is hermetic: the config names an
    /// explicit inference endpoint (no startup probing) and results are
    /// redirected into a temp dir.
    async fn test_service(results_dir: &Path) -> BenchmarkService {
        let dir = tempdir().expect("tempdir");
        let config_path = dir.path().join("config.yaml");
        fs::write(
            &config_path,
            "inference_endpoint: \"http://127.0.0.1:9/v1\"\n",
        )
        .unwrap();
        let executor = BenchmarkExecutor::new(ExecutorConfig {
            config_path: config_path.to_str().unwrap().to_string(),
            results_dir_override: Some(results_dir.to_path_buf()),
            web_port: 0,
        })
        .await
        .expect("hermetic executor construction");
        let result_service = ResultService::empty(results_dir.to_path_buf());
        let queue_processor = QueueProcessor::new(
            SessionManager::new(),
            result_service.clone(),
            Arc::new(executor),
            ExerciseRunner::new(Arc::new(Config::default())),
            QueueConfig { parallelism: 1 },
        );
        BenchmarkService::new(
            SessionManager::new(),
            queue_processor,
            result_service,
            ExerciseRunner::new(Arc::new(Config::default())),
        )
    }

    /// A saved MMLU result under the `direct` agent namespace, the way the
    /// executor writes it.
    fn write_mmlu_result(results_dir: &Path, subject: &str, exercise: &str, success: bool) {
        let dir = results_dir
            .join(result_directory(MMLU_AGENT, "m"))
            .join("mmlu");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(format!("result_{MMLU_AGENT}_{subject}_{exercise}.json")),
            format!(
                r#"{{"success": {}, "category": "mmlu", "language": "{}", "exerciseName": "{}"}}"#,
                success, subject, exercise
            ),
        )
        .unwrap();
    }

    /// Requirement (4): when every drawn question is skipped (all already
    /// completed), the schedule produces no items — but the resolved seed must
    /// still be reported. It must never fall back to 0.
    #[tokio::test]
    async fn schedule_mmlu_reports_seed_when_all_questions_skipped() {
        let results = tempdir().expect("tempdir");
        let service = test_service(results.path()).await;
        let seed = 4242u64;
        let n = 5usize;

        // The sampler is deterministic per seed, so we can learn which
        // questions the service will draw and pre-complete all of them.
        let sampled = benchmark_mmlu::stratified_sample(benchmark_mmlu::test_questions(), n, seed);
        assert!(!sampled.is_empty(), "the sampler should draw {n} questions");
        for q in &sampled {
            write_mmlu_result(results.path(), &q.subject, &q.id, true);
        }

        let result = service.schedule_mmlu("m".to_string(), n, 0, Some(seed), false, None, None);
        assert!(
            result.items.is_empty(),
            "every drawn question is completed, so nothing is queued"
        );
        assert_eq!(
            result.seed, seed,
            "the resolved seed is reported even with no items — never 0"
        );
    }

    /// A blank seed generates one; the returned seed is exactly the generated
    /// seed recorded on the queued items (not 0, not a different value).
    #[tokio::test]
    async fn schedule_mmlu_generated_seed_matches_recorded_items() {
        let results = tempdir().expect("tempdir");
        let service = test_service(results.path()).await;

        let result = service.schedule_mmlu("m".to_string(), 5, 0, None, false, None, None);
        assert!(!result.items.is_empty());
        let recorded = result.items[0].mmlu_seed.expect("seed recorded on items");
        assert_eq!(
            result.seed, recorded,
            "the reported seed is the generated one on the items"
        );
    }

    /// The per-run parallelism override and the batch id are threaded from the
    /// service call onto every queued item.
    #[tokio::test]
    async fn schedule_mmlu_threads_parallelism_and_batch_id() {
        let results = tempdir().expect("tempdir");
        let service = test_service(results.path()).await;

        let result = service.schedule_mmlu("m".to_string(), 3, 0, Some(7), false, Some(4), None);
        assert_eq!(result.items.len(), 3);
        let mut batch_ids = std::collections::HashSet::new();
        for item in &result.items {
            assert_eq!(item.mmlu_parallelism, Some(4));
            let batch = item.mmlu_batch_id.as_deref().expect("batch id");
            assert!(uuid::Uuid::parse_str(batch).is_ok(), "uuid batch id");
            batch_ids.insert(batch.to_string());
        }
        assert_eq!(batch_ids.len(), 1, "one schedule = one batch id");
    }

    /// `sample_n = Some(n)` schedules a stratified GPQA SUBSET: exactly
    /// min(n, pool) queue items, every one a real pool question (exercise =
    /// question id, language = question domain), and the draw is pinned to the
    /// fixed subset seed — the same `n` always draws the same subset (checked
    /// here against a second, independent service: schedule_qa skips
    /// already-queued questions, so determinism needs a fresh queue).
    #[tokio::test]
    async fn schedule_gpqa_sample_n_draws_a_deterministic_stratified_subset() {
        let results_a = tempdir().expect("tempdir");
        let service = test_service(results_a.path()).await;
        let results_b = tempdir().expect("tempdir");
        let other = test_service(results_b.path()).await;

        let pool = benchmark_qa::gpqa::gpqa_questions();
        let n = 30usize;
        let items = service.schedule_gpqa("m".to_string(), false, None, Some(n), None);
        assert_eq!(
            items.len(),
            n.min(pool.len()),
            "sample_n draws exactly min(n, pool) questions"
        );
        assert!(
            items
                .iter()
                .all(|i| i.category == Category::Gpqa && i.agent_name == "direct"),
            "the subset keeps the GPQA direct-run namespace"
        );
        assert!(
            items.iter().all(|i| pool
                .iter()
                .any(|q| q.id == i.exercise && q.domain == i.language)),
            "every subset item is a real pool question"
        );

        // Determinism: an independent service draws the same subset, in order.
        let again = other.schedule_gpqa("m".to_string(), false, None, Some(n), None);
        let ids: Vec<(&str, &str)> = items
            .iter()
            .map(|i| (i.exercise.as_str(), i.language.as_str()))
            .collect();
        let ids_again: Vec<(&str, &str)> = again
            .iter()
            .map(|i| (i.exercise.as_str(), i.language.as_str()))
            .collect();
        assert_eq!(ids, ids_again, "the same sample_n draws the same subset");
    }

    /// `years` + `sample_n` together apply the years filter FIRST and the
    /// stratified draw SECOND: every scheduled item is a problem in the
    /// selected years, and the count is min(n, the FILTERED pool size) — not
    /// min(n, the full pool).
    #[tokio::test]
    async fn schedule_aime_years_then_sample_filters_then_samples() {
        let results = tempdir().expect("tempdir");
        let service = test_service(results.path()).await;

        let pool = benchmark_qa::aime::aime_questions();
        let years = vec!["2024".to_string(), "2025".to_string()];
        let filtered_size = pool.iter().filter(|q| years.contains(&q.year)).count();
        let n = filtered_size + 10; // above the filtered pool: clamps to it
        let items = service.schedule_aime(
            "m".to_string(),
            false,
            None,
            Some(years.clone()),
            Some(n),
            None,
        );
        assert_eq!(
            items.len(),
            n.min(filtered_size),
            "the sample sizes against the FILTERED pool"
        );
        assert!(
            items.iter().all(|i| years.contains(&i.language)),
            "every scheduled item is inside the selected years"
        );
        assert!(
            items.iter().all(|i| pool
                .iter()
                .any(|q| q.id == i.exercise && q.year == i.language)),
            "every subset item is a real pool problem"
        );

        // A sample below the filtered pool draws exactly n, still all inside
        // the years (second, fresh service: the queue dedupes repeats).
        let results2 = tempdir().expect("tempdir");
        let service2 = test_service(results2.path()).await;
        let small = 5usize;
        let items =
            service2.schedule_aime("m".to_string(), false, None, Some(years), Some(small), None);
        assert_eq!(items.len(), small.min(filtered_size));
        assert!(
            items
                .iter()
                .all(|i| i.language == "2024" || i.language == "2025"),
            "the draw stays inside the year-filtered pool"
        );
    }
}
