//! Build script for the embedded QA dataset bundle.
//!
//! Pipeline: prefer the pre-produced bundle archive (`target/qa-bundle.tar.zst`,
//! produced by `tools/dataset-collect collect`): unpack it into `target/qa-bundle`
//! and verify every embedded file against its layer-2 pin in `qa.lock.yaml`.
//! When the archive is absent (the fresh-clone case), fall back to loading
//! `qa.lock.yaml` → for every pinned dataset, fetching the locked artifact
//! (curl, cache-reuse), verifying the layer-1 pins, decrypting/converting,
//! verifying every layer-2 pin, and staging the result under
//! `target/qa-bundle`. The staged tree is embedded by `rust-embed` through a
//! relative `#[folder]` path (see `src/gpqa.rs`).
//!
//! Third-party dataset content is never committed to this repository; it
//! lives in `target/` and is (re)built when the lock changes. `cargo clean`
//! removes it.
//!
//! The lock is NEVER rewritten by a build: any pin drift is a hard error
//! carrying a re-pin instruction (see `benchmark_qa_build::verify`). Only
//! `cargo run -p benchmark-qa-build --bin repin` writes the lock, and only
//! after every pin has verified.
//!
//! Offline builds reuse `target/qa-cache`; set `LLM_BENCHMARK_QA_OFFLINE=1`
//! to forbid network access entirely — a missing cache entry is then a build
//! error, not a silent fetch.

use std::env;
use std::path::PathBuf;

fn main() {
    let crate_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let repo_root = crate_dir
        .parent()
        .and_then(|parent| parent.parent())
        .expect("benchmark-qa lives at crates/benchmark-qa")
        .to_path_buf();
    let lock_path = repo_root.join("qa.lock.yaml");

    println!("cargo:rerun-if-changed={}", lock_path.display());
    println!("cargo:rerun-if-env-changed=LLM_BENCHMARK_QA_OFFLINE");

    let offline = env::var("LLM_BENCHMARK_QA_OFFLINE")
        .map(|value| value == "1" || value == "true")
        .unwrap_or(false);

    let lock = benchmark_qa_build::lock::QaLock::load(&lock_path)
        .unwrap_or_else(|e| panic!("failed to load {}: {e:#}", lock_path.display()));
    lock.check_version()
        .unwrap_or_else(|e| panic!("qa.lock.yaml version check failed: {e:#}"));
    assert!(
        !lock.datasets.is_empty(),
        "{} pins no datasets; the embedded bundle would have nothing to embed",
        lock_path.display()
    );

    let cache_root = repo_root.join("target").join("qa-cache");
    let bundle_root = repo_root.join("target").join("qa-bundle");
    let archive_path = repo_root.join("target").join("qa-bundle.tar.zst");

    // Bundle path: when `tools/dataset-collect collect` has produced the
    // archive, unpack it instead of fetching and converting from upstream.
    //
    // `qa.lock.yaml` pins the upstream artifacts (layer 1) and the converted
    // bundle files (layer 2). The bundle path cannot re-verify the layer-1
    // pins — the upstream downloads never enter the tree — so it verifies
    // every embedded file against its layer-2 pin and rejects any file that
    // is not a pinned bundle file (`repin::verify_bundle_tree`). The layer-1
    // pins stay with the sourcing pipeline and the scheduled
    // `collect --verify` job (spec §9 step 6).
    //
    // The archive watch is emitted only here: a `rerun-if-changed` pointing
    // at a missing file makes cargo re-run this script on every build, which
    // would re-run the fetch path on every build of a fresh clone.
    match benchmark_bundle::source::decide("qa", &repo_root, &archive_path, offline) {
        benchmark_bundle::source::Decision::Use { archive, origin } => {
            println!("cargo:rerun-if-changed={}", archive.display());
            let origin = match origin {
                benchmark_bundle::source::Origin::Local => "the local archive",
                benchmark_bundle::source::Origin::Mirror => "the mirror",
            };

            let report = benchmark_bundle::unpack(&archive, &bundle_root)
                .unwrap_or_else(|e| panic!("unpacking {}: {e:#}", archive.display()));

            benchmark_qa_build::repin::verify_bundle_tree(&lock, &bundle_root).unwrap_or_else(
                |e| {
                    panic!(
                        "verifying the QA bundle against {}: {e:#}",
                        lock_path.display()
                    )
                },
            );

            // BTreeMap iteration is sorted, so the report order is deterministic.
            // The question counts are the lock's pinned tallies — the bundle path
            // does not re-convert, so it cannot recompute them.
            for (name, entry) in &lock.datasets {
                match entry.counts.get("questions") {
                    Some(questions) => println!(
                        "cargo:warning=LLM Benchmark: bundle path: verified {name}: {questions} \
                         questions (pinned in {})",
                        lock_path.display()
                    ),
                    None => println!(
                        "cargo:warning=LLM Benchmark: bundle path: verified {name} against {}",
                        lock_path.display()
                    ),
                }
            }
            println!(
                "cargo:warning=LLM Benchmark: bundle path: unpacked {} files from {origin}; the \
                 lock was not rewritten",
                report.files
            );
            return;
        }
        benchmark_bundle::source::Decision::Upstream { reason } => {
            println!("cargo:warning=LLM Benchmark: {reason}");
        }
    }

    // Fallback path (the fresh-clone case): fetch, verify and convert from
    // upstream. `stage_dataset` is where the QA drift gate lives: it verifies
    // every layer-1 and layer-2 pin against the lock and fails loudly.

    // BTreeMap iteration is sorted, so the pipeline order is deterministic.
    for (name, entry) in &lock.datasets {
        let stats = benchmark_qa_build::repin::stage_dataset(
            name,
            entry,
            &cache_root,
            &bundle_root,
            offline,
        )
        .unwrap_or_else(|e| panic!("sourcing dataset `{name}`: {e:#}"));
        println!(
            "cargo:warning=LLM Benchmark: staged {name}: {} questions",
            stats.questions
        );
    }
}
