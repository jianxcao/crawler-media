//! Keep a file row until its corresponding file is gone.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use crate::Store;

mod claims;
pub(crate) use claims::{PathClaimGuard, path_claim, transfer_claim};
#[cfg(test)]
mod tests;

fn remove_physical_file(path: &str) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("删除文件失败 {path}: {error}")),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeletionReuseCheck {
    StillValid,
    Reused,
    RequiredTargetVanished,
}

#[derive(Clone, Copy, Debug)]
struct ObservedFileIdentity {
    size: u64,
    device: Option<u64>,
    inode: Option<u64>,
    mtime_ns: Option<i64>,
}

fn target_meta_matches(meta: &std::fs::Metadata, target: &store::RequiredDeletionTarget) -> bool {
    if !meta.is_file() || meta.len() != target.size_bytes {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mtime_ns = meta.mtime().saturating_mul(1_000_000_000) + meta.mtime_nsec();
        if meta.dev() != target.device || meta.ino() != target.inode || mtime_ns != target.mtime_ns
        {
            return false;
        }
    }
    true
}

fn check_required_target(
    target: &store::RequiredDeletionTarget,
) -> Result<DeletionReuseCheck, store::StoreError> {
    let meta = match std::fs::symlink_metadata(&target.path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(DeletionReuseCheck::RequiredTargetVanished);
        }
        Err(error) => return Err(error.into()),
    };
    if !target_meta_matches(&meta, target) {
        return Ok(DeletionReuseCheck::Reused);
    }
    if let Some(expected_ver) = target.expected_version.as_ref() {
        let file = match std::fs::File::open(&target.path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(DeletionReuseCheck::RequiredTargetVanished);
            }
            Err(error) => return Err(error.into()),
        };
        let fmeta = file.metadata()?;
        if !target_meta_matches(&fmeta, target) {
            return Ok(DeletionReuseCheck::Reused);
        }
        let obs = library::observe_playable_strm_open_source(
            std::path::Path::new(&target.path),
            &file,
            &fmeta,
        )
        .map_err(|error| {
            store::StoreError::Invalid(format!("strm target verification failed: {error}"))
        })?;
        let Some(obs) = obs else {
            return Ok(DeletionReuseCheck::Reused);
        };
        if obs.source_version != expected_ver.source_version {
            return Ok(DeletionReuseCheck::Reused);
        }
        let after = match std::fs::symlink_metadata(&target.path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(DeletionReuseCheck::RequiredTargetVanished);
            }
            Err(error) => return Err(error.into()),
        };
        if !target_meta_matches(&after, target) {
            return Ok(DeletionReuseCheck::Reused);
        }
    }
    Ok(DeletionReuseCheck::StillValid)
}

/// Review M-3: the path may have been reused by a new import since the
/// deletion was queued (other file row, or a file with another size/inode).
///
/// A storage error is reported instead of guessing: an unreadable identity must
/// never be mistaken for "the queued file is still there".
fn queued_path_was_reused(
    store: &Store,
    entry: &store::QueuedFileDeletion,
) -> Result<DeletionReuseCheck, store::StoreError> {
    if let Some(library) = &entry.library_id {
        if !store.library_accepts_work(library)? {
            return Ok(DeletionReuseCheck::Reused);
        }
    } else if store.file_deletion_blocked(&entry.path_key)? {
        return Ok(DeletionReuseCheck::Reused);
    }
    // Retired root aliases no longer participate in SQL key normalization.
    // Resolve caller spelling here, outside database writers, before any unlink.
    let resolved = store::LibraryPathScope::resolve_path(std::path::Path::new(&entry.path))?;
    if entry.library_id.is_none() && store.file_deletion_blocked(&resolved.to_string_lossy())? {
        return Ok(DeletionReuseCheck::Reused);
    }
    let current = {
        store
            .file_id_at_deletion_path(entry)?
            .map(|id| store.file_coverage_by_id(id.parse()?))
            .transpose()?
            .flatten()
    };
    if let Some(row) = &current
        && !store.library_accepts_work(&row.file.library_id.to_string())?
    {
        return Ok(DeletionReuseCheck::Reused);
    }
    let file_now = current.as_ref().map(|row| row.file.file_id.to_string());
    let file_changed = match (entry.file_id.as_deref(), file_now.as_deref()) {
        // A different file owns the path now: the queued file was replaced.
        (Some(queued), Some(now)) => queued != now,
        // A file appeared where the queue recorded none: a new import claimed it.
        (None, Some(_)) => true,
        // Losing a previously owned row (for example during Library removal)
        // revokes this intent's permission to delete the remaining bytes.
        (Some(_), None) => true,
        (None, None) => false,
    };
    let source_changed = if let Some(row) = &current {
        match library::observe_source(&row.file.path) {
            Ok(observed) => observed.source_version != row.file.version.source_version,
            Err(library::LibraryError::Io(error))
                if error.kind() == std::io::ErrorKind::NotFound =>
            {
                false
            }
            Err(error) => {
                return Err(store::StoreError::Invalid(format!(
                    "source observation failed: {error}"
                )));
            }
        }
    } else {
        false
    };
    let identity_changed = match (observed_identity(&entry.path)?, entry.file_size) {
        (Some(_), None) => true,
        (Some(observed), Some(queued_size)) => {
            observed.size != queued_size
                || matches!((observed.device, entry.file_device), (Some(a), Some(b)) if a != b)
                || matches!((observed.inode, entry.file_inode), (Some(a), Some(b)) if a != b)
                || matches!((observed.mtime_ns, entry.file_mtime_ns), (Some(a), Some(b)) if a != b)
        }
        _ => false,
    };
    if file_changed || identity_changed || source_changed {
        return Ok(DeletionReuseCheck::Reused);
    }
    if let Some(target) = &entry.require_target {
        if entry.companion_file_id.is_none()
            && let Some(wait_fid) = entry.wait_for_playback_file_id.as_deref()
        {
            let fid = wait_fid.parse::<domain::LedgerId>()?;
            let Some(expected_ver) = target.expected_version.as_ref() else {
                return Ok(DeletionReuseCheck::Reused);
            };
            let ledger_ok = store.file_coverage_by_id(fid)?.is_some_and(|row| {
                row.file.presence == domain::FilePresence::Present
                    && row.file.publication == domain::FilePublication::Published
                    && row.file.version == *expected_ver
                    && store.recorded_path_key(&row.file.path.to_string_lossy())
                        == store.recorded_path_key(&target.path)
            });
            if !ledger_ok {
                return Ok(DeletionReuseCheck::Reused);
            }
        }
        return check_required_target(target);
    }
    Ok(DeletionReuseCheck::StillValid)
}

/// Drop a stale queue row; the file and its file row are kept.
fn abandon_queued_deletion(
    store: &Store,
    entry: &store::QueuedFileDeletion,
) -> Result<(), store::StoreError> {
    let path = entry.path.as_str();
    tracing::warn!(path = %path, "待删除路径身份或 Library 状态已改变，放弃删除");
    store.abandon_file_deletion(entry)
}

/// Freeze rejects new deletion admissions. Close the operations already holding
/// claims, including those that removed their live rows before freeze began.
pub(crate) fn close_library_deletions(
    store: &Store,
    operation: &str,
) -> Result<(), store::StoreError> {
    let roots = store.removal_roots(operation)?;
    for (key, claim) in claims::active_path_claims() {
        if roots
            .iter()
            .any(|root| std::path::Path::new(&key).starts_with(root))
        {
            drop(claim.lock());
        }
    }
    Ok(())
}

/// M6: retry every queued Library file deletion. Filesystem work happens
/// outside the Store lock; the queue and file rows are only cleared once the
/// file is really gone.
///
/// Queue read failures and queue write failures are returned to the caller so a
/// broken storage layer cannot look like "nothing to delete".
#[cfg(test)]
pub(crate) fn retry_queued_deletions(store: &Store) -> Result<(), store::StoreError> {
    retry_queued_deletions_collecting(store).map(|_| ())
}

pub(crate) fn retry_queued_deletions_for_state(
    state: &crate::management::ApiState,
) -> Result<(), store::StoreError> {
    let removed_files = retry_queued_deletions_collecting(&state.store)?;
    if !removed_files.is_empty() {
        crate::subscribe_coverage_review::for_files(state, &removed_files);
    }
    Ok(())
}

fn retry_queued_deletions_collecting(
    store: &Store,
) -> Result<Vec<domain::LedgerId>, store::StoreError> {
    let now = crate::job_loop::unix_now();
    // Review M-3: only rows whose backoff expired. The Store lock is released
    // at the end of this statement, before any filesystem work below.
    let queued = { store.list_due_file_deletions(now)? };
    let mut removed_files = Vec::new();
    for entry in queued {
        if let Some(file_id) = process_queued_deletion(store, &entry, now)? {
            removed_files.push(file_id);
        }
    }
    Ok(removed_files)
}

/// Execute one just-queued deletion intent now (off the Store lock). The
/// intent stays queued on failure, so the periodic retry and restart recovery
/// finish it. Returns an error message when the bytes are not yet gone.
pub(crate) fn retry_queued_deletions_for(store: &Store, path: &str) -> Result<(), String> {
    retry_queued_deletion_file(store, path).map(|_| ())
}

fn retry_queued_deletion_file(
    store: &Store,
    path: &str,
) -> Result<Option<domain::LedgerId>, String> {
    let now = crate::job_loop::unix_now();
    let entry = store
        .due_file_deletion(path, now)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("删除意图不存在 {path}"))?;
    let completed_file_id =
        process_queued_deletion(store, &entry, now).map_err(|e| e.to_string())?;
    let still_queued = store
        .file_deletion_intent_pending(&entry)
        .map_err(|e| e.to_string())?;

    if still_queued {
        return Err(format!("删除文件失败 {path}，已保留删除意图"));
    }
    Ok(completed_file_id)
}

fn process_queued_deletion(
    store: &Store,
    entry: &store::QueuedFileDeletion,
    now: i64,
) -> Result<Option<domain::LedgerId>, store::StoreError> {
    let claim = claims::path_claim(&entry.path_key);
    let _guard = claim.lock();
    let path = entry.path.as_str();
    if store.due_file_deletion_intent(entry, now)?.as_ref() != Some(entry) {
        return Ok(None);
    }
    if let Some(wait_fid) = entry.wait_for_playback_file_id.as_deref() {
        let fid = wait_fid.parse::<domain::LedgerId>()?;
        if store.has_active_local_playback_session(fid)? {
            tracing::debug!(path = %path, file_id = %fid, "活跃本地播放仍在使用旧文件，延后清理");
            store.defer_file_deletion_for_playback(entry, now, 30)?;
            return Ok(None);
        }
    }
    match queued_path_was_reused(store, entry) {
        Ok(DeletionReuseCheck::Reused) => {
            abandon_queued_deletion(store, entry)?;
            return Ok(None);
        }
        Ok(DeletionReuseCheck::RequiredTargetVanished) => {
            if entry.companion_file_id.is_some() {
                tracing::warn!(path = %path, "去重附属文件的目标副本已消失，放弃删除并恢复引用");
                store.abandon_file_deletion_restoring_sidecar(entry)?;
            } else {
                tracing::warn!(path = %path, "替代 STRM 目标文件已消失，放弃删除并保留原本地文件");
                store.abandon_file_deletion(entry)?;
            }
            return Ok(None);
        }
        Ok(DeletionReuseCheck::StillValid) => {}
        Err(error) => {
            tracing::error!(path = %path, %error, "读取待删除文件身份失败，保留删除意图并退避");
            store.record_file_deletion_failure(entry, now, &error.to_string())?;
            return Ok(None);
        }
    }
    let result = remove_physical_file(path);
    let mut completed = false;
    let mut completed_file_id = None;
    {
        // A replacement may publish while filesystem work is outside the lock. Never
        // clear its file row after the accepted intent was cancelled or replaced.
        if store.due_file_deletion_intent(entry, now)?.as_ref() != Some(entry) {
            return Ok(None);
        }
        match &result {
            Ok(()) => {
                let current = store.file_id_at_deletion_path(entry)?;
                if current
                    .as_deref()
                    .is_some_and(|id| Some(id) != entry.file_id.as_deref())
                {
                    store.abandon_file_deletion(entry)?;
                } else {
                    completed_file_id = store.complete_file_deletion(entry)?;
                    completed = true;
                }
            }
            Err(error) => {
                tracing::warn!(path = %path, %error, "删除文件失败，保留在待删除队列稍后重试");
                store.record_file_deletion_failure(entry, now, error)?;
            }
        }
    }
    if completed && entry.scope == store::FileDeletionScope::MediaWithLeftovers {
        prune_disk_leftovers(store, std::path::Path::new(path));
    }
    Ok(completed_file_id)
}

/// Removes the deleted source's sidecars (nfo/artwork/subtitles) and the
/// directories they leave empty, up to (never including) its Library root.
/// Filesystem work runs outside the Store lock; failures only log.
pub(crate) fn prune_disk_leftovers(store: &Store, deleted: &std::path::Path) {
    let roots = match store.list_library_roots() {
        Ok(roots) => roots,
        Err(error) => {
            tracing::warn!(path = %deleted.display(), %error, "读取 Library 根失败，跳过附属文件清理");
            return;
        }
    };
    let Some(root) = roots
        .iter()
        .map(|root| root.path.clone())
        .filter(|root| deleted.starts_with(root) && deleted != root)
        .max_by_key(|root| root.as_os_str().len())
    else {
        return;
    };
    let removed = library::sidecar_cleanup::prune_after_delete(deleted, &root);
    if !removed.is_empty() {
        tracing::info!(path = %deleted.display(), removed = removed.len(), "已清理删除源的附属文件与空目录");
    }
}

fn observed_identity(path: &str) -> Result<Option<ObservedFileIdentity>, store::StoreError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    #[cfg(unix)]
    let (device, inode, mtime_ns) = {
        use std::os::unix::fs::MetadataExt;
        (
            Some(metadata.dev()),
            Some(metadata.ino()),
            Some(metadata.mtime().saturating_mul(1_000_000_000) + metadata.mtime_nsec()),
        )
    };
    #[cfg(not(unix))]
    let (device, inode, mtime_ns) = (None, None, None);
    Ok(Some(ObservedFileIdentity {
        size: metadata.len(),
        device,
        inode,
        mtime_ns,
    }))
}

#[derive(Default)]
pub(crate) struct FileDeletionReport {
    pub removed: usize,
    pub removed_files: Vec<domain::LedgerId>,
    pub freed_bytes: u64,
    pub paths: Vec<String>,
    pub errors: Vec<String>,
}

struct ObservedDeletion {
    coverage: domain::FileCoverage,
    identity: Option<(u64, Option<u64>)>,
    size: u64,
}

/// One side-effecting worker owns the filesystem budget through queueing and
/// completion. A cancelled HTTP future cannot detach an unbounded delete task.
pub(crate) async fn delete_coverages(
    state: &crate::management::ApiState,
    coverages: Vec<domain::FileCoverage>,
    reason: &'static str,
) -> Result<FileDeletionReport, Response> {
    if coverages.is_empty() {
        return Ok(FileDeletionReport::default());
    }
    let worker = state.clone();
    state
        .fs_work
        .run_to_completion(move || delete_coverages_blocking(&worker, coverages, reason))
        .await
        .map_err(super::library::browse_work_error)?
}

fn observe_deletion(coverage: domain::FileCoverage) -> Result<ObservedDeletion, Response> {
    let (identity, size) = match library::observe_source(&coverage.file.path) {
        Ok(observed) if observed.source_version == coverage.file.version.source_version => {
            let identity = store::file_identity(&coverage.file.path.to_string_lossy())
                .ok_or_else(|| deletion_conflict("删除前无法确认文件身份"))?;
            (Some(identity), observed.size_bytes.unwrap_or(0))
        }
        Ok(_) => return Err(deletion_conflict("源文件已变化，拒绝删除")),
        Err(library::LibraryError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            (None, 0)
        }
        Err(error) => {
            tracing::error!(%error, path=%coverage.file.path.display(), "观察待删除文件失败");
            return Err(deletion_conflict(&error.to_string()));
        }
    };
    Ok(ObservedDeletion {
        coverage,
        identity,
        size,
    })
}

pub(crate) fn same_recorded_source(
    expected: &domain::FileCoverage,
    current: &domain::FileCoverage,
) -> bool {
    let a = &expected.file;
    let b = &current.file;
    a.file_id == b.file_id
        && a.version == b.version
        && a.media_id == b.media_id
        && a.library_id == b.library_id
        && a.root_id == b.root_id
        && a.path == b.path
        && expected.units == current.units
}

fn queue_observed_deletions(
    state: &crate::management::ApiState,
    observed: &[ObservedDeletion],
    reason: &str,
) -> Result<(), Response> {
    super::store_wait::with_foreground_store(state, |store| {
        store.library_write_with_error(deletion_store_error, |store| {
            for row in observed {
                let expected = &row.coverage;
                let current = store
                    .file_coverage_by_id(expected.file.file_id)
                    .map_err(deletion_store_error)?
                    .ok_or_else(|| deletion_conflict("文件已被删除或替换"))?;
                if !same_recorded_source(expected, &current) {
                    return Err(deletion_conflict("文件版本或归属已变化，拒绝删除"));
                }
                let library = current.file.library_id.to_string();
                if !store
                    .library_accepts_work(&library)
                    .map_err(deletion_store_error)?
                    || store
                        .library_lifecycle_state(&library)
                        .map_err(deletion_store_error)?
                        != "ready"
                {
                    return Err(deletion_conflict("Library 当前不接受文件删除"));
                }
                let media = store
                    .get_media(current.file.media_id)
                    .map_err(deletion_store_error)?
                    .ok_or_else(|| deletion_conflict("Media 已不存在"))?;
                if super::library::library_for_recorded_file(store, &current, &media).is_none() {
                    return Err(deletion_conflict("文件当前不属于已登记的 Library root"));
                }
            }
            for row in observed {
                let path = row.coverage.file.path.to_string_lossy();
                store
                    .enqueue_file_deletion_observed(&path, reason, row.identity)
                    .map_err(deletion_store_error)?;
                // Only explicit cleanup requests reset an exhausted intent;
                // periodic background drains preserve their backoff.
                store
                    .reset_file_deletion_backoff(&path)
                    .map_err(deletion_store_error)?;
            }
            Ok(())
        })
    })?
}

fn delete_coverages_blocking(
    state: &crate::management::ApiState,
    coverages: Vec<domain::FileCoverage>,
    reason: &str,
) -> Result<FileDeletionReport, Response> {
    let observed = coverages
        .into_iter()
        .map(observe_deletion)
        .collect::<Result<Vec<_>, _>>()?;
    queue_observed_deletions(state, &observed, reason)?;
    let mut report = FileDeletionReport::default();
    let mut removed_files = Vec::new();
    for row in observed {
        let path = row.coverage.file.path.to_string_lossy().into_owned();
        let completed_file_id = match retry_queued_deletion_file(&state.store, &path) {
            Ok(file_id) => file_id,
            Err(error) => {
                tracing::error!(%error, %path, "删除未完成，持久意图保留供重试");
                report.errors.push(error);
                continue;
            }
        };
        if let Some(file_id) = completed_file_id {
            removed_files.push(file_id);
        }
        match state.store.file_coverage_by_id(row.coverage.file.file_id) {
            Ok(None) => {
                report.paths.push(path);
                report.removed += 1;
                report.freed_bytes += row.size;
            }
            Ok(Some(_)) => report.errors.push(format!("文件已变化，未删除 {path}")),
            Err(error) => report.errors.push(error.to_string()),
        }
    }
    if !matches!(reason, "subscription_deleted" | "season_cleanup") && !removed_files.is_empty() {
        crate::subscribe_coverage_review::for_files(state, &removed_files);
        if report.removed > 0 {
            state
                .notifications()
                .publish(crate::notifications::events::library_files_deleted(
                    report.removed,
                    &report.paths,
                ));
        }
    }
    report.removed_files = removed_files;
    Ok(report)
}

fn deletion_conflict(message: &str) -> Response {
    crate::http::err(StatusCode::CONFLICT, "file.delete_conflict", message)
}

fn deletion_store_error(error: store::StoreError) -> Response {
    tracing::error!(%error, "文件删除持久事实操作失败");
    crate::http::err(
        StatusCode::INTERNAL_SERVER_ERROR,
        "store.error",
        &error.to_string(),
    )
}

/// Shared Subscribe cleanup uses the same durable and version-checked path as
/// direct Library deletions. Rows remain until physical deletion has completed.
pub(crate) async fn remove_rows(
    state: &crate::management::ApiState,
    coverages: Vec<domain::FileCoverage>,
) -> (usize, Vec<String>) {
    match delete_coverages(state, coverages, "subscription_deleted").await {
        Ok(report) => (report.removed, report.errors),
        Err(response) => (0, vec![format!("文件清理失败 ({})", response.status())]),
    }
}

/// Review L-10: `GET /library/pending-deletions` — deletions that stopped
/// retrying (with their last error) and how many are still queued.
pub(crate) async fn pending_deletions(
    State(state): State<crate::management::ApiState>,
) -> Response {
    match super::store_wait::store_read(&state, &[store::Db::Library], pending_deletions_response)
        .await
    {
        Ok(response) => response,
        Err(error) => error.response(),
    }
}

fn pending_deletions_response(store: &Store) -> Response {
    let queued = match store.list_pending_file_deletions() {
        Ok(queued) => queued.len(),
        Err(error) => {
            return crate::http::err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store.error",
                &error.to_string(),
            );
        }
    };
    let stuck = match store.list_stuck_file_deletions() {
        Ok(stuck) => stuck,
        Err(error) => {
            return crate::http::err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store.error",
                &error.to_string(),
            );
        }
    };
    let stuck: Vec<_> = stuck
        .into_iter()
        .map(|(path, error)| serde_json::json!({ "path": path, "last_error": error }))
        .collect();
    crate::http::ok(serde_json::json!({ "queued": queued, "stuck": stuck })).into_response()
}
