//! Build script for the embedded SWE-bench Lite bundle.
//!
//! Pipeline: prefer the pre-produced bundle archive (`target/sweb-bundle.tar.zst`,
//! produced by `tools/dataset-collect collect`): unpack it into `target/sweb-bundle`
//! and verify the tree against the committed `swe-bench.lock.yaml`. When the
//! archive is absent (the fresh-clone case), fall back to fetching the pinned
//! task repo → staging each selected instance's runtime assets
//! (`problem_statement.md`, `eval.sh`, `tests.json`, `gold.patch`) into
//! `target/sweb-bundle` → refreshing `swe-bench.lock.yaml`. The staged tree is
//! embedded by `rust-embed` through a relative `#[folder]` path.
//!
//! Third-party task content is never committed to this repository; it lives in
//! `target/` and is (re)built when the manifest changes. `cargo clean` removes it.
//!
//! Offline builds reuse `target/sweb-cache`; set `LLM_BENCHMARK_SWEB_OFFLINE=1` to forbid
//! network access entirely.

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    let crate_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let repo_root = crate_dir
        .parent()
        .and_then(|parent| parent.parent())
        .expect("benchmark-sweb lives at crates/benchmark-sweb")
        .to_path_buf();
    let manifest_path = repo_root.join("swe-bench.manifest.yaml");

    println!("cargo:rerun-if-changed={}", manifest_path.display());
    println!(
        "cargo:rerun-if-changed={}",
        repo_root.join("swe-bench-instances.txt").display()
    );
    println!("cargo:rerun-if-env-changed=LLM_BENCHMARK_SWEB_OFFLINE");

    let offline = env::var("LLM_BENCHMARK_SWEB_OFFLINE")
        .map(|value| value == "1" || value == "true")
        .unwrap_or(false);

    let manifest = benchmark_sweb_build::Manifest::load(&manifest_path)
        .unwrap_or_else(|e| panic!("failed to load {}: {e:#}", manifest_path.display()));
    let instances = manifest
        .instances(&manifest_path)
        .unwrap_or_else(|e| panic!("loading instance list: {e:#}"));

    let cache_root = repo_root.join("target").join("sweb-cache");
    let staging_root = repo_root.join("target").join("sweb-bundle");
    let archive_path = repo_root.join("target").join("sweb-bundle.tar.zst");

    // Bundle path: when `tools/dataset-collect collect` has produced the archive,
    // unpack it and verify the tree against the committed lock instead of
    // fetching from upstream. The archive watch is emitted only here: a
    // `rerun-if-changed` pointing at a missing file makes cargo re-run this
    // script on every build, which would re-run the fetch path on every build
    // of a fresh clone.
    match benchmark_bundle::source::decide("swebench", &repo_root, &archive_path, offline) {
        benchmark_bundle::source::Decision::Use { archive, origin } => {
            println!("cargo:rerun-if-changed={}", archive.display());
            let origin = match origin {
                benchmark_bundle::source::Origin::Local => "the local archive",
                benchmark_bundle::source::Origin::Mirror => "the mirror",
            };

            let report = benchmark_bundle::unpack(&archive, &staging_root)
                .unwrap_or_else(|e| panic!("unpacking {}: {e:#}", archive.display()));

            // The lock is NOT regenerated on this path: the bundle path has no fetch
            // outcome to record the resolved task-repo ref from, and the committed
            // lock is the record the tree is verified against. Any drift is a hard
            // error.
            let lock_path = repo_root.join("swe-bench.lock.yaml");
            let lock = benchmark_sweb_build::Lock::load(&lock_path)
                .unwrap_or_else(|e| panic!("failed to load {}: {e:#}", lock_path.display()));
            let drift = lock.drift(&staging_root).unwrap_or_else(|e| {
                panic!(
                    "comparing the unpacked tree against {}: {e:#}",
                    lock_path.display()
                )
            });
            if !drift.is_empty() {
                panic!(
                    "the SWE-bench bundle at {} does not match {}:\n  {}\n\
                     Re-run `cargo run --manifest-path tools/dataset-collect/Cargo.toml -- collect`, \
                     or delete the archive to rebuild from upstream.",
                    archive.display(),
                    lock_path.display(),
                    drift.join("\n  ")
                );
            }

            println!(
                "cargo:warning=LLM Benchmark: bundle path: unpacked {} files from {origin} and \
                 verified them against {} (no drift; the lock was not regenerated)",
                report.files,
                lock_path.display()
            );
            return;
        }
        benchmark_bundle::source::Decision::Upstream { reason } => {
            println!("cargo:warning=LLM Benchmark: {reason}");
        }
    }

    // Fallback path (the fresh-clone case): fetch and stage from upstream.
    let outcome = benchmark_sweb_build::fetch_tasks(
        &manifest.source,
        &instances,
        &manifest.layout,
        &cache_root,
        offline,
    )
    .unwrap_or_else(|e| panic!("fetching SWE-bench task repo: {e:#}"));
    let tasks_root = outcome.dir.clone();

    let report =
        benchmark_sweb_build::assemble_from(&tasks_root, &staging_root, &manifest, &instances)
            .unwrap_or_else(|e| panic!("assembling SWE-bench bundle: {e:#}"));
    println!(
        "cargo:warning=LLM Benchmark: bundled {} SWE-bench instances / {} files",
        report.instances, report.files
    );

    // Refresh the lock (derived metadata; committed for reproducibility) when it drifts.
    let lock = benchmark_sweb_build::Lock::generate(&staging_root, &outcome.resolved)
        .unwrap_or_else(|e| panic!("generating SWE-bench lock: {e:#}"));
    let serialized = lock
        .to_yaml()
        .unwrap_or_else(|e| panic!("serializing SWE-bench lock: {e:#}"));
    let lock_path = repo_root.join("swe-bench.lock.yaml");
    if fs::read_to_string(&lock_path).ok().as_deref() != Some(serialized.as_str()) {
        fs::write(&lock_path, &serialized)
            .unwrap_or_else(|e| panic!("writing {}: {e}", lock_path.display()));
        println!(
            "cargo:warning=LLM Benchmark: updated {}",
            lock_path.display()
        );
    }
}
