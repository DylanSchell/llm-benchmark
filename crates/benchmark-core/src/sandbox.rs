//! The execution boundary an agent runs commands through.
//!
//! Local runs execute commands with `docker run`; cluster runs execute them with the kube exec
//! API inside a per-exercise pod. Both are one [`Sandbox`]: an agent builds a [`SandboxCommand`]
//! and never learns which one it has. The trait deliberately mirrors the three `DockerClient`
//! entry points the agents used before (`run`, `run_with_callback`, `run_with_env`), so moving an
//! adapter over is mechanical and the local path stays byte-for-byte the same.
//!
//! [`SandboxFactory`] exists because the cluster needs a *fresh pod per exercise* while an agent
//! object may be cloned across exercises. An agent asks the factory for one sandbox at the start
//! of `run_exercise_with_timeout` and uses it for every command in that exercise (pi, trace export,
//! tests), then drops it. A local factory simply clones the `DockerClient` config.

use crate::docker::{DockerClient, ProcessResult};
use benchmark_types::agent::AgentError;
use benchmark_types::cancellation::CancellationToken;
use std::collections::HashMap;
use std::sync::Arc;

/// Live output sink: receives sandbox output lines as they arrive.
pub type OutputCallback = Arc<dyn Fn(&str) + Send + Sync + 'static>;

/// Everything one sandbox command needs, already resolved to the caller's intent.
///
/// The image, memory limit and host-directory fields are meaningful to `docker run` and ignored
/// by a pod, which already has its own image, memory limit and workspace. They stay in the
/// struct so an adapter can keep calling the same code path in both modes.
pub struct SandboxCommand<'a> {
    /// Override the sandbox image (`docker run` only).
    pub container_image: Option<&'a str>,
    /// Working directory inside the sandbox. `/workspace` for most languages; C++ uses a
    /// subdirectory named after the exercise.
    pub work_dir: Option<&'a str>,
    /// Executable and arguments. The prompt is *not* part of this vector.
    pub command: &'a [&'a str],
    /// Prompt text appended as the last argument. Kept separate so logs never leak prompts.
    pub prompt: Option<&'a str>,
    /// Per-command timeout override in seconds; `None` uses the configured default.
    pub timeout_seconds: Option<u64>,
    /// Memory limit override (`docker run` only).
    pub memory_limit: Option<&'a str>,
    /// Host directory the sandbox's workspace is materialised from. A docker sandbox mounts it;
    /// a pod sandbox tars it in before the command runs.
    pub volume_host_dir: Option<&'a str>,
    /// Mount/inject `~/.pi` so pi sessions survive the command. A pod sandbox always keeps the
    /// workspace and home directory between commands, so this is advisory there.
    pub enable_pi_volume: bool,
    /// Session cancellation signal. A sandbox must abort promptly when it fires.
    pub cancellation: Option<CancellationToken>,
}

/// One execution sandbox for one exercise.
#[async_trait::async_trait]
pub trait Sandbox: Send + Sync {
    /// Run a command with no output callback and no extra environment.
    async fn run(&self, command: SandboxCommand<'_>) -> Result<ProcessResult, anyhow::Error> {
        self.run_with_env(command, None, None).await
    }

    /// Run a command, forwarding every output line to `callback`.
    async fn run_with_callback(
        &self,
        command: SandboxCommand<'_>,
        callback: Option<OutputCallback>,
    ) -> Result<ProcessResult, anyhow::Error> {
        self.run_with_env(command, callback, None).await
    }

    /// Run a command with a callback and variables layered over the configured environment.
    ///
    /// This is the one required method; the other two forward here. A sandbox that cannot stream
    /// output may ignore the callback, but it must still return the collected output in
    /// [`ProcessResult::output`] because agents use it to decide pass/fail.
    async fn run_with_env(
        &self,
        command: SandboxCommand<'_>,
        callback: Option<OutputCallback>,
        extra_env: Option<&HashMap<String, String>>,
    ) -> Result<ProcessResult, anyhow::Error>;

    /// Environment variables the sandbox passes to commands.
    ///
    /// Agents read this to build `models.json` and to resolve the extension path, exactly as they
    /// used to read `DockerClient::get_config().environment()`.
    fn environment(&self) -> &HashMap<String, String>;
}

/// Creates the sandbox for one exercise.
///
/// `create` is async because a cluster sandbox must create and wait for its Job. A local sandbox
/// is a clone and returns immediately.
#[async_trait::async_trait]
pub trait SandboxFactory: Send + Sync {
    async fn create(&self) -> Result<Arc<dyn Sandbox>, AgentError>;

    /// Environment the sandboxes from this factory will see. Available before `create`, so an
    /// agent can build a command line (for example the extension path) before asking for a pod.
    fn environment(&self) -> &HashMap<String, String>;
}

/// A local sandbox: today's `docker run`, unchanged.
#[derive(Clone)]
pub struct DockerSandbox {
    client: DockerClient,
}

impl DockerSandbox {
    pub fn new(client: DockerClient) -> Self {
        Self { client }
    }
}

#[async_trait::async_trait]
impl Sandbox for DockerSandbox {
    async fn run_with_env(
        &self,
        command: SandboxCommand<'_>,
        callback: Option<OutputCallback>,
        extra_env: Option<&HashMap<String, String>>,
    ) -> Result<ProcessResult, anyhow::Error> {
        self.client
            .run_command_with_limits_and_volume_with_callback_and_env(
                command.container_image,
                command.work_dir,
                command.command,
                command.prompt,
                command.timeout_seconds,
                command.memory_limit,
                command.volume_host_dir,
                callback,
                command.enable_pi_volume,
                command.cancellation,
                extra_env,
            )
            .await
    }

    fn environment(&self) -> &HashMap<String, String> {
        self.client.get_config().environment()
    }
}

/// Factory for local `docker run` sandboxes. Stateless apart from the client it clones.
#[derive(Clone)]
pub struct DockerSandboxFactory {
    client: DockerClient,
}

impl DockerSandboxFactory {
    pub fn new(client: DockerClient) -> Self {
        Self { client }
    }
}

#[async_trait::async_trait]
impl SandboxFactory for DockerSandboxFactory {
    async fn create(&self) -> Result<Arc<dyn Sandbox>, AgentError> {
        Ok(Arc::new(DockerSandbox::new(self.client.clone())))
    }

    fn environment(&self) -> &HashMap<String, String> {
        self.client.get_config().environment()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_client() -> DockerClient {
        use crate::docker::DockerConfig;
        DockerClient::new(DockerConfig {
            image: "test-image:latest".to_string(),
            memory: "1g".to_string(),
            timeout: 300,
            pull_timeout: 1800,
            work_dir: "/workspace".to_string(),
            environment: HashMap::from([("OPENAI_BASE_URL".to_string(), "x".to_string())]),
            per_command_timeout: 600,
            dependency_mirror: None,
        })
    }

    #[tokio::test]
    async fn docker_factory_returns_a_sandbox_with_the_client_environment() {
        let factory = DockerSandboxFactory::new(test_client());
        let sandbox = factory.create().await.expect("docker factory never fails");
        assert_eq!(sandbox.environment().get("OPENAI_BASE_URL").unwrap(), "x");
        assert_eq!(
            factory.environment().get("OPENAI_BASE_URL").unwrap(),
            "x",
            "factory and sandbox must agree"
        );
    }
}
