//! Ranking golden test — the acceptance gate for the `qa_ranking(Category)`
//! extraction (plan decision 13).
//!
//! `services::result_service::qa::qa_ranking` replaced the MMLU-only
//! aggregation as the single ranking implementation; the MMLU route reaches it
//! with `Category::Mmlu`. The extraction is only acceptable if the MMLU
//! ranking output does not move by one byte, so this test freezes the
//! `/api/mmlu-ranking` wire JSON of the CURRENT (pre-extraction) implementation
//! over a deterministic synthetic result set as
//! `tests/fixtures/mmlu_ranking_golden.json`, and asserts the code reproduces
//! that fixture byte-for-byte.
//!
//! The fixture is FROZEN: it was captured from the pre-extraction output and
//! must never be regenerated to make a change pass. A mismatch here means the
//! extraction altered `/mmlu` — a task failure, not a re-baseline.
//!
//! The synthetic input deliberately exercises every ranking rule whose output
//! lands on the wire: eligibility floor, ranking order, Wilson intervals, the
//! per-subject breakdown, newest-run-wins deduplication across run
//! directories, the ungraded exclusion, and the category filter (a GPQA
//! result and a polyglot result for the same model must not leak into the
//! MMLU ranking).

use benchmark_types::agent::AgentResult;
use benchmark_types::util::result_directory;
use benchmark_types::Category;
use benchmark_web::routes::mmlu::MmluRankingResponse;
use benchmark_web::services::ResultService;
use std::fs;
use std::path::Path;

/// The frozen fixture: the pre-extraction `/api/mmlu-ranking` wire JSON
/// (compact serde_json output, exactly what `Json<MmluRankingResponse>`
/// serves) over [`golden_input`].
/// The frozen fixture: the pre-extraction `/api/mmlu-ranking` wire JSON
/// (compact serde_json output, exactly what `Json<MmluRankingResponse>`
/// serves) over [`golden_input`].
///
/// FROZEN — captured from the pre-extraction implementation and committed as
/// `tests/fixtures/mmlu_ranking_golden.json` (sha256
/// `b10f9cf168bacf7b20e4682b263637cb9fb162b3bd839d4855eb706a7686071f`).
/// Never regenerate it to make a change pass.
const GOLDEN_FIXTURE: &str = include_str!("fixtures/mmlu_ranking_golden.json");

/// One synthetic result, written the way the runner writes it:
/// `{results_dir}/{run_dir}/{category_subdir?}/result_direct_{language}_{exercise}.json`.
fn write_result(results_dir: &Path, run_dir: &str, category_subdir: Option<&str>, r: &AgentResult) {
    let dir = match category_subdir {
        Some(c) => results_dir.join(run_dir).join(c),
        None => results_dir.join(run_dir),
    };
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join(format!(
            "result_direct_{}_{}.json",
            r.language, r.exercise_name
        )),
        serde_json::to_string(r).unwrap(),
    )
    .unwrap();
}

/// A distinct, deterministic end timestamp per question index (seconds after
/// `2026-01-02T00:00:00Z`). Every (model, question) run carries a unique
/// timestamp unless a test case deliberately pairs two, so the recency order
/// never falls through to the attempts counter or the source path — the
/// golden output cannot depend on tempdir paths or HashMap iteration order.
fn stamp(i: usize) -> String {
    format!("2026-01-02T00:{:02}:{:02}+00:00", i / 60, i % 60)
}

fn result(
    category: Category,
    model: &str,
    language: &str,
    exercise: &str,
    success: bool,
    end_time: &str,
) -> AgentResult {
    AgentResult::builder()
        .category(category)
        .exercise_name(exercise.to_string())
        .language(language.to_string())
        .success(success)
        .duration_ms(1_000)
        .model(model.to_string())
        .end_time(end_time.to_string())
        .build()
}

/// The deterministic synthetic result set behind the golden fixture.
///
/// - `alpha` (eligible): 120 questions across two subjects, mixed results.
/// - `beta` (eligible): 120 questions, exactly half correct; carries a GPQA
///   result and a polyglot result that must NOT enter the MMLU ranking.
/// - `gamma` (below the floor): 50 questions; `astronomy-0000` was run twice
///   in two run directories (older WRONG run under `direct-gamma`, newer
///   CORRECT run under `pi-gamma`) — the newest run must win, so gamma shows
///   50/50. A dedup or recency regression changes the fixture.
/// - `epsilon` (eligible): 100 graded-correct questions plus one result
///   explicitly marked ungraded (`mmlu_graded = Some(false)`) that must be
///   excluded — epsilon shows 100/100, not 101/101.
fn golden_input(results_dir: &Path) {
    let mut i = 0usize;

    // alpha: 60 astronomy (correct when i % 6 != 0) + 60 college_biology
    // (correct when i % 5 != 0).
    for k in 0..60 {
        let q = format!("astronomy-{k:04}");
        write_result(
            results_dir,
            &result_directory("direct", "alpha"),
            Some("mmlu"),
            &result(
                Category::Mmlu,
                "alpha",
                "astronomy",
                &q,
                k % 6 != 0,
                &stamp(i),
            ),
        );
        i += 1;
    }
    for k in 0..60 {
        let q = format!("college_biology-{k:04}");
        write_result(
            results_dir,
            &result_directory("direct", "alpha"),
            Some("mmlu"),
            &result(
                Category::Mmlu,
                "alpha",
                "college_biology",
                &q,
                k % 5 != 0,
                &stamp(i),
            ),
        );
        i += 1;
    }

    // beta: 120 college_biology questions, exactly half correct.
    for k in 0..120 {
        let q = format!("college_biology-{k:04}");
        write_result(
            results_dir,
            &result_directory("direct", "beta"),
            Some("mmlu"),
            &result(
                Category::Mmlu,
                "beta",
                "college_biology",
                &q,
                k % 2 == 0,
                &stamp(i),
            ),
        );
        i += 1;
    }

    // beta's GPQA result (the QA category namespace) and a legacy polyglot
    // result: both must be invisible to the MMLU ranking.
    write_result(
        results_dir,
        &result_directory("direct", "beta"),
        Some("gpqa"),
        &result(
            Category::Gpqa,
            "beta",
            "Biology",
            "organic_chemistry-001",
            true,
            "2026-01-03T00:00:00+00:00",
        ),
    );
    write_result(
        results_dir,
        &result_directory("direct", "beta"),
        None,
        &result(
            Category::Polyglot,
            "beta",
            "rust",
            "two-fer",
            true,
            "2026-01-03T00:00:01+00:00",
        ),
    );

    // gamma: 49 single-run astronomy questions (all correct) under
    // direct-gamma, plus the astronomy-0000 rerun pair — the OLDER wrong run
    // under direct-gamma and the NEWER correct run under pi-gamma. The newest
    // run wins, so gamma's deduplicated record is 50/50.
    for k in 1..50 {
        let q = format!("astronomy-{k:04}");
        write_result(
            results_dir,
            &result_directory("direct", "gamma"),
            Some("mmlu"),
            &result(Category::Mmlu, "gamma", "astronomy", &q, true, &stamp(i)),
        );
        i += 1;
    }
    write_result(
        results_dir,
        &result_directory("direct", "gamma"),
        Some("mmlu"),
        &result(
            Category::Mmlu,
            "gamma",
            "astronomy",
            "astronomy-0000",
            false,
            "2026-01-01T00:00:00+00:00",
        ),
    );
    write_result(
        results_dir,
        &result_directory("pi", "gamma"),
        Some("mmlu"),
        &result(
            Category::Mmlu,
            "gamma",
            "astronomy",
            "astronomy-0000",
            true,
            "2026-01-01T00:00:01+00:00",
        ),
    );

    // epsilon: 100 graded-correct college_biology questions, then one result
    // that says success but is explicitly marked ungraded — the ranking must
    // exclude it (100 questions, not 101).
    for k in 0..100 {
        let q = format!("college_biology-{k:04}");
        let mut r = result(
            Category::Mmlu,
            "epsilon",
            "college_biology",
            &q,
            true,
            &stamp(i),
        );
        r.mmlu_graded = Some(true);
        write_result(
            results_dir,
            &result_directory("direct", "epsilon"),
            Some("mmlu"),
            &r,
        );
        i += 1;
    }
    let mut ungraded = result(
        Category::Mmlu,
        "epsilon",
        "college_biology",
        "college_biology-0100",
        true,
        &stamp(i),
    );
    ungraded.mmlu_graded = Some(false);
    write_result(
        results_dir,
        &result_directory("direct", "epsilon"),
        Some("mmlu"),
        &ungraded,
    );
}

/// Build the wire response over the synthetic input, exactly the way
/// `GET /api/mmlu-ranking` does.
fn golden_wire_json() -> String {
    let dir = tempfile::tempdir().expect("tempdir");
    golden_input(dir.path());
    let service = ResultService::empty(dir.path().to_path_buf());
    service.load_all_results();
    let ranking = service.mmlu_ranking();
    serde_json::to_string(&MmluRankingResponse::from_ranking(&ranking)).expect("wire JSON")
}

/// THE ACCEPTANCE GATE: the MMLU ranking wire output is byte-identical to
/// the frozen pre-extraction fixture over the same input.
///
/// The fixture was captured from the pre-extraction `mmlu_ranking` output;
/// after the `qa_ranking(Category)` extraction the MMLU route reaches the
/// generic service with `Category::Mmlu`, and this test — unchanged — must
/// still pass. Any byte of drift (a reordered model, a different Wilson
/// bound, a leaked GPQA row, a lost dedup) fails here.
///
/// Two independent loads: the ranking must not depend on cache/traversal
/// order either.
#[test]
fn mmlu_ranking_wire_output_is_byte_identical_to_the_frozen_fixture() {
    for load in 0..2 {
        let json = golden_wire_json();
        assert_eq!(
            json, GOLDEN_FIXTURE,
            "the /api/mmlu-ranking wire JSON must be byte-identical to the \"\n            frozen pre-extraction fixture (load {load}) — the qa_ranking \"\
            extraction changed the MMLU output"
        );
    }
}

/// The same gate at the service layer: the generic service over
/// `Category::Mmlu` reproduces the fixture through the MMLU entry point —
/// spelled out so the test fails loudly if the MMLU entry point ever stops
/// routing through `qa_ranking(Category::Mmlu)`.
#[test]
fn generic_qa_ranking_over_mmlu_matches_the_mmlu_entry_point() {
    let dir = tempfile::tempdir().expect("tempdir");
    golden_input(dir.path());
    let service = ResultService::empty(dir.path().to_path_buf());
    service.load_all_results();

    let via_entry_point = service.mmlu_ranking();
    let via_generic = service.qa_ranking(Category::Mmlu);

    // The MMLU entry point is the generic service over Category::Mmlu: every
    // field the wire format carries must agree.
    assert_eq!(via_entry_point.min_questions, via_generic.min_questions);
    assert_eq!(via_entry_point.ranked_count, via_generic.ranked_count);
    assert_eq!(
        via_entry_point.insufficient_count,
        via_generic.insufficient_count
    );
    assert_eq!(via_entry_point.models.len(), via_generic.models.len());
    for (m, g) in via_entry_point.models.iter().zip(&via_generic.models) {
        assert_eq!(m.model, g.model);
        assert_eq!(m.questions, g.questions);
        assert_eq!(m.correct, g.correct);
        assert_eq!(m.accuracy, g.accuracy);
        assert_eq!(m.ci_lower, g.ci_lower);
        assert_eq!(m.ci_upper, g.ci_upper);
        assert_eq!(m.eligible, g.eligible);
        assert_eq!(m.rank, g.rank);
        assert_eq!(m.subjects.len(), g.groups.len());
        for (s, grp) in m.subjects.iter().zip(&g.groups) {
            assert_eq!(s.subject, grp.group);
            assert_eq!(s.questions, grp.questions);
            assert_eq!(s.correct, grp.correct);
            assert_eq!(s.accuracy, grp.accuracy);
        }
    }

    // And the wire form of the entry-point result is the fixture itself.
    let wire = serde_json::to_string(&MmluRankingResponse::from_ranking(&via_entry_point))
        .expect("wire JSON");
    assert_eq!(wire, GOLDEN_FIXTURE);
}
