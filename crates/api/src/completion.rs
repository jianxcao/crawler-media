//! M4a: `completed` tracking state for bounded or TMDB-ended open-window,
//! non-wash subscriptions. Entering `completed` disables the scheduled
//! `SubscribeSearch` JobDef so finished shows stop firing empty search rounds;
//! editing/resuming or losing a library file reactivates it.

use std::collections::HashSet;

use domain::{Coverage, MediaId, MediaKind, Subscribe, SubscribeId};

use crate::ApiState;

pub(crate) const COMPLETED: &str = "completed";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CompletionCheck {
    Complete,
    Incomplete,
    /// Transient catalog/storage/snapshot failure: never treat as a confirmed missing file.
    Indeterminate,
}

enum CompletionUnits {
    Units(Vec<(Option<u32>, Option<u32>)>),
    NotComplete,
    Indeterminate,
}

pub(crate) fn auto_delete_completed_enabled(store: &store::Store) -> bool {
    store
        .get_setting(crate::settings_keys::SUBSCRIBE_AUTO_DELETE_COMPLETED)
        .ok()
        .flatten()
        .is_some_and(|raw| matches!(raw.trim(), "1" | "true" | "on"))
}

fn is_ended_show_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "ended" | "canceled" | "cancelled"
    )
}

/// Resolve the concrete `(season, episode)` slots that must exist on disk for
/// `subscribe` to be considered complete.
///
/// - Movies and bounded TV windows (`episode_to: Some(_)`) use `coverage.units()`.
/// - Open TV windows (`episode_to: None`) resolve to the season's episode list
///   only when the catalog explicitly marks the show as `Ended` / `Canceled`
///   and none of the listed episodes have a future air date.
/// - When `cached_only` is true, only durable local catalog cache is consulted
///   (never external HTTP IO), returning `Indeterminate` on cache miss.
fn completion_units(state: &ApiState, subscribe: &Subscribe, cached_only: bool) -> CompletionUnits {
    match subscribe.coverage {
        Coverage::Movie
        | Coverage::Tv {
            episode_to: Some(_),
            ..
        } => {
            let units = subscribe.coverage.units();
            if units.is_empty() {
                CompletionUnits::NotComplete
            } else {
                CompletionUnits::Units(units)
            }
        }
        Coverage::Tv {
            season,
            episode_from,
            episode_to: None,
        } => {
            let media = match state.store.get_media(subscribe.media_id) {
                Ok(Some(media)) => media,
                Ok(None) => return CompletionUnits::NotComplete,
                Err(_) => return CompletionUnits::Indeterminate,
            };
            if media.kind != MediaKind::Tv {
                return CompletionUnits::NotComplete;
            }
            let Some(tmdb_id) = media.tmdb_id.as_deref() else {
                return CompletionUnits::NotComplete;
            };
            // Catalog calls must run without holding any Store lock.
            let meta = if cached_only {
                match state.catalog.cached_metadata_with_preferences(
                    MediaKind::Tv,
                    tmdb_id,
                    &[],
                    &[],
                ) {
                    Ok(Some(meta)) => meta,
                    Ok(None) | Err(_) => return CompletionUnits::Indeterminate,
                }
            } else {
                match state.catalog.metadata(MediaKind::Tv, tmdb_id) {
                    Ok(Some(meta)) => meta,
                    Ok(None) => return CompletionUnits::NotComplete,
                    Err(_) => return CompletionUnits::Indeterminate,
                }
            };
            if !meta.status.as_deref().is_some_and(is_ended_show_status) {
                return CompletionUnits::NotComplete;
            }
            let episodes = if cached_only {
                match state.catalog.cached_season_episodes(tmdb_id, season) {
                    Ok(Some(episodes)) => episodes,
                    Ok(None) | Err(_) => return CompletionUnits::Indeterminate,
                }
            } else {
                match state.catalog.season_episodes(tmdb_id, season) {
                    Ok(episodes) => episodes,
                    Err(_) => return CompletionUnits::Indeterminate,
                }
            };
            let today = crate::compact_time::local_date(crate::job_loop::unix_now());
            let mut units = Vec::new();
            for ep in episodes {
                if ep.episode_number < episode_from {
                    continue;
                }
                if ep
                    .air_date
                    .as_deref()
                    .and_then(|date| date.get(..10))
                    .is_some_and(|date| date > today.as_str())
                {
                    return CompletionUnits::NotComplete;
                }
                units.push((Some(season), Some(ep.episode_number)));
            }
            if units.is_empty() {
                CompletionUnits::NotComplete
            } else {
                CompletionUnits::Units(units)
            }
        }
    }
}

/// Every unit of a bounded (or TMDB-ended open-window), non-wash coverage owns
/// a file that still exists.
pub(crate) fn library_complete(state: &ApiState, subscribe: &Subscribe) -> bool {
    library_complete_state(state, subscribe, false) == CompletionCheck::Complete
}

pub(crate) fn library_complete_state(
    state: &ApiState,
    subscribe: &Subscribe,
    cached_only: bool,
) -> CompletionCheck {
    if subscribe.wash_cut {
        return CompletionCheck::Incomplete;
    }
    units_on_disk_state(state, subscribe, cached_only)
}

/// Every unit of the coverage has a fact whose file exists.
/// Unlike `library_complete`, wash-cut subscriptions are not excluded.
pub(crate) fn units_on_disk(state: &ApiState, subscribe: &Subscribe) -> bool {
    units_on_disk_state(state, subscribe, false) == CompletionCheck::Complete
}

fn units_on_disk_state(
    state: &ApiState,
    subscribe: &Subscribe,
    cached_only: bool,
) -> CompletionCheck {
    // G-L1: only facts inside the subscription's target library count.
    let units = match completion_units(state, subscribe, cached_only) {
        CompletionUnits::Units(units) => units,
        CompletionUnits::NotComplete => return CompletionCheck::Incomplete,
        CompletionUnits::Indeterminate => return CompletionCheck::Indeterminate,
    };
    let kind = match subscribe.coverage {
        Coverage::Movie => domain::MediaKind::Movie,
        Coverage::Tv { .. } => domain::MediaKind::Tv,
    };
    let Ok(facts) =
        crate::subscribe_library_read::read_subscribe_library_facts(state, subscribe, kind)
    else {
        return CompletionCheck::Indeterminate;
    };
    let all_present = units.iter().all(|(season, episode)| {
        facts
            .get(*season, *episode)
            .and_then(|fact| fact.path.as_deref())
            .is_some_and(|path| std::path::Path::new(path).exists())
    });
    if all_present {
        CompletionCheck::Complete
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

/// After Transfer / search, publish completion only for the Subscribe observed.
/// The returned value includes this call's own accepted state transition.
pub(crate) fn mark_if_complete(state: &ApiState, subscribe: &Subscribe) -> Option<Subscribe> {
    if subscribe.tracking_state == "paused" {
        return None;
    }
    let complete = library_complete(state, subscribe);
    let accepted = {
        let guard = state.subscribe_guard(subscribe.id);
        let _guard = guard.lock();
        match accept_completion(state, subscribe, complete) {
            Ok(accepted) => accepted?,
            Err(error) => {
                tracing::warn!(subscribe_id = %subscribe.id, %error, "更新订阅追踪状态失败");
                return None;
            }
        }
    };
    if complete {
        crate::subscribe_job_sync::sync_now_best_effort(state, accepted.id);
        create_next_season(state, &accepted);
    }
    Some(accepted)
}

fn accept_completion(
    state: &ApiState,
    subscribe: &Subscribe,
    complete: bool,
) -> Result<Option<Subscribe>, store::StoreError> {
    if !current_is_unchanged(state, subscribe)? {
        return Ok(None);
    }
    let mut accepted = subscribe.clone();
    if complete && accepted.tracking_state == "active" {
        accepted.tracking_state = COMPLETED.into();
        state.store.update_subscribe(&accepted)?;
        tracing::info!(subscribe_id = %subscribe.id, "订阅已全部入库，标记 completed，后续搜索跳过索引站");
    }
    Ok(Some(accepted))
}

fn auto_next_key(id: domain::SubscribeId) -> String {
    format!("subscribe.auto_next_season:{id}")
}

fn next_created_key(id: domain::SubscribeId) -> String {
    format!("subscribe.next_season_created:{id}")
}

/// G-M3: opt-in per subscription (stored as a setting, default off).
pub(crate) fn set_auto_next_season(state: &ApiState, id: domain::SubscribeId, on: bool) {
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

/// G-M3: once a single-season subscription completes and the catalog lists
/// season S+1, create one open subscription for it (copying filter, library,
/// downloader and wash settings). Idempotent. Call without the store lock.
fn create_next_season(state: &ApiState, subscribe: &Subscribe) {
    let Coverage::Tv { season, .. } = subscribe.coverage else {
        return;
    };
    let store = state.store.as_ref();
    let media = match next_season_enabled(store, subscribe.id).and_then(|enabled| {
        if enabled {
            store.get_media(subscribe.media_id)
        } else {
            Ok(None)
        }
    }) {
        Ok(Some(media)) => media,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(subscribe_id = %subscribe.id, %error, "读取下一季自动订阅配置失败");
            return;
        }
    };
    let Some(tmdb_id) = media.tmdb_id.as_deref() else {
        return;
    };
    let Some(next) = season.checked_add(1) else {
        tracing::warn!(subscribe_id = %subscribe.id, season, "无法创建超出季编号范围的订阅");
        return;
    };
    match state.catalog.season_episodes(tmdb_id, next) {
        Ok(episodes) if !episodes.is_empty() => {}
        Ok(_) => return,
        Err(error) => {
            tracing::warn!(subscribe_id = %subscribe.id, season = next, %error, "读取下一季目录失败");
            return;
        }
    }
    let published = {
        let guard = state.subscribe_guard(subscribe.id);
        let _guard = guard.lock();
        publish_next_season(state, subscribe, &media, next)
    };
    match published {
        Ok(Some(created)) => {
            tracing::info!(subscribe_id = %subscribe.id, next_subscribe = %created, season = next, "已自动创建下一季订阅");
            crate::worker::notify(
                state,
                "已自动订阅下一季",
                &format!("「{}」第 {next} 季已创建订阅", media.title),
            );
        }
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(subscribe_id = %subscribe.id, %error, "自动创建下一季订阅失败");
        }
    }
}

fn next_season_enabled(
    store: &store::Store,
    id: domain::SubscribeId,
) -> Result<bool, store::StoreError> {
    Ok(store.get_setting(&auto_next_key(id))?.is_some()
        && store.get_setting(&next_created_key(id))?.is_none())
}

/// Only database work runs under the original Subscribe's decision guard.
fn publish_next_season(
    state: &ApiState,
    subscribe: &Subscribe,
    media: &domain::Media,
    next: u32,
) -> Result<Option<domain::SubscribeId>, crate::subscribe_create::CreateError> {
    let store = state.store.as_ref();
    if !current_is_unchanged(state, subscribe)?
        || !next_season_enabled(store, subscribe.id)?
        || store.get_media(subscribe.media_id)?.as_ref() != Some(media)
    {
        return Ok(None);
    }
    let mut follow = subscribe.clone();
    follow.id = domain::SubscribeId::new();
    follow.coverage = Coverage::Tv {
        season: next,
        episode_from: 1,
        episode_to: None,
    };
    follow.tracking_state = "active".into();
    match crate::subscribe_create::create(state, media.clone(), follow, None) {
        Ok((_, created)) => {
            store.put_setting(&next_created_key(subscribe.id), &created.id.to_string())?;
            store.put_setting(&auto_next_key(created.id), "1")?;
            Ok(Some(created.id))
        }
        Err(crate::subscribe_create::CreateError::Overlap(other)) => {
            store.put_setting(&next_created_key(subscribe.id), &other.to_string())?;
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Search worker gate. Returns true when the search should be skipped.
pub(crate) fn skip_search(state: &ApiState, subscribe: &mut Subscribe) -> bool {
    if subscribe.tracking_state != COMPLETED {
        return false;
    }
    match library_complete_state(state, subscribe, false) {
        CompletionCheck::Complete => {
            crate::subscribe_job_sync::sync_now_best_effort(state, subscribe.id);
            return true;
        }
        CompletionCheck::Indeterminate => {
            tracing::warn!(subscribe_id = %subscribe.id, "目录或台账快照暂不可用，保持 completed 跳过搜索");
            return true;
        }
        CompletionCheck::Incomplete => {}
    }
    let revived = reactivate_completed_subscribe(state, subscribe);
    match revived {
        Some(active) => {
            *subscribe = active;
            false
        }
        None => true,
    }
}

fn reactivate_completed_subscribe(state: &ApiState, subscribe: &Subscribe) -> Option<Subscribe> {
    let active = {
        let guard = state.subscribe_guard(subscribe.id);
        let _guard = guard.lock();
        match current_is_unchanged(state, subscribe) {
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
            .delete_setting(&format!("subscribe.completed:{}", subscribe.id))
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
            let _ = reactivate_completed_subscribe(state, &subscribe);
        }
    }
}

/// When `subscribe.auto_delete_completed` is enabled, remove ONLY the completed
/// subscription's records and its scheduled `SubscribeSearch` JobDef, leaving
/// library files and downloader torrents untouched.
pub(crate) fn auto_delete_completed_if_enabled(
    state: &ApiState,
    subscribe: &Subscribe,
    caller_holds_active_transfer: bool,
) -> bool {
    if subscribe.tracking_state != COMPLETED || !auto_delete_completed_enabled(state.store.as_ref())
    {
        return false;
    }
    match delete_completed_subscription_only(
        state,
        subscribe.id,
        Some(subscribe),
        caller_holds_active_transfer,
    ) {
        Ok(deleted) => deleted,
        Err(error) => {
            tracing::warn!(subscribe_id = %subscribe.id, %error, "自动清理已完成订阅失败");
            false
        }
    }
}

/// Delete a single `completed` subscription's records and `SubscribeSearch` JobDef
/// without touching any library files or downloader torrents.
pub(crate) fn delete_completed_subscription_only(
    state: &ApiState,
    id: SubscribeId,
    expected: Option<&Subscribe>,
    caller_holds_active_transfer: bool,
) -> Result<bool, store::StoreError> {
    let guard = state.subscribe_guard(id);
    let _guard = guard.lock();
    if state.subscribe_is_deleting(id) {
        return Ok(false);
    }
    // Unless the caller itself holds the `ActiveTransfer` guard for `id`, never
    // delete a subscription while a Transfer round is actively placing files for it.
    if !caller_holds_active_transfer && state.active_transfers.lock().contains(&id) {
        return Ok(false);
    }
    let store = state.store.as_ref();
    let Some(current) = store.get_subscribe(id)? else {
        return Ok(false);
    };
    if current.tracking_state != COMPLETED {
        return Ok(false);
    }
    if let Some(expected) = expected
        && current != *expected
    {
        return Ok(false);
    }
    if !store.delete_subscribe(id)? {
        return Ok(false);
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
    for key in [
        format!("subscribe.completed:{id}"),
        auto_next_key(id),
        next_created_key(id),
    ] {
        let _ = store.delete_setting(&key);
    }
    tracing::info!(subscribe_id = %id, "已移除已完成订阅记录与搜索任务（保留媒体库文件与下载任务）");
    Ok(true)
}
