//! M4a: `completed` tracking state for bounded or TMDB-ended open-window,
//! non-wash subscriptions. Entering `completed` disables the scheduled
//! `SubscribeSearch` JobDef so finished shows stop firing empty search rounds;
//! editing/resuming or losing a library file reactivates it.

use std::collections::HashSet;

use domain::{Coverage, MediaId, MediaKind, Subscribe, SubscribeId};

use crate::ApiState;
use store::{StoreError, SubscribeCompletionCatalog, SubscribeCompletionEvent};

mod catalog;
mod effects;
use catalog::{CompletionUnits, completion_units};
pub(crate) use effects::{recover_due, set_auto_next_season, spawn_recovery};

pub(crate) const COMPLETED: &str = "completed";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CompletionCheck {
    Complete,
    Incomplete,
    /// Transient catalog/storage/snapshot failure: never treat as a confirmed missing file.
    Indeterminate,
}

pub(crate) fn auto_delete_completed_enabled(store: &store::Store) -> bool {
    store
        .get_setting(crate::settings_keys::SUBSCRIBE_AUTO_DELETE_COMPLETED)
        .ok()
        .flatten()
        .is_some_and(|raw| matches!(raw.trim(), "1" | "true" | "on"))
}

pub(crate) fn library_complete_state(
    state: &ApiState,
    subscribe: &Subscribe,
    cached_only: bool,
) -> CompletionCheck {
    if subscribe.wash_cut {
        return CompletionCheck::Incomplete;
    }
    let evidence = observe_completion(state, subscribe, cached_only);
    if evidence.catalog_is_current(state).unwrap_or(false) {
        evidence.check
    } else {
        CompletionCheck::Indeterminate
    }
}

/// Owned proof from the manual search's out-of-lock catalog and file checks.
pub(crate) struct ManualSearchPrecheck {
    subscribe: Subscribe,
    media_revision: i64,
    evidence: CompletionEvidence,
}

pub(crate) enum ManualSearchPrecheckError {
    AlreadyComplete,
    Unavailable,
}

impl ManualSearchPrecheck {
    pub(crate) fn observe(
        state: &ApiState,
        subscribe: Subscribe,
    ) -> Result<Self, ManualSearchPrecheckError> {
        let media_revision = state
            .store
            .media_revision(subscribe.media_id)
            .ok()
            .flatten()
            .ok_or(ManualSearchPrecheckError::Unavailable)?;
        let evidence = if subscribe.wash_cut {
            CompletionEvidence::without_snapshot(CompletionCheck::Incomplete, None)
        } else {
            observe_completion(state, &subscribe, false)
        };
        if !evidence.catalog_is_current(state).unwrap_or(false) {
            return Err(ManualSearchPrecheckError::Unavailable);
        }
        match evidence.check {
            CompletionCheck::Complete => Err(ManualSearchPrecheckError::AlreadyComplete),
            CompletionCheck::Indeterminate => Err(ManualSearchPrecheckError::Unavailable),
            CompletionCheck::Incomplete => Ok(Self {
                subscribe,
                media_revision,
                evidence,
            }),
        }
    }

    /// Caller holds the Subscribe guard. Only database evidence is re-read.
    pub(crate) fn is_current(
        &self,
        state: &ApiState,
        current: &Subscribe,
    ) -> Result<bool, StoreError> {
        Ok(&self.subscribe == current
            && state.store.media_revision(current.media_id)? == Some(self.media_revision)
            && !state
                .store
                .subscribe_coverage_review_frozen(current.media_id)?
            && self.evidence.is_current(state)?)
    }
}

struct CompletionEvidence {
    check: CompletionCheck,
    units: Vec<store::SubscribeUnit>,
    snapshot: Option<store::SubscribeLibrarySnapshot>,
    catalog: Option<SubscribeCompletionCatalog>,
}

impl CompletionEvidence {
    fn without_snapshot(
        check: CompletionCheck,
        catalog: Option<SubscribeCompletionCatalog>,
    ) -> Self {
        Self {
            check,
            units: Vec::new(),
            snapshot: None,
            catalog,
        }
    }

    fn catalog_is_current(&self, state: &ApiState) -> Result<bool, StoreError> {
        match &self.catalog {
            Some(key) => catalog_is_current(state, key),
            None => Ok(true),
        }
    }

    fn is_current(&self, state: &ApiState) -> Result<bool, StoreError> {
        if !self.catalog_is_current(state)? {
            return Ok(false);
        }
        match &self.snapshot {
            Some(snapshot) => state
                .store
                .subscribe_snapshot_is_current(snapshot, &Default::default()),
            None => Ok(true),
        }
    }
}

fn observe_completion(
    state: &ApiState,
    subscribe: &Subscribe,
    cached_only: bool,
) -> CompletionEvidence {
    let (units, catalog) = completion_units(state, subscribe, cached_only);
    let units = match units {
        CompletionUnits::Units(units) => units,
        CompletionUnits::NotComplete => {
            return CompletionEvidence::without_snapshot(CompletionCheck::Incomplete, catalog);
        }
        CompletionUnits::Indeterminate => {
            return CompletionEvidence::without_snapshot(CompletionCheck::Indeterminate, catalog);
        }
    };
    observe_resolved_units(state, subscribe, &units, catalog)
}

fn observe_resolved_units(
    state: &ApiState,
    subscribe: &Subscribe,
    units: &[store::SubscribeUnit],
    catalog: Option<SubscribeCompletionCatalog>,
) -> CompletionEvidence {
    if units.is_empty() {
        return CompletionEvidence::without_snapshot(CompletionCheck::Indeterminate, catalog);
    }
    let kind = match subscribe.coverage {
        Coverage::Movie => MediaKind::Movie,
        Coverage::Tv { .. } => MediaKind::Tv,
    };
    let observation = match crate::subscribe_library_read::observe_subscribe_library_facts(
        state, subscribe, kind,
    ) {
        Ok(observation) => observation,
        Err(error) => {
            tracing::debug!(subscribe_id=%subscribe.id, %error, "无法观测订阅完成状态");
            return CompletionEvidence::without_snapshot(CompletionCheck::Indeterminate, catalog);
        }
    };
    CompletionEvidence {
        check: check_observed_units(units, &observation),
        units: units.to_vec(),
        snapshot: Some(observation.snapshot),
        catalog,
    }
}

/// Check against the same already observed Library state the caller will use to
/// decide whether and which missing resources to search for.
pub(crate) fn completion_for_observed_library(
    state: &ApiState,
    subscribe: &Subscribe,
    observation: &crate::subscribe_library_read::SubscribeLibraryObservation,
) -> CompletionCheck {
    if subscribe.wash_cut {
        return CompletionCheck::Incomplete;
    }
    let (units, catalog) = completion_units(state, subscribe, false);
    if catalog
        .as_ref()
        .is_some_and(|key| !catalog_is_current(state, key).unwrap_or(false))
    {
        return CompletionCheck::Indeterminate;
    }
    match units {
        CompletionUnits::Units(units) => check_observed_units(&units, observation),
        CompletionUnits::NotComplete => CompletionCheck::Incomplete,
        CompletionUnits::Indeterminate => CompletionCheck::Indeterminate,
    }
}

fn check_observed_units(
    units: &[store::SubscribeUnit],
    observation: &crate::subscribe_library_read::SubscribeLibraryObservation,
) -> CompletionCheck {
    if units
        .iter()
        .all(|&(s, e)| observation.facts.get(s, e).is_some())
    {
        CompletionCheck::Complete
    } else if units.iter().any(|unit| observation.unit_unconfirmed(unit)) {
        CompletionCheck::Indeterminate
    } else {
        CompletionCheck::Incomplete
    }
}

/// Caller holds this Subscribe's guard; no observation or notification runs here.
pub(crate) fn current_is_unchanged(
    state: &ApiState,
    expected: &Subscribe,
) -> Result<bool, store::StoreError> {
    Ok(expected.tracking_state != "paused"
        && !state.subscribe_is_deleting(expected.id)
        && state.store.get_subscribe(expected.id)?.as_ref() == Some(expected))
}

fn catalog_is_current(
    state: &ApiState,
    key: &SubscribeCompletionCatalog,
) -> Result<bool, StoreError> {
    Ok(state
        .store
        .subscribe_completion_catalog(key.media_id)?
        .as_ref()
        == Some(key))
}

pub(crate) fn completion_notice_key(id: SubscribeId) -> String {
    format!("subscribe.completed:{id}")
}

/// Publish an accepted observation once; its follow-up survives a failure
/// between the Subscribe writer and App/Library/Jobs writers.
pub(crate) fn publish_completion(
    state: &ApiState,
    subscribe: &Subscribe,
    caller_holds_active_transfer: bool,
) -> Result<(), StoreError> {
    match subscribe.tracking_state.as_str() {
        "paused" => return Ok(()),
        COMPLETED => {
            return effects::resume_for_subscription(
                state,
                subscribe.id,
                caller_holds_active_transfer,
            );
        }
        _ => {}
    }
    effects::ensure_writes(state)?;
    let evidence = observe_completion(state, subscribe, false);
    let event = {
        let guard = state.subscribe_guard(subscribe.id);
        let _guard = guard.lock();
        effects::ensure_writes(state)?;
        if !current_is_unchanged(state, subscribe)? || !evidence.is_current(state)? {
            return Ok(());
        }
        match evidence.check {
            CompletionCheck::Indeterminate => return Ok(()),
            CompletionCheck::Incomplete => {
                state
                    .store
                    .delete_setting(&completion_notice_key(subscribe.id))?;
                return Ok(());
            }
            CompletionCheck::Complete if subscribe.wash_cut => None,
            CompletionCheck::Complete => state.store.accept_subscribe_completion(
                subscribe,
                evidence.catalog.as_ref(),
                crate::job_loop::unix_now().saturating_mul(1_000),
            )?,
        }
    };
    if subscribe.wash_cut {
        return effects::notify_wash_completion(state, subscribe, &evidence);
    }
    if let Some(event) = event {
        tracing::info!(subscribe_id=%subscribe.id, "订阅入库状态已更新为 completed");
        crate::subscribe_job_sync::sync_now_best_effort(state, subscribe.id);
        effects::resume_completion(state, &event, Some(evidence), caller_holds_active_transfer)?;
    }
    Ok(())
}

/// Search worker gate. Returns true when the search should be skipped.
pub(crate) fn skip_search(state: &ApiState, subscribe: &mut Subscribe) -> bool {
    if subscribe.tracking_state != COMPLETED {
        return false;
    }
    let evidence = observe_completion(state, subscribe, false);
    match evidence.check {
        CompletionCheck::Complete => {
            if let Err(error) = effects::resume_for_subscription(state, subscribe.id, false) {
                tracing::warn!(subscribe_id=%subscribe.id, %error, "已完成订阅后续操作等待重试");
            }
            crate::subscribe_job_sync::sync_now_best_effort(state, subscribe.id);
            return true;
        }
        CompletionCheck::Indeterminate => {
            tracing::warn!(subscribe_id = %subscribe.id, "目录或台账快照暂不可用，保持 completed 跳过搜索");
            return true;
        }
        CompletionCheck::Incomplete => {}
    }
    let revived = reactivate_completed_subscribe(state, subscribe, Some(&evidence), None);
    match revived {
        Some(active) => {
            *subscribe = active;
            false
        }
        None => true,
    }
}

fn reactivate_completed_subscribe(
    state: &ApiState,
    subscribe: &Subscribe,
    evidence: Option<&CompletionEvidence>,
    event: Option<&SubscribeCompletionEvent>,
) -> Option<Subscribe> {
    let active = {
        let guard = state.subscribe_guard(subscribe.id);
        let _guard = guard.lock();
        match current_is_unchanged(state, subscribe).and_then(|current| {
            if !current {
                return Ok(false);
            }
            if let Some(event) = event
                && state
                    .store
                    .pending_subscribe_completion(subscribe.id)?
                    .is_none_or(|pending| {
                        pending.event_id != event.event_id
                            || pending.policy_revision != event.policy_revision
                    })
            {
                return Ok(false);
            }
            evidence.map_or(Ok(true), |evidence| evidence.is_current(state))
        }) {
            Ok(true) => {}
            Ok(false) => return None,
            Err(error) => {
                tracing::warn!(subscribe_id = %subscribe.id, %error, "检查订阅恢复条件失败");
                return None;
            }
        }
        let mut active = subscribe.clone();
        active.tracking_state = "active".into();
        if let Err(error) = state.store.update_subscribe(&active) {
            tracing::warn!(subscribe_id = %subscribe.id, %error, "恢复订阅追踪状态失败");
            return None;
        }
        // L4: the completion notice may fire again after the next completion.
        if let Err(error) = state
            .store
            .delete_setting(&completion_notice_key(subscribe.id))
        {
            tracing::warn!(subscribe_id = %subscribe.id, %error, "清除订阅完成通知标记失败");
        }
        tracing::info!(subscribe_id = %subscribe.id, "已完成订阅缺失文件或范围变化，恢复 active 并重新启用搜索任务");
        active
    };
    crate::subscribe_job_sync::sync_now_best_effort(state, active.id);
    Some(active)
}

/// Re-evaluate `completed` subscriptions for `media_ids` after library files are
/// deleted or marked missing. Any subscription that is no longer provably complete
/// returns to `active` and re-enables its scheduled `SubscribeSearch` JobDef.
pub(crate) fn reactivate_completed_for_media(state: &ApiState, media_ids: &[MediaId]) {
    let targets: HashSet<MediaId> = media_ids.iter().copied().collect();
    if targets.is_empty() {
        return;
    }
    let candidates: Vec<Subscribe> = match state.store.list_all_subscribes() {
        Ok(rows) => rows
            .into_iter()
            .filter(|sub| sub.tracking_state == COMPLETED && targets.contains(&sub.media_id))
            .collect(),
        Err(error) => {
            tracing::warn!(%error, "文件删除后检查已完成订阅失败");
            return;
        }
    };
    reactivate_completed_candidates(state, candidates);
}

/// Re-evaluate all `completed` subscriptions after a Library removal clears its files.
pub(crate) fn reactivate_all_completed(state: &ApiState) {
    let candidates: Vec<Subscribe> = match state.store.list_all_subscribes() {
        Ok(rows) => rows
            .into_iter()
            .filter(|sub| sub.tracking_state == COMPLETED)
            .collect(),
        Err(error) => {
            tracing::warn!(%error, "媒体库删除后检查已完成订阅失败");
            return;
        }
    };
    reactivate_completed_candidates(state, candidates);
}

fn reactivate_completed_candidates(state: &ApiState, candidates: Vec<Subscribe>) {
    for subscribe in candidates {
        // After a confirmed file deletion / missing event or library removal, use
        // cached catalog only (no external HTTP IO). If local cache cannot prove the
        // subscription is still complete (Incomplete or Indeterminate), reactivate to
        // `active` so the next search round re-verifies with live catalog instead of
        // remaining permanently stuck `completed` with its search job disabled.
        if library_complete_state(state, &subscribe, true) != CompletionCheck::Complete {
            let _ = reactivate_completed_subscribe(state, &subscribe, None, None);
        }
    }
}

/// Manual cleanup operates only on completed rows, with no filesystem effects.
pub(crate) fn delete_completed_subscription_only(
    state: &ApiState,
    id: SubscribeId,
    expected: Option<&Subscribe>,
    caller_holds_active_transfer: bool,
) -> Result<bool, store::StoreError> {
    delete_completed(state, id, expected, caller_holds_active_transfer, None)
}

fn delete_completed(
    state: &ApiState,
    id: SubscribeId,
    expected: Option<&Subscribe>,
    caller_holds_active_transfer: bool,
    decision: Option<(&SubscribeCompletionEvent, &CompletionEvidence)>,
) -> Result<bool, store::StoreError> {
    let store = state.store.as_ref();
    {
        let guard = state.subscribe_guard(id);
        let _guard = guard.lock();
        if state.subscribe_is_deleting(id)
            || (!caller_holds_active_transfer && state.active_transfers.lock().contains(&id))
        {
            return Ok(false);
        }
        let Some(current) = store.get_subscribe(id)? else {
            return Ok(false);
        };
        if current.tracking_state != COMPLETED || expected.is_some_and(|sub| &current != sub) {
            return Ok(false);
        }
        let deleted = if let Some((event, evidence)) = decision {
            effects::ensure_writes(state)?;
            if !evidence.is_current(state)? || !effects::auto_delete_requested(store)? {
                return Ok(false);
            }
            store.delete_subscribe_for_completion(event)?
        } else {
            store.delete_subscribe(id)?
        };
        if !deleted {
            return Ok(false);
        }
    }
    match store.subscribe_jobs_cleanup(id) {
        Ok(Some(generation)) => {
            if let Err(error) = crate::subscribe_job_sync::cleanup_deleted(state, id, &generation) {
                tracing::warn!(subscribe_id = %id, %error, "已完成订阅已删除，定时搜索任务清理等待后台重协调");
            }
        }
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(subscribe_id = %id, %error, "已完成订阅删除后读取任务清理意图失败");
        }
    }
    tracing::info!(subscribe_id = %id, "已移除已完成订阅记录与搜索任务（保留媒体库文件与下载任务）");
    Ok(true)
}
