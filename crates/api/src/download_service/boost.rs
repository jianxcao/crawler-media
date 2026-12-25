use domain::DownloaderId;
use downloader::{DownloadOpContext, DownloadOutcome, DownloadSubmitError, FrozenDownloadPlan};
use store::{
    CommitBoostFinalInput, DownloadOperationRecord, DownloadOperationState,
    ReserveBoostProvisionalInput, TransitionDownloadOperationInput,
};

use super::helpers::map_store_error;
use super::source::PreparedSubmissionPayload;
use crate::management::ApiState;
use crate::plugins::boost::config::BoostConfig;
use crate::plugins::boost::cycle_submit::{
    BOOST_DISK_DENIED, BOOST_RESERVATION_UNAVAILABLE, check_boost_payload_guards,
};

#[allow(clippy::too_many_arguments)]
fn reject_boost_reservation_op(
    state: &ApiState,
    op: &DownloadOpContext,
    current_op: &DownloadOperationRecord,
    prepared: &PreparedSubmissionPayload,
    frozen_dl_id: DownloaderId,
    outcome_code: &str,
    reason: &str,
    now: i64,
) -> Result<DownloadOutcome, DownloadSubmitError> {
    state
        .store
        .transition_download_operation(&TransitionDownloadOperationInput {
            operation_id: current_op.operation_id.clone(),
            expected_revision: current_op.revision,
            next_state: DownloadOperationState::Rejected,
            downloader_id: Some(frozen_dl_id),
            endpoint_fingerprint: current_op.endpoint_fingerprint.clone(),
            session_id: None,
            task_instance_id: None,
            submit_tags: None,
            requested_paused: None,
            info_hash: Some(prepared.info_hash.clone()),
            bytes_digest: prepared
                .bytes_digest
                .clone()
                .filter(|d| !d.trim().is_empty()),
            verified_bytes: prepared.verified_bytes.filter(|bytes| *bytes >= 0),
            outcome_code: Some(outcome_code.to_string()),
            error_message: Some(reason.to_string()),
            submitted_at: None,
            now_utc: now,
        })
        .map_err(map_store_error)?;
    Ok(DownloadOutcome::Rejected {
        operation_id: op.operation_id,
        reason: reason.to_string(),
        broken_task_hash: None,
    })
}

#[allow(clippy::too_many_arguments)]
fn reserve_provisional_or_reject(
    state: &ApiState,
    plan: &FrozenDownloadPlan,
    op: &DownloadOpContext,
    current_op: &DownloadOperationRecord,
    prepared: &PreparedSubmissionPayload,
    frozen_dl_id: DownloaderId,
    quota_key: String,
    plugin_id: String,
    verified_bytes: i64,
    now: i64,
) -> Result<Result<(store::BoostReservationRecord, bool), DownloadOutcome>, DownloadSubmitError> {
    if let Some(existing) = state
        .store
        .get_boost_reservation_by_operation(&current_op.operation_id)
        .map_err(map_store_error)?
    {
        return Ok(Ok((existing, false)));
    }
    match state
        .store
        .reserve_boost_provisional(&ReserveBoostProvisionalInput {
            reservation_id: format!("res-{}", current_op.operation_id),
            operation_id: current_op.operation_id.clone(),
            quota_key,
            plugin_id,
            site_id: (!plan.torrent.site_id.as_uuid().is_nil()).then_some(plan.torrent.site_id),
            downloader_id: frozen_dl_id,
            info_hash: Some(prepared.info_hash.clone()),
            estimated_bytes: verified_bytes,
            expires_at: Some(now + 3600),
            now_utc: now,
        }) {
        Ok(r) => Ok(Ok((r, true))),
        Err(store::StoreError::Plugin(store::plugins::PluginError::Conflict)) => {
            Ok(Err(reject_boost_reservation_op(
                state,
                op,
                current_op,
                prepared,
                frozen_dl_id,
                "duplicate_active_reservation",
                "active boost reservation already exists for info_hash",
                now,
            )?))
        }
        Err(err) => Err(map_store_error(err)),
    }
}

struct VerifiedBoostPayload {
    verified_bytes: i64,
    bytes_digest: String,
    disk_headroom_bytes: u64,
    disk_observation: store::BoostDiskObservation,
}

#[allow(clippy::too_many_arguments)]
fn validate_boost_payload_guards(
    state: &ApiState,
    client: &dyn downloader::Downloader,
    plan: &FrozenDownloadPlan,
    plugin_id: &str,
    frozen_dl_id: DownloaderId,
    prepared: &PreparedSubmissionPayload,
    cfg: &BoostConfig,
    limits: &super::BoostLimits,
    final_view: &plugin_api::DownloadPlanView,
) -> Result<VerifiedBoostPayload, (&'static str, &'static str)> {
    // A normal Plugin submission can also carry a budget key. Do not
    // manufacture zero bytes or a digest from the info hash for a magnet.
    let (Some(verified_bytes), Some(bytes_digest)) = (
        prepared.verified_bytes.filter(|bytes| *bytes >= 0),
        prepared
            .bytes_digest
            .as_ref()
            .filter(|digest| !digest.trim().is_empty()),
    ) else {
        return Err((
            "unverified_boost_payload",
            "budgeted submission requires verified torrent size and digest",
        ));
    };
    let min_free = cfg.min_free_disk_bytes.max(limits.min_free_disk_bytes);
    let disk_observation = state
        .store
        .observe_boost_disk(frozen_dl_id)
        .map_err(|error| {
            tracing::warn!(%error, "cannot capture boost reservation snapshot");
            BOOST_RESERVATION_UNAVAILABLE
        })?;
    let disk_headroom_bytes = check_boost_payload_guards(
        client,
        plan.torrent.size_bytes,
        plugin_id,
        verified_bytes,
        min_free,
        limits.extra_reserved_bytes,
        final_view.relative_directory.as_deref(),
        final_view.category.as_deref(),
    )?;
    Ok(VerifiedBoostPayload {
        verified_bytes,
        bytes_digest: bytes_digest.clone(),
        disk_headroom_bytes,
        disk_observation,
    })
}

fn load_boost_config(
    state: &ApiState,
    plugin_id: &str,
) -> Result<BoostConfig, DownloadSubmitError> {
    let Some(config) = state
        .store
        .get_plugin_config(plugin_id)
        .map_err(map_store_error)?
    else {
        return Ok(BoostConfig::default());
    };
    let mut values = config.values;
    if let Some(obj) = values.as_object_mut() {
        obj.retain(|key, _| {
            matches!(
                key.as_str(),
                "budget_bytes" | "max_adds_per_hour" | "min_free_disk_bytes" | "max_active"
            )
        });
    }
    BoostConfig::from_layers(&[&values]).map_err(DownloadSubmitError::InvalidPlan)
}

pub(super) fn effective_boost_quota(
    cfg: &BoostConfig,
    limits: &super::BoostLimits,
) -> (i64, Option<i64>) {
    let budget_bytes = match (cfg.budget_bytes, limits.budget_bytes) {
        (Some(cfg_b), Some(cap_b)) => cfg_b.min(cap_b.max(0)),
        (Some(cfg_b), None) => cfg_b,
        (None, Some(cap_b)) => cap_b.max(0),
        (None, None) => i64::MAX / 2,
    };
    let cfg_max_active = i64::try_from(cfg.max_active).unwrap_or(i64::MAX);
    let max_active = Some(
        limits
            .max_active
            .map_or(cfg_max_active, |cap| cfg_max_active.min(cap.max(0))),
    );
    (budget_bytes, max_active)
}

fn effective_hourly_limit(cfg: &BoostConfig, limits: &super::BoostLimits) -> i64 {
    // Another add can consume an hourly slot after the cycle's snapshot.
    // Recheck the command's tighter ceiling in the atomic final reservation.
    limits
        .max_adds_per_hour
        .map_or(cfg.max_adds_per_hour, |cap| {
            cfg.max_adds_per_hour.min(cap.max(0))
        })
}

fn boost_quota_context(
    state: &ApiState,
    plan: &FrozenDownloadPlan,
    op: &DownloadOpContext,
    current_op: &DownloadOperationRecord,
    frozen_dl_id: DownloaderId,
    resolved_endpoint: Option<&str>,
    now: i64,
) -> Result<Option<(String, String, BoostConfig)>, DownloadSubmitError> {
    let Some(plugin_id) = op.plugin_id.clone().or_else(|| {
        plan.budget_key
            .as_deref()
            .and_then(|k| k.rsplit_once(':').map(|(p, _)| p.to_string()))
            .filter(|p| !p.trim().is_empty())
    }) else {
        return Ok(None);
    };
    let quota_key = plan
        .budget_key
        .clone()
        .unwrap_or_else(|| crate::plugins::boost::config::quota_key(&plugin_id, frozen_dl_id));
    let cfg = load_boost_config(state, &plugin_id).inspect_err(|err| {
        super::source::fail_intent_operation(
            state,
            current_op,
            frozen_dl_id,
            resolved_endpoint.map(str::to_owned),
            "boost_config_error",
            err.to_string(),
            now,
        );
    })?;
    Ok(Some((plugin_id, quota_key, cfg)))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn prepare_boost_reservation(
    state: &ApiState,
    client: &dyn downloader::Downloader,
    plan: &FrozenDownloadPlan,
    op: &DownloadOpContext,
    current_op: &DownloadOperationRecord,
    prepared: &PreparedSubmissionPayload,
    frozen_dl_id: DownloaderId,
    resolved_endpoint: Option<String>,
    submit_tags: Vec<String>,
    final_view: &plugin_api::DownloadPlanView,
    limits: super::BoostLimits,
    now: i64,
) -> Result<Result<DownloadOperationRecord, DownloadOutcome>, DownloadSubmitError> {
    let reject = |code, reason| {
        reject_boost_reservation_op(
            state,
            op,
            current_op,
            prepared,
            frozen_dl_id,
            code,
            reason,
            now,
        )
    };
    let Some((plugin_id, quota_key, cfg)) = boost_quota_context(
        state,
        plan,
        op,
        current_op,
        frozen_dl_id,
        resolved_endpoint.as_deref(),
        now,
    )?
    else {
        return Ok(Err(reject(
            "missing_boost_plugin",
            "boost submission requires plugin_id",
        )?));
    };
    let proof = match validate_boost_payload_guards(
        state,
        client,
        plan,
        &plugin_id,
        frozen_dl_id,
        prepared,
        &cfg,
        &limits,
        final_view,
    ) {
        Ok(proof) => proof,
        Err((code, reason)) => return Ok(Err(reject(code, reason)?)),
    };
    let (budget_bytes, max_active) = effective_boost_quota(&cfg, &limits);
    if budget_bytes <= 0 {
        return Ok(Err(reject("quota_exceeded", "boost quota exceeded")?));
    }

    let (res, newly_reserved) = match reserve_provisional_or_reject(
        state,
        plan,
        op,
        current_op,
        prepared,
        frozen_dl_id,
        quota_key,
        plugin_id,
        proof.verified_bytes,
        now,
    )? {
        Ok(pair) => pair,
        Err(rejected) => return Ok(Err(rejected)),
    };

    match state
        .store
        .commit_boost_final_reservation(&CommitBoostFinalInput {
            operation_id: current_op.operation_id.clone(),
            expected_reservation_revision: res.revision,
            info_hash: prepared.info_hash.clone(),
            bytes_digest: proof.bytes_digest,
            verified_bytes: proof.verified_bytes,
            disk_headroom_bytes: proof.disk_headroom_bytes,
            disk_observation: proof.disk_observation,
            budget_bytes,
            max_add_per_hour: Some(effective_hourly_limit(&cfg, &limits)),
            max_active,
            endpoint_fingerprint: resolved_endpoint,
            submit_tags: Some(submit_tags),
            requested_paused: Some(final_view.paused),
            mark_operation_submitting: true,
            now_utc: now,
        }) {
        Ok(_) => {
            let refreshed = state
                .store
                .get_download_operation(&current_op.operation_id)
                .map_err(map_store_error)?
                .ok_or_else(|| {
                    DownloadSubmitError::Storage("download operation missing after commit".into())
                })?;
            Ok(Ok(refreshed))
        }
        Err(err) => handle_commit_boost_error(
            state,
            op,
            current_op,
            prepared,
            frozen_dl_id,
            res.revision,
            newly_reserved,
            now,
            err,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_commit_boost_error(
    state: &ApiState,
    op: &DownloadOpContext,
    current_op: &DownloadOperationRecord,
    prepared: &PreparedSubmissionPayload,
    frozen_dl_id: DownloaderId,
    res_revision: i64,
    newly_reserved: bool,
    now: i64,
    err: store::StoreError,
) -> Result<Result<DownloadOperationRecord, DownloadOutcome>, DownloadSubmitError> {
    use store::plugins::PluginError::{InsufficientDiskSpace, QuotaExceeded};
    match err {
        store::StoreError::Plugin(kind @ (QuotaExceeded | InsufficientDiskSpace)) => {
            let (code, reason) = if matches!(kind, InsufficientDiskSpace) {
                BOOST_DISK_DENIED
            } else {
                ("quota_exceeded", "boost quota exceeded")
            };
            Ok(Err(reject_boost_reservation_op(
                state,
                op,
                current_op,
                prepared,
                frozen_dl_id,
                code,
                reason,
                now,
            )?))
        }
        store::StoreError::Plugin(store::plugins::PluginError::Conflict)
            if newly_reserved && current_op.downloader_id.is_none_or(|d| d == frozen_dl_id) =>
        {
            Ok(Err(reject_boost_reservation_op(
                state,
                op,
                current_op,
                prepared,
                frozen_dl_id,
                "duplicate_active_reservation",
                "active boost reservation already exists for info_hash",
                now,
            )?))
        }
        other => {
            if newly_reserved
                && let Err(err) = state.store.release_boost_reservation(
                    &current_op.operation_id,
                    res_revision,
                    now,
                )
            {
                tracing::warn!(
                    operation_id = %current_op.operation_id,
                    error = %err,
                    "failed to release provisional boost reservation"
                );
            }
            Err(map_store_error(other))
        }
    }
}
