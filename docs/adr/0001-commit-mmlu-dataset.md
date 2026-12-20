# Commit the MMLU dataset instead of fetching it at build time

The repository rule is that third-party benchmark content is never committed
(Exercism tracks are fetched at build time via `exercises.manifest.yaml`). MMLU
is the exception: the `cais/mmlu` dataset is frozen (unchanged since 2020),
MIT-licensed, and small (test split ≈ 14,042 questions, ~4 MB as JSONL). We
commit a converted, pinned JSONL of the test split with sha256 provenance in a
manifest and a test that verifies the hash.

## Considered Options

- Extend the build-time fetch pipeline (git-clone/parquet download at build
  time, committed lock file). Rejected: significant build-script machinery for
  a dataset that will never change, and CI/offline builds would need network
  access to HuggingFace for a static artifact.

## Consequences

- The committed JSONL is load-bearing like `exercises.lock.yaml`: any edit is
  a benchmark-content change. The sha256 verification test is the guard.
- The run page offers a selectable shot count (zero-shot or standard 5-shot),
  so the dev split (285 questions, 5 per subject) is committed alongside the
  test split as the source of few-shot exemplars.