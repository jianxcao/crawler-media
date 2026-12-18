use std::path::Path;

use domain::{QualityFact, SubscribeFacts};
use std::collections::HashSet;

use super::subscribe_library_snapshot::SavedPlacement;
use super::{StoreError, SubscribeLibrarySnapshot};
use crate::library_scope::{LibraryPathResolver, LibraryPathScope, StrictOwner};

/// Only recorded coverage contributes ownership facts. Unnumbered TV files remain
/// visible in the Library without claiming a whole work or any episode.
pub type SubscribeUnit = (Option<u32>, Option<u32>);

fn coordinates(unit: &domain::UnitKey) -> SubscribeUnit {
    if unit.is_whole() {
        (None, None)
    } else {
        (
            u32::try_from(unit.season).ok(),
            u32::try_from(unit.episode).ok(),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubscribePathPresence {
    Present,
    Missing,
    Unknown,
}

#[derive(Default)]
pub struct EvaluatedSubscribeFacts {
    pub facts: SubscribeFacts,
    /// Known prior slots without a remaining valid file.
    pub missing: HashSet<SubscribeUnit>,
    /// IO errors are not proof of a loss.
    pub uncertain: HashSet<SubscribeUnit>,
    /// A known pending publication must not cause another download, but may
    /// still be resumed by the Transfer that owns the durable reservation.
    pub publishing: HashSet<SubscribeUnit>,
}

/// Saved path observations tied to one immutable database snapshot.
/// Construct outside the Store lock; `evaluate` only reads these owned facts.
pub struct ResolvedSubscribeFacts<'a> {
    snapshot: &'a SubscribeLibrarySnapshot,
    target_library_id: String,
    saved: SubscribeFacts,
    invalidated: HashSet<SubscribeUnit>,
    pending: HashSet<SubscribeUnit>,
}

struct LocalPathResolver;
impl LibraryPathResolver for LocalPathResolver {
    fn resolve_path(&self, path: &Path) -> Result<std::path::PathBuf, StoreError> {
        LibraryPathScope::resolve_path(path)
    }
}

pub fn resolve_subscribe_facts(
    snapshot: &SubscribeLibrarySnapshot,
) -> Result<ResolvedSubscribeFacts<'_>, StoreError> {
    resolve_subscribe_facts_with(snapshot, &LocalPathResolver)
}

/// Resolve only unregistered saved destinations; recorded files own their Library.
pub fn resolve_subscribe_facts_with<'a>(
    snapshot: &'a SubscribeLibrarySnapshot,
    resolver: &dyn LibraryPathResolver,
) -> Result<ResolvedSubscribeFacts<'a>, StoreError> {
    let target_library_id = match snapshot.subscribe.library_id {
        Some(id) => id.to_string(),
        None => snapshot
            .ownership
            .default_for(snapshot.kind)
            .map(|lib| lib.id.clone())
            .ok_or_else(|| StoreError::Missing("target Library".into()))?,
    };

    let target_library = snapshot
        .ownership
        .library(&target_library_id)
        .ok_or_else(|| StoreError::Missing("target Library".into()))?;

    if target_library.kind != snapshot.kind {
        return Err(StoreError::Protected(
            "target Library kind does not match Media".into(),
        ));
    }
    let needs_resolution = snapshot.saved.entries().any(|(_, fact)| {
        fact.path
            .as_ref()
            .is_some_and(|path| !snapshot.saved_placements.contains_key(path))
    });
    let scope = needs_resolution
        .then(|| LibraryPathScope::resolve_with(snapshot.ownership.clone(), resolver))
        .transpose()?;
    let mut saved = SubscribeFacts::default();
    let mut invalidated = HashSet::new();
    let mut pending = HashSet::new();
    for (unit @ (season, episode), fact) in snapshot.saved.entries() {
        let Some(path) = fact.path.as_deref() else {
            continue;
        };
        let owned = match snapshot.saved_placements.get(path) {
            Some(SavedPlacement::Registered {
                media,
                library,
                publication,
                units,
            }) => {
                if *media == snapshot.subscribe.media_id
                    && library.to_string() == target_library_id
                    && units
                        .iter()
                        .map(coordinates)
                        .any(|candidate| candidate == unit)
                {
                    if *publication == domain::FilePublication::Published {
                        true
                    } else {
                        pending.insert(unit);
                        false
                    }
                } else {
                    invalidated.insert(unit);
                    false
                }
            }
            Some(SavedPlacement::Parked) => {
                invalidated.insert(unit);
                false
            }
            None if snapshot
                .reclassified_paths
                .contains(&(unit, path.to_owned())) =>
            {
                invalidated.insert(unit);
                false
            }
            None => {
                if let Some(scope) = &scope {
                    let resolved = resolver.resolve_path(Path::new(path))?;
                    matches!(scope.owner(&resolved, snapshot.kind), StrictOwner::Owned(owner) if owner.id == target_library_id)
                } else {
                    false
                }
            }
        };
        if owned {
            saved.replace(season, episode, fact.clone());
            if let Some(quality) = snapshot.saved.quality(path) {
                saved.set_quality(path.to_string(), quality.clone());
            }
        }
    }
    Ok(ResolvedSubscribeFacts {
        snapshot,
        target_library_id,
        saved,
        invalidated,
        pending,
    })
}

impl ResolvedSubscribeFacts<'_> {
    /// No path canonicalization or Store access; presence is supplied by the caller.
    pub fn evaluate(&self, is_file: &dyn Fn(&Path) -> bool) -> Result<SubscribeFacts, StoreError> {
        Ok(self
            .evaluate_presence(&|path| {
                if is_file(path) {
                    SubscribePathPresence::Present
                } else {
                    SubscribePathPresence::Missing
                }
            })?
            .facts)
    }

    pub fn evaluate_presence(
        &self,
        presence: &dyn Fn(&Path) -> SubscribePathPresence,
    ) -> Result<EvaluatedSubscribeFacts, StoreError> {
        use SubscribePathPresence::*;
        let snapshot = self.snapshot;
        let mut facts = SubscribeFacts::default();
        let mut missing = self.invalidated.clone();
        let mut uncertain = HashSet::new();
        let mut publishing = self.pending.clone();
        for (unit @ (season, episode), fact) in self.saved.entries() {
            let Some(path) = fact.path.as_deref() else {
                continue;
            };
            match presence(Path::new(path)) {
                Present => {
                    facts.replace(season, episode, fact.clone());
                    if let Some(quality) = self.saved.quality(path) {
                        facts.set_quality(path.to_owned(), quality.clone());
                    }
                }
                Missing => {
                    missing.insert(unit);
                }
                Unknown => {
                    uncertain.insert(unit);
                }
            }
        }
        let registered: HashSet<_> = snapshot
            .rows
            .iter()
            .map(|row| row.file.path.to_string_lossy().into_owned())
            .collect();
        for coverage in &snapshot.rows {
            // Ownership is the recorded Library, not a root-prefix guess.
            if coverage.file.library_id.to_string() != self.target_library_id {
                continue;
            }
            let units = coverage.units.iter().map(coordinates);
            if coverage.file.publication != domain::FilePublication::Published {
                publishing.extend(units);
                continue;
            }
            let path = coverage.file.path.to_string_lossy().into_owned();
            match presence(Path::new(&path)) {
                Present => {}
                Missing => {
                    missing.extend(units);
                    continue;
                }
                Unknown => {
                    uncertain.extend(units);
                    continue;
                }
            }
            let fact = QualityFact {
                score: coverage.file.filter_score.unwrap_or(0),
                path: Some(path.clone()),
            };
            for (season, episode) in units {
                let unregistered = facts
                    .get(season, episode)
                    .and_then(|f| f.path.as_deref())
                    .is_some_and(|old| !registered.contains(old));
                if unregistered {
                    facts.replace(season, episode, fact.clone());
                } else {
                    facts.upsert(season, episode, fact.clone());
                }
            }

            if let Some(quality_res) = snapshot.qualities.get(&coverage.file.file_id) {
                match quality_res {
                    Ok(quality) => facts.set_quality(path.clone(), quality.clone()),
                    Err(e) => {
                        return Err(StoreError::Invalid(format!(
                            "corrupt persisted quality: {e}"
                        )));
                    }
                }
            }
        }

        uncertain.retain(|&(season, episode)| facts.get(season, episode).is_none());
        publishing.retain(|&(season, episode)| facts.get(season, episode).is_none());
        missing.retain(|unit @ &(season, episode)| {
            facts.get(season, episode).is_none()
                && !uncertain.contains(unit)
                && !publishing.contains(unit)
        });
        let mut scoped = SubscribeFacts::default();
        for ((season, episode), fact) in facts.entries() {
            scoped.replace(season, episode, fact.clone());
            if let Some(path) = fact.path.as_deref()
                && let Some(quality) = facts.quality(path)
            {
                scoped.set_quality(path.to_string(), quality.clone());
            }
        }
        Ok(EvaluatedSubscribeFacts {
            facts: scoped,
            missing,
            uncertain,
            publishing,
        })
    }
}
