pub mod agent;
pub mod aoc_runner;
pub mod docker;
pub mod endpoint;
pub mod exercise_runner;
pub mod httpbin;
pub mod mmlu_client;
pub mod model_caps;
pub mod model_load;
pub mod parallel;
pub mod persistence;
pub mod sandbox;
pub mod sweb_grade;
pub mod sweb_runner;
#[cfg(test)]
mod test_support;
pub mod trace_timing;

use crate::agent::{ClaudeAgent, PiAgent, ReferenceAgent};
use crate::docker::{DockerClient, DockerConfig};
use crate::exercise_runner::ExerciseRunner;
use crate::persistence::ResultPersister;
use anyhow::Result;
use benchmark_types::agent::{Agent, AgentKind};
use benchmark_types::config::Config;
use std::str::FromStr;
use std::sync::Arc;
use tracing::info;

/// Safely truncate a string at (or just before) `max_len` bytes on a UTF-8 character boundary.
pub fn safe_truncate(s: &str, max_len: usize) -> &str {
    if s.len() <= max_len {
        s
    } else if s.is_char_boundary(max_len) {
        &s[..max_len]
    } else {
        // Walk backwards to find the nearest char boundary
        let mut bound = max_len;
        while bound > 0 && !s.is_char_boundary(bound) {
            bound -= 1;
        }
        &s[..bound]
    }
}

pub async fn run_benchmark(
    config_path: &str,
    language: &str,
    agent_name: &str,
    exercise_name: Option<&str>,
    model: &str,
) -> Result<()> {
    info!("Loading configuration from: {}", config_path);
    let config = Config::load(config_path)?;
    let config = Arc::new(config);

    let agent_kind = AgentKind::from_str(agent_name).map_err(|e| anyhow::anyhow!("{}", e))?;

    let output = &config.output;
    if !output.results_dir.exists() {
        std::fs::create_dir_all(&output.results_dir)?;
    }

    let docker_config = DockerConfig::from(&config.docker);
    let docker_client = DockerClient::new(docker_config);

    info!(
        "Starting benchmark run for language: {} with agent: {}",
        language, agent_kind
    );

    let exercise_runner = ExerciseRunner::new(config.clone());

    let results = if let Some(exercise) = exercise_name {
        let agent = make_agent(agent_kind, docker_client.clone(), &config);
        match exercise_runner
            .run_exercise(agent, language, exercise, model, None, &output.results_dir)
            .await
        {
            Ok(r) => vec![r],
            // `context` describes the attempt and keeps the source error as `source()`;
            // interpolating it into the message printed the same text twice.
            Err(e) => return Err(anyhow::Error::msg(e).context("exercise run failed")),
        }
    } else {
        let agent = make_agent(agent_kind, docker_client.clone(), &config);
        exercise_runner
            .run_all_exercises(
                agent,
                language,
                &agent_kind.to_string(),
                model.to_string(),
                None,
                output.results_dir.clone(),
                false,
            )
            .await
    };

    info!(
        "Benchmark run complete. {} exercises processed.",
        results.len()
    );

    let persister = ResultPersister::new();
    // A library has no terminal to own, so the summary goes to the log. A caller that
    // wants it on stdout renders `ResultPersister::format_summary` itself.
    info!("Benchmark summary:\n{}", persister.format_summary(&results));
    // Batch save doesn't use retry logic - just saves summary file.
    // Report failures loudly — this is the only persistence in this path.
    if let Err(e) = persister.save_results(
        &results,
        &agent_kind.to_string(),
        model,
        language,
        &output.results_dir,
    ) {
        tracing::error!("Failed to save batch results summary: {:#}", e);
    }

    Ok(())
}

/// Build the agent for `kind`. The pi agent additionally learns the resolved
/// inference endpoint from `config`, so it can read per-model capability metadata
/// (`meta.llamaswap`) before a run; other agents do not need it.
fn make_agent(
    kind: AgentKind,
    docker_client: DockerClient,
    config: &Config,
) -> Arc<dyn Agent + Send + Sync> {
    match kind {
        AgentKind::Reference => Arc::new(ReferenceAgent::new(docker_client)),
        AgentKind::Claude => Arc::new(ClaudeAgent::new(docker_client)),
        AgentKind::Pi => {
            let mut agent = PiAgent::new(docker_client);
            agent.set_caps_endpoint(config.inference_endpoint.clone(), config.api_key.clone());
            Arc::new(agent)
        }
    }
}

#[cfg(test)]
mod safe_truncate_tests {
    use super::safe_truncate;

    #[test]
    fn returns_full_string_when_under_limit() {
        assert_eq!(safe_truncate("abc", 10), "abc");
    }

    #[test]
    fn truncates_ascii_exactly() {
        assert_eq!(safe_truncate("hello world", 5), "hello");
    }

    #[test]
    fn truncates_multibyte_on_char_boundary() {
        // "héllo": h(1) é(2) l(1) l(1) — byte 5 is a boundary
        assert_eq!(safe_truncate("héllo wörld", 5), "héll");
        // byte 4 lands right after é → boundary
        assert_eq!(safe_truncate("héllo wörld", 4), "hél");
    }

    #[test]
    fn never_panics_on_emoji_boundaries() {
        // a(1) + 👋(4 bytes) + b(1): byte 2 is mid-emoji
        assert_eq!(safe_truncate("a👋b", 2), "a");
        // several emoji, limit lands mid-codepoint
        let s = "👋👋👋";
        for limit in 1..=s.len() {
            let t = safe_truncate(s, limit);
            assert!(t.len() <= limit, "limit {} gave len {}", limit, t.len());
            assert!(s.starts_with(t));
        }
    }
}
