//! Consume durable cold-cache coverage rechecks for completed subscriptions.
//! Rechecks only confirm completion, reactivate to `active`, defer on
//! indeterminate/busy state, or drop stale entries — they never emit
//! completion notices, create next seasons, or auto-delete subscriptions.

use std::time::Duration;

use domain::{Coverage, MediaKind, Subscribe};
use store::{
    RegisteredFact, StoreError, SubscribeCompletionCatalog, SubscribeCoverageRecheck,
    SubscribePathPresence,
};

use super::{
    CompletionCheck, CompletionUnits, catalog_is_current, check_observed_units, completion_units,
    current_is_unchanged, effects,
};
use crate::ApiState;

struct RecheckEvidence {
    check: CompletionCheck,
    snapshot: Option<store::SubscribeLibrarySnapshot>,
    catalog: Option<SubscribeCompletionCatalog>,
    missing_facts: Vec<RegisteredFact>,
}

impl RecheckEvidence {
    fn without_snapshot(
        check: CompletionCheck,
        catalog: Option<SubscribeCompletionCatalog>,
    ) -> Self {
        Self {
            check,
            snapshot: None,
            catalog,
            missing_facts: Vec::new(),
        }
    }

    fn has_catalog_or_snapshot(&self) -> bool {
        self.catalog.is_some() || self.snapshot.is_some()
    }

    fn is_current(&self, state: &ApiState) -> Result<bool, StoreError> {
        if let Some(key) = &self.catalog
            && !catalog_is_current(state, key)?
        {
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

fn observe_for_recheck(state: &ApiState, subscribe: &Subscribe) -> RecheckEvidence {
    let (units, catalog) = completion_units(state, subscribe, false);
    let kind = match subscribe.coverage {
        Coverage::Movie => MediaKind::Movie,
        Coverage::Tv { .. } => MediaKind::Tv,
    };
    let units = match units {
        CompletionUnits::Units(units) => units,
        CompletionUnits::NotComplete => {
            let (snapshot, missing_facts) =
                match crate::subscribe_library_read::observe_subscribe_library_facts(
                    state, subscribe, kind,
                ) {
                    Ok(observation) => {
                        match super::snapshot_review_frozen(state, Some(&observation.snapshot)) {
                            Ok(false) => {}
                            Ok(true) => {
                                tracing::debug!(subscribe_id=%subscribe.id, "待处理路径复核关联媒体正在合并，延后覆盖复核");
                                return RecheckEvidence::without_snapshot(
                                    CompletionCheck::Indeterminate,
                                    catalog,
                                );
                            }
                            Err(error) => {
                                tracing::debug!(subscribe_id=%subscribe.id, %error, "无法检查待处理路径复核媒体合并状态，延后覆盖复核");
                                return RecheckEvidence::without_snapshot(
                                    CompletionCheck::Indeterminate,
                                    catalog,
                                );
                            }
                        }
                        let contradicted = dedup_facts(observation.contradicted);
                        let snapshot = (!contradicted.is_empty()).then_some(observation.snapshot);
                        (snapshot, contradicted)
                    }
                    Err(error) => {
                        tracing::debug!(subscribe_id=%subscribe.id, %error, "目录未完结时无法观测矛盾事实");
                        (None, Vec::new())
                    }
                };
            return RecheckEvidence {
                check: CompletionCheck::Incomplete,
                snapshot,
                catalog,
                missing_facts,
            };
        }
        CompletionUnits::Indeterminate => {
            return RecheckEvidence::without_snapshot(CompletionCheck::Indeterminate, catalog);
        }
    };
    if units.is_empty() {
        return RecheckEvidence::without_snapshot(CompletionCheck::Indeterminate, catalog);
    }
    let observation = match crate::subscribe_library_read::observe_subscribe_library_facts(
        state, subscribe, kind,
    ) {
        Ok(observation) => observation,
        Err(error) => {
            tracing::debug!(subscribe_id=%subscribe.id, %error, "无法观测订阅复核完成状态");
            return RecheckEvidence::without_snapshot(CompletionCheck::Indeterminate, catalog);
        }
    };
    match super::snapshot_review_frozen(state, Some(&observation.snapshot)) {
        Ok(false) => {}
        Ok(true) => {
            tracing::debug!(subscribe_id=%subscribe.id, "待处理路径复核关联媒体正在合并，延后覆盖复核");
            return RecheckEvidence::without_snapshot(CompletionCheck::Indeterminate, catalog);
        }
        Err(error) => {
            tracing::debug!(subscribe_id=%subscribe.id, %error, "无法检查待处理路径复核媒体合并状态，延后覆盖复核");
            return RecheckEvidence::without_snapshot(CompletionCheck::Indeterminate, catalog);
        }
    }
    let check = check_observed_units(&units, &observation);
    let mut missing_facts: Vec<RegisteredFact> = observation
        .saved_presence
        .iter()
        .filter(|(_, presence)| **presence == SubscribePathPresence::Missing)
        .filter_map(|((unit, path), _)| {
            let fact = observation.snapshot.saved.get(unit.0, unit.1)?;
            (fact.path.as_deref() == Some(path.as_str())).then(|| RegisteredFact {
                unit: *unit,
                score: fact.score,
                path: path.clone(),
            })
        })
        .collect();
    missing_facts.extend(observation.contradicted);
    let missing_facts = dedup_facts(missing_facts);
    RecheckEvidence {
        check,
        snapshot: Some(observation.snapshot),
        catalog,
        missing_facts,
    }
}

fn dedup_facts(facts: Vec<RegisteredFact>) -> Vec<RegisteredFact> {
    let mut seen = std::collections::HashSet::with_capacity(facts.len());
    facts
        .into_iter()
        .filter(|fact| seen.insert((fact.unit, fact.score, fact.path.clone())))
        .collect()
}

const BATCH: usize = 32;
const RETRY_MS: i64 = 30_000;

pub(super) fn recover_due(state: &ApiState, now_ms: i64) -> Result<usize, StoreError> {
    if effects::ensure_writes(state).is_err() {
        return Ok(0);
    }
    let work = state.store.due_subscribe_coverage_rechecks(now_ms, BATCH)?;
    let mut processed = 0usize;
    for recheck in &work {
        if effects::ensure_writes(state).is_err() {
            break;
        }
        if run_one_recheck(state, recheck, now_ms) {
            processed += 1;
        }
    }
    Ok(processed)
}

pub(crate) fn recover_recheck_for(
    state: &ApiState,
    subscribe_id: domain::SubscribeId,
    now_ms: i64,
) {
    if effects::ensure_writes(state).is_err() {
        return;
    }
    let recheck = match state.store.pending_subscribe_coverage_recheck(subscribe_id) {
        Ok(Some(recheck)) => recheck,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(%subscribe_id, %error, "读取订阅覆盖复核待办失败，等待后台重试");
            return;
        }
    };
    let _ = run_one_recheck(state, &recheck, now_ms);
}

fn run_one_recheck(state: &ApiState, recheck: &SubscribeCoverageRecheck, now_ms: i64) -> bool {
    match process_recheck(state, recheck) {
        Ok(()) => true,
        Err(error) => {
            if effects::ensure_writes(state).is_err() {
                return false;
            }
            tracing::warn!(
                subscribe_id = %recheck.subscribe_id,
                recheck_id = %recheck.recheck_id,
                %error,
                "已完成订阅覆盖复核延后"
            );
            if let Err(error) = state.store.defer_subscribe_coverage_recheck(
                recheck,
                now_ms.saturating_add(RETRY_MS),
                || effects::ensure_writes(state).is_ok(),
            ) {
                tracing::warn!(
                    subscribe_id = %recheck.subscribe_id,
                    recheck_id = %recheck.recheck_id,
                    %error,
                    "订阅覆盖复核退避未写入，持久任务仍保留"
                );
            }
            false
        }
    }
}

fn process_recheck(state: &ApiState, recheck: &SubscribeCoverageRecheck) -> Result<(), StoreError> {
    effects::ensure_writes(state)?;
    let Some(subscribe) = state.store.get_subscribe(recheck.subscribe_id)? else {
        return Ok(());
    };
    if !state.store.subscribe_coverage_recheck_is_current(recheck)? {
        state
            .store
            .acknowledge_subscribe_coverage_recheck(recheck, || effects::ensure_writes(state))?;
        return Ok(());
    }
    if state
        .store
        .subscribe_coverage_review_frozen(subscribe.media_id)?
    {
        return Err(StoreError::Conflict("Subscribe Media is merging".into()));
    }
    if let Some(key) = &recheck.catalog
        && !catalog_is_current(state, key)?
    {
        tracing::debug!(
            subscribe_id = %recheck.subscribe_id,
            recheck_id = %recheck.recheck_id,
            old_revision = key.revision,
            old_tmdb_id = %key.tmdb_id,
            "目录版本已变更，丢弃旧观察并使用当前目录重新评估覆盖"
        );
    }
    let media_rev_before = state.store.media_revision(subscribe.media_id)?;
    let evidence = observe_for_recheck(state, &subscribe);
    effects::ensure_writes(state)?;
    match evidence.check {
        CompletionCheck::Complete => {
            if !evidence.is_current(state)? {
                return Err(StoreError::Conflict(
                    "completion evidence changed during coverage recheck".into(),
                ));
            }
            if state.store.subscribe_coverage_recheck_is_current(recheck)? {
                state
                    .store
                    .acknowledge_subscribe_coverage_recheck(recheck, || {
                        effects::ensure_writes(state)
                    })?;
            }
            Ok(())
        }
        CompletionCheck::Indeterminate => Err(StoreError::Conflict(
            "coverage recheck evidence unavailable".into(),
        )),
        CompletionCheck::Incomplete => {
            reactivate_for_recheck(state, &subscribe, &evidence, media_rev_before, recheck)
        }
    }
}

fn reactivate_for_recheck(
    state: &ApiState,
    subscribe: &Subscribe,
    evidence: &RecheckEvidence,
    media_rev_before: Option<i64>,
    recheck: &SubscribeCoverageRecheck,
) -> Result<(), StoreError> {
    if evidence.check != CompletionCheck::Incomplete {
        return Err(StoreError::Conflict(
            "only incomplete evidence can reactivate a subscription".into(),
        ));
    }
    let applied = {
        let guard = state.subscribe_guard(subscribe.id);
        let Some(_guard) = guard.try_lock() else {
            return Err(StoreError::WriteBusy);
        };
        effects::ensure_writes(state)?;
        if state.subscribe_is_deleting(subscribe.id) {
            return Err(StoreError::Conflict(
                "Subscribe deletion is still in progress".into(),
            ));
        }
        if !state.store.subscribe_coverage_recheck_is_current(recheck)? {
            return Ok(());
        }
        if !current_is_unchanged(state, subscribe)? {
            return Err(StoreError::Conflict(
                "Subscribe changed during coverage recheck".into(),
            ));
        }
        if !evidence.is_current(state)? {
            return Err(StoreError::Conflict(
                "completion evidence changed during coverage recheck".into(),
            ));
        }
        if super::media_or_review_frozen(state, subscribe.media_id, evidence.snapshot.as_ref())? {
            return Err(StoreError::Conflict("Subscribe Media is merging".into()));
        }
        if !evidence.has_catalog_or_snapshot()
            && matches!(
                subscribe.coverage,
                domain::Coverage::Tv {
                    episode_to: None,
                    ..
                }
            )
            && (state.store.media_revision(subscribe.media_id)? != media_rev_before
                || state
                    .store
                    .subscribe_completion_catalog(subscribe.media_id)?
                    .is_some())
        {
            return Err(StoreError::Conflict(
                "media catalog identity changed during coverage recheck".into(),
            ));
        }
        let check = state.clone();
        let reactivated = state.writers.with_write_admission(
            Duration::ZERO,
            move || effects::ensure_writes(&check),
            || {
                state.store.reactivate_for_coverage_recheck(
                    subscribe,
                    recheck,
                    &evidence.missing_facts,
                )
            },
        )??;
        if reactivated {
            if let Err(error) = effects::flush_notice_cleanup_locked(state, subscribe.id) {
                tracing::warn!(
                    subscribe_id = %subscribe.id,
                    %error,
                    "清除订阅完成通知标记失败，等待后台重试"
                );
            }
            tracing::info!(
                subscribe_id = %subscribe.id,
                recheck_id = %recheck.recheck_id,
                "覆盖复核确认缺集或重新连载，恢复 active 并重新启用搜索任务"
            );
        }
        reactivated
    };
    if applied {
        crate::subscribe_job_sync::sync_now_best_effort(state, subscribe.id);
    }
    Ok(())
}
