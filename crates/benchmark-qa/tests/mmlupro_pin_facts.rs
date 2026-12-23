//! Fact-table regression test for the MMLU-Pro pin gate (Task 10d).
//!
//! The MMLU-Pro analog of the GPQA bundle tests: the committed
//! `qa.lock.yaml` and the LIVE staged artifacts under `target/` must agree
//! with the facts pinned 2026-12-21 against revision
//! `b189ec765aa7ed75c8acfea42df31fdae71f97be`. Anything that runs this test
//! has already been through `benchmark-qa`'s `build.rs`, which stages the
//! bundle from the cache and fails the build on any pin drift — so these
//! assertions are the permanent, committed record of the lock↔artifact
//! correspondence (tamper/offline forcing lives in
//! `benchmark-qa-build`'s `tests/hermetic.rs`).
//!
//! What is deliberately NOT duplicated here (already guarded):
//! * embedded-bundle sha ↔ lock staged sha: `benchmark-qa`'s
//!   `mmlupro::tests::embedded_bundle_matches_the_lock_pin`;
//! * 12,032 unique ids / 70 CoT exemplars / per-question 3..=10 options at
//!   RUNTIME: the crate's `mmlupro::tests` pool tests;
//! * converter/decode guards (trim, dedupe-by-id, option range, CoT
//!   non-empty): `benchmark-qa-build`'s `mmlupro` unit tests.
//!
//! What IS new here: the lock's fact VALUES as a committed table, the
//! lock↔staged-on-disk sha correspondence (bundle JSONLs and cached
//! parquets), and the staged-data tallies (counts, per-source buckets,
//! observed options range) recomputed from the live artifacts.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use benchmark_qa_build::lock::QaLock;
use benchmark_qa_build::mmlupro;
use benchmark_qa_build::verify::sha256_file;

// =============================================================================
// The pinned fact table (2026-12-21, re-verified at the pin gate)
// =============================================================================

const REVISION: &str = "b189ec765aa7ed75c8acfea42df31fdae71f97be";
const REPO: &str = "https://huggingface.co/datasets/TIGER-Lab/MMLU-Pro";
const TEST_PARQUET_PATH: &str = "data/test-00000-of-00001.parquet";
const VALIDATION_PARQUET_PATH: &str = "data/validation-00000-of-00001.parquet";
const TEST_PARQUET_SHA: &str = "0e24a191921c2f453518a537a8b2117bd137e7714d4ef1565e9ba06c1ecb9ad8";
const TEST_PARQUET_BYTES: u64 = 4_144_185;
const VALIDATION_PARQUET_SHA: &str =
    "139423c23722e480c807ac4a191409a710cfce4eba744c1d641cf88e730e2078";
const VALIDATION_PARQUET_BYTES: u64 = 42_857;
const TEST_JSONL_PATH: &str = "mmlupro-test.jsonl";
const TEST_JSONL_SHA: &str = "2c9cd5171d8db7b357ac6a7fae41e19d3e093b4aa7e7463f7e13af9372b0c6c7";
const VALIDATION_JSONL_PATH: &str = "mmlupro-validation.jsonl";
const VALIDATION_JSONL_SHA: &str =
    "1697362101c10368eec430e0b6fffeb2a69ee63692cf3667ebb320f3a6313acb";
const QUESTIONS: u64 = 12_032;
const VALIDATION_QUESTIONS: u64 = 70;
const OPTIONS_MIN: usize = 3;
const OPTIONS_MAX: usize = 10;

/// The per-source attribution buckets of the test pool (the `src` prefix
/// before the first `-`).
fn expected_sources() -> BTreeMap<String, u32> {
    BTreeMap::from([
        ("ori_mmlu".to_string(), 6_810),
        ("stemez".to_string(), 4_083),
        ("theoremQA".to_string(), 598),
        ("scibench".to_string(), 541),
    ])
}

/// The committed lock document (compile-time include: the test can never run
/// against a different lock than the one committed).
fn committed_lock() -> QaLock {
    QaLock::parse(include_str!("../../../qa.lock.yaml")).expect("the committed qa.lock.yaml parses")
}

/// The repository root (this test lives at `crates/benchmark-qa/tests/`).
fn repo_root() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .and_then(|p| p.parent())
        .expect("benchmark-qa lives at crates/benchmark-qa")
        .to_path_buf()
}

/// The mmlupro entry of the committed lock.
fn mmlupro_entry() -> benchmark_qa_build::lock::DatasetLock {
    committed_lock()
        .datasets
        .get("mmlupro")
        .expect("the committed lock pins mmlupro")
        .clone()
}

// =============================================================================
// Fact table: the committed lock
// =============================================================================

/// Every mmlupro fact in `qa.lock.yaml` matches the pinned fact table: the
/// revision, both parquet shas/byte-counts, both staged JSONL shas, the split
/// counts, the per-source buckets, and the converter version.
#[test]
fn committed_lock_pins_the_mmlupro_facts() {
    let entry = mmlupro_entry();

    // Source pin.
    assert_eq!(entry.source.repo, REPO);
    assert_eq!(entry.source.revision, REVISION);

    // Layer 1: the test parquet artifact pin (sha + exact byte count).
    assert_eq!(entry.artifact.path, TEST_PARQUET_PATH);
    assert_eq!(entry.artifact.sha256, TEST_PARQUET_SHA);
    assert_eq!(entry.artifact.bytes, TEST_PARQUET_BYTES);

    // Layer 2: the validation parquet pin and both converted JSONL pins.
    assert_eq!(
        entry.staged["validation_parquet"].path,
        VALIDATION_PARQUET_PATH
    );
    assert_eq!(
        entry.staged["validation_parquet"].sha256,
        VALIDATION_PARQUET_SHA
    );
    assert_eq!(entry.staged["test_jsonl"].path, TEST_JSONL_PATH);
    assert_eq!(entry.staged["test_jsonl"].sha256, TEST_JSONL_SHA);
    assert_eq!(entry.staged["validation_jsonl"].path, VALIDATION_JSONL_PATH);
    assert_eq!(
        entry.staged["validation_jsonl"].sha256,
        VALIDATION_JSONL_SHA
    );

    // Split counts: 12,032 test / 70 validation; the validation parquet's
    // byte count is pinned here (the frozen StagedFile carries no bytes).
    assert_eq!(entry.counts["questions"], QUESTIONS);
    assert_eq!(entry.counts["validation_questions"], VALIDATION_QUESTIONS);
    assert_eq!(
        entry.counts["validation_parquet_bytes"],
        VALIDATION_PARQUET_BYTES
    );

    // Per-source attribution buckets of the test pool.
    assert_eq!(
        entry.groups["sources"],
        expected_sources(),
        "the per-source buckets must match the pinned fact table exactly"
    );
    // The 14 category buckets must sum to the test pool (internal consistency
    // of the lock's own tallies).
    let category_sum: u64 = entry.groups["categories"].values().map(|&c| c as u64).sum();
    assert_eq!(category_sum, QUESTIONS);

    // Converter provenance and identity scheme.
    let converter = entry.converter.as_ref().expect("mmlupro pins a converter");
    assert_eq!(converter.version, 1);
    assert_eq!(entry.id_scheme, "{question_id}");
}

// =============================================================================
// Fact table: the live staged artifacts ↔ the lock
// =============================================================================

/// The staged artifacts on disk match the committed lock's pins, and the
/// staged data's own tallies match the lock's counts/groups:
/// * bundle JSONLs: sha256 ↔ lock staged pins, line counts ↔ split counts,
///   per-record options within 3..=10 (observed range 3..=10), per-source
///   buckets ↔ lock `groups.sources`;
/// * cached parquets (when present): sha256 ↔ layer-1/staged pins and byte
///   counts ↔ `artifact.bytes` / `counts.validation_parquet_bytes`. A missing
///   cache entry is not drift — `build.rs` re-verifies it at build time — so
///   that half skips with a note instead of failing.
#[test]
fn staged_artifacts_match_the_committed_lock_pins() {
    let entry = mmlupro_entry();
    let root = repo_root();

    // --- Bundle JSONLs: the lock ↔ staged-on-disk correspondence. ---
    let bundle_dir = root.join("target").join("qa-bundle").join("mmlupro");
    let test_jsonl = bundle_dir.join(&entry.staged["test_jsonl"].path);
    let val_jsonl = bundle_dir.join(&entry.staged["validation_jsonl"].path);
    assert!(
        test_jsonl.is_file(),
        "{} is missing: build.rs must stage it before tests run (the build gate \
         verifies every pin or fails the build)",
        test_jsonl.display()
    );
    assert!(
        val_jsonl.is_file(),
        "{} is missing: build.rs must stage it before tests run",
        val_jsonl.display()
    );
    assert_eq!(
        sha256_file(&test_jsonl).unwrap(),
        entry.staged["test_jsonl"].sha256,
        "the staged test JSONL drifted from the lock pin"
    );
    assert_eq!(
        sha256_file(&val_jsonl).unwrap(),
        entry.staged["validation_jsonl"].sha256,
        "the staged validation JSONL drifted from the lock pin"
    );

    // --- Staged test data: tallies recomputed from the live artifact. ---
    let test_text = std::fs::read_to_string(&test_jsonl).unwrap();
    let test_records: Vec<serde_json::Value> = test_text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("every test JSONL record parses"))
        .collect();
    assert_eq!(
        test_records.len() as u64,
        entry.counts["questions"],
        "the staged test JSONL must hold exactly the pinned question count"
    );
    assert_eq!(test_records.len(), QUESTIONS as usize);

    let mut observed_sources: BTreeMap<String, u32> = BTreeMap::new();
    let mut min_options = usize::MAX;
    let mut max_options = 0;
    for record in &test_records {
        let options = record["options"].as_array().expect("options is an array");
        assert!(
            (OPTIONS_MIN..=OPTIONS_MAX).contains(&options.len()),
            "question {}: {} options outside {OPTIONS_MIN}..={OPTIONS_MAX}",
            record["question_id"],
            options.len()
        );
        min_options = min_options.min(options.len());
        max_options = max_options.max(options.len());
        let src = record["src"].as_str().expect("src is a string");
        let bucket = src.split_once('-').map(|(p, _)| p).unwrap_or(src);
        *observed_sources.entry(bucket.to_string()).or_insert(0) += 1;
    }
    assert_eq!(
        observed_sources, entry.groups["sources"],
        "the staged test pool's per-source buckets must match the lock"
    );
    assert_eq!(observed_sources, expected_sources());
    assert_eq!(
        (min_options, max_options),
        (OPTIONS_MIN, OPTIONS_MAX),
        "the pinned options range 3..=10 must be exactly observed in the staged data \
         (the 3-option legacy rows and the 10-option rows both occur)"
    );

    // --- Staged validation data: the exemplar pool size. ---
    let val_text = std::fs::read_to_string(&val_jsonl).unwrap();
    let val_count = val_text.lines().filter(|l| !l.trim().is_empty()).count();
    assert_eq!(
        val_count as u64, entry.counts["validation_questions"],
        "the staged validation JSONL must hold exactly the pinned exemplar count"
    );
    assert_eq!(val_count, VALIDATION_QUESTIONS as usize);

    // --- Cached parquets: layer-1 ↔ lock correspondence (soft on absence). ---
    // Cache entries are scoped by the pinned revision, so this looks under the
    // lock's own revision rather than at the dataset root.
    let cache_dir = root
        .join("target")
        .join("qa-cache")
        .join("mmlupro")
        .join(&entry.source.revision);
    let cached_test = cache_dir.join(mmlupro::TEST_CACHE_NAME);
    let cached_val = cache_dir.join(mmlupro::VALIDATION_CACHE_NAME);
    if cached_test.is_file() && cached_val.is_file() {
        assert_eq!(
            sha256_file(&cached_test).unwrap(),
            entry.artifact.sha256,
            "the cached test parquet drifted from the layer-1 pin"
        );
        assert_eq!(
            std::fs::metadata(&cached_test).unwrap().len(),
            entry.artifact.bytes,
            "the cached test parquet's byte count drifted from the lock pin"
        );
        assert_eq!(
            sha256_file(&cached_val).unwrap(),
            entry.staged["validation_parquet"].sha256,
            "the cached validation parquet drifted from its staged pin"
        );
        assert_eq!(
            std::fs::metadata(&cached_val).unwrap().len(),
            entry.counts["validation_parquet_bytes"],
            "the cached validation parquet's byte count drifted from the lock pin"
        );
    } else {
        eprintln!(
            "note: cached parquets not present under {} — the cache↔lock \
             correspondence is enforced by build.rs at build time; skipped here \
             (a missing cache entry is absence, not drift)",
            cache_dir.display()
        );
    }
}
