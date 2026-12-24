//! BenchmarkExecutor - mirrors Java BenchmarkExecutor.java
//! Executes benchmark runs for a given session.
//! Integrates with benchmark-core's ExerciseRunner and ResultPersister.

use crate::cluster::{PodDependencyMirror, PodSandboxConfig, PodSandboxFactory};
use crate::models::queue::BenchmarkQueue;
use crate::models::session::BenchmarkSession;
use crate::models::status::RunStatus;
use crate::services::result_service::ResultService;
use crate::services::session_manager::SessionManager;
use anyhow::{Context, Result};
use benchmark_core::agent::{
    ClaudeAgent, ClaudeMessageProcessor, PiAgent, PiMessageProcessor, ReferenceAgent,
};
use benchmark_core::docker::DockerClient;
use benchmark_core::exercise_runner::ExerciseRunner;
use benchmark_core::mmlu_client::{MmluClient, MmluClientError, ProgressThrottle, QaProgressEvent};
use benchmark_core::persistence::ResultPersister;
use benchmark_core::sandbox::{DockerSandboxFactory, SandboxFactory};
use benchmark_mmlu::MmluQuestion;
use benchmark_qa::aime::AimeQuestion;
use benchmark_qa::gpqa::GpqaQuestion;
use benchmark_qa::mmlupro::MmluProQuestion;
use benchmark_types::agent::Agent;
use benchmark_types::agent::AgentResult;
use benchmark_types::agent::{PhasedOutcome, VerificationHandle};
use benchmark_types::cancellation::CancellationToken;
use benchmark_types::config::Config;
use benchmark_types::config::SandboxMode;
use benchmark_types::util::result_directory;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tracing::{error, info, warn};

/// Configuration for benchmark execution.
#[derive(Debug, Clone)]
pub struct ExecutorConfig {
    /// Path to config.yaml
    pub config_path: String,
    /// Override results directory (from RESULTS_DIR env var).
    /// If set, overrides output.results_dir from config.yaml.
    pub results_dir_override: Option<std::path::PathBuf>,
    /// The web server's `server.port`, used to build the validator URL the AoC
    /// agent reaches at `host.docker.internal:<port>/api/aoc/validate`.
    pub web_port: u16,
}

impl Default for ExecutorConfig {
    fn default() -> Self {
        Self {
            config_path: "config.yaml".to_string(),
            results_dir_override: None,
            web_port: 8081,
        }
    }
}

/// One benchmark run request, shared by the three `execute_*` paths below.
///
/// Each of them took the same seven positional arguments, where a swapped `model` /
/// `agent_name` pair compiles and simply benchmarks the wrong thing.
struct RunRequest<'a> {
    /// The agent adapter the exercises run through.
    agent: Arc<dyn Agent + Send + Sync>,
    /// Languages to run. The AoC path ignores this: one queue item is one day.
    languages: &'a [String],
    model: &'a str,
    thinking_level: Option<&'a str>,
    agent_name: &'a str,
    cancellation_token: Option<CancellationToken>,
    /// Set on the web queue path: when a phased run finishes its agent phase,
    /// the grading task this context is handed to finalizes the session and
    /// queue item after verification completes in the background.
    grading: Option<&'a GradingContext>,
}

/// Everything the detached grading task needs to finalize a handed-off run.
/// Built by the queue processor (which owns the queue item and the session);
/// both handles are cheap clones sharing state with the live queue/manager.
pub struct GradingContext {
    pub queue: BenchmarkQueue,
    pub item_id: String,
    pub session_manager: SessionManager,
    pub session_id: String,
}

/// Finalizes the session and queue item of a handed-off (grading) run,
/// exactly once. If the grading task dies without finalizing — panic, abort —
/// `Drop` marks the run FAILED so the item never sticks in GRADING, and it
/// releases the in-flight grading counter. A user cancellation wins: a session
/// or item already in a terminal state is never overwritten.
struct FinalizeGuard {
    session_manager: SessionManager,
    queue: BenchmarkQueue,
    item_id: String,
    session_id: String,
    grading_active: Arc<AtomicUsize>,
    finalized: bool,
}

impl FinalizeGuard {
    fn new(
        session_manager: SessionManager,
        queue: BenchmarkQueue,
        item_id: String,
        session_id: String,
        grading_active: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            session_manager,
            queue,
            item_id,
            session_id,
            grading_active,
            finalized: false,
        }
    }

    /// Terminal transition for session + queue item. `increment` bumps the
    /// session's completed counter (COMPLETED/FAILED; a cancelled run does
    /// not count); `output` is emitted to the session (the grading verdict
    /// summary); `error` becomes the session's error message.
    fn finalize(
        &mut self,
        status: RunStatus,
        output: Option<&str>,
        error: Option<&str>,
        increment: bool,
    ) {
        if self.finalized {
            return;
        }
        self.finalized = true;

        if let Some(mut session) = self.session_manager.get_session(&self.session_id) {
            let already_terminal = matches!(
                session.status,
                RunStatus::COMPLETED | RunStatus::FAILED | RunStatus::CANCELLED
            );
            if !already_terminal {
                if let Some(line) = output {
                    session.emit_output(line);
                }
                if let Some(err) = error {
                    session.set_error_message(err);
                }
                if increment {
                    session.increment_completed();
                }
                if status == RunStatus::COMPLETED {
                    session.complete();
                } else {
                    session.status = status;
                    session.finished_at = Some(chrono::Utc::now());
                }
                self.session_manager.update_session(session);
            }
        }

        // Queue item: cancel_item/complete_current/fail_current are all
        // no-ops against an already-terminal item (cancel removes it from
        // current_items, and complete/fail require that removal).
        match status {
            RunStatus::CANCELLED => {
                self.queue.cancel_item(&self.item_id);
            }
            RunStatus::COMPLETED => {
                self.queue.complete_current(&self.item_id);
            }
            _ => {
                self.queue.fail_current(&self.item_id);
            }
        }
    }
}

impl Drop for FinalizeGuard {
    fn drop(&mut self) {
        self.grading_active.fetch_sub(1, Ordering::Relaxed);
        if !self.finalized {
            warn!(
                "Grading task ended without finalizing item {} (session {}) — marking FAILED",
                self.item_id, self.session_id
            );
            self.finalize(
                RunStatus::FAILED,
                Some("Grading task ended unexpectedly\n"),
                Some("grading task ended unexpectedly"),
                false,
            );
        }
    }
}

/// Phase B plus finalization for a handed-off run. Runs detached on its own
/// task after the worker slot was released. The guard guarantees a terminal
/// session/item transition on every exit path (its `Drop` fires even on a
/// panic inside `complete`); the handle's own `Drop` tears the pod down and
/// removes the work dir.
// The argument list is the fixed wiring shape of a handoff (handle, token,
// persistence deps, identity, guard); grouping them would only move the
// unpacking into the one caller.
#[allow(clippy::too_many_arguments)]
async fn run_grading_task(
    handle: Arc<dyn VerificationHandle>,
    cancellation: Option<CancellationToken>,
    persister: Arc<ResultPersister>,
    result_service: Option<Arc<ResultService>>,
    results_dir: std::path::PathBuf,
    agent_name: String,
    model: String,
    language: String,
    display_name: String,
    mut guard: FinalizeGuard,
) {
    let outcome = handle.complete().await;

    // A cancellation fired during grading wins over the verdict: the session
    // and item end CANCELLED (the cancel path already moved the item), even
    // if the eval happened to finish.
    let cancelled = cancellation.as_ref().is_some_and(|t| t.is_cancelled());

    match outcome {
        Ok(result) => {
            // Mirror the monolithic path: the result is saved even when the
            // run failed — a failure result is the product — and a cancelled
            // run's killed-eval result is saved too; save_result's overwrite
            // rules (failure never overwrites success) protect prior results.
            let saved = persister
                .save_result(&result, &agent_name, &model, &results_dir)
                .with_context(|| {
                    format!(
                        "Failed to save graded result for {}/{}",
                        language, result.exercise_name
                    )
                });
            match saved {
                Ok(path) => {
                    if let Some(rs) = &result_service {
                        rs.update_single_result(&path);
                    }
                }
                Err(e) => warn!("{:#}", e),
            }

            let status = if cancelled {
                RunStatus::CANCELLED
            } else if result.success {
                RunStatus::COMPLETED
            } else {
                RunStatus::FAILED
            };
            let output = format!(
                "Grading complete for {}: {}\n",
                display_name,
                result.output.trim()
            );
            let error_message = if status == RunStatus::FAILED {
                Some(format!(
                    "{} failed: {}",
                    display_name,
                    result.error_message.as_deref().unwrap_or("unknown")
                ))
            } else {
                None
            };
            info!(
                "Grading finished for {} ({}), grading_duration_ms={:?}",
                display_name, status, result.grading_duration_ms
            );
            guard.finalize(status, Some(&output), error_message.as_deref(), !cancelled);
        }
        Err(e) => {
            if cancelled {
                // User cancellation wins over the grading error: the eval/test
                // run was killed by the token — that is not a failure.
                guard.finalize(
                    RunStatus::CANCELLED,
                    Some(&format!("Grading cancelled for {}\n", display_name)),
                    None,
                    false,
                );
            } else {
                error!("Grading failed for {}: {:#}", display_name, e);
                guard.finalize(
                    RunStatus::FAILED,
                    Some(&format!("Grading failed for {}\n", display_name)),
                    Some(&format!("Grading failed: {:#}", e)),
                    true,
                );
            }
        }
    }
}

/// Executes benchmark runs.
/// Integrates with benchmark-core's ExerciseRunner for actual Docker execution.
#[derive(Clone)]
pub struct BenchmarkExecutor {
    config: ExecutorConfig,
    /// Local `docker run` or cluster pod; agents ask it for one sandbox per exercise.
    sandbox_factory: Arc<dyn SandboxFactory>,
    pub(crate) exercise_runner: Arc<ExerciseRunner>,
    pub(crate) persister: Arc<ResultPersister>,
    config_ref: Arc<Config>,
    /// The validator URL the agent sees: host.docker.internal locally, the Service DNS name
    /// in cluster mode.
    aoc_validator_url: String,
    result_service: Option<Arc<ResultService>>,
    /// In-flight detached grading tasks (incremented at handoff, decremented
    /// by the FinalizeGuard's Drop exactly once per task).
    grading_active: Arc<AtomicUsize>,
}

impl BenchmarkExecutor {
    /// Create a new BenchmarkExecutor.
    ///
    /// Async because it decides the inference endpoint: when config.yaml names none, the
    /// well-known local ports are probed (bounded, and only in that case), and the container's
    /// default `OPENAI_BASE_URL` is derived from whichever endpoint is adopted.
    pub async fn new(config: ExecutorConfig) -> Result<Self> {
        // A missing config file must not be fatal here: the dashboard has to start on a
        // machine where only the binary was installed. Defaults are valid by construction.
        let (mut loaded, from_file) = Config::load_or_default(&config.config_path)?;
        if !from_file {
            tracing::warn!(
                "Config file {} not found — using built-in defaults",
                config.config_path
            );
        }
        benchmark_core::endpoint::resolve_endpoints(&mut loaded).await;
        // Resolve the pinned httpbin stand-in's address once, at startup, by host-side DNS
        // (never hardcoded — the ingress address has moved before). A failed resolve costs a
        // startup message, not a silently wrong run.
        let httpbin = benchmark_core::httpbin::resolve(&loaded.docker.httpbin).await;
        let config_ref = Arc::new(loaded);

        // Local web startup has historically tolerated a partially-written config; cluster mode
        // must not, because an empty image or namespace would fail at the first Job. Validate
        // only in cluster mode so a local dashboard keeps starting on a bare install.
        if config_ref.sandbox.mode == SandboxMode::Cluster {
            config_ref
                .validate()
                .context("cluster sandbox configuration is invalid")?;
        }

        let mut docker_config = benchmark_core::docker::DockerConfig::from(&config_ref.docker);
        docker_config.httpbin = httpbin.clone();
        // Local SWE-bench runs inject pi from the agent image into a per-instance task image
        // that does not carry it. The shared runner image already has pi, so this only affects
        // `create_with_image` runs (SWE-bench Lite).
        if config_ref.sandbox.mode == SandboxMode::Local
            && !config_ref.sandbox.agent_image.trim().is_empty()
        {
            docker_config.agent_image = Some(config_ref.sandbox.agent_image.clone());
        }
        let docker_client = Arc::new(DockerClient::new(docker_config));

        // The execution boundary is chosen once at startup. Local mode keeps the historical
        // DockerClient path; cluster mode creates one Job per exercise and drives it by exec.
        let sandbox_factory: Arc<dyn SandboxFactory> = match config_ref.sandbox.mode {
            SandboxMode::Local => Arc::new(DockerSandboxFactory::new((*docker_client).clone())),
            SandboxMode::Cluster => {
                let mut environment = docker_client.get_config().environment().clone();
                // `DockerConfig::from` fills in a `host.docker.internal:8080` default for the
                // container-on-the-host case. A pod on another node cannot resolve that name, so
                // when the user has not set OPENAI_BASE_URL explicitly, use the configured
                // inference endpoint verbatim.
                if !config_ref
                    .docker
                    .environment_map()
                    .contains_key("OPENAI_BASE_URL")
                {
                    if let Some(endpoint) = config_ref.inference_endpoint.as_ref() {
                        environment.insert("OPENAI_BASE_URL".to_string(), endpoint.clone());
                    }
                }
                let mut pod_config =
                    PodSandboxConfig::from_config(&config_ref.sandbox, environment)
                        .with_per_command_timeout(config_ref.docker.per_command_timeout)
                        .with_httpbin(httpbin);
                if let Some(mirror) =
                    PodDependencyMirror::from_config(&config_ref.docker.dependency_mirror)
                {
                    pod_config = pod_config.with_dependency_mirror(mirror);
                }
                Arc::new(
                    PodSandboxFactory::new(pod_config)
                        .await
                        .context("failed to initialise cluster sandbox mode")?,
                )
            }
        };

        let exercise_runner = Arc::new(ExerciseRunner::new_with_docker(
            config_ref.clone(),
            Arc::clone(&docker_client),
        ));
        let persister = Arc::new(ResultPersister::new());

        let aoc_validator_url = match config_ref.sandbox.mode {
            SandboxMode::Local => crate::services::aoc_validator::validator_url(config.web_port),
            SandboxMode::Cluster => {
                crate::services::aoc_validator::validator_url_in_cluster(config.web_port)
            }
        };

        Ok(Self {
            config,
            sandbox_factory,
            exercise_runner,
            persister,
            config_ref,
            aoc_validator_url,
            result_service: None,
            grading_active: Arc::new(AtomicUsize::new(0)),
        })
    }

    /// Execute a benchmark run for the given session.
    ///
    /// This method runs exercises for all languages in the session.
    /// Mirrors Java BenchmarkExecutor.execute().
    pub async fn execute(
        &self,
        session: &mut BenchmarkSession,
        session_manager: Option<&SessionManager>,
        grading: Option<&GradingContext>,
    ) -> Result<()> {
        // Per-session cancellation signal. Fired by SessionManager::cancel_session;
        // consulted at exercise boundaries and attached to agents so in-flight
        // Docker runs abort promptly when the user cancels.
        let cancellation_token =
            session_manager.and_then(|sm| sm.get_cancellation_token(&session.id));

        // Run the body in an inner function so the finalize block always runs
        // even when execute_inner returns Err. This prevents the session from
        // staying stuck in RUNNING when an error propagates via ?.
        let result = async {
            session.start();
            // Update session manager if provided
            if let Some(sm) = session_manager {
                sm.update_session(session.clone());
            }

            let languages = session.languages.clone();
            let agent_name = session.agent_name.clone();
            let model = session.model.clone(); // Required, never None
            let thinking_level = session.thinking_level.clone();
            let exercise_name = session.exercise_name.clone();

            // Reference agent ignores model — always use "reference" to avoid
            // mixing reference results into model-specific directories.
            let model = if agent_name == "reference" {
                "reference".to_string()
            } else {
                model
            };

            info!(
                "Starting benchmark execution: agent={}, languages={:?}, model={:?}, thinking_level={:?}, exercise={:?}",
                agent_name, languages, model, thinking_level, exercise_name
            );

            // QA runs (MMLU, GPQA, MMLU-Pro and AIME) are answered by a direct
            // chat-completions call — no agent, no sandbox, no detached
            // grading. Dispatch before agent construction so a `direct` QA
            // session can never fall into the ClaudeAgent fallback below.
            if session.category.is_qa() {
                self.execute_qa(session, cancellation_token.as_ref())
                    .await?;
                return Ok::<(), anyhow::Error>(());
            }

            // Create output consumer for live streaming to web UI
            let output_consumer = session.make_output_consumer();

            // Create agent based on agent name, wiring up message processors for streaming
            let agent: Arc<dyn Agent + Send + Sync> = match agent_name.as_str() {
                "reference" => {
                    let ref_agent =
                        ReferenceAgent::with_sandbox_factory(self.sandbox_factory.clone());
                    ref_agent.set_output_consumer(output_consumer);
                    Arc::new(ref_agent)
                }
                "pi" => {
                    let mut pi_agent =
                        PiAgent::with_sandbox_factory(self.sandbox_factory.clone());
                    let pi_processor = PiMessageProcessor::new(Some(output_consumer));
                    pi_agent.set_message_processor(pi_processor);
                    Arc::new(pi_agent)
                }
                _ => {
                    let mut claude_agent =
                        ClaudeAgent::with_sandbox_factory(self.sandbox_factory.clone());
                    let claude_processor = ClaudeMessageProcessor::new(Some(output_consumer));
                    claude_agent.set_message_processor(claude_processor);
                    Arc::new(claude_agent)
                }
            };

            // Attach the session cancellation token so in-flight Docker runs
            // abort when the user cancels (default no-op for agents that
            // don't support cancellation).
            agent.set_cancellation_token(cancellation_token.clone());

            let model_str = &model;
            let request = RunRequest {
                agent,
                languages: &languages,
                model: model_str,
                thinking_level: thinking_level.as_deref(),
                agent_name: &agent_name,
                cancellation_token: cancellation_token.clone(),
                grading,
            };
            if session.category == benchmark_types::Category::Aoc2015 {
                // AoC runs are one day per session (one queue item per day), so the
                // session's single exercise is the day. Run it through the AoC path.
                self.execute_aoc(session, &request, exercise_name.as_deref())
                    .await?;
            } else if session.category == benchmark_types::Category::Sweb {
                // SWE-bench runs are one instance per session (one queue item per instance).
                self.execute_sweb(session, &request, exercise_name.as_deref())
                    .await?;
            } else if let Some(ref _exercise) = exercise_name {
                self.execute_single_exercise(session, &request).await?;
            } else {
                self.execute_all_exercises(session, &request).await?;
            }

            Ok::<(), anyhow::Error>(())
        }.await;

        // Finalize: always run regardless of whether execute_inner succeeded or errored.
        if session.status != RunStatus::GRADING {
            session.emit_output("Benchmark execution completed\n");
        }
        // If the execution returned an error, mark as FAILED.
        if let Err(err) = &result {
            session.status = RunStatus::FAILED;
            let err_msg = format!("{:?}", err);
            session.set_error_message(&err_msg);
            session.emit_output(&format!("Execution error: {}\n", err_msg));
        }
        // Preserve FAILED/CANCELLED status set by inner execution paths.
        // If the user cancelled (token fired) but this local session copy
        // never observed the manager's status change, mark it CANCELLED here
        // so the status propagates back to the manager and queue.
        if cancellation_token
            .as_ref()
            .is_some_and(|t| t.is_cancelled())
        {
            session.status = RunStatus::CANCELLED;
        }
        // Only transition to COMPLETED if the session is not already in a terminal failure state.
        match session.status {
            // Handed off to detached grading: the grading task owns the terminal
            // transition (FinalizeGuard). GRADING is pushed to the manager so the
            // queue worker sees it and releases the slot.
            RunStatus::GRADING => {}
            RunStatus::FAILED | RunStatus::CANCELLED => {
                session.finished_at = Some(chrono::Utc::now());
            }
            _ => session.complete(),
        }
        // Update session manager with final status — ALWAYS, even on error.
        if let Some(sm) = session_manager {
            sm.update_session(session.clone());
        }

        result
    }

    /// Run one QA question: direct chat-completions call, inline grading.
    ///
    /// The category-parameterized entry point (generalized from
    /// `execute_mmlu`): dispatches on the session's QA category through the
    /// [`QaItem`](benchmark_qa::QaItem) surface. MMLU runs through
    /// [`Self::execute_qa_mmlu`], GPQA through [`Self::execute_qa_gpqa`],
    /// MMLU-Pro through [`Self::execute_qa_mmlupro`], and AIME through
    /// [`Self::execute_qa_aime`]; their outcome rules are the same. Every QA
    /// category has an execution path — a session in a category WITHOUT one
    /// must never fall into an agent path it cannot run, so the fallback arm
    /// fails loudly (there is no pathless QA category left today; the arm is
    /// the guard for any future one).
    ///
    /// No agent, no sandbox, and no detached grading task — QA never enters
    /// GRADING. The request goes straight to the inference endpoint; the reply
    /// is graded inline (an unparseable reply is graded wrong). Session
    /// outcome rules:
    ///
    /// - graded correct or wrong → a result is saved and the session ends
    ///   COMPLETED (a wrong answer is the measurement, not a failure);
    /// - the result cannot be persisted → the session ends FAILED with the
    ///   concrete error and completed is not incremented — a lost result must
    ///   never look like a completed run;
    /// - transport/protocol failure → the session ends FAILED with the
    ///   concrete error and no result is saved (nothing was graded);
    /// - cancellation — before the request, mid-request, or between a
    ///   successful answer and the save — → the session ends CANCELLED and no
    ///   result is saved.
    ///
    /// Prompts and raw model replies are never emitted: only a concise verdict
    /// reaches the session output.
    async fn execute_qa(
        &self,
        session: &mut BenchmarkSession,
        cancellation: Option<&CancellationToken>,
    ) -> Result<()> {
        match session.category {
            benchmark_types::Category::Mmlu => self.execute_qa_mmlu(session, cancellation).await,
            benchmark_types::Category::Gpqa => self.execute_qa_gpqa(session, cancellation).await,
            benchmark_types::Category::MmluPro => {
                self.execute_qa_mmlupro(session, cancellation).await
            }
            benchmark_types::Category::Aime => self.execute_qa_aime(session, cancellation).await,
            other => {
                // Every QA category has an execution path today. This arm is
                // the guard for a future category added to `Category` without
                // one: a session in a category without an execution path is a
                // protocol error — fail loudly rather than silently mis-grade
                // or fall into an agent path. (`Category::is_qa` is the
                // membership the QA routes schedule against; a non-QA category
                // never reaches this dispatch.)
                session.status = RunStatus::FAILED;
                let msg = format!("no QA execution path for category {other}");
                session.set_error_message(&msg);
                session.emit_output(&format!("QA run failed: {msg}\n"));
                error!("{msg}");
                Ok(())
            }
        }
    }

    /// The MMLU execution path: the body of the former `execute_mmlu`,
    /// dispatching through the [`QaItem`](benchmark_qa::QaItem) surface
    /// (`benchmark_qa::qa_build_prompt` + `benchmark_qa::grade`). MMLU
    /// behavior is preserved byte-for-byte — the surface reproduces the
    /// frozen letter-format prompt and the `parse_answer` letter grading
    /// exactly. Outcome rules and the no-prompt-leak invariant are documented
    /// on [`Self::execute_qa`].
    async fn execute_qa_mmlu(
        &self,
        session: &mut BenchmarkSession,
        cancellation: Option<&CancellationToken>,
    ) -> Result<()> {
        // Check for cancellation — the token fires even though this local
        // session copy never sees the manager's status change.
        if session.status == RunStatus::CANCELLED || cancellation.is_some_and(|t| t.is_cancelled())
        {
            session.emit_output("Benchmark cancelled\n");
            return Ok(());
        }

        let agent_name = session.agent_name.clone();
        let model = session.model.clone();
        let question_id = session.exercise_name.clone().unwrap_or_default();

        // MMLU has nothing to call without an endpoint.
        let Some(client) = MmluClient::from_config(&self.config_ref) else {
            session.status = RunStatus::FAILED;
            let msg = "no inference endpoint configured — MMLU runs need \
                         `inference_endpoint` in config.yaml"
                .to_string();
            session.set_error_message(&msg);
            session.emit_output(&format!("MMLU run failed: {msg}\n"));
            error!("MMLU run {question_id}: {msg}");
            return Ok(());
        };

        // The question pool is the frozen embedded dataset; an unknown id is
        // a protocol failure of the queue, not of the model.
        let question = match benchmark_mmlu::test_questions()
            .iter()
            .find(|q| q.id == question_id)
        {
            Some(q) => q.clone(),
            None => {
                session.status = RunStatus::FAILED;
                let msg = format!("MMLU question not found in the dataset: {question_id}");
                session.set_error_message(&msg);
                session.emit_output(&format!("MMLU run failed: {msg}\n"));
                error!("{msg}");
                return Ok(());
            }
        };

        let shots = session.mmlu_shots.unwrap_or(0);
        // The dispatch surface's MMLU item + prompt: the exemplars come from
        // benchmark-mmlu's committed dev split (benchmark-qa cannot import
        // it), and the surface's `qa_build_prompt` reproduces the frozen
        // letter format over the same exemplars — byte-identical to the
        // direct `benchmark_mmlu::build_prompt` path.
        let item = benchmark_qa::QaItem::Mmlu(benchmark_qa::MmluItem::from(&question));
        let exemplar_items: Vec<benchmark_qa::MmluItem> =
            benchmark_mmlu::exemplars_for(&question.subject, shots as usize)
                .into_iter()
                .map(benchmark_qa::MmluItem::from)
                .collect();
        let exemplar_refs: Vec<&benchmark_qa::MmluItem> = exemplar_items.iter().collect();
        let prompt = benchmark_qa::qa_build_prompt(&item, shots, &exemplar_refs);

        session.emit_output(&format!(
            "Running MMLU question {} ({} shot)\n",
            question.id, shots
        ));

        let start = std::time::Instant::now();
        let start_time = chrono::Utc::now();
        // Live progress (issue #43): progress metadata only — counts and
        // timings, never the prompt and never model text — streamed to the
        // session output (and thus the dashboard preview) while the request
        // runs. The thinking level (issue #44) is extracted before the
        // reporter takes its mutable borrow of the session.
        let thinking_level = session.thinking_level.clone();
        let mut reporter = QaProgressReporter::new(session, "MMLU", question.id.as_str());
        let reply = client
            .chat_with_progress(
                &model,
                &prompt,
                cancellation,
                thinking_level.as_deref(),
                |event| reporter.handle(event),
            )
            .await;
        let duration_ms = start.elapsed().as_millis() as u64;
        let end_time = chrono::Utc::now();

        match reply {
            Err(MmluClientError::Cancelled) => {
                // The token fired mid-request: the tail of `execute` moves the
                // session to CANCELLED (the token is cancelled by definition).
                session.emit_output("Benchmark cancelled\n");
                Ok(())
            }
            Err(e) => {
                // Transport/protocol failure: not graded, nothing saved, the
                // session ends FAILED with the concrete error.
                session.status = RunStatus::FAILED;
                let msg = format!("MMLU request failed for {}: {e}", question.id);
                session.set_error_message(&msg);
                session.emit_output(&format!("MMLU run failed: {msg}\n"));
                error!("{msg}");
                Ok(())
            }
            Ok(reply) => {
                // Cancellation can fire between the endpoint's successful
                // answer and grading: a cancelled session must not save a
                // result. The outer finalize in `execute` moves the session
                // to CANCELLED (the token is cancelled by definition).
                if cancellation.is_some_and(|t| t.is_cancelled()) {
                    session.emit_output("Benchmark cancelled\n");
                    return Ok(());
                }

                // Inline grading through the dispatch surface: success means
                // correct; an unparseable reply is graded wrong. The surface's
                // `grade` uses `parse_letter(reply, 4)`, which is exactly
                // `benchmark_mmlu::parse_answer` — so `correct` and the
                // parsed letter are byte-identical to the direct path. The
                // raw reply never leaves this function.
                let grade = benchmark_qa::grade(&item, &reply);
                let correct = grade.is_correct();
                let parsed = match grade.parsed() {
                    Some(benchmark_qa::QaParsed::Letter(letter)) => Some(letter),
                    _ => None,
                };
                let verdict = mmlu_verdict(&question, parsed);

                let result = AgentResult::builder()
                    .category(benchmark_types::Category::Mmlu)
                    .exercise_name(question.id.clone())
                    .language(question.subject.clone())
                    .success(correct)
                    .exit_code(i32::from(!correct))
                    .output(verdict.clone())
                    .duration_ms(duration_ms)
                    .start_time(start_time.to_rfc3339())
                    .end_time(end_time.to_rfc3339())
                    .model(model.clone())
                    .mmlu_seed(session.mmlu_seed)
                    .mmlu_shots(Some(shots))
                    .mmlu_graded(Some(true))
                    // The reasoning-effort level the run was scheduled with
                    // (issue #44): None when the form left it blank, and the
                    // saved result then records no level.
                    .thinking_level(session.thinking_level.clone())
                    .build();

                session.emit_output(&format!("{verdict}\n"));
                if let Err(e) =
                    self.save_single_result(&result, &agent_name, &question.subject, &model)
                {
                    // A graded reply that cannot be persisted is a failure,
                    // not a completed run: the result would be lost while
                    // the session claimed success. End FAILED with the
                    // concrete (content-free) error; completed stays put.
                    session.status = RunStatus::FAILED;
                    let msg = format!("MMLU result could not be saved for {}: {e:#}", question.id);
                    session.set_error_message(&msg);
                    session.emit_output(&format!("MMLU run failed: {msg}\n"));
                    error!("{msg}");
                    return Ok(());
                }

                session.increment_completed();
                // A graded-wrong answer is a measurement, not a failure: the
                // session completes either way.
                session.status = RunStatus::COMPLETED;
                Ok(())
            }
        }
    }

    /// The GPQA execution path: the same direct chat-completions call, the
    /// same cancellation/watchdog/timeout path, and the same outcome rules
    /// as [`Self::execute_qa_mmlu`] — dispatching through the
    /// [`QaItem`](benchmark_qa::QaItem) surface with the GPQA variant.
    ///
    /// The pool is the full embedded 198 (`benchmark_qa::gpqa::gpqa_questions`
    /// — no stratified sampling: the choice shuffle is frozen at build time
    /// and pinned by `qa.lock.yaml`, so there is no runtime draw). The
    /// prompt is the zero-shot CoT of `benchmark_qa::gpqa::build_gpqa_prompt`
    /// via `qa_build_prompt` — zero exemplars always, and the session's
    /// `mmlu_shots`/`mmlu_seed` run-parameter fields are NOT read: GPQA
    /// samples nothing, so the result records `qa_shots = Some(0)` and
    /// `qa_seed = None` (its shuffle provenance lives in `qa.lock.yaml` and
    /// the ranking page, never the result file).
    async fn execute_qa_gpqa(
        &self,
        session: &mut BenchmarkSession,
        cancellation: Option<&CancellationToken>,
    ) -> Result<()> {
        // Check for cancellation — the token fires even though this local
        // session copy never sees the manager's status change.
        if session.status == RunStatus::CANCELLED || cancellation.is_some_and(|t| t.is_cancelled())
        {
            session.emit_output("Benchmark cancelled\n");
            return Ok(());
        }

        let agent_name = session.agent_name.clone();
        let model = session.model.clone();
        let question_id = session.exercise_name.clone().unwrap_or_default();

        // GPQA has nothing to call without an endpoint.
        let Some(client) = MmluClient::from_qa_config(&self.config_ref) else {
            session.status = RunStatus::FAILED;
            let msg = "no inference endpoint configured — GPQA runs need \
                         `inference_endpoint` in config.yaml"
                .to_string();
            session.set_error_message(&msg);
            session.emit_output(&format!("GPQA run failed: {msg}\n"));
            error!("GPQA run {question_id}: {msg}");
            return Ok(());
        };

        // The question pool is the full embedded GPQA Diamond set; an unknown
        // id is a protocol failure of the queue, not of the model.
        let question = match benchmark_qa::gpqa::gpqa_questions()
            .iter()
            .find(|q| q.id == question_id)
        {
            Some(q) => q.clone(),
            None => {
                session.status = RunStatus::FAILED;
                let msg = format!("GPQA question not found in the dataset: {question_id}");
                session.set_error_message(&msg);
                session.emit_output(&format!("GPQA run failed: {msg}\n"));
                error!("{msg}");
                return Ok(());
            }
        };

        // The dispatch surface's GPQA item + prompt: zero-shot CoT through
        // `qa_build_prompt` (no exemplars ever, no shots parameter — GPQA
        // samples nothing at runtime).
        let item = benchmark_qa::QaItem::Gpqa(question.clone());
        let prompt = benchmark_qa::qa_build_prompt(&item, 0, &[]);

        session.emit_output(&format!(
            "Running GPQA question {} (zero-shot)\n",
            question.id
        ));

        let start = std::time::Instant::now();
        let start_time = chrono::Utc::now();
        // Live progress (issue #43): progress metadata only — counts and
        // timings, never the prompt and never model text — streamed to the
        // session output (and thus the dashboard preview) while the request
        // runs. The thinking level (issue #44) is extracted before the
        // reporter takes its mutable borrow of the session.
        let thinking_level = session.thinking_level.clone();
        let mut reporter = QaProgressReporter::new(session, "GPQA", question.id.as_str());
        let reply = client
            .chat_with_progress(
                &model,
                &prompt,
                cancellation,
                thinking_level.as_deref(),
                |event| reporter.handle(event),
            )
            .await;
        let duration_ms = start.elapsed().as_millis() as u64;
        let end_time = chrono::Utc::now();

        match reply {
            Err(MmluClientError::Cancelled) => {
                // The token fired mid-request: the tail of `execute` moves the
                // session to CANCELLED (the token is cancelled by definition).
                session.emit_output("Benchmark cancelled\n");
                Ok(())
            }
            Err(e) => {
                // Transport/protocol failure: not graded, nothing saved, the
                // session ends FAILED with the concrete error.
                session.status = RunStatus::FAILED;
                let msg = format!("GPQA request failed for {}: {e}", question.id);
                session.set_error_message(&msg);
                session.emit_output(&format!("GPQA run failed: {msg}\n"));
                error!("{msg}");
                Ok(())
            }
            Ok(reply) => {
                // Cancellation can fire between the endpoint's successful
                // answer and grading: a cancelled session must not save a
                // result. The outer finalize in `execute` moves the session
                // to CANCELLED (the token is cancelled by definition).
                if cancellation.is_some_and(|t| t.is_cancelled()) {
                    session.emit_output("Benchmark cancelled\n");
                    return Ok(());
                }

                // Inline grading through the dispatch surface: the letter
                // family — the recorded post-shuffle answer index as a
                // letter; an unparseable reply is graded wrong (no LLM
                // judge, no retry). The raw reply never leaves this function.
                let grade = benchmark_qa::grade(&item, &reply);
                let correct = grade.is_correct();
                let parsed = match grade.parsed() {
                    Some(benchmark_qa::QaParsed::Letter(letter)) => Some(letter),
                    _ => None,
                };
                let verdict = gpqa_verdict(&question, parsed);

                let result = AgentResult::builder()
                    .category(benchmark_types::Category::Gpqa)
                    .exercise_name(question.id.clone())
                    .language(question.domain.clone())
                    .success(correct)
                    .exit_code(i32::from(!correct))
                    .output(verdict.clone())
                    .duration_ms(duration_ms)
                    .start_time(start_time.to_rfc3339())
                    .end_time(end_time.to_rfc3339())
                    .model(model.clone())
                    // GPQA result plumbing: graded inline (correct or wrong
                    // alike), zero-shot, and no runtime seed — the choice
                    // shuffle is frozen at build time, so its provenance
                    // lives in qa.lock.yaml and the ranking page, never the
                    // result file. qa_year/qa_part are AIME fields: None.
                    .qa_graded(Some(true))
                    .qa_shots(Some(0))
                    .qa_seed(None)
                    .qa_year(None)
                    .qa_part(None)
                    // The reasoning-effort level the run was scheduled with
                    // (issue #44): None when the form left it blank, and the
                    // saved result then records no level.
                    .thinking_level(session.thinking_level.clone())
                    .build();

                session.emit_output(&format!("{verdict}\n"));
                if let Err(e) =
                    self.save_single_result(&result, &agent_name, &question.domain, &model)
                {
                    // A graded reply that cannot be persisted is a failure,
                    // not a completed run: the result would be lost while
                    // the session claimed success. End FAILED with the
                    // concrete (content-free) error; completed stays put.
                    session.status = RunStatus::FAILED;
                    let msg = format!("GPQA result could not be saved for {}: {e:#}", question.id);
                    session.set_error_message(&msg);
                    session.emit_output(&format!("GPQA run failed: {msg}\n"));
                    error!("{msg}");
                    return Ok(());
                }

                session.increment_completed();
                // A graded-wrong answer is a measurement, not a failure: the
                // session completes either way.
                session.status = RunStatus::COMPLETED;
                Ok(())
            }
        }
    }

    /// The MMLU-Pro execution path: the same direct chat-completions call,
    /// the same cancellation/watchdog/timeout path, and the same outcome rules
    /// as [`Self::execute_qa_gpqa`] — dispatching through the
    /// [`QaItem`](benchmark_qa::QaItem) surface with the MMLU-Pro variant.
    ///
    /// The pool is the full embedded 12,032
    /// (`benchmark_qa::mmlupro::mmlupro_questions` — the pinned test split,
    /// no runtime draw: the answer letters are frozen in the dataset, so
    /// nothing is sampled or shuffled at run time). The prompt is the 0-shot /
    /// 5-shot CoT of `benchmark_qa::mmlupro` via `qa_build_prompt`: the
    /// session's `mmlu_shots` run parameter (the frozen queue-format field
    /// name, shared by every QA category) selects the renderer — 0 =
    /// zero-shot CoT, 5 = five-shot CoT with the category's validation-split
    /// exemplars, which the dispatch surface draws from the embedded
    /// validation split itself. `mmlu_seed` is NOT read: MMLU-Pro samples
    /// nothing, so the result records `qa_shots = Some(shots)` (the mode run)
    /// and `qa_seed = None` (no runtime seed exists).
    async fn execute_qa_mmlupro(
        &self,
        session: &mut BenchmarkSession,
        cancellation: Option<&CancellationToken>,
    ) -> Result<()> {
        // Check for cancellation — the token fires even though this local
        // session copy never sees the manager's status change.
        if session.status == RunStatus::CANCELLED || cancellation.is_some_and(|t| t.is_cancelled())
        {
            session.emit_output("Benchmark cancelled\n");
            return Ok(());
        }

        let agent_name = session.agent_name.clone();
        let model = session.model.clone();
        let question_id = session.exercise_name.clone().unwrap_or_default();

        // MMLU-Pro has nothing to call without an endpoint.
        let Some(client) = MmluClient::from_qa_config(&self.config_ref) else {
            session.status = RunStatus::FAILED;
            let msg = "no inference endpoint configured — MMLU-Pro runs need \
                         `inference_endpoint` in config.yaml"
                .to_string();
            session.set_error_message(&msg);
            session.emit_output(&format!("MMLU-Pro run failed: {msg}\n"));
            error!("MMLU-Pro run {question_id}: {msg}");
            return Ok(());
        };

        // The question pool is the full embedded MMLU-Pro test set; an
        // unknown id is a protocol failure of the queue, not of the model.
        let question = match benchmark_qa::mmlupro::mmlupro_questions()
            .iter()
            .find(|q| q.question_id == question_id)
        {
            Some(q) => q.clone(),
            None => {
                session.status = RunStatus::FAILED;
                let msg = format!("MMLU-Pro question not found in the dataset: {question_id}");
                session.set_error_message(&msg);
                session.emit_output(&format!("MMLU-Pro run failed: {msg}\n"));
                error!("{msg}");
                return Ok(());
            }
        };

        // The few-shot mode is the session's run parameter (the queue item's
        // `mmlu_shots` field — the frozen queue format keeps the `mmlu_`
        // names for every QA category): 0 = zero-shot CoT, 5 = five-shot CoT.
        let shots = session.mmlu_shots.unwrap_or(0);

        // The dispatch surface's MMLU-Pro item + prompt: `qa_build_prompt`
        // routes the variant to the 0-shot / 5-shot CoT renderer and draws
        // the exemplars from the embedded validation split by category —
        // the exemplar slice stays empty (the surface's debug assertion
        // enforces it).
        let item = benchmark_qa::QaItem::Mmlupro(question.clone());
        let prompt = benchmark_qa::qa_build_prompt(&item, shots, &[]);

        session.emit_output(&format!(
            "Running MMLU-Pro question {} ({} shot)\n",
            question.question_id, shots
        ));

        let start = std::time::Instant::now();
        let start_time = chrono::Utc::now();
        // Live progress (issue #43): progress metadata only — counts and
        // timings, never the prompt and never model text — streamed to the
        // session output (and thus the dashboard preview) while the request
        // runs. The thinking level (issue #44) is extracted before the
        // reporter takes its mutable borrow of the session.
        let thinking_level = session.thinking_level.clone();
        let mut reporter =
            QaProgressReporter::new(session, "MMLU-Pro", question.question_id.as_str());
        let reply = client
            .chat_with_progress(
                &model,
                &prompt,
                cancellation,
                thinking_level.as_deref(),
                |event| reporter.handle(event),
            )
            .await;
        let duration_ms = start.elapsed().as_millis() as u64;
        let end_time = chrono::Utc::now();

        match reply {
            Err(MmluClientError::Cancelled) => {
                // The token fired mid-request: the tail of `execute` moves the
                // session to CANCELLED (the token is cancelled by definition).
                session.emit_output("Benchmark cancelled\n");
                Ok(())
            }
            Err(e) => {
                // Transport/protocol failure: not graded, nothing saved, the
                // session ends FAILED with the concrete error.
                session.status = RunStatus::FAILED;
                let msg = format!("MMLU-Pro request failed for {}: {e}", question.question_id);
                session.set_error_message(&msg);
                session.emit_output(&format!("MMLU-Pro run failed: {msg}\n"));
                error!("{msg}");
                Ok(())
            }
            Ok(reply) => {
                // Cancellation can fire between the endpoint's successful
                // answer and grading: a cancelled session must not save a
                // result. The outer finalize in `execute` moves the session
                // to CANCELLED (the token is cancelled by definition).
                if cancellation.is_some_and(|t| t.is_cancelled()) {
                    session.emit_output("Benchmark cancelled\n");
                    return Ok(());
                }

                // Inline grading through the dispatch surface: the letter
                // family bounded by the question's choice count (3–10 →
                // A–J); an unparseable reply is graded wrong (no LLM judge,
                // no retry). The raw reply never leaves this function.
                let grade = benchmark_qa::grade(&item, &reply);
                let correct = grade.is_correct();
                let parsed = match grade.parsed() {
                    Some(benchmark_qa::QaParsed::Letter(letter)) => Some(letter),
                    _ => None,
                };
                let verdict = mmlupro_verdict(&question, parsed);

                let result = AgentResult::builder()
                    .category(benchmark_types::Category::MmluPro)
                    .exercise_name(question.question_id.clone())
                    .language(question.category.clone())
                    .success(correct)
                    .exit_code(i32::from(!correct))
                    .output(verdict.clone())
                    .duration_ms(duration_ms)
                    .start_time(start_time.to_rfc3339())
                    .end_time(end_time.to_rfc3339())
                    .model(model.clone())
                    // MMLU-Pro result plumbing: graded inline (correct or
                    // wrong alike), the shots mode recorded on the result,
                    // and no runtime seed — the answer letters are frozen in
                    // the dataset, so nothing is drawn or shuffled at run
                    // time. qa_year/qa_part are AIME fields: None.
                    .qa_graded(Some(true))
                    .qa_shots(Some(shots))
                    .qa_seed(None)
                    .qa_year(None)
                    .qa_part(None)
                    // The reasoning-effort level the run was scheduled with
                    // (issue #44): None when the form left it blank, and the
                    // saved result then records no level.
                    .thinking_level(session.thinking_level.clone())
                    .build();

                session.emit_output(&format!("{verdict}\n"));
                if let Err(e) =
                    self.save_single_result(&result, &agent_name, &question.category, &model)
                {
                    // A graded reply that cannot be persisted is a failure,
                    // not a completed run: the result would be lost while
                    // the session claimed success. End FAILED with the
                    // concrete (content-free) error; completed stays put.
                    session.status = RunStatus::FAILED;
                    let msg = format!(
                        "MMLU-Pro result could not be saved for {}: {e:#}",
                        question.question_id
                    );
                    session.set_error_message(&msg);
                    session.emit_output(&format!("MMLU-Pro run failed: {msg}\n"));
                    error!("{msg}");
                    return Ok(());
                }

                session.increment_completed();
                // A graded-wrong answer is a measurement, not a failure: the
                // session completes either way.
                session.status = RunStatus::COMPLETED;
                Ok(())
            }
        }
    }

    /// The AIME execution path: the same direct chat-completions call, the
    /// same cancellation/watchdog/timeout path, and the same outcome rules
    /// as [`Self::execute_qa_mmlupro`] — dispatching through the
    /// [`QaItem`](benchmark_qa::QaItem) surface with the AIME variant.
    ///
    /// The pool is the full embedded 1,020 (`benchmark_qa::aime::aime_questions`
    /// — the pinned problem set, no runtime draw: the accepted-answer sets are
    /// frozen in the dataset, so nothing is sampled or shuffled at run time;
    /// the year-subset selection is the scheduler's job, not the executor's).
    /// The prompt is the zero-shot CoT of `benchmark_qa::aime::build_aime_prompt`
    /// via `qa_build_prompt` — AIME is ALWAYS zero-shot, so the session's
    /// `mmlu_shots`/`mmlu_seed` run-parameter fields are NOT read: the result
    /// records `qa_shots = Some(0)` and `qa_seed = None` (AIME samples nothing).
    ///
    /// Grading is the integer family through `qa_build_prompt`'s sibling
    /// `grade`: `parse_integer_answer` extracts the value (boxed-first,
    /// the last valid `answer` marker, the last non-empty line; out-of-range
    /// candidates are unparseable, never clamped) and correctness is
    /// `answer_accepted` set membership in the problem's `accepted_answers`
    /// (the multi-answer problem 2022 AIME II #8 accepts both 80 and 81).
    /// An unparseable reply is graded wrong.
    ///
    /// Result plumbing: `qa_graded = Some(true)`, `qa_year = Some(parsed
    /// i32)` (the year bridge — `AimeQuestion.year` is a 4-digit String,
    /// review decision N1; the frozen result schema's `qa_year` is `Option<i32>`),
    /// `qa_part = Some(AimePart::label())` (the sitting's group label, the
    /// `qa.lock.yaml` `groups.parts` key). `language` is the year — the
    /// `QaPoolItem::group` every QA category namespaces by.
    async fn execute_qa_aime(
        &self,
        session: &mut BenchmarkSession,
        cancellation: Option<&CancellationToken>,
    ) -> Result<()> {
        // Check for cancellation — the token fires even though this local
        // session copy never sees the manager's status change.
        if session.status == RunStatus::CANCELLED || cancellation.is_some_and(|t| t.is_cancelled())
        {
            session.emit_output("Benchmark cancelled\n");
            return Ok(());
        }

        let agent_name = session.agent_name.clone();
        let model = session.model.clone();
        let question_id = session.exercise_name.clone().unwrap_or_default();

        // AIME has nothing to call without an endpoint.
        let Some(client) = MmluClient::from_qa_config(&self.config_ref) else {
            session.status = RunStatus::FAILED;
            let msg = "no inference endpoint configured — AIME runs need \
                         `inference_endpoint` in config.yaml"
                .to_string();
            session.set_error_message(&msg);
            session.emit_output(&format!("AIME run failed: {msg}\n"));
            error!("AIME run {question_id}: {msg}");
            return Ok(());
        };

        // The question pool is the full embedded AIME set; an unknown id is a
        // protocol failure of the queue, not of the model.
        let question = match benchmark_qa::aime::aime_questions()
            .iter()
            .find(|q| q.id == question_id)
        {
            Some(q) => q.clone(),
            None => {
                session.status = RunStatus::FAILED;
                let msg = format!("AIME question not found in the dataset: {question_id}");
                session.set_error_message(&msg);
                session.emit_output(&format!("AIME run failed: {msg}\n"));
                error!("{msg}");
                return Ok(());
            }
        };

        // The year bridge: the result schema's `qa_year` is `Option<i32>`
        // (Task 3, frozen), but `AimeQuestion.year` is a STRING (review
        // decision N1). Parse the validated 4-digit year across the type
        // bridge. The pool's load guard pins `year` to 4 ascii digits, so
        // this cannot fail — but a malformed year would be a protocol failure
        // of the dataset, not of the model, and fails loudly rather than
        // guessing a value.
        let qa_year: i32 = match question.year.parse() {
            Ok(year) => year,
            Err(e) => {
                session.status = RunStatus::FAILED;
                let msg = format!(
                    "AIME question {}: year `{}` is not a valid i32: {e}",
                    question.id, question.year
                );
                session.set_error_message(&msg);
                session.emit_output(&format!("AIME run failed: {msg}\n"));
                error!("{msg}");
                return Ok(());
            }
        };

        // The dispatch surface's AIME item + prompt: zero-shot CoT through
        // `qa_build_prompt` (no exemplars ever, no shots parameter — AIME
        // samples nothing at runtime, so the session's `mmlu_shots`/`mmlu_seed`
        // run-parameter fields are never read).
        let item = benchmark_qa::QaItem::Aime(question.clone());
        let prompt = benchmark_qa::qa_build_prompt(&item, 0, &[]);

        session.emit_output(&format!(
            "Running AIME question {} (zero-shot)\n",
            question.id
        ));

        let start = std::time::Instant::now();
        let start_time = chrono::Utc::now();
        // Live progress (issue #43): progress metadata only — counts and
        // timings, never the prompt and never model text — streamed to the
        // session output (and thus the dashboard preview) while the request
        // runs. The thinking level (issue #44) is extracted before the
        // reporter takes its mutable borrow of the session.
        let thinking_level = session.thinking_level.clone();
        let mut reporter = QaProgressReporter::new(session, "AIME", question.id.as_str());
        let reply = client
            .chat_with_progress(
                &model,
                &prompt,
                cancellation,
                thinking_level.as_deref(),
                |event| reporter.handle(event),
            )
            .await;
        let duration_ms = start.elapsed().as_millis() as u64;
        let end_time = chrono::Utc::now();

        match reply {
            Err(MmluClientError::Cancelled) => {
                // The token fired mid-request: the tail of `execute` moves the
                // session to CANCELLED (the token is cancelled by definition).
                session.emit_output("Benchmark cancelled\n");
                Ok(())
            }
            Err(e) => {
                // Transport/protocol failure: not graded, nothing saved, the
                // session ends FAILED with the concrete error.
                session.status = RunStatus::FAILED;
                let msg = format!("AIME request failed for {}: {e}", question.id);
                session.set_error_message(&msg);
                session.emit_output(&format!("AIME run failed: {msg}\n"));
                error!("{msg}");
                Ok(())
            }
            Ok(reply) => {
                // Cancellation can fire between the endpoint's successful
                // answer and grading: a cancelled session must not save a
                // result. The outer finalize in `execute` moves the session
                // to CANCELLED (the token is cancelled by definition).
                if cancellation.is_some_and(|t| t.is_cancelled()) {
                    session.emit_output("Benchmark cancelled\n");
                    return Ok(());
                }

                // Inline grading through the dispatch surface: the integer
                // family — `parse_integer_answer` + `answer_accepted` set
                // membership; an unparseable reply is graded wrong (no LLM
                // judge, no retry). The raw reply never leaves this function.
                let grade = benchmark_qa::grade(&item, &reply);
                let correct = grade.is_correct();
                let parsed = match grade.parsed() {
                    Some(benchmark_qa::QaParsed::Integer(value)) => Some(value),
                    _ => None,
                };
                let verdict = aime_verdict(&question, parsed);

                let result = AgentResult::builder()
                    .category(benchmark_types::Category::Aime)
                    .exercise_name(question.id.clone())
                    .language(question.year.clone())
                    .success(correct)
                    .exit_code(i32::from(!correct))
                    .output(verdict.clone())
                    .duration_ms(duration_ms)
                    .start_time(start_time.to_rfc3339())
                    .end_time(end_time.to_rfc3339())
                    .model(model.clone())
                    // AIME result plumbing: graded inline (correct or wrong
                    // alike), always zero-shot, and no runtime seed — the
                    // accepted-answer sets are frozen in the dataset, so
                    // nothing is drawn or shuffled at run time. The year and
                    // sitting are AIME's own fields: `qa_year` is the parsed
                    // 4-digit year, `qa_part` the sitting's group label.
                    .qa_graded(Some(true))
                    .qa_shots(Some(0))
                    .qa_seed(None)
                    .qa_year(Some(qa_year))
                    .qa_part(Some(question.part.label().to_string()))
                    // The reasoning-effort level the run was scheduled with
                    // (issue #44): None when the form left it blank, and the
                    // saved result then records no level.
                    .thinking_level(session.thinking_level.clone())
                    .build();

                session.emit_output(&format!("{verdict}\n"));
                if let Err(e) =
                    self.save_single_result(&result, &agent_name, &question.year, &model)
                {
                    // A graded reply that cannot be persisted is a failure,
                    // not a completed run: the result would be lost while
                    // the session claimed success. End FAILED with the
                    // concrete (content-free) error; completed stays put.
                    session.status = RunStatus::FAILED;
                    let msg = format!("AIME result could not be saved for {}: {e:#}", question.id);
                    session.set_error_message(&msg);
                    session.emit_output(&format!("AIME run failed: {msg}\n"));
                    error!("{msg}");
                    return Ok(());
                }

                session.increment_completed();
                // A graded-wrong answer is a measurement, not a failure: the
                // session completes either way.
                session.status = RunStatus::COMPLETED;
                Ok(())
            }
        }
    }

    /// Execute a single exercise across all selected languages.
    /// Mirrors Java BenchmarkExecutor.executeSingleExercise().
    async fn execute_single_exercise(
        &self,
        session: &mut BenchmarkSession,
        req: &RunRequest<'_>,
    ) -> Result<()> {
        let agent = &req.agent;
        let languages = req.languages;
        let model = req.model;
        let thinking_level = req.thinking_level;
        let agent_name = req.agent_name;
        let cancellation_token = req.cancellation_token.clone();
        let exercise_name = session
            .exercise_name
            .clone()
            .unwrap_or_else(|| "unknown".to_string());

        // Single-cycle handoff: one language and a grading context — run the
        // agent phase, detach grading, release the slot. Multi-language and
        // batch sessions keep inline grading (spec: grading-overlap, scope).
        if languages.len() == 1 {
            if let Some(ctx) = req.grading {
                return self
                    .execute_single_exercise_phased(session, req, &exercise_name, ctx)
                    .await;
            }
        }

        for language in languages {
            // Check for cancellation — the token fires even though this local
            // session copy never sees the manager's status change.
            if session.status == RunStatus::CANCELLED
                || cancellation_token
                    .as_ref()
                    .is_some_and(|t| t.is_cancelled())
            {
                session.emit_output("Benchmark cancelled\n");
                return Ok(());
            }

            session.emit_output(&format!(
                "Running exercise: {} for language: {}\n",
                exercise_name, language
            ));

            // Compute timeout override for retries: if the exercise previously
            // succeeded, cap the Docker container timeout to its previous duration
            // so a retry can't waste time spinning. If it previously failed, use
            // the default timeout.
            let timeout_override = if session.retry {
                self.compute_retry_timeout(agent_name, language, &exercise_name, model)
            } else {
                None
            };

            match self
                .run_single_exercise(
                    agent,
                    language,
                    &exercise_name,
                    model,
                    thinking_level,
                    timeout_override,
                )
                .await
            {
                Ok(result) => {
                    session.emit_output(&result.output);

                    // Save result to file
                    if let Err(e) = self.save_single_result(&result, agent_name, language, model) {
                        warn!("Failed to save result: {}", e);
                    }

                    session.increment_completed();

                    if !result.success {
                        session.status = RunStatus::FAILED;
                        let error_msg = format!(
                            "Exercise failed for language {}: {}",
                            language,
                            result.error_message.as_deref().unwrap_or("Unknown error")
                        );
                        session.set_error_message(&error_msg);
                        session.emit_output(&error_msg);
                        return Ok(());
                    }
                }
                Err(e) => {
                    session.status = RunStatus::FAILED;
                    let error_msg = format!(
                        "Exercise execution error for {}/{}: {}",
                        exercise_name, language, e
                    );
                    session.set_error_message(&error_msg);
                    session.emit_output(&error_msg);
                    error!("{}", error_msg);
                    return Err(e);
                }
            }
        }

        session.status = RunStatus::COMPLETED;
        session.emit_output("All exercises completed successfully!\n");

        Ok(())
    }

    /// Phased single-exercise path (one language, web queue item): run the
    /// agent phase, hand verification to a detached grading task, and return
    /// with the session in GRADING so the worker slot is released.
    async fn execute_single_exercise_phased(
        &self,
        session: &mut BenchmarkSession,
        req: &RunRequest<'_>,
        exercise_name: &str,
        ctx: &GradingContext,
    ) -> Result<()> {
        let language = req.languages[0].clone();
        let agent_name = req.agent_name.to_string();
        let model = req.model.to_string();

        // Check for cancellation — the token fires even though this local
        // session copy never sees the manager's status change.
        if session.status == RunStatus::CANCELLED
            || req
                .cancellation_token
                .as_ref()
                .is_some_and(|t| t.is_cancelled())
        {
            session.emit_output("Benchmark cancelled\n");
            return Ok(());
        }

        session.emit_output(&format!(
            "Running exercise: {} for language: {}\n",
            exercise_name, language
        ));

        let timeout_override = if session.retry {
            self.compute_retry_timeout(&agent_name, &language, exercise_name, &model)
        } else {
            None
        };

        // Mirror run_exercise_with_timeout's not-found result shape so the
        // Complete tail below behaves identically.
        let outcome = match self.exercise_runner.find_exercise(&language, exercise_name) {
            Some(exercise) => req
                .agent
                .run_phased_exercise(
                    &exercise,
                    self.exercise_runner.source().clone(),
                    &model,
                    req.thinking_level,
                    &self.results_dir(),
                    timeout_override,
                )
                .await
                .map_err(|e| {
                    anyhow::Error::msg(e).context(format!(
                        "exercise run failed: {}/{}",
                        language, exercise_name
                    ))
                })?,
            None => PhasedOutcome::Complete(
                AgentResult::builder()
                    .exercise_name(exercise_name.to_string())
                    .language(language.clone())
                    .success(false)
                    .error_message(Some("Exercise not found".to_string()))
                    .build(),
            ),
        };

        match outcome {
            PhasedOutcome::Pending(handle) => {
                let display_name = format!("{}/{}", language, exercise_name);
                session.emit_output(&format!(
                    "Agent phase complete for {}/{} — grading in progress\n",
                    language, exercise_name
                ));
                session.status = RunStatus::GRADING;
                self.spawn_grading_task(
                    handle,
                    ctx,
                    req.cancellation_token.clone(),
                    agent_name,
                    model,
                    language,
                    display_name,
                );
                Ok(())
            }
            PhasedOutcome::Complete(result) => {
                session.emit_output(&result.output);
                if let Err(e) = self.save_single_result(&result, &agent_name, &language, &model) {
                    warn!("Failed to save result: {}", e);
                }
                session.increment_completed();
                if !result.success {
                    session.status = RunStatus::FAILED;
                    let error_msg = format!(
                        "Exercise failed for language {}: {}",
                        language,
                        result.error_message.as_deref().unwrap_or("Unknown error")
                    );
                    session.set_error_message(&error_msg);
                    session.emit_output(&error_msg);
                    return Ok(());
                }
                session.status = RunStatus::COMPLETED;
                session.emit_output("All exercises completed successfully!\n");
                Ok(())
            }
        }
    }

    /// Execute all exercises for all selected languages.
    /// Mirrors Java BenchmarkExecutor.executeAllExercises().
    async fn execute_all_exercises(
        &self,
        session: &mut BenchmarkSession,
        req: &RunRequest<'_>,
    ) -> Result<()> {
        let agent = &req.agent;
        let languages = req.languages;
        let model = req.model;
        let thinking_level = req.thinking_level;
        let agent_name = req.agent_name;
        let cancellation_token = req.cancellation_token.clone();
        let mut total_exercises: i32 = 0;

        for language in languages {
            // Check for cancellation — the token fires even though this local
            // session copy never sees the manager's status change.
            if session.status == RunStatus::CANCELLED
                || cancellation_token
                    .as_ref()
                    .is_some_and(|t| t.is_cancelled())
            {
                session.emit_output("Benchmark cancelled\n");
                return Ok(());
            }

            session.emit_output(&format!(
                "Running all exercises for language: {}\n",
                language
            ));

            let results_dir = self.results_dir();
            let results = self
                .exercise_runner
                .run_all_exercises(
                    Arc::clone(agent),
                    language,
                    agent_name,
                    model.to_string(),
                    thinking_level.map(|s| s.to_string()),
                    results_dir,
                    false,
                )
                .await;

            total_exercises += results.len() as i32;
            let language_successful = results.iter().filter(|r| r.success).count() as i32;

            let failed = results.len() as i32 - language_successful;
            if failed > 0 {
                session.status = RunStatus::FAILED;
                session.emit_output(&format!(
                    "{} exercises failed for language {} out of {}",
                    failed,
                    language,
                    results.len()
                ));
            } else {
                session.emit_output(&format!(
                    "All exercises completed successfully for language: {}\n",
                    language
                ));
            }

            // Save individual results — a persist failure is reported, never swallowed.
            let save_failures = save_with_reporting(session, &results, |result| {
                self.save_single_result(result, agent_name, language, model)
            });
            if save_failures > 0 {
                session.emit_output(&format!(
                    "ERROR: {} result(s) could not be persisted to disk\n",
                    save_failures
                ));
            }
        }

        session.set_total_exercises(total_exercises);

        if session.status != RunStatus::FAILED {
            session.status = RunStatus::COMPLETED;
            session.emit_output("All exercises in all languages completed successfully!\n");
        } else {
            session.set_error_message("Some exercises failed");
        }

        Ok(())
    }

    /// Execute a single AoC 2015 day.
    ///
    /// The session carries one exercise (`dayNN`) and the seed `user`. The
    /// validator URL is built from the web server port so the agent can reach it
    /// from inside the container. Results are persisted under the AoC category
    /// namespace so they never mix with Exercism results.
    async fn execute_aoc(
        &self,
        session: &mut BenchmarkSession,
        req: &RunRequest<'_>,
        exercise_name: Option<&str>,
    ) -> Result<()> {
        let agent = &req.agent;
        let model = req.model;
        let thinking_level = req.thinking_level;
        let agent_name = req.agent_name;
        let cancellation_token = req.cancellation_token.clone();
        // Check for cancellation.
        if session.status == RunStatus::CANCELLED
            || cancellation_token
                .as_ref()
                .is_some_and(|t| t.is_cancelled())
        {
            session.emit_output("Benchmark cancelled\n");
            return Ok(());
        }

        let exercise = exercise_name.unwrap_or("day01");
        let day_num: u32 = exercise
            .strip_prefix("day")
            .and_then(|s| s.parse().ok())
            .unwrap_or(1);
        let user = session
            .aoc_user
            .clone()
            .unwrap_or_else(|| "benchmark".to_string());
        let day = benchmark_types::aoc::AocDay::new(day_num, user);

        let validator_url = self.aoc_validator_url.clone();
        session.emit_output(&format!(
            "Running AoC day {} (user={})\n",
            day.day, day.user
        ));

        let results_dir = self.results_dir();
        let aoc_runner =
            benchmark_core::aoc_runner::AocRunner::new(day.user.clone(), results_dir.clone())
                .with_model_gate(self.exercise_runner.model_gate());
        let result = aoc_runner
            .run_day(
                Arc::clone(agent),
                &day,
                &validator_url,
                model,
                thinking_level,
            )
            .await
            .map_err(|e| anyhow::Error::msg(e).context(format!("AoC day {} failed", day.day)))?;

        session.emit_output(&result.output);
        if let Err(e) = self.save_aoc_result(&result, agent_name, model) {
            warn!("Failed to save AoC result: {}", e);
        }

        session.increment_completed();
        if !result.success {
            session.status = RunStatus::FAILED;
            let msg = format!(
                "AoC day {} failed: {}",
                day.day,
                result.error_message.as_deref().unwrap_or("unknown")
            );
            session.set_error_message(&msg);
            session.emit_output(&msg);
            return Ok(());
        }

        session.status = RunStatus::COMPLETED;
        session.emit_output(&format!("AoC day {} completed successfully\n", day.day));
        Ok(())
    }

    /// Save a single AoC result under the AoC category namespace.
    fn save_aoc_result(&self, result: &AgentResult, agent_name: &str, model: &str) -> Result<()> {
        let results_dir = self.results_dir();
        let saved_path = self
            .persister
            .save_result(result, agent_name, model, &results_dir)
            .with_context(|| format!("Failed to save AoC result for {}", result.exercise_name))?;
        if let Some(ref rs) = self.result_service {
            rs.update_single_result(&saved_path);
        }
        Ok(())
    }

    /// Save a single SWE-bench result under the SWE category namespace.
    fn save_sweb_result(&self, result: &AgentResult, agent_name: &str, model: &str) -> Result<()> {
        let results_dir = self.results_dir();
        let saved_path = self
            .persister
            .save_result(result, agent_name, model, &results_dir)
            .with_context(|| {
                format!(
                    "Failed to save SWE-bench result for {}",
                    result.exercise_name
                )
            })?;
        if let Some(ref rs) = self.result_service {
            rs.update_single_result(&saved_path);
        }
        Ok(())
    }

    /// Run one SWE-bench Lite instance: materialize its assets, let the agent edit `/testbed`
    /// in its per-instance task image, run the official `eval.sh` and grade the output.
    /// Results are persisted under the Sweb category namespace so they never mix with
    /// Exercism or AoC results.
    async fn execute_sweb(
        &self,
        session: &mut BenchmarkSession,
        req: &RunRequest<'_>,
        exercise_name: Option<&str>,
    ) -> Result<()> {
        let model = req.model;
        let thinking_level = req.thinking_level;
        let agent_name = req.agent_name;
        let cancellation_token = req.cancellation_token.clone();
        if session.status == RunStatus::CANCELLED
            || cancellation_token
                .as_ref()
                .is_some_and(|t| t.is_cancelled())
        {
            session.emit_output("Benchmark cancelled\n");
            return Ok(());
        }

        let instance = exercise_name.unwrap_or_default();
        session.emit_output(&format!("Running SWE-bench Lite instance {instance}\n"));

        let results_dir = self.results_dir();
        let source = benchmark_sweb::EmbeddedSource::new();
        let sweb_runner = benchmark_core::sweb_runner::SwebRunner::new(
            results_dir.clone(),
            self.config_ref.sweb.clone(),
        )
        .with_model_gate(self.exercise_runner.model_gate());

        // Phased path needs a grading context to hand off to; without one (any
        // future non-queue caller) fall back to the monolithic run_instance.
        let phased = req.grading.is_some();

        if phased {
            // Model load before the agent's clock starts — mirrors
            // SwebRunner::run_instance; the phased entry points do not own the gate.
            self.exercise_runner.model_gate().ensure_ready(model).await;
        }

        let outcome = if phased {
            let work_dir = benchmark_core::sweb_runner::SwebRunner::create_temp_work_dir(instance)
                .map_err(|e| {
                    anyhow::Error::from(e)
                        .context(format!("SWE-bench instance {instance} failed: work dir"))
                })?;
            if let Err(e) =
                benchmark_core::sweb_runner::materialize_instance(&source, instance, &work_dir)
            {
                let _ = std::fs::remove_dir_all(&work_dir);
                return Err(
                    anyhow::Error::msg(e).context(format!("SWE-bench instance {instance} failed"))
                );
            }
            let image = sweb_runner.image_for(instance);

            let outcome = match req
                .agent
                .run_phased_sweb(
                    instance,
                    &work_dir,
                    &image,
                    model,
                    thinking_level,
                    &results_dir,
                    sweb_runner.sweb.eval_timeout_secs,
                )
                .await
            {
                Ok(outcome) => outcome,
                Err(e) => {
                    // Caller owns the work dir on the error path (handle contract).
                    let _ = std::fs::remove_dir_all(&work_dir);
                    return Err(anyhow::Error::msg(e)
                        .context(format!("SWE-bench instance {instance} failed")));
                }
            };
            (outcome, Some(work_dir))
        } else {
            let result = sweb_runner
                .run_instance(
                    Arc::clone(&req.agent),
                    instance,
                    &source,
                    model,
                    thinking_level,
                )
                .await
                .map_err(|e| {
                    anyhow::Error::msg(e).context(format!("SWE-bench instance {instance} failed"))
                })?;
            (PhasedOutcome::Complete(result), None)
        };

        let (outcome, work_dir) = outcome;
        match outcome {
            PhasedOutcome::Pending(handle) => {
                // Hand off: the detached grading task finalizes session + item;
                // this worker's slot is released when execute returns.
                let ctx = req.grading.ok_or_else(|| {
                    anyhow::anyhow!("phased sweb run handed off without a grading context")
                })?;
                self.spawn_grading_task(
                    handle,
                    ctx,
                    cancellation_token.clone(),
                    agent_name.to_string(),
                    model.to_string(),
                    benchmark_core::sweb_runner::SWEB_LANGUAGE.to_string(),
                    instance.to_string(),
                );
                session.emit_output(&format!(
                    "Agent phase complete for {instance} — grading in progress\n"
                ));
                session.status = RunStatus::GRADING;
                Ok(())
            }
            PhasedOutcome::Complete(result) => {
                // Caller owns the work dir on this path (handle contract).
                if let Some(dir) = work_dir {
                    let _ = std::fs::remove_dir_all(dir);
                }

                // Default-impl agents (claude) return the raw run_sweb result;
                // apply the post-processing SwebRunner::run_instance does, so
                // every Complete path yields the same shape. Phased phase B
                // (pi/reference) already applied it internally — the guards
                // below are idempotent for those.
                let mut final_result = result;
                final_result.category = benchmark_types::Category::Sweb;
                if final_result.exercise_name.is_empty() {
                    final_result.exercise_name = instance.to_string();
                }
                if final_result.language.is_empty() {
                    final_result.language = benchmark_core::sweb_runner::SWEB_LANGUAGE.to_string();
                }

                session.emit_output(&final_result.output);
                if let Err(e) = self.save_sweb_result(&final_result, agent_name, model) {
                    warn!("Failed to save SWE-bench result: {}", e);
                }

                session.increment_completed();
                if !final_result.success {
                    session.status = RunStatus::FAILED;
                    let msg = format!(
                        "SWE-bench instance {instance} failed: {}",
                        final_result.error_message.as_deref().unwrap_or("unknown")
                    );
                    session.set_error_message(&msg);
                    session.emit_output(&msg);
                    return Ok(());
                }

                session.status = RunStatus::COMPLETED;
                session.emit_output(&format!(
                    "SWE-bench instance {instance} completed successfully\n"
                ));
                Ok(())
            }
        }
    }

    /// Run a single exercise and return the result.
    async fn run_single_exercise(
        &self,
        agent: &Arc<dyn Agent + Send + Sync>,
        language: &str,
        exercise_name: &str,
        model: &str,
        thinking_level: Option<&str>,
        timeout_override_secs: Option<u64>,
    ) -> Result<AgentResult> {
        let results_dir = self.results_dir();
        self.exercise_runner
            .run_exercise_with_timeout(
                Arc::clone(agent),
                language,
                exercise_name,
                model,
                thinking_level.map(|s| s.to_string()),
                &results_dir,
                timeout_override_secs,
            )
            .await
            // The source error already says what broke; this says what was attempted.
            .map_err(|e| {
                anyhow::Error::msg(e)
                    .context(format!("exercise run failed: {language}/{exercise_name}"))
            })
    }

    /// Computes the Docker container timeout override for a retry.
    ///
    /// If the exercise has a previous successful result, returns
    /// `Some(previous_duration_in_seconds)` so the retry time limit is
    /// exactly the previous execution time. If the exercise previously
    /// failed (or has no result), returns `None` so the default timeout is used.
    fn compute_retry_timeout(
        &self,
        agent_name: &str,
        language: &str,
        exercise_name: &str,
        model: &str,
    ) -> Option<u64> {
        let results_dir = self.results_dir();
        let subdir = result_directory(agent_name, model);
        let result_file = results_dir.join(&subdir).join(format!(
            "result_{}_{}_{}.json",
            agent_name, language, exercise_name
        ));

        if !result_file.exists() {
            return None;
        }

        let content = std::fs::read_to_string(&result_file).ok()?;
        let value: serde_json::Value = serde_json::from_str(&content).ok()?;
        let success = value.get("success")?.as_bool().unwrap_or(false);

        if !success {
            return None; // previously failed — use default timeout
        }

        let duration_ms = value.get("duration").and_then(|v| {
            if let Some(f) = v.as_f64() {
                Some((f * 1000.0) as u64)
            } else {
                v.as_u64()
            }
        })?;

        // Convert to seconds, minimum 1s
        let timeout_secs = (duration_ms / 1000).max(1);
        tracing::info!(
            "Retry timeout override for {}/{}: {}s (previous duration: {}ms)",
            language,
            exercise_name,
            timeout_secs,
            duration_ms
        );
        Some(timeout_secs)
    }

    /// Spawn the detached grading task for a handed-off run. The in-flight
    /// counter is incremented here and decremented exactly once by the
    /// FinalizeGuard's Drop — including when phase B panics (the guard's Drop
    /// runs when the task's state is torn down). The handle's own Drop tears
    /// the pod down and removes the work dir on every exit path.
    #[allow(clippy::too_many_arguments)]
    fn spawn_grading_task(
        &self,
        handle: Arc<dyn VerificationHandle>,
        ctx: &GradingContext,
        cancellation: Option<CancellationToken>,
        agent_name: String,
        model: String,
        language: String,
        display_name: String,
    ) {
        self.grading_active.fetch_add(1, Ordering::Relaxed);
        let guard = FinalizeGuard::new(
            ctx.session_manager.clone(),
            ctx.queue.clone(),
            ctx.item_id.clone(),
            ctx.session_id.clone(),
            Arc::clone(&self.grading_active),
        );
        tokio::spawn(run_grading_task(
            handle,
            cancellation,
            Arc::clone(&self.persister),
            self.result_service.clone(),
            self.results_dir(),
            agent_name,
            model,
            language,
            display_name,
            guard,
        ));
    }

    /// Number of detached grading tasks currently in flight.
    pub fn grading_active_count(&self) -> usize {
        self.grading_active.load(Ordering::Relaxed)
    }

    /// Save a single exercise result to disk and update the in-memory cache.
    fn save_single_result(
        &self,
        result: &AgentResult,
        agent_name: &str,
        language: &str,
        model: &str,
    ) -> Result<()> {
        let results_dir = self
            .config
            .results_dir_override
            .clone()
            .unwrap_or_else(|| self.config_ref.output.results_dir.clone());
        let saved_path = self
            .persister
            .save_result(result, agent_name, model, &results_dir)
            .with_context(|| {
                format!(
                    "Failed to save result for {}/{}",
                    language, result.exercise_name
                )
            })?;

        // Update in-memory cache with the newly saved result (replaces any existing entry
        // for the same exercise, avoiding a full cache reload).
        if let Some(ref rs) = self.result_service {
            rs.update_single_result(&saved_path);
        }

        Ok(())
    }

    /// Get the results directory, using RESULTS_DIR override if set.
    pub fn results_dir(&self) -> std::path::PathBuf {
        self.config
            .results_dir_override
            .clone()
            .unwrap_or_else(|| self.config_ref.output.results_dir.clone())
    }

    /// Get the exercise runner (for queue processor use).
    ///
    /// A clone of the runner this executor uses, not a fresh one: clones share the model-load
    /// gate, so two runners asking about the same model queue behind one check instead of
    /// starting two loads.
    pub fn get_exercise_runner(&self) -> ExerciseRunner {
        (*self.exercise_runner).clone()
    }

    /// Set the result service for live cache updates.
    /// When set, each saved result is automatically incorporated into the in-memory cache.
    pub fn set_result_service(&mut self, result_service: Arc<ResultService>) {
        self.result_service = Some(result_service);
    }
}

/// Emits QA progress metadata to the session output while a chat
/// request streams (issue #43), so the dashboard preview shows live
/// activity instead of silence — the preview streams session output
/// generically, so these lines reach it without any preview change.
///
/// HARD RULE: only progress metadata reaches the output — first-token
/// latency, throttled token counts, completion time. Prompts never
/// reach logs or session output, and raw model text (content or
/// reasoning) is never emitted: [`QaProgressEvent`] carries counts and
/// timings only, so there is no path by which this reporter could leak
/// benchmark content.
///
/// Token lines are throttled with [`ProgressThrottle`]: at most one per
/// ~5s or ~256 tokens, whichever gate crosses first. The first token
/// anchors the throttle (it is the liveness proof); a count line waits
/// for a gate to cross, so a short fast reply emits no count line at
/// all.
struct QaProgressReporter<'a> {
    session: &'a mut BenchmarkSession,
    /// Category label for the progress lines ("GPQA", "MMLU-Pro", ...).
    label: &'a str,
    /// Question id — part of every progress line.
    question: &'a str,
    /// Throttling policy for the count lines.
    throttle: ProgressThrottle,
    /// Anchor for the throttle: `(instant, tokens)` of the last emitted
    /// count line — or of the first-token moment, before any count line
    /// has been emitted.
    anchor: Option<(std::time::Instant, u64)>,
}

impl<'a> QaProgressReporter<'a> {
    fn new(session: &'a mut BenchmarkSession, label: &'a str, question: &'a str) -> Self {
        Self::with_throttle(session, label, question, ProgressThrottle::qa_default())
    }

    fn with_throttle(
        session: &'a mut BenchmarkSession,
        label: &'a str,
        question: &'a str,
        throttle: ProgressThrottle,
    ) -> Self {
        Self {
            session,
            label,
            question,
            throttle,
            anchor: None,
        }
    }

    fn handle(&mut self, event: QaProgressEvent) {
        match event {
            QaProgressEvent::FirstToken { latency } => {
                self.anchor = Some((std::time::Instant::now(), 0));
                self.session.emit_output(&format!(
                    "{} {}: first token after {}\n",
                    self.label,
                    self.question,
                    format_duration(latency)
                ));
            }
            QaProgressEvent::Tokens { total } => {
                let Some((anchor, emitted)) = self.anchor else {
                    // No first-token anchor: nothing to throttle against.
                    return;
                };
                if self
                    .throttle
                    .should_emit(anchor.elapsed(), total.saturating_sub(emitted))
                {
                    self.anchor = Some((std::time::Instant::now(), total));
                    self.session.emit_output(&format!(
                        "{} {}: {} tokens generated\n",
                        self.label,
                        self.question,
                        format_count(total)
                    ));
                }
            }
            QaProgressEvent::Done { duration, .. } => {
                self.session.emit_output(&format!(
                    "{} {}: completed in {}\n",
                    self.label,
                    self.question,
                    format_duration(duration)
                ));
            }
        }
    }
}

/// "45s" / "13m02s" — the progress-line duration format.
fn format_duration(duration: std::time::Duration) -> String {
    let secs = duration.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m{:02}s", secs / 60, secs % 60)
    }
}

/// "1,234" — comma-grouped count for progress lines.
fn format_count(count: u64) -> String {
    let digits = count.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// The concise grading verdict for one MMLU reply — the only MMLU content
/// that may reach the session output, a result file, or a log. Never contains
/// the raw model reply or the prompt.
fn mmlu_verdict(question: &MmluQuestion, parsed: Option<u8>) -> String {
    let expected = question.answer_letter();
    match parsed {
        Some(letter) if letter == question.answer => {
            format!("{}: correct ({})", question.id, expected)
        }
        Some(letter) => format!(
            "{}: wrong (answered {}, expected {})",
            question.id,
            (b'A' + letter) as char,
            expected
        ),
        None => format!(
            "{}: unparseable reply, graded wrong (expected {})",
            question.id, expected
        ),
    }
}

/// The concise grading verdict for one GPQA reply — the same contract
/// [`mmlu_verdict`] keeps for MMLU: the only GPQA content that may reach
/// the session output, a result file, or a log. Never contains the raw
/// model reply or the prompt.
fn gpqa_verdict(question: &GpqaQuestion, parsed: Option<u8>) -> String {
    let expected = (b'A' + question.answer) as char;
    match parsed {
        Some(letter) if letter == question.answer => {
            format!("{}: correct ({})", question.id, expected)
        }
        Some(letter) => format!(
            "{}: wrong (answered {}, expected {})",
            question.id,
            (b'A' + letter) as char,
            expected
        ),
        None => format!(
            "{}: unparseable reply, graded wrong (expected {})",
            question.id, expected
        ),
    }
}

/// The concise grading verdict for one MMLU-Pro reply — the same contract
/// [`mmlu_verdict`] and [`gpqa_verdict`] keep for their categories: the only
/// MMLU-Pro content that may reach the session output, a result file, or a
/// log. Never contains the raw model reply or the prompt. The expected letter
/// is derived from the graded `answer_index` (the pool's load guard pins it
/// equal to the record's `answer` letter).
fn mmlupro_verdict(question: &MmluProQuestion, parsed: Option<u8>) -> String {
    let expected = (b'A' + question.answer_index) as char;
    match parsed {
        Some(letter) if letter == question.answer_index => {
            format!("{}: correct ({})", question.question_id, expected)
        }
        Some(letter) => format!(
            "{}: wrong (answered {}, expected {})",
            question.question_id,
            (b'A' + letter) as char,
            expected
        ),
        None => format!(
            "{}: unparseable reply, graded wrong (expected {})",
            question.question_id, expected
        ),
    }
}

/// The concise grading verdict for one AIME reply — the same contract
/// [`mmlu_verdict`], [`gpqa_verdict`] and [`mmlupro_verdict`] keep for their
/// categories: the only AIME content that may reach the session output, a
/// result file, or a log. Never contains the raw model reply or the prompt.
///
/// The integer family differs from the letter family in one visible way: a
/// multi-answer problem (2022 AIME II #8 accepts [80, 81]) grades correct on
/// EITHER accepted value, and `QaGrade::Correct` records the value the reply
/// PARSED to. So a correct verdict names the PARSED value (81 when the model
/// answered 81), while the expected value named on a wrong/unparseable verdict
/// is the canonical FIRST accepted answer (`QaExpected::Integer` carries one
/// value — upstream order is preserved, so the first is the canonical one).
/// Correctness is re-derived here with [`benchmark_qa::answer_accepted`], the
/// exact membership test `grade`'s integer arm uses, so it can never disagree
/// with the grade the executor recorded.
fn aime_verdict(question: &AimeQuestion, parsed: Option<u16>) -> String {
    let accepted = &question.accepted_answers;
    // The canonical expected value: the first accepted answer (upstream order
    // preserved). The pool's load guard pins `accepted_answers` non-empty, so
    // the `expect` is unreachable for any question from `aime_questions()`.
    let expected = accepted
        .first()
        .copied()
        .expect("AIME questions carry a non-empty accepted_answers set (load-time guard)");
    match parsed {
        // Correct: name the PARSED value — on a multi-answer problem it may be
        // a non-first accepted value (e.g. 81 on 2022 AIME II #8).
        Some(value) if benchmark_qa::answer_accepted(value, accepted) => {
            format!("{}: correct ({})", question.id, value)
        }
        Some(value) => format!(
            "{}: wrong (answered {}, expected {})",
            question.id, value, expected
        ),
        None => format!(
            "{}: unparseable reply, graded wrong (expected {})",
            question.id, expected
        ),
    }
}

/// Save each result through `save_fn`, returning how many failed to persist.
/// A persist failure is never silent: each one is logged at error level,
/// emitted to the session output, and reflected in the session's error
/// message so a lost result is visible to the user.
fn save_with_reporting(
    session: &mut BenchmarkSession,
    results: &[AgentResult],
    save_fn: impl Fn(&AgentResult) -> Result<()>,
) -> usize {
    let mut failures = 0;
    for result in results {
        if let Err(e) = save_fn(result) {
            tracing::error!(
                "Failed to save result for {}: {:#}",
                result.exercise_name,
                e
            );
            session.emit_output(&format!(
                "WARNING: failed to persist result for {}: {}\n",
                result.exercise_name, e
            ));
            failures += 1;
        }
    }
    if failures > 0 {
        session.set_error_message(&format!("Failed to persist {} result(s)", failures));
    }
    failures
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression: the dashboard used to panic at startup on a machine with no
    /// `config.yaml`, because this constructor hard-failed and the caller
    /// `.expect()`-ed the result. A missing config must not be fatal.
    #[tokio::test]
    async fn new_tolerates_a_missing_config_file() {
        let config = ExecutorConfig {
            config_path: "/nonexistent/llm-benchmark/config.yaml".to_string(),
            results_dir_override: None,
            web_port: 8081,
        };

        BenchmarkExecutor::new(config)
            .await
            .expect("a missing config file must not be fatal");
    }

    fn test_result(exercise_name: &str) -> AgentResult {
        AgentResult::builder()
            .exercise_name(exercise_name.to_string())
            .language("java".to_string())
            .success(true)
            .exit_code(0)
            .output("ok".to_string())
            .duration_ms(1_000)
            .start_time(chrono::Utc::now().to_rfc3339())
            .end_time(chrono::Utc::now().to_rfc3339())
            .build()
    }

    fn test_session() -> BenchmarkSession {
        BenchmarkSession::new(
            "pi".to_string(),
            vec!["java".to_string()],
            "ds4-flash".to_string(),
            None,
            None,
            false,
            300_000,
        )
    }

    /// Regression: a failed result save must be counted, logged, and surfaced
    /// in the session output — never silently swallowed (was `let _ =`).
    #[test]
    fn save_with_reporting_counts_and_surfaces_failures() {
        let mut session = test_session();
        let results = vec![test_result("two-fer"), test_result("hello-world")];

        let failures = save_with_reporting(&mut session, &results, |_| {
            Err(anyhow::anyhow!("disk full"))
        });

        assert_eq!(failures, 2);
        let output = session.get_accumulated_output();
        assert!(
            output.contains("WARNING"),
            "expected WARNING, got: {output}"
        );
        assert!(output.contains("two-fer"));
        assert!(output.contains("hello-world"));
        assert_eq!(
            session.error_message.as_deref(),
            Some("Failed to persist 2 result(s)")
        );
    }

    /// Successful saves stay silent — no warnings, no error message.
    #[test]
    fn save_with_reporting_is_silent_on_success() {
        let mut session = test_session();
        let results = vec![test_result("two-fer")];

        let failures = save_with_reporting(&mut session, &results, |_| Ok(()));

        assert_eq!(failures, 0);
        assert!(!session.get_accumulated_output().contains("WARNING"));
        assert!(session.error_message.is_none());
    }

    // ------------------------------------------------------------------
    // QA progress reporting (issue #43): metadata-only session output.
    // ------------------------------------------------------------------

    /// Progress lines are metadata only: first-token latency, throttled
    /// token counts, completion time — and nothing else (no prompt, no
    /// model text; the events carry counts and timings by construction).
    #[test]
    fn progress_reporter_emits_metadata_only_lines() {
        let mut session = test_session();
        let mut reporter = QaProgressReporter::new(&mut session, "GPQA", "gpqa-042");
        reporter.handle(QaProgressEvent::FirstToken {
            latency: Duration::from_secs(45),
        });
        // A count event inside both throttle gates is suppressed: a count
        // line this early would be noise, not liveness. Had it emitted,
        // the line count below would be four.
        reporter.handle(QaProgressEvent::Tokens { total: 1 });
        // Crossing the token gate emits the count line; completion closes.
        reporter.handle(QaProgressEvent::Tokens { total: 256 });
        reporter.handle(QaProgressEvent::Done {
            tokens: 256,
            duration: Duration::from_secs(782),
        });
        // Readable only after the reporter's borrow of the session ends.
        let output = session.get_accumulated_output();
        assert!(
            output.contains("GPQA gpqa-042: first token after 45s\n"),
            "got: {output}"
        );
        assert!(
            output.contains("GPQA gpqa-042: 256 tokens generated\n"),
            "got: {output}"
        );
        assert!(
            output.contains("GPQA gpqa-042: completed in 13m02s\n"),
            "got: {output}"
        );
        // Exactly three metadata lines — nothing else reaches the output.
        assert_eq!(output.lines().count(), 3, "got: {output}");
    }

    /// A slow stream earns a liveness line via the time gate even when the
    /// token gate is far from crossing.
    #[test]
    fn progress_count_lines_throttle_on_time_too() {
        let mut session = test_session();
        let mut reporter = QaProgressReporter::with_throttle(
            &mut session,
            "GPQA",
            "q1",
            ProgressThrottle::new(Duration::from_millis(20), 10_000),
        );
        reporter.handle(QaProgressEvent::FirstToken {
            latency: Duration::from_secs(1),
        });
        // Inside both gates: suppressed — had it emitted, the line count
        // below would be three.
        reporter.handle(QaProgressEvent::Tokens { total: 1 });
        std::thread::sleep(Duration::from_millis(40));
        // The time gate: five quiet tokens still earn a liveness line.
        reporter.handle(QaProgressEvent::Tokens { total: 5 });
        let output = session.get_accumulated_output();
        assert!(
            output.contains("GPQA q1: 5 tokens generated\n"),
            "the time gate must keep a slow stream live; got: {output}"
        );
        assert_eq!(output.lines().count(), 2, "got: {output}");
    }

    #[test]
    fn progress_formatters_are_the_documented_shapes() {
        assert_eq!(format_duration(Duration::from_secs(45)), "45s");
        assert_eq!(format_duration(Duration::from_secs(59)), "59s");
        assert_eq!(format_duration(Duration::from_secs(60)), "1m00s");
        assert_eq!(format_duration(Duration::from_secs(782)), "13m02s");
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1_000), "1,000");
        assert_eq!(format_count(1_234), "1,234");
        assert_eq!(format_count(1_000_000), "1,000,000");
    }

    // ------------------------------------------------------------------
    // Grading handoff (T6/T7): FinalizeGuard + detached grading task
    // ------------------------------------------------------------------

    use crate::models::queue::BenchmarkQueue;
    use crate::models::queue_item::BenchmarkQueueItem;
    use std::time::Duration;

    /// A session in GRADING on the manager's copy + a RUNNING queue item,
    /// wired the way the queue processor leaves them at handoff.
    fn grading_fixture() -> (
        SessionManager,
        BenchmarkQueue,
        String,
        String,
        Arc<AtomicUsize>,
    ) {
        let sm = SessionManager::new();
        let session = sm.create_session(
            "pi".to_string(),
            vec!["python".to_string()],
            "m".to_string(),
            None,
            None,
            false,
            300_000,
        );
        let mut s = sm.get_session(&session.id).expect("session registered");
        s.status = RunStatus::GRADING;
        sm.update_session(s);

        let queue = BenchmarkQueue::new();
        queue.add(BenchmarkQueueItem::new(
            "pi".to_string(),
            "m".to_string(),
            None,
            "python".to_string(),
            "inst-1".to_string(),
            false,
        ));
        let item_id = queue.poll_next().expect("item polled").id;

        (
            sm,
            queue,
            item_id,
            session.id,
            Arc::new(AtomicUsize::new(0)),
        )
    }

    fn guard_for(
        sm: &SessionManager,
        queue: &BenchmarkQueue,
        item_id: &str,
        session_id: &str,
        counter: &Arc<AtomicUsize>,
    ) -> FinalizeGuard {
        FinalizeGuard::new(
            sm.clone(),
            queue.clone(),
            item_id.to_string(),
            session_id.to_string(),
            Arc::clone(counter),
        )
    }

    fn session_status(sm: &SessionManager, session_id: &str) -> RunStatus {
        sm.get_session(session_id).expect("session present").status
    }

    fn item_status(queue: &BenchmarkQueue, item_id: &str) -> Option<QueueItemStatusForTest> {
        queue
            .get_all_items()
            .into_iter()
            .find(|i| i.id == item_id)
            .map(|i| i.status)
    }
    type QueueItemStatusForTest = crate::models::queue_item::QueueItemStatus;

    /// A dropped-unfinalized guard marks the run FAILED (panic safety) and
    /// releases the counter exactly once.
    #[test]
    fn guard_drop_without_finalize_marks_failed_and_releases_counter() {
        let (sm, queue, item_id, session_id, counter) = grading_fixture();
        counter.fetch_add(1, Ordering::Relaxed);
        {
            let _guard = guard_for(&sm, &queue, &item_id, &session_id, &counter);
            // dropped here without finalize
        }
        assert_eq!(session_status(&sm, &session_id), RunStatus::FAILED);
        assert_eq!(
            item_status(&queue, &item_id),
            Some(crate::models::queue_item::QueueItemStatus::FAILED)
        );
        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }

    /// finalize is idempotent and updates session + item; the guard's Drop
    /// afterwards is a no-op (counter still released exactly once).
    #[test]
    fn guard_finalize_updates_session_and_item_once() {
        let (sm, queue, item_id, session_id, counter) = grading_fixture();
        counter.fetch_add(1, Ordering::Relaxed);
        let mut guard = guard_for(&sm, &queue, &item_id, &session_id, &counter);
        guard.finalize(
            RunStatus::COMPLETED,
            Some("Grading complete for inst-1: RESOLVED\n"),
            None,
            true,
        );
        // A second finalize must not re-run (e.g. cancel racing the task).
        guard.finalize(RunStatus::FAILED, Some("late"), Some("late"), true);

        let session = sm.get_session(&session_id).expect("session");
        assert_eq!(session.status, RunStatus::COMPLETED);
        assert_eq!(session.completed_exercises, 1);
        assert!(session
            .get_accumulated_output()
            .contains("Grading complete for inst-1"));
        assert_eq!(
            item_status(&queue, &item_id),
            Some(crate::models::queue_item::QueueItemStatus::COMPLETED)
        );
        drop(guard);
        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }

    /// A user cancellation wins: an already-terminal session/item is never
    /// overwritten by a late grading finalize.
    #[test]
    fn guard_finalize_never_overwrites_cancellation() {
        let (sm, queue, item_id, session_id, counter) = grading_fixture();
        // Mimic cancel_queue_item: session cancelled + token fired, item
        // cancelled (removed from current_items).
        sm.cancel_session(&session_id);
        queue.cancel_item(&item_id);

        let mut guard = guard_for(&sm, &queue, &item_id, &session_id, &counter);
        guard.finalize(RunStatus::COMPLETED, Some("late verdict\n"), None, true);

        assert_eq!(session_status(&sm, &session_id), RunStatus::CANCELLED);
        assert_eq!(
            item_status(&queue, &item_id),
            Some(crate::models::queue_item::QueueItemStatus::CANCELLED)
        );
    }

    enum FakeOutcome {
        Ok(Box<AgentResult>),
        Err(&'static str),
    }

    struct FakeHandle {
        outcome: FakeOutcome,
        delay: Duration,
    }

    #[async_trait::async_trait]
    impl VerificationHandle for FakeHandle {
        async fn complete(&self) -> Result<AgentResult, benchmark_types::agent::AgentError> {
            tokio::time::sleep(self.delay).await;
            match &self.outcome {
                FakeOutcome::Ok(r) => Ok((**r).clone()),
                FakeOutcome::Err(m) => Err(Box::<dyn std::error::Error + Send + Sync>::from(
                    std::io::Error::other(*m),
                )),
            }
        }
    }

    fn count_json_files(dir: &std::path::Path) -> usize {
        let mut n = 0;
        if let Ok(entries) = std::fs::read_dir(dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() {
                    n += count_json_files(&p);
                } else if p.extension().is_some_and(|x| x == "json") {
                    n += 1;
                }
            }
        }
        n
    }

    /// The happy path: phase B succeeds, the result is saved, the session and
    /// item go COMPLETED, and the counter returns to zero.
    #[tokio::test]
    async fn grading_task_success_saves_result_and_completes() {
        let (sm, queue, item_id, session_id, counter) = grading_fixture();
        let tmp = tempfile::tempdir().expect("tempdir");
        counter.fetch_add(1, Ordering::Relaxed);
        let guard = guard_for(&sm, &queue, &item_id, &session_id, &counter);

        run_grading_task(
            Arc::new(FakeHandle {
                outcome: FakeOutcome::Ok(Box::new(test_result("inst-1"))),
                delay: Duration::from_millis(10),
            }),
            None,
            Arc::new(ResultPersister::new()),
            None,
            tmp.path().to_path_buf(),
            "pi".to_string(),
            "m".to_string(),
            "python".to_string(),
            "inst-1".to_string(),
            guard,
        )
        .await;

        assert_eq!(session_status(&sm, &session_id), RunStatus::COMPLETED);
        assert_eq!(
            item_status(&queue, &item_id),
            Some(crate::models::queue_item::QueueItemStatus::COMPLETED)
        );
        assert_eq!(count_json_files(tmp.path()), 1, "result file saved");
        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }

    /// Cancellation fired during phase B: the session and item end CANCELLED
    /// (not COMPLETED/FAILED), even though the eval result arrived.
    #[tokio::test]
    async fn grading_task_cancellation_wins_over_verdict() {
        let (sm, queue, item_id, session_id, counter) = grading_fixture();
        let tmp = tempfile::tempdir().expect("tempdir");
        let token = sm
            .get_cancellation_token(&session_id)
            .expect("token registered");
        counter.fetch_add(1, Ordering::Relaxed);
        let guard = guard_for(&sm, &queue, &item_id, &session_id, &counter);

        let token2 = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            token2.cancel();
        });

        run_grading_task(
            Arc::new(FakeHandle {
                outcome: FakeOutcome::Ok(Box::new(test_result("inst-1"))),
                delay: Duration::from_millis(50),
            }),
            Some(token),
            Arc::new(ResultPersister::new()),
            None,
            tmp.path().to_path_buf(),
            "pi".to_string(),
            "m".to_string(),
            "python".to_string(),
            "inst-1".to_string(),
            guard,
        )
        .await;

        assert_eq!(session_status(&sm, &session_id), RunStatus::CANCELLED);
        assert_eq!(
            item_status(&queue, &item_id),
            Some(crate::models::queue_item::QueueItemStatus::CANCELLED)
        );
        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }

    /// Phase B error without cancellation: FAILED, named in the session.
    #[tokio::test]
    async fn grading_task_error_marks_failed() {
        let (sm, queue, item_id, session_id, counter) = grading_fixture();
        let tmp = tempfile::tempdir().expect("tempdir");
        counter.fetch_add(1, Ordering::Relaxed);
        let guard = guard_for(&sm, &queue, &item_id, &session_id, &counter);

        run_grading_task(
            Arc::new(FakeHandle {
                outcome: FakeOutcome::Err("eval exploded"),
                delay: Duration::from_millis(1),
            }),
            None,
            Arc::new(ResultPersister::new()),
            None,
            tmp.path().to_path_buf(),
            "pi".to_string(),
            "m".to_string(),
            "python".to_string(),
            "inst-1".to_string(),
            guard,
        )
        .await;

        assert_eq!(session_status(&sm, &session_id), RunStatus::FAILED);
        let session = sm.get_session(&session_id).expect("session");
        assert!(session
            .error_message
            .as_deref()
            .is_some_and(|m| m.contains("eval exploded")));
        assert_eq!(
            item_status(&queue, &item_id),
            Some(crate::models::queue_item::QueueItemStatus::FAILED)
        );
        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }

    /// Phase B error WITH cancellation: CANCELLED, not FAILED — the eval was
    /// killed by the user's token, that is not a failure.
    #[tokio::test]
    async fn grading_task_error_with_cancellation_is_cancelled() {
        let (sm, queue, item_id, session_id, counter) = grading_fixture();
        let tmp = tempfile::tempdir().expect("tempdir");
        let token = sm
            .get_cancellation_token(&session_id)
            .expect("token registered");
        token.cancel();
        counter.fetch_add(1, Ordering::Relaxed);
        let guard = guard_for(&sm, &queue, &item_id, &session_id, &counter);

        run_grading_task(
            Arc::new(FakeHandle {
                outcome: FakeOutcome::Err("eval killed"),
                delay: Duration::from_millis(1),
            }),
            Some(token),
            Arc::new(ResultPersister::new()),
            None,
            tmp.path().to_path_buf(),
            "pi".to_string(),
            "m".to_string(),
            "python".to_string(),
            "inst-1".to_string(),
            guard,
        )
        .await;

        assert_eq!(session_status(&sm, &session_id), RunStatus::CANCELLED);
        assert_eq!(
            item_status(&queue, &item_id),
            Some(crate::models::queue_item::QueueItemStatus::CANCELLED)
        );
    }

    // ------------------------------------------------------------------
    // MMLU direct execution
    // ------------------------------------------------------------------

    use benchmark_mmlu::MmluQuestion;

    fn mmlu_question(id: &str, subject: &str, answer: u8) -> MmluQuestion {
        MmluQuestion {
            id: id.to_string(),
            subject: subject.to_string(),
            question: format!("Question {id}?"),
            choices: ["a".into(), "b".into(), "c".into(), "d".into()],
            answer,
        }
    }

    /// The verdict is the only MMLU content that may leave the executor: it
    /// names the question, the outcome, and the letters — never the reply.
    #[test]
    fn mmlu_verdict_covers_correct_wrong_and_unparseable() {
        let question = mmlu_question("college_biology-0042", "college_biology", 1);

        assert_eq!(
            mmlu_verdict(&question, Some(1)),
            "college_biology-0042: correct (B)"
        );
        assert_eq!(
            mmlu_verdict(&question, Some(3)),
            "college_biology-0042: wrong (answered D, expected B)"
        );
        assert_eq!(
            mmlu_verdict(&question, None),
            "college_biology-0042: unparseable reply, graded wrong (expected B)"
        );
    }

    /// The GPQA verdict keeps the same contract as [`mmlu_verdict`]: it
    /// names the question, the outcome, and the letters — never the reply.
    #[test]
    fn gpqa_verdict_covers_correct_wrong_and_unparseable() {
        let question = GpqaQuestion {
            id: "organic_chemistry-001".to_string(),
            domain: "Chemistry".to_string(),
            subdomain: "Organic Chemistry".to_string(),
            question: "Question organic_chemistry-001?".to_string(),
            choices: ["a".into(), "b".into(), "c".into(), "d".into()],
            answer: 2,
        };

        assert_eq!(
            gpqa_verdict(&question, Some(2)),
            "organic_chemistry-001: correct (C)"
        );
        assert_eq!(
            gpqa_verdict(&question, Some(0)),
            "organic_chemistry-001: wrong (answered A, expected C)"
        );
        assert_eq!(
            gpqa_verdict(&question, None),
            "organic_chemistry-001: unparseable reply, graded wrong (expected C)"
        );
    }

    /// The MMLU-Pro verdict keeps the same contract as [`mmlu_verdict`] and
    /// [`gpqa_verdict`]: it names the question, the outcome, and the letters —
    /// never the reply. The expected letter is derived from `answer_index`
    /// (a ten-option question reaches J).
    #[test]
    fn mmlupro_verdict_covers_correct_wrong_and_unparseable() {
        let question = MmluProQuestion {
            question_id: "4211".to_string(),
            question: "Question 4211?".to_string(),
            options: (0..10).map(|i| format!("opt{i}")).collect(),
            answer: "C".to_string(),
            answer_index: 2,
            category: "physics".to_string(),
            src: "ori_mmlu-physics".to_string(),
        };

        assert_eq!(mmlupro_verdict(&question, Some(2)), "4211: correct (C)");
        assert_eq!(
            mmlupro_verdict(&question, Some(9)),
            "4211: wrong (answered J, expected C)"
        );
        assert_eq!(
            mmlupro_verdict(&question, None),
            "4211: unparseable reply, graded wrong (expected C)"
        );
    }

    /// The AIME verdict keeps the same contract as the letter-family verdicts
    /// ([`mmlu_verdict`], [`gpqa_verdict`], [`mmlupro_verdict`]): it names the
    /// question, the outcome, and the values — never the reply. The integer
    /// family's one twist: a CORRECT verdict names the PARSED value (a
    /// multi-answer problem may parse to a non-first accepted value, e.g. 81
    /// on 2022 AIME II #8), while the expected value named on a wrong or
    /// unparseable verdict is the canonical FIRST accepted answer.
    #[test]
    fn aime_verdict_covers_correct_wrong_and_unparseable() {
        // Single-answer problem: accepted {463}.
        let single = AimeQuestion {
            id: "2025-i07".to_string(),
            year: "2025".to_string(),
            part: benchmark_qa::aime::AimePart::AimeI,
            index: 7,
            problem: "Question 2025-i07?".to_string(),
            accepted_answers: vec![463],
        };

        assert_eq!(aime_verdict(&single, Some(463)), "2025-i07: correct (463)");
        assert_eq!(
            aime_verdict(&single, Some(462)),
            "2025-i07: wrong (answered 462, expected 463)"
        );
        assert_eq!(
            aime_verdict(&single, None),
            "2025-i07: unparseable reply, graded wrong (expected 463)"
        );

        // Multi-answer problem: accepted {80, 81} (2022 AIME II #8). A correct
        // verdict names the PARSED value — 81 when the reply parsed to 81 —
        // while the expected value is the canonical first accepted answer, 80.
        let multi = AimeQuestion {
            id: "2022-ii08".to_string(),
            year: "2022".to_string(),
            part: benchmark_qa::aime::AimePart::AimeII,
            index: 8,
            problem: "Question 2022-ii08?".to_string(),
            accepted_answers: vec![80, 81],
        };

        assert_eq!(aime_verdict(&multi, Some(80)), "2022-ii08: correct (80)");
        assert_eq!(aime_verdict(&multi, Some(81)), "2022-ii08: correct (81)");
        assert_eq!(
            aime_verdict(&multi, Some(82)),
            "2022-ii08: wrong (answered 82, expected 80)"
        );
        assert_eq!(
            aime_verdict(&multi, None),
            "2022-ii08: unparseable reply, graded wrong (expected 80)"
        );
    }

    /// A hermetic executor: explicit (dead) inference endpoint so startup
    /// probes nothing, httpbin disabled so no DNS, results in a temp dir.
    async fn hermetic_mmlu_executor(results_dir: &std::path::Path) -> BenchmarkExecutor {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = dir.path().join("config.yaml");
        std::fs::write(
            &config_path,
            "inference_endpoint: \"http://127.0.0.1:9/v1\"\ndocker:\n  httpbin:\n    enabled: false\n",
        )
        .unwrap();
        BenchmarkExecutor::new(ExecutorConfig {
            config_path: config_path.to_str().unwrap().to_string(),
            results_dir_override: Some(results_dir.to_path_buf()),
            web_port: 0,
        })
        .await
        .expect("hermetic executor construction")
    }

    /// An MMLU session whose question id is not in the frozen dataset: the
    /// run fails with the concrete error and saves nothing.
    #[tokio::test]
    async fn mmlu_unknown_question_fails_without_saving_a_result() {
        let results = tempfile::tempdir().expect("tempdir");
        let executor = hermetic_mmlu_executor(results.path()).await;
        let sm = SessionManager::new();
        let session = sm
            .create_session(
                "direct".to_string(),
                vec!["college_biology".to_string()],
                "m".to_string(),
                None,
                Some("not_a_question-9999".to_string()),
                false,
                300_000,
            )
            .with_category_value(benchmark_types::Category::Mmlu)
            .with_mmlu_seed(Some(1))
            .with_mmlu_shots(Some(0));

        let mut s = session;
        executor.execute(&mut s, Some(&sm), None).await.unwrap();

        let stored = sm.get_session(&s.id).expect("session present");
        assert_eq!(stored.status, RunStatus::FAILED);
        assert!(
            stored
                .error_message
                .as_deref()
                .is_some_and(|m| m.contains("not found")),
            "got: {:?}",
            stored.error_message
        );
        assert_eq!(count_json_files(results.path()), 0, "nothing is saved");
    }

    /// A real question against a dead endpoint: a transport failure is not
    /// graded — the session ends FAILED with the concrete error and no result
    /// file is written.
    #[tokio::test]
    async fn mmlu_transport_failure_is_not_graded_and_saves_nothing() {
        let results = tempfile::tempdir().expect("tempdir");
        let executor = hermetic_mmlu_executor(results.path()).await;
        let sm = SessionManager::new();
        let question_id = benchmark_mmlu::test_questions()[0].id.clone();
        let session = sm
            .create_session(
                "direct".to_string(),
                vec!["college_biology".to_string()],
                "m".to_string(),
                None,
                Some(question_id),
                false,
                300_000,
            )
            .with_category_value(benchmark_types::Category::Mmlu)
            .with_mmlu_seed(Some(7))
            .with_mmlu_shots(Some(5));

        let mut s = session;
        executor.execute(&mut s, Some(&sm), None).await.unwrap();

        let stored = sm.get_session(&s.id).expect("session present");
        assert_eq!(stored.status, RunStatus::FAILED);
        assert!(
            stored
                .error_message
                .as_deref()
                .is_some_and(|m| m.contains("MMLU request failed")),
            "got: {:?}",
            stored.error_message
        );
        assert_eq!(count_json_files(results.path()), 0, "nothing is saved");
    }
}
