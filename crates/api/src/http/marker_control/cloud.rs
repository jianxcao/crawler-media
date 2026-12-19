//! Direct TheIntroDB cloud synchronization (`mode: "theintrodb_only"`) for TV and Movie.
use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

use crate::{
    http::{err, ok},
    library_lifecycle::LibraryWorkLease,
    management::ApiState,
};

use super::{known_file_duration_ms, marker_store_error};

pub(super) struct CloudTarget {
    pub(super) row: domain::FileCoverage,
    pub(super) unit: domain::UnitKey,
    pub(super) duration_ms: Option<i64>,
    pub(super) initial_marker: Option<store::StoredFileMarker>,
}

pub(super) fn prepare_cloud_targets(
    store: &crate::Store,
    media: &domain::Media,
    rows: &[domain::FileCoverage],
    season: Option<u32>,
) -> Result<Vec<CloudTarget>, Response> {
    let mut out = Vec::new();
    for row in rows.iter().filter(|r| r.units.len() == 1) {
        let unit = match media.kind {
            domain::MediaKind::Movie => domain::UnitKey::WHOLE,
            domain::MediaKind::Tv => {
                let target_season = season.unwrap_or(1);
                let Some(u) = row.units.iter().copied().find(|u| {
                    u.episode_coordinates()
                        .is_some_and(|(s, _)| s == target_season)
                }) else {
                    continue;
                };
                u
            }
            domain::MediaKind::Video => {
                return Err(err(
                    StatusCode::BAD_REQUEST,
                    "markers.unsupported_kind",
                    "该媒体类型不支持片头片尾检测",
                ));
            }
        };
        let initial_marker = store
            .get_file_marker(row.file.file_id, unit)
            .map_err(marker_store_error)?;
        out.push(CloudTarget {
            duration_ms: known_file_duration_ms(store, row),
            row: row.clone(),
            unit,
            initial_marker,
        });
    }
    Ok(out)
}

pub(super) async fn run_theintrodb_only(
    state: &ApiState,
    library_id: domain::LibraryId,
    media: domain::Media,
    targets: Vec<CloudTarget>,
    client: crate::theintrodb::TheIntroDbClient,
    skipped_multi_unit: usize,
) -> Response {
    let Some(tmdb_id) = media
        .tmdb_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
    else {
        return ok(json!({
            "queued": false,
            "already_running": false,
            "skipped_multi_unit": skipped_multi_unit,
            "updated_episodes": 0,
            "job": Value::Null,
        }))
        .into_response();
    };
    let reservation = match state
        .chapter_work
        .reserve(std::time::Duration::from_secs(5))
        .await
    {
        Ok(res) => res,
        Err(_) => return crate::http::store_wait::busy_response(),
    };
    let worker = state.clone();
    let result = reservation
        .run_to_completion(move || {
            sync_cloud_targets(&worker, library_id, &media, targets, &client, &tmdb_id)
        })
        .await;
    match result {
        Ok(Ok(updated_episodes)) => ok(json!({
            "queued": false,
            "already_running": false,
            "skipped_multi_unit": skipped_multi_unit,
            "updated_episodes": updated_episodes,
            "job": Value::Null,
        }))
        .into_response(),
        Ok(Err(response)) => response,
        Err(error) => crate::http::library::browse_work_error(error),
    }
}

/// Track the lookup itself as Library work. A no-match response is not a
/// publication, but must still observe cancellation before advancing the batch.
fn sync_cloud_targets(
    state: &ApiState,
    library_id: domain::LibraryId,
    media: &domain::Media,
    targets: Vec<CloudTarget>,
    client: &crate::theintrodb::TheIntroDbClient,
    tmdb_id: &str,
) -> Result<usize, Response> {
    let mut targets = targets
        .into_iter()
        .filter(|target| {
            target
                .initial_marker
                .as_ref()
                .is_none_or(|m| m.allows_cloud_refresh())
        })
        .peekable();
    if targets.peek().is_none() {
        return Ok(0);
    }
    let lease = state
        .library_work()
        .acquire_bounded(&state.store, &library_id.to_string())
        .map_err(map_bounded_lease_error)?;
    let mut updated_episodes = 0;
    let result = (|| {
        for target in targets {
            require_lookup_active(&lease)?;
            state
                .theintrodb_negative
                .invalidate(target.row.file.file_id);
            require_lookup_active(&lease)?;
            let lookup = crate::theintrodb_lookup::lookup_cloud_marker_explicit(
                crate::theintrodb_lookup::CloudLookupRequest {
                    client,
                    negative: state.theintrodb_negative.as_ref(),
                    file_id: target.row.file.file_id,
                    version: &target.row.file.version,
                    unit: target.unit,
                    duration_ms: target.duration_ms,
                    media_title: &media.title,
                    tmdb_id,
                    clock: state.playback_clock.as_ref(),
                    force_refresh: true,
                },
                media.kind,
            );
            require_lookup_active(&lease)?;
            let marker = match lookup {
                Ok(Some(marker)) => marker,
                Ok(None) => continue,
                Err(error) => {
                    tracing::warn!(
                        file_id = %target.row.file.file_id, updated_episodes, ?error,
                        "TheIntroDB 显式云端同步遇到上游故障"
                    );
                    return Err(map_cloud_lookup_error(error));
                }
            };
            match publish_direct_cloud_marker(state, media, &target, &marker, &lease) {
                Ok(CloudPublishOutcome::Updated) => updated_episodes += 1,
                Ok(CloudPublishOutcome::Skipped) => {}
                Err(response) => {
                    tracing::warn!(
                        file_id = %target.row.file.file_id, updated_episodes,
                        "TheIntroDB 直接发布片头片尾标记失败"
                    );
                    return Err(response);
                }
            }
        }
        Ok(updated_episodes)
    })();
    if updated_episodes > 0 {
        state.chapter_frames.notify_pending();
    }
    result
}

fn require_lookup_active(lease: &LibraryWorkLease) -> Result<(), Response> {
    if lease.control().is_cancelled() {
        Err(map_bounded_lease_error(
            crate::library_lifecycle::BoundedLeaseError::Unavailable,
        ))
    } else {
        Ok(())
    }
}

enum CloudPublishOutcome {
    Updated,
    Skipped,
}

fn publish_direct_cloud_marker(
    state: &ApiState,
    media: &domain::Media,
    target: &CloudTarget,
    marker: &store::StoredFileMarker,
    lease: &LibraryWorkLease,
) -> Result<CloudPublishOutcome, Response> {
    if let Err(reason) = crate::fingerprint_job::source::observe_source(&target.row) {
        return Err(err(
            StatusCode::CONFLICT,
            "chapters.source_changed",
            &reason,
        ));
    }
    let observation = store::SourceObservation {
        file_id: target.row.file.file_id,
        expected: target.row.file.version.clone(),
        presence: domain::FilePresence::Present,
    };
    let guard = store::DirectCloudMarkerGuard {
        expected_target: target.row.clone(),
        expected_kind: media.kind,
        expected_tmdb_id: media.tmdb_id.clone(),
        expected_duration_ms: target.duration_ms,
        expected_marker: target.initial_marker.clone(),
    };
    let published = lease
        .publish(|| {
            Ok(crate::http::store_wait::with_foreground_store(
                state,
                |store| {
                    let applied = store
                        .put_cloud_marker_checked(marker, &guard, &[observation])
                        .map_err(marker_store_error)?;
                    if applied {
                        Ok::<_, Response>(CloudPublishOutcome::Updated)
                    } else {
                        Ok(CloudPublishOutcome::Skipped)
                    }
                },
            ))
        })
        .map_err(|reason| err(StatusCode::CONFLICT, "library.protected", &reason))?;
    published?
}

fn map_cloud_lookup_error(error: crate::theintrodb_lookup::ExplicitCloudLookupError) -> Response {
    use crate::theintrodb_lookup::ExplicitCloudLookupError;
    let (mut response, retry_after_secs) = match error {
        ExplicitCloudLookupError::Unauthorized {
            status,
            retry_after_secs,
        } => (
            err(
                StatusCode::BAD_GATEWAY,
                "markers.theintrodb_auth_failed",
                &format!("TheIntroDB 鉴权失败（上游 HTTP {status}），请检查刮削设置中的 API Key"),
            ),
            Some(retry_after_secs),
        ),
        ExplicitCloudLookupError::RateLimited { retry_after_secs } => (
            err(
                StatusCode::TOO_MANY_REQUESTS,
                "markers.theintrodb_rate_limited",
                "TheIntroDB 触发限流或配额耗尽，请稍后重试",
            ),
            Some(retry_after_secs),
        ),
        ExplicitCloudLookupError::UpstreamUnavailable {
            message,
            retry_after_secs,
        } => (
            err(
                StatusCode::SERVICE_UNAVAILABLE,
                "markers.theintrodb_unavailable",
                &format!("TheIntroDB 上游暂不可用：{message}"),
            ),
            retry_after_secs,
        ),
    };
    if let Some(secs) = retry_after_secs
        && let Ok(val) = axum::http::HeaderValue::from_str(&secs.to_string())
    {
        response
            .headers_mut()
            .insert(axum::http::header::RETRY_AFTER, val);
    }
    response
}

fn map_bounded_lease_error(error: crate::library_lifecycle::BoundedLeaseError) -> Response {
    use crate::library_lifecycle::BoundedLeaseError;
    match error {
        BoundedLeaseError::RegistryBusy
        | BoundedLeaseError::StoreBusy
        | BoundedLeaseError::StoreClosed => crate::http::store_wait::busy_response(),
        BoundedLeaseError::Reconfiguring
        | BoundedLeaseError::Unavailable
        | BoundedLeaseError::OptionalDisabled => err(
            StatusCode::CONFLICT,
            "library.protected",
            &error.to_string(),
        ),
        BoundedLeaseError::Store(message) => {
            err(StatusCode::INTERNAL_SERVER_ERROR, "store.error", &message)
        }
    }
}
