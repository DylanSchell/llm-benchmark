# Fetch QA datasets at build time instead of committing them

The repository rule is that third-party benchmark content is never committed
(Exercism tracks are fetched at build time via `exercises.manifest.yaml`). MMLU is
the documented exception (ADR-0001): frozen since 2020, MIT-licensed, small, and
committed as converted JSONL with a sha256 guard.

The three QA benchmark categories added by `docs/specs/qa-benchmarks.md` — GPQA
Diamond, MMLU-Pro, and AIME 1983–2025 — deliberately do not extend that exception:

- **GPQA Diamond** — the author gates distribution deliberately (password-protected
  zip, gated HF mirror, canary string in every row) to keep the set out of training
  corpora. Committing it into git would defeat the gate's intent.
- **AIME 1983–2025** — problem statements are copyrighted by the Mathematical
  Association of America; no open license exists, and the chosen aggregator declares
  no license at all (it derives from the AoPS wiki).
- **MMLU-Pro** — the dataset card says MIT, but 33.93% of test rows (4,083) derive
  from stemEZ, a commercial site whose footer asserts "All Rights Reserved" (the
  paper's only support is one uncited sentence). Embedding that subset in git would
  amplify an unresolved provenance question; the operator decision (2026-12-21) is
  to embed at build time with per-source attribution and an explicit caveat instead.

Instead, all three are fetched at build time from pinned revisions, sha256-verified
against a committed `qa.lock.yaml`, converted, and embedded. No third-party content
enters git.

**Stricter than the exercises pattern:** `exercises.lock.yaml` is rewritten by the
build and diffed by CI — appropriate for a track bundle whose content is supposed to
track upstream. QA benchmark content must not drift silently: results are the product,
and a stored score is only comparable against a known question set. The build
therefore verifies every fetched artifact against the lock and **fails with a re-pin
instruction** on mismatch; updating the lock is a deliberate, reviewed act (the
`repin` bin regenerates it from verified fixtures), exactly like re-pinning
`docker/pins.env`.

## Considered Options

- **Commit the converted JSONL (extend ADR-0001).** Rejected: violates GPQA's gating
  intent and AIME's copyright posture, amplifies MMLU-Pro's provenance question, and
  bloats the repo with content that cannot be redistributed anyway.
- **Lock-rewriting (the exercises pattern).** Rejected: silent drift breaks stored-
  result comparability, and these datasets are actively revised upstream (MMLU-Pro:
  2024 answer fixes, a 2025-10 Health overhaul, a 2026-01 whitespace fix).
- **python/pyarrow conversion at build time.** Rejected (spec decision 15): makes the
  build environment require python. The Rust `parquet` crate (minimal features) and
  the `zip` crate (ZipCrypto-verified for the GPQA archive) keep `cargo build`
  self-contained.
- **Fetch + verify + fail-on-drift + reviewed repin.** Adopted.

## Consequences

- `qa.lock.yaml` is load-bearing like `exercises.lock.yaml`: any edit is a
  benchmark-content change. It carries two hash layers (upstream artifact + staged
  JSONL), expected counts, group inventories, license + attribution notes, ID
  schemes, the converter version, and — for GPQA — the frozen choice-shuffle constant
  (spec decision 8, revised 2026-12-21).
- Builds need network on first fetch; artifacts cache under `target/qa-cache`, and
  `LLM_BENCHMARK_QA_OFFLINE=1` works from cache (a cache miss offline is an error,
  same as the exercises bundle).
- Licensing posture is recorded per dataset in the lock: GPQA data CC-BY-4.0 (the
  repo's MIT covers code only); MMLU-Pro MIT-per-card with the per-source bucket
  breakdown and the stemez caveat (which also appears on the ranking page); AIME
  MAA-copyrighted, AoPS-wiki provenance, research-use note, no license declared by
  the aggregator.
- Re-pinning is deliberate and reviewed (regenerate via `repin`, review the diff,
  commit) — a lock change is a benchmark-content change and follows the same approval
  path as `docker/pins.env`.
- MMLU stays committed: ADR-0001 stands (frozen MIT content predating this policy).