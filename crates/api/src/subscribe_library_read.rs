use domain::SubscribeFacts;
use domain::{Coverage, MediaKind, Subscribe};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    path::PathBuf,
};
use store::{StoreError, SubscribeLibrarySnapshot, SubscribePathPresence, SubscribeUnit};

use crate::management::ApiState;

/// Evaluate SubscribeFacts out-of-lock using an owned DB snapshot.
///
/// The ownership rule itself lives in `store::resolve_subscribe_facts`; this
/// module only supplies the presence seam so filesystem IO stays outside the
/// Store lock.
pub fn evaluate_subscribe_facts_out_of_lock(
    snapshot: &SubscribeLibrarySnapshot,
) -> Result<SubscribeFacts, StoreError> {
    evaluate_subscribe_facts_out_of_lock_with(snapshot, &crate::file_stat_read::LocalFileStatRead)
}

/// Evaluate SubscribeFacts out-of-lock using an owned DB snapshot and a file existence seam.
pub fn evaluate_subscribe_facts_out_of_lock_with(
    snapshot: &SubscribeLibrarySnapshot,
    files: &dyn crate::file_stat_read::FileStatRead,
) -> Result<SubscribeFacts, StoreError> {
    store::resolve_subscribe_facts(snapshot)?.evaluate(&|path| files.is_file(path))
}

/// An observed Subscribe facts result alongside the scoped read fingerprint
/// captured when the observation was taken.
#[derive(Clone, Debug)]
pub struct SubscribeLibraryObservation {
    pub facts: SubscribeFacts,
    pub(crate) saved_presence: HashMap<(SubscribeUnit, String), SubscribePathPresence>,
    pub(crate) missing: HashSet<SubscribeUnit>,
    pub(crate) uncertain: HashSet<SubscribeUnit>,
    pub(crate) publishing: HashSet<SubscribeUnit>,
    pub(crate) contradicted: Vec<store::RegisteredFact>,
    pub fingerprint: store::ReadFingerprint,
    pub snapshot: SubscribeLibrarySnapshot,
    pub library_id: String,
    pub library_root: std::path::PathBuf,
    pub ownership: store::LibraryOwnership,
}

/// Read subscribe library facts and observation context out of the Store lock.
pub fn observe_subscribe_library_facts(
    state: &ApiState,
    subscribe: &Subscribe,
    kind: MediaKind,
) -> Result<SubscribeLibraryObservation, String> {
    let snapshot = {
        let store = state.store.as_ref();
        store
            .subscribe_library_snapshot(subscribe, kind)
            .map_err(|e| e.to_string())?
    };

    let target_library_id = match snapshot.subscribe.library_id {
        Some(id) => id.to_string(),
        None => snapshot
            .ownership
            .default_for(snapshot.kind)
            .map(|lib| lib.id.clone())
            .ok_or_else(|| "目标 Library 不存在".to_string())?,
    };

    let target_library = snapshot
        .ownership
        .library(&target_library_id)
        .ok_or_else(|| "目标 Library 不存在".to_string())?;

    let library_root = target_library
        .root_paths
        .first()
        .cloned()
        .unwrap_or_default();

    let seen = RefCell::new(HashMap::<PathBuf, SubscribePathPresence>::new());
    let presence = |path: &std::path::Path| {
        *seen
            .borrow_mut()
            .entry(path.to_path_buf())
            .or_insert_with(|| observed_presence(state, &target_library.root_paths, path))
    };
    let store::EvaluatedSubscribeFacts {
        facts,
        saved_presence,
        missing,
        uncertain,
        publishing,
        contradicted,
    } = store::resolve_subscribe_facts(&snapshot)
        .and_then(|resolved| resolved.evaluate_presence(&presence))
        .map_err(|e| e.to_string())?;

    {
        let store = state.store.as_ref();
        if !store
            .subscribe_snapshot_is_current(&snapshot, &Default::default())
            .map_err(|e| e.to_string())?
        {
            return Err("Library 配置或台账在观察期间已变更，放弃本次读取".into());
        }
    }

    Ok(SubscribeLibraryObservation {
        facts,
        saved_presence,
        missing,
        uncertain,
        publishing,
        contradicted,
        fingerprint: snapshot.fingerprint.clone(),
        library_id: target_library_id,
        library_root,
        ownership: snapshot.ownership.clone(),
        snapshot,
    })
}

fn owning_root<'a>(
    roots: &'a [PathBuf],
    resolved_path: &std::path::Path,
) -> Option<(&'a PathBuf, PathBuf)> {
    let mut best: Option<(usize, &'a PathBuf, PathBuf)> = None;
    let mut ambiguous = false;
    for root in roots {
        let Ok(resolved_root) = store::LibraryPathScope::resolve_path(root) else {
            return None;
        };
        if !resolved_path.starts_with(&resolved_root) {
            continue;
        }
        let depth = resolved_root.components().count();
        match &best {
            Some((best_depth, _, _)) if *best_depth > depth => {}
            Some((best_depth, prev, _)) if *best_depth == depth => {
                if *prev != root {
                    ambiguous = true;
                }
            }
            _ => {
                best = Some((depth, root, resolved_root));
                ambiguous = false;
            }
        }
    }
    if ambiguous {
        None
    } else {
        best.map(|(_, root, resolved_root)| (root, resolved_root))
    }
}

fn observed_presence(
    state: &ApiState,
    roots: &[PathBuf],
    path: &std::path::Path,
) -> SubscribePathPresence {
    match state.file_stats.metadata(path) {
        Ok(meta) if meta.is_file() => SubscribePathPresence::Present,
        Ok(_) => SubscribePathPresence::Missing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let Ok(resolved_before) = store::LibraryPathScope::resolve_path(path) else {
                return SubscribePathPresence::Unknown;
            };
            let Some((root, resolved_root_before)) = owning_root(roots, &resolved_before) else {
                return SubscribePathPresence::Unknown;
            };
            if let Err(error) = state.library_files.readable_root(root) {
                tracing::debug!(root = %root.display(), path = %path.display(), %error, "订阅文件所属根目录不可读");
                return SubscribePathPresence::Unknown;
            }
            let Ok(resolved_after) = store::LibraryPathScope::resolve_path(path) else {
                return SubscribePathPresence::Unknown;
            };
            let Ok(resolved_root_after) = store::LibraryPathScope::resolve_path(root) else {
                return SubscribePathPresence::Unknown;
            };
            if resolved_after != resolved_before || resolved_root_after != resolved_root_before {
                return SubscribePathPresence::Unknown;
            }
            match state.file_stats.metadata(path) {
                Ok(meta) if meta.is_file() => SubscribePathPresence::Present,
                Ok(_) => SubscribePathPresence::Missing,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    SubscribePathPresence::Missing
                }
                Err(error) => {
                    tracing::debug!(path = %path.display(), %error, "复核期间无法确认订阅文件是否存在");
                    SubscribePathPresence::Unknown
                }
            }
        }
        Err(error) => {
            tracing::debug!(path = %path.display(), %error, "无法确认订阅文件是否存在");
            SubscribePathPresence::Unknown
        }
    }
}

impl SubscribeLibraryObservation {
    pub(crate) fn unconfirmed_units(&self) -> impl Iterator<Item = &SubscribeUnit> {
        self.uncertain.iter().chain(&self.publishing)
    }

    pub(crate) fn unit_unconfirmed(&self, unit: &SubscribeUnit) -> bool {
        self.uncertain.contains(unit) || self.publishing.contains(unit)
    }

    pub(crate) fn uncertain_in_scope(&self, subscribe: &Subscribe) -> bool {
        self.unconfirmed_units()
            .any(|unit| tracks_unit(subscribe, *unit))
    }

    pub(crate) fn read_failed_in_scope(&self, subscribe: &Subscribe) -> bool {
        self.uncertain
            .iter()
            .any(|unit| tracks_unit(subscribe, *unit))
    }
}

pub(crate) fn tracks_unit(subscribe: &Subscribe, unit: SubscribeUnit) -> bool {
    match (subscribe.coverage.clone(), unit) {
        (Coverage::Movie, (None, None)) => true,
        (
            Coverage::Tv {
                season,
                episode_from,
                episode_to,
            },
            (Some(s), Some(ep)),
        ) => s == season && ep >= episode_from && episode_to.is_none_or(|to| ep <= to),
        _ => false,
    }
}

/// Read subscribe library facts out of the Store lock.
///
/// Synchronous function; callers are already running in a blocking worker or background task.
/// Takes one owned DB snapshot under the lock and resolves file existence outside it.
pub fn read_subscribe_library_facts(
    state: &ApiState,
    subscribe: &Subscribe,
    kind: MediaKind,
) -> Result<SubscribeFacts, String> {
    observe_subscribe_library_facts(state, subscribe, kind).map(|obs| obs.facts)
}
