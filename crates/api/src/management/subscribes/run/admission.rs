//! Manual admission keeps ownership across IO without retaining a Subscribe lock.
use std::collections::HashMap;

use domain::{Subscribe, SubscribeId};

use crate::delivery::RoutedDownloader;
use crate::management::{ApiError, ApiState};

pub(super) struct ActiveRun<'a> {
    state: &'a ApiState,
    id: SubscribeId,
}

impl<'a> ActiveRun<'a> {
    pub(super) fn begin(state: &'a ApiState, id: SubscribeId) -> Result<Self, ApiError> {
        if !state.active_transfers.lock().insert(id) {
            return Err(super::lifecycle_conflict(
                "subscription.running",
                "订阅正在处理，无法重复运行",
            ));
        }
        Ok(Self { state, id })
    }
}

impl Drop for ActiveRun<'_> {
    fn drop(&mut self) {
        self.state.active_transfers.lock().remove(&self.id);
        self.state.subscribe_round_finished.notify_waiters();
    }
}

/// Caller holds the Subscribe guard only while validating/publishing SQL facts.
pub(crate) fn ensure_current(state: &ApiState, expected: &Subscribe) -> Result<(), ApiError> {
    super::reject_if_inactive(state, expected.id, expected)?;
    if state.store.get_subscribe(expected.id)?.as_ref() != Some(expected) {
        return Err(super::lifecycle_conflict(
            "subscription.changed",
            "订阅配置已变更，跳过本轮结果",
        ));
    }
    Ok(())
}

/// Accepted and unknown tasks are already tracked by their own operations.
/// Keep pre-submit failures without overwriting a newer delivery or recreating
/// a deleted subscription.
pub(super) fn record_accepted(
    state: &ApiState,
    (expected, library_id, policy_binding): (
        &Subscribe,
        &str,
        &Option<store::SubscribePolicyBinding>,
    ),
    broken_scored: &[filter::ScoredTorrent],
    orphans: &std::collections::HashMap<String, String>,
    select_deferred: &[(filter::ScoredTorrent, i64, String)],
) -> Result<(), ApiError> {
    let id = expected.id;
    let guard = state.subscribe_guard(id);
    let _guard = guard.lock();
    if state.subscribe_is_deleting(id) || state.store.get_subscribe(id)?.is_none() {
        return Err(super::lifecycle_conflict(
            "subscription.deleting",
            "订阅正在删除或已不存在，跳过本轮结果",
        ));
    }
    let now = crate::job_loop::unix_now();
    for scored in broken_scored {
        state.store.record_rejected_source_if_current(
            id,
            scored.score,
            &scored.torrent,
            orphans.get(&scored.torrent.enclosure),
        )?;
    }
    if !select_deferred.is_empty()
        && ensure_current(state, expected).is_ok()
        && !state.library_work().is_cancelled(library_id)
        && state.store.library_accepts_work(library_id)?
    {
        crate::worker::finish_search::record_select_defers(
            state,
            id,
            policy_binding,
            select_deferred,
            now,
        );
    }
    Ok(())
}

/// Retain only this run's exact accepted deliveries from one pending snapshot.
pub(super) fn observe_current_deliveries(
    store: &crate::Store,
    id: SubscribeId,
    added: &mut subscribe::Added<'_, RoutedDownloader<'_>>,
) -> Result<HashMap<String, store::ObservedPending>, ApiError> {
    if added.chosen.is_empty() {
        return Ok(HashMap::new());
    }
    let observed: HashMap<_, _> = store
        .observe_pending(Some(id))?
        .into_iter()
        .filter_map(|(_, row)| {
            let enclosure = row.pending.torrent.enclosure.clone();
            let submitted = added.submitted_meta.get(&enclosure)?;
            (row.pending.submitted_at.is_some()
                && row.operation_id.is_some()
                && row.operation_id == submitted.operation_id
                && row.info_hash == submitted.info_hash
                && row.pending.downloader_id == submitted.downloader_id)
                .then_some((enclosure, row))
        })
        .collect();
    added
        .chosen
        .retain(|scored| observed.contains_key(&scored.torrent.enclosure));
    Ok(observed)
}

/// Shorten the admitted input's borrows to the local collection observation.
pub(super) fn with_collection_downloader<'a>(
    mut added: subscribe::Added<'a, RoutedDownloader<'a>>,
    routed: &'a RoutedDownloader<'a>,
) -> subscribe::Added<'a, RoutedDownloader<'a>> {
    added.input.downloader = routed;
    added
}
