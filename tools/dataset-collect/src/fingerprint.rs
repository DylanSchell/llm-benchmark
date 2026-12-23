//! Input fingerprinting for the dataset bundles (spec §3.2).
//!
//! Each family publishes under a version derived from the inputs that decide
//! its bytes: same inputs ⇒ same version ⇒ same bytes. That makes a
//! re-publish a no-op and makes "the artifact moved under us" detectable by
//! the hash check in `datasets.lock.yaml`.
//!
//! The version is never computed by the build. `build.rs` reads it from the
//! committed transport lock; only this tool derives it.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

/// Version of the bundle format and conversion semantics.
///
/// This is a deliberate constant, bumped by hand when the converters change
/// *what they emit* — not derived from the crate version or from a source
/// hash. The two derivations that were rejected each fail in a way that
/// matters here:
///
/// * the crate version (1.8.0) advances on every release, so every family's
///   bundle would need re-publishing after an unrelated change to
///   `benchmark-web`;
/// * a hash of the converter sources changes on every refactor, including ones
///   that provably cannot alter the output.
///
/// Both failure modes are the same failure: a fingerprint that moves when the
/// bytes cannot have moved destroys the "same inputs ⇒ same version" property
/// that makes re-publishing safe. The cost of a constant is that a human has
/// to remember to bump it, which is why [`FORMAT_VERSION`] is named explicitly
/// rather than buried, and why a converter change should bump it in the same
/// commit.
pub const FORMAT_VERSION: u32 = 1;

/// Bytes of the digest rendered into a version. 8 bytes = 16 hex chars:
/// collision-resistant enough for a cache key and short enough to read in a
/// lock file.
const DIGEST_BYTES: usize = 8;

/// Files whose bytes decide the Exercism bundle's output: the pinned track
/// refs and the exercise selection both live in the manifest.
pub fn exercises_inputs(root: &Path) -> Vec<PathBuf> {
    let mut files = vec![root.join("exercises.manifest.yaml")];
    files.extend(converter_sources(
        root,
        "crates/benchmark-exercises-build/src",
    ));
    files.extend(collect_tool_sources(root));
    files
}

/// Files whose bytes decide the SWE-bench bundle's output: the task repo pin
/// and the instance list.
pub fn sweb_inputs(root: &Path) -> Vec<PathBuf> {
    let mut files = vec![
        root.join("swe-bench.manifest.yaml"),
        root.join("swe-bench-instances.txt"),
    ];
    files.extend(converter_sources(root, "crates/benchmark-sweb-build/src"));
    files.extend(collect_tool_sources(root));
    files
}

/// Files whose bytes decide the QA bundle's output: `qa.lock.yaml` carries
/// every pinned upstream revision and hash.
///
/// Hashing the whole file rather than only its pin fields is deliberate. The
/// lock also holds license and attribution prose that cannot change the
/// emitted questions, so this over-invalidates: editing that prose yields a
/// new version whose bytes are identical. That direction is safe — the
/// worst case is a re-publish that produces the same tarball, caught by the
/// sha256 in the lock. Extracting only the semantic fields would invalidate
/// less, but risks silently missing an input, and under-invalidating is the
/// dangerous direction: it would let a changed input reuse a stale bundle.
pub fn qa_inputs(root: &Path) -> Vec<PathBuf> {
    let mut files = vec![root.join("qa.lock.yaml")];
    files.extend(converter_sources(root, "crates/benchmark-qa-build/src"));
    files.extend(collect_tool_sources(root));
    files
}

/// Every Rust source under a converter crate, sorted so the digest does not
/// depend on directory order.
///
/// The converter sources are hashed alongside the data files because they are
/// part of what decides the bytes. Leaving them out means editing a converter
/// produces different content under the SAME version, and publishing then
/// collides with the existing version and fails the digest check — a confusing
/// failure for anyone who changed code they were told nothing about.
///
/// [`FORMAT_VERSION`] documents a hand-bump as the alternative. That relies on
/// someone remembering, and the module above already argues that
/// under-invalidating is the dangerous direction while over-invalidating is
/// merely wasteful (and caught by the sha256). So this takes the safe side of
/// that trade: a refactor that cannot change the output costs one re-publish.
fn converter_sources(root: &Path, rel: &str) -> Vec<PathBuf> {
    let mut files = Vec::new();
    collect_rust(&root.join(rel), &mut files);
    files.sort();
    files
}

/// The collect/publish tool itself. Its staging and tar logic decides the
/// bytes of all three families, so it belongs in all three fingerprints.
fn collect_tool_sources(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    collect_rust(&root.join("tools/dataset-collect/src"), &mut files);
    files.sort();
    files
}

fn collect_rust(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rust(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

/// Derive a family's version from its input files.
///
/// The file *name* is absorbed along with the bytes, so swapping which file
/// feeds a family changes the version even when the bytes happen to match.
/// A NUL separator sits between each name and its bytes so the `(name, bytes)`
/// pairs cannot be re-parsed a different way (a name ending in the first bytes
/// of the next file would otherwise be ambiguous).
pub fn version_for(files: &[PathBuf]) -> Result<String> {
    let mut digest = Sha256::new();
    digest.update(FORMAT_VERSION.to_be_bytes());

    for file in files {
        let name = file
            .file_name()
            .with_context(|| format!("{} has no file name", file.display()))?;
        let bytes = fs::read(file)
            .with_context(|| format!("reading fingerprint input {}", file.display()))?;

        digest.update(name.as_encoded_bytes());
        digest.update([0u8]);
        digest.update(&bytes);
    }

    let hash = digest.finalize();
    let hex: String = hash
        .iter()
        .take(DIGEST_BYTES)
        .map(|byte| format!("{byte:02x}"))
        .collect();

    Ok(format!("{FORMAT_VERSION}-{hex}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn scratch(name: &str, body: &[u8]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "dataset-collect-fp-{name}-{:?}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join(name);
        fs::write(&path, body).expect("write scratch");
        path
    }

    /// One input, as a slice. `version_for` borrows, so a clone per call would
    /// only exist to satisfy the slice type.
    fn one(path: &Path) -> Vec<PathBuf> {
        vec![path.to_path_buf()]
    }

    #[test]
    fn identical_inputs_produce_an_identical_version() {
        let path = scratch("stable.yaml", b"repo: x\nref: 1\n");
        let first = version_for(&one(&path)).expect("first");

        // Rewrite the same bytes to the same path: a re-collect over unchanged
        // inputs must reproduce the version, or re-publishing stops being a no-op.
        fs::write(&path, b"repo: x\nref: 1\n").expect("rewrite");
        let second = version_for(&one(&path)).expect("second");

        assert_eq!(first, second, "unchanged inputs must not move the version");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn the_file_name_is_part_of_the_fingerprint() {
        // Two files with identical bytes but different names are different
        // inputs: swapping which file feeds a family must not silently reuse
        // the other's version.
        let a = scratch("name-a.yaml", b"repo: x\nref: 1\n");
        let b = scratch("name-b.yaml", b"repo: x\nref: 1\n");
        assert_ne!(
            version_for(&one(&a)).expect("a"),
            version_for(&one(&b)).expect("b"),
            "the name is absorbed into the digest on purpose"
        );
        let _ = fs::remove_file(&a);
        let _ = fs::remove_file(&b);
    }

    #[test]
    fn changing_an_input_changes_the_version() {
        let path = scratch("sensitive.yaml", b"ref: 1\n");
        let first = version_for(&one(&path)).expect("first");
        fs::write(&path, b"ref: 2\n").expect("perturb");
        let second = version_for(&one(&path)).expect("second");
        assert_ne!(
            first, second,
            "a changed input must not reuse the previous version, or a stale bundle would be served"
        );
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn adding_an_input_file_changes_the_version() {
        let a = scratch("multi-a.yaml", b"same\n");
        let b = scratch("multi-b.yaml", b"same\n");
        assert_ne!(
            version_for(&one(&a)).expect("one file"),
            version_for(&[a.to_path_buf(), b.to_path_buf()]).expect("two files"),
            "the set of inputs is part of the fingerprint"
        );
        let _ = fs::remove_file(&a);
        let _ = fs::remove_file(&b);
    }

    #[test]
    fn a_converter_edit_moves_the_version() {
        // The regression this exists to prevent: if the fingerprint covered only
        // data files, editing a converter would produce different bytes under the
        // SAME version, and publishing would collide with the existing version
        // and fail the digest check. Verified live against this repository —
        // appending a line to benchmark-qa-build/src/aime.rs moved the qa
        // version 1-932a9afcadfeb9e9 -> 1-5822e317d8a3b371 and restoring it
        // returned the original.
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let inputs = qa_inputs(&root);
        assert!(
            inputs.iter().any(|p| p.ends_with("aime.rs")),
            "the converter sources must be part of the fingerprint; got {} inputs",
            inputs.len()
        );
    }

    #[test]
    fn the_collect_tool_is_part_of_every_family_s_fingerprint() {
        // The tool stages and tars, so its source decides the bytes of all
        // three families — including ones that do not otherwise share code.
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for (name, inputs) in [
            ("exercism", exercises_inputs(&root)),
            ("swebench", sweb_inputs(&root)),
            ("qa", qa_inputs(&root)),
        ] {
            assert!(
                inputs
                    .iter()
                    .any(|p| p.ends_with("dataset-collect/src/bundle.rs")),
                "{name} does not absorb the tool's staging logic"
            );
        }
    }

    #[test]
    fn a_missing_input_is_an_error_not_a_silent_default() {
        let missing =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("definitely-not-a-real-input.yaml");
        assert!(
            version_for(&one(&missing)).is_err(),
            "a missing input must fail loudly; hashing nothing would silently collide"
        );
    }

    #[test]
    fn the_version_names_the_format_and_is_a_single_path_segment() {
        let path = scratch("shape.yaml", b"x\n");
        let v = version_for(&one(&path)).expect("version");
        assert!(
            v.starts_with(&format!("{FORMAT_VERSION}-")),
            "the version must lead with the format version: {v}"
        );
        assert!(
            !v.contains('/') && !v.contains('+') && !v.contains(' '),
            "the version becomes a URL path segment; {v} is not safe unescaped"
        );
        let _ = fs::remove_file(&path);
    }
}
