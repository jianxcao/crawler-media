use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use domain::{DownloaderId, Release, Subscribe, SubscribeId, Torrent};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::management::{ApiError, ApiState};

use super::{
    ReleaseOverride, admit_ok_json_from_parts, admitted_store, conflict_resp,
    ensure_admit_subscribe_unchanged, ensure_subscribe_library_available,
};

#[derive(Clone, Debug)]
pub(super) struct PersistedAdmitReceipt {
    pub(super) score: i32,
    pub(super) torrent: Torrent,
    pub(super) override_for_pending: Option<Release>,
}

#[derive(Serialize, Deserialize)]
struct PersistedAdmitReceiptWire {
    score: i32,
    site_id: String,
    title: String,
    enclosure: String,
    size_bytes: Option<u64>,
    seeders: Option<u32>,
    free: bool,
    hr: Option<bool>,
    imdb_id: Option<String>,
    id: Option<String>,
    leechers: Option<u32>,
    snatched: Option<u32>,
    upload_time: Option<String>,
    detail_url: Option<String>,
    category: Option<String>,
    poster_url: Option<String>,
    override_for_pending: Option<PersistedReleaseWire>,
}

#[derive(Serialize, Deserialize)]
struct PersistedReleaseWire {
    title: String,
    year: Option<u16>,
    season: Option<u32>,
    episode: Option<u32>,
    episode_to: Option<u32>,
    resolution: Option<String>,
    source: Option<String>,
    codec: Option<String>,
    hdr: Option<String>,
}

pub(super) fn encode_admit_receipt(
    receipt: &PersistedAdmitReceipt,
) -> Result<String, serde_json::Error> {
    let wire = PersistedAdmitReceiptWire {
        score: receipt.score,
        site_id: receipt.torrent.site_id.to_string(),
        title: receipt.torrent.title.clone(),
        enclosure: receipt.torrent.enclosure.clone(),
        size_bytes: receipt.torrent.size_bytes,
        seeders: receipt.torrent.seeders,
        free: receipt.torrent.free,
        hr: receipt.torrent.hr,
        imdb_id: receipt.torrent.imdb_id.clone(),
        id: receipt.torrent.id.clone(),
        leechers: receipt.torrent.leechers,
        snatched: receipt.torrent.snatched,
        upload_time: receipt.torrent.upload_time.clone(),
        detail_url: receipt.torrent.detail_url.clone(),
        category: receipt.torrent.category.clone(),
        poster_url: receipt.torrent.poster_url.clone(),
        override_for_pending: receipt
            .override_for_pending
            .as_ref()
            .map(|r| PersistedReleaseWire {
                title: r.title.clone(),
                year: r.year,
                season: r.season,
                episode: r.episode,
                episode_to: r.episode_to,
                resolution: r.resolution.clone(),
                source: r.source.clone(),
                codec: r.codec.clone(),
                hdr: r.hdr.clone(),
            }),
    };
    serde_json::to_string(&wire)
}

pub(super) fn parse_admit_receipt(raw: Option<&str>) -> Option<PersistedAdmitReceipt> {
    let wire: PersistedAdmitReceiptWire = serde_json::from_str(raw?).ok()?;
    let site_id = wire.site_id.parse().ok()?;
    Some(PersistedAdmitReceipt {
        score: wire.score,
        torrent: Torrent {
            site_id,
            title: wire.title,
            enclosure: wire.enclosure,
            size_bytes: wire.size_bytes,
            seeders: wire.seeders,
            free: wire.free,
            free_2x: false,
            free_until: None,
            hr: wire.hr,
            imdb_id: wire.imdb_id,
            id: wire.id,
            leechers: wire.leechers,
            snatched: wire.snatched,
            upload_time: wire.upload_time,
            detail_url: wire.detail_url,
            category: wire.category,
            poster_url: wire.poster_url,
        },
        override_for_pending: wire.override_for_pending.map(|r| Release {
            title: r.title,
            year: r.year,
            season: r.season,
            episode: r.episode,
            episode_to: r.episode_to,
            resolution: r.resolution,
            source: r.source,
            codec: r.codec,
            hdr: r.hdr,
            subtitle_language: None,
            audio_language: None,
            group: None,
            confidence: domain::Confidence::High,
            season_inferred: false,
        }),
    })
}

pub(super) fn compute_admit_request_digest(
    subscribe_id: SubscribeId,
    enclosure: &str,
    release: Option<&ReleaseOverride>,
) -> String {
    let rel = release.map(|r| {
        format!(
            "{:?}:{:?}:{:?}:{:?}:{:?}:{:?}:{:?}:{:?}",
            r.title, r.year, r.season, r.episode, r.resolution, r.source, r.codec, r.hdr
        )
    });
    let summary = format!("admit-http:{subscribe_id}:{enclosure}:{rel:?}");
    Sha256::digest(summary.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn ensure_replayed_admit_pending(
    state: &ApiState,
    guard_to_lock: Option<&parking_lot::Mutex<()>>,
    subscribe: &Subscribe,
    receipt: &PersistedAdmitReceipt,
    dl_id: Option<DownloaderId>,
    info_hash: Option<&str>,
    is_unknown: bool,
    submitted_at: i64,
    operation_id: Option<&str>,
) -> Result<store::ReplayedPendingOutcome, Response> {
    let _lease = match guard_to_lock {
        Some(g) => Some(
            g.try_lock_for(crate::http::store_wait::STORE_WRITE_WAIT)
                .ok_or_else(crate::http::store_wait::busy_response)?,
        ),
        None => None,
    };
    if state.subscribe_is_deleting(subscribe.id) {
        return Err(conflict_resp("subscription.deleting", "订阅正在删除"));
    }
    ensure_subscribe_library_available(state, subscribe)?;
    admitted_store(state, |store| {
        ensure_admit_subscribe_unchanged(store, subscribe)?;
        let effective_ts = if is_unknown { 0 } else { submitted_at };
        let pending = crate::store::PendingDownload {
            submitted_at: Some(effective_ts),
            torrent: receipt.torrent.clone(),
            release_override: receipt.override_for_pending.clone(),
            downloader_id: dl_id,
        };
        let outcome = store.ensure_replayed_pending_submission(&store::ReplayedPendingInput {
            subscribe_id: subscribe.id,
            score: receipt.score,
            pending: &pending,
            info_hash,
            operation_id,
            is_unknown,
            submitted_at: effective_ts,
        })?;
        Ok(outcome)
    })
}

fn find_active_admit_op(
    state: &ApiState,
    subject: &str,
    logical_key: &str,
    expected_digest: &str,
) -> Result<Option<(store::DownloadOperationRecord, bool)>, Response> {
    let row = match state
        .store
        .get_download_operation_by_idempotency(subject, logical_key)
    {
        Ok(Some(row)) => row,
        Ok(None) => return Ok(None),
        Err(
            store::StoreError::WriteBusy
            | store::StoreError::ReadBusy
            | store::StoreError::ReadDeadline,
        ) => return Err(crate::http::store_wait::busy_response()),
        Err(error) => return Err(ApiError::from(error).into_response()),
    };
    if row.request_digest != expected_digest {
        return Err(ApiError::invalid(
            "subscribe.invalid",
            "persistence error: idempotency key reused for a different plugin request".into(),
        )
        .into_response());
    }
    match crate::download_service::resolve_replay_rollback_state(state, &row) {
        Ok(crate::download_service::ReplayRollbackResolution::RolledBack) => Ok(None),
        Ok(crate::download_service::ReplayRollbackResolution::Active) => Ok(Some((row, false))),
        Ok(crate::download_service::ReplayRollbackResolution::Retired) => Ok(Some((row, true))),
        Ok(crate::download_service::ReplayRollbackResolution::Rejected(message)) => {
            Err(ApiError::invalid("subscribe.invalid", message).into_response())
        }
        Err(crate::download_service::RollbackVerifyError::Retryable(msg)) => Err(ApiError::with(
            StatusCode::SERVICE_UNAVAILABLE,
            "downloader.unavailable",
            msg,
        )
        .into_response()),
        Err(crate::download_service::RollbackVerifyError::Store(
            store::StoreError::WriteBusy
            | store::StoreError::ReadBusy
            | store::StoreError::ReadDeadline,
        )) => Err(crate::http::store_wait::busy_response()),
        Err(crate::download_service::RollbackVerifyError::Store(error)) => {
            Err(ApiError::from(error).into_response())
        }
    }
}

pub(super) fn replay_http_admit_if_present(
    state: &ApiState,
    guard_to_lock: Option<&parking_lot::Mutex<()>>,
    subscribe: &Subscribe,
    http_idem_key: Option<&str>,
    expected_digest: &str,
) -> Result<Option<Json<Value>>, Response> {
    let Some(k) = http_idem_key else {
        return Ok(None);
    };
    let subject = format!("user:{}", subscribe.user_id);
    let full_key = format!("admit-http:{k}");
    let Some((existing, retired)) =
        find_active_admit_op(state, &subject, &full_key, expected_digest)?
    else {
        return Ok(None);
    };
    if let Some(error) = crate::download_service::replay_source_unconfirmed(&existing) {
        return Err(ApiError::invalid("subscribe.invalid", error.to_string()).into_response());
    }
    if matches!(
        existing.state,
        store::DownloadOperationState::Intent
            | store::DownloadOperationState::Reserved
            | store::DownloadOperationState::Submitting
    ) {
        let Some(receipt) = parse_admit_receipt(existing.admit_receipt_json.as_deref()) else {
            return Err(ApiError::internal(
                "missing persisted admit receipt for in-flight operation".into(),
            )
            .into_response());
        };
        return Ok(Some(admit_ok_json_from_parts(
            subscribe.id,
            &receipt.torrent,
            receipt.score,
        )));
    }
    let Some(outcome) = crate::download_service::replay_outcome(&existing) else {
        return Ok(None);
    };
    let (dl_id, info_hash, is_unknown) = match outcome {
        downloader::DownloadOutcome::Submitted {
            downloader_id,
            info_hash,
            ..
        } => (downloader_id.or(existing.downloader_id), info_hash, false),
        downloader::DownloadOutcome::Unknown { downloader_id, .. } => {
            (downloader_id.or(existing.downloader_id), None, true)
        }
        downloader::DownloadOutcome::Rejected { reason, .. } => {
            return Err(
                ApiError::with(StatusCode::FORBIDDEN, "plugin.rejected", reason).into_response(),
            );
        }
        downloader::DownloadOutcome::Deferred { reason, .. } => {
            return Err(conflict_resp("plugin.deferred", &reason));
        }
    };
    let Some(receipt) = parse_admit_receipt(existing.admit_receipt_json.as_deref()) else {
        return Err(ApiError::internal(
            "missing persisted admit receipt for accepted operation".into(),
        )
        .into_response());
    };
    let submitted_at = if is_unknown {
        0
    } else {
        let Some(ts) = existing.submitted_at.filter(|&ts| ts > 0) else {
            return Err(ApiError::internal(
                "missing persisted submitted_at for accepted admit operation".into(),
            )
            .into_response());
        };
        ts
    };
    if !retired {
        if let Some(barrier) = state.admit_replay_before_pending_barrier.as_ref() {
            barrier();
        }
        let outcome = ensure_replayed_admit_pending(
            state,
            guard_to_lock,
            subscribe,
            &receipt,
            dl_id,
            info_hash.as_deref(),
            is_unknown,
            submitted_at,
            Some(existing.operation_id.as_str()),
        )?;
        if outcome == store::ReplayedPendingOutcome::StaleOperation {
            return Err(conflict_resp(
                "download.operation_state_changed",
                "下载操作状态已变更，请重试",
            ));
        }
    }
    Ok(Some(admit_ok_json_from_parts(
        subscribe.id,
        &receipt.torrent,
        receipt.score,
    )))
}
