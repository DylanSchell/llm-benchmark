//! Verified dataset downloads.
//!
//! Downloads shell out to `curl` (the repo's build crates shell out to
//! git/curl; no reqwest in the build path). Two rules govern error messages:
//!
//! * **Content-free.** Errors never carry response bodies. `curl` runs with
//!   `--fail`, so HTTP errors surface as exit code 22 without the body ever
//!   reaching us, and stdout (the body) is redirected to the cache file.
//! * **Token-free.** URLs in error messages are sanitized: userinfo and
//!   query/fragment are stripped, so a credentialed URL can never leak into
//!   build logs.
//!
//! Completed downloads land in the cache and are reused on subsequent runs;
//! callers verify hashes against the lock after every fetch.
//!
//! # Cache entries are scoped by pinned revision
//!
//! An entry lives at `cache_dir/<revision>/<file_name>`, never at
//! `cache_dir/<file_name>`.
//!
//! The artifact *path* is not unique across revisions: a re-pin normally changes
//! the revision while leaving the path alone, and two datasets even share path
//! shapes (`data/train-…parquet`). Keying on the path alone made a legitimate
//! re-pin hand back the previous revision's bytes and report them as drift —
//! against a lock that was already correct, which sends the operator looking at
//! the lock when the real problem is the cache.
//!
//! Scoping on the revision separates the two cases that must not be confused:
//!
//! * **Revision changed** (a deliberate re-pin) → a different cache path, so a
//!   clean miss and a fresh download. No misleading drift diagnosis.
//! * **Revision unchanged, bytes disagree** (a tampered lock, a corrupt cache)
//!   → the same cache path, so the existing entry is returned and the caller's
//!   verification reports real drift. The fail-on-drift gate is untouched.
//!
//! Checking the digest of a cached file instead would solve the first case and
//! quietly degrade the second: a tampered lock would read as "stale cache", and
//! the advice that follows it would be useless.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};

/// Outcome of [`fetch_artifact`].
#[derive(Debug)]
pub struct FetchOutcome {
    /// Path of the cached artifact.
    pub path: PathBuf,
    /// `true` when a previous run already downloaded the file.
    pub cached: bool,
}

/// Fetches `url` into `cache_dir/<revision>/<file_name>`, reusing the entry when
/// that exact path is already populated.
///
/// `revision` is the pinned upstream commit. Scoping the cache by it is what
/// makes a re-pin a clean miss rather than a false drift report (see the module
/// docs): two revisions never share an entry, and one revision's entry is only
/// ever reused by that revision.
///
/// `offline` (see `LLM_BENCHMARK_QA_OFFLINE`) forbids network access: a missing
/// cache entry is then an error, not a silent fetch.
///
/// The download goes to a `.part` temp file and is renamed into place only on
/// success, so an interrupted fetch can never poison the cache. Hash
/// verification against the lock is the caller's job (see [`crate::verify`]) —
/// and is the only thing that can report genuine drift.
pub fn fetch_artifact(
    url: &str,
    cache_dir: &Path,
    revision: &str,
    file_name: &str,
    offline: bool,
) -> Result<FetchOutcome> {
    let dest = cache_dir.join(revision).join(file_name);
    if dest.is_file() {
        return Ok(FetchOutcome {
            path: dest,
            cached: true,
        });
    }

    if offline {
        bail!(
            "QA dataset artifact `{file_name}` for revision {revision} is missing from the cache \
             ({}) and offline mode is enabled ({OFFLINE_ENV}=1). Run a build with network access \
             once to populate the cache.",
            cache_dir.display(),
            OFFLINE_ENV = crate::OFFLINE_ENV
        );
    }

    let parent = dest
        .parent()
        .expect("a joined path always has a parent")
        .to_path_buf();
    fs::create_dir_all(&parent)
        .with_context(|| format!("creating cache dir {}", parent.display()))?;
    let tmp = parent.join(format!(".{file_name}.part"));

    let output = Command::new("curl")
        .args([
            "--fail",
            "--location",
            "--silent",
            "--show-error",
            "--output",
        ])
        .arg(&tmp)
        .arg("--")
        .arg(url)
        .output()
        .with_context(|| "spawning `curl`")?;

    if !output.status.success() {
        let _ = fs::remove_file(&tmp);
        // Content-free: with `--fail` curl never prints the response body to
        // stderr (HTTP errors surface as exit 22), and the body itself went to
        // the temp file, not to us. The URL is sanitized so no credential can
        // appear in the message.
        let stderr = String::from_utf8_lossy(&output.stderr);
        let code = output
            .status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "killed by signal".to_string());
        bail!(
            "`curl` failed to download {} (exit {code}): {}",
            sanitize_url(url),
            stderr.trim()
        );
    }

    fs::rename(&tmp, &dest)
        .with_context(|| format!("moving partial download into place ({})", dest.display()))?;
    Ok(FetchOutcome {
        path: dest,
        cached: false,
    })
}

/// Strips userinfo, query and fragment from a URL so error messages can never
/// carry credentials.
fn sanitize_url(url: &str) -> String {
    let base = url.split(['?', '#']).next().unwrap_or(url);
    let Some(scheme_end) = base.find("://") else {
        return base.to_string();
    };
    let auth_start = scheme_end + "://".len();
    let rest = &base[auth_start..];
    let auth_end = rest.find('/').unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    match authority.find('@') {
        Some(at) => format!(
            "{}{}{}",
            &base[..auth_start],
            &authority[at + 1..],
            &rest[auth_end..]
        ),
        None => base.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_url_strips_query_fragment_and_userinfo() {
        assert_eq!(
            sanitize_url("https://user:token@github.com/o/r/dataset.zip?sig=abc#frag"),
            "https://github.com/o/r/dataset.zip"
        );
        assert_eq!(
            sanitize_url("https://github.com/o/r/dataset.zip"),
            "https://github.com/o/r/dataset.zip"
        );
        assert_eq!(sanitize_url("not a url"), "not a url");
    }
}
