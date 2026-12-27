//! Registration and commit steps for two-phase `.strm` transitions.

use std::path::Path;
use std::sync::atomic::Ordering;

use store::library_write::RegisterPendingStrmTransition;

use super::admission::ActionPermit;
use super::ownership::TransitionLease;
use super::staged_file::PreparedStrm;
use super::{
    FnDropGuard, LocalFileIdentity, ReplaceWithStrmError, TempStrmGuard, abort_and_cleanup,
    map_store_error, map_write_err,
};
use crate::http::store_wait::{CheckedWriteError, store_write_checked};
use crate::management::ApiState;

pub(super) enum StepOutcome<T> {
    Proceed(T),
    Recheck(ReplaceWithStrmError),
}

pub(super) fn build_register_pending_strm(
    transition_id: String,
    delete_local: bool,
    lookup: &store::library_write::StrmTransitionLookup,
    local_id: &LocalFileIdentity,
    strm_path: &Path,
    prepared: &PreparedStrm,
) -> RegisterPendingStrmTransition {
    RegisterPendingStrmTransition {
        transition_id,
        library_id: lookup.file.library_id,
        config_revision: lookup.config_revision,
        file_id: lookup.file.file_id,
        expected: lookup.file.version.clone(),
        old_size: local_id.size_bytes,
        old_device: local_id.device,
        old_inode: local_id.inode,
        old_mtime_ns: local_id.mtime_ns,
        temp_path: prepared.temp_path.clone(),
        strm_path: strm_path.to_path_buf(),
        strm_size: prepared.identity.size_bytes,
        strm_device: prepared.identity.device,
        strm_inode: prepared.identity.inode,
        strm_mtime_ns: prepared.identity.mtime_ns,
        strm_source_version: prepared.observation.source_version.clone(),
        strm_content_digest: prepared.observation.content_digest.clone(),
        delete_local,
        created_at_ms: crate::job_loop::unix_now().saturating_mul(1_000),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn register_transition_step(
    state: &ApiState,
    transition_id: &str,
    delete_local: bool,
    lookup: &store::library_write::StrmTransitionLookup,
    local_id: &LocalFileIdentity,
    strm_path: &Path,
    prepared: &PreparedStrm,
    temp_guard: TempStrmGuard,
    lease: TransitionLease,
    permit: Option<&ActionPermit>,
    before_register: Option<Box<dyn FnOnce() + Send>>,
    after_register_attempt: Option<Box<dyn FnOnce() + Send>>,
) -> Result<StepOutcome<()>, ReplaceWithStrmError> {
    let reg = build_register_pending_strm(
        transition_id.to_string(),
        delete_local,
        lookup,
        local_id,
        strm_path,
        prepared,
    );
    let action_source = permit.map(ActionPermit::action_source);
    let reg_disarm = temp_guard.disarm_handle();
    if let Some(hook) = before_register {
        hook();
    }
    let reg_done_guard = FnDropGuard(after_register_attempt);
    let reg_permit = permit.cloned();
    let reg_res = store_write_checked(
        state,
        move || match &reg_permit {
            Some(p) => p.check(),
            None => Ok(()),
        },
        move |store| {
            let _done = reg_done_guard;
            let _lease = lease;
            let res =
                store.register_pending_strm_transition_with_action(&reg, action_source.as_ref());
            if res.is_ok() {
                reg_disarm.store(true, Ordering::Release);
            }
            res
        },
    )
    .await;
    match reg_res {
        Ok(Ok(())) => {
            temp_guard.disarm();
            Ok(StepOutcome::Proceed(()))
        }
        Ok(Err(err @ store::StoreError::Protected(_))) => {
            drop(temp_guard);
            Ok(StepOutcome::Recheck(map_store_error(err)))
        }
        Ok(Err(err)) => Err(map_store_error(err)),
        Err(CheckedWriteError::Refused(_)) => Err(ReplaceWithStrmError::Cancelled),
        Err(CheckedWriteError::Response(err)) => Err(map_write_err(err)),
    }
}

pub(super) async fn commit_transition_step(
    state: &ApiState,
    transition_id: &str,
    prepared: &PreparedStrm,
    lease: TransitionLease,
    permit: Option<&ActionPermit>,
) -> Result<(), ReplaceWithStrmError> {
    if permit.is_some_and(ActionPermit::is_cancelled) {
        abort_and_cleanup(state, transition_id, prepared, lease).await;
        return Err(ReplaceWithStrmError::Cancelled);
    }
    let tid = transition_id.to_string();
    let commit_lease = lease.clone();
    let commit_permit = permit.cloned();
    let commit_res = store_write_checked(
        state,
        move || match &commit_permit {
            Some(p) => p.check(),
            None => Ok(()),
        },
        move |store| {
            let _lease = commit_lease;
            store.commit_pending_strm_transition(&tid)
        },
    )
    .await;
    match commit_res {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(err)) => {
            abort_and_cleanup(state, transition_id, prepared, lease).await;
            Err(map_store_error(err))
        }
        Err(CheckedWriteError::Refused(_)) => {
            abort_and_cleanup(state, transition_id, prepared, lease).await;
            Err(ReplaceWithStrmError::Cancelled)
        }
        Err(CheckedWriteError::Response(err)) => {
            abort_and_cleanup(state, transition_id, prepared, lease).await;
            Err(map_write_err(err))
        }
    }
}
