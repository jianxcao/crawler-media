use std::collections::{HashMap, HashSet};

use domain::{DownloaderId, SiteId};
use rusqlite::{OptionalExtension, params};
use sha2::{Digest, Sha256};

use super::boost::{RES_COLS, TF_COLS, map_reservation, map_task_fact};
use super::boost_facts::fetch_tf_by_id;
use super::types::*;
use super::validate_non_empty;
use crate::plugins::PluginError;
use crate::{Db, Store, StoreError};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoostProtectionSets {
    pub library_paths: HashSet<String>,
    pub transfer_paths: HashSet<String>,
    pub active_subscribe_hashes: HashSet<String>,
    /// Host-only evidence. A disabled instance may still be seeding ordinary downloads.
    pub ordinary_downloaders: HashSet<DownloaderId>,
    pub unresolved_pending_downloader: bool,
    /// Empty live lists do not settle an ordinary submission still in flight.
    pub unresolved_ordinary_submission: bool,
    // Keep endpoint strings out of debug output and the plugin-facing snapshot.
    ordinary_endpoints: HashMap<DownloaderId, Option<[u8; 32]>>,
}

fn endpoint_key(raw: Option<&str>) -> Option<[u8; 32]> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| Sha256::digest(s.as_bytes()).into())
}

impl BoostProtectionSets {
    fn add_ordinary(&mut self, id: DownloaderId, operation: Option<String>, owner: Option<String>) {
        self.ordinary_downloaders.insert(id);
        let binding = match (
            endpoint_key(operation.as_deref()),
            endpoint_key(owner.as_deref()),
        ) {
            (Some(a), Some(b)) if a != b => None,
            (a, b) => a.or(b),
        };
        self.ordinary_endpoints
            .entry(id)
            .and_modify(|existing| {
                // One unresolved task or conflicting historical endpoint means
                // no single live client can rule out every ordinary sibling.
                if *existing != binding {
                    *existing = None;
                }
            })
            .or_insert(binding);
    }

    pub fn ordinary_endpoint_matches(&self, id: DownloaderId, actual: Option<&str>) -> bool {
        !self.ordinary_downloaders.contains(&id)
            || self
                .ordinary_endpoints
                .get(&id)
                .copied()
                .flatten()
                .is_some_and(|expected| endpoint_key(actual) == Some(expected))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedDownloadTaskSummary {
    pub task_id: String,
    pub task_fact_id: Option<String>,
    pub downloader_id: DownloaderId,
    pub ownership_tag: String,
    pub info_hash: Option<String>,
    pub operation_id: String,
    pub site_id: Option<SiteId>,
    pub plugin_id: Option<String>,
    pub enclosure: String,
    pub verified_bytes: Option<i64>,
    pub boost_state: Option<BoostTaskState>,
    pub retained_bytes: i64,
    pub revision: i64,
    pub created_at: i64,
}

impl Store {
    pub fn reset_expired_boost_cleanup_plan(
        &self,
        task_fact_id: &str,
        now_utc: i64,
    ) -> Result<BoostTaskFactRecord, StoreError> {
        validate_non_empty(task_fact_id, "task_fact_id must not be empty")?;
        self.with_writer(Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let existing = fetch_tf_by_id(&tx, task_fact_id)?.ok_or(PluginError::NotFound)?;
            if existing.state != BoostTaskState::CleanupPlanned
                || existing
                    .cleanup_plan_expires_at
                    .is_none_or(|exp| exp >= now_utc)
            {
                return Err(PluginError::Conflict.into());
            }
            tx.execute(
                "UPDATE boost_task_facts
                 SET state = 'retained_only', cleanup_plan_handle = NULL,
                     cleanup_plan_expires_at = NULL, revision = revision + 1, updated_at = ?2
                 WHERE task_fact_id = ?1 AND revision = ?3",
                params![task_fact_id, now_utc, existing.revision],
            )?;
            let updated = fetch_tf_by_id(&tx, task_fact_id)?.ok_or(PluginError::NotFound)?;
            tx.commit()?;
            Ok(updated)
        })
    }

    pub fn get_boost_snapshot_for_plugin(
        &self,
        plugin_id: &str,
        site_ids: &[SiteId],
        downloader_ids: &[DownloaderId],
    ) -> Result<BoostSnapshotFacts, StoreError> {
        validate_non_empty(plugin_id, "plugin_id must not be empty")?;
        let filter_sites: HashSet<SiteId> = site_ids.iter().copied().collect();
        let filter_dls: HashSet<DownloaderId> = downloader_ids.iter().copied().collect();
        self.with_subscribe_read(|db| {
            let tx = crate::read_tx(db.subscribe)?;
            let mut r_stmt = tx.prepare(&format!(
                "SELECT {RES_COLS} FROM boost_reservations
                 WHERE plugin_id = ?1 AND stage IN ('provisional','final','unknown_held')
                 ORDER BY updated_at DESC, reservation_id ASC"
            ))?;
            let reservations = r_stmt
                .query_map(params![plugin_id], map_reservation)?
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .filter(|r| {
                    (filter_sites.is_empty()
                        || r.site_id.is_some_and(|s| filter_sites.contains(&s)))
                        && (filter_dls.is_empty() || filter_dls.contains(&r.downloader_id))
                })
                .collect::<Vec<_>>();
            drop(r_stmt);

            let mut t_stmt = tx.prepare(&format!(
                "SELECT {TF_COLS} FROM boost_task_facts
                 WHERE plugin_id = ?1 AND state != 'cleaned'
                 ORDER BY updated_at DESC, task_fact_id ASC"
            ))?;
            let tasks = t_stmt
                .query_map(params![plugin_id], map_task_fact)?
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .filter(|t| {
                    (filter_sites.is_empty()
                        || t.site_id.is_some_and(|s| filter_sites.contains(&s)))
                        && (filter_dls.is_empty() || filter_dls.contains(&t.downloader_id))
                })
                .collect::<Vec<_>>();
            drop(t_stmt);
            tx.commit()?;

            let reserved_bytes: i64 = reservations
                .iter()
                .filter(|r| {
                    matches!(
                        r.stage,
                        BoostReservationStage::Final | BoostReservationStage::UnknownHeld
                    )
                })
                .try_fold(0i64, |acc, r| acc.checked_add(r.reserved_bytes))
                .ok_or(PluginError::QuotaExceeded)?;
            let used_bytes: i64 = tasks
                .iter()
                .try_fold(0i64, |acc, t| acc.checked_add(t.occupied_bytes))
                .ok_or(PluginError::QuotaExceeded)?;
            let retained_file_bytes: i64 = tasks
                .iter()
                .try_fold(0i64, |acc, t| acc.checked_add(t.retained_bytes))
                .ok_or(PluginError::QuotaExceeded)?;

            Ok(BoostSnapshotFacts {
                used_bytes,
                reserved_bytes,
                retained_file_bytes,
                reservations,
                tasks,
            })
        })
    }

    pub fn get_boost_task_fact_by_hash(
        &self,
        plugin_id: &str,
        downloader_id: DownloaderId,
        info_hash: &str,
    ) -> Result<Option<BoostTaskFactRecord>, StoreError> {
        validate_non_empty(plugin_id, "plugin_id must not be empty")?;
        let normalized = info_hash.trim().to_ascii_lowercase();
        if normalized.is_empty() {
            return Ok(None);
        }
        self.with_subscribe_read(|db| {
            let tx = crate::read_tx(db.subscribe)?;
            let mut stmt = tx.prepare(&format!(
                "SELECT {TF_COLS} FROM boost_task_facts
                 WHERE plugin_id = ?1 AND downloader_id = ?2
                   AND LOWER(info_hash) = ?3 AND state != 'cleaned'
                 ORDER BY updated_at DESC, task_fact_id ASC LIMIT 1"
            ))?;
            let row = stmt
                .query_row(
                    params![plugin_id, downloader_id.to_string(), normalized],
                    map_task_fact,
                )
                .optional()?;
            drop(stmt);
            tx.commit()?;
            Ok(row)
        })
    }

    pub fn find_boost_task_fact_by_handle(
        &self,
        plugin_id: &str,
        handle: &str,
    ) -> Result<Option<BoostTaskFactRecord>, StoreError> {
        validate_non_empty(plugin_id, "plugin_id must not be empty")?;
        let trimmed = handle.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let lower = trimmed.to_ascii_lowercase();
        self.with_subscribe_read(|db| {
            let tx = crate::read_tx(db.subscribe)?;
            let mut stmt = tx.prepare(&format!(
                "SELECT {TF_COLS} FROM boost_task_facts
                 WHERE plugin_id = ?1 AND state != 'cleaned'
                   AND (task_fact_id = ?2 OR ownership_tag = ?2 OR LOWER(info_hash) = ?3)
                 ORDER BY
                   CASE
                     WHEN task_fact_id = ?2 THEN 0
                     WHEN ownership_tag = ?2 THEN 1
                     ELSE 2
                   END ASC,
                   updated_at DESC,
                   task_fact_id ASC
                 LIMIT 1"
            ))?;
            let row = stmt
                .query_row(params![plugin_id, trimmed, lower], map_task_fact)
                .optional()?;
            drop(stmt);
            tx.commit()?;
            Ok(row)
        })
    }

    pub fn list_active_boost_task_facts(&self) -> Result<Vec<BoostTaskFactRecord>, StoreError> {
        self.with_subscribe_read(|db| {
            let tx = crate::read_tx(db.subscribe)?;
            let mut stmt = tx.prepare(&format!(
                "SELECT {TF_COLS} FROM boost_task_facts
                 WHERE state != 'cleaned'
                 ORDER BY updated_at DESC, task_fact_id ASC"
            ))?;
            let rows = stmt
                .query_map([], map_task_fact)?
                .collect::<Result<Vec<_>, _>>()?;
            drop(stmt);
            tx.commit()?;
            Ok(rows)
        })
    }

    /// Return all `boost_task_facts` rows for `(downloader_id, info_hash)` that may
    /// need staging or settlement during torrent removal (`downloading`, `seeding`,
    /// `paused`, or `retained_only` awaiting delayed host-file removal).
    ///
    /// Normalizes `info_hash` with `trim().to_ascii_lowercase()` to match
    /// `upsert_task_fact_in_tx` and seek `boost_task_facts_dl_hash_settle_idx` directly.
    pub fn list_settleable_boost_task_facts_for_hash(
        &self,
        downloader_id: DownloaderId,
        info_hash: &str,
    ) -> Result<Vec<BoostTaskFactRecord>, StoreError> {
        let norm_hash = info_hash.trim().to_ascii_lowercase();
        if norm_hash.is_empty() {
            return Ok(Vec::new());
        }
        let dl_str = downloader_id.to_string();
        self.with_subscribe_read(|db| {
            let tx = crate::read_tx(db.subscribe)?;
            let mut stmt = tx.prepare(&format!(
                "SELECT {TF_COLS} FROM boost_task_facts
                 WHERE downloader_id = ?1
                   AND info_hash = ?2
                   AND state IN ('downloading','seeding','paused','retained_only')
                 ORDER BY task_fact_id ASC"
            ))?;
            let rows = stmt
                .query_map(params![dl_str, norm_hash], map_task_fact)?
                .collect::<Result<Vec<_>, _>>()?;
            drop(stmt);
            tx.commit()?;
            Ok(rows)
        })
    }

    /// Return all `boost_task_facts` rows for `id` whose persisted `delete_intent`
    /// is still unsettled (`pending` on an active row or `awaiting_file_removal` on
    /// a `retained_only` row).
    ///
    /// Releases the Subscribe reader before returning so callers can perform remote
    /// verification and host filesystem checks off-lock.
    pub fn list_unsettled_boost_deletes(
        &self,
        id: DownloaderId,
    ) -> Result<Vec<BoostTaskFactRecord>, StoreError> {
        self.scan_unsettled_boost_deletes(id, None)
    }

    /// Read only durable delete intents for the exact task hash while still
    /// using the partial (downloader_id, info_hash) settlement index.
    pub fn list_unsettled_boost_deletes_for_hash(
        &self,
        id: DownloaderId,
        info_hash: &str,
    ) -> Result<Vec<BoostTaskFactRecord>, StoreError> {
        let hash = info_hash.trim().to_ascii_lowercase();
        if hash.is_empty() {
            return Ok(Vec::new());
        }
        self.scan_unsettled_boost_deletes(id, Some(&hash))
    }

    fn scan_unsettled_boost_deletes(
        &self,
        id: DownloaderId,
        hash: Option<&str>,
    ) -> Result<Vec<BoostTaskFactRecord>, StoreError> {
        let dl_str = id.to_string();
        let hash_clause = if hash.is_some() {
            "AND info_hash = ?2"
        } else {
            ""
        };
        self.with_subscribe_read(|db| {
            let tx = crate::read_tx(db.subscribe)?;
            let mut stmt = tx.prepare(&format!(
                "SELECT {TF_COLS} FROM boost_task_facts
                 WHERE downloader_id = ?1 {hash_clause}
                   AND state IN ('downloading','seeding','paused','retained_only')
                   AND cleanup_plan_json IS NOT NULL
                   AND (
                       (state IN ('downloading','seeding','paused')
                        AND json_extract(cleanup_plan_json, '$.delete_intent.status') = 'pending')
                       OR (state = 'retained_only'
                           AND json_extract(cleanup_plan_json, '$.delete_intent.status') = 'awaiting_file_removal')
                   )
                 ORDER BY task_fact_id ASC"
            ))?;
            let args = rusqlite::params_from_iter(std::iter::once(dl_str.as_str()).chain(hash));
            let rows = stmt
                .query_map(args, map_task_fact)?
                .collect::<Result<Vec<_>, _>>()?;
            drop(stmt);
            tx.commit()?;
            Ok(rows)
        })
    }

    pub fn load_boost_protection_sets(&self) -> Result<BoostProtectionSets, StoreError> {
        self.with_read_snapshot(
            &[Db::Library, Db::Subscribe],
            std::time::Duration::from_secs(2),
            || {
                let mut sets = BoostProtectionSets::default();
                self.with_library_read(|db| {
                    let tx = crate::read_tx(db.library)?;
                    collect_library_protection_paths(&tx, &mut sets)?;
                    tx.commit()?;
                    Ok(())
                })?;

                self.with_subscribe_read(|db| {
                    let tx = crate::read_tx(db.subscribe)?;
                    collect_download_protections(&tx, &mut sets)?;
                    tx.commit()?;
                    Ok(())
                })?;

                Ok(sets)
            },
        )?
    }

    pub fn list_owned_download_tasks(&self) -> Result<Vec<OwnedDownloadTaskSummary>, StoreError> {
        self.with_subscribe_read(|db| {
            let tx = crate::read_tx(db.subscribe)?;
            let mut stmt = tx.prepare(
                "SELECT o.downloader_id, o.ownership_tag, o.info_hash, o.operation_id,
                        o.site_id, o.plugin_id, o.enclosure, o.verified_bytes, o.created_at,
                        f.task_fact_id, f.state, COALESCE(f.retained_bytes, 0),
                        COALESCE(f.revision, o.revision)
                 FROM download_ownership o
                 LEFT JOIN boost_task_facts f
                   ON f.downloader_id = o.downloader_id AND f.ownership_tag = o.ownership_tag
                 WHERE o.ownership_state = 'owned' AND o.subscribe_id IS NULL
                   AND (f.state IS NULL OR f.state != 'cleaned')
                 ORDER BY o.created_at DESC, o.ownership_tag ASC",
            )?;
            let mut out = Vec::new();
            for row in stmt.query_map([], |r| {
                let dl_raw: String = r.get(0)?;
                let dl_id = dl_raw
                    .parse::<DownloaderId>()
                    .map_err(|_| rusqlite::Error::InvalidQuery)?;
                let site_raw: Option<String> = r.get(4)?;
                let site_id = site_raw
                    .map(|s| s.parse::<SiteId>())
                    .transpose()
                    .map_err(|_| rusqlite::Error::InvalidQuery)?;
                let state_raw: Option<String> = r.get(10)?;
                let boost_state = state_raw
                    .map(|s| s.parse::<BoostTaskState>())
                    .transpose()
                    .map_err(|_| rusqlite::Error::InvalidQuery)?;
                let tf_id: Option<String> = r.get(9)?;
                let op_id: String = r.get(3)?;
                Ok(OwnedDownloadTaskSummary {
                    task_id: tf_id.clone().unwrap_or_else(|| op_id.clone()),
                    task_fact_id: tf_id,
                    downloader_id: dl_id,
                    ownership_tag: r.get(1)?,
                    info_hash: r.get(2)?,
                    operation_id: op_id,
                    site_id,
                    plugin_id: r.get(5)?,
                    enclosure: r.get(6)?,
                    verified_bytes: r.get(7)?,
                    boost_state,
                    retained_bytes: r.get(11)?,
                    revision: r.get(12)?,
                    created_at: r.get(8)?,
                })
            })? {
                out.push(row?);
            }
            drop(stmt);
            tx.commit()?;
            Ok(out)
        })
    }

    pub fn list_active_boost_enclosures(
        &self,
        quota_key: &str,
        downloader_id: DownloaderId,
    ) -> Result<HashSet<String>, StoreError> {
        validate_non_empty(quota_key, "quota_key must not be empty")?;
        self.with_subscribe_read(|db| {
            let tx = crate::read_tx(db.subscribe)?;
            let mut stmt = tx.prepare(
                "SELECT o.enclosure
                 FROM boost_task_facts f
                 JOIN download_ownership o
                   ON o.downloader_id = f.downloader_id AND o.ownership_tag = f.ownership_tag
                 WHERE f.quota_key = ?1 AND f.downloader_id = ?2 AND f.state != 'cleaned'
                 UNION
                 SELECT d.enclosure
                 FROM boost_reservations r
                 JOIN download_operations d ON d.operation_id = r.operation_id
                 WHERE r.quota_key = ?1 AND r.downloader_id = ?2
                   AND r.stage IN ('provisional','final','unknown_held')",
            )?;
            let rows = stmt
                .query_map(params![quota_key, downloader_id.to_string()], |r| {
                    r.get::<_, String>(0)
                })?
                .collect::<Result<HashSet<String>, _>>()?;
            drop(stmt);
            tx.commit()?;
            Ok(rows)
        })
    }
}

fn collect_download_protections(
    tx: &rusqlite::Connection,
    sets: &mut BoostProtectionSets,
) -> Result<(), StoreError> {
    // Boost facts (including retained ones) have their own manifest and
    // lifecycle. Counting their ownership rows here would block self-cleanup.
    // A command can reach the remote client before ownership is persisted.
    // The last branch matches submitted_without_ownership_for_hash: an
    // active piggybacked delivery is distinct from a Deleted tombstone.
    // A verified Boost reuse may keep the earlier owner's tag. Its own
    // committed reservation and exact operation-bound fact are sufficient;
    // another delivery with the same hash cannot borrow the fact.
    let mut ordinary = tx.prepare(
        "SELECT o.downloader_id, d.endpoint_fingerprint, o.endpoint_fingerprint,
                d.state IN ('submitting','unknown')
         FROM download_ownership o
         JOIN download_operations d ON d.operation_id = o.operation_id
         LEFT JOIN boost_task_facts f ON f.downloader_id = o.downloader_id
              AND f.ownership_tag = o.ownership_tag
         WHERE d.downloader_retired_at IS NULL AND f.task_fact_id IS NULL
           AND (o.ownership_state = 'owned'
                OR (o.ownership_state = 'unproven' AND d.state = 'submitted'))
         UNION
         SELECT d.downloader_id, d.endpoint_fingerprint, o.endpoint_fingerprint, 1
         FROM download_operations d
         LEFT JOIN download_ownership o ON o.downloader_id = d.downloader_id
             AND o.ownership_tag = d.ownership_tag AND o.operation_id = d.operation_id
         LEFT JOIN boost_task_facts f ON f.downloader_id = d.downloader_id
             AND f.ownership_tag = d.ownership_tag AND f.info_hash = d.info_hash
         WHERE d.state IN ('submitting','unknown') AND d.downloader_retired_at IS NULL
           AND f.task_fact_id IS NULL
           AND (o.ownership_state IS NULL OR o.ownership_state = 'unproven')
         UNION
         SELECT d.downloader_id, d.endpoint_fingerprint, NULL, 0
         FROM download_operations d INDEXED BY download_operations_submitted_hash_idx
         WHERE d.state = 'submitted' AND d.downloader_retired_at IS NULL
           AND d.info_hash IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM download_ownership o
                           WHERE o.downloader_id = d.downloader_id
                             AND o.ownership_tag = d.ownership_tag)
           AND NOT EXISTS (
               SELECT 1 FROM boost_reservations r
               JOIN boost_task_facts f ON f.task_fact_id = 'tf-' || r.operation_id
                   AND f.downloader_id = r.downloader_id AND f.info_hash = r.info_hash
                   AND f.quota_key = r.quota_key AND f.plugin_id = r.plugin_id
               JOIN download_ownership prior ON prior.downloader_id = f.downloader_id
                   AND prior.ownership_tag = f.ownership_tag AND prior.info_hash = f.info_hash
                   AND prior.ownership_state IN ('owned','deleted')
               WHERE r.operation_id = d.operation_id AND r.stage = 'committed'
                 AND r.downloader_id = d.downloader_id AND r.info_hash = d.info_hash
           )",
    )?;
    let mut rows = ordinary.query([])?;
    while let Some(row) = rows.next()? {
        sets.unresolved_ordinary_submission |= row.get::<_, bool>(3)?;
        sets.add_ordinary(
            crate::maps::parse_id(row.get(0)?, 0)?,
            row.get(1)?,
            row.get(2)?,
        );
    }

    // A Subscribe delivery can be present without an ownership record or a
    // published hash. Use the exact frozen delivery, never today's default.
    let mut pending = tx.prepare(
        "SELECT p.info_hash, d.downloader_id, p.state IN ('active','stalled'),
                d.endpoint_fingerprint, o.endpoint_fingerprint
         FROM pending_downloads p
         LEFT JOIN download_operations d ON d.operation_id = p.operation_id
             AND d.subscribe_id = p.subscribe_id AND d.enclosure = p.enclosure
         LEFT JOIN download_ownership o ON o.downloader_id = d.downloader_id
             AND o.ownership_tag = d.ownership_tag AND o.operation_id = d.operation_id
         WHERE d.downloader_retired_at IS NULL AND o.ownership_state IS NOT 'deleted'
           AND p.state <> 'orphan' AND d.outcome_code IS NOT 'downloader_deleted'",
    )?;
    let mut rows = pending.query([])?;
    while let Some(row) = rows.next()? {
        if let Some(hash) =
            super::normalize_opt_hash_loose(row.get::<_, Option<String>>(0)?.as_deref())
        {
            sets.active_subscribe_hashes.insert(hash);
        }
        if row.get::<_, bool>(2)? {
            match super::parse_opt_id(row.get(1)?)? {
                Some(dl) => sets.add_ordinary(dl, row.get(3)?, row.get(4)?),
                None => sets.unresolved_pending_downloader = true,
            }
        }
    }
    Ok(())
}

fn insert_path_with_normalized(set: &mut HashSet<String>, raw: &str) {
    if !raw.trim().is_empty() {
        set.insert(raw.to_string());
        set.insert(crate::path_key::normalize_path_key(raw));
    }
}

fn collect_library_protection_paths(
    tx: &rusqlite::Connection,
    sets: &mut BoostProtectionSets,
) -> Result<(), StoreError> {
    let mut stmt = tx.prepare(
        "SELECT path_key, display_path, source_path, publication_state FROM library_files",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, String>(3)?,
        ))
    })?;
    for row in rows {
        let (path_key, display_path, source_path, pub_state) = row?;
        insert_path_with_normalized(&mut sets.library_paths, &path_key);
        insert_path_with_normalized(&mut sets.library_paths, &display_path);
        if let Some(src) = source_path.as_deref().filter(|s| !s.trim().is_empty()) {
            let canon_src = crate::path_key::canonical_recorded_key(tx, src);
            if pub_state == "pending" {
                insert_path_with_normalized(&mut sets.transfer_paths, src);
                sets.transfer_paths.insert(canon_src.clone());
            }
            insert_path_with_normalized(&mut sets.library_paths, src);
            sets.library_paths.insert(canon_src);
        }
    }
    drop(stmt);

    let mut r_stmt = tx.prepare(
        "SELECT from_path, from_path_key, to_path, to_path_key FROM pending_file_renames
         WHERE phase IN ('planned','disk_applied','library_published')",
    )?;
    for row in r_stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
        ))
    })? {
        let (from_path, from_path_key, to_path, to_path_key) = row?;
        for p in [&from_path, &from_path_key, &to_path, &to_path_key] {
            insert_path_with_normalized(&mut sets.transfer_paths, p);
            insert_path_with_normalized(&mut sets.library_paths, p);
        }
    }
    Ok(())
}
