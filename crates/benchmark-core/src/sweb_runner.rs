//! SWE-bench Lite runner.
//!
//! A SWE-bench run differs from an Exercism run in one structural way: each instance has its own
//! task image (the repo checked out at the bug's commit), and the repo lives at `/testbed` inside
//! that image rather than in the mounted host workspace. The host work directory is still mounted
//! at `/workspace`, but only as scratch for the instance's runtime assets — the prompt, `eval.sh`,
//! `tests.json` and `gold.patch`.
//!
//! The flow mirrors Exercism's: the runner materialises the assets, asks the agent to solve in
//! the sandbox, and the agent runs `eval.sh` in that same sandbox and grades its output against
//! `tests.json`. `eval.sh` applies `test.patch` itself, so the harness never pre-applies it; only
//! the reference baseline applies `gold.patch` first.

use crate::sandbox::{Sandbox, SandboxCommand};
use crate::sweb_grade::{grade_instance, GradeError, GradeVerdict, SwebTests};
use benchmark_types::agent::{Agent, AgentError, AgentResult};
use benchmark_types::cancellation::CancellationToken;
use benchmark_types::config::SwebConfig;
use benchmark_types::sweb_source::SwebSource;
use benchmark_types::Category;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::{debug, error, info};

/// The problem statement (the prompt handed to the agent).
pub const PROBLEM_STATEMENT: &str = "problem_statement.md";
/// The official evaluation script shipped by the instance.
pub const EVAL_SCRIPT: &str = "eval.sh";
/// The F2P/P2P test ids for grading.
pub const TESTS_JSON: &str = "tests.json";
/// The reference patch (applied only by the reference baseline).
pub const GOLD_PATCH: &str = "gold.patch";

/// Host work dir mounted at this path inside the sandbox.
pub const CONTAINER_ASSET_DIR: &str = "/workspace";
/// The repository inside the task image; the agent edits this directory.
pub const CONTAINER_WORK_DIR: &str = "/testbed";
/// Language label for result files (SWE-bench Lite is all Python repos).
pub const SWEB_LANGUAGE: &str = "python";

/// Materialize an instance's runtime assets into `dest` (mounted at `/workspace`).
///
/// The assets are the four files the harness and the agent need: the problem statement, the
/// evaluation script, the grading test ids, and the reference patch.
pub fn materialize_instance(
    source: &dyn SwebSource,
    instance_id: &str,
    dest: &Path,
) -> Result<(), AgentError> {
    fs::create_dir_all(dest)?;
    for asset in [PROBLEM_STATEMENT, EVAL_SCRIPT, TESTS_JSON, GOLD_PATCH] {
        let bytes = source.read(instance_id, asset).ok_or_else(|| {
            format!("SWE-bench instance {instance_id} is missing the bundled asset {asset}")
        })?;
        fs::write(dest.join(asset), bytes)?;
    }
    debug!(
        "Materialized SWE-bench instance {instance_id} into {}",
        dest.display()
    );
    Ok(())
}

/// The repository name of an instance id (`<owner>__<repo>-<number>` → `<repo>`).
pub fn repo_name(instance_id: &str) -> &str {
    let after_owner = instance_id.split("__").nth(1).unwrap_or(instance_id);
    after_owner
        .rsplit_once('-')
        .map(|(repo, _)| repo)
        .unwrap_or(after_owner)
}

/// Build the prompt handed to the agent for one instance.
///
/// The repo is at `/testbed` (in the task image); `/workspace/problem_statement.md` is the
/// mounted statement. The rules match the validated smoke-test workflow: work only in /testbed,
/// use the `testbed` conda env, never touch tests (the harness applies its own test patch).
pub fn build_prompt(work_dir: &Path, instance_id: &str) -> Result<String, AgentError> {
    let statement = fs::read_to_string(work_dir.join(PROBLEM_STATEMENT))?;
    let repo = repo_name(instance_id);
    Ok(format!(
        "You are fixing a bug in the {repo} repository located at /testbed.\n\n{statement}\n\n===\n\nRules:\n- Work only within /testbed. The conda environment named \"testbed\" has the project's dependencies installed; run `source /opt/miniconda3/bin/activate testbed` to get a python that has them.\n- Read the relevant source code before editing. Make the minimal change that fixes the bug.\n- Do NOT modify, add, or delete any test files; the grading harness applies its own test patch separately.\n- You may run targeted commands to check your understanding, but do not run the full test suite.\n- Stop as soon as you believe the bug is fixed.\n"
    ))
}

/// Command that applies the reference patch to the repo (`/testbed`).
pub fn gold_patch_command() -> [&'static str; 3] {
    [
        "bash",
        "-c",
        "cd /testbed && git apply /workspace/gold.patch",
    ]
}

/// Command that runs the official evaluation script.
pub fn eval_command() -> [&'static str; 2] {
    ["bash", "/workspace/eval.sh"]
}

/// Parse `tests.json` for an instance.
pub fn parse_tests(tests_json: &[u8]) -> Result<SwebTests, GradeError> {
    serde_json::from_slice::<SwebTests>(tests_json)
        .map_err(|e| GradeError::BadTestsJson(e.to_string()))
}

/// Grade the output of `eval.sh` against the instance's `tests.json`.
pub fn grade_eval_output(
    instance_id: &str,
    tests_json: &[u8],
    log: &str,
) -> Result<GradeVerdict, GradeError> {
    let tests = parse_tests(tests_json)?;
    grade_instance(instance_id, &tests, log)
}

/// One-line verdict summary stored in `AgentResult.output` (never the raw multi-MB eval log).
pub fn verdict_summary(verdict: &GradeVerdict) -> String {
    let mut s = format!(
        "{} (F2P {}/{}",
        verdict.verdict, verdict.f2p_ok, verdict.f2p_total
    );
    if !verdict.p2p_bad.is_empty() || verdict.p2p_total > 0 {
        s.push_str(&format!(", P2P {}/{}", verdict.p2p_ok, verdict.p2p_total));
    }
    s.push(')');
    if let Some(note) = &verdict.note {
        s.push_str(" — ");
        s.push_str(note);
    }
    s
}

/// Instances included in the suite but **not graded**: their image's oracle is known-broken
/// (`pyvista__pyvista-4315`'s VTK build lacks `vtkCompositePolyDataMapper2`), so grading them
/// would report an agent failure the agent cannot avoid. Results for these are recorded as
/// "not graded" and excluded from scoring rather than counted as failures.
pub const NOT_GRADED_INSTANCES: &[&str] = &["pyvista__pyvista-4315"];

/// Whether an instance is included but not graded (known-broken oracle).
pub fn is_not_graded(instance_id: &str) -> bool {
    NOT_GRADED_INSTANCES.contains(&instance_id)
}

/// Outcome of running `eval.sh` and grading it, shared by the agent adapters.
pub struct EvalOutcome {
    /// The official evaluation exit code.
    pub exit_code: i32,
    /// `Some` when grading succeeded.
    pub verdict: Option<GradeVerdict>,
    /// `Some` when grading failed (missing tests.json, empty log, …).
    pub grade_error: Option<String>,
    /// Container id reported by the sandbox.
    pub container_id: Option<String>,
    /// Raw eval output (kept only for diagnostics; not persisted).
    pub raw_output: String,
    /// True when the instance is included but not graded (known-broken oracle).
    pub not_graded: bool,
}

impl EvalOutcome {
    /// The run counts as solved only when grading succeeded and the verdict is RESOLVED.
    pub fn success(&self) -> bool {
        !self.not_graded
            && self
                .verdict
                .as_ref()
                .map(|v| v.verdict == "RESOLVED")
                .unwrap_or(false)
    }

    /// Human-readable failure reason for `AgentResult.error_message`.
    pub fn error_message(&self) -> Option<String> {
        if self.not_graded {
            return Some(
                "not graded: known-broken oracle (included in the suite, excluded from scoring)"
                    .to_string(),
            );
        }
        if let Some(err) = &self.grade_error {
            return Some(format!("SWE-bench grading failed: {err}"));
        }
        let verdict = self.verdict.as_ref()?;
        if verdict.verdict == "RESOLVED" {
            return None;
        }
        let mut parts = Vec::new();
        if !verdict.f2p_fail.is_empty() {
            parts.push(format!("F2P failed: {}", verdict.f2p_fail.join(", ")));
        }
        if !verdict.p2p_bad.is_empty() {
            parts.push(format!("P2P regressed: {}", verdict.p2p_bad.join(", ")));
        }
        if parts.is_empty() {
            parts.push("not resolved".to_string());
        }
        Some(format!("UNRESOLVED — {}", parts.join("; ")))
    }

    /// Compact output stored on the result.
    pub fn output(&self) -> String {
        if self.not_graded {
            return "not graded (known-broken oracle, excluded from scoring)".to_string();
        }
        match &self.verdict {
            Some(v) => verdict_summary(v),
            None => match &self.grade_error {
                Some(e) => format!("grading failed: {e}"),
                None => String::new(),
            },
        }
    }
}

/// Run `eval.sh` in `sandbox` and grade its output against the instance's `tests.json`.
///
/// `tests_json` is the bytes read from the materialized work dir; the caller reads it so this
/// helper never needs the source trait.
pub async fn run_eval_and_grade(
    sandbox: &Arc<dyn Sandbox>,
    instance_id: &str,
    work_dir: &Path,
    tests_json: &[u8],
    eval_timeout_secs: u64,
    cancellation: Option<CancellationToken>,
) -> Result<EvalOutcome, AgentError> {
    // Included but not graded (known-broken oracle): don't run eval or grade — there is no
    // meaningful verdict to record.
    if is_not_graded(instance_id) {
        debug!("SWE-bench instance {instance_id} is not graded (known-broken oracle)");
        return Ok(EvalOutcome {
            exit_code: 0,
            verdict: None,
            grade_error: None,
            container_id: None,
            raw_output: String::new(),
            not_graded: true,
        });
    }

    let host_dir = work_dir.to_string_lossy().to_string();
    let command = eval_command();
    let result = sandbox
        .run(SandboxCommand {
            container_image: None,
            work_dir: Some(CONTAINER_WORK_DIR),
            command: &command,
            prompt: None,
            timeout_seconds: Some(eval_timeout_secs),
            memory_limit: None,
            volume_host_dir: Some(&host_dir),
            enable_pi_volume: false,
            cancellation,
        })
        .await?;

    let log = result.output.clone();
    let (verdict, grade_error) = match grade_eval_output(instance_id, tests_json, &log) {
        Ok(v) => (Some(v), None),
        Err(e) => (None, Some(e.to_string())),
    };

    Ok(EvalOutcome {
        exit_code: result.exit_code,
        verdict,
        grade_error,
        container_id: Some(result.container_id.clone()).filter(|s| !s.is_empty()),
        raw_output: log,
        not_graded: false,
    })
}

/// A runner for SWE-bench Lite instances.
#[derive(Clone)]
pub struct SwebRunner {
    /// Base results directory.
    pub results_dir: PathBuf,
    /// Task-image naming and eval timeout.
    pub sweb: SwebConfig,
    /// Pre-exercise model-load gate, when the caller has an endpoint to ask.
    model_gate: Option<crate::model_load::ModelLoadGate>,
}

impl SwebRunner {
    /// Create a runner over a results directory and SWE config.
    pub fn new(results_dir: impl Into<PathBuf>, sweb: SwebConfig) -> Self {
        Self {
            results_dir: results_dir.into(),
            sweb,
            model_gate: None,
        }
    }

    /// Load the model under test before each instance, waiting for a swap if needed.
    pub fn with_model_gate(mut self, gate: crate::model_load::ModelLoadGate) -> Self {
        self.model_gate = Some(gate);
        self
    }

    /// Registry-qualified (when configured) image name for one instance.
    pub fn image_for(&self, instance_id: &str) -> String {
        self.sweb.image_for(instance_id)
    }

    /// Create a temporary work directory for one instance under `.benchmark-temp/`.
    pub fn create_temp_work_dir(instance_id: &str) -> Result<PathBuf, std::io::Error> {
        let base_dir = std::env::current_dir()?;
        let base_temp_dir = base_dir.join(".benchmark-temp");
        fs::create_dir_all(&base_temp_dir)?;
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let dir = base_temp_dir
            .join(format!("sweb-{instance_id}"))
            .join(ts.to_string());
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    /// Run one instance with the given agent and return its result (the caller persists it).
    pub async fn run_instance(
        &self,
        agent: Arc<dyn Agent + Send + Sync>,
        instance_id: &str,
        source: &dyn SwebSource,
        model: &str,
        thinking_level: Option<&str>,
    ) -> Result<AgentResult, AgentError> {
        info!(
            "Running SWE-bench Lite instance {instance_id} (agent={}, model={model})",
            agent.get_name()
        );

        if let Some(gate) = &self.model_gate {
            gate.ensure_ready(model).await;
        }

        let work_dir = Self::create_temp_work_dir(instance_id)?;
        materialize_instance(source, instance_id, &work_dir)?;
        let image = self.image_for(instance_id);

        let result = agent
            .run_sweb(
                instance_id,
                &work_dir,
                &image,
                model,
                thinking_level,
                &self.results_dir,
                self.sweb.eval_timeout_secs,
            )
            .await;

        let _ = fs::remove_dir_all(&work_dir);

        let mut final_result = result?;
        final_result.category = Category::Sweb;
        if final_result.exercise_name.is_empty() {
            final_result.exercise_name = instance_id.to_string();
        }
        if final_result.language.is_empty() {
            final_result.language = SWEB_LANGUAGE.to_string();
        }
        if !final_result.success {
            error!(
                "SWE-bench instance {instance_id} not resolved: {:?}",
                final_result.error_message
            );
        }
        Ok(final_result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_name_parses_owner_repo_number() {
        assert_eq!(repo_name("psf__requests-3362"), "requests");
        assert_eq!(repo_name("django__django-11099"), "django");
        assert_eq!(repo_name("pyvista__pyvista-4315"), "pyvista");
    }

    #[test]
    fn prompt_names_the_repo_and_workspace_rules() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(PROBLEM_STATEMENT), "Fix the bug.").unwrap();
        let prompt = build_prompt(dir.path(), "psf__requests-3362").unwrap();
        assert!(prompt.contains("requests repository located at /testbed"));
        assert!(prompt.contains("Fix the bug."));
        assert!(prompt.contains("Do NOT modify, add, or delete any test files"));
    }

    #[test]
    fn eval_and_gold_commands_target_the_repo_and_workspace() {
        assert_eq!(eval_command(), ["bash", "/workspace/eval.sh"]);
        let gold = gold_patch_command();
        assert_eq!(gold[0], "bash");
        assert!(gold[2].contains("cd /testbed"));
        assert!(gold[2].contains("git apply /workspace/gold.patch"));
    }

    #[test]
    fn summary_reports_counts_and_note() {
        let verdict = GradeVerdict {
            iid: "x__x-1".into(),
            runner: crate::sweb_grade::Runner::Pytest,
            verdict: "RESOLVED".into(),
            note: Some("stale F2P".into()),
            f2p_total: 2,
            f2p_ok: 2,
            f2p_fail: vec![],
            p2p_total: 3,
            p2p_ok: 3,
            p2p_skip: 0,
            p2p_bad: vec![],
            p2p_missing: vec![],
        };
        let s = verdict_summary(&verdict);
        assert_eq!(s, "RESOLVED (F2P 2/2, P2P 3/3) — stale F2P");
    }

    #[test]
    fn pyvista_is_included_but_not_graded() {
        assert!(is_not_graded("pyvista__pyvista-4315"));
        assert!(!is_not_graded("psf__requests-3362"));

        let outcome = EvalOutcome {
            exit_code: 0,
            verdict: None,
            grade_error: None,
            container_id: None,
            raw_output: String::new(),
            not_graded: true,
        };
        assert!(!outcome.success());
        assert!(outcome.output().contains("not graded"));
        assert!(outcome.error_message().unwrap().contains("not graded"));
    }

    #[test]
    fn unresolved_outcome_names_failures() {
        let outcome = EvalOutcome {
            exit_code: 1,
            verdict: Some(GradeVerdict {
                iid: "x__x-1".into(),
                runner: crate::sweb_grade::Runner::Pytest,
                verdict: "UNRESOLVED".into(),
                note: None,
                f2p_total: 2,
                f2p_ok: 0,
                f2p_fail: vec!["tests/a.py::test_one".into()],
                p2p_total: 1,
                p2p_ok: 0,
                p2p_skip: 0,
                p2p_bad: vec!["tests/a.py::test_p".into()],
                p2p_missing: vec![],
            }),
            grade_error: None,
            container_id: None,
            raw_output: String::new(),
            not_graded: false,
        };
        assert!(!outcome.success());
        let err = outcome.error_message().unwrap();
        assert!(err.contains("F2P failed: tests/a.py::test_one"));
        assert!(err.contains("P2P regressed: tests/a.py::test_p"));
        assert!(outcome.output().starts_with("UNRESOLVED"));
    }
}
