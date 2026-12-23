# LLM Benchmark Runner

A Rust framework for benchmarking autonomous coding agents against a curated [Exercism](https://exercism.org) exercise suite. The exercises are fetched from pinned Exercism tracks and embedded into the binary at build time — no external checkout is required. Agents run exercises inside isolated Docker containers and produce structured results with JSONL trace files.

---

## Requirements

| | Release binary | Build from source |
|---|---|---|
| **Docker** (Docker Desktop, or Docker Engine on Linux) | required | required |
| **An LLM endpoint** (OpenAI- or Anthropic-compatible) | required for `pi` / `claude` — **not** for `reference` | same |
| **Rust** (toolchain pinned in `rust-toolchain.toml`) | not needed | required |
| **Disk** | ~2 GB (runner image) | ~2 GB + build cache |

The runner image is ~1.4 GB compressed and is public, so no registry login is needed. It is pulled automatically on first use, but see [step 3](#3-pull-the-runner-image-recommended) for why you should pull it up front.

### Which agents can you run?

| Agent | Needs an LLM? | Shipped in the published image? |
|---|---|---|
| `reference` | no — copies the known-good solution and runs the tests | yes |
| `pi` | yes | yes |
| `claude` | yes | **no** — see [docker/README.md](docker/README.md) |

The published runner image deliberately excludes Claude Code, because Anthropic licenses it "all rights reserved" and it is therefore not redistributable. Building a `claude`-capable image for your own use is documented in [docker/README.md](docker/README.md).

---

## Quick Start — install a release binary

No clone, no Rust toolchain.

### 1. Download the release

Pick the archive for your platform from the [Releases page](https://github.com/DylanSchell/llm-benchmark/releases/latest):

| Platform | Asset |
|---|---|
| macOS, Apple silicon | `llm-benchmark-1.4.0-macos-arm64.tar.gz` |
| macOS, Intel | `llm-benchmark-1.4.0-macos-x64.tar.gz` |
| Linux, x86-64 | `llm-benchmark-1.4.0-linux-x64.tar.gz` |
| Linux, arm64 | `llm-benchmark-1.4.0-linux-arm64.tar.gz` |

```bash
VERSION=1.4.0
OS=macos        # macos | linux
ARCH=arm64      # arm64 | x64

BASE="https://github.com/DylanSchell/llm-benchmark/releases/download/v${VERSION}"
curl -LO "${BASE}/llm-benchmark-${VERSION}-${OS}-${ARCH}.tar.gz"
```

### 2. Verify and extract

```bash
ASSET="llm-benchmark-${VERSION}-${OS}-${ARCH}.tar.gz"
curl -LO "${BASE}/${ASSET}.sha256"

# macOS ships shasum; Linux ships sha256sum
shasum -a 256 -c "${ASSET}.sha256" || sha256sum -c "${ASSET}.sha256"

tar -xzf "${ASSET}"
cd "llm-benchmark-${VERSION}-${OS}-${ARCH}"
./llm-benchmark --version
```

Use the per-asset `.sha256` file as shown. The release also publishes a combined `SHA256SUMS`, but it lists all four archives, so `shasum -c SHA256SUMS` only verifies cleanly if you downloaded every one of them.

The archive contains four binaries — `llm-benchmark` (the unified launcher used throughout this guide), `benchmark-cli`, `benchmark-reporter` and `benchmark-token-report` — plus `README.md`, `LICENSE` and `THIRD_PARTY_NOTICES`. It does **not** contain a `config.yaml`; you create that in step 4.

### 3. Pull the runner image (recommended)

```bash
docker pull ghcr.io/dylanschell/llm-benchmark-runner:latest
```

This is the image `config.yaml` points at by default. Pulling it is not strictly required — the image is fetched automatically before a run starts — but doing it up front keeps the first benchmark's duration about the benchmark rather than a multi-minute download. The automatic path has its own budget (`docker.pull_timeout`, default 1800 s) and logs what it is doing, so a download no longer competes with the run's own `docker.timeout`.

### 4. Create `config.yaml`

`llm-benchmark run` reads `config.yaml` from the **current working directory**. It does not have to exist: with no file every setting falls back to its default and a warning is logged, which is enough to run a model server on this machine. A small file that sets the knobs worth setting explicitly:

```yaml
# No endpoint appears here on purpose — see "Configuring the LLM endpoint".
docker:
  image: "ghcr.io/dylanschell/llm-benchmark-runner:latest"
  memory: "2g"
  timeout: 3600

output:
  results_dir: "./benchmark-results"   # set explicitly — the code default is ../benchmark-results
```

If your model is on this machine, that is the whole configuration: the endpoint is detected and handed to the container. A remote or hosted model needs one more block — read [Configuring the LLM endpoint](#configuring-the-llm-endpoint), where the two places an endpoint can be set are explained and why they are not interchangeable.

A fully commented template ships with the source tree as [`config.example.yaml`](config.example.yaml).

### 5. Smoke test — no LLM required

The `reference` agent copies the known-good solution and runs the exercise's own test suite. It validates Docker, the runner image and the embedded exercises without contacting any model:

```bash
./llm-benchmark run --agent reference --language java --exercise series
```

You should see `Tests passed for exercise: series`. If this fails, the LLM endpoint is not the problem.

### 6. Run an agent against your endpoint

```bash
./llm-benchmark run --agent pi --language python --exercise hello-world --verbose
```

`--verbose` streams the agent's live output. Once that works, drop `--exercise` to run every exercise for that language.

### 7. Web dashboard (optional)

```bash
./llm-benchmark web --port 8081
```

Then open <http://localhost:8081>. Tera templates and static assets are embedded in the binary, so there is no filesystem dependency.

---

## Quick Start — build from source

### 1. Build the runner image (optional)

You do **not** need to build the image: the published multi-arch image is the default in `config.yaml` and is what the release binaries use. Build your own only if you changed something under `docker/`.

The runner container ships Java, Maven, Gradle, Node.js, Go, Rust and the agent CLIs, all version-pinned in `docker/pins.env`:

```bash
./build.sh docker-build
```

The image version tracks `Cargo.toml`, and `./build.sh docker-verify` fails if the two disagree. See [docker/README.md](docker/README.md) for the version bump policy and how to re-pin agents.

### 2. Build the application

```bash
cargo build --release
```

This produces the unified launcher at `./target/release/llm-benchmark`. The build fetches the exercise suite from the pinned Exercism tracks (see `exercises.manifest.yaml`) and caches it under `target/`; it is then embedded in the binary.

To build individual components separately:

```bash
cargo build --release --package benchmark-cli          # CLI runner
cargo build --release --package benchmark-reporter     # Report generator
cargo build --release --package benchmark-token-report # Token stats
```

### 3. Commands

**Run benchmarks:**

```bash
# Run all Java exercises with the reference agent (no LLM needed)
./target/release/llm-benchmark run --language java

# Run Python exercises with the pi agent
./target/release/llm-benchmark run --agent pi --model qwen3-coder --language python

# Several languages at once
./target/release/llm-benchmark run --language java,python,rust

# Verbose mode (live output from the agent)
./target/release/llm-benchmark run --language java --verbose

# Re-run exercises even if results already exist
./target/release/llm-benchmark run --language java --retry
```

**Generate reports:**

```bash
./target/release/llm-benchmark report                      # Full markdown report
./target/release/llm-benchmark token-report                # Token statistics
./target/release/llm-benchmark token-report --agent pi --language java --details
```

**Web dashboard:**

```bash
./target/release/llm-benchmark web --port 8081
```

---

## Configuring the LLM endpoint

Two different processes call the model, and they are configured separately:

| Setting | Read by | Runs | Reachable default |
|---|---|---|---|
| `inference_endpoint` + `api_key` | the benchmark app | on the **host** | auto-detected: the local ports are probed at startup |
| `docker.environment` → `ANTHROPIC_BASE_URL` / `OPENAI_BASE_URL` | the agent CLI (`pi`, `claude`) | **inside the container** | derived from the endpoint above when it is local; otherwise `OPENAI_BASE_URL` → `http://host.docker.internal:8080/v1`; `ANTHROPIC_BASE_URL` unset |

**`inference_endpoint`** is used for two things, both on the host: `GET {inference_endpoint}/models`, which populates the model list in the web dashboard and reports which model is currently loaded; and, only when a model has to be brought up, a one-token `POST {inference_endpoint}/chat/completions` (see [Keeping the model loaded](#keeping-the-model-loaded)). It is OpenAI-style and must include the `/v1` suffix. If it is unreachable the app logs a warning and falls back to a built-in list, so it is never fatal.

**`docker.environment`** is what actually lets an agent reach your model. Since the agent runs *inside a container*, `localhost` there refers to the container itself, not your machine. Use `host.docker.internal` to reach the host.

Both defaults assume a model server on port **8080** of the same machine, which is what the examples below use. `OPENAI_BASE_URL` is pre-filled for you; `ANTHROPIC_BASE_URL` deliberately is not, so that a `claude` run meaning to reach Anthropic's real API is never silently redirected to a local server. Set either explicitly to override the default.

### If the model runs on this machine

The only setup actually required is starting your model server — no endpoint configuration at all:

1. **Nothing configured** ⇒ at startup the tool asks `http://localhost:{8000, 8080, 9931}/v1/models`, in that order, and adopts the first one that returns a model list. (A plain `200` is not enough: the response has to contain a `data` array, so an unrelated app squatting on port 8000 is skipped rather than mistaken for a model server.)
2. Whatever it adopts is **also used for the container**: a `localhost` endpoint becomes `http://host.docker.internal:<same port>/v1`, so `pi` talks to the same server on the same port with no `docker.environment` block. The startup log says which endpoint was chosen, and `--verbose` (or `RUST_LOG=info`) shows the resolution.
3. If nothing answers, the dashboard falls back to its built-in model list, and the container keeps the default `http://host.docker.internal:8080/v1`. Neither is fatal.

An explicit `inference_endpoint` always wins and disables probing. It is still only rewritten for the container when it points at `localhost` (or `127.0.0.1`, `0.0.0.0`, `::1`) — a remote endpoint is left alone, so a hosted `inference_endpoint` cannot silently become the agent's endpoint.

### Keeping the model loaded

A model server that loads on demand — llama-swap in particular — spends the first request after
an idle period reading weights off disk. Left alone, that cost lands inside the first exercise of
a run, which then looks 20× slower than the rest and is not comparable to anything.

So before **each** exercise the runner asks the endpoint what is resident:

1. `GET {inference_endpoint}/models` — a llama-swap listing carries `status.value` per model.
2. If it claims the model is loaded, `GET {scheme}://{host}:{port}/running` settles whether that
   upstream is `ready` or still `starting`.
3. Loaded and ready ⇒ the exercise starts immediately: the check is two small `GET`s.
4. Not loaded ⇒ the runner sends a one-token chat completion for that model — the request that
   makes the server load it — and waits, up to `model_load_timeout_secs` (default 600), for the
   state to change. `model 'clef' ready after 187s` in the log is this.
5. Anything the endpoint cannot answer — no endpoint, a model served by a
   [peer](https://github.com/mostlygeek/llama-swap) rather than loaded locally, or a server that
   reports no load state at all — is skipped without a wait.

Waiting is a *pre-check*, so a swap never enters `duration_ms`, and giving up on one is a warning
rather than a failed exercise: a model that will not come up fails on its own merits, visibly. The
gate is why `unload_after` on the server side, an idle queue, or a second client sharing the server
cost you measurement rather than misleading you.

Set `model_load_timeout_secs` above the slowest load you expect; the floor is 120 s, below which
the wait could only ever end in "gave up".

### Worked example — local model server

For Ollama, LM Studio, llama.cpp or vLLM listening on port 8080 of the same machine:

```yaml
inference_endpoint: "http://localhost:8080/v1"   # host-side, for GET /models

docker:
  environment:
    - ANTHROPIC_AUTH_TOKEN: "not-needed"                      # any non-empty value
    - ANTHROPIC_BASE_URL: "http://host.docker.internal:8080"  # Anthropic-style: no /v1
    - OPENAI_BASE_URL: "http://host.docker.internal:8080/v1"  # OpenAI-style: with /v1
    - OPENAI_API_KEY: "not-needed"
```

The `*_AUTH_TOKEN` / `*_API_KEY` values only need to be non-empty for a local server that does not check them. The `OPENAI_BASE_URL` line is optional — it is the built-in default — so a `docker.environment` block that sets only the key, or is left out altogether, still points `pi` at port 8080 on the host.

### Worked example — a hosted provider

```yaml
docker:
  environment:
    - ANTHROPIC_AUTH_TOKEN: "sk-ant-..."
    - ANTHROPIC_MODEL: "claude-sonnet-4-5"
    # omit ANTHROPIC_BASE_URL to talk to the provider's real API
```

### Platform notes for `host.docker.internal`

- **Docker Desktop (macOS and Windows), Colima, OrbStack and Podman Desktop** inject `host.docker.internal` automatically, including for host services bound to `127.0.0.1`. The examples above work as written.
- **Docker Engine on Linux does not.** `host.docker.internal` will not resolve inside the container, and the app passes no `--add-host`, so on Linux point the `*_BASE_URL` values at the host's address on your network instead, for example `http://192.168.1.50:8080`.
- **On Linux, bind your model server to `0.0.0.0`, not `127.0.0.1`.** A container has its own loopback interface, so a host service listening only on `127.0.0.1` is unreachable from a container regardless of which hostname you use.

---

## Project Structure

```
crates/
  benchmark-types/          # Shared types: Config, ExerciseResult, Agent traits
  benchmark-core/           # Core logic: DockerClient, ExerciseRunner, Agents
  benchmark-exercises/      # Embedded Exercism suite (rust-embed)
  benchmark-exercises-build # Build-time fetch + prune of the exercise suite
  benchmark-sweb/           # Embedded SWE-bench Lite bundle (rust-embed)
  benchmark-sweb-build/     # Build-time fetch + lock of the SWE-bench Lite bundle
benchmark-cli/              # CLI benchmark runner
benchmark-web/              # Axum web server with REST API + SSE streaming
benchmark-token-report/     # Token statistics report tool
benchmark-reporter/         # Full markdown report generator
docker/
  Dockerfile.runner.debian  # Runner image with build tools
src/                        # Unified `llm-benchmark` launcher
```

---

## Architecture

```
config.yaml → Config → ExerciseRunner → Agent → DockerClient (runs container)
    → Executes tests (mvn/go/npm test/cargo test/...)
    → Returns AgentResult
    → Saved to results_dir/{agent}-{model}/result_{lang}_{exercise}.json
    → Report tools parse results and generate summaries
```

**Agents:**

- **ReferenceAgent** — copies the reference implementation and runs the tests. Validates that exercises are well-formed; needs no LLM.
- **PiAgent** — invokes the pi coding agent inside the runner container.
- **ClaudeAgent** — invokes the Claude Code CLI inside the runner container. Requires an image built with Claude Code packaged in; the published image does not include it.

The k3s/GitOps deployment (one Job per exercise, the agent injected into a clean sandbox, the
harness driving it from the app pod, results on a Longhorn volume) is documented in
[docs/K8S_MIGRATION.md](docs/K8S_MIGRATION.md).

---

## Results

Results land in a subdirectory of `output.results_dir` named after the agent and model — `{agent}-{model}`, so `reference-reference` or `pi-qwen3-coder`. A `/` in the model label is replaced by `-` in the directory name (the original label stays in the result JSON), so `desktop/splash-qwen4-35b` becomes `pi-desktop-splash-qwen4-35b`:

```
benchmark-results/
└── pi-qwen3-coder/
    ├── result_pi_python_hello-world.json   # Per-exercise outcome
    ├── trace_python_hello-world.jsonl      # Agent interaction trace (JSONL)
    ├── trace_python_hello-world.html       # Rendered trace (pi agent)
    └── log_pi_python_hello-world_*.json    # Raw session logs (pi agent)
```

Result files are named `result_{agent}_{language}_{exercise}.json` and traces `trace_{language}_{exercise}.jsonl`. Each result records exercise name, language, success status, exit code, output, duration, timestamps and any error message; traces are JSONL with structured agent events (messages, usage, and so on). See [docs/RESULT_FORMAT.md](docs/RESULT_FORMAT.md) for the schema.

### Advent of Code 2015

A separate **AoC 2015** category runs the Advent of Code 2015 puzzles. Each day is a puzzle
with a deterministic input generator and a known answer (part 1 and part 2), rather than an
Exercism exercise with a test suite. The agent is given the puzzle description (both parts) and
a generated input, solves it in any language available in the container, and validates its
answer against a validator endpoint.

- **Run it:** `llm-benchmark web` → **Run AoC 2015** form (or `GET /run-aoc`). Select days
  (1–25), an agent, a model, and a seed `user` (default `benchmark`). One queue item is created
  per selected day, run sequentially.
- **Results are isolated:** AoC results live under `results/{agent}-{model}/aoc2015/` and carry
  `category = "aoc2015"`, so they never mix with the Exercism set.
- **The agent never sees the generator/validator.** It gets only the input, the description,
  and the validator URL (`AOC_VALIDATOR_URL`); it POSTs its answer to
  `POST /api/aoc/validate` to check progress, and writes its final answers to
  `/workspace/answer.txt`.
- **Stats:** the dashboard/report aggregate AoC results (puzzles solved, tokens, duration) under
  the `{agent}-{model}` benchmark name.

See [docs/specs/aoc2015-benchmark.md](docs/specs/aoc2015-benchmark.md) for the full design.

### SWE-bench Lite

A separate **SWE-bench Lite** category runs 323 real Python repository issues. Each instance
runs in its own task image (`registry.schell.io/sweb.eval.arm64.<instance>:latest`) instead of the
shared runner image; the agent edits the repository at `/testbed`, then the official `eval.sh`
runs and its output is graded against `tests.json` (`FAIL_TO_PASS` / `PASS_TO_PASS`).

- **Run it:** `llm-benchmark web` → **Run SWE-bench Lite** form (or `GET /run-sweb`). Select
  instances, an agent, a model, and a thinking level. One queue item is created per instance.
- **Results are isolated:** SWE-bench Lite results live under `results/{agent}-{model}/sweb/` and
  carry `category = "sweb"`, with `language = "python"` and `exerciseName = <instance_id>`.
- **Scoring is category-aware:** `/scoring` and `/compare` offer an Exercism / AoC 2015 /
  SWE-bench Lite selector; categories never mix, and the denominator for `sweb` is the 323
  instances minus `pyvista__pyvista-4315`, which is included but not graded (known-broken oracle).
- **httpbin:** six `psf/requests` instances call `httpbin.org`; runs map it to the pinned stand-in
  (address resolved by host DNS at startup, never hardcoded) so drifted live httpbin.org cannot
  produce false positives.

See [docs/specs/swe-bench-lite.md](docs/specs/swe-bench-lite.md) for the full design.

### MMLU

A **MMLU** (Hendrycks) accuracy benchmark: four-way multiple-choice questions over 57 subjects. The frozen
`cais/mmlu` test and dev splits are committed and embedded in the binary — the test split (14,042 questions) is
the pool every run draws from; the dev split (5 exemplars per subject) is used only as few-shot prompt material
and is never queued or scored — so loading and sampling the questions needs no network access or dataset files on disk.

- **Run it:** `llm-benchmark web` → **Run MMLU** form (or `GET /run/mmlu`). Pick a model, a question count `n`
  (1 up to the embedded pool), and shots — exactly `0` (zero-shot) or `5` (five-shot, the paper standard). One
  queue item, and one result, is created per question. There is no agent selector and no Docker: each question is
  a direct, host-side `POST {inference_endpoint}/chat/completions` call — no agent, no sandbox — and the reply is
  graded inline against the frozen answer key (an unparseable reply counts as wrong).
- **Endpoint:** MMLU needs `inference_endpoint` (plus `api_key` when the server checks it) and calls it from the
  host. A remote endpoint must be the HTTPS address, e.g. `https://llama-swap.schell.io/v1` — plain HTTP must not
  be substituted for it.
- **Reproducible draws:** questions come from a seeded stratified sample across subjects. Leave the seed blank and
  one is generated and recorded; the same seed always draws the same questions, and the seed is stored on every
  result. With `retry=false` (default) questions that already have a saved result — graded correct or
  wrong alike (a QA transport failure saves no file, so "result file exists" means the question was
  answered) — or are already queued — are skipped; `retry=true` re-runs them. An optional per-run
  parallelism override (`1`–`64`) gives the batch its
  own concurrency lane and may exceed the global queue parallelism; blank inherits the global limit.
- **Results are isolated:** MMLU results live under `results/direct-{model}/mmlu/` and carry
  `category = "mmlu"`, with `language = <subject>` (e.g. `college_biology`) and `exerciseName = <question_id>`
  (e.g. `college_biology-0042`). The agent recorded on every item and result is `direct`; the model component of the run directory is sanitized (for example, a slash becomes `-`).
- **Ranking:** the MMLU ranking page (`/mmlu`, JSON at `/api/mmlu-ranking`) ranks models by accuracy over
  **distinct** completed questions — a question a model ran more than once counts once and the newest saved run
  wins — with a Wilson 95% confidence interval and a 100-question eligibility floor (below it a model is listed
  but unranked).
- **Out of the other views:** MMLU is correctness-only and stays out of `/scoring` and `/compare`, which keep
  their speed/token and side-by-side measurements.

### QA benchmark categories (GPQA Diamond, MMLU-Pro, AIME)

Three further **correctness-only** accuracy benchmarks run on the same direct path as MMLU — direct,
host-side chat-completions calls under the synthetic `direct` agent, no agent CLI and no Docker — and are
graded inline and deterministically (an unparseable reply counts as wrong):

- **GPQA Diamond** (`category = "gpqa"`): 198 graduate-level multiple-choice questions (A–D) across
  Biology, Chemistry and Physics; the choice shuffle is frozen at build time. Dashboard ranking page
  **`/gpqa`**, run form **`/run/gpqa`**.
- **MMLU-Pro** (`category = "mmlupro"`): 12,032 questions over 14 categories with 3–10 options, run in
  zero-shot or five-shot CoT mode (the run form picks). Dashboard ranking page **`/mmlupro`**, run form
  **`/run/mmlupro`**; an optional stratified subset (`?sample_n=N`) is schedulable via the API.
- **AIME 1983–2025** (`category = "aime"`): 1,020 competition-math problems with integer answers (MAA
  material — research/internal use only). Dashboard ranking page **`/aime`**, run form **`/run/aime`**;
  an optional year subset (`?years=YYYY,YYYY`) is schedulable via the API.

Results are isolated under `results/direct-{model}/gpqa/`, `results/direct-{model}/mmlupro/` and
`results/direct-{model}/aime/`. Each category ranks on its own accuracy page — Wilson 95% confidence
intervals, a 100-question eligibility floor — and stays out of `/scoring` and `/compare`. Like MMLU they
need `inference_endpoint` (plus `api_key` when the server checks it); their per-request timeout is
`qa.request_timeout_secs` (default 300), separate from `mmlu.request_timeout_secs`.

---

## Configuration Reference

`config.yaml` is read from the current working directory; override the path with `--config` or the `CONFIG_PATH` environment variable.

| Key | Type | Default | Description |
|---|---|---|---|
| `parallelism` | int | `1` | Number of concurrent exercises |
| `model` | string | — | Label used in result directory names; overridden by `--model` |
| `inference_endpoint` | string | auto-detected | Host-side OpenAI-compatible base URL, used for `GET /models`. Omit it and the local ports `8000`, `8080`, `9931` are probed at startup |
| `api_key` | string | — | Bearer token sent to `inference_endpoint` |
| `model_load_timeout_secs` | int | `600` | How long to wait for the model under test to be loaded before an exercise starts (minimum 120). See [Keeping the model loaded](#keeping-the-model-loaded) |
| `mmlu.request_timeout_secs` | int | `300` | Timeout in seconds for a single MMLU chat-completions request. MMLU runs are host-side, seconds-scale calls, so they get their own budget instead of `docker.timeout` |
| `qa.request_timeout_secs` | int | `300` | Timeout in seconds for a single chat-completions request for the QA categories (gpqa, mmlupro, aime) — separate from `mmlu.request_timeout_secs` |
| `docker.image` | string | `ghcr.io/dylanschell/llm-benchmark-runner:latest` | Runner image |
| `docker.work_dir` | string | `/workspace` | Working directory inside the container |
| `docker.timeout` | int | `300` | Per-exercise container timeout in seconds (minimum 10). Does **not** include pulling the image |
| `docker.pull_timeout` | int | `1800` | Timeout in seconds for pulling the runner image when it is not present locally |
| `docker.per_command_timeout` | int | `600` | Timeout for any single Bash tool call inside the container |
| `docker.memory` | string | `2g` | Container memory limit |
| `docker.environment` | list of maps | derived from `inference_endpoint` | Environment variables injected into the container — this is where the agent's endpoint goes. A local `inference_endpoint` sets `OPENAI_BASE_URL` to the same port on `host.docker.internal`; otherwise it defaults to `http://host.docker.internal:8080/v1` |
| `output.results_dir` | path | `../benchmark-results` | Where results are written. **Set this explicitly.** |
| `server.port` | int | `8081` | Dashboard port |

Command-line flags override the file: `--config`, `--model`, `--results-dir`, `--language`, `--exercise`, `--agent`, `--verbose`, `--retry`. Recognised environment overrides: `CONFIG_PATH`, `SERVER_PORT`, `PARALLELISM`, `RESULTS_DIR` (the last two apply to `llm-benchmark web`).

The table above is the summary; [docs/CONFIGURATION.md](docs/CONFIGURATION.md) is the full reference.

---

## Testing

```bash
# Run all tests
cargo test --workspace

# Run a specific crate's tests
cargo test --package benchmark-core

# Run a single test
cargo test --package benchmark-core -- exercise_runner::tests::test_find_exercise
```

---

## Contributing

1. Fork the repository
2. Create a feature branch
3. Make your changes
4. Run tests: `cargo test --workspace`
5. Submit a pull request

---

## License

MIT — see [`LICENSE`](LICENSE). Third-party components and the embedded Exercism exercise content are attributed in [`THIRD_PARTY_NOTICES`](THIRD_PARTY_NOTICES).

---

**Version:** 1.4.0
**Last Updated:** 2026-09-12
