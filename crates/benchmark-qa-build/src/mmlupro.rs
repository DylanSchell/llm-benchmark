//! MMLU-Pro sourcing: parquet decoding and split→JSONL conversion.
//!
//! Facts pinned 2026-12-21 against the LIVE artifact at revision
//! `b189ec765aa7ed75c8acfea42df31fdae71f97be` (re-verified at the pin gate):
//!
//! * HF `TIGER-Lab/MMLU-Pro` is **actively revised**, so the sha-pin + fail-on-drift
//!   contract is mandatory: both parquet files are pinned by sha256 AND exact byte
//!   count, and any drift is a hard error carrying a re-pin instruction.
//! * Two parquet splits live under `data/`:
//!   `test-00000-of-00001.parquet` (12,032 rows, 4,144,185 bytes) and
//!   `validation-00000-of-00001.parquet` (70 rows, 42,857 bytes). Both are
//!   **SNAPPY**-compressed (every column chunk), so the `parquet` dependency is
//!   built with the `snap` feature.
//! * Schema columns (in order): `question_id` (int64), `question` (string),
//!   `options` (list<string>), `answer` (letter string), `answer_index` (int64),
//!   `cot_content` (string), `category` (string), `src` (string).
//! * **Options guard is 3..=10, NOT 4..=10**: 21 test rows carry 3 options
//!   (upstream discussion #22). Rows outside 3..=10 are rejected.
//! * `question_id` is the **identity key** and is unique per split (12,032
//!   distinct ids over the sparse test range 70..=12256 — sparse ids are
//!   expected, not an error). Conversion ASSERTS that uniqueness: a duplicate
//!   id is drift and a hard error (GPQA's duplicate-`Record ID` gate pattern).
//!   There are 200 exact question-TEXT duplicate groups (231 extra rows) that
//!   carry DISTINCT ids, so the dedupe key is the id and NEVER the text (text
//!   dedupe would wrongly drop 231 real questions).
//! * `cot_content` is EMPTY for every test row (intentional, maintainer #37) and
//!   NON-EMPTY for every validation row, in the uniform CoT shape
//!   "A: Let's think step by step." … "The answer is (X).". The validation split
//!   is the dev split: its `cot_content` is the 5-shot exemplar source and it is
//!   NEVER queued. Conversion passes the validation CoT through VERBATIM (the
//!   runtime model carries it exemplars-only); the test pool record carries no
//!   `cot_content` field at all.
//! * **Trim policy**: 711 test questions carry leading/trailing whitespace and
//!   229 option instances across 140 rows carry trailing whitespace (the
//!   2026-01-18 upstream fix stripped leading whitespace on options only), so
//!   the converter trims leading/trailing whitespace from the question, every
//!   option, and the answer at conversion. The answer trim is a no-op guard on
//!   the pinned artifact (the decode gate already rejects whitespace-padded
//!   answer letters). The policy is recorded here; the lock's
//!   `license.attribution` records the open upstream data-quality threads
//!   (#57/#55/#54).
//! * Per-source attribution buckets are the `src` prefix before the first `-`:
//!   test = ori_mmlu 6,810 / stemez 4,083 / theoremQA 598 / scibench 541; the
//!   validation split is entirely `cot_lib`.
//!
//! The converter emits TWO JSONL artifacts: the test pool (7 fields, no
//! `cot_content` — no example answers leak into the pool) and the validation
//! exemplars (8 fields, `cot_content` included).

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use anyhow::{bail, Context, Result};
use arrow_array::{Array, ArrayRef, Int64Array, ListArray, StringArray, StringViewArray};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use serde::Serialize;

use crate::lock::{DatasetLock, SourceLock, StagedFile};

/// Dataset name as keyed in the lock.
pub const DATASET: &str = "mmlupro";

/// Upstream repository (Hugging Face dataset channel — the pinned distribution
/// channel; the HF card YAML declares `license: mit`).
pub const REPO: &str = "https://huggingface.co/datasets/TIGER-Lab/MMLU-Pro";

/// Repo-relative path of the test parquet split at the pinned revision.
pub const TEST_PARQUET_PATH: &str = "data/test-00000-of-00001.parquet";

/// Repo-relative path of the validation parquet split at the pinned revision.
pub const VALIDATION_PARQUET_PATH: &str = "data/validation-00000-of-00001.parquet";

/// Cache file name for the downloaded test parquet (flat under the dataset cache
/// dir; the repo path keeps its `data/` prefix only in the URL).
pub const TEST_CACHE_NAME: &str = "test.parquet";

/// Cache file name for the downloaded validation parquet.
pub const VALIDATION_CACHE_NAME: &str = "validation.parquet";

/// Staged bundle file name of the converted test pool.
pub const TEST_JSONL_NAME: &str = "mmlupro-test.jsonl";

/// Staged bundle file name of the converted validation exemplars.
pub const VALIDATION_JSONL_NAME: &str = "mmlupro-validation.jsonl";

/// Inclusive lower/upper bound on the option count. MMLU-Pro is 4..=10 except
/// for 21 legacy 3-option rows (upstream #22), so the guard is 3..=10.
pub const MIN_OPTIONS: usize = 3;
pub const MAX_OPTIONS: usize = 10;

/// The eight schema columns the converter reads, in parquet order. A missing
/// column means the upstream layout changed; fail and re-pin after review.
const REQUIRED_COLUMNS: [&str; 8] = [
    "question_id",
    "question",
    "options",
    "answer",
    "answer_index",
    "cot_content",
    "category",
    "src",
];

/// One decoded MMLU-Pro parquet row (all eight schema columns).
#[derive(Debug, Clone)]
pub struct MmluProRawRow {
    pub question_id: i64,
    pub question: String,
    pub options: Vec<String>,
    pub answer: String,
    pub answer_index: i64,
    pub cot_content: String,
    pub category: String,
    pub src: String,
}

/// Tallies from converting the TEST split.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MmluProTestStats {
    /// Test questions converted (the embedded pool size).
    pub questions: u64,
    /// Category name -> question count (the 14 subjects).
    pub categories: BTreeMap<String, u32>,
    /// Per-source BUCKET (the `src` prefix) -> question count.
    pub sources: BTreeMap<String, u32>,
}

/// Derives the Hugging Face `resolve` download URL for a repo-relative path at
/// the pinned revision.
pub fn artifact_url(source: &SourceLock, path: &str) -> Result<String> {
    let repo = source.repo.trim_end_matches('/');
    if !repo.starts_with("https://huggingface.co/datasets/") {
        bail!(
            "cannot derive a download URL from repo `{repo}`: only \
             https://huggingface.co/datasets/* repositories are supported"
        );
    }
    Ok(format!(
        "{repo}/resolve/{}/{}",
        source.revision,
        path.trim_start_matches('/')
    ))
}

/// Reads a string scalar at `row` from either arrow string representation
/// (the generic byte array or the view array), so the converter is robust to
/// the reader's string-layout choice.
fn string_at(arr: &ArrayRef, row: usize) -> Result<String> {
    if let Some(a) = arr.as_any().downcast_ref::<StringArray>() {
        if a.is_null(row) {
            bail!("null string value at row {row}");
        }
        return Ok(a.value(row).to_string());
    }
    if let Some(a) = arr.as_any().downcast_ref::<StringViewArray>() {
        if a.is_null(row) {
            bail!("null string value at row {row}");
        }
        return Ok(a.value(row).to_string());
    }
    bail!("column is not a string array: {:?}", arr.data_type())
}

/// Reads every element of a string list element as strings.
fn string_list(arr: &ArrayRef) -> Result<Vec<String>> {
    if let Some(a) = arr.as_any().downcast_ref::<StringArray>() {
        return Ok((0..a.len()).map(|i| a.value(i).to_string()).collect());
    }
    if let Some(a) = arr.as_any().downcast_ref::<StringViewArray>() {
        return Ok((0..a.len()).map(|i| a.value(i).to_string()).collect());
    }
    bail!(
        "options element is not a string list: {:?}",
        arr.data_type()
    )
}

/// Decodes a MMLU-Pro parquet split into raw rows, enforcing the eight-column
/// schema and the per-row guards (option count 3..=10, answer/answer_index
/// consistency, non-empty text fields). The raw rows are UNTRIMMED and
/// UNDEDUPED — those are conversion-step concerns.
pub fn decode_parquet(path: &Path) -> Result<Vec<MmluProRawRow>> {
    let file = File::open(path).with_context(|| format!("opening parquet {}", path.display()))?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file)
        .with_context(|| format!("reading parquet metadata {}", path.display()))?;
    let mut reader = builder
        .build()
        .with_context(|| format!("building parquet reader {}", path.display()))?;

    let mut rows = Vec::new();
    let mut schema_checked = false;
    for (i, batch) in reader.by_ref().enumerate() {
        let batch =
            batch.with_context(|| format!("decoding parquet batch {i} of {}", path.display()))?;
        if !schema_checked {
            for col in REQUIRED_COLUMNS {
                if batch.column_by_name(col).is_none() {
                    bail!(
                        "{}: parquet is missing the `{col}` column — the upstream schema \
                         changed; re-pin the lock after review",
                        path.display()
                    );
                }
            }
            schema_checked = true;
        }
        let qid = int_column(&batch, "question_id", path)?;
        let aidx = int_column(&batch, "answer_index", path)?;
        let question = column(&batch, "question", path)?;
        let answer = column(&batch, "answer", path)?;
        let cot = column(&batch, "cot_content", path)?;
        let category = column(&batch, "category", path)?;
        let src = column(&batch, "src", path)?;
        let options = batch
            .column_by_name("options")
            .with_context(|| format!("batch {i}: missing `options` column"))?;
        let options = options
            .as_any()
            .downcast_ref::<ListArray>()
            .with_context(|| format!("batch {i}: `options` is not a list column"))?;

        for r in 0..batch.num_rows() {
            let line = i + r; // 0-based row label for error messages
            if qid.is_null(r) {
                bail!("{}: row {line}: null question_id", path.display());
            }
            if aidx.is_null(r) {
                bail!("{}: row {line}: null answer_index", path.display());
            }
            if options.is_null(r) {
                bail!("{}: row {line}: null options", path.display());
            }
            let question_id = qid.value(r);
            let answer_index = aidx.value(r);
            let opts = string_list(&options.value(r))
                .with_context(|| format!("{}: row {line}: options", path.display()))?;
            let answer = string_at(answer, r)?;

            // Option-count guard: 3..=10 (21 legacy 3-option rows are valid).
            if opts.len() < MIN_OPTIONS || opts.len() > MAX_OPTIONS {
                bail!(
                    "{}: row {line} (question_id {question_id}): {} options is outside the \
                     {MIN_OPTIONS}..={MAX_OPTIONS} range",
                    path.display(),
                    opts.len()
                );
            }
            // answer_index must be in range and agree with the answer letter.
            if answer_index < 0 || answer_index as usize >= opts.len() {
                bail!(
                    "{}: row {line} (question_id {question_id}): answer_index {answer_index} \
                     is outside 0..{}",
                    path.display(),
                    opts.len()
                );
            }
            let expected_letter = (b'A' + answer_index as u8) as char;
            if !answer.starts_with(expected_letter) || answer.chars().count() != 1 {
                bail!(
                    "{}: row {line} (question_id {question_id}): answer `{answer}` does not \
                     match answer_index {answer_index} (expected `{expected_letter}`)",
                    path.display()
                );
            }
            let question = string_at(question, r)?;
            if question.trim().is_empty() {
                bail!(
                    "{}: row {line} (question_id {question_id}): empty question",
                    path.display()
                );
            }
            let category = string_at(category, r)?;
            if category.trim().is_empty() {
                bail!(
                    "{}: row {line} (question_id {question_id}): empty category",
                    path.display()
                );
            }
            let src = string_at(src, r)?;
            if src.trim().is_empty() {
                bail!(
                    "{}: row {line} (question_id {question_id}): empty src",
                    path.display()
                );
            }

            rows.push(MmluProRawRow {
                question_id,
                question,
                options: opts,
                answer,
                answer_index,
                cot_content: string_at(cot, r)?,
                category,
                src,
            });
        }
    }
    if !schema_checked {
        bail!("{}: parquet contains no batches", path.display());
    }
    Ok(rows)
}

fn column<'b>(
    batch: &'b arrow_array::RecordBatch,
    name: &str,
    path: &Path,
) -> Result<&'b ArrayRef> {
    batch
        .column_by_name(name)
        .with_context(|| format!("{}: missing `{name}` column", path.display()))
}

fn int_column<'a>(
    batch: &'a arrow_array::RecordBatch,
    name: &str,
    path: &Path,
) -> Result<&'a Int64Array> {
    batch
        .column_by_name(name)
        .and_then(|c| c.as_any().downcast_ref::<Int64Array>())
        .with_context(|| format!("{}: `{name}` is not an int64 column", path.display()))
}

/// The emitted TEST-pool record: seven fields, deliberately WITHOUT
/// `cot_content` (the test split's CoT is empty by design, and no example
/// answers may leak into the pool). Field order is the JSON field order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct TestRecord {
    question_id: i64,
    question: String,
    options: Vec<String>,
    answer: String,
    answer_index: u8,
    category: String,
    src: String,
}

/// The emitted VALIDATION-exemplar record: the test record plus `cot_content`
/// (the 5-shot CoT exemplar source). Field order is the JSON field order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct ValidationRecord {
    question_id: i64,
    question: String,
    options: Vec<String>,
    answer: String,
    answer_index: u8,
    cot_content: String,
    category: String,
    src: String,
}

/// The per-source attribution bucket: the `src` prefix before the first `-`
/// (`ori_mmlu-business_ethics` -> `ori_mmlu`).
pub fn source_bucket(src: &str) -> &str {
    src.split_once('-').map(|(prefix, _)| prefix).unwrap_or(src)
}

/// Converts decoded TEST rows into the pool JSONL at `jsonl_path`.
///
/// Pipeline: trim the question, every option, and the answer (the pinned trim
/// policy — see the module header), ASSERT `question_id` uniqueness (the
/// identity key is unique per split; a duplicate is drift and a hard error,
/// matching GPQA's duplicate-`Record ID` gate), and emit one record per row.
/// The dedupe key is the id, NEVER the question text: 200 exact-text duplicate
/// groups (231 extra rows) are distinct questions, so a text dedupe would
/// wrongly drop real questions. Returns the tallies (questions, categories,
/// source buckets).
pub fn convert_test(rows: &[MmluProRawRow], jsonl_path: &Path) -> Result<MmluProTestStats> {
    let out =
        File::create(jsonl_path).with_context(|| format!("creating {}", jsonl_path.display()))?;
    let mut writer = BufWriter::new(out);
    let mut stats = MmluProTestStats::default();
    let mut seen_ids: HashSet<i64> = HashSet::with_capacity(rows.len());

    for (idx, row) in rows.iter().enumerate() {
        if !seen_ids.insert(row.question_id) {
            // question_id is the identity key and unique per split: a duplicate
            // is drift, not something to silently keep-first. (Upstream the ids
            // are unique, so this never fires on the pinned artifact.)
            bail!(
                "{}: row {idx} (question_id {}): duplicate question_id — question_id is the \
                 identity key and unique per split, so a duplicate is drift; re-pin the lock \
                 after review",
                jsonl_path.display(),
                row.question_id
            );
        }
        let record = TestRecord {
            question_id: row.question_id,
            question: row.question.trim().to_string(),
            options: row.options.iter().map(|o| o.trim().to_string()).collect(),
            answer: row.answer.trim().to_string(),
            answer_index: row.answer_index as u8,
            category: row.category.clone(),
            src: row.src.clone(),
        };
        serde_json::to_string(&record)
            .context("serializing MMLU-Pro test record")
            .and_then(|line| writeln!(writer, "{line}").context("writing test JSONL record"))
            .with_context(|| format!("{}: row {idx}", jsonl_path.display()))?;
        stats.questions += 1;
        *stats.categories.entry(row.category.clone()).or_insert(0) += 1;
        *stats
            .sources
            .entry(source_bucket(&row.src).to_string())
            .or_insert(0) += 1;
    }
    writer.flush()?;
    if stats.questions == 0 {
        bail!(
            "{}: no test questions survived conversion",
            jsonl_path.display()
        );
    }
    Ok(stats)
}

/// Converts decoded VALIDATION rows into the exemplar JSONL at `jsonl_path`.
///
/// Same trim (question + each option + answer) and uniqueness-assert on
/// `question_id` as the test split, but the record keeps `cot_content` —
/// passed through VERBATIM, since it is the 5-shot CoT exemplar source — and
/// every row's CoT must be non-empty. Returns the number of validation
/// exemplars.
pub fn convert_validation(rows: &[MmluProRawRow], jsonl_path: &Path) -> Result<u64> {
    let out =
        File::create(jsonl_path).with_context(|| format!("creating {}", jsonl_path.display()))?;
    let mut writer = BufWriter::new(out);
    let mut seen_ids: HashSet<i64> = HashSet::with_capacity(rows.len());
    let mut count = 0u64;

    for (idx, row) in rows.iter().enumerate() {
        if !seen_ids.insert(row.question_id) {
            // Same uniqueness assert as the test split: the id is the identity
            // key, unique per split; a duplicate is drift.
            bail!(
                "{}: row {idx} (question_id {}): duplicate question_id — question_id is the \
                 identity key and unique per split, so a duplicate is drift; re-pin the lock \
                 after review",
                jsonl_path.display(),
                row.question_id
            );
        }
        if row.cot_content.trim().is_empty() {
            bail!(
                "{}: row {idx} (question_id {}): validation cot_content is empty — the dev \
                 split is the exemplar source and every row must carry CoT",
                jsonl_path.display(),
                row.question_id
            );
        }
        let record = ValidationRecord {
            question_id: row.question_id,
            question: row.question.trim().to_string(),
            options: row.options.iter().map(|o| o.trim().to_string()).collect(),
            answer: row.answer.trim().to_string(),
            answer_index: row.answer_index as u8,
            cot_content: row.cot_content.clone(),
            category: row.category.clone(),
            src: row.src.clone(),
        };
        serde_json::to_string(&record)
            .context("serializing MMLU-Pro validation record")
            .and_then(|line| writeln!(writer, "{line}").context("writing validation JSONL record"))
            .with_context(|| format!("{}: row {idx}", jsonl_path.display()))?;
        count += 1;
    }
    writer.flush()?;
    if count == 0 {
        bail!(
            "{}: no validation exemplars survived conversion",
            jsonl_path.display()
        );
    }
    Ok(count)
}

/// Looks up a staged pin by stage name with a dataset-specific error.
pub fn staged_pin<'a>(entry: &'a DatasetLock, stage: &str) -> Result<&'a StagedFile> {
    entry.staged.get(stage).with_context(|| {
        format!("mmlupro lock entry is missing the `staged.{stage}` pin; regenerate it with repin")
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use arrow_array::builder::{ListBuilder, StringBuilder};
    use arrow_array::RecordBatch;
    use parquet::arrow::arrow_writer::ArrowWriter;

    /// A synthetic raw row for the conversion-logic tests. Eight positional
    /// arguments mirror the eight-column parquet schema the row represents.
    #[allow(clippy::too_many_arguments)]
    fn raw(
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

    /// Synthesize a MMLU-Pro-shaped parquet file (the eight-column schema) so the
    /// decode path is exercised hermetically.
    fn write_parquet(path: &Path, rows: &[MmluProRawRow]) {
        let qid = Int64Array::from(rows.iter().map(|r| r.question_id).collect::<Vec<_>>());
        let question =
            StringArray::from(rows.iter().map(|r| r.question.as_str()).collect::<Vec<_>>());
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
        let category =
            StringArray::from(rows.iter().map(|r| r.category.as_str()).collect::<Vec<_>>());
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
        let file = File::create(path).expect("create fixture parquet");
        let mut writer =
            ArrowWriter::try_new(file, batch.schema(), None).expect("ArrowWriter opens");
        writer.write(&batch).expect("write fixture batch");
        writer.close().expect("close fixture parquet");
    }

    fn jsonl_lines(path: &Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(path)
            .expect("read jsonl")
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).expect("jsonl line parses"))
            .collect()
    }

    // =========================================================================
    // source bucketing
    // =========================================================================

    #[test]
    fn source_bucket_takes_the_prefix_before_the_first_dash() {
        assert_eq!(source_bucket("ori_mmlu-business_ethics"), "ori_mmlu");
        assert_eq!(source_bucket("stemez-Chemistry"), "stemez");
        assert_eq!(source_bucket("theoremQA-Math"), "theoremQA");
        assert_eq!(source_bucket("scibench-atkins"), "scibench");
        assert_eq!(source_bucket("cot_lib-formal_logic"), "cot_lib");
        // A src with no dash buckets to itself.
        assert_eq!(source_bucket("standalone"), "standalone");
    }

    // =========================================================================
    // test-split conversion: trim, dedupe-by-id, seven-field records, stats
    // =========================================================================

    #[test]
    fn convert_test_trims_text_fields_and_tracks_stats() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("mmlupro-test.jsonl");
        let rows = vec![
            // Whitespace on the question, on the options, AND on the answer:
            // the pinned trim policy trims question + each option + answer.
            raw(
                1,
                "  First question  ",
                &["alpha ", " beta", "gamma"],
                " C ",
                2,
                "",
                "math",
                "ori_mmlu-algebra",
            ),
            // Another category + source bucket.
            raw(
                2,
                "Second question",
                &["p", "q", "r", "s"],
                "B",
                1,
                "",
                "physics",
                "stemez-Mechanics",
            ),
        ];

        let stats = convert_test(&rows, &out).expect("convert_test succeeds");
        assert_eq!(stats.questions, 2);
        assert_eq!(stats.categories.get("math"), Some(&1));
        assert_eq!(stats.categories.get("physics"), Some(&1));
        assert_eq!(stats.sources.get("ori_mmlu"), Some(&1));
        assert_eq!(stats.sources.get("stemez"), Some(&1));

        let records = jsonl_lines(&out);
        assert_eq!(records.len(), 2);
        // First record: question, options, and answer are all trimmed.
        assert_eq!(records[0]["question"].as_str().unwrap(), "First question");
        let opts = records[0]["options"].as_array().unwrap();
        assert_eq!(opts[0].as_str().unwrap(), "alpha");
        assert_eq!(opts[1].as_str().unwrap(), "beta");
        assert_eq!(opts[2].as_str().unwrap(), "gamma");
        assert_eq!(records[0]["answer"].as_str().unwrap(), "C");
        // Seven fields, and NO cot_content key (no example answers leak in).
        assert_eq!(records[0].get("cot_content"), None);
        let mut keys: Vec<&str> = records[0]
            .as_object()
            .unwrap()
            .keys()
            .map(|k| k.as_str())
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "answer",
                "answer_index",
                "category",
                "options",
                "question",
                "question_id",
                "src"
            ]
        );
        assert_eq!(records[0]["question_id"].as_i64().unwrap(), 1);
        assert_eq!(records[0]["answer_index"].as_u64().unwrap(), 2);
    }

    #[test]
    fn convert_test_never_dedupes_by_question_text() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("mmlupro-test.jsonl");
        // Two rows with IDENTICAL question text but DISTINCT ids: both must
        // survive (text dedupe would wrongly drop one — the 200-group case).
        let rows = vec![
            raw(
                10,
                "Same text",
                &["a", "b", "c"],
                "A",
                0,
                "",
                "math",
                "ori_mmlu-x",
            ),
            raw(
                11,
                "Same text",
                &["a", "b", "c"],
                "A",
                0,
                "",
                "math",
                "ori_mmlu-x",
            ),
        ];
        let stats = convert_test(&rows, &out).unwrap();
        assert_eq!(
            stats.questions, 2,
            "distinct ids survive even with identical text"
        );
        let records = jsonl_lines(&out);
        let ids: Vec<i64> = records
            .iter()
            .map(|r| r["question_id"].as_i64().unwrap())
            .collect();
        assert_eq!(ids, vec![10, 11]);
    }

    #[test]
    fn convert_test_rejects_duplicate_question_id() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("mmlupro-test.jsonl");
        // question_id is the identity key and unique per split: a duplicate is
        // drift and a hard error, never a silent keep-first.
        let rows = vec![
            raw(
                7,
                "First",
                &["a", "b", "c"],
                "A",
                0,
                "",
                "math",
                "ori_mmlu-x",
            ),
            raw(
                7,
                "Second",
                &["d", "e", "f", "g"],
                "B",
                1,
                "",
                "math",
                "ori_mmlu-x",
            ),
        ];
        let err = convert_test(&rows, &out).unwrap_err();
        assert!(
            format!("{err:#}").contains("duplicate question_id"),
            "must report the duplicate identity key: {err:#}"
        );
    }

    #[test]
    fn convert_validation_rejects_duplicate_question_id() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("mmlupro-validation.jsonl");
        let cot = "A: Let's think step by step. The answer is (A).";
        let rows = vec![
            raw(
                3,
                "First",
                &["a", "b", "c"],
                "A",
                0,
                cot,
                "math",
                "cot_lib-x",
            ),
            raw(
                3,
                "Second",
                &["d", "e", "f"],
                "B",
                1,
                cot,
                "math",
                "cot_lib-x",
            ),
        ];
        let err = convert_validation(&rows, &out).unwrap_err();
        assert!(
            format!("{err:#}").contains("duplicate question_id"),
            "must report the duplicate identity key: {err:#}"
        );
    }

    // =========================================================================
    // validation-split conversion: CoT is required, eight-field records
    // =========================================================================

    #[test]
    fn convert_validation_requires_nonempty_cot_and_emits_eight_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("mmlupro-validation.jsonl");
        let rows = vec![raw(
            0,
            "Validation question",
            &["a", "b", "c", "d"],
            "B",
            1,
            "A: Let's think step by step. Because B. The answer is (B).",
            "math",
            "cot_lib-algebra",
        )];
        let count = convert_validation(&rows, &out).expect("convert_validation succeeds");
        assert_eq!(count, 1);
        let records = jsonl_lines(&out);
        assert_eq!(records.len(), 1);
        assert!(records[0]["cot_content"]
            .as_str()
            .unwrap()
            .starts_with("A: Let's think step by step."));
        let mut keys: Vec<&str> = records[0]
            .as_object()
            .unwrap()
            .keys()
            .map(|k| k.as_str())
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "answer",
                "answer_index",
                "category",
                "cot_content",
                "options",
                "question",
                "question_id",
                "src"
            ]
        );
    }

    #[test]
    fn convert_validation_rejects_empty_cot() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("mmlupro-validation.jsonl");
        let rows = vec![raw(
            0,
            "Validation question",
            &["a", "b", "c", "d"],
            "B",
            1,
            "   ", // whitespace-only CoT: rejected
            "math",
            "cot_lib-algebra",
        )];
        let err = convert_validation(&rows, &out).unwrap_err();
        assert!(
            format!("{err:#}").contains("cot_content is empty"),
            "must name the empty-CoT failure: {err:#}"
        );
    }

    // =========================================================================
    // parquet decode: schema, option-range guard, answer/answer_index agreement
    // =========================================================================

    #[test]
    fn decode_parquet_round_trips_and_accepts_three_option_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let pq = tmp.path().join("test.parquet");
        write_parquet(
            &pq,
            &[
                // A 3-option row (the 21 legacy rows) must be ACCEPTED.
                raw(
                    70,
                    "Three options",
                    &["a", "b", "c"],
                    "B",
                    1,
                    "",
                    "business",
                    "ori_mmlu-x",
                ),
                // A 10-option row.
                raw(
                    71,
                    "Ten options",
                    &["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"],
                    "J",
                    9,
                    "",
                    "business",
                    "ori_mmlu-y",
                ),
            ],
        );
        let rows = decode_parquet(&pq).expect("decode succeeds");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].question_id, 70);
        assert_eq!(rows[0].options.len(), 3);
        assert_eq!(rows[1].options.len(), 10);
    }

    #[test]
    fn decode_parquet_rejects_option_count_outside_3_to_10() {
        let tmp = tempfile::tempdir().unwrap();
        // Two options: below the range.
        let pq = tmp.path().join("two.parquet");
        write_parquet(
            &pq,
            &[raw(
                1,
                "Too few",
                &["a", "b"],
                "A",
                0,
                "",
                "math",
                "ori_mmlu-x",
            )],
        );
        let err = decode_parquet(&pq).unwrap_err();
        assert!(
            format!("{err:#}").contains("outside the 3..=10 range"),
            "must report the range violation: {err:#}"
        );

        // Eleven options: above the range.
        let pq2 = tmp.path().join("eleven.parquet");
        write_parquet(
            &pq2,
            &[raw(
                2,
                "Too many",
                &["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k"],
                "K",
                10,
                "",
                "math",
                "ori_mmlu-x",
            )],
        );
        let err = decode_parquet(&pq2).unwrap_err();
        assert!(
            format!("{err:#}").contains("outside the 3..=10 range"),
            "must report the range violation: {err:#}"
        );
    }

    #[test]
    fn decode_parquet_rejects_answer_index_mismatch_and_out_of_range() {
        let tmp = tempfile::tempdir().unwrap();
        // answer says B but answer_index is 2 (C): mismatch.
        let pq = tmp.path().join("mismatch.parquet");
        write_parquet(
            &pq,
            &[raw(
                1,
                "Mismatch",
                &["a", "b", "c"],
                "B",
                2,
                "",
                "math",
                "ori_mmlu-x",
            )],
        );
        let err = decode_parquet(&pq).unwrap_err();
        assert!(
            format!("{err:#}").contains("does not match answer_index"),
            "must report the letter/index mismatch: {err:#}"
        );

        // answer_index beyond the option count: out of range.
        let pq2 = tmp.path().join("oor.parquet");
        write_parquet(
            &pq2,
            &[raw(
                1,
                "Out of range",
                &["a", "b", "c"],
                "C",
                5,
                "",
                "math",
                "ori_mmlu-x",
            )],
        );
        let err = decode_parquet(&pq2).unwrap_err();
        assert!(
            format!("{err:#}").contains("answer_index 5 is outside"),
            "must report the out-of-range index: {err:#}"
        );
    }

    #[test]
    fn decode_parquet_rejects_a_missing_column() {
        let tmp = tempfile::tempdir().unwrap();
        let pq = tmp.path().join("missing.parquet");
        // A parquet with only three columns: the schema guard must fire.
        let qid = Int64Array::from(vec![1i64]);
        let question = StringArray::from(vec!["q"]);
        let answer = StringArray::from(vec!["A"]);
        let batch = RecordBatch::try_from_iter(vec![
            ("question_id", Arc::new(qid) as ArrayRef),
            ("question", Arc::new(question) as ArrayRef),
            ("answer", Arc::new(answer) as ArrayRef),
        ])
        .unwrap();
        let file = File::create(&pq).unwrap();
        let mut writer = ArrowWriter::try_new(file, batch.schema(), None).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();

        let err = decode_parquet(&pq).unwrap_err();
        assert!(
            format!("{err:#}").contains("missing the `options` column")
                || format!("{err:#}").contains("missing the `"),
            "must report the missing column: {err:#}"
        );
    }

    // =========================================================================
    // HF URL derivation
    // =========================================================================

    #[test]
    fn artifact_url_builds_the_hf_resolve_url() {
        let source = crate::lock::SourceLock {
            repo: REPO.to_string(),
            revision: "b189ec765aa7ed75c8acfea42df31fdae71f97be".to_string(),
        };
        let url = artifact_url(&source, TEST_PARQUET_PATH).unwrap();
        assert_eq!(
            url,
            "https://huggingface.co/datasets/TIGER-Lab/MMLU-Pro/resolve/\
             b189ec765aa7ed75c8acfea42df31fdae71f97be/data/test-00000-of-00001.parquet"
        );
    }

    #[test]
    fn artifact_url_rejects_non_hf_repos() {
        let source = crate::lock::SourceLock {
            repo: "https://github.com/some/repo".to_string(),
            revision: "abc".to_string(),
        };
        assert!(artifact_url(&source, "data/x.parquet").is_err());
    }
}
