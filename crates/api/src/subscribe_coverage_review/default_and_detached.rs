//! Default-library switch and detached-library completed-subscription reviews.
//! Every Library/Subscribe mutation is gated by write admission; file
//! observation always runs outside writer locks and admission closures.

use std::time::Duration;

use domain::{Coverage, MediaKind, Subscribe, SubscribeId};
use store::{DefaultLibraryReview, DetachedSubscribeReview, StoreError};

use super::{BATCH, DEFAULT_RETRY_BATCH, DEFAULT_REVIEW_BATCH, RETRY_MS, writes_are_admitted};
use crate::{ApiState, completion};

/// Process due per-subscription retries (up to 32) and one cursor page (up to 64)
/// per pending default-library switch. Individual observation failures are
/// deferred 30s without blocking later rows.
pub(crate) fn recover_default_changes(state: &ApiState, now_ms: i64) -> Result<usize, StoreError> {
    if !writes_are_admitted(state) {
        return Ok(0);
    }
    let pending = state.store.pending_default_library_reviews()?;
    let mut processed = 0usize;
    let mut first_error = None;
    for review in pending {
        if !writes_are_admitted(state) {
            break;
        }
        let current_default = state.store.default_library(review.kind)?.map(|lib| lib.id);
        if current_default.as_deref() != Some(review.target_library_id.as_str()) {
            continue;
        }
        let mut reactivated = Vec::new();
        let retry_stopped = process_default_retries(
            state,
            &review,
            now_ms,
            &mut processed,
            &mut reactivated,
            &mut first_error,
        )?;
        let page_stopped = if !retry_stopped && !review.scan_finished {
            process_default_page(
                state,
                &review,
                now_ms,
                &mut processed,
                &mut reactivated,
                &mut first_error,
            )?
        } else {
            false
        };
        for id in reactivated {
            crate::subscribe_job_sync::sync_now_best_effort(state, id);
        }
        if !retry_stopped
            && !page_stopped
            && writes_are_admitted(state)
            && let Err(error) = completion::admitted_effect(state, || {
                state
                    .store
                    .complete_default_library_review(review.kind, &review.generation)
            })
        {
            first_error.get_or_insert(error);
            if !writes_are_admitted(state) {
                break;
            }
        }
    }
    first_error.map_or(Ok(processed), Err)
}

fn default_review_is_current(state: &ApiState, review: &DefaultLibraryReview) -> bool {
    state
        .store
        .default_library_review_is_current(
            review.kind,
            &review.generation,
            &review.target_library_id,
        )
        .unwrap_or(false)
}

fn clear_retry_admitted(
    state: &ApiState,
    review: &DefaultLibraryReview,
    subscribe_id: SubscribeId,
) -> Result<(), StoreError> {
    completion::admitted_effect(state, || {
        state
            .store
            .clear_default_library_retry(review.kind, &review.generation, subscribe_id)
    })
    .map(|_| ())
}

fn process_default_retries(
    state: &ApiState,
    review: &DefaultLibraryReview,
    now_ms: i64,
    processed: &mut usize,
    reactivated: &mut Vec<SubscribeId>,
    first_error: &mut Option<StoreError>,
) -> Result<bool, StoreError> {
    let due_ids = state.store.due_default_library_retries(
        review.kind,
        &review.generation,
        now_ms,
        DEFAULT_RETRY_BATCH,
    )?;
    for subscribe_id in due_ids {
        if !writes_are_admitted(state) {
            return Ok(true);
        }
        let Some(subscribe) = state.store.get_subscribe(subscribe_id)? else {
            if let Err(error) = clear_retry_admitted(state, review, subscribe_id) {
                first_error.get_or_insert(error);
                if !writes_are_admitted(state) {
                    return Ok(true);
                }
            }
            continue;
        };
        if subscribe.wash_cut
            || subscribe.tracking_state != completion::COMPLETED
            || subscribe.library_id.is_some()
        {
            if let Err(error) = clear_retry_admitted(state, review, subscribe_id) {
                first_error.get_or_insert(error);
                if !writes_are_admitted(state) {
                    return Ok(true);
                }
            }
            continue;
        }
        let media = match state.store.get_media(subscribe.media_id) {
            Ok(media) => media,
            Err(error) => {
                first_error.get_or_insert(error);
                return Ok(true);
            }
        };
        if media.is_none_or(|m| m.kind != review.kind) {
            if let Err(error) = clear_retry_admitted(state, review, subscribe_id) {
                first_error.get_or_insert(error);
                if !writes_are_admitted(state) {
                    return Ok(true);
                }
            }
            continue;
        }
        match completion::recheck_default_change(
            state,
            &subscribe,
            &review.target_library_id,
            now_ms,
            || {
                state.store.default_library_review_is_current(
                    review.kind,
                    &review.generation,
                    &review.target_library_id,
                )
            },
        ) {
            Ok(did_reactivate) => {
                if did_reactivate {
                    reactivated.push(subscribe_id);
                }
                if let Err(error) = clear_retry_admitted(state, review, subscribe_id) {
                    first_error.get_or_insert(error);
                    if !writes_are_admitted(state) {
                        return Ok(true);
                    }
                    continue;
                }
                *processed += 1;
            }
            Err(error) => {
                if !writes_are_admitted(state) || !default_review_is_current(state, review) {
                    first_error.get_or_insert(error);
                    return Ok(true);
                }
                tracing::warn!(
                    subscribe_id = %subscribe_id,
                    kind = %review.kind.as_str(),
                    %error,
                    "默认媒体库变更重试延后"
                );
                first_error.get_or_insert(error);
                if let Err(reschedule_err) = completion::admitted_effect(state, || {
                    state.store.reschedule_default_library_retry(
                        review.kind,
                        &review.generation,
                        subscribe_id,
                        now_ms.saturating_add(RETRY_MS),
                    )
                }) {
                    first_error.get_or_insert(reschedule_err);
                    if !writes_are_admitted(state) {
                        return Ok(true);
                    }
                }
            }
        }
    }
    Ok(false)
}

fn process_default_page(
    state: &ApiState,
    review: &DefaultLibraryReview,
    now_ms: i64,
    processed: &mut usize,
    reactivated: &mut Vec<SubscribeId>,
    first_error: &mut Option<StoreError>,
) -> Result<bool, StoreError> {
    // Release the Subscribe read snapshot before reading Library media kinds.
    let page = state
        .store
        .completed_default_page(review.after_id, DEFAULT_REVIEW_BATCH)?;
    if page.is_empty() {
        if writes_are_admitted(state)
            && let Err(error) = completion::admitted_effect(state, || {
                state.store.advance_default_library_review(
                    review.kind,
                    &review.generation,
                    review.after_id,
                    review.after_id,
                    true,
                    &[],
                    now_ms,
                )
            })
        {
            first_error.get_or_insert(error);
            return Ok(true);
        }
        return Ok(false);
    }
    let mut advanced_to = review.after_id;
    let mut failed_ids = Vec::new();
    let mut stopped = false;
    for subscribe in &page {
        if !writes_are_admitted(state) {
            stopped = true;
            break;
        }
        let media = match state.store.get_media(subscribe.media_id) {
            Ok(media) => media,
            Err(error) => {
                first_error.get_or_insert(error);
                stopped = true;
                break;
            }
        };
        if media.is_none_or(|m| m.kind != review.kind) {
            advanced_to = Some(subscribe.id);
            *processed += 1;
            continue;
        }
        match completion::recheck_default_change(
            state,
            subscribe,
            &review.target_library_id,
            now_ms,
            || {
                state.store.default_library_review_is_current(
                    review.kind,
                    &review.generation,
                    &review.target_library_id,
                )
            },
        ) {
            Ok(did_reactivate) => {
                if did_reactivate {
                    reactivated.push(subscribe.id);
                }
                advanced_to = Some(subscribe.id);
                *processed += 1;
            }
            Err(error) => {
                if !writes_are_admitted(state) || !default_review_is_current(state, review) {
                    first_error.get_or_insert(error);
                    stopped = true;
                    break;
                }
                tracing::warn!(
                    subscribe_id = %subscribe.id,
                    kind = %review.kind.as_str(),
                    %error,
                    "默认媒体库变更复核失败，单项延后并继续扫描"
                );
                first_error.get_or_insert(error);
                failed_ids.push(subscribe.id);
                advanced_to = Some(subscribe.id);
            }
        }
    }
    if (advanced_to != review.after_id || !failed_ids.is_empty()) && writes_are_admitted(state) {
        let scan_finished = !stopped && page.len() < DEFAULT_REVIEW_BATCH;
        let applied = match completion::admitted_effect(state, || {
            state.store.advance_default_library_review(
                review.kind,
                &review.generation,
                review.after_id,
                advanced_to,
                scan_finished,
                &failed_ids,
                now_ms.saturating_add(RETRY_MS),
            )
        }) {
            Ok(applied) => applied,
            Err(error) => {
                first_error.get_or_insert(error);
                return Ok(true);
            }
        };
        if !applied {
            return Ok(true);
        }
    }
    Ok(stopped)
}

/// Consume up to 32 due detached-subscription reviews queued when a deleted
/// Library cleared explicit bindings on completed, non-wash subscriptions.
/// Shared by normal removal completion, retry completion, and startup recovery.
pub(crate) fn recover_detached_reviews(state: &ApiState, now_ms: i64) -> Result<usize, StoreError> {
    if !writes_are_admitted(state) {
        return Ok(0);
    }
    let due = state.store.due_detached_reviews(now_ms, BATCH)?;
    let mut processed = 0usize;
    let mut reactivated = Vec::new();
    let mut first_error = None;
    for review in &due {
        if !writes_are_admitted(state) {
            break;
        }
        match process_detached_review(state, review, now_ms) {
            Ok(did_reactivate) => {
                if did_reactivate {
                    reactivated.push(review.subscribe_id);
                }
                if let Err(error) = completion::admitted_effect(state, || {
                    state
                        .store
                        .ack_detached_review(review.subscribe_id, review.policy_revision)
                }) {
                    first_error.get_or_insert(error);
                    if !writes_are_admitted(state) {
                        break;
                    }
                    continue;
                }
                processed += 1;
            }
            Err(error) => {
                if !writes_are_admitted(state) {
                    first_error.get_or_insert(error);
                    break;
                }
                tracing::warn!(
                    subscribe_id = %review.subscribe_id,
                    policy_revision = review.policy_revision,
                    %error,
                    "已解绑订阅覆盖复查延后"
                );
                first_error.get_or_insert(error);
                if let Err(defer_err) = completion::admitted_effect(state, || {
                    state.store.defer_detached_review(
                        review.subscribe_id,
                        review.policy_revision,
                        now_ms.saturating_add(RETRY_MS),
                    )
                }) {
                    first_error.get_or_insert(defer_err);
                    if !writes_are_admitted(state) {
                        break;
                    }
                }
            }
        }
    }
    for id in reactivated {
        crate::subscribe_job_sync::sync_now_best_effort(state, id);
    }
    first_error.map_or(Ok(processed), Err)
}

fn process_detached_review(
    state: &ApiState,
    review: &DetachedSubscribeReview,
    now_ms: i64,
) -> Result<bool, StoreError> {
    let Some(subscribe) = state.store.get_subscribe(review.subscribe_id)? else {
        return Ok(false);
    };
    let current_rev = state.store.subscribe_policy_revision(review.subscribe_id)?;
    if current_rev != Some(review.policy_revision)
        || subscribe.wash_cut
        || subscribe.tracking_state != completion::COMPLETED
        || subscribe.library_id.is_some()
    {
        return Ok(false);
    }
    let kind = match subscribe.coverage {
        Coverage::Movie => MediaKind::Movie,
        Coverage::Tv { .. } => MediaKind::Tv,
    };
    let target_library_id = state.store.default_library(kind)?.map(|lib| lib.id);
    let evidence = if target_library_id.is_some() {
        let target_id = target_library_id.as_deref().unwrap_or_default();
        let evidence = completion::observe_completion(state, &subscribe, true);
        if evidence.observation_failed {
            return Err(StoreError::Conflict(
                "completion observation failed during detached review".into(),
            ));
        }
        if !evidence.catalog_is_current(state)? {
            return Err(StoreError::Conflict(
                "catalog target changed during detached review".into(),
            ));
        }
        if let Some(snapshot) = &evidence.snapshot
            && snapshot
                .ownership
                .default_for(snapshot.kind)
                .map(|lib| lib.id.as_str())
                != Some(target_id)
        {
            return Err(StoreError::Conflict(
                "default library target changed during detached review".into(),
            ));
        }
        match evidence.check {
            completion::CompletionCheck::Complete => return Ok(false),
            completion::CompletionCheck::Indeterminate
                if completion::needs_live_catalog(&evidence) =>
            {
                return handoff_detached_recheck(
                    state,
                    &subscribe,
                    review.policy_revision,
                    kind,
                    target_id,
                    &evidence,
                    now_ms,
                );
            }
            completion::CompletionCheck::Indeterminate => {
                return Err(StoreError::Conflict(
                    "completion observation unavailable during detached review".into(),
                ));
            }
            completion::CompletionCheck::Incomplete => {}
        }
        Some(evidence)
    } else {
        None
    };
    commit_detached_reactivation(
        state,
        &subscribe,
        review.policy_revision,
        kind,
        target_library_id.as_deref(),
        evidence.as_ref(),
    )
}

fn validate_detached_guard(
    state: &ApiState,
    subscribe: &Subscribe,
    policy_revision: i64,
    kind: MediaKind,
    target_library_id: Option<&str>,
    evidence: Option<&completion::CompletionEvidence>,
) -> Result<(), StoreError> {
    if !writes_are_admitted(state) {
        return Err(StoreError::WriteBusy);
    }
    if state.subscribe_is_deleting(subscribe.id) {
        return Err(StoreError::Conflict(
            "Subscribe deletion is still in progress".into(),
        ));
    }
    if let Some(evidence) = evidence
        && (state.store.get_subscribe(subscribe.id)?.as_ref() != Some(subscribe)
            || state.store.subscribe_policy_revision(subscribe.id)? != Some(policy_revision)
            || !evidence.is_current(state)?)
    {
        return Err(StoreError::Conflict(
            "Subscribe changed during detached review".into(),
        ));
    }
    if state
        .store
        .default_library(kind)?
        .map(|lib| lib.id)
        .as_deref()
        != target_library_id
    {
        return Err(StoreError::Conflict(
            "default library target changed during detached review".into(),
        ));
    }
    Ok(())
}

fn handoff_detached_recheck(
    state: &ApiState,
    subscribe: &Subscribe,
    policy_revision: i64,
    kind: MediaKind,
    target_library_id: &str,
    evidence: &completion::CompletionEvidence,
    now_ms: i64,
) -> Result<bool, StoreError> {
    let guard = state.subscribe_guard(subscribe.id);
    let Some(_guard) = guard.try_lock() else {
        return Err(StoreError::WriteBusy);
    };
    validate_detached_guard(
        state,
        subscribe,
        policy_revision,
        kind,
        Some(target_library_id),
        Some(evidence),
    )?;
    let queued = completion::admitted_effect(state, || {
        state
            .store
            .enqueue_subscribe_coverage_recheck(subscribe, None, now_ms)
    })?;
    if !queued {
        return Err(StoreError::Conflict(
            "Subscribe changed during detached review".into(),
        ));
    }
    Ok(false)
}

fn commit_detached_reactivation(
    state: &ApiState,
    subscribe: &Subscribe,
    policy_revision: i64,
    kind: MediaKind,
    target_library_id: Option<&str>,
    evidence: Option<&completion::CompletionEvidence>,
) -> Result<bool, StoreError> {
    let guard = state.subscribe_guard(subscribe.id);
    let Some(_guard) = guard.try_lock() else {
        return Err(StoreError::WriteBusy);
    };
    validate_detached_guard(
        state,
        subscribe,
        policy_revision,
        kind,
        target_library_id,
        evidence,
    )?;
    let check = state.clone();
    let applied = state.writers.with_write_admission(
        Duration::ZERO,
        move || completion::ensure_writes_public(&check),
        || {
            state
                .store
                .reactivate_detached_subscribe(subscribe, policy_revision)
        },
    )??;
    if applied && let Err(error) = completion::flush_notice_cleanup_locked(state, subscribe.id) {
        tracing::warn!(subscribe_id = %subscribe.id, %error, "清除订阅完成通知标记失败，等待后台重试");
    }
    Ok(applied)
}
