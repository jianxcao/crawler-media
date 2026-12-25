//! Subscribe edits and compensation after a failed Jobs update.
use domain::{Subscribe, SubscribeId};
use rusqlite::{Connection, OptionalExtension, params};

use crate::{Db, Store, StoreError, SubscribeConnection};

/// Captures exactly the Subscribe state displaced by this edit. If compensation
/// fails, the current Subscribe and its durable Jobs intent remain authoritative.
pub struct SubscribeEdit {
    previous: Subscribe,
    auto_next_season: bool,
    removed_completion: Option<CompletionSnapshot>,
    removed_recheck: Option<CoverageRecheckSnapshot>,
    removed_detached: Option<DetachedReviewSnapshot>,
    decisions: Vec<DecisionSnapshot>,
    version: EditVersion,
}

struct DecisionSnapshot {
    defer_id: String,
    subscribe_generation: String,
    policy_revision: i64,
    before_state: String,
    after_state: String,
    after_revision: i64,
}

impl DecisionSnapshot {
    fn capture_before(
        conn: &Connection,
        id: SubscribeId,
        generation: &str,
        policy_revision: i64,
    ) -> Result<Vec<Self>, StoreError> {
        let mut stmt = conn.prepare(
            "SELECT defer_id, state, revision FROM subscribe_deferred_candidates
              WHERE subscribe_id = ?1 AND subscribe_generation = ?2
                AND policy_revision = ?3 AND state IN ('deferred', 'rejected')",
        )?;
        let rows = stmt.query_map(
            params![id.to_string(), generation, policy_revision],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )?;
        let mut out = Vec::new();
        for row in rows {
            let (defer_id, before_state, before_revision) = row?;
            let (after_state, after_revision) = if before_state == "deferred" {
                ("invalidated".to_string(), before_revision + 1)
            } else {
                (before_state.clone(), before_revision)
            };
            out.push(Self {
                defer_id,
                subscribe_generation: generation.to_string(),
                policy_revision,
                before_state,
                after_state,
                after_revision,
            });
        }
        Ok(out)
    }

    fn restore(
        &self,
        conn: &Connection,
        id: SubscribeId,
        new_policy_revision: i64,
        now: i64,
    ) -> Result<(), StoreError> {
        let changed = conn.execute(
            "UPDATE subscribe_deferred_candidates
                SET state=?1, policy_revision=?2, revision=revision+1, updated_at=?3
              WHERE defer_id=?4 AND subscribe_id=?5 AND subscribe_generation=?6
                AND policy_revision=?7 AND revision=?8 AND state=?9",
            params![
                self.before_state,
                new_policy_revision,
                now,
                self.defer_id,
                id.to_string(),
                self.subscribe_generation,
                self.policy_revision,
                self.after_revision,
                self.after_state,
            ],
        )?;
        if changed != 1 {
            return Err(StoreError::Conflict(format!(
                "Subscribe {id} deferred candidate {} changed after edit",
                self.defer_id
            )));
        }
        Ok(())
    }
}

#[derive(PartialEq, Eq)]
struct EditVersion {
    policy: i64,
    jobs_generation: String,
    jobs_revision: i64,
}

fn edit_version(conn: &Connection, id: SubscribeId) -> Result<EditVersion, StoreError> {
    Ok(conn.query_row(
        "SELECT policy_revision,jobs_sync_generation,jobs_sync_revision FROM subscribes WHERE id=?1",
        [id.to_string()],
        |row| Ok(EditVersion {
            policy: row.get(0)?,
            jobs_generation: row.get(1)?,
            jobs_revision: row.get(2)?,
        }),
    )?)
}

fn auto_next_season(conn: &Connection, id: SubscribeId) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT auto_next_season FROM subscribes WHERE id=?1",
        [id.to_string()],
        |row| row.get(0),
    )?)
}

impl Store {
    pub fn subscribe_auto_next_season(&self, id: SubscribeId) -> Result<bool, StoreError> {
        self.with_read(Db::Subscribe, |db| auto_next_season(db, id))
    }

    /// Atomically admit coverage and persist the edit, returning the state needed
    /// to compensate if Jobs rejects the new scheduling intent.
    pub fn update_nonoverlapping_subscribe(
        &self,
        subscribe: &Subscribe,
        auto_next: Option<bool>,
    ) -> Result<SubscribeEdit, StoreError> {
        self.with_writer(Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let db = SubscribeConnection { subscribe: &tx };
            let id = subscribe.id;
            let previous = db
                .get_subscribe(id)?
                .ok_or_else(|| StoreError::Missing(format!("Subscribe {id}")))?;
            if previous.coverage != subscribe.coverage
                || previous.library_id != subscribe.library_id
            {
                crate::subscribes::admission::ensure_nonoverlapping(&tx, subscribe)?;
            }
            let auto_next_season = auto_next_season(&tx, id)?;
            let pre_version = edit_version(&tx, id)?;
            let decisions = DecisionSnapshot::capture_before(
                &tx,
                id,
                &pre_version.jobs_generation,
                pre_version.policy,
            )?;
            let completion = CompletionSnapshot::read(&tx, id)?;
            let recheck = CoverageRecheckSnapshot::read(&tx, id)?;
            let detached = DetachedReviewSnapshot::read(&tx, id)?;
            db.update_subscribe_with_auto_next(subscribe, auto_next)?;
            let removed_completion = match completion {
                Some(snapshot) if !CompletionSnapshot::exists(&tx, id)? => Some(snapshot),
                _ => None,
            };
            let removed_recheck = match recheck {
                Some(snapshot) if !CoverageRecheckSnapshot::exists(&tx, id)? => Some(snapshot),
                _ => None,
            };
            let removed_detached = match detached {
                Some(snapshot) if !DetachedReviewSnapshot::exists(&tx, id)? => Some(snapshot),
                _ => None,
            };
            let version = edit_version(&tx, id)?;
            tx.commit()?;
            Ok(SubscribeEdit {
                previous,
                auto_next_season,
                removed_completion,
                removed_recheck,
                removed_detached,
                decisions,
                version,
            })
        })
    }

    pub fn rollback_subscribe_edit(&self, edit: &SubscribeEdit) -> Result<(), StoreError> {
        self.with_writer(Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let id = edit.previous.id;
            if edit_version(&tx, id)? != edit.version
                || (edit.removed_completion.is_some() && CompletionSnapshot::exists(&tx, id)?)
                || (edit.removed_recheck.is_some() && CoverageRecheckSnapshot::exists(&tx, id)?)
                || (edit.removed_detached.is_some() && DetachedReviewSnapshot::exists(&tx, id)?)
            {
                return Err(StoreError::Conflict(format!(
                    "Subscribe {id} changed after edit"
                )));
            }
            let db = SubscribeConnection { subscribe: &tx };
            db.update_subscribe_with_auto_next(&edit.previous, Some(edit.auto_next_season))?;
            if let Some(completion) = &edit.removed_completion {
                completion.restore(&tx, id)?;
            }
            if let Some(recheck) = &edit.removed_recheck {
                recheck.restore(&tx, id)?;
            }
            if let Some(detached) = &edit.removed_detached {
                detached.restore(&tx, id)?;
            }
            if !edit.decisions.is_empty() {
                let new_policy = edit_version(&tx, id)?.policy;
                let now = crate::time::unix_now();
                for decision in &edit.decisions {
                    decision.restore(&tx, id, new_policy, now)?;
                }
            }
            tx.commit()?;
            Ok(())
        })
    }
}

struct CompletionSnapshot {
    event_id: String,
    media_id: String,
    library_id: Option<String>,
    season: Option<i64>,
    episode_from: Option<i64>,
    episode_to: Option<i64>,
    catalog_revision: Option<i64>,
    catalog_tmdb_id: Option<String>,
    ready_at_ms: i64,
    successor_id: Option<String>,
    successor_created: Option<bool>,
}

impl CompletionSnapshot {
    fn exists(conn: &Connection, id: SubscribeId) -> Result<bool, StoreError> {
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM subscribe_completion_pending WHERE subscribe_id=?1)",
            [id.to_string()],
            |row| row.get(0),
        )?)
    }

    fn read(conn: &Connection, id: SubscribeId) -> Result<Option<Self>, StoreError> {
        Ok(conn.query_row(
            "SELECT event_id,media_id,library_id,season,episode_from,episode_to,catalog_revision,
                    catalog_tmdb_id,ready_at_ms,successor_id,successor_created
               FROM subscribe_completion_pending WHERE subscribe_id=?1",
            [id.to_string()],
            |row| Ok(Self {
                event_id: row.get(0)?,
                media_id: row.get(1)?,
                library_id: row.get(2)?,
                season: row.get(3)?,
                episode_from: row.get(4)?,
                episode_to: row.get(5)?,
                catalog_revision: row.get(6)?,
                catalog_tmdb_id: row.get(7)?,
                ready_at_ms: row.get(8)?,
                successor_id: row.get(9)?,
                successor_created: row.get(10)?,
            }),
        ).optional()?)
    }

    fn restore(&self, conn: &Connection, id: SubscribeId) -> Result<(), StoreError> {
        conn.execute(
            "INSERT INTO subscribe_completion_pending
               (subscribe_id,event_id,policy_revision,media_id,library_id,season,episode_from,
                episode_to,catalog_revision,catalog_tmdb_id,ready_at_ms,successor_id,successor_created)
             SELECT id,?2,policy_revision,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12
               FROM subscribes WHERE id=?1",
            params![id.to_string(), self.event_id, self.media_id, self.library_id, self.season,
                self.episode_from, self.episode_to, self.catalog_revision, self.catalog_tmdb_id,
                self.ready_at_ms, self.successor_id, self.successor_created],
        )?;
        Ok(())
    }
}

struct CoverageRecheckSnapshot {
    recheck_id: String,
    catalog_revision: Option<i64>,
    catalog_tmdb_id: Option<String>,
    ready_at_ms: i64,
}

impl CoverageRecheckSnapshot {
    fn exists(conn: &Connection, id: SubscribeId) -> Result<bool, StoreError> {
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM subscribe_coverage_rechecks WHERE subscribe_id=?1)",
            [id.to_string()],
            |row| row.get(0),
        )?)
    }

    fn read(conn: &Connection, id: SubscribeId) -> Result<Option<Self>, StoreError> {
        Ok(conn
            .query_row(
                "SELECT recheck_id, catalog_revision, catalog_tmdb_id, ready_at_ms
                   FROM subscribe_coverage_rechecks WHERE subscribe_id=?1",
                [id.to_string()],
                |row| {
                    Ok(Self {
                        recheck_id: row.get(0)?,
                        catalog_revision: row.get(1)?,
                        catalog_tmdb_id: row.get(2)?,
                        ready_at_ms: row.get(3)?,
                    })
                },
            )
            .optional()?)
    }

    fn restore(&self, conn: &Connection, id: SubscribeId) -> Result<(), StoreError> {
        conn.execute(
            "INSERT INTO subscribe_coverage_rechecks
               (subscribe_id, recheck_id, policy_revision, media_id,
                catalog_revision, catalog_tmdb_id, ready_at_ms)
             SELECT id, ?2, policy_revision, media_id, ?3, ?4, ?5
               FROM subscribes WHERE id=?1",
            params![
                id.to_string(),
                self.recheck_id,
                self.catalog_revision,
                self.catalog_tmdb_id,
                self.ready_at_ms,
            ],
        )?;
        Ok(())
    }
}

struct DetachedReviewSnapshot {
    ready_at_ms: i64,
}

impl DetachedReviewSnapshot {
    fn exists(conn: &Connection, id: SubscribeId) -> Result<bool, StoreError> {
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM detached_subscribe_reviews WHERE subscribe_id=?1)",
            [id.to_string()],
            |row| row.get(0),
        )?)
    }

    fn read(conn: &Connection, id: SubscribeId) -> Result<Option<Self>, StoreError> {
        Ok(conn
            .query_row(
                "SELECT ready_at_ms FROM detached_subscribe_reviews WHERE subscribe_id=?1",
                [id.to_string()],
                |row| {
                    Ok(Self {
                        ready_at_ms: row.get(0)?,
                    })
                },
            )
            .optional()?)
    }

    fn restore(&self, conn: &Connection, id: SubscribeId) -> Result<(), StoreError> {
        conn.execute(
            "INSERT INTO detached_subscribe_reviews (subscribe_id, policy_revision, ready_at_ms)
             SELECT id, policy_revision, ?2 FROM subscribes WHERE id=?1",
            params![id.to_string(), self.ready_at_ms],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use domain::{Coverage, FetchMode, FilterId, Media, MediaId, MediaKind, UserId};

    #[test]
    fn rollback_restores_removed_coverage_recheck() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data")).unwrap();
        let media = MediaId::new();
        store
            .insert_media(&Media {
                id: media,
                kind: MediaKind::Tv,
                title: "Show".into(),
                year: Some(2025),
                original_title: None,
                aliases: vec![],
                tmdb_id: None,
                douban_id: None,
                tvdb_id: None,
                bangumi_id: None,
                anilist_id: None,
            })
            .unwrap();
        let sub = Subscribe {
            id: SubscribeId::new(),
            user_id: UserId::new(),
            media_id: media,
            coverage: Coverage::Tv {
                season: 1,
                episode_from: 1,
                episode_to: Some(2),
            },
            fetch_mode: FetchMode::Both,
            filter_id: FilterId::new(),
            wash_cut: false,
            wash_cut_filter_id: None,
            full_season_pack: false,
            downloader_id: None,
            tracking_state: "completed".into(),
            follow_future: false,
            search_interval_secs: 1800,
            keep_old_versions: false,
            library_id: None,
        };
        store.insert_subscribe(&sub).unwrap();
        assert!(
            store
                .enqueue_subscribe_coverage_recheck(&sub, None, 1_000)
                .unwrap()
        );
        let original = store
            .pending_subscribe_coverage_recheck(sub.id)
            .unwrap()
            .unwrap();

        let mut paused = sub.clone();
        paused.tracking_state = "paused".into();
        let edit = store
            .update_nonoverlapping_subscribe(&paused, None)
            .unwrap();
        assert!(
            store
                .pending_subscribe_coverage_recheck(sub.id)
                .unwrap()
                .is_none()
        );

        store.rollback_subscribe_edit(&edit).unwrap();
        let restored = store
            .pending_subscribe_coverage_recheck(sub.id)
            .unwrap()
            .unwrap();
        assert_eq!(restored.recheck_id, original.recheck_id);
        assert!(
            store
                .subscribe_coverage_recheck_is_current(&restored)
                .unwrap()
        );
    }
}
