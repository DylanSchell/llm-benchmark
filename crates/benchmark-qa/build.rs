//! Build script for the embedded QA dataset bundle.
//!
//! Pipeline: load `qa.lock.yaml` → for every pinned dataset, fetch the locked
//! artifact (curl, cache-reuse), verify the layer-1 pins, decrypt/convert,
//! verify every layer-2 pin, and stage the result under `target/qa-bundle`.
//! The staged tree is embedded by `rust-embed` through a relative `#[folder]`
//! path (see `src/gpqa.rs`).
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
