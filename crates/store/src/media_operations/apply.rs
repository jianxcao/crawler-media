//! Canonical Media identity merge apply phases (design §4.6).
//!
//! The merge runs in persisted phases recorded on the `media_operations` row:
//!
//! 1. `init` → `subscribes`: one `library.db` transaction moves the loser's
//!    files/coverage, aliases, adopted metadata, user playback facts and
//!    collection membership, then rebuilds the survivor's summaries.
//! 2. `subscribes` → `retire`: `subscribes` lives in `subscribe.db`, so this is
//!    an explicit, idempotent, phase-guarded cross-file step. There is no
//!    cross-file transaction and this module never claims one.
//! 3. `retire`: verifies the loser has no remaining references, writes the
//!    retired tombstone and closes the operation.
//!
//! Every phase is safe to re-run after a crash: files/aliases/playback rows are
//! moved or deleted, metadata merges are deterministic from the surviving rows,
//! and the subscribe update is a plain `UPDATE`.

use std::collections::BTreeMap;

use domain::{LibraryId, MediaId};
use rusqlite::{Connection, OptionalExtension, params};

use super::references::{
    merge_collection_items, merge_metadata, merge_playback_units, merge_watch_facts,
};
use crate::library_write::reduce::reduce_library_media;
use crate::playback::types::{MediaMergeRequest, OperationStatus};
use crate::{Store, StoreError};

const PHASE_INIT: &str = "init";
const PHASE_SUBSCRIBES: &str = "subscribes";
const PHASE_RETIRE: &str = "retire";
const PHASE_CLEANUP: &str = "cleanup";
const PHASE_COMPLETE: &str = "complete";

impl Store {
    /// Read-only status of one merge operation, so an HTTP caller can poll a
    /// merge it started without driving it forward.
    pub fn media_operation_status(
        &self,
        operation_id: &str,
    ) -> Result<OperationStatus, StoreError> {
        self.with_library_read(|db| db.media_operation_status(operation_id))
    }

    /// Merge operations that still need driving, oldest first. The runtime
    /// resumes these after a restart; frozen identities stay resumable.
    pub fn unfinished_media_merges(&self) -> Result<Vec<String>, StoreError> {
        self.with_library_read(|db| db.unfinished_media_merges())
    }

    /// Drive one merge operation forward through its persisted phases.
    pub(crate) fn advance_merge_operation(
        &self,
        operation_id: &str,
        now_ms: i64,
    ) -> Result<OperationStatus, StoreError> {
        let row: Option<(String, String, Option<String>, String, Option<String>)> = self
            .with_read(crate::Db::Library, |library| {
                Ok(library
                    .query_row(
                        "SELECT state, survivor_id, loser_id, plan_json, phase_cursor
                 FROM media_operations WHERE operation_id = ?1 AND kind = 'merge'",
                        params![operation_id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                    )
                    .optional()?)
            })?;
        let Some((state, survivor_str, loser_str, plan_json, phase_cursor)) = row else {
            return Err(StoreError::Missing(format!(
                "merge operation {operation_id}"
            )));
        };

        let mut phase = valid_merge_phase(operation_id, phase_cursor.as_deref())?.to_owned();
        let survivor: MediaId = survivor_str.parse()?;
        self.ensure_survivor_accepts_merge(operation_id, survivor, &survivor_str)?;

        if state == super::SUCCEEDED_STATE {
            return Ok(operation_status(
                operation_id,
                PHASE_COMPLETE,
                "succeeded",
                None,
            ));
        }

        let loser_str = loser_str.ok_or_else(|| {
            StoreError::Invalid(format!("merge operation {operation_id} has no loser"))
        })?;
        let loser: MediaId = loser_str.parse()?;
        if survivor == loser {
            return Err(StoreError::Invalid("cannot merge media with itself".into()));
        }
        let request: MediaMergeRequest = serde_json::from_str(&plan_json)?;
        let frozen = crate::media_operations::frozen_of_plan(&plan_json)?;

        // Each phase persists its successor before returning, so a crash at any
        // point resumes at the same boundary. Drive them to completion here.
        let result = loop {
            let step = match phase.as_str() {
                PHASE_INIT => {
                    self.merge_library_phase(operation_id, survivor, loser, &request, now_ms)
                }
                PHASE_SUBSCRIBES => {
                    self.merge_subscribe_phase(operation_id, survivor, loser, now_ms)
                }
                PHASE_RETIRE => {
                    self.merge_retire_phase(operation_id, survivor, loser, &frozen, now_ms)
                }
                PHASE_CLEANUP => {
                    self.finish_subscribe_merge_fence(operation_id)?;
                    self.with_writer(crate::Db::Library,|conn| {
                        let tx=crate::write_tx(conn)?;
                        tx.execute("UPDATE media_operations SET state='succeeded',phase_cursor='complete' WHERE operation_id=?1 AND phase_cursor='cleanup'",[operation_id])?;
                        tx.commit()?;Ok(())
                    })
                }
                PHASE_COMPLETE => break Ok(()),
                other => {
                    break Err(StoreError::Invalid(format!(
                        "merge operation {operation_id} has unknown phase {other}"
                    )));
                }
            };
            if let Err(err) = step {
                break Err(err);
            }
            let next: Option<String> = self.with_read(crate::Db::Library, |library| {
                Ok(library
                    .query_row(
                        "SELECT phase_cursor FROM media_operations WHERE operation_id = ?1",
                        params![operation_id],
                        |r| r.get::<_, Option<String>>(0),
                    )
                    .optional()?
                    .flatten())
            })?;
            match valid_merge_phase(operation_id, next.as_deref()) {
                Ok(next) => phase = next.to_owned(),
                Err(err) => break Err(err),
            }
        };

        match result {
            Ok(()) => Ok(operation_status(
                operation_id,
                PHASE_COMPLETE,
                "succeeded",
                None,
            )),
            Err(err) => {
                tracing::error!(operation_id, error = %err, "Media merge phase failed");
                if let Err(record) = self.record_merge_failure(operation_id, &err, now_ms) {
                    tracing::error!(
                        operation_id,
                        error = %record,
                        "Failed to record merge failure"
                    );
                }
                Err(err)
            }
        }
    }

    /// A retired survivor can never take work, and a freeze belongs to exactly
    /// one operation: only the operation named by the freeze may continue, any
    /// other merge is refused. A failed operation keeps its freeze and is retried
    /// (R21), so it is never taken over by a newer one.
    fn ensure_survivor_accepts_merge(
        &self,
        operation_id: &str,
        survivor: MediaId,
        survivor_str: &str,
    ) -> Result<(), StoreError> {
        self.with_library_write(|db| {
            db.ensure_survivor_accepts_merge(operation_id, survivor, survivor_str)
        })
    }

    fn record_merge_failure(
        &self,
        operation_id: &str,
        err: &StoreError,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        self.with_library_write(|db| db.record_merge_failure(operation_id, err, now_ms))
    }

    /// Phase 1: every `library.db` fact move plus the survivor's summary rebuild,
    /// in one transaction. The phase cursor is advanced inside that transaction.
    fn merge_library_phase(
        &self,
        operation_id: &str,
        survivor: MediaId,
        loser: MediaId,
        request: &MediaMergeRequest,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        self.install_subscribe_merge_fence(operation_id, survivor, loser)?;
        self.with_library_write(|db| {
            db.merge_library_phase(operation_id, survivor, loser, request, now_ms)
        })
    }

    /// Phase 2: re-point `subscribes.media_id` in `subscribe.db`. The phase was
    /// persisted by phase 1 before this step ran; a crash here re-runs the same
    /// idempotent `UPDATE`.
    fn merge_subscribe_phase(
        &self,
        operation_id: &str,
        survivor: MediaId,
        loser: MediaId,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let remains = self.with_writer(crate::Db::Subscribe, |conn| {
            let tx=crate::write_tx(conn)?;
            let active:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM subscribe_merge_controls WHERE operation_id=?1 AND state='active')",[operation_id],|r|r.get(0))?;
            if !active {return Ok(false);}
            let mut stmt=tx.prepare("SELECT id,jobs_sync_generation FROM subscribes WHERE media_id=?1 ORDER BY id LIMIT 64")?;
            let rows=stmt.query_map([loser.to_string()],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))?.collect::<Result<Vec<_>,_>>()?;
            drop(stmt);
            for (id,generation) in rows {
                let changed = tx.execute("UPDATE subscribes SET media_id=?1 WHERE id=?2 AND jobs_sync_generation=?3 AND media_id=?4",params![survivor.to_string(),id,generation,loser.to_string()])?;
                if changed == 1 {
                    let subscribe_id: domain::SubscribeId = id.parse()?;
                    crate::subscribe_coverage_rechecks::remap_pending_recheck_in_tx(
                        &tx,
                        subscribe_id,
                        loser,
                        survivor,
                    )?;
                    crate::subscribe_completion::remap_pending_completion_in_tx(
                        &tx,
                        subscribe_id,
                        loser,
                        survivor,
                    )?;
                }
            }
            let remains=tx.query_row("SELECT EXISTS(SELECT 1 FROM subscribes WHERE media_id=?1)",[loser.to_string()],|r|r.get::<_,bool>(0))?;
            tx.commit()?;Ok(remains)
        })?;
        if !remains {
            self.with_writer(crate::Db::Library, |conn| {
                conn.execute("UPDATE media_operations SET phase_cursor=?2,state='applying',error=NULL,updated_at_ms=?3 WHERE operation_id=?1 AND phase_cursor='subscribes'",params![operation_id,PHASE_RETIRE,now_ms])?;Ok(())
            })?;
        }
        Ok(())
    }

    /// Phase 3: close the operation with the loser's tombstone. The loser must
    /// already have no rows left in `library.db`. The survivor is unfrozen only
    /// here, restoring the identity state it had before the preflight froze it.
    fn merge_retire_phase(
        &self,
        operation_id: &str,
        survivor: MediaId,
        loser: MediaId,
        frozen: &crate::media_operations::FrozenPair,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        self.with_library_write(|db| {
            db.merge_retire_phase(operation_id, survivor, loser, frozen, now_ms)
        })
    }
}

/// The phases this writer persists, in order. A merge row may only carry one of
/// them: `init` is written by the preflight that freezes both identities, and each
/// phase persists its successor before returning.
const MERGE_PHASES: [&str; 5] = [
    PHASE_INIT,
    PHASE_SUBSCRIBES,
    PHASE_RETIRE,
    PHASE_CLEANUP,
    PHASE_COMPLETE,
];

/// Validate the persisted phase cursor before any fact moves.
///
/// The cursor decides which facts may still move, so a missing or unknown value is
/// damage, not a starting point: state-value aliases (`planned`, `frozen`,
/// `draining`, `applying`) never belong here, and treating them as `init` would
/// re-run the library phase against a half-merged pair. Refused without touching
/// facts so recovery stays at the last real boundary.
fn valid_merge_phase<'a>(
    operation_id: &str,
    cursor: Option<&'a str>,
) -> Result<&'a str, StoreError> {
    let Some(cursor) = cursor else {
        return Err(StoreError::Invalid(format!(
            "merge operation {operation_id} has no phase cursor"
        )));
    };
    if MERGE_PHASES.contains(&cursor) {
        Ok(cursor)
    } else {
        Err(StoreError::Invalid(format!(
            "merge operation {operation_id} has unknown phase {cursor}"
        )))
    }
}

fn operation_status(
    operation_id: &str,
    phase: &str,
    state: &str,
    error: Option<String>,
) -> OperationStatus {
    OperationStatus {
        operation_id: operation_id.to_string(),
        phase: phase.to_string(),
        state: state.to_string(),
        error,
    }
}

fn media_kind(tx: &Connection, media: MediaId) -> Result<String, StoreError> {
    tx.query_row(
        "SELECT kind FROM media WHERE media_id = ?1",
        params![media.to_string()],
        |r| r.get(0),
    )
    .optional()?
    .ok_or_else(|| StoreError::Missing(format!("media {media}")))
}

fn affected_libraries(
    tx: &Connection,
    survivor: MediaId,
    loser: MediaId,
) -> Result<Vec<String>, StoreError> {
    let mut stmt =
        tx.prepare("SELECT DISTINCT library_id FROM library_files WHERE media_id IN (?1, ?2)")?;
    let rows = stmt
        .query_map(params![survivor.to_string(), loser.to_string()], |r| {
            r.get::<_, String>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Adopt the loser's NFO/export inputs. The survivor's own observation of a
/// sidecar is authoritative: when both sides hold the same key the loser's row is
/// dropped rather than overwriting the survivor's export. Runs before the summary
/// reduction so the adopted inputs are pruned against the merged file set.
fn move_nfo_inputs(tx: &Connection, survivor: MediaId, loser: MediaId) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM library_metadata_inputs
          WHERE media_id = ?1
            AND EXISTS (
                SELECT 1 FROM library_metadata_inputs AS keep
                 WHERE keep.media_id = ?2
                   AND keep.library_id = library_metadata_inputs.library_id
                   AND keep.entity_scope = library_metadata_inputs.entity_scope
                   AND keep.season = library_metadata_inputs.season
                   AND keep.episode = library_metadata_inputs.episode
                   AND keep.locale = library_metadata_inputs.locale
                   AND keep.input_key = library_metadata_inputs.input_key
            )",
        params![loser.to_string(), survivor.to_string()],
    )?;
    tx.execute(
        "UPDATE library_metadata_inputs SET media_id = ?1 WHERE media_id = ?2",
        params![survivor.to_string(), loser.to_string()],
    )?;
    Ok(())
}

fn move_playback_sessions(
    tx: &Connection,
    survivor: MediaId,
    loser: MediaId,
) -> Result<(), StoreError> {
    let (survivor, loser) = (survivor.to_string(), loser.to_string());
    tx.execute(
        "UPDATE playback_sessions SET media_id = ?1 WHERE media_id = ?2",
        params![survivor, loser],
    )?;
    tx.execute(
        "UPDATE playback_session_ids SET media_id = ?1 WHERE media_id = ?2",
        params![survivor, loser],
    )?;
    Ok(())
}

/// Move the loser's files and coverage, dropping its derived summaries first so
/// no `preferred_file_id` points at a row whose owner just changed.
fn move_files(tx: &Connection, survivor: MediaId, loser: MediaId) -> Result<(), StoreError> {
    for library in affected_libraries(tx, loser, loser)? {
        let key = crate::query_projection::ProjectionKey {
            library_id: library.parse()?,
            media_id: loser,
        };
        let before = crate::query_projection::capture(tx, key)?;
        crate::query_projection::remove(tx, key, before)?;
    }
    let (survivor, loser) = (survivor.to_string(), loser.to_string());
    crate::probe_tasks::retire_marker_targets_for_media(tx, &loser)?;
    let stale_units = tx
        .prepare(
            "SELECT u.job_id,u.file_id FROM library_files f
             JOIN probe_job_units u ON u.file_id=f.file_id
             JOIN probe_jobs j ON j.id=u.job_id
             WHERE f.media_id=?1 AND j.status IN ('queued','running')
               AND (u.status IN ('queued','running') OR j.kind='marker_refresh')",
        )?
        .query_map([&loser], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    tx.execute(
        "DELETE FROM library_units WHERE media_id = ?1",
        params![loser],
    )?;
    tx.execute(
        "DELETE FROM library_items WHERE media_id = ?1",
        params![loser],
    )?;
    tx.execute(
        "UPDATE pending_strm_fact_rewrites
         SET media_id = ?1
         WHERE media_id = ?2
           AND EXISTS (
               SELECT 1 FROM library_files AS f
               WHERE f.file_id = pending_strm_fact_rewrites.file_id AND f.media_id = ?2
           )",
        params![survivor, loser],
    )?;
    tx.execute(
        "UPDATE library_files SET media_id = ?1 WHERE media_id = ?2",
        params![survivor, loser],
    )?;
    tx.execute(
        "UPDATE library_file_units SET media_id = ?1 WHERE media_id = ?2",
        params![survivor, loser],
    )?;
    crate::probe_tasks::retire_stale_probe_units(
        tx,
        stale_units,
        crate::probe_tasks::ProbeFileChange::MediaChanged,
    )
}

/// Move the loser's aliases onto the survivor while keeping exactly one refresh
/// target per `(media, source, kind)`. A conflict between two refresh targets is
/// resolved only by the request, which the preflight has already validated;
/// re-deciding it here keeps the phase safe to re-run after a crash.
fn move_aliases(
    tx: &Connection,
    survivor: MediaId,
    loser: MediaId,
    refresh_targets: &BTreeMap<String, String>,
) -> Result<(), StoreError> {
    for conflict in crate::media_operations::refresh_target_conflicts(tx, survivor, loser)? {
        match refresh_targets.get(&conflict.source) {
            Some(chosen) if *chosen == conflict.survivor_external => {
                tx.execute(
                    "UPDATE media_aliases SET is_refresh_target = 0
                     WHERE source = ?1 AND kind = ?2 AND external_id = ?3",
                    params![conflict.source, conflict.kind, conflict.loser_external],
                )?;
            }
            Some(chosen) if *chosen == conflict.loser_external => {
                tx.execute(
                    "UPDATE media_aliases SET is_refresh_target = 0
                     WHERE media_id = ?1 AND source = ?2 AND kind = ?3
                       AND is_refresh_target = 1",
                    params![survivor.to_string(), conflict.source, conflict.kind],
                )?;
            }
            Some(chosen) => {
                return Err(StoreError::Protected(format!(
                    "refresh_targets[{}] = {chosen} is neither {} nor {}",
                    conflict.source, conflict.survivor_external, conflict.loser_external
                )));
            }
            None => {
                return Err(StoreError::Protected(format!(
                    "merge requires refresh_targets[{}] to choose between {} and {}",
                    conflict.source, conflict.survivor_external, conflict.loser_external
                )));
            }
        }
    }

    let mut stmt = tx.prepare(
        "SELECT source, kind, external_id, is_refresh_target
         FROM media_aliases WHERE media_id = ?1",
    )?;
    let rows = stmt
        .query_map(params![loser.to_string()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(stmt);

    for (source, kind, external_id, _is_target) in rows {
        tx.execute(
            "UPDATE media_aliases SET media_id = ?1
             WHERE source = ?2 AND kind = ?3 AND external_id = ?4",
            params![survivor.to_string(), source, kind, external_id],
        )?;
    }
    Ok(())
}

/// The retired tombstone is only written once every mergeable reference has
/// moved. A leftover row means a phase did not finish; refuse to retire.
fn ensure_loser_has_no_references(tx: &Connection, loser: MediaId) -> Result<(), StoreError> {
    let loser = loser.to_string();
    let tables = [
        "library_files",
        "library_file_units",
        "library_units",
        "library_items",
        "library_metadata_inputs",
        "media_aliases",
        "media_metadata",
        "media_metadata_sources",
        "media_metadata_overrides",
        "media_episodes",
        "playback_units",
        "playback_sessions",
        "playback_session_ids",
        "collection_items",
        "fingerprint_season_models",
        "probe_season_comparison_history",
        "library_item_terms",
        "user_library_items",
    ];
    let mut leftover = Vec::new();
    for table in tables {
        let count: i64 = tx.query_row(
            &format!("SELECT COUNT(*) FROM {table} WHERE media_id = ?1"),
            params![loser],
            |r| r.get(0),
        )?;
        if count > 0 {
            leftover.push(format!("{table}={count}"));
        }
    }
    if leftover.is_empty() {
        Ok(())
    } else {
        Err(StoreError::Invalid(format!(
            "cannot retire media {loser}: references remain ({})",
            leftover.join(", ")
        )))
    }
}

#[path = "apply/connection.rs"]
mod connection;
