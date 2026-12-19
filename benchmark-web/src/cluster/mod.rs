//! Cluster execution: one Job per exercise, driven with the kube exec API.
//!
//! The app keeps the harness. It creates the Job, tars the materialised exercise into the pod,
//! execs pi and the test command there, tars the result/traces back out, and deletes the Job.
//! Nothing is injected except the agent image's pi and extensions.
//!
//! See docs/K8S_MIGRATION.md for the settled shape and the reasons behind it.

mod exec;
mod job;
mod sweep;
mod tar;

pub use sweep::sweep_orphaned_exercise_jobs;

use anyhow::{bail, Context};
use benchmark_core::docker::watchdog::{CommandWatchdog, ProcessKiller};
use benchmark_core::docker::{ProcessResult, StreamParser};
use benchmark_core::sandbox::{OutputCallback, Sandbox, SandboxCommand, SandboxFactory};
use benchmark_types::agent::AgentError;
use benchmark_types::config::SandboxConfig;
use k8s_openapi::api::batch::v1::Job;
use k8s_openapi::api::core::v1::Pod;
use kube::api::{Api, DeleteParams, ListParams, PostParams};
use kube::Client;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use exec::{ExecOutcome, ExecTarget};

/// Resolved cluster settings plus the environment the pod receives.
#[derive(Clone)]
pub struct PodSandboxConfig {
    pub namespace: String,
    pub sandbox_image: String,
    pub agent_image: String,
    pub service_account: String,
    pub image_pull_secret: Option<String>,
    pub job_timeout_secs: u32,
    pub job_ttl_secs: u32,
    pub per_command_timeout: u32,
    pub environment: HashMap<String, String>,
    /// Maven/Gradle mirror to inject into the pod. `None` is the unmirrored run.
    pub dependency_mirror: Option<PodDependencyMirror>,
    /// The tests' httpbin host mapped to the pinned stand-in through the pod's
    /// `hostAliases`. `None` emits no hostAliases entry.
    pub httpbin: Option<benchmark_core::httpbin::HttpbinMapping>,
}

/// The cluster-side dependency mirror: a URL the pod reaches and assets the app tars in.
#[derive(Clone)]
pub struct PodDependencyMirror {
    /// Central URL including `/maven2`, spelled as a pod reaches it (Service DNS).
    pub url: String,
    /// Host directory holding `gradle/init.d/` and `maven/settings.xml` in the app pod.
    pub assets_dir: std::path::PathBuf,
    /// Liveness endpoint as *this process* reaches it. Almost never set: `url` is the Service DNS
    /// name a pod uses, which the app pod also resolves. It exists for a harness outside the
    /// cluster (a live test port-forwarded to the Service).
    pub probe_url: Option<String>,
}

impl PodDependencyMirror {
    /// Build from `docker.dependency_mirror`, resolving a relative `assets_dir` against the app's
    /// working directory (the same rule the docker path uses).
    pub fn from_config(cfg: &benchmark_types::config::DependencyMirrorConfig) -> Option<Self> {
        if !cfg.is_active() {
            return None;
        }
        let assets = cfg
            .assets_dir
            .clone()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::PathBuf::from("dependency-proxy"));
        let assets = if assets.is_absolute() {
            assets
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(&assets))
                .unwrap_or(assets)
        };
        Some(Self {
            url: cfg.url.trim().trim_end_matches('/').to_string(),
            assets_dir: assets,
            probe_url: cfg
                .probe_url
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(str::to_string),
        })
    }

    pub fn gradle_init_dir(&self) -> std::path::PathBuf {
        self.assets_dir.join("gradle").join("init.d")
    }

    pub fn maven_dir(&self) -> std::path::PathBuf {
        self.assets_dir.join("maven")
    }

    /// `/healthz` on the same origin, as the app pod reaches it.
    pub fn probe_url(&self) -> Option<String> {
        if let Some(explicit) = &self.probe_url {
            return Some(explicit.clone());
        }
        let parsed = reqwest::Url::parse(&self.url).ok()?;
        if !parsed.origin().is_tuple() {
            return None;
        }
        Some(format!(
            "{}/healthz",
            parsed.origin().unicode_serialization()
        ))
    }
}

impl PodSandboxConfig {
    /// Build from the `sandbox` config block and the container environment.
    ///
    /// The environment is the same map the docker path hands to `docker run`; for a remote
    /// endpoint the caller must have replaced the built-in `host.docker.internal` default with
    /// the endpoint the pod can actually reach. See `BenchmarkExecutor::new`.
    pub fn from_config(cfg: &SandboxConfig, mut environment: HashMap<String, String>) -> Self {
        // The agent builds the `--extension` path on the host, before the pod exists, so the
        // factory environment must name the injected extension root too. The Job manifest sets
        // the same variable for commands running inside the pod.
        environment.insert(
            "LLMB_PI_NPM_GLOBAL".to_string(),
            "/agent-ext/lib/node_modules".to_string(),
        );
        Self {
            namespace: cfg.namespace.clone(),
            sandbox_image: cfg.image.clone(),
            agent_image: cfg.agent_image.clone(),
            service_account: cfg.service_account.clone(),
            image_pull_secret: (!cfg.image_pull_secret.trim().is_empty())
                .then(|| cfg.image_pull_secret.clone()),
            job_timeout_secs: cfg.job_timeout_secs,
            job_ttl_secs: cfg.job_ttl_secs,
            per_command_timeout: 600,
            environment,
            dependency_mirror: None,
            httpbin: None,
        }
    }

    pub fn with_per_command_timeout(mut self, seconds: u32) -> Self {
        self.per_command_timeout = seconds;
        self
    }

    /// Turn on the dependency mirror: inject the variable and make the assets available.
    pub fn with_dependency_mirror(mut self, mirror: PodDependencyMirror) -> Self {
        self.environment
            .insert("LLMB_DEP_MIRROR_URL".to_string(), mirror.url.clone());
        self.dependency_mirror = Some(mirror);
        self
    }

    /// Map the tests' httpbin host to the pinned stand-in through the pod's hostAliases.
    pub fn with_httpbin(
        mut self,
        mapping: Option<benchmark_core::httpbin::HttpbinMapping>,
    ) -> Self {
        self.httpbin = mapping;
        self
    }
}

/// Creates one exercise pod per `create` call.
pub struct PodSandboxFactory {
    client: Client,
    config: PodSandboxConfig,
}

impl PodSandboxFactory {
    /// Connect with the in-cluster ServiceAccount, or the local kubeconfig when running tests.
    pub async fn new(config: PodSandboxConfig) -> anyhow::Result<Self> {
        let client = Client::try_default()
            .await
            .context("failed to build the Kubernetes client for cluster sandbox mode")?;
        if let Some(mirror) = &config.dependency_mirror {
            Self::preflight_mirror(mirror).await?;
        }
        Ok(Self { client, config })
    }

    /// Refuse cluster mode when a configured mirror is unusable.
    ///
    /// Same contract as the docker path: a dead mirror costs a startup message, not every
    /// exercise failing to resolve JUnit. The assets are checked on disk because they are tarred
    /// into every pod; a missing init script would otherwise make Java exercises silently
    /// unmirrored (or fail late inside the build).
    async fn preflight_mirror(mirror: &PodDependencyMirror) -> anyhow::Result<()> {
        if !mirror.gradle_init_dir().is_dir() {
            bail!(
                "no Gradle init script directory at {}; mount the dependency assets into the app pod",
                mirror.gradle_init_dir().display()
            );
        }
        if !mirror.maven_dir().join("settings.xml").is_file() {
            bail!(
                "no {}; the Maven mirror settings file is required even for Java/Gradle runs",
                mirror.maven_dir().join("settings.xml").display()
            );
        }
        let Some(probe_url) = mirror.probe_url() else {
            bail!(
                "docker.dependency_mirror.url {:?} is not an absolute http(s) URL",
                mirror.url
            );
        };
        let probe = tokio::time::timeout(
            Duration::from_secs(3),
            reqwest::Client::new().get(&probe_url).send(),
        )
        .await;
        match probe {
            Ok(Ok(response)) if response.status().is_success() => Ok(()),
            Ok(Ok(response)) => {
                bail!(
                    "dependency mirror {probe_url} answered {}",
                    response.status()
                )
            }
            Ok(Err(e)) => bail!(
                "dependency mirror {probe_url} is unreachable ({e}); deploy the mirror or set \
                 docker.dependency_mirror.enabled: false"
            ),
            Err(_) => bail!("dependency mirror {probe_url} did not answer within 3s"),
        }
    }

    fn job_name() -> String {
        format!(
            "bench-{}",
            uuid::Uuid::new_v4()
                .to_string()
                .replace('-', "")
                .chars()
                .take(12)
                .collect::<String>()
        )
    }

    /// Create the Job and wait until its sandbox container is ready to exec.
    ///
    /// `image` overrides the configured sandbox image for this Job (SWE-bench Lite runs one
    /// task image per instance); `None` uses `config.sandbox_image`.
    async fn start_job(&self, name: &str, image: Option<&str>) -> Result<String, anyhow::Error> {
        let jobs: Api<Job> = Api::namespaced(self.client.clone(), &self.config.namespace);
        let sandbox_image = image.unwrap_or(&self.config.sandbox_image);
        let spec = job::JobSpec {
            name,
            namespace: &self.config.namespace,
            sandbox_image,
            agent_image: &self.config.agent_image,
            service_account: &self.config.service_account,
            image_pull_secret: self.config.image_pull_secret.as_deref(),
            job_timeout_secs: self.config.job_timeout_secs,
            job_ttl_secs: self.config.job_ttl_secs,
            environment: &self.config.environment,
            httpbin: self.config.httpbin.as_ref(),
        };
        let manifest =
            job::build_job(&spec).context("failed to build the exercise Job manifest")?;
        jobs.create(&PostParams::default(), &manifest)
            .await
            .with_context(|| format!("failed to create exercise Job {name}"))?;

        match self.wait_for_pod(name).await {
            Ok(pod) => Ok(pod),
            Err(e) => {
                // A failed wait must not leave the Job behind; the TTL is a fallback, not the
                // normal path.
                let _ = jobs.delete_opt(name, &DeleteParams::background()).await;
                Err(e)
            }
        }
    }

    async fn wait_for_pod(&self, job_name: &str) -> Result<String, anyhow::Error> {
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.config.namespace);
        let selector = format!("batch.kubernetes.io/job-name={job_name}");
        let lp = ListParams::default().labels(&selector);
        let deadline = Instant::now() + Duration::from_secs(self.config.job_timeout_secs as u64);

        loop {
            let list = pods
                .list(&lp)
                .await
                .context("failed to list exercise pods")?;
            if let Some(pod) = list.items.first() {
                let phase = pod
                    .status
                    .as_ref()
                    .and_then(|s| s.phase.as_deref())
                    .unwrap_or("");
                let ready = pod
                    .status
                    .as_ref()
                    .and_then(|s| s.container_statuses.as_ref())
                    .map(|statuses| statuses.iter().any(|c| c.name == "sandbox" && c.ready))
                    .unwrap_or(false);

                if phase == "Failed" {
                    let message = pod
                        .status
                        .as_ref()
                        .and_then(|s| s.message.clone())
                        .unwrap_or_else(|| "no status message".to_string());
                    bail!("exercise pod for Job {job_name} failed: {message}");
                }

                if phase == "Running" && ready {
                    let name = pod.metadata.name.clone().unwrap_or_default();
                    info!("Exercise pod {name} is ready (Job {job_name})");
                    return Ok(name);
                }
            }

            if Instant::now() >= deadline {
                bail!(
                    "exercise pod for Job {job_name} did not become ready within {}s",
                    self.config.job_timeout_secs
                );
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
}

#[async_trait::async_trait]
impl SandboxFactory for PodSandboxFactory {
    async fn create(&self) -> Result<Arc<dyn Sandbox>, AgentError> {
        let name = Self::job_name();
        let pod = self
            .start_job(&name, None)
            .await
            .map_err(|e| -> AgentError { e.to_string().into() })?;
        Ok(Arc::new(PodSandbox {
            client: self.client.clone(),
            config: self.config.clone(),
            job_name: name,
            pod_name: pod,
            mirror_assets_synced: tokio::sync::OnceCell::new(),
        }))
    }

    async fn create_with_image(&self, image: Option<&str>) -> Result<Arc<dyn Sandbox>, AgentError> {
        let name = Self::job_name();
        let pod = self
            .start_job(&name, image)
            .await
            .map_err(|e| -> AgentError { e.to_string().into() })?;
        Ok(Arc::new(PodSandbox {
            client: self.client.clone(),
            config: self.config.clone(),
            job_name: name,
            pod_name: pod,
            mirror_assets_synced: tokio::sync::OnceCell::new(),
        }))
    }

    fn environment(&self) -> &HashMap<String, String> {
        &self.config.environment
    }
}

/// One exercise pod.
pub struct PodSandbox {
    client: Client,
    config: PodSandboxConfig,
    job_name: String,
    pod_name: String,
    /// The mirror assets are tarred in once per pod, not once per command.
    mirror_assets_synced: tokio::sync::OnceCell<()>,
}

impl PodSandbox {
    fn target(&self) -> ExecTarget {
        ExecTarget::new(self.client.clone(), &self.config.namespace, &self.pod_name)
    }

    /// Copy the host work directory into the pod.
    ///
    /// `/workspace` gets every exercise file; `.pi` and `.claude` go under `/home/runner`, where
    /// pi and Claude Code look for them, instead of leaking into the workspace.
    async fn sync_in(&self, host_dir: &Path, enable_pi_volume: bool) -> Result<(), anyhow::Error> {
        let target = self.target();
        target
            .shell("mkdir -p /workspace /home/runner/.pi /home/runner/.claude")
            .await?;

        let workspace = tar::tar_tree(host_dir, &[".pi", ".claude"])
            .with_context(|| format!("failed to archive {}", host_dir.display()))?;
        tar_in(&target, "/workspace", workspace).await?;

        if enable_pi_volume {
            let pi_dir = host_dir.join(".pi");
            if pi_dir.is_dir() {
                let bytes = tar::tar_tree(&pi_dir, &[])?;
                tar_in(&target, "/home/runner/.pi", bytes).await?;
            }
            let claude_dir = host_dir.join(".claude");
            if claude_dir.is_dir() {
                let bytes = tar::tar_tree(&claude_dir, &[])?;
                tar_in(&target, "/home/runner/.claude", bytes).await?;
            }
        }

        Ok(())
    }

    /// Tar the Gradle init script and Maven settings into the pod, once.
    ///
    /// Both land where the tools look automatically, so nothing in an exercise build mentions the
    /// mirror. This is the cluster equivalent of the two docker bind mounts.
    async fn sync_mirror_assets_once(&self) -> Result<(), anyhow::Error> {
        let Some(mirror) = &self.config.dependency_mirror else {
            return Ok(());
        };
        self.mirror_assets_synced
            .get_or_try_init(|| async {
                let target = self.target();
                target
                    .shell("mkdir -p /home/runner/.gradle/init.d /home/runner/.m2")
                    .await?;
                let gradle = tar::tar_tree(&mirror.gradle_init_dir(), &[]).with_context(|| {
                    format!("failed to archive {}", mirror.gradle_init_dir().display())
                })?;
                tar_in(&target, "/home/runner/.gradle/init.d", gradle).await?;
                let maven = tar::tar_tree(&mirror.maven_dir(), &[]).with_context(|| {
                    format!("failed to archive {}", mirror.maven_dir().display())
                })?;
                tar_in(&target, "/home/runner/.m2", maven).await?;
                Ok::<(), anyhow::Error>(())
            })
            .await
            .map(|_| ())
    }

    /// Copy the pod's workspace and session directories back to the host.
    ///
    /// This is what makes trace collection and AoC `answer.txt` reading see what the agent wrote.
    async fn sync_out(&self, host_dir: &Path, enable_pi_volume: bool) -> Result<(), anyhow::Error> {
        let target = self.target();
        let workspace = tar_out(&target, "/workspace").await?;
        tar::untar_into(&workspace, host_dir).with_context(|| {
            format!(
                "failed to extract pod workspace into {}",
                host_dir.display()
            )
        })?;

        if enable_pi_volume {
            if let Ok(bytes) = tar_out(&target, "/home/runner/.pi").await {
                let dest = host_dir.join(".pi");
                tar::untar_into(&bytes, &dest)?;
            }
            if let Ok(bytes) = tar_out(&target, "/home/runner/.claude").await {
                let dest = host_dir.join(".claude");
                tar::untar_into(&bytes, &dest)?;
            }
        }
        Ok(())
    }

    async fn delete_job(&self) {
        let jobs: Api<Job> = Api::namespaced(self.client.clone(), &self.config.namespace);
        match jobs
            .delete_opt(&self.job_name, &DeleteParams::background())
            .await
        {
            Ok(_) => debug!("Deleted exercise Job {}", self.job_name),
            Err(e) => warn!("Failed to delete exercise Job {}: {e}", self.job_name),
        }
    }
}

#[async_trait::async_trait]
impl Sandbox for PodSandbox {
    async fn run_with_env(
        &self,
        command: SandboxCommand<'_>,
        callback: Option<OutputCallback>,
        extra_env: Option<&HashMap<String, String>>,
    ) -> Result<ProcessResult, anyhow::Error> {
        // The mirror assets are independent of the exercise workspace: a run with no host
        // directory still needs them, or Java exercises would silently go unmirrored.
        self.sync_mirror_assets_once().await?;

        let host_dir = tar::host_dir(command.volume_host_dir);
        if let Some(dir) = &host_dir {
            self.sync_in(dir, command.enable_pi_volume)
                .await
                .context("failed to materialise the exercise in the pod")?;
        }

        let argv = build_argv(
            &self.config.environment,
            extra_env,
            command.work_dir,
            command.command,
            command.prompt,
        );

        // The per-Bash-call watchdog is the same shape as the docker path: StreamParser sees tool
        // call boundaries in the agent's JSON, and the killer execs pkill in the pod.
        let killer: Arc<dyn ProcessKiller> = Arc::new(PodProcessKiller {
            client: self.client.clone(),
            namespace: self.config.namespace.clone(),
            pod: self.pod_name.clone(),
        });
        let watchdog = Arc::new(CommandWatchdog::with_killer(
            &self.pod_name,
            killer,
            self.config.per_command_timeout,
        ));
        let parser = Arc::new(StreamParser::new_with_watchdog(
            callback.unwrap_or_else(|| Arc::new(|_line: &str| {})),
            watchdog.clone(),
        ));
        let on_line: Arc<dyn Fn(&str) + Send + Sync> =
            Arc::new(move |line: &str| parser.accept(line));

        let timeout = Duration::from_secs(
            command
                .timeout_seconds
                .unwrap_or(self.config.job_timeout_secs as u64)
                .max(1),
        );
        let outcome = self
            .target()
            .stream_lines(&argv, None, Some(on_line), timeout, command.cancellation)
            .await
            .context("kube exec failed")?;
        watchdog.close().await;

        if outcome.aborted {
            // Cancellation and a whole-command timeout both mean "stop the exercise"; deleting
            // the Job is the prompt way to stop the in-pod process.
            self.delete_job().await;
        } else if let Some(dir) = &host_dir {
            self.sync_out(dir, command.enable_pi_volume)
                .await
                .context("failed to collect the pod workspace")?;
        }

        Ok(process_result(outcome, self.pod_name.clone()))
    }

    fn environment(&self) -> &HashMap<String, String> {
        &self.config.environment
    }
}

impl Drop for PodSandbox {
    fn drop(&mut self) {
        let client = self.client.clone();
        let namespace = self.config.namespace.clone();
        let job_name = self.job_name.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let jobs: Api<Job> = Api::namespaced(client, &namespace);
                let _ = jobs
                    .delete_opt(&job_name, &DeleteParams::background())
                    .await;
            });
        }
    }
}

/// Kills a timed-out command inside the exercise pod with `pkill`.
struct PodProcessKiller {
    client: Client,
    namespace: String,
    pod: String,
}

#[async_trait::async_trait]
impl ProcessKiller for PodProcessKiller {
    async fn terminate(&self, pattern: &str) -> Result<(), anyhow::Error> {
        let target = ExecTarget::new(self.client.clone(), &self.namespace, &self.pod);
        let _ = target
            .shell(&format!("pkill -TERM -f '{}' 2>/dev/null || true", pattern))
            .await;
        tokio::time::sleep(Duration::from_millis(2000)).await;
        target
            .shell(&format!("pkill -9 -f '{}' 2>/dev/null || true", pattern))
            .await
    }
}

/// Build the exec argv: run in `work_dir`, with the merged environment, then the command.
///
/// The command vector is passed as positional arguments to `sh -c`, never interpolated into the
/// script, so a prompt containing quotes or newlines cannot become shell syntax.
fn build_argv(
    base_env: &HashMap<String, String>,
    extra_env: Option<&HashMap<String, String>>,
    work_dir: Option<&str>,
    command: &[&str],
    prompt: Option<&str>,
) -> Vec<String> {
    let work = job::pod_work_dir(work_dir);
    let mut argv: Vec<String> = vec![
        "sh".to_string(),
        "-c".to_string(),
        "cd \"$1\" && shift && exec \"$@\"".to_string(),
        "bench".to_string(),
        work.to_string(),
    ];

    let mut env: HashMap<String, String> = base_env.clone();
    if let Some(extra) = extra_env {
        for (k, v) in extra {
            env.insert(k.clone(), v.clone());
        }
    }
    if !env.is_empty() {
        argv.push("env".to_string());
        // Deterministic order so a command line is reproducible in logs and tests.
        let mut pairs: Vec<(String, String)> = env.into_iter().collect();
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        for (key, value) in pairs {
            argv.push(format!("{key}={value}"));
        }
    }

    argv.extend(command.iter().map(|s| s.to_string()));
    if let Some(prompt) = prompt {
        argv.push(prompt.to_string());
    }
    argv
}

async fn tar_in(target: &ExecTarget, dir: &str, bytes: Vec<u8>) -> Result<(), anyhow::Error> {
    let argv = vec![
        "tar".to_string(),
        "-C".to_string(),
        dir.to_string(),
        "-xf".to_string(),
        "-".to_string(),
    ];
    let outcome = target.collect(&argv, Some(bytes)).await?;
    if outcome.exit_code != 0 {
        let stderr = String::from_utf8_lossy(&outcome.stderr);
        bail!(
            "tar into {dir} failed with exit {}: {}",
            outcome.exit_code,
            benchmark_core::safe_truncate(&stderr, 500)
        );
    }
    Ok(())
}

async fn tar_out(target: &ExecTarget, dir: &str) -> Result<Vec<u8>, anyhow::Error> {
    let argv = vec![
        "tar".to_string(),
        "-C".to_string(),
        dir.to_string(),
        "-cf".to_string(),
        "-".to_string(),
        ".".to_string(),
    ];
    let outcome = target.collect(&argv, None).await?;
    if outcome.exit_code != 0 {
        let stderr = String::from_utf8_lossy(&outcome.stderr);
        bail!(
            "tar out of {dir} failed with exit {}: {}",
            outcome.exit_code,
            benchmark_core::safe_truncate(&stderr, 500)
        );
    }
    Ok(outcome.stdout)
}

fn process_result(outcome: ExecOutcome, pod_name: String) -> ProcessResult {
    let mut output = String::from_utf8_lossy(&outcome.stdout).to_string();
    if !outcome.stderr.is_empty() {
        output.push_str(&String::from_utf8_lossy(&outcome.stderr));
    }
    ProcessResult {
        exit_code: outcome.exit_code,
        output,
        completed: !outcome.aborted && outcome.exit_code == 0,
        container_id: pod_name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deletes any exercise Job this live test created. `PodSandbox`'s Drop is best-effort
    /// (the test runtime may shut down before its spawned delete runs), so the test owns cleanup
    /// explicitly and waits for it on a dedicated thread.
    struct LiveJobsCleanup;

    impl Drop for LiveJobsCleanup {
        fn drop(&mut self) {
            let _ = std::thread::spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("cleanup runtime");
                runtime.block_on(async {
                    let client = Client::try_default().await.expect("kube client");
                    let jobs: Api<Job> = Api::namespaced(client, "llm-benchmark");
                    let selector = ListParams::default()
                        .labels("app.kubernetes.io/name=llm-benchmark-exercise");
                    let _ = jobs
                        .delete_collection(&DeleteParams::background(), &selector)
                        .await;
                });
            })
            .join();
        }
    }

    fn env() -> HashMap<String, String> {
        HashMap::from([
            ("OPENAI_BASE_URL".to_string(), "https://llm/v1".to_string()),
            (
                "AOC_VALIDATOR_URL".to_string(),
                "http://x/validate".to_string(),
            ),
        ])
    }

    /// End-to-end against the real cluster: create a Job, exec a command, tar a workspace in
    /// and out, and let Drop delete the Job. Network-gated — needs a kubeconfig and the images
    /// the cluster pulls. Run with:
    ///   KUBECONFIG=~/.kube/config-k3s cargo test -p benchmark-web --lib live_pod -- --ignored
    #[tokio::test]
    #[ignore = "requires a kubeconfig and the cluster images"]
    async fn live_pod_sandbox_creates_execs_and_collects() {
        let _cleanup = LiveJobsCleanup;
        let cfg = PodSandboxConfig {
            namespace: "llm-benchmark".to_string(),
            sandbox_image: "forgejo.schell.io/dylan/llm-benchmark-sandbox:1.6.2".to_string(),
            agent_image: "forgejo.schell.io/dylan/llm-benchmark-agent:1.6.2".to_string(),
            service_account: "llm-benchmark".to_string(),
            image_pull_secret: Some("forgejo-registry".to_string()),
            job_timeout_secs: 1200,
            job_ttl_secs: 30,
            per_command_timeout: 120,
            environment: HashMap::new(),
            dependency_mirror: None,
            httpbin: None,
        };
        let factory = PodSandboxFactory::new(cfg)
            .await
            .expect("kube client must build from the test kubeconfig");
        let sandbox = factory.create().await.expect("Job must become ready");

        let host = std::env::temp_dir().join(format!("llmb-live-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&host).unwrap();
        std::fs::write(host.join("input.txt"), "materialised-by-the-app").unwrap();

        let host_string = host.to_string_lossy().to_string();
        let command = ["sh", "-c", "cat input.txt && echo pod-side > out.txt"];
        let result = sandbox
            .run(SandboxCommand {
                container_image: None,
                work_dir: None,
                command: &command,
                prompt: None,
                timeout_seconds: Some(120),
                memory_limit: None,
                volume_host_dir: Some(&host_string),
                enable_pi_volume: false,
                cancellation: None,
            })
            .await
            .expect("exec must run");

        let out = std::fs::read_to_string(host.join("out.txt")).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&host);

        assert!(
            result.completed,
            "exit={} output={}",
            result.exit_code, result.output
        );
        assert!(result.output.contains("materialised-by-the-app"));
        assert_eq!(out.trim(), "pod-side", "tar-out must collect pod writes");
    }

    /// End-to-end reference exercise through the cluster path: materialise on the host, tar in,
    /// run the test command in the pod, collect. Network-gated like the live pod test.
    #[tokio::test]
    #[ignore = "requires a kubeconfig and the cluster images"]
    async fn live_reference_exercise_runs_in_a_pod() {
        let _cleanup = LiveJobsCleanup;
        use benchmark_core::agent::ReferenceAgent;
        use benchmark_core::exercise_runner::ExerciseRunner;
        use benchmark_types::config::Config;

        let cfg = PodSandboxConfig {
            namespace: "llm-benchmark".to_string(),
            sandbox_image: "forgejo.schell.io/dylan/llm-benchmark-sandbox:1.6.2".to_string(),
            agent_image: "forgejo.schell.io/dylan/llm-benchmark-agent:1.6.2".to_string(),
            service_account: "llm-benchmark".to_string(),
            image_pull_secret: Some("forgejo-registry".to_string()),
            job_timeout_secs: 1200,
            job_ttl_secs: 30,
            per_command_timeout: 120,
            environment: HashMap::new(),
            dependency_mirror: None,
            httpbin: None,
        };
        let factory = Arc::new(
            PodSandboxFactory::new(cfg)
                .await
                .expect("kube client must build from the test kubeconfig"),
        );
        let results = std::env::temp_dir().join(format!("llmb-live-res-{}", uuid::Uuid::new_v4()));
        let config = Arc::new(Config {
            output: benchmark_types::config::OutputConfig {
                results_dir: results.clone(),
            },
            ..Default::default()
        });
        let runner = ExerciseRunner::new(config);
        let agent = Arc::new(ReferenceAgent::with_sandbox_factory(factory));

        let result = runner
            .run_exercise(agent, "rust", "alphametics", "reference", None, &results)
            .await
            .expect("reference exercise must run");

        let _ = std::fs::remove_dir_all(&results);
        assert!(result.success, "error={:?}", result.error_message);
    }

    #[test]
    fn a_configured_mirror_adds_its_url_to_the_environment_and_a_probe() {
        let cfg = benchmark_types::config::DependencyMirrorConfig {
            enabled: true,
            url: "http://llm-benchmark-dependency-mirror:8088/maven2".to_string(),
            assets_dir: Some(std::path::PathBuf::from("/deps")),
            probe_url: None,
        };
        let mirror = PodDependencyMirror::from_config(&cfg).expect("active mirror");
        assert_eq!(
            mirror.url,
            "http://llm-benchmark-dependency-mirror:8088/maven2"
        );
        assert_eq!(mirror.assets_dir, std::path::PathBuf::from("/deps"));
        assert_eq!(
            mirror.probe_url().as_deref(),
            Some("http://llm-benchmark-dependency-mirror:8088/healthz")
        );

        let sandbox = PodSandboxConfig::from_config(
            &benchmark_types::config::SandboxConfig::default(),
            HashMap::new(),
        )
        .with_dependency_mirror(mirror);
        assert_eq!(
            sandbox
                .environment
                .get("LLMB_DEP_MIRROR_URL")
                .map(String::as_str),
            Some("http://llm-benchmark-dependency-mirror:8088/maven2"),
            "the pod's Gradle/Maven configs read this variable"
        );
    }

    #[test]
    fn a_disabled_mirror_produces_no_cluster_mirror() {
        let cfg = benchmark_types::config::DependencyMirrorConfig::default();
        assert!(PodDependencyMirror::from_config(&cfg).is_none());
    }

    /// End-to-end mirror injection: assets tarred into the pod and reachable through Service DNS.
    #[tokio::test]
    #[ignore = "requires a kubeconfig and the cluster images"]
    async fn live_mirror_assets_are_injected_and_reachable() {
        let _cleanup = LiveJobsCleanup;
        let assets = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../dependency-proxy")
            .canonicalize()
            .expect("dependency-proxy assets");
        let cfg = PodSandboxConfig {
            namespace: "llm-benchmark".to_string(),
            sandbox_image: "forgejo.schell.io/dylan/llm-benchmark-sandbox:1.6.2".to_string(),
            agent_image: "forgejo.schell.io/dylan/llm-benchmark-agent:1.6.2".to_string(),
            service_account: "llm-benchmark".to_string(),
            image_pull_secret: Some("forgejo-registry".to_string()),
            job_timeout_secs: 1200,
            job_ttl_secs: 30,
            per_command_timeout: 120,
            environment: HashMap::new(),
            dependency_mirror: Some(PodDependencyMirror {
                url: "http://llm-benchmark-dependency-mirror:8088/maven2".to_string(),
                assets_dir: assets,
                probe_url: std::env::var("LLMB_MIRROR_PROBE_URL").ok(),
            }),
            httpbin: None,
        };
        let factory = PodSandboxFactory::new(cfg)
            .await
            .expect("mirror preflight must pass against the deployed mirror");
        let sandbox = factory.create().await.expect("Job must become ready");

        let command = [
            "sh",
            "-c",
            "ls -l /home/runner/.m2 /home/runner/.gradle/init.d; \
             wget -qO- http://llm-benchmark-dependency-mirror:8088/healthz",
        ];
        let result = sandbox
            .run(SandboxCommand {
                container_image: None,
                work_dir: None,
                command: &command,
                prompt: None,
                timeout_seconds: Some(120),
                memory_limit: None,
                volume_host_dir: None,
                enable_pi_volume: false,
                cancellation: None,
            })
            .await
            .expect("mirror probe command must run");

        assert!(
            result.completed,
            "exit={} output={}",
            result.exit_code, result.output
        );
        assert!(
            result.output.contains("settings.xml"),
            "Maven settings must be in the pod: {:?}",
            result.output
        );
        assert!(
            result.output.contains("dependency-mirror.gradle"),
            "Gradle init script must be in the pod: {:?}",
            result.output
        );
        assert!(result.output.contains("ok"), "got {:?}", result.output);
    }

    #[test]
    fn pod_config_names_the_injected_extension_root_for_the_agent() {
        let cfg = benchmark_types::config::SandboxConfig::default();
        let config = PodSandboxConfig::from_config(&cfg, env());
        assert_eq!(
            config
                .environment
                .get("LLMB_PI_NPM_GLOBAL")
                .map(String::as_str),
            Some("/agent-ext/lib/node_modules"),
            "the host-side pi adapter builds the --extension path from this map"
        );
        assert_eq!(
            config
                .environment
                .get("OPENAI_BASE_URL")
                .map(String::as_str),
            Some("https://llm/v1")
        );
    }

    #[test]
    fn argv_runs_in_the_requested_directory_and_keeps_prompt_out_of_the_script() {
        let command = ["pi", "--mode", "json"];
        let argv = build_argv(
            &env(),
            None,
            Some("/workspace/ex"),
            &command,
            Some("a 'quoted'\n"),
        );
        assert_eq!(argv[0], "sh");
        assert_eq!(argv[3], "bench");
        assert_eq!(argv[4], "/workspace/ex");
        assert!(argv.contains(&"env".to_string()));
        assert!(argv.contains(&"OPENAI_BASE_URL=https://llm/v1".to_string()));
        assert_eq!(argv.last().unwrap(), "a 'quoted'\n");
        // The script is fixed; the prompt is an argv element, never interpolated.
        assert_eq!(argv[2], "cd \"$1\" && shift && exec \"$@\"");
    }

    #[test]
    fn extra_env_wins_over_the_base_environment() {
        let extra = HashMap::from([(
            "OPENAI_BASE_URL".to_string(),
            "https://override/v1".to_string(),
        )]);
        let argv = build_argv(&env(), Some(&extra), None, &["true"], None);
        assert!(argv.contains(&"OPENAI_BASE_URL=https://override/v1".to_string()));
        assert!(!argv.contains(&"OPENAI_BASE_URL=https://llm/v1".to_string()));
    }

    #[test]
    fn no_env_means_no_env_prefix() {
        let argv = build_argv(&HashMap::new(), None, None, &["true"], None);
        assert_eq!(
            &argv[..5],
            &[
                "sh",
                "-c",
                "cd \"$1\" && shift && exec \"$@\"",
                "bench",
                "/workspace"
            ]
        );
        assert!(!argv.contains(&"env".to_string()));
    }
}
