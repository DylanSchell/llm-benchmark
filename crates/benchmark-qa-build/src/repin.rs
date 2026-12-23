//! The sourcing pipeline and the `repin` core.
//!
//! [`stage_dataset`] runs one dataset end-to-end: fetch (curl, cache-reuse),
//! verify layer-1 pins, decrypt/convert, verify layer-2 pins. Every failure
//! is a hard error with a re-pin instruction; nothing here rewrites the lock.
//!
//! [`repin`] is the only sanctioned lock writer: it re-runs the pipeline over
//! the pinned inputs, refreshes the derived tallies (counts/groups) from the
//! verified conversion, and rewrites the lock deterministically. Re-running
//! it over unchanged inputs is byte-identical.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{bail, Context, Result};

use crate::aime;
use crate::download::fetch_artifact;
use crate::gpqa;
use crate::lock::{DatasetLock, QaLock, LOCK_VERSION};
use crate::mmlupro;
use crate::verify::{verify_sha256, verify_sha256_and_bytes};

/// The pipeline tallies [`stage_dataset`] returns, generalized across datasets:
///
/// * `questions` — the primary embedded-pool size (gpqa: 198; mmlupro: the test
///   split's 12,032; aime: the 1,020 shipped after the truncation exclusion);
/// * `groups` — group tallies folded into the lock's `groups` (gpqa:
///   `domains`/`subdomains`; mmlupro: `categories`/`sources`; aime:
///   `years`/`parts`/`excluded`);
/// * `counts` — extra whole-dataset counts folded into the lock's `counts`
///   (mmlupro: `validation_questions`, `validation_parquet_bytes`; aime:
///   `raw_rows`, `excluded_rows`).
#[derive(Debug, Clone, Default)]
pub struct StageStats {
    /// Primary question count (the embedded pool size).
    pub questions: u64,
    /// Group tallies: group kind -> member name -> count.
    pub groups: BTreeMap<String, BTreeMap<String, u32>>,
    /// Extra whole-dataset counts folded into the lock's `counts`.
    pub counts: BTreeMap<String, u64>,
}

/// Sources one dataset end-to-end and verifies every pin against `entry`.
///
/// `cache_root` holds downloads (`target/qa-cache`), `bundle_root` receives
/// converted artifacts (`target/qa-bundle`). Returns the conversion tallies.
pub fn stage_dataset(
    name: &str,
    entry: &DatasetLock,
    cache_root: &Path,
    bundle_root: &Path,
    offline: bool,
) -> Result<StageStats> {
    match name {
        gpqa::DATASET => stage_gpqa(entry, cache_root, bundle_root, offline),
        mmlupro::DATASET => stage_mmlupro(entry, cache_root, bundle_root, offline),
        aime::DATASET => stage_aime(entry, cache_root, bundle_root, offline),
        other => bail!(
            "no sourcing pipeline is registered for dataset `{other}`; add one in \
             benchmark-qa-build before pinning it in qa.lock.yaml"
        ),
    }
}

fn stage_gpqa(
    entry: &DatasetLock,
    cache_root: &Path,
    bundle_root: &Path,
    offline: bool,
) -> Result<StageStats> {
    let converter = entry
        .converter
        .as_ref()
        .context("gpqa lock entry is missing the `converter` block")?;
    if converter.version != 1 {
        bail!(
            "gpqa lock entry pins converter version {}, but this build implements version 1",
            converter.version
        );
    }

    let cache_dir = cache_root.join(gpqa::DATASET);
    let bundle_dir = bundle_root.join(gpqa::DATASET);
    fs::create_dir_all(&cache_dir).with_context(|| format!("creating {}", cache_dir.display()))?;
    fs::create_dir_all(&bundle_dir)
        .with_context(|| format!("creating {}", bundle_dir.display()))?;

    // Layer 1: fetch + verify the archive.
    let url = gpqa::artifact_url(&entry.source, &entry.artifact)?;
    let fetched = fetch_artifact(
        &url,
        &cache_dir,
        &entry.source.revision,
        &entry.artifact.path,
        offline,
    )
    .with_context(|| format!("fetching gpqa artifact {}", entry.artifact.path))?;
    verify_sha256_and_bytes(
        &fetched.path,
        &entry.artifact.sha256,
        entry.artifact.bytes,
        &format!("gpqa artifact `{}`", entry.artifact.path),
    )?;

    // Layer 2a: decrypt the CSV, then verify it — ZipCrypto's password check
    // admits wrong passwords ~1/256 of the time, so this hash gate is
    // mandatory, not ceremonial.
    let csv_pin = gpqa::staged_pin(entry, "csv")?;
    // Same revision scoping as the archive above: the decrypted CSV is a
    // function of this revision's archive, so it cannot be shared across pins.
    let csv_path = cache_dir
        .join(&entry.source.revision)
        .join(gpqa::CSV_STAGE_NAME);
    if !staged_csv_is_current(&csv_path, &fetched.path) {
        gpqa::extract_csv(&fetched.path, gpqa::PASSWORD, &csv_path)
            .with_context(|| "decrypting gpqa dataset.zip".to_string())?;
        write_staged_marker(&csv_path, &entry.artifact.sha256)?;
    }
    verify_sha256(&csv_path, &csv_pin.sha256, "gpqa decrypted CSV")?;

    // Layer 2b: convert to JSONL and verify the output.
    let jsonl_pin = gpqa::staged_pin(entry, "jsonl")?;
    let jsonl_path = bundle_dir.join(gpqa::JSONL_STAGE_NAME);
    let stats = gpqa::convert_gpqa_csv(&csv_path, &jsonl_path, converter.shuffle_seed)
        .context("converting gpqa CSV to JSONL")?;
    verify_sha256(&jsonl_path, &jsonl_pin.sha256, "gpqa converted JSONL")?;

    Ok(StageStats {
        questions: stats.questions,
        groups: BTreeMap::from([
            ("domains".to_string(), stats.domains),
            ("subdomains".to_string(), stats.subdomains),
        ]),
        counts: BTreeMap::new(),
    })
}

/// Sources the MMLU-Pro dataset end-to-end: fetch + verify BOTH parquet splits
/// (layer 1), decode each, convert to the test-pool and validation-exemplar
/// JSONL (layer 2), and verify both outputs. Returns the tallies for the lock.
fn stage_mmlupro(
    entry: &DatasetLock,
    cache_root: &Path,
    bundle_root: &Path,
    offline: bool,
) -> Result<StageStats> {
    let converter = entry
        .converter
        .as_ref()
        .context("mmlupro lock entry is missing the `converter` block")?;
    if converter.version != 1 {
        bail!(
            "mmlupro lock entry pins converter version {}, but this build implements version 1",
            converter.version
        );
    }

    let cache_dir = cache_root.join(mmlupro::DATASET);
    let bundle_dir = bundle_root.join(mmlupro::DATASET);
    fs::create_dir_all(&cache_dir).with_context(|| format!("creating {}", cache_dir.display()))?;
    fs::create_dir_all(&bundle_dir)
        .with_context(|| format!("creating {}", bundle_dir.display()))?;

    // Layer 1: fetch + verify the test parquet (the primary artifact pin).
    let test_url = mmlupro::artifact_url(&entry.source, &entry.artifact.path)?;
    let test_fetched = fetch_artifact(
        &test_url,
        &cache_dir,
        &entry.source.revision,
        mmlupro::TEST_CACHE_NAME,
        offline,
    )
    .with_context(|| format!("fetching mmlupro test parquet {}", entry.artifact.path))?;
    verify_sha256_and_bytes(
        &test_fetched.path,
        &entry.artifact.sha256,
        entry.artifact.bytes,
        &format!("mmlupro test parquet `{}`", entry.artifact.path),
    )?;

    // Layer 1: fetch + verify the validation parquet. Its sha256 is a staged pin
    // and its byte count is pinned in `counts.validation_parquet_bytes` (the
    // frozen `StagedFile` carries no bytes field, so the byte pin lives there).
    let val_pin = mmlupro::staged_pin(entry, "validation_parquet")?;
    let val_url = mmlupro::artifact_url(&entry.source, &val_pin.path)?;
    let val_fetched = fetch_artifact(
        &val_url,
        &cache_dir,
        &entry.source.revision,
        mmlupro::VALIDATION_CACHE_NAME,
        offline,
    )
    .with_context(|| format!("fetching mmlupro validation parquet {}", val_pin.path))?;
    verify_sha256(
        &val_fetched.path,
        &val_pin.sha256,
        "mmlupro validation parquet",
    )?;
    let val_bytes = fs::metadata(&val_fetched.path)
        .with_context(|| format!("reading metadata of {}", val_fetched.path.display()))?
        .len();
    if let Some(pinned) = entry.counts.get("validation_parquet_bytes") {
        if *pinned != val_bytes {
            bail!(
                "mmlupro validation parquet byte-count drift: the lock pins {pinned} bytes, \
                 found {val_bytes}. This is drift: builds must fail and the lock is never \
                 rewritten automatically. Re-pin deliberately with `cargo run -p \
                 benchmark-qa-build --bin repin` after reviewing the upstream change."
            );
        }
    }

    // Layer 2: decode + convert BOTH splits, then verify both outputs. Both are
    // produced before either is verified so a first-pin run surfaces both staged
    // digests at once.
    let test_rows =
        mmlupro::decode_parquet(&test_fetched.path).context("decoding mmlupro test parquet")?;
    let test_jsonl_path = bundle_dir.join(mmlupro::TEST_JSONL_NAME);
    let test_stats = mmlupro::convert_test(&test_rows, &test_jsonl_path)
        .context("converting mmlupro test split")?;

    let val_rows = mmlupro::decode_parquet(&val_fetched.path)
        .context("decoding mmlupro validation parquet")?;
    let val_jsonl_path = bundle_dir.join(mmlupro::VALIDATION_JSONL_NAME);
    let val_count = mmlupro::convert_validation(&val_rows, &val_jsonl_path)
        .context("converting mmlupro validation split")?;

    let test_pin = mmlupro::staged_pin(entry, "test_jsonl")?;
    verify_sha256(&test_jsonl_path, &test_pin.sha256, "mmlupro test JSONL")?;
    let val_jsonl_pin = mmlupro::staged_pin(entry, "validation_jsonl")?;
    verify_sha256(
        &val_jsonl_path,
        &val_jsonl_pin.sha256,
        "mmlupro validation JSONL",
    )?;

    let mut groups = BTreeMap::new();
    groups.insert("categories".to_string(), test_stats.categories);
    groups.insert("sources".to_string(), test_stats.sources);
    let mut counts = BTreeMap::new();
    counts.insert("validation_questions".to_string(), val_count);
    counts.insert("validation_parquet_bytes".to_string(), val_bytes);

    Ok(StageStats {
        questions: test_stats.questions,
        groups,
        counts,
    })
}

/// Sources the AIME dataset end-to-end: fetch + verify the train parquet
/// (layer 1), decode + convert (layer 2 — the 15-row truncation exclusion,
/// part normalization, id assignment, trim policy), and verify the staged
/// JSONL. Returns the tallies for the lock (shipped/raw/excluded counts,
/// per-year and per-part coverage, the exclusion list keyed by id).
fn stage_aime(
    entry: &DatasetLock,
    cache_root: &Path,
    bundle_root: &Path,
    offline: bool,
) -> Result<StageStats> {
    let converter = entry
        .converter
        .as_ref()
        .context("aime lock entry is missing the `converter` block")?;
    if converter.version != 1 {
        bail!(
            "aime lock entry pins converter version {}, but this build implements version 1",
            converter.version
        );
    }

    let cache_dir = cache_root.join(aime::DATASET);
    let bundle_dir = bundle_root.join(aime::DATASET);
    fs::create_dir_all(&cache_dir).with_context(|| format!("creating {}", cache_dir.display()))?;
    fs::create_dir_all(&bundle_dir)
        .with_context(|| format!("creating {}", bundle_dir.display()))?;

    // Layer 1: fetch + verify the parquet (the artifact pin).
    let url = aime::artifact_url(&entry.source, &entry.artifact.path)?;
    let fetched = fetch_artifact(
        &url,
        &cache_dir,
        &entry.source.revision,
        aime::CACHE_NAME,
        offline,
    )
    .with_context(|| format!("fetching aime artifact {}", entry.artifact.path))?;
    verify_sha256_and_bytes(
        &fetched.path,
        &entry.artifact.sha256,
        entry.artifact.bytes,
        &format!("aime parquet `{}`", entry.artifact.path),
    )?;

    // Layer 2: decode + convert, then verify the staged JSONL.
    let rows = aime::decode_parquet(&fetched.path).context("decoding aime parquet")?;
    let jsonl_path = bundle_dir.join(aime::JSONL_STAGE_NAME);
    let stats = aime::convert(&rows, &jsonl_path).context("converting aime parquet to JSONL")?;
    let jsonl_pin = aime::staged_pin(entry, "jsonl")?;
    verify_sha256(&jsonl_path, &jsonl_pin.sha256, "aime converted JSONL")?;

    let mut groups = BTreeMap::new();
    groups.insert("years".to_string(), stats.years);
    groups.insert("parts".to_string(), stats.parts);
    groups.insert("excluded".to_string(), stats.excluded);
    let mut counts = BTreeMap::new();
    counts.insert("raw_rows".to_string(), stats.raw_rows);
    counts.insert("excluded_rows".to_string(), stats.excluded_rows);

    Ok(StageStats {
        questions: stats.questions,
        groups,
        counts,
    })
}

/// The decrypted CSV in the cache is reusable only when it was extracted from
/// the exact artifact now on disk (marker holds the artifact's sha256).
fn staged_csv_is_current(csv_path: &Path, zip_path: &Path) -> bool {
    if !csv_path.is_file() {
        return false;
    }
    let Ok(recorded) = fs::read_to_string(marker_path(csv_path)) else {
        return false;
    };
    match crate::verify::sha256_file(zip_path) {
        Ok(zip_sha) => recorded.trim() == zip_sha,
        Err(_) => false,
    }
}

fn marker_path(csv_path: &Path) -> std::path::PathBuf {
    let mut marker = csv_path.as_os_str().to_os_string();
    marker.push(".zipsha");
    std::path::PathBuf::from(marker)
}

fn write_staged_marker(csv_path: &Path, zip_sha256: &str) -> Result<()> {
    fs::write(marker_path(csv_path), zip_sha256)
        .with_context(|| format!("writing cache marker {}", marker_path(csv_path).display()))
}

/// Options for [`repin`].
#[derive(Debug, Clone)]
pub struct RepinOptions {
    /// Path of the lock to read and (on success) rewrite.
    pub lock_path: std::path::PathBuf,
    /// Download cache root.
    pub cache_root: std::path::PathBuf,
    /// Staging root for converted artifacts.
    pub bundle_root: std::path::PathBuf,
    /// Forbid network access (`LLM_BENCHMARK_QA_OFFLINE=1`).
    pub offline: bool,
}

/// Regenerates `qa.lock.yaml` deterministically from verified inputs.
///
/// For every pinned dataset this re-runs the full sourcing pipeline — which
/// verifies every layer-1 and layer-2 pin and fails loudly on drift — then
/// refreshes the derived tallies (`counts`, `groups`) from the verified
/// conversion and rewrites the lock. Source and artifact pins are carried
/// through unchanged; repin never fabricates a hash it has not verified.
///
/// Determinism: datasets are processed in sorted order, maps emit sorted, and
/// serialization is field-ordered — a re-run over unchanged inputs produces
/// byte-identical output.
pub fn repin(opts: &RepinOptions) -> Result<()> {
    let mut lock = QaLock::load(&opts.lock_path)?;
    lock.check_version()?;
    if lock.datasets.is_empty() {
        bail!(
            "{} pins no datasets; nothing to repin",
            opts.lock_path.display()
        );
    }

    let names: Vec<String> = lock.datasets.keys().cloned().collect();
    for name in &names {
        // Clone the entry so the pipeline can run while `lock` stays borrowed
        // for the tally refresh.
        let entry = lock
            .datasets
            .get(name)
            .with_context(|| format!("dataset `{name}` disappeared mid-repin"))?
            .clone();
        let stats = stage_dataset(
            name,
            &entry,
            &opts.cache_root,
            &opts.bundle_root,
            opts.offline,
        )
        .with_context(|| format!("sourcing dataset `{name}`"))?;

        let record = lock
            .datasets
            .get_mut(name)
            .with_context(|| format!("dataset `{name}` disappeared mid-repin"))?;
        record
            .counts
            .insert("questions".to_string(), stats.questions);
        for (key, value) in stats.counts {
            record.counts.insert(key, value);
        }
        for (kind, members) in stats.groups {
            record.groups.insert(kind, members);
        }
    }

    lock.save(&opts.lock_path)?;
    // Touch the version guard once more on the written form: a lock we just
    // wrote is by construction current.
    let _ = LOCK_VERSION;
    Ok(())
}
