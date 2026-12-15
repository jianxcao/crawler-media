use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use store::download_operations::BoostTaskFactRecord;

use super::plugin_command_cleanup::validate_path_inside_roots;
use super::task_delete_boost::{HostFileEvidence, parse_delete_intent};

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

pub(super) fn parse_prior_deleted_paths(
    meta: &Value,
    progress_json: Option<&str>,
) -> HashSet<String> {
    let mut set = HashSet::new();
    if let Some(arr) = meta.get("prior_deleted_paths").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str() {
                set.insert(s.to_string());
            }
        }
    }
    if let Some(arr) = progress_json
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v.get("deleted_paths")?.as_array().cloned())
    {
        for item in arr {
            if let Some(s) = item.as_str() {
                set.insert(s.to_string());
            }
        }
    }
    set
}

fn identity_matches_observed(id: &PlannedFileIdentity, ev: &HostFileEvidence) -> bool {
    let Some(obs) = ev
        .files
        .iter()
        .find(|f| f.canonical_path == id.canonical_path)
    else {
        return false;
    };
    id.kind.as_deref() == Some(obs.kind.as_str())
        && id.size_bytes == obs.size_bytes
        && id.device == obs.device
        && id.inode == obs.inode
        && id.mtime_ns == obs.mtime_ns
}

/// Validate freshly captured prepare-time identities against any previously recorded
/// deletion progress, prior plan identities (expired `CleanupPlanned` re-prepare),
/// and original `delete_intent.host_evidence` from torrent removal.
pub(super) fn validate_prepare_identities(
    tf: &BoostTaskFactRecord,
    existing_meta: &Value,
    captured: &[PlannedFileIdentity],
    prior_deleted: &HashSet<String>,
    has_explicit_path_maps: bool,
) -> Result<(), &'static str> {
    if existing_meta.get("cleanup_blocked_reason").is_some() {
        return Err("manual-cleanup-required");
    }
    if let Some((_, intent)) = parse_delete_intent(tf) {
        if intent.delete_files {
            return Err("manual-cleanup-required");
        }
        if let Some(ev) = intent.host_evidence.as_ref() {
            let unmapped_local_only = !has_explicit_path_maps
                && ev.files.is_empty()
                && !ev.unverifiable.is_empty()
                && ev
                    .unverifiable
                    .iter()
                    .all(|u| u.reason == "unmapped-container-path");
            if !unmapped_local_only {
                for id in captured {
                    if id.present && !identity_matches_observed(id, ev) {
                        return Err("file-identity-mismatch");
                    }
                }
            }
        }
    }
    for id in captured {
        if prior_deleted.contains(&id.canonical_path) && id.present {
            return Err("file-identity-mismatch");
        }
    }
    if let Some(prior_ids) = parse_planned_file_identities(existing_meta) {
        for id in captured {
            let Some(prev) = prior_ids
                .iter()
                .find(|p| p.canonical_path == id.canonical_path)
            else {
                if id.present {
                    return Err("file-identity-mismatch");
                }
                continue;
            };
            if id.present
                && (!prev.present
                    || id.kind != prev.kind
                    || id.size_bytes != prev.size_bytes
                    || id.device != prev.device
                    || id.inode != prev.inode
                    || id.mtime_ns != prev.mtime_ns)
            {
                return Err("file-identity-mismatch");
            }
        }
    }
    Ok(())
}

pub(super) fn verify_file_identity_before_delete(
    safe_target: &Path,
    meta: &std::fs::Metadata,
    expected: &PlannedFileIdentity,
    prior_deleted: &HashSet<String>,
) -> Result<(), &'static str> {
    let kind = classify_file_kind(meta)?;
    let canon = safe_target.to_string_lossy();
    if prior_deleted.contains(canon.as_ref()) {
        return Err("file-identity-mismatch");
    }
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

pub(super) fn build_cleanup_plan_json(
    tf: &BoostTaskFactRecord,
    existing_meta: &Value,
    dl_row: Option<store::DownloaderRow>,
    paths: &[String],
    file_identities: &[PlannedFileIdentity],
    prior_deleted: &HashSet<String>,
    reason: String,
) -> String {
    let save_path = existing_meta
        .get("save_path")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let allowed_roots: Vec<String> = existing_meta
        .get("allowed_roots")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .filter(|v: &Vec<String>| !v.is_empty())
        .unwrap_or_else(|| {
            dl_row
                .map(|row| {
                    row.path_maps
                        .into_iter()
                        .map(|m| m.to.to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default()
        });
    let mut plan = json!({
        "task_fact_id": tf.task_fact_id,
        "downloader_id": tf.downloader_id.to_string(),
        "info_hash": tf.info_hash,
        "save_path": save_path,
        "allowed_roots": allowed_roots,
        "paths": paths,
        "file_identities": file_identities,
        "retained_bytes": tf.retained_bytes,
        "reason": reason,
    });
    if let Some(obj) = plan.as_object_mut() {
        if let Some(intent) = existing_meta.get("delete_intent") {
            obj.insert("delete_intent".into(), intent.clone());
        }
        if !prior_deleted.is_empty() {
            let mut sorted: Vec<&String> = prior_deleted.iter().collect();
            sorted.sort();
            obj.insert("prior_deleted_paths".into(), json!(sorted));
        }
    }
    plan.to_string()
}
