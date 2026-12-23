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

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{bail, Context, Result};

use crate::bundle::{self, Tarball};
use crate::{fingerprint, lockfile};

/// One family's line in the manifest, and its entry in the transport lock.
struct FamilyResult {
    /// Label used in the stdout manifest.
    family: &'static str,
    /// Key under `bundles:` in `datasets.lock.yaml`.
    lock_key: &'static str,
    /// Registry package name.
    package: &'static str,
    /// The family's content lock, which the build verifies against after
    /// unpacking. Recorded so the transport lock points at the real guard.
    content_lock: &'static str,
    /// Input-derived version (spec §3.2).
    version: String,
    summary: String,
    tarball: Tarball,
}

/// The three families, in production order. These are the same keys the
/// transport lock uses, so `--family` and `datasets.lock.yaml` cannot disagree.
const FAMILIES: [&str; 3] = ["exercism", "swebench", "qa"];

/// Collect the bundles.
///
/// `only` restricts the run to one family. It exists because a build script
/// falling back to upstream needs exactly one family staged: fetching all three
/// would make the fallback cost more network than the build it rescues.
pub fn run(force_offline: bool, lock_path: Option<&Path>, only: Option<&str>) -> Result<()> {
    let root = bundle::repo_root();
    let target = root.join("target");

    if let Some(name) = only {
        if !FAMILIES.contains(&name) {
            bail!(
                "unknown family `{name}`; expected one of: {}",
                FAMILIES.join(", ")
            );
        }
    }

    // Checked before any work happens. A subset run must not touch the lock, so
    // there is no reason to spend minutes fetching and then fail.
    if only.is_some() && lock_path.is_some() {
        bail!(
            "--lock writes the whole transport lock, which describes all three families. \
             Producing it for one family would emit a lock naming only that one and silently \
             drop the others. Run `collect` without --family to produce a lock."
        );
    }

    let selected = |name: &str| only.is_none() || only == Some(name);

    let mut families: Vec<FamilyResult> = Vec::new();
    if selected("exercism") {
        families.push(collect_exercises(&root, &target, force_offline)?);
    }
    if selected("swebench") {
        families.push(collect_sweb(&root, &target, force_offline)?);
    }
    if selected("qa") {
        families.push(collect_qa(&root, &target, force_offline)?);
    }

    print_manifest(&root, &families);

    if families.len() < FAMILIES.len() {
        println!(
            "\n(collected {} of {} families; the transport lock was not rewritten, because it \
             describes all three)",
            families.len(),
            FAMILIES.len()
        );
        return Ok(());
    }

    let lock = build_lock(&families)?;
    match lock_path {
        Some(path) => {
            fs::write(path, lock.to_yaml()?)
                .with_context(|| format!("writing {}", path.display()))?;
            println!(
                "\nwrote {} (review and commit it; nothing here commits it for you)",
                path.display()
            );
        }
        None => {
            println!("\n# datasets.lock.yaml — review, then commit");
            print!("{}", lock.to_yaml()?);
        }
    }
    Ok(())
}

/// Assemble the transport lock from what was actually produced. The sha256 and
/// byte count come from the tarballs on disk, not from anything recomputed
/// here, so the lock cannot disagree with the artifact it describes.
fn build_lock(families: &[FamilyResult]) -> Result<lockfile::DatasetsLock> {
    let mut bundles = BTreeMap::new();
    for family in families {
        bundles.insert(
            family.lock_key.to_string(),
            lockfile::Bundle {
                package: family.package.to_string(),
                version: family.version.clone(),
                artifact: family
                    .tarball
                    .path
                    .file_name()
                    .and_then(|name| name.to_str().map(str::to_string))
                    .context("the tarball path has no file name")?,
                sha256: family.tarball.sha256.clone(),
                bytes: family.tarball.bytes,
                content_lock: family.content_lock.to_string(),
            },
        );
    }
    Ok(lockfile::DatasetsLock {
        version: lockfile::LOCK_VERSION,
        mirror: lockfile::Mirror {
            base_url: lockfile::MIRROR_BASE_URL.to_string(),
        },
        bundles,
    })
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
        lock_key: "exercism",
        package: "llm-benchmark-corpus-exercism",
        content_lock: "exercises.lock.yaml",
        version: fingerprint::version_for(&fingerprint::exercises_inputs(root))?,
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
        lock_key: "swebench",
        package: "llm-benchmark-corpus-swebench",
        content_lock: "swe-bench.lock.yaml",
        version: fingerprint::version_for(&fingerprint::sweb_inputs(root))?,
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
        lock_key: "qa",
        package: "llm-benchmark-corpus-qa",
        content_lock: "qa.lock.yaml",
        version: fingerprint::version_for(&fingerprint::qa_inputs(root))?,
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
