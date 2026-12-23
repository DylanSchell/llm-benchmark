//! Shared helpers for the collect tool: repo-root discovery, the offline
//! convention, tarball creation and digests.
//!
//! Nothing here sources, converts or verifies dataset content — that all lives
//! in the `benchmark-*-build` crates. This module only deals with paths,
//! environment parsing and packaging what those crates staged.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;
use zstd::Encoder;

/// Fixed zstd compression level. Fixed (not tunable) so the same tree always
/// compresses to the same bytes; level 6 is the level the mirror-size numbers
/// in docs/specs/dataset-bundle-mirroring.md §10.4 were measured at.
const ZSTD_LEVEL: i32 = 6;

/// Repo root: two levels up from this crate's manifest (`tools/dataset-collect`).
/// Mirrors how the build scripts derive `repo_root` from `CARGO_MANIFEST_DIR`.
pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("dataset-collect lives at tools/dataset-collect")
        .to_path_buf()
}

/// Offline-switch environment variable names. QA's lives in
/// `benchmark_qa_build::OFFLINE_ENV`; the exercises and SWE-bench build
/// scripts keep theirs inline, so the names are restated here. No new
/// environment variables are introduced.
pub const EXERCISES_OFFLINE_ENV: &str = "LLM_BENCHMARK_EXERCISES_OFFLINE";
pub const SWEB_OFFLINE_ENV: &str = "LLM_BENCHMARK_SWEB_OFFLINE";

/// Offline = the `--offline` flag, or the family's established env var. The
/// env vars are the mechanism the build scripts already use; parsing mirrors
/// them (`1` or `true`).
pub fn offline(env_var: &str, flag: bool) -> bool {
    flag || match std::env::var(env_var) {
        Ok(value) => value == "1" || value == "true",
        Err(_) => false,
    }
}

/// What `collect`'s manifest reports about one tarball.
pub struct Tarball {
    /// Absolute path of the tarball.
    pub path: PathBuf,
    /// Number of file entries in the tarball.
    pub files: usize,
    /// Compressed tarball (`.tar.zst`) size in bytes.
    pub bytes: u64,
    /// sha256 of the compressed tarball bytes.
    pub sha256: String,
}

/// Tar `root`'s files into `out` as a zstd-compressed tar (`.tar.zst`,
/// replacing any existing file) and report the manifest facts.
///
/// Entries are appended in sorted path order with zeroed mtime/uid/gid, and
/// the zstd stream runs at the fixed [`ZSTD_LEVEL`], so the same tree always
/// produces the same bytes (spec §3.2: same inputs ⇒ same bytes). File modes
/// are carried natively in the tar (spec §3.4, §10.3) — unlike the build-time
/// embed path, which needs the `file-modes.txt` sidecar only because
/// `rust-embed` embeds contents without permissions.
pub fn tar_tree(root: &Path, out: &Path) -> Result<Tarball> {
    if !root.is_dir() {
        bail!("{} is not a directory", root.display());
    }

    let mut paths = Vec::new();
    for entry in WalkDir::new(root).min_depth(1) {
        let entry = entry.with_context(|| format!("walking {}", root.display()))?;
        if entry.file_type().is_file() {
            paths.push(entry.into_path());
        }
    }
    paths.sort();

    let file = File::create(out).with_context(|| format!("creating {}", out.display()))?;
    let encoder = Encoder::new(file, ZSTD_LEVEL)
        .with_context(|| format!("opening a zstd encoder for {}", out.display()))?;
    let mut builder = tar::Builder::new(encoder);
    for path in &paths {
        let rel = path
            .strip_prefix(root)
            .with_context(|| format!("{} is not under {}", path.display(), root.display()))?;
        append_file(&mut builder, rel, path)?;
    }
    builder
        .finish()
        .with_context(|| format!("finishing the tar stream of {}", out.display()))?;
    let encoder = builder
        .into_inner()
        .with_context(|| format!("unwrapping the tar builder of {}", out.display()))?;
    encoder
        .finish()
        .with_context(|| format!("finishing the zstd stream of {}", out.display()))?;

    let bytes = fs::metadata(out)
        .with_context(|| format!("reading metadata of {}", out.display()))?
        .len();
    let sha256 = sha256_file(out)?;
    Ok(Tarball {
        path: out.to_path_buf(),
        files: paths.len(),
        bytes,
        sha256,
    })
}

fn append_file<W: Write>(builder: &mut tar::Builder<W>, rel: &Path, path: &Path) -> Result<()> {
    let mut data = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let meta =
        fs::metadata(path).with_context(|| format!("reading metadata of {}", path.display()))?;

    let mut header = tar::Header::new_gnu();
    header.set_size(meta.len());
    header.set_mode(file_mode(&meta)?);
    // Deterministic bytes: the tree's mtimes are staging artifacts, not inputs.
    header.set_mtime(0);
    header.set_uid(0);
    header.set_gid(0);
    header.set_entry_type(tar::EntryType::Regular);

    // `append_data` sets the entry's path — falling back to the GNU long-name
    // extension for paths too long for the header (the exercise tree has some)
    // — and updates the header checksum. Setting the path by hand would reject
    // those long paths.
    builder
        .append_data(&mut header, rel, &mut data)
        .with_context(|| format!("adding {} to tarball", path.display()))?;
    Ok(())
}

#[cfg(unix)]
fn file_mode(meta: &fs::Metadata) -> Result<u32> {
    use std::os::unix::fs::PermissionsExt;
    Ok(meta.permissions().mode() & 0o777)
}

#[cfg(not(unix))]
fn file_mode(_meta: &fs::Metadata) -> Result<u32> {
    Ok(0o644)
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buf)
            .with_context(|| format!("reading {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}
