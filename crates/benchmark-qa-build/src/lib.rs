//! Dataset sourcing machinery for the QA benchmark bundle.
//!
//! This crate is the build-time half of the QA categories: it owns the pin
//! lock (`qa.lock.yaml`), the verified download path (curl, sha256, fail on
//! drift), the per-dataset converters (GPQA first; MMLU-Pro and AIME follow
//! in later stages), and the `repin` tool that regenerates the lock
//! deterministically from verified inputs.
//!
//! # Design rules
//!
//! * **The lock is never rewritten by a build.** Verification failures are
//!   hard errors that carry a re-pin instruction; only [`repin`] may write the
//!   lock, and only after every pin has verified.
//! * **No reqwest.** Downloads shell out to `curl`, mirroring how
//!   `benchmark-sweb-build` shells out to `git`.
//! * **Offline mode.** `LLM_BENCHMARK_QA_OFFLINE=1` (see [`offline_from_env`])
//!   forbids network access; a missing cache entry is then a build error, not
//!   a silent fetch.
//! * **Hermetic tests.** Everything under `tests/` runs from synthetic
//!   fixtures; nothing touches the network.

use std::path::{Path, PathBuf};

pub mod download;
pub mod gpqa;
pub mod lock;
pub mod mmlupro;
pub mod repin;
/// The frozen SplitMix64 copy, public so the runtime crate's test suite can
/// machine-check the frozen-copy contract (`benchmark-qa`'s
/// `tests/rng_equivalence.rs`): any drift between the two copies fails a
/// test, not a review finding.
pub mod rng;
pub mod verify;

pub use lock::{
    ArtifactLock, ConverterLock, DatasetLock, LicenseLock, QaLock, SourceLock, StagedFile,
};

/// Environment variable that forces offline mode (no network access) when set
/// to `1` or `true`. Mirrors the offline-env pattern of `benchmark-sweb-build`.
pub const OFFLINE_ENV: &str = "LLM_BENCHMARK_QA_OFFLINE";

/// Returns whether offline mode is enabled via [`OFFLINE_ENV`].
pub fn offline_from_env() -> bool {
    match std::env::var(OFFLINE_ENV) {
        Ok(value) => value == "1" || value.eq_ignore_ascii_case("true"),
        Err(_) => false,
    }
}

/// Default download cache root (relative to the invocation directory),
/// mirroring `benchmark-sweb-build`'s cache-reuse idea.
pub fn default_cache_root() -> PathBuf {
    Path::new("target/qa-cache").to_path_buf()
}

/// Default staging root for converted bundle artifacts.
pub fn default_bundle_root() -> PathBuf {
    Path::new("target/qa-bundle").to_path_buf()
}
