//! Apply a committed file reclassification to the original Subscribe scope.
//! The Library review stays durable until Subscribe-side cleanup succeeds.

use crate::{ApiState, completion, subscribe_library_read};
use domain::{LedgerId, MediaKind, Subscribe};
use store::{StoreError, SubscribeCoverageReview};

const BATCH: usize = 32;
const RETRY_MS: i64 = 30_000;

fn writes_are_admitted(state: &ApiState) -> bool {
    state
        .require_writable()
        .and_then(|_| state.require_write_admitted())
        .is_ok()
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
        apply_or_defer(state, review, now_ms);
    }
    Ok(reviews.len())
}

fn apply_or_defer(state: &ApiState, review: &SubscribeCoverageReview, now_ms: i64) {
    if !writes_are_admitted(state) {
        return;
    }
    let result = apply_review(state, review).and_then(|()| {
        if writes_are_admitted(state) {
            state.store.acknowledge_subscribe_coverage_review(review)?;
        }
        Ok(())
    });
    if let Err(error) = result {
        if !writes_are_admitted(state) {
            return;
        }
        tracing::warn!(review_id=review.id, %error, "订阅覆盖复查延后");
        if let Err(error) = state
            .store
            .defer_subscribe_coverage_review(review, now_ms.saturating_add(RETRY_MS))
        {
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

fn apply_to_subscribe(
    state: &ApiState,
    review: &SubscribeCoverageReview,
    subscribe: &Subscribe,
    kind: MediaKind,
) -> Result<(), StoreError> {
    let reviewed_library = review.library_id.to_string();
    if state.subscribe_is_deleting(subscribe.id) {
        // The reservation can roll back. Only actual deletion removes the
        // candidate; hold the durable event across this temporary state.
        return Err(StoreError::Conflict(
            "Subscribe deletion is still in progress".into(),
        ));
    }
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
    // The path may have been claimed back by the original Media since the
    // event, and a higher-scoring copy can still win the observation.
    let old_valid = valid.and_then(|fact| fact.path.as_deref()) == Some(review.path.as_str())
        || observation.snapshot.rows.iter().any(|row| {
            row.file.library_id == review.library_id
                && row.file.path.to_string_lossy() == review.path
                && row.file.publication == domain::FilePublication::Published
                && row.units.iter().any(|unit| {
                    (
                        u32::try_from(unit.season).ok(),
                        u32::try_from(unit.episode).ok(),
                    ) == review.unit
                })
        });
    let lost = valid.is_none();
    let reactivated = {
        let guard = state.subscribe_guard(subscribe.id);
        let Some(_guard) = guard.try_lock() else {
            return Err(StoreError::WriteBusy);
        };
        let Some(current) = state.store.get_subscribe(subscribe.id)? else {
            return Ok(());
        };
        if state.subscribe_is_deleting(subscribe.id) {
            return Err(StoreError::Conflict(
                "Subscribe deletion is still in progress".into(),
            ));
        }
        if current != *subscribe
            || !state
                .store
                .subscribe_snapshot_is_current(&observation.snapshot, &Default::default())?
        {
            return Err(StoreError::Conflict(
                "Subscribe coverage changed during reclassification".into(),
            ));
        }
        if !writes_are_admitted(state) {
            return Err(StoreError::WriteBusy);
        }
        let invalidate = !old_valid
            && observation
                .snapshot
                .saved
                .get(season, episode)
                .and_then(|fact| fact.path.as_deref())
                == Some(review.path.as_str());
        let reactivate =
            lost && !current.wash_cut && current.tracking_state == completion::COMPLETED;
        if invalidate || reactivate {
            state
                .store
                .apply_subscribe_coverage_review(&current, review, invalidate, reactivate)?;
        }
        if reactivate || (lost && !current.wash_cut && current.tracking_state == "active") {
            // Do not clear the notice for a still-completed subscription if
            // the previous CAS failed. A retry can finish this App write once
            // the confirmed loss has already restored active tracking.
            state
                .store
                .delete_setting(&completion::completion_notice_key(current.id))?;
        }
        reactivate
    };
    if reactivated {
        crate::subscribe_job_sync::sync_now_best_effort(state, subscribe.id);
    }
    Ok(())
}
