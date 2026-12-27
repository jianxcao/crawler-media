//! Safe reversion of a committed `.strm` transition back to its verified local file.

use rusqlite::params;

use super::intent::{load_pending, rebind_reverted_dependents_in_tx};
use super::{PendingStrmPhase, PendingStrmTransition};
use crate::{LibraryConnection, StoreError};

impl LibraryConnection<'_> {
    pub fn revert_committed_strm_transition(
        &self,
        transition_id: &str,
    ) -> Result<bool, StoreError> {
        let tx = crate::write_tx(self.library)?;
        let Some(pending) = load_pending(&tx, transition_id)? else {
            return Ok(false);
        };
        let mut reverted = false;
        if pending.phase == PendingStrmPhase::Committed
            && let Some(committed_rev) = pending.committed_revision
        {
            reverted = revert_one_committed(&tx, &pending, committed_rev)?;
        }
        tx.execute(
            "DELETE FROM pending_strm_transitions WHERE transition_id = ?1",
            [transition_id],
        )?;
        tx.commit()?;
        Ok(reverted)
    }
}

fn revert_one_committed(
    tx: &rusqlite::Connection,
    pending: &PendingStrmTransition,
    committed_rev: i64,
) -> Result<bool, StoreError> {
    let fid_str = pending.file_id.to_string();
    super::super::rename_guard::ensure_no_live_rename(tx, &fid_str)?;
    let old_path_str = pending.old_path.to_string_lossy();
    let lib_str = pending.library_id.to_string();
    let strm_path_str = pending.strm_path.to_string_lossy();
    let prev_presence: Option<String> = rusqlite::OptionalExtension::optional(tx.query_row(
        "SELECT presence_state FROM library_files WHERE file_id = ?1",
        [&fid_str],
        |r| r.get(0),
    ))?;
    let updated = tx.execute(
        "UPDATE library_files
         SET path_key = norm_path_key(?2),
             display_path = ?2,
             file_revision = ?3,
             source_version = ?4,
             source_digest = ?5,
             size_bytes = ?6,
             mtime_ns = ?7,
             stat_known = 1,
             presence_state = 'present',
             missing_at = NULL,
             strm_from_revision = NULL,
             strm_from_source_version = NULL
         WHERE file_id = ?1 AND file_revision = ?8 AND source_version = ?9
           AND library_id = ?10
           AND root_id = ?11
           AND path_key = norm_path_key(?12)
           AND NOT EXISTS (
               SELECT 1 FROM library_files AS other
               WHERE other.path_key = norm_path_key(?2) AND other.file_id <> ?1
           )",
        params![
            fid_str,
            old_path_str,
            pending.expected.revision,
            pending.expected.source_version,
            pending.old_source_digest,
            pending.old_size as i64,
            pending.old_mtime_ns,
            committed_rev,
            pending.strm_source_version,
            lib_str,
            pending.root_id,
            strm_path_str,
        ],
    )?;
    if updated == 1 {
        rebind_reverted_dependents_in_tx(tx, pending, &fid_str, committed_rev)?;
        if prev_presence.as_deref().is_some_and(|p| p != "present") {
            let now_ms = crate::unix_now_ms().unwrap_or(pending.created_at_ms);
            crate::ledger_presence::source_restored(tx, &fid_str, now_ms)?;
            tx.execute(
                "UPDATE pending_strm_fact_rewrites
                 SET next_retry_at_ms = 0
                 WHERE file_id = ?1 AND next_retry_at_ms > 0",
                [&fid_str],
            )?;
        }
        Ok(true)
    } else {
        crate::path_registration_reviews::record_in_tx(tx, &old_path_str, None)?;
        Ok(false)
    }
}
