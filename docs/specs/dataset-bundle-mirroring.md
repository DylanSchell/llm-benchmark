# Dataset bundle mirroring: stop sourcing third-party data on every build

Status: **implemented** — merged via PR #31, 2026-12-23. Supersedes the performance framing of the
first draft of this document; the objective is egress, not latency. The licensing position (§8) is
recorded in `docs/adr/0003-mirror-dataset-bundles.md`.

## 1. Objective

**The goal is not build speed. It is not making third-party HTTP requests to GitHub and
Hugging Face on every build.**

Build time is a secondary effect. A design that removes latency but still fetches is not solving
the problem; a design that removes the fetches is, even if it costs some compile time.

This is not a hypothetical. The repository already carries the evidence, written about the
*tool* downloads rather than the datasets — `.forgejo/workflows/ci.yml:133-137`:

> The release-asset CDN intermittently 404s for minutes at a time (a ~10 min window was observed
> during the trial); fall back to api.github.com when the direct fetch fails. The API is
> rate-limited per source IP, **which may be a shared egress** — a 403 here means wait out the
> window and re-run.

The Forgejo CI runs on a home-network k3s runner (`.forgejo/workflows/ci.yml:3-4`), so its egress
is a residential IP. It also caches only `.sccache-cache` (`ci.yml:203-227`) — `target/` starts
empty every run, so the dataset fetches below run cold on **every push and every PR**.

## 2. Egress inventory

Per cold build, third-party requests attributable to dataset sourcing:

| Source | Requests | Bytes | Host |
|---|---|---|---|
| Hugging Face — MMLU-Pro test + validation | 2 | 4,187,042 | `huggingface.co` |
| Hugging Face — AIME train | 1 | 4,755,884 | `huggingface.co` |
| GPQA archive | 1 | 2,348,038 | `raw.githubusercontent.com` |
| Exercism tracks (sparse, blobless, depth-1) | 6 | — | `github.com` |
| SWE-bench task repo | 1 | — | `github.com` |
| **Total** | **11** | **~11.3 MB** | 3 hosts |

Byte figures are the values pinned in `qa.lock.yaml:106,150,163,17`. The git fetch volumes are not
recorded anywhere; with `--filter=blob:none --depth 1` they are small per repo but there are seven
of them.

Ranked by rate-limit exposure:

1. **Hugging Face** — unauthenticated downloads, per-IP limits, and tightening over time. Three
   GETs and ~8.9 MB from a residential IP, every run.
2. **GitHub git fetches** — not the REST API limit, but secondary/abuse detection, and the operator
   has already hit GitHub rate limiting from this exact CI (§1).
3. **raw.githubusercontent.com** — Fastly-fronted, one fetch.

## 3. Design

Collection and consumption split. Today they are the same act, performed inside `build.rs`.

```
  collect (rare, deliberate)              build (frequent)
  ─────────────────────────────           ──────────────────────────────
  upstream ──fetch──▶ convert ──▶ bundle ──publish──▶ Forgejo
                                                        │
                                          download ◀────┘  (LAN, no egress)
                                              │
                                          verify ──▶ unpack ──▶ rust-embed
```

Three properties follow, and they are the whole design:

- **The artifact is the staged bundle**, not the upstream bytes. A build that unpacks an artifact
  performs no sourcing at all — no git, no parquet, no decryption, no conversion.
- **The build reads the mirror first and falls back to upstream** on a miss, so a mirror outage or
  an un-migrated pin degrades to today's behaviour rather than breaking the build.
- **Collection stays in this repository.** No separate repositories are needed to get a mirror;
  only the *bytes* move.

### 3.1 Where the artifacts live

Forgejo hosts two candidate stores; both are already available on a standard instance:

- **Generic package registry** — `PUT/GET /api/packages/<owner>/generic/<name>/<version>/<file>`.
  Scriptable, no tag ceremony, and a natural fit for a version-addressed blob. **Preferred.**

  **Verified working on this instance 2026-12-23** (Forgejo 17.0.2 on mac-mini-desktop): a real
  upload returned `201`, the download returned `200` with the bytes intact, and `DELETE` returned
  `204`. It is enabled by default — there is no `[packages]` section in `app.ini` and none is
  needed; the store has held data since the 2026-04-18 install (250 shard directories).

  Probe it with the registry endpoints themselves, not with a v1 API route. **The upload must be
  `PUT` with `multipart/form-data`** — this is the part an earlier draft of this section got wrong:

  ```bash
  # 201 = enabled. The `generic` segment comes AFTER the owner; omitting it 404s.
  # -F (multipart) is required; the raw-body forms below all fail.
  curl -X PUT -F "file=@f" \
       https://forgejo.schell.io/api/packages/<owner>/generic/<probe>/0.0.1/f   # 201
  curl https://forgejo.schell.io/api/packages/<owner>/generic/<probe>/0.0.1/f   # 200
  curl -X DELETE \
       https://forgejo.schell.io/api/packages/<owner>/generic/<probe>/0.0.1     # 204
  ```

  Measured 2026-12-23 against the live instance:

  | Attempt | Result |
  |---|---|
  | `PUT` + `--data-binary` (raw body) | **500** `request Content-Type isn't multipart/form-data` |
  | `PUT` + `-F "file=@…"` (multipart) | **201** |
  | `POST` + `-F` | **405** |
  | `DELETE` at the *version* segment | **204** |
  | `DELETE` at the *package* segment | **404** — no package-level delete |

  Two consequences for `publish`: it must send multipart, and it must delete version-by-version —
  there is no way to remove a whole package in one call, so a publish that creates N versions needs
  N deletes to clean up. The `500` on a raw body is a Forgejo wart (it should be `4xx`), not
  something to design around.

  **The version segment is not semver-validated.** All of `0.0.1`, `a1b2c3d`, a full 40-char sha,
  `1.2.3+abc1234` and `2026.12.23` were accepted with `201`, so the input-fingerprint version §3.2
  wants is viable as-is. Note `+` must be percent-encoded (`%2B`) in the URL path or it is read as
  a space separator.

  An earlier draft of this section suggested confirming with `GET /api/v1/packages`. **That route
  does not exist** and returns a bare `404 page not found`, indistinguishable from a genuinely
  disabled feature — which is how this was briefly misread as "the registry is off". The package
  registry and the OCI container registry (`/v2/`, `service=container_registry`) are separate
  subsystems, so a working container push says nothing either way.

  **There is no package-listing API on this instance either.** `/api/packages/<owner>/<type>`
  returns the same bare `404 page not found` for `generic` as for a deliberately bogus type name,
  so it cannot be used to enumerate or audit what the mirror holds — only the file-level routes can
  confirm a specific artifact. `/api/packages/<owner>/nuget` answers `200`, but that is an Atom
  *service document*, not a package list, and proves nothing about the others. Treat "cannot list"
  as a property of this instance, not as evidence the store is empty.
- **Release assets** — `POST /api/v1/repos/<owner>/<repo>/releases`, then asset upload. More
  familiar and human-visible; the repository's own CI already implements this download-verify
  pattern against the GitHub release API at `.forgejo/workflows/ci.yml:133-150`, so the shape is
  known-good here.

Either way the guarantee is the same and comes from the same place: **the sha256 in the committed
lock**, not the mutability of the store. This mirrors the existing `docker/pins.env` discipline —
a version tag plus a hash, where the hash is the thing that is actually trusted.

### 3.2 Versioning

Each family publishes under a version derived from its collection inputs — the pinned upstream refs,
the selection lists, the converter version. Same inputs ⇒ same version ⇒ same bytes. This makes a
re-publish a no-op and makes "the artifact moved under us" detectable by the hash check.

The version is *not* computed by the build. The build reads it from a committed lock (§3.5); only
`collect` derives it, and updating the lock is a reviewed act, exactly like re-pinning
`docker/pins.env`.

### 3.3 What leaves `build.rs`

This is the largest part of the change, and it applies uniformly to all three families:

| Family | Today, in `build.rs` | After |
|---|---|---|
| Exercism | git sparse fetch ×6, prune by glob rules, stage 2 048 files, generate lock | download, verify sha256, unpack |
| SWE-bench | git fetch ×1, select 323×4 files, stage, generate lock | download, verify, unpack |
| QA | 4 downloads, ZipCrypto decrypt, 3 parquet decodes, convert, verify | download, verify, unpack |

**The tarball is the embed tree, verbatim.** Not the upstream bytes, not an intermediate form —
the exact directory `rust-embed` is pointed at. Consumption is therefore three operations with no
transformation between them:

```
download  →  sha256 + byte count against datasets.lock.yaml  →  untar into the embed folder
```

The `rust-embed` folders keep pointing at the same paths
(`crates/benchmark-exercises/src/lib.rs:24`, `crates/benchmark-sweb/src/lib.rs:20`,
`crates/benchmark-qa/src/gpqa.rs:39`); only the thing that fills them changes. The runtime crates
are otherwise untouched.

The consequence for dependencies is the point of the whole split: the build script only needs to
hash and unpack. No git, no `zip`, no `parquet`, no `arrow`, no `csv`, no decryption — those exist
exclusively in the collect flow (§4), which is the only place that talks to the internet.

### 3.4 What is in each artifact

Verified against the staging code, not assumed. The QA bundle in particular holds **no parquet and
no encrypted archive** — `repin.rs:150-220` fetches and verifies the parquets into `cache_dir`,
decodes them, and writes only the JSONL into `bundle_dir`. The `validation_parquet` pin at
`qa.lock.yaml:158-160` is an *upstream* pin recorded under `staged` (its byte count pushed into
`counts.validation_parquet_bytes` at `:163` because `StagedFile` has no bytes field); once
conversion leaves the build it is purely a collect-time concern, and a candidate for
reclassification (§10.6).

| Family | Artifact contents | Embed folder |
|---|---|---|
| Exercism | 2 048 files, `<language>/exercises/practice/<exercise>/…`, with file modes | `target/exercises-bundle` |
| SWE-bench | 1 292 files (323 instances × `problem_statement.md`, `eval.sh`, `tests.json`, `gold.patch`) | `target/sweb-bundle` |
| QA | 4 JSONL files: `gpqa/gpqa.jsonl`, `mmlupro/mmlupro-test.jsonl`, `mmlupro/mmlupro-validation.jsonl`, `aime/aime.jsonl` | `target/qa-bundle` |

**Artifact format.** Each artifact is a zstd-compressed tar — `*.tar.zst`, at a fixed compression
level (§10.4, resolved). Sorted entries, zeroed mtime/uid/gid and the fixed level together keep
same-inputs ⇒ same-bytes (§3.2). The `zstd` crate keeps `build.rs` free of host tooling: unpacking
is a library call, not a `tar`/`zstd` shell-out (§3.3).

Sizes are unmeasured — staged byte counts are recorded nowhere, only sha256 and record counts. The
QA tree is small by construction (198 + 12 032 + 70 + 1 020 records, mostly text); Exercism and
SWE-bench dominate by file count, and SWE-bench by bytes, since `gold.patch` is uncapped. Measuring
this belongs in §9 step 2, because tarball size is what the mirror serves.

**File modes.** Exercism currently carries them in a sidecar
(`crates/benchmark-exercises/build.rs:63-66`, from `write_mode_manifest`) because `rust-embed`
embeds contents only. The tar format carries modes natively, so the modes belong *in* the artifact
and the sidecar should be deleted rather than regenerated — confirm against `write_mode_manifest`
before committing to that (§10.3).

### 3.5 The transport lock

A new committed `datasets.lock.yaml`, distinct from the existing family locks:

```yaml
version: 1
mirror:
  base_url: https://forgejo.schell.io/api/packages/dylan/generic
bundles:
  exercism:
    package: llm-benchmark-corpus-exercism
    version: <inputs-fingerprint>
    artifact: exercises-bundle.tar.zst
    sha256: …
    bytes: …
    content_lock: exercises.lock.yaml
  swebench: { … }
  qa:       { … }
```

Separate from the family locks on purpose:

- `exercises.lock.yaml` / `swe-bench.lock.yaml` hold a per-file sha256 for every bundled file, and
  `qa.lock.yaml` holds the two hash layers, counts, group inventories and the license/attribution
  blocks. Those are **content** records and are load-bearing — "results are the product" means a
  stored score is only comparable against a known question set.
- `datasets.lock.yaml` is a **transport** record: where to get the bytes and how to prove they
  arrived intact.

Merging transport into `qa.lock.yaml` would force a version-gate bump on a schema whose
"never hand-edit hashes" rule and whose build-time reader would not otherwise look at the fields.
Keeping them apart means the content locks keep their existing meaning and their existing guards.

**Content verification still happens.** After unpack, the family's own lock is verified against the
tree — per-file sha256 for Exercism/SWE-bench, the layer-2 staged pins for QA
(`benchmark-qa-build/src/verify.rs`). This is cheap (a digest pass, no network) and it is the check
that ties the artifact to the question set the results were scored against. Note that for QA this
*strengthens* ADR-0002's position: the build verifies the layer-2 staged hashes without ever seeing
upstream, so "the lock is never rewritten by a build" becomes structurally true rather than
disciplined.

### 3.6 Fallback policy

Per the operator decision: **mirror first, upstream on a miss.**

- A miss (404, network error, auth failure) logs loudly and fetches upstream exactly as today,
  running the full collection path.
- The fallback is the *same* code and the *same* verification, so it is not a second
  implementation — the duplicate-sourcing hazard `AGENTS.md` warns about does not apply.
- `LLM_BENCHMARK_DATASETS_NO_FALLBACK=1` forbids upstream access for a run that must not egress.
  This replaces the three existing `LLM_BENCHMARK_{EXERCISES,SWEB,QA}_OFFLINE` variables on the
  build side; those move to the collect tool, where network access actually happens.

### 3.7 Credentials

Reading a private package requires a token, and `download.rs` has an explicit no-leak design
(`download.rs:1-15`: content-free errors, URL sanitising that strips userinfo). That design must
survive the mirror:

- The token must **not** appear in `argv` — it would be visible in `ps` to every process on the
  machine. Pass it to `curl` via `--config` on stdin rather than `-H`.
- It must not appear in error messages; the existing `sanitize_url` path already strips userinfo,
  and the mirror URL should carry no credentials in the first place.
- Use the credentials already documented for this repository — the "Local credentials" section of
  `AGENTS.md` and `~/.pi/agent/credentials/forgejo.md`, via the `forgejo-token.sh` helper. Do not
  invent a second secret.

In Forgejo Actions the token comes from a repository secret; locally it comes from the helper.

## 4. Collection tooling

**Conversion lives here and only here.** The collect flow is the sole owner of everything that talks
to the internet and everything that transforms: git fetches, downloads, decryption, parquet decode,
GPQA's seeded shuffle, AIME's exclusion list, and the JSONL emission. `build.rs` never converts, and
the artifact it consumes is already in embed-ready form (§3.3).

Recommendation: **`tools/dataset-collect/`** as its own small cargo project, excluded from the root
workspace (`exclude = ["tools"]` in the root `[workspace]`).

This matters beyond tidiness. `benchmark-qa-build` carries `parquet`, `arrow-array`, `zip` and
`csv`, and `Cargo.toml:127` flags the arrow stack's cost as "the CP3 measurement item" — still an
unchecked box at `docs/specs/qa-benchmarks-plan.md:341`. As long as those crates are
`[build-dependencies]` of the runtime crates, `cargo build --workspace` compiles them on every
build. Excluding the collect project from the workspace removes that cost from the app build
entirely, while keeping everything in one repository.

Contents:

- The three converters, moved verbatim from `benchmark-{exercises,sweb,qa}-build`. They are
  MIT-licensed code; the data is not.
- `collect` — fetch, convert, verify every pin, stage, tar, and print the
  `datasets.lock.yaml` update for the operator to review and commit.
- `publish` — upload the tarball to the mirror. Separate from `collect` so that collecting is
  safe to run anywhere and publishing is an explicit, auditable act (the repository's standing rule
  that externally visible actions require explicit approval).
- `verify` — re-derive and diff against the committed locks. Run by hand; no CI job runs it (§5).

The hermetic tests move with the converters. Two need special attention:
`crates/benchmark-qa/tests/rng_equivalence.rs` (which machine-checks the frozen SplitMix64 copy
against the runtime crate's) and `crates/benchmark-qa/tests/mmlupro_pin_facts.rs` (which reads
`target/qa-bundle` and `target/qa-cache` directly at `:173` and `:251`). Both are about the
relationship between the converter and the runtime, so they should stay reachable from the runtime
crate's test suite rather than being stranded in `tools/`.

## 5. CI

Two operations get called "the bundle path" and conflating them produced a wrong decision record
here, so they are named separately first:

- **`collect`** — `tools/dataset-collect`. Fetches from the *upstream* sources (raw.githubusercontent.com,
  Hugging Face, the Exercism and SWE-bench git repos), decrypts, decodes parquet, converts, verifies
  and writes the `.tar.zst`. It is the only thing that touches third-party hosts *and* transforms
  data. **No CI job runs it.**
- **consuming the mirror** — `build.rs` downloads an *already-built* `.tar.zst` from the Forgejo
  package registry and unpacks it (§3.6, migration step 5). No upstream, no conversion.
  **CI does this.** It is the point of the whole design.

**Decision (operator, 2026-12-23): CI never runs `collect`, and CI does consume the mirror.**

`collect` stays out of CI because it *mutates* — it re-derives caches and its whole purpose is to
produce the artefacts a human then reviews and commits. Keeping it out costs nothing here, because
consuming the mirror already removes CI's third-party egress: the Forgejo runner pulls ~3.5 MB from
the LAN registry instead of ~11.3 MB from GitHub/HF (§2), over the residential IP this design
exists to protect.

> **Correction, same day.** This section first recorded the opposite — that CI would not exercise
> the bundle path *either*. That was written from a question that conflated the two operations
> above, and acting on it would have left CI fetching all ~11.3 MB from GitHub/HF on every push and
> PR, so the mirror would have helped only local builds and the objective would have been unmet
> exactly where the egress problem lives. The corrected decision is the one above.

What that leaves covered:

- **Exercised by CI**: the mirror path — download the published archive, unpack, verify against the
  committed content lock. That is `benchmark_bundle::unpack` and the bundle-first branches of all
  three `build.rs`, i.e. the new code, on every build.
- **Exercised by CI only until the families are published**: the fallback. Until step 5 publishes all
  three — or for any family the registry does not have — `build.rs` still fetches upstream and
  converts, so both branches run during the transition.
- **Not exercised by CI**: `collect` and `verify`. Both are operator commands by decision.
- **The consequence to watch**: CI now consumes published artefacts, and nothing in CI checks that
  they still match *upstream*. The bundle and its content lock stay mutually consistent when both
  are stale, so CI passes on stale provenance. Step 6's scheduled `collect --verify` was the only
  mechanism that would notice and it is cancelled below; drift is now found only when a human runs
  `dataset-collect verify`. That is the accepted cost, recorded rather than smoothed over.

### 5.1 Forgejo (`.forgejo/workflows/ci.yml`)

- **No collect job.** An earlier draft proposed a scheduled "Collect job" running
  `collect --verify` on a calendar and on `workflow_dispatch`; migration step 6 proposed adding it.
  **The operator cancelled both (2026-12-23).** `collect` and `verify` are operator-run commands
  and nothing else.
- **Build job** — `build.rs` hits the mirror (§3.6) and falls back to upstream on a miss. **This is
  the job that gains the egress reduction**, and the only place the ~11.3 MB → ~3.5 MB change is
  realised. Add a cache step for `target/` so a repeated run does not re-download from the LAN
  mirror either; cheap, and it composes with the existing sccache step.

### 5.2 GitHub (`.github/workflows/build.yml`)

Per the operator decision: **stop building on every PR; build on pushes to `main` and tags.**

- **Drop the `pull_request` trigger entirely.** An earlier draft of this section proposed a
  job-level `if:` on `build` while keeping `docker-inputs` and `lint` on PRs, on the grounds that
  they were "cheap and source-only". That reasoning does not hold: every job compiles the
  workspace, and compiling runs the dataset build scripts. `./build.sh lint` alone stages all four
  families — verified by its own output (`bundled 225 exercises / 2048 files`, `bundled 323
  SWE-bench instances`, `staged aime/gpqa/mmlupro`). On GitHub, which cannot reach the LAN mirror,
  keeping `lint` on PRs would pay the full external fetch on every PR — the exact egress this
  design exists to remove.
- **PR coverage is not lost**: `.forgejo/workflows/ci.yml` triggers on `pull_request` and is the
  forge that actually hosts the repository (`docs/DEVELOPER.md:654`).
- `workflow_dispatch` is kept as a manual escape hatch; nothing in the workflow branches on
  `github.event_name`, so removing the trigger needed no other change. The `release` job is
  already gated on `startsWith(github.ref, 'refs/tags/v')`.
- GitHub keeps sourcing from upstream directly. It cannot reach the LAN mirror, and it does not
  need to: GitHub-hosted runners fetching from GitHub are that platform's own traffic, and the
  residual Hugging Face exposure is three GETs on a push to `main` or a tag rather than on every
  PR. This preserves the public release tarballs, `SHA256SUMS`, the multi-platform verification and
  the public CI signal.

Two latent defects in the GitHub workflow, found while establishing the above, should be fixed
independently of this design:

1. The rust-cache key is `exercises-${{ hashFiles('exercises.manifest.yaml','exercises.lock.yaml') }}`
   (`build.yml:58`, `:127-129`), omitting `qa.lock.yaml`, `swe-bench.manifest.yaml` and
   `swe-bench-instances.txt`. *(Reasoned from the key and `verify.rs`; not observed.)*
2. `swe-bench.lock.yaml` has no drift guard, unlike `exercises.lock.yaml` (`build.yml:169-172`).

Only (2) is worth acting on. (1) was reported as causing a false drift report out of a stale
`target/qa-cache`, and §5.3's fix removes that symptom: a QA re-pin now maps to a new revision
directory, so a cache restored under an old key is a miss rather than a stale hit. The key is
still incomplete, but an incomplete key now costs a re-download instead of a wrong answer, which
is the safe direction. SWE-bench was never affected — its `.assembled-ref` marker is compared
against the manifest ref.

### 5.3 A third defect, already fixed

While investigating (1) a worse defect turned out to sit in the QA fetcher itself, and it was fixed
on `feature/dataset-sourcing-fixes` rather than folded into this design.

`fetch_artifact` keyed the download cache on the artifact *path*
(`target/qa-cache/<dataset>/<file_name>`). That path is not unique across revisions: a re-pin
changes the revision while leaving the path alone, and MMLU-Pro and AIME even share the
`data/train-…parquet` shape. So a legitimate re-pin reused the previous revision's bytes and
reported them as **drift against a lock that was already correct** — pointing the operator at the
lock when the problem was the cache. `verify.rs`'s own remedy ("clear the cache and re-fetch") was
the only way out.

The fix scopes cache entries by pinned revision (`cache/<dataset>/<revision>/<file_name>`), which
separates the two cases by construction:

- **revision changed** (a deliberate re-pin) → a different path, so a clean miss and a fresh
  download;
- **revision unchanged, bytes disagree** (a tampered lock, a corrupt cache) → the same path, so the
  entry is returned and the existing fail-on-drift gate reports real drift.

The second case is why this is *not* done by digest-checking cached files: that would also solve
the re-pin, but would relabel a tampered lock as a "stale cache" and destroy the diagnosis four
`hermetic.rs` tamper tests exist to protect.

**This invalidates existing caches once.** Any machine or CI cache holding a pre-fix layout misses
on the first build afterwards and re-downloads — three Hugging Face GETs and one GitHub one. It is
a one-time cost per machine, and it is the same cost the defect was already imposing on every
re-pin.

## 6. Failure modes

| Failure | Detected by |
|---|---|
| Mirror miss (un-migrated pin, outage) | Loud log, upstream fallback — degrades to today's behaviour |
| Corrupt or swapped artifact | sha256 + byte count from `datasets.lock.yaml`, then the family content lock |
| Published artifact stale relative to its content lock | **Caught by the build.** `datasets.lock.yaml` pins the archive's sha256 and byte count; `build.rs` then verifies the unpacked tree against the family lock. A mismatch fails loudly |
| Content lock stale relative to *upstream* | **Nothing automatic** (§5). The archive and its lock stay mutually consistent while both are old, so CI passes on stale provenance. A pinned ref's *contents* can drift under it (including a force-push over a pinned SHA); only a hand-run `dataset-collect verify` finds this |
| Token leaked into logs or `ps` | §3.7 — stdin `--config`, no userinfo in URLs, existing `sanitize_url` |
| Tarball lost from the mirror with no upstream path | `LLM_BENCHMARK_DATASETS_NO_FALLBACK=1` turns this into a clear error instead of a silent build |

## 7. Rejected alternatives

- **A content-hash fingerprint gate in front of collection, with per-family CI caches.** The first
  draft of this document proposed exactly that. It optimises *seconds*: it removes re-collection
  when inputs are unchanged, but a cache miss still fetches everything, so it cannot guarantee zero
  egress. Plain `target/` caching already captures most of what it offered. Dropped because the
  objective is egress.
- **Pinned git mirrors on Forgejo instead of bundle tarballs.** Would also remove the egress, with
  a smaller diff and no converter move. Rejected in favour of the tarball for uniformity across
  the three families and because it also removes `parquet`/`arrow`/`zip` from the build.
- **Committing the artifacts to this repository.** Zero egress by construction, and ruled out by
  the repository's standing rule that third-party content is never committed, and by ADR-0001/0002.
- **Separate dataset repositories on Forgejo.** Considered earlier in this work. Unnecessary here:
  hosting and repo-splitting are independent, and splitting adds a reachability and access-control
  surface without removing any egress that the mirror does not already remove.
- **Self-hosted GitHub Actions runners.** Billed since 2026-03-01 on the Actions cloud, and the
  repository stays on the free tier (`AGENTS.md`, "Dependencies, releases, cost").

## 8. Licensing and ADR-0002

ADR-0002 declined to commit the QA datasets *to this repository*, on three grounds: GPQA's author
gates distribution deliberately to keep the set out of training corpora; AIME problem statements
are MAA-copyrighted with no open licence; and MMLU-Pro carries an unresolved stemEZ provenance
question.

Mirroring to a **private** LAN repository is a different act from committing to this repository, and
it is defensible — but it is the operator's decision, and it needs recording. Two points worth
being explicit about:

- **A private mirror does not change what the public artifact contains.** The shipped binary already
  embeds all three datasets and publishes publicly on GitHub Releases. Mirroring changes who can see
  the data *at rest*, not the distribution of the result.
- **Publishing the staged bundle creates a decrypted GPQA copy at rest.** Today the build fetches
  the author's password-protected archive and decrypts it locally; the mirror holds the decrypted
  JSONL instead. **Decided by the operator, 2026-12-23: converted bundles for all three families.**
  The alternative — mirroring QA's raw upstream bytes, which avoids the new derived copy but keeps
  `zip`/`parquet`/`arrow` in the build path and breaks uniformity — was considered and rejected,
  because consumption has to stay trivial (§3.3).

  ADR-0003 must record the consequence plainly rather than reading as though ADR-0002 were merely
  amended: the mirror now holds a decrypted GPQA Diamond and a derived AIME set, on private LAN
  infrastructure, under the operator's custody.

Exercism and SWE-bench carry no comparable constraint: their upstreams are open-licensed and the
bundles are derived from public repositories.

This supersedes part of ADR-0002's mechanism (fetch at build time) while preserving its intent
(no third-party content in git, no silent drift, reviewed re-pinning). Write `docs/adr/0003` to
record it.

## 9. Migration order

Each step leaves the build green and is independently committable.

1. Fix the two GitHub workflow defects (§5.2) and the `build` job's trigger. Standalone.
2. Stand up `tools/dataset-collect/`, moving the three converters and their hermetic tests. No
   behaviour change: `build.rs` still calls into the moved code.
3. Split `collect` from `build.rs`. `build.rs` now unpacks a locally-produced bundle; the mirror is
   not involved yet, so this step is testable offline.
4. Confirm the Forgejo package registry is enabled and reachable, and wire `publish`.
5. Point `build.rs` at the mirror with upstream fallback. Publish all three families as converted
   bundles (§8 — decided, not pending).
6. ~~Add the scheduled `collect --verify` job.~~ **Cancelled by the operator 2026-12-23** (§5):
   nothing in CI ever collects, so drift detection is a hand-run `dataset-collect verify`.
7. ~~Remove the now-dead dependencies from the app build graph and confirm the arrow cost is
   gone.~~ **Dropped 2026-12-23** — the premise did not survive measurement:
   - the dependencies are not dead: `crates/benchmark-qa/build.rs:127` still calls
     `repin::stage_dataset` on the fresh-clone fallback path, so the converters stay in the build
     graph by design;
   - in a clean `benchmark-qa` build, 23 of 123 crates are the converter family, so removal would
     not have shrunk the graph by much anyway;
   - the alternative of moving conversion behind a nested `cargo run` from `build.rs` was tried and
     deadlocked — the inner cargo inherited the shared `CARGO_TARGET_DIR` — and was killed at 900s.
8. Write `docs/adr/0003`; update the docs in §10. — `docs/adr/0003-mirror-dataset-bundles.md`
   written 2026-12-23; the docs sweep (§11) remains.

Steps 2 and 3 are the bulk of the work. Step 5 is where the licensing decision (§8) has to be
settled.

## 10. Open questions

1. ~~QA: converted bundle or raw bytes?~~ **Resolved 2026-12-23: converted bundles** (§8).
2. ~~Generic package registry or release assets?~~ **Resolved 2026-12-23: the generic package
   registry, confirmed working on the live instance** (§3.1). Verified by a real upload (201),
   download (200) and delete (204); it is enabled by default and has held data since the 2026-04-18
   install. Release assets remain a fallback, not the plan.
3. ~~Should the tarball carry the file modes?~~ **Confirmed 2026-12-23: yes, and losslessly.**
   Verified by extracting `exercises-bundle.tar.zst` and comparing every mode against the staged
   tree: all 2 048 files identical, `gradlew` preserved as `-rwxr-xr-x`. So the mode sidecar
   (`write_mode_manifest`, called from `crates/benchmark-exercises/build.rs:65`) becomes redundant
   *once `build.rs` consumes the tarball* — that is step 3, not before. It cannot be deleted yet:
   `rust-embed` embeds contents only, so the sidecar is still load-bearing on the current path.
4. ~~Compression format.~~ **Resolved 2026-12-23: zstd at a fixed level 6 — the artifacts are
   `.tar.zst`** (§3.4). Converting upstream sources *expands* the data ~3.3× — the staged trees
   total 36.94 MB while the measured upstream fetch is ~11.3 MB (§2) — so an uncompressed mirror
   would move MORE bytes than fetching upstream directly and would defeat the purpose of
   mirroring. Measured at level 6: exercises 0.78 MB, sweb 0.51 MB, qa 2.19 MB, total 3.48 MB.
   The `zstd` crate (already locked at 0.13.3 in the root `Cargo.lock`) keeps `build.rs` free of
   host tooling; the level is fixed so same inputs ⇒ same bytes (§3.2).
5. ~~**Do the `collect --verify` scheduled job's results need to be visible?**~~ Moot — that job
   was cancelled (§5), so there is no silent weekly job to make visible. The concern survives in
   another form: drift detection is manual, so whoever runs `verify` owns the result.
6. **Reclassify `validation_parquet` in `qa.lock.yaml`.** It is an upstream artifact pin filed under
   `staged` with its byte count parked in `counts` as a workaround (§3.4). Once conversion leaves the
   build it is never a build-time pin and the workaround can go — but that is a lock schema change
   against a file the repo treats as load-bearing, so it belongs in its own reviewed commit.
7. **GitHub's residual Hugging Face exposure.** Three GETs per push to `main`. If that ever matters,
   the corpus-only half of the artifacts is open-licensed and could be mirrored to GitHub Releases
   without the licensing question; the QA half could not.

## 11. Docs to update

`README.md` (build requirements and network access) · `docs/DEVELOPER.md:150-185` (the sourcing and
re-pin sections, and the release process at `:620-640` for the GitHub trigger change) ·
`docs/ARCHITECTURE.md` (data flow) · `docs/specs/embedded-exercises.md` — which is already stale,
describing `target/exercises/cache/<lang>/` and a GitHub-tarball fallback the code does not
implement · `docs/specs/qa-benchmarks.md` (sourcing pipeline) ·
`docs/specs/swe-bench-lite.md:153` · `docs/adr/0002` (amended by the new ADR) · `GLOSSARY.md` ·
`AGENTS.md` (the invariants section).