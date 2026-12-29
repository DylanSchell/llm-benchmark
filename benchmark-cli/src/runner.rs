//! Core benchmark runner logic for CLI mode.
//!
//! Port of Java's `BenchmarkRunner` — orchestrates agent creation, exercise execution,
//! result persistence, and summary output.

use benchmark_core::agent::{ClaudeAgent, ClaudeMessageProcessor, PiAgent, ReferenceAgent};
use benchmark_core::docker::{DockerClient, DockerConfig};
use benchmark_core::exercise_runner::ExerciseRunner;
use benchmark_core::persistence::ResultPersister;
use benchmark_types::agent::{AgentKind, AgentResult};
use benchmark_types::config::Config;
use std::str::FromStr;
use std::sync::Arc;
use tracing::{error, info};

use crate::RunArgs;

/// Run the full benchmark workflow.
pub async fn run(cli: &RunArgs, config: &Config, model: &str, retry: bool) -> anyhow::Result<()> {
    // Validate agent name
    let agent_kind = match AgentKind::from_str(&cli.agent) {
        Ok(k) => k,
        Err(e) => {
            error!("{}", e);
            std::process::exit(1);
        }
    };

    // Reference agent ignores model — always use "reference" to avoid
    // mixing reference results into model-specific directories.
    let model = if agent_kind == AgentKind::Reference {
        "reference"
    } else {
        model
    };

    info!(
        "Starting benchmark: agent={}, model={}, language(s)={}",
        agent_kind, model, cli.language
    );

    // Check Docker availability
    let docker_config = DockerConfig::from(&config.docker);
    let docker_client = DockerClient::new(docker_config);

    if !docker_client.is_available().await {
        error!("Docker is not available. Please ensure Docker is running.");
        std::process::exit(1);
    }

    // Create exercise runner
    let config_arc = Arc::new(config.clone());
    let exercise_runner = ExerciseRunner::new(config_arc);

    let results_dir = config.output.results_dir.clone();

    // Run exercises
    let results = if let Some(exercise_name) = &cli.exercise {
        // Single exercise mode
        info!("Running single exercise: {}", exercise_name);

        let agent = create_agent(agent_kind, docker_client.clone(), cli.verbose, config)?;
        let result = exercise_runner
            .run_exercise(
                agent,
                &cli.language,
                exercise_name,
                model,
                None,
                &results_dir,
            )
            .await
            .map_err(|e| {
                anyhow::Error::msg(e).context(format!(
                    "exercise run failed: {}/{}",
                    cli.language, exercise_name
                ))
            })?;

        // Print result
        print_single_result(&result);

        // Save individual result
        let persister = ResultPersister::new();
        if let Err(e) = persister.save_result(&result, &agent_kind.to_string(), model, &results_dir)
        {
            tracing::error!("Failed to save result: {}", e);
        }

        vec![result]
    } else {
        // All exercises mode — supports comma-separated languages
        let languages: Vec<String> = cli
            .language
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();

        if languages.is_empty() {
            anyhow::bail!("No languages specified");
        }

        let mut all_results: Vec<AgentResult> = Vec::new();

        for language in &languages {
            info!("Running all exercises for language: {}", language);

            let agent = create_agent(agent_kind, docker_client.clone(), cli.verbose, config)?;

            // If retry mode, run_all_exercises won't skip already-completed exercises
            let results_for_lang = exercise_runner
                .run_all_exercises(
                    agent,
                    language,
                    &agent_kind.to_string(),
                    model.to_string(),
                    None,
                    results_dir.clone(),
                    retry,
                )
                .await;

            info!(
                "Completed {} exercises for language: {}",
                results_for_lang.len(),
                language
            );

            all_results.extend(results_for_lang);
        }

        // Print summary — the library renders it, this binary owns the terminal.
        let persister = ResultPersister::new();
        print!("{}", persister.format_summary(&all_results));

        // Save batch results — collect unique languages from results
        let languages_str: Vec<String> = all_results
            .iter()
            .map(|r| r.language.clone())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();

        if let Err(e) = persister.save_results(
            &all_results,
            &agent_kind.to_string(),
            model,
            &languages_str.join(","),
            &results_dir,
        ) {
            tracing::error!("Failed to save results: {}", e);
        }

        all_results
    };

    // Exit with appropriate code
    let failed_count = results.iter().filter(|r| !r.success).count();
    if failed_count > 0 {
        error!("{} exercise(s) failed", failed_count);
        std::process::exit(1);
    }

    info!("All exercises passed!");
    Ok(())
}

/// Create an agent instance based on the CLI agent kind.
fn create_agent(
    kind: AgentKind,
    docker_client: DockerClient,
    verbose: bool,
    config: &Config,
) -> anyhow::Result<Arc<dyn benchmark_types::agent::Agent + Send + Sync>> {
    let agent: Arc<dyn benchmark_types::agent::Agent + Send + Sync> = match kind {
        AgentKind::Reference => {
            let agent = ReferenceAgent::new(docker_client);
            if verbose {
                agent.set_output_consumer(|msg: &str| {
                    print!("{}", msg);
                });
            }
            Arc::new(agent)
        }
        AgentKind::Claude => {
            let processor = if verbose {
                ClaudeMessageProcessor::new(Some(Box::new(|msg: &str| {
                    print!("{}", msg);
                })))
            } else {
                ClaudeMessageProcessor::new(None)
            };
            let mut agent = ClaudeAgent::new(docker_client);
            agent.set_message_processor(processor);
            Arc::new(agent)
        }
        AgentKind::Pi => {
            let processor = if verbose {
                benchmark_core::agent::PiMessageProcessor::new(Some(Box::new(|msg: &str| {
                    print!("{}", msg);
                })))
            } else {
                benchmark_core::agent::PiMessageProcessor::new(None)
            };
            let mut agent = PiAgent::new(docker_client);
            // Capability discovery reads the host-side endpoint (resolved from
            // config or probed at startup), not the container-facing OPENAI_BASE_URL.
            agent.set_caps_endpoint(config.inference_endpoint.clone(), config.api_key.clone());
            agent.set_message_processor(processor);
            Arc::new(agent)
        }
    };
    Ok(agent)
}

/// Print a single exercise result to stdout.
fn print_single_result(result: &AgentResult) {
    println!("\n=== Exercise Result ===");
    println!("Exercise: {}", result.exercise_name);
    println!("Language: {}", result.language);
    println!("Success: {}", result.success);

    // Duration is stored in ms, display as seconds for CLI
    let duration_secs = result.duration_ms as f64 / 1000.0;
    println!("Duration: {:.1}s", duration_secs);

    if !result.success {
        println!("\nOutput:");
        if !result.output.is_empty() {
            // Show up to 20 lines of output, truncated at 200 chars each
            let lines: Vec<&str> = result.output.lines().collect();
            for line in lines.iter().take(20) {
                println!("  {}", line);
            }
            if lines.len() > 20 {
                println!("  ... ({} more lines)", lines.len() - 20);
            }
        }

        if let Some(ref error_msg) = result.error_message {
            println!("\nError: {}", error_msg);
        }
    }
}
