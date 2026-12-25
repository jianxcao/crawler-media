//! Destination resolution and conflict handling helpers for watch intake placement.

use std::path::{Path, PathBuf};

use domain::Release;

use super::{
    FileError, IntakeDestination, PlacementAdmission, TransferredFile, WatchJob, WatchOutcome,
    same_entity, valid_watch_destination,
};

pub(super) struct ResolvedIntakeDestination<'a> {
    pub dest: PathBuf,
    pub approved_source: Option<(String, &'a PlacementAdmission<'a>)>,
    pub accepts_same_existing: bool,
}

pub(super) fn resolve_intake_destination<'a>(
    path: &Path,
    job: &WatchJob,
    target_root: &Path,
    destination: IntakeDestination<'a>,
    outcome: &mut WatchOutcome,
) -> Option<ResolvedIntakeDestination<'a>> {
    let accepts_same_existing = matches!(&destination, IntakeDestination::Hint(_));
    let (dest, approved_source) = match destination {
        IntakeDestination::Hint(hints) => (
            hints
                .get(path)
                .filter(|d| valid_watch_destination(d, target_root))
                .cloned()
                .unwrap_or_else(|| target_root.join(path.strip_prefix(&job.path).unwrap_or(path))),
            None,
        ),
        IntakeDestination::Approved {
            destination: Some(dest),
            source_version,
            admit_placement,
        } => (dest, Some((source_version, admit_placement))),
        IntakeDestination::Approved {
            destination: None, ..
        } => {
            outcome.errors.push(FileError {
                path: path.to_path_buf(),
                error: "watch intake destination was not approved".into(),
            });
            return None;
        }
    };
    if !valid_watch_destination(&dest, target_root) {
        tracing::error!(
            src = %path.display(),
            dest = %dest.display(),
            "Watch intake destination escapes target root"
        );
        outcome.errors.push(FileError {
            path: path.to_path_buf(),
            error: format!(
                "watch intake destination escapes target root: {}",
                dest.display()
            ),
        });
        return None;
    }
    Some(ResolvedIntakeDestination {
        dest,
        approved_source,
        accepts_same_existing,
    })
}

pub(super) fn record_existing_destination(
    path: PathBuf,
    dest: PathBuf,
    accepts_same_existing: bool,
    parsed: Release,
    nfo_identity: Option<crate::NfoIdentity>,
    outcome: &mut WatchOutcome,
) {
    if accepts_same_existing && same_entity(&path, &dest) {
        outcome.transferred.push(TransferredFile {
            path: dest,
            identified_release: Some(parsed),
            nfo_identity,
        });
    } else {
        tracing::error!(src=%path.display(), dest=%dest.display(), "Watch intake 目标冲突，拒绝覆盖");
        outcome.errors.push(FileError {
            path,
            error: format!(
                "watch intake destination already exists: {}",
                dest.display()
            ),
        });
    }
}
