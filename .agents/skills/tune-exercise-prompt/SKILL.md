---
name: tune-exercise-prompt
description: Use when the user reports unwanted agent behavior in benchmark runs (re-running tests, summarizing work, giving up early, referencing skip annotations) and wants the exercise prompt adjusted, or asks to remove a prompt feature.
---

# Tune Exercise Prompt

The agent execution instructions live in `benchmark-web/resources/prompt.md` — the single source,
embedded via `include_str!` into both the pi (`crates/benchmark-core/src/agent/pi.rs`) and claude
(`crates/benchmark-core/src/agent/claude.rs`) agent prompts. Changes there apply to ALL agents
with no Rust code change.

## How It Works

1. Locate the instruction: search `benchmark-web/resources/prompt.md` first; ALSO check for
   hardcoded additions appended in `crates/benchmark-core/src/agent/pi.rs` (e.g. `<important>`
   notes) which override prompt.md and must be removed consistently.
2. Make the minimal edit; keep prompt.md and any hardcoded notes consistent.
3. Grep the tests for references to the removed/changed text — the skip-annotation patchers live
   in `crates/benchmark-core/src/agent/test_patches.rs` — and update any that assert it.
4. `cargo check` (or `cargo build`) to confirm it compiles.
5. Report exactly what changed and where; commit only when the user approves.

## Notes

- Redundant instructions cause runaway behavior: the harness already strips skip annotations
  (`run_replace_xtest`, `run_remove_ignore_annotations`, `run_remove_disabled_annotations` in
  `test_patches.rs`) before the agent runs, so agent-side skipped-test checks only trigger extra
  re-runs.
- A prompt change alters what every agent is asked to do — that is a product change, not a
  refactor: say so in the commit/PR, and batch it with other pending prompt changes when a
  release is in flight (Forgejo CI is slow).
