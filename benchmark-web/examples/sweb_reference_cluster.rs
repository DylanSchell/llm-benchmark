//! Run the reference agent on one SWE-bench Lite instance through the cluster sandbox.
//!
//! Usage: KUBECONFIG=~/.kube/config-k3s cargo run -p benchmark-web --example sweb_reference_cluster -- [instance-id] [results-dir]
//!
//! Uses the deployed llm-benchmark namespace settings (cluster mode, agent image for the pi
//! initContainer) and the registry-qualified task image `registry.schell.io/sweb.eval.arm64.<iid>`.

use benchmark_core::agent::ReferenceAgent;
use benchmark_core::docker::{DockerClient, DockerConfig};
use benchmark_core::persistence::ResultPersister;
use benchmark_core::sandbox::SandboxFactory;
use benchmark_core::sweb_runner::SwebRunner;
use benchmark_sweb::EmbeddedSource;
use benchmark_types::config::{Config, SandboxMode};
use benchmark_web::cluster::{PodSandboxConfig, PodSandboxFactory};
use std::sync::Arc;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let instance = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "psf__requests-3362".to_string());
    let results_dir = std::path::PathBuf::from(
        std::env::args()
            .nth(2)
            .unwrap_or_else(|| "/tmp/sweb-cluster-results".to_string()),
    );

    let mut config = Config::default();
    config.sandbox.mode = SandboxMode::Cluster;
    config.sandbox.image = "forgejo.schell.io/dylan/llm-benchmark-sandbox:1.6.7".to_string();
    config.sandbox.agent_image = "forgejo.schell.io/dylan/llm-benchmark-agent:1.6.7".to_string();
    config.sandbox.namespace = "llm-benchmark".to_string();
    config.sandbox.service_account = "llm-benchmark".to_string();
    config.sandbox.image_pull_secret = "forgejo-registry".to_string();
    config.sweb.registry = "registry.schell.io".to_string();
    config.output.results_dir = results_dir.clone();

    let docker_config = DockerConfig::from(&config.docker);
    let docker_client = Arc::new(DockerClient::new(docker_config));
    let environment = docker_client.get_config().environment().clone();
    let pod_config = PodSandboxConfig::from_config(&config.sandbox, environment)
        .with_per_command_timeout(config.docker.per_command_timeout);
    let factory: Arc<dyn SandboxFactory> = Arc::new(PodSandboxFactory::new(pod_config).await?);

    let agent = Arc::new(ReferenceAgent::with_sandbox_factory(factory));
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
