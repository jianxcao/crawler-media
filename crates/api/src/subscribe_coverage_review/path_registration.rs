//! Consume durable `pending_path_registration_reviews` rows by finding
//! non-wash-cut subscriptions (`completed`, `active`, or `paused`) whose saved
//! `subscribe_facts.path_key` matches the registered path (indexed via
//! `subscribe_facts_path_key_idx`). When the currently published ledger row
//! (or the last published snapshot recorded for this review generation)
//! explicitly no longer covers a saved episode or whole-movie fact, delete that
//! exact fact atomically (enqueueing a coverage recheck only for `completed`).
//! Otherwise, enqueue a durable `subscribe_coverage_rechecks` entry for
//! `completed` subscriptions before acknowledging the path review by
//! `(path_key, generation)`.

use std::collections::{HashMap, HashSet};

use domain::{FilePublication, MediaKind, Subscribe, SubscribeId};
use store::{PathRegistrationReview, PublishedCoverage, RegisteredFact, StoreError};

use super::{BATCH, DEFAULT_REVIEW_BATCH, RETRY_MS, writes_are_admitted};
use crate::{ApiState, completion};

pub(crate) fn recover_path_registration_reviews(
    state: &ApiState,
    now_ms: i64,
) -> Result<usize, StoreError> {
    if !writes_are_admitted(state) {
        return Ok(0);
    }
    let reviews = state.store.due_path_registration_reviews(now_ms, BATCH)?;
    let mut processed = 0usize;
    let mut first_error = None;
    for review in &reviews {
        if !writes_are_admitted(state) {
            break;
        }
        match process_review(state, review, now_ms) {
            Ok(enqueued_ids) => {
                if !writes_are_admitted(state) {
                    break;
                }
                match completion::admitted_effect(state, || {
                    state
                        .store
                        .acknowledge_path_registration_review(&review.path_key, review.generation)
                }) {
                    Ok(_) => processed += 1,
                    Err(error) => {
                        first_error.get_or_insert(error);
                        if !writes_are_admitted(state) {
                            break;
                        }
                        continue;
                    }
                }
                for subscribe_id in enqueued_ids {
                    if !writes_are_admitted(state) {
                        break;
                    }
                    completion::recover_recheck_for(state, subscribe_id, now_ms);
                }
            }
            Err(error) => {
                if !writes_are_admitted(state) {
                    break;
                }
                tracing::warn!(
                    path_key = %review.path_key,
                    generation = review.generation,
                    %error,
                    "路径重新登记覆盖复查延后"
                );
                first_error.get_or_insert(error);
                if let Err(defer_error) = completion::admitted_effect(state, || {
                    state.store.defer_path_registration_review(
                        &review.path_key,
                        review.generation,
                        now_ms.saturating_add(RETRY_MS),
                    )
                }) {
                    tracing::warn!(
                        path_key = %review.path_key,
                        generation = review.generation,
                        error = %defer_error,
                        "路径重新登记复查退避写入失败，保留持久任务"
                    );
                }
            }
        }
    }
    first_error.map_or(Ok(processed), Err)
}

fn ensure_not_frozen(state: &ApiState, media_id: domain::MediaId) -> Result<(), StoreError> {
    if state.store.subscribe_coverage_review_frozen(media_id)? {
        return Err(StoreError::Conflict("media merge in progress".into()));
    }
    Ok(())
}

fn ensure_review_ready(
    state: &ApiState,
    review: &PathRegistrationReview,
    subscribe_media_id: domain::MediaId,
    coverage_media_id: domain::MediaId,
) -> Result<(), StoreError> {
    ensure_not_frozen(state, subscribe_media_id)?;
    ensure_not_frozen(state, coverage_media_id)?;
    ensure_generation_current(state, review)
}

fn ensure_generation_current(
    state: &ApiState,
    review: &PathRegistrationReview,
) -> Result<(), StoreError> {
    if !state
        .store
        .path_registration_review_is_current(&review.path_key, review.generation)?
    {
        return Err(StoreError::Conflict(
            "path registration review generation changed".into(),
        ));
    }
    Ok(())
}

fn coverage_covers_fact(
    coverage: &PublishedCoverage,
    subscribe: &Subscribe,
    target_library_id: &str,
    fact: &RegisteredFact,
) -> bool {
    if coverage.media_id != subscribe.media_id
        || coverage.library_id.to_string() != target_library_id
    {
        return false;
    }
    coverage.units.iter().any(|unit| match fact.unit {
        (None, None) => unit.is_whole(),
        (Some(season), Some(episode)) => {
            !unit.is_whole()
                && u32::try_from(unit.season).ok() == Some(season)
                && u32::try_from(unit.episode).ok() == Some(episode)
        }
        _ => false,
    })
}

fn resolve_target_library(
    state: &ApiState,
    subscribe: &Subscribe,
    default_libraries: &mut HashMap<MediaKind, Option<String>>,
) -> Result<String, StoreError> {
    if let Some(id) = subscribe.library_id {
        return Ok(id.to_string());
    }
    let Some(media) = state.store.get_media(subscribe.media_id)? else {
        return Err(StoreError::Missing(format!("Media {}", subscribe.media_id)));
    };
    let cached = match default_libraries.get(&media.kind) {
        Some(value) => value.clone(),
        None => {
            let value = state
                .store
                .default_library(media.kind)?
                .map(|library| library.id);
            default_libraries.insert(media.kind, value.clone());
            value
        }
    };
    cached.ok_or_else(|| StoreError::Missing("target Library".into()))
}

fn apply_published_review(
    state: &ApiState,
    review: &PathRegistrationReview,
    coverage: &PublishedCoverage,
    subscribe: &Subscribe,
    default_libraries: &mut HashMap<MediaKind, Option<String>>,
    now_ms: i64,
) -> Result<bool, StoreError> {
    ensure_review_ready(state, review, subscribe.media_id, coverage.media_id)?;
    let target_library_id = resolve_target_library(state, subscribe, default_libraries)?;
    let Some(policy_revision) = state.store.subscribe_policy_revision(subscribe.id)? else {
        return Ok(false);
    };
    let fact_rows = state
        .store
        .load_registered_subscribe_facts(subscribe.id, &review.path_key)?;
    let stale_facts: Vec<RegisteredFact> = fact_rows
        .into_iter()
        .filter(|fact| {
            state.store.recorded_path_key(&fact.path) == review.path_key
                && !coverage_covers_fact(coverage, subscribe, &target_library_id, fact)
        })
        .collect();
    if stale_facts.is_empty() {
        if subscribe.tracking_state != completion::COMPLETED {
            return Ok(false);
        }
        ensure_review_ready(state, review, subscribe.media_id, coverage.media_id)?;
        return completion::admitted_effect(state, || {
            state
                .store
                .enqueue_subscribe_coverage_recheck(subscribe, None, now_ms)
        });
    }
    let guard = state.subscribe_guard(subscribe.id);
    let Some(_guard) = guard.try_lock() else {
        return Err(StoreError::WriteBusy);
    };
    if state.subscribe_is_deleting(subscribe.id) {
        return Err(StoreError::Conflict(
            "Subscribe deletion is still in progress".into(),
        ));
    }
    ensure_review_ready(state, review, subscribe.media_id, coverage.media_id)?;
    let deleted = completion::admitted_effect(state, || {
        state.store.delete_registered_subscribe_facts(
            subscribe.id,
            subscribe.media_id,
            policy_revision,
            &stale_facts,
            now_ms,
        )
    })?;
    if deleted > 0 {
        return Ok(subscribe.tracking_state == completion::COMPLETED);
    }
    // Zero rows deleted: re-read subscribe and facts to decide whether to retry.
    let Some(current_sub) = state.store.get_subscribe(subscribe.id)? else {
        return Ok(false);
    };
    if current_sub.media_id != subscribe.media_id {
        return Err(StoreError::Conflict(
            "subscribe media changed during path registration review".into(),
        ));
    }
    if !matches!(
        current_sub.tracking_state.as_str(),
        "completed" | "active" | "paused"
    ) || current_sub.wash_cut
    {
        return Ok(false);
    }
    let current_facts = state
        .store
        .load_registered_subscribe_facts(subscribe.id, &review.path_key)?;
    let still_stale = current_facts.iter().any(|fact| {
        state.store.recorded_path_key(&fact.path) == review.path_key
            && !coverage_covers_fact(coverage, &current_sub, &target_library_id, fact)
    });
    if still_stale {
        return Err(StoreError::Conflict(
            "stale subscribe fact changed concurrently".into(),
        ));
    }
    if current_sub.tracking_state != completion::COMPLETED {
        return Ok(false);
    }
    completion::admitted_effect(state, || {
        state
            .store
            .enqueue_subscribe_coverage_recheck(&current_sub, None, now_ms)
    })
}

fn process_review(
    state: &ApiState,
    review: &PathRegistrationReview,
    now_ms: i64,
) -> Result<Vec<SubscribeId>, StoreError> {
    let current_file = state.store.file_coverage_by_path(&review.path_key)?;
    ensure_generation_current(state, review)?;
    if let Some(file) = &current_file
        && file.file.publication != FilePublication::Published
    {
        return Err(StoreError::Conflict(
            "path registration publication is incomplete".into(),
        ));
    }
    let authoritative_coverage = current_file
        .as_ref()
        .map(|file| PublishedCoverage {
            file_id: file.file.file_id,
            media_id: file.file.media_id,
            library_id: file.file.library_id,
            units: file.units.clone(),
        })
        .or_else(|| review.published_coverage.clone());
    if let Some(coverage) = &authoritative_coverage {
        ensure_not_frozen(state, coverage.media_id)?;
    }
    let mut seen = HashSet::new();
    let mut enqueued = Vec::new();
    let mut default_libraries = HashMap::new();
    let mut first_error = None;
    let mut after_id = None;
    loop {
        if !writes_are_admitted(state) {
            return Err(StoreError::WriteBusy);
        }
        let page = state.store.subscribes_for_fact_path_page(
            &review.path_key,
            after_id,
            DEFAULT_REVIEW_BATCH,
        )?;
        let page_len = page.len();
        for subscribe in page {
            after_id = Some(subscribe.id);
            if !seen.insert(subscribe.id) {
                continue;
            }
            if state.subscribe_is_deleting(subscribe.id) {
                first_error.get_or_insert_with(|| {
                    StoreError::Conflict("Subscribe deletion is still in progress".into())
                });
                continue;
            }
            if let Err(error) = ensure_not_frozen(state, subscribe.media_id) {
                first_error.get_or_insert(error);
                continue;
            }
            let result = match &authoritative_coverage {
                Some(coverage) => apply_published_review(
                    state,
                    review,
                    coverage,
                    &subscribe,
                    &mut default_libraries,
                    now_ms,
                ),
                None if subscribe.tracking_state == completion::COMPLETED => {
                    completion::admitted_effect(state, || {
                        state
                            .store
                            .enqueue_subscribe_coverage_recheck(&subscribe, None, now_ms)
                    })
                }
                None => Ok(false),
            };
            match result {
                Ok(true) => enqueued.push(subscribe.id),
                Ok(false) => {}
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        if page_len < DEFAULT_REVIEW_BATCH {
            break;
        }
    }
    if let Some(error) = first_error {
        return Err(error);
    }
    Ok(enqueued)
}
