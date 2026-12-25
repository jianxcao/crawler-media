use std::collections::HashSet;

use super::*;
use crate::http::subscriptions::deletion::{
    TorrentRemovalTarget, capture_removal_targets, coverage_owned_by_subscribe_matching,
    other_media_subscribes,
};
use crate::http::subscriptions::{ensure_subscribe_owner, resolve_subscribe_on};

pub(crate) async fn season_cleanup(
    State(state): State<ApiState>,
    axum::Extension(user_id): axum::Extension<domain::UserId>,
    Path(id): Path<String>,
    Json(body): Json<SeasonCleanupInput>,
) -> Response {
    let sid = match precheck_cleanup(&state, &id, user_id, &body).await {
        Ok(sid) => sid,
        Err(response) => return response,
    };
    if body.seasons.is_empty() {
        return ok(json!({"queued":true, "binned":0, "pending_cleared":0})).into_response();
    }
    if !body.delete_library_files && !body.delete_torrents {
        return ok(json!({
            "queued": true,
            "binned": 0,
            "file_errors": [],
            "pending_cleared": 0,
            "removed_from_client": 0,
        }))
        .into_response();
    }
    let _reservation = match acquire_cleanup_fence(&state, sid, user_id).await {
        Ok(res) => res,
        Err(response) => return response,
    };
    let snapshot = match capture_cleanup_snapshot(&state, &id, user_id, &body).await {
        Ok(snap) => snap,
        Err(response) => return response,
    };
    let plan = match filter_deletable_coverages(
        &state,
        &snapshot.subscribe,
        &snapshot.media,
        &snapshot.others,
        snapshot.coverages,
        &snapshot.saved_facts,
        snapshot.lib_snapshot,
        &body.seasons,
    )
    .await
    {
        Ok(result) => result,
        Err(response) => return response,
    };
    let cleanup = if body.delete_library_files {
        cleanup_library_files(
            &state,
            sid,
            snapshot.policy_revision,
            plan.rows,
            &snapshot.saved_facts,
            &plan.confirmed_missing_facts,
            &body.seasons,
        )
        .await
    } else {
        LibraryCleanupResult {
            removed: 0,
            removed_files: Vec::new(),
            error: None,
        }
    };
    let binned = cleanup.removed;
    let removed_files = cleanup.removed_files;
    if let Some(response) = cleanup.error {
        drop(_reservation);
        review_removed_files(state.clone(), removed_files).await;
        return response;
    }
    let (removed_len, pending_cleared) = if body.delete_torrents {
        match cleanup_torrents(&state, snapshot.pending, &body.seasons).await {
            Ok(result) => result,
            Err(response) => {
                drop(_reservation);
                review_removed_files(state.clone(), removed_files).await;
                return response;
            }
        }
    } else {
        (0, 0)
    };
    drop(_reservation);
    review_removed_files(state.clone(), removed_files).await;
    ok(json!({
        "queued": true,
        "binned": binned,
        "file_errors": [],
        "pending_cleared": pending_cleared,
        "removed_from_client": removed_len,
    }))
    .into_response()
}

struct CleanupSnapshot {
    subscribe: Subscribe,
    policy_revision: i64,
    media: domain::Media,
    others: Vec<Subscribe>,
    coverages: Vec<domain::FileCoverage>,
    saved_facts: Vec<store::ObservedSubscribeFact>,
    lib_snapshot: Option<store::SubscribeLibrarySnapshot>,
    pending: Vec<TorrentRemovalTarget>,
}

struct CleanupPlan {
    rows: Vec<domain::FileCoverage>,
    confirmed_missing_facts: Vec<store::ObservedSubscribeFact>,
}

async fn precheck_cleanup(
    state: &ApiState,
    id: &str,
    user_id: domain::UserId,
    body: &SeasonCleanupInput,
) -> Result<domain::SubscribeId, Response> {
    let raw_id = id.to_string();
    let requires_admin = body.delete_library_files || body.delete_torrents;
    let subscribe_id = crate::http::store_wait::store_read(
        state,
        &[store::Db::Library, store::Db::App, store::Db::Subscribe],
        move |store| {
            let (subscribe, _) = resolve_subscribe_on(store, &raw_id, user_id)?;
            if requires_admin && !user_is_admin(store, user_id) {
                return Err(err(
                    StatusCode::FORBIDDEN,
                    "subscription.cleanup_forbidden",
                    "只有管理员可以联动清理下载任务或媒体库文件",
                ));
            }
            Ok(subscribe.id)
        },
    )
    .await
    .map_err(|error| error.response())??;
    if state.subscribe_is_deleting(subscribe_id) {
        return Err(err(
            StatusCode::CONFLICT,
            "subscription.deleting",
            "订阅正在删除",
        ));
    }
    Ok(subscribe_id)
}

async fn acquire_cleanup_fence(
    state: &ApiState,
    id: domain::SubscribeId,
    user_id: domain::UserId,
) -> Result<crate::management::SubscribeDeletionReservation, Response> {
    loop {
        let finished = state.subscribe_round_finished.notified();
        tokio::pin!(finished);
        finished.as_mut().enable();
        let worker = state.clone();
        match state
            .http_work
            .run_to_completion(move || begin_cleanup_fence(&worker, id, user_id))
            .await
        {
            Ok(Ok(Some(reservation))) => return Ok(reservation),
            Ok(Ok(None)) => finished.await,
            Ok(Err(response)) => return Err(response),
            Err(crate::blocking_budget::BlockingError::Busy) => {
                return Err(crate::http::store_wait::busy_response());
            }
            Err(error) => {
                tracing::error!(subscribe_id = %id, %error, "开始季清理失败");
                return Err(err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "subscription.cleanup_failed",
                    &error.to_string(),
                ));
            }
        }
    }
}

fn begin_cleanup_fence(
    state: &ApiState,
    id: domain::SubscribeId,
    user_id: domain::UserId,
) -> Result<Option<crate::management::SubscribeDeletionReservation>, Response> {
    state.require_writable()?;
    state.require_write_admitted()?;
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
    let Some(subscribe) = store.get_subscribe(id).map_err(store_error)? else {
        return Err(err(
            StatusCode::NOT_FOUND,
            "subscription.missing",
            "订阅不存在",
        ));
    };
    ensure_subscribe_owner(store, &subscribe, user_id)?;
    if !user_is_admin(store, user_id) {
        return Err(err(
            StatusCode::FORBIDDEN,
            "subscription.cleanup_forbidden",
            "只有管理员可以联动清理下载任务或媒体库文件",
        ));
    }
    if state.active_transfers.lock().contains(&id) {
        return Ok(None);
    }
    state.mark_subscribe_deleting(id);
    drop(_guard);
    Ok(Some(crate::management::SubscribeDeletionReservation::new(
        state.clone(),
        id,
    )))
}

async fn capture_cleanup_snapshot(
    state: &ApiState,
    id: &str,
    user_id: domain::UserId,
    body: &SeasonCleanupInput,
) -> Result<CleanupSnapshot, Response> {
    let raw_id = id.to_string();
    let delete_files = body.delete_library_files;
    let delete_torrents = body.delete_torrents;
    crate::http::store_wait::store_read(
        state,
        &[store::Db::Library, store::Db::App, store::Db::Subscribe],
        move |store| {
            let (subscribe, media) = resolve_subscribe_on(store, &raw_id, user_id)?;
            let policy_revision = store
                .subscribe_policy_revision(subscribe.id)
                .map_err(store_error)?
                .ok_or_else(|| err(StatusCode::NOT_FOUND, "subscription.missing", "订阅不存在"))?;
            let others = if delete_files {
                other_media_subscribes(store, &subscribe)?
            } else {
                Vec::new()
            };
            let coverages = if delete_files {
                store
                    .file_coverage_for_media(subscribe.media_id)
                    .map_err(store_error)?
            } else {
                Vec::new()
            };
            let saved_facts = if delete_files {
                store
                    .load_subscribe_fact_rows(subscribe.id)
                    .map_err(store_error)?
            } else {
                Vec::new()
            };
            let lib_snapshot = if delete_files && !saved_facts.is_empty() {
                store
                    .subscribe_library_snapshot(&subscribe, media.kind)
                    .ok()
            } else {
                None
            };
            let pending = if delete_torrents {
                capture_removal_targets(store, subscribe.id).map_err(store_error)?
            } else {
                Vec::new()
            };
            Ok(CleanupSnapshot {
                subscribe,
                policy_revision,
                media,
                others,
                coverages,
                saved_facts,
                lib_snapshot,
                pending,
            })
        },
    )
    .await
    .map_err(|error| error.response())?
}

#[allow(clippy::too_many_arguments)]
async fn filter_deletable_coverages(
    state: &ApiState,
    subscribe: &Subscribe,
    media: &domain::Media,
    others: &[Subscribe],
    coverages: Vec<domain::FileCoverage>,
    saved_facts: &[store::ObservedSubscribeFact],
    lib_snapshot: Option<store::SubscribeLibrarySnapshot>,
    seasons: &[u32],
) -> Result<CleanupPlan, Response> {
    if coverages.is_empty() && saved_facts.is_empty() {
        return Ok(CleanupPlan {
            rows: Vec::new(),
            confirmed_missing_facts: Vec::new(),
        });
    }
    let state_clone = state.clone();
    let subscribe = subscribe.clone();
    let media = media.clone();
    let others = others.to_vec();
    let saved_facts = saved_facts.to_vec();
    let seasons: HashSet<u32> = seasons.iter().copied().collect();
    state
        .http_work
        .run_to_completion(move || {
            let store = state_clone.store.as_ref();
            let registered_paths: HashSet<String> = coverages
                .iter()
                .map(|c| c.file.path.to_string_lossy().into_owned())
                .collect();
            let mut rows = Vec::new();
            for coverage in coverages {
                let matches_selected = coverage
                    .units
                    .iter()
                    .any(|unit| !unit.is_whole() && seasons.contains(&(unit.season as u32)));
                if !matches_selected {
                    continue;
                }
                if coverage_owned_by_subscribe_matching(
                    store,
                    &subscribe,
                    &media,
                    &coverage,
                    &others,
                    |unit| !unit.is_whole() && seasons.contains(&(unit.season as u32)),
                ) {
                    rows.push(coverage);
                }
            }
            let confirmed_missing_facts = classify_saved_facts(
                &state_clone,
                &saved_facts,
                &registered_paths,
                lib_snapshot.as_ref(),
                &seasons,
            );
            CleanupPlan {
                rows,
                confirmed_missing_facts,
            }
        })
        .await
        .map_err(|error| {
            tracing::error!(%error, "季清理文件归属判定工作失败");
            crate::http::store_wait::busy_response()
        })
}

fn classify_saved_facts(
    state: &ApiState,
    saved_facts: &[store::ObservedSubscribeFact],
    registered_paths: &HashSet<String>,
    lib_snapshot: Option<&store::SubscribeLibrarySnapshot>,
    seasons: &HashSet<u32>,
) -> Vec<store::ObservedSubscribeFact> {
    let selected: Vec<&store::ObservedSubscribeFact> = saved_facts
        .iter()
        .filter(|fact| seasons.contains(&fact.season) && !registered_paths.contains(&fact.path))
        .collect();
    if selected.is_empty() {
        return Vec::new();
    }
    let Some(snapshot) = lib_snapshot else {
        return Vec::new();
    };
    let presence = |path: &std::path::Path| match state.file_stats.metadata(path) {
        Ok(meta) if meta.is_file() => store::SubscribePathPresence::Present,
        Ok(_) => store::SubscribePathPresence::Missing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            store::SubscribePathPresence::Missing
        }
        Err(_) => store::SubscribePathPresence::Unknown,
    };
    let evaluated = match store::resolve_subscribe_facts(snapshot)
        .and_then(|resolved| resolved.evaluate_presence(&presence))
    {
        Ok(evaluated) => evaluated,
        Err(error) => {
            tracing::warn!(%error, "季清理无法解析独立保存事实，保守保留受影响季");
            return Vec::new();
        }
    };
    let mut confirmed_missing = Vec::new();
    for fact in selected {
        let unit = (Some(fact.season), Some(fact.episode));
        let key = (unit, fact.path.clone());
        match evaluated.saved_presence.get(&key).copied() {
            Some(store::SubscribePathPresence::Present)
            | Some(store::SubscribePathPresence::Unknown) => {}
            Some(store::SubscribePathPresence::Missing) => {
                confirmed_missing.push(fact.clone());
            }
            None if evaluated.publishing.contains(&unit) => {}
            None => {
                confirmed_missing.push(fact.clone());
            }
        }
    }
    confirmed_missing
}

struct LibraryCleanupResult {
    removed: usize,
    removed_files: Vec<domain::LedgerId>,
    error: Option<Response>,
}

async fn review_removed_files(state: ApiState, removed_files: Vec<domain::LedgerId>) {
    if !removed_files.is_empty() {
        let _ = tokio::task::spawn_blocking(move || {
            crate::subscribe_coverage_review::for_files(&state, &removed_files);
        })
        .await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn cleanup_library_files(
    state: &ApiState,
    subscribe_id: domain::SubscribeId,
    expected_policy_revision: i64,
    rows: Vec<domain::FileCoverage>,
    saved_facts: &[store::ObservedSubscribeFact],
    confirmed_missing_facts: &[store::ObservedSubscribeFact],
    seasons: &[u32],
) -> LibraryCleanupResult {
    let report =
        match crate::http::file_delete::delete_coverages(state, rows, "season_cleanup").await {
            Ok(report) => report,
            Err(response) => {
                return LibraryCleanupResult {
                    removed: 0,
                    removed_files: Vec::new(),
                    error: Some(response),
                };
            }
        };
    let removed = report.removed;
    let removed_files = report.removed_files;
    let selected_seasons: HashSet<u32> = seasons.iter().copied().collect();
    let succeeded_paths: HashSet<&str> = report.paths.iter().map(String::as_str).collect();
    let mut facts_to_delete: Vec<store::ObservedSubscribeFact> = saved_facts
        .iter()
        .filter(|fact| {
            selected_seasons.contains(&fact.season) && succeeded_paths.contains(fact.path.as_str())
        })
        .cloned()
        .collect();
    if report.errors.is_empty() {
        for fact in confirmed_missing_facts {
            if !facts_to_delete.contains(fact) {
                facts_to_delete.push(fact.clone());
            }
        }
    }
    if !facts_to_delete.is_empty() {
        let now_ms = crate::job_loop::unix_now().saturating_mul(1_000);
        match crate::http::store_wait::store_write(state, move |store| {
            store
                .delete_observed_subscribe_facts(
                    subscribe_id,
                    expected_policy_revision,
                    &facts_to_delete,
                    now_ms,
                )
                .map_err(store_error)?;
            Ok::<_, Response>(())
        })
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(response)) | Err(response) => {
                return LibraryCleanupResult {
                    removed,
                    removed_files,
                    error: Some(response),
                };
            }
        }
    }
    let error = (!report.errors.is_empty()).then(|| {
        err(
            StatusCode::CONFLICT,
            "subscription.file_cleanup_failed",
            &report.errors.join("；"),
        )
    });
    LibraryCleanupResult {
        removed,
        removed_files,
        error,
    }
}

async fn cleanup_torrents(
    state: &ApiState,
    pending: Vec<TorrentRemovalTarget>,
    seasons: &[u32],
) -> Result<(usize, usize), Response> {
    let selected: Vec<_> = pending
        .into_iter()
        .filter(|target| {
            let pending = &target.row.pending;
            let season = pending
                .release_override
                .as_ref()
                .and_then(|release| release.season)
                .or_else(|| release::parse(&pending.torrent.title).season);
            season.is_some_and(|season| seasons.contains(&season))
        })
        .collect();
    let report = remove_torrents_from_client(state, selected).await;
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
    Ok((report.removed.len(), report.pending_cleared))
}

fn store_error(error: crate::store::StoreError) -> Response {
    tracing::error!(%error, "Subscribe cleanup preparation failed");
    err(
        StatusCode::INTERNAL_SERVER_ERROR,
        "store.error",
        &error.to_string(),
    )
}
