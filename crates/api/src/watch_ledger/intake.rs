//! Watch reservations carry their original IDs, media assignment and source.
use super::*;

pub(crate) fn reserve_intake_destination(
    store: &Store,
    file: library::TransferredFile,
    file_id: LedgerId,
    context: &store::ScanWriteContext,
    source: &store::WatchIntakeSource,
    reservation: store::WatchIntakeReservation<'_>,
) -> Result<(), String> {
    let mut planned = plan_transferred_file(store, file)?;
    planned.row.file_id = file_id;
    store
        .reserve_watch_intake(&planned.row, context, source, reservation)
        .map_err(|error| error.to_string())
}

pub(super) fn plan_pending_watch_file(
    store: &Store,
    path: &std::path::Path,
    pin: &IntakeLedgerPin,
    proof: &store::WatchIntakeProof,
) -> Result<PlannedFile, String> {
    let row = store
        .file_coverage_by_id(pin.file_id)
        .map_err(|error| error.to_string())?
        .filter(|row| {
            row.file.path == path
                && row.file.library_id == pin.library_id
                && proof.source.owns_pending(&row.file)
        })
        .ok_or_else(|| format!("Watch intake 计划已变更: {}", path.display()))?;
    let file = row.file;
    let context = store
        .scan_write_context(path, file.kind)
        .map_err(|error| error.to_string())?;
    if context.library_id != pin.library_id || context.root_id != file.root_id {
        return Err(format!(
            "Watch intake 目标 Library 已变更: {}",
            path.display()
        ));
    }
    let locale = store::library_query::library_display_locale(store, context.library_id)
        .map_err(|error| error.to_string())?
        .unwrap_or_default();
    Ok(PlannedFile {
        kind: file.kind,
        context,
        locale,
        pending_watch: Some(proof.clone()),
        row: ScannedLedger {
            file_id: file.file_id,
            media_id: file.media_id,
            path: path.to_string_lossy().into_owned(),
            units: row.units,
            resolution: file.resolution,
            codec: file.codec,
            hdr: file.hdr,
            quality_source: file.quality_source,
            confidence: file.confidence,
            filter_score: file.filter_score,
            source_version: String::new(),
            source_digest: None,
            size_bytes: None,
            created_ns: None,
            modified_ns: None,
            artwork: Default::default(),
            observations: Vec::new(),
        },
    })
}
