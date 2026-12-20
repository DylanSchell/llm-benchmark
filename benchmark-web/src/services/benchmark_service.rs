//! BenchmarkService - mirrors Java BenchmarkService.java
//! Facade service for benchmark operations.
//! Coordinates between SessionManager, BenchmarkExecutor, and QueueProcessor.

use crate::models::queue_item::BenchmarkQueueItem;
use crate::models::session::BenchmarkSession;
use crate::services::queue_processor::QueueProcessor;
use crate::services::result_service::ResultService;
use crate::services::session_manager::SessionManager;
use benchmark_core::exercise_runner::ExerciseRunner;
use benchmark_types::sweb_source::SwebSource;
use std::collections::HashMap;
use std::sync::Arc;
use tracing::info;

/// Facade service for benchmark operations.
/// Coordinates between SessionManager, QueueProcessor, and ResultService.
#[derive(Clone)]
pub struct BenchmarkService {
    session_manager: SessionManager,
    queue_processor: Arc<QueueProcessor>,
    result_service: ResultService,
    exercise_runner: ExerciseRunner,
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
    /// run made stays reproducible.
    pub fn schedule_mmlu(
        &self,
        model: String,
        n: usize,
        shots: u8,
        seed: Option<u64>,
        retry: bool,
    ) -> Vec<BenchmarkQueueItem> {
        let seed = seed.unwrap_or_else(crate::services::queue_processor::generate_mmlu_seed);
        let questions =
            benchmark_mmlu::stratified_sample(benchmark_mmlu::test_questions(), n, seed);
        self.queue_processor
            .schedule_mmlu(questions, model, shots, seed, retry)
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
