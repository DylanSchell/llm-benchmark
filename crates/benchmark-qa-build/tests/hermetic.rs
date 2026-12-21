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

use benchmark_qa_build::download::fetch_artifact;
use benchmark_qa_build::gpqa::{self, convert_gpqa_csv, slugify};
use benchmark_qa_build::lock::{
    ArtifactLock, ConverterLock, DatasetLock, LicenseLock, QaLock, SourceLock, StagedFile,
};
use benchmark_qa_build::repin::{repin, stage_dataset, RepinOptions};
use benchmark_qa_build::verify::{sha256_file, sha256_hex, verify_sha256};
use zip::unstable::write::FileOptionsExt;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

/// The constant seed the lock pins for the frozen choice shuffle.
const SEED: u64 = 20261221;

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
    let cache_dir = cache_root.join(gpqa::DATASET);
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
                    revision: "0123456789abcdef0123456789abcdef01234567".to_string(),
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
    let zip_path = fx.cache_root.join(gpqa::DATASET).join("dataset.zip");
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
    fs::write(tmp.path().join("dataset.zip"), b"already cached").unwrap();
    let outcome = fetch_artifact(
        "https://example.invalid/dataset.zip",
        tmp.path(),
        "dataset.zip",
        true,
    )
    .unwrap();
    assert!(outcome.cached);
    assert_eq!(fs::read(&outcome.path).unwrap(), b"already cached");
}
