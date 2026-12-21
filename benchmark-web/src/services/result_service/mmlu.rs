//! MMLU accuracy ranking — the wire-facing types and entry point behind the
//! `/mmlu` page.
//!
//! MMLU is a correctness benchmark, not a speed one: the only honest ranking
//! is accuracy over distinct completed questions. The aggregation itself was
//! extracted (plan decision 13) into the generic QA ranking —
//! `super::qa::ResultService::qa_ranking` — and MMLU reaches it through
//! [`ResultService::mmlu_ranking`] with `Category::Mmlu`, mapping the generic
//! rows onto the MMLU wire types below. The aggregation reads the cached
//! MMLU-category results (`category == "mmlu"`, one result per question,
//! `exercise` = question ID, `language` = subject) per model, and pairs the
//! point estimate with a Wilson 95% confidence interval so a model that ran a
//! handful of questions is not read as precisely as one that ran the full
//! pool. The extraction is acceptance-gated by `tests/qa_ranking_golden.rs`:
//! the `/api/mmlu-ranking` wire JSON is frozen byte-for-byte against a
//! pre-extraction fixture.
//!
//! Eligibility floor: a model needs [`MIN_DISTINCT_QUESTIONS`] distinct
//! completed questions to be ranked at all. Below the floor it is still
//! listed — with its numbers — but marked `insufficient data` and given no
//! rank, because a 5-of-5 record over a trivial sample is not a ranking claim.
//!
//! Deduplication: a question a model ran more than once (a retry) counts once.
//! The newest saved run wins — full-precision end timestamp first, then the
//! persisted `attempts` counter, then the source path — so a re-run reflects
//! the model's current state rather than being averaged away. Correctness and
//! speed never decide: like ResultPersister's MMLU overwrite rule, the newest
//! run wins even when it is wrong or slower.

use super::ResultService;

use benchmark_types::Category;
use serde::Serialize;

// Path stability for the pre-extraction public surface: the ranking
// primitives (the eligibility floor and the Wilson interval) now live in the
// generic QA service module this ranking was extracted into.
pub use super::qa::{wilson_interval, MIN_DISTINCT_QUESTIONS};

// The frozen test suite below constructs the recency primitives directly and
// reads the legacy-result cache entry; they now live in the generic QA
// service module (and the cache field stays where it was).
#[cfg(test)]
use super::qa::{beats, QuestionRun};
#[cfg(test)]
use benchmark_types::util::recover_poisoned;

/// Per-subject accuracy for one model, aggregated across its MMLU results.
/// `questions` counts distinct completed questions in the subject; `correct`
/// how many of those the model answered correctly.
#[derive(Debug, Clone, Serialize)]
pub struct MmluSubjectStats {
    /// MMLU subject slug (the result's `language`), e.g. `college_biology`.
    pub subject: String,
    pub questions: usize,
    pub correct: usize,
    pub accuracy: f64,
}

/// One model's row in the MMLU ranking.
#[derive(Debug, Clone, Serialize)]
pub struct MmluModelRanking {
    /// The model name as recorded on the results (`AgentResult.model`).
    pub model: String,
    /// N: distinct completed questions across all subjects.
    pub questions: usize,
    pub correct: usize,
    /// correct / questions, in `[0, 1]`.
    pub accuracy: f64,
    /// Wilson 95% confidence interval for `accuracy`, as `(lower, upper)`.
    pub ci_lower: f64,
    pub ci_upper: f64,
    /// Whether the model reached [`MIN_DISTINCT_QUESTIONS`] and is therefore
    /// ranked. `false` means the row is listed but unranked.
    pub eligible: bool,
    /// 1-based rank among eligible models; `None` when ineligible.
    pub rank: Option<usize>,
    /// Per-subject breakdown, sorted by subject name.
    pub subjects: Vec<MmluSubjectStats>,
}

/// The whole ranking: ranked models first (rank order), then models below the
/// eligibility floor, each marked "insufficient data".
#[derive(Debug, Clone, Serialize)]
pub struct MmluRanking {
    pub models: Vec<MmluModelRanking>,
    /// The eligibility floor actually applied, for display.
    pub min_questions: usize,
    pub ranked_count: usize,
    pub insufficient_count: usize,
}

impl ResultService {
    /// Build the MMLU accuracy ranking from the cached results.
    ///
    /// Only `mmlu`-category results participate. Questions a model ran more
    /// than once count once (newest run wins); accuracy is correct-over-distinct,
    /// and models below [`MIN_DISTINCT_QUESTIONS`] are listed but unranked.
    ///
    /// Thin entry point over the generic QA ranking —
    /// `ResultService::qa_ranking(Category::Mmlu)` in `super::qa`, the
    /// extraction of this method (plan decision 13): the aggregation itself
    /// lives once in the generic module and is shared with GPQA. The
    /// wire-facing MMLU types stay here, and `/api/mmlu-ranking` output is
    /// proven unchanged byte-for-byte by `tests/qa_ranking_golden.rs`.
    pub fn mmlu_ranking(&self) -> MmluRanking {
        let ranking = self.qa_ranking(Category::Mmlu);
        MmluRanking {
            models: ranking
                .models
                .iter()
                .map(|m| MmluModelRanking {
                    model: m.model.clone(),
                    questions: m.questions,
                    correct: m.correct,
                    accuracy: m.accuracy,
                    ci_lower: m.ci_lower,
                    ci_upper: m.ci_upper,
                    eligible: m.eligible,
                    rank: m.rank,
                    subjects: m
                        .groups
                        .iter()
                        .map(|g| MmluSubjectStats {
                            subject: g.group.clone(),
                            questions: g.questions,
                            correct: g.correct,
                            accuracy: g.accuracy,
                        })
                        .collect(),
                })
                .collect(),
            min_questions: ranking.min_questions,
            ranked_count: ranking.ranked_count,
            insufficient_count: ranking.insufficient_count,
        }
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use benchmark_types::agent::AgentResult;
    use benchmark_types::util::result_directory;
    use std::path::Path;

    #[test]
    fn wilson_interval_brackets_the_point_estimate() {
        let (lo, hi) = wilson_interval(50, 100);
        assert!(lo < 0.5 && hi > 0.5, "got ({lo}, {hi})");
        // Known reference value: 50/100 at 95% -> about [0.40, 0.60].
        assert!((lo - 0.4018).abs() < 0.01, "got {lo}");
        assert!((hi - 0.5982).abs() < 0.01, "got {hi}");
    }

    #[test]
    fn wilson_interval_stays_in_bounds_at_the_edges() {
        let (lo, hi) = wilson_interval(0, 10);
        assert!(lo >= 0.0 && hi <= 1.0 && hi < 0.5, "got ({lo}, {hi})");
        let (lo, hi) = wilson_interval(10, 10);
        assert!(lo > 0.5 && hi <= 1.0, "got ({lo}, {hi})");
    }

    #[test]
    fn wilson_interval_without_data_is_uninformative() {
        assert_eq!(wilson_interval(0, 0), (0.0, 1.0));
    }

    #[test]
    fn wilson_interval_narrows_as_n_grows() {
        let (_, hi_small) = wilson_interval(25, 50);
        let (_, hi_large) = wilson_interval(500, 1000);
        assert!(hi_large < hi_small, "larger n must narrow the interval");
    }

    /// Recency order: full-precision (nanosecond) timestamp first, the attempts
    /// counter as the tie-break, the source path as the deterministic last resort.
    /// Correctness and duration never decide.
    #[test]
    fn recency_order_timestamp_then_attempts_then_path() {
        let run = |epoch_ns: Option<i64>, success: bool, attempts: u64, path: &str| QuestionRun {
            subject: "college_biology".to_string(),
            success,
            epoch_ns,
            attempts,
            path: path.to_string(),
        };

        // Newer timestamp wins regardless of correctness ...
        assert!(beats(
            &run(Some(2), false, 1, "a"),
            &run(Some(1), true, 1, "b")
        ));
        assert!(!beats(
            &run(Some(1), true, 1, "b"),
            &run(Some(2), false, 1, "a")
        ));
        // ... and sub-second precision is kept: a larger nanosecond stamp beats a
        // smaller one of the same second (second- or microsecond truncation used to
        // call close reruns equal).
        assert!(beats(
            &run(Some(900), false, 1, "a"),
            &run(Some(100), true, 1, "b")
        ));

        // Equal timestamps: the attempts counter decides, correctness does not.
        assert!(beats(
            &run(Some(1), false, 2, "a"),
            &run(Some(1), true, 1, "b")
        ));
        assert!(!beats(
            &run(Some(1), true, 1, "b"),
            &run(Some(1), false, 2, "a")
        ));
        // Unknown timestamps: the attempts counter still decides.
        assert!(beats(
            &run(None, true, 2, "a"),
            &run(Some(1), false, 1, "b")
        ));
        assert!(!beats(
            &run(None, false, 1, "b"),
            &run(Some(1), true, 2, "a")
        ));

        // Full tie: the source path decides — in both directions, so neither
        // correctness nor iteration order can flip the winner.
        assert!(beats(
            &run(Some(1), false, 1, "b"),
            &run(Some(1), true, 1, "a")
        ));
        assert!(!beats(
            &run(Some(1), true, 1, "a"),
            &run(Some(1), false, 1, "b")
        ));
    }

    // =====================================================================
    // Aggregation over synthetic results
    // =====================================================================

    /// One MMLU question run: `exercise` is the question ID, `language` the
    /// subject, persisted the way the runner writes it (`{agent}-{model}/mmlu/`).
    fn mmlu_run(
        model: &str,
        subject: &str,
        question: &str,
        success: bool,
        end_time: Option<&str>,
    ) -> AgentResult {
        let mut b = AgentResult::builder()
            .category(Category::Mmlu)
            .exercise_name(question.to_string())
            .language(subject.to_string())
            .success(success)
            .duration_ms(1_000)
            .model(model.to_string());
        if let Some(t) = end_time {
            b = b.end_time(t.to_string());
        }
        b.build()
    }

    /// Write runs into a fresh results dir and return a loaded service.
    fn fixture(runs: &[AgentResult]) -> (ResultService, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        for r in runs {
            let run_dir = dir
                .path()
                .join(result_directory("direct", &r.model))
                .join(Category::Mmlu.to_string());
            std::fs::create_dir_all(&run_dir).unwrap();
            std::fs::write(
                run_dir.join(format!(
                    "result_direct_{}_{}.json",
                    r.language, r.exercise_name
                )),
                serde_json::to_string(r).unwrap(),
            )
            .unwrap();
        }
        let service = ResultService::empty(dir.path().to_path_buf());
        service.load_all_results();
        (service, dir)
    }

    fn write_results(dir: &Path, runs: &[AgentResult]) {
        for r in runs {
            let run_dir = dir
                .join(result_directory("direct", &r.model))
                .join(Category::Mmlu.to_string());
            std::fs::create_dir_all(&run_dir).unwrap();
            std::fs::write(
                run_dir.join(format!(
                    "result_direct_{}_{}.json",
                    r.language, r.exercise_name
                )),
                serde_json::to_string(r).unwrap(),
            )
            .unwrap();
        }
    }

    /// Ranking order is accuracy descending; a model below the floor is listed
    /// but unranked; N, correct and the Wilson CI are the model's own numbers.
    #[test]
    fn ranking_orders_by_accuracy_and_applies_the_floor() {
        // 120 questions each for two eligible models, 50 for an ineligible one.
        let mut runs: Vec<AgentResult> = Vec::new();
        for i in 0..120 {
            let q = format!("college_biology-{i:04}");
            runs.push(mmlu_run("good", "college_biology", &q, true, None));
            runs.push(mmlu_run("bad", "college_biology", &q, i % 2 == 0, None));
        }
        for i in 0..50 {
            let q = format!("astronomy-{i:04}");
            runs.push(mmlu_run("tiny", "astronomy", &q, true, None));
        }

        let (service, _dir) = fixture(&runs);
        let ranking = service.mmlu_ranking();

        assert_eq!(ranking.min_questions, MIN_DISTINCT_QUESTIONS);
        assert_eq!(ranking.ranked_count, 2);
        assert_eq!(ranking.insufficient_count, 1);

        let good = ranking.models.iter().find(|m| m.model == "good").unwrap();
        let bad = ranking.models.iter().find(|m| m.model == "bad").unwrap();
        let tiny = ranking.models.iter().find(|m| m.model == "tiny").unwrap();

        assert_eq!(good.rank, Some(1));
        assert_eq!(bad.rank, Some(2));
        assert_eq!(tiny.rank, None, "below the floor: listed but unranked");
        assert!(!tiny.eligible && tiny.eligible != good.eligible);

        assert_eq!(good.questions, 120);
        assert_eq!(good.correct, 120);
        assert!((good.accuracy - 1.0).abs() < 1e-9);
        assert_eq!(bad.questions, 120);
        assert_eq!(bad.correct, 60);
        assert!((bad.accuracy - 0.5).abs() < 1e-9);
        let (lo, hi) = wilson_interval(60, 120);
        assert!((bad.ci_lower - lo).abs() < 1e-12);
        assert!((bad.ci_upper - hi).abs() < 1e-12);

        assert_eq!(tiny.questions, 50);
        assert!((tiny.accuracy - 1.0).abs() < 1e-9, "the numbers still show");

        // Ranked models come before unranked ones in the list itself.
        assert!(ranking.models[0].eligible && ranking.models[1].eligible);
        assert!(!ranking.models[2].eligible);
    }

    /// A question run twice counts once: the latest run decides.
    #[test]
    fn repeated_runs_count_once_with_the_latest_winning() {
        let runs = [
            // "retry-good": failed first, corrected later -> counts correct.
            mmlu_run(
                "m",
                "college_biology",
                "college_biology-0001",
                false,
                Some("2026-01-01T00:00:00+00:00"),
            ),
            mmlu_run(
                "m",
                "college_biology",
                "college_biology-0001",
                true,
                Some("2026-01-02T00:00:00+00:00"),
            ),
            // "retry-bad": succeeded first, regressed later -> counts wrong.
            mmlu_run(
                "m2",
                "college_biology",
                "college_biology-0002",
                true,
                Some("2026-01-02T00:00:00+00:00"),
            ),
            mmlu_run(
                "m2",
                "college_biology",
                "college_biology-0002",
                false,
                Some("2026-01-01T00:00:00+00:00"),
            ),
        ];
        // The loader keys on (directory, language, exercise): same-model same-
        // question files overwrite each other on disk, so write both variants
        // and rely on the in-cache dedup by exercising the aggregation directly
        // through two files that differ only by question.
        let (service, _dir) = fixture(&runs[..2]);
        let ranking = service.mmlu_ranking();
        assert_eq!(ranking.models.len(), 1);
        // The later (successful) run is what survived the file overwrite.
        assert_eq!(ranking.models[0].questions, 1);
        assert_eq!(ranking.models[0].correct, 1);

        // The other direction (later run failed) through the same path.
        let (service2, _dir2) = fixture(&runs[2..]);
        let ranking2 = service2.mmlu_ranking();
        assert_eq!(ranking2.models.len(), 1);
        assert_eq!(ranking2.models[0].questions, 1);
        assert_eq!(ranking2.models[0].correct, 0, "latest run decides");
    }

    /// Write one run under `{dir}/{run_dir}/mmlu/` in the named run directory.
    ///
    /// Duplicate records for one (model, question) only reach the ranking from
    /// *different* run directories: the loader keys its cache on
    /// `{directory}/{language}/{exercise}`, so two files in the same directory
    /// overwrite each other on disk (and in the cache) before the ranking ever
    /// sees them.
    fn write_run_under(dir: &Path, run_dir: &str, r: &AgentResult) {
        let mmlu_dir = dir.join(run_dir).join(Category::Mmlu.to_string());
        std::fs::create_dir_all(&mmlu_dir).unwrap();
        std::fs::write(
            mmlu_dir.join(format!(
                "result_direct_{}_{}.json",
                r.language, r.exercise_name
            )),
            serde_json::to_string(r).unwrap(),
        )
        .unwrap();
    }

    /// Load a service over runs placed in explicit run directories.
    fn fixture_in(runs: &[(&str, AgentResult)]) -> (ResultService, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        for (run_dir, r) in runs {
            write_run_under(dir.path(), run_dir, r);
        }
        let service = ResultService::empty(dir.path().to_path_buf());
        service.load_all_results();
        (service, dir)
    }

    /// Regression (newest-result-wins): two runs of one question inside the
    /// same second — the newest wins even though it is wrong AND slower.
    ///
    /// Second-precision timestamp truncation used to collapse `.100` and
    /// `.900` of the same second onto one epoch, and the success tie-break
    /// then kept the older correct answer — contradicting ResultPersister's
    /// MMLU rule that the newest saved run always wins.
    #[test]
    fn newer_wrong_and_slower_rerun_wins_within_the_same_second() {
        let older = mmlu_run(
            "m",
            "college_biology",
            "college_biology-0001",
            true,
            Some("2026-01-01T00:00:00.100+00:00"),
        );
        let mut newer = mmlu_run(
            "m",
            "college_biology",
            "college_biology-0001",
            false,
            Some("2026-01-01T00:00:00.900+00:00"),
        );
        newer.duration_ms = 60_000; // slower is irrelevant: newest wins

        let (service, _dir) = fixture_in(&[("direct-m", older), ("pi-m", newer)]);
        let ranking = service.mmlu_ranking();

        assert_eq!(ranking.models.len(), 1);
        assert_eq!(ranking.models[0].questions, 1, "deduplicated to one run");
        assert_eq!(
            ranking.models[0].correct, 0,
            "the newer (wrong, slower) run must win regardless of correctness or speed"
        );
    }

    /// Exact timestamp tie: the persisted `attempts` counter decides — a
    /// higher counter is the later save, even when it carries the wrong
    /// answer. Mirrors ResultPersister, which increments attempts on every
    /// MMLU overwrite.
    #[test]
    fn exact_timestamp_tie_breaks_towards_the_higher_attempts_counter() {
        const T: &str = "2026-01-01T00:00:00.500+00:00";
        let mut first_save = mmlu_run(
            "m",
            "college_biology",
            "college_biology-0001",
            true,
            Some(T),
        );
        first_save.attempts = 1;
        let mut second_save = mmlu_run(
            "m",
            "college_biology",
            "college_biology-0001",
            false,
            Some(T),
        );
        second_save.attempts = 2;

        let (service, _dir) = fixture_in(&[("direct-m", first_save), ("pi-m", second_save)]);
        let ranking = service.mmlu_ranking();

        assert_eq!(ranking.models.len(), 1);
        assert_eq!(ranking.models[0].questions, 1);
        assert_eq!(
            ranking.models[0].correct, 0,
            "attempts=2 is the later save and must win the tie"
        );
    }

    /// Full tie (identical end timestamp, identical attempts): the winner is
    /// resolved deterministically by source path and is stable across
    /// independent cache loads — never a coin flip from HashMap iteration
    /// order, and never decided by correctness either way.
    #[test]
    fn full_tie_resolves_deterministically_by_source_path() {
        const T: &str = "2026-01-01T00:00:00.500+00:00";
        let correct = mmlu_run(
            "m",
            "college_biology",
            "college_biology-0001",
            true,
            Some(T),
        );
        let wrong = mmlu_run(
            "m",
            "college_biology",
            "college_biology-0001",
            false,
            Some(T),
        );

        let dir = tempfile::tempdir().expect("tempdir");
        write_run_under(dir.path(), "direct-m", &correct);
        write_run_under(dir.path(), "pi-m", &wrong);

        // "pi-m" sorts after "direct-m", so the pi-m run wins — wrong or not.
        // Every independent load must reach the same verdict.
        for attempt in 0..5 {
            let service = ResultService::empty(dir.path().to_path_buf());
            service.load_all_results();
            let ranking = service.mmlu_ranking();
            assert_eq!(ranking.models.len(), 1, "load {attempt}");
            assert_eq!(ranking.models[0].questions, 1, "load {attempt}");
            assert_eq!(
                ranking.models[0].correct, 0,
                "the path tie-break must be stable across loads (load {attempt})"
            );
        }
    }

    /// Backward compatibility: a result file written before `attempts`,
    /// `mmlu_graded` and the seed fields existed still deserializes, loads,
    /// and counts — every missing field falls back to its serde default.
    #[test]
    fn legacy_mmlu_result_without_attempts_or_graded_field_still_counts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mmlu_dir = dir.path().join("direct-m").join(Category::Mmlu.to_string());
        std::fs::create_dir_all(&mmlu_dir).unwrap();
        std::fs::write(
            mmlu_dir.join("result_direct_college_biology_college_biology-9001.json"),
            r#"{
                "category": "mmlu",
                "exerciseName": "college_biology-9001",
                "language": "college_biology",
                "success": true,
                "duration": 1.5,
                "model": "m",
                "startTime": "2025-06-01T10:00:00+00:00",
                "endTime": "2025-06-01T10:00:02+00:00"
            }"#,
        )
        .unwrap();

        let service = ResultService::empty(dir.path().to_path_buf());
        service.load_all_results();
        let ranking = service.mmlu_ranking();

        assert_eq!(ranking.models.len(), 1);
        assert_eq!(ranking.models[0].questions, 1);
        assert_eq!(ranking.models[0].correct, 1);

        // The cached attempts fell back to the serde default, not 0.
        let cached = recover_poisoned(service.cached_results.read());
        let entry = cached
            .values()
            .find(|c| c.exercise == "college_biology-9001")
            .expect("legacy result loaded");
        assert_eq!(entry.attempts, 1);
        assert_eq!(entry.mmlu_graded, None, "legacy verdict stays unknown");
    }

    /// The per-subject breakdown aggregates the model's distinct questions by
    /// subject, with accuracy and count.
    #[test]
    fn subject_breakdown_aggregates_across_results() {
        let mut runs = Vec::new();
        for i in 0..3 {
            runs.push(mmlu_run(
                "m",
                "college_biology",
                &format!("college_biology-{i:04}"),
                true,
                None,
            ));
        }
        runs.push(mmlu_run(
            "m",
            "college_biology",
            "college_biology-0003",
            false,
            None,
        ));
        runs.push(mmlu_run("m", "astronomy", "astronomy-0000", false, None));
        runs.push(mmlu_run("m", "astronomy", "astronomy-0001", true, None));

        let (service, _dir) = fixture(&runs);
        let ranking = service.mmlu_ranking();
        let m = &ranking.models[0];
        assert_eq!(m.questions, 6);
        assert_eq!(m.correct, 4);

        assert_eq!(m.subjects.len(), 2);
        let astro = &m.subjects[0];
        assert_eq!(astro.subject, "astronomy");
        assert_eq!(astro.questions, 2);
        assert_eq!(astro.correct, 1);
        assert!((astro.accuracy - 0.5).abs() < 1e-9);
        let bio = &m.subjects[1];
        assert_eq!(bio.subject, "college_biology");
        assert_eq!(bio.questions, 4);
        assert_eq!(bio.correct, 3);
        assert!((bio.accuracy - 0.75).abs() < 1e-9);
    }

    /// A result explicitly marked ungraded (`mmlu_graded == Some(false)`) is
    /// excluded from the ranking even when it says `success`, while graded
    /// results and legacy results (field absent → `None`) are included.
    #[test]
    fn ungraded_results_are_excluded_from_the_ranking() {
        let mut graded = mmlu_run("m", "college_biology", "college_biology-0001", true, None);
        graded.mmlu_graded = Some(true);
        let mut ungraded = mmlu_run("m", "college_biology", "college_biology-0002", true, None);
        ungraded.mmlu_graded = Some(false);
        // Legacy: no verdict field at all — not retroactively ungraded.
        let legacy = mmlu_run("m", "college_biology", "college_biology-0003", true, None);
        assert_eq!(legacy.mmlu_graded, None);

        let (service, _dir) = fixture(&[graded, ungraded, legacy]);
        let ranking = service.mmlu_ranking();
        assert_eq!(ranking.models.len(), 1);
        assert_eq!(
            ranking.models[0].questions, 2,
            "the ungraded result is excluded; graded and legacy both count"
        );
        assert_eq!(ranking.models[0].correct, 2);
    }

    /// Non-MMLU results never enter the ranking, whatever their success.
    #[test]
    fn non_mmlu_results_are_excluded() {
        let dir = tempfile::tempdir().unwrap();
        let run_dir = dir.path().join(result_directory("direct", "m"));
        std::fs::create_dir_all(&run_dir).unwrap();
        // A polyglot result from the same model.
        std::fs::write(
            run_dir.join("result_direct_rust_two_fer.json"),
            r#"{"exerciseName": "two-fer", "language": "rust", "success": true,
                "model": "m", "duration": 1000}"#,
        )
        .unwrap();
        write_results(
            dir.path(),
            &[mmlu_run("m", "astronomy", "astronomy-0000", true, None)],
        );

        let service = ResultService::empty(dir.path().to_path_buf());
        service.load_all_results();
        let ranking = service.mmlu_ranking();
        assert_eq!(ranking.models.len(), 1);
        assert_eq!(ranking.models[0].questions, 1, "only the MMLU question");
    }
}
