//! A completed analysis can still owe a sibling capture. The plan is authoritative;
//! a recovery cursor per file pins its owning unit for indexed, bounded polling.
use super::{Store, StoreError, read::has_pending_initial_season_captures_in_conn};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;

pub(crate) mod recovery;
const PAGE: usize = 64;
type Season = (domain::MediaId, u32);

#[derive(Debug)]
struct Pending {
    job: String,
    key: Season,
    revision: i64,
    source: String,
    context: String,
    plan: String,
    overwrite: bool,
    eligible: bool,
    reuse_fingerprint_cache: bool,
}

/// Only an explicit JSON boolean opts a search into sibling capture. Preserve
/// unrelated fields, including the original evidence and completed searches.
pub(crate) fn cleared_plan(raw: &str) -> Result<Option<String>, StoreError> {
    let Ok(mut plan) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Ok(None);
    };
    let Some(searches) = plan.get_mut("searches").and_then(|s| s.as_array_mut()) else {
        return Ok(None);
    };
    let mut deferred = false;
    for search in searches {
        if let Some(obj) = search.as_object_mut()
            && obj.get("deferred_for_siblings").and_then(|v| v.as_bool()) == Some(true)
        {
            obj.remove("deferred_for_siblings");
            deferred = true;
        }
    }
    if deferred {
        Ok(Some(serde_json::to_string(&plan)?))
    } else {
        Ok(None)
    }
}

/// Transfer the budget once, in the transaction that creates a new owner.
pub(crate) fn inherit_prior_attempts(
    conn: &Connection,
    previous_job: &str,
    file: &str,
    raw: &str,
) -> Result<String, StoreError> {
    let Ok(mut plan) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Ok(raw.into());
    };
    let Some(searches) = plan.get_mut("searches").and_then(|v| v.as_array_mut()) else {
        return Ok(raw.into());
    };
    let mut stmt = conn.prepare_cached(
        "SELECT COUNT(*) FROM fingerprint_attempts WHERE job_id=?1 AND file_id=?2 AND kind=?3",
    )?;
    let mut win_stmt = conn.prepare_cached(
        "SELECT DISTINCT window_start_ms, window_end_ms
         FROM fingerprint_attempts WHERE job_id=?1 AND file_id=?2 AND kind=?3",
    )?;
    for search in searches {
        let kind = match search["kind"].as_str() {
            Some("intro") => "intro",
            Some("outro") => "outro",
            _ => continue,
        };
        let count: u64 = stmt.query_row(params![previous_job, file, kind], |r| r.get(0))?;
        if count != 0 {
            let carried = search["prior_attempts"].as_u64().unwrap_or_default();
            search["prior_attempts"] = serde_json::json!(carried.saturating_add(count));
        }
        let prior_windows = win_stmt
            .query_map(params![previous_job, file, kind], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        if !prior_windows.is_empty() {
            let mut seen = std::collections::HashSet::new();
            let mut merged = Vec::new();
            if let Some(existing) = search["consumed_windows"].as_array() {
                for w in existing {
                    if let (Some(s), Some(e)) = (w["start_ms"].as_i64(), w["end_ms"].as_i64())
                        && seen.insert((s, e))
                    {
                        merged.push(serde_json::json!({ "start_ms": s, "end_ms": e }));
                    }
                }
            }
            for (s, e) in prior_windows {
                if seen.insert((s, e)) {
                    merged.push(serde_json::json!({ "start_ms": s, "end_ms": e }));
                }
            }
            search["consumed_windows"] = serde_json::Value::Array(merged);
        }
    }
    Ok(serde_json::to_string(&plan)?)
}

/// Distinguish an obsolete plan from temporarily blocked work (a missing file,
/// disabled root or library, or an active probe). Only the former may be dropped.
fn current(conn: &Connection, file: &str) -> Result<Option<Pending>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT u.job_id, lfu.media_id, lfu.season, f.file_revision, f.source_version,
            u.analysis_context_json, u.sampling_plan_json, u.overwrite_markers,
            r.enabled=1 AND f.presence_state='present' AND f.missing_at IS NULL AND f.publication_state='published'
            AND l.lifecycle_state='ready'
            AND (u.overwrite_markers!=0 OR (l.detect_intros=1 AND l.enable_fingerprint=1))
            AND NOT EXISTS(SELECT 1 FROM library_removals lr WHERE lr.library_id=f.library_id)
            AND NOT EXISTS(SELECT 1 FROM probe_job_units act
                WHERE act.file_id=f.file_id AND act.status IN ('queued','running')),
            u.reuse_fingerprint_cache
         FROM library_files f
         JOIN library_file_units lfu ON lfu.file_id=f.file_id AND lfu.media_id=f.media_id AND lfu.library_id=f.library_id
         JOIN libraries l ON l.library_id=f.library_id
         JOIN library_roots r ON r.root_id=f.root_id
         JOIN probe_job_units u ON u.rowid=(
             SELECT u2.rowid FROM probe_job_units u2
             JOIN probe_jobs j2 ON j2.id=u2.job_id
             WHERE u2.file_id=f.file_id AND u2.file_revision=f.file_revision AND u2.source_version=f.source_version
               AND NOT (j2.kind='media_probe' AND u2.force_fingerprint=0 AND u2.overwrite_markers=0)
             ORDER BY u2.rowid DESC LIMIT 1)
         WHERE f.file_id=?1 AND lfu.season>=0 AND lfu.episode>=0
           AND (SELECT COUNT(*) FROM library_file_units c WHERE c.file_id=f.file_id)=1
           AND u.stage='analysis' AND u.status IN ('succeeded','partial')
           AND u.analysis_context_json IS NOT NULL AND u.sampling_plan_json IS NOT NULL
           AND CASE WHEN json_valid(u.analysis_context_json) THEN
                json_extract(u.analysis_context_json,'$.marker_target_retired') IS NULL
                AND coalesce(json_extract(u.analysis_context_json,'$.media_id'),f.media_id)=f.media_id
                AND coalesce(json_extract(u.analysis_context_json,'$.season'),lfu.season)=lfu.season
               ELSE 0 END
           AND CASE WHEN json_valid(u.detection_outcome_json) THEN
                json_extract(u.detection_outcome_json,'$.status') IN ('uncertain','partial')
                AND coalesce(json_extract(u.detection_outcome_json,'$.source_revision'),f.file_revision)=f.file_revision
                AND coalesce(json_extract(u.detection_outcome_json,'$.source_version'),f.source_version)=f.source_version
               ELSE 0 END",
    )?;
    let mut rows = stmt.query([file])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let (Ok(media), Ok(season)) = (
        row.get::<_, String>(1)?.parse(),
        u32::try_from(row.get::<_, i64>(2)?),
    ) else {
        return Ok(None);
    };
    let Some(plan) = cleared_plan(&row.get::<_, String>(6)?)? else {
        return Ok(None);
    };
    Ok(Some(Pending {
        job: row.get(0)?,
        key: (media, season),
        revision: row.get(3)?,
        source: row.get(4)?,
        context: row.get(5)?,
        plan,
        overwrite: row.get(7)?,
        eligible: row.get(8)?,
        reuse_fingerprint_cache: row.get(9)?,
    }))
}

/// The current plan, not a possibly unrecovered cursor, owns the next capture.
pub(super) fn pending_owner(conn: &Connection, file: &str) -> Result<Option<String>, StoreError> {
    Ok(current(conn, file)?.map(|pending| pending.job))
}

pub(crate) fn forget(tx: &Connection, file: &str) -> Result<(), StoreError> {
    tx.prepare_cached("DELETE FROM reference_recovery_cursors WHERE kind='probe.deferred:'||?1")?
        .execute([file])?;
    Ok(())
}

/// Called inside the terminal transition, or when rechecking a page of recovered
/// plans. A cursor can never authorize work on another job or source version.
pub(crate) fn remember(tx: &Connection, file: &str, job: &str) -> Result<(), StoreError> {
    if current(tx, file)?.is_some_and(|p| p.job == job) {
        tx.execute(
            "INSERT INTO reference_recovery_cursors(kind,cursor) VALUES('probe.deferred:'||?1,?2)
             ON CONFLICT(kind) DO UPDATE SET cursor=excluded.cursor",
            params![file, job],
        )?;
    }
    Ok(())
}

/// A terminal owner may borrow its samples and share a scope with newer jobs
/// for other files. Keep its evidence until the capture is consumed or revoked.
pub(crate) fn protects_job(conn: &Connection, job: &str) -> Result<bool, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT file_id FROM probe_job_units u
         WHERE u.job_id=?1 AND u.stage='analysis' AND u.status IN ('succeeded','partial')
           AND u.sampling_plan_json IS NOT NULL
           AND (?2 OR EXISTS(SELECT 1 FROM reference_recovery_cursors
               WHERE kind='probe.deferred:'||u.file_id AND cursor=u.job_id))",
    )?;
    let rows = stmt.query_map(params![job, !recovery::complete(conn)?], |r| {
        r.get::<_, String>(0)
    })?;
    for file in rows {
        if current(conn, &file?)?.is_some_and(|p| p.job == job) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[derive(Default)]
struct Page {
    ready: Vec<(String, String, Season)>,
    obsolete: Vec<(String, String)>,
    next: Option<String>,
}

fn indexed_page(conn: &Connection, after: Option<&str>, limit: usize) -> Result<Page, StoreError> {
    // ':' and ';' are adjacent bytes under SQLite BINARY collation. The PK
    // range visits only these pointers, independent of ordinary probe history.
    let mut stmt = conn.prepare_cached(
        "SELECT substr(kind,length('probe.deferred:')+1),cursor FROM reference_recovery_cursors
         WHERE kind>'probe.deferred:'||?1 AND kind<'probe.deferred;' ORDER BY kind LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![after.unwrap_or_default(), limit], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut page = Page::default();
    let mut readiness = HashMap::new();
    for (index, row) in rows.enumerate() {
        let (file, job) = row?;
        if index + 1 == limit {
            page.next = Some(file.clone());
        }
        match current(conn, &file)? {
            Some(p) if p.job == job => {
                if p.eligible && ready(conn, p.key, &mut readiness)? {
                    page.ready.push((file, job, p.key));
                }
            }
            _ => page.obsolete.push((file, job)),
        }
    }
    Ok(page)
}

fn ready(
    conn: &Connection,
    key: Season,
    cache: &mut HashMap<Season, bool>,
) -> Result<bool, StoreError> {
    if let Some(ready) = cache.get(&key) {
        return Ok(*ready);
    }
    let ready = !has_pending_initial_season_captures_in_conn(conn, key.0, key.1)?;
    cache.insert(key, ready);
    Ok(ready)
}

impl Store {
    /// Poll at most 64 records, advancing even if all candidates are blocked.
    /// None wraps to the start on the next poll, not in the current call.
    pub fn requeue_deferred_season_page(
        &self,
        after: Option<&str>,
    ) -> Result<(Vec<Season>, Option<String>), StoreError> {
        let remaining = self.recover_deferred_page()?;
        let page = self.with_library_read(|db| indexed_page(db.library, after, remaining))?;
        let (woken, _) = self.apply_deferred_page(&page)?;
        Ok((woken, page.next))
    }

    /// Explicit sweep of the indexed work. The background loop uses a single page.
    pub fn requeue_all_ready_deferred_seasons(&self) -> Result<Vec<Season>, StoreError> {
        let mut cursor = None;
        let mut woken = Vec::new();
        loop {
            let (page, next) = self.requeue_deferred_season_page(cursor.as_deref())?;
            woken.extend(page);
            cursor = next;
            if cursor.is_none() {
                woken.sort_unstable_by_key(|(media, season)| (media.as_uuid(), *season));
                woken.dedup();
                return Ok(woken);
            }
        }
    }

    /// Single-season completion can wake siblings before a recovery sweep reaches
    /// them. Use the coverage index and the same guards as the idle reader.
    pub fn requeue_deferred_season_analysis(
        &self,
        media: domain::MediaId,
        season: u32,
    ) -> Result<usize, StoreError> {
        let page = self.with_library_read(|db| {
            let conn = db.library;
            let mut stmt = conn.prepare_cached(
                "SELECT file_id FROM library_file_units WHERE media_id=?1 AND season=?2 AND episode>=0
                 AND (?3 OR EXISTS(SELECT 1 FROM reference_recovery_cursors
                     WHERE kind='probe.deferred:'||library_file_units.file_id))",
            )?;
            let mut page = Page::default();
            let mut readiness = HashMap::new();
            let rows = stmt.query_map(
                params![media.to_string(), season, !recovery::complete(conn)?],
                |r| r.get::<_, String>(0),
            )?;
            for file in rows {
                let file = file?;
                if let Some(p) = current(conn, &file)?
                    && p.eligible
                    && p.key == (media, season)
                    && ready(conn, p.key, &mut readiness)?
                {
                    page.ready.push((file, p.job, p.key));
                }
            }
            Ok(page)
        })?;
        Ok(self.apply_deferred_page(&page)?.1)
    }

    fn apply_deferred_page(&self, page: &Page) -> Result<(Vec<Season>, usize), StoreError> {
        if page.ready.is_empty() && page.obsolete.is_empty() {
            return Ok((Vec::new(), 0));
        }
        self.with_library_write(|db| {
            let tx = crate::write_tx(db.library)?;
            let mut woken = Vec::new();
            let mut count = 0;
            let mut readiness = HashMap::new();
            for (file, job) in &page.obsolete {
                if !current(&tx, file)?.is_some_and(|p| p.job == *job) {
                    tx.execute(
                        "DELETE FROM reference_recovery_cursors
                        WHERE kind='probe.deferred:'||?1 AND cursor=?2",
                        params![file, job],
                    )?;
                }
            }
            for (file, job, key) in &page.ready {
                if let Some(p) = current(&tx, file)?
                    && p.eligible
                    && p.job == *job
                    && p.key == *key
                    && ready(&tx, *key, &mut readiness)?
                    && db.requeue_capture(&tx, file, p)?
                {
                    if !woken.contains(key) {
                        woken.push(*key);
                    }
                    count += 1;
                }
            }
            tx.commit()?;
            Ok((woken, count))
        })
    }
}

impl crate::LibraryConnection<'_> {
    fn requeue_capture(&self, tx: &Connection, file: &str, p: Pending) -> Result<bool, StoreError> {
        let job_id = uuid::Uuid::new_v4().to_string();
        let spec = crate::ProbeJobUnitSpec {
            ledger_id: file,
            kind: "tv",
            force_fingerprint: true,
            reuse_fingerprint_cache: p.reuse_fingerprint_cache,
            overwrite_markers: p.overwrite,
            reuse_media_info_cache: true,
        };
        if !self.create_probe_job(
            &job_id,
            "fingerprint_probe",
            &p.key.0.to_string(),
            Some(p.key.1),
            &format!("ledger:{file}"),
            &[spec],
        )? {
            return Ok(false);
        }
        let plan = inherit_prior_attempts(tx, &p.job, file, &p.plan)?;
        let changed = tx.execute(
            "UPDATE probe_job_units SET stage='analysis',analysis_context_json=?3,file_revision=?4,
                source_version=?5,sampling_plan_json=?6 WHERE job_id=?1 AND file_id=?2",
            params![job_id, file, p.context, p.revision, p.source, plan],
        )?;
        if changed != 1 {
            return Err(StoreError::Invalid(
                "deferred analysis lost reservation".into(),
            ));
        }
        Ok(true)
    }
}
