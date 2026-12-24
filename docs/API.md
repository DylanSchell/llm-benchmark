# Web API

The HTTP surface of `llm-benchmark web`. Everything here is derived from the router in
`benchmark-web/src/routes/` — the `.route(…)` calls are the source of truth, and the route
index below is a 1:1 mirror of them. If the two ever disagree, the code wins and this file
is the bug.

## Running the server

```bash
llm-benchmark web                      # 0.0.0.0:8081
llm-benchmark web --port 8088          # explicit port
```

Port precedence: `--port` → `SERVER_PORT` → `server.port` in `config.yaml` → `8081`. The
server binds `0.0.0.0` and there is **no authentication**: anyone who can reach the port can
schedule runs and read results. Bind it to a trusted network, or put it behind a proxy that
authenticates.

## Two kinds of route

| Kind | Path shape | Returns |
|---|---|---|
| Pages | `/`, `/run`, `/run-aoc`, `/results`, `/scoring`, `/compare`, `/benchmark/{id}` | Server-rendered HTML (`templates/*.tera`, embedded in the binary) |
| JSON APIs | `/api/…`, plus `/results/api/…` | `application/json` |
| HTML fragments | `/recent-results-fragment`, `/results/table-fragment` | JSON bodies rendered into the page by HTMX |

The dashboard is HTMX-driven: the fragments above return JSON that the page inserts, so they
are documented here alongside the `/api/` routes rather than being treated as private.

## Route index

Every route, in router order.

### Pages

| Method | Path | Handler | Purpose |
|---|---|---|---|
| GET | `/` | `dashboard` | Dashboard: recent results, active runs |
| GET | `/run` | `run_form` | Form to schedule benchmark runs |
| GET | `/run-aoc` | `run_aoc_form` | Form to schedule Advent of Code 2015 runs |
| GET | `/run-sweb` | `run_sweb_form` | Form to schedule SWE-bench Lite runs |
| GET | `/mmlu` | `mmlu_dashboard` | MMLU accuracy ranking: models ranked by accuracy over distinct completed questions, Wilson 95% CI, 100-question eligibility floor |
| GET | `/run/mmlu` | `run_mmlu_form` | Form to schedule MMLU runs |
| GET | `/gpqa` | `qa_dashboard` | GPQA Diamond accuracy ranking: accuracy over distinct completed questions, Wilson 95% CI, per-domain breakdown (Biology/Chemistry/Physics), 100-question eligibility floor |
| GET | `/run/gpqa` | `run_gpqa_form` | Form to schedule GPQA runs |
| GET | `/mmlupro` | `mmlupro_dashboard` | MMLU-Pro accuracy ranking: accuracy over distinct completed questions, Wilson 95% CI, per-category breakdown (14 categories), 100-question eligibility floor |
| GET | `/run/mmlupro` | `run_mmlupro_form` | Form to schedule MMLU-Pro runs |
| GET | `/aime` | `aime_dashboard` | AIME accuracy ranking: accuracy over distinct completed problems, Wilson 95% CI overall and per competition year, 100-question eligibility floor |
| GET | `/run/aime` | `run_aime_form` | Form to schedule AIME runs |
| GET | `/benchmark/{id}` | `view_benchmark` | Live view of one session, including its SSE stream |
| GET | `/test` | `test_page` | Test/scratch page |
| GET | `/results` | `results_page` | Results browser. Paginated (200 rows/page, `?page=`) and sorted server-side (`?sort=timestamp\|agent\|model\|category\|language\|exercise\|duration\|model_time\|tool_time\|grading\|success\|tokens\|tps&order=asc\|desc`); sort and pagination links preserve the active filters |
| GET | `/scoring` | `scoring_dashboard` | Model scoring dashboard: flawless models ranked first, then composite score. `?category=exercism|aoc2015|sweb` selects the category (default `exercism`) |
| GET | `/compare` | `compare_page` | Compare two agent–model combinations (`?a=&b=&metric=wall|model|tool|tokens|turns|toolcalls&category=exercism|aoc2015|sweb`). `speed` is accepted as the legacy wall-time alias. Categories never mix: the default Exercism view excludes AoC 2015 and SWE-bench Lite results, and the `aoc2015`/`sweb` views keep only their own category |
| GET | `/exercise-detail` | `exercise_detail` | Exercise detail (legacy) |
| GET | `/results/{agent}/{model}/{lang}/{ex}` | `result_detail_page` | One result, full detail |
| GET | `/results/{agent}/{model}/{lang}/{ex}/trace` | `result_detail_trace` | The agent trace for one result |

`{agent}` and `{model}` are separate path segments, e.g. `pi/qwen3-coder`. A model label
containing `/` is percent-encoded as one segment (`pi/desktop%2Fsplash-qwen4-35b`); Axum decodes
it back to the original model string. The on-disk directory is sanitised (`{agent}-{model}` with
`/` replaced by `-`), so the URL never exposes or depends on a nested directory.

### Benchmark sessions

| Method | Path | Handler | Returns |
|---|---|---|---|
| GET | `/api/benchmark/{id}/status` | `get_status` | `StatusResponse` |
| GET | `/api/benchmark/{id}/stream` | `stream_output` | Server-sent events (below) |
| POST | `/api/benchmark/{id}/cancel` | `cancel_benchmark` | `CancelResponse` |
| GET | `/api/active-runs` | `get_active_runs` | `{"count": 2}` |
| GET | `/api/active-sessions` | `get_active_sessions` | `{"sessions": […]}` |
| GET | `/api/models` | `fetch_models_endpoint` | `["gpt-oss-20b", …]` |
| GET | `/api/dashboard/completeness` | `get_completeness` | `{"total_exercises": 225, "complete_keys": […]}` |

### Queue

| Method | Path | Handler | Purpose |
|---|---|---|---|
| GET | `/api/benchmark/queue` | `get_queue` | `QueueResponse`: one **page** of queue items plus pending/running/grading/completed/failed/cancelled counts, `active_workers`, `parallelism_limit`, and the pagination keys `page`, `per_page`, `total`, `total_pages` (query params below) |
| POST | `/api/benchmark/queue/schedule` | `schedule_batch` | Schedule a batch; body is a form **or** JSON (below) |
| POST | `/api/benchmark/queue/cancel/{id}` | `cancel_queue_item` | Cancel one pending/running item |
| POST | `/api/benchmark/queue/clear` | `clear_pending_queue` | Drop pending items |
| POST | `/api/benchmark/queue/clear-terminal` | `clear_completed_and_cancelled` | Drop finished items |
| POST | `/api/benchmark/queue/retry/{id}` | `retry_queue_item` | Re-queue a failed item |
| POST | `/api/benchmark/queue/retry-failed` | `retry_failed_queue` | Re-queue **every** failed item (any category): `{"status": "retried", "count": N}` |
| POST | `/api/benchmark/queue/remove-failed` | `remove_failed_queue` | Remove **every** failed item from the queue: `{"status": "removed", "count": N}` |

`GET /api/benchmark/queue` accepts three query params:

| Param | Meaning |
|---|---|
| `status` | Exact `SCREAMING_CASE` status — `PENDING`, `RUNNING`, `GRADING`, `COMPLETED`, `FAILED`, `CANCELLED`; absent or unknown → no filter (all items). The per-status counts in the response are always **global** (all items), never the filtered set. |
| `page` | 1-based page number; absent/0/unparsable → 1; beyond the last page → clamped to the last page. |
| `per_page` | Items per page; absent/unparsable or outside 1..=500 → 50. |

Items keep queue-insertion order (never re-sorted). The filter applies first,
then the filtered set is paged: `total` is the count **after** filtering,
`total_pages` is `ceil(total / per_page)` (0 when the filtered set is empty),
and the response echoes the clamped `page`/`per_page` (an empty queue echoes
page 1).

> **Default change:** `GET /api/benchmark/queue` with no params now returns
> page 1 of 50 items, not the whole list — QA batches grow the queue to
> thousands of items (a MMLU-Pro batch is 12,032), and the dashboard used to
> render and poll the full list. Use `total`/`total_pages` to page through,
> or `per_page` (up to 500) to bound the payload; the dashboard sends its
> status filter explicitly.

`POST /api/benchmark/queue/retry-failed` re-queues every FAILED item
regardless of category or saved results — for QA categories this is the
queue's retry path and bypasses the scheduler's any-result skip. Each item is
reset to PENDING in place (no duplicate queue entries). `POST
/api/benchmark/queue/remove-failed` is permanent for the queue view: result
files on disk are untouched, and a later schedule can still re-queue a failed
question that has no saved result (the QA scheduler skips only questions
**with** a result).

### Exercises

| Method | Path | Handler | Returns |
|---|---|---|---|
| GET | `/api/exercises` | `get_exercises` | `{"java": ["series", …], "python": […], …}` |
| GET | `/api/languages` | `get_languages` | `["cpp", "go", "java", …]` |
| GET | `/api/exercises/{language}` | `get_exercises_for_language` | `["series", …]` |

These read the exercise set embedded in the binary, not the filesystem.

### Advent of Code 2015

| Method | Path | Handler | Returns |
|---|---|---|---|
| GET | `/run-aoc` | `run_aoc_form` | AoC run form (page) |
| GET | `/api/aoc/days` | `get_aoc_days` | `[1,2,…,25]` |
| POST | `/api/aoc/validate` | `validate_answer` | `{correct, matched_part, message}` |
| POST | `/api/aoc/queue/schedule` | `schedule_aoc` | `{status, count, items}` |

`/api/aoc/validate` regenerates the exact input the agent was given (deterministic
from `(user, year, day)`), solves it with the vendored solver, and reports whether
the submitted answer matches part 1 or part 2. It is the only surface the agent
has for checking its progress — it never sees the generator or the solver.

`/api/aoc/queue/schedule` accepts a form with `agent`, `model`, `thinking_level`,
`days` (repeated, or empty for all), `user` (seed, default `benchmark`) and
`retry`. One queue item is created per selected day. With `retry=false`, days that
already have a successful result under `results/{agent}-{model}/aoc2015/` are skipped
(the same semantics the Exercism schedule has always had); `retry=true` re-runs all.

### SWE-bench Lite

| Method | Path | Handler | Returns |
|---|---|---|---|
| GET | `/run-sweb` | `run_sweb_form` | SWE-bench Lite run form (page) |
| GET | `/api/sweb/instances` | `get_sweb_instances` | `["astropy__astropy-6938", …]` (the embedded 323-instance bundle) |
| POST | `/api/sweb/queue/schedule` | `schedule_sweb` | `{status, count, items, limit}` |

`/api/sweb/queue/schedule` accepts a form with `agent`, `model`, `thinking_level`,
`instances` (repeated; at least one required), `limit` and `retry`. One queue item
is created per instance, with `category = sweb` and `language = python`. The
optional `limit` is a batch size: when set (a positive integer), only the FIRST N
checked instances (in form/list order) are submitted; a value above the selection
length clamps to whatever was checked, and blank submits all checked instances.
The success-only skip behavior below is unchanged — the limit is applied first, then
the existing skip rules. The response `limit` key reports the validated limit
(null when blank/absent); `count` reflects the post-limit, post-skip queued
count. With `retry=false`,
instances that already have a successful result under `results/{agent}-{model}/sweb/`
are skipped (the same semantics the Exercism schedule has always had); `retry=true`
re-runs all. Each run executes in its
own per-instance task image (`registry.schell.io/sweb.eval.arm64.<iid>:latest` in the
cluster; a bare image name locally), lets the agent edit `/testbed`, runs the official
`eval.sh` and grades its output. Results land under
`results/{agent}-{model}/sweb/result_{agent}_python_{instance}.json`.

### MMLU

| Method | Path | Handler | Returns |
|---|---|---|---|
| GET | `/mmlu` | `mmlu_dashboard` | MMLU accuracy ranking page |
| GET | `/api/mmlu-ranking` | `get_mmlu_ranking` | `MmluRankingResponse` (below) |
| GET | `/run/mmlu` | `run_mmlu_form` | MMLU run form (page) |
| POST | `/api/mmlu/queue/schedule` | `schedule_mmlu` | `{status, count, seed, parallelism, thinking_level, items}` |

MMLU questions are answered by direct host-side chat-completions calls against the model under test — no agent,
no Docker/sandbox — and graded inline against the frozen answer key. Scheduling draws `n` questions from the
embedded test pool with a seeded stratified sample and queues one item per question (`agent = direct`,
`category = mmlu`, `language = <subject>`, `exercise = <question_id>`).

`/api/mmlu/queue/schedule` accepts a form **or** JSON body:

| Field | Type | Notes |
|---|---|---|
| `model` | string | Required. The model under test — the only question-set selector; there is no agent selector |
| `n` | int, optional | Default `50`. Must be `1`..= the embedded test-pool size (14,042); above the pool a hand-crafted payload cannot smuggle in duplicates |
| `shots` | int, optional | Default `0`. Exactly `0` (zero-shot) or `5` (five-shot, dev-split exemplars) — no other value is accepted or clamped |
| `seed` | string, optional | Blank generates and records a fresh one; anything else must parse as a number |
| `parallelism` | string, optional | Blank (or absent) inherits the global queue parallelism; a number in `1..=64` runs the batch under its own batch-scoped semaphore, which may exceed the global limit |
| `thinking_level` | string, optional | Reasoning-effort level (issue #44): blank (or absent) leaves every request byte-identical to a run without the field; one of `off`, `minimal`, `low`, `medium`, `high`, `xhigh` (trimmed) otherwise — anything else is an HTTP 400 naming the field and the accepted values. The level is recorded on every queue item and sent to the serving side as `reasoning_effort` |
| `retry` | bool, optional | `false` (default) skips questions that already have a saved result — graded correct OR wrong (in QA categories a transport/infra failure saves no file, so "result file exists" means the question was answered) — or a pending queue item; `true` re-runs them |

The success response is `{"status": "scheduled", "count": N, "seed": …, "parallelism": …, "thinking_level": …, "items": […]}`.
It always reports the `seed` the draw used — generated when the form left it blank — even when every question was
skipped and `items` is empty, so a scheduled run can be reproduced or audited from it alone; `thinking_level`
echoes the level in effect (`null` = no level). Validation errors return `{"status": "error", "error": "…"}` with
an HTTP 200, naming the field and the accepted values — except an invalid `thinking_level`, which answers with a
real HTTP 400 (the same error shape).

`/api/mmlu-ranking` returns `{models, min_questions, ranked_count, insufficient_count}`; each model row carries
`questions` (distinct completed questions — the ranking denominator), `correct`, `accuracy`, the Wilson 95%
`ci_lower`/`ci_upper`, `eligible`, `rank`, and a per-subject `subjects` breakdown. Ranking semantics: only
`mmlu`-category results participate; a question a model ran more than once counts once and the **newest saved
run wins** (correctness and duration never decide); results explicitly marked ungraded (`mmlu_graded = false`)
are excluded; a model needs `min_questions` (100) distinct completed questions to be ranked at all — below the
floor it is listed with `eligible: false` and `rank: null` ("insufficient data"). Rank order is accuracy
descending, then question count descending, then model name. MMLU stays out of `/scoring` and `/compare`.

### QA benchmark categories (GPQA Diamond, MMLU-Pro, AIME)

Three further correctness-only categories join MMLU on the same direct path: **GPQA Diamond** (198
graduate-level multiple-choice questions, A–D), **MMLU-Pro** (12,032 questions over 14 categories, 3–10
options) and **AIME 1983–2025** (1,020 competition-math problems with integer answers). Like MMLU they are
answered by direct host-side chat-completions calls — no agent, no Docker/sandbox — under the synthetic
`direct` agent (`agent = direct`, results under `results/direct-{model}/{category}/`), graded inline and
deterministically, and excluded from `/scoring` and `/compare` (the `AgentResult::is_qa()` exclusion, a
strict superset of MMLU's old one). Their serde category strings are `gpqa` / `mmlupro` / `aime`; the
lenient parser also accepts the parse-only aliases `gpqa-diamond`, `mmlu-pro` and `mmlu_pro`.

| Method | Path | Handler | Returns |
|---|---|---|---|
| GET | `/gpqa` | `qa_dashboard` | GPQA Diamond accuracy ranking page |
| GET | `/api/gpqa-ranking` | `get_gpqa_ranking` | `GpqaRankingResponse` (below) |
| GET | `/run/gpqa` | `run_gpqa_form` | GPQA run form (page) |
| POST | `/api/gpqa/queue/schedule` | `schedule_gpqa` | `{status, count, n, parallelism, thinking_level, items}` |
| GET | `/mmlupro` | `mmlupro_dashboard` | MMLU-Pro accuracy ranking page |
| GET | `/api/mmlupro-ranking` | `get_mmlupro_ranking` | `MmluProRankingResponse` (below) |
| GET | `/run/mmlupro` | `run_mmlupro_form` | MMLU-Pro run form (page) |
| POST | `/api/mmlupro/queue/schedule` | `schedule_mmlupro` | `{status, count, shots, sample_n, parallelism, thinking_level, items}` |
| GET | `/aime` | `aime_dashboard` | AIME accuracy ranking page |
| GET | `/api/aime-ranking` | `get_aime_ranking` | `AimeRankingResponse` (below) |
| GET | `/run/aime` | `run_aime_form` | AIME run form (page) |
| POST | `/api/aime/queue/schedule` | `schedule_aime` | `{status, count, years, n, parallelism, thinking_level, items}` |

The schedule endpoints accept a form **or** JSON body with `model` (required — the only question-set
selector; there is no agent selector), an optional `parallelism` override (blank or absent
inherits the global queue parallelism; a number in `1..=64` runs the batch under its own batch-scoped
semaphore, which may exceed the global limit) and `retry` (`false`, the default, skips questions that
already have a saved result — graded correct OR wrong: in QA categories a transport/infra failure saves
no result file, so "result file exists" means exactly "the question was answered", and a wrong answer is
a valid measurement that still counts in the ranking — or a pending queue item; `true` re-runs them).
All four QA schedule endpoints (MMLU included) also accept the optional **`thinking_level`** field
(issue #44) — the same semantics as MMLU's row above: blank (or absent) leaves every request
byte-identical to a run without the field; one of `off`, `minimal`, `low`, `medium`, `high`, `xhigh`
(trimmed) is recorded on every queue item, echoed in the response (`null` = no level), and sent to the
serving side as `reasoning_effort`; anything else is an HTTP 400 naming the field and the accepted
values. Per category:

- `/api/gpqa/queue/schedule` accepts an optional **`n`** form field: blank (or absent) schedules the
  FULL embedded pool (198); a whole number `n` schedules a stratified sample of `n` questions spanning
  the three domains (Biology / Chemistry / Physics) at a fixed seed, so the same `n` always draws the
  same subset (reproducible across runs and processes). `0` and unparsable values are rejected with a
  field-naming error; `n` above the pool size is rejected, naming the computed pool size (not clamped).
  The response echoes the resolved selection (`n`, `null` = the full pool). There is no shots and no
  seed: the choice shuffle is frozen at build time (pinned in `qa.lock.yaml`), so the response carries
  no seed key.
- `/api/mmlupro/queue/schedule` additionally accepts a `shots` field — exactly `0` (zero-shot CoT) or `5`
  (five-shot CoT with the question's category's validation-split exemplars); no other value is accepted or
  clamped, and the default is `5` — and the optional stratified batch size **`sample_n`**: a form-body
  field (blank or absent = the FULL embedded pool; a whole number `n` schedules a stratified sample of
  `n` questions spanning the 14 categories at a fixed seed, so the same `sample_n` always draws the same
  subset — clamped to the pool size per the sampler's contract). The pre-existing **`?sample_n=N`** query
  parameter keeps working for API compatibility: a form-body `sample_n` key — even a blank one — takes
  precedence; the query parameter is used only when the body key is absent. Malformed values get the
  endpoint's JSON error. The response echoes the resolved selection (`sample_n`, `null` = the full pool).
- `/api/aime/queue/schedule` accepts an optional **`n`** form field (same semantics as GPQA's: blank =
  the FULL pool; a whole number draws a stratified sample across the competition years at a fixed seed;
  `0`/unparsable/above-pool are field-naming errors, above-pool naming the computed pool size) and the
  optional **`?years=YYYY,YYYY`** query parameter:
  absent (or blank) applies no year filter; a
  comma-separated list of 4-digit competition years restricts the pool to the problems in those years — a
  pure membership filter over the pool's deterministic order; a year not in the pool contributes nothing.
  When BOTH are given the years filter applies FIRST and the stratified sample is drawn from the
  filtered pool. The response echoes both selections (`years` and `n`, `null` each = the full pool / no
  sampling). The year subset is API-only — the run form deliberately has no year selector.

As for MMLU, validation errors return `{"status": "error", "error": "…"}` with an HTTP 200, naming the
field and the accepted values — except an invalid `thinking_level`, which answers with a real HTTP 400;
none of the three success responses carries a `seed` key (no QA category has a runtime seed).

The three ranking APIs return `{models, min_questions, ranked_count, insufficient_count}` with the same
semantics as `/api/mmlu-ranking`: only the category's own results participate; a question a model ran more
than once counts once and the newest saved run wins; results explicitly marked ungraded (`qa_graded =
false`) are excluded; a model needs `min_questions` (100) distinct completed questions to be ranked at
all. Each model row carries `questions`, `correct`, `accuracy`, the Wilson 95% `ci_lower`/`ci_upper`,
`eligible`, `rank`, and a per-group breakdown: GPQA `domains` (Biology/Chemistry/Physics — point estimates
only), MMLU-Pro `categories` (the 14 categories, each row with its own Wilson 95% CI) and AIME `years`
(each year row with its own Wilson 95% CI, since a year holds only 12–30 problems). The pages also carry
the dataset provenance/attribution notes: GPQA's choice-order provenance (the build-time-frozen shuffle
seed; the dataset itself is CC-BY-4.0 data, recorded in `qa.lock.yaml`), MMLU-Pro's MIT license with the
binding **stemez attribution caveat** surfaced distinctly on the page (the stemez bucket — 4,083 of the
12,032 questions — originates from the STEMZ collection), and AIME's MAA/AoPS copyright (**research/
internal use only, not for redistribution**).

### Results

| Method | Path | Handler | Returns |
|---|---|---|---|
| POST | `/api/results/refresh` | `refresh` | `{"message": …, "loaded": 13721}` — re-scans the results directory |
| GET | `/api/results/loading-status` | `get_loading_status` | `{"loaded": true, "result_count": 13721}` |
| GET | `/api/individual-results` | `get_individual_results` | `{"results": […], "total": N}` |
| GET | `/recent-results-fragment` | `recent_results_fragment` | `{"results": […]}` |
| GET | `/results/api/results` | `get_results_api` | `ResultsTable`: `{"results": […], "total": N}` |
| GET | `/results/table-fragment` | `table_fragment` | Same shape, for HTMX |
| GET | `/results/api/stats` | `get_stats` | `Statistics` (below) |
| GET | `/results/api/{agent}/{lang}/{ex}` | `get_results_api_agent_lang_ex` | `[{…}]` |
| GET | `/results/{lang}/{ex}` | `get_results_by_lang_ex` | `[{…}]` |

`/results/api/results`, `/results/table-fragment` and `/api/individual-results` accept
`language`, `agent`, `model` and `exercise` filters; the table endpoints also accept
`quick_only`.

### Scoring

| Method | Path | Handler | Returns |
|---|---|---|---|
| GET | `/api/scored-results` | `get_scored_results` | `{"results": […], "total": N, "filters": {…}}` |
| GET | `/api/model-scores` | `get_model_scores` | `{"scores": […], "filters": {…}}` |

Both accept `language`, `agent`, `quick` and `category` filters. `category` is
`exercism` (default), `aoc2015`, or `sweb`; categories never mix. QA-category results (`mmlu`, `gpqa`,
`mmlupro`, `aime`) are excluded from every scoring view via `AgentResult::is_qa()` — correctness-only
benchmarks rank on their own accuracy pages instead. The expected-set
denominator is per category: the Exercism exercise set, the 25 AoC 2015 days, or the
323 SWE-bench Lite instances minus the known-broken `pyvista__pyvista-4315` (not graded).
`quick` is an Exercism subset and is ignored in the other categories. `/api/model-scores` returns models already in
rank order — `perfect: true` (every expected exercise passed) first, then `avg_composite_score`
descending — because ranking is tiered, `avg_composite_score` is comparable only within a tier. Model
speed and token scores are ratios to the best successful run of each exercise, measured on model time
(`model_time_ms`) with wall time as the fallback for old results. `total_duration` (seconds, with
`total_duration_formatted` for display) sums wall time over every attempt, failures included, unlike
those averages; `total_model_time`/`total_tool_time` and their formatted twins report the split.
`/api/scored-results` carries per-run `duration`/`duration_seconds`, `model_time`/`model_time_seconds`
and `tool_time`/`tool_time_seconds`. Results from other categories and the reference agent's
baselines are excluded — the reference calls no model and
is correct by construction, so scoring it would set the ratio every real model is measured against.
See [ARCHITECTURE.md](ARCHITECTURE.md#scoring-and-ranking).

### Metrics

| Method | Path | Handler | Returns |
|---|---|---|---|
| GET | `/metrics` | inline closure | Prometheus text format (`MetricsEngine::render()`) |

## `GET /api/benchmark/{id}/status`

```json
{
  "id": "1f0c…",
  "status": "RUNNING",
  "agent": "pi",
  "language": "java",
  "exercise": "series",
  "progress": 12.5,
  "completed_exercises": 3,
  "total_exercises": 24,
  "error_message": "…"
}
```

Both optional fields behave differently, and only `error_message` uses `skip_serializing_if`:
it is **absent** from the JSON unless the run failed, while `exercise` is always present and is
`null` when the session has no single exercise (an all-exercises run). `progress` is
`completed_exercises` as a percentage of `total_exercises`.

`status` is one of `PENDING`, `RUNNING`, `GRADING`, `COMPLETED`, `FAILED`, `CANCELLED`.
`GRADING` means the agent phase finished and verification (tests/eval + grading) is still running
in a detached task on the item's pod; the terminal transition (`COMPLETED`/`FAILED`/`CANCELLED`)
lands when the verdict is saved. Cancelling a GRADING session is allowed and kills the eval/test
run.

An unknown `{id}` returns **HTTP 200** with `{"error": "Session not found"}` — `get_status`
does not set a status code. Check for the `error` key rather than the HTTP status.

## `GET /api/benchmark/{id}/stream` — server-sent events

One stream per session, `data:` payloads are JSON. Events:

| `event:` | When | Payload |
|---|---|---|
| `session` | Once, immediately | Session metadata, so the page can render before the first output |
| `message` | Per line of agent output | The output line |
| `complete` | Once, at the end | Final session state |
| `error` | Instead of the above, when the session is unknown | `{"message": "Session not found"}` |

Each request takes a fresh subscriber from the session's broadcast channel, so several
browsers can watch the same run.

## `POST /api/benchmark/queue/schedule`

The body may be an HTML form (`application/x-www-form-urlencoded`) or JSON — the handler uses
a form extractor that accepts both, including a repeated `languages` field.

| Field | Type | Notes |
|---|---|---|
| `agent` | string | `reference`, `pi` or `claude` |
| `languages` | string or array | Repeated in a form, an array in JSON. Empty means every language |
| `model` | string | Ignored for `reference`, which always records itself as `reference` |
| `thinking_level` | string, optional | pi only: `off`, `minimal`, `low`, `medium`, `high`, `xhigh` |
| `exercise` | string, optional | Which exercise; meaning depends on `mode` |
| `mode` | string, optional | `single` (default), `all`, or `quick` |
| `retry` | bool, optional | Re-run exercises that already have a result |

```json
{"status": "scheduled", "count": 3, "items": [{"id": "…", "status": "PENDING", …}]}
```

## `POST /api/benchmark/{id}/cancel`

```json
{"status": "cancelled", "message": "Benchmark cancelled"}
```

## `/results/api/stats`

```json
{
  "total_runs": 12,
  "total_exercises": 2400,
  "successful_exercises": 2380,
  "success_rate": 99.17,
  "success_rate_formatted": "99.2%",
  "total_duration": 43200.0,
  "total_duration_formatted": "12h 0m 0s",
  "wall_clock_duration": 40000.0,
  "wall_clock_duration_formatted": "11h 6m 40s",
  "total_results": 2400,
  "successful_results": 2380,
  "language_stats": [{"…": "StatItem"}],
  "agent_stats": [{"…": "StatItem"}],
  "model_stats": [{"…": "StatItem"}]
}
```

## Conventions

- **No authentication, no CORS layer, no rate limiting, no API versioning.** The routes are
  exactly as listed; there is no `/api/v1`. This is a single-user dashboard, and the docs
  should not imply otherwise.
- **Errors are usually HTTP 200 with an error object in the body** (`{"error": …}`), because
  most handlers return `Json(…)` without setting a status. The exceptions are
  `result.rs`, which uses `404 NOT_FOUND`, and `queue.rs`, which uses `400 BAD_REQUEST`.
- **Unknown routes** fall through to the static-asset handler, so a typo returns the embedded
  stylesheet's `404`, not JSON.
- **Result payloads are `HashMap<String, String>`-shaped** in several endpoints (the columns
  the results table needs) rather than typed structs, so field sets follow the table's
  columns rather than a schema. `docs/RESULT_FORMAT.md` covers the underlying result files.

## Keeping this current

The route index is a mirror of these calls:

```bash
grep -n '\.route(\|\.nest(' benchmark-web/src/routes/*.rs
```

Response shapes are defined by the `Serialize` structs next to each handler in
`benchmark-web/src/routes/`, and by `benchmark-web/src/services/result_service.rs` for the
result-derived ones. The `docs/` set is checked by hand, not by CI.
