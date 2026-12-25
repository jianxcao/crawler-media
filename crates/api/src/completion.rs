//! M4a: `completed` tracking state for bounded or TMDB-ended open-window,
//! non-wash subscriptions. Entering `completed` disables the scheduled
//! `SubscribeSearch` JobDef so finished shows stop firing empty search rounds;
//! editing/resuming or losing a library file reactivates it.

use domain::{Coverage, MediaKind, Subscribe, SubscribeId};

use crate::ApiState;
use store::{StoreError, SubscribeCompletionCatalog, SubscribeCompletionEvent};

mod catalog;
mod effects;
mod ownership_recheck;
mod recheck;
use catalog::{CompletionUnits, completion_units};
pub(crate) use effects::{
    admitted_effect, flush_notice_cleanup_locked, recover_due, spawn_recovery,
};
pub(crate) use ownership_recheck::{recheck_default_change, recheck_root_ownership_change};
pub(crate) use recheck::recover_recheck_for;

pub(crate) const COMPLETED: &str = "completed";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CompletionCheck {
    Complete,
    Incomplete,
    /// Transient catalog/storage/snapshot failure: never treat as a confirmed missing file.
    Indeterminate,
}

pub(super) fn snapshot_review_frozen(
    state: &ApiState,
    snapshot: Option<&store::SubscribeLibrarySnapshot>,
) -> Result<bool, StoreError> {
    let Some(snapshot) = snapshot else {
        return Ok(false);
    };
    for media_id in snapshot.pending_review_media_ids() {
        if state.store.subscribe_coverage_review_frozen(media_id)? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn media_or_review_frozen(
    state: &ApiState,
    media_id: domain::MediaId,
    snapshot: Option<&store::SubscribeLibrarySnapshot>,
) -> Result<bool, StoreError> {
    if state.store.subscribe_coverage_review_frozen(media_id)? {
        return Ok(true);
    }
    snapshot_review_frozen(state, snapshot)
}

pub(crate) fn auto_delete_completed_enabled(store: &store::Store) -> bool {
    store
        .get_setting(crate::settings_keys::SUBSCRIBE_AUTO_DELETE_COMPLETED)
        .ok()
        .flatten()
        .is_some_and(|raw| matches!(raw.trim(), "1" | "true" | "on"))
}

/// Owned proof from the manual search's out-of-lock catalog and file checks.
pub(crate) struct ManualSearchPrecheck {
    subscribe: Subscribe,
    media_revision: i64,
    policy_revision: i64,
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
        let policy_revision = state
            .store
            .subscribe_policy_revision(subscribe.id)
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
                policy_revision,
                evidence,
            }),
        }
    }

    pub(crate) fn policy_revision(&self) -> i64 {
        self.policy_revision
    }

    pub(crate) fn contradicted(&self) -> &[store::RegisteredFact] {
        &self.evidence.contradicted
    }

    /// Caller holds the Subscribe guard. Only database evidence is re-read.
    pub(crate) fn is_current(
        &self,
        state: &ApiState,
        current: &Subscribe,
    ) -> Result<bool, StoreError> {
        Ok(&self.subscribe == current
            && state.store.media_revision(current.media_id)? == Some(self.media_revision)
            && state.store.subscribe_policy_revision(current.id)? == Some(self.policy_revision)
            && !media_or_review_frozen(state, current.media_id, self.evidence.snapshot.as_ref())?
            && self.evidence.is_current(state)?)
    }
}

pub(crate) struct CompletionEvidence {
    pub(crate) check: CompletionCheck,
    units: Vec<store::SubscribeUnit>,
    pub(crate) snapshot: Option<store::SubscribeLibrarySnapshot>,
    catalog: Option<SubscribeCompletionCatalog>,
    pub(crate) observation_failed: bool,
    pub(crate) contradicted: Vec<store::RegisteredFact>,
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
            observation_failed: false,
            contradicted: Vec::new(),
        }
    }

    pub(crate) fn catalog_is_current(&self, state: &ApiState) -> Result<bool, StoreError> {
        match &self.catalog {
            Some(key) => catalog_is_current(state, key),
            None => Ok(true),
        }
    }

    pub(crate) fn is_current(&self, state: &ApiState) -> Result<bool, StoreError> {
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

pub(crate) fn needs_live_catalog(evidence: &CompletionEvidence) -> bool {
    evidence.check == CompletionCheck::Indeterminate
        && !evidence.observation_failed
        && evidence.snapshot.is_none()
        && evidence.catalog.is_some()
}

pub(crate) use effects::ensure_writes as ensure_writes_public;

pub(crate) fn observe_completion(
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
            let mut evidence =
                CompletionEvidence::without_snapshot(CompletionCheck::Indeterminate, catalog);
            evidence.observation_failed = true;
            return evidence;
        }
    };
    match snapshot_review_frozen(state, Some(&observation.snapshot)) {
        Ok(false) => {}
        Ok(true) => {
            tracing::debug!(subscribe_id=%subscribe.id, "待处理路径复核关联媒体正在合并，暂缓完成判定");
            return CompletionEvidence {
                check: CompletionCheck::Indeterminate,
                units: units.to_vec(),
                snapshot: Some(observation.snapshot),
                catalog,
                observation_failed: true,
                contradicted: Vec::new(),
            };
        }
        Err(error) => {
            tracing::debug!(subscribe_id=%subscribe.id, %error, "无法检查待处理路径复核媒体合并状态，暂缓完成判定");
            return CompletionEvidence {
                check: CompletionCheck::Indeterminate,
                units: units.to_vec(),
                snapshot: Some(observation.snapshot),
                catalog,
                observation_failed: true,
                contradicted: Vec::new(),
            };
        }
    }
    CompletionEvidence {
        check: check_observed_units(units, &observation),
        units: units.to_vec(),
        snapshot: Some(observation.snapshot),
        catalog,
        observation_failed: false,
        contradicted: observation.contradicted,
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

pub(crate) fn catalog_is_current(
    state: &ApiState,
    key: &SubscribeCompletionCatalog,
) -> Result<bool, StoreError> {
    Ok(state
        .store
        .subscribe_completion_catalog(key.media_id)?
        .as_ref()
        == Some(key))
}

pub(crate) struct UnitRequirement {
    pub(crate) required: bool,
    pub(crate) catalog: Option<SubscribeCompletionCatalog>,
}

/// Returns the required dependency status and catalog revision token so callers
/// can revalidate before committing under the Subscribe guard.
pub(crate) fn completed_unit_requirement(
    state: &ApiState,
    subscribe: &Subscribe,
    unit: store::SubscribeUnit,
) -> Result<UnitRequirement, StoreError> {
    let open_completed = subscribe.tracking_state == COMPLETED
        && matches!(
            subscribe.coverage,
            Coverage::Tv {
                episode_to: None,
                ..
            }
        );
    if !open_completed {
        return Ok(UnitRequirement {
            required: crate::subscribe_library_read::tracks_unit(subscribe, unit),
            catalog: None,
        });
    }
    let (units, catalog) = completion_units(state, subscribe, true);
    if let Some(key) = &catalog
        && !catalog_is_current(state, key)?
    {
        schedule_completion_recheck(state, subscribe, Some(key));
        return Err(StoreError::Conflict(
            "open-window catalog target changed during coverage review".into(),
        ));
    }
    match units {
        CompletionUnits::Units(units) => Ok(UnitRequirement {
            required: units.contains(&unit),
            catalog,
        }),
        CompletionUnits::NotComplete => {
            schedule_completion_recheck(state, subscribe, catalog.as_ref());
            Err(StoreError::Conflict(
                "open-window catalog no longer complete; recheck queued".into(),
            ))
        }
        CompletionUnits::Indeterminate => {
            schedule_completion_recheck(state, subscribe, catalog.as_ref());
            Err(StoreError::Conflict(
                "open-window catalog unavailable; recheck queued".into(),
            ))
        }
    }
}

fn schedule_completion_recheck(
    state: &ApiState,
    subscribe: &Subscribe,
    catalog: Option<&SubscribeCompletionCatalog>,
) {
    if subscribe.wash_cut || subscribe.tracking_state != COMPLETED {
        return;
    }
    let now_ms = crate::job_loop::unix_now().saturating_mul(1_000);
    let check = state.clone();
    let result = state.writers.with_write_admission(
        std::time::Duration::ZERO,
        move || effects::ensure_writes(&check),
        || {
            state
                .store
                .enqueue_subscribe_coverage_recheck(subscribe, catalog, now_ms)
        },
    );
    match result {
        Ok(Ok(_)) => {}
        Ok(Err(error)) | Err(error) => {
            tracing::warn!(
                subscribe_id = %subscribe.id,
                %error,
                "开放区间目录复核入队延后，保留覆盖复查待办"
            );
        }
    }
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
                effects::admitted_effect(state, || {
                    state
                        .store
                        .delete_setting(&completion_notice_key(subscribe.id))
                })?;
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
    match state
        .store
        .subscribe_coverage_review_frozen(subscribe.media_id)
    {
        Ok(false) => {}
        Ok(true) => {
            tracing::info!(subscribe_id = %subscribe.id, "订阅关联媒体正在合并，保持 completed 跳过搜索");
            return true;
        }
        Err(error) => {
            tracing::warn!(subscribe_id = %subscribe.id, %error, "无法检查媒体合并状态，保持 completed 跳过搜索");
            return true;
        }
    }
    let policy_revision = match state.store.subscribe_policy_revision(subscribe.id) {
        Ok(Some(rev)) => rev,
        Ok(None) => return true,
        Err(error) => {
            tracing::warn!(subscribe_id = %subscribe.id, %error, "无法读取订阅策略版本，保持 completed 跳过搜索");
            return true;
        }
    };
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
    let revived =
        reactivate_completed_subscribe(state, subscribe, Some(&evidence), None, policy_revision);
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
    policy_revision: i64,
) -> Option<Subscribe> {
    let active = {
        let guard = state.subscribe_guard(subscribe.id);
        let _guard = guard.lock();
        match current_is_unchanged(state, subscribe).and_then(|current| {
            if !current {
                return Ok(false);
            }
            if media_or_review_frozen(
                state,
                subscribe.media_id,
                evidence.and_then(|ev| ev.snapshot.as_ref()),
            )? {
                return Ok(false);
            }
            if state.store.subscribe_policy_revision(subscribe.id)? != Some(policy_revision) {
                return Ok(false);
            }
            if let Some(event) = event
                && state
                    .store
                    .pending_subscribe_completion(subscribe.id)?
                    .is_none_or(|pending| {
                        pending.event_id != event.event_id
                            || pending.policy_revision != event.policy_revision
                            || pending.media_id != event.media_id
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
        let write_res = if subscribe.wash_cut {
            effects::admitted_effect(state, || state.store.update_subscribe(&active))
        } else {
            let contradicted = evidence.map_or(&[][..], |ev| ev.contradicted.as_slice());
            effects::admitted_effect(state, || {
                state
                    .store
                    .reactivate_missing_search(subscribe, policy_revision, contradicted)
            })
        };
        if let Err(error) = write_res {
            tracing::warn!(subscribe_id = %subscribe.id, %error, "恢复订阅追踪状态失败");
            return None;
        }
        // L4: the completion notice may fire again after the next completion.
        if let Err(error) = effects::flush_notice_cleanup_locked(state, active.id) {
            tracing::warn!(subscribe_id = %active.id, %error, "清除订阅完成通知标记失败，等待后台重试");
        }
        tracing::info!(subscribe_id = %subscribe.id, "已完成订阅缺失文件或范围变化，恢复 active 并重新启用搜索任务");
        active
    };
    crate::subscribe_job_sync::sync_now_best_effort(state, active.id);
    Some(active)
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
        let _guard = if decision.is_some() {
            guard.try_lock().ok_or(store::StoreError::WriteBusy)?
        } else {
            guard.lock()
        };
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
            if !evidence.is_current(state)?
                || !effects::auto_delete_requested(store)?
                || media_or_review_frozen(state, current.media_id, evidence.snapshot.as_ref())?
            {
                return Ok(false);
            }
            store.delete_subscribe_for_completion(event, || effects::ensure_writes(state))?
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
