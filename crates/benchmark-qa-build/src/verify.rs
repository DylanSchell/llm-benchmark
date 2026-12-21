//! sha256 verification with fail-on-drift semantics.
//!
//! Every download and staged artifact is verified after it lands. A mismatch
//! is a hard error carrying a re-pin instruction; **the lock is never
//! rewritten** by verification — only the `repin` tool writes the lock, and
//! only after every pin has verified.

use std::fs;
use std::path::Path;

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};

/// Lower-case hex sha256 of an in-memory buffer.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{:02x}", byte);
    }
    out
}

/// Lower-case hex sha256 of a file's contents.
pub fn sha256_file(path: &Path) -> Result<String> {
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(sha256_hex(&bytes))
}

/// Verifies a file's sha256 against a pin. On mismatch, fails with the
/// found/expected digests and a re-pin instruction. Never writes anything.
pub fn verify_sha256(path: &Path, expected: &str, label: &str) -> Result<()> {
    let found = sha256_file(path)?;
    if !found.eq_ignore_ascii_case(expected) {
        bail!("{}", drift_message(path, label, expected, &found));
    }
    Ok(())
}

/// Like [`verify_sha256`], additionally pinning the exact byte count.
pub fn verify_sha256_and_bytes(
    path: &Path,
    expected: &str,
    expected_bytes: u64,
    label: &str,
) -> Result<()> {
    let actual = fs::metadata(path)
        .with_context(|| format!("reading metadata of {}", path.display()))?
        .len();
    if actual != expected_bytes {
        bail!(
            "{}\n  expected bytes: {expected_bytes}\n  found bytes:    {actual}\n{}",
            failure_header(path, label),
            drift_footer()
        );
    }
    verify_sha256(path, expected, label)
}

fn failure_header(path: &Path, label: &str) -> String {
    format!("{label} verification failed for {}:", path.display())
}

fn drift_message(path: &Path, label: &str, expected: &str, found: &str) -> String {
    format!(
        "{header}\n  expected sha256: {expected}\n  found sha256:    {found}\n{footer}",
        header = failure_header(path, label),
        footer = drift_footer()
    )
}

fn drift_footer() -> String {
    "The file on disk does not match the pinned lock. This is drift: builds must fail, \
     and the lock is never rewritten automatically. Re-pin deliberately with \
     `cargo run -p benchmark-qa-build --bin repin` after reviewing the upstream change, \
     or clear the cache and re-fetch."
        .to_string()
}
