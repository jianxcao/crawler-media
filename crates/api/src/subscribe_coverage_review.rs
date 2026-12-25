//! Apply a committed file reclassification to the original Subscribe scope.
//! The Library review stays durable until Subscribe-side cleanup succeeds.

#[path = "subscribe_coverage_review/default_and_detached.rs"]
mod default_and_detached;
#[path = "subscribe_coverage_review/path_registration.rs"]
mod path_registration;
#[path = "subscribe_coverage_review/root_ownership.rs"]
mod root_ownership;

pub(crate) use default_and_detached::{recover_default_changes, recover_detached_reviews};
use path_registration::recover_path_registration_reviews;
pub(crate) use root_ownership::recover_root_ownership_changes;

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use crate::{ApiState, completion, subscribe_library_read};
use domain::{LedgerId, MediaKind, Subscribe};
use store::{StoreError, SubscribeCoverageReview};

const BATCH: usize = 32;
const RETRY_MS: i64 = 30_000;
const DEFAULT_REVIEW_BATCH: usize = 64;
const DEFAULT_RETRY_BATCH: usize = 32;

struct CoverageSweep(Arc<AtomicBool>);

impl CoverageSweep {
    fn reserve(state: &ApiState) -> Option<Self> {
        let running = &state.subscribe_coverage_sweep;
        running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self(Arc::clone(running)))
    }
}

impl Drop for CoverageSweep {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn writes_are_admitted(state: &ApiState) -> bool {
    !state.job_loop_control().is_stopping()
        && state
            .require_writable()
            .and_then(|_| state.require_write_admitted())
            .is_ok()
}

pub(crate) fn spawn_recovery(state: &ApiState, now_ms: i64) {
    if state.job_loop_control().is_stopping() {
        return;
    }
    let Some(permit) = CoverageSweep::reserve(state) else {
        return;
    };
    let worker = state.clone();
    let handle = tokio::task::spawn_blocking(move || {
        run_recovery_reserved(&worker, now_ms, permit);
    });
    state.job_loop_control().track_worker(handle);
}

pub(crate) fn recover_sync(state: &ApiState, now_ms: i64) -> Result<usize, StoreError> {
    match CoverageSweep::reserve(state) {
        Some(permit) => Ok(run_recovery_reserved(state, now_ms, permit)),
        None => Ok(0),
    }
}

fn run_recovery_reserved(state: &ApiState, now_ms: i64, _permit: CoverageSweep) -> usize {
    let mut processed = 0usize;
    match recover_due(state, now_ms) {
        Ok(count) => processed += count,
        Err(error) => {
            tracing::warn!(stage = "Subscribe coverage review", %error, "Durable reference recovery deferred");
        }
    }
    match recover_default_changes(state, now_ms) {
        Ok(count) => processed += count,
        Err(error) => {
            tracing::warn!(stage = "Default library Subscribe review", %error, "Durable reference recovery deferred");
        }
    }
    match recover_root_ownership_changes(state, now_ms) {
        Ok(count) => processed += count,
        Err(error) => {
            tracing::warn!(stage = "Root ownership Subscribe review", %error, "Durable reference recovery deferred");
        }
    }
    match recover_path_registration_reviews(state, now_ms) {
        Ok(count) => processed += count,
        Err(error) => {
            tracing::warn!(stage = "Path registration Subscribe review", %error, "Durable reference recovery deferred");
        }
    }
    match recover_detached_reviews(state, now_ms) {
        Ok(count) => processed += count,
        Err(error) => {
            tracing::warn!(stage = "Detached Subscribe review", %error, "Durable reference recovery deferred");
        }
    }
    processed
}

pub(crate) fn for_files(state: &ApiState, files: &[LedgerId]) {
    if !writes_are_admitted(state) {
        return;
    }
    let now = crate::job_loop::unix_now().saturating_mul(1_000);
    let mut budget = BATCH;
    for file in files {
        if budget == 0 {
            break;
        }
        match state
            .store
            .due_subscribe_coverage_reviews(now, budget, Some(*file))
        {
            Ok(reviews) => {
                budget -= reviews.len();
                for review in &reviews {
                    apply_or_defer(state, review, now);
                }
            }
            Err(error) => {
                tracing::warn!(file_id=%file, %error, "读取订阅覆盖复查任务失败，保留待重试")
            }
        }
    }
}

pub(crate) fn recover_due(state: &ApiState, now_ms: i64) -> Result<usize, StoreError> {
    if !writes_are_admitted(state) {
        return Ok(0);
    }
    let reviews = state
        .store
        .due_subscribe_coverage_reviews(now_ms, BATCH, None)?;
    for review in &reviews {
        if !writes_are_admitted(state) {
            break;
        }
        apply_or_defer(state, review, now_ms);
    }
    Ok(reviews.len())
}

fn apply_or_defer(state: &ApiState, review: &SubscribeCoverageReview, now_ms: i64) {
    if !writes_are_admitted(state) {
        return;
    }
    let result = apply_review(state, review).and_then(|()| {
        completion::admitted_effect(state, || {
            state.store.acknowledge_subscribe_coverage_review(review)
        })
    });
    if let Err(error) = result {
        if !writes_are_admitted(state) {
            return;
        }
        tracing::warn!(review_id=review.id, %error, "订阅覆盖复查延后");
        if let Err(error) = completion::admitted_effect(state, || {
            state
                .store
                .defer_subscribe_coverage_review(review, now_ms.saturating_add(RETRY_MS))
        }) {
            tracing::warn!(review_id=review.id, %error, "订阅覆盖复查退避写入失败，保留持久任务");
        }
    }
}

fn apply_review(state: &ApiState, review: &SubscribeCoverageReview) -> Result<(), StoreError> {
    if state
        .store
        .subscribe_coverage_review_frozen(review.media_id)?
    {
        return Err(StoreError::Conflict(
            "Media merge is still in progress".into(),
        ));
    }
    let candidates = state.store.list_subscribes_for_media(review.media_id)?;
    if candidates.is_empty() {
        return Ok(());
    }
    let Some(media) = state.store.get_media(review.media_id)? else {
        return Err(StoreError::Missing(format!("Media {}", review.media_id)));
    };
    let mut default_library: Option<Option<String>> = None;
    let reviewed_library = review.library_id.to_string();
    let mut first_error = None;
    for subscribe in candidates {
        if !subscribe_library_read::tracks_unit(&subscribe, review.unit) {
            continue;
        }
        let target = match subscribe.library_id {
            Some(id) => Some(id.to_string()),
            None => match &default_library {
                Some(id) => id.clone(),
                None => match state.store.default_library(media.kind) {
                    Ok(library) => {
                        let id = library.map(|library| library.id);
                        default_library = Some(id.clone());
                        id
                    }
                    Err(error) => {
                        first_error.get_or_insert(error);
                        default_library = Some(None);
                        continue;
                    }
                },
            },
        };
        if target.as_deref() != Some(reviewed_library.as_str()) {
            continue;
        }
        if let Err(error) = apply_to_subscribe(state, review, &subscribe, media.kind) {
            // One busy or unobservable subscription must not block other
            // subscriptions. Keep the durable review for the failed candidate.
            first_error.get_or_insert(error);
        }
    }
    first_error.map_or(Ok(()), Err)
}

struct CoverageReviewObservation {
    observation: subscribe_library_read::SubscribeLibraryObservation,
    old_valid: bool,
    lost: bool,
    lost_required: bool,
    unit_catalog: Option<store::SubscribeCompletionCatalog>,
}

fn observe_coverage_review(
    state: &ApiState,
    review: &SubscribeCoverageReview,
    subscribe: &Subscribe,
    kind: MediaKind,
    review_path_key: &str,
) -> Result<CoverageReviewObservation, StoreError> {
    let reviewed_library = review.library_id.to_string();
    let observation =
        subscribe_library_read::observe_subscribe_library_facts(state, subscribe, kind)
            .map_err(StoreError::Invalid)?;
    if observation.library_id != reviewed_library {
        return Err(StoreError::Conflict(
            "Subscribe target Library changed during coverage review".into(),
        ));
    }
    if observation.unit_unconfirmed(&review.unit) {
        return Err(StoreError::Conflict(
            "replacement Library file cannot be observed yet".into(),
        ));
    }
    let (season, episode) = review.unit;
    let valid = observation.facts.get(season, episode);
    let old_saved_presence = if !review.exclude_saved_path {
        observation
            .saved_presence
            .iter()
            .find(|((unit, path), _)| {
                *unit == review.unit && state.store.recorded_path_key(path) == review_path_key
            })
            .map(|(_, &presence)| presence)
    } else {
        None
    };
    if !review.exclude_saved_path
        && old_saved_presence == Some(store::SubscribePathPresence::Unknown)
    {
        return Err(StoreError::Conflict(
            "saved path cannot be observed yet".into(),
        ));
    }
    // The path may have been claimed back by the original Media since the
    // event, and a higher-scoring copy can still win the observation.
    let old_valid = old_saved_presence == Some(store::SubscribePathPresence::Present)
        || valid
            .and_then(|fact| fact.path.as_deref())
            .is_some_and(|path| state.store.recorded_path_key(path) == review_path_key)
        || observation.snapshot.rows.iter().any(|row| {
            row.file.library_id == review.library_id
                && state
                    .store
                    .recorded_path_key(&row.file.path.to_string_lossy())
                    == review_path_key
                && row.file.publication == domain::FilePublication::Published
                && row.file.presence == domain::FilePresence::Present
                && row.units.iter().any(|unit| {
                    (
                        u32::try_from(unit.season).ok(),
                        u32::try_from(unit.episode).ok(),
                    ) == review.unit
                })
        });
    let lost = valid.is_none();
    let (lost_required, unit_catalog) =
        if lost && !subscribe.wash_cut && subscribe.tracking_state == completion::COMPLETED {
            let requirement =
                completion::completed_unit_requirement(state, subscribe, review.unit)?;
            (requirement.required, requirement.catalog)
        } else {
            (true, None)
        };
    Ok(CoverageReviewObservation {
        observation,
        old_valid,
        lost,
        lost_required,
        unit_catalog,
    })
}

fn commit_coverage_review(
    state: &ApiState,
    review: &SubscribeCoverageReview,
    subscribe: &Subscribe,
    review_path_key: &str,
    observed: &CoverageReviewObservation,
) -> Result<bool, StoreError> {
    let (season, episode) = review.unit;
    let guard = state.subscribe_guard(subscribe.id);
    let Some(_guard) = guard.try_lock() else {
        return Err(StoreError::WriteBusy);
    };
    let Some(current) = state.store.get_subscribe(subscribe.id)? else {
        return Ok(false);
    };
    if state.subscribe_is_deleting(subscribe.id) {
        return Err(StoreError::Conflict(
            "Subscribe deletion is still in progress".into(),
        ));
    }
    if !state.store.subscribe_coverage_review_is_current(review)? {
        return Ok(false);
    }
    if current != *subscribe
        || !state
            .store
            .subscribe_snapshot_is_current(&observed.observation.snapshot, &Default::default())?
        || observed
            .unit_catalog
            .as_ref()
            .is_some_and(|key| !completion::catalog_is_current(state, key).unwrap_or(false))
    {
        return Err(StoreError::Conflict(
            "Subscribe coverage changed during reclassification".into(),
        ));
    }
    if !writes_are_admitted(state) {
        return Err(StoreError::WriteBusy);
    }
    let observed_path = (!observed.old_valid)
        .then(|| {
            observed
                .observation
                .snapshot
                .saved
                .get(season, episode)
                .and_then(|fact| fact.path.as_deref())
                .filter(|path| state.store.recorded_path_key(path) == review_path_key)
        })
        .flatten();
    let reactivate = observed.lost
        && observed.lost_required
        && !current.wash_cut
        && current.tracking_state == completion::COMPLETED;
    if observed_path.is_some() || reactivate {
        let check = state.clone();
        state.writers.with_write_admission(
            std::time::Duration::ZERO,
            move || completion::ensure_writes_public(&check),
            || {
                state.store.apply_subscribe_coverage_review(
                    &current,
                    review,
                    observed_path,
                    reactivate,
                )
            },
        )??;
    }
    if reactivate {
        completion::flush_notice_cleanup_locked(state, current.id)?;
    } else if observed.lost && !current.wash_cut && current.tracking_state == "active" {
        // Do not clear the notice for a still-completed subscription if
        // the previous CAS failed. A retry can finish this App write once
        // the confirmed loss has already restored active tracking.
        if state.store.subscribe_notice_cleanup_pending(current.id)? {
            completion::flush_notice_cleanup_locked(state, current.id)?;
        } else {
            completion::admitted_effect(state, || {
                state
                    .store
                    .delete_setting(&completion::completion_notice_key(current.id))
            })?;
        }
    }
    Ok(reactivate)
}

fn apply_to_subscribe(
    state: &ApiState,
    review: &SubscribeCoverageReview,
    subscribe: &Subscribe,
    kind: MediaKind,
) -> Result<(), StoreError> {
    if state.subscribe_is_deleting(subscribe.id) {
        // The reservation can roll back. Only actual deletion removes the
        // candidate; hold the durable event across this temporary state.
        return Err(StoreError::Conflict(
            "Subscribe deletion is still in progress".into(),
        ));
    }
    let review_path_key = state.store.recorded_path_key(&review.path);
    let observed = observe_coverage_review(state, review, subscribe, kind, &review_path_key)?;
    if commit_coverage_review(state, review, subscribe, &review_path_key, &observed)? {
        crate::subscribe_job_sync::sync_now_best_effort(state, subscribe.id);
    }
    Ok(())
}
