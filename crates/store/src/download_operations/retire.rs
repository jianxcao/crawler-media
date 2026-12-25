use domain::DownloaderId;
use rusqlite::params;

use super::operations::{OP_COLS, map_operation};
use super::types::DownloadOperationRecord;
use super::validate_non_empty;
use crate::plugins::{PluginPage, paging};
use crate::{Store, StoreError};

fn op_cols_with_alias(alias: &str) -> String {
    OP_COLS
        .split(", ")
        .map(|col| format!("{alias}.{col}"))
        .collect::<Vec<_>>()
        .join(", ")
}

impl Store {
    /// Paginate `Submitted`, non-retired download operations for `downloader_id`
    /// whose matching `download_ownership` row is still `unproven`.
    ///
    /// Driven from the partial covering index `download_ownership_unproven_idx`
    /// with keyset pagination on `operation_id ASC`, so completed history rows
    /// on the same or other downloaders are skipped without scanning.
    pub fn list_unproven_submitted_operations_for_downloader(
        &self,
        downloader_id: DownloaderId,
        after: Option<&str>,
        limit: Option<usize>,
    ) -> Result<PluginPage<DownloadOperationRecord>, StoreError> {
        let cap = paging::api_limit(limit);
        if let Some(cursor) = after {
            validate_non_empty(cursor, "invalid cursor")?;
        }
        let dl_str = downloader_id.to_string();
        let cols = op_cols_with_alias("op");
        self.with_subscribe_read(|db| {
            let tx = crate::read_tx(db.subscribe)?;
            let items = if let Some(cursor) = after {
                let mut stmt = tx.prepare(&format!(
                    "SELECT {cols}
                     FROM download_ownership o
                     CROSS JOIN download_operations op
                       ON op.operation_id = o.operation_id
                      AND op.downloader_id = o.downloader_id
                      AND op.ownership_tag = o.ownership_tag
                     WHERE o.downloader_id = ?1
                       AND o.ownership_state = 'unproven'
                       AND o.operation_id > ?2
                       AND op.state = 'submitted'
                       AND op.downloader_retired_at IS NULL
                     ORDER BY o.operation_id ASC
                     LIMIT ?3"
                ))?;
                let rows = stmt
                    .query_map(params![dl_str, cursor, (cap + 1) as i64], map_operation)?
                    .collect::<Result<Vec<_>, _>>()?;
                drop(stmt);
                rows
            } else {
                let mut stmt = tx.prepare(&format!(
                    "SELECT {cols}
                     FROM download_ownership o
                     CROSS JOIN download_operations op
                       ON op.operation_id = o.operation_id
                      AND op.downloader_id = o.downloader_id
                      AND op.ownership_tag = o.ownership_tag
                     WHERE o.downloader_id = ?1
                       AND o.ownership_state = 'unproven'
                       AND op.state = 'submitted'
                       AND op.downloader_retired_at IS NULL
                     ORDER BY o.operation_id ASC
                     LIMIT ?2"
                ))?;
                let rows = stmt
                    .query_map(params![dl_str, (cap + 1) as i64], map_operation)?
                    .collect::<Result<Vec<_>, _>>()?;
                drop(stmt);
                rows
            };
            tx.commit()?;
            Ok(paging::paginate(items, cap, |r| r.operation_id.clone()))
        })
    }

    /// Atomically retire unresolved operations, active boost reservations,
    /// non-retained task/ownership rows, and active `pending_downloads` rows
    /// belonging to a deleted non-nil downloader in a single Subscribe write
    /// transaction.
    ///
    /// Rows with `state IN ('retained_only', 'cleanup_planned')` keep their host
    /// file bytes and ownership intact so host-file cleanup remains possible.
    /// Returns the number of `pending_downloads` rows transitioned to `orphan`
    /// in this transaction.
    pub fn retire_deleted_downloader_records(
        &self,
        downloader_id: DownloaderId,
        now_utc: i64,
    ) -> Result<usize, StoreError> {
        if downloader_id.as_uuid().is_nil() {
            return Ok(0);
        }
        let dl_str = downloader_id.to_string();
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            tx.execute(
                "UPDATE boost_reservations
                 SET stage = 'released',
                     revision = revision + 1,
                     updated_at = ?2
                 WHERE downloader_id = ?1
                   AND stage IN ('provisional', 'final', 'unknown_held')",
                params![dl_str, now_utc],
            )?;
            tx.execute(
                "UPDATE download_operations
                 SET downloader_retired_at = ?2,
                     revision = revision + 1,
                     updated_at = ?2
                 WHERE downloader_id = ?1
                   AND state = 'submitted'
                   AND downloader_retired_at IS NULL
                   AND NOT EXISTS (
                       SELECT 1 FROM download_ownership o
                       WHERE o.downloader_id = download_operations.downloader_id
                         AND o.ownership_tag = download_operations.ownership_tag
                         AND o.operation_id = download_operations.operation_id
                         AND o.ownership_state IN ('deleted', 'foreign', 'broken')
                   )",
                params![dl_str, now_utc],
            )?;
            tx.execute(
                "UPDATE download_operations
                 SET state = 'failed',
                     outcome_code = COALESCE(outcome_code, 'downloader_deleted'),
                     error_message = COALESCE(error_message, 'downloader was deleted'),
                     reconciled_at = CASE
                         WHEN state IN ('submitting', 'unknown') THEN ?2
                         ELSE reconciled_at
                     END,
                     revision = revision + 1,
                     updated_at = ?2
                 WHERE downloader_id = ?1
                   AND state IN ('intent', 'reserved', 'submitting', 'unknown')",
                params![dl_str, now_utc],
            )?;
            tx.execute(
                "UPDATE boost_task_facts
                 SET state = 'retained_only',
                     occupied_bytes = 0,
                     retained_bytes = MAX(
                         0,
                         CASE
                             WHEN occupied_bytes > 0 THEN occupied_bytes
                             ELSE COALESCE(
                                 CAST(json_extract(cleanup_plan_json, '$.delete_intent.expected_retained_bytes') AS INTEGER),
                                 0
                             )
                         END
                     ),
                     cleanup_plan_handle = NULL,
                     cleanup_plan_expires_at = NULL,
                     revision = revision + 1,
                     updated_at = ?2
                 WHERE downloader_id = ?1
                   AND state IN ('downloading', 'seeding', 'paused')
                   AND cleanup_plan_json IS NOT NULL
                   AND json_extract(cleanup_plan_json, '$.delete_intent.status')
                       IN ('pending', 'awaiting_file_removal')",
                params![dl_str, now_utc],
            )?;
            tx.execute(
                "UPDATE boost_task_facts
                 SET state = 'cleaned',
                     occupied_bytes = 0,
                     retained_bytes = 0,
                     cleanup_plan_handle = NULL,
                     cleanup_plan_expires_at = NULL,
                     cleanup_plan_json = NULL,
                     revision = revision + 1,
                     updated_at = ?2
                 WHERE downloader_id = ?1
                   AND state IN ('downloading', 'seeding', 'paused')",
                params![dl_str, now_utc],
            )?;
            tx.execute(
                "UPDATE download_ownership
                 SET ownership_state = 'deleted',
                     revision = revision + 1,
                     updated_at = ?2
                 WHERE downloader_id = ?1
                   AND ownership_state IN ('owned', 'unproven')
                   AND NOT EXISTS (
                       SELECT 1 FROM boost_task_facts f
                       WHERE f.downloader_id = download_ownership.downloader_id
                         AND f.ownership_tag = download_ownership.ownership_tag
                         AND f.state IN ('retained_only', 'cleanup_planned')
                   )",
                params![dl_str, now_utc],
            )?;
            let orphaned = crate::subscribes::mark_pending_orphaned_in_tx(&tx, downloader_id)?;
            tx.commit()?;
            Ok(orphaned)
        })
    }

    /// Resume any durable downloader deletion cleanup records persisted in `app.db`
    /// after an earlier busy error or process crash.
    pub fn recover_downloader_deletions(&self, now_utc: i64) -> Result<usize, StoreError> {
        let pending = self.list_pending_downloader_cleanups(64)?;
        let mut completed = 0usize;
        let mut failure = None;
        for id in pending {
            if let Err(error) = self.retire_deleted_downloader_records(id, now_utc) {
                tracing::warn!(downloader_id = %id, %error, "Downloader deletion Subscribe cleanup deferred");
                failure = Some(error);
                continue;
            }
            if let Err(error) = self.complete_downloader_cleanup(id) {
                tracing::warn!(downloader_id = %id, %error, "Downloader deletion cleanup marker removal deferred");
                failure = Some(error);
                continue;
            }
            completed += 1;
        }
        if let Some(error) = failure {
            return Err(error);
        }
        Ok(completed)
    }
}
