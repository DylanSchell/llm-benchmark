//! Tar in/out for the cluster sandbox.
//!
//! A pod has no bind mounts: the app owns the host-side workspace, tars it into the pod's
//! `/workspace` before a command, and tars it back out after, so trace collection and AoC answer
//! reading see the same files the agent wrote. The archive is built in-process (the `tar` crate)
//! because the app image is a slim Debian image and should not depend on a host `tar` binary.

use std::fs;
use std::io::{self, Cursor};
use std::path::{Path, PathBuf};

/// Build an uncompressed tar archive of `root`, skipping top-level entries named in `skip`.
///
/// `skip` exists because `.pi` and `.claude` live inside the host work directory for the docker
/// path, where they are separate mounts; in a pod they belong under `/home/runner`, not
/// `/workspace/.pi`.
pub fn tar_tree(root: &Path, skip: &[&str]) -> io::Result<Vec<u8>> {
    let mut builder = tar::Builder::new(Vec::new());
    append_tree(&mut builder, root, Path::new(""), skip)?;
    builder.finish()?;
    builder.into_inner()
}

fn append_tree(
    builder: &mut tar::Builder<Vec<u8>>,
    root: &Path,
    relative: &Path,
    skip: &[&str],
) -> io::Result<()> {
    let full = root.join(relative);
    let metadata = fs::symlink_metadata(&full)?;

    if metadata.is_dir() {
        // A top-level directory named in `skip` is excluded entirely, not just its children.
        if relative.components().count() == 1
            && relative
                .file_name()
                .map(|name| skip.iter().any(|s| name.to_string_lossy() == *s))
                .unwrap_or(false)
        {
            return Ok(());
        }
        for entry in fs::read_dir(&full)? {
            let entry = entry?;
            let name = entry.file_name();
            append_tree(builder, root, &relative.join(name), skip)?;
        }
        return Ok(());
    }

    if metadata.is_file() {
        let mut file = fs::File::open(&full)?;
        builder.append_file(relative, &mut file)?;
    }
    // Symlinks are skipped: exercise materialisation writes regular files, and a pod-side
    // symlink escaping the workspace is not something this path needs to reproduce.
    Ok(())
}

/// Extract an archive produced by `tar -C <dir> -cf - .` into `dest`.
pub fn untar_into(bytes: &[u8], dest: &Path) -> io::Result<()> {
    fs::create_dir_all(dest)?;
    let mut archive = tar::Archive::new(Cursor::new(bytes));
    archive.unpack(dest)?;
    Ok(())
}

/// The host work directory for one exercise, if the caller supplied one.
pub fn host_dir(path: Option<&str>) -> Option<PathBuf> {
    path.filter(|p| !p.is_empty()).map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tar_skips_pi_and_claude_but_keeps_workspace_files() {
        let root = std::env::temp_dir().join(format!("llmb-tar-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join(".pi").join("agent")).unwrap();
        fs::create_dir_all(root.join(".claude")).unwrap();
        fs::write(root.join(".pi").join("agent").join("models.json"), "{}").unwrap();
        fs::write(root.join(".claude").join("x"), "x").unwrap();
        fs::write(root.join("README.md"), "hello").unwrap();

        let bytes = tar_tree(&root, &[".pi", ".claude"]).unwrap();
        let mut archive = tar::Archive::new(Cursor::new(bytes));
        let names: Vec<String> = archive
            .entries()
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path().unwrap().to_string_lossy().to_string())
            .collect();
        let _ = fs::remove_dir_all(&root);

        assert!(names.contains(&"README.md".to_string()));
        assert!(
            names.iter().all(|n| !n.starts_with(".pi")),
            "pi must not land in /workspace: {names:?}"
        );
        assert!(
            names.iter().all(|n| !n.starts_with(".claude")),
            "claude must not land in /workspace: {names:?}"
        );
    }

    #[test]
    fn tar_round_trips_and_preserves_mode() {
        use std::os::unix::fs::PermissionsExt;

        let src = std::env::temp_dir().join(format!("llmb-tar-src-{}", uuid::Uuid::new_v4()));
        let dst = std::env::temp_dir().join(format!("llmb-tar-dst-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("run.sh"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(src.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();

        let bytes = tar_tree(&src, &[]).unwrap();
        untar_into(&bytes, &dst).unwrap();

        let mode = fs::metadata(dst.join("run.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let _ = fs::remove_dir_all(&src);
        let _ = fs::remove_dir_all(&dst);
        assert_eq!(
            mode, 0o755,
            "executable bit must survive the pod round trip"
        );
    }
}
