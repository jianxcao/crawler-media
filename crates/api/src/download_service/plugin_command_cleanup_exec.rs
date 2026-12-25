use std::collections::HashSet;
use std::path::{Path, PathBuf};

use store::download_operations::{
    CleanupAdmission, CleanupProgressWrite, CleanupReceiptOrigin, CleanupReceiptStage,
    check_delete_result_upper_bound,
};
use store::plugins::PluginCommandClaim;

use super::plugin_command_cleanup::{prune_empty_parents, validate_path_inside_roots};
use super::plugin_command_cleanup_identity::{
    CleanupProgressMeta, PlannedFileIdentity, VerifiedCleanup, build_cleanup_progress_json,
    verify_file_identity_before_delete,
};
use super::plugin_command_ops::sanitize_phase;
use super::task_delete_boost::{
    HostAbsenceProof, ObservedStorageRoot, verify_host_files_absent, verify_storage_roots,
};
use crate::management::ApiState;
use crate::plugins::ExternalEffectStep;

pub(super) fn ensure_cleanup_claim(
    state: &ApiState,
    claim: Option<&PluginCommandClaim>,
    started_unlink: bool,
) -> Result<(), ExternalEffectStep> {
    let Some(claim) = claim else {
        return Ok(());
    };
    if state.store.verify_plugin_command_claim(claim).is_err() {
        return Err(if started_unlink {
            ExternalEffectStep::Unknown {
                phase: "claim-lost".into(),
            }
        } else {
            ExternalEffectStep::Unknown {
                phase: "claim-cancelled".into(),
            }
        });
    }
    Ok(())
}

/// Perform final root/path/identity validation immediately followed by `remove_file`
/// with zero database or network waits in between. Returns `Ok(true)` if this call
/// unlinked the file, or `Ok(false)` if it was already absent on the verified root.
fn revalidate_and_remove_file(
    target: &Path,
    raw_path: &str,
    root: &ObservedStorageRoot,
    expected: &PlannedFileIdentity,
    prior_deleted: &HashSet<String>,
) -> Result<(bool, PathBuf), &'static str> {
    let roots = std::slice::from_ref(root);
    let (safe_target, canon_root) =
        validate_path_inside_roots(Path::new(raw_path), &[PathBuf::from(&root.canonical_path)])?;
    if safe_target != target {
        return Err("file-identity-mismatch");
    }
    verify_storage_roots(roots)?;
    match std::fs::symlink_metadata(target) {
        Ok(meta) => {
            verify_file_identity_before_delete(target, &meta, expected, prior_deleted)?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            verify_storage_roots(roots)?;
            return Ok((false, canon_root));
        }
        Err(_) => return Err("host-fs-stat-failed"),
    }
    std::fs::remove_file(target).map_err(|_| "host-fs-delete-failed")?;
    match std::fs::symlink_metadata(target) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            verify_storage_roots(roots)?;
            Ok((true, canon_root))
        }
        _ => Err("host-fs-delete-unverified"),
    }
}

fn close_entering_on_early_exit(
    state: &ApiState,
    entered: bool,
    started_unlink: bool,
    operation_id: &str,
    attempt: i64,
    now: i64,
    step: ExternalEffectStep,
) -> ExternalEffectStep {
    if !entered || started_unlink {
        return step;
    }
    let rec = match state.store.get_boost_cleanup_receipt(operation_id, attempt) {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            return ExternalEffectStep::Unknown {
                phase: "cleanup-no-effect-missing".into(),
            };
        }
        Err(err) => {
            return ExternalEffectStep::Unknown {
                phase: sanitize_phase("cleanup-no-effect-pending", err),
            };
        }
    };
    if let Err(err) = state.store.finish_cleanup_no_effect(&rec, now) {
        return ExternalEffectStep::Unknown {
            phase: sanitize_phase("cleanup-no-effect-pending", err),
        };
    }
    step
}

fn err_step(started: bool, reject_phase: Option<&str>, phase: String) -> ExternalEffectStep {
    if started {
        ExternalEffectStep::Unknown { phase }
    } else if let Some(rp) = reject_phase {
        ExternalEffectStep::Rejected { phase: rp.into() }
    } else {
        ExternalEffectStep::Failed { phase }
    }
}

fn inspect_target_before_intent(
    id: &PlannedFileIdentity,
    root: &ObservedStorageRoot,
    prior_deleted: &HashSet<String>,
    started_unlink: bool,
) -> Result<bool, ExternalEffectStep> {
    let target = Path::new(&id.canonical_path);
    let roots = std::slice::from_ref(root);
    let (safe_target, _) =
        validate_path_inside_roots(Path::new(&id.path), &[PathBuf::from(&root.canonical_path)])
            .map_err(|p| err_step(started_unlink, Some(p), p.into()))?;
    if safe_target != target {
        return Err(err_step(
            started_unlink,
            Some("file-identity-mismatch"),
            "file-identity-mismatch".into(),
        ));
    }
    verify_storage_roots(roots).map_err(|p| err_step(started_unlink, Some(p), p.into()))?;
    match std::fs::symlink_metadata(target) {
        Ok(meta) => {
            verify_file_identity_before_delete(target, &meta, id, prior_deleted)
                .map_err(|p| err_step(started_unlink, Some(p), p.into()))?;
            Ok(true)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            verify_storage_roots(roots).map_err(|p| err_step(started_unlink, Some(p), p.into()))?;
            Ok(false)
        }
        Err(err) => Err(err_step(
            started_unlink,
            None,
            sanitize_phase("host-fs-stat-failed", err),
        )),
    }
}

struct DeletionProgressWriter<'a> {
    state: &'a ApiState,
    operation_id: &'a str,
    attempt: i64,
    origin: CleanupReceiptOrigin,
    admission: CleanupAdmission,
    plan_handle: &'a str,
    expected_rev: i64,
    retained_bytes_before: i64,
    total_targets: usize,
    paths_json: &'a str,
    file_identities_json: Option<&'a str>,
    now: i64,
}

impl DeletionProgressWriter<'_> {
    fn persist(
        &self,
        status: &str,
        stage: CleanupReceiptStage,
        deleted: &[String],
        started: bool,
        absence_verified: bool,
    ) -> Result<(), ExternalEffectStep> {
        let meta = CleanupProgressMeta {
            operation_id: self.operation_id,
            attempt: self.attempt,
            plan_handle: self.plan_handle,
            plan_revision: self.expected_rev,
            started,
            absence_verified,
            reconfirm_required: false,
        };
        let progress = build_cleanup_progress_json(status, &meta, deleted, self.total_targets);
        let deleted_json = serde_json::to_string(deleted).unwrap_or_else(|_| "[]".into());
        let review_due_at = (self.origin == CleanupReceiptOrigin::Auto
            && matches!(
                stage,
                CleanupReceiptStage::Entering
                    | CleanupReceiptStage::Deleting
                    | CleanupReceiptStage::AbsenceVerified
            ))
        .then_some(self.now.max(0));
        self.state
            .store
            .record_boost_cleanup_progress_with_receipt(&CleanupProgressWrite {
                operation_id: self.operation_id,
                attempt: self.attempt,
                origin: self.origin,
                admission: self.admission,
                plan_handle: self.plan_handle,
                plan_revision: self.expected_rev,
                stage,
                started,
                absence_verified,
                progress_json: &progress,
                paths_json: self.paths_json,
                file_identities_json: self.file_identities_json,
                deleted_paths_json: &deleted_json,
                retained_bytes_before: self.retained_bytes_before,
                review_due_at,
                now_utc: self.now,
            })
            .map_err(|err| {
                err_step(
                    started,
                    None,
                    sanitize_phase("record-cleanup-progress-failed", err),
                )
            })
    }
}

#[allow(clippy::too_many_arguments)]
fn unlink_one_planned_target(
    state: &ApiState,
    claim: Option<&PluginCommandClaim>,
    writer: &DeletionProgressWriter<'_>,
    checked: &VerifiedCleanup,
    id: &PlannedFileIdentity,
    root_canonical_path: &str,
    deleted_paths: &mut Vec<String>,
    started_unlink: &mut bool,
) -> Result<(), ExternalEffectStep> {
    let Some(root) = checked
        .evidence
        .roots
        .iter()
        .find(|r| r.canonical_path == root_canonical_path)
    else {
        return Err(err_step(
            *started_unlink,
            Some("storage-root-missing"),
            "storage-root-missing".into(),
        ));
    };
    if !inspect_target_before_intent(id, root, &checked.prior_deleted, *started_unlink)? {
        return Ok(());
    }
    ensure_cleanup_claim(state, claim, *started_unlink)?;
    if !*started_unlink {
        // Persist start intent before the first physical unlink; never delete if this fails.
        writer.persist(
            "deleting",
            CleanupReceiptStage::Deleting,
            deleted_paths,
            true,
            false,
        )?;
        *started_unlink = true;
        state.plugins.fire_cleanup_intent_hook(writer.plan_handle);
    }
    ensure_cleanup_claim(state, claim, *started_unlink)?;
    let target = Path::new(&id.canonical_path);
    let (removed, canon_root) =
        revalidate_and_remove_file(target, &id.path, root, id, &checked.prior_deleted).map_err(
            |phase| ExternalEffectStep::Unknown {
                phase: phase.into(),
            },
        )?;
    if removed {
        deleted_paths.push(id.canonical_path.clone());
        writer.persist(
            "deleting",
            CleanupReceiptStage::Deleting,
            deleted_paths,
            true,
            false,
        )?;
        if let Some(parent) = target.parent() {
            prune_empty_parents(parent, &canon_root, &checked.root_boundaries);
        }
    }
    Ok(())
}

fn verify_and_record_absence(
    state: &ApiState,
    claim: Option<&PluginCommandClaim>,
    writer: &DeletionProgressWriter<'_>,
    checked: &VerifiedCleanup,
    deleted_paths: &[String],
    started_unlink: bool,
) -> Result<(), ExternalEffectStep> {
    if verify_host_files_absent(&checked.evidence) != HostAbsenceProof::ProvenAbsent {
        return Err(err_step(
            started_unlink,
            Some("host-fs-delete-unverified"),
            "host-fs-delete-unverified".into(),
        ));
    }
    if !started_unlink {
        ensure_cleanup_claim(state, claim, false)?;
        writer.persist(
            "absence_verified",
            CleanupReceiptStage::AbsenceVerified,
            deleted_paths,
            false,
            true,
        )?;
    }
    Ok(())
}

/// The batch preflight in `verified_cleanup` runs before entering deletion.
/// Recheck result size bounds, claim, pinned root, and file identity before unlink.
/// Any early exit between `Entering` and the first unlink closes the receipt as
/// `no_effect` (or returns `Unknown` if closing fails). Once the first start intent
/// is persisted, any subsequent failure returns `ExternalEffectStep::Unknown`.
#[allow(clippy::too_many_arguments)]
pub(super) fn run_host_fs_deletions(
    state: &ApiState,
    claim: Option<&PluginCommandClaim>,
    operation_id: &str,
    attempt: i64,
    origin: CleanupReceiptOrigin,
    admission: CleanupAdmission,
    plan_handle: &str,
    expected_rev: i64,
    task_fact_id: &str,
    downloader_id: domain::DownloaderId,
    retained_bytes_before: i64,
    checked: &VerifiedCleanup,
    now: i64,
) -> Result<Vec<String>, ExternalEffectStep> {
    let canon_paths: Vec<String> = checked
        .files
        .iter()
        .map(|f| f.canonical_path.clone())
        .collect();
    if let Err(err) = check_delete_result_upper_bound(
        operation_id,
        plan_handle,
        task_fact_id,
        downloader_id,
        &canon_paths,
        retained_bytes_before,
    ) {
        return Err(ExternalEffectStep::Rejected {
            phase: sanitize_phase("cleanup-result-too-large", err),
        });
    }
    let paths_json = serde_json::to_string(&canon_paths).unwrap_or_else(|_| "[]".into());
    let file_identities_json = serde_json::to_string(&checked.files).ok();
    let writer = DeletionProgressWriter {
        state,
        operation_id,
        attempt,
        origin,
        admission,
        plan_handle,
        expected_rev,
        retained_bytes_before,
        total_targets: checked.files.len(),
        paths_json: &paths_json,
        file_identities_json: file_identities_json.as_deref(),
        now,
    };
    ensure_cleanup_claim(state, claim, false)?;
    // Track only unlinks confirmed by this attempt; prior attempt deletions stay in plan history.
    let mut deleted_paths: Vec<String> = Vec::new();
    writer.persist(
        "entering",
        CleanupReceiptStage::Entering,
        &deleted_paths,
        false,
        false,
    )?;
    let mut started_unlink = false;
    let close_err = |started: bool, step: ExternalEffectStep| {
        close_entering_on_early_exit(state, true, started, operation_id, attempt, now, step)
    };
    for (id, original) in checked.files.iter().zip(&checked.evidence.files) {
        if let Err(step) = unlink_one_planned_target(
            state,
            claim,
            &writer,
            checked,
            id,
            &original.root_canonical_path,
            &mut deleted_paths,
            &mut started_unlink,
        ) {
            return Err(close_err(started_unlink, step));
        }
    }
    if let Err(step) = verify_and_record_absence(
        state,
        claim,
        &writer,
        checked,
        &deleted_paths,
        started_unlink,
    ) {
        return Err(close_err(started_unlink, step));
    }
    Ok(deleted_paths)
}
