//! Cross-model scoring and coverage, which back the scoring and compare views.
//!
//! # The formula
//!
//! Two dimensions are measured per exercise against the best *successful* run of
//! that exercise, as a ratio:
//!
//! ```text
//! speed_score = fastest successful duration / this duration   (2x slower -> 0.5)
//! token_score = fewest successful tokens   / this tokens      (2x more   -> 0.5)
//! ```
//!
//! A ratio rather than a min-max spread, because a spread is field-relative in
//! the worst way: it pins the slowest run to zero, and every model's score moves
//! when a competitor is added or filtered out. A ratio says something absolute
//! ("twice as slow") and only changes when the *fastest* run of that exercise
//! appears or disappears from the view.
//!
//! # The ranking
//!
//! A weighted sum cannot express "flawless beats flawed" — with weights alone a
//! model failing a fifth of the set out-earns a flawless one on speed. So the
//! tier is a sort key, not a weight:
//!
//! * **perfect tier** — passed every expected exercise: `SPEED_WEIGHT`/`TOKEN_WEIGHT`
//! * **every other model** — correctness joins in, see `IMPERFECT_*`
//!
//! Any perfect model ranks above every non-perfect one regardless of composite
//! score. Within a tier the composite decides, and model time dominates it:
//! tokens are worth less than a ~5% difference in model speed, so a model whose
//! API calls are faster is never passed by a model that merely spends fewer
//! tokens. Wall time and tool time are displayed but are not the speed axis.
//!
//! Two kinds of result are excluded. Advent of Code 2015 days are not exercises on
//! a track, so their successes cannot be counted against an Exercism denominator
//! ([`IndividualResult::is_aoc2015`]). And the reference agent's baseline runs —
//! which copy the reference solution and call no model — are excluded
//! ([`IndividualResult::is_reference_agent`]): correct by construction, they would
//! otherwise sit on top of the perfect tier and set the duration every scored
//! model is measured against.

use super::{CompletenessInfo, IndividualResult, ModelScore, ResultService, ScoredResult};

use benchmark_types::config::QuickBenchConfig;
use benchmark_types::util::recover_poisoned;
use std::collections::HashMap;

/// Weight of model speed within one correctness tier.
const SPEED_WEIGHT: f64 = 0.95;

/// Weight of token efficiency within one correctness tier.
///
/// Deliberately tiny: its whole range (`0.05`) is worth less than a 5% difference
/// on the model-time axis, which is what makes tokens a tie-breaker instead of a
/// second target to optimise. Raising this is how a model that is slower but
/// cheaper starts winning, which is the balance the previous 20%/10% split got
/// backwards.
const TOKEN_WEIGHT: f64 = 0.05;

/// Correctness weight for models that failed or missed at least one exercise.
const IMPERFECT_CORRECTNESS_WEIGHT: f64 = 0.70;

/// Speed weight in that same tier: a 2x speed advantage (`1.0` vs `0.5`) is worth
/// about 18 points of correctness, so speed can trade against correctness but can
/// never lift a model across the tier boundary.
const IMPERFECT_SPEED_WEIGHT: f64 = 0.25;

/// Token weight in that same tier.
const IMPERFECT_TOKEN_WEIGHT: f64 = 0.05;

/// The reference runs a score is taken against: the best successful run of one
/// exercise, measured on model time when available. A failure can never be a
/// reference, so a slow model is not dragged down by a competitor that did not
/// finish.
#[derive(Default, Clone, Copy)]
struct ExerciseReference {
    duration: Option<f64>,
    tokens: Option<u64>,
}

/// The speed axis: model time when the trace recorded it, wall time as a fallback for old
/// results. Tool/build time is deliberately excluded so an RK3588s build does not score as a
/// slower model.
fn scoring_time(result: &IndividualResult) -> Option<f64> {
    result
        .sort_model_time
        .filter(|d| *d > 0.0)
        .or_else(|| result.sort_duration.filter(|d| *d > 0.0))
}

/// Which results a scoring view includes. `None` is the Exercism family — AoC days,
/// SWE-bench instances and the QA-category questions (MMLU, GPQA, MMLU-Pro, AIME)
/// never pollute it; `Some("aoc2015")` and `Some("sweb")` score only their own
/// category. SWE-bench instances explicitly marked not graded (the known-broken
/// pyvista oracle) are excluded from scoring as well. The QA categories have no
/// scoring category at all: each ranks on its own accuracy page.
fn in_scored_category(result: &IndividualResult, category: Option<&str>) -> bool {
    match category {
        None | Some("") => !result.is_aoc2015() && !result.is_sweb() && !result.is_qa(),
        Some("aoc2015") => result.is_aoc2015(),
        Some("sweb") => {
            result.is_sweb() && !benchmark_core::sweb_runner::is_not_graded(&result.exercise)
        }
        Some(_) => false,
    }
}

impl ResultService {
    /// Calculate composite scores for all individual results.
    ///
    /// Scored models only: neither AoC 2015 days (their own category, their own
    /// denominator) nor the reference agent's baselines take part; SWE-bench
    /// instances are scored only when `category` selects them.
    pub fn calculate_scores(
        &self,
        language: Option<&str>,
        agent: Option<&str>,
        model: Option<&str>,
        exercise: Option<&str>,
        quick_only: bool,
        category: Option<&str>,
    ) -> Vec<ScoredResult> {
        // Quick-bench is an Exercism subset; it has no meaning for AoC days or SWE-bench
        // instances, so it is only honoured in the Exercism view.
        let quick = quick_only && category.is_none();
        let results: Vec<IndividualResult> = self
            .list_individual_results(language, agent, model, exercise, quick, category)
            .into_iter()
            .filter(|r| in_scored_category(r, category) && !r.is_reference_agent())
            .collect();

        if results.is_empty() {
            return vec![];
        }

        // Best successful run per (language, exercise), which is what every run
        // of that exercise is measured against.
        let mut references: HashMap<(String, String), ExerciseReference> = HashMap::new();
        for r in &results {
            if !r.success {
                continue;
            }
            let reference = references
                .entry((r.language.clone(), r.exercise.clone()))
                .or_default();
            if let Some(duration) = scoring_time(r) {
                reference.duration = Some(
                    reference
                        .duration
                        .map_or(duration, |best| best.min(duration)),
                );
            }
            if r.output_tokens > 0 {
                reference.tokens = Some(
                    reference
                        .tokens
                        .map_or(r.output_tokens, |best| best.min(r.output_tokens)),
                );
            }
        }

        results
            .into_iter()
            .map(|r| {
                let success_rate = if r.total_exercises > 0 {
                    r.successful as f64 / r.total_exercises as f64
                } else {
                    0.0
                };

                // Normalizing per exercise keeps this apples-to-apples: a C++
                // build is never compared against a trivial Python script's
                // token count or wall-clock.
                let reference = references
                    .get(&(r.language.clone(), r.exercise.clone()))
                    .copied();

                let speed_score = match (r.success, scoring_time(&r)) {
                    (true, Some(duration)) => reference
                        .and_then(|b| b.duration)
                        .map_or(0.0, |best| best / duration),
                    _ => 0.0,
                };
                let token_score =
                    match (r.success, (r.output_tokens > 0).then_some(r.output_tokens)) {
                        (true, Some(tokens)) => reference
                            .and_then(|b| b.tokens)
                            .map_or(0.0, |best| best as f64 / tokens as f64),
                        _ => 0.0,
                    };

                // One exercise is pass or fail, so its composite is just the two
                // measured axes; a failure scores nothing and sorts below every
                // pass on the same exercise.
                let composite_score = if r.success {
                    SPEED_WEIGHT * speed_score + TOKEN_WEIGHT * token_score
                } else {
                    0.0
                };

                ScoredResult {
                    agent: r.agent,
                    model: r.model,
                    language: r.language,
                    exercise: r.exercise,
                    success: r.success,
                    successful: r.successful,
                    success_rate,
                    speed_score,
                    token_score,
                    composite_score,
                    duration: r.duration,
                    duration_seconds: r.sort_duration.filter(|d| *d > 0.0),
                    model_time: r.model_time,
                    model_time_seconds: r.sort_model_time.filter(|d| *d > 0.0),
                    tool_time: r.tool_time,
                    tool_time_seconds: r.sort_tool_time.filter(|d| *d > 0.0),
                    output_tokens: r.output_tokens,
                    input_chars: r.input_chars,
                    output_chars: r.output_chars,
                    tokens_per_sec: r.tokens_per_sec,
                    detail_url: r.detail_url,
                }
            })
            .collect()
    }

    /// Get aggregated scoring statistics by model, **in rank order**.
    ///
    /// Rank order is the tier rule from this module's header: perfect models
    /// first, then composite score descending. Callers render it as-is, so the
    /// guarantee does not depend on every route remembering to sort.
    ///
    /// The success-rate denominator is the **complete** expected benchmark
    /// (the authoritative exercise list from the exercise runner), not the set
    /// of results that happen to be cached. Using cached results as the
    /// denominator lets a model that skips exercises look perfect — the
    /// denominator shrinks to whatever it actually ran — so the full expected
    /// set must be used to properly penalize skipped exercises.
    ///
    /// Speed and token scores average over the model's *successful* runs only.
    /// Averaging over every attempt instead — as this did before — silently
    /// charged a model for its own coverage: `speed_score` is 0 for a failure, so
    /// attempting more exercises diluted the speed score of a model that was
    /// fastest on everything it passed. Missing exercises are already penalised
    /// once, by the denominator above.
    ///
    /// `total_duration` is wall time over *every* attempt, the same set
    /// `total_tokens` counts, because that is the time the run cost. Model and tool
    /// totals are reported separately; the speed score uses model time only.
    pub fn get_model_scores(
        &self,
        language: Option<&str>,
        agent: Option<&str>,
        quick_only: bool,
        category: Option<&str>,
        expected_exercises: &HashMap<String, Vec<String>>,
    ) -> Vec<ModelScore> {
        let quick = quick_only && category.is_none();
        // Build the complete expected benchmark key set (language-qualified)
        // from the authoritative exercise list, respecting the language filter.
        let mut expected_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
        for (lang, exercises) in expected_exercises {
            let matches_language = language.is_none_or(|l| l.is_empty() || l == lang);
            if !matches_language {
                continue;
            }
            for ex in exercises {
                if !quick || Self::is_quick_bench_exercise(lang, ex) {
                    expected_keys.insert(format!("{}:{}", lang, ex));
                }
            }
        }
        let benchmark_size = expected_keys.len() as u32;

        tracing::info!(
            "Calculated benchmark size from expected exercise set: {} (quick_only={}, language={:?})",
            benchmark_size, quick_only, language
        );

        let scored_results = self.calculate_scores(language, agent, None, None, quick, category);

        // Aggregate by model.
        #[derive(Default)]
        struct ModelAgg {
            successful: i32,
            runs: u32,
            /// Sums and the counts they are divided by cover successful runs
            /// only; see the doc comment on `get_model_scores`.
            speed: f64,
            speed_runs: u32,
            token: f64,
            token_runs: u32,
            /// Wall-clock over **every** attempt, not just the successful ones the
            /// two sums above average; see `ModelScore::total_duration`.
            duration: f64,
            model_time: f64,
            tool_time: f64,
            tokens: u64,
            input_chars: u64,
            output_chars: u64,
        }
        let mut model_map: HashMap<String, ModelAgg> = HashMap::new();

        for result in &scored_results {
            let key = format!("{} - {}", result.agent, result.model);
            let e = model_map.entry(key).or_default();

            e.runs += 1; // Count this run (total exercises attempted)
            e.tokens += result.output_tokens;
            e.input_chars += result.input_chars;
            e.output_chars += result.output_chars;
            e.duration += result.duration_seconds.unwrap_or(0.0);
            e.model_time += result.model_time_seconds.unwrap_or(0.0);
            e.tool_time += result.tool_time_seconds.unwrap_or(0.0);

            // Count this as a successful exercise if the run succeeded, and only
            // let successes carry a speed or token score.
            if !result.success {
                continue;
            }
            e.successful += 1;
            e.speed += result.speed_score;
            e.speed_runs += 1;
            e.token += result.token_score;
            e.token_runs += 1;
        }

        let mut scores: Vec<ModelScore> = model_map
            .into_iter()
            .map(|(name, a)| {
                let avg_success_rate = if benchmark_size > 0 {
                    let rate = a.successful as f64 / benchmark_size as f64;
                    rate.min(1.0)
                } else {
                    0.0
                };
                let avg_speed = if a.speed_runs > 0 {
                    a.speed / a.speed_runs as f64
                } else {
                    0.0
                };
                let avg_token = if a.token_runs > 0 {
                    a.token / a.token_runs as f64
                } else {
                    0.0
                };

                // Flawless means every expected exercise passed. An empty
                // expected set is not flawless — there is nothing to have passed,
                // so nothing gets promoted into the tier on a 0/0.
                let perfect = benchmark_size > 0 && avg_success_rate >= 1.0;

                let avg_composite_score = if perfect {
                    SPEED_WEIGHT * avg_speed + TOKEN_WEIGHT * avg_token
                } else if avg_success_rate > 0.0 {
                    IMPERFECT_CORRECTNESS_WEIGHT * avg_success_rate
                        + IMPERFECT_SPEED_WEIGHT * avg_speed
                        + IMPERFECT_TOKEN_WEIGHT * avg_token
                } else {
                    0.0
                };

                ModelScore {
                    name,
                    perfect,
                    avg_composite_score,
                    avg_success_rate,
                    avg_speed_score: avg_speed,
                    avg_token_score: avg_token,
                    total_duration: a.duration,
                    total_duration_formatted: Self::format_duration(a.duration),
                    total_model_time: a.model_time,
                    total_model_time_formatted: Self::format_duration(a.model_time),
                    total_tool_time: a.tool_time,
                    total_tool_time_formatted: Self::format_duration(a.tool_time),
                    total_tokens: a.tokens,
                    total_chars: a.input_chars + a.output_chars,
                    total_runs: a.runs,
                }
            })
            .collect();

        // Perfect models first, then by composite. `perfect` sorts `true` before
        // `false` when reversed, which is the tier order.
        scores.sort_by(|a, b| {
            b.perfect.cmp(&a.perfect).then_with(|| {
                b.avg_composite_score
                    .partial_cmp(&a.avg_composite_score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
        });
        scores
    }

    /// Get completeness info: which agent-model combinations have results for all exercises.
    ///
    /// `expected_exercises` provides the authoritative exercise list per language
    /// (from ExerciseRunner::get_exercises_for_language). When None and not in
    /// quick-only mode, falls back to discovered exercises from results.
    pub fn get_completeness_info(
        &self,
        quick_only: bool,
        expected_exercises: Option<HashMap<String, Vec<String>>>,
    ) -> Vec<CompletenessInfo> {
        let cached = recover_poisoned(self.cached_results.read());

        // Determine the total expected exercise count.
        // If quick_only, sum up QuickBenchConfig counts per language.
        // Otherwise, use all discovered exercises (deduplicated by name).
        let mut all_exercise_names: std::collections::HashSet<String> =
            std::collections::HashSet::new();

        if quick_only {
            // Build expected set from QuickBenchConfig
            if let Some(ref expected) = expected_exercises {
                for lang in expected.keys() {
                    let quick = QuickBenchConfig::get_exercises_for_language(lang);
                    for ex in quick {
                        all_exercise_names.insert(ex);
                    }
                }
            }
        } else {
            // Use authoritative list from exercise runner if available
            if let Some(ref expected) = expected_exercises {
                for exercises in expected.values() {
                    for ex in exercises {
                        all_exercise_names.insert(ex.clone());
                    }
                }
            } else {
                // Fallback: use all discovered exercise names from results
                for cr in cached.values() {
                    if !cr.exercise.is_empty() {
                        all_exercise_names.insert(cr.exercise.clone());
                    }
                }
            }
        }

        let total_expected = all_exercise_names.len();

        // Build map of agent-model -> set of exercises that have results
        let mut key_exercises: HashMap<String, std::collections::HashSet<String>> = HashMap::new();
        for cr in cached.values() {
            if cr.exercise.is_empty() {
                continue;
            }
            let key = format!("{} - {}", cr.agent, cr.model);
            key_exercises
                .entry(key)
                .or_default()
                .insert(cr.exercise.clone());
        }

        // Find keys that have ALL expected exercises
        let complete_keys: Vec<String> = key_exercises
            .into_iter()
            .filter(|(_, exercises)| all_exercise_names.is_subset(exercises))
            .map(|(key, _)| key)
            .collect();

        vec![CompletenessInfo {
            total_exercises: total_expected,
            complete_keys,
        }]
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use benchmark_types::agent::AgentResult;
    use benchmark_types::Category;
    use std::path::{Path, PathBuf};

    /// A persisted run plus the agent it was filed under. The loader reads the
    /// agent from the result filename, and `AgentResult` does not carry it, so a
    /// fixture has to say which agent produced it.
    struct FixtureRun {
        agent: &'static str,
        result: AgentResult,
    }

    /// A `pi` run of `language/exercise` by `model`.
    fn run(
        model: &str,
        language: &str,
        exercise: &str,
        duration_ms: u64,
        tokens: u64,
        success: bool,
    ) -> FixtureRun {
        FixtureRun {
            agent: "pi",
            result: AgentResult::builder()
                .exercise_name(exercise.to_string())
                .language(language.to_string())
                .success(success)
                .duration_ms(duration_ms)
                .output_tokens(tokens)
                .model(model.to_string())
                .build(),
        }
    }

    /// A run with explicit wall/model/tool timings.
    #[allow(clippy::too_many_arguments)] // fixture helper mirrors the timing dimensions
    fn run_timed(
        model: &str,
        language: &str,
        exercise: &str,
        wall_ms: u64,
        model_ms: u64,
        tool_ms: u64,
        tokens: u64,
        success: bool,
    ) -> FixtureRun {
        FixtureRun {
            agent: "pi",
            result: AgentResult::builder()
                .exercise_name(exercise.to_string())
                .language(language.to_string())
                .success(success)
                .duration_ms(wall_ms)
                .model_time_ms(model_ms)
                .tool_time_ms(tool_ms)
                .output_tokens(tokens)
                .model(model.to_string())
                .build(),
        }
    }

    /// An Advent of Code day, which lives in its own category and directory.
    fn aoc_run(model: &str, day: &str, duration_ms: u64, tokens: u64) -> FixtureRun {
        FixtureRun {
            agent: "pi",
            result: AgentResult::builder()
                .category(Category::Aoc2015)
                .exercise_name(day.to_string())
                .language("aoc2015".to_string())
                .success(true)
                .duration_ms(duration_ms)
                .output_tokens(tokens)
                .model(model.to_string())
                .build(),
        }
    }

    /// A SWE-bench Lite instance, in its own category and directory.
    fn sweb_run(model: &str, iid: &str, duration_ms: u64, tokens: u64) -> FixtureRun {
        FixtureRun {
            agent: "pi",
            result: AgentResult::builder()
                .category(Category::Sweb)
                .exercise_name(iid.to_string())
                .language("sweb".to_string())
                .success(true)
                .duration_ms(duration_ms)
                .output_tokens(tokens)
                .model(model.to_string())
                .build(),
        }
    }

    /// An MMLU question, in its own category and directory, under the `direct`
    /// agent like every MMLU run.
    fn mmlu_run(model: &str, question: &str, subject: &str, duration_ms: u64) -> FixtureRun {
        FixtureRun {
            agent: "direct",
            result: AgentResult::builder()
                .category(Category::Mmlu)
                .exercise_name(question.to_string())
                .language(subject.to_string())
                .success(true)
                .duration_ms(duration_ms)
                .model(model.to_string())
                .build(),
        }
    }

    /// A question from one of the three new QA categories (GPQA / MMLU-Pro /
    /// AIME), in its own category and directory, under the `direct` agent like
    /// every QA run.
    fn qa_run(
        model: &str,
        category: Category,
        question: &str,
        group: &str,
        duration_ms: u64,
    ) -> FixtureRun {
        FixtureRun {
            agent: "direct",
            result: AgentResult::builder()
                .category(category)
                .exercise_name(question.to_string())
                .language(group.to_string())
                .success(true)
                .duration_ms(duration_ms)
                .model(model.to_string())
                .build(),
        }
    }

    /// A reference-agent baseline: it copies the reference solution and calls no
    /// model, so it is correct by construction and takes no output tokens.
    fn reference_run(language: &str, exercise: &str, duration_ms: u64) -> FixtureRun {
        FixtureRun {
            agent: "reference",
            result: AgentResult::builder()
                .exercise_name(exercise.to_string())
                .language(language.to_string())
                .success(true)
                .duration_ms(duration_ms)
                .model("reference".to_string())
                .build(),
        }
    }

    /// Persist runs the way the runner does: `{agent}-{model}/result_{agent}_{lang}_{ex}.json`,
    /// with non-default categories namespacing their own subdirectory.
    fn write_runs(dir: &Path, runs: &[FixtureRun]) {
        for run in runs {
            let result = &run.result;
            let run_dir = dir.join(benchmark_types::util::result_directory(
                run.agent,
                &result.model,
            ));
            let target = if result.category != Category::Polyglot {
                run_dir.join(result.category.to_string())
            } else {
                run_dir
            };
            std::fs::create_dir_all(&target).unwrap();
            let filename = format!(
                "result_{}_{}_{}.json",
                run.agent, result.language, result.exercise_name
            );
            std::fs::write(
                target.join(filename),
                serde_json::to_string(result).unwrap(),
            )
            .unwrap();
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "scoring-{}-{}-{}",
            tag,
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// The expected benchmark: one track, these exercises.
    fn expected(exercises: &[&str]) -> HashMap<String, Vec<String>> {
        HashMap::from([(
            "rust".to_string(),
            exercises.iter().map(|e| e.to_string()).collect(),
        )])
    }

    /// A service over `runs`, loaded synchronously so scoring is deterministic.
    fn fixture(runs: &[FixtureRun]) -> (ResultService, PathBuf) {
        let dir = temp_dir("fixture");
        write_runs(&dir, runs);
        let service = ResultService::empty(dir.clone());
        service.load_all_results();
        (service, dir)
    }

    /// Model scores for `runs` in rank order, against a one-track expected set.
    fn model_scores(
        runs: &[FixtureRun],
        expected: &HashMap<String, Vec<String>>,
    ) -> Vec<ModelScore> {
        let (service, dir) = fixture(runs);
        let scores = service.get_model_scores(None, None, false, None, expected);
        std::fs::remove_dir_all(&dir).ok();
        scores
    }

    fn rows(runs: &[FixtureRun]) -> Vec<ScoredResult> {
        let (service, dir) = fixture(runs);
        let rows = service.calculate_scores(None, None, None, None, false, None);
        std::fs::remove_dir_all(&dir).ok();
        rows
    }

    /// The one scored row for `model` on `exercise`.
    fn row(runs: &[FixtureRun], model: &str, exercise: &str) -> ScoredResult {
        let mut rows = rows(runs);
        rows.retain(|r| r.model == model && r.exercise == exercise);
        assert_eq!(
            rows.len(),
            1,
            "expected exactly one row for {model}/{exercise}"
        );
        rows.pop().unwrap()
    }

    /// The rule the tier exists for: a flawless model is never ranked below a
    /// faster one that failed something — even though its composite score is
    /// lower, which is exactly why correctness cannot be a weight.
    #[test]
    fn flawless_ranks_above_a_faster_model_that_failed_something() {
        let runs = [
            run("flawless", "rust", "one", 10_000, 1_000, true),
            run("flawless", "rust", "two", 10_000, 1_000, true),
            run("flaky", "rust", "one", 1_000, 100, true),
            run("flaky", "rust", "two", 1_000, 100, false),
        ];

        let scores = model_scores(&runs, &expected(&["one", "two"]));
        assert_eq!(scores.len(), 2);
        assert_eq!(scores[0].name, "pi - flawless");
        assert_eq!(scores[1].name, "pi - flaky");
        assert!(scores[0].perfect && !scores[1].perfect);
        assert!((scores[1].avg_success_rate - 0.5).abs() < 1e-9);

        // Rank is not the number: the flawed model out-earns the flawless one on
        // speed and tokens, and ranks below it anyway.
        assert!(
            scores[1].avg_composite_score > scores[0].avg_composite_score,
            "expected the fast-but-flaky composite to lead on the raw number, got {:?}",
            scores
                .iter()
                .map(|s| (s.name.clone(), s.avg_composite_score))
                .collect::<Vec<_>>()
        );
    }

    /// Inside the perfect tier wall-clock decides: 4x the tokens is worth less
    /// than being 10% slower.
    #[test]
    fn within_the_perfect_tier_faster_beats_cheaper() {
        let runs = [
            run("swift", "rust", "one", 2_000, 4_000, true),
            run("thrifty", "rust", "one", 2_200, 1_000, true),
        ];

        let scores = model_scores(&runs, &expected(&["one"]));
        assert_eq!(scores[0].name, "pi - swift");
        assert!(scores.iter().all(|s| s.perfect));

        let swift = &scores[0];
        let thrifty = &scores[1];
        assert!((swift.avg_speed_score - 1.0).abs() < 1e-9);
        assert!((thrifty.avg_speed_score - 2.0 / 2.2).abs() < 1e-9);
        assert!((thrifty.avg_token_score - 1.0).abs() < 1e-9);
        assert!((swift.avg_token_score - 0.25).abs() < 1e-9);
        assert!(swift.avg_composite_score > thrifty.avg_composite_score);
    }

    /// Speed uses model time, not wall time: a run whose build is slow but whose
    /// model is fast must beat a run whose model is slow but whose build is fast.
    #[test]
    fn model_time_is_the_speed_axis_not_wall_time() {
        let runs = [
            run_timed(
                "fast-model-slow-build",
                "rust",
                "one",
                10_000,
                2_000,
                8_000,
                100,
                true,
            ),
            run_timed(
                "slow-model-fast-build",
                "rust",
                "one",
                4_000,
                8_000,
                0,
                100,
                true,
            ),
        ];

        let scored = rows(&runs);
        let fast_model = scored
            .iter()
            .find(|r| r.model == "fast-model-slow-build")
            .unwrap();
        let slow_model = scored
            .iter()
            .find(|r| r.model == "slow-model-fast-build")
            .unwrap();

        assert_eq!(fast_model.model_time_seconds, Some(2.0));
        assert_eq!(fast_model.tool_time_seconds, Some(8.0));
        assert!((fast_model.speed_score - 1.0).abs() < 1e-9);
        assert!((slow_model.speed_score - 0.25).abs() < 1e-9);

        let scores = model_scores(&runs, &expected(&["one"]));
        let fast = scores
            .iter()
            .find(|s| s.name == "pi - fast-model-slow-build")
            .unwrap();
        assert_eq!(fast.total_model_time_formatted, "2s");
        assert_eq!(fast.total_tool_time_formatted, "8s");
        assert_eq!(fast.total_duration_formatted, "10s");
    }

    /// Total execution time is the wall-clock the operator actually waited out, so
    /// it sums every attempt — failures included, exactly as `total_tokens` does —
    /// even though the speed score it is printed under counts successes only.
    #[test]
    fn total_duration_counts_every_attempt() {
        let runs = [
            run("swift", "rust", "a", 30_000, 100, true),
            run("swift", "rust", "b", 90_000, 100, false),
        ];

        let scores = model_scores(&runs, &expected(&["a", "b"]));
        assert_eq!(scores.len(), 1);
        let swift = &scores[0];

        assert!((swift.total_duration - 120.0).abs() < 1e-9);
        assert_eq!(swift.total_duration_formatted, "2m 0s");
        // The 90s failure is in the total and out of the speed average, which is
        // the one honest reading of the two numbers sitting side by side.
        assert!((swift.avg_speed_score - 1.0).abs() < 1e-9);
    }

    /// A score is the ratio to the best successful run, so it says something
    /// absolute and does not move when a slower competitor joins.
    #[test]
    fn speed_score_is_the_ratio_to_the_fastest_run() {
        let pair = [
            run("fast", "rust", "one", 1_000, 100, true),
            run("slow", "rust", "one", 2_000, 100, true),
        ];
        assert!((row(&pair, "slow", "one").speed_score - 0.5).abs() < 1e-9);

        let with_crawling = [
            run("fast", "rust", "one", 1_000, 100, true),
            run("slow", "rust", "one", 2_000, 100, true),
            run("crawling", "rust", "one", 8_000, 100, true),
        ];
        assert!(
            (row(&with_crawling, "slow", "one").speed_score - 0.5).abs() < 1e-9,
            "a slower third model must not move anyone's score"
        );
        assert!((row(&with_crawling, "crawling", "one").speed_score - 0.125).abs() < 1e-9);
    }

    /// Trying harder is not a penalty: a model is scored on the exercises it
    /// passed, so failing one does not dilute its speed on the others.
    #[test]
    fn failures_do_not_dilute_a_models_speed_score() {
        let runs = [
            run("selective", "rust", "a", 1_000, 100, true),
            run("selective", "rust", "b", 1_000, 100, false),
            run("thorough", "rust", "a", 2_000, 100, true),
            run("thorough", "rust", "b", 1_000, 100, true),
        ];

        let scores = model_scores(&runs, &expected(&["a", "b"]));
        let selective = scores.iter().find(|s| s.name == "pi - selective").unwrap();
        let thorough = scores.iter().find(|s| s.name == "pi - thorough").unwrap();

        // Fastest on the one it passed (averaging over both attempts would say 0.5).
        assert!((selective.avg_speed_score - 1.0).abs() < 1e-9);
        assert!((thorough.avg_speed_score - 0.75).abs() < 1e-9);
        // ... and still behind on rank, because it left an exercise unpassed.
        assert_eq!(scores[0].name, "pi - thorough");
    }

    /// AoC days are not exercises on a track: they neither become rows nor count
    /// towards an Exercism denominator.
    #[test]
    fn aoc_days_are_not_scored() {
        let runs = [
            run("puzzler", "rust", "one", 1_000, 100, true),
            aoc_run("puzzler", "day07", 1_000, 100),
            aoc_run("puzzler", "day08", 1_000, 100),
        ];
        let expected = expected(&["one", "two"]);

        let (service, dir) = fixture(&runs);
        let rows = service.calculate_scores(None, None, None, None, false, None);
        let scores = service.get_model_scores(None, None, false, None, &expected);
        std::fs::remove_dir_all(&dir).ok();

        assert!(
            rows.iter().all(|r| r.language != "aoc2015"),
            "AoC rows must not be scored: {:?}",
            rows.iter().map(|r| &r.exercise).collect::<Vec<_>>()
        );
        assert_eq!(rows.len(), 1);
        // Two AoC passes must not carry a 1-of-2 Exercism model to 100%.
        assert!((scores[0].avg_success_rate - 0.5).abs() < 1e-9);
        assert!(!scores[0].perfect);
    }

    /// SWE-bench Lite instances are not Exercism exercises: they neither become
    /// rows nor count towards an Exercism denominator.
    #[test]
    fn sweb_instances_are_not_scored() {
        let runs = [
            run("swift", "rust", "one", 1_000, 100, true),
            sweb_run("swift", "astropy__astropy-6938", 1_000, 100),
            sweb_run("swift", "sympy__sympy-20590", 1_000, 100),
        ];
        let expected = expected(&["one", "two"]);

        let (service, dir) = fixture(&runs);
        let rows = service.calculate_scores(None, None, None, None, false, None);
        let scores = service.get_model_scores(None, None, false, None, &expected);
        std::fs::remove_dir_all(&dir).ok();

        assert!(
            rows.iter().all(|r| r.language != "sweb"),
            "Sweb rows must not be scored: {:?}",
            rows.iter().map(|r| &r.exercise).collect::<Vec<_>>()
        );
        assert_eq!(rows.len(), 1);
        assert!((scores[0].avg_success_rate - 0.5).abs() < 1e-9);
        assert!(!scores[0].perfect);
    }

    /// MMLU questions are correctness-only items with their own ranking page:
    /// they neither become scoring rows nor count towards an Exercism
    /// denominator, and `category=mmlu` selects no scoring view at all.
    #[test]
    fn mmlu_questions_are_not_scored() {
        let runs = [
            run("swift", "rust", "one", 1_000, 100, true),
            mmlu_run("swift", "college_biology-0001", "college_biology", 500),
            mmlu_run("swift", "astronomy-0002", "astronomy", 500),
        ];
        let expected = expected(&["one", "two"]);

        let (service, dir) = fixture(&runs);
        let rows = service.calculate_scores(None, None, None, None, false, None);
        let scores = service.get_model_scores(None, None, false, None, &expected);
        // Even an explicit `mmlu` category selects nothing: there is no MMLU
        // scoring view, and unknown categories score no results.
        let mmlu_rows = service.calculate_scores(None, None, None, None, false, Some("mmlu"));
        std::fs::remove_dir_all(&dir).ok();

        assert!(
            rows.iter().all(|r| r.exercise == "one"),
            "MMLU rows must not be scored: {:?}",
            rows.iter().map(|r| &r.exercise).collect::<Vec<_>>()
        );
        assert_eq!(rows.len(), 1);
        // Two MMLU passes must not carry a 1-of-2 Exercism model to 100%.
        assert!((scores[0].avg_success_rate - 0.5).abs() < 1e-9);
        assert!(!scores[0].perfect);
        assert!(
            mmlu_rows.is_empty(),
            "the mmlu category has no scoring view"
        );
    }

    /// The three new QA categories are correctness-only items with their own
    /// ranking pages: they neither become scoring rows nor count towards an
    /// Exercism denominator (the MMLU exclusion above, unmodified, is the
    /// regression proof), and no QA category selects a scoring view at all.
    #[test]
    fn qa_questions_are_not_scored() {
        let runs = [
            run("swift", "rust", "one", 1_000, 100, true),
            qa_run(
                "swift",
                Category::Gpqa,
                "organic_chemistry-017",
                "organic_chemistry",
                500,
            ),
            qa_run("swift", Category::MmluPro, "math-4211", "math", 500),
            qa_run("swift", Category::Aime, "2025-i-07", "2025", 500),
            // MMLU in the same fixture: the widened `is_qa()` filter must not
            // change its behaviour.
            mmlu_run("swift", "college_biology-0001", "college_biology", 500),
        ];
        let expected = expected(&["one", "two"]);

        let (service, dir) = fixture(&runs);
        let rows = service.calculate_scores(None, None, None, None, false, None);
        let scores = service.get_model_scores(None, None, false, None, &expected);
        // Even an explicit QA category selects nothing: there is no QA scoring
        // view, and unknown categories score no results.
        let gpqa_rows = service.calculate_scores(None, None, None, None, false, Some("gpqa"));
        let mmlupro_rows = service.calculate_scores(None, None, None, None, false, Some("mmlupro"));
        let aime_rows = service.calculate_scores(None, None, None, None, false, Some("aime"));
        std::fs::remove_dir_all(&dir).ok();

        // The non-QA category still scores: the one Exercism row is in.
        assert!(
            rows.iter().all(|r| r.exercise == "one"),
            "QA rows must not be scored: {:?}",
            rows.iter().map(|r| &r.exercise).collect::<Vec<_>>()
        );
        assert_eq!(rows.len(), 1);
        // Four QA passes must not carry a 1-of-2 Exercism model to 100%.
        assert!((scores[0].avg_success_rate - 0.5).abs() < 1e-9);
        assert!(!scores[0].perfect);
        assert!(
            gpqa_rows.is_empty(),
            "the gpqa category has no scoring view"
        );
        assert!(
            mmlupro_rows.is_empty(),
            "the mmlupro category has no scoring view"
        );
        assert!(
            aime_rows.is_empty(),
            "the aime category has no scoring view"
        );
    }

    /// The Sweb category scores only SWE-bench results against the SWE-bench
    /// denominator: Exercism rows stay out of both rows and success rate.
    #[test]
    fn sweb_category_scores_only_sweb_results() {
        let runs = [
            run("swift", "rust", "one", 1_000, 100, true),
            sweb_run("swift", "astropy__astropy-6938", 2_000, 200),
            sweb_run("swift", "sympy__sympy-20590", 1_000, 100),
        ];
        let expected_sweb = HashMap::from([(
            "python".to_string(),
            vec![
                "astropy__astropy-6938".to_string(),
                "sympy__sympy-20590".to_string(),
            ],
        )]);

        let (service, dir) = fixture(&runs);
        let rows = service.calculate_scores(None, None, None, None, false, Some("sweb"));
        let scores = service.get_model_scores(None, None, false, Some("sweb"), &expected_sweb);
        std::fs::remove_dir_all(&dir).ok();

        assert_eq!(
            rows.len(),
            2,
            "only SWE-bench rows are scored in the Sweb view"
        );
        assert!(
            rows.iter().all(|r| r.exercise != "one"),
            "Exercism rows stay out"
        );
        assert_eq!(scores.len(), 1);
        assert!((scores[0].avg_success_rate - 1.0).abs() < 1e-9);
        assert!(scores[0].perfect);
    }

    /// The AoC category scores only AoC days, never the Exercism rows.
    #[test]
    fn aoc_category_scores_only_aoc_results() {
        let runs = [
            run("swift", "rust", "one", 1_000, 100, true),
            aoc_run("swift", "day01", 2_000, 200),
            aoc_run("swift", "day02", 3_000, 300),
        ];
        let expected_aoc = HashMap::from([(
            "aoc2015".to_string(),
            vec!["day01".to_string(), "day02".to_string()],
        )]);

        let (service, dir) = fixture(&runs);
        let rows = service.calculate_scores(None, None, None, None, false, Some("aoc2015"));
        let scores = service.get_model_scores(None, None, false, Some("aoc2015"), &expected_aoc);
        std::fs::remove_dir_all(&dir).ok();

        assert_eq!(rows.len(), 2, "only AoC days are scored in the AoC view");
        assert!(rows.iter().all(|r| r.exercise != "one"));
        assert_eq!(scores.len(), 1);
        assert!(scores[0].perfect);
    }

    /// The known-broken pyvista instance is not graded: it must not count in the
    /// SWE-bench denominator or pull a model out of the perfect tier.
    #[test]
    fn sweb_not_graded_instance_is_excluded_from_scoring() {
        let runs = [
            sweb_run("swift", "astropy__astropy-6938", 2_000, 200),
            sweb_run("swift", "pyvista__pyvista-4315", 1_000, 100),
        ];
        let expected_sweb = HashMap::from([(
            "python".to_string(),
            vec!["astropy__astropy-6938".to_string()],
        )]);

        let (service, dir) = fixture(&runs);
        let rows = service.calculate_scores(None, None, None, None, false, Some("sweb"));
        let scores = service.get_model_scores(None, None, false, Some("sweb"), &expected_sweb);
        std::fs::remove_dir_all(&dir).ok();

        assert!(rows.iter().all(|r| r.exercise != "pyvista__pyvista-4315"));
        assert_eq!(rows.len(), 1);
        assert!(scores[0].perfect);
    }

    /// The reference agent copies the track's solution and calls no model: it is
    /// correct by construction, and its compile-and-test wall-clock would become
    /// the duration every scored model is measured against.
    #[test]
    fn reference_agent_runs_are_not_scored() {
        let runs = [
            reference_run("rust", "one", 100),
            reference_run("rust", "two", 100),
            run("swift", "rust", "one", 2_000, 4_000, true),
            run("swift", "rust", "two", 4_000, 8_000, true),
        ];

        let scores = model_scores(&runs, &expected(&["one", "two"]));

        assert_eq!(rows(&runs).len(), 2, "the baseline contributes no rows");
        assert_eq!(scores.len(), 1, "the baseline is not a ranked model");
        assert_eq!(scores[0].name, "pi - swift");
        // With the 100ms baselines in the field, swift would score 5% and 25%
        // speed on these two exercises instead of winning both.
        assert!((scores[0].avg_speed_score - 1.0).abs() < 1e-9);
        assert!(scores[0].perfect);
    }
}
