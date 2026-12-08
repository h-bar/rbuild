use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, ensure};

const RETAINED_FAILURES: usize = 5;

pub(crate) struct WorkspaceLock {
    file: File,
}

impl Drop for WorkspaceLock {
    fn drop(&mut self) {
        let _ = unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// Allocate an empty directory atomically on the remote machine. No previous
/// source tree or target directory is ever reused, including after a failure.
pub(crate) fn create(base: &Path) -> Result<(PathBuf, WorkspaceLock)> {
    let parent = invocation_parent(base)?;
    let _ = prune_inactive(&parent, RETAINED_FAILURES);
    let workspace = tempfile::Builder::new()
        .prefix("run-")
        .tempdir_in(&parent)?
        .keep();
    let lock = try_lock(&workspace)?.context("lock newly allocated invocation workspace")?;
    Ok((workspace, lock))
}

pub(crate) fn remove(base: &Path, workspace: &Path) -> Result<()> {
    let parent = invocation_parent(base)?;
    ensure!(
        workspace.parent() == Some(parent.as_path())
            && is_run_dir_name(workspace)
            && fs::symlink_metadata(workspace)?.is_dir(),
        "refusing to remove a path outside the invocation directories"
    );
    fs::remove_dir_all(workspace).context("remove completed invocation workspace")
}

fn prune_inactive(invocations: &Path, keep: usize) -> Result<()> {
    let mut inactive = Vec::new();
    for entry in fs::read_dir(invocations)? {
        let entry = entry?;
        let path = entry.path();
        if !is_run_dir_name(&path) || !fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let Some(lock) = try_lock(&path)? else {
            continue;
        };
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.is_dir() {
            let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let name = entry.file_name().to_string_lossy().into_owned();
            inactive.push((modified, name, path, lock));
        }
    }
    inactive.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for (_, _, path, _lock) in inactive.into_iter().skip(keep) {
        let _ = fs::remove_dir_all(&path);
    }
    Ok(())
}

fn try_lock(path: &Path) -> Result<Option<WorkspaceLock>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("open {}", path.display())),
    };
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(Some(WorkspaceLock { file }));
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => return Ok(None),
            _ => return Err(error).with_context(|| format!("lock {}", path.display())),
        }
    }
}

fn is_run_dir_name(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with("run-"))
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
    use std::time::Duration;

    #[test]
    fn every_invocation_is_fresh_even_through_aliases() {
        let base = tempfile::tempdir().unwrap();
        let (first, first_lock) = create(base.path()).unwrap();
        fs::write(first.join("cached-output"), "old").unwrap();
        let alias = base.path().join("alias");
        std::os::unix::fs::symlink(base.path(), &alias).unwrap();
        let (second, _second_lock) = create(&alias).unwrap();
        assert_ne!(first, second);
        assert_eq!(fs::read_dir(&second).unwrap().count(), 0);
        remove(&alias, &first).unwrap();
        drop(first_lock);
        assert!(!first.exists());
        assert!(second.exists());
        assert!(remove(base.path(), base.path()).is_err());
        let outside = tempfile::tempdir().unwrap();
        let link = second.with_file_name("run-link");
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        assert!(remove(base.path(), &link).is_err());
        assert!(outside.path().exists());
    }

    #[test]
    fn pruning_keeps_recent_inactive_workspaces_and_skips_active_locks() {
        let base = tempfile::tempdir().unwrap();
        let (live, _live_lock) = create(base.path()).unwrap();
        let mut retained = Vec::new();
        for index in 0..7 {
            let (dir, lock) = create(base.path()).unwrap();
            let timestamp = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + index);
            lock.file.set_modified(timestamp).unwrap();
            drop(lock);
            retained.push(dir);
        }
        let (_next, _next_lock) = create(base.path()).unwrap();
        assert!(live.exists(), "locked workspace must never be pruned");
        assert!(!retained[0].exists() && !retained[1].exists());
        assert!(retained[2..].iter().all(|dir| dir.exists()));
    }
}
