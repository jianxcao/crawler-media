use store::plugins::{
    AcceptPluginOperation, AcceptedPluginOperation, PluginCommandCause, PluginCommandTarget,
    PluginError, PluginLifecycle, PluginRecord, PluginStateAuthority, PluginSubject,
};
use uuid::Uuid;

use super::super::admin_command_handles::{
    infer_admin_command_targets, resolve_effective_admin_command_kind, resolve_ui_command_handles,
};
use super::super::types::{PluginServiceError, SubmitAdminCommandInput};
use crate::management::ApiState;

struct CleanupTokenBinding {
    plan_handle: String,
    plan_rev: i64,
    plan_digest: String,
    token: String,
}

pub(super) fn accept_admin_command_in_store(
    state: &ApiState,
    store: &store::Store,
    pid: &str,
    mut input: SubmitAdminCommandInput,
) -> Result<AcceptedPluginOperation, PluginServiceError> {
    let p = store
        .get_plugin(pid)?
        .ok_or_else(|| PluginServiceError::not_found("plugin.missing", "plugin not found"))?;
    if p.lifecycle != PluginLifecycle::Enabled || !p.desired_enabled {
        return Err(PluginServiceError::conflict(
            "plugin.not_enabled",
            "plugin must be enabled",
        ));
    }
    let host_bound_owned_download = resolve_ui_command_handles(
        state,
        &p,
        input.actor_user_id,
        &input.kind,
        &mut input.payload,
    )?;
    let targets = if input.targets.is_empty() {
        infer_admin_command_targets(
            store,
            pid,
            &input.kind,
            &input.payload,
            host_bound_owned_download,
        )
    } else {
        input.targets
    };
    let kind = resolve_effective_admin_command_kind(store, &p, &input.kind, &targets)?;
    let auth = issue_admin_command_authority(store, &p, &targets)?;
    // Enforce capability grant BEFORE supports_kind (M3.1 Caveat #3)
    let command_auth = store.authorize_plugin_command(&auth, &kind, &targets)?;
    if kind == "notify.send" {
        let grants = store.get_plugin_grants(auth.plugin_id())?;
        if auth.site_id().is_some()
            || super::super::ports::plugin_has_site_credential_grant(&grants)
        {
            return Err(PluginServiceError::Store(store::StoreError::Plugin(
                PluginError::Denied,
            )));
        }
        super::super::ports::validate_notify_send_json(&input.payload)?;
    }
    if !state.plugins.effects().supports_kind(&kind) {
        return Err(PluginServiceError::UnsupportedCommand(kind));
    }
    super::super::command_targets::validate_admin_command_for_targets(
        state,
        input.actor_user_id,
        &p,
        &kind,
        &targets,
        &input.payload,
        host_bound_owned_download,
    )?;
    let accept_input = AcceptPluginOperation {
        plugin_id: Some(auth.plugin_id().to_string()),
        subject: PluginSubject::User(input.actor_user_id),
        idempotency_key: input.idempotency_key,
        request: input.request,
        kind,
        expected_revision: Some(input.expected_revision),
        expected_generation: Some(auth.generation()),
        cause: PluginCommandCause::root(
            input
                .evidence_ref
                .unwrap_or_else(|| format!("admin-cmd:{pid}")),
        ),
    };
    if accept_input.kind == "indexer.search" {
        return accept_indexer_search_command(store, &command_auth, &accept_input, &input.payload);
    }
    let (payload_bytes, cleanup_binding) = prepare_admin_command_payload(
        store,
        &p,
        &accept_input.kind,
        &input.payload,
        host_bound_owned_download,
    )?;
    if let Some(binding) = cleanup_binding {
        return accept_with_cleanup_token(
            state,
            store,
            &p,
            input.actor_user_id,
            &command_auth,
            &accept_input,
            &payload_bytes,
            binding,
        );
    }
    Ok(store.accept_plugin_command(&command_auth, &accept_input, &payload_bytes)?)
}

fn accept_indexer_search_command(
    store: &store::Store,
    command_auth: &store::plugins::PluginCommandAuthority,
    accept_input: &AcceptPluginOperation,
    payload: &serde_json::Value,
) -> Result<AcceptedPluginOperation, PluginServiceError> {
    let bindings = super::super::ui_indexer::search_site_bindings(payload)?;
    let payload_bytes = store::plugins::encode_plugin_indexer_search_payload(payload)?;
    store
        .app_write(|app| {
            if !app.indexer_search_bindings_current(&bindings)? {
                return Ok(None);
            }
            app.accept_plugin_command(command_auth, accept_input, &payload_bytes)
                .map(Some)
        })?
        .ok_or_else(super::super::ui_indexer::stale_site)
}

fn prepare_admin_command_payload(
    store: &store::Store,
    plugin: &PluginRecord,
    kind: &str,
    payload: &serde_json::Value,
    host_bound_owned_download: bool,
) -> Result<(Vec<u8>, Option<CleanupTokenBinding>), PluginServiceError> {
    if kind == "downloader.delete-files" {
        return prepare_delete_files_payload(store, plugin, payload);
    }
    if host_bound_owned_download {
        return Ok((
            store::plugins::encode_host_owned_download_payload(payload)?,
            None,
        ));
    }
    let bytes = serde_json::to_vec(payload)
        .map_err(|e| PluginServiceError::invalid("plugin.invalid_input", e.to_string()))?;
    Ok((bytes, None))
}

fn prepare_delete_files_payload(
    store: &store::Store,
    plugin: &PluginRecord,
    payload: &serde_json::Value,
) -> Result<(Vec<u8>, Option<CleanupTokenBinding>), PluginServiceError> {
    let plan_handle = payload
        .get("host_file_plan_handle")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            PluginServiceError::invalid("plugin.invalid_input", "host_file_plan_handle is required")
        })?
        .to_string();
    let token = payload
        .get("confirmation_token")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .ok_or_else(|| {
            PluginServiceError::forbidden(
                "plugin.cleanup_token_required",
                "confirmation_token is required",
            )
        })?;
    let tf = store
        .get_boost_task_fact_by_plan(&plan_handle)?
        .filter(|tf| tf.plugin_id == plugin.plugin_id)
        .ok_or_else(|| {
            PluginServiceError::not_found("plugin.cleanup_plan_missing", "cleanup plan not found")
        })?;
    let plan_rev = payload
        .get("revision")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
        })
        .unwrap_or(tf.revision);
    let plan_digest =
        super::super::boost::compute_plan_digest(tf.cleanup_plan_json.as_deref().unwrap_or("{}"));
    let mut durable = serde_json::Map::new();
    durable.insert(
        "host_file_plan_handle".into(),
        serde_json::json!(plan_handle),
    );
    durable.insert("revision".into(), serde_json::json!(plan_rev));
    if let Some(reason) = payload.get("reason") {
        durable.insert("reason".into(), reason.clone());
    }
    let bytes = serde_json::to_vec(&serde_json::Value::Object(durable))
        .map_err(|e| PluginServiceError::invalid("plugin.invalid_input", e.to_string()))?;
    Ok((
        bytes,
        Some(CleanupTokenBinding {
            plan_handle,
            plan_rev,
            plan_digest,
            token,
        }),
    ))
}

#[allow(clippy::too_many_arguments)]
fn accept_with_cleanup_token(
    state: &ApiState,
    store: &store::Store,
    plugin: &PluginRecord,
    actor_user_id: domain::UserId,
    command_auth: &store::plugins::PluginCommandAuthority,
    accept_input: &AcceptPluginOperation,
    payload_bytes: &[u8],
    binding: CleanupTokenBinding,
) -> Result<AcceptedPluginOperation, PluginServiceError> {
    if let Some(replayed) = store.find_plugin_command_replay(command_auth, accept_input)? {
        return Ok(replayed);
    }
    let tokens = state.plugins.cleanup_tokens();
    let preset_id = Uuid::new_v4();
    let outcome = tokens.reserve_operation(
        preset_id,
        actor_user_id,
        &plugin.plugin_id,
        &plugin.package_hash,
        plugin.generation,
        &binding.plan_handle,
        binding.plan_rev,
        &binding.plan_digest,
        &binding.token,
        &accept_input.idempotency_key,
        accept_input.request.body_digest,
    )?;
    match outcome {
        super::super::cleanup_tokens::ReserveOutcome::Reserved(reserved_id) => {
            match store.accept_plugin_command_with_id(
                command_auth,
                reserved_id,
                accept_input,
                payload_bytes,
            ) {
                Ok(accepted) => {
                    if accepted.operation.operation_id == reserved_id && !accepted.replayed {
                        tokens.confirm_reservation(reserved_id);
                    } else {
                        tokens.release_reservation(reserved_id);
                    }
                    Ok(accepted)
                }
                Err(err) => {
                    tokens.release_reservation(reserved_id);
                    Err(err.into())
                }
            }
        }
        super::super::cleanup_tokens::ReserveOutcome::SameRequest(existing_id) => {
            let _ = tokens.wait_for_reservation(existing_id, std::time::Duration::from_secs(2));
            store
                .find_plugin_command_replay(command_auth, accept_input)?
                .ok_or_else(|| {
                    PluginServiceError::conflict(
                        "plugin.cleanup_token_invalid",
                        "confirmation reservation changed during replay",
                    )
                })
        }
    }
}

fn issue_admin_command_authority(
    store: &store::Store,
    plugin: &PluginRecord,
    targets: &[PluginCommandTarget],
) -> Result<PluginStateAuthority, PluginServiceError> {
    let ver = store
        .get_plugin_version(&plugin.plugin_id, &plugin.package_hash)?
        .ok_or_else(|| PluginServiceError::not_found("plugin.missing", "plugin version missing"))?;
    let site_obs = if ver.credential_bound {
        let [PluginCommandTarget::Site(sid)] = targets else {
            return Err(PluginServiceError::forbidden(
                "plugin.forbidden",
                "credential-bound plugin command requires a single site target",
            ));
        };
        Some(store.observe_site(*sid)?.ok_or_else(|| {
            PluginServiceError::not_found("site.missing", "target site not found")
        })?)
    } else {
        None
    };
    Ok(store.issue_plugin_state_authority(plugin, site_obs.as_ref())?)
}
