//! `publish` — push the bundles to the Forgejo generic package registry.
//!
//! Transport only. Nothing here re-derives, re-verifies content or converts;
//! `collect` owns all of that and `verify` owns re-checking it. This moves
//! bytes that `collect` already produced and proved.
//!
//! ## Why dry-run is the default
//!
//! Uploading is externally visible and the registry has **no package-listing
//! API** (verified 2026-12-23, spec §3.1): a 404 from a listing route says
//! nothing about whether the store is empty. So a mistake cannot be discovered
//! by looking — it can only be undone, and undoing is version-by-version.
//! `publish` therefore validates everything and prints a plan unless
//! `--execute` is passed.
//!
//! ## Credentials
//!
//! The token is read from an environment variable and handed to curl through
//! `--config -` on **stdin**. It is never placed in argv, where it would be
//! visible in `ps` output to every other process on the machine, and it is
//! never written to a log line or an error message.
//!
//! ## What is NOT verified
//!
//! Whether re-uploading an already-existing version returns `201` or an error
//! is unknown, and cannot be determined without touching the registry. The code
//! treats any non-2xx as failure and surfaces the body, so a collision will be
//! loud rather than silent — but it is not yet known to be idempotent.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};

use crate::lockfile::{self, DatasetsLock};

/// Environment variable consulted for the registry token unless overridden.
pub const DEFAULT_TOKEN_ENV: &str = "FORGEJO_TOKEN";

/// Which family to act on, and where.
pub struct Request<'a> {
    pub lock_path: &'a Path,
    /// `None` means every family in the lock.
    pub family: Option<&'a str>,
    pub execute: bool,
    pub token_env: &'a str,
}

pub fn run(request: Request<'_>) -> Result<()> {
    let lock = load_lock(request.lock_path)?;
    let families = select(&lock, request.family)?;

    println!(
        "{}",
        if request.execute {
            "publish: EXECUTE — this writes to the registry"
        } else {
            "publish: DRY RUN — nothing will be uploaded (pass --execute to upload)"
        }
    );
    println!("  lock:   {}", request.lock_path.display());
    println!("  mirror: {}", lock.mirror.base_url);

    // Verification happens in BOTH modes. A dry run that skips the checks it
    // depends on proves nothing about the run that will actually upload.
    let mut prepared = Vec::new();
    for (key, bundle) in &families {
        let artifact = artifact_path(request.lock_path, &bundle.artifact)?;
        verify_digest(&artifact, &bundle.sha256).with_context(|| {
            format!("family `{key}`: the local artifact does not match the lock")
        })?;
        let url = registry_url(
            &lock.mirror.base_url,
            &bundle.package,
            &bundle.version,
            &bundle.artifact,
        );
        println!("\n  {key}");
        println!("    package:  {}", bundle.package);
        println!("    version:  {}", bundle.version);
        println!(
            "    artifact: {} ({} bytes, sha256 verified)",
            bundle.artifact,
            bundle_sha_bytes(&artifact)?
        );
        println!("    url:      {url}");
        prepared.push((key.clone(), bundle, artifact));
    }

    if !request.execute {
        println!(
            "\nDry run complete: {} family/families validated, nothing uploaded.",
            prepared.len()
        );
        return Ok(());
    }

    let token = resolve_token(request.token_env)?;
    for (key, bundle, artifact) in &prepared {
        upload(
            &lock.mirror.base_url,
            &bundle.package,
            &bundle.version,
            &bundle.artifact,
            artifact,
            &token,
        )
        .with_context(|| format!("uploading `{key}`"))?;
        println!("  uploaded {key} @ {}", bundle.version);
    }
    println!("\nPublished {} package(s).", prepared.len());
    Ok(())
}

/// Delete one published version. Deletion is version-level only — the registry
/// has no package-level delete (a package DELETE 404s, verified 2026-12-23) —
/// so reversing an N-version publish takes N calls.
pub fn unpublish(
    base_url: &str,
    package: &str,
    version: &str,
    execute: bool,
    token_env: &str,
) -> Result<()> {
    let url = format!(
        "{}/{}/{}",
        base_url.trim_end_matches('/'),
        percent_encode(package),
        percent_encode(version)
    );
    if !execute {
        println!("unpublish: DRY RUN — nothing will be deleted (pass --execute to delete)");
        println!("  url: {url}");
        return Ok(());
    }
    let token = resolve_token(token_env)?;
    delete(&url, &token).context("deleting the version")?;
    println!("  deleted {package} @ {version}");
    Ok(())
}

pub fn load_lock(path: &Path) -> Result<DatasetsLock> {
    let text = std::fs::read_to_string(path).with_context(|| {
        format!(
            "reading {} — run `dataset-collect collect --lock {}` first; \
             nothing commits that file for you",
            path.display(),
            path.display()
        )
    })?;
    DatasetsLock::from_yaml(&text).with_context(|| format!("parsing {}", path.display()))
}

/// Pick the families to act on. An unknown name is an error, not an empty set:
/// a typo would otherwise produce a successful no-op that looks like a publish.
fn select<'a>(
    lock: &'a DatasetsLock,
    family: Option<&'a str>,
) -> Result<Vec<(String, &'a lockfile::Bundle)>> {
    match family {
        None => Ok(lock.bundles.iter().map(|(k, v)| (k.clone(), v)).collect()),
        Some(name) => match lock.bundles.get(name) {
            Some(bundle) => Ok(vec![(name.to_string(), bundle)]),
            None => {
                let mut known: Vec<&str> = lock.bundles.keys().map(String::as_str).collect();
                known.sort();
                bail!(
                    "the lock has no family `{name}`; it has: {}",
                    known.join(", ")
                )
            }
        },
    }
}

/// The tarball sits beside the lock (it lives in `target/`, the lock is at the
/// repo root), so resolve it relative to the lock's own directory.
fn artifact_path(lock_path: &Path, artifact: &str) -> Result<PathBuf> {
    let root = lock_path
        .parent()
        .context("the lock path has no parent directory")?;
    let direct = root.join(artifact);
    if direct.exists() {
        return Ok(direct);
    }
    // `collect` writes tarballs under target/ while printing bare names.
    let in_target = root.join("target").join(artifact);
    if in_target.exists() {
        return Ok(in_target);
    }
    bail!(
        "cannot find `{artifact}` next to the lock (looked in {} and {}); run `collect` first",
        direct.display(),
        in_target.display()
    )
}

/// Refuse to upload anything whose bytes are not the bytes the lock describes.
fn verify_digest(path: &Path, expected: &str) -> Result<()> {
    let actual = sha256_file(path)?;
    if actual == expected {
        return Ok(());
    }
    bail!(
        "sha256 mismatch for {}: lock says {expected}, the file on disk is {actual}",
        path.display()
    )
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut digest = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buf)
            .with_context(|| format!("reading {}", path.display()))?;
        if read == 0 {
            break;
        }
        digest.update(&buf[..read]);
    }
    Ok(digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn bundle_sha_bytes(path: &Path) -> Result<String> {
    Ok(std::fs::metadata(path)
        .with_context(|| format!("stat {}", path.display()))?
        .len()
        .to_string())
}

/// Percent-encode a URL path segment.
///
/// `+` in particular must become `%2B`: left bare, the registry's version
/// segment would read it as a space (verified 2026-12-23 — build metadata like
/// `1.2.3+abc1234` only uploads when the `+` is encoded). Current versions are
/// `1-<hex>` and contain nothing to encode; encoding anyway keeps a future
/// format change from silently corrupting a URL.
fn percent_encode(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        match byte {
            // RFC 3986 unreserved characters pass through untouched.
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn registry_url(base_url: &str, package: &str, version: &str, artifact: &str) -> String {
    format!(
        "{}/{}/{}/{}",
        base_url.trim_end_matches('/'),
        percent_encode(package),
        percent_encode(version),
        percent_encode(artifact)
    )
}

/// The token is read from the environment and passed to curl on stdin, never in
/// argv. The helper that mints these tokens writes the secret to stdout, so it
/// must be captured into a variable and never echoed.
fn resolve_token(token_env: &str) -> Result<String> {
    std::env::var(token_env).with_context(|| {
        format!(
            "{token_env} is not set. See ~/.pi/agent/credentials/forgejo.md; \
             the helper prints the token to stdout, so capture it into a variable \
             rather than pasting it into a command line"
        )
    })
}

/// Escape a value for curl's `--config` file format.
fn config_escape(value: &str) -> Result<String> {
    // curl's config parser is line-oriented, so a raw newline would end the
    // header directive early and let whatever followed be parsed as a further
    // directive. Escaping a newline is not safe either, because curl would
    // interpret the escape back into a newline. A registry token is printable
    // ASCII, so control characters are refused rather than escaped.
    if let Some(bad) = value.bytes().find(|byte| *byte < 0x20 || *byte == 0x7f) {
        bail!(
            "the token contains a control character ({bad:#04x}); curl's config format is \
             line-oriented and a newline could inject a directive, so it is refused, not escaped"
        );
    }
    Ok(escape_config_value(value))
}

/// The quoting half of `config_escape`, split out so the escape table stays a
/// single readable expression.
fn escape_config_value(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Run curl with the auth header supplied on stdin via `--config -`.
///
/// Returns (status, body). The body is kept so a rejection is legible — the
/// registry answers a raw (non-multipart) PUT with a 500 and a message that
/// explains itself, which would otherwise be thrown away.
fn curl(method: &str, url: &str, file: Option<&Path>, token: &str) -> Result<(u16, String)> {
    let mut command = Command::new("curl");
    command
        .arg("--config")
        .arg("-")
        .args(["--silent", "--show-error"])
        .args(["--request", method])
        .args(["--write-out", "\n%{http_code}"])
        .arg("--max-time")
        .arg("600")
        .arg(url);

    if let Some(path) = file {
        // -F makes curl send multipart/form-data, which the registry requires:
        // a raw body 500s with "request Content-Type isn't multipart/form-data".
        command
            .arg("--file")
            .arg(format!("file=@{}", path.display()));
    }

    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawning curl (is it installed?)")?;

    let header = format!(
        "header = \"Authorization: token {}\"\n",
        config_escape(token).context("refusing to build an auth header from an unsafe token")?
    );
    child
        .stdin
        .take()
        .context("curl stdin was not piped")?
        .write_all(header.as_bytes())
        .context("writing the auth header to curl's config")?;

    let output = child.wait_with_output().context("running curl")?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

    if !output.status.success() {
        // Never echo the token; only curl's own diagnostics are safe to show.
        bail!("curl failed for {method} {url}: {}", stderr.trim());
    }

    let (body, status) = match stdout.rsplit_once('\n') {
        Some((body, code)) => (body.to_string(), code.trim().parse::<u16>().unwrap_or(0)),
        None => (stdout, 0),
    };
    Ok((status, body))
}

fn upload(
    base_url: &str,
    package: &str,
    version: &str,
    artifact: &str,
    file: &Path,
    token: &str,
) -> Result<()> {
    let url = registry_url(base_url, package, version, artifact);
    let (status, body) = curl("PUT", &url, Some(file), token)?;
    if status == 201 || status == 200 {
        return Ok(());
    }
    // 409 here would mean "already exists", but that is a guess: the exact
    // behaviour was never verified and cannot be probed without publishing.
    bail!("registry returned {status} for PUT {url}: {}", body.trim())
}

fn delete(url: &str, token: &str) -> Result<()> {
    let (status, body) = curl("DELETE", url, None, token)?;
    if status == 204 || status == 200 {
        return Ok(());
    }
    bail!(
        "registry returned {status} for DELETE {url}: {}",
        body.trim()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plus_is_encoded_or_the_version_segment_reads_it_as_a_space() {
        assert_eq!(percent_encode("1.2.3+abc1234"), "1.2.3%2Babc1234");
    }

    #[test]
    fn the_characters_current_versions_use_pass_through_untouched() {
        // `1-ee7b3c5959f0088b` and the package/artifact names must survive
        // unchanged, or every upload URL would be needlessly escaped.
        for segment in [
            "1-ee7b3c5959f0088b",
            "llm-benchmark-corpus-exercism",
            "qa-bundle.tar.zst",
        ] {
            assert_eq!(percent_encode(segment), segment);
        }
    }

    #[test]
    fn nothing_that_could_break_out_of_a_path_segment_survives() {
        assert_eq!(percent_encode("a/b"), "a%2Fb");
        assert_eq!(percent_encode("../etc"), "..%2Fetc");
        assert_eq!(percent_encode("a b"), "a%20b");
        assert_eq!(percent_encode("?x=1"), "%3Fx%3D1");
        assert_eq!(percent_encode("#frag"), "%23frag");
    }

    #[test]
    fn the_url_is_built_in_the_order_the_registry_actually_serves() {
        // Observed working order: .../<owner>/generic/<package>/<version>/<file>.
        let url = registry_url(
            "https://forgejo.schell.io/api/packages/dylan/generic",
            "llm-benchmark-corpus-qa",
            "1-7c41e8fc1a0568b5",
            "qa-bundle.tar.zst",
        );
        assert!(
            url.ends_with("/api/packages/dylan/generic/llm-benchmark-corpus-qa/1-7c41e8fc1a0568b5/qa-bundle.tar.zst"),
            "the generic segment comes after the owner, and the file last: {url}"
        );
    }

    #[test]
    fn a_trailing_slash_on_the_base_url_does_not_double_up() {
        let url = registry_url(
            "https://example.invalid/generic/",
            "pkg",
            "1-abc",
            "f.tar.zst",
        );
        assert!(!url.contains("//pkg"), "a doubled slash would 404: {url}");
    }

    #[test]
    fn a_digest_mismatch_is_an_error_rather_than_a_warning() {
        let dir =
            std::env::temp_dir().join(format!("dataset-collect-publish-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("mismatch.tar.zst");
        std::fs::write(&path, b"contents").expect("write");

        let result = verify_digest(&path, &"0".repeat(64));
        assert!(
            result.is_err(),
            "uploading a file that is not the locked bytes must fail"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_correct_digest_passes() {
        let dir =
            std::env::temp_dir().join(format!("dataset-collect-publish-ok-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("match.tar.zst");
        std::fs::write(&path, b"contents").expect("write");
        let expected = sha256_file(&path).expect("digest");
        assert!(verify_digest(&path, &expected).is_ok());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn an_unknown_family_name_is_an_error_not_a_silent_no_op() {
        let lock = DatasetsLock::from_yaml(
            "version: 1\nmirror:\n  base_url: https://example.invalid\nbundles:\n  qa:\n    \
             package: p\n    version: 1-abc\n    artifact: a\n    sha256: s\n    bytes: 1\n    \
             content_lock: qa.lock.yaml\n",
        )
        .expect("parse");
        assert!(
            select(&lock, Some("exercism")).is_err(),
            "a typo must not publish nothing"
        );
        assert!(select(&lock, Some("qa")).is_ok());
        assert_eq!(select(&lock, None).expect("all").len(), 1);
    }

    #[test]
    fn a_token_carrying_a_newline_cannot_inject_a_curl_directive() {
        // curl's config format is line-oriented. A raw newline in the header
        // value would terminate it and let the rest be read as a new directive,
        // so such a token is refused outright rather than escaped.
        assert!(config_escape("tok\nenable = 1").is_err());
        assert!(config_escape("tok\r\nenable = 1").is_err());
        assert!(config_escape("tok\u{0}en").is_err());
    }

    #[test]
    fn an_ordinary_token_has_its_quotes_escaped() {
        assert_eq!(
            config_escape("tok\"en").expect("printable token"),
            "tok\\\"en"
        );
    }

    #[test]
    fn each_segment_is_encoded_separately_so_the_url_shape_is_preserved() {
        // Encoding the whole URL at once would escape the separators and turn a
        // valid path into a single opaque segment.
        let url = registry_url("https://example.invalid/g", "pk g", "1-a+b", "f n.tar.zst");
        assert_eq!(
            url,
            "https://example.invalid/g/pk%20g/1-a%2Bb/f%20n.tar.zst"
        );
    }
}
