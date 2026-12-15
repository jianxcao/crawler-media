//! Batched per-season / per-movie marker diagnostics queries using bounded file-ID chunks.
use std::collections::{HashMap, HashSet};

use rusqlite::ToSql;

use super::{ProbeJobUnit, Store, StoreError};

/// Maximum number of files queried per SQL `IN (...)` chunk.
pub const DIAGNOSTICS_BATCH_CHUNK: usize = 128;

/// One visible file selected for marker diagnostics projection.
#[derive(Clone, Debug)]
pub struct MarkerDiagnosticTarget {
    pub file_id: domain::LedgerId,
    pub version: domain::FileVersion,
    /// `Some(unit)` for single-unit files eligible for markers; `None` for multi-unit files.
    pub unit: Option<domain::UnitKey>,
}

/// Pre-fetched durations, markers, and latest qualifying probe units for a batch of files.
#[derive(Clone, Debug, Default)]
pub struct BatchMarkerDiagnostics {
    pub cached_durations_ms: HashMap<domain::LedgerId, i64>,
    pub markers: HashMap<(domain::LedgerId, domain::UnitKey), crate::StoredFileMarker>,
    pub latest_units: HashMap<domain::LedgerId, ProbeJobUnit>,
}

impl Store {
    /// Load cached durations, unit markers, and latest qualifying probe units for `targets`
    /// in bounded SQL batches over the current Library read snapshot.
    pub fn batch_marker_diagnostics(
        &self,
        targets: &[MarkerDiagnosticTarget],
    ) -> Result<BatchMarkerDiagnostics, StoreError> {
        self.with_library_read(|db| db.batch_marker_diagnostics(targets))
    }
}

fn placeholders(start: usize, count: usize) -> String {
    let mut out = String::with_capacity(count * 4);
    for idx in 0..count {
        if idx > 0 {
            out.push(',');
        }
        out.push('?');
        out.push_str(&(start + idx).to_string());
    }
    out
}

fn tuple_placeholders(count: usize) -> String {
    let mut out = String::with_capacity(count * 12);
    for idx in 0..count {
        if idx > 0 {
            out.push(',');
        }
        let base = idx * 3 + 1;
        out.push('(');
        out.push('?');
        out.push_str(&base.to_string());
        out.push(',');
        out.push('?');
        out.push_str(&(base + 1).to_string());
        out.push(',');
        out.push('?');
        out.push_str(&(base + 2).to_string());
        out.push(')');
    }
    out
}

impl crate::LibraryConnection<'_> {
    pub fn batch_marker_diagnostics(
        &self,
        targets: &[MarkerDiagnosticTarget],
    ) -> Result<BatchMarkerDiagnostics, StoreError> {
        let mut out = BatchMarkerDiagnostics::default();
        if targets.is_empty() {
            return Ok(out);
        }
        for chunk in targets.chunks(DIAGNOSTICS_BATCH_CHUNK) {
            self.load_cached_durations_chunk(chunk, &mut out.cached_durations_ms)?;
            self.load_markers_chunk(chunk, &mut out.markers)?;
            self.load_latest_probe_units_chunk(chunk, &mut out.latest_units)?;
        }
        Ok(out)
    }

    fn load_cached_durations_chunk(
        &self,
        chunk: &[MarkerDiagnosticTarget],
        out: &mut HashMap<domain::LedgerId, i64>,
    ) -> Result<(), StoreError> {
        let mut seen = HashSet::with_capacity(chunk.len());
        let mut expected_by_id: HashMap<String, (domain::LedgerId, &str)> =
            HashMap::with_capacity(chunk.len());
        let mut id_strings = Vec::with_capacity(chunk.len());
        for t in chunk {
            let fid_str = t.file_id.to_string();
            if seen.insert(fid_str.clone()) {
                expected_by_id.insert(fid_str.clone(), (t.file_id, &t.version.source_version));
                id_strings.push(fid_str);
            }
        }
        let ph = placeholders(2, id_strings.len());
        let sql = format!(
            "SELECT file_id, source_version, format_duration_ms
             FROM file_details
             WHERE file_id IN ({ph})
               AND tracks_version >= ?1
               AND video_json IS NOT NULL
               AND source_version IS NOT NULL
               AND format_duration_ms IS NOT NULL
               AND format_duration_ms > 0"
        );
        let tracks_ver = crate::library::CURRENT_TRACKS_VERSION;
        let mut param_refs: Vec<&dyn ToSql> = Vec::with_capacity(id_strings.len() + 1);
        param_refs.push(&tracks_ver);
        for id in &id_strings {
            param_refs.push(id);
        }
        let mut stmt = self.library.prepare(&sql)?;
        let rows = stmt.query_map(param_refs.as_slice(), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (fid_str, source_version, duration_ms) = row?;
            if let Some(&(file_id, expected_sv)) = expected_by_id.get(&fid_str)
                && source_version == expected_sv
            {
                out.insert(file_id, duration_ms);
            }
        }
        Ok(())
    }

    fn load_markers_chunk(
        &self,
        chunk: &[MarkerDiagnosticTarget],
        out: &mut HashMap<(domain::LedgerId, domain::UnitKey), crate::StoredFileMarker>,
    ) -> Result<(), StoreError> {
        let mut wanted_units: HashMap<String, Vec<(domain::LedgerId, domain::UnitKey)>> =
            HashMap::new();
        let mut id_strings = Vec::new();
        for t in chunk {
            let Some(unit) = t.unit else {
                continue;
            };
            let fid_str = t.file_id.to_string();
            let entry = wanted_units.entry(fid_str.clone()).or_default();
            if entry.is_empty() {
                id_strings.push(fid_str);
            }
            if !entry.iter().any(|(_, u)| *u == unit) {
                entry.push((t.file_id, unit));
            }
        }
        if id_strings.is_empty() {
            return Ok(());
        }
        let ph = placeholders(1, id_strings.len());
        let sql = format!(
            "SELECT m.file_id, m.season, m.episode, m.file_revision, m.source_version,
                    m.intro_start_ms, m.intro_end_ms, m.outro_start_ms, m.outro_end_ms,
                    m.source, m.locked, m.updated_at
             FROM file_markers m
             JOIN library_files f ON f.file_id = m.file_id
               AND f.file_revision = m.file_revision
               AND f.source_version = m.source_version
             JOIN library_file_units u ON u.file_id = m.file_id
               AND u.season = m.season
               AND u.episode = m.episode
             WHERE m.file_id IN ({ph})"
        );
        let param_refs: Vec<&dyn ToSql> = id_strings.iter().map(|s| s as &dyn ToSql).collect();
        let mut stmt = self.library.prepare(&sql)?;
        let rows = stmt.query_map(param_refs.as_slice(), |r| {
            Ok((
                r.get::<_, String>(0)?,
                domain::UnitKey::new(r.get(1)?, r.get(2)?),
                domain::FileVersion {
                    revision: r.get(3)?,
                    source_version: r.get(4)?,
                },
                r.get::<_, Option<i64>>(5)?,
                r.get::<_, Option<i64>>(6)?,
                r.get::<_, Option<i64>>(7)?,
                r.get::<_, Option<i64>>(8)?,
                r.get::<_, String>(9)?,
                r.get::<_, bool>(10)?,
                r.get::<_, i64>(11)?,
            ))
        })?;
        for row in rows {
            let (
                fid_str,
                unit,
                version,
                intro_start_ms,
                intro_end_ms,
                outro_start_ms,
                outro_end_ms,
                source,
                locked,
                updated_at,
            ) = row?;
            if let Some(targets_for_file) = wanted_units.get(&fid_str)
                && let Some(&(file_id, matched_unit)) =
                    targets_for_file.iter().find(|(_, u)| *u == unit)
            {
                out.insert(
                    (file_id, matched_unit),
                    crate::StoredFileMarker {
                        file_id,
                        unit: matched_unit,
                        version,
                        intro_start_ms,
                        intro_end_ms,
                        outro_start_ms,
                        outro_end_ms,
                        source,
                        locked,
                        updated_at,
                    },
                );
            }
        }
        Ok(())
    }

    fn load_latest_probe_units_chunk(
        &self,
        chunk: &[MarkerDiagnosticTarget],
        out: &mut HashMap<domain::LedgerId, ProbeJobUnit>,
    ) -> Result<(), StoreError> {
        let mut seen = HashSet::with_capacity(chunk.len());
        let mut id_by_str: HashMap<String, domain::LedgerId> = HashMap::with_capacity(chunk.len());
        let mut bound: Vec<(String, i64, &str)> = Vec::with_capacity(chunk.len());
        for t in chunk {
            let fid_str = t.file_id.to_string();
            if seen.insert(fid_str.clone()) {
                id_by_str.insert(fid_str.clone(), t.file_id);
                bound.push((
                    fid_str,
                    t.version.revision,
                    t.version.source_version.as_str(),
                ));
            }
        }
        if bound.is_empty() {
            return Ok(());
        }
        let values = tuple_placeholders(bound.len());
        // Assignment retirement seals the entire older prefix for a
        // file/version. Check the selected row rather than walking through
        // that prefix when there has not yet been a new detection.
        let sql = format!(
            "WITH targets(file_id, file_revision, source_version) AS (VALUES {values}),
             selected(unit_rowid) AS (
                 SELECT COALESCE(
                     (
                         SELECT u.rowid
                         FROM probe_job_units u
                         JOIN probe_jobs j ON j.id = u.job_id
                         WHERE u.file_id = t.file_id
                           AND u.status IN ('queued', 'running')
                           AND +u.file_revision = t.file_revision
                           AND +u.source_version = t.source_version
                           AND (
                               u.detection_outcome_json IS NULL
                               OR NOT json_valid(u.detection_outcome_json)
                               OR (
                                   (json_extract(u.detection_outcome_json, '$.source_revision') IS NULL
                                    OR json_extract(u.detection_outcome_json, '$.source_revision') = t.file_revision)
                                   AND (json_extract(u.detection_outcome_json, '$.source_version') IS NULL
                                        OR json_extract(u.detection_outcome_json, '$.source_version') = t.source_version)
                               )
                           )
                           AND (
                               j.kind IN ('marker_refresh', 'fingerprint_probe')
                               OR u.stage IN ('fingerprint', 'analysis')
                               OR u.force_fingerprint != 0
                               OR (
                                   u.detection_outcome_json IS NOT NULL
                                   AND json_valid(u.detection_outcome_json)
                                   AND json_extract(u.detection_outcome_json, '$.source_revision') = t.file_revision
                                   AND json_extract(u.detection_outcome_json, '$.source_version') = t.source_version
                               )
                           )
                         ORDER BY u.rowid DESC
                         LIMIT 1
                     ),
                     (
                         SELECT u.rowid
                         FROM probe_job_units u
                         JOIN probe_jobs j ON j.id = u.job_id
                         WHERE u.file_id = t.file_id
                           AND u.file_revision = t.file_revision
                           AND u.source_version = t.source_version
                           AND (
                               u.detection_outcome_json IS NULL
                               OR NOT json_valid(u.detection_outcome_json)
                               OR (
                                   (json_extract(u.detection_outcome_json, '$.source_revision') IS NULL
                                    OR json_extract(u.detection_outcome_json, '$.source_revision') = t.file_revision)
                                   AND (json_extract(u.detection_outcome_json, '$.source_version') IS NULL
                                        OR json_extract(u.detection_outcome_json, '$.source_version') = t.source_version)
                               )
                           )
                           AND (
                               j.kind IN ('marker_refresh', 'fingerprint_probe')
                               OR u.stage IN ('fingerprint', 'analysis')
                               OR (u.status IN ('queued', 'running') AND u.force_fingerprint != 0)
                               OR (u.force_fingerprint != 0 AND u.overwrite_markers != 0)
                               OR (
                                   u.detection_outcome_json IS NOT NULL
                                   AND json_valid(u.detection_outcome_json)
                                   AND json_extract(u.detection_outcome_json, '$.source_revision') = t.file_revision
                                   AND json_extract(u.detection_outcome_json, '$.source_version') = t.source_version
                               )
                           )
                         ORDER BY u.rowid DESC
                         LIMIT 1
                     )
                 )
                 FROM targets t
             )
             SELECT u.job_id, u.file_id, u.kind, u.force_fingerprint,
                    u.reuse_fingerprint_cache, u.overwrite_markers, u.status, u.error,
                    u.sampling_plan_json, u.detection_outcome_json, u.reuse_media_info_cache,
                    u.stage
             FROM selected s
             JOIN probe_job_units u ON u.rowid = s.unit_rowid
             WHERE json_extract(u.analysis_context_json, '$.marker_target_retired') IS NULL"
        );
        let mut param_refs: Vec<&dyn ToSql> = Vec::with_capacity(bound.len() * 3);
        for (fid, rev, sv) in &bound {
            param_refs.push(fid);
            param_refs.push(rev);
            param_refs.push(sv);
        }
        let mut stmt = self.library.prepare(&sql)?;
        let rows = stmt.query_map(
            param_refs.as_slice(),
            super::fingerprint_control::map_probe_unit_row,
        )?;
        for row in rows {
            let unit = row?;
            if let Some(&file_id) = id_by_str.get(&unit.ledger_id) {
                out.insert(file_id, unit);
            }
        }
        Ok(())
    }
}
