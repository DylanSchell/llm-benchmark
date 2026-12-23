//! `verify` — re-derive the three bundles and diff them against the three
//! committed locks, reporting drift. This is the CI-facing half of the tool
//! (spec §4): it never rewrites a lock — only `repin` may, and this module
//! never calls it — and it exits non-zero when anything drifted or failed.
//!
//! Re-derivation uses the same entry points as `collect` (and the build
//! scripts), so a pass here means the committed locks still describe what the
//! pinned upstreams actually produce.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{bail, Context, Result};

use crate::bundle;

pub fn run(force_offline: bool) -> Result<()> {
    let root = bundle::repo_root();
    let target = root.join("target");

    // All three families are checked even if one of them drifts, so a single
    // run gives the full picture.
    let outcomes = [
        ("exercises", verify_exercises(&root, &target, force_offline)),
        ("sweb", verify_sweb(&root, &target, force_offline)),
        ("qa", verify_qa(&root, &target, force_offline)),
    ];

    let mut drifted = false;
    let mut failed = false;
    for (family, outcome) in outcomes {
        match outcome {
            Ok(lines) if lines.is_empty() => println!("{family}: no drift"),
            Ok(lines) => {
                drifted = true;
                println!("{family}: DRIFT");
                for line in &lines {
                    println!("  {line}");
                }
            }
            Err(err) => {
                failed = true;
                println!("{family}: FAILED to re-derive and verify");
                eprintln!("  {err:#}");
            }
        }
    }

    if drifted || failed {
        bail!(
            "drift or verification failure detected (see the report above); \
               the committed locks were not modified"
        );
    }
    Ok(())
}

/// Re-derives the exercise bundle and compares it against
/// `exercises.lock.yaml` (per-file hashes plus the resolved source refs).
fn verify_exercises(root: &Path, target: &Path, offline_flag: bool) -> Result<Vec<String>> {
    let manifest_path = root.join("exercises.manifest.yaml");
    let manifest = benchmark_exercises_build::Manifest::load(&manifest_path)
        .with_context(|| format!("failed to load {}", manifest_path.display()))?;
    let offline = bundle::offline(bundle::EXERCISES_OFFLINE_ENV, offline_flag);

    let cache_root = target.join("exercises-cache");
    let staging_root = target.join("exercises-bundle");

    let mut resolved: BTreeMap<String, String> = BTreeMap::new();
    for (language, source) in &manifest.sources {
        let exercises = manifest
            .exercises
            .get(language)
            .with_context(|| format!("manifest has no `exercises` selection for `{language}`"))?
            .effective();
        let outcome = benchmark_exercises_build::fetch_language(
            source,
            language,
            &exercises,
            &manifest.layout,
            &cache_root,
            offline,
        )
        .with_context(|| format!("fetching exercise track `{language}`"))?;
        resolved.insert(language.clone(), outcome.resolved);
    }

    benchmark_exercises_build::assemble_from(&cache_root, &staging_root, &manifest)
        .context("assembling exercise bundle")?;

    let derived = benchmark_exercises_build::Lock::generate(&staging_root, &manifest, &resolved)
        .context("generating exercise lock")?;

    let lock_path = root.join("exercises.lock.yaml");
    let committed_text = fs::read_to_string(&lock_path)
        .with_context(|| format!("reading {}", lock_path.display()))?;
    if derived.to_yaml()? == committed_text {
        return Ok(Vec::new());
    }

    // Byte-level gate failed: spell out what differs, using the lock's own
    // drift report for the file layer and a ref comparison for the sources.
    let committed = benchmark_exercises_build::Lock::load(&lock_path)
        .with_context(|| format!("parsing {}", lock_path.display()))?;
    let mut lines = committed
        .drift(&staging_root)
        .context("comparing exercise files against the lock")?;
    for (language, locked) in &committed.sources {
        match derived.sources.get(language) {
            None => lines.push(format!(
                "lock records source `{language}` but the manifest no longer does"
            )),
            Some(fresh) if fresh.resolved != locked.resolved => lines.push(format!(
                "source ref drift for `{language}`: committed {} != derived {}",
                locked.resolved, fresh.resolved
            )),
            Some(_) => {}
        }
    }
    for language in derived.sources.keys() {
        if !committed.sources.contains_key(language) {
            lines.push(format!(
                "manifest adds source `{language}` absent from the lock"
            ));
        }
    }
    lines.sort();
    Ok(lines)
}

/// Re-derives the SWE-bench bundle and compares it against
/// `swe-bench.lock.yaml` (per-file hashes plus the resolved task-repo ref).
fn verify_sweb(root: &Path, target: &Path, offline_flag: bool) -> Result<Vec<String>> {
    let manifest_path = root.join("swe-bench.manifest.yaml");
    let manifest = benchmark_sweb_build::Manifest::load(&manifest_path)
        .with_context(|| format!("failed to load {}", manifest_path.display()))?;
    let instances = manifest
        .instances(&manifest_path)
        .context("loading instance list")?;
    let offline = bundle::offline(bundle::SWEB_OFFLINE_ENV, offline_flag);

    let cache_root = target.join("sweb-cache");
    let staging_root = target.join("sweb-bundle");

    let outcome = benchmark_sweb_build::fetch_tasks(
        &manifest.source,
        &instances,
        &manifest.layout,
        &cache_root,
        offline,
    )
    .context("fetching SWE-bench task repo")?;
    benchmark_sweb_build::assemble_from(&outcome.dir, &staging_root, &manifest, &instances)
        .context("assembling SWE-bench bundle")?;

    let derived = benchmark_sweb_build::Lock::generate(&staging_root, &outcome.resolved)
        .context("generating SWE-bench lock")?;

    let lock_path = root.join("swe-bench.lock.yaml");
    let committed_text = fs::read_to_string(&lock_path)
        .with_context(|| format!("reading {}", lock_path.display()))?;
    if derived.to_yaml()? == committed_text {
        return Ok(Vec::new());
    }

    let committed: benchmark_sweb_build::Lock = serde_yaml::from_str(&committed_text)
        .with_context(|| format!("parsing {}", lock_path.display()))?;

    let mut lines = Vec::new();
    if derived.source_ref != committed.source_ref {
        lines.push(format!(
            "source ref drift: committed {} != derived {}",
            committed.source_ref, derived.source_ref
        ));
    }
    for (instance, files) in &derived.instances {
        match committed.instances.get(instance) {
            None => lines.push(format!("added instance `{instance}`")),
            Some(committed_files) => {
                for (file, hash) in files {
                    match committed_files.get(file) {
                        None => lines.push(format!("added: {instance}/{file}")),
                        Some(pinned) if pinned == hash => {}
                        Some(_) => lines.push(format!("modified: {instance}/{file}")),
                    }
                }
                for file in committed_files.keys() {
                    if !files.contains_key(file) {
                        lines.push(format!("removed: {instance}/{file}"));
                    }
                }
            }
        }
    }
    for instance in committed.instances.keys() {
        if !derived.instances.contains_key(instance) {
            lines.push(format!("removed instance `{instance}`"));
        }
    }
    lines.sort();
    Ok(lines)
}

/// Re-runs the QA sourcing pipeline over every pinned dataset.
///
/// `stage_dataset` verifies every layer-1 and layer-2 pin against the lock and
/// fails loudly on drift (the error carries the re-pin instruction), so a pass
/// here means `qa.lock.yaml` still describes what upstream produces. The lock
/// itself is only read; only `repin` may write it, and `verify` never calls it.
fn verify_qa(root: &Path, target: &Path, offline_flag: bool) -> Result<Vec<String>> {
    let lock_path = root.join("qa.lock.yaml");
    let lock = benchmark_qa_build::lock::QaLock::load(&lock_path)
        .with_context(|| format!("failed to load {}", lock_path.display()))?;
    lock.check_version()?;
    let offline = bundle::offline(benchmark_qa_build::OFFLINE_ENV, offline_flag);

    for (name, entry) in &lock.datasets {
        benchmark_qa_build::repin::stage_dataset(
            name,
            entry,
            &target.join("qa-cache"),
            &target.join("qa-bundle"),
            offline,
        )
        .with_context(|| format!("verifying dataset `{name}` against {}", lock_path.display()))?;
    }
    Ok(Vec::new())
}
