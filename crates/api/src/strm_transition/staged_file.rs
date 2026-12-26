//! Atomic non-clobbering staging and identity-verified rollback for `.strm` transitions.

use std::io::Write;
use std::path::Path;

use uuid::Uuid;

use super::{LocalFileIdentity, ReplaceWithStrmError, file_identity_from_meta};
use crate::http::file_delete::transfer_claim;

#[derive(Clone, Debug)]
pub(super) struct StagedStrm {
    pub identity: store::RequiredDeletionTarget,
    pub observation: library::SourceObservation,
}

/// Write `strm_url` to a private sibling temp file, capture its `fstat` identity and
/// `SourceObservation` from the same open handle, and publish it exclusively to `strm_path`
/// without overwriting any racing destination.
pub(super) fn publish_exclusive(
    strm_path: &Path,
    strm_url: &str,
) -> Result<StagedStrm, ReplaceWithStrmError> {
    let parent = strm_path
        .parent()
        .ok_or_else(|| ReplaceWithStrmError::Invalid("strm_path missing parent dir".into()))?;
    let stem = strm_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("media");
    let tmp_path = parent.join(format!(".{stem}.strm.{}.tmp", Uuid::new_v4().simple()));
    let res = (|| -> Result<StagedStrm, ReplaceWithStrmError> {
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|e| {
                ReplaceWithStrmError::Io(format!(
                    "failed creating temp {}: {e}",
                    tmp_path.display()
                ))
            })?;
        file.write_all(strm_url.as_bytes()).map_err(|e| {
            ReplaceWithStrmError::Io(format!("failed writing temp {}: {e}", tmp_path.display()))
        })?;
        file.sync_all().map_err(|e| {
            ReplaceWithStrmError::Io(format!("failed syncing temp {}: {e}", tmp_path.display()))
        })?;
        let meta = file.metadata().map_err(|e| {
            ReplaceWithStrmError::Io(format!("failed stat temp {}: {e}", tmp_path.display()))
        })?;
        let id = file_identity_from_meta(&meta);
        let observation =
            library::observe_open_source(strm_path, &file, &meta).map_err(|error| {
                ReplaceWithStrmError::Io(format!(
                    "failed observing {}: {error}",
                    strm_path.display()
                ))
            })?;
        drop(file);
        match std::fs::hard_link(&tmp_path, strm_path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(ReplaceWithStrmError::Conflict(format!(
                    "destination {} already exists on disk",
                    strm_path.display()
                )));
            }
            Err(err) => {
                return Err(ReplaceWithStrmError::Io(format!(
                    "failed publishing {} exclusively: {err}",
                    strm_path.display()
                )));
            }
        }
        Ok(StagedStrm {
            identity: store::RequiredDeletionTarget {
                path: strm_path.to_string_lossy().into_owned(),
                size_bytes: id.size_bytes,
                device: id.device,
                inode: id.inode,
                mtime_ns: id.mtime_ns,
                expected_version: None,
            },
            observation,
        })
    })();
    let _ = std::fs::remove_file(&tmp_path);
    res
}

/// Read-only verification that `path` still refers to the exact regular file
/// identity and playable STRM content observed when staging `staged`.
pub(super) fn verify_staged_target(
    staged: &StagedStrm,
    path: &Path,
) -> Result<(), ReplaceWithStrmError> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(ReplaceWithStrmError::Conflict(
                "staged STRM disappeared before publish".into(),
            ));
        }
        Err(err) => return Err(ReplaceWithStrmError::Io(err.to_string())),
    };
    if !meta.is_file()
        || !matches_required_target(&file_identity_from_meta(&meta), &staged.identity)
    {
        return Err(ReplaceWithStrmError::Conflict(
            "staged STRM identity changed".into(),
        ));
    }
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(ReplaceWithStrmError::Conflict(
                "staged STRM disappeared during verification".into(),
            ));
        }
        Err(err) => return Err(ReplaceWithStrmError::Io(err.to_string())),
    };
    let fmeta = file
        .metadata()
        .map_err(|e| ReplaceWithStrmError::Io(e.to_string()))?;
    if !fmeta.is_file()
        || !matches_required_target(&file_identity_from_meta(&fmeta), &staged.identity)
    {
        return Err(ReplaceWithStrmError::Conflict(
            "staged STRM replaced during verification".into(),
        ));
    }
    let obs = library::observe_playable_strm_open_source(path, &file, &fmeta)
        .map_err(|e| ReplaceWithStrmError::Io(e.to_string()))?;
    let Some(obs) = obs else {
        return Err(ReplaceWithStrmError::Conflict(
            "staged STRM is no longer a readable HTTP(S) target".into(),
        ));
    };
    if obs.source_version != staged.observation.source_version {
        return Err(ReplaceWithStrmError::Conflict(
            "staged STRM content changed".into(),
        ));
    }
    let after = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(ReplaceWithStrmError::Conflict(
                "staged STRM disappeared after verification".into(),
            ));
        }
        Err(err) => return Err(ReplaceWithStrmError::Io(err.to_string())),
    };
    if !after.is_file()
        || !matches_required_target(&file_identity_from_meta(&after), &staged.identity)
    {
        return Err(ReplaceWithStrmError::Conflict(
            "staged STRM identity changed after verification".into(),
        ));
    }
    Ok(())
}

/// Remove the staged `.strm` ONLY if it still matches the exact file object and content
/// created by this request and is not claimed by any ledger row.
pub(super) fn rollback_if_owned(
    store: &store::Store,
    staged: &StagedStrm,
) -> Result<bool, ReplaceWithStrmError> {
    let key = store.recorded_path_key(&staged.identity.path);
    let _guard = transfer_claim(&key).lock();
    let dest = Path::new(&staged.identity.path);
    match verify_staged_target(staged, dest) {
        Ok(()) => {}
        Err(ReplaceWithStrmError::Conflict(_)) => {
            tracing::warn!(path = %dest.display(), "待回滚 STRM 身份或内容已变更，跳过删除以保护新文件");
            return Ok(false);
        }
        Err(err) => return Err(err),
    }
    // Never remove if any ledger row now claims this destination path.
    match store.file_coverage_by_path(&staged.identity.path) {
        Ok(Some(_)) => {
            tracing::warn!(path = %dest.display(), "待回滚 STRM 已被账本认领，保留文件");
            return Ok(false);
        }
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(path = %dest.display(), error = %err, "回滚前无法确认账本状态，保守保留 STRM");
            return Err(ReplaceWithStrmError::Busy(err.to_string()));
        }
    }
    match std::fs::remove_file(dest) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(ReplaceWithStrmError::Io(err.to_string())),
    }
}

fn matches_required_target(id: &LocalFileIdentity, target: &store::RequiredDeletionTarget) -> bool {
    id.size_bytes == target.size_bytes
        && id.device == target.device
        && id.inode == target.inode
        && id.mtime_ns == target.mtime_ns
}
