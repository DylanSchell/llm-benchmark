# Architecture Overview

The LLM Benchmark Runner benchmarks autonomous coding agents against a curated Exercism exercise
suite (225 exercises across 6 languages). It runs an agent inside a Docker container against a
copy of an exercise, runs that exercise's tests, and records the result.

This document describes the Rust implementation. Every component, path and type named here exists
in the repository; the crate and module are given so a claim can be checked. An earlier revision of
this file described the original Java codebase (a `LanguageHandler` strategy, an exception
hierarchy, `BenchmarkController`) and was wrong about most of the internals — see `CHANGELOG.md`.

---

## System Context

```
                    ┌──────────────────────────────┐
                    │      llm-benchmark (src/)     │   one launcher binary
                    │  run │ web │ report │ token-  │
                    └───────┬──────────────┬────────┘
                            │              │
              ┌─────────────▼───┐     ┌────▼─────────────────────┐
              │ benchmark-cli   │     │ benchmark-web            │
              │ one-shot run    │     │ Axum dashboard + queue   │
              └─────────┬───────┘     └────┬─────────────────────┘
                        │                  │
                        └────────┬─────────┘
                                 ▼
                    ┌──────────────────────────┐
                    │  benchmark-core          │
                    │  ExerciseRunner          │
                    │  agents: reference, pi,  │
                    │  claude                  │
                    │  DockerClient            │
                    └────────────┬─────────────┘
                                 │  docker run
                                 ▼
                    ┌──────────────────────────┐
                    │  runner image            │
                    │  (separate artifact)     │
                    │  toolchains + agent CLIs │
                    └──────────────────────────┘
```

The runner image is built and versioned independently of the binaries; see
`docs/specs/runner-image.md`.

---

## Crates

| Crate | Role | Key items |
|---|---|---|
| `src/` (root) | Launcher binary | `Cli`/`Commands` (clap), `src/web.rs` maps web flags to env vars |
| `benchmark-cli` | One-shot CLI runner | `RunArgs`, `runner::create_agent` |
| `benchmark-web` | Axum dashboard | `AppState`, services, routes, `cluster` (Job + kube exec), `metrics`, `assets` |
| `crates/benchmark-types` | Shared types, no I/O | `config`, `exercise`, `agent`, `exercise_source`, `cancellation`, `reasoning`, `model`, `util` |
| `crates/benchmark-core` | Execution engine | `docker`, `sandbox`, `exercise_runner`, `agent`, `endpoint`, `httpbin`, `sweb_runner`, `sweb_grade`, `parallel`, `persistence` |
| `crates/benchmark-exercises` | Embedded exercise bundle | `EmbeddedSource` (`rust-embed`), `build.rs` |
| `crates/benchmark-exercises-build` | Build-time exercise assembler | fetch, prune, lock, verify |
| `crates/benchmark-sweb` | Embedded SWE-bench Lite bundle | `EmbeddedSource` (`rust-embed`), `build.rs` |
| `crates/benchmark-sweb-build` | Build-time SWE-bench Lite assembler | fetch from `TASKS_REF`, lock, verify |
| `crates/benchmark-mmlu` | Embedded MMLU question pool | frozen `cais/mmlu` test/dev splits (committed JSONL); re-exports the generalized QA machinery from `benchmark-qa` unchanged |
| `crates/benchmark-qa` | Embedded QA dataset bundle + runtime machinery | GPQA/MMLU-Pro/AIME pools (`rust-embed`), `QaItem` dispatch, prompt builders, letter + integer grading, seeded RNG and stratified sampler (generalized out of `benchmark-mmlu`) |
| `crates/benchmark-qa-build` | Build-time QA dataset sourcing | pin lock model (`qa.lock.yaml`), verified curl downloads, GPQA/MMLU-Pro/AIME converters, sha256 verification, `repin` tool |
| `benchmark-reporter` | Markdown report generator | `ReportArgs` |
| `benchmark-token-report` | Token statistics report | `TokenReportArgs` |

`benchmark-types` is the leaf: it holds the `Config` schema, the `Exercise` domain model, the
`Agent` trait and `AgentResult`, and has no Docker or HTTP dependency.

---

## `benchmark-web` internals

```
AppState (routes/mod.rs)
├── service:  BenchmarkService      ← the facade
│   ├── session_manager: SessionManager      in-memory session registry
│   ├── queue_processor: QueueProcessor      pending work + workers
│   ├── result_service:  ResultService       scans/caches result files
│   └── exercise_runner: ExerciseRunner      the actual execution engine
├── shutdown_flag: Arc<AtomicBool>
└── metrics: Metrics                Prometheus counters (metrics.rs)

models/     session.rs, queue.rs, queue_item.rs, status.rs
routes/     benchmark.rs, compare.rs, exercise.rs, mmlu.rs, qa.rs, mmlupro.rs, aime.rs,
            aoc.rs, queue.rs, result.rs, results.rs, scoring.rs, sweb.rs
services/   session_manager.rs, benchmark_executor.rs, queue_processor.rs,
            result_service.rs, benchmark_service.rs
assets.rs   templates + static files embedded with rust-embed
```

- **`BenchmarkService`** coordinates the other three services and is what the routes talk to.
- **`BenchmarkExecutor`** turns a queued item into an agent run.
- **`ResultService`** is the read side: it walks the results directory, parses result files and
  (for token accounting) the Claude Code and pi log entries, and caches the summaries the
  dashboard renders.
- **`AppState`** is cloned into every handler; there is no global mutable state beyond the
  services' own locks.

---

## Module map

The real tree, not an aspirational one:

```
src/
  main.rs                  # clap subcommands -> the crates below
  web.rs                   # web subcommand flags -> WebOverrides (data, not env)

benchmark-cli/src/
  lib.rs                   # RunArgs, config loading, CLI overrides
  runner.rs                # create_agent(AgentKind, DockerClient, verbose) + orchestration

benchmark-web/src/
  lib.rs                   # wiring: build the services, start Axum
  config.rs                # AppConfig from config.yaml + env
  assets.rs                # embedded templates and static files
  metrics.rs               # Prometheus text endpoint
  models/                  # session, queue, queue_item, status
  routes/                  # one module per feature area
  services/                # session_manager, benchmark_executor, queue_processor,
                           # result_service/, benchmark_service
    result_service/        # mod.rs (types + cache), load.rs, query.rs, mmlu.rs, qa.rs,
                           # statistics.rs, scoring.rs, trace.rs
  cluster/                 # mod.rs (PodSandbox/Factory), job.rs (Job manifest),
                           # exec.rs (kube exec), tar.rs (workspace sync)

crates/benchmark-types/src/
  config/mod.rs            # Config and friends, defaults, validation
  exercise/mod.rs          # Exercise
  exercise_source.rs       # ExerciseSource trait (+ mode())
  agent/mod.rs             # Agent trait, AgentKind, AgentResult
  cancellation.rs          # CancellationToken
  reasoning.rs             # ThinkingLevel, ReasoningConfig, ReasoningRegistry
  model/mod.rs             # Claude Code stream-json types (log parsing)
  util/mod.rs              # supported_languages_set, recover_poisoned, ...

crates/benchmark-core/src/
  lib.rs                   # run_benchmark entry point
  exercise_runner/mod.rs   # ExerciseRunner
  agent/{reference,claude,pi}.rs + *_message_processor.rs
  agent/{exercise_files,test_patches}.rs
  docker/{client,stream_parser,watchdog}.rs
  sandbox.rs              # Sandbox/SandboxFactory trait, DockerSandbox
  endpoint.rs              # local model-server discovery
  model_caps.rs            # endpoint capability metadata (meta.llamaswap) -> pi reasoning config
  httpbin.rs              # host-DNS resolution of the pinned httpbin stand-in address
  sweb_runner.rs          # SWE-bench Lite: materialize, run_eval_and_grade, SwebRunner
  sweb_grade.rs           # Rust port of grade.py (sympy/pytest/django, strict F2P)
  model_load.rs            # pre-exercise "is the model resident?" gate
  mmlu_client.rs           # direct OpenAI-compatible chat-completions client for MMLU (cancel-aware, bounded retries)
  parallel/mod.rs          # ParallelExecutor (semaphore)
  persistence/mod.rs       # ResultPersister, ResultSummary

crates/benchmark-exercises/       # rust-embed over the staged bundle
crates/benchmark-exercises-build/ # fetch + prune + lock + verify
crates/benchmark-sweb/            # rust-embed over the staged SWE-bench Lite bundle
crates/benchmark-sweb-build/      # fetch from TASKS_REF + lock + verify
crates/benchmark-mmlu/            # frozen MMLU test/dev splits — committed JSONL, embedded with include_str!
  lib.rs                         # question model; re-exports the generalized QA machinery
                                  # (SeededRng, stratified_sample, parse_answer, build_prompt, …)
                                  # from benchmark-qa unchanged
  dataset.rs                     # embedded JSONL loading, pool accessors, few-shot exemplars
  data/                          # test.jsonl / dev.jsonl + manifest.json (sha256 provenance)
crates/benchmark-qa/              # QA dataset bundle + runtime machinery (GPQA/MMLU-Pro/AIME)
  lib.rs                         # QaPoolItem/QaItem traits, prompt builders, letter + integer
                                  # grading, seeded RNG, stratified sampler — generalized out of
                                  # benchmark-mmlu; MMLU re-exports everything (one-way dependency)
  gpqa.rs / mmlupro.rs / aime.rs # per-category pools (rust-embed over target/qa-bundle) + prompt renderers
  build.rs                       # fetch/verify/convert pipeline against qa.lock.yaml, staged under
                                  # target/qa-bundle (third-party dataset content never committed)
crates/benchmark-qa-build/        # build-time dataset sourcing: pin lock (qa.lock.yaml), verified
                                  # curl downloads, per-dataset converters, sha256 verification, repin
```

Everything under `target/exercises-bundle/` is generated; third-party exercise content is never
committed.

---

## Data Flow

### CLI: one exercise

```
llm-benchmark run --language java --exercise series
  │
  ├─ RunArgs parsed (clap)                       benchmark-cli/src/lib.rs
  ├─ Config::load_or_default(--config)           crates/benchmark-types/src/config
  ├─ endpoint::resolve_endpoints(&mut config)    probes 8000/8080/9931 if unconfigured
  ├─ DockerClient::new(config.docker)
  ├─ create_agent(AgentKind, client, verbose)    benchmark-cli/src/runner.rs
  │
  └─ ExerciseRunner::run_exercises               crates/benchmark-core/src/exercise_runner
       │
       └─ for each exercise:
            0. model_load gate                   model_load.rs (load the model off-clock)
            1. materialize into a temp dir       agent/exercise_files.rs
               (EmbeddedSource bytes + file modes, reference solution withheld)
            2. patch tests                       agent/test_patches.rs
            3. agent.run_exercise(...)           reference | pi | claude
            4. docker run the test command       docker/client.rs
            5. AgentResult -> ResultPersister    persistence/mod.rs
```

### Web: queue to result

```
POST /api/benchmark/queue/schedule
  │
  ├─ BenchmarkService::schedule_batch_with_retry   -> one BenchmarkQueueItem per language
  ├─ QueueProcessor holds them as PENDING
  └─ workers (up to QueueConfig::parallelism)
       │
       └─ BenchmarkExecutor
            ├─ creates a BenchmarkSession (RunStatus::RUNNING)
            ├─ runs the same ExerciseRunner path as the CLI
            ├─ streams output to the session's broadcast channel -> GET /api/benchmark/{id}/stream
            ├─ single-exercise runs (sweb, single-language polyglot): the worker slot is
            │  released at agent-phase end; the session goes GRADING and verification
            │  (trace + tests/eval + grading) continues in a detached task on the item's
            │  pod, finalizing session + queue item when the verdict lands
            └─ marks it COMPLETED or FAILED

GET /results  ->  ResultService (cache, refreshed by POST /api/results/refresh)
```

The CLI does not use sessions or the queue; it runs inline and exits (and keeps grading inline —
the handoff is a web/queue feature). Multi-language and batch sessions also keep grading inline.

### Exercise materialization

Exercises are compiled into the binary by `rust-embed`, so a run needs no checkout. The build
stages a pruned copy of the pinned Exercism tracks and records non-default file modes (the 47
`gradlew` scripts, which are executable) in a manifest, because `rust-embed` carries bytes and not
permissions. At run time `exercise_files.rs` writes the files into a fresh temp directory, applies
those modes, withholds the reference solution, and mounts that directory into the container.

### SWE-bench Lite

SWE-bench Lite is its own category (`Category::Sweb`, serde `"sweb"`), isolated from Exercism and
AoC 2015: queue items carry `category = sweb`, results are namespaced under
`results/{agent}-{model}/sweb/`, and scoring/compare views select one category at a time.

Each instance runs in its own per-instance task image (`[<registry>/]<sweb.image_prefix><instance_id>:<image_tag>`)
instead of the shared runner image. The harness materializes the instance's assets from the
embedded bundle (`problem_statement.md`, `eval.sh`, `tests.json`, `gold.patch`) into a temp host
dir mounted at `/workspace`; the repository lives at `/testbed` inside the image. The agent edits
`/testbed`, then `eval.sh` — which applies the test patch itself — runs and its output is graded by
the Rust port of `grade.py` against `tests.json` (`FAIL_TO_PASS` / `PASS_TO_PASS`, strict F2P,
ANSI stripping, `>>>>> End Test Output` sentinel). The reference agent applies `gold.patch` first;
`pyvista__pyvista-4315` is included but explicitly not graded (its oracle is known-broken) and is
excluded from scoring.

Agents are injected the same way as Exercism: locally, `DockerConfig.agent_image` makes the
session container pull `/opt/pi` + `/opt/agent-ext` out of the agent image and install them into
the task image (the session container is persistent, so edits survive to `eval.sh`); in cluster
mode the Job's initContainer copies them into `/agent` and `/agent-ext`.

### MMLU

MMLU is a correctness-only category (`Category::Mmlu`, serde `"mmlu"`; the lenient parser also accepts the
legacy alias `"hendrycks"`). It has no execution path through `ExerciseRunner`, Docker or the sandbox: queue
items carry `category = mmlu` and `agent_name = direct`, and `BenchmarkExecutor::execute_mmlu` answers each
question with a direct, host-side `POST {inference_endpoint}/chat/completions`
(`benchmark-core/src/mmlu_client.rs` — bounded retries on 429/5xx/connection errors, cancellation raced
against the send *and* the body read) and grades the reply inline with `benchmark_mmlu::parse_answer` (an
unparseable reply counts as wrong). The result is saved under `results/direct-{model}/mmlu/`, newest run
overwrites, `attempts` increments. Because there is no agent phase, MMLU never enters the detached-grading
(GRADING) handoff — the item completes or fails inline.

Scheduling (`/api/mmlu/queue/schedule`) draws `n` questions with the seeded stratified sampler
(`benchmark-mmlu`) and queues one item per question. The batch runs on the global worker semaphore by
default; an optional per-run parallelism override (1..=64) moves it onto its own **batch-scoped concurrency
lane** — a per-batch semaphore in `QueueProcessor`, keyed by the batch id recorded on every item, that may
exceed the global queue parallelism.

MMLU stays out of the other measurement views: `/scoring` excludes `mmlu` results (there is no MMLU scoring
category at all), `/compare` never offers them as rows or models, and the ranking that does exist (`/mmlu`,
`result_service/mmlu.rs`) is accuracy over distinct questions — newest result wins — with Wilson 95% CIs and
a 100-question eligibility floor.

**httpbin mapping.** Six `psf/requests` instances call `httpbin.org`; live httpbin.org has drifted
and produces false positives, so runs must reach the pinned stand-in. `benchmark-core/src/httpbin.rs`
resolves its address once at startup by a host-side DNS lookup of `docker.httpbin.resolve_from`
(`httpbin.schell.io`) and never hardcodes it; the mapping is a `docker run --add-host <host>:<addr>`
flag locally and a pod `hostAliases` entry in cluster mode. Injected always (not category-gated).

### QA benchmark categories (GPQA Diamond, MMLU-Pro, AIME)

GPQA Diamond (`Category::Gpqa`, serde `"gpqa"`), MMLU-Pro (`Category::MmluPro`, serde `"mmlupro"`) and
AIME (`Category::Aime`, serde `"aime"`) are three further correctness-only categories on the same direct
path as MMLU; the lenient parser also accepts the parse-only aliases `gpqa-diamond`, `mmlu-pro` and
`mmlu_pro`. Queue items carry `category` and `agent_name = direct` (`QA_AGENT`), and
`BenchmarkExecutor::execute_qa` dispatches the four QA categories to their own paths
(`execute_qa_mmlu`/`execute_qa_gpqa`/`execute_qa_mmlupro`/`execute_qa_aime`). Like MMLU they never enter
`ExerciseRunner`, Docker or the sandbox: each question is answered with a direct, host-side
`POST {inference_endpoint}/chat/completions` (`benchmark-core/src/mmlu_client.rs` — bounded retries,
cancellation-aware) built by `MmluClient::from_qa_config`, whose per-request timeout reads
`qa.request_timeout_secs` (the MMLU path keeps `mmlu.request_timeout_secs`), and graded inline and
deterministically by `benchmark_qa::grade` — the letter family for GPQA and MMLU-Pro, the integer family
for AIME (an unparseable reply counts as wrong). Results are saved under `results/direct-{model}/{category}/`
and carry the additive `qa_*` fields (`docs/RESULT_FORMAT.md`).

The datasets are sourced at **build time**, never committed: `benchmark-qa`'s `build.rs` loads the pin lock
(`qa.lock.yaml`), fetches each locked artifact with verified `curl` downloads, decrypts/converts it (GPQA:
the password-protected ZipCrypto `dataset.zip` → CSV → frozen-shuffle JSONL; MMLU-Pro: the pinned parquet
splits → test-pool + validation-exemplar JSONL; AIME: the pinned parquet → pool JSONL, 15 truncated rows
excluded per the lock), sha256-verifies every stage against the lock, and stages the result under
`target/qa-bundle`, which `rust-embed` embeds (one bundle, three pools). A build never rewrites the lock:
pin drift is a hard error carrying a re-pin instruction, and only the `repin` binary
(`cargo run -p benchmark-qa-build --bin repin`) writes it, after every pin verifies.

The runtime machinery lives in `benchmark-qa`, generalized out of `benchmark-mmlu` (seeded RNG,
stratified sampler, letter/integer parsers, prompt builders, and the category-parameterized `QaItem` +
`qa_build_prompt` + `grade` dispatch surface). The dependency is **one-way: `benchmark-mmlu` →
`benchmark-qa`** — the MMLU crate re-exports the moved items unchanged, so every existing MMLU call site
keeps working, and `benchmark-qa` depends on neither `benchmark-mmlu` nor any web/execution crate.

Scheduling differs per category (all through the batch-scoped concurrency lane MMLU introduced): GPQA
queues the full embedded 198 (no sampling — the choice shuffle is frozen at build time); MMLU-Pro queues
the full embedded 12,032 by default, with an optional stratified subset via `?sample_n=N` at a fixed seed
and a 0/5-shot CoT mode; AIME queues the full embedded 1,020, with an optional pure membership filter on
the competition year via `?years=YYYY,YYYY` (no sampling, no seed).

The three categories stay out of the other measurement views exactly like MMLU — `/scoring` and `/compare`
exclude all four QA categories through `AgentResult::is_qa()` — and each ranks on its own page (`/gpqa`,
`/mmlupro`, `/aime`), served by the generic QA ranking (`result_service/qa.rs`): accuracy over distinct
completed questions, newest saved run wins, Wilson 95% CIs and a 100-question eligibility floor, with
per-group breakdowns (GPQA domains, MMLU-Pro categories, AIME years).

### Endpoint resolution

`benchmark-core/src/endpoint.rs` runs once at startup. If `inference_endpoint` is configured it is
used as-is; otherwise the local ports 8000, 8080 and 9931 are probed concurrently for
`/v1/models`, and the first answer whose body has a `data` array wins. A loopback endpoint is also
handed to the container as `OPENAI_BASE_URL` on `host.docker.internal`; a remote one is not.

### Model load gate

`benchmark-core/src/model_load.rs` runs before *every* exercise, on the host, and keeps a
load-on-demand server (llama-swap) from billing a weight swap to whichever exercise triggered it.
It reads `status.value` from `GET {inference_endpoint}/models`, confirms readiness with
`state` from `GET {root}/running` — a `loaded` model can still be `starting` — and when the model
is not up it sends a one-token `chat/completions` to make the server load it and polls until the
state changes, up to `model_load_timeout_secs`.

Three properties keep it out of the way. It is **before** `agent.run_exercise`, so nothing it waits
for reaches `duration_ms`. It **degrades to silence**: no endpoint, a model served by a peer, or a
server that reports no `status` at all means no request is sent and no wait happens. And it **never
fails a run**: a timeout is a warning, and the exercise proceeds to fail on its own merits if the
model really is unreachable.

`ExerciseRunner` owns the gate and shares it with every clone (and with `AocRunner`), serialising
waits on one lock: two exercises asking for two models at once would otherwise make the server
evict one load to begin the other, leaving both waiting for a model that is no longer loading.

Verify it against a running server without touching the load state (read-only, opt-in):

```bash
LLM_BENCHMARK_LIVE_ENDPOINT=http://localhost:8080/v1 \
  cargo test -p benchmark-core --lib model_load -- --ignored
```

### Scoring and ranking

`ResultService::calculate_scores` measures each successful run against the best successful run of
*that* exercise, as a ratio: `speed = fastest_model_time / model_time`, `tokens = fewest_tokens / tokens`.
Model time comes from the trace (`model_time_ms`); wall time is a fallback for old results that lack a
timing trace.
A ratio rather than a min-max spread, because a spread is field-relative — it pins the slowest run to
zero and moves every model's score when a competitor is added or filtered out. Twice as slow is 50%
in any view.

`get_model_scores` ranks models in **two tiers**: everything that passed every expected exercise
first, then everything else. The tier is a sort key and not a weight, because no weighting can
express "flawless beats flawed" — under the old `0.7/0.2/0.1` sum a model failing a fifth of the set
out-earned a flawless one on speed. Inside a tier the composite is `0.95·speed + 0.05·tokens`, or
`0.70·correctness + 0.25·speed + 0.05·tokens` below the tier boundary: model time decides, and the
whole token range is worth less than a 5% difference in it.

The success-rate denominator is the authoritative expected set for the selected category, never
the cached set, so skipping exercises cannot flatter a model; speed and token scores average over
successful runs only, so a failure costs a model correctness once rather than correctness and speed.
The category (`exercism` default, `aoc2015`, `sweb`) selects both the rows and the denominator:
Exercism's exercise set, the 25 AoC days, or the 323 SWE-bench Lite instances minus the not-graded
`pyvista__pyvista-4315`. Categories never mix; `quick` is an Exercism-only subset.
`total_duration` is wall time summed over every attempt, the same set `total_tokens` counts, and
`total_model_time`/`total_tool_time` are reported separately; the ranking table prints the split,
where seeing both is the point: the
percentage says how fast a model was on what it passed, the time says what the run cost.
Results from another category are excluded from the view (AoC days, SWE-bench instances and MMLU
questions never count against an Exercism denominator). The reference agent's baselines are excluded for a sharper
reason: it copies the track's solution (or applies `gold.patch` for SWE-bench) and calls no model,
so it is always correct and always fast — left in, it would sit on top of the perfect tier *and* set
the duration every scored model is measured against. Both rules are predicates on `IndividualResult`
(`is_aoc2015`, `is_sweb`, `is_mmlu`, `is_reference_agent`) so the compare view can share them. The constants and
the reasoning for each weight are in `result_service/scoring.rs`.

---

## Execution Lifecycle

### `RunStatus`

Six states, defined in `benchmark-web/src/models/status.rs`:

```
PENDING ──▶ RUNNING ──┬──▶ COMPLETED
                      ├──▶ FAILED
                      ├──▶ GRADING ──┬──▶ COMPLETED
                      │              ├──▶ FAILED
                      │              └──▶ CANCELLED
                      └──▶ CANCELLED
```

`GRADING` means the agent phase finished and verification (tests/eval + grading) is still running
in a detached task on the item's pod; the grading task owns the terminal transition (a
`FinalizeGuard` guarantees it fires exactly once, including on panic — as FAILED — and a user
cancellation during GRADING wins and is never overwritten). `is_active()` is
`PENDING | RUNNING | GRADING`. There is no `PAUSED`/`RESUMED`: pausing a benchmark run is
not implemented, and the queue's pause/resume endpoints described by an earlier revision of this
document do not exist.

### Queue item lifecycle

`QueueItemStatus` (`models/queue_item.rs`) uses the same six names:

```
PENDING ──▶ RUNNING ──┬──▶ COMPLETED
                      ├──▶ FAILED     ──▶ (retry -> PENDING)
                      ├──▶ GRADING ──▶ COMPLETED / FAILED / CANCELLED
                      └──▶ CANCELLED
```

A handed-off item goes RUNNING → GRADING (`mark_grading_current`) and its terminal transition is
owned by the detached grading task — `complete_current`/`fail_current`/`cancel_item` are all
no-ops against an already-terminal item, so a cancel racing the verdict never double-writes.
`POST /api/benchmark/queue/retry/{id}` moves a failed item back to `PENDING`. There is no dead
letter queue, and `clear-terminal` simply deletes finished items.

---

## Design Patterns That Are Actually Present

### 1. Agent dispatch — `AgentKind` plus one trait

`AgentKind` (`benchmark-types/src/agent/mod.rs`) is an enum with `Reference`, `Claude`, `Pi`, a
`FromStr` and a `Display`. `Agent` is a trait with `run_exercise`,
`run_exercise_with_timeout`, `get_name` and `set_cancellation_token`. Construction is a plain
`match` on the enum, repeated at three sites (`benchmark-cli/src/runner.rs`,
`benchmark-web/src/services/benchmark_executor.rs`, `benchmark-core/src/lib.rs`) — adding an agent
means touching all three.

### 2. Facade — `BenchmarkService`

`BenchmarkService` (`services/benchmark_service.rs`) presents the routes with a small surface and
coordinates `SessionManager`, `QueueProcessor`, `ResultService` and `ExerciseRunner`. Handlers hold
`AppState` and never reach into a subservice directly.

### 3. Infrastructure boundary — `Sandbox` over `DockerClient`

`benchmark-core/src/sandbox.rs` names the execution boundary: `Sandbox` has the three operations
the agents used from `DockerClient` (`run`, `run_with_callback`, `run_with_env`) plus
`environment`, and `SandboxFactory` creates one sandbox per exercise. Agents hold a factory and
build a `SandboxCommand`; they never construct a `docker run` or a kube exec request.

`DockerSandbox`/`DockerSandboxFactory` delegate to `benchmark-core/src/docker/client.rs`, which
builds and spawns the `docker` CLI. That keeps the local path byte-for-byte as it was: registry
auth, the credential helper, streaming and `host.docker.internal` are inherited rather than
reimplemented. `PodSandbox` (`benchmark-web/src/cluster/`) implements the same trait with the
kube exec API: one Job per exercise, tar in/out of the pod workspace, a kube-exec `pkill`
watchdog, and Job deletion on cancel or drop.

### 4. Semaphore-bounded concurrency — `ParallelExecutor`

`benchmark-core/src/parallel/mod.rs` bounds in-flight async tasks with a `tokio::sync::Semaphore`
rather than a thread pool, and returns results in input order.

### 5. Broadcast channels for streaming

A session owns a broadcast channel, so several subscribers can watch one run. `GET
/api/benchmark/{id}/stream` takes a receiver and turns it into server-sent events.

### 6. Embedded assets — `rust-embed`

Templates and static files are compiled into the binary (`benchmark-web/src/assets.rs`), the same
approach the exercise bundle uses. `TEMPLATES_DIR` and `STATIC_DIR` are development-only overrides.

For the patterns that exist only as names carried over from the Java codebase, see `ROADMAP.md`.

---

## The Docker Contract

`build_docker_run_command` (`docker/client.rs`) produces, per exercise:

```
docker run --name bench-<hex> \
  -w <work_dir> -m <memory> \
  -e KEY=VAL … \
  -v <temp_dir>:/workspace \
  -v <temp_dir>/.claude:/home/runner/.claude \
  [-v <pi_volume>] \
  <image> <command…>
```

Worth being explicit about, because the previous revision implied otherwise:

- **No `--rm`.** A finished container persists as `bench-<hex>` until it is removed; the client
  sweeps `bench-*` containers with `docker ps --filter name=bench-` on cleanup.
- **No `--network`, so containers get Docker's default bridge network.** That is required — the
  agent has to reach a model server, usually via `host.docker.internal`.
- **No `--pull`, so the default `missing` applies** and a missing image is fetched automatically.
  The client pre-pulls through `ensure_image_present` so the download is not charged against the
  run's timeout, with its own budget (`docker.pull_timeout`, default 1800s).
- One container per exercise, one `docker run` process per exercise.

In cluster mode the same contract is a Job plus execs: the sandbox image is the Job's container
(`sleep 3600`), pi is injected from the agent image by an initContainer, the app tars the exercise
into `/workspace`, and the per-Bash-call watchdog execs `pkill` in the pod. See
[docs/K8S_MIGRATION.md](K8S_MIGRATION.md).

Timeouts, from shortest to longest:

| Control | Config | Default | Enforces |
|---|---|---|---|
| Bash tool call | `docker.per_command_timeout` | 600s | `CommandWatchdog` kills the in-container command via `docker exec` |
| Whole exercise | `docker.timeout` | 300s | The `docker run` process |
| Image pull | `docker.pull_timeout` | 1800s | `docker pull`, once per machine |

`StreamParser` reads the agent's stdout, recognises Bash tool-call boundaries in both Claude
Code's `stream-json` and pi's event stream, and starts/stops the per-command watchdog. A liveness
loop polls `docker ps -a` every 5s and aborts the run only when the container is genuinely gone —
a container that has not started yet (still pulling) is not treated as a failure.

---

## Configuration Flow

```
config.yaml (optional)  ──▶  Config::load_or_default
        │                         │
        │                         └── serde defaults fill every unset field
        ▼
environment: CONFIG_PATH, SERVER_PORT, PARALLELISM, RESULTS_DIR
        │
        ▼
CLI flags   ── for `web`, the flags *are* env vars (src/web.rs)
```

A missing file is not an error; a file that exists but cannot be parsed is. Unknown keys are
silently ignored. `Config::validate()` runs on `run` and rejects `parallelism < 1`, an empty
`docker.image`, `docker.timeout < 10`, an empty `docker.memory` and an empty
`output.results_dir`. Details and the keys that have no effect: `docs/CONFIGURATION.md`.

---

## Error Handling

Typed errors where a caller might branch, `anyhow` where the only reader is a human:

| Boundary | Shape |
|---|---|
| Binaries (`src/`, `benchmark-cli`, the two reporters) | `anyhow::Result<T>`, `.context()` describing the attempt |
| Library API (`benchmark-types`) | `thiserror` enums — `ConfigError` today, `#[non_exhaustive]`, boxed cause |
| The `Agent` trait and other dynamic boundaries | `AgentError` = `Box<dyn std::error::Error + Send + Sync + 'static>` |
| Web handlers | `Json` bodies; the handler never returns a 5xx for a domain error |

Two formatting rules, both from `.agents/skills/error-handling-basics`: `Display` names only its
own failure and never its source (reporters walk `.source()` separately, so interpolating it prints
the same sentence twice), and context says what was attempted — `failed to read config from "x"`,
not `file not found`.

Known gap: `DockerClient` and the agent adapters still return `anyhow`/`AgentError`, so no caller
can distinguish "image pull failed" from "container vanished". The target shape is one `thiserror`
enum per subsystem behind an opaque public type, which touches the `Agent` trait, `DockerClient`,
and every caller of both.

Two conventions follow from that:

- **Handlers report failures in the body, usually with HTTP 200** (for example an unknown session
  returns `{"error": "Session not found"}`). `result.rs` does use 404 and `queue.rs` uses 400. See
  `docs/API.md`.
- **A poisoned lock must not take the process down.** `benchmark_types::util::recover_poisoned`
  exists because `.unwrap()` on a `std::sync::Mutex` poisoned by one panicking request thread would
  panic on every later request.

Validation is fail-fast at startup and before a run: `Config::validate()` returns
`Result<(), ConfigError>` with one variant per rule (each carrying the floor and the rejected
value), and the exercise manifest is checked the same way.

---

## Testing

| Kind | Where | What it covers |
|---|---|---|
| Unit tests | `#[cfg(test)]` in each crate | Config defaults and validation, endpoint probing against real ephemeral TCP servers, the model-load gate against a fake llama-swap, container-state classification, the exercise assembler, mode restoration, template rendering |
| Integration tests | `benchmark-web/tests/` | `template_rendering.rs`, which renders the dashboard/run/scoring templates |
| Network-gated tests | `benchmark-exercises-build`, `benchmark-web/src/cluster/` | Cloning a pinned track; the fidelity check against a local polyglot checkout; two live-cluster tests (Job create/exec/tar and a reference exercise in a pod) |

No test count is recorded here. An earlier revision of this document quoted one; it went stale, and
a stale count is worse than none, because a reader who disagrees with it cannot tell which side is
wrong. Run the suite for the current figure.

Some tests are `#[ignore]`d: they need infrastructure the suite must not assume — a kubeconfig and
cluster images, a live model endpoint, a running dependency mirror, a local `POLYGLOT_DIR` checkout
of the aggregator this project deliberately does not use — and are opt-in rather than part of the
default run.

There is no coverage tooling and no coverage threshold; an earlier revision of this document quoted
percentages that nothing measures. CI runs, as separate steps:

```
./build.sh docker-verify                                            # docker-inputs job
cargo fmt --all --check                                             # lint job
cargo clippy --all --workspace --all-targets -- -D warnings         # lint job
cargo test --release --workspace --lib --bins --tests --locked      # build job
"<binary>" --help for all four binaries                             # build job
git diff --exit-code -- exercises.lock.yaml                          # build job
```

`./build.sh lint` runs the same two lint commands locally. Clippy is at zero warnings on `main`, so
`-D warnings` is the standing rule: silence a lint at its site with a reason (see the
`upper_case_acronyms` allow on `RunStatus`, whose SCREAMING_CASE names are serde wire format) rather
than relaxing the gate.

---

## Deployment

Artifacts, versioned together:

```
llm-benchmark-<version>-{linux,macos}-{x64,arm64}.tar.gz   the binaries
ghcr.io/dylanschell/llm-benchmark-sandbox:<version>         clean toolchains (no agent CLI)
ghcr.io/dylanschell/llm-benchmark-agent:<version>           pi + extensions
ghcr.io/dylanschell/llm-benchmark:<version>                 the binary + pi (dashboard)
ghcr.io/dylanschell/llm-benchmark-runner:<version>          sandbox + agent, local runs only
```

- The binaries are four executables (`llm-benchmark`, `benchmark-cli`, `benchmark-reporter`,
  `benchmark-token-report`) plus `README.md`, `LICENSE` and `THIRD_PARTY_NOTICES`. Exercises and
  templates are inside the binaries, so a tarball install needs no supporting files.
- The images are split so the agent under test is packaged independently of the toolchains: the
  **sandbox** carries the language toolchains, the **agent** image carries pi (+ optional Claude
  Code), and the **app** image carries the binary + pi for the dashboard. The **runner** image is
  the local convenience image (sandbox + agent assembled) and keeps the historical name for
  `config.yaml`/`DockerConfig::default_image()`; the cluster uses the three separate images.
  The sandbox/agent/app images are built arm64 for the cluster by CI; the local runner is
  published multi-arch (`linux/amd64`, `linux/arm64`) as an OCI index.
- Cluster execution uses those three images directly: `sandbox.mode: cluster` creates one Job per
  exercise from the sandbox image, injects pi/extensions from the agent image, and the app pod
  (app image) drives it with kube exec. `llm-benchmark-runner` is never used in the cluster.
- `Cargo.toml` is the single source of truth for the version; `docker/runner.lock` pairs the image
  inputs with it, and `build.sh docker-verify` fails if the two disagree. A version bump therefore
  requires an image rebuild.
- The web server binds `0.0.0.0` and has **no authentication**; put it behind a trusted boundary.

---

## Performance Considerations

- **Concurrency** is bounded by `parallelism` (default 1). In the web server this is
  `QueueConfig::parallelism`, surfaced as `active_workers` / `parallelism_limit`; the CLI runs
  exercises through `ParallelExecutor`.
- **Memory** is capped per container by `docker.memory` (default `2g`). Result files are read from
  disk and cached by `ResultService` rather than held in one large structure, which is why a large
  results directory is workable. The cache holds only core result data: the large `output`
  attachment (the agent's final message, ~63 KB on average) is externalised into a sidecar
  `output_{prefix}.txt` next to each result JSON by a startup migration and read on demand by the
  result detail page — keeping it resident cost the web pod its 4Gi limit.
- **Each run materializes a fresh temp directory**, so setup cost is paid per exercise; the
  exercise bytes themselves are in the binary.
- **The image pull is once per machine**, not per exercise.
- **The dashboard renders tables server-side.** `/results` paginates (200 rows per page) and sorts
  server-side, so its response stays bounded even with tens of thousands of results; `/scoring`
  remains the heavy page.

---

## Security Considerations

- **Isolation is the container**, with a memory limit and two volume mounts, both inside the
  per-run temp directory (`/workspace` and `.claude`).
- **Containers are not network-isolated.** They use the default bridge so the agent can reach a
  model server. This is a requirement of the design, not an oversight.
- **The agent CLIs run with permission checks bypassed** (`--dangerously-skip-permissions` for
  Claude Code) because there is no interactive terminal to approve anything. The container is what
  contains that, so the trust decision is about the image and the exercise content, not the flags.
- **Agents are given no host credentials by default.** Anything they can reach is something the
  caller put in `docker.environment`.
- **The web server has no authentication or rate limiting**, and schedules work and reads results
  for anyone who can reach the port.
- Result files are read back and parsed, and the parsed content is model-generated, so it is
  handled through explicit serde types rather than assumed well-formed. `safe_truncate` exists
  because log output is truncated for display, and slicing a UTF-8 string at an arbitrary byte
  offset would panic instead of merely shortening the text.

---

## Future Work

See `ROADMAP.md`, which tracks the known structural issues (duplicate `AgentResult`/`ExerciseResult`
types, the crate-boundary leaks, splitting `benchmark-web/src/lib.rs`, the unused `parallel`
wrapper). This document describes what exists; that one describes what should change.

---

## Related Documentation

- [Configuration Reference](CONFIGURATION.md)
- [API Documentation](API.md)
- [Developer Guide](DEVELOPER.md)
- [Result Format](RESULT_FORMAT.md)
- [Exercise Selection](EXERCISE_SELECTION.md)
- [Embedded Exercises spec](specs/embedded-exercises.md)
- [Runner Image spec](specs/runner-image.md)
