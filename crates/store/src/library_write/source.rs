//! Source replacement and CAS.
//!
//! When a file source is replaced on disk, the new observation must be committed
//! atomically with an incremented revision and invalidated probe/quality caches.

use domain::{FileVersion, LedgerId};
use library::SourceObservation;
use rusqlite::{OptionalExtension, params};

use super::WriteScope;
use super::publish::{ensure_config_revision, ensure_library_writable, ensure_media_writable};
use super::reduce::reduce_library_media;
use crate::probe_tasks::{ProbeFileChange, retire_stale_probe_units};
use crate::{Store, StoreError};

impl Store {
    /// Atomically replace a file's observed source on disk.
    ///
    /// Validates the library lifecycle and expected FileVersion.
    /// On match, advances revision, invalidates cold details/quality/tracks,
    /// re-enqueues probe obligation, and updates item card in a single transaction.
    pub fn replace_file_source(
        &self,
        scope: &WriteScope,
        file_id: LedgerId,
        expected: &FileVersion,
        observation: &SourceObservation,
        now_ms: i64,
    ) -> Result<FileVersion, StoreError> {
        self.with_library_write(|db| {
            db.replace_file_source(scope, file_id, expected, observation, now_ms)
        })
    }

    /// Bind the first real observation to a freshly placed file whose reservation
    /// version was only a placeholder. One transaction: when the row's placement
    /// stat equals the observation and any cold row is of the expected
    /// generation, facts are kept and the cold row is rebound to the new token;
    /// otherwise every derived fact is invalidated. The revision advances and
    /// Probe is re-armed in both cases.
    pub fn bind_placed_file_source(
        &self,
        scope: &WriteScope,
        file_id: LedgerId,
        expected: &FileVersion,
        observation: &SourceObservation,
        now_ms: i64,
    ) -> Result<FileVersion, StoreError> {
        self.with_library_write(|db| {
            db.bind_placed_file_source(scope, file_id, expected, observation, now_ms)
        })
    }
}

/// The file now holds different content: advance to `new_revision` with the new
/// token, reset hot probed facts and drop every derived fact of the old bytes
/// (cold details, fingerprints, probe stages/contexts, samples), then re-arm
/// Probe. Callers reduce the Library card and commit. One statement set, run
/// inside the caller's transaction.
pub(crate) fn advance_to_new_content(
    tx: &rusqlite::Connection,
    file_id: LedgerId,
    new_revision: i64,
    observation: &SourceObservation,
    now_ms: i64,
) -> Result<(), StoreError> {
    let file_id_str = file_id.to_string();
    tx.execute(
        "UPDATE library_files SET
            file_revision = ?1,
            source_version = ?2,
            size_bytes = COALESCE(?3, size_bytes),
            mtime_ns = COALESCE(?4, mtime_ns),
            created_ns = COALESCE(?5, created_ns),
            source_digest = ?6,
            stat_known = 1,
            quality_source = 'release',
            tracks_version = 0,
            duration_ms = NULL,
            resolution = NULL,
            codec = NULL,
            hdr = NULL,
            hdr_observed = 0,
            strm_from_revision = NULL,
            strm_from_source_version = NULL
         WHERE file_id = ?7",
        params![
            new_revision,
            observation.source_version,
            observation.size_bytes.map(|s| s as i64),
            observation.modified_ns,
            observation.created_ns,
            observation.content_digest,
            file_id_str,
        ],
    )?;
    crate::library::delete_file_meta_for_ledger(tx, &file_id_str)?;
    cancel_stale_probe_work(tx, &file_id_str, ProbeFileChange::SourceReplaced)?;
    tx.execute(
        "DELETE FROM auto_fingerprint_obligations WHERE file_id=?1",
        [&file_id_str],
    )?;
    // A dispatcher may still hold the obligation it assessed for the previous
    // source. Give this generation a distinct receipt even when the clock did
    // not advance, so that dispatcher's late ACK cannot consume the new work.
    tx.execute(
        "INSERT INTO file_probe_obligations (file_id, created_at_ms, reason, fingerprint_cancelled)
         VALUES (?1, ?2, ?3, 0)
         ON CONFLICT(file_id) DO UPDATE SET
             created_at_ms = excluded.created_at_ms,
             reason = excluded.reason,
             fingerprint_cancelled = 0",
        params![
            file_id_str,
            now_ms,
            format!("source_changed:{new_revision}")
        ],
    )?;
    Ok(())
}

/// An active unit cannot follow a file across a source or assignment change.
/// Retain its terminal history while releasing the per-file active reservation.
pub(crate) fn cancel_stale_probe_work(
    tx: &rusqlite::Connection,
    file_id: &str,
    change: ProbeFileChange,
) -> Result<(), StoreError> {
    if change.changes_assignment() {
        crate::probe_tasks::retire_marker_targets_for_file(tx, file_id)?;
    } else if matches!(change, ProbeFileChange::SourceReplaced) {
        crate::probe_analysis::deferred::forget(tx, file_id)?;
    }
    // A raw disk observation may have already retired the unit. A later
    // committed replacement still invalidates its active refresh's snapshot.
    let units = tx
        .prepare(
            "SELECT u.job_id,u.file_id FROM probe_job_units u JOIN probe_jobs j ON j.id=u.job_id
             WHERE u.file_id=?1 AND j.status IN ('queued','running')
               AND (u.status IN ('queued','running') OR (?2 AND j.kind='marker_refresh'))",
        )?
        .query_map(params![file_id, change.invalidates_refresh()], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    retire_stale_probe_units(tx, units, change)
}

/// First-bind evidence that the observed bytes are the ones placed: the row
/// carries the placement stat (size + mtime) and it equals the observation,
/// and any cold row describes exactly the expected (placeholder) generation.
fn placed_bytes_proven(
    tx: &rusqlite::Connection,
    file_id: &str,
    expected_revision: i64,
    expected_source: &str,
    observation: &SourceObservation,
) -> Result<bool, StoreError> {
    let (stat_known, size, mtime): (i64, Option<i64>, Option<i64>) = tx.query_row(
        "SELECT stat_known, size_bytes, mtime_ns FROM library_files WHERE file_id = ?1",
        params![file_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let same_stat = stat_known == 1
        && size.is_some()
        && size == observation.size_bytes.map(|s| s as i64)
        && mtime.is_some()
        && mtime == observation.modified_ns;
    if !same_stat {
        return Ok(false);
    }
    let details: Option<(i64, String)> = tx
        .query_row(
            "SELECT source_revision, source_version FROM file_details WHERE file_id = ?1",
            params![file_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(details.is_none_or(|(revision, source)| {
        revision == expected_revision && source == expected_source
    }))
}

#[path = "source/connection.rs"]
mod connection;
