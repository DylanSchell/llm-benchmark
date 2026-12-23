//! `collect` — fetch, convert, verify every pin, stage and tar the three
//! dataset families, then print a reviewable digest/count manifest.
//!
//! Every step calls into the same entry points the build scripts call
//! (`crates/benchmark-exercises/build.rs`, `crates/benchmark-sweb/build.rs`
//! and `crates/benchmark-qa/build.rs`); nothing here fetches, downloads,
//! decrypts, decodes or verifies on its own.
//!
//! The manifest goes to stdout: no `datasets.lock.yaml` is written (that
//! schema is a step 3 decision) and no family lock is touched. The tarballs
//! are the embed-ready trees of spec §3.4 — `target/exercises-bundle`,
//! `target/sweb-bundle` and `target/qa-bundle` — packed verbatim into
//! zstd-compressed tars (`*.tar.zst`, fixed level); the manifest reports the
//! compressed size and its sha256.

use std::path::Path;

use anyhow::{Context, Result};

use crate::bundle::{self, Tarball};

/// One family's line in the manifest.
struct FamilyResult {
    family: &'static str,
    summary: String,
    tarball: Tarball,
}

pub fn run(force_offline: bool) -> Result<()> {
    let root = bundle::repo_root();
    let target = root.join("target");

    let families = vec![
        collect_exercises(&root, &target, force_offline)?,
        collect_sweb(&root, &target, force_offline)?,
        collect_qa(&root, &target, force_offline)?,
    ];

    print_manifest(&root, &families);
    Ok(())
}

/// Mirrors `crates/benchmark-exercises/build.rs`: fetch every pinned track,
/// then assemble the pruned tree into `target/exercises-bundle`. The build
/// script's lock refresh and mode sidecar are deliberately not repeated: the
/// lock is a reviewed act (and must not be rewritten here), and the tarball
/// carries file modes natively.
fn collect_exercises(root: &Path, target: &Path, offline_flag: bool) -> Result<FamilyResult> {
    let manifest_path = root.join("exercises.manifest.yaml");
    let manifest = benchmark_exercises_build::Manifest::load(&manifest_path)
        .with_context(|| format!("failed to load {}", manifest_path.display()))?;
    let offline = bundle::offline(bundle::EXERCISES_OFFLINE_ENV, offline_flag);

    let cache_root = target.join("exercises-cache");
    let staging_root = target.join("exercises-bundle");

    for (language, source) in &manifest.sources {
        let exercises = manifest
            .exercises
            .get(language)
            .with_context(|| format!("manifest has no `exercises` selection for `{language}`"))?
            .effective();
        benchmark_exercises_build::fetch_language(
            source,
            language,
            &exercises,
            &manifest.layout,
            &cache_root,
            offline,
        )
        .with_context(|| format!("fetching exercise track `{language}`"))?;
    }

    let report = benchmark_exercises_build::assemble_from(&cache_root, &staging_root, &manifest)
        .context("assembling exercise bundle")?;

    let tarball = bundle::tar_tree(&staging_root, &target.join("exercises-bundle.tar.zst"))?;
    Ok(FamilyResult {
        family: "exercises",
        summary: format!(
            "{} exercises / {} files ({} pruned)",
            report.exercises, report.files, report.excluded_files
        ),
        tarball,
    })
}

/// Mirrors `crates/benchmark-sweb/build.rs`: fetch the pinned task repo, then
/// stage each selected instance's runtime assets into `target/sweb-bundle`.
fn collect_sweb(root: &Path, target: &Path, offline_flag: bool) -> Result<FamilyResult> {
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

    let report =
        benchmark_sweb_build::assemble_from(&outcome.dir, &staging_root, &manifest, &instances)
            .context("assembling SWE-bench bundle")?;

    let tarball = bundle::tar_tree(&staging_root, &target.join("sweb-bundle.tar.zst"))?;
    Ok(FamilyResult {
        family: "sweb",
        summary: format!(
            "{} SWE-bench instances / {} files",
            report.instances, report.files
        ),
        tarball,
    })
}

/// Mirrors `crates/benchmark-qa/build.rs`: run the single orchestration point
/// (`repin::stage_dataset`) over every pinned dataset, which fetches, verifies
/// layer-1 pins, decrypts/converts, verifies every layer-2 pin, and stages the
/// converted JSONL into `target/qa-bundle`. The lock is read-only here.
fn collect_qa(root: &Path, target: &Path, offline_flag: bool) -> Result<FamilyResult> {
    let lock_path = root.join("qa.lock.yaml");
    let lock = benchmark_qa_build::lock::QaLock::load(&lock_path)
        .with_context(|| format!("failed to load {}", lock_path.display()))?;
    lock.check_version()?;
    let offline = bundle::offline(benchmark_qa_build::OFFLINE_ENV, offline_flag);

    let cache_root = target.join("qa-cache");
    let bundle_root = target.join("qa-bundle");

    // BTreeMap iteration is sorted, so the pipeline order is deterministic.
    let mut staged = Vec::new();
    for (name, entry) in &lock.datasets {
        let stats = benchmark_qa_build::repin::stage_dataset(
            name,
            entry,
            &cache_root,
            &bundle_root,
            offline,
        )
        .with_context(|| format!("sourcing dataset `{name}`"))?;
        staged.push(format!("{name}: {} questions", stats.questions));
    }

    let tarball = bundle::tar_tree(&bundle_root, &target.join("qa-bundle.tar.zst"))?;
    Ok(FamilyResult {
        family: "qa",
        summary: format!("staged {}", staged.join(", ")),
        tarball,
    })
}

fn print_manifest(root: &Path, families: &[FamilyResult]) {
    println!("dataset-collect manifest");
    for family in families {
        let tarball = &family.tarball;
        let shown = tarball.path.strip_prefix(root).unwrap_or(&tarball.path);
        println!("  family: {}", family.family);
        println!("    summary: {}", family.summary);
        println!("    tarball: {}", shown.display());
        println!("    files:   {}", tarball.files);
        println!("    bytes:   {} (compressed)", tarball.bytes);
        println!("    sha256:  {}", tarball.sha256);
    }
}
