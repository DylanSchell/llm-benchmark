//! The `qa.lock.yaml` pin-lock schema.
//!
//! The lock is the single source of truth for what a QA build embeds:
//!
//! * **Layer 1** — the downloaded artifact: repo, pinned revision, archive
//!   path, sha256 and exact byte count.
//! * **Layer 2** — every post-processing stage output: e.g. the decrypted CSV
//!   and the converted JSONL for GPQA, each with its own sha256.
//! * Derived tallies (counts, groups) that the bundle's reporting consumes.
//!
//! Records are keyed by dataset name and shaped so later datasets (MMLU-Pro,
//! AIME) slot in without reshaping: open-ended `staged`/`counts`/`groups`
//! maps, an optional `converter` block for datasets that are converted rather
//! than embedded as-is.
//!
//! Serialization is deterministic: struct fields emit in declaration order
//! and all maps are [`std::collections::BTreeMap`]s, so re-running `repin`
//! over unchanged inputs is byte-identical.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

/// The schema version this crate reads and writes.
pub const LOCK_VERSION: u32 = 1;

/// Top-level `qa.lock.yaml` document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QaLock {
    /// Schema version; currently [`LOCK_VERSION`].
    pub version: u32,
    /// One record per dataset, keyed by dataset name (`gpqa`, later
    /// `mmlu_pro`, `aime`, ...). Sorted on emit.
    pub datasets: BTreeMap<String, DatasetLock>,
}

/// Where a dataset's artifact comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceLock {
    /// Upstream repository URL.
    pub repo: String,
    /// Pinned revision (commit sha) the artifact is fetched at.
    pub revision: String,
}

/// Layer-1 pin: the downloaded archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactLock {
    /// Archive path within the repo at the pinned revision (e.g. `dataset.zip`).
    pub path: String,
    /// sha256 of the downloaded archive, hex, lower-case.
    pub sha256: String,
    /// Exact size of the downloaded archive in bytes.
    pub bytes: u64,
}

/// Layer-2 pin: one post-processing stage output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedFile {
    /// File name of the staged output within the dataset's bundle directory.
    pub path: String,
    /// sha256 of the staged file's contents, hex, lower-case.
    pub sha256: String,
}

/// Licensing and attribution record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LicenseLock {
    /// License of the tooling/code, if any.
    pub code: String,
    /// License of the data itself.
    pub data: String,
    /// Attribution string to surface in the bundle.
    pub attribution: String,
}

/// Provenance of a dataset's conversion step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConverterLock {
    /// Converter schema version; bumped when conversion semantics change.
    pub version: u32,
    /// Constant seed for the frozen choice shuffle
    /// ([`benchmark_qa::SeededRng`], Fisher–Yates). Pinned so the emitted
    /// answer indices are reproducible.
    pub shuffle_seed: u64,
}

/// One dataset's full record in the lock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatasetLock {
    /// Upstream source pin.
    pub source: SourceLock,
    /// Layer-1 artifact pin.
    pub artifact: ArtifactLock,
    /// Layer-2 pins keyed by stage name. GPQA uses `csv` (decrypted
    /// extraction) and `jsonl` (converted bundle file); future datasets add
    /// their own stage keys without reshaping this record.
    pub staged: BTreeMap<String, StagedFile>,
    /// Whole-dataset tallies, e.g. `{questions: 198}`.
    pub counts: BTreeMap<String, u64>,
    /// Group tallies: group kind (`domains`, `subdomains`, ...) mapped to
    /// member name -> count.
    pub groups: BTreeMap<String, BTreeMap<String, u32>>,
    /// Licensing record.
    pub license: LicenseLock,
    /// Human-readable identifier template, e.g. `{subdomain-slug}-{nnn}`.
    pub id_scheme: String,
    /// Converter provenance; `None` for datasets embedded verbatim.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub converter: Option<ConverterLock>,
}

impl QaLock {
    /// Parses lock YAML.
    pub fn parse(yaml: &str) -> Result<Self> {
        serde_yaml::from_str(yaml).context("parsing qa.lock.yaml")
    }

    /// Loads and parses a lock file.
    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("reading lock file {}", path.display()))?;
        Self::parse(&text)
    }

    /// Serializes to the committed YAML form, including the header comment.
    /// Deterministic: same input bytes out, always.
    pub fn to_yaml(&self) -> Result<String> {
        let body = serde_yaml::to_string(self)?;
        Ok(format!(
            "# qa.lock.yaml\n#\n# Pin lock for the QA benchmark datasets. Generated and maintained by\n\
             # `cargo run -p benchmark-qa-build --bin repin`; do not hand-edit hashes.\n#\n\
             # Every build verifies downloads and staged artifacts against these pins and fails\n\
             # with a re-pin instruction on drift. The lock is never rewritten automatically.\n{}",
            body
        ))
    }

    /// Atomically writes the lock (temp file + rename).
    pub fn save(&self, path: &Path) -> Result<()> {
        let yaml = self.to_yaml()?;
        let tmp = path.with_extension("yaml.tmp");
        fs::write(&tmp, yaml).with_context(|| format!("writing {}", tmp.display()))?;
        fs::rename(&tmp, path)
            .with_context(|| format!("replacing lock file {}", path.display()))?;
        Ok(())
    }

    /// Checks the schema version, with a clear error for future/legacy locks.
    pub fn check_version(&self) -> Result<()> {
        if self.version != LOCK_VERSION {
            bail!(
                "qa.lock.yaml has version {}, but this build understands version {}",
                self.version,
                LOCK_VERSION
            );
        }
        Ok(())
    }
}
