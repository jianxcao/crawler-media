use std::collections::BTreeMap;

use super::{FingerprintQueueCounts, StoreError};

pub(super) fn query_fingerprint_queue_counts(
    conn: &rusqlite::Connection,
) -> Result<FingerprintQueueCounts, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT l.library_id, l.name, l.sort_order, u.stage, u.status, COUNT(*)
         FROM probe_job_units u
         JOIN probe_jobs j ON j.id = u.job_id
         JOIN library_files f ON f.file_id = u.file_id
         JOIN libraries l ON l.library_id = f.library_id
         WHERE (
               u.stage IN ('fingerprint', 'analysis')
               OR j.kind IN ('marker_refresh', 'fingerprint_probe')
               OR (j.kind = 'media_probe' AND u.force_fingerprint <> 0 AND u.overwrite_markers <> 0)
           )
           AND u.status IN ('queued', 'running')
           AND j.status IN ('queued', 'running')
           AND f.missing_at IS NULL
           AND l.lifecycle_state = 'ready'
           AND NOT EXISTS (SELECT 1 FROM library_removals r WHERE r.library_id = l.library_id)
         GROUP BY l.library_id, l.name, l.sort_order, u.stage, u.status",
    )?;
    #[derive(Default)]
    struct LibAcc {
        name: String,
        sort_order: i64,
        queued_count: usize,
        running_count: usize,
    }
    let mut counts = FingerprintQueueCounts::default();
    let mut per_lib: BTreeMap<String, LibAcc> = BTreeMap::new();
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, i64>(5)?.max(0) as usize,
        ))
    })?;
    for row in rows {
        let (lib_id, lib_name, sort_order, stage, status, n) = row?;
        let acc = per_lib.entry(lib_id).or_default();
        acc.name = lib_name;
        acc.sort_order = sort_order;
        match (stage.as_str(), status.as_str()) {
            ("analysis", "queued") => {
                counts.queued_analysis += n;
                acc.queued_count += n;
            }
            ("analysis", "running") => {
                counts.running_analysis += n;
                acc.running_count += n;
            }
            (_, "queued") => {
                counts.queued_fingerprint += n;
                acc.queued_count += n;
            }
            (_, "running") => {
                counts.running_fingerprint += n;
                acc.running_count += n;
            }
            _ => {}
        }
    }
    let mut libs: Vec<(i64, crate::ProbeLibraryQueueSummary)> = per_lib
        .into_iter()
        .filter_map(|(library_id, acc)| {
            let total_pending = acc.queued_count + acc.running_count;
            (total_pending > 0).then_some((
                acc.sort_order,
                crate::ProbeLibraryQueueSummary {
                    library_id,
                    library_name: acc.name,
                    queued_count: acc.queued_count,
                    running_count: acc.running_count,
                    obligation_count: 0,
                    total_pending,
                },
            ))
        })
        .collect();
    libs.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| left.1.library_name.cmp(&right.1.library_name))
            .then_with(|| left.1.library_id.cmp(&right.1.library_id))
    });
    counts.libraries = libs.into_iter().map(|(_, item)| item).collect();
    counts.total_pending = counts.queued_fingerprint
        + counts.running_fingerprint
        + counts.queued_analysis
        + counts.running_analysis;
    Ok(counts)
}
