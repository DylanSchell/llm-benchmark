use crate::docker::DockerClient;
use crate::sandbox::{DockerSandboxFactory, Sandbox, SandboxCommand, SandboxFactory};
use benchmark_types::agent::{Agent, AgentError, AgentResult};
use benchmark_types::cancellation::CancellationToken;
use benchmark_types::exercise::Exercise;
use benchmark_types::util::recover_poisoned;
use benchmark_types::ExerciseSource;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::time::Instant;
use tracing::{debug, error, info, warn};

/// Live output sink: receives container output chunks as they arrive.
type OutputConsumer = Box<dyn Fn(&str) + Send + Sync>;

/// Reference agent that copies reference implementation and runs tests.
pub struct ReferenceAgent {
    sandbox_factory: Arc<dyn SandboxFactory>,
    /// Optional callback for live output streaming.
    output_consumer: Arc<Mutex<Option<OutputConsumer>>>,
    /// Session cancellation signal — aborts in-flight Docker runs when fired.
    cancellation_token: Mutex<Option<CancellationToken>>,
}

impl ReferenceAgent {
    /// Create a local (`docker run`) reference agent. Kept as the convenience constructor the
    /// CLI and tests use; cluster callers use [`Self::with_sandbox_factory`].
    pub fn new(docker_client: DockerClient) -> Self {
        Self::with_sandbox_factory(Arc::new(DockerSandboxFactory::new(docker_client)))
    }

    /// Create a reference agent over any sandbox factory (local docker or cluster pod).
    pub fn with_sandbox_factory(sandbox_factory: Arc<dyn SandboxFactory>) -> Self {
        Self {
            sandbox_factory,
            output_consumer: Arc::new(Mutex::new(None)),
            cancellation_token: Mutex::new(None),
        }
    }

    /// Sets an output consumer to receive live output during exercise execution.
    /// This is used by the web UI to stream output in real-time via SSE.
    pub fn set_output_consumer<F>(&self, consumer: F)
    where
        F: Fn(&str) + Send + Sync + 'static,
    {
        let mut guard = recover_poisoned(self.output_consumer.lock());
        *guard = Some(Box::new(consumer));
    }

    /// Emits output through the consumer if set.
    fn emit_output(&self, message: &str) {
        if let Ok(guard) = self.output_consumer.lock() {
            if let Some(ref consumer) = *guard {
                consumer(message);
            }
        }
    }

    /// Patches test files for the exercise (language-specific modifications).
    /// Removes skip annotations so all tests run.
    pub fn patch_tests(&self, exercise: &Exercise, temp_work_dir: &Path) -> Result<(), AgentError> {
        crate::agent::test_patches::run_patch_tests(exercise, temp_work_dir)
    }

    /// Creates a temporary working directory for the exercise.
    /// Runs the reference agent (copies reference implementation).
    fn run_reference_impl(
        source: &dyn ExerciseSource,
        exercise: &Exercise,
        temp_dir: &Path,
    ) -> Result<AgentResult, AgentError> {
        let start_time = Instant::now();

        if !exercise.example_files.is_empty() {
            Self::copy_reference_impl(source, exercise, temp_dir);
        } else if let Some(ref ref_dir) = exercise.reference_dir {
            // Fallback: read the reference directory (for languages whose
            // metadata might not have files.example, like older Go exercises)
            Self::copy_legacy_reference(source, exercise, temp_dir, ref_dir);
        } else {
            warn!("No reference implementation found for: {}", exercise.name);
        }

        let duration_ms = start_time.elapsed().as_millis() as u64;

        Ok(AgentResult::builder()
            .exercise_name(exercise.name.clone())
            .language(exercise.language.clone())
            .success(true)
            .exit_code(0)
            .output(String::new())
            .duration_ms(duration_ms)
            .start_time(chrono::Utc::now().to_rfc3339())
            .end_time(chrono::Utc::now().to_rfc3339())
            .build())
    }

    /// Copies reference implementation files into the temp directory.
    fn copy_reference_impl(source: &dyn ExerciseSource, exercise: &Exercise, temp_dir: &Path) {
        // Use metadata from config.json (matching Java's LanguageHandler.copyReference):
        // files.example are the reference implementation paths, relative to the
        // exercise root.
        //
        // For Java: all .java files in src/main/java/ are compiled together, so we copy
        //   examples by their original filename into src/main/java/.
        // For JS/Python/Rust/C++/Go: the reference file must overwrite the stub file, so we
        //   match examples to solution files by filename (or by extension as fallback).

        if exercise.example_files.is_empty() {
            warn!("No example files in metadata for: {}", exercise.name);
            return;
        }

        if exercise.language == "java" {
            // Java: copy examples by filename into src/main/java/
            let target_dir = temp_dir.join("src").join("main").join("java");
            let _ = fs::create_dir_all(&target_dir);
            for relative in &exercise.example_files {
                let Some(bytes) = source.read(&exercise.language, &exercise.name, relative) else {
                    continue;
                };
                let file_name = Path::new(relative).file_name().unwrap();
                let _ = fs::write(target_dir.join(file_name), bytes);
                info!("Copied reference: {:?}", file_name);
            }
            return;
        }

        // JS/Python/Rust/C++/Go: match examples to solution files. Solution paths
        // from metadata already include directory prefixes (e.g. "src/lib.rs").
        let target_dir = match exercise.language.as_str() {
            "cpp" => temp_dir.join(&exercise.name),
            _ => temp_dir.to_path_buf(),
        };
        let _ = fs::create_dir_all(&target_dir);

        let mut used_solutions: std::collections::HashSet<String> =
            std::collections::HashSet::new();

        for relative in &exercise.example_files {
            let Some(bytes) = source.read(&exercise.language, &exercise.name, relative) else {
                continue;
            };

            let example_name = Path::new(relative).file_name().unwrap();
            let example_ext = Path::new(relative)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("");

            // Find matching solution: prefer exact filename, fall back to extension
            let matching = exercise
                .solution_files
                .iter()
                .filter(|s| !used_solutions.contains(*s))
                .find(|s| Path::new(s).file_name() == Some(example_name))
                .or_else(|| {
                    exercise
                        .solution_files
                        .iter()
                        .filter(|s| !used_solutions.contains(*s))
                        .find(|s| {
                            Path::new(s).extension().and_then(|e| e.to_str()) == Some(example_ext)
                        })
                });

            let dest_rel = match matching {
                Some(solution) => {
                    used_solutions.insert(solution.clone());
                    solution.clone()
                }
                None => example_name.to_string_lossy().to_string(),
            };

            let dest_path = target_dir.join(&dest_rel);
            if let Some(parent) = dest_path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::write(&dest_path, bytes);
            info!("Copied reference: {:?} -> {:?}", example_name, dest_path);
        }
    }

    /// Legacy fallback: reads reference files from a `.meta` reference directory.
    /// Used when metadata (config.json) is unavailable.
    fn copy_legacy_reference(
        source: &dyn ExerciseSource,
        exercise: &Exercise,
        temp_dir: &Path,
        ref_dir: &str,
    ) {
        let prefix = format!("{ref_dir}/");
        let entries: Vec<String> = source
            .list_files(&exercise.language, &exercise.name)
            .into_iter()
            .filter(|f| f.starts_with(&prefix))
            .collect();
        if entries.is_empty() {
            warn!("Reference directory not found for: {}", exercise.name);
            return;
        }

        match exercise.language.as_str() {
            "java" => {
                let main_src_dir = temp_dir.join("src/main/java");
                let _ = fs::create_dir_all(&main_src_dir);
                info!("Copying reference implementation to {:?}", main_src_dir);
                for relative in entries.iter().filter(|f| f.ends_with(".java")) {
                    let Some(bytes) = source.read(&exercise.language, &exercise.name, relative)
                    else {
                        continue;
                    };
                    let file_name = Path::new(relative).file_name().unwrap();
                    let _ = fs::write(main_src_dir.join(file_name), bytes);
                    info!("Copied reference file: {:?}", file_name);
                }
            }
            "go" => {
                for relative in entries.iter().filter(|f| f.ends_with(".go")) {
                    let Some(bytes) = source.read(&exercise.language, &exercise.name, relative)
                    else {
                        continue;
                    };
                    let file_name = Path::new(relative).file_name().unwrap();
                    let _ = fs::write(temp_dir.join(file_name), bytes);
                    info!("Copied reference file: {:?}", file_name);
                }
            }
            _ => {
                warn!(
                    "Legacy reference copy not implemented for: {}",
                    exercise.language
                );
            }
        }
    }

    /// Prepares the workspace for a language by running setup commands.
    /// This should be called once before running tests to avoid repeating setup.
    pub async fn prepare_workspace(
        &self,
        exercise: &Exercise,
        temp_work_dir: &Path,
    ) -> Result<(), AgentError> {
        let sandbox = self.sandbox_factory.create().await?;
        self.prepare_workspace_with_sandbox(&sandbox, exercise, temp_work_dir)
            .await
    }

    /// Prepare the workspace in an already-created sandbox.
    ///
    /// The per-exercise sandbox is passed in rather than created here so a cluster run keeps
    /// every command of one exercise in the same pod.
    pub async fn prepare_workspace_with_sandbox(
        &self,
        sandbox: &Arc<dyn Sandbox>,
        exercise: &Exercise,
        temp_work_dir: &Path,
    ) -> Result<(), AgentError> {
        let prepare_command = Self::get_prepare_command(exercise, temp_work_dir);
        if prepare_command.is_empty() {
            debug!("No workspace preparation needed for {}", exercise.language);
            return Ok(());
        }

        info!(
            "Preparing workspace for {} exercise: {:?}",
            exercise.language, prepare_command
        );
        self.emit_output(&format!(
            "Preparing workspace for {}...\n",
            exercise.language
        ));

        let cancellation = recover_poisoned(self.cancellation_token.lock()).clone();
        let host_dir = temp_work_dir.to_string_lossy().to_string();
        let command_refs: Vec<&str> = prepare_command.iter().map(|s| s.as_str()).collect();
        let result = sandbox
            .run(SandboxCommand {
                container_image: None,
                work_dir: Some("/workspace"),
                command: &command_refs,
                prompt: None,
                timeout_seconds: None,
                memory_limit: None,
                volume_host_dir: Some(&host_dir),
                enable_pi_volume: false,
                cancellation,
            })
            .await?;

        if !result.completed || result.exit_code != 0 {
            let err_msg = format!(
                "Workspace preparation failed for {}: {}",
                exercise.language,
                crate::safe_truncate(&result.output, 500)
            );
            error!("{}", err_msg);
            self.emit_output(&format!("{}\n", err_msg));
            return Err(err_msg.into());
        }

        info!("Workspace prepared successfully for {}", exercise.language);
        self.emit_output(&format!("Workspace prepared for {}\n", exercise.language));
        Ok(())
    }

    /// Gets the workspace preparation command for a language.
    /// Checks the temp_work_dir (not the original source path) since the
    /// preparation command runs inside the Docker container against the
    /// temp directory's contents.
    fn get_prepare_command(exercise: &Exercise, temp_work_dir: &Path) -> Vec<String> {
        match exercise.language.as_str() {
            "javascript" | "typescript" => {
                if temp_work_dir.join("package.json").exists() {
                    vec!["npm".to_string(), "install".to_string()]
                } else {
                    vec![]
                }
            }
            "python" => {
                // Match Java PythonHandler: always create venv if needed
                // Python Exercism exercises don't have pyproject.toml or setup.py
                vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    "if [ ! -d \".venv\" ]; then uv venv; fi".to_string(),
                ]
            }
            "java" => {
                // Gradle wrapper is already set up, but we may need to download dependencies.
                // Use --no-daemon to prevent daemon processes from persisting after the build.
                if temp_work_dir.join("build.gradle").exists() {
                    vec![
                        "./gradlew".to_string(),
                        "dependencies".to_string(),
                        "--no-daemon".to_string(),
                        "--quiet".to_string(),
                    ]
                } else if temp_work_dir.join("pom.xml").exists() {
                    vec![
                        "mvn".to_string(),
                        "dependency:resolve".to_string(),
                        "-q".to_string(),
                    ]
                } else {
                    vec![]
                }
            }
            "rust" => {
                // Cargo will download dependencies on build/test
                vec![]
            }
            "go" => {
                if temp_work_dir.join("go.mod").exists() {
                    vec!["go".to_string(), "mod".to_string(), "download".to_string()]
                } else {
                    vec![]
                }
            }
            "cpp" => {
                // C++ doesn't typically need workspace preparation
                vec![]
            }
            _ => vec![],
        }
    }

    /// Copies fresh test files from the exercise source to the temp directory.
    /// Uses metadata test paths from config.json (matching Java's LanguageHandler.copyTests).
    pub fn copy_fresh_tests(
        &self,
        source: &dyn ExerciseSource,
        exercise: &Exercise,
        dest_dir: &Path,
    ) -> Result<(), AgentError> {
        // Use metadata test paths when available (config.json → files.test)
        if !exercise.test_files.is_empty() {
            info!(
                "Copying {} fresh test files from metadata",
                exercise.test_files.len()
            );
            for relative in &exercise.test_files {
                let Some(bytes) = source.read(&exercise.language, &exercise.name, relative) else {
                    warn!("Test file not found: {}", relative);
                    continue;
                };
                let dest = dest_dir.join(relative);
                if let Some(parent) = dest.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                fs::write(&dest, bytes)?;
                info!("Copied fresh test: {}", relative);
            }
            return Ok(());
        }

        // Fallback for exercises without metadata: copy src/test/java for Java.
        match exercise.language.as_str() {
            "java" => {
                let prefix = "src/test/java/";
                for relative in source
                    .list_files(&exercise.language, &exercise.name)
                    .into_iter()
                    .filter(|f| f.starts_with(prefix))
                {
                    let Some(bytes) = source.read(&exercise.language, &exercise.name, &relative)
                    else {
                        continue;
                    };
                    let dest = dest_dir.join(&relative);
                    if let Some(parent) = dest.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    fs::write(&dest, bytes)?;
                }
            }
            _ => {
                info!(
                    "copy_fresh_tests: using metadata-based paths for {}",
                    exercise.language
                );
            }
        }

        Ok(())
    }

    /// Runs tests inside a Docker container.
    pub async fn run_tests_in_docker(
        &self,
        exercise: &Exercise,
        temp_work_dir: &Path,
    ) -> Result<AgentResult, AgentError> {
        let sandbox = self.sandbox_factory.create().await?;
        self.run_tests_with_sandbox(&sandbox, exercise, temp_work_dir)
            .await
    }

    /// Run the exercise's test command in an already-created sandbox.
    pub async fn run_tests_with_sandbox(
        &self,
        sandbox: &Arc<dyn Sandbox>,
        exercise: &Exercise,
        temp_work_dir: &Path,
    ) -> Result<AgentResult, AgentError> {
        let start_time = Instant::now();

        // For C++, files are in a subdirectory named after the exercise
        let exercise_dir = if exercise.language == "cpp" {
            temp_work_dir.join(&exercise.name)
        } else {
            temp_work_dir.to_path_buf()
        };

        let command = Self::get_test_command(exercise, &exercise_dir);

        // Container work dir: C++ uses subdirectory, others use /workspace
        let container_work_dir = if exercise.language == "cpp" {
            format!("/workspace/{}", exercise.name)
        } else {
            "/workspace".to_string()
        };

        info!(
            "Running tests in Docker container at {} (mounted from: {:?})",
            container_work_dir, temp_work_dir
        );
        debug!("Command: {}", command.join(" "));

        let cancellation = recover_poisoned(self.cancellation_token.lock()).clone();
        let host_dir = temp_work_dir.to_string_lossy().to_string();
        let result = sandbox
            .run(SandboxCommand {
                container_image: None,
                work_dir: Some(&container_work_dir),
                command: &command,
                prompt: None,
                timeout_seconds: None,
                memory_limit: None,
                volume_host_dir: Some(&host_dir),
                enable_pi_volume: false,
                cancellation,
            })
            .await?;

        let duration_ms = start_time.elapsed().as_millis() as u64;
        let end_dt = chrono::Utc::now();

        // Extract all fields from result before using it
        let output = result.output.clone();
        let exit_code = result.exit_code;
        let container_id = result.container_id;
        let completed = result.completed;
        let success = completed
            && exit_code == 0
            && !Self::contains_test_failures(&output, &exercise.language);

        if success {
            info!(
                "Tests passed for exercise: {}. Duration: {}ms",
                exercise.name, duration_ms
            );
        } else {
            error!(
                "Tests failed for exercise: {}. Exit code: {}, Output: {}",
                exercise.name, exit_code, output
            );
        }

        let output_for_error = if success { None } else { Some(output.clone()) };

        Ok(AgentResult::builder()
            .exercise_name(exercise.name.clone())
            .language(exercise.language.clone())
            .success(success)
            .exit_code(exit_code)
            .output(output)
            .duration_ms(duration_ms)
            .start_time(chrono::Utc::now().to_rfc3339())
            .end_time(end_dt.to_rfc3339())
            .error_message(output_for_error)
            .container_id(container_id)
            .build())
    }

    /// Gets test command based on build system.
    fn get_test_command<'a>(exercise: &'a Exercise, work_dir: &Path) -> Vec<&'a str> {
        if work_dir.join("pom.xml").exists() {
            vec!["mvn", "test", "-q"]
        } else if work_dir.join("build.gradle").exists() {
            vec!["./gradlew", "test", "--no-daemon", "-q"]
        } else if work_dir.join("go.mod").exists() {
            vec!["go", "test"]
        } else if work_dir.join("package.json").exists() {
            vec!["npm", "run", "test"]
        } else if work_dir.join("CMakeLists.txt").exists() {
            vec![
                "sh",
                "-c",
                "mkdir -p build && cd build && cmake -DEXERCISM_RUN_ALL_TESTS=1 -G \"Unix Makefiles\" .. && make",
            ]
        } else if work_dir.join("Cargo.toml").exists() {
            vec!["cargo", "test"]
        } else if exercise.language == "python" {
            // Match Java PythonHandler: always use this command regardless of build files
            // Python Exercism exercises don't have pyproject.toml or setup.py
            vec![
                "sh",
                "-c",
                ". .venv/bin/activate && uv pip install -q pytest && pytest",
            ]
        } else if work_dir.join("Gemfile").exists() {
            vec!["bundle", "exec", "rake", "test"]
        } else if Self::has_extension(work_dir, "csproj") || Self::has_extension(work_dir, "sln") {
            vec!["dotnet", "test"]
        } else {
            error!(
                "Unable to determine test command for exercise {}",
                exercise.name
            );
            vec!["false"]
        }
    }

    fn has_extension(path: &Path, ext: &str) -> bool {
        if !path.is_dir() {
            return false;
        }
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                if let Some(file_ext) = entry.path().extension() {
                    if file_ext == ext {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Check if test output contains failure patterns.
    /// Checks if the test output contains failure indicators.
    /// This catches cases where the test command returns exit code 0 but tests actually failed.
    /// Note: For Rust, the exit code from cargo test is reliable, so this check is skipped.
    fn contains_test_failures(output: &str, language: &str) -> bool {
        if output.is_empty() {
            return false;
        }

        // For Rust, the exit code from cargo test is reliable
        if language == "rust" {
            return false;
        }

        let lower_output = output.to_lowercase();
        // Common failure patterns from Java test frameworks (Gradle/Maven)
        let patterns = [
            "BUILD FAILED",
            "BUILD FAILURE",
            "Tests FAILED",
            "Test FAILED",
            "FAILED",
            "FAILURE",
        ];

        patterns.iter().any(|p| lower_output.contains(p))
    }

    /// Cleanup temporary directory.
    pub fn get_name(&self) -> &str {
        "reference"
    }
}

#[async_trait::async_trait]
impl Agent for ReferenceAgent {
    fn set_cancellation_token(&self, token: Option<CancellationToken>) {
        *recover_poisoned(self.cancellation_token.lock()) = token;
    }

    async fn run_aoc(
        &self,
        day: &benchmark_types::aoc::AocDay,
        work_dir: &Path,
        _validator_url: &str,
        _model: &str,
        _thinking_level: Option<&str>,
        _results_dir: &Path,
    ) -> Result<AgentResult, AgentError> {
        // The reference agent is the ground truth: it solves the puzzle directly
        // (no model call) and writes the correct answers to the answer file. It is
        // the baseline / sanity check that the harness works end-to-end.
        let start = Instant::now();
        let (part1, part2) = benchmark_aoc2015::solve(&day.user, day.year, day.day);
        fs::write(
            work_dir.join(crate::aoc_runner::ANSWER_FILE),
            format!("{part1}\n{part2}\n"),
        )?;
        let duration_ms = start.elapsed().as_millis() as u64;
        info!(
            "Reference agent solved AoC day {}: part1={} part2={}",
            day.day, part1, part2
        );
        Ok(AgentResult::builder()
            .category(benchmark_types::Category::Aoc2015)
            .exercise_name(day.exercise_name())
            .language(day.language().to_string())
            .success(true)
            .exit_code(0)
            .duration_ms(duration_ms)
            .start_time(chrono::Utc::now().to_rfc3339())
            .end_time(chrono::Utc::now().to_rfc3339())
            .build())
    }

    async fn run_sweb(
        &self,
        instance_id: &str,
        work_dir: &Path,
        image: &str,
        _model: &str,
        _thinking_level: Option<&str>,
        _results_dir: &Path,
        eval_timeout_secs: u64,
    ) -> Result<AgentResult, AgentError> {
        // Reference baseline: apply the gold patch to the task image's repo, then run the
        // official eval.sh and grade it. This proves the provision -> eval -> grade loop
        // without waiting for a model.
        let start_time = Instant::now();
        let start_dt = chrono::Utc::now();
        info!("Running reference agent for SWE-bench instance: {instance_id} (image: {image})");

        let sandbox = self.sandbox_factory.create_with_image(Some(image)).await?;
        let cancellation = recover_poisoned(self.cancellation_token.lock()).clone();
        let host_dir = work_dir.to_string_lossy().to_string();

        // Apply gold.patch. eval.sh applies test.patch itself; only the baseline pre-applies
        // the gold patch.
        let patch_cmd = crate::sweb_runner::gold_patch_command();
        let patch = sandbox
            .run(SandboxCommand {
                container_image: None,
                work_dir: Some(crate::sweb_runner::CONTAINER_WORK_DIR),
                command: &patch_cmd,
                prompt: None,
                timeout_seconds: None,
                memory_limit: None,
                volume_host_dir: Some(&host_dir),
                enable_pi_volume: false,
                cancellation: cancellation.clone(),
            })
            .await?;

        // Agent phase ends once the patch is applied; eval + grade are verification.
        let end_dt = chrono::Utc::now();
        let duration_ms = start_time.elapsed().as_millis() as u64;

        if patch.exit_code != 0 {
            let err = format!(
                "gold.patch failed to apply (exit {}): {}",
                patch.exit_code,
                crate::safe_truncate(&patch.output, 400)
            );
            error!("SWE-bench instance {instance_id}: {err}");
            return Ok(AgentResult::builder()
                .category(benchmark_types::Category::Sweb)
                .exercise_name(instance_id.to_string())
                .language(crate::sweb_runner::SWEB_LANGUAGE.to_string())
                .success(false)
                .exit_code(patch.exit_code)
                .output(String::new())
                .duration_ms(duration_ms)
                .start_time(start_dt.to_rfc3339())
                .end_time(end_dt.to_rfc3339())
                .error_message(Some(err))
                .container_id(patch.container_id.clone())
                .build());
        }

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

        let success = outcome.success();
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
            .error_message(outcome.error_message());
        if let Some(ref id) = outcome.container_id {
            builder = builder.container_id(id.clone());
        }
        info!(
            "Reference SWE-bench instance {instance_id}: success={success} exit={} output={}",
            outcome.exit_code,
            outcome.output()
        );
        Ok(builder.build())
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

    #[tracing::instrument(skip(self, source), fields(exercise = %exercise.name, language = %exercise.language))]
    async fn run_exercise_with_timeout(
        &self,
        exercise: &Exercise,
        source: &dyn ExerciseSource,
        _model: &str,
        _thinking_level: Option<&str>,
        _results_dir: &Path,
        _timeout_override_secs: Option<u64>,
    ) -> Result<AgentResult, AgentError> {
        let start_time = Instant::now();
        let start_dt = chrono::Utc::now();
        info!("Running reference agent for exercise: {}", exercise.name);

        let temp_work_dir = super::exercise_files::create_temp_work_dir(exercise)?;
        info!("Created temporary work directory: {:?}", temp_work_dir);

        super::exercise_files::materialize_exercise(source, exercise, &temp_work_dir)?;

        // One sandbox per exercise: a cluster run must not reuse a pod between exercises.
        let sandbox = self.sandbox_factory.create().await?;

        // Prepare workspace (npm install, uv pip install, etc.)
        if let Err(e) = self
            .prepare_workspace_with_sandbox(&sandbox, exercise, &temp_work_dir)
            .await
        {
            warn!("Workspace preparation failed: {}", e);
            // Continue anyway - tests might still work
        }

        let agent_result = Self::run_reference_impl(source, exercise, &temp_work_dir)?;

        // Capture end time after the "agent" phase (copy reference solution).
        // The remaining steps (copy tests, patch, run tests, cleanup) are
        // verification and should not count toward agent execution time.
        let end_dt = chrono::Utc::now();
        let duration_ms = start_time.elapsed().as_millis() as u64;

        // Copy fresh tests (original test files) then patch them to enable all tests.
        // Order matters: copy first, then patch, so @Disabled / #[ignore] / xtest
        // annotations are removed from the freshly-copied test files.
        let _ = self.copy_fresh_tests(source, exercise, &temp_work_dir);
        let _ = self.patch_tests(exercise, &temp_work_dir);

        let test_result = self
            .run_tests_with_sandbox(&sandbox, exercise, &temp_work_dir)
            .await?;

        // Cleanup
        let _ = fs::remove_dir_all(&temp_work_dir);

        Ok(AgentResult::builder()
            .exercise_name(exercise.name.clone())
            .language(exercise.language.clone())
            .success(test_result.success)
            .exit_code(test_result.exit_code)
            .output(format!("{}\n{}", agent_result.output, test_result.output))
            .duration_ms(duration_ms)
            .start_time(start_dt.to_rfc3339())
            .end_time(end_dt.to_rfc3339())
            .error_message(if !agent_result.success {
                agent_result.error_message
            } else {
                test_result.error_message
            })
            .container_id(test_result.container_id)
            .build())
    }

    fn get_name(&self) -> &str {
        "reference"
    }
}
