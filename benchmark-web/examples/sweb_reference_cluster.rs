//! Run the reference agent on one SWE-bench Lite instance through the cluster sandbox.
//!
//! Usage: KUBECONFIG=~/.kube/config-k3s cargo run -p benchmark-web --example sweb_reference_cluster -- [instance-id] [results-dir]
//!
//! Uses the deployed llm-benchmark namespace settings (cluster mode, agent image for the pi
//! initContainer) and the registry-qualified task image `registry.schell.io/sweb.eval.arm64.<iid>`.

use benchmark_core::agent::{PiAgent, ReferenceAgent};
use benchmark_core::docker::{DockerClient, DockerConfig};
use benchmark_core::persistence::ResultPersister;
use benchmark_core::sandbox::SandboxFactory;
use benchmark_core::sweb_runner::SwebRunner;
use benchmark_sweb::EmbeddedSource;
use benchmark_types::config::{Config, SandboxMode};
use benchmark_web::cluster::{PodSandboxConfig, PodSandboxFactory};
use std::collections::HashMap;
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
    let agent_name = std::env::args()
        .nth(3)
        .unwrap_or_else(|| "reference".to_string());
    let model = std::env::args()
        .nth(4)
        .unwrap_or_else(|| "splash-qwen4-35b".to_string());

    let mut config = Config::default();
    config.sandbox.mode = SandboxMode::Cluster;
    config.sandbox.image = "forgejo.schell.io/dylan/llm-benchmark-sandbox:1.6.7".to_string();
    config.sandbox.agent_image = "forgejo.schell.io/dylan/llm-benchmark-agent:1.6.7".to_string();
    config.sandbox.namespace = "llm-benchmark".to_string();
    config.sandbox.service_account = "llm-benchmark".to_string();
    config.sandbox.image_pull_secret = "forgejo-registry".to_string();
    config.sweb.registry = "registry.schell.io".to_string();
    config.output.results_dir = results_dir.clone();
    // The pod reaches llama-swap through the LAN; host.docker.internal would be wrong.
    config.docker.environment = vec![
        HashMap::from([(
            "OPENAI_BASE_URL".to_string(),
            "https://llama-swap.schell.io/v1".to_string(),
        )]),
        HashMap::from([("OPENAI_API_KEY".to_string(), "api-key".to_string())]),
        HashMap::from([(
            "ANTHROPIC_BASE_URL".to_string(),
            "https://llama-swap.schell.io".to_string(),
        )]),
        HashMap::from([("ANTHROPIC_AUTH_TOKEN".to_string(), "api-key".to_string())]),
    ];

    let docker_config = DockerConfig::from(&config.docker);
    let docker_client = Arc::new(DockerClient::new(docker_config));
    let environment = docker_client.get_config().environment().clone();
    let httpbin = benchmark_core::httpbin::resolve(&config.docker.httpbin).await;
    let pod_config = PodSandboxConfig::from_config(&config.sandbox, environment)
        .with_per_command_timeout(config.docker.per_command_timeout)
        .with_httpbin(httpbin);
    let factory: Arc<dyn SandboxFactory> = Arc::new(PodSandboxFactory::new(pod_config).await?);

    let agent: Arc<dyn benchmark_types::agent::Agent + Send + Sync> = if agent_name == "pi" {
        Arc::new(PiAgent::with_sandbox_factory(factory))
    } else {
        Arc::new(ReferenceAgent::with_sandbox_factory(factory))
    };
    let source = EmbeddedSource::new();
    let runner = SwebRunner::new(results_dir.clone(), config.sweb);
    let result = runner
        .run_instance(agent, &instance, &source, &model, None)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    let persister = ResultPersister::new();
    let path = persister.save_result(&result, &agent_name, &model, &results_dir)?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    println!("saved to {}", path.display());
    Ok(())
}
