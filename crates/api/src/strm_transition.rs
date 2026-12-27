//! Cloud-agnostic in-place transition from a published local file to `.strm`.
//!
//! Disk IO (observing the local file, preparing a private temp file, exclusively
//! publishing `<stem>.strm` after durable registration, and unlinking the old local
//! file when idle) runs strictly outside database locks.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use domain::{FileVersion, LedgerId, LibraryId};
use store::library_write::RegisterPendingStrmTransition;

mod ownership;
mod recovery;
mod staged_file;

pub(crate) use ownership::TransitionOwners;
use recovery::{LocalSourceState, inspect_local_source, settle_committed_transition};
pub use recovery::{drain_strm_fact_rewrites, recover_pending_strm_transitions};
use staged_file::{
    PreparedStrm, StagedStrm, cleanup_owned_temp, prepare_temp_strm, publish_prepared,
    rollback_if_owned, verify_staged_target,
};

use crate::http::file_delete::transfer_claim;
use crate::http::store_wait::{store_read, store_write};
use crate::management::ApiState;

const MAX_STRM_URL_BYTES: usize = 8192;

#[derive(Clone, Debug)]
pub struct ReplaceWithStrmRequest {
    pub library_id: LibraryId,
    pub root_id: Option<String>,
    pub relative_path: String,
    pub expected_file_id: LedgerId,
    pub expected_version: FileVersion,
    pub strm_url: String,
    pub delete_local: bool,
    pub expected_size_bytes: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplaceWithStrmOutcome {
    Applied {
        file_id: LedgerId,
        version: FileVersion,
        strm_path: PathBuf,
        deferred_local_deletion: bool,
    },
    Duplicate {
        file_id: LedgerId,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum ReplaceWithStrmError {
    #[error("invalid argument: {0}")]
    Invalid(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("busy: {0}")]
    Busy(String),
    #[error("io error: {0}")]
    Io(String),
}

struct TempStrmGuard {
    transition_id: String,
    temp_path: PathBuf,
    staged: StagedStrm,
    disarmed: Arc<AtomicBool>,
}

impl TempStrmGuard {
    fn new(prepared: &PreparedStrm) -> Self {
        Self {
            transition_id: prepared.transition_id.clone(),
            temp_path: prepared.temp_path.clone(),
            staged: prepared.as_staged(),
            disarmed: Arc::new(AtomicBool::new(false)),
        }
    }

    fn disarm_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.disarmed)
    }

    fn disarm(&self) {
        self.disarmed.store(true, Ordering::Release);
    }
}

impl Drop for TempStrmGuard {
    fn drop(&mut self) {
        if self.disarmed.load(Ordering::Acquire) {
            return;
        }
        let transition_id = self.transition_id.clone();
        let temp_path = self.temp_path.clone();
        let staged = self.staged.clone();
        let cleanup = move || {
            if let Err(err) = cleanup_owned_temp(&temp_path, &staged) {
                let error_kind = match err {
                    ReplaceWithStrmError::Io(_) => "io",
                    ReplaceWithStrmError::Busy(_) => "busy",
                    ReplaceWithStrmError::Conflict(_) => "conflict",
                    ReplaceWithStrmError::Invalid(_) => "invalid",
                    ReplaceWithStrmError::NotFound(_) => "not_found",
                };
                tracing::warn!(
                    transition_id = %transition_id,
                    path = %temp_path.display(),
                    error_kind,
                    "清理未登记 STRM 临时文件失败"
                );
            }
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(cleanup);
        } else {
            cleanup();
        }
    }
}

fn validate_strm_url(raw: &str) -> Result<(), ReplaceWithStrmError> {
    if raw.is_empty()
        || raw.len() > MAX_STRM_URL_BYTES
        || raw.trim() != raw
        || raw
            .chars()
            .any(|c| c.is_control() || c == '\r' || c == '\n')
    {
        return Err(ReplaceWithStrmError::Invalid(
            "strm_url must be non-empty, <= 8192 bytes, and free of control characters".into(),
        ));
    }
    let playable = marker::target::parse_strm_url(raw.as_bytes())
        .ok_or_else(|| ReplaceWithStrmError::Invalid("unreadable STRM URL".into()))?;
    let parsed = url::Url::parse(&playable)
        .map_err(|_| ReplaceWithStrmError::Invalid("invalid STRM URL".into()))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(ReplaceWithStrmError::Invalid(
            "strm_url must be a valid http or https URL with a host".into(),
        ));
    }
    Ok(())
}

fn map_store_error(error: store::StoreError) -> ReplaceWithStrmError {
    match error {
        store::StoreError::Invalid(msg) => ReplaceWithStrmError::Invalid(msg),
        store::StoreError::Missing(msg) => ReplaceWithStrmError::NotFound(msg),
        store::StoreError::Protected(msg) => ReplaceWithStrmError::Conflict(msg),
        store::StoreError::WriteBusy
        | store::StoreError::ReadBusy
        | store::StoreError::ReadClosed
        | store::StoreError::ReadDeadline
        | store::StoreError::ReadCancelled => ReplaceWithStrmError::Busy(error.to_string()),
        other => ReplaceWithStrmError::Io(other.to_string()),
    }
}

#[derive(Clone, Debug)]
pub(crate) struct LocalFileIdentity {
    size_bytes: u64,
    device: u64,
    inode: u64,
    mtime_ns: i64,
}

pub(super) fn file_identity_from_meta(meta: &std::fs::Metadata) -> LocalFileIdentity {
    #[cfg(unix)]
    let (device, inode, mtime_ns) = {
        use std::os::unix::fs::MetadataExt;
        (
            meta.dev(),
            meta.ino(),
            meta.mtime()
                .saturating_mul(1_000_000_000)
                .saturating_add(meta.mtime_nsec()),
        )
    };
    #[cfg(not(unix))]
    let (device, inode, mtime_ns) = (0, 0, 0);
    LocalFileIdentity {
        size_bytes: meta.len(),
        device,
        inode,
        mtime_ns,
    }
}

fn verified_local_source(
    path: &Path,
    expected: &FileVersion,
    expected_size: Option<u64>,
) -> Result<LocalFileIdentity, ReplaceWithStrmError> {
    let state = inspect_local_source(path, expected, None, expected_size)?;
    match state {
        LocalSourceState::Matches => {
            let meta = std::fs::symlink_metadata(path).map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    ReplaceWithStrmError::NotFound(format!("local file missing: {e}"))
                } else {
                    ReplaceWithStrmError::Io(format!("stat local file failed: {e}"))
                }
            })?;
            Ok(file_identity_from_meta(&meta))
        }
        LocalSourceState::Missing => {
            Err(ReplaceWithStrmError::NotFound("local file missing".into()))
        }
        LocalSourceState::Changed => Err(ReplaceWithStrmError::Conflict(
            "local source changed".into(),
        )),
    }
}

fn prepare_disk_temp(
    transition_id: &str,
    old_path: &Path,
    strm_path: &Path,
    strm_url: &str,
    expected_version: &FileVersion,
    expected_size_bytes: Option<u64>,
    claim_keys: &[String],
) -> Result<(LocalFileIdentity, PreparedStrm, TempStrmGuard), ReplaceWithStrmError> {
    let mut keys = claim_keys.to_vec();
    keys.sort();
    keys.dedup();
    let _guards: Vec<_> = keys.iter().map(|k| transfer_claim(k).lock()).collect();

    let local_id = verified_local_source(old_path, expected_version, expected_size_bytes)?;
    let prepared = prepare_temp_strm(transition_id, strm_path, strm_url)?;
    let guard = TempStrmGuard::new(&prepared);
    verified_local_source(old_path, expected_version, expected_size_bytes)?;
    Ok((local_id, prepared, guard))
}

#[derive(Default)]
struct TransitionHooks {
    before_register: Option<Box<dyn FnOnce() + Send>>,
    after_register_attempt: Option<Box<dyn FnOnce() + Send>>,
    after_publish: Option<Box<dyn FnOnce() + Send>>,
    after_commit: Option<Box<dyn FnOnce() + Send>>,
}

struct FnDropGuard(Option<Box<dyn FnOnce() + Send>>);

impl Drop for FnDropGuard {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

pub async fn replace_with_strm(
    state: &ApiState,
    req: ReplaceWithStrmRequest,
) -> Result<ReplaceWithStrmOutcome, ReplaceWithStrmError> {
    replace_with_strm_inner(state, req, TransitionHooks::default()).await
}

/// Test seam to synchronize right around this request's registration write attempt.
#[doc(hidden)]
pub async fn replace_with_strm_register_hooks_for_test(
    state: &ApiState,
    req: ReplaceWithStrmRequest,
    before_register: impl FnOnce() + Send + 'static,
    after_register_attempt: impl FnOnce() + Send + 'static,
) -> Result<ReplaceWithStrmOutcome, ReplaceWithStrmError> {
    replace_with_strm_inner(
        state,
        req,
        TransitionHooks {
            before_register: Some(Box::new(before_register)),
            after_register_attempt: Some(Box::new(after_register_attempt)),
            ..TransitionHooks::default()
        },
    )
    .await
}

/// Test seam to synchronize right after exclusive publish and before the commit write.
#[doc(hidden)]
pub async fn replace_with_strm_after_publish_for_test(
    state: &ApiState,
    req: ReplaceWithStrmRequest,
    before_commit: impl FnOnce() + Send + 'static,
) -> Result<ReplaceWithStrmOutcome, ReplaceWithStrmError> {
    replace_with_strm_inner(
        state,
        req,
        TransitionHooks {
            after_publish: Some(Box::new(before_commit)),
            ..TransitionHooks::default()
        },
    )
    .await
}

/// Test seam to synchronize right after commit and before confirmation.
#[doc(hidden)]
pub async fn replace_with_strm_after_commit_for_test(
    state: &ApiState,
    req: ReplaceWithStrmRequest,
    before_confirm: impl FnOnce() + Send + 'static,
) -> Result<ReplaceWithStrmOutcome, ReplaceWithStrmError> {
    replace_with_strm_inner(
        state,
        req,
        TransitionHooks {
            after_commit: Some(Box::new(before_confirm)),
            ..TransitionHooks::default()
        },
    )
    .await
}

async fn replace_with_strm_inner(
    state: &ApiState,
    req: ReplaceWithStrmRequest,
    hooks: TransitionHooks,
) -> Result<ReplaceWithStrmOutcome, ReplaceWithStrmError> {
    validate_strm_url(&req.strm_url)?;
    let _lease = state
        .acquire_library_work(&req.library_id.to_string())
        .map_err(|e| ReplaceWithStrmError::Conflict(e.to_string()))?;

    let lookup = load_transition_lookup(state, &req).await?;
    if lookup.is_strm {
        return check_duplicate_strm(state, &lookup, &req).await;
    }
    if lookup.file.file_id != req.expected_file_id || lookup.file.version != req.expected_version {
        return Err(ReplaceWithStrmError::Conflict(format!(
            "source file identity/version mismatch: expected {} r{}v{}, got {} r{}v{}",
            req.expected_file_id,
            req.expected_version.revision,
            req.expected_version.source_version,
            lookup.file.file_id,
            lookup.file.version.revision,
            lookup.file.version.source_version,
        )));
    }

    let transition_id = uuid::Uuid::new_v4().to_string();
    let old_path = lookup.file.path.clone();
    let strm_path = old_path.with_extension("strm");
    let (local_id, prepared, temp_guard) = stage_temp_on_disk(
        state,
        &transition_id,
        &old_path,
        &strm_path,
        &req.strm_url,
        &lookup.file.version,
        req.expected_size_bytes,
    )
    .await?;

    let result = execute_registered_transition(
        state,
        transition_id,
        req.delete_local,
        &lookup,
        &old_path,
        &local_id,
        &strm_path,
        &prepared,
        temp_guard,
        req.expected_size_bytes,
        hooks,
    )
    .await?;

    let drain_state = state.clone();
    match tokio::task::spawn_blocking(move || drain_strm_fact_rewrites(&drain_state)).await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => {
            tracing::warn!(%error, "STRM 转换后补写 subscribe_facts 未完成，留待后台重试");
        }
        Err(error) => {
            tracing::warn!(%error, "STRM 转换后补写 subscribe_facts 任务中断，留待后台重试");
        }
    }
    if req.delete_local && !result.deferred_local_deletion {
        let store_for_del = state.store.clone();
        let old_str = old_path.to_string_lossy().into_owned();
        let del_res = tokio::task::spawn_blocking(move || {
            crate::http::file_delete::retry_queued_deletions_for(&store_for_del, &old_str)
        })
        .await;
        match del_res {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(path = %old_path.display(), %error, "STRM 转换后即时执行待删意图未完成，留待后台重试");
            }
            Err(error) => {
                tracing::warn!(path = %old_path.display(), %error, "STRM 转换后待删任务被中断，留待后台重试");
            }
        }
    }

    Ok(ReplaceWithStrmOutcome::Applied {
        file_id: result.file_id,
        version: result.version,
        strm_path,
        deferred_local_deletion: result.deferred_local_deletion,
    })
}

async fn load_transition_lookup(
    state: &ApiState,
    req: &ReplaceWithStrmRequest,
) -> Result<store::library_write::StrmTransitionLookup, ReplaceWithStrmError> {
    let lib_id = req.library_id;
    let root_id = req.root_id.clone();
    let rel = req.relative_path.clone();
    store_read(state, &[store::Db::Library], move |store| {
        store.resolve_strm_transition_target(lib_id, root_id.as_deref(), &rel)
    })
    .await
    .map_err(|e| ReplaceWithStrmError::Busy(e.to_string()))?
    .map_err(map_store_error)
}

async fn check_duplicate_strm(
    state: &ApiState,
    lookup: &store::library_write::StrmTransitionLookup,
    req: &ReplaceWithStrmRequest,
) -> Result<ReplaceWithStrmOutcome, ReplaceWithStrmError> {
    if lookup.file.file_id != req.expected_file_id
        || lookup.strm_from_revision != Some(req.expected_version.revision)
        || lookup.strm_from_source_version.as_deref()
            != Some(req.expected_version.source_version.as_str())
    {
        return Err(ReplaceWithStrmError::Conflict(
            "target .strm does not match expected source file identity/version".into(),
        ));
    }
    let existing_path = lookup.file.path.clone();
    let existing_url = tokio::task::spawn_blocking(move || library::read_strm_url(&existing_path))
        .await
        .map_err(|e| ReplaceWithStrmError::Io(e.to_string()))?;
    let requested_playable = marker::target::parse_strm_url(req.strm_url.as_bytes());
    if let (Some(existing), Some(requested)) =
        (existing_url.as_deref(), requested_playable.as_deref())
        && library::strm_urls_equivalent(existing, requested)
    {
        let drain_state = state.clone();
        match tokio::task::spawn_blocking(move || drain_strm_fact_rewrites(&drain_state)).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                tracing::warn!(%error, "STRM Duplicate 重放时补写 subscribe_facts 未完成");
            }
            Err(error) => {
                tracing::warn!(%error, "STRM Duplicate 重放时补写 subscribe_facts 任务中断");
            }
        }
        return Ok(ReplaceWithStrmOutcome::Duplicate {
            file_id: lookup.file.file_id,
        });
    }
    Err(ReplaceWithStrmError::Conflict(
        "target is already a .strm file with a different URL".into(),
    ))
}

async fn stage_temp_on_disk(
    state: &ApiState,
    transition_id: &str,
    old_path: &Path,
    strm_path: &Path,
    strm_url: &str,
    expected_version: &FileVersion,
    expected_size: Option<u64>,
) -> Result<(LocalFileIdentity, PreparedStrm, TempStrmGuard), ReplaceWithStrmError> {
    let claim_keys = vec![
        state.store.recorded_path_key(&old_path.to_string_lossy()),
        state.store.recorded_path_key(&strm_path.to_string_lossy()),
    ];
    let tid = transition_id.to_string();
    let old_for_prep = old_path.to_path_buf();
    let strm_for_prep = strm_path.to_path_buf();
    let url_for_prep = strm_url.to_string();
    let ver_for_prep = expected_version.clone();
    tokio::task::spawn_blocking(move || {
        prepare_disk_temp(
            &tid,
            &old_for_prep,
            &strm_for_prep,
            &url_for_prep,
            &ver_for_prep,
            expected_size,
            &claim_keys,
        )
    })
    .await
    .map_err(|e| ReplaceWithStrmError::Io(e.to_string()))?
}

fn map_write_err(err: axum::response::Response) -> ReplaceWithStrmError {
    ReplaceWithStrmError::Busy(format!("store write unavailable ({})", err.status()))
}

fn build_register_pending_strm(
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

async fn abort_and_cleanup(
    state: &ApiState,
    transition_id: &str,
    prepared: &PreparedStrm,
    lease: ownership::TransitionLease,
) {
    let store_rb = state.store.clone();
    let staged_rb = prepared.as_staged();
    let tmp_rb = prepared.temp_path.clone();
    let rb_lease = lease.clone();
    let retryable = tokio::task::spawn_blocking(move || {
        let _lease = rb_lease;
        let tmp_res = cleanup_owned_temp(&tmp_rb, &staged_rb);
        let dst_res = rollback_if_owned(&store_rb, &staged_rb);
        matches!(
            &tmp_res,
            Err(ReplaceWithStrmError::Io(_) | ReplaceWithStrmError::Busy(_))
        ) || matches!(
            &dst_res,
            Err(ReplaceWithStrmError::Io(_) | ReplaceWithStrmError::Busy(_))
        )
    })
    .await
    .unwrap_or(true);
    if retryable {
        tracing::warn!(
            transition_id,
            "STRM 前台撤回清理遇暂时错误，保留 staged 意图待恢复重试"
        );
        return;
    }
    let tid = transition_id.to_string();
    let _ = store_write(state, move |store| {
        let _lease = lease;
        store.abort_staged_strm_transition(&tid)
    })
    .await;
}

async fn publish_and_verify_staged(
    old_path: &Path,
    expected_version: &FileVersion,
    expected_size: Option<u64>,
    strm_path: &Path,
    prepared: &PreparedStrm,
    lease: ownership::TransitionLease,
) -> Result<(), ReplaceWithStrmError> {
    let pub_prepared = prepared.clone();
    let pub_dest = strm_path.to_path_buf();
    let pub_old = old_path.to_path_buf();
    let pub_ver = expected_version.clone();
    tokio::task::spawn_blocking(move || {
        let _lease = lease;
        publish_prepared(&pub_prepared, &pub_dest)?;
        verify_staged_target(&pub_prepared.as_staged(), &pub_dest)?;
        verified_local_source(&pub_old, &pub_ver, expected_size)?;
        Ok(())
    })
    .await
    .map_err(|e| ReplaceWithStrmError::Io(e.to_string()))?
}

#[allow(clippy::too_many_arguments)]
async fn execute_registered_transition(
    state: &ApiState,
    transition_id: String,
    delete_local: bool,
    lookup: &store::library_write::StrmTransitionLookup,
    old_path: &Path,
    local_id: &LocalFileIdentity,
    strm_path: &Path,
    prepared: &PreparedStrm,
    temp_guard: TempStrmGuard,
    expected_size: Option<u64>,
    hooks: TransitionHooks,
) -> Result<store::library_write::StrmTransitionResult, ReplaceWithStrmError> {
    let lease = state
        .strm_transitions
        .try_acquire(&transition_id)
        .ok_or_else(|| {
            ReplaceWithStrmError::Conflict(format!(
                "strm transition {transition_id} already active"
            ))
        })?;
    let reg = build_register_pending_strm(
        transition_id.clone(),
        delete_local,
        lookup,
        local_id,
        strm_path,
        prepared,
    );
    let reg_disarm = temp_guard.disarm_handle();
    let reg_lease = lease.clone();
    if let Some(hook) = hooks.before_register {
        hook();
    }
    let reg_done_guard = FnDropGuard(hooks.after_register_attempt);
    let reg_res = store_write(state, move |store| {
        let _done = reg_done_guard;
        let _lease = reg_lease;
        let res = store.register_pending_strm_transition(&reg);
        if res.is_ok() {
            reg_disarm.store(true, Ordering::Release);
        }
        res
    })
    .await;
    match reg_res {
        Ok(Ok(())) => temp_guard.disarm(),
        Ok(Err(err)) => return Err(map_store_error(err)),
        Err(err) => return Err(map_write_err(err)),
    }

    if let Err(err) = publish_and_verify_staged(
        old_path,
        &lookup.file.version,
        expected_size,
        strm_path,
        prepared,
        lease.clone(),
    )
    .await
    {
        abort_and_cleanup(state, &transition_id, prepared, lease).await;
        return Err(err);
    }

    if let Some(hook) = hooks.after_publish {
        hook();
    }

    let tid = transition_id.clone();
    let commit_lease = lease.clone();
    let commit_res = store_write(state, move |store| {
        let _lease = commit_lease;
        store.commit_pending_strm_transition(&tid)
    })
    .await;
    match commit_res {
        Ok(Ok(_)) => {}
        Ok(Err(err)) => {
            abort_and_cleanup(state, &transition_id, prepared, lease).await;
            return Err(map_store_error(err));
        }
        Err(err) => {
            abort_and_cleanup(state, &transition_id, prepared, lease).await;
            return Err(map_write_err(err));
        }
    }

    if let Some(hook) = hooks.after_commit {
        hook();
    }

    let settle_state = state.clone();
    let settle_tid = transition_id.clone();
    let settle_old = old_path.to_path_buf();
    let settle_ver = lookup.file.version.clone();
    let settle_old_id = local_id.clone();
    let settle_strm = strm_path.to_path_buf();
    let settle_staged = prepared.as_staged();
    tokio::task::spawn_blocking(move || {
        let _lease = lease;
        settle_committed_transition(
            &settle_state,
            true,
            &settle_tid,
            &settle_old,
            &settle_ver,
            &settle_old_id,
            delete_local,
            &settle_strm,
            &settle_staged,
        )
    })
    .await
    .map_err(|e| ReplaceWithStrmError::Io(e.to_string()))?
}

/// Test seam to drain queued deletions through the exact production path.
#[doc(hidden)]
pub fn retry_queued_deletions_for_test(state: &ApiState) -> Result<(), store::StoreError> {
    crate::http::file_delete::retry_queued_deletions_for_state(state)
}
