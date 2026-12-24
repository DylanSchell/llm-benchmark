use chrono::DateTime;
use serde::{Deserialize, Serialize, Serializer};
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

/// Identifies which agent / coding assistant is being benchmarked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentKind {
    /// Copies reference solution and runs tests (baseline).
    Reference,
    /// Anthropic's Claude Code CLI.
    Claude,
    /// Pi coding agent.
    Pi,
}

impl AgentKind {
    /// All supported agent kinds.
    pub const ALL: &[AgentKind] = &[AgentKind::Reference, AgentKind::Claude, AgentKind::Pi];
}

impl FromStr for AgentKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "reference" => Ok(AgentKind::Reference),
            "claude" => Ok(AgentKind::Claude),
            "pi" => Ok(AgentKind::Pi),
            other => Err(format!(
                "Unsupported agent: '{}'. Supported: reference, claude, pi",
                other
            )),
        }
    }
}

impl std::fmt::Display for AgentKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AgentKind::Reference => write!(f, "reference"),
            AgentKind::Claude => write!(f, "claude"),
            AgentKind::Pi => write!(f, "pi"),
        }
    }
}

/// Represents a time interval [start, end) in milliseconds.
#[derive(Debug, Clone, Copy)]
pub struct TimeInterval {
    pub start: u64,
    pub end: u64,
}

impl TimeInterval {
    pub fn duration(&self) -> u64 {
        self.end.saturating_sub(self.start)
    }
}

/// Merges overlapping/adjacent intervals and returns total wall-clock duration.
///
/// Example: [0,100], [50,150], [200,300] → merged [0,150]+[200,300] = 200ms
/// This is the correct way to sum execution times when tasks run in parallel.
pub fn merge_intervals_and_total_duration(intervals: &[TimeInterval]) -> u64 {
    if intervals.is_empty() {
        return 0;
    }

    let mut sorted = intervals.to_vec();
    sorted.sort_by_key(|i| i.start);

    let mut total_duration: u64 = 0;
    let mut current_start = sorted[0].start;
    let mut current_end = sorted[0].end;

    for interval in &sorted[1..] {
        if interval.start <= current_end {
            // Overlapping or adjacent — extend
            current_end = current_end.max(interval.end);
        } else {
            // Disjoint — close current, start new
            total_duration += current_end.saturating_sub(current_start);
            current_start = interval.start;
            current_end = interval.end;
        }
    }

    total_duration += current_end.saturating_sub(current_start);
    total_duration
}

/// Parses an RFC3339 timestamp to Unix epoch milliseconds.
pub fn parse_rfc3339_ms(ts: &str) -> Option<u64> {
    DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|dt| dt.timestamp_millis() as u64)
}

/// Computes wall-clock statistics for a set of results by merging overlapping intervals.
pub fn compute_wall_clock_stats(results: &[AgentResult]) -> WallClockStats {
    if results.is_empty() {
        return WallClockStats::default();
    }

    let intervals: Vec<TimeInterval> = results
        .iter()
        .filter_map(|r| {
            let start_ms = parse_rfc3339_ms(&r.start_time);
            let end_ms = parse_rfc3339_ms(&r.end_time);
            match (start_ms, end_ms) {
                (Some(start), Some(end)) if end >= start => Some(TimeInterval { start, end }),
                _ => None,
            }
        })
        .collect();

    let total_duration = merge_intervals_and_total_duration(&intervals);

    let wall_start = intervals.iter().map(|i| i.start).min().unwrap_or(0);
    let wall_end = intervals.iter().map(|i| i.end).max().unwrap_or(0);
    let wall_clock_span = wall_end.saturating_sub(wall_start);

    let sum_individual: u64 = intervals.iter().map(|i| i.duration()).sum();

    WallClockStats {
        wall_clock_span,
        total_duration,
        sum_individual_durations: sum_individual,
        parallelism_gain: if wall_clock_span > 0 {
            (1.0 - (total_duration as f64 / wall_clock_span as f64)).max(0.0)
        } else {
            0.0
        },
    }
}

/// Statistics about wall-clock execution time vs individual durations.
#[derive(Debug, Clone, Default)]
pub struct WallClockStats {
    /// Earliest start to latest end across all results.
    pub wall_clock_span: u64,
    /// Sum of merged (non-overlapping) intervals — true work time.
    pub total_duration: u64,
    /// Sum of all individual durations (overcounts when parallel).
    pub sum_individual_durations: u64,
    /// Fraction of time saved by parallelism (0.0 = no overlap, ~1.0 = fully parallel).
    pub parallelism_gain: f64,
}

fn serialize_duration_seconds<S>(duration_ms: &u64, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_f64(*duration_ms as f64 / 1000.0)
}

/// Deserializes a duration value that can be an integer (milliseconds),
/// a float (seconds), or a numeric string. Always produces milliseconds.
fn deserialize_duration_ms<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    match value {
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i as u64)
            } else if let Some(f) = n.as_f64() {
                Ok((f * 1000.0) as u64)
            } else {
                Ok(0)
            }
        }
        serde_json::Value::String(s) => {
            Ok(s.parse::<f64>().map(|f| (f * 1000.0) as u64).unwrap_or(0))
        }
        _ => Ok(0),
    }
}

/// Deserializes a timestamp that can be a Unix epoch float, integer, or
/// RFC3339 string. Always produces an RFC3339 string.
fn deserialize_timestamp<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    match value {
        serde_json::Value::Number(n) => {
            if let Some(f) = n.as_f64() {
                let secs = if f > 1e12 { f / 1000.0 } else { f };
                if let Some(dt) = chrono::DateTime::from_timestamp(secs as i64, 0) {
                    Ok(dt.to_rfc3339())
                } else {
                    Ok(String::new())
                }
            } else {
                Ok(String::new())
            }
        }
        serde_json::Value::String(s) => Ok(s),
        _ => Ok(String::new()),
    }
}

use crate::cancellation::CancellationToken;
use crate::exercise_source::ExerciseSource;

// `async_trait` boxes each future itself, so Clippy reads the generated `#[must_use]` as
// redundant; there is no attribute in this source to remove (clippy::double_must_use).
/// Error type carried across the [`Agent`] trait boundary.
///
/// Boxed rather than an enum so each adapter (`pi`, `claude`, `reference`) can fail with
/// whatever it fails with — which is also why every caller has to re-wrap it into
/// `anyhow` by hand and no caller can branch on the failure. A typed `AgentError` enum
/// is the follow-up, and this alias is what makes it a one-file change.
pub type AgentError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Opaque handle for a run whose agent phase has finished and whose
/// verification (grading) is still owed.
///
/// Phase B — trace export, test/eval run, grading and result build — is the
/// single [`complete`](VerificationHandle::complete) call. The handle is
/// deliberately opaque (a trait object): the concrete handles live in
/// `benchmark-core` and hold a `Sandbox`, so a typed handle here would cycle
/// the dependency. The handle owns the sandbox `Arc` (dropping it tears the
/// pod/container down — `Drop` runs on the normal path, on errors and on
/// panics) and the work dir, so cleanup happens exactly once however phase B
/// ends.
#[async_trait::async_trait]
pub trait VerificationHandle: Send + Sync {
    /// Run the verification phase and return the final [`AgentResult`].
    ///
    /// Implementations must pass the cancellation token captured at phase-A
    /// time to every sandbox command they issue: a token fired during grading
    /// has to kill the test/eval run instead of waiting out the container
    /// timeout. The agent's own token field must not be re-read here — the
    /// agent object is shared across exercises and may already carry the next
    /// session's token by the time this runs detached.
    async fn complete(&self) -> Result<AgentResult, AgentError>;
}

/// Outcome of a phased agent run (see [`Agent::run_phased_sweb`] and
/// [`Agent::run_phased_exercise`]).
// The size difference is inherent to the settled design (`Complete(AgentResult)`
// unboxed); this enum is constructed once per run and moved into a task, never
// in a hot collection, so the 304-byte worst case is irrelevant.
#[allow(clippy::large_enum_variant)]
pub enum PhasedOutcome {
    /// Agent phase done, grading owed. The handle carries everything phase B
    /// needs (sandbox, work dir, identity, timing, agent exit status,
    /// results dir, cancellation token); drop it to tear the pod down and
    /// remove the work dir.
    Pending(Arc<dyn VerificationHandle>),
    /// Nothing to grade — the run finished inline (e.g. cancelled during the
    /// agent phase, or a path with no verification step). Existing inline
    /// flow: the caller owns any work-dir cleanup, exactly as with the
    /// monolithic methods.
    Complete(AgentResult),
}

#[allow(clippy::double_must_use)]
#[async_trait::async_trait]
pub trait Agent: Send + Sync {
    async fn run_exercise(
        &self,
        exercise: &crate::exercise::Exercise,
        source: &dyn ExerciseSource,
        model: &str,
        thinking_level: Option<&str>,
        results_dir: &Path,
    ) -> Result<AgentResult, AgentError>;

    /// Run an exercise with a custom Docker container timeout override (in seconds).
    /// When `Some(secs)`, overrides the default container timeout. When `None`,
    /// the default from config is used.
    async fn run_exercise_with_timeout(
        &self,
        exercise: &crate::exercise::Exercise,
        source: &dyn ExerciseSource,
        model: &str,
        thinking_level: Option<&str>,
        results_dir: &Path,
        timeout_override_secs: Option<u64>,
    ) -> Result<AgentResult, AgentError>;

    /// Run an Advent of Code 2015 puzzle day.
    ///
    /// Unlike `run_exercise`, there is no test suite: the agent is given a
    /// description and a generated input, solves it in any language, and
    /// validates its answer against a validator endpoint. Implementations
    /// write the final answers to the work dir and validate against
    /// `aoc2015::solve`.
    async fn run_aoc(
        &self,
        day: &crate::aoc::AocDay,
        work_dir: &Path,
        validator_url: &str,
        model: &str,
        thinking_level: Option<&str>,
        results_dir: &Path,
    ) -> Result<AgentResult, AgentError> {
        let _ = (
            day,
            work_dir,
            validator_url,
            model,
            thinking_level,
            results_dir,
        );
        Err(format!("agent {} does not support AoC runs", self.get_name()).into())
    }

    /// Run a SWE-bench Lite instance in its task image.
    ///
    /// `work_dir` is the host scratch directory materialised with the instance assets and mounted
    /// at `/workspace` inside the sandbox; the repository is at `/testbed` in the task image
    /// `image`. Implementations run the agent (or apply `gold.patch` for the reference baseline),
    /// then run `eval.sh` in the same sandbox and grade its output against `tests.json`.
    ///
    /// Default: unsupported, like [`Self::run_aoc`].
    #[allow(clippy::too_many_arguments)]
    async fn run_sweb(
        &self,
        instance_id: &str,
        work_dir: &Path,
        image: &str,
        model: &str,
        thinking_level: Option<&str>,
        results_dir: &Path,
        eval_timeout_secs: u64,
    ) -> Result<AgentResult, AgentError> {
        let _ = (
            instance_id,
            work_dir,
            image,
            model,
            thinking_level,
            results_dir,
            eval_timeout_secs,
        );
        Err(format!("agent {} does not support SWE-bench runs", self.get_name()).into())
    }

    /// Phased SWE-bench entry point: run the agent phase (sandbox + agent run
    /// + timing) and return either the final result (nothing to grade, e.g.
    /// cancelled during the agent phase) or a [`PhasedOutcome::Pending`]
    /// handle the caller can finish later in a detached task.
    ///
    /// Benchmark-time semantics are unchanged: `duration_ms` on the eventual
    /// result is the agent phase only. On `Pending`, the handle owns the work
    /// dir (its `Drop` removes it); on `Complete` or an error, the caller
    /// owns the work dir, exactly as with [`Self::run_sweb`].
    ///
    /// Default: today's monolithic [`Self::run_sweb`] wrapped as
    /// [`PhasedOutcome::Complete`], so adapters without a verification split
    /// (`claude`, the CLI path) keep current behavior untouched.
    #[allow(clippy::too_many_arguments)]
    async fn run_phased_sweb(
        &self,
        instance_id: &str,
        work_dir: &Path,
        image: &str,
        model: &str,
        thinking_level: Option<&str>,
        results_dir: &Path,
        eval_timeout_secs: u64,
    ) -> Result<PhasedOutcome, AgentError> {
        Ok(PhasedOutcome::Complete(
            self.run_sweb(
                instance_id,
                work_dir,
                image,
                model,
                thinking_level,
                results_dir,
                eval_timeout_secs,
            )
            .await?,
        ))
    }

    /// Phased polyglot (Exercism) entry point — same contract as
    /// [`Self::run_phased_sweb`], against [`Self::run_exercise_with_timeout`].
    ///
    /// The source is taken by value (`Arc`) so a pending handle can own it:
    /// phase B copies fresh tests from the source, and the borrowed form the
    /// monolithic method takes cannot outlive the detached task.
    ///
    /// Default: today's monolithic flow wrapped as [`PhasedOutcome::Complete`].
    #[allow(clippy::too_many_arguments)]
    async fn run_phased_exercise(
        &self,
        exercise: &crate::exercise::Exercise,
        source: Arc<dyn ExerciseSource>,
        model: &str,
        thinking_level: Option<&str>,
        results_dir: &Path,
        timeout_override_secs: Option<u64>,
    ) -> Result<PhasedOutcome, AgentError> {
        Ok(PhasedOutcome::Complete(
            self.run_exercise_with_timeout(
                exercise,
                source.as_ref(),
                model,
                thinking_level,
                results_dir,
                timeout_override_secs,
            )
            .await?,
        ))
    }

    /// Finish a phased run: execute phase B (verification/grading) on the
    /// handle from [`PhasedOutcome::Pending`] and return the final
    /// [`AgentResult`].
    ///
    /// Default: delegate to [`VerificationHandle::complete`] — the handle is
    /// self-contained. Adapters override only if phase B needs adapter state
    /// the handle does not carry.
    async fn finish_verification(
        &self,
        handle: Arc<dyn VerificationHandle>,
    ) -> Result<AgentResult, AgentError> {
        handle.complete().await
    }

    /// Returns the agent's name (e.g., "reference", "claude", "pi").
    fn get_name(&self) -> &str;

    /// Attach a cancellation token to this agent. When the token is cancelled
    /// (e.g. the user cancels the benchmark session), the agent should abort
    /// its in-flight Docker command promptly instead of waiting out the
    /// container timeout. The default implementation is a no-op for agents
    /// that don't support cancellation.
    fn set_cancellation_token(&self, _token: Option<CancellationToken>) {}
}

/// Unified result from running an exercise through an agent.
///
/// Used at both runtime (agents produce these) and for reporting
/// (deserialized from persisted result files). Serde aliases provide
/// backward compatibility with both camelCase and snake_case formats
/// from earlier versions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentResult {
    /// Benchmark family this result belongs to. Defaults to `Polyglot` so
    /// existing result files (which predate categories) still deserialize.
    #[serde(default)]
    pub category: crate::Category,
    #[serde(rename = "exerciseName", alias = "exercise_name")]
    pub exercise_name: String,
    pub language: String,
    pub success: bool,
    #[serde(rename = "exitCode", alias = "exit_code", default)]
    pub exit_code: i32,
    #[serde(default)]
    pub output: String,
    #[serde(
        rename = "duration",
        alias = "durationMs",
        alias = "duration_ms",
        deserialize_with = "deserialize_duration_ms",
        serialize_with = "serialize_duration_seconds"
    )]
    pub duration_ms: u64,
    #[serde(
        rename = "startTime",
        alias = "start_time",
        deserialize_with = "deserialize_timestamp",
        default
    )]
    pub start_time: String,
    #[serde(
        rename = "endTime",
        alias = "end_time",
        deserialize_with = "deserialize_timestamp",
        default
    )]
    pub end_time: String,
    #[serde(
        rename = "errorMessage",
        alias = "error_message",
        skip_serializing_if = "Option::is_none",
        default
    )]
    pub error_message: Option<String>,
    #[serde(rename = "containerId", default)]
    pub container_id: String,

    // ── Extended fields (not present in all result files — use #[serde(default)]) ──
    #[serde(default = "default_attempts")]
    pub attempts: u64,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub trace: Option<String>,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default, rename = "cachedInputTokens")]
    pub cached_input_tokens: u64,
    #[serde(default, rename = "uncachedInputTokens")]
    pub uncached_input_tokens: u64,
    /// Sum of assistant API-call durations from the agent trace, in milliseconds.
    /// Zero for agents that do not emit timing traces or for old results awaiting backfill.
    #[serde(default, alias = "modelTimeMs")]
    pub model_time_ms: u64,
    /// Sum of tool-result execution durations from the agent trace, in milliseconds.
    #[serde(default, alias = "toolTimeMs")]
    pub tool_time_ms: u64,
    /// Duration of the post-agent verification phase (trace export + test/eval +
    /// grading + result build), in milliseconds.
    ///
    /// Set only by phased runs that measure grading separately (the handle behind
    /// `PhasedOutcome::Pending`); `None` on monolithic runs and on every result
    /// file written before this field existed. Additive per the result-schema
    /// invariants: old files deserialize via the serde `default`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grading_duration_ms: Option<u64>,

    // ── MMLU fields (present only on `mmlu`-category results — use #[serde(default)]) ──
    /// The seed the stratified draw that produced this question was recorded
    /// under, so a run is reproducible from the result alone. `None` on every
    /// result written before this field existed and on non-MMLU results.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mmlu_seed: Option<u64>,
    /// Number of few-shot exemplars the prompt carried (0 zero-shot, 5
    /// five-shot). `None` on results written before this field existed and on
    /// non-MMLU results.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mmlu_shots: Option<u8>,
    /// Whether this result carries a grading verdict: `Some(true)` for a
    /// graded answer (correct or graded wrong), `Some(false)` for a result
    /// explicitly marked ungraded, `None` for results written before this
    /// field existed. The ranking treats `Some(false)` as "no verdict" and
    /// excludes it; `None` (legacy) is not retroactively ungraded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mmlu_graded: Option<bool>,

    // ── QA fields (present only on `gpqa`/`mmlupro`/`aime`-category results —
    //    use #[serde(default)]) ──
    /// Whether this result carries a grading verdict for one of the three new
    /// QA categories: `Some(true)` for a graded answer (correct or graded
    /// wrong), `Some(false)` for a result explicitly marked ungraded, `None`
    /// for results written before this field existed and for non-QA results.
    /// MMLU keeps its own [`mmlu_graded`](Self::mmlu_graded) field; this is
    /// the additive counterpart for `gpqa`/`mmlupro`/`aime`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qa_graded: Option<bool>,
    /// Number of few-shot exemplars the MMLU-Pro prompt carried (0 zero-shot,
    /// 5 five-shot CoT). `None` on results written before this field existed
    /// and on categories that sample nothing (GPQA, AIME).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qa_shots: Option<u8>,
    /// The seed the stratified draw that produced an MMLU-Pro question was
    /// recorded under, so a run is reproducible from the result alone. `None`
    /// on results written before this field existed and on categories that
    /// sample nothing (GPQA, AIME).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qa_seed: Option<u64>,
    /// The AIME year the problem belongs to (1983–2025). `None` on results
    /// written before this field existed and on non-AIME results.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qa_year: Option<i32>,
    /// The AIME sitting the problem belongs to — `"AIME I"`, `"AIME II"`, or
    /// `"single_sitting"` for the pre-2000 single-sitting years (the
    /// `AimePart` label). `None` on results written before this field existed
    /// and on non-AIME results.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qa_part: Option<String>,

    /// The reasoning-effort (thinking) level the run was scheduled with:
    /// `off`, `minimal`, `low`, `medium`, `high` or `xhigh` (the QA run
    /// forms' accepted set — issue #44), or absent when the run carried none
    /// (the model/endpoint default). QA categories stamp the level the run
    /// form selected, so results record the effort behind the score and
    /// consumers (e.g. `/compare`-style grouping) can treat effort levels as
    /// distinct runs. `None` on results written before this field existed.
    /// Additive per the result-schema invariants: old files deserialize via
    /// the serde `default`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<String>,
}

fn default_attempts() -> u64 {
    1
}

impl AgentResult {
    /// Parses start_time to Unix epoch milliseconds.
    pub fn start_ms(&self) -> Option<u64> {
        parse_rfc3339_ms(&self.start_time)
    }

    /// Parses end_time to Unix epoch milliseconds.
    pub fn end_ms(&self) -> Option<u64> {
        parse_rfc3339_ms(&self.end_time)
    }

    /// Whether this result belongs to a QA benchmark category (`mmlu`,
    /// `gpqa`, `mmlupro`, `aime`): correctness-only runs on the direct LLM
    /// endpoint that rank on their own accuracy pages and are excluded from
    /// the Exercism compare/scoring views. Delegates to
    /// [`Category::is_qa`](crate::Category::is_qa).
    pub fn is_qa(&self) -> bool {
        self.category.is_qa()
    }
}

impl AgentResult {
    pub fn builder() -> AgentResultBuilder {
        AgentResultBuilder::new()
    }

    /// A human-readable key uniquely identifying this result within its category.
    pub fn key(&self) -> String {
        format!("{}-{}-{}", self.language, self.exercise_name, self.category)
    }
}

#[derive(Default)]
pub struct AgentResultBuilder {
    category: Option<crate::Category>,
    exercise_name: Option<String>,
    language: Option<String>,
    success: bool,
    exit_code: i32,
    output: String,
    duration_ms: u64,
    start_time: Option<String>,
    end_time: Option<String>,
    error_message: Option<String>,
    container_id: Option<String>,
    attempts: Option<u64>,
    model: Option<String>,
    trace: Option<String>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
    uncached_input_tokens: Option<u64>,
    model_time_ms: u64,
    tool_time_ms: u64,
    grading_duration_ms: Option<u64>,
    mmlu_seed: Option<u64>,
    mmlu_shots: Option<u8>,
    mmlu_graded: Option<bool>,
    qa_graded: Option<bool>,
    qa_shots: Option<u8>,
    qa_seed: Option<u64>,
    qa_year: Option<i32>,
    qa_part: Option<String>,
    thinking_level: Option<String>,
}

impl AgentResultBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn category(mut self, category: crate::Category) -> Self {
        self.category = Some(category);
        self
    }

    pub fn exercise_name(mut self, exercise_name: String) -> Self {
        self.exercise_name = Some(exercise_name);
        self
    }

    pub fn language(mut self, language: String) -> Self {
        self.language = Some(language);
        self
    }

    pub fn success(mut self, success: bool) -> Self {
        self.success = success;
        self
    }

    pub fn exit_code(mut self, exit_code: i32) -> Self {
        self.exit_code = exit_code;
        self
    }

    pub fn output(mut self, output: String) -> Self {
        self.output = output;
        self
    }

    pub fn duration_ms(mut self, duration_ms: u64) -> Self {
        self.duration_ms = duration_ms;
        self
    }

    pub fn start_time(mut self, start_time: String) -> Self {
        self.start_time = Some(start_time);
        self
    }

    pub fn end_time(mut self, end_time: String) -> Self {
        self.end_time = Some(end_time);
        self
    }

    pub fn error_message(mut self, error_message: Option<String>) -> Self {
        self.error_message = error_message;
        self
    }

    pub fn container_id(mut self, container_id: String) -> Self {
        self.container_id = Some(container_id);
        self
    }

    pub fn attempts(mut self, attempts: u64) -> Self {
        self.attempts = Some(attempts);
        self
    }

    pub fn model(mut self, model: String) -> Self {
        self.model = Some(model);
        self
    }

    pub fn trace(mut self, trace: String) -> Self {
        self.trace = Some(trace);
        self
    }

    pub fn input_tokens(mut self, tokens: u64) -> Self {
        self.input_tokens = Some(tokens);
        self
    }

    pub fn output_tokens(mut self, tokens: u64) -> Self {
        self.output_tokens = Some(tokens);
        self
    }

    pub fn cached_input_tokens(mut self, tokens: u64) -> Self {
        self.cached_input_tokens = Some(tokens);
        self
    }

    pub fn uncached_input_tokens(mut self, tokens: u64) -> Self {
        self.uncached_input_tokens = Some(tokens);
        self
    }

    pub fn model_time_ms(mut self, model_time_ms: u64) -> Self {
        self.model_time_ms = model_time_ms;
        self
    }

    pub fn tool_time_ms(mut self, tool_time_ms: u64) -> Self {
        self.tool_time_ms = tool_time_ms;
        self
    }

    /// Duration of the post-agent verification phase, in milliseconds.
    /// Phase A (the agent run) never sets this; phase B does.
    pub fn grading_duration_ms(mut self, grading_duration_ms: Option<u64>) -> Self {
        self.grading_duration_ms = grading_duration_ms;
        self
    }

    /// The seed the stratified draw that produced this MMLU question was
    /// recorded under. MMLU results only.
    pub fn mmlu_seed(mut self, mmlu_seed: Option<u64>) -> Self {
        self.mmlu_seed = mmlu_seed;
        self
    }

    /// Number of few-shot exemplars the MMLU prompt carried (0 or 5).
    pub fn mmlu_shots(mut self, mmlu_shots: Option<u8>) -> Self {
        self.mmlu_shots = mmlu_shots;
        self
    }

    /// Whether the MMLU result carries a grading verdict. `Some(true)` for a
    /// graded answer, `Some(false)` for an explicitly ungraded result; leave
    /// `None` unset for non-MMLU results.
    pub fn mmlu_graded(mut self, mmlu_graded: Option<bool>) -> Self {
        self.mmlu_graded = mmlu_graded;
        self
    }

    /// Whether a QA-category result (`gpqa`/`mmlupro`/`aime`) carries a
    /// grading verdict. `Some(true)` for a graded answer, `Some(false)` for
    /// an explicitly ungraded result; leave `None` unset for non-QA results.
    /// MMLU keeps [`mmlu_graded`](Self::mmlu_graded).
    pub fn qa_graded(mut self, qa_graded: Option<bool>) -> Self {
        self.qa_graded = qa_graded;
        self
    }

    /// Number of few-shot exemplars the MMLU-Pro prompt carried (0 or 5).
    pub fn qa_shots(mut self, qa_shots: Option<u8>) -> Self {
        self.qa_shots = qa_shots;
        self
    }

    /// The seed the stratified draw that produced an MMLU-Pro question was
    /// recorded under.
    pub fn qa_seed(mut self, qa_seed: Option<u64>) -> Self {
        self.qa_seed = qa_seed;
        self
    }

    /// The AIME year the problem belongs to (1983–2025). AIME results only.
    pub fn qa_year(mut self, qa_year: Option<i32>) -> Self {
        self.qa_year = qa_year;
        self
    }

    /// The AIME sitting the problem belongs to (the Roman numeral part, `I`
    /// or `II`). AIME results only; `None` for single-sitting years.
    pub fn qa_part(mut self, qa_part: Option<String>) -> Self {
        self.qa_part = qa_part;
        self
    }

    /// The reasoning-effort (thinking) level the run was scheduled with
    /// (`off`/`minimal`/`low`/`medium`/`high`/`xhigh`, issue #44). Leave
    /// `None` unset for runs that carried no level — the key is then skipped
    /// in the serialized form.
    pub fn thinking_level(mut self, thinking_level: Option<String>) -> Self {
        self.thinking_level = thinking_level;
        self
    }

    pub fn build(self) -> AgentResult {
        let now = chrono::Utc::now();
        AgentResult {
            category: self.category.unwrap_or_default(),
            exercise_name: self.exercise_name.unwrap_or_default(),
            language: self.language.unwrap_or_default(),
            success: self.success,
            exit_code: self.exit_code,
            output: self.output,
            duration_ms: self.duration_ms,
            start_time: self.start_time.unwrap_or_else(|| now.to_rfc3339()),
            end_time: self.end_time.unwrap_or_else(|| now.to_rfc3339()),
            error_message: self.error_message,
            container_id: self.container_id.unwrap_or_default(),
            attempts: self.attempts.unwrap_or(1),
            model: self.model.unwrap_or_default(),
            trace: self.trace,
            input_tokens: self.input_tokens.unwrap_or(0),
            output_tokens: self.output_tokens.unwrap_or(0),
            cached_input_tokens: self.cached_input_tokens.unwrap_or(0),
            uncached_input_tokens: self.uncached_input_tokens.unwrap_or(0),
            model_time_ms: self.model_time_ms,
            tool_time_ms: self.tool_time_ms,
            grading_duration_ms: self.grading_duration_ms,
            mmlu_seed: self.mmlu_seed,
            mmlu_shots: self.mmlu_shots,
            mmlu_graded: self.mmlu_graded,
            qa_graded: self.qa_graded,
            qa_shots: self.qa_shots,
            qa_seed: self.qa_seed,
            qa_year: self.qa_year,
            qa_part: self.qa_part,
            thinking_level: self.thinking_level,
        }
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// Existing result files store timestamps as float epoch seconds and
    /// durations as float seconds. Verify backward-compatible deserialization.
    #[test]
    fn test_deserialize_existing_format() {
        let json = r#"{
            "exerciseName": "say",
            "language": "javascript",
            "success": true,
            "exitCode": 0,
            "output": "test output",
            "duration": 19.625758,
            "startTime": 1776844386.963946,
            "endTime": 1776844406.589704
        }"#;

        let result: AgentResult =
            serde_json::from_str(json).expect("should deserialize existing format");
        assert_eq!(result.exercise_name, "say");
        assert_eq!(result.language, "javascript");
        assert!(result.success);
        assert_eq!(result.exit_code, 0);
        // Float seconds → ms
        assert_eq!(result.duration_ms, 19625);
        // Float epoch seconds → RFC3339 string
        assert!(!result.start_time.is_empty());
        assert!(!result.end_time.is_empty());
        assert!(result.start_time.contains("2026")); // roughly correct year
    }

    /// Existing result files predate categories: an absent `category` must
    /// deserialize to `Polyglot`, and a builder that doesn't set one must too.
    #[test]
    fn category_defaults_to_polyglot() {
        let json = r#"{"exerciseName": "foo", "language": "java", "success": true, "exitCode": 0, "output": "", "duration": 0.5, "startTime": "", "endTime": ""}"#;
        let result: AgentResult = serde_json::from_str(json).expect("should deserialize");
        assert_eq!(result.category, crate::Category::Polyglot);

        let built = AgentResult::builder()
            .exercise_name("foo".to_string())
            .language("java".to_string())
            .success(true)
            .build();
        assert_eq!(built.category, crate::Category::Polyglot);
    }

    /// An AoC result round-trips its category.
    #[test]
    fn category_round_trips() {
        let result = AgentResult::builder()
            .category(crate::Category::Aoc2015)
            .exercise_name("day07".to_string())
            .language("aoc2015".to_string())
            .success(true)
            .build();
        let json = serde_json::to_string(&result).unwrap();
        assert!(json.contains("\"category\":\"aoc2015\""));
        let back: AgentResult = serde_json::from_str(&json).unwrap();
        assert_eq!(back.category, crate::Category::Aoc2015);
    }

    /// Older files may omit containerId, model, token counts.
    #[test]
    fn test_deserialize_minimal_fields() {
        let json = r#"{"exerciseName": "foo", "language": "java", "success": false, "exitCode": 1, "output": "", "duration": 0.5, "startTime": "", "endTime": ""}"#;
        let result: AgentResult =
            serde_json::from_str(json).expect("should deserialize minimal fields");
        assert_eq!(result.container_id, ""); // default
        assert_eq!(result.model, ""); // default
        assert_eq!(result.attempts, 1); // default
        assert_eq!(result.input_tokens, 0);
    }

    /// Files with null errorMessage should deserialize to None.
    #[test]
    fn test_null_error_message() {
        let json = r#"{"exerciseName": "x", "language": "go", "success": true, "exitCode": 0, "output": "", "duration": 1.0, "startTime": "", "endTime": "", "errorMessage": null}"#;
        let result: AgentResult =
            serde_json::from_str(json).expect("null errorMessage should work");
        assert!(result.error_message.is_none());
    }
    /// Timing fields serialize in snake_case and accept camelCase aliases.
    #[test]
    fn timing_fields_round_trip() {
        let result = AgentResult::builder()
            .exercise_name("foo".to_string())
            .language("rust".to_string())
            .success(true)
            .model_time_ms(1200)
            .tool_time_ms(300)
            .build();
        let json = serde_json::to_string(&result).unwrap();
        assert!(json.contains("\"model_time_ms\":1200"));
        assert!(json.contains("\"tool_time_ms\":300"));

        let alias = r#"{"exerciseName":"foo","language":"rust","success":true,"exitCode":0,"output":"","duration":1.0,"startTime":"","endTime":"","modelTimeMs":9,"toolTimeMs":4}"#;
        let parsed: AgentResult = serde_json::from_str(alias).unwrap();
        assert_eq!(parsed.model_time_ms, 9);
        assert_eq!(parsed.tool_time_ms, 4);
    }

    /// A REAL historical result file (pre-dating `grading_duration_ms`, copied
    /// verbatim from `~/Developer/benchmark-results`) must deserialize: the
    /// absent field defaults to `None`, and the legacy float-epoch timestamps
    /// and float-seconds duration still parse. The repo's real-file rule for
    /// schema changes.
    #[test]
    fn historical_real_result_deserializes_without_grading_duration() {
        let json = include_str!("fixtures/historical_result_pi_javascript_say.json");
        let result: AgentResult =
            serde_json::from_str(json).expect("real historical result must deserialize");
        assert!(
            result.grading_duration_ms.is_none(),
            "pre-feature files must not carry grading_duration_ms"
        );
        assert_eq!(result.mmlu_seed, None, "real files predate the MMLU fields");
        assert_eq!(result.mmlu_shots, None);
        assert_eq!(result.mmlu_graded, None);
        assert_eq!(result.exercise_name, "say");
        assert_eq!(result.language, "javascript");
        assert!(result.success);
        assert_eq!(result.exit_code, 0);
        // Float seconds -> ms, as before this change.
        assert_eq!(result.duration_ms, 19625);
        assert!(result.start_ms().is_some());
        assert!(result.end_ms().is_some());
    }

    /// The MMLU fields are additive: result files (and real historical files)
    /// written before them deserialize with all three as `None`, and a builder
    /// that does not set them produces JSON without the keys.
    #[test]
    fn mmlu_fields_default_to_none_on_old_and_non_mmlu_results() {
        // A pre-MMLU result file: none of the three keys present.
        let json = r#"{"exerciseName": "two-fer", "language": "rust", "success": true, "exitCode": 0, "output": "", "duration": 1.0, "startTime": "", "endTime": ""}"#;
        let result: AgentResult = serde_json::from_str(json).expect("old file must deserialize");
        assert_eq!(result.mmlu_seed, None);
        assert_eq!(result.mmlu_shots, None);
        assert_eq!(result.mmlu_graded, None);

        // An explicit null is the same as absent.
        let json = r#"{"exerciseName": "two-fer", "language": "rust", "success": true, "exitCode": 0, "output": "", "duration": 1.0, "startTime": "", "endTime": "", "mmlu_seed": null, "mmlu_shots": null, "mmlu_graded": null}"#;
        let result: AgentResult = serde_json::from_str(json).expect("null fields must deserialize");
        assert_eq!(result.mmlu_seed, None);
        assert_eq!(result.mmlu_shots, None);
        assert_eq!(result.mmlu_graded, None);

        // A builder that sets nothing emits none of the keys.
        let built = AgentResult::builder()
            .exercise_name("two-fer".to_string())
            .language("rust".to_string())
            .success(true)
            .build();
        let json = serde_json::to_string(&built).unwrap();
        assert!(!json.contains("mmlu_seed"));
        assert!(!json.contains("mmlu_shots"));
        assert!(!json.contains("mmlu_graded"));
    }

    /// A real MMLU result round-trips all three fields through the builder and
    /// serde, with the values the direct executor stamps on it.
    #[test]
    fn mmlu_fields_round_trip() {
        let result = AgentResult::builder()
            .category(crate::Category::Mmlu)
            .exercise_name("college_biology-0042".to_string())
            .language("college_biology".to_string())
            .success(true)
            .mmlu_seed(Some(123456789))
            .mmlu_shots(Some(5))
            .mmlu_graded(Some(true))
            .build();
        let json = serde_json::to_string(&result).unwrap();
        assert!(json.contains("\"mmlu_seed\":123456789"));
        assert!(json.contains("\"mmlu_shots\":5"));
        assert!(json.contains("\"mmlu_graded\":true"));

        let back: AgentResult = serde_json::from_str(&json).unwrap();
        assert_eq!(back.mmlu_seed, Some(123456789));
        assert_eq!(back.mmlu_shots, Some(5));
        assert_eq!(back.mmlu_graded, Some(true));

        // The explicitly-ungraded shape survives too.
        let ungraded = AgentResult::builder()
            .category(crate::Category::Mmlu)
            .exercise_name("astronomy-0001".to_string())
            .language("astronomy".to_string())
            .success(false)
            .mmlu_graded(Some(false))
            .build();
        let json = serde_json::to_string(&ungraded).unwrap();
        assert!(json.contains("\"mmlu_graded\":false"));
        let back: AgentResult = serde_json::from_str(&json).unwrap();
        assert_eq!(back.mmlu_graded, Some(false));
    }

    /// New results carry the field and round-trip; `None` stays out of the
    /// serialized form (additive, no noise for monolithic runs).
    #[test]
    fn grading_duration_ms_round_trips() {
        let with_it = AgentResult::builder()
            .exercise_name("foo".to_string())
            .language("rust".to_string())
            .success(true)
            .grading_duration_ms(Some(1234))
            .build();
        let json = serde_json::to_string(&with_it).unwrap();
        assert!(json.contains("\"grading_duration_ms\":1234"));
        let back: AgentResult = serde_json::from_str(&json).unwrap();
        assert_eq!(back.grading_duration_ms, Some(1234));

        let without = AgentResult::builder()
            .exercise_name("foo".to_string())
            .language("rust".to_string())
            .success(true)
            .build();
        let json = serde_json::to_string(&without).unwrap();
        assert!(!json.contains("grading_duration_ms"));
        let back: AgentResult = serde_json::from_str(&json).unwrap();
        assert_eq!(back.grading_duration_ms, None);
    }

    /// Opportunistic scan of the real results directory (read-only): every
    /// `result_*.json` under `~/Developer/benchmark-results` must still
    /// deserialize after the field was added. Skipped when the directory is
    /// absent (CI machines). Bounded and deterministic: up to 400 files spread
    /// evenly across the sorted path list.
    #[test]
    fn live_results_directory_still_deserializes() {
        let Some(home) = std::env::var_os("HOME") else {
            eprintln!("live-result scan: HOME not set, skipping");
            return;
        };
        let root = std::path::Path::new(&home)
            .join("Developer")
            .join("benchmark-results");
        if !root.is_dir() {
            eprintln!("live-result scan: {} absent, skipping", root.display());
            return;
        }

        fn collect(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    collect(&path, out);
                } else if path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("result_") && n.ends_with(".json"))
                {
                    out.push(path);
                }
            }
        }

        let mut paths = Vec::new();
        collect(&root, &mut paths);
        paths.sort();
        assert!(
            !paths.is_empty(),
            "results directory holds no result files?"
        );

        const MAX: usize = 400;
        let stride = (paths.len() / MAX).max(1);
        let sampled: Vec<_> = paths.into_iter().step_by(stride).take(MAX).collect();

        let mut failures = Vec::new();
        for path in &sampled {
            match std::fs::read_to_string(path) {
                Ok(content) => {
                    if let Err(e) = serde_json::from_str::<AgentResult>(&content) {
                        failures.push(format!("{}: {e}", path.display()));
                    }
                }
                Err(e) => failures.push(format!("{}: read failed: {e}", path.display())),
            }
        }
        assert!(
            failures.is_empty(),
            "{} of {} sampled real result files failed to deserialize:\n{}",
            failures.len(),
            sampled.len(),
            failures.join("\n")
        );
        eprintln!(
            "live-result scan: {} sampled files from {} all deserialize",
            sampled.len(),
            root.display()
        );
    }

    /// `AgentResult::is_qa()` is true for exactly the four QA categories and
    /// false for every other family, including the defaulted category.
    #[test]
    fn agent_result_is_qa() {
        let result_for = |category: crate::Category| {
            AgentResult::builder()
                .category(category)
                .exercise_name("foo".to_string())
                .language("rust".to_string())
                .success(true)
                .build()
        };

        assert!(result_for(crate::Category::Mmlu).is_qa());
        assert!(result_for(crate::Category::Gpqa).is_qa());
        assert!(result_for(crate::Category::MmluPro).is_qa());
        assert!(result_for(crate::Category::Aime).is_qa());

        assert!(!result_for(crate::Category::Polyglot).is_qa());
        assert!(!result_for(crate::Category::Aoc2015).is_qa());
        assert!(!result_for(crate::Category::Sweb).is_qa());

        // The default (an absent category, i.e. every pre-category file) is
        // not QA.
        assert!(!result_for(crate::Category::default()).is_qa());
    }

    /// The `qa_*` fields are additive: result files written before them
    /// deserialize with all five as `None`, explicit nulls behave the same,
    /// and a builder that does not set them produces JSON without the keys
    /// (no noise for Exercism/AoC/Sweb/MMLU results).
    #[test]
    fn qa_fields_default_to_none_on_old_and_non_qa_results() {
        // A pre-QA result file: none of the five keys present.
        let json = r#"{"exerciseName": "two-fer", "language": "rust", "success": true, "exitCode": 0, "output": "", "duration": 1.0, "startTime": "", "endTime": ""}"#;
        let result: AgentResult = serde_json::from_str(json).expect("old file must deserialize");
        assert_eq!(result.qa_graded, None);
        assert_eq!(result.qa_shots, None);
        assert_eq!(result.qa_seed, None);
        assert_eq!(result.qa_year, None);
        assert_eq!(result.qa_part, None);

        // An explicit null is the same as absent.
        let json = r#"{"exerciseName": "two-fer", "language": "rust", "success": true, "exitCode": 0, "output": "", "duration": 1.0, "startTime": "", "endTime": "", "qa_graded": null, "qa_shots": null, "qa_seed": null, "qa_year": null, "qa_part": null}"#;
        let result: AgentResult = serde_json::from_str(json).expect("null fields must deserialize");
        assert_eq!(result.qa_graded, None);
        assert_eq!(result.qa_shots, None);
        assert_eq!(result.qa_seed, None);
        assert_eq!(result.qa_year, None);
        assert_eq!(result.qa_part, None);

        // A builder that sets nothing emits none of the keys.
        let built = AgentResult::builder()
            .exercise_name("two-fer".to_string())
            .language("rust".to_string())
            .success(true)
            .build();
        let json = serde_json::to_string(&built).unwrap();
        assert!(!json.contains("qa_graded"));
        assert!(!json.contains("qa_shots"));
        assert!(!json.contains("qa_seed"));
        assert!(!json.contains("qa_year"));
        assert!(!json.contains("qa_part"));
    }

    /// The `qa_*` fields round-trip through the builder and serde with the
    /// values the QA executors stamp on them: grading verdict for every QA
    /// category, shots + seed for MMLU-Pro, year + part for AIME.
    #[test]
    fn qa_fields_round_trip() {
        // MMLU-Pro shape: graded, sampled under a seed, with shot count.
        let mmlupro = AgentResult::builder()
            .category(crate::Category::MmluPro)
            .exercise_name("math-4211".to_string())
            .language("math".to_string())
            .success(true)
            .qa_graded(Some(true))
            .qa_shots(Some(5))
            .qa_seed(Some(987654321))
            .build();
        let json = serde_json::to_string(&mmlupro).unwrap();
        assert!(json.contains("\"qa_graded\":true"));
        assert!(json.contains("\"qa_shots\":5"));
        assert!(json.contains("\"qa_seed\":987654321"));
        let back: AgentResult = serde_json::from_str(&json).unwrap();
        assert_eq!(back.qa_graded, Some(true));
        assert_eq!(back.qa_shots, Some(5));
        assert_eq!(back.qa_seed, Some(987654321));
        assert_eq!(back.qa_year, None);
        assert_eq!(back.qa_part, None);

        // AIME shape: graded, year + part, no sampling fields.
        let aime = AgentResult::builder()
            .category(crate::Category::Aime)
            .exercise_name("2025-i-07".to_string())
            .language("2025".to_string())
            .success(false)
            .qa_graded(Some(false))
            .qa_year(Some(2025))
            .qa_part(Some("I".to_string()))
            .build();
        let json = serde_json::to_string(&aime).unwrap();
        assert!(json.contains("\"qa_graded\":false"));
        assert!(json.contains("\"qa_year\":2025"));
        assert!(json.contains("\"qa_part\":\"I\""));
        let back: AgentResult = serde_json::from_str(&json).unwrap();
        assert_eq!(back.qa_graded, Some(false));
        assert_eq!(back.qa_year, Some(2025));
        assert_eq!(back.qa_part.as_deref(), Some("I"));
        assert_eq!(back.qa_shots, None);
        assert_eq!(back.qa_seed, None);

        // GPQA shape: graded only — the deterministic full pool carries no
        // sampling fields.
        let gpqa = AgentResult::builder()
            .category(crate::Category::Gpqa)
            .exercise_name("organic_chemistry-017".to_string())
            .language("chemistry".to_string())
            .success(true)
            .qa_graded(Some(true))
            .build();
        let json = serde_json::to_string(&gpqa).unwrap();
        let back: AgentResult = serde_json::from_str(&json).unwrap();
        assert_eq!(back.qa_graded, Some(true));
        assert_eq!(back.qa_shots, None);
        assert_eq!(back.qa_seed, None);
        assert_eq!(back.qa_year, None);
        assert_eq!(back.qa_part, None);
        assert!(back.is_qa());
    }

    /// A REAL category-namespaced result file (an AoC day, copied verbatim
    /// from `~/Developer/benchmark-results`) must deserialize after the
    /// `qa_*` fields were added: it carries a non-default `category`, uses
    /// the camelCase aliases, and predates both the `mmlu_*` and `qa_*`
    /// fields — all of them default to `None`/zero. The repo's real-file
    /// rule for schema changes (same pattern as
    /// `historical_real_result_deserializes_without_grading_duration`).
    #[test]
    fn real_category_namespaced_result_deserializes_without_qa_fields() {
        let json = include_str!("fixtures/historical_result_pi_aoc2015_day11.json");
        let result: AgentResult =
            serde_json::from_str(json).expect("real category-namespaced result must deserialize");
        assert_eq!(result.category, crate::Category::Aoc2015);
        assert!(!result.is_qa(), "AoC is not a QA category");
        // Every QA field is absent from the real file.
        assert_eq!(result.qa_graded, None);
        assert_eq!(result.qa_shots, None);
        assert_eq!(result.qa_seed, None);
        assert_eq!(result.qa_year, None);
        assert_eq!(result.qa_part, None);
        // And so are the MMLU fields (the file predates them too).
        assert_eq!(result.mmlu_graded, None);
        assert_eq!(result.mmlu_seed, None);
        assert_eq!(result.mmlu_shots, None);
        // The rest of the real file survives untouched.
        assert_eq!(result.exercise_name, "day11");
        assert_eq!(result.language, "aoc2015");
        assert!(result.success);
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.attempts, 3);
        assert_eq!(result.model, "deepseek-v4-flash-0731");
        assert_eq!(result.container_id, "bench-354fa860f30d");
        // Float seconds -> ms, as before this change.
        assert_eq!(result.duration_ms, 36069);
        assert!(result.start_ms().is_some());
        assert!(result.end_ms().is_some());
        assert_eq!(result.model_time_ms, 43613);
        assert_eq!(result.tool_time_ms, 90);
        assert!(result.trace.is_none());
    }

    /// REAL GPQA result files from the CP2 live validation run (copied
    /// verbatim from `~/Developer/benchmark-results/direct-splash-qwen4-35b/gpqa`):
    /// one successful and one failed question. `output` is empty in both —
    /// the runner records the grading verdict in the `qa_*` fields, never the
    /// prompt or the raw model reply. The QA fields carry exactly what the
    /// executor stamped: `qa_graded = Some(true)` and `qa_shots = Some(0)`;
    /// `qa_seed`, `qa_year`, and `qa_part` are absent from the files (GPQA
    /// samples nothing and has no year/part) and must stay `None`. The repo's
    /// real-file rule for schema changes (same pattern as
    /// `real_category_namespaced_result_deserializes_without_qa_fields`).
    #[test]
    fn real_gpqa_results_deserialize_with_qa_fields() {
        // Success case: result_direct_Biology_genetics-001.json.
        let json = include_str!("fixtures/qa_result_gpqa_biology_genetics-001.json");
        let result: AgentResult =
            serde_json::from_str(json).expect("real GPQA result must deserialize");
        assert_eq!(result.category, crate::Category::Gpqa);
        assert!(result.is_qa());
        assert_eq!(result.exercise_name, "genetics-001");
        assert_eq!(
            result.language, "Biology",
            "GPQA language carries the domain"
        );
        assert!(result.success);
        assert_eq!(result.exit_code, 0);
        assert_eq!(
            result.output, "",
            "output must be verdict-only, never prompt or raw reply"
        );
        assert_eq!(result.qa_graded, Some(true));
        assert_eq!(result.qa_shots, Some(0));
        assert_eq!(result.qa_seed, None, "GPQA records no sampling seed");
        assert_eq!(result.qa_year, None);
        assert_eq!(result.qa_part, None);

        // Failure case: result_direct_Biology_genetics-002.json — a graded
        // wrong answer still carries a verdict.
        let json = include_str!("fixtures/qa_result_gpqa_biology_genetics-002.json");
        let failed: AgentResult =
            serde_json::from_str(json).expect("real GPQA failure result must deserialize");
        assert_eq!(failed.category, crate::Category::Gpqa);
        assert!(!failed.success);
        assert_eq!(failed.exit_code, 1);
        assert_eq!(failed.attempts, 2);
        assert_eq!(failed.output, "");
        assert_eq!(
            failed.qa_graded,
            Some(true),
            "graded wrong still carries a verdict"
        );
        assert_eq!(failed.qa_shots, Some(0));
        assert_eq!(failed.qa_seed, None);
        assert_eq!(failed.qa_year, None);
        assert_eq!(failed.qa_part, None);

        // Both files' QA fields survive a serialize → deserialize round trip.
        for original in [&result, &failed] {
            let wire = serde_json::to_string(original).unwrap();
            let back: AgentResult = serde_json::from_str(&wire).unwrap();
            assert_eq!(back.qa_graded, original.qa_graded);
            assert_eq!(back.qa_shots, original.qa_shots);
            assert_eq!(back.qa_seed, original.qa_seed);
            assert_eq!(back.qa_year, original.qa_year);
            assert_eq!(back.qa_part, original.qa_part);
        }
    }

    /// REAL MMLU-Pro result file from the CP3 live validation run (copied
    /// verbatim from
    /// `~/Developer/benchmark-results/direct-desktop-splash-qwen4-35b/mmlupro`).
    /// `output` is empty — verdict-only, never prompt or raw reply. The QA
    /// fields carry what the executor stamped: `qa_graded = Some(true)` and
    /// `qa_shots = Some(5)` (five-shot CoT). No seed was recorded for this
    /// run, and year/part do not apply to MMLU-Pro, so `qa_seed`, `qa_year`,
    /// and `qa_part` are absent from the file and must stay `None`.
    #[test]
    fn real_mmlupro_result_deserializes_with_qa_fields() {
        let json = include_str!("fixtures/qa_result_mmlupro_biology_3017.json");
        let result: AgentResult =
            serde_json::from_str(json).expect("real MMLU-Pro result must deserialize");
        assert_eq!(result.category, crate::Category::MmluPro);
        assert!(result.is_qa());
        assert_eq!(result.exercise_name, "3017");
        assert_eq!(
            result.language, "biology",
            "MMLU-Pro language carries the subject"
        );
        assert!(result.success);
        assert_eq!(result.exit_code, 0);
        assert_eq!(
            result.output, "",
            "output must be verdict-only, never prompt or raw reply"
        );
        assert_eq!(result.qa_graded, Some(true));
        assert_eq!(
            result.qa_shots,
            Some(5),
            "the run carried five-shot CoT exemplars"
        );
        assert_eq!(result.qa_seed, None, "this run recorded no sampling seed");
        assert_eq!(result.qa_year, None);
        assert_eq!(result.qa_part, None);

        // The QA fields survive a serialize → deserialize round trip.
        let wire = serde_json::to_string(&result).unwrap();
        let back: AgentResult = serde_json::from_str(&wire).unwrap();
        assert_eq!(back.qa_graded, Some(true));
        assert_eq!(back.qa_shots, Some(5));
        assert_eq!(back.qa_seed, None);
        assert_eq!(back.qa_year, None);
        assert_eq!(back.qa_part, None);
    }

    /// REAL AIME result files from the CP4 live validation run (copied
    /// verbatim from
    /// `~/Developer/benchmark-results/direct-desktop-splash-qwen4-35b/aime`):
    /// one AIME I and one AIME II problem. `output` holds only the short
    /// grading verdict (the accepted answer — never the prompt or the raw
    /// model reply). AIME is the only category that populates `qa_year` and
    /// `qa_part`; `language` carries the year string.
    #[test]
    fn real_aime_results_deserialize_with_qa_fields() {
        // AIME I: result_direct_2023_2023-i01.json.
        let json = include_str!("fixtures/qa_result_aime_2023_i01.json");
        let first: AgentResult =
            serde_json::from_str(json).expect("real AIME result must deserialize");
        assert_eq!(first.category, crate::Category::Aime);
        assert!(first.is_qa());
        assert_eq!(first.exercise_name, "2023-i01");
        assert_eq!(first.language, "2023", "AIME language carries the year");
        assert!(first.success);
        assert_eq!(first.exit_code, 0);
        assert_eq!(
            first.output, "2023-i01: correct (191)",
            "output is the short verdict string only"
        );
        assert_eq!(first.qa_graded, Some(true));
        assert_eq!(first.qa_shots, Some(0));
        assert_eq!(first.qa_seed, None, "AIME records no sampling seed");
        assert_eq!(first.qa_year, Some(2023));
        assert_eq!(first.qa_part.as_deref(), Some("AIME I"));

        // AIME II: result_direct_2023_2023-ii01.json.
        let json = include_str!("fixtures/qa_result_aime_2023_ii01.json");
        let second: AgentResult =
            serde_json::from_str(json).expect("real AIME II result must deserialize");
        assert_eq!(second.category, crate::Category::Aime);
        assert_eq!(second.exercise_name, "2023-ii01");
        assert_eq!(second.language, "2023");
        assert!(second.success);
        assert_eq!(second.output, "2023-ii01: correct (220)");
        assert_eq!(second.qa_graded, Some(true));
        assert_eq!(second.qa_shots, Some(0));
        assert_eq!(second.qa_seed, None);
        assert_eq!(second.qa_year, Some(2023));
        assert_eq!(second.qa_part.as_deref(), Some("AIME II"));

        // Both files' QA fields survive a serialize → deserialize round trip.
        for original in [&first, &second] {
            let wire = serde_json::to_string(original).unwrap();
            let back: AgentResult = serde_json::from_str(&wire).unwrap();
            assert_eq!(back.qa_graded, original.qa_graded);
            assert_eq!(back.qa_shots, original.qa_shots);
            assert_eq!(back.qa_seed, original.qa_seed);
            assert_eq!(back.qa_year, original.qa_year);
            assert_eq!(back.qa_part, original.qa_part);
        }
    }

    /// Issue #44: the `thinking_level` field is additive — a builder that
    /// sets it round-trips the level through serde; a builder that leaves it
    /// unset produces JSON without the key (no noise for results that never
    /// carried a level).
    #[test]
    fn thinking_level_round_trips() {
        let with_it = AgentResult::builder()
            .category(crate::Category::Gpqa)
            .exercise_name("genetics-001".to_string())
            .language("Biology".to_string())
            .success(true)
            .thinking_level(Some("high".to_string()))
            .build();
        let json = serde_json::to_string(&with_it).unwrap();
        assert!(json.contains("\"thinking_level\":\"high\""));
        let back: AgentResult = serde_json::from_str(&json).unwrap();
        assert_eq!(back.thinking_level.as_deref(), Some("high"));

        // Unset: the key is skipped entirely, and an explicit null (or an
        // absent key, as in every old file) deserializes to None.
        let without = AgentResult::builder()
            .category(crate::Category::Gpqa)
            .exercise_name("genetics-002".to_string())
            .language("Biology".to_string())
            .success(true)
            .build();
        let json = serde_json::to_string(&without).unwrap();
        assert!(!json.contains("thinking_level"));

        // An explicit null deserializes to None, like an absent key.
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        value["thinking_level"] = serde_json::Value::Null;
        let null_json = serde_json::to_string(&value).unwrap();
        let back: AgentResult = serde_json::from_str(&null_json).unwrap();
        assert_eq!(back.thinking_level, None);
    }

    /// REAL GPQA result files written before `thinking_level` existed
    /// (copied verbatim from
    /// `~/Developer/benchmark-results/direct-splash-qwen4-35b/gpqa`): the
    /// additive field defaults to `None` and the rest of the real file
    /// survives untouched. The repo's real-file rule for schema changes
    /// (same pattern as `real_gpqa_results_deserialize_with_qa_fields`).
    #[test]
    fn real_pre_thinking_level_gpqa_results_deserialize_without_thinking_level() {
        for fixture in [
            include_str!("fixtures/qa_result_gpqa_biology_genetics-001.json"),
            include_str!("fixtures/qa_result_gpqa_biology_genetics-002.json"),
        ] {
            let result: AgentResult =
                serde_json::from_str(fixture).expect("real pre-field GPQA result must deserialize");
            assert_eq!(
                result.thinking_level, None,
                "files written before the field existed must default to None"
            );
            // The rest of the real file survives: a graded GPQA verdict with
            // the QA plumbing the executor stamped.
            assert_eq!(result.category, crate::Category::Gpqa);
            assert_eq!(result.qa_graded, Some(true));
            assert_eq!(result.qa_shots, Some(0));
            assert!(result.start_ms().is_some());
        }
    }
}
