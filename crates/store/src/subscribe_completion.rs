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
            }))
        })
    }

    pub fn pending_subscribe_completion(
        &self,
        id: SubscribeId,
    ) -> Result<Option<SubscribeCompletionEvent>, StoreError> {
        self.with_read(Db::Subscribe, |db| {
            db.query_row(
                "SELECT subscribe_id,event_id,media_id,policy_revision,catalog_revision,catalog_tmdb_id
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
                "SELECT subscribe_id,event_id,media_id,policy_revision,catalog_revision,catalog_tmdb_id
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
    ) -> Result<(), StoreError> {
        self.with_writer(Db::Subscribe, |db| {
            db.execute(
                "DELETE FROM subscribe_completion_pending
                  WHERE subscribe_id=?1 AND event_id=?2 AND policy_revision=?3",
                params![
                    event.subscribe_id.to_string(),
                    event.event_id.to_string(),
                    event.policy_revision
                ],
            )?;
            Ok(())
        })
    }

    pub fn defer_subscribe_completion(
        &self,
        event: &SubscribeCompletionEvent,
        ready_at_ms: i64,
    ) -> Result<(), StoreError> {
        self.with_writer(Db::Subscribe, |db| {
            db.execute(
                "UPDATE subscribe_completion_pending SET ready_at_ms=MAX(ready_at_ms,?4)
                 WHERE subscribe_id=?1 AND event_id=?2 AND policy_revision=?3",
                params![
                    event.subscribe_id.to_string(),
                    event.event_id.to_string(),
                    event.policy_revision,
                    ready_at_ms
                ],
            )?;
            Ok(())
        })
    }
}

pub(crate) fn completion_is_current(
    db: &Connection,
    event: &SubscribeCompletionEvent,
) -> Result<bool, StoreError> {
    Ok(db.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM subscribe_completion_pending p JOIN subscribes s ON s.id=p.subscribe_id
            WHERE s.id=?1 AND p.event_id=?2 AND s.tracking_state='completed'
              AND s.wash_cut=0 AND s.policy_revision=p.policy_revision AND p.policy_revision=?3 AND s.media_id=p.media_id
              AND s.library_id IS p.library_id AND s.season IS p.season
              AND s.episode_from IS p.episode_from AND s.episode_to IS p.episode_to
         )",
        params![event.subscribe_id.to_string(), event.event_id.to_string(), event.policy_revision],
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

type EventRow = (String, String, String, i64, Option<i64>, Option<String>);

fn read_event(r: &rusqlite::Row<'_>) -> rusqlite::Result<EventRow> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
    ))
}

fn parse_event(
    (id, event, media, policy_revision, revision, tmdb_id): EventRow,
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
    Ok(SubscribeCompletionEvent {
        subscribe_id: id.parse()?,
        media_id,
        event_id: event.parse()?,
        policy_revision,
        catalog,
    })
}

impl Store {
    pub fn delete_subscribe(&self, id: SubscribeId) -> Result<bool, StoreError> {
        self.delete_subscribe_scoped(id, None)
    }

    pub fn delete_subscribe_for_completion(
        &self,
        completion: &crate::SubscribeCompletionEvent,
    ) -> Result<bool, StoreError> {
        self.delete_subscribe_scoped(completion.subscribe_id, Some(completion))
    }

    fn delete_subscribe_scoped(
        &self,
        id: SubscribeId,
        completion: Option<&crate::SubscribeCompletionEvent>,
    ) -> Result<bool, StoreError> {
        let (deleted,release) = self.with_writer(crate::Db::Subscribe, |subscribe| {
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
