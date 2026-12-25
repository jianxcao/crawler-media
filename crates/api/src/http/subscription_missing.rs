//! Manual search for still-missing Subscribe coverage.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::http::{err, ok};
use crate::management::ApiState;
use crate::subscribe_library_read::SubscribeLibraryObservation;

struct MissingSearchObservation {
    subscribe: domain::Subscribe,
    media: domain::Media,
    policy_revision: i64,
    cap: Option<u32>,
    library: SubscribeLibraryObservation,
}

fn coverage_unavailable() -> Response {
    err(
        StatusCode::SERVICE_UNAVAILABLE,
        "subscription.completion_check_unavailable",
        "暂时无法确认订阅文件状态，请稍后重试",
    )
}

fn ensure_completed_subscribe_searchable(
    state: &ApiState,
    subscribe: &domain::Subscribe,
    library: &SubscribeLibraryObservation,
) -> Result<(), Response> {
    match crate::completion::media_or_review_frozen(
        state,
        subscribe.media_id,
        Some(&library.snapshot),
    ) {
        Ok(false) => {}
        Ok(true) => {
            return Err(err(
                StatusCode::CONFLICT,
                "subscription.merging",
                "媒体正在合并，请稍后重试",
            ));
        }
        Err(error) => {
            tracing::debug!(
                subscribe_id = %subscribe.id,
                %error,
                "缺失资源搜索无法检查媒体合并状态"
            );
            return Err(coverage_unavailable());
        }
    }
    match crate::completion::completion_for_observed_library(state, subscribe, library) {
        crate::completion::CompletionCheck::Complete => Err(err(
            StatusCode::CONFLICT,
            "subscription.completed",
            "订阅已完成，无需继续搜索",
        )),
        crate::completion::CompletionCheck::Indeterminate => Err(coverage_unavailable()),
        crate::completion::CompletionCheck::Incomplete => Ok(()),
    }
}

fn precheck_missing_search(
    state: &ApiState,
    id: &str,
    user_id: domain::UserId,
) -> Result<MissingSearchObservation, Response> {
    let (subscribe, media) = super::subscriptions::resolve_subscribe(state, id, user_id)?;
    if state.subscribe_is_deleting(subscribe.id) {
        return Err(err(
            StatusCode::CONFLICT,
            "subscription.deleting",
            "订阅正在删除，无法搜索缺失资源",
        ));
    }
    if subscribe.tracking_state == "paused" {
        return Err(err(
            StatusCode::CONFLICT,
            "subscription.paused",
            "订阅已暂停，无法搜索缺失资源",
        ));
    }
    let policy_revision = match state.store.subscribe_policy_revision(subscribe.id) {
        Ok(Some(rev)) => rev,
        Ok(None) => {
            return Err(err(
                StatusCode::NOT_FOUND,
                "subscription.not_found",
                "订阅不存在",
            ));
        }
        Err(error) => {
            tracing::debug!(
                subscribe_id = %subscribe.id,
                %error,
                "缺失资源搜索无法读取订阅策略版本"
            );
            return Err(coverage_unavailable());
        }
    };
    let library = crate::subscribe_library_read::observe_subscribe_library_facts(
        state, &subscribe, media.kind,
    )
    .map_err(|error| {
        tracing::debug!(subscribe_id=%subscribe.id, %error, "缺失资源搜索无法观察订阅文件");
        coverage_unavailable()
    })?;
    if library.uncertain_in_scope(&subscribe) {
        return Err(coverage_unavailable());
    }
    if subscribe.tracking_state == crate::completion::COMPLETED {
        ensure_completed_subscribe_searchable(state, &subscribe, &library)?;
    }
    let cap = crate::air_gate::aired_cap(state, &subscribe, &media);
    Ok(MissingSearchObservation {
        subscribe,
        media,
        policy_revision,
        cap,
        library,
    })
}

pub(crate) async fn run_missing_search(
    State(state): State<ApiState>,
    axum::Extension(user_id): axum::Extension<domain::UserId>,
    Path(id): Path<String>,
) -> Response {
    // Perform any live completion check and `aired_cap` (which may perform external
    // TMDB HTTP IO) OUTSIDE `with_write_admission` so catalog latency cannot exhaust
    // the 1s write deadline or wrongly reactivate a legitimately completed show.
    let pre_state = state.clone();
    let pre_id = id.clone();
    let prechecked = match state
        .http_work
        .run_to_completion(move || precheck_missing_search(&pre_state, &pre_id, user_id))
        .await
    {
        Ok(Ok(pair)) => pair,
        Ok(Err(response)) => return response,
        Err(crate::blocking_budget::BlockingError::Busy) => {
            return super::store_wait::busy_response();
        }
        Err(error) => {
            tracing::error!(%error, "订阅缺失资源搜索前校验失败");
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "runtime.worker_failed",
                &error.to_string(),
            );
        }
    };
    let reactivated_id = std::sync::Arc::new(parking_lot::Mutex::new(None));
    let reactivated_slot = reactivated_id.clone();
    let blocking = state.clone();
    let worker_state = state.clone();
    let response = super::subscriptions::guarded_blocking(&blocking, move || {
        missing_search_blocking(worker_state, user_id, id, &prechecked, &reactivated_slot)
    })
    .await;
    let reactivated = *reactivated_id.lock();
    if let Some(sub_id) = reactivated {
        super::subscriptions::finish_reactivated_subscribe(&state, sub_id).await;
    }
    response
}

fn missing_search_blocking(
    state: ApiState,
    user_id: domain::UserId,
    id: String,
    prechecked: &MissingSearchObservation,
    reactivated_slot: &parking_lot::Mutex<Option<domain::SubscribeId>>,
) -> Response {
    let (initial, _) = match super::subscriptions::resolve_subscribe(&state, &id, user_id) {
        Ok(pair) => pair,
        Err(response) => return response,
    };
    let guard = state.subscribe_guard(initial.id);
    let _guard = guard.lock();
    if state.subscribe_is_deleting(initial.id) {
        return err(
            StatusCode::CONFLICT,
            "subscription.deleting",
            "订阅正在删除，无法搜索缺失资源",
        );
    }
    let (subscribe, media) = match super::subscriptions::resolve_subscribe(&state, &id, user_id) {
        Ok(pair) => pair,
        Err(response) => return response,
    };
    if subscribe.tracking_state == "paused" {
        return err(
            StatusCode::CONFLICT,
            "subscription.paused",
            "订阅已暂停，无法搜索缺失资源",
        );
    }
    if subscribe != prechecked.subscribe
        || media.tmdb_id != prechecked.media.tmdb_id
        || media.kind != prechecked.media.kind
    {
        return err(
            StatusCode::CONFLICT,
            "subscription.changed",
            "订阅状态或范围已变更，请重新搜索",
        );
    }
    match state
        .store
        .subscribe_snapshot_is_current(&prechecked.library.snapshot, &Default::default())
    {
        Ok(true) => {}
        Ok(false) => {
            return err(
                StatusCode::CONFLICT,
                "subscription.changed",
                "媒体库文件已经变更，请重新搜索",
            );
        }
        Err(error) => {
            tracing::debug!(subscribe_id=%subscribe.id, %error, "缺失资源搜索无法复核订阅文件");
            return coverage_unavailable();
        }
    }
    queue_missing_search(
        &state,
        &prechecked.subscribe,
        &prechecked.media,
        prechecked,
        reactivated_slot,
    )
}

fn queue_missing_search(
    state: &ApiState,
    subscribe: &domain::Subscribe,
    media: &domain::Media,
    observation: &MissingSearchObservation,
    reactivated_slot: &parking_lot::Mutex<Option<domain::SubscribeId>>,
) -> Response {
    let missing = match missing_units(state, subscribe, media, observation) {
        Ok(units) => units,
        Err(error) => {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store.error",
                &error.to_string(),
            );
        }
    };
    if missing.is_empty() {
        return err(
            StatusCode::CONFLICT,
            "subscription.no_missing_resources",
            "订阅当前没有可搜索的缺失资源",
        );
    }
    let mut reactivated = false;
    if subscribe.tracking_state == crate::completion::COMPLETED {
        match crate::completion::media_or_review_frozen(
            &state,
            subscribe.media_id,
            Some(&observation.library.snapshot),
        ) {
            Ok(false) => {}
            Ok(true) => {
                return err(
                    StatusCode::CONFLICT,
                    "subscription.merging",
                    "媒体正在合并，请稍后重试",
                );
            }
            Err(error) => {
                tracing::debug!(
                    subscribe_id = %subscribe.id,
                    %error,
                    "缺失资源搜索无法检查媒体合并状态"
                );
                return coverage_unavailable();
            }
        }
        let result = if subscribe.wash_cut {
            let mut active = subscribe.clone();
            active.tracking_state = "active".into();
            state.store.as_ref().update_subscribe(&active)
        } else {
            state.store.as_ref().reactivate_missing_search(
                subscribe,
                observation.policy_revision,
                &observation.library.contradicted,
            )
        };
        if let Err(error) = result {
            return match error {
                store::StoreError::WriteBusy => super::store_wait::busy_response(),
                store::StoreError::Conflict(_) | store::StoreError::Protected(_) => err(
                    StatusCode::CONFLICT,
                    "subscription.changed",
                    "订阅状态或媒体库文件已变更，请重新搜索",
                ),
                other => err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "store.error",
                    &other.to_string(),
                ),
            };
        }
        *reactivated_slot.lock() = Some(subscribe.id);
        reactivated = true;
    }
    let queue = match state.jobs.acquire() {
        Ok(queue) => queue,
        Err(error) => return crate::http::jobs::jobs_acquire_response(error),
    };
    let seed_res = if reactivated {
        crate::jobs_api::enable_and_seed_subscribe_search(&queue, subscribe, Some(&media.title))
    } else {
        crate::jobs_api::seed_subscribe_search(&queue, subscribe.id, Some(&media.title))
    };
    if let Err(error) = seed_res {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "job.seed_failed",
            &error.to_string(),
        );
    }
    drop(queue);
    let reset_count = match state
        .store
        .as_ref()
        .reset_wanted_search_cooldowns(subscribe.id, &missing)
    {
        Ok(count) => count,
        Err(error) => {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store.error",
                &error.to_string(),
            );
        }
    };
    tracing::info!(
        subscribe_id = %subscribe.id,
        missing_units = missing.len(),
        reset_count,
        "已为缺失资源排入立即搜索"
    );
    ok(json!({ "queued": true, "reset_count": reset_count })).into_response()
}

fn missing_units(
    state: &ApiState,
    subscribe: &domain::Subscribe,
    media: &domain::Media,
    observation: &MissingSearchObservation,
) -> Result<Vec<store::SubscribeUnit>, crate::store::StoreError> {
    let store = state.store.as_ref();
    let facts = &observation.library.facts;
    let pending = store.load_pending(subscribe.id)?;
    let history = store.load_wanted_history(subscribe.id)?;
    let in_transit = subscribe::facts_with_pending(
        domain::SubscribeFacts::default(),
        &crate::worker::finish_search::pending_releases(&pending),
        subscribe,
        media,
    );
    Ok(crate::air_gate::cap_units(
        crate::open_coverage::units(
            subscribe,
            media,
            facts,
            &pending,
            &history,
            observation
                .library
                .missing
                .iter()
                .copied()
                .filter(|unit| crate::subscribe_library_read::tracks_unit(subscribe, *unit))
                .filter_map(|(_, episode)| episode),
        ),
        observation.cap,
    )
    .into_iter()
    .filter(|unit @ (season, episode)| {
        let prior = history.get(unit);
        // A durable import followed by absence in the verified Library, or a
        // confirmed lost path, can be replaced without removing its grab history.
        let replace_lost = observation.library.missing.contains(unit)
            || prior.is_some_and(|row| row.imported_at.is_some());
        facts.get(*season, *episode).is_none()
            && (replace_lost || !prior.is_some_and(|row| row.grabbed_at.is_some()))
            && in_transit.get(*season, *episode).is_none()
            && !subscribe::pending_season_pack(&in_transit, *season)
    })
    .collect())
}
