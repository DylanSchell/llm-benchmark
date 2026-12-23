//! Queries over the cached results — the browse and list endpoints, and trace lookups.

use super::{CachedResult, IndividualResult, ResultFilter, ResultService};

use anyhow::Result;
use benchmark_types::util::{recover_poisoned, result_directory};
use benchmark_types::Category;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use tracing::{info, warn};

/// Build a public result URL. Every path segment is percent-encoded so a model containing `/`
/// (e.g. `desktop/splash-qwen4-35b`) stays one segment; the route extractor decodes it back to
/// the original model string. The on-disk directory is sanitised separately.
fn result_url(agent: &str, model: &str, language: &str, exercise: &str, trace: bool) -> String {
    let path = format!(
        "/results/{}/{}/{}/{}",
        urlencoding::encode(agent),
        urlencoding::encode(model),
        urlencoding::encode(language),
        urlencoding::encode(exercise)
    );
    if trace {
        format!("{path}/trace")
    } else {
        path
    }
}

impl ResultService {
    /// Check if a cached result matches every filter in `filter`.
    ///
    /// Takes the cached fields and the filters separately rather than interleaved: eight
    /// positional `&str`/`Option<&str>` arguments made a swapped pair compile silently.
    pub(super) fn matches_filter(
        cached_lang: &str,
        cached_agent: &str,
        cached_model: &str,
        cached_exercise: &str,
        filter: &ResultFilter<'_>,
    ) -> bool {
        // An absent or empty filter means "no filter" (match all).
        let matches =
            |cached: &str, wanted: Option<&str>| wanted.is_none_or(|f| f.is_empty() || cached == f);
        matches(cached_lang, filter.language)
            && matches(cached_agent, filter.agent)
            && matches(cached_model, filter.model)
            && matches(cached_exercise, filter.exercise)
    }

    /// Convert a CachedResult to a metadata map.
    pub(super) fn to_metadata_map(cached: &CachedResult) -> HashMap<String, String> {
        let mut metadata = HashMap::new();
        metadata.insert("filename".to_string(), cached.filename.clone());
        metadata.insert("directory".to_string(), cached.directory.clone());
        metadata.insert(
            "detailUrl".to_string(),
            result_url(
                &cached.agent,
                &cached.model,
                &cached.language,
                &cached.exercise,
                false,
            ),
        );
        metadata.insert(
            "traceUrl".to_string(),
            result_url(
                &cached.agent,
                &cached.model,
                &cached.language,
                &cached.exercise,
                true,
            ),
        );
        metadata.insert("path".to_string(), cached.path.clone());
        metadata.insert("modelTimeMs".to_string(), cached.model_time_ms.to_string());
        metadata.insert("toolTimeMs".to_string(), cached.tool_time_ms.to_string());
        metadata.insert(
            "timestamp".to_string(),
            cached.timestamp.clone().unwrap_or_default(),
        );
        metadata.insert("agent".to_string(), cached.agent.clone());
        metadata.insert("language".to_string(), cached.language.clone());
        metadata.insert("model".to_string(), cached.model.clone());
        metadata.insert(
            "total_exercises".to_string(),
            cached.total_exercises.to_string(),
        );
        metadata.insert("successful".to_string(), cached.successful.to_string());
        metadata.insert("failed".to_string(), cached.failed.to_string());
        metadata.insert("success_rate".to_string(), cached.success_rate.clone());
        if let Some(ref trace_path) = cached.trace_path {
            metadata.insert("tracePath".to_string(), trace_path.clone());
        }
        metadata
    }

    /// Get all model names.
    pub fn get_models(&self) -> Vec<String> {
        let models = recover_poisoned(self.cached_models.read());
        let mut unique: Vec<String> = models.iter().cloned().collect();
        unique.sort();
        unique.dedup();
        unique
    }

    /// All benchmark categories present in the results, as a map of id → label.
    /// Categories are discovered from the cached results; unknown/empty values
    /// map to `polyglot`. Returned as a map so Tera can iterate it by key/value.
    pub fn get_categories(&self) -> std::collections::BTreeMap<String, String> {
        let cached = recover_poisoned(self.cached_results.read());
        let mut cats: Vec<String> = cached
            .values()
            .map(|c| {
                if c.category.is_empty() {
                    "polyglot".to_string()
                } else {
                    c.category.clone()
                }
            })
            .collect();
        cats.sort();
        cats.dedup();
        let mut map = std::collections::BTreeMap::new();
        for c in cats {
            let label = match c.as_str() {
                "aoc2015" => "AoC 2015".to_string(),
                "sweb" => "SWE-bench Lite".to_string(),
                "mmlu" => "MMLU".to_string(),
                "polyglot" => "Exercism / Polyglot".to_string(),
                other => other.to_string(),
            };
            map.insert(c, label);
        }
        map
    }

    /// Get all unique languages.
    pub fn get_languages(&self) -> Vec<String> {
        let cached = recover_poisoned(self.cached_results.read());
        let mut languages: Vec<String> = Vec::new();
        for cached_result in cached.values() {
            if !cached_result.language.is_empty() {
                languages.push(cached_result.language.clone());
            }
        }
        languages.sort();
        languages.dedup();
        languages
    }

    /// Get all exercise names, optionally filtered by language.
    pub fn get_exercises(&self, language: Option<&str>) -> Vec<String> {
        let cached = recover_poisoned(self.cached_results.read());
        let mut exercises: Vec<String> = Vec::new();
        for cached_result in cached.values() {
            // Treat empty string as "no filter" (match all)
            let matches_language =
                language.is_none_or(|l| l.is_empty() || cached_result.language == *l);
            if matches_language && !cached_result.exercise.is_empty() {
                exercises.push(cached_result.exercise.clone());
            }
        }
        exercises.sort();
        exercises.dedup();
        exercises
    }

    /// Check if an exercise is part of quick bench.
    pub(super) fn is_quick_bench_exercise(language: &str, exercise: &str) -> bool {
        let quick_exercises =
            benchmark_types::config::QuickBenchConfig::get_exercises_for_language(language);
        quick_exercises.contains(&exercise.to_string())
    }

    /// List individual results with filtering.
    pub fn list_individual_results(
        &self,
        language: Option<&str>,
        agent: Option<&str>,
        model: Option<&str>,
        exercise: Option<&str>,
        quick_only: bool,
        category: Option<&str>,
    ) -> Vec<IndividualResult> {
        let cached = recover_poisoned(self.cached_results.read());
        let mut results: Vec<IndividualResult> = Vec::new();

        for cached_result in cached.values() {
            // Apply category filter (empty = all categories).
            let cat = category.unwrap_or("");
            if !cat.is_empty() && cached_result.category != cat {
                continue;
            }

            // Apply quick bench filter
            if quick_only {
                let is_quick =
                    Self::is_quick_bench_exercise(&cached_result.language, &cached_result.exercise);
                if !is_quick {
                    continue;
                }
            }

            if Self::matches_filter(
                &cached_result.language,
                &cached_result.agent,
                &cached_result.model,
                &cached_result.exercise,
                &ResultFilter {
                    language,
                    agent,
                    model,
                    exercise,
                },
            ) {
                // Extract Unix epoch from the raw UTC timestamp for client-side display/sorting
                let timestamp_epoch = cached_result.timestamp.as_ref().and_then(|ts| {
                    chrono::DateTime::parse_from_rfc3339(ts)
                        .ok()
                        .map(|dt| dt.timestamp() as f64)
                });

                results.push(IndividualResult {
                    filename: cached_result.filename.clone(),
                    detail_url: result_url(
                        &cached_result.agent,
                        &cached_result.model,
                        &cached_result.language,
                        &cached_result.exercise,
                        false,
                    ),
                    trace_url: result_url(
                        &cached_result.agent,
                        &cached_result.model,
                        &cached_result.language,
                        &cached_result.exercise,
                        true,
                    ),
                    path: cached_result.path.clone(),
                    agent: cached_result.agent.clone(),
                    language: cached_result.language.clone(),
                    category: cached_result.category.clone(),
                    model: cached_result.model.clone(),
                    exercise: cached_result.exercise.clone(),
                    success: cached_result.successful > 0,
                    timestamp: cached_result.timestamp.clone(),
                    timestamp_epoch,
                    has_trace_file: cached_result.has_trace_file,
                    duration: None,
                    sort_duration: None,
                    input_tokens: cached_result.input_tokens,
                    output_tokens: cached_result.output_tokens,
                    cached_input_tokens: cached_result.cached_input_tokens,
                    uncached_input_tokens: cached_result.uncached_input_tokens,
                    total_tokens: cached_result.input_tokens + cached_result.output_tokens,
                    input_chars: cached_result.input_chars,
                    output_chars: cached_result.output_chars,
                    model_time_ms: cached_result.model_time_ms,
                    model_time: (cached_result.model_time_ms > 0).then(|| {
                        Self::format_duration(cached_result.model_time_ms as f64 / 1000.0)
                    }),
                    sort_model_time: (cached_result.model_time_ms > 0)
                        .then_some(cached_result.model_time_ms as f64 / 1000.0),
                    tool_time_ms: cached_result.tool_time_ms,
                    tool_time: (cached_result.tool_time_ms > 0)
                        .then(|| Self::format_duration(cached_result.tool_time_ms as f64 / 1000.0)),
                    sort_tool_time: (cached_result.tool_time_ms > 0)
                        .then_some(cached_result.tool_time_ms as f64 / 1000.0),
                    error_message: cached_result.error_message.clone(),
                    grading_duration_ms: cached_result.grading_duration_ms,
                    grading_time: cached_result
                        .grading_duration_ms
                        .filter(|ms| *ms > 0)
                        .map(|ms| Self::format_duration(ms as f64 / 1000.0)),
                    tokens_per_sec: None, // Will be calculated after model/wall duration is known
                    turn_count: cached_result.turn_count,
                    tool_call_count: cached_result.tool_call_count,
                    total_exercises: cached_result.total_exercises,
                    successful: cached_result.successful,
                    success_rate: 0.0,    // Will be calculated in calculate_scores
                    speed_score: 0.0,     // Will be calculated in calculate_scores
                    token_score: 0.0,     // Will be calculated in calculate_scores
                    composite_score: 0.0, // Will be calculated in calculate_scores
                });
            }
        }

        // Sort by timestamp descending (use epoch for reliable numeric sort)
        results.sort_by(|a, b| {
            let epoch_a = a.timestamp_epoch.unwrap_or(0.0);
            let epoch_b = b.timestamp_epoch.unwrap_or(0.0);
            epoch_b
                .partial_cmp(&epoch_a)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        // Extract duration from cached results and calculate tokens/sec
        for result in &mut results {
            // Look up the cached result to get duration.
            // Cache key: legacy `{directory}/{language}/{exercise}` for non-MMLU,
            // category-qualified `{directory}/{language}/{exercise}/mmlu` for MMLU
            // (see `cache_key_for`). `directory` = {agent}-{model} (internal
            // implementation detail, NOT exposed in URLs). For category-namespaced
            // results (e.g. {agent}-{model}/aoc2015/) the run directory must be
            // derived, not the immediate parent (which is the category).
            let directory = Self::derive_run_directory(std::path::Path::new(&result.path));
            let cache_key = super::cache_key_for(
                &directory,
                &result.language,
                &result.exercise,
                &result.category,
            );
            if let Some(cached) = recover_poisoned(self.cached_results.read()).get(&cache_key) {
                if let Some(single_result) = cached.results.first() {
                    if let Some(dur_str) = single_result.get("duration") {
                        if let Ok(dur) = dur_str.parse::<f64>() {
                            result.duration = Some(Self::format_duration(dur));
                            result.sort_duration = Some(dur);
                            // Model time is the fair throughput denominator; wall time
                            // includes tool/build overhead. Fall back to wall for old
                            // results without a trace.
                            let speed_seconds =
                                result.sort_model_time.filter(|d| *d > 0.0).unwrap_or(dur);
                            if speed_seconds > 0.0 {
                                result.tokens_per_sec =
                                    Some(result.output_tokens as f64 / speed_seconds);
                            }
                        } else {
                            result.duration = Some(dur_str.clone());
                        }
                    }
                }
            }
        }

        results
    }

    /// Get a result by its cache key. The legacy directory/language/exercise
    /// spelling remains accepted for MMLU as well as for older categories.
    pub fn get_result_by_key(&self, key: &str) -> Option<HashMap<String, String>> {
        let cached = recover_poisoned(self.cached_results.read());
        super::cached_result_by_key(&cached, key).map(Self::to_metadata_map)
    }

    /// Get trace content for a result identified by its public fields, rather than by
    /// reconstructing the internal directory name. This keeps trace lookup working for legacy
    /// nested directories and for sanitised flat ones alike.
    pub fn get_trace_content_for(
        &self,
        agent: &str,
        model: &str,
        language: &str,
        exercise: &str,
    ) -> Result<Option<String>> {
        let key = {
            let cached = recover_poisoned(self.cached_results.read());
            cached
                .values()
                .find(|c| {
                    c.agent == agent
                        && c.model == model
                        && c.language == language
                        && c.exercise == exercise
                })
                .map(|c| super::cache_key_for(&c.directory, &c.language, &c.exercise, &c.category))
        };
        match key {
            Some(key) => self.get_trace_content(&key),
            None => {
                info!(
                    "TRACE MISS: no cached result for agent='{}' model='{}' language='{}' exercise='{}'",
                    agent, model, language, exercise
                );
                Ok(None)
            }
        }
    }

    /// Get the rendered HTML trace for a result.
    /// If an HTML trace file already exists, returns it directly.
    /// Otherwise, if a JSONL trace file exists, generates the HTML via 'pi --export'.
    pub fn get_trace_content(&self, key: &str) -> Result<Option<String>> {
        let cached = recover_poisoned(self.cached_results.read());
        let cached_result = match super::cached_result_by_key(&cached, key) {
            Some(c) => c,
            None => {
                info!("TRACE MISS: No cached result for key='{}'", key);
                return Ok(None);
            }
        };

        info!(
            "TRACE HIT: key='{}', filename='{}', path='{}'",
            key, cached_result.filename, cached_result.path
        );

        let path_buf = PathBuf::from(&cached_result.path);
        let result_dir = path_buf
            .parent()
            .ok_or_else(|| anyhow::anyhow!("Cannot determine parent directory"))?;

        // For category-namespaced results ({agent}-{model}/{category}/) the trace is
        // written into the run dir ({agent}-{model}/), so search both the result's
        // directory and its parent.
        let trace_dirs: Vec<&Path> = {
            let mut dirs = vec![result_dir];
            if let Some(parent) = result_dir.parent() {
                dirs.push(parent);
            }
            dirs
        };

        // Derive the trace filename prefix from the result filename
        let trace_prefix = Self::derive_trace_prefix(&cached_result.filename);

        // Step 1: Check for existing HTML trace in any candidate dir
        for dir in &trace_dirs {
            let html_trace_path = dir.join(format!("trace_{}.html", trace_prefix));
            info!(
                "TRACE: checking HTML trace: {} (exists={})",
                html_trace_path.display(),
                html_trace_path.exists()
            );
            if html_trace_path.exists() {
                info!("Loading existing HTML trace: {}", html_trace_path.display());
                return Ok(Some(fs::read_to_string(&html_trace_path)?));
            }
        }

        // Step 2: Check for JSONL trace and try to generate HTML. The generated HTML
        // lands next to the JSONL trace so future lookups find it.
        let jsonl_trace_path = trace_dirs
            .iter()
            .map(|dir| dir.join(format!("trace_{}.jsonl", trace_prefix)))
            .find(|p| p.exists());
        if let Some(jsonl_trace_path) = jsonl_trace_path {
            let html_trace_path = jsonl_trace_path.with_extension("html");
            info!(
                "Generating HTML trace from JSONL: {}",
                jsonl_trace_path.display()
            );
            let output = std::process::Command::new("pi")
                .args([
                    "--export",
                    jsonl_trace_path.to_str().unwrap(),
                    html_trace_path.to_str().unwrap(),
                ])
                .output();

            match output {
                Ok(output) => {
                    if output.status.success() && html_trace_path.exists() {
                        info!("Generated HTML trace: {}", html_trace_path.display());
                        return Ok(Some(fs::read_to_string(&html_trace_path)?));
                    } else {
                        warn!(
                            "pi --export failed (exit={})",
                            output.status.code().unwrap_or(-1)
                        );
                    }
                }
                Err(e) => {
                    warn!("Failed to run pi --export: {}", e);
                }
            }
        }

        Ok(None)
    }

    /// Resolve the result file path for an exercise within a category namespace.
    ///
    /// Mirrors the layout `save_result` writes: non-Polyglot results live under
    /// `{agent}-{model}/{category}/`, Polyglot results directly under
    /// `{agent}-{model}/`. Both sides must agree, or a skip check would look at a
    /// path that never exists.
    fn category_result_path(
        results_dir: &Path,
        agent_name: &str,
        model: &str,
        language: &str,
        exercise_name: &str,
        category: Category,
    ) -> PathBuf {
        let subdir = result_directory(agent_name, model);
        let mut dir = results_dir.join(&subdir);
        if category != Category::Polyglot {
            dir = dir.join(category.to_string());
        }
        dir.join(format!(
            "result_{}_{}_{}.json",
            agent_name, language, exercise_name
        ))
    }

    /// Check if a result file exists in the given category namespace and was
    /// successful. Category-aware counterpart of [`Self::result_file_success`];
    /// scheduling uses it so a completed SWE-bench instance or AoC day is skipped
    /// without ever reading across categories.
    pub fn result_file_success_in_category(
        &self,
        exercise_name: &str,
        agent_name: &str,
        model: &str,
        language: &str,
        category: Category,
        results_dir: &Path,
    ) -> bool {
        let result_path = Self::category_result_path(
            results_dir,
            agent_name,
            model,
            language,
            exercise_name,
            category,
        );

        if !result_path.exists() {
            return false;
        }

        match fs::read_to_string(&result_path) {
            Ok(content) => {
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(&content) {
                    value
                        .get("success")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
                } else {
                    false
                }
            }
            Err(e) => {
                warn!(
                    "Failed to read result file {}: {}",
                    result_path.display(),
                    e
                );
                false
            }
        }
    }

    /// Check if a result file exists in the given category namespace, regardless
    /// of its recorded verdict. Category-aware counterpart of the success check
    /// that parses NO content: path existence alone.
    ///
    /// The QA scheduling path ([`crate::services::queue_processor`]'s
    /// `schedule_qa`) uses it: in QA categories a transport/infra failure saves
    /// NO result file (the session ends FAILED without saving), so "result file
    /// exists" means exactly "the question was answered" — a graded-wrong result
    /// (`success: false`) is a valid QA measurement and still suppresses the
    /// re-queue unless `retry = true`.
    pub fn result_file_exists_in_category(
        &self,
        exercise_name: &str,
        agent_name: &str,
        model: &str,
        language: &str,
        category: Category,
        results_dir: &Path,
    ) -> bool {
        let result_path = Self::category_result_path(
            results_dir,
            agent_name,
            model,
            language,
            exercise_name,
            category,
        );
        result_path.exists()
    }

    /// Check if a result file exists and was successful (top-level Polyglot namespace).
    pub fn result_file_success(
        &self,
        exercise_name: &str,
        agent_name: &str,
        model: &str,
        language: &str,
        results_dir: &Path,
    ) -> bool {
        self.result_file_success_in_category(
            exercise_name,
            agent_name,
            model,
            language,
            Category::Polyglot,
            results_dir,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_result_file(
        results_dir: &Path,
        agent: &str,
        model: &str,
        language: &str,
        exercise: &str,
        category_dir: Option<&str>,
        success: bool,
    ) {
        let mut dir = results_dir.join(result_directory(agent, model));
        if let Some(cat) = category_dir {
            dir = dir.join(cat);
        }
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(format!("result_{}_{}_{}.json", agent, language, exercise)),
            format!(
                r#"{{"success": {}, "category": "{}", "language": "{}", "exerciseName": "{}"}}"#,
                success,
                category_dir.unwrap_or("polyglot"),
                language,
                exercise
            ),
        )
        .unwrap();
    }

    #[test]
    fn mmlu_category_has_a_human_readable_label() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let run_dir = tmp
            .path()
            .join(result_directory("direct", "m"))
            .join("mmlu");
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            run_dir.join("result_direct_college_biology_college_biology-0001.json"),
            r#"{"success": true, "category": "mmlu", "language": "college_biology",
                "exerciseName": "college_biology-0001", "model": "m", "duration": 1.0}"#,
        )
        .unwrap();
        let service = ResultService::empty(tmp.path().to_path_buf());
        service.load_all_results();
        assert_eq!(
            service.get_categories().get("mmlu").map(String::as_str),
            Some("MMLU")
        );
    }

    #[test]
    fn result_url_percent_encodes_model_slashes() {
        assert_eq!(
            result_url(
                "pi",
                "desktop/splash-qwen4-35b",
                "rust",
                "gigasecond",
                false
            ),
            "/results/pi/desktop%2Fsplash-qwen4-35b/rust/gigasecond"
        );
        assert_eq!(
            result_url("pi", "desktop/splash-qwen4-35b", "rust", "gigasecond", true),
            "/results/pi/desktop%2Fsplash-qwen4-35b/rust/gigasecond/trace"
        );
    }

    #[test]
    fn sweb_result_is_found_only_in_its_category_namespace() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();
        write_result_file(dir, "pi", "m", "python", "inst-1", Some("sweb"), true);
        let service = ResultService::empty(dir.to_path_buf());

        assert!(service.result_file_success_in_category(
            "inst-1",
            "pi",
            "m",
            "python",
            Category::Sweb,
            dir
        ));
        // The same file must not be visible from the top-level Polyglot namespace.
        assert!(!service.result_file_success("inst-1", "pi", "m", "python", dir));
        // And not from a different language lookup inside the same namespace.
        assert!(!service.result_file_success_in_category(
            "inst-1",
            "pi",
            "m",
            "rust",
            Category::Sweb,
            dir
        ));
    }

    /// The projection from `CachedResult` onto `IndividualResult` carries the
    /// grading phase duration and the named failing tests. The verdict itself is
    /// an attachment and is deliberately NOT projected: it is migrated to a
    /// sidecar file and read on demand by the detail page (`read_verdict`) —
    /// cloning it here once per result per request cost the pod its memory limit.
    #[test]
    fn the_projection_carries_the_grading_time_and_reads_the_verdict_from_disk() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();
        let run_dir = dir.join(result_directory("pi", "m")).join("sweb");
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            run_dir.join("result_pi_python_inst-1.json"),
            // `duration` is required on AgentResult (no serde default); omitting it
            // makes the loader silently drop the file rather than error.
            r#"{"success": false, "category": "sweb", "language": "python",
                "exerciseName": "inst-1", "model": "m", "duration": 155000,
                "modelTimeMs": 116091, "toolTimeMs": 28852,
                "output": "UNRESOLVED (F2P 0/1, P2P 69/69)",
                "errorMessage": "UNRESOLVED - F2P failed: test_matmul",
                "grading_duration_ms": 48213}"#,
        )
        .unwrap();

        let service = ResultService::empty(dir.to_path_buf());
        service.load_all_results();

        let results =
            service.list_individual_results(None, None, None, Some("inst-1"), false, None);
        assert_eq!(results.len(), 1, "the sweb result must be listed");
        let r = &results[0];

        assert_eq!(
            r.error_message.as_deref(),
            Some("UNRESOLVED - F2P failed: test_matmul"),
            "the named failing test must reach the projection"
        );
        assert_eq!(r.grading_duration_ms, Some(48213));
        assert_eq!(
            r.grading_time.as_deref(),
            Some("48s"),
            "the grading phase duration must be formatted for display"
        );

        // The verdict reaches the page through the sidecar migration, not the list.
        assert_eq!(
            super::super::read_verdict(std::path::Path::new(&r.path)).as_deref(),
            Some("UNRESOLVED (F2P 0/1, P2P 69/69)"),
            "the F2P/P2P verdict summary must be readable from disk"
        );
    }

    /// The QA skip rule's existence check: a graded-wrong result file counts as
    /// "answered" (exists = true) even though the success check says false; a
    /// successful file satisfies both; a missing file satisfies neither.
    #[test]
    fn existence_check_covers_graded_wrong_results_the_success_check_misses() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();
        write_result_file(
            dir,
            "direct",
            "m",
            "physics",
            "q-wrong",
            Some("gpqa"),
            false,
        );
        write_result_file(dir, "direct", "m", "physics", "q-right", Some("gpqa"), true);
        let service = ResultService::empty(dir.to_path_buf());

        // Graded-wrong: the file exists, so the QA skip rule sees it ...
        assert!(service.result_file_exists_in_category(
            "q-wrong",
            "direct",
            "m",
            "physics",
            Category::Gpqa,
            dir
        ));
        // ... even though the success-based check does not.
        assert!(!service.result_file_success_in_category(
            "q-wrong",
            "direct",
            "m",
            "physics",
            Category::Gpqa,
            dir
        ));

        // Successful: both checks see it.
        assert!(service.result_file_exists_in_category(
            "q-right",
            "direct",
            "m",
            "physics",
            Category::Gpqa,
            dir
        ));
        assert!(service.result_file_success_in_category(
            "q-right",
            "direct",
            "m",
            "physics",
            Category::Gpqa,
            dir
        ));

        // Missing: neither check sees it.
        assert!(!service.result_file_exists_in_category(
            "q-missing",
            "direct",
            "m",
            "physics",
            Category::Gpqa,
            dir
        ));
        assert!(!service.result_file_success_in_category(
            "q-missing",
            "direct",
            "m",
            "physics",
            Category::Gpqa,
            dir
        ));
    }

    #[test]
    fn failed_result_is_not_a_skip_candidate() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();
        write_result_file(dir, "pi", "m", "python", "inst-1", Some("sweb"), false);
        let service = ResultService::empty(dir.to_path_buf());

        assert!(!service.result_file_success_in_category(
            "inst-1",
            "pi",
            "m",
            "python",
            Category::Sweb,
            dir
        ));
    }

    #[test]
    fn aoc_results_live_in_their_own_namespace() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();
        write_result_file(dir, "pi", "m", "aoc2015", "day01", Some("aoc2015"), true);
        let service = ResultService::empty(dir.to_path_buf());

        assert!(service.result_file_success_in_category(
            "day01",
            "pi",
            "m",
            "aoc2015",
            Category::Aoc2015,
            dir
        ));
        assert!(!service.result_file_success_in_category(
            "day01",
            "pi",
            "m",
            "aoc2015",
            Category::Sweb,
            dir
        ));
    }

    #[test]
    fn polyglot_top_level_lookup_is_unchanged() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();
        write_result_file(dir, "pi", "m", "rust", "two-fer", None, true);
        let service = ResultService::empty(dir.to_path_buf());

        assert!(service.result_file_success("two-fer", "pi", "m", "rust", dir));
        assert!(service.result_file_success_in_category(
            "two-fer",
            "pi",
            "m",
            "rust",
            Category::Polyglot,
            dir
        ));
    }

    /// The duration lookup must find an MMLU result under its category-qualified
    /// cache key - the same key `load_all_results` inserted it under - so the
    /// list/detail projection still shows its duration after category-aware
    /// identity landed.
    #[test]
    fn mmlu_result_duration_is_found_under_the_category_qualified_key() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();
        let run_dir = dir.join(result_directory("direct", "m")).join("mmlu");
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            run_dir.join("result_direct_college_biology_college_biology-0001.json"),
            r#"{"category": "mmlu", "exerciseName": "college_biology-0001",
                "language": "college_biology", "success": true, "model": "m",
                "duration": 2.5, "endTime": "2026-01-01T00:00:02.500000000+00:00"}"#,
        )
        .unwrap();

        let service = ResultService::empty(dir.to_path_buf());
        service.load_all_results();

        let results = service.list_individual_results(
            None,
            None,
            None,
            Some("college_biology-0001"),
            false,
            None,
        );
        assert_eq!(results.len(), 1, "the MMLU result must be listed");
        let r = &results[0];
        assert_eq!(r.category, "mmlu");
        assert!(
            r.duration.is_some(),
            "the duration lookup must find the MMLU result under its category-qualified key"
        );
        assert_eq!(r.sort_duration, Some(2.5));

        // The old opaque-key API remains usable even though MMLU entries are
        // stored under a category-qualified internal key.
        let legacy = service
            .get_result_by_key("direct-m/college_biology/college_biology-0001")
            .expect("legacy MMLU cache-key lookup");
        assert_eq!(legacy.get("agent").map(String::as_str), Some("direct"));
    }
}
