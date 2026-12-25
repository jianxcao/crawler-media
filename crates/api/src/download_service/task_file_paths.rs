//! Single-pass host file path and storage root resolution for downloader `TaskFileSet` entries.
//!
//! `TaskFileSet.files` follows a strict contract:
//! - Absolute entries were already mapped once by the downloader adapter to host paths
//!   and must never be passed through `PathMap::remap` a second time.
//! - Relative entries are joined with `TaskFileSet.save_path` and mapped at most once.

use std::path::{Component, Path, PathBuf};

use downloader::PathMap;

/// Resolve a `TaskFileSet` file entry into `(host_path, candidate_storage_root)`.
///
/// Rejects relative paths that cannot become absolute and any path that cannot be
/// proved inside a configured `PathMap` target when `maps` is non-empty.
pub(crate) fn resolve_task_file(
    save_path: &str,
    file: &Path,
    maps: &[PathMap],
) -> Result<(PathBuf, PathBuf), &'static str> {
    if file.is_relative() {
        let raw_full = Path::new(save_path).join(file);
        if !maps.is_empty() {
            if let Some((mapped, map)) =
                maps.iter().find_map(|m| m.remap(&raw_full).map(|p| (p, m)))
            {
                return Ok((mapped, map.to.clone()));
            }
            if raw_full.is_absolute()
                && let Some(root) = select_deepest_mapped_root(&raw_full, maps)
            {
                return Ok((raw_full, root));
            }
            return Err("unmapped-container-path");
        }
        if !raw_full.is_absolute() {
            return Err("relative-path");
        }
        let root = same_host_root(save_path, &raw_full)?;
        return Ok((raw_full, root));
    }

    if !maps.is_empty() {
        let root = select_deepest_mapped_root(file, maps).ok_or("unmapped-container-path")?;
        return Ok((file.to_path_buf(), root));
    }
    let root = same_host_root(save_path, file)?;
    Ok((file.to_path_buf(), root))
}

/// Resolve a `TaskFileSet` file entry to a single-mapped host path string for
/// sibling-path protection or unverifiable-entry reporting, without ever
/// double-mapping an already-absolute path.
pub(crate) fn resolve_task_file_path_lossy(
    save_path: &str,
    file: &Path,
    maps: &[PathMap],
) -> String {
    if let Ok((host_path, _)) = resolve_task_file(save_path, file, maps) {
        return host_path.to_string_lossy().into_owned();
    }
    if file.is_relative() {
        let joined = Path::new(save_path).join(file);
        downloader::apply_maps(&joined, maps)
            .to_string_lossy()
            .into_owned()
    } else {
        file.to_string_lossy().into_owned()
    }
}

/// Map a raw downloader `save_path` directory once to a host path string.
pub(crate) fn map_save_path_once(save_path: &str, maps: &[PathMap]) -> String {
    if save_path.trim().is_empty() {
        save_path.to_string()
    } else {
        downloader::apply_maps(Path::new(save_path), maps)
            .to_string_lossy()
            .into_owned()
    }
}

fn select_deepest_mapped_root(host_path: &Path, maps: &[PathMap]) -> Option<PathBuf> {
    let has_parent_dir = host_path
        .components()
        .any(|c| matches!(c, Component::ParentDir));
    let canon_parent = host_path
        .parent()
        .and_then(|p| std::fs::canonicalize(p).ok());
    maps.iter()
        .filter(|m| m.to.is_absolute())
        .filter_map(|map| {
            if let (Some(cp), Ok(canon_to)) = (&canon_parent, std::fs::canonicalize(&map.to)) {
                return cp
                    .starts_with(&canon_to)
                    .then(|| (canon_to.components().count(), map.to.clone()));
            }
            if !has_parent_dir && host_path.starts_with(&map.to) {
                return Some((map.to.components().count(), map.to.clone()));
            }
            None
        })
        .max_by_key(|(depth, _)| *depth)
        .map(|(_, root)| root)
}

fn same_host_root(save_path: &str, host_path: &Path) -> Result<PathBuf, &'static str> {
    if !save_path.trim().is_empty() && Path::new(save_path).is_absolute() {
        Ok(PathBuf::from(save_path))
    } else {
        host_path
            .parent()
            .map(Path::to_path_buf)
            .ok_or("missing-parent-dir")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_and_chained_maps_never_remap_absolute_host_paths() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let d_dir = dir.path().join("D");
        let qb_dir = d_dir.join("qb");
        let chained_b = dir.path().join("B");
        let chained_c = dir.path().join("C");
        std::fs::create_dir_all(&qb_dir).unwrap();
        std::fs::create_dir_all(&chained_b).unwrap();
        std::fs::create_dir_all(&chained_c).unwrap();

        // 1) Overlapping D -> D/qb: adapter delivers absolute D/qb/x.mkv.
        let maps = vec![PathMap::new(d_dir.to_str().unwrap(), qb_dir.clone())];
        let file = qb_dir.join("x.mkv");
        let (host, root) = resolve_task_file(d_dir.to_str().unwrap(), &file, &maps).unwrap();
        assert_eq!(host, file);
        assert_eq!(root, qb_dir);

        // 2) Chained maps A -> B and B -> C: adapter mapped A/x.mkv -> B/x.mkv.
        let chained = vec![
            PathMap::new("/A", chained_b.clone()),
            PathMap::new(chained_b.to_str().unwrap(), chained_c.clone()),
        ];
        let b_file = chained_b.join("x.mkv");
        let (host, root) = resolve_task_file("/A", &b_file, &chained).unwrap();
        assert_eq!(host, b_file);
        assert_eq!(root, chained_b);

        // 3) Nested targets select the deepest matching target root.
        let nested_root = qb_dir.join("nested");
        std::fs::create_dir_all(&nested_root).unwrap();
        let nested_maps = vec![
            PathMap::new("/c1", qb_dir.clone()),
            PathMap::new("/c2", nested_root.clone()),
        ];
        let nested_file = nested_root.join("ep.mkv");
        let (host, root) = resolve_task_file("/c2", &nested_file, &nested_maps).unwrap();
        assert_eq!(host, nested_file);
        assert_eq!(root, nested_root);

        // 4) Relative entry joins save_path and maps once.
        let (host, root) =
            resolve_task_file(d_dir.to_str().unwrap(), Path::new("rel.mkv"), &maps).unwrap();
        assert_eq!(host, qb_dir.join("rel.mkv"));
        assert_eq!(root, qb_dir);

        // 5) Same-host deployment without maps keeps path and uses save_path as root.
        let (host, root) = resolve_task_file(qb_dir.to_str().unwrap(), &file, &[]).unwrap();
        assert_eq!(host, file);
        assert_eq!(root, qb_dir);

        // 6) Unmapped container path is rejected when maps are configured.
        let err = resolve_task_file("/other", Path::new("/other/x.mkv"), &maps).unwrap_err();
        assert_eq!(err, "unmapped-container-path");
        let rel_err = resolve_task_file("/other", Path::new("x.mkv"), &maps).unwrap_err();
        assert_eq!(rel_err, "unmapped-container-path");
    }
}
