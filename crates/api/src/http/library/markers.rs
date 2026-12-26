//! Library-wide intro/outro marker detection refresh (independent of media-info probing).
use std::collections::BTreeMap;

use axum::Json;
use axum::extract::{Path, State, rejection::JsonRejection};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use domain::{FilePresence, FilePublication, LibraryId, MediaKind};
use serde::{Deserialize, Serialize};

use crate::http::{err, ok, store_wait};
use crate::management::ApiState;
use crate::probe_manager::MarkerDetectEnqueue;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum RefreshMode {
    Missing,
    Force,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MarkersRefreshRequest {
    mode: RefreshMode,
}

#[derive(Serialize)]
struct Receipt {
    mode: RefreshMode,
    seasons_total: usize,
    seasons_queued: usize,
    seasons_skipped: usize,
    files_queued: usize,
    remote_reads_paused: bool,
}

pub(crate) async fn refresh_library_markers(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    request: Result<Json<MarkersRefreshRequest>, JsonRejection>,
) -> Response {
    let Json(request) = match request {
        Ok(request) => request,
        Err(error) => return err(error.status(), "library.invalid", &error.body_text()),
    };
    let worker = state.clone();
    match state
        .fs_work
        .run_to_completion(move || refresh(&worker, &id, request.mode))
        .await
    {
        Ok(Ok(receipt)) => ok(serde_json::json!(receipt)).into_response(),
        Ok(Err(response)) => response,
        Err(error) => super::browse_work_error(error),
    }
}

fn refresh(state: &ApiState, id: &str, mode: RefreshMode) -> Result<Receipt, Response> {
    state.require_writable()?;
    state.require_write_admitted()?;
    let library = store_wait::with_store_read(state, &[store::Db::Library], |store| {
        let Some(library) = store.get_library(id).map_err(store_error)? else {
            return Err(super::missing_library());
        };
        if !store.library_accepts_work(id).map_err(store_error)? {
            return Err(err(
                StatusCode::CONFLICT,
                "library.deleting",
                "Library 正在删除",
            ));
        }
        Ok(library)
    })??;
    if library.kind != MediaKind::Tv {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "library.markers_tv_only",
            "仅电视剧媒体库支持片头片尾探测",
        ));
    }
    let library_id = id
        .parse::<LibraryId>()
        .map_err(|_| super::missing_library())?;

    let seasons = collect_library_seasons(state, library_id)?;
    let mut receipt = Receipt {
        mode,
        seasons_total: seasons.len(),
        seasons_queued: 0,
        seasons_skipped: 0,
        files_queued: 0,
        remote_reads_paused: state.probe.remote_reads_are_paused(),
    };
    let capture_policy = match mode {
        RefreshMode::Missing => crate::fingerprint_job::CapturePolicy::ReuseValid,
        RefreshMode::Force => crate::fingerprint_job::CapturePolicy::Recapture,
    };

    for ((_media_id, _season), rows) in seasons {
        if mode == RefreshMode::Missing && season_already_has_markers(state, &rows)? {
            receipt.seasons_skipped += 1;
            continue;
        }
        let row_count = rows.len();
        let units: Vec<crate::probe_manager::ProbeUnit> = rows
            .into_iter()
            .map(|row| crate::probe_manager::ProbeUnit {
                row,
                kind: MediaKind::Tv,
                force_fingerprint: true,
                reuse_fingerprint_cache: mode == RefreshMode::Missing,
                overwrite_markers: true,
                reuse_media_info_cache: true,
                marker_refresh_id: None,
                job_id: None,
            })
            .collect();
        let outcome = store_wait::with_foreground_store(state, |_| {
            state
                .probe
                .enqueue_library_marker_refresh(library_id, units, capture_policy)
        })?;
        match outcome {
            MarkerDetectEnqueue::Queued { .. } => {
                receipt.seasons_queued += 1;
                receipt.files_queued += row_count;
            }
            MarkerDetectEnqueue::AlreadyRunning { .. } | MarkerDetectEnqueue::Conflict => {
                receipt.seasons_skipped += 1;
            }
            MarkerDetectEnqueue::Failed(error) => return Err(store_error(error)),
        }
    }
    tracing::info!(
        library_id = id,
        mode = ?receipt.mode,
        seasons_total = receipt.seasons_total,
        seasons_queued = receipt.seasons_queued,
        seasons_skipped = receipt.seasons_skipped,
        files_queued = receipt.files_queued,
        "媒体库片头片尾探测已提交到独立片头片尾队列"
    );
    Ok(receipt)
}

fn collect_library_seasons(
    state: &ApiState,
    library_id: LibraryId,
) -> Result<BTreeMap<(String, u32), Vec<domain::FileCoverage>>, Response> {
    let mut seasons: BTreeMap<(String, u32), Vec<domain::FileCoverage>> = BTreeMap::new();
    let mut cursor = None;
    loop {
        let page = store_wait::with_store_read(state, &[store::Db::Library], |store| {
            store.list_file_coverage_page(library_id, cursor, 200)
        })?
        .map_err(store_error)?;
        if page.is_empty() {
            break;
        }
        cursor = page.last().map(|row| row.file.file_id);
        let has_more = page.len() == 200;
        for row in page {
            if row.file.publication != FilePublication::Published
                || row.file.presence != FilePresence::Present
                || row.units.len() != 1
            {
                continue;
            }
            let unit = row.units[0];
            let Some((season, _episode)) = unit.episode_coordinates() else {
                continue;
            };
            seasons
                .entry((row.file.media_id.to_string(), season))
                .or_default()
                .push(row);
        }
        if !has_more {
            break;
        }
    }
    Ok(seasons)
}

fn season_already_has_markers(
    state: &ApiState,
    rows: &[domain::FileCoverage],
) -> Result<bool, Response> {
    store_wait::with_store_read(state, &[store::Db::Library], |store| {
        for row in rows {
            let unit = row.units[0];
            let marker = store
                .get_file_marker(row.file.file_id, unit)
                .map_err(store_error)?;
            let has_marker =
                marker.is_some_and(|m| m.intro_start_ms.is_some() || m.outro_start_ms.is_some());
            if !has_marker {
                return Ok(false);
            }
        }
        Ok(true)
    })?
}

fn store_error(error: store::StoreError) -> Response {
    tracing::error!(%error, "媒体库片头片尾探测入队失败");
    if matches!(
        error,
        store::StoreError::WriteBusy
            | store::StoreError::ReadBusy
            | store::StoreError::ReadClosed
            | store::StoreError::ReadDeadline
            | store::StoreError::ReadCancelled
    ) {
        return store_wait::busy_response();
    }
    err(
        StatusCode::INTERNAL_SERVER_ERROR,
        "library.markers_enqueue_failed",
        "片头片尾探测入队失败，请稍后重试",
    )
}
