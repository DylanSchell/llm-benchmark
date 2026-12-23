//! The transport lock — `datasets.lock.yaml` (spec §3.5).
//!
//! This schema lives here, not in `tools/dataset-collect`, because two consumers
//! need it and only one copy is tolerable: the collect tool writes it, and the
//! `benchmark-*` build scripts read it to decide what to download. A second
//! parser on the build side would be exactly the duplicate-implementation trap
//! this repository has already been burned by — an edit landing in one copy
//! while the other runs.
//!
//! Deliberately separate from the three family content locks:
//!
//! * `exercises.lock.yaml`, `swe-bench.lock.yaml` and `qa.lock.yaml` are
//!   **content** records — a per-file sha256 for every bundled file, or QA's
//!   two hash layers with counts and attribution. They are load-bearing,
//!   because a stored score is only comparable against a known question set.
//! * `datasets.lock.yaml` is a **transport** record: where to get the bytes
//!   and how to prove they arrived intact.
//!
//! Merging transport into a content lock would force a version-gate bump on a
//! schema whose hashes must never be hand-edited. Keeping them apart lets the
//! content locks keep their existing meaning and their existing guards.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Schema version of this transport lock.
pub const LOCK_VERSION: u32 = 1;

/// Where the mirror lives. Verified reachable 2026-12-23: the generic package
/// registry answers `201` on upload and `200` on download at these paths, and
/// serves the artifacts to **anonymous** readers even though the repository
/// itself is private (an unauthenticated `GET /api/v1/repos/...` 404s while the
/// package `GET` returns 200). So the build needs no credential.
///
/// Note the instance has **no package-listing API** — a 404 from a listing
/// route says nothing about whether the store is empty.
pub const MIRROR_BASE_URL: &str = "https://forgejo.schell.io/api/packages/dylan/generic";

/// One family's entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Bundle {
    /// Package name in the registry.
    pub package: String,
    /// Input-derived version. `tools/dataset-collect` derives it from the
    /// family's input files; the build never computes it, it only reads it.
    pub version: String,
    /// Archive file name, uploaded as a file within `version`.
    pub artifact: String,
    /// sha256 of the archive. **This is the guarantee** — trust comes from this
    /// digest, not from the mutability of the store.
    pub sha256: String,
    /// Archive size in bytes.
    pub bytes: u64,
    /// The family's content lock, which the build verifies the unpacked tree
    /// against after download.
    pub content_lock: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Mirror {
    pub base_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatasetsLock {
    pub version: u32,
    pub mirror: Mirror,
    pub bundles: BTreeMap<String, Bundle>,
}

impl DatasetsLock {
    /// Read a lock from disk.
    pub fn load(path: &Path) -> Result<DatasetsLock> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading the transport lock {}", path.display()))?;
        Self::from_yaml(&text).with_context(|| format!("parsing {}", path.display()))
    }

    /// Render as YAML. `BTreeMap` keeps family order alphabetical so the output
    /// is stable across runs rather than dependent on collection order.
    pub fn to_yaml(&self) -> Result<String> {
        Ok(serde_yaml::to_string(self)?)
    }

    /// Parse from a string.
    pub fn from_yaml(text: &str) -> Result<DatasetsLock> {
        Ok(serde_yaml::from_str(text)?)
    }

    /// The full download URL for one family.
    ///
    /// Segment order matters and was measured, not guessed: a `404` results from
    /// any other arrangement, and `generic` comes *after* the owner.
    pub fn url_for(&self, bundle: &Bundle) -> String {
        format!(
            "{}/{}/{}/{}",
            self.mirror.base_url.trim_end_matches('/'),
            bundle.package,
            bundle.version,
            bundle.artifact
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> DatasetsLock {
        DatasetsLock::from_yaml(
            "version: 1\nmirror:\n  base_url: https://example.invalid/generic\nbundles:\n  qa:\n    \
             package: llm-benchmark-corpus-qa\n    version: 1-7c41e8fc1a0568b5\n    artifact: \
             qa-bundle.tar.zst\n    sha256: aa\n    bytes: 1\n    content_lock: qa.lock.yaml\n",
        )
        .expect("parse")
    }

    #[test]
    fn the_lock_round_trips_through_yaml() {
        let lock = sample();
        let text = lock.to_yaml().expect("render");
        let back = DatasetsLock::from_yaml(&text).expect("re-parse");
        assert_eq!(back.bundles.len(), lock.bundles.len());
        assert_eq!(back.mirror.base_url, lock.mirror.base_url);
    }

    #[test]
    fn rendering_is_stable_across_calls() {
        assert_eq!(
            sample().to_yaml().expect("render"),
            sample().to_yaml().expect("render")
        );
    }

    #[test]
    fn the_url_puts_generic_after_the_owner_and_the_file_last() {
        let lock = sample();
        let bundle = lock.bundles.get("qa").expect("qa");
        let url = lock.url_for(bundle);
        assert_eq!(
            url,
            "https://example.invalid/generic/llm-benchmark-corpus-qa/1-7c41e8fc1a0568b5/qa-bundle.tar.zst"
        );
    }

    #[test]
    fn a_trailing_slash_on_the_base_url_does_not_double_up() {
        let mut lock = sample();
        lock.mirror.base_url = "https://example.invalid/generic/".to_string();
        let bundle = lock.bundles.get("qa").expect("qa").clone();
        assert!(!lock.url_for(&bundle).contains("//llm-benchmark"));
    }

    #[test]
    fn an_unknown_family_is_a_miss_rather_than_a_silent_default() {
        // build.rs keys off this map; a family absent from the lock must read
        // as absent, never as an empty bundle that would silently ship nothing.
        let lock = sample();
        assert!(!lock.bundles.contains_key("exercism"));
        assert!(lock.bundles.contains_key("qa"));
    }

    #[test]
    fn the_documented_mirror_is_the_verified_registry_path() {
        assert!(
            MIRROR_BASE_URL.ends_with("/api/packages/dylan/generic"),
            "the generic segment comes AFTER the owner: {MIRROR_BASE_URL}"
        );
    }
}
