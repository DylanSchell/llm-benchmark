# Spec: Overlap grading with the next exercise (grading overlap)

**Status:** Implemented 2026-12-19 — branch `feature/grading-overlap`, released as v1.7.0
**Branch:** `feature/grading-overlap` (off `main`)
**Related:** `AGENTS.md` (invariants), `docs/ARCHITECTURE.md` (data flow),
`docs/specs/swe-bench-lite.md` (category model), measurement below.

---

## Objective

Free the worker slot at **agent-phase end** and continue grading (post-agent
verification) in a **detached task on the same pod**, so the next exercise
starts immediately. The k8s scheduler places the new pod on another node
(default `LeastAllocated` scoring — verified; bench pods request `cpu:1`/
`mem:2Gi`, so scoring is meaningful), while grading burns CPU on the old pod.

**Measured motivation** (live pod logs, 2026-12-19, 79 completed SWE-bench
items, 5.29 h, parallelism=1, pi + splash-qwen4-35b):

| Phase | Total | Share | Per item |
|---|---|---|---|
| Agent run | 4.30 h | 81.3% | mean 3.3 min |
| Post-agent (trace + test/eval + grade) | 0.99 h | **18.7%** | mean 45s, p50 16s, p90 144s, max 261s |

Projection for the 323-instance Lite set at this mix: ~21.6 h → ~17.6 h wall,
**+23% throughput**; the saving scales linearly with run length. Grading time
is a property of the instance's test suite (matplotlib is the heavy tail), so
it holds across models.

**Success looks like:** the next item's `Starting queue item` log appears while
the previous item is still `GRADING`; long-run wall time drops by ≈ Σ grading.

## Scope

- **In:** polyglot (Exercism) and SWE-bench categories; `pi` and `reference`
  adapters.
- **Out:** `claude` adapter (unused in current runs; keeps the default,
  non-overlapped behavior); AoC (host-side validation is fast, no pod-resident
  grading); scoring (untouched — no score-comparability impact).
- **Correction recorded:** polyglot *does* have a post-agent phase — the test
  verification lives inside the adapter (`run_exercise_with_timeout`: agent run
  → `end_dt` capture → trace export → test command with un-disabled tests →
  result), not in `exercise_runner`. Initial analysis missed it; the user's
  observation was right.

## Settled decisions (operator, 2026-12-19)

1. **`RunStatus::GRADING`** new variant for items awaiting grading. The Java
   wire-compat blocker is gone: the `html_equality` suite was dropped
   (commit `8cf2752`). SCREAMING_CASE remains the wire format (stored results
   + dashboard read it verbatim); the clippy allows stay.
2. **No cap on concurrent grading tasks** + an observability counter. Rationale:
   grading makes zero LLM calls, so the `parallelism=1` endpoint-contention
   rationale does not apply to it; concurrency is **self-limiting by Little's
   law** — grading tasks arrive at the phase-A completion rate (the queue gate
   frees one slot per phase A, `active_workers ≤ parallelism`), so in-flight
   gradings ≈ G/T_A: ≈ 0.23 for pi runs (45s grading vs 3.3 min agents), ≈ 3
   on average for reference runs (fast phase A: pod creation + gold-patch
   application), spiking to ~G_max/T_A ≈ 17 during a matplotlib-eval stretch
   against warm-image phase A (~26 cpu/52Gi requested — fine on a mostly-idle
   cluster; a saturated cluster degrades to today's Pending behavior, never
   worse). A cap at `parallelism` would re-serialize exactly the case the
   overlap exists to fix — and for **reference runs, where grading IS the
   dominant phase**, any finite cap discards the win entirely (uncapped, the
   323-instance reference baseline drops from ~5.4 h serial to ~1.6 h: grading
   fully overlapped; cold-image runs self-throttle further since phase A is
   then image pull). The counter makes any of this observable, not assumed.
3. **Orphan-pod startup sweep included** in this batch — detached grading
   widens the crash-orphan window (pod outlives the process that held it;
   `Drop`-based cleanup cannot run).
4. **No new config keys.** Rollback = revert. (Threshold for the sweep is a
   documented constant.)

## Design

### Phase split

Each phased run yields one of:

- `PhaseOutcome::Pending(handle)` — agent phase done, grading owed. The handle
  carries everything phase B needs: the sandbox `Arc` (pod lifecycle: `Drop`
  deletes the job), work dir, exercise/instance identity, model, timing
  (`start`/`end_dt`/`duration_ms` — **unchanged semantics: benchmark time is
  the agent phase only**), agent exit status, cancellation token, results dir.
- `PhaseOutcome::Complete(AgentResult)` — nothing to grade (cancelled during
  the agent phase, or a path with no verification step); existing inline flow.

`Agent` trait (benchmark-types): new phased entry points with **default impls
that run the current monolithic flow**, so `claude` and any future adapter
keep working untouched; `pi` and `reference` override with the split. Phase B
is a method that consumes the handle and returns the final `AgentResult`
(trace export + test/eval run + grading + result build).

### Executor wiring (benchmark-web)

- `execute_single_exercise` / `execute_sweb` call the phased entry. On
  `Pending`: transition the session to `GRADING`, `tokio::spawn` phase B, and
  **return** — the queue worker releases its permit and `active_workers`
  decrements, so the next item starts immediately.
- The spawned task: run phase B → `save_result` (persister + ResultService
  cache, unchanged overwrite rules) → transition the session
  `GRADING → COMPLETED/FAILED` on the **manager's** copy (the session-copy
  caveat: status must be visible to the manager and SSE, not just the task's
  copy — same pattern the queue processor uses), `increment_completed`, emit
  the verdict summary line.
- Session copy semantics and where the transition lands (executor vs queue
  processor) are plan-phase details; the invariant is: exactly one terminal
  transition, visible on the manager's copy.

### Cancellation

- Cancel during phase A: unchanged — grading skipped, pod torn down, result
  `CANCELLED`.
- Cancel during `GRADING`: the token must reach phase B's test/eval run
  (sweb's `run_eval_and_grade` already takes it; **the polyglot test path must
  be verified/wired the same way**), the run is killed, the result is
  `CANCELLED`, the pod dies with the handle.

### Observability

- `AtomicUsize` grading counter; log grading start/finish **naming each item**
  with its verdict and duration (batch rule: every item named, never aggregate
  counts only).
- Dashboard: active-grading count in the page context (and the session list
  shows `GRADING` rows via the new status).
- **New result field:** `grading_duration_ms: Option<u64>` +
  `#[serde(default)]` — additive per the result-schema invariants; old files
  still deserialize, and the field lets us measure the polyglot test phase
  (unknown today — the current log window is sweb-only; Java gradle/maven
  compile+test may be a heavy tail too).

### Orphan sweep

- At startup, list benchmark-labelled Jobs/pods in the benchmark namespace
  (label contract to be confirmed from `cluster/job.rs` at plan time) and
  delete those **older than 1 h** (documented constant), logging each deletion
  with name + reason. Live runs are tracked in-process only, so after a crash
  every matching old job is by definition orphaned.
- Manual verification: kill the server mid-grading, restart, confirm the pod
  is swept and a fresh run schedules cleanly.

### Wire format and docs sync

- `RunStatus::GRADING` (+ serde round-trip test); whether `QueueItemStatus`
  mirrors it is a plan-phase decision (dashboard queue view shows item status —
  leaning yes).
- Sync: `docs/API.md` (new status value), dashboard templates, CHANGELOG,
  version bump **1.6.9 → 1.7.0** (additive wire variant + behavior change).
  Scoring is unaffected (it consumes verdicts, not run status — confirm at
  plan time).

## Commands

```bash
./build.sh lint                                        # rustfmt + clippy -D warnings
cargo test --workspace --lib --bins --tests --locked   # full suite (354 tests + new)
cargo build --release --workspace --locked             # release smoke (--help)
```

## Files expected to be touched

- `crates/benchmark-types/src/agent/mod.rs` — phased trait methods + defaults;
  `AgentResult.grading_duration_ms`
- `crates/benchmark-core/src/agent/pi.rs`, `.../reference.rs` — phase split
- `crates/benchmark-core/src/sweb_runner.rs` — phase B entry (if the split
  lands here rather than in the adapters)
- `benchmark-web/src/services/benchmark_executor.rs` — spawn + GRADING
- `benchmark-web/src/services/queue_processor.rs` / `session_manager.rs` —
  deferred terminal transitions
- `benchmark-web/src/models/status.rs` (+ possibly `queue_item.rs`)
- `benchmark-web/src/cluster/mod.rs` (or a new module) — startup sweep
- `docs/API.md`, `CHANGELOG.md`, `Cargo.toml` (version)

## Testing strategy

- **Unit:** phase split returns `Pending` with a complete handle; reference
  agent golden — phase B result equals the monolithic result byte-for-byte
  (the reference path is deterministic); `GRADING` serde round-trip; old real
  result files deserialize without `grading_duration_ms`; new files carry it.
- **Integration:** a test-double agent with a slow phase B → worker slot
  released while grading is in flight, next item starts, session goes
  `RUNNING → GRADING → terminal` exactly once, result saved exactly once.
- **Cancellation:** cancel during `GRADING` → eval/test killed, result
  `CANCELLED`, pod deleted.
- **Sweep:** stale labelled job deleted (named in the log), fresh kept;
  non-benchmark pods untouched.
- **Regression:** full suite green, `./build.sh lint` clean, templates render
  with a `GRADING` session.

## Boundaries

- **Always:** prompts never reach logs (phase B test/eval commands carry no
  prompt — verify at the docker/kube layer as today); `recover_poisoned` on
  shared locks; typed `thiserror` in libraries; every failing/skipped item
  named with path + reason (sweep, batch saves).
- **Ask first:** any new config key; anything touching scoring.
- **Never:** change `duration` semantics (benchmark time stays agent-phase
  only); change the result schema without backward-compatible deserialization;
  cap grading at `parallelism` (re-serializes the target case); let phase B
  run without the cancellation token.

## Success criteria

1. Log evidence on a real run: item N+1's `Starting queue item` precedes
   item N's grading completion; run wall time ≈ Σ(agent) + one final grading
   tail (expected ≥ +20% on long SWE-bench runs at parallelism=1). Reference
   baseline runs should show the larger effect (grading-dominant path:
   ~5.4 h → ~1.6 h projection for the 323-instance set); the grading counter
   should peak around G_max/T_A during heavy-eval stretches, not run away.
2. `grading_duration_ms` present on new results in both categories; the
   polyglot test-phase distribution measured from real results after deploy.
3. Server crash mid-grading → restart sweeps the orphan (manual test, logged).
4. Full suite + lint green; `docs/API.md`, CHANGELOG, version in sync.

## Open questions (plan-phase)

- `QueueItemStatus::GRADING` mirror — leaning yes (dashboard queue view).
- Sweep threshold 1 h — confirm against realistic queue cadence (items can sit
  QUEUED for hours; the sweep must only touch *running* benchmark jobs).
- Phase B output: keep current behavior (verdict summary in
  `result.output`; raw eval log not persisted) — no SSE streaming of eval
  output.