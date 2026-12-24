# Result Format Documentation

This document describes the file formats used for storing benchmark results.

---

## Directory Structure

Results are stored in a hierarchical directory structure:

```
results/
└── {agent}-{model}/
    ├── result_{agent}_{language}_{exercise}.json   # Exercise result
    ├── trace_{language}_{exercise}.jsonl           # Agent trace (pi session log)
    ├── trace_{language}_{exercise}.html            # The same trace, rendered (pi only)
    └── log_pi_{language}_{exercise}.jsonl          # pi's own log files (pi only)
```

### Categories

Results belong to a **category** (`category` field on the result, default `polyglot`).
Non-default categories are namespaced under a subdirectory so they never collide with the
Exercism set:

```
results/{agent}-{model}/aoc2015/result_{agent}_aoc2015_day01.json
```

The AoC 2015 category stores one result per puzzle day (`day01` … `day25`), with
`language = "aoc2015"` and `exerciseName = "dayNN"`. The loader and reporter walk the
category subdirectory automatically.

The SWE-bench Lite category (`category = "sweb"`) stores one result per instance under its own
namespace:

```
results/{agent}-{model}/sweb/result_{agent}_python_{instance}.json
```

It uses `language = "python"` and `exerciseName = <instance_id>` (e.g. `psf__requests-3362`),
with `success = true` only when the agent completed and the graded verdict is `RESOLVED`
(`FAIL_TO_PASS` all pass, `PASS_TO_PASS` intact). `pyvista__pyvista-4315` is persisted with
`success = false` and an error noting it is not graded. Categories never mix: scoring and compare
select one category at a time, and the default Exercism view excludes AoC 2015 and SWE-bench Lite.

The MMLU category (`category = "mmlu"`) stores one result per question under its own namespace:

```
results/direct-{sanitized-model}/mmlu/result_direct_{subject}_{question_id}.json

For example, question `college_biology-0042` in subject `college_biology` is stored as
`result_direct_college_biology_college_biology-0042.json`.
```

MMLU runs bypass agents entirely, so the agent recorded on every item and result is `direct` (the directory is
`direct-{model}`). It uses `language = <subject>` (e.g. `college_biology`) and `exerciseName = <question_id>`
(e.g. `college_biology-0042`), with `success = true` only when the model's answer letter matches the frozen
answer key — an unparseable reply is graded wrong. The `output` field carries only the concise grading verdict
(`college_biology-0042: correct (B)`); neither the prompt nor the raw model reply is stored. The MMLU overwrite
rule differs from the Exercism one: the **newest** saved run always wins — regardless of correctness or
duration — and `attempts` increments on every overwrite, because the ranking reads a question's current state
from the latest graded run. MMLU is excluded from scoring and compare; it has its own ranking page (`/mmlu`).

The three further QA categories — GPQA Diamond (`category = "gpqa"`), MMLU-Pro (`category = "mmlupro"`)
and AIME (`category = "aime"`) — each store one result per question under their own namespace:

```
results/direct-{sanitized-model}/gpqa/result_direct_{domain}_{question_id}.json
results/direct-{sanitized-model}/mmlupro/result_direct_{category}_{question_id}.json
results/direct-{sanitized-model}/aime/result_direct_{year}_{problem_id}.json
```

Like MMLU they bypass agents entirely, so the agent recorded on every item and result is `direct` (the
directory is `direct-{model}`): questions are answered by direct host-side chat-completions calls — no
agent CLI, no Docker/sandbox — and graded inline and deterministically (the letter family for GPQA and
MMLU-Pro, the integer family for AIME; an unparseable reply is graded wrong). As with MMLU, `output`
carries only the concise grading verdict (`<question_id>: correct (LETTER)` and friends) — neither the
prompt nor the raw model reply is stored. The per-category `language`/`exerciseName` semantics:

- **GPQA Diamond** (198 questions, multiple-choice A–D): `language` is the question's **domain**
  (`Biology`, `Chemistry`, `Physics`) and `exerciseName` the question id (e.g. `genetics-001`). The
  choice order is shuffled once at build time under a frozen seed (pinned in `qa.lock.yaml`), so there
  is no runtime draw and no seed on the result.
- **MMLU-Pro** (12,032 questions, 3–10 options over 14 categories): `language` is the question's
  **category** (e.g. `biology`) and `exerciseName` the `question_id` (e.g. `3017`). The pool is the
  full pinned test split; nothing is drawn or shuffled at run time.
- **AIME** (1,020 integer-answer problems, years 1983–2025, AIME I/II sittings): `language` is the
  **year** (e.g. `2023`) and `exerciseName` the problem id (e.g. `2023-i01`).

The QA categories are excluded from scoring and compare (via `AgentResult::is_qa()`, which covers the
four QA categories `mmlu`/`gpqa`/`mmlupro`/`aime`); each has its own ranking page (`/gpqa`, `/mmlupro`,
`/aime`) with Wilson 95% confidence intervals. Their result fields are the additive `qa_*` family
described under [QA fields](#qa-fields-gpqa-mmlupro-aime).

### Example

```
results/pi-claude-sonnet-5/
├── result_pi_java_series.json
├── result_pi_python_hello-world.json
├── trace_java_series.jsonl
└── trace_java_series.html
```

---

## Result Directory Naming

Result directories are named `{agent}-{model}`:

- **agent**: `reference`, `pi` or `claude`
- **model**: the model label from `--model` or `model` in `config.yaml`. The reference agent always
  records `reference` here, because it does not call a model at all
- A model label containing `/` is sanitised in the directory name: `/` (and `\`, NUL/control
  characters, `..`) become `-`. For example `desktop/splash-qwen4-35b` is stored under
  `pi-desktop-splash-qwen4-35b/`, never a nested `pi-desktop/splash-qwen4-35b/` tree. The original
  label stays in the result JSON and in URLs.

### Examples

```
pi-claude-sonnet-5/       # pi against a Claude model
pi-qwen36-35b-a3b/        # pi against a local model
reference-reference/      # the reference baseline
```

There is no sequence number. Runs of the same agent-model pair share one directory and
accumulate results in it, which is why `attempts` exists and why `--retry` is a separate flag.

---

## Exercise Result JSON

Each exercise execution produces a `result_{agent}_{language}_{exercise}.json` file.

### Schema

Serialized from `AgentResult` (`crates/benchmark-types/src/agent/mod.rs`). A current record,
verbatim from a real run:

```json
{
  "attempts": 1,
  "cachedInputTokens": 0,
  "containerId": "bench-55b9aff1be2e",
  "duration": 4.915,
  "endTime": "2026-09-14T11:36:55.752601+00:00",
  "exerciseName": "series",
  "exitCode": 0,
  "input_tokens": 0,
  "language": "java",
  "model": "reference",
  "model_time_ms": 0,
  "tool_time_ms": 0,
  "output": "\n",
  "output_tokens": 0,
  "startTime": "2026-09-14T11:36:50.836231+00:00",
  "success": true,
  "trace": null,
  "uncachedInputTokens": 0
}
```

### Fields

| Field | Type | Notes |
|---|---|---|
| `exerciseName` | string | Exercise name, e.g. `series` |
| `language` | string | `java`, `python`, `go`, … |
| `success` | bool | Whether the test command exited 0 |
| `exitCode` | int | Exit code of the test command |
| `output` | string | Combined stdout/stderr |
| `duration` | float | Seconds. Stored internally as milliseconds, serialized as seconds |
| `startTime` / `endTime` | string | ISO 8601, e.g. `2026-09-14T11:36:50.836231+00:00` |
| `errorMessage` | string | **Absent entirely** when there is no error — not `null` |
| `containerId` | string | Container that ran it, e.g. `bench-55b9aff1be2e` |
| `attempts` | int | `1` on a first run; incremented by `--retry` |
| `model` | string | Model label, or `reference` for the reference agent |
| `trace` | string or null | Path to the trace file, when one was written |
| `input_tokens` | int | Prompt tokens consumed |
| `output_tokens` | int | Completion tokens produced |
| `cachedInputTokens` | int | Input tokens served from the provider's cache |
| `uncachedInputTokens` | int | Input tokens that were not cached |
| `model_time_ms` | int | Sum of assistant API-call durations from the trace, in milliseconds. `0` when no timing trace exists |
| `tool_time_ms` | int | Sum of tool-result execution durations from the trace, in milliseconds. `0` when no timing trace exists |

### Category and MMLU fields

The fields below are additive: every one has a serde `default`, so result files written before them (and the
legacy field aliases/defaults above — `exercise_name`/`exit_code`/`modelTimeMs`/`toolTimeMs`, epoch-second
timestamps) still deserialize unchanged. Nothing here is written on non-MMLU results.

| Field | Type | Notes |
|---|---|---|
| `category` | string | `"polyglot"` (default) for the Exercism set; also `"aoc2015"`, `"sweb"`, `"mmlu"`, `"gpqa"`, `"mmlupro"`, `"aime"`. Non-default categories are namespaced under their own subdirectory (see [Categories](#categories)). The lenient parser also accepts parse-only aliases — `"hendrycks"` for `"mmlu"`, `"gpqa-diamond"` for `"gpqa"`, `"mmlu-pro"`/`"mmlu_pro"` for `"mmlupro"` — which are never the serde wire format |
| `mmlu_seed` | int or absent | The seed the stratified draw that produced this question was recorded under, so a run is reproducible from the result alone. Absent on every result written before this field existed and on non-MMLU results |
| `mmlu_shots` | int or absent | Number of few-shot exemplars the prompt carried (`0` zero-shot, `5` five-shot). Absent as above |
| `mmlu_graded` | bool or absent | Whether this result carries a grading verdict: `true` for a graded answer (correct or graded wrong), `false` for a result explicitly marked ungraded. The MMLU ranking treats `false` as "no verdict" and excludes it; `null`/absent (legacy or non-MMLU) is not retroactively ungraded |

`attempts` behaves as documented above, with one MMLU difference: because the newest graded run is the model's
current state, an MMLU overwrite always replaces the stored result — even a wrong or slower one — and
`attempts` increments on every overwrite. The Exercism "never overwrite a success, faster-wins" retention rule
does not apply to the `mmlu` namespace.

The verdict is the only MMLU content that may leave the executor: `output` holds a concise correctness verdict
(`<question_id>: correct (LETTER)`, `<question_id>: wrong (answered X, expected Y)`, or an unparseable-reply
note), and no prompt or raw model reply is stored as the verdict — not in the result file, the session output,
or the logs.

### QA fields (gpqa, mmlupro, aime)

The additive counterparts of the MMLU fields for the three further QA categories. Every one is
`Option<T>` with a serde `default` and `skip_serializing_if = "Option::is_none"`, so result files
written before them — and every non-QA result — deserialize unchanged. MMLU keeps its own
`mmlu_graded`/`mmlu_shots`/`mmlu_seed` fields; these are not shared with it.

| Field | Type | Notes |
|---|---|---|
| `qa_graded` | bool or absent | Whether this result carries a grading verdict — the additive counterpart of `mmlu_graded`, same semantics: `true` for a graded answer (correct or graded wrong), `false` for a result explicitly marked ungraded (the ranking treats it as "no verdict" and excludes it), absent on non-QA results and on results written before the field existed |
| `qa_shots` | int or absent | Few-shot exemplars the prompt carried. MMLU-Pro records the shots mode the run used — `0` (zero-shot CoT) or `5` (five-shot CoT with the question's category's validation-split exemplars). GPQA and AIME always sample nothing and record `0` |
| `qa_seed` | int or absent | The seed a stratified draw was recorded under, the counterpart of `mmlu_seed`. No QA category records one today: nothing is drawn or shuffled at run time (GPQA's choice shuffle is frozen at build time, pinned in `qa.lock.yaml`), so every current result leaves this field absent |
| `qa_year` | int or absent | AIME only: the competition year the problem belongs to (1983–2025) |
| `qa_part` | string or absent | AIME only: the sitting the problem belongs to — `"AIME I"` or `"AIME II"` from 2000, `"single_sitting"` for the pre-2000 single-sitting years |
| `thinking_level` | string or absent | The reasoning-effort level the run was scheduled with (issue #44): one of `off`, `minimal`, `low`, `medium`, `high`, `xhigh`. A QA run sends the level to the serving side as `reasoning_effort`; a run that left the selector blank records nothing. Not QA-prefixed: a shared `AgentResult` field that the QA paths stamp today (agent-path results select their thinking level through the agent and do not stamp it), and result files written before the field existed deserialize unchanged |

Per category, on a graded result:

| Field | GPQA | MMLU-Pro | AIME |
|---|---|---|---|
| `qa_graded` | `true` | `true` | `true` |
| `qa_shots` | `0` | the run's shots mode (`0` or `5`) | `0` |
| `qa_seed` | absent | absent | absent |
| `qa_year` | absent | absent | the problem's year |
| `qa_part` | absent | absent | `"AIME I"` / `"AIME II"` / `"single_sitting"` |

### Timing fields

`model_time_ms` and `tool_time_ms` are extracted from `trace_{language}_{exercise}.jsonl`:

- assistant `message.durationMs` contributes to model time;
- `message.role == "toolResult"` `message.durationMs` contributes to tool time;
- older pi traces predate `durationMs`; the timestamp gap from the previous event is the fallback.

They are separate from `duration`: wall time includes setup, pi startup/shutdown, model calls, tool
calls and trace serialisation. Model time is the fair model-speed axis; tool time is the build/test
cost. Existing result files that predate these fields are backfilled by the dashboard loader from
their trace; new results persist the fields directly.

Things that have caught people out:

- **There is no `type` field and no `agent` field.** An earlier revision of this document
  claimed both. The agent is encoded in the directory (`pi-qwen3-coder/`) and the file name
  (`result_pi_java_series.json`).
- **The trace field is `trace`, not `traceFile`.**
- **Only `errorMessage` is omitted when empty.** `trace` is written as `null`; an older record
  may carry `""`.
- **The token fields mix naming conventions** — `input_tokens` and `output_tokens` but
  `cachedInputTokens` and `uncachedInputTokens` — because that is literally what the serde
  attributes say. Both spellings are accepted when reading.
- **Two generations of records exist on disk.** Current ones carry `containerId` and the token
  fields and use ISO 8601 timestamps; files written before those fields were added carry epoch
  seconds as numbers and omit them. `AgentResult` reads both: every field beyond the original
  set has a `default`, and `deserialize_timestamp` converts a number to RFC 3339 (treating a
  value over `1e12` as milliseconds). Anything you write yourself should do the same.

### Success Example

The record above is a success. The reference agent's `output` is often just a newline and its
token counts are zero, because it copies the reference solution rather than calling a model.

### Failure Example

An older-generation failure, verbatim — note the epoch timestamps and the absent
`containerId`/token fields:

```json
{
  "exerciseName": "matrix",
  "language": "go",
  "success": false,
  "exitCode": 2,
  "output": "\n# matrix [matrix.test]\n./matrix_test.go:280:17: cannot use New(\"1 2 3 10 11\\n4 5 6 11 12\") (value of type *Matrix) as type Matrix in assignment\nFAIL\tmatrix [build failed]\n",
  "duration": 95.093747,
  "startTime": 1777200670.546966,
  "endTime": 1777200765.640713,
  "errorMessage": "# matrix [matrix.test]\n./matrix_test.go:280:17: cannot use New(…) as type Matrix in assignment\nFAIL\tmatrix [build failed]\n",
  "trace": "",
  "model": "qwen36-35b-a3b-q4-q4kv-no-thinking",
  "attempts": 1
}
```

On a failure, `errorMessage` usually repeats the tail of `output` — the reporter prefers
`errorMessage` when present.

## Trace File Format (JSONL)

Written by agent runs. The file is the container's pi session log, copied out verbatim, so it is
**pi's own format**, not a benchmark invention. It is JSON Lines — one JSON object per line — and
it is a **tree, not a transcript**: every entry carries `id` and `parentId`, so a revised message
appends a new node instead of rewriting an old one. Version 3 is what the current runner writes.

The first line is always `session`:

```json
{"type":"session","version":3,"id":"019e2605-726e-70fb-9365-4d885efb33b5","timestamp":"2026-05-14T10:25:51.726Z","cwd":"/workspace"}
```

### Event types

| `type` | Fields | Meaning |
|---|---|---|
| `session` | `version`, `id`, `timestamp`, `cwd` | Once, first. `version` is the session-format version (currently `3`) |
| `model_change` | `id`, `parentId`, `timestamp`, `provider`, `modelId` | The model the session runs against |
| `thinking_level_change` | `id`, `parentId`, `timestamp`, `thinkingLevel` | pi's thinking level: `off`, `minimal`, `low`, `medium`, `high`, `xhigh` |
| `message` | `id`, `parentId`, `timestamp`, `message` | A user, assistant or tool-result turn. Assistant and `toolResult` messages carry `message.durationMs` in current pi versions |
| `custom` / `custom_message` | `id`, `parentId`, `timestamp`, … | Agent-specific extras |

Everything except `session` carries `id` and `parentId`; `parentId` is `null` only at the root of
a chain. Timestamps are **ISO 8601 strings** (`2026-05-14T10:25:51.765Z`), not epoch numbers.

### The `message` entry

It wraps a `{role, content}` object. `role` is one of `user`, `assistant` or `toolResult`, and
`content` is an array of typed parts:

```json
{"type":"message","id":"2cd3b56a","parentId":"07ef48a3","timestamp":"2026-05-14T10:25:51.765Z",
 "message":{"role":"assistant","content":[
   {"type":"text","text":"Let me list the files."},
   {"type":"toolCall","id":"XubtUWl2H9gqFKCZA1uVrMRWVzGkFdBY","name":"ls","arguments":{}}]}}
```

| Part `type` | Meaning |
|---|---|
| `text` | Natural language, from the user or the model |
| `toolCall` | A tool invocation: `id`, `name` (`ls`, `Read`, `Write`, …) and `arguments` |

### Reading a trace

```bash
# Every tool call, compact
jq -c 'select(.type=="message") | .message.content[]? | select(.type=="toolCall")' trace_java_series.jsonl

# Only the assistant's prose
jq -r 'select(.type=="message" and .message.role=="assistant")
       | .message.content[]? | select(.type=="text") | .text' trace_java_series.jsonl

# How many turns before the model stopped
jq -s '[.[] | select(.type=="message")] | length' trace_java_series.jsonl
```

To follow one branch, start at any entry and walk `parentId` back to the `session` line. Because
the log is append-only, two runs of the same exercise can be compared line by line — that is what
`compare` in the dashboard does.

**Note:** the reference agent writes no trace, so its `trace` field is `null` and the file is
absent. A trace exists only for agent runs.

## Aggregated Results

`llm-benchmark report` walks the results directory and writes one markdown file — `results.md` by
default, in the current directory:

```bash
llm-benchmark report --results-dir ../benchmark-results --output results.md
```

Both options have defaults (`--results-dir` is `../benchmark-results`, `--output` is `results.md`),
so a bare `llm-benchmark report` works from the repository root.

### Report Structure (`results.md`)

Every heading in the report is level 1; there is no nesting. Four groups of tables follow, in this
order:

| # | Heading | One row per | Sorted by |
| --- | --- | --- | --- |
| 1 | `# Benchmark Results Summary` | one results directory (`{agent}-{model}`) | result count, then success rate |
| 2 | `# Success rates per exercise` | one `{exercise}_{language}` | success rate |
| 3 | `# {benchmark}` (repeated) | one exercise within that benchmark | input order |
| 4 | `# {exercise}_{language}` (repeated) | one model that ran that exercise | duration, ascending |

```markdown
# Benchmark Results Summary

| Benchmark | Total Results | Success | Failed | Completion % | Total Duration | Input / Cached / Output |
|-----------|---------------|---------|--------|---------------|----------------|---------------------------|
| [pi-qwen36-35b-a3b-coding](#pi-qwen36-35b-a3b-coding) | 225 | 224 | 1 | 99.6% | 5h 33m 51s | 0 / 0 / 1.1M |

# Success rates per exercise

| Exercise | Total Results | Success | Failed | Completion % | Total Duration | Input / Cached / Output |
|----------|---------------|---------|--------|---------------|----------------|---------------------------|
| [proverb_python](#proverb_python) | 38 | 38 | 0 | 100.0% | 18m 8s | 0 / 0 / 0 |

# pi-qwen36-35b-a3b-coding

| Exercise | Success | Duration | Input / Cached / Output |
|----------|---------|----------|---------------------------|
| [say_javascript](#say_javascript) | ✅ | 17s | 0 / 0 / 1.1M |

# series_java

| Model | Success | Duration | Input / Cached / Output |
|-------|---------|----------|---------------------------|
| [pi-qwen36-35b-a3b-q4-no-thinking](#pi-qwen36-35b-a3b-q4-no-thinking) | ✅ | 18s | 0 / 0 / 0 |

*Generated by BenchmarkResultAnalyzer*
```

The example rows above are real, taken from a report over a full results directory. The one thing
not reproduced from a live file is the tokens column header: older reports show `Tokens` where the
current generator writes `Input / Cached / Output`.

**Details that are easy to get wrong:**

- **The token columns are uncached input / cached input / output,** despite the header reading
  `Input / Cached / Output` — the first value the generator passes is `uncachedInputTokens`. Values
  above 1000 are abbreviated to `K`/`M`/`G`.
- **The success markers are `✅` and `❌`, plus `⏰`.** `⏰` appears only in the per-benchmark tables,
  for a failure that ran at least 7199 s — just under the 2-hour timeout. The per-exercise tables
  use `✅`/`❌` only.
- **Names and anchors mangle `.` to `_` and `:` to `-`,** and every row links to its own anchor.
- **The report aggregates the whole results directory,** so one file mixes agents and models
  together. There is no per-agent report and no filtering option.
- **The footer is a leftover name.** `BenchmarkResultAnalyzer` is only a string the reporter writes;
  there is no such type in the codebase. The generator is the `benchmark-reporter` crate, which is
  what `llm-benchmark report` calls.
- **`results.md` is generated output and is gitignored,** not a source file.

---

## File Naming Conventions

| Pattern | Example | Description |
|---------|---------|-------------|
| `result_{agent}_{language}_{exercise}.json` | `result_pi_java_series.json` | Exercise execution result |
| `trace_{language}_{exercise}.jsonl` | `trace_java_series.jsonl` | Agent trace (pi session log) |
| `trace_{language}_{exercise}.html` | `trace_java_series.html` | The same trace, rendered |
| `log_pi_{language}_{exercise}.jsonl` | `log_pi_java_series.jsonl` | pi's own logs |

**Rules:**
- Agent: `reference`, `pi` or `claude` — in the result file name only, not the trace name
- Language: lowercase (`java`, `python`, `javascript`)
- Exercise: the upstream exercise name (`two-fer`, `hello-world`)
- Extensions: `.json` for results, `.jsonl` for traces and pi logs, `.html` for rendered traces

---

## Parsing Results

### jq Example

```bash
# One line per result
jq -r '"\\(.exerciseName)\\t\\(.language)\\t\\(.success)\\t\\(.duration)s"' results/*/result_*.json

# Everything that failed, with the reason
jq -r 'select(.success|not) | "\\(.exerciseName): \\(.errorMessage // "(no message)")"' results/*/result_*.json

# Token totals per model
jq -s 'group_by(.model) | map({model: .[0].model,
         input:  (map(.input_tokens)  | add),
         output: (map(.output_tokens) | add)})' results/*/result_*.json
```

The same thing in Rust, using the type from `benchmark-types`:

```rust
let text = std::fs::read_to_string(path)?;
let result: benchmark_types::agent::AgentResult = serde_json::from_str(&text)?;
if result.success {
    println!("{} passed in {:.1}s", result.exercise_name, result.duration_seconds());
} else if let Some(err) = &result.error_message {
    eprintln!("{} failed: {}", result.exercise_name, err);
}
```


### Python Example

```python
import json
from pathlib import Path

result_dir = Path("results/sonnet-1")

# Read exercise result
with open(result_dir / "result_java_two-fer.json") as f:
    result = json.load(f)

if result["success"]:
    print(f"✓ {result['exerciseName']} passed!")
else:
    print(f"✗ {result['exerciseName']} failed: {result['errorMessage']}")
```

### Parse Trace File

```python
import json

with open("results/pi-claude-sonnet-5/trace_java_series.jsonl") as f:
    for line in f:
        event = json.loads(line)
        if event["type"] != "message":
            continue
        msg = event["message"]
        for part in msg["content"]:
            if part["type"] == "toolCall":
                print(f"{msg['role']} called {part['name']} at {event['timestamp']}")
```

### Timestamps

Result records come in two generations, and both are read into the same struct:

| Generation | `startTime` / `endTime` on disk | After parsing |
|---|---|---|
| Current | ISO 8601 string: `"2026-09-14T11:36:50.836231+00:00"` | Unchanged |
| Older records | Epoch seconds as a number: `1777200670.546966` | Converted to RFC 3339 by `deserialize_timestamp` |

A number above `1e12` is treated as milliseconds. Anything reading these files directly should
handle both shapes rather than assuming one.

---



## Result Validation

### Validating a Complete Run

A complete benchmark run should have:

1. ✅ Result file for each exercise
2. ✅ Trace file for each exercise (if enabled)
3. ✅ No duplicate files
4. ✅ Consistent naming convention

### Validation Script

```bash
#!/bin/bash
# validate_results.sh

RESULTS_DIR="results/sonnet-1"
EXERCISES=("two-fer" "hello-world" "exercism")
LANGUAGES=("java" "python" "javascript")

for lang in "${LANGUAGES[@]}"; do
    for exercise in "${EXERCISES[@]}"; do
        result_file="$RESULTS_DIR/result_${lang}_${exercise}.json"
        trace_file="$RESULTS_DIR/trace_${lang}_${exercise}.jsonl"
        
        if [ ! -f "$result_file" ]; then
            echo "❌ Missing: $result_file"
        fi
        
        if [ ! -f "$trace_file" ]; then
            echo "⚠️  Missing trace: $trace_file"
        fi
    done
done

echo "Validation complete!"
```

---

## Migrating older result files

There is no directory migration to perform: older and newer records sit side by side in the same
directories and are read by the same struct. What differs is the record shape, described under
[Fields](#fields) and [Timestamps](#timestamps): newer files add `containerId`, `attempts` and the
token fields, and write ISO 8601 timestamps where the older ones wrote epoch seconds.
`AgentResult` gives every added field a default and normalizes numeric timestamps, so a directory
holding both generations needs no special handling.

---

## Related Documentation

- [Architecture Overview](ARCHITECTURE.md)
- [API Documentation](API.md)
- [Configuration Reference](CONFIGURATION.md)
- [Developer Guide](DEVELOPER.md)
