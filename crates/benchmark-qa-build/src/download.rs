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
//! Completed downloads land in the cache (`target/qa-cache/<dataset>/`) and
//! are reused on subsequent runs; callers verify hashes against the lock
//! after every fetch.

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

/// Fetches `url` into `cache_dir/<file_name>`, reusing the cache when the
/// file is already present. `offline` (see `LLM_BENCHMARK_QA_OFFLINE`)
/// forbids network access: a missing cache entry is then an error, not a
/// silent fetch.
///
/// The download goes to a `.part` temp file and is renamed into place only on
/// success, so an interrupted fetch can never poison the cache. Hash
/// verification against the lock is the caller's job (see [`crate::verify`]).
pub fn fetch_artifact(
    url: &str,
    cache_dir: &Path,
    file_name: &str,
    offline: bool,
) -> Result<FetchOutcome> {
    let dest = cache_dir.join(file_name);
    if dest.is_file() {
        return Ok(FetchOutcome {
            path: dest,
            cached: true,
        });
    }

    if offline {
        bail!(
            "QA dataset artifact `{file_name}` is missing from the cache ({}) and offline mode \
             is enabled ({OFFLINE_ENV}=1). Run a build with network access once to populate the cache.",
            cache_dir.display(),
            OFFLINE_ENV = crate::OFFLINE_ENV
        );
    }

    fs::create_dir_all(cache_dir)
        .with_context(|| format!("creating cache dir {}", cache_dir.display()))?;
    let tmp = cache_dir.join(format!(".{file_name}.part"));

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
