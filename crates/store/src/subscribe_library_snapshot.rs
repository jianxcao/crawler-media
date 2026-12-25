use std::collections::{HashMap, HashSet};

use domain::SubscribeFacts;
use domain::{
    FileCoverage, FilePublication, LedgerId, LibraryId, MediaId, MediaKind, Release, Subscribe,
    UnitKey,
};

use crate::library_ownership::LibraryOwnership;
use crate::read_freshness::ReadFingerprint;
use crate::{Store, StoreError};

/// A saved destination may now belong to another Media or be parked as Extras.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SavedPlacement {
    Registered {
        media: MediaId,
        library: LibraryId,
        publication: FilePublication,
        units: Vec<UnitKey>,
    },
    Parked,
}

impl From<&FileCoverage> for SavedPlacement {
    fn from(row: &FileCoverage) -> Self {
        Self::Registered {
            media: row.file.media_id,
            library: row.file.library_id,
            publication: row.file.publication,
            units: row.units.clone(),
        }
    }
}

/// Owned database snapshot for out-of-lock Subscribe library evaluation.
#[derive(Clone, Debug)]
pub struct SubscribeLibrarySnapshot {
    pub subscribe: Subscribe,
    pub kind: MediaKind,
    pub ownership: LibraryOwnership,
    pub saved: SubscribeFacts,
    pub(crate) saved_path_keys: HashMap<String, String>,
    pub(crate) saved_placements: HashMap<String, SavedPlacement>,
    pub(crate) pending_reviews: HashMap<String, crate::PathRegistrationReview>,
    pub(crate) reclassified_paths: HashSet<(crate::SubscribeUnit, String)>,
    pub rows: Vec<FileCoverage>,
    pub qualities: HashMap<LedgerId, Result<Release, String>>,
    /// Scoped fingerprint of the target Library's configuration and the
    /// observed media's file facts, re-read before a side effect is admitted.
    pub fingerprint: ReadFingerprint,
}

impl SubscribeLibrarySnapshot {
    pub fn pending_review_media_ids(&self) -> Vec<MediaId> {
        let mut seen = HashSet::new();
        self.pending_reviews
            .values()
            .filter_map(|review| review.published_coverage.as_ref().map(|c| c.media_id))
            .filter(|id| seen.insert(*id))
            .collect()
    }
}

impl Store {
    /// Revalidate an observation before admitting work. Files created by the
    /// current transfer may be ignored while its other inputs remain unchanged.
    pub fn subscribe_snapshot_is_current(
        &self,
        observed: &SubscribeLibrarySnapshot,
        ignored_files: &HashSet<String>,
    ) -> Result<bool, StoreError> {
        let mut current = self.subscribe_library_snapshot(&observed.subscribe, observed.kind)?;
        let mut expected = observed.clone();
        for snapshot in [&mut current, &mut expected] {
            snapshot
                .rows
                .retain(|row| !ignored_files.contains(&row.file.file_id.to_string()));
            snapshot
                .qualities
                .retain(|id, _| !ignored_files.contains(&id.to_string()));
            snapshot
                .fingerprint
                .files
                .retain(|file| !ignored_files.contains(&file.file_id));
        }
        let same_ownership = expected.ownership.libraries() == current.ownership.libraries()
            && expected.ownership.libraries().iter().all(|library| {
                expected.ownership.accepts_work(&library.id)
                    == current.ownership.accepts_work(&library.id)
            });
        Ok(same_ownership
            && expected.fingerprint == current.fingerprint
            && expected.saved == current.saved
            && expected.saved_path_keys == current.saved_path_keys
            && expected.saved_placements == current.saved_placements
            && expected.pending_reviews == current.pending_reviews
            && expected.reclassified_paths == current.reclassified_paths
            && expected.rows == current.rows
            && expected.qualities == current.qualities)
    }

    /// Collect the owned database facts needed to resolve Subscribe facts
    /// without holding the Store lock during filesystem resolution.
    pub fn subscribe_library_snapshot(
        &self,
        subscribe: &Subscribe,
        kind: MediaKind,
    ) -> Result<SubscribeLibrarySnapshot, StoreError> {
        let saved = self.load_subscribe_facts(subscribe.id)?;
        let ownership = self.library_ownership()?;
        let target_library_id = match subscribe.library_id {
            Some(id) => id.to_string(),
            None => ownership
                .default_for(kind)
                .map(|library| library.id.clone())
                .ok_or_else(|| StoreError::Missing("target Library".into()))?,
        };
        let fingerprint = self.read_fingerprint(&target_library_id, subscribe.media_id)?;
        let rows = self.file_coverage_for_media(subscribe.media_id)?;
        let by_path: HashMap<String, &FileCoverage> = rows
            .iter()
            .map(|row| {
                (
                    self.recorded_path_key(&row.file.path.to_string_lossy()),
                    row,
                )
            })
            .collect();
        let mut saved_placements = HashMap::new();
        let mut saved_path_keys = HashMap::new();
        let mut pending_reviews = HashMap::new();
        let reclassified_paths =
            self.reclassified_subscribe_paths(subscribe.media_id, &target_library_id)?;
        let mut checked_paths = HashSet::new();
        for path in saved.entries().filter_map(|(_, fact)| fact.path.as_deref()) {
            if !checked_paths.insert(path) {
                continue;
            }
            let path_key = self.recorded_path_key(path);
            saved_path_keys.insert(path.to_owned(), path_key.clone());
            let placement = if let Some(row) = by_path.get(&path_key) {
                Some(SavedPlacement::from(*row))
            } else if let Some(row) = self.file_coverage_by_path(path)? {
                Some(SavedPlacement::from(&row))
            } else if self.get_unidentified(path)?.is_some() {
                Some(SavedPlacement::Parked)
            } else {
                None
            };
            if let Some(placement) = placement {
                saved_placements.insert(path.to_owned(), placement);
            } else if !pending_reviews.contains_key(&path_key)
                && let Some(review) = self.pending_path_registration_review(&path_key)?
            {
                pending_reviews.insert(path_key, review);
            }
        }
        let mut qualities = HashMap::new();
        for coverage in &rows {
            qualities.insert(
                coverage.file.file_id,
                self.owned_quality(coverage).map_err(|e| e.to_string()),
            );
        }

        Ok(SubscribeLibrarySnapshot {
            subscribe: subscribe.clone(),
            kind,
            ownership,
            saved,
            saved_path_keys,
            saved_placements,
            pending_reviews,
            reclassified_paths,
            rows,
            qualities,
            fingerprint,
        })
    }
}
