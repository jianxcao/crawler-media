//! Durable cold-cache coverage rechecks for already-completed subscriptions.
//! Separate from `subscribe_completion_pending` so rechecks never replay
//! completion notifications, successor creation, or automatic deletion.

use domain::{MediaId, Subscribe, SubscribeId};
use rusqlite::{Connection, OptionalExtension, params};

use crate::subscribe_completion::{SubscribeCompletionCatalog, ensure_not_merging};
use crate::{Db, Store, StoreError};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SubscribeCoverageRecheck {
    pub subscribe_id: SubscribeId,
    pub recheck_id: SubscribeId,
    pub policy_revision: i64,
    pub media_id: MediaId,
    pub catalog: Option<SubscribeCompletionCatalog>,
}

const MERGE_DEFER_MS: i64 = 30_000;

/// Recompute `subscribes.coverage_due_ms` from the row's current state, coverage,
/// `search_interval_secs`, and fact rows. Clears the deadline to `NULL` when
/// ineligible or when `search_interval_secs <= 0`. Does not touch `policy_revision`.
pub(crate) fn refresh_coverage_due_in_tx(
    tx: &Connection,
    id: SubscribeId,
    now_ms: i64,
) -> Result<(), StoreError> {
    let row: Option<(i64, i64)> = tx
        .query_row(
            "SELECT search_interval_secs,
                    (tracking_state = 'completed' AND wash_cut = 0 AND (
                        (coverage_kind = 'tv' AND episode_to IS NULL)
                        OR EXISTS(
                            SELECT 1 FROM subscribe_facts f
                             WHERE f.subscribe_id = subscribes.id AND f.path_key IS NOT NULL
                        )
                    ))
               FROM subscribes
              WHERE id = ?1",
            [id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((interval_secs, eligible)) = row else {
        return Ok(());
    };
    let due_ms = (eligible != 0 && interval_secs > 0)
        .then(|| now_ms.saturating_add(interval_secs.saturating_mul(1_000)));
    tx.execute(
        "UPDATE subscribes
            SET coverage_due_ms = ?2
          WHERE id = ?1 AND coverage_due_ms IS NOT ?2",
        params![id.to_string(), due_ms],
    )?;
    Ok(())
}

struct DueCoverageCandidate {
    id: SubscribeId,
    policy_revision: i64,
    last_completion_event_id: Option<String>,
    media_id: MediaId,
}

fn schedule_one_due_recheck(
    store: &Store,
    candidate: &DueCoverageCandidate,
    now_ms: i64,
) -> Result<bool, StoreError> {
    store.with_writer(Db::Subscribe, |conn| {
        let tx = crate::write_tx(conn)?;
        let row: Option<(
            String,
            i64,
            i64,
            Option<String>,
            String,
            i64,
            Option<i64>,
            i64,
        )> = tx
            .query_row(
                "SELECT tracking_state, wash_cut, policy_revision, last_completion_event_id,
                        media_id, search_interval_secs, coverage_due_ms,
                        ((coverage_kind = 'tv' AND episode_to IS NULL)
                         OR EXISTS(
                             SELECT 1 FROM subscribe_facts f
                              WHERE f.subscribe_id = subscribes.id AND f.path_key IS NOT NULL
                         ))
                   FROM subscribes
                  WHERE id = ?1",
                [candidate.id.to_string()],
                |r| {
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
                },
            )
            .optional()?;
        let Some((state, wash_cut, policy_rev, event_id, media_raw, interval_secs, due_ms, elig)) =
            row
        else {
            return Ok(false);
        };
        if state != "completed" || wash_cut != 0 || elig == 0 || interval_secs <= 0 {
            refresh_coverage_due_in_tx(&tx, candidate.id, now_ms)?;
            tx.commit()?;
            return Ok(false);
        }
        if policy_rev != candidate.policy_revision
            || event_id != candidate.last_completion_event_id
            || media_raw != candidate.media_id.to_string()
            || due_ms.is_none_or(|due| due > now_ms)
        {
            return Ok(false);
        }
        let merging: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM subscribe_merge_fences WHERE media_id = ?1)",
            [&media_raw],
            |r| r.get(0),
        )?;
        if merging {
            let defer_ms = now_ms.saturating_add(MERGE_DEFER_MS);
            tx.execute(
                "UPDATE subscribes
                    SET coverage_due_ms = MAX(COALESCE(coverage_due_ms, ?2), ?2)
                  WHERE id = ?1",
                params![candidate.id.to_string(), defer_ms],
            )?;
            tx.commit()?;
            return Ok(false);
        }
        let recheck_id = SubscribeId::new();
        let inserted = tx.execute(
            "INSERT INTO subscribe_coverage_rechecks
                 (subscribe_id, recheck_id, policy_revision, media_id,
                  catalog_revision, catalog_tmdb_id, ready_at_ms)
             VALUES (?1, ?2, ?3, ?4, NULL, NULL, ?5)
             ON CONFLICT(subscribe_id) DO NOTHING",
            params![
                candidate.id.to_string(),
                recheck_id.to_string(),
                policy_rev,
                &media_raw,
                now_ms,
            ],
        )?;
        refresh_coverage_due_in_tx(&tx, candidate.id, now_ms)?;
        tx.commit()?;
        Ok(inserted == 1)
    })
}

pub(crate) fn clear_coverage_recheck_in_tx(
    tx: &Connection,
    id: SubscribeId,
) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM subscribe_coverage_rechecks WHERE subscribe_id = ?1",
        [id.to_string()],
    )?;
    Ok(())
}

/// Remap an existing pending coverage recheck after a Media merge moves its
/// subscription from `loser` to `survivor`. Rotates `recheck_id`, syncs
/// `policy_revision` from `subscribes`, clears stale catalog identity, and
/// preserves `ready_at_ms`. Never creates a recheck where none existed.
pub(crate) fn remap_pending_recheck_in_tx(
    tx: &Connection,
    id: SubscribeId,
    loser: MediaId,
    survivor: MediaId,
) -> Result<(), StoreError> {
    let new_recheck_id = SubscribeId::new();
    tx.execute(
        "UPDATE subscribe_coverage_rechecks
            SET recheck_id = ?3,
                media_id = ?4,
                policy_revision = (SELECT policy_revision FROM subscribes WHERE id = ?1),
                catalog_revision = NULL,
                catalog_tmdb_id = NULL
          WHERE subscribe_id = ?1
            AND media_id = ?2
            AND EXISTS (SELECT 1 FROM subscribes WHERE id = ?1 AND media_id = ?4)",
        params![
            id.to_string(),
            loser.to_string(),
            new_recheck_id.to_string(),
            survivor.to_string(),
        ],
    )?;
    Ok(())
}

/// Keep a pending coverage recheck across edits that leave a subscription
/// completed and non-wash-cut, refreshing its identity and policy revision
/// while dropping any prior catalog observation. Clear it otherwise.
pub(crate) fn refresh_pending_recheck_in_tx(
    tx: &Connection,
    current: &Subscribe,
    now_ms: i64,
) -> Result<(), StoreError> {
    let has_existing: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM subscribe_coverage_rechecks WHERE subscribe_id = ?1)",
        [current.id.to_string()],
        |row| row.get(0),
    )?;
    if !has_existing {
        return Ok(());
    }
    if current.tracking_state == "completed" && !current.wash_cut {
        enqueue_coverage_recheck_in_tx(tx, current, None, now_ms)?;
    } else {
        clear_coverage_recheck_in_tx(tx, current.id)?;
    }
    Ok(())
}

pub(crate) fn recheck_is_current(
    db: &Connection,
    recheck: &SubscribeCoverageRecheck,
) -> Result<bool, StoreError> {
    Ok(db.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM subscribe_coverage_rechecks r
             JOIN subscribes s ON s.id = r.subscribe_id
            WHERE r.subscribe_id = ?1
              AND r.recheck_id = ?2
              AND r.policy_revision = ?3
              AND r.media_id = ?4
              AND s.tracking_state = 'completed'
              AND s.wash_cut = 0
              AND s.policy_revision = r.policy_revision
              AND s.media_id = r.media_id
         )",
        params![
            recheck.subscribe_id.to_string(),
            recheck.recheck_id.to_string(),
            recheck.policy_revision,
            recheck.media_id.to_string(),
        ],
        |row| row.get(0),
    )?)
}

pub(crate) fn enqueue_coverage_recheck_in_tx(
    tx: &Connection,
    expected: &Subscribe,
    catalog: Option<&SubscribeCompletionCatalog>,
    now_ms: i64,
) -> Result<bool, StoreError> {
    if expected.tracking_state != "completed" || expected.wash_cut {
        return Ok(false);
    }
    if catalog.is_some_and(|key| key.media_id != expected.media_id) {
        return Err(StoreError::Invalid(
            "Subscribe coverage recheck catalog scope".into(),
        ));
    }
    let db = crate::SubscribeConnection { subscribe: tx };
    if db.get_subscribe(expected.id)?.as_ref() != Some(expected) {
        return Ok(false);
    }
    ensure_not_merging(tx, expected.media_id)?;
    let recheck_id = SubscribeId::new();
    let changed = tx.execute(
        "INSERT INTO subscribe_coverage_rechecks
             (subscribe_id, recheck_id, policy_revision, media_id,
              catalog_revision, catalog_tmdb_id, ready_at_ms)
         SELECT id, ?2, policy_revision, media_id, ?3, ?4, ?5
           FROM subscribes WHERE id = ?1
         ON CONFLICT(subscribe_id) DO UPDATE SET
             recheck_id = excluded.recheck_id,
             policy_revision = excluded.policy_revision,
             media_id = excluded.media_id,
             catalog_revision = excluded.catalog_revision,
             catalog_tmdb_id = excluded.catalog_tmdb_id,
             ready_at_ms = excluded.ready_at_ms",
        params![
            expected.id.to_string(),
            recheck_id.to_string(),
            catalog.map(|key| key.revision),
            catalog.map(|key| key.tmdb_id.as_str()),
            now_ms,
        ],
    )?;
    Ok(changed == 1)
}

impl Store {
    /// Schedule (or replace) a live-catalog coverage recheck for an
    /// already-completed subscription without touching `subscribe_completion_pending`,
    /// `last_completion_event_id`, or successor fields.
    pub fn enqueue_subscribe_coverage_recheck(
        &self,
        expected: &Subscribe,
        catalog: Option<&SubscribeCompletionCatalog>,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        if expected.tracking_state != "completed" || expected.wash_cut {
            return Ok(false);
        }
        if catalog.is_some_and(|key| key.media_id != expected.media_id) {
            return Err(StoreError::Invalid(
                "Subscribe coverage recheck catalog scope".into(),
            ));
        }
        self.with_writer(Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let changed = enqueue_coverage_recheck_in_tx(&tx, expected, catalog, now_ms)?;
            tx.commit()?;
            Ok(changed)
        })
    }

    pub fn pending_subscribe_coverage_recheck(
        &self,
        id: SubscribeId,
    ) -> Result<Option<SubscribeCoverageRecheck>, StoreError> {
        self.with_read(Db::Subscribe, |db| {
            db.query_row(
                "SELECT subscribe_id, recheck_id, policy_revision, media_id,
                        catalog_revision, catalog_tmdb_id
                   FROM subscribe_coverage_rechecks WHERE subscribe_id = ?1",
                [id.to_string()],
                read_recheck,
            )
            .optional()?
            .map(parse_recheck)
            .transpose()
        })
    }

    pub fn due_subscribe_coverage_rechecks(
        &self,
        now_ms: i64,
        limit: usize,
    ) -> Result<Vec<SubscribeCoverageRecheck>, StoreError> {
        self.with_read(Db::Subscribe, |db| {
            let mut query = db.prepare_cached(
                "SELECT subscribe_id, recheck_id, policy_revision, media_id,
                        catalog_revision, catalog_tmdb_id
                   FROM subscribe_coverage_rechecks
                  WHERE ready_at_ms <= ?1
                  ORDER BY ready_at_ms, subscribe_id
                  LIMIT ?2",
            )?;
            query
                .query_map(params![now_ms, limit.min(64) as i64], read_recheck)?
                .map(|row| parse_recheck(row?))
                .collect()
        })
    }

    pub fn subscribe_coverage_recheck_is_current(
        &self,
        recheck: &SubscribeCoverageRecheck,
    ) -> Result<bool, StoreError> {
        self.with_read(Db::Subscribe, |db| recheck_is_current(db, recheck))
    }

    pub fn acknowledge_subscribe_coverage_recheck(
        &self,
        recheck: &SubscribeCoverageRecheck,
        admit: impl FnOnce() -> Result<(), StoreError>,
    ) -> Result<bool, StoreError> {
        self.with_writer(Db::Subscribe, |db| {
            admit()?;
            let changed = db.execute(
                "DELETE FROM subscribe_coverage_rechecks
                  WHERE subscribe_id = ?1 AND recheck_id = ?2 AND policy_revision = ?3",
                params![
                    recheck.subscribe_id.to_string(),
                    recheck.recheck_id.to_string(),
                    recheck.policy_revision,
                ],
            )?;
            Ok(changed == 1)
        })
    }

    pub fn defer_subscribe_coverage_recheck(
        &self,
        recheck: &SubscribeCoverageRecheck,
        ready_at_ms: i64,
        admit: impl FnOnce() -> bool,
    ) -> Result<bool, StoreError> {
        self.with_writer(Db::Subscribe, |db| {
            if !admit() {
                return Ok(false);
            }
            let changed = db.execute(
                "UPDATE subscribe_coverage_rechecks
                    SET ready_at_ms = MAX(ready_at_ms, ?4)
                  WHERE subscribe_id = ?1 AND recheck_id = ?2 AND policy_revision = ?3",
                params![
                    recheck.subscribe_id.to_string(),
                    recheck.recheck_id.to_string(),
                    recheck.policy_revision,
                    ready_at_ms,
                ],
            )?;
            Ok(changed == 1)
        })
    }

    /// Page due completed subscriptions via `subscribes_coverage_due`, enqueue
    /// durable rechecks using `ON CONFLICT(subscribe_id) DO NOTHING` so existing
    /// pending recheck identity/backoff is preserved, and advance `coverage_due_ms`
    /// in the same short Subscribe transaction.
    pub fn schedule_due_coverage_rechecks(
        &self,
        now_ms: i64,
        limit: usize,
    ) -> Result<usize, StoreError> {
        if limit == 0 {
            return Ok(0);
        }
        let candidates = self.with_read(Db::Subscribe, |db| {
            let mut stmt = db.prepare_cached(
                "SELECT id, policy_revision, last_completion_event_id, media_id
                   FROM subscribes
                  WHERE tracking_state = 'completed'
                    AND wash_cut = 0
                    AND coverage_due_ms IS NOT NULL
                    AND coverage_due_ms <= ?1
                  ORDER BY coverage_due_ms ASC, id ASC
                  LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![now_ms, limit.min(64) as i64], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })?;
            rows.map(|row| {
                let (id, policy_revision, last_completion_event_id, media_id) = row?;
                Ok(DueCoverageCandidate {
                    id: id.parse()?,
                    policy_revision,
                    last_completion_event_id,
                    media_id: media_id.parse()?,
                })
            })
            .collect::<Result<Vec<_>, StoreError>>()
        })?;
        let mut scheduled = 0usize;
        for candidate in &candidates {
            if schedule_one_due_recheck(self, candidate, now_ms)? {
                scheduled += 1;
            }
        }
        Ok(scheduled)
    }

    /// Reactivate a completed subscription only if both its exact state and the
    /// triggering coverage recheck identity still match, removing confirmed-missing
    /// saved facts in the same Subscribe transaction.
    pub fn reactivate_for_coverage_recheck(
        &self,
        expected: &Subscribe,
        recheck: &SubscribeCoverageRecheck,
        missing_facts: &[crate::RegisteredFact],
    ) -> Result<bool, StoreError> {
        self.with_writer(Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let db = crate::SubscribeConnection { subscribe: &tx };
            if expected.id != recheck.subscribe_id
                || expected.wash_cut
                || expected.tracking_state != "completed"
                || !recheck_is_current(&tx, recheck)?
                || db.get_subscribe(expected.id)?.as_ref() != Some(expected)
            {
                return Ok(false);
            }
            ensure_not_merging(&tx, expected.media_id)?;
            if !missing_facts.is_empty() {
                let mut rows = Vec::with_capacity(missing_facts.len());
                for fact in missing_facts {
                    let (season, episode) = crate::subscribes::unit_to_sql(fact.unit)?;
                    rows.push((season, episode, fact.score, fact.path.as_str()));
                }
                crate::subscribes::delete_exact_subscribe_facts_in_tx(
                    &tx,
                    expected.id,
                    recheck.policy_revision,
                    &rows,
                )?;
            }
            let mut active = expected.clone();
            active.tracking_state = "active".into();
            db.update_subscribe(&active)?;
            tx.commit()?;
            Ok(true)
        })
    }
}

type RecheckRow = (String, String, i64, String, Option<i64>, Option<String>);

fn read_recheck(r: &rusqlite::Row<'_>) -> rusqlite::Result<RecheckRow> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
    ))
}

fn parse_recheck(
    (subscribe_id, recheck_id, policy_revision, media, revision, tmdb_id): RecheckRow,
) -> Result<SubscribeCoverageRecheck, StoreError> {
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
                "incomplete Subscribe coverage recheck catalog key".into(),
            ));
        }
    };
    Ok(SubscribeCoverageRecheck {
        subscribe_id: subscribe_id.parse()?,
        recheck_id: recheck_id.parse()?,
        policy_revision,
        media_id,
        catalog,
    })
}
