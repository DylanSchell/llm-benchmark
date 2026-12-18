//! Run the pi agent on one SWE-bench Lite instance through the local docker sandbox.
//!
//! Usage: cargo run -p benchmark-core --example sweb_pi -- [instance-id] [model] [results-dir]
//!
//! Requires the task image locally and the agent image (for pi injection) pullable. The model
//! endpoint is the default `http://host.docker.internal:8080/v1` (a local llama-swap).

use benchmark_core::agent::PiAgent;
use benchmark_core::docker::{DockerClient, DockerConfig};
use benchmark_core::persistence::ResultPersister;
use benchmark_core::sweb_runner::SwebRunner;
use benchmark_sweb::EmbeddedSource;
use benchmark_types::config::Config;
use std::sync::Arc;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let instance = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "psf__requests-3362".to_string());
    let model = std::env::args()
        .nth(2)
        .unwrap_or_else(|| "splash-qwen4-35b".to_string());
    let results_dir = std::path::PathBuf::from(
        std::env::args()
            .nth(3)
            .unwrap_or_else(|| "/tmp/sweb-pi-results".to_string()),
    );

    let mut config = Config::default();
    config.sweb.registry = String::new(); // bare image name for local docker
    config.output.results_dir = results_dir.clone();

    let mut docker_config = DockerConfig::from(&config.docker);
    docker_config.agent_image =
        Some("forgejo.schell.io/dylan/llm-benchmark-agent:1.6.7".to_string());
    let client = DockerClient::new(docker_config);
    let agent = Arc::new(PiAgent::new(client));

    let source = EmbeddedSource::new();
    let runner = SwebRunner::new(results_dir.clone(), config.sweb);
    let result = runner
        .run_instance(agent, &instance, &source, &model, None)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    let persister = ResultPersister::new();
    let path = persister.save_result(&result, "pi", &model, &results_dir)?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    println!("saved to {}", path.display());
    Ok(())
}
