//! Paged rechecks of completed subscriptions (including explicitly bound ones)
//! whose saved paths fall under a Library root whose ownership changed.

use std::path::Path;

use domain::{Subscribe, SubscribeId};
use store::{LibraryPathScope, RootOwnershipReview, StoreError, SubscribeUnit};

use super::{DEFAULT_RETRY_BATCH, DEFAULT_REVIEW_BATCH, RETRY_MS, writes_are_admitted};
use crate::{ApiState, completion};

pub(crate) fn recover_root_ownership_changes(
    state: &ApiState,
    now_ms: i64,
) -> Result<usize, StoreError> {
    if !writes_are_admitted(state) {
        return Ok(0);
    }
    let pending = state.store.pending_root_ownership_reviews()?;
    let mut processed = 0usize;
    let mut first_error = None;
    for review in pending {
        if !writes_are_admitted(state) {
            break;
        }
        let resolved_root = match LibraryPathScope::resolve_path(Path::new(&review.root_path)) {
            Ok(root) => root,
            Err(error) => {
                tracing::warn!(
                    kind = %review.kind.as_str(),
                    root_key = %review.root_key,
                    %error,
                    "解析变更根目录失败，保留归属复查待重试"
                );
                first_error.get_or_insert(error);
                continue;
            }
        };
        let mut reactivated = Vec::new();
        let retry_stopped = process_retries(
            state,
            &review,
            &resolved_root,
            now_ms,
            &mut processed,
            &mut reactivated,
            &mut first_error,
        )?;
        let page_stopped = if !retry_stopped && !review.scan_finished {
            process_page(
                state,
                &review,
                &resolved_root,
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
                state.store.complete_root_ownership_review(
                    review.kind,
                    &review.root_key,
                    &review.generation,
                )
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

fn review_is_current(state: &ApiState, review: &RootOwnershipReview) -> bool {
    state
        .store
        .root_ownership_review_is_current(review.kind, &review.root_key, &review.generation)
        .unwrap_or(false)
}

fn clear_retry_admitted(
    state: &ApiState,
    review: &RootOwnershipReview,
    subscribe_id: SubscribeId,
) -> Result<(), StoreError> {
    completion::admitted_effect(state, || {
        state.store.clear_root_ownership_retry(
            review.kind,
            &review.root_key,
            &review.generation,
            subscribe_id,
        )
    })
    .map(|_| ())
}

fn any_saved_path_under_root(
    saved_paths: &[(SubscribeUnit, String)],
    resolved_root: &Path,
) -> Result<bool, StoreError> {
    for (_, path) in saved_paths {
        let resolved = LibraryPathScope::resolve_path(Path::new(path))?;
        if resolved.starts_with(resolved_root) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn process_retries(
    state: &ApiState,
    review: &RootOwnershipReview,
    resolved_root: &Path,
    now_ms: i64,
    processed: &mut usize,
    reactivated: &mut Vec<SubscribeId>,
    first_error: &mut Option<StoreError>,
) -> Result<bool, StoreError> {
    let due_ids = state.store.due_root_ownership_retries(
        review.kind,
        &review.root_key,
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
        if subscribe.wash_cut || subscribe.tracking_state != completion::COMPLETED {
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
        let saved_paths = match state.store.load_subscribe_saved_paths(subscribe_id) {
            Ok(paths) => paths,
            Err(error) => {
                first_error.get_or_insert(error);
                return Ok(true);
            }
        };
        let result = recheck_candidate(
            state,
            review,
            &subscribe,
            &saved_paths,
            resolved_root,
            now_ms,
        );
        match result {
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
                if !writes_are_admitted(state) || !review_is_current(state, review) {
                    first_error.get_or_insert(error);
                    return Ok(true);
                }
                tracing::warn!(
                    subscribe_id = %subscribe_id,
                    root_key = %review.root_key,
                    %error,
                    "根目录归属变更重试延后"
                );
                first_error.get_or_insert(error);
                if let Err(reschedule_err) = completion::admitted_effect(state, || {
                    state.store.reschedule_root_ownership_retry(
                        review.kind,
                        &review.root_key,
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

fn process_page(
    state: &ApiState,
    review: &RootOwnershipReview,
    resolved_root: &Path,
    now_ms: i64,
    processed: &mut usize,
    reactivated: &mut Vec<SubscribeId>,
    first_error: &mut Option<StoreError>,
) -> Result<bool, StoreError> {
    // Release the Subscribe read snapshot before resolving paths or reading Library.
    let page = state
        .store
        .completed_subscribes_with_saved_paths_page(review.after_id, DEFAULT_REVIEW_BATCH)?;
    if page.is_empty() {
        if writes_are_admitted(state)
            && let Err(error) = completion::admitted_effect(state, || {
                state.store.advance_root_ownership_review(
                    review.kind,
                    &review.root_key,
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
    for (subscribe, saved_paths) in &page {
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
        match recheck_candidate(state, review, subscribe, saved_paths, resolved_root, now_ms) {
            Ok(did_reactivate) => {
                if did_reactivate {
                    reactivated.push(subscribe.id);
                }
                advanced_to = Some(subscribe.id);
                *processed += 1;
            }
            Err(error) => {
                if !writes_are_admitted(state) || !review_is_current(state, review) {
                    first_error.get_or_insert(error);
                    stopped = true;
                    break;
                }
                tracing::warn!(
                    subscribe_id = %subscribe.id,
                    root_key = %review.root_key,
                    %error,
                    "根目录归属变更复核失败，单项延后并继续扫描"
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
            state.store.advance_root_ownership_review(
                review.kind,
                &review.root_key,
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

fn recheck_candidate(
    state: &ApiState,
    review: &RootOwnershipReview,
    subscribe: &Subscribe,
    saved_paths: &[(SubscribeUnit, String)],
    resolved_root: &Path,
    now_ms: i64,
) -> Result<bool, StoreError> {
    if !any_saved_path_under_root(saved_paths, resolved_root)? {
        return Ok(false);
    }
    completion::recheck_root_ownership_change(state, subscribe, now_ms, || {
        state.store.root_ownership_review_is_current(
            review.kind,
            &review.root_key,
            &review.generation,
        )
    })
}
