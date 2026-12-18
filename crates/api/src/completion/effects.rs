//! Resume accepted completion work without depending on the now-disabled search.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use domain::{Coverage, Subscribe, SubscribeId};
use store::{StoreError, SubscribeCompletionCatalog, SubscribeCompletionEvent};

use super::{
    CompletionCheck, CompletionEvidence, catalog_is_current, completion_notice_key,
    current_is_unchanged, delete_completed, observe_completion, reactivate_completed_subscribe,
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
    if state.job_loop_control().is_stopping() {
        return Ok(0);
    }
    if state
        .require_writable()
        .and_then(|_| state.require_write_admitted())
        .is_err()
    {
        return Ok(0);
    }
    let work = state.store.due_subscribe_completions(now_ms, BATCH)?;
    for event in &work {
        if state.job_loop_control().is_stopping() {
            break;
        }
        if let Err(error) = resume_completion(state, event, None, false) {
            tracing::warn!(subscribe_id=%event.subscribe_id, %error, "完成的订阅后续操作延后");
            if let Err(error) = state
                .store
                .defer_subscribe_completion(event, now_ms.saturating_add(RETRY_MS))
            {
                tracing::warn!(subscribe_id=%event.subscribe_id, %error, "订阅完成任务退避未写入，持久任务仍保留");
            }
        }
    }
    Ok(work.len())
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
        // Media. Recheck from the new identity instead of finishing old work.
        if subscribe.tracking_state == super::COMPLETED && event.media_id != subscribe.media_id {
            reactivate_changed_catalog(state, event, &subscribe)?;
        }
        return state.store.acknowledge_subscribe_completion(event);
    }
    if catalog_changed(state, event)? {
        return reactivate_changed_catalog(state, event, &subscribe);
    }
    let evidence = immediate.unwrap_or_else(|| observe_completion(state, &subscribe, false));
    ensure_writes(state)?;
    match evidence.check {
        CompletionCheck::Indeterminate => return Err(retry("completion evidence unavailable")),
        CompletionCheck::Incomplete => {
            if reactivate_completed_subscribe(state, &subscribe, Some(&evidence), Some(event))
                .is_none()
            {
                return Err(retry(
                    "Subscribe changed while rechecking incomplete coverage",
                ));
            }
            return Ok(());
        }
        CompletionCheck::Complete => {}
    }
    // Catalog / filesystem observation happens before the decision guard.
    let next = prepare_next_season(state, event, &subscribe)?;
    ensure_writes(state)?;
    if catalog_changed(state, event)? {
        return reactivate_changed_catalog(state, event, &subscribe);
    }
    let Some(effect) = apply_effects(state, event, &subscribe, &evidence, next)? else {
        return Ok(());
    };
    send_effect_notices(state, &subscribe, effect);
    if auto_delete_requested(&state.store)?
        && !delete_completed(
            state,
            id,
            Some(&subscribe),
            caller_holds_active_transfer,
            Some((event, &evidence)),
        )?
        && state.store.subscribe_completion_is_current(event)?
    {
        return Err(retry("automatic Subscribe cleanup is temporarily blocked"));
    }
    state.store.acknowledge_subscribe_completion(event)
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
    if reactivate_completed_subscribe(state, subscribe, None, Some(event)).is_none() {
        return Err(retry(
            "Subscribe changed while invalidating the previous catalog result",
        ));
    }
    Ok(())
}

pub(super) fn ensure_writes(state: &ApiState) -> Result<(), StoreError> {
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

fn auto_next_key(id: SubscribeId) -> String {
    format!("subscribe.auto_next_season:{id}")
}

fn next_created_key(id: SubscribeId) -> String {
    format!("subscribe.next_season_created:{id}")
}

pub(crate) fn set_auto_next_season(state: &ApiState, id: SubscribeId, on: bool) {
    let store = state.store.as_ref();
    let result = if on {
        store.put_setting(&auto_next_key(id), "1")
    } else {
        store.delete_setting(&auto_next_key(id)).map(|_| ())
    };
    if let Err(error) = result {
        tracing::warn!(subscribe_id = %id, %error, "保存 auto_next_season 失败");
    }
}

fn next_season_enabled(store: &Store, id: SubscribeId) -> Result<bool, StoreError> {
    Ok(store.get_setting(&auto_next_key(id))?.is_some()
        && store.get_setting(&next_created_key(id))?.is_none())
}

enum NextSeason {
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
        Ok(_) => Ok(NextSeason::Unavailable(Some(key))),
        Err(_) => Err(retry("读取下一季目录失败，可重试")),
    }
}

struct EffectNotices {
    new_next: Option<(SubscribeId, u32)>,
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
        || state
            .store
            .subscribe_coverage_review_frozen(subscribe.media_id)?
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
    let next_requested = next_season_enabled(&state.store, subscribe.id)?;
    if next_requested && matches!(next, NextSeason::NotRequested) {
        return Err(retry("automatic next season setting changed"));
    }
    // The App marker remains the at-most-once notification receipt.
    let completion = claim_notice(&state.store, subscribe.id)?;
    let new_next = if let NextSeason::Ready(next, _) = next
        && next_requested
    {
        // Notify after releasing the decision guard even if completing the
        // successor fails. The durable event is kept to retry that step.
        publish_next_season(state, event, subscribe, next).map(|id| id.map(|id| (id, next)))
    } else {
        Ok(None)
    };
    let notices = EffectNotices {
        new_next: None,
        completion,
        title: media.title,
    };
    drop(_guard);
    let new_next = match new_next {
        Ok(next) => next,
        Err(error) => {
            send_effect_notices(state, subscribe, notices);
            return Err(error);
        }
    };
    Ok(Some(EffectNotices {
        new_next,
        ..notices
    }))
}

fn publish_next_season(
    state: &ApiState,
    event: &SubscribeCompletionEvent,
    subscribe: &Subscribe,
    next: u32,
) -> Result<Option<SubscribeId>, StoreError> {
    let store = &state.store;
    let mut follow = subscribe.clone();
    follow.id = event.event_id;
    follow.coverage = Coverage::Tv {
        season: next,
        episode_from: 1,
        episode_to: None,
    };
    follow.tracking_state = "active".into();
    let created = if let Some(existing) = store.get_subscribe(follow.id)? {
        if existing.media_id != follow.media_id || existing.coverage != follow.coverage {
            return Err(retry(
                "reserved successor moved before completion was acknowledged",
            ));
        }
        // Previous attempt inserted it but could not finish its App settings.
        Some(false)
    } else {
        match crate::subscribe_create::create_followup_with_pending_jobs(store, &follow) {
            Ok(()) => Some(true),
            Err(StoreError::SubscribeOverlap { subscribe_id }) => {
                store.put_setting(&next_created_key(subscribe.id), &subscribe_id.to_string())?;
                None
            }
            Err(error) => return Err(error),
        }
    };
    if let Some(new) = created {
        store.put_setting(&auto_next_key(follow.id), "1")?;
        store.put_setting(&next_created_key(subscribe.id), &follow.id.to_string())?;
        return Ok(new.then_some(follow.id));
    }
    Ok(None)
}

fn claim_notice(store: &Store, id: SubscribeId) -> Result<bool, StoreError> {
    let key = completion_notice_key(id);
    if store.get_setting(&key)?.is_some() {
        return Ok(false);
    }
    store.put_setting(&key, "1")?;
    Ok(true)
}

fn send_effect_notices(state: &ApiState, subscribe: &Subscribe, notices: EffectNotices) {
    if notices.completion {
        crate::worker::notify(
            state,
            "订阅已完成",
            &format!("「{}」已全部入库，订阅目标达成", notices.title),
        );
    }
    if let Some((created, season)) = notices.new_next {
        crate::subscribe_job_sync::sync_now_best_effort(state, created);
        tracing::info!(subscribe_id=%subscribe.id, next_subscribe=%created, season, "已自动创建下一季订阅");
        crate::worker::notify(
            state,
            "已自动订阅下一季",
            &format!("「{}」第 {season} 季已创建订阅", notices.title),
        );
    }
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
            Some(title) if claim_notice(&state.store, subscribe.id)? => Some(title),
            _ => None,
        }
    };
    if let Some(title) = notice {
        crate::worker::notify(
            state,
            "订阅已完成",
            &format!("「{title}」已全部入库，订阅目标达成"),
        );
    }
    Ok(())
}
