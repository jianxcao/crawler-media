//! Durable Library backfills and source-bound automatic fingerprint requests.
use domain::{FileCoverage, LedgerId, LibraryId};
use rusqlite::{OptionalExtension, params};

use crate::{FingerprintCancelScope, LibraryConnection, Store, StoreError};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoFingerprintObligation {
    pub ledger_id: LedgerId,
    token: String,
    file_revision: i64,
    source_version: String,
}

impl AutoFingerprintObligation {
    pub fn matches(&self, row: &FileCoverage) -> bool {
        self.ledger_id == row.file.file_id
            && self.file_revision == row.file.version.revision
            && self.source_version == row.file.version.source_version
    }
}

#[derive(Clone, Debug)]
pub struct AutoFingerprintBackfill {
    library_id: LibraryId,
    generation: String,
    config_revision: i64,
    pub after: Option<LedgerId>,
}

impl Store {
    pub fn auto_fingerprint_obligations(
        &self,
        now_ms: i64,
        after: Option<LedgerId>,
        limit: usize,
    ) -> Result<Vec<AutoFingerprintObligation>, StoreError> {
        self.with_library_read(|db| {
            let mut statement = db.library.prepare(
                "SELECT file_id,token,file_revision,source_version FROM auto_fingerprint_obligations
                 WHERE next_retry_at_ms<=?1 AND file_id>?2 ORDER BY file_id LIMIT ?3",
            )?;
            let after = after.map_or_else(String::new, |id| id.to_string());
            let rows =
                statement.query_map(params![now_ms, after, limit as i64], read_obligation)?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
    }

    pub fn due_auto_fingerprint_batch(
        &self,
        now_ms: i64,
        limit: usize,
    ) -> Result<Vec<AutoFingerprintObligation>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.with_library_read(|db| {
            let mut statement = db.library.prepare(
                "SELECT file_id,token,file_revision,source_version FROM auto_fingerprint_obligations
                 WHERE next_retry_at_ms<=?1 ORDER BY next_retry_at_ms ASC, file_id ASC LIMIT ?2",
            )?;
            let rows = statement.query_map(params![now_ms, limit as i64], read_obligation)?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
    }

    /// Retire exactly the observed request, or move it to a later dispatch round.
    pub fn settle_auto_fingerprint_obligation(
        &self,
        obligation: &AutoFingerprintObligation,
        retry_at_ms: Option<i64>,
    ) -> Result<bool, StoreError> {
        self.with_library_write(|db| {
            let id = obligation.ledger_id.to_string();
            let changed = match retry_at_ms {
                Some(due) => db.library.execute(
                    "UPDATE auto_fingerprint_obligations SET next_retry_at_ms=?3 WHERE file_id=?1 AND token=?2",
                    params![id, obligation.token, due],
                )?,
                None => db.library.execute(
                    "DELETE FROM auto_fingerprint_obligations WHERE file_id=?1 AND token=?2",
                    params![id, obligation.token],
                )?,
            };
            Ok(changed != 0)
        })
    }

    pub fn pending_auto_fingerprint_backfills(&self) -> Result<Vec<LibraryId>, StoreError> {
        self.with_library_read(|db| {
            let mut query = db
                .library
                .prepare("SELECT library_id FROM auto_fingerprint_backfills ORDER BY library_id")?;
            let ids = query.query_map([], |row| row.get::<_, String>(0))?;
            ids.map(|id| Ok(id?.parse()?)).collect()
        })
    }

    pub fn auto_fingerprint_backfill(
        &self,
        library_id: LibraryId,
    ) -> Result<Option<AutoFingerprintBackfill>, StoreError> {
        self.with_library_read(|db| {
            let pending = db
                .library
                .query_row(
                    "SELECT b.generation,l.config_revision,
                        CASE WHEN b.config_revision=l.config_revision THEN b.after_file_id END
                 FROM auto_fingerprint_backfills b JOIN libraries l USING(library_id)
                 WHERE b.library_id=?1",
                    [library_id.to_string()],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, Option<String>>(2)?,
                        ))
                    },
                )
                .optional()?;
            pending
                .map(|(generation, config_revision, after)| {
                    Ok(AutoFingerprintBackfill {
                        library_id,
                        generation,
                        config_revision,
                        after: after.map(|id| id.parse()).transpose()?,
                    })
                })
                .transpose()
        })
    }

    pub fn defer_auto_fingerprint_for_backfill(
        &self,
        row: &FileCoverage,
        backfill: &AutoFingerprintBackfill,
        now_ms: i64,
    ) -> Result<Option<AutoFingerprintObligation>, StoreError> {
        self.with_library_write(|db| {
            if row.file.library_id != backfill.library_id
                || !db.backfill_accepts_file(backfill, row.file.file_id)?
            {
                return Ok(None);
            }
            db.arm_auto_fingerprint(row, now_ms, false)
        })
    }

    pub fn advance_auto_fingerprint_backfill(
        &self,
        pending: &AutoFingerprintBackfill,
        after: Option<LedgerId>,
    ) -> Result<bool, StoreError> {
        self.with_library_write(|db| {
            let id = pending.library_id.to_string();
            let revision = pending.config_revision;
            let changed = match after {
                Some(last) => db.library.execute(
                    "UPDATE auto_fingerprint_backfills SET config_revision=?3,after_file_id=?4
                     WHERE library_id=?1 AND generation=?2
                       AND EXISTS(SELECT 1 FROM libraries l WHERE l.library_id=?1 AND l.config_revision=?3 AND l.lifecycle_state='ready')",
                    params![id, pending.generation, revision, last.to_string()],
                )?,
                None => db.library.execute(
                    "DELETE FROM auto_fingerprint_backfills WHERE library_id=?1 AND generation=?2
                       AND EXISTS(SELECT 1 FROM libraries l WHERE l.library_id=?1 AND l.config_revision=?3 AND l.lifecycle_state='ready')",
                    params![id, pending.generation, revision],
                )?,
            };
            Ok(changed != 0)
        })
    }
}

impl LibraryConnection<'_> {
    pub fn auto_fingerprint_obligation_current(
        &self,
        ob: &AutoFingerprintObligation,
    ) -> Result<bool, StoreError> {
        Ok(self.library.query_row(
            "SELECT EXISTS(SELECT 1 FROM auto_fingerprint_obligations WHERE file_id=?1 AND token=?2)",
            params![ob.ledger_id.to_string(), ob.token],
            |row| row.get(0),
        )?)
    }

    pub fn cancel_unit_and_rearm_auto_in_tx(
        &self,
        job_id: &str,
        row: &FileCoverage,
        reason: &str,
        retry_at_ms: i64,
        now_ms: i64,
    ) -> Result<(Option<crate::ProbeJob>, bool), StoreError> {
        let tx = crate::write_tx(self.library)?;
        let kind: Option<String> = tx
            .query_row(
                "SELECT kind FROM probe_jobs WHERE id=?1 AND status IN ('queued','running')",
                [job_id],
                |r| r.get(0),
            )
            .optional()?;
        if kind.as_deref() != Some("fingerprint_probe") {
            return Ok((None, false));
        }
        let file_id = row.file.file_id.to_string();
        let changed = tx.execute(
            "UPDATE probe_job_units
             SET status='cancelled', error=?3
             WHERE job_id=?1 AND file_id=?2
               AND status IN ('queued','running')
               AND overwrite_markers=0
               AND file_revision=?4
               AND source_version=?5
               AND (error IS NULL OR instr(error, ?6) <> 1)
               AND EXISTS (
                   SELECT 1 FROM library_files f
                   WHERE f.file_id=?2
                     AND f.file_revision=?4
                     AND f.source_version=?5
                     AND f.presence_state='present'
                     AND f.publication_state='published'
                     AND f.missing_at IS NULL
               )",
            params![
                job_id,
                file_id,
                reason,
                row.file.version.revision,
                row.file.version.source_version,
                crate::probe_tasks::FINGERPRINT_HANDOFF_CANCEL_PREFIX,
            ],
        )?;
        if changed != 1 {
            return Ok((None, false));
        }
        crate::probe_tasks::cancel_stage_state_for_unit(&tx, &file_id, job_id, reason, now_ms)?;
        crate::probe_analysis::transfer_reconciliation(&tx, job_id, &file_id)?;
        crate::probe_tasks::reconcile_counts_in_transaction(&tx, job_id)?;
        let counts: Option<(usize, usize, usize, usize, usize)> = tx
            .query_row(
                "SELECT total, completed, succeeded, failed, partial
                 FROM probe_jobs WHERE id=?1 AND status IN ('queued','running')",
                [job_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        if let Some((total, completed, succeeded, failed, partial)) = counts {
            let cancelled = completed.saturating_sub(succeeded + failed + partial);
            if let Some(terminal) = crate::probe_tasks::probe_job_terminal_status(
                "fingerprint_probe",
                total,
                completed,
                failed,
                partial,
                cancelled,
            ) {
                tx.execute(
                    "UPDATE probe_jobs
                     SET status=?2, finished_at_ms=COALESCE(finished_at_ms,?3),
                         error=COALESCE(error,?4)
                     WHERE id=?1 AND status IN ('queued','running')",
                    params![job_id, terminal, now_ms, reason],
                )?;
            }
        }
        let rearmed = arm_auto_fingerprint_on(&tx, row, retry_at_ms, true)?.is_some();
        tx.commit()?;
        let job = self.get_probe_job(job_id)?;
        Ok((job, rearmed))
    }

    pub fn defer_auto_fingerprint(
        &self,
        row: &FileCoverage,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        // Superseding a queued fingerprint renews the demand even when the
        // source has not changed. A previous dispatcher may still hold its token.
        self.arm_auto_fingerprint(row, now_ms, true).map(|_| ())
    }

    fn arm_auto_fingerprint(
        &self,
        row: &FileCoverage,
        now_ms: i64,
        renew: bool,
    ) -> Result<Option<AutoFingerprintObligation>, StoreError> {
        arm_auto_fingerprint_on(self.library, row, now_ms, renew)
    }

    fn backfill_accepts_file(
        &self,
        backfill: &AutoFingerprintBackfill,
        file_id: LedgerId,
    ) -> Result<bool, StoreError> {
        Ok(self.library.query_row(
            "SELECT EXISTS(SELECT 1 FROM auto_fingerprint_backfills b JOIN libraries l USING(library_id)
             WHERE b.library_id=?1 AND b.generation=?2 AND l.config_revision=?3
               AND NOT EXISTS (SELECT 1 FROM auto_fingerprint_backfill_exclusions c WHERE c.library_id=b.library_id AND c.file_id=?4))",
            params![backfill.library_id.to_string(), backfill.generation, backfill.config_revision, file_id.to_string()],
            |row| row.get(0),
        )?)
    }
}

pub(crate) fn arm_auto_fingerprint_on(
    conn: &rusqlite::Connection,
    row: &FileCoverage,
    now_ms: i64,
    renew: bool,
) -> Result<Option<AutoFingerprintObligation>, StoreError> {
    let file = &row.file;
    let id = file.file_id.to_string();
    conn.execute(
        "INSERT INTO auto_fingerprint_obligations (file_id, token, file_revision, source_version, next_retry_at_ms)
         SELECT f.file_id, ?8, f.file_revision, f.source_version, ?7
         FROM library_files f
         JOIN media m ON m.media_id=f.media_id
         JOIN libraries l ON l.library_id=f.library_id
         JOIN library_roots r ON r.root_id=f.root_id AND r.enabled=1
         WHERE f.file_id=?1 AND f.library_id=?2 AND f.root_id=?3 AND f.media_id=?4
           AND f.file_revision=?5 AND f.source_version=?6
           AND f.kind='tv' AND m.kind='tv' AND f.missing_at IS NULL
           AND f.presence_state='present' AND f.publication_state='published'
           AND (SELECT COUNT(*) FROM library_file_units lu WHERE lu.file_id=f.file_id)=1
           AND l.lifecycle_state='ready' AND l.detect_intros=1 AND l.enable_fingerprint=1
           AND NOT EXISTS (SELECT 1 FROM library_removals rm WHERE rm.library_id=f.library_id)
         ON CONFLICT(file_id) DO UPDATE SET token=excluded.token, file_revision=excluded.file_revision,
             source_version=excluded.source_version, next_retry_at_ms=excluded.next_retry_at_ms
         WHERE excluded.file_revision<>auto_fingerprint_obligations.file_revision
            OR excluded.source_version<>auto_fingerprint_obligations.source_version
            OR ?9",
        params![
            id,
            file.library_id.to_string(),
            file.root_id,
            file.media_id.to_string(),
            file.version.revision,
            file.version.source_version,
            now_ms,
            uuid::Uuid::new_v4().to_string(),
            renew
        ],
    )?;
    let wait = conn
        .query_row(
            "SELECT file_id,token,file_revision,source_version FROM auto_fingerprint_obligations
             WHERE file_id=?1 AND file_revision=?2 AND source_version=?3",
            params![id, file.version.revision, file.version.source_version],
            read_obligation,
        )
        .optional()?;
    Ok(wait)
}

fn read_obligation(row: &rusqlite::Row<'_>) -> rusqlite::Result<AutoFingerprintObligation> {
    let id: String = row.get(0)?;
    let ledger_id = id.parse().map_err(|_| rusqlite::Error::InvalidQuery)?;
    Ok(AutoFingerprintObligation {
        ledger_id,
        token: row.get(1)?,
        file_revision: row.get(2)?,
        source_version: row.get(3)?,
    })
}

pub(crate) fn cancel_auto_fingerprint_requests(
    conn: &rusqlite::Connection,
    scope: &FingerprintCancelScope,
) -> Result<Vec<String>, StoreError> {
    const MATCHING_FILES: &str = "SELECT f.file_id FROM library_files f
        WHERE (?1 IS NULL OR f.library_id=?1) AND (?2 IS NULL OR f.media_id=?2) AND (?3 IS NULL OR f.file_id=?3)
        AND (?4 IS NULL OR EXISTS (SELECT 1 FROM library_file_units u WHERE u.file_id=f.file_id
           AND (u.season=?4 OR (u.season=-1 AND ?4=1))))";
    let values = params![
        scope.library_id,
        scope.media_id,
        scope.file_id,
        scope.season
    ];
    if scope.media_id.is_none() && scope.file_id.is_none() && scope.season.is_none() {
        conn.execute(
            "DELETE FROM auto_fingerprint_backfills WHERE (?1 IS NULL OR library_id=?1)",
            [&scope.library_id],
        )?;
    } else {
        conn.execute(&format!("INSERT OR IGNORE INTO auto_fingerprint_backfill_exclusions(library_id,file_id)
            SELECT f.library_id,f.file_id FROM library_files f JOIN auto_fingerprint_backfills b USING(library_id)
            WHERE f.file_id IN ({MATCHING_FILES})"), values)?;
    }
    let mut statement = conn.prepare(&format!(
        "DELETE FROM auto_fingerprint_obligations
        WHERE file_id IN ({MATCHING_FILES}) RETURNING file_id"
    ))?;
    let cancelled = statement.query_map(values, |row| row.get(0))?;
    Ok(cancelled.collect::<Result<Vec<_>, _>>()?)
}
