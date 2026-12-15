use rusqlite::{Connection, OptionalExtension, params};

use super::types::{DownloadOperationRecord, DownloadOperationState, SubmittingPendingSeed};
use super::wanted_settlement::{
    persist_operation_wanted_grab_in_tx, record_operation_wanted_grab_in_tx,
};
use crate::{Db, Store, StoreError};

/// The row (or absence) a forced delivery observed before external work.
/// Progress and probe bookkeeping are not part of its delivery identity.
#[derive(Clone)]
pub struct PendingReplacementObservation {
    subscribe_id: domain::SubscribeId,
    enclosure: String,
    slot: Option<PendingSlot>,
}

#[derive(Clone, PartialEq, Eq)]
struct PendingSlot {
    state: String,
    submitted_at: i64,
    operation_id: Option<String>,
    info_hash: Option<String>,
    torrent_json: String,
    score: i32,
}

fn pending_slot(
    conn: &Connection,
    id: &str,
    enclosure: &str,
) -> Result<Option<PendingSlot>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT state, submitted_at, operation_id, info_hash, torrent_json, score
             FROM pending_downloads WHERE subscribe_id = ?1 AND enclosure = ?2",
            params![id, enclosure],
            |row| {
                Ok(PendingSlot {
                    state: row.get(0)?,
                    submitted_at: row.get(1)?,
                    operation_id: row.get(2)?,
                    info_hash: row.get(3)?,
                    torrent_json: row.get(4)?,
                    score: row.get(5)?,
                })
            },
        )
        .optional()?)
}

impl Store {
    pub fn observe_pending_replacement(
        &self,
        id: domain::SubscribeId,
        enclosure: &str,
    ) -> Result<PendingReplacementObservation, StoreError> {
        let slot =
            self.with_subscribe_read(|db| pending_slot(db.subscribe, &id.to_string(), enclosure))?;
        Ok(PendingReplacementObservation {
            subscribe_id: id,
            enclosure: enclosure.to_owned(),
            slot,
        })
    }

    /// Startup-only recovery for blank pre-submission placeholders. The
    /// evidence checks and deletion are one SQLite write, never an RPC or a
    /// read-then-delete by enclosure. An ambiguous placeholder stays blocked.
    pub fn reclaim_unclaimed_pending_placeholders(&self) -> Result<usize, StoreError> {
        self.with_writer(Db::Subscribe, |conn| {
            Ok(conn.execute(
                "DELETE FROM pending_downloads AS pending
                 WHERE pending.state = 'active' AND pending.submitted_at = 0
                   AND pending.operation_id IS NULL AND pending.info_hash IS NULL
                   AND pending.last_progress IS NULL AND pending.last_progress_at IS NULL
                   AND pending.selective_missing IS NULL AND pending.probe_wait_attempts IS NULL
                   AND pending.probe_wait_since IS NULL
                   AND NOT EXISTS (
                     SELECT 1 FROM download_operations d
                     WHERE d.subscribe_id = pending.subscribe_id AND d.enclosure = pending.enclosure
                       AND (d.state IN ('intent','reserved','submitting','unknown','submitted')
                         OR d.info_hash IS NOT NULL OR d.session_id IS NOT NULL
                         OR d.task_instance_id IS NOT NULL OR d.submitted_at IS NOT NULL)
                   )
                   AND NOT EXISTS (
                     SELECT 1 FROM download_ownership o
                     WHERE o.subscribe_id = pending.subscribe_id AND o.enclosure = pending.enclosure
                       AND o.ownership_state <> 'deleted'
                   )
                   AND NOT EXISTS (
                     SELECT 1 FROM pending_download_staging s
                     WHERE s.subscribe_id = pending.subscribe_id AND s.enclosure = pending.enclosure
                   )
                   AND NOT EXISTS (
                     SELECT 1 FROM pending_download_rollback_snapshots r
                     WHERE r.subscribe_id = pending.subscribe_id AND r.enclosure = pending.enclosure
                   )",
                [],
            )?)
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn stage_pending_replacement_in_tx(
    tx: &Connection,
    operation_id: &str,
    sub_s: &str,
    enc: &str,
    seed: &SubmittingPendingSeed,
    clean_hash: Option<&str>,
    prev_state: &str,
    prev_op: Option<&str>,
) -> Result<(), StoreError> {
    let torrent_json = crate::subscribes::pending_torrent_json(&seed.pending);
    tx.execute(
        "INSERT INTO pending_download_staging
            (operation_id, subscribe_id, enclosure, title, score, torrent_json,
             info_hash, expected_prev_existed, expected_prev_state, expected_prev_operation_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, ?9)
         ON CONFLICT(operation_id) DO NOTHING",
        params![
            operation_id,
            sub_s,
            enc,
            seed.pending.torrent.title,
            seed.score,
            torrent_json,
            clean_hash,
            prev_state,
            prev_op,
        ],
    )?;
    Ok(())
}

/// Claim the enclosure and prepared info hash inside the Submitting CAS. An
/// unconfirmed task still occupies its slot, but its hash is not published
/// to Transfer until the remote result is confirmed. Never adopt another
/// operation's unbound intent or revive a blocked source automatically.
fn claim_subscribe_pending_in_tx(
    tx: &Connection,
    seed: &SubmittingPendingSeed,
    operation_id: &str,
    hash: Option<&str>,
) -> Result<(), StoreError> {
    let claimed = tx.execute(
        "INSERT INTO pending_downloads
            (subscribe_id, enclosure, title, score, torrent_json, submitted_at, state, operation_id)
         SELECT ?1, ?2, ?3, ?4, ?5, 0, 'active', ?6
         WHERE NOT EXISTS (
             SELECT 1 FROM pending_downloads p
             LEFT JOIN download_operations d ON d.operation_id = p.operation_id
             WHERE p.subscribe_id = ?1 AND p.state = 'active'
               AND COALESCE(p.info_hash, d.info_hash) = ?7 COLLATE NOCASE
             UNION ALL
             SELECT 1 FROM pending_download_staging p
             JOIN download_operations d ON d.operation_id = p.operation_id
             WHERE p.subscribe_id = ?1
               AND (p.enclosure = ?2 OR COALESCE(p.info_hash, d.info_hash) = ?7 COLLATE NOCASE)
         )
         ON CONFLICT(subscribe_id, enclosure) DO UPDATE SET
             title = excluded.title, score = excluded.score, torrent_json = excluded.torrent_json,
             submitted_at = 0, state = 'active', operation_id = excluded.operation_id,
             info_hash = NULL, last_progress = NULL, last_progress_at = NULL,
             selective_missing = NULL, probe_wait_attempts = NULL, probe_wait_since = NULL
         WHERE pending_downloads.state IN ('orphan', 'imported')",
        params![
            seed.subscribe_id.to_string(),
            seed.pending.torrent.enclosure,
            seed.pending.torrent.title,
            seed.score,
            crate::subscribes::pending_torrent_json(&seed.pending),
            operation_id,
            hash,
        ],
    )?;
    if claimed == 0 {
        return Err(StoreError::PendingAlreadyClaimed);
    }
    Ok(())
}

pub(super) fn seed_submitting_pending_in_tx(
    tx: &Connection,
    seed: &SubmittingPendingSeed,
    operation: &DownloadOperationRecord,
) -> Result<(), StoreError> {
    let operation_id = operation.operation_id.as_str();
    if operation.subscribe_id != Some(seed.subscribe_id)
        || operation.enclosure != seed.pending.torrent.enclosure
    {
        return Err(StoreError::Invalid(
            "pending seed does not match download operation".into(),
        ));
    }
    let sub_s = seed.subscribe_id.to_string();
    let enc = &seed.pending.torrent.enclosure;
    persist_operation_wanted_grab_in_tx(
        tx,
        operation_id,
        &seed.pending.torrent.title,
        &seed.wanted_units,
    )?;
    let clean_hash = super::normalize_opt_hash_loose(seed.info_hash.as_deref());
    if operation.source_kind == "subscribe" {
        return claim_subscribe_pending_in_tx(tx, seed, operation_id, clean_hash.as_deref());
    }
    // The single Subscribe writer serializes this test with the staged
    // insert, claim and settlement. A stage owns the outbound slot even if
    // its predecessor finishes or is deleted while the RPC is in flight.
    let competing_stage: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pending_download_staging
            WHERE subscribe_id = ?1 AND enclosure = ?2 AND operation_id <> ?3)",
        params![sub_s, enc, operation_id],
        |row| row.get(0),
    )?;
    if competing_stage {
        return Err(StoreError::PendingAlreadyClaimed);
    }
    let existing = pending_slot(tx, &sub_s, enc)?;
    if let Some(observed) = seed.pending_replacement.as_ref()
        && (observed.subscribe_id != seed.subscribe_id
            || observed.enclosure != *enc
            || observed.slot != existing)
    {
        return Err(StoreError::PendingAlreadyClaimed);
    }
    match existing {
        None => {
            let torrent_json = crate::subscribes::pending_torrent_json(&seed.pending);
            tx.execute(
                "INSERT INTO pending_downloads
                    (subscribe_id, enclosure, title, score, torrent_json, submitted_at, state, info_hash, operation_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, 0, 'active', ?6, ?7)",
                params![
                    sub_s,
                    enc,
                    seed.pending.torrent.title,
                    seed.score,
                    torrent_json,
                    clean_hash,
                    operation_id,
                ],
            )?;
        }
        Some(prev) if prev.state == "active" => {
            if prev.operation_id.as_deref() == Some(operation_id) {
                return Ok(());
            }
            if prev.submitted_at <= 0 || seed.pending_replacement.is_none() {
                return Err(StoreError::PendingAlreadyClaimed);
            }
            stage_pending_replacement_in_tx(
                tx,
                operation_id,
                &sub_s,
                enc,
                seed,
                clean_hash.as_deref(),
                &prev.state,
                prev.operation_id.as_deref(),
            )?;
        }
        Some(prev) if seed.revive_rejected => {
            stage_pending_replacement_in_tx(
                tx,
                operation_id,
                &sub_s,
                enc,
                seed,
                clean_hash.as_deref(),
                &prev.state,
                prev.operation_id.as_deref(),
            )?;
        }
        Some(_) => return Err(StoreError::PendingAlreadyClaimed),
    }
    Ok(())
}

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
    let snapshot: Option<PendingRollbackSnapshot> = tx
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
        .optional()?;
    if let Some(ref snap) = snapshot {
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
    }
    tx.execute(
        "DELETE FROM pending_download_rollback_snapshots WHERE operation_id = ?1",
        params![operation_id],
    )?;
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
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn settle_pending_for_operation_in_tx(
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
    let clean_hash = super::normalize_opt_hash_loose(info_hash);
    let dl_str = downloader_id.map(|id| id.to_string());
    match resolved_state {
        DownloadOperationState::Submitted => {
            let ts = submitted_at.max(1);
            let changed = if let Some(staged) = take_staged_pending_in_tx(tx, operation_id)? {
                let promoted_hash = clean_hash.as_deref().or(staged.info_hash.as_deref());
                let predecessor_present: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM pending_downloads
                        WHERE subscribe_id = ?1 AND enclosure = ?2)",
                    params![staged.subscribe_id, staged.enclosure],
                    |row| row.get(0),
                )?;
                if !predecessor_present {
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
                    inserted
                } else if let Some(expected_state) = staged
                    .expected_prev_state
                    .as_deref()
                    .filter(|_| staged.expected_prev_existed)
                {
                    // A predecessor that reached a terminal state before
                    // this reply keeps its projection. The submitted
                    // operation and remote ownership still settle normally.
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
                    tx.execute(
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
                    )?
                } else {
                    0
                }
            } else {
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
                updated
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
