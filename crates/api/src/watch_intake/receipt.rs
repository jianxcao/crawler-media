//! The Watch receipt is the ID of a successfully published ledger row.
//! It is not a reservation and must not stand in for interrupted placement.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use domain::{FileCoverage, FilePresence, FilePublication, LedgerId, LibraryId, MediaKind};
use library::{FileError, TransferredFile, WatchIntakeCandidate};

use super::destination::PinnedDestination;
use super::{intake_destination_is_owned, resolve_existing_ancestor_path};
use crate::Store;
use crate::watch_ledger::{IntakeLedgerBinding, IntakeLedgerPin};

pub(super) struct PlannedIntakeCandidate {
    pub(super) source: WatchIntakeCandidate,
    pub(super) route: IntakeRoute,
}

pub(super) enum IntakeRoute {
    Unrouted,
    Existing(LedgerId),
    Place {
        file_id: LedgerId,
        destination: PathBuf,
        plain_default: bool,
    },
}

impl IntakeRoute {
    pub(super) fn receipt_id(
        intake_root: &Path,
        source: &WatchIntakeCandidate,
        library_id: LibraryId,
    ) -> LedgerId {
        let (source_path, version) = source.source_identity();
        let library = library_id.as_uuid();
        let mut identity = b"crawler-media:watch-intake:v1".to_vec();
        for value in [
            intake_root.as_os_str().as_encoded_bytes(),
            source_path.as_os_str().as_encoded_bytes(),
            version.as_bytes(),
            library.as_bytes(),
        ] {
            identity.extend_from_slice(&(value.len() as u64).to_be_bytes());
            identity.extend_from_slice(value);
        }
        LedgerId::from_uuid(uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, &identity))
    }
}

pub(super) type BoundFile = (TransferredFile, IntakeLedgerPin);

struct PendingPlacement {
    file_id: LedgerId,
    source: store::WatchIntakeSource,
    destination: PinnedDestination,
}

#[derive(Default)]
pub(super) struct VerifiedIntake {
    pub(super) placements: Vec<(WatchIntakeCandidate, Option<PathBuf>)>,
    pub(super) errors: Vec<FileError>,
    reused: Vec<BoundFile>,
    new_pins: HashMap<PathBuf, PendingPlacement>,
    destinations: HashSet<String>,
}

impl VerifiedIntake {
    fn placement(&self, dest: &Path) -> Result<&PendingPlacement, String> {
        self.new_pins
            .get(dest)
            .ok_or_else(|| format!("Watch placement is missing its plan: {}", dest.display()))
    }

    pub(super) fn check_placement(&self, store: &Store, dest: &Path) -> Result<(), String> {
        let destination = &self.placement(dest)?.destination;
        destination.check_ready()?;
        let scope = &destination.scope;
        let current = store
            .scan_write_context(dest, scope.kind)
            .map_err(|error| error.to_string())?;
        if current.library_id != scope.library_id
            || current.root_id != scope.root_id
            || current.config_revision != scope.config_revision
        {
            return Err(format!(
                "Watch intake 目标 Library 已变更: {}",
                dest.display()
            ));
        }
        Ok(())
    }

    pub(super) fn start_placement(&self, store: &Store, dest: &Path) -> Result<(), String> {
        let pin = self.placement(dest)?;
        pin.destination.check_ready()?;
        store
            .start_watch_intake_placement(pin.file_id, &pin.destination.scope, dest, &pin.source)
            .map_err(|error| error.to_string())?;
        pin.destination.check_ready()
    }

    pub(super) fn bind_placements(
        mut self,
        placed: Vec<TransferredFile>,
        mut placements: HashMap<PathBuf, String>,
    ) -> Result<Vec<BoundFile>, String> {
        for file in placed {
            let Some(pin) = self.new_pins.remove(&file.path) else {
                return Err(format!(
                    "Watch intake 目标缺少原计划: {}",
                    file.path.display()
                ));
            };
            let Some(destination_version) = placements.remove(&file.path) else {
                return Err(format!(
                    "Watch placement is missing its disk proof: {}",
                    file.path.display()
                ));
            };
            self.reused.push((
                file,
                pending_pin(
                    pin.file_id,
                    pin.destination.scope.library_id,
                    pin.source,
                    destination_version,
                ),
            ));
        }
        Ok(self.reused)
    }

    fn reject(&mut self, source: WatchIntakeCandidate, error: String) {
        self.errors.push(FileError {
            path: source.source_path,
            error,
        });
    }

    fn resume(
        &mut self,
        store: &Store,
        source: WatchIntakeCandidate,
        row: FileCoverage,
        (library, kind): (LibraryId, MediaKind),
        is_intake_receipt: bool,
    ) {
        let destination_key = row.path_key.clone();
        match check_receipt(store, row, library, kind, is_intake_receipt) {
            Ok(file) => {
                if self.destinations.insert(destination_key) {
                    self.reused.push(file);
                } else {
                    let error = format!("Watch intake 同批次目标重复: {}", file.0.path.display());
                    self.reject(source, error);
                }
            }
            Err(error) => self.reject(source, error),
        }
    }

    fn approve_new(
        &mut self,
        store: &Store,
        source: WatchIntakeCandidate,
        dest: PathBuf,
        (file_id, library, kind): (LedgerId, LibraryId, MediaKind),
        plain_default: bool,
        control: &library::WorkControl,
    ) -> Result<(), String> {
        let destination =
            match PinnedDestination::new(store, &source.target_root, &dest, library, kind) {
                Ok(destination) => destination,
                Err(error) => {
                    self.reject(source, error);
                    return Ok(());
                }
            };
        let dest = destination.path();
        let key = store.recorded_path_key(&dest.to_string_lossy());
        if self.destinations.contains(&key) {
            let error = format!("Watch intake 同批次目标重复: {}", dest.display());
            self.reject(source, error);
            return Ok(());
        }
        let input = frozen_input(&source);
        let superseded = match store
            .file_coverage_by_path(&dest.to_string_lossy())
            .map_err(|error| error.to_string())?
        {
            Some(existing) if input.can_supersede_planned(&existing.file) => Some(existing.file),
            Some(existing) => {
                // Reuse a recorded hardlink but never reinterpret a potentially
                // started placement for an earlier input as a new successful one.
                if existing.file.publication == FilePublication::Published
                    && source.is_hardlinked_at(dest)
                {
                    self.resume(store, source, existing, (library, kind), false);
                } else {
                    let error = format!(
                        "Watch intake 旧目标记录无法确认已停止放置；请核对原输入与目标，不会覆盖: {}",
                        dest.display()
                    );
                    self.reject(source, error);
                }
                return Ok(());
            }
            None => None,
        };
        let already_placed = match dest.symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            // A plain Watch always chooses this exact path. Preserve its
            // existing recovery of a native link proved to be the input file.
            // A hook-selected path does not carry that provenance.
            Ok(_) if superseded.is_none() && plain_default && source.is_hardlinked_at(dest) => true,
            _ => {
                let error = format!("Watch intake 目标路径已存在或不可确认: {}", dest.display());
                self.reject(source, error);
                return Ok(());
            }
        };
        if let Err(error) = destination.check_path() {
            self.reject(source, error);
            return Ok(());
        }
        let reservation = if already_placed {
            store::WatchIntakeReservation::ProvenDefaultHardlink
        } else {
            store::WatchIntakeReservation::Planned(superseded.as_ref())
        };
        crate::watch_ledger::reserve_intake_destination(
            store,
            source.clone().into_transferred_file(dest.to_path_buf()),
            file_id,
            &destination.scope,
            &input,
            reservation,
        )?;
        self.destinations.insert(key);
        if already_placed {
            self.recover_landed(
                source,
                destination.into_path(),
                (file_id, library),
                input,
                control,
            );
        } else {
            self.queue_placement(source, destination, file_id, input);
        }
        Ok(())
    }

    fn recover_landed(
        &mut self,
        source: WatchIntakeCandidate,
        dest: PathBuf,
        (file_id, library_id): (LedgerId, LibraryId),
        input: store::WatchIntakeSource,
        control: &library::WorkControl,
    ) {
        match super::proven_file::observe_pending_destination(&source, &dest, control) {
            Ok(version) => self.reused.push((
                source.into_transferred_file(dest),
                pending_pin(file_id, library_id, input, version),
            )),
            Err(error) => self.reject(source, error),
        }
    }

    fn queue_placement(
        &mut self,
        source: WatchIntakeCandidate,
        destination: PinnedDestination,
        file_id: LedgerId,
        input: store::WatchIntakeSource,
    ) {
        let dest = destination.path().to_path_buf();
        self.new_pins.insert(
            dest.clone(),
            PendingPlacement {
                file_id,
                source: input,
                destination,
            },
        );
        self.placements.push((source, Some(dest)));
    }

    fn resume_pending(
        &mut self,
        store: &Store,
        source: WatchIntakeCandidate,
        row: FileCoverage,
        (library, kind): (LibraryId, MediaKind),
        input: store::WatchIntakeSource,
        control: &library::WorkControl,
    ) -> Result<(), String> {
        let file = row.file;
        if file.library_id != library
            || file.kind != kind
            || !intake_destination_is_owned(store, &library.to_string(), kind, &file.path)?
            || !input.owns_pending(&file)
            || store
                .recorded_path_key(&resolve_existing_ancestor_path(&file.path).to_string_lossy())
                != row.path_key
        {
            self.reject(source, "Watch intake 已保留的目标无法确认".into());
            return Ok(());
        }
        let placed = match file.path.symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Ok(metadata) if metadata.is_file() && input.placement_started(&file) => true,
            _ => {
                self.reject(
                    source,
                    "Watch intake 已保留的目标不是可验证的普通文件".into(),
                );
                return Ok(());
            }
        };
        if !self.destinations.insert(row.path_key) {
            self.reject(source, "Watch intake 同批次目标重复".into());
            return Ok(());
        }
        if placed {
            self.recover_landed(source, file.path, (file.file_id, library), input, control);
        } else {
            // Resume the original reservation; never reselect a newly resolved path.
            let destination =
                PinnedDestination::new(store, &source.target_root, &file.path, library, kind);
            match destination {
                Ok(pin) if pin.path() == file.path && pin.scope.root_id == file.root_id => {
                    self.queue_placement(source, pin, file.file_id, input);
                }
                _ => self.reject(source, "Watch intake 已保留的目标无法确认".into()),
            }
        }
        Ok(())
    }
}

pub(super) fn verify_intake_destinations(
    store: &Store,
    movie_id: &str,
    tv_id: Option<&str>,
    planned: Vec<PlannedIntakeCandidate>,
    movie_control: &library::WorkControl,
    tv_control: Option<&library::WorkControl>,
) -> Result<VerifiedIntake, String> {
    let movie = movie_id
        .parse::<LibraryId>()
        .map_err(|error| error.to_string())?;
    let tv = tv_id
        .map(str::parse::<LibraryId>)
        .transpose()
        .map_err(|error| error.to_string())?;
    let mut verified = VerifiedIntake::default();
    for PlannedIntakeCandidate { source, route } in planned {
        if !source.is_identified() {
            verified.placements.push((source, None));
            continue;
        }
        if !source.source_is_current() {
            continue;
        }
        let (library, kind, control) = if source.is_tv {
            (tv, MediaKind::Tv, tv_control)
        } else {
            (Some(movie), MediaKind::Movie, Some(movie_control))
        };
        let (Some(library), Some(control)) = (library, control) else {
            verified.reject(source, "Watch intake 未配置有效的目标 Library".into());
            continue;
        };
        let (file_id, destination) = match route {
            IntakeRoute::Existing(id) => (id, None),
            IntakeRoute::Place {
                file_id,
                destination,
                plain_default,
            } => (file_id, Some((destination, plain_default))),
            IntakeRoute::Unrouted => {
                verified.reject(source, "Watch intake 未配置有效的目标 Library".into());
                continue;
            }
        };
        let row = store
            .file_coverage_by_id(file_id)
            .map_err(|error| error.to_string())?;
        if let Some(row) = row {
            let input = frozen_input(&source);
            if row.file.publication == FilePublication::Pending {
                verified.resume_pending(store, source, row, (library, kind), input, control)?;
            } else {
                verified.resume(store, source, row, (library, kind), true);
            }
        } else if let Some((destination, plain_default)) = destination {
            verified.approve_new(
                store,
                source,
                destination,
                (file_id, library, kind),
                plain_default,
                control,
            )?;
        } else {
            verified.reject(
                source,
                "Watch intake 已记录的目标已消失，无法确认原导入".into(),
            );
        }
    }
    Ok(verified)
}

fn check_receipt(
    store: &Store,
    row: FileCoverage,
    library: LibraryId,
    kind: MediaKind,
    is_intake_receipt: bool,
) -> Result<BoundFile, String> {
    let file = row.file;
    let invalid = || format!("Watch intake 已记录的目标无法确认: {}", file.path.display());
    if file.library_id != library
        || file.kind != kind
        || file.publication != FilePublication::Published
        || file.presence != FilePresence::Present
        // The deterministic ID already identifies the intake root, source
        // path/version and Library. Never treat a later generation as its receipt.
        || (is_intake_receipt && file.version.revision != store::WATCH_INTAKE_PUBLICATION_REVISION)
    {
        return Err(invalid());
    }
    let resolved = resolve_existing_ancestor_path(&file.path);
    let owner = store
        .library_root_owning_key(&resolved, kind)
        .map_err(|error| error.to_string())?;
    if owner != Some((library.to_string(), file.root_id.clone()))
        || store.recorded_path_key(&resolved.to_string_lossy()) != row.path_key
        || !file
            .path
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_file())
        || library::current_source_version(&file.path) != file.version.source_version
    {
        return Err(invalid());
    }
    let transferred = TransferredFile {
        path: file.path,
        identified_release: None,
        nfo_identity: None,
    };
    Ok((
        transferred,
        IntakeLedgerPin {
            file_id: file.file_id,
            library_id: file.library_id,
            proof: IntakeLedgerBinding::Published(file.version),
        },
    ))
}

fn frozen_input(source: &WatchIntakeCandidate) -> store::WatchIntakeSource {
    let (path, version) = source.source_identity();
    store::WatchIntakeSource {
        path: path.to_path_buf(),
        version: version.to_owned(),
    }
}

fn pending_pin(
    file_id: LedgerId,
    library_id: LibraryId,
    source: store::WatchIntakeSource,
    destination_version: String,
) -> IntakeLedgerPin {
    IntakeLedgerPin {
        file_id,
        library_id,
        proof: IntakeLedgerBinding::Pending(store::WatchIntakeProof {
            source,
            destination_version,
        }),
    }
}
