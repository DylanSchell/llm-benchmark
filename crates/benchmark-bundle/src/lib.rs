//! Shared unpack logic for the pre-produced dataset bundle archives.
//!
//! `tools/dataset-collect collect` stages each family's embed-ready tree
//! (`target/exercises-bundle`, `target/sweb-bundle`, `target/qa-bundle`) and
//! tars it verbatim into `target/<family>-bundle.tar.zst` (spec
//! `docs/specs/dataset-bundle-mirroring.md` §3.3/§3.4). The three family
//! build scripts consume those archives through the single [`unpack`] entry
//! point here.
//!
//! Why a separate crate: the three `benchmark-*-build` crates are
//! independent of each other and of the runtime crates (`benchmark-qa-build`
//! in particular must keep zero dependencies that could close a package
//! cycle — see its `rng.rs`). Hosting the unpack logic in any one of them
//! would either drag that crate's dependencies into the other two build
//! graphs (qa-build's parquet/arrow/zip stack, for instance) or add arbitrary
//! cross-crate edges. A leaf crate with no workspace dependencies can be a
//! build-dependency of all three families with no cycle risk, and it keeps
//! the unpack logic in ONE place — this repo has a documented history of
//! duplicate implementations where edits to one copy had no effect
//! (AGENTS.md, "Verify before done").
//!
//! What this crate deliberately does NOT do: verify content against the
//! family locks. That is per-family logic (each family's lock schema and
//! drift gate live with its machinery crate) and stays in the build scripts /
//! `benchmark-*-build` crates. This crate only turns archive bytes into a
//! staged tree.
//!
//! [`lock`] is the exception to that boundary: the *transport* lock
//! (`datasets.lock.yaml`) is cross-family by nature, so its schema lives here
//! where both the collect tool and the build scripts can read the same
//! definition.

pub mod fetch;
pub mod lock;
pub mod source;

use std::fs::{self, File};
use std::io;
use std::path::{Component, Path};

use anyhow::{bail, Context, Result};

/// What [`unpack`] reports about the tree it materialised.
#[derive(Debug, Clone, Copy)]
pub struct UnpackReport {
    /// Number of regular files unpacked.
    pub files: usize,
}

/// Unpack a zstd-compressed tar (`.tar.zst`) into `dest`, replacing its
/// contents.
///
/// The archive is the embed-ready tree produced by `tools/dataset-collect`:
/// every entry is a regular file, modes are carried in the tar headers
/// (spec §10.3 — verified lossless), paths are sorted and mtimes are zeroed,
/// so the same tree always produces the same bytes.
///
/// Guarantees:
/// * `dest` is cleared first, so a file left over from an earlier path can
///   never survive into the embedded tree. This mirrors the staging behaviour
///   of the fetch paths (`assemble_from` clears its staging dir the same way).
/// * Only regular entries with safe relative paths are accepted. Absolute
///   paths, `..` components and non-regular entries are hard errors, so a
///   swapped or hostile archive cannot write outside `dest` or smuggle
///   symlinks into the tree `rust-embed` will embed.
/// * File modes are restored on unix. This is what keeps the Java track's
///   `gradlew` executable on the bundle path.
///
/// The caller is responsible for verifying the unpacked tree against the
/// family's committed lock — see each `build.rs`. An archive with no recorded
/// hash yet (`datasets.lock.yaml` lands in migration step 5) is trusted only
/// in the sense that its *contents* are about to be pin-checked by the caller.
pub fn unpack(archive: &Path, dest: &Path) -> Result<UnpackReport> {
    if !archive.is_file() {
        bail!("{} is not a file", archive.display());
    }

    if dest.exists() {
        fs::remove_dir_all(dest)
            .with_context(|| format!("clearing previous staging tree {}", dest.display()))?;
    }
    fs::create_dir_all(dest).with_context(|| format!("creating {}", dest.display()))?;

    let file = File::open(archive).with_context(|| format!("opening {}", archive.display()))?;
    let decoder = zstd::stream::read::Decoder::new(file)
        .with_context(|| format!("decoding the zstd stream of {}", archive.display()))?;
    let mut tar = tar::Archive::new(decoder);

    let mut files = 0usize;
    for entry in tar
        .entries()
        .with_context(|| format!("reading the tar entries of {}", archive.display()))?
    {
        let mut entry =
            entry.with_context(|| format!("reading an entry of {}", archive.display()))?;

        let entry_type = entry.header().entry_type();
        if entry_type != tar::EntryType::Regular {
            bail!(
                "{} contains a non-regular entry ({entry_type:?}); a bundle archive must hold \
                 regular files only",
                archive.display()
            );
        }
        // Bind the owned path first: `safe_relative_path` hands back a borrow of
        // its argument, so a temporary from `entry.path()?` would be dropped while
        // `rel` still borrows it.
        let entry_path = entry.path()?;
        let rel = safe_relative_path(&entry_path)
            .with_context(|| format!("unsafe entry path in {}", archive.display()))?;
        let mode = entry
            .header()
            .mode()
            .with_context(|| format!("reading the mode of an entry of {}", archive.display()))?;

        let target = dest.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        let mut out =
            File::create(&target).with_context(|| format!("creating {}", target.display()))?;
        io::copy(&mut entry, &mut out)
            .with_context(|| format!("unpacking {}", target.display()))?;
        drop(out);
        set_mode(mode, &target)
            .with_context(|| format!("applying the entry mode of {}", target.display()))?;
        files += 1;
    }

    Ok(UnpackReport { files })
}

/// Reject anything that is not a plain relative path: absolute paths, `..`,
/// `.` and prefix components could write outside the staging root or collide
/// with it. Only [`Component::Normal`] segments are accepted.
fn safe_relative_path(path: &Path) -> Result<&Path> {
    if path
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
    {
        Ok(path)
    } else {
        bail!(
            "entry path {} is not a safe relative path (absolute, `..` or non-normal components \
             are rejected)",
            path.display()
        )
    }
}

/// The tar carries modes natively (spec §10.3); restore them on unix. Windows
/// has no executable bit to carry, matching the mode sidecar's convention.
#[cfg(unix)]
fn set_mode(mode: u32, target: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(target, fs::Permissions::from_mode(mode & 0o777))
        .with_context(|| format!("setting permissions on {}", target.display()))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_mode(_mode: u32, _target: &Path) -> Result<()> {
    Ok(())
}
