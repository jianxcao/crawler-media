//! Durable two-phase intent records for in-place `.strm` transitions.
//!
//! Keeps a transition recoverable across crashes and detects disk races occurring
//! while waiting for the Library writer without prematurely creating deletion intents.

use std::path::PathBuf;

use domain::{FileVersion, LedgerId, LibraryId, MediaId};
use rusqlite::{OptionalExtension, params};

use super::{
    StrmTransitionResult, active_local_playback_in_tx, apply_strm_transition_updates,
    ensure_config_revision, ensure_library_writable, reduce_library_media, validate_transition_row,
};
use crate::pending_file_deletions::enqueue_deferred_strm_local_deletion_in_tx;
use crate::{LibraryConnection, Store, StoreError};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingStrmPhase {
    Staged,
    Committed,
}

impl PendingStrmPhase {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Staged => "staged",
            Self::Committed => "committed",
        }
    }

    pub(super) fn from_db(raw: &str) -> rusqlite::Result<Self> {
        match raw {
            "staged" => Ok(Self::Staged),
            "committed" => Ok(Self::Committed),
            _ => Err(rusqlite::Error::InvalidColumnType(
                0,
                format!("unknown pending_strm_transitions phase: {raw}"),
                rusqlite::types::Type::Text,
            )),
        }
    }
}

#[derive(Clone, Debug)]
pub struct RegisterPendingStrmTransition {
    pub transition_id: String,
    pub library_id: LibraryId,
    pub config_revision: i64,
    pub file_id: LedgerId,
    pub expected: FileVersion,
    pub old_size: u64,
    pub old_device: u64,
    pub old_inode: u64,
    pub old_mtime_ns: i64,
    pub temp_path: PathBuf,
    pub strm_path: PathBuf,
    pub strm_size: u64,
    pub strm_device: u64,
    pub strm_inode: u64,
    pub strm_mtime_ns: i64,
    pub strm_source_version: String,
    pub strm_content_digest: Option<String>,
    pub delete_local: bool,
    pub created_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingStrmActionSource {
    pub plugin_id: String,
    pub action_id: String,
    pub relative_path: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingPluginActionReceipt {
    pub plugin_id: String,
    pub action_id: String,
    pub action_kind: String,
    pub library_id: Option<String>,
    pub root_id: Option<String>,
    pub relative_path: Option<String>,
    pub outcome: String,
    pub detail: Option<String>,
    pub created_at_ms: i64,
}

#[derive(Clone, Debug)]
pub struct PendingStrmTransition {
    pub transition_id: String,
    pub library_id: LibraryId,
    pub root_id: String,
    pub config_revision: i64,
    pub file_id: LedgerId,
    pub expected: FileVersion,
    pub old_path: PathBuf,
    pub old_source_digest: Option<String>,
    pub old_size: u64,
    pub old_device: u64,
    pub old_inode: u64,
    pub old_mtime_ns: i64,
    pub temp_path: PathBuf,
    pub strm_path: PathBuf,
    pub strm_size: u64,
    pub strm_device: u64,
    pub strm_inode: u64,
    pub strm_mtime_ns: i64,
    pub strm_source_version: String,
    pub strm_content_digest: Option<String>,
    pub delete_local: bool,
    pub phase: PendingStrmPhase,
    pub committed_revision: Option<i64>,
    pub action_source: Option<PendingStrmActionSource>,
    pub created_at_ms: i64,
}

const COLS: &str =
    "transition_id, library_id, root_id, config_revision, file_id, expected_revision,
    expected_source_version, old_path, old_source_digest, old_size, old_device, old_inode,
    old_mtime_ns, temp_path, strm_path, strm_size, strm_device, strm_inode, strm_mtime_ns,
    strm_source_version, strm_content_digest, delete_local, phase, committed_revision,
    action_plugin_id, action_id, action_relative_path, created_at_ms";

fn map_pending(r: &rusqlite::Row<'_>) -> rusqlite::Result<PendingStrmTransition> {
    let lib_raw: String = r.get(1)?;
    let fid_raw: String = r.get(4)?;
    let phase_raw: String = r.get(22)?;
    let parse_err = |col, e: Box<dyn std::error::Error + Send + Sync>| {
        rusqlite::Error::FromSqlConversionFailure(col, rusqlite::types::Type::Text, e)
    };
    Ok(PendingStrmTransition {
        transition_id: r.get(0)?,
        library_id: lib_raw.parse().map_err(|e| parse_err(1, Box::new(e)))?,
        root_id: r.get(2)?,
        config_revision: r.get(3)?,
        file_id: fid_raw.parse().map_err(|e| parse_err(4, Box::new(e)))?,
        expected: FileVersion {
            revision: r.get(5)?,
            source_version: r.get(6)?,
        },
        old_path: PathBuf::from(r.get::<_, String>(7)?),
        old_source_digest: r.get(8)?,
        old_size: r.get::<_, i64>(9)? as u64,
        old_device: r.get::<_, i64>(10)? as u64,
        old_inode: r.get::<_, i64>(11)? as u64,
        old_mtime_ns: r.get(12)?,
        temp_path: PathBuf::from(r.get::<_, String>(13)?),
        strm_path: PathBuf::from(r.get::<_, String>(14)?),
        strm_size: r.get::<_, i64>(15)? as u64,
        strm_device: r.get::<_, i64>(16)? as u64,
        strm_inode: r.get::<_, i64>(17)? as u64,
        strm_mtime_ns: r.get(18)?,
        strm_source_version: r.get(19)?,
        strm_content_digest: r.get(20)?,
        delete_local: r.get::<_, i64>(21)? != 0,
        phase: PendingStrmPhase::from_db(&phase_raw)?,
        committed_revision: r.get(23)?,
        action_source: match (
            r.get::<_, Option<String>>(24)?,
            r.get::<_, Option<String>>(25)?,
            r.get::<_, Option<String>>(26)?,
        ) {
            (Some(plugin_id), Some(action_id), rel) => Some(PendingStrmActionSource {
                plugin_id,
                action_id,
                relative_path: rel.unwrap_or_default(),
            }),
            _ => None,
        },
        created_at_ms: r.get(27)?,
    })
}

pub(super) fn load_pending(
    tx: &rusqlite::Connection,
    transition_id: &str,
) -> Result<Option<PendingStrmTransition>, StoreError> {
    tx.query_row(
        &format!("SELECT {COLS} FROM pending_strm_transitions WHERE transition_id = ?1"),
        [transition_id],
        map_pending,
    )
    .optional()
    .map_err(Into::into)
}

impl PendingStrmTransition {
    pub fn deferred_local_deletion(
        &self,
        expected_target_version: FileVersion,
    ) -> super::DeferredLocalDeletion {
        super::DeferredLocalDeletion {
            path: self.old_path.clone(),
            size_bytes: self.old_size,
            device: self.old_device,
            inode: self.old_inode,
            mtime_ns: self.old_mtime_ns,
            require_target: crate::RequiredDeletionTarget {
                path: self.strm_path.to_string_lossy().into_owned(),
                size_bytes: self.strm_size,
                device: self.strm_device,
                inode: self.strm_inode,
                mtime_ns: self.strm_mtime_ns,
                expected_version: Some(expected_target_version),
            },
        }
    }
}

impl Store {
    pub fn register_pending_strm_transition(
        &self,
        req: &RegisterPendingStrmTransition,
    ) -> Result<(), StoreError> {
        self.register_pending_strm_transition_with_action(req, None)
    }

    pub fn register_pending_strm_transition_with_action(
        &self,
        req: &RegisterPendingStrmTransition,
        action: Option<&PendingStrmActionSource>,
    ) -> Result<(), StoreError> {
        self.with_library_write(|db| db.register_pending_strm_transition_with_action(req, action))
    }

    pub fn list_pending_plugin_action_receipts(
        &self,
        limit: usize,
    ) -> Result<Vec<PendingPluginActionReceipt>, StoreError> {
        self.with_library_read(|db| db.list_pending_plugin_action_receipts(limit))
    }

    pub fn delete_pending_plugin_action_receipt(
        &self,
        plugin_id: &str,
        action_id: &str,
    ) -> Result<bool, StoreError> {
        self.with_library_write(|db| db.delete_pending_plugin_action_receipt(plugin_id, action_id))
    }

    pub fn abort_staged_strm_transition(&self, transition_id: &str) -> Result<bool, StoreError> {
        self.with_library_write(|db| db.abort_staged_strm_transition(transition_id))
    }

    pub fn commit_pending_strm_transition(
        &self,
        transition_id: &str,
    ) -> Result<FileVersion, StoreError> {
        self.with_library_write(|db| db.commit_pending_strm_transition(transition_id))
    }

    pub fn confirm_committed_strm_transition(
        &self,
        transition_id: &str,
        enqueue_local_deletion: bool,
        review_old_path: bool,
    ) -> Result<StrmTransitionResult, StoreError> {
        self.with_library_write(|db| {
            db.confirm_committed_strm_transition(
                transition_id,
                enqueue_local_deletion,
                review_old_path,
            )
        })
    }

    pub fn revert_committed_strm_transition(
        &self,
        transition_id: &str,
    ) -> Result<bool, StoreError> {
        self.with_library_write(|db| db.revert_committed_strm_transition(transition_id))
    }

    pub fn retire_superseded_committed_strm_transition(
        &self,
        transition_id: &str,
    ) -> Result<bool, StoreError> {
        self.with_library_write(|db| db.retire_superseded_committed_strm_transition(transition_id))
    }

    pub fn list_pending_strm_transitions(&self) -> Result<Vec<PendingStrmTransition>, StoreError> {
        self.with_library_read(|db| db.list_pending_strm_transitions())
    }

    pub fn read_pending_transition(
        &self,
        transition_id: &str,
    ) -> Result<Option<PendingStrmTransition>, StoreError> {
        self.with_library_read(|db| db.read_pending_transition(transition_id))
    }
}

impl LibraryConnection<'_> {
    pub fn register_pending_strm_transition(
        &self,
        req: &RegisterPendingStrmTransition,
    ) -> Result<(), StoreError> {
        self.register_pending_strm_transition_with_action(req, None)
    }

    pub fn register_pending_strm_transition_with_action(
        &self,
        req: &RegisterPendingStrmTransition,
        action: Option<&PendingStrmActionSource>,
    ) -> Result<(), StoreError> {
        if !super::is_strm_path(&req.strm_path) || !req.strm_path.is_absolute() {
            return Err(StoreError::Invalid(
                "strm_path must be an absolute .strm path".into(),
            ));
        }
        let tx = crate::write_tx(self.library)?;
        let lib_str = req.library_id.to_string();
        let scope = super::WriteScope {
            library_id: req.library_id,
            config_revision: req.config_revision,
        };
        ensure_library_writable(&tx, &lib_str)?;
        ensure_config_revision(&tx, &scope)?;
        let fid_str = req.file_id.to_string();
        let already_pending: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pending_strm_transitions WHERE file_id = ?1)",
            [&fid_str],
            |r| r.get(0),
        )?;
        if already_pending {
            return Err(StoreError::Protected(format!(
                "STRM transition already pending for file {fid_str}"
            )));
        }
        let row = validate_transition_row(&tx, &fid_str, &lib_str, &req.expected, &req.strm_path)?;
        let (old_path_key, old_digest): (String, Option<String>) = tx.query_row(
            "SELECT path_key, source_digest FROM library_files WHERE file_id = ?1",
            [&fid_str],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let strm_path_str = req.strm_path.to_string_lossy();
        let strm_path_key = crate::path_key::canonical_recorded_key(&tx, &strm_path_str);
        if super::scan_guard::transition_holds_path_key(&tx, &old_path_key)?
            || super::scan_guard::transition_holds_path_key(&tx, &strm_path_key)?
        {
            return Err(StoreError::Protected(format!(
                "STRM transition already holds path for file {fid_str}"
            )));
        }
        tx.execute(
            "INSERT INTO pending_strm_transitions (
                transition_id, library_id, root_id, config_revision, file_id,
                expected_revision, expected_source_version,
                old_path, old_path_key, old_source_digest, old_size, old_device, old_inode, old_mtime_ns,
                temp_path, strm_path, strm_path_key, strm_size, strm_device, strm_inode, strm_mtime_ns,
                strm_source_version, strm_content_digest,
                delete_local, phase, committed_revision,
                action_plugin_id, action_id, action_relative_path, created_at_ms
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,NULL,?26,?27,?28,?29)",
            params![
                req.transition_id,
                lib_str,
                row.root_id,
                req.config_revision,
                fid_str,
                req.expected.revision,
                req.expected.source_version,
                row.display_path,
                old_path_key,
                old_digest,
                req.old_size as i64,
                req.old_device as i64,
                req.old_inode as i64,
                req.old_mtime_ns,
                req.temp_path.to_string_lossy(),
                strm_path_str,
                strm_path_key,
                req.strm_size as i64,
                req.strm_device as i64,
                req.strm_inode as i64,
                req.strm_mtime_ns,
                req.strm_source_version,
                req.strm_content_digest,
                req.delete_local,
                PendingStrmPhase::Staged.as_str(),
                action.map(|a| a.plugin_id.as_str()),
                action.map(|a| a.action_id.as_str()),
                action.map(|a| a.relative_path.as_str()),
                req.created_at_ms,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn abort_staged_strm_transition(&self, transition_id: &str) -> Result<bool, StoreError> {
        let tx = crate::write_tx(self.library)?;
        let changed = tx.execute(
            "DELETE FROM pending_strm_transitions WHERE transition_id = ?1 AND phase = 'staged'",
            [transition_id],
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    pub fn commit_pending_strm_transition(
        &self,
        transition_id: &str,
    ) -> Result<FileVersion, StoreError> {
        let tx = crate::write_tx(self.library)?;
        let pending = load_pending(&tx, transition_id)?
            .ok_or_else(|| StoreError::Missing(format!("strm transition {transition_id}")))?;
        if pending.phase != PendingStrmPhase::Staged {
            return Err(StoreError::Protected(
                "strm transition is no longer staged".into(),
            ));
        }
        let lib_str = pending.library_id.to_string();
        let scope = super::WriteScope {
            library_id: pending.library_id,
            config_revision: pending.config_revision,
        };
        ensure_library_writable(&tx, &lib_str)?;
        ensure_config_revision(&tx, &scope)?;
        let fid_str = pending.file_id.to_string();
        let row = validate_transition_row(
            &tx,
            &fid_str,
            &lib_str,
            &pending.expected,
            &pending.strm_path,
        )?;
        let expected_old_key =
            crate::path_key::canonical_recorded_key(&tx, &pending.old_path.to_string_lossy());
        if row.root_id != pending.root_id || row.path_key != expected_old_key {
            return Err(StoreError::Protected(format!(
                "file {fid_str} ownership changed before STRM commit"
            )));
        }
        let media_id: MediaId = row.media_id.parse()?;
        let new_revision = row.file_revision + 1;
        let obs = library::SourceObservation {
            source_version: pending.strm_source_version.clone(),
            content_digest: pending.strm_content_digest.clone(),
            size_bytes: Some(pending.strm_size),
            created_ns: None,
            modified_ns: Some(pending.strm_mtime_ns),
        };
        let strm_str = pending.strm_path.to_string_lossy().into_owned();
        apply_strm_transition_updates(
            &tx,
            &fid_str,
            &row.display_path,
            &pending.expected,
            &strm_str,
            new_revision,
            &pending.strm_source_version,
            &obs,
        )?;
        reduce_library_media(&tx, pending.library_id, media_id)?;
        tx.execute(
            "UPDATE pending_strm_transitions
             SET phase = 'committed', committed_revision = ?2
             WHERE transition_id = ?1 AND phase = 'staged'",
            params![transition_id, new_revision],
        )?;
        tx.commit()?;
        Ok(FileVersion {
            revision: new_revision,
            source_version: pending.strm_source_version,
        })
    }

    pub fn confirm_committed_strm_transition(
        &self,
        transition_id: &str,
        enqueue_local_deletion: bool,
        review_old_path: bool,
    ) -> Result<StrmTransitionResult, StoreError> {
        let tx = crate::write_tx(self.library)?;
        let pending = load_pending(&tx, transition_id)?
            .ok_or_else(|| StoreError::Missing(format!("strm transition {transition_id}")))?;
        if pending.phase != PendingStrmPhase::Committed {
            return Err(StoreError::Protected(
                "strm transition is not committed".into(),
            ));
        }
        let committed_rev = pending
            .committed_revision
            .ok_or_else(|| StoreError::Invalid("committed_revision missing".into()))?;
        let fid_str = pending.file_id.to_string();
        super::super::rename_guard::ensure_no_live_rename(&tx, &fid_str)?;
        let current: Option<(String, String, String, String, i64, String)> = tx
            .query_row(
                "SELECT media_id, library_id, root_id, path_key, file_revision, source_version
                 FROM library_files WHERE file_id = ?1",
                [&fid_str],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .optional()?;
        let Some((media_id, cur_lib, cur_root, cur_path_key, cur_rev, cur_ver)) = current else {
            return Err(StoreError::Protected(
                "file changed before STRM transition confirmation".into(),
            ));
        };
        let expected_strm_key =
            crate::path_key::canonical_recorded_key(&tx, &pending.strm_path.to_string_lossy());
        if cur_lib != pending.library_id.to_string()
            || cur_root != pending.root_id
            || cur_path_key != expected_strm_key
            || cur_rev != committed_rev
            || cur_ver != pending.strm_source_version
        {
            return Err(StoreError::Protected(
                "file changed before STRM transition confirmation".into(),
            ));
        }
        let version = FileVersion {
            revision: committed_rev,
            source_version: pending.strm_source_version.clone(),
        };
        let (deferred_local_deletion, deletion_id) =
            if enqueue_local_deletion && pending.delete_local {
                let target = pending.deferred_local_deletion(version.clone());
                let deletion_id = enqueue_deferred_strm_local_deletion_in_tx(
                    &tx,
                    pending.library_id,
                    pending.file_id,
                    &target,
                    &version,
                )?;
                (
                    active_local_playback_in_tx(&tx, pending.file_id)?,
                    Some(deletion_id),
                )
            } else {
                (false, None)
            };
        let old_path_str = pending.old_path.to_string_lossy();
        let strm_path_str = pending.strm_path.to_string_lossy();
        if review_old_path {
            crate::path_registration_reviews::record_in_tx(&tx, &old_path_str, None)?;
        }
        super::fact_rewrites::record_in_tx(
            &tx,
            transition_id,
            &media_id,
            &fid_str,
            &version,
            &old_path_str,
            &strm_path_str,
            deletion_id.as_deref(),
            pending.created_at_ms,
        )?;
        if let Some(action) = &pending.action_source {
            let now_ms = crate::unix_now_ms().unwrap_or(pending.created_at_ms);
            tx.execute(
                "INSERT INTO pending_plugin_action_receipts (
                    plugin_id, action_id, action_kind, library_id, root_id,
                    relative_path, outcome, detail, created_at_ms
                 ) VALUES (?1, ?2, 'replace_with_strm', ?3, ?4, ?5, 'applied', NULL, ?6)
                 ON CONFLICT(plugin_id, action_id) DO NOTHING",
                params![
                    action.plugin_id,
                    action.action_id,
                    pending.library_id.to_string(),
                    pending.root_id,
                    action.relative_path,
                    now_ms,
                ],
            )?;
        }
        tx.execute(
            "DELETE FROM pending_strm_transitions WHERE transition_id = ?1",
            [transition_id],
        )?;
        tx.commit()?;
        Ok(StrmTransitionResult {
            file_id: pending.file_id,
            version,
            deferred_local_deletion,
        })
    }

    pub fn list_pending_plugin_action_receipts(
        &self,
        limit: usize,
    ) -> Result<Vec<PendingPluginActionReceipt>, StoreError> {
        let mut stmt = self.library.prepare(
            "SELECT plugin_id, action_id, action_kind, library_id, root_id,
                    relative_path, outcome, detail, created_at_ms
             FROM pending_plugin_action_receipts
             ORDER BY created_at_ms, plugin_id, action_id
             LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit.clamp(1, 200) as i64], |r| {
            Ok(PendingPluginActionReceipt {
                plugin_id: r.get(0)?,
                action_id: r.get(1)?,
                action_kind: r.get(2)?,
                library_id: r.get(3)?,
                root_id: r.get(4)?,
                relative_path: r.get(5)?,
                outcome: r.get(6)?,
                detail: r.get(7)?,
                created_at_ms: r.get(8)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn delete_pending_plugin_action_receipt(
        &self,
        plugin_id: &str,
        action_id: &str,
    ) -> Result<bool, StoreError> {
        let changed = self.library.execute(
            "DELETE FROM pending_plugin_action_receipts WHERE plugin_id = ?1 AND action_id = ?2",
            params![plugin_id, action_id],
        )?;
        Ok(changed > 0)
    }

    pub fn retire_superseded_committed_strm_transition(
        &self,
        transition_id: &str,
    ) -> Result<bool, StoreError> {
        let tx = crate::write_tx(self.library)?;
        let Some(pending) = load_pending(&tx, transition_id)? else {
            return Ok(false);
        };
        if pending.phase != PendingStrmPhase::Committed {
            return Ok(false);
        }
        let Some(committed_rev) = pending.committed_revision else {
            return Ok(false);
        };
        let fid_str = pending.file_id.to_string();
        super::super::rename_guard::ensure_no_live_rename(&tx, &fid_str)?;
        let current: Option<(String, String, String, i64, String)> = tx
            .query_row(
                "SELECT library_id, root_id, path_key, file_revision, source_version
                 FROM library_files WHERE file_id = ?1",
                [&fid_str],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        let expected_strm_key =
            crate::path_key::canonical_recorded_key(&tx, &pending.strm_path.to_string_lossy());
        let still_current = current.is_some_and(|(lib, root, path_key, rev, ver)| {
            lib == pending.library_id.to_string()
                && root == pending.root_id
                && path_key == expected_strm_key
                && rev == committed_rev
                && ver == pending.strm_source_version
        });
        if still_current {
            return Ok(false);
        }
        crate::path_registration_reviews::record_in_tx(
            &tx,
            &pending.old_path.to_string_lossy(),
            None,
        )?;
        tx.execute(
            "DELETE FROM pending_strm_transitions WHERE transition_id = ?1",
            [transition_id],
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn list_pending_strm_transitions(&self) -> Result<Vec<PendingStrmTransition>, StoreError> {
        let mut stmt = self.library.prepare(&format!(
            "SELECT {COLS} FROM pending_strm_transitions ORDER BY created_at_ms, transition_id"
        ))?;
        let rows = stmt.query_map([], map_pending)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn read_pending_transition(
        &self,
        transition_id: &str,
    ) -> Result<Option<PendingStrmTransition>, StoreError> {
        load_pending(self.library, transition_id)
    }
}

pub(super) fn rebind_reverted_dependents_in_tx(
    tx: &rusqlite::Connection,
    pending: &PendingStrmTransition,
    fid_str: &str,
    committed_rev: i64,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE file_details SET source_revision = ?2, source_version = ?3
         WHERE file_id = ?1",
        params![
            fid_str,
            pending.expected.revision,
            pending.expected.source_version
        ],
    )?;
    tx.execute(
        "UPDATE file_markers
         SET file_revision = ?2, source_version = ?3
         WHERE file_id = ?1 AND file_revision = ?4 AND source_version = ?5",
        params![
            fid_str,
            pending.expected.revision,
            pending.expected.source_version,
            committed_rev,
            pending.strm_source_version,
        ],
    )?;
    tx.execute(
        "UPDATE chapter_frame_tasks
         SET source_version = ?2
         WHERE file_id = ?1 AND source_version = ?3
           AND status NOT IN ('superseded','cancelled')",
        params![
            fid_str,
            pending.expected.source_version,
            pending.strm_source_version
        ],
    )?;
    tx.execute(
        "UPDATE playback_units
         SET resume_file_revision = ?2, resume_source_version = ?3
         WHERE resume_file_id = ?1
           AND resume_file_revision = ?4
           AND resume_source_version = ?5",
        params![
            fid_str,
            pending.expected.revision,
            pending.expected.source_version,
            committed_rev,
            pending.strm_source_version,
        ],
    )?;
    tx.execute(
        "UPDATE playback_sessions
         SET strm_local_path = NULL,
             strm_target_revision = NULL,
             strm_target_source_version = NULL
         WHERE file_id = ?1
           AND strm_target_revision = ?2
           AND strm_target_source_version = ?3",
        params![fid_str, committed_rev, pending.strm_source_version],
    )?;
    let media_id: MediaId = tx
        .query_row(
            "SELECT media_id FROM library_files WHERE file_id = ?1",
            [fid_str],
            |r| r.get::<_, String>(0),
        )?
        .parse()?;
    reduce_library_media(tx, pending.library_id, media_id)?;
    Ok(())
}
