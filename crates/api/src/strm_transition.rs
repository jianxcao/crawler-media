//! Cloud-agnostic in-place transition from a published local file to `.strm`.
//!
//! Disk IO (observing the local file, atomically writing `<stem>.strm`, and
//! unlinking the old local file when idle) runs strictly outside database locks.

use std::path::{Path, PathBuf};

use domain::{FileVersion, LedgerId, LibraryId};
use store::library_write::{DeferredLocalDeletion, WriteScope};

mod staged_file;
use staged_file::{StagedStrm, publish_exclusive, rollback_if_owned};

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
    let lmeta = std::fs::symlink_metadata(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ReplaceWithStrmError::NotFound(format!("local file missing: {e}"))
        } else {
            ReplaceWithStrmError::Io(format!("stat local file failed: {e}"))
        }
    })?;
    if !lmeta.is_file() {
        return Err(ReplaceWithStrmError::Conflict(
            "source path is not a regular file".into(),
        ));
    }
    let path_id = file_identity_from_meta(&lmeta);
    let file = std::fs::File::open(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ReplaceWithStrmError::NotFound(format!("local file missing: {e}"))
        } else {
            ReplaceWithStrmError::Io(format!("open local file failed: {e}"))
        }
    })?;
    let meta = file
        .metadata()
        .map_err(|e| ReplaceWithStrmError::Io(format!("fstat local file failed: {e}")))?;
    if !meta.is_file() {
        return Err(ReplaceWithStrmError::Conflict(
            "source path is not a regular file".into(),
        ));
    }
    let fd_id = file_identity_from_meta(&meta);
    if fd_id.device != path_id.device || fd_id.inode != path_id.inode {
        return Err(ReplaceWithStrmError::Conflict(
            "local source changed during verification".into(),
        ));
    }
    let observed = library::observe_open_source(path, &file, &meta)
        .map_err(|e| ReplaceWithStrmError::Io(format!("observe local source failed: {e}")))?;
    if observed.source_version != expected.source_version
        || expected_size.is_some_and(|size| size != meta.len())
    {
        return Err(ReplaceWithStrmError::Conflict(
            "local source changed".into(),
        ));
    }
    Ok(fd_id)
}

fn prepare_disk_strm(
    store: &store::Store,
    old_path: &Path,
    strm_path: &Path,
    strm_url: &str,
    expected_version: &FileVersion,
    expected_size_bytes: Option<u64>,
    claim_keys: &[String],
) -> Result<(LocalFileIdentity, StagedStrm), ReplaceWithStrmError> {
    let mut keys = claim_keys.to_vec();
    keys.sort();
    keys.dedup();
    let _guards: Vec<_> = keys.iter().map(|k| transfer_claim(k).lock()).collect();

    let local_id = verified_local_source(old_path, expected_version, expected_size_bytes)?;
    let staged = publish_exclusive(strm_path, strm_url)?;
    // Re-check local source wasn't swapped right before we published; if it was, roll back cleanly.
    if let Err(err) = verified_local_source(old_path, expected_version, expected_size_bytes) {
        drop(_guards);
        let _ = rollback_if_owned(store, &staged);
        return Err(err);
    }
    Ok((local_id, staged))
}

pub async fn replace_with_strm(
    state: &ApiState,
    req: ReplaceWithStrmRequest,
) -> Result<ReplaceWithStrmOutcome, ReplaceWithStrmError> {
    validate_strm_url(&req.strm_url)?;
    let _lease = state
        .acquire_library_work(&req.library_id.to_string())
        .map_err(|e| ReplaceWithStrmError::Conflict(e.to_string()))?;

    let lookup = load_transition_lookup(state, &req).await?;
    if lookup.is_strm {
        return check_duplicate_strm(&lookup, &req).await;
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

    let old_path = lookup.file.path.clone();
    let strm_path = old_path.with_extension("strm");
    let (local_id, staged) = stage_strm_on_disk(
        state,
        &old_path,
        &strm_path,
        &req.strm_url,
        &lookup.file.version,
        req.expected_size_bytes,
    )
    .await?;

    let defer_target = DeferredLocalDeletion {
        path: old_path.clone(),
        size_bytes: local_id.size_bytes,
        device: local_id.device,
        inode: local_id.inode,
        mtime_ns: local_id.mtime_ns,
        require_target: staged.identity.clone(),
    };
    let result = commit_strm_transition(
        state,
        &req,
        &lookup,
        &strm_path,
        &staged,
        req.delete_local.then_some(defer_target),
    )
    .await?;

    rewrite_subscribe_facts_best_effort(state, lookup.file.media_id, &old_path, &strm_path).await;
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
        return Ok(ReplaceWithStrmOutcome::Duplicate {
            file_id: lookup.file.file_id,
        });
    }
    Err(ReplaceWithStrmError::Conflict(
        "target is already a .strm file with a different URL".into(),
    ))
}

async fn stage_strm_on_disk(
    state: &ApiState,
    old_path: &Path,
    strm_path: &Path,
    strm_url: &str,
    expected_version: &FileVersion,
    expected_size: Option<u64>,
) -> Result<(LocalFileIdentity, StagedStrm), ReplaceWithStrmError> {
    let claim_keys = vec![
        state.store.recorded_path_key(&old_path.to_string_lossy()),
        state.store.recorded_path_key(&strm_path.to_string_lossy()),
    ];
    let store = state.store.clone();
    let old_for_prep = old_path.to_path_buf();
    let strm_for_prep = strm_path.to_path_buf();
    let url_for_prep = strm_url.to_string();
    let ver_for_prep = expected_version.clone();
    tokio::task::spawn_blocking(move || {
        prepare_disk_strm(
            &store,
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

async fn commit_strm_transition(
    state: &ApiState,
    req: &ReplaceWithStrmRequest,
    lookup: &store::library_write::StrmTransitionLookup,
    strm_path: &Path,
    staged: &StagedStrm,
    defer_for_db: Option<DeferredLocalDeletion>,
) -> Result<store::library_write::StrmTransitionResult, ReplaceWithStrmError> {
    let scope = WriteScope {
        library_id: req.library_id,
        config_revision: lookup.config_revision,
    };
    let expected_ver = lookup.file.version.clone();
    let file_id = lookup.file.file_id;
    let strm_for_db = strm_path.to_path_buf();
    let obs_for_db = staged.observation.clone();
    let now_ms = crate::job_loop::unix_now().saturating_mul(1_000);
    match store_write(state, move |store| {
        store.transition_file_to_strm(
            &scope,
            file_id,
            &expected_ver,
            &strm_for_db,
            &obs_for_db,
            defer_for_db.as_ref(),
            now_ms,
        )
    })
    .await
    {
        Ok(Ok(res)) => Ok(res),
        Ok(Err(err)) => {
            let store_rb = state.store.clone();
            let staged_rb = staged.clone();
            let _ =
                tokio::task::spawn_blocking(move || rollback_if_owned(&store_rb, &staged_rb)).await;
            Err(map_store_error(err))
        }
        Err(err) => {
            let store_rb = state.store.clone();
            let staged_rb = staged.clone();
            let _ =
                tokio::task::spawn_blocking(move || rollback_if_owned(&store_rb, &staged_rb)).await;
            Err(ReplaceWithStrmError::Busy(format!(
                "store write unavailable ({})",
                err.status()
            )))
        }
    }
}

async fn rewrite_subscribe_facts_best_effort(
    state: &ApiState,
    media_id: domain::MediaId,
    old_path: &Path,
    strm_path: &Path,
) {
    let from = old_path.to_string_lossy().into_owned();
    let to = strm_path.to_string_lossy().into_owned();
    let res = store_write(state, move |store| {
        store.rewrite_fact_paths(media_id, &from, &to)
    })
    .await;
    match res {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            tracing::warn!(%media_id, error = %err, "STRM 转换后更新 subscribe_facts 路径失败");
        }
        Err(err) => {
            tracing::warn!(%media_id, status = %err.status(), "STRM 转换后 subscribe_facts 写入繁忙");
        }
    }
}

/// Test seam to drain queued deletions through the exact production path.
#[doc(hidden)]
pub fn retry_queued_deletions_for_test(state: &ApiState) -> Result<(), store::StoreError> {
    crate::http::file_delete::retry_queued_deletions_for_state(state)
}
