use super::watchdog::CommandWatchdog;
use anyhow::{anyhow, Context};
use benchmark_types::cancellation::CancellationToken;
use std::collections::HashMap;
use std::path::PathBuf;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::time::{timeout, Duration};
use tracing::{debug, error, info, warn};

/// Runtime configuration for Docker execution.
/// Constructed from `benchmark_types::config::DockerConfig` via `From`.
#[derive(Debug, Clone)]
pub struct DockerConfig {
    pub image: String,
    pub memory: String,
    pub timeout: u64,
    pub pull_timeout: u64,
    pub work_dir: String,
    pub environment: HashMap<String, String>,
    pub per_command_timeout: u32,
    /// `Some` only when `docker.dependency_mirror` is enabled *and* carries a URL. Everything
    /// that consults it treats `None` as "start containers exactly as before".
    pub dependency_mirror: Option<DependencyMirror>,

    /// Agent image supplying `/opt/pi` + `/opt/agent-ext` for a per-instance task image
    /// (SWE-bench Lite, local docker). `None` means the image already carries the agent — the
    /// runner image, or cluster mode where an initContainer injects it.
    pub agent_image: Option<String>,

    /// `Some` adds `--add-host <host>:<address>` mapping the tests' httpbin host to the
    /// pinned stand-in. Resolved at startup by [`crate::httpbin::resolve`] and stored here;
    /// `None` starts containers exactly as before.
    pub httpbin: Option<crate::httpbin::HttpbinMapping>,
}

/// How long the mirror gets to answer before a run is refused. Deliberately short: the mirror is
/// a container on a LAN or on this same host, so anything slower than this is not coming back,
/// and paying it per client construction would stall the suite for nothing.
const MIRROR_PROBE_TIMEOUT_SECS: u64 = 3;

/// The container-side wiring for `docker.dependency_mirror`.
///
/// Three arguments on every `docker run`, and nothing else: one variable and two mounts. Both
/// mounts land where Maven and Gradle already look, which is what makes the mirror invisible to
/// the exercise builds and to the agent — no build file, command, or prompt mentions it.
#[derive(Debug, Clone)]
pub struct DependencyMirror {
    /// Value handed over as [`Self::ENV_VAR`]: the mirror's Central URL including its path, spelled
    /// as a *container* reaches it.
    url: String,
    /// Host directory holding `gradle/init.d/` and `maven/settings.xml`.
    assets_dir: PathBuf,
    /// Liveness endpoint as *this process* reaches it. See [`Self::probe_url`].
    probe_url: String,
}

impl DependencyMirror {
    /// The variable both client configs resolve at build time.
    ///
    /// This name is a contract with files outside the Rust tree —
    /// `dependency-proxy/gradle/init.d/dependency-mirror.gradle` and
    /// `dependency-proxy/maven/settings.xml` each read it and no-op when it is absent. Renaming it
    /// here would un-mirror every run *silently*, because the mounts would still succeed. Changing
    /// it means changing all three, and `dependency-proxy/smoke-test.sh` is what proves it held.
    pub const ENV_VAR: &'static str = "LLMB_DEP_MIRROR_URL";

    fn from_config(cfg: &benchmark_types::config::DependencyMirrorConfig) -> Option<Self> {
        if !cfg.is_active() {
            // `Config::validate` rejects this, but the web server loads config through
            // `load_or_default`, which does not validate — so without this word an
            // `enabled: true` with a blank url would mean "mirror off" and nothing else,
            // and the suite would quietly go back to hammering Central.
            if cfg.enabled {
                warn!(
                    "docker.dependency_mirror is enabled but its url is empty; \
                     dependency fetching is NOT mirrored"
                );
            }
            return None;
        }
        let assets_dir = Self::resolve_assets_dir(cfg.assets_dir.as_deref());
        let url = cfg.url.trim().trim_end_matches('/').to_string();
        let probe_url = cfg
            .probe_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .or_else(|| Self::derive_probe_url(&url))
            .unwrap_or(url.clone());

        Some(Self {
            url,
            assets_dir,
            probe_url,
        })
    }

    /// Turn the configured asset directory into an absolute path, which a bind mount requires.
    ///
    /// `docker run -v` reads a source that is not absolute as a *named volume* and rejects the
    /// path outright, so a relative `assets_dir` would fail every container start with
    /// "includes invalid characters for a local volume name". A relative value is resolved against
    /// the process working directory, which is the repo root for `cargo run` from the checkout.
    ///
    /// Canonicalizing what exists also matters on macOS: `/tmp` is a symlink, and the Docker daemon
    /// wants the real path.
    fn resolve_assets_dir(configured: Option<&std::path::Path>) -> PathBuf {
        let candidate = match configured {
            Some(path) if path != std::path::Path::new("") => path.to_path_buf(),
            _ => PathBuf::from("dependency-proxy"),
        };
        let absolute = if candidate.is_absolute() {
            candidate
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(&candidate))
                .unwrap_or(candidate)
        };
        // Leave a path that does not exist alone: `preflight` names it, and canonicalizing here
        // would fail with a worse message than "no init script directory at <path>".
        absolute.canonicalize().unwrap_or(absolute)
    }

    /// The healthz endpoint the *harness* should probe for a container-facing `url`.
    ///
    /// `url` is spelled the way a container reaches the mirror, and `host.docker.internal` is a
    /// name Docker injects into *containers* — it does not resolve on the host, and this probe runs
    /// in the harness process on the host. Probing it verbatim fails with a connection error while
    /// the mirror is perfectly healthy, which is a false negative that would refuse every run.
    ///
    /// So the container-only aliases are swapped for loopback: `host.docker.internal` exists precisely
    /// because the container and the harness share this machine's network stack, so whatever port is
    /// published for containers is published on this machine's loopback too. A URL naming a real
    /// host — a LAN address, a NAS — is probed as written.
    fn derive_probe_url(url: &str) -> Option<String> {
        let mut parsed = reqwest::Url::parse(url).ok()?;
        if !parsed.origin().is_tuple() {
            return None;
        }
        {
            let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
            // `localhost` already resolves on the host; only the Docker-injected names need help.
            if host == "host.docker.internal" || host == "gateway.docker.internal" {
                parsed.set_host(Some("127.0.0.1")).ok()?;
            }
        }
        // Drop the repository path: /healthz sits at the origin.
        let origin = parsed.origin();
        Some(format!("{}/healthz", origin.unicode_serialization()))
    }

    /// Directory of Gradle init scripts. Gradle loads every `*.gradle` found here.
    pub fn gradle_init_dir(&self) -> PathBuf {
        self.assets_dir.join("gradle").join("init.d")
    }

    /// Mounted at `~/.m2`: Maven reads `settings.xml` from here, and gets to keep its local
    /// repository on the host instead of re-downloading into a container that is about to die.
    pub fn maven_dir(&self) -> PathBuf {
        self.assets_dir.join("maven")
    }

    fn init_d_mount(&self) -> String {
        format!(
            "{}:/home/runner/.gradle/init.d:ro",
            self.gradle_init_dir().display()
        )
    }

    fn m2_mount(&self) -> String {
        format!("{}:/home/runner/.m2", self.maven_dir().display())
    }

    /// Whether `url` is spelled with a container-only hostname, for the failure message.
    fn uses_container_only_host(&self) -> bool {
        reqwest::Url::parse(&self.url)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
            .is_some_and(|h| h == "host.docker.internal" || h == "gateway.docker.internal")
    }

    /// Check the mirror is configured on disk and reachable, before any container is started.
    ///
    /// Runs once per client, at the first command. Failing here costs a startup message; failing
    /// later costs however long an agent spends rediscovering that every dependency download in
    /// the suite is broken, in a run whose results then look like the agent's fault.
    async fn preflight(&self) -> Result<(), String> {
        if !self.gradle_init_dir().is_dir() {
            return Err(format!(
                "no Gradle init script directory at {}; run the mirror setup or set \
                 docker.dependency_mirror.assets_dir",
                self.gradle_init_dir().display()
            ));
        }
        if !self.maven_dir().join("settings.xml").is_file() {
            return Err(format!(
                "no {} ; the Maven mirror settings file is required even for Java/Gradle runs, \
                 since an agent is free to reach for mvn",
                self.maven_dir().join("settings.xml").display()
            ));
        }

        if reqwest::Url::parse(&self.probe_url).is_err() {
            return Err(format!(
                "docker.dependency_mirror.url {:?} is not an absolute http(s) URL",
                self.url
            ));
        }

        let probe = tokio::time::timeout(
            Duration::from_secs(MIRROR_PROBE_TIMEOUT_SECS),
            reqwest::Client::new().get(&self.probe_url).send(),
        )
        .await;

        // Name both URLs when they differ, or a failure reads as "the mirror is down" when the
        // harness merely has no route to it — the one case the operator cannot fix with `run.sh`.
        let context = if self.uses_container_only_host() && self.probe_url != self.url {
            format!(
                " (probed {} from the harness, derived from the container-facing {}; \
                 docker.dependency_mirror.probe_url overrides this)",
                self.probe_url, self.url
            )
        } else {
            String::new()
        };

        match probe {
            Ok(Ok(response)) if response.status().is_success() => {
                info!("Dependency mirror active: {}", self.url);
                Ok(())
            }
            Ok(Ok(response)) => Err(format!(
                "{} answered {}{}",
                self.probe_url,
                response.status(),
                context
            )),
            Ok(Err(e)) => Err(format!(
                "{} is unreachable ({e}){}; start it with dependency-proxy/run.sh up, or set \
                 docker.dependency_mirror.enabled: false",
                self.probe_url, context
            )),
            Err(_) => Err(format!(
                "{} did not answer within {}s{}",
                self.probe_url, MIRROR_PROBE_TIMEOUT_SECS, context
            )),
        }
    }
}

impl From<&benchmark_types::config::DockerConfig> for DockerConfig {
    fn from(cfg: &benchmark_types::config::DockerConfig) -> Self {
        Self {
            image: cfg.image.clone(),
            memory: cfg.memory.clone(),
            timeout: cfg.timeout as u64,
            pull_timeout: cfg.pull_timeout as u64,
            work_dir: cfg.work_dir.clone(),
            // Not `environment_map()`: the container also needs the built-in defaults,
            // such as OPENAI_BASE_URL, so that a run with no `docker.environment` at all
            // can still reach a model server on the host.
            environment: cfg.environment_with_defaults(),
            per_command_timeout: cfg.per_command_timeout,
            dependency_mirror: DependencyMirror::from_config(&cfg.dependency_mirror),
            agent_image: None,
            httpbin: None,
        }
    }
}

impl DockerConfig {
    /// Path to the Docker image.
    pub fn image(&self) -> &str {
        &self.image
    }

    /// Memory limit string (e.g., "2g").
    pub fn memory(&self) -> &str {
        &self.memory
    }

    /// Global timeout in seconds.
    pub fn timeout(&self) -> u64 {
        self.timeout
    }

    /// Seconds allowed for pulling an image that is not present locally.
    pub fn pull_timeout(&self) -> u64 {
        self.pull_timeout
    }

    /// Working directory inside the container.
    pub fn work_dir(&self) -> &str {
        &self.work_dir
    }

    /// Environment variables passed to the container.
    pub fn environment(&self) -> &HashMap<String, String> {
        &self.environment
    }

    /// Per-command timeout in seconds.
    pub fn per_command_timeout(&self) -> u32 {
        self.per_command_timeout
    }

    /// Updates environment variables with the model name.
    /// Sets ANTHROPIC_MODEL and all ANTHROPIC_DEFAULT_*_MODEL variables.
    pub fn update_model_environment(&mut self, model_name: &str) {
        if let Some(v) = self.environment.get_mut("ANTHROPIC_MODEL") {
            *v = model_name.to_string();
        }
        if let Some(v) = self.environment.get_mut("ANTHROPIC_DEFAULT_HAIKU_MODEL") {
            *v = model_name.to_string();
        }
        if let Some(v) = self.environment.get_mut("ANTHROPIC_DEFAULT_OPUS_MODEL") {
            *v = model_name.to_string();
        }
        if let Some(v) = self.environment.get_mut("ANTHROPIC_DEFAULT_SONNET_MODEL") {
            *v = model_name.to_string();
        }
    }
}

/// Callback type for streaming output lines.
pub type OutputCallback = dyn Fn(&str) + Send + Sync + 'static;

/// Result of a Docker process execution.
#[derive(Debug, Clone)]
pub struct ProcessResult {
    pub exit_code: i32,
    pub output: String,
    pub completed: bool,
    pub container_id: String,
}

impl ProcessResult {
    pub fn is_success(&self) -> bool {
        self.completed && self.exit_code == 0
    }
}

/// Docker client that uses `tokio::process::Command` for async execution
/// with streaming output support.
#[derive(Clone)]
pub struct DockerClient {
    config: DockerConfig,
    /// Result of the dependency-mirror preflight, computed on first use so a suite of N exercises
    /// costs one probe, not N. `Err` is cached too: a mirror that is down stays down, and every
    /// exercise failing to start is worse than the one message. Cloning a client shares nothing —
    /// each construction probes once, which is the granularity runs actually happen at.
    mirror_probe: tokio::sync::OnceCell<Result<(), String>>,
}

impl DockerClient {
    pub fn new(config: DockerConfig) -> Self {
        Self {
            config,
            mirror_probe: tokio::sync::OnceCell::new(),
        }
    }

    /// Start a long-lived container for a multi-command session (SWE-bench Lite: the repo lives
    /// in the image's `/testbed`, so its edits must survive across commands).
    ///
    /// The container runs `sleep infinity`; [`Self::exec_session`] drives it with `docker exec`.
    /// Everything else — image pull, mirror mounts, `--add-host`, memory, env — is applied at
    /// creation exactly like a one-shot `docker run`.
    #[allow(clippy::too_many_arguments)]
    pub async fn start_session_container(
        &self,
        container_id: &str,
        image: &str,
        host_dir: &str,
        work_dir: &str,
        enable_pi_volume: bool,
        cancellation: Option<&CancellationToken>,
    ) -> Result<(), anyhow::Error> {
        if cancellation.is_some_and(|t| t.is_cancelled()) {
            return Err(anyhow!(
                "session cancelled before container {container_id} started"
            ));
        }
        // Create the mount directories on the host first, as `docker run` expects (Docker creates
        // a missing bind source as root, which the runner user cannot write).
        let _ = std::fs::create_dir_all(std::path::Path::new(host_dir).join(".claude"));
        if enable_pi_volume {
            let _ = std::fs::create_dir_all(std::path::Path::new(host_dir).join(".pi"));
        }
        if let Some(mirror) = self.config.dependency_mirror.as_ref() {
            let _ = std::fs::create_dir_all(mirror.maven_dir());
        }

        self.ensure_dependency_mirror().await?;
        self.ensure_image_present(image, cancellation).await?;

        let memory = self.config.memory.clone();
        let mut env = self.config.environment.clone();
        // Task images run as root (HOME=/root), while the `.pi`/`.claude` mounts land at
        // `/home/runner` — the same HOME the runner and cluster images set. Without this, pi
        // looks for models.json and writes sessions under /root/.pi and never finds the mount.
        env.insert("HOME".to_string(), "/home/runner".to_string());
        let mut args = build_docker_run_command(&DockerRunArgs {
            container_id,
            image,
            work: work_dir,
            memory: &memory,
            environment: &env,
            host_dir,
            enable_pi_volume,
            mirror: self.config.dependency_mirror.as_ref(),
            httpbin: self.config.httpbin.as_ref(),
            command: &["sleep", "infinity"],
        });
        // `-d`: detach, so the container stays up for the session's later execs.
        args.insert(2, "-d".to_string());

        let mut cmd = Command::new(&args[0]);
        cmd.args(&args[1..])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            // A cancelled session must not wait out a slow start: dropping the future kills
            // the docker CLI child, which would otherwise keep pulling/extracting.
            .kill_on_drop(true);
        let output = tokio::select! {
            biased;
            out = cmd.output() => out.with_context(|| {
                format!("failed to spawn docker run for session container {container_id}")
            })?,
            () = wait_cancelled(cancellation) => {
                // The CLI may have created the container before being killed.
                let _ = Command::new("docker")
                    .args(["rm", "-f", container_id])
                    .output()
                    .await;
                return Err(anyhow!(
                    "session cancelled while starting container {container_id}"
                ));
            }
        };
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(anyhow!(
                "failed to start session container {container_id}: {stderr}"
            ));
        }
        debug!("Started session container {container_id} from image {image} (host dir {host_dir})");

        // A pi run needs the agent CLI in a task image that does not carry it. Inject it from
        // the agent image the same way the runner image sources `/opt/pi` + `/opt/agent-ext`.
        // `enable_pi_volume` marks the agent phase; the reference baseline never sets it, so the
        // baseline run pays no copy cost.
        if enable_pi_volume {
            if let Some(agent_image) = self
                .config
                .agent_image
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                if let Err(e) = self
                    .inject_agent(container_id, agent_image, cancellation)
                    .await
                {
                    // The container already exists; a failed or cancelled injection must
                    // not leak it (the sandbox's Drop only removes containers it started
                    // successfully).
                    let _ = Command::new("docker")
                        .args(["rm", "-f", container_id])
                        .output()
                        .await;
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// Copy `/opt/pi` + `/opt/agent-ext` from `agent_image` into `container_id` and lay them out
    /// where `pi.rs` looks: `/opt/pi` on PATH and extensions under `/usr/lib/node_modules`.
    async fn inject_agent(
        &self,
        container_id: &str,
        agent_image: &str,
        cancellation: Option<&CancellationToken>,
    ) -> Result<(), anyhow::Error> {
        self.ensure_image_present(agent_image, cancellation).await?;
        if cancellation.is_some_and(|t| t.is_cancelled()) {
            return Err(anyhow!(
                "session cancelled before injecting the agent into {container_id}"
            ));
        }

        let tmp = std::env::temp_dir().join(format!(
            "bench-agent-inject-{}",
            uuid::Uuid::new_v4()
                .to_string()
                .replace('-', "")
                .chars()
                .take(12)
                .collect::<String>()
        ));
        let _ = std::fs::create_dir_all(&tmp);
        let tmp_str = tmp.to_string_lossy().to_string();

        // Extract the agent image's files with a throwaway container (`docker cp` needs a
        // container, not an image).
        let extract_id = docker_output("docker", &["create", agent_image]).await?;
        let extract_id = extract_id.trim().to_string();
        if extract_id.is_empty() {
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(anyhow!(
                "docker create {agent_image} produced no container id"
            ));
        }

        let extracted = async {
            docker_check(
                "docker",
                &[
                    "cp",
                    &format!("{extract_id}:/opt/pi"),
                    &format!("{tmp_str}/pi"),
                ],
            )
            .await?;
            docker_check(
                "docker",
                &[
                    "cp",
                    &format!("{extract_id}:/opt/agent-ext"),
                    &format!("{tmp_str}/agent-ext"),
                ],
            )
            .await?;
            Ok::<(), anyhow::Error>(())
        }
        .await;
        // Clean up the extract container regardless of outcome.
        let _ = docker_check("docker", &["rm", "-f", &extract_id]).await;
        extracted?;

        let copied = async {
            docker_check(
                "docker",
                &[
                    "cp",
                    &format!("{tmp_str}/pi"),
                    &format!("{container_id}:/opt/pi"),
                ],
            )
            .await?;
            docker_check(
                "docker",
                &[
                    "cp",
                    &format!("{tmp_str}/agent-ext"),
                    &format!("{container_id}:/opt/agent-ext"),
                ],
            )
            .await?;
            Ok::<(), anyhow::Error>(())
        }
        .await;
        let _ = std::fs::remove_dir_all(&tmp);
        copied?;

        // Lay the files out exactly as `docker/Dockerfile.runner.debian` does for the shared
        // runner image: pi on PATH and extensions under /usr/lib/node_modules.
        let layout = "ln -sf /opt/pi/pi /usr/local/bin/pi && \
             mkdir -p /usr/lib/node_modules && \
             cp -a /opt/agent-ext/lib/node_modules/. /usr/lib/node_modules/ && \
             cp -a /opt/agent-ext/bin/. /usr/local/bin/";
        docker_check("docker", &["exec", container_id, "sh", "-c", layout])
            .await
            .with_context(|| format!("failed to lay out pi in container {container_id}"))?;
        debug!("Injected pi from {agent_image} into container {container_id}");
        Ok(())
    }

    /// Run one command inside a session container started by [`Self::start_session_container`].
    ///
    /// Environment variables set at container creation are inherited by `docker exec`; only
    /// `extra_env` needs `-e`. The prompt stays a positional argument so it never reaches logs.
    #[allow(clippy::too_many_arguments)]
    pub async fn exec_session(
        &self,
        container_id: &str,
        work_dir: Option<&str>,
        command: &[&str],
        prompt: Option<&str>,
        timeout_seconds: Option<u64>,
        output_callback: Option<std::sync::Arc<OutputCallback>>,
        cancellation: Option<CancellationToken>,
        extra_env: Option<&HashMap<String, String>>,
    ) -> Result<ProcessResult, anyhow::Error> {
        let work = work_dir.unwrap_or(&self.config.work_dir);
        let timeout_secs = timeout_seconds.unwrap_or(self.config.timeout);

        let mut full_command: Vec<String> = vec![
            "docker".to_string(),
            "exec".to_string(),
            "-w".to_string(),
            work.to_string(),
        ];
        if let Some(extra) = extra_env {
            for (key, value) in extra {
                full_command.push("-e".to_string());
                full_command.push(format!("{key}={value}"));
            }
        }
        full_command.push(container_id.to_string());
        for arg in command {
            full_command.push((*arg).to_string());
        }
        if let Some(p) = prompt {
            full_command.push(p.to_string());
        }

        let watchdog = CommandWatchdog::new(container_id, self.config.per_command_timeout);
        let wrapped_callback: std::sync::Arc<dyn Fn(&str) + Send + Sync> =
            if let Some(cb) = output_callback {
                let watchdog = watchdog.clone();
                let cid = container_id.to_string();
                std::sync::Arc::new(move |line: &str| {
                    cb(line);
                    watchdog.forward_line(line, &cid);
                })
            } else {
                std::sync::Arc::new(|_line: &str| {})
            };

        let result = execute_docker_command_v2(
            &full_command,
            container_id,
            timeout_secs,
            &wrapped_callback,
            cancellation,
        )
        .await
        .with_context(|| format!("docker exec failed in session container {container_id}"))?;
        watchdog.close().await;
        Ok(result)
    }

    /// Refuse to start a container when the configured dependency mirror is not usable.
    ///
    /// A no-op unless `docker.dependency_mirror` is active, so an unmirrored run never builds an
    /// HTTP client and never waits.
    async fn ensure_dependency_mirror(&self) -> Result<(), anyhow::Error> {
        let Some(mirror) = self.config.dependency_mirror.as_ref() else {
            return Ok(());
        };
        let outcome = self
            .mirror_probe
            .get_or_init(|| async { mirror.preflight().await })
            .await;
        match outcome {
            Ok(()) => Ok(()),
            Err(why) => Err(anyhow!("dependency mirror is not usable: {why}")),
        }
    }

    /// Updates the model environment variables in the Docker config.
    /// This allows dynamic model selection at runtime.
    pub fn set_model(&mut self, model_name: &str) {
        if !model_name.is_empty() {
            self.config.update_model_environment(model_name);
            tracing::debug!("Updated Docker environment to use model: {}", model_name);
        }
    }

    /// Returns the DockerConfig instance.
    /// Used by agents that need access to configuration (e.g., PiAgent for models.json).
    pub fn get_config(&self) -> &DockerConfig {
        &self.config
    }

    /// Check if Docker is available and running.
    pub async fn is_available(&self) -> bool {
        match Command::new("docker")
            .args(["version", "--format", "{{.Server.Version}}"])
            .output()
            .await
        {
            Ok(output) => output.status.success(),
            Err(e) => {
                error!("Docker is not available: {}", e);
                false
            }
        }
    }

    /// Ensure `image` is present locally, pulling it if it is not.
    ///
    /// `docker run` would pull it too, but then the download is charged against the
    /// run's own timeout — and pulling a 1.4 GB image on a slow link can outlast a whole
    /// benchmark run, so the first run on a new machine failed with a bare timeout.
    /// Pulling here gives the download its own budget (`docker.pull_timeout`) and a log
    /// line that says what is happening.
    ///
    /// An image that is already local costs one `docker image inspect`.
    async fn ensure_image_present(
        &self,
        image: &str,
        cancellation: Option<&CancellationToken>,
    ) -> Result<(), anyhow::Error> {
        if cancellation.is_some_and(|t| t.is_cancelled()) {
            return Err(anyhow!("session cancelled before pulling {image}"));
        }
        let present = Command::new("docker")
            .args(["image", "inspect", "--format", "{{.Id}}", image])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await
            .map(|status| status.success())
            .unwrap_or(false);
        if present {
            return Ok(());
        }

        info!(
            "Image {} is not present locally — pulling it (up to {}s, once per machine)",
            image, self.config.pull_timeout
        );
        let started = std::time::Instant::now();

        // Inherit stdio rather than capturing it: `docker pull` emits megabytes of progress
        // updates, and capturing them would both buffer all of that in memory and hide it
        // from the user, who would otherwise be watching a silent multi-minute wait. The
        // default log filter is `benchmark_core=warn`, so Docker's own progress output is
        // the visible signal at default verbosity; the INFO lines above and below appear
        // with `--verbose`.
        let mut pull = Command::new("docker");
        pull.args(["pull", image]).kill_on_drop(true);
        let status = tokio::select! {
            biased;
            result = timeout(Duration::from_secs(self.config.pull_timeout), pull.status()) => {
                result
                    .map_err(|_| {
                        anyhow!(
                            "Timed out after {}s pulling {}. Pull it manually with `docker pull {}`, \
                             or raise docker.pull_timeout.",
                            self.config.pull_timeout,
                            image,
                            image
                        )
                    })?
                    .with_context(|| format!("Failed to run `docker pull {}`", image))?
            }
            () = wait_cancelled(cancellation) => {
                return Err(anyhow!("session cancelled while pulling {image}"));
            }
        };

        if !status.success() {
            return Err(anyhow!(
                "Failed to pull {} (exit {}). Pull it manually with `docker pull {}` to see \
                 the reason.",
                image,
                status.code().unwrap_or(-1),
                image
            ));
        }

        info!(
            "Pulled {} in {:.1}s",
            image,
            started.elapsed().as_secs_f64()
        );
        Ok(())
    }

    /// Run a command in a Docker container with resource limits, volume mounts,
    /// and streaming output callback.
    ///
    /// This is the main entry point for executing commands inside Docker containers.
    /// It handles:
    /// - Building the docker run command with all flags
    /// - Setting up streaming output via tokio async I/O
    /// - Per-command timeout enforcement via CommandWatchdog
    /// - Container cleanup after execution
    // Public API: these arguments are one options struct short, but collapsing them
    // changes every caller (4 of them) rather than just this file.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_command_with_limits_and_volume(
        &self,
        container_image: Option<&str>,
        work_dir: Option<&str>,
        command: &[&str],
        timeout_seconds: Option<u64>,
        memory_limit: Option<&str>,
        volume_host_dir: Option<&str>,
        cancellation: Option<CancellationToken>,
    ) -> Result<ProcessResult, anyhow::Error> {
        self.run_command_with_limits_and_volume_with_callback(
            container_image,
            work_dir,
            command,
            None, // no prompt
            timeout_seconds,
            memory_limit,
            volume_host_dir,
            None,
            false, // no .pi volume mount for reference agent
            cancellation,
        )
        .await
    }

    /// Run a command in a Docker container with resource limits, volume mounts,
    /// and a streaming output callback.
    ///
    /// `command` — the executable and its arguments (e.g. ["cargo", "test"])
    /// `prompt`   — optional prompt text appended as the last argument for agents.
    ///              Kept separate from command so logs never leak prompts.
    // Public API: these arguments are one options struct short, but collapsing them
    // changes every caller (4 of them) rather than just this file.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_command_with_limits_and_volume_with_callback(
        &self,
        container_image: Option<&str>,
        work_dir: Option<&str>,
        command: &[&str],
        prompt: Option<&str>,
        timeout_seconds: Option<u64>,
        memory_limit: Option<&str>,
        volume_host_dir: Option<&str>,
        output_callback: Option<std::sync::Arc<OutputCallback>>,
        enable_pi_volume: bool,
        cancellation: Option<CancellationToken>,
    ) -> Result<ProcessResult, anyhow::Error> {
        self.run_command_with_limits_and_volume_with_callback_and_env(
            container_image,
            work_dir,
            command,
            prompt,
            timeout_seconds,
            memory_limit,
            volume_host_dir,
            output_callback,
            enable_pi_volume,
            cancellation,
            None,
        )
        .await
    }

    /// Like [`Self::run_command_with_limits_and_volume_with_callback`], but with
    /// additional environment variables layered on top of the configured ones.
    ///
    /// Used by the AoC runner to inject `AOC_VALIDATOR_URL` into the container so
    /// the agent can reach the validator endpoint. Extra vars are merged over the
    /// configured environment (an extra var with a key the config also sets wins).
    #[allow(clippy::too_many_arguments)]
    pub async fn run_command_with_limits_and_volume_with_callback_and_env(
        &self,
        container_image: Option<&str>,
        work_dir: Option<&str>,
        command: &[&str],
        prompt: Option<&str>,
        timeout_seconds: Option<u64>,
        memory_limit: Option<&str>,
        volume_host_dir: Option<&str>,
        output_callback: Option<std::sync::Arc<OutputCallback>>,
        enable_pi_volume: bool,
        cancellation: Option<CancellationToken>,
        extra_env: Option<&HashMap<String, String>>,
    ) -> Result<ProcessResult, anyhow::Error> {
        let image = container_image.unwrap_or(&self.config.image);
        let work = work_dir.unwrap_or(&self.config.work_dir);
        let timeout_secs = timeout_seconds.unwrap_or(self.config.timeout);
        let memory = memory_limit.unwrap_or(&self.config.memory);
        let host_dir = volume_host_dir.map(|s| s.to_string()).unwrap_or_else(|| {
            std::env::current_dir()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| ".".to_string())
        });

        // Generate deterministic container name
        let container_id = format!(
            "bench-{}",
            uuid::Uuid::new_v4()
                .to_string()
                .replace('-', "")
                .chars()
                .take(12)
                .collect::<String>()
        );

        // Create .claude and .pi directories on host before mounting
        // (Java does this too — without it Docker creates them as root,
        //  so the runner user inside the container can't write)
        let claude_dir = std::path::Path::new(&host_dir).join(".claude");
        let _ = std::fs::create_dir_all(&claude_dir);
        if enable_pi_volume {
            let pi_dir = std::path::Path::new(&host_dir).join(".pi");
            let _ = std::fs::create_dir_all(&pi_dir);
        }

        // Same reason as the two above, and checked before anything is acquired: a bind-mounted
        // directory that does not exist yet is created by the daemon as root, and Maven writes its
        // local repository here.
        if let Some(mirror) = self.config.dependency_mirror.as_ref() {
            let _ = std::fs::create_dir_all(mirror.maven_dir());
        }

        // Before the image pull and before the run clock: a mirror that is configured but down
        // should cost a startup message, not an exercise.
        self.ensure_dependency_mirror().await?;

        // Acquire the image before the timed run starts: a pull inside `docker run`
        // would be charged against the run's own timeout.
        self.ensure_image_present(image, cancellation.as_ref())
            .await?;

        // Build the command list: base command + optional prompt appended
        let mut exec_args = command.to_vec();
        if let Some(p) = prompt {
            exec_args.push(p);
        }

        // Merge any per-invocation env vars over the configured environment.
        let mut merged_env = self.config.environment.clone();
        if let Some(extra) = extra_env {
            for (k, v) in extra {
                merged_env.insert(k.clone(), v.clone());
            }
        }

        // Build docker command for execution
        let full_command = build_docker_run_command(&DockerRunArgs {
            container_id: &container_id,
            image,
            work,
            memory,
            environment: &merged_env,
            host_dir: &host_dir,
            enable_pi_volume,
            mirror: self.config.dependency_mirror.as_ref(),
            httpbin: self.config.httpbin.as_ref(),
            command: &exec_args,
        });

        // Log only the command — never leak prompts
        let log_command = build_docker_run_command(&DockerRunArgs {
            container_id: &container_id,
            image,
            work,
            memory,
            environment: &merged_env,
            host_dir: &host_dir,
            enable_pi_volume,
            mirror: self.config.dependency_mirror.as_ref(),
            httpbin: self.config.httpbin.as_ref(),
            command,
        });

        debug!(
            "Executing with memory limit {} and volume {}:/workspace: {}",
            memory,
            host_dir,
            log_command.join(" ")
        );

        // Create the command watchdog for per-command timeout enforcement.
        let watchdog = CommandWatchdog::new(&container_id, self.config.per_command_timeout);

        // Wrap the output callback so the stream parser can intercept tool call boundaries.
        let container_id_for_watchdog = container_id.clone();
        let wrapped_callback: std::sync::Arc<dyn Fn(&str) + Send + Sync> =
            if let Some(cb) = output_callback {
                let watchdog = watchdog.clone();
                let cid = container_id_for_watchdog.clone();
                std::sync::Arc::new(move |line: &str| {
                    cb(line);
                    watchdog.forward_line(line, &cid);
                })
            } else {
                std::sync::Arc::new(|_line: &str| {})
            };

        // Execute the docker command asynchronously
        let result = execute_docker_command_v2(
            &full_command,
            &container_id,
            timeout_secs,
            &wrapped_callback,
            cancellation,
        )
        .await
        .with_context(|| format!("Docker command failed: {}", log_command.join(" ")))?;

        // Always clean up the container
        cleanup_container(&container_id).await;

        // Shut down the watchdog so any pending timers are cancelled.
        watchdog.close().await;

        if !result.is_success() {
            let output_preview = if result.output.len() > 500 {
                format!(
                    "{}...[truncated]",
                    crate::safe_truncate(&result.output, 500)
                )
            } else {
                result.output.clone()
            };
            error!(
                "Docker command failed with exit code {}\n\
                 Command: {}\n\
                 Work dir: {}\n\
                 Output (first 500 chars): {}",
                result.exit_code,
                log_command.join(" "),
                work,
                output_preview
            );
        }

        Ok(result)
    }

    /// Clean up all Docker containers created by this runner (bench-* prefix).
    /// Called on shutdown to prevent orphaned containers.
    pub async fn cleanup_all_containers(&self) {
        info!("Cleaning up all benchmark Docker containers...");
        let mut cmd = Command::new("docker");
        cmd.args(["ps", "-q", "--filter", "name=bench-"]);

        match timeout(Duration::from_secs(30), cmd.output()).await {
            Ok(Ok(output)) => {
                let container_ids = String::from_utf8_lossy(&output.stdout);
                for container_id in container_ids.lines() {
                    let container_id = container_id.trim();
                    if !container_id.is_empty() {
                        info!("Removing container: {}", container_id);
                        cleanup_container(container_id).await;
                    }
                }
            }
            Ok(Err(e)) => {
                warn!("Failed to list containers for cleanup: {}", e);
            }
            Err(_) => {
                warn!("Timeout listing containers for cleanup");
            }
        }
    }
}

/// Everything `docker run` needs for one execution, already resolved to concrete values.
///
/// Grouped because `image`, `work`, `memory` and `host_dir` were four adjacent `&str`
/// parameters, and reordering them is silent breakage rather than a compile error.
struct DockerRunArgs<'a> {
    container_id: &'a str,
    image: &'a str,
    work: &'a str,
    memory: &'a str,
    environment: &'a HashMap<String, String>,
    host_dir: &'a str,
    enable_pi_volume: bool,
    /// `Some` adds the mirror's variable and its two mounts. Kept as one option rather than three
    /// loose parameters so the trio cannot be half-applied.
    mirror: Option<&'a DependencyMirror>,
    /// `Some` adds `--add-host <host>:<address>` for the pinned httpbin stand-in.
    httpbin: Option<&'a crate::httpbin::HttpbinMapping>,
    command: &'a [&'a str],
}

/// Build the docker run command arguments.
fn build_docker_run_command(args: &DockerRunArgs<'_>) -> Vec<String> {
    let DockerRunArgs {
        container_id,
        image,
        work,
        memory,
        environment,
        host_dir,
        enable_pi_volume,
        mirror,
        httpbin,
        command,
    } = *args;
    let mut full_command = Vec::with_capacity(32);
    full_command.push("docker".to_string());
    full_command.push("run".to_string());
    full_command.push("--name".to_string());
    full_command.push(container_id.to_string());
    // Note: not using --rm flag because it doesn't work properly when the
    // docker CLI process is killed (e.g., on timeout). We explicitly clean up
    // after execution instead.
    full_command.push("-w".to_string());
    full_command.push(work.to_string());
    full_command.push("-m".to_string());
    full_command.push(memory.to_string());

    // Add environment variables
    for (key, value) in environment {
        full_command.push("-e".to_string());
        full_command.push(format!("{}={}", key, value));
    }

    // Volume mounts
    full_command.push("-v".to_string());
    full_command.push(format!("{}:/workspace", host_dir));
    full_command.push("-v".to_string());
    full_command.push(format!("{}/.claude:/home/runner/.claude", host_dir));
    if enable_pi_volume {
        full_command.push("-v".to_string());
        full_command.push(format!("{}/.pi:/home/runner/.pi", host_dir));
    }

    if let Some(mirror) = mirror {
        // Emitted after the configured environment on purpose. If a user also set this variable
        // under `docker.environment`, `docker run` keeps the last `-e` it sees, so the mirror
        // block — the thing that actually mounts the files which read it — wins over a stale copy
        // in the environment list rather than being quietly overridden by it.
        full_command.push("-e".to_string());
        full_command.push(format!("{}={}", DependencyMirror::ENV_VAR, mirror.url));

        full_command.push("-v".to_string());
        full_command.push(mirror.init_d_mount());
        full_command.push("-v".to_string());
        full_command.push(mirror.m2_mount());

        // `host.docker.internal` resolves on Docker Desktop but not on a Linux engine, where it
        // has to be asked for. Without this the mirror is configured, mounted, and healthy at
        // probe time, yet unreachable from the one place that uses it — the failure mode this
        // feature would hit on a NAS. Only added when the URL actually names that host.
        if mirror.url.contains("://host.docker.internal") {
            full_command.push("--add-host".to_string());
            full_command.push("host.docker.internal:host-gateway".to_string());
        }
    }

    // Map the SWE-bench tests' httpbin host to the pinned stand-in. Injected always (not
    // category-gated): the stand-in is deployed, and a task that never calls httpbin is
    // unaffected by the mapping. `--add-host` only rewrites name resolution inside the
    // container; the CA trust is already baked into the six psf/requests images.
    if let Some(httpbin) = httpbin {
        full_command.push("--add-host".to_string());
        full_command.push(httpbin.add_host_arg());
    }

    full_command.push(image.to_string());
    for arg in command {
        full_command.push(arg.to_string());
    }

    full_command
}

/// Execute a docker command using tokio::process::Command with async streaming.
/// This version collects output via a channel.
///
/// Includes a container liveness monitor that checks the container every 5s. If the
/// container dies while the docker CLI process hangs (a known Docker issue), the monitor
/// signals an abort so the function doesn't stall. A container that has not started is
/// *not* a death: see [`ContainerState::Pending`].
async fn execute_docker_command_v2(
    full_command: &[String],
    container_id: &str,
    timeout_secs: u64,
    output_callback: &std::sync::Arc<OutputCallback>,
    cancellation: Option<CancellationToken>,
) -> Result<ProcessResult, anyhow::Error> {
    let mut cmd = Command::new(&full_command[0]);
    cmd.args(&full_command[1..]);

    // Merge stderr into stdout (like Java's redirectErrorStream(true))
    // so all output is captured and forwarded through the callback.
    // Close stdin so the agent doesn't wait for interactive input.
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    cmd.stdin(std::process::Stdio::null());

    let mut process = cmd.spawn().with_context(|| {
        format!(
            "Failed to spawn docker process: {}",
            full_command[1..].join(" ")
        )
    })?;

    let pid = process.id().unwrap_or(0);

    let stdout = process
        .stdout
        .take()
        .ok_or_else(|| anyhow!("Failed to take stdout"))?;
    let stderr = process
        .stderr
        .take()
        .ok_or_else(|| anyhow!("Failed to take stderr"))?;

    // Channel for collecting output lines. Use unbounded to prevent
    // deadlocks when agents produce large amounts of output (e.g., pi
    // writing 10MB+ of JSON to stdout). A bounded channel can fill up
    // and block the reader tasks, preventing process cleanup.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();

    let callback_clone = output_callback.clone();

    // Read stdout and forward through callback + watchdog + channel
    let tx_for_stdout = tx.clone();
    let mut stdout_task = tokio::spawn(async move {
        let reader = BufReader::new(stdout);
        let mut lines = reader.lines();
        while let Some(line) = lines.next_line().await.unwrap_or(None) {
            // Forward to callback (which also forwards to watchdog)
            callback_clone(&line);
            // Send to channel for collection
            let _ = tx_for_stdout.send(line.clone());
        }
    });

    // Read stderr and forward through same callback + channel (merged with stdout)
    let tx_for_stderr = tx.clone();
    let callback_clone2 = output_callback.clone();
    let mut stderr_task = tokio::spawn(async move {
        let reader = BufReader::new(stderr);
        let mut lines = reader.lines();
        while let Some(line) = lines.next_line().await.unwrap_or(None) {
            // Forward stderr through callback and channel (merged with stdout)
            callback_clone2(&line);
            let _ = tx_for_stderr.send(line);
        }
    });

    // Container liveness monitor: polls `docker ps` every 5s in parallel with
    // process.wait(). If the container dies but the docker CLI process
    // is stuck (e.g. pipe deadlock), this signals an abort instead of hanging.
    let cid_for_liveness = container_id.to_string();
    let liveness_dead = std::sync::Arc::new(tokio::sync::Notify::new());
    let liveness_dead_clone = liveness_dead.clone();
    let liveness_task = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            match container_state(&cid_for_liveness).await {
                Ok(state) if state.is_fatal() => {
                    warn!(
                        "Liveness: container {} has exited — signalling abort",
                        cid_for_liveness
                    );
                    liveness_dead_clone.notify_one();
                    return;
                }
                // Alive, or not started yet. `docker run` creates the container only once
                // it has the image, so while a pull is in flight there is no container at
                // all, and a first run on a new machine can spend minutes in that state.
                // Reading that as a death is what used to fail such a run after five
                // seconds; the absolute deadline below is what bounds the wait instead.
                Ok(_) => continue,
                Err(e) => {
                    debug!(
                        "Liveness: could not query container {}: {}",
                        cid_for_liveness, e
                    );
                    continue;
                }
            }
        }
    });

    // Wait for process exit, liveness abort, cancellation, or global timeout.
    // The wait is polled in a loop so the 500ms cancellation check doesn't
    // reset the timeout deadline (the deadline is absolute).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
    let completed = {
        loop {
            tokio::select! {
                biased;
                status_result = process.wait() => {
                    match status_result {
                        Ok(status) => break status.success(),
                        Err(e) => { error!("Process wait error: {}", e); break false }
                    }
                }
                () = liveness_dead.notified() => {
                    warn!("Container {} died — aborting process wait", container_id);
                    break false;
                }
                _ = cancel_poll(&cancellation) => {
                    if cancellation.as_ref().is_some_and(|t| t.is_cancelled()) {
                        warn!(
                            "Session cancelled — killing docker run for container {}",
                            container_id
                        );
                        break false;
                    }
                }
                () = tokio::time::sleep_until(deadline) => {
                    warn!("Process timed out after {} seconds", timeout_secs);
                    break false;
                }
            }
        }
    };
    liveness_task.abort();

    // Kill the process if it didn't complete. Guard each phase with its own
    // timeout so no single failure can stall indefinitely.
    let exit_code = if completed {
        let wait_result = timeout(Duration::from_secs(10), process.wait()).await;
        match wait_result {
            Ok(Ok(status)) => status.code().unwrap_or(0),
            _ => {
                force_kill_container(container_id).await;
                137
            }
        }
    } else {
        // Phase 1: kill the docker CLI process
        let _ = timeout(Duration::from_secs(5), process.kill()).await;
        // Phase 2: force-kill the container directly (more reliable)
        force_kill_container(container_id).await;
        // Phase 3: wait for process to reap, with timeout
        let wait_result = timeout(Duration::from_secs(15), process.wait()).await;
        match wait_result {
            Ok(Ok(status)) => status.code().unwrap_or(137),
            _ => {
                error!("Process pid={} did not exit after kill+rm", pid);
                137
            }
        }
    };

    // Wait for reader tasks to finish (with timeout, in case pipes won't close).
    // Keep the handles alive so we can abort them: a grandchild process
    // inheriting our stdout pipe can keep a reader stuck at EOF forever, and
    // an un-aborted reader would keep its channel sender alive — making the
    // unbounded recv() drain below block forever (observed hang).
    drop(tx);
    let readers_done = timeout(Duration::from_secs(30), async {
        let _ = tokio::join!(&mut stdout_task, &mut stderr_task);
    })
    .await;
    if readers_done.is_err() {
        warn!("Reader tasks did not finish within 30s (stuck pipe?) — aborting them");
    }
    // No-op for tasks that already finished; drops their sender clones so
    // the drain below terminates.
    stdout_task.abort();
    stderr_task.abort();

    // Collect output from the channel, bounded by a silence window so a
    // leaked sender can never block us forever.
    let output = drain_output(&mut rx).await;

    Ok(ProcessResult {
        exit_code,
        output,
        completed,
        container_id: container_id.to_string(),
    })
}

/// Wait for the next cancellation poll tick. Returns immediately when the
/// token is (already) cancelled; otherwise sleeps 500ms so the caller can
/// re-check process liveness. The 500ms granularity keeps the Docker CLI
/// process responsive to user cancellation without busy-polling.
async fn cancel_poll(cancellation: &Option<CancellationToken>) {
    if cancellation.as_ref().is_some_and(|t| t.is_cancelled()) {
        return;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
}

/// Resolve once the token fires. Never resolves without a token, so it can sit in a
/// `select!` beside a real operation without changing that operation's behaviour.
async fn wait_cancelled(cancellation: Option<&CancellationToken>) {
    loop {
        if cancellation.is_some_and(|t| t.is_cancelled()) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Silence window after which the output drain gives up. Lines arriving more
/// frequently than this are all collected; a longer quiet period means the
/// reader is stuck (pipe held open by a grandchild) or the senders are gone
/// — either way, blocking longer would only hide the real problem.
const OUTPUT_DRAIN_SILENCE: Duration = Duration::from_millis(500);

/// Drain buffered output lines from the channel into a single string,
/// bounded by a short silence window. Unlike `while let Some(l) = rx.recv()`,
/// this cannot block forever: `recv()` only returns `None` once every sender
/// is dropped, and a reader task stuck on a pipe that never reaches EOF
/// keeps its sender alive indefinitely.
async fn drain_output(rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>) -> String {
    let mut output = String::new();
    while let Some(line) = timeout(OUTPUT_DRAIN_SILENCE, rx.recv())
        .await
        .unwrap_or(None)
    {
        output.push_str(&line);
        output.push('\n');
    }
    output
}

/// The existence and running state of a container, as far as the liveness monitor cares.
///
/// `Stopped` and `Pending` must not be conflated. `docker run` creates the container only
/// after it has the image, so while the image is being pulled there is no container at
/// all — and a first run on a new machine can spend minutes in that state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContainerState {
    /// The container exists and is alive. `paused` counts: it is still running, just
    /// frozen, and killing it would be wrong.
    Running,
    /// The container exists but is not running, so it has genuinely exited or died.
    Stopped,
    /// The container has not started: either it does not exist yet (`docker run` is still
    /// pulling the image) or it has just been created and is about to start. Neither is a
    /// death, so the monitor keeps waiting until the deadline.
    Pending,
}

impl ContainerState {
    /// Whether this state means the container will never produce a result, so the run
    /// should be aborted rather than waited out. Only `Stopped` qualifies — `Pending` is
    /// "not started yet", which a first run can be in for minutes while the image
    /// downloads. Pinned by a test so the monitor cannot quietly lose its reason to exist.
    fn is_fatal(self) -> bool {
        matches!(self, Self::Stopped)
    }
}

/// Classify the `{{.State}}` output of `docker ps`. Split out from the command so the
/// mapping is unit-testable without a Docker daemon.
fn classify_container_state(state: &str) -> ContainerState {
    match state.trim() {
        "running" | "paused" => ContainerState::Running,
        // `created` is the brief window between create and start; treating it as a death
        // would abort a run that is about to begin.
        "" | "created" => ContainerState::Pending,
        _ => ContainerState::Stopped,
    }
}

/// Query whether a container is running, stopped, or has not started yet.
///
/// Uses `docker ps` rather than `docker inspect` because existence is then reported
/// through stdout instead of an error message, so this does not depend on the wording (or
/// the locale) of the CLI's errors.
async fn container_state(container_id: &str) -> Result<ContainerState, anyhow::Error> {
    let output = Command::new("docker")
        .args([
            "ps",
            "-a",
            "--filter",
            // Anchored so a longer name that merely starts with this one can't match.
            &format!("name=^{}$", container_id),
            "--format",
            "{{.State}}",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .await?;

    if !output.status.success() {
        return Err(anyhow!(
            "docker ps failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    Ok(classify_container_state(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

/// Force-kill a Docker container by name using `docker rm -f`.
/// More reliable than killing the CLI process when the CLI itself is stuck.
async fn force_kill_container(container_id: &str) {
    let mut kill_cmd = tokio::process::Command::new("docker");
    kill_cmd.args(["rm", "-f", container_id]);
    kill_cmd.stdout(std::process::Stdio::null());
    kill_cmd.stderr(std::process::Stdio::null());
    match timeout(Duration::from_secs(10), kill_cmd.output()).await {
        Ok(Ok(o)) if o.status.success() => info!("Force-killed container: {}", container_id),
        Ok(Ok(o)) => warn!(
            "docker rm -f {} exited with {}",
            container_id,
            o.status.code().unwrap_or(-1)
        ),
        Ok(Err(e)) => warn!("Failed to force-kill container {}: {}", container_id, e),
        Err(_) => warn!("Timeout force-killing container {}", container_id),
    }
}

/// Clean up a Docker container by name.
async fn cleanup_container(container_name: &str) {
    let mut cmd = Command::new("docker");
    cmd.args(["rm", "-f", container_name]);

    match timeout(Duration::from_secs(30), cmd.output()).await {
        Ok(Ok(output)) => {
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                warn!("Failed to cleanup container {}: {}", container_name, stderr);
            }
        }
        Ok(Err(e)) => {
            warn!("Failed to cleanup container {}: {}", container_name, e);
        }
        Err(_) => {
            warn!("Cleanup timeout for container {}, forcing", container_name);
            let mut kill_cmd = Command::new("docker");
            kill_cmd.args(["rm", "-f", container_name]);
            let _ = kill_cmd.output().await;
        }
    }
}

// =============================================================================
// Tests
// =============================================================================

/// Run a docker CLI command and return its stdout, failing on a non-zero status.
async fn docker_output(program: &str, args: &[&str]) -> Result<String, anyhow::Error> {
    let output = Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .with_context(|| format!("failed to spawn {program} {}", args.join(" ")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!("{program} {} failed: {stderr}", args.join(" ")));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Run a docker CLI command and fail on a non-zero status (no output returned).
async fn docker_check(program: &str, args: &[&str]) -> Result<(), anyhow::Error> {
    docker_output(program, args).await.map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use benchmark_types::cancellation::CancellationToken;

    /// Regression: a missing container is not a dead container.
    ///
    /// `docker run` creates the container only after it has the image, so while the image
    /// is being pulled there is no container at all — for minutes, on a 1.4 GB image. The
    /// liveness monitor used to read "no such container" as a death and abort at its
    /// first poll (5s), so the first run on a machine without the image failed almost
    /// immediately.
    ///
    /// The command here outlives that first poll, which is the point of the test: before
    /// the fix this came back with exit code 137 (killed) instead of 0.
    #[tokio::test]
    async fn a_container_that_has_not_started_does_not_abort_the_run() {
        let token = CancellationToken::new(); // never cancelled
        let callback: std::sync::Arc<OutputCallback> = std::sync::Arc::new(|_| {});

        let result = tokio::time::timeout(
            Duration::from_secs(30),
            execute_docker_command_v2(
                // Outlives one 5s liveness poll, so the poll definitely runs.
                &["sleep".to_string(), "6".to_string()],
                "bench-liveness-no-such-container",
                20,
                &callback,
                Some(token),
            ),
        )
        .await
        .expect("the run must not hang")
        .expect("the kill path must not return Err");

        assert!(
            result.completed,
            "a container that has not started yet must not be treated as dead"
        );
        assert_eq!(result.exit_code, 0, "sleep 6 should exit cleanly");
    }

    /// The container environment that `pi` and `claude` read must come from
    /// `environment_with_defaults()`, or a run with no `docker.environment` would have no
    /// endpoint at all. This guards the wiring at the single conversion point.
    #[test]
    fn converting_the_config_applies_the_container_environment_defaults() {
        let types_config = benchmark_types::config::DockerConfig::default();
        let config = DockerConfig::from(&types_config);

        assert_eq!(
            config
                .environment()
                .get("OPENAI_BASE_URL")
                .map(String::as_str),
            Some("http://host.docker.internal:8080/v1")
        );
    }

    /// The environment that reaches `docker run -e` is the one with the defaults filled in,
    /// so `OPENAI_BASE_URL` is present even when the user configured no environment.
    #[test]
    fn the_run_command_carries_the_default_container_environment() {
        let types_config = benchmark_types::config::DockerConfig::default();
        let config = DockerConfig::from(&types_config);

        let args = build_docker_run_command(&DockerRunArgs {
            container_id: "bench-abc123",
            image: &config.image,
            work: &config.work_dir,
            memory: &config.memory,
            environment: &config.environment,
            host_dir: "/tmp/host",
            enable_pi_volume: false,
            mirror: None,
            httpbin: None,
            command: &["cargo", "test"],
        });

        assert!(
            args.windows(2).any(|pair| pair[0] == "-e"
                && pair[1] == "OPENAI_BASE_URL=http://host.docker.internal:8080/v1"),
            "docker run must carry the default endpoint, got: {args:?}"
        );
    }

    #[test]
    fn container_state_classification_covers_the_docker_states() {
        // Not yet started. `docker ps` prints nothing for a name it does not know, and
        // `created` is the brief window before the container is started.
        assert_eq!(classify_container_state(""), ContainerState::Pending);
        assert_eq!(classify_container_state("  \n"), ContainerState::Pending);
        assert_eq!(classify_container_state("created"), ContainerState::Pending);

        // Alive. `paused` is still alive — killing it as if it had exited would be wrong.
        assert_eq!(classify_container_state("running"), ContainerState::Running);
        assert_eq!(classify_container_state("paused"), ContainerState::Running);

        // Exists but not running: a real death.
        assert_eq!(classify_container_state("exited"), ContainerState::Stopped);
        assert_eq!(classify_container_state("dead"), ContainerState::Stopped);
        assert_eq!(
            classify_container_state("removing"),
            ContainerState::Stopped
        );

        // The policy the liveness monitor acts on, pinned independently of the mapping:
        // only a container that has genuinely stopped ends the run early.
        assert!(ContainerState::Stopped.is_fatal());
        assert!(!ContainerState::Running.is_fatal());
        assert!(!ContainerState::Pending.is_fatal());
    }

    /// Regression: a cancelled session must abort an in-flight Docker run
    /// promptly instead of waiting out the (default 3600s) container timeout.
    /// Runs `sleep 999` as the "container process"; docker CLI calls fail
    /// harmlessly (no daemon needed) — only the process lifecycle matters.
    #[tokio::test]
    async fn pre_cancelled_token_aborts_docker_run_promptly() {
        let token = CancellationToken::new();
        token.cancel();

        let callback: std::sync::Arc<OutputCallback> = std::sync::Arc::new(|_| {});

        let started = std::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            execute_docker_command_v2(
                &["sleep".to_string(), "999".to_string()],
                "bench-cancel-test",
                3600,
                &callback,
                Some(token),
            ),
        )
        .await
        .expect("cancellation must return promptly, not wait for the timeout")
        .expect("kill path must not return Err");

        assert!(!result.completed, "cancelled run must not report completed");
        assert_eq!(result.exit_code, 137, "process should be killed (SIGKILL)");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "abort must happen well before the 3600s timeout"
        );
    }

    /// A cancelled session must not start (or pull) a container: start_session_container
    /// returns promptly with an error and never invokes docker.
    #[tokio::test]
    async fn pre_cancelled_token_does_not_start_session_container() {
        let token = CancellationToken::new();
        token.cancel();
        let types_config = benchmark_types::config::DockerConfig::default();
        let client = DockerClient::new(DockerConfig::from(&types_config));

        let started = std::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            client.start_session_container(
                "bench-cancel-start-test",
                "does-not-exist:latest",
                "/tmp/host",
                "/testbed",
                true,
                Some(&token),
            ),
        )
        .await
        .expect("cancellation must return promptly");
        assert!(result.is_err(), "cancelled start must not succeed");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    /// Guard against regressions in the wait-loop refactor: the timeout arm
    /// must still fire when no cancellation occurs.
    #[tokio::test]
    async fn timeout_still_fires_when_not_cancelled() {
        let token = CancellationToken::new(); // never cancelled
        let callback: std::sync::Arc<OutputCallback> = std::sync::Arc::new(|_| {});

        let started = std::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            execute_docker_command_v2(
                &["sleep".to_string(), "999".to_string()],
                "bench-timeout-test",
                1, // 1s container timeout
                &callback,
                Some(token),
            ),
        )
        .await
        .expect("timeout must fire")
        .expect("kill path must not return Err");

        assert!(!result.completed);
        assert_eq!(result.exit_code, 137);
        assert!(
            started.elapsed() >= Duration::from_millis(900),
            "timeout should take ~1s, not abort instantly"
        );
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    /// A normal short command must still complete with a (non-cancelled)
    /// token attached — no false aborts.
    #[tokio::test]
    async fn short_command_completes_with_token_attached() {
        let token = CancellationToken::new(); // never cancelled
        let callback: std::sync::Arc<OutputCallback> = std::sync::Arc::new(|_| {});

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            execute_docker_command_v2(
                &["echo".to_string(), "hi".to_string()],
                "bench-echo-test",
                3600,
                &callback,
                Some(token),
            ),
        )
        .await
        .expect("echo should complete")
        .expect("echo must not return Err");

        assert!(result.completed);
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.output.trim(), "hi");
    }

    /// Drain all buffered output lines into a single string, bounded by a
    /// short silence window. Unlike the raw `rx.recv()` loop, this cannot
    /// block forever when a sender survives (a pipe held open by a grandchild
    /// process keeps a reader task — and thus its channel sender — alive).
    #[tokio::test]
    async fn drain_output_returns_all_lines_when_senders_dropped() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        for i in 0..3 {
            tx.send(format!("line{i}")).unwrap();
        }
        drop(tx); // all senders gone → recv() returns None after draining

        let output = drain_output(&mut rx).await;
        assert_eq!(output, "line0\nline1\nline2\n");
    }

    /// Regression for the reported hang: a sender that stays alive (leaked
    /// reader task) with no new lines must NOT block the drain forever.
    #[tokio::test]
    async fn drain_output_is_bounded_when_sender_survives() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        tx.send("buffered".to_string()).unwrap();
        // Keep `tx` alive — simulates a reader stuck on a pipe that never
        // reaches EOF. The old `while let Some(l) = rx.recv().await` loop
        // hung here indefinitely.
        let _kept_alive = tx;

        let started = std::time::Instant::now();
        let output = drain_output(&mut rx).await;
        assert_eq!(output, "buffered\n");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "drain must give up after a short silence, not block forever"
        );
    }

    /// Lines arriving continuously must all be collected — the silence
    /// window must not truncate an in-progress stream.
    #[tokio::test]
    async fn drain_output_collects_continuous_stream() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let sender = tokio::spawn(async move {
            for i in 0..20 {
                tx.send(format!("line{i}")).unwrap();
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            drop(tx);
        });

        let output = drain_output(&mut rx).await;
        sender.await.unwrap();

        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(lines.len(), 20, "all 20 lines must be collected");
        assert_eq!(lines[0], "line0");
        assert_eq!(lines[19], "line19");
    }

    // --------------------------------------------------------------------- dependency mirror

    /// The client-side shape of `docker.dependency_mirror`, built the way `From` builds it so the
    /// tests exercise the same activation rules as a real run.
    fn mirror_for(url: &str, enabled: bool) -> DependencyMirror {
        let cfg = benchmark_types::config::DependencyMirrorConfig {
            enabled,
            url: url.to_string(),
            assets_dir: Some(PathBuf::from("/opt/dep-proxy")),
            ..Default::default()
        };
        mirror_built_from(&cfg)
    }

    /// `..Default::default()` everywhere a config literal is built in these tests, so a future
    /// field on `DependencyMirrorConfig` cannot silently be left unset in one of them.
    fn mirror_built_from(
        cfg: &benchmark_types::config::DependencyMirrorConfig,
    ) -> DependencyMirror {
        DependencyMirror::from_config(cfg).expect("an enabled mirror with a url is active")
    }

    fn run_args_with(mirror: Option<&DependencyMirror>) -> Vec<String> {
        let config = DockerConfig::from(&benchmark_types::config::DockerConfig::default());
        build_docker_run_command(&DockerRunArgs {
            container_id: "bench-abc123",
            image: &config.image,
            work: &config.work_dir,
            memory: &config.memory,
            environment: &config.environment,
            host_dir: "/tmp/host",
            enable_pi_volume: false,
            mirror,
            httpbin: None,
            command: &["./gradlew", "test"],
        })
    }

    fn values_after(args: &[String], flag: &str) -> Vec<String> {
        args.windows(2)
            .filter(|p| p[0] == flag)
            .map(|p| p[1].clone())
            .collect()
    }

    /// An active mirror reaches a container as one variable and two mounts, and nothing more.
    #[test]
    fn an_active_dependency_mirror_adds_its_variable_and_both_mounts() {
        let mirror = mirror_for("http://192.168.1.50:8088/maven2", true);
        let args = run_args_with(Some(&mirror));

        assert!(
            values_after(&args, "-e")
                .iter()
                .any(|e| e == "LLMB_DEP_MIRROR_URL=http://192.168.1.50:8088/maven2"),
            "the mirror must be announced to the container, got: {args:?}"
        );

        let mounts = values_after(&args, "-v");
        assert!(
            mounts.contains(&"/opt/dep-proxy/gradle/init.d:/home/runner/.gradle/init.d:ro".into()),
            "Gradle must find the init script: {mounts:?}"
        );
        assert!(
            mounts.contains(&"/opt/dep-proxy/maven:/home/runner/.m2".to_string()),
            "Maven must find settings.xml: {mounts:?}"
        );
    }

    /// `docker run -v` treats a non-absolute source as a named volume and rejects the path, so
    /// every mount this feature emits has to be absolute — including the default, which is written
    /// relative to the repo.
    #[test]
    fn the_asset_mounts_are_always_absolute() {
        // The default, and a relative override, are both resolved against the working directory.
        for configured in [None, Some("dependency-proxy"), Some("./dependency-proxy")] {
            let mirror = mirror_built_from(&benchmark_types::config::DependencyMirrorConfig {
                enabled: true,
                url: "http://127.0.0.1:8088/maven2".to_string(),
                assets_dir: configured.map(PathBuf::from),
                ..Default::default()
            });
            let joined = format!("{} {}", mirror.init_d_mount(), mirror.m2_mount());
            assert!(
                mirror.init_d_mount().starts_with('/') && mirror.m2_mount().starts_with('/'),
                "the daemon would read {joined} as a volume name, not a host directory"
            );
            assert!(
                mirror
                    .init_d_mount()
                    .contains("dependency-proxy/gradle/init.d"),
                "resolved from the working directory, got: {}",
                mirror.init_d_mount()
            );
        }

        // An absolute override is passed through, not re-rooted.
        let absolute = mirror_built_from(&benchmark_types::config::DependencyMirrorConfig {
            enabled: true,
            url: "http://127.0.0.1:8088/maven2".to_string(),
            assets_dir: Some(PathBuf::from("/opt/dep-proxy")),
            ..Default::default()
        });
        assert!(
            absolute
                .init_d_mount()
                .starts_with("/opt/dep-proxy/gradle/init.d"),
            "got: {}",
            absolute.init_d_mount()
        );
    }

    /// Read-only where the tools only read, writable where Maven writes. Mounting `~/.m2` read-
    /// only would fail a build in a way that looks like a Maven bug rather than a mount bug.
    #[test]
    fn the_init_scripts_are_read_only_and_the_maven_repo_is_not() {
        let mirror = mirror_for("http://192.168.1.50:8088/maven2", true);
        let mounts = values_after(&run_args_with(Some(&mirror)), "-v");

        assert!(mounts
            .iter()
            .any(|m| m.ends_with("/home/runner/.gradle/init.d:ro")));
        assert!(
            mounts.iter().any(|m| m.ends_with(":/home/runner/.m2")),
            "~/.m2 must stay writable: Maven keeps its local repository there: {mounts:?}"
        );
        assert!(!mounts.iter().any(|m| m.ends_with("/home/runner/.m2:ro")));
    }

    /// With no mirror configured the command must be exactly what it was before this feature
    /// existed: a mirrored run has to be a decision in config, never a surprise.
    #[test]
    fn an_inactive_dependency_mirror_changes_nothing_about_the_container() {
        let joined = run_args_with(None).join(" ");

        assert!(!joined.contains("LLMB_DEP_MIRROR_URL"), "{joined}");
        assert!(!joined.contains("/home/runner/.m2"), "{joined}");
        assert!(!joined.contains("/.gradle/init.d"), "{joined}");
        assert!(!joined.contains("--add-host"), "{joined}");
    }

    /// `host.docker.internal` is built in on Docker Desktop and absent on a Linux engine, where it
    /// only resolves if asked for. Pointing at a LAN address must not add the flag.
    #[test]
    fn only_a_host_docker_internal_url_asks_for_the_gateway_host_entry() {
        let via_host = mirror_for("http://host.docker.internal:8088/maven2", true);
        let args = run_args_with(Some(&via_host));
        assert!(
            values_after(&args, "--add-host")
                .contains(&"host.docker.internal:host-gateway".to_string()),
            "a Linux engine cannot resolve host.docker.internal without this: {args:?}"
        );

        let via_lan = mirror_for("http://192.168.1.50:8088/maven2", true);
        assert!(
            !run_args_with(Some(&via_lan)).contains(&"--add-host".to_string()),
            "an explicit address needs no host entry"
        );
    }

    #[test]
    fn httpbin_mapping_adds_one_add_host_flag_before_the_image() {
        let config = DockerConfig::from(&benchmark_types::config::DockerConfig::default());
        let mapping = crate::httpbin::HttpbinMapping {
            host: "httpbin.org".to_string(),
            address: "192.168.112.98".to_string(),
        };
        let args = build_docker_run_command(&DockerRunArgs {
            container_id: "bench-abc123",
            image: &config.image,
            work: &config.work_dir,
            memory: &config.memory,
            environment: &config.environment,
            host_dir: "/tmp/host",
            enable_pi_volume: false,
            mirror: None,
            httpbin: Some(&mapping),
            command: &["cargo", "test"],
        });
        assert!(
            args.windows(2)
                .any(|p| p[0] == "--add-host" && p[1] == "httpbin.org:192.168.112.98"),
            "{args:?}"
        );
        let image_index = args
            .iter()
            .position(|a| a == &config.image)
            .expect("image present");
        let flag_index = args
            .iter()
            .position(|a| a == "--add-host")
            .expect("flag present");
        assert!(
            flag_index < image_index,
            "--add-host is a docker-run flag, not a container argument"
        );

        assert!(
            !run_args_with(None).contains(&"--add-host".to_string()),
            "with no mapping the command is unchanged"
        );
    }

    #[test]
    fn an_enabled_mirror_without_a_url_never_becomes_a_mount() {
        let no_url = benchmark_types::config::DependencyMirrorConfig {
            enabled: true,
            url: "   ".to_string(),
            ..Default::default()
        };
        assert!(
            DependencyMirror::from_config(&no_url).is_none(),
            "a url-less block is off for container construction, exactly as Config::validate says"
        );

        let disabled = benchmark_types::config::DependencyMirrorConfig {
            enabled: false,
            url: "http://host.docker.internal:8088/maven2".to_string(),
            ..Default::default()
        };
        assert!(DependencyMirror::from_config(&disabled).is_none());
    }

    /// The value handed to the tools is a repository URL while the liveness endpoint sits at the
    /// origin, so config can say `/maven2` and still be probed.
    #[test]
    fn the_liveness_probe_drops_the_repository_path() {
        assert_eq!(
            mirror_for("http://192.168.1.50:8088/maven2", true).probe_url,
            "http://192.168.1.50:8088/healthz"
        );
        assert_eq!(
            mirror_for("http://192.168.1.50:8088/maven2/", true).url,
            "http://192.168.1.50:8088/maven2",
            "a trailing slash in config would otherwise reach the tools as `maven2//org/...`"
        );
    }

    /// The bug this pins: `host.docker.internal` is injected into *containers* and does not resolve
    /// on the host, but the probe runs in the harness process on the host. Probing it verbatim
    /// refused every run while the mirror sat there healthy and reachable.
    #[test]
    fn a_container_only_hostname_is_probed_over_loopback() {
        for container_host in ["host.docker.internal", "gateway.docker.internal"] {
            let mirror = mirror_for(&format!("http://{container_host}:8088/maven2"), true);
            assert_eq!(
                mirror.probe_url, "http://127.0.0.1:8088/healthz",
                "a port a container reaches on this machine is published on this machine's loopback too"
            );
            assert!(
                mirror.uses_container_only_host(),
                "{container_host} must read as container-only, so a failure can explain the swap"
            );
            // What the tools are told must stay the container-facing name.
            assert_eq!(mirror.url, format!("http://{container_host}:8088/maven2"));
        }
    }

    /// Only the Docker-injected names get rewritten. Rewriting a real host would send the probe to
    /// somewhere else entirely, and `localhost` already resolves from here.
    #[test]
    fn a_real_host_is_probed_where_it_lives() {
        for url in [
            "http://192.168.1.50:8088/maven2",
            "http://nas.internal:8088/maven2",
            "http://localhost:8088/maven2",
        ] {
            let mirror = mirror_for(url, true);
            assert_eq!(
                mirror.probe_url,
                format!("{}/healthz", url.trim_end_matches("/maven2")),
                "{url} names a host the harness can resolve"
            );
            assert!(!mirror.uses_container_only_host());
        }
    }

    #[test]
    fn an_explicit_probe_url_wins_and_a_blank_one_does_not() {
        let explicit = mirror_built_from(&benchmark_types::config::DependencyMirrorConfig {
            enabled: true,
            url: "http://host.docker.internal:8088/maven2".to_string(),
            probe_url: Some("http://10.0.0.5:9999/healthz".to_string()),
            ..Default::default()
        });
        assert_eq!(explicit.probe_url, "http://10.0.0.5:9999/healthz");
        assert_eq!(
            explicit.url, "http://host.docker.internal:8088/maven2",
            "the override moves the probe, never what the container is told"
        );

        let blank = mirror_built_from(&benchmark_types::config::DependencyMirrorConfig {
            enabled: true,
            url: "http://host.docker.internal:8088/maven2".to_string(),
            probe_url: Some("   ".to_string()),
            ..Default::default()
        });
        assert_eq!(
            blank.probe_url, "http://127.0.0.1:8088/healthz",
            "an empty override must not become 'probe the empty string'"
        );
    }

    /// The variable name is a contract with two files outside this crate. If it drifts, the mounts
    /// still succeed and every build silently resolves from the open internet again.
    #[test]
    fn the_mirror_environment_variable_name_matches_the_client_configs() {
        let proxy_dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dependency-proxy");
        let gradle_init = proxy_dir.join("gradle/init.d/dependency-mirror.gradle");
        let maven_settings = proxy_dir.join("maven/settings.xml");

        for path in [&gradle_init, &maven_settings] {
            let text = std::fs::read_to_string(path).unwrap_or_else(|e| {
                panic!(
                    "{} must exist; dependency-proxy/ is part of this feature: {e}",
                    path.display()
                )
            });
            assert!(
                text.contains(DependencyMirror::ENV_VAR),
                "{} does not read {}, so it would no-op in a mirrored run",
                path.display(),
                DependencyMirror::ENV_VAR
            );
        }
    }

    /// What the preflight refuses without touching the network: the client configs have to exist,
    /// or the container mounts a directory the mirror setup never created.
    #[tokio::test]
    async fn preflight_refuses_a_mirror_whose_configs_are_missing() {
        let missing =
            DependencyMirror::from_config(&benchmark_types::config::DependencyMirrorConfig {
                enabled: true,
                url: "http://127.0.0.1:1/maven2".to_string(),
                assets_dir: Some(PathBuf::from("/nonexistent/dep-proxy")),
                ..Default::default()
            })
            .expect("active");

        let why = missing
            .preflight()
            .await
            .expect_err("a mirror with no init script directory must not pass preflight");
        assert!(
            why.contains("init script directory"),
            "the message must name what is missing, got: {why}"
        );
    }

    /// An unreachable mirror fails with both remedies named, because the alternative is an agent
    /// spending a whole run fighting a dead repository.
    /// A complete `dependency-proxy` layout on disk, so a preflight test fails on the thing it is
    /// testing rather than on missing asset files.
    fn mirror_assets() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("gradle").join("init.d")).unwrap();
        std::fs::create_dir_all(dir.path().join("maven")).unwrap();
        std::fs::write(dir.path().join("maven").join("settings.xml"), "<settings/>").unwrap();
        dir
    }

    #[tokio::test]
    async fn preflight_refuses_an_unreachable_mirror() {
        let dir = mirror_assets();
        let mirror =
            DependencyMirror::from_config(&benchmark_types::config::DependencyMirrorConfig {
                enabled: true,
                // Nothing listens on port 1, so this fails fast rather than hanging the suite.
                url: "http://127.0.0.1:1/maven2".to_string(),
                assets_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            })
            .expect("active");

        let why = mirror
            .preflight()
            .await
            .expect_err("nothing is listening on port 1");
        assert!(
            why.contains("run.sh up") || why.contains("enabled: false"),
            "the message must say what to do about it, got: {why}"
        );
    }

    /// When the substituted probe fails the message has to name the host it actually tried and say
    /// the configured URL was the container-facing one. Without that it reads as "the mirror is
    /// down" next to a `run.sh status` that says healthy — the exact loop this bug put the user in.
    #[tokio::test]
    async fn a_failed_container_host_probe_explains_the_substitution() {
        let dir = mirror_assets();
        let mirror =
            DependencyMirror::from_config(&benchmark_types::config::DependencyMirrorConfig {
                enabled: true,
                // Port 1: unreachable however the host is spelled, and it fails fast.
                url: "http://host.docker.internal:1/maven2".to_string(),
                assets_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            })
            .expect("active");

        let why = mirror.preflight().await.expect_err("nothing on port 1");
        assert!(
            why.contains("http://127.0.0.1:1/healthz") && why.contains("host.docker.internal"),
            "must name both the probe target and the configured url, got: {why}"
        );
        assert!(
            why.contains("probe_url"),
            "must name the escape hatch, got: {why}"
        );
    }

    /// The regression this whole block exists for, against the live setup: the repo's real
    /// `dependency-proxy` assets and the container-facing URL from `config.example.yaml`, probed the
    /// way the harness probes it. It failed with "unreachable" while `run.sh status` reported the
    /// mirror healthy, because the probe used a container-only hostname from the host.
    ///
    /// `#[ignore]`d so CI does not need a running mirror; verify locally with:
    ///     bash dependency-proxy/run.sh up
    ///     cargo test -p benchmark-core --lib -- --ignored dependency_mirror_preflight
    #[tokio::test]
    #[ignore = "requires the dependency mirror running: bash dependency-proxy/run.sh up"]
    async fn dependency_mirror_preflight_passes_against_a_live_mirror() {
        let mirror =
            DependencyMirror::from_config(&benchmark_types::config::DependencyMirrorConfig {
                enabled: true,
                url: "http://host.docker.internal:8088/maven2".to_string(),
                assets_dir: Some(
                    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../dependency-proxy"),
                ),
                ..Default::default()
            })
            .expect("active");

        mirror
            .preflight()
            .await
            .expect("mirror is up (run.sh up) and the probe should reach it over loopback");
    }

    /// A value with no scheme is a config error, not a dead mirror; they need different fixes and
    /// must not share an error message.
    #[tokio::test]
    async fn preflight_calls_out_a_malformed_url() {
        let dir = mirror_assets();
        let mirror =
            DependencyMirror::from_config(&benchmark_types::config::DependencyMirrorConfig {
                enabled: true,
                url: "192.168.1.50:8088/maven2".to_string(),
                assets_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            })
            .expect("active");

        let why = mirror
            .preflight()
            .await
            .expect_err("relative url without a base");
        assert!(why.contains("not an absolute http(s) URL"), "got: {why}");
    }
}
