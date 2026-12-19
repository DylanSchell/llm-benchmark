# Handoff: integrating the SWE-bench Lite arm64 set into the llm-benchmark harness

Written 2026-12-18 at the close of the image-conversion and validation campaign.
Audience: a fresh session implementing the harness side. Everything below was
verified on the date given; re-verify anything time-sensitive.

## 1. What exists today

**Harness side (this repo):** no SWE-bench code at all — verified by grep over
`crates/`, `benchmark-*/src`, `src/` for `sweb|swe-bench|swebench`: zero hits.
Today the harness has two exercise families (`Category::Polyglot`,
`Category::Aoc2015` in `crates/benchmark-types/src/category.rs`), three agent
adapters (`pi`, `claude`, `reference` in `crates/benchmark-core/src/agent/`),
and the embedded exercise bundle (`exercises.manifest.yaml` + the committed
`exercises.lock.yaml` at repo root, Exercism/AoC families). The integration is
greenfield on the harness side; the dataset side is finished.

**Dataset side (`swe-bench-images/`):** the conversion pipeline (fetch →
select → convert → build → validate → push), pinned to
`TASKS_REF=3d07b464b7b311a0cbfb5ed5b2d8a3b96f84a33d` of
`SWE-bench/swe-bench-tasks` (`config/defaults.env`; the pin is the
reproducibility anchor — task content is *not* vendored, by decision). 323 Lite
images live in `registry.schell.io` as `sweb.eval.arm64.<iid>:latest` (the bare
name is the harness `ImageSpec` convention). Validation record: **319 OK ·
3 OK-ORACLE-ONLY · 1 MISMATCH**, in `work/validation-verdicts.tsv`
(**gitignored** — snapshot it before any `clean`; columns
`iid<TAB>oracle<TAB>negative<TAB>verdict<TAB>utc`, `OK-ORACLE-ONLY`/`STALE-F2P`
are final verdicts, not failures). Rationale docs: `docs/stale-f2p-requests.md`
(the three oracle-only instances and the pyvista broken oracle, incl. that a
clever agent could in principle resolve pyvista by environment changes, so it
stays in the set as a discriminating instance whose gold patch is not a
solution).

**httpbin dependency:** six instances (`psf/requests` 863/1963/2148/2317/2674/
3362) exercise `requests` against `httpbin.org`. Live httpbin.org has drifted:
863/1963/2674's official F2P lists no longer discriminate (all pass on base
against a faithful server), and 2674's base-vs-live "failure" is a TLS chain
artifact. **Agent runs of these six must use the pinned stand-in, not live
httpbin.org** — against live httpbin, 863/1963's F2P already pass at base, so
an agent would score them without doing anything (false positives), and 2674's
artifact makes its base state environment-dependent. The stand-in:
`registry.schell.io/httpbin:latest` (self-hosted `postmanlabs/httpbin` pinned
to commit `d6828c35`, see `../../httpbin/README.md`), served in-cluster under
host `httpbin.org` (self-signed leaf; CA baked into the six images) and
`httpbin.schell.io` (public LE cert) for general use. (The stdlib mock that
preceded it was deleted 2026-12-19; the PKI now lives in `../../httpbin/certs/`.)
The six images carry a four-layer trust bake
(`REQUESTS_CA_BUNDLE`, system store, `SSL_CERT_FILE`, appends to
`certifi.where()`/`requests.certs.where()`); any rebuild must preserve it (the
`extra-fixes.json` entries document it; the CA cert is committed at
`../../httpbin/certs/mock-ca.pem`).

**Deployed state:** gitops `thecollective-gitops` `apps/llm-benchmark/` carries
the httpbin Deployment/Service/Ingresses/ImageRepository/ImagePolicy (mock
workloads pruned); pod Running, 0 restarts; both ingresses serve; LE cert
Ready. Repo state: branch `feature/swe-bench-arm64-images` @ `8869620` pushed
to `origin` (Forgejo) and `github`; dataset work never touched `main`.
**Harness work should branch from `main`**, not from the dataset branch.

## 2. Open decisions for the integrating session

1. **Category.** A new `Category` variant (e.g. `Sweb`) threaded through
   `AgentResult`, sessions, queue items and results namespacing
   (`results/{agent}-{model}/{category}/`). Invariant: categories never
   pollute each other; forms, scheduling and the dashboard are category-aware.
2. **Eval contract.** Per-instance assets inside the image/task dir:
   `gold.patch`, `eval.sh`, `tests.json`, converted `Dockerfile`. The harness
   must run `eval.sh` in the container and grade against `tests.json`.
   `swe-bench-images/grade.py` is the reference parser (RESOLVED/UNRESOLVED,
   django/unittest handling, ANSI stripping, id guards); prefer porting its
   logic into Rust and sharing types via `benchmark-types` over shelling out
   (repo rule: never shell out to sibling binaries). Result-schema
   invariants apply: new fields `Option<T>` + `#[serde(default)]`, historical
   name aliases preserved, legacy timestamp/number formats still deserialize;
   verify against real result files, not just fixtures.
3. **Stale-F2P semantics in agent grading.** Oracle-only rows mean the
   *validation* negative direction is meaningless; they do NOT mean the agent
   grading is broken — but only if the run uses the pinned stand-in (see §1).
   Decide what the UI/record shows for the three instances (suggest: normal
   grading, with a footnote sourced from `docs/stale-f2p-requests.md`).
4. **pyvista__pyvista-4315.** Include (expect UNRESOLVED; a clever agent might
   resolve it by changing the installed VTK) or exclude (changes the
   denominator). Suggest: include, documented as known-broken-oracle.
5. **Scoring policy.** AoC and reference-agent results are excluded from
   `/compare` and `/scoring` today. Decide the Sweb family's treatment (suggest:
   exclude initially; correctness-gate semantics still apply if included).
   Any formula/scope change: sync `scoring.tera` legend, `docs/API.md`,
   `docs/ARCHITECTURE.md`, CHANGELOG, and call out score non-comparability.
6. **httpbin config scope.** Global flag vs category-scoped vs instance-list.
   Suggest category-scoped (only `Sweb`), default off, resolved
   flag → env → `config.yaml` → default in `benchmark-web/src/config.rs::
   AppConfig`; sync `config.example.yaml` + `docs/DEVELOPER.md` + CHANGELOG.
7. **Membership.** Keep deriving the 323 from `TASKS_REF` via
   `select-instances.py` (deterministic at the pin), or commit a resolved
   `instances/lite-323.txt` for auditability. Either is fine; document the
   choice.

## 3. Invariants the implementation must not break

From `../../AGENTS.md` (read it first, it governs), the ones that bind here:

- **Docker layer:** the `--add-host httpbin.org:<addr>` injection and its
  startup probe belong at the docker-run arg construction site in
  `crates/benchmark-core/src/docker/client.rs`, mirroring the
  dependency-mirror pattern ("one variable and two mounts"). Resolve `<addr>`
  **at runtime from the ingress status address — never hardcode**: it has
  already moved once (`192.168.213.133` → `192.168.112.98`). Probe like the
  localhost `/v1/models` probe; a dead stand-in must cost a startup message,
  not a silently wrong run. Image pulls keep their own `docker.pull_timeout`
  budget that the liveness monitor must not abort.
- **Cancellation must be prompt** (`CancellationToken` through long Docker
  commands); **prompts never reach logs**; a poisoned lock must not take the
  process down (`recover_poisoned`); `anyhow` at binaries, typed `thiserror`
  in libraries; batch failures name each item with path + reason.
- **Verify before done:** after web/CLI changes rebuild and confirm the binary
  timestamp moved and a NEW process serves (stale-server was the repeated root
  cause in this repo's history); reproduce with the user's exact URL/steps;
  never claim a field is unused without grepping every access.
- **Hands-off:** the user owns the web server and live runs. Never start/stop/
  restart the server or containers unprompted; debug read-only (SSE stream,
  queue/results APIs, trace files, `docker inspect`).
- **Approval gates:** git pushes and image pushes are explicit, each time;
  state destination, refs and coverage before pushing. "Push" means both
  remotes unless the user names one (the user has since questioned the GitHub
  remote's utility; ask, don't assume).
- **Commands:** no bare `grep` from the repo root (use `rg`); bound long
  commands with `timeout`; `cargo build/test --workspace` (a bare `cargo
  build` silently builds only the launcher via `default-members`).

## 4. Cluster / registry facts

- `registry.schell.io` is the source of truth for images, not
  `work/manifest.jsonl`. Image naming: `registry.schell.io/sweb.eval.arm64.
  <iid>:latest`; in-harness `ImageSpec` uses the bare `sweb.eval.arm64.<iid>:latest`.
- Digest verification recipe: registry `Docker-Content-Digest` header
  (`curl -sI -H 'Accept: application/vnd.oci.image.index.v1+json,
  application/vnd.docker.distribution.manifest.list.v2+json,
  application/vnd.docker.distribution.manifest.v2+json' …/v2/<repo>/manifests/latest`)
  vs `docker inspect .RepoDigests`; `skopeo inspect` needs
  `--override-os linux --override-arch arm64` on an arm64 host (it otherwise
  selects a darwin manifest). Last full check 2026-12-18: 7/7 MATCH arm64.
- Ingress: namespace `llm-benchmark`, nginx class; hosts `httpbin.org`
  (self-signed leaf, Secret `mock-httpbin-tls`, no cert-manager annotation —
  ACME must never attempt that domain) and `httpbin.schell.io` (LE via
  `cert-manager.io/cluster-issuer: cloudflare` on its own ingress object).
  Flux deploys from `thecollective-gitops` `apps/llm-benchmark/`; automation
  commits land often there — rebase before pushing.
- Two gotchas when touching manifests: `kustomize build` fails if
  `kustomization.yaml` lists a deleted file, and the nginx admission webhook
  denies a new ingress whose host+path duplicates an existing one — a swap of
  ingress owners needs a two-step landing (prune old first, add new second).

## 5. Reproduction and validation recipes

```bash
# Full-set rebuild + validation (gitignored work/ regenerated from the pin):
cd swe-bench-images && ./build-images.sh all --dataset lite --validate
# Hermetic re-validation of the six requests instances (local stand-in):
EXTRA_RUN_ARGS="--add-host httpbin.org:172.17.0.1" ./validate-images.sh ...   # see script header
./validate-batches.sh        # skips rows that already have a final verdict
```

Docker Desktop resolves `host-gateway` to an unroutable IPv6 ULA — use the
bridge gateway `172.17.0.1` for local `--add-host`. In-cluster the harness
injects the ingress status address instead. `EXTRA_RUN_ARGS` word-splits into
`docker run`; positional instance ids drive `work/instances.run.txt` for
grading (a stale `work/instances.txt` once produced spurious UNKNOWN verdicts).
Gate before done: `./build.sh lint`, `cargo test --workspace --lib --bins
--tests --locked`, `cargo build --release --workspace --locked`.

## 6. Suggested first steps

1. Read `../../AGENTS.md`, this directory's `../README.md` (esp. "Notes for
   harness integration" and "Validation (full set)"), `docs/stale-f2p-
   requests.md`, `../../httpbin/README.md`.
2. Write the spec first (the `spec-driven-development` skill): category
   variant, eval contract, config block, scoring treatment, stale-F2P display
   semantics — then plan (`planning-and-task-breakdown`) and implement
   incrementally with TDD on a feature branch off `main`.
3. Keep the fidelity caveat in any published numbers: a stand-in-httpbin run
   is not the same measurement as an unmocked one.

## 7. Pitfalls actually hit during this campaign

- Non-editable `pip install .` in a task Dockerfile leaves an unpatched
  site-packages copy shadowing the checkout (the requests bug); prefer/require
  `pip install -e .` and treat both-directions-UNRESOLVED with identical
  digests as the signature of shadowing or a broken env, not flaky tests.
- Substring collisions when applying fixes ('ca-certificates' contains
  'certifi'); match fix anchors against SOURCE-form text (pins are relaxed
  after fixes apply).
- Nested heredocs break inline `python - <<'PY'`; write updater scripts to
  `/tmp/*.py` instead.
- `skopeo inspect` without OS overrides selects host-OS manifests on mac.
- Image-update automation (`$imagepolicy` markers) rewrites manifests in
  gitops between your fetch and push; rebase, and expect modify/delete
  conflicts on files you delete.