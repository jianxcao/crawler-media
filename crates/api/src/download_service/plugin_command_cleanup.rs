use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use serde_json::{Value, json};
use store::Db;
use store::download_operations::{
    BoostTaskFactRecord, BoostTaskState, CleanupAdmission, CleanupReceiptOrigin,
    CleanupSettleReceiptInput, PrepareBoostCleanupPlanInput, PrepareReceiptMeta,
};
use store::plugins::{PluginCommandClaim, PluginCommandTarget, PluginGrantScope, PluginSubject};
use uuid::Uuid;

use super::plugin_command_binding::{
    parse_prepare_bound_target, resolve_bound_task_fact, unwrap_host_bound_payload,
};
pub(crate) use super::plugin_command_cleanup_auto::{
    auto_cleanup_retained_task, precheck_auto_cleanup_prerequisites,
};
use super::plugin_command_cleanup_exec::{ensure_cleanup_claim, run_host_fs_deletions};
use super::plugin_command_cleanup_identity::{
    VerifiedCleanup, build_cleanup_plan_json, verified_cleanup,
};
pub(crate) use super::plugin_command_cleanup_reconcile::reconcile_auto_cleanup_receipts;
use super::plugin_command_delete::has_pending_delete_intent;
use super::plugin_command_ops::{
    AdminDeleteFilesPayload, AdminPrepareCleanupPayload, check_protection_eligible,
    collect_prepare_cleanup_items, extend_sibling_paths_from_live_downloaders,
    find_task_for_plugin, parse_opt_dl_scope_checked, sanitize_phase, sibling_paths_for,
};
use crate::management::ApiState;
use crate::plugins::boost::{
    compute_plan_digest, expand_path_set_off_lock, expand_protection_sets_off_lock,
    extract_plan_paths,
};
use crate::plugins::command_targets::grant_scopes_cover_downloader;
use crate::plugins::{ExternalEffectStep, PluginEffectContext};

fn reusable_prepared_plan(tf: &BoostTaskFactRecord, now: i64) -> Option<&str> {
    if tf.state != BoostTaskState::CleanupPlanned
        || tf.cleanup_plan_expires_at.is_none_or(|exp| exp < now)
        || tf.cleanup_progress_json.is_some()
    {
        return None;
    }
    let handle = tf.cleanup_plan_handle.as_deref()?.trim();
    (!handle.is_empty()).then_some(handle)
}

fn resolve_prepare_cleanup_target(
    state: &ApiState,
    plugin_id: &str,
    targets: &[PluginGrantScope],
    inner: &[u8],
    is_bound: bool,
    req: &AdminPrepareCleanupPayload,
) -> Result<(BoostTaskFactRecord, Option<i64>), ExternalEffectStep> {
    if is_bound {
        let Ok(val) = serde_json::from_slice::<Value>(inner) else {
            return Err(reject("invalid-payload"));
        };
        let bound = parse_prepare_bound_target(&val).map_err(|e| reject(e.as_effect_phase()))?;
        if !grant_scopes_cover_downloader(targets, bound.downloader_id()) {
            return Err(reject("target-mismatch"));
        }
        let tf = resolve_bound_task_fact(&state.store, plugin_id, &bound)
            .map_err(|e| reject(e.as_effect_phase()))?;
        Ok((tf, Some(bound.expected_revision())))
    } else {
        let dl_opt = parse_opt_dl_scope_checked(req.downloader_id.as_deref(), targets)?;
        let (target_tid, expected_rev_opt) = collect_prepare_cleanup_items(req).map_err(reject)?;
        let Ok(Some(tf)) = find_task_for_plugin(&state.store, plugin_id, Some(&target_tid), dl_opt)
        else {
            return Err(reject("task-not-found"));
        };
        Ok((tf, expected_rev_opt))
    }
}

fn validate_prepare_cleanup_inputs(
    state: &ApiState,
    targets: &[PluginGrantScope],
    tf: &BoostTaskFactRecord,
    now: i64,
    admission: CleanupAdmission,
) -> Result<(Vec<String>, VerifiedCleanup), ExternalEffectStep> {
    if !grant_scopes_cover_downloader(targets, tf.downloader_id) {
        return Err(reject("target-mismatch"));
    }
    if has_pending_delete_intent(tf) {
        return Err(reject("pending-delete-intent"));
    }
    if admission == CleanupAdmission::Automatic && tf.cleanup_reconfirm_required {
        return Err(reject("cleanup-reconfirm-required"));
    }
    let Ok((protections, sibling_paths, protected_roots, dl_row)) =
        read_protection_context(state, tf)
    else {
        return Err(ExternalEffectStep::Failed {
            phase: "read-protection-failed".into(),
        });
    };
    let paths = extract_plan_paths(tf);
    if paths.is_empty() || paths.iter().any(|p| p.trim().is_empty()) {
        return Err(reject("manual-cleanup-required"));
    }
    if protected_roots.overlaps(&paths) {
        return Err(reject("protection-denied:shared-path"));
    }
    if let Err(phase) =
        check_protection_eligible(tf, &paths, &protections, &sibling_paths, now, false)
    {
        return Err(reject(phase));
    }
    let checked = verified_cleanup(state, tf, &paths, dl_row.as_ref()).map_err(reject)?;
    Ok((paths, checked))
}

fn prepare_cleanup_response(
    result: Result<(BoostTaskFactRecord, Option<Value>), store::StoreError>,
    plan_handle: &str,
    paths: &[String],
) -> ExternalEffectStep {
    match result {
        Ok((row, Some(val))) => ExternalEffectStep::Succeeded {
            result: Some(serde_json::to_vec(&val).unwrap_or_else(|_| {
                json!({
                    "plan_handle": plan_handle,
                    "task_id": row.task_fact_id,
                    "revision": row.revision,
                    "expires_at": row.cleanup_plan_expires_at,
                    "paths": paths,
                })
                .to_string()
                .into_bytes()
            })),
        },
        Ok((row, None)) => ExternalEffectStep::Succeeded {
            result: serde_json::to_vec(&json!({
                "plan_handle": plan_handle,
                "task_id": row.task_fact_id,
                "revision": row.revision,
                "expires_at": row.cleanup_plan_expires_at,
                "paths": paths,
            }))
            .ok(),
        },
        Err(err) => ExternalEffectStep::Rejected {
            phase: sanitize_phase("prepare-cleanup-rejected", err),
        },
    }
}

pub(super) fn execute_prepare_cleanup(
    state: &ApiState,
    ctx: Option<&PluginEffectContext<'_>>,
    plugin_id: &str,
    targets: &[PluginGrantScope],
    raw: &[u8],
    now: i64,
    admission: CleanupAdmission,
) -> ExternalEffectStep {
    let (inner, is_bound) = unwrap_host_bound_payload(raw);
    let Ok(req) = serde_json::from_slice::<AdminPrepareCleanupPayload>(inner) else {
        return reject("invalid-payload");
    };
    let (tf, expected_rev_opt) =
        match resolve_prepare_cleanup_target(state, plugin_id, targets, inner, is_bound, &req) {
            Ok(pair) => pair,
            Err(step) => return step,
        };
    let (paths, checked) =
        match validate_prepare_cleanup_inputs(state, targets, &tf, now, admission) {
            Ok(pair) => pair,
            Err(step) => return step,
        };
    let paths_json = serde_json::to_string(&paths).unwrap_or_else(|_| "[]".into());
    let op_id_owned = ctx.map(|c| c.operation_id.to_string());
    let receipt_meta = ctx
        .zip(op_id_owned.as_deref())
        .map(|(c, op_id)| PrepareReceiptMeta {
            operation_id: op_id,
            attempt: c.attempt,
            origin: CleanupReceiptOrigin::Manual,
            paths_json: &paths_json,
        });
    if is_bound
        && expected_rev_opt.is_none_or(|exp| exp == tf.revision)
        && let Some(plan_handle) = reusable_prepared_plan(&tf, now)
    {
        let res = state.store.record_reused_prepare_cleanup_receipt(
            &tf.task_fact_id,
            tf.revision,
            plan_handle,
            now,
            receipt_meta.as_ref(),
        );
        return prepare_cleanup_response(res, plan_handle, &paths);
    }
    let plan_handle = Uuid::new_v4().to_string();
    let ttl_secs = req.ttl_secs.unwrap_or(600).clamp(1, 600);
    let reason = req.reason.unwrap_or_else(|| "boost-cleanup".into());
    let plan_json = build_cleanup_plan_json(&tf, &checked, &paths, reason);
    let res = state.store.prepare_boost_cleanup_plan_with_receipt(
        &PrepareBoostCleanupPlanInput {
            task_fact_id: tf.task_fact_id.clone(),
            expected_revision: expected_rev_opt.unwrap_or(tf.revision),
            cleanup_plan_handle: plan_handle.clone(),
            cleanup_plan_json: plan_json,
            ttl_secs,
            now_utc: now,
        },
        admission,
        receipt_meta.as_ref(),
    );
    prepare_cleanup_response(res, &plan_handle, &paths)
}

fn read_protection_context(
    state: &ApiState,
    tf: &BoostTaskFactRecord,
) -> Result<
    (
        store::download_operations::BoostProtectionSets,
        HashSet<String>,
        super::plugin_command_ops::ProtectedSiblingRoots,
        Option<store::DownloaderRow>,
    ),
    store::StoreError,
> {
    let task_fact_id = tf.task_fact_id.as_str();
    let downloader_id = tf.downloader_id;
    let (mut prot, (mut siblings, mut active), dl_row, all_dls) = state
        .store
        .with_read_snapshot(
            &[Db::Library, Db::App, Db::Subscribe],
            std::time::Duration::from_secs(2),
            || {
                let prot = state.store.load_boost_protection_sets()?;
                let sib = sibling_paths_for(&state.store, task_fact_id)?;
                let dl_row = state.store.get_downloader(downloader_id)?;
                let all_dls = state.store.list_downloaders()?;
                Ok((prot, sib, dl_row, all_dls))
            },
        )
        .and_then(|r| r)?;
    active.include_ordinary(&prot);
    let protected_roots = extend_sibling_paths_from_live_downloaders(
        state,
        &all_dls,
        std::slice::from_ref(tf),
        &active,
        &prot,
        None,
        &mut siblings,
    )
    .map_err(|e| store::StoreError::Protected(e.to_string()))?;
    expand_protection_sets_off_lock(&mut prot);
    expand_path_set_off_lock(&mut siblings);
    Ok((prot, siblings, protected_roots, dl_row))
}

fn reject(phase: &str) -> ExternalEffectStep {
    ExternalEffectStep::Rejected {
        phase: phase.into(),
    }
}

fn resolve_missing_parent_via_ancestor(parent: &Path) -> Result<PathBuf, &'static str> {
    let mut cur = parent;
    let mut tail = Vec::new();
    loop {
        match std::fs::symlink_metadata(cur) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let Some(Component::Normal(seg)) = cur.components().next_back() else {
                    return Err("manual-cleanup-required");
                };
                tail.push(seg.to_os_string());
                let Some(next) = cur.parent() else {
                    return Err("manual-cleanup-required");
                };
                cur = next;
            }
            Ok(_) => {
                let Ok(mut canon_anc) = std::fs::canonicalize(cur) else {
                    return Err("manual-cleanup-required");
                };
                if !canon_anc.is_dir() {
                    return Err("manual-cleanup-required");
                }
                for seg in tail.into_iter().rev() {
                    canon_anc.push(seg);
                }
                return Ok(canon_anc);
            }
            Err(_) => return Err("manual-cleanup-required"),
        }
    }
}

pub(super) fn validate_path_inside_roots(
    path: &Path,
    roots: &[PathBuf],
) -> Result<(PathBuf, PathBuf), &'static str> {
    if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err("path-traversal-rejected");
    }
    let Some(name) = path.file_name() else {
        return Err("invalid-path-parent");
    };
    let Some(parent) = path.parent() else {
        return Err("invalid-path-parent");
    };
    let canon_parent = match std::fs::canonicalize(parent) {
        Ok(cp) => cp,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            resolve_missing_parent_via_ancestor(parent)?
        }
        Err(_) => return Err("manual-cleanup-required"),
    };
    let matching_root = roots
        .iter()
        .find(|root| canon_parent.starts_with(root))
        .ok_or("path-outside-allowed-roots")?;
    Ok((canon_parent.join(name), matching_root.clone()))
}

// A second mapping may own a nested directory even if our file
// was mapped through its parent. Never prune another mount point.
pub(super) fn prune_empty_parents(start: &Path, root: &Path, boundaries: &HashSet<PathBuf>) {
    let mut cur = start;
    while cur != root && cur.starts_with(root) && !boundaries.contains(cur) {
        if std::fs::remove_dir(cur).is_err() {
            break;
        }
        let Some(parent) = cur.parent() else {
            break;
        };
        cur = parent;
    }
}

fn verify_delete_files_token(
    state: &ApiState,
    ctx: &PluginEffectContext<'_>,
    plugin_id: &str,
    tf: &BoostTaskFactRecord,
    plan_handle: &str,
    expected_rev: i64,
    consume: bool,
) -> Result<(), ExternalEffectStep> {
    let PluginSubject::User(actor_user_id) = ctx.subject else {
        return Err(ExternalEffectStep::Rejected {
            phase: "confirmation-token-actor-required".into(),
        });
    };
    let Ok(Some(plugin)) = state.store.get_plugin(plugin_id) else {
        return Err(ExternalEffectStep::Rejected {
            phase: "plugin-missing".into(),
        });
    };
    let Ok(auth) = state.store.issue_plugin_state_authority(&plugin, None) else {
        return Err(ExternalEffectStep::Rejected {
            phase: "authority-rejected".into(),
        });
    };
    if state
        .store
        .authorize_plugin_command(
            &auth,
            "downloader.delete-files",
            &[PluginCommandTarget::Downloader(tf.downloader_id)],
        )
        .is_err()
    {
        return Err(ExternalEffectStep::Rejected {
            phase: "authority-rejected".into(),
        });
    }
    let digest = compute_plan_digest(tf.cleanup_plan_json.as_deref().unwrap_or("{}"));
    if let Err(err) = state.plugins.cleanup_tokens().verify_for_operation(
        ctx.operation_id.as_uuid(),
        *actor_user_id,
        &plugin.plugin_id,
        &plugin.package_hash,
        plugin.generation,
        plan_handle,
        expected_rev,
        &digest,
        consume,
    ) {
        let phase = match err {
            crate::plugins::PluginServiceError::Forbidden {
                code: "plugin.cleanup_reconfirm_required",
                ..
            } => "confirmation-reconfirm-required".into(),
            other => sanitize_phase("confirmation-token-rejected", other),
        };
        return Err(ExternalEffectStep::Rejected { phase });
    }
    Ok(())
}

pub(super) fn execute_delete_files(
    state: &ApiState,
    ctx: &PluginEffectContext<'_>,
    plugin_id: &str,
    raw: &[u8],
    claim: Option<&PluginCommandClaim>,
) -> ExternalEffectStep {
    let is_unconfirmed_task =
        matches!(ctx.subject, PluginSubject::Task { .. }) && ctx.canonical_method == "GUEST-CMD";
    let admission = if is_unconfirmed_task {
        CleanupAdmission::Automatic
    } else {
        CleanupAdmission::ManualPreview
    };
    execute_delete_files_inner(
        state,
        ctx,
        plugin_id,
        raw,
        !is_unconfirmed_task,
        CleanupReceiptOrigin::Manual,
        admission,
        claim,
    )
}

fn plugin_live_for_cleanup(
    store: &store::Store,
    plugin_id: &str,
    expected_gen: Option<i64>,
) -> bool {
    store.get_plugin(plugin_id).ok().flatten().is_some_and(|p| {
        p.lifecycle == store::plugins::PluginLifecycle::Enabled
            && p.desired_enabled
            && expected_gen.is_none_or(|g| g == p.generation)
    })
}

fn load_and_validate_delete_plan(
    state: &ApiState,
    ctx: &PluginEffectContext<'_>,
    plugin_id: &str,
    raw: &[u8],
    require_confirmation_token: bool,
    admission: CleanupAdmission,
) -> Result<(String, BoostTaskFactRecord, i64, CleanupAdmission), ExternalEffectStep> {
    let Ok(req) = serde_json::from_slice::<AdminDeleteFilesPayload>(raw) else {
        return Err(reject("invalid-payload"));
    };
    let plan_handle = req.host_file_plan_handle.trim().to_string();
    let Ok(Some(tf)) = state.store.get_boost_task_fact_by_plan(&plan_handle) else {
        return Err(reject("cleanup-plan-missing"));
    };
    if tf.plugin_id != plugin_id {
        return Err(reject("foreign-task"));
    }
    if !grant_scopes_cover_downloader(ctx.targets, tf.downloader_id) {
        return Err(reject("target-mismatch"));
    }
    let expected_rev = req.revision.unwrap_or(tf.revision);
    if tf.state != BoostTaskState::CleanupPlanned
        || tf.revision != expected_rev
        || tf.cleanup_plan_expires_at.is_none_or(|e| e < ctx.now)
    {
        return Err(reject("cleanup-plan-expired-or-conflict"));
    }
    if require_confirmation_token {
        verify_delete_files_token(
            state,
            ctx,
            plugin_id,
            &tf,
            &plan_handle,
            expected_rev,
            false,
        )?;
    }
    let effective_admission = if require_confirmation_token {
        CleanupAdmission::ConfirmedManual
    } else {
        admission
    };
    if tf.cleanup_reconfirm_required && effective_admission != CleanupAdmission::ConfirmedManual {
        return Err(reject("cleanup-reconfirm-required"));
    }
    Ok((plan_handle, tf, expected_rev, effective_admission))
}

#[allow(clippy::too_many_arguments)]
fn preflight_delete_files_cleanup(
    state: &ApiState,
    ctx: &PluginEffectContext<'_>,
    plugin_id: &str,
    tf: &BoostTaskFactRecord,
    plan_handle: &str,
    expected_rev: i64,
    require_confirmation_token: bool,
    claim: Option<&PluginCommandClaim>,
) -> Result<VerifiedCleanup, ExternalEffectStep> {
    let Ok((protections, sibling_paths, protected_roots, dl_row)) =
        read_protection_context(state, tf)
    else {
        return Err(ExternalEffectStep::Failed {
            phase: "read-protection-failed".into(),
        });
    };
    ensure_cleanup_claim(state, claim, false)?;
    let paths = extract_plan_paths(tf);
    if paths.is_empty() || paths.iter().any(|p| p.trim().is_empty()) {
        return Err(reject("manual-cleanup-required"));
    }
    if protected_roots.overlaps(&paths) {
        return Err(reject("protection-denied:shared-path"));
    }
    if let Err(phase) =
        check_protection_eligible(tf, &paths, &protections, &sibling_paths, ctx.now, false)
    {
        return Err(reject(phase));
    }
    let checked = verified_cleanup(state, tf, &paths, dl_row.as_ref()).map_err(reject)?;
    if !plugin_live_for_cleanup(&state.store, plugin_id, ctx.generation) {
        return Err(reject("authority-rejected"));
    }
    if require_confirmation_token {
        verify_delete_files_token(state, ctx, plugin_id, tf, plan_handle, expected_rev, true)?;
    }
    Ok(checked)
}

#[allow(clippy::too_many_arguments)]
fn settle_delete_files_receipt(
    state: &ApiState,
    op_id_str: &str,
    attempt: i64,
    origin: CleanupReceiptOrigin,
    effective_admission: CleanupAdmission,
    plan_handle: &str,
    expected_rev: i64,
    checked: &VerifiedCleanup,
    deleted_paths: &[String],
    now: i64,
) -> ExternalEffectStep {
    let paths_json = serde_json::to_string(
        &checked
            .files
            .iter()
            .map(|f| f.canonical_path.as_str())
            .collect::<Vec<_>>(),
    )
    .unwrap_or_else(|_| "[]".into());
    let file_ids_json = serde_json::to_string(&checked.files).ok();
    match state.store.complete_boost_cleanup_with_receipt(
        plan_handle,
        expected_rev,
        now,
        &CleanupSettleReceiptInput {
            operation_id: op_id_str,
            attempt,
            origin,
            admission: effective_admission,
            deleted_paths,
            paths_json: &paths_json,
            file_identities_json: file_ids_json.as_deref(),
            proof: "host-fs-verified",
        },
    ) {
        Ok((_cleaned, result)) => ExternalEffectStep::Succeeded {
            result: serde_json::to_vec(&result).ok(),
        },
        Err(err) => ExternalEffectStep::Unknown {
            phase: sanitize_phase("cleanup-settlement-pending", err),
        },
    }
}

pub(super) fn execute_delete_files_inner(
    state: &ApiState,
    ctx: &PluginEffectContext<'_>,
    plugin_id: &str,
    raw: &[u8],
    require_confirmation_token: bool,
    origin: CleanupReceiptOrigin,
    admission: CleanupAdmission,
    claim: Option<&PluginCommandClaim>,
) -> ExternalEffectStep {
    let (plan_handle, tf, expected_rev, effective_admission) = match load_and_validate_delete_plan(
        state,
        ctx,
        plugin_id,
        raw,
        require_confirmation_token,
        admission,
    ) {
        Ok(vals) => vals,
        Err(step) => return step,
    };
    let checked = match preflight_delete_files_cleanup(
        state,
        ctx,
        plugin_id,
        &tf,
        &plan_handle,
        expected_rev,
        require_confirmation_token,
        claim,
    ) {
        Ok(checked) => checked,
        Err(step) => return step,
    };
    let op_id_str = ctx.operation_id.to_string();
    let deleted_paths = match run_host_fs_deletions(
        state,
        claim,
        &op_id_str,
        ctx.attempt,
        origin,
        effective_admission,
        &plan_handle,
        expected_rev,
        &tf.task_fact_id,
        tf.downloader_id,
        tf.retained_bytes,
        &checked,
        ctx.now,
    ) {
        Ok(paths) => paths,
        Err(step) => return step,
    };
    settle_delete_files_receipt(
        state,
        &op_id_str,
        ctx.attempt,
        origin,
        effective_admission,
        &plan_handle,
        expected_rev,
        &checked,
        &deleted_paths,
        ctx.now,
    )
}
