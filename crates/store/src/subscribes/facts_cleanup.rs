//! Guarded fact deletion bound to exact observed `(unit, score, path)` rows so
//! concurrent ingests or surviving unregistered copies are never wiped.

use domain::{MediaId, Subscribe, SubscribeId};
use rusqlite::{OptionalExtension, params};
use std::collections::HashSet;

use crate::{Db, Store, StoreError, SubscribeUnit};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservedSubscribeFact {
    pub season: u32,
    pub episode: u32,
    pub score: i32,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegisteredFact {
    pub unit: SubscribeUnit,
    pub score: i32,
    pub path: String,
}

fn decode_subscribe_unit(season: i64, episode: i64) -> rusqlite::Result<SubscribeUnit> {
    match (season, episode) {
        (-1, -1) => Ok((None, None)),
        (s, e) if s >= 0 && e >= 0 => Ok((
            Some(u32::try_from(s).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, s))?),
            Some(u32::try_from(e).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(1, e))?),
        )),
        _ => Err(rusqlite::Error::InvalidColumnType(
            0,
            "subscribe_facts unit".into(),
            rusqlite::types::Type::Integer,
        )),
    }
}

pub(crate) fn unit_to_sql(unit: SubscribeUnit) -> Result<(i64, i64), StoreError> {
    match unit {
        (None, None) => Ok((-1, -1)),
        (Some(season), Some(episode)) => Ok((i64::from(season), i64::from(episode))),
        _ => Err(StoreError::Invalid("partial subscribe unit".into())),
    }
}

pub(crate) fn delete_exact_subscribe_facts_in_tx(
    tx: &rusqlite::Connection,
    subscribe_id: SubscribeId,
    expected_policy_revision: i64,
    facts: &[(i64, i64, i32, &str)],
) -> Result<usize, StoreError> {
    let id = subscribe_id.to_string();
    let current_revision: Option<i64> = tx
        .query_row(
            "SELECT policy_revision FROM subscribes WHERE id = ?1",
            [&id],
            |row| row.get(0),
        )
        .optional()?;
    if current_revision != Some(expected_policy_revision) {
        return Ok(0);
    }
    let mut stmt = tx.prepare(
        "DELETE FROM subscribe_facts
          WHERE subscribe_id = ?1
            AND season = ?2
            AND episode = ?3
            AND score = ?4
            AND path = ?5",
    )?;
    let mut deleted = 0usize;
    for &(season, episode, score, path) in facts {
        deleted += stmt.execute(params![&id, season, episode, score, path])?;
    }
    Ok(deleted)
}

impl Store {
    /// Load episode-scoped `subscribe_facts` rows carrying a path, without
    /// touching `library.db`.
    pub fn load_subscribe_fact_rows(
        &self,
        subscribe_id: SubscribeId,
    ) -> Result<Vec<ObservedSubscribeFact>, StoreError> {
        self.with_read(Db::Subscribe, |subscribe| {
            let mut stmt = subscribe.prepare(
                "SELECT season, episode, score, path
                   FROM subscribe_facts
                  WHERE subscribe_id = ?1
                    AND season >= 0
                    AND episode >= 0
                    AND path IS NOT NULL",
            )?;
            let rows = stmt.query_map(params![subscribe_id.to_string()], |row| {
                Ok(ObservedSubscribeFact {
                    season: row.get::<_, i64>(0)? as u32,
                    episode: row.get::<_, i64>(1)? as u32,
                    score: row.get(2)?,
                    path: row.get(3)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Load episode and whole-movie `subscribe_facts` rows registered at `path_key`.
    pub fn load_registered_subscribe_facts(
        &self,
        subscribe_id: SubscribeId,
        path_key: &str,
    ) -> Result<Vec<RegisteredFact>, StoreError> {
        self.with_read(Db::Subscribe, |subscribe| {
            let mut stmt = subscribe.prepare(
                "SELECT season, episode, score, path
                   FROM subscribe_facts
                  WHERE subscribe_id = ?1
                    AND path_key = ?2
                    AND path IS NOT NULL
                    AND ((season = -1 AND episode = -1) OR (season >= 0 AND episode >= 0))",
            )?;
            let rows = stmt.query_map(params![subscribe_id.to_string(), path_key], |row| {
                let unit = decode_subscribe_unit(row.get(0)?, row.get(1)?)?;
                Ok(RegisteredFact {
                    unit,
                    score: row.get(2)?,
                    path: row.get(3)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Delete only facts whose exact `(season, episode, score, path)` still
    /// matches the pre-cleanup observation while `policy_revision` is unchanged.
    /// When at least one fact is actually removed from a completed non-wash-cut
    /// subscription, enqueue a coverage recheck inside the same transaction.
    pub fn delete_observed_subscribe_facts(
        &self,
        subscribe_id: SubscribeId,
        expected_policy_revision: i64,
        facts: &[ObservedSubscribeFact],
        now_ms: i64,
    ) -> Result<usize, StoreError> {
        if facts.is_empty() {
            return Ok(0);
        }
        let rows: Vec<(i64, i64, i32, &str)> = facts
            .iter()
            .map(|fact| {
                (
                    i64::from(fact.season),
                    i64::from(fact.episode),
                    fact.score,
                    fact.path.as_str(),
                )
            })
            .collect();
        self.delete_exact_subscribe_facts(subscribe_id, expected_policy_revision, &rows, now_ms)
    }

    /// Delete only facts (episodes or whole movies) whose exact `(unit, score, path)`
    /// matches while the subscription remains completed, active, or paused,
    /// non-wash-cut, bound to `expected_media_id`, unfenced for merge, and at
    /// `expected_policy_revision`. Coverage recheck enqueueing stays limited to
    /// completed non-wash-cut subscriptions.
    pub fn delete_registered_subscribe_facts(
        &self,
        subscribe_id: SubscribeId,
        expected_media_id: MediaId,
        expected_policy_revision: i64,
        facts: &[RegisteredFact],
        now_ms: i64,
    ) -> Result<usize, StoreError> {
        if facts.is_empty() {
            return Ok(0);
        }
        let mut rows = Vec::with_capacity(facts.len());
        for fact in facts {
            let (season, episode) = unit_to_sql(fact.unit)?;
            rows.push((season, episode, fact.score, fact.path.as_str()));
        }
        self.with_writer(Db::Subscribe, |subscribe| {
            let tx = crate::write_tx(subscribe)?;
            crate::subscribe_completion::ensure_not_merging(&tx, expected_media_id)?;
            let row: Option<(String, i64, String, i64)> = tx
                .query_row(
                    "SELECT media_id, policy_revision, tracking_state, wash_cut
                       FROM subscribes WHERE id = ?1",
                    [subscribe_id.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?;
            let Some((current_media, current_revision, tracking_state, wash_cut)) = row else {
                return Ok(0);
            };
            if current_media != expected_media_id.to_string() {
                return Err(StoreError::Conflict(
                    "subscribe media changed during path registration review".into(),
                ));
            }
            if current_revision != expected_policy_revision
                || !matches!(tracking_state.as_str(), "completed" | "active" | "paused")
                || wash_cut != 0
            {
                return Ok(0);
            }
            let deleted = delete_exact_subscribe_facts_in_tx(
                &tx,
                subscribe_id,
                expected_policy_revision,
                &rows,
            )?;
            finish_fact_delete_in_tx(&tx, subscribe_id, deleted, now_ms)?;
            tx.commit()?;
            Ok(deleted)
        })
    }

    /// Reactivate a completed non-wash-cut subscription for manual missing-resource
    /// search, retiring any explicitly contradicted facts in the same `Db::Subscribe`
    /// transaction after verifying the subscription snapshot, `policy_revision`, and
    /// merge fence.
    pub fn reactivate_missing_search(
        &self,
        expected: &Subscribe,
        policy_revision: i64,
        contradicted: &[RegisteredFact],
    ) -> Result<(), StoreError> {
        if expected.wash_cut || expected.tracking_state != "completed" {
            return Err(StoreError::Conflict(
                "subscription is not a completed non-wash-cut subscription".into(),
            ));
        }
        let mut seen = HashSet::with_capacity(contradicted.len());
        let mut rows = Vec::with_capacity(contradicted.len());
        for fact in contradicted {
            let (season, episode) = unit_to_sql(fact.unit)?;
            if seen.insert((season, episode, fact.score, fact.path.as_str())) {
                rows.push((season, episode, fact.score, fact.path.as_str()));
            }
        }
        self.with_writer(Db::Subscribe, |subscribe| {
            let tx = crate::write_tx(subscribe)?;
            let current_revision: Option<i64> = tx
                .query_row(
                    "SELECT policy_revision FROM subscribes WHERE id = ?1",
                    [expected.id.to_string()],
                    |row| row.get(0),
                )
                .optional()?;
            if current_revision != Some(policy_revision) {
                return Err(StoreError::Conflict(
                    "subscription policy revision changed".into(),
                ));
            }
            let db = crate::SubscribeConnection { subscribe: &tx };
            if db.get_subscribe(expected.id)?.as_ref() != Some(expected) {
                return Err(StoreError::Conflict("subscription changed".into()));
            }
            crate::subscribe_completion::ensure_not_merging(&tx, expected.media_id)?;
            if !rows.is_empty() {
                let deleted =
                    delete_exact_subscribe_facts_in_tx(&tx, expected.id, policy_revision, &rows)?;
                if deleted != rows.len() {
                    return Err(StoreError::Conflict("subscription facts changed".into()));
                }
            }
            let mut active = expected.clone();
            active.tracking_state = "active".into();
            db.update_subscribe(&active)?;
            tx.commit()?;
            Ok(())
        })
    }

    /// Remove stale `subscribe_facts` rows still pointing at an unowned old STRM
    /// source path for `media_id`, enqueueing coverage rechecks for affected
    /// completed non-wash-cut subscriptions in the same Subscribe transaction.
    pub fn invalidate_unowned_strm_old_path_facts(
        &self,
        media_id: MediaId,
        old_path: &str,
        now_ms: i64,
    ) -> Result<usize, StoreError> {
        let old_key = self.recorded_path_key(old_path);
        let media_str = media_id.to_string();
        let has_stale: bool = self.with_read(Db::Subscribe, |subscribe| {
            Ok(subscribe.query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM subscribe_facts sf
                     JOIN subscribes s ON s.id = sf.subscribe_id
                     WHERE sf.path_key = ?1 AND s.media_id = ?2
                 )",
                params![old_key, media_str],
                |row| row.get(0),
            )?)
        })?;
        if !has_stale {
            return Ok(0);
        }
        self.with_writer(Db::Subscribe, |subscribe| {
            let tx = crate::write_tx(subscribe)?;
            crate::subscribe_completion::ensure_not_merging(&tx, media_id)?;
            let affected: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT DISTINCT s.id
                       FROM subscribe_facts sf
                       JOIN subscribes s ON s.id = sf.subscribe_id
                      WHERE sf.path_key = ?1 AND s.media_id = ?2",
                )?;
                let rows = stmt.query_map(params![old_key, media_str], |row| row.get(0))?;
                rows.collect::<rusqlite::Result<_>>()?
            };
            let deleted = tx.execute(
                "DELETE FROM subscribe_facts
                  WHERE path_key = ?1
                    AND subscribe_id IN (SELECT id FROM subscribes WHERE media_id = ?2)",
                params![old_key, media_str],
            )?;
            if deleted > 0 {
                for raw_id in affected {
                    let sub_id: SubscribeId = raw_id.parse()?;
                    finish_fact_delete_in_tx(&tx, sub_id, 1, now_ms)?;
                }
            }
            tx.commit()?;
            Ok(deleted)
        })
    }

    fn delete_exact_subscribe_facts(
        &self,
        subscribe_id: SubscribeId,
        expected_policy_revision: i64,
        facts: &[(i64, i64, i32, &str)],
        now_ms: i64,
    ) -> Result<usize, StoreError> {
        self.with_writer(Db::Subscribe, |subscribe| {
            let tx = crate::write_tx(subscribe)?;
            let deleted = delete_exact_subscribe_facts_in_tx(
                &tx,
                subscribe_id,
                expected_policy_revision,
                facts,
            )?;
            finish_fact_delete_in_tx(&tx, subscribe_id, deleted, now_ms)?;
            tx.commit()?;
            Ok(deleted)
        })
    }
}

fn finish_fact_delete_in_tx(
    tx: &rusqlite::Connection,
    subscribe_id: SubscribeId,
    deleted: usize,
    now_ms: i64,
) -> Result<(), StoreError> {
    if deleted > 0 {
        crate::subscribe_coverage_rechecks::refresh_coverage_due_in_tx(tx, subscribe_id, now_ms)?;
        let db = crate::SubscribeConnection { subscribe: tx };
        if let Some(sub) = db.get_subscribe(subscribe_id)?
            && sub.tracking_state == "completed"
            && !sub.wash_cut
        {
            crate::subscribe_coverage_rechecks::enqueue_coverage_recheck_in_tx(
                tx, &sub, None, now_ms,
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "facts_cleanup_tests.rs"]
mod tests;
