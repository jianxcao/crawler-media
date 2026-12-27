//! SQL on one explicitly borrowed database connection.
use super::*;

fn apply_scan_batch_reducers(
    tx: &rusqlite::Connection,
    affected: HashMap<(String, MediaId), BatchChange>,
) -> Result<(), StoreError> {
    for ((library_id, media_id), change) in affected {
        let library_id = library_id.parse::<LibraryId>()?;
        if let Some(file_id) = change.file_id {
            let after = read_file_summary_facts(tx, &file_id)?
                .ok_or_else(|| StoreError::Missing(format!("file {file_id}")))?;
            reduce_library_media_incremental(
                tx,
                library_id,
                media_id,
                &ChangedFile {
                    before: None,
                    before_units: &[],
                    after: &after,
                    after_units: &change.units,
                },
            )?;
        } else {
            reduce_library_media(tx, library_id, media_id)?;
        }
    }
    Ok(())
}

impl crate::LibraryConnection<'_> {
    pub fn insert_scanned_files(
        &self,
        rows: &[ScannedLedger],
        now_ms: i64,
    ) -> Result<(), StoreError> {
        if rows.len() > MAX_SCAN_BATCH {
            return Err(StoreError::Invalid(format!(
                "exceeded {MAX_SCAN_BATCH} files per scan batch"
            )));
        }
        let contexts = rows
            .iter()
            .map(|row| {
                self.scan_write_context(
                    Path::new(&row.path),
                    media_kind(self.library, row.media_id)?,
                )
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        self.insert_scanned_files_in_contexts(rows, &contexts, now_ms)
    }

    pub fn insert_scanned_files_in_contexts(
        &self,
        rows: &[ScannedLedger],
        contexts: &[crate::ScanWriteContext],
        now_ms: i64,
    ) -> Result<(), StoreError> {
        self.insert_scanned_files_in_contexts_with_outbox(rows, contexts, now_ms, &[])?;
        Ok(())
    }

    pub fn insert_scanned_files_in_contexts_with_outbox(
        &self,
        rows: &[ScannedLedger],
        contexts: &[crate::ScanWriteContext],
        now_ms: i64,
        outbox: &[(LedgerId, crate::plugin_events::EmitOutboxEventInput)],
    ) -> Result<Vec<LedgerId>, StoreError> {
        self.record_scanned_files(rows, contexts, now_ms, outbox, None)
    }

    pub(super) fn record_scanned_files(
        &self,
        rows: &[ScannedLedger],
        contexts: &[crate::ScanWriteContext],
        now_ms: i64,
        outbox: &[(LedgerId, crate::plugin_events::EmitOutboxEventInput)],
        watch_proofs: Option<&[Option<WatchIntakeProof>]>,
    ) -> Result<Vec<LedgerId>, StoreError> {
        if rows.len() != contexts.len() {
            return Err(StoreError::Invalid(
                "scan context count does not match files".into(),
            ));
        }
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        if rows.len() > MAX_SCAN_BATCH {
            return Err(StoreError::Invalid(format!(
                "exceeded {MAX_SCAN_BATCH} files per scan batch"
            )));
        }
        let tx = crate::write_tx(self.library)?;
        let mut affected: HashMap<(String, MediaId), BatchChange> = HashMap::new();
        let mut published_ids: Vec<LedgerId> = Vec::with_capacity(rows.len());
        let mut published_set: std::collections::HashSet<LedgerId> =
            std::collections::HashSet::with_capacity(rows.len());
        for (i, (scanned, context)) in rows.iter().zip(contexts).enumerate() {
            let kind = media_kind(&tx, scanned.media_id)?;
            context.validate(&tx, Path::new(&scanned.path), kind)?;
            let path_key = crate::path_key::canonical_recorded_key(&tx, &scanned.path);
            if crate::library_write::rename_guard::path_key_claimed_by_active_rename(
                &tx, &path_key, None,
            )? {
                return Err(StoreError::Protected(format!(
                    "path {} is claimed by an active rename",
                    scanned.path
                )));
            }
            let watch_proof = watch_proofs.and_then(|proofs| proofs[i].as_ref());
            if crate::library_write::strm_transition::scan_guard::path_reserved_from_scan(
                &tx,
                &scanned.path,
            )? {
                if watch_proof.is_some() {
                    return Err(StoreError::Protected(format!(
                        "path {} is reserved by a deletion or STRM transition",
                        scanned.path
                    )));
                }
                tracing::debug!(
                    path = %scanned.path,
                    "跳过由持久删除意图或未完成 STRM 转换保留的扫描路径"
                );
                continue;
            }
            let library_id = context.library_id.to_string();
            ensure_media_writable(&tx, scanned.media_id)?;
            let mut file = scanned_file(scanned, context);
            if let Some(proof) = watch_proof {
                super::watch::finalize_pending_watch(&tx, &mut file, proof)?;
            } else {
                insert_file_row(&tx, &file)?;
            }
            let units = if kind == MediaKind::Video {
                vec![UnitKey::WHOLE]
            } else {
                scanned.units.clone()
            };
            sync_coverage(&tx, &file, &units)?;
            let target = crate::metadata::nfo_input::NfoInputTarget::from_file(&file)
                .with_canonical_path(&tx);
            if !crate::metadata::nfo_input::record_nfo_observations(
                &tx,
                &target,
                &scanned.observations,
            )? {
                return Err(StoreError::Protected(format!(
                    "stale NFO observation for {}",
                    scanned.path
                )));
            }
            enqueue_probe(&tx, file.file_id, now_ms)?;
            published_ids.push(file.file_id);
            published_set.insert(file.file_id);
            let change = affected.entry((library_id, scanned.media_id)).or_default();
            change.count += 1;
            if change.count == 1 {
                change.file_id = Some(file.file_id.to_string());
                change.units = units
                    .iter()
                    .map(|unit| (unit.season, unit.episode))
                    .collect();
            } else {
                change.file_id = None;
                change.units.clear();
            }
        }
        if published_ids.is_empty() {
            return Ok(published_ids);
        }
        apply_scan_batch_reducers(&tx, affected)?;
        for (file_id, ev) in outbox {
            if published_set.contains(file_id) {
                crate::plugin_events::emit_outbox_event_in_tx(&tx, ev)?;
            }
        }
        tx.commit()?;
        Ok(published_ids)
    }

    pub fn scan_probe_obligations(
        &self,
        limit: usize,
    ) -> Result<Vec<ScanProbeObligation>, StoreError> {
        self.scan_probe_obligations_with_vm_steps(limit)
            .map(|(obligations, _)| obligations)
    }

    pub fn scan_probe_obligations_with_vm_steps(
        &self,
        limit: usize,
    ) -> Result<(Vec<ScanProbeObligation>, i64), StoreError> {
        let limit = limit.clamp(1, 100);
        let mut stmt = self.library.prepare(
            "SELECT file_id, created_at_ms, reason, fingerprint_cancelled FROM file_probe_obligations
             ORDER BY created_at_ms ASC, file_id ASC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit], map_obligation)?;
        let obligations = rows.collect::<Result<Vec<_>, _>>()?;
        let vm_steps = i64::from(stmt.get_status(rusqlite::StatementStatus::VmStep));
        Ok((obligations, vm_steps))
    }

    pub fn scan_probe_obligations_after(
        &self,
        after: Option<(i64, LedgerId)>,
        limit: usize,
    ) -> Result<Vec<ScanProbeObligation>, StoreError> {
        self.scan_probe_obligations_after_with_vm_steps(after, limit)
            .map(|(obligations, _)| obligations)
    }

    pub fn scan_probe_obligations_after_with_vm_steps(
        &self,
        after: Option<(i64, LedgerId)>,
        limit: usize,
    ) -> Result<(Vec<ScanProbeObligation>, i64), StoreError> {
        let Some((after_ms, after_id)) = after else {
            return self.scan_probe_obligations_with_vm_steps(limit);
        };
        let limit = limit.clamp(1, 100);
        let mut stmt = self.library.prepare(
            "SELECT file_id, created_at_ms, reason, fingerprint_cancelled FROM file_probe_obligations
             WHERE (created_at_ms, file_id) > (?1, ?2)
             ORDER BY created_at_ms ASC, file_id ASC LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![after_ms, after_id.to_string(), limit],
            map_obligation,
        )?;
        let obligations = rows.collect::<Result<Vec<_>, _>>()?;
        let vm_steps = i64::from(stmt.get_status(rusqlite::StatementStatus::VmStep));
        Ok((obligations, vm_steps))
    }

    pub fn scan_probe_obligation_allows_fingerprint(
        &self,
        obligation: &ScanProbeObligation,
    ) -> Result<bool, StoreError> {
        self.library
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM file_probe_obligations
                 WHERE file_id = ?1 AND created_at_ms = ?2 AND reason = ?3
                   AND fingerprint_cancelled = 0)",
                params![
                    obligation.ledger_id.to_string(),
                    obligation.created_at_ms,
                    obligation.reason,
                ],
                |row| row.get(0),
            )
            .map_err(Into::into)
    }

    pub fn discard_scan_probe_obligation_if_source_unavailable(
        &self,
        obligation: &ScanProbeObligation,
    ) -> Result<bool, StoreError> {
        let changed = self.library.execute(
            "DELETE FROM file_probe_obligations
             WHERE file_id = ?1 AND created_at_ms = ?2 AND reason = ?3
               AND fingerprint_cancelled = ?4
               AND NOT EXISTS (SELECT 1 FROM library_files f
                               WHERE f.file_id = ?1 AND f.missing_at IS NULL)",
            params![
                obligation.ledger_id.to_string(),
                obligation.created_at_ms,
                obligation.reason,
                i64::from(obligation.fingerprint_cancelled),
            ],
        )?;
        Ok(changed > 0)
    }

    pub fn ack_scan_probe_obligation_if_current(
        &self,
        obligation: &ScanProbeObligation,
    ) -> Result<bool, StoreError> {
        let changed = self.library.execute(
            "DELETE FROM file_probe_obligations
             WHERE file_id = ?1 AND created_at_ms = ?2 AND reason = ?3
               AND fingerprint_cancelled = ?4
               AND EXISTS (SELECT 1 FROM library_files f
                           WHERE f.file_id = ?1 AND f.missing_at IS NULL)",
            params![
                obligation.ledger_id.to_string(),
                obligation.created_at_ms,
                obligation.reason,
                i64::from(obligation.fingerprint_cancelled),
            ],
        )?;
        Ok(changed > 0)
    }

    pub fn ack_scan_probe_obligation_for_work(
        &self,
        obligation: &ScanProbeObligation,
        job_id: Option<&str>,
        fingerprint: ScanProbeFingerprint,
    ) -> Result<bool, StoreError> {
        let cancelled = fingerprint == ScanProbeFingerprint::Cancelled;
        if cancelled != obligation.fingerprint_cancelled {
            return Ok(false);
        }
        let tx = crate::write_tx(self.library)?;
        let file_id = obligation.ledger_id.to_string();
        let changed = tx.execute(
            "DELETE FROM file_probe_obligations
             WHERE file_id = ?1 AND created_at_ms = ?2 AND reason = ?3
               AND fingerprint_cancelled = ?7
               AND EXISTS (
                   SELECT 1 FROM probe_job_units u
                   JOIN probe_jobs j ON j.id = u.job_id
                   JOIN library_files f ON f.file_id = u.file_id
                   JOIN libraries l ON l.library_id = f.library_id
                   WHERE u.file_id = ?1 AND f.missing_at IS NULL
                     AND u.file_revision = f.file_revision AND u.source_version = f.source_version
                     AND json_extract(u.analysis_context_json, '$.marker_target_retired') IS NULL
                     AND j.media_id = f.media_id
                     AND (?7 <> 0 OR (f.kind = 'tv' AND l.detect_intros <> 0 AND l.enable_fingerprint <> 0
                          AND (SELECT COUNT(*) FROM library_file_units lu
                               WHERE lu.file_id = f.file_id) = 1) = ?5)
                     AND (?6 = 0 OR u.stage IN ('fingerprint', 'analysis') OR (
                         u.stage = 'metadata' AND u.status IN ('queued', 'running')
                         AND (u.force_fingerprint <> 0 OR j.kind IN ('marker_refresh', 'fingerprint_probe'))
                     ))
                     AND (
                         (?4 IS NOT NULL AND u.job_id = ?4
                          AND u.status IN ('queued', 'running', 'succeeded', 'failed', 'partial')
                          AND j.status IN ('queued', 'running', 'succeeded', 'failed', 'partial'))
                         OR (?4 IS NULL AND u.status IN ('queued', 'running')
                             AND j.status IN ('queued', 'running'))
                     )
               )",
            params![
                file_id,
                obligation.created_at_ms,
                obligation.reason,
                job_id,
                matches!(
                    fingerprint,
                    ScanProbeFingerprint::AlreadyCovered | ScanProbeFingerprint::Required
                ),
                fingerprint == ScanProbeFingerprint::Required,
                i64::from(obligation.fingerprint_cancelled),
            ],
        )?;
        if changed > 0 {
            crate::probe_tasks::record_scan_metadata_ack(&tx, &file_id, job_id)?;
        }
        tx.commit()?;
        Ok(changed > 0)
    }

    pub fn missing_source_probe_unit_refs(
        &self,
        limit: usize,
    ) -> Result<Vec<(String, String)>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut statement = self.library.prepare(
            "SELECT u.job_id, u.file_id
             FROM probe_job_units u
             JOIN probe_jobs j ON j.id = u.job_id
             JOIN library_files f ON f.file_id = u.file_id
             WHERE u.status IN ('queued', 'running')
               AND j.status IN ('queued', 'running')
               AND f.missing_at IS NOT NULL
             ORDER BY u.file_id LIMIT ?1",
        )?;
        let rows = statement.query_map([limit as i64], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }
}

fn map_obligation(row: &rusqlite::Row<'_>) -> rusqlite::Result<ScanProbeObligation> {
    let id: String = row.get(0)?;
    Ok(ScanProbeObligation {
        ledger_id: LedgerId::from_str(&id)
            .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, 0))?,
        created_at_ms: row.get(1)?,
        reason: row.get(2)?,
        fingerprint_cancelled: row.get::<_, i64>(3)? != 0,
    })
}
