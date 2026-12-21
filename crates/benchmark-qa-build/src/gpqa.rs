//! GPQA Diamond sourcing: encrypted-archive extraction and CSV→JSONL
//! conversion.
//!
//! Facts pinned 2026-12-21 (authoritative):
//!
//! * The upstream `dataset.zip` uses traditional **ZipCrypto** (not AES) with
//!   the password `deserted-untie-orchid` — a public distribution password
//!   documented in the upstream README, not a secret.
//! * The CSV entry lives at `dataset/gpqa_diamond.csv` (under `dataset/`, not
//!   the archive root).
//! * **Post-decryption sha256 verification is mandatory**: ZipCrypto's password
//!   check admits wrong passwords ~1/256 of the time, so extraction output is
//!   always re-hashed against the lock's `staged.csv` pin before use.
//! * The CSV is a 78-column Airtable export. The FINAL answer block sits at
//!   column indices 7–11 (question, correct, incorrect 1–3) and 14
//!   (subdomain); the Pre-Revision columns differ on 116 questions/43 answers
//!   and must not be read. Id column is `Record ID` (unique `rec…`), domain
//!   column is `High-level domain`.
//! * 114 questions contain embedded newlines, so a proper CSV parser (the
//!   canonical `csv` crate) is required — never line-splitting.
//! * Two rows legitimately repeat a distractor (row 89 `Inc1==Inc3`, row 126
//!   `Inc2==Inc3`), so the validation gate checks FIELD PRESENCE (four
//!   non-empty answer fields), NOT distinctness.
//! * Raw LaTeX (22 rows) and non-ASCII (95 rows) are preserved verbatim as
//!   UTF-8.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::Serialize;
use zip::ZipArchive;

use crate::lock::{ArtifactLock, DatasetLock, SourceLock};
use crate::rng::SeededRng;

/// Dataset name as keyed in the lock.
pub const DATASET: &str = "gpqa";

/// Upstream repository.
pub const REPO: &str = "https://github.com/idavidrein/gpqa";

/// ZipCrypto password for `dataset.zip`. A public distribution password
/// documented in the upstream README — not a secret.
pub const PASSWORD: &[u8] = b"deserted-untie-orchid";

/// Path of the CSV inside `dataset.zip` (under `dataset/`, not archive root).
pub const CSV_ENTRY: &str = "dataset/gpqa_diamond.csv";

/// File name of the decrypted CSV as staged in the cache.
pub const CSV_STAGE_NAME: &str = "gpqa_diamond.csv";

/// File name of the converted bundle artifact.
pub const JSONL_STAGE_NAME: &str = "gpqa.jsonl";

/// The Airtable export is exactly 78 columns wide.
const EXPECTED_COLUMNS: usize = 78;

// FINAL answer block — positional, per the pinned facts. The Pre-Revision
// columns (elsewhere in the row) differ on 116 questions/43 answers.
const COL_QUESTION: usize = 7;
const COL_CORRECT: usize = 8;
const COL_INC1: usize = 9;
const COL_INC2: usize = 10;
const COL_INC3: usize = 11;
const COL_SUBDOMAIN: usize = 14;

// Columns located by header name.
const COL_RECORD_ID: &str = "Record ID";
const COL_DOMAIN: &str = "High-level domain";

/// One converted GPQA question, in the bundle's JSONL record shape (mirrors
/// `benchmark_mmlu::MmluQuestion`'s field names). Field order is the emitted
/// JSON field order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GpqaRecord {
    /// Stable identifier, `{subdomain-slug}-{nnn}` (e.g. `organic_chemistry-001`).
    pub id: String,
    /// High-level domain, e.g. `Chemistry`.
    pub domain: String,
    /// Subdomain as written in the CSV, e.g. `Organic Chemistry`.
    pub subdomain: String,
    /// Question text, verbatim UTF-8 (embedded newlines, LaTeX, non-ASCII).
    pub question: String,
    /// The four choices post-shuffle, in A–D order.
    pub choices: [String; 4],
    /// The correct choice's index AFTER the shuffle: 0 = A … 3 = D.
    pub answer: u8,
}

/// Tallies produced by conversion; feed these into the lock's `counts`/`groups`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GpqaStats {
    /// Total questions converted.
    pub questions: u64,
    /// Domain name -> question count.
    pub domains: BTreeMap<String, u32>,
    /// Subdomain name -> question count.
    pub subdomains: BTreeMap<String, u32>,
}

/// Derives the download URL for a dataset's artifact: GitHub repositories are
/// fetched through `raw.githubusercontent.com` at the pinned revision.
pub fn artifact_url(source: &SourceLock, artifact: &ArtifactLock) -> Result<String> {
    let repo = source.repo.trim_end_matches('/');
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    let Some((_, after_host)) = repo.split_once("github.com/") else {
        bail!(
            "cannot derive a download URL from repo `{repo}`: only github.com repositories \
             are supported"
        );
    };
    Ok(format!(
        "https://raw.githubusercontent.com/{after_host}/{}/{path}",
        source.revision,
        path = artifact.path
    ))
}

/// Decrypts `CSV_ENTRY` out of a ZipCrypto archive and writes it to `dest`.
///
/// The caller MUST verify the output's sha256 against the lock's `staged.csv`
/// pin afterwards — ZipCrypto's password check admits wrong passwords
/// ~1/256 of the time, so decryption "succeeding" proves nothing.
pub fn extract_csv(zip_path: &Path, password: &[u8], dest: &Path) -> Result<()> {
    let file =
        File::open(zip_path).with_context(|| format!("opening archive {}", zip_path.display()))?;
    let mut archive = ZipArchive::new(file)
        .with_context(|| format!("reading zip archive {}", zip_path.display()))?;
    let mut entry = archive
        .by_name_decrypt(CSV_ENTRY, password)
        .with_context(|| {
            format!(
                "locating encrypted entry `{CSV_ENTRY}` in {}",
                zip_path.display()
            )
        })?;

    let tmp = dest.with_extension("csv.part");
    {
        let mut out = BufWriter::new(
            File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?,
        );
        std::io::copy(&mut entry, &mut out)
            .with_context(|| format!("decrypting `{CSV_ENTRY}` from {}", zip_path.display()))?;
        out.flush()?;
    }
    fs::rename(&tmp, dest)
        .with_context(|| format!("staging decrypted CSV at {}", dest.display()))?;
    Ok(())
}

/// Lower-cases a subdomain into an id slug: runs of non-alphanumerics become
/// `_`, leading/trailing `_` are trimmed (`Organic Chemistry` ->
/// `organic_chemistry`).
pub fn slugify(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut pending_sep = false;
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            if pending_sep && !out.is_empty() {
                out.push('_');
            }
            pending_sep = false;
            out.extend(ch.to_lowercase());
        } else {
            pending_sep = true;
        }
    }
    out
}

/// Converts the GPQA CSV at `csv_path` into JSONL at `jsonl_path`.
///
/// Pipeline:
///
/// 1. Parse with the canonical `csv` crate (embedded newlines are common);
///    enforce the 78-column Airtable shape and the presence of `Record ID`
///    and `High-level domain` headers.
/// 2. Read the FINAL answer block positionally (cols 7–11, 14) and validate
///    field PRESENCE — four non-empty answer fields per row. Distinctness is
///    deliberately NOT checked: two upstream rows repeat a distractor.
/// 3. Sort rows by `Record ID` and assign ids `{subdomain-slug}-{nnn}` with
///    per-subdomain counters in that order.
/// 4. Shuffle each question's four choices with one [`SeededRng`] stream
///    seeded by `shuffle_seed`, Fisher–Yates, questions processed in sorted-id
///    order; record the POST-SHUFFLE index of the correct choice. (The raw
///    CSV always lists the correct answer first — in the FINAL block's
///    `Correct Answer` column, the first of the four answer fields; freezing
///    that order would be a deterministic A-bias.)
///
/// Returns the tallies for the lock's `counts`/`groups`.
pub fn convert_gpqa_csv(
    csv_path: &Path,
    jsonl_path: &Path,
    shuffle_seed: u64,
) -> Result<GpqaStats> {
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(true)
        .from_path(csv_path)
        .with_context(|| format!("opening CSV {}", csv_path.display()))?;

    let headers = reader.headers().context("reading CSV header row")?.clone();
    if headers.len() != EXPECTED_COLUMNS {
        bail!(
            "{}: expected {} columns (Airtable export shape), found {} — the upstream layout \
             changed; re-pin the lock after review",
            csv_path.display(),
            EXPECTED_COLUMNS,
            headers.len()
        );
    }
    let id_index = headers
        .iter()
        .position(|h| h == COL_RECORD_ID)
        .with_context(|| format!("CSV is missing the `{COL_RECORD_ID}` column"))?;
    let domain_index = headers
        .iter()
        .position(|h| h == COL_DOMAIN)
        .with_context(|| format!("CSV is missing the `{COL_DOMAIN}` column"))?;

    // Parse + validate everything first, so a bad row fails before any output
    // is written.
    struct RawRow {
        record_id: String,
        domain: String,
        subdomain: String,
        question: String,
        correct: String,
        distractors: [String; 3],
    }
    let mut rows: Vec<RawRow> = Vec::new();
    for (i, record) in reader.records().enumerate() {
        let record = record
            .with_context(|| format!("parsing CSV row {} of {}", i + 2, csv_path.display()))?;
        let line = i + 2; // header is line 1
        let field = |index: usize, name: &str| -> Result<String> {
            let value = record
                .get(index)
                .with_context(|| format!("row {line}: missing column {index} (`{name}`)"))?;
            if value.trim().is_empty() {
                bail!("row {line}: empty `{name}` field");
            }
            Ok(value.to_string())
        };
        // Presence gate — NOT distinctness: upstream rows 89 and 126 repeat a
        // distractor legitimately.
        let question = field(COL_QUESTION, "question")?;
        let correct = field(COL_CORRECT, "correct answer")?;
        let inc1 = field(COL_INC1, "incorrect answer 1")?;
        let inc2 = field(COL_INC2, "incorrect answer 2")?;
        let inc3 = field(COL_INC3, "incorrect answer 3")?;
        let subdomain = field(COL_SUBDOMAIN, "subdomain")?;
        let record_id = field(id_index, COL_RECORD_ID)?;
        let domain = field(domain_index, COL_DOMAIN)?;
        rows.push(RawRow {
            record_id,
            domain,
            subdomain,
            question,
            correct,
            distractors: [inc1, inc2, inc3],
        });
    }
    if rows.is_empty() {
        bail!("{}: CSV contains no question rows", csv_path.display());
    }

    // Deterministic order: sorted Record IDs; ids assigned per subdomain in
    // that order.
    rows.sort_by(|a, b| a.record_id.cmp(&b.record_id));
    let mut record_ids = std::collections::HashSet::with_capacity(rows.len());
    for row in &rows {
        if !record_ids.insert(row.record_id.clone()) {
            bail!(
                "duplicate `Record ID` `{}` in {}",
                row.record_id,
                csv_path.display()
            );
        }
    }

    let mut rng = SeededRng::new(shuffle_seed);
    let mut counters: BTreeMap<String, u32> = BTreeMap::new();
    let mut stats = GpqaStats::default();

    let out =
        File::create(jsonl_path).with_context(|| format!("creating {}", jsonl_path.display()))?;
    let mut writer = BufWriter::new(out);
    for row in rows {
        let slug = slugify(&row.subdomain);
        if slug.is_empty() {
            bail!(
                "subdomain `{}` has no alphanumeric characters to build an id from",
                row.subdomain
            );
        }
        let counter = counters.entry(slug.clone()).or_insert(0);
        *counter += 1;
        let id = format!("{slug}-{:03}", counter);

        // Frozen shuffle: correct answer first in the raw CSV; after the
        // shuffle the recorded answer is wherever the correct text lands.
        let mut choices = [
            row.correct.clone(),
            row.distractors[0].clone(),
            row.distractors[1].clone(),
            row.distractors[2].clone(),
        ];
        rng.shuffle(&mut choices);
        let answer = choices
            .iter()
            .position(|c| *c == row.correct)
            .expect("the correct choice is always among the four") as u8;

        let record = GpqaRecord {
            id,
            domain: row.domain.clone(),
            subdomain: row.subdomain.clone(),
            question: row.question.clone(),
            choices,
            answer,
        };
        serde_json::to_string(&record)
            .context("serializing GPQA record")
            .and_then(|line| writeln!(writer, "{line}").context("writing JSONL record"))?;

        stats.questions += 1;
        *stats.domains.entry(row.domain).or_insert(0) += 1;
        *stats.subdomains.entry(row.subdomain).or_insert(0) += 1;
    }
    writer.flush()?;
    Ok(stats)
}

/// Looks up a staged pin by stage name with a dataset-specific error.
pub fn staged_pin<'a>(entry: &'a DatasetLock, stage: &str) -> Result<&'a crate::lock::StagedFile> {
    entry.staged.get(stage).with_context(|| {
        format!("gpqa lock entry is missing the `staged.{stage}` pin; regenerate it with repin")
    })
}
