//! Pending completion work owned by the same writer as Subscribe's state.

use domain::{MediaId, MediaKind, Subscribe, SubscribeId};
use rusqlite::{Connection, OptionalExtension, params};

use crate::{Db, Store, StoreError};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SubscribeCompletionCatalog {
    pub media_id: MediaId,
    pub revision: i64,
    pub tmdb_id: String,
}

#[derive(Clone, Debug)]
pub struct SubscribeCompletionEvent {
    pub subscribe_id: SubscribeId,
    pub media_id: MediaId,
    /// Also reserves the intended new Subscribe's ID for idempotent retries.
    pub event_id: SubscribeId,
    pub policy_revision: i64,
    pub catalog: Option<SubscribeCompletionCatalog>,
    pub successor_id: Option<SubscribeId>,
    pub successor_created: Option<bool>,
}

impl Store {
    pub fn subscribe_completion_catalog(
        &self,
        media_id: MediaId,
    ) -> Result<Option<SubscribeCompletionCatalog>, StoreError> {
        self.library_read_snapshot(|db| {
            let Some(media) = db.get_media(media_id)? else {
                return Ok(None);
            };
            crate::library_write::publish::ensure_media_writable(db.library, media_id)?;
            let Some(tmdb_id) = media.tmdb_id.filter(|_| media.kind == MediaKind::Tv) else {
                return Ok(None);
            };
            Ok(db
                .media_revision(media_id)?
                .map(|revision| SubscribeCompletionCatalog {
                    media_id,
                    revision,
                    tmdb_id,
                }))
        })?
    }

    /// Compare the original Subscribe and record the outbox event before making
    /// completed state visible; publishing across databases cannot lose the intent.
    pub fn accept_subscribe_completion(
        &self,
        expected: &Subscribe,
        catalog: Option<&SubscribeCompletionCatalog>,
        now_ms: i64,
    ) -> Result<Option<SubscribeCompletionEvent>, StoreError> {
        if expected.tracking_state != "active" || expected.wash_cut {
            return Ok(None);
        }
        if catalog.is_some_and(|key| key.media_id != expected.media_id) {
            return Err(StoreError::Invalid(
                "Subscribe completion catalog scope".into(),
            ));
        }
        self.with_writer(Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let db = crate::SubscribeConnection { subscribe: &tx };
            if db.get_subscribe(expected.id)?.as_ref() != Some(expected) {
                return Ok(None);
            }
            ensure_not_merging(&tx, expected.media_id)?;
            let mut completed = expected.clone();
            completed.tracking_state = "completed".into();
            db.update_subscribe(&completed)?;
            let event_id = SubscribeId::new();
            tx.execute(
                "UPDATE subscribes
                    SET last_completion_event_id = ?2,
                        completion_notice_cleanup_event_id = NULL
                  WHERE id = ?1",
                params![expected.id.to_string(), event_id.to_string()],
            )?;
            crate::subscribe_coverage_rechecks::refresh_coverage_due_in_tx(
                &tx,
                expected.id,
                now_ms,
            )?;
            let policy_revision = tx.query_row(
                "INSERT INTO subscribe_completion_pending
                 (subscribe_id,event_id,policy_revision,media_id,library_id,season,
                  episode_from,episode_to,catalog_revision,catalog_tmdb_id,ready_at_ms)
                 SELECT id,?2,policy_revision,media_id,library_id,season,episode_from,episode_to,?3,?4,?5
                   FROM subscribes WHERE id=?1 RETURNING policy_revision",
                params![
                    expected.id.to_string(), event_id.to_string(), catalog.map(|key| key.revision),
                    catalog.map(|key| key.tmdb_id.as_str()), now_ms
                ],
                |row| row.get(0),
            )?;
            tx.commit()?;
            Ok(Some(SubscribeCompletionEvent {
                subscribe_id: expected.id,
                media_id: expected.media_id,
                event_id,
                policy_revision,
                catalog: catalog.cloned(),
                successor_id: None,
                successor_created: None,
            }))
        })
    }

    pub fn pending_subscribe_completion(
        &self,
        id: SubscribeId,
    ) -> Result<Option<SubscribeCompletionEvent>, StoreError> {
        self.with_read(Db::Subscribe, |db| {
            db.query_row(
                "SELECT subscribe_id,event_id,media_id,policy_revision,catalog_revision,catalog_tmdb_id,
                        successor_id,successor_created
                   FROM subscribe_completion_pending WHERE subscribe_id=?1",
                [id.to_string()],
                read_event,
            )
            .optional()?
            .map(parse_event)
            .transpose()
        })
    }

    pub fn due_subscribe_completions(
        &self,
        now_ms: i64,
        limit: usize,
    ) -> Result<Vec<SubscribeCompletionEvent>, StoreError> {
        self.with_read(Db::Subscribe, |db| {
            let mut query = db.prepare_cached(
                "SELECT subscribe_id,event_id,media_id,policy_revision,catalog_revision,catalog_tmdb_id,
                        successor_id,successor_created
                   FROM subscribe_completion_pending WHERE ready_at_ms<=?1
                   ORDER BY ready_at_ms,subscribe_id LIMIT ?2",
            )?;
            query
                .query_map(params![now_ms, limit.min(64) as i64], read_event)?
                .map(|row| parse_event(row?))
                .collect()
        })
    }

    pub fn subscribe_completion_is_current(
        &self,
        event: &SubscribeCompletionEvent,
    ) -> Result<bool, StoreError> {
        self.with_read(Db::Subscribe, |db| completion_is_current(db, event))
    }

    pub fn acknowledge_subscribe_completion(
        &self,
        event: &SubscribeCompletionEvent,
        admit: impl FnOnce() -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        self.with_writer(Db::Subscribe, |db| {
            admit()?;
            db.execute(
                "DELETE FROM subscribe_completion_pending
                  WHERE subscribe_id=?1 AND event_id=?2 AND policy_revision=?3 AND media_id=?4",
                params![
                    event.subscribe_id.to_string(),
                    event.event_id.to_string(),
                    event.policy_revision,
                    event.media_id.to_string(),
                ],
            )?;
            Ok(())
        })
    }

    pub fn defer_subscribe_completion(
        &self,
        event: &SubscribeCompletionEvent,
        ready_at_ms: i64,
        admit: impl FnOnce() -> bool,
    ) -> Result<bool, StoreError> {
        self.with_writer(Db::Subscribe, |db| {
            if !admit() {
                return Ok(false);
            }
            db.execute(
                "UPDATE subscribe_completion_pending SET ready_at_ms=MAX(ready_at_ms,?4)
                 WHERE subscribe_id=?1 AND event_id=?2 AND policy_revision=?3 AND media_id=?5",
                params![
                    event.subscribe_id.to_string(),
                    event.event_id.to_string(),
                    event.policy_revision,
                    ready_at_ms,
                    event.media_id.to_string(),
                ],
            )?;
            Ok(true)
        })
    }

    /// Record the parent's successor and claim its at-most-once notice. The
    /// child's automatic renewal choice commits when the child is inserted.
    pub fn record_subscribe_successor(
        &self,
        parent_id: SubscribeId,
        child_id: SubscribeId,
        admit: impl FnOnce() -> Result<(), StoreError>,
    ) -> Result<bool, StoreError> {
        self.with_app(|app| {
            admit()?;
            Ok(app.app.execute(
                "INSERT INTO settings (key,value) VALUES (?1,?2) ON CONFLICT(key) DO NOTHING",
                params![
                    format!("subscribe.next_season_created:{parent_id}"),
                    child_id.to_string()
                ],
            )? == 1)
        })
    }

    pub fn subscribe_notice_cleanup_pending(&self, id: SubscribeId) -> Result<bool, StoreError> {
        Ok(self.subscribe_notice_cleanup_event_id(id)?.is_some())
    }

    pub fn subscribe_notice_cleanup_event_id(
        &self,
        id: SubscribeId,
    ) -> Result<Option<String>, StoreError> {
        self.with_read(Db::Subscribe, |db| {
            Ok(db
                .query_row(
                    "SELECT completion_notice_cleanup_event_id FROM subscribes WHERE id=?1",
                    [id.to_string()],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten())
        })
    }

    pub fn pending_subscribe_notice_cleanups(
        &self,
        limit: usize,
    ) -> Result<Vec<SubscribeId>, StoreError> {
        self.with_read(Db::Subscribe, |db| {
            let mut stmt = db.prepare_cached(
                "SELECT id FROM subscribes
                  WHERE completion_notice_cleanup_event_id IS NOT NULL
                    AND tracking_state != 'completed'
                    AND NOT EXISTS (
                        SELECT 1 FROM subscribe_completion_pending p
                         WHERE p.subscribe_id = subscribes.id
                    )
                  ORDER BY id ASC
                  LIMIT ?1",
            )?;
            let rows = stmt.query_map([limit.min(64) as i64], |row| row.get::<_, String>(0))?;
            rows.map(|row| Ok(row?.parse()?)).collect()
        })
    }

    pub fn clear_subscribe_notice_cleanup(
        &self,
        id: SubscribeId,
        expected_event_id: &str,
    ) -> Result<bool, StoreError> {
        self.with_writer(Db::Subscribe, |db| {
            let changed = db.execute(
                "UPDATE subscribes
                    SET completion_notice_cleanup_event_id = NULL
                  WHERE id = ?1
                    AND tracking_state != 'completed'
                    AND completion_notice_cleanup_event_id = ?2
                    AND NOT EXISTS (
                        SELECT 1 FROM subscribe_completion_pending p
                         WHERE p.subscribe_id = subscribes.id
                    )",
                params![id.to_string(), expected_event_id],
            )?;
            Ok(changed == 1)
        })
    }
}

pub(crate) fn remap_pending_completion_in_tx(
    tx: &Connection,
    id: SubscribeId,
    loser: MediaId,
    survivor: MediaId,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE subscribe_completion_pending AS p
            SET media_id=?3, catalog_revision=NULL, catalog_tmdb_id=NULL
          WHERE subscribe_id=?1 AND media_id=?2 AND EXISTS (
            SELECT 1 FROM subscribes s WHERE s.id=p.subscribe_id AND s.media_id=?3
              AND s.tracking_state='completed' AND s.wash_cut=0
              AND s.policy_revision=p.policy_revision)",
        params![id.to_string(), loser.to_string(), survivor.to_string()],
    )?;
    Ok(())
}

pub(crate) fn completion_is_current(
    db: &Connection,
    event: &SubscribeCompletionEvent,
) -> Result<bool, StoreError> {
    Ok(db.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM subscribe_completion_pending p JOIN subscribes s ON s.id=p.subscribe_id
            WHERE s.id=?1 AND p.event_id=?2 AND s.tracking_state='completed'
              AND s.wash_cut=0 AND s.policy_revision=p.policy_revision AND p.policy_revision=?3
              AND s.media_id=p.media_id AND p.media_id=?4
              AND s.library_id IS p.library_id AND s.season IS p.season
              AND s.episode_from IS p.episode_from AND s.episode_to IS p.episode_to
         )",
        params![
            event.subscribe_id.to_string(),
            event.event_id.to_string(),
            event.policy_revision,
            event.media_id.to_string(),
        ],
        |row| row.get(0),
    )?)
}

pub(crate) fn ensure_not_merging(db: &Connection, media_id: MediaId) -> Result<(), StoreError> {
    let merging: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM subscribe_merge_fences WHERE media_id=?1)",
        [media_id.to_string()],
        |row| row.get(0),
    )?;
    if merging {
        return Err(StoreError::Protected("Subscribe Media merge fenced".into()));
    }
    Ok(())
}

type EventRow = (
    String,
    String,
    String,
    i64,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<i64>,
);

fn read_event(r: &rusqlite::Row<'_>) -> rusqlite::Result<EventRow> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
        r.get(7)?,
    ))
}

fn parse_event(
    (id, event, media, policy_revision, revision, tmdb_id, successor_id, successor_created): EventRow,
) -> Result<SubscribeCompletionEvent, StoreError> {
    let media_id = media.parse()?;
    let catalog = match (revision, tmdb_id) {
        (Some(revision), Some(tmdb_id)) => Some(SubscribeCompletionCatalog {
            media_id,
            revision,
            tmdb_id,
        }),
        (None, None) => None,
        _ => {
            return Err(StoreError::Invalid(
                "incomplete Subscribe completion catalog key".into(),
            ));
        }
    };
    let (successor_id, successor_created) = match (successor_id, successor_created) {
        (Some(raw_id), Some(flag @ (0 | 1))) => (Some(raw_id.parse()?), Some(flag == 1)),
        (None, None) => (None, None),
        _ => {
            return Err(StoreError::Invalid(
                "invalid Subscribe completion successor record".into(),
            ));
        }
    };
    Ok(SubscribeCompletionEvent {
        subscribe_id: id.parse()?,
        media_id,
        event_id: event.parse()?,
        policy_revision,
        catalog,
        successor_id,
        successor_created,
    })
}

impl Store {
    pub fn delete_subscribe(&self, id: SubscribeId) -> Result<bool, StoreError> {
        self.delete_subscribe_scoped(id, None, || Ok(()))
    }

    pub fn delete_subscribe_for_completion(
        &self,
        completion: &crate::SubscribeCompletionEvent,
        admit: impl FnOnce() -> Result<(), StoreError>,
    ) -> Result<bool, StoreError> {
        self.delete_subscribe_scoped(completion.subscribe_id, Some(completion), admit)
    }

    fn delete_subscribe_scoped(
        &self,
        id: SubscribeId,
        completion: Option<&crate::SubscribeCompletionEvent>,
        admit: impl FnOnce() -> Result<(), StoreError>,
    ) -> Result<bool, StoreError> {
        // A retry must obtain fresh file and settings observations after contention.
        let wait = if completion.is_some() {
            std::time::Duration::ZERO
        } else {
            std::time::Duration::from_secs(1)
        };
        let (deleted,release) = self.writers.with_writer_timeout(wait, Db::Subscribe, |subscribe| {
            admit()?;
            let tx = crate::write_tx(subscribe)?;
            let release=tx.query_row("SELECT jobs_sync_generation,lifecycle_epoch,media_id FROM subscribes WHERE id=?1",[id.to_string()],|row|Ok((row.get::<_,String>(0)?,row.get::<_,i64>(1)?,row.get::<_,String>(2)?))).optional()?.map(|(generation,epoch,media)|Ok::<_,StoreError>(crate::SubscribeCreation{id,generation,epoch,media_id:media.parse()?})).transpose()?;

            if let Some(completion) = completion {
                if !crate::subscribe_completion::completion_is_current(&tx, completion)? {
                    return Ok((false, None));
                }
                if let Some(release) = &release {
                    crate::subscribe_completion::ensure_not_merging(&tx, release.media_id)?;
                }
            }
            tx.execute("UPDATE subscribe_reference_ops SET state='releasing',release_mode='ordinary',compensation_json=NULL WHERE generation IN (SELECT jobs_sync_generation FROM subscribes WHERE id=?1) AND state='committed'",[id.to_string()])?;
            tx.execute("INSERT OR REPLACE INTO subscribe_jobs_cleanup(id,generation) SELECT id,jobs_sync_generation FROM subscribes WHERE id=?1", [id.to_string()])?;
            let n = tx.execute(
                "DELETE FROM subscribes WHERE id = ?1",
                params![id.to_string()],
            )?;
            tx.commit()?;
            Ok((n > 0,release))
        })?;
        if completion.is_some() && !deleted {
            return Ok(false);
        }
        if let Some(release) = release
            && let Err(error) = self.close_subscribe_retention(&release)
        {
            tracing::warn!(subscribe_id=%id,%error,"Subscribe release remains durably pending");
        }
        // L4: per-subscription settings (`subscribe.<name>:<id>`, e.g. the
        // completion notice marker) live in the app database; drop them too.
        if let Err(error) = self.with_app(|app| {
            app.app.execute(
                "DELETE FROM settings WHERE key LIKE 'subscribe.%:' || ?1",
                params![id.to_string()],
            )?;
            Ok(())
        }) {
            tracing::warn!(subscribe_id=%id,%error,"Subscribe deleted; App setting cleanup failed");
        }
        Ok(deleted)
    }
}
