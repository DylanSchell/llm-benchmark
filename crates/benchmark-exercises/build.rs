//! Build script for the embedded exercise bundle.
//!
//! Pipeline: prefer the pre-produced bundle archive (`target/exercises-bundle.tar.zst`,
//! produced by `tools/dataset-collect collect`): unpack it into `target/exercises-bundle`
//! and verify the tree against the committed `exercises.lock.yaml`. When the archive is
//! absent (the fresh-clone case), fall back to fetching pinned Exercism tracks → pruning
//! per `exercises.manifest.yaml` → staging into `target/exercises-bundle` → refreshing
//! `exercises.lock.yaml`. The staged tree is embedded by `rust-embed` through a relative
//! `#[folder]` path.
//!
//! Third-party exercise content is never committed to this repository; it lives in
//! `target/` and is (re)built when the manifest changes. `cargo clean` removes it.
//!
//! Offline builds reuse `target/exercises-cache`; set
//! `LLM_BENCHMARK_EXERCISES_OFFLINE=1` to forbid network access entirely.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    let crate_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let repo_root = crate_dir
        .parent()
        .and_then(|parent| parent.parent())
        .expect("benchmark-exercises lives at crates/benchmark-exercises")
        .to_path_buf();
    let manifest_path = repo_root.join("exercises.manifest.yaml");

    println!("cargo:rerun-if-changed={}", manifest_path.display());
    println!("cargo:rerun-if-env-changed=LLM_BENCHMARK_EXERCISES_OFFLINE");

    let offline = env::var("LLM_BENCHMARK_EXERCISES_OFFLINE")
        .map(|value| value == "1" || value == "true")
        .unwrap_or(false);

    let manifest = benchmark_exercises_build::Manifest::load(&manifest_path)
        .unwrap_or_else(|e| panic!("failed to load {}: {e:#}", manifest_path.display()));

    let cache_root = repo_root.join("target").join("exercises-cache");
    let staging_root = repo_root.join("target").join("exercises-bundle");
    let archive_path = repo_root.join("target").join("exercises-bundle.tar.zst");
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR is set for build scripts"));

    // Bundle path: unpack a verified archive and check the tree against the
    // committed lock instead of fetching and pruning from upstream. Where the
    // archive comes from is decided in one place (benchmark_bundle::source) so
    // the three build scripts cannot drift apart on the provenance rule.
    //
    // The archive watch is emitted only here: a `rerun-if-changed` pointing at a
    // missing file makes cargo re-run this script on every build, which would
    // re-run the fetch path on every build of a fresh clone.
    match benchmark_bundle::source::decide("exercism", &repo_root, &archive_path, offline) {
        benchmark_bundle::source::Decision::Use { archive, origin } => {
            println!("cargo:rerun-if-changed={}", archive.display());
            let origin = match origin {
                benchmark_bundle::source::Origin::Local => "the local archive",
                benchmark_bundle::source::Origin::Mirror => "the mirror",
            };

            let report = benchmark_bundle::unpack(&archive, &staging_root)
                .unwrap_or_else(|e| panic!("unpacking {}: {e:#}", archive.display()));

            // `rust-embed` embeds contents only, so the modes of the staged tree have to be
            // carried alongside it; the embedder reads this back via `include_str!`. The
            // archive carries modes natively, so the sidecar is regenerated from the
            // unpacked tree exactly as the fetch path does.
            benchmark_exercises_build::write_mode_manifest(
                &staging_root,
                &out_dir.join("file-modes.txt"),
            )
            .unwrap_or_else(|e| panic!("writing exercise mode manifest: {e:#}"));

            // The lock is NOT regenerated on this path: the bundle path has no fetch
            // outcome to record resolved refs from, and the committed lock is the
            // record the tree is verified against. Any drift is a hard error.
            let lock_path = repo_root.join("exercises.lock.yaml");
            let lock = benchmark_exercises_build::Lock::load(&lock_path)
                .unwrap_or_else(|e| panic!("failed to load {}: {e:#}", lock_path.display()));
            let drift = lock.drift(&staging_root).unwrap_or_else(|e| {
                panic!(
                    "comparing the unpacked tree against {}: {e:#}",
                    lock_path.display()
                )
            });
            if !drift.is_empty() {
                panic!(
                    "the exercise bundle at {} does not match {}:\n  {}\n\
                     Re-run `cargo run --manifest-path tools/dataset-collect/Cargo.toml -- collect`, \
                     or delete the archive to rebuild from upstream.",
                    archive.display(),
                    lock_path.display(),
                    drift.join("\n  ")
                );
            }

            println!(
                "cargo:warning=LLM Benchmark: bundle path: unpacked {} exercise files from {origin} \
                 and verified them against {} (no drift; the lock was not regenerated)",
                report.files,
                lock_path.display()
            );
            return;
        }
        benchmark_bundle::source::Decision::Upstream { reason } => {
            println!("cargo:warning=LLM Benchmark: {reason}");
        }
    }

    // Fallback path (the fresh-clone case): fetch and prune from upstream.

    let mut resolved: BTreeMap<String, String> = BTreeMap::new();
    for (language, source) in &manifest.sources {
        let exercises = manifest
            .exercises
            .get(language)
            .unwrap_or_else(|| panic!("manifest has no `exercises` selection for `{language}`"))
            .effective();
        let outcome = benchmark_exercises_build::fetch_language(
            source,
            language,
            &exercises,
            &manifest.layout,
            &cache_root,
            offline,
        )
        .unwrap_or_else(|e| panic!("fetching exercise track `{language}`: {e:#}"));
        resolved.insert(language.clone(), outcome.resolved);
    }

    let report = benchmark_exercises_build::assemble_from(&cache_root, &staging_root, &manifest)
        .unwrap_or_else(|e| panic!("assembling exercise bundle: {e:#}"));

    // `rust-embed` embeds contents only, so the modes of the staged tree have to be
    // carried alongside it; the embedder reads this back via `include_str!`.
    benchmark_exercises_build::write_mode_manifest(&staging_root, &out_dir.join("file-modes.txt"))
        .unwrap_or_else(|e| panic!("writing exercise mode manifest: {e:#}"));
    println!(
        "cargo:warning=LLM Benchmark: bundled {} exercises / {} files ({} pruned)",
        report.exercises, report.files, report.excluded_files
    );

    // Refresh the lock (derived metadata; committed for reproducibility) when it drifts.
    let lock = benchmark_exercises_build::Lock::generate(&staging_root, &manifest, &resolved)
        .unwrap_or_else(|e| panic!("generating exercise lock: {e:#}"));
    let serialized = lock
        .to_yaml()
        .unwrap_or_else(|e| panic!("serializing exercise lock: {e:#}"));
    let lock_path = repo_root.join("exercises.lock.yaml");
    if fs::read_to_string(&lock_path).ok().as_deref() != Some(serialized.as_str()) {
        fs::write(&lock_path, &serialized)
            .unwrap_or_else(|e| panic!("writing {}: {e}", lock_path.display()));
        println!(
            "cargo:warning=LLM Benchmark: updated {}",
            lock_path.display()
        );
    }
}
