//! Atomic non-clobbering staging and identity-verified rollback for `.strm` transitions.

use std::io::Write;
use std::path::{Path, PathBuf};

use super::{LocalFileIdentity, ReplaceWithStrmError, file_identity_from_meta};
use crate::http::file_delete::transfer_claim;

#[derive(Clone, Debug)]
pub(super) struct StagedStrm {
    pub identity: store::RequiredDeletionTarget,
    pub observation: library::SourceObservation,
}

#[derive(Clone, Debug)]
pub(super) struct PreparedStrm {
    #[allow(dead_code)]
    pub transition_id: String,
    pub temp_path: PathBuf,
    pub identity: store::RequiredDeletionTarget,
    pub observation: library::SourceObservation,
}

impl PreparedStrm {
    pub(super) fn as_staged(&self) -> StagedStrm {
        StagedStrm {
            identity: self.identity.clone(),
            observation: self.observation.clone(),
        }
    }
}

/// Write `strm_url` to a private sibling temp file keyed by `transition_id`, capture its
/// `fstat` identity and playable `.strm` `SourceObservation` from the same open handle,
/// without creating the final destination filename `strm_path`.
pub(super) fn prepare_temp_strm(
    transition_id: &str,
    strm_path: &Path,
    strm_url: &str,
) -> Result<PreparedStrm, ReplaceWithStrmError> {
    let parent = strm_path
        .parent()
        .ok_or_else(|| ReplaceWithStrmError::Invalid("strm_path missing parent dir".into()))?;
    let stem = strm_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("media");
    let tmp_path = parent.join(format!(".{stem}.strm.{transition_id}.tmp"));
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .map_err(|e| {
            ReplaceWithStrmError::Io(format!("failed creating temp {}: {e}", tmp_path.display()))
        })?;
    let res = (|| -> Result<PreparedStrm, ReplaceWithStrmError> {
        file.write_all(strm_url.as_bytes()).map_err(|e| {
            ReplaceWithStrmError::Io(format!("failed writing temp {}: {e}", tmp_path.display()))
        })?;
        file.sync_all().map_err(|e| {
            ReplaceWithStrmError::Io(format!("failed syncing temp {}: {e}", tmp_path.display()))
        })?;
        use std::io::Seek;
        file.seek(std::io::SeekFrom::Start(0)).map_err(|e| {
            ReplaceWithStrmError::Io(format!("failed seeking temp {}: {e}", tmp_path.display()))
        })?;
        let meta = file.metadata().map_err(|e| {
            ReplaceWithStrmError::Io(format!("failed stat temp {}: {e}", tmp_path.display()))
        })?;
        let id = file_identity_from_meta(&meta);
        let observation = library::observe_playable_strm_open_source(strm_path, &file, &meta)
            .map_err(|error| {
                ReplaceWithStrmError::Io(format!(
                    "failed observing {}: {error}",
                    strm_path.display()
                ))
            })?
            .ok_or_else(|| {
                ReplaceWithStrmError::Invalid("strm_url is not a playable HTTP(S) target".into())
            })?;
        drop(file);
        Ok(PreparedStrm {
            transition_id: transition_id.to_string(),
            temp_path: tmp_path.clone(),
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
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    res
}

/// Publish a previously prepared private temp file to `dest` via exclusive hard link.
/// If `dest` already exists, accept it idempotently only when it matches the exact
/// identity and content of `prepared`; never overwrite an unrelated file.
pub(super) fn publish_prepared(
    prepared: &PreparedStrm,
    dest: &Path,
) -> Result<(), ReplaceWithStrmError> {
    match std::fs::hard_link(&prepared.temp_path, dest) {
        Ok(()) => {
            let _ = std::fs::remove_file(&prepared.temp_path);
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            match verify_staged_target(&prepared.as_staged(), dest) {
                Ok(()) => {
                    let _ = std::fs::remove_file(&prepared.temp_path);
                    Ok(())
                }
                Err(ReplaceWithStrmError::Conflict(_)) => Err(ReplaceWithStrmError::Conflict(
                    format!("destination {} already exists on disk", dest.display()),
                )),
                Err(err) => Err(err),
            }
        }
        Err(err) => Err(ReplaceWithStrmError::Io(format!(
            "failed publishing {} exclusively: {err}",
            dest.display()
        ))),
    }
}

/// Remove a private temp file only if it still matches `staged`'s exact identity and
/// content. Returns `Ok(false)` on `NotFound` or ownership mismatch, `Err(Io)` on
/// transient filesystem errors.
pub(super) fn cleanup_owned_temp(
    temp_path: &Path,
    staged: &StagedStrm,
) -> Result<bool, ReplaceWithStrmError> {
    if temp_path.as_os_str().is_empty() {
        return Ok(false);
    }
    match verify_staged_at(staged, temp_path, Path::new(&staged.identity.path)) {
        Ok(()) => {}
        Err(ReplaceWithStrmError::Conflict(_)) => return Ok(false),
        Err(err) => return Err(err),
    }
    match std::fs::remove_file(temp_path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(ReplaceWithStrmError::Io(format!(
            "failed removing temp {}: {err}",
            temp_path.display()
        ))),
    }
}

/// Read-only verification that `path` still refers to the exact regular file
/// identity and playable STRM content observed when staging `staged`.
pub(super) fn verify_staged_target(
    staged: &StagedStrm,
    path: &Path,
) -> Result<(), ReplaceWithStrmError> {
    verify_staged_at(staged, path, path)
}

fn verify_staged_at(
    staged: &StagedStrm,
    actual_path: &Path,
    semantic_path: &Path,
) -> Result<(), ReplaceWithStrmError> {
    let meta = match std::fs::symlink_metadata(actual_path) {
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
    let file = match std::fs::File::open(actual_path) {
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
    let obs = library::observe_playable_strm_open_source(semantic_path, &file, &fmeta)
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
    let after = match std::fs::symlink_metadata(actual_path) {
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
