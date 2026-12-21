//! ResultService - mirrors Java ResultService.java
//! Service for reading and managing benchmark results.
//! Caches all results in memory on startup for fast access.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use tracing::info;

mod load;
pub mod mmlu;
pub mod qa;
mod query;
mod scoring;
mod statistics;
mod trace;

// =============================================================================
// Cached result data for fast in-memory access.
/// Optional result filters; `None` or empty matches everything for that dimension.
pub struct ResultFilter<'a> {
    pub language: Option<&'a str>,
    pub agent: Option<&'a str>,
    pub model: Option<&'a str>,
    pub exercise: Option<&'a str>,
}

/// Statistics rolled up over one group:
/// `(total, success, duration_ms, input, output, cached_input, uncached_input)`.
type GroupStats = (i32, i32, f64, u64, u64, u64, u64);

/// [`GroupStats`] keyed by the group value: language, agent, model, or category.
type GroupStatsMap = HashMap<String, GroupStats>;

/// Cached result data for fast in-memory access.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedResult {
    pub filename: String,
    pub directory: String,
    pub exercise: String,
    pub path: String,
    pub timestamp: Option<String>,
    pub agent: String,
    pub language: String,
    /// Benchmark category (e.g. `polyglot`, `aoc2015`). Defaults to `polyglot`.
    pub category: String,
    pub model: String,
    pub total_exercises: i32,
    pub successful: i32,
    pub failed: i32,
    pub success_rate: String,
    pub results: Vec<HashMap<String, String>>,
    pub trace_path: Option<String>,
    pub has_trace_file: bool,
    // Token tracking fields
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cached_input_tokens: u64,
    #[serde(default)]
    pub uncached_input_tokens: u64,
    // Character counts (parsed from trace message text at load time)
    #[serde(default)]
    pub input_chars: u64,
    #[serde(default)]
    pub output_chars: u64,
    // Turn and tool call counts (parsed from trace file at load time)
    #[serde(default)]
    pub turn_count: u64,
    #[serde(default)]
    pub tool_call_count: u64,
    /// Assistant API-call time from the trace, in milliseconds.
    #[serde(default)]
    pub model_time_ms: u64,
    /// Tool-result execution time from the trace, in milliseconds.
    #[serde(default)]
    pub tool_time_ms: u64,
    // Timestamps for wall-clock computation
    #[serde(default)]
    pub start_time: String,
    #[serde(default)]
    pub end_time: String,
    /// Why the run did not succeed (`AgentResult.error_message`); `None` on success
    /// and on every result file written before this field existed.
    #[serde(default)]
    pub error_message: Option<String>,
    /// Duration of the detached grading phase in milliseconds. `None` on monolithic
    /// runs and on result files predating the field.
    #[serde(default)]
    pub grading_duration_ms: Option<u64>,
    /// Whether an MMLU result carries a grading verdict (`AgentResult.mmlu_graded`):
    /// `Some(true)` graded, `Some(false)` explicitly ungraded, `None` on results
    /// predating the field. The MMLU ranking excludes `Some(false)` only.
    #[serde(default)]
    pub mmlu_graded: Option<bool>,
    /// Whether a QA-category result carries a grading verdict
    /// (`AgentResult.qa_graded`) — the additive counterpart of
    /// [`mmlu_graded`](Self::mmlu_graded) for the `gpqa`/`mmlupro`/`aime`
    /// categories: `Some(false)` is explicitly ungraded (the QA ranking
    /// excludes it), `None` is legacy or non-QA. The MMLU ranking keeps
    /// reading [`mmlu_graded`](Self::mmlu_graded); MMLU never sets
    /// `qa_graded`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qa_graded: Option<bool>,
    /// The persister's save counter for this result file
    /// (`AgentResult.attempts`): incremented on every overwrite. For MMLU it
    /// is the deterministic recency tie-break when end timestamps tie. Old
    /// serialized results without the field fall back to the default (1),
    /// matching `AgentResult`'s own default.
    #[serde(default = "default_attempts")]
    pub attempts: u64,
}

fn default_attempts() -> u64 {
    1
}

// =============================================================================
// Cache identity and MMLU recency helpers
// =============================================================================

/// The legacy internal key shared by every category before MMLU cache
/// qualification was introduced.
fn legacy_cache_key(directory: &str, language: &str, exercise: &str) -> String {
    format!("{directory}/{language}/{exercise}")
}

/// The internal in-memory cache key for one result.
///
/// Non-MMLU categories keep the exact legacy key `{directory}/{language}/{exercise}`
/// (`directory` is the `{agent}-{model}` run directory), so their caching, merge
/// and lookup behaviour is byte-for-byte unchanged. MMLU appends the category
/// (`{directory}/{language}/{exercise}/mmlu`) so an MMLU record can never collide
/// with a non-MMLU record that happens to share directory/language/exercise, while
/// MMLU records that *do* share those fields still collapse onto one key — and
/// that merge is resolved newest-result-wins (see [`mmlu_is_newer`]), never by the
/// rayon/traversal order.
///
/// The key is purely internal: public result URLs and the wire format are built
/// from the individual fields and are deliberately not affected.
fn cache_key_for(directory: &str, language: &str, exercise: &str, category: &str) -> String {
    let legacy = legacy_cache_key(directory, language, exercise);
    if benchmark_types::Category::parse(category) == benchmark_types::Category::Mmlu {
        format!("{legacy}/{}", benchmark_types::Category::Mmlu)
    } else {
        legacy
    }
}

/// Look up a cached result by its current key, with a compatibility fallback
/// for callers that still hold the pre-category-qualified MMLU key. Exact keys
/// always win (so a non-MMLU record keeps the legacy lookup); if only MMLU
/// records match the old key, choose the same newest-result-wins order used by
/// cache merges and ranking.
fn cached_result_by_key<'a>(
    cached: &'a HashMap<String, CachedResult>,
    key: &str,
) -> Option<&'a CachedResult> {
    if let Some(result) = cached.get(key) {
        return Some(result);
    }
    cached
        .values()
        .filter(|result| {
            legacy_cache_key(&result.directory, &result.language, &result.exercise) == key
        })
        .reduce(|current, candidate| {
            if benchmark_types::Category::parse(&candidate.category)
                == benchmark_types::Category::Mmlu
                && mmlu_is_newer(candidate, current)
            {
                candidate
            } else {
                current
            }
        })
}

/// Parse an RFC3339 end timestamp into Unix epoch **nanoseconds** (full precision).
///
/// `None` when the timestamp is absent or unparseable. Nanosecond — not second or
/// microsecond — precision is what lets two reruns of the same MMLU question that
/// finish inside the same second (or even the same millisecond) still be ordered by
/// [`recency_beats`].
fn parse_epoch_ns(timestamp: Option<&str>) -> Option<i64> {
    timestamp.and_then(|ts| {
        chrono::DateTime::parse_from_rfc3339(ts)
            .ok()
            .and_then(|dt| dt.timestamp_nanos_opt())
    })
}

/// The "newest result wins" recency order, shared by the MMLU cache merge and the
/// MMLU ranking so the rule has a single definition. Each side is
/// `(end-timestamp epoch nanos, attempts, path)`; the candidate beats the current
/// when:
///
/// 1. both carry a timestamp and they differ -> the larger (newer) wins;
/// 2. otherwise the larger persisted `attempts` counter wins (a higher counter is
///    the later save);
/// 3. otherwise the lexicographically larger `path` wins, so a full tie is
///    deterministic and independent of HashMap/rayon iteration order.
///
/// Correctness and duration never decide. A `None` timestamp is deliberately *not*
/// treated as "older": it falls through to the attempts tie-break.
fn recency_beats(candidate: (Option<i64>, u64, &str), current: (Option<i64>, u64, &str)) -> bool {
    if let (Some(a), Some(b)) = (candidate.0, current.0) {
        if a != b {
            return a > b;
        }
    }
    if candidate.1 != current.1 {
        return candidate.1 > current.1;
    }
    candidate.2 > current.2
}

/// Whether `candidate` is the newer of two duplicate MMLU results that share one
/// cache key. Thin [`CachedResult`] wrapper over [`recency_beats`], used by both
/// cache insert paths so a merged duplicate always resolves to the newest run.
fn mmlu_is_newer(candidate: &CachedResult, current: &CachedResult) -> bool {
    recency_beats(
        (
            parse_epoch_ns(candidate.timestamp.as_deref()),
            candidate.attempts,
            candidate.path.as_str(),
        ),
        (
            parse_epoch_ns(current.timestamp.as_deref()),
            current.attempts,
            current.path.as_str(),
        ),
    )
}

/// Read the grading verdict (the agent's final `output`) for one result file.
///
/// `output` is an **attachment**, not core result data: the startup migration
/// ([`ResultService::load_all_results`]) externalises every non-empty output into a
/// sidecar `output_{prefix}.txt` next to the result JSON and blanks the JSON field,
/// so the in-memory cache never holds it. Averaging ~63 KB across the ~20k result
/// files, keeping it resident cost the pod its 4Gi limit.
///
/// Ordering keeps every write path correct:
///
/// 1. **Inline output wins.** A result written (or overwritten by the runner's
///    faster-success path) since the last migration carries its output inline; that
///    is the freshest copy and beats a stale sidecar.
/// 2. **Sidecar for migrated files.** Their JSON `output` is blank, so the sidecar
///    written by the migration is the only copy.
pub fn read_verdict(result_path: &std::path::Path) -> Option<String> {
    // 1. Inline output (fresh or runner-overwritten file).
    if let Ok(content) = std::fs::read_to_string(result_path) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&content) {
            if let Some(output) = value.get("output").and_then(|v| v.as_str()) {
                if !output.is_empty() {
                    return Some(output.to_string());
                }
            }
        }
    }
    // 2. Migrated file: the sidecar next to the result JSON.
    let filename = result_path.file_name()?.to_string_lossy();
    let prefix = ResultService::derive_trace_prefix(&filename);
    let sidecar = result_path.parent()?.join(format!("output_{prefix}.txt"));
    fs::read_to_string(sidecar).ok().filter(|s| !s.is_empty())
}

/// Result of listing individual results.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndividualResult {
    pub filename: String,
    pub detail_url: String,
    pub trace_url: String,
    pub path: String,
    pub agent: String,
    pub language: String,
    /// Benchmark category (e.g. `polyglot`, `aoc2015`).
    pub category: String,
    pub model: String,
    pub exercise: String,
    pub success: bool,
    /// UTC ISO 8601 timestamp (e.g. "2024-01-01T00:00:00+00:00").
    /// Client-side JS converts to local timezone for display.
    pub timestamp: Option<String>,
    /// Unix epoch seconds for client-side sorting and display.
    pub timestamp_epoch: Option<f64>,
    pub has_trace_file: bool,
    pub duration: Option<String>,
    pub sort_duration: Option<f64>,
    // Token tracking fields
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cached_input_tokens: u64,
    #[serde(default)]
    pub uncached_input_tokens: u64,
    pub total_tokens: u64,
    // Character counts (parsed from trace message text)
    #[serde(default)]
    pub input_chars: u64,
    #[serde(default)]
    pub output_chars: u64,
    // Calculated field: tokens per second
    pub tokens_per_sec: Option<f64>,
    // Turn and tool call counts (from trace file)
    #[serde(default)]
    pub turn_count: u64,
    #[serde(default)]
    pub tool_call_count: u64,
    /// Model API-call time, in milliseconds.
    #[serde(default)]
    pub model_time_ms: u64,
    /// Formatted model time (`"-"` when unknown).
    pub model_time: Option<String>,
    /// Model time in seconds, for numeric sorting.
    pub sort_model_time: Option<f64>,
    /// Tool execution time, in milliseconds.
    #[serde(default)]
    pub tool_time_ms: u64,
    /// Formatted tool time (`"-"` when unknown).
    pub tool_time: Option<String>,
    /// Tool time in seconds, for numeric sorting.
    pub sort_tool_time: Option<f64>,
    /// Human-readable reason the run did not succeed.
    pub error_message: Option<String>,
    /// Grading phase duration, in milliseconds.
    #[serde(default)]
    pub grading_duration_ms: Option<u64>,
    /// Formatted grading time (`None` when the run did not measure it separately).
    pub grading_time: Option<String>,
    // Exercise count fields (from CachedResult)
    pub total_exercises: i32,
    pub successful: i32,
    // Scoring fields
    #[serde(default)]
    pub success_rate: f64,
    #[serde(default)]
    pub speed_score: f64,
    #[serde(default)]
    pub token_score: f64,
    #[serde(default)]
    pub composite_score: f64,
}

impl IndividualResult {
    /// Whether this result belongs to the Advent of Code 2015 family.
    ///
    /// AoC is category-isolated: its days are graded against `benchmark_aoc2015`
    /// instead of an Exercism track, they arrive under their own `language`
    /// (`aoc2015`), and they are listed on their own pages. Any view that
    /// compares or scores models across the Exercism set has to drop them — an
    /// AoC success counted against an Exercism denominator inflates correctness
    /// — while categories this does not recognise are kept, so excluding a future
    /// family is a deliberate change here rather than an accident of
    /// [`benchmark_types::Category::parse`].
    pub fn is_aoc2015(&self) -> bool {
        benchmark_types::Category::parse(&self.category) == benchmark_types::Category::Aoc2015
    }

    /// Whether this result belongs to the SWE-bench Lite family.
    ///
    /// Sweb is category-isolated: its instances are graded against SWE-bench
    /// task images (not an Exercism track), arrive under their own `language`
    /// (`sweb`), and are listed on their own pages. Views that compare or score
    /// models across the Exercism set drop them so a Sweb success counted against
    /// an Exercism denominator cannot inflate correctness.
    pub fn is_sweb(&self) -> bool {
        benchmark_types::Category::parse(&self.category) == benchmark_types::Category::Sweb
    }

    /// Whether this result belongs to the MMLU family.
    ///
    /// MMLU questions are multiple-choice items measured by correctness only,
    /// not speed or token efficiency, and they are listed on their own ranking
    /// page (`/mmlu`). Views that compare or score models across the Exercism
    /// set drop them — an MMLU correct answer counted against an Exercism
    /// denominator would inflate correctness, and its lack of speed/token
    /// signal would pollute those axes.
    pub fn is_mmlu(&self) -> bool {
        benchmark_types::Category::parse(&self.category) == benchmark_types::Category::Mmlu
    }

    /// Whether this result belongs to the QA benchmark family: `mmlu`,
    /// `gpqa`, `mmlupro` or `aime` ([`Category::is_qa`]).
    ///
    /// QA questions are correctness-only items measured by accuracy, not
    /// speed or token efficiency, and each category is listed on its own
    /// ranking page. Views that compare or score models across the Exercism
    /// set drop them — a QA correct answer counted against an Exercism
    /// denominator would inflate correctness, and the lack of speed/token
    /// signal would pollute those axes. A strict superset of [`Self::is_mmlu`]:
    /// MMLU behaviour is unchanged, the three new QA categories join it.
    pub fn is_qa(&self) -> bool {
        benchmark_types::Category::parse(&self.category).is_qa()
    }

    /// Whether this result came from the reference agent: the baseline that
    /// copies the track's reference solution into the container and runs the
    /// tests, without calling a model at all.
    ///
    /// It is a fixture rather than a competitor. It is correct by construction,
    /// and since scoring measures each exercise against its best successful run,
    /// leaving it in would set that reference with compile-and-test wall-clock and
    /// zero prompt tokens, crushing every real model's speed and token score
    /// towards zero. It belongs on the result pages as a baseline, not in a
    /// ranking.
    pub fn is_reference_agent(&self) -> bool {
        self.agent.parse::<benchmark_types::agent::AgentKind>()
            == Ok(benchmark_types::agent::AgentKind::Reference)
    }
}

/// Statistics item for template rendering.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatItem {
    pub name: String,
    pub total: i32,
    pub success: i32,
    pub success_rate_formatted: String,
    pub total_duration: f64,
    pub total_duration_formatted: String,
    // Wall-clock stats
    #[serde(default)]
    pub wall_clock_duration: f64,
    #[serde(default)]
    pub wall_clock_duration_formatted: String,
    // Token statistics
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    #[serde(default)]
    pub uncached_tokens: u64,
    // For model_stats: separate agent and model for URL construction
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    // Calculated: average tokens per second
    pub avg_tokens_per_sec: Option<f64>,
}

/// Aggregate statistics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Statistics {
    pub total_runs: i32,
    pub total_exercises: i32,
    pub successful_exercises: i32,
    pub success_rate: f64,
    pub success_rate_formatted: String,
    pub total_duration: f64,
    pub total_duration_formatted: String,
    // Wall-clock stats (merged overlapping intervals)
    pub wall_clock_duration: f64,
    pub wall_clock_duration_formatted: String,
    // For results page compatibility
    pub total_results: i32,
    pub successful_results: i32,
    pub language_stats: Vec<StatItem>,
    pub agent_stats: Vec<StatItem>,
    pub model_stats: Vec<StatItem>,
    // Per-category aggregation (e.g. polyglot, aoc2015)
    #[serde(default)]
    pub category_stats: Vec<StatItem>,
    // Token statistics
    #[serde(default)]
    pub total_input_tokens: u64,
    #[serde(default)]
    pub total_output_tokens: u64,
    #[serde(default)]
    pub total_cached_tokens: u64,
    #[serde(default)]
    pub total_uncached_tokens: u64,
    pub token_display: String,
}

/// Loading status information
#[derive(Debug, Clone, Serialize)]
pub struct LoadingStatus {
    pub loaded: bool,
    pub result_count: usize,
}

/// Service for reading and managing benchmark results.
#[derive(Debug, Clone)]
pub struct ResultService {
    results_dir: PathBuf,
    cached_results: Arc<RwLock<HashMap<String, CachedResult>>>,
    cached_models: Arc<RwLock<Vec<String>>>,
    /// Flag indicating if initial cache loading is complete
    loaded: Arc<AtomicBool>,
    /// Total number of results in cache (for progress reporting)
    result_count: Arc<AtomicUsize>,
    /// Timestamp of last full cache refresh (ms since epoch).
    last_refresh: Arc<std::sync::Mutex<u64>>,
}

impl ResultService {
    /// Create a new ResultService and start loading results in background.
    pub fn new(results_dir: PathBuf) -> Self {
        let service = Self::empty(results_dir);

        // Start background loading task
        let cached_results = service.cached_results.clone();
        let cached_models = service.cached_models.clone();
        let results_dir = service.results_dir.clone();
        let loaded_flag = service.loaded.clone();
        let count_flag = service.result_count.clone();

        tokio::task::spawn_blocking(move || {
            info!(
                "Starting background loading of benchmark results from: {}",
                results_dir.display()
            );

            // Perform the actual loading (reusing existing logic)
            let temp_service = ResultService {
                results_dir,
                cached_results: cached_results.clone(),
                cached_models: cached_models.clone(),
                loaded: loaded_flag.clone(),
                result_count: count_flag.clone(),
                last_refresh: Arc::new(std::sync::Mutex::new(0)),
            };

            temp_service.load_all_results();

            // Mark loading as complete
            loaded_flag.store(true, Ordering::SeqCst);
            info!("Background result loading complete");
        });

        info!("ResultService initialized - results will be available shortly");
        service
    }

    /// The fields of a fresh service, with no background load started.
    ///
    /// The server always wants `new`. This is the same service without the load
    /// task, for callers that load a directory synchronously — tests scoring a
    /// fixture, mostly, where the spawned task would race their own
    /// `load_all_results` call and hold the Tokio runtime's blocking pool open at
    /// shutdown, which hangs the process instead of failing the test. Public so
    /// hermetic integration tests (which build a [`crate::services::QueueProcessor`]
    /// directly) can construct one without the background load.
    pub fn empty(results_dir: PathBuf) -> Self {
        let loaded = Arc::new(AtomicBool::new(false));
        let result_count = Arc::new(AtomicUsize::new(0));

        Self {
            results_dir,
            cached_results: Arc::new(RwLock::new(HashMap::new())),
            cached_models: Arc::new(RwLock::new(Vec::new())),
            loaded: loaded.clone(),
            result_count,
            last_refresh: Arc::new(std::sync::Mutex::new(0)),
        }
    }
}

/// Completeness info for dashboard filtering.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompletenessInfo {
    /// Total expected exercise count (full or quick-bench).
    pub total_exercises: usize,
    /// List of "agent - model" keys that have results for ALL exercises.
    pub complete_keys: Vec<String>,
}

/// A scored individual result.
#[derive(Debug, Serialize, Clone)]
pub struct ScoredResult {
    pub agent: String,
    pub model: String,
    pub language: String,
    pub exercise: String,
    pub success: bool,
    pub successful: i32,
    pub success_rate: f64,
    pub speed_score: f64,
    pub token_score: f64,
    pub composite_score: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration: Option<String>,
    /// Wall time in seconds — the numeric twin of `duration`, so aggregation and
    /// API consumers never have to re-parse a display string. `None` when the run
    /// recorded no usable duration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_seconds: Option<f64>,
    /// Model API-call time in seconds — the speed axis used for scoring.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_time_seconds: Option<f64>,
    /// Tool execution time in seconds — displayed, not scored as the leading factor.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_time_seconds: Option<f64>,
    pub output_tokens: u64,
    pub input_chars: u64,
    pub output_chars: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens_per_sec: Option<f64>,
    pub detail_url: String,
}

/// Aggregated model score.
#[derive(Debug, Serialize, Clone)]
pub struct ModelScore {
    pub name: String,
    /// Passed every expected exercise. Ranked above every model that failed or
    /// missed one, whatever its timings; see `scoring::get_model_scores`.
    pub perfect: bool,
    pub avg_composite_score: f64,
    pub avg_success_rate: f64,
    pub avg_speed_score: f64,
    pub avg_token_score: f64,
    /// Wall time summed over **every** attempt, failures included: the same set
    /// of runs `total_tokens` counts, and the time the operator actually waited
    /// out. `avg_speed_score` above it averages successful runs only, so the two
    /// are deliberately measured over different sets. Model and tool totals are
    /// separate; speed is scored on model time.
    pub total_duration: f64,
    /// `total_duration` rendered by [`ResultService::format_duration`].
    pub total_duration_formatted: String,
    /// Model time summed over every attempt, failures included.
    pub total_model_time: f64,
    pub total_model_time_formatted: String,
    /// Tool time summed over every attempt, failures included.
    pub total_tool_time: f64,
    pub total_tool_time_formatted: String,
    pub total_tokens: u64,
    pub total_chars: u64,
    pub total_runs: u32,
}

#[cfg(test)]
mod tests {
    use super::trace::parse_chars_from_trace;
    use super::*;

    /// The cache `attempts` field is additive: a serialized result predating
    /// the field still deserializes, falling back to the default of 1 (the
    /// same default `AgentResult` applies) instead of failing.
    #[test]
    fn cached_result_without_attempts_deserializes_with_the_default() {
        let json = r#"{
            "filename": "result_direct_college_biology_college_biology-0001.json",
            "directory": "direct-m",
            "exercise": "college_biology-0001",
            "path": "/results/direct-m/mmlu/result_direct_college_biology_college_biology-0001.json",
            "timestamp": "2026-01-01T00:00:00+00:00",
            "agent": "direct",
            "language": "college_biology",
            "category": "mmlu",
            "model": "m",
            "total_exercises": 1,
            "successful": 1,
            "failed": 0,
            "success_rate": "100.0%",
            "results": [],
            "trace_path": null,
            "has_trace_file": false
        }"#;
        let cached: CachedResult =
            serde_json::from_str(json).expect("a pre-attempts cache entry must deserialize");
        assert_eq!(cached.attempts, 1);
        assert_eq!(cached.mmlu_graded, None);
    }

    fn write_trace(content: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("trace_test_{}.jsonl", std::process::id()));
        std::fs::write(&path, content).expect("write test trace");
        path
    }

    #[test]
    fn parses_pi_and_claude_chars() {
        let pi = r#"{"type":"session","id":"s1"}
{"type":"message","message":{"role":"user","content":[{"type":"text","text":"hello"},{"type":"text","text":" world"}]}}
{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"hi there"},{"type":"toolCall","name":"read"}]}}
"#;
        let p = write_trace(pi);
        // input = "hello" + " world" = 11; output = "hi there" = 8
        assert_eq!(parse_chars_from_trace(&p), (11, 8));
        std::fs::remove_file(&p).ok();

        let claude = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"ok"}]}}
{"type":"user","message":{"role":"user","content":[{"type":"text","text":"abc"}]}}
{"type":"custom_message","content":[{"type":"text","text":"ignored"}]}
"#;
        let p2 = write_trace(claude);
        assert_eq!(parse_chars_from_trace(&p2), (3, 2));
        std::fs::remove_file(&p2).ok();
    }

    #[test]
    fn missing_trace_returns_zero() {
        assert_eq!(
            parse_chars_from_trace(std::path::Path::new("/nonexistent/xyz.jsonl")),
            (0, 0)
        );
    }

    #[test]
    fn derive_run_directory_handles_category_nesting() {
        let base = std::path::Path::new("/tmp/results");
        // Top-level result: {agent}-{model}/result_*.json
        let top = base.join("pi-sonnet").join("result_pi_java_series.json");
        assert_eq!(ResultService::derive_run_directory(&top), "pi-sonnet");
        // Category-namespaced result: {agent}-{model}/aoc2015/result_*.json
        let nested = base
            .join("pi-sonnet")
            .join("aoc2015")
            .join("result_pi_aoc2015_day07.json");
        assert_eq!(ResultService::derive_run_directory(&nested), "pi-sonnet");
        // MMLU results are namespaced the same way; without excluding `mmlu`
        // every run's questions would collide on the `mmlu/...` cache key.
        let mmlu = base
            .join("direct-gpt-5")
            .join("mmlu")
            .join("result_direct_astronomy_test.json");
        assert_eq!(ResultService::derive_run_directory(&mmlu), "direct-gpt-5");
    }

    #[tokio::test]
    async fn recursive_loader_discovers_category_nested_results() {
        let dir = std::env::temp_dir().join(format!("rs-cat-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let agent_dir = dir.join("pi-sonnet");
        let category_dir = agent_dir.join("aoc2015");
        std::fs::create_dir_all(&category_dir).unwrap();

        // A valid AoC result JSON.
        let json = r#"{
            "exerciseName": "day07",
            "language": "aoc2015",
            "success": true,
            "exitCode": 0,
            "output": "",
            "duration": 4.5,
            "startTime": "2026-09-14T11:36:50.836231+00:00",
            "endTime": "2026-09-14T11:36:55.752601+00:00",
            "category": "aoc2015",
            "model": "sonnet"
        }"#;
        std::fs::write(category_dir.join("result_pi_aoc2015_day07.json"), json).unwrap();

        let service = ResultService::new(dir.clone());
        service.load_all_results();
        let count = service.result_count();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            count, 1,
            "recursive loader must find category-nested results"
        );
    }
    #[test]
    fn backfills_model_and_tool_time_from_trace() {
        let dir = std::env::temp_dir().join(format!("rs-timing-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let run_dir = dir.join("pi-sonnet");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(
            run_dir.join("result_pi_rust_leap.json"),
            r#"{
                "exerciseName": "leap",
                "language": "rust",
                "success": true,
                "exitCode": 0,
                "output": "",
                "duration": 5.0,
                "startTime": "2026-01-01T00:00:00+00:00",
                "endTime": "2026-01-01T00:00:05+00:00",
                "model": "sonnet"
            }"#,
        )
        .unwrap();
        std::fs::write(
            run_dir.join("trace_rust_leap.jsonl"),
            r#"{"type":"session","timestamp":"2026-01-01T00:00:01.000Z"}
{"type":"message","timestamp":"2026-01-01T00:00:02.000Z","message":{"role":"assistant","durationMs":1200}}
{"type":"message","timestamp":"2026-01-01T00:00:02.300Z","message":{"role":"toolResult","toolName":"bash","durationMs":300}}
{"type":"message","timestamp":"2026-01-01T00:00:03.000Z","message":{"role":"assistant","durationMs":700}}
"#,
        )
        .unwrap();

        let service = ResultService::empty(dir.clone());
        service.load_all_results();
        let cached = benchmark_types::util::recover_poisoned(service.cached_results.read());
        let result = cached.get("pi-sonnet/rust/leap").expect("loaded result");
        assert_eq!(result.model_time_ms, 1900);
        assert_eq!(result.tool_time_ms, 300);
        drop(cached);

        // The backfill is persisted: remove the trace, reload, and the fields remain.
        let patched = std::fs::read_to_string(run_dir.join("result_pi_rust_leap.json")).unwrap();
        assert!(patched.contains("\"model_time_ms\": 1900"));
        assert!(patched.contains("\"tool_time_ms\": 300"));
        std::fs::remove_file(run_dir.join("trace_rust_leap.jsonl")).unwrap();
        let reloaded = ResultService::empty(dir.clone());
        reloaded.load_all_results();
        let cached = benchmark_types::util::recover_poisoned(reloaded.cached_results.read());
        let result = cached.get("pi-sonnet/rust/leap").expect("reloaded result");
        assert_eq!(result.model_time_ms, 1900);
        assert_eq!(result.tool_time_ms, 300);
        drop(cached);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The shared "newest result wins" recency order is a total order at
    /// nanosecond precision (timestamp -> attempts -> path), used by both the MMLU
    /// cache merge and the MMLU ranking so the two cannot drift apart.
    #[test]
    fn recency_beats_is_a_total_order_at_nanosecond_precision() {
        // Nanosecond timestamps: a 1 ns difference decides even with equal attempts
        // and path (microsecond truncation would have tied these).
        let a = (Some(1_700_000_000_123_456_700), 1u64, "same/path");
        let b = (Some(1_700_000_000_123_456_701), 1u64, "same/path");
        assert!(super::recency_beats(b, a));
        assert!(!super::recency_beats(a, b));

        // Equal timestamps: attempts decide (higher = saved later).
        let low = (Some(5), 1u64, "p");
        let high = (Some(5), 9u64, "p");
        assert!(super::recency_beats(high, low));
        assert!(!super::recency_beats(low, high));

        // Equal timestamp and attempts: path decides, deterministically.
        let pa = (Some(5), 1u64, "aaa");
        let pb = (Some(5), 1u64, "bbb");
        assert!(super::recency_beats(pb, pa));
        assert!(!super::recency_beats(pa, pb));

        // A missing timestamp is not "older": it falls through to attempts.
        let no_ts_high = (None, 3u64, "p");
        let with_ts_low = (Some(99), 1u64, "p");
        assert!(super::recency_beats(no_ts_high, with_ts_low));
        assert!(!super::recency_beats(with_ts_low, no_ts_high));
    }

    /// `parse_epoch_ns` keeps full nanosecond precision from an RFC3339 string and
    /// returns `None` for missing/unparseable input. Sub-microsecond digits must
    /// survive - that is the whole point of nanosecond over microsecond.
    #[test]
    fn parse_epoch_ns_keeps_nanosecond_precision() {
        let whole = super::parse_epoch_ns(Some("2026-01-01T00:00:00+00:00")).expect("parses");
        let frac =
            super::parse_epoch_ns(Some("2026-01-01T00:00:00.123456789+00:00")).expect("parses");
        assert_eq!(
            frac - whole,
            123_456_789,
            "fractional seconds kept as nanos"
        );

        // Sub-microsecond digits distinguish two stamps microseconds would tie.
        let micro =
            super::parse_epoch_ns(Some("2026-01-01T00:00:00.123456000+00:00")).expect("parses");
        assert_eq!(frac - micro, 789, "sub-microsecond digits survive");

        assert_eq!(super::parse_epoch_ns(None), None);
        assert_eq!(super::parse_epoch_ns(Some("not a timestamp")), None);
    }
}
