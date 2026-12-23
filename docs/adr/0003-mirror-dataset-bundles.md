# Serve dataset bundles from a Forgejo mirror instead of fetching upstream at build time

Builds used to source third-party benchmark data on every cold build: ~11.3 MB
across 11 requests to GitHub and Hugging Face — the Exercism tracks, the
SWE-bench task repo, and the three QA families (MMLU-Pro, AIME, and the
password-protected GPQA archive). CI runs on a home-network k3s runner with a
residential egress IP and an empty `target/` per run, so every push and every
PR paid that cost and exposed the build to upstream rate limits that had
already bitten once (the release-asset CDN 404 window recorded in
`.forgejo/workflows/ci.yml`).

The decision (`docs/specs/dataset-bundle-mirroring.md`, merged via PR #31 on
2026-12-23): split collection from consumption. `tools/dataset-collect`
fetches upstream once, converts, and publishes three bundle archives to the
Forgejo generic package registry; a committed transport lock
(`datasets.lock.yaml`) names each bundle's package, version, artifact and
sha256. Every `build.rs` resolves local archive → mirror → upstream fallback,
and verifies every download against the lock before using it — a local
archive is never trusted on `is_file()` alone. `datasets.yml` is the only
workflow allowed to touch upstream; everything else consumes published bytes
from the operator's own instance.

The licensing position, decided by the operator 2026-12-23 (spec §8):
**converted bundles for all three families.** This supersedes ADR-0002's
mechanism — fetch at build time — and amends rather than merely updates it,
so the consequence is recorded plainly here: **the mirror now holds a
decrypted GPQA Diamond and a derived AIME set**, on private LAN infrastructure,
under the operator's custody. A private mirror does not change what the public
artifact contains: the shipped binaries already embed all three datasets and
publish publicly on GitHub Releases. Mirroring changes who can see the data
*at rest*, not the distribution of the result. MMLU (ADR-0001) is untouched:
still committed, still frozen.

## Considered Options

- **Mirror QA's raw upstream bytes** (the encrypted GPQA zip, the raw parquet).
  Rejected: it would avoid the new decrypted/derived copy at rest, but keeps
  `zip`/`parquet`/`arrow` in the build path and breaks bundle uniformity —
  consumption has to stay trivial (unpack, verify, embed) for all three
  families alike.
- **Release assets instead of the generic package registry.** Rejected as the
  primary mechanism: the registry was verified live on this instance (real
  upload 201, download 200, delete 204) and needs no release ceremony. Release
  assets remain a fallback, not the plan.
- **A scheduled `collect --verify` drift job.** Cancelled (spec §5): nothing
  in CI ever collects, so drift detection is the hand-run
  `dataset-collect verify`.
- **Keep fetching per build, cache harder.** Rejected: caching removes
  latency, not egress. The objective is that builds stop making third-party
  requests at all.

## Consequences

- ADR-0002's intent stands while its mechanism is superseded: no third-party
  content in git, no silent drift, reviewed re-pinning. The transport lock is
  a reviewed, committed file like `qa.lock.yaml`; the publish workflow fails
  loudly when the committed lock goes stale rather than committing anything
  itself — main is protected, and a CI-authored commit would obscure who
  changed the data.
- Egress from builds is now LAN-only. The residual third-party exposure is the
  publish workflow itself, plus the upstream fallback path in `build.rs` (a
  fresh-clone convenience, not the CI path).
- Re-publishing is idempotent: the registry returns 409 for a version that
  already exists, and the tool counts that as "already present" only after
  re-downloading and re-verifying the digest — never on trust.
- The standing cost is the custody fact above: a decrypted GPQA Diamond and a
  derived AIME set at rest on the operator's infrastructure. The licensing
  posture per dataset remains recorded in `qa.lock.yaml`, unchanged.