//! Bind physical cleanup evidence to an explicit raw Downloader -> host map.
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use downloader::{PathMap, TaskFileSet};

use super::{
    EXPLICIT_PATH_BINDING_VERSION, HostFileEvidence, ObservedHostFile, ObservedStorageRoot,
    UnverifiableHostFile, classify_file_kind, extract_disk_identity, validate_path_inside_roots,
};
use crate::download_service::task_file_paths::{map_save_path_once, resolve_task_file_path_lossy};

fn safe_absolute(path: &Path) -> bool {
    path.is_absolute() && !path.components().any(|part| part == Component::ParentDir)
}

fn explicit_path_map<'a>(raw: &Path, maps: &'a [PathMap]) -> Option<(PathBuf, &'a PathMap)> {
    if !safe_absolute(raw) {
        return None;
    }
    let (host, map) = maps
        .iter()
        .find_map(|map| map.remap(raw).map(|host| (host, map)))?;
    (safe_absolute(Path::new(&map.from)) && safe_absolute(&map.to) && safe_absolute(&host))
        .then_some((host, map))
}

fn explicitly_mapped_task_file(
    save_path: &str,
    file: &Path,
    maps: &[PathMap],
) -> Result<(PathBuf, PathBuf), &'static str> {
    let save_dir = Path::new(save_path);
    // The adapter exposes file names relative to this remote data directory,
    // optionally already mapped to absolute host paths. Require the directory
    // itself to be covered; the host spelling of an unmapped directory is no
    // evidence, even if it happens to lie inside a mapping destination.
    explicit_path_map(save_dir, maps).ok_or("unmapped-container-path")?;
    if file.is_relative() {
        return explicit_path_map(&save_dir.join(file), maps)
            .map(|(host, map)| (host, map.to.clone()))
            .ok_or("unmapped-container-path");
    }
    if !safe_absolute(file) {
        return Err("unmapped-container-path");
    }
    // Invert, then verify the adapter's first match without ever remapping
    // the already-host-absolute path (important for nested and chained maps).
    for candidate in maps {
        let Ok(suffix) = file.strip_prefix(&candidate.to) else {
            continue;
        };
        let raw = Path::new(&candidate.from).join(suffix);
        if raw.starts_with(save_dir)
            && let Some((host, actual)) = explicit_path_map(&raw, maps)
            && host == file
        {
            return Ok((host, actual.to.clone()));
        }
    }
    Err("unmapped-container-path")
}

fn observe_storage_root(candidate_root: &Path) -> Result<ObservedStorageRoot, &'static str> {
    if !candidate_root.is_absolute() {
        return Err("storage-root-not-absolute");
    }
    let canon = std::fs::canonicalize(candidate_root).map_err(|_| "storage-root-missing")?;
    if canon.parent().is_none() {
        return Err("filesystem-root-refused");
    }
    let meta = std::fs::symlink_metadata(&canon).map_err(|_| "storage-root-stat-failed")?;
    if !meta.is_dir() {
        return Err("storage-root-not-dir");
    }
    let (device, inode, _) = extract_disk_identity(&meta);
    Ok(ObservedStorageRoot {
        canonical_path: canon.to_string_lossy().into_owned(),
        device,
        inode,
    })
}

/// A missing path proves nothing if the original volume is no longer mounted.
/// Re-open the recorded canonical path, not a replacement mapping or save path.
pub(crate) fn verify_storage_roots(roots: &[ObservedStorageRoot]) -> Result<(), &'static str> {
    if roots.is_empty() {
        return Err("storage-root-missing");
    }
    for root in roots {
        if root.device.is_none()
            || root.inode.is_none()
            || &observe_storage_root(Path::new(&root.canonical_path))? != root
        {
            return Err("storage-root-changed");
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub(crate) struct DeleteFileManifest {
    pub(crate) save_path: String,
    pub(crate) allowed_roots: Vec<String>,
    pub(crate) paths: Vec<String>,
    pub(crate) evidence: HostFileEvidence,
}

pub(crate) fn build_delete_manifest(files: &TaskFileSet, maps: &[PathMap]) -> DeleteFileManifest {
    let paths: Vec<String> = files
        .files
        .iter()
        .map(|entry| resolve_task_file_path_lossy(&files.save_path, &entry.path, maps))
        .collect();
    let save_path = map_save_path_once(&files.save_path, maps);
    let evidence = observe_host_file_evidence(files, maps);
    let allowed_roots = maps
        .iter()
        .map(|m| m.to.to_string_lossy().into_owned())
        .collect();
    DeleteFileManifest {
        save_path,
        allowed_roots,
        paths,
        evidence,
    }
}

fn observe_host_file_evidence(fset: &TaskFileSet, path_maps: &[PathMap]) -> HostFileEvidence {
    let total_files = fset.files.len();
    let mut roots_by_path: HashMap<String, ObservedStorageRoot> = HashMap::new();
    let mut roots: Vec<ObservedStorageRoot> = Vec::new();
    let mut files: Vec<ObservedHostFile> = Vec::with_capacity(total_files);
    let mut unverifiable: Vec<UnverifiableHostFile> = Vec::new();

    for entry in &fset.files {
        let raw_file = &entry.path;
        let raw_path = raw_file.to_string_lossy().into_owned();
        let fallback_host = resolve_task_file_path_lossy(&fset.save_path, raw_file, path_maps);
        let (host_path, candidate_root) =
            match explicitly_mapped_task_file(&fset.save_path, raw_file, path_maps) {
                Ok(pair) => pair,
                Err(reason) => {
                    unverifiable.push(UnverifiableHostFile {
                        raw_path,
                        host_path: fallback_host,
                        reason: reason.into(),
                    });
                    continue;
                }
            };
        let host_path_str = host_path.to_string_lossy().into_owned();
        let root_obs = match observe_storage_root(&candidate_root) {
            Ok(obs) => obs,
            Err(reason) => {
                unverifiable.push(UnverifiableHostFile {
                    raw_path,
                    host_path: host_path_str,
                    reason: reason.into(),
                });
                continue;
            }
        };
        let canon_root_buf = PathBuf::from(&root_obs.canonical_path);
        let (safe_target, _) = match validate_path_inside_roots(&host_path, &[canon_root_buf]) {
            Ok(pair) => pair,
            Err(reason) => {
                unverifiable.push(UnverifiableHostFile {
                    raw_path,
                    host_path: host_path_str,
                    reason: reason.into(),
                });
                continue;
            }
        };
        let meta = match std::fs::symlink_metadata(&safe_target) {
            Ok(m) => m,
            Err(_) => {
                unverifiable.push(UnverifiableHostFile {
                    raw_path,
                    host_path: host_path_str,
                    reason: "file-not-observable-pre-delete".into(),
                });
                continue;
            }
        };
        let kind = match classify_file_kind(&meta) {
            Ok(k) => k.to_string(),
            Err(reason) => {
                unverifiable.push(UnverifiableHostFile {
                    raw_path,
                    host_path: host_path_str,
                    reason: reason.into(),
                });
                continue;
            }
        };
        let disk_len = meta.len();
        let size_valid = if entry.length == 0 {
            disk_len == 0
        } else if entry.complete {
            disk_len == entry.length
        } else {
            disk_len <= entry.length
        };
        if !size_valid {
            unverifiable.push(UnverifiableHostFile {
                raw_path,
                host_path: host_path_str,
                reason: "declared-length-mismatch".into(),
            });
            continue;
        }
        let (device, inode, mtime_ns) = extract_disk_identity(&meta);
        if !roots_by_path.contains_key(&root_obs.canonical_path) {
            roots_by_path.insert(root_obs.canonical_path.clone(), root_obs.clone());
            roots.push(root_obs.clone());
        }
        files.push(ObservedHostFile {
            path: host_path_str,
            canonical_path: safe_target.to_string_lossy().into_owned(),
            root_canonical_path: root_obs.canonical_path,
            kind,
            size_bytes: disk_len,
            device,
            inode,
            mtime_ns,
        });
    }

    let manifest_complete = total_files > 0
        && unverifiable.is_empty()
        && files.len() == total_files
        && !roots.is_empty();
    HostFileEvidence {
        host_path_binding_version: EXPLICIT_PATH_BINDING_VERSION,
        total_files,
        manifest_complete,
        roots,
        files,
        unverifiable,
    }
}
