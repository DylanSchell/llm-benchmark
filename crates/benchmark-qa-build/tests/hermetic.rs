//! Hermetic, fixture-based tests for the QA sourcing machinery.
//!
//! Nothing here touches the network: archives are synthesized with the `zip`
//! crate (ZipCrypto, via its documented `unstable::write` API), CSVs are
//! synthetic fixtures modelled on the pinned GPQA shape, and every run uses
//! `offline = true` with a pre-populated cache.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow_array::builder::{Int64Builder, ListBuilder, StringBuilder};
use arrow_array::{ArrayRef, Int64Array, RecordBatch, StringArray};
use benchmark_qa_build::aime::{self, EXCLUSIONS as AIME_EXCLUSIONS};
use benchmark_qa_build::download::fetch_artifact;
use benchmark_qa_build::gpqa::{self, convert_gpqa_csv, slugify};
use benchmark_qa_build::lock::{
    ArtifactLock, ConverterLock, DatasetLock, LicenseLock, QaLock, SourceLock, StagedFile,
};
use benchmark_qa_build::mmlupro::{self, MmluProRawRow};
use benchmark_qa_build::repin::{repin, stage_dataset, RepinOptions};
use benchmark_qa_build::verify::{sha256_file, sha256_hex, verify_sha256};
use parquet::arrow::arrow_writer::ArrowWriter;
use zip::unstable::write::FileOptionsExt;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

/// The constant seed the lock pins for the frozen choice shuffle.
const SEED: u64 = 20261221;

/// The revision every fixture lock pins.
///
/// Cache entries are scoped by revision (`cache/<dataset>/<revision>/<file>`),
/// so the fixtures have to plant their artifacts under the same revision their
/// lock declares — otherwise a fixture silently tests a cache miss.
const FIXTURE_REVISION: &str = "0123456789abcdef0123456789abcdef01234567";

// =============================================================================
// Fixture construction
// =============================================================================

/// RFC-4180-quote one CSV field.
fn q(field: &str) -> String {
    if field.contains([',', '"', '\n']) {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_string()
    }
}

/// A synthetic GPQA-shaped CSV: 78 columns, FINAL answer block at 7–11 and
/// 14, `Record ID` at 0 and `High-level domain` at 13. Modelled on the pinned
/// facts: embedded newlines, a repeated distractor, raw LaTeX, non-ASCII.
fn fixture_csv() -> Vec<u8> {
    let mut header = vec![String::new(); 78];
    header[0] = "Record ID".into();
    header[7] = "Question".into();
    header[8] = "Correct Answer".into();
    header[9] = "Incorrect Answer 1".into();
    header[10] = "Incorrect Answer 2".into();
    header[11] = "Incorrect Answer 3".into();
    header[13] = "High-level domain".into();
    header[14] = "Subdomain".into();

    let row = |id: &str, domain: &str, subdomain: &str, question: &str, answers: [&str; 4]| {
        let mut row = vec![String::new(); 78];
        row[0] = id.into();
        row[7] = question.into();
        row[8] = answers[0].into();
        row[9] = answers[1].into();
        row[10] = answers[2].into();
        row[11] = answers[3].into();
        row[13] = domain.into();
        row[14] = subdomain.into();
        row
    };

    let mut text = String::new();
    text.push_str(&header.iter().map(|h| q(h)).collect::<Vec<_>>().join(","));
    text.push('\n');
    let rows = [
        row(
            "rec000000000001",
            "Chemistry",
            "Organic Chemistry",
            "Which of the following\nspans two lines in the source export?",
            ["Diethyl ether", "Diethyl ester", "Acetone", "Butanal"],
        ),
        row(
            "rec000000000002",
            "Chemistry",
            "Organic Chemistry",
            "The Arrhenius expression $k = A\\,e^{-E_a/RT}$ implies which behaviour?",
            [
                "Rate rises with temperature",
                "Rate falls with temperature",
                "Rate is temperature-independent",
                "Rate is temperature-independent", // repeated distractor: must PASS the presence gate
            ],
        ),
        row(
            "rec000000000003",
            "Chemistry",
            "Physical Chemistry",
            "What is the gas constant R, in J/(mol·K)?",
            ["8.314", "0.0821", "22.4", "6.022"],
        ),
        row(
            "rec000000000004",
            "Physics",
            "Quantum Mechanics",
            "Heisenberg's principle limits simultaneous knowledge of which pair?",
            [
                "Position and momentum",
                "Mass and charge",
                "Spin and isospin",
                "Colour and flavour",
            ],
        ),
        row(
            "rec000000000005",
            "Biology",
            "Biochemistry",
            "Which enzyme, in vitro, unwinds the double helix using ATP?",
            ["Helicase", "Polymerase", "Ligase", "Kinase"],
        ),
    ];
    for values in rows {
        text.push_str(&values.iter().map(|v| q(v)).collect::<Vec<_>>().join(","));
        text.push('\n');
    }
    text.into_bytes()
}

/// Synthesize a ZipCrypto-encrypted `dataset.zip` whose only entry is the
/// fixture CSV at `dataset/gpqa_diamond.csv` — the upstream archive's shape.
fn write_fixture_zip(path: &Path, csv: &[u8]) {
    let file = fs::File::create(path).unwrap();
    let mut writer = ZipWriter::new(file);
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .with_deprecated_encryption(gpqa::PASSWORD)
        .unwrap();
    writer.start_file(gpqa::CSV_ENTRY, options).unwrap();
    writer.write_all(csv).unwrap();
    writer.finish().unwrap();
}

/// A complete sourcing fixture: encrypted zip sitting in the cache, a lock
/// whose pins all match, and the derived tallies.
struct Fixture {
    _tmp: tempfile::TempDir,
    csv: Vec<u8>,
    cache_root: PathBuf,
    bundle_root: PathBuf,
    lock_path: PathBuf,
    lock: QaLock,
}

fn fixture(seed: u64) -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let csv = fixture_csv();

    let cache_root = tmp.path().join("cache");
    let bundle_root = tmp.path().join("bundle");
    let cache_dir = cache_root.join(gpqa::DATASET).join(FIXTURE_REVISION);
    fs::create_dir_all(&cache_dir).unwrap();
    let zip_path = cache_dir.join("dataset.zip");
    write_fixture_zip(&zip_path, &csv);

    // Derive the layer-2 pins with the real converter, so the fixture lock is
    // exactly what a verified pipeline would produce.
    let scratch = tmp.path().join("scratch");
    fs::create_dir_all(&scratch).unwrap();
    let csv_file = scratch.join(gpqa::CSV_STAGE_NAME);
    fs::write(&csv_file, &csv).unwrap();
    let jsonl_file = scratch.join(gpqa::JSONL_STAGE_NAME);
    let stats = convert_gpqa_csv(&csv_file, &jsonl_file, seed).unwrap();
    let jsonl = fs::read(&jsonl_file).unwrap();

    let lock = QaLock {
        version: benchmark_qa_build::lock::LOCK_VERSION,
        datasets: BTreeMap::from([(
            gpqa::DATASET.to_string(),
            DatasetLock {
                source: SourceLock {
                    repo: gpqa::REPO.to_string(),
                    revision: FIXTURE_REVISION.to_string(),
                },
                artifact: ArtifactLock {
                    path: "dataset.zip".to_string(),
                    sha256: sha256_file(&zip_path).unwrap(),
                    bytes: fs::metadata(&zip_path).unwrap().len(),
                },
                staged: BTreeMap::from([
                    (
                        "csv".to_string(),
                        StagedFile {
                            path: gpqa::CSV_STAGE_NAME.to_string(),
                            sha256: sha256_hex(&csv),
                        },
                    ),
                    (
                        "jsonl".to_string(),
                        StagedFile {
                            path: gpqa::JSONL_STAGE_NAME.to_string(),
                            sha256: sha256_hex(&jsonl),
                        },
                    ),
                ]),
                counts: BTreeMap::from([("questions".to_string(), stats.questions)]),
                groups: BTreeMap::from([
                    ("domains".to_string(), stats.domains),
                    ("subdomains".to_string(), stats.subdomains),
                ]),
                license: LicenseLock {
                    code: "MIT".to_string(),
                    data: "CC-BY-4.0".to_string(),
                    attribution: "GPQA (c) by Irving David Rein".to_string(),
                },
                id_scheme: "{subdomain-slug}-{nnn}".to_string(),
                converter: Some(ConverterLock {
                    version: 1,
                    shuffle_seed: seed,
                }),
            },
        )]),
    };

    let lock_path = tmp.path().join("qa.lock.yaml");
    fs::write(&lock_path, lock.to_yaml().unwrap()).unwrap();

    Fixture {
        _tmp: tmp,
        csv,
        cache_root,
        bundle_root,
        lock_path,
        lock,
    }
}

fn repin_opts(fx: &Fixture) -> RepinOptions {
    RepinOptions {
        lock_path: fx.lock_path.clone(),
        cache_root: fx.cache_root.clone(),
        bundle_root: fx.bundle_root.clone(),
        offline: true,
    }
}

fn jsonl_records(path: &Path) -> Vec<serde_json::Value> {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

// =============================================================================
// Lock model
// =============================================================================

#[test]
fn lock_fixture_round_trips_and_serializes_deterministically() {
    // A second dataset without a converter block proves the per-dataset
    // record shape accommodates later stages (MMLU-Pro, AIME) unchanged.
    let yaml = "\
version: 1
datasets:
  gpqa:
    source: {repo: https://github.com/idavidrein/gpqa, revision: abc123}
    artifact: {path: dataset.zip, sha256: \"aa11\", bytes: 100}
    staged:
      csv: {path: gpqa_diamond.csv, sha256: \"bb22\"}
      jsonl: {path: gpqa.jsonl, sha256: \"cc33\"}
    counts: {questions: 198}
    groups:
      domains: {Chemistry: 93, Physics: 86}
    license: {code: MIT, data: CC-BY-4.0, attribution: GPQA}
    id_scheme: \"{subdomain-slug}-{nnn}\"
    converter: {version: 1, shuffle_seed: 20261221}
  mmlu_pro:
    source: {repo: https://github.com/TIGER-AI-Lab/MMLU-Pro, revision: def456}
    artifact: {path: data.zip, sha256: \"dd44\", bytes: 200}
    staged:
      jsonl: {path: mmlu_pro.jsonl, sha256: \"ee55\"}
    counts: {questions: 12032}
    groups: {}
    license: {code: MIT, data: CC-BY-4.0, attribution: MMLU-Pro}
    id_scheme: \"{subject}-{nnn}\"
";
    let parsed = QaLock::parse(yaml).unwrap();
    assert_eq!(parsed.version, 1);
    assert_eq!(parsed.datasets.len(), 2);
    assert!(parsed.datasets["mmlu_pro"].converter.is_none());
    assert_eq!(parsed.datasets["gpqa"].counts["questions"], 198);
    assert_eq!(parsed.datasets["gpqa"].groups["domains"]["Chemistry"], 93);

    let first = parsed.to_yaml().unwrap();
    let second = parsed.to_yaml().unwrap();
    assert_eq!(first, second, "serialization must be byte-stable");

    let reparsed = QaLock::parse(&first).unwrap();
    assert_eq!(reparsed, parsed, "round trip must preserve the document");
    assert_eq!(reparsed.to_yaml().unwrap(), first);
}

// =============================================================================
// Hash verification
// =============================================================================

#[test]
fn sha256_verify_passes_on_match() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("artifact.bin");
    fs::write(&file, b"gpqa fixture bytes").unwrap();
    let expected = sha256_hex(b"gpqa fixture bytes");
    verify_sha256(&file, &expected, "test artifact").unwrap();
}

#[test]
fn sha256_verify_fails_with_repin_instruction_on_mismatch() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("artifact.bin");
    fs::write(&file, b"gpqa fixture bytes").unwrap();
    let wrong = sha256_hex(b"different bytes");
    let err = verify_sha256(&file, &wrong, "test artifact").unwrap_err();
    let message = err.to_string();
    assert!(
        message.contains("repin"),
        "must carry a re-pin instruction: {message}"
    );
    assert!(
        message.contains(&wrong),
        "must name the expected hash: {message}"
    );
    assert!(
        message.contains(&sha256_hex(b"gpqa fixture bytes")),
        "must name the found hash: {message}"
    );
}

// =============================================================================
// Fail-on-drift: the tamper gate
// =============================================================================

#[test]
fn tampered_artifact_hash_fails_and_leaves_lock_untouched() {
    let fx = fixture(SEED);

    // Tamper with the artifact pin: one hex digit flipped.
    let mut tampered = fx.lock.clone();
    let sha = &mut tampered.datasets.get_mut("gpqa").unwrap().artifact.sha256;
    let flipped = if sha.starts_with('0') { '1' } else { '0' };
    sha.replace_range(0..1, &flipped.to_string());
    fs::write(&fx.lock_path, tampered.to_yaml().unwrap()).unwrap();
    let tampered_bytes = fs::read(&fx.lock_path).unwrap();

    let err = repin(&repin_opts(&fx)).unwrap_err();
    let message = format!("{err:#}");
    assert!(
        message.contains("repin"),
        "tamper must fail with a re-pin instruction: {message}"
    );
    assert!(
        message.contains("expected sha256"),
        "tamper must report the digests: {message}"
    );
    assert_eq!(
        fs::read(&fx.lock_path).unwrap(),
        tampered_bytes,
        "a failed verification must never rewrite the lock"
    );
}

#[test]
fn wrong_password_extraction_is_caught_by_post_decryption_hash() {
    // ZipCrypto's password check admits wrong passwords ~1/256 of the time,
    // so a wrong password either errors outright or yields garbage — and the
    // garbage MUST fail the sha256 gate. This is why post-decryption
    // verification is mandatory.
    let fx = fixture(SEED);
    let zip_path = fx
        .cache_root
        .join(gpqa::DATASET)
        .join(FIXTURE_REVISION)
        .join("dataset.zip");
    let out = fx._tmp.path().join("wrong.csv");

    let extraction = gpqa::extract_csv(&zip_path, b"not-the-password", &out);
    match extraction {
        Err(_) => {} // wrong password rejected outright: fine
        Ok(()) => {
            // Decryption "succeeded" — the hash gate must still reject it.
            let err = verify_sha256(&out, &sha256_hex(&fx.csv), "gpqa decrypted CSV")
                .expect_err("garbage from a wrong password must fail the hash gate");
            assert!(err.to_string().contains("repin"));
        }
    }
}

// =============================================================================
// GPQA converter
// =============================================================================

#[test]
fn gpqa_converter_maps_columns_validates_and_shuffles() {
    let tmp = tempfile::tempdir().unwrap();
    let csv_path = tmp.path().join("gpqa_diamond.csv");
    fs::write(&csv_path, fixture_csv()).unwrap();
    let jsonl_path = tmp.path().join("gpqa.jsonl");

    let stats = convert_gpqa_csv(&csv_path, &jsonl_path, SEED).unwrap();
    assert_eq!(stats.questions, 5);
    assert_eq!(stats.domains["Chemistry"], 3);
    assert_eq!(stats.domains["Physics"], 1);
    assert_eq!(stats.domains["Biology"], 1);
    assert_eq!(stats.subdomains["Organic Chemistry"], 2);
    assert_eq!(stats.subdomains["Physical Chemistry"], 1);

    let records = jsonl_records(&jsonl_path);
    assert_eq!(records.len(), 5);

    // Ids: `{subdomain-slug}-{nnn}`, per-subdomain counters in Record-ID order.
    let ids: Vec<&str> = records.iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(
        ids,
        [
            "organic_chemistry-001",
            "organic_chemistry-002",
            "physical_chemistry-001",
            "quantum_mechanics-001",
            "biochemistry-001",
        ]
    );

    for (i, record) in records.iter().enumerate() {
        let choices = record["choices"].as_array().unwrap();
        assert_eq!(choices.len(), 4, "record {i} must have four choices");
        let answer = record["answer"].as_u64().unwrap();
        assert!(answer < 4, "record {i}: answer index out of range");
        // The recorded answer index must point at the correct choice text.
        let expected_correct = match i {
            0 => "Diethyl ether",
            1 => "Rate rises with temperature",
            2 => "8.314",
            3 => "Position and momentum",
            _ => "Helicase",
        };
        assert_eq!(
            choices[answer as usize].as_str().unwrap(),
            expected_correct,
            "record {i}: answer index must select the correct choice"
        );
    }

    // Embedded newline survives verbatim (proper CSV parsing, not line-split).
    assert_eq!(
        records[0]["question"].as_str().unwrap(),
        "Which of the following\nspans two lines in the source export?"
    );
    // Raw LaTeX and non-ASCII survive verbatim.
    assert!(records[1]["question"]
        .as_str()
        .unwrap()
        .contains("$k = A\\,e^{-E_a/RT}$"));
    assert!(records[2]["question"].as_str().unwrap().contains("·"));

    // The repeated-distractor row passes the PRESENCE gate: the duplicated
    // text appears twice among the choices.
    let dup: Vec<&str> = records[1]["choices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_str().unwrap())
        .collect();
    assert_eq!(
        dup.iter()
            .filter(|c| **c == "Rate is temperature-independent")
            .count(),
        2,
        "duplicate distractors must pass the presence gate, not be rejected"
    );

    // Frozen shuffle: the raw CSV always has the correct answer first; the
    // seeded shuffle must not leave every question on A.
    assert!(
        records.iter().any(|r| r["answer"].as_u64().unwrap() != 0),
        "the frozen shuffle must break the raw CSV's deterministic A-order"
    );
}

#[test]
fn gpqa_converter_is_deterministic_and_seed_sensitive() {
    let tmp = tempfile::tempdir().unwrap();
    let csv_path = tmp.path().join("gpqa_diamond.csv");
    fs::write(&csv_path, fixture_csv()).unwrap();

    let run = |seed: u64, name: &str| {
        let out = tmp.path().join(name);
        convert_gpqa_csv(&csv_path, &out, seed).unwrap();
        fs::read(&out).unwrap()
    };

    let first = run(SEED, "first.jsonl");
    let second = run(SEED, "second.jsonl");
    assert_eq!(
        first, second,
        "the same seed must produce byte-identical JSONL"
    );

    let other = run(SEED + 1, "other.jsonl");
    assert_ne!(
        first, other,
        "a different seed must change the shuffle (choice order or answer index)"
    );
}

/// Frozen-shuffle determinism at the seed `qa.lock.yaml` pins for gpqa
/// (`shuffle_seed: 20261221`), Task 7's pin gate: re-running the converter
/// reproduces byte-identical JSONL, and the shuffle BREAKS the raw CSV's
/// fixed position — the correct answer is the first FINAL answer field
/// pre-shuffle (198/198 upstream), so post-shuffle the recorded answer
/// indices must vary; an all-zero column would be the deterministic A-bias
/// the shuffle exists to prevent. The recorded index must also always point
/// at the question's correct choice (the shuffle never loses it).
#[test]
fn frozen_shuffle_at_the_pinned_seed_is_byte_stable_and_breaks_position_zero() {
    const PINNED_SEED: u64 = 20261221; // the seed qa.lock.yaml pins for gpqa
    let tmp = tempfile::tempdir().unwrap();
    let csv_path = tmp.path().join("gpqa_diamond.csv");
    fs::write(&csv_path, fixture_csv()).unwrap();

    let run = |name: &str| {
        let out = tmp.path().join(name);
        convert_gpqa_csv(&csv_path, &out, PINNED_SEED).unwrap();
        fs::read(&out).unwrap()
    };
    let first = run("run-1.jsonl");
    let second = run("run-2.jsonl");
    let third = run("run-3.jsonl");
    assert_eq!(
        first, second,
        "re-running the converter with the pinned seed must reproduce identical JSONL bytes"
    );
    assert_eq!(second, third, "three runs, one byte-stable output");

    let records = jsonl_records(&tmp.path().join("run-1.jsonl"));
    let answers: Vec<u64> = records
        .iter()
        .map(|r| r["answer"].as_u64().unwrap())
        .collect();
    assert!(
        answers.iter().any(|&a| a != 0),
        "the shuffle must break the pre-shuffle fixed position: no answer may \
         sit at index 0 in every question, got {answers:?}"
    );

    // The recorded index must always point at the fixture's correct answer
    // for that question (question -> correct, from `fixture_csv`).
    let correct_by_question: std::collections::HashMap<&str, &str> = [
        (
            "Which of the following\nspans two lines in the source export?",
            "Diethyl ether",
        ),
        (
            r"The Arrhenius expression $k = A\,e^{-E_a/RT}$ implies which behaviour?",
            "Rate rises with temperature",
        ),
        ("What is the gas constant R, in J/(mol·K)?", "8.314"),
        (
            "Heisenberg's principle limits simultaneous knowledge of which pair?",
            "Position and momentum",
        ),
        (
            "Which enzyme, in vitro, unwinds the double helix using ATP?",
            "Helicase",
        ),
    ]
    .into_iter()
    .collect();
    for record in &records {
        let question = record["question"].as_str().unwrap();
        let correct = correct_by_question[question];
        let choices = record["choices"].as_array().unwrap();
        let answer = record["answer"].as_u64().unwrap() as usize;
        assert_eq!(
            choices[answer].as_str().unwrap(),
            correct,
            "the recorded answer index must point at the correct choice"
        );
    }
}

#[test]
fn gpqa_rejects_empty_answer_field() {
    let tmp = tempfile::tempdir().unwrap();
    let csv_path = tmp.path().join("gpqa_diamond.csv");
    // Blank the first incorrect-answer field of the Physics row (unique
    // substring, no quoting/line-structure involved).
    let text = String::from_utf8(fixture_csv()).unwrap();
    let broken = text.replace(",Mass and charge,", ",,");
    assert_ne!(broken, text, "fixture must contain the target distractor");
    fs::write(&csv_path, broken).unwrap();

    let jsonl_path = tmp.path().join("gpqa.jsonl");
    let err = convert_gpqa_csv(&csv_path, &jsonl_path, SEED).unwrap_err();
    let message = format!("{err:#}");
    assert!(
        message.contains("incorrect answer 1") && message.contains("empty"),
        "must name the offending field: {message}"
    );
}

#[test]
fn gpqa_rejects_wrong_column_count() {
    let tmp = tempfile::tempdir().unwrap();
    let csv_path = tmp.path().join("gpqa_diamond.csv");
    fs::write(&csv_path, b"a,b,c\n1,2,3\n").unwrap();
    let jsonl_path = tmp.path().join("gpqa.jsonl");
    let err = convert_gpqa_csv(&csv_path, &jsonl_path, SEED).unwrap_err();
    assert!(
        format!("{err:#}").contains("78"),
        "must report the expected column count: {err:#}"
    );
}

#[test]
fn slugify_lowercases_and_collapses_runs() {
    assert_eq!(slugify("Organic Chemistry"), "organic_chemistry");
    assert_eq!(slugify("Physical Chemistry"), "physical_chemistry");
    assert_eq!(slugify("Quantum   Mechanics!!"), "quantum_mechanics");
    assert_eq!(slugify("--Biochemistry--"), "biochemistry");
}

// =============================================================================
// repin determinism
// =============================================================================

#[test]
fn repin_is_deterministic_and_byte_stable() {
    let fx = fixture(SEED);

    repin(&repin_opts(&fx)).unwrap();
    let after_first = fs::read(&fx.lock_path).unwrap();
    repin(&repin_opts(&fx)).unwrap();
    let after_second = fs::read(&fx.lock_path).unwrap();

    assert_eq!(
        after_first, after_second,
        "repin over unchanged inputs must be byte-identical"
    );
    // Pins are carried through and derived tallies recomputed to the same
    // values, so the document round-trips to itself.
    assert_eq!(
        QaLock::parse(std::str::from_utf8(&after_first).unwrap()).unwrap(),
        fx.lock,
        "repin must preserve pins and recompute identical tallies"
    );

    // The converted artifact landed in the bundle and matches its pin.
    let jsonl = fx
        .bundle_root
        .join(gpqa::DATASET)
        .join(gpqa::JSONL_STAGE_NAME);
    verify_sha256(
        &jsonl,
        &fx.lock.datasets["gpqa"].staged["jsonl"].sha256,
        "gpqa converted JSONL",
    )
    .unwrap();
}

#[test]
fn stage_dataset_reports_the_pipeline_for_known_datasets_only() {
    let fx = fixture(SEED);
    let entry = fx.lock.datasets["gpqa"].clone();
    let stats = stage_dataset("gpqa", &entry, &fx.cache_root, &fx.bundle_root, true).unwrap();
    assert_eq!(stats.questions, 5);

    let err = stage_dataset("mmlu_pro", &entry, &fx.cache_root, &fx.bundle_root, true).unwrap_err();
    assert!(format!("{err:#}").contains("no sourcing pipeline"));
}

// =============================================================================
// Download behaviour
// =============================================================================

#[test]
fn offline_mode_refuses_to_fetch_a_missing_cache_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let err = fetch_artifact(
        "https://example.invalid/dataset.zip",
        tmp.path(),
        "deadbeef",
        "dataset.zip",
        true,
    )
    .unwrap_err();
    let message = format!("{err:#}");
    assert!(
        message.contains("LLM_BENCHMARK_QA_OFFLINE"),
        "must name the offline env var: {message}"
    );
}

#[test]
fn cached_artifact_is_reused_without_network() {
    let tmp = tempfile::tempdir().unwrap();
    let entry = tmp.path().join("deadbeef");
    fs::create_dir_all(&entry).unwrap();
    fs::write(entry.join("dataset.zip"), b"already cached").unwrap();
    let outcome = fetch_artifact(
        "https://example.invalid/dataset.zip",
        tmp.path(),
        "deadbeef",
        "dataset.zip",
        true,
    )
    .unwrap();
    assert!(outcome.cached);
    assert_eq!(fs::read(&outcome.path).unwrap(), b"already cached");
}

// -----------------------------------------------------------------------------
// Cache entries are scoped by pinned revision.
//
// The artifact *path* is not unique across revisions, so a cache keyed on the
// path alone made a deliberate re-pin hand back the previous revision's bytes
// and report them as drift against a lock that was already correct. Scoping by
// revision separates that from the case the fail-on-drift gate exists for —
// a tampered lock, where the revision is unchanged and the bytes disagree.
// -----------------------------------------------------------------------------

/// A re-pin to a new revision is a clean miss, not a false drift report: the
/// new revision's entry simply does not exist yet, so it is fetched.
#[test]
fn a_repin_to_a_new_revision_does_not_reuse_the_previous_artifact() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tmp.path().join("cache");

    // The previous revision's entry is populated and would satisfy any
    // path-keyed cache.
    let previous = cache.join("old-revision");
    fs::create_dir_all(&previous).unwrap();
    fs::write(previous.join("train.parquet"), b"the previous pin").unwrap();

    // The source serves the new revision's bytes, over a file:// URL so this
    // stays hermetic while still exercising the real curl path.
    let source = tmp.path().join("source.parquet");
    fs::write(&source, b"the new pin").unwrap();

    let outcome = fetch_artifact(
        &format!("file://{}", source.display()),
        &cache,
        "new-revision",
        "train.parquet",
        false,
    )
    .unwrap();

    assert!(
        !outcome.cached,
        "the previous revision's entry must not be reused for a new revision"
    );
    assert_eq!(
        fs::read(&outcome.path).unwrap(),
        b"the new pin",
        "must have fetched this revision's bytes"
    );
    assert_eq!(
        outcome.path,
        cache.join("new-revision").join("train.parquet"),
        "the entry must land under the pinned revision"
    );
    // The previous revision is untouched: switching back must not re-download.
    assert_eq!(
        fs::read(previous.join("train.parquet")).unwrap(),
        b"the previous pin"
    );
}

/// An unchanged revision with different bytes on disk still reaches the
/// verification gate. This is the tampered-lock / corrupt-cache case, and it is
/// the reason the fix scopes the cache instead of digest-checking entries: a
/// digest check would relabel this as "stale cache" and destroy the diagnosis.
#[test]
fn an_unchanged_revision_still_reaches_the_verification_gate() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tmp.path().join("cache");
    let entry = cache.join("same-revision");
    fs::create_dir_all(&entry).unwrap();
    fs::write(entry.join("train.parquet"), b"tampered or corrupted").unwrap();

    // Offline, so nothing can be re-fetched: the entry is returned as-is and the
    // caller's pin check is what fails.
    let outcome = fetch_artifact(
        "https://example.invalid/train.parquet",
        &cache,
        "same-revision",
        "train.parquet",
        true,
    )
    .unwrap();

    assert!(outcome.cached);
    let err =
        verify_sha256(&outcome.path, &sha256_hex(b"the pinned bytes"), "fixture").unwrap_err();
    let message = format!("{err:#}");
    assert!(
        message.contains("repin"),
        "an unchanged revision with disagreeing bytes must still report drift: {message}"
    );
    assert!(
        message.contains(&sha256_hex(b"tampered or corrupted")),
        "must name the found digest: {message}"
    );
}

/// A failed fetch leaves no partial file behind, so a network outage cannot
/// poison the revision's cache directory.
#[test]
fn a_failed_fetch_leaves_no_partial_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tmp.path().join("cache");

    let err = fetch_artifact(
        "file:///nonexistent/source.parquet",
        &cache,
        "some-revision",
        "train.parquet",
        false,
    )
    .unwrap_err();

    assert!(
        format!("{err:#}").contains("curl"),
        "expected a download failure: {err:#}"
    );
    let revision_dir = cache.join("some-revision");
    assert!(
        !revision_dir.join(".train.parquet.part").exists(),
        "the partial download must be cleaned up"
    );
    assert!(
        !revision_dir.join("train.parquet").exists(),
        "no entry may appear for a failed fetch"
    );
}

// =============================================================================
// MMLU-Pro: the pin gate, tamper-forced and offline (Task 10d)
//
// These mirror the GPQA tamper/offline tests above for the MMLU-Pro pipeline
// (`stage_mmlupro`): synthesize MMLU-Pro-shaped parquet splits into a temp
// cache, derive the lock's layer-2 pins with the REAL converter, then force
// drift and assert the gate fails loudly. The committed `qa.lock.yaml` is
// NEVER touched: every fixture is a temp-copy/fixture lock, and the tamper
// assertions double-check the failed run never rewrote the lock file.
// =============================================================================

/// Synthesize a MMLU-Pro-shaped parquet file (the eight-column schema) so the
/// decode + convert + verify path is exercised hermetically.
fn write_mmlupro_parquet(path: &Path, rows: &[MmluProRawRow]) {
    let qid = Int64Array::from(rows.iter().map(|r| r.question_id).collect::<Vec<_>>());
    let question = StringArray::from(rows.iter().map(|r| r.question.as_str()).collect::<Vec<_>>());
    let mut lb = ListBuilder::new(StringBuilder::new());
    for r in rows {
        for o in &r.options {
            lb.values().append_value(o);
        }
        lb.append(true);
    }
    let options = lb.finish();
    let answer = StringArray::from(rows.iter().map(|r| r.answer.as_str()).collect::<Vec<_>>());
    let aidx = Int64Array::from(rows.iter().map(|r| r.answer_index).collect::<Vec<_>>());
    let cot = StringArray::from(
        rows.iter()
            .map(|r| r.cot_content.as_str())
            .collect::<Vec<_>>(),
    );
    let category = StringArray::from(rows.iter().map(|r| r.category.as_str()).collect::<Vec<_>>());
    let src = StringArray::from(rows.iter().map(|r| r.src.as_str()).collect::<Vec<_>>());

    let batch = RecordBatch::try_from_iter(vec![
        ("question_id", Arc::new(qid) as ArrayRef),
        ("question", Arc::new(question) as ArrayRef),
        ("options", Arc::new(options) as ArrayRef),
        ("answer", Arc::new(answer) as ArrayRef),
        ("answer_index", Arc::new(aidx) as ArrayRef),
        ("cot_content", Arc::new(cot) as ArrayRef),
        ("category", Arc::new(category) as ArrayRef),
        ("src", Arc::new(src) as ArrayRef),
    ])
    .expect("fixture RecordBatch builds");
    let file = fs::File::create(path).expect("create fixture parquet");
    let mut writer = ArrowWriter::try_new(file, batch.schema(), None).expect("ArrowWriter opens");
    writer.write(&batch).expect("write fixture batch");
    writer.close().expect("close fixture parquet");
}

/// One synthetic raw row for the MMLU-Pro fixture. Eight positional
/// arguments mirror the eight-column parquet schema the row represents.
#[allow(clippy::too_many_arguments)]
fn mmlu_row(
    question_id: i64,
    question: &str,
    options: &[&str],
    answer: &str,
    answer_index: i64,
    cot_content: &str,
    category: &str,
    src: &str,
) -> MmluProRawRow {
    MmluProRawRow {
        question_id,
        question: question.to_string(),
        options: options.iter().map(|o| o.to_string()).collect(),
        answer: answer.to_string(),
        answer_index,
        cot_content: cot_content.to_string(),
        category: category.to_string(),
        src: src.to_string(),
    }
}

/// A complete MMLU-Pro sourcing fixture: both parquet splits synthesized into
/// the cache, a lock whose pins all match (layer-2 pins derived with the real
/// converter, exactly as a verified pipeline would), and the derived tallies.
/// Five test rows (one 3-option legacy row, four source buckets) and two
/// validation rows with CoT.
struct MmluProFixture {
    _tmp: tempfile::TempDir,
    cache_root: PathBuf,
    bundle_root: PathBuf,
    lock_path: PathBuf,
    lock: QaLock,
    test_rows: u64,
    val_rows: u64,
}

fn mmlupro_fixture() -> MmluProFixture {
    let tmp = tempfile::tempdir().unwrap();

    let test_rows = vec![
        // The 3-option legacy shape (21 rows upstream, discussion #22).
        mmlu_row(
            70,
            "What is 2 + 2?",
            &["3", "4", "5"],
            "B",
            1,
            "",
            "math",
            "ori_mmlu-algebra",
        ),
        mmlu_row(
            71,
            "Which law relates force, mass and acceleration?",
            &["Hooke", "Newton", "Ohm", "Faraday"],
            "B",
            1,
            "",
            "physics",
            "ori_mmlu-college_physics",
        ),
        mmlu_row(
            100,
            "What is the chemical symbol of gold?",
            &["Gd", "Au", "Ag", "Go"],
            "B",
            1,
            "",
            "chemistry",
            "stemez-Chemistry",
        ),
        mmlu_row(
            200,
            "The sum of the interior angles of a triangle is?",
            &["45", "90", "180", "270", "360"],
            "C",
            2,
            "",
            "math",
            "theoremQA-Math",
        ),
        mmlu_row(
            300,
            "Which organelle is the site of aerobic respiration?",
            &["Nucleus", "Mitochondrion", "Ribosome", "Golgi"],
            "B",
            1,
            "",
            "biology",
            "scibench-atkins",
        ),
    ];
    let val_rows = vec![
        mmlu_row(
            700,
            "Exemplar one.",
            &["p", "q", "r", "s"],
            "B",
            1,
            "A: Let's think step by step.\nThe answer is (B).",
            "math",
            "cot_lib-formal_logic",
        ),
        mmlu_row(
            701,
            "Exemplar two.",
            &["a", "b", "c"],
            "A",
            0,
            "A: Let's think step by step.\nThe answer is (A).",
            "physics",
            "cot_lib-electricity_and_magnetism",
        ),
    ];

    let cache_root = tmp.path().join("cache");
    let bundle_root = tmp.path().join("bundle");
    let cache_dir = cache_root.join(mmlupro::DATASET).join(FIXTURE_REVISION);
    fs::create_dir_all(&cache_dir).unwrap();
    let test_parquet = cache_dir.join(mmlupro::TEST_CACHE_NAME);
    let val_parquet = cache_dir.join(mmlupro::VALIDATION_CACHE_NAME);
    write_mmlupro_parquet(&test_parquet, &test_rows);
    write_mmlupro_parquet(&val_parquet, &val_rows);

    // Derive the layer-2 pins with the real decoder + converter, so the
    // fixture lock is exactly what a verified pipeline would produce.
    let decoded_test = mmlupro::decode_parquet(&test_parquet).unwrap();
    let decoded_val = mmlupro::decode_parquet(&val_parquet).unwrap();
    let scratch = tmp.path().join("scratch");
    fs::create_dir_all(&scratch).unwrap();
    let test_jsonl = scratch.join(mmlupro::TEST_JSONL_NAME);
    let val_jsonl = scratch.join(mmlupro::VALIDATION_JSONL_NAME);
    let test_stats = mmlupro::convert_test(&decoded_test, &test_jsonl).unwrap();
    let val_count = mmlupro::convert_validation(&decoded_val, &val_jsonl).unwrap();
    let test_jsonl_bytes = fs::read(&test_jsonl).unwrap();
    let val_jsonl_bytes = fs::read(&val_jsonl).unwrap();

    let mut groups = BTreeMap::new();
    groups.insert("categories".to_string(), test_stats.categories);
    groups.insert("sources".to_string(), test_stats.sources);
    let counts = BTreeMap::from([
        ("questions".to_string(), test_stats.questions),
        ("validation_questions".to_string(), val_count),
        (
            "validation_parquet_bytes".to_string(),
            fs::metadata(&val_parquet).unwrap().len(),
        ),
    ]);

    let lock = QaLock {
        version: benchmark_qa_build::lock::LOCK_VERSION,
        datasets: BTreeMap::from([(
            mmlupro::DATASET.to_string(),
            DatasetLock {
                source: SourceLock {
                    repo: mmlupro::REPO.to_string(),
                    revision: FIXTURE_REVISION.to_string(),
                },
                artifact: ArtifactLock {
                    path: mmlupro::TEST_PARQUET_PATH.to_string(),
                    sha256: sha256_file(&test_parquet).unwrap(),
                    bytes: fs::metadata(&test_parquet).unwrap().len(),
                },
                staged: BTreeMap::from([
                    (
                        "test_jsonl".to_string(),
                        StagedFile {
                            path: mmlupro::TEST_JSONL_NAME.to_string(),
                            sha256: sha256_hex(&test_jsonl_bytes),
                        },
                    ),
                    (
                        "validation_jsonl".to_string(),
                        StagedFile {
                            path: mmlupro::VALIDATION_JSONL_NAME.to_string(),
                            sha256: sha256_hex(&val_jsonl_bytes),
                        },
                    ),
                    (
                        "validation_parquet".to_string(),
                        StagedFile {
                            path: mmlupro::VALIDATION_PARQUET_PATH.to_string(),
                            sha256: sha256_file(&val_parquet).unwrap(),
                        },
                    ),
                ]),
                counts,
                groups,
                license: LicenseLock {
                    code: "MIT".to_string(),
                    data: "MIT".to_string(),
                    attribution: "MMLU-Pro fixture (c) TIGER-Lab".to_string(),
                },
                id_scheme: "{question_id}".to_string(),
                converter: Some(ConverterLock {
                    version: 1,
                    shuffle_seed: SEED,
                }),
            },
        )]),
    };

    let lock_path = tmp.path().join("qa.lock.yaml");
    fs::write(&lock_path, lock.to_yaml().unwrap()).unwrap();

    MmluProFixture {
        _tmp: tmp,
        cache_root,
        bundle_root,
        lock_path,
        lock,
        test_rows: test_stats.questions,
        val_rows: val_count,
    }
}

fn mmlupro_repin_opts(fx: &MmluProFixture) -> RepinOptions {
    RepinOptions {
        lock_path: fx.lock_path.clone(),
        cache_root: fx.cache_root.clone(),
        bundle_root: fx.bundle_root.clone(),
        offline: true,
    }
}

/// Flip one hex digit of a sha256 pin (0 -> 1, else 0).
fn flip_hex_digit(sha: &mut String) {
    let flipped = if sha.starts_with('0') { '1' } else { '0' };
    sha.replace_range(0..1, &flipped.to_string());
}

/// Baseline + OFFLINE warm-cache gate: `stage_dataset` on the mmlupro entry
/// with a warm cache and `offline = true` succeeds (the offline build path),
/// and `repin` over the fixture is byte-stable and lands the converted JSONLs
/// in the bundle matching their pins.
#[test]
fn mmlupro_offline_warm_cache_stages_successfully_and_repin_is_byte_stable() {
    let fx = mmlupro_fixture();

    // Offline warm-cache pipeline: exit-0 equivalent.
    let entry = fx.lock.datasets["mmlupro"].clone();
    let stats = stage_dataset("mmlupro", &entry, &fx.cache_root, &fx.bundle_root, true).unwrap();
    assert_eq!(stats.questions, fx.test_rows);
    assert_eq!(stats.counts["validation_questions"], fx.val_rows);

    // repin offline over unchanged inputs: byte-identical lock, both runs.
    repin(&mmlupro_repin_opts(&fx)).unwrap();
    let after_first = fs::read(&fx.lock_path).unwrap();
    repin(&mmlupro_repin_opts(&fx)).unwrap();
    let after_second = fs::read(&fx.lock_path).unwrap();
    assert_eq!(
        after_first, after_second,
        "repin over unchanged inputs must be byte-identical"
    );
    assert_eq!(
        QaLock::parse(std::str::from_utf8(&after_first).unwrap()).unwrap(),
        fx.lock,
        "repin must preserve pins and recompute identical tallies"
    );

    // The converted artifacts landed in the bundle and match their pins.
    let test_jsonl = fx
        .bundle_root
        .join(mmlupro::DATASET)
        .join(mmlupro::TEST_JSONL_NAME);
    verify_sha256(
        &test_jsonl,
        &fx.lock.datasets["mmlupro"].staged["test_jsonl"].sha256,
        "mmlupro test JSONL",
    )
    .unwrap();
    let val_jsonl = fx
        .bundle_root
        .join(mmlupro::DATASET)
        .join(mmlupro::VALIDATION_JSONL_NAME);
    verify_sha256(
        &val_jsonl,
        &fx.lock.datasets["mmlupro"].staged["validation_jsonl"].sha256,
        "mmlupro validation JSONL",
    )
    .unwrap();
}

/// The MMLU-Pro mirror of GPQA's tamper gate: corrupt the layer-1 test-parquet
/// sha in a temp lock COPY and assert the gate fails loudly with a re-pin
/// instruction and NEVER silently uses drifted data — nor rewrites the lock.
#[test]
fn mmlupro_tampered_test_parquet_pin_fails_and_leaves_lock_untouched() {
    let fx = mmlupro_fixture();

    let mut tampered = fx.lock.clone();
    let sha = &mut tampered
        .datasets
        .get_mut("mmlupro")
        .unwrap()
        .artifact
        .sha256;
    flip_hex_digit(sha);
    fs::write(&fx.lock_path, tampered.to_yaml().unwrap()).unwrap();
    let tampered_bytes = fs::read(&fx.lock_path).unwrap();

    let err = repin(&mmlupro_repin_opts(&fx)).unwrap_err();
    let message = format!("{err:#}");
    assert!(
        message.contains("repin"),
        "tamper must fail with a re-pin instruction: {message}"
    );
    assert!(
        message.contains("expected sha256"),
        "tamper must report the digests: {message}"
    );
    assert!(
        message.contains("mmlupro test parquet"),
        "tamper must name the drifted artifact: {message}"
    );
    assert_eq!(
        fs::read(&fx.lock_path).unwrap(),
        tampered_bytes,
        "a failed verification must never rewrite the lock"
    );
}

/// Corrupt a layer-2 pin (the test JSONL sha) in the fixture lock: the gate
/// must still fail loudly — the converted output is re-derived and verified
/// against the lock on EVERY build, so a tampered staged pin cannot pass.
#[test]
fn mmlupro_tampered_test_jsonl_pin_fails_loudly() {
    let fx = mmlupro_fixture();

    let mut tampered = fx.lock.clone();
    let sha = &mut tampered
        .datasets
        .get_mut("mmlupro")
        .unwrap()
        .staged
        .get_mut("test_jsonl")
        .unwrap()
        .sha256;
    flip_hex_digit(sha);
    fs::write(&fx.lock_path, tampered.to_yaml().unwrap()).unwrap();
    let tampered_bytes = fs::read(&fx.lock_path).unwrap();

    let err = repin(&mmlupro_repin_opts(&fx)).unwrap_err();
    let message = format!("{err:#}");
    assert!(
        message.contains("mmlupro test JSONL"),
        "layer-2 tamper must name the drifted stage: {message}"
    );
    assert!(
        message.contains("repin"),
        "layer-2 tamper must carry a re-pin instruction: {message}"
    );
    assert_eq!(
        fs::read(&fx.lock_path).unwrap(),
        tampered_bytes,
        "a failed verification must never rewrite the lock"
    );
}

/// Corrupt the validation-parquet sha (the layer-1 pin of the SECOND split):
/// both splits are pinned independently, so drifting one fails the gate even
/// when the other verifies.
#[test]
fn mmlupro_tampered_validation_parquet_pin_fails_loudly() {
    let fx = mmlupro_fixture();

    let mut tampered = fx.lock.clone();
    let sha = &mut tampered
        .datasets
        .get_mut("mmlupro")
        .unwrap()
        .staged
        .get_mut("validation_parquet")
        .unwrap()
        .sha256;
    flip_hex_digit(sha);
    fs::write(&fx.lock_path, tampered.to_yaml().unwrap()).unwrap();

    let err = repin(&mmlupro_repin_opts(&fx)).unwrap_err();
    let message = format!("{err:#}");
    assert!(
        message.contains("mmlupro validation parquet"),
        "the validation split's pin must be enforced independently: {message}"
    );
    assert!(
        message.contains("repin"),
        "tamper must carry a re-pin instruction: {message}"
    );
}

/// Corrupt the pinned validation byte count: the byte-count gate must fail
/// loudly (the byte pin lives in `counts.validation_parquet_bytes` because the
/// frozen `StagedFile` carries no bytes field).
#[test]
fn mmlupro_tampered_validation_byte_count_fails() {
    let fx = mmlupro_fixture();

    let mut tampered = fx.lock.clone();
    let counts = &mut tampered.datasets.get_mut("mmlupro").unwrap().counts;
    let pinned = counts.get_mut("validation_parquet_bytes").copied().unwrap();
    counts.insert("validation_parquet_bytes".to_string(), pinned + 1);
    fs::write(&fx.lock_path, tampered.to_yaml().unwrap()).unwrap();

    let err = repin(&mmlupro_repin_opts(&fx)).unwrap_err();
    let message = format!("{err:#}");
    assert!(
        message.contains("byte-count drift"),
        "byte-count tamper must be reported as drift: {message}"
    );
    assert!(
        message.contains("repin"),
        "tamper must carry a re-pin instruction: {message}"
    );
}

/// OFFLINE cold-cache gate: with `LLM_BENCHMARK_QA_OFFLINE` semantics on
/// (`offline = true`) and an EMPTY cache, the mmlupro pipeline must fail
/// loudly naming the env var — never silently fetch. The fixture repo points
/// at a never-resolving dataset path so that, even if the offline gate
/// regressed, no real data could be fetched; the assertion still fails loudly
/// (a curl error carries no offline message).
#[test]
fn mmlupro_offline_cold_cache_fails_loudly_and_never_fetches() {
    let fx = mmlupro_fixture();

    let mut cold = fx.lock.clone();
    cold.datasets.get_mut("mmlupro").unwrap().source.repo =
        "https://huggingface.co/datasets/fixture-never-real/mmlupro".to_string();
    let cold_lock_path = fx._tmp.path().join("cold.lock.yaml");
    fs::write(&cold_lock_path, cold.to_yaml().unwrap()).unwrap();
    let cold_cache = fx._tmp.path().join("cold-cache");

    let entry = cold.datasets["mmlupro"].clone();
    let err = stage_dataset("mmlupro", &entry, &cold_cache, &fx.bundle_root, true).unwrap_err();
    let message = format!("{err:#}");
    assert!(
        message.contains("LLM_BENCHMARK_QA_OFFLINE"),
        "cold-cache offline must name the offline env var: {message}"
    );
    assert!(
        message.contains("missing from the cache"),
        "cold-cache offline must say the cache is empty: {message}"
    );

    // No silent fetch: nothing landed in the cache (no artifact, no `.part`).
    let mut files = Vec::new();
    fn walk(dir: &Path, files: &mut Vec<PathBuf>) {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, files);
                } else {
                    files.push(path);
                }
            }
        }
    }
    walk(&cold_cache, &mut files);
    assert!(
        files.is_empty(),
        "offline cold cache must never write a fetched or partial file: {files:?}"
    );
}

// =============================================================================
// AIME: the pin gate, tamper-forced and offline (Task 12a)
//
// These mirror the MMLU-Pro pipeline tests above for the AIME stage
// (`stage_aime`): synthesize an AIME-shaped parquet (the eight-column schema,
// INCLUDING every row of the pinned 15-entry truncation-exclusion list — the
// converter fails when an exclusion key vanishes) plus a few shipped rows,
// derive the lock's layer-2 pins with the REAL converter, then force drift and
// assert the gate fails loudly. The committed `qa.lock.yaml` is NEVER touched:
// every fixture is a temp-copy/fixture lock, and the tamper assertions
// double-check the failed run never rewrote the lock file.
// =============================================================================

/// One synthetic AIME parquet fixture row: (year, part, index, problem,
/// answer, all_answers); the problem type is generic over the string shape so
/// fixtures can mix literals and formatted strings.
type AimeFixtureRow<'a, P> = (i64, Option<&'a str>, i64, P, i64, Vec<i64>);

/// Synthesize an AIME-shaped parquet file (the eight-column schema, pinned
/// column order) so the decode + convert + verify path is exercised
/// hermetically. `part`/`note` are options so null-shape fixtures can be built.
fn write_aime_parquet<P: AsRef<str>>(path: &Path, rows: &[AimeFixtureRow<'_, P>]) {
    let year = Int64Array::from(rows.iter().map(|r| r.0).collect::<Vec<_>>());
    let index = Int64Array::from(rows.iter().map(|r| r.2).collect::<Vec<_>>());
    let part = StringArray::from(rows.iter().map(|r| r.1).collect::<Vec<_>>());
    let problem = StringArray::from(rows.iter().map(|r| r.3.as_ref()).collect::<Vec<_>>());
    let mut sol_lb = ListBuilder::new(StringBuilder::new());
    let mut aa_lb = ListBuilder::new(Int64Builder::new());
    for r in rows {
        // The converter never reads `solutions`; one entry per row keeps the
        // fixture shape-true.
        sol_lb.values().append_value("solution");
        sol_lb.append(true);
        for a in &r.5 {
            aa_lb.values().append_value(*a);
        }
        aa_lb.append(true);
    }
    let solutions = sol_lb.finish();
    let answer = Int64Array::from(rows.iter().map(|r| r.4).collect::<Vec<_>>());
    let all_answers = aa_lb.finish();
    let note = StringArray::from(
        rows.iter()
            .map(|_| Option::<&str>::None)
            .collect::<Vec<_>>(),
    );

    let batch = RecordBatch::try_from_iter(vec![
        ("year", Arc::new(year) as ArrayRef),
        ("index", Arc::new(index) as ArrayRef),
        ("part", Arc::new(part) as ArrayRef),
        ("problem", Arc::new(problem) as ArrayRef),
        ("solutions", Arc::new(solutions) as ArrayRef),
        ("answer", Arc::new(answer) as ArrayRef),
        ("all_answers", Arc::new(all_answers) as ArrayRef),
        ("note", Arc::new(note) as ArrayRef),
    ])
    .expect("fixture RecordBatch builds");
    let file = fs::File::create(path).expect("create fixture parquet");
    let mut writer = ArrowWriter::try_new(file, batch.schema(), None).expect("ArrowWriter opens");
    writer.write(&batch).expect("write fixture batch");
    writer.close().expect("close fixture parquet");
}

/// A complete AIME sourcing fixture: the parquet carries EVERY row of the
/// pinned truncation-exclusion list (the converter requires each to match
/// exactly one row) plus five shipped rows covering the id-scheme branches,
/// the multi-answer acceptance, the video-tail trim and the trailing-newline
/// trim. Layer-2 pins are derived with the REAL converter, exactly as a
/// verified pipeline would.
struct AimeFixture {
    _tmp: tempfile::TempDir,
    cache_root: PathBuf,
    bundle_root: PathBuf,
    lock_path: PathBuf,
    lock: QaLock,
    shipped: u64,
}

fn aime_fixture() -> AimeFixture {
    let tmp = tempfile::tempdir().unwrap();

    // The 15 excluded rows, generated from the pinned exclusion list.
    let mut rows: Vec<AimeFixtureRow<'static, String>> = AIME_EXCLUSIONS
        .iter()
        .map(|(year, part, index)| {
            (
                *year,
                Some(*part),
                *index,
                format!("Truncated problem {year} {part} #{index}"),
                42,
                vec![42],
            )
        })
        .collect();
    // Five shipped rows: single-sitting, AIME I, the multi-answer problem,
    // the video-tail shape, and the trailing-newline shape.
    rows.push((
        1983,
        Some("AIME"),
        1,
        "Single-sitting problem".into(),
        5,
        vec![5],
    ));
    rows.push((
        2025,
        Some("AIME I"),
        7,
        "First sitting problem".into(),
        12,
        vec![12],
    ));
    rows.push((
        2022,
        Some("AIME II"),
        8,
        "Multi-answer problem".into(),
        80,
        vec![80, 81],
    ));
    rows.push((
        2024,
        Some("AIME I"),
        5,
        "Draw the figure. [asy] draw((0,0)--(1,1)); [/asy] ==Video Solution".into(),
        3,
        vec![3],
    ));
    rows.push((
        2013,
        Some("AIME I"),
        14,
        "Find $p+q+r+s$.\n".into(),
        9,
        vec![9],
    ));

    let cache_root = tmp.path().join("cache");
    let bundle_root = tmp.path().join("bundle");
    let cache_dir = cache_root.join(aime::DATASET).join(FIXTURE_REVISION);
    fs::create_dir_all(&cache_dir).unwrap();
    let parquet = cache_dir.join(aime::CACHE_NAME);
    write_aime_parquet(&parquet, &rows);

    // Derive the layer-2 pin with the real decoder + converter, so the fixture
    // lock is exactly what a verified pipeline would produce.
    let decoded = aime::decode_parquet(&parquet).unwrap();
    let scratch = tmp.path().join("scratch");
    fs::create_dir_all(&scratch).unwrap();
    let jsonl = scratch.join(aime::JSONL_STAGE_NAME);
    let stats = aime::convert(&decoded, &jsonl).unwrap();
    let jsonl_bytes = fs::read(&jsonl).unwrap();
    assert_eq!(stats.raw_rows, 20);
    assert_eq!(stats.excluded_rows, 15);
    assert_eq!(stats.questions, 5);

    let lock = QaLock {
        version: benchmark_qa_build::lock::LOCK_VERSION,
        datasets: BTreeMap::from([(
            aime::DATASET.to_string(),
            DatasetLock {
                source: SourceLock {
                    repo: aime::REPO.to_string(),
                    revision: FIXTURE_REVISION.to_string(),
                },
                artifact: ArtifactLock {
                    path: aime::PARQUET_PATH.to_string(),
                    sha256: sha256_file(&parquet).unwrap(),
                    bytes: fs::metadata(&parquet).unwrap().len(),
                },
                staged: BTreeMap::from([(
                    "jsonl".to_string(),
                    StagedFile {
                        path: aime::JSONL_STAGE_NAME.to_string(),
                        sha256: sha256_hex(&jsonl_bytes),
                    },
                )]),
                counts: BTreeMap::from([
                    ("questions".to_string(), stats.questions),
                    ("raw_rows".to_string(), stats.raw_rows),
                    ("excluded_rows".to_string(), stats.excluded_rows),
                ]),
                groups: BTreeMap::from([
                    ("years".to_string(), stats.years),
                    ("parts".to_string(), stats.parts),
                    ("excluded".to_string(), stats.excluded),
                ]),
                license: LicenseLock {
                    code: "none".to_string(),
                    data: "none".to_string(),
                    attribution: "AIME fixture (problems (c) MAA)".to_string(),
                },
                id_scheme: "{year}-{index:02} | {year}-i{index:02} | {year}-ii{index:02}"
                    .to_string(),
                converter: Some(ConverterLock {
                    version: 1,
                    shuffle_seed: SEED,
                }),
            },
        )]),
    };

    let lock_path = tmp.path().join("qa.lock.yaml");
    fs::write(&lock_path, lock.to_yaml().unwrap()).unwrap();

    AimeFixture {
        _tmp: tmp,
        cache_root,
        bundle_root,
        lock_path,
        lock,
        shipped: stats.questions,
    }
}

fn aime_repin_opts(fx: &AimeFixture) -> RepinOptions {
    RepinOptions {
        lock_path: fx.lock_path.clone(),
        cache_root: fx.cache_root.clone(),
        bundle_root: fx.bundle_root.clone(),
        offline: true,
    }
}

/// Baseline + OFFLINE warm-cache gate: `stage_dataset` on the aime entry with
/// a warm cache and `offline = true` succeeds (the offline build path), and
/// `repin` over the fixture is byte-stable and lands the converted JSONL in
/// the bundle matching its pin.
#[test]
fn aime_offline_warm_cache_stages_successfully_and_repin_is_byte_stable() {
    let fx = aime_fixture();

    // Offline warm-cache pipeline: exit-0 equivalent, with the conversion
    // tallies the lock records (20 raw -> 15 excluded -> 5 shipped).
    let entry = fx.lock.datasets["aime"].clone();
    let stats = stage_dataset("aime", &entry, &fx.cache_root, &fx.bundle_root, true).unwrap();
    assert_eq!(stats.questions, fx.shipped);
    assert_eq!(stats.counts["raw_rows"], 20);
    assert_eq!(stats.counts["excluded_rows"], 15);
    assert_eq!(stats.groups["excluded"].len(), 15);

    // repin offline over unchanged inputs: byte-identical lock, both runs.
    repin(&aime_repin_opts(&fx)).unwrap();
    let after_first = fs::read(&fx.lock_path).unwrap();
    repin(&aime_repin_opts(&fx)).unwrap();
    let after_second = fs::read(&fx.lock_path).unwrap();
    assert_eq!(
        after_first, after_second,
        "repin over unchanged inputs must be byte-identical"
    );
    assert_eq!(
        QaLock::parse(std::str::from_utf8(&after_first).unwrap()).unwrap(),
        fx.lock,
        "repin must preserve pins and recompute identical tallies"
    );

    // The converted artifact landed in the bundle and matches its pin, with
    // the shipped rows carrying the pinned record shape (year as String,
    // single-sitting part null, multi-answer list intact).
    let jsonl = fx
        .bundle_root
        .join(aime::DATASET)
        .join(aime::JSONL_STAGE_NAME);
    verify_sha256(
        &jsonl,
        &fx.lock.datasets["aime"].staged["jsonl"].sha256,
        "aime converted JSONL",
    )
    .unwrap();
    let records: Vec<serde_json::Value> = fs::read_to_string(&jsonl)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(records.len(), 5);
    let by_id = |id: &str| {
        records
            .iter()
            .find(|r| r["id"].as_str() == Some(id))
            .unwrap_or_else(|| panic!("record `{id}` missing"))
    };
    assert!(by_id("1983-01")["part"].is_null());
    assert_eq!(by_id("1983-01")["year"].as_str(), Some("1983"));
    assert_eq!(by_id("2025-i07")["part"].as_str(), Some("AIME I"));
    assert_eq!(
        by_id("2022-ii08")["accepted_answers"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        by_id("2024-i05")["problem"].as_str().unwrap(),
        "Draw the figure. [asy] draw((0,0)--(1,1)); [/asy]"
    );
    assert_eq!(
        by_id("2013-i14")["problem"].as_str().unwrap(),
        "Find $p+q+r+s$."
    );
}

/// The AIME mirror of the MMLU-Pro tamper gate: corrupt the layer-1 parquet
/// sha in a temp lock COPY and assert the gate fails loudly with a re-pin
/// instruction and NEVER silently uses drifted data — nor rewrites the lock.
#[test]
fn aime_tampered_parquet_pin_fails_and_leaves_lock_untouched() {
    let fx = aime_fixture();

    let mut tampered = fx.lock.clone();
    let sha = &mut tampered.datasets.get_mut("aime").unwrap().artifact.sha256;
    flip_hex_digit(sha);
    fs::write(&fx.lock_path, tampered.to_yaml().unwrap()).unwrap();
    let tampered_bytes = fs::read(&fx.lock_path).unwrap();

    let err = repin(&aime_repin_opts(&fx)).unwrap_err();
    let message = format!("{err:#}");
    assert!(
        message.contains("repin"),
        "tamper must fail with a re-pin instruction: {message}"
    );
    assert!(
        message.contains("expected sha256"),
        "tamper must report the digests: {message}"
    );
    assert!(
        message.contains("aime parquet"),
        "tamper must name the drifted artifact: {message}"
    );
    assert_eq!(
        fs::read(&fx.lock_path).unwrap(),
        tampered_bytes,
        "a failed verification must never rewrite the lock"
    );
}

/// Corrupt the layer-2 pin (the staged JSONL sha) in the fixture lock: the
/// gate must still fail loudly — the converted output is re-derived and
/// verified against the lock on EVERY build, so a tampered staged pin cannot
/// pass.
#[test]
fn aime_tampered_jsonl_pin_fails_loudly() {
    let fx = aime_fixture();

    let mut tampered = fx.lock.clone();
    let sha = &mut tampered
        .datasets
        .get_mut("aime")
        .unwrap()
        .staged
        .get_mut("jsonl")
        .unwrap()
        .sha256;
    flip_hex_digit(sha);
    fs::write(&fx.lock_path, tampered.to_yaml().unwrap()).unwrap();
    let tampered_bytes = fs::read(&fx.lock_path).unwrap();

    let err = repin(&aime_repin_opts(&fx)).unwrap_err();
    let message = format!("{err:#}");
    assert!(
        message.contains("aime converted JSONL"),
        "layer-2 tamper must name the drifted stage: {message}"
    );
    assert!(
        message.contains("repin"),
        "layer-2 tamper must carry a re-pin instruction: {message}"
    );
    assert_eq!(
        fs::read(&fx.lock_path).unwrap(),
        tampered_bytes,
        "a failed verification must never rewrite the lock"
    );
}

/// OFFLINE cold-cache gate: with `offline = true` and an EMPTY cache, the
/// aime pipeline must fail loudly naming the offline env var — never silently
/// fetch. The fixture repo points at a never-resolving dataset path so that,
/// even if the offline gate regressed, no real data could be fetched.
#[test]
fn aime_offline_cold_cache_fails_loudly_and_never_fetches() {
    let fx = aime_fixture();

    let mut cold = fx.lock.clone();
    cold.datasets.get_mut("aime").unwrap().source.repo =
        "https://huggingface.co/datasets/fixture-never-real/aime".to_string();
    let cold_lock_path = fx._tmp.path().join("cold.lock.yaml");
    fs::write(&cold_lock_path, cold.to_yaml().unwrap()).unwrap();
    let cold_cache = fx._tmp.path().join("cold-cache");

    let entry = cold.datasets["aime"].clone();
    let err = stage_dataset("aime", &entry, &cold_cache, &fx.bundle_root, true).unwrap_err();
    let message = format!("{err:#}");
    assert!(
        message.contains("LLM_BENCHMARK_QA_OFFLINE"),
        "cold-cache offline must name the offline env var: {message}"
    );
    assert!(
        message.contains("missing from the cache"),
        "cold-cache offline must say the cache is empty: {message}"
    );

    // No silent fetch: nothing landed in the cache (no artifact, no `.part`).
    let mut files = Vec::new();
    walk_files(&cold_cache, &mut files);
    assert!(
        files.is_empty(),
        "offline cold cache must never write a fetched or partial file: {files:?}"
    );
}

/// Recursive file walk shared by the cold-cache gates.
fn walk_files(dir: &Path, files: &mut Vec<PathBuf>) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk_files(&path, files);
            } else {
                files.push(path);
            }
        }
    }
}
