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

    /// Create a sandbox for a specific container image, overriding the factory's configured
    /// image (SWE-bench Lite runs one task image per instance). The default ignores the
    /// image and behaves like [`Self::create`] — a local sandbox honours a per-command
    /// `container_image` instead.
    async fn create_with_image(&self, image: Option<&str>) -> Result<Arc<dyn Sandbox>, AgentError> {
        let _ = image;
        self.create().await
    }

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

/// A persistent local docker container for a per-image run (SWE-bench Lite).
///
/// Unlike [`DockerSandbox`] — a fresh `docker run` per command — this starts one container from
/// the per-instance image and drives it with `docker exec`, so edits to the repo in the image's
/// filesystem survive between commands. The container is started lazily on the first command
/// (only then is the host work dir known) and removed on drop.
pub struct DockerSessionSandbox {
    client: DockerClient,
    image: String,
    container_id: String,
    started: tokio::sync::OnceCell<()>,
}

impl DockerSessionSandbox {
    pub fn new(client: DockerClient, image: String) -> Self {
        let container_id = format!(
            "bench-{}",
            uuid::Uuid::new_v4()
                .to_string()
                .replace('-', "")
                .chars()
                .take(12)
                .collect::<String>()
        );
        Self {
            client,
            image,
            container_id,
            started: tokio::sync::OnceCell::new(),
        }
    }
}

#[async_trait::async_trait]
impl Sandbox for DockerSessionSandbox {
    async fn run_with_env(
        &self,
        command: SandboxCommand<'_>,
        callback: Option<OutputCallback>,
        extra_env: Option<&HashMap<String, String>>,
    ) -> Result<ProcessResult, anyhow::Error> {
        let host_dir = command
            .volume_host_dir
            .map(str::to_string)
            .unwrap_or_else(|| {
                std::env::current_dir()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|_| ".".to_string())
            });
        let work = command
            .work_dir
            .unwrap_or(self.client.get_config().work_dir())
            .to_string();
        let enable_pi_volume = command.enable_pi_volume;
        let cancellation = command.cancellation.clone();
        if cancellation.as_ref().is_some_and(|t| t.is_cancelled()) {
            // A cancelled session must not start (or pull) a container at all.
            return Ok(ProcessResult {
                exit_code: 137,
                output: String::new(),
                completed: false,
                container_id: self.container_id.clone(),
            });
        }
        self.started
            .get_or_try_init(|| async {
                self.client
                    .start_session_container(
                        &self.container_id,
                        &self.image,
                        &host_dir,
                        &work,
                        enable_pi_volume,
                        cancellation.as_ref(),
                    )
                    .await
            })
            .await?;
        self.client
            .exec_session(
                &self.container_id,
                command.work_dir,
                command.command,
                command.prompt,
                command.timeout_seconds,
                callback,
                command.cancellation,
                extra_env,
            )
            .await
    }

    fn environment(&self) -> &HashMap<String, String> {
        self.client.get_config().environment()
    }
}

impl Drop for DockerSessionSandbox {
    fn drop(&mut self) {
        if self.started.get().is_none() {
            return;
        }
        let id = self.container_id.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let mut cmd = tokio::process::Command::new("docker");
                cmd.args(["rm", "-f", &id]);
                let _ = cmd.output().await;
            });
        }
    }
}

#[async_trait::async_trait]
impl SandboxFactory for DockerSandboxFactory {
    async fn create(&self) -> Result<Arc<dyn Sandbox>, AgentError> {
        Ok(Arc::new(DockerSandbox::new(self.client.clone())))
    }

    async fn create_with_image(&self, image: Option<&str>) -> Result<Arc<dyn Sandbox>, AgentError> {
        match image {
            // A specific image means a per-instance task image whose filesystem (the repo) must
            // persist across commands: one container driven by `docker exec`.
            Some(image) => Ok(Arc::new(DockerSessionSandbox::new(
                self.client.clone(),
                image.to_string(),
            ))),
            None => Ok(Arc::new(DockerSandbox::new(self.client.clone()))),
        }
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
            agent_image: None,
            httpbin: None,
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
