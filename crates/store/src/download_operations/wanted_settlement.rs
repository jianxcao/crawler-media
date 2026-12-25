use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::StoreError;

#[derive(Debug, Serialize, Deserialize)]
struct WantedGrabPayload {
    title: String,
    units: Vec<(Option<u32>, Option<u32>)>,
}

pub(super) fn persist_operation_wanted_grab_in_tx(
    tx: &Connection,
    operation_id: &str,
    title: &str,
    units: &[(Option<u32>, Option<u32>)],
) -> Result<(), StoreError> {
    if units.is_empty() {
        return Ok(());
    }
    let encoded = serde_json::to_string(&WantedGrabPayload {
        title: title.to_string(),
        units: units.to_vec(),
    })?;
    tx.execute(
        "UPDATE download_operations SET wanted_grab_json = ?2 WHERE operation_id = ?1",
        params![operation_id, encoded],
    )?;
    Ok(())
}

pub(super) fn record_operation_wanted_grab_in_tx(
    tx: &Connection,
    subscribe_id: domain::SubscribeId,
    operation_id: &str,
    submitted_at: i64,
    keep_rollback: bool,
) -> Result<(), StoreError> {
    let raw: Option<String> = tx
        .query_row(
            "SELECT wanted_grab_json FROM download_operations WHERE operation_id = ?1",
            params![operation_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let Some(raw) = raw else {
        return Ok(());
    };
    let payload: WantedGrabPayload = serde_json::from_str(&raw)?;
    let sub_s = subscribe_id.to_string();
    let sub_conn = crate::SubscribeConnection { subscribe: tx };
    for (season, episode) in payload.units {
        if keep_rollback {
            let (s, e) = crate::subscribe_wanted::wanted_key(season, episode);
            let prev: Option<(Option<String>, Option<i64>, Option<String>)> = tx
                .query_row(
                    "SELECT grab_title, grabbed_at, grab_operation_id FROM subscribe_wanted
                 WHERE subscribe_id = ?1 AND season = ?2 AND episode = ?3",
                    params![sub_s, s, e],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            let (prev_existed, prev_title, prev_at, prev_op) = match prev {
                Some((title, at, op)) => (1i64, title, at, op),
                None => (0i64, None, None, None),
            };
            tx.execute(
                "INSERT OR IGNORE INTO wanted_grab_rollback_snapshots
                (operation_id, subscribe_id, season, episode, prev_existed,
                 prev_grab_title, prev_grabbed_at, prev_grab_operation_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    operation_id,
                    sub_s,
                    s,
                    e,
                    prev_existed,
                    prev_title,
                    prev_at,
                    prev_op,
                ],
            )?;
        }
        sub_conn.record_wanted_grab_for_operation(
            subscribe_id,
            season,
            episode,
            &payload.title,
            submitted_at,
            Some(operation_id),
        )?;
    }
    Ok(())
}

pub(crate) fn backfill_operation_wanted_grab_in_tx(
    tx: &Connection,
    subscribe_id: domain::SubscribeId,
    operation_id: &str,
    submitted_at: i64,
) -> Result<(), StoreError> {
    let raw: Option<String> = tx
        .query_row(
            "SELECT wanted_grab_json FROM download_operations WHERE operation_id = ?1",
            params![operation_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let Some(raw) = raw else {
        return Ok(());
    };
    let payload: WantedGrabPayload = serde_json::from_str(&raw)?;
    let sub_conn = crate::SubscribeConnection { subscribe: tx };
    for (season, episode) in payload.units {
        sub_conn.backfill_wanted_grab_if_empty_for_operation(
            subscribe_id,
            season,
            episode,
            &payload.title,
            submitted_at,
            Some(operation_id),
        )?;
    }
    Ok(())
}

struct WantedGrabRollbackSnapshot {
    season: i64,
    episode: i64,
    prev_existed: bool,
    prev_grab_title: Option<String>,
    prev_grabbed_at: Option<i64>,
    prev_grab_operation_id: Option<String>,
}

pub(crate) fn undo_operation_wanted_grab_in_tx(
    tx: &Connection,
    subscribe_id: domain::SubscribeId,
    operation_id: &str,
) -> Result<(), StoreError> {
    let sub_s = subscribe_id.to_string();
    let snapshots = {
        let mut stmt = tx.prepare(
            "SELECT season, episode, prev_existed, prev_grab_title, prev_grabbed_at, prev_grab_operation_id
             FROM wanted_grab_rollback_snapshots
             WHERE operation_id = ?1 AND subscribe_id = ?2",
        )?;
        stmt.query_map(params![operation_id, sub_s], |row| {
            Ok(WantedGrabRollbackSnapshot {
                season: row.get(0)?,
                episode: row.get(1)?,
                prev_existed: row.get::<_, i64>(2)? != 0,
                prev_grab_title: row.get(3)?,
                prev_grabbed_at: row.get(4)?,
                prev_grab_operation_id: row.get(5)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?
    };
    for snap in &snapshots {
        tx.execute(
            "UPDATE wanted_grab_rollback_snapshots
             SET prev_existed = ?5,
                 prev_grab_title = ?6,
                 prev_grabbed_at = ?7,
                 prev_grab_operation_id = ?8
             WHERE subscribe_id = ?1
               AND season = ?2
               AND episode = ?3
               AND prev_grab_operation_id = ?4
               AND operation_id <> ?4",
            params![
                sub_s,
                snap.season,
                snap.episode,
                operation_id,
                i64::from(snap.prev_existed),
                snap.prev_grab_title,
                snap.prev_grabbed_at,
                snap.prev_grab_operation_id,
            ],
        )?;
    }
    tx.execute(
        "DELETE FROM wanted_grab_rollback_snapshots WHERE operation_id = ?1",
        params![operation_id],
    )?;
    for snap in snapshots {
        if !snap.prev_existed {
            let deleted = tx.execute(
                "DELETE FROM subscribe_wanted
                 WHERE subscribe_id = ?1 AND season = ?2 AND episode = ?3
                   AND grab_operation_id = ?4
                   AND search_attempts = 0 AND imported_at IS NULL AND last_reject_reason IS NULL",
                params![sub_s, snap.season, snap.episode, operation_id],
            )?;
            if deleted > 0 {
                continue;
            }
            tx.execute(
                "UPDATE subscribe_wanted
                 SET grab_title = NULL, grabbed_at = NULL, grab_operation_id = NULL
                 WHERE subscribe_id = ?1 AND season = ?2 AND episode = ?3
                   AND grab_operation_id = ?4",
                params![sub_s, snap.season, snap.episode, operation_id],
            )?;
        } else {
            tx.execute(
                "UPDATE subscribe_wanted
                 SET grab_title = ?5, grabbed_at = ?6, grab_operation_id = ?7
                 WHERE subscribe_id = ?1 AND season = ?2 AND episode = ?3
                   AND grab_operation_id = ?4",
                params![
                    sub_s,
                    snap.season,
                    snap.episode,
                    operation_id,
                    snap.prev_grab_title,
                    snap.prev_grabbed_at,
                    snap.prev_grab_operation_id,
                ],
            )?;
        }
    }
    Ok(())
}
