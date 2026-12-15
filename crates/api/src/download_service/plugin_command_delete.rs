use std::collections::HashSet;

use serde_json::json;
use store::download_operations::{
    BoostProtectionSets, BoostProtectionState, BoostTaskFactRecord, BoostTaskState,
    DownloadOwnershipRecord,
};

use super::delete_manifest::build_staged_delete_intent_json;
use super::plugin_command_ops::{check_protection_eligible_with_hold, sanitize_phase};
use super::plugin_command_verify::{check_cleanup_ownership, verify_remote_boost_target};
use super::task_delete_boost::{
    build_delete_manifest, build_intent_json_with_status, parse_delete_intent,
};
use crate::management::ApiState;
use crate::plugins::ExternalEffectStep;

pub(crate) fn has_pending_delete_intent(tf: &BoostTaskFactRecord) -> bool {
    parse_delete_intent(tf).is_some_and(|(_, intent)| {
        intent.status == "pending"
            || (tf.state == BoostTaskState::RetainedOnly
                && intent.delete_files
                && intent.status == "awaiting_file_removal")
    })
}

fn rejected(phase: impl Into<String>) -> ExternalEffectStep {
    ExternalEffectStep::Rejected {
        phase: phase.into(),
    }
}

fn failed(phase: impl Into<String>) -> ExternalEffectStep {
    ExternalEffectStep::Failed {
        phase: phase.into(),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn execute_staged_delete_task(
    state: &ApiState,
    client: &dyn downloader::Downloader,
    tf: &BoostTaskFactRecord,
    own: &DownloadOwnershipRecord,
    protections: &BoostProtectionSets,
    path_maps: &[downloader::PathMap],
    now: i64,
    bypass_hold_active: bool,
) -> ExternalEffectStep {
    let verified = match verify_remote_boost_target(client, tf, own) {
        Ok(v) => v,
        Err(step) => return step,
    };
    let fset = match verified.task_files(client, &tf.info_hash) {
        Ok(Some(fset)) => fset,
        Ok(None) => return rejected("downloader-task-missing"),
        Err(err) => return failed(sanitize_phase("downloader-task-files-failed", err)),
    };
    if let Err(phase) = check_cleanup_ownership(&fset, &tf.ownership_tag, client.supports_labels())
    {
        return rejected(phase);
    }
    let manifest = build_delete_manifest(&fset, path_maps);
    if let Err(phase) = check_protection_eligible_with_hold(
        tf,
        &manifest.paths,
        protections,
        &HashSet::new(),
        now,
        false,
        bypass_hold_active,
    ) {
        return rejected(phase);
    }
    let staged_json = build_staged_delete_intent_json(
        tf,
        own,
        &verified,
        client.endpoint().as_deref(),
        false,
        manifest,
    );
    let staged_tf = match state.store.stage_boost_task_delete_intent(
        &tf.task_fact_id,
        tf.revision,
        &staged_json,
        now,
    ) {
        Ok(updated) => updated,
        Err(err) => return failed(sanitize_phase("stage-delete-intent-failed", err)),
    };
    let del_res = match verified
        .task_instance_id()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(instance_id) => {
            client.delete_task_instance(&tf.info_hash, instance_id, verified.session_id(), false)
        }
        None => client.delete_task(&tf.info_hash, false),
    };
    if let Err(err) = del_res {
        return failed(sanitize_phase("downloader-delete-task-failed", err));
    }
    let finalized_json = parse_delete_intent(&staged_tf)
        .map(|(meta, intent)| build_intent_json_with_status(meta, intent, "completed"))
        .unwrap_or(staged_json);
    let can_bypass_hold = bypass_hold_active && tf.state == BoostTaskState::Downloading;
    let clear_hold_protection = can_bypass_hold
        && ((tf.protection_state == BoostProtectionState::Protected
            && tf.protection_reason.as_deref() == Some("hold-active"))
            || tf.hold_until.is_some_and(|u| u > now));
    let retained_bytes = staged_tf.occupied_bytes.max(0);
    match state.store.mark_boost_task_retained_with_options(
        &staged_tf.task_fact_id,
        staged_tf.revision,
        retained_bytes,
        Some(&finalized_json),
        clear_hold_protection,
        now,
    ) {
        Ok(updated) => ExternalEffectStep::Succeeded {
            result: serde_json::to_vec(&json!({
                "task_id": updated.task_fact_id,
                "downloader_id": updated.downloader_id.to_string(),
                "info_hash": updated.info_hash,
                "retained_bytes": updated.retained_bytes,
                "revision": updated.revision,
            }))
            .ok(),
        },
        Err(err) => failed(sanitize_phase("mark-retained-failed", err)),
    }
}
