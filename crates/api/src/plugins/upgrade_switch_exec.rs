use plugin_package::validate_cmplugin_bytes;
use store::plugins::{
    ApplyPluginPackageSwitch, PluginConfig, PluginGrant, PluginLifecycle, PluginOperationState,
    PluginStatePolicy, PluginUpgradeConfig,
};
use uuid::Uuid;

use super::config_ops::checked_values;
use super::idempotency::load_app_operation_admin_view;
use super::install_ops::{seed_manifest_task_bindings_in_app, validate_grant_targets};
use super::reauth::now_unix;
use super::service::run_foreground_app_tx;
use super::staging::{
    PackageSource, check_package_source_enabled, gc_unreferenced_artifacts_with_store,
    materialize_immutable_package_sync, package_policy, read_packaged_archive_for_version,
    read_staged_upload_for_actor_sync, version_metadata_from_validated_source,
};
use super::types::{OperationAdminView, PluginServiceError, map_package_err};
use super::wasm_runner::{compile_validated_package_components, validate_installed_components};
use crate::management::ApiState;

#[allow(clippy::too_many_arguments)]
pub(super) fn execute_package_switch_sync(
    s: &ApiState,
    host: &plugin_host::PluginHost,
    validation_host: &plugin_host::PluginHost,
    claim: &mut store::plugins::PluginCommandClaim,
    op_kind: store::plugins::StagedPluginOpKind,
    pid: &str,
    actor_user_id: domain::UserId,
    upload_id: Option<Uuid>,
    package_hash: &str,
    version: &str,
    state_policy_exec: PluginStatePolicy,
    target_config: Option<PluginUpgradeConfig>,
    grants_exec: Vec<PluginGrant>,
) -> Result<OperationAdminView, PluginServiceError> {
    let op_id = claim.operation_id();
    let cur = s
        .store
        .get_plugin(pid)?
        .ok_or_else(|| PluginServiceError::not_found("plugin.missing", "plugin not found"))?;
    if !matches!(
        cur.lifecycle,
        PluginLifecycle::Disabled | PluginLifecycle::InstalledDisabled
    ) {
        return Err(PluginServiceError::conflict(
            "plugin.not_drained",
            "plugin cannot switch packages while enabling or draining",
        ));
    }

    let (pkg_bytes, validated, source) = load_and_validate_switch_package(
        s,
        host,
        pid,
        Some(actor_user_id),
        upload_id,
        package_hash,
    )?;

    let saved_phase_claim = claim.clone();
    if let Err(err) = run_foreground_app_tx(s, true, |app| {
        Ok(app.advance_staged_plugin_phase(claim, "switching", None, now_unix())?)
    }) {
        *claim = saved_phase_claim;
        return Err(err);
    }
    let (target_ver, need_register) = resolve_switch_target_version(
        s,
        pid,
        upload_id,
        package_hash,
        &pkg_bytes,
        &validated,
        source,
    )?;
    let validation_cfg = match &target_config {
        Some(cfg) => Some(PluginConfig {
            schema_revision: cfg.schema_revision.clone(),
            revision: cur.config_revision + 1,
            values: cfg.values.clone(),
        }),
        None => s.store.get_plugin_config(pid)?,
    };
    validate_installed_components(
        s,
        validation_host,
        pid,
        &target_ver,
        actor_user_id,
        validation_cfg,
    )
    .map_err(|e| PluginServiceError::invalid("plugin.invalid_component", e.to_string()))?;

    let saved_claim = claim.clone();
    let commit_res = run_foreground_app_tx(s, true, |app| {
        commit_package_switch_in_app(
            app,
            claim,
            op_kind,
            pid,
            cur.revision,
            op_id,
            package_hash,
            version,
            need_register,
            &target_ver,
            &validated,
            state_policy_exec,
            target_config,
            grants_exec,
        )
    });
    let (view, switched_gen, pending_purge) = match commit_res {
        Ok(triple) => triple,
        Err(err) => {
            *claim = saved_claim;
            return Err(err);
        }
    };

    s.plugins
        .in_flight()
        .close_dispatch(pid, switched_gen.saturating_add(1));
    s.plugins.cache().evict_hash(pid, &cur.package_hash);
    s.plugins.cache().evict_plugin(pid);
    let _ = gc_unreferenced_artifacts_with_store(&s.store, s.plugins.staging_pins());
    if let Some((expected_hash, result)) = pending_purge {
        return purge_and_complete_switched_op(
            s,
            claim,
            pid,
            op_id,
            switched_gen,
            &expected_hash,
            result,
        );
    }
    super::registry_sync::sync_registry_snapshot(s, true)?;
    Ok(view)
}

fn switch_purge_target_matches(
    plugin: Option<&store::plugins::PluginRecord>,
    expected_gen: i64,
    expected_hash: &str,
    op_id: Uuid,
) -> bool {
    plugin.is_some_and(|p| {
        p.generation == expected_gen
            && p.package_hash == expected_hash
            && !p.desired_enabled
            && p.active_operation_id == Some(op_id)
    })
}

fn purge_and_complete_switched_op(
    s: &ApiState,
    claim: &store::plugins::PluginCommandClaim,
    pid: &str,
    op_id: Uuid,
    expected_gen: i64,
    expected_hash: &str,
    result: serde_json::Value,
) -> Result<OperationAdminView, PluginServiceError> {
    let cur = s.store.get_plugin(pid)?;
    if !switch_purge_target_matches(cur.as_ref(), expected_gen, expected_hash, op_id) {
        return Err(PluginServiceError::conflict(
            "plugin.conflict",
            "plugin state changed before private data purge",
        ));
    }
    if let Err(err) = super::uninstall_purge::purge_dir_sync(s, pid) {
        tracing::error!(
            plugin_id = pid,
            %op_id,
            error = %err,
            "升级重置后清理进程插件私有目录失败，保持操作未完成"
        );
        return Err(PluginServiceError::conflict(
            "plugin.private_purge_failed",
            format!("failed to purge process plugin data dir: {err}"),
        ));
    }
    run_foreground_app_tx(s, true, |app| {
        app.mark_pending_private_purge_dir_purged(op_id, pid, expected_gen, expected_hash)?;
        Ok(())
    })?;
    super::registry_sync::sync_registry_snapshot(s, true)?;
    run_foreground_app_tx(s, true, |app| {
        app.complete_pending_private_purge_operation(
            claim,
            pid,
            expected_gen,
            expected_hash,
            PluginOperationState::Succeeded,
            "switched",
            Some(&result),
            None,
            now_unix(),
        )?;
        load_app_operation_admin_view(app, op_id)
    })
}

pub(super) fn version_is_process(
    ver: Option<&store::plugins::PluginVersionMetadata>,
) -> Result<bool, PluginServiceError> {
    match ver {
        Some(v) => Ok(super::process::lifecycle::parse_manifest(v)
            .map_err(|e| PluginServiceError::invalid("plugin.invalid_package", e))?
            .runtime
            == plugin_package::PluginRuntime::Process),
        None => Ok(false),
    }
}

#[allow(clippy::too_many_arguments)]
fn commit_package_switch_in_app(
    app: &store::App<'_>,
    claim: &mut store::plugins::PluginCommandClaim,
    op_kind: store::plugins::StagedPluginOpKind,
    pid: &str,
    expected_revision: i64,
    op_id: Uuid,
    package_hash: &str,
    version: &str,
    need_register: bool,
    target_ver: &store::plugins::PluginVersionMetadata,
    validated: &plugin_package::ValidatedPackage,
    state_policy_exec: PluginStatePolicy,
    target_config: Option<PluginUpgradeConfig>,
    grants_exec: Vec<PluginGrant>,
) -> Result<(OperationAdminView, i64, Option<(String, serde_json::Value)>), PluginServiceError> {
    check_package_source_enabled(
        PackageSource::from_label(&target_ver.package_source)?,
        app.plugin_developer_mode()?.enabled,
    )?;
    let is_full_reset = matches!(
        &state_policy_exec,
        PluginStatePolicy::Reset { scopes: None }
    );
    let cur_is_process = match app.get_plugin(pid)? {
        Some(p) => version_is_process(app.get_plugin_version(pid, &p.package_hash)?.as_ref())?,
        None => false,
    };
    let purge_private_dir = is_full_reset
        && (cur_is_process || validated.manifest.runtime == plugin_package::PluginRuntime::Process);
    revalidate_switch_config_in_app(app, &validated.config_schema, target_config.as_ref())?;
    validate_grant_targets(app, &grants_exec)?;
    let now = now_unix();
    let reg = need_register.then_some((&mut *claim, target_ver, now));
    let switched = app.register_and_apply_plugin_package_switch(
        reg,
        &ApplyPluginPackageSwitch {
            plugin_id: pid.to_string(),
            expected_revision,
            operation_id: Some(op_id),
            target_package_hash: package_hash.to_string(),
            state_policy: state_policy_exec,
            target_config,
            target_grants: grants_exec,
        },
    )?;
    seed_manifest_task_bindings_in_app(app, &switched, &validated.manifest)?;
    let final_result = serde_json::json!({
        "plugin_id": switched.plugin_id,
        "package_hash": switched.package_hash,
        "version": version,
        "revision": switched.revision,
        "generation": switched.generation,
        "plugin_generation": switched.generation,
        "private_data_removed": purge_private_dir,
    });
    if purge_private_dir {
        let pending_result = serde_json::json!({
            "plugin_id": switched.plugin_id,
            "package_hash": switched.package_hash,
            "version": version,
            "revision": switched.revision,
            "generation": switched.generation,
            "plugin_generation": switched.generation,
            "private_data_removed": false,
            "private_data_purge_pending": true,
        });
        let result_str = serde_json::to_string(&pending_result)
            .map_err(|e| PluginServiceError::invalid("plugin.invalid_state", e.to_string()))?;
        app.put_setting(&format!("plugin_op.result.{op_id}"), &result_str)?;
        app.record_pending_private_purge(&store::plugins::PendingPrivatePurge {
            operation_id: op_id,
            plugin_id: switched.plugin_id.clone(),
            op_kind: op_kind.as_str().to_string(),
            generation: switched.generation,
            package_hash: switched.package_hash.clone(),
            dir_purged: false,
            needs_registry_sync: true,
        })?;
        app.advance_staged_plugin_phase(claim, "purging_private_data", None, now)?;
        let view = load_app_operation_admin_view(app, op_id)?;
        Ok((
            view,
            switched.generation,
            Some((switched.package_hash, final_result)),
        ))
    } else {
        app.complete_staged_plugin_operation(
            claim,
            PluginOperationState::Succeeded,
            "switched",
            Some(&final_result),
            None,
            now,
        )?;
        let view = load_app_operation_admin_view(app, op_id)?;
        Ok((view, switched.generation, None))
    }
}

fn revalidate_switch_config_in_app(
    app: &store::App<'_>,
    schema: &plugin_package::ValidatedConfigSchema,
    target_config: Option<&PluginUpgradeConfig>,
) -> Result<(), PluginServiceError> {
    let Some(cfg) = target_config else {
        return Ok(());
    };
    let values = checked_values(app, schema, &cfg.values)?;
    if cfg.schema_revision != schema.schema_revision() || cfg.values != values {
        return Err(PluginServiceError::conflict(
            "plugin.consent_stale",
            "configuration changed before package switch",
        ));
    }
    Ok(())
}

fn resolve_switch_target_version(
    s: &ApiState,
    pid: &str,
    upload_id: Option<Uuid>,
    package_hash: &str,
    pkg_bytes: &[u8],

    validated: &plugin_package::ValidatedPackage,
    source: PackageSource,
) -> Result<(store::plugins::PluginVersionMetadata, bool), PluginServiceError> {
    match s.store.get_plugin_version(pid, package_hash)? {
        Some(existing) => Ok((existing, false)),
        None if upload_id.is_some() => {
            let rel = materialize_immutable_package_sync(s.store.data_dir(), pkg_bytes, validated)?;
            Ok((
                version_metadata_from_validated_source(validated, rel, source),
                true,
            ))
        }
        None => Err(PluginServiceError::not_found(
            "plugin.version_missing",
            "target version missing",
        )),
    }
}

/// Validate the target archive digest, plugin identity/version, and host-platform
/// process binary BEFORE draining or stopping a running plugin.
pub(super) fn preflight_switch_target(
    s: &ApiState,
    pid: &str,
    expected_actor: Option<domain::UserId>,
    upload_id: Option<Uuid>,
    package_hash: &str,
    expected_version: &str,
) -> Result<(), PluginServiceError> {
    let (pkg_bytes, source) = read_switch_archive(s, pid, expected_actor, upload_id, package_hash)?;
    let policy = package_policy(&s.store, source)?;
    let validated = validate_cmplugin_bytes(&pkg_bytes, &policy).map_err(map_package_err)?;
    if validated.package_sha256_hex != package_hash {
        return Err(PluginServiceError::conflict(
            "plugin.package_conflict",
            "target package hash mismatch",
        ));
    }
    if validated.manifest.id != pid || validated.manifest.version != expected_version {
        return Err(PluginServiceError::conflict(
            "plugin.package_conflict",
            "target package identity or version mismatch",
        ));
    }
    let _ = super::process::preview::build_process_preview(&validated.manifest)?;
    Ok(())
}

fn read_switch_archive(
    s: &ApiState,
    pid: &str,
    expected_actor: Option<domain::UserId>,
    upload_id: Option<Uuid>,
    package_hash: &str,
) -> Result<(Vec<u8>, PackageSource), PluginServiceError> {
    if let Some(uid) = upload_id {
        let (b, meta) = read_staged_upload_for_actor_sync(s.store.data_dir(), uid, expected_actor)?;
        Ok((b, meta.source))
    } else {
        let hist = s
            .store
            .get_plugin_version(pid, package_hash)?
            .ok_or_else(|| {
                PluginServiceError::not_found(
                    "plugin.version_missing",
                    "historical package version missing",
                )
            })?;
        let b = read_packaged_archive_for_version(s.store.data_dir(), &hist)?;
        Ok((b, PackageSource::from_label(&hist.package_source)?))
    }
}

fn load_and_validate_switch_package(
    s: &ApiState,
    host: &plugin_host::PluginHost,
    pid: &str,
    expected_actor: Option<domain::UserId>,
    upload_id: Option<Uuid>,
    package_hash: &str,
) -> Result<(Vec<u8>, plugin_package::ValidatedPackage, PackageSource), PluginServiceError> {
    let (pkg_bytes, source) = read_switch_archive(s, pid, expected_actor, upload_id, package_hash)?;
    let policy = package_policy(&s.store, source)?;
    let validated = validate_cmplugin_bytes(&pkg_bytes, &policy).map_err(map_package_err)?;
    if validated.package_sha256_hex != package_hash {
        return Err(PluginServiceError::conflict(
            "plugin.package_conflict",
            "target package hash mismatch",
        ));
    }
    let _ = super::process::preview::build_process_preview(&validated.manifest)?;
    compile_validated_package_components(host, &validated)
        .map_err(|e| PluginServiceError::invalid("plugin.invalid_component", e.to_string()))?;
    Ok((pkg_bytes, validated, source))
}
