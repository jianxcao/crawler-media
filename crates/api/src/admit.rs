use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use domain::{DownloaderId, PluginOperationId, Release, Subscribe, SubscribeId, Torrent};
use serde::Deserialize;
use serde_json::{Value, json};

mod delivery;
mod replay;
use delivery::ManualAdmitGuard;
pub(crate) use delivery::ensure_subscribe_library_available;
use replay::{
    PersistedAdmitReceipt, compute_admit_request_digest, encode_admit_receipt, parse_admit_receipt,
    replay_http_admit_if_present,
};

use crate::management::{ApiError, ApiState};

#[derive(Deserialize)]
pub struct AdmitBody {
    subscribe_id: String,
    enclosure: String,
    #[serde(default)]
    release: Option<ReleaseOverride>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct ReleaseOverride {
    title: Option<String>,
    year: Option<u16>,
    season: Option<u32>,
    episode: Option<u32>,
    resolution: Option<String>,
    source: Option<String>,
    codec: Option<String>,
    hdr: Option<String>,
}

pub(super) struct AdmitCandidate {
    scored: filter::ScoredTorrent,
    corrected: Release,
    override_for_pending: Option<Release>,
    generation: u64,
}

pub(crate) fn parse_admit_override_for_pending(raw: Option<&str>) -> Option<Release> {
    parse_admit_receipt(raw).and_then(|r| r.override_for_pending)
}

pub(super) fn conflict_resp(code: &'static str, msg: &str) -> Response {
    ApiError::with(StatusCode::CONFLICT, code, msg.into()).into_response()
}

pub(super) fn admit_ok_json_from_parts(
    subscribe_id: SubscribeId,
    torrent: &Torrent,
    score: i32,
) -> Json<Value> {
    Json(json!({
        "subscribe_id": subscribe_id.to_string(),
        "title": torrent.title,
        "enclosure": torrent.enclosure,
        "score": score,
    }))
}

pub(super) fn admit_ok_json(
    subscribe_id: SubscribeId,
    scored: &filter::ScoredTorrent,
) -> Json<Value> {
    admit_ok_json_from_parts(subscribe_id, &scored.torrent, scored.score)
}

fn apply_admit_release_override(base: Release, override_rel: &ReleaseOverride) -> Release {
    Release {
        title: override_rel.title.clone().unwrap_or(base.title),
        year: override_rel.year.or(base.year),
        season: override_rel.season.or(base.season),
        episode: override_rel.episode.or(base.episode),
        episode_to: base.episode_to,
        resolution: override_rel.resolution.clone().or(base.resolution),
        source: override_rel.source.clone().or(base.source),
        codec: override_rel.codec.clone().or(base.codec),
        hdr: override_rel.hdr.clone().or(base.hdr),
        subtitle_language: base.subtitle_language,
        audio_language: base.audio_language,
        group: base.group,
        confidence: domain::Confidence::High,
        season_inferred: false,
    }
}

fn load_admit_context(
    store: &store::Store,
    id: SubscribeId,
) -> Result<(Subscribe, domain::Media, domain::Filter, Vec<domain::Site>), ApiError> {
    let subscribe = store
        .get_subscribe(id)?
        .ok_or_else(|| ApiError::missing("subscribe.missing", "Subscribe not found".into()))?;
    let media = store
        .get_media(subscribe.media_id)?
        .ok_or_else(|| ApiError::missing("media.missing", "Media not found".into()))?;
    let filter = store
        .get_filter(subscribe.filter_id)?
        .ok_or_else(|| ApiError::missing("filter.missing", "Filter not found".into()))?;
    let sites = store.list_enabled_sites()?;
    Ok((subscribe, media, filter, sites))
}

pub async fn admit_torrent(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(body): Json<AdmitBody>,
) -> Result<Json<Value>, Response> {
    let http_idem_key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let budget = state.http_work.clone();
    budget
        .run_to_completion(move || admit_blocking(state, body, http_idem_key))
        .await
        .map_err(|error| match error {
            crate::blocking_budget::BlockingError::Busy => crate::http::store_wait::busy_response(),
            error => {
                tracing::error!(%error, "Manual Torrent admission worker failed");
                ApiError::internal(error.to_string()).into_response()
            }
        })?
}

fn load_guarded_admit_context(
    state: &ApiState,
    subscribe_id: SubscribeId,
    guard: &parking_lot::Mutex<()>,
) -> Result<(Subscribe, domain::Media, domain::Filter, Vec<domain::Site>), Response> {
    let _lease = guard
        .try_lock_for(crate::http::store_wait::STORE_WRITE_WAIT)
        .ok_or_else(crate::http::store_wait::busy_response)?;
    if state.subscribe_is_deleting(subscribe_id) {
        return Err(conflict_resp("subscription.deleting", "订阅正在删除"));
    }
    admitted_store(state, |store| load_admit_context(store, subscribe_id))
}

fn find_and_score_admit_candidate(
    state: &ApiState,
    body: &AdmitBody,
    media: &domain::Media,
    filter: &domain::Filter,
    sites: Vec<domain::Site>,
) -> Result<AdmitCandidate, Response> {
    let keyword = media
        .original_title
        .as_deref()
        .filter(|t| !t.is_empty())
        .unwrap_or(&media.title);
    let query = crate::plugins::hooks_runtime::run_search_before(
        state,
        sites,
        keyword.to_owned(),
        1,
        Vec::new(),
    );
    if let Some(reason) = query.rejected_reason {
        return Err(
            ApiError::with(StatusCode::FORBIDDEN, "plugin.rejected", reason).into_response(),
        );
    }
    let snapshot = state.indexer.snapshot();
    let outcome = state.indexer.search_page_categories_with_snapshot(
        &snapshot,
        &query.sites,
        &query.keyword,
        1,
        &query.categories,
    );
    let Some(chosen) = outcome
        .torrents
        .into_iter()
        .find(|torrent| torrent.enclosure == body.enclosure)
    else {
        return Err(
            ApiError::invalid("torrent.missing", "Torrent not found".into()).into_response(),
        );
    };
    let mut corrected = release::parse(&chosen.title);
    if let Some(override_release) = &body.release {
        corrected = apply_admit_release_override(corrected, override_release);
    }
    let override_for_pending = body.release.as_ref().map(|_| corrected.clone());
    let admitted = filter::admit_scored(vec![(chosen, Some(corrected.clone()))], filter).admitted;
    let Some(scored) = admitted.into_iter().next() else {
        return Err(
            ApiError::invalid("subscribe.rejected", "Torrent rejected by Filter".into())
                .into_response(),
        );
    };
    Ok(AdmitCandidate {
        scored,
        corrected,
        override_for_pending,
        generation: outcome.generation,
    })
}

pub(super) fn build_admit_plan(
    subscribe: &Subscribe,
    scored: &filter::ScoredTorrent,
    corrected: Release,
    delivery_id: Option<DownloaderId>,
    source: downloader::TorrentSource,
    plan_digest: Option<String>,
) -> downloader::FrozenDownloadPlan {
    downloader::FrozenDownloadPlan {
        torrent: scored.torrent.clone(),
        source,
        purpose: downloader::SubmissionPurpose::Admit,
        downloader_id: delivery_id,
        frozen_endpoint: None,
        subscribe_id: Some(subscribe.id),
        subscribe_generation: None,
        policy_revision: None,
        media_id: Some(subscribe.media_id),
        score: Some(scored.score),
        release_override: Some(corrected),
        force: false,
        save_path: None,
        category: None,
        tags: vec![format!("cm-sub:{}", subscribe.id)],
        paused: false,
        upload_limit: None,
        download_limit: None,
        sequential: false,
        first_last_piece: false,
        budget_key: None,
        plan_digest,
    }
}

pub(super) fn ensure_admit_subscribe_unchanged(
    store: &store::Store,
    expected: &Subscribe,
) -> Result<(), ApiError> {
    let current = store
        .get_subscribe(expected.id)?
        .ok_or_else(|| ApiError::missing("subscribe.missing", "Subscribe not found".into()))?;
    if subscribe_config_changed(&current, expected) {
        return Err(ApiError::with(
            StatusCode::CONFLICT,
            "subscription.changed",
            "订阅配置已变更，请刷新后重试".into(),
        ));
    }
    Ok(())
}

fn preflight_admit(
    state: &ApiState,
    guard: &parking_lot::Mutex<()>,
    subscribe: &Subscribe,
    enclosure: &str,
    http_idem_key: Option<&str>,
    admit_digest: &str,
) -> Result<Option<Json<Value>>, Response> {
    if let Some(replayed) =
        replay_http_admit_if_present(state, Some(guard), subscribe, http_idem_key, admit_digest)?
    {
        return Ok(Some(replayed));
    }
    let _lease = guard
        .try_lock_for(crate::http::store_wait::STORE_WRITE_WAIT)
        .ok_or_else(crate::http::store_wait::busy_response)?;
    if state.subscribe_is_deleting(subscribe.id) {
        return Err(conflict_resp("subscription.deleting", "订阅正在删除"));
    }
    admitted_store(state, |store| {
        ensure_admit_subscribe_unchanged(store, subscribe)?;
        if store
            .load_pending(subscribe.id)?
            .iter()
            .any(|(_, item)| item.torrent.enclosure == enclosure)
        {
            return Err(ApiError::with(
                StatusCode::CONFLICT,
                "subscription.already_pending",
                "该资源已在下载队列中".into(),
            ));
        }
        // The Submitting transaction will claim the slot. Intent/fetch never
        // creates a row that a competing delivery or error handler can adopt.
        Ok(())
    })?;
    Ok(None)
}

fn subscribe_config_changed(current: &Subscribe, expected: &Subscribe) -> bool {
    current.media_id != expected.media_id
        || current.filter_id != expected.filter_id
        || current.downloader_id != expected.downloader_id
        || current.coverage != expected.coverage
        || current.library_id != expected.library_id
}

#[allow(clippy::too_many_arguments)]
fn rollback_admit_after_race(
    state: &ApiState,
    subscribe_id: SubscribeId,
    receipt: Option<&crate::download_service::DeliveryRollbackContext>,
    operation_id: Option<PluginOperationId>,
    torrent: &Torrent,
    dl_id: Option<DownloaderId>,
    info_hash: Option<&str>,
    already_owned: bool,
) {
    if let Some(op_id) = operation_id {
        let _ = state.store.delete_pending_for_operation(
            subscribe_id,
            &torrent.enclosure,
            &op_id.to_string(),
        );
    }
    if !already_owned {
        crate::download_service::rollback_untracked_delivery(
            state,
            receipt,
            operation_id,
            dl_id,
            torrent,
            info_hash,
            "manual_admit",
        );
    }
}

fn guard_admit_subscribe_post_submit(
    state: &ApiState,
    expected: &Subscribe,
) -> Result<Subscribe, Response> {
    if state.subscribe_is_deleting(expected.id) {
        return Err(conflict_resp("subscription.deleting", "订阅正在删除"));
    }
    let cur = match state.store.get_subscribe(expected.id) {
        Ok(Some(cur)) => cur,
        Ok(None) => return Err(conflict_resp("subscription.deleting", "订阅正在删除")),
        Err(
            store::StoreError::WriteBusy
            | store::StoreError::ReadBusy
            | store::StoreError::ReadDeadline,
        ) => return Err(crate::http::store_wait::busy_response()),
        Err(error) => return Err(ApiError::from(error).into_response()),
    };
    if subscribe_config_changed(&cur, expected) {
        return Err(conflict_resp(
            "subscription.changed",
            "订阅配置已变更，请刷新后重试",
        ));
    }
    ensure_subscribe_library_available(state, &cur)?;
    Ok(cur)
}

#[allow(clippy::too_many_arguments)]
fn finalize_submitted_admit(
    state: &ApiState,
    subscribe: &Subscribe,
    scored: &filter::ScoredTorrent,
    receipt: Option<&crate::download_service::DeliveryRollbackContext>,
    operation_id: Option<PluginOperationId>,
    dl_id: Option<DownloaderId>,
    info_hash: Option<&str>,
    already_owned: bool,
) -> Result<(), Response> {
    let guard = state.subscribe_guard(subscribe.id);
    let held = guard.lock();
    if let Err(response) = guard_admit_subscribe_post_submit(state, subscribe) {
        drop(held);
        rollback_admit_after_race(
            state,
            subscribe.id,
            receipt,
            operation_id,
            &scored.torrent,
            dl_id,
            info_hash,
            already_owned,
        );
        return Err(response);
    }
    if let Some(op_id) = operation_id {
        let _ = state
            .store
            .clear_operation_rollback_snapshots(&op_id.to_string());
    }
    Ok(())
}

fn map_admit_submit_error(
    state: &ApiState,
    subscribe: &Subscribe,
    err: downloader::DownloadSubmitError,
) -> Response {
    let subscribe_id = subscribe.id;
    match err {
        downloader::DownloadSubmitError::AlreadyPending => {
            conflict_resp("subscription.already_pending", "该资源已在下载队列中")
        }
        downloader::DownloadSubmitError::Busy(_) => crate::http::store_wait::busy_response(),
        downloader::DownloadSubmitError::Cancelled => {
            let guard = state.subscribe_guard(subscribe_id);
            let _held = guard.lock();
            if state.subscribe_is_deleting(subscribe_id) {
                return conflict_resp("subscription.deleting", "订阅正在删除");
            }
            let cur = match state.store.get_subscribe(subscribe_id) {
                Ok(Some(cur)) => cur,
                Ok(None) => return conflict_resp("subscription.deleting", "订阅正在删除"),
                Err(
                    store::StoreError::WriteBusy
                    | store::StoreError::ReadBusy
                    | store::StoreError::ReadDeadline,
                ) => return crate::http::store_wait::busy_response(),
                Err(error) => return ApiError::from(error).into_response(),
            };
            if subscribe_config_changed(&cur, subscribe) || &cur != subscribe {
                return conflict_resp("subscription.changed", "订阅配置已变更，请刷新后重试");
            }
            match ensure_subscribe_library_available(state, &cur) {
                Err(response) => response,
                Ok(()) => conflict_resp("library.unavailable", "目标媒体库不可写入"),
            }
        }
        other => ApiError::invalid("subscribe.invalid", other.to_string()).into_response(),
    }
}

#[allow(clippy::too_many_arguments)]
fn submit_and_finalize_admit(
    state: &ApiState,
    subscribe: &Subscribe,
    cand: &AdmitCandidate,
    delivery_id: Option<DownloaderId>,
    source: downloader::TorrentSource,
    http_idem_key: Option<&str>,
    admit_digest: String,
) -> Result<Json<Value>, Response> {
    let op_id = PluginOperationId::new();
    let plan = build_admit_plan(
        subscribe,
        &cand.scored,
        cand.corrected.clone(),
        subscribe.downloader_id,
        source,
        Some(admit_digest),
    );
    let receipt_json = encode_admit_receipt(&PersistedAdmitReceipt {
        score: cand.scored.score,
        torrent: cand.scored.torrent.clone(),
        override_for_pending: cand.override_for_pending.clone(),
    })
    .map_err(|e| ApiError::internal(e.to_string()).into_response())?;
    let idempotency_key = match http_idem_key {
        Some(k) => format!("admit-http:{k}"),
        None => format!("admit:{}:{op_id}", subscribe.id),
    };
    let op_ctx = downloader::DownloadOpContext {
        operation_id: op_id,
        cause_id: format!("admit:{}", subscribe.id),
        subject: format!("user:{}", subscribe.user_id),
        idempotency_key,
        plugin_id: None,
        generation: None,
        config_revision: None,
        dry_run: false,
    };
    let res = crate::download_service::ApiDownloadService::new(state.clone())
        .with_expected_generation(Some(cand.generation))
        .with_fence(subscribe.into())
        .with_admit_receipt_json(Some(receipt_json))
        .submit_sync_with_receipt(plan, op_ctx)
        .map_err(|e| map_admit_submit_error(state, subscribe, e))?;
    let _op_in_flight = res.in_flight_guard;
    let response_json = parse_admit_receipt(res.admit_receipt_json.as_deref())
        .map(|r| admit_ok_json_from_parts(subscribe.id, &r.torrent, r.score))
        .unwrap_or_else(|| admit_ok_json(subscribe.id, &cand.scored));
    if res.replayed_in_flight || res.replayed_retired {
        return Ok(response_json);
    }
    let receipt = res.rollback_context;
    match res.outcome {
        downloader::DownloadOutcome::Submitted {
            operation_id,
            downloader_id,
            info_hash,
            already_owned,
            ..
        } => {
            finalize_submitted_admit(
                state,
                subscribe,
                &cand.scored,
                receipt.as_ref(),
                Some(operation_id),
                downloader_id.or(delivery_id),
                info_hash.as_deref(),
                already_owned,
            )?;
            Ok(response_json)
        }
        downloader::DownloadOutcome::Unknown { .. } => {
            let guard = state.subscribe_guard(subscribe.id);
            let _held = guard.lock();
            // The Unknown operation keeps its own reservation and frozen route.
            guard_admit_subscribe_post_submit(state, subscribe)?;
            Ok(response_json)
        }
        downloader::DownloadOutcome::Rejected { reason, .. } => {
            Err(ApiError::with(StatusCode::FORBIDDEN, "plugin.rejected", reason).into_response())
        }
        downloader::DownloadOutcome::Deferred { reason, .. } => {
            Err(conflict_resp("plugin.deferred", &reason))
        }
    }
}

fn admit_blocking(
    state: ApiState,
    body: AdmitBody,
    http_idem_key: Option<String>,
) -> Result<Json<Value>, Response> {
    let subscribe_id = body.subscribe_id.parse::<SubscribeId>().map_err(|_| {
        ApiError::invalid("subscribe.invalid", "invalid Subscribe id".into()).into_response()
    })?;
    let admit_digest =
        compute_admit_request_digest(subscribe_id, &body.enclosure, body.release.as_ref());
    let guard = state.subscribe_guard(subscribe_id);
    let (subscribe, media, filter, sites) =
        load_guarded_admit_context(&state, subscribe_id, &guard)?;
    ensure_subscribe_library_available(&state, &subscribe)?;
    if let Some(replayed) = replay_http_admit_if_present(
        &state,
        Some(&guard),
        &subscribe,
        http_idem_key.as_deref(),
        &admit_digest,
    )? {
        return Ok(replayed);
    }
    let cand = find_and_score_admit_candidate(&state, &body, &media, &filter, sites)?;
    let _inflight =
        ManualAdmitGuard::acquire(&state, subscribe.id, &cand.scored.torrent.enclosure)?;
    let delivery = delivery::prepare(&state, &subscribe, &cand.scored.torrent)?;
    let source = downloader::TorrentSource::from_site_enclosure(&cand.scored.torrent.enclosure)
        .map_err(|e| ApiError::invalid("subscribe.invalid", e.to_string()).into_response())?;
    if let Some(replayed) = preflight_admit(
        &state,
        &guard,
        &subscribe,
        &cand.scored.torrent.enclosure,
        http_idem_key.as_deref(),
        &admit_digest,
    )? {
        return Ok(replayed);
    }
    let response_json = submit_and_finalize_admit(
        &state,
        &subscribe,
        &cand,
        delivery.id,
        source,
        http_idem_key.as_deref(),
        admit_digest,
    )?;
    tracing::info!(subscribe_id=%subscribe.id, title=%cand.scored.torrent.title, score=cand.scored.score, "Manual Torrent admitted and submitted");
    Ok(response_json)
}

pub async fn admit_torrent_v1(
    state: State<ApiState>,
    headers: HeaderMap,
    body: Json<AdmitBody>,
) -> Response {
    match admit_torrent(state, headers, body).await {
        Ok(Json(data)) => crate::http::ok(data).into_response(),
        Err(error) => error.into_response(),
    }
}

pub(super) fn admitted_store<T>(
    state: &ApiState,
    work: impl FnOnce(&crate::Store) -> Result<T, ApiError>,
) -> Result<T, Response> {
    crate::http::store_wait::with_foreground_store(state, |store| {
        state.require_writable()?;
        state.require_write_admitted()?;
        work(store).map_err(IntoResponse::into_response)
    })?
}
