# Migrating llm-benchmark to the k3s cluster

Status: **plan agreed, implementation not started.** This is the migration record; the
cluster-side infrastructure (runner, BuildKit, registry, Flux) is documented in the
home-network repo: [`docs/k8s-cluster.md`](https://git.schell.io/dylan/home-network/src/branch/main/docs/k8s-cluster.md)
and [`docs/k8s-build-handoff.md`](https://git.schell.io/dylan/home-network/src/branch/main/docs/k8s-build-handoff.md).

Scope: run the dashboard and exercise execution on the k3s cluster (Turing Pi, arm64),
managed by Flux from `thecollective-gitops`, while keeping the local `docker` execution
path intact. **SWE-bench is explicitly out of scope**; the architecture must merely not
preclude it (see [Future expansion](#future-expansion)).

---

## Decisions (settled)

| Topic | Decision |
|---|---|
| Execution | **one Job per exercise**; the pod runs a clean sandbox container with the agent and the harness injected into it |
| Agent packaging | pi leaves the runner image. A separate **agent image** (pi + extensions, ~133 MB) is injected; the sandbox image stays clean |
| Harness packaging | the binary rides in the **app image** (`llm-benchmark`, agent + binary); the harness initContainer copies `/usr/local/bin/llm-benchmark` out of it into the sandbox |
| Who runs what | the harness runs **inside the sandbox container**, spawns pi as a child, runs the tests there. No SSH, no nested docker |
| App role | control plane + UI + persistence; it no longer executes exercises in cluster mode |
| Local mode | unchanged: `--sandbox docker` runs `docker run` exactly as today |
| Results volume | **RWO Longhorn** `/data`, the app is the only writer |
| Results root | **same root as the Mac** (`pi-{model}/…`), mixed |
| Merge rule | **`save_result` unchanged**: a slower success is discarded, so cluster runs only fill gaps where the Mac failed or never ran |
| Inference | **not on the cluster** — the agent's endpoint is `https://llama-swap.schell.io/v1` (aggregator → macstudio or whatever host serves the model) |
| Dashboard exposure | `llm-benchmark.schell.io`, LAN-only, **no auth** (like Longhorn/Headlamp) |
| Collection | pod writes `/artifacts`; a `pause` sidecar keeps the pod alive; the app `exec`s `tar` out, writes the RWO volume, deletes the Job |
| Dependency mirror | deployed in-cluster; assets injected into the sandbox by the harness; URL via Service |
| Images | `forgejo.schell.io/dylan/llm-benchmark-{sandbox,agent}` + `llm-benchmark` (app) + `-runner` (local only), **arm64 only**, repo-level registry secrets |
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
`results_dir/pi-{model}/`, and `ResultPersister::save_result`
(`crates/benchmark-core/src/persistence/mod.rs:104`) writes
`result_{agent}_{lang}_{ex}.json` with the attempts / overwrite-if-faster merge logic.
The temp dir is deleted. AoC adds `AOC_VALIDATOR_URL` (`http://host.docker.internal:<port>/api/aoc/validate`)
so the agent can call back into the dashboard, and reads `answer.txt` from the mounted workspace.

Two facts that shape the transplant:

- **pi is a one-shot CLI**, not an RPC server: `pi --mode json --tools … --provider … --model … <prompt>`,
  JSON events on stdout, sessions under `~/.pi`. Only the watchdog (`docker exec pkill`,
  `docker/stream_parser.rs` + `docker/watchdog.rs`) and the mounts are docker-specific.
- **the harness owns both ends.** It materialises the exercise (bytes embedded in the binary)
  and collects the trace/result. Only env vars and stdout need to cross the boundary.

The measurement contract to preserve: **a fresh container per exercise** (no Gradle/npm/`/tmp`
state carries between exercises; speed is 95% of the composite score).

---

## Target architecture

```
sandbox image   clean toolchains (today)      |  per-instance image (future, SWE)
agent image     pi + extensions               (351 MB, versioned independently)
app image       agent + llm-benchmark binary  (dashboard + harness source)

Job pod (one per exercise)
  initContainer (agent image)   -> /agent emptyDir   pi + extensions
  initContainer (app image)     -> /agent emptyDir   the llm-benchmark binary
  sandbox container: mounts /agent, PATH+=/agent,
                     runs the harness -> spawns pi here, runs the tests here
  pause sidecar:    keeps the pod Running after the harness exits
  emptyDir /artifacts: result JSON + trace JSONL + trace HTML

app pod
  watches the Job, tails pod logs -> existing message processors -> SSE
  execs `tar -C /artifacts -cf - .` out, writes /data/results/<subdir>, deletes the Job
  cancel = delete Job | timeout = activeDeadlineSeconds
```

Why this shape:

- **The agent must be injectable, never baked.** A derived image (`FROM sandbox` + pi) works for
  one sandbox but does not scale to a future of many per-instance sandbox images.
- **No SSH.** A third-party sandbox image has no sshd and its workspace is its own filesystem
  (e.g. `/testbed` in a conda env). Injection keeps pi *inside* the sandbox — which is also
  today's measured shape, so existing results stay comparable. Routing pi's tools over SSH
  (e.g. `pi-ssh-remote`) would change the measured agent (30 s default remote timeout vs the
  120 s `per_command_timeout`, a 32 KB per-turn budget, focused-range reads) and break
  comparability with the collected results.
- **Job per exercise** preserves fresh-container semantics; a Job per language batch would let
  Gradle/npm/`/tmp` state carry across exercises, which is a product change.

---

## Provisioning and collection, mapped

| Concern | Today | Cluster |
|---|---|---|
| exercise files in | materialised on the host, bind-mounted | materialised by the harness **inside** the sandbox (`/tmp` or the workspace) — no boundary |
| agent CLI in | baked in the runner image | injected from the agent image into `/agent`, `PATH+=/agent` |
| harness in | host binary | injected from the harness image into `/agent` |
| env (`OPENAI_BASE_URL`, mirror URL, AoC validator) | `docker run -e` | env of the sandbox container / harness |
| agent stdout | pipe from `docker run` | pipe from the child process; the harness prints it on stdout for the app to stream |
| `.pi` sessions | bind-mounted `.pi` | read directly from the harness's `~/.pi` inside the sandbox |
| traces | host-side copies + `pi --export` in a container | harness-side copies + `pi --export` inside the sandbox |
| test command | `docker run` (toolchains image) | child process inside the sandbox (same image, same toolchains) |
| result JSON | host-side `ResultPersister` | harness writes `/artifacts/result.json`; the app persists it |
| watchdog | `docker exec pkill` | child-process-group kill (direct mode) |
| cancellation | kill `docker run` | delete the Job (the app also kills the child on SIGTERM) |

---

## The app's role in cluster mode

It stays the same binary and becomes a scheduler + UI:

1. owns the queue and sessions (schedule, status, retry, cancel);
2. computes the run directory (`{agent}-{model}-{langs}`, `-rN`) — it reads the results dir;
3. serialises the model-load gate so pods do not race llama-swap loads;
4. creates one Job per exercise with agent/model/thinking/language/exercise/results-subdir/
   endpoint/AoC validator URL;
5. tails pod logs into the existing message processors → SSE;
6. collects `/artifacts` via `exec`+`tar`, applies `save_result`'s merge rule, writes the RWO
   volume, refreshes the result cache;
7. deletes the Job.

RBAC: ServiceAccount + Role for `jobs` (create/get/list/delete), `pods` (get/list, to learn the
pod name/IP), `pods/exec` (create), `pods/log`.

---

## Storage and results

- `/data` is a **RWO Longhorn** volume: `config.yaml`, `results/`, scoring cache. The app is the
  only writer.
- Results land in the **same root as the Mac** (`/data/results/pi-{model}/…`). The collected
  `benchmark-results` (5.5 GB, 114 `pi-*` dirs + `reference-reference`) is copied in during P2;
  the `-0/-2/-3/-rust` snapshots stay local.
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
| `llm-benchmark` | the binary on the agent image (379 MB); dashboard + harness source | binary source or `Cargo.toml` version |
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

**P1 — CI on forgejo.** `.forgejo/workflows/ci.yml` (docker-verify, fmt, clippy, tests, `--help`
smoke); branch protection on `main`.

**P2 — images, gitops, results.** `Dockerfile.sandbox` / `Dockerfile.agent` / `Dockerfile.app`,
`.forgejo/workflows/docker.yml` (arm64 builds → forgejo registry) and `apps/llm-benchmark/` in
`thecollective-gitops` (namespace, externalsecret, 20 Gi PVC, configmap, rbac for
jobs/pods/log/exec, deployment Recreate 1 replica + RWO `/data`, service, ingress TLS,
imagepolicy/imagerepository/imageupdateautomation on `:main`) are written. Remaining: push the
branch and open the PR (CI has not run yet), push the gitops commit and let Flux reconcile, copy
the 5.5 GB results into the PVC, verify the dashboard slice (it works without docker —
`is_available` is only used by the CLI).

**P3 — runtime.**
1. `Sandbox` trait: `run`, `run_with_callback`, `run_with_env` (the three methods the agents use);
   `DockerSandbox` = today's `DockerClient`, unchanged; `DirectSandbox` = child process, group kill.
2. `--sandbox direct`, single-exercise `run`, artifact emission to `/artifacts`, stdout framing.
3. `benchmark-web/src/services/job_scheduler.rs`: `ExecutionMode::{Local, Cluster}`; Job creation,
   watch, log stream, collection, cancellation; gate serialisation.
4. Job RBAC + executor image wiring; dependency mirror Deployment; AoC validator URL in-cluster;
   endpoint config for `https://llama-swap.schell.io/v1`.
5. Local-mode regression: `cargo test --workspace` plus a real local `docker run`.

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
  running and still writes artifacts.
- **Capacity**: SWE-Lite's ~300 instance images at 1.5–4 GB are ~0.5–1 TB in the forgejo registry
  (mac-mini-desktop has ~1 TB free); full SWE-bench does not fit. Lite barely does.
- **Licensing**: publishable images are pi-only (`INSTALL_CLAUDE=0`); the Claude agent stays local.
- **Trace export**: the app shells out to `pi --export` for historical JSONL; the app image must
  carry pi (MIT).
- **glibc**: the binary is compiled on the k3s job pod (Ubuntu resolute), so it needs glibc >= 2.39.
  The app image uses trixie (2.41) and copies pi out of the agent image (verified: the dashboard pod
  starts). The runner sandbox stays on Bellsoft's bookworm base (2.36), so injecting the harness
  binary into the sandbox in P3 needs a sandbox upgrade (no Bellsoft trixie tag today) or a <= 2.36
  build. The app and the sandbox do not have to share a base.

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
