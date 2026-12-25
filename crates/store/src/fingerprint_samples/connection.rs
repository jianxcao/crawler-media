//! SQL on one explicitly borrowed database connection.
use super::*;

impl crate::LibraryConnection<'_> {
    pub(crate) fn fingerprint_sample_read(
        &self,
        id: &str,
    ) -> Result<Option<FingerprintSampleRead>, StoreError> {
        use rusqlite::OptionalExtension;
        self.library.query_row("SELECT sample_id,file_id,source_version,capture_profile_key,kind,
            window_start_ms,window_end_ms,pcm_duration_ms,fingerprint_json,captured_job_id,captured_at_ms,metrics_json
            FROM fingerprint_samples WHERE sample_id=?1", [id], |row| Ok(FingerprintSampleRead {
                fingerprint_json: row.get(8)?,
                sample: StoredFingerprintSample {
                    sample_id: row.get(0)?, ledger_id: row.get(1)?, source_version: row.get(2)?,
                    capture_profile_key: row.get(3)?, kind: row.get(4)?, window_start_ms: row.get(5)?,
                    window_end_ms: row.get(6)?, pcm_duration_ms: row.get(7)?, fingerprint: vec![],
                    captured_job_id: row.get(9)?, captured_at_ms: row.get(10)?, metrics_json: row.get(11)?,
                },
            })).optional().map_err(Into::into)
    }
    pub fn find_covering_fingerprint_samples(
        &self,
        query: &FingerprintSampleQuery,
    ) -> Result<Vec<StoredFingerprintSample>, StoreError> {
        let mut sql = String::from(
            "SELECT sample_id, file_id, source_version, capture_profile_key, kind,
                    window_start_ms, window_end_ms, pcm_duration_ms, fingerprint_json,
                    captured_job_id, captured_at_ms, metrics_json
             FROM fingerprint_samples
             WHERE file_id = ?1
               AND source_version = ?2
               AND capture_profile_key = ?3
               AND kind = ?4
               AND window_start_ms <= ?5
               AND window_end_ms >= ?6",
        );

        if query.captured_job_id.is_some() {
            sql.push_str(" AND captured_job_id = ?7");
        }

        sql.push_str(" ORDER BY window_start_ms ASC, rowid DESC");

        let mut stmt = self.library.prepare(&sql)?;

        let mapper = |row: &rusqlite::Row<'_>| {
            let fp_str: String = row.get(8)?;
            let fingerprint: Vec<u32> = serde_json::from_str(&fp_str).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    8,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })?;
            Ok(StoredFingerprintSample {
                sample_id: row.get(0)?,
                ledger_id: row.get(1)?,
                source_version: row.get(2)?,
                capture_profile_key: row.get(3)?,
                kind: row.get(4)?,
                window_start_ms: row.get(5)?,
                window_end_ms: row.get(6)?,
                pcm_duration_ms: row.get(7)?,
                fingerprint,
                captured_job_id: row.get(9)?,
                captured_at_ms: row.get(10)?,
                metrics_json: row.get(11)?,
            })
        };

        let rows = if let Some(job_id) = &query.captured_job_id {
            stmt.query_map(
                params![
                    query.ledger_id,
                    query.source_version,
                    query.capture_profile_key,
                    query.kind,
                    query.window_start_ms,
                    query.window_end_ms,
                    job_id,
                ],
                mapper,
            )?
            .collect::<Result<Vec<_>, _>>()?
        } else {
            stmt.query_map(
                params![
                    query.ledger_id,
                    query.source_version,
                    query.capture_profile_key,
                    query.kind,
                    query.window_start_ms,
                    query.window_end_ms,
                ],
                mapper,
            )?
            .collect::<Result<Vec<_>, _>>()?
        };

        Ok(rows)
    }

    pub fn find_exact_fingerprint_sample_read(
        &self,
        ledger_id: &str,
        source_version: &str,
        capture_profile_key: &str,
        kind: &str,
        window_start_ms: i64,
        window_end_ms: i64,
    ) -> Result<Option<FingerprintSampleRead>, StoreError> {
        use rusqlite::OptionalExtension;
        self.library
            .query_row(
                "SELECT sample_id, file_id, source_version, capture_profile_key, kind,
                        window_start_ms, window_end_ms, pcm_duration_ms, fingerprint_json,
                        captured_job_id, captured_at_ms, metrics_json
                 FROM fingerprint_samples
                 WHERE file_id = ?1
                   AND source_version = ?2
                   AND capture_profile_key = ?3
                   AND kind = ?4
                   AND window_start_ms = ?5
                   AND window_end_ms = ?6",
                params![
                    ledger_id,
                    source_version,
                    capture_profile_key,
                    kind,
                    window_start_ms,
                    window_end_ms,
                ],
                |row| {
                    Ok(FingerprintSampleRead {
                        fingerprint_json: row.get(8)?,
                        sample: StoredFingerprintSample {
                            sample_id: row.get(0)?,
                            ledger_id: row.get(1)?,
                            source_version: row.get(2)?,
                            capture_profile_key: row.get(3)?,
                            kind: row.get(4)?,
                            window_start_ms: row.get(5)?,
                            window_end_ms: row.get(6)?,
                            pcm_duration_ms: row.get(7)?,
                            fingerprint: vec![],
                            captured_job_id: row.get(9)?,
                            captured_at_ms: row.get(10)?,
                            metrics_json: row.get(11)?,
                        },
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_cached_sample_if_current(
        &self,
        job_id: &str,
        expected_file: &domain::LibraryFile,
        selected_audio: Option<u32>,
        expected_source: &marker::CaptureSourceFacts,
        expected_cache: &crate::FingerprintCacheRead,
        sample: &StoredFingerprintSample,
        fingerprint_json: &str,
    ) -> Result<CachedSampleInsert, StoreError> {
        let tx = crate::write_tx(self.library)?;
        if let Some(reason) = verify_cached_sample_preconditions(
            self,
            &tx,
            job_id,
            expected_file,
            selected_audio,
            expected_source,
            expected_cache,
            &sample.ledger_id,
        )? {
            return Ok(reason);
        }
        let inserted = tx.execute(
            "INSERT INTO fingerprint_samples (
                 sample_id, file_id, source_version, capture_profile_key, kind, window_start_ms,
                 window_end_ms, pcm_duration_ms, fingerprint_json, captured_job_id, captured_at_ms, metrics_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(file_id, source_version, capture_profile_key, kind, window_start_ms, window_end_ms)
             DO NOTHING",
            params![
                sample.sample_id,
                sample.ledger_id,
                sample.source_version,
                sample.capture_profile_key,
                sample.kind,
                sample.window_start_ms,
                sample.window_end_ms,
                sample.pcm_duration_ms,
                fingerprint_json,
                sample.captured_job_id,
                sample.captured_at_ms,
                sample.metrics_json,
            ],
        )?;
        if inserted == 0 {
            return Ok(CachedSampleInsert::Conflict);
        }
        tx.commit()?;
        Ok(CachedSampleInsert::Inserted)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn replace_invalid_cached_sample_if_current(
        &self,
        job_id: &str,
        expected_file: &domain::LibraryFile,
        selected_audio: Option<u32>,
        expected_source: &marker::CaptureSourceFacts,
        expected_cache: &crate::FingerprintCacheRead,
        expected_existing: &FingerprintSampleRead,
        sample: &StoredFingerprintSample,
        fingerprint_json: &str,
    ) -> Result<CachedSampleInsert, StoreError> {
        let tx = crate::write_tx(self.library)?;
        if let Some(reason) = verify_cached_sample_preconditions(
            self,
            &tx,
            job_id,
            expected_file,
            selected_audio,
            expected_source,
            expected_cache,
            &sample.ledger_id,
        )? {
            return Ok(reason);
        }
        let prev = &expected_existing.sample;
        let updated = tx.execute(
            "UPDATE fingerprint_samples
             SET sample_id = ?1,
                 pcm_duration_ms = ?2,
                 fingerprint_json = ?3,
                 captured_job_id = ?4,
                 captured_at_ms = ?5,
                 metrics_json = ?6
             WHERE sample_id = ?7
               AND file_id = ?8
               AND source_version = ?9
               AND capture_profile_key = ?10
               AND kind = ?11
               AND window_start_ms = ?12
               AND window_end_ms = ?13
               AND pcm_duration_ms IS ?14
               AND fingerprint_json = ?15
               AND captured_job_id = ?16
               AND captured_at_ms = ?17
               AND metrics_json = ?18",
            params![
                sample.sample_id,
                sample.pcm_duration_ms,
                fingerprint_json,
                sample.captured_job_id,
                sample.captured_at_ms,
                sample.metrics_json,
                prev.sample_id,
                prev.ledger_id,
                prev.source_version,
                prev.capture_profile_key,
                prev.kind,
                prev.window_start_ms,
                prev.window_end_ms,
                prev.pcm_duration_ms,
                expected_existing.fingerprint_json,
                prev.captured_job_id,
                prev.captured_at_ms,
                prev.metrics_json,
            ],
        )?;
        if updated == 0 {
            return Ok(CachedSampleInsert::Conflict);
        }
        tx.commit()?;
        Ok(CachedSampleInsert::Inserted)
    }
}

#[allow(clippy::too_many_arguments)]
fn verify_cached_sample_preconditions(
    conn: &crate::LibraryConnection<'_>,
    tx: &rusqlite::Connection,
    job_id: &str,
    expected_file: &domain::LibraryFile,
    selected_audio: Option<u32>,
    expected_source: &marker::CaptureSourceFacts,
    expected_cache: &crate::FingerprintCacheRead,
    ledger_id: &str,
) -> Result<Option<CachedSampleInsert>, StoreError> {
    let active_unit: bool = tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM probe_job_units u
             JOIN probe_jobs j ON j.id = u.job_id
             WHERE u.job_id = ?1 AND u.file_id = ?2
               AND u.stage = 'fingerprint'
               AND u.status IN ('queued', 'running')
               AND j.status IN ('queued', 'running')
         )",
        params![job_id, ledger_id],
        |row| row.get(0),
    )?;
    if !active_unit {
        return Ok(Some(CachedSampleInsert::SourceChanged));
    }
    let path_str = expected_file.path.to_string_lossy();
    let file_current: bool = tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM library_files
             WHERE file_id = ?1 AND path_key = norm_path_key(?2)
               AND file_revision = ?3 AND source_version = ?4
               AND presence_state = 'present' AND publication_state = 'published'
         )",
        params![
            ledger_id,
            path_str.as_ref(),
            expected_file.version.revision,
            expected_file.version.source_version,
        ],
        |row| row.get(0),
    )?;
    if !file_current {
        return Ok(Some(CachedSampleInsert::SourceChanged));
    }
    let meta_version = conn.get_media_info_cache_version(ledger_id)?;
    let current_source = match meta_version {
        Some(v) if v.source_version == expected_file.version.source_version => {
            match conn.get_file_meta(ledger_id)? {
                Some(tracks) => library::capture_source(&tracks, selected_audio).ok(),
                None => None,
            }
        }
        _ => None,
    };
    if current_source.as_ref() != Some(expected_source) {
        return Ok(Some(CachedSampleInsert::SourceChanged));
    }
    let cache_current: bool = tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM fingerprint_cache
             WHERE file_id = ?1
               AND cache_key = ?2
               AND algorithm_version = ?3
               AND sample_duration_secs = ?4
               AND media_duration_ms IS ?5
               AND intro_json = ?6
               AND outro_json IS ?7
               AND captured_at_ms = ?8
         )",
        params![
            ledger_id,
            expected_cache.cache_key,
            expected_cache.algorithm_version,
            expected_cache.sample_duration_secs,
            expected_cache.media_duration_ms,
            expected_cache.intro_json,
            expected_cache.outro_json,
            expected_cache.captured_at_ms,
        ],
        |row| row.get(0),
    )?;
    if !cache_current {
        return Ok(Some(CachedSampleInsert::CacheChanged));
    }
    Ok(None)
}
