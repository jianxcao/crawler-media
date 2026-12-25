//! Boost task-fact staging and finalization for HTTP/subscription torrent removals.
//!
//! Ensures removing a torrent without verified host-file deletion keeps boost disk
//! quota billed as `RetainedOnly` with a usable host-file manifest, and never wipes
//! pre-existing `RetainedOnly` or `CleanupPlanned` rows on duplicate deletes.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use domain::DownloaderId;
use downloader::PathMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use store::download_operations::{
    BoostTaskFactRecord, BoostTaskState, DeleteIntentOrigin, DownloadOwnershipRecord,
    DownloadOwnershipState,
};
use store::plugins::PluginError;
use store::{Store, StoreError};

use super::delete_manifest::{build_blocked_delete_intent_json, build_staged_delete_intent_json};
use super::plugin_command_cleanup::validate_path_inside_roots;
use super::plugin_command_cleanup_identity::{classify_file_kind, extract_disk_identity};
use super::plugin_command_verify::{check_cleanup_ownership, verify_remote_boost_target};
use crate::management::ApiState;
use crate::plugins::ExternalEffectStep;

mod storage;

pub(crate) use storage::{DeleteFileManifest, build_delete_manifest, verify_storage_roots};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ObservedStorageRoot {
    pub(crate) canonical_path: String,
    pub(crate) device: Option<u64>,
    pub(crate) inode: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ObservedHostFile {
    pub(crate) path: String,
    pub(crate) canonical_path: String,
    pub(crate) root_canonical_path: String,
    pub(crate) kind: String,
    pub(crate) size_bytes: u64,
    pub(crate) device: Option<u64>,
    pub(crate) inode: Option<u64>,
    pub(crate) mtime_ns: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct UnverifiableHostFile {
    pub(crate) raw_path: String,
    pub(crate) host_path: String,
    pub(crate) reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct HostFileEvidence {
    /// Older observations did not prove that the Downloader and host paths
    /// referred to the same storage. Missing and other versions fail closed.
    #[serde(default)]
    host_path_binding_version: u8,
    pub(crate) total_files: usize,
    pub(crate) manifest_complete: bool,
    #[serde(default)]
    pub(crate) roots: Vec<ObservedStorageRoot>,
    #[serde(default)]
    pub(crate) files: Vec<ObservedHostFile>,
    #[serde(default)]
    pub(crate) unverifiable: Vec<UnverifiableHostFile>,
}

const EXPLICIT_PATH_BINDING_VERSION: u8 = 1;

impl HostFileEvidence {
    pub(crate) fn has_verified_host_binding(&self) -> bool {
        self.host_path_binding_version == EXPLICIT_PATH_BINDING_VERSION
            && self.manifest_complete
            && self.total_files > 0
            && self.files.len() == self.total_files
            && self.unverifiable.is_empty()
            && !self.roots.is_empty()
            && self.files.iter().all(|file| {
                file.device.is_some()
                    && file.inode.is_some()
                    && self
                        .roots
                        .iter()
                        .any(|root| root.canonical_path == file.root_canonical_path)
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostAbsenceProof {
    ProvenAbsent,
    OriginalStillPresent,
    RetryableObservation,
    UnverifiableOrReplaced,
}

fn is_active_live_boost_state(state: BoostTaskState) -> bool {
    matches!(
        state,
        BoostTaskState::Downloading | BoostTaskState::Seeding | BoostTaskState::Paused
    )
}

fn effective_path_maps(
    state: &ApiState,
    dl_id: DownloaderId,
    dl_row: Option<&store::DownloaderRow>,
) -> Vec<PathMap> {
    let default_id = state
        .store
        .default_downloader()
        .ok()
        .flatten()
        .map(|row| row.id);
    if let Some(dyn_dl) = state
        .downloader
        .as_any()
        .and_then(|any| any.downcast_ref::<crate::dynamic_downloader::DynamicDownloader>())
    {
        let env = dyn_dl.env();
        let kind = dl_row.map(|r| r.kind.as_str()).unwrap_or("qbittorrent");
        if default_id == Some(dl_id) || dl_id.as_uuid().is_nil() {
            if env.qb_url.is_some() && !env.qb_path_maps.is_empty() {
                return env.qb_path_maps.clone();
            }
            if kind == "qbittorrent" && !env.qb_path_maps.is_empty() {
                return env.qb_path_maps.clone();
            }
            if kind == "transmission" && !env.tr_path_maps.is_empty() {
                return env.tr_path_maps.clone();
            }
        }
    }
    dl_row.map(|row| row.path_maps.clone()).unwrap_or_default()
}

pub(crate) fn verify_host_files_absent(evidence: &HostFileEvidence) -> HostAbsenceProof {
    if !evidence.has_verified_host_binding() {
        return HostAbsenceProof::UnverifiableOrReplaced;
    }
    if verify_storage_roots(&evidence.roots).is_err() {
        return HostAbsenceProof::RetryableObservation;
    }

    let mut any_original_still_present = false;
    let mut any_retryable = false;
    for entry in &evidence.files {
        let root_buf = PathBuf::from(&entry.root_canonical_path);
        let safe_target = match validate_path_inside_roots(
            Path::new(&entry.path),
            std::slice::from_ref(&root_buf),
        ) {
            Ok((safe_target, _)) => safe_target,
            Err("manual-cleanup-required") => {
                any_retryable = true;
                continue;
            }
            Err(_) => return HostAbsenceProof::UnverifiableOrReplaced,
        };
        if safe_target.to_string_lossy().as_ref() != entry.canonical_path {
            return HostAbsenceProof::UnverifiableOrReplaced;
        }
        match std::fs::symlink_metadata(&safe_target) {
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Ok(meta) => {
                let Ok(kind) = classify_file_kind(&meta) else {
                    return HostAbsenceProof::UnverifiableOrReplaced;
                };
                let (dev, ino, mtime_ns) = extract_disk_identity(&meta);
                if kind != entry.kind
                    || meta.len() != entry.size_bytes
                    || dev != entry.device
                    || ino != entry.inode
                    || mtime_ns != entry.mtime_ns
                {
                    return HostAbsenceProof::UnverifiableOrReplaced;
                }
                any_original_still_present = true;
            }
            Err(_) => any_retryable = true,
        }
    }

    if any_retryable || verify_storage_roots(&evidence.roots).is_err() {
        HostAbsenceProof::RetryableObservation
    } else if any_original_still_present {
        HostAbsenceProof::OriginalStillPresent
    } else {
        HostAbsenceProof::ProvenAbsent
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct DeleteTaskIntent {
    pub(crate) status: String,
    #[serde(default)]
    pub(crate) delete_files: bool,
    #[serde(default)]
    pub(crate) clear_hold_protection: bool,
    pub(crate) expected_retained_bytes: i64,
    pub(crate) ownership_tag: String,
    pub(crate) info_hash: String,
    #[serde(default)]
    pub(crate) endpoint_fingerprint: Option<String>,
    #[serde(default)]
    pub(crate) session_id: Option<String>,
    #[serde(default)]
    pub(crate) task_instance_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) host_evidence: Option<HostFileEvidence>,
}

pub(crate) fn parse_delete_intent(tf: &BoostTaskFactRecord) -> Option<(Value, DeleteTaskIntent)> {
    let meta: Value = serde_json::from_str(tf.cleanup_plan_json.as_deref()?).ok()?;
    let intent_val = meta.get("delete_intent")?.clone();
    let intent: DeleteTaskIntent = serde_json::from_value(intent_val).ok()?;
    Some((meta, intent))
}

pub(crate) fn build_intent_json_with_status(
    mut meta: Value,
    mut intent: DeleteTaskIntent,
    status: &str,
) -> String {
    intent.status = status.into();
    if let Some(obj) = meta.as_object_mut() {
        obj.insert("delete_intent".into(), json!(intent));
    }
    meta.to_string()
}

/// Shared settlement for HTTP task deletion and background `boost.run` recovery.
///
/// - `effective_delete_files == false`: settles into `RetainedOnly` (`completed`).
/// - `effective_delete_files == true`:
///   - `ProvenAbsent` -> settles into `Cleaned` via revision CAS.
///   - `OriginalStillPresent` -> transitions active row into `RetainedOnly` with
///     `status = "awaiting_file_removal"` (keeping quota billed) so subsequent syncs
///     re-verify; leaves an already-awaiting `RetainedOnly` row unchanged.
///   - `UnverifiableOrReplaced` -> closes intent as `"completed"` in `RetainedOnly`
///     (preserving quota and never touching a replacement file).
pub(crate) fn settle_deleted_boost_fact_from_intent(
    store: &Store,
    tf: &BoostTaskFactRecord,
    meta: Value,
    intent: DeleteTaskIntent,
    effective_delete_files: bool,
    now_utc: i64,
) -> Result<BoostTaskFactRecord, StoreError> {
    let retained_bytes = intent.expected_retained_bytes.max(0);
    let clear_hold_protection = intent.clear_hold_protection;
    if !effective_delete_files {
        let finalized_json = build_intent_json_with_status(meta, intent, "completed");
        return store.finalize_boost_task_retained_from_intent(
            &tf.task_fact_id,
            Some(tf.revision),
            retained_bytes,
            &finalized_json,
            clear_hold_protection,
            now_utc,
        );
    }
    let proof = intent
        .host_evidence
        .as_ref()
        .map(verify_host_files_absent)
        .unwrap_or(HostAbsenceProof::UnverifiableOrReplaced);
    match proof {
        HostAbsenceProof::ProvenAbsent => {
            let finalized_json = build_intent_json_with_status(meta, intent, "completed");
            store.finalize_boost_task_cleaned_from_intent(
                &tf.task_fact_id,
                Some(tf.revision),
                &finalized_json,
                now_utc,
            )
        }
        HostAbsenceProof::OriginalStillPresent | HostAbsenceProof::RetryableObservation => {
            if tf.state == BoostTaskState::RetainedOnly && intent.status == "awaiting_file_removal"
            {
                return Ok(tf.clone());
            }
            let awaiting_json =
                build_intent_json_with_status(meta, intent, "awaiting_file_removal");
            store.finalize_boost_task_retained_from_intent(
                &tf.task_fact_id,
                Some(tf.revision),
                retained_bytes,
                &awaiting_json,
                clear_hold_protection,
                now_utc,
            )
        }
        HostAbsenceProof::UnverifiableOrReplaced => {
            let mut blocked_intent = intent;
            blocked_intent.status = "completed".into();
            blocked_intent.delete_files = false;
            blocked_intent.host_evidence = None;
            let blocked_json = json!({
                "save_path": "",
                "allowed_roots": [],
                "paths": [],
                "cleanup_blocked_reason": "unverifiable-or-replaced",
                "delete_intent": blocked_intent,
            })
            .to_string();
            store.finalize_boost_task_retained_from_intent(
                &tf.task_fact_id,
                Some(tf.revision),
                retained_bytes,
                &blocked_json,
                clear_hold_protection,
                now_utc,
            )
        }
    }
}

fn ownership_matches_boost_fact(
    own: &DownloadOwnershipRecord,
    tf: &BoostTaskFactRecord,
    dl_id: DownloaderId,
    norm_hash: &str,
) -> bool {
    tf.downloader_id == dl_id
        && own.downloader_id == dl_id
        && own.plugin_id.as_deref() == Some(tf.plugin_id.as_str())
        && own.ownership_state == DownloadOwnershipState::Owned
        && own
            .info_hash
            .as_deref()
            .is_some_and(|h| h.trim().eq_ignore_ascii_case(norm_hash))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StagedBoostFactRef {
    pub(crate) task_fact_id: String,
    pub(crate) revision: i64,
    pub(crate) staged_live_delete_files: Option<bool>,
}

fn build_stage_delete_intent_meta(
    tf: &BoostTaskFactRecord,
    own: &DownloadOwnershipRecord,
    verified: &super::plugin_command_verify::VerifiedRemoteTarget,
    fset: &downloader::TaskFileSet,
    supports_labels: bool,
    path_maps: &[PathMap],
    client_endpoint: Option<&str>,
    delete_files: bool,
) -> (String, bool) {
    match check_cleanup_ownership(fset, &tf.ownership_tag, supports_labels) {
        Ok(()) => {
            let manifest = build_delete_manifest(fset, path_maps);
            (
                build_staged_delete_intent_json(
                    tf,
                    own,
                    verified,
                    client_endpoint,
                    delete_files,
                    false,
                    manifest,
                ),
                delete_files,
            )
        }
        Err(reason) => {
            let base_intent = parse_delete_intent(tf)
                .filter(|(_, i)| i.status == "pending")
                .map(|(_, i)| i)
                .unwrap_or_else(|| DeleteTaskIntent {
                    status: "pending".into(),
                    delete_files: false,
                    clear_hold_protection: false,
                    expected_retained_bytes: tf.occupied_bytes.max(0),
                    ownership_tag: tf.ownership_tag.clone(),
                    info_hash: tf.info_hash.clone(),
                    endpoint_fingerprint: own
                        .endpoint_fingerprint
                        .clone()
                        .or_else(|| client_endpoint.map(str::to_string)),
                    session_id: own
                        .session_id
                        .clone()
                        .or_else(|| verified.session_id().map(str::to_string)),
                    task_instance_id: own
                        .task_instance_id
                        .clone()
                        .or_else(|| verified.task_instance_id().map(str::to_string)),
                    host_evidence: None,
                });
            (
                build_blocked_delete_intent_json(base_intent, reason, false),
                false,
            )
        }
    }
}

enum StageAttemptOutcome {
    Done(Option<StagedBoostFactRef>),
    Retry(Box<BoostTaskFactRecord>),
}

fn persist_stage_delete_intent_attempt(
    state: &ApiState,
    tf: &BoostTaskFactRecord,
    meta_str: &str,
    effective_staged_delete_files: bool,
    now_utc: i64,
    allow_retry: bool,
) -> Result<StageAttemptOutcome, downloader::DownloaderError> {
    let staged = crate::http::store_wait::with_foreground_store(state, |store| {
        store.stage_boost_task_delete_intent(
            &tf.task_fact_id,
            tf.revision,
            meta_str,
            DeleteIntentOrigin::Http,
            now_utc,
        )
    });
    match staged {
        Ok(Ok(updated)) => Ok(StageAttemptOutcome::Done(Some(StagedBoostFactRef {
            task_fact_id: updated.task_fact_id,
            revision: updated.revision,
            staged_live_delete_files: Some(effective_staged_delete_files),
        }))),
        Ok(Err(StoreError::Plugin(PluginError::Conflict | PluginError::NotFound))) => {
            let latest = state
                .store
                .get_boost_task_fact(&tf.task_fact_id)
                .map_err(|e| downloader::DownloaderError::Message(e.to_string()))?;
            if let Some(latest) = latest
                && is_active_live_boost_state(latest.state)
            {
                if allow_retry {
                    return Ok(StageAttemptOutcome::Retry(Box::new(latest)));
                }
                return Err(downloader::DownloaderError::Message(
                    "boost task revision changed while staging delete manifest".into(),
                ));
            }
            Ok(StageAttemptOutcome::Done(None))
        }
        Ok(Err(err)) => Err(downloader::DownloaderError::Message(err.to_string())),
        Err(resp) => Err(downloader::DownloaderError::Message(format!(
            "boost delete manifest staging rejected ({})",
            resp.status()
        ))),
    }
}

#[allow(clippy::too_many_arguments)]
fn stage_one_active_boost_fact(
    state: &ApiState,
    client: &dyn downloader::Downloader,
    dl_id: DownloaderId,
    norm_hash: &str,
    delete_files: bool,
    now_utc: i64,
    path_maps: &[PathMap],
    client_endpoint: Option<&str>,
    mut tf: BoostTaskFactRecord,
) -> Result<Option<StagedBoostFactRef>, downloader::DownloaderError> {
    let Some(own) = state
        .store
        .get_download_ownership(dl_id, &tf.ownership_tag)
        .map_err(|e| downloader::DownloaderError::Message(e.to_string()))?
        .filter(|o| ownership_matches_boost_fact(o, &tf, dl_id, norm_hash))
    else {
        return Ok(Some(StagedBoostFactRef {
            task_fact_id: tf.task_fact_id,
            revision: tf.revision,
            staged_live_delete_files: None,
        }));
    };
    let verified = match verify_remote_boost_target(client, &tf, &own) {
        Ok(target) => target,
        Err(
            ExternalEffectStep::Failed { phase }
            | ExternalEffectStep::Deferred { phase, .. }
            | ExternalEffectStep::Unknown { phase },
        ) => {
            return Err(downloader::DownloaderError::Message(phase));
        }
        Err(ExternalEffectStep::Rejected { .. }) | Err(ExternalEffectStep::Succeeded { .. }) => {
            return Ok(Some(StagedBoostFactRef {
                task_fact_id: tf.task_fact_id,
                revision: tf.revision,
                staged_live_delete_files: None,
            }));
        }
    };
    let Some(fset) = verified.task_files(client, &tf.info_hash)? else {
        return Ok(Some(StagedBoostFactRef {
            task_fact_id: tf.task_fact_id,
            revision: tf.revision,
            staged_live_delete_files: None,
        }));
    };
    for attempt in 0..2 {
        let (meta_str, effective_staged_delete_files) = build_stage_delete_intent_meta(
            &tf,
            &own,
            &verified,
            &fset,
            client.supports_labels(),
            path_maps,
            client_endpoint,
            delete_files,
        );
        match persist_stage_delete_intent_attempt(
            state,
            &tf,
            &meta_str,
            effective_staged_delete_files,
            now_utc,
            attempt == 0,
        )? {
            StageAttemptOutcome::Done(result) => return Ok(result),
            StageAttemptOutcome::Retry(latest) => tf = *latest,
        }
    }
    Err(downloader::DownloaderError::Message(
        "boost task revision changed while staging delete manifest".into(),
    ))
}

/// Before removing a torrent from a downloader, stage durable `delete_intent` +
/// host-mapped file manifests, deletion mode, and verified host file/root evidence on
/// any matching active boost task facts whose ownership is verified against the live
/// remote task. Never authorizes cleanup of a foreign re-added same-hash task.
///
/// Returns the exact `(task_fact_id, revision)` snapshot to settle after remote removal
/// succeeds, so late receipts never settle boost facts created or modified concurrently.
/// Network RPCs and host filesystem stats always run outside any SQLite writer lock.
pub(crate) fn stage_boost_tasks_before_delete(
    state: &ApiState,
    client: &dyn downloader::Downloader,
    dl_id: DownloaderId,
    hash: &str,
    delete_files: bool,
    now_utc: i64,
    ownership_tags: Option<&std::collections::HashSet<&str>>,
) -> Result<Vec<StagedBoostFactRef>, downloader::DownloaderError> {
    let norm_hash = hash.trim().to_ascii_lowercase();
    if norm_hash.is_empty() {
        return Ok(Vec::new());
    }
    let settleable = state
        .store
        .list_settleable_boost_task_facts_for_hash(dl_id, &norm_hash)
        .map_err(|e| downloader::DownloaderError::Message(e.to_string()))?;
    let mut snapshot_refs: Vec<StagedBoostFactRef> = Vec::new();
    let mut active_facts: Vec<BoostTaskFactRecord> = Vec::new();
    for tf in settleable {
        if ownership_tags.is_some_and(|tags| !tags.contains(tf.ownership_tag.as_str())) {
            continue;
        }
        if tf.state == BoostTaskState::RetainedOnly {
            if delete_files
                && parse_delete_intent(&tf).is_some_and(|(_, intent)| {
                    intent.delete_files && intent.status == "awaiting_file_removal"
                })
            {
                snapshot_refs.push(StagedBoostFactRef {
                    task_fact_id: tf.task_fact_id,
                    revision: tf.revision,
                    staged_live_delete_files: None,
                });
            }
        } else if is_active_live_boost_state(tf.state) {
            active_facts.push(tf);
        }
    }
    if active_facts.is_empty() {
        return Ok(snapshot_refs);
    }
    let dl_row = state
        .store
        .get_downloader(dl_id)
        .map_err(|e| downloader::DownloaderError::Message(e.to_string()))?;
    let path_maps = client
        .path_maps()
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| effective_path_maps(state, dl_id, dl_row.as_ref()));
    let client_endpoint = client.endpoint();
    for tf in active_facts {
        if let Some(fref) = stage_one_active_boost_fact(
            state,
            client,
            dl_id,
            &norm_hash,
            delete_files,
            now_utc,
            &path_maps,
            client_endpoint.as_deref(),
            tf,
        )? {
            snapshot_refs.push(fref);
        }
    }
    Ok(snapshot_refs)
}

/// Finalize ONLY the boost task facts captured in the pre-delete snapshot at their
/// exact pre-delete revision. Never re-scans by hash so concurrent re-submissions
/// or revision bumps remain untouched.
pub(crate) fn finalize_boost_task_facts_from_snapshot(
    store: &Store,
    facts: &[StagedBoostFactRef],
    delete_files: bool,
    now_utc: i64,
) -> Result<(), String> {
    for fref in facts {
        let Some(tf) = store
            .get_boost_task_fact(&fref.task_fact_id)
            .map_err(|error| error.to_string())?
        else {
            continue;
        };
        if tf.revision != fref.revision {
            continue;
        }
        if tf.state == BoostTaskState::RetainedOnly {
            if delete_files
                && let Some((meta, intent)) = parse_delete_intent(&tf)
                && intent.delete_files
                && intent.status == "awaiting_file_removal"
            {
                match settle_deleted_boost_fact_from_intent(store, &tf, meta, intent, true, now_utc)
                {
                    Ok(_)
                    | Err(StoreError::Plugin(PluginError::Conflict | PluginError::NotFound)) => {}
                    Err(error) => return Err(error.to_string()),
                }
            }
            continue;
        }
        if !is_active_live_boost_state(tf.state) {
            continue;
        }
        let res = if let Some((meta, intent)) = parse_delete_intent(&tf)
            && intent.status == "pending"
        {
            let eff_delete_files = fref.staged_live_delete_files.unwrap_or(intent.delete_files);
            settle_deleted_boost_fact_from_intent(
                store,
                &tf,
                meta,
                intent,
                eff_delete_files,
                now_utc,
            )
        } else {
            store.mark_boost_task_retained_with_paths(
                &tf.task_fact_id,
                tf.revision,
                tf.occupied_bytes.max(0),
                tf.cleanup_plan_json.as_deref(),
                now_utc,
            )
        };
        match res {
            Ok(_) | Err(StoreError::Plugin(PluginError::Conflict | PluginError::NotFound)) => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(())
}
