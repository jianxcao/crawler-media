use rusqlite::params;

use super::{
    CancelTarget, FINGERPRINT_HANDOFF_CANCEL_PREFIX, FingerprintCancelScope, StoreError,
    scope_matches_unit,
};

pub(super) fn select_fingerprint_targets(
    tx: &rusqlite::Connection,
    scope: &FingerprintCancelScope,
) -> Result<Vec<CancelTarget>, StoreError> {
    let mut stmt = tx.prepare(
        "SELECT u.job_id, u.file_id, u.stage, u.status, j.kind, f.library_id, f.media_id,
                j.season, u.force_fingerprint, u.overwrite_markers
         FROM probe_job_units u
         JOIN probe_jobs j ON j.id = u.job_id
         JOIN library_files f ON f.file_id = u.file_id
         WHERE j.status IN ('queued', 'running')
           AND (
               (u.stage IN ('fingerprint', 'analysis')
                   AND (u.status = 'queued' OR (?1 != 0 AND u.status = 'running')))
               OR (u.stage = 'metadata' AND u.status = 'queued'
                   AND (j.kind IN ('marker_refresh', 'fingerprint_probe')
                        OR (j.kind = 'media_probe'
                            AND u.force_fingerprint <> 0
                            AND u.overwrite_markers <> 0)))
               OR (u.stage = 'metadata' AND u.status = 'running'
                   AND (u.error IS NULL OR instr(u.error, ?2) <> 1)
                   AND (j.kind IN ('marker_refresh', 'fingerprint_probe')
                        OR (j.kind = 'media_probe'
                            AND u.force_fingerprint <> 0
                            AND u.overwrite_markers <> 0)))
               OR (u.stage = 'metadata' AND u.status IN ('queued', 'running')
                   AND (u.error IS NULL OR instr(u.error, ?2) <> 1)
                   AND j.kind = 'media_probe'
                   AND u.force_fingerprint <> 0
                   AND u.overwrite_markers = 0)
           )",
    )?;
    let rows = stmt.query_map(
        params![
            i64::from(scope.include_running),
            FINGERPRINT_HANDOFF_CANCEL_PREFIX
        ],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, Option<i64>>(7)?,
                row.get::<_, bool>(8)?,
                row.get::<_, bool>(9)?,
            ))
        },
    )?;
    let mut matched = Vec::new();
    for row in rows {
        let (
            job_id,
            file_id,
            stage,
            status,
            job_kind,
            lib_id,
            media_id,
            job_season,
            force_fingerprint,
            overwrite_markers,
        ) = row?;
        if !scope_matches_unit(tx, scope, &file_id, &lib_id, &media_id, job_season)? {
            continue;
        }
        let handoff_only = stage == "metadata"
            && job_kind == "media_probe"
            && force_fingerprint
            && !overwrite_markers;
        matched.push(CancelTarget {
            job_id,
            file_id,
            stage,
            status,
            job_kind,
            handoff_only,
        });
    }
    Ok(matched)
}
