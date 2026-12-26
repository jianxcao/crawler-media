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
    pub created_at_ms: i64,
}

pub(super) fn record_in_tx(
    tx: &rusqlite::Connection,
    transition_id: &str,
    media_id: &str,
    file_id: &str,
    target_version: &FileVersion,
    old_path: &str,
    strm_path: &str,
    created_at_ms: i64,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT OR REPLACE INTO pending_strm_fact_rewrites (
            transition_id, media_id, file_id, target_revision,
            target_source_version, old_path, strm_path, created_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            transition_id,
            media_id,
            file_id,
            target_version.revision,
            target_version.source_version,
            old_path,
            strm_path,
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

    pub fn complete_pending_strm_fact_rewrite(
        &self,
        transition_id: &str,
    ) -> Result<bool, StoreError> {
        self.with_library_write(|db| db.complete_pending_strm_fact_rewrite(transition_id))
    }
}

impl LibraryConnection<'_> {
    pub fn list_pending_strm_fact_rewrites(
        &self,
        limit: usize,
    ) -> Result<Vec<PendingStrmFactRewrite>, StoreError> {
        let mut stmt = self.library.prepare(
            "SELECT transition_id, media_id, file_id, target_revision,
                    target_source_version, old_path, strm_path, created_at_ms
             FROM pending_strm_fact_rewrites
             ORDER BY created_at_ms, transition_id
             LIMIT ?1",
        )?;
        let parse_err = |col, e: Box<dyn std::error::Error + Send + Sync>| {
            rusqlite::Error::FromSqlConversionFailure(col, rusqlite::types::Type::Text, e)
        };
        let rows = stmt.query_map([limit as i64], |r| {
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
                created_at_ms: r.get(7)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn complete_pending_strm_fact_rewrite(
        &self,
        transition_id: &str,
    ) -> Result<bool, StoreError> {
        let tx = crate::write_tx(self.library)?;
        let changed = tx.execute(
            "DELETE FROM pending_strm_fact_rewrites WHERE transition_id = ?1",
            [transition_id],
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }
}
