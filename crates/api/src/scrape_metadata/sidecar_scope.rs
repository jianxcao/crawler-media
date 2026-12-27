//! Library-root-confined, lease-guarded atomic sidecar writes for artwork and NFO files.

use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use crate::management::ApiState;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SidecarScope {
    pub(crate) library_id: String,
    pub(crate) root_id: String,
    pub(crate) root_path: PathBuf,
    pub(crate) config_revision: i64,
}

impl SidecarScope {
    /// Capture a validated `(library_id, root_id)` scope from a consistent Library read snapshot.
    pub(crate) fn capture(
        state: &ApiState,
        library_id: &str,
        root_id: &str,
    ) -> Result<Self, String> {
        let store = state.store.as_ref();
        let lib_id = library_id.to_string();
        let r_id = root_id.to_string();
        let (root_path, config_revision) = store
            .with_read_snapshot(&[store::Db::Library], Duration::from_secs(2), || {
                if !store.library_accepts_work(&lib_id)? {
                    return Err(store::StoreError::Protected(
                        "library is not accepting work".into(),
                    ));
                }
                let rev = store.library_config_revision(&lib_id)?;
                let root = store
                    .list_library_roots()?
                    .into_iter()
                    .find(|r| r.enabled && r.library_id == lib_id && r.id == r_id)
                    .ok_or_else(|| {
                        store::StoreError::Missing(format!(
                            "enabled library root `{r_id}` not found for library `{lib_id}`"
                        ))
                    })?;
                Ok((root.path, rev))
            })
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        Ok(Self {
            library_id: library_id.to_string(),
            root_id: root_id.to_string(),
            root_path,
            config_revision,
        })
    }

    /// Capture the scope for a recorded video file path (using its owning `library_id` + `root_id`).
    pub(crate) fn capture_for_video(state: &ApiState, video: &Path) -> Result<Self, String> {
        let video_str = video.to_string_lossy().into_owned();
        let store = state.store.as_ref();
        let cov = store
            .with_read_snapshot(&[store::Db::Library], Duration::from_secs(2), || {
                store.file_coverage_by_path(&video_str)
            })
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("file coverage missing for `{video_str}`"))?;
        Self::capture(state, &cov.file.library_id.to_string(), &cov.file.root_id)
    }

    /// Re-check that the owning library is still accepting work at the captured revision
    /// and that the root entry is still enabled at the same path.
    pub(crate) fn admit(&self, state: &ApiState) -> Result<(), String> {
        let store = state.store.as_ref();
        let lib_id = self.library_id.clone();
        let r_id = self.root_id.clone();
        let expected_rev = self.config_revision;
        let expected_path = self.root_path.clone();
        store
            .with_read_snapshot(&[store::Db::Library], Duration::from_secs(2), || {
                if !store.library_accepts_work(&lib_id)? {
                    return Err(store::StoreError::Protected(
                        "library is not accepting work".into(),
                    ));
                }
                let cur_rev = store.library_config_revision(&lib_id)?;
                if cur_rev != expected_rev {
                    return Err(store::StoreError::Protected(
                        "library config revision changed".into(),
                    ));
                }
                let root = store
                    .list_library_roots()?
                    .into_iter()
                    .find(|r| r.enabled && r.library_id == lib_id && r.id == r_id)
                    .ok_or_else(|| {
                        store::StoreError::Protected("library root disabled or removed".into())
                    })?;
                if !paths_match(&root.path, &expected_path) {
                    return Err(store::StoreError::Protected(
                        "library root path changed".into(),
                    ));
                }
                Ok(())
            })
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())
    }

    /// Validate that `target` is strictly contained within `self.root_path` and that
    /// neither `target` nor any ancestor under `self.root_path` is a symlink.
    pub(crate) fn validate_target(&self, target: &Path) -> Result<PathBuf, String> {
        if !self.root_path.is_absolute() || !target.is_absolute() {
            return Err("sidecar scope paths must be absolute".into());
        }
        if target
            .components()
            .any(|c| matches!(c, Component::ParentDir))
        {
            return Err("sidecar target must not contain parent traversal".into());
        }
        let canon_root = std::fs::canonicalize(&self.root_path)
            .map_err(|e| format!("canonicalize library root failed: {e}"))?;
        let rel = target.strip_prefix(&self.root_path).map_err(|_| {
            format!(
                "sidecar target `{}` is outside library root `{}`",
                target.display(),
                self.root_path.display()
            )
        })?;
        if rel.as_os_str().is_empty() {
            return Err("sidecar target cannot equal library root".into());
        }
        let mut cursor = self.root_path.clone();
        for comp in rel.components() {
            cursor.push(comp);
            match std::fs::symlink_metadata(&cursor) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(format!(
                            "refusing symlink sidecar path `{}`",
                            cursor.display()
                        ));
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
                Err(err) => {
                    return Err(format!("stat `{}` failed: {err}", cursor.display()));
                }
            }
        }
        let Some(parent) = target.parent() else {
            return Err("sidecar target has no parent directory".into());
        };
        let canon_parent = std::fs::canonicalize(parent).map_err(|e| {
            format!(
                "canonicalize sidecar parent `{}` failed: {e}",
                parent.display()
            )
        })?;
        if !canon_parent.starts_with(&canon_root) {
            return Err(format!(
                "sidecar parent `{}` resolves outside library root `{}`",
                parent.display(),
                canon_root.display()
            ));
        }
        let file_name = target
            .file_name()
            .ok_or_else(|| "sidecar target missing file name".to_string())?;
        Ok(canon_parent.join(file_name))
    }
}

fn paths_match(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// Atomically write `bytes` to `target` inside `scope`, holding a `LibraryWorkLease`
/// and refusing symlinks or targets outside `scope.root_path`. Never falls back to
/// an unleased write.
pub(crate) fn atomic_write_sidecar(
    state: &ApiState,
    scope: &SidecarScope,
    target: &Path,
    bytes: &[u8],
) -> Result<(), String> {
    scope.validate_target(target)?;
    let lease = state
        .acquire_library_work(&scope.library_id)
        .map_err(|e| e.to_string())?;
    lease.publish(|| {
        scope.admit(state)?;
        let safe_dest = scope.validate_target(target)?;
        write_atomic_file(&safe_dest, bytes)
    })
}

fn write_atomic_file(dest: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = dest
        .parent()
        .ok_or_else(|| "sidecar destination has no parent".to_string())?;
    let name = dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("sidecar");
    let tmp = parent.join(format!(
        ".{name}.cmtmp-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let write_res = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, dest)?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "atomic sidecar write `{}` failed: {err}",
            dest.display()
        ));
    }
    Ok(())
}
