use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::plugin_command_cleanup::validate_path_inside_roots;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct PlannedFileIdentity {
    pub(super) path: String,
    pub(super) canonical_path: String,
    pub(super) present: bool,
    pub(super) kind: Option<String>,
    pub(super) size_bytes: u64,
    pub(super) device: Option<u64>,
    pub(super) inode: Option<u64>,
    pub(super) mtime_ns: i64,
}

#[cfg(unix)]
pub(super) fn extract_disk_identity(meta: &std::fs::Metadata) -> (Option<u64>, Option<u64>, i64) {
    use std::os::unix::fs::MetadataExt;
    let mtime_ns = meta
        .mtime()
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.mtime_nsec());
    (Some(meta.dev()), Some(meta.ino()), mtime_ns)
}

#[cfg(not(unix))]
pub(super) fn extract_disk_identity(meta: &std::fs::Metadata) -> (Option<u64>, Option<u64>, i64) {
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_nanos()).ok())
        .unwrap_or(0);
    (None, None, mtime_ns)
}

pub(super) fn classify_file_kind(meta: &std::fs::Metadata) -> Result<&'static str, &'static str> {
    if meta.is_dir() {
        return Err("directory-entry-refused");
    }
    let ft = meta.file_type();
    if ft.is_symlink() {
        Ok("symlink")
    } else if ft.is_file() {
        Ok("regular_file")
    } else {
        Err("unsupported-file-kind")
    }
}

pub(super) fn capture_planned_file_identities(
    paths: &[String],
    roots: &[PathBuf],
) -> Result<Vec<PlannedFileIdentity>, &'static str> {
    let mut identities = Vec::with_capacity(paths.len());
    for raw_path in paths {
        let (safe_target, _) = validate_path_inside_roots(Path::new(raw_path), roots)?;
        let canonical_path = safe_target.to_string_lossy().into_owned();
        match std::fs::symlink_metadata(&safe_target) {
            Ok(meta) => {
                let kind = classify_file_kind(&meta)?;
                let (device, inode, mtime_ns) = extract_disk_identity(&meta);
                identities.push(PlannedFileIdentity {
                    path: raw_path.clone(),
                    canonical_path,
                    present: true,
                    kind: Some(kind.to_string()),
                    size_bytes: meta.len(),
                    device,
                    inode,
                    mtime_ns,
                });
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                identities.push(PlannedFileIdentity {
                    path: raw_path.clone(),
                    canonical_path,
                    present: false,
                    kind: None,
                    size_bytes: 0,
                    device: None,
                    inode: None,
                    mtime_ns: 0,
                });
            }
            Err(_) => return Err("host-fs-stat-failed"),
        }
    }
    Ok(identities)
}

pub(super) fn parse_planned_file_identities(meta: &Value) -> Option<Vec<PlannedFileIdentity>> {
    let arr = meta.get("file_identities")?;
    serde_json::from_value(arr.clone()).ok()
}

pub(super) fn parse_prior_deleted_paths(progress_json: Option<&str>) -> HashSet<String> {
    progress_json
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v.get("deleted_paths")?.as_array().cloned())
        .into_iter()
        .flatten()
        .filter_map(|item| item.as_str().map(str::to_string))
        .collect()
}

pub(super) fn verify_file_identity_before_delete(
    safe_target: &Path,
    meta: &std::fs::Metadata,
    expected: Option<&PlannedFileIdentity>,
    prior_deleted: &HashSet<String>,
) -> Result<(), &'static str> {
    let kind = classify_file_kind(meta)?;
    let canon = safe_target.to_string_lossy();
    if prior_deleted.contains(canon.as_ref()) {
        return Err("file-identity-mismatch");
    }
    let Some(expected) = expected else {
        return Ok(());
    };
    if !expected.present || expected.canonical_path != canon.as_ref() {
        return Err("file-identity-mismatch");
    }
    let (dev, ino, mtime_ns) = extract_disk_identity(meta);
    if expected.kind.as_deref() != Some(kind)
        || meta.len() != expected.size_bytes
        || dev != expected.device
        || ino != expected.inode
        || mtime_ns != expected.mtime_ns
    {
        return Err("file-identity-mismatch");
    }
    Ok(())
}

pub(super) fn build_cleanup_progress_json(
    status: &str,
    deleted_paths: &[String],
    total_targets: usize,
) -> String {
    json!({
        "status": status,
        "deleted_paths": deleted_paths,
        "deleted_count": deleted_paths.len(),
        "total_targets": total_targets,
    })
    .to_string()
}
