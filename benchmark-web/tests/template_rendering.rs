//! Template rendering tests to catch template errors before deployment.
//!
//! The templates come from the binary, not from the working directory, so this exercises
//! exactly what the server ships and passes from anywhere. Run with:
//! cargo test --test template_rendering

use benchmark_web::routes::TemplateEngine;

/// The production template set: embedded, with the server's own filters registered.
fn engine() -> TemplateEngine {
    TemplateEngine::from_embedded().expect("the embedded templates must load")
}

#[test]
fn test_dashboard_template_compiles() {
    let engine = engine();

    // Try to compile the dashboard template
    let result = engine.tera.get_template("dashboard.tera");
    assert!(
        result.is_ok(),
        "Dashboard template failed to load: {:?}",
        result.err()
    );
}

#[test]
fn test_run_template_compiles() {
    let engine = engine();

    let result = engine.tera.get_template("run.tera");
    assert!(
        result.is_ok(),
        "Run template failed to load: {:?}",
        result.err()
    );
}

#[test]
fn test_dashboard_renders_with_minimal_context() {
    use serde_json::json;
    let engine = engine();

    // Create minimal context that should render without errors
    let mut ctx = tera::Context::new();
    ctx.insert("title", &"Test");
    ctx.insert(
        "stats",
        &json!({
            "total_runs": 0,
            "total_exercises": 0,
            "successful_exercises": 0,
            "success_rate": 0.0,
            "language_stats": [],
            "agent_stats": [],
            "model_stats": []
        }),
    );
    ctx.insert("active_runs", &0);
    ctx.insert("active_sessions", &Vec::<serde_json::Value>::new());
    ctx.insert("queue_items", &Vec::<serde_json::Value>::new());
    ctx.insert("running_count", &0);
    ctx.insert("pending_count", &0);
    ctx.insert("completed_count", &0);
    ctx.insert("failed_count", &0);
    ctx.insert("cancelled_count", &0);
    ctx.insert("running_width", &"0.0");
    ctx.insert("pending_width", &"0.0");
    ctx.insert("completed_width", &"0.0");
    ctx.insert("failed_width", &"0.0");
    ctx.insert("cancelled_width", &"0.0");
    ctx.insert("grading_count", &0);
    ctx.insert("grading_width", &"0.0");
    ctx.insert("quick_bench", &false);
    // Pagination/filter context (the handler inserts these from the shared
    // paginate_queue helper): an empty queue is one page of zero items.
    ctx.insert("queue_page", &1usize);
    ctx.insert("queue_per_page", &50usize);
    ctx.insert("queue_total", &0usize);
    ctx.insert("queue_total_pages", &0usize);
    ctx.insert("queue_status", &"PENDING");

    let result = engine.tera.render("dashboard.tera", &ctx);
    assert!(
        result.is_ok(),
        "Dashboard template failed to render with minimal context: {:?}",
        result.err()
    );
}

#[test]
fn test_dashboard_renders_grading_session_and_item() {
    use serde_json::json;
    let engine = engine();

    // A session in GRADING (agent phase done, detached grading task running)
    // and a queue item in GRADING must both render with the distinct
    // `status-grading` badge class on both rendering paths: the
    // server-rendered markup and the JS badge logic in `buildQueueRowHTML`.
    let mut ctx = tera::Context::new();
    ctx.insert("title", &"Test");
    ctx.insert(
        "stats",
        &json!({
            "total_runs": 1,
            "total_exercises": 1,
            "successful_exercises": 0,
            "success_rate": 0.0,
            "language_stats": [],
            "agent_stats": [],
            "model_stats": []
        }),
    );
    ctx.insert("active_runs", &1);
    ctx.insert(
        "active_sessions",
        &json!([{
            "id": "sess-grading",
            "session_id": "sess-grading",
            "status": "GRADING",
            "agent_name": "pi",
            "language": "python",
            "exercise_name": "series",
            "completed_exercises": 0,
            "total_exercises": 1,
            "progress": 0.0,
            "started_at": "2026-12-19T00:00:00Z"
        }]),
    );
    ctx.insert(
        "queue_items",
        &json!([{
            "id": "item-grading",
            "status": "GRADING",
            "agent_name": "pi",
            "category": "polyglot",
            "language": "python",
            "exercise": "series",
            "model": "test-model"
        }]),
    );
    ctx.insert("running_count", &0);
    ctx.insert("pending_count", &0);
    ctx.insert("completed_count", &0);
    ctx.insert("failed_count", &0);
    ctx.insert("cancelled_count", &0);
    ctx.insert("running_width", &"0.0");
    ctx.insert("pending_width", &"0.0");
    ctx.insert("completed_width", &"0.0");
    ctx.insert("failed_width", &"0.0");
    ctx.insert("cancelled_width", &"0.0");
    ctx.insert("grading_count", &0);
    ctx.insert("grading_width", &"0.0");
    ctx.insert("grading_active", &2usize);
    ctx.insert("quick_bench", &false);
    // Pagination/filter context: one GRADING item is a single-item page of
    // the GRADING filter.
    ctx.insert("queue_page", &1usize);
    ctx.insert("queue_per_page", &50usize);
    ctx.insert("queue_total", &1usize);
    ctx.insert("queue_total_pages", &1usize);
    ctx.insert("queue_status", &"GRADING");

    let rendered = engine.tera.render("dashboard.tera", &ctx);
    assert!(
        rendered.is_ok(),
        "Dashboard template failed to render with a GRADING session/item: {:?}",
        rendered.err()
    );
    let html = rendered.unwrap();

    // The distinct badge class is present (server-rendered active-run row and
    // queue row both emit `status-grading`; the JS source carries the branch).
    assert!(
        html.contains("status-grading"),
        "GRADING badge class missing from the rendered dashboard"
    );
    // The wire-format spelling renders verbatim in both rows.
    assert!(
        html.contains(">GRADING</span>"),
        "GRADING status text missing from the rendered dashboard"
    );
    // The JS queue-badge path has its own GRADING branch (not just falling
    // through to the pending default).
    assert!(
        html.contains("item.status === 'GRADING'")
            && html.contains("badgeClass = 'status-grading'"),
        "JS badge logic missing the GRADING branch"
    );
    // GRADING items are cancellable: the danger Cancel button renders for
    // them on the server path (T7 made cancel_session accept GRADING).
    let grading_row_start = html
        .find("item-grading")
        .expect("grading queue row present");
    let row = &html[grading_row_start..grading_row_start.saturating_add(2000)];
    assert!(
        row.contains("cancelQueueItem"),
        "GRADING queue row missing its Cancel button"
    );
    // The in-flight grading counter renders in the queue header.
    assert!(
        html.contains("grading: 2"),
        "grading counter badge missing from the queue header"
    );
}

#[test]
fn test_run_template_renders_with_models() {
    let engine = engine();

    let mut ctx = tera::Context::new();
    ctx.insert("title", &"Test");
    ctx.insert("models", &vec!["model1".to_string(), "model2".to_string()]);

    let result = engine.tera.render("run.tera", &ctx);
    assert!(
        result.is_ok(),
        "Run template failed to render: {:?}",
        result.err()
    );

    let html = result.unwrap();
    assert!(html.contains("Start New Benchmark"));
}

#[test]
fn test_scoring_template_compiles() {
    let engine = engine();
    let result = engine.tera.get_template("scoring.tera");
    assert!(
        result.is_ok(),
        "Scoring template failed to load: {:?}",
        result.err()
    );
}

#[test]
fn test_scoring_renders_with_minimal_context() {
    use serde_json::json;
    // No filter is registered here on purpose: the engine under test supplies the same
    // `format_number` the server uses, so this renders through the real filter.
    let engine = engine();
    let mut ctx = tera::Context::new();
    ctx.insert("title", &"Scoring");
    ctx.insert(
        "results",
        &json!([{
            "agent": "pi", "model": "m", "language": "go", "exercise": "x",
            "success": true, "success_rate": 1.0, "speed_score": 0.5, "token_score": 0.5,
            "composite_score": 0.8, "duration": "1s", "output_tokens": 100,
            "input_chars": 200, "output_chars": 300, "detail_url": "/results/..."
        }]),
    );
    ctx.insert(
        "model_scores",
        &json!([
            {
                "name": "pi - flawless", "perfect": true,
                "avg_composite_score": 0.8, "avg_success_rate": 1.0,
                "avg_speed_score": 0.5, "avg_token_score": 0.5,
                "total_duration": 120.0, "total_duration_formatted": "2m 0s",
                "total_tokens": 100,
                "total_chars": 300, "total_runs": 1
            },
            {
                // No `perfect` or `total_duration_formatted` keys at all: the row
                // markup must default the tier to false and the time to a dash
                // rather than fail the render.
                "name": "pi - other",
                "avg_composite_score": 0.9, "avg_success_rate": 0.5,
                "avg_speed_score": 0.5, "avg_token_score": 0.5, "total_tokens": 100,
                "total_chars": 300, "total_runs": 1
            }
        ]),
    );
    ctx.insert("total_results", &1);
    ctx.insert("filter_language", &None::<String>);
    ctx.insert("filter_agent", &None::<String>);
    ctx.insert("filter_quick", &false);
    let rendered = engine.tera.render("scoring.tera", &ctx);
    assert!(
        rendered.is_ok(),
        "Scoring template failed to render: {:?}",
        rendered.err()
    );

    // The tier has to be visible, or a flawless model showing a lower composite
    // than the model beneath it looks like a bug in the page.
    let html = rendered.unwrap();
    assert_eq!(
        html.matches(r#"class="tier-badge""#).count(),
        1,
        "only the flawless model is badged"
    );
    assert_eq!(html.matches(r#"class="tier-perfect""#).count(), 1);
    assert_eq!(html.matches(r#"class="tier-flawed""#).count(), 1);

    // Total execution time rides in the speed column, and every ranked model gets
    // one — the row with no duration in its payload falls back to a dash.
    assert!(
        html.contains(r#"class="sub-metric""#) && html.contains("2m 0s"),
        "total execution time missing from the speed column:\n{html}"
    );
    assert_eq!(html.matches(r#"class="sub-metric""#).count(), 2);
}

#[test]
fn test_results_template_renders_with_category_context() {
    use serde_json::json;
    let engine = engine();
    let mut ctx = tera::Context::new();
    ctx.insert("title", &"Results");
    ctx.insert(
        "stats",
        &json!({
            "total_runs": 1, "total_exercises": 1, "successful_exercises": 1,
            "success_rate": 100.0, "success_rate_formatted": "100.0",
            "total_duration": 1.0, "total_duration_formatted": "1s",
            "wall_clock_duration": 1.0, "wall_clock_duration_formatted": "1s",
            "total_results": 1, "successful_results": 1,
            "language_stats": [],
            "agent_stats": [],
            "model_stats": [],
            "category_stats": json!([{ "name": "aoc2015", "total": 1, "success": 1,
                "success_rate_formatted": "100.0", "total_duration": 1.0,
                "total_duration_formatted": "1s", "wall_clock_duration": 1.0,
                "wall_clock_duration_formatted": "1s" }]),
            "total_input_tokens": 0, "total_output_tokens": 0,
            "total_cached_tokens": 0, "total_uncached_tokens": 0, "token_display": "0 / 0 / 0"
        }),
    );
    ctx.insert(
        "individual_results",
        &json!([{
            "filename": "result_pi_aoc2015_day01.json", "detail_url": "/x", "trace_url": "/t",
            "path": "/p", "agent": "pi", "language": "aoc2015", "category": "aoc2015",
            "model": "m", "exercise": "day01", "success": true, "timestamp": "",
            "timestamp_epoch": 0.0, "has_trace_file": false, "duration": "1s",
            "sort_duration": 1.0, "input_tokens": 0, "output_tokens": 0,
            "cached_input_tokens": 0, "uncached_input_tokens": 0, "total_tokens": 0,
            "input_chars": 0, "output_chars": 0, "tokens_per_sec": 0.0,
            "turn_count": 0, "tool_call_count": 0, "total_exercises": 1, "successful": 1,
            "success_rate": 1.0, "speed_score": 0.0, "token_score": 0.0, "composite_score": 0.0
        }]),
    );
    ctx.insert("models", &json!(["m"]));
    ctx.insert("languages", &json!(["aoc2015"]));
    ctx.insert("exercises", &json!(["day01"]));
    ctx.insert("categories", &json!({"aoc2015": "AoC 2015"}));
    ctx.insert("filter_language", &"");
    ctx.insert("filter_agent", &"");
    ctx.insert("filter_model", "");
    ctx.insert("filter_exercise", "");
    ctx.insert("filter_category", "");
    ctx.insert("filter_quick", &false);
    // Pagination + server-side sort state (the table is paginated; sorting is
    // server-side, so the template renders sort links instead of JS DOM sorting).
    ctx.insert("total", &1usize);
    ctx.insert("page", &1usize);
    ctx.insert("page_count", &1usize);
    ctx.insert("sort_key", &"timestamp");
    ctx.insert("sort_order", &"desc");
    ctx.insert(
        "sort_links",
        &json!({
            "timestamp": "/results?sort=timestamp&order=asc",
            "agent": "/results?sort=agent&order=asc",
            "model": "/results?sort=model&order=asc",
            "category": "/results?sort=category&order=asc",
            "language": "/results?sort=language&order=asc",
            "exercise": "/results?sort=exercise&order=asc",
            "duration": "/results?sort=duration&order=asc",
            "model_time": "/results?sort=model_time&order=asc",
            "tool_time": "/results?sort=tool_time&order=asc",
            "grading": "/results?sort=grading&order=asc",
            "success": "/results?sort=success&order=desc",
            "tokens": "/results?sort=tokens&order=desc",
            "tps": "/results?sort=tps&order=desc"
        }),
    );
    ctx.insert("prev_href", &Option::<String>::None);
    ctx.insert("next_href", &Option::<String>::None);
    ctx.insert("page_links", &json!([[1, "/results?page=1"]]));
    let rendered = engine.tera.render("results.tera", &ctx);
    assert!(
        rendered.is_ok(),
        "Results template failed to render: {:?}",
        rendered.err()
    );
}

#[test]
fn test_mmlu_template_compiles() {
    let engine = engine();
    let result = engine.tera.get_template("mmlu.tera");
    assert!(
        result.is_ok(),
        "MMLU template failed to load: {:?}",
        result.err()
    );
}

#[test]
fn test_mmlu_renders_with_minimal_context() {
    use serde_json::json;
    let engine = engine();
    let mut ctx = tera::Context::new();
    ctx.insert("title", &"MMLU Accuracy Ranking");
    ctx.insert("models", &json!([]));
    ctx.insert("min_questions", &100usize);
    ctx.insert("ranked_count", &0usize);
    ctx.insert("insufficient_count", &0usize);
    let rendered = engine.tera.render("mmlu.tera", &ctx);
    assert!(
        rendered.is_ok(),
        "MMLU template failed to render: {:?}",
        rendered.err()
    );
    assert!(
        rendered.unwrap().contains("No MMLU results yet"),
        "the empty state must be visible"
    );
}

#[test]
fn test_mmlu_renders_ranked_and_insufficient_models() {
    use serde_json::json;
    let engine = engine();
    let mut ctx = tera::Context::new();
    ctx.insert("title", &"MMLU Accuracy Ranking");
    ctx.insert(
        "models",
        &json!([
            {
                "model": "good", "questions": 120, "correct": 96, "accuracy": 0.8,
                "ci_lower": 0.7249, "ci_upper": 0.8521, "eligible": true, "rank": 1,
                "subjects": [
                    {"subject": "astronomy", "questions": 60, "correct": 50, "accuracy": 0.8333},
                    {"subject": "college_biology", "questions": 60, "correct": 46, "accuracy": 0.7667}
                ]
            },
            {
                // Below the floor: numbers shown, no rank, insufficient badge.
                "model": "tiny", "questions": 50, "correct": 50, "accuracy": 1.0,
                "ci_lower": 0.9286, "ci_upper": 1.0, "eligible": false, "rank": null,
                "subjects": [
                    {"subject": "astronomy", "questions": 50, "correct": 50, "accuracy": 1.0}
                ]
            }
        ]),
    );
    ctx.insert("min_questions", &100usize);
    ctx.insert("ranked_count", &1usize);
    ctx.insert("insufficient_count", &1usize);
    let rendered = engine.tera.render("mmlu.tera", &ctx);
    assert!(
        rendered.is_ok(),
        "MMLU template failed to render: {:?}",
        rendered.err()
    );
    let html = rendered.unwrap();
    assert_eq!(
        html.matches(r#"class="insufficient-badge""#).count(),
        1,
        "only the below-floor model is badged"
    );
    assert!(html.contains("insufficient data"));
    assert!(html.contains("80%"), "accuracy must be shown");
    assert!(html.contains("72.5%"), "CI lower bound must be shown");
    // Both subject rows of the ranked model render in its breakdown.
    assert!(html.contains("college_biology") && html.contains("astronomy"));
    // The nav integration must be present in the layout the page extends.
    assert!(html.contains(r#"href="/mmlu""#));
}

#[test]
fn test_run_mmlu_template_compiles() {
    let engine = engine();
    let result = engine.tera.get_template("run-mmlu.tera");
    assert!(
        result.is_ok(),
        "run-mmlu template failed to load: {:?}",
        result.err()
    );
}

/// The MMLU run form must offer exactly the direct-run choices — model, N,
/// shots 0/5, optional seed, retry — and no agent selector. It DOES carry
/// the issue-#44 thinking-level selector, whose Default ("") option is the
/// selection — no level is pre-selected.
#[test]
fn test_run_mmlu_renders_the_direct_run_form() {
    let engine = engine();

    let mut ctx = tera::Context::new();
    ctx.insert("title", &"Run MMLU Benchmark");
    ctx.insert("models", &vec!["model1".to_string(), "model2".to_string()]);
    ctx.insert("question_pool_size", &12_345usize);

    let result = engine.tera.render("run-mmlu.tera", &ctx);
    assert!(
        result.is_ok(),
        "run-mmlu template failed to render: {:?}",
        result.err()
    );

    let html = result.unwrap();
    assert!(html.contains("Start MMLU Benchmark"), "the submit button");
    assert!(html.contains(r#"name="model""#), "the model selector");
    assert!(
        html.contains("model1") && html.contains("model2"),
        "the model list"
    );
    assert!(html.contains(r#"name="n""#), "the N field");
    // The N field's max and description come from the supplied
    // question_pool_size, not a count hardcoded in the template.
    assert!(
        html.contains(r#"max="12345""#),
        "the N field max is the supplied question pool size"
    );
    assert!(
        html.contains("frozen 12345-question test pool"),
        "the pool description uses the supplied question pool size"
    );
    assert!(
        !html.contains("14042"),
        "no hardcoded pool count in the template"
    );
    assert!(
        html.contains(r#"<option value="5""#) && html.contains(r#"<option value="0""#),
        "the shots choices are 5 and 0"
    );
    assert!(html.contains(r#"name="seed""#), "the optional seed field");
    assert!(
        html.contains(r#"name="parallelism""#),
        "the optional per-run parallelism field"
    );
    assert!(html.contains(r#"name="retry""#), "the retry checkbox");
    assert!(
        html.contains("/api/mmlu/queue/schedule"),
        "the form posts to the scheduling endpoint"
    );
    // The direct-run form has no agent selector; it DOES carry the
    // issue-#44 thinking-level selector. The Default ("") option is the
    // selection and NO level is pre-selected (the agent forms' medium default
    // does NOT carry over): an unselected run sends no thinking_level, and
    // its request body stays byte-identical to a run from before the field
    // existed.
    assert!(
        !html.contains(r#"name="agent""#),
        "no agent selector on the MMLU form"
    );
    assert!(
        html.contains(r#"name="thinking_level""#),
        "the issue-#44 thinking-level selector on the MMLU form"
    );
    assert!(
        html.contains(r#"<option value="">Default (model/endpoint default)</option>"#),
        "the Default option must exist and be the selection"
    );
    for level in ["off", "minimal", "low", "medium", "high", "xhigh"] {
        assert!(
            html.contains(&format!(r#"<option value="{level}">"#)),
            "the {level} option must be offered on the MMLU form"
        );
    }
    assert!(
        !html.contains(r#"<option value="medium" selected>"#),
        "no level is pre-selected — the default stays \"\""
    );
    assert!(
        html.contains("params.append('thinking_level', thinkingLevel)"),
        "the JS appends thinking_level only when set"
    );
    // The nav integration must be present in the layout the page extends.
    assert!(
        html.contains(r#"href="/run/mmlu""#),
        "nav links to the MMLU run form"
    );
}
