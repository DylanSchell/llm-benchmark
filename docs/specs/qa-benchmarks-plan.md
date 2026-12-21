# Implementation Plan: QA benchmark categories — GPQA Diamond, AIME, MMLU-Pro

**Spec:** `docs/specs/qa-benchmarks.md` (settled 2026-12-21 — all 16 decisions + open questions
resolved with the operator)
**Branch:** `feature/qa-benchmarks` (stacked on `feature/mmlu`; worktree
`../llm-benchmark-qa-benchmarks`)
**Status:** PLANNED — awaiting review. Task-level detail follows the
`grading-overlap-plan.md` format; tasks are executed one at a time under
incremental-implementation + TDD once this plan is approved.

---

## Overview

Five stages, one logical commit each (the spec's rollout order), each with a verification
checkpoint:

1. **Generalization** — `benchmark-qa` crate; MMLU's machinery moves in; behavior-preserving
   (every existing MMLU test passes *unmodified* — that is the proof).
2. **Sourcing machinery + GPQA** — ADR-0002, `benchmark-qa-build`, `qa.lock.yaml`, fail-on-drift
   build, and GPQA end-to-end (first dataset through the whole pipeline).
3. **MMLU-Pro** — Parquet conversion path, A–J parsing, stratified pool, 5-shot CoT exemplars.
4. **AIME** — Parquet conversion (shared with stage 3), integer grading, year filtering,
   per-year ranking.
5. **Docs + release** — doc sync, real-file deserialization tests, CHANGELOG/version on merge.

Stages 3 and 4 are independent of each other after stage 2 (default: sequential on one branch;
parallel stacked worktrees are possible if desired). Nothing here touches the runner image,
the scoring formula, Docker, or agent adapters — the MMLU execution path is the frozen
reference this refactor preserves.

---

## Architecture decisions (plan-phase, from code reading)

1. **Crate topology — dependency direction is one-way: `benchmark-mmlu` → `benchmark-qa`.**
   `benchmark-qa` holds the moved machinery + the three new datasets; it never imports
   `benchmark-mmlu`. `MmluQuestion` stays in `benchmark-mmlu` and *implements* `benchmark-qa`'s
   `QaPoolItem` trait there (orphan rule: local type, foreign trait — fine). `benchmark-web`
   depends on both. Workspace `members` gains `crates/benchmark-qa` and
   `crates/benchmark-qa-build`; `default-members = ["."]` is untouched, so bare `cargo build`
   behavior is unchanged (CI's `--workspace` builds pick the new crates up automatically).

2. **One dispatch surface: `QaItem` enum + three functions.** The executor, scheduler and
   ranking all speak a single category-parameterized API instead of per-crate parallel paths:

   ```rust
   pub enum QaItem {
       Gpqa(GpqaQuestion),
       MmluPro(MmluProQuestion),
       Aime(AimeQuestion),
   }
   impl QaPoolItem for QaItem { /* id(), group() */ }

   pub fn pool_for(category: Category) -> Vec<QaItem>;      // GPQA: all 198 · MMLU-Pro: 12,032 · AIME: all 1,035
   pub fn build_prompt(item: &QaItem, shots: u8) -> String;  // per-benchmark frozen formats
   pub fn grade(item: &QaItem, reply: &str) -> QaGrade;      // letter / integer grading
   ```

   `QaGrade::{Correct, Wrong, Unparseable}` carries the parsed value for verdict formatting;
   the raw reply never leaves `grade`. Year filtering (AIME) and stratified draws (MMLU-Pro)
   are applied by the *scheduler* over `pool_for` output — the pool itself is never sampled
   inside `pool_for`.

3. **Move mechanics — re-export shims keep every call site and test unchanged.**
   `benchmark-mmlu/src/lib.rs` keeps its public surface via `pub use benchmark_qa::…`:
   `SeededRng`, `stratified_sample` (now generic over `QaPoolItem`; concrete call sites with
   `&[MmluQuestion]` compile unchanged), `build_prompt`, and `parse_answer` — which stays as a
   thin wrapper `parse_letter(reply, 4)` around the generalized letter parser. All parser
   regression tests from `69dfeed`/`b02da08` (real-reply shapes, stray markers, article-a)
   must pass against the generalized function **without edits** — they are the behavior-preservation
   proof for the A–D path; new tests cover E–J.

4. **Sourcing crates mirror the exercises/sweb precedent exactly.** New
   `crates/benchmark-qa-build` (fetch → verify → convert → lock model; unit-testable without
   network, like `assemble_from`/`fetch_tasks` separation) + `crates/benchmark-qa/build.rs`
   (orchestration). Staging at `target/qa-bundle/`, cache at `target/qa-cache/`, offline
   switch `LLM_BENCHMARK_QA_OFFLINE=1` — same shape as `exercises`/`sweb` (cache reuse
   offline; cache miss offline = error). `cargo clean` removes the bundle, same as today.

5. **Downloads shell out to `curl` — consistent with the git-CLI precedent, zero new HTTP
   deps.** Both existing build crates shell out to `git` rather than carrying an HTTP client;
   `curl` is present on macOS dev machines and GitHub runners wherever `git` is. The build-env
   requirement (`git`, `curl`) gets documented in `docs/DEVELOPER.md` next to the existing
   git requirement. Alternative if binary dependence is ever a problem: `ureq` as a
   build-dependency (flagged, not chosen).

6. **Zip: the `zip` crate as build-dependency; `unzip -P` shell-out as the documented
   fallback.** The GPQA `dataset.zip` password algorithm (ZipCrypto vs AES) is verified at
   the stage-2 pin gate (spec Risk #1). If the `zip` crate cannot decrypt it, the build steps
   down to `unzip -P <password>` — the same precedent class as decision 5.

7. **Parquet: the `parquet` crate as build-dependency (settled — spec decision 15), minimal
   feature set.** Build-time only: the runtime binary embeds converted JSONL and gains zero
   Parquet/arrow weight. The arrow dependency tree's CI cost is *measured* at the stage-3
   checkpoint (before/after `cargo build --workspace --release` timing, per the repo's
   measure-don't-assert rule).

8. **Two-layer hashes in `qa.lock.yaml` (repo root, beside `exercises.lock.yaml`):**
   - **Layer 1 — upstream artifact sha256** (parquet/csv/zip as distributed): verified at
     fetch time; **mismatch fails the build** with a re-pin instruction. This is the
     fail-on-drift rule (spec decision 2) — the build never rewrites the lock.
   - **Layer 2 — staged JSONL sha256** (post-conversion, pre-embed): recorded in the lock,
     verified after conversion, and re-verified by a test that re-hashes the *embedded*
     content (the ADR-0001 hash-test pattern, moved to build time).
   - Lock also records: source revision, expected counts (198 / 12,032+70 / 1,035), observed
     group values, license + attribution notes (incl. MAA research-use note for AIME,
     provenance note for MMLU-Pro), ID schemes, converter version.
   - **Re-pin is explicit:** `cargo run -p benchmark-qa-build --bin repin` downloads fresh
     artifacts, regenerates both hash layers and the lock, and is reviewed like any
     benchmark-content change. (Contrast: exercises' lock is auto-rewritten by the build —
     deliberately not copied; rationale in the spec.)

9. **Embedding via `rust-embed` `#[folder = "../../target/qa-bundle"]`** (the sweb precedent —
   content is fetched, not committed), parsed through `LazyLock` like `benchmark-mmlu`'s
   `dataset.rs`. Staged files: `gpqa.jsonl`, `mmlupro_test.jsonl`, `mmlupro_validation.jsonl`,
   `aime.jsonl`. The embedded-hash test (decision 8, layer 2) lives in `benchmark-qa`.

10. **Executor: `execute_mmlu` becomes `execute_qa`, dispatching through the `QaItem`
    surface; every outcome rule is preserved verbatim.** Cancellation checks (pre-request,
    mid-request, post-reply pre-save), FAILED-without-result on transport/protocol error,
    FAILED on unsavable result, COMPLETED on graded-wrong, verdict-only output — the
    hermetic tests in `mmlu_execution.rs` pass unmodified against the generalized function
    (second behavior-preservation proof, after the MMLU unit tests). Per-category timeout:
    `MmluClient::new(endpoint, api_key, timeout)` already takes the timeout, so the executor
    resolves `mmlu.request_timeout_secs` (MMLU) vs `qa.request_timeout_secs` (the three new
    categories) and constructs accordingly; `MmluClient::from_config` stays untouched (frozen
    path, spec decision 16 — no rename).

11. **Queue + session generalization with serde aliases.** `BenchmarkQueueItem` and
    `BenchmarkSession` gain `qa_seed`/`qa_shots` (item also `qa_batch_id`/`qa_parallelism`),
    each `#[serde(alias = "mmlu_*")]` — persisted queue/session state stays readable.
    `MMLU_AGENT` const stays (existing tests reference it) with `QA_AGENT: &str = "direct"`
    added as the canonical name for new code. `schedule_mmlu(_with_parallelism)` becomes
    `schedule_qa(category, …)` with the MMLU entry points kept as thin wrappers (their tests
    pass unmodified); `is_mmlu_override` → `is_qa_override` (alias kept); the batch-semaphore
    map is already keyed by batch id and needs no semantic change.

12. **Result schema: five new `Option` fields on `AgentResult` — `qa_graded`, `qa_shots`,
    `qa_seed`, `qa_year`, `qa_part`** — all `#[serde(default)]`; `mmlu_*` fields untouched and
    MMLU-only (spec decision 10). Old result files deserialize unchanged (existing tests);
    after the first live run of each category, one deserialization test per category against
    a **real written file** (repo's real-file rule) lands in stage 5.

13. **Ranking: extract the MMLU aggregation into a category-parameterized `qa_ranking`.**
    The grouping key is already the `language` field — which is subject (MMLU), domain (GPQA),
    category (MMLU-Pro) and year (AIME) respectively — so the existing math (distinct
    completed questions, newest-run-wins, Wilson 95% CI, per-group breakdown) is reused
    as-is. `result_service/mmlu.rs` → `result_service/qa.rs`; `mmlu_ranking()` delegates to
    `qa_ranking(Category::Mmlu)`; `/mmlu` + `/api/mmlu-ranking` output must be byte-identical
    (golden test before/after). New categories share one `qa-ranking.tera` (title, group
    label, contamination footnote in context); `mmlu.tera` stays frozen. `/aime` leads with
    the per-year table (settled — spec decision 16).

14. **Routes: new `routes/qa.rs` hosts the three categories; `routes/mmlu.rs` is frozen.**
    Per-category form/schedule/ranking/API endpoints (`/run/{gpqa,mmlupro,aime}`,
    `/api/{cat}/queue/schedule`, `/api/{cat}-ranking`) driven by a small per-category form
    descriptor (which fields appear: GPQA = model only + fixed 198 pool; MMLU-Pro = model +
    N + shots + seed; AIME = model + year subset; all = parallelism + retry — settled
    decisions 13/14). Dashboard nav + category filters updated; `/compare` and `/scoring`
    pickers untouched.

15. **Scoring/compare exclusion via `is_qa()`.** `AgentResult::is_qa()` (true for the four QA
    categories); `compare.rs` and `scoring.rs` filters extend from the enumerated
    `!is_aoc2015() && !is_sweb() && !is_mmlu()` to include the QA set. The existing
    "MMLU excluded from comparison/scoring" tests extend mechanically to fixtures for the
    three new categories (synthetic — no live results needed at plan time).

16. **Config: `QaConfig { request_timeout_secs: 300 }`** following the `MmluConfig` pattern —
    hand-written `Default` matching the `#[serde(default = "...")]` attributes (repo
    invariant), wired through `AppConfig` precedence (flag → env → config.yaml → default).
    `config.example.yaml` + `docs/CONFIGURATION.md` updated.

---

## Task list

### Phase 1: Generalization (no new behavior)

- [ ] **Task 1 — `benchmark-qa` crate skeleton + machinery move + re-export shims**
  - New crate (workspace member): move `SeededRng`, `stratified_sample`, `parse_answer`
    (→ `parse_letter(reply, n_choices)` + 4-letter `parse_answer` wrapper), MMLU prompt
    builder from `benchmark-mmlu/src/lib.rs`; `benchmark-mmlu` re-exports everything and
    impls `QaPoolItem` for `MmluQuestion`. Data, `dataset.rs`, manifest hash tests stay.
  - Acceptance: full workspace suite green with **zero edits** to existing tests;
    `benchmark_mmlu::*` paths unchanged for all call sites.
  - Verify: `cargo test --workspace --lib --bins --tests --locked`, `./build.sh lint`.
  - Files: `crates/benchmark-qa/{Cargo.toml,src/lib.rs}`, `Cargo.toml` (members),
    `crates/benchmark-mmlu/src/lib.rs`, `crates/benchmark-mmlu/Cargo.toml`.
  - Scope: M (4-5 files). Dependencies: none.

- [ ] **Task 2 — generalized parser/sampler unit coverage (no datasets yet)**
  - `parse_letter` tests for E–J bounds (synthetic), `parse_integer_answer` full suite
    (`\boxed{N}`, answer-marker, last-line, out-of-range rejection, multi-answer sets),
    sampler-over-trait equivalence (same seed ⇒ identical MMLU draws; exact-sum edge cases
    ported from the MMLU sampler tests).
  - Acceptance: new tests red→green against the moved code; all pre-existing MMLU parser +
    sampler tests still unmodified and green.
  - Verify: `cargo test -p benchmark-qa`, full suite.
  - Files: `crates/benchmark-qa/src/lib.rs` (+ tests).
  - Scope: S (1 file). Dependencies: Task 1.

- [ ] **Task 3 — categories, `is_qa()`, result fields, scoring/compare exclusion**
  - `Category::{Gpqa, MmluPro, Aime}` (serde + parse aliases + ALL/Display), `is_qa()` on
    `AgentResult`, five `qa_*` `Option` fields with serde-default, compare/scoring filter
    extension, exclusion tests extended to synthetic new-category fixtures.
  - Acceptance: serde round-trips; pre-`qa_*` and pre-`mmlu_*` real files deserialize
    unchanged; `category=mmlu`-style exclusion tests pass for all four QA categories.
  - Verify: `cargo test -p benchmark-types`, `cargo test -p benchmark-web` (compare/scoring
    route tests), full suite.
  - Files: `crates/benchmark-types/src/category.rs`, `.../agent/mod.rs`,
    `benchmark-web/src/routes/compare.rs`, `.../result_service/scoring.rs` + tests.
  - Scope: M (4-5 files). Dependencies: none (parallel with Tasks 1-2 if desired).

- [ ] **Task 4 — `QaItem` dispatch surface + executor/queue generalization (MMLU behavior
  preserved)**
  - `QaItem` enum + `QaPoolItem` impls + `QaGrade`; `execute_mmlu` → `execute_qa` dispatching
    through the surface (MMLU descriptor reproduces today's code path exactly); `schedule_qa`
    with MMLU wrappers; `qa_*` queue/session fields with `mmlu_*` aliases; `QA_AGENT`;
    `is_qa_override`; per-category timeout resolution (decision 10); `QaConfig` + wiring.
  - Acceptance: `mmlu_execution.rs` hermetic tests pass **unmodified**; queue scheduling
    tests pass unmodified; session/queue files with `mmlu_*` fields deserialize.
  - Verify: full suite; `./build.sh lint`.
  - Files: `crates/benchmark-qa/src/lib.rs`, `crates/benchmark-types/src/config/mod.rs`,
    `benchmark-web/src/services/{benchmark_executor,queue_processor}.rs`,
    `benchmark-web/src/models/{queue_item,session}.rs`, `config.example.yaml`.
  - Scope: L (6-8 files). Dependencies: Tasks 1-3.

- [ ] **Checkpoint CP1 — generalization is invisible**
  - [ ] Full suite + lint green; `git diff` over pre-existing test files shows **zero**
    changes (only additive tests elsewhere).
  - [ ] MMLU result-file round-trip test unchanged and green.
  - [ ] Commit: `feat(qa): benchmark-qa crate; MMLU machinery generalized (behavior-preserving)`.

### Phase 2: Sourcing machinery + GPQA (first dataset end-to-end)

- [ ] **Task 5 — ADR-0002: fetch QA datasets at build time**
  - Record the contrast with ADR-0001 (MMLU stays committed), fail-on-drift vs lock-rewrite,
    and the licensing rationale (GPQA gating intent, AIME MAA copyright, MMLU-Pro provenance).
  - Acceptance: ADR committed; referenced from the spec and `DEVELOPER.md`.
  - Files: `docs/adr/0002-fetch-qa-datasets-at-build-time.md`, `docs/DEVELOPER.md`.
  - Scope: XS. Dependencies: none.

- [ ] **Task 6 — `benchmark-qa-build`: lock model, download, verify, convert, repin**
  - `qa.lock.yaml` model (two hash layers, counts, provenance); `curl` download + sha256
    verify (fail-on-mismatch, content-free errors); GPQA converter (zip → `gpqa_diamond.csv`
    → JSONL) using the `zip` crate (fallback: `unzip -P`, decision 6); `repin` bin;
    fixture-based unit tests — **tampered-hash test proves the build fails** (repo rule:
    prove the test catches the regression).
  - Acceptance: unit tests green incl. tamper case; `repin` regenerates a lock deterministically
    from fixtures.
  - Verify: `cargo test -p benchmark-qa-build`, `./build.sh lint`.
  - Files: `crates/benchmark-qa-build/{Cargo.toml,src/lib.rs,src/bin/repin.rs}` + tests,
    workspace `Cargo.toml`.
  - Scope: M (3-4 files). Dependencies: Task 5.

- [ ] **Task 7 — `benchmark-qa/build.rs` + initial GPQA pin (the pin gate)**
  - build.rs: fetch → verify (layer 1) → convert → verify (layer 2) → stage
    `target/qa-bundle/gpqa.jsonl` → embed via rust-embed; offline env; rerun-if-changed on
    the lock. Embedded-hash test in `benchmark-qa`. **Pin gate (spec Risk #1):** download the
    real `dataset.zip` at the pinned `idavidrein/gpqa` revision; verify zip algorithm, CSV
    columns, 198 questions, exactly-4 choices, World/Subdomain values; generate the initial
    `qa.lock.yaml` via `repin`; commit the lock.
  - Acceptance: clean `cargo build` fetches + embeds; tampered lock fails the build with a
    re-pin message; `LLM_BENCHMARK_QA_OFFLINE=1` works from cache; pool tests: 198 questions,
    unique IDs (`{subdomain-slug}-{nnn}`), 4 choices each, answer_index in range.
  - Verify: `cargo build -p benchmark-qa` (network), `cargo test -p benchmark-qa`, offline
    rebuild.
  - Files: `crates/benchmark-qa/{build.rs,Cargo.toml,src/gpqa.rs}`, `qa.lock.yaml`,
    `.gitignore` (target bundle — already covered by `target/`).
  - Scope: M (3-4 files). Dependencies: Task 6.

- [ ] **Task 8 — GPQA execution path (executor, queue, config already in place from Task 4)**
  - GPQA prompt builder (zero-shot CoT; wording frozen by golden test), grading glue via
    `grade()`, executor dispatch entry for `Category::Gpqa`, `schedule_qa` pool = full 198
    (no sampling, no seed recorded), result fields (`qa_graded`), verdict formatting.
  - Acceptance: hermetic executor tests for GPQA mirror `mmlu_execution.rs` (grading
    correct/wrong/unparseable; cancellation mid-request saves nothing; transport failure
    saves nothing; unknown id fails without saving).
  - Verify: `cargo test -p benchmark-web --test mmlu_execution` (+ new gpqa cases), full suite.
  - Files: `crates/benchmark-qa/src/gpqa.rs`, `benchmark-web/src/services/benchmark_executor.rs`
    (+ tests).
  - Scope: M (2-3 files). Dependencies: Task 7.

- [ ] **Task 9 — GPQA web surface**
  - `routes/qa.rs` + `qa-ranking.tera`: `/gpqa` ranking (per-domain breakdown +
    contamination-vintage footnote), `/run/gpqa` form (model only; pool fixed at 198;
    parallelism + retry; no shots/seed/N), `/api/gpqa/queue/schedule`, `/api/gpqa-ranking`;
    ranking service via `qa_ranking(Category::Gpqa)` (decision 13 extraction); dashboard nav.
  - Acceptance: ranking golden test proves `/mmlu` output byte-identical after the service
    extraction; form renders; schedule produces 198 items; results namespace
    `direct-{model}/gpqa/`; compare/scoring exclude.
  - Verify: `cargo test -p benchmark-web` (route + template tests), full suite.
  - Files: `benchmark-web/src/routes/{qa.rs,mod.rs}`, `.../result_service/{qa.rs,mmlu.rs,load.rs}`,
    `benchmark-web/templates/{qa-ranking.tera,layout.tera}`, tests.
  - Scope: M (5-6 files). Dependencies: Task 8.

- [ ] **Checkpoint CP2 — GPQA live acceptance (user-driven)**
  - [ ] Clean-checkout build fetches + verifies + embeds; tamper test fails the build.
  - [ ] **Operator schedules a GPQA run from the dashboard** (hands-off rule — agent does not
    start runs): all 198 items queue, complete, persist under `results/direct-{model}/gpqa/`;
    `/gpqa` shows accuracy + Wilson CI + per-domain breakdown; `/compare` + `/scoring`
    unchanged.
  - [ ] One real result file captured for the stage-5 deserialization test.
  - [ ] Commit: `feat(gpqa): GPQA Diamond category — build-time sourcing, execution, ranking`.

### Phase 3: MMLU-Pro

- [ ] **Task 10 — MMLU-Pro pin + Parquet conversion + dataset module (the pin gate)**
  - **Pin gate (spec Risks #3 + decision 15):** pin `TIGER-Lab/MMLU-Pro` at a revision;
    verify card license == MIT and record the web-sourced-provenance caveat in the lock
    (**escalate to operator before embedding if provenance looks unsound** — licensing gate);
    verify parquet schema (`question_id`, `question`, `options` 4–10, `answer`,
    `answer_index`, `cot_content`, `category`, `src`) and counts (12,032 test / 70
    validation, 5/subject); add the `parquet` crate build-dep (minimal features) + converter
    (test + validation JSONL); dataset module: `MmluProQuestion`, stratified pool (12,032),
    prompts — MMLU letter format parameterized to choice count (0-shot) and 5-shot CoT
    exemplars from validation (`cot_content`; validation never queued — dev-split rule).
  - Acceptance: counts/ID-uniqueness/choice-range tests green; 5-shot prompt golden includes
    CoT exemplars + subject header; 0-shot golden matches the MMLU shape with A–J choices;
    stratified draws sum exactly on the real pool (edge cases from the MMLU sampler tests).
  - Verify: `cargo test -p benchmark-qa`, `cargo build -p benchmark-qa` (network).
  - Files: `crates/benchmark-qa-build/` (converter + lock), `crates/benchmark-qa/src/mmlupro.rs`,
    `qa.lock.yaml`.
  - Scope: M (3-4 files). Dependencies: CP2.

- [ ] **Task 11 — MMLU-Pro execution + web surface + A–J parser goldens**
  - Executor/queue wiring (N + shots + seed form fields; `qa_seed`/`qa_shots` recorded),
    `/mmlupro` ranking (per-category breakdown), parser regression goldens from real CoT
    reply shapes as they arrive in rollout (MMLU pattern from `69dfeed`/`b02da08`).
  - Acceptance: hermetic executor tests green; stratified N draws recorded per-item with seed;
    ranking per-category breakdown correct; A–J parse tests (incl. `**J. …**`, `J)` shapes).
  - Verify: full suite; **CP3 measurement:** before/after release-build timing with the arrow
    tree (recorded in the commit message or CHANGELOG note).
  - Files: `crates/benchmark-qa/src/mmlupro.rs`, `benchmark-web/src/routes/qa.rs`,
    `benchmark-web/templates/{run-mmlupro.tera,qa-ranking.tera}`, tests.
  - Scope: M (4-5 files). Dependencies: Task 10.

- [ ] **Checkpoint CP3 — MMLU-Pro acceptance (user-driven)**
  - [ ] Operator schedules a small MMLU-Pro run (N=20, 0-shot and 5-shot) from the dashboard;
    results persist under `direct-{model}/mmlupro/`; ranking shows per-category accuracy.
  - [ ] Arrow build-time cost measured and acceptable (or mitigation revisited).
  - [ ] Real result file captured; commit: `feat(mmlupro): MMLU-Pro category`.

### Phase 4: AIME

- [ ] **Task 12 — AIME pin + conversion + dataset module + integer grading (the pin gate)**
  - **Pin gate (spec Risk #4):** pin the AIME source (candidate `Pandores/aime-1983-2025`);
    verify part coverage (17 single-sitting years + 26 I/II years), `all_answers` correctness
    against the AoPS record, cancelled/postponed sittings; record MAA attribution +
    research-use note in the lock. Converter → `aime.jsonl` (year, part, index, problem,
    accepted_answers). Dataset module: `AimeQuestion`, year-filtered pool (1,035), ID scheme
    (`{year}-{index:02}` / `{year}-i{nn}` / `{year}-ii{nn}`), zero-shot CoT prompt golden,
    `parse_integer_answer` grading incl. multi-answer acceptance.
  - Acceptance: count tests (1,035; 15/sitting; per-year coverage 1983–2025); accepted
    answers ⊆ 0–999; integer parser suite green (Task 2 cases + dataset-shaped fixtures).
  - Verify: `cargo test -p benchmark-qa`.
  - Files: `crates/benchmark-qa-build/`, `crates/benchmark-qa/src/aime.rs`, `qa.lock.yaml`.
  - Scope: M (3-4 files). Dependencies: CP2 (parallel with Phase 3 possible).

- [ ] **Task 13 — AIME execution + web surface (year subset, per-year ranking)**
  - Year-subset selector on the form (default all; deterministic pool — no seed/shots/N);
    executor wiring (`qa_year`/`qa_part` recorded); `/aime` ranking **leading with the
    per-year table** (decision 16) + overall accuracy; contamination-vintage footnote.
  - Acceptance: hermetic executor tests (integer verdicts incl. multi-answer correct);
    year filter schedules exactly the selected years; per-year ranking aggregation tested.
  - Verify: full suite; template tests.
  - Files: `crates/benchmark-qa/src/aime.rs`, `benchmark-web/src/routes/qa.rs`,
    `benchmark-web/templates/{run-aime.tera,qa-ranking.tera}`, tests.
  - Scope: M (4-5 files). Dependencies: Task 12.

- [ ] **Checkpoint CP4 — AIME acceptance (user-driven)**
  - [ ] Operator schedules a year-subset run (e.g. 2024–2025) from the dashboard; results
    persist under `direct-{model}/aime/`; `/aime` leads with per-year accuracy.
  - [ ] Real result file captured; commit: `feat(aime): AIME 1983-2025 category`.

### Phase 5: Docs + release

- [ ] **Task 14 — doc sync + real-file deserialization tests + release prep**
  - `RESULT_FORMAT.md` (new fields, per-category namespaces, overwrite semantics),
    `API.md` (endpoints), `ARCHITECTURE.md` (crates, QA path), `CONFIGURATION.md` (`qa.*`),
    `README.md`, `GLOSSARY.md`, `CHANGELOG.md`; one deserialization test per new category
    against the real files captured at CP2–CP4; version bump + CHANGELOG on merge (batched
    with any in-flight release per the cost rules).
  - Acceptance: docs reference every new surface; real-file tests green; workspace version
    consistent.
  - Verify: full suite; `./build.sh lint`; doc review.
  - Files: `docs/`, `CHANGELOG.md`, `Cargo.toml` (version), test fixtures.
  - Scope: M. Dependencies: CP2–CP4.

- [ ] **Checkpoint CP5 — merge gate**
  - [ ] Pre-merge gate on exactly what main will become: full suite + lint + release builds +
    `--help` smoke (no new binaries).
  - [ ] Merge to `main` per repo git discipline; rebase/clean up stacked branches; live
    acceptance runs remain user-driven.

---

## Risks (mapped to absorbing stages)

| Risk (spec) | Absorbed by | Mitigation |
|---|---|---|
| GPQA zip algorithm (Risk #1) | Task 7 pin gate | **RESOLVED 2026-12-21 (pre-verified):** ZipCrypto; `zip` crate `features=["deflate"]` verified; post-decrypt sha256 mandatory; the gate still blocks the commit |
| MMLU-Pro provenance (Risk #3) | Task 10 pin gate | **RESOLVED 2026-12-21:** gate fired (stemez 33.93%); operator decided embed-all + attribution + ranking-page caveat |
| AIME source quality (Risk #4) | Task 12 pin gate | **RESOLVED 2026-12-21:** 1,035/1,035 answers AoPS-verified; 15 truncated rows excluded (operator); denominator 1,020 |
| Arrow dependency weight | CP3 measurement | Minimal features; before/after build timing recorded; revisit if CI regresses |
| MMLU regression during generalization | CP1 + Tasks 1/4/8/9 | Unmodified-tests rule: MMLU unit, hermetic-executor, scheduling and ranking-golden tests are the preservation proofs |
| Network flakiness at build | Task 6/7 | `target/qa-cache` reuse, offline mode, content-free error messages, lock verification independent of network after first fetch |
| Prompt wording drift after results exist | All dataset tasks | Wording frozen by golden tests at pin time; any later change is a versioned benchmark-content change (spec) |

## Out of scope

- Live runs and the web server lifecycle (operator-owned; acceptance runs are scheduled by
  the operator at CP2–CP4).
- Runner image, Docker, agent adapters, scoring formula, `/compare` semantics (unchanged —
  QA categories are excluded, never scored).
- ~~Seeded choice-order shuffling for GPQA/MMLU-Pro (named follow-up hardening, spec decision 8).~~
  **Superseded 2026-12-21:** GPQA choice shuffling is now IN scope as a build-time frozen
  shuffle (operator decision; spec decision 8 revised). MMLU-Pro keeps frozen dataset order.
- Any change to the MMLU path's behavior, data, or wire format.

---

## Addendum — 2026-12-21 (post-stage-1: pin-gate pre-verification + settled decisions)

### Stage 1 complete (CP1 passed)

Tasks 1–4 squashed to `e1035f8` (per-task commits `66d3272`, `321ef4f`, `a6cce83`, `b56c09f`
remain in the reflog and subagent artifacts). CP1 gate, parent-run: **567/567 tests**, lint
exit 0, **zero edits to pre-existing tests** (additive-only; `benchmark-web/tests/` untouched
across the stage; benchmark-mmlu's test module gained one additive conversion test). An early
fresh-context review of the generalization commit found **no blockers** and mechanically
verified behavior preservation (sampler byte-identical including RNG consumption order;
`parse_letter` delta = letter range only; prompt format byte-identical).

### Pin gates pre-verified before implementation (read-only workers)

All three dataset pin gates were verified ahead of their stages; the verified facts now live
in the spec (dataset-facts + decisions sections) and flow into the lock records at Tasks
7/10/12:

- **GPQA** (`992987d0`): revision `56686c06…`, zip sha256 `461ae732…`; **CC-BY-4.0 data
  license** (repo MIT covers code only); ZipCrypto → Rust `zip` crate verified; **A-position
  bias found** (correct answer always field #1, 198/198) → decision 8 revised; 78-column CSV,
  final answer cols [7–11, 14], two duplicate-distractor rows, embedded newlines.
- **MMLU-Pro** (`0663214a`): revision `b189ec76…`; **ESCALATE — stemez 4,083 rows (33.93%)**
  from a commercial All-Rights-Reserved site; operator decided embed-all + attribution; options
  guard **3–10** (21 rows have 3 options); trim policy needed (trailing whitespace, 140 rows);
  dedupe by `question_id` never text (200 duplicate groups); test qids sparse; validation
  `cot_content` usable for 5-shot CoT exemplars.
- **AIME** (`1807e90a`): revision `8836c8d5…`; **1,035/1,035 answers AoPS-verified** (all 69
  answer-key pages via Wayback); exactly one multi-answer problem (2022 II #8 → [80, 81]);
  **15 truncated statements excluded** (operator) → denominator **1,020**; `part` = string
  `"AIME"` pre-2000 (not null); trim `==Video Solution` tail (2024 I #5); lock carries AoPS
  provenance + MAA copyright + research-use note (dataset declares no license).

### Architecture decision S2 (review finding; parent decision)

`QaPromptItem` + the frozen `build_prompt` are the **letter-format (MMLU-family)
sub-abstraction**. MMLU-Pro gets its own prompt renderer in stage 3 (CoT exemplars from
validation `cot_content`); GPQA and AIME get their own zero-shot CoT builders. The frozen MMLU
builder does **not** grow a CoT branch. The `QaItem` dispatch functions are the family
interface.

### Operator decisions (2026-12-21)

1. **GPQA:** build-time frozen choice shuffle — documented constant seed, SeededRng Fisher-Yates,
   questions in sorted-id order; shuffled order + answer letter frozen into the JSONL + lock.
   Deterministic, paired across models, no runtime seed, GPQA form unchanged.
2. **MMLU-Pro:** embed all 12,032; per-source attribution in the lock (ori_mmlu 6,810 /
   stemez 4,083 / theoremQA 598 / scibench 541) + explicit stemez caveat; **the ranking page
   carries the caveat**.
3. **AIME:** exclude the 15 truncated statements (list in the spec); 1,020 problems; exclusion
   list pins in the lock; attribution + research-use note in the lock.

### Task 4 deviations (recorded, accepted)

- `pool_for` deferred to stage 2 (needs an embedded pool; MMLU's pool is unreachable from
  `benchmark-qa` by the one-way dep; no placeholder variants).
- `qa_build_prompt(item, shots, exemplars)` — the executor passes exemplars in
  (`benchmark-qa` cannot fetch MMLU's dev split).
- Queue/session fields keep their `mmlu_*` Rust names (frozen tests access them directly); they
  now serve as QA run parameters for every category; wire format unchanged; `session.rs`
  untouched.
- `qa.request_timeout_secs` is defined + wired but not yet consumed (no non-MMLU QA execution
  path until stages 2–4).
- The only pre-existing-test-adjacent change in the whole stage: the N5 tautological assertion
  in benchmark-qa's `parse_answer_is_parse_letter_at_four_choices` replaced with value-pinning
  (explicitly scoped by the review fold-in).

### Downstream brief impacts

- **Task 7 (GPQA pin gate):** use the verified facts; converter = final columns, proper CSV
  parser, frozen shuffle, field-presence gate (not distinctness); lock carries CC-BY-4.0 +
  Record IDs + the shuffle constant.
- **Task 10/11 (MMLU-Pro):** guard 3–10; trim policy; dedupe by qid; separate CoT-exemplar
  renderer (S2); ranking page carries the stemez caveat.
- **Task 12/13 (AIME):** 1,020 denominator; part normalization (`"AIME"` → single-sitting);
  exclusion list in the lock; `answer_accepted` set-membership grading (2022 II #8); year
  stored as String (review N1).