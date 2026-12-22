# Changelog — v1.8.0: MMLU and three QA benchmark categories (GPQA Diamond, MMLU-Pro, AIME)

New benchmark category: **MMLU** (Hendrycks). The frozen `cais/mmlu` test (14,042 questions over 57
subjects) and dev (285 exemplars) splits are committed as JSONL and embedded in the binary, with sha256
provenance in `data/manifest.json` and a hash-verification test guarding accidental edits
(`docs/adr/0001-commit-mmlu-dataset.md`). Runs are direct, host-side OpenAI-compatible chat-completions
calls — no Docker, no agent, no sandbox — scheduled from the `/run/mmlu` form
(`/api/mmlu/queue/schedule`): one queue item and one result per question, 0- or 5-shot (dev-split
exemplars only), seeded stratified draws (blank seed generates and records one; the seed lands on every
item and result), an optional per-run parallelism override (1–64) on a batch-scoped concurrency lane that
may exceed the global queue limit, and inline grading against the frozen answer key (an unparseable reply
counts as wrong). Results land under `results/direct-{model}/mmlu/` (`category = "mmlu"`, agent
`direct`, additive `mmlu_seed`/`mmlu_shots`/`mmlu_graded` fields; newest run overwrites regardless of
correctness or duration, `attempts` increments). The `/mmlu` ranking page (`/api/mmlu-ranking`) ranks models
by accuracy over distinct questions — newest result wins — with Wilson 95% CIs and a 100-question
eligibility floor; explicitly ungraded results are excluded. MMLU stays out of `/scoring` and `/compare`.
New config key `mmlu.request_timeout_secs` (default 300) bounds a single chat request.

Correctness fixes landed alongside the feature:

- **Exact stratified sampler** — a draw now returns exactly `n` distinct questions even when subject-size
caps clip proportional quotas near the top of the range: leftover allocation water-fills by largest
fractional remainder until every unit is placed (previously a clipped quota could leave the sample short).
- **Newest-result-wins cache and ranking** — MMLU records are cache-keyed category-qualified
(`{directory}/{language}/{exercise}/mmlu`) so they cannot collide with legacy same-name results, duplicate
MMLU records merge newest-first (full-precision end timestamp, then `attempts`, then source path), and the
`/mmlu` ranking obeys the same recency order as the persister's MMLU overwrite rule — correctness and
duration never decide. Legacy `{directory}/{language}/{exercise}` cache lookups are preserved for
non-MMLU categories.
- **Delayed-body cancellation** — the MMLU client races the cancellation token against the response *body*
read, not just the headers: a 200 whose body is delayed is dropped promptly on cancel instead of being
awaited out to the timeout.
- **Save-failure status** — a graded reply whose result could not be persisted now ends the session FAILED
with the concrete (content-free) error, instead of logging a warning and marking the session COMPLETED.
- **Answer extraction is now robust to how models actually reply** — the parser accepted only a lone letter
or a letter after the *last* `answer` marker, so common reply shapes were mis-graded "unparseable reply,
graded wrong" even when the letter was correct: a letter-led choice ("D. Descends from heaven"), a
bold-wrapped choice ("**B. abelian group**"), a standalone bold letter followed by an em-dash ("**A** —
recover…"), and markdown emphasis ("**D**"). The first 50-question run mis-graded 29 of 49 answers this way;
the 100-question splash run, 91 of 100. `parse_answer` now resolves a letter-led choice (a leading `A`–`D`,
optionally wrapped in emphasis/brackets, followed by `.`, `)`, `:`, an em/en dash, or a closing emphasis), and
the `answer`-marker branch scans *every* marker and never reads the English article "a" as an answer — so a
stray "answer" inside a choice ("insufficient information to answer this question") can no longer steal the
letter that follows an earlier "Answer:". Prose and multi-letter answers ("A and B") stay unparseable.

Three more benchmark categories join MMLU, each running the same direct, host-side
OpenAI-compatible chat-completions path — no Docker, no agent, no sandbox — scheduled from its own
form (`/run/gpqa`, `/run/mmlupro`, `/run/aime`) and graded inline against a frozen answer key (an
unparseable reply counts as wrong):

- **GPQA Diamond** — 198 graduate-level "Google-proof QA" questions across physics, chemistry and
  biology. Zero-shot chain-of-thought, graded as a single letter (A–D). GPQA has a documented bias
  toward option A, so the correct choice is shuffled at build time (fixed seed 20261221) to remove the
  systematic advantage; the shuffle constant is shown on the ranking page.
- **MMLU-Pro** — 12,032 questions with 3–10 options each. Default 5-shot chain-of-thought (0-shot
  available), with exemplars drawn from the 70-row validation split (validation is never queued); an
  optional stratified subset (`?sample_n=N`, API-level) enables cheap validation runs. The dataset
  blends four upstream sources, so the ranking page carries per-source attribution and a binding
  caveat for the *stemez* subset.
- **AIME 1983–2025** — 1,020 competition problems with integer answers in 0–999. Zero-shot
  chain-of-thought, graded by extracting a standalone integer from a boxed answer, an `Answer:`
  marker, or the final line, and matching it against the accepted set. 15 problems with truncated
  statements are excluded (pinned in the lockfile), and a `?years=` filter runs a subset of years. The
  `/aime` ranking leads with a per-year accuracy table (each year gets its own Wilson CI) plus
  MAA/AoPS attribution.

The MMLU machinery is generalized into a new `benchmark-qa` crate (`benchmark-mmlu` depends on it
one-way; re-exports preserve the frozen wire behavior). Unlike MMLU's committed splits, QA datasets
are fetched at build time and pinned by `qa.lock.yaml` (revision + sha256, fail-on-drift, with a
`repin` binary for deliberate re-pins) — never committed
(`docs/adr/0002-fetch-qa-datasets-at-build-time.md`). Scheduling, newest-wins overwrite, `attempts`
increment and the 1–64 per-run parallelism lane follow the MMLU pattern. Results land under
`results/direct-{model}/{gpqa|mmlupro|aime}/` (`category = "gpqa" | "mmlupro" | "aime"`, agent
`direct`, additive `Option` fields `qa_graded`/`qa_shots`/`qa_seed`/`qa_year`/`qa_part`). Each
category gets its own ranking page (`/gpqa`, `/mmlupro`, `/aime`, backed by `/api/{category}-ranking`)
with Wilson 95% CIs and a 100-question eligibility floor; all QA categories stay out of `/scoring` and
`/compare` (`AgentResult::is_qa()`). A new `qa.request_timeout_secs` config key (default 300) bounds
a single QA chat request, independent of `mmlu.request_timeout_secs`.

# Changelog — v1.7.1: scheduling skips completed results

- **Scheduling: `retry=false` now skips completed results in every category** — the SWE-bench
  and AoC schedulers only deduplicated against the *pending* queue; a selected instance or day
  that already had a successful result file was re-scheduled anyway (a 323-instance SWE-bench
  run re-ran all 178 completed instances). Both schedulers now check the category-namespaced
  result namespace (`results/{agent}-{model}/{sweb,aoc2015}/`) the same way the Exercism
  scheduler always has; `retry=true` still re-runs everything. Categories never read across
  each other's namespaces.
- **CI: hash-gated sandbox/agent image builds** — `docker.yml` no longer rebuilds the sandbox
  (language toolchains) and agent images on every commit to `main`. They depend only on `docker/`
  inputs, so they are rebuilt only when that input hash changes (a re-pin, which CI forces to carry
  a version bump); a source-only release that leaves the `:<version>` tag absent triggers a
  manifest-only retag from `:latest` instead. The app image (which carries the binary) still builds
  on every triggered commit. New `./build.sh docker-hash` verb exposes the same hash `docker-verify`
  checks; `workflow_dispatch` gains a `force_full_build` override.

# Changelog — v1.7.0: grading overlap (detached grading)

Throughput change for long runs: the worker slot is released at agent-phase end and verification
continues in a detached task on the item's pod, so the next exercise starts immediately. Measured
on a 323-instance SWE-bench run (parallelism=1): post-agent work (grading) is ~19% of wall time
(mean 45s/item, max 261s for matplotlib), and overlap removes it from the serial chain — the
reference baseline (grading-dominant) benefits most. Grading makes zero LLM calls, so the
`parallelism` rationale (endpoint contention) is unchanged; concurrent grading is uncapped and
self-limiting (arrival rate = phase-A completion rate), with an in-flight counter on the
dashboard.

- **Phased agent API** — `run_phased_sweb`/`run_phased_exercise` + `VerificationHandle`
  (`PhasedOutcome::{Pending, Complete}`) on the `Agent` trait with monolithic default impls;
  `pi` and `reference` adapters split phase A (pod + agent + timing — benchmark time unchanged,
  agent phase only) from phase B (trace + tests/eval + grading + pod teardown). `claude` and the
  CLI path keep current behavior. Golden parity tests prove phased == monolithic on the
  deterministic reference path.
- **`RunStatus::GRADING` / `QueueItemStatus::GRADING`** — new wire statuses (additive;
  SCREAMING_CASE format unchanged). A handed-off item goes RUNNING → GRADING and the detached
  grading task owns the terminal transition via a Drop-based idempotent `FinalizeGuard` (panic →
  FAILED; a user cancellation during GRADING wins and is never overwritten; `cancel_session`
  now accepts GRADING and kills the eval/test run).
- **Scope** — single-exercise web runs (sweb instances, single-language polyglot items).
  Multi-language/batch sessions, AoC, and the CLI keep inline grading.
- **New result field** — `AgentResult.grading_duration_ms` (`Option<u64>`, serde default;
  additive — old result files still deserialize, verified against a real historical file).
- **Orphan-job sweep** — at web startup, exercise Jobs older than 30 minutes are deleted
  (documented constant, every deletion logged, non-fatal): a backstop for pods orphaned by a
  crash during detached grading. Single-server-per-cluster assumption documented; RBAC already
  permitted it (no gitops change).
- **Legacy Java html-equality suite dropped** (`benchmark-web/tests/html_equality.rs` +
  `java_refs/`, ~27k lines) — migration-era; Java is no longer a consumer. The SCREAMING_CASE
  wire format is unchanged (stored results and the dashboard read it verbatim).
- **Versioning** — source-only change (no `docker/` inputs); `docker/runner.lock` moves to 1.7.0
  with the unchanged docker-input hash.

# Changelog — v1.6.9: fix dashboard template error with queued items

The dashboard route's `queue_items` template context omitted `category`, but `dashboard.tera`
(added in 1.6.8) reads `item.category` to append a category filter to its result links. Tera
errors on a missing variable, so once any item was queued the dashboard — and the post-run
redirect back to it — rendered "Template Rendering Error". The queue-item JSON builder is now
`queue_item_to_json` (shared with a regression test that renders the real dashboard template
with polyglot, AoC and SWE-bench queue items), and carries `category`.

- **Versioning** — source-only change (no `docker/` inputs); `docker/runner.lock` moves to 1.6.9
  with the unchanged docker-input hash.

# Changelog — v1.6.8: SWE-bench Lite benchmark category

Adds SWE-bench Lite as a third benchmark category (`Category::Sweb`, serde `"sweb"`) alongside
Exercism and AoC 2015. The 323-instance bundle is embedded at build time from the pinned
`swe-bench.manifest.yaml` (`TASKS_REF`); the instance list (`swe-bench-instances.txt`) and asset
lock (`swe-bench.lock.yaml`) are committed, and third-party assets are not.

- **Per-instance execution** — each instance runs in its own task image
  `[<registry>/]<sweb.image_prefix><instance>:<sweb.image_tag>` (default prefix
  `sweb.eval.arm64.`; cluster runs use the registry-qualified `registry.schell.io/...` name).
  Assets (`problem_statement.md`, `eval.sh`, `tests.json`, `gold.patch`) are mounted at
  `/workspace`; commands run in `/testbed` inside the image. Local docker uses a persistent session
  container (`docker exec`) so edits survive to `eval.sh`; cluster uses one Job per instance.
- **Grading** — Rust port of `grade.py` (`crates/benchmark-core/src/sweb_grade.rs`): sympy/pytest/django
  runners, strict `FAIL_TO_PASS`, `PASS_TO_PASS` missing-test tolerance, ANSI stripping, and the
  `>>>>> End Test Output` sentinel; unit tests cover real validation logs. `eval.sh` applies the
  test patch itself — the harness does not pre-apply it; only the reference agent applies
  `gold.patch` first. `pyvista__pyvista-4315` is included but not graded (known-broken oracle) and is
  excluded from scoring. `psf/requests` 863/1963/2674 carry stale-F2P notes; their negative-column
  results are not agent-grading failures.
- **Agents** — `Agent::run_sweb` for the reference and pi adapters. Locally pi is injected from
  `sandbox.agent_image` into the task image (`/opt/pi`, `/opt/agent-ext`, `HOME=/home/runner`); in
  cluster mode the Job's initContainer injects it as before.
- **Web** — `/run-sweb` form, `GET /api/sweb/instances`, `POST /api/sweb/queue/schedule`;
  `execute_sweb` persists `AgentResult(category = sweb)` under `results/{agent}-{model}/sweb/`.
- **Category-aware scoring** — `/scoring` and `/compare` gain a category selector
  (`exercism` default, `aoc2015`, `sweb`). Categories never mix; the `sweb` denominator is the 323
  instances minus the not-graded one; `quick` is an Exercism-only subset. The scoring legend,
  `docs/API.md`, `docs/ARCHITECTURE.md` and `docs/RESULT_FORMAT.md` stay in sync.
- **httpbin mapping** — `docker.httpbin` (on by default, injected always, not category-gated):
  `httpbin.org` is mapped to the pinned stand-in whose address is resolved at startup by host-side
  DNS of `httpbin.schell.io` (never hardcoded; explicit `address` override for hermetic local runs).
  Local docker gets `--add-host httpbin.org:<addr>`; cluster pods get a `hostAliases` entry.
- **Versioning** — source-only change (no `docker/` inputs); `docker/runner.lock` moves to 1.6.8
  with the unchanged docker-input hash. Existing Exercism and AoC flows are unchanged.

# Changelog — v1.6.7: raise pi's output cap, upgrade pi, drop unused deps

The benchmark's generated `models.json` set `contextWindow` but not `maxTokens`, so pi applied its
16384 default and sent `max_completion_tokens: 16384`. A reasoning model could spend the whole
budget thinking and stop with `finish_reason: "length"` before emitting an answer.

- **Output cap** — `create_models_json` now sets `maxTokens: 65536`, below the smallest
  `max_tokens` advertised by the llama-swap models on the benchmark box (81920), so the server does
  not clamp. This changes what agents may emit, so results can shift; it is a benchmark change, not
  a refactor.
- **pi 1.9.1 → 1.10.0** — checksums refreshed from the release's `SHA256SUMS`; the tarball layout
  still yields `/opt/pi/pi`.
- **Dependencies** — removed unused `tokio-util` and `home` from the workspace, `home` from
  `benchmark-core`, and `anyhow`/`uuid` from `benchmark-types`.
- **Versioning** — a pins change, so `docker/runner.lock` moves to 1.6.7; rebuild the runner image.

# Changelog — v1.6.6: persist the timing backfill once

v1.6.5 backfilled `model_time_ms`/`tool_time_ms` from traces on every cache load, which re-read and
re-parsed every old trace after each restart (about three minutes on the current results volume).

- **One-time backfill** — when a result file lacks both timing fields, the loader parses its trace
  once and atomically writes the fields back into the result JSON. It writes zeros too, which marks
  the file as checked; later loads read the fields directly and do not touch the trace again.
- **Presence, not value** — a missing field is detected in the raw JSON, so a genuine zero is not
  mistaken for "not backfilled".
- **Versioning** — source-only change; `docker/runner.lock` moves to 1.6.6 with the unchanged
  docker-input hash.

# Changelog — v1.6.5: model-time scoring, trace timing backfill, watchdog panic fix

Separates the model's API time from tool/build time, so cluster runs are not scored as slower models
just because the RK3588s nodes are slower.

- **Watchdog panic fix** — `CommandWatchdog::on_tool_call_started_sync` used
  `tokio::sync::Mutex::blocking_lock()` inside a tokio runtime, which panicked
  ("Cannot block the current thread from within a runtime"). That killed the stdout reader, left the
  kube-exec join hanging and prevented the per-Bash timer from ever arming. Timers now use
  `std::sync::Mutex` with poison recovery; a tokio-runtime regression test covers the sync path.
- **Timing fields** — `AgentResult` persists `model_time_ms` and `tool_time_ms`. Pi extracts them from
  assistant `message.durationMs` and tool-result `message.durationMs`; old traces fall back to the
  timestamp gap. Existing result files are backfilled by the dashboard loader from their trace.
- **Compare page** — metric choices are now Wall Time, Model Time, Tool Time, Tokens, Turns and Tool
  Calls (`speed` remains the legacy wall alias). The summary header shows each run's total for the
  selected metric.
- **Scoring** — speed is measured on model time instead of wall time; the ranking table reports model
  time, tool time and wall time separately. Tokens remain the tie-breaker.
- **Result pages** — the individual results table and result detail page show sortable Wall Time,
  Model Time and Tool Time columns/cards. Token throughput uses model time when available.
- **Versioning** — source-only change; `docker/runner.lock` moves to 1.6.5 with the unchanged
  docker-input hash.

# Changelog — v1.6.4: model names containing `/` stay flat in result storage

A model such as `desktop/splash-qwen4-35b` used to become a nested
`{results_dir}/pi-desktop/splash-qwen4-35b/` directory. The loader only kept the immediate parent
(`splash-qwen4-35b`), so different agents collided in the cache, and the generated detail/trace
URLs had an extra path segment and 404ed.

- **Storage** — `benchmark_types::util::result_directory(agent, model)` sanitises both components
  (`/`, `\`, NUL/control characters, `..`) and is now used by persistence, the runner's result
  paths, the queue/executor lookups, and the pi trace copy. A slashed model becomes
  `pi-desktop-splash-qwen4-35b`, never a nested tree.
- **URLs** — detail and trace links percent-encode each path segment, so the model stays one
  segment (`/results/pi/desktop%2Fsplash-qwen4-35b/rust/gigasecond`); Axum decodes it back to the
  original model string.
- **Lookup** — the trace route looks the cached result up by agent/model/language/exercise instead
  of reconstructing an internal directory name, so legacy and sanitised directories both work.
- **Versioning** — source-only change; `docker/runner.lock` moves to 1.6.4 with the unchanged
  docker-input hash.

# Changelog — v1.6.3: cluster execution (P3) — one Job per exercise, driven by kube exec

Adds the execution boundary that lets the dashboard run exercises on the k3s cluster without a
docker daemon: `sandbox.mode: cluster` creates one Kubernetes Job per exercise, injects pi from the
agent image with an initContainer, and drives the pod with the kube exec API.

- **Sandbox trait** — `benchmark-core/src/sandbox.rs` names the three operations the agents used
  from `DockerClient` (`run`, `run_with_callback`, `run_with_env`) plus the environment accessor.
  `DockerSandbox`/`DockerSandboxFactory` delegate byte-for-byte to today's `docker run`; local mode
  is unchanged.
- **Cluster path** — `benchmark-web/src/cluster/` builds the Job, tars the materialised exercise
  into `/workspace`, streams stdout/stderr into the existing message processors, enforces the
  per-Bash-call watchdog with a kube-exec `pkill`, tars the result/traces back out, and deletes the
  Job. A lost app leaves a pod bounded by `sleep 3600`, `activeDeadlineSeconds` and the TTL.
- **AoC validator** — a pod cannot resolve `host.docker.internal`, so cluster runs use the dashboard
  Service DNS name (`http://llm-benchmark:<port>/api/aoc/validate`).
- **Dependency mirror** — the app tars the Gradle init script and Maven settings from `/deps` into
  each pod and sets `LLMB_DEP_MIRROR_URL`; the mirror is an in-cluster nginx Deployment with a
  Longhorn cache PVC.
- **Config** — new `sandbox` block (`mode`, images, namespace, ServiceAccount, pull secret, Job
  timeout, TTL). Cluster rules validate only in cluster mode, so a local install keeps its defaults.
- **Versioning** — source-only change; `docker/runner.lock` moves to 1.6.3 with the unchanged
  docker-input hash.

# Changelog — v1.6.2: `web` honours CONFIG_PATH

`--config` had `default_value = "config.yaml"`, so the flag always looked passed and
`WebOverrides::config_path` never let `CONFIG_PATH` through. The k8s dashboard mounted its configmap
at `/config/config.yaml` and silently ran on built-in defaults (no inference endpoint, no mirror
settings). The flag now defaults empty, so the documented precedence (flag -> `CONFIG_PATH` ->
`config.yaml`) holds.

# Changelog — v1.6.1: the app image moved to trixie (glibc 2.41)

The app binary is compiled on the k3s Forgejo job pod (Ubuntu resolute), so it needs glibc >= 2.39.
The app image inherited the agent image's bookworm base (glibc 2.36), and the dashboard pod died at
startup with `GLIBC_2.39 not found`. The app now uses `debian:trixie-slim` (glibc 2.41) and copies
pi and the extensions out of the agent image. The agent image and the runner sandbox keep their
own bases; the app does not need to match them.

- **Versioning** — `APP_BASE_IMAGE` is a new `docker/pins.env` input, so the version moves to 1.6.1.
- **Sandbox note** — the harness binary is built on the same Ubuntu pod, so injecting it into the
  bookworm sandbox (glibc 2.36) will need a sandbox upgrade or a <= 2.36 build in P3.

# Changelog — v1.6.0: one image split into sandbox, agent and app

Splits the single runner image into three artifacts, so the thing under test (the agent) is
packaged and versioned independently of the toolchains it runs in:

| Image | Contents |
| --- | --- |
| `llm-benchmark-sandbox` | language toolchains only — no agent CLI |
| `llm-benchmark-agent` | pi + extensions (optionally Claude Code) |
| `llm-benchmark` | the binary on top of the agent image (dashboard + harness) |

`llm-benchmark-runner` stays the local convenience image (sandbox + agent assembled), so
`config.yaml` defaults and local `docker run` are unchanged. The cluster uses the three separate
artifacts: the agent and the binary are injected into a clean sandbox container.

- **Why** — the clean sandbox can be published and reused for any future benchmark whose sandbox
  differs from ours (e.g. a per-instance SWE-bench image), and a pi bump no longer forces a
  toolchain rebuild: the agent image is 351 MB against a 6.3 GB sandbox.
- **Build verbs** — `docker-build-sandbox`, `docker-build-agent`, `docker-build-app`; `docker-build`
  assembles the local runner from the two canonical images. The app image must be built on Linux
  (the binary has to be an ELF), which CI does.
- **Versioning** — `docker/runner.lock` still records the project version and the hash of every
  `docker/` input, so the split is an image-input change and the version moves to 1.6.0.

# Changelog — runner image v1.5.2 (pi 1.9.1, Rust 1.100.1)

Upgrades the pinned `pi` agent from 1.0.2 to 1.9.1, with both linux asset checksums refreshed from
the release `SHA256SUMS`, and the pinned Rust toolchain from 1.98.1 to 1.100.1. Both pins are
runner-image changes, so the version moves to 1.5.2.

- **The harness contract still holds** — checked against the 1.9.1 binaries before pinning:
  `--mode json`, `--tools read,bash,edit,write,grep,find,ls,codemode`, `--provider`, `--model`,
  `--thinking`, `--extension` and `--export` are all accepted. The `models.json` the adapter writes
  is still honoured for both API shapes: an `openai-completions` provider with `reasoning`,
  `compat.thinkingFormat` and `thinkingLevelMap` sent `reasoning_effort: "max"` for `--thinking
  xhigh`, and an `anthropic-messages` provider sent `thinking: {type: enabled, …}`. Sessions still
  land in `.pi/agent/sessions/<cwd-slug>/`, and `--export` still writes HTML.
- **Results move** — pi is the agent under test, so its prompt, tool descriptions, codemode surface
  and default settings travel with the pin. pi scores recorded before 1.9.1 are not comparable with
  later ones; the other agents are unaffected.
- **Rebuild before publishing** — the version bump needs a real `./build.sh docker-build` to refresh
  `docker/runner.lock`, and publishing is the separate `./build.sh docker-push`.
- **Rust 1.100.1** — `rust-toolchain.toml` and `RUST_VERSION` in `docker/pins.env` move together, so
  CI and the runner image compile with the same compiler. 1.100 flags a `needless_bool` in
  `benchmark-reporter/src/internal.rs` that 1.98 did not; the function now returns its condition
  directly, with no behaviour change.

# Changelog — v1.5.0: day 22 stopped charging for a spell the player never cast

Every Advent of Code day is graded against `benchmark_aoc2015::solve`, so a wrong reference answer is
not a bug in a corner of the code — it is a wrong score. Day 22 (Wizard Simulator 20XX) had one. Its
reference solver ticked the start-of-turn effects and then went straight to the mana check and the
spell cast, so a boss that Poison killed **at the start of the player's turn** was made to cost one
more spell. The puzzle says effects apply at the start of both turns and that the first character at
or below 0 hit points loses; the fight is over at that tick, and nothing more is spent. Agents that
got the rules right — which is the entire point of the exercise — could not match the expected answer.

- **The shape of the error** — one Magic Missile (53) high whenever the optimal line ended on a
  poison tick at the turn start, plus a subtler inversion: a player with too little mana to cast was
  reported as having *lost* a fight they had already won, pruning a winning line entirely. It bit
  **part 1 as often as part 2** (29 part-1-only, 25 part-2-only, 12 both of the 408 boss configurations
  the generator can emit — 66, 16%; 21% of sampled seed users).
- **The default seed was one of them** — seed `benchmark`, the UI default, generates a 79 hp /
  7 damage boss: part 1 was 1764 and correct, part 2 was graded at 1877 when the true optimum is
  **1824**. Day 22 part 2 therefore failed for a correct agent on the configuration most runs use.
- **`crates/benchmark-aoc2015/src/days/day22.rs`** — `simulate` now returns a win when the start-of-turn
  effects kill the boss, before the spell is chosen or paid for.
- **Armour on the turn a Shield expires** — the same function read the Shield timer *before* the
  boss-turn tick, crediting +7 armour to a shield whose timer had just reached 0, which the rules text
  ("if this decreases the timer to zero, the effect ends") and both worked examples contradict. It does
  not change any answer in the generated range; it is corrected so the model matches the text it is
  graded against.
- **The memo now prunes** — `search`'s Dijkstra memo was keyed on the full state *including* `spent`,
  which is the value being minimised, so its cheaper-path check could never fire and only exact
  duplicates were skipped. Keyed on the position without `spent`, the pruning its comment always
  claimed happens (~20% faster across the generated range).
- **Tested against the puzzle text, not against itself** — the new tests replay the second worked
  example from `descriptions/day22.md` round by round, asserting every HP/mana/timer value the text
  logs, which pins what a "turn" means; then the two semantic regressions above, the real 2015 input
  (71 hp / 10 damage → 1824 / 1937, unchanged — that input is why this went unnoticed), and the
  `benchmark` seed's answers.
- **Results move** — day 22 scores recorded before v1.5.0 graded against the old model and are not
  comparable with later ones on that day; the other 24 days are unaffected. Regenerating history is
  not possible: an agent's answer was correct or it was not, judged against the model of the day.
- **`v1.4.1` → `v1.5.0`** — the version is also the runner-image tag, so the bump needs a real build
  to refresh `docker/runner.lock` even though no file under `docker/` changed: the lock now records
  1.5.0 against the unchanged input hash (`715f0d7fb4a5…`). Rebuilt cold for `linux/{amd64,arm64}`: the
  layer diff-ids differ from 1.4.1 because Docker layers are not byte-reproducible, but every resolved
  version spot-checked across the two images — JDK, Node, Go, Python, clang, cmake, maven, binutils,
  Boost, rustc/cargo, uv, the npm test dependencies, pi 1.0.2 — is the same, so nothing moved under the
  benchmark. Publishing it is still a separate `./build.sh docker-push`.

# Changelog — model load gate: a weight swap is no longer billed to an exercise

With a load-on-demand server (llama-swap), the first request after an idle period reads the weights
off disk — minutes on a large GGUF — and that request was the agent's first one, inside the measured
exercise. The first exercise of every run therefore measured the disk, not the model.

Before **each** exercise the runner now asks the endpoint what is resident, and loads the model
itself when it is not:

- **`crates/benchmark-core/src/model_load.rs`** — `ModelLoadGate` reads `status.value`
  (`loaded`/`unloaded`) from `GET {inference_endpoint}/models`, confirms with `state`
  (`ready`/`starting`) from `GET {root}/running` because a `loaded` model can still be coming up,
  then triggers the load with a one-token `POST {inference_endpoint}/chat/completions` and polls
  until the model reports ready. Aliases and selectors are resolved to the upstream that actually
  serves them, since `/running` names that rather than the requested alias.
- **Never part of the measurement** — the gate runs before `agent.run_exercise`, so nothing it
  waits for reaches `duration_ms`. Giving up is a warning, not a failure: the exercise still runs
  and reports the model's own problem.
- **Inert where it cannot know** — no endpoint, a model served by a llama-swap *peer*, or a server
  whose `/models` carries no `status` (plain llama-server, vLLM, Ollama) means no request and no
  wait. A warm model costs one `GET`.
- **Shared and serialised** — `ExerciseRunner` owns the gate and shares it with its clones and with
  `AocRunner`; concurrent exercises queue behind one check instead of starting competing loads.
  `BenchmarkExecutor::get_exercise_runner` returns a clone of the shared runner for this reason.
- **`model_load_timeout_secs`** (default 600, minimum 120) bounds the wait. The floor is arithmetic:
  ~240 GB of weights cannot be read at 2 GB/s in less, so a shorter timeout could only ever mean
  "gave up". `Config::validate` rejects anything below it.
- **Tested against the real thing** — an opt-in, read-only test interrogates a live llama-swap and
  asserts the payload shapes this depends on; it cannot trigger a load, so it cannot evict whatever
  is resident.

# Changelog — GLM reasoning_effort mapping

Adds a built-in `ReasoningRegistry` entry for GLM-5.x models (matched by the `glm*` glob,
e.g. `glm53-flash` exposed by llama-swap). GLM's OpenAI-style `reasoning_effort` only accepts
`low`/`high`/`max` and **defaults to `max`** for any unrecognized value, so every pi thinking
level is now mapped explicitly instead of being passed through verbatim:

- `off`/`minimal`/`low` → `low`
- `medium` → `high` (pi's medium is GLM's high — previously this sent `"medium"` and GLM
  silently ran at max)
- `high`/`xhigh`/`max` → `max`

Config uses `thinkingFormat: openai` with `supportsReasoningEffort: true`.

# Changelog — runner image v1.4.1 (pi 1.0 + drop pi-caveman)

Drops the `pi-caveman` extension and its `caveman mode` prompt injection (models now do shorthand
thinking natively), and upgrades the pinned `pi` agent from 0.85.1 to 1.0.2 (latest 1.0.x) with both
linux asset checksums refreshed from the release `SHA256SUMS`. This changes the binary↔image
contract (one fewer `--extension`), so the runner image version is bumped to 1.4.1.

# Changelog — Advent of Code 2015 benchmark category

Adds a **new, separate benchmark category** for the Advent of Code 2015 puzzles,
built around a vendored copy of the `aoc2015` generator/validator.

- **`benchmark-aoc2015` crate** — the pure-`std` aoc2015 generator/validator is vendored
  as a library (`generate`, `solve`, `description`, `days`), with the 25 puzzle descriptions
  (both parts) embedded via `rust-embed`. No external checkout is required at build or runtime.
- **A `category` concept** — `benchmark_types::Category` (`Polyglot` default / `Aoc2015`),
  threaded through `AgentResult`, sessions and queue items. AoC results are namespaced under
  `results/{agent}-{model}/aoc2015/` so they never mix with the Exercism set.
- **A separate AoC runner** — `AocRunner` materializes `problem.md` + a generated `input.txt`
  into the container, builds an AoC prompt, runs the agent in the same runner image, reads the
  agent's `/workspace/answer.txt`, and validates against the vendored solver. Day 25 (single
  part) is handled specially.
- **A validator endpoint** — `POST /api/aoc/validate`, reachable from inside the container at
  `host.docker.internal:<port>/api/aoc/validate`. The agent is given only the endpoint URL (via
  `AOC_VALIDATOR_URL` and the prompt), never the generator or solver.
- **Web UI** — a `/run-aoc` form, `/api/aoc/days`, and `/api/aoc/queue/schedule` (one queue
  item per day, sequential). The nav links to the new form.
- **Stats/reporting** — the result loader and reporter walk category subdirectories, so AoC
  results aggregate (puzzles solved, tokens, duration) under the `{agent}-{model}` benchmark.

Execution model: for now the agent is driven through puzzles **one day at a time** (sequential
queue items). A future iteration may test subagent orchestration across the full 25-day set.

# Changelog — removing the configuration keys that did nothing

`config.example.yaml` shipped three sections no code ever read: `exercise:` (`language`, `name`,
`path`), `claude:` (`cli_path`, `model`, `extra_args`) and `output.log_level`. Setting any of them
changed no behaviour — the CLI takes `--language`, `--exercise` and `--model`, the agent runs
`claude` from `PATH` inside the container, and log filtering comes from `RUST_LOG` or `--verbose`.
The docs described them, accurately, as "accepted but have no effect".

A key that is accepted and ignored is worse than a key that does not exist, because it looks like it
works. They are now gone from the schema — `Config::exercise`, `Config::claude` and
`OutputConfig::log_level`, plus the `ExerciseConfig` and `ClaudeConfig` types, which had no other
user. `config.example.yaml`, the tables in `docs/CONFIGURATION.md` and the README table were updated
to match, and `CONFIGURATION.md` now says where those settings actually live.

An existing `config.yaml` keeps working: unknown keys are ignored by design (there is no
`deny_unknown_fields`), so the obsolete sections are no longer meaningful — exactly as before, but
now honestly rather than by accident.

Two problems found while doing it:

- **`docs/DEVELOPER.md` documented a broken instruction.** Its "Enable Debug Logging" section said
to add `output.log_level: DEBUG` to `config.yaml` — a key nothing read, so following the docs
produced no debug output at all. It now documents `--verbose` and `RUST_LOG`, both verified against
`benchmark-cli/src/lib.rs` and `benchmark-web/src/lib.rs`.
- **Nothing checked that the shipped example parses.** `config.example.yaml` is copied by every new
  user and quoted verbatim in the docs, but no test touched it — which is how it kept three dead
  keys without complaint. There is now a test that parses and validates it, proven to fail on both
  malformed YAML and a value `validate()` rejects. It cannot catch an unknown key (being silently
  ignored is the point), so the verbatim quote in `CONFIGURATION.md`, checked byte-for-byte, remains
  the other guard.

Also removed: `AppConfig::config`, a stored-but-never-read copy of the parsed `Config`, which was the
last compiler warning in the workspace.

No version bump and no image rebuild: nothing under `docker/` changed, so `inputHash` is untouched
and `docker-verify` still passes.

# Changelog — correcting the runner image reproducibility claim

`docker/README.md` claimed "the same `docker/` inputs produce the same image digest on every build,
so a published tag can be re-created byte-for-byte". The v1.4.0 release produced a counterexample,
and the claim is corrected rather than left standing.

The release bumped only the version, so `docker/runner.lock` kept `inputHash 54f3fa3c8a27…` — the
pins, the toolchain, the packaged agent set and even the per-platform self-reports are identical to
1.3.2. Comparing the two published arm64 manifests from the registry showed **5 shared layers out of
19**: the rebuild re-executed its install steps, and apt/npm/curl do not produce reproducible bytes.

So the guarantee `--provenance=false` actually buys is narrower than the doc said: with the same layer
bytes the index is deterministic (and the *index* was the thing that used to change on every rebuild,
because the provenance attestation embedded the build timestamp). It does not make a rebuild
byte-identical, and therefore does not make a versioned tag immutable. `inputHash` remains the signal
for whether the inputs changed; digest-pinning an image across a rebuild is not safe.

No version bump: `docker_input_hash` excludes `*.md`.

# Changelog — finding a local model server without configuring it

Running against a model server on this machine required spelling out its port twice, once for
the dashboard and once for the agent inside the container — and getting either wrong was
silent. The endpoint is now discovered, and the two layers agree by construction.

- **`inference_endpoint` is optional.** When it is absent, startup probes
  `http://localhost:{8000,8080,9931}/v1` for `GET /models` — all three at once, in that
  priority order, each with a 750 ms budget — and adopts the first that answers. Setting the
  field explicitly disables probing entirely, so a configured endpoint is never second-guessed.
  `Config::default()` now reports `None` ("not configured") rather than guessing a port, which
  is what makes "unset" distinguishable from "set to the default".

- **A plain `200` is not taken as proof.** The response has to contain a `data` array, the
  same thing `fetch_models` consumes. Port 8000 in particular is full of FastAPI apps that
  answer *something*, and a squatter must neither be adopted as a model server nor hide a real
  one further down the list.

- **The container's endpoint is derived from the host's.** When the adopted endpoint is on
  this machine, `OPENAI_BASE_URL` for the container becomes the same port and path on
  `host.docker.internal`, so a server on 9931 is reached on 9931 inside the container and no
  `docker.environment` block is needed. A **remote** endpoint is deliberately never rewritten:
  the host-side endpoint may point at a hosted API purely to populate the dashboard's model
  list, and silently redirecting the agent there with its own credentials would be worse than
  defaulting to localhost. An `OPENAI_BASE_URL` the user set is never touched.

- **Finding nothing is not an error.** The endpoint stays unset and the dashboard keeps its
  built-in model list, while the container keeps the `http://host.docker.internal:8080/v1`
  default, so an agent always has an endpoint to try.

`ExerciseRunner::fetch_models` handles the unset case explicitly, and its three copies of the
built-in model list are now one function.

Verified by execution in four configurations: a stub model server on 8000 was found and its
port reached the real `docker run` command line; with no stub, the machine's own server on
8080 was found and the dashboard listed **23 models** through `GET /api/models`; an explicit
`inference_endpoint` was used unchanged (and moved the container's port to match); and a stub
answering `{"status":"ok"}` was correctly rejected. `config.example.yaml` and the README's
step-4 block were both run verbatim afterwards (190 tests, up from 179).

# Changelog — a first run against a local model server

Four defects compounded so that the documented path — point the tool at a local model
server on 8080 and run an exercise — failed on a machine that had never run it before.
They are fixed together because they share one user story: run the binary, run a
benchmark, talk to a model you are serving yourself.

- **A container that has not been created yet is no longer treated as a dead one.** The
  liveness monitor asked `docker inspect … {{.State.Running}}` every 5 s and read *any*
  failure as "the container died", including the "no such object" it gets while the image
  is still being pulled. So the first run on a machine without the runner image was aborted
  and its container force-removed about five seconds in, before the download had finished.
  `container_is_running` is now `container_state`, backed by `docker ps -a --filter
  name=^<id>$ --format {{.State}}` (existence is reported through stdout, so this no longer
  depends on the wording or locale of the CLI's errors), and a unit-testable
  `classify_container_state` maps the output to `Running` / `Stopped` / `Pending`.
  `Pending` covers both the empty result for a name Docker does not know yet and the brief
  `created` window; it is no longer an abort, and `ContainerState::is_fatal()` — pinned by
  a test — says only `Stopped` is.

- **Pulling the image has its own timeout instead of the run's.** `docker run` pulls a
  missing image as part of the command, so the download was charged against
  `docker.timeout` (default 300 s), and a slow link could time out a run that had not
  started benchmarking. The image is now acquired before the timed run by
  `ensure_image_present`, with its own `docker.pull_timeout` (default 1800 s). An image that
  is already local costs one `docker image inspect`. The pull inherits stdio, because the
  default log filter is `benchmark_core=warn` and this module's INFO lines only appear with
  `--verbose` — without inheriting, a first run would sit behind a silent multi-minute
  wait. It also avoids buffering `docker pull`'s progress output in memory.

- **The host-side default endpoint is port 8080, not 8000.** `default_inference_endpoint()`
  returned `http://localhost:8000/v1`, which is not where the local servers people actually
  run (Ollama, LM Studio, llama.cpp, vLLM) listen. The default, the tests that pin it,
  `config.example.yaml` and every README table now say 8080.

- **`OPENAI_BASE_URL` is defaulted for the container.** `pi` runs *inside* the container and
  reads `OPENAI_BASE_URL` from `docker.environment`; with no entry it had no endpoint at
  all, which is why it had to be set by hand. `DockerConfig::environment_with_defaults()`
  now fills in `http://host.docker.internal:8080/v1` for any variable the user has not set,
  and the single conversion point in `benchmark-core` uses it, so `pi` and the `docker run
  -e` arguments can no longer disagree. An explicit value always wins. `ANTHROPIC_BASE_URL`
  is deliberately *not* defaulted: doing so would silently redirect a `claude` run that
  means to reach Anthropic's real API to a local server.

Verified by removing the runner image and running an exercise end to end: the pull was
logged, took 22.4 s, and the run then proceeded — where the old code would have aborted it
at 5 s. Unit tests pin the state mapping, the fatality policy, the default endpoint, and the
container environment that reaches `docker run -e` (179 total, up from 174).

# Changelog — running the released binary from an empty directory

Two bugs made the documented "download a release and run it" path unusable. Both only
appeared outside the source tree, which is why the suite never caught them: the tests ran
from `benchmark-web/`, where `templates/` and `config.yaml` were on disk.

- **A missing `config.yaml` no longer aborts the server.** `AppConfig::load` already
  tolerated an absent file and logged "using defaults", but `BenchmarkExecutor::new`
  hard-failed on the same path and `benchmark-web/src/lib.rs` `.expect()`-ed the result,
  so the process panicked one line after reporting that it was falling back. The
  `.expect()` is now a propagated error, and config absence is handled in one place,
  `Config::load_or_default`, which returns the defaults for a missing file but still
  reports a file that exists and cannot be parsed — a silently ignored typo is worse than
  a loud failure.
- **The built-in defaults were wrong.** Fixing the above exposed it: `#[derive(Default)]`
  ignores `#[serde(default = "...")]`, and each nested section was reached through
  `#[serde(default)]` on the *parent* field, which falls back to the derived `Default`.
  `Config::default()` therefore yielded an empty docker image, a zero timeout, an empty
  results directory and zero parallelism — a config `validate()` rejects. Falling back to
  "defaults" would have swapped a panic for a confusing failure at `docker run`.
  `Default` is now implemented by hand for all six config structs so that it agrees with
  the serde attributes, and a test pins the values.
- **Templates and static assets are embedded in the binary.** They were read from disk via
  `Tera::new("templates/**/*.tera")` and `ServeDir`, neither of which ships in the
  archives, so every page rendered a "Template Rendering Error" — and because `Tera::new`
  returns `Ok` for a missing directory, the server still started without complaint.
  `benchmark-web/src/assets.rs` now embeds both trees with `rust-embed`; `TEMPLATES_DIR`
  and `STATIC_DIR` remain as development overrides. `debug-embed` is required, without
  which debug and test builds keep reading the filesystem. The README had claimed these
  assets were embedded; it is now true.
- **Verified by execution, not by reading.** The release binary was run in an empty
  directory: `/` returned 37 KB of real dashboard, `/css/style.css` returned 6869 bytes as
  `text/css`, and `llm-benchmark run --agent reference` finished with "All exercises
  passed!" — which also proves the corrected defaults resolve to a real runner image.
- **A test for each bug.** A missing config file yields defaults that pass `validate()`, an
  unparseable file is an error, `Config::default()` satisfies `validate()`, the defaults
  match their documented values, `BenchmarkExecutor::new` tolerates a missing path, the
  embedded template set is complete and compiles, and the embedded stylesheet is served as
  CSS. 174 unit tests pass (was 166).

# Changelog — repository licensing

- **The repository now has an explicit MIT `LICENSE`.** The README had claimed MIT for some time, but
  no `LICENSE` file existed and no crate declared a licence, so there was no actual grant. The file is
  added, and GitHub now detects the repository as MIT.
- **`license = "MIT"` is declared once in `[workspace.package]`** and inherited by all nine packages
  through `license.workspace = true`, so the declaration cannot drift between crates.
- **`LICENSE` now ships inside the release archives**, beside `THIRD_PARTY_NOTICES` and `README.md`,
  because MIT requires the notice to accompany distributions. This takes effect on the next tagged
  release.
- **No version bump and no image rebuild.** `docker_input_hash` covers only files under `docker/`, so
  `Cargo.toml` and `LICENSE` sit outside it and `docker-verify` still reports `54f3fa3c8a27…`.
  `Cargo.lock` is unchanged, as licence metadata is not recorded there.
- **Third-party licensing is unaffected.** The embedded Exercism exercises are MIT (see
  `THIRD_PARTY_NOTICES`), and Claude Code remains excluded from the published image because Anthropic
  licenses it "all rights reserved".

# Changelog — v1.3.1: the first release with macOS binaries

- **`v1.3.1` is the first tagged release that ships macOS binaries** — `macos/arm64` and
  `macos/x64` — alongside `linux/{x64,arm64}`. `v1.3.0` was tagged before the macOS job existed, so
  its release carries Linux assets only.
- **The image was rebuilt and republished at `1.3.1` to match.** The pin set is unchanged, so
  `inputHash` stays `54f3fa3c8a27…`, and the software inside is the same — verified by running a
  container per platform (`node v20.20.2`, `pi 0.85.1`, marker `1.3.1`, `claude` absent). The two
  images are **not** byte-identical, though: the build cache had been pruned, so every `RUN` layer
  was re-executed and its digest differs (an `apt` or `npm` install is not byte-reproducible),
  which leaves only the base-image layers shared. Republished rather than left at `1.3.0` because
  the binary and the image share one version — and `docker_verify` enforces that pairing by
  comparing the lock's version against `Cargo.toml`, so this bump could not have been committed
  without the rebuild.
- **No source change.** The source is identical, so the version string compiled in from `Cargo.toml`
  — what `llm-benchmark --version` prints — is the only build input that differs.

# Changelog — CI builds, tagged releases, and one version number

## One version number

- **The project version lives in `Cargo.toml`, and `docker/RUNNER_VERSION` is retired.** The version
  has to be in the manifest because clap prints it from `CARGO_PKG_VERSION`, which Cargo resolves at
  compile time — an external file could only ever mirror it. `build.sh` reads it through
  `runner_version()`, and `pin-agents.sh` writes it back through `set_runner_version()`, refreshing
  `Cargo.lock` with it (CI builds with `--locked`, so a stale lock is a hard failure).
- **The cost, deliberately accepted:** a re-pin now bumps the version the binary reports, so the image
  cannot be patched without cutting a binary release. The two artifacts are consumed as a pair and
  share a contract, so one number beats a compatibility table. This reverses the earlier "the image is
  versioned separately from the binary" framing, which predated the release pipeline.
- The version is **`1.3.0`**, matching the published image. The change is provably image-neutral: the
  rebuild that refreshed `runner.lock` produced the identical index digest `sha256:7f5464199442…`.

## GitHub Actions

- **`.github/workflows/build.yml`** builds and tests all four binaries (`llm-benchmark`,
  `benchmark-cli`, `benchmark-reporter`, `benchmark-token-report`) on `ubuntu-24.04`,
  `ubuntu-24.04-arm` and `macos-15`, and uploads them as tarballs with `README.md` and
  `THIRD_PARTY_NOTICES`. Free and unmetered, because standard GitHub-hosted runners are free for
  public repositories — macOS included, since it bills under that same standard SKU.
- **macOS ships both slices from one runner.** `macos-15` is Apple silicon, so the Intel slice is
  cross-compiled there (`x86_64-apple-darwin`) rather than given its own `macos-15-intel` job: the
  macOS SDK is universal, so it costs no extra runner-minutes, and Apple is retiring Intel anyway.
  That slice cannot be *executed* on an arm64 runner without Rosetta, so its architecture is
  asserted with `lipo -archs` instead of by running it. Building on macOS 15 does not raise the
  floor either: the arm64 slice declares `minos=11.0` and the Intel one `10.12`.
- **Tagging `v<version>` publishes a release** with every platform's tarball and `SHA256SUMS`. The
  workflow refuses to publish if the tag disagrees with `Cargo.toml`.
- **A `docker-inputs` job** runs `./build.sh docker-verify` on every push, so a `docker/` edit that
  forgot a version bump fails on the PR. It needs neither Docker nor the Rust toolchain.
- Also gated: the exercise lock (`git diff --exit-code exercises.lock.yaml`) proves the committed lock
  still matches the pinned upstreams.

# Changelog — runner image packaging & publishing

## Publishing

- **The image is built under its published name.** `build.sh` now tags
  `ghcr.io/dylanschell/llm-benchmark-runner:{<version>,latest}` by default, overridable with
  `--image`. `config.yaml`, `config.example.yaml` and `DockerConfig::default_image()` default to
  that same name, so the image you run and the image you publish are the same string.
- **`./build.sh docker-push`** — publishing is an explicit verb instead of a side effect of a
  build. It re-runs `docker-verify` before pushing, refuses when the image is absent locally, and
  refuses to publish an image containing Claude Code.
- **Claude Code is no longer packaged by default** (`docker/agents.env`, `INSTALL_CLAUDE=0`),
  which is what makes the image publishable at all. See `docker/README.md` for the licensing
  position and for how to build a local-only image that includes it.

# Changelog — feature/embedded-exercises

## Embedded exercise suite

- **Exercises are embedded in the binary** — the ~225-exercise suite is fetched from
  pinned Exercism tracks at build time (`exercises.manifest.yaml`), pruned, staged, and
  compiled in with `rust-embed`. No external `../polyglot-benchmark` checkout is required
  at runtime. Third-party content is never committed; `exercises.lock.yaml` records the
  resolved SHAs and per-file hashes, and `THIRD_PARTY_NOTICES` provides attribution.
- **`benchmark-exercises` crate + `build.rs`** — orchestrates fetch → prune → stage →
  lock and points `rust-embed` at the staged tree via a relative `#[folder]`. Compression
  keeps the embedded payload at ~2 MB (down from 21.5 MB raw).
- **`ExerciseSource` trait** — added to `benchmark-types`; `EmbeddedSource` implements it.
  All exercise access is relative-path based.
- **Domain refactor** — `Exercise` now carries exercise-relative paths only
  (`source_file`, `test_file`, `reference_dir`, `example_files`, `solution_files`,
  `test_files`). `ExerciseRunner` reads from `ExerciseSource`; `benchmark_path` and
  `find_exercise_host_dir` are removed.
- **`materialize_exercise`** — replaces `copy_exercise_files`; writes the exercise from
  the source into a per-run temp dir (still skipping `.meta`, applying the Rust
  `Cargo-example.toml` swap and the C++ subdirectory layout). The `Agent` trait now takes
  `&dyn ExerciseSource` instead of `host_exercise_dir`.
- **Config cleanup** — removed `Config.benchmark_path` and its filesystem validation;
  fixed `benchmark-web` falling back to `benchmark_path` as `CONFIG_PATH`.

---

# Changelog — 2026-05-31

## Correctness fixes

- **Fix `start_time` serialization in ReferenceAgent** — was writing `duration_ms` as a bare integer string instead of RFC3339 timestamp. Fixes invalid timestamps in result files written by the reference agent.

- **Fix manual JSON string building in `create_models_json`** — replaced `escape_json()` + `format!()` with `serde_json::Value` objects. The old code would produce invalid JSON for model names containing backslash, quotes, or newlines. Also removed the duplicate doc comment.

- **Add backward-compatible deserializers for existing result files** — `AgentResult` now uses custom `deserialize_timestamp` and `deserialize_duration_ms` to handle float epoch timestamps and float-second durations from older result files. Added `#[serde(default)]` to `output` field to handle files that omit it. Added tests verifying the real-world format.

- **Fix `run_all_exercises` parallelism cap** — replaced unbounded `tokio::spawn` + `join_all` with `StreamExt::buffer_unordered(parallelism)` so `config.parallelism` is actually enforced. With 100+ exercises, this prevents spawn storms.

## Architecture improvements

- **Unify result types** — merged `AgentResult` and `ExerciseResult` into a single `AgentResult` in `benchmark-types`. The unified type preserves all serde aliases for backward compatibility, adds token tracking fields (`input_tokens`, `output_tokens`, `cached_input_tokens`, `uncached_input_tokens`), model, and attempts. Removed duplicate builders. Updated `result_service.rs` and `benchmark-reporter` to use the unified type.

- **Unify DockerConfig types** — the runtime `DockerConfig` in `benchmark-core::docker` now uses `From<&benchmark_types::config::DockerConfig>` instead of manual field-by-field conversion. Fields changed from `Option<T>` to plain `T` with defaults applied at construction time. Removed the crate-boundary conversion boilerplate.

- **Add `AgentKind` enum** — `benchmark_types::agent::AgentKind` with `Reference`, `Claude`, `Pi` variants and `FromStr`/`Display`. Eliminated stringly-typed agent dispatch in CLI runner and core library. Added `AgentKind::ALL` constant for future iteration.

- **Extract `AppConfig` struct** — moved 60 lines of config loading from `run_web_server` into `benchmark-web/src/config.rs`. The God function `run_web_server` dropped from ~180 lines to ~120.

## Code deduplication

- **Extract shared `exercise_files` module** — moved `copy_exercise_files()` and `create_temp_work_dir()` out of three agent implementations (~120 lines each) into a single shared module. Handles C++ subdirectory rules, `.meta` exclusions, Gradle wrapper patching, and Rust `Cargo-example.toml` copying. Removed unused `walkdir::WalkDir` imports from `claude.rs` and `reference.rs`.

## Performance

- **Replace busy-polling queue with `tokio::sync::Notify`** — `BenchmarkQueue` now uses `Notify` to wake the worker thread only when items are enqueued, instead of a 50ms poll loop. Eliminates CPU wakeups on idle. Added `wait_for_item()` method. Removed the now-unused `poll_interval_ms` config field.

## Observability

- **Add `#[tracing::instrument]` spans** — all three agent `run_exercise` methods now emit spans with `exercise` and `language` fields for structured log filtering.

- **Add `/metrics` Prometheus endpoint** — new `benchmark-web/src/metrics.rs` exports `benchmark_exercises_total`, `benchmark_queue_depth`, `benchmark_active_workers`, and `benchmark_sessions_total` in Prometheus text format at `GET /metrics`.

## Configuration & deployment

- **Add `config.example.yaml`** — annotated example config for new developers. `config.yaml` added to `.gitignore`.

- **Add `.gitignore` entries** for `target/`, `Cargo.lock`, `.DS_Store`.

## Dependency hygiene

- **Replace `once_cell` with `std::sync::LazyLock`** — removed the `once_cell` dependency. Rust 1.80+ stabilized `LazyLock`.

## Cleanup

- **Remove `analyze_results` dead stub** — deleted the `anyhow::bail!()` placeholder.

- **Add TTL-based result cache throttling** — `ResultService::refresh_cache()` now skips rebuilds if the last refresh was less than 5 seconds ago, preventing full directory walks on every request.

## Files changed

22 files changed, 589 insertions, 481 deletions.
3 new files: `benchmark-web/src/config.rs`, `benchmark-web/src/metrics.rs`, `crates/benchmark-core/src/agent/exercise_files.rs`.
2 new files: `config.example.yaml`, `ROADMAP.md`.
