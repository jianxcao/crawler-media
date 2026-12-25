//! Shared disk admission is per Downloader, independent of plugin quota keys.
use domain::DownloaderId;
use rusqlite::{Connection, OptionalExtension, params};

use super::types::{BoostDiskObservation, BoostReservationRecord, CommitBoostFinalInput};
use crate::plugins::PluginError;
use crate::{Store, StoreError};

impl Store {
    /// Pin the in-flight set and append boundary in one short snapshot *before*
    /// probing free space. The caller holds no reader lease during external IO.
    pub fn observe_boost_disk(
        &self,
        downloader_id: DownloaderId,
    ) -> Result<BoostDiskObservation, StoreError> {
        self.with_subscribe_read(|db| {
            let tx = crate::read_tx(db.subscribe)?;
            let boundary = tx.query_row(
                "SELECT rowid, operation_id FROM boost_reservations ORDER BY rowid DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            ).optional()?;
            let active_json = tx.query_row(
                "SELECT json_group_array(operation_id) FROM boost_reservations
                 WHERE downloader_id = ?1 AND stage IN ('provisional','final','unknown_held')",
                [downloader_id.to_string()],
                |row| row.get(0),
            )?;
            tx.commit()?;
            Ok(BoostDiskObservation {
                downloader_id,
                boundary,
                active_json,
            })
        })
    }
}

fn checked_boundary(
    tx: &Connection,
    observation: &BoostDiskObservation,
) -> Result<i64, StoreError> {
    // Reservations are inserted with automatic rowids, never pruned or
    // replaced. Fail closed on a rewrite that moves the observed boundary.
    let Some((rowid, op)) = &observation.boundary else {
        return Ok(0);
    };
    let unchanged: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM boost_reservations WHERE rowid = ?1 AND operation_id = ?2)",
        params![rowid, op],
        |row| row.get(0),
    )?;
    if !unchanged || *rowid == i64::MAX {
        return Err(PluginError::InsufficientDiskSpace.into());
    }
    Ok(*rowid)
}

pub(super) fn check_disk_headroom(
    tx: &Connection,
    res: &BoostReservationRecord,
    input: &CommitBoostFinalInput,
) -> Result<(), StoreError> {
    let observation = &input.disk_observation;
    if observation.downloader_id != res.downloader_id {
        return Err(PluginError::InsufficientDiskSpace.into());
    }
    let boundary = checked_boundary(tx, observation)?;
    // The three sets are disjoint: held now (partial index), newly inserted
    // then committed (rowid range), or already held at observation and since
    // committed (operation key). Earlier commits belong to the disk reading
    // or this round's separate allowance. Never sum historical commits.
    let mut stmt = tx.prepare(
        "SELECT reserved_bytes FROM boost_reservations
         WHERE downloader_id = ?1 AND operation_id <> ?2
           AND stage IN ('provisional','final','unknown_held')
         UNION ALL
         SELECT reserved_bytes FROM boost_reservations
         WHERE rowid > ?3 AND downloader_id = ?1 AND stage = 'committed'
         UNION ALL
         SELECT reserved_bytes FROM boost_reservations
         WHERE operation_id IN (SELECT value FROM json_each(?4))
           AND rowid <= ?3 AND downloader_id = ?1 AND stage = 'committed'",
    )?;
    let mut rows = stmt.query(params![
        res.downloader_id.to_string(),
        res.operation_id,
        boundary,
        observation.active_json,
    ])?;
    let mut needed =
        u64::try_from(input.verified_bytes).map_err(|_| PluginError::InsufficientDiskSpace)?;
    while let Some(row) = rows.next()? {
        needed = needed
            .checked_add(row.get(0)?)
            .ok_or(PluginError::InsufficientDiskSpace)?;
    }
    if needed > input.disk_headroom_bytes {
        return Err(PluginError::InsufficientDiskSpace.into());
    }
    Ok(())
}
