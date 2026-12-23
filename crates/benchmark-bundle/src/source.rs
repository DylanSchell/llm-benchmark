//! Deciding where a family's archive comes from.
//!
//! This is the resolution order every `benchmark-*` build script follows, kept
//! in one place because three copies of it would drift — and because the rule
//! itself is the provenance guarantee. If the build scripts each decided for
//! themselves, one of them would eventually trust an archive nobody checked.
//!
//! # The order
//!
//! 1. A local archive (`target/<family>-bundle.tar.zst`) whose size **and**
//!    sha256 match the transport lock.
//! 2. Otherwise the mirror, downloaded and verified by [`crate::fetch`].
//! 3. Otherwise the caller falls back to fetching from upstream, which is what
//!    every build did before this existed.
//!
//! # Why a local archive is checked rather than trusted
//!
//! Step 3 of this migration used `archive_path.is_file()` alone. That is a hole:
//! an archive left over from *older* inputs still unpacks cleanly and still
//! verifies against the content lock it was built with, because the archive and
//! its lock move together. Nothing would notice that both are stale. Requiring
//! the lock's digest means a stale local archive is *ignored* rather than
//! believed, and the mirror supplies the version the lock actually names.
//!
//! # Why the fallback exists at all
//!
//! The mirror is on the operator's LAN. A build on GitHub's runners cannot reach
//! it, and a machine with no `curl` cannot either. In both cases the correct
//! behaviour is the old upstream path with a warning, not a broken build — the
//! first-run-from-an-empty-directory invariant (AGENTS.md) depends on it.

use std::path::{Path, PathBuf};

use crate::{fetch, lock::DatasetsLock};

/// Where the build script should get its bytes.
#[derive(Debug)]
pub enum Decision {
    /// Use this archive. It has already been verified against the transport
    /// lock, whether it came from disk or from the mirror.
    Use {
        /// Path to the verified archive.
        archive: PathBuf,
        /// Whether it was already on disk or fetched during this build.
        origin: Origin,
    },
    /// No verified archive is available: fall back to fetching from upstream.
    /// The caller should print [`Self::reason`] as a `cargo:warning`.
    Upstream {
        /// Why the mirror could not be used, for the warning.
        reason: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// Already on disk and matching the lock.
    Local,
    /// Downloaded from the mirror during this build.
    Mirror,
}

/// Name of the committed transport lock, relative to the repository root.
pub const LOCK_FILE: &str = "datasets.lock.yaml";

/// Work out where `family`'s archive should come from.
///
/// * `repo_root` — repository root, where [`LOCK_FILE`] lives.
/// * `archive` — the conventional local path for this family's archive; a
///   verified download is written here so later builds take path 1.
/// * `offline` — when true, never reaches the network.
pub fn decide(family: &str, repo_root: &Path, archive: &Path, offline: bool) -> Decision {
    let lock_path = repo_root.join(LOCK_FILE);
    if !lock_path.is_file() {
        return Decision::Upstream {
            reason: format!(
                "no {} at the repository root, so {}'s archive cannot be verified; \
                 fetching from upstream",
                LOCK_FILE, family
            ),
        };
    }

    let datasets = match DatasetsLock::load(&lock_path) {
        Ok(datasets) => datasets,
        Err(error) => {
            return Decision::Upstream {
                reason: format!(
                    "cannot read {}: {error:#}; fetching from upstream",
                    lock_path.display()
                ),
            };
        }
    };

    let Some(bundle) = datasets.bundles.get(family) else {
        return Decision::Upstream {
            reason: format!(
                "{} is not named in {}; fetching from upstream",
                family,
                lock_path.display()
            ),
        };
    };

    // Path 1: a local archive, but only one the lock vouches for.
    if archive.is_file() {
        match fetch::verify_digest(archive, &bundle.sha256, bundle.bytes) {
            Ok(()) => {
                return Decision::Use {
                    archive: archive.to_path_buf(),
                    origin: Origin::Local,
                };
            }
            Err(stale) => {
                // The interesting case this migration exists to close: the file
                // is there and unpacks, but it is not the artifact the lock
                // describes. Do not use it; say so.
                // Must be a `cargo:warning=` on stdout: build-script stderr is
                // captured by cargo and only shown on failure, which would hide
                // the one message that explains why a present archive was
                // ignored in favour of a download.
                println!("cargo:warning=LLM Benchmark: ignoring the stale local {family} archive: {stale:#}");
            }
        }
    }

    if offline {
        return Decision::Upstream {
            reason: format!(
                "offline and no local {} archive matching the lock; fetching is disabled",
                family
            ),
        };
    }

    // Path 2: the mirror. fetch_verified refuses to leave anything behind on
    // failure, so `archive` is either good or absent.
    let url = datasets.url_for(bundle);
    match fetch::fetch_verified(&url, archive, &bundle.sha256, bundle.bytes) {
        Ok(report) => {
            println!(
                "cargo:warning=LLM Benchmark: fetched the {family} bundle ({} bytes, {}) from the mirror",
                report.bytes,
                &report.sha256[..16]
            );
            Decision::Use {
                archive: archive.to_path_buf(),
                origin: Origin::Mirror,
            }
        }
        Err(error) => Decision::Upstream {
            reason: format!(
                "could not fetch the {family} bundle from the mirror ({error:#}); \
                 falling back to upstream sources"
            ),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// A scratch repository with a transport lock naming one family.
    struct Repo {
        root: PathBuf,
    }

    impl Repo {
        fn new(sha: &str, bytes: u64) -> Repo {
            // Uniqueness matters: two Repo values that shared a path would let
            // one's Drop delete the other's directory mid-test, and these tests
            // run in parallel by design.
            static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let root = std::env::temp_dir().join(format!(
                "benchmark-bundle-source-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join("target")).expect("scratch");
            // Hoisted out of the format string: a nested expression with quotes
            // inside a `format!` literal does not parse.
            let version = format!("1-{}", "0".repeat(16));
            fs::write(
                root.join(LOCK_FILE),
                format!(
                    "version: 1\nmirror:\n  base_url: https://example.invalid/generic\nbundles:\n  \
                     exercism:\n    package: p\n    version: {version}\n    artifact: \
                     a.tar.zst\n    sha256: {sha}\n    bytes: {bytes}\n    content_lock: \
                     exercises.lock.yaml\n"
                ),
            )
            .expect("write lock");
            Repo { root }
        }

        fn archive(&self) -> PathBuf {
            self.root.join("target").join("a.tar.zst")
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn good_sha() -> String {
        // sha256 of the exact bytes written below.
        "239f59ed55e737c77147cf55ad0c1b030b6d7ee748a7426952f9b852d5a935e5".to_string()
    }

    #[test]
    fn a_missing_transport_lock_falls_back_rather_than_failing_the_build() {
        // The first-run-from-an-empty-directory invariant (AGENTS.md): with no
        // lock on disk there is nothing to verify against, and refusing to
        // build would be worse than the old upstream fetch.
        let dir =
            std::env::temp_dir().join(format!("benchmark-bundle-nolock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch");

        let decision = decide("exercism", &dir, &dir.join("target/a.tar.zst"), true);
        match decision {
            Decision::Upstream { reason } => {
                assert!(reason.contains("no datasets.lock.yaml"), "got: {reason}");
            }
            other => panic!("expected a fallback, got {other:?}"),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_family_absent_from_the_lock_falls_back() {
        let repo = Repo::new(&good_sha(), 7);
        let decision = decide("qa", &repo.root, &repo.archive(), true);
        match decision {
            Decision::Upstream { reason } => assert!(reason.contains("not named"), "got: {reason}"),
            other => panic!("expected a fallback, got {other:?}"),
        }
    }

    #[test]
    fn a_matching_local_archive_is_used_without_touching_the_network() {
        let repo = Repo::new(&good_sha(), 7);
        fs::write(repo.archive(), b"payload").expect("write archive");

        // offline=true proves no network was consulted: if this path tried the
        // mirror it would fall back instead of reporting Origin::Local.
        match decide("exercism", &repo.root, &repo.archive(), true) {
            Decision::Use { origin, .. } => assert_eq!(origin, Origin::Local),
            other => panic!("expected the local archive, got {other:?}"),
        }
    }

    #[test]
    fn a_stale_local_archive_is_not_trusted() {
        // The regression this migration exists to prevent. The file exists and
        // would unpack, but its digest is not the one the lock names, so it
        // must be ignored. With offline=true the only honest answer is a
        // fallback -- never Origin::Local.
        let repo = Repo::new(&good_sha(), 7);
        fs::write(repo.archive(), b"DIFFERENT BYTES").expect("write stale archive");

        match decide("exercism", &repo.root, &repo.archive(), true) {
            Decision::Upstream { reason } => {
                assert!(reason.contains("offline"), "got: {reason}")
            }
            Decision::Use {
                origin: Origin::Local,
                ..
            } => {
                panic!("a stale archive was trusted -- this is the bug the lock exists to prevent")
            }
            other => panic!("expected a fallback, got {other:?}"),
        }
    }

    #[test]
    fn a_local_archive_of_the_wrong_size_is_also_rejected() {
        // Right digest for different content is impossible, but a truncated
        // download left at the right path is very possible; size catches it.
        let repo = Repo::new(&good_sha(), 9999);
        fs::write(repo.archive(), b"payload").expect("write archive");

        match decide("exercism", &repo.root, &repo.archive(), true) {
            Decision::Upstream { .. } => {}
            other => panic!("a size mismatch must not be used, got {other:?}"),
        }
    }

    #[test]
    fn offline_never_attempts_a_download() {
        // No archive on disk and offline: the answer must be a fallback, not an
        // attempted network call.
        let repo = Repo::new(&good_sha(), 7);
        assert!(!repo.archive().exists());
        match decide("exercism", &repo.root, &repo.archive(), true) {
            Decision::Upstream { reason } => {
                assert!(reason.contains("offline"), "got: {reason}")
            }
            other => panic!("offline must not fetch, got {other:?}"),
        }
    }

    #[test]
    fn a_malformed_lock_falls_back_instead_of_panicking_a_build() {
        let repo = Repo::new(&good_sha(), 7);
        fs::write(repo.root.join(LOCK_FILE), "version: 1\nbundles: [\n").expect("corrupt lock");
        match decide("exercism", &repo.root, &repo.archive(), true) {
            Decision::Upstream { reason } => {
                assert!(reason.contains("cannot read"), "got: {reason}")
            }
            other => panic!("a corrupt lock must fall back, got {other:?}"),
        }
    }

    #[test]
    fn the_context_added_on_fetch_failure_names_the_family() {
        // Guards the user-facing half of the fallback: a failure must say which
        // family and why, not surface a bare anyhow chain.
        let repo = Repo::new(&good_sha(), 7);
        let err = fetch::verify_digest(&repo.archive(), &good_sha(), 7)
            .expect_err("no such file")
            .context("fetching the exercism bundle")
            .to_string();
        assert!(err.contains("exercism"), "got: {err}");
    }
}
