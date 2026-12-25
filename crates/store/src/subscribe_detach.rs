//! Clear Subscribe targets after their Library finalization has committed.

use domain::{LibraryId, Subscribe, SubscribeId, UserId};
use rusqlite::{OptionalExtension, params};

use crate::maps::map_subscribe;
use crate::{Db, Store, StoreError};

/// Persisted review queued when a completed, non-wash subscription is detached
/// from its deleted Library so fallback default-library coverage is rechecked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetachedSubscribeReview {
    pub subscribe_id: SubscribeId,
    pub policy_revision: i64,
}

impl Store {
    /// Leave Subscribes using the same-kind default after their target is removed.
    /// Call after committing library.db; this transaction owns only subscribe.db.
    pub fn detach_subscribes_from_library(&self, library: LibraryId) -> Result<usize, StoreError> {
        self.with_subscribe_write(|db| db.detach_subscribes_from_library(library))
    }

    pub fn due_detached_reviews(
        &self,
        now_ms: i64,
        limit: usize,
    ) -> Result<Vec<DetachedSubscribeReview>, StoreError> {
        self.with_read(Db::Subscribe, |db| {
            let mut stmt = db.prepare_cached(
                "SELECT subscribe_id, policy_revision
                   FROM detached_subscribe_reviews
                  WHERE ready_at_ms <= ?1
                  ORDER BY ready_at_ms ASC, subscribe_id ASC
                  LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![now_ms, limit.min(64) as i64], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?;
            rows.map(|row| {
                let (id, policy_revision) = row?;
                Ok(DetachedSubscribeReview {
                    subscribe_id: id.parse()?,
                    policy_revision,
                })
            })
            .collect()
        })
    }

    pub fn ack_detached_review(
        &self,
        subscribe_id: SubscribeId,
        policy_revision: i64,
    ) -> Result<bool, StoreError> {
        self.with_writer(Db::Subscribe, |db| {
            let changed = db.execute(
                "DELETE FROM detached_subscribe_reviews
                  WHERE subscribe_id = ?1 AND policy_revision = ?2",
                params![subscribe_id.to_string(), policy_revision],
            )?;
            Ok(changed == 1)
        })
    }

    pub fn defer_detached_review(
        &self,
        subscribe_id: SubscribeId,
        policy_revision: i64,
        ready_at_ms: i64,
    ) -> Result<bool, StoreError> {
        self.with_writer(Db::Subscribe, |db| {
            let changed = db.execute(
                "UPDATE detached_subscribe_reviews
                    SET ready_at_ms = MAX(ready_at_ms, ?3)
                  WHERE subscribe_id = ?1 AND policy_revision = ?2",
                params![subscribe_id.to_string(), policy_revision, ready_at_ms],
            )?;
            Ok(changed == 1)
        })
    }

    pub fn subscribe_policy_revision(&self, id: SubscribeId) -> Result<Option<i64>, StoreError> {
        self.with_read(Db::Subscribe, |db| {
            Ok(db
                .query_row(
                    "SELECT policy_revision FROM subscribes WHERE id = ?1",
                    [id.to_string()],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    pub fn list_subscribes_for_user_with_revisions(
        &self,
        user_id: UserId,
    ) -> Result<Vec<(Subscribe, i64)>, StoreError> {
        self.with_read(Db::Subscribe, |db| {
            let mut stmt = db.prepare_cached(
                "SELECT id, user_id, media_id, coverage_kind, season, episode_from, episode_to,
                        fetch_mode, filter_id, wash_cut, wash_cut_filter_id, full_season_pack,
                        downloader_id, tracking_state, follow_future, search_interval_secs,
                        keep_old_versions, library_id, policy_revision
                 FROM subscribes WHERE user_id = ?1",
            )?;
            let rows = stmt.query_map(params![user_id.to_string()], |row| {
                Ok((map_subscribe(row)?, row.get::<_, i64>(18)?))
            })?;
            rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
        })
    }

    pub fn get_subscribe_with_revision(
        &self,
        id: SubscribeId,
    ) -> Result<Option<(Subscribe, i64)>, StoreError> {
        self.with_read(Db::Subscribe, |db| {
            Ok(db
                .query_row(
                    "SELECT id, user_id, media_id, coverage_kind, season, episode_from, episode_to,
                            fetch_mode, filter_id, wash_cut, wash_cut_filter_id, full_season_pack,
                            downloader_id, tracking_state, follow_future, search_interval_secs,
                            keep_old_versions, library_id, policy_revision
                     FROM subscribes WHERE id = ?1",
                    [id.to_string()],
                    |row| Ok((map_subscribe(row)?, row.get::<_, i64>(18)?)),
                )
                .optional()?)
        })
    }

    /// Reactivate a detached completed subscription only if its exact scope and
    /// `policy_revision` still match the queued review.
    pub fn reactivate_detached_subscribe(
        &self,
        expected: &Subscribe,
        policy_revision: i64,
    ) -> Result<bool, StoreError> {
        self.with_writer(Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let db = crate::SubscribeConnection { subscribe: &tx };
            let current_rev: Option<i64> = tx
                .query_row(
                    "SELECT policy_revision FROM subscribes WHERE id = ?1",
                    [expected.id.to_string()],
                    |row| row.get(0),
                )
                .optional()?;
            if current_rev != Some(policy_revision)
                || expected.wash_cut
                || expected.tracking_state != "completed"
                || expected.library_id.is_some()
                || db.get_subscribe(expected.id)?.as_ref() != Some(expected)
            {
                return Ok(false);
            }
            let mut active = expected.clone();
            active.tracking_state = "active".into();
            db.update_subscribe(&active)?;
            tx.commit()?;
            Ok(true)
        })
    }
}

#[path = "subscribe_detach/connection.rs"]
mod connection;
