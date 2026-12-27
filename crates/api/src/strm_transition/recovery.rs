//! Shared inspection, settlement, recovery, and cross-DB subscription path rewrite
//! draining for two-phase `.strm` transitions.

use std::path::Path;

use domain::{FilePresence, FilePublication, FileVersion};
use store::library_write::{PendingStrmFactRewrite, PendingStrmPhase, PendingStrmTransition};

use super::staged_file::{StagedStrm, cleanup_owned_temp, rollback_if_owned, verify_staged_target};
use super::{LocalFileIdentity, ReplaceWithStrmError, file_identity_from_meta, map_store_error};
use crate::http::store_wait::with_foreground_store;
use crate::management::ApiState;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LocalSourceState {
    Matches,
    Missing,
    Changed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StagedTargetState {
    Matches,
    InvalidOrMissing,
}

pub(super) fn inspect_local_source(
    path: &Path,
    expected: &FileVersion,
    expected_id: Option<&LocalFileIdentity>,
    expected_size: Option<u64>,
) -> Result<LocalSourceState, ReplaceWithStrmError> {
    let lmeta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(LocalSourceState::Missing);
        }
        Err(e) => {
            return Err(ReplaceWithStrmError::Io(format!(
                "stat local file failed: {e}"
            )));
        }
    };
    if !lmeta.is_file() {
        return Ok(LocalSourceState::Changed);
    }
    let path_id = file_identity_from_meta(&lmeta);
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(LocalSourceState::Missing);
        }
        Err(e) => {
            return Err(ReplaceWithStrmError::Io(format!(
                "open local file failed: {e}"
            )));
        }
    };
    let meta = file
        .metadata()
        .map_err(|e| ReplaceWithStrmError::Io(format!("fstat local file failed: {e}")))?;
    if !meta.is_file() {
        return Ok(LocalSourceState::Changed);
    }
    let fd_id = file_identity_from_meta(&meta);
    if fd_id.device != path_id.device || fd_id.inode != path_id.inode {
        return Ok(LocalSourceState::Changed);
    }
    if let Some(exp) = expected_id
        && (fd_id.device != exp.device
            || fd_id.inode != exp.inode
            || fd_id.size_bytes != exp.size_bytes
            || fd_id.mtime_ns != exp.mtime_ns)
    {
        return Ok(LocalSourceState::Changed);
    }
    let observed = match library::observe_open_source(path, &file, &meta) {
        Ok(obs) => obs,
        Err(library::LibraryError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(LocalSourceState::Missing);
        }
        Err(e) => {
            return Err(ReplaceWithStrmError::Io(format!(
                "observe local source failed: {e}"
            )));
        }
    };
    if observed.source_version != expected.source_version
        || expected_size.is_some_and(|size| size != meta.len())
    {
        return Ok(LocalSourceState::Changed);
    }
    Ok(LocalSourceState::Matches)
}

pub(super) fn inspect_staged_target(
    staged: &StagedStrm,
    path: &Path,
) -> Result<StagedTargetState, ReplaceWithStrmError> {
    match verify_staged_target(staged, path) {
        Ok(()) => Ok(StagedTargetState::Matches),
        Err(ReplaceWithStrmError::Conflict(_)) => Ok(StagedTargetState::InvalidOrMissing),
        Err(err) => Err(err),
    }
}

fn confirm_or_retire_superseded(
    state: &ApiState,
    foreground: bool,
    transition_id: &str,
    enqueue_delete: bool,
    review_old: bool,
) -> Result<store::library_write::StrmTransitionResult, ReplaceWithStrmError> {
    let f = |store: &store::Store| {
        store.confirm_committed_strm_transition(transition_id, enqueue_delete, review_old)
    };
    let res = if foreground {
        with_foreground_store(state, f)
            .map_err(|resp| {
                ReplaceWithStrmError::Busy(format!("store write unavailable ({})", resp.status()))
            })?
            .map_err(map_store_error)
    } else {
        f(&state.store).map_err(map_store_error)
    };
    if !foreground && matches!(res, Err(ReplaceWithStrmError::Conflict(_))) {
        let _ = state
            .store
            .retire_superseded_committed_strm_transition(transition_id);
    }
    res
}

#[allow(clippy::too_many_arguments)]
pub(super) fn settle_committed_transition(
    state: &ApiState,
    foreground: bool,
    transition_id: &str,
    old_path: &Path,
    expected: &FileVersion,
    old_id: &LocalFileIdentity,
    delete_local: bool,
    strm_path: &Path,
    staged: &StagedStrm,
) -> Result<store::library_write::StrmTransitionResult, ReplaceWithStrmError> {
    let target_state = inspect_staged_target(staged, strm_path)?;
    let source_state =
        inspect_local_source(old_path, expected, Some(old_id), Some(old_id.size_bytes))?;
    let run_confirm = |enqueue_delete: bool, review_old: bool| {
        confirm_or_retire_superseded(state, foreground, transition_id, enqueue_delete, review_old)
    };
    let run_revert = || {
        let f = |store: &store::Store| store.revert_committed_strm_transition(transition_id);
        if foreground {
            with_foreground_store(state, f)
                .map_err(|resp| {
                    ReplaceWithStrmError::Busy(format!(
                        "store write unavailable ({})",
                        resp.status()
                    ))
                })?
                .map_err(map_store_error)
        } else {
            f(&state.store).map_err(map_store_error)
        }
    };
    match (target_state, source_state) {
        (StagedTargetState::Matches, LocalSourceState::Matches) => run_confirm(delete_local, false),
        (StagedTargetState::Matches, LocalSourceState::Missing) => {
            tracing::warn!(
                transition_id,
                old_path = %old_path.display(),
                strm_path = %strm_path.display(),
                "原片已缺失但目标 STRM 有效，确认保留唯一播放入口并跳过旧文件删除"
            );
            run_confirm(false, false)
        }
        (StagedTargetState::Matches, LocalSourceState::Changed) => {
            tracing::warn!(
                transition_id,
                old_path = %old_path.display(),
                strm_path = %strm_path.display(),
                "目标 STRM 有效且原路径文件已变更，保留两者并登记路径复核"
            );
            run_confirm(false, true)
        }
        (StagedTargetState::InvalidOrMissing, LocalSourceState::Matches) => {
            let reverted = run_revert()?;
            if reverted {
                let _ = rollback_if_owned(&state.store, staged);
            }
            Err(ReplaceWithStrmError::Conflict(
                "staged STRM invalid after commit; reverted to local source".into(),
            ))
        }
        (
            StagedTargetState::InvalidOrMissing,
            LocalSourceState::Missing | LocalSourceState::Changed,
        ) => {
            if !foreground
                && state
                    .store
                    .retire_superseded_committed_strm_transition(transition_id)
                    .unwrap_or(false)
            {
                tracing::info!(
                    transition_id,
                    old_path = %old_path.display(),
                    strm_path = %strm_path.display(),
                    "已退役归属失效的 committed STRM 转换并保留两侧文件"
                );
                return Err(ReplaceWithStrmError::Conflict(
                    "superseded committed STRM transition retired".into(),
                ));
            }
            tracing::error!(
                transition_id,
                old_path = %old_path.display(),
                strm_path = %strm_path.display(),
                ?source_state,
                "STRM 目标失效且原片缺失或已变更，保留待恢复记录且不删除任何文件"
            );
            Err(ReplaceWithStrmError::Conflict(
                "both STRM target and local source are unavailable or changed".into(),
            ))
        }
    }
}

const OFFLINE_REWRITE_RETRY_MS: i64 = 60_000;
const FACT_REWRITE_PAGE_LIMIT: usize = 64;

enum RewriteDisposition {
    Completed,
    Deferred,
    AlreadySettled,
}

fn defer_current_rewrite(
    state: &ApiState,
    item: &PendingStrmFactRewrite,
    now_ms: i64,
) -> Result<(), store::StoreError> {
    state
        .store
        .defer_pending_strm_fact_rewrite(item, now_ms.saturating_add(OFFLINE_REWRITE_RETRY_MS))?;
    Ok(())
}

fn defer_offline_rewrite(
    state: &ApiState,
    item: &PendingStrmFactRewrite,
    now_ms: i64,
) -> Result<(), store::StoreError> {
    state
        .store
        .defer_offline_strm_fact_rewrite(item, now_ms.saturating_add(OFFLINE_REWRITE_RETRY_MS))?;
    Ok(())
}

fn revoke_deletion_and_defer(
    state: &ApiState,
    item: &PendingStrmFactRewrite,
    now_ms: i64,
) -> Result<(), store::StoreError> {
    state.store.revoke_strm_fact_rewrite_deletion_and_defer(
        item,
        now_ms.saturating_add(OFFLINE_REWRITE_RETRY_MS),
    )?;
    Ok(())
}

type FactRewriteContext = (
    bool,
    Option<domain::FileCoverage>,
    Option<domain::FileCoverage>,
    bool,
);

fn load_fact_rewrite_context(
    state: &ApiState,
    item: &PendingStrmFactRewrite,
    old_str: &str,
) -> Result<FactRewriteContext, store::StoreError> {
    state.store.with_read_snapshot(
        &[store::Db::Library],
        std::time::Duration::from_secs(5),
        || {
            let is_current = state.store.strm_rewrite_is_current(item)?;
            let cov = state.store.file_coverage_by_id(item.file_id)?;
            let old_owner = state.store.file_coverage_by_path(old_str)?;
            let mut merging = state.store.media_merge_in_progress(item.media_id)?;
            if !merging && let Some(c) = cov.as_ref() {
                merging = state.store.media_merge_in_progress(c.file.media_id)?;
            }
            Ok::<_, store::StoreError>((is_current, cov, old_owner, merging))
        },
    )?
}

fn rewrite_subscribe_or_defer_merge(
    state: &ApiState,
    item: &PendingStrmFactRewrite,
    now_ms: i64,
    op: impl FnOnce() -> Result<(), store::StoreError>,
) -> Result<bool, store::StoreError> {
    match op() {
        Ok(()) => Ok(true),
        Err(err @ store::StoreError::Protected(_)) => {
            if state.store.media_merge_in_progress(item.media_id)? {
                defer_current_rewrite(state, item, now_ms)?;
                return Ok(false);
            }
            Err(err)
        }
        Err(err) => Err(err),
    }
}

fn process_one_fact_rewrite(
    state: &ApiState,
    item: &PendingStrmFactRewrite,
    now_ms: i64,
) -> Result<RewriteDisposition, store::StoreError> {
    let old_str = item.old_path.to_string_lossy().into_owned();
    let strm_str = item.strm_path.to_string_lossy().into_owned();
    let strm_key = state.store.recorded_path_key(&strm_str);
    let (is_current, cov, old_owner, merging) = load_fact_rewrite_context(state, item, &old_str)?;
    if !is_current {
        return Ok(RewriteDisposition::AlreadySettled);
    }
    if merging {
        defer_current_rewrite(state, item, now_ms)?;
        return Ok(RewriteDisposition::Deferred);
    }
    let old_reused = old_owner
        .as_ref()
        .is_some_and(|other| other.file.file_id != item.file_id);
    let same_path_media = cov.as_ref().is_some_and(|c| {
        c.file.media_id == item.media_id
            && state
                .store
                .recorded_path_key(&c.file.path.to_string_lossy())
                == strm_key
    });
    let same_identity_target = same_path_media
        && cov
            .as_ref()
            .is_some_and(|c| c.file.publication == FilePublication::Published);
    let is_present = cov
        .as_ref()
        .is_some_and(|c| c.file.presence == FilePresence::Present);
    let exact_version = same_identity_target
        && cov
            .as_ref()
            .is_some_and(|c| c.file.version == item.target_version);

    if same_identity_target && !is_present && !old_reused {
        if exact_version {
            defer_offline_rewrite(state, item, now_ms)?;
        } else {
            revoke_deletion_and_defer(state, item, now_ms)?;
        }
        return Ok(RewriteDisposition::Deferred);
    }
    if exact_version && is_present && !old_reused {
        if !rewrite_subscribe_or_defer_merge(state, item, now_ms, || {
            state
                .store
                .rewrite_strm_fact_paths(item.media_id, &old_str, &strm_str)
        })? {
            return Ok(RewriteDisposition::Deferred);
        }
    } else if same_identity_target && is_present && !old_reused {
        if !state
            .store
            .revoke_strm_fact_rewrite_deletion_and_record_review(item)?
        {
            return Ok(RewriteDisposition::AlreadySettled);
        }
        if !rewrite_subscribe_or_defer_merge(state, item, now_ms, || {
            state
                .store
                .rewrite_strm_fact_paths(item.media_id, &old_str, &strm_str)
        })? {
            return Ok(RewriteDisposition::Deferred);
        }
    } else if same_path_media && !old_reused {
        revoke_deletion_and_defer(state, item, now_ms)?;
        return Ok(RewriteDisposition::Deferred);
    } else {
        if !state
            .store
            .revoke_strm_fact_rewrite_deletion_and_record_review(item)?
        {
            return Ok(RewriteDisposition::AlreadySettled);
        }
        crate::subscribe_coverage_review::recover_sync(state, now_ms)?;
        if state.store.has_pending_path_registration_review(&old_str)? {
            defer_current_rewrite(state, item, now_ms)?;
            return Ok(RewriteDisposition::Deferred);
        }
        if !old_reused
            && !rewrite_subscribe_or_defer_merge(state, item, now_ms, || {
                state
                    .store
                    .invalidate_unowned_strm_old_path_facts(item.media_id, &old_str, now_ms)
                    .map(|_| ())
            })?
        {
            return Ok(RewriteDisposition::Deferred);
        }
    }
    let completed = state.store.complete_pending_strm_fact_rewrite(item)?;
    Ok(if completed {
        RewriteDisposition::Completed
    } else {
        RewriteDisposition::AlreadySettled
    })
}

/// Drain durable Library-side `pending_strm_fact_rewrites` obligations by rewriting
/// `subscribe_facts` path/path_key conditionally on the old path, then clearing each
/// completed Library record in a separate transaction.
pub fn drain_strm_fact_rewrites(state: &ApiState) -> Result<usize, store::StoreError> {
    let now_ms = crate::job_loop::unix_now().saturating_mul(1_000);
    let mut items = state
        .store
        .list_due_pending_strm_fact_rewrites(now_ms, FACT_REWRITE_PAGE_LIMIT + 1)?;
    let has_more_due = items.len() > FACT_REWRITE_PAGE_LIMIT;
    items.truncate(FACT_REWRITE_PAGE_LIMIT);
    let mut drained = 0;
    let mut first_err = None;
    for item in items {
        match process_one_fact_rewrite(state, &item, now_ms) {
            Ok(RewriteDisposition::Completed) => drained += 1,
            Ok(RewriteDisposition::Deferred | RewriteDisposition::AlreadySettled) => {}
            Err(err) => {
                tracing::warn!(
                    transition_id = %item.transition_id,
                    %err,
                    "STRM 订阅路径改写待办暂未完成，保留待重试"
                );
                if has_more_due
                    && let Err(defer_err) = state.store.defer_failed_strm_rewrite(
                        &item,
                        now_ms.saturating_add(OFFLINE_REWRITE_RETRY_MS),
                    )
                {
                    tracing::warn!(
                        transition_id = %item.transition_id,
                        error = %defer_err,
                        "STRM 订阅路径改写失败延期写入失败，保留原错误"
                    );
                }
                first_err.get_or_insert(err);
            }
        }
    }
    if let Some(err) = first_err {
        return Err(err);
    }
    Ok(drained)
}

fn staged_from_pending(item: &PendingStrmTransition) -> StagedStrm {
    StagedStrm {
        identity: store::RequiredDeletionTarget {
            path: item.strm_path.to_string_lossy().into_owned(),
            size_bytes: item.strm_size,
            device: item.strm_device,
            inode: item.strm_inode,
            mtime_ns: item.strm_mtime_ns,
            expected_version: None,
        },
        observation: library::SourceObservation {
            source_version: item.strm_source_version.clone(),
            content_digest: item.strm_content_digest.clone(),
            size_bytes: Some(item.strm_size),
            created_ns: None,
            modified_ns: Some(item.strm_mtime_ns),
        },
    }
}

fn recover_staged(state: &ApiState, item: &PendingStrmTransition) -> Result<(), store::StoreError> {
    let staged = staged_from_pending(item);
    let tmp_res = cleanup_owned_temp(&item.temp_path, &staged);
    let dst_res = rollback_if_owned(&state.store, &staged);
    let retryable = matches!(
        &tmp_res,
        Err(ReplaceWithStrmError::Io(_) | ReplaceWithStrmError::Busy(_))
    ) || matches!(
        &dst_res,
        Err(ReplaceWithStrmError::Io(_) | ReplaceWithStrmError::Busy(_))
    );
    if retryable {
        tracing::warn!(
            transition_id = %item.transition_id,
            tmp_res = ?tmp_res,
            dst_res = ?dst_res,
            "STRM staged 恢复清理遇暂时错误，保留意图待重试"
        );
        return Ok(());
    }
    let _ = state
        .store
        .abort_staged_strm_transition(&item.transition_id)?;
    Ok(())
}

fn recover_committed(state: &ApiState, item: &PendingStrmTransition) {
    let staged = staged_from_pending(item);
    let old_id = LocalFileIdentity {
        size_bytes: item.old_size,
        device: item.old_device,
        inode: item.old_inode,
        mtime_ns: item.old_mtime_ns,
    };
    let _ = cleanup_owned_temp(&item.temp_path, &staged);
    match settle_committed_transition(
        state,
        false,
        &item.transition_id,
        &item.old_path,
        &item.expected,
        &old_id,
        item.delete_local,
        &item.strm_path,
        &staged,
    ) {
        Ok(_) => {}
        Err(ReplaceWithStrmError::NotFound(_)) => {
            tracing::debug!(
                transition_id = %item.transition_id,
                "STRM committed 恢复期间转换已被并发退役"
            );
        }
        Err(err) => {
            tracing::warn!(
                transition_id = %item.transition_id,
                %err,
                "STRM committed 恢复未能确认终态"
            );
        }
    }
}

/// Recover any pending two-phase STRM transitions left across a restart and drain
/// any pending cross-database `subscribe_facts` path rewrites.
pub fn recover_pending_strm_transitions(state: &ApiState) -> Result<(), store::StoreError> {
    let pending = state.store.list_pending_strm_transitions()?;
    for candidate in pending {
        let Some(_lease) = state.strm_transitions.try_acquire(&candidate.transition_id) else {
            continue;
        };
        let Some(item) = state
            .store
            .read_pending_transition(&candidate.transition_id)?
        else {
            continue;
        };
        match item.phase {
            PendingStrmPhase::Staged => recover_staged(state, &item)?,
            PendingStrmPhase::Committed => recover_committed(state, &item),
        }
    }
    drain_strm_fact_rewrites(state)?;
    super::admission::flush_pending_action_receipts(state)?;
    Ok(())
}
