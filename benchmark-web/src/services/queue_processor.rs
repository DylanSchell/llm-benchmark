//! QueueProcessor - mirrors Java QueueProcessor.java
//! Processes benchmark queue items with parallelism control.

use crate::models::queue::BenchmarkQueue;
use crate::models::queue_item::BenchmarkQueueItem;
use crate::models::status::RunStatus;
use crate::services::benchmark_executor::{BenchmarkExecutor, GradingContext};
use crate::services::result_service::ResultService;
use crate::services::session_manager::SessionManager;
use anyhow::Result;
use benchmark_core::exercise_runner::ExerciseRunner;
use benchmark_mmlu::MmluQuestion;
use benchmark_qa::{QaItem, QaPoolItem};
use benchmark_types::config::QuickBenchConfig;
use benchmark_types::util::result_directory;
use benchmark_types::Category;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::sync::Semaphore;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

/// Configuration for the queue processor.
#[derive(Debug)]
pub struct QueueConfig {
    /// Maximum number of concurrent workers.
    pub parallelism: usize,
}

impl Default for QueueConfig {
    fn default() -> Self {
        Self { parallelism: 2 }
    }
}

/// The agent name QA queue items carry. QA runs bypass agents and CLI
/// adapters entirely — the executor answers questions with direct
/// chat-completions calls — so "direct" is the only identity they have. It
/// also names the results directory (`{agent}-{model}/{category}/`).
pub const QA_AGENT: &str = "direct";

/// The MMLU-era name of [`QA_AGENT`]: same value, kept for the call sites
/// and tests that predate the QA generalization. New code uses [`QA_AGENT`].
pub const MMLU_AGENT: &str = QA_AGENT;

/// Upper bound for a per-run MMLU parallelism override, enforced at the
/// scheduling endpoint. The value only sizes a batch-scoped semaphore, so the
/// bound is a sanity cap on the form, not a system limit.
pub const MMLU_MAX_PARALLELISM: u8 = 64;

/// Generate a fresh MMLU sampling seed for a schedule that left the field
/// blank: the clock's nanoseconds, the process id, and a per-process counter,
/// run through the SplitMix64 finalizer. The counter is what guarantees two
/// schedules — even within one clock tick — draw different seeds; the seed is
/// recorded on every queue item (and every saved result), so the draw it
/// produced stays reproducible.
pub fn generate_mmlu_seed() -> u64 {
    static SEED_COUNTER: AtomicU64 = AtomicU64::new(0);

    let nanos = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    )
    .unwrap_or(0);
    let counter = SEED_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut z =
        nanos ^ ((std::process::id() as u64) << 32) ^ counter.wrapping_mul(0x9E3779B97F4A7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
    z ^ (z >> 31)
}

/// Processes benchmark queue items.
/// Handles queue management and concurrent processing of queued benchmark runs.
pub struct QueueProcessor {
    queue: BenchmarkQueue,
    session_manager: SessionManager,
    result_service: ResultService,
    benchmark_executor: Arc<BenchmarkExecutor>,
    exercise_runner: ExerciseRunner,
    config: QueueConfig,
    worker_semaphore: Arc<Semaphore>,
    active_workers: Arc<Mutex<usize>>,
    shutdown_requested: Arc<Mutex<bool>>,
    queue_task: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    /// Batch-scoped semaphores for QA runs that requested a per-run
    /// parallelism override, keyed by `mmlu_batch_id` (the frozen field name
    /// is the QA run parameter). Created lazily on first dispatch with the
    /// permit count recorded on the batch's items; they let one QA batch run
    /// wider than the global worker semaphore (or narrower) without touching
    /// the global lane.
    qa_batch_semaphores: Arc<Mutex<HashMap<String, Arc<Semaphore>>>>,
}

impl QueueProcessor {
    /// Create a new QueueProcessor.
    pub fn new(
        session_manager: SessionManager,
        result_service: ResultService,
        benchmark_executor: Arc<BenchmarkExecutor>,
        exercise_runner: ExerciseRunner,
        config: QueueConfig,
    ) -> Self {
        let worker_semaphore = Arc::new(Semaphore::new(config.parallelism));
        let active_workers = Arc::new(Mutex::new(0));
        let shutdown_requested = Arc::new(Mutex::new(false));
        let queue_task = Arc::new(Mutex::new(None::<tokio::task::JoinHandle<()>>));

        Self {
            queue: BenchmarkQueue::new(),
            session_manager,
            result_service,
            benchmark_executor,
            exercise_runner,
            config,
            worker_semaphore,
            active_workers,
            shutdown_requested,
            queue_task,
            qa_batch_semaphores: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Schedule a batch of benchmark runs.
    /// Never uses "all" exercises - always expands to individual exercise items.
    /// Skips exercises that have already been completed successfully (unless retry mode).
    /// Also, skip exercises that are already pending, running, or grading in the queue
    /// (unless retry mode) — see [`BenchmarkQueue::get_active_items`].
    pub fn schedule_batch(
        &self,
        agent_name: String,
        languages: Vec<String>,
        model: String, // Required - no default model
        thinking_level: Option<String>,
        exercise: Option<String>,
        retry: bool,
    ) -> Vec<BenchmarkQueueItem> {
        let mut items = Vec::new();
        let effective_model = &model;

        // Get existing queue items to check for duplicates
        let existing_items = self.queue.get_active_items();
        let existing_keys: std::collections::HashSet<(String, String, String)> = existing_items
            .iter()
            .map(|item| {
                (
                    item.agent_name.clone(),
                    item.language.clone(),
                    item.exercise.clone(),
                )
            })
            .collect();

        match exercise.as_deref() {
            Some("__slow__") => {
                // Slow bench mode - all exercises EXCEPT the quick-bench ones
                for language in &languages {
                    let quick_set = QuickBenchConfig::get_quick_exercises_set(language);
                    let all_exercises = self.exercise_runner.get_exercises_for_language(language);
                    let slow_exercises: Vec<String> = all_exercises
                        .into_iter()
                        .filter(|e| !quick_set.contains(e))
                        .collect();
                    if slow_exercises.is_empty() {
                        info!(
                            "No slow-bench exercises for language: {} (all are quick-bench)",
                            language
                        );
                        continue;
                    }
                    for exercise_name in slow_exercises {
                        if !retry
                            && self.result_exists(
                                &exercise_name,
                                &agent_name,
                                effective_model,
                                language,
                            )
                        {
                            debug!(
                                "Skipping slow-bench exercise: {} for language: {} (already completed successfully)",
                                exercise_name, language
                            );
                            continue;
                        }

                        let key = (agent_name.clone(), language.clone(), exercise_name.clone());
                        if !retry && existing_keys.contains(&key) {
                            debug!(
                                "Skipping slow-bench exercise: {} for language: {} (already in queue)",
                                exercise_name, language
                            );
                            continue;
                        }

                        let item = BenchmarkQueueItem::new(
                            agent_name.clone(),
                            model.clone(),
                            thinking_level.clone(),
                            language.clone(),
                            exercise_name.clone(),
                            retry,
                        );
                        items.push(item);
                    }
                }
            }
            Some("__quick__") => {
                // Quick bench mode - use curated list of fast exercises
                for language in &languages {
                    let quick_exercises = QuickBenchConfig::get_exercises_for_language(language);
                    if quick_exercises.is_empty() {
                        warn!(
                            "No quick-bench exercises defined for language: {}",
                            language
                        );
                        continue;
                    }
                    for exercise_name in quick_exercises {
                        // Skip if already completed successfully (unless retry)
                        if !retry
                            && self.result_exists(
                                &exercise_name,
                                &agent_name,
                                effective_model,
                                language,
                            )
                        {
                            debug!(
                                "Skipping quick-bench exercise: {} for language: {} (already completed successfully)",
                                exercise_name, language
                            );
                            continue;
                        }

                        // Skip if already in queue (unless retry)
                        let key = (agent_name.clone(), language.clone(), exercise_name.clone());
                        if !retry && existing_keys.contains(&key) {
                            debug!(
                                "Skipping quick-bench exercise: {} for language: {} (already in queue)",
                                exercise_name, language
                            );
                            continue;
                        }

                        let item = BenchmarkQueueItem::new(
                            agent_name.clone(),
                            model.clone(),
                            thinking_level.clone(),
                            language.clone(),
                            exercise_name.clone(),
                            retry,
                        );
                        items.push(item);
                    }
                }
            }
            Some(exercise_name) => {
                // Single exercise specified - create one item per language for that exercise
                if languages.is_empty() {
                    tracing::error!("ERROR: No languages provided for single exercise mode!");
                    return items;
                }

                // Sanity check: if we have more than expected languages, log a warning
                if languages.len() > 1 {
                    tracing::warn!(
                        "WARNING: Expected 1 language for single exercise mode, got {}",
                        languages.len()
                    );
                }

                // Create exactly ONE item per language in the list
                for language in &languages {
                    if !retry
                        && self.result_exists(exercise_name, &agent_name, effective_model, language)
                    {
                        info!(
                            "Skipping exercise: {} for language: {} (already completed successfully)",
                            exercise_name, language
                        );
                        continue;
                    }

                    // Skip if already in queue (unless retry)
                    let key = (
                        agent_name.clone(),
                        language.clone(),
                        exercise_name.to_string(),
                    );
                    if !retry && existing_keys.contains(&key) {
                        debug!(
                            "Skipping exercise: {} for language: {} (already in queue)",
                            exercise_name, language
                        );
                        continue;
                    }

                    let item = BenchmarkQueueItem::new(
                        agent_name.clone(),
                        model.clone(),
                        thinking_level.clone(),
                        language.clone(),
                        exercise_name.to_string(),
                        retry,
                    );
                    items.push(item);
                }
            }
            None => {
                // No specific exercise - expand to individual items for each language/exercise combination
                for language in &languages {
                    let exercises = self.exercise_runner.get_exercises_for_language(language);
                    for exercise_name in exercises {
                        if !retry
                            && self.result_exists(
                                &exercise_name,
                                &agent_name,
                                effective_model,
                                language,
                            )
                        {
                            debug!(
                                "Skipping exercise: {} for language: {} (already completed successfully)",
                                exercise_name, language
                            );
                            continue;
                        }

                        let item = BenchmarkQueueItem::new(
                            agent_name.clone(),
                            model.clone(),
                            thinking_level.clone(),
                            language.clone(),
                            exercise_name,
                            retry,
                        );
                        items.push(item);
                    }
                }
            }
        }

        // In retry mode, sort by previous duration descending (slowest first)
        // so the longest-running exercises start earliest, maximizing pipeline utilization.
        if retry {
            let dir = self.result_service.results_dir().to_path_buf();
            let durations: std::collections::HashMap<String, u64> = items
                .iter()
                .map(|item| {
                    let key = format!(
                        "{}:{}:{}:{}",
                        item.agent_name, item.model, item.language, item.exercise
                    );
                    let dur = Self::load_previous_duration_ms(
                        &dir,
                        &item.agent_name,
                        &item.model,
                        &item.language,
                        &item.exercise,
                    );
                    (key, dur)
                })
                .collect();
            items.sort_by(|a, b| {
                let a_key = format!("{}:{}:{}:{}", a.agent_name, a.model, a.language, a.exercise);
                let b_key = format!("{}:{}:{}:{}", b.agent_name, b.model, b.language, b.exercise);
                let a_dur = durations.get(&a_key).copied().unwrap_or(0);
                let b_dur = durations.get(&b_key).copied().unwrap_or(0);
                b_dur.cmp(&a_dur)
            });
            info!(
                "Retry mode: sorted {} items by previous duration (slowest first)",
                items.len()
            );
        }

        self.queue.add_all(items.clone());
        info!("Scheduled {} queue items total", items.len());
        items
    }

    /// Schedule an AoC 2015 run: one queue item per selected day, all with
    /// `category = Aoc2015` and the given seed `user`. Days run sequentially
    /// (one queue item each), matching the confirmed one-by-one execution model.
    pub fn schedule_aoc(
        &self,
        agent_name: String,
        days: Vec<u32>,
        model: String,
        thinking_level: Option<String>,
        user: String,
        retry: bool,
    ) -> Vec<BenchmarkQueueItem> {
        let mut items = Vec::new();
        let existing = self.queue.get_active_items();
        let existing_keys: std::collections::HashSet<(String, String, String)> = existing
            .iter()
            .map(|i| (i.agent_name.clone(), i.language.clone(), i.exercise.clone()))
            .collect();

        for day in days {
            let exercise = format!("day{day:02}");
            if !retry
                && self.result_exists_in_category(
                    &exercise,
                    &agent_name,
                    &model,
                    "aoc2015",
                    Category::Aoc2015,
                )
            {
                debug!("Skipping AoC day {exercise} (already completed successfully)");
                continue;
            }
            let key = (agent_name.clone(), "aoc2015".to_string(), exercise.clone());
            if !retry && existing_keys.contains(&key) {
                debug!("Skipping AoC day {exercise} (already in queue)");
                continue;
            }
            let item = BenchmarkQueueItem::with_category(
                agent_name.clone(),
                model.clone(),
                thinking_level.clone(),
                "aoc2015".to_string(),
                exercise,
                retry,
                benchmark_types::Category::Aoc2015,
            )
            .with_aoc_user(user.clone());
            items.push(item);
        }

        self.queue.add_all(items.clone());
        info!("Scheduled {} AoC queue items", items.len());
        items
    }

    /// Schedule a SWE-bench Lite run: one queue item per selected instance, all with
    /// `category = Sweb` and `language = python`. Instances run sequentially.
    pub fn schedule_sweb(
        &self,
        agent_name: String,
        instances: Vec<String>,
        model: String,
        thinking_level: Option<String>,
        retry: bool,
    ) -> Vec<BenchmarkQueueItem> {
        let mut items = Vec::new();
        let existing = self.queue.get_active_items();
        let existing_keys: std::collections::HashSet<(String, String, String)> = existing
            .iter()
            .map(|i| (i.agent_name.clone(), i.language.clone(), i.exercise.clone()))
            .collect();

        for instance in instances {
            if !retry
                && self.result_exists_in_category(
                    &instance,
                    &agent_name,
                    &model,
                    benchmark_core::sweb_runner::SWEB_LANGUAGE,
                    Category::Sweb,
                )
            {
                debug!("Skipping SWE-bench instance {instance} (already completed successfully)");
                continue;
            }
            let key = (
                agent_name.clone(),
                benchmark_core::sweb_runner::SWEB_LANGUAGE.to_string(),
                instance.clone(),
            );
            if !retry && existing_keys.contains(&key) {
                debug!("Skipping SWE-bench instance {instance} (already in queue)");
                continue;
            }
            let item = BenchmarkQueueItem::with_category(
                agent_name.clone(),
                model.clone(),
                thinking_level.clone(),
                benchmark_core::sweb_runner::SWEB_LANGUAGE.to_string(),
                instance,
                retry,
                benchmark_types::Category::Sweb,
            );
            items.push(item);
        }

        self.queue.add_all(items.clone());
        info!("Scheduled {} SWE-bench queue items", items.len());
        items
    }

    /// Schedule an MMLU run: one queue item per sampled question, all with
    /// `category = Mmlu`, `language = question.subject` and `exercise =
    /// question.id`. MMLU runs bypass agents entirely, so every item carries
    /// `agent_name = "direct"`. The draw's `seed` and the few-shot `shots`
    /// are recorded on every item, so the run is reproducible from the queue
    /// (and from each saved result) alone. The batch runs under the global
    /// worker semaphore — see [`Self::schedule_mmlu_with_parallelism`] for a
    /// per-run concurrency override.
    pub fn schedule_mmlu(
        &self,
        questions: Vec<MmluQuestion>,
        model: String,
        shots: u8,
        seed: u64,
        retry: bool,
    ) -> Vec<BenchmarkQueueItem> {
        self.schedule_mmlu_with_parallelism(questions, model, shots, seed, retry, None, None)
    }

    /// Schedule a QA run: one queue item per question on the dispatch
    /// surface, all with the given `category`, `language = question group`
    /// (MMLU: subject) and `exercise = question id`. QA runs bypass agents
    /// entirely, so every item carries `agent_name = QA_AGENT` ("direct").
    /// The draw's `seed` and the few-shot `shots` are recorded on every
    /// item, so the run is reproducible from the queue (and from each saved
    /// result) alone. The optional `thinking_level` (issue #44) is recorded
    /// on every item when set: the run's chat-completions requests then carry
    /// it as `reasoning_effort`; `None` leaves every item's level unset and
    /// the run byte-identical to one from before the field existed. The batch
    /// runs under the global worker semaphore — see
    /// [`Self::schedule_mmlu_with_parallelism`] for a per-run concurrency
    /// override.
    ///
    /// Skip rule (QA categories only): a question with ANY saved result file
    /// under `results/{agent}-{model}/{category}/` is not re-queued unless
    /// `retry = true` — including graded-wrong results (`success: false`),
    /// which are valid QA measurements (the question was answered, and a
    /// wrong answer still counts in the ranking). A transport/infra failure
    /// saves no result file, so "result file exists" means exactly "the
    /// question was answered". The agent-based schedulers keep the older
    /// success-only skip: their failures are usually infra errors worth
    /// re-running.
    ///
    /// The pool is the caller's: MMLU draws from `benchmark_mmlu`'s committed
    /// dataset, the benchmark-qa-embedded categories will hand `pool_for`
    /// output through this scheduler's filtering and sampling (plan stages
    /// 2–4). The run-parameter fields keep their `mmlu_` names — the
    /// persisted queue format is frozen — for every QA category.
    #[allow(clippy::too_many_arguments)]
    pub fn schedule_qa(
        &self,
        category: Category,
        questions: Vec<QaItem>,
        model: String,
        shots: u8,
        seed: u64,
        retry: bool,
        parallelism: Option<u8>,
        thinking_level: Option<String>,
    ) -> Vec<BenchmarkQueueItem> {
        let batch_id = Uuid::new_v4().to_string();
        let mut items = Vec::new();
        let existing = self.queue.get_active_items();
        let existing_keys: std::collections::HashSet<(String, String, String)> = existing
            .iter()
            .map(|i| (i.agent_name.clone(), i.language.clone(), i.exercise.clone()))
            .collect();

        for question in questions {
            let id = question.id();
            let language = question.group();
            if !retry
                && self.qa_result_file_exists_in_category(id, QA_AGENT, &model, language, category)
            {
                debug!(
                    "Skipping {} question {} (already has a result, graded or not)",
                    category, id
                );
                continue;
            }
            let key = (QA_AGENT.to_string(), language.to_string(), id.to_string());
            if !retry && existing_keys.contains(&key) {
                debug!("Skipping {} question {} (already in queue)", category, id);
                continue;
            }
            let item = BenchmarkQueueItem::with_category(
                QA_AGENT.to_string(),
                model.clone(),
                thinking_level.clone(),
                language.to_string(),
                id.to_string(),
                retry,
                category,
            )
            .with_mmlu_seed(Some(seed))
            .with_mmlu_shots(Some(shots))
            .with_mmlu_batch_id(Some(batch_id.clone()))
            .with_mmlu_parallelism(parallelism);
            items.push(item);
        }

        self.queue.add_all(items.clone());
        info!(
            "Scheduled {} {} queue items (batch {}, parallelism override: {})",
            items.len(),
            category,
            batch_id,
            parallelism
                .map(|p| p.to_string())
                .unwrap_or_else(|| "global".to_string())
        );
        items
    }

    /// Schedule an MMLU run with an optional per-run concurrency override.
    ///
    /// Every schedule call mints a fresh UUID batch id and records it (with
    /// `parallelism`, when given) on every item. `parallelism = Some(p)` moves
    /// the batch onto the processor's QA override lane: the batch runs under
    /// its own batch-scoped semaphore with `p` permits — which may exceed the
    /// global queue parallelism. `parallelism = None` leaves the batch on the
    /// global worker semaphore (the batch id is still recorded, for tracing).
    ///
    /// Delegates to [`Self::schedule_qa`] with the MMLU category: the
    /// questions convert to the dispatch surface's [`QaItem`], and every
    /// outcome rule is the generalized scheduler's.
    #[allow(clippy::too_many_arguments)]
    pub fn schedule_mmlu_with_parallelism(
        &self,
        questions: Vec<MmluQuestion>,
        model: String,
        shots: u8,
        seed: u64,
        retry: bool,
        parallelism: Option<u8>,
        thinking_level: Option<String>,
    ) -> Vec<BenchmarkQueueItem> {
        let items: Vec<QaItem> = questions
            .iter()
            .map(|q| QaItem::Mmlu(benchmark_qa::MmluItem::from(q)))
            .collect();
        self.schedule_qa(
            Category::Mmlu,
            items,
            model,
            shots,
            seed,
            retry,
            parallelism,
            thinking_level,
        )
    }

    /// Load the duration (in milliseconds) from a previous result file.
    /// Returns 0 if no previous result exists or the file cannot be parsed.
    fn load_previous_duration_ms(
        results_dir: &std::path::Path,
        agent_name: &str,
        model: &str,
        language: &str,
        exercise: &str,
    ) -> u64 {
        let subdir = result_directory(agent_name, model);
        let path = results_dir.join(&subdir).join(format!(
            "result_{}_{}_{}.json",
            agent_name, language, exercise
        ));
        if !path.exists() {
            return 0;
        }
        match std::fs::read_to_string(&path) {
            Ok(content) => {
                // The serialized field is "duration" (in seconds as f64),
                // but it may also appear as "duration_ms" (in ms as u64).
                serde_json::from_str::<serde_json::Value>(&content)
                    .map(|value| {
                        value
                            .get("duration")
                            .and_then(|v| v.as_f64())
                            .map(|dur| (dur * 1000.0) as u64)
                            .or_else(|| value.get("duration_ms").and_then(|v| v.as_u64()))
                            .unwrap_or_default()
                    })
                    .unwrap_or_default()
            }
            Err(_) => 0,
        }
    }

    /// Check if a result file already exists for this exercise and was successful.
    fn result_exists(&self, exercise: &str, agent: &str, model: &str, language: &str) -> bool {
        // The ResultService knows where to find results
        self.result_service.result_file_success(
            exercise,
            agent,
            model,
            language,
            self.result_service.results_dir(),
        )
    }

    /// Check if a result file exists in a category namespace and was successful.
    /// Scheduling uses this so retry=false skips completed SWE-bench instances and
    /// AoC days, which live under results/{agent}-{model}/{category}/ rather than the
    /// top-level Polyglot namespace.
    fn result_exists_in_category(
        &self,
        exercise: &str,
        agent: &str,
        model: &str,
        language: &str,
        category: Category,
    ) -> bool {
        self.result_service.result_file_success_in_category(
            exercise,
            agent,
            model,
            language,
            category,
            self.result_service.results_dir(),
        )
    }

    /// Check if a result file exists in a category namespace, regardless of its
    /// recorded verdict (path existence only — no success parsing). The QA
    /// scheduling path uses this: a QA transport/infra failure saves no result
    /// file, so "result file exists" means the question was answered, and a
    /// graded-wrong result — a valid QA measurement — must still suppress the
    /// re-queue unless retry=true. The agent-based schedulers keep the
    /// success-only check above.
    fn qa_result_file_exists_in_category(
        &self,
        exercise: &str,
        agent: &str,
        model: &str,
        language: &str,
        category: Category,
    ) -> bool {
        self.result_service.result_file_exists_in_category(
            exercise,
            agent,
            model,
            language,
            category,
            self.result_service.results_dir(),
        )
    }

    /// Start the queue worker.
    pub async fn start_queue_worker(&self) -> bool {
        // Check if already started
        let already_started = {
            let task = self.queue_task.lock().await;
            task.is_some()
        };
        if already_started {
            return false; // Already started
        }

        let queue = self.queue.clone();
        let session_manager = self.session_manager.clone();
        let benchmark_executor = self.benchmark_executor.clone();
        let worker_semaphore = Arc::clone(&self.worker_semaphore);
        let active_workers = Arc::clone(&self.active_workers);
        let shutdown_requested = Arc::clone(&self.shutdown_requested);
        let qa_batch_semaphores = Arc::clone(&self.qa_batch_semaphores);
        let parallelism = self.config.parallelism;

        info!("Queue worker started (parallelism={})", parallelism);

        let handle = tokio::spawn(async move {
            'worker: loop {
                // Check shutdown
                {
                    let requested = shutdown_requested.lock().await;
                    if *requested {
                        info!("Queue worker shutting down");
                        break;
                    }
                }

                // QA override lane: an item carrying a per-run concurrency
                // override runs under its batch-scoped semaphore and bypasses
                // the global capacity gate and the global semaphore entirely
                // (the override may exceed the global parallelism). Dispatch
                // one such item per pass when its batch has a free permit.
                if Self::dispatch_qa_override_item(
                    &queue,
                    &session_manager,
                    &benchmark_executor,
                    &qa_batch_semaphores,
                )
                .await
                {
                    continue;
                }

                // Check capacity (global lane)
                {
                    let workers = active_workers.lock().await;
                    if *workers >= parallelism {
                        drop(workers);
                        // Wait for a notification that capacity may have freed up
                        queue.wait_for_item().await;
                        continue;
                    }
                }

                // Try to acquire a permit
                match worker_semaphore.clone().try_acquire_owned() {
                    Ok(permit) => {
                        // Forget the owned permit so we don't release it here.
                        // The worker task will release it on completion via add_permits(1).
                        permit.forget();
                    }
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                };

                // Get next item — block until something is available. The
                // global lane skips QA override items: they have their own
                // lane above and must never consume a global permit.
                let item = loop {
                    // Check shutdown again while waiting
                    {
                        let requested = shutdown_requested.lock().await;
                        if *requested {
                            worker_semaphore.add_permits(1);
                            return;
                        }
                    }

                    if let Some(item) = queue.poll_next_global() {
                        break item;
                    }

                    // Nothing for the global lane. Before sleeping, give the
                    // QA override lane another chance — a batch permit may
                    // have freed since the last check. If it dispatches, this
                    // pass's global permit goes back (the override lane never
                    // consumes one) and the loop restarts.
                    if Self::dispatch_qa_override_item(
                        &queue,
                        &session_manager,
                        &benchmark_executor,
                        &qa_batch_semaphores,
                    )
                    .await
                    {
                        worker_semaphore.add_permits(1);
                        continue 'worker;
                    }

                    // Nothing to run — wait for a notification
                    queue.wait_for_item().await;
                };
                let item_id = item.id.clone();

                // Increment active workers
                {
                    let mut workers = active_workers.lock().await;
                    *workers += 1;
                    drop(workers);
                }

                let worker_count = *active_workers.lock().await;
                info!(
                    "Starting queue item: {} - {}/{} (active workers: {}/{})",
                    item_id, item.language, item.exercise, worker_count, parallelism
                );

                // Process the item
                let queue = queue.clone();
                let session_manager = session_manager.clone();
                let benchmark_executor = benchmark_executor.clone();
                let worker_semaphore = Arc::clone(&worker_semaphore);
                let active_workers = Arc::clone(&active_workers);

                tokio::spawn(async move {
                    if let Err(e) = Self::process_queue_item(
                        &queue,
                        &session_manager,
                        &benchmark_executor,
                        item,
                    )
                    .await
                    {
                        error!("Queue item processing failed: {}", e);
                    }

                    // Decrement active workers and release permit
                    {
                        let mut workers = active_workers.lock().await;
                        *workers -= 1;
                        drop(workers);
                    }
                    worker_semaphore.add_permits(1);

                    // Wake the main loop — capacity has freed up
                    queue.notify_capacity();

                    let worker_count = *active_workers.lock().await;
                    info!(
                        "Completed queue item: {} (active workers: {})",
                        item_id, worker_count
                    );
                });
            }
        });

        {
            let mut task = self.queue_task.lock().await;
            *task = Some(handle);
        }
        true
    }

    /// Try to dispatch one QA override item: scan the pending queue for an
    /// item whose batch semaphore has a free permit, take the permit, poll
    /// that exact item and spawn its worker.
    ///
    /// This is the QA lane of the worker loop. Override items bypass the
    /// global capacity gate and the global semaphore entirely, so a batch can
    /// run wider (or narrower) than the global parallelism without starving
    /// or deadlocking the global lane. A batch whose permits are all in use
    /// is skipped, not waited on: its remaining items stay PENDING (never
    /// marked RUNNING while they wait for a permit) until a permit frees up,
    /// which wakes the loop via `notify_capacity`. Returns `true` when an
    /// item was dispatched.
    async fn dispatch_qa_override_item(
        queue: &BenchmarkQueue,
        session_manager: &SessionManager,
        benchmark_executor: &BenchmarkExecutor,
        batch_semaphores: &Arc<Mutex<HashMap<String, Arc<Semaphore>>>>,
    ) -> bool {
        for (item_id, batch_id, permits) in queue.pending_qa_overrides() {
            // One semaphore per batch id, created on first sight with the
            // permit count recorded on the batch's items. Items of one
            // schedule always agree on the count; if hand-edited queue JSON
            // disagrees, the first registration wins.
            let semaphore = {
                let mut map = batch_semaphores.lock().await;
                map.entry(batch_id.clone())
                    .or_insert_with(|| Arc::new(Semaphore::new(usize::from(permits))))
                    .clone()
            };

            let permit = match semaphore.clone().try_acquire_owned() {
                Ok(permit) => permit,
                // Batch at capacity: leave the item PENDING, try the next.
                Err(_) => continue,
            };

            // Permit in hand: poll the exact item. If it vanished between the
            // scan and the poll (cancelled in the meantime), hand the permit
            // back and move on.
            let Some(item) = queue.poll_by_id(&item_id) else {
                semaphore.add_permits(1);
                continue;
            };
            // Forget the owned permit so it is not released here; the worker
            // task returns it to the batch semaphore on completion.
            permit.forget();

            info!(
                "Starting QA queue item: {} - {}/{} (batch {}, parallelism {})",
                item_id, item.language, item.exercise, batch_id, permits
            );

            // Process the item
            let queue = queue.clone();
            let session_manager = session_manager.clone();
            let benchmark_executor = benchmark_executor.clone();

            tokio::spawn(async move {
                if let Err(e) =
                    Self::process_queue_item(&queue, &session_manager, &benchmark_executor, item)
                        .await
                {
                    error!("Queue item processing failed: {}", e);
                }

                // Return the batch permit and wake the loop: the next item of
                // this batch (or of another batch) may now fit. Override items
                // do not occupy a global worker slot, so the global lane's
                // accounting is untouched.
                semaphore.add_permits(1);
                queue.notify_capacity();

                debug!("Completed QA queue item: {}", item_id);
            });
            return true;
        }
        false
    }

    /// Process a single queue item.
    async fn process_queue_item(
        queue: &BenchmarkQueue,
        session_manager: &SessionManager,
        benchmark_executor: &BenchmarkExecutor,
        item: BenchmarkQueueItem,
    ) -> Result<()> {
        let session = session_manager
            .create_session(
                item.agent_name.clone(),
                vec![item.language.clone()],
                item.model.clone(),
                item.thinking_level.clone(),
                Some(item.exercise.clone()),
                item.retry,
                3_600_000, // 1 hour timeout
            )
            .with_category_value(item.category)
            .with_aoc_user(item.aoc_user.clone())
            .with_mmlu_seed(item.mmlu_seed)
            .with_mmlu_shots(item.mmlu_shots);

        let mut session_clone = session.clone();
        let session_id = session.id.clone();

        // Mark queue item as running and link the session ID
        queue.set_session_id(&item.id, session_id.clone());

        info!("Starting benchmark execution for session: {}", session.id);

        // Handoff context: if a phased run finishes its agent phase, the
        // detached grading task uses this to finalize the session and queue
        // item after verification completes (see benchmark_executor).
        let grading_ctx = GradingContext {
            queue: queue.clone(),
            item_id: item.id.clone(),
            session_manager: session_manager.clone(),
            session_id: session.id.clone(),
        };

        // Execute the benchmark (session is passed mutably for output consumer setup)
        if let Err(e) = benchmark_executor
            .execute(
                &mut session_clone,
                Some(session_manager),
                Some(&grading_ctx),
            )
            .await
        {
            error!("Benchmark execution error: {:?}", e);
            queue.fail_current(&item.id);
            warn!("Queue item failed (executor error): {}", item.id);
            return Ok(());
        }

        // Wait for session to complete (with a reasonable upper bound to detect stalls).
        // The Docker container timeout is 3600s; add 5 minutes of buffer.
        let session_id = session.id.clone();
        let max_wait = Duration::from_secs(3600 + 300);
        let start_wait = tokio::time::Instant::now();
        loop {
            let current_session = session_manager.get_session(&session_id);
            match current_session {
                Some(s) if s.status == RunStatus::COMPLETED => {
                    queue.complete_current(&item.id);
                    info!("Queue item completed: {}", item.id);
                    break;
                }
                Some(s) if s.status == RunStatus::CANCELLED => {
                    // User cancelled the session — mark the item CANCELLED
                    // (not FAILED) so the UI reflects the user's intent.
                    queue.cancel_item(&item.id);
                    info!("Queue item cancelled: {}", item.id);
                    break;
                }
                Some(s) if s.status == RunStatus::FAILED => {
                    queue.fail_current(&item.id);
                    warn!("Queue item failed: {}", item.id);
                    break;
                }
                Some(s) if s.status == RunStatus::GRADING => {
                    // Agent phase handed off; the detached grading task owns the
                    // item's terminal transition. Mark the item GRADING so the
                    // dashboard's per-item status reflects the detached phase —
                    // only a RUNNING item transitions, so one cancelled mid-handoff
                    // stays terminal (the cancel path owns it). Release the worker
                    // slot now — the next item may start while grading runs.
                    if !queue.mark_grading_current(&item.id) {
                        debug!(
                            "Item {} was not RUNNING at grading handoff (cancelled?): session {}",
                            item.id, s.id
                        );
                    }
                    info!(
                        "Queue item handed off to detached grading: {} (session {})",
                        item.id, s.id
                    );
                    break;
                }
                Some(_) => {
                    if start_wait.elapsed() > max_wait {
                        queue.fail_current(&item.id);
                        error!("Queue item timed out waiting for session: {}", item.id);
                        break;
                    }
                    // Session is still running, wait a bit and check again
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                None => {
                    // Session disappeared — mark as failed after a grace period.
                    // If the session vanishes within 10s of starting, it's likely a crash.
                    if start_wait.elapsed() > Duration::from_secs(10) {
                        queue.fail_current(&item.id);
                        error!("Session not found (crashed?): {}", session_id);
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
        }

        Ok(())
    }

    /// Cancel a queue item.
    /// If the item is currently running (linked to a session), also cancels
    /// the session so its in-flight Docker container is aborted.
    pub async fn cancel_queue_item(&self, item_id: &str) -> bool {
        // Fetch the session id BEFORE cancel_item removes the item from
        // current_items.
        let session_id = self.queue.session_id_for(item_id);
        let cancelled = self.queue.cancel_item(item_id);
        if cancelled {
            if let Some(sid) = session_id {
                if self.session_manager.cancel_session(&sid) {
                    info!("Cancelled session {} for queue item {}", sid, item_id);
                } else {
                    warn!(
                        "Queue item {} cancelled but session {} not in cancellable state",
                        item_id, sid
                    );
                }
            }
        }
        cancelled
    }

    /// Get all queue items.
    pub fn get_queue_items(&self) -> Vec<BenchmarkQueueItem> {
        self.queue.get_all_items()
    }

    /// Clear pending items from queue.
    pub fn clear_pending_queue(&self) {
        self.queue.clear_pending();
    }

    /// Clear completed and cancelled items from the queue.
    pub fn clear_completed_and_cancelled(&self) -> usize {
        self.queue.clear_terminal_items()
    }

    /// Clear all items from the queue and cancel all active sessions.
    /// Returns the number of queue items removed.
    pub async fn clear_all(&self) -> usize {
        // Cancel all active sessions first
        let active = self.session_manager.get_active_sessions();
        for session in &active {
            info!("Cancelling session: {}", session.id);
            self.session_manager.cancel_session(&session.id);
        }

        // Wipe the queue
        let removed = self.queue.clear_all();
        info!(
            "Cleared all {} queue items, cancelled {} active sessions",
            removed,
            active.len()
        );
        removed
    }

    /// Get the number of currently active workers.
    pub async fn get_active_worker_count(&self) -> usize {
        *self.active_workers.lock().await
    }

    /// Get the configured parallelism limit.
    pub fn get_parallelism_limit(&self) -> usize {
        self.config.parallelism
    }

    /// Number of detached grading tasks currently in flight (agent phase done,
    /// verification still running on the item's pod).
    pub fn grading_active_count(&self) -> usize {
        self.benchmark_executor.grading_active_count()
    }

    /// Retry a failed queue item.
    pub fn retry_item(&self, item_id: &str) -> Option<BenchmarkQueueItem> {
        self.queue.retry_item(item_id)
    }

    /// Re-queue every failed item (any category) — see
    /// [`BenchmarkQueue::retry_failed`]. Returns the re-queued items.
    pub fn retry_failed_queue(&self) -> Vec<BenchmarkQueueItem> {
        self.queue.retry_failed()
    }

    /// Remove every failed item from the queue view — see
    /// [`BenchmarkQueue::remove_failed`]. Returns the number removed.
    pub fn remove_failed_queue(&self) -> usize {
        self.queue.remove_failed()
    }

    /// Test-only accessor for the underlying queue. Used by the route tests to
    /// arrange queue states no public API produces (e.g. FAILED items);
    /// nothing outside the crate's tests can reach it.
    #[cfg(test)]
    pub(crate) fn queue(&self) -> &BenchmarkQueue {
        &self.queue
    }

    /// Gracefully shut down the queue processor.
    pub async fn shutdown(&self) {
        info!("Shutting down queue processor...");
        let mut shutdown = self.shutdown_requested.lock().await;
        *shutdown = true;
        drop(shutdown);

        let mut task = self.queue_task.lock().await;
        if let Some(handle) = task.take() {
            handle.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::benchmark_executor::ExecutorConfig;
    use benchmark_types::config::Config;
    use std::fs;
    use std::path::Path;
    use tempfile::tempdir;

    /// A QueueProcessor whose executor is hermetic: the config names an explicit
    /// inference endpoint, so startup performs no endpoint probing, and the default
    /// (inactive) httpbin config performs no DNS.
    async fn test_processor(results_dir: &Path) -> QueueProcessor {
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
        QueueProcessor::new(
            SessionManager::new(),
            ResultService::empty(results_dir.to_path_buf()),
            Arc::new(executor),
            ExerciseRunner::new(Arc::new(Config::default())),
            QueueConfig { parallelism: 1 },
        )
    }

    fn write_category_result(
        results_dir: &Path,
        category: &str,
        language: &str,
        exercise: &str,
        success: bool,
    ) {
        let dir = results_dir.join("pi-m").join(category);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(format!("result_pi_{}_{}.json", language, exercise)),
            format!(
                r#"{{"success": {}, "category": "{}", "language": "{}", "exerciseName": "{}"}}"#,
                success, category, language, exercise
            ),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn schedule_sweb_skips_completed_instances_without_retry() {
        let results = tempdir().expect("tempdir");
        write_category_result(results.path(), "sweb", "python", "inst-1", true);

        let processor = test_processor(results.path()).await;
        let items = processor.schedule_sweb(
            "pi".to_string(),
            vec!["inst-1".to_string(), "inst-2".to_string()],
            "m".to_string(),
            None,
            false,
        );
        assert_eq!(
            items.len(),
            1,
            "completed inst-1 must be skipped when retry=false"
        );
        assert_eq!(items[0].exercise, "inst-2");
    }

    #[tokio::test]
    async fn schedule_sweb_schedules_everything_with_retry() {
        let results = tempdir().expect("tempdir");
        write_category_result(results.path(), "sweb", "python", "inst-1", true);

        let processor = test_processor(results.path()).await;
        let items = processor.schedule_sweb(
            "pi".to_string(),
            vec!["inst-1".to_string(), "inst-2".to_string()],
            "m".to_string(),
            None,
            true,
        );
        assert_eq!(items.len(), 2, "retry=true must re-run completed instances");
    }

    #[tokio::test]
    async fn schedule_sweb_does_not_skip_failed_instances() {
        let results = tempdir().expect("tempdir");
        write_category_result(results.path(), "sweb", "python", "inst-1", false);

        let processor = test_processor(results.path()).await;
        let items = processor.schedule_sweb(
            "pi".to_string(),
            vec!["inst-1".to_string()],
            "m".to_string(),
            None,
            false,
        );
        assert_eq!(items.len(), 1, "a failed result must not suppress a re-run");
    }

    #[tokio::test]
    async fn schedule_aoc_skips_completed_days_without_retry() {
        let results = tempdir().expect("tempdir");
        write_category_result(results.path(), "aoc2015", "aoc2015", "day01", true);

        let processor = test_processor(results.path()).await;
        let items = processor.schedule_aoc(
            "pi".to_string(),
            vec![1, 2],
            "m".to_string(),
            None,
            "tester".to_string(),
            false,
        );
        assert_eq!(items.len(), 1, "completed day01 must be skipped");
        assert_eq!(items[0].exercise, "day02");
    }

    // =====================================================================
    // In-flight dedupe (issue #37): RUNNING and GRADING items suppress a
    // re-schedule exactly like PENDING ones — only terminal items
    // (COMPLETED/FAILED/CANCELLED) let a re-queue through, and retry=true
    // bypasses dedupe entirely.
    // =====================================================================

    /// Seed an item as in-flight through the real worker path: add it, poll
    /// it (→ RUNNING in all three queue views), optionally advance it to
    /// GRADING. Mirrors what the queue worker does while a run is live.
    fn seed_in_flight(processor: &QueueProcessor, item: BenchmarkQueueItem, grading: bool) {
        processor.queue().add(item);
        let polled = processor.queue().poll_next().expect("seeded item polls");
        if grading {
            assert!(processor.queue().mark_grading_current(&polled.id));
        }
    }

    #[tokio::test]
    async fn schedule_aoc_skips_running_and_grading_days() {
        let results = tempdir().expect("tempdir");
        let processor = test_processor(results.path()).await;

        seed_in_flight(
            &processor,
            BenchmarkQueueItem::with_category(
                "pi".to_string(),
                "m".to_string(),
                None,
                "aoc2015".to_string(),
                "day01".to_string(),
                false,
                Category::Aoc2015,
            ),
            false, // RUNNING
        );
        seed_in_flight(
            &processor,
            BenchmarkQueueItem::with_category(
                "pi".to_string(),
                "m".to_string(),
                None,
                "aoc2015".to_string(),
                "day02".to_string(),
                false,
                Category::Aoc2015,
            ),
            true, // GRADING
        );

        let items = processor.schedule_aoc(
            "pi".to_string(),
            vec![1, 2, 3],
            "m".to_string(),
            None,
            "tester".to_string(),
            false,
        );
        assert_eq!(
            items.len(),
            1,
            "in-flight day01 (RUNNING) and day02 (GRADING) must suppress a re-schedule"
        );
        assert_eq!(items[0].exercise, "day03");

        let items = processor.schedule_aoc(
            "pi".to_string(),
            vec![1, 2, 3],
            "m".to_string(),
            None,
            "tester".to_string(),
            true,
        );
        assert_eq!(items.len(), 3, "retry=true bypasses dedupe");
    }

    #[tokio::test]
    async fn schedule_sweb_skips_running_instance() {
        let results = tempdir().expect("tempdir");
        let processor = test_processor(results.path()).await;

        seed_in_flight(
            &processor,
            BenchmarkQueueItem::with_category(
                "pi".to_string(),
                "m".to_string(),
                None,
                benchmark_core::sweb_runner::SWEB_LANGUAGE.to_string(),
                "inst-1".to_string(),
                false,
                Category::Sweb,
            ),
            false, // RUNNING
        );

        let items = processor.schedule_sweb(
            "pi".to_string(),
            vec!["inst-1".to_string(), "inst-2".to_string()],
            "m".to_string(),
            None,
            false,
        );
        assert_eq!(
            items.len(),
            1,
            "the RUNNING instance must suppress its re-queue"
        );
        assert_eq!(items[0].exercise, "inst-2");

        let items = processor.schedule_sweb(
            "pi".to_string(),
            vec!["inst-1".to_string(), "inst-2".to_string()],
            "m".to_string(),
            None,
            true,
        );
        assert_eq!(items.len(), 2, "retry=true bypasses dedupe");
    }

    #[tokio::test]
    async fn schedule_mmlu_skips_running_question() {
        let results = tempdir().expect("tempdir");
        let processor = test_processor(results.path()).await;

        seed_in_flight(
            &processor,
            BenchmarkQueueItem::with_category(
                QA_AGENT.to_string(),
                "m".to_string(),
                None,
                "college_biology".to_string(),
                "college_biology-0001".to_string(),
                false,
                Category::Mmlu,
            ),
            true, // GRADING — the detached grading task has not saved yet
        );

        let questions = vec![
            mmlu_question("college_biology-0001", "college_biology"),
            mmlu_question("college_biology-0002", "college_biology"),
        ];
        let items = processor.schedule_mmlu(questions.clone(), "m".to_string(), 0, 7, false);
        assert_eq!(
            items.len(),
            1,
            "the GRADING question must suppress its re-queue"
        );
        assert_eq!(items[0].exercise, "college_biology-0002");

        let items = processor.schedule_mmlu(questions, "m".to_string(), 0, 7, true);
        assert_eq!(items.len(), 2, "retry=true bypasses dedupe");
    }

    #[tokio::test]
    async fn schedule_batch_skips_running_exercise() {
        let results = tempdir().expect("tempdir");
        let processor = test_processor(results.path()).await;

        seed_in_flight(
            &processor,
            BenchmarkQueueItem::new(
                "pi".to_string(),
                "m".to_string(),
                None,
                "rust".to_string(),
                "two-sum".to_string(),
                false,
            ),
            false, // RUNNING
        );

        let items = processor.schedule_batch(
            "pi".to_string(),
            vec!["rust".to_string()],
            "m".to_string(),
            None,
            Some("two-sum".to_string()),
            false,
        );
        assert!(
            items.is_empty(),
            "the RUNNING exercise must suppress its re-queue"
        );

        let items = processor.schedule_batch(
            "pi".to_string(),
            vec!["rust".to_string()],
            "m".to_string(),
            None,
            Some("two-sum".to_string()),
            true,
        );
        assert_eq!(items.len(), 1, "retry=true bypasses dedupe");
    }

    // =====================================================================
    // MMLU scheduling
    // =====================================================================

    fn mmlu_question(id: &str, subject: &str) -> MmluQuestion {
        MmluQuestion {
            id: id.to_string(),
            subject: subject.to_string(),
            question: format!("Question {id}?"),
            choices: ["a".into(), "b".into(), "c".into(), "d".into()],
            answer: 0,
        }
    }

    /// A saved MMLU result under the `direct` agent namespace, the way the
    /// executor writes it (`{results}/direct-m/mmlu/result_direct_...json`).
    fn write_mmlu_result(
        results_dir: &std::path::Path,
        subject: &str,
        exercise: &str,
        success: bool,
    ) {
        let dir = results_dir
            .join(benchmark_types::util::result_directory(MMLU_AGENT, "m"))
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

    /// Every MMLU item carries the direct identity, the question as exercise,
    /// the subject as language, the Mmlu category, and the recorded seed/shots.
    /// Scheduling without an override records a batch id but no parallelism.
    #[tokio::test]
    async fn schedule_mmlu_records_direct_identity_and_run_params() {
        let results = tempdir().expect("tempdir");
        let processor = test_processor(results.path()).await;
        let questions = vec![
            mmlu_question("college_biology-0001", "college_biology"),
            mmlu_question("astronomy-0002", "astronomy"),
        ];

        let items = processor.schedule_mmlu(questions, "m".to_string(), 5, 4242, false);
        assert_eq!(items.len(), 2);
        let mut batch_ids = std::collections::HashSet::new();
        for item in &items {
            assert_eq!(item.agent_name, MMLU_AGENT);
            assert_eq!(item.category, benchmark_types::Category::Mmlu);
            assert_eq!(item.mmlu_seed, Some(4242));
            assert_eq!(item.mmlu_shots, Some(5));
            assert_eq!(item.model, "m");
            assert!(!item.retry);
            // No override: the batch runs on the global semaphore, but the
            // schedule still mints a batch id for tracing.
            assert_eq!(item.mmlu_parallelism, None);
            let batch_id = item.mmlu_batch_id.as_deref().expect("batch id");
            assert!(uuid::Uuid::parse_str(batch_id).is_ok(), "uuid batch id");
            batch_ids.insert(batch_id.to_string());
        }
        assert_eq!(batch_ids.len(), 1, "one schedule = one batch id");
        assert_eq!(items[0].exercise, "college_biology-0001");
        assert_eq!(items[0].language, "college_biology");
        assert_eq!(items[1].exercise, "astronomy-0002");
        assert_eq!(items[1].language, "astronomy");
    }

    /// The parallelism override records itself (and the shared batch id) on
    /// every item; two schedules never share a batch id.
    #[tokio::test]
    async fn schedule_mmlu_with_parallelism_records_batch_and_override() {
        let results = tempdir().expect("tempdir");
        let processor = test_processor(results.path()).await;
        let questions = vec![
            mmlu_question("college_biology-0001", "college_biology"),
            mmlu_question("astronomy-0002", "astronomy"),
        ];

        let items = processor.schedule_mmlu_with_parallelism(
            questions,
            "m".to_string(),
            0,
            99,
            false,
            Some(8),
            None,
        );
        assert_eq!(items.len(), 2);
        let mut batch_ids = std::collections::HashSet::new();
        for item in &items {
            assert!(item.is_mmlu_override(), "override items take the MMLU lane");
            assert_eq!(item.mmlu_parallelism, Some(8));
            let batch_id = item.mmlu_batch_id.as_deref().expect("batch id");
            assert!(uuid::Uuid::parse_str(batch_id).is_ok());
            batch_ids.insert(batch_id.to_string());
        }
        assert_eq!(batch_ids.len(), 1);

        // A second schedule is a different batch even for the same questions.
        let items2 = processor.schedule_mmlu_with_parallelism(
            vec![mmlu_question("college_biology-0003", "college_biology")],
            "m".to_string(),
            0,
            99,
            true,
            Some(1),
            None,
        );
        assert_eq!(items2.len(), 1, "retry=true bypasses the queue dedupe");
        assert_eq!(items2[0].mmlu_parallelism, Some(1));
        assert_ne!(
            items2[0].mmlu_batch_id, items[0].mmlu_batch_id,
            "every schedule gets a fresh batch id"
        );
    }

    /// A question with a successful saved result is skipped without retry —
    /// and so is a graded-wrong one (see
    /// `schedule_mmlu_retry_reruns_and_any_result_suppresses_without_retry`):
    /// in QA categories ANY saved result file suppresses the re-queue.
    #[tokio::test]
    async fn schedule_mmlu_skips_completed_questions_without_retry() {
        let results = tempdir().expect("tempdir");
        write_mmlu_result(
            results.path(),
            "college_biology",
            "college_biology-0001",
            true,
        );

        let processor = test_processor(results.path()).await;
        let questions = vec![
            mmlu_question("college_biology-0001", "college_biology"),
            mmlu_question("college_biology-0002", "college_biology"),
        ];
        let items = processor.schedule_mmlu(questions, "m".to_string(), 0, 7, false);
        assert_eq!(
            items.len(),
            1,
            "the completed question must be skipped when retry=false"
        );
        assert_eq!(items[0].exercise, "college_biology-0002");
    }

    /// The QA skip rule: ANY saved result file suppresses the re-queue without
    /// retry — including a graded-wrong (success=false) result, which is a valid
    /// QA measurement (the question was answered; a wrong answer still counts in
    /// the ranking). retry=true re-runs both questions.
    #[tokio::test]
    async fn schedule_mmlu_retry_reruns_and_any_result_suppresses_without_retry() {
        let results = tempdir().expect("tempdir");
        write_mmlu_result(
            results.path(),
            "college_biology",
            "college_biology-0001",
            true,
        );
        write_mmlu_result(
            results.path(),
            "college_biology",
            "college_biology-0002",
            false,
        );

        let processor = test_processor(results.path()).await;
        let questions = vec![
            mmlu_question("college_biology-0001", "college_biology"),
            mmlu_question("college_biology-0002", "college_biology"),
        ];

        // Without retry: BOTH questions are skipped — the successful 0001 and
        // the graded-wrong 0002 alike. A graded-wrong result is a valid QA
        // measurement and never re-queues on its own.
        let items = processor.schedule_mmlu(questions.clone(), "m".to_string(), 0, 7, false);
        assert!(
            items.is_empty(),
            "a graded-wrong result suppresses the re-queue like any other result"
        );

        // With retry: both run.
        let items = processor.schedule_mmlu(questions, "m".to_string(), 0, 7, true);
        assert_eq!(
            items.len(),
            2,
            "retry=true re-runs questions with any saved result"
        );
    }

    /// A blank seed generates a fresh one; two generations diverge (the draw
    /// must be reproducible per recorded seed, but not the same across runs).
    #[test]
    fn generate_mmlu_seed_is_fresh_and_diverges() {
        let a = generate_mmlu_seed();
        let b = generate_mmlu_seed();
        assert_ne!(a, b, "consecutive seeds must diverge");
    }
}
