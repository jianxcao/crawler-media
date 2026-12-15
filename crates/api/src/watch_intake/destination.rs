//! One stable Watch location for reservation, placement and receipt replay.
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use domain::{LibraryId, MediaKind};

use crate::Store;

#[derive(PartialEq, Eq)]
struct ResolvedDestination {
    root: PathBuf,
    physical_root: PathBuf,
    path: PathBuf,
    physical_path: PathBuf,
}

pub(super) struct PinnedDestination {
    resolved: ResolvedDestination,
    pub(super) scope: store::ScanWriteContext,
}

impl PinnedDestination {
    pub(super) fn new(
        store: &Store,
        root: &Path,
        destination: &Path,
        library: LibraryId,
        kind: MediaKind,
    ) -> Result<Self, String> {
        let resolved = resolve_intake_destination(root, destination)?;
        let expected = store
            .library_root_owning_key(root, kind)
            .map_err(|error| error.to_string())?;
        let same_owner = |path: &Path| -> Result<bool, String> {
            Ok(store
                .library_root_owning_key(path, kind)
                .map_err(|error| error.to_string())?
                == expected)
        };
        // Keep the recorded root identity as well as the physical containment.
        // An externally redirected configured root must not silently become a new root.
        if !expected
            .as_ref()
            .is_some_and(|(id, _)| id == &library.to_string())
            || store.recorded_path_key(&root.to_string_lossy())
                != store.recorded_path_key(&resolved.physical_root.to_string_lossy())
            || !same_owner(destination)?
            || !same_owner(&resolved.physical_path)?
        {
            return Err(outside_root(destination));
        }
        let scope = store
            .scan_write_context(&resolved.path, kind)
            .map_err(|error| error.to_string())?;
        if expected != Some((scope.library_id.to_string(), scope.root_id.clone()))
            || store.recorded_path_key(&resolved.path.to_string_lossy())
                != store.recorded_path_key(&resolved.physical_path.to_string_lossy())
        {
            return Err(outside_root(destination));
        }
        Ok(Self { resolved, scope })
    }

    pub(super) fn path(&self) -> &Path {
        &self.resolved.path
    }

    pub(super) fn into_path(self) -> PathBuf {
        self.resolved.path
    }

    pub(super) fn check_path(&self) -> Result<(), String> {
        if resolve_intake_destination(&self.resolved.root, self.path())? != self.resolved {
            return Err(format!(
                "Watch intake 已预留的目录发生变更: {}",
                self.path().display()
            ));
        }
        Ok(())
    }

    pub(super) fn check_ready(&self) -> Result<(), String> {
        self.check_path()?;
        match self.path().symlink_metadata() {
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            _ => Err(format!(
                "Watch intake 目标路径已存在或不可确认: {}",
                self.path().display()
            )),
        }
    }
}

fn resolve_intake_destination(root: &Path, dest: &Path) -> Result<ResolvedDestination, String> {
    let relative = dest.strip_prefix(root).map_err(|_| outside_root(dest))?;
    let name = relative.file_name().ok_or_else(|| outside_root(dest))?;
    if !relative
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
    {
        return Err(outside_root(dest));
    }
    let physical_root = resolve_directory_root(root).map_err(|error| path_error(dest, error))?;
    let mut parent = physical_root.clone();
    for component in relative.parent().into_iter().flat_map(Path::components) {
        parent.push(component.as_os_str());
        match parent.symlink_metadata() {
            Ok(_) => {
                parent = canonical_directory(&parent).map_err(|error| path_error(dest, error))?;
                // Check every hop, not just the last parent in the path.
                if !parent.starts_with(&physical_root) {
                    return Err(outside_root(dest));
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(path_error(dest, error)),
        }
    }
    let physical_path = parent.join(name);
    match physical_path.symlink_metadata() {
        Ok(metadata) if metadata.is_file() => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        // The leaf is a file name, never a directory alias.
        _ => {
            return Err(format!(
                "Watch intake 目标路径已存在或不可确认: {}",
                dest.display()
            ));
        }
    }
    let selected_relative = physical_path
        .strip_prefix(&physical_root)
        .map_err(|_| outside_root(dest))?;
    Ok(ResolvedDestination {
        root: root.to_path_buf(),
        path: root.join(selected_relative),
        physical_root,
        physical_path,
    })
}

fn resolve_directory_root(path: &Path) -> std::io::Result<PathBuf> {
    let mut current = path;
    let mut suffix = Vec::new();
    loop {
        if current.as_os_str().is_empty() {
            current = Path::new(".");
        }
        match current.symlink_metadata() {
            Ok(_) => {
                let mut resolved = canonical_directory(current)?;
                resolved.extend(suffix.into_iter().rev());
                return Ok(resolved);
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let (Some(name), Some(parent)) = (current.file_name(), current.parent()) else {
                    return Err(error);
                };
                suffix.push(name.to_os_string());
                current = parent;
            }
            Err(error) => return Err(error),
        }
    }
}

fn canonical_directory(path: &Path) -> std::io::Result<PathBuf> {
    let canonical = path.canonicalize()?;
    if canonical.metadata()?.is_dir() {
        Ok(canonical)
    } else {
        Err(std::io::Error::other(
            "Watch target parent is not a directory",
        ))
    }
}

fn outside_root(path: &Path) -> String {
    format!(
        "Watch intake 目标路径越出所属 Library 根目录: {}",
        path.display()
    )
}

fn path_error(path: &Path, error: std::io::Error) -> String {
    format!("Watch intake 目标目录无法确认: {}: {error}", path.display())
}
