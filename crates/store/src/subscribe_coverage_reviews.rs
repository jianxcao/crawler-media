//! Recover the Subscribe consequences of a committed Library reclassification.

use crate::{Store, StoreError, SubscribeUnit};
use domain::{LedgerId, LibraryId, MediaId, MediaKind, Subscribe, SubscribeId};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashSet;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DefaultLibraryReview {
    pub kind: MediaKind,
    pub generation: String,
    pub target_library_id: String,
    pub after_id: Option<SubscribeId>,
    pub scan_finished: bool,
}

#[derive(Debug)]
pub struct SubscribeCoverageReview {
    pub id: i64,
    pub generation: i64,
    pub media_id: MediaId,
    pub library_id: LibraryId,
    pub path: String,
    pub unit: SubscribeUnit,
    pub exclude_saved_path: bool,
}

/// Call inside the transaction that removes a file's published coordinates.
pub(crate) fn record_in_tx(
    tx: &Connection,
    file_id: LedgerId,
    exclude_saved_path: bool,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO pending_subscribe_coverage_reviews
             (file_id,file_revision,media_id,library_id,path,season,episode,exclude_saved_path)
         SELECT f.file_id,f.file_revision,f.media_id,f.library_id,f.display_path,u.season,u.episode,?2
         FROM library_files f JOIN library_file_units u USING(file_id)
         WHERE f.file_id=?1
         ON CONFLICT(file_id,file_revision,media_id,library_id,path,season,episode) DO UPDATE SET
             generation = pending_subscribe_coverage_reviews.generation + 1,
             ready_at_ms = 0,
             exclude_saved_path = MAX(pending_subscribe_coverage_reviews.exclude_saved_path, excluded.exclude_saved_path)",
        params![file_id.to_string(), i64::from(exclude_saved_path)],
    )?;
    Ok(())
}

/// Record coverage reviews for specific units removed from an existing file
/// before its row and unit rows are overwritten in place.
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_units_in_tx(
    tx: &Connection,
    file_id: LedgerId,
    media_id: MediaId,
    library_id: LibraryId,
    file_revision: i64,
    display_path: &str,
    units: &[(i32, i32)],
    exclude_saved_path: bool,
) -> Result<(), StoreError> {
    if units.is_empty() {
        return Ok(());
    }
    let mut stmt = tx.prepare_cached(
        "INSERT INTO pending_subscribe_coverage_reviews
             (file_id,file_revision,media_id,library_id,path,season,episode,exclude_saved_path)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
         ON CONFLICT(file_id,file_revision,media_id,library_id,path,season,episode) DO UPDATE SET
             generation = pending_subscribe_coverage_reviews.generation + 1,
             ready_at_ms = 0,
             exclude_saved_path = MAX(pending_subscribe_coverage_reviews.exclude_saved_path, excluded.exclude_saved_path)",
    )?;
    let fid = file_id.to_string();
    let mid = media_id.to_string();
    let lid = library_id.to_string();
    let exclude = i64::from(exclude_saved_path);
    for &(season, episode) in units {
        stmt.execute(params![
            fid,
            file_revision,
            mid,
            lid,
            display_path,
            season,
            episode,
            exclude
        ])?;
    }
    Ok(())
}

/// Clear a stale saved-path exclusion when the same path is published again
/// for the exact `(media_id, library_id, season, episode)` unit. Bumps
/// `generation` so any in-flight consumer holding the old exclusion snapshot
/// cannot acknowledge or act on the superseded row.
pub(crate) fn restore_published_unit_in_tx(
    tx: &Connection,
    path: &str,
    coverage: &crate::path_registration_reviews::PublishedCoverage,
    unit: domain::UnitKey,
) -> Result<(), StoreError> {
    let recorded_key = crate::path_key::canonical_recorded_key(tx, path);
    tx.execute(
        "UPDATE pending_subscribe_coverage_reviews
            SET exclude_saved_path = 0,
                generation = generation + 1,
                ready_at_ms = 0
          WHERE media_id = ?1
            AND library_id = ?2
            AND season = ?3
            AND episode = ?4
            AND norm_path_key(path) = norm_path_key(?5)
            AND exclude_saved_path = 1",
        params![
            coverage.media_id.to_string(),
            coverage.library_id.to_string(),
            i64::from(unit.season),
            i64::from(unit.episode),
            recorded_key,
        ],
    )?;
    Ok(())
}

/// Move one batch before the merge publishes its Library phase successor.
/// Both identities are frozen, so the loser cannot accrue new reviews.
pub(crate) fn move_media_batch_in_tx(
    tx: &Connection,
    survivor: MediaId,
    loser: MediaId,
) -> Result<usize, StoreError> {
    if survivor == loser {
        return Ok(0);
    }
    let survivor_str = survivor.to_string();
    let loser_str = loser.to_string();
    let mut stmt = tx.prepare_cached(
        "SELECT review_id,file_id,file_revision,library_id,path,season,episode,exclude_saved_path,ready_at_ms
           FROM pending_subscribe_coverage_reviews WHERE media_id=?1 ORDER BY review_id ASC LIMIT 64",
    )?;
    let rows: Vec<(i64, String, i64, String, String, i64, i64, i64, i64)> = stmt
        .query_map([&loser_str], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    drop(stmt);
    for (loser_id, file_id, rev, lib, path, season, ep, exclude, ready) in &rows {
        let existing: Option<i64> = tx
            .query_row(
                "SELECT review_id FROM pending_subscribe_coverage_reviews
                  WHERE file_id=?1 AND file_revision=?2 AND media_id=?3 AND library_id=?4
                    AND path=?5 AND season=?6 AND episode=?7",
                params![file_id, rev, survivor_str, lib, path, season, ep],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(survivor_id) = existing {
            tx.execute(
                "UPDATE pending_subscribe_coverage_reviews
                    SET exclude_saved_path=MAX(exclude_saved_path,?2),
                        ready_at_ms=MIN(ready_at_ms,?3),
                        generation=generation+1
                  WHERE review_id=?1",
                params![survivor_id, exclude, ready],
            )?;
            tx.execute(
                "DELETE FROM pending_subscribe_coverage_reviews WHERE review_id=?1",
                params![loser_id],
            )?;
        } else {
            tx.execute(
                "UPDATE pending_subscribe_coverage_reviews
                    SET media_id=?2,
                        generation=generation+1
                  WHERE review_id=?1",
                params![loser_id, survivor_str],
            )?;
        }
    }
    let mut reconciled_paths = HashSet::new();
    for (_, _, _, _, path, _, _, _, _) in &rows {
        let path_key = crate::path_key::canonical_recorded_key(tx, path);
        if reconciled_paths.insert(path_key.clone()) {
            restore_survivor_publication(tx, survivor, &path_key)?;
        }
    }
    Ok(rows.len())
}

/// Reconcile moved `exclude_saved_path = 1` reviews against the path's latest
/// authoritative publication for `survivor`. Checks `library_files` first so an
/// unpublished/pending row never falls back to a stale path-review snapshot.
fn restore_survivor_publication(
    tx: &Connection,
    survivor: MediaId,
    path_key: &str,
) -> Result<(), StoreError> {
    let current: Option<(String, String, String, String)> = tx
        .query_row(
            "SELECT file_id, media_id, library_id, publication_state
               FROM library_files
              WHERE path_key = ?1",
            [path_key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    if let Some((file_id, media_id, library_id, publication_state)) = current {
        if publication_state != "published" || media_id != survivor.to_string() {
            return Ok(());
        }
        let mut stmt =
            tx.prepare_cached("SELECT season, episode FROM library_file_units WHERE file_id = ?1")?;
        let units: Vec<domain::UnitKey> = stmt
            .query_map([&file_id], |row| {
                Ok(domain::UnitKey::new(row.get(0)?, row.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        drop(stmt);
        let coverage = crate::path_registration_reviews::PublishedCoverage {
            file_id: file_id.parse()?,
            media_id: survivor,
            library_id: library_id.parse()?,
            units,
        };
        for &unit in &coverage.units {
            restore_published_unit_in_tx(tx, path_key, &coverage, unit)?;
        }
        return Ok(());
    }
    let snapshot_raw: Option<String> = tx
        .query_row(
            "SELECT published_coverage_json
               FROM pending_path_registration_reviews
              WHERE path_key = ?1",
            [path_key],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let Some(raw) = snapshot_raw else {
        return Ok(());
    };
    let coverage: crate::path_registration_reviews::PublishedCoverage = serde_json::from_str(&raw)
        .map_err(|err| StoreError::Invalid(format!("deserialize published coverage: {err}")))?;
    if coverage.media_id == survivor {
        for &unit in &coverage.units {
            restore_published_unit_in_tx(tx, path_key, &coverage, unit)?;
        }
    }
    Ok(())
}

fn coordinates(season: i64, episode: i64) -> SubscribeUnit {
    (u32::try_from(season).ok(), u32::try_from(episode).ok())
}

impl Store {
    pub fn list_subscribes_for_media(
        &self,
        media_id: MediaId,
    ) -> Result<Vec<Subscribe>, StoreError> {
        self.with_subscribe_read(|db| db.list_subscribes_for_media(media_id))
    }

    pub fn due_subscribe_coverage_reviews(
        &self,
        now_ms: i64,
        limit: usize,
        file: Option<LedgerId>,
    ) -> Result<Vec<SubscribeCoverageReview>, StoreError> {
        self.with_read(crate::Db::Library, |conn| {
            let guard = if file.is_some() {
                "file_id=?3 AND "
            } else {
                "?3 IS NULL AND "
            };
            let mut stmt = conn.prepare(&format!(
                "SELECT review_id,media_id,library_id,path,season,episode,exclude_saved_path,generation
                   FROM pending_subscribe_coverage_reviews
                  WHERE {guard}ready_at_ms<=?1 ORDER BY ready_at_ms,review_id LIMIT ?2"
            ))?;
            let rows = stmt.query_map(
                params![now_ms, limit.min(64) as i64, file.map(|id| id.to_string())],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, i64>(5)?,
                        row.get::<_, i64>(6)? != 0,
                        row.get::<_, i64>(7)?,
                    ))
                },
            )?;
            rows.map(|row| {
                let (id, media, library, path, season, episode, exclude_saved_path, generation) =
                    row?;
                Ok(SubscribeCoverageReview {
                    id,
                    generation,
                    media_id: media.parse()?,
                    library_id: library.parse()?,
                    path,
                    unit: coordinates(season, episode),
                    exclude_saved_path,
                })
            })
            .collect()
        })
    }

    pub fn subscribe_coverage_review_frozen(&self, media: MediaId) -> Result<bool, StoreError> {
        self.with_read(crate::Db::Library, |conn| {
            Ok(conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM media WHERE media_id=?1 AND identity_state='merging')",
                [media.to_string()],
                |row| row.get(0),
            )?)
        })
    }

    pub fn subscribe_coverage_review_is_current(
        &self,
        review: &SubscribeCoverageReview,
    ) -> Result<bool, StoreError> {
        self.with_read(crate::Db::Library, |conn| {
            Ok(conn.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM pending_subscribe_coverage_reviews
                     WHERE review_id=?1 AND media_id=?2 AND exclude_saved_path=?3 AND generation=?4
                )",
                params![
                    review.id,
                    review.media_id.to_string(),
                    i64::from(review.exclude_saved_path),
                    review.generation,
                ],
                |row| row.get(0),
            )?)
        })
    }

    pub fn acknowledge_subscribe_coverage_review(
        &self,
        review: &SubscribeCoverageReview,
    ) -> Result<(), StoreError> {
        self.with_writer(crate::Db::Library, |conn| {
            // A caller may still hold the pre-merge scope or an earlier generation.
            conn.execute(
                "DELETE FROM pending_subscribe_coverage_reviews
                  WHERE review_id=?1 AND media_id=?2 AND exclude_saved_path=?3 AND generation=?4
                    AND NOT EXISTS(SELECT 1 FROM media WHERE media_id=?2 AND identity_state='merging')",
                params![
                    review.id,
                    review.media_id.to_string(),
                    i64::from(review.exclude_saved_path),
                    review.generation,
                ],
            )?;
            Ok(())
        })
    }

    pub fn defer_subscribe_coverage_review(
        &self,
        review: &SubscribeCoverageReview,
        retry_at_ms: i64,
    ) -> Result<(), StoreError> {
        self.with_writer(crate::Db::Library, |conn| {
            conn.execute(
                "UPDATE pending_subscribe_coverage_reviews
                    SET ready_at_ms=MAX(ready_at_ms,?3)
                  WHERE review_id=?1 AND media_id=?2 AND generation=?4",
                params![
                    review.id,
                    review.media_id.to_string(),
                    retry_at_ms,
                    review.generation,
                ],
            )?;
            Ok(())
        })
    }

    pub(crate) fn reclassified_subscribe_paths(
        &self,
        media: MediaId,
        library: &str,
    ) -> Result<HashSet<(SubscribeUnit, String)>, StoreError> {
        self.with_read(crate::Db::Library, |conn| {
            let mut stmt = conn.prepare(
                "SELECT season,episode,norm_path_key(path) FROM pending_subscribe_coverage_reviews
                  WHERE media_id=?1 AND library_id=?2 AND exclude_saved_path=1",
            )?;
            let rows = stmt.query_map(params![media.to_string(), library], |row| {
                Ok((coordinates(row.get(0)?, row.get(1)?), row.get(2)?))
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Apply the decision while the original Subscribe scope still owns the row.
    /// The merge driver takes this database's fence before moving Library facts.
    pub fn apply_subscribe_coverage_review(
        &self,
        expected: &Subscribe,
        review: &SubscribeCoverageReview,
        observed_path: Option<&str>,
        reactivate: bool,
    ) -> Result<(), StoreError> {
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let db = crate::SubscribeConnection { subscribe: &tx };
            let merging: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM subscribe_merge_fences WHERE media_id=?1)",
                [review.media_id.to_string()],
                |row| row.get(0),
            )?;
            if merging
                || expected.media_id != review.media_id
                || db.get_subscribe(expected.id)?.as_ref() != Some(expected)
            {
                return Err(StoreError::Conflict(
                    "Subscribe scope changed during coverage review".into(),
                ));
            }
            if let Some(observed_path) = observed_path {
                let (season, episode) = review.unit;
                let changed = tx.execute(
                    "DELETE FROM subscribe_facts WHERE subscribe_id=?1 AND season=?2 AND episode=?3 AND path=?4",
                    params![
                        expected.id.to_string(),
                        season.map_or(-1, i64::from),
                        episode.map_or(-1, i64::from),
                        observed_path,
                    ],
                )?;
                if changed != 1 {
                    return Err(StoreError::Conflict(
                        "Subscribe fact changed during coverage review".into(),
                    ));
                }
            }
            if reactivate {
                let mut active = expected.clone();
                active.tracking_state = "active".into();
                db.update_subscribe(&active)?;
            } else if observed_path.is_some() {
                let now_ms = crate::time::unix_now_ms()?;
                crate::subscribe_coverage_rechecks::refresh_coverage_due_in_tx(
                    &tx,
                    expected.id,
                    now_ms,
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn completed_default_page(
        &self,
        after: Option<SubscribeId>,
        limit: usize,
    ) -> Result<Vec<Subscribe>, StoreError> {
        self.with_subscribe_read(|db| db.list_completed_default_page(after, limit))
    }

    pub fn pending_default_library_reviews(&self) -> Result<Vec<DefaultLibraryReview>, StoreError> {
        self.with_read(crate::Db::Library, |conn| {
            let mut stmt = conn.prepare(
                "SELECT kind, generation, target_library_id, after_id, scan_finished
                   FROM pending_default_library_reviews
                  ORDER BY kind ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })?;
            rows.map(|row| {
                let (kind, generation, target_library_id, after_id, scan_finished) = row?;
                Ok(DefaultLibraryReview {
                    kind: kind.parse().map_err(StoreError::Invalid)?,
                    generation,
                    target_library_id,
                    after_id: after_id.map(|id| id.parse()).transpose()?,
                    scan_finished: scan_finished != 0,
                })
            })
            .collect()
        })
    }

    pub fn default_library_review_is_current(
        &self,
        kind: MediaKind,
        generation: &str,
        target_library_id: &str,
    ) -> Result<bool, StoreError> {
        self.with_read(crate::Db::Library, |conn| {
            Ok(conn.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM pending_default_library_reviews
                     WHERE kind = ?1 AND generation = ?2 AND target_library_id = ?3
                )",
                params![kind.as_str(), generation, target_library_id],
                |row| row.get(0),
            )?)
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn advance_default_library_review(
        &self,
        kind: MediaKind,
        generation: &str,
        expected_after_id: Option<SubscribeId>,
        next_after_id: Option<SubscribeId>,
        scan_finished: bool,
        failed_ids: &[SubscribeId],
        retry_at_ms: i64,
    ) -> Result<bool, StoreError> {
        self.with_writer(crate::Db::Library, |conn| {
            let tx = crate::write_tx(conn)?;
            let changed = tx.execute(
                "UPDATE pending_default_library_reviews
                    SET after_id = ?4,
                        scan_finished = ?5
                  WHERE kind = ?1
                    AND generation = ?2
                    AND after_id IS ?3
                    AND scan_finished = 0",
                params![
                    kind.as_str(),
                    generation,
                    expected_after_id.map(|id| id.to_string()),
                    next_after_id.map(|id| id.to_string()),
                    i64::from(scan_finished),
                ],
            )?;
            if changed != 1 {
                return Ok(false);
            }
            for id in failed_ids {
                tx.execute(
                    "INSERT INTO default_library_review_retries
                         (kind, generation, subscribe_id, retry_at_ms)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(kind, generation, subscribe_id) DO UPDATE SET
                         retry_at_ms = MAX(retry_at_ms, excluded.retry_at_ms)",
                    params![kind.as_str(), generation, id.to_string(), retry_at_ms],
                )?;
            }
            tx.commit()?;
            Ok(true)
        })
    }

    pub fn due_default_library_retries(
        &self,
        kind: MediaKind,
        generation: &str,
        now_ms: i64,
        limit: usize,
    ) -> Result<Vec<SubscribeId>, StoreError> {
        self.with_read(crate::Db::Library, |conn| {
            let mut stmt = conn.prepare(
                "SELECT subscribe_id
                   FROM default_library_review_retries
                  WHERE kind = ?1 AND generation = ?2 AND retry_at_ms <= ?3
                  ORDER BY retry_at_ms ASC, subscribe_id ASC
                  LIMIT ?4",
            )?;
            let rows = stmt.query_map(
                params![kind.as_str(), generation, now_ms, limit.min(64) as i64],
                |row| row.get::<_, String>(0),
            )?;
            rows.map(|row| Ok(row?.parse()?)).collect()
        })
    }

    pub fn reschedule_default_library_retry(
        &self,
        kind: MediaKind,
        generation: &str,
        subscribe_id: SubscribeId,
        retry_at_ms: i64,
    ) -> Result<bool, StoreError> {
        self.with_writer(crate::Db::Library, |conn| {
            let changed = conn.execute(
                "UPDATE default_library_review_retries
                    SET retry_at_ms = MAX(retry_at_ms, ?4)
                  WHERE kind = ?1 AND generation = ?2 AND subscribe_id = ?3
                    AND EXISTS (
                        SELECT 1 FROM pending_default_library_reviews
                         WHERE kind = ?1 AND generation = ?2
                    )",
                params![
                    kind.as_str(),
                    generation,
                    subscribe_id.to_string(),
                    retry_at_ms
                ],
            )?;
            Ok(changed == 1)
        })
    }

    pub fn clear_default_library_retry(
        &self,
        kind: MediaKind,
        generation: &str,
        subscribe_id: SubscribeId,
    ) -> Result<bool, StoreError> {
        self.with_writer(crate::Db::Library, |conn| {
            let changed = conn.execute(
                "DELETE FROM default_library_review_retries
                  WHERE kind = ?1 AND generation = ?2 AND subscribe_id = ?3
                    AND EXISTS (
                        SELECT 1 FROM pending_default_library_reviews
                         WHERE kind = ?1 AND generation = ?2
                    )",
                params![kind.as_str(), generation, subscribe_id.to_string()],
            )?;
            Ok(changed == 1)
        })
    }

    pub fn complete_default_library_review(
        &self,
        kind: MediaKind,
        generation: &str,
    ) -> Result<bool, StoreError> {
        self.with_writer(crate::Db::Library, |conn| {
            let changed = conn.execute(
                "DELETE FROM pending_default_library_reviews
                  WHERE kind = ?1 AND generation = ?2 AND scan_finished = 1
                    AND NOT EXISTS (
                        SELECT 1 FROM default_library_review_retries
                         WHERE kind = ?1 AND generation = ?2
                    )",
                params![kind.as_str(), generation],
            )?;
            Ok(changed == 1)
        })
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
#[path = "subscribe_coverage_reviews/tests_review_0d.rs"]
mod tests_review_0d;
#[cfg(test)]
#[path = "subscribe_coverage_reviews/tests_review_697.rs"]
mod tests_review_697;
#[cfg(test)]
#[path = "subscribe_coverage_reviews/tests_review_9cc.rs"]
mod tests_review_9cc;
