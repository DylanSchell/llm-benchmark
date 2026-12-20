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
| GET | `/api/benchmark/queue` | `get_queue` | `QueueResponse`: items plus pending/running/completed/failed/cancelled counts, `active_workers`, `parallelism_limit` |
| POST | `/api/benchmark/queue/schedule` | `schedule_batch` | Schedule a batch; body is a form **or** JSON (below) |
| POST | `/api/benchmark/queue/cancel/{id}` | `cancel_queue_item` | Cancel one pending/running item |
| POST | `/api/benchmark/queue/clear` | `clear_pending_queue` | Drop pending items |
| POST | `/api/benchmark/queue/clear-terminal` | `clear_completed_and_cancelled` | Drop finished items |
| POST | `/api/benchmark/queue/retry/{id}` | `retry_queue_item` | Re-queue a failed item |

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
| POST | `/api/sweb/queue/schedule` | `schedule_sweb` | `{status, count, items}` |

`/api/sweb/queue/schedule` accepts a form with `agent`, `model`, `thinking_level`,
`instances` (repeated; at least one required) and `retry`. One queue item is created
per instance, with `category = sweb` and `language = python`. With `retry=false`,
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
| POST | `/api/mmlu/queue/schedule` | `schedule_mmlu` | `{status, count, seed, parallelism, items}` |

MMLU questions are answered by direct host-side chat-completions calls against the model under test — no agent,
no Docker/sandbox — and graded inline against the frozen answer key. Scheduling draws `n` questions from the
embedded test pool with a seeded stratified sample and queues one item per question (`agent = direct`,
`category = mmlu`, `language = <subject>`, `exercise = <question_id>`).

`/api/mmlu/queue/schedule` accepts a form **or** JSON body:

| Field | Type | Notes |
|---|---|---|
| `model` | string | Required. The model under test — the only selector; there is no agent or thinking-level choice |
| `n` | int, optional | Default `50`. Must be `1`..= the embedded test-pool size (14,042); above the pool a hand-crafted payload cannot smuggle in duplicates |
| `shots` | int, optional | Default `0`. Exactly `0` (zero-shot) or `5` (five-shot, dev-split exemplars) — no other value is accepted or clamped |
| `seed` | string, optional | Blank generates and records a fresh one; anything else must parse as a number |
| `parallelism` | string, optional | Blank (or absent) inherits the global queue parallelism; a number in `1..=64` runs the batch under its own batch-scoped semaphore, which may exceed the global limit |
| `retry` | bool, optional | `false` (default) skips questions that already have a successful result or a pending queue item; `true` re-runs them |

The success response is `{"status": "scheduled", "count": N, "seed": …, "parallelism": …, "items": […]}`. It
always reports the `seed` the draw used — generated when the form left it blank — even when every question was
skipped and `items` is empty, so a scheduled run can be reproduced or audited from it alone. Validation errors
return `{"status": "error", "error": "…"}` with an HTTP 200, naming the field and the accepted values.

`/api/mmlu-ranking` returns `{models, min_questions, ranked_count, insufficient_count}`; each model row carries
`questions` (distinct completed questions — the ranking denominator), `correct`, `accuracy`, the Wilson 95%
`ci_lower`/`ci_upper`, `eligible`, `rank`, and a per-subject `subjects` breakdown. Ranking semantics: only
`mmlu`-category results participate; a question a model ran more than once counts once and the **newest saved
run wins** (correctness and duration never decide); results explicitly marked ungraded (`mmlu_graded = false`)
are excluded; a model needs `min_questions` (100) distinct completed questions to be ranked at all — below the
floor it is listed with `eligible: false` and `rank: null` ("insufficient data"). Rank order is accuracy
descending, then question count descending, then model name. MMLU stays out of `/scoring` and `/compare`.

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
`exercism` (default), `aoc2015`, or `sweb`; categories never mix. The expected-set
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
