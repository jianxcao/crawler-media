use std::collections::BTreeSet;

use plugin_package::{PluginManifest, validate_cmplugin_bytes};
use sha2::{Digest, Sha256};
use store::plugins::{
    AcceptStagedPluginOperation, GrantPluginUiTrust, PluginCommandCause, PluginEffectObservation,
    PluginGrant, PluginGrantScope, PluginOperationState, PluginRecord, PluginSubject,
    PluginTaskDefinition, PluginVersionMetadata, RecordPluginAudit, StagedPluginIntent,
    StagedPluginOpKind,
};
use uuid::Uuid;

use super::config_ops::run_app_write_tx;
use super::idempotency::{
    OpBegin, check_install_replay, check_install_replay_after_write, is_consent_stale_err,
    load_app_operation_admin_view,
};
use super::reauth::{ConsentPayload, now_unix};
use super::service::{PluginService, run_app_read, run_blocking};
use super::staging::{
    PackageTrustSource, build_package_policy_for_source, gc_unreferenced_artifacts_with_store,
    map_signature_status_for_source, materialize_immutable_package_sync,
    read_staged_upload_for_actor_sync, signature_fingerprint,
    version_metadata_from_validated_source,
};
use super::task_ops::{PLUGIN_TASK_MAX_INTERVAL_SECS, PLUGIN_TASK_MIN_INTERVAL_SECS};
use super::types::{
    ExecuteInstallInput, GrantDiffView, InstallationPreparationView, OperationAdminView,
    PluginServiceError, PreparationImpactView, PrepareInstallInput, format_rfc3339,
    map_package_err,
};
use super::wasm_runner::compile_validated_package_components;
use crate::management::ApiState;

pub(crate) fn manifest_required_capabilities(manifest: &PluginManifest) -> Vec<String> {
    let mut caps = BTreeSet::new();
    for comp in &manifest.components {
        for p in &comp.permissions {
            caps.insert(p.clone());
        }
    }
    if let Some(ui) = &manifest.ui {
        for c in &ui.capabilities {
            caps.insert(c.clone());
        }
    }
    caps.into_iter().collect()
}

pub(super) fn grant_is_sensitive(capability: &str) -> bool {
    capability == "command:downloader.delete-files"
        || capability.starts_with("hooks:")
        || capability.starts_with("http")
}

pub(crate) fn validate_grants_within_manifest(
    grants: &[PluginGrant],
    allowed_caps: &[String],
) -> Result<(), PluginServiceError> {
    let allowed: BTreeSet<&str> = allowed_caps.iter().map(String::as_str).collect();
    for g in grants {
        if !allowed.contains(g.capability.as_str()) {
            return Err(PluginServiceError::invalid(
                "plugin.scope_invalid",
                format!("capability `{}` is not declared in manifest", g.capability),
            ));
        }
    }
    Ok(())
}

pub(super) fn validate_grant_targets<L: super::config_ops::ConfigObjectLookup>(
    lookup: &L,
    grants: &[PluginGrant],
) -> Result<(), PluginServiceError> {
    let invalid = |msg: String| PluginServiceError::invalid("plugin.scope_invalid", msg);
    for g in grants {
        match &g.scope {
            PluginGrantScope::Site(sid) if !lookup.site_exists(*sid)? => {
                return Err(invalid(format!("granted site `{sid}` does not exist")));
            }
            PluginGrantScope::Object { kind, id } if kind.trim() == "site" => {
                let sid = super::ports::parse_site_scope_id(id)
                    .ok_or_else(|| invalid(format!("invalid site grant scope id `{id}`")))?;
                if !lookup.site_exists(sid)? {
                    return Err(invalid(format!("granted site `{sid}` does not exist")));
                }
            }
            PluginGrantScope::Object { kind, id } if kind.trim() == "downloader" => {
                let did = super::ports::parse_downloader_scope_id(id)
                    .ok_or_else(|| invalid(format!("invalid downloader grant scope id `{id}`")))?;
                if !lookup.downloader_exists(did)? {
                    return Err(invalid(format!(
                        "granted downloader `{did}` does not exist"
                    )));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

pub(super) fn grant_signed_ui_trust_in_app(
    app: &store::App<'_>,
    actor_user_id: domain::UserId,
    record: &PluginRecord,
    version_meta: &PluginVersionMetadata,
    validated: &plugin_package::ValidatedPackage,
    now: i64,
    action_path: &str,
) -> Result<(), PluginServiceError> {
    if !matches!(
        version_meta.signature_status.as_str(),
        "signed" | "repository" | "local"
    ) || validated.manifest.ui.is_none()
    {
        return Ok(());
    }
    let Some(ui_bundle) = validated.ui.as_ref() else {
        return Ok(());
    };
    let manifest_bytes = serde_json::to_vec(&ui_bundle.asset_manifest)
        .map_err(|e| PluginServiceError::Io(e.to_string()))?;
    let bundle_sha256 = super::staging::hex_lower(&Sha256::digest(&manifest_bytes));
    let existing = app.get_ui_trust(&record.plugin_id, &record.package_hash)?;
    if existing.as_ref().is_some_and(|r| r.revoked_at.is_none()) {
        return Ok(());
    }
    let expected_revision = existing.map_or(0, |r| r.revision);
    app.grant_ui_trust(&GrantPluginUiTrust {
        plugin_id: record.plugin_id.clone(),
        package_sha256: record.package_hash.clone(),
        bundle_sha256,
        granted_by_user_id: actor_user_id.to_string(),
        granted_at: format_rfc3339(now),
        expected_revision,
    })?;
    let _ = app.append_plugin_audit(&RecordPluginAudit {
        plugin_id: record.plugin_id.clone(),
        generation: Some(record.generation),
        action: "ui_trust.grant".into(),
        method: "POST".into(),
        path: action_path.into(),
        cause_id: format!("ui-trust:signed-install:{}", record.plugin_id),
        state: PluginOperationState::Succeeded,
        phase: "granted".into(),
        effect: PluginEffectObservation::Confirmed,
    })?;
    Ok(())
}

pub(super) fn seed_manifest_task_bindings_in_app(
    app: &store::App<'_>,
    plugin: &PluginRecord,
    manifest: &PluginManifest,
) -> Result<(), PluginServiceError> {
    for comp in &manifest.components {
        for task in &comp.tasks {
            if app
                .get_plugin_task_binding(&plugin.plugin_id, &task.id)?
                .is_none()
            {
                let secs = task
                    .schedule
                    .seconds
                    .clamp(PLUGIN_TASK_MIN_INTERVAL_SECS, PLUGIN_TASK_MAX_INTERVAL_SECS);
                app.save_plugin_task_binding(
                    plugin,
                    &task.id,
                    0,
                    &PluginTaskDefinition {
                        enabled: false,
                        interval_secs: Some(secs),
                        public_config: serde_json::json!({}),
                    },
                )?;
            }
        }
    }
    Ok(())
}

impl PluginService {
    pub async fn prepare_install(
        &self,
        state: &ApiState,
        input: PrepareInstallInput,
    ) -> Result<OperationAdminView, PluginServiceError> {
        if let Some(replayed) = check_install_replay(
            state,
            input.actor_user_id,
            &input.idempotency_key,
            &input.request,
            "install-prepare",
        )
        .await?
        {
            return Ok(replayed);
        }
        super::service::require_foreground_write_admitted(state)?;

        let (upload_id, repo_staged_id, expected_ver) =
            resolve_install_upload_source(state, &input).await?;
        let res = match validate_and_compile_install(
            self,
            state,
            input.actor_user_id,
            upload_id,
            input.plugin_id.clone(),
            expected_ver,
        )
        .await
        {
            Ok((validated, trust_source)) => {
                let prep_view = build_install_prep_view(
                    self,
                    input.actor_user_id,
                    upload_id,
                    &validated,
                    trust_source,
                );
                persist_prepare_install_op(state, &input, &prep_view).await
            }
            Err(err) => Err(err),
        };
        if res.is_err() {
            super::repositories::cleanup_staged_upload(
                state.store.data_dir().to_path_buf(),
                repo_staged_id,
            )
            .await;
        }
        res
    }

    pub async fn execute_install(
        &self,
        state: &ApiState,
        input: ExecuteInstallInput,
    ) -> Result<OperationAdminView, PluginServiceError> {
        if let Some(replayed) = check_install_replay(
            state,
            input.actor_user_id,
            &input.idempotency_key,
            &input.request,
            "install",
        )
        .await?
        {
            return Ok(replayed);
        }
        super::service::require_foreground_write_admitted(state)?;
        if input.expected_revision != 0 {
            return Err(PluginServiceError::conflict(
                "plugin.revision_conflict",
                "install requires expected_revision 0",
            ));
        }

        let g_check = input.grants.clone();
        run_app_read(state, move |store| validate_grant_targets(store, &g_check)).await?;

        let payload = match peek_install_consent(self, state, &input).await? {
            Ok(p) => p,
            Err(replayed) => return Ok(replayed),
        };
        let ConsentPayload::Install {
            plugin_id,
            version,
            package_hash,
            upload_id,
            ..
        } = payload
        else {
            return Err(PluginServiceError::conflict(
                "plugin.consent_stale",
                "consent_token is not for installation",
            ));
        };

        let pin = self.staging_pins().pin(&package_hash);
        let (claim, active_op_guard) = match begin_and_claim_install(
            self,
            state,
            &input,
            plugin_id,
            version,
            package_hash.clone(),
            upload_id,
        )
        .await
        {
            Ok(OpBegin::Replayed(view)) => return Ok(*view),
            Ok(OpBegin::Proceed(pair)) => pair,
            Err(err) => {
                drop(pin);
                return maybe_replay_install_after_err(state, &input, err).await;
            }
        };

        let host = self
            .wasm_host()
            .map_err(|e| PluginServiceError::invalid("plugin.invalid_component", e.to_string()))?
            .clone();
        run_install_blocking(
            state.clone(),
            host,
            claim,
            active_op_guard,
            pin,
            input.actor_user_id,
            upload_id,
            package_hash,
            input.grants,
            input.trust_ui,
        )
        .await
    }
}

async fn maybe_replay_install_after_err(
    state: &ApiState,
    input: &ExecuteInstallInput,
    err: PluginServiceError,
) -> Result<OperationAdminView, PluginServiceError> {
    let replayable = is_consent_stale_err(&err)
        || matches!(
            err,
            PluginServiceError::Conflict { .. } | PluginServiceError::Store(_)
        );
    if replayable
        && let Some(replayed) = check_install_replay_after_write(
            state,
            input.actor_user_id,
            &input.idempotency_key,
            &input.request,
            "install",
        )
        .await?
    {
        return Ok(replayed);
    }
    Err(err)
}

#[allow(clippy::too_many_arguments)]
async fn run_install_blocking(
    s: ApiState,
    host: plugin_host::PluginHost,
    mut claim: store::plugins::PluginCommandClaim,
    active_op_guard: Option<super::service::ActiveStagedOpGuard>,
    pin: super::staging::StagingPinGuard,
    actor: domain::UserId,
    upload_id: Uuid,
    expected_hash: String,
    grants: Vec<PluginGrant>,
    trust_ui: bool,
) -> Result<OperationAdminView, PluginServiceError> {
    let op_id = claim.operation_id();
    run_blocking(move || {
        let _guard = active_op_guard;
        let res = execute_staged_install_sync(
            &s,
            &host,
            &mut claim,
            Some(actor),
            upload_id,
            &expected_hash,
            &grants,
            trust_ui,
        );
        drop(pin);
        if res
            .as_ref()
            .is_err_and(|e| !super::recovery::is_transient_or_admission_err(e))
        {
            let _ = super::op_settlement::settle_failed_staged_operation_mode(
                &s,
                op_id,
                "install-failed",
                true,
            );
            let _ = gc_unreferenced_artifacts_with_store(&s.store, s.plugins.staging_pins());
        }
        res
    })
    .await
}

async fn peek_install_consent(
    service: &PluginService,
    state: &ApiState,
    input: &ExecuteInstallInput,
) -> Result<Result<ConsentPayload, OperationAdminView>, PluginServiceError> {
    let grants = input.grants.clone();
    match service.consent().peek(
        input.actor_user_id,
        Some(input.preparation_id),
        &input.consent_token,
        |p| match p {
            ConsentPayload::Install {
                allowed_capabilities,
                ..
            } => {
                validate_grants_within_manifest(&grants, allowed_capabilities)?;
                Ok(p.clone())
            }
            _ => Err(PluginServiceError::conflict(
                "plugin.consent_stale",
                "consent_token is not for installation",
            )),
        },
    ) {
        Ok(p) => Ok(Ok(p)),
        Err(err) => {
            if is_consent_stale_err(&err)
                && let Some(replayed) = check_install_replay_after_write(
                    state,
                    input.actor_user_id,
                    &input.idempotency_key,
                    &input.request,
                    "install",
                )
                .await?
            {
                return Ok(Err(replayed));
            }
            Err(err)
        }
    }
}

async fn resolve_install_upload_source(
    state: &ApiState,
    input: &PrepareInstallInput,
) -> Result<(Uuid, Option<Uuid>, Option<String>), PluginServiceError> {
    if input.repo_id.is_some() && input.upload_id.is_some() {
        return Err(PluginServiceError::invalid(
            "plugin.invalid_input",
            "specify at most one of upload_id or repo_id",
        ));
    }
    if let Some(raw_repo_id) = input.repo_id.as_deref() {
        let repo_id = raw_repo_id.trim();
        if repo_id.is_empty() {
            return Err(PluginServiceError::invalid(
                "plugin.invalid_input",
                "repo_id must not be empty",
            ));
        }
        let pid = input.plugin_id.as_deref().unwrap_or("");
        let staged = super::repositories::download_and_stage_from_repo(
            state,
            input.actor_user_id,
            repo_id,
            pid,
            input.version.as_deref(),
        )
        .await?;
        return Ok((
            staged.upload_id,
            Some(staged.upload_id),
            Some(staged.version),
        ));
    }
    let uid = input.upload_id.ok_or_else(|| {
        PluginServiceError::invalid("plugin.invalid_input", "upload_id is required")
    })?;
    Ok((uid, None, input.version.clone()))
}

async fn validate_and_compile_install(
    service: &PluginService,
    state: &ApiState,
    actor_user_id: domain::UserId,
    upload_id: Uuid,
    expected_pid: Option<String>,
    expected_ver: Option<String>,
) -> Result<(plugin_package::ValidatedPackage, PackageTrustSource), PluginServiceError> {
    let s = state.clone();
    let host = service
        .wasm_host()
        .map_err(|e| PluginServiceError::invalid("plugin.invalid_component", e.to_string()))?
        .clone();
    run_blocking(move || {
        let (pkg_bytes, sig_text, meta) =
            read_staged_upload_for_actor_sync(s.store.data_dir(), upload_id, Some(actor_user_id))?;
        let source = meta.trust_source();
        let policy = build_package_policy_for_source(&s.store, sig_text, source)?;
        let pkg = validate_cmplugin_bytes(&pkg_bytes, &policy).map_err(map_package_err)?;
        if expected_pid
            .as_deref()
            .map(str::trim)
            .is_some_and(|id| !id.is_empty() && pkg.manifest.id != id)
            || expected_ver
                .as_deref()
                .map(str::trim)
                .is_some_and(|v| !v.is_empty() && pkg.manifest.version != v)
        {
            return Err(PluginServiceError::invalid(
                "plugin.invalid_package",
                "package manifest id/version mismatch",
            ));
        }
        compile_validated_package_components(&host, &pkg)
            .map_err(|e| PluginServiceError::invalid("plugin.invalid_component", e.to_string()))?;
        Ok((pkg, source))
    })
    .await
}

async fn persist_prepare_install_op(
    state: &ApiState,
    input: &PrepareInstallInput,
    prep_view: &InstallationPreparationView,
) -> Result<OperationAdminView, PluginServiceError> {
    let result_json =
        serde_json::to_value(prep_view).map_err(|e| PluginServiceError::Io(e.to_string()))?;
    let plugin_id = prep_view.plugin_id.clone();
    let pkg_hash = prep_view.package_hash.clone();
    let version_str = prep_view.version.clone();
    let actor = input.actor_user_id;
    let idem = input.idempotency_key.clone();
    let req = input.request.clone();
    run_app_write_tx(state, move |app| {
        let accepted = app.begin_staged_plugin_operation(&AcceptStagedPluginOperation {
            subject: PluginSubject::User(actor),
            idempotency_key: idem,
            request: req,
            op_kind: StagedPluginOpKind::InstallPrepare,
            expected_revision: 0,
            intent: StagedPluginIntent {
                target_plugin_id: plugin_id.clone(),
                package_hash: Some(pkg_hash),
                version: Some(version_str),
                artifact_path: None,
                state_policy: None,
                target_config_digest: None,
                grants: Vec::new(),
            },
            cause: PluginCommandCause::root(format!("install-prepare:{plugin_id}")),
        })?;
        if accepted.replayed {
            return load_app_operation_admin_view(app, accepted.operation.operation_id);
        }
        let claim = app.claim_staged_plugin_operation(
            accepted.operation.operation_id,
            accepted.operation.revision,
            0,
            now_unix(),
        )?;
        app.complete_staged_plugin_operation(
            &claim,
            PluginOperationState::Succeeded,
            "prepared",
            Some(&result_json),
            None,
            now_unix(),
        )?;
        load_app_operation_admin_view(app, accepted.operation.operation_id)
    })
    .await
}

fn build_install_prep_view(
    service: &PluginService,
    actor_user_id: domain::UserId,
    upload_id: Uuid,
    validated: &plugin_package::ValidatedPackage,
    source: PackageTrustSource,
) -> InstallationPreparationView {
    let plugin_id = validated.manifest.id.clone();
    let pkg_hash = validated.package_sha256_hex.clone();
    let version_str = validated.manifest.version.clone();
    let required_caps = manifest_required_capabilities(&validated.manifest);
    let suggested_grants: Vec<PluginGrant> = required_caps
        .iter()
        .map(|cap| PluginGrant {
            capability: cap.clone(),
            scope: PluginGrantScope::Global,
            sensitive: grant_is_sensitive(cap),
        })
        .collect();
    let (sig_status, signing_key_id) =
        map_signature_status_for_source(&validated.signature.status, source);
    let fingerprint = signature_fingerprint(&validated.signature.status);
    let preparation_id = Uuid::new_v4();
    let (consent_token, expires_at) = service.consent().mint(
        actor_user_id,
        preparation_id,
        ConsentPayload::Install {
            plugin_id: plugin_id.clone(),
            version: version_str.clone(),
            package_hash: pkg_hash.clone(),
            upload_id,
            allowed_capabilities: required_caps.clone(),
        },
    );
    InstallationPreparationView {
        preparation_id,
        plugin_id: plugin_id.clone(),
        version: version_str.clone(),
        package_hash: pkg_hash,
        base_revision: 0,
        signature_status: sig_status.to_string(),
        signing_key_id,
        fingerprint,
        required_capabilities: required_caps.clone(),
        grant_diff: GrantDiffView {
            added: suggested_grants,
            kept: Vec::new(),
            removed: Vec::new(),
            required: required_caps,
        },
        config_schema: validated.config_schema.root_json().clone(),
        config_schema_revision: validated.config_schema.schema_revision().to_string(),
        state_schema: validated.state_schema,
        impact: PreparationImpactView {
            summary: format!("Install {plugin_id} {version_str}"),
            requires_drain: false,
            requires_reauth: false,
            resets_state: false,
        },
        consent_token,
        expires_at,
    }
}

async fn begin_and_claim_install(
    service: &PluginService,
    state: &ApiState,
    input: &ExecuteInstallInput,
    pid: String,
    ver: String,
    pkg_hash: String,
    upload_id: Uuid,
) -> Result<
    OpBegin<(
        store::plugins::PluginCommandClaim,
        Option<super::service::ActiveStagedOpGuard>,
    )>,
    PluginServiceError,
> {
    let (actor, prep_id) = (input.actor_user_id, input.preparation_id);
    let consent_tok = input.consent_token.clone();
    let consent = service.consent().clone();
    let idem = input.idempotency_key.clone();
    let req = input.request.clone();
    let grants_for_op = input.grants.clone();
    let grants_for_check = input.grants.clone();
    let st_guard = state.clone();
    run_app_write_tx(state, move |app| {
        let accepted = app.begin_staged_plugin_operation(&AcceptStagedPluginOperation {
            subject: PluginSubject::User(actor),
            idempotency_key: idem,
            request: req,
            op_kind: StagedPluginOpKind::Install,
            expected_revision: 0,
            intent: StagedPluginIntent {
                target_plugin_id: pid.clone(),
                package_hash: Some(pkg_hash.clone()),
                version: Some(ver),
                artifact_path: Some(format!("plugins/uploads/{upload_id}/package.cmplugin")),
                state_policy: None,
                target_config_digest: None,
                grants: grants_for_op,
            },
            cause: PluginCommandCause::root(format!("install:{pid}")),
        })?;
        if accepted.replayed {
            return Ok(OpBegin::Replayed(Box::new(load_app_operation_admin_view(
                app,
                accepted.operation.operation_id,
            )?)));
        }
        validate_grant_targets(app, &grants_for_check)?;
        let claim = app.claim_staged_plugin_operation(
            accepted.operation.operation_id,
            accepted.operation.revision,
            0,
            now_unix(),
        )?;
        let _ = consent.peek_consume(actor, Some(prep_id), &consent_tok, |p| match p {
            ConsentPayload::Install {
                plugin_id: cp,
                package_hash: ch,
                allowed_capabilities,
                ..
            } if cp == &pid && ch == &pkg_hash => {
                validate_grants_within_manifest(&grants_for_check, allowed_capabilities)
            }
            _ => Err(PluginServiceError::conflict(
                "plugin.consent_stale",
                "consent_token is not for installation",
            )),
        })?;
        let guard = st_guard.plugins.try_acquire_staged_op(claim.operation_id());
        Ok(OpBegin::Proceed((claim, guard)))
    })
    .await
}

#[allow(clippy::too_many_arguments)]
fn execute_staged_install_sync(
    s: &ApiState,
    host: &plugin_host::PluginHost,
    claim: &mut store::plugins::PluginCommandClaim,
    expected_actor: Option<domain::UserId>,
    upload_id: Uuid,
    expected_hash: &str,
    grants_exec: &[PluginGrant],
    trust_ui: bool,
) -> Result<OperationAdminView, PluginServiceError> {
    let op_id = claim.operation_id();
    let (pkg_bytes, sig_text, meta) =
        read_staged_upload_for_actor_sync(s.store.data_dir(), upload_id, expected_actor)?;
    if meta.package_hash != expected_hash {
        return Err(PluginServiceError::conflict(
            "plugin.package_conflict",
            "staged upload hash mismatch",
        ));
    }
    let source = meta.trust_source();
    let policy = build_package_policy_for_source(&s.store, sig_text.clone(), source)?;
    let validated = validate_cmplugin_bytes(&pkg_bytes, &policy).map_err(map_package_err)?;
    if validated.package_sha256_hex != expected_hash {
        return Err(PluginServiceError::conflict(
            "plugin.package_conflict",
            "package sha256 mismatch",
        ));
    }
    compile_validated_package_components(host, &validated)
        .map_err(|e| PluginServiceError::invalid("plugin.invalid_component", e.to_string()))?;
    let saved_phase_claim = claim.clone();
    if let Err(err) = super::service::run_foreground_app_tx(s, true, |app| {
        Ok(app.advance_staged_plugin_phase(claim, "staging", None, now_unix())?)
    }) {
        *claim = saved_phase_claim;
        return Err(err);
    }
    let artifact_rel = materialize_immutable_package_sync(
        s.store.data_dir(),
        &pkg_bytes,
        sig_text.as_deref(),
        &validated,
    )?;
    let version_meta = version_metadata_from_validated_source(&validated, artifact_rel, source);
    let saved_claim = claim.clone();
    let committed = super::service::run_foreground_app_tx(s, true, |app| {
        validate_grant_targets(app, grants_exec)?;
        let now = now_unix();
        let record = app.register_staged_plugin_version(claim, &version_meta, grants_exec, now)?;
        seed_manifest_task_bindings_in_app(app, &record, &validated.manifest)?;
        if trust_ui && let Some(actor) = expected_actor {
            grant_signed_ui_trust_in_app(
                app,
                actor,
                &record,
                &version_meta,
                &validated,
                now,
                "/plugin-installations",
            )?;
        }
        let result = serde_json::json!({
            "plugin_id": record.plugin_id, "package_hash": record.package_hash,
            "version": version_meta.version, "lifecycle": record.lifecycle,
        });
        app.complete_staged_plugin_operation(
            claim,
            PluginOperationState::Succeeded,
            "installed",
            Some(&result),
            None,
            now,
        )?;
        let view = load_app_operation_admin_view(app, op_id)?;
        Ok((view, record.plugin_id, record.generation))
    });
    match committed {
        Ok((view, pid, installed_gen)) => {
            s.plugins
                .in_flight()
                .close_dispatch(&pid, installed_gen.saturating_add(1));
            Ok(view)
        }
        Err(err) => {
            *claim = saved_claim;
            Err(err)
        }
    }
}
