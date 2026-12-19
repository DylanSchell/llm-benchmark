# Implementation Plan: Grading overlap

**Spec:** `docs/specs/grading-overlap.md` (approved 2026-12-19)
**Branch:** `feature/grading-overlap`
**Status:** Draft for review — plan-phase code reading done, no implementation yet.

---

## Overview

Split each phased run into **phase A** (pod + agent run + timing — unchanged
measurement) and **phase B** (trace export + test/eval + grading + pod
teardown). The web executor releases the worker slot at phase A's end and runs
phase B in a detached task on the same pod; the session shows a new
`GRADING` status until the verdict is saved. Plus a startup sweep of orphaned
exercise jobs. Scope: web/queue path, pi + reference adapters, polyglot +
SWE-bench categories.

## Architecture decisions (plan-phase, from code reading)

1. **Phased API lives in `benchmark-types` as an opaque trait object.** The
   `Agent` trait is there, but `Sandbox` is in `benchmark-core` — a typed
   handle would create a dependency cycle. Instead:
   `VerificationHandle` (trait, `Send + Sync`, async `complete()`),
   `PhasedOutcome::{Pending(Arc<dyn VerificationHandle>),
   Complete(AgentResult)}`, and two new `Agent` trait methods with **default
   impls that run today's monolithic flow** (claude and the CLI path keep
   current behavior untouched). Each adapter defines a private handle struct
   (sandbox Arc + work dir + identity + timing + agent exit status +
   results dir + cancellation token).
2. **The wait loop is the real slot holder.** `process_queue_item` blocks in
   a poll loop until the session reaches a terminal status; the permit and
   `active_workers` release only when it returns. Change: the loop **breaks
   on `GRADING`** (item transitions to `QueueItemStatus::GRADING`), the
   executor has already spawned phase B, and the **grading task owns the
   terminal transitions** — session (`GRADING → COMPLETED/FAILED/CANCELLED`
   via `SessionManager::update_session`, the manager's copy — the existing
   "ALWAYS, even on error" pattern) and queue item.
3. **Drop-based `FinalizeGuard`.** The grading task holds a guard that
   finalizes session + item exactly once on any exit path — error, panic
   (wrapped), or cancellation race. Idempotent: terminal states are terminal;
   a late finalize after user-cancel is a no-op. This is the answer to the
   double/missed-finalize risk class.
4. **`QueueItemStatus::GRADING` mirrors `RunStatus`** (settled): `From<RunStatus>`
   covers it, `is_terminal()` excludes it, cancel-from-GRADING is allowed,
   dashboard badge branch + CSS class. `RunStatus::is_active()` includes
   GRADING (active-session counts, cancellability check).
5. **Cancellation wiring is one shared fix.** Polyglot verification already
   funnels through `ReferenceAgent::run_tests_with_sandbox` (pi delegates to
   it); the method takes no cancellation token today. Add an optional token
   param; sweb's `run_eval_and_grade` already takes one. Phase B never runs
   without the token.
6. **Sweep threshold: 30 min** (deviation from the spec's 1 h, flagged for
   review). Rationale: at startup, under the single-server assumption, every
   labelled job is by definition an orphan of a previous process, so age
   doesn't protect anything real; the threshold only guards a second server
   or hand-started jobs, and 30 min bounds leak duration under crash-loops
   (sweep runs at every startup). Worst-case legit job lifetime (agent 3600s
   + eval 1800s = 1.5 h) is unreachable for this process at startup. Label
   contract: `app.kubernetes.io/name: llm-benchmark-exercise` (jobs + pods,
   confirmed in `cluster/job.rs`). **RBAC already permits it** — the Role in
   gitops grants `jobs: get,list,watch,create,delete` and
   `pods: get,list,watch,delete`; no gitops change needed. Kube list pattern
   (`Api::<Job>::namespaced(...).list(...)`) already exists in the module.
7. **Phase B output stays as-is**: verdict summary in `result.output`, raw
   eval log not persisted, no SSE streaming of eval output.
8. **CLI path unchanged**: `benchmark-cli` doesn't use the queue processor or
   session manager; it keeps the default (monolithic) trait impls. Overlap is
   a web/queue feature.
9. **Grading counter**: `AtomicUsize` in the executor; log grading
   start/finish naming each item with verdict + duration (batch rule);
   surface the count in the dashboard context ("grading: N").

## Task list

### Phase 1: Foundation

- [ ] **Task 1 — `GRADING` status end-to-end (renderable, typed)**
  - `RunStatus::GRADING` + `QueueItemStatus::GRADING`; `is_active` (+GRADING),
    `is_terminal` (excl.), `From<RunStatus>`, Display, cancel-from-GRADING;
    dashboard.tera badge branch + CSS class + JS badge logic; confirm scoring
    consumes verdicts, not `RunStatus` (grep every access).
  - Acceptance: serde round-trip test for both enums; template renders a
    GRADING session/item with a distinct badge; scoring untouched.
  - Verify: `cargo test -p benchmark-web --lib`, `cargo test -p benchmark-web
    --test template_rendering`, `./build.sh lint`.
  - Files: `benchmark-web/src/models/status.rs`, `.../queue_item.rs`,
    `benchmark-web/templates/dashboard.tera` (+ static css), tests.
  - Scope: S (3-4 files). Dependencies: none.

- [ ] **Task 2 — `AgentResult.grading_duration_ms`**
  - `Option<u64>` + `#[serde(default)]`; set in phase B (Task 3+); phase A
    leaves it `None`.
  - Acceptance: deserializes real historical result files (sample from
    `~/Developer/benchmark-results`, per the repo's real-file rule) without
    the field; new files round-trip with it.
  - Verify: `cargo test -p benchmark-types --lib`.
  - Files: `crates/benchmark-types/src/agent/mod.rs` + test fixture.
  - Scope: XS (1-2 files). Dependencies: none.

### Checkpoint: Foundation
- [ ] Full suite + lint green; `GRADING` renders; schema additive.

### Phase 2: Phased API (core)

- [ ] **Task 3 — `VerificationHandle` + phased trait methods + sweb split (pi)**
  - `VerificationHandle` trait, `PhasedOutcome`, `run_phased` /
    `finish_verification` on `Agent` with monolithic defaults; split pi's
    `run_sweb`: phase A = sandbox + agent run + `end_dt` timing; phase B =
    trace export + `run_eval_and_grade` + result build (+ `grading_duration_ms`)
    + work-dir removal; work-dir removal moves from phase A to handle Drop.
  - Acceptance: default impls make every existing caller behave exactly as
    today (full suite green, zero behavior change for claude/CLI); pi sweb
    phase A returns `Pending` with a complete handle.
  - Verify: `cargo test --workspace --lib --bins --tests --locked`,
    `./build.sh lint`.
  - Files: `crates/benchmark-types/src/agent/mod.rs`,
    `crates/benchmark-core/src/agent/pi.rs`, `.../sweb_runner.rs` (if the
    phase-B entry lands there).
  - Scope: M (3-4 files). Dependencies: Task 2.

- [ ] **Task 4 — reference sweb split + parity golden test**
  - Same split for `reference.rs::run_sweb`; golden test: reference agent on
    one instance, phased path vs monolithic path produce equal `AgentResult`
    (success/verdict/exit-code/duration-fields; timestamps excluded).
  - Acceptance: golden test passes; proves the split is behavior-preserving
    on the deterministic path.
  - Verify: `cargo test -p benchmark-core --lib`.
  - Files: `crates/benchmark-core/src/agent/reference.rs` + test.
  - Scope: S (2 files). Dependencies: Task 3.

- [ ] **Task 5 — polyglot split (pi + reference) + cancellation wiring**
  - Split `run_exercise_with_timeout` (both adapters): phase A = sandbox +
    agent; phase B = trace + `run_tests_with_sandbox` + result build; add
    optional cancellation token to `run_tests_with_sandbox` (the shared
    polyglot verification path) and thread it from both adapters; golden test
    for reference polyglot as in Task 4.
  - Acceptance: phase B test run is cancellable (token fired mid-test kills
    it); golden parity test passes.
  - Verify: `cargo test -p benchmark-core --lib`, full suite.
  - Files: `crates/benchmark-core/src/agent/pi.rs`, `.../reference.rs` + test.
  - Scope: M (2-3 files). Dependencies: Task 4.

### Checkpoint: Core parity
- [ ] Golden tests prove phase-split == monolithic for both categories;
  cancellation reaches phase B; full suite green.

### Phase 3: Executor wiring (web)

- [ ] **Task 6 — detached grading + `FinalizeGuard` + slot release**
  - `FinalizeGuard` (Drop-based, idempotent: finalizes session + queue item
    once); `process_queue_item` wait loop breaks on `GRADING` (item →
    GRADING); `execute()` on `Pending`: session → GRADING (manager's copy),
    `tokio::spawn` grading task (holds `Arc<SessionManager>`, queue handle,
    persister + result cache refs, `FinalizeGuard`, cancellation token),
    return → permit + `active_workers` release; grading task:
    `finish_verification` → save (existing overwrite rules) → session
    terminal → item terminal; panic-wrapped; grading counter + per-item logs
    (start/finish with verdict + duration); dashboard context count.
  - Acceptance: integration test with a test-double agent (slow phase B):
    worker slot frees while grading is in flight, the next queue item starts,
    session goes RUNNING → GRADING → terminal exactly once, result saved
    exactly once; executor error path still finalizes.
  - Verify: new integration test + `cargo test -p benchmark-web` + lint.
  - Files: `benchmark-web/src/services/benchmark_executor.rs`,
    `.../queue_processor.rs`, dashboard context (route), tests.
  - Scope: M-L (3-5 files). Dependencies: Tasks 1, 3 — plus merges of the
    ws-status and ws-core workstreams (see Execution strategy).

- [ ] **Task 7 — cancellation during GRADING**
  - `cancel_queue_item`/`cancel_session` from GRADING: token fires → phase B
    eval/test killed → result CANCELLED → session/item CANCELLED (guard
    no-ops if the item is already terminal) → pod dies with the handle.
  - Acceptance: test cancels mid-grading; asserts killed eval, CANCELLED
    result, no orphan pod (handle Drop), item terminal.
  - Verify: new test + `cargo test -p benchmark-web`.
  - Files: `benchmark-web/src/services/` (executor/queue), `reference.rs`
    (token param from Task 5).
  - Scope: S (2-3 files). Dependencies: Tasks 5, 6.

### Checkpoint: End-to-end
- [ ] Slot-release, transitions, cancellation, single-save all proven by
  tests; full suite + lint green.

### Phase 4: Sweep + release

- [ ] **Task 8 — orphan-job startup sweep**
  - At web startup: list jobs labelled
    `app.kubernetes.io/name: llm-benchmark-exercise` in the benchmark
    namespace; delete those older than 30 min (documented constant); log each
    deletion with name + reason (batch rule); document the single-server
    assumption. RBAC verified sufficient — no gitops change.
  - Acceptance: stale labelled job deleted + logged; fresh/younger job kept;
    non-labelled jobs untouched; kube test follows the module's existing test
    pattern.
  - Verify: `cargo test -p benchmark-web --lib`.
  - Files: `benchmark-web/src/cluster/mod.rs` (or new module), startup hook
    in `benchmark-web/src/lib.rs`.
  - Scope: M (2-3 files). Dependencies: none (independent).

- [ ] **Task 9 — docs + release sync**
  - `docs/API.md` (GRADING status value, grading count if exposed), CHANGELOG
    entry, version 1.6.9 → 1.7.0 (workspace), release build smoke (`--help`
    for each binary), spec's open questions marked resolved.
  - Acceptance: docs match behavior; `./build.sh lint` + full suite + release
    build green.
  - Verify: full CI-equivalent gate locally.
  - Files: `docs/API.md`, `CHANGELOG.md`, `Cargo.toml`, spec doc.
  - Scope: S (4 files, docs-only). Dependencies: Tasks 1-8.

### Checkpoint: Complete
- [ ] All acceptance criteria met; manual verification plan below handed to
  the user (they own the server and drive the run).

## Manual verification after deploy (user drives)

1. Queue a short SWE-bench batch at parallelism=1; watch logs: item N+1's
   `Starting queue item` must precede item N's grading finish; grading
   counter logs name each item.
2. Confirm `grading_duration_ms` present on new results (both categories);
   measure the polyglot test-phase distribution from real results.
3. Run the reference baseline on a small set; expect the large speedup
   (grading-dominant path).
4. Crash test (user's call): kill the server mid-grading, restart, confirm
   the sweep logs the orphan deletion and a fresh run schedules cleanly.

## Risks and mitigations

| Risk | Impact | Mitigation |
|------|--------|------------|
| Double/missed finalization (panic, cancel race, executor error) | High — stuck GRADING items | Drop-based `FinalizeGuard`, idempotent terminal checks, panic-wrapped phase B, dedicated tests (Tasks 6-7) |
| Session copy visibility (manager vs task copy) | Med — dashboard misses transitions | All transitions via `SessionManager::update_session` (existing pattern); integration test asserts the manager's copy |
| Work-dir / pod leak on phase-B failure | Med — disk + cluster clutter | Handle Drop removes work dir + deletes job; sweep is the backstop |
| New status leaks into scoring/aggregates | Med — wrong scores | Scoring consumes verdicts not RunStatus (grep-verified in Task 1); GRADING excluded from terminal/active aggregates as specified; template + scoring tests |
| Result schema break | High — 10k+ result files | Additive `Option` + `#[serde(default)]`; deserialization tested against a real historical file (Task 2) |
| Sweep kills a legit job (second server / hand-started) | Low | Single-server assumption documented; 30-min threshold; labelled jobs only; every deletion logged |
| Grading pile-up on a saturated cluster | Low | Self-limiting by Little's law (spec decision 2); counter makes it observable; Pending pods are no-worse-than-today |

## Parallelization: subagent delegation (operator-approved 2026-12-19)

The operator authorized multiple subagents on this change. Three independent
workstreams run as parallel children in **isolated worktrees**, each off
`feature/grading-overlap` @ `9ce5263`. File boundaries are disjoint **by
design** — a child must not touch files outside its workstream; any such
need is a stop-and-report, not an edit:

| Child | Workstream | Tasks | Files (exclusive) | Exit criteria |
|-------|-----------|-------|-------------------|---------------|
| **ws-core** | types + core adapters | T2 → T3 → T4 → T5 | `crates/benchmark-types/**`, `crates/benchmark-core/**` | golden parity tests pass (phased == monolithic, both categories); cancellation reaches phase B; `grading_duration_ms` real-file test; crate tests + lint green |
| **ws-status** | web status rendering | T1 | `benchmark-web/src/models/**`, `benchmark-web/templates/**`, `benchmark-web/src/static/**` (css) | GRADING serde round-trip + template render tests; scoring grep-verified untouched |
| **ws-sweep** | orphan sweep | T8 | `benchmark-web/src/cluster/**`, startup hook in `benchmark-web/src/lib.rs` | stale job deleted + logged; fresh kept; kube test green |

**Integration is mine, in the main worktree, after the merges:**

1. Merge order: ws-status → ws-sweep → ws-core (small→large; boundaries
   disjoint, so merges should be clean). Full gate (`./build.sh lint` +
   workspace suite) after **each** merge; a red gate stops the sequence.
2. **T6 + T7 (executor wiring, FinalizeGuard, cancellation-during-grading)
   are implemented directly in the main session** — they are the integration
   heart (session-copy semantics, finalization races) and consume the merged
   API from all three workstreams; delegating them would trade merge risk for
   integration risk at the worst point.
3. T9 (docs + 1.7.0 bump) after T6/T7.

Children get: the spec + plan paths, their task text verbatim, the file
boundary, and the rule that prompts never reach logs / `recover_poisoned` /
`rg`-not-`grep` conventions. I read only the lines their reports cite (no
redoing their work), but the merge gate is non-negotiable.

**Sequential core:** within ws-core, T3 → T4 → T5 stays strictly ordered
(shared trait surface). Everything else above parallelizes; if a child stalls
or its boundary is violated, fall back to sequential in-task-order.

If only one writer-per-worktree rule forces a choice: ws-core is the long
pole and starts first; ws-status/ws-sweep can also be picked up by the main
session later without rework.

## Resolved open questions (from spec)

- `QueueItemStatus::GRADING` mirror → **yes** (decision 4).
- Sweep threshold → **30 min** (decision 6 — deviation from spec's 1 h,
  flagged above for review).
- Phase B output → **unchanged** (decision 7).