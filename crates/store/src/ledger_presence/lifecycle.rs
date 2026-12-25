//! Probe lifecycle follows the same committed generation as its presence fact.
use crate::StoreError;
use rusqlite::{Connection, params};

pub(super) fn publish_pending(
    tx: &Connection,
    file: &domain::LibraryFile,
    source: &library::SourceObservation,
    now_ms: i64,
) -> Result<domain::FileVersion, StoreError> {
    let revision = file.version.revision + 1;
    crate::library_write::source::advance_to_new_content(
        tx,
        file.file_id,
        revision,
        source,
        now_ms,
    )?;
    tx.execute(
        "UPDATE library_files SET publication_state='published', presence_state='present',
                missing_at=NULL WHERE file_id=?1",
        [file.file_id.to_string()],
    )?;
    tracing::info!(file_id = %file.file_id, "Recovered completed Transfer publication");
    Ok(domain::FileVersion {
        revision,
        source_version: source.source_version.clone(),
    })
}

pub(super) fn source_missing(
    tx: &Connection,
    file_id: &str,
    _now_ms: i64,
) -> Result<(), StoreError> {
    crate::library_write::source::cancel_stale_probe_work(
        tx,
        file_id,
        crate::probe_tasks::ProbeFileChange::SourceMissing,
    )?;
    tx.execute(
        "DELETE FROM file_probe_obligations WHERE file_id=?1",
        [file_id],
    )?;
    tx.execute(
        "DELETE FROM auto_fingerprint_obligations WHERE file_id=?1",
        [file_id],
    )?;
    Ok(())
}

pub(crate) fn source_restored(
    tx: &Connection,
    file_id: &str,
    now_ms: i64,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO file_probe_obligations(file_id,created_at_ms,reason,fingerprint_cancelled)
                VALUES(?1,?2,'source_restored',0) ON CONFLICT(file_id) DO UPDATE SET
                created_at_ms=excluded.created_at_ms, reason=excluded.reason,
                fingerprint_cancelled=0",
        params![file_id, now_ms],
    )?;
    Ok(())
}
