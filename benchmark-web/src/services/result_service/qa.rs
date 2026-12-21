//! QA accuracy ranking — the generic aggregation behind the `/mmlu` and
//! `/gpqa` pages and their JSON APIs (plan decision 13).
//!
//! The QA categories are correctness benchmarks, not speed ones: the only
//! honest ranking is accuracy over distinct completed questions. This module
//! aggregates the cached results of one QA [`Category`] (one result per
//! question, `exercise` = question ID, `language` = the question's group
//! label — MMLU subject, GPQA domain) per model, and pairs the point estimate
//! with a Wilson 95% confidence interval so a model that ran a handful of
//! questions is not read as precisely as one that ran the full pool.
//!
//! This is the generalized `mmlu_ranking`: the MMLU route reaches it with
//! `Category::Mmlu` (through `ResultService::mmlu_ranking`, which keeps the
//! MMLU wire types), the GPQA route with `Category::Gpqa`. The extraction is
//! acceptance-gated by `tests/qa_ranking_golden.rs`: the `/api/mmlu-ranking`
//! wire JSON is frozen byte-for-byte against a pre-extraction fixture.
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
//!
//! Grading verdicts: a result explicitly marked ungraded carries no verdict —
//! there is nothing to rank. MMLU reads its own `mmlu_graded` field; the
//! other QA categories read the additive `qa_graded` field. Results predating
//! the field (`None`) are not retroactively ungraded.

use super::ResultService;

use benchmark_types::util::recover_poisoned;
use benchmark_types::Category;
use serde::Serialize;
use std::collections::HashMap;

/// Eligibility floor for a QA ranking: the number of **distinct completed**
/// questions a model must have before it is ranked. Models below this floor
/// are listed but unranked, marked "insufficient data".
pub const MIN_DISTINCT_QUESTIONS: usize = 100;

/// z for a two-sided 95% Wilson interval (1.959963984540054).
const WILSON_Z: f64 = 1.959963984540054;

/// Wilson score interval for a binomial proportion at 95% confidence.
///
/// Unlike the normal approximation it stays inside `[0, 1]` and behaves at the
/// edges (`p = 0` or `p = 1`), which small `n` makes likely. Returns
/// `(lower, upper)`; `(0.0, 1.0)` for `n = 0` — no data, no information.
pub fn wilson_interval(successes: usize, n: usize) -> (f64, f64) {
    if n == 0 {
        return (0.0, 1.0);
    }
    let n = n as f64;
    let p = successes as f64 / n;
    let z2 = WILSON_Z * WILSON_Z;
    let denom = 1.0 + z2 / n;
    let centre = (p + z2 / (2.0 * n)) / denom;
    let margin = WILSON_Z / denom * (p * (1.0 - p) / n + z2 / (4.0 * n * n)).sqrt();
    ((centre - margin).max(0.0), (centre + margin).min(1.0))
}

/// Per-group accuracy for one model, aggregated across its QA results.
/// `questions` counts distinct completed questions in the group; `correct`
/// how many of those the model answered correctly.
#[derive(Debug, Clone, Serialize)]
pub struct QaGroupStats {
    /// The group label the result records in `language`: an MMLU subject
    /// (e.g. `college_biology`), a GPQA domain (e.g. `Biology`).
    pub group: String,
    pub questions: usize,
    pub correct: usize,
    pub accuracy: f64,
}

/// One model's row in a QA ranking.
#[derive(Debug, Clone, Serialize)]
pub struct QaModelRanking {
    /// The model name as recorded on the results (`AgentResult.model`).
    pub model: String,
    /// N: distinct completed questions across all groups.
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
    /// Per-group breakdown, sorted by group name.
    pub groups: Vec<QaGroupStats>,
}

/// The whole ranking: ranked models first (rank order), then models below the
/// eligibility floor, each marked "insufficient data".
#[derive(Debug, Clone, Serialize)]
pub struct QaRanking {
    pub models: Vec<QaModelRanking>,
    /// The eligibility floor actually applied, for display.
    pub min_questions: usize,
    pub ranked_count: usize,
    pub insufficient_count: usize,
}

/// A result candidate for one (model, question): the fields the aggregation
/// needs, plus the recency signals used to pick the newest of repeated runs.
///
/// The group field keeps its original MMLU name (`subject`) — the pre-
/// extraction test suite constructs this struct directly, and the extraction
/// must not edit it. It carries the result's `language` for every QA category:
/// MMLU subject, GPQA domain.
pub(super) struct QuestionRun {
    pub subject: String,
    pub success: bool,
    /// End timestamp as epoch **nanoseconds** (full precision); `None` when the
    /// result records no end time.
    pub epoch_ns: Option<i64>,
    /// The persister's save counter (`attempts`): a higher counter means the
    /// run was saved later. The tie-break when timestamps are equal or unknown.
    pub attempts: u64,
    /// Source file path — the final tie-break, so the winner is deterministic
    /// and independent of HashMap iteration order when everything else ties.
    pub path: String,
}

impl ResultService {
    /// Build the accuracy ranking for one QA [`Category`] from the cached
    /// results.
    ///
    /// Only results of `category` participate. Questions a model ran more
    /// than once count once (newest run wins); accuracy is correct-over-
    /// distinct, and models below [`MIN_DISTINCT_QUESTIONS`] are listed but
    /// unranked. Results explicitly marked ungraded for the category carry no
    /// verdict and are excluded.
    pub fn qa_ranking(&self, category: Category) -> QaRanking {
        // (model, question ID) -> winning run.
        let mut runs: HashMap<(String, String), QuestionRun> = HashMap::new();

        {
            let cached = recover_poisoned(self.cached_results.read());
            for c in cached.values() {
                if Category::parse(&c.category) != category {
                    continue;
                }
                if c.exercise.is_empty() {
                    continue;
                }
                // A result explicitly marked ungraded carries no verdict —
                // there is nothing to rank. Results predating the field
                // (`None`) are not retroactively ungraded.
                if is_ungraded(c, category) {
                    continue;
                }
                let epoch_ns = super::parse_epoch_ns(c.timestamp.as_deref());
                let run = QuestionRun {
                    subject: c.language.clone(),
                    success: c.successful > 0,
                    epoch_ns,
                    attempts: c.attempts,
                    path: c.path.clone(),
                };
                let key = (c.model.clone(), c.exercise.clone());
                // Newest run wins regardless of correctness or duration;
                // the comparison is a total order, so the winner never
                // depends on HashMap iteration order.
                match runs.get_mut(&key) {
                    Some(existing) => {
                        if beats(&run, existing) {
                            *existing = run;
                        }
                    }
                    None => {
                        runs.insert(key, run);
                    }
                }
            }
        }

        // Group the winning runs by model.
        let mut by_model: HashMap<String, Vec<(String, QuestionRun)>> = HashMap::new();
        for ((model, question), run) in runs {
            by_model.entry(model).or_default().push((question, run));
        }

        let mut models: Vec<QaModelRanking> = by_model
            .into_iter()
            .map(|(model, question_runs)| {
                let questions = question_runs.len();
                let correct = question_runs.iter().filter(|(_, r)| r.success).count();
                let accuracy = if questions > 0 {
                    correct as f64 / questions as f64
                } else {
                    0.0
                };
                let (ci_lower, ci_upper) = wilson_interval(correct, questions);

                // Per-group breakdown over the same distinct questions.
                let mut group_counts: HashMap<String, (usize, usize)> = HashMap::new();
                for (_, r) in &question_runs {
                    let entry = group_counts.entry(r.subject.clone()).or_default();
                    entry.0 += 1;
                    if r.success {
                        entry.1 += 1;
                    }
                }
                let mut groups: Vec<QaGroupStats> = group_counts
                    .into_iter()
                    .map(|(group, (questions, correct))| QaGroupStats {
                        group,
                        questions,
                        correct,
                        accuracy: correct as f64 / questions as f64,
                    })
                    .collect();
                groups.sort_by(|a, b| a.group.cmp(&b.group));

                QaModelRanking {
                    model,
                    questions,
                    correct,
                    accuracy,
                    ci_lower,
                    ci_upper,
                    eligible: questions >= MIN_DISTINCT_QUESTIONS,
                    rank: None,
                    groups,
                }
            })
            .collect();

        // Rank order: accuracy descending, then N descending (a bigger sample
        // breaks a tie more meaningfully than a name), then model name for
        // determinism. Ineligible models sort after every ranked one, same
        // order among themselves, but keep `rank = None`.
        models.sort_by(|a, b| {
            b.eligible
                .cmp(&a.eligible)
                .then_with(|| {
                    b.accuracy
                        .partial_cmp(&a.accuracy)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| b.questions.cmp(&a.questions))
                .then_with(|| a.model.cmp(&b.model))
        });

        let mut rank = 0;
        for m in models.iter_mut() {
            if m.eligible {
                rank += 1;
                m.rank = Some(rank);
            }
        }

        let ranked_count = models.iter().filter(|m| m.eligible).count();
        let insufficient_count = models.len() - ranked_count;
        QaRanking {
            models,
            min_questions: MIN_DISTINCT_QUESTIONS,
            ranked_count,
            insufficient_count,
        }
    }
}

/// Whether a cached result is explicitly marked ungraded for `category`: MMLU
/// carries its verdict on `mmlu_graded`; the other QA categories on the
/// additive `qa_graded` field. Only `Some(false)` is ungraded — `None`
/// (legacy) is not retroactively ungraded.
fn is_ungraded(c: &super::CachedResult, category: Category) -> bool {
    match category {
        Category::Mmlu => c.mmlu_graded == Some(false),
        _ => c.qa_graded == Some(false),
    }
}

/// Whether candidate replaces current as the winning run for one
/// (model, question): the newest saved run wins, matching ResultPersister's
/// MMLU overwrite rule — correctness and duration never decide.
///
/// Recency order (delegated to the shared [`super::recency_beats`] so the cache
/// merge and the ranking cannot drift apart):
/// 1. Full-precision end timestamp in epoch **nanoseconds**, when both runs have
///    one and they differ.
/// 2. The persisted `attempts` counter (higher = saved later) — the tie-break
///    for equal or unknown timestamps.
/// 3. Source path, so a full tie resolves deterministically instead of
///    depending on HashMap iteration order.
pub(super) fn beats(candidate: &QuestionRun, current: &QuestionRun) -> bool {
    super::recency_beats(
        (
            candidate.epoch_ns,
            candidate.attempts,
            candidate.path.as_str(),
        ),
        (current.epoch_ns, current.attempts, current.path.as_str()),
    )
}

// =============================================================================
// Tests
// =============================================================================
//
// The MMLU-side behaviour (floor, ordering, dedup/recency, ungraded MMLU,
// legacy results) stays covered by the frozen suite in `mmlu.rs`; the golden
// wire gate lives in `tests/qa_ranking_golden.rs`. These tests cover what the
// generalization added: the GPQA category over the same aggregation.

#[cfg(test)]
mod tests {
    use super::*;
    use benchmark_types::agent::AgentResult;
    use benchmark_types::util::result_directory;

    /// One QA question run, persisted the way the runner writes it
    /// (`{agent}-{model}/{category}/`).
    fn qa_run(
        category: Category,
        model: &str,
        group: &str,
        question: &str,
        success: bool,
        end_time: Option<&str>,
    ) -> AgentResult {
        let mut b = AgentResult::builder()
            .category(category)
            .exercise_name(question.to_string())
            .language(group.to_string())
            .success(success)
            .duration_ms(1_000)
            .model(model.to_string());
        if let Some(t) = end_time {
            b = b.end_time(t.to_string());
        }
        b.build()
    }

    /// Write runs into a fresh results dir (each under its category
    /// namespace) and return a loaded service.
    fn fixture(runs: &[AgentResult]) -> (ResultService, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        for r in runs {
            let run_dir = dir
                .path()
                .join(result_directory("direct", &r.model))
                .join(r.category.to_string());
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

    /// The GPQA ranking groups by domain (the result's `language`), applies
    /// the same floor, and ranks the same way: accuracy descending, N as the
    /// tie-break, below-floor models listed but unranked.
    #[test]
    fn gpqa_ranking_breaks_down_by_domain_and_ranks_by_accuracy() {
        let mut runs: Vec<AgentResult> = Vec::new();
        // "strong": 120 GPQA questions — Biology 19, Chemistry 93, Physics 8
        // (a scaled-down pool shape), 60% correct overall, Physics best.
        let domains = [
            ("Biology", 19usize, 10usize),
            ("Chemistry", 93, 50),
            ("Physics", 8, 5),
        ];
        for (domain, total, correct) in domains {
            for i in 0..total {
                runs.push(qa_run(
                    Category::Gpqa,
                    "strong",
                    domain,
                    &format!("{}_q{i:03}", domain.to_lowercase()),
                    i < correct,
                    None,
                ));
            }
        }
        // "weak": 120 questions, 30% correct -> ranked below strong.
        for i in 0..120 {
            runs.push(qa_run(
                Category::Gpqa,
                "weak",
                "Chemistry",
                &format!("chemistry-q{i:03}"),
                i < 36,
                None,
            ));
        }
        // "tiny": 50 questions all correct -> below the floor, unranked.
        for i in 0..50 {
            runs.push(qa_run(
                Category::Gpqa,
                "tiny",
                "Physics",
                &format!("physics-q{i:03}"),
                true,
                None,
            ));
        }

        let (service, _dir) = fixture(&runs);
        let ranking = service.qa_ranking(Category::Gpqa);

        assert_eq!(ranking.min_questions, MIN_DISTINCT_QUESTIONS);
        assert_eq!(ranking.ranked_count, 2);
        assert_eq!(ranking.insufficient_count, 1);
        assert_eq!(ranking.models[0].model, "strong");
        assert_eq!(ranking.models[0].rank, Some(1));
        assert_eq!(ranking.models[1].model, "weak");
        assert_eq!(ranking.models[1].rank, Some(2));
        assert_eq!(ranking.models[2].model, "tiny");
        assert_eq!(ranking.models[2].rank, None);
        assert!(!ranking.models[2].eligible);

        let strong = &ranking.models[0];
        assert_eq!(strong.questions, 120);
        assert_eq!(strong.correct, 65);
        // Per-domain breakdown over the same distinct questions, sorted by
        // domain name: Biology, Chemistry, Physics.
        assert_eq!(strong.groups.len(), 3);
        assert_eq!(strong.groups[0].group, "Biology");
        assert_eq!(strong.groups[0].questions, 19);
        assert_eq!(strong.groups[0].correct, 10);
        assert_eq!(strong.groups[1].group, "Chemistry");
        assert_eq!(strong.groups[1].questions, 93);
        assert_eq!(strong.groups[1].correct, 50);
        assert_eq!(strong.groups[2].group, "Physics");
        assert_eq!(strong.groups[2].questions, 8);
        assert_eq!(strong.groups[2].correct, 5);
        let (lo, hi) = wilson_interval(65, 120);
        assert!((strong.ci_lower - lo).abs() < 1e-12);
        assert!((strong.ci_upper - hi).abs() < 1e-12);
    }

    /// The category filter is exact: GPQA results never enter the MMLU
    /// ranking and MMLU results never enter the GPQA ranking, whatever their
    /// success.
    #[test]
    fn each_category_ranking_only_sees_its_own_results() {
        let runs = [
            qa_run(Category::Gpqa, "m", "Biology", "biology-0001", true, None),
            qa_run(
                Category::Mmlu,
                "m",
                "college_biology",
                "college_biology-0001",
                true,
                None,
            ),
        ];
        let (service, _dir) = fixture(&runs);

        let gpqa = service.qa_ranking(Category::Gpqa);
        assert_eq!(gpqa.models.len(), 1);
        assert_eq!(gpqa.models[0].questions, 1);
        assert_eq!(gpqa.models[0].groups[0].group, "Biology");

        let mmlu = service.qa_ranking(Category::Mmlu);
        assert_eq!(mmlu.models.len(), 1);
        assert_eq!(mmlu.models[0].questions, 1);
        assert_eq!(mmlu.models[0].groups[0].group, "college_biology");
    }

    /// The additive QA verdict field: a GPQA result explicitly marked
    /// ungraded (`qa_graded == Some(false)`) is excluded even when it says
    /// `success`, while graded results and legacy results (field absent)
    /// count. MMLU's own `mmlu_graded` field plays no role here.
    #[test]
    fn gpqa_ungraded_results_are_excluded_via_qa_graded() {
        let mut graded = qa_run(Category::Gpqa, "m", "Chemistry", "chem-0001", true, None);
        graded.qa_graded = Some(true);
        let mut ungraded = qa_run(Category::Gpqa, "m", "Chemistry", "chem-0002", true, None);
        ungraded.qa_graded = Some(false);
        // A stray MMLU verdict on a GPQA result must not be read as its verdict.
        let mut mmlu_verdict = qa_run(Category::Gpqa, "m", "Chemistry", "chem-0003", true, None);
        mmlu_verdict.mmlu_graded = Some(false);
        // Legacy: no QA verdict field at all — not retroactively ungraded.
        let legacy = qa_run(Category::Gpqa, "m", "Chemistry", "chem-0004", true, None);

        let (service, _dir) = fixture(&[graded, ungraded, mmlu_verdict, legacy]);
        let ranking = service.qa_ranking(Category::Gpqa);
        assert_eq!(ranking.models.len(), 1);
        assert_eq!(
            ranking.models[0].questions, 3,
            "the qa_graded=false result is excluded; graded, legacy and \
             mmlu_verdict-carrying results all count"
        );
        assert_eq!(ranking.models[0].correct, 3);
    }

    /// Result-namespace regression: GPQA results persist under
    /// `results/{agent}-{model}/gpqa/` and must cache under their own run
    /// directory — two models' results for the SAME question are distinct
    /// cache entries, and both models appear in the ranking.
    ///
    /// Before the `derive_run_directory` fix, `gpqa` was not recognised as a
    /// category subdirectory name, so every GPQA result cached under the
    /// constant directory `gpqa`: same-question runs across models collided on
    /// one legacy cache key and one model's result silently evicted the
    /// other's.
    #[test]
    fn gpqa_results_cache_under_their_own_run_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        for (run_dir, model, success) in [
            ("direct-alpha", "alpha", true),
            ("direct-beta", "beta", false),
        ] {
            let d = dir.path().join(run_dir).join("gpqa");
            std::fs::create_dir_all(&d).unwrap();
            let r = qa_run(
                Category::Gpqa,
                model,
                "Physics",
                "physics-0001",
                success,
                Some("2026-01-01T00:00:00+00:00"),
            );
            std::fs::write(
                d.join("result_direct_Physics_physics-0001.json"),
                serde_json::to_string(&r).unwrap(),
            )
            .unwrap();
        }

        let service = ResultService::empty(dir.path().to_path_buf());
        service.load_all_results();

        // Both results survive the load, each cached under its own run dir.
        let cached = recover_poisoned(service.cached_results.read());
        let mut dirs: Vec<&str> = cached.values().map(|c| c.directory.as_str()).collect();
        dirs.sort();
        assert_eq!(
            dirs,
            vec!["direct-alpha", "direct-beta"],
            "each GPQA result caches under its agent-model run directory"
        );
        drop(cached);

        // And both models reach the ranking with their own verdict.
        let ranking = service.qa_ranking(Category::Gpqa);
        assert_eq!(ranking.models.len(), 2);
        let alpha = ranking.models.iter().find(|m| m.model == "alpha").unwrap();
        let beta = ranking.models.iter().find(|m| m.model == "beta").unwrap();
        assert_eq!(alpha.correct, 1);
        assert_eq!(beta.correct, 0);
    }

    /// GPQA dedup follows the same newest-run-wins rule across run
    /// directories (the scheduler's retry path can produce one): the newer
    /// wrong run of a question replaces the older correct one.
    #[test]
    fn gpqa_reruns_deduplicate_newest_wins() {
        let dir = tempfile::tempdir().expect("tempdir");
        let older = qa_run(
            Category::Gpqa,
            "m",
            "Physics",
            "physics-0001",
            true,
            Some("2026-01-01T00:00:00+00:00"),
        );
        let newer = qa_run(
            Category::Gpqa,
            "m",
            "Physics",
            "physics-0001",
            false,
            Some("2026-01-02T00:00:00+00:00"),
        );
        for (run_dir, r) in [("direct-m", &older), ("pi-m", &newer)] {
            let d = dir.path().join(run_dir).join("gpqa");
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(
                d.join(format!(
                    "result_direct_{}_{}.json",
                    r.language, r.exercise_name
                )),
                serde_json::to_string(r).unwrap(),
            )
            .unwrap();
        }

        let service = ResultService::empty(dir.path().to_path_buf());
        service.load_all_results();
        let ranking = service.qa_ranking(Category::Gpqa);
        assert_eq!(ranking.models.len(), 1);
        assert_eq!(ranking.models[0].questions, 1, "deduplicated to one run");
        assert_eq!(
            ranking.models[0].correct, 0,
            "the newer (wrong) run wins regardless of correctness"
        );
    }
}
