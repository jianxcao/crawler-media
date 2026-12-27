//! Watch uses the ledger's hidden Pending state to bind an approved destination.
use sha2::{Digest, Sha256};

use super::*;

const PENDING_PREFIX: &str = "watch-intake-pending:";
const PLANNED_PREFIX: &str = "watch-intake-pending:planned:";
const STARTED_PREFIX: &str = "watch-intake-pending:started:";
pub const WATCH_INTAKE_PUBLICATION_REVISION: i64 = 1;

#[derive(Clone, Debug)]
pub struct WatchIntakeSource {
    pub path: std::path::PathBuf,
    pub version: String,
}

impl WatchIntakeSource {
    /// Keep Watch origin inside its reservation token. The ledger's
    /// source_path would give downloader retransfer its own read authority.
    fn phase_source_prefix(&self, phase: &str) -> String {
        let path = Sha256::digest(self.path.as_os_str().as_encoded_bytes());
        format!("{phase}{path:x}:")
    }

    fn planned_version(&self) -> String {
        format!(
            "{}{}",
            self.phase_source_prefix(PLANNED_PREFIX),
            self.version
        )
    }

    fn started_version(&self) -> String {
        format!(
            "{}{}",
            self.phase_source_prefix(STARTED_PREFIX),
            self.version
        )
    }

    pub fn owns_pending(&self, file: &domain::LibraryFile) -> bool {
        is_pending(file)
            && (file.version.source_version == self.planned_version()
                || file.version.source_version == self.started_version())
    }

    pub fn placement_started(&self, file: &domain::LibraryFile) -> bool {
        is_pending(file) && file.version.source_version == self.started_version()
    }

    pub fn can_supersede_planned(&self, file: &domain::LibraryFile) -> bool {
        is_pending(file)
            && file
                .version
                .source_version
                .strip_prefix(&self.phase_source_prefix(PLANNED_PREFIX))
                .is_some_and(|old_version| old_version != self.version)
    }
}

fn is_pending(file: &domain::LibraryFile) -> bool {
    file.publication == domain::FilePublication::Pending
        && file.version.revision == WATCH_INTAKE_PUBLICATION_REVISION
}

#[derive(Clone, Debug)]
pub struct WatchIntakeProof {
    pub source: WatchIntakeSource,
    pub destination_version: String,
}

pub enum WatchIntakeReservation<'a> {
    /// Stage a new placement, optionally replacing an unstarted intent.
    Planned(Option<&'a domain::LibraryFile>),
    /// The trusted Watch caller already proved the native default hardlink.
    ProvenDefaultHardlink,
}

pub(crate) fn is_watch_intake_pending_version(version: &str) -> bool {
    version.starts_with(PENDING_PREFIX)
}

impl Store {
    /// The approved path is reserved before any file is created. A normal scan
    /// may observe this row, but only its Watch operation may publish it.
    pub fn reserve_watch_intake(
        &self,
        scanned: &ScannedLedger,
        context: &crate::ScanWriteContext,
        source: &WatchIntakeSource,
        reservation: WatchIntakeReservation<'_>,
    ) -> Result<(), StoreError> {
        self.with_library_write(|db| {
            let tx = crate::write_tx(db.library)?;
            let kind = media_kind(&tx, scanned.media_id)?;
            context.validate(&tx, Path::new(&scanned.path), kind)?;
            ensure_media_writable(&tx, scanned.media_id)?;
            crate::pending_file_deletions::ensure_path_not_pending_deletion(&tx, &scanned.path)?;
            let path_key = crate::path_key::canonical_recorded_key(&tx, &scanned.path);
            if crate::library_write::rename_guard::path_key_claimed_by_active_rename(
                &tx, &path_key, None,
            )? {
                return Err(StoreError::Protected(
                    "Watch destination has an active rename".into(),
                ));
            }
            let version = match reservation {
                WatchIntakeReservation::Planned(previous) => {
                    if let Some(old) = previous {
                        supersede_unstarted_watch_plan(&tx, scanned, context, source, old)?;
                    }
                    source.planned_version()
                }
                // Existing bytes are not a new placement. Record their
                // admission with the intent, so a crash cannot strand the link.
                WatchIntakeReservation::ProvenDefaultHardlink => source.started_version(),
            };
            let mut file = scanned_file(scanned, context);
            file.presence = domain::FilePresence::Unknown;
            file.publication = domain::FilePublication::Pending;
            file.version.source_version = version;
            insert_file_row(&tx, &file)?;
            sync_coverage(&tx, &file, &scanned.units)?;
            tx.commit()?;
            Ok(())
        })
    }

    /// Fence the actual filesystem publication. A superseded job cannot put
    /// its staged bytes at the final path, even if running in another process.
    pub fn start_watch_intake_placement(
        &self,
        file_id: LedgerId,
        context: &crate::ScanWriteContext,
        path: &Path,
        source: &WatchIntakeSource,
    ) -> Result<(), StoreError> {
        self.with_library_write(|db| {
            let tx = crate::write_tx(db.library)?;
            context.validate(&tx, path, context.kind)?;
            crate::pending_file_deletions::ensure_path_not_pending_deletion(
                &tx,
                &path.to_string_lossy(),
            )?;
            let changed = tx.execute(
                "UPDATE library_files SET source_version=?5
                 WHERE file_id=?1 AND library_id=?2 AND display_path=?3
                   AND publication_state='pending' AND file_revision=?4
                   AND source_version IN (?5,?6) AND root_id=?7",
                params![
                    file_id.to_string(),
                    context.library_id.to_string(),
                    path.to_string_lossy(),
                    WATCH_INTAKE_PUBLICATION_REVISION,
                    source.started_version(),
                    source.planned_version(),
                    context.root_id
                ],
            )?;
            if changed != 1 {
                return Err(StoreError::Protected(format!(
                    "Watch placement was superseded: {}",
                    path.display()
                )));
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn publish_watch_intake_files(
        &self,
        rows: &[ScannedLedger],
        contexts: &[crate::ScanWriteContext],
        now_ms: i64,
        outbox: &[(LedgerId, crate::plugin_events::EmitOutboxEventInput)],
        proofs: &[Option<WatchIntakeProof>],
    ) -> Result<Vec<LedgerId>, StoreError> {
        if proofs.len() != rows.len() {
            return Err(StoreError::Invalid(
                "Watch proof count does not match files".into(),
            ));
        }
        self.with_library_write(|db| {
            db.record_scanned_files(rows, contexts, now_ms, outbox, Some(proofs))
        })
    }
}

fn supersede_unstarted_watch_plan(
    tx: &rusqlite::Connection,
    scanned: &ScannedLedger,
    context: &crate::ScanWriteContext,
    source: &WatchIntakeSource,
    old: &domain::LibraryFile,
) -> Result<(), StoreError> {
    if !source.can_supersede_planned(old)
        || old.file_id == scanned.file_id
        || old.library_id != context.library_id
        || old.root_id != context.root_id
        || old.path != Path::new(&scanned.path)
    {
        return Err(StoreError::Protected(
            "Watch earlier placement may not be superseded".into(),
        ));
    }
    // This linearizes against start_watch_intake_placement; no path or
    // filesystem data is removed. The caller already confirmed it was absent.
    let changed = tx.execute(
        "DELETE FROM library_files WHERE file_id=?1 AND library_id=?2 AND root_id=?3
           AND display_path=?4 AND file_revision=?5 AND source_version=?6
           AND publication_state='pending'",
        params![
            old.file_id.to_string(),
            context.library_id.to_string(),
            context.root_id,
            scanned.path,
            old.version.revision,
            old.version.source_version,
        ],
    )?;
    if changed != 1 {
        return Err(StoreError::Protected(
            "Watch earlier placement is already active; not superseding".into(),
        ));
    }
    Ok(())
}

pub(super) fn finalize_pending_watch(
    tx: &rusqlite::Connection,
    file: &mut domain::LibraryFile,
    proof: &WatchIntakeProof,
) -> Result<(), StoreError> {
    let path = file.path.to_string_lossy();
    let ready: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM library_files
                         WHERE file_id=?1 AND library_id=?2 AND root_id=?3 AND media_id=?4
                           AND display_path=?5 AND publication_state='pending'
                           AND file_revision=?6 AND source_version=?7)",
        params![
            file.file_id.to_string(),
            file.library_id.to_string(),
            file.root_id,
            file.media_id.to_string(),
            path,
            WATCH_INTAKE_PUBLICATION_REVISION,
            proof.source.started_version(),
        ],
        |row| row.get(0),
    )?;
    if !ready || file.version.source_version != proof.destination_version {
        return Err(StoreError::Protected(format!(
            "Watch placement proof no longer matches {path}"
        )));
    }
    crate::pending_file_deletions::ensure_path_not_pending_deletion(tx, &path)?;
    // Pending was never a public generation. Keep one fixed initial receipt
    // generation; any later real source replacement advances and revokes it.
    crate::library_write::publish::update_file_row(tx, file, WATCH_INTAKE_PUBLICATION_REVISION)
}
