//! Durable path-registration reviews recorded inside Library publication
//! transactions without acquiring the Subscribe writer. Consumers look up
//! affected completed subscriptions through `subscribe_facts_path_key_idx` and
//! enqueue durable `subscribe_coverage_rechecks` entries.

use domain::{LedgerId, LibraryId, MediaId, Subscribe, SubscribeId, UnitKey};
use rusqlite::{Connection, OptionalExtension, params};

use crate::maps::map_subscribe;
use crate::{Db, Store, StoreError};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PublishedCoverage {
    pub file_id: LedgerId,
    pub media_id: MediaId,
    pub library_id: LibraryId,
    pub units: Vec<UnitKey>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathRegistrationReview {
    pub path_key: String,
    pub path: String,
    pub generation: i64,
    pub published_coverage: Option<PublishedCoverage>,
}

/// Record a newly registered or path/publication-changed file inside the
/// Library write transaction. Never touches `subscribe.db`.
pub(crate) fn record_in_tx(
    tx: &Connection,
    display_path: &str,
    published_coverage: Option<&PublishedCoverage>,
) -> Result<(), StoreError> {
    let recorded_key = crate::path_key::canonical_recorded_key(tx, display_path);
    let coverage_json = published_coverage
        .map(serde_json::to_string)
        .transpose()
        .map_err(|err| StoreError::Invalid(format!("serialize published coverage: {err}")))?;
    tx.execute(
        "INSERT INTO pending_path_registration_reviews
             (path_key, path, generation, ready_at_ms, published_coverage_json)
         VALUES (norm_path_key(?1), ?2, 1, 0, ?3)
         ON CONFLICT(path_key) DO UPDATE SET
             path = excluded.path,
             generation = pending_path_registration_reviews.generation + 1,
             ready_at_ms = 0,
             published_coverage_json = excluded.published_coverage_json",
        params![recorded_key, display_path, coverage_json],
    )?;
    if let Some(coverage) = published_coverage {
        for &unit in &coverage.units {
            crate::subscribe_coverage_reviews::restore_published_unit_in_tx(
                tx,
                display_path,
                coverage,
                unit,
            )?;
        }
    }
    Ok(())
}

/// Move up to 64 published snapshots whose `media_id` still equals `loser`
/// onto `survivor`, keeping `file_id`/`library_id`/`units`, CAS-updating on
/// `generation`, and clearing stale saved-path exclusions for the moved units.
pub(crate) fn move_media_batch_in_tx(
    tx: &Connection,
    survivor: MediaId,
    loser: MediaId,
) -> Result<usize, StoreError> {
    if survivor == loser {
        return Ok(0);
    }
    let loser_str = loser.to_string();
    let mut stmt = tx.prepare_cached(
        "SELECT path_key, path, generation, published_coverage_json
           FROM pending_path_registration_reviews
          WHERE published_coverage_json IS NOT NULL
            AND json_extract(published_coverage_json, '$.media_id') = ?1
          ORDER BY path_key ASC
          LIMIT 64",
    )?;
    let rows: Vec<(String, String, i64, String)> = stmt
        .query_map([&loser_str], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    drop(stmt);
    let mut moved = 0usize;
    for (path_key, path, generation, raw) in rows {
        let mut coverage: PublishedCoverage = serde_json::from_str(&raw)
            .map_err(|err| StoreError::Invalid(format!("deserialize published coverage: {err}")))?;
        coverage.media_id = survivor;
        let updated_json = serde_json::to_string(&coverage)
            .map_err(|err| StoreError::Invalid(format!("serialize published coverage: {err}")))?;
        let changed = tx.execute(
            "UPDATE pending_path_registration_reviews
                SET published_coverage_json = ?1,
                    generation = generation + 1
              WHERE path_key = ?2
                AND generation = ?3
                AND published_coverage_json IS NOT NULL
                AND json_extract(published_coverage_json, '$.media_id') = ?4",
            params![updated_json, path_key, generation, loser_str],
        )?;
        if changed == 1 {
            for &unit in &coverage.units {
                crate::subscribe_coverage_reviews::restore_published_unit_in_tx(
                    tx, &path, &coverage, unit,
                )?;
            }
            moved += 1;
        }
    }
    Ok(moved)
}

fn read_review(row: &rusqlite::Row<'_>) -> rusqlite::Result<PathRegistrationReview> {
    let coverage_raw: Option<String> = row.get(3)?;
    let published_coverage = coverage_raw
        .map(|raw| {
            serde_json::from_str::<PublishedCoverage>(&raw).map_err(|err| {
                rusqlite::Error::FromSqlConversionFailure(
                    3,
                    rusqlite::types::Type::Text,
                    Box::new(err),
                )
            })
        })
        .transpose()?;
    Ok(PathRegistrationReview {
        path_key: row.get(0)?,
        path: row.get(1)?,
        generation: row.get(2)?,
        published_coverage,
    })
}

impl Store {
    pub(crate) fn pending_path_registration_review(
        &self,
        path_key: &str,
    ) -> Result<Option<PathRegistrationReview>, StoreError> {
        self.with_read(Db::Library, |db| {
            db.query_row(
                "SELECT path_key, path, generation, published_coverage_json
                   FROM pending_path_registration_reviews
                  WHERE path_key = ?1",
                [path_key],
                read_review,
            )
            .optional()
            .map_err(Into::into)
        })
    }

    pub fn due_path_registration_reviews(
        &self,
        now_ms: i64,
        limit: usize,
    ) -> Result<Vec<PathRegistrationReview>, StoreError> {
        self.with_read(Db::Library, |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT path_key, path, generation, published_coverage_json
                   FROM pending_path_registration_reviews
                  WHERE ready_at_ms <= ?1
                  ORDER BY ready_at_ms ASC, path_key ASC
                  LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![now_ms, limit.min(64) as i64], read_review)?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    pub fn acknowledge_path_registration_review(
        &self,
        path_key: &str,
        generation: i64,
    ) -> Result<bool, StoreError> {
        self.with_writer(Db::Library, |conn| {
            let changed = conn.execute(
                "DELETE FROM pending_path_registration_reviews
                  WHERE path_key = ?1 AND generation = ?2",
                params![path_key, generation],
            )?;
            Ok(changed == 1)
        })
    }

    pub fn defer_path_registration_review(
        &self,
        path_key: &str,
        generation: i64,
        ready_at_ms: i64,
    ) -> Result<bool, StoreError> {
        self.with_writer(Db::Library, |conn| {
            let changed = conn.execute(
                "UPDATE pending_path_registration_reviews
                    SET ready_at_ms = MAX(ready_at_ms, ?3)
                  WHERE path_key = ?1 AND generation = ?2",
                params![path_key, generation, ready_at_ms],
            )?;
            Ok(changed == 1)
        })
    }

    pub fn path_registration_review_is_current(
        &self,
        path_key: &str,
        generation: i64,
    ) -> Result<bool, StoreError> {
        self.with_read(Db::Library, |conn| {
            Ok(conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM pending_path_registration_reviews
                               WHERE path_key = ?1 AND generation = ?2)",
                params![path_key, generation],
                |row| row.get(0),
            )?)
        })
    }

    pub fn has_pending_path_registration_review(&self, path: &str) -> Result<bool, StoreError> {
        self.with_read(Db::Library, |conn| {
            Ok(conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM pending_path_registration_reviews
                               WHERE path_key = norm_path_key(?1))",
                params![path],
                |row| row.get(0),
            )?)
        })
    }

    /// Page completed, active, or paused non-wash-cut subscriptions whose saved
    /// `subscribe_facts.path_key` equals `path_key`, using
    /// `subscribe_facts_path_key_idx`.
    pub fn subscribes_for_fact_path_page(
        &self,
        path_key: &str,
        after_id: Option<SubscribeId>,
        limit: usize,
    ) -> Result<Vec<Subscribe>, StoreError> {
        self.with_read(Db::Subscribe, |db| {
            let mut stmt = db.prepare_cached(
                "SELECT DISTINCT s.id, s.user_id, s.media_id, s.coverage_kind, s.season,
                        s.episode_from, s.episode_to, s.fetch_mode, s.filter_id, s.wash_cut,
                        s.wash_cut_filter_id, s.full_season_pack, s.downloader_id,
                        s.tracking_state, s.follow_future, s.search_interval_secs,
                        s.keep_old_versions, s.library_id
                   FROM subscribe_facts sf
                   JOIN subscribes s ON s.id = sf.subscribe_id
                  WHERE sf.path_key = ?1
                    AND s.tracking_state IN ('completed', 'active', 'paused')
                    AND s.wash_cut = 0
                    AND (?2 IS NULL OR s.id > ?2)
                  ORDER BY s.id ASC
                  LIMIT ?3",
            )?;
            let rows = stmt.query_map(
                params![
                    path_key,
                    after_id.map(|id| id.to_string()),
                    limit.min(64) as i64
                ],
                map_subscribe,
            )?;
            rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
        })
    }
}

#[cfg(test)]
#[path = "path_registration_reviews_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "path_registration_reviews_merge_tests.rs"]
mod merge_tests;
