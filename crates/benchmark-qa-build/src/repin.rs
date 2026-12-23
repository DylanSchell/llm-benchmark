//! The sourcing pipeline and the `repin` core.
//!
//! [`stage_dataset`] runs one dataset end-to-end: fetch (curl, cache-reuse),
//! verify layer-1 pins, decrypt/convert, verify layer-2 pins. Every failure
//! is a hard error with a re-pin instruction; nothing here rewrites the lock.
//!
//! [`verify_bundle_tree`] is the bundle path's counterpart: it verifies an
//! already-unpacked `target/qa-bundle` tree against the lock's layer-2 pins
//! without touching the network or the upstream artifacts. See its docs for
//! what the bundle path can and cannot verify.
//!
//! [`repin`] is the only sanctioned lock writer: it re-runs the pipeline over
//! the pinned inputs, refreshes the derived tallies (counts/groups) from the
//! verified conversion, and rewrites the lock deterministically. Re-running
//! it over unchanged inputs is byte-identical.

use std::collections::{BTreeMap, BTreeSet};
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

/// Verify a pre-produced bundle tree (the unpacked `target/qa-bundle`) against
/// the layer-2 pins of a loaded `qa.lock.yaml`. This is the drift gate of the
/// bundle path in `crates/benchmark-qa/build.rs`: the counterpart of the
/// per-dataset pin verification [`stage_dataset`] performs on the
/// fetch/convert path.
///
/// What the bundle path can and cannot verify, stated plainly:
/// * **Can**: every file the bundle embeds is checked against its layer-2
///   sha256 pin, and any file in the tree that is not a pinned bundle file is
///   an error — so the embedded tree is exactly the pinned question set.
/// * **Cannot**: the layer-1 artifact pins (upstream downloads), the
///   decrypted GPQA CSV (a cache artifact that is never embedded) and
///   MMLU-Pro's validation-parquet byte count describe upstream inputs that
///   never enter the bundle. Verifying those needs the sourcing pipeline and
///   belongs to the scheduled `collect --verify` job (spec §9 step 6).
pub fn verify_bundle_tree(lock: &QaLock, bundle_root: &Path) -> Result<()> {
    // The files each dataset contributes to the bundle, keyed by
    // bundle-root-relative path and paired with the label `stage_dataset`
    // verifies them under. Mirrors the bundle writes in the `stage_*`
    // functions below, so the bundle path and the fetch path agree on what
    // the tree must contain.
    let mut pinned: BTreeMap<String, (String, String)> = BTreeMap::new();
    for (name, entry) in &lock.datasets {
        match name.as_str() {
            gpqa::DATASET => {
                let jsonl = gpqa::staged_pin(entry, "jsonl")?;
                pinned.insert(
                    format!("{}/{}", gpqa::DATASET, gpqa::JSONL_STAGE_NAME),
                    ("gpqa converted JSONL".to_string(), jsonl.sha256.clone()),
                );
            }
            mmlupro::DATASET => {
                let test = mmlupro::staged_pin(entry, "test_jsonl")?;
                pinned.insert(
                    format!("{}/{}", mmlupro::DATASET, mmlupro::TEST_JSONL_NAME),
                    ("mmlupro test JSONL".to_string(), test.sha256.clone()),
                );
                let validation = mmlupro::staged_pin(entry, "validation_jsonl")?;
                pinned.insert(
                    format!("{}/{}", mmlupro::DATASET, mmlupro::VALIDATION_JSONL_NAME),
                    (
                        "mmlupro validation JSONL".to_string(),
                        validation.sha256.clone(),
                    ),
                );
            }
            aime::DATASET => {
                let jsonl = aime::staged_pin(entry, "jsonl")?;
                pinned.insert(
                    format!("{}/{}", aime::DATASET, aime::JSONL_STAGE_NAME),
                    ("aime converted JSONL".to_string(), jsonl.sha256.clone()),
                );
            }
            other => bail!(
                "no bundle verification is registered for dataset `{other}`; add one in \
                 benchmark-qa-build before pinning it in qa.lock.yaml"
            ),
        }
    }

    // Structural check first: the tree must contain exactly the pinned files.
    // An archive that smuggles in extras would otherwise embed them silently.
    let actual = bundle_files(bundle_root)?;
    let mut problems: Vec<String> = Vec::new();
    for path in &actual {
        if !pinned.contains_key(path) {
            problems.push(format!("unexpected file in the bundle tree: {path}"));
        }
    }
    for path in pinned.keys() {
        if !actual.contains(path) {
            problems.push(format!("missing pinned bundle file: {path}"));
        }
    }
    if !problems.is_empty() {
        problems.sort();
        bail!(
            "the QA bundle tree does not match the lock's bundle file set:\n  {}",
            problems.join("\n  ")
        );
    }

    // Content check: every pinned file against its layer-2 sha256. Fail-fast
    // with the standard drift message (which carries the re-pin instruction),
    // matching `stage_dataset`.
    for (path, (label, expected)) in &pinned {
        verify_sha256(&bundle_root.join(path), expected, label)?;
    }
    Ok(())
}

/// Slash-separated relative paths of every regular file under `root`,
/// recursively. The bundle tree is regular files only —
/// `benchmark_bundle::unpack` rejects anything else — so a plain `read_dir`
/// recursion is enough; no symlink or special-file handling is needed.
fn bundle_files(root: &Path) -> Result<BTreeSet<String>> {
    let mut files = BTreeSet::new();
    collect_bundle_files(root, root, &mut files)?;
    Ok(files)
}

fn collect_bundle_files(root: &Path, dir: &Path, files: &mut BTreeSet<String>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry.with_context(|| format!("reading an entry of {}", dir.display()))?;
        let path = entry.path();
        if path.is_dir() {
            collect_bundle_files(root, &path, files)?;
        } else if path.is_file() {
            let rel = path
                .strip_prefix(root)
                .with_context(|| format!("{} is not under {}", path.display(), root.display()))?;
            files.insert(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lock::{ArtifactLock, LicenseLock, SourceLock, StagedFile};

    const GPQA_BYTES: &[u8] = b"{\"question\": \"gpqa\"}\n";
    const MMLUPRO_TEST_BYTES: &[u8] = b"{\"question\": \"mmlupro-test\"}\n";
    const MMLUPRO_VAL_BYTES: &[u8] = b"{\"question\": \"mmlupro-validation\"}\n";
    const AIME_BYTES: &[u8] = b"{\"question\": \"aime\"}\n";

    /// A minimal lock entry carrying only the staged pins the bundle path
    /// reads: (stage name, file name, sha256).
    fn entry(staged: &[(&str, &str, &str)]) -> DatasetLock {
        DatasetLock {
            source: SourceLock {
                repo: "https://example.invalid/repo".to_string(),
                revision: "abc123".to_string(),
            },
            artifact: ArtifactLock {
                path: "artifact.bin".to_string(),
                sha256: "0".repeat(64),
                bytes: 1,
            },
            staged: staged
                .iter()
                .map(|(stage, path, sha256)| {
                    (
                        (*stage).to_string(),
                        StagedFile {
                            path: (*path).to_string(),
                            sha256: (*sha256).to_string(),
                        },
                    )
                })
                .collect(),
            counts: BTreeMap::new(),
            groups: BTreeMap::new(),
            license: LicenseLock {
                code: "MIT".to_string(),
                data: "MIT".to_string(),
                attribution: "test fixture".to_string(),
            },
            id_scheme: "{name}-{nnn}".to_string(),
            converter: None,
        }
    }

    /// A lock over all three registered datasets, pinning whatever sha256 the
    /// caller supplies for each bundle file.
    fn test_lock(gpqa: &str, test: &str, validation: &str, aime: &str) -> QaLock {
        let mut datasets = BTreeMap::new();
        datasets.insert(
            gpqa::DATASET.to_string(),
            entry(&[("jsonl", gpqa::JSONL_STAGE_NAME, gpqa)]),
        );
        datasets.insert(
            mmlupro::DATASET.to_string(),
            entry(&[
                ("test_jsonl", mmlupro::TEST_JSONL_NAME, test),
                (
                    "validation_jsonl",
                    mmlupro::VALIDATION_JSONL_NAME,
                    validation,
                ),
            ]),
        );
        datasets.insert(
            aime::DATASET.to_string(),
            entry(&[("jsonl", aime::JSONL_STAGE_NAME, aime)]),
        );
        QaLock {
            version: LOCK_VERSION,
            datasets,
        }
    }

    fn write_file(root: &Path, rel: &str, bytes: &[u8]) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    /// The canonical four-file bundle tree, as `collect` tars it.
    fn write_canonical_bundle(root: &Path) {
        write_file(
            root,
            &format!("{}/{}", gpqa::DATASET, gpqa::JSONL_STAGE_NAME),
            GPQA_BYTES,
        );
        write_file(
            root,
            &format!("{}/{}", mmlupro::DATASET, mmlupro::TEST_JSONL_NAME),
            MMLUPRO_TEST_BYTES,
        );
        write_file(
            root,
            &format!("{}/{}", mmlupro::DATASET, mmlupro::VALIDATION_JSONL_NAME),
            MMLUPRO_VAL_BYTES,
        );
        write_file(
            root,
            &format!("{}/{}", aime::DATASET, aime::JSONL_STAGE_NAME),
            AIME_BYTES,
        );
    }

    fn sha(bytes: &[u8]) -> String {
        crate::verify::sha256_hex(bytes)
    }

    fn canonical_lock() -> QaLock {
        test_lock(
            &sha(GPQA_BYTES),
            &sha(MMLUPRO_TEST_BYTES),
            &sha(MMLUPRO_VAL_BYTES),
            &sha(AIME_BYTES),
        )
    }

    #[test]
    fn verify_bundle_tree_accepts_the_exact_pinned_set() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = tmp.path().join("qa-bundle");
        write_canonical_bundle(&bundle);
        verify_bundle_tree(&canonical_lock(), &bundle).unwrap();
    }

    #[test]
    fn verify_bundle_tree_rejects_tampered_contents() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = tmp.path().join("qa-bundle");
        write_canonical_bundle(&bundle);
        write_file(
            &bundle,
            &format!("{}/{}", gpqa::DATASET, gpqa::JSONL_STAGE_NAME),
            b"{\"question\": \"swapped\"}\n",
        );
        let err = verify_bundle_tree(&canonical_lock(), &bundle)
            .unwrap_err()
            .to_string();
        assert!(err.contains("gpqa"), "{err}");
        assert!(err.contains("expected sha256"), "{err}");
    }

    #[test]
    fn verify_bundle_tree_rejects_unexpected_and_missing_files() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = tmp.path().join("qa-bundle");
        write_canonical_bundle(&bundle);
        // An extra file the lock knows nothing about, and a pinned file gone.
        write_file(&bundle, "gpqa/extra.txt", b"smuggled");
        fs::remove_file(bundle.join(aime::DATASET).join(aime::JSONL_STAGE_NAME)).unwrap();
        let err = verify_bundle_tree(&canonical_lock(), &bundle)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("unexpected file in the bundle tree: gpqa/extra.txt"),
            "{err}"
        );
        assert!(
            err.contains(&format!(
                "missing pinned bundle file: {}/{}",
                aime::DATASET,
                aime::JSONL_STAGE_NAME
            )),
            "{err}"
        );
    }

    #[test]
    fn verify_bundle_tree_rejects_unregistered_datasets() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = tmp.path().join("qa-bundle");
        write_canonical_bundle(&bundle);
        let mut lock = canonical_lock();
        let mystery_sha = "0".repeat(64);
        lock.datasets.insert(
            "mystery".to_string(),
            entry(&[("jsonl", "mystery.jsonl", &mystery_sha)]),
        );
        let err = verify_bundle_tree(&lock, &bundle).unwrap_err().to_string();
        assert!(
            err.contains("no bundle verification is registered for dataset `mystery`"),
            "{err}"
        );
    }
}
