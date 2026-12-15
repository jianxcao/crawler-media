//! Read a pending row, its route and its owner from one SQLite snapshot.
use super::*;

const ROW_IDENTITY: &str = "subscribe_id = ? AND enclosure = ? AND operation_id IS ?
    AND info_hash IS ? AND submitted_at = ? AND torrent_json = ? AND score = ?";
const IDENTITY: &str = "subscribe_id = ? AND enclosure = ? AND operation_id IS ?
    AND info_hash IS ? AND submitted_at = ? AND torrent_json = ? AND score = ?
    AND state = 'active' AND submitted_at > 0";
const OBSERVATION_COLUMNS: &str =
    "p.subscribe_id, p.score, p.torrent_json, p.submitted_at, p.operation_id,
     p.info_hash, d.endpoint_fingerprint, p.state,
     COALESCE(
         p.state = 'active' AND p.submitted_at > 0
         AND d.state = 'submitted' AND d.downloader_retired_at IS NULL
         AND d.subscribe_id = p.subscribe_id AND d.enclosure = p.enclosure
         AND d.info_hash IS p.info_hash
         AND d.downloader_id IS json_extract(p.torrent_json, '$.downloader_id')
         AND (d.endpoint_fingerprint IS NULL OR NULLIF(TRIM(p.info_hash), '') IS NOT NULL),
         0
     )
     FROM pending_downloads p
     LEFT JOIN download_operations d ON d.operation_id = p.operation_id";

fn pin(id: SubscribeId, row: &ObservedPending) -> impl rusqlite::Params + '_ {
    (
        id.to_string(),
        &row.pending.torrent.enclosure,
        &row.operation_id,
        &row.info_hash,
        row.pending.submitted_at,
        &row.payload,
        row.score,
    )
}

fn cleanup_pin(id: SubscribeId, row: &ObservedPending) -> impl rusqlite::Params + '_ {
    (
        id.to_string(),
        &row.pending.torrent.enclosure,
        &row.operation_id,
        &row.info_hash,
        row.pending.submitted_at,
        &row.payload,
        row.score,
        &row.state,
    )
}

fn map_observation(raw: &rusqlite::Row<'_>) -> Result<(SubscribeId, ObservedPending), StoreError> {
    let id = SubscribeId::from_str(&raw.get::<_, String>(0)?)?;
    let payload = raw.get::<_, String>(2)?;
    let value: serde_json::Value = serde_json::from_str(&payload)?;
    let submitted_at = raw.get::<_, i64>(3)?;
    Ok((
        id,
        ObservedPending {
            score: raw.get(1)?,
            pending: PendingDownload {
                torrent: torrent_from_json(&value)?,
                release_override: release_from_json(value.get("release_override")),
                downloader_id: value
                    .get("downloader_id")
                    .and_then(|id| id.as_str())
                    .map(DownloaderId::from_str)
                    .transpose()?,
                submitted_at: (submitted_at > 0).then_some(submitted_at),
            },
            operation_id: raw.get(4)?,
            info_hash: raw.get(5)?,
            endpoint: raw.get(6)?,
            payload,
            state: raw.get(7)?,
            confirmed_action: raw.get(8)?,
        },
    ))
}

impl Store {
    pub fn observe_pending(
        &self,
        subscribe_id: Option<SubscribeId>,
    ) -> Result<Vec<(SubscribeId, ObservedPending)>, StoreError> {
        self.with_subscribe_read(|db| {
            let mut sql = format!("SELECT {OBSERVATION_COLUMNS} WHERE p.state = 'active'");
            let id = subscribe_id.map(|id| id.to_string());
            if id.is_some() {
                sql.push_str(" AND p.subscribe_id = ?1");
            }
            let mut stmt = db.subscribe.prepare(&sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(id.iter()))?;
            let mut observed = Vec::new();
            while let Some(row) = rows.next()? {
                observed.push(map_observation(row)?);
            }
            Ok(observed)
        })
    }

    /// Resolve by exact operation; never adopt a different delivery at the
    /// same enclosure. The operation row also pins the primary pending key.
    pub fn observe_confirmed_pending_operation(
        &self,
        id: SubscribeId,
        operation_id: &str,
    ) -> Result<Option<ObservedPending>, StoreError> {
        self.with_subscribe_read(|db| {
            let mut stmt = db.subscribe.prepare(&format!(
                "SELECT {OBSERVATION_COLUMNS}
                 WHERE d.operation_id = ?2 AND p.subscribe_id = ?1
                 AND p.enclosure = d.enclosure AND p.state = 'active'"
            ))?;
            let mut rows = stmt.query((id.to_string(), operation_id))?;
            let row = rows.next()?.map(map_observation).transpose()?;
            Ok(row
                .map(|(_, row)| row)
                .filter(|row| row.confirmed_operation_id() == Some(operation_id)))
        })
    }

    /// Re-read the confirmed owner and compare the exact earlier observation
    /// before an operator action. A retired operation also fails this check.
    pub fn observed_pending_action_is_current(
        &self,
        id: SubscribeId,
        row: &ObservedPending,
    ) -> Result<bool, StoreError> {
        let Some(operation_id) = row.confirmed_operation_id() else {
            return Ok(false);
        };
        Ok(self
            .observe_confirmed_pending_operation(id, operation_id)?
            .is_some_and(|current| {
                current.payload == row.payload
                    && current.pending.submitted_at == row.pending.submitted_at
                    && current.info_hash == row.info_hash
                    && current.endpoint == row.endpoint
                    && current.score == row.score
            }))
    }

    /// Bulk cleanup includes imported deliveries, but must keep exactly the
    /// state, payload and operation observed by the caller's read snapshot.
    pub fn observe_pending_for_removal(
        &self,
        id: SubscribeId,
    ) -> Result<Vec<ObservedPending>, StoreError> {
        self.with_subscribe_read(|db| {
            let mut stmt = db.subscribe.prepare(&format!(
                "SELECT {OBSERVATION_COLUMNS}
                 WHERE p.subscribe_id = ?1 AND p.state IN ('active', 'imported')"
            ))?;
            let mut rows = stmt.query([id.to_string()])?;
            let mut observed = Vec::new();
            while let Some(row) = rows.next()? {
                observed.push(map_observation(row)?.1);
            }
            Ok(observed)
        })
    }

    pub fn observed_cleanup_row_is_current(
        &self,
        id: SubscribeId,
        row: &ObservedPending,
    ) -> Result<bool, StoreError> {
        self.with_subscribe_read(|db| {
            db.subscribe
                .query_row(
                    &format!(
                        "SELECT EXISTS (SELECT 1 FROM pending_downloads
                        WHERE {ROW_IDENTITY} AND state = ? AND submitted_at > 0)"
                    ),
                    cleanup_pin(id, row),
                    |r| r.get(0),
                )
                .map_err(Into::into)
        })
    }

    pub fn delete_observed_cleanup_row(
        &self,
        id: SubscribeId,
        row: &ObservedPending,
    ) -> Result<bool, StoreError> {
        self.with_subscribe_write(|db| {
            Ok(db.subscribe.execute(
                &format!(
                    "DELETE FROM pending_downloads
                    WHERE {ROW_IDENTITY} AND state = ? AND submitted_at > 0"
                ),
                cleanup_pin(id, row),
            )? == 1)
        })
    }

    pub fn observed_pending_is_current(
        &self,
        id: SubscribeId,
        row: &ObservedPending,
    ) -> Result<bool, StoreError> {
        self.with_subscribe_read(|db| {
            db.subscribe
                .query_row(
                    &format!("SELECT EXISTS (SELECT 1 FROM pending_downloads WHERE {IDENTITY})"),
                    pin(id, row),
                    |r| r.get(0),
                )
                .map_err(Into::into)
        })
    }

    pub fn delete_observed_pending(
        &self,
        id: SubscribeId,
        row: &ObservedPending,
    ) -> Result<bool, StoreError> {
        self.with_subscribe_write(|db| {
            Ok(db.subscribe.execute(
                &format!("DELETE FROM pending_downloads WHERE {IDENTITY}"),
                pin(id, row),
            )? == 1)
        })
    }

    pub fn settle_observed_collection(
        &self,
        id: SubscribeId,
        row: &ObservedPending,
        rejected: bool,
    ) -> Result<bool, StoreError> {
        let state = if rejected { "'rejected'" } else { "'imported'" };
        self.with_subscribe_write(|db| {
            Ok(db.subscribe.execute(
                &format!("UPDATE pending_downloads SET state = {state} WHERE {IDENTITY}"),
                pin(id, row),
            )? == 1)
        })
    }

    /// Decide progress/stall using the same old delivery on the writer. A
    /// replaced row cannot inherit the observation or be released as stalled.
    pub fn observe_pending_progress(
        &self,
        id: SubscribeId,
        row: &ObservedPending,
        progress: f64,
        now: i64,
        cutoff: i64,
    ) -> Result<bool, StoreError> {
        self.with_subscribe_write(|db| {
            db.subscribe.execute(
                &format!(
                    "UPDATE pending_downloads
                    SET last_progress = ?1, last_progress_at = ?2
                    WHERE ?1 > COALESCE(last_progress, 0.0) + 1e-9 AND {IDENTITY}"
                ),
                params![
                    progress,
                    now,
                    id.to_string(),
                    row.pending.torrent.enclosure,
                    row.operation_id,
                    row.info_hash,
                    row.pending.submitted_at,
                    row.payload,
                    row.score,
                ],
            )?;
            Ok(db.subscribe.execute(
                &format!(
                    "UPDATE pending_downloads SET state = 'stalled'
                    WHERE COALESCE(last_progress_at, submitted_at) <= ?1 AND {IDENTITY}"
                ),
                params![
                    cutoff,
                    id.to_string(),
                    row.pending.torrent.enclosure,
                    row.operation_id,
                    row.info_hash,
                    row.pending.submitted_at,
                    row.payload,
                    row.score,
                ],
            )? == 1)
        })
    }
}
