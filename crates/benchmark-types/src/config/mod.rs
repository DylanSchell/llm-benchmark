use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ServerConfig {
    #[serde(default = "default_server_port")]
    pub port: u16,
}

// `Default` is implemented by hand for every config struct below so that
// `Config::default()` agrees with the `#[serde(default = "...")]` attributes.
// `#[derive(Default)]` ignores those attributes, which silently produced an empty
// docker image, a zero timeout and an empty results directory — a config that
// `validate()` rejects, and which used to be reachable via a missing config.yaml.
impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            port: default_server_port(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct Config {
    #[serde(default)]
    pub server: ServerConfig,

    /// Where exercise commands run: local `docker run` or a kube-exec pod in the cluster.
    #[serde(default)]
    pub sandbox: SandboxConfig,

    #[serde(default = "default_parallelism")]
    pub parallelism: u32,

    #[serde(default)]
    pub docker: DockerConfig,

    /// SWE-bench Lite task-image naming. Each instance runs in its own image
    /// `{registry}/{image_prefix}{iid}:latest` (or bare `{image_prefix}{iid}:latest` when no
    /// registry is set — local docker pulls bare names, cluster pods need the registry).
    #[serde(default)]
    pub sweb: SwebConfig,

    /// MMLU direct-endpoint runs (no sandbox container).
    #[serde(default)]
    pub mmlu: MmluConfig,

    /// QA categories other than MMLU (gpqa, mmlupro, aime): direct-endpoint
    /// runs like MMLU, with their own per-request timeout budget.
    #[serde(default)]
    pub qa: QaConfig,

    #[serde(default)]
    pub output: OutputConfig,

    #[serde(default)]
    pub model: Option<String>,

    /// Host-side OpenAI-compatible base URL, used to populate the dashboard's model list.
    ///
    /// `None` means "not configured": at startup the tool probes the well-known local
    /// ports (`benchmark_core::endpoint::LOCAL_ENDPOINT_CANDIDATES`) and adopts the first
    /// one that answers, so a local model server needs no configuration at all.
    #[serde(default)]
    pub inference_endpoint: Option<String>,

    #[serde(default)]
    pub api_key: Option<String>,

    /// Seconds to wait for the model under test to become resident before an exercise starts.
    ///
    /// Before every exercise the runner asks the inference endpoint whether the model is
    /// loaded and, when it is not, spends at most this long getting it up so that the swap
    /// happens outside the measured exercise. Loading a large GGUF is I/O bound — 200 GB at
    /// ~2 GB/s is already ~100 s, before context allocation — so the floor is
    /// [`MIN_MODEL_LOAD_TIMEOUT_SECS`].
    #[serde(default = "default_model_load_timeout_secs")]
    pub model_load_timeout_secs: u64,
}

fn default_server_port() -> u16 {
    8081
}

/// The default [`Config::model_load_timeout_secs`].
pub fn default_model_load_timeout_secs() -> u64 {
    600
}

/// The lowest usable [`Config::model_load_timeout_secs`]: more than ~240 GB of weights cannot
/// be read at 2 GB/s in less, so a shorter timeout cannot mean "the model is up" — it can only
/// mean "we stopped waiting", and every exercise would silently keep paying for the swap.
pub const MIN_MODEL_LOAD_TIMEOUT_SECS: u64 = 120;

fn default_parallelism() -> u32 {
    1
}

/// Where an exercise's commands execute.
///
/// `Local` is the historical `docker run` path and stays byte-for-byte unchanged. `Cluster` runs
/// one Job per exercise and drives it with the kube exec API; it is only meaningful inside the
/// app pod, which is where the ServiceAccount and RBAC live.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxMode {
    #[default]
    Local,
    Cluster,
}

impl std::str::FromStr for SandboxMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "local" => Ok(Self::Local),
            "cluster" => Ok(Self::Cluster),
            other => Err(format!(
                "Unsupported sandbox mode: '{}'. Supported: local, cluster",
                other
            )),
        }
    }
}

impl std::fmt::Display for SandboxMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Local => write!(f, "local"),
            Self::Cluster => write!(f, "cluster"),
        }
    }
}

/// Cluster execution settings, used only when `sandbox.mode` is `cluster`.
///
/// The images are separate on purpose: the sandbox image carries the language toolchains and no
/// agent, the agent image carries pi and its extensions. The app injects the agent into the
/// sandbox with an initContainer. See docs/K8S_MIGRATION.md.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct SandboxConfig {
    /// `local` (default) or `cluster`.
    #[serde(default)]
    pub mode: SandboxMode,

    /// Clean toolchain image for an exercise pod. Unused in local mode.
    #[serde(default = "default_sandbox_image")]
    pub image: String,

    /// Agent image injected into the pod's `/agent` and `/agent-ext` emptyDirs.
    #[serde(default = "default_agent_image")]
    pub agent_image: String,

    /// Namespace the Jobs are created in.
    #[serde(default = "default_cluster_namespace")]
    pub namespace: String,

    /// ServiceAccount the pod runs as (only for image-pull and exec RBAC; the app does the exec).
    #[serde(default = "default_cluster_service_account")]
    pub service_account: String,

    /// Registry pull secret referenced by the Job. Empty means "no imagePullSecrets".
    #[serde(default = "default_cluster_pull_secret")]
    pub image_pull_secret: String,

    /// Upper bound on a single exercise pod, enforced by `activeDeadlineSeconds`.
    #[serde(default = "default_cluster_job_timeout")]
    pub job_timeout_secs: u32,

    /// How long a finished Job lingers before Kubernetes deletes it.
    #[serde(default = "default_cluster_job_ttl")]
    pub job_ttl_secs: u32,
}

fn default_sweb_image_prefix() -> String {
    "sweb.eval.arm64.".to_string()
}

/// SWE-bench Lite task-image naming.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct SwebConfig {
    /// Prefix before the instance id, including the trailing dot. Default `sweb.eval.arm64.`.
    #[serde(default = "default_sweb_image_prefix")]
    pub image_prefix: String,

    /// Registry host, e.g. `registry.schell.io`. Empty means a bare image name (local docker);
    /// cluster pods require the registry-qualified name because kubelet pulls from the registry.
    #[serde(default)]
    pub registry: String,

    /// Image tag. Default `latest`.
    #[serde(default = "default_sweb_image_tag")]
    pub image_tag: String,

    /// Seconds allowed for `eval.sh` (the official test script). Default 1800, matching
    /// `GOLDEN_EVAL_TIMEOUT` in swe-bench-images; `docker.per_command_timeout` (600s) is too
    /// short for a `pip install -e .` + full pytest run.
    #[serde(default = "default_sweb_eval_timeout")]
    pub eval_timeout_secs: u64,
}

fn default_sweb_image_tag() -> String {
    "latest".to_string()
}

/// Settings for MMLU runs. MMLU questions are answered by direct
/// OpenAI-compatible chat-completions calls — seconds-scale, not
/// container-scale — so they get their own timeout budget instead of
/// `docker.timeout`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct MmluConfig {
    /// Seconds allowed for a single MMLU chat-completion request. Default 300.
    #[serde(default = "default_mmlu_request_timeout_secs")]
    pub request_timeout_secs: u64,
}

impl Default for MmluConfig {
    fn default() -> Self {
        Self {
            request_timeout_secs: default_mmlu_request_timeout_secs(),
        }
    }
}

fn default_mmlu_request_timeout_secs() -> u64 {
    300
}

/// Settings for the QA categories other than MMLU (gpqa, mmlupro, aime).
/// Their chat-completion requests can run long (AIME CoT replies on
/// reasoning models), so they get their own per-request timeout budget —
/// separate from `mmlu.request_timeout_secs`, which stays MMLU-only.
///
/// The two QA knobs are timeout tiers (issue #43):
///
/// - `request_timeout_secs` is the TOTAL backstop: the wall-clock budget of
///   a single attempt (each retry gets a fresh budget), covering connect,
///   prefill, and the whole streamed response body.
/// - `idle_timeout_secs` is the LIVENESS tier: a request fails when the
///   endpoint sends no bytes at all for that long. Reasoning models can sit
///   in prefill for minutes with zero bytes on the wire, so the default
///   (300s) covers long-prompt prefill while still detecting a dead
///   connection within minutes — instead of awaiting out the whole total
///   backstop (potentially an hour) on a stalled stream.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct QaConfig {
    /// Seconds allowed for a single chat-completion request — the total
    /// backstop, including the streamed response body. Default 300.
    #[serde(default = "default_qa_request_timeout_secs")]
    pub request_timeout_secs: u64,

    /// Seconds allowed between bytes on a QA chat-completion request: the
    /// request fails when the endpoint sends no data for this long (the
    /// liveness tier on top of the `request_timeout_secs` total backstop).
    /// Default 300 — long enough to cover prefill latency on long prompts
    /// (no bytes flow during prefill), short enough to catch a dead
    /// connection within minutes.
    #[serde(default = "default_qa_idle_timeout_secs")]
    pub idle_timeout_secs: u64,
}

impl Default for QaConfig {
    fn default() -> Self {
        Self {
            request_timeout_secs: default_qa_request_timeout_secs(),
            idle_timeout_secs: default_qa_idle_timeout_secs(),
        }
    }
}

fn default_qa_request_timeout_secs() -> u64 {
    300
}

fn default_qa_idle_timeout_secs() -> u64 {
    300
}

fn default_sweb_eval_timeout() -> u64 {
    1800
}

impl SwebConfig {
    /// Registry-qualified (when `registry` is set) image name for one instance.
    pub fn image_for(&self, instance_id: &str) -> String {
        let base = format!("{}{instance_id}", self.image_prefix);
        let with_registry = if self.registry.trim().is_empty() {
            base
        } else {
            format!("{}/{base}", self.registry.trim().trim_end_matches('/'))
        };
        format!("{with_registry}:{}", self.image_tag)
    }
}

impl Default for SwebConfig {
    fn default() -> Self {
        Self {
            image_prefix: default_sweb_image_prefix(),
            registry: String::new(),
            image_tag: default_sweb_image_tag(),
            eval_timeout_secs: default_sweb_eval_timeout(),
        }
    }
}

fn default_sandbox_image() -> String {
    "forgejo.schell.io/dylan/llm-benchmark-sandbox:latest".to_string()
}

fn default_agent_image() -> String {
    "forgejo.schell.io/dylan/llm-benchmark-agent:latest".to_string()
}

fn default_cluster_namespace() -> String {
    "llm-benchmark".to_string()
}

fn default_cluster_service_account() -> String {
    "llm-benchmark".to_string()
}

fn default_cluster_pull_secret() -> String {
    "forgejo-registry".to_string()
}

fn default_cluster_job_timeout() -> u32 {
    3600
}

fn default_cluster_job_ttl() -> u32 {
    300
}

// Hand-written rather than derived, per the rule at the top of this file: `derive(Default)` would
// ignore every `#[serde(default = "...")]` above, which is exactly the fresh-install bug this
// file exists to prevent.
#[allow(clippy::derivable_impls)]
impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            mode: SandboxMode::Local,
            image: default_sandbox_image(),
            agent_image: default_agent_image(),
            namespace: default_cluster_namespace(),
            service_account: default_cluster_service_account(),
            image_pull_secret: default_cluster_pull_secret(),
            job_timeout_secs: default_cluster_job_timeout(),
            job_ttl_secs: default_cluster_job_ttl(),
        }
    }
}

/// The endpoint used when nothing is configured and no local server answers the probe.
/// Also the first port the probe tries after 8000.
pub fn default_inference_endpoint() -> String {
    "http://localhost:8080/v1".to_string()
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server: ServerConfig::default(),
            sandbox: SandboxConfig::default(),
            parallelism: default_parallelism(),
            docker: DockerConfig::default(),
            sweb: SwebConfig::default(),
            mmlu: MmluConfig::default(),
            qa: QaConfig::default(),
            output: OutputConfig::default(),
            model: None,
            inference_endpoint: None,
            api_key: None,
            model_load_timeout_secs: default_model_load_timeout_secs(),
        }
    }
}

/// Why a configuration file could not be loaded, or is unusable once loaded.
///
/// `#[non_exhaustive]` plus boxed causes keep `serde_yaml` out of this crate's public
/// surface, so a parser swap is not a breaking change for callers. Match on the variant,
/// print the chain: `Display` names only this failure, never its source.
#[derive(thiserror::Error, Debug)]
#[non_exhaustive]
pub enum ConfigError {
    /// The file exists but could not be read.
    #[error("failed to read config from \"{path}\"")]
    Read {
        path: String,
        #[source]
        source: std::io::Error,
    },

    /// The file was read but is not a valid `Config`.
    #[error("failed to parse config \"{path}\"")]
    Parse {
        path: String,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync + 'static>,
    },

    #[error("parallelism must be at least 1, got {value}")]
    ParallelismTooLow { value: u32 },

    #[error("docker.image is required")]
    DockerImageMissing,

    #[error("docker.timeout must be at least {minimum} seconds, got {value}")]
    DockerTimeoutTooLow { minimum: u32, value: u32 },

    #[error("docker.memory is required")]
    DockerMemoryMissing,

    #[error("model_load_timeout_secs must be at least {minimum} seconds, got {value}")]
    ModelLoadTimeoutTooLow { minimum: u64, value: u64 },

    #[error("output.results_dir is required")]
    ResultsDirMissing,

    #[error("sandbox.image is required")]
    SandboxImageMissing,

    #[error("sandbox.agent_image is required")]
    SandboxAgentImageMissing,

    #[error("sandbox.namespace is required")]
    SandboxNamespaceMissing,

    #[error("sandbox.job_timeout_secs must be at least {minimum} seconds, got {value}")]
    SandboxJobTimeoutTooLow { minimum: u32, value: u32 },

    /// Enabled without a URL is not a half-configured mirror, it is a mirror that will fail
    /// every exercise in the suite, so it is rejected at startup rather than at first resolve.
    #[error(
        "docker.dependency_mirror.enabled is true but docker.dependency_mirror.url is empty; \
         set it to the mirror's Central URL, e.g. http://192.168.1.50:8088/maven2"
    )]
    DependencyMirrorUrlMissing,
}

impl Config {
    pub fn load(path: &str) -> Result<Self, ConfigError> {
        let content = std::fs::read_to_string(path).map_err(|e| ConfigError::Read {
            path: path.to_string(),
            source: e,
        })?;
        let config: Config = serde_yaml::from_str(&content).map_err(|e| ConfigError::Parse {
            path: path.to_string(),
            source: Box::new(e),
        })?;
        Ok(config)
    }

    /// Load configuration, treating an absent file as "use the built-in defaults".
    ///
    /// Every field has a default, so the application must start with no `config.yaml`
    /// at all — that is the documented fresh-install path. A *missing* file is
    /// therefore not an error. A file that exists but cannot be read or parsed *is*, so
    /// a typo is reported rather than silently replaced by defaults.
    ///
    /// Returns `(config, loaded_from_file)` so callers can warn when defaults are in
    /// use. Prefer this over [`Config::load`] wherever a user can point at the path.
    pub fn load_or_default(path: &str) -> Result<(Self, bool), ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(content) => {
                let config: Config =
                    serde_yaml::from_str(&content).map_err(|e| ConfigError::Parse {
                        path: path.to_string(),
                        source: Box::new(e),
                    })?;
                Ok((config, true))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // `Config::default()` is kept in sync with the `#[serde(default = "...")]`
                // attributes by the hand-written `Default` impls below, so this returns the
                // same config a partial `config.yaml` would produce.
                Ok((Self::default(), false))
            }
            Err(e) => Err(ConfigError::Read {
                path: path.to_string(),
                source: e,
            }),
        }
    }

    /// Validate the configuration, reporting the first rule it breaks.
    ///
    /// Each rule is its own variant rather than a `String`, so a caller can branch on
    /// the failure (exit code, HTTP status, a field highlight in the UI) instead of
    /// matching on message text.
    pub fn validate(&self) -> Result<(), ConfigError> {
        // Validate parallelism
        if self.parallelism < 1 {
            return Err(ConfigError::ParallelismTooLow {
                value: self.parallelism,
            });
        }

        // Validate docker configuration
        if self.docker.image.is_empty() {
            return Err(ConfigError::DockerImageMissing);
        }

        if self.docker.timeout < 10 {
            return Err(ConfigError::DockerTimeoutTooLow {
                minimum: 10,
                value: self.docker.timeout,
            });
        }

        if self.docker.memory.is_empty() {
            return Err(ConfigError::DockerMemoryMissing);
        }

        if self.docker.dependency_mirror.enabled
            && self.docker.dependency_mirror.url.trim().is_empty()
        {
            return Err(ConfigError::DependencyMirrorUrlMissing);
        }

        // Below the floor the wait can only ever end in "gave up", which is not a setting
        // anyone wants — say so at startup instead of slowing every exercise down.
        if self.model_load_timeout_secs < MIN_MODEL_LOAD_TIMEOUT_SECS {
            return Err(ConfigError::ModelLoadTimeoutTooLow {
                minimum: MIN_MODEL_LOAD_TIMEOUT_SECS,
                value: self.model_load_timeout_secs,
            });
        }

        // Validate output configuration
        if self.output.results_dir.as_os_str().is_empty() {
            return Err(ConfigError::ResultsDirMissing);
        }

        // Cluster settings are only checked when cluster mode is selected; a local install must
        // keep validating with defaults that never mention a cluster.
        if self.sandbox.mode == SandboxMode::Cluster {
            if self.sandbox.image.trim().is_empty() {
                return Err(ConfigError::SandboxImageMissing);
            }
            if self.sandbox.agent_image.trim().is_empty() {
                return Err(ConfigError::SandboxAgentImageMissing);
            }
            if self.sandbox.namespace.trim().is_empty() {
                return Err(ConfigError::SandboxNamespaceMissing);
            }
            if self.sandbox.job_timeout_secs < 10 {
                return Err(ConfigError::SandboxJobTimeoutTooLow {
                    minimum: 10,
                    value: self.sandbox.job_timeout_secs,
                });
            }
        }

        Ok(())
    }
}

/// Optional read-through dependency mirror (see `dependency-proxy/README.md`).
///
/// When enabled, every exercise container gets the mirror's `settings.xml` and Gradle init script
/// mounted where those tools look automatically, plus `LLMB_DEP_MIRROR_URL` pointing at it, so a
/// Java exercise resolves its dependencies through the mirror without its build files, its
/// commands, or the agent knowing the mirror exists.
///
/// Off by default, and inert when off: a run with this block absent emits the same `docker run`
/// it always did. That matters because a mirrored run and an unmirrored one are not the same
/// measurement — the first never sees Maven Central's per-IP 429s and never pays a cold
/// dependency cache — so switching it on must be a decision recorded in config, not a side effect
/// of whatever happens to be running on port 8088.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct DependencyMirrorConfig {
    /// Route dependency fetches through the mirror.
    #[serde(default)]
    pub enabled: bool,

    /// The mirror's Central URL *including its path*, no trailing slash, as a container will see
    /// it — for example `http://host.docker.internal:8088/maven2`. Both tools consume this value
    /// verbatim, so the host and port a container must use is the whole configuration.
    #[serde(default)]
    pub url: String,

    /// Where the mirror's client-side config lives: `gradle/init.d/` and `maven/`. Defaults to
    /// the `dependency-proxy` directory resolved against the process working directory; set an
    /// absolute path when the benchmark is launched from somewhere else, such as a service unit.
    #[serde(default)]
    pub assets_dir: Option<PathBuf>,

    /// Liveness endpoint the *harness* probes, when the harness cannot reach `url` directly.
    ///
    /// Almost never needed. `url` is spelled as a container reaches the mirror, and the probe is
    /// made from this process, so the two already differ by one hostname — which the harness
    /// rewrites itself (see `dependency-proxy/README.md`). Set this only when the harness has no
    /// route to that port at all, e.g. the harness itself runs in a container: point it at whatever
    /// `/healthz` this process can reach.
    #[serde(default)]
    pub probe_url: Option<String>,
}

// Hand-written rather than derived, per the rule at the top of this file. Clippy offers to replace
// it (`derivable_impls`) because every field here happens to default the same way under both — but
// that equivalence is not self-maintaining: the day someone gives a field a
// `#[serde(default = "...")]`, `derive(Default)` starts ignoring it, which is the exact bug the
// file-level rule exists to prevent. The test `the_dependency_mirror_defaults_agree_with_serde`
// compares the two from both directions, so that day fails a test rather than a benchmark run.
#[allow(clippy::derivable_impls)]
impl Default for DependencyMirrorConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            url: String::new(),
            assets_dir: None,
            probe_url: None,
        }
    }
}

/// Host-side mapping of the SWE-bench tests' `httpbin.org` host to the pinned httpbin
/// stand-in (see `swe-bench-images/README.md`).
///
/// The six `psf/requests` instances call `httpbin.org`; live httpbin.org has drifted and
/// produces false positives, so every container gets `--add-host <host>:<address>` (local)
/// or a pod `hostAliases` entry (cluster). On by default and injected always: the stand-in
/// is deployed, and a task that never calls httpbin is unaffected by the mapping.
///
/// The address is **never hardcoded**: the ingress address has moved before. With `address`
/// empty, `resolve_from` is resolved by host-side DNS at startup; `address` is an explicit
/// override for hermetic local runs (e.g. `172.17.0.1`, the Docker bridge gateway).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct HttpbinConfig {
    /// Inject the mapping. Default true: the stand-in is deployed and harmless to other tasks.
    #[serde(default = "default_httpbin_enabled")]
    pub enabled: bool,

    /// The hostname the tests request. Default `httpbin.org`.
    #[serde(default = "default_httpbin_host")]
    pub host: String,

    /// DNS name of the stand-in as *this host* resolves it; its addresses are the ingress
    /// addresses. Default `httpbin.schell.io` (the stand-in's public-LE host).
    #[serde(default = "default_httpbin_resolve_from")]
    pub resolve_from: String,

    /// Explicit `<addr>` override. Empty means resolve `resolve_from` via host DNS at startup.
    #[serde(default)]
    pub address: String,
}

fn default_httpbin_enabled() -> bool {
    true
}

fn default_httpbin_host() -> String {
    "httpbin.org".to_string()
}

fn default_httpbin_resolve_from() -> String {
    "httpbin.schell.io".to_string()
}

impl Default for HttpbinConfig {
    fn default() -> Self {
        Self {
            enabled: default_httpbin_enabled(),
            host: default_httpbin_host(),
            resolve_from: default_httpbin_resolve_from(),
            address: String::new(),
        }
    }
}

impl HttpbinConfig {
    /// Whether a mapping should be injected (enabled and a host is named).
    pub fn is_active(&self) -> bool {
        self.enabled && !self.host.trim().is_empty()
    }
}

impl DependencyMirrorConfig {
    /// Whether this block should change what containers are started with. A present-but-empty
    /// `url` is treated as off here and reported by `Config::validate`, so the two agree: nothing
    /// is mounted that cannot be reached.
    pub fn is_active(&self) -> bool {
        self.enabled && !self.url.trim().is_empty()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct DockerConfig {
    #[serde(default = "default_image")]
    pub image: String,

    #[serde(default = "default_work_dir")]
    pub work_dir: String,

    #[serde(default = "default_timeout")]
    pub timeout: u32,

    /// Seconds allowed for pulling the runner image when it is not present locally.
    /// Deliberately separate from `timeout`: acquiring a 1.4 GB image is setup, not
    /// benchmark work, and a first run must not spend its run budget on a download.
    #[serde(default = "default_pull_timeout")]
    pub pull_timeout: u32,

    #[serde(default = "default_memory")]
    pub memory: String,

    #[serde(default = "default_per_command_timeout")]
    pub per_command_timeout: u32,

    #[serde(default)]
    pub environment: Vec<HashMap<String, String>>,

    #[serde(default)]
    pub dependency_mirror: DependencyMirrorConfig,

    /// Map the tests' `httpbin.org` host to the pinned stand-in. See [`HttpbinConfig`].
    #[serde(default)]
    pub httpbin: HttpbinConfig,
}

fn default_image() -> String {
    "ghcr.io/dylanschell/llm-benchmark-runner:latest".to_string()
}

fn default_work_dir() -> String {
    "/workspace".to_string()
}

fn default_timeout() -> u32 {
    300
}

fn default_pull_timeout() -> u32 {
    1800
}

/// Environment variables every run needs, applied only where the user has set none.
///
/// The agent runs *inside* the container, so the host is `host.docker.internal` rather
/// than `localhost`, and the default local model-server port is 8080. Without this, `pi`
/// has no endpoint to talk to a local server at all.
///
/// Only `OPENAI_BASE_URL` is defaulted. `ANTHROPIC_BASE_URL` is deliberately left unset,
/// because defaulting it would silently redirect a `claude` run that means to reach
/// Anthropic's real API.
fn default_environment() -> [(&'static str, &'static str); 1] {
    [("OPENAI_BASE_URL", "http://host.docker.internal:8080/v1")]
}

fn default_memory() -> String {
    "2g".to_string()
}

fn default_per_command_timeout() -> u32 {
    600
}

impl Default for DockerConfig {
    fn default() -> Self {
        Self {
            image: default_image(),
            work_dir: default_work_dir(),
            timeout: default_timeout(),
            pull_timeout: default_pull_timeout(),
            memory: default_memory(),
            per_command_timeout: default_per_command_timeout(),
            environment: Vec::new(),
            dependency_mirror: DependencyMirrorConfig::default(),
            httpbin: HttpbinConfig::default(),
        }
    }
}

impl DockerConfig {
    pub fn environment_map(&self) -> HashMap<String, String> {
        let mut result = HashMap::new();
        for entry in &self.environment {
            result.extend(entry.clone());
        }
        result
    }

    /// The environment the container actually receives: [`Self::environment_map`] with the
    /// built-in defaults ([`default_environment`]) filled in for any variable the user
    /// has not set. A variable the user did set always wins.
    pub fn environment_with_defaults(&self) -> HashMap<String, String> {
        let mut env = self.environment_map();
        for (key, value) in default_environment() {
            env.entry(key.to_string())
                .or_insert_with(|| value.to_string());
        }
        env
    }

    /// Updates environment variables with the model name.
    /// Sets ANTHROPIC_MODEL and all ANTHROPIC_DEFAULT_*_MODEL variables.
    pub fn update_model_environment(&mut self, model_name: &str) {
        for env_entry in &mut self.environment {
            if let Some(v) = env_entry.get_mut("ANTHROPIC_MODEL") {
                *v = model_name.to_string();
            }
            if let Some(v) = env_entry.get_mut("ANTHROPIC_DEFAULT_HAIKU_MODEL") {
                *v = model_name.to_string();
            }
            if let Some(v) = env_entry.get_mut("ANTHROPIC_DEFAULT_OPUS_MODEL") {
                *v = model_name.to_string();
            }
            if let Some(v) = env_entry.get_mut("ANTHROPIC_DEFAULT_SONNET_MODEL") {
                *v = model_name.to_string();
            }
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct OutputConfig {
    #[serde(default = "default_results_dir")]
    pub results_dir: PathBuf,
}

impl OutputConfig {
    /// Gets the results directory for a specific benchmark run.
    /// Constructs subdirectory as: <agent>-<model>-<languages>-<run#>
    /// Languages are sorted alphabetically and joined with hyphens.
    pub fn get_results_dir(&self, agent_name: &str, model: &str, languages: &[String]) -> PathBuf {
        let agent_part = if !agent_name.is_empty() {
            agent_name
        } else {
            "unknown"
        };
        let model_part =
            crate::util::sanitize_path_component(if !model.is_empty() { model } else { "default" });

        // Sort languages alphabetically and join with hyphens
        let mut sorted_langs = languages.to_vec();
        sorted_langs.sort();
        let lang_part = sorted_langs.join("-");

        // Construct the base subdirectory name
        let subdir_base = format!("{}-{}-{}", agent_part, model_part, lang_part);

        // Check existing subdirectories to find the next run number
        let next_run = Self::get_next_run_number(&self.results_dir, &subdir_base);

        if next_run > 1 {
            self.results_dir
                .join(format!("{}-r{}", subdir_base, next_run))
        } else {
            self.results_dir.join(&subdir_base)
        }
    }

    /// Finds the next available run number for a given subdirectory pattern.
    fn get_next_run_number(results_dir: &PathBuf, subdir_base: &str) -> usize {
        if !results_dir.exists() {
            return 1;
        }

        let mut max_run_number = 0;

        if let Ok(entries) = std::fs::read_dir(results_dir) {
            for entry in entries.flatten() {
                if let Ok(metadata) = entry.metadata() {
                    if metadata.is_dir() {
                        let name = entry.file_name().to_string_lossy().to_string();
                        // Check if directory matches the pattern: <subdir_base> or <subdir_base>-r<N>
                        if name == subdir_base {
                            // Matches base without run number - treat as run 0
                            max_run_number = std::cmp::max(max_run_number, 0);
                        } else if name.starts_with(&format!("{}-r", subdir_base)) {
                            // Try to extract run number
                            let run_part = &name[subdir_base.len() + 3..]; // Skip "<base>-r"
                            if let Ok(num) = run_part.parse::<usize>() {
                                max_run_number = std::cmp::max(max_run_number, num);
                            }
                        }
                    }
                }
            }
        }

        max_run_number + 1
    }
}

fn default_results_dir() -> PathBuf {
    PathBuf::from("../benchmark-results")
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            results_dir: default_results_dir(),
        }
    }
}

/// Quick-bench configuration: curated fast exercises per language (< 60s each).
/// Total: 155 exercise slots across 6 languages.
pub struct QuickBenchConfig;

impl QuickBenchConfig {
    /// Get quick-bench exercises for a language.
    pub fn get_exercises_for_language(language: &str) -> Vec<String> {
        match language {
            // C++ — 23 exercises under 60s
            "cpp" => vec![
                "all-your-base".to_string(),
                "allergies".to_string(),
                "bank-account".to_string(),
                "binary-search-tree".to_string(),
                "circular-buffer".to_string(),
                "clock".to_string(),
                "crypto-square".to_string(),
                "diamond".to_string(),
                "dnd-character".to_string(),
                "gigasecond".to_string(),
                "grade-school".to_string(),
                "kindergarten-garden".to_string(),
                "knapsack".to_string(),
                "linked-list".to_string(),
                "parallel-letter-frequency".to_string(),
                "perfect-numbers".to_string(),
                "phone-number".to_string(),
                "queen-attack".to_string(),
                "robot-name".to_string(),
                "space-age".to_string(),
                "spiral-matrix".to_string(),
                "sublist".to_string(),
                "yacht".to_string(),
            ],
            // Go — 24 exercises under 60s
            "go" => vec![
                "beer-song".to_string(),
                "book-store".to_string(),
                "bottle-song".to_string(),
                "crypto-square".to_string(),
                "dnd-character".to_string(),
                "dominoes".to_string(),
                "error-handling".to_string(),
                "food-chain".to_string(),
                "hexadecimal".to_string(),
                "octal".to_string(),
                "paasio".to_string(),
                "palindrome-products".to_string(),
                "pig-latin".to_string(),
                "protein-translation".to_string(),
                "say".to_string(),
                "simple-linked-list".to_string(),
                "sublist".to_string(),
                "transpose".to_string(),
                "tree-building".to_string(),
                "trinary".to_string(),
                "two-bucket".to_string(),
                "variable-length-quantity".to_string(),
                "word-search".to_string(),
                "wordy".to_string(),
            ],
            // Java — 28 exercises under 60s
            "java" => vec![
                "affine-cipher".to_string(),
                "all-your-base".to_string(),
                "bank-account".to_string(),
                "book-store".to_string(),
                "bottle-song".to_string(),
                "change".to_string(),
                "circular-buffer".to_string(),
                "custom-set".to_string(),
                "dominoes".to_string(),
                "house".to_string(),
                "kindergarten-garden".to_string(),
                "ocr-numbers".to_string(),
                "palindrome-products".to_string(),
                "phone-number".to_string(),
                "pig-latin".to_string(),
                "protein-translation".to_string(),
                "pythagorean-triplet".to_string(),
                "queen-attack".to_string(),
                "resistor-color-trio".to_string(),
                "satellite".to_string(),
                "series".to_string(),
                "simple-linked-list".to_string(),
                "state-of-tic-tac-toe".to_string(),
                "transpose".to_string(),
                "tree-building".to_string(),
                "twelve-days".to_string(),
                "two-bucket".to_string(),
                "word-search".to_string(),
            ],
            // JavaScript — 39 exercises under 60s
            "javascript" => vec![
                "affine-cipher".to_string(),
                "alphametics".to_string(),
                "beer-song".to_string(),
                "binary".to_string(),
                "book-store".to_string(),
                "bottle-song".to_string(),
                "connect".to_string(),
                "food-chain".to_string(),
                "go-counting".to_string(),
                "grade-school".to_string(),
                "grep".to_string(),
                "killer-sudoku-helper".to_string(),
                "list-ops".to_string(),
                "meetup".to_string(),
                "ocr-numbers".to_string(),
                "palindrome-products".to_string(),
                "phone-number".to_string(),
                "pig-latin".to_string(),
                "promises".to_string(),
                "queen-attack".to_string(),
                "rational-numbers".to_string(),
                "rectangles".to_string(),
                "resistor-color-trio".to_string(),
                "robot-name".to_string(),
                "say".to_string(),
                "scale-generator".to_string(),
                "simple-linked-list".to_string(),
                "space-age".to_string(),
                "state-of-tic-tac-toe".to_string(),
                "sum-of-multiples".to_string(),
                "tournament".to_string(),
                "transpose".to_string(),
                "triangle".to_string(),
                "twelve-days".to_string(),
                "two-bucket".to_string(),
                "variable-length-quantity".to_string(),
                "word-search".to_string(),
                "wordy".to_string(),
                "zipper".to_string(),
            ],
            // Python — 23 exercises under 60s
            "python" => vec![
                "affine-cipher".to_string(),
                "beer-song".to_string(),
                "book-store".to_string(),
                "bottle-song".to_string(),
                "dominoes".to_string(),
                "food-chain".to_string(),
                "go-counting".to_string(),
                "grade-school".to_string(),
                "grep".to_string(),
                "list-ops".to_string(),
                "phone-number".to_string(),
                "pig-latin".to_string(),
                "proverb".to_string(),
                "rest-api".to_string(),
                "robot-name".to_string(),
                "simple-linked-list".to_string(),
                "transpose".to_string(),
                "tree-building".to_string(),
                "two-bucket".to_string(),
                "variable-length-quantity".to_string(),
                "wordy".to_string(),
                "zebra-puzzle".to_string(),
                "zipper".to_string(),
            ],
            // Rust — 18 exercises under 60s
            "rust" => vec![
                "accumulate".to_string(),
                "acronym".to_string(),
                "alphametics".to_string(),
                "book-store".to_string(),
                "dot-dsl".to_string(),
                "gigasecond".to_string(),
                "grade-school".to_string(),
                "grep".to_string(),
                "luhn-from".to_string(),
                "macros".to_string(),
                "nucleotide-codons".to_string(),
                "parallel-letter-frequency".to_string(),
                "pig-latin".to_string(),
                "robot-name".to_string(),
                "say".to_string(),
                "two-bucket".to_string(),
                "variable-length-quantity".to_string(),
                "word-count".to_string(),
            ],
            _ => vec![],
        }
    }

    /// Returns all languages that have quick-bench exercises defined.
    pub fn get_available_languages() -> Vec<String> {
        vec![
            "cpp".to_string(),
            "go".to_string(),
            "java".to_string(),
            "javascript".to_string(),
            "python".to_string(),
            "rust".to_string(),
        ]
    }

    /// Returns the quick-bench exercise names as a HashSet for O(1) lookup.
    pub fn get_quick_exercises_set(language: &str) -> std::collections::HashSet<String> {
        Self::get_exercises_for_language(language)
            .into_iter()
            .collect()
    }

    /// Returns the total number of quick-bench exercise slots across all languages.
    pub fn get_total_exercise_count() -> usize {
        23 + 24 + 28 + 39 + 23 + 18
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    // ── DockerConfig tests ────────────────────────────────────────────

    #[test]
    fn test_docker_config_default_values() {
        // Explicit fields on purpose: this covers a partially-written config, not the
        // built-in defaults themselves — those are pinned by
        // `the_built_in_defaults_are_the_documented_ones`.
        let config = DockerConfig {
            image: "llm-benchmark-runner:latest".to_string(),
            work_dir: "/workspace".to_string(),
            timeout: 300,
            memory: "2g".to_string(),
            ..Default::default()
        };
        assert_eq!(config.image, "llm-benchmark-runner:latest");
        assert_eq!(config.work_dir, "/workspace");
        assert_eq!(config.timeout, 300);
        assert_eq!(config.memory, "2g");
    }

    #[test]
    fn test_docker_config_update_model_environment() {
        let mut config = DockerConfig {
            environment: vec![HashMap::from([
                ("ANTHROPIC_MODEL".to_string(), "old-model".to_string()),
                (
                    "ANTHROPIC_DEFAULT_SONNET_MODEL".to_string(),
                    "old-sonnet".to_string(),
                ),
                ("OTHER_VAR".to_string(), "other".to_string()),
            ])],
            ..Default::default()
        };

        config.update_model_environment("new-model");

        assert_eq!(
            config.environment[0].get("ANTHROPIC_MODEL").unwrap(),
            "new-model"
        );
        assert_eq!(
            config.environment[0]
                .get("ANTHROPIC_DEFAULT_SONNET_MODEL")
                .unwrap(),
            "new-model"
        );
        assert_eq!(config.environment[0].get("OTHER_VAR").unwrap(), "other");
    }

    #[test]
    fn test_docker_config_environment_map() {
        let config = DockerConfig {
            environment: vec![
                HashMap::from([("A".to_string(), "1".to_string())]),
                HashMap::from([("B".to_string(), "2".to_string())]),
            ],
            ..Default::default()
        };

        let map = config.environment_map();
        assert_eq!(map.get("A").unwrap(), &"1");
        assert_eq!(map.get("B").unwrap(), &"2");
        assert_eq!(map.len(), 2);
    }

    // ── OutputConfig tests ────────────────────────────────────────────

    #[test]
    fn test_output_config_default_values() {
        let config = OutputConfig {
            results_dir: PathBuf::from("../benchmark-results"),
        };
        assert_eq!(config.results_dir, PathBuf::from("../benchmark-results"));
    }

    #[test]
    fn test_output_config_get_results_dir() {
        let config = OutputConfig::default();
        let dir = config.get_results_dir("reference", "sonnet", &["java".to_string()]);
        assert!(dir.to_string_lossy().contains("reference-sonnet-java"));
    }

    #[test]
    fn test_output_config_get_results_dir_sorted_languages() {
        let config = OutputConfig::default();
        let dir = config.get_results_dir(
            "reference",
            "sonnet",
            &["python".to_string(), "java".to_string()],
        );
        // Languages should be sorted: java before python
        assert!(dir.to_string_lossy().contains("java-python"));
    }

    #[test]
    fn test_output_config_get_results_dir_multiple_runs() {
        let temp_dir = std::env::temp_dir().join("benchmark-test-results");
        let _ = std::fs::create_dir_all(&temp_dir);

        // Create a directory to simulate first run
        let subdir = temp_dir.join("ref-sonnet-java");
        let _ = std::fs::create_dir_all(&subdir);

        let config = OutputConfig {
            results_dir: temp_dir.clone(),
        };

        let dir = config.get_results_dir("ref", "sonnet", &["java".to_string()]);
        // Should find the existing directory and use it (run 1)
        assert!(dir.to_string_lossy().contains("ref-sonnet-java"));

        // Cleanup
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    // ── Config tests ──────────────────────────────────────────────────

    #[test]
    fn test_config_default_values() {
        // Explicit fields on purpose: this covers a partially-written config, not the
        // built-in defaults themselves.
        let config = Config {
            parallelism: 1,
            inference_endpoint: Some("http://localhost:8080/v1".to_string()),
            ..Default::default()
        };
        assert_eq!(config.parallelism, 1);
        assert_eq!(
            config.inference_endpoint.as_deref(),
            Some("http://localhost:8080/v1")
        );
    }

    /// An endpoint that is absent is not a misconfiguration: it means "probe the local
    /// ports at startup". Pinned because the probe only runs in that case.
    #[test]
    fn an_unconfigured_inference_endpoint_is_none_rather_than_a_guess() {
        assert_eq!(Config::default().inference_endpoint, None);

        let parsed: Config = serde_yaml::from_str("parallelism: 1").unwrap();
        assert_eq!(parsed.inference_endpoint, None);
    }

    /// `qa.request_timeout_secs` defaults to 300 (the hand-written `Default`
    /// matches the serde attribute — the repo invariant), parses from
    /// config.yaml, and the absent block means the default.
    #[test]
    fn qa_config_defaults_and_parses() {
        assert_eq!(Config::default().qa.request_timeout_secs, 300);
        assert_eq!(QaConfig::default().request_timeout_secs, 300);

        let parsed: Config = serde_yaml::from_str("qa:\n  request_timeout_secs: 42\n").unwrap();
        assert_eq!(parsed.qa.request_timeout_secs, 42);

        let absent: Config = serde_yaml::from_str("parallelism: 1").unwrap();
        assert_eq!(absent.qa.request_timeout_secs, 300);
    }

    /// `qa.idle_timeout_secs` defaults to 300 (the hand-written `Default`
    /// matches the serde attribute — the repo invariant), parses from
    /// config.yaml, and the absent block means the default. The two QA
    /// knobs are independent: setting one leaves the other at its default.
    #[test]
    fn qa_idle_timeout_defaults_and_parses() {
        assert_eq!(Config::default().qa.idle_timeout_secs, 300);
        assert_eq!(QaConfig::default().idle_timeout_secs, 300);
        assert_eq!(
            QaConfig::default().idle_timeout_secs,
            default_qa_idle_timeout_secs(),
            "the hand-written Default must match the serde default fn"
        );

        let parsed: Config = serde_yaml::from_str("qa:\n  idle_timeout_secs: 42\n").unwrap();
        assert_eq!(parsed.qa.idle_timeout_secs, 42);
        assert_eq!(
            parsed.qa.request_timeout_secs, 300,
            "the total-backstop knob keeps its own default"
        );

        let absent: Config = serde_yaml::from_str("parallelism: 1").unwrap();
        assert_eq!(absent.qa.idle_timeout_secs, 300);
    }

    #[test]
    fn test_config_validate_valid() {
        // `Config::default()` is what a missing config.yaml falls back to, so an invalid
        // default would make the documented fresh-install path fail part-way through.
        Config::default()
            .validate()
            .expect("the built-in defaults must be valid");
    }

    /// Pins the built-in defaults. These are what a machine with no `config.yaml` runs
    /// with, so they are a user-visible contract rather than an implementation detail —
    /// and they must stay in step with the `#[serde(default = "...")]` attributes.
    /// The container must get an OpenAI endpoint even when the user configures no
    /// `docker.environment` at all — otherwise `pi` cannot see a local model server.
    #[test]
    fn the_container_environment_defaults_the_openai_endpoint_only_when_absent() {
        // Absent: the local-server default is applied.
        let env = DockerConfig::default().environment_with_defaults();
        assert_eq!(
            env.get("OPENAI_BASE_URL").map(String::as_str),
            Some("http://host.docker.internal:8080/v1")
        );
        // Deliberately not defaulted: a `claude` run meaning to reach Anthropic's real
        // API must not be silently redirected to a local server.
        assert_eq!(env.get("ANTHROPIC_BASE_URL"), None);

        // Present: the user's value wins, and the rest of their environment survives.
        let config = DockerConfig {
            environment: vec![
                HashMap::from([(
                    "OPENAI_BASE_URL".to_string(),
                    "http://host.docker.internal:9999/v1".to_string(),
                )]),
                HashMap::from([("OPENAI_API_KEY".to_string(), "secret".to_string())]),
            ],
            ..Default::default()
        };
        let env = config.environment_with_defaults();
        assert_eq!(
            env.get("OPENAI_BASE_URL").map(String::as_str),
            Some("http://host.docker.internal:9999/v1"),
            "an explicit endpoint must never be overridden"
        );
        assert_eq!(
            env.get("OPENAI_API_KEY").map(String::as_str),
            Some("secret")
        );
    }

    #[test]
    fn the_built_in_defaults_are_the_documented_ones() {
        let config = Config::default();

        assert_eq!(config.parallelism, 1);
        assert_eq!(config.server.port, 8081);
        assert_eq!(
            config.inference_endpoint, None,
            "an absent endpoint means the local ports are probed at startup"
        );
        assert_eq!(default_inference_endpoint(), "http://localhost:8080/v1");

        assert_eq!(
            config.docker.image,
            "ghcr.io/dylanschell/llm-benchmark-runner:latest"
        );
        assert_eq!(config.docker.work_dir, "/workspace");
        assert_eq!(config.docker.timeout, 300);
        assert_eq!(config.docker.pull_timeout, 1800);
        assert_eq!(config.docker.memory, "2g");
        assert_eq!(config.docker.per_command_timeout, 600);
        assert!(config.docker.environment.is_empty());

        assert_eq!(
            config.output.results_dir,
            PathBuf::from("../benchmark-results")
        );

        assert!(config.model.is_none());
        assert!(config.api_key.is_none());
        assert_eq!(config.model_load_timeout_secs, 600);

        assert_eq!(
            config.sandbox.mode,
            SandboxMode::Local,
            "a fresh install must not silently try to create Jobs"
        );
        assert_eq!(config.sandbox.image, default_sandbox_image());
        assert_eq!(config.sandbox.agent_image, default_agent_image());
        assert_eq!(config.sandbox.namespace, "llm-benchmark");
        assert_eq!(config.sandbox.job_timeout_secs, 3600);
        assert_eq!(config.sandbox.job_ttl_secs, 300);
    }

    #[test]
    fn sandbox_mode_parses_and_defaults_to_local() {
        assert_eq!(
            "cluster".parse::<SandboxMode>().unwrap(),
            SandboxMode::Cluster
        );
        assert_eq!("local".parse::<SandboxMode>().unwrap(), SandboxMode::Local);
        assert!("kubernetes".parse::<SandboxMode>().is_err());

        let parsed: Config = serde_yaml::from_str("sandbox:\n  mode: cluster").unwrap();
        assert_eq!(parsed.sandbox.mode, SandboxMode::Cluster);
        let parsed: Config = serde_yaml::from_str("parallelism: 1").unwrap();
        assert_eq!(parsed.sandbox.mode, SandboxMode::Local);
    }

    /// Cluster mode has its own startup rules; a local config must keep validating with the
    /// cluster defaults that never mention a Job.
    #[test]
    fn cluster_sandbox_settings_are_validated_only_in_cluster_mode() {
        Config::default()
            .validate()
            .expect("local defaults are valid");

        let mut cluster = Config::default();
        cluster.sandbox.mode = SandboxMode::Cluster;
        cluster
            .validate()
            .expect("the documented cluster defaults are valid");

        cluster.sandbox.agent_image = String::new();
        let error = cluster.validate().unwrap_err().to_string();
        assert!(
            error.contains("sandbox.agent_image"),
            "the error must name the field, got: {error}"
        );
    }

    /// A model swap must be allowed to take minutes: with a few hundred GB of weights on
    /// ordinary disk the load alone is over 100 s, and a shorter wait would end in "gave up"
    /// on every single exercise.
    #[test]
    fn the_model_load_timeout_defaults_to_ten_minutes_and_can_be_shortened_only_so_far() {
        assert_eq!(default_model_load_timeout_secs(), 600);
        assert_eq!(MIN_MODEL_LOAD_TIMEOUT_SECS, 120);

        let parsed: Config = serde_yaml::from_str("model_load_timeout_secs: 900").unwrap();
        assert_eq!(parsed.model_load_timeout_secs, 900);

        // Absent means the default, not zero — a zero timeout would make the check a no-op.
        let parsed: Config = serde_yaml::from_str("parallelism: 1").unwrap();
        assert_eq!(
            parsed.model_load_timeout_secs,
            default_model_load_timeout_secs()
        );

        let too_short = Config {
            model_load_timeout_secs: MIN_MODEL_LOAD_TIMEOUT_SECS - 1,
            ..Default::default()
        };
        let error = too_short.validate().unwrap_err().to_string();
        assert!(
            error.contains("model_load_timeout_secs") && error.contains("120"),
            "the error must name the setting and the floor, got: {error}"
        );

        let at_the_floor = Config {
            model_load_timeout_secs: MIN_MODEL_LOAD_TIMEOUT_SECS,
            ..Default::default()
        };
        at_the_floor.validate().expect("the floor itself is valid");
    }

    /// Regression: running with no `config.yaml` is the documented fresh-install path,
    /// so an absent file must produce a *usable* config rather than an error.
    #[test]
    fn a_missing_config_file_falls_back_to_the_serde_defaults() {
        let path = std::env::temp_dir().join("llm-benchmark-missing-config/config.yaml");
        assert!(!path.exists(), "test precondition: the path must not exist");

        let (config, loaded_from_file) = Config::load_or_default(path.to_str().unwrap())
            .expect("a missing config file must not be an error");

        assert!(!loaded_from_file, "must report that defaults were used");
        // The point of the fallback is a usable config, not merely a config: the serde
        // defaults are what fill it in, and `Config::default()` would not do this.
        config
            .validate()
            .expect("the fallback config must satisfy validate()");
        assert_eq!(config.docker.image, default_image());
        assert_eq!(config.docker.timeout, default_timeout());
        assert_eq!(config.output.results_dir, default_results_dir());
    }

    /// The shipped `config.example.yaml` is copied by every new user, so it must parse and
    /// validate. Nothing checked this before, which is how it carried three keys that the
    /// schema had stopped reading without anyone noticing.
    ///
    /// This catches malformed YAML and values `validate()` rejects. It does *not* catch a
    /// key the schema no longer knows about: unknown keys are dropped silently by design
    /// (there is no `deny_unknown_fields`), so an obsolete section would still pass here.
    #[test]
    fn the_shipped_example_config_parses_and_is_valid() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.example.yaml");
        let content = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
        let config: Config =
            serde_yaml::from_str(&content).expect("config.example.yaml must parse as Config");
        config
            .validate()
            .expect("config.example.yaml must satisfy validate()");
    }

    /// Regression: a file that exists but cannot be parsed must be reported. Silently
    /// substituting defaults would make a typo in `config.yaml` look like it worked.
    #[test]
    fn an_unparseable_config_file_is_an_error() {
        let path = std::env::temp_dir().join(format!(
            "llm-benchmark-bad-config-{}.yaml",
            std::process::id()
        ));
        std::fs::write(&path, "parallelism: [not, a, number\n").unwrap();

        let err = Config::load_or_default(path.to_str().unwrap())
            .expect_err("a malformed config must be an error");
        assert!(
            err.to_string().contains("failed to parse"),
            "unexpected error: {err}"
        );

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn test_config_validate_low_parallelism() {
        let config = Config {
            parallelism: 0,
            ..Default::default()
        };
        assert!(
            matches!(
                config.validate().unwrap_err(),
                ConfigError::ParallelismTooLow { value: 0 }
            ),
            "must name the setting and the value it rejected"
        );
    }

    #[test]
    fn test_config_validate_empty_docker_image() {
        let config = Config {
            docker: DockerConfig {
                image: "".to_string(),
                timeout: 300,
                memory: "2g".to_string(),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(
            matches!(
                config.validate().unwrap_err(),
                ConfigError::DockerImageMissing
            ),
            "an empty image must be reported as the missing setting, not a generic error"
        );
    }

    #[test]
    fn test_config_validate_low_timeout() {
        let config = Config {
            docker: DockerConfig {
                timeout: 5,
                image: "test".to_string(),
                memory: "2g".to_string(),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(
            matches!(
                config.validate().unwrap_err(),
                ConfigError::DockerTimeoutTooLow {
                    minimum: 10,
                    value: 5
                }
            ),
            "the error must carry both the floor and the rejected value"
        );
    }

    // ── QuickBenchConfig tests ────────────────────────────────────────

    #[test]
    fn test_quick_bench_config_get_exercises_for_language() {
        let java_exercises = QuickBenchConfig::get_exercises_for_language("java");
        assert!(!java_exercises.is_empty());
        assert!(!java_exercises.contains(&"two-fer".to_string())); // two-fer is not in quick bench
        assert!(java_exercises.contains(&"bank-account".to_string()));
    }

    #[test]
    fn test_quick_bench_config_unknown_language() {
        let exercises = QuickBenchConfig::get_exercises_for_language("unknown");
        assert!(exercises.is_empty());
    }

    #[test]
    fn test_quick_bench_config_total_count() {
        assert_eq!(QuickBenchConfig::get_total_exercise_count(), 155);
    }

    #[test]
    fn test_quick_bench_config_all_languages_have_exercises() {
        for lang in QuickBenchConfig::get_available_languages() {
            let exercises = QuickBenchConfig::get_exercises_for_language(&lang);
            assert!(
                !exercises.is_empty(),
                "Language {} should have quick-bench exercises",
                lang
            );
        }
    }

    #[test]
    fn test_quick_bench_config_java_has_28_exercises() {
        let exercises = QuickBenchConfig::get_exercises_for_language("java");
        assert_eq!(exercises.len(), 28);
    }

    #[test]
    fn test_quick_bench_config_javascript_has_36_exercises() {
        let exercises = QuickBenchConfig::get_exercises_for_language("javascript");
        // JavaScript has 37 exercises in our list (added "zipper")
        assert!(exercises.len() >= 36);
    }

    /// The invariant this file's hand-written `Default` impls exist to hold, pinned for
    /// `DependencyMirrorConfig` from both directions: an absent block and an empty block must
    /// agree, or a config.yaml that mentions the mirror without configuring it would behave
    /// differently from one that never mentions it.
    #[test]
    fn the_dependency_mirror_defaults_agree_with_serde() {
        let from_default = DependencyMirrorConfig::default();
        let from_empty_yaml: DependencyMirrorConfig = serde_yaml::from_str("{}").unwrap();

        assert!(!from_default.enabled);
        assert_eq!(from_default.url, from_empty_yaml.url);
        assert_eq!(from_default.enabled, from_empty_yaml.enabled);
        assert_eq!(from_default.assets_dir, from_empty_yaml.assets_dir);
        assert!(
            !from_empty_yaml.is_active(),
            "an unconfigured mirror must not change what containers are started with"
        );
    }

    #[test]
    fn the_httpbin_defaults_agree_with_serde() {
        let from_default = HttpbinConfig::default();
        let from_empty_yaml: HttpbinConfig = serde_yaml::from_str("{}").unwrap();

        assert_eq!(from_default.enabled, from_empty_yaml.enabled);
        assert_eq!(from_default.host, from_empty_yaml.host);
        assert_eq!(from_default.resolve_from, from_empty_yaml.resolve_from);
        assert_eq!(from_default.address, from_empty_yaml.address);
        assert!(from_default.enabled, "the stand-in is injected by default");
        assert_eq!(from_default.host, "httpbin.org");
        assert_eq!(from_default.resolve_from, "httpbin.schell.io");
        assert!(from_default.address.is_empty(), "never hardcode an address");
        assert!(from_default.is_active());

        let disabled: HttpbinConfig =
            serde_yaml::from_str("enabled: false\nhost: httpbin.org").unwrap();
        assert!(!disabled.is_active());
    }

    #[test]
    fn a_docker_block_without_a_dependency_mirror_is_off() {
        let config: Config = serde_yaml::from_str("docker:\n  image: runner:1\n").unwrap();
        assert!(!config.docker.dependency_mirror.enabled);
        assert!(!config.docker.dependency_mirror.is_active());
        config
            .validate()
            .expect("a minimal config must still validate");
    }

    #[test]
    fn enabling_the_dependency_mirror_requires_a_url() {
        let mut config = Config::default();
        config.docker.dependency_mirror.enabled = true;

        // Empty, and whitespace-only, both mean "enabled with nowhere to point".
        assert!(matches!(
            config.validate(),
            Err(ConfigError::DependencyMirrorUrlMissing)
        ));

        config.docker.dependency_mirror.url = "   ".to_string();
        assert!(matches!(
            config.validate(),
            Err(ConfigError::DependencyMirrorUrlMissing)
        ));

        config.docker.dependency_mirror.url = "http://192.168.1.50:8088/maven2".to_string();
        config
            .validate()
            .expect("a mirror with a url is a valid config");
        assert!(config.docker.dependency_mirror.is_active());
    }

    /// `enabled: false` with a url set is the documented way to keep the configuration around
    /// while taking a run off the mirror, so `is_active` has to consult both fields.
    #[test]
    fn a_configured_but_disabled_dependency_mirror_is_inactive() {
        let mirror: DependencyMirrorConfig =
            serde_yaml::from_str("enabled: false\nurl: http://192.168.1.50:8088/maven2\n").unwrap();
        assert_eq!(mirror.url, "http://192.168.1.50:8088/maven2");
        assert!(!mirror.is_active());
    }
}
