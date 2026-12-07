use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

/// Allocate an empty directory atomically on the remote machine. No previous
/// source tree or target directory is ever reused, including after a failure.
pub(crate) fn create(base: &Path) -> Result<PathBuf> {
    let parent = invocation_parent(base)?;
    Ok(tempfile::Builder::new()
        .prefix("run-")
        .tempdir_in(parent)?
        .keep())
}

pub(crate) fn remove(base: &Path, workspace: &Path) -> Result<()> {
    let parent = invocation_parent(base)?;
    ensure!(
        workspace.parent() == Some(parent.as_path())
            && workspace
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("run-"))
            && fs::symlink_metadata(workspace)?.is_dir(),
        "refusing to remove a path outside the invocation directories"
    );
    fs::remove_dir_all(workspace).context("remove completed invocation workspace")
}

fn invocation_parent(base: &Path) -> Result<PathBuf> {
    ensure!(base.is_absolute(), "remote root must be absolute");
    fs::create_dir_all(base).with_context(|| format!("create {}", base.display()))?;
    let base = base.canonicalize().context("resolve remote root")?;
    ensure!(
        base.parent().is_some(),
        "remote root cannot be the filesystem root"
    );
    let state = base.join(".rbuild");
    directory(&state)?;
    let invocations = state.join("invocations");
    directory(&invocations)?;
    Ok(invocations)
}

fn directory(path: &Path) -> Result<()> {
    match fs::create_dir(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error).with_context(|| format!("create {}", path.display())),
    }
    ensure!(
        fs::symlink_metadata(path)?.is_dir(),
        "workspace directory must not be a symlink: {}",
        path.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_invocation_is_fresh_even_through_aliases() {
        let base = tempfile::tempdir().unwrap();
        let first = create(base.path()).unwrap();
        fs::write(first.join("cached-output"), "old").unwrap();
        let alias = base.path().join("alias");
        std::os::unix::fs::symlink(base.path(), &alias).unwrap();
        let second = create(&alias).unwrap();
        assert_ne!(first, second);
        assert_eq!(fs::read_dir(&second).unwrap().count(), 0);
        remove(&alias, &first).unwrap();
        assert!(!first.exists());
        assert!(second.exists());
        assert!(remove(base.path(), base.path()).is_err());
        let outside = tempfile::tempdir().unwrap();
        let link = second.with_file_name("run-link");
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        assert!(remove(base.path(), &link).is_err());
        assert!(outside.path().exists());
    }
}
