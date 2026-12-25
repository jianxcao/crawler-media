//! Cloud-agnostic in-place transition from a published local file to `.strm`.
//!
//! Disk IO (observing the local file, atomically writing `<stem>.strm`, and
//! unlinking the old local file when idle) runs strictly outside database locks.

use std::io::Write;
use std::path::{Path, PathBuf};

use domain::{FileVersion, LedgerId, LibraryId};
use store::library_write::{DeferredLocalDeletion, WriteScope};
use uuid::Uuid;

use crate::http::file_delete::transfer_claim;
use crate::http::store_wait::{store_read, store_write};
use crate::management::ApiState;

const MAX_STRM_URL_BYTES: usize = 8192;

#[derive(Clone, Debug)]
pub struct ReplaceWithStrmRequest {
    pub library_id: LibraryId,
    pub root_id: Option<String>,
    pub relative_path: String,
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
        || raw
            .chars()
            .any(|c| c.is_control() || c == '\r' || c == '\n')
    {
        return Err(ReplaceWithStrmError::Invalid(
            "strm_url must be non-empty, <= 8192 bytes, and free of control characters".into(),
        ));
    }
    let parsed = url::Url::parse(raw)
        .map_err(|e| ReplaceWithStrmError::Invalid(format!("invalid strm_url: {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ReplaceWithStrmError::Invalid(
            "strm_url scheme must be http or https".into(),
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
struct LocalFileIdentity {
    size_bytes: u64,
    device: u64,
    inode: u64,
    mtime_ns: i64,
}

fn capture_local_identity(path: &Path) -> Result<LocalFileIdentity, ReplaceWithStrmError> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| ReplaceWithStrmError::NotFound(format!("local file missing: {e}")))?;
    if !meta.is_file() {
        return Err(ReplaceWithStrmError::Conflict(
            "source path is not a regular file".into(),
        ));
    }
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
    Ok(LocalFileIdentity {
        size_bytes: meta.len(),
        device,
        inode,
        mtime_ns,
    })
}

fn write_strm_atomic(strm_path: &Path, strm_url: &str) -> Result<(), ReplaceWithStrmError> {
    if strm_path.exists() {
        return Err(ReplaceWithStrmError::Conflict(format!(
            "destination {} already exists on disk",
            strm_path.display()
        )));
    }
    let parent = strm_path
        .parent()
        .ok_or_else(|| ReplaceWithStrmError::Invalid("strm_path missing parent dir".into()))?;
    let stem = strm_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("media");
    let tmp_path = parent.join(format!(".{stem}.strm.{}.tmp", Uuid::new_v4().simple()));
    let write_res = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(strm_url.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp_path, strm_path)?;
        Ok(())
    })();
    if let Err(error) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(ReplaceWithStrmError::Io(format!(
            "failed writing {}: {error}",
            strm_path.display()
        )));
    }
    Ok(())
}

fn remove_verified_local(path: &Path, expected: &LocalFileIdentity) -> Result<bool, String> {
    let current = match capture_local_identity(path) {
        Ok(id) => id,
        Err(ReplaceWithStrmError::NotFound(_)) => return Ok(true),
        Err(error) => return Err(error.to_string()),
    };
    if current.size_bytes != expected.size_bytes
        || current.device != expected.device
        || current.inode != expected.inode
        || current.mtime_ns != expected.mtime_ns
    {
        tracing::warn!(path = %path.display(), "本地文件身份在转换后发生变化，跳过删除以保护新文件");
        return Ok(false);
    }
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error.to_string()),
    }
}

fn prepare_disk_strm(
    old_path: &Path,
    strm_path: &Path,
    strm_url: &str,
    expected_size_bytes: Option<u64>,
    claim_keys: &[String],
) -> Result<(LocalFileIdentity, library::SourceObservation), ReplaceWithStrmError> {
    let mut keys = claim_keys.to_vec();
    keys.sort();
    keys.dedup();
    let _guards: Vec<_> = keys.iter().map(|k| transfer_claim(k).lock()).collect();

    let local_id = capture_local_identity(old_path)?;
    if let Some(expected) = expected_size_bytes
        && local_id.size_bytes != expected
    {
        return Err(ReplaceWithStrmError::Conflict(format!(
            "expected_size_bytes mismatch: expected {expected}, got {}",
            local_id.size_bytes
        )));
    }
    write_strm_atomic(strm_path, strm_url)?;
    let obs = match library::observe_source(strm_path) {
        Ok(obs) => obs,
        Err(error) => {
            let _ = std::fs::remove_file(strm_path);
            return Err(ReplaceWithStrmError::Io(format!(
                "failed observing {}: {error}",
                strm_path.display()
            )));
        }
    };
    Ok((local_id, obs))
}

pub async fn replace_with_strm(
    state: &ApiState,
    req: ReplaceWithStrmRequest,
) -> Result<ReplaceWithStrmOutcome, ReplaceWithStrmError> {
    validate_strm_url(&req.strm_url)?;
    let _lease = state
        .acquire_library_work(&req.library_id.to_string())
        .map_err(|e| ReplaceWithStrmError::Conflict(e.to_string()))?;

    let lib_id = req.library_id;
    let root_id = req.root_id.clone();
    let rel = req.relative_path.clone();
    let lookup = store_read(state, &[store::Db::Library], move |store| {
        store.resolve_strm_transition_target(lib_id, root_id.as_deref(), &rel)
    })
    .await
    .map_err(|e| ReplaceWithStrmError::Busy(e.to_string()))?
    .map_err(map_store_error)?;

    if lookup.is_strm {
        let existing_path = lookup.file.path.clone();
        let existing_url =
            tokio::task::spawn_blocking(move || library::read_strm_url(&existing_path))
                .await
                .map_err(|e| ReplaceWithStrmError::Io(e.to_string()))?;
        if existing_url
            .as_deref()
            .is_some_and(|u| library::strm_urls_equivalent(u, &req.strm_url))
        {
            return Ok(ReplaceWithStrmOutcome::Duplicate {
                file_id: lookup.file.file_id,
            });
        }
        return Err(ReplaceWithStrmError::Conflict(
            "target is already a .strm file with a different URL".into(),
        ));
    }

    let old_path = lookup.file.path.clone();
    let strm_path = old_path.with_extension("strm");
    let claim_keys = vec![
        state.store.recorded_path_key(&old_path.to_string_lossy()),
        state.store.recorded_path_key(&strm_path.to_string_lossy()),
    ];
    let old_for_prep = old_path.clone();
    let strm_for_prep = strm_path.clone();
    let url_for_prep = req.strm_url.clone();
    let expected_size = req.expected_size_bytes;
    let (local_id, strm_obs) = tokio::task::spawn_blocking(move || {
        prepare_disk_strm(
            &old_for_prep,
            &strm_for_prep,
            &url_for_prep,
            expected_size,
            &claim_keys,
        )
    })
    .await
    .map_err(|e| ReplaceWithStrmError::Io(e.to_string()))??;

    let scope = WriteScope {
        library_id: req.library_id,
        config_revision: lookup.config_revision,
    };
    let expected_ver = lookup.file.version.clone();
    let file_id = lookup.file.file_id;
    let defer_target = DeferredLocalDeletion {
        path: old_path.clone(),
        size_bytes: local_id.size_bytes,
        device: local_id.device,
        inode: local_id.inode,
        mtime_ns: local_id.mtime_ns,
    };
    let strm_for_db = strm_path.clone();
    let obs_for_db = strm_obs.clone();
    let delete_local = req.delete_local;
    let defer_for_db = delete_local.then(|| defer_target.clone());
    let now_ms = crate::job_loop::unix_now().saturating_mul(1_000);
    let db_res = store_write(state, move |store| {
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
    .await;

    let result = match db_res {
        Ok(Ok(res)) => res,
        Ok(Err(err)) => {
            let rm_path = strm_path.clone();
            let _ = tokio::task::spawn_blocking(move || std::fs::remove_file(rm_path)).await;
            return Err(map_store_error(err));
        }
        Err(err) => {
            let rm_path = strm_path.clone();
            let _ = tokio::task::spawn_blocking(move || std::fs::remove_file(rm_path)).await;
            return Err(ReplaceWithStrmError::Busy(format!(
                "store write unavailable ({})",
                err.status()
            )));
        }
    };

    if delete_local && !result.deferred_local_deletion {
        let old_for_rm = old_path.clone();
        let id_for_rm = local_id.clone();
        let rm_res =
            tokio::task::spawn_blocking(move || remove_verified_local(&old_for_rm, &id_for_rm))
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r);
        if let Err(error) = rm_res {
            tracing::warn!(path = %old_path.display(), %error, "STRM 转换后删除本地文件失败，转入延迟清理队列");
            let fallback_target = defer_target;
            let _ = store_write(state, move |store| {
                store.enqueue_deferred_strm_local_deletion(lib_id, file_id, &fallback_target)
            })
            .await;
        }
    }

    Ok(ReplaceWithStrmOutcome::Applied {
        file_id: result.file_id,
        version: result.version,
        strm_path,
        deferred_local_deletion: result.deferred_local_deletion,
    })
}

/// Test seam to drain queued deletions through the exact production path.
#[doc(hidden)]
pub fn retry_queued_deletions_for_test(state: &ApiState) -> Result<(), store::StoreError> {
    crate::http::file_delete::retry_queued_deletions_for_state(state)
}
