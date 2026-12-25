use std::collections::HashSet;

use serde_json::json;
use store::download_operations::{
    BoostProtectionSets, BoostTaskFactRecord, BoostTaskState, UpsertBoostTaskFactInput,
};
use store::plugins::PluginGrantScope;

use super::super::plugin_command_binding::unwrap_host_bound_payload;
use super::super::plugin_command_verify::{VerifiedRemoteTarget, verify_remote_boost_target};
use super::{
    AdminControlPayload, check_protection_eligible, failed, rejected, resolve_bound_task_for_exec,
    resolve_control_task, sanitize_phase,
};
use crate::delivery;
use crate::management::ApiState;
use crate::plugins::ExternalEffectStep;

fn dispatch_control_action(
    client: &dyn downloader::Downloader,
    tf: &BoostTaskFactRecord,
    verified: &VerifiedRemoteTarget,
    action: &str,
    req: &AdminControlPayload,
) -> Result<(), ExternalEffectStep> {
    let pinned = verified
        .task_instance_id()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let session = verified.session_id();
    let res = match action {
        "pause" => match pinned {
            Some(id) => client.pause_task_instance(&tf.info_hash, id, session),
            None => client.pause_task(&tf.info_hash),
        },
        "resume" => match pinned {
            Some(id) => client.resume_task_instance(&tf.info_hash, id, session),
            None => client.resume_task(&tf.info_hash),
        },
        "tags" => match pinned {
            Some(id) => client.set_task_tags_instance(&tf.info_hash, id, session, &req.tags),
            None => client.set_task_tags(&tf.info_hash, &req.tags),
        },
        "category" => {
            let Some(cat) = req.category.as_deref() else {
                return Err(rejected("missing-category"));
            };
            client.set_task_category(&tf.info_hash, cat)
        }
        "limits" => match pinned {
            Some(id) => client.set_task_limits_instance(
                &tf.info_hash,
                id,
                session,
                req.upload_limit,
                req.download_limit,
            ),
            None => client.set_task_limits(&tf.info_hash, req.upload_limit, req.download_limit),
        },
        _ => return Err(rejected("invalid-control-action")),
    };
    res.map_err(|err| failed(sanitize_phase("downloader-control-failed", err)))
}

fn sync_pause_resume_task_fact(state: &ApiState, tf: &BoostTaskFactRecord, action: &str, now: i64) {
    if !matches!(action, "pause" | "resume") {
        return;
    }
    let next_state = if action == "pause" {
        BoostTaskState::Paused
    } else {
        BoostTaskState::Downloading
    };
    let _ = state
        .store
        .upsert_boost_task_fact(&UpsertBoostTaskFactInput {
            task_fact_id: tf.task_fact_id.clone(),
            plugin_id: tf.plugin_id.clone(),
            quota_key: tf.quota_key.clone(),
            downloader_id: tf.downloader_id,
            ownership_tag: tf.ownership_tag.clone(),
            info_hash: tf.info_hash.clone(),
            site_id: tf.site_id,
            state: next_state,
            occupied_bytes: tf.occupied_bytes,
            retained_bytes: tf.retained_bytes,
            hr_active: tf.hr_active,
            hr_until: tf.hr_until,
            hold_until: tf.hold_until,
            free_until: tf.free_until,
            protection_state: tf.protection_state,
            protection_reason: tf.protection_reason.clone(),
            observed_at: now,
            expected_revision: Some(tf.revision),
            now_utc: now,
        });
}

pub(super) fn execute_control(
    state: &ApiState,
    plugin_id: &str,
    targets: &[PluginGrantScope],
    raw: &[u8],
    now: i64,
) -> ExternalEffectStep {
    let (inner, is_bound) = unwrap_host_bound_payload(raw);
    let Ok(req) = serde_json::from_slice::<AdminControlPayload>(inner) else {
        return rejected("invalid-payload");
    };
    let resolved = if is_bound {
        resolve_bound_task_for_exec(state, plugin_id, targets, inner)
    } else {
        resolve_control_task(state, plugin_id, targets, &req)
    };
    let (tf, own) = match resolved {
        Ok(pair) => pair,
        Err(step) => return step,
    };
    let action = req.action.trim().to_ascii_lowercase();
    if action == "pause"
        && let Err(phase) = check_protection_eligible(
            &tf,
            &[],
            &BoostProtectionSets::default(),
            &HashSet::new(),
            now,
            true,
        )
    {
        return rejected(phase);
    }
    let Ok(client) = delivery::frozen_client_for_store_id(
        &state.store,
        &state.downloader,
        Some(tf.downloader_id),
    ) else {
        return failed("downloader-unavailable");
    };
    let verified = match verify_remote_boost_target(client.as_ref(), &tf, &own) {
        Ok(verified) => verified,
        Err(step) => return step,
    };
    if let Err(step) = dispatch_control_action(client.as_ref(), &tf, &verified, &action, &req) {
        return step;
    }
    sync_pause_resume_task_fact(state, &tf, &action, now);
    ExternalEffectStep::Succeeded {
        result: serde_json::to_vec(&json!({
            "task_id": tf.task_fact_id,
            "downloader_id": tf.downloader_id.to_string(),
            "info_hash": tf.info_hash,
            "action": action,
        }))
        .ok(),
    }
}
