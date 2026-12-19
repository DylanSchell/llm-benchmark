//! Test doubles shared across the adapter unit tests (phased API, golden
//! parity). Compiled only under `cfg(test)`; never ships.
//!
//! [`ScriptedSandbox`] answers sandbox commands from a script (first matching
//! needle wins), records every command it saw, and observes the cancellation
//! token — so tests can prove phase B is cancellable without Docker. The
//! fake sources back `materialize_instance` / `materialize_exercise` with
//! in-memory bytes.

use crate::docker::ProcessResult;
use crate::sandbox::{Sandbox, SandboxCommand, SandboxFactory};
use benchmark_types::agent::AgentError;
use benchmark_types::exercise::Exercise;
use benchmark_types::sweb_source::SwebSource;
use benchmark_types::ExerciseSource;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// One scripted response: when the joined command contains `needle`, a run
/// returns `result` instead of executing anything. An optional delay makes the
/// run observably slow (tests use it to prove verification time is excluded
/// from `duration_ms`).
struct ScriptRule {
    needle: &'static str,
    result: ProcessResult,
    delay: std::time::Duration,
}

/// A sandbox that answers from a script instead of Docker.
pub struct ScriptedSandbox {
    rules: Vec<ScriptRule>,
    env: HashMap<String, String>,
    commands: Mutex<Vec<String>>,
    /// Set when a run was handed a cancellation token at all.
    saw_token: AtomicBool,
    /// Set when a run was handed a token that had already fired — the
    /// watchdog-kill observation: the command then reports "did not complete".
    saw_cancelled_token: AtomicBool,
}

impl ScriptedSandbox {
    /// A sandbox whose runs are answered by the first rule whose needle is
    /// contained in the joined command. Unmatched commands succeed silently.
    pub fn new(rules: Vec<(&'static str, ProcessResult)>) -> Self {
        Self {
            rules: rules
                .into_iter()
                .map(|(needle, result)| ScriptRule {
                    needle,
                    result,
                    delay: std::time::Duration::ZERO,
                })
                .collect(),
            env: HashMap::new(),
            commands: Mutex::new(Vec::new()),
            saw_token: AtomicBool::new(false),
            saw_cancelled_token: AtomicBool::new(false),
        }
    }

    /// Delay every run matching `needle` — makes a phase observably slow so
    /// tests can prove the phase boundary (e.g. `duration_ms` excludes the
    /// scripted phase-B delay).
    pub fn with_rule_delay(mut self, needle: &'static str, delay: std::time::Duration) -> Self {
        if let Some(rule) = self.rules.iter_mut().find(|r| r.needle == needle) {
            rule.delay = delay;
        }
        self
    }

    /// Joined forms of every command this sandbox was asked to run, in order.
    pub fn commands(&self) -> Vec<String> {
        benchmark_types::util::recover_poisoned(self.commands.lock()).clone()
    }

    /// True if any run was handed a cancellation token.
    pub fn saw_token(&self) -> bool {
        self.saw_token.load(Ordering::SeqCst)
    }

    /// True if any run was handed a token that had already fired.
    pub fn saw_cancelled_token(&self) -> bool {
        self.saw_cancelled_token.load(Ordering::SeqCst)
    }
}

/// The result the scripted sandbox reports for a command whose token had
/// already fired: mirrors the watchdog kill — the process did not complete.
fn killed_result() -> ProcessResult {
    ProcessResult {
        exit_code: 137,
        output: String::new(),
        completed: false,
        container_id: String::new(),
    }
}

/// A successful command result from the scripted sandbox.
pub fn ok_result(output: &str) -> ProcessResult {
    ProcessResult {
        exit_code: 0,
        output: output.to_string(),
        completed: true,
        container_id: "scripted-container".to_string(),
    }
}

#[async_trait::async_trait]
impl Sandbox for ScriptedSandbox {
    async fn run_with_env(
        &self,
        command: SandboxCommand<'_>,
        _callback: Option<crate::sandbox::OutputCallback>,
        _extra_env: Option<&HashMap<String, String>>,
    ) -> Result<ProcessResult, anyhow::Error> {
        let joined = command.command.join(" ");
        benchmark_types::util::recover_poisoned(self.commands.lock()).push(joined.clone());

        if let Some(token) = command.cancellation.as_ref() {
            self.saw_token.store(true, Ordering::SeqCst);
            if token.is_cancelled() {
                self.saw_cancelled_token.store(true, Ordering::SeqCst);
                return Ok(killed_result());
            }
        }

        for rule in &self.rules {
            if joined.contains(rule.needle) {
                if !rule.delay.is_zero() {
                    tokio::time::sleep(rule.delay).await;
                    // Re-check after the delay: a cancellation landing mid-run
                    // kills it, exactly like the real watchdog.
                    if let Some(token) = command.cancellation.as_ref() {
                        if token.is_cancelled() {
                            self.saw_cancelled_token.store(true, Ordering::SeqCst);
                            return Ok(killed_result());
                        }
                    }
                }
                return Ok(rule.result.clone());
            }
        }
        Ok(ok_result(""))
    }

    fn environment(&self) -> &HashMap<String, String> {
        &self.env
    }
}

/// Hands out one shared [`ScriptedSandbox`] for every `create`/`create_with_image`.
pub struct ScriptedSandboxFactory {
    sandbox: Arc<ScriptedSandbox>,
    env: HashMap<String, String>,
}

impl ScriptedSandboxFactory {
    pub fn new(sandbox: Arc<ScriptedSandbox>) -> Self {
        Self {
            sandbox,
            env: HashMap::new(),
        }
    }
}

#[async_trait::async_trait]
impl SandboxFactory for ScriptedSandboxFactory {
    async fn create(&self) -> Result<Arc<dyn Sandbox>, AgentError> {
        Ok(self.sandbox.clone())
    }

    async fn create_with_image(
        &self,
        _image: Option<&str>,
    ) -> Result<Arc<dyn Sandbox>, AgentError> {
        Ok(self.sandbox.clone())
    }

    fn environment(&self) -> &HashMap<String, String> {
        &self.env
    }
}

// =============================================================================
// SWE-bench fixtures
// =============================================================================

/// pytest-shaped `tests.json`: one F2P + one P2P id.
pub fn sweb_tests_json() -> Vec<u8> {
    br#"{"FAIL_TO_PASS": ["tests/test_a.py::test_f2p"], "PASS_TO_PASS": ["tests/test_a.py::test_p2p"]}"#
        .to_vec()
}

/// An eval log that grades RESOLVED: both ids PASSED plus the end sentinel.
pub fn sweb_resolved_eval_log() -> String {
    "PASSED tests/test_a.py::test_f2p\nPASSED tests/test_a.py::test_p2p\n>>>>> End Test Output\n"
        .to_string()
}

/// An in-memory [`SwebSource`] holding the four runtime assets for one instance.
#[derive(Default)]
pub struct FakeSwebSource {
    pub files: HashMap<String, Vec<u8>>,
}

impl FakeSwebSource {
    /// `materialize_instance` requires all four assets; this provides them.
    pub fn with_instance(instance: &str, tests_json: Vec<u8>) -> Self {
        let mut files = HashMap::new();
        files.insert(
            format!("{instance}/problem_statement.md"),
            b"Fix the bug.".to_vec(),
        );
        files.insert(
            format!("{instance}/eval.sh"),
            b"#!/bin/bash\necho scripted eval\n".to_vec(),
        );
        files.insert(format!("{instance}/tests.json"), tests_json);
        files.insert(
            format!("{instance}/gold.patch"),
            b"--- a/x\n+++ b/x\n".to_vec(),
        );
        Self { files }
    }
}

impl SwebSource for FakeSwebSource {
    fn instance_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .files
            .keys()
            .filter_map(|key| key.split('/').next().map(str::to_string))
            .collect();
        ids.sort();
        ids.dedup();
        ids
    }

    fn list_files(&self, instance: &str) -> Vec<String> {
        let prefix = format!("{instance}/");
        let mut files: Vec<String> = self
            .files
            .keys()
            .filter_map(|key| key.strip_prefix(&prefix).map(str::to_string))
            .collect();
        files.sort();
        files
    }

    fn read(&self, instance: &str, relative: &str) -> Option<Vec<u8>> {
        self.files.get(&format!("{instance}/{relative}")).cloned()
    }
}

// =============================================================================
// Polyglot (Exercism) fixtures
// =============================================================================

/// An in-memory [`ExerciseSource`]; keys are `<language>/<exercise>/<relative>`.
#[derive(Default)]
pub struct FakeExerciseSource {
    pub files: HashMap<String, Vec<u8>>,
}

impl FakeExerciseSource {
    pub fn new(files: Vec<(&str, &str, &str, Vec<u8>)>) -> Self {
        Self {
            files: files
                .into_iter()
                .map(|(language, exercise, relative, bytes)| {
                    (format!("{language}/{exercise}/{relative}"), bytes)
                })
                .collect(),
        }
    }
}

impl ExerciseSource for FakeExerciseSource {
    fn languages(&self) -> Vec<String> {
        let mut langs: Vec<String> = self
            .files
            .keys()
            .filter_map(|key| key.split('/').next().map(str::to_string))
            .collect();
        langs.sort();
        langs.dedup();
        langs
    }

    fn exercise_names(&self, language: &str) -> Vec<String> {
        let prefix = format!("{language}/");
        let mut names: Vec<String> = self
            .files
            .keys()
            .filter_map(|key| {
                key.strip_prefix(&prefix)
                    .and_then(|rest| rest.split('/').next())
                    .map(str::to_string)
            })
            .collect();
        names.sort();
        names.dedup();
        names
    }

    fn list_files(&self, language: &str, exercise: &str) -> Vec<String> {
        let prefix = format!("{language}/{exercise}/");
        let mut files: Vec<String> = self
            .files
            .keys()
            .filter_map(|key| key.strip_prefix(&prefix).map(str::to_string))
            .collect();
        files.sort();
        files
    }

    fn read(&self, language: &str, exercise: &str, relative: &str) -> Option<Vec<u8>> {
        self.files
            .get(&format!("{language}/{exercise}/{relative}"))
            .cloned()
    }
}

/// A minimal [`Exercise`] for tests.
pub fn test_exercise(
    language: &str,
    name: &str,
    example_files: &[&str],
    solution_files: &[&str],
    test_files: &[&str],
) -> Exercise {
    Exercise {
        name: name.to_string(),
        language: language.to_string(),
        source_file: None,
        test_file: None,
        reference_dir: None,
        metadata: None,
        example_files: example_files.iter().map(|s| s.to_string()).collect(),
        solution_files: solution_files.iter().map(|s| s.to_string()).collect(),
        test_files: test_files.iter().map(|s| s.to_string()).collect(),
    }
}
