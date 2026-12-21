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

use std::fs;
use std::path::Path;

use anyhow::{bail, Context, Result};

use crate::download::fetch_artifact;
use crate::gpqa::{self, GpqaStats};
use crate::lock::{DatasetLock, QaLock, LOCK_VERSION};
use crate::verify::{verify_sha256, verify_sha256_and_bytes};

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
) -> Result<GpqaStats> {
    match name {
        gpqa::DATASET => stage_gpqa(entry, cache_root, bundle_root, offline),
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
) -> Result<GpqaStats> {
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
    let fetched = fetch_artifact(&url, &cache_dir, &entry.artifact.path, offline)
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
    let csv_path = cache_dir.join(gpqa::CSV_STAGE_NAME);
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

    Ok(stats)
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
        record.groups.insert("domains".to_string(), stats.domains);
        record
            .groups
            .insert("subdomains".to_string(), stats.subdomains);
    }

    lock.save(&opts.lock_path)?;
    // Touch the version guard once more on the written form: a lock we just
    // wrote is by construction current.
    let _ = LOCK_VERSION;
    Ok(())
}
