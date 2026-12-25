//! Bind approved Watch paths to the staged file before no-clobber publication.
use super::*;

pub(super) type PlacementAdmission<'a> = dyn Fn(&std::path::Path) -> Result<(), String> + 'a;

pub(super) fn transfer_intake_file(
    source: &std::path::Path,
    destination: &std::path::Path,
    root: &std::path::Path,
    approved_source: Option<(String, &PlacementAdmission<'_>)>,
    control: &crate::WorkControl,
    outcome: &mut WatchOutcome,
) -> Result<(), LibraryError> {
    let mode = resolve_mode(source, root, Some(TransferMode::Hardlink));
    if let Some((expected, admit_placement)) = approved_source {
        let version = crate::file_transfer::transfer_with_staged_proof(
            source,
            destination,
            mode,
            control,
            |stage| {
                if crate::current_source_version(source) != expected {
                    return Err(LibraryError::Naming(
                        "Watch intake source changed during transfer".into(),
                    ));
                }
                let file = fs::File::open(stage)?;
                let metadata = file.metadata()?;
                let version =
                    crate::observe_open_source(destination, &file, &metadata)?.source_version;
                // This SQL-only claim occurs after staging and before the
                // hardlink or rename that exposes bytes at the destination.
                admit_placement(destination).map_err(LibraryError::Naming)?;
                Ok(version)
            },
        )?;
        outcome
            .placement_versions
            .insert(destination.to_path_buf(), version);
    } else {
        crate::transfer_file_controlled(source, destination, mode, control)?;
    }
    Ok(())
}

impl WatchIntakeCandidate {
    /// Place only the observed candidates and their approved destinations.
    /// An unidentified candidate can be parked without a destination.
    pub fn run_approved(
        job: &WatchJob,
        media: &Media,
        movie: &crate::WorkControl,
        tv: Option<&crate::WorkControl>,
        approved: Vec<(Self, Option<PathBuf>)>,
        check_destination: impl Fn(&std::path::Path) -> Result<(), String>,
        admit_placement: impl Fn(&std::path::Path) -> Result<(), String>,
    ) -> Result<WatchOutcome, LibraryError> {
        movie.check()?;
        let mut outcome = WatchOutcome::default();
        for (candidate, destination) in approved {
            movie.check()?;
            if let Some(tv) = tv {
                tv.check()?;
            }
            if !candidate.source_is_current() {
                // A new version gets its own routing decision on the next run.
                continue;
            }
            if let Some(dest) = destination.as_deref()
                && let Err(error) = check_destination(dest)
            {
                outcome.errors.push(FileError {
                    path: candidate.source_path,
                    error,
                });
                continue;
            }
            place_intake_video(
                candidate.source_path,
                job,
                media,
                &mut outcome,
                Some((movie, tv)),
                (candidate.parsed, candidate.nfo_identity, candidate.is_tv),
                IntakeDestination::Approved {
                    destination,
                    source_version: candidate.source_version,
                    admit_placement: &admit_placement,
                },
            )?;
        }
        Ok(outcome)
    }
}
