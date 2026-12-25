use rusqlite::{Connection, OptionalExtension, params};

use super::super::types::{DownloadOperationRecord, DownloadOperationState};
use super::super::wanted_settlement::record_operation_wanted_grab_in_tx;
use crate::StoreError;

struct StagedPendingRow {
    subscribe_id: String,
    enclosure: String,
    title: String,
    score: i32,
    torrent_json: String,
    info_hash: Option<String>,
    expected_prev_existed: bool,
    expected_prev_state: Option<String>,
    expected_prev_operation_id: Option<String>,
}

fn take_staged_pending_in_tx(
    tx: &Connection,
    operation_id: &str,
) -> Result<Option<StagedPendingRow>, StoreError> {
    let staged = tx
        .query_row(
            "SELECT subscribe_id, enclosure, title, score, torrent_json,
                    info_hash, expected_prev_existed, expected_prev_state, expected_prev_operation_id
             FROM pending_download_staging WHERE operation_id = ?1",
            params![operation_id],
            |row| {
                Ok(StagedPendingRow {
                    subscribe_id: row.get(0)?,
                    enclosure: row.get(1)?,
                    title: row.get(2)?,
                    score: row.get(3)?,
                    torrent_json: row.get(4)?,
                    info_hash: row.get(5)?,
                    expected_prev_existed: row.get::<_, i64>(6)? != 0,
                    expected_prev_state: row.get(7)?,
                    expected_prev_operation_id: row.get(8)?,
                })
            },
        )
        .optional()?;
    if staged.is_some() {
        tx.execute(
            "DELETE FROM pending_download_staging WHERE operation_id = ?1",
            params![operation_id],
        )?;
    }
    Ok(staged)
}

pub(crate) fn clear_operation_rollback_snapshots_in_tx(
    tx: &Connection,
    operation_id: &str,
) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM pending_download_rollback_snapshots WHERE operation_id = ?1",
        params![operation_id],
    )?;
    tx.execute(
        "DELETE FROM wanted_grab_rollback_snapshots WHERE operation_id = ?1",
        params![operation_id],
    )?;
    Ok(())
}

struct PendingRollbackSnapshot {
    prev_existed: bool,
    title: Option<String>,
    score: Option<i32>,
    torrent_json: Option<String>,
    submitted_at: Option<i64>,
    state: Option<String>,
    last_progress: Option<f64>,
    last_progress_at: Option<i64>,
    info_hash: Option<String>,
    selective_missing: Option<String>,
    probe_wait_attempts: Option<i64>,
    probe_wait_since: Option<i64>,
    prev_operation_id: Option<String>,
}

fn fetch_pending_rollback_snapshot(
    tx: &Connection,
    operation_id: &str,
    sub_s: &str,
    enclosure: &str,
) -> Result<Option<PendingRollbackSnapshot>, StoreError> {
    Ok(tx
        .query_row(
            "SELECT prev_existed, title, score, torrent_json, submitted_at, state,
                    last_progress, last_progress_at, info_hash, selective_missing,
                    probe_wait_attempts, probe_wait_since, prev_operation_id
             FROM pending_download_rollback_snapshots
             WHERE operation_id = ?1 AND subscribe_id = ?2 AND enclosure = ?3",
            params![operation_id, sub_s, enclosure],
            |row| {
                Ok(PendingRollbackSnapshot {
                    prev_existed: row.get::<_, i64>(0)? != 0,
                    title: row.get(1)?,
                    score: row.get(2)?,
                    torrent_json: row.get(3)?,
                    submitted_at: row.get(4)?,
                    state: row.get(5)?,
                    last_progress: row.get(6)?,
                    last_progress_at: row.get(7)?,
                    info_hash: row.get(8)?,
                    selective_missing: row.get(9)?,
                    probe_wait_attempts: row.get(10)?,
                    probe_wait_since: row.get(11)?,
                    prev_operation_id: row.get(12)?,
                })
            },
        )
        .optional()?)
}

fn retarget_downstream_rollback_references(
    tx: &Connection,
    sub_s: &str,
    enclosure: &str,
    operation_id: &str,
    snap: &PendingRollbackSnapshot,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE pending_download_rollback_snapshots
         SET prev_existed = ?4,
             title = ?5,
             score = ?6,
             torrent_json = ?7,
             submitted_at = ?8,
             state = ?9,
             last_progress = ?10,
             last_progress_at = ?11,
             info_hash = ?12,
             selective_missing = ?13,
             probe_wait_attempts = ?14,
             probe_wait_since = ?15,
             prev_operation_id = ?16
         WHERE subscribe_id = ?1
           AND enclosure = ?2
           AND prev_operation_id = ?3
           AND operation_id <> ?3",
        params![
            sub_s,
            enclosure,
            operation_id,
            i64::from(snap.prev_existed),
            snap.title,
            snap.score,
            snap.torrent_json,
            snap.submitted_at,
            snap.state,
            snap.last_progress,
            snap.last_progress_at,
            snap.info_hash,
            snap.selective_missing,
            snap.probe_wait_attempts,
            snap.probe_wait_since,
            snap.prev_operation_id,
        ],
    )?;
    tx.execute(
        "UPDATE pending_download_staging
         SET expected_prev_existed = ?4,
             expected_prev_state = ?5,
             expected_prev_operation_id = ?6
         WHERE subscribe_id = ?1
           AND enclosure = ?2
           AND expected_prev_existed = 1
           AND expected_prev_operation_id = ?3
           AND operation_id <> ?3",
        params![
            sub_s,
            enclosure,
            operation_id,
            i64::from(snap.prev_existed),
            if snap.prev_existed {
                snap.state.as_deref()
            } else {
                None
            },
            if snap.prev_existed {
                snap.prev_operation_id.as_deref()
            } else {
                None
            },
        ],
    )?;
    Ok(())
}

fn restore_or_delete_pending_row(
    tx: &Connection,
    sub_s: &str,
    enclosure: &str,
    operation_id: &str,
    snapshot: Option<PendingRollbackSnapshot>,
) -> Result<(), StoreError> {
    if let Some(snap) = snapshot
        && snap.prev_existed
    {
        tx.execute(
            "UPDATE pending_downloads
             SET title = ?4,
                 score = ?5,
                 torrent_json = ?6,
                 submitted_at = ?7,
                 state = ?8,
                 last_progress = ?9,
                 last_progress_at = ?10,
                 info_hash = ?11,
                 selective_missing = ?12,
                 probe_wait_attempts = ?13,
                 probe_wait_since = ?14,
                 operation_id = ?15
             WHERE subscribe_id = ?1 AND enclosure = ?2
               AND state = 'active' AND operation_id = ?3",
            params![
                sub_s,
                enclosure,
                operation_id,
                snap.title,
                snap.score,
                snap.torrent_json,
                snap.submitted_at,
                snap.state,
                snap.last_progress,
                snap.last_progress_at,
                snap.info_hash,
                snap.selective_missing,
                snap.probe_wait_attempts,
                snap.probe_wait_since,
                snap.prev_operation_id,
            ],
        )?;
    } else {
        tx.execute(
            "DELETE FROM pending_downloads
             WHERE subscribe_id = ?1 AND enclosure = ?2
               AND state = 'active' AND operation_id = ?3",
            params![sub_s, enclosure, operation_id],
        )?;
    }
    Ok(())
}

pub(crate) fn rollback_pending_for_operation_in_tx(
    tx: &Connection,
    subscribe_id: domain::SubscribeId,
    enclosure: &str,
    operation_id: &str,
) -> Result<bool, StoreError> {
    let sub_s = subscribe_id.to_string();
    let owned_terminal: Option<String> = tx
        .query_row(
            "SELECT state FROM pending_downloads
             WHERE subscribe_id = ?1 AND enclosure = ?2
               AND operation_id = ?3 AND state <> 'active'",
            params![sub_s, enclosure, operation_id],
            |row| row.get(0),
        )
        .optional()?;
    if owned_terminal.is_some() {
        clear_operation_rollback_snapshots_in_tx(tx, operation_id)?;
        return Ok(false);
    }
    let snapshot = fetch_pending_rollback_snapshot(tx, operation_id, &sub_s, enclosure)?;
    if let Some(ref snap) = snapshot {
        retarget_downstream_rollback_references(tx, &sub_s, enclosure, operation_id, snap)?;
    }
    tx.execute(
        "DELETE FROM pending_download_rollback_snapshots WHERE operation_id = ?1",
        params![operation_id],
    )?;
    restore_or_delete_pending_row(tx, &sub_s, enclosure, operation_id, snapshot)?;
    Ok(true)
}

fn insert_promoted_staged_pending_in_tx(
    tx: &Connection,
    staged: &StagedPendingRow,
    operation_id: &str,
    dl_str: Option<&str>,
    promoted_hash: Option<&str>,
    ts: i64,
) -> Result<usize, StoreError> {
    let inserted = tx.execute(
        "INSERT OR IGNORE INTO pending_downloads
            (subscribe_id, enclosure, title, score, torrent_json, submitted_at,
             state, info_hash, operation_id)
         VALUES (?1, ?2, ?3, ?4,
             CASE WHEN ?5 IS NOT NULL THEN json_set(?6, '$.downloader_id', ?5) ELSE ?6 END,
             ?7, 'active', ?8, ?9)",
        params![
            staged.subscribe_id,
            staged.enclosure,
            staged.title,
            staged.score,
            dl_str,
            staged.torrent_json,
            ts,
            promoted_hash,
            operation_id,
        ],
    )?;
    if inserted > 0 {
        tx.execute(
            "INSERT OR REPLACE INTO pending_download_rollback_snapshots
                (operation_id, subscribe_id, enclosure, prev_existed)
             VALUES (?1, ?2, ?3, 0)",
            params![operation_id, staged.subscribe_id, staged.enclosure],
        )?;
    }
    Ok(inserted)
}

fn replace_promoted_staged_pending_in_tx(
    tx: &Connection,
    staged: &StagedPendingRow,
    expected_state: &str,
    operation_id: &str,
    dl_str: Option<&str>,
    promoted_hash: Option<&str>,
    ts: i64,
) -> Result<usize, StoreError> {
    // A predecessor that reached a terminal state before this reply keeps its
    // projection. The submitted operation and remote ownership still settle normally.
    tx.execute(
        "INSERT OR REPLACE INTO pending_download_rollback_snapshots
            (operation_id, subscribe_id, enclosure, prev_existed, title, score,
             torrent_json, submitted_at, state, last_progress, last_progress_at,
             info_hash, selective_missing, probe_wait_attempts, probe_wait_since,
             prev_operation_id)
         SELECT ?1, subscribe_id, enclosure, 1, title, score, torrent_json,
                submitted_at, state, last_progress, last_progress_at, info_hash,
                selective_missing, probe_wait_attempts, probe_wait_since, operation_id
         FROM pending_downloads
         WHERE subscribe_id = ?2
           AND enclosure = ?3
           AND operation_id IS ?4
           AND state = ?5",
        params![
            operation_id,
            staged.subscribe_id,
            staged.enclosure,
            staged.expected_prev_operation_id,
            expected_state,
        ],
    )?;
    Ok(tx.execute(
        "UPDATE pending_downloads
         SET title = ?3,
             score = ?4,
             torrent_json = CASE
                 WHEN ?5 IS NOT NULL THEN json_set(?6, '$.downloader_id', ?5)
                 ELSE ?6
             END,
             submitted_at = ?7,
             state = 'active',
             last_progress = NULL,
             last_progress_at = NULL,
             info_hash = ?8,
             selective_missing = NULL,
             probe_wait_attempts = NULL,
             probe_wait_since = NULL,
             operation_id = ?9
         WHERE subscribe_id = ?1
           AND enclosure = ?2
           AND operation_id IS ?10
           AND state = ?11",
        params![
            staged.subscribe_id,
            staged.enclosure,
            staged.title,
            staged.score,
            dl_str,
            staged.torrent_json,
            ts,
            promoted_hash,
            operation_id,
            staged.expected_prev_operation_id,
            expected_state,
        ],
    )?)
}

fn promote_staged_pending_in_tx(
    tx: &Connection,
    staged: &StagedPendingRow,
    operation_id: &str,
    dl_str: Option<&str>,
    clean_hash: Option<&str>,
    ts: i64,
) -> Result<usize, StoreError> {
    let promoted_hash = clean_hash.or(staged.info_hash.as_deref());
    let predecessor_present: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pending_downloads
            WHERE subscribe_id = ?1 AND enclosure = ?2)",
        params![staged.subscribe_id, staged.enclosure],
        |row| row.get(0),
    )?;
    if !predecessor_present {
        insert_promoted_staged_pending_in_tx(tx, staged, operation_id, dl_str, promoted_hash, ts)
    } else if let Some(expected_state) = staged
        .expected_prev_state
        .as_deref()
        .filter(|_| staged.expected_prev_existed)
    {
        replace_promoted_staged_pending_in_tx(
            tx,
            staged,
            expected_state,
            operation_id,
            dl_str,
            promoted_hash,
            ts,
        )
    } else {
        Ok(0)
    }
}

#[allow(clippy::too_many_arguments)]
fn confirm_unstaged_pending_in_tx(
    tx: &Connection,
    subscribe_id: domain::SubscribeId,
    enclosure: &str,
    operation_id: &str,
    dl_str: Option<&str>,
    clean_hash: Option<&str>,
    ts: i64,
    keep_rollback: bool,
) -> Result<usize, StoreError> {
    let updated = tx.execute(
        "UPDATE pending_downloads
         SET submitted_at = ?3,
             torrent_json = CASE
                 WHEN ?4 IS NOT NULL THEN json_set(torrent_json, '$.downloader_id', ?4)
                 ELSE torrent_json
             END,
             info_hash = COALESCE(?5, info_hash),
             operation_id = ?6
         WHERE subscribe_id = ?1
           AND enclosure = ?2
           AND state = 'active'
           AND submitted_at = 0
           AND operation_id = ?6",
        params![
            subscribe_id.to_string(),
            enclosure,
            ts,
            dl_str,
            clean_hash,
            operation_id,
        ],
    )?;
    if updated > 0 && keep_rollback {
        tx.execute(
            "INSERT OR REPLACE INTO pending_download_rollback_snapshots
                (operation_id, subscribe_id, enclosure, prev_existed)
             VALUES (?1, ?2, ?3, 0)",
            params![operation_id, subscribe_id.to_string(), enclosure],
        )?;
    }
    Ok(updated)
}

#[allow(clippy::too_many_arguments)]
pub(in super::super) fn settle_pending_for_operation_in_tx(
    tx: &Connection,
    subscribe_id: domain::SubscribeId,
    operation: &DownloadOperationRecord,
    resolved_state: DownloadOperationState,
    outcome_code: Option<&str>,
    downloader_id: Option<domain::DownloaderId>,
    info_hash: Option<&str>,
    submitted_at: i64,
) -> Result<(), StoreError> {
    let enclosure = operation.enclosure.as_str();
    let operation_id = operation.operation_id.as_str();
    let keep_rollback = operation.source_kind != "subscribe";
    let clean_hash = super::super::normalize_opt_hash_loose(info_hash);
    let dl_str = downloader_id.map(|id| id.to_string());
    match resolved_state {
        DownloadOperationState::Submitted => {
            let ts = submitted_at.max(1);
            let changed = if let Some(staged) = take_staged_pending_in_tx(tx, operation_id)? {
                promote_staged_pending_in_tx(
                    tx,
                    &staged,
                    operation_id,
                    dl_str.as_deref(),
                    clean_hash.as_deref(),
                    ts,
                )?
            } else {
                confirm_unstaged_pending_in_tx(
                    tx,
                    subscribe_id,
                    enclosure,
                    operation_id,
                    dl_str.as_deref(),
                    clean_hash.as_deref(),
                    ts,
                    keep_rollback,
                )?
            };
            if changed > 0 {
                record_operation_wanted_grab_in_tx(
                    tx,
                    subscribe_id,
                    operation_id,
                    ts,
                    keep_rollback,
                )?;
            }
        }
        DownloadOperationState::Rejected if outcome_code == Some("existing_broken") => {
            clear_operation_rollback_snapshots_in_tx(tx, operation_id)?;
            if take_staged_pending_in_tx(tx, operation_id)?.is_some() {
                return Ok(());
            }
            tx.execute(
                "UPDATE pending_downloads
                 SET state = 'rejected'
                 WHERE subscribe_id = ?1
                   AND enclosure = ?2
                   AND state = 'active'
                   AND submitted_at = 0
                   AND operation_id = ?3",
                params![subscribe_id.to_string(), enclosure, operation_id],
            )?;
        }
        DownloadOperationState::Failed
        | DownloadOperationState::Rejected
        | DownloadOperationState::Deferred => {
            clear_operation_rollback_snapshots_in_tx(tx, operation_id)?;
            if take_staged_pending_in_tx(tx, operation_id)?.is_some() {
                return Ok(());
            }
            if resolved_state == DownloadOperationState::Deferred {
                return Ok(());
            }
            tx.execute(
                "DELETE FROM pending_downloads
                 WHERE subscribe_id = ?1
                   AND enclosure = ?2
                   AND state = 'active'
                   AND submitted_at = 0
                   AND operation_id = ?3",
                params![subscribe_id.to_string(), enclosure, operation_id],
            )?;
        }
        _ => {}
    }
    Ok(())
}
