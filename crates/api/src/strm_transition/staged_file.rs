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
            },
            observation,
        })
    })();
    let _ = std::fs::remove_file(&tmp_path);
    res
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
    let meta = match std::fs::symlink_metadata(dest) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            tracing::warn!(path = %dest.display(), error = %err, "无法读取待回滚 STRM 身份，保守保留文件");
            return Err(ReplaceWithStrmError::Io(err.to_string()));
        }
    };
    if !meta.is_file() {
        tracing::warn!(path = %dest.display(), "待回滚 STRM 已不是普通文件，保守保留");
        return Ok(false);
    }
    let current = file_identity_from_meta(&meta);
    if !matches_required_target(&current, &staged.identity) {
        tracing::warn!(path = %dest.display(), "待回滚 STRM 身份已变更，跳过删除以保护新文件");
        return Ok(false);
    }
    let file = match std::fs::File::open(dest) {
        Ok(f) => f,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            tracing::warn!(path = %dest.display(), error = %err, "无法打开待回滚 STRM 校验内容，保守保留");
            return Err(ReplaceWithStrmError::Io(err.to_string()));
        }
    };
    let fmeta = match file.metadata() {
        Ok(m) => m,
        Err(err) => {
            tracing::warn!(path = %dest.display(), error = %err, "无法 fstat 待回滚 STRM，保守保留");
            return Err(ReplaceWithStrmError::Io(err.to_string()));
        }
    };
    if !matches_required_target(&file_identity_from_meta(&fmeta), &staged.identity) {
        tracing::warn!(path = %dest.display(), "待回滚 STRM 打开期间被替换，跳过删除");
        return Ok(false);
    }
    let obs = match library::observe_open_source(dest, &file, &fmeta) {
        Ok(obs) => obs,
        Err(err) => {
            tracing::warn!(path = %dest.display(), error = %err, "待回滚 STRM 内容校验失败，保守保留");
            return Err(ReplaceWithStrmError::Io(err.to_string()));
        }
    };
    if obs.source_version != staged.observation.source_version {
        tracing::warn!(path = %dest.display(), "待回滚 STRM 内容版本已变更，跳过删除以保护新文件");
        return Ok(false);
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
