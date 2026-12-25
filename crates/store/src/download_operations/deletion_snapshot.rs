use domain::{DownloaderId, SubscribeId};
use rusqlite::params;

use super::operations::{OP_COLS, map_operation};
use super::ownership::{OWN_COLS, map_ownership};
use super::types::{DownloadOperationRecord, DownloadOwnershipRecord};
use crate::{Store, StoreError};

impl Store {
    /// Return active (non-retired) `Submitted` operations on `downloader_id` matching
    /// `info_hash` that have no `download_ownership` row for `(downloader_id, ownership_tag)`.
    ///
    /// Uses `download_operations_submitted_hash_idx` and primary-key `NOT EXISTS` lookup on
    /// `download_ownership`, preserving `updated_at DESC, operation_id ASC` ordering.
    pub fn submitted_without_ownership_for_hash(
        &self,
        downloader_id: DownloaderId,
        info_hash: &str,
    ) -> Result<Vec<DownloadOperationRecord>, StoreError> {
        let norm_hash = info_hash.trim().to_ascii_lowercase();
        if norm_hash.is_empty() {
            return Ok(Vec::new());
        }
        let dl_str = downloader_id.to_string();
        self.with_subscribe_read(|db| {
            let tx = crate::read_tx(db.subscribe)?;
            let mut stmt = tx.prepare(&format!(
                "SELECT {OP_COLS} FROM download_operations op
                 WHERE op.downloader_id = ?1
                   AND op.info_hash = ?2
                   AND op.state = 'submitted'
                   AND op.downloader_retired_at IS NULL
                   AND NOT EXISTS (
                       SELECT 1 FROM download_ownership o
                       WHERE o.downloader_id = op.downloader_id
                         AND o.ownership_tag = op.ownership_tag
                   )
                 ORDER BY op.updated_at DESC, op.operation_id ASC"
            ))?;
            let rows = stmt
                .query_map(params![dl_str, norm_hash], map_operation)?
                .collect::<Result<Vec<_>, _>>()?;
            drop(stmt);
            tx.commit()?;
            Ok(rows)
        })
    }

    /// Return `Owned` ownership rows on `downloader_id` for one `(subscribe_id, enclosure)` pair.
    ///
    /// Uses `download_ownership_sub_enclosure_idx` directly without scanning other subscriptions.
    pub fn owned_for_enclosure(
        &self,
        downloader_id: DownloaderId,
        subscribe_id: SubscribeId,
        enclosure: &str,
    ) -> Result<Vec<DownloadOwnershipRecord>, StoreError> {
        if enclosure.trim().is_empty() {
            return Ok(Vec::new());
        }
        let dl_str = downloader_id.to_string();
        let sub_str = subscribe_id.to_string();
        self.with_subscribe_read(|db| {
            let tx = crate::read_tx(db.subscribe)?;
            let mut stmt = tx.prepare(&format!(
                "SELECT {OWN_COLS} FROM download_ownership
                 WHERE downloader_id = ?1
                   AND subscribe_id = ?2
                   AND enclosure = ?3
                   AND ownership_state = 'owned'
                 ORDER BY updated_at DESC, ownership_tag ASC"
            ))?;
            let rows = stmt
                .query_map(params![dl_str, sub_str, enclosure], map_ownership)?
                .collect::<Result<Vec<_>, _>>()?;
            drop(stmt);
            tx.commit()?;
            Ok(rows)
        })
    }
}
