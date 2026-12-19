# SWE-bench arm64 evaluation images

Reproducible, end-to-end builder for **native arm64** SWE-bench evaluation images.

The llm-benchmark harness runs coding agents against SWE-bench exercises inside
Docker images. The official SWE-bench task images are **amd64-only**, so on an
arm64 host (Apple Silicon, AWS Graviton, the cluster's arm64 nodes) every run
would fall back to qemu emulation — slow and flaky. This directory converts the
official task-repo Dockerfiles to native `linux/arm64`, builds them, and
golden-validates them, producing images named with the SWE-bench harness
convention `sweb.eval.arm64.<instance_id>:<tag>`.

The conversion recipe is a port of the adaptation-log-verified approach from
[`green-hand-shandong/swe-bench-lite-arm64`](https://github.com/green-hand-shandong/swe-bench-lite-arm64),
generalized into a reproducible pipeline pinned to the **official** task repo
(`SWE-bench/swe-bench-tasks`) and building from canonical sources
(repo.anaconda.com / pypi.org / github) rather than mirrors.

## Pipeline

| stage      | what it does |
|------------|--------------|
| `fetch`    | shallow-clone the task repo at the pinned `TASKS_REF` into `work/tasks` |
| `select`   | resolve `--dataset` / `--ids` / `--instances` → `work/instances.txt` |
| `convert`  | rewrite each Dockerfile for arm64 into `work/contexts/<iid>/` |
| `build`    | `docker build` each context → `sweb.eval.arm64.<iid>:<tag>` |
| `validate` | golden check: apply `gold.patch`, run the official `eval.sh` in a container, grade vs `tests.json` |
| `push`     | tag + push each built image to `$REGISTRY` (**explicit — never automatic**) |
| `all`      | `fetch → select → convert → build` (+ `validate`/`push` when flagged) |
| `clean`    | remove the gitignored `work/` dir |

Every stage is also a standalone subcommand, so you can run them individually or
chain them with `all`.

## What `convert.py` changes (the arm64 adaptation)

Applied to each instance's Dockerfile, rewritten from the **original** amd64 text
(never from an already-converted file, so re-runs are idempotent):

1. **Platform flip** — `FROM --platform=linux/amd64 …` → `linux/arm64`.
2. **Miniconda installer** — the official `Miniconda3-…Linux-x86_64.sh` URL →
   `Linux-aarch64.sh` (same version, same `repo.anaconda.com` host).
3. **Conda build-pin relaxation** — 3-part pins (`=name=version=buildstring`)
   become 2-part (`=name=version`) at the line level, so conda can resolve an
   aarch64 build. pip `==` pins are never touched (the regex can't match them).
4. **Freshness-guard removal** — the `TARGET_TIMESTAMP` / `TARGET_EPOCH` /
   `AFTER_TIMESTAMP` / `COMMIT_COUNT … exit 1` blocks that abort a build when the
   checked-out commit is "too new" are stripped; they are incompatible with live
   clones (commits after `base_commit` exist by definition now).
5. **Per-instance documented fixes** — applied from `config/extra-fixes.json`
   (data, not code), e.g. astropy's `markupsafe` / `setuptools` pins. The whole
   task dir is copied into the build context so the eval assets (`gold.patch`,
   `eval.sh`, `tests.json`) sit beside the Dockerfile for golden validation.

`convert.py --strict` turns any warning (missing fix anchor, no platform pin, no
change applied) into an error — useful when adapting an instance for the first
time so silent no-ops don't slip through.

## Requirements

- **docker** with arm64 support. Builds are native on an arm64 host; on amd64 you
  need `qemu`/binfmt (`docker run --privileged --rm tonistiigi/binfmt --install arm64`).
- **git**, **python3** (stdlib only — the Python helpers need no `pip install`).
- Network for the task-repo clone and the builds (anaconda / pypi / github).

## Quick start

```bash
# The three pilot instances, end to end, locally:
./build-images.sh all --ids sympy__sympy-20590 matplotlib__matplotlib-18869 astropy__astropy-6938

# Build + golden-validate the whole SWE-bench Lite set (323 instances today):
./build-images.sh all --dataset lite --validate

# A custom subset from a file (one instance id per line, '#' comments allowed):
./build-images.sh all --instances instances/pilot3.txt --validate

# Push what you built to the cluster registry (explicit; never automatic):
./build-images.sh push --dataset lite --registry registry.schell.io
```

`--dry-run` prints the plan without docker/git side effects. `--force` rebuilds
even if the tag exists and refreshes contexts. `--work-dir`, `--tasks-root`,
`--tag`, `--image-arch`, `--registry`, and `--tasks-ref` override the defaults in
`config/defaults.env` (flags > env > file).

## Reproducibility

- `config/defaults.env` pins **`TASKS_REF`** to the exact task-repo commit this
  pipeline was validated end-to-end against (build + golden-check + push,
  2026-12-17). That pin is the reproducibility anchor.
- Everything the pipeline generates lives under `work/` (gitignored) and is
  regenerated from the pinned ref + the committed converter and fixes file.
- To track a newer task-repo revision: `TASKS_REF=<ref> ./build-images.sh fetch`,
  then re-run `validate` before trusting a larger build.
- Dataset membership is read from the task repo's `tasks/*/task.yaml` `datasets:`
  field — the single source of truth — so there is no HuggingFace download and no
  parquet/pandas dependency. (`select --dataset lite` resolves to **323**
  instances at the pinned ref; the Lite split evolves upstream.)

## Validation (pilot, 2026-12-17)

Three pilot instances spanning the three risk classes the conversion had to
survive, all **RESOLVED** by the golden check (apply `gold.patch`, run the
official `eval.sh`, grade the result against `tests.json`):

| instance | risk class | runner | F2P | P2P |
|----------|-----------|--------|-----|-----|
| `sympy__sympy-20590` | clean converter-only path | sympy `bin/test` | 1/1 | 21/21 |
| `matplotlib__matplotlib-18869` | first-build / shared base, ~6.9 GB image | pytest | 4/4 | 3/3 (1 root-user chmod skip) |
| `astropy__astropy-6938` | gap-fill (absent from the epoch mirror) + documented fix | pytest | 2/2 | 11/11 |

The images were pushed to `registry.schell.io/sweb.eval.arm64.<iid>:latest`, and
the resolved set matches the expected outcomes from the upstream
`swe-bench-lite-arm64` adaptation log.

## Validation (full set, 2026-12-18)

All 323 Lite instances validated in both directions (oracle = gold patch
applied; negative = base commit): `work/validation-verdicts.tsv` is the record
(`iid<TAB>oracle<TAB>negative<TAB>verdict<TAB>utc`). Tally: **319 OK ·
3 OK-ORACLE-ONLY · 1 MISMATCH**.

- `OK-ORACLE-ONLY` (`psf/requests` 863/1963/2674): the official
  `FAIL_TO_PASS` lists no longer discriminate -- every F2P test passes on the
  base commit against a faithful pinned httpbin. Methodology and per-instance
  evidence: `docs/stale-f2p-requests.md`. Oracle direction passes; the
  negative column reads `STALE-F2P`, which is a recorded fact, not a failure.
- `MISMATCH` (`pyvista__pyvista-4315`): the image's VTK build does not export
  `vtkCompositePolyDataMapper2`, so the test import fails in both directions
  and the gold patch cannot resolve. Accepted as a broken oracle. Note this
  does *not* prove the instance unsolvable -- a sufficiently clever agent
  could in principle restore the symbol (e.g. by changing the installed VTK)
  -- so it stays in the set as a discriminating instance whose gold patch is
  not a solution.
- The six-instance rebuild also fixed a real image bug: the Dockerfiles used
  non-editable `pip install .`, leaving an unpatched site-packages copy that
  shadowed the checkout, so the gold patch never reached the code under test
  (both directions UNRESOLVED, independent of httpbin). All six now use
  `pip install -e .`; the fixes live in `config/extra-fixes.json`.
- Registry digests verified against the local validated builds on 2026-12-18
  (skopeo + registry `Docker-Content-Digest`): 7/7 MATCH, all `arm64/linux`.
- The verdict record lives under `work/`, which is gitignored: copy it out
  (or commit a snapshot under `docs/`) if the record must survive a `clean`.

## The psf/requests httpbin dependency

Six instances exercise `requests` against `httpbin.org`. Live httpbin.org has
drifted (and its serving chain causes a TLS artifact on 2674's base), so
validation used a hermetic stand-in:

- **In cluster (preferred):** `registry.schell.io/httpbin:latest` --
  self-hosted `postmanlabs/httpbin` pinned to commit `d6828c35` (build recipe
  and rationale: `../httpbin/README.md`), served under host `httpbin.org`
  (self-signed leaf; the CA is baked into the six images) and under
  `httpbin.schell.io` (public Let's Encrypt cert) for general use.
- **PKI:** the private CA and `httpbin.org` leaf live in `../httpbin/certs/`
  (generator: `../httpbin/gen-certs.sh`); CA rotation requires rebuilding and
  re-pushing the six images.
- Trust bake inside the six images, all four layers proven in-image:
  `REQUESTS_CA_BUNDLE`, the system trust store, `SSL_CERT_FILE` (conda
  OpenSSL's compile-time cafile), and appends to `certifi.where()` /
  `requests.certs.where()` (the bundled cacert wins over `SSL_CERT_FILE`).
- Local hermetic runs: `EXTRA_RUN_ARGS="--add-host httpbin.org:172.17.0.1"`
  (Docker Desktop resolves `host-gateway` to an unroutable IPv6 ULA; use the
  bridge gateway).

## Notes for harness integration

Full handoff for the integrating session (open decisions, binding
invariants, recipes, pitfalls): `docs/harness-integration-handoff.md`.

What works and what doesn't, so the future `httpbin` config block does not
re-derive them:

- The harness must inject `--add-host httpbin.org:<addr>` into exercise
  containers; resolve `<addr>` at startup from the ingress status address --
  **never hardcode**: it has moved (`192.168.213.133` -> `192.168.112.98`).
  Mirror the dependency-mirror probe pattern; a dead stand-in should cost a
  startup message, not a silently wrong run.
- Do not point these six instances at live httpbin.org: fixture drift makes
  the negative direction meaningless (863/1963/2674), and 2674's base-vs-live
  "failure" is a TLS chain artifact, not instance behavior.
- A mocked/self-hosted run is not the same measurement as an unmocked one;
  keep that caveat in any published numbers (`../httpbin/README.md`).
- `OK-ORACLE-ONLY` rows: the negative column is `STALE-F2P` by design --
  downstream graders must not read it as a discrimination failure.
- matplotlib cross-arch rasterization noise is handled by per-arch P2P
  removals in `config/p2p-overrides.json` (grade.py itself stays strict);
  pyvista remains the only MISMATCH.
- Re-validation: `./validate-batches.sh` skips rows with a final verdict;
  `EXTRA_RUN_ARGS` word-splits into `docker run`; positional IIDs drive
  `work/instances.run.txt` for grading -- a stale `work/instances.txt` once
  produced spurious UNKNOWN verdicts.

## Tooling: solve-missing.py

Derives aarch64-missing conda package removals by trial-solving each
instance's `environment.yml` in a throwaway container, and records them as
`{old, new, why}` entries in `config/extra-fixes.json` (data, not code, so
they survive context regeneration). Adapted from green-hand's
`fix-env-missing.py` with two deliberate differences, documented in the module
docstring: fixes are emitted as extra-fixes entries instead of edited
Dockerfiles, and the solver runs against the official channels this pipeline
builds with, not a mirror.

```bash
python3 solve-missing.py --tasks-root work/tasks/tasks \
    --fixes config/extra-fixes.json [--dry-run] IID [IID ...]
```

## Layout

```
swe-bench-images/
  build-images.sh        # the orchestrator (all stages + subcommands)
  select-instances.py    # dataset/ids/instances -> instance-id list (stdlib yaml-ish parse)
  convert.py             # amd64 Dockerfile -> arm64 (the ported recipe)
  solve-missing.py       # derive aarch64-missing conda removals -> extra-fixes.json
  grade.py               # grade golden-check eval logs vs tests.json -> RESOLVED/UNRESOLVED
  validate-images.sh     # per-instance oracle/negative validation driver
  validate-batches.sh    # batch driver; skips rows with a final verdict
  docs/                  # findings, incl. the stale-F2P record
  config/
    defaults.env         # pinned TASKS_REF, image naming, registry, timeouts
    extra-fixes.json     # per-instance documented adaptations (data, not code)
    p2p-overrides.json   # per-arch P2P removals (cross-arch rasterization noise)
  instances/
    pilot3.txt           # the validated pilot set
  .gitignore             # ignores work/ and __pycache__/
  work/                  # (gitignored) task clone, contexts, logs, manifest
```

## Notes

- Builds run **sequentially** — one at a time keeps per-image logs
  (`work/logs/build-<iid>.log`) and failure attribution clean. For large sets,
  split with `--instances` files and run the stages in parallel yourself if you
  need throughput.
- `push` is **never automatic**, matching `./build.sh docker-push` discipline:
  you must invoke `push` (or `all --push`) explicitly, and the registry is a
  flag/env choice, not a side effect of building.
- A run writes `work/manifest.jsonl` (one JSON line per build/validate/push
  event: iid, tag, rc, elapsed, size, tasks_commit, timestamp) as a machine-
  readable record of what was produced.
