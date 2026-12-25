//! Shared delete-manifest reconciliation across HTTP task delete, subscription removal,
//! and plugin `downloader.delete-task` retries.
use serde_json::{Value, json};
use store::{BoostTaskFactRecord, DownloadOwnershipRecord};

use super::plugin_command_verify::VerifiedRemoteTarget;
use super::task_delete_boost::{DeleteFileManifest, DeleteTaskIntent, HostFileEvidence};

pub(crate) fn verified_matches_intent_instance(
    verified: &VerifiedRemoteTarget,
    intent: &DeleteTaskIntent,
) -> bool {
    let matches_recorded = |recorded: Option<&str>, live: Option<&str>| {
        recorded
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .is_none_or(|expected| live.map(str::trim) == Some(expected))
    };
    matches_recorded(intent.session_id.as_deref(), verified.session_id())
        && matches_recorded(
            intent.task_instance_id.as_deref(),
            verified.task_instance_id(),
        )
}

pub(crate) fn intent_matches_boost_target(
    intent: &DeleteTaskIntent,
    tf: &BoostTaskFactRecord,
    own: &DownloadOwnershipRecord,
    verified: &VerifiedRemoteTarget,
    client_endpoint: Option<&str>,
) -> bool {
    if intent.ownership_tag != tf.ownership_tag
        || !intent.info_hash.eq_ignore_ascii_case(&tf.info_hash)
    {
        return false;
    }
    let exp_ep = intent
        .endpoint_fingerprint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let live_ep = client_endpoint
        .or(own.endpoint_fingerprint.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let (Some(exp), Some(live)) = (exp_ep, live_ep)
        && exp != live
    {
        return false;
    }
    verified_matches_intent_instance(verified, intent)
}

pub(crate) fn json_string_list(meta: &Value, key: &str) -> Vec<String> {
    meta.get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect()
}

pub(crate) fn is_proven_same_files_move(orig: &HostFileEvidence, fresh: &HostFileEvidence) -> bool {
    if !orig.has_verified_host_binding()
        || !fresh.has_verified_host_binding()
        || orig.files.is_empty()
        || orig.files.len() != fresh.files.len()
    {
        return false;
    }
    let mut remaining: Vec<(&str, u64, u64, u64)> = Vec::with_capacity(orig.files.len());
    for f in &orig.files {
        let (Some(dev), Some(ino)) = (f.device, f.inode) else {
            return false;
        };
        remaining.push((f.kind.as_str(), f.size_bytes, dev, ino));
    }
    for f in &fresh.files {
        let (Some(dev), Some(ino)) = (f.device, f.inode) else {
            return false;
        };
        let key = (f.kind.as_str(), f.size_bytes, dev, ino);
        let Some(pos) = remaining.iter().position(|entry| *entry == key) else {
            return false;
        };
        remaining.swap_remove(pos);
    }
    remaining.is_empty()
}

pub(crate) fn reconcile_retry_manifest(
    meta: &Value,
    intent: &DeleteTaskIntent,
    fresh: DeleteFileManifest,
) -> Result<(String, Vec<String>, Vec<String>, Option<HostFileEvidence>), &'static str> {
    let frozen_save_path = meta
        .get("save_path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let frozen_roots = json_string_list(meta, "allowed_roots");
    let frozen_paths = json_string_list(meta, "paths");
    let same_paths = !frozen_paths.is_empty() && fresh.paths == frozen_paths;

    let Some(orig_ev) = intent.host_evidence.as_ref() else {
        return Err("missing-host-evidence");
    };
    if same_paths {
        let kept_roots = if !frozen_roots.is_empty() {
            frozen_roots
        } else {
            fresh.allowed_roots
        };
        let kept_save_path = if !frozen_save_path.trim().is_empty() {
            frozen_save_path
        } else {
            fresh.save_path
        };
        return Ok((
            kept_save_path,
            kept_roots,
            frozen_paths,
            Some(orig_ev.clone()),
        ));
    }
    if is_proven_same_files_move(orig_ev, &fresh.evidence) {
        return Ok((
            fresh.save_path,
            fresh.allowed_roots,
            fresh.paths,
            Some(fresh.evidence),
        ));
    }
    Err("file-identity-mismatch")
}

/// Build a non-cleanable pending delete intent that preserves retained quota billing
/// while withholding host cleanup authorization (empty `paths`, no `host_evidence`).
pub(crate) fn build_blocked_delete_intent_json(
    mut intent: DeleteTaskIntent,
    reason: &str,
    delete_files: bool,
) -> String {
    intent.status = "pending".into();
    intent.delete_files = delete_files;
    intent.host_evidence = None;
    json!({
        "save_path": "",
        "allowed_roots": [],
        "paths": [],
        "cleanup_blocked_reason": reason,
        "delete_intent": intent,
    })
    .to_string()
}

/// Build the staged pending `cleanup_plan_json` for an active boost fact, reconciling
/// against any preexisting pending intent so retries never overwrite original host
/// evidence or carry a stale `delete_files` flag across retries.
pub(crate) fn build_staged_delete_intent_json(
    tf: &BoostTaskFactRecord,
    own: &DownloadOwnershipRecord,
    verified: &VerifiedRemoteTarget,
    client_endpoint: Option<&str>,
    delete_files: bool,
    clear_hold_protection: bool,
    manifest: DeleteFileManifest,
) -> String {
    if let Some((existing_meta, existing_intent)) =
        super::task_delete_boost::parse_delete_intent(tf).filter(|(_, i)| i.status == "pending")
    {
        if !intent_matches_boost_target(&existing_intent, tf, own, verified, client_endpoint) {
            return build_blocked_delete_intent_json(
                existing_intent,
                "downloader-task-foreign",
                delete_files,
            );
        }
        return match reconcile_retry_manifest(&existing_meta, &existing_intent, manifest) {
            Ok((save_path, allowed_roots, paths, host_evidence)) => {
                let mut intent = existing_intent;
                intent.delete_files = delete_files;
                intent.host_evidence = host_evidence;
                json!({
                    "save_path": save_path,
                    "allowed_roots": allowed_roots,
                    "paths": paths,
                    "delete_intent": intent,
                })
                .to_string()
            }
            Err(reason) => build_blocked_delete_intent_json(existing_intent, reason, delete_files),
        };
    }
    let intent = DeleteTaskIntent {
        status: "pending".into(),
        delete_files,
        clear_hold_protection,
        expected_retained_bytes: tf.occupied_bytes.max(0),
        ownership_tag: tf.ownership_tag.clone(),
        info_hash: tf.info_hash.clone(),
        endpoint_fingerprint: own
            .endpoint_fingerprint
            .clone()
            .or_else(|| client_endpoint.map(str::to_string)),
        session_id: verified
            .session_id()
            .map(str::to_string)
            .or_else(|| own.session_id.clone()),
        task_instance_id: verified
            .task_instance_id()
            .map(str::to_string)
            .or_else(|| own.task_instance_id.clone()),
        host_evidence: Some(manifest.evidence),
    };
    json!({
        "save_path": manifest.save_path,
        "allowed_roots": manifest.allowed_roots,
        "paths": manifest.paths,
        "delete_intent": intent,
    })
    .to_string()
}
