//! Exclusive host-side directory lease for process plugins.
//!
//! Lock files live under `<host_data_dir>/plugins/locks/<plugin_id>.lock` so deleting
//! `<host_data_dir>/plugins/data/<plugin_id>` never unlinks an active lock inode.

use std::fs::{self, File};
use std::path::{Path, PathBuf};

use super::ProcessError;

pub fn plugin_lock_path(host_data_dir: &Path, plugin_id: &str) -> PathBuf {
    host_data_dir
        .join("plugins")
        .join("locks")
        .join(format!("{plugin_id}.lock"))
}

pub(crate) struct DirectoryLease {
    _file: File,
}

impl DirectoryLease {
    #[cfg(unix)]
    pub(crate) fn try_clone_for_owner(&self) -> Result<File, ProcessError> {
        self._file
            .try_clone()
            .map_err(|e| ProcessError::Io(format!("clone directory lease fd: {e}")))
    }
}

/// Attempts to acquire the exclusive non-blocking lease for `plugin_id`.
///
/// Returns `Ok(None)` only when another holder currently owns the lease. Any I/O
/// failure creating the lock directory or opening/locking the lock file returns `Err`.
pub(crate) fn try_claim_directory(
    host_data_dir: &Path,
    plugin_id: &str,
) -> Result<Option<DirectoryLease>, ProcessError> {
    let lock_path = plugin_lock_path(host_data_dir, plugin_id);
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| ProcessError::Io(format!("create {}: {e}", parent.display())))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
                .map_err(|e| ProcessError::Io(format!("chmod 0700 {}: {e}", parent.display())))?;
        }
    }
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| ProcessError::Io(format!("open {}: {e}", lock_path.display())))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(DirectoryLease { _file: file })),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(err)) => Err(ProcessError::Io(format!(
            "lock {}: {err}",
            lock_path.display()
        ))),
    }
}

/// Removes `dir` recursively, returning `Ok(())` only if it does not exist or is a
/// directory that was cleanly deleted. Non-directory entries and stat errors fail.
pub(crate) fn remove_dir_strict(dir: &Path) -> Result<(), ProcessError> {
    match fs::symlink_metadata(dir) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(ProcessError::Io(format!("stat {}: {err}", dir.display()))),
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(dir)
            .map_err(|err| ProcessError::Io(format!("purge {}: {err}", dir.display()))),
        Ok(_) => Err(ProcessError::Io(format!(
            "purge {}: path is not a directory",
            dir.display()
        ))),
    }
}
