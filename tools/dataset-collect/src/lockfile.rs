//! Re-export of the shared transport-lock schema.
//!
//! The definition lives in `crates/benchmark-bundle` because `build.rs` reads
//! the same file. Two parsers for one YAML document is the duplicate-
//! implementation trap this repository has already been burned by (AGENTS.md,
//! "Verify before done"), so there is exactly one here and this module only
//! aliases it for the tool's existing call sites.

pub use benchmark_bundle::lock::{Bundle, DatasetsLock, Mirror, LOCK_VERSION, MIRROR_BASE_URL};
