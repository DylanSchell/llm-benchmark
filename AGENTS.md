# AGENTS.md

Work here is measured, literally: this repository benchmarks coding agents against Exercism
exercises and Advent of Code 2015 days, and the results are the product. A change that quietly
alters what an agent is asked to do, what it runs against, or how a run is scored is a product
change, not a refactor.

## Commands

```bash
./build.sh lint                                             # rustfmt + clippy -D warnings (CI gate)
cargo test --workspace --lib --bins --tests --locked        # everything CI runs
cargo build --release --workspace --locked                  # --workspace is load-bearing, see below
./build.sh docker-build                                     # the runner image
./build.sh docker-verify                                    # docker/ inputs vs runner.lock
```

`Cargo.toml` sets `default-members = ["."]`, so a bare `cargo build` produces only the launcher
and silently leaves `benchmark-cli`, `benchmark-reporter` and `benchmark-token-report` unbuilt.
Build and test with `--workspace`. The release binaries are smoke-tested by CI with `--help`;
add the same step if a new binary appears.

CI (`.github/workflows/build.yml`) runs, in order: `docker-verify`, `cargo fmt --all --check`,
`cargo clippy --all --workspace --all-targets -- -D warnings`, the tests, the release builds
(linux x64/arm64, macOS arm64 + an x86_64 cross slice), a lock-freshness check and packaging.
Clippy is at zero warnings. If a lint has to be silenced, silence it at the site with the reason
in a comment — do not lower the bar workspace-wide.

## Layout

- `crates/benchmark-types` — plain data: `Config`, `AgentResult`, the `Agent` trait, `ThinkingLevel`
  and the reasoning registry. No I/O beyond reading `config.yaml`.
- `crates/benchmark-core` — the execution machinery: `DockerClient`, `CommandWatchdog`,
  `StreamParser`, the agent adapters (`pi`, `claude`, `reference`), `ExerciseRunner`, persistence.
- `crates/benchmark-exercises{,-build}` — the embedded exercise bundle, assembled at build time.
- `crates/benchmark-aoc2015` — AoC reference solutions; these are benchmark fixtures, so a change
  here changes the expected answers.
- `benchmark-web` — Axum dashboard: `routes/` per feature, `services/` (session_manager,
  queue_processor, benchmark_executor, result_service, benchmark_service).
- `benchmark-cli`, `benchmark-reporter`, `benchmark-token-report`, `src/` — the four binaries.

The top-level `src/` binary is a thin launcher: `web` delegates to `benchmark-web`
(`benchmark_web::run_web_server()`), `report` to `benchmark-reporter`, `token-report` to
`benchmark-token-report`; benchmark-cli is folded into the launcher because it is itself just a
launcher. Never copy crate source into it — a duplicated `src/web/` tree once shadowed
`benchmark-web/` and made edits no-ops — and never shell out to the other binaries; call library
functions. When in doubt about which code a command runs, check `default-members` and the
dispatch in `src/main.rs` before editing.

## Invariants that are easy to break

- **Hand-written `Default` impls** for every config struct match the `#[serde(default = "...")]`
  attributes on purpose. `#[derive(Default)]` ignores those attributes and produced a config with
  an empty image, a zero timeout and an empty results directory. `Config::default()` is also the
  documented fresh-install state with no `config.yaml` at all, so it must satisfy `validate()`.
- **First run works from an empty directory.** Shipped binaries are tested on fresh machines
  with no config, no repo and nothing on disk: a missing config warns and uses defaults (never
  fatal); templates/static are embedded via rust-embed and exercises via the build-time sourcing
  pipeline; startup probes localhost ports (8000, 8080, 9931 — 8080 preferred) for a
  `GET /v1/models` returning a real `data` array and derives the container's `OPENAI_BASE_URL`
  from the detected endpoint (remote endpoints are never rewritten); image pulls get their own
  `docker.pull_timeout` budget (default 1800s) that the liveness monitor's "container not created
  yet" state must not abort. Acceptance check: unpack a release tarball into an empty dir and
  exercise every route and command.
- **Prompts never reach logs** — an explicit user request; regressions are bugs. The prompt is a
  separate `Option<&str>` parameter, not part of `command`; the Docker layer appends it to exec
  args only when present and always logs the real command. Masking prompts inside the Docker
  client layer is the design mistake to avoid. Test commands (`cargo test`, `./gradlew test`)
  have no prompt and log verbatim.
- **Version pins.** `docker/pins.env` is the single source of truth for everything the runner image
  pulls. Any change there is a runner-image change and needs a `Cargo.toml` version bump; CI's
  `docker-inputs` job enforces it via `./build.sh docker-verify`. `docker.yml` hash-gates the
  sandbox/agent image builds on the same `docker/` inputs (`inputHash` vs `./build.sh docker-hash`):
  they rebuild only when those inputs change, are retagged from `:latest` when the `:<version>` tag
  is missing (source-only releases), and the app image builds on every triggered commit.
- **Exercise content is not committed.** `exercises.manifest.yaml` pins upstream tracks; the build
  script re-fetches, prunes and rewrites `exercises.lock.yaml`, which *is* committed and which CI
  diffs. Touch the manifest → rebuild `benchmark-exercises` → commit the regenerated lock.
- **SCREAMING_CASE is the wire format, frozen by stored results and the dashboard.** The
  `RunStatus` and `QueueItemStatus` variants are serde output that every stored result file and
  the dashboard templates/JS read verbatim; they are why `clippy::upper_case_acronyms` is allowed
  at those two enums. (The Java-reference `html_equality` suite that once protected this was
  removed 2026-12-19 — Java is no longer a consumer, but the spelling is still load-bearing.)
- **Config precedence** is flag → env (`CONFIG_PATH`, `SERVER_PORT`, `RESULTS_DIR`, `PARALLELISM`)
  → `config.yaml` → default, resolved once in `benchmark-web/src/config.rs::AppConfig`. Pass flags
  as data (`WebOverrides`); do not shuttle them through the process environment.
- **A poisoned lock must not take the process down.** Use
  `benchmark_types::util::recover_poisoned` rather than `.unwrap()` on a shared `Mutex`/`RwLock`.
- **Cancellation must be prompt.** Long-running Docker commands take a `CancellationToken`; the
  watchdog kills in-container processes so a cancelled session does not wait out the container
  timeout. Keep new agent adapters on that path.
- **Grading is detached; finalization has one owner.** For single-exercise web runs the worker
  slot is released at agent-phase end and verification continues in a detached task on the item's
  pod. The session/queue-item terminal transition belongs to that task's `FinalizeGuard`
  (Drop-based, idempotent; panic → FAILED; a user cancellation during `GRADING` is terminal and
  never overwritten). A handed-off run must not also mark the session terminal from the worker
  path, and phase B must always receive the cancellation token.

## Errors

`anyhow` at the binaries, typed `thiserror` in the libraries (`ConfigError` today;
`library-errors` in `.agents/skills` states the target shape). `Display` names only its own
failure — never the source, which reporters print separately. Context says what was attempted.
Batch processing must also never report only aggregate counts: name each failing or skipped item
with its path and concrete reason (loaded vs. intentionally skipped vs. errored), and collect
diagnostics from worker tasks so they survive parallel processing.

## Verify before done

- This repo has a history of duplicate implementations (`src/web/` vs `benchmark-web/src/`)
  where edits to one copy had no effect because the other ran. Before changing web/CLI behavior,
  confirm which crate the running binary uses: workspace membership, `default-members`,
  subcommand dispatch.
- After any benchmark-web change: rebuild and confirm the binary timestamp moved (`cargo build`
  can be a no-op); confirm a NEW process is serving (PID + start time — a stale server was the
  repeated root cause); load the exact URL the user cited and confirm the rendered output. A
  committed change plus a restart is not proof — re-run the failing case and show the new result.
- The user's reported symptom is the acceptance criterion: reproduce with their exact URL and
  steps (empty query params included), fix, re-verify end-to-end. Incidental bugs found along
  the way are reported separately, never presented as "the fix".
- File a bug in the Forgejo issue tracker (`dylan/llm-benchmark`; auth via
  `~/.pi/agent/credentials/forgejo.md`) for every pre-existing bug encountered, even when it is
  outside the current change's scope. Filing is pre-authorized by this rule; cite every issue
  number/URL in the final report.
- When a fix does not change observed behavior, stop and re-trace the real call path and the
  actual data files; never offer speculative explanations as conclusions.

## Hands-off: live runs

The user owns the web server and drives benchmark runs from it. Never start, stop, restart, kill
or respawn the server, an exercise or a container (no `pkill`, no `cargo run -r web`, no `nohup`
launch) unless explicitly asked.

- While a batch is active: no new exercises, no scheduled runs. Debug read-only — curl the SSE
  stream (`/api/benchmark/{id}/stream`), inspect queue/results via the API, read trace files,
  `docker inspect`.
- If a fix needs a restarted binary, tell the user and let them restart. If you touched the
  server by accident, say so immediately and free the port.
- Any process you start yourself: record its PID, state it explicitly, kill it on request. Do
  not assume a restart you performed is what the user is running.

## Git discipline

- Land work promptly once verified — commit proactively after a coherent, tested change set;
  when the user approves ("commit and push", "lgtm"), commit immediately. Before answering
  "nothing to commit" or "these are pre-existing", run `git status`/`git diff` and check
  `git log`: you are the only author here, and your own earlier session work may be uncommitted.
  Unrelated changes get listed and asked about — never swept in or mislabeled. One logical
  change per commit; commit only files this change set touched.
- `config.yaml` carries a pre-existing local modification (the dependency-mirror block) and is
  never committed; `config.example.yaml` is the canonical doc. Leave it unstaged or
  `git restore` it — never re-"discover" it as an unexplained change.
- Push to `origin` only (Forgejo, `ssh://dylan@git.schell.io:2222/dylan/llm-benchmark.git`).
  A Forgejo push mirror syncs every branch and tag to `github` (DylanSchell/llm-benchmark,
  public) within seconds of any push — event-driven, with an 8h periodic safety net — so
  "push" never means two remotes. Never push to `github` directly: the mirror uses
  `git push --mirror` semantics and force-pushes, so direct-side divergence is overwritten
  at the next sync. Ref deletions propagate at the next sync and can lag a few minutes.
- "Ready for CI" means committed AND pushed — CI and Flux only act on pushed commits. Report
  the hash and diff stats; verify CI started; if you cannot push, say so.
- Substantive work goes on a feature branch; never commit feature work to main while a run is
  using it. With a run in flight from the main worktree, do not `git switch` there — add a
  stacked worktree (`git worktree add ../llm-benchmark-<topic> -b feature/<topic> feature/<base>`),
  preferring stacking when the in-flight branch already contains main. Merge only after a
  pre-merge test gate on exactly what main will become; rebase stacked branches onto the new
  main; clean up merged worktrees and branches.

## Results are the product

One JSON result file per run; 10k+ already exist under `~/Developer/benchmark-results`. Result
JSON is a persisted product, not a refactor detail:

- Never change the schema of result structs (`AgentResult`, `CachedResult`) without
  backward-compatible deserialization: keep fields `Option<T>` + `#[serde(default)]` where older
  files may lack them (`containerId`, `output`); preserve every historical field-name alias
  (camelCase and snake_case) and custom deserializers for legacy formats (float-epoch vs
  RFC3339 timestamps; seconds-as-float vs milliseconds-as-int).
- Verify schema changes against REAL result files, not just synthetic fixtures — at least one
  test deserialized from a real sample.
- `save_result` overwrite rules, independent of the `retry` flag: a failure never overwrites a
  success; a slower success never overwrites a faster one; `attempts` always increments on
  overwrite. The `retry` flag controls scheduling only and must not appear in save signatures.
- Categories never pollute each other: a new exercise set gets its own `Category` threaded
  through `AgentResult`, sessions and queue items, with results namespaced under
  `results/{agent}-{model}/{category}/` (e.g. `aoc2015/`) — never the top-level Exercism
  namespace. Forms, scheduling and the dashboard are category-aware.

## Scoring policy

- `/compare` and `/scoring` exclude AoC 2015 and reference-agent results: the reference agent is
  always correct and makes no LLM calls (scoring it would set an unmeetable baseline), and AoC
  is a different fixture family with a different denominator.
- Correctness is a gate, never a weight: a model that passed every expected exercise always
  ranks above any model with failures. Within a tier, speed is primary (ratio to the fastest
  successful run); tokens are tie-breakers only (~5%). A faster result outscores a slower one
  even with more tokens.
- Sanity-check aggregates before presenting: a model with 1 run must not score 100% or rank #1
  (missing exercises count as failures against the full benchmark size); if the top-N cluster at
  99%+, the metric lacks discrimination — say so and propose a fix. After a formula change,
  hand-calculate one entry against the stated formula.
- Keep code, the `scoring.tera` legend, `docs/API.md` and `docs/ARCHITECTURE.md` in sync; a
  formula change makes stored scores non-comparable — call it out in the CHANGELOG/version bump.

## Reuse and derive

- Before defining a struct for shared data, search `benchmark-types` first — `AgentResult` /
  `ExerciseResult` in `benchmark-types/src/agent/mod.rs` already model result files. No
  per-crate duplicate deserialization structs; change the shared type and let all crates consume
  it.
- Before writing logic that derives values the codebase already computes (exercise sets,
  expected counts, scoring inputs), locate and reuse it — including listing services like
  `get_exercises_for_language`. When the user says "there is already code for X", read it first
  and treat it as authoritative.
- Compute, don't hardcode: full-set size = sum of exercises across languages and quick-set = the
  quick-bench predicate (never literals like 225/155); never hardcode a value that exists in
  configuration (`docker.timeout`, currently 3600); justify or drop arbitrary multipliers;
  256k = 262144, never 256000.

## Command discipline

- Never run bare `grep`/`grep -r` from the repo root: it crawls `.git` and 127+ leftover
  `.benchmark-temp` dirs and takes minutes. Use `rg` or scope the path; for quick checks prefer
  `cargo check` with plain `tail` over grep pipelines.
- Bound every long-running command with `timeout` (e.g. `timeout 300 <cmd>`); an unbounded hang
  blocks the session, and a timeout is information, not success. Keep test timeouts tight
  (~120s, not 1200s) — if a suite legitimately takes minutes, measure which and fix it.
- Poll/wait loops: derive conditions from the tool's actual output shape (e.g. CI run status
  values), not assumed strings; verify the exit path with a failing case before letting a script
  run unattended; detect failure as well as success and abort-and-report immediately instead of
  sitting on a timeout. If the user aborts the same loop twice, re-derive the condition from raw
  tool output before rerunning.

## Dependencies, releases, cost

- Prefer vetted canonical crates over homegrown implementations (e.g. RustCrypto `md-5` over a
  vendored `md5.rs`) unless the user explicitly asks for self-containment.
- Forgejo CI and multi-arch image builds are slow: batch small extra changes that arrive while a
  release is in flight into the same commit and version bump — one release = one CI run = one
  image build. List every batched item in the CHANGELOG and run the full verification suite once
  for the whole batch.
- The user stays on GitHub's free tier: verify cost from official billing docs before adopting
  any hosted service, and quote exact terms. Verified facts: public repo → standard hosted
  runners are free/unmetered; larger runners are always charged; self-hosted runners on the
  Actions cloud became billed 2026-03-01; GHCR storage/bandwidth is "currently free"
  (provisional); public GHCR packages allow anonymous pulls. Check
  `gh repo view --json visibility` before reasoning about cost. Licensing is part of the same
  question: claude-code is all-rights-reserved (public images keep `INSTALL_CLAUDE=0`); Liberica
  JDK is GPLv2+CE with source-offer obligations for public distribution.

## Where things are documented

`README.md` (install, run, endpoints) · `docs/ARCHITECTURE.md` (crates, data flow, docker contract,
error handling, testing) · `docs/DEVELOPER.md` (runner image, re-pinning, release flow,
cluster rollout) · `docs/API.md` (HTTP surface) · `ROADMAP.md` (known gaps, including the ones this file's siblings
in `.agents/skills/` walk through).

## Symposium

`cargo agents` installs crate-specific skills into `.agents/skills/` and `.claude/skills/`; those
copies are self-ignoring and not committed. Maintainer skills authored *for* this repo live in
`.agents/skills/` as tracked directories with real content — see `adding-an-exercise`,
`bumping-the-runner-image`, `tracing-a-benchmark-run`, `adding-an-agent-adapter`,
`tune-exercise-prompt`.
