//! Re-evaluate completed subscriptions after default-library or root-ownership
//! changes without network IO.

use domain::{Coverage, MediaKind, Subscribe};
use store::StoreError;

use super::{
    COMPLETED, CompletionCheck, CompletionEvidence, admitted_effect, effects, needs_live_catalog,
    observe_completion,
};
use crate::ApiState;

fn reactivate_under_guard(
    state: &ApiState,
    current: &Subscribe,
    expected_policy: i64,
    evidence: &CompletionEvidence,
    log_msg: &str,
) -> Result<bool, StoreError> {
    let check = state.clone();
    state.writers.with_write_admission(
        std::time::Duration::ZERO,
        move || effects::ensure_writes(&check),
        || {
            state
                .store
                .reactivate_missing_search(current, expected_policy, &evidence.contradicted)
        },
    )??;
    if let Err(error) = effects::flush_notice_cleanup_locked(state, current.id) {
        tracing::warn!(subscribe_id = %current.id, %error, "清除订阅完成通知标记失败，等待后台重试");
    }
    tracing::info!(subscribe_id = %current.id, "{log_msg}");
    Ok(true)
}

/// Re-evaluate one completed default-library subscription without network IO.
/// Cold catalog cache misses hand off to a durable live-catalog coverage recheck.
/// Returns `Ok(true)` when reactivated so the caller syncs Jobs outside guards.
pub(crate) fn recheck_default_change(
    state: &ApiState,
    subscribe: &Subscribe,
    target_library_id: &str,
    now_ms: i64,
    review_is_current: impl Fn() -> Result<bool, StoreError>,
) -> Result<bool, StoreError> {
    if subscribe.wash_cut || subscribe.tracking_state != COMPLETED || subscribe.library_id.is_some()
    {
        return Ok(false);
    }
    let Some(expected_policy) = state.store.subscribe_policy_revision(subscribe.id)? else {
        return Ok(false);
    };
    let evidence = observe_completion(state, subscribe, true);
    if evidence.observation_failed {
        return Err(StoreError::Conflict(
            "completion observation failed during default library review".into(),
        ));
    }
    if !evidence.catalog_is_current(state)? {
        return Err(StoreError::Conflict(
            "catalog target changed during default library review".into(),
        ));
    }
    if let Some(snapshot) = &evidence.snapshot
        && snapshot
            .ownership
            .default_for(snapshot.kind)
            .map(|lib| lib.id.as_str())
            != Some(target_library_id)
    {
        return Err(StoreError::Conflict(
            "default library target changed during review".into(),
        ));
    }
    let cold_catalog_miss = match evidence.check {
        CompletionCheck::Complete => return Ok(false),
        CompletionCheck::Incomplete => false,
        CompletionCheck::Indeterminate if needs_live_catalog(&evidence) => true,
        CompletionCheck::Indeterminate => {
            return Err(StoreError::Conflict(
                "completion observation unavailable during default library review".into(),
            ));
        }
    };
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
    if !review_is_current()? {
        return Err(StoreError::Conflict(
            "default library review superseded".into(),
        ));
    }
    let Some(current) = state.store.get_subscribe(subscribe.id)? else {
        return Ok(false);
    };
    if current.wash_cut || current.tracking_state != COMPLETED || current.library_id.is_some() {
        return Ok(false);
    }
    if state.store.subscribe_policy_revision(subscribe.id)? != Some(expected_policy)
        || &current != subscribe
        || !evidence.is_current(state)?
    {
        return Err(StoreError::Conflict(
            "Subscribe changed during default library review".into(),
        ));
    }
    if evidence.snapshot.is_none() {
        let kind = match current.coverage {
            Coverage::Movie => MediaKind::Movie,
            Coverage::Tv { .. } => MediaKind::Tv,
        };
        if state
            .store
            .default_library(kind)?
            .map(|lib| lib.id)
            .as_deref()
            != Some(target_library_id)
        {
            return Err(StoreError::Conflict(
                "default library target changed during review".into(),
            ));
        }
    }
    if cold_catalog_miss {
        let queued = admitted_effect(state, || {
            state
                .store
                .enqueue_subscribe_coverage_recheck(&current, None, now_ms)
        })?;
        if !queued {
            return Err(StoreError::Conflict(
                "Subscribe changed during default library review".into(),
            ));
        }
        return Ok(false);
    }
    if super::media_or_review_frozen(state, current.media_id, evidence.snapshot.as_ref())? {
        return Err(StoreError::Conflict(
            "Subscribe Media is merging during default library review".into(),
        ));
    }
    reactivate_under_guard(
        state,
        &current,
        expected_policy,
        &evidence,
        "默认媒体库变更后重新启用已完成订阅",
    )
}

/// Re-evaluate one completed subscription (including explicitly bound ones)
/// after a Library root ownership change without network IO. Cold catalog
/// cache misses hand off to a durable live-catalog coverage recheck; file
/// observation errors or unconfirmed snapshots return `Err` so the caller
/// retains its retry row.
pub(crate) fn recheck_root_ownership_change(
    state: &ApiState,
    subscribe: &Subscribe,
    now_ms: i64,
    review_is_current: impl Fn() -> Result<bool, StoreError>,
) -> Result<bool, StoreError> {
    if subscribe.wash_cut || subscribe.tracking_state != COMPLETED {
        return Ok(false);
    }
    let Some(expected_policy) = state.store.subscribe_policy_revision(subscribe.id)? else {
        return Ok(false);
    };
    let evidence = observe_completion(state, subscribe, true);
    if evidence.observation_failed {
        return Err(StoreError::Conflict(
            "completion observation failed during root ownership review".into(),
        ));
    }
    if !evidence.catalog_is_current(state)? {
        return Err(StoreError::Conflict(
            "catalog target changed during root ownership review".into(),
        ));
    }
    let cold_catalog_miss = match evidence.check {
        CompletionCheck::Complete => return Ok(false),
        CompletionCheck::Incomplete => false,
        CompletionCheck::Indeterminate if needs_live_catalog(&evidence) => true,
        CompletionCheck::Indeterminate => {
            return Err(StoreError::Conflict(
                "completion observation unavailable during root ownership review".into(),
            ));
        }
    };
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
    if !review_is_current()? {
        return Err(StoreError::Conflict(
            "root ownership review superseded".into(),
        ));
    }
    let Some(current) = state.store.get_subscribe(subscribe.id)? else {
        return Ok(false);
    };
    if current.wash_cut || current.tracking_state != COMPLETED {
        return Ok(false);
    }
    if state.store.subscribe_policy_revision(subscribe.id)? != Some(expected_policy)
        || &current != subscribe
        || !evidence.is_current(state)?
    {
        return Err(StoreError::Conflict(
            "Subscribe changed during root ownership review".into(),
        ));
    }
    if cold_catalog_miss {
        let queued = admitted_effect(state, || {
            state
                .store
                .enqueue_subscribe_coverage_recheck(&current, None, now_ms)
        })?;
        if !queued {
            return Err(StoreError::Conflict(
                "subscription changed during root review".into(),
            ));
        }
        return Ok(false);
    }
    if super::media_or_review_frozen(state, current.media_id, evidence.snapshot.as_ref())? {
        return Err(StoreError::Conflict(
            "Subscribe Media is merging during root ownership review".into(),
        ));
    }
    reactivate_under_guard(
        state,
        &current,
        expected_policy,
        &evidence,
        "根目录归属变更后重新启用已完成订阅",
    )
}
