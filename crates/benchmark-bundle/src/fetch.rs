//! Fetching a bundle archive from the mirror.
//!
//! # Why this shells out to `curl` instead of linking a client
//!
//! The three `benchmark-*-build` crates already do every network operation by
//! spawning `git` (`benchmark-exercises-build/src/lib.rs:434`,
//! `benchmark-sweb-build/src/lib.rs:240`); none links an HTTP client. Migration
//! step 7 exists to *remove* weight from the build graph, so adding reqwest
//! (and its TLS stack) here would work directly against that. `curl` is present
//! on every machine that can build this project — it is how the collect tool
//! publishes — and a missing `curl` degrades to the upstream fallback rather
//! than a broken build.
//!
//! # Why the digest check is not optional
//!
//! [`fetch_verified`] is the only entry point, and it cannot be called without
//! verifying. The whole design rests on the transport lock's sha256 rather than
//! on the registry being trustworthy (spec §3.1): the store is mutable, and a
//! 404 from its listing routes means nothing about what it holds. Verification
//! is separated from download precisely so no caller can get one without the
//! other.
//!
//! # Why the download lands on a temporary path first
//!
//! A half-written archive at `target/<family>-bundle.tar.zst` would be picked up
//! by the *next* build's local-archive path, turning a transient network failure
//! into a persistent one. Bytes go to a `.part` file, are verified there, and
//! only then renamed into place — so a failure leaves nothing behind that a
//! later build could mistake for a good archive.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};

/// What a verified fetch produced.
#[derive(Debug, Clone)]
pub struct FetchReport {
    /// Bytes written to `dest`.
    pub bytes: u64,
    /// sha256 of what was written, which matched the lock by construction.
    pub sha256: String,
}

/// Download `url` into a temporary file, verify it against the lock, then move
/// it to `dest`.
///
/// Fails — leaving `dest` untouched and no partial file behind — when the
/// transfer fails, the byte count disagrees, or the digest does not match.
pub fn fetch_verified(
    url: &str,
    dest: &Path,
    expected_sha: &str,
    expected_bytes: u64,
) -> Result<FetchReport> {
    let partial = partial_path(dest);

    // Whatever happens, do not leave a partial file where a later build could
    // read it as a finished archive.
    let outcome = (|| -> Result<FetchReport> {
        download(url, &partial)?;
        verify_digest(&partial, expected_sha, expected_bytes)
            .with_context(|| format!("the artifact at {url} does not match the transport lock"))?;
        let bytes = std::fs::metadata(&partial)
            .with_context(|| format!("stat {}", partial.display()))?
            .len();
        std::fs::rename(&partial, dest).with_context(|| {
            format!(
                "moving the verified archive into place ({} -> {})",
                partial.display(),
                dest.display()
            )
        })?;
        Ok(FetchReport {
            bytes,
            sha256: expected_sha.to_string(),
        })
    })();

    if outcome.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    outcome
}

/// sha256 of a file on disk.
pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file =
        std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut digest = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .with_context(|| format!("reading {}", path.display()))?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }
    Ok(digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Check a file already on disk against the lock.
///
/// Both fields are checked because they catch different mistakes: a byte count
/// catches truncation cheaply, and the digest catches everything else.
pub fn verify_digest(path: &Path, expected_sha: &str, expected_bytes: u64) -> Result<()> {
    let actual_bytes = std::fs::metadata(path)
        .with_context(|| format!("stat {}", path.display()))?
        .len();
    if actual_bytes != expected_bytes {
        bail!(
            "{} is {} bytes but the lock says {expected_bytes}",
            path.display(),
            actual_bytes
        );
    }
    let actual_sha = sha256_file(path)?;
    if actual_sha != expected_sha {
        bail!(
            "{} has sha256 {actual_sha} but the lock says {expected_sha}",
            path.display()
        );
    }
    Ok(())
}

/// The scratch name a download lands on before it is verified.
fn partial_path(dest: &Path) -> PathBuf {
    let mut name = dest.as_os_str().to_os_string();
    name.push(".part");
    dest.with_file_name(name)
}

/// GET `url` into `dest` via curl.
fn download(url: &str, dest: &Path) -> Result<()> {
    let status = Command::new("curl")
        .arg("--location")
        .arg("--max-redirs")
        .arg("3")
        .arg("--silent")
        .arg("--show-error")
        .arg("--fail")
        .arg("--max-time")
        .arg("1800")
        .arg("--output")
        .arg(dest)
        .arg("--write-out")
        .arg("%{http_code}")
        .arg(url)
        .output()
        .with_context(|| {
            format!(
                "running curl to fetch {url} — is curl installed? The build falls back to \
                 upstream sources when it is not."
            )
        })?;

    let stdout = String::from_utf8_lossy(&status.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&status.stderr).into_owned();

    if !status.status.success() {
        // --fail makes curl exit non-zero on a 4xx/5xx, so this covers both a
        // transport failure and a registry rejection.
        bail!(
            "curl failed fetching {url}: {}{}",
            stderr.trim(),
            if stderr.trim().is_empty() {
                ""
            } else {
                " — "
            }
        );
    }

    let code = stdout.trim();
    if code != "200" {
        bail!("the registry returned HTTP {code} for {url}, expected 200");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn scratch(name: &str, body: &[u8]) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("benchmark-bundle-fetch-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join(name);
        fs::write(&path, body).expect("write scratch");
        path
    }

    #[test]
    fn the_partial_name_cannot_collide_with_a_real_archive() {
        // If the scratch file were named like the archive, a failed download
        // would leave something a later build could unpack.
        let dest = Path::new("/tmp/exercises-bundle.tar.zst");
        let partial = partial_path(dest);
        assert_ne!(partial, dest);
        assert!(
            partial.to_string_lossy().ends_with(".tar.zst.part"),
            "got {}",
            partial.display()
        );
    }

    #[test]
    fn a_matching_digest_and_size_pass() {
        let path = scratch("match.tar.zst", b"payload");
        let sha = sha256_file(&path).expect("digest");
        let bytes = fs::metadata(&path).expect("stat").len();
        assert!(verify_digest(&path, &sha, bytes).is_ok());
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn a_wrong_digest_is_rejected() {
        let path = scratch("badsha.tar.zst", b"payload");
        let bytes = fs::metadata(&path).expect("stat").len();
        let result = verify_digest(&path, &"0".repeat(64), bytes);
        assert!(result.is_err(), "a mismatched digest must never pass");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn a_wrong_byte_count_is_rejected_even_when_the_digest_is_right() {
        let path = scratch("badsize.tar.zst", b"payload");
        let sha = sha256_file(&path).expect("digest");
        let result = verify_digest(&path, &sha, sha.len() as u64 + 999);
        assert!(result.is_err(), "the size check must fire independently");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn a_truncated_file_is_caught_by_size_before_any_hashing() {
        // Truncation is the realistic mirror failure; the byte check must catch
        // it rather than reporting a digest mismatch and leaving the reader to
        // work out what actually happened.
        let path = scratch("truncated.tar.zst", b"a longer payload than expected");
        let sha = sha256_file(&path).expect("digest");
        fs::write(&path, b"a longer").expect("truncate");
        let err = verify_digest(&path, &sha, 29).expect_err("must fail");
        assert!(
            err.to_string().contains("bytes"),
            "the error should name the size problem: {err}"
        );
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn the_digest_matches_a_known_value() {
        // Guards the hasher itself against a wrong algorithm or byte order --
        // every other test here would happily agree with such a mistake.
        // Value computed independently: printf 'payload' | shasum -a 256
        let path = scratch("known.tar.zst", b"payload");
        assert_eq!(
            sha256_file(&path).expect("digest"),
            "239f59ed55e737c77147cf55ad0c1b030b6d7ee748a7426952f9b852d5a935e5"
        );
        let _ = fs::remove_file(&path);
    }
}
