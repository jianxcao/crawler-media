//! Durable Library-side obligations to rewrite `subscribe_facts` paths after a
//! committed `.strm` transition is confirmed.

use std::path::PathBuf;

use domain::{FileVersion, LedgerId, MediaId};
use rusqlite::params;

use crate::{LibraryConnection, Store, StoreError};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingStrmFactRewrite {
    pub transition_id: String,
    pub media_id: MediaId,
    pub file_id: LedgerId,
    pub target_version: FileVersion,
    pub old_path: PathBuf,
    pub strm_path: PathBuf,
    pub deletion_id: Option<String>,
    pub next_retry_at_ms: i64,
    pub created_at_ms: i64,
}

const COLS: &str = "transition_id, media_id, file_id, target_revision,
    target_source_version, old_path, strm_path, deletion_id,
    next_retry_at_ms, created_at_ms";

fn map_rewrite_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PendingStrmFactRewrite> {
    let parse_err = |col, e: Box<dyn std::error::Error + Send + Sync>| {
        rusqlite::Error::FromSqlConversionFailure(col, rusqlite::types::Type::Text, e)
    };
    let media_raw: String = r.get(1)?;
    let file_raw: String = r.get(2)?;
    Ok(PendingStrmFactRewrite {
        transition_id: r.get(0)?,
        media_id: media_raw.parse().map_err(|e| parse_err(1, Box::new(e)))?,
        file_id: file_raw.parse().map_err(|e| parse_err(2, Box::new(e)))?,
        target_version: FileVersion {
            revision: r.get(3)?,
            source_version: r.get(4)?,
        },
        old_path: PathBuf::from(r.get::<_, String>(5)?),
        strm_path: PathBuf::from(r.get::<_, String>(6)?),
        deletion_id: r.get(7)?,
        next_retry_at_ms: r.get(8)?,
        created_at_ms: r.get(9)?,
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn record_in_tx(
    tx: &rusqlite::Connection,
    transition_id: &str,
    media_id: &str,
    file_id: &str,
    target_version: &FileVersion,
    old_path: &str,
    strm_path: &str,
    deletion_id: Option<&str>,
    created_at_ms: i64,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT OR REPLACE INTO pending_strm_fact_rewrites (
            transition_id, media_id, file_id, target_revision,
            target_source_version, old_path, strm_path, deletion_id,
            next_retry_at_ms, created_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9)",
        params![
            transition_id,
            media_id,
            file_id,
            target_version.revision,
            target_version.source_version,
            old_path,
            strm_path,
            deletion_id,
            created_at_ms,
        ],
    )?;
    Ok(())
}

impl Store {
    pub fn list_pending_strm_fact_rewrites(
        &self,
        limit: usize,
    ) -> Result<Vec<PendingStrmFactRewrite>, StoreError> {
        self.with_library_read(|db| db.list_pending_strm_fact_rewrites(limit))
    }

    pub fn list_due_pending_strm_fact_rewrites(
        &self,
        now_ms: i64,
        limit: usize,
    ) -> Result<Vec<PendingStrmFactRewrite>, StoreError> {
        self.with_library_read(|db| db.list_due_pending_strm_fact_rewrites(now_ms, limit))
    }

    pub fn defer_pending_strm_fact_rewrite(
        &self,
        item: &PendingStrmFactRewrite,
        next_retry_at_ms: i64,
    ) -> Result<bool, StoreError> {
        self.with_library_write(|db| db.defer_pending_strm_fact_rewrite(item, next_retry_at_ms))
    }

    pub fn defer_failed_strm_rewrite(
        &self,
        item: &PendingStrmFactRewrite,
        retry_at_ms: i64,
    ) -> Result<bool, StoreError> {
        self.defer_pending_strm_fact_rewrite(item, retry_at_ms)
    }

    pub fn defer_offline_strm_fact_rewrite(
        &self,
        item: &PendingStrmFactRewrite,
        next_retry_at_ms: i64,
    ) -> Result<bool, StoreError> {
        self.with_library_write(|db| db.defer_offline_strm_fact_rewrite(item, next_retry_at_ms))
    }

    /// Conditionally clear the stale `deletion_id` link, delete that pending
    /// deletion row, and defer the rewrite while the target remains non-present.
    /// Does not bump `pending_path_registration_reviews`.
    pub fn revoke_strm_fact_rewrite_deletion_and_defer(
        &self,
        item: &PendingStrmFactRewrite,
        next_retry_at_ms: i64,
    ) -> Result<bool, StoreError> {
        self.with_library_write(|db| {
            db.revoke_strm_fact_rewrite_deletion_and_defer(item, next_retry_at_ms)
        })
    }

    pub fn wake_pending_strm_fact_rewrites_for_file(
        &self,
        file_id: LedgerId,
    ) -> Result<usize, StoreError> {
        let has_deferred: bool = self.with_library_read(|db| {
            Ok(db.library.query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM pending_strm_fact_rewrites
                     WHERE file_id = ?1 AND next_retry_at_ms > 0
                 )",
                [file_id.to_string()],
                |r| r.get(0),
            )?)
        })?;
        if !has_deferred {
            return Ok(0);
        }
        self.with_library_write(|db| db.wake_pending_strm_fact_rewrites_for_file(file_id))
    }

    pub fn strm_rewrite_is_current(
        &self,
        item: &PendingStrmFactRewrite,
    ) -> Result<bool, StoreError> {
        self.with_library_read(|db| db.strm_rewrite_is_current(item))
    }

    pub fn media_merge_in_progress(&self, media_id: MediaId) -> Result<bool, StoreError> {
        self.with_library_read(|db| db.media_merge_in_progress(media_id))
    }

    pub fn complete_pending_strm_fact_rewrite(
        &self,
        item: &PendingStrmFactRewrite,
    ) -> Result<bool, StoreError> {
        self.with_library_write(|db| db.complete_pending_strm_fact_rewrite(item))
    }

    /// Revoke the old-version deferred deletion (if linked) and record a path
    /// registration review in one Library transaction when target version/path
    /// changed or `old_path` was reused before the rewrite drained.
    ///
    /// Returns `Ok(false)` when the snapshot is stale or a Media merge is active;
    /// callers must not touch `pending_file_deletions` or continue with that snapshot.
    pub fn revoke_strm_fact_rewrite_deletion_and_record_review(
        &self,
        item: &PendingStrmFactRewrite,
    ) -> Result<bool, StoreError> {
        self.with_library_write(|db| db.revoke_strm_fact_rewrite_deletion_and_record_review(item))
    }
}

impl LibraryConnection<'_> {
    pub fn list_pending_strm_fact_rewrites(
        &self,
        limit: usize,
    ) -> Result<Vec<PendingStrmFactRewrite>, StoreError> {
        let mut stmt = self.library.prepare(&format!(
            "SELECT {COLS} FROM pending_strm_fact_rewrites
             ORDER BY created_at_ms, transition_id
             LIMIT ?1"
        ))?;
        let rows = stmt.query_map([limit as i64], map_rewrite_row)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn list_due_pending_strm_fact_rewrites(
        &self,
        now_ms: i64,
        limit: usize,
    ) -> Result<Vec<PendingStrmFactRewrite>, StoreError> {
        let mut stmt = self.library.prepare(&format!(
            "SELECT {COLS} FROM pending_strm_fact_rewrites
             WHERE next_retry_at_ms <= ?1
             ORDER BY next_retry_at_ms, created_at_ms, transition_id
             LIMIT ?2"
        ))?;
        let rows = stmt.query_map(params![now_ms, limit as i64], map_rewrite_row)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn strm_rewrite_is_current(
        &self,
        item: &PendingStrmFactRewrite,
    ) -> Result<bool, StoreError> {
        rewrite_matches_conn(self.library, item)
    }

    pub fn media_merge_in_progress(&self, media_id: MediaId) -> Result<bool, StoreError> {
        Ok(crate::media_operations::merge_holder(self.library, &media_id.to_string())?.is_some())
    }

    pub fn defer_pending_strm_fact_rewrite(
        &self,
        item: &PendingStrmFactRewrite,
        next_retry_at_ms: i64,
    ) -> Result<bool, StoreError> {
        let tx = crate::write_tx(self.library)?;
        let changed = tx.execute(
            "UPDATE pending_strm_fact_rewrites
             SET next_retry_at_ms = ?1
             WHERE transition_id = ?2
               AND file_id = ?3
               AND media_id = ?4
               AND target_revision = ?5
               AND target_source_version = ?6
               AND deletion_id IS ?7
               AND next_retry_at_ms = ?8",
            params![
                next_retry_at_ms,
                item.transition_id,
                item.file_id.to_string(),
                item.media_id.to_string(),
                item.target_version.revision,
                item.target_version.source_version,
                item.deletion_id,
                item.next_retry_at_ms,
            ],
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    pub fn defer_offline_strm_fact_rewrite(
        &self,
        item: &PendingStrmFactRewrite,
        next_retry_at_ms: i64,
    ) -> Result<bool, StoreError> {
        let tx = crate::write_tx(self.library)?;
        let changed = tx.execute(
            "UPDATE pending_strm_fact_rewrites
             SET next_retry_at_ms = ?1
             WHERE transition_id = ?2
               AND file_id = ?3
               AND media_id = ?4
               AND target_revision = ?5
               AND target_source_version = ?6
               AND deletion_id IS ?7
               AND next_retry_at_ms = ?8
               AND NOT EXISTS (
                   SELECT 1 FROM library_files
                   WHERE file_id = ?3 AND presence_state = 'present'
               )",
            params![
                next_retry_at_ms,
                item.transition_id,
                item.file_id.to_string(),
                item.media_id.to_string(),
                item.target_version.revision,
                item.target_version.source_version,
                item.deletion_id,
                item.next_retry_at_ms,
            ],
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    pub fn revoke_strm_fact_rewrite_deletion_and_defer(
        &self,
        item: &PendingStrmFactRewrite,
        next_retry_at_ms: i64,
    ) -> Result<bool, StoreError> {
        let tx = crate::write_tx(self.library)?;
        if rewrite_media_merging(&tx, item)? {
            return Ok(false);
        }
        let changed = tx.execute(
            "UPDATE pending_strm_fact_rewrites
             SET deletion_id = NULL, next_retry_at_ms = ?1
             WHERE transition_id = ?2
               AND file_id = ?3
               AND media_id = ?4
               AND target_revision = ?5
               AND target_source_version = ?6
               AND deletion_id IS ?7
               AND next_retry_at_ms = ?8
               AND NOT EXISTS (
                   SELECT 1 FROM library_files
                   WHERE file_id = ?3 AND presence_state = 'present'
               )",
            params![
                next_retry_at_ms,
                item.transition_id,
                item.file_id.to_string(),
                item.media_id.to_string(),
                item.target_version.revision,
                item.target_version.source_version,
                item.deletion_id,
                item.next_retry_at_ms,
            ],
        )?;
        if changed == 0 {
            tx.commit()?;
            return Ok(false);
        }
        if let Some(deletion_id) = item.deletion_id.as_deref() {
            tx.execute(
                "DELETE FROM pending_file_deletions WHERE deletion_id = ?1",
                [deletion_id],
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    pub fn wake_pending_strm_fact_rewrites_for_file(
        &self,
        file_id: LedgerId,
    ) -> Result<usize, StoreError> {
        let tx = crate::write_tx(self.library)?;
        let changed = tx.execute(
            "UPDATE pending_strm_fact_rewrites
             SET next_retry_at_ms = 0
             WHERE file_id = ?1 AND next_retry_at_ms > 0",
            [file_id.to_string()],
        )?;
        tx.commit()?;
        Ok(changed)
    }

    pub fn complete_pending_strm_fact_rewrite(
        &self,
        item: &PendingStrmFactRewrite,
    ) -> Result<bool, StoreError> {
        let tx = crate::write_tx(self.library)?;
        let changed = tx.execute(
            "DELETE FROM pending_strm_fact_rewrites
             WHERE transition_id = ?1
               AND file_id = ?2
               AND media_id = ?3
               AND target_revision = ?4
               AND target_source_version = ?5
               AND deletion_id IS ?6",
            params![
                item.transition_id,
                item.file_id.to_string(),
                item.media_id.to_string(),
                item.target_version.revision,
                item.target_version.source_version,
                item.deletion_id,
            ],
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    pub fn revoke_strm_fact_rewrite_deletion_and_record_review(
        &self,
        item: &PendingStrmFactRewrite,
    ) -> Result<bool, StoreError> {
        let tx = crate::write_tx(self.library)?;
        if rewrite_media_merging(&tx, item)? || !rewrite_matches_conn(&tx, item)? {
            return Ok(false);
        }
        if let Some(deletion_id) = item.deletion_id.as_deref() {
            tx.execute(
                "DELETE FROM pending_file_deletions WHERE deletion_id = ?1",
                [deletion_id],
            )?;
        }
        crate::path_registration_reviews::record_in_tx(
            &tx,
            &item.old_path.to_string_lossy(),
            None,
        )?;
        tx.commit()?;
        Ok(true)
    }
}

fn rewrite_matches_conn(
    conn: &rusqlite::Connection,
    item: &PendingStrmFactRewrite,
) -> Result<bool, StoreError> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM pending_strm_fact_rewrites
             WHERE transition_id = ?1
               AND file_id = ?2
               AND media_id = ?3
               AND target_revision = ?4
               AND target_source_version = ?5
               AND deletion_id IS ?6
         )",
        params![
            item.transition_id,
            item.file_id.to_string(),
            item.media_id.to_string(),
            item.target_version.revision,
            item.target_version.source_version,
            item.deletion_id,
        ],
        |r| r.get(0),
    )?;
    Ok(exists)
}

fn rewrite_media_merging(
    conn: &rusqlite::Connection,
    item: &PendingStrmFactRewrite,
) -> Result<bool, StoreError> {
    use rusqlite::OptionalExtension;
    if crate::media_operations::merge_holder(conn, &item.media_id.to_string())?.is_some() {
        return Ok(true);
    }
    let file_media: Option<String> = conn
        .query_row(
            "SELECT media_id FROM library_files WHERE file_id = ?1",
            [item.file_id.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(media) = file_media
        && crate::media_operations::merge_holder(conn, &media)?.is_some()
    {
        return Ok(true);
    }
    Ok(false)
}
