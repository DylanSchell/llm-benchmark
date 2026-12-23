//! Build-time assembler for the embedded SWE-bench Lite bundle.
//!
//! Third-party task content is never committed to this repository. Instead the build
//! fetches the pinned task repo, stages each selected instance's runtime assets
//! (`problem_statement.md`, `eval.sh`, `tests.json`, `gold.patch`), and embeds the
//! staged tree.
//!
//! Entry points:
//! * [`assemble_from`] — lay out an already-fetched task tree into the staging dir.
//! * [`fetch_tasks`] — sparse/shallow clone of the pinned task repo into the cache.
//!
//! Keeping them separate makes the staging rules unit-testable without network access.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use walkdir::WalkDir;

/// Marker written into the fetched task-repo checkout recording the resolved commit.
const REF_MARKER: &str = ".assembled-ref";

// =============================================================================
// Manifest model (mirrors swe-bench.manifest.yaml)
// =============================================================================

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Manifest {
    pub version: u32,
    pub source: Source,
    pub layout: Layout,
    pub instances_file: String,
    #[serde(default)]
    pub keep: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Source {
    pub repo: String,
    #[serde(rename = "ref")]
    pub reference: String,
}

/// Where an instance lives upstream and where it lands in the bundle. Templates
/// understand `{instance}`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Layout {
    pub source: String,
    pub dest: String,
}

impl Manifest {
    pub fn load(path: &Path) -> Result<Self> {
        let text =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let manifest: Manifest =
            serde_yaml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        if manifest.version != 1 {
            bail!(
                "unsupported manifest version {} in {}",
                manifest.version,
                path.display()
            );
        }
        Ok(manifest)
    }

    /// The committed resolved instance list, one id per line (`#` comments allowed).
    pub fn instances(&self, manifest_path: &Path) -> Result<Vec<String>> {
        let list_path = manifest_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(&self.instances_file);
        let text = fs::read_to_string(&list_path)
            .with_context(|| format!("reading {}", list_path.display()))?;
        let ids: Vec<String> = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(str::to_string)
            .collect();
        if ids.is_empty() {
            bail!("{} lists no instances", list_path.display());
        }
        Ok(ids)
    }
}

fn render(template: &str, instance: &str) -> String {
    template.replace("{instance}", instance)
}

// =============================================================================
// Staging
// =============================================================================

#[derive(Debug, Default)]
pub struct AssembleReport {
    pub instances: usize,
    pub files: usize,
}

/// Lay out each selected instance's kept files from an already-fetched task tree
/// into the staging root.
pub fn assemble_from(
    tasks_root: &Path,
    staging_root: &Path,
    manifest: &Manifest,
    instances: &[String],
) -> Result<AssembleReport> {
    if staging_root.exists() {
        fs::remove_dir_all(staging_root)
            .with_context(|| format!("clearing staging dir {}", staging_root.display()))?;
    }
    fs::create_dir_all(staging_root)?;

    let mut report = AssembleReport::default();
    for instance in instances {
        let source_dir = tasks_root.join(render(&manifest.layout.source, instance));
        if !source_dir.is_dir() {
            bail!(
                "task source not found: {} (instance `{}`)",
                source_dir.display(),
                instance
            );
        }
        let dest_dir = staging_root.join(render(&manifest.layout.dest, instance));
        fs::create_dir_all(&dest_dir)?;

        for keep in &manifest.keep {
            let src = source_dir.join(keep);
            if !src.is_file() {
                bail!(
                    "instance `{}` is missing `{}` at {}",
                    instance,
                    keep,
                    src.display()
                );
            }
            fs::copy(&src, dest_dir.join(keep))
                .with_context(|| format!("copying {instance}/{keep} from {}", src.display()))?;
            report.files += 1;
        }
        report.instances += 1;
    }
    Ok(report)
}

// =============================================================================
// Fetch
// =============================================================================

#[derive(Debug)]
pub struct FetchOutcome {
    pub dir: PathBuf,
    pub resolved: String,
    pub cached: bool,
}

/// Sparse/shallow clone the pinned task repo into the cache. Reuses the cache when the
/// marker matches the pinned ref; `offline` forbids network access.
pub fn fetch_tasks(
    source: &Source,
    instances: &[String],
    layout: &Layout,
    cache_root: &Path,
    offline: bool,
) -> Result<FetchOutcome> {
    let dir = cache_root.join("tasks");
    let marker = dir.join(REF_MARKER);

    if let Ok(recorded) = fs::read_to_string(&marker) {
        if recorded.trim() == source.reference && dir.join("tasks").is_dir() {
            return Ok(FetchOutcome {
                dir,
                resolved: recorded.trim().to_string(),
                cached: true,
            });
        }
    }

    if offline {
        bail!(
            "SWE-bench task cache is missing or stale and offline mode is enabled \
             (expected ref {}). Run a build with network access first.",
            source.reference
        );
    }

    if dir.exists() {
        fs::remove_dir_all(&dir)
            .with_context(|| format!("clearing stale cache {}", dir.display()))?;
    }
    fs::create_dir_all(&dir)?;

    let sparse_paths: Vec<String> = instances
        .iter()
        .map(|instance| render(&layout.source, instance))
        .collect();

    git(&dir, &["init", "-q"])?;
    git(&dir, &["remote", "add", "origin", &source.repo])?;
    git(&dir, &["sparse-checkout", "init", "--cone"])?;
    git(
        &dir,
        &[
            "fetch",
            "-q",
            "--depth",
            "1",
            "--filter=blob:none",
            "origin",
            &source.reference,
        ],
    )?;
    let mut set_args: Vec<&str> = vec!["sparse-checkout", "set"];
    set_args.extend(sparse_paths.iter().map(String::as_str));
    git(&dir, &set_args)?;
    git(&dir, &["checkout", "-q", "FETCH_HEAD"])?;

    let resolved = git_capture(&dir, &["rev-parse", "HEAD"])?;
    let resolved = resolved.trim().to_string();
    fs::write(&marker, &resolved)?;

    Ok(FetchOutcome {
        dir,
        resolved,
        cached: false,
    })
}

fn git(dir: &Path, args: &[&str]) -> Result<()> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .with_context(|| format!("running `git {}`", args.join(" ")))?;
    if !output.status.success() {
        bail!(
            "`git {}` failed in {}:\n{}",
            args.join(" "),
            dir.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

fn git_capture(dir: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .with_context(|| format!("running `git {}`", args.join(" ")))?;
    if !output.status.success() {
        bail!(
            "`git {}` failed in {}:\n{}",
            args.join(" "),
            dir.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

// =============================================================================
// Hashing + lock (used by the build script; committed for reproducibility)
// =============================================================================

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{:02x}", byte);
    }
    out
}

pub fn sha256_file(path: &Path) -> Result<String> {
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(sha256_hex(&bytes))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Lock {
    pub version: u32,
    pub source_ref: String,
    pub instances: BTreeMap<String, BTreeMap<String, String>>,
}

impl Lock {
    /// Generate a lock over the staged tree: `{instance: {file: sha256}}`.
    pub fn generate(staging_root: &Path, source_ref: &str) -> Result<Self> {
        Ok(Lock {
            version: 1,
            source_ref: source_ref.to_string(),
            instances: staged_instance_hashes(staging_root)?,
        })
    }

    pub fn to_yaml(&self) -> Result<String> {
        let body = serde_yaml::to_string(self)?;
        Ok(format!(
            "# swe-bench.lock.yaml\n#\n# Generated by the build from swe-bench.manifest.yaml. Commit this file.\n\
             # Records the resolved task-repo ref and a sha256 per embedded file so builds are\n\
             # reproducible and drift is detectable.\n{}",
            body
        ))
    }

    /// Load a committed lock from disk. Mirrors
    /// `benchmark_exercises_build::Lock::load` so the bundle path of
    /// `crates/benchmark-sweb/build.rs` can verify an unpacked tree against
    /// the committed lock.
    pub fn load(path: &Path) -> Result<Self> {
        let text =
            fs::read_to_string(path).with_context(|| format!("reading lock {}", path.display()))?;
        serde_yaml::from_str(&text).with_context(|| format!("parsing lock {}", path.display()))
    }

    /// Compare this lock against a freshly staged tree; returns differing
    /// paths. Mirrors `benchmark_exercises_build::Lock::drift`, at instance
    /// granularity: an instance missing from the tree (or from the lock) is
    /// reported as a whole, and each file under a shared instance as
    /// `added`/`modified`/`removed`.
    pub fn drift(&self, staging_root: &Path) -> Result<Vec<String>> {
        let actual = staged_instance_hashes(staging_root)?;
        let mut changed: Vec<String> = Vec::new();
        for (instance, files) in &actual {
            match self.instances.get(instance) {
                None => changed.push(format!("added instance: {instance}")),
                Some(locked_files) => {
                    for (file, hash) in files {
                        match locked_files.get(file) {
                            Some(locked) if locked == hash => {}
                            Some(_) => changed.push(format!("modified: {instance}/{file}")),
                            None => changed.push(format!("added: {instance}/{file}")),
                        }
                    }
                    for file in locked_files.keys() {
                        if !files.contains_key(file) {
                            changed.push(format!("removed: {instance}/{file}"));
                        }
                    }
                }
            }
        }
        for instance in self.instances.keys() {
            if !actual.contains_key(instance) {
                changed.push(format!("removed instance: {instance}"));
            }
        }
        changed.sort();
        Ok(changed)
    }
}

/// Per-file hashes of the staged tree grouped by instance:
/// `{instance: {file: sha256}}`. Shared by [`Lock::generate`] and
/// [`Lock::drift`] so both see the tree identically.
fn staged_instance_hashes(
    staging_root: &Path,
) -> Result<BTreeMap<String, BTreeMap<String, String>>> {
    let mut instances: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for entry in WalkDir::new(staging_root).min_depth(1) {
        let entry = entry.with_context(|| format!("walking {}", staging_root.display()))?;
        let rel = entry
            .path()
            .strip_prefix(staging_root)
            .expect("walkdir entries are under staging_root");
        let mut comps = rel.components();
        let instance = comps
            .next()
            .and_then(|c| c.as_os_str().to_str())
            .unwrap_or_default()
            .to_string();
        let rest = comps.as_path().to_string_lossy().to_string();
        if instance.is_empty() || rest.is_empty() || !entry.file_type().is_file() {
            continue;
        }
        let hash = sha256_file(entry.path())?;
        instances.entry(instance).or_default().insert(rest, hash);
    }
    Ok(instances)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn manifest_with_keep(keep: &[&str]) -> Manifest {
        Manifest {
            version: 1,
            source: Source {
                repo: "https://example.invalid/tasks.git".to_string(),
                reference: "abc123".to_string(),
            },
            layout: Layout {
                source: "tasks/{instance}".to_string(),
                dest: "{instance}".to_string(),
            },
            instances_file: "swe-bench-instances.txt".to_string(),
            keep: keep.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn assemble_copies_only_the_kept_files_and_verifies_presence() {
        let tmp = tempfile::tempdir().unwrap();
        let tasks = tmp.path().join("tasks");
        let inst = tasks.join("tasks").join("foo__bar-1");
        fs::create_dir_all(&inst).unwrap();
        for f in [
            "problem_statement.md",
            "eval.sh",
            "tests.json",
            "gold.patch",
        ] {
            fs::write(inst.join(f), format!("content of {f}")).unwrap();
        }
        // Files not kept are present in the source and must be dropped.
        fs::write(inst.join("Dockerfile"), "FROM x").unwrap();
        fs::write(inst.join("test.patch"), "diff").unwrap();

        let staging = tmp.path().join("staging");
        let manifest = manifest_with_keep(&[
            "problem_statement.md",
            "eval.sh",
            "tests.json",
            "gold.patch",
        ]);
        let report =
            assemble_from(&tasks, &staging, &manifest, &["foo__bar-1".to_string()]).unwrap();

        assert_eq!(report.instances, 1);
        assert_eq!(report.files, 4);
        let dest = staging.join("foo__bar-1");
        for f in [
            "problem_statement.md",
            "eval.sh",
            "tests.json",
            "gold.patch",
        ] {
            assert!(dest.join(f).is_file(), "{f} should be staged");
        }
        assert!(!dest.join("Dockerfile").exists(), "non-kept file dropped");
        assert!(!dest.join("test.patch").exists(), "non-kept file dropped");
    }

    #[test]
    fn assemble_errors_when_a_kept_file_is_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let tasks = tmp.path().join("tasks");
        let inst = tasks.join("tasks").join("foo__bar-2");
        fs::create_dir_all(&inst).unwrap();
        fs::write(inst.join("problem_statement.md"), "prompt").unwrap();
        // eval.sh missing on purpose.

        let staging = tmp.path().join("staging");
        let manifest = manifest_with_keep(&["problem_statement.md", "eval.sh"]);
        let err = assemble_from(&tasks, &staging, &manifest, &["foo__bar-2".to_string()])
            .unwrap_err()
            .to_string();
        assert!(err.contains("missing `eval.sh`"), "{err}");
        assert!(err.contains("foo__bar-2"), "{err}");
    }

    #[test]
    fn lock_records_a_hash_per_file_and_round_trips() {
        let tmp = tempfile::tempdir().unwrap();
        let staging = tmp.path().join("staging");
        let inst = staging.join("foo__bar-1");
        fs::create_dir_all(&inst).unwrap();
        fs::write(inst.join("eval.sh"), "eval").unwrap();
        fs::write(inst.join("tests.json"), "{}").unwrap();

        let lock = Lock::generate(&staging, "deadbeef").unwrap();
        assert_eq!(lock.source_ref, "deadbeef");
        let files = lock.instances.get("foo__bar-1").unwrap();
        assert_eq!(files.len(), 2);
        assert!(files.contains_key("eval.sh"));
        assert!(files.contains_key("tests.json"));

        let yaml = lock.to_yaml().unwrap();
        let parsed: Lock = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(parsed.source_ref, "deadbeef");
        assert_eq!(parsed.instances.get("foo__bar-1").unwrap().len(), 2);
    }

    #[test]
    fn lock_load_round_trips_and_drift_detects_tree_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let staging = tmp.path().join("staging");
        let inst = staging.join("foo__bar-1");
        fs::create_dir_all(&inst).unwrap();
        for f in [
            "problem_statement.md",
            "eval.sh",
            "tests.json",
            "gold.patch",
        ] {
            fs::write(inst.join(f), format!("content of {f}")).unwrap();
        }

        let lock = Lock::generate(&staging, "abc123").unwrap();
        assert_eq!(lock.instances.len(), 1);
        assert_eq!(lock.instances["foo__bar-1"].len(), 4);
        assert!(lock.drift(&staging).unwrap().is_empty());

        let path = tmp.path().join("swe-bench.lock.yaml");
        fs::write(&path, lock.to_yaml().unwrap()).unwrap();
        let reloaded = Lock::load(&path).unwrap();
        assert_eq!(reloaded.instances, lock.instances);
        assert_eq!(reloaded.source_ref, "abc123");
        assert!(reloaded.drift(&staging).unwrap().is_empty());

        // Modify one file, remove another, add a third, and add a whole new
        // instance: drift must report every kind of change.
        fs::write(inst.join("eval.sh"), "changed").unwrap();
        fs::remove_file(inst.join("tests.json")).unwrap();
        fs::write(inst.join("extra.txt"), "x").unwrap();
        fs::create_dir_all(staging.join("bar__baz-2")).unwrap();
        fs::write(staging.join("bar__baz-2").join("eval.sh"), "eval").unwrap();
        let drift = reloaded.drift(&staging).unwrap();
        assert_eq!(
            drift,
            vec![
                "added instance: bar__baz-2".to_string(),
                "added: foo__bar-1/extra.txt".to_string(),
                "modified: foo__bar-1/eval.sh".to_string(),
                "removed: foo__bar-1/tests.json".to_string(),
            ],
            "{drift:?}"
        );
    }

    #[test]
    fn instances_file_parsing_ignores_comments_and_blank_lines() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest_path = tmp.path().join("swe-bench.manifest.yaml");
        fs::write(&manifest_path, "version: 1\n").unwrap();
        fs::write(
            tmp.path().join("swe-bench-instances.txt"),
            "# header\nfoo__bar-1\n\nbar__baz-2\n",
        )
        .unwrap();

        let manifest = Manifest {
            version: 1,
            source: Source {
                repo: "r".to_string(),
                reference: "ref".to_string(),
            },
            layout: Layout {
                source: "tasks/{instance}".to_string(),
                dest: "{instance}".to_string(),
            },
            instances_file: "swe-bench-instances.txt".to_string(),
            keep: vec![],
        };
        let ids = manifest.instances(&manifest_path).unwrap();
        assert_eq!(ids, vec!["foo__bar-1", "bar__baz-2"]);
    }
}
