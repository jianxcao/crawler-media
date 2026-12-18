//! Recover the Subscribe consequences of a committed Library reclassification.

use crate::{Store, StoreError, SubscribeUnit};
use domain::{LedgerId, LibraryId, MediaId, Subscribe};
use rusqlite::{Connection, params};
use std::collections::HashSet;

#[derive(Debug)]
pub struct SubscribeCoverageReview {
    pub id: i64,
    pub media_id: MediaId,
    pub library_id: LibraryId,
    pub path: String,
    pub unit: SubscribeUnit,
}

/// Call inside the transaction that removes a file's published coordinates.
pub(crate) fn record_in_tx(tx: &Connection, file_id: LedgerId) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO pending_subscribe_coverage_reviews
             (file_id,file_revision,media_id,library_id,path,season,episode)
         SELECT f.file_id,f.file_revision,f.media_id,f.library_id,f.display_path,u.season,u.episode
         FROM library_files f JOIN library_file_units u USING(file_id)
         WHERE f.file_id=?1
         ON CONFLICT(file_id,file_revision,season,episode) DO NOTHING",
        [file_id.to_string()],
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
    Ok(tx.execute(
        "UPDATE pending_subscribe_coverage_reviews SET media_id=?1
         WHERE review_id IN (SELECT review_id FROM pending_subscribe_coverage_reviews
                              WHERE media_id=?2 LIMIT 64)",
        params![survivor.to_string(), loser.to_string()],
    )?)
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
                "SELECT review_id,media_id,library_id,path,season,episode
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
                    ))
                },
            )?;
            rows.map(|row| {
                let (id, media, library, path, season, episode) = row?;
                Ok(SubscribeCoverageReview {
                    id,
                    media_id: media.parse()?,
                    library_id: library.parse()?,
                    path,
                    unit: coordinates(season, episode),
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

    pub fn acknowledge_subscribe_coverage_review(
        &self,
        review: &SubscribeCoverageReview,
    ) -> Result<(), StoreError> {
        self.with_writer(crate::Db::Library, |conn| {
            // A caller may still hold the pre-merge scope it originally read.
            conn.execute(
                "DELETE FROM pending_subscribe_coverage_reviews WHERE review_id=?1 AND media_id=?2
                 AND NOT EXISTS(SELECT 1 FROM media WHERE media_id=?2 AND identity_state='merging')",
                params![review.id, review.media_id.to_string()],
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
                    SET ready_at_ms=MAX(ready_at_ms,?3) WHERE review_id=?1 AND media_id=?2",
                params![review.id, review.media_id.to_string(), retry_at_ms],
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
                "SELECT season,episode,path FROM pending_subscribe_coverage_reviews
                  WHERE media_id=?1 AND library_id=?2",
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
        invalidate: bool,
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
            if merging || expected.media_id != review.media_id
                || db.get_subscribe(expected.id)?.as_ref() != Some(expected)
            {
                return Err(StoreError::Conflict(
                    "Subscribe scope changed during coverage review".into(),
                ));
            }
            if invalidate {
                let (season, episode) = review.unit;
                tx.execute(
                    "DELETE FROM subscribe_facts WHERE subscribe_id=?1 AND season=?2 AND episode=?3 AND path=?4",
                    params![expected.id.to_string(), season.map_or(-1, i64::from),
                        episode.map_or(-1, i64::from), review.path],
                )?;
            }
            if reactivate {
                let mut active = expected.clone();
                active.tracking_state = "active".into();
                db.update_subscribe(&active)?;
            }
            tx.commit()?;
            Ok(())
        })
    }
}
