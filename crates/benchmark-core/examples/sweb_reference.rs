//! Run the reference agent on one SWE-bench Lite instance through the local docker sandbox.
//!
//! Usage: cargo run -p benchmark-core --example sweb_reference -- [instance-id] [results-dir]
//!
//! Proves the provision -> eval -> grade loop end to end without a model. The task image
//! (`sweb.eval.arm64.<iid>:latest`) must already exist locally.

use benchmark_core::agent::ReferenceAgent;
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
    let results_dir = std::path::PathBuf::from(
        std::env::args()
            .nth(2)
            .unwrap_or_else(|| "/tmp/sweb-reference-results".to_string()),
    );

    let config = Config::default();
    let docker_config = DockerConfig::from(&config.docker);
    let client = DockerClient::new(docker_config);
    let agent = Arc::new(ReferenceAgent::new(client));

    let source = EmbeddedSource::new();
    let runner = SwebRunner::new(results_dir.clone(), config.sweb);
    let result = runner
        .run_instance(agent, &instance, &source, "reference", None)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    let persister = ResultPersister::new();
    let path = persister.save_result(&result, "reference", "reference", &results_dir)?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    println!("saved to {}", path.display());
    Ok(())
}
