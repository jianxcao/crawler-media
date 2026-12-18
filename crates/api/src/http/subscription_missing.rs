//! Manual search for still-missing Subscribe coverage.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::http::{err, ok};
use crate::management::ApiState;

type Unit = (Option<u32>, Option<u32>);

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
    let (prechecked, cap) = match state
        .http_work
        .run_to_completion(move || {
            let (subscribe, media) =
                super::subscriptions::resolve_subscribe(&pre_state, &pre_id, user_id)?;
            if pre_state.subscribe_is_deleting(subscribe.id) {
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
            if subscribe.tracking_state == crate::completion::COMPLETED {
                match crate::completion::library_complete_state(&pre_state, &subscribe, false) {
                    crate::completion::CompletionCheck::Complete => {
                        return Err(err(
                            StatusCode::CONFLICT,
                            "subscription.completed",
                            "订阅已完成，无需继续搜索",
                        ));
                    }
                    crate::completion::CompletionCheck::Indeterminate => {
                        return Err(err(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "subscription.completion_check_unavailable",
                            "暂时无法校验订阅完结状态，请稍后重试",
                        ));
                    }
                    crate::completion::CompletionCheck::Incomplete => {}
                }
            }
            let cap = crate::air_gate::aired_cap(&pre_state, &subscribe, &media);
            Ok((subscribe, cap))
        })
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
        missing_search_blocking(
            worker_state,
            user_id,
            id,
            &prechecked,
            cap,
            &reactivated_slot,
        )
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
    prechecked: &domain::Subscribe,
    cap: Option<u32>,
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
    if subscribe.tracking_state == crate::completion::COMPLETED && subscribe != *prechecked {
        return err(
            StatusCode::CONFLICT,
            "subscription.changed",
            "订阅状态已变更，请重新搜索",
        );
    }
    if subscribe.media_id != prechecked.media_id
        || subscribe.coverage != prechecked.coverage
        || (!subscribe.follow_future && prechecked.follow_future)
    {
        return err(
            StatusCode::CONFLICT,
            "subscription.changed",
            "订阅范围已变更，请重新搜索",
        );
    }
    let effective_cap = if subscribe.follow_future { None } else { cap };
    queue_missing_search(&state, &subscribe, &media, effective_cap, reactivated_slot)
}

fn queue_missing_search(
    state: &ApiState,
    subscribe: &domain::Subscribe,
    media: &domain::Media,
    cap: Option<u32>,
    reactivated_slot: &parking_lot::Mutex<Option<domain::SubscribeId>>,
) -> Response {
    let missing = match missing_units(state, subscribe, media, cap) {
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
        let mut active = subscribe.clone();
        active.tracking_state = "active".into();
        if let Err(error) = state.store.as_ref().update_subscribe(&active) {
            if matches!(error, store::StoreError::WriteBusy) {
                return super::store_wait::busy_response();
            }
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store.error",
                &error.to_string(),
            );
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
    cap: Option<u32>,
) -> Result<Vec<Unit>, crate::store::StoreError> {
    let store = state.store.as_ref();
    let facts = store.load_subscribe_facts(subscribe.id)?;
    let pending = store.load_pending(subscribe.id)?;
    let history = store.load_wanted_history(subscribe.id)?;
    Ok(crate::air_gate::cap_units(
        crate::open_coverage::units(
            subscribe,
            media,
            &facts,
            &pending,
            &history,
            std::iter::empty(),
        ),
        cap,
    )
    .into_iter()
    .filter(|(season, episode)| {
        facts.get(*season, *episode).is_none()
            && !history
                .get(&(*season, *episode))
                .is_some_and(|row| row.grabbed_at.is_some())
            && !pending.iter().any(|(_, item)| {
                super::subscription_depth::release_covers_unit(
                    &item.torrent.title,
                    *season,
                    *episode,
                )
            })
    })
    .collect())
}
