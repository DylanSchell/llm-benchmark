# Configuration Reference

The `config.yaml` reference for the Rust implementation. The structs in
`crates/benchmark-types/src/config/mod.rs` are the source of truth: every field there is
listed here with its real default, and any field that is accepted but not yet read is marked
as such rather than described as if it worked.

Nothing in this file is required. With no `config.yaml` at all, every setting falls back to a
default and a local model server is found automatically — see
[Endpoint resolution](#inference_endpoint-and-api_key).

## How configuration is resolved

Precedence, lowest to highest:

| Order | Source | Notes |
|---|---|---|
| 1 | Built-in defaults | Every field has one; see the tables below |
| 2 | `config.yaml` | May be partial — unset keys keep their default |
| 3 | Environment variables | `CONFIG_PATH`, `SERVER_PORT`, `PARALLELISM`, `RESULTS_DIR` |
| 4 | Command-line flags | `llm-benchmark run --config … --model …` |

For `llm-benchmark web` layers 3 and 4 are *the same mechanism*: `--port`, `--results-dir`,
`--parallelism` and `--config` are implemented by setting `SERVER_PORT`, `RESULTS_DIR`,
`PARALLELISM` and `CONFIG_PATH` before the web crate runs (`src/web.rs`). A flag therefore has
exactly the same effect as the environment variable, and the environment variable wins over
`config.yaml`.

### The file itself

The path is `--config`, else `CONFIG_PATH`, else `config.yaml`, resolved relative to the
current working directory (not the binary's location).

| Situation | `llm-benchmark run` | `llm-benchmark web` |
|---|---|---|
| File absent | Warning, built-in defaults | Warning, built-in defaults |
| File present but unparseable | **Error**, exits 1 | Warning, built-in defaults |
| Unknown key (a typo) | **Silently ignored** | **Silently ignored** |

Two consequences worth knowing:

- A malformed file fails loudly on `run` but not on `web`; on `web` a typo in the YAML is
  reported as `Could not parse config …` and then ignored.
- **Unknown keys are not rejected.** There is no `deny_unknown_fields`, so
  `parallelsim: 4` (misspelled) parses cleanly and you get `parallelism: 1`. Nothing warns.
  If a setting appears to have no effect, check the spelling first.
- **`${VAR}` is not substituted.** The file is plain YAML: `api_key: "${MY_KEY}"` sets the
  literal string `${MY_KEY}`. Use the environment variables in the table below instead.

## Complete example

`config.example.yaml` in the repository root is a complete, commented starting point:

```yaml
# LLM Benchmark Configuration
# Copy to config.yaml and customize for your setup.
#
# Every setting is optional: with no config.yaml at all the defaults are used, and a model
# server on this machine is found automatically (the local ports 8000, 8080 and 9931 are
# probed at startup). This file is a starting point, not a requirement.

# Exercises are embedded in the binary; no external checkout is required.
parallelism: 1

# Inference endpoint configuration (OpenAI-compatible API), used for the dashboard's model
# list (GET {inference_endpoint}/models).
# Leave inference_endpoint commented out to probe http://localhost:{8000,8080,9931}/v1 and
# adopt the first that returns a model list. Setting it disables probing entirely.
# inference_endpoint: "http://localhost:8080/v1"
# Bearer token sent to inference_endpoint, if your server checks it.
api_key: ""

# How long to wait for the model under test to be loaded before an exercise starts (seconds).
# Before every exercise the runner asks the endpoint whether that model is resident. When it is
# not, the runner triggers the load and waits, so swapping weights in is never billed to the
# first exercise of a run. Servers that report no load state (plain llama-server, vLLM, Ollama)
# are left alone. Minimum 120: 200 GB of weights at ~2 GB/s is already ~100 s.
model_load_timeout_secs: 600

# Where exercise commands run.
#
# local (default) keeps the historical `docker run` path. cluster runs one Kubernetes Job per
# exercise and drives it with the kube exec API; it is only meaningful inside the app pod, which
# carries the ServiceAccount and RBAC. In cluster mode the pod cannot resolve host.docker.internal,
# so set OPENAI_BASE_URL under docker.environment (or inference_endpoint) to the endpoint the pod
# can reach.
sandbox:
  mode: "local"
  # Clean toolchain image for an exercise pod (no agent CLI). Unused locally.
  # image: "forgejo.schell.io/dylan/llm-benchmark-sandbox:latest"
  # Agent image injected into the pod's /agent and /agent-ext emptyDirs.
  # agent_image: "forgejo.schell.io/dylan/llm-benchmark-agent:latest"
  # namespace: "llm-benchmark"
  # service_account: "llm-benchmark"
  # image_pull_secret: "forgejo-registry"
  # Upper bound on one exercise pod, enforced by activeDeadlineSeconds.
  # job_timeout_secs: 3600
  # How long a finished Job lingers before Kubernetes deletes it.
  # job_ttl_secs: 300

# Docker configuration
docker:
  # Name of the custom Docker image with build tools
  image: "ghcr.io/dylanschell/llm-benchmark-runner:latest"
  # Container working directory
  work_dir: "/workspace"
  # Timeout for exercise execution in seconds
  timeout: 3600
  # Timeout for pulling the runner image when it is not present locally (seconds).
  # Deliberately separate from `timeout`: acquiring the image is setup, not benchmark work.
  pull_timeout: 1800
  # Maximum time allowed for any single Bash tool call inside the container (seconds).
  per_command_timeout: 120
  # Memory limit for container (e.g., "2g")
  memory: "2g"
  # Environment variables passed into the runner container — this is what the agent CLI
  # INSIDE the container uses. A local model server normally needs none of them: when
  # inference_endpoint points at localhost, OPENAI_BASE_URL is derived from it (same port on
  # host.docker.internal); otherwise it defaults to http://host.docker.internal:8080/v1.
  # Uncomment to override, e.g. for a hosted provider.
  # environment:
  #   - ANTHROPIC_AUTH_TOKEN: ""
  #   - ANTHROPIC_BASE_URL: "http://host.docker.internal:8080"
  #   - OPENAI_BASE_URL: "http://host.docker.internal:8080/v1"
  #   - OPENAI_API_KEY: ""
  environment: []

# Exercise configuration
# There is none: exercises are embedded in the binary, and the language and exercise to run are
# chosen with the `--language` / `--exercise` flags (or the dashboard).

# Output configuration
output:
  results_dir: "../benchmark-results"
  # Log level is not configured here. Use RUST_LOG (any command) or `--verbose` (the CLI).

server:
  port: 8081
```

Note that this example deliberately *overrides* two defaults: `docker.timeout: 3600` (the
default is `300`) and `docker.per_command_timeout: 120` (the default is `600`).

## Reference

### Top level

| Key | Type | Default | Meaning |
|---|---|---|---|
| `parallelism` | int | `1` | How many exercises run concurrently |
| `model` | string | *(none)* | Label for the run, used in result directory names. `--model` overrides it. Falls back to `default` when unset |
| `inference_endpoint` | string | *(none — probed)* | Host-side OpenAI-compatible base URL; see below |
| `api_key` | string | *(none)* | Bearer token sent to `inference_endpoint` |
| `model_load_timeout_secs` | int | `600` | Ceiling for waiting on the model under test before an exercise starts. Minimum 120; see below |

### `server`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `port` | int | `8081` | Dashboard port. `--port` / `SERVER_PORT` override it |

### `docker`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `image` | string | `ghcr.io/dylanschell/llm-benchmark-runner:latest` | Runner image. Must not be empty |
| `work_dir` | string | `/workspace` | Working directory inside the container |
| `timeout` | int | `300` | Per-exercise container timeout, seconds. Minimum 10. Excludes the image pull |
| `pull_timeout` | int | `1800` | Seconds allowed for pulling `image` when it is not present locally, once per machine |
| `memory` | string | `2g` | Container memory limit. Must not be empty |
| `per_command_timeout` | int | `600` | Ceiling for any single Bash tool call inside the container |
| `environment` | list of maps | `[]` | Environment variables for the container; additive, applied over the built-in defaults |
| `dependency_mirror` | block | off | Maven/Gradle dependency mirror; see `dependency-proxy/README.md` |
| `httpbin` | block | on (see below) | Map the SWE-bench tests' `httpbin.org` host to the pinned stand-in |

`environment` is a list of one-entry maps rather than a map so the YAML stays order-preserving
and duplicate keys are impossible:

```yaml
docker:
  environment:
    - OPENAI_API_KEY: "sk-…"
    - ANTHROPIC_AUTH_TOKEN: "sk-ant-…"
```

These variables reach the agent CLI *inside* the container, so they are not interchangeable
with the host-side `inference_endpoint`. See
[Two places an endpoint lives](#two-places-an-endpoint-lives).

#### `docker.httpbin`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `enabled` | bool | `true` | Inject the mapping. On by default and injected always (not category-gated): the stand-in is deployed, and a task that never calls httpbin is unaffected |
| `host` | string | `httpbin.org` | The hostname the SWE-bench tests request |
| `resolve_from` | string | `httpbin.schell.io` | DNS name of the pinned stand-in as the host resolves it; its answers are the ingress addresses |
| `address` | string | *(empty)* | Explicit `<addr>` override (e.g. `172.17.0.1` for a hermetic local run). Empty resolves `resolve_from` by host DNS at startup |

Six `psf/requests` instances call `httpbin.org`. Live httpbin.org has drifted and makes 863/1963
pass at base (false positives), so runs must reach the pinned stand-in
(`registry.schell.io/httpbin`, served under `httpbin.org` with a CA baked into those six images,
and under `httpbin.schell.io` with a public LE cert). Locally the mapping is a
`docker run --add-host <host>:<addr>` flag; in cluster mode it is a pod `hostAliases` entry.

The address is resolved at startup by a host-side DNS lookup and **never hardcoded** — the
ingress address has moved before. After resolving, `https://{resolve_from}/get` is probed so a
dead stand-in costs a startup message; the mapping is kept even when the probe fails, because
pointing the tests at the stand-in's ingress is still safer than hitting live httpbin.org. A
failed DNS resolve logs a warning and injects nothing.

### `sandbox`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `mode` | string | `local` | `local` = `docker run`; `cluster` = one Job per exercise driven by kube exec |
| `image` | string | `forgejo.schell.io/dylan/llm-benchmark-sandbox:latest` | Clean toolchain image for an exercise pod. Required in cluster mode |
| `agent_image` | string | `forgejo.schell.io/dylan/llm-benchmark-agent:latest` | Agent image whose pi + extensions are injected into the pod. Required in cluster mode |
| `namespace` | string | `llm-benchmark` | Namespace the Jobs are created in. Required in cluster mode |
| `service_account` | string | `llm-benchmark` | ServiceAccount the exercise pod runs as |
| `image_pull_secret` | string | `forgejo-registry` | Registry pull secret named by the Job; empty means none |
| `job_timeout_secs` | int | `3600` | Upper bound on one exercise pod (`activeDeadlineSeconds`). Minimum 10 in cluster mode |
| `job_ttl_secs` | int | `300` | How long a finished Job lingers before Kubernetes deletes it |

Cluster mode is a runtime decision, not a deployment detail: it changes *where* commands execute,
so results from a cluster run are only comparable with other runs on the same cluster. The app
creates one Job per exercise and keeps the harness itself; the sandbox image carries no agent. The
agent image is injected by an initContainer. The app deletes the Job after collecting the result;
a lost app leaves a pod bounded by `sleep 3600`, `activeDeadlineSeconds` and the TTL.

In cluster mode the pod is on another node, where `host.docker.internal` does not resolve. Set
`docker.environment`'s `OPENAI_BASE_URL` (or `ANTHROPIC_BASE_URL` for an Anthropic-family model)
to the endpoint the pod can reach; when it is unset, the app uses `inference_endpoint` verbatim
rather than the docker default.

### `sweb`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `image_prefix` | string | `sweb.eval.arm64.` | Prefix before the instance id, including the trailing dot |
| `registry` | string | *(empty)* | Registry host (`registry.schell.io`). Empty means a bare image name for local docker; cluster pods need the registry-qualified name |
| `image_tag` | string | `latest` | Image tag |
| `eval_timeout_secs` | int | `1800` | Seconds allowed for the official `eval.sh` (`pip install -e .` + full pytest) |

SWE-bench Lite runs one instance per run in its own per-instance task image
`[<registry>/]<image_prefix><instance_id>:<image_tag>` instead of the shared runner image. The
agent (`pi`) is injected at runtime from `sandbox.agent_image` in both local and cluster mode.

### `mmlu`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `request_timeout_secs` | int | `300` | Seconds allowed for a single MMLU chat-completions request |

MMLU questions are answered by direct OpenAI-compatible chat-completions calls on the host — no
container, no agent — so they are seconds-scale and get their own per-request timeout budget instead
of `docker.timeout`. The endpoint itself is `inference_endpoint` (+ `api_key`); a remote endpoint must
be its HTTPS address (e.g. `https://llama-swap.schell.io/v1`) — plain HTTP must not be substituted.

### `qa`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `request_timeout_secs` | int | `300` | Seconds allowed for a single chat-completions request for the QA categories other than mmlu (gpqa, mmlupro, aime) |

The three QA categories beyond MMLU run through the same direct chat-completions path, but with their
own timeout budget: AIME CoT replies on reasoning models can run long, so the knob exists per the
"never hardcode a configured value" rule. It is the **live** knob for those categories: their execution
paths build their client via `MmluClient::from_qa_config`, which reads `qa.request_timeout_secs` —
raising or lowering it in `config.yaml` changes the per-request timeout for gpqa/mmlupro/aime runs.
`mmlu.request_timeout_secs` stays MMLU-only (the MMLU path keeps reading it); the endpoint is
`inference_endpoint` (+ `api_key`) as for MMLU.

### `output`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `results_dir` | path | `../benchmark-results` | Where result files are written. Must not be empty |

`results_dir` deserves care, because the writer and the reader resolve it differently:

| Process | Resolution order |
|---|---|
| Benchmark executor (writes results) | `RESULTS_DIR` → `output.results_dir` |
| Dashboard result service (reads results) | `RESULTS_DIR` → `output.results_dir` → `./results` |

With no `config.yaml` and no `RESULTS_DIR`, the executor writes to `../benchmark-results`
while the dashboard reads `./results`, so a fresh install shows an empty dashboard until you
set `output.results_dir` explicitly. This is why the README says to set it.

### `inference_endpoint` and `api_key`

This pair is **host-side only**. It feeds two things: `GET {inference_endpoint}/models` with
`Authorization: Bearer {api_key}`, which populates the dashboard's model list and reports which
model is resident; and — only when a model has to be brought up — the one-token
`POST {inference_endpoint}/chat/completions` described under
[`model_load_timeout_secs`](#model_load_timeout_secs). It is not what the agent uses — that is
`docker.environment`.

`api_key` is sent only when non-empty.

When `inference_endpoint` is absent, the ports `8000`, `8080` and `9931` are probed
concurrently at startup for `{port}/v1/models`, in that order, and the first answer whose JSON
body contains a `data` array is adopted. A plain `200` is not enough — an unrelated web app on
port 8000 is neither adopted nor allowed to mask a real server behind it. Setting
`inference_endpoint` skips probing entirely.

Adopting a local endpoint also sets the container's `OPENAI_BASE_URL` to the same port and
path on `host.docker.internal`, unless you have set `OPENAI_BASE_URL` yourself. Finding
nothing is not an error: the dashboard falls back to a built-in model list and the container
keeps `http://host.docker.internal:8080/v1`.

### `model_load_timeout_secs`

Before every exercise the runner asks the endpoint whether the model under test is resident, and
loads it if it is not. That way the weight swap — tens of seconds to minutes on a large GGUF —
lands before the agent starts, rather than inside the first request of the first exercise, which is
what a load-on-demand server does to a benchmark if nothing checks.

What the check reads, in order:

| Request | Says | When it is asked |
|---|---|---|
| `GET {inference_endpoint}/models` | `status.value` per model: `loaded` / `unloaded` | once per exercise, always |
| `GET {scheme}://{host}:{port}/running` | `state` per upstream: `ready` / `starting` | only when the list claims the model is loaded, which covers both |
| `POST {inference_endpoint}/chat/completions` with `max_tokens: 1` | nothing — this is the request that *causes* the load | only when the model is not up |

That makes llama-swap the server this was written for, and deliberately inert elsewhere: a plain
llama-server, vLLM or Ollama answers `/models` without a `status` field, and "no load state"
skips the gate rather than guessing at it. A model served by a llama-swap *peer* — another machine's
model, reachable through this endpoint — is likewise never waited for, because nothing local would
ever load it.

`model_load_timeout_secs` bounds the wait after a load has been triggered. When it expires the
exercise starts anyway, with a warning: a model that will not come up makes a broken benchmark
run, but it should say so with its own failed result instead of being skipped silently. Aliases and
selectors are followed through to the upstream that actually serves them, since `/running` names
that model rather than the alias the run asked for.

The 120-second floor is arithmetic, not taste: ~240 GB of weights cannot be read at 2 GB/s in
less, so anything shorter cannot mean "the model is up" — it can only mean the wait was given up on
before it could have succeeded.

### Where things that used to be configured here now live

An earlier version of the schema accepted an `exercise:` section, a `claude:` section and
`output.log_level`. None of them were ever read — setting them changed no behaviour — so they
have been **removed from the schema** rather than left in place looking functional. Their
equivalents:

| Want to change | Where it is set now |
|---|---|
| Which language / exercise to run | `--language` / `--exercise`, or the dashboard |
| Model name | `--model`, or the top-level `model` key |
| Which `claude` binary is used | Not configurable — the agent runs `claude` from `PATH` inside the container |
| Extra arguments to the agent CLI | Not configurable |
| Log verbosity | `RUST_LOG`, or `--verbose` on the CLI |

An obsolete key left in an existing `config.yaml` is not an error: unknown keys are ignored, so
the old file keeps working — it simply has no effect, exactly as before.

## Environment variables

| Variable | Read by | Effect |
|---|---|---|
| `CONFIG_PATH` | CLI + web | Config file path; same as `--config`. Default `config.yaml` |
| `SERVER_PORT` | web | Dashboard port; same as `--port`. Beats `server.port` |
| `PARALLELISM` | web | Concurrency; same as `--parallelism`. Beats `parallelism` |
| `RESULTS_DIR` | web | Results directory; same as `--results-dir`. Beats `output.results_dir` |
| `RUST_LOG` | CLI | `tracing` filter override. Default `benchmark_cli=info,benchmark_core=warn,info`; `--verbose` selects `benchmark_cli=debug,benchmark_core=debug,info` |
| `TEMPLATES_DIR` | web | **Development only.** Read templates from a directory instead of the binary |
| `STATIC_DIR` | web | **Development only.** Serve static assets from a directory instead of the binary |
| `LLM_BENCHMARK_EXERCISES_OFFLINE` | build | Build with a warm exercise cache and no network |

`TEMPLATES_DIR` and `STATIC_DIR` exist so the edit-and-reload workflow survives the move to
embedded assets; the default path reads nothing from disk.

## Command-line flags

`llm-benchmark run` (`benchmark-cli`):

| Flag | Default | Meaning |
|---|---|---|
| `--config <path>` | `config.yaml` | Config file |
| `--agent <name>` | `reference` | `reference`, `claude` or `pi` |
| `--language <name>` | `java` | Language to run. The only way to select a language |
| `--exercise <name>` | *(all)* | Run a single exercise |
| `--model <name>` | *(from config)* | Overrides `model` |
| `--results-dir <path>` | *(from config)* | Overrides `output.results_dir` |
| `--retry` | off | Re-run exercises that already have results |
| `--verbose` | off | Live token stream; raises the log filter |

`llm-benchmark web`: `--config`, `--port`, `--results-dir`, `--parallelism` — all optional, all
applied as environment variables.

Also available: `llm-benchmark report` and `llm-benchmark token-report`.

## Validation

`Config::validate()` runs on `run` and exits 1 with a message. `web` also runs it when
`sandbox.mode` is `cluster` (an empty image or namespace would fail at the first Job); a local
dashboard keeps its historical tolerance for a partially-written config. The complete set of
rules:

| Rule | Message |
|---|---|
| `parallelism >= 1` | `parallelism must be at least 1, got: {n}` |
| `docker.image` non-empty | `docker.image is required` |
| `docker.timeout >= 10` | `docker.timeout must be at least 10 seconds, got: {n}` |
| `docker.memory` non-empty | `docker.memory is required` |
| `output.results_dir` non-empty | `output.results_dir is required` |
| cluster: `sandbox.image` non-empty | `sandbox.image is required` |
| cluster: `sandbox.agent_image` non-empty | `sandbox.agent_image is required` |
| cluster: `sandbox.namespace` non-empty | `sandbox.namespace is required` |
| cluster: `sandbox.job_timeout_secs >= 10` | `sandbox.job_timeout_secs must be at least 10 seconds, got: {n}` |

The cluster rules run only when `sandbox.mode` is `cluster`, so a local install keeps validating
with the defaults that never mention a Job.

Nothing else is validated: a nonexistent `results_dir` is created on demand, `docker.memory`
is not checked against Docker's syntax, and `inference_endpoint` is not checked for
reachability.

## Troubleshooting

**A setting has no effect.** Check the spelling — unknown keys are silently ignored, and
nothing warns. If it is `exercise.*`, `claude.*` or `output.log_level`, the key no longer
exists at all; see
[Where things that used to be configured here now live](#where-things-that-used-to-be-configured-here-now-live).

**`Failed to load config file`.** `llm-benchmark run` could not read the path. It defaults to
`config.yaml` in the *current directory*; pass `--config` or set `CONFIG_PATH`. A missing file
is not an error (`config.yaml not found — using built-in defaults`), so this message means the
file exists but is unreadable.

**The dashboard is empty but results exist.** The writer and reader resolved different
directories. Set `output.results_dir` (or `RESULTS_DIR`) to the directory holding the
`result_*.json` files.

**The container cannot reach the model server.** Two separate things must both be right: the
host-side `inference_endpoint` (dashboard model list) and the container's `docker.environment`
values (what the agent uses). On Linux, bare Docker Engine does not provide
`host.docker.internal` at all, and a model server bound to `127.0.0.1` is unreachable from a
container even then — bind it to `0.0.0.0`, or point `OPENAI_BASE_URL` at an address the
container can route to.

**An inference endpoint was found that you did not configure.** A server answered on one of
the probed ports with a JSON `data` array. Set `inference_endpoint` explicitly to disable
probing.

## Related documentation

- [README](../README.md) — installation and quick start
- [API](API.md) — the dashboard's HTTP surface
- [Architecture](ARCHITECTURE.md) — how the pieces fit together
- [Result Format](RESULT_FORMAT.md) — what ends up in `results_dir`
