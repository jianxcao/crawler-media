//! Resume accepted completion work without depending on the now-disabled search.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use domain::{Coverage, Subscribe, SubscribeId};
use store::{StoreError, SubscribeCompletionCatalog, SubscribeCompletionEvent};

use super::{
    CompletionCheck, CompletionEvidence, catalog_is_current, completion_notice_key,
    current_is_unchanged, delete_completed, observe_completion, observe_resolved_units,
    reactivate_completed_subscribe,
};
use crate::{ApiState, Store};

const BATCH: usize = 32;
const RETRY_MS: i64 = 30_000;

struct CompletionSweep(Arc<AtomicBool>);

impl CompletionSweep {
    fn reserve(state: &ApiState) -> Option<Self> {
        let running = &state.subscribe_completion_sweep;
        running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self(Arc::clone(running)))
    }
}

impl Drop for CompletionSweep {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub(crate) fn spawn_recovery(state: &ApiState, now_ms: i64) {
    let Some(permit) = CompletionSweep::reserve(state) else {
        return;
    };
    let worker = state.clone();
    let handle = tokio::task::spawn_blocking(move || {
        if let Err(error) = recover_reserved(&worker, now_ms, permit) {
            tracing::warn!(%error, "读取订阅完成后续任务失败");
        }
    });
    state.job_loop_control().track_worker(handle);
}

pub(crate) fn recover_due(state: &ApiState, now_ms: i64) -> Result<usize, StoreError> {
    match CompletionSweep::reserve(state) {
        Some(permit) => recover_reserved(state, now_ms, permit),
        None => Ok(0),
    }
}

fn recover_reserved(
    state: &ApiState,
    now_ms: i64,
    _permit: CompletionSweep,
) -> Result<usize, StoreError> {
    if ensure_writes(state).is_err() {
        return Ok(0);
    }
    let work = state.store.due_subscribe_completions(now_ms, BATCH)?;
    for event in &work {
        if ensure_writes(state).is_err() {
            break;
        }
        if let Err(error) = resume_completion(state, event, None, false) {
            if ensure_writes(state).is_err() {
                break;
            }
            tracing::warn!(subscribe_id=%event.subscribe_id, %error, "完成的订阅后续操作延后");
            match state.store.defer_subscribe_completion(
                event,
                now_ms.saturating_add(RETRY_MS),
                || ensure_writes(state).is_ok(),
            ) {
                Ok(true) => {}
                Ok(false) => {
                    tracing::debug!(subscribe_id=%event.subscribe_id, "失去写入准入，跳过退避更新并停止本批恢复");
                    break;
                }
                Err(error) => {
                    tracing::warn!(subscribe_id=%event.subscribe_id, %error, "订阅完成任务退避未写入，持久任务仍保留");
                }
            }
        }
    }
    let scheduled = if ensure_writes(state).is_ok() {
        let check = state.clone();
        match state.writers.with_write_admission(
            crate::http::store_wait::STORE_WRITE_WAIT,
            move || ensure_writes(&check),
            || state.store.schedule_due_coverage_rechecks(now_ms, BATCH),
        ) {
            Ok(Ok(count)) => count,
            Ok(Err(error)) | Err(error) => {
                tracing::warn!(%error, "调度已完成订阅定期覆盖复核失败");
                0
            }
        }
    } else {
        0
    };
    let rechecked = super::recheck::recover_due(state, now_ms)?;
    let cleared = recover_pending_notice_cleanups(state)?;
    Ok(work.len() + scheduled + rechecked + cleared)
}

pub(crate) fn flush_notice_cleanup_locked(
    state: &ApiState,
    id: SubscribeId,
) -> Result<bool, StoreError> {
    if state.subscribe_is_deleting(id) {
        return Ok(false);
    }
    let Some(current) = state.store.get_subscribe(id)? else {
        return Ok(false);
    };
    if current.tracking_state == super::COMPLETED
        || state.store.pending_subscribe_completion(id)?.is_some()
    {
        return Ok(false);
    }
    let Some(expected_event_id) = state.store.subscribe_notice_cleanup_event_id(id)? else {
        return Ok(false);
    };
    let key = completion_notice_key(id);
    admitted_effect(state, || {
        state
            .store
            .delete_setting_if_value(&key, &expected_event_id)
    })?;
    admitted_effect(state, || {
        state
            .store
            .clear_subscribe_notice_cleanup(id, &expected_event_id)
    })?;
    Ok(true)
}

fn recover_pending_notice_cleanups(state: &ApiState) -> Result<usize, StoreError> {
    if ensure_writes(state).is_err() {
        return Ok(0);
    }
    let ids = state.store.pending_subscribe_notice_cleanups(BATCH)?;
    let mut cleared = 0usize;
    for id in ids {
        if ensure_writes(state).is_err() {
            break;
        }
        let guard = state.subscribe_guard(id);
        let Some(_guard) = guard.try_lock() else {
            continue;
        };
        match flush_notice_cleanup_locked(state, id) {
            Ok(true) => cleared += 1,
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(subscribe_id=%id, %error, "延迟清理订阅完成通知标记失败，等待重试");
                if ensure_writes(state).is_err() {
                    break;
                }
            }
        }
    }
    Ok(cleared)
}

pub(super) fn resume_for_subscription(
    state: &ApiState,
    id: SubscribeId,
    caller_holds_active_transfer: bool,
) -> Result<(), StoreError> {
    if let Some(event) = state.store.pending_subscribe_completion(id)? {
        resume_completion(state, &event, None, caller_holds_active_transfer)?;
    }
    Ok(())
}

pub(super) fn resume_completion(
    state: &ApiState,
    event: &SubscribeCompletionEvent,
    immediate: Option<CompletionEvidence>,
    caller_holds_active_transfer: bool,
) -> Result<(), StoreError> {
    let id = event.subscribe_id;
    ensure_writes(state)?;
    let Some(subscribe) = state.store.get_subscribe(id)? else {
        return Ok(());
    };
    if !state.store.subscribe_completion_is_current(event)? {
        // A completed loser-scoped Subscribe can survive a merge under a new
        // Media; stop the old consumer so the remapped event is revalidated.
        if event.media_id != subscribe.media_id {
            return Ok(());
        }
        return state
            .store
            .acknowledge_subscribe_completion(event, || ensure_writes(state));
    }
    if catalog_changed(state, event)? {
        return reactivate_changed_catalog(state, event, &subscribe);
    }
    let evidence = immediate.unwrap_or_else(|| observe_completion(state, &subscribe, false));
    if !ensure_complete_evidence(
        state,
        event,
        &subscribe,
        &evidence,
        "Subscribe changed while rechecking incomplete coverage",
    )? {
        return Ok(());
    }
    // Catalog / filesystem observation happens before the decision guard.
    let next = if event.successor_id.is_some() {
        NextSeason::Recorded
    } else {
        prepare_next_season(state, event, &subscribe)?
    };
    ensure_writes(state)?;
    if catalog_changed(state, event)? {
        return reactivate_changed_catalog(state, event, &subscribe);
    }
    let evidence = observe_resolved_units(state, &subscribe, &evidence.units, evidence.catalog);
    if !ensure_complete_evidence(
        state,
        event,
        &subscribe,
        &evidence,
        "Subscribe changed while rechecking incomplete coverage",
    )? {
        return Ok(());
    }
    let Some(effect) = apply_effects(state, event, &subscribe, &evidence, next)? else {
        return Ok(());
    };
    send_completion_notice(state, effect.completion, &subscribe, &effect.title);
    if let Some((child_id, created)) = effect.successor
        && finalize_successor(state, event, child_id, created)?
    {
        send_next_season_notice(state, &subscribe, child_id, &effect.title);
    }
    if auto_delete_requested(&state.store)? {
        let delete_evidence =
            observe_resolved_units(state, &subscribe, &evidence.units, evidence.catalog.clone());
        if !ensure_complete_evidence(
            state,
            event,
            &subscribe,
            &delete_evidence,
            "Subscribe changed while rechecking coverage before cleanup",
        )? {
            return Ok(());
        }
        if delete_completed(
            state,
            id,
            Some(&subscribe),
            caller_holds_active_transfer,
            Some((event, &delete_evidence)),
        )? {
            // Deleting the Subscribe also deletes its completion event.
            return Ok(());
        }
        if state.store.subscribe_completion_is_current(event)?
            && auto_delete_requested(&state.store)?
        {
            return Err(retry("automatic Subscribe cleanup is temporarily blocked"));
        }
    }
    state
        .store
        .acknowledge_subscribe_completion(event, || ensure_writes(state))
}

fn ensure_complete_evidence(
    state: &ApiState,
    event: &SubscribeCompletionEvent,
    subscribe: &Subscribe,
    evidence: &CompletionEvidence,
    conflict_msg: &str,
) -> Result<bool, StoreError> {
    ensure_writes(state)?;
    match evidence.check {
        CompletionCheck::Indeterminate => Err(retry("completion evidence unavailable")),
        CompletionCheck::Incomplete => {
            if reactivate_completed_subscribe(
                state,
                subscribe,
                Some(evidence),
                Some(event),
                event.policy_revision,
            )
            .is_none()
            {
                return Err(retry(conflict_msg));
            }
            Ok(false)
        }
        CompletionCheck::Complete => Ok(true),
    }
}

fn catalog_changed(state: &ApiState, event: &SubscribeCompletionEvent) -> Result<bool, StoreError> {
    match &event.catalog {
        Some(key) => catalog_is_current(state, key).map(|current| !current),
        None => Ok(false),
    }
}

fn reactivate_changed_catalog(
    state: &ApiState,
    event: &SubscribeCompletionEvent,
    subscribe: &Subscribe,
) -> Result<(), StoreError> {
    if state
        .store
        .subscribe_coverage_review_frozen(subscribe.media_id)?
    {
        return Err(retry("Subscribe Media is merging"));
    }
    if reactivate_completed_subscribe(state, subscribe, None, Some(event), event.policy_revision)
        .is_none()
    {
        return Err(retry(
            "Subscribe changed while invalidating the previous catalog result",
        ));
    }
    Ok(())
}

pub(crate) fn ensure_writes(state: &ApiState) -> Result<(), StoreError> {
    if state.job_loop_control().is_stopping()
        || state
            .require_writable()
            .and_then(|_| state.require_write_admitted())
            .is_err()
    {
        return Err(retry("Subscribe completion write admission unavailable"));
    }
    Ok(())
}

fn retry(reason: &str) -> StoreError {
    StoreError::Conflict(reason.into())
}

pub(super) fn auto_delete_requested(store: &Store) -> Result<bool, StoreError> {
    Ok(store
        .get_setting(crate::settings_keys::SUBSCRIBE_AUTO_DELETE_COMPLETED)?
        .is_some_and(|raw| matches!(raw.trim(), "1" | "true" | "on")))
}

fn next_season_enabled(store: &Store, id: SubscribeId) -> Result<bool, StoreError> {
    Ok(store.subscribe_auto_next_season(id)?
        && store
            .get_setting(&format!("subscribe.next_season_created:{id}"))?
            .is_none())
}

enum NextSeason {
    /// Successor creation or reuse was already durably recorded on the event.
    Recorded,
    /// Setting was disabled, so we did not issue a catalog request.
    NotRequested,
    /// No corresponding season was reported, or this scope cannot follow seasons.
    Unavailable(Option<SubscribeCompletionCatalog>),
    Ready(u32, SubscribeCompletionCatalog),
}

fn prepare_next_season(
    state: &ApiState,
    event: &SubscribeCompletionEvent,
    subscribe: &Subscribe,
) -> Result<NextSeason, StoreError> {
    let Coverage::Tv { season, .. } = subscribe.coverage else {
        return Ok(NextSeason::Unavailable(None));
    };
    if !next_season_enabled(&state.store, subscribe.id)? {
        return Ok(NextSeason::NotRequested);
    }
    let Some(next) = season.checked_add(1) else {
        return Ok(NextSeason::Unavailable(None));
    };
    let key = match &event.catalog {
        Some(key) => Some(key.clone()),
        None => state
            .store
            .subscribe_completion_catalog(subscribe.media_id)?,
    };
    let Some(key) = key else {
        return Ok(NextSeason::Unavailable(None));
    };
    match state
        .catalog
        .completion_season_episodes(&key.tmdb_id, next, false)
    {
        Ok(Some(episodes)) if !episodes.is_empty() => Ok(NextSeason::Ready(next, key)),
        Ok(Some(_)) => Ok(NextSeason::Unavailable(Some(key))),
        Ok(None) | Err(_) => Err(retry("读取下一季目录失败，可重试")),
    }
}

struct EffectNotices {
    successor: Option<(SubscribeId, bool)>,
    completion: bool,
    title: String,
}

fn apply_effects(
    state: &ApiState,
    event: &SubscribeCompletionEvent,
    subscribe: &Subscribe,
    evidence: &CompletionEvidence,
    next: NextSeason,
) -> Result<Option<EffectNotices>, StoreError> {
    let guard = state.subscribe_guard(subscribe.id);
    let _guard = guard.lock();
    ensure_writes(state)?;
    if !state.store.subscribe_completion_is_current(event)? {
        return Ok(None);
    }
    if !current_is_unchanged(state, subscribe)?
        || !evidence.is_current(state)?
        || super::media_or_review_frozen(state, subscribe.media_id, evidence.snapshot.as_ref())?
    {
        return Err(retry("Subscribe completion changed before follow-up"));
    }
    if let NextSeason::Ready(_, ref key) | NextSeason::Unavailable(Some(ref key)) = next
        && !catalog_is_current(state, key)?
    {
        return Err(retry("next season catalog target changed"));
    }
    let Some(media) = state.store.get_media(subscribe.media_id)? else {
        return Err(retry("Subscribe Media missing before follow-up"));
    };
    let next_requested = if event.successor_id.is_none() {
        let enabled = next_season_enabled(&state.store, subscribe.id)?;
        if enabled && matches!(next, NextSeason::NotRequested) {
            return Err(retry("automatic next season setting changed"));
        }
        enabled
    } else {
        false
    };
    // The App marker remains the at-most-once notification receipt per completion event.
    let token = event.event_id.to_string();
    let completion = admitted_effect(state, || claim_notice(&state.store, subscribe.id, &token))?;
    let successor =
        if let (Some(child_id), Some(created)) = (event.successor_id, event.successor_created) {
            Ok(Some((child_id, created)))
        } else if let NextSeason::Ready(next, _) = next
            && next_requested
        {
            admitted_effect(state, || publish_next_season(state, event, subscribe, next))
        } else {
            Ok(None)
        };
    drop(_guard);
    let successor = match successor {
        Ok(successor) => successor,
        Err(error) => {
            if ensure_writes(state).is_ok() {
                send_completion_notice(state, completion, subscribe, &media.title);
            }
            return Err(error);
        }
    };
    Ok(Some(EffectNotices {
        successor,
        completion,
        title: media.title,
    }))
}

fn publish_next_season(
    state: &ApiState,
    event: &SubscribeCompletionEvent,
    subscribe: &Subscribe,
    next: u32,
) -> Result<Option<(SubscribeId, bool)>, StoreError> {
    let mut follow = subscribe.clone();
    follow.id = event.event_id;
    follow.coverage = Coverage::Tv {
        season: next,
        episode_from: 1,
        episode_to: None,
    };
    follow.tracking_state = "active".into();
    match crate::subscribe_create::create_followup_with_pending_jobs(&state.store, &follow, event) {
        Ok(()) => Ok(Some((follow.id, true))),
        Err(StoreError::SubscribeOverlap { subscribe_id }) => Ok(Some((subscribe_id, false))),
        Err(error) => Err(error),
    }
}

/// Runs only after the parent decision guard has been released so parent and
/// child guards never nest. Reads Subscribe state before opening App writer.
fn finalize_successor(
    state: &ApiState,
    event: &SubscribeCompletionEvent,
    child_id: SubscribeId,
    created: bool,
) -> Result<bool, StoreError> {
    let guard = state.subscribe_guard(child_id);
    let _guard = guard.lock();
    ensure_writes(state)?;
    if state.subscribe_is_deleting(child_id) {
        return Err(retry("successor subscription is deleting"));
    }
    let current = state.store.subscribe_completion_is_current(event)?;
    if !current {
        return Ok(false);
    }
    let exists = state.store.get_subscribe(child_id)?.is_some();
    let recorded = state
        .store
        .record_subscribe_successor(event.subscribe_id, child_id, || ensure_writes(state))?;
    Ok(recorded && exists && created)
}

pub(crate) fn admitted_effect<T>(
    state: &ApiState,
    work: impl FnOnce() -> Result<T, StoreError>,
) -> Result<T, StoreError> {
    let check = state.clone();
    state.writers.with_write_admission(
        crate::http::store_wait::STORE_WRITE_WAIT,
        move || ensure_writes(&check),
        work,
    )?
}

fn claim_notice(store: &Store, id: SubscribeId, token: &str) -> Result<bool, StoreError> {
    let key = completion_notice_key(id);
    store.claim_completion_notice(&key, token)
}

fn send_completion_notice(state: &ApiState, send: bool, subscribe: &Subscribe, title: &str) {
    if send {
        state
            .notifications()
            .publish(crate::notifications::events::subscribe_completed(
                subscribe.id,
                title,
                Some(subscribe.media_id),
                Some(subscribe.user_id),
            ));
    }
}

fn send_next_season_notice(
    state: &ApiState,
    subscribe: &Subscribe,
    created: SubscribeId,
    title: &str,
) {
    crate::subscribe_job_sync::sync_now_best_effort(state, created);
    let Coverage::Tv { season, .. } = subscribe.coverage else {
        return;
    };
    let Some(next) = season.checked_add(1) else {
        return;
    };
    tracing::info!(subscribe_id=%subscribe.id, next_subscribe=%created, season=next, "已自动创建下一季订阅");
    state
        .notifications()
        .publish(crate::notifications::events::subscribe_next_season_created(
            subscribe.id,
            created,
            title,
            next,
            Some(subscribe.media_id),
            Some(subscribe.user_id),
        ));
}

/// Wash still reports current observed coverage without switching tracking or creating a successor.
pub(super) fn notify_wash_completion(
    state: &ApiState,
    subscribe: &Subscribe,
    evidence: &CompletionEvidence,
) -> Result<(), StoreError> {
    let notice = {
        let guard = state.subscribe_guard(subscribe.id);
        let _guard = guard.lock();
        ensure_writes(state)?;
        if !current_is_unchanged(state, subscribe)? || !evidence.is_current(state)? {
            return Ok(());
        }
        let title = state.store.get_media(subscribe.media_id)?.map(|m| m.title);
        match title {
            Some(title)
                if admitted_effect(state, || claim_notice(&state.store, subscribe.id, "1"))? =>
            {
                Some(title)
            }
            _ => None,
        }
    };
    if let Some(title) = notice {
        state
            .notifications()
            .publish(crate::notifications::events::subscribe_wash_cut_completed(
                subscribe.id,
                &title,
                Some(subscribe.media_id),
                "洗版目标已达成并入库",
                Some(subscribe.user_id),
            ));
    }
    Ok(())
}
