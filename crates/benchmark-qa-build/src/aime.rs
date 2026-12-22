//! AIME sourcing: parquet decoding, truncation exclusion, and JSONL conversion.
//!
//! Facts pinned 2026-12-21 against the LIVE artifact at revision
//! `8836c8d579b5b303336c0ce12b91288ee2a8b0cf` (re-verified at the pin gate):
//!
//! * HF `Pandores/aime-1983-2025` @ `8836c8d5…`; the single parquet lives at
//!   `data/train-00000-of-00001.parquet` (4,755,884 bytes, sha256
//!   `04630853…`). The dataset declares **NO license tag**; the content derives
//!   from the AoPS Wiki "AIME Problems and Solutions" page and the problems are
//!   copyrighted © by the Mathematical Association of America (MAA). The lock
//!   carries the revision, the sha256, the AoPS provenance, the MAA copyright,
//!   and a research-use note.
//! * Schema columns (in order): `year` (int64), `index` (int64), `part`
//!   (string), `problem` (string), `solutions` (list<string>), `answer`
//!   (int64), `all_answers` (list<int64>), `note` (string). The converter
//!   READS year/index/part/problem/answer/all_answers and only existence-checks
//!   `solutions`/`note` (spec: `note` is "ignored at conversion"); a missing or
//!   retyped column means the upstream layout changed — fail and re-pin.
//! * 1,035 rows; years 1983–2025 complete (43 years): 1983–1999 are
//!   single-sitting (15/yr, `part` = the literal string `"AIME"`, ×255 — NOT
//!   null, correcting the earlier spec assumption), 2000–2025 are two sittings
//!   (`part` = `"AIME I"` / `"AIME II"`, ×390 each); index 1–15 exact per
//!   (year, part). Answers are integers in 0–999 (actual range 0–997) and
//!   1,035/1,035 match the official AoPS answer keys. `answer` always equals
//!   `all_answers[0]`. Exactly ONE multi-answer problem: 2022 AIME II #8 →
//!   [80, 81] (AoPS key: "080 or 081 (both were accepted)").
//! * **15 truncated statements are EXCLUDED** (operator decision 3, 2026-12-21:
//!   display math/condition lists lost by the scraper; answers still
//!   AoPS-verified; repair-at-build was rejected — AoPS is Cloudflare-blocked
//!   and Wayback is a fragile build dependency) → the shipped denominator is
//!   **1,020**. The exclusion list is pinned in
//!   [`EXCLUSIONS`] and mirrored in the lock's `groups.excluded` (keyed by the
//!   row's id); every entry must match exactly one decoded row or conversion
//!   fails (a vanished exclusion key is drift).
//! * **Trim policy**: strip a trailing `==Video Solution` marker (a wiki
//!   section heading the scraper left attached — on the pinned artifact exactly
//!   one row carries it: 2024 AIME I #5), then trailing whitespace (50 rows end
//!   in a stray `\n`; none carry leading whitespace). Everything else — LaTeX,
//!   the 51 rows' intact `[asy]` figure code — is preserved VERBATIM; the
//!   converter never rewrites problem internals.
//! * **ID scheme** (task-12a, per the plan; recorded in the lock's
//!   `id_scheme`): pre-2000 single-sitting `{year}-{index:02}` (e.g.
//!   `1983-01`); 2000+ AIME I `{year}-i{index:02}`, AIME II
//!   `{year}-ii{index:02}` (e.g. `2025-i07`, `2025-ii08`). The year is the
//!   leading segment, so it stays recoverable for year-subset scheduling.
//!   NOTE: the spec's older sketch shows `{year}-i-{index:02}` (dashed, e.g.
//!   `2025-i-07`); the plan and the task order both specify the undashed form
//!   implemented here, and the lock records the implemented template.
//! * **Record shape** (`aime.jsonl`, one JSON object per line, field order =
//!   declaration order): `id` (string), `year` (STRING — review decision N1),
//!   `part` (null for single-sitting, else `"AIME I"`/`"AIME II"`), `index`
//!   (1–15), `problem` (trimmed per the policy above), `accepted_answers`
//!   (non-empty list, 0–999, upstream order preserved).
//!
//! The converter is hermetic: it reads only the decoded rows handed to it and
//! writes only the staged JSONL; every guard is a hard error carrying a
//! re-pin instruction, mirroring the GPQA/MMLU-Pro pattern.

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
pub const DATASET: &str = "aime";

/// Upstream repository (Hugging Face dataset channel — the pinned
/// distribution channel; the dataset declares NO license tag).
pub const REPO: &str = "https://huggingface.co/datasets/Pandores/aime-1983-2025";

/// Repo-relative path of the train parquet at the pinned revision.
pub const PARQUET_PATH: &str = "data/train-00000-of-00001.parquet";

/// Cache file name for the downloaded parquet (flat under the dataset cache
/// dir; the repo path keeps its `data/` prefix only in the URL).
pub const CACHE_NAME: &str = "train.parquet";

/// Staged bundle file name of the converted pool.
pub const JSONL_STAGE_NAME: &str = "aime.jsonl";

/// First year with two sittings (AIME I + AIME II); years before this are
/// single-sitting with `part` = `"AIME"`.
pub const FIRST_TWO_SITTING_YEAR: i64 = 2000;

/// The raw `part` values the pinned artifact carries (and the only ones the
/// converter accepts): pre-2000 single-sitting is the literal string
/// `"AIME"`; 2000+ carries `"AIME I"` / `"AIME II"`.
const PART_SINGLE: &str = "AIME";
const PART_I: &str = "AIME I";
const PART_II: &str = "AIME II";

/// Group label for the single-sitting part in the lock's `groups.parts`.
const PART_SINGLE_LABEL: &str = "single_sitting";

/// The eight schema columns the converter checks, in parquet order. A missing
/// column means the upstream layout changed; fail and re-pin after review.
const REQUIRED_COLUMNS: [&str; 8] = [
    "year",
    "index",
    "part",
    "problem",
    "solutions",
    "answer",
    "all_answers",
    "note",
];

/// The 15 truncated statements excluded per operator decision 3 (2026-12-21),
/// as (year, raw `part`, index). Pre-2000 rows carry the literal part string
/// `"AIME"`. Every entry must match exactly one decoded row: a vanished key is
/// drift and a hard error. Mirrored in the lock's `groups.excluded`, keyed by
/// the excluded row's id.
pub const EXCLUSIONS: &[(i64, &str, i64)] = &[
    (1984, PART_SINGLE, 15),
    (1986, PART_SINGLE, 4),
    (1989, PART_SINGLE, 3),
    (1989, PART_SINGLE, 10),
    (1989, PART_SINGLE, 14),
    (1990, PART_SINGLE, 4),
    (1991, PART_SINGLE, 7),
    (1994, PART_SINGLE, 13),
    (2000, PART_II, 7),
    (2000, PART_II, 15),
    (2008, PART_II, 15),
    (2010, PART_II, 8),
    (2013, PART_I, 2),
    (2023, PART_I, 15),
    (2024, PART_II, 9),
];

/// One decoded AIME parquet row (the six read columns; `solutions`/`note` are
/// existence-checked only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AimeRawRow {
    pub year: i64,
    /// The RAW part string: `"AIME"` (pre-2000 single-sitting), `"AIME I"`, or
    /// `"AIME II"`. Never null in the pinned artifact; a null is drift.
    pub part: String,
    pub index: i64,
    pub problem: String,
    pub answer: i64,
    /// The accepted-answer set (upstream order preserved; always non-empty;
    /// `answer` equals `all_answers[0]` on the pinned artifact).
    pub all_answers: Vec<i64>,
}

/// Tallies from converting the decoded rows into the staged pool.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AimeStats {
    /// Shipped questions (the embedded pool size; 1,020 on the pinned artifact).
    pub questions: u64,
    /// Raw decoded rows (1,035 on the pinned artifact).
    pub raw_rows: u64,
    /// Rows dropped by the truncation exclusion (15 on the pinned artifact).
    pub excluded_rows: u64,
    /// Shipped count per year (year string -> count; 43 entries).
    pub years: BTreeMap<String, u32>,
    /// Shipped count per normalized part (`single_sitting` / `AIME I` /
    /// `AIME II` -> count).
    pub parts: BTreeMap<String, u32>,
    /// The excluded rows keyed by the id they WOULD have had (id -> 1);
    /// pins the exclusion list in the lock for review.
    pub excluded: BTreeMap<String, u32>,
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
/// the reader's string-layout choice. `None` when the value is null.
fn string_at(arr: &ArrayRef, row: usize) -> Result<Option<String>> {
    if let Some(a) = arr.as_any().downcast_ref::<StringArray>() {
        return Ok((!a.is_null(row)).then(|| a.value(row).to_string()));
    }
    if let Some(a) = arr.as_any().downcast_ref::<StringViewArray>() {
        return Ok((!a.is_null(row)).then(|| a.value(row).to_string()));
    }
    bail!("column is not a string array: {:?}", arr.data_type())
}

/// Normalizes the RAW part string to its staged representation: `None` for the
/// pre-2000 single-sitting literal `"AIME"`, else the `"AIME I"`/`"AIME II"`
/// label. An unknown value is drift and a hard error.
fn normalized_part(part: &str) -> Result<Option<&'static str>> {
    match part {
        PART_SINGLE => Ok(None),
        PART_I => Ok(Some(PART_I)),
        PART_II => Ok(Some(PART_II)),
        other => bail!(
            "unknown AIME part `{other}`: the pinned layout carries only \
             `\"AIME\"` (pre-2000 single-sitting), `\"AIME I\"` and `\"AIME II\"`; \
             this is drift — re-pin the lock after review"
        ),
    }
}

/// The group label for a normalized part (the lock's `groups.parts` key).
fn part_label(part: Option<&'static str>) -> &'static str {
    part.unwrap_or(PART_SINGLE_LABEL)
}

/// Assigns the question id: pre-2000 single-sitting `{year}-{index:02}`;
/// AIME I `{year}-i{index:02}`; AIME II `{year}-ii{index:02}`. The year is
/// the leading segment, so it stays recoverable for year-subset scheduling.
fn question_id(year: i64, part: Option<&str>, index: i64) -> Result<String> {
    match part {
        None => Ok(format!("{year}-{index:02}")),
        Some(PART_I) => Ok(format!("{year}-i{index:02}")),
        Some(PART_II) => Ok(format!("{year}-ii{index:02}")),
        Some(other) => bail!("cannot build an id for unknown part `{other}`"),
    }
}

/// The pinned trim policy: strip a trailing `==Video Solution` marker (a wiki
/// section heading the scraper left attached; on the pinned artifact exactly
/// one row carries it — 2024 AIME I #5), then trailing whitespace (50 rows end
/// in a stray `\n`; none carry leading whitespace). Problem INTERNALS — LaTeX,
/// `[asy]` figure code — are never touched. The leading `trim_end` makes the
/// marker strip robust to a trailing newline after the marker.
fn trim_problem(problem: &str) -> String {
    problem
        .trim_end()
        .trim_end_matches("==Video Solution")
        .trim_end()
        .to_string()
}

/// Decodes the AIME parquet into raw rows, enforcing the eight-column schema
/// and the per-row pinned-shape guards (non-null scalars, known `part` values,
/// the year<2000 ⇔ `"AIME"` biconditional, index 1–15, a non-empty accepted
/// set in 0–999 with distinct members whose first entry is `answer`, a
/// non-blank problem, and uniqueness of the (year, part, index) sitting key).
/// The raw rows are UNTRIMMED and UNEXCLUDED — those are conversion-step
/// concerns.
pub fn decode_parquet(path: &Path) -> Result<Vec<AimeRawRow>> {
    let file = File::open(path).with_context(|| format!("opening parquet {}", path.display()))?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file)
        .with_context(|| format!("reading parquet metadata {}", path.display()))?;
    let mut reader = builder
        .build()
        .with_context(|| format!("building parquet reader {}", path.display()))?;

    let mut rows = Vec::new();
    let mut seen_keys: HashSet<(i64, String, i64)> = HashSet::new();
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
            // The two columns the converter does not READ still pin the layout:
            // a retyped column is as much drift as a removed one.
            for (col, expect_list) in [("solutions", true), ("note", false)] {
                let arr = batch
                    .column_by_name(col)
                    .with_context(|| format!("{}: missing `{col}` column", path.display()))?;
                let ok = if expect_list {
                    arr.as_any().is::<ListArray>()
                } else {
                    let is_string = |a: &ArrayRef| {
                        a.as_any().is::<StringArray>() || a.as_any().is::<StringViewArray>()
                    };
                    is_string(arr)
                };
                if !ok {
                    bail!(
                        "{}: `{col}` changed type ({:?}); the upstream schema changed; \
                         re-pin the lock after review",
                        path.display(),
                        arr.data_type()
                    );
                }
            }
            schema_checked = true;
        }
        let year = int_column(&batch, "year", path)?;
        let index = int_column(&batch, "index", path)?;
        let answer = int_column(&batch, "answer", path)?;
        let part = column(&batch, "part", path)?;
        let problem = column(&batch, "problem", path)?;
        let all_answers = batch
            .column_by_name("all_answers")
            .with_context(|| format!("{}: missing `all_answers` column", path.display()))?;
        let all_answers = all_answers
            .as_any()
            .downcast_ref::<ListArray>()
            .with_context(|| format!("{}: `all_answers` is not a list column", path.display()))?;

        for r in 0..batch.num_rows() {
            let line = i + r; // 0-based row label for error messages
            if year.is_null(r) {
                bail!("{}: row {line}: null year", path.display());
            }
            if index.is_null(r) {
                bail!("{}: row {line}: null index", path.display());
            }
            if answer.is_null(r) {
                bail!("{}: row {line}: null answer", path.display());
            }
            let part_raw = string_at(part, r)?.with_context(|| {
                format!(
                    "{}: row {line}: null part — the pinned layout carries the literal \
                     string `\"AIME\"` pre-2000 (never null); this is drift, re-pin after review",
                    path.display()
                )
            })?;
            let part_raw = part_raw.as_str();
            normalized_part(part_raw).with_context(|| {
                format!("{}: row {line} (year {})", path.display(), year.value(r))
            })?;
            let year_val = year.value(r);
            // The pinned shape: single-sitting (`"AIME"`) exactly before 2000,
            // two sittings (I/II) from 2000 on. A violation is drift.
            if (year_val < FIRST_TWO_SITTING_YEAR) != (part_raw == PART_SINGLE) {
                bail!(
                    "{}: row {line}: year {year_val} with part `{part_raw}` violates the \
                     pinned shape (single-sitting `\"AIME\"` only before 2000); drift — \
                     re-pin the lock after review",
                    path.display()
                );
            }
            let index_val = index.value(r);
            if !(1..=15).contains(&index_val) {
                bail!(
                    "{}: row {line} (year {year_val} {part_raw} #{index_val}): index is \
                     outside 1..=15",
                    path.display()
                );
            }
            if !seen_keys.insert((year_val, part_raw.to_string(), index_val)) {
                bail!(
                    "{}: row {line}: duplicate (year, part, index) = ({year_val}, `{part_raw}`, \
                     {index_val}) — each sitting carries index 1–15 exactly once; drift",
                    path.display()
                );
            }
            let problem_raw = string_at(problem, r)?
                .with_context(|| format!("{}: row {line}: null problem", path.display()))?;
            if problem_raw.trim().is_empty() {
                bail!(
                    "{}: row {line} (year {year_val} {part_raw} #{index_val}): empty problem",
                    path.display()
                );
            }
            if all_answers.is_null(r) {
                bail!(
                    "{}: row {line} (year {year_val} {part_raw} #{index_val}): null \
                     all_answers",
                    path.display()
                );
            }
            let elem = all_answers.value(r);
            let elem = elem
                .as_any()
                .downcast_ref::<Int64Array>()
                .with_context(|| {
                    format!(
                        "{}: row {line}: `all_answers` elements are not int64",
                        path.display()
                    )
                })?;
            if elem.is_empty() {
                bail!(
                    "{}: row {line} (year {year_val} {part_raw} #{index_val}): empty \
                     all_answers — every problem carries at least one accepted answer",
                    path.display()
                );
            }
            let accepted: Vec<i64> = (0..elem.len())
                .map(|k| {
                    if elem.is_null(k) {
                        bail!(
                            "{}: row {line}: null element in all_answers",
                            path.display()
                        );
                    }
                    Ok(elem.value(k))
                })
                .collect::<Result<_>>()?;
            let answer_val = answer.value(r);
            if accepted.first() != Some(&answer_val) {
                bail!(
                    "{}: row {line} (year {year_val} {part_raw} #{index_val}): answer \
                     {answer_val} does not match all_answers[0] ({:?}); the pinned layout \
                     keeps the canonical answer first — drift",
                    path.display(),
                    accepted
                );
            }
            for a in &accepted {
                if !(0..=999).contains(a) {
                    bail!(
                        "{}: row {line} (year {year_val} {part_raw} #{index_val}): accepted \
                         answer {a} is outside 0..=999",
                        path.display()
                    );
                }
            }
            let mut distinct = accepted.clone();
            distinct.sort_unstable();
            distinct.dedup();
            if distinct.len() != accepted.len() {
                bail!(
                    "{}: row {line} (year {year_val} {part_raw} #{index_val}): duplicate \
                     member in all_answers {accepted:?}",
                    path.display()
                );
            }

            rows.push(AimeRawRow {
                year: year_val,
                part: part_raw.to_string(),
                index: index_val,
                problem: problem_raw,
                answer: answer_val,
                all_answers: accepted,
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

/// The emitted pool record: six fields in JSON field order. `year` is a STRING
/// (review decision N1); `part` is null for single-sitting; `accepted_answers`
/// preserves upstream order (2022 AIME II #8 → [80, 81]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct AimeRecord {
    id: String,
    year: String,
    part: Option<String>,
    index: u8,
    problem: String,
    accepted_answers: Vec<u16>,
}

/// Converts decoded rows into the staged pool JSONL at `jsonl_path`.
///
/// Pipeline: drop the 15 truncated statements ([`EXCLUSIONS`]; every entry must
/// match exactly one row), normalize the part (`"AIME"` → single-sitting),
/// assign the id, apply the trim policy, and emit one record per shipped row.
/// Guards: ids unique (the (year, part, index) sitting key is unique, so ids
/// are too — a duplicate is drift), problems non-empty after trim. Returns the
/// tallies (shipped/raw/excluded counts, per-year and per-part coverage, the
/// exclusion list keyed by id).
pub fn convert(rows: &[AimeRawRow], jsonl_path: &Path) -> Result<AimeStats> {
    let out =
        File::create(jsonl_path).with_context(|| format!("creating {}", jsonl_path.display()))?;
    let mut writer = BufWriter::new(out);
    let mut stats = AimeStats::default();
    let mut seen_ids: HashSet<String> = HashSet::with_capacity(rows.len());
    let mut exclusion_hits = [0u32; EXCLUSIONS.len()];
    stats.raw_rows = rows.len() as u64;

    for (idx, row) in rows.iter().enumerate() {
        // Truncation exclusion (operator decision 3): dropped rows still pin
        // in the lock's `groups.excluded`, keyed by the id they would have had.
        let excluded_at = EXCLUSIONS
            .iter()
            .position(|(y, p, i)| *y == row.year && *p == row.part && *i == row.index);
        let part = normalized_part(&row.part)
            .with_context(|| format!("{}: row {idx}", jsonl_path.display()))?;
        if let Some(slot) = excluded_at {
            exclusion_hits[slot] += 1;
            let id = question_id(row.year, part, row.index)
                .with_context(|| format!("{}: row {idx}", jsonl_path.display()))?;
            *stats.excluded.entry(id).or_insert(0) += 1;
            stats.excluded_rows += 1;
            continue;
        }

        let id = question_id(row.year, part, row.index)
            .with_context(|| format!("{}: row {idx}", jsonl_path.display()))?;
        if !seen_ids.insert(id.clone()) {
            // The (year, part, index) sitting key is unique per artifact, so
            // ids are too: a duplicate is drift, never a silent keep-first.
            bail!(
                "{}: row {idx} ({} {} #{}): duplicate id `{id}` — the sitting key is unique, \
                 so a duplicate is drift; re-pin the lock after review",
                jsonl_path.display(),
                row.year,
                row.part,
                row.index
            );
        }
        let problem = trim_problem(&row.problem);
        if problem.is_empty() {
            bail!(
                "{}: row {idx} ({} {} #{}): problem is empty after the trim policy",
                jsonl_path.display(),
                row.year,
                row.part,
                row.index
            );
        }
        // Strict casts: decode guards 0–999 / 1–15, but `convert` is public
        // and may be handed rows directly — an out-of-range value is an error,
        // never a silent truncation.
        let accepted_answers: Vec<u16> = row
            .all_answers
            .iter()
            .map(|a| {
                u16::try_from(*a).with_context(|| {
                    format!(
                        "{}: row {idx}: accepted answer {a} is outside the 0–999 answer range",
                        jsonl_path.display()
                    )
                })
            })
            .collect::<Result<_>>()?;
        let index = u8::try_from(row.index).with_context(|| {
            format!(
                "{}: row {idx}: index {} is outside the 1–15 sitting range",
                jsonl_path.display(),
                row.index
            )
        })?;
        let record = AimeRecord {
            id,
            year: row.year.to_string(),
            part: part.map(|p| p.to_string()),
            index,
            problem,
            accepted_answers,
        };
        serde_json::to_string(&record)
            .context("serializing AIME record")
            .and_then(|line| writeln!(writer, "{line}").context("writing AIME JSONL record"))
            .with_context(|| format!("{}: row {idx}", jsonl_path.display()))?;

        stats.questions += 1;
        *stats.years.entry(row.year.to_string()).or_insert(0) += 1;
        *stats.parts.entry(part_label(part).to_string()).or_insert(0) += 1;
    }

    // Every pinned exclusion must have matched exactly one decoded row: a key
    // that vanished (or matches twice) means the artifact no longer carries
    // the pinned shape — drift, not something to shrug off.
    for (slot, (year, part, index)) in EXCLUSIONS.iter().enumerate() {
        if exclusion_hits[slot] != 1 {
            bail!(
                "{}: exclusion ({year}, `{part}`, #{index}) matched {} rows, expected exactly \
                 1 — the artifact no longer carries the pinned exclusion list; this is drift, \
                 re-pin the lock after review",
                jsonl_path.display(),
                exclusion_hits[slot]
            );
        }
    }

    writer.flush()?;
    if stats.questions == 0 {
        bail!(
            "{}: no AIME questions survived conversion",
            jsonl_path.display()
        );
    }
    Ok(stats)
}

/// Looks up a staged pin by stage name with a dataset-specific error.
pub fn staged_pin<'a>(entry: &'a DatasetLock, stage: &str) -> Result<&'a StagedFile> {
    entry.staged.get(stage).with_context(|| {
        format!("aime lock entry is missing the `staged.{stage}` pin; regenerate it with repin")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use arrow_array::builder::{Int64Builder, ListBuilder, StringBuilder};
    use arrow_array::RecordBatch;
    use parquet::arrow::arrow_writer::ArrowWriter;

    /// A synthetic raw row for the conversion-logic tests (six positional
    /// arguments mirror the six read columns the row represents).
    fn raw(
        year: i64,
        part: &str,
        index: i64,
        problem: &str,
        answer: i64,
        all_answers: &[i64],
    ) -> AimeRawRow {
        AimeRawRow {
            year,
            part: part.to_string(),
            index,
            problem: problem.to_string(),
            answer,
            all_answers: all_answers.to_vec(),
        }
    }

    /// One synthetic parquet fixture row: (year, part, index, problem, answer,
    /// all_answers). A named alias keeps the writer signature lint-clean.
    type FixtureRow<'a> = (i64, Option<&'a str>, i64, &'a str, i64, Vec<i64>);

    /// Synthesize an AIME-shaped parquet file (the eight-column schema, in the
    /// pinned column order) so the decode path is exercised hermetically.
    /// `part`/`note` are options so null-shape fixtures can be built.
    fn write_parquet(path: &Path, rows: &[FixtureRow<'_>]) {
        let year = Int64Array::from(rows.iter().map(|r| r.0).collect::<Vec<_>>());
        let index = Int64Array::from(rows.iter().map(|r| r.2).collect::<Vec<_>>());
        let part = StringArray::from(rows.iter().map(|r| r.1).collect::<Vec<_>>());
        let problem = StringArray::from(rows.iter().map(|r| r.3).collect::<Vec<_>>());
        let mut sol_lb = ListBuilder::new(StringBuilder::new());
        let mut aa_lb = ListBuilder::new(Int64Builder::new());
        for r in rows {
            // The converter never reads `solutions`; one entry per row keeps
            // the fixture shape-true.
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
        let file = File::create(path).expect("create fixture parquet");
        let mut writer =
            ArrowWriter::try_new(file, batch.schema(), None).expect("ArrowWriter opens");
        writer.write(&batch).expect("write fixture batch");
        writer.close().expect("close fixture parquet");
    }

    /// The full pinned shape: every year 1983–2025, 15 rows per single-sitting
    /// year and 30 per two-sitting year (1,035 rows), INCLUDING the 15
    /// truncated statements the exclusion list names. Deterministic answers in
    /// 0–999; the one multi-answer row (2022 AIME II #8) carries [80, 81].
    fn full_shape_rows() -> Vec<AimeRawRow> {
        let mut rows = Vec::new();
        for year in 1983..=2025 {
            let parts: &[&str] = if year < FIRST_TWO_SITTING_YEAR {
                &[PART_SINGLE]
            } else {
                &[PART_I, PART_II]
            };
            for part in parts {
                for index in 1..=15 {
                    // 2022 AIME II #8 is the pinned multi-answer problem.
                    let (answer, accepted) = if year == 2022 && *part == PART_II && index == 8 {
                        (80, vec![80, 81])
                    } else {
                        let a = (year + index) % 1000;
                        (a, vec![a])
                    };
                    rows.push(raw(
                        year,
                        part,
                        index,
                        &format!("Problem {year} {part} #{index}"),
                        answer,
                        &accepted,
                    ));
                }
            }
        }
        rows
    }

    fn jsonl_lines(path: &Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(path)
            .expect("read jsonl")
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).expect("jsonl line parses"))
            .collect()
    }

    fn record_for<'a>(records: &'a [serde_json::Value], id: &str) -> &'a serde_json::Value {
        records
            .iter()
            .find(|r| r["id"].as_str() == Some(id))
            .unwrap_or_else(|| panic!("record `{id}` not found in the staged JSONL"))
    }

    // =========================================================================
    // parquet decode: schema, pinned-shape guards
    // =========================================================================

    #[test]
    fn decode_parquet_round_trips_the_eight_column_schema() {
        let tmp = tempfile::tempdir().unwrap();
        let pq = tmp.path().join("train.parquet");
        write_parquet(
            &pq,
            &[
                (1983, Some("AIME"), 1, "Single-sitting problem", 5, vec![5]),
                (
                    2022,
                    Some("AIME II"),
                    8,
                    "Multi-answer problem",
                    80,
                    vec![80, 81],
                ),
            ],
        );
        let rows = decode_parquet(&pq).expect("decode succeeds");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].year, 1983);
        assert_eq!(rows[0].part, "AIME");
        assert_eq!(rows[0].index, 1);
        assert_eq!(rows[0].answer, 5);
        assert_eq!(rows[0].all_answers, vec![5]);
        assert_eq!(rows[1].part, "AIME II");
        assert_eq!(rows[1].all_answers, vec![80, 81]);
    }

    #[test]
    fn decode_parquet_rejects_a_missing_column() {
        let tmp = tempfile::tempdir().unwrap();
        let pq = tmp.path().join("missing.parquet");
        // A parquet with only four columns: the schema guard must fire naming
        // the first missing column.
        let year = Int64Array::from(vec![1983i64]);
        let index = Int64Array::from(vec![1i64]);
        let part = StringArray::from(vec!["AIME"]);
        let problem = StringArray::from(vec!["p"]);
        let batch = RecordBatch::try_from_iter(vec![
            ("year", Arc::new(year) as ArrayRef),
            ("index", Arc::new(index) as ArrayRef),
            ("part", Arc::new(part) as ArrayRef),
            ("problem", Arc::new(problem) as ArrayRef),
        ])
        .unwrap();
        let file = File::create(&pq).unwrap();
        let mut writer = ArrowWriter::try_new(file, batch.schema(), None).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();

        let err = decode_parquet(&pq).unwrap_err();
        assert!(
            format!("{err:#}").contains("missing the `solutions` column"),
            "must report the first missing column: {err:#}"
        );
    }

    #[test]
    fn decode_parquet_rejects_null_part() {
        let tmp = tempfile::tempdir().unwrap();
        let pq = tmp.path().join("nullpart.parquet");
        // The pre-2000 part is the literal string "AIME", never null: a null
        // is drift and must fail loudly.
        write_parquet(&pq, &[(1983, None, 1, "p", 5, vec![5])]);
        let err = decode_parquet(&pq).unwrap_err();
        assert!(
            format!("{err:#}").contains("null part"),
            "must report the null part: {err:#}"
        );
    }

    #[test]
    fn decode_parquet_rejects_unknown_and_mismatched_parts() {
        let tmp = tempfile::tempdir().unwrap();
        // An unknown part value: drift.
        let pq = tmp.path().join("unknown.parquet");
        write_parquet(&pq, &[(1983, Some("AIME III"), 1, "p", 5, vec![5])]);
        let err = decode_parquet(&pq).unwrap_err();
        assert!(
            format!("{err:#}").contains("unknown AIME part"),
            "must report the unknown part: {err:#}"
        );

        // The year<2000 ⇔ "AIME" biconditional, both directions.
        let pq2 = tmp.path().join("mismatch1.parquet");
        write_parquet(&pq2, &[(1999, Some("AIME I"), 1, "p", 5, vec![5])]);
        let err = decode_parquet(&pq2).unwrap_err();
        assert!(
            format!("{err:#}").contains("violates the pinned shape"),
            "must report the part/year mismatch: {err:#}"
        );
        let pq3 = tmp.path().join("mismatch2.parquet");
        write_parquet(&pq3, &[(2001, Some("AIME"), 1, "p", 5, vec![5])]);
        let err = decode_parquet(&pq3).unwrap_err();
        assert!(
            format!("{err:#}").contains("violates the pinned shape"),
            "must report the part/year mismatch: {err:#}"
        );
    }

    #[test]
    fn decode_parquet_rejects_bad_index_duplicate_and_answer_shapes() {
        let tmp = tempfile::tempdir().unwrap();
        // Index outside 1..=15.
        let pq = tmp.path().join("index.parquet");
        write_parquet(&pq, &[(1983, Some("AIME"), 16, "p", 5, vec![5])]);
        let err = decode_parquet(&pq).unwrap_err();
        assert!(
            format!("{err:#}").contains("outside 1..=15"),
            "must report the index violation: {err:#}"
        );

        // Duplicate (year, part, index): each sitting carries 1–15 once.
        let pq2 = tmp.path().join("dup.parquet");
        write_parquet(
            &pq2,
            &[
                (1983, Some("AIME"), 1, "first", 5, vec![5]),
                (1983, Some("AIME"), 1, "second", 6, vec![6]),
            ],
        );
        let err = decode_parquet(&pq2).unwrap_err();
        assert!(
            format!("{err:#}").contains("duplicate (year, part, index)"),
            "must report the duplicate sitting key: {err:#}"
        );

        // answer != all_answers[0]: the canonical answer leads the set.
        let pq3 = tmp.path().join("answer.parquet");
        write_parquet(&pq3, &[(1983, Some("AIME"), 1, "p", 5, vec![6, 5])]);
        let err = decode_parquet(&pq3).unwrap_err();
        assert!(
            format!("{err:#}").contains("does not match all_answers[0]"),
            "must report the answer mismatch: {err:#}"
        );

        // Empty accepted set.
        let pq4 = tmp.path().join("empty.parquet");
        write_parquet(&pq4, &[(1983, Some("AIME"), 1, "p", 5, vec![])]);
        let err = decode_parquet(&pq4).unwrap_err();
        assert!(
            format!("{err:#}").contains("empty all_answers"),
            "must report the empty accepted set: {err:#}"
        );

        // Accepted answer outside 0..=999.
        let pq5 = tmp.path().join("range.parquet");
        write_parquet(&pq5, &[(1983, Some("AIME"), 1, "p", 1000, vec![1000])]);
        let err = decode_parquet(&pq5).unwrap_err();
        assert!(
            format!("{err:#}").contains("outside 0..=999"),
            "must report the out-of-range answer: {err:#}"
        );

        // Duplicate member in the accepted set.
        let pq6 = tmp.path().join("dupanswer.parquet");
        write_parquet(&pq6, &[(1983, Some("AIME"), 1, "p", 5, vec![5, 5])]);
        let err = decode_parquet(&pq6).unwrap_err();
        assert!(
            format!("{err:#}").contains("duplicate member"),
            "must report the duplicate accepted answer: {err:#}"
        );
    }

    // =========================================================================
    // conversion: the 15-row exclusion (→ 1,020), ids, part normalization,
    // trim policy, multi-answer acceptance
    // =========================================================================

    #[test]
    fn convert_excludes_the_15_truncated_rows_and_ships_1020() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("aime.jsonl");
        // The full pinned shape (1,035 rows, exclusion list included) decodes
        // and converts to exactly the shipped denominator.
        let rows = full_shape_rows();
        assert_eq!(rows.len(), 1035);
        let stats = convert(&rows, &out).expect("convert succeeds");
        assert_eq!(stats.raw_rows, 1035);
        assert_eq!(stats.excluded_rows, 15);
        assert_eq!(stats.questions, 1020, "the shipped denominator is 1,020");

        let records = jsonl_lines(&out);
        assert_eq!(records.len(), 1020);

        // Per-year shipped counts: the eight pre-2000 years that lose rows and
        // the five 2000+ years that lose rows, plus the untouched shape.
        assert_eq!(stats.years.get("1984").copied(), Some(14));
        assert_eq!(stats.years.get("1986").copied(), Some(14));
        assert_eq!(stats.years.get("1989").copied(), Some(12));
        assert_eq!(stats.years.get("1990").copied(), Some(14));
        assert_eq!(stats.years.get("1991").copied(), Some(14));
        assert_eq!(stats.years.get("1994").copied(), Some(14));
        assert_eq!(stats.years.get("2000").copied(), Some(28));
        assert_eq!(stats.years.get("2008").copied(), Some(29));
        assert_eq!(stats.years.get("2010").copied(), Some(29));
        assert_eq!(stats.years.get("2013").copied(), Some(29));
        assert_eq!(stats.years.get("2023").copied(), Some(29));
        assert_eq!(stats.years.get("2024").copied(), Some(29));
        assert_eq!(stats.years.get("1983").copied(), Some(15));
        assert_eq!(stats.years.get("2001").copied(), Some(30));
        assert_eq!(stats.years.get("2025").copied(), Some(30));
        assert_eq!(stats.years.len(), 43, "all 43 years 1983–2025 are covered");

        // Per-part shipped counts: 255-8 single-sitting, 390-2 I, 390-5 II.
        assert_eq!(stats.parts.get("single_sitting").copied(), Some(247));
        assert_eq!(stats.parts.get("AIME I").copied(), Some(388));
        assert_eq!(stats.parts.get("AIME II").copied(), Some(385));

        // The exclusion list pins in the lock keyed by the excluded id.
        assert_eq!(stats.excluded.len(), 15);
        assert_eq!(stats.excluded.get("1984-15").copied(), Some(1));
        assert_eq!(stats.excluded.get("2000-ii07").copied(), Some(1));
        assert_eq!(stats.excluded.get("2013-i02").copied(), Some(1));
        assert_eq!(stats.excluded.get("2024-ii09").copied(), Some(1));
        // No excluded id appears in the staged pool.
        for id in stats.excluded.keys() {
            assert!(
                !records
                    .iter()
                    .any(|r| r["id"].as_str() == Some(id.as_str())),
                "excluded id `{id}` must not ship"
            );
        }
    }

    #[test]
    fn convert_fails_when_a_pinned_exclusion_key_vanishes() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("aime.jsonl");
        // Drop the (1989, "AIME", 10) row: the exclusion list no longer matches
        // the artifact — drift, not something to shrug off.
        let rows: Vec<AimeRawRow> = full_shape_rows()
            .into_iter()
            .filter(|r| !(r.year == 1989 && r.part == "AIME" && r.index == 10))
            .collect();
        let err = convert(&rows, &out).unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.contains("(1989, `AIME`, #10) matched 0 rows"),
            "must name the vanished exclusion key: {message}"
        );
        assert!(
            message.contains("re-pin"),
            "must carry a re-pin instruction: {message}"
        );
    }

    #[test]
    fn convert_assigns_the_id_scheme() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("aime.jsonl");
        let rows = full_shape_rows();
        convert(&rows, &out).unwrap();
        let records = jsonl_lines(&out);

        // Pre-2000 single-sitting: {year}-{index:02}.
        assert!(record_for(&records, "1983-01")["id"].as_str().is_some());
        assert!(record_for(&records, "1999-15")["id"].as_str().is_some());
        // 2000+ AIME I: {year}-i{index:02}; AIME II: {year}-ii{index:02}.
        assert!(record_for(&records, "2000-i01")["id"].as_str().is_some());
        assert!(record_for(&records, "2025-ii15")["id"].as_str().is_some());
        // Indexes are zero-padded to two digits.
        assert!(record_for(&records, "1985-07")["id"].as_str().is_some());
        // The year is the leading segment (recoverable for year-subset runs).
        for r in &records {
            let id = r["id"].as_str().unwrap();
            let year: i64 = id
                .split('-')
                .next()
                .unwrap()
                .parse()
                .unwrap_or_else(|e| panic!("id `{id}` must lead with the year: {e}"));
            assert!((1983..=2025).contains(&year));
            assert_eq!(r["year"].as_str(), Some(id.split('-').next().unwrap()));
        }
    }

    #[test]
    fn convert_normalizes_part_and_stores_year_as_string() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("aime.jsonl");
        let rows = full_shape_rows();
        convert(&rows, &out).unwrap();
        let records = jsonl_lines(&out);

        // Pre-2000 single-sitting: part null (the raw "AIME" is normalized).
        let single = record_for(&records, "1983-01");
        assert!(single["part"].is_null(), "single-sitting part must be null");
        // 2000+: the raw I/II labels are kept.
        assert_eq!(
            record_for(&records, "2025-i07")["part"].as_str(),
            Some("AIME I")
        );
        assert_eq!(
            record_for(&records, "2025-ii07")["part"].as_str(),
            Some("AIME II")
        );
        // No record carries the raw "AIME" part string.
        assert!(!records.iter().any(|r| r["part"].as_str() == Some("AIME")));
        // Year is a STRING (review decision N1), matching the id's leading segment.
        assert_eq!(single["year"].as_str(), Some("1983"));
        assert_eq!(
            record_for(&records, "2025-ii07")["year"].as_str(),
            Some("2025")
        );
        // Index is a number 1–15.
        assert_eq!(single["index"].as_u64(), Some(1));
        assert_eq!(
            record_for(&records, "2025-ii15")["index"].as_u64(),
            Some(15)
        );
    }

    #[test]
    fn convert_trims_the_video_tail_and_trailing_newlines_but_preserves_asy() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("aime.jsonl");
        // Full pinned shape (so the exclusion gate is satisfied), with four
        // problems overwritten into the trim-policy shapes.
        let mut rows = full_shape_rows();
        for r in &mut rows {
            match (r.year, r.part.as_str(), r.index) {
                // The pinned video-tail row (2024 AIME I #5 shape): the
                // " ==Video Solution" wiki heading is stripped, the [asy]
                // block stays intact.
                (2024, "AIME I", 5) => {
                    r.problem = "Draw the figure. [asy] draw((0,0)--(1,1)); [/asy] ==Video Solution"
                        .to_string()
                }
                // A trailing-newline row (the 50-row shape).
                (2013, "AIME I", 14) => r.problem = "Find $p+q+r+s$.\n".to_string(),
                // A mid-string "==Video Solution" is NOT a tail: preserved
                // verbatim (the policy only strips a TRAILING marker).
                (1990, "AIME", 2) => {
                    r.problem = "See ==Video Solution for hints. Find $n$.".to_string()
                }
                // Leading whitespace: the policy trims trailing only; leading
                // text stays verbatim (no pinned row carries leading
                // whitespace anyway).
                (1991, "AIME", 3) => r.problem = "  Find $n$.".to_string(),
                _ => {}
            }
        }
        convert(&rows, &out).expect("convert succeeds");
        let records = jsonl_lines(&out);

        let video = record_for(&records, "2024-i05");
        assert_eq!(
            video["problem"].as_str().unwrap(),
            "Draw the figure. [asy] draw((0,0)--(1,1)); [/asy]"
        );
        assert!(!video["problem"]
            .as_str()
            .unwrap()
            .contains("==Video Solution"));
        assert_eq!(
            record_for(&records, "2013-i14")["problem"]
                .as_str()
                .unwrap(),
            "Find $p+q+r+s$."
        );
        assert_eq!(
            record_for(&records, "1990-02")["problem"].as_str().unwrap(),
            "See ==Video Solution for hints. Find $n$."
        );
        assert_eq!(
            record_for(&records, "1991-03")["problem"].as_str().unwrap(),
            "  Find $n$."
        );
    }

    #[test]
    fn convert_accepts_the_multi_answer_row_as_a_list() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("aime.jsonl");
        let rows = full_shape_rows();
        convert(&rows, &out).unwrap();
        let records = jsonl_lines(&out);
        // 2022 AIME II #8: the one multi-answer problem, accepted [80, 81],
        // upstream order preserved.
        let row = record_for(&records, "2022-ii08");
        let accepted = row["accepted_answers"].as_array().unwrap();
        assert_eq!(accepted.len(), 2);
        assert_eq!(accepted[0].as_u64(), Some(80));
        assert_eq!(accepted[1].as_u64(), Some(81));
        // Single-answer rows stay single-element lists (1983-01's answer is
        // (1983 + 1) % 1000 = 984 in the generated fixture).
        assert_eq!(
            record_for(&records, "1983-01")["accepted_answers"]
                .as_array()
                .unwrap(),
            &vec![serde_json::json!(984)]
        );
    }

    #[test]
    fn convert_rejects_duplicate_ids_and_empty_problems() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("aime.jsonl");
        // Two rows sharing the sitting key: the second id collides — drift.
        let rows = vec![
            raw(1983, "AIME", 1, "first", 5, &[5]),
            raw(1983, "AIME", 1, "second", 6, &[6]),
        ];
        let err = convert(&rows, &out).unwrap_err();
        assert!(
            format!("{err:#}").contains("duplicate id"),
            "must report the duplicate id: {err:#}"
        );

        // A problem that is only the video marker: empty after the trim.
        let rows2 = vec![raw(1983, "AIME", 1, "==Video Solution", 5, &[5])];
        let err = convert(&rows2, &out).unwrap_err();
        assert!(
            format!("{err:#}").contains("empty after the trim policy"),
            "must report the empty-after-trim problem: {err:#}"
        );
    }

    // =========================================================================
    // HF URL derivation
    // =========================================================================

    #[test]
    fn artifact_url_builds_the_hf_resolve_url() {
        let source = crate::lock::SourceLock {
            repo: REPO.to_string(),
            revision: "8836c8d579b5b303336c0ce12b91288ee2a8b0cf".to_string(),
        };
        let url = artifact_url(&source, PARQUET_PATH).unwrap();
        assert_eq!(
            url,
            "https://huggingface.co/datasets/Pandores/aime-1983-2025/resolve/\
             8836c8d579b5b303336c0ce12b91288ee2a8b0cf/data/train-00000-of-00001.parquet"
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
