use crate::agent::{reference::ReferenceAgent, PiMessageProcessor};
use crate::docker::DockerClient;
use crate::model_caps::ModelCaps;
use crate::sandbox::{DockerSandboxFactory, Sandbox, SandboxCommand, SandboxFactory};
use benchmark_types::agent::{Agent, AgentError, AgentResult, PhasedOutcome, VerificationHandle};
use benchmark_types::cancellation::CancellationToken;
use benchmark_types::exercise::Exercise;
use benchmark_types::reasoning::{ReasoningConfig, ReasoningRegistry, ThinkingLevel};
use benchmark_types::util::{recover_poisoned, result_directory};
use benchmark_types::ExerciseSource;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::time::Instant;
use tracing::{debug, error, info, warn};
use walkdir::WalkDir;

/// Pi agent that uses the pi coding agent to solve exercises.
/// Extends ReferenceAgent behavior with Pi-specific setup.
pub struct PiAgent {
    sandbox_factory: Arc<dyn SandboxFactory>,
    message_processor: Arc<Mutex<PiMessageProcessor>>,
    /// Session cancellation signal — aborts in-flight Docker runs when fired.
    cancellation_token: Mutex<Option<CancellationToken>>,
    /// Host-side OpenAI-compatible base URL (e.g. `http://localhost:8080/v1`) that
    /// capability discovery reads `GET {endpoint}/models` from, so the endpoint's
    /// `meta.llamaswap` metadata can shape the pi model config. It is deliberately
    /// not the container-facing `OPENAI_BASE_URL`, which names the endpoint from
    /// inside the sandbox and may not resolve here. `None` — or an endpoint that
    /// declares nothing about the model — falls back to the built-in
    /// `ReasoningRegistry`.
    caps_endpoint: Option<String>,
    /// Bearer token for `caps_endpoint`, when it requires one.
    caps_api_key: Option<String>,
}

impl PiAgent {
    /// Create a local (`docker run`) pi agent. Kept as the convenience constructor the CLI and
    /// tests use; cluster callers use [`Self::with_sandbox_factory`].
    pub fn new(docker_client: DockerClient) -> Self {
        Self::with_sandbox_factory(Arc::new(DockerSandboxFactory::new(docker_client)))
    }

    /// Create a pi agent over any sandbox factory (local docker or cluster pod).
    pub fn with_sandbox_factory(sandbox_factory: Arc<dyn SandboxFactory>) -> Self {
        Self {
            sandbox_factory,
            message_processor: Arc::new(Mutex::new(PiMessageProcessor::new(None))),
            cancellation_token: Mutex::new(None),
            caps_endpoint: None,
            caps_api_key: None,
        }
    }

    /// Point capability discovery at a host-side OpenAI-compatible endpoint — the
    /// same value `ModelLoadGate` uses (`Config::inference_endpoint`), not the
    /// container-facing `OPENAI_BASE_URL`. Agents built without it keep the
    /// built-in `ReasoningRegistry` as the only source of thinking configuration.
    pub fn set_caps_endpoint(&mut self, endpoint: Option<String>, api_key: Option<String>) {
        self.caps_endpoint = endpoint;
        self.caps_api_key = api_key;
    }

    /// Returns true if the model name indicates an Anthropic-family model
    /// (Claude, Opus, Sonnet, Haiku) that should be routed through the
    /// llama-swap Anthropic Messages passthrough instead of the OpenAI
    /// compatible endpoint.
    fn is_anthropic_model(model: &str) -> bool {
        let lower = model.to_lowercase();
        ["claude", "opus", "sonnet", "haiku"]
            .iter()
            .any(|keyword| lower.contains(keyword))
    }

    /// Returns the pi provider key to use for the given model: "anthropic"
    /// for Claude/Opus/Sonnet/Haiku models, "openai" otherwise. Must stay in
    /// sync with the provider key used in `create_models_json`.
    fn provider_key_for_model(model: &str) -> &'static str {
        if Self::is_anthropic_model(model) {
            "anthropic"
        } else {
            "openai"
        }
    }

    /// Set the message processor with an output consumer for web UI streaming.
    pub fn set_message_processor(&mut self, processor: PiMessageProcessor) {
        self.message_processor = Arc::new(Mutex::new(processor));
    }

    /// Creates a models.json configuration file for pi inside the working directory.
    /// Uses the model parameter instead of Docker config env vars (matches Java behavior).
    /// Includes reasoning configuration that maps pi thinking levels to backend-specific
    /// parameters: capability metadata the endpoint declares for the model
    /// (`meta.llamaswap`) first, the built-in `ReasoningRegistry` as the fallback.
    async fn create_models_json(
        &self,
        temp_work_dir: &Path,
        model: &str,
        thinking_level: Option<&str>,
    ) -> std::io::Result<()> {
        let pi_agent_dir = temp_work_dir.join(".pi").join("agent");
        fs::create_dir_all(&pi_agent_dir)?;

        // Read environment configuration from the sandbox. A local docker factory returns the
        // DockerConfig environment; a cluster factory returns the pod's environment.
        let env_vars = self.sandbox_factory.environment().clone();

        // Claude/Opus/Sonnet/Haiku models are routed through the llama-swap
        // Anthropic Messages passthrough; everything else keeps using the
        // OpenAI-compatible endpoint.
        let use_anthropic = Self::is_anthropic_model(model);

        let (base_url, api_key, api_type) = if use_anthropic {
            let base_url = env_vars
                .get("ANTHROPIC_BASE_URL")
                .map(|s| s.as_str())
                .unwrap_or("http://host.docker.internal:8080");
            let api_key = env_vars
                .get("ANTHROPIC_AUTH_TOKEN")
                .map(|s| s.as_str())
                .or_else(|| env_vars.get("ANTHROPIC_API_KEY").map(|s| s.as_str()))
                .unwrap_or("placeholder-key");
            (base_url, api_key, "anthropic-messages")
        } else {
            // Use OpenAI endpoint (derived from ANTHROPIC_BASE_URL with /v1 suffix)
            let base_url = env_vars
                .get("OPENAI_BASE_URL")
                .map(|s| s.as_str())
                .unwrap_or("http://host.docker.internal:8080/v1");
            let api_key = env_vars
                .get("OPENAI_API_KEY")
                .map(|s| s.as_str())
                .unwrap_or_else(|| {
                    env_vars
                        .get("ANTHROPIC_AUTH_TOKEN")
                        .map(|s| s.as_str())
                        .unwrap_or("placeholder-key")
                });
            (base_url, api_key, "openai-completions")
        };

        // Build reasoning configuration: capability metadata the endpoint declares
        // for the model first, the built-in registry as the fallback. Only consulted
        // when a valid thinking level was selected — without one, no reasoning
        // configuration is written at all.
        let reasoning_config = match thinking_level
            .filter(|level| ThinkingLevel::parse(level).is_some())
            .map(|level| ThinkingLevel::parse(level).expect("filtered above"))
        {
            Some(level) => {
                if use_anthropic {
                    // Anthropic passthrough: the endpoint's OpenAI-shaped metadata
                    // does not describe it; the registry's claude entries do.
                    Some(ReasoningRegistry::get_for_model(model))
                } else {
                    self.resolve_reasoning_config(model, level).await
                }
            }
            None => None,
        };

        // Build the model JSON object using serde_json for proper escaping
        let mut model_map = serde_json::Map::new();
        model_map.insert(
            "id".to_string(),
            serde_json::Value::String(model.to_string()),
        );
        // All benchmark models have at least 256k context; set it explicitly
        // to prevent premature auto-compaction (pi defaults to 128k).
        model_map.insert(
            "contextWindow".to_string(),
            serde_json::Value::Number(serde_json::Number::from(262_144)),
        );
        // pi's maxTokens default (16384) is below what reasoning models spend
        // thinking: a splash run stopped with finish_reason "length" at
        // reasoning_tokens == output_tokens == 16384 and never emitted an
        // answer. 65536 stays under the smallest max_tokens advertised by the
        // llama-swap models on the benchmark box (81920), so no server clamps.
        model_map.insert(
            "maxTokens".to_string(),
            serde_json::Value::Number(serde_json::Number::from(65_536)),
        );

        if let Some(ref rc) = reasoning_config {
            // pi's hard gate for thinking support: without `reasoning: true`,
            // getSupportedThinkingLevels() returns only ["off"] and any level
            // (including the CLI `--thinking` flag) is clamped away, so no
            // reasoning parameter ever reaches the API.
            model_map.insert("reasoning".to_string(), serde_json::Value::Bool(true));

            // thinkingFormat is read from model.compat.thinkingFormat, not from
            // the model top level — a top-level key is silently ignored.
            let mut compat_map = serde_json::Map::new();
            if let Some(ref tf) = rc.thinking_format {
                compat_map.insert(
                    "thinkingFormat".to_string(),
                    serde_json::Value::String(tf.to_string()),
                );
            }
            if let Some(ref cc) = rc.compat {
                if let Some(sre) = cc.supports_reasoning_effort {
                    compat_map.insert(
                        "supportsReasoningEffort".to_string(),
                        serde_json::Value::Bool(sre),
                    );
                }
                if let Some(sdr) = cc.supports_developer_role {
                    compat_map.insert(
                        "supportsDeveloperRole".to_string(),
                        serde_json::Value::Bool(sdr),
                    );
                }
            }
            if !compat_map.is_empty() {
                model_map.insert("compat".to_string(), serde_json::Value::Object(compat_map));
            }

            if let Some(ref tlm) = rc.thinking_level_map {
                let mut level_map = serde_json::Map::new();
                let entries: &[(&str, &Option<serde_json::Value>)] = &[
                    ("off", &tlm.off),
                    ("minimal", &tlm.minimal),
                    ("low", &tlm.low),
                    ("medium", &tlm.medium),
                    ("high", &tlm.high),
                    ("xhigh", &tlm.xhigh),
                ];
                for (k, v) in entries {
                    if let Some(val) = v {
                        level_map.insert(k.to_string(), val.clone());
                    }
                }
                if !level_map.is_empty() {
                    model_map.insert(
                        "thinkingLevelMap".to_string(),
                        serde_json::Value::Object(level_map),
                    );
                }
            }
        }
        let model_obj = serde_json::Value::Object(model_map);

        // Build providers with serde_json for bulletproof escaping
        let mut provider = serde_json::Map::new();
        provider.insert(
            "baseUrl".to_string(),
            serde_json::Value::String(base_url.to_string()),
        );
        provider.insert(
            "apiKey".to_string(),
            serde_json::Value::String(api_key.to_string()),
        );
        provider.insert(
            "api".to_string(),
            serde_json::Value::String(api_type.to_string()),
        );
        provider.insert("models".to_string(), serde_json::json!([model_obj]));

        let mut providers = serde_json::Map::new();
        providers.insert(
            Self::provider_key_for_model(model).to_string(),
            serde_json::Value::Object(provider),
        );

        let mut root = serde_json::Map::new();
        root.insert(
            "providers".to_string(),
            serde_json::Value::Object(providers),
        );

        let models_json = serde_json::to_string_pretty(&serde_json::Value::Object(root))
            .map_err(std::io::Error::other)?;

        let models_file = pi_agent_dir.join("models.json");
        fs::write(&models_file, &models_json)?;
        debug!("Created models.json at: {:?} with {} provider (model={}, thinking_level={:?}, mechanism={:?})",
            models_file, Self::provider_key_for_model(model), model, thinking_level,
            reasoning_config.as_ref().map(|rc| &rc.mechanism));
        Ok(())
    }

    /// Reasoning configuration for the pi model config: capability metadata from
    /// the inference endpoint when it declares any for `model`, otherwise the
    /// built-in [`ReasoningRegistry`].
    async fn resolve_reasoning_config(
        &self,
        model: &str,
        level: ThinkingLevel,
    ) -> Option<ReasoningConfig> {
        let caps = match self.caps_endpoint.as_deref() {
            Some(endpoint) => {
                crate::model_caps::fetch_model_caps(endpoint, self.caps_api_key.as_deref(), model)
                    .await
            }
            None => None,
        };
        Self::reasoning_config_from_caps(caps, model, level)
    }

    /// Decide the reasoning configuration from endpoint metadata, falling back to
    /// the registry when the endpoint declares nothing usable.
    ///
    /// A model that declares `reasoning: false` gets no reasoning configuration at
    /// all: pi then clamps every level to "off" and sends no reasoning parameter,
    /// which is the honest encoding for a model that does not reason. An active
    /// level selection against such a model is warned about — the run proceeds, but
    /// its result must not silently claim it exercised reasoning.
    fn reasoning_config_from_caps(
        caps: Option<ModelCaps>,
        model: &str,
        level: ThinkingLevel,
    ) -> Option<ReasoningConfig> {
        if let Some(caps) = caps {
            if !caps.reasoning {
                if level.is_active() {
                    warn!(
                        "model '{model}' declares no reasoning support, but thinking level '{level}' was selected; running without reasoning parameters"
                    );
                }
                return None;
            }
            if let Some(config) =
                ReasoningConfig::from_reasoning_effort_levels(&caps.reasoning_effort_levels)
            {
                debug!(
                    "using endpoint capability metadata for '{model}': levels {:?}",
                    caps.reasoning_effort_levels
                );
                return Some(config);
            }
            warn!(
                "model '{model}' declares reasoning support but no usable reasoning_effort_levels ({:?}); falling back to the built-in reasoning registry",
                caps.reasoning_effort_levels
            );
        }
        Some(ReasoningRegistry::get_for_model(model))
    }

    /// Parse the copied JSONL trace for model and tool timing.
    fn trace_timings(
        results_dir: &Path,
        model: &str,
        language: &str,
        exercise: &str,
    ) -> crate::trace_timing::TraceTimings {
        let path = results_dir
            .join(result_directory("pi", model))
            .join(format!("trace_{}_{}.jsonl", language, exercise));
        crate::trace_timing::parse_trace_timings(&path)
    }

    /// Collects trace information from pi session files and exports to HTML.
    async fn collect_pi_trace(
        &self,
        sandbox: &Arc<dyn Sandbox>,
        temp_work_dir: &Path,
        results_dir: &Path,
        language: &str,
        exercise: &str,
        model: &str,
    ) -> Result<String, AgentError> {
        let cancellation = recover_poisoned(self.cancellation_token.lock()).clone();
        Self::collect_pi_trace_with_cancellation(
            sandbox,
            temp_work_dir,
            results_dir,
            language,
            exercise,
            model,
            cancellation,
        )
        .await
    }

    /// The body of [`Self::collect_pi_trace`], parameterized by the cancellation
    /// token: a phased run's handle exports the trace with the token captured at
    /// phase-A time, because the agent's own token field may already carry the
    /// next exercise's token once grading runs detached.
    async fn collect_pi_trace_with_cancellation(
        sandbox: &Arc<dyn Sandbox>,
        temp_work_dir: &Path,
        results_dir: &Path,
        language: &str,
        exercise: &str,
        model: &str,
        cancellation: Option<CancellationToken>,
    ) -> Result<String, AgentError> {
        let pi_sessions_dir = temp_work_dir.join(".pi").join("agent").join("sessions");

        if !pi_sessions_dir.exists() {
            warn!("No pi sessions directory found at: {:?}", pi_sessions_dir);
            return Ok(String::new());
        }

        info!("Found pi sessions directory at: {:?}", pi_sessions_dir);

        let mut html_traces: Vec<String> = Vec::new();
        let mut jsonl_files: Vec<PathBuf> = Vec::new();

        // Walk the sessions directory for session files
        for entry in WalkDir::new(&pi_sessions_dir) {
            let entry = entry?;
            let path = entry.path();

            if !path.is_file() {
                continue;
            }

            let file_name = path.file_name().unwrap().to_string_lossy().to_string();
            info!("Processing pi session file: {}", file_name);

            if file_name.ends_with(".jsonl") {
                // Copy JSONL trace files — NO agent in trace filename (per Java convention)
                let target_name = format!("trace_{language}_{exercise}.jsonl");
                let target_dir = results_dir.join(result_directory("pi", model));
                let _ = fs::create_dir_all(&target_dir);
                let target_path = target_dir.join(&target_name);
                fs::copy(path, &target_path)?;
                info!("Copied pi JSONL trace file: {}", target_name);
                jsonl_files.push(path.to_path_buf());
            } else if file_name.ends_with(".json") {
                let target_name = format!("log_pi_{language}_{exercise}_{file_name}");
                let target_dir = results_dir.join(result_directory("pi", model));
                let _ = fs::create_dir_all(&target_dir);
                let target_path = target_dir.join(&target_name);
                let _ = fs::copy(path, &target_path);
                info!("Copied pi JSON log file: {}", target_name);
            } else if file_name.ends_with(".html") {
                let html_content = fs::read_to_string(path)?;
                let len = html_content.len();
                html_traces.push(html_content);
                info!("Found HTML trace with {} chars", len);
            }
        }

        // Export JSONL files to HTML using pi --export command
        if !jsonl_files.is_empty() {
            info!(
                "Exporting {} JSONL trace file(s) to HTML",
                jsonl_files.len()
            );

            for jsonl_file in &jsonl_files {
                let base_name = jsonl_file
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .to_string()
                    .replace(".jsonl", "");

                // The .pi volume mount causes pi to crash during export because it
                // tries to create its own session directory inside the bind-mounted path.
                // Solution: copy the JSONL to /workspace root (which IS mounted) and
                // run export without the .pi volume mount.
                let jsonl_filename = jsonl_file.file_name().unwrap();
                let host_copy_path = temp_work_dir.join(jsonl_filename);
                fs::copy(jsonl_file, &host_copy_path)?;
                let container_jsonl_path = PathBuf::from("/workspace").join(jsonl_filename);
                let container_html_path =
                    PathBuf::from("/workspace").join(format!("{}.html", base_name));

                info!(
                    "Exporting from {} to {} (container paths)",
                    container_jsonl_path.display(),
                    container_html_path.display()
                );

                // Run: pi --export <jsonl_file> <html_file>
                // No .pi volume mount — just /workspace where the JSONL was copied.
                let host_dir = temp_work_dir.to_string_lossy().to_string();
                let export_command = [
                    "pi",
                    "--export",
                    container_jsonl_path.to_str().unwrap(),
                    container_html_path.to_str().unwrap(),
                ];
                let export_result = sandbox
                    .run(SandboxCommand {
                        container_image: None,
                        work_dir: Some("/workspace"),
                        command: &export_command,
                        prompt: None,
                        timeout_seconds: Some(60),
                        memory_limit: None,
                        volume_host_dir: Some(&host_dir),
                        enable_pi_volume: false,
                        cancellation: cancellation.clone(),
                    })
                    .await;

                if let Ok(ref result) = export_result {
                    info!(
                        "Export completed. Success: {:?}, Exit code: {:?}",
                        result.completed, result.exit_code
                    );
                    if !result.output.is_empty() {
                        let preview = crate::safe_truncate(&result.output, 1000);
                        info!("Export output: {}", preview);
                    }
                } else {
                    warn!("Export failed to execute");
                }

                // Check if HTML file exists on host side (copied to /workspace)
                let host_html_file = temp_work_dir.join(format!("{}.html", base_name));

                if host_html_file.exists() {
                    info!("Found HTML file at: {:?}", host_html_file);
                    let html_content = fs::read_to_string(&host_html_file)?;
                    html_traces.push(html_content);
                    info!(
                        "Read HTML trace with {} chars",
                        html_traces.last().unwrap().len()
                    );

                    // Copy to results directory with standard naming
                    let html_target_name = format!("trace_{language}_{exercise}.html");
                    let target_dir = results_dir.join(result_directory("pi", model));
                    let _ = fs::copy(&host_html_file, target_dir.join(&html_target_name));
                    info!(
                        "Copied HTML trace to results directory: {}",
                        html_target_name
                    );
                } else {
                    warn!("HTML file not found at: {:?}", host_html_file);
                    // List what's actually in the temp work dir
                    if let Ok(entries) = fs::read_dir(temp_work_dir) {
                        let files: Vec<String> = entries
                            .filter_map(|e| e.ok())
                            .map(|e| e.file_name().to_string_lossy().to_string())
                            .collect();
                        warn!("Contents of temp work dir: {:?}", files);
                    }
                }
            }
        }

        if html_traces.is_empty() {
            warn!("No HTML traces found or generated");
        } else {
            info!("Found/generated {} HTML trace(s)", html_traces.len());
        }

        Ok(html_traces.first().cloned().unwrap_or_default())
    }

    /// The npm global root holding pi's extensions inside this sandbox.
    ///
    /// The local runner image installs them under `/usr/lib/node_modules` (Debian NodeSource's
    /// global root). The cluster sandbox injects the agent image's extensions into
    /// `/agent-ext/lib/node_modules` and names it with `LLMB_PI_NPM_GLOBAL`, because mounting an
    /// emptyDir over `/usr/lib/node_modules` would hide the JavaScript toolchain's own global
    /// packages (jest, babel) that the sandbox image installs there.
    fn npm_global(&self) -> String {
        self.sandbox_factory
            .environment()
            .get("LLMB_PI_NPM_GLOBAL")
            .cloned()
            .unwrap_or_else(|| "/usr/lib/node_modules".to_string())
    }

    /// Builds the command line arguments for invoking pi.
    /// Includes --thinking flag when thinking_level is specified.
    /// Extensions are loaded via --extension flags pointing to globally installed npm packages.
    fn build_pi_command(
        &self,
        prompt: &str,
        model: &str,
        thinking_level: Option<&str>,
    ) -> Vec<String> {
        // Pi extensions installed globally via npm at build time.
        // Package "pi" fields from package.json:
        //   @mrclrchtr/supi-bash-timeout: extensions: ["./src/extension.ts"]
        // Debian NodeSource installs to /usr/lib/node_modules (not /usr/local).
        // This must match the npm global root inside the sandbox.
        let npm_global = self.npm_global();

        let mut command = vec![
            "pi".to_string(),
            "--mode".to_string(),
            "json".to_string(),
            "--tools".to_string(),
            "read,bash,edit,write,grep,find,ls,codemode".to_string(),
            "--provider".to_string(),
            Self::provider_key_for_model(model).to_string(),
            "--model".to_string(),
            model.to_string(),
            // bash-timeout extension — injects default timeouts on bash tool calls
            "--extension".to_string(),
            format!("{npm_global}/@mrclrchtr/supi-bash-timeout/src/extension.ts"),
        ];

        // Add thinking level if specified
        if let Some(level) = thinking_level {
            command.push("--thinking".to_string());
            command.push(level.to_string());
        }

        command.push(prompt.to_string());
        command
    }
}

/// Phase B handle for a pi SWE-bench run: everything the detached grading task
/// needs after the agent phase ends. Owns the sandbox `Arc` (dropping it tears
/// the pod/container down) and the work dir (removed on `Drop`, which runs on
/// the normal path, on errors and on panics).
struct PiSwebVerification {
    sandbox: Arc<dyn Sandbox>,
    work_dir: PathBuf,
    instance_id: String,
    model: String,
    eval_timeout_secs: u64,
    results_dir: PathBuf,
    /// Agent-phase timing. Benchmark time is the agent phase only — semantics
    /// unchanged by the split.
    start_dt: chrono::DateTime<chrono::Utc>,
    end_dt: chrono::DateTime<chrono::Utc>,
    duration_ms: u64,
    /// Agent-phase outcome.
    agent_completed: bool,
    agent_exit_code: i32,
    agent_container_id: String,
    /// Token captured at phase-A time; phase B must pass it to every command
    /// (the agent's own token field may already carry the next exercise's).
    cancellation: Option<CancellationToken>,
}

#[async_trait::async_trait]
impl VerificationHandle for PiSwebVerification {
    async fn complete(&self) -> Result<AgentResult, AgentError> {
        let grading_start = Instant::now();

        // Collect trace from pi session files — use the agent-model subdirectory
        let _trace = PiAgent::collect_pi_trace_with_cancellation(
            &self.sandbox,
            &self.work_dir,
            &self.results_dir,
            crate::sweb_runner::SWEB_LANGUAGE,
            &self.instance_id,
            &self.model,
            self.cancellation.clone(),
        )
        .await
        .unwrap_or_default();
        let timings = PiAgent::trace_timings(
            &self.results_dir,
            &self.model,
            crate::sweb_runner::SWEB_LANGUAGE,
            &self.instance_id,
        );

        // Run the official eval.sh against pi's edits and grade it.
        let tests_json = fs::read(self.work_dir.join(crate::sweb_runner::TESTS_JSON))?;
        let outcome = crate::sweb_runner::run_eval_and_grade(
            &self.sandbox,
            &self.instance_id,
            &self.work_dir,
            &tests_json,
            self.eval_timeout_secs,
            self.cancellation.clone(),
        )
        .await?;

        let pi_success = self.agent_completed && self.agent_exit_code == 0;
        let success = pi_success && outcome.success();
        let error_message = if !success {
            if !pi_success {
                Some(format!(
                    "Pi agent failed with exit code: {}",
                    self.agent_exit_code
                ))
            } else {
                outcome.error_message()
            }
        } else {
            None
        };

        let mut builder = AgentResult::builder()
            .category(benchmark_types::Category::Sweb)
            .exercise_name(self.instance_id.clone())
            .language(crate::sweb_runner::SWEB_LANGUAGE.to_string())
            .success(success)
            .exit_code(outcome.exit_code)
            .output(outcome.output())
            .duration_ms(self.duration_ms)
            .start_time(self.start_dt.to_rfc3339())
            .end_time(self.end_dt.to_rfc3339())
            .error_message(error_message)
            .model_time_ms(timings.model_time_ms)
            .tool_time_ms(timings.tool_time_ms)
            .grading_duration_ms(Some(grading_start.elapsed().as_millis() as u64));
        if let Some(id) = outcome.container_id.clone().or_else(|| {
            (!self.agent_container_id.is_empty()).then(|| self.agent_container_id.clone())
        }) {
            builder = builder.container_id(id);
        }
        Ok(builder.build())
    }
}

impl Drop for PiSwebVerification {
    fn drop(&mut self) {
        // Work-dir removal moved from phase A to the handle: it runs on every
        // exit path, including a panic inside phase B. Dropping `self.sandbox`
        // (field drop order follows `drop`) tears the pod down the same way.
        let _ = fs::remove_dir_all(&self.work_dir);
    }
}

/// Phase B handle for a pi polyglot run: everything the detached grading task
/// needs after the agent phase ends. Owns the sandbox `Arc` (dropping it tears
/// the pod/container down) and the work dir (removed on `Drop`, which runs on
/// the normal path, on errors and on panics).
struct PiExerciseVerification {
    sandbox: Arc<dyn Sandbox>,
    sandbox_factory: Arc<dyn SandboxFactory>,
    work_dir: PathBuf,
    exercise: Exercise,
    model: String,
    results_dir: PathBuf,
    /// Agent-phase timing. Benchmark time is the agent phase only — semantics
    /// unchanged by the split.
    start_dt: chrono::DateTime<chrono::Utc>,
    end_dt: chrono::DateTime<chrono::Utc>,
    duration_ms: u64,
    /// Agent-phase outcome.
    agent_completed: bool,
    agent_exit_code: i32,
    agent_container_id: String,
    /// Token captured at phase-A time; phase B must pass it to the trace
    /// export and the test run — a fired token has to kill the test run.
    cancellation: Option<CancellationToken>,
}

#[async_trait::async_trait]
impl VerificationHandle for PiExerciseVerification {
    async fn complete(&self) -> Result<AgentResult, AgentError> {
        let grading_start = Instant::now();

        // Collect trace from pi session files — use the agent-model subdirectory
        let _trace = PiAgent::collect_pi_trace_with_cancellation(
            &self.sandbox,
            &self.work_dir,
            &self.results_dir,
            &self.exercise.language,
            &self.exercise.name,
            &self.model,
            self.cancellation.clone(),
        )
        .await
        .unwrap_or_default();
        let timings = PiAgent::trace_timings(
            &self.results_dir,
            &self.model,
            &self.exercise.language,
            &self.exercise.name,
        );

        // Run tests in Docker to verify the agent's solution.
        // This mirrors the Java flow where runReferenceSolution() calls
        // runTestsInDocker() after runAgent(). Without this, a pi that
        // crashes or can't connect still exits 0 and is incorrectly
        // marked as success.
        let test_agent = ReferenceAgent::with_sandbox_factory(self.sandbox_factory.clone());
        let test_result = test_agent
            .run_tests_with_sandbox(
                &self.sandbox,
                &self.exercise,
                &self.work_dir,
                self.cancellation.clone(),
            )
            .await;

        // The overall success is determined by whether tests pass.
        // If pi failed, we still report test failure (pi didn't produce a solution).
        let test_ok = match &test_result {
            Ok(t) => t.success,
            Err(_) => false,
        };
        let pi_success = self.agent_completed && self.agent_exit_code == 0;
        let success = pi_success && test_ok;

        let error_message = if !success {
            if !pi_success {
                Some(format!(
                    "Pi agent failed with exit code: {}",
                    self.agent_exit_code
                ))
            } else {
                test_result
                    .as_ref()
                    .ok()
                    .and_then(|t| t.error_message.clone())
            }
        } else {
            None
        };

        Ok(AgentResult::builder()
            .exercise_name(self.exercise.name.clone())
            .language(self.exercise.language.clone())
            .success(success)
            .exit_code(
                test_result
                    .as_ref()
                    .map(|t| t.exit_code)
                    .unwrap_or(self.agent_exit_code),
            )
            .output(String::new()) // Don't store raw output - trace is saved separately
            .duration_ms(self.duration_ms)
            .start_time(self.start_dt.to_rfc3339())
            .end_time(self.end_dt.to_rfc3339())
            .error_message(error_message)
            .container_id(
                test_result
                    .as_ref()
                    .map(|t| t.container_id.clone())
                    .unwrap_or_else(|_| self.agent_container_id.clone()),
            )
            .model_time_ms(timings.model_time_ms)
            .tool_time_ms(timings.tool_time_ms)
            .grading_duration_ms(Some(grading_start.elapsed().as_millis() as u64))
            .build())
    }
}

impl Drop for PiExerciseVerification {
    fn drop(&mut self) {
        // Work-dir removal moved from phase A to the handle: it runs on every
        // exit path, including a panic inside phase B. Dropping `self.sandbox`
        // (field drop order follows `drop`) tears the pod down the same way.
        let _ = fs::remove_dir_all(&self.work_dir);
    }
}

#[async_trait::async_trait]
impl Agent for PiAgent {
    fn set_cancellation_token(&self, token: Option<CancellationToken>) {
        *recover_poisoned(self.cancellation_token.lock()) = token;
    }

    async fn run_exercise(
        &self,
        exercise: &Exercise,
        source: &dyn ExerciseSource,
        model: &str,
        thinking_level: Option<&str>,
        results_dir: &Path,
    ) -> Result<AgentResult, AgentError> {
        self.run_exercise_with_timeout(exercise, source, model, thinking_level, results_dir, None)
            .await
    }

    async fn run_aoc(
        &self,
        day: &benchmark_types::aoc::AocDay,
        work_dir: &Path,
        validator_url: &str,
        model: &str,
        thinking_level: Option<&str>,
        results_dir: &Path,
    ) -> Result<AgentResult, AgentError> {
        let start_time = Instant::now();
        let start_dt = chrono::Utc::now();
        info!("Running Pi agent for AoC day {}", day.day);

        // Build the AoC prompt (the validator URL is embedded in the prompt).
        let prompt = crate::aoc_runner::AocRunner::new(day.user.clone(), results_dir)
            .build_prompt(day, validator_url);

        // Create models.json with the correct model + thinking level.
        self.create_models_json(work_dir, model, thinking_level)
            .await?;

        // One sandbox per AoC day.
        let sandbox = self.sandbox_factory.create().await?;

        // Build and run the pi command.
        let command = self.build_pi_command(&prompt, model, thinking_level);
        let prompt_arg = command.last().map(|s| s.as_str());
        let command_refs: Vec<&str> = command[..command.len().saturating_sub(1)]
            .iter()
            .map(|s| s.as_str())
            .collect();

        info!(
            "Running Pi agent for AoC day {} (model: {})",
            day.day, model
        );
        info!("Temp work dir: {:?}", work_dir);

        let processor = Arc::clone(&self.message_processor);
        let cancellation = recover_poisoned(self.cancellation_token.lock()).clone();

        // Inject AOC_VALIDATOR_URL into the container so the agent can reach it.
        let mut extra_env = std::collections::HashMap::new();
        extra_env.insert("AOC_VALIDATOR_URL".to_string(), validator_url.to_string());

        let host_dir = work_dir.to_string_lossy().to_string();
        let result = sandbox
            .run_with_env(
                SandboxCommand {
                    container_image: None,
                    work_dir: Some("/workspace"),
                    command: &command_refs,
                    prompt: prompt_arg,
                    timeout_seconds: None,
                    memory_limit: None,
                    volume_host_dir: Some(&host_dir),
                    enable_pi_volume: true,
                    cancellation,
                },
                Some(std::sync::Arc::new(move |line| {
                    let proc = recover_poisoned(processor.lock());
                    proc.process(line);
                })),
                Some(&extra_env),
            )
            .await?;

        let end_dt = chrono::Utc::now();
        let duration_ms = start_time.elapsed().as_millis() as u64;
        let pi_success = result.completed && result.exit_code == 0;

        if !pi_success {
            let preview = crate::safe_truncate(&result.output, 1000);
            error!(
                "Pi agent AoC day {} FAILED: exit={}, completed={}, output(first 1000)={}",
                day.day, result.exit_code, result.completed, preview
            );
        } else {
            info!(
                "Pi agent AoC day {} completed in {}ms",
                day.day, duration_ms
            );
        }

        // Collect the pi trace, as for Exercism runs.
        let model_str = model.to_string();
        let _trace = self
            .collect_pi_trace(
                &sandbox,
                work_dir,
                results_dir,
                day.language(),
                &day.exercise_name(),
                &model_str,
            )
            .await
            .unwrap_or_default();
        let timings = Self::trace_timings(
            results_dir,
            &model_str,
            day.language(),
            &day.exercise_name(),
        );

        let error_message = if !pi_success {
            Some(format!(
                "Pi agent failed with exit code: {}",
                result.exit_code
            ))
        } else {
            None
        };

        Ok(AgentResult::builder()
            .category(benchmark_types::Category::Aoc2015)
            .exercise_name(day.exercise_name())
            .language(day.language().to_string())
            .success(pi_success)
            .exit_code(result.exit_code)
            .output(String::new())
            .duration_ms(duration_ms)
            .start_time(start_dt.to_rfc3339())
            .end_time(end_dt.to_rfc3339())
            .error_message(error_message)
            .container_id(result.container_id)
            .model_time_ms(timings.model_time_ms)
            .tool_time_ms(timings.tool_time_ms)
            .build())
    }

    #[tracing::instrument(skip(self, source), fields(exercise = %exercise.name, language = %exercise.language))]
    async fn run_exercise_with_timeout(
        &self,
        exercise: &Exercise,
        source: &dyn ExerciseSource,
        model: &str,
        thinking_level: Option<&str>,
        results_dir: &Path,
        timeout_override_secs: Option<u64>,
    ) -> Result<AgentResult, AgentError> {
        let start_time = Instant::now();
        let start_dt = chrono::Utc::now();
        info!("Running Pi agent for exercise: {}", exercise.name);
        if let Some(t) = timeout_override_secs {
            info!("  Timeout override: {}s", t);
        }

        // Create temporary working directory and copy exercise files (shared logic)
        let temp_work_dir = super::exercise_files::create_temp_work_dir(exercise)?;
        super::exercise_files::materialize_exercise(source, exercise, &temp_work_dir)?;

        // Patch tests (remove @Disabled, #[ignore], xtest) — matches Java behavior
        crate::agent::test_patches::run_patch_tests(exercise, &temp_work_dir)?;

        // Create exercise prompt
        let prompt = Self::create_exercise_prompt(exercise, &temp_work_dir)?;

        // Use model from run_exercise parameter (matches Java behavior)
        let model = model.to_string();

        // Create models.json with the correct model and thinking level from queue
        self.create_models_json(&temp_work_dir, &model, thinking_level)
            .await?;

        // One sandbox per exercise. The pi run, its trace export and the test command share it,
        // so a cluster run keeps one pod for the whole exercise and a local run keeps the
        // historical fresh-container-per-command shape.
        let sandbox = self.sandbox_factory.create().await?;

        // Build and run pi command
        let command = self.build_pi_command(&prompt, &model, thinking_level);
        // Prompt is the last element — pass separately so it's never in logs
        let prompt_arg = command.last().map(|s| s.as_str());
        let command_refs: Vec<&str> = command[..command.len().saturating_sub(1)]
            .iter()
            .map(|s| s.as_str())
            .collect();

        // Log environment and configuration for debugging
        let env_vars = self.sandbox_factory.environment().clone();
        info!(
            "Running Pi agent for exercise: {} (language: {})",
            exercise.name, exercise.language
        );
        info!("Temp work dir: {:?}", temp_work_dir);
        info!(
            "Container work dir: /workspace{}",
            if exercise.language == "cpp" {
                "/<exercise_name>"
            } else {
                ""
            }
        );
        info!("Model: {}", model);
        info!(
            "OPENAI_BASE_URL: {}",
            env_vars
                .get("OPENAI_BASE_URL")
                .map(|s| s.as_str())
                .unwrap_or("NOT SET")
        );
        info!(
            "OPENAI_API_KEY set: {}",
            env_vars
                .get("OPENAI_API_KEY")
                .map(|_| "yes")
                .unwrap_or("no")
        );
        info!(
            "ANTHROPIC_MODEL: {}",
            env_vars
                .get("ANTHROPIC_MODEL")
                .map(|s| s.as_str())
                .unwrap_or("NOT SET")
        );
        info!(
            "ANTHROPIC_AUTH_TOKEN set: {}",
            env_vars
                .get("ANTHROPIC_AUTH_TOKEN")
                .map(|_| "yes")
                .unwrap_or("no")
        );

        let processor = Arc::clone(&self.message_processor);
        // For C++, use subdirectory as work dir
        let container_work_dir = if exercise.language == "cpp" {
            format!("/workspace/{}", exercise.name)
        } else {
            "/workspace".to_string()
        };
        let cancellation = recover_poisoned(self.cancellation_token.lock()).clone();
        let host_dir = temp_work_dir.to_string_lossy().to_string();
        let result = sandbox
            .run_with_callback(
                SandboxCommand {
                    container_image: None,
                    work_dir: Some(&container_work_dir),
                    command: &command_refs,
                    prompt: prompt_arg,
                    timeout_seconds: timeout_override_secs,
                    memory_limit: None,
                    volume_host_dir: Some(&host_dir),
                    enable_pi_volume: true,
                    cancellation: cancellation.clone(),
                },
                Some(std::sync::Arc::new(move |line| {
                    let proc = recover_poisoned(processor.lock());
                    proc.process(line);
                })),
            )
            .await?;

        // Capture end time and duration right after the agent finishes.
        // Test verification and trace collection happen afterwards and should
        // not count toward the agent's execution time.
        let end_dt = chrono::Utc::now();
        let duration_ms = start_time.elapsed().as_millis() as u64;
        let pi_success = result.completed && result.exit_code == 0;

        if !pi_success {
            let output_preview = if result.output.len() > 1000 {
                format!(
                    "{}...[truncated]",
                    crate::safe_truncate(&result.output, 1000)
                )
            } else {
                result.output.clone()
            };
            error!(
                "Pi agent exercise FAILED: {} (language: {})\n\
                 Exit code: {}\n\
                 Completed: {}\n\
                 Container ID: {}\n\
                 Output (first 1000 chars): {}",
                exercise.name,
                exercise.language,
                result.exit_code,
                result.completed,
                result.container_id,
                output_preview
            );
        } else {
            info!(
                "Pi agent completed: {}. Duration: {}ms",
                exercise.name, duration_ms
            );
        }

        // Collect trace from pi session files — use the agent-model subdirectory
        let model_str = model.to_string();
        let _trace = self
            .collect_pi_trace(
                &sandbox,
                &temp_work_dir,
                results_dir,
                &exercise.language,
                &exercise.name,
                &model_str,
            )
            .await
            .unwrap_or_default();
        let timings =
            Self::trace_timings(results_dir, &model_str, &exercise.language, &exercise.name);

        // Run tests in Docker to verify the agent's solution.
        // This mirrors the Java flow where runReferenceSolution() calls
        // runTestsInDocker() after runAgent(). Without this, a pi that
        // crashes or can't connect still exits 0 and is incorrectly
        // marked as success.
        let test_agent = ReferenceAgent::with_sandbox_factory(self.sandbox_factory.clone());
        let test_result = test_agent
            .run_tests_with_sandbox(&sandbox, exercise, &temp_work_dir, cancellation)
            .await;

        // Cleanup
        let _ = fs::remove_dir_all(&temp_work_dir);

        // The overall success is determined by whether tests pass.
        // If pi failed, we still report test failure (pi didn't produce a solution).
        let test_ok = match &test_result {
            Ok(t) => t.success,
            Err(_) => false,
        };
        let success = pi_success && test_ok;

        let error_message = if !success {
            if !pi_success {
                Some(format!(
                    "Pi agent failed with exit code: {}",
                    result.exit_code
                ))
            } else {
                test_result
                    .as_ref()
                    .ok()
                    .and_then(|t| t.error_message.clone())
            }
        } else {
            None
        };

        Ok(AgentResult::builder()
            .exercise_name(exercise.name.clone())
            .language(exercise.language.clone())
            .success(success)
            .exit_code(
                test_result
                    .as_ref()
                    .map(|t| t.exit_code)
                    .unwrap_or(result.exit_code),
            )
            .output(String::new()) // Don't store raw output - trace is saved separately
            .duration_ms(duration_ms)
            .start_time(start_dt.to_rfc3339())
            .end_time(end_dt.to_rfc3339())
            .error_message(error_message)
            .container_id(
                test_result
                    .as_ref()
                    .map(|t| t.container_id.clone())
                    .unwrap_or(result.container_id),
            )
            .model_time_ms(timings.model_time_ms)
            .tool_time_ms(timings.tool_time_ms)
            .build())
    }

    #[tracing::instrument(skip(self, source), fields(exercise = %exercise.name, language = %exercise.language))]
    async fn run_phased_exercise(
        &self,
        exercise: &Exercise,
        source: Arc<dyn ExerciseSource>,
        model: &str,
        thinking_level: Option<&str>,
        results_dir: &Path,
        timeout_override_secs: Option<u64>,
    ) -> Result<PhasedOutcome, AgentError> {
        // Phase A: sandbox + pi run + timing. Benchmark time ends at the
        // `end_dt` capture below; trace export and test verification are
        // phase B (the handle). On `Pending` the handle owns the work dir;
        // on an error the caller's temp dir leaks exactly as the monolithic
        // path's `?` early-returns do.
        let start_time = Instant::now();
        let start_dt = chrono::Utc::now();
        info!("Running Pi agent for exercise: {}", exercise.name);
        if let Some(t) = timeout_override_secs {
            info!("  Timeout override: {}s", t);
        }

        // Create temporary working directory and copy exercise files (shared logic)
        let temp_work_dir = super::exercise_files::create_temp_work_dir(exercise)?;
        super::exercise_files::materialize_exercise(source.as_ref(), exercise, &temp_work_dir)?;

        // Patch tests (remove @Disabled, #[ignore], xtest) — matches Java behavior
        crate::agent::test_patches::run_patch_tests(exercise, &temp_work_dir)?;

        // Create exercise prompt
        let prompt = Self::create_exercise_prompt(exercise, &temp_work_dir)?;

        // Use model from run_exercise parameter (matches Java behavior)
        let model = model.to_string();

        // Create models.json with the correct model and thinking level from queue
        self.create_models_json(&temp_work_dir, &model, thinking_level)
            .await?;

        // One sandbox per exercise. The pi run, its trace export and the test command share it,
        // so a cluster run keeps one pod for the whole exercise and a local run keeps the
        // historical fresh-container-per-command shape.
        let sandbox = self.sandbox_factory.create().await?;

        // Build and run pi command
        let command = self.build_pi_command(&prompt, &model, thinking_level);
        // Prompt is the last element — pass separately so it's never in logs
        let prompt_arg = command.last().map(|s| s.as_str());
        let command_refs: Vec<&str> = command[..command.len().saturating_sub(1)]
            .iter()
            .map(|s| s.as_str())
            .collect();

        // Log environment and configuration for debugging
        let env_vars = self.sandbox_factory.environment().clone();
        info!(
            "Running Pi agent for exercise: {} (language: {})",
            exercise.name, exercise.language
        );
        info!("Temp work dir: {:?}", temp_work_dir);
        info!(
            "Container work dir: /workspace{}",
            if exercise.language == "cpp" {
                "/<exercise_name>"
            } else {
                ""
            }
        );
        info!("Model: {}", model);
        info!(
            "OPENAI_BASE_URL: {}",
            env_vars
                .get("OPENAI_BASE_URL")
                .map(|s| s.as_str())
                .unwrap_or("NOT SET")
        );
        info!(
            "OPENAI_API_KEY set: {}",
            env_vars
                .get("OPENAI_API_KEY")
                .map(|_| "yes")
                .unwrap_or("no")
        );
        info!(
            "ANTHROPIC_MODEL: {}",
            env_vars
                .get("ANTHROPIC_MODEL")
                .map(|s| s.as_str())
                .unwrap_or("NOT SET")
        );
        info!(
            "ANTHROPIC_AUTH_TOKEN set: {}",
            env_vars
                .get("ANTHROPIC_AUTH_TOKEN")
                .map(|_| "yes")
                .unwrap_or("no")
        );

        let processor = Arc::clone(&self.message_processor);
        // For C++, use subdirectory as work dir
        let container_work_dir = if exercise.language == "cpp" {
            format!("/workspace/{}", exercise.name)
        } else {
            "/workspace".to_string()
        };
        let cancellation = recover_poisoned(self.cancellation_token.lock()).clone();
        let host_dir = temp_work_dir.to_string_lossy().to_string();
        let result = sandbox
            .run_with_callback(
                SandboxCommand {
                    container_image: None,
                    work_dir: Some(&container_work_dir),
                    command: &command_refs,
                    prompt: prompt_arg,
                    timeout_seconds: timeout_override_secs,
                    memory_limit: None,
                    volume_host_dir: Some(&host_dir),
                    enable_pi_volume: true,
                    cancellation: cancellation.clone(),
                },
                Some(std::sync::Arc::new(move |line| {
                    let proc = recover_poisoned(processor.lock());
                    proc.process(line);
                })),
            )
            .await?;

        // Capture end time and duration right after the agent finishes.
        // Test verification and trace collection happen afterwards and should
        // not count toward the agent's execution time.
        let end_dt = chrono::Utc::now();
        let duration_ms = start_time.elapsed().as_millis() as u64;
        let pi_success = result.completed && result.exit_code == 0;

        if !pi_success {
            let output_preview = if result.output.len() > 1000 {
                format!(
                    "{}...[truncated]",
                    crate::safe_truncate(&result.output, 1000)
                )
            } else {
                result.output.clone()
            };
            error!(
                "Pi agent exercise FAILED: {} (language: {})\n\
                 Exit code: {}\n\
                 Completed: {}\n\
                 Container ID: {}\n\
                 Output (first 1000 chars): {}",
                exercise.name,
                exercise.language,
                result.exit_code,
                result.completed,
                result.container_id,
                output_preview
            );
        } else {
            info!(
                "Pi agent completed: {}. Duration: {}ms",
                exercise.name, duration_ms
            );
        }

        Ok(PhasedOutcome::Pending(Arc::new(PiExerciseVerification {
            sandbox,
            sandbox_factory: self.sandbox_factory.clone(),
            work_dir: temp_work_dir,
            exercise: exercise.clone(),
            model,
            results_dir: results_dir.to_path_buf(),
            start_dt,
            end_dt,
            duration_ms,
            agent_completed: result.completed,
            agent_exit_code: result.exit_code,
            agent_container_id: result.container_id,
            cancellation,
        })))
    }

    #[tracing::instrument(skip(self), fields(instance = %instance_id))]
    async fn run_sweb(
        &self,
        instance_id: &str,
        work_dir: &Path,
        image: &str,
        model: &str,
        thinking_level: Option<&str>,
        results_dir: &Path,
        eval_timeout_secs: u64,
    ) -> Result<AgentResult, AgentError> {
        let start_time = Instant::now();
        let start_dt = chrono::Utc::now();
        info!("Running Pi agent for SWE-bench instance: {instance_id} (image: {image})");

        // models.json goes into the host work dir's .pi/agent (mounted/injected at
        // /home/runner/.pi/agent — pi will not load it from an untrusted project dir).
        self.create_models_json(work_dir, model, thinking_level)
            .await?;
        let prompt = crate::sweb_runner::build_prompt(work_dir, instance_id)?;

        // One sandbox for the whole instance: the pi run, trace export and eval.sh share it, so
        // the agent's edits to /testbed survive to eval.
        let sandbox = self.sandbox_factory.create_with_image(Some(image)).await?;

        let command = self.build_pi_command(&prompt, model, thinking_level);
        let prompt_arg = command.last().map(|s| s.as_str());
        let command_refs: Vec<&str> = command[..command.len().saturating_sub(1)]
            .iter()
            .map(|s| s.as_str())
            .collect();

        let processor = Arc::clone(&self.message_processor);
        let cancellation = recover_poisoned(self.cancellation_token.lock()).clone();
        let host_dir = work_dir.to_string_lossy().to_string();
        let result = sandbox
            .run_with_callback(
                SandboxCommand {
                    container_image: None,
                    work_dir: Some(crate::sweb_runner::CONTAINER_WORK_DIR),
                    command: &command_refs,
                    prompt: prompt_arg,
                    timeout_seconds: None,
                    memory_limit: None,
                    volume_host_dir: Some(&host_dir),
                    // Marks the agent phase: local docker injects pi from the agent image into
                    // the task image on this flag, and the .pi volume is mounted.
                    enable_pi_volume: true,
                    cancellation: cancellation.clone(),
                },
                Some(std::sync::Arc::new(move |line| {
                    let proc = recover_poisoned(processor.lock());
                    proc.process(line);
                })),
            )
            .await?;

        // Capture end time right after pi finishes; trace collection and eval are verification.
        let end_dt = chrono::Utc::now();
        let duration_ms = start_time.elapsed().as_millis() as u64;
        let pi_success = result.completed && result.exit_code == 0;
        if !pi_success {
            error!(
                "Pi agent SWE-bench instance {instance_id} FAILED: exit code {} completed {}",
                result.exit_code, result.completed
            );
        }

        if cancellation.as_ref().is_some_and(|t| t.is_cancelled()) {
            // Cancelled: skip trace export and eval — the executor marks the session
            // CANCELLED regardless, and a cancelled run should not burn an eval timeout.
            let mut builder = AgentResult::builder()
                .category(benchmark_types::Category::Sweb)
                .exercise_name(instance_id.to_string())
                .language(crate::sweb_runner::SWEB_LANGUAGE.to_string())
                .success(false)
                .exit_code(result.exit_code)
                .output(result.output.clone())
                .duration_ms(duration_ms)
                .start_time(start_dt.to_rfc3339())
                .end_time(end_dt.to_rfc3339())
                .error_message(Some("cancelled".to_string()));
            if !result.container_id.is_empty() {
                builder = builder.container_id(result.container_id.clone());
            }
            return Ok(builder.build());
        }

        let _trace = self
            .collect_pi_trace(
                &sandbox,
                work_dir,
                results_dir,
                crate::sweb_runner::SWEB_LANGUAGE,
                instance_id,
                model,
            )
            .await
            .unwrap_or_default();
        let timings = Self::trace_timings(
            results_dir,
            model,
            crate::sweb_runner::SWEB_LANGUAGE,
            instance_id,
        );

        // Run the official eval.sh against pi's edits and grade it.
        let tests_json = fs::read(work_dir.join(crate::sweb_runner::TESTS_JSON))?;
        let outcome = crate::sweb_runner::run_eval_and_grade(
            &sandbox,
            instance_id,
            work_dir,
            &tests_json,
            eval_timeout_secs,
            cancellation,
        )
        .await?;

        let success = pi_success && outcome.success();
        let error_message = if !success {
            if !pi_success {
                Some(format!(
                    "Pi agent failed with exit code: {}",
                    result.exit_code
                ))
            } else {
                outcome.error_message()
            }
        } else {
            None
        };

        let mut builder = AgentResult::builder()
            .category(benchmark_types::Category::Sweb)
            .exercise_name(instance_id.to_string())
            .language(crate::sweb_runner::SWEB_LANGUAGE.to_string())
            .success(success)
            .exit_code(outcome.exit_code)
            .output(outcome.output())
            .duration_ms(duration_ms)
            .start_time(start_dt.to_rfc3339())
            .end_time(end_dt.to_rfc3339())
            .error_message(error_message)
            .model_time_ms(timings.model_time_ms)
            .tool_time_ms(timings.tool_time_ms);
        if let Some(id) = outcome
            .container_id
            .clone()
            .or_else(|| (!result.container_id.is_empty()).then(|| result.container_id.clone()))
        {
            builder = builder.container_id(id);
        }
        Ok(builder.build())
    }

    #[tracing::instrument(skip(self), fields(instance = %instance_id))]
    async fn run_phased_sweb(
        &self,
        instance_id: &str,
        work_dir: &Path,
        image: &str,
        model: &str,
        thinking_level: Option<&str>,
        results_dir: &Path,
        eval_timeout_secs: u64,
    ) -> Result<PhasedOutcome, AgentError> {
        // Phase A: sandbox + agent run + timing. Benchmark time ends at the
        // `end_dt` capture below; trace export and eval are phase B (the
        // handle). On `Pending` the handle owns the work dir; on `Complete`
        // or an error the caller does, exactly as with `run_sweb`.
        let start_time = Instant::now();
        let start_dt = chrono::Utc::now();
        info!("Running Pi agent for SWE-bench instance: {instance_id} (image: {image})");

        // models.json goes into the host work dir's .pi/agent (mounted/injected at
        // /home/runner/.pi/agent — pi will not load it from an untrusted project dir).
        self.create_models_json(work_dir, model, thinking_level)
            .await?;
        let prompt = crate::sweb_runner::build_prompt(work_dir, instance_id)?;

        // One sandbox for the whole instance: the pi run, trace export and eval.sh share it, so
        // the agent's edits to /testbed survive to eval.
        let sandbox = self.sandbox_factory.create_with_image(Some(image)).await?;

        let command = self.build_pi_command(&prompt, model, thinking_level);
        let prompt_arg = command.last().map(|s| s.as_str());
        let command_refs: Vec<&str> = command[..command.len().saturating_sub(1)]
            .iter()
            .map(|s| s.as_str())
            .collect();

        let processor = Arc::clone(&self.message_processor);
        let cancellation = recover_poisoned(self.cancellation_token.lock()).clone();
        let host_dir = work_dir.to_string_lossy().to_string();
        let result = sandbox
            .run_with_callback(
                SandboxCommand {
                    container_image: None,
                    work_dir: Some(crate::sweb_runner::CONTAINER_WORK_DIR),
                    command: &command_refs,
                    prompt: prompt_arg,
                    timeout_seconds: None,
                    memory_limit: None,
                    volume_host_dir: Some(&host_dir),
                    // Marks the agent phase: local docker injects pi from the agent image into
                    // the task image on this flag, and the .pi volume is mounted.
                    enable_pi_volume: true,
                    cancellation: cancellation.clone(),
                },
                Some(std::sync::Arc::new(move |line| {
                    let proc = recover_poisoned(processor.lock());
                    proc.process(line);
                })),
            )
            .await?;

        // Capture end time right after pi finishes; trace collection and eval are verification.
        let end_dt = chrono::Utc::now();
        let duration_ms = start_time.elapsed().as_millis() as u64;
        let pi_success = result.completed && result.exit_code == 0;
        if !pi_success {
            error!(
                "Pi agent SWE-bench instance {instance_id} FAILED: exit code {} completed {}",
                result.exit_code, result.completed
            );
        }

        if cancellation.as_ref().is_some_and(|t| t.is_cancelled()) {
            // Cancelled: skip trace export and eval — the executor marks the session
            // CANCELLED regardless, and a cancelled run should not burn an eval timeout.
            let mut builder = AgentResult::builder()
                .category(benchmark_types::Category::Sweb)
                .exercise_name(instance_id.to_string())
                .language(crate::sweb_runner::SWEB_LANGUAGE.to_string())
                .success(false)
                .exit_code(result.exit_code)
                .output(result.output.clone())
                .duration_ms(duration_ms)
                .start_time(start_dt.to_rfc3339())
                .end_time(end_dt.to_rfc3339())
                .error_message(Some("cancelled".to_string()));
            if !result.container_id.is_empty() {
                builder = builder.container_id(result.container_id.clone());
            }
            return Ok(PhasedOutcome::Complete(builder.build()));
        }

        Ok(PhasedOutcome::Pending(Arc::new(PiSwebVerification {
            sandbox,
            work_dir: work_dir.to_path_buf(),
            instance_id: instance_id.to_string(),
            model: model.to_string(),
            eval_timeout_secs,
            results_dir: results_dir.to_path_buf(),
            start_dt,
            end_dt,
            duration_ms,
            agent_completed: result.completed,
            agent_exit_code: result.exit_code,
            agent_container_id: result.container_id,
            cancellation,
        })))
    }

    fn get_name(&self) -> &str {
        "pi"
    }
}

impl PiAgent {
    /// Creates a prompt for AI agents to solve the exercise.
    /// Shared by all agent implementations.
    fn create_exercise_prompt(
        exercise: &Exercise,
        temp_work_dir: &Path,
    ) -> Result<String, AgentError> {
        let mut prompt = String::new();

        let instructions_path = temp_work_dir.join(".docs").join("instructions.md");
        if instructions_path.exists() {
            prompt.push_str(&fs::read_to_string(&instructions_path)?);
        } else {
            prompt.push_str("Please solve the following programming exercise.\n\n");
            prompt.push_str(&format!("Exercise: {}\n", exercise.name));
            prompt.push_str(&format!("Language: {}\n\n", exercise.language));
            prompt.push_str("IMPORTANT RULES:\n");
            prompt.push_str("1. Implement the solution in the source files only, do not touch the test files.\n");
            prompt.push_str("2. Run the tests to verify your solution\n\n");
            prompt.push_str(
                "3. The tests are validated to be correct, never assume the test to be wrong!\n\n",
            );
            prompt.push_str(
                "4. Do not run tests in the background, run them synchronously in the foreground.\n",
            );
            prompt.push_str(
                "5. When you have validated the test cases execute correctly, the original test sources will be copied back into the workspace to make sure you did not tamper with them!",
            );
        }

        // Add test file location. The agent runs inside a Docker container where
        // the materialized exercise is mounted at /workspace.
        if let Some(ref test_file) = exercise.test_file {
            prompt.push_str(&format!("Test file location: /workspace/{}\n", test_file));
        }

        prompt.push_str("\nImplement the solution directly, do not ask me to review.\n");

        // Add language-specific instructions
        match exercise.language.as_str() {
            "java" => {
                prompt.push_str(
                    "\nDo not stop working until you have executed the test suite (./gradlew test --no-daemon) and you have validated that the tests succeed!\n",
                );
            }
            "javascript" => {
                prompt.push_str("\nRun tests with: npm install && npm run test\n");
                prompt.push_str("This exercise uses Jest as the test framework.\n");
            }
            "python" => {
                prompt.push_str("\nUse uv to create a virtual environment and run tests:\n");
                prompt.push_str("1. Create venv: uv venv (or use existing .venv)\n");
                prompt.push_str("2. Activate: . .venv/bin/activate\n");
                prompt.push_str("3. Install pytest: uv pip install pytest\n");
                prompt.push_str("4. Run tests: pytest\n");
            }
            "rust" => {
                prompt.push_str("\nRun tests with: cargo test\n");
                prompt.push_str("Use cargo test to validate all tests succeed.\n");
            }
            "cpp" => {
                prompt.push_str("\nBuild with: mkdir -p build && cd build && cmake -DEXERCISM_RUN_ALL_TESTS=1 -G \"Unix Makefiles\" .. && make\n");
                prompt.push_str("Run tests with: ./build/tests or the test executable in the build directory.\n");
            }
            "go" => {
                prompt.push_str("\nRun tests with: go test\n");
            }
            _ => {}
        }

        // Append agent execution instructions (from prompt.md resource)
        let prompt_instructions = include_str!("../../../../benchmark-web/resources/prompt.md");
        prompt.push_str(prompt_instructions);

        Ok(prompt)
    }
}

#[cfg(test)]
mod provider_routing_tests {
    use super::PiAgent;

    #[test]
    fn detects_claude_family_models_case_insensitively() {
        assert!(PiAgent::is_anthropic_model("claude-sonnet-5"));
        assert!(PiAgent::is_anthropic_model("Claude-Opus-4-5"));
        assert!(PiAgent::is_anthropic_model("claude-3-5-haiku-20241022"));
        assert!(PiAgent::is_anthropic_model("SONNET"));
        assert!(PiAgent::is_anthropic_model("my-opus-mirror"));
        assert!(PiAgent::is_anthropic_model("haiku-mini"));
    }

    #[test]
    fn does_not_flag_non_anthropic_models() {
        assert!(!PiAgent::is_anthropic_model("gpt-4o"));
        assert!(!PiAgent::is_anthropic_model("qwen2.5-coder:7b"));
        assert!(!PiAgent::is_anthropic_model("llama3.1:8b"));
    }

    #[test]
    fn provider_key_matches_model_family() {
        assert_eq!(
            PiAgent::provider_key_for_model("claude-sonnet-5"),
            "anthropic"
        );
        assert_eq!(PiAgent::provider_key_for_model("gpt-4o"), "openai");
    }
}

#[cfg(test)]
mod models_json_tests {
    use super::*;
    use crate::docker::{DockerClient, DockerConfig};
    use std::collections::HashMap;

    fn test_client() -> DockerClient {
        let mut env = HashMap::new();
        env.insert(
            "ANTHROPIC_BASE_URL".to_string(),
            "http://host.docker.internal:8080".to_string(),
        );
        env.insert(
            "OPENAI_BASE_URL".to_string(),
            "http://host.docker.internal:8080/v1".to_string(),
        );
        env.insert("OPENAI_API_KEY".to_string(), "api-key".to_string());
        DockerClient::new(DockerConfig {
            image: "ghcr.io/dylanschell/llm-benchmark-runner:latest".to_string(),
            memory: "2g".to_string(),
            timeout: 3600,
            pull_timeout: 1800,
            work_dir: "/workspace".to_string(),
            environment: env,
            per_command_timeout: 120,
            dependency_mirror: None,
            agent_image: None,
            httpbin: None,
        })
    }

    fn temp_work_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pi-models-json-test-{}-{}",
            tag,
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn read_models_json(dir: &Path) -> serde_json::Value {
        let path = dir.join(".pi").join("agent").join("models.json");
        let content = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed to read {:?}: {}", path, e));
        serde_json::from_str(&content).unwrap()
    }

    fn model_obj(models_json: &serde_json::Value) -> serde_json::Value {
        models_json["providers"]["openai"]["models"][0].clone()
    }

    #[tokio::test]
    async fn ds4_flash_with_xhigh_emits_reasoning_config() {
        benchmark_types::reasoning::ReasoningRegistry::register_defaults();
        let agent = PiAgent::new(test_client());
        let dir = temp_work_dir("ds4-xhigh");

        agent
            .create_models_json(&dir, "ds4-flash", Some("xhigh"))
            .await
            .unwrap();
        let model = model_obj(&read_models_json(&dir));
        let _ = std::fs::remove_dir_all(&dir);

        // pi's hard gate: without `reasoning: true` it clamps any level to "off"
        assert_eq!(model["reasoning"], serde_json::json!(true));
        // thinkingFormat must live under compat — pi reads model.compat.thinkingFormat
        assert_eq!(
            model["compat"]["thinkingFormat"],
            serde_json::json!("openai")
        );
        assert!(
            model.get("thinkingFormat").is_none(),
            "top-level thinkingFormat is ignored by pi"
        );
        // ds4-specific level map at model level
        assert_eq!(model["thinkingLevelMap"]["off"], serde_json::json!("none"));
        assert_eq!(model["thinkingLevelMap"]["xhigh"], serde_json::json!("max"));
    }

    #[tokio::test]
    async fn ds4_flash_with_off_maps_to_none() {
        benchmark_types::reasoning::ReasoningRegistry::register_defaults();
        let agent = PiAgent::new(test_client());
        let dir = temp_work_dir("ds4-off");

        agent
            .create_models_json(&dir, "ds4-flash", Some("off"))
            .await
            .unwrap();
        let model = model_obj(&read_models_json(&dir));
        let _ = std::fs::remove_dir_all(&dir);

        // reasoning must stay enabled so pi explicitly sends reasoning_effort "none"
        // (ds4-server defaults to thinking ON — absence of the param means HIGH)
        assert_eq!(model["reasoning"], serde_json::json!(true));
        assert_eq!(model["thinkingLevelMap"]["off"], serde_json::json!("none"));
    }

    #[tokio::test]
    async fn glm53_flash_medium_maps_to_high_reasoning_effort() {
        benchmark_types::reasoning::ReasoningRegistry::register_defaults();
        let agent = PiAgent::new(test_client());
        let dir = temp_work_dir("glm53-medium");

        agent
            .create_models_json(&dir, "glm53-flash", Some("medium"))
            .await
            .unwrap();
        let model = model_obj(&read_models_json(&dir));
        let _ = std::fs::remove_dir_all(&dir);

        // pi's hard gate: without `reasoning: true` it clamps any level to "off"
        assert_eq!(model["reasoning"], serde_json::json!(true));
        // thinkingFormat must live under compat — pi reads model.compat.thinkingFormat
        assert_eq!(
            model["compat"]["thinkingFormat"],
            serde_json::json!("openai")
        );
        assert!(
            model.get("thinkingFormat").is_none(),
            "top-level thinkingFormat is ignored by pi"
        );
        // GLM only supports low/high/max; pi's "medium" must map to GLM "high"
        // (not "max"), otherwise GLM silently falls back to its max default.
        assert_eq!(
            model["thinkingLevelMap"]["medium"],
            serde_json::json!("high")
        );
        assert_eq!(model["thinkingLevelMap"]["low"], serde_json::json!("low"));
        assert_eq!(model["thinkingLevelMap"]["high"], serde_json::json!("max"));
    }

    #[tokio::test]
    async fn max_tokens_clears_pi_default_output_cap() {
        let agent = PiAgent::new(test_client());
        let dir = temp_work_dir("max-tokens");

        agent
            .create_models_json(&dir, "splash-qwen4-35b", None)
            .await
            .unwrap();
        let model = model_obj(&read_models_json(&dir));
        let _ = std::fs::remove_dir_all(&dir);

        // pi defaults maxTokens to 16384; reasoning models can spend the whole
        // budget thinking and stop with finish_reason "length" before answering.
        assert_eq!(model["maxTokens"], serde_json::json!(65_536u64));
        assert_eq!(model["contextWindow"], serde_json::json!(262_144u64));
    }

    #[tokio::test]
    async fn no_thinking_level_preserves_plain_model() {
        let agent = PiAgent::new(test_client());
        let dir = temp_work_dir("no-level");

        agent
            .create_models_json(&dir, "ds4-flash", None)
            .await
            .unwrap();
        let model = model_obj(&read_models_json(&dir));
        let _ = std::fs::remove_dir_all(&dir);

        assert!(model.get("reasoning").is_none());
        assert!(model.get("compat").is_none());
    }

    #[test]
    fn endpoint_caps_shape_the_reasoning_config() {
        // splash-qwen4-35b's declared levels; the registry has no entry for it, so
        // without endpoint metadata the run would get the empty Custom fallback and
        // "off" would reach the API as nothing at all.
        let caps = ModelCaps {
            reasoning: true,
            reasoning_effort_levels: vec![
                "none".to_string(),
                "low".to_string(),
                "high".to_string(),
                "xhigh".to_string(),
            ],
        };
        let config =
            PiAgent::reasoning_config_from_caps(Some(caps), "splash-qwen4-35b", ThinkingLevel::Off)
                .expect("derived config");
        let map = config.thinking_level_map.expect("level map");
        assert_eq!(map.off, Some(serde_json::json!("none")));
        // The declared list has no "medium": pi's medium must map upward, not drop.
        assert_eq!(map.medium, Some(serde_json::json!("high")));
        assert_eq!(
            config.compat.expect("compat").supports_reasoning_effort,
            Some(true)
        );
    }

    #[test]
    fn declared_no_reasoning_yields_no_config() {
        let caps = ModelCaps {
            reasoning: false,
            reasoning_effort_levels: vec![],
        };
        assert!(
            PiAgent::reasoning_config_from_caps(Some(caps), "m", ThinkingLevel::High).is_none(),
            "a model that declares no reasoning must not get reasoning parameters"
        );
    }

    #[test]
    fn missing_or_unusable_caps_fall_back_to_the_registry() {
        benchmark_types::reasoning::ReasoningRegistry::register_defaults();
        // No metadata at all: the registry decides (ds4-flash has a built-in entry).
        let config = PiAgent::reasoning_config_from_caps(None, "ds4-flash", ThinkingLevel::Off)
            .expect("registry config");
        assert_eq!(
            config.thinking_level_map.expect("level map").off,
            Some(serde_json::json!("none"))
        );
        // Metadata present but levels unusable: same fallback.
        let caps = ModelCaps {
            reasoning: true,
            reasoning_effort_levels: vec![],
        };
        let config =
            PiAgent::reasoning_config_from_caps(Some(caps), "ds4-flash", ThinkingLevel::Off)
                .expect("registry config");
        assert_eq!(
            config.thinking_level_map.expect("level map").off,
            Some(serde_json::json!("none"))
        );
    }
}

#[cfg(test)]
mod phased_sweb_tests {
    use super::*;
    use crate::docker::ProcessResult;
    use crate::test_support::{
        ok_result, sweb_resolved_eval_log, sweb_tests_json, FakeSwebSource, ScriptedSandbox,
        ScriptedSandboxFactory,
    };
    use benchmark_types::agent::PhasedOutcome;
    use benchmark_types::cancellation::CancellationToken;

    const INSTANCE: &str = "psf__requests-3362";

    /// Sandbox script: the pi run succeeds; `eval.sh` emits a log that grades
    /// RESOLVED (F2P + P2P passed, end sentinel present).
    fn scripted_sandbox() -> Arc<ScriptedSandbox> {
        Arc::new(ScriptedSandbox::new(vec![
            ("--mode json", ok_result("agent finished")),
            (
                "eval.sh",
                ProcessResult {
                    exit_code: 0,
                    output: sweb_resolved_eval_log(),
                    completed: true,
                    container_id: "eval-container".to_string(),
                },
            ),
        ]))
    }

    fn materialized_work_dir() -> (tempfile::TempDir, tempfile::TempDir) {
        let work_dir = tempfile::tempdir().unwrap();
        let source = FakeSwebSource::with_instance(INSTANCE, sweb_tests_json());
        crate::sweb_runner::materialize_instance(&source, INSTANCE, work_dir.path()).unwrap();
        (work_dir, tempfile::tempdir().unwrap())
    }

    /// Phase A returns `Pending` with a complete handle; phase B exports the
    /// trace, runs eval, grades and builds the result — and the handle's Drop
    /// removes the work dir.
    #[tokio::test]
    async fn phase_a_returns_pending_and_phase_b_grades() {
        let sandbox = scripted_sandbox();
        let factory = Arc::new(ScriptedSandboxFactory::new(Arc::clone(&sandbox)));
        let agent = PiAgent::with_sandbox_factory(factory);
        let token = CancellationToken::new();
        agent.set_cancellation_token(Some(token));

        let (work_dir, results_dir) = materialized_work_dir();
        let outcome = agent
            .run_phased_sweb(
                INSTANCE,
                work_dir.path(),
                "task-image",
                "test-model",
                None,
                results_dir.path(),
                60,
            )
            .await
            .expect("phase A must succeed");

        let handle = match outcome {
            PhasedOutcome::Pending(handle) => handle,
            PhasedOutcome::Complete(result) => {
                panic!("expected Pending, got Complete: {result:?}")
            }
        };

        let result = agent.finish_verification(handle).await.unwrap();

        assert!(
            result.success,
            "resolved eval must grade success: {:?}",
            result.error_message
        );
        assert_eq!(result.exit_code, 0);
        assert!(
            result.output.starts_with("RESOLVED"),
            "got: {}",
            result.output
        );
        assert!(result.error_message.is_none());
        assert_eq!(result.category, benchmark_types::Category::Sweb);
        assert_eq!(result.exercise_name, INSTANCE);
        assert_eq!(result.language, "python");
        assert_eq!(result.container_id, "eval-container");
        // Phase B measures the grading phase; phase A leaves it None.
        assert!(result.grading_duration_ms.is_some());
        // The agent phase ran and the eval ran, each with the token captured
        // at phase A (the handle carries it — the agent's field is not read).
        let commands = sandbox.commands();
        assert!(commands.iter().any(|c| c.contains("--mode json")));
        assert!(commands.iter().any(|c| c.contains("eval.sh")));
        assert!(sandbox.saw_token());
        // The handle (dropped inside finish_verification) removed the work dir.
        assert!(
            !work_dir.path().exists(),
            "handle Drop must remove work dir"
        );
    }

    /// A token fired between phase A and phase B reaches phase B's eval run:
    /// the scripted sandbox sees the fired token and reports the killed run,
    /// so the result is a grading failure — not a hang and not a false pass.
    #[tokio::test]
    async fn cancelled_token_kills_phase_b_eval() {
        let sandbox = scripted_sandbox();
        let factory = Arc::new(ScriptedSandboxFactory::new(Arc::clone(&sandbox)));
        let agent = PiAgent::with_sandbox_factory(factory);
        let token = CancellationToken::new();
        agent.set_cancellation_token(Some(token.clone()));

        let (work_dir, results_dir) = materialized_work_dir();
        let outcome = agent
            .run_phased_sweb(
                INSTANCE,
                work_dir.path(),
                "task-image",
                "test-model",
                None,
                results_dir.path(),
                60,
            )
            .await
            .unwrap();
        let handle = match outcome {
            PhasedOutcome::Pending(handle) => handle,
            PhasedOutcome::Complete(result) => panic!("expected Pending, got {result:?}"),
        };

        // User cancels while grading is owed.
        token.cancel();
        let result = agent.finish_verification(handle).await.unwrap();

        assert!(
            !result.success,
            "a killed eval must not grade success: {:?}",
            result.error_message
        );
        assert!(
            sandbox.saw_cancelled_token(),
            "phase B must see the fired token"
        );
        assert!(result.error_message.is_some());
    }

    /// Cancelling during phase A skips grading entirely: phase A returns
    /// `Complete` with the cancelled result (no eval burns an timeout).
    #[tokio::test]
    async fn cancelled_during_phase_a_returns_complete() {
        let sandbox = scripted_sandbox();
        let factory = Arc::new(ScriptedSandboxFactory::new(Arc::clone(&sandbox)));
        let agent = PiAgent::with_sandbox_factory(factory);
        let token = CancellationToken::new();
        token.cancel();
        agent.set_cancellation_token(Some(token));

        let (work_dir, results_dir) = materialized_work_dir();
        let outcome = agent
            .run_phased_sweb(
                INSTANCE,
                work_dir.path(),
                "task-image",
                "test-model",
                None,
                results_dir.path(),
                60,
            )
            .await
            .unwrap();

        match outcome {
            PhasedOutcome::Complete(result) => {
                assert!(!result.success);
                assert_eq!(result.error_message.as_deref(), Some("cancelled"));
            }
            PhasedOutcome::Pending(_) => panic!("cancelled phase A must not return Pending"),
        }
        // No eval ran: the only command is the (killed) agent run.
        let commands = sandbox.commands();
        assert!(!commands.iter().any(|c| c.contains("eval.sh")));
    }
}
