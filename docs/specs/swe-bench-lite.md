# Spec: SWE-bench Lite benchmark category (DRAFT for discussion)

**Status:** Ready for implementation — decisions settled with operator 2026-12-18
**Author:** llm-benchmark contributors
**Date:** 2026-12-18
**Branch:** to be created off `main` (e.g. `feature/swe-bench-lite`)
**Related:** `swe-bench-images/docs/harness-integration-handoff.md` (source of truth for
the dataset side), `docs/specs/aoc2015-benchmark.md` (the closest existing "new category"
precedent), `docs/specs/embedded-exercises.md` (build-time sourcing model),
`docs/RESULT_FORMAT.md`, `swe-bench-images/grade.py` (reference grader).

---

## Objective

Add **SWE-bench Lite** (323 instances, arm64 images already built and golden-validated)
as a third `Category` (`Sweb`), alongside `Polyglot` and `Aoc2015`.

1. A new `Category::Sweb` threaded through `AgentResult`, sessions, queue items, results
   namespacing, forms, scheduling and the dashboard.
2. The harness runs each instance inside its **per-instance SWE-bench image**
   (`sweb.eval.arm64.<iid>:latest`), not the shared runner image, and not `/workspace`
   bind-mounted from the embedded bundle. The repo under test is `/testbed` inside the
   image.
3. Embed the instance assets needed at runtime: the list of solvable instances, each
   instance's `problem_statement` (the prompt), `eval.sh`, `tests.json`, and `gold.patch`
   (for the reference-agent baseline). Assets come from the pinned task repo
   (`TASKS_REF=3d07b464b7b311a0cbfb5ed5b2d8a3b96f84a33d`), **not** vendored in git.
4. Grading ports `swe-bench-images/grade.py` to Rust: run `eval.sh` in the container and
   decide RESOLVED/UNRESOLVED from `tests.json` (`FAIL_TO_PASS`/`PASS_TO_PASS`).
5. Handle the six `psf/requests` instances that need the pinned `httpbin.org` stand-in.

**Settled scope (operator, 2026-12-18):** only **reference + pi** agents for now; the agent
is injected at runtime the same way the Exercism benchmark injects it (per-instance base
image instead of a shared runner image); httpbin `--add-host` is injected **always** (the
real httpbin pod is deployed, so it should not harm tasks that don't need it); scoring is
**category-aware** (select Exercism / AoC / Sweb); `pyvista__pyvista-4315` is included but
not graded for now.

---

## What the dataset side already gives us (verified in `swe-bench-images/`)

- 323 arm64 images in `registry.schell.io/sweb.eval.arm64.<iid>:latest`.
- Validation record (gitignored `work/validation-verdicts.tsv`): **319 OK · 3
  OK-ORACLE-ONLY · 1 MISMATCH**.
  - OK-ORACLE-ONLY: `psf/requests` 863 / 1963 / 2674 — official F2P no longer
    discriminates against a faithful pinned httpbin. Agent grading is still valid **iff**
    the run uses the stand-in.
  - MISMATCH: `pyvista__pyvista-4315` — VTK build lacks `vtkCompositePolyDataMapper2`, so
    the gold patch cannot resolve; kept as a discriminating instance (a clever agent might
    restore the symbol).
- Each task dir has `problem_statement.md`, `eval.sh`, `tests.json`, `gold.patch`,
  `test.patch`, `task.yaml`, `environment.yml`, `Dockerfile`.
- `eval.sh` does: activate conda env `testbed`, `cd /testbed`, `pip install -e .`, apply the
  test patch, run the test command, emit `>>>>> End Test Output`. It applies the **test**
  patch itself — the agent must not have to. The gold patch is separate (`gold.patch`).
- `grade.py` is the reference parser (RESOLVED/UNRESOLVED, sympy/pytest/django runners,
  ANSI stripping, id guards, P2P-missing tolerance, strict F2P).

---

## Design decisions (settled with operator 2026-12-18)

| # | Question | Decision | Notes |
|---|---|---|---|
| 1 | Category name & serde string | `Category::Sweb`, serde `"sweb"` | Add `Sweb` to `ALL`/`parse`/`Display`; unknown strings still default `Polyglot`. |
| 2 | How the harness runs the image | `docker run` with the per-instance image; repo is `/testbed`; agent injected the same way the Exercism path injects it | SWE images are self-contained (repo at `/testbed`, conda env). "The part looks most like the existing benchmark, just a different base image — one per exercise instead of a shared image." |
| 3 | Agent kinds | **Reference + Pi only for now** (no Claude) | Reference = apply `gold.patch` (the baseline); Pi = the real agent. |
| 4 | Agent runtime injection | Same form as the Exercism benchmark: the agent is injected at runtime (the runner-image `/opt/pi` + `/opt/agent-ext` model, or the cluster sandbox's injected agent image). | The SWE images do not carry pi; reuse the existing injection mechanism, not a new one. |
| 5 | Where eval assets live at run time | Embed in the binary via build-time sourcing from `TASKS_REF` (mirroring embedded-exercises) | Self-contained binary; assets are small text. `gold.patch` is needed only for the reference baseline. |
| 6 | Grading location | Port `grade.py` into `benchmark-core` (or a new `benchmark-sweb` crate); grade from `eval.sh` output | Repo rule: never shell out to sibling binaries; share types via `benchmark-types`. The grader is likely similar to the regular benchmark's validation. |
| 7 | Scoring treatment | **Category-aware scoring**: `/compare` and `/scoring` let the user select category (Exercism / AoC / Sweb) | Categories never pollute each other; keep `scoring.tera` legend, API/ARCHITECTURE docs, CHANGELOG in sync. |
| 8 | httpbin handling | Inject the stand-in **always** (not category-gated): the "real" httpbin pod is deployed, so it should not harm tasks that don't need it. Address resolved by **host-side DNS lookup at startup**. | Never hardcode (it has moved); probe it like the dependency mirror; CA trust already baked into the six images. |
| 9 | pyvista__pyvista-4315 | Include, but **do not grade** it for now (or exclude from scoring) | Known-broken-oracle; the operator is fine with excluding or simply not grading it. |
| 10 | Stale-F2P display | Normal grading; footnote sourced from `docs/stale-f2p-requests.md` | Do not let the negative-column semantics leak into agent grading. |
| 11 | Membership source | **Commit a resolved `instances/lite-323.txt`** (+ asset-hash lock) | Auditable, stable denominator; build still verifies against `TASKS_REF`. |
| 12 | Result schema | Reuse `AgentResult`; add `Option<T>` + `#[serde(default)]` fields only if needed (e.g. `instance_id`) | Preserve all historical aliases and legacy timestamp/number formats; verify against a **real** result file. |
| 13 | Branch/merge | Continue on a feature branch; merge to `main` when done (or a series of branches if preferred) | Operator is fine with either. |
| 14 | Image naming in the cluster | Use the **registry-qualified** image (`registry.schell.io/sweb.eval.arm64.<iid>:latest`), never a local tag | Rely on k8s image storage GC; the cluster registry is the source of truth, and local tags would pin images and defeat GC. |
| 15 | `/workspace` vs `/testbed` | Make `/workspace` a symlink to `/testbed` during sandbox setup | SWE images keep the repo at `/testbed`; agent adapters assume `/workspace`. Symlink at setup so the existing mount/work-dir model works unchanged. |
| 16 | Implementation order | Start with the **reference agent** first | Exercises provisioning + grading end-to-end without waiting for an agent to actually solve a task; pi comes after. |

---

## Architecture sketch

### Image naming (cluster)

In the cluster deployment, reference images by their **registry-qualified** name
(`registry.schell.io/sweb.eval.arm64.<iid>:latest`) — never a local tag. The cluster
registry is the source of truth and k8s image storage GC should be relied on; local tags
would pin images and defeat that GC. The bare `ImageSpec` convention
(`sweb.eval.arm64.<iid>:latest`) is only for the local docker path.

### Agent runtime: local docker vs cluster

- **Local docker (never exercised since the k8s move):** `build_docker_run_command` has no
  agent-image injection. The local path relies on the *runner image* having pi baked in
  (`docker/Dockerfile.runner.debian` copies `/opt/pi` + `/opt/agent-ext` from the agent
  image; `docker.image` is the runner). So local docker cannot inject pi into an arbitrary
  SWE image today — it needs a real injection mechanism (extract `/opt/pi` + `/opt/agent-ext`
  from `sandbox.agent_image` and copy/bind into the task container, like `smoke-test.sh`).
- **Cluster:** pi is injected from `sandbox.agent_image` via an initContainer into
  `/agent` + `/agent-ext` emptyDirs and `PATH+=/agent`; the sandbox image is the clean
  per-exercise image.

For Sweb, both paths need pi in a **per-instance task image** (which does not carry pi).
So the local docker path gains an agent-injection step (the same `/opt/pi` + `/opt/agent-ext`
shape), and the cluster path reuses the existing initContainer injection. The reference
agent needs no injected CLI at all — it just applies `gold.patch` and runs `eval.sh` — so
reference-first is also the way to test the local docker path without solving pi injection.

### `/workspace` → `/testbed` symlink (two sandbox paths)

SWE images keep the repo at `/testbed` (conda env `testbed`), while the agent adapters and
sandbox model assume `/workspace`. There are **two parallel sandbox implementations** of the
`Sandbox` trait, and both hardcode `/workspace`:

- **Local docker** — `build_docker_run_command` in `crates/benchmark-core/src/docker/client.rs`
  emits `-v <host_dir>:/workspace` and `-w /workspace`.
- **Cluster** — `benchmark-web/src/cluster/mod.rs` `sync_in`/`sync_out` tar to/from
  `/workspace` and `pod_work_dir` defaults to `/workspace`. **It never calls
  `build_docker_run_command`** — k8s is a separate implementation.

So the Sweb mount/work-dir change must be made in **both** places. Preferred: mount
`/testbed` and symlink `/workspace` → `/testbed` at setup (docker: after the `-v` mount and
before exec; cluster: in the setup shell before `tar_in`), which preserves trace/tar-out
consistency and leaves the existing `/workspace` literals in the agent adapters working.

### httpbin injection is per-path too

`--add-host httpbin.org:<addr>` is a **docker-run** flag, so it belongs in
`build_docker_run_command` (local docker only). On **k8s** there is no docker-run flag: the
pod must reach the stand-in via the cluster network (pod spec `hostAliases`, or the ingress
is reachable by DNS from the pod). The handoff's `--add-host` note is the local path only —
verify how the cluster pod resolves `httpbin.org` and handle that separately.

### Category + domain (`benchmark-types`)

- `Category::Sweb` variant, `"sweb"` serde, `ALL`, `parse` (`"sweb" | "swebench"`),
  `Display`.
- A `SwebInstance` model: `instance_id`, `repo`, `base_commit`, `problem_statement`
  (embedded), plus the eval assets (`eval.sh`, `tests.json`, `gold.patch`) — likely as a
  new `SwebSource` trait (analogous to `ExerciseSource`) so the embedded bundle and tests
  share a boundary.
- `AgentResult` already has `category`; add `Option<String> instance_id` (serde default)
  if the exercise-name field is not enough. Confirm what `exercise_name` should hold
  (`instance_id` like `astropy__astropy-6938`).

### Embedded bundle (`benchmark-sweb` + build-support crate)

- Mirror `benchmark-exercises-build`: fetch from `TASKS_REF` at build time, select Lite
  (323), stage `problem_statement.md`, `eval.sh`, `tests.json`, `gold.patch` under
  `target/sweb-bundle`, embed via `rust-embed`. Cache + lock for reproducibility; offline
  mode.
- Do **not** commit third-party content; commit a manifest/lock (pin `TASKS_REF`).

### Runner (`benchmark-core`)

- `SwebRunner` paralleling `ExerciseRunner`/`AocRunner`:
  1. materialize the prompt (`problem_statement.md`) + any setup files into the container;
  2. run the agent in the **per-instance** image with the agent runtime injected the same
     way the Exercism path injects it;
  3. run `eval.sh` in the container;
  4. grade the log against `tests.json` (Rust port of `grade.py`);
  5. persist an `AgentResult` with `category = Sweb`, `exercise_name = instance_id`.
- `Agent::run_sweb(...)` default-`Err` method on the `Agent` trait (like `run_aoc`), with
  implementations for **pi and reference only** for now (no Claude). Reference applies
  `gold.patch` and expects RESOLVED (except pyvista, not graded).

### Docker layer (`crates/benchmark-core/src/docker/client.rs`) — local path only

- Add the `--add-host httpbin.org:<addr>` injection at `build_docker_run_command`, mirroring
  the dependency-mirror pattern, injected **always** (not category-gated) per operator: the
  real httpbin pod is deployed and should not harm tasks that don't need it.
- Resolve `<addr>` at runtime by **host-side DNS lookup** at startup; probe like the
  localhost `/v1/models` probe. The CA trust is already baked into the six images; no extra
  cert wiring beyond `--add-host`.
- Image pulls keep `docker.pull_timeout`; liveness monitor must not abort during pulls.
- **Cluster path is separate**: k8s never calls `build_docker_run_command`; reach the
  stand-in via the cluster network (pod spec `hostAliases` or Service/ingress DNS).

### Web (`benchmark-web`)

- Category-aware forms/scheduling: a `/run-sweb` form (instance selection or all-323),
  `/api/sweb/queue/schedule`, `/api/sweb/instances`.
- Executor branch `session.category == Category::Sweb` → `execute_sweb`.
- Dashboard/result filter by category; results namespaced under
  `results/{agent}-{model}/sweb/`.
- **Category-aware scoring**: `/compare` and `/scoring` let the user select category
  (Exercism / AoC / Sweb), keeping categories from polluting each other. `pyvista__pyvista-4315`
  is excluded or not graded for now. Sync `scoring.tera` legend, docs/API.md,
  docs/ARCHITECTURE.md, CHANGELOG; call out score non-comparability on any formula change.

---

## Risks & gotchas (from the handoff + code reading)

1. **Agent CLI not in SWE images.** The upstream task images do not contain pi/claude. The
   harness must inject the agent runtime the same way the Exercism path does (the runner
   image's `/opt/pi` + `/opt/agent-ext`, or the cluster sandbox's injected agent image).
   Confirm this works with the pi adapter's work-dir assumptions — SWE uses `/testbed`,
   so the agent's work dir and any `.pi`/`.claude` mounts differ from Exercism. Making
   `/workspace` a symlink to `/testbed` at sandbox setup should keep the existing
   work-dir/mount plumbing intact. This is the biggest unknown. Only pi + reference are
   in scope for now (no Claude).
2. **`eval.sh` applies the test patch itself.** The harness must NOT pre-apply
   `test.patch`; only the gold baseline applies `gold.patch` before `eval.sh`.
3. **httpbin stand-in for 6 instances.** Without `--add-host httpbin.org:<addr>` the run is
   silently wrong (false positives on 863/1963, env-dependent base on 2674). Resolve the
   address at runtime; never hardcode (it moved once). Inject always per operator.
4. **Non-editable pip install shadowing** (already fixed in the images; do not reintroduce).
5. **Grade.py port fidelity.** ANSI stripping, sympy/pytest/django shapes, truncated
   parametrize ids, P2P-missing tolerance, strict F2P, the `End Test Output` sentinel.
   Port carefully with unit tests using real eval logs.
6. **Result schema invariants.** New fields `Option<T>` + `#[serde(default)]`; keep
   aliases and legacy timestamp/number deserializers; verify against a real result file.
7. **Stale-F2P / pyvista semantics** must not be read as agent-grading failures;
   pyvista is included but not graded for now.
8. **Fidelity caveat** for any published numbers: a stand-in-httpbin run is not the same
   measurement as an unmocked one.
9. **Verify-before-done**: rebuild, confirm binary timestamp moved and a NEW process serves;
   reproduce with the exact URL/steps.
10. **Hands-off live runs**: never start/stop the web server or containers unprompted.
11. **Approval gates**: pushes and image pushes are explicit each time; "push" = both
    remotes unless the user names one.
12. **`cargo --workspace`**: bare `cargo build` only builds the launcher.

---

## Plan (ordered, incremental, TDD)

1. **Spec + decisions** — settled above; spec is ready for implementation. Begin on a
   feature branch off `main`; merge to `main` when done (operator is fine with a series of
   branches too).
2. **Reference-agent-first path** — implement the Sweb provisioning + grading path with the
   **reference agent first** (apply `gold.patch`, run `eval.sh`, grade), so the whole
   provision → run → grade loop is exercised end-to-end without waiting for a model to
   solve a task. Then add pi.
3. **Category plumbing** — add `Category::Sweb`; thread through `AgentResult`, sessions,
   queue items, results namespacing, forms, scheduling, dashboard, category-aware scoring.
   Tests: default/parse/serde, namespace isolation, legacy result compat.
4. **Sweb domain + embedded bundle** — `SwebInstance`/`SwebSource`; build-support crate
   fetches from `TASKS_REF`, stages + embeds assets; committed `instances/lite-323.txt` +
   asset-hash lock; offline mode.
5. **Grader port** — Rust port of `grade.py` in `benchmark-core` (or `benchmark-sweb`);
   unit tests against real eval logs for sympy/pytest/django; strict F2P; sentinel.
6. **Runner** — `SwebRunner`; materialize prompt; run in instance image with agent runtime
   injected; `/workspace` → `/testbed` symlink; run `eval.sh`; grade; persist
   `AgentResult(category=Sweb)`.
7. **Agent impls** — `run_sweb` on pi/reference only for now (no Claude); reference =
   apply `gold.patch`, expect RESOLVED except pyvista (not graded).
8. **Docker httpbin injection** — `--add-host httpbin.org:<addr>` at
   `build_docker_run_command`, injected always; host-side DNS resolve at startup + probe;
   config precedence in `AppConfig`; sync `config.example.yaml`, `docs/DEVELOPER.md`,
   CHANGELOG.
9. **Web routes/forms** — `/run-sweb`, `/api/sweb/*`; executor branch; dashboard filter.
10. **Docs** — README, API.md, ARCHITECTURE.md, RESULT_FORMAT.md, CONFIGURATION.md,
    EXERCISE_SELECTION.md, CHANGELOG; keep `scoring.tera` legend in sync if scoring changes.
11. **Verification** — `./build.sh lint`, `cargo test --workspace --lib --bins --tests
    --locked`, `cargo build --release --workspace --locked`; Docker integration for a
    reference-agent instance end-to-end; regression that existing Exercism/AoC flows and
    result paths are unchanged.

---

## Open questions remaining

None — all decisions settled with the operator 2026-12-18. See "Design decisions"
and "Resolved questions" below.

**Local docker testing:** the operator confirmed it's fine to run docker locally while
developing (the app has not run locally since the k8s move). That means the local path's
`build_docker_run_command` and its agent injection need alteration; note the local path was
never exercised for pi injection. Reference-first lets us test the local path without
solving pi injection first.

### Resolved questions (2026-12-18)

- **httpbin address** — resolve `httpbin.org` via a **host-side DNS lookup at startup** and
  use that address for `--add-host httpbin.org:<addr>`; no cluster API dependency. Cache per
  process; a failed resolve costs a startup message (never a silently wrong run).
- **Membership** — commit a resolved `instances/lite-323.txt` (plus an asset-hash lock) so
  the denominator is auditable and stable; the build still verifies against `TASKS_REF`.
