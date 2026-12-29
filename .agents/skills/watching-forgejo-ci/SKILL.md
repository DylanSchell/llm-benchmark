---
name: watching-forgejo-ci
description: Watch a Forgejo pull request's CI to a terminal state with watch_create_poll. Use when the user asks to monitor a PR, wait for CI, or be told when a build goes green or red — or whenever you are about to hand-write a watch poll script.
---

# Watching Forgejo CI

Do not hand-write the polling logic. Call the script:

```
.agents/skills/watching-forgejo-ci/scripts/watch-pr-ci.sh <pr-number>
```

It is written for `watch_create_poll` and knows how to talk to this instance's
Forgejo API.

```js
watch_create_poll({
  name: "pr31-ci",
  every_seconds: 90,
  max_events: 1,                    // one-shot: fire, then remove itself
  run: ".agents/skills/watching-forgejo-ci/scripts/watch-pr-ci.sh 31",
})
```

## The contract, and why it has been got wrong so many times

```
exit 0  ->  SILENCE.  Nothing is delivered.
exit 1  ->  NOTIFY.   This run's stdout is delivered.
```

A poll watch notifies **only** on a non-zero exit. So "tell me when CI finishes"
must exit 1 in **both** directions — all-green *and* any-failure.

The recurring bug is exiting 0 on success. The script then prints `ALL GREEN`,
the operator is told a watch is running, and the notification never arrives.
Silence on the happy path is not conservatism; it is the watch failing at its
only job.

## Never edit the script without running its self-test

```bash
.agents/skills/watching-forgejo-ci/scripts/watch-pr-ci.sh --self-test
```

Twelve cases, no network. The self-test calls the **same** `decide` function the
live path uses, so it exercises the shipped logic rather than a copy that can
drift — a test over a reimplementation proves nothing.

It has already caught two real defects, which is the argument for running it:

- `status: null` was treated as "in flight", so the watch would have polled
  silently forever.
- An apostrophe in a ruby comment (`don't`) terminated the enclosing single-quoted
  bash string and broke the script with a syntax error pointing at an innocent
  line. **Do not write apostrophes anywhere in the ruby block.**

## Failure modes worth remembering

These are not hypothetical; each one happened in this repo.

| Mistake | Consequence |
|---|---|
| `exit 0` on success | Green CI is invisible. The worst failure, because it looks like "nothing happened". |
| Reading the first list element | Selects the wrong item. An earlier check read `head -1` of a version list and reported "did not move" about the wrong family. |
| Too small an API `limit` | Finished runs scroll out of the window; the watch silently stops seeing them. Default is 25. |
| Letting an exception escape | An uncaught ruby exception exits 1, so an API blip becomes a notification with no content. Every failure path exits 0. |
| Trusting a watch you have not run | Asserting behavior you did not execute. Run the self-test, then one live invocation, before claiming it works. |
| Diagnosing a silent watch while CI looks green | Two things, in order: (1) the 90s poll interval — the watch is legitimately silent for up to one interval (+ script runtime) after CI completes, so green-with-silence inside that window is normal; (2) do NOT look for endpoint lag — the run and task records flip atomically (verified twice on PR #52: each run and its last task share the same `updated` second across both endpoints), so there is no lag to find. The watch log carries no per-line timestamps; never reconstruct poll timing from it. If the watch is still silent a full interval after CI went green, run the script once manually — it prints the current state directly. |

Diagnostics go to **stderr** — captured to the watch log, never delivered. Only
the report goes to stdout.

## Verify a new watch before relying on it

1. `--self-test` passes.
2. One live run against a PR that is already terminal → must exit 1 and print a report.
3. One live run against a PR with no runs → must exit 0.

If you cannot produce all three, do not tell the user a watch is running.

## Configuration

Environment overrides, all optional:

| Variable | Default |
|---|---|
| `FORGEJO_REPO` | `dylan/llm-benchmark` |
| `FORGEJO_BASE_URL` | `https://forgejo.schell.io` |
| `FORGEJO_TOKEN_HELPER` | `~/.pi/agent/credentials/forgejo-token.sh` |
| `FORGEJO_PAGE_LIMIT` | `25` |

The token comes from the helper's stdout, captured into a variable. It is never
placed in argv and never echoed — the helper's stdout *is* the credential.