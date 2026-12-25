//! SQL on one explicitly borrowed database connection.
use super::*;

pub(crate) fn mark_pending_orphaned_in_tx(
    tx: &rusqlite::Connection,
    downloader_id: DownloaderId,
) -> Result<usize, StoreError> {
    Ok(tx.execute(
        "UPDATE pending_downloads SET state = 'orphan'
         WHERE state = 'active' AND json_extract(torrent_json, '$.downloader_id') = ?1",
        params![downloader_id.to_string()],
    )?)
}

impl crate::SubscribeConnection<'_> {
    pub fn list_subscribes_for_user(&self, user_id: UserId) -> Result<Vec<Subscribe>, StoreError> {
        let mut stmt = self.subscribe.prepare(
            "SELECT id, user_id, media_id, coverage_kind, season, episode_from, episode_to,
                    fetch_mode, filter_id, wash_cut, wash_cut_filter_id, full_season_pack, downloader_id,
                    tracking_state, follow_future, search_interval_secs, keep_old_versions, library_id
             FROM subscribes WHERE user_id = ?1",
        )?;
        let rows = stmt.query_map(params![user_id.to_string()], map_subscribe)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn list_subscribes_for_media(
        &self,
        media_id: MediaId,
    ) -> Result<Vec<Subscribe>, StoreError> {
        let mut stmt = self.subscribe.prepare(
            "SELECT id, user_id, media_id, coverage_kind, season, episode_from, episode_to,
                    fetch_mode, filter_id, wash_cut, wash_cut_filter_id, full_season_pack, downloader_id,
                    tracking_state, follow_future, search_interval_secs, keep_old_versions, library_id
             FROM subscribes WHERE media_id = ?1",
        )?;
        let rows = stmt.query_map(params![media_id.to_string()], map_subscribe)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn list_all_subscribes(&self) -> Result<Vec<Subscribe>, StoreError> {
        let mut stmt = self.subscribe.prepare(
            "SELECT id, user_id, media_id, coverage_kind, season, episode_from, episode_to,
                    fetch_mode, filter_id, wash_cut, wash_cut_filter_id, full_season_pack, downloader_id,
                    tracking_state, follow_future, search_interval_secs, keep_old_versions, library_id
             FROM subscribes",
        )?;
        let rows = stmt.query_map([], map_subscribe)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub(crate) fn list_completed_default_page(
        &self,
        after: Option<SubscribeId>,
        limit: usize,
    ) -> Result<Vec<Subscribe>, StoreError> {
        let mut stmt = self.subscribe.prepare(
            "SELECT id, user_id, media_id, coverage_kind, season, episode_from, episode_to,
                    fetch_mode, filter_id, wash_cut, wash_cut_filter_id, full_season_pack, downloader_id,
                    tracking_state, follow_future, search_interval_secs, keep_old_versions, library_id
             FROM subscribes
             WHERE tracking_state = 'completed' AND library_id IS NULL
               AND (?1 IS NULL OR id > ?1)
             ORDER BY id ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(
            params![after.map(|id| id.to_string()), limit.min(64) as i64],
            map_subscribe,
        )?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub(super) fn upsert_pending_row(
        &self,
        subscribe_id: SubscribeId,
        score: i32,
        pending: &PendingDownload,
        refresh_submitted_at: bool,
        revive_rejected: bool,
    ) -> Result<(), StoreError> {
        let value_str = pending_torrent_json(pending);
        let submitted_at = pending.submitted_at.unwrap_or_else(super::super::unix_now);
        // H2: automatic rounds never revive a `rejected` row; only an explicit
        // user submission does.
        let next_state = if revive_rejected {
            "'active'"
        } else {
            "CASE WHEN pending_downloads.state IN ('rejected', 'stalled') THEN pending_downloads.state ELSE 'active' END"
        };
        let submitted = if refresh_submitted_at {
            "submitted_at = CASE WHEN excluded.submitted_at = 0 AND pending_downloads.state = 'active' AND pending_downloads.submitted_at > 0 THEN pending_downloads.submitted_at ELSE excluded.submitted_at END,"
        } else {
            ""
        };
        let sql = format!(
            "INSERT INTO pending_downloads (subscribe_id, enclosure, title, score, torrent_json, submitted_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(subscribe_id, enclosure) DO UPDATE SET
               title = excluded.title,
               score = excluded.score,
               torrent_json = excluded.torrent_json,
               {submitted}
               state = {next_state}"
        );
        let sql = sql.as_str();
        self.subscribe.execute(
            sql,
            params![
                subscribe_id.to_string(),
                pending.torrent.enclosure,
                pending.torrent.title,
                score,
                value_str,
                submitted_at
            ],
        )?;
        Ok(())
    }

    pub fn merge_pending(
        &self,
        subscribe_id: SubscribeId,
        torrents: &[(i32, PendingDownload)],
    ) -> Result<(), StoreError> {
        for (score, pending) in torrents {
            self.upsert_pending_row(subscribe_id, *score, pending, false, false)?;
        }
        Ok(())
    }

    pub fn record_pending_submission(
        &self,
        subscribe_id: SubscribeId,
        score: i32,
        pending: &PendingDownload,
    ) -> Result<(), StoreError> {
        // Single explicit submission (manual delivery): may revive `rejected`.
        self.upsert_pending_row(subscribe_id, score, pending, true, true)
    }

    pub fn record_pending_submissions(
        &self,
        subscribe_id: SubscribeId,
        torrents: &[(i32, PendingDownload)],
    ) -> Result<(), StoreError> {
        for (score, pending) in torrents {
            self.upsert_pending_row(subscribe_id, *score, pending, true, false)?;
        }
        Ok(())
    }

    pub fn record_manual_pending_submissions(
        &self,
        subscribe_id: SubscribeId,
        torrents: &[(i32, PendingDownload)],
    ) -> Result<(), StoreError> {
        for (score, pending) in torrents {
            self.upsert_pending_row(subscribe_id, *score, pending, true, true)?;
        }
        Ok(())
    }

    pub fn insert_unconfirmed_pending_if_absent(
        &self,
        subscribe_id: SubscribeId,
        score: i32,
        pending: &PendingDownload,
    ) -> Result<(), StoreError> {
        let value_str = pending_torrent_json(pending);
        self.subscribe.execute(
            "INSERT OR IGNORE INTO pending_downloads
                (subscribe_id, enclosure, title, score, torrent_json, submitted_at, state)
             VALUES (?1, ?2, ?3, ?4, ?5, 0, 'active')",
            params![
                subscribe_id.to_string(),
                pending.torrent.enclosure,
                pending.torrent.title,
                score,
                value_str,
            ],
        )?;
        Ok(())
    }

    pub fn confirm_pending_submission(
        &self,
        subscribe_id: SubscribeId,
        enclosure: &str,
        submitted_at: i64,
        downloader_id: Option<DownloaderId>,
        info_hash: Option<&str>,
    ) -> Result<(), StoreError> {
        if submitted_at <= 0 {
            return Err(StoreError::Invalid(
                "submission timestamp must be positive".into(),
            ));
        }
        let changed = self.subscribe.execute(
            "UPDATE pending_downloads
             SET submitted_at = ?3,
                 torrent_json = CASE
                     WHEN ?4 IS NOT NULL THEN json_set(torrent_json, '$.downloader_id', ?4)
                     ELSE torrent_json
                 END,
                 info_hash = COALESCE(?5, info_hash)
             WHERE subscribe_id = ?1 AND enclosure = ?2 AND state = 'active' AND submitted_at = 0",
            params![
                subscribe_id.to_string(),
                enclosure,
                submitted_at,
                downloader_id.map(|id| id.to_string()),
                info_hash.map(str::trim).filter(|s| !s.is_empty()),
            ],
        )?;
        if changed != 1 {
            return Err(StoreError::Protected(
                "pending submission intent changed".into(),
            ));
        }
        Ok(())
    }

    pub fn set_pending_downloader(
        &self,
        subscribe_id: SubscribeId,
        enclosure: &str,
        downloader_id: DownloaderId,
    ) -> Result<(), StoreError> {
        self.subscribe.execute(
            "UPDATE pending_downloads
             SET torrent_json = json_set(torrent_json, '$.downloader_id', ?3)
             WHERE subscribe_id = ?1 AND enclosure = ?2 AND state = 'active'",
            params![
                subscribe_id.to_string(),
                enclosure,
                downloader_id.to_string()
            ],
        )?;
        Ok(())
    }

    pub fn bind_unconfirmed_pending_operation(
        &self,
        subscribe_id: SubscribeId,
        enclosure: &str,
        operation_id: &str,
    ) -> Result<(), StoreError> {
        self.subscribe.execute(
            "UPDATE pending_downloads
             SET operation_id = ?3
             WHERE subscribe_id = ?1 AND enclosure = ?2
               AND state = 'active' AND submitted_at = 0
               AND (operation_id IS NULL OR operation_id = ?3)",
            params![subscribe_id.to_string(), enclosure, operation_id],
        )?;
        Ok(())
    }

    pub fn confirm_pending_submission_for_operation(
        &self,
        subscribe_id: SubscribeId,
        enclosure: &str,
        submitted_at: i64,
        downloader_id: Option<DownloaderId>,
        info_hash: Option<&str>,
        operation_id: Option<&str>,
    ) -> Result<(), StoreError> {
        if submitted_at <= 0 {
            return Err(StoreError::Invalid(
                "submission timestamp must be positive".into(),
            ));
        }
        let changed = self.subscribe.execute(
            "UPDATE pending_downloads
             SET submitted_at = CASE WHEN submitted_at > 0 THEN submitted_at ELSE ?3 END,
                 torrent_json = CASE
                     WHEN ?4 IS NOT NULL THEN json_set(torrent_json, '$.downloader_id', ?4)
                     ELSE torrent_json
                 END,
                 info_hash = COALESCE(?5, info_hash),
                 operation_id = COALESCE(?6, operation_id)
             WHERE subscribe_id = ?1 AND enclosure = ?2 AND state = 'active'
               AND (submitted_at = 0 OR (?6 IS NOT NULL AND operation_id = ?6))",
            params![
                subscribe_id.to_string(),
                enclosure,
                submitted_at,
                downloader_id.map(|id| id.to_string()),
                info_hash.map(str::trim).filter(|s| !s.is_empty()),
                operation_id,
            ],
        )?;
        if changed != 1 {
            return Err(StoreError::Protected(
                "pending submission intent changed".into(),
            ));
        }
        Ok(())
    }

    pub fn delete_pending_for_operation(
        &self,
        subscribe_id: SubscribeId,
        enclosure: &str,
        operation_id: &str,
    ) -> Result<(), StoreError> {
        self.wanted_write(|conn| {
            let reverted = crate::download_operations::rollback_pending_for_operation_in_tx(
                conn.subscribe,
                subscribe_id,
                enclosure,
                operation_id,
            )?;
            if reverted {
                crate::download_operations::undo_operation_wanted_grab_in_tx(
                    conn.subscribe,
                    subscribe_id,
                    operation_id,
                )?;
            } else {
                crate::download_operations::clear_operation_rollback_snapshots_in_tx(
                    conn.subscribe,
                    operation_id,
                )?;
            }
            Ok(())
        })
    }

    pub fn clear_operation_rollback_snapshots(&self, operation_id: &str) -> Result<(), StoreError> {
        self.wanted_write(|conn| {
            crate::download_operations::clear_operation_rollback_snapshots_in_tx(
                conn.subscribe,
                operation_id,
            )
        })
    }

    pub fn delete_unconfirmed_pending(
        &self,
        subscribe_id: SubscribeId,
        enclosure: &str,
    ) -> Result<(), StoreError> {
        self.subscribe.execute(
            "DELETE FROM pending_downloads
             WHERE subscribe_id = ?1 AND enclosure = ?2 AND state = 'active' AND submitted_at = 0",
            params![subscribe_id.to_string(), enclosure],
        )?;
        Ok(())
    }

    pub fn mark_pending_rejected(
        &self,
        subscribe_id: SubscribeId,
        enclosures: &[String],
    ) -> Result<(), StoreError> {
        for enclosure in enclosures {
            self.subscribe.execute(
                "UPDATE pending_downloads SET state = 'rejected'
                 WHERE subscribe_id = ?1 AND enclosure = ?2",
                params![subscribe_id.to_string(), enclosure],
            )?;
        }
        Ok(())
    }

    pub fn load_rejected_enclosures(
        &self,
        subscribe_id: SubscribeId,
    ) -> Result<std::collections::HashSet<String>, StoreError> {
        let mut stmt = self.subscribe.prepare(
            "SELECT enclosure FROM pending_downloads WHERE subscribe_id = ?1 AND state IN ('rejected', 'stalled')",
        )?;
        let rows = stmt.query_map(params![subscribe_id.to_string()], |row| {
            row.get::<_, String>(0)
        })?;
        let mut out = std::collections::HashSet::new();
        for row in rows {
            out.insert(row?);
        }
        Ok(out)
    }

    pub fn mark_pending_orphaned(&self, downloader_id: DownloaderId) -> Result<usize, StoreError> {
        mark_pending_orphaned_in_tx(self.subscribe, downloader_id)
    }

    pub fn delete_pending(
        &self,
        subscribe_id: SubscribeId,
        enclosure: &str,
    ) -> Result<(), StoreError> {
        self.subscribe.execute(
            "DELETE FROM pending_downloads WHERE subscribe_id = ?1 AND enclosure = ?2",
            params![subscribe_id.to_string(), enclosure],
        )?;
        Ok(())
    }

    pub fn load_pending(
        &self,
        subscribe_id: SubscribeId,
    ) -> Result<Vec<(i32, PendingDownload)>, StoreError> {
        self.load_pending_state(subscribe_id, "active")
    }

    pub fn load_pending_state(
        &self,
        subscribe_id: SubscribeId,
        state: &str,
    ) -> Result<Vec<(i32, PendingDownload)>, StoreError> {
        let mut stmt = self.subscribe.prepare(
            "SELECT score, torrent_json, submitted_at FROM pending_downloads
             WHERE subscribe_id = ?1 AND state = ?2",
        )?;
        let rows = stmt.query_map(params![subscribe_id.to_string(), state], |row| {
            Ok((
                row.get::<_, i32>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (score, raw, submitted_at) = row?;
            let value: serde_json::Value = serde_json::from_str(&raw)?;
            out.push((
                score,
                PendingDownload {
                    torrent: torrent_from_json(&value)?,
                    release_override: release_from_json(value.get("release_override")),
                    downloader_id: value
                        .get("downloader_id")
                        .and_then(|id| id.as_str())
                        .map(DownloaderId::from_str)
                        .transpose()?,
                    submitted_at: (submitted_at > 0).then_some(submitted_at),
                },
            ));
        }
        Ok(out)
    }

    pub fn mark_pending_imported(
        &self,
        subscribe_id: SubscribeId,
        enclosures: &[String],
    ) -> Result<(), StoreError> {
        for enclosure in enclosures {
            self.subscribe.execute(
                "UPDATE pending_downloads SET state = 'imported'
                 WHERE subscribe_id = ?1 AND enclosure = ?2",
                params![subscribe_id.to_string(), enclosure],
            )?;
        }
        Ok(())
    }

    pub fn list_all_pending_routed(
        &self,
    ) -> Result<Vec<(SubscribeId, i32, PendingDownload)>, StoreError> {
        let mut stmt = self.subscribe.prepare(
            "SELECT subscribe_id, score, torrent_json, submitted_at FROM pending_downloads WHERE state = 'active'",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i32>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (subscribe_id, score, raw, submitted_at) = row?;
            let value: serde_json::Value = serde_json::from_str(&raw)?;
            out.push((
                SubscribeId::from_str(&subscribe_id)?,
                score,
                PendingDownload {
                    torrent: torrent_from_json(&value)?,
                    release_override: release_from_json(value.get("release_override")),
                    downloader_id: value
                        .get("downloader_id")
                        .and_then(|id| id.as_str())
                        .map(DownloaderId::from_str)
                        .transpose()?,
                    submitted_at: (submitted_at > 0).then_some(submitted_at),
                },
            ));
        }
        Ok(out)
    }

    pub fn list_all_pending(&self) -> Result<Vec<(SubscribeId, i32, Torrent)>, StoreError> {
        Ok(self
            .list_all_pending_routed()?
            .into_iter()
            .map(|(id, score, pending)| (id, score, pending.torrent))
            .collect())
    }

    pub fn get_subscribe(&self, id: SubscribeId) -> Result<Option<Subscribe>, StoreError> {
        self.subscribe
            .query_row(
                "SELECT id, user_id, media_id, coverage_kind, season, episode_from, episode_to,
                        fetch_mode, filter_id, wash_cut, wash_cut_filter_id, full_season_pack, downloader_id,
                        tracking_state, follow_future, search_interval_secs, keep_old_versions, library_id
                 FROM subscribes WHERE id = ?1",
                params![id.to_string()],
                map_subscribe,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn update_subscribe(&self, subscribe: &Subscribe) -> Result<(), StoreError> {
        self.update_subscribe_with_auto_next(subscribe, None)
    }

    pub(crate) fn update_subscribe_with_auto_next(
        &self,
        subscribe: &Subscribe,
        auto_next_season: Option<bool>,
    ) -> Result<(), StoreError> {
        super::admission::ensure_library_open(self.subscribe, subscribe.library_id)?;
        let (coverage_kind, season, episode_from, episode_to) = match &subscribe.coverage {
            Coverage::Movie => ("movie", None, None, None),
            Coverage::Tv {
                season,
                episode_from,
                episode_to,
            } => (
                "tv",
                Some(*season as i64),
                Some(*episode_from as i64),
                episode_to.map(|v| v as i64),
            ),
        };
        let now_ms = crate::time::unix_now_ms()?;
        self.subscribe.execute(
            "UPDATE subscribes SET
                fetch_mode = ?1, filter_id = ?2, wash_cut = ?3, wash_cut_filter_id = ?4,
                full_season_pack = ?5, downloader_id = ?6,
                coverage_kind = ?7, season = ?8, episode_from = ?9, episode_to = ?10,
                tracking_state = ?12, follow_future = ?13, search_interval_secs = ?14,
                keep_old_versions = ?16, library_id = ?17, updated_at = ?15,
                auto_next_season = COALESCE(?18, auto_next_season),
                policy_revision = policy_revision + 1,
                completion_notice_cleanup_event_id = CASE
                    WHEN tracking_state = 'completed' AND ?12 = 'active'
                        THEN COALESCE(last_completion_event_id, '1')
                    WHEN ?12 = 'completed' THEN NULL
                    ELSE completion_notice_cleanup_event_id
                END,
                jobs_sync_revision = jobs_sync_revision + CASE WHEN (tracking_state='active')<>(?12='active') OR search_interval_secs<>?14 THEN 1 ELSE 0 END,
                jobs_sync_pending = CASE WHEN (tracking_state='active')<>(?12='active') OR search_interval_secs<>?14 THEN 1 ELSE jobs_sync_pending END
             WHERE id = ?11",
            params![
                subscribe.fetch_mode.as_str(),
                subscribe.filter_id.to_string(),
                subscribe.wash_cut as i64,
                subscribe.wash_cut_filter_id.map(|id| id.to_string()),
                subscribe.full_season_pack as i64,
                subscribe.downloader_id.map(|id| id.to_string()),
                coverage_kind,
                season,
                episode_from,
                episode_to,
                subscribe.id.to_string(),
                subscribe.tracking_state,
                subscribe.follow_future as i64,
                subscribe.search_interval_secs as i64,
                now_ms,
                subscribe.keep_old_versions as i64,
                subscribe.library_id.map(|id| id.to_string()),
                auto_next_season,
            ],
        )?;
        // Retain unfulfilled actions after a compatible completed edit, but
        // invalidate in-flight snapshots by advancing the same policy revision.
        // An edit that changes coverage, binding, wash mode, or tracking state
        // cannot inherit the old event.
        self.subscribe.execute(
            "DELETE FROM subscribe_completion_pending AS p WHERE subscribe_id=?1
              AND NOT EXISTS(
                SELECT 1 FROM subscribes s WHERE s.id=p.subscribe_id AND s.tracking_state='completed'
                  AND s.wash_cut=0 AND s.media_id=p.media_id AND s.library_id IS p.library_id
                  AND s.season IS p.season AND s.episode_from IS p.episode_from
                  AND s.episode_to IS p.episode_to
              )",
            [subscribe.id.to_string()],
        )?;
        self.subscribe.execute(
            "UPDATE subscribe_completion_pending SET policy_revision=(SELECT policy_revision
               FROM subscribes WHERE id=?1) WHERE subscribe_id=?1",
            [subscribe.id.to_string()],
        )?;
        crate::subscribe_coverage_rechecks::refresh_pending_recheck_in_tx(
            self.subscribe,
            subscribe,
            now_ms,
        )?;
        crate::subscribe_coverage_rechecks::refresh_coverage_due_in_tx(
            self.subscribe,
            subscribe.id,
            now_ms,
        )?;
        self.sync_detached_review_revision(subscribe.id)?;
        self.subscribe.execute(
            "UPDATE subscribe_deferred_candidates
             SET state = 'invalidated', revision = revision + 1, updated_at = ?2
             WHERE subscribe_id = ?1 AND state = 'deferred'",
            params![subscribe.id.to_string(), crate::time::unix_now()],
        )?;
        Ok(())
    }

    fn sync_detached_review_revision(&self, id: SubscribeId) -> Result<(), StoreError> {
        self.subscribe.execute(
            "DELETE FROM detached_subscribe_reviews AS r WHERE subscribe_id=?1
              AND NOT EXISTS(
                SELECT 1 FROM subscribes s WHERE s.id=r.subscribe_id
                  AND s.tracking_state='completed' AND s.library_id IS NULL AND s.wash_cut=0
              )",
            [id.to_string()],
        )?;
        self.subscribe.execute(
            "UPDATE detached_subscribe_reviews
                SET policy_revision=(SELECT policy_revision FROM subscribes WHERE id=?1)
              WHERE subscribe_id=?1",
            [id.to_string()],
        )?;
        Ok(())
    }

    pub fn subscribe_times(&self, id: SubscribeId) -> Result<(i64, i64), StoreError> {
        self.subscribe
            .query_row(
                "SELECT created_at, updated_at FROM subscribes WHERE id = ?1",
                params![id.to_string()],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .map_err(Into::into)
    }

    pub fn subscribe_ids_for_user(
        &self,
        user_id: domain::UserId,
    ) -> Result<std::collections::HashSet<domain::SubscribeId>, StoreError> {
        let mut statement = self
            .subscribe
            .prepare("SELECT id FROM subscribes WHERE user_id=?1")?;
        let values = statement
            .query_map([user_id.to_string()], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        values
            .into_iter()
            .map(|value| value.parse().map_err(Into::into))
            .collect()
    }
}

impl crate::LibraryConnection<'_> {
    pub fn playback_marks(
        &self,
        user_id: UserId,
        media_id: MediaId,
    ) -> Result<Option<(bool, bool)>, StoreError> {
        let rows = self.unit_rows(user_id, media_id)?;
        if rows.is_empty() {
            return Ok(None);
        }
        Ok(Some((
            rows.iter().any(|row| row.played),
            rows.iter().any(|row| row.favorite),
        )))
    }

    pub fn playback_unit_progress(
        &self,
        user_id: UserId,
        media_id: MediaId,
        season: Option<u32>,
        episode: Option<u32>,
    ) -> Result<Option<i64>, StoreError> {
        let s: i32 = season.map(|v| v as i32).unwrap_or(-1);
        let e: i32 = episode.map(|v| v as i32).unwrap_or(-1);
        let pos = self
            .library
            .query_row(
                "SELECT position_ms FROM playback_units
                 WHERE user_id = ?1 AND media_id = ?2 AND season = ?3 AND episode = ?4",
                params![user_id.to_string(), media_id.to_string(), s, e],
                |row| row.get::<_, Option<i64>>(0),
            )
            .optional()
            .map_err(StoreError::from)?;
        Ok(pos.flatten())
    }

    pub fn playback_progress(
        &self,
        user_id: UserId,
        media_id: MediaId,
    ) -> Result<Option<i64>, StoreError> {
        let max = self
            .library
            .query_row(
                "SELECT MAX(position_ms) FROM playback_units
                 WHERE user_id = ?1 AND media_id = ?2",
                params![user_id.to_string(), media_id.to_string()],
                |row| row.get::<_, Option<i64>>(0),
            )
            .optional()
            .map_err(StoreError::from)?;
        Ok(max.flatten())
    }
}
