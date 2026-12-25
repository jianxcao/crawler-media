//! Subscriptions (CONTEXT.md **Subscribe**): bind a Media to a coverage
//! range plus search/download policy. Depth endpoints map onto subscribe
//! crate facts (wash-cut states, missing episodes).

use std::str::FromStr;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use domain::{Media, Subscribe, SubscribeId, UserId};
use serde_json::{Value, json};

use crate::http::{err, ok};
use crate::management::ApiState;

mod create;
mod library_target;
mod types;
pub(crate) use create::create_subscription;
pub(crate) mod deletion;
pub(crate) use deletion::delete_subscription;
mod patch;
pub(crate) use patch::patch_subscription;
mod patch_fields;
mod readiness;
pub(crate) use readiness::automation_readiness;
mod removal;
mod settings;
pub(crate) use settings::{
    cleanup_completed_subscriptions, get_subscription_settings, put_subscription_settings,
};
mod task_removal;
pub(crate) use task_removal::{
    TaskDeletionSnapshot, capture_absent_boost_intents, capture_task_deletion_snapshot,
    finalize_deleted_task_from_snapshot, remove_torrents_from_client,
};

pub(crate) mod poster_view;
mod progress;
pub(crate) mod snapshot;
pub(crate) mod timestamps;
mod views;
pub(crate) use views::{coverage_json, list_subscriptions};

/// 用户隔离：成员只能看到/操作自己的订阅；admin 可见全部。
/// 非归属请求返回 404（不泄露其他用户的订阅是否存在）。
pub(crate) fn ensure_subscribe_owner(
    store: &crate::Store,
    subscribe: &Subscribe,
    user_id: UserId,
) -> Result<(), Response> {
    if subscribe.user_id == user_id {
        return Ok(());
    }
    let admin = store
        .user_role(user_id)
        .map(|role| role == "admin")
        .unwrap_or(false);
    if admin {
        return Ok(());
    }
    Err(err(
        StatusCode::NOT_FOUND,
        "subscription.missing",
        "订阅不存在",
    ))
}

pub(crate) fn user_is_admin(store: &crate::Store, user_id: UserId) -> bool {
    store
        .user_role(user_id)
        .map(|role| role == "admin")
        .unwrap_or(false)
}

pub(crate) fn resolve_subscribe(
    state: &ApiState,
    raw: &str,
    user_id: UserId,
) -> Result<(Subscribe, Media), Response> {
    let _id = match SubscribeId::from_str(raw) {
        Ok(id) => id,
        Err(_) => {
            return Err(err(
                StatusCode::BAD_REQUEST,
                "subscription.invalid",
                "订阅 id 无效",
            ));
        }
    };
    let store = state.store.clone();
    resolve_subscribe_on(&store, raw, user_id)
}

pub(crate) fn resolve_subscribe_on(
    store: &crate::Store,
    raw: &str,
    user_id: UserId,
) -> Result<(Subscribe, Media), Response> {
    let id = SubscribeId::from_str(raw).map_err(|_| {
        err(
            StatusCode::BAD_REQUEST,
            "subscription.invalid",
            "订阅 id 无效",
        )
    })?;
    let Some(subscribe) = store.get_subscribe(id).ok().flatten() else {
        return Err(err(
            StatusCode::NOT_FOUND,
            "subscription.missing",
            "订阅不存在",
        ));
    };
    ensure_subscribe_owner(&store, &subscribe, user_id)?;
    let Some(media) = store.get_media(subscribe.media_id).ok().flatten() else {
        return Err(err(
            StatusCode::NOT_FOUND,
            "subscription.missing",
            "订阅关联的影视不存在",
        ));
    };
    Ok((subscribe, media))
}

pub(crate) async fn get_subscription(
    State(state): State<ApiState>,
    axum::Extension(user_id): axum::Extension<UserId>,
    Path(id): Path<String>,
) -> Response {
    let capture_id = id.clone();
    let captured = super::store_wait::store_read(&state, &[store::Db::Library, store::Db::App, store::Db::Subscribe, store::Db::Cache], move |store| {
        let (subscribe, media) = resolve_subscribe_on(store, &capture_id, user_id)?;
        let facts = store.load_subscribe_facts(subscribe.id).unwrap_or_default();
        let wanted = crate::http::subscription_depth::wanted::capture(store, &media, &subscribe)
            .map_err(|error| { tracing::error!(%error, subscribe_id=%subscribe.id, "Subscribe detail capture failed");
                err(StatusCode::INTERNAL_SERVER_ERROR, "store.error", &error.to_string()) })?;
        Ok((
            snapshot::load_single_subscription_view(store, &subscribe, &media, &facts).map_err(|error| { tracing::error!(%error, "Subscribe timestamp read failed"); err(StatusCode::INTERNAL_SERVER_ERROR, "store.error", &error.to_string()) })?,
            wanted,
        ))
    })
    .await;
    let (snapshot, wanted) = match captured {
        Ok(Ok(captured)) => captured,
        Ok(Err(response)) => return response,
        Err(error) => return error.response(),
    };
    let media_id = snapshot.media.id;
    let files = state.file_stats.clone();
    let catalog = state.catalog.clone();
    let body = match state
        .http_work
        .run(super::library::BROWSE_DEADLINE, move || {
            let air_dates = match (
                snapshot.media.kind,
                snapshot.media.tmdb_id.as_deref(),
                &snapshot.subscribe.coverage,
            ) {
                (domain::MediaKind::Tv, Some(tmdb), domain::Coverage::Tv { season, .. }) => catalog
                    .cached_season_episodes(tmdb, *season)
                    .map(|episodes| {
                        let episodes = episodes.unwrap_or_default();
                        episodes
                            .into_iter()
                            .map(|ep| (ep.episode_number, ep.air_date))
                            .collect()
                    })
                    .unwrap_or_default(),
                _ => std::collections::HashMap::new(),
            };
            let mut body = views::render_subscription_snapshot(&snapshot, files.as_ref());
            let wanted = crate::http::subscription_depth::wanted::render(
                wanted,
                &snapshot.media,
                &snapshot.subscribe,
                &snapshot.facts,
                air_dates,
            );
            if let Some(object) = body.as_object_mut() {
                object.insert("wanted".into(), Value::Array(wanted));
            }
            body
        })
        .await
    {
        Ok(body) => body,
        Err(error) => return super::library::browse_work_error(error),
    };
    match super::store_wait::store_read(
        &state,
        &[store::Db::Library, store::Db::App, store::Db::Subscribe],
        move |store| {
            let (current, _) = resolve_subscribe_on(store, &id, user_id)?;
            if current.media_id != media_id {
                return Err(err(
                    StatusCode::CONFLICT,
                    "subscription.changed",
                    "订阅身份在读取期间变化，请刷新重试",
                ));
            }
            Ok(())
        },
    )
    .await
    {
        Ok(Ok(())) => ok(body).into_response(),
        Ok(Err(response)) => response,
        Err(error) => error.response(),
    }
}

/// Run a handler body that takes the Subscribe guard (a parking_lot lock that a
/// Transfer may hold across downloader IO) on the bounded blocking budget, never on
/// an async core thread (C02).
pub(crate) async fn guarded_blocking(
    state: &ApiState,
    work: impl FnOnce() -> Response + Send + 'static,
) -> Response {
    let worker = state.clone();
    match state
        .http_work
        .run_to_completion(move || {
            if let Err(response) = worker
                .require_writable()
                .and_then(|_| worker.require_write_admitted())
            {
                return response;
            }
            super::store_wait::with_write_admission(&worker, work)
                .unwrap_or_else(|response| response)
        })
        .await
    {
        Ok(response) => response,
        Err(crate::blocking_budget::BlockingError::Busy) => super::store_wait::busy_response(),
        Err(error) => {
            tracing::error!(%error, "订阅操作的阻塞工作失败");
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "runtime.worker_failed",
                &error.to_string(),
            )
        }
    }
}

pub(crate) async fn run_subscription_search(
    State(state): State<ApiState>,
    axum::Extension(user_id): axum::Extension<UserId>,
    Path(id): Path<String>,
) -> Response {
    // Perform any live catalog completion check OUTSIDE `with_write_admission` so
    // external TMDB latency never exhausts the 1s write-admission deadline or turns
    // a committed reactivation into a false 503.
    let precheck_state = state.clone();
    let precheck_id = id.clone();
    let prechecked_completed = match state
        .http_work
        .run_to_completion(move || {
            let (subscribe, _) = resolve_subscribe(&precheck_state, &precheck_id, user_id)?;
            if subscribe.tracking_state == "paused" {
                return Err(err(
                    StatusCode::CONFLICT,
                    "subscription.paused",
                    "订阅已暂停，无法搜索",
                ));
            }
            if subscribe.tracking_state == crate::completion::COMPLETED {
                return match crate::completion::ManualSearchPrecheck::observe(
                    &precheck_state,
                    subscribe,
                ) {
                    Ok(precheck) => Ok(Some(precheck)),
                    Err(crate::completion::ManualSearchPrecheckError::AlreadyComplete) => Err(err(
                        StatusCode::CONFLICT,
                        "subscription.completed",
                        "订阅已完成，无需继续搜索",
                    )),
                    Err(crate::completion::ManualSearchPrecheckError::Unavailable) => {
                        Err(completion_precheck_unavailable())
                    }
                };
            }
            Ok(None)
        })
        .await
    {
        Ok(Ok(prechecked)) => prechecked,
        Ok(Err(response)) => return response,
        Err(crate::blocking_budget::BlockingError::Busy) => {
            return super::store_wait::busy_response();
        }
        Err(error) => {
            tracing::error!(%error, "订阅搜索前校验工作失败");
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
    let search_state = state.clone();
    let response = guarded_blocking(&blocking, move || {
        subscription_search_blocking(
            &search_state,
            user_id,
            &id,
            prechecked_completed.as_ref(),
            &reactivated_slot,
        )
    })
    .await;
    let reactivated = *reactivated_id.lock();
    if let Some(sub_id) = reactivated {
        finish_reactivated_subscribe(&state, sub_id).await;
    }
    response
}

/// Clear the completion notification sentinel and sync the re-enabled
/// `SubscribeSearch` JobDef OUTSIDE `with_write_admission` so best-effort
/// cleanup contention can never poison a committed HTTP response with a false 503.
pub(crate) async fn finish_reactivated_subscribe(state: &ApiState, sub_id: domain::SubscribeId) {
    let sync_state = state.clone();
    let _ = state
        .http_work
        .run_to_completion(move || {
            let _ = sync_state
                .store
                .as_ref()
                .delete_setting(&format!("subscribe.completed:{sub_id}"));
            crate::subscribe_job_sync::sync_now_best_effort(&sync_state, sub_id);
        })
        .await;
}

fn completion_precheck_unavailable() -> Response {
    err(
        StatusCode::SERVICE_UNAVAILABLE,
        "subscription.completion_check_unavailable",
        "暂时无法校验订阅完结状态，请稍后重试",
    )
}

fn subscription_search_blocking(
    state: &ApiState,
    user_id: UserId,
    id: &str,
    prechecked_completed: Option<&crate::completion::ManualSearchPrecheck>,
    reactivated_slot: &parking_lot::Mutex<Option<domain::SubscribeId>>,
) -> Response {
    let state = state.clone();
    let id = id.to_string();
    let (initial, _) = match resolve_subscribe(&state, &id, user_id) {
        Ok(pair) => pair,
        Err(response) => return response,
    };
    let guard = state.subscribe_guard(initial.id);
    let _guard = guard.lock();
    if state.subscribe_is_deleting(initial.id) {
        return err(
            StatusCode::CONFLICT,
            "subscription.deleting",
            "订阅正在删除，无法搜索",
        );
    }
    let (mut current, media) = match resolve_subscribe(&state, &id, user_id) {
        Ok(pair) => pair,
        Err(response) => return response,
    };
    if current.tracking_state == "paused" {
        return err(
            StatusCode::CONFLICT,
            "subscription.paused",
            "订阅已暂停，无法搜索",
        );
    }
    let mut reactivated = false;
    if current.tracking_state == crate::completion::COMPLETED {
        let Some(proof) = prechecked_completed else {
            return err(
                StatusCode::CONFLICT,
                "subscription.changed",
                "订阅或完成证据已变更，请重新搜索",
            );
        };
        match proof.is_current(&state, &current) {
            Ok(true) => {}
            Ok(false) => {
                return err(
                    StatusCode::CONFLICT,
                    "subscription.changed",
                    "订阅或完成证据已变更，请重新搜索",
                );
            }
            Err(error) => {
                tracing::warn!(subscribe_id=%current.id, %error, "复核手动搜索的完成证据失败");
                return completion_precheck_unavailable();
            }
        }
        let result = if current.wash_cut {
            let mut active = current.clone();
            active.tracking_state = "active".into();
            state.store.as_ref().update_subscribe(&active)
        } else {
            state.store.as_ref().reactivate_missing_search(
                &current,
                proof.policy_revision(),
                proof.contradicted(),
            )
        };
        if let Err(error) = result {
            return match error {
                store::StoreError::WriteBusy => crate::http::store_wait::busy_response(),
                store::StoreError::Conflict(_) | store::StoreError::Protected(_) => err(
                    StatusCode::CONFLICT,
                    "subscription.changed",
                    "订阅或完成证据已变更，请重新搜索",
                ),
                other => err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "store.error",
                    &other.to_string(),
                ),
            };
        }
        current.tracking_state = "active".into();
        *reactivated_slot.lock() = Some(current.id);
        reactivated = true;
    }
    let queue = match state.jobs.acquire() {
        Ok(queue) => queue,
        Err(error) => return crate::http::jobs::jobs_acquire_response(error),
    };
    let queued = if reactivated {
        crate::jobs_api::enable_and_seed_subscribe_search(&queue, &current, Some(&media.title))
    } else {
        crate::jobs_api::seed_subscribe_search(&queue, current.id, Some(&media.title))
    };
    match queued {
        Ok(_) => ok(json!({ "queued": true })).into_response(),
        Err(error) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "job.seed_failed",
            &error.to_string(),
        ),
    }
}

mod forecast;
pub(crate) use forecast::{parse_upload_time, release_forecast};
