use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use store::download_operations::{BoostTaskFactRecord, BoostTaskState};

use super::plugin_command_cleanup::validate_path_inside_roots;
use super::task_delete_boost::{
    HostFileEvidence, ObservedHostFile, parse_delete_intent, verify_storage_roots,
};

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

fn capture_planned_file_identities(
    evidence: &HostFileEvidence,
) -> Result<Vec<PlannedFileIdentity>, &'static str> {
    let mut identities = Vec::with_capacity(evidence.files.len());
    for original in &evidence.files {
        let raw_path = &original.path;
        let (safe_target, _) = validate_path_inside_roots(
            Path::new(raw_path),
            &[PathBuf::from(&original.root_canonical_path)],
        )?;
        if safe_target != Path::new(&original.canonical_path) {
            return Err("file-identity-mismatch");
        }
        let canonical_path = original.canonical_path.clone();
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
) -> Result<HashSet<String>, &'static str> {
    // Invalid progress must never silently become an empty completed set:
    // an already removed name cannot be reclaimed by a later retry.
    let mut paths = match meta.get("prior_deleted_paths") {
        None => HashSet::new(),
        Some(value) => serde_json::from_value::<HashSet<String>>(value.clone())
            .map_err(|_| "manual-cleanup-required")?,
    };
    if let Some(raw) = progress_json {
        #[derive(Deserialize)]
        struct Progress {
            deleted_paths: Vec<String>,
        }
        let progress =
            serde_json::from_str::<Progress>(raw).map_err(|_| "manual-cleanup-required")?;
        paths.extend(progress.deleted_paths);
    }
    Ok(paths)
}

fn identity_matches_observed(id: &PlannedFileIdentity, obs: &ObservedHostFile) -> bool {
    id.kind.as_deref() == Some(obs.kind.as_str())
        && id.size_bytes == obs.size_bytes
        && id.device == obs.device
        && id.inode == obs.inode
        && id.mtime_ns == obs.mtime_ns
}

pub(super) struct VerifiedCleanup {
    pub(super) meta: Value,
    pub(super) evidence: HostFileEvidence,
    pub(super) root_boundaries: HashSet<PathBuf>,
    pub(super) files: Vec<PlannedFileIdentity>,
    pub(super) prior_deleted: HashSet<String>,
}

/// Match the frozen client used at detach time. The effective default may use
/// ENV instead of the DB row. Choose one mapping, never their union; do not
/// contact the endpoint to resolve the configured host boundaries.
fn cleanup_maps(
    state: &crate::management::ApiState,
    row: Option<&store::DownloaderRow>,
) -> Result<Option<Vec<downloader::PathMap>>, &'static str> {
    use crate::runtime_downloader::{ChosenDownloader, choose_downloader_from_default_row};
    let Some(row) = row else { return Ok(None) };
    if row.enabled && row.is_default {
        if let Some(dynamic) = state
            .downloader
            .as_any()
            .and_then(|any| any.downcast_ref::<crate::dynamic_downloader::DynamicDownloader>())
        {
            let chosen = choose_downloader_from_default_row(Some(row.clone()), dynamic.env())
                .map_err(|_| "storage-root-changed")?;
            return match chosen {
                ChosenDownloader::Qbittorrent(config) => Ok(Some(config.path_maps)),
                ChosenDownloader::Transmission(config) => Ok(Some(config.path_maps)),
                _ => Err("storage-root-changed"),
            };
        }
        if let Some(maps) = state.downloader.path_maps() {
            return Ok(Some(maps.to_vec()));
        }
    }
    Ok((!row.path_maps.is_empty()).then(|| row.path_maps.clone()))
}

/// No new authorization is created here: every target, even an absent one,
/// must be bound to a complete, original pre-removal observation. Both
/// prepare and execute use this check, including for an already-issued plan.
pub(super) fn verified_cleanup(
    state: &crate::management::ApiState,
    tf: &BoostTaskFactRecord,
    paths: &[String],
    dl_row: Option<&store::DownloaderRow>,
) -> Result<VerifiedCleanup, &'static str> {
    let (meta, intent) = parse_delete_intent(tf).ok_or("manual-cleanup-required")?;
    if meta.get("cleanup_blocked_reason").is_some()
        || intent.delete_files
        || intent.status != "completed"
        || intent.ownership_tag != tf.ownership_tag
        || !intent.info_hash.eq_ignore_ascii_case(&tf.info_hash)
    {
        return Err("manual-cleanup-required");
    }
    let evidence = intent.host_evidence.ok_or("manual-cleanup-required")?;
    if !evidence.has_verified_host_binding()
        || evidence.total_files != paths.len()
        || evidence.files.iter().zip(paths).any(|(f, p)| &f.path != p)
    {
        return Err("file-identity-mismatch");
    }
    verify_storage_roots(&evidence.roots)?;
    // An updated mapping may restrict cleanup but never grant it. When
    // the Downloader is gone, the frozen binding remains authoritative.
    let maps = cleanup_maps(state, dl_row)?;
    let mut root_boundaries: HashSet<PathBuf> = maps
        .iter()
        .flatten()
        .filter(|m| m.to.is_absolute())
        .filter_map(|m| m.to.canonicalize().ok())
        .collect();
    if maps.is_some()
        && evidence
            .roots
            .iter()
            .any(|r| !root_boundaries.contains(Path::new(&r.canonical_path)))
    {
        return Err("storage-root-changed");
    }
    // DB-only roots are pruning barriers, not cleanup authorization.
    root_boundaries.extend(
        dl_row
            .into_iter()
            .flat_map(|row| &row.path_maps)
            .filter(|m| m.to.is_absolute())
            .filter_map(|m| m.to.canonicalize().ok()),
    );
    root_boundaries.extend(
        evidence
            .roots
            .iter()
            .map(|r| PathBuf::from(&r.canonical_path)),
    );
    let files = capture_planned_file_identities(&evidence)?;
    let prior_deleted = parse_prior_deleted_paths(&meta, tf.cleanup_progress_json.as_deref())?;
    let prior = parse_planned_file_identities(&meta);
    if prior.is_none()
        && (tf.state == BoostTaskState::CleanupPlanned || meta.get("file_identities").is_some())
    {
        return Err("manual-cleanup-required");
    }
    validate_prepare_identities(&evidence, &files, &prior_deleted, prior.as_deref())?;
    verify_storage_roots(&evidence.roots)?;
    Ok(VerifiedCleanup {
        meta,
        evidence,
        root_boundaries,
        files,
        prior_deleted,
    })
}

fn validate_prepare_identities(
    evidence: &HostFileEvidence,
    captured: &[PlannedFileIdentity],
    prior_deleted: &HashSet<String>,
    prior: Option<&[PlannedFileIdentity]>,
) -> Result<(), &'static str> {
    if prior.is_some_and(|ids| ids.len() != captured.len()) {
        return Err("file-identity-mismatch");
    }
    let mut seen = HashSet::new();
    for (idx, (id, original)) in captured.iter().zip(&evidence.files).enumerate() {
        if !seen.insert(id.canonical_path.as_str())
            || (id.present
                && (prior_deleted.contains(&id.canonical_path)
                    || !identity_matches_observed(id, original)))
        {
            return Err("file-identity-mismatch");
        }
        if let Some(previous) = prior {
            let prev = &previous[idx];
            if prev.path != id.path
                || prev.canonical_path != id.canonical_path
                || (id.present && prev != id)
            {
                return Err("file-identity-mismatch");
            }
        }
    }
    if !prior_deleted
        .iter()
        .all(|path| seen.contains(path.as_str()))
    {
        return Err("file-identity-mismatch");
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

#[derive(Debug, Clone, Deserialize)]
pub(super) struct CleanupProgressRecord {
    #[serde(default)]
    pub(super) operation_id: Option<String>,
    #[serde(default)]
    pub(super) attempt: Option<i64>,
    #[serde(default)]
    pub(super) plan_handle: Option<String>,
    #[serde(default)]
    pub(super) plan_revision: Option<i64>,
    #[serde(default)]
    pub(super) started: Option<bool>,
    #[serde(default)]
    pub(super) absence_verified: Option<bool>,
    pub(super) deleted_paths: Vec<String>,
}

pub(super) struct CleanupProgressMeta<'a> {
    pub(super) operation_id: &'a str,
    pub(super) attempt: i64,
    pub(super) plan_handle: &'a str,
    pub(super) plan_revision: i64,
    pub(super) started: bool,
    pub(super) absence_verified: bool,
    pub(super) reconfirm_required: bool,
}

pub(super) fn parse_cleanup_progress(raw: &str) -> Option<CleanupProgressRecord> {
    serde_json::from_str::<CleanupProgressRecord>(raw).ok()
}

pub(super) fn build_cleanup_progress_json(
    status: &str,
    meta: &CleanupProgressMeta<'_>,
    deleted_paths: &[String],
    total_targets: usize,
) -> String {
    json!({
        "status": status,
        "operation_id": meta.operation_id,
        "attempt": meta.attempt,
        "plan_handle": meta.plan_handle,
        "plan_revision": meta.plan_revision,
        "started": meta.started,
        "absence_verified": meta.absence_verified,
        "reconfirm_required": meta.reconfirm_required,
        "deleted_paths": deleted_paths,
        "deleted_count": deleted_paths.len(),
        "total_targets": total_targets,
    })
    .to_string()
}

pub(super) fn build_cleanup_plan_json(
    tf: &BoostTaskFactRecord,
    checked: &VerifiedCleanup,
    paths: &[String],
    reason: String,
) -> String {
    let mut sorted: Vec<_> = checked.prior_deleted.iter().collect();
    sorted.sort();
    let roots: Vec<_> = checked
        .evidence
        .roots
        .iter()
        .map(|r| r.canonical_path.as_str())
        .collect();
    // The original root identities and file-to-root bindings stay in the
    // delete intent, covered by the plan digest on every re-prepare.
    json!({
        "task_fact_id": tf.task_fact_id,
        "downloader_id": tf.downloader_id.to_string(),
        "info_hash": tf.info_hash,
        "save_path": checked.meta["save_path"],
        "allowed_roots": roots,
        "delete_intent":checked.meta["delete_intent"],
        "paths": paths,
        "file_identities": checked.files,
        "prior_deleted_paths":sorted,
        "retained_bytes": tf.retained_bytes,
        "reason": reason,
    })
    .to_string()
}
