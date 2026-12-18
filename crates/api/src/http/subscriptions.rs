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
    let blocking = state.clone();
    guarded_blocking(&blocking, move || {
        subscription_search_blocking(&state, user_id, &id)
    })
    .await
}

fn subscription_search_blocking(state: &ApiState, user_id: UserId, id: &str) -> Response {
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
    let (subscribe, media) = match resolve_subscribe(&state, &id, user_id) {
        Ok(pair) => pair,
        Err(response) => return response,
    };
    if subscribe.tracking_state == "paused" {
        return err(
            StatusCode::CONFLICT,
            "subscription.paused",
            "订阅已暂停，无法搜索",
        );
    }
    if subscribe.tracking_state == crate::completion::COMPLETED {
        // Release the per-subscribe guard around live catalog evaluation, then reload
        // and verify under the lock before mutating or queueing a search job.
        drop(_guard);
        let still_complete = crate::completion::library_complete(&state, &subscribe);
        let _guard = guard.lock();
        if state.subscribe_is_deleting(subscribe.id) {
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
            if current != subscribe {
                return err(
                    StatusCode::CONFLICT,
                    "subscription.changed",
                    "订阅配置已变更，请重新搜索",
                );
            }
            if still_complete {
                return err(
                    StatusCode::CONFLICT,
                    "subscription.completed",
                    "订阅已完成，无需继续搜索",
                );
            }
            current.tracking_state = "active".into();
            if let Err(error) = state.store.as_ref().update_subscribe(&current) {
                if matches!(error, store::StoreError::WriteBusy) {
                    return crate::http::store_wait::busy_response();
                }
                return err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "store.error",
                    &error.to_string(),
                );
            }
            let _ = state
                .store
                .as_ref()
                .delete_setting(&format!("subscribe.completed:{}", current.id));
            crate::subscribe_job_sync::sync_held_best_effort(&state, current.id);
            reactivated = true;
        }
        let queue = match state.jobs.acquire() {
            Ok(queue) => queue,
            Err(error) => return crate::http::jobs::jobs_acquire_response(error),
        };
        if reactivated
            && let Err(error) =
                crate::http::subscribe_schedule::sync_search_job(&queue, current.id, false)
        {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "job.seed_failed",
                &error.to_string(),
            );
        }
        return match crate::jobs_api::seed_subscribe_search(&queue, current.id, Some(&media.title))
        {
            Ok(_) => ok(json!({ "queued": true })).into_response(),
            Err(error) => err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "job.seed_failed",
                &error.to_string(),
            ),
        };
    }
    let queue = match state.jobs.acquire() {
        Ok(queue) => queue,
        Err(error) => return crate::http::jobs::jobs_acquire_response(error),
    };
    match crate::jobs_api::seed_subscribe_search(&queue, subscribe.id, Some(&media.title)) {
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
