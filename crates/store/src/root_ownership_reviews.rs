//! Durable paged rechecks of saved Subscribe paths after Library root ownership changes.

use std::collections::HashMap;

use domain::{MediaKind, Subscribe, SubscribeId};
use rusqlite::{Connection, params};

use crate::maps::map_subscribe;
use crate::{Db, Store, StoreError, SubscribeUnit};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootOwnershipReview {
    pub kind: MediaKind,
    pub root_key: String,
    pub root_path: String,
    pub generation: String,
    pub after_id: Option<SubscribeId>,
    pub scan_finished: bool,
}

/// Record a root ownership change inside the Library transaction that mutates roots.
pub(crate) fn record_in_tx(
    tx: &Connection,
    kind: MediaKind,
    root_key: &str,
    root_path: &str,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO pending_root_ownership_reviews
             (kind, root_key, root_path, generation, after_id, scan_finished)
         VALUES (?1, ?2, ?3, ?4, NULL, 0)
         ON CONFLICT(kind, root_key) DO UPDATE SET
             root_path = excluded.root_path,
             generation = excluded.generation,
             after_id = NULL,
             scan_finished = 0",
        params![
            kind.as_str(),
            root_key,
            root_path,
            uuid::Uuid::new_v4().to_string(),
        ],
    )?;
    tx.execute(
        "DELETE FROM root_ownership_review_retries WHERE kind = ?1 AND root_key = ?2",
        params![kind.as_str(), root_key],
    )?;
    Ok(())
}

impl Store {
    pub fn pending_root_ownership_reviews(&self) -> Result<Vec<RootOwnershipReview>, StoreError> {
        self.with_read(Db::Library, |conn| {
            let mut stmt = conn.prepare(
                "SELECT kind, root_key, root_path, generation, after_id, scan_finished
                   FROM pending_root_ownership_reviews
                  ORDER BY kind ASC, root_key ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            })?;
            rows.map(|row| {
                let (kind, root_key, root_path, generation, after_id, scan_finished) = row?;
                Ok(RootOwnershipReview {
                    kind: kind.parse().map_err(StoreError::Invalid)?,
                    root_key,
                    root_path,
                    generation,
                    after_id: after_id.map(|id| id.parse()).transpose()?,
                    scan_finished: scan_finished != 0,
                })
            })
            .collect()
        })
    }

    pub fn root_ownership_review_is_current(
        &self,
        kind: MediaKind,
        root_key: &str,
        generation: &str,
    ) -> Result<bool, StoreError> {
        self.with_read(Db::Library, |conn| {
            Ok(conn.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM pending_root_ownership_reviews
                     WHERE kind = ?1 AND root_key = ?2 AND generation = ?3
                )",
                params![kind.as_str(), root_key, generation],
                |row| row.get(0),
            )?)
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn advance_root_ownership_review(
        &self,
        kind: MediaKind,
        root_key: &str,
        generation: &str,
        expected_after_id: Option<SubscribeId>,
        next_after_id: Option<SubscribeId>,
        scan_finished: bool,
        failed_ids: &[SubscribeId],
        retry_at_ms: i64,
    ) -> Result<bool, StoreError> {
        self.with_writer(Db::Library, |conn| {
            let tx = crate::write_tx(conn)?;
            let changed = tx.execute(
                "UPDATE pending_root_ownership_reviews
                    SET after_id = ?5,
                        scan_finished = ?6
                  WHERE kind = ?1
                    AND root_key = ?2
                    AND generation = ?3
                    AND after_id IS ?4
                    AND scan_finished = 0",
                params![
                    kind.as_str(),
                    root_key,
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
                    "INSERT INTO root_ownership_review_retries
                         (kind, root_key, generation, subscribe_id, retry_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(kind, root_key, generation, subscribe_id) DO UPDATE SET
                         retry_at_ms = MAX(retry_at_ms, excluded.retry_at_ms)",
                    params![
                        kind.as_str(),
                        root_key,
                        generation,
                        id.to_string(),
                        retry_at_ms,
                    ],
                )?;
            }
            tx.commit()?;
            Ok(true)
        })
    }

    pub fn due_root_ownership_retries(
        &self,
        kind: MediaKind,
        root_key: &str,
        generation: &str,
        now_ms: i64,
        limit: usize,
    ) -> Result<Vec<SubscribeId>, StoreError> {
        self.with_read(Db::Library, |conn| {
            let mut stmt = conn.prepare(
                "SELECT subscribe_id
                   FROM root_ownership_review_retries
                  WHERE kind = ?1 AND root_key = ?2 AND generation = ?3 AND retry_at_ms <= ?4
                  ORDER BY retry_at_ms ASC, subscribe_id ASC
                  LIMIT ?5",
            )?;
            let rows = stmt.query_map(
                params![
                    kind.as_str(),
                    root_key,
                    generation,
                    now_ms,
                    limit.min(64) as i64,
                ],
                |row| row.get::<_, String>(0),
            )?;
            rows.map(|row| Ok(row?.parse()?)).collect()
        })
    }

    pub fn reschedule_root_ownership_retry(
        &self,
        kind: MediaKind,
        root_key: &str,
        generation: &str,
        subscribe_id: SubscribeId,
        retry_at_ms: i64,
    ) -> Result<bool, StoreError> {
        self.with_writer(Db::Library, |conn| {
            let changed = conn.execute(
                "UPDATE root_ownership_review_retries
                    SET retry_at_ms = MAX(retry_at_ms, ?5)
                  WHERE kind = ?1 AND root_key = ?2 AND generation = ?3 AND subscribe_id = ?4
                    AND EXISTS (
                        SELECT 1 FROM pending_root_ownership_reviews
                         WHERE kind = ?1 AND root_key = ?2 AND generation = ?3
                    )",
                params![
                    kind.as_str(),
                    root_key,
                    generation,
                    subscribe_id.to_string(),
                    retry_at_ms,
                ],
            )?;
            Ok(changed == 1)
        })
    }

    pub fn clear_root_ownership_retry(
        &self,
        kind: MediaKind,
        root_key: &str,
        generation: &str,
        subscribe_id: SubscribeId,
    ) -> Result<bool, StoreError> {
        self.with_writer(Db::Library, |conn| {
            let changed = conn.execute(
                "DELETE FROM root_ownership_review_retries
                  WHERE kind = ?1 AND root_key = ?2 AND generation = ?3 AND subscribe_id = ?4
                    AND EXISTS (
                        SELECT 1 FROM pending_root_ownership_reviews
                         WHERE kind = ?1 AND root_key = ?2 AND generation = ?3
                    )",
                params![
                    kind.as_str(),
                    root_key,
                    generation,
                    subscribe_id.to_string()
                ],
            )?;
            Ok(changed == 1)
        })
    }

    pub fn complete_root_ownership_review(
        &self,
        kind: MediaKind,
        root_key: &str,
        generation: &str,
    ) -> Result<bool, StoreError> {
        self.with_writer(Db::Library, |conn| {
            let changed = conn.execute(
                "DELETE FROM pending_root_ownership_reviews
                  WHERE kind = ?1 AND root_key = ?2 AND generation = ?3 AND scan_finished = 1
                    AND NOT EXISTS (
                        SELECT 1 FROM root_ownership_review_retries
                         WHERE kind = ?1 AND root_key = ?2 AND generation = ?3
                    )",
                params![kind.as_str(), root_key, generation],
            )?;
            Ok(changed == 1)
        })
    }

    /// Read one keyset page of completed, non-wash subscriptions (including
    /// explicitly bound ones) together with their saved path facts.
    pub fn completed_subscribes_with_saved_paths_page(
        &self,
        after: Option<SubscribeId>,
        limit: usize,
    ) -> Result<Vec<(Subscribe, Vec<(SubscribeUnit, String)>)>, StoreError> {
        self.with_read(Db::Subscribe, |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, user_id, media_id, coverage_kind, season, episode_from, episode_to,
                        fetch_mode, filter_id, wash_cut, wash_cut_filter_id, full_season_pack,
                        downloader_id, tracking_state, follow_future, search_interval_secs,
                        keep_old_versions, library_id
                   FROM subscribes
                  WHERE tracking_state = 'completed' AND wash_cut = 0
                    AND (?1 IS NULL OR id > ?1)
                  ORDER BY id ASC
                  LIMIT ?2",
            )?;
            let subs: Vec<Subscribe> = stmt
                .query_map(
                    params![after.map(|id| id.to_string()), limit.min(64) as i64],
                    map_subscribe,
                )?
                .collect::<rusqlite::Result<_>>()?;
            if subs.is_empty() {
                return Ok(Vec::new());
            }
            let mut paths_by_sub: HashMap<String, Vec<(SubscribeUnit, String)>> = HashMap::new();
            let mut fact_stmt = conn.prepare_cached(
                "SELECT season, episode, path
                   FROM subscribe_facts
                  WHERE subscribe_id = ?1 AND path IS NOT NULL",
            )?;
            for sub in &subs {
                let id_str = sub.id.to_string();
                let rows = fact_stmt.query_map([&id_str], |row| {
                    let season: i64 = row.get(0)?;
                    let episode: i64 = row.get(1)?;
                    let path: String = row.get(2)?;
                    Ok((
                        (u32::try_from(season).ok(), u32::try_from(episode).ok()),
                        path,
                    ))
                })?;
                let mut paths = Vec::new();
                for row in rows {
                    paths.push(row?);
                }
                paths_by_sub.insert(id_str, paths);
            }
            Ok(subs
                .into_iter()
                .map(|sub| {
                    let paths = paths_by_sub.remove(&sub.id.to_string()).unwrap_or_default();
                    (sub, paths)
                })
                .collect())
        })
    }

    pub fn load_subscribe_saved_paths(
        &self,
        subscribe_id: SubscribeId,
    ) -> Result<Vec<(SubscribeUnit, String)>, StoreError> {
        self.with_read(Db::Subscribe, |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT season, episode, path
                   FROM subscribe_facts
                  WHERE subscribe_id = ?1 AND path IS NOT NULL",
            )?;
            let rows = stmt.query_map([subscribe_id.to_string()], |row| {
                let season: i64 = row.get(0)?;
                let episode: i64 = row.get(1)?;
                let path: String = row.get(2)?;
                Ok((
                    (u32::try_from(season).ok(), u32::try_from(episode).ok()),
                    path,
                ))
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }
}
