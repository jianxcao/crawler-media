use serde_json::{Value, json};
use store::download_operations::{
    BoostRunActionKind, BoostRunEffectStatus, BoostTaskFactRecord, CLEANUP_ID_PLACEHOLDER,
    CleanupAdmission, CleanupReceiptOrigin, CycleAttempt, check_delete_result_upper_bound,
    check_prepare_result_upper_bound,
};
use store::plugins::{
    PluginCommandCause, PluginCommandTarget, PluginGrantScope, PluginRecord, PluginSubject,
};

use super::plugin_command_cleanup::{execute_delete_files_inner, execute_prepare_cleanup};
use super::task_delete_boost::{build_delete_manifest, verify_storage_roots};
use crate::management::ApiState;
use crate::plugins::{ExternalEffectStep, PluginEffectContext};

pub(crate) fn precheck_auto_cleanup_prerequisites(
    state: &ApiState,
    plugin: &PluginRecord,
    tf: &BoostTaskFactRecord,
    dl_id: domain::DownloaderId,
    files: &downloader::TaskFileSet,
    path_maps: &[downloader::PathMap],
) -> Result<(), &'static str> {
    let auth = state
        .store
        .issue_plugin_state_authority(plugin, None)
        .map_err(|_| "authority-rejected")?;
    let targets = [PluginCommandTarget::Downloader(dl_id)];
    state
        .store
        .authorize_plugin_command(&auth, "downloader.prepare-cleanup", &targets)
        .map_err(|_| "missing-prepare-cleanup-grant")?;
    state
        .store
        .authorize_plugin_command(&auth, "downloader.delete-files", &targets)
        .map_err(|_| "missing-delete-files-grant")?;
    let manifest = build_delete_manifest(files, path_maps);
    if !manifest.evidence.has_verified_host_binding() {
        return Err("manual-cleanup-required");
    }
    verify_storage_roots(&manifest.evidence.roots)?;
    let canon_paths: Vec<String> = manifest
        .evidence
        .files
        .iter()
        .map(|f| f.canonical_path.clone())
        .collect();
    let worst_retained = tf.occupied_bytes.max(tf.retained_bytes).max(0);
    check_prepare_result_upper_bound(
        CLEANUP_ID_PLACEHOLDER,
        &tf.task_fact_id,
        tf.revision.saturating_add(1),
        Some(i64::MAX),
        &manifest.paths,
    )
    .map_err(|_| "cleanup-result-too-large")?;
    check_delete_result_upper_bound(
        CLEANUP_ID_PLACEHOLDER,
        CLEANUP_ID_PLACEHOLDER,
        &tf.task_fact_id,
        dl_id,
        &manifest.paths,
        worst_retained,
    )
    .map_err(|_| "cleanup-result-too-large")?;
    check_delete_result_upper_bound(
        CLEANUP_ID_PLACEHOLDER,
        CLEANUP_ID_PLACEHOLDER,
        &tf.task_fact_id,
        dl_id,
        &canon_paths,
        worst_retained,
    )
    .map_err(|_| "cleanup-result-too-large")?;
    Ok(())
}

fn record_auto_effect_outcome(
    state: &ApiState,
    parent: Option<CycleAttempt>,
    effect_seq: Option<i64>,
    step: &ExternalEffectStep,
    now: i64,
) {
    let (Some(p), Some(seq)) = (parent, effect_seq) else {
        return;
    };
    let next_status = match step {
        ExternalEffectStep::Succeeded { .. } => Some(BoostRunEffectStatus::Settled),
        ExternalEffectStep::Rejected { .. } => Some(BoostRunEffectStatus::Skipped),
        ExternalEffectStep::Failed { .. } => Some(BoostRunEffectStatus::Failed),
        ExternalEffectStep::Unknown { .. } | ExternalEffectStep::Deferred { .. } => None,
    };
    if let Some(status) = next_status {
        let _ = state
            .store
            .update_boost_run_effect_status(p, seq, status, None, now);
    }
}

fn prepare_auto_cleanup_plan(
    state: &ApiState,
    plugin: &PluginRecord,
    tf: &BoostTaskFactRecord,
    dl_scope: &[PluginGrantScope],
    now: i64,
) -> Result<Option<(String, i64)>, String> {
    let prep_raw = serde_json::to_vec(&json!({
        "targets": [{ "task_id": tf.task_fact_id, "expected_revision": tf.revision }],
        "reason": "auto-cleanup",
        "ttl_secs": 600,
    }))
    .map_err(|e| e.to_string())?;
    match execute_prepare_cleanup(
        state,
        None,
        &plugin.plugin_id,
        dl_scope,
        &prep_raw,
        now,
        CleanupAdmission::Automatic,
    ) {
        ExternalEffectStep::Succeeded {
            result: Some(bytes),
        } => {
            let val: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            let handle = val["plan_handle"]
                .as_str()
                .ok_or_else(|| "missing plan_handle".to_string())?
                .to_string();
            let rev = val["revision"]
                .as_i64()
                .ok_or_else(|| "missing plan revision".to_string())?;
            Ok(Some((handle, rev)))
        }
        ExternalEffectStep::Rejected { .. } => Ok(None),
        ExternalEffectStep::Failed { phase }
        | ExternalEffectStep::Unknown { phase }
        | ExternalEffectStep::Deferred { phase, .. } => Err(phase),
        ExternalEffectStep::Succeeded { result: None } => {
            Err("missing prepare-cleanup result".into())
        }
    }
}

pub(crate) fn auto_cleanup_retained_task(
    state: &ApiState,
    plugin: &PluginRecord,
    tf: &BoostTaskFactRecord,
    now: i64,
    parent: Option<CycleAttempt>,
) -> Result<bool, String> {
    if tf.cleanup_reconfirm_required {
        return Ok(false);
    }
    let auth = state
        .store
        .issue_plugin_state_authority(plugin, None)
        .map_err(|e| e.to_string())?;
    let targets = [PluginCommandTarget::Downloader(tf.downloader_id)];
    state
        .store
        .authorize_plugin_command(&auth, "downloader.prepare-cleanup", &targets)
        .map_err(|e| e.to_string())?;
    state
        .store
        .authorize_plugin_command(&auth, "downloader.delete-files", &targets)
        .map_err(|e| e.to_string())?;

    let dl_scope = [PluginGrantScope::Object {
        kind: "downloader".into(),
        id: tf.downloader_id.to_string(),
    }];
    let Some((plan_handle, plan_rev)) =
        prepare_auto_cleanup_plan(state, plugin, tf, &dl_scope, now)?
    else {
        return Ok(false);
    };

    let del_raw = serde_json::to_vec(&json!({
        "host_file_plan_handle": plan_handle,
        "revision": plan_rev,
    }))
    .map_err(|e| e.to_string())?;
    let op_id = domain::PluginOperationId::new();
    let op_id_str = op_id.to_string();
    let Some(_guard) = state.plugins.try_acquire_staged_op(op_id.as_uuid()) else {
        return Err("cleanup-op-busy".into());
    };
    let effect_seq = if let Some(p) = parent {
        Some(
            state
                .store
                .record_boost_run_effect_intent(
                    p,
                    BoostRunActionKind::AutoCleanup,
                    Some((&op_id_str, 1)),
                    Some(&tf.task_fact_id),
                    now,
                )
                .map_err(|e| format!("record-effect-intent-failed: {e}"))?,
        )
    } else {
        None
    };
    let subject = PluginSubject::Task {
        plugin_id: plugin.plugin_id.clone(),
        task_id: "boost.cycle".into(),
    };
    let cause = PluginCommandCause::root("auto-cleanup");
    let ctx = PluginEffectContext {
        operation_id: op_id,
        plugin_id: Some(&plugin.plugin_id),
        kind: "downloader.delete-files",
        attempt: 1,
        generation: Some(plugin.generation),
        subject: &subject,
        canonical_method: "GUEST-CMD",
        targets: &dl_scope,
        cause: &cause,
        payload: Some(&del_raw),
        now,
    };
    let step = execute_delete_files_inner(
        state,
        &ctx,
        &plugin.plugin_id,
        &del_raw,
        false,
        CleanupReceiptOrigin::Auto,
        CleanupAdmission::Automatic,
        None,
    );
    record_auto_effect_outcome(state, parent, effect_seq, &step, now);
    match step {
        ExternalEffectStep::Succeeded { .. } => Ok(true),
        ExternalEffectStep::Rejected { .. } => Ok(false),
        ExternalEffectStep::Failed { phase }
        | ExternalEffectStep::Unknown { phase }
        | ExternalEffectStep::Deferred { phase, .. } => Err(phase),
    }
}
