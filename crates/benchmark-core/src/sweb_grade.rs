//! Grade a SWE-bench Lite eval log against the instance's `tests.json`.
//!
//! This is a faithful Rust port of `swe-bench-images/grade.py`, the reference parser used by
//! the golden validation campaign. It reads the log produced by the official `eval.sh`
//! and decides whether every `FAIL_TO_PASS` test passed and no `PASS_TO_PASS` test
//! regressed.
//!
//! Runner shapes handled (detected from the `tests.json` id format, not the instance name):
//! * **sympy** `bin/test`: `<name> ok` / `F` / `E` / `s` (optional trailing `[OK]`/`[FAIL]`)
//! * **pytest**: `PASSED <nodeid>` / `FAILED <nodeid> - <message>` / `<nodeid> PASSED`
//!   (truncated parametrize ids resolve by prefix; worst status across variants wins)
//! * **django** `runtests.py` (`unittest -v2`): `test_x (mod.Cls) ... ok|FAIL|ERROR|skipped`
//!   plus docstring / subTest lines; a test aggregates to the worst subTest status
//!
//! Verdict (strict on purpose — a false RESOLVED is the worst possible outcome):
//! RESOLVED iff the log contains the `>>>>> End Test Output` sentinel (not truncated/timed
//! out) AND `FAIL_TO_PASS` is non-empty and every F2P test PASSED AND no P2P test is
//! FAILED/ERROR/XFAIL/XPASS. P2P ids that are MISSING (not observed in the log) are
//! tolerated but listed in the note; F2P strictness is untouched.

use serde::{Deserialize, Serialize};

/// `eval.sh` emits this after the test command; absence => truncated or timed out.
pub const END_SENTINEL: &str = ">>>>> End Test Output";

/// Normalized grade status of a single test id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GradeStatus {
    Passed,
    Skipped,
    XFail,
    XPass,
    Failed,
    Error,
    Missing,
}

impl GradeStatus {
    fn rank(self) -> u8 {
        match self {
            GradeStatus::Passed => 0,
            GradeStatus::Skipped => 1,
            GradeStatus::XFail => 2,
            GradeStatus::XPass => 2,
            GradeStatus::Failed => 3,
            GradeStatus::Error => 4,
            GradeStatus::Missing => 5,
        }
    }

    /// Worst-of aggregation: higher rank wins.
    fn worse(a: GradeStatus, b: GradeStatus) -> GradeStatus {
        if b.rank() >= a.rank() {
            b
        } else {
            a
        }
    }

    fn is_blocking_p2p(self) -> bool {
        !matches!(
            self,
            GradeStatus::Passed | GradeStatus::Skipped | GradeStatus::Missing
        )
    }
}

/// The parsed `tests.json` for one instance.
#[derive(Debug, Clone, Deserialize)]
pub struct SwebTests {
    #[serde(rename = "FAIL_TO_PASS")]
    pub fail_to_pass: Vec<String>,
    #[serde(rename = "PASS_TO_PASS")]
    pub pass_to_pass: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Runner {
    Sympy,
    Pytest,
    Django,
}

/// Verdict for one graded instance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GradeVerdict {
    pub iid: String,
    pub runner: Runner,
    pub verdict: String, // "RESOLVED" | "UNRESOLVED"
    pub note: Option<String>,
    pub f2p_total: usize,
    pub f2p_ok: usize,
    pub f2p_fail: Vec<String>,
    pub p2p_total: usize,
    pub p2p_ok: usize,
    pub p2p_skip: usize,
    pub p2p_bad: Vec<String>,
    pub p2p_missing: Vec<String>,
}

impl GradeVerdict {
    pub fn resolved(&self) -> bool {
        self.verdict == "RESOLVED"
    }
}

/// Errors surfaced as `GradeError` rather than panicking, so callers can report the item
/// and reason (batch failures must name each item).
#[derive(Debug, thiserror::Error)]
pub enum GradeError {
    #[error("tests.json needs a non-empty FAIL_TO_PASS list")]
    EmptyFailToPass,
    #[error("bad tests.json: {0}")]
    BadTestsJson(String),
    #[error("eval log is empty")]
    EmptyLog,
}

/// Detect the runner from the id shapes (mirrors `detect_runner` in grade.py).
pub fn detect_runner(f2p: &[String], p2p: &[String]) -> Runner {
    let all: Vec<&String> = f2p.iter().chain(p2p.iter()).collect();
    if all.iter().any(|id| django_proper_match(id)) {
        return Runner::Django;
    }
    if all.iter().any(|id| id.contains("::") || id.contains('/')) {
        return Runner::Pytest;
    }
    Runner::Sympy
}

// --- small regex helpers mirroring grade.py ---

/// `_DJ_PROPER = ^(test_\w+) \(([^)\s]+)\)`
fn django_proper_match(id: &str) -> bool {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(r"^(test_\w+) \(([^)\s]+)\)").expect("valid django proper regex")
    });
    re.is_match(id)
}

/// Strip ANSI CSI sequences so colored statuses grade cleanly.
fn strip_ansi(log: &str) -> String {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re =
        RE.get_or_init(|| regex::Regex::new(r"\x1b\[[0-9;]*[A-Za-z]").expect("valid ANSI regex"));
    re.replace_all(log, "").into_owned()
}

fn record_worst(
    store: &mut std::collections::HashMap<String, GradeStatus>,
    tid: &str,
    status: GradeStatus,
) {
    // Only real nodeids (contain '::' or '/') are recorded: upstream extraction leaves
    // pytest progress markers ('[100%]' / '[') as ids. Recording them would let a bare
    // '[' match arbitrary log entries; garbage ids resolve to MISSING instead.
    if !tid.contains("::") && !tid.contains('/') {
        return;
    }
    let prev = store.get(tid).copied();
    let next = match prev {
        Some(p) => GradeStatus::worse(p, status),
        None => status,
    };
    store.insert(tid.to_string(), next);
}

fn grade_sympy(log: &str, ids: &[String]) -> std::collections::HashMap<String, GradeStatus> {
    use std::collections::HashMap;
    static PAT: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static MARKER: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let pat =
        PAT.get_or_init(|| regex::Regex::new(r"^(\S+)\s+(ok|F|E|s)\b").expect("valid sympy regex"));
    let marker = MARKER
        .get_or_init(|| regex::Regex::new(r"\s*\[(OK|FAIL)\]\s*$").expect("valid marker regex"));
    let mut results: HashMap<String, GradeStatus> = HashMap::new();
    for line in log.lines() {
        // leaving_filename() right-aligns a "[OK]"/"[FAIL]" marker on the last test line;
        // strip it (and its padding) before matching.
        let stripped = marker.replace(line.trim(), "");
        if let Some(m) = pat.captures(&stripped) {
            let status = match &m[2] {
                "ok" => GradeStatus::Passed,
                "F" => GradeStatus::Failed,
                "E" => GradeStatus::Error,
                "s" => GradeStatus::Skipped,
                _ => continue,
            };
            results.insert(m[1].to_string(), status);
        }
    }
    ids.iter()
        .map(|tid| {
            (
                tid.clone(),
                results.get(tid).copied().unwrap_or(GradeStatus::Missing),
            )
        })
        .collect()
}

fn grade_pytest(log: &str, ids: &[String]) -> std::collections::HashMap<String, GradeStatus> {
    use std::collections::HashMap;
    static PRE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static SUF: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let pre = PRE.get_or_init(|| {
        regex::Regex::new(r"^(PASSED|FAILED|SKIPPED|ERROR|XPASS|XFAIL)\s+(.+?)\s*$")
            .expect("valid pytest prefix regex")
    });
    let suf = SUF.get_or_init(|| {
        regex::Regex::new(r"^(.+?)\s+(PASSED|FAILED|SKIPPED|ERROR|XPASS|XFAIL)\b")
            .expect("valid pytest suffix regex")
    });

    let mut statuses: HashMap<String, GradeStatus> = HashMap::new();
    for line in log.lines() {
        let s = line.trim();
        if let Some(m) = pre.captures(s) {
            // pytest 8.x appends " - <message>" to FAILED/ERROR summary lines; recover the
            // bare nodeid so the failure is not lost as MISSING.
            let nodeid = m[2].split(" - ").next().unwrap_or(&m[2]);
            record_worst(&mut statuses, nodeid, pytest_token(&m[1]));
            continue;
        }
        if let Some(m) = suf.captures(s) {
            // \b, not $: per-test skip lines carry a trailing "(reason)".
            record_worst(&mut statuses, &m[1], pytest_token(&m[2]));
        }
    }

    ids.iter()
        .map(|tid| {
            if let Some(st) = statuses.get(tid) {
                return (tid.clone(), *st);
            }
            // Truncated parametrize id: prefix match, worst status across variants wins.
            let truncated = (tid.contains("::") || tid.contains('/'))
                && tid.contains('[')
                && tid.matches('[').count() > tid.matches(']').count();
            if truncated {
                let mut worst: Option<GradeStatus> = None;
                for (nid, st) in &statuses {
                    if nid.starts_with(tid.as_str()) {
                        worst = Some(match worst {
                            Some(w) => GradeStatus::worse(w, *st),
                            None => *st,
                        });
                    }
                }
                if let Some(w) = worst {
                    return (tid.clone(), w);
                }
            }
            (tid.clone(), GradeStatus::Missing)
        })
        .collect()
}

fn pytest_token(tok: &str) -> GradeStatus {
    match tok {
        "PASSED" => GradeStatus::Passed,
        "SKIPPED" => GradeStatus::Skipped,
        "XFAIL" => GradeStatus::XFail,
        "XPASS" => GradeStatus::XPass,
        "FAILED" => GradeStatus::Failed,
        "ERROR" => GradeStatus::Error,
        _ => GradeStatus::Missing,
    }
}

/// unittest verbose status token -> normalized grade status.
fn unit_status(token: &str) -> Option<GradeStatus> {
    let t = token.trim();
    if t == "ok" {
        return Some(GradeStatus::Passed);
    }
    if t == "FAIL" {
        return Some(GradeStatus::Failed);
    }
    if t == "ERROR" {
        return Some(GradeStatus::Error);
    }
    if t.starts_with("unexpected success") {
        return Some(GradeStatus::XPass);
    }
    if t.starts_with("expected failure") {
        return Some(GradeStatus::XFail);
    }
    if t.starts_with("skipped") {
        return Some(GradeStatus::Skipped);
    }
    None
}

fn grade_django(log: &str, ids: &[String]) -> std::collections::HashMap<String, GradeStatus> {
    use std::collections::HashMap;
    static PROPER: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static STATUS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static FAILHDR: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static SUB: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static DOCNOISE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let proper_re = PROPER.get_or_init(|| {
        regex::Regex::new(r"^(test_\w+) \(([^)\s]+)\)").expect("valid django proper regex")
    });
    let status_re = STATUS.get_or_init(|| {
        regex::Regex::new(
            r"\.\.\.\s+(unexpected success.*|expected failure.*|skipped.*|ok|FAIL|ERROR)\s*$",
        )
        .expect("valid django status regex")
    });
    let failhdr_re = FAILHDR.get_or_init(|| {
        regex::Regex::new(r"^(FAIL|ERROR):\s+(test_\w+) \(([^)\s]+)\)")
            .expect("valid django failhdr regex")
    });
    let sub_re = SUB.get_or_init(|| {
        regex::Regex::new(r"\s*\[(.*)\]\s*\.\.\.\s*(.+?)\s*$").expect("valid django sub regex")
    });
    let docnoise_re = DOCNOISE.get_or_init(|| {
        regex::Regex::new(r"^(.+?)\s*\.\.\.\s").expect("valid django docnoise regex")
    });

    let idset: std::collections::HashSet<&str> = ids.iter().map(String::as_str).collect();
    let mut by_proper: HashMap<String, GradeStatus> = HashMap::new();
    let mut by_doc: HashMap<String, GradeStatus> = HashMap::new();

    let mut pending: Option<String> = None;
    let mut pending_doc: Option<String> = None;

    let record = |store: &mut HashMap<String, GradeStatus>, key: &str, st: Option<GradeStatus>| {
        if let Some(st) = st {
            let next = match store.get(key).copied() {
                Some(prev) => GradeStatus::worse(prev, st),
                None => st,
            };
            store.insert(key.to_string(), next);
        }
    };

    for line in log.lines() {
        if let Some(m) = failhdr_re.captures(line) {
            let kind = if &m[1] == "FAIL" {
                GradeStatus::Failed
            } else {
                GradeStatus::Error
            };
            record(
                &mut by_proper,
                &format!("{} ({})", &m[2], &m[3]),
                Some(kind),
            );
            continue;
        }
        if let Some(m) = proper_re.captures(line) {
            let proper = format!("{} ({})", &m[1], &m[2]);
            let rest = &line[m.get(0).unwrap().end()..];
            if let Some(sub) = sub_re.captures(rest) {
                let st = unit_status(&sub[2]);
                record(&mut by_proper, &proper, st);
                let desc: &str = &sub[1];
                if idset.contains(desc) {
                    record(&mut by_doc, desc, st);
                }
                pending = None;
                continue;
            }
            if let Some(st_m) = status_re.captures(rest) {
                record(&mut by_proper, &proper, unit_status(&st_m[1]));
                pending = None;
                continue;
            }
            // No inline status: either "... <noise>" with the status orphaned by
            // interleaved stdout, or a bare id line whose docstring follows.
            let stripped = rest.trim();
            pending = if stripped.is_empty() || stripped.starts_with("...") {
                Some(proper)
            } else {
                None
            };
            pending_doc = None;
            continue;
        }
        // Non-test line: a status line (docstring or orphaned status token)?
        if let Some(st_m) = status_re.captures(line) {
            let st = unit_status(&st_m[1]);
            let text = line[..st_m.get(0).unwrap().start()].trim();
            if !text.is_empty() && idset.contains(text) {
                record(&mut by_doc, text, st);
            }
            if let Some(p) = pending.take() {
                record(&mut by_proper, &p, st);
                pending_doc = None;
            }
            continue;
        }
        if pending.is_some() {
            if let Some(m) = docnoise_re.captures(line) {
                pending_doc = Some(m[1].trim().to_string());
                continue;
            }
            let stripped = line.trim();
            if stripped == "ok"
                || stripped == "FAIL"
                || stripped == "ERROR"
                || stripped.starts_with("skipped")
                || stripped.starts_with("expected failure")
                || stripped.starts_with("unexpected success")
            {
                let st = unit_status(stripped);
                if let Some(p) = pending.take() {
                    record(&mut by_proper, &p, st);
                }
                if let Some(doc) = pending_doc.take() {
                    if idset.contains(doc.as_str()) {
                        record(&mut by_doc, &doc, st);
                    }
                }
            }
        }
    }

    ids.iter()
        .map(|tid| {
            let st = by_proper
                .get(tid)
                .copied()
                .or_else(|| by_doc.get(tid).copied())
                .unwrap_or(GradeStatus::Missing);
            (tid.clone(), st)
        })
        .collect()
}

/// Grade one instance. `tests` is parsed from the instance's `tests.json`; `log` is the
/// `eval.sh` output (ANSI stripped internally).
pub fn grade_instance(iid: &str, tests: &SwebTests, log: &str) -> Result<GradeVerdict, GradeError> {
    if tests.fail_to_pass.is_empty() {
        return Err(GradeError::EmptyFailToPass);
    }
    if log.trim().is_empty() {
        return Err(GradeError::EmptyLog);
    }

    let log = strip_ansi(log);
    let runner = detect_runner(&tests.fail_to_pass, &tests.pass_to_pass);
    let (fres, pres) = match runner {
        Runner::Sympy => (
            grade_sympy(&log, &tests.fail_to_pass),
            grade_sympy(&log, &tests.pass_to_pass),
        ),
        Runner::Pytest => (
            grade_pytest(&log, &tests.fail_to_pass),
            grade_pytest(&log, &tests.pass_to_pass),
        ),
        Runner::Django => (
            grade_django(&log, &tests.fail_to_pass),
            grade_django(&log, &tests.pass_to_pass),
        ),
    };

    let f_ok = fres.values().filter(|v| **v == GradeStatus::Passed).count();
    let f_fail: Vec<String> = fres
        .iter()
        .filter(|(_, v)| **v != GradeStatus::Passed)
        .map(|(k, _)| k.clone())
        .collect();
    let p_ok = pres.values().filter(|v| **v == GradeStatus::Passed).count();
    let p_skip = pres
        .values()
        .filter(|v| **v == GradeStatus::Skipped)
        .count();
    let p_bad: Vec<String> = pres
        .iter()
        .filter(|(_, v)| v.is_blocking_p2p())
        .map(|(k, _)| k.clone())
        .collect();
    let p_missing: Vec<String> = pres
        .iter()
        .filter(|(_, v)| **v == GradeStatus::Missing)
        .map(|(k, _)| k.clone())
        .collect();

    let sentinel_ok = log.contains(END_SENTINEL);
    let mut note: Option<String> = None;
    if !sentinel_ok {
        note = Some(format!(
            "eval log lacks '{}' sentinel (truncated or timed out)",
            END_SENTINEL
        ));
    }
    if tests.pass_to_pass.is_empty() {
        let extra = "empty PASS_TO_PASS (upstream task definition) -- no regression check";
        note = Some(match note {
            Some(n) => format!("{n}; {extra}"),
            None => extra.to_string(),
        });
    }
    if !p_missing.is_empty() {
        let mut shown = p_missing
            .iter()
            .take(8)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        if p_missing.len() > 8 {
            shown.push_str(&format!(" (+{} more)", p_missing.len() - 8));
        }
        let extra = format!(
            "{} P2P id(s) not observed in log -- tolerated as upstream skips (verify not silent breakage): {shown}",
            p_missing.len()
        );
        note = Some(match note {
            Some(n) => format!("{n}; {extra}"),
            None => extra,
        });
    }

    let resolved = sentinel_ok && f_ok == tests.fail_to_pass.len() && p_bad.is_empty();

    Ok(GradeVerdict {
        iid: iid.to_string(),
        runner,
        verdict: if resolved { "RESOLVED" } else { "UNRESOLVED" }.to_string(),
        note,
        f2p_total: tests.fail_to_pass.len(),
        f2p_ok: f_ok,
        f2p_fail: f_fail,
        p2p_total: tests.pass_to_pass.len(),
        p2p_ok: p_ok,
        p2p_skip: p_skip,
        p2p_bad: p_bad,
        p2p_missing: p_missing,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tests(f2p: &[&str], p2p: &[&str]) -> SwebTests {
        SwebTests {
            fail_to_pass: f2p.iter().map(|s| s.to_string()).collect(),
            pass_to_pass: p2p.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn pytest_prefix_and_suffix_shapes_resolve_and_pass() {
        let tests = tests(&["tests/test_a.py::test_x"], &["tests/test_a.py::test_reg"]);
        let log = "\
PASSED tests/test_a.py::test_x
tests/test_a.py::test_reg PASSED
>>>>> End Test Output
";
        let v = grade_instance("foo", &tests, log).unwrap();
        assert_eq!(v.runner, Runner::Pytest);
        assert!(v.resolved(), "verdict {:?} note {:?}", v.verdict, v.note);
        assert_eq!(v.f2p_ok, 1);
        assert_eq!(v.p2p_ok, 1);
    }

    #[test]
    fn missing_sentinel_blocks_resolution() {
        let tests = tests(&["tests/test_a.py::test_x"], &[]);
        let log = "PASSED tests/test_a.py::test_x\n";
        let v = grade_instance("foo", &tests, log).unwrap();
        assert_eq!(v.verdict, "UNRESOLVED");
        assert!(v.note.unwrap().contains("sentinel"));
    }

    #[test]
    fn f2p_failure_is_unresolved_and_named() {
        let tests = tests(&["tests/test_a.py::test_x"], &[]);
        let log = "FAILED tests/test_a.py::test_x - assertion\n>>>>> End Test Output\n";
        let v = grade_instance("foo", &tests, log).unwrap();
        assert_eq!(v.verdict, "UNRESOLVED");
        assert_eq!(v.f2p_fail, vec!["tests/test_a.py::test_x"]);
    }

    #[test]
    fn truncated_parametrize_id_resolves_by_prefix_worst_status_wins() {
        let tests = tests(&["tests/test_m.py::test_x[ACCEPTS:"], &[]);
        let log = "\
PASSED tests/test_m.py::test_x[ACCEPTS: one]
FAILED tests/test_m.py::test_x[ACCEPTS: two] - boom
>>>>> End Test Output
";
        let v = grade_instance("foo", &tests, log).unwrap();
        assert_eq!(v.verdict, "UNRESOLVED", "worst variant must win");
        assert_eq!(v.f2p_fail.len(), 1);
    }

    #[test]
    fn p2p_missing_is_tolerated_but_noted() {
        let tests = tests(
            &["tests/test_a.py::test_x"],
            &["tests/test_a.py::test_never_run"],
        );
        let log = "PASSED tests/test_a.py::test_x\n>>>>> End Test Output\n";
        let v = grade_instance("foo", &tests, log).unwrap();
        assert!(v.resolved(), "missing P2P is tolerated");
        assert!(v.note.unwrap().contains("not observed in log"));
        assert_eq!(v.p2p_missing, vec!["tests/test_a.py::test_never_run"]);
    }

    #[test]
    fn p2p_failure_blocks_resolution() {
        let tests = tests(&["tests/test_a.py::test_x"], &["tests/test_a.py::test_reg"]);
        let log = "\
PASSED tests/test_a.py::test_x
FAILED tests/test_a.py::test_reg - regressed
>>>>> End Test Output
";
        let v = grade_instance("foo", &tests, log).unwrap();
        assert_eq!(v.verdict, "UNRESOLVED");
        assert_eq!(v.p2p_bad, vec!["tests/test_a.py::test_reg"]);
    }

    #[test]
    fn ansi_colored_status_is_stripped_before_grading() {
        let tests = tests(&["tests/test_a.py::test_x"], &[]);
        let log = "PASSED tests/test_a.py::test_x\x1b[0m\n\x1b[32m>>>>> End Test Output\x1b[0m\n";
        let v = grade_instance("foo", &tests, log).unwrap();
        assert!(v.resolved(), "ANSI codes must not break status parsing");
    }

    #[test]
    fn sympy_shape_resolves() {
        let tests = tests(&["sympy.core.tests.test_x.test_ok"], &[]);
        let log = "sympy.core.tests.test_x.test_ok ok\n>>>>> End Test Output\n";
        let v = grade_instance("foo", &tests, log).unwrap();
        assert_eq!(v.runner, Runner::Sympy);
        assert!(v.resolved());
    }

    #[test]
    fn django_proper_and_docstring_shapes_resolve() {
        let tests = tests(
            &["test_x (mod.Cls)"],
            &["test_y (mod.Cls)", "a docstring line"],
        );
        let log = "\
test_x (mod.Cls) ... ok
test_y (mod.Cls) ... ok
a docstring line ... ok
>>>>> End Test Output
";
        let v = grade_instance("foo", &tests, log).unwrap();
        assert_eq!(v.runner, Runner::Django);
        assert!(v.resolved(), "note {:?}", v.note);
        assert_eq!(v.f2p_ok, 1);
        assert_eq!(v.p2p_ok, 2);
    }

    #[test]
    fn empty_fail_to_pass_is_an_error() {
        let tests = tests(&[], &[]);
        let err = grade_instance("foo", &tests, "log").unwrap_err();
        assert!(matches!(err, GradeError::EmptyFailToPass));
    }

    #[test]
    fn empty_pass_to_pass_is_legit_and_noted() {
        let tests = tests(&["tests/test_a.py::test_x"], &[]);
        let log = "PASSED tests/test_a.py::test_x\n>>>>> End Test Output\n";
        let v = grade_instance("foo", &tests, log).unwrap();
        assert!(v.resolved());
        assert!(v.note.unwrap().contains("empty PASS_TO_PASS"));
    }

    /// Grade the real validation logs (gitignored under `swe-bench-images/work`).
    /// Set `SWEB_REAL_LOGS_ROOT` and `SWEB_TESTS_ROOT` to run; skipped otherwise.
    /// This is the fidelity check that the Rust port matches grade.py on real output.
    #[test]
    fn real_validation_logs_match_the_known_verdicts() {
        let Ok(logs_root) = std::env::var("SWEB_REAL_LOGS_ROOT") else {
            return;
        };
        let tests_root = std::env::var("SWEB_TESTS_ROOT").expect("SWEB_TESTS_ROOT");
        let tests_root = std::path::Path::new(&tests_root);
        let logs_root = std::path::Path::new(&logs_root);

        // One real log per runner shape, oracle + negative where available.
        let cases: &[(&str, &str, &str)] = &[
            // pytest oracle (RESOLVED)
            ("", "astropy__astropy-6938", "RESOLVED"),
            // pytest negative (UNRESOLVED)
            ("negative", "astropy__astropy-12907", "UNRESOLVED"),
            // django negative (UNRESOLVED)
            ("negative", "django__django-11039", "UNRESOLVED"),
            // sympy negative (UNRESOLVED)
            ("negative", "sympy__sympy-22005", "UNRESOLVED"),
        ];
        for (sub, iid, expected) in cases {
            let tests_path = tests_root.join(iid).join("tests.json");
            let Ok(tests_text) = std::fs::read_to_string(&tests_path) else {
                panic!("missing real tests.json at {}", tests_path.display());
            };
            let tests: SwebTests = serde_json::from_str(&tests_text).unwrap();
            let log_path = logs_root.join(sub).join(format!("{iid}.eval.log"));
            let log = std::fs::read_to_string(&log_path)
                .unwrap_or_else(|e| panic!("reading {}: {e}", log_path.display()));
            let v = grade_instance(iid, &tests, &log).unwrap();
            assert_eq!(
                v.verdict, *expected,
                "{iid} ({sub}) verdict (note {:?})",
                v.note
            );
        }
    }
}
