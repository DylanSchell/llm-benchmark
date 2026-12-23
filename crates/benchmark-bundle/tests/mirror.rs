//! End-to-end check of the mirror fetch against the live registry.
//!
//! Ignored by default because it reaches the network. Run it explicitly:
//!
//! ```text
//! cargo test -p benchmark-bundle --test mirror -- --ignored
//! ```
//!
//! This is the test that makes the mirror's guarantee real rather than assumed:
//! it downloads every published bundle through the same [`fetch_verified`] the
//! build scripts call, so a digest mismatch or a broken URL fails here instead
//! of in a CI build.

use std::fs;

use benchmark_bundle::{fetch, lock::DatasetsLock};

fn repo_lock() -> DatasetsLock {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../datasets.lock.yaml");
    DatasetsLock::load(&path).unwrap_or_else(|error| {
        panic!(
            "cannot read {}: {error}. The transport lock is produced by \
             `dataset-collect collect --lock datasets.lock.yaml`.",
            path.display()
        )
    })
}

#[test]
#[ignore = "reaches the network; run with --ignored"]
fn every_published_bundle_downloads_and_matches_its_lock_entry() {
    let datasets = repo_lock();
    let dir = std::env::temp_dir().join("benchmark-bundle-mirror-test");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("scratch dir");

    let mut checked = 0;
    let mut total_bytes = 0u64;

    for (family, bundle) in &datasets.bundles {
        let url = datasets.url_for(bundle);
        let dest = dir.join(&bundle.artifact);

        let report = fetch::fetch_verified(&url, &dest, &bundle.sha256, bundle.bytes)
            .unwrap_or_else(|error| panic!("fetching {family} from {url} failed: {error:#}"));

        assert_eq!(report.bytes, bundle.bytes, "{family}: byte count disagrees");
        assert_eq!(
            report.sha256, bundle.sha256,
            "{family}: digest disagrees with the lock"
        );
        assert!(dest.is_file(), "{family}: nothing was written");
        assert!(
            !dest
                .with_file_name(format!(
                    "{}.part",
                    dest.file_name().unwrap().to_string_lossy()
                ))
                .exists(),
            "{family}: a partial file was left behind after a successful fetch"
        );

        println!(
            "  {family}: {} bytes, {}",
            report.bytes,
            &report.sha256[..16]
        );
        checked += 1;
        total_bytes += report.bytes;
    }

    assert!(
        checked >= 3,
        "expected all three families, checked {checked}"
    );
    println!("  checked {checked} bundles, {total_bytes} bytes total");
}

#[test]
#[ignore = "reaches the network; run with --ignored"]
fn a_version_that_was_never_published_fails_rather_than_succeeding_quietly() {
    // The control for the test above: a 200 that is really a catch-all page
    // would make every other assertion here meaningless.
    let datasets = repo_lock();
    let bundle = datasets
        .bundles
        .values()
        .next()
        .expect("at least one bundle");
    let bogus = format!(
        "{}/{}/0-not-a-real-version/{}",
        datasets.mirror.base_url, bundle.package, bundle.artifact
    );

    let dir = std::env::temp_dir().join("benchmark-bundle-mirror-negative");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("scratch dir");
    let dest = dir.join("should-not-exist.tar.zst");

    let result = fetch::fetch_verified(&bogus, &dest, &"0".repeat(64), 1);
    assert!(
        result.is_err(),
        "a nonexistent version must not fetch cleanly"
    );
    assert!(
        !dest.exists(),
        "a failed fetch must leave no archive behind for a later build to unpack"
    );
}
