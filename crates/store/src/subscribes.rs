use domain::{Coverage, DownloaderId, MediaId, Release, Subscribe, SubscribeId, Torrent, UserId};
use domain::{QualityFact, SubscribeFacts};
use rusqlite::{OptionalExtension, params};
use std::str::FromStr;

use super::maps::{map_subscribe, torrent_from_json};
use super::{Store, StoreError};

#[derive(Clone)]
pub struct PendingDownload {
    pub torrent: Torrent,
    pub release_override: Option<Release>,
    /// The Downloader that accepted this Torrent, retained across default changes.
    pub downloader_id: Option<DownloaderId>,
    /// 投递给下载器的时间（unix secs；resource_timing 用）。
    pub submitted_at: Option<i64>,
}

/// Immutable identity observed together with a pending Torrent. Local
/// settlement uses this version, never the enclosure's value after RPC.
#[derive(Clone)]
pub struct ObservedPending {
    pub score: i32,
    pub pending: PendingDownload,
    pub operation_id: Option<String>,
    pub info_hash: Option<String>,
    pub endpoint: Option<String>,
    payload: String,
    state: String,
    confirmed_action: bool,
}

impl ObservedPending {
    /// The operation matched this active row in the same snapshot. A pending
    /// slot alone is never an action handle.
    pub fn confirmed_operation_id(&self) -> Option<&str> {
        if self.confirmed_action {
            self.operation_id.as_deref()
        } else {
            None
        }
    }
}

pub struct ReplayedPendingInput<'a> {
    pub subscribe_id: SubscribeId,
    pub score: i32,
    pub pending: &'a PendingDownload,
    pub info_hash: Option<&'a str>,
    pub operation_id: Option<&'a str>,
    pub is_unknown: bool,
    pub submitted_at: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplayedPendingOutcome {
    PreservedTerminal,
    AlreadyActive,
    Inserted,
    StaleOperation,
}

fn release_override_json(release: &Release) -> serde_json::Value {
    serde_json::json!({
        "title": release.title,
        "year": release.year,
        "season": release.season,
        "episode": release.episode,
        "episode_to": release.episode_to,
        "resolution": release.resolution,
        "source": release.source,
        "codec": release.codec,
        "hdr": release.hdr,
    })
}

fn release_from_json(value: Option<&serde_json::Value>) -> Option<Release> {
    let value = value?;
    Some(Release {
        title: value["title"].as_str().unwrap_or_default().to_string(),
        year: value["year"].as_u64().map(|n| n as u16),
        season: value["season"].as_u64().map(|n| n as u32),
        episode: value["episode"].as_u64().map(|n| n as u32),
        episode_to: value["episode_to"].as_u64().map(|n| n as u32),
        resolution: value["resolution"].as_str().map(str::to_string),
        source: value["source"].as_str().map(str::to_string),
        codec: value["codec"].as_str().map(str::to_string),
        hdr: value["hdr"].as_str().map(str::to_string),
        subtitle_language: None,
        audio_language: None,
        group: None,
        confidence: domain::Confidence::High,
        season_inferred: false,
    })
}

pub(crate) fn pending_torrent_json(pending: &PendingDownload) -> String {
    let mut value = serde_json::json!({
        "site_id": pending.torrent.site_id.to_string(),
        "title": pending.torrent.title,
        "enclosure": pending.torrent.enclosure,
        "size_bytes": pending.torrent.size_bytes,
        "seeders": pending.torrent.seeders,
        "free": pending.torrent.free,
        "hr": pending.torrent.hr,
        "imdb_id": pending.torrent.imdb_id,
        "id": pending.torrent.id,
        "leechers": pending.torrent.leechers,
        "snatched": pending.torrent.snatched,
        "upload_time": pending.torrent.upload_time,
        "detail_url": pending.torrent.detail_url,
        "category": pending.torrent.category,
        "downloader_id": pending.downloader_id.map(|id| id.to_string()),
    });
    if let Some(release) = &pending.release_override {
        value["release_override"] = release_override_json(release);
    }
    value.to_string()
}

impl Store {
    pub fn list_subscribes_for_user(&self, user_id: UserId) -> Result<Vec<Subscribe>, StoreError> {
        self.with_subscribe_read(|db| db.list_subscribes_for_user(user_id))
    }

    pub fn list_all_subscribes(&self) -> Result<Vec<Subscribe>, StoreError> {
        self.with_subscribe_read(|db| db.list_all_subscribes())
    }

    /// Snapshot identity, not just the link: an explicit delivery may replace
    /// the same enclosure while the subscription round is doing client IO.
    pub fn pending_operation_owners(
        &self,
        subscribe_id: SubscribeId,
        state: &str,
    ) -> Result<std::collections::HashMap<String, String>, StoreError> {
        self.with_subscribe_read(|db| {
            let mut query = db.subscribe.prepare(
                "SELECT enclosure, operation_id FROM pending_downloads
                 WHERE subscribe_id = ?1 AND state = ?2 AND operation_id IS NOT NULL",
            )?;
            let rows = query.query_map(params![subscribe_id.to_string(), state], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
    }

    pub fn settle_pending_collection(
        &self,
        subscribe_id: SubscribeId,
        enclosure: &str,
        operation_id: &str,
        rejected: bool,
    ) -> Result<bool, StoreError> {
        let state = if rejected { "rejected" } else { "imported" };
        self.with_subscribe_write(|db| {
            Ok(db.subscribe.execute(
                "UPDATE pending_downloads SET state = ?4
                 WHERE subscribe_id = ?1 AND enclosure = ?2 AND operation_id = ?3
                   AND state = 'active' AND submitted_at > 0",
                params![subscribe_id.to_string(), enclosure, operation_id, state],
            )? == 1)
        })
    }

    /// Definitive source failures may happen before a client can be selected.
    /// A late failed candidate must never overwrite a concurrent manual delivery.
    pub fn record_rejected_source_if_current(
        &self,
        subscribe_id: SubscribeId,
        score: i32,
        torrent: &Torrent,
        observed_orphan: Option<&String>,
    ) -> Result<(), StoreError> {
        let payload = pending_torrent_json(&PendingDownload {
            torrent: torrent.clone(),
            release_override: None,
            downloader_id: None,
            submitted_at: None,
        });
        self.with_subscribe_write(|db| {
            db.subscribe.execute(
                "INSERT INTO pending_downloads
                    (subscribe_id, enclosure, title, score, torrent_json, submitted_at, state)
                 VALUES (?1, ?2, ?3, ?4, ?5, 0, 'rejected')
                 ON CONFLICT(subscribe_id, enclosure) DO UPDATE SET state = 'rejected'
                 WHERE pending_downloads.state = 'orphan' AND pending_downloads.operation_id = ?6",
                params![
                    subscribe_id.to_string(),
                    torrent.enclosure,
                    torrent.title,
                    score,
                    payload,
                    observed_orphan
                ],
            )?;
            Ok(())
        })
    }

    /// 增量维护 pending：**绝不删除**已有行，只 upsert 本轮新候选（按
    /// (subscribe_id, enclosure) 主键）。正在下载/做种的任务在下一轮搜索后
    /// 仍保持跟踪；只有 transfer 成功（delete_pending）或显式取消时才删除。
    pub fn merge_pending(
        &self,
        subscribe_id: SubscribeId,
        torrents: &[(i32, PendingDownload)],
    ) -> Result<(), StoreError> {
        self.with_subscribe_write(|db| db.merge_pending(subscribe_id, torrents))
    }

    /// 明确记录一个由下载器提交成功的 pending 任务（更新 submitted_at 为当前时间，重置其 15 分钟清理宽限期）。
    pub fn record_pending_submission(
        &self,
        subscribe_id: SubscribeId,
        score: i32,
        pending: &PendingDownload,
    ) -> Result<(), StoreError> {
        self.with_subscribe_write(|db| db.record_pending_submission(subscribe_id, score, pending))
    }

    /// 批量记录由下载器提交成功的 pending 任务（更新 submitted_at 为当前时间，重置其宽限期）。
    pub fn record_pending_submissions(
        &self,
        subscribe_id: SubscribeId,
        torrents: &[(i32, PendingDownload)],
    ) -> Result<(), StoreError> {
        self.with_subscribe_write(|db| db.record_pending_submissions(subscribe_id, torrents))
    }

    /// Explicit user submissions (manual admit): revive `rejected` rows (H2).
    pub fn record_manual_pending_submissions(
        &self,
        subscribe_id: SubscribeId,
        torrents: &[(i32, PendingDownload)],
    ) -> Result<(), StoreError> {
        self.with_subscribe_write(|db| db.record_manual_pending_submissions(subscribe_id, torrents))
    }

    pub fn insert_unconfirmed_pending_if_absent(
        &self,
        subscribe_id: SubscribeId,
        score: i32,
        pending: &PendingDownload,
    ) -> Result<(), StoreError> {
        self.with_subscribe_write(|db| {
            db.insert_unconfirmed_pending_if_absent(subscribe_id, score, pending)
        })
    }

    /// Confirm only an existing unconfirmed delivery intent; never recreate or revive it.
    pub fn confirm_pending_submission(
        &self,
        subscribe_id: SubscribeId,
        enclosure: &str,
        submitted_at: i64,
        downloader_id: Option<DownloaderId>,
        info_hash: Option<&str>,
    ) -> Result<(), StoreError> {
        self.with_subscribe_write(|db| {
            db.confirm_pending_submission(
                subscribe_id,
                enclosure,
                submitted_at,
                downloader_id,
                info_hash,
            )
        })
    }

    pub fn set_pending_downloader(
        &self,
        subscribe_id: SubscribeId,
        enclosure: &str,
        downloader_id: DownloaderId,
    ) -> Result<(), StoreError> {
        self.with_subscribe_write(|db| {
            db.set_pending_downloader(subscribe_id, enclosure, downloader_id)
        })
    }

    pub fn bind_unconfirmed_pending_operation(
        &self,
        subscribe_id: SubscribeId,
        enclosure: &str,
        operation_id: &str,
    ) -> Result<(), StoreError> {
        self.with_subscribe_write(|db| {
            db.bind_unconfirmed_pending_operation(subscribe_id, enclosure, operation_id)
        })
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
        self.with_subscribe_write(|db| {
            db.confirm_pending_submission_for_operation(
                subscribe_id,
                enclosure,
                submitted_at,
                downloader_id,
                info_hash,
                operation_id,
            )
        })
    }

    pub fn ensure_replayed_pending_submission(
        &self,
        input: &ReplayedPendingInput<'_>,
    ) -> Result<ReplayedPendingOutcome, StoreError> {
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let outcome = crate::SubscribeConnection { subscribe: &tx }
                .ensure_replayed_pending_submission_in_tx(input)?;
            tx.commit()?;
            Ok(outcome)
        })
    }

    pub fn delete_pending_for_operation(
        &self,
        subscribe_id: SubscribeId,
        enclosure: &str,
        operation_id: &str,
    ) -> Result<(), StoreError> {
        self.with_subscribe_write(|db| {
            db.delete_pending_for_operation(subscribe_id, enclosure, operation_id)
        })
    }

    pub fn clear_operation_rollback_snapshots(&self, operation_id: &str) -> Result<(), StoreError> {
        self.with_subscribe_write(|db| db.clear_operation_rollback_snapshots(operation_id))
    }

    pub fn delete_unconfirmed_pending(
        &self,
        subscribe_id: SubscribeId,
        enclosure: &str,
    ) -> Result<(), StoreError> {
        self.with_subscribe_write(|db| db.delete_unconfirmed_pending(subscribe_id, enclosure))
    }

    /// Mark wash-cut arrivals vetoed by their probed quality (H2).
    pub fn mark_pending_rejected(
        &self,
        subscribe_id: SubscribeId,
        enclosures: &[String],
    ) -> Result<(), StoreError> {
        self.with_subscribe_write(|db| db.mark_pending_rejected(subscribe_id, enclosures))
    }

    /// Enclosures automatic rounds must never pick again (H2).
    pub fn load_rejected_enclosures(
        &self,
        subscribe_id: SubscribeId,
    ) -> Result<std::collections::HashSet<String>, StoreError> {
        self.with_subscribe_read(|db| db.load_rejected_enclosures(subscribe_id))
    }

    /// D-L4: active pending rows routed to a deleted downloader become
    /// `orphan`: Transfer stops polling them, and (unlike `rejected`) the
    /// release may be picked again for another downloader.
    pub fn mark_pending_orphaned(&self, downloader_id: DownloaderId) -> Result<usize, StoreError> {
        self.with_subscribe_write(|db| db.mark_pending_orphaned(downloader_id))
    }

    pub fn delete_pending(
        &self,
        subscribe_id: SubscribeId,
        enclosure: &str,
    ) -> Result<(), StoreError> {
        self.with_subscribe_write(|db| db.delete_pending(subscribe_id, enclosure))
    }

    pub fn load_pending(
        &self,
        subscribe_id: SubscribeId,
    ) -> Result<Vec<(i32, PendingDownload)>, StoreError> {
        self.with_subscribe_read(|db| db.load_pending(subscribe_id))
    }

    /// 按 state 取 pending：'active' 在途 / 'imported' 已入库（保留源链接，
    /// 库文件缺失时 transfer 据此重新硬链接）。
    pub fn load_pending_state(
        &self,
        subscribe_id: SubscribeId,
        state: &str,
    ) -> Result<Vec<(i32, PendingDownload)>, StoreError> {
        self.with_subscribe_read(|db| db.load_pending_state(subscribe_id, state))
    }

    /// 转存成功后把 pending 标记为 imported（不删除）——保留「哪个种子 → 哪个库文件」
    /// 的源链接（当前仅作留档，不自动重新收集）。
    pub fn mark_pending_imported(
        &self,
        subscribe_id: SubscribeId,
        enclosures: &[String],
    ) -> Result<(), StoreError> {
        self.with_subscribe_write(|db| db.mark_pending_imported(subscribe_id, enclosures))
    }

    pub fn list_all_pending_routed(
        &self,
    ) -> Result<Vec<(SubscribeId, i32, PendingDownload)>, StoreError> {
        self.with_subscribe_read(|db| db.list_all_pending_routed())
    }

    pub fn list_all_pending(&self) -> Result<Vec<(SubscribeId, i32, Torrent)>, StoreError> {
        self.with_subscribe_read(|db| db.list_all_pending())
    }

    pub fn delete_subscribe(&self, id: SubscribeId) -> Result<bool, StoreError> {
        let (deleted,release) = self.with_writer(crate::Db::Subscribe, |subscribe| {
            let tx = crate::write_tx(subscribe)?;
            let release=tx.query_row("SELECT jobs_sync_generation,lifecycle_epoch,media_id FROM subscribes WHERE id=?1",[id.to_string()],|row|Ok((row.get::<_,String>(0)?,row.get::<_,i64>(1)?,row.get::<_,String>(2)?))).optional()?.map(|(generation,epoch,media)|Ok::<_,StoreError>(crate::SubscribeCreation{id,generation,epoch,media_id:media.parse()?})).transpose()?;

            tx.execute("UPDATE subscribe_reference_ops SET state='releasing',release_mode='ordinary',compensation_json=NULL WHERE generation IN (SELECT jobs_sync_generation FROM subscribes WHERE id=?1) AND state='committed'",[id.to_string()])?;
            tx.execute("INSERT OR REPLACE INTO subscribe_jobs_cleanup(id,generation) SELECT id,jobs_sync_generation FROM subscribes WHERE id=?1", [id.to_string()])?;
            let n = tx.execute(
                "DELETE FROM subscribes WHERE id = ?1",
                params![id.to_string()],
            )?;
            tx.commit()?;
            Ok((n > 0,release))
        })?;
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

    pub fn set_playback_progress(
        &self,
        user_id: UserId,
        media_id: MediaId,
        position_ms: i64,
    ) -> Result<(), StoreError> {
        self.upsert_unit(
            user_id,
            media_id,
            crate::UNIT_WHOLE,
            crate::UNIT_WHOLE,
            position_ms,
            None,
            None,
            None,
            None,
            None,
            false,
            super::unix_now(),
        )?;
        Ok(())
    }

    /// Upsert playback state: position + optional played/favorite/season/episode.
    /// `played`/`favorite` as None keep the stored value (partial update).
    #[allow(clippy::too_many_arguments)]
    pub fn set_playback_state(
        &self,
        user_id: UserId,
        media_id: MediaId,
        position_ms: i64,
        played: Option<bool>,
        favorite: Option<bool>,
        season: Option<u32>,
        episode: Option<u32>,
    ) -> Result<(), StoreError> {
        let (season, episode) = match (season, episode) {
            (Some(s), Some(e)) => (s as i32, e as i32),
            _ => (crate::UNIT_WHOLE, crate::UNIT_WHOLE),
        };
        self.upsert_unit(
            user_id,
            media_id,
            season,
            episode,
            position_ms,
            played,
            favorite,
            None,
            None,
            None,
            false,
            super::unix_now(),
        )?;
        Ok(())
    }

    /// Media-level marks: any played / any favorite across the user's units.
    pub fn playback_marks(
        &self,
        user_id: UserId,
        media_id: MediaId,
    ) -> Result<Option<(bool, bool)>, StoreError> {
        self.with_library_read(|db| db.playback_marks(user_id, media_id))
    }

    /// Resume position for a specific unit (season, episode) of a media.
    pub fn playback_unit_progress(
        &self,
        user_id: UserId,
        media_id: MediaId,
        season: Option<u32>,
        episode: Option<u32>,
    ) -> Result<Option<i64>, StoreError> {
        self.with_library_read(|db| db.playback_unit_progress(user_id, media_id, season, episode))
    }

    /// Resume position for a media: the farthest position across units.
    pub fn playback_progress(
        &self,
        user_id: UserId,
        media_id: MediaId,
    ) -> Result<Option<i64>, StoreError> {
        self.with_library_read(|db| db.playback_progress(user_id, media_id))
    }

    pub fn insert_subscribe(&self, subscribe: &Subscribe) -> Result<(), StoreError> {
        self.insert_subscribe_checked(subscribe, false)
    }

    /// Decide coverage admission and insert while owning the Subscribe writer.
    pub fn insert_nonoverlapping_subscribe(&self, subscribe: &Subscribe) -> Result<(), StoreError> {
        self.insert_subscribe_checked(subscribe, true)
    }

    fn insert_subscribe_checked(
        &self,
        subscribe: &Subscribe,
        check_overlap: bool,
    ) -> Result<(), StoreError> {
        let creation = self.begin_subscribe_creation(subscribe)?;
        let result = self
            .retain_subscribe_creation(&creation)
            .and_then(|()| self.commit_subscribe_creation(&creation, subscribe, check_overlap));
        if let Err(error) = result {
            if let Err(cleanup) = self.abort_subscribe_creation(&creation) {
                tracing::error!(subscribe_id=%subscribe.id,%cleanup,"Subscribe creation abort remains pending");
            }
            return Err(error);
        }
        Ok(())
    }

    pub fn get_subscribe(&self, id: SubscribeId) -> Result<Option<Subscribe>, StoreError> {
        self.with_subscribe_read(|db| db.get_subscribe(id))
    }

    pub fn update_subscribe(&self, subscribe: &Subscribe) -> Result<(), StoreError> {
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            crate::SubscribeConnection { subscribe: &tx }.update_subscribe(subscribe)?;
            tx.commit()?;
            Ok(())
        })
    }

    /// Decide coverage admission and update while owning the Subscribe writer.
    pub fn update_nonoverlapping_subscribe(&self, subscribe: &Subscribe) -> Result<(), StoreError> {
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let db = crate::SubscribeConnection { subscribe: &tx };
            let previous = db.get_subscribe(subscribe.id)?;
            if previous.as_ref().is_some_and(|previous| {
                previous.coverage != subscribe.coverage
                    || previous.library_id != subscribe.library_id
            }) {
                admission::ensure_nonoverlapping(&tx, subscribe)?;
            }
            db.update_subscribe(subscribe)?;
            tx.commit()?;
            Ok(())
        })
    }

    /// `(created_at, updated_at)` Unix milliseconds for an existing Subscribe.
    pub fn subscribe_times(&self, id: SubscribeId) -> Result<(i64, i64), StoreError> {
        self.with_subscribe_read(|db| db.subscribe_times(id))
    }

    /// 把内存里的订阅事实写回 DB。内存层已是唯一判定点：`upsert` 只接受
    /// 更高分（防陈旧 pending 回退），`replace` 写入 chooser 批准的替换
    /// （含 UpgradeLadder 同分/低分更高维度）。这里必须**无条件镜像**内存值：
    /// 早期版本在 SQL 里再做一次 `excluded.score > score` 守门，导致洗版
    /// 批准的同分替换（新文件已入库、旧文件已回收）写不进去，DB 永远指向
    /// 已被删除的旧路径，下一轮重复批准洗版。
    pub fn save_subscribe_facts(
        &self,
        subscribe_id: SubscribeId,
        facts: &SubscribeFacts,
    ) -> Result<(), StoreError> {
        self.persist_owned_quality(facts)?;
        self.with_writer(crate::Db::Subscribe, |subscribe| {
            let tx = crate::write_tx(subscribe)?;
            let mut statement = tx.prepare(
                "INSERT INTO subscribe_facts (subscribe_id, season, episode, score, path)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(subscribe_id, season, episode) DO UPDATE SET
               score = excluded.score,
               path = excluded.path",
            )?;
            for ((season, episode), fact) in facts.entries().filter(|(_, fact)| fact.path.is_some())
            {
                statement.execute(params![
                    subscribe_id.to_string(),
                    season.map_or(-1i64, |s| s as i64),
                    episode.map_or(-1i64, |e| e as i64),
                    fact.score,
                    fact.path,
                ])?;
            }
            drop(statement);
            tx.execute(
                "DELETE FROM subscribe_facts WHERE subscribe_id = ?1 AND path IS NULL",
                [subscribe_id.to_string()],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    /// Persist only the slots whose score or path changed relative to `baseline`,
    /// so a concurrent rename on an untouched episode is never overwritten by a
    /// stale full-subscribe snapshot.
    pub fn save_subscribe_facts_diff(
        &self,
        subscribe_id: SubscribeId,
        baseline: &SubscribeFacts,
        updated: &SubscribeFacts,
    ) -> Result<(), StoreError> {
        let mut changed = SubscribeFacts::default();
        let mut quality_only = SubscribeFacts::default();
        let mut has_slot_changes = false;
        let mut has_quality_only = false;
        for ((season, episode), fact) in updated.entries().filter(|(_, fact)| fact.path.is_some()) {
            let slot_changed = baseline
                .get(season, episode)
                .is_none_or(|old| old.score != fact.score || old.path != fact.path);
            let next_quality = fact.path.as_deref().and_then(|path| updated.quality(path));
            if slot_changed {
                if let (Some(path), Some(quality)) = (fact.path.as_deref(), next_quality) {
                    changed.set_quality(path.to_string(), quality.clone());
                }
                changed.upsert(season, episode, fact.clone());
                has_slot_changes = true;
            } else if let (Some(path), Some(quality)) = (fact.path.as_deref(), next_quality)
                && baseline.quality(path) != Some(quality)
            {
                quality_only.set_quality(path.to_string(), quality.clone());
                quality_only.upsert(season, episode, fact.clone());
                has_quality_only = true;
            }
        }
        if has_quality_only {
            self.persist_owned_quality(&quality_only)?;
        }
        if has_slot_changes {
            self.save_subscribe_facts(subscribe_id, &changed)?;
        }
        Ok(())
    }

    pub fn load_subscribe_facts(
        &self,
        subscribe_id: SubscribeId,
    ) -> Result<SubscribeFacts, StoreError> {
        let rows = self.with_read(crate::Db::Subscribe, |subscribe| {
            let mut statement = subscribe.prepare(
                "SELECT season, episode, score, path
             FROM subscribe_facts WHERE subscribe_id = ?1 AND path IS NOT NULL",
            )?;
            let rows = statement.query_map(params![subscribe_id.to_string()], |row| {
                let season: i64 = row.get(0)?;
                let episode: i64 = row.get(1)?;
                Ok((
                    (season >= 0).then_some(season as u32),
                    (episode >= 0).then_some(episode as u32),
                    QualityFact {
                        score: row.get(2)?,
                        path: row.get(3)?,
                    },
                ))
            })?;
            let rows = rows.collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })?;
        let mut facts = SubscribeFacts::default();
        for (season, episode, fact) in rows {
            if let Some(path) = fact.path.as_deref()
                && let Some(coverage) = self.file_coverage_by_path(path)?
            {
                facts.set_quality(path.to_string(), self.owned_quality(&coverage)?);
            }
            facts.upsert(season, episode, fact);
        }
        Ok(facts)
    }

    /// Remove persisted `subscribe_facts` slots in `seasons` for `subscribe_id`.
    /// Whole-work (`season = -1`) slots are never matched by `u32` seasons.
    pub fn delete_subscribe_facts_for_seasons(
        &self,
        subscribe_id: SubscribeId,
        seasons: &[u32],
    ) -> Result<usize, StoreError> {
        if seasons.is_empty() {
            return Ok(0);
        }
        let unique: std::collections::BTreeSet<u32> = seasons.iter().copied().collect();
        self.with_writer(crate::Db::Subscribe, |subscribe| {
            let tx = crate::write_tx(subscribe)?;
            let id = subscribe_id.to_string();
            let mut stmt =
                tx.prepare("DELETE FROM subscribe_facts WHERE subscribe_id = ?1 AND season = ?2")?;
            let mut deleted = 0usize;
            for season in unique {
                deleted += stmt.execute(params![&id, i64::from(season)])?;
            }
            drop(stmt);
            tx.commit()?;
            Ok(deleted)
        })
    }

    /// Remove persisted `subscribe_facts` slots pointing at any path in `paths`.
    pub fn delete_subscribe_facts_for_paths(
        &self,
        subscribe_id: SubscribeId,
        paths: &[String],
    ) -> Result<usize, StoreError> {
        if paths.is_empty() {
            return Ok(0);
        }
        let unique: std::collections::HashSet<&str> = paths.iter().map(String::as_str).collect();
        self.with_writer(crate::Db::Subscribe, |subscribe| {
            let tx = crate::write_tx(subscribe)?;
            let id = subscribe_id.to_string();
            let mut stmt =
                tx.prepare("DELETE FROM subscribe_facts WHERE subscribe_id = ?1 AND path = ?2")?;
            let mut deleted = 0usize;
            for path in unique {
                deleted += stmt.execute(params![&id, path])?;
            }
            drop(stmt);
            tx.commit()?;
            Ok(deleted)
        })
    }
}

impl Store {
    /// Subscription ownership roster for in-memory job filtering.
    pub fn subscribe_ids_for_user(
        &self,
        user_id: domain::UserId,
    ) -> Result<std::collections::HashSet<domain::SubscribeId>, StoreError> {
        self.with_subscribe_read(|db| db.subscribe_ids_for_user(user_id))
    }
}

#[path = "subscribes/connection.rs"]
mod connection;
#[path = "subscribes/replay_pending.rs"]
mod replay_pending;
pub(crate) use connection::mark_pending_orphaned_in_tx;

pub(crate) mod admission;
mod media_batch;

#[path = "subscribes/view_batch.rs"]
mod view_batch;
pub use view_batch::SubscribeViewInput;

mod observed;
