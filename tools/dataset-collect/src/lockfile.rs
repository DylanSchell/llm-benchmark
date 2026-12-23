//! The transport lock — `datasets.lock.yaml` (spec §3.5).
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
//!
//! Nothing here writes to a repository file. `collect` prints this and can be
//! asked to write it to a path the operator chooses; committing it is a
//! separate, reviewed act.

use std::collections::BTreeMap;

use anyhow::Result;
use serde::{Deserialize, Serialize};

/// Schema version of this transport lock.
pub const LOCK_VERSION: u32 = 1;

/// Where the mirror lives. Verified reachable 2026-12-23: the generic package
/// registry answers `201` on upload and `200` on download at these paths
/// (spec §3.1). Note the instance has **no package-listing API** — a 404 from
/// a listing route says nothing about whether the store is empty.
pub const MIRROR_BASE_URL: &str = "https://forgejo.schell.io/api/packages/dylan/generic";

/// One family's entry.
#[derive(Debug, Serialize, Deserialize)]
pub struct Bundle {
    /// Package name in the registry.
    pub package: String,
    /// Input-derived version (see [`crate::fingerprint`]).
    pub version: String,
    /// Archive file name, uploaded as a file within `version`.
    pub artifact: String,
    /// sha256 of the archive. **This is the guarantee** — spec §3.1 is explicit
    /// that trust comes from this digest, not from the mutability of the store.
    pub sha256: String,
    /// Archive size in bytes.
    pub bytes: u64,
    /// The family's content lock, which the build verifies the unpacked tree
    /// against after download.
    pub content_lock: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Mirror {
    pub base_url: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DatasetsLock {
    pub version: u32,
    pub mirror: Mirror,
    pub bundles: BTreeMap<String, Bundle>,
}

impl DatasetsLock {
    /// Render as YAML. `BTreeMap` keeps family order alphabetical so the output
    /// is stable across runs rather than dependent on collection order.
    pub fn to_yaml(&self) -> Result<String> {
        Ok(serde_yaml::to_string(self)?)
    }

    /// Load a lock. `publish` reads one; the version and digest inside it are
    /// the authority for what to upload.
    pub fn from_yaml(text: &str) -> Result<DatasetsLock> {
        Ok(serde_yaml::from_str(text)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> DatasetsLock {
        let mut bundles = BTreeMap::new();
        bundles.insert(
            "exercism".to_string(),
            Bundle {
                package: "llm-benchmark-corpus-exercism".to_string(),
                version: "1-0123456789abcdef".to_string(),
                artifact: "exercises-bundle.tar.zst".to_string(),
                sha256: "aa".repeat(32),
                bytes: 676_834,
                content_lock: "exercises.lock.yaml".to_string(),
            },
        );
        DatasetsLock {
            version: LOCK_VERSION,
            mirror: Mirror {
                base_url: MIRROR_BASE_URL.to_string(),
            },
            bundles,
        }
    }

    #[test]
    fn rendering_is_stable_across_calls() {
        assert_eq!(
            sample().to_yaml().expect("render"),
            sample().to_yaml().expect("render")
        );
    }

    #[test]
    fn the_rendered_lock_carries_every_field_a_consumer_needs() {
        let yaml = sample().to_yaml().expect("render");
        for field in [
            "version:",
            "base_url:",
            "package:",
            "artifact:",
            "sha256:",
            "bytes:",
            "content_lock:",
        ] {
            assert!(
                yaml.contains(field),
                "the lock is missing `{field}`:\n{yaml}"
            );
        }
    }

    #[test]
    fn the_mirror_url_is_the_verified_registry_path() {
        assert!(
            MIRROR_BASE_URL.ends_with("/api/packages/dylan/generic"),
            "the generic segment comes AFTER the owner; a different order 404s: {MIRROR_BASE_URL}"
        );
    }
}
