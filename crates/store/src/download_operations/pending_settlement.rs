use rusqlite::{Connection, OptionalExtension, params};

use super::types::{DownloadOperationRecord, SubmittingPendingSeed};
use super::wanted_settlement::persist_operation_wanted_grab_in_tx;
use crate::{Db, Store, StoreError};

#[path = "pending_settlement/settlement.rs"]
mod settlement;

pub(super) use settlement::settle_pending_for_operation_in_tx;
pub(crate) use settlement::{
    clear_operation_rollback_snapshots_in_tx, rollback_pending_for_operation_in_tx,
};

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
