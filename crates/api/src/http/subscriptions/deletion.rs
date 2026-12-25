use std::collections::HashMap;
use std::str::FromStr;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use domain::{Subscribe, SubscribeId, UserId};
use serde_json::json;

use crate::http::{err, ok};
use crate::management::ApiState;

use super::{ensure_subscribe_owner, remove_torrents_from_client, user_is_admin};

pub(crate) async fn delete_subscription(
    State(state): State<ApiState>,
    axum::Extension(user_id): axum::Extension<UserId>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let sid = match parse_id(&id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let snapshot = match start_subscription_deletion(
        &state,
        sid,
        user_id,
        flag(&query, "delete_torrents"),
        flag(&query, "delete_library_files"),
    )
    .await
    {
        Ok(snapshot) => snapshot,
        Err(response) => return response,
    };
    let SubscriptionDeleteSnapshot {
        subscribe,
        pending,
        rows,
        _reservation,
    } = snapshot;
    let (removed_torrents, binned) = match cleanup_subscription(&state, pending, rows).await {
        Ok(result) => result,
        Err(response) => return response,
    };
    if let Err(response) = finalize_subscription_deletion(&state, sid, subscribe.user_id).await {
        return response;
    }
    drop(_reservation);
    ok(json!({
        "deleted": true,
        "removed_from_client": removed_torrents.len(),
        "binned": binned,
        "file_errors": [],
    }))
    .into_response()
}

fn parse_id(raw: &str) -> Result<SubscribeId, Response> {
    SubscribeId::from_str(raw).map_err(|_| {
        err(
            StatusCode::BAD_REQUEST,
            "subscription.invalid",
            "订阅 id 无效",
        )
    })
}

fn flag(query: &HashMap<String, String>, name: &str) -> bool {
    query.get(name).is_some_and(|value| value == "true")
}

struct SubscriptionDeleteSnapshot {
    subscribe: Subscribe,
    pending: Vec<TorrentRemovalTarget>,
    rows: Vec<domain::FileCoverage>,
    _reservation: crate::management::SubscribeDeletionReservation,
}

async fn start_subscription_deletion(
    state: &ApiState,
    id: SubscribeId,
    user_id: UserId,
    delete_torrents: bool,
    delete_library_files: bool,
) -> Result<SubscriptionDeleteSnapshot, Response> {
    loop {
        // Register before checking the active marker: a round may finish while
        // the blocking decision is queued, and its wakeup must not be lost.
        let finished = state.subscribe_round_finished.notified();
        tokio::pin!(finished);
        finished.as_mut().enable();
        let worker = state.clone();
        match tokio::task::spawn_blocking(move || {
            begin_subscription_deletion(&worker, id, user_id, delete_torrents, delete_library_files)
        })
        .await
        {
            Ok(Ok(Some(snapshot))) => return Ok(snapshot),
            Ok(Ok(None)) => finished.await,
            Ok(Err(response)) => return Err(response),
            Err(error) => {
                tracing::error!(subscribe_id = %id, %error, "开始删除订阅失败");
                return Err(err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "subscription.delete_failed",
                    &error.to_string(),
                ));
            }
        }
    }
}

async fn cleanup_subscription(
    state: &ApiState,
    pending: Vec<TorrentRemovalTarget>,
    rows: Vec<domain::FileCoverage>,
) -> Result<(Vec<domain::Torrent>, usize), Response> {
    let report = remove_torrents_from_client(state, pending).await;
    if let Some(response) = report.admission_rejected {
        return Err(response);
    }
    if !report.errors.is_empty() {
        return Err(err(
            StatusCode::BAD_GATEWAY,
            "subscription.downloader_cleanup_failed",
            &report.errors.join("；"),
        ));
    }
    let removed = report.removed;
    let (binned, errors) = crate::http::file_delete::remove_rows(state, rows).await;
    if !errors.is_empty() {
        return Err(err(
            StatusCode::CONFLICT,
            "subscription.file_cleanup_failed",
            &errors.join("；"),
        ));
    }
    Ok((removed, binned))
}

pub(crate) struct TorrentRemovalTarget {
    pub(crate) subscribe_id: SubscribeId,
    pub(crate) row: store::ObservedPending,
    pub(super) operation: Option<store::DownloadOperationRecord>,
}

impl TorrentRemovalTarget {
    pub(super) fn torrent(&self) -> &domain::Torrent {
        &self.row.pending.torrent
    }

    pub(super) fn downloader_id(&self) -> Option<domain::DownloaderId> {
        self.row.pending.downloader_id
    }
}

/// The caller holds the Subscribe read snapshot: never look up the effect
/// by hash after this point to obtain a different operation's authority.
pub(crate) fn capture_removal_targets(
    store: &crate::Store,
    id: SubscribeId,
) -> Result<Vec<TorrentRemovalTarget>, crate::store::StoreError> {
    store
        .observe_pending_for_removal(id)?
        .into_iter()
        .map(|row| {
            let operation = row
                .operation_id
                .as_deref()
                .map(|owner| store.get_download_operation(owner))
                .transpose()?
                .flatten();
            Ok(TorrentRemovalTarget {
                subscribe_id: id,
                row,
                operation,
            })
        })
        .collect()
}

pub(crate) fn persisted_pending(
    store: &crate::Store,
    id: SubscribeId,
) -> Result<Vec<(i32, crate::store::PendingDownload)>, crate::store::StoreError> {
    let mut pending = store.load_pending(id)?;
    pending.extend(store.load_pending_state(id, "imported")?);
    Ok(pending)
}

fn exclusively_owned_pending(
    store: &crate::Store,
    id: SubscribeId,
) -> Result<Vec<TorrentRemovalTarget>, Response> {
    let result = store.with_read_snapshot(
        &[store::Db::Subscribe],
        crate::http::store_wait::STORE_READ_WAIT,
        || capture_removal_targets(store, id),
    );
    let report = |error: String| {
        tracing::error!(subscribe_id = %id, %error, "读取下载任务归属失败，拒绝清理");
        err(StatusCode::INTERNAL_SERVER_ERROR, "store.error", &error)
    };
    result
        .map_err(|error| report(error.to_string()))?
        .map_err(|error| report(error.to_string()))
}

async fn finalize_subscription_deletion(
    state: &ApiState,
    id: SubscribeId,
    user_id: UserId,
) -> Result<(), Response> {
    let state_for_delete = state.clone();
    match tokio::task::spawn_blocking(move || {
        finish_subscription_deletion(&state_for_delete, id, user_id)
    })
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(response)) => return Err(response),
        Err(error) => {
            tracing::error!(subscribe_id = %id, %error, "完成删除订阅失败");
            return Err(err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "subscription.delete_failed",
                &error.to_string(),
            ));
        }
    }
    Ok(())
}

fn begin_subscription_deletion(
    state: &ApiState,
    id: SubscribeId,
    user_id: UserId,
    delete_torrents: bool,
    delete_library_files: bool,
) -> Result<Option<SubscriptionDeleteSnapshot>, Response> {
    state
        .require_writable()
        .and_then(|_| state.require_write_admitted())?;
    let guard = state.subscribe_guard(id);
    let _guard = guard.lock();
    if state.subscribe_is_deleting(id) {
        return Err(err(
            StatusCode::CONFLICT,
            "subscription.deleting",
            "订阅正在删除",
        ));
    }
    let store = state.store.as_ref();
    let Some(subscribe) = store.get_subscribe(id).ok().flatten() else {
        return Err(err(
            StatusCode::NOT_FOUND,
            "subscription.missing",
            "订阅不存在",
        ));
    };
    validate_delete_permission(
        &store,
        &subscribe,
        user_id,
        delete_torrents || delete_library_files,
    )?;
    // The admitted round records every successful add and publication before
    // clearing its marker. Wait without retaining this decision guard, then
    // capture cleanup facts and fence new rounds in the same guarded section.
    if (delete_torrents || delete_library_files) && state.active_transfers.lock().contains(&id) {
        return Ok(None);
    }
    let pending = if delete_torrents {
        exclusively_owned_pending(&store, id)?
    } else {
        Vec::new()
    };
    state.mark_subscribe_deleting(id);
    drop(_guard);
    let reservation = crate::management::SubscribeDeletionReservation::new(state.clone(), id);
    // The deletion fence keeps new rounds out while strict root/path checks
    // inspect the filesystem. An error drops the reservation and clears the fence.
    let rows = if delete_library_files {
        deletable_library_rows(&store, &subscribe)?
    } else {
        Vec::new()
    };
    Ok(Some(SubscriptionDeleteSnapshot {
        subscribe,
        pending,
        rows,
        _reservation: reservation,
    }))
}

pub(crate) fn other_media_subscribes(
    store: &crate::Store,
    subscribe: &Subscribe,
) -> Result<Vec<Subscribe>, Response> {
    Ok(store
        .list_all_subscribes()
        .map_err(|error| {
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store.error",
                &error.to_string(),
            )
        })?
        .into_iter()
        .filter(|other| other.id != subscribe.id && other.media_id == subscribe.media_id)
        .collect())
}

fn deletable_library_rows(
    store: &crate::Store,
    subscribe: &Subscribe,
) -> Result<Vec<domain::FileCoverage>, Response> {
    let media = store
        .get_media(subscribe.media_id)
        .ok()
        .flatten()
        .ok_or_else(|| {
            err(
                StatusCode::NOT_FOUND,
                "media.missing",
                "订阅对应的媒体不存在",
            )
        })?;
    let others = other_media_subscribes(store, subscribe)?;
    Ok(store
        .file_coverage_for_media(subscribe.media_id)
        .unwrap_or_default()
        .into_iter()
        .filter(|coverage| coverage_owned_by_subscribe(store, subscribe, &media, coverage, &others))
        .collect())
}

/// 只有当文件存在匹配 unit、且文件上没有任何 unit 被其他订阅认领时，
/// 才允许物理删除该文件。文件级的库归属检查对同一文件的所有 unit 是同一个布尔值，
/// 所以提到 unit 判定之外只做一次。
fn coverage_owned_by_subscribe(
    store: &crate::Store,
    subscribe: &Subscribe,
    media: &domain::Media,
    coverage: &domain::FileCoverage,
    others: &[Subscribe],
) -> bool {
    coverage_owned_by_subscribe_matching(store, subscribe, media, coverage, others, |unit| {
        unit_owned_by(&subscribe.coverage, unit)
    })
}

pub(crate) fn coverage_owned_by_subscribe_matching(
    store: &crate::Store,
    subscribe: &Subscribe,
    media: &domain::Media,
    coverage: &domain::FileCoverage,
    others: &[Subscribe],
    unit_matches: impl Fn(&domain::UnitKey) -> bool,
) -> bool {
    let claimed_by_other = coverage.units.iter().any(|unit| {
        others
            .iter()
            .any(|other| unit_owned_by(&other.coverage, unit))
    });
    if claimed_by_other {
        return false;
    }
    let owned = coverage.units.iter().any(unit_matches);
    if !owned {
        return false;
    }
    // 物理删除不能走「不在任何根下就回退默认库」的展示归属。库外路径
    // （手工 claim、根目录变更后的旧行）一律不删。
    let Some(owner) = crate::http::library::library_for_file_strict(store, &coverage.file, media)
    else {
        tracing::warn!(
            path = %coverage.file.path.display(),
            subscribe_id = %subscribe.id,
            "订阅删除跳过不属于任何媒体库根的文件"
        );
        return false;
    };
    match subscribe.library_id {
        Some(id) => owner.id == id.to_string(),
        None => owner.is_default,
    }
}

/// 旧 `coverage_owns_row` 的逐 unit 版本：整片（旧 `season.is_none() && episode.is_none()`）
/// 只归 Movie；`Tv` 的旧「季匹配、集缺失即认领」分支在新读模型里不可达（unit 的两坐标
/// 同有同无），因此 `Tv` 只匹配非整片且落在季/集区间内的 unit。
fn unit_owned_by(coverage: &domain::Coverage, unit: &domain::UnitKey) -> bool {
    match coverage {
        domain::Coverage::Movie => unit.is_whole(),
        domain::Coverage::Tv {
            season,
            episode_from,
            episode_to,
        } => {
            !unit.is_whole()
                && unit.season as u32 == *season
                && unit.episode as u32 >= *episode_from
                && episode_to
                    .map(|to| unit.episode as u32 <= to)
                    .unwrap_or(true)
        }
    }
}

fn validate_delete_permission(
    store: &crate::Store,
    subscribe: &Subscribe,
    user_id: UserId,
    requires_admin: bool,
) -> Result<(), Response> {
    ensure_subscribe_owner(store, subscribe, user_id)?;
    if requires_admin && !user_is_admin(store, user_id) {
        return Err(err(
            StatusCode::FORBIDDEN,
            "subscription.cleanup_forbidden",
            "只有管理员可以联动清理下载任务或媒体库文件",
        ));
    }
    Ok(())
}

fn finish_subscription_deletion(
    state: &ApiState,
    id: SubscribeId,
    user_id: UserId,
) -> Result<(), Response> {
    let guard = state.subscribe_guard(id);
    let _guard = guard.lock();
    let store = state.store.as_ref();
    let current = store.get_subscribe(id).ok().flatten();
    if current.as_ref().map(|row| row.user_id) != Some(user_id) {
        return Err(err(
            StatusCode::NOT_FOUND,
            "subscription.missing",
            "订阅不存在",
        ));
    }
    match crate::http::store_wait::with_foreground_store(state, |store| store.delete_subscribe(id))
    {
        Ok(Ok(true)) => Ok(()),
        Ok(Ok(false)) => Err(err(
            StatusCode::NOT_FOUND,
            "subscription.missing",
            "订阅不存在",
        )),
        Ok(Err(error)) => Err(err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "store.error",
            &error.to_string(),
        )),
        Err(response) => Err(response),
    }?;
    match store.subscribe_jobs_cleanup(id) {
        Ok(Some(generation)) => {
            if let Err(error) = crate::subscribe_job_sync::cleanup_deleted(state, id, &generation) {
                tracing::warn!(subscribe_id=%id,%error,"Subscribe deleted; Jobs cleanup durably pending");
            }
        }
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(subscribe_id=%id,%error,"Subscribe deleted; cleanup intent read deferred to recovery")
        }
    }
    Ok(())
}
