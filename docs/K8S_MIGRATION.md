# Migrating llm-benchmark to the k3s cluster

Status: **P1 and P2 done; P3 implemented and validated (2026-12-12), rollout pending the 1.6.3
image.** Images are pushed, the dashboard is live at `llm-benchmark.schell.io` with the canonical
results copied, and CI runs green on the Forgejo runner. P3 lives on
`feature/k8s-migration-p3`: it is tested against the live cluster, but the configmap still says
`sandbox.mode: local` until the app image carrying it is built and pinned. This is the migration record; the cluster-side infrastructure (runner, BuildKit, registry,
Flux) is documented in the home-network repo:
[`docs/k8s-cluster.md`](https://git.schell.io/dylan/home-network/src/branch/main/docs/k8s-cluster.md)
and [`docs/k8s-build-handoff.md`](https://git.schell.io/dylan/home-network/src/branch/main/docs/k8s-build-handoff.md).

## Current state (2026-12-12)

| Piece | State |
|---|---|
| Images | `forgejo.schell.io/dylan/llm-benchmark` (app) tags `1.6.0`, `1.6.1`, `1.6.2`, `latest`, `main`; `-sandbox` and `-agent` at `1.6.2`. CI (`.forgejo/workflows/docker.yml`) builds and pushes all three on a `main` push. |
| App | Flux-pinned digest in `apps/llm-benchmark`; pod 1/1; `https://llm-benchmark.schell.io` returns 200; loads `/config/config.yaml` (version 1.6.2 fixed the `--config` default that hid `CONFIG_PATH`). |
| Results | 5.7 GB / 18176 files copied into the 20 Gi PVC at `/data/results`; the dashboard renders the copied models. The loader is memory-hungry: 1 Gi OOMKilled it, the Deployment limit is now 4 Gi. |
| Runner | `capacity: 6`; each job pod requests 1 CPU / 2 Gi and may burst to 4 CPU / 4 Gi; BuildKit cache PVC 40 Gi. |
| CI | `ci.yml` + `docker.yml` green on the k3s runner; `main` protected (no direct push; 1 approval; admins bypass). |
| P3 | implemented: `Sandbox`/`SandboxFactory`, `PodSandbox`, `benchmark-web/src/cluster/`; dependency mirror deployed; AoC validator on Service DNS; local regression run. The configmap switch to `cluster` waits for the 1.6.3 image. |

Scope: run the dashboard and exercise execution on the k3s cluster (Turing Pi, arm64),
managed by Flux from `thecollective-gitops`, while keeping the local `docker` execution
path intact. **SWE-bench is explicitly out of scope**; the architecture must merely not
preclude it (see [Future expansion](#future-expansion)).

---

## Decisions (settled)

| Topic | Decision |
|---|---|
| Execution | **one Job per exercise**: the pod is the clean sandbox image with pi injected; its main container is a bounded `sleep` (1h) and the app drives it with the kube exec API |
| Agent packaging | pi leaves the runner image. A separate **agent image** (pi + extensions, 351 MB) is injected via an initContainer; the sandbox image stays clean |
| Harness packaging | the binary stays in the **app image** (`llm-benchmark`) and is **never injected** into the sandbox. The app runs the harness and execs commands into the pod |
| Who runs what | the app (harness) materialises the exercise, runs pi and the test command **via kube exec in the sandbox pod**, and collects via exec+tar. No SSH, no nested docker |
| Measurement | the recorded duration is captured right after the agent finishes (`pi.rs`), so the test run is not scored: one pod + exec yields the same result as today's fresh-container-per-command local mode |
| Pod GC | the Job's `sleep` is bounded (1h) with `backoffLimit: 0`, `activeDeadlineSeconds` and `ttlSecondsAfterFinished`, so a lost app leaves a pod that exits and is garbage-collected |
| App role | control plane + UI + persistence; it runs the harness and drives each exercise pod via exec (no docker in cluster mode) |
| Local mode | unchanged: `--sandbox docker` runs `docker run` exactly as today |
| Results volume | **RWO Longhorn** `/data`, the app is the only writer |
| Results root | **same root as the Mac** (`pi-{model}/…`), mixed |
| Merge rule | **`save_result` unchanged**: a slower success is discarded, so cluster runs only fill gaps where the Mac failed or never ran |
| Inference | **not on the cluster** — the agent's endpoint is `https://llama-swap.schell.io/v1` (aggregator → macstudio or whatever host serves the model) |
| Dashboard exposure | `llm-benchmark.schell.io`, LAN-only, **no auth** (like Longhorn/Headlamp) |
| Collection | the app execs `tar` in (materialise) and out (result + traces) of the pod's `/workspace` emptyDir, writes the RWO volume, deletes the Job |
| Dependency mirror | deployed in-cluster; assets exec'd into the sandbox by the app; URL via Service |
| Images | `forgejo.schell.io/dylan/llm-benchmark-{sandbox,agent}` + `llm-benchmark` (app) + `-runner` (local only), **arm64 only**, user-level registry secrets (available to all dylan repos) |
| Image builds | **no docker daemon anywhere in the cluster**: CI job pods drive the cluster's central **BuildKit** (buildx `driver: remote`, `endpoint: ${{ env.BUILDKIT_HOST }}` injected by the runner), exactly as `thecollective` does |
| Agents on cluster | pi + reference (the publishable images are pi-only; `INSTALL_CLAUDE=0`) |
| App image | binary + pi (historical JSONL→HTML trace export) |
| Cluster parallelism | 1 initially; the model-load gate is serialised in the scheduler |

---

## How a run works today (verified)

Everything crosses the host↔container boundary through **one temp directory per exercise**,
shared by three separate `docker run` invocations:

| Step | Where | Mounts | Produces |
|---|---|---|---|
| materialise | host binary (`agent/exercise_files.rs`) | — | `temp_work_dir/` from the embedded bundle, test patches applied (`test_patches.rs`), `models.json` in `temp_work_dir/.pi/agent` (`pi.rs::create_models_json`) |
| agent run | `docker run <runner image> pi --mode json …` | `{temp}:/workspace`, `{temp}/.claude:/home/runner/.claude`, `{temp}/.pi:/home/runner/.pi` | stdout JSON stream; `.pi/agent/sessions/*.jsonl` visible on the host through the `.pi` mount |
| trace export | `docker run … pi --export` (only `/workspace`, because the `.pi` mount breaks export) | `{temp}:/workspace` | `trace_*.html` |
| test verify | `docker run …` (`ReferenceAgent::run_tests_in_docker`) | `{temp}:/workspace` | test stdout, success |

Host-side only afterwards: `collect_pi_trace` copies the JSONL/HTML into
`results_dir/result_directory("pi", model)/` (a slashed model is sanitised, not nested), and
`ResultPersister::save_result`
(`crates/benchmark-core/src/persistence/mod.rs:104`) writes
`result_{agent}_{lang}_{ex}.json` with the attempts / overwrite-if-faster merge logic.
The temp dir is deleted. AoC adds `AOC_VALIDATOR_URL` (`http://host.docker.internal:<port>/api/aoc/validate`)
so the agent can call back into the dashboard, and reads `answer.txt` from the mounted workspace.

Two facts that shape the transplant:

- **pi is a one-shot CLI**, not an RPC server: `pi --mode json --tools … --provider … --model … <prompt>`,
  JSON events on stdout, sessions under `~/.pi`. Only the watchdog (`docker exec pkill`,
  `docker/stream_parser.rs` + `docker/watchdog.rs`) and the mounts are docker-specific.
- **the harness owns both ends.** It materialises the exercise (bytes embedded in the binary)
  and collects the trace/result; in cluster mode it execs both ends into the pod.

The measurement contract to preserve: **a fresh container per exercise** (no Gradle/npm/`/tmp`
state carries between exercises; speed is 95% of the composite score). Within an exercise, local
mode uses a fresh container per command (pi, then tests); the recorded duration is captured right
after the agent finishes (`pi.rs`), before the tests run, so one pod + exec produces the same
result.

---

## Target architecture

```
sandbox image   clean toolchains (today)      |  per-instance image (future, SWE)
agent image     pi + extensions               (351 MB, versioned independently)
app image       llm-benchmark binary + pi     (dashboard + harness; trixie)

Job pod (one per exercise)
  initContainer (agent image) -> /agent emptyDir   pi + extensions
  sandbox container: image = sandbox, command = sleep 3600, PATH += /agent
                     emptyDir /workspace (materialised by the app)
  Job: backoffLimit 0, activeDeadlineSeconds, ttlSecondsAfterFinished

app pod (harness)
  exec tar -C /workspace -xf -        materialise the exercise
  exec pi --mode json ...             stream stdout -> message processors -> SSE
  exec <test command>                 pass/fail only (not measured)
  exec tar -C /workspace -cf -        collect result JSON + traces
  writes /data/results/<subdir>, deletes the Job
  cancel = delete the Job | app crash = the Job's sleep expires -> TTL deletes it
```

Why this shape:

- **The harness is the app.** Keeping it out of the pod means the sandbox stays generic (any
  per-instance image later), the harness binary only has to run in the app image, and a harness
  change does not rebuild the 6.3 GB toolchain image. The kube exec API is the cluster equivalent
  of the `docker exec` the watchdog already uses.
- **No SSH.** Exec runs commands inside the sandbox's own filesystem and process tree, so pi and
  the tests keep today's measured shape (no remote timeout/budget/focused-read differences).
- **Job per exercise.** The pod is fresh per exercise and the workspace is materialised by the
  app; a Job per language batch would let Gradle/npm/`/tmp` state carry across exercises, which
  is a product change.
- **The test run is not measured.** `pi.rs` captures `duration_ms` right after the agent finishes,
  before the tests run, so a warm test container changes nothing in the result.
- **Bounded sleep.** If the app loses the Job (crash/roll), the pod exits on its own after the
  sleep and `ttlSecondsAfterFinished` removes it; a bare pod with `sleep infinity` would leak.

---

## Provisioning and collection, mapped

| Concern | Today | Cluster |
|---|---|---|
| exercise files in | materialised on the host, bind-mounted | exec'd in by the app (`tar -C /workspace -xf -`); the app owns the workspace |
| agent CLI in | baked in the runner image | injected from the agent image into `/agent` (initContainer), `PATH+=/agent` |
| harness in | host binary | stays in the **app pod**; its commands are exec'd into the sandbox |
| env (`OPENAI_BASE_URL`, mirror URL, AoC validator) | `docker run -e` | env of the `kube exec` command / the sandbox container |
| agent stdout | pipe from `docker run` | exec stream; the app forwards it into the message processors → SSE |
| `.pi` sessions | bind-mounted `.pi` | `exec tar` into the pod's `/workspace`, read back via `exec tar` |
| traces | host-side copies + `pi --export` in a container | harness-side copies + `pi --export` in the app pod |
| test command | `docker run` (toolchains image) | `kube exec` in the sandbox pod (same image, same toolchains) |
| result JSON | host-side `ResultPersister` | the app collects the pod's result via exec tar, applies the merge rule, and writes `/data/results/<subdir>/result.json` |
| watchdog | `docker exec pkill` | `kube exec pkill` in the pod (same `CommandWatchdog` shape) |
| cancellation | kill `docker run` | delete the Job (the app also kills the exec'd child on SIGTERM) |

---

## The app's role in cluster mode

It stays the same binary and becomes a scheduler + UI:

1. owns the queue and sessions (schedule, status, retry, cancel);
2. computes the run directory (`{agent}-{model}-{langs}`, `-rN`) — it reads the results dir;
3. serialises the model-load gate so pods do not race llama-swap loads;
4. creates one Job per exercise (sandbox image, pi injected, `sleep 3600` main container) with
   agent/model/thinking/language/exercise/results-subdir/endpoint/AoC validator URL;
5. execs `tar` in to materialise the exercise, execs pi (streaming stdout into the existing
   message processors → SSE), execs the test command, execs `tar` out for the result + traces;
6. applies `save_result`'s merge rule, writes the RWO volume, refreshes the result cache;
7. deletes the Job (or lets its bounded sleep + TTL collect it if the app lost track).

RBAC: ServiceAccount + Role for `jobs` (create/get/list/delete), `pods` (get/list, to learn the
pod name/IP), `pods/exec` (**get + create**), `pods/log`. The exec subresource authorizes as
`get` in this cluster even though the client opens the stream with POST; `create` alone returns
403 and every in-cluster exercise fails at the first exec.

---

## Storage and results

- `/data` is a **RWO Longhorn** volume: `config.yaml`, `results/`, scoring cache. The app is the
  only writer.
- Results land in the **same root as the Mac** (`/data/results/pi-{model}/…`). The collected
  `benchmark-results` (5.7 GB, 114 `pi-*` dirs + `reference-reference`, 18176 files) was copied
  in during P2; the `-0/-2/-3/-rust` snapshots stay local. The loader caches the tree: 1 Gi
  OOMKilled it, the Deployment limit is 4 Gi and sits around 2.9 Gi.
- **Merge rule (decided: unchanged).** `save_result` keeps a successful result only if the new
  run is **faster**, so cluster runs (RK3588) of exercises the Mac already solved are discarded;
  the Mac stays the speed reference. Cluster runs are therefore gap-fillers, which is the
  intended use: the cluster exercises the pipeline and measures models the Mac has not run.
- Provenance: record agent image id + sandbox image digest + category in the result, so cluster
  runs and future benchmarks are distinguishable. (Cheap; also needed because the root is mixed.)

---

## Images, CI, registry

Three arm64 images, pushed to `forgejo.schell.io/dylan/…` (repo-level `REGISTRY_USERNAME` /
`REGISTRY_PASSWORD`; the automatic workflow token cannot write packages):

| Image | Contents | Rebuild trigger |
|---|---|---|
| `llm-benchmark-sandbox` | toolchains only — **no agent CLI** (6.3 GB) | `docker/pins.env` changes |
| `llm-benchmark-agent` | pi + extensions (351 MB) | `PI_CODING_AGENT_VERSION` / extension pins |
| `llm-benchmark` | the binary + pi on trixie (glibc 2.41); dashboard + harness source | binary source or `Cargo.toml` version |
| `llm-benchmark-runner` | sandbox + agent assembled (6.5 GB) | local `docker run` only; not used by the cluster |

- `docker/runner.lock` still records the project version and the hash of every `docker/` input;
  the split stops a pi bump forcing a toolchain rebuild (agent 351 MB vs sandbox 6.3 GB).
- Local convenience: `llm-benchmark-runner` = sandbox + agent assembled, keeping the historical
  name so `config.yaml` and `DockerConfig::default_image()` are unchanged. Local runs stay one
  command and measure the same thing (pi still runs inside the sandbox).
- CI (Forgejo, k3s runner, `ubuntu-latest`): `ci.yml` (docker-verify, fmt, clippy,
  `cargo test --workspace --locked`, `--help` smoke). `docker.yml` builds and pushes the three
  images with **no docker daemon in the job pod**: `docker/setup-buildx-action@v4` with
  `driver: remote` and `endpoint: ${{ env.BUILDKIT_HOST }}` (the runner's
  `runner.envs.BUILDKIT_HOST` injects `tcp://buildkitd.buildkit.svc.cluster.local:1234`), then a
  `docker buildx build --push` per image — BuildKit pushes directly to the registry, so
  `load: true` / `docker push` do not work there. `docker/login-action` works daemonless. Same
  path as the collective (`home-network/docs/k8s-build-handoff.md`). The job sets
  `IMAGE_REGISTRY=forgejo.schell.io/dylan`, builds the arm64 binary with
  `cargo build --release --workspace`, and reads each image's build args from
  `./build.sh docker-args KIND` (the pin list lives in `docker/pins.env`, not in YAML). The app
  image is also tagged `:main`, which Flux's `imagepolicy` tracks to pin the digest in the
  Deployment. GitHub CI keeps the macOS release slices.
  The runner is sized for these builds: `capacity: 6`, each job pod requests 1 CPU / 2 Gi and may
  burst to 4 CPU / 4 Gi (the native arm64 Rust build is the heaviest job; 2 CPUs left it mostly
  serial), and the BuildKit cache PVC is 40 Gi because the 6.3 GB sandbox + cache did not fit in
  20 Gi (the first build died extracting the Rust toolchain with ENOSPC).

---

## GitOps

`apps/llm-benchmark/` in `thecollective-gitops` (the collective's app pattern):

`namespace.yaml`, `deployment.yaml` (Recreate, 1 replica, RWO PVC `/data`), `configmap.yaml`
(`config.yaml`), `externalsecret.yaml` (`forgejo-registry` imagePullSecret), `service.yaml`,
`ingress.yaml` (cert-manager TLS + ExternalDNS), `imagepolicy.yaml`/`imagerepository.yaml`/
`imageupdateautomation.yaml` (digest pinning), `rbac.yaml`, `pvc.yaml` (results),
`kustomization.yaml`.

Flux wiring mirrors `cluster/apps/thecollective/` in the home-network repo. Dashboard is exposed
at `llm-benchmark.schell.io` (LAN-only A record, no auth — like Longhorn/Headlamp); confirm before
P2.

---

## Phases and tasks

**P1 — CI on forgejo.** Done: `.forgejo/workflows/ci.yml` (docker-verify, fmt, clippy, tests,
`--help` smoke) is green on the k3s runner (the two failures hit were the rustup PATH fix and the
day-4 timing relaxation). `main` is protected: `enable_push: false`, `required_approvals: 1`,
`apply_to_admins: false`, contexts `CI / build (pull_request)`, `CI / lint (pull_request)`,
`CI / docker-inputs (pull_request)`. Direct pushes are rejected by the pre-receive hook; merges go
through a PR with `force_merge` (the admin bypass).

**P2 — images, gitops, results.** Done: `Dockerfile.sandbox` / `Dockerfile.agent` /
`Dockerfile.app`, `.forgejo/workflows/docker.yml` (arm64 builds → forgejo registry), and
`apps/llm-benchmark/` in `thecollective-gitops` (namespace, externalsecret, 20 Gi PVC, configmap,
rbac for jobs/pods/log/exec, deployment Recreate 1 replica + RWO `/data`, service, ingress TLS,
imagepolicy/imagerepository/imageupdateautomation on `:main`). Flux reconciled; the 5.7 GB results
were copied; the dashboard slice is verified (it works without docker — `is_available` is only
used by the CLI).

Two fixes landed during bring-up: the app image moved to `debian:trixie-slim` (the binary needs
glibc >= 2.39, bookworm has 2.36) with pi copied out of the agent image; and `--config` lost its
non-empty default so `CONFIG_PATH` is honoured. Versions 1.6.1 and 1.6.2 respectively.

**P3 — runtime.** Implemented and validated on `feature/k8s-migration-p3`. The shape that landed:

1. `crates/benchmark-core/src/sandbox.rs` defines `Sandbox` (`run`, `run_with_callback`,
   `run_with_env`, `environment`) and `SandboxFactory` (`create`, `environment`).
   `DockerSandbox`/`DockerSandboxFactory` delegate to today's `DockerClient`; the agents
   (`reference`, `pi`, `claude`) now hold a factory and create one sandbox at the start of
   `run_exercise_with_timeout`, so a cluster run gets a fresh Job per exercise even when the agent
   object is cloned by `run_all_exercises`.
2. `benchmark-web/src/cluster/` implements `PodSandboxFactory`/`PodSandbox`:
   - `job.rs` builds the Job (`backoffLimit: 0`, `activeDeadlineSeconds`, `ttlSecondsAfterFinished`,
     initContainer copying `/opt/pi` and `/opt/agent-ext`, `sleep 3600` sandbox container);
   - `exec.rs` wraps the kube exec API (streaming lines, exit code from the exec status cause,
     stdin for tar);
   - `tar.rs` tars the host workspace into `/workspace` and `.pi`/`.claude` into `/home/runner`,
     then collects them back after each command;
   - the per-Bash-call watchdog reuses `StreamParser` with a `ProcessKiller` that execs `pkill`
     in the pod;
   - cancellation and a whole-command timeout delete the Job; `Drop` deletes it on normal exit.
3. Dependency mirror: `apps/llm-benchmark/dependency-mirror-*.yaml` in `thecollective-gitops`
   deploy nginx with a 20 Gi Longhorn cache and a Service at
   `http://llm-benchmark-dependency-mirror:8088/maven2`. The app mounts the Gradle init script and
   Maven settings from a ConfigMap at `/deps`, and `PodSandbox` tars them into each pod before the
   first command and sets `LLMB_DEP_MIRROR_URL`. The factory probes `/healthz` at startup.
4. AoC: cluster runs use `http://llm-benchmark:<port>/api/aoc/validate` (Service DNS), because a
   pod cannot resolve `host.docker.internal`.
5. Endpoint: the configmap sets `OPENAI_BASE_URL=https://llama-swap.schell.io/v1` (and
   `ANTHROPIC_BASE_URL` for the Anthropic passthrough); the executor replaces the docker default
   only when the user has not set `OPENAI_BASE_URL` explicitly.
6. Regression: `cargo test --workspace --lib --bins --tests --locked`, `./build.sh lint`, a real
   local `docker run` (`reference`/`rust`/`alphametics`), and three ignored live-cluster tests
   (`live_pod_sandbox_creates_execs_and_collects`,
   `live_reference_exercise_runs_in_a_pod`,
   `live_mirror_assets_are_injected_and_reachable`) pass. The full web path was exercised both
   from a host binary and from the deployed app pod: schedule -> session -> Job -> test run ->
   result file, with the Job and pod deleted afterwards.
7. Rollout: merged as v1.6.3, CI built the arm64 app image, Flux pinned the digest, the configmap
   was flipped to `cluster` + mirror on, and the app pod restarted. A live in-cluster
   `reference`/`rust`/`alphametics` run completed (`cargo test` passed in 22 s) and its Job/pod
   were deleted.

Config keys are documented in `docs/CONFIGURATION.md`:

```yaml
sandbox:
  mode: "cluster"          # local (default) or cluster
  image: "…-sandbox:1.6.2"
  agent_image: "…-agent:1.6.2"
  namespace: "llm-benchmark"
  service_account: "llm-benchmark"
  image_pull_secret: "forgejo-registry"
  job_timeout_secs: 3600
  job_ttl_secs: 300
```

Cluster-mode validation runs only when `sandbox.mode` is `cluster`, so a local install keeps the
fresh-install defaults valid.

**Rollout order.** The app pod's configmap is currently `sandbox.mode: local` and
`docker.dependency_mirror.enabled: false`; the mirror Deployment is already healthy. Do not flip
the configmap before the image exists — a 1.6.2 pod ignores the `sandbox` block and would try
`docker run` inside the pod.

1. Merge `feature/k8s-migration-p3`; Forgejo CI builds the arm64 app image and tags `:main` and
   `:1.6.3`.
2. Let Flux's `imagepolicy` pin the new digest in the Deployment (or wait for the automation
   commit).
3. Flip `apps/llm-benchmark/configmap.yaml` to `sandbox.mode: cluster`,
   `docker.dependency_mirror.enabled: true`, `url:
   http://llm-benchmark-dependency-mirror:8088/maven2`, `assets_dir: /deps`.
4. Restart/reconcile, schedule one `reference`/`rust`/`alphametics` run from the dashboard, and
   confirm a `bench-*` Job appears, completes, and is deleted. The two ignored live tests are the
   local equivalent:

   ```bash
   KUBECONFIG=~/.kube/config-k3s cargo test -p benchmark-web --lib live_pod -- --ignored
   KUBECONFIG=~/.kube/config-k3s cargo test -p benchmark-web --lib live_reference -- --ignored
   ```

**P4 — thecollective onboarding** (optional, last): repo into the collective's project store /
workspace, org secrets, deploy lane.

---

## Risks / open items

- **Model-load gate on a remote endpoint**: the gate reads `/models` + `/running` on
  `llama-swap.schell.io`, and for peer-served models it degrades to silence, so a weight swap is
  billed to the first exercise that triggers it. Local Mac runs keep the gate working; cluster
  runs may not. Serialise it in the scheduler and keep parallelism 1 initially.
- **Parallelism vs the model-load gate**: today one lock serialises loads; per-pod gates would race.
  Keep cluster parallelism 1, or keep the gate in the scheduler only.
- **Dependency mirror**: `config.yaml` has it enabled and the repo states mirrored ≠ unmirrored.
  Cluster runs need the mirror Deployment (or they are not comparable).
- **Session loss**: sessions/queue are in-memory; an app roll loses them, while the Job keeps
  running and still writes artifacts. A lost app also leaves a bounded pod (`sleep 3600`) that
  `activeDeadlineSeconds`/`ttlSecondsAfterFinished` collect; the next app does not know its name.
- **Cluster Job cleanup on cancel**: the app deletes the Job when the token fires or the
  whole-command timeout expires. The pod's own `sleep 3600` is the fallback, not the normal path.
  A *failed* exec still relies on Drop (a spawned delete); a failed Job whose pod outlives the app
  is bounded by the same sleep/deadline. An error-path delete is a follow-up.
- **Retry timeout for the reference agent**: `compute_retry_timeout` uses the previous result's
  `duration`, which for the reference agent is the 3 ms file copy, so `retry=true` caps the
  container at 1 s and the test command is killed. Pre-existing (local and cluster); fix by
  returning `None` for `agent_name == "reference"`. Validation of the in-cluster run used a
  temporary duration override to avoid it.
- **Dependency mirror is a runtime dependency**: with `sandbox.mode: cluster` and
  `docker.dependency_mirror.enabled: true`, the app refuses to start if `/deps` assets are missing
  or `/healthz` is down. Cluster results are only comparable with mirrored local results.
- **Capacity**: SWE-Lite's ~300 instance images at 1.5–4 GB are ~0.5–1 TB in the forgejo registry
  (mac-mini-desktop has ~1 TB free); full SWE-bench does not fit. Lite barely does.
- **Licensing**: publishable images are pi-only (`INSTALL_CLAUDE=0`); the Claude agent stays local.
- **Trace export**: the app shells out to `pi --export` for historical JSONL; the app image must
  carry pi (MIT).
- **glibc (harness only)**: the harness binary is compiled on the k3s job pod (Ubuntu resolute),
  so it needs glibc >= 2.39; the app image uses trixie (2.41) and copies pi out of the agent image
  (verified: the dashboard pod starts). This no longer affects the sandbox: the harness is never
  injected, and pi (a prebuilt standalone) runs on bookworm. The runner image is unchanged and
  local mode never runs the harness inside it.
- **App memory**: the results loader is not memory-friendly. Loading the 5.7 GB / 18176-file tree
  OOMKilled the 1 Gi pod on startup; it is now 4 Gi and sits around 2.9 Gi. A larger results set
  needs a higher limit or a streaming/cached loader.
- **Test container state**: with one pod + exec, the test command shares the container with pi, so
  caches pi left in the rootfs (Gradle) are warm. The test run is not measured (`duration_ms` is
  captured before it), so this does not change pass/fail or the score.

---

## Keeping local mode

`--sandbox docker` keeps the existing `DockerClient` path byte-for-byte: `docker run`, the `.pi`/`.claude`
mounts, `docker exec pkill`, host-side persistence. Local runs use the convenience
`llm-benchmark-executor` image (sandbox + agent + harness) so pi runs in the same container shape as
the cluster, keeping local and cluster results comparable.

---

## Future expansion

SWE-bench (or any per-instance benchmark) would reuse the same pod shape:

- sandbox = the per-instance image (arm64 rebuilds exist: `epoch-research` publishes 1819/2294
  arm64 images; `green-hand-shandong/swe-bench-lite-arm64` rebuilds 300/300 Lite images);
- workspace = the image's own `/testbed` (nothing materialised);
- test spec = the dataset row (`FAIL_TO_PASS` / `PASS_TO_PASS` + eval script), not build-file
  heuristics;
- category + provenance already distinguish it in the results.

The seams to keep open now, without implementing SWE: a `Workspace` abstraction (embedded /
image-provided / cloned), a `TestSpec` abstraction (command + pass criteria), and result provenance.
`ExerciseSource` (`crates/benchmark-types/src/exercise_source.rs`) already covers the embedded
read side.
