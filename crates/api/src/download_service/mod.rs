mod boost;
mod delete_manifest;
pub mod fetcher;
mod gate;
pub(crate) mod helpers;
mod library_cancel;
mod outcome;
pub(crate) mod plugin_command;
pub(crate) mod plugin_command_cleanup;
pub(crate) mod plugin_command_cleanup_identity;
mod plugin_command_delete;
pub(crate) mod plugin_command_ops;
pub(crate) mod plugin_command_validate;
mod plugin_command_verify;
pub(crate) mod reconcile;
mod rollback;
pub(crate) use rollback::client_matches_expected_endpoint;
mod source;
pub(crate) use source::replay_source_unconfirmed;
pub(crate) mod task_delete_boost;
pub(crate) mod task_file_paths;

use std::str::FromStr;

use async_trait::async_trait;
use boost::prepare_boost_reservation;
use domain::DownloaderId;
use downloader::{
    DownloadOpContext, DownloadOutcome, DownloadSubmitError, DownloadSubmitter, FrozenDownloadPlan,
};
use gate::{record_gate_defer, record_gate_reject};
use helpers::{map_store_error, purpose_label};
use hooks::Gate;
use outcome::{build_submit_options, settle_submit_result};
use plugin_api::DownloadPlanView;
pub(crate) use source::SubmissionFence;
use source::{
    PreparedSubmissionPayload, check_submission_fence, fetch_and_prepare_payload_at,
    snapshot_inputs,
};
use store::{
    AcceptDownloadOperationInput, DownloadOperationRecord, DownloadOperationState,
    DownloadOwnershipState, TransitionDownloadOperationInput,
};

use crate::management::ApiState;
use crate::plugins::hooks_runtime;

pub(crate) use helpers::{
    PersistedManualReceipt, compute_manual_request_digest, compute_request_digest,
    encode_manual_receipt, parse_manual_receipt, replay_outcome,
};
pub(crate) use library_cancel::LibraryCancelSubmitter;
pub(crate) use plugin_command::{execute_plugin_command_step, reconcile_plugin_command_step};
pub(crate) use reconcile::{
    PreDeleteReconcileOutcome, reclaim_startup_orphaned_intents, reconcile_pending_operations,
    reconcile_submitting_operations_for_downloader,
};
pub(crate) use rollback::{
    DeliveryRollbackContext, ReplayRollbackResolution, RollbackVerifyError,
    resolve_replay_rollback_state, rollback_untracked_delivery,
};

pub(crate) struct SubmitSyncReceipt {
    pub(crate) outcome: DownloadOutcome,
    pub(crate) rollback_context: Option<DeliveryRollbackContext>,
    pub(crate) in_flight_guard: Option<crate::management::InFlightDownloadOpGuard>,
    pub(crate) replayed: bool,
    pub(crate) replayed_in_flight: bool,
    pub(crate) replayed_retired: bool,
    pub(crate) admit_receipt_json: Option<String>,
}

#[derive(Clone)]
pub struct ApiDownloadService {
    state: ApiState,
    expected_generation: Option<u64>,
    fence: Option<SubmissionFence>,
    admit_receipt_json: Option<String>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct BoostSubmitPolicy {
    pub budget_cap: Option<i64>,
    pub max_active: Option<i64>,
    pub max_adds_per_hour: Option<i64>,
    pub min_free_disk_bytes: Option<i64>,
    pub extra_reserved_bytes: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct BoostLimits {
    pub budget_bytes: Option<i64>,
    pub max_active: Option<i64>,
    pub max_adds_per_hour: Option<i64>,
    pub min_free_disk_bytes: i64,
    pub extra_reserved_bytes: u64,
}

impl ApiDownloadService {
    pub fn new(state: ApiState) -> Self {
        Self {
            state,
            expected_generation: None,
            fence: None,
            admit_receipt_json: None,
        }
    }

    pub fn with_expected_generation(mut self, expected_generation: Option<u64>) -> Self {
        self.expected_generation = expected_generation;
        self
    }

    pub(crate) fn with_fence(mut self, fence: SubmissionFence) -> Self {
        self.fence = Some(fence);
        self
    }

    pub(crate) fn with_admit_receipt_json(mut self, admit_receipt_json: Option<String>) -> Self {
        self.admit_receipt_json = admit_receipt_json;
        self
    }

    pub fn submit_sync(
        &self,
        plan: FrozenDownloadPlan,
        op: DownloadOpContext,
    ) -> Result<DownloadOutcome, DownloadSubmitError> {
        self.submit_sync_with_boost_limits(plan, op, BoostLimits::default())
    }

    pub(crate) fn submit_sync_with_receipt(
        &self,
        plan: FrozenDownloadPlan,
        op: DownloadOpContext,
    ) -> Result<SubmitSyncReceipt, DownloadSubmitError> {
        self.submit_sync_inner(plan, op, BoostLimits::default())
    }

    pub(crate) fn submit_sync_with_budget_cap(
        &self,
        plan: FrozenDownloadPlan,
        op: DownloadOpContext,
        budget_cap: Option<i64>,
    ) -> Result<DownloadOutcome, DownloadSubmitError> {
        self.submit_sync_with_boost_policy(
            plan,
            op,
            BoostSubmitPolicy {
                budget_cap,
                ..Default::default()
            },
        )
    }

    pub(crate) fn submit_sync_with_boost_policy(
        &self,
        plan: FrozenDownloadPlan,
        op: DownloadOpContext,
        boost_policy: BoostSubmitPolicy,
    ) -> Result<DownloadOutcome, DownloadSubmitError> {
        self.submit_sync_with_boost_limits(
            plan,
            op,
            BoostLimits {
                budget_bytes: boost_policy.budget_cap,
                max_active: boost_policy.max_active,
                max_adds_per_hour: boost_policy.max_adds_per_hour,
                min_free_disk_bytes: boost_policy.min_free_disk_bytes.unwrap_or(0).max(0),
                extra_reserved_bytes: boost_policy.extra_reserved_bytes,
            },
        )
    }

    pub(crate) fn submit_sync_with_boost_limits(
        &self,
        plan: FrozenDownloadPlan,
        op: DownloadOpContext,
        limits: BoostLimits,
    ) -> Result<DownloadOutcome, DownloadSubmitError> {
        self.submit_sync_inner(plan, op, limits).map(|r| r.outcome)
    }

    fn submit_sync_inner(
        &self,
        plan: FrozenDownloadPlan,
        op: DownloadOpContext,
        limits: BoostLimits,
    ) -> Result<SubmitSyncReceipt, DownloadSubmitError> {
        helpers::validate_initial_plan_inputs(&plan)?;
        check_submission_fence(&self.state, &plan, self.fence.as_ref())?;
        let now = crate::job_loop::unix_now();
        let (snap, subscribe_binding) = snapshot_inputs(&self.state, &plan)?;
        let initial_dl_id = snap.resolved_downloader_id;
        let request_digest = compute_request_digest(&plan);
        let candidate = hooks_runtime::torrent_to_candidate(
            &plan.torrent,
            op.operation_id.to_string(),
            snap.site_provider.as_deref().unwrap_or("indexer"),
        );
        let (final_view, gate, db_traces) = hooks_runtime::run_download_before_excluding(
            &self.state,
            plan.subscribe_id,
            candidate,
            purpose_label(plan.purpose),
            initial_plan_view(&plan, initial_dl_id),
            &snap.allowed_downloaders,
            self.fence
                .as_ref()
                .and_then(|fence| fence.exclude_hook_plugin.as_deref()),
        );
        let frozen_dl_id =
            DownloaderId::from_str(&final_view.downloader_id).unwrap_or(initial_dl_id);
        let endpoint_fingerprint = snap
            .endpoint_by_id
            .get(&frozen_dl_id)
            .cloned()
            .or_else(|| plan.frozen_endpoint.clone());
        if let Gate::Reject(reason) = gate {
            return record_gate_reject(
                &self.state,
                &plan,
                &op,
                &db_traces,
                frozen_dl_id,
                &endpoint_fingerprint,
                request_digest,
                reason,
                now,
            )
            .map(|outcome| SubmitSyncReceipt {
                outcome,
                rollback_context: None,
                in_flight_guard: None,
                replayed: false,
                replayed_in_flight: false,
                replayed_retired: false,
                admit_receipt_json: None,
            });
        }
        if let Gate::Defer { until_ms, reason } = gate {
            check_submission_fence(&self.state, &plan, self.fence.as_ref())?;
            return record_gate_defer(
                &self.state,
                &plan,
                &op,
                &db_traces,
                subscribe_binding.as_ref(),
                frozen_dl_id,
                &endpoint_fingerprint,
                request_digest,
                until_ms,
                reason,
                now,
            )
            .map(|outcome| SubmitSyncReceipt {
                outcome,
                rollback_context: None,
                in_flight_guard: None,
                replayed: false,
                replayed_in_flight: false,
                replayed_retired: false,
                admit_receipt_json: None,
            });
        }
        let persisted_receipt = match self.admit_receipt_json.as_deref() {
            Some(raw) => Some(raw.to_string()),
            None if plan.purpose == downloader::SubmissionPurpose::Manual
                && plan.subscribe_id.is_some() =>
            {
                Some(
                    encode_manual_receipt(&PersistedManualReceipt {
                        score: plan.score.unwrap_or(0),
                        torrent: plan.torrent.clone(),
                    })
                    .map_err(|e| DownloadSubmitError::Storage(e.to_string()))?,
                )
            }
            None => None,
        };
        let dl_delivery_guard = if !frozen_dl_id.as_uuid().is_nil() {
            let guard = self
                .state
                .try_enter_downloader_delivery(frozen_dl_id)
                .ok_or_else(|| {
                    DownloadSubmitError::Busy("target downloader is being deleted".into())
                })?;
            let row = self
                .state
                .store
                .get_downloader(frozen_dl_id)
                .map_err(map_store_error)?
                .ok_or_else(|| {
                    DownloadSubmitError::Downloader(downloader::DownloaderError::Message(
                        "下载器不存在".into(),
                    ))
                })?;
            let explicit_manual = plan.purpose == downloader::SubmissionPurpose::Manual
                && plan.downloader_id == Some(frozen_dl_id);
            if !row.enabled && !explicit_manual {
                return Err(DownloadSubmitError::Downloader(
                    downloader::DownloaderError::Message("下载器已停用".into()),
                ));
            }
            Some(guard)
        } else {
            None
        };
        let ownership_tag = format!("cm-op:{}", op.operation_id);
        let (accepted, op_in_flight) = accept_intent_op(
            &self.state,
            &plan,
            &op,
            None,
            frozen_dl_id,
            &endpoint_fingerprint,
            &ownership_tag,
            request_digest,
            persisted_receipt.as_deref(),
            now,
        )?;
        if accepted.replayed
            && let Some(outcome) = replay_outcome(&accepted.operation)
        {
            let replayed_in_flight = matches!(
                accepted.operation.state,
                DownloadOperationState::Intent
                    | DownloadOperationState::Reserved
                    | DownloadOperationState::Submitting
            );
            return Ok(SubmitSyncReceipt {
                outcome,
                rollback_context: None,
                in_flight_guard: None,
                replayed: true,
                replayed_in_flight,
                replayed_retired: accepted.operation.downloader_retired_at.is_some(),
                admit_receipt_json: accepted.operation.admit_receipt_json,
            });
        }
        let current_op = accepted.operation;
        let op_in_flight = op_in_flight
            .unwrap_or_else(|| {
                self.state
                    .enter_download_op_in_flight(current_op.operation_id.clone())
            })
            .with_downloader_guard(dl_delivery_guard);
        let prepared = fetch_and_prepare_payload_at(
            &self.state,
            &plan,
            snap.site.as_ref(),
            &current_op,
            frozen_dl_id,
            endpoint_fingerprint.clone(),
            self.expected_generation,
            now,
        )?;
        if let Err(err) = check_submission_fence(&self.state, &plan, self.fence.as_ref()) {
            source::fail_intent_operation(
                &self.state,
                &current_op,
                frozen_dl_id,
                endpoint_fingerprint,
                "cancelled",
                err.to_string(),
                now,
            );
            return Err(err);
        }
        let (outcome, receipt) = submit_prepared_to_client(
            &self.state,
            &plan,
            &op,
            &final_view,
            subscribe_binding.as_ref(),
            snap.pending_replacement,
            current_op,
            prepared,
            frozen_dl_id,
            endpoint_fingerprint,
            ownership_tag,
            limits,
            now,
        )?;
        Ok(SubmitSyncReceipt {
            outcome,
            rollback_context: receipt,
            in_flight_guard: Some(op_in_flight),
            replayed: false,
            replayed_in_flight: false,
            replayed_retired: false,
            admit_receipt_json: self.admit_receipt_json.clone(),
        })
    }
}

/// Freeze the selected release and route before sending. Reconciliation may run
/// after the entire search round (and its in-memory candidates) has vanished.
fn submitting_pending_seed(
    plan: &FrozenDownloadPlan,
    current_op: &DownloadOperationRecord,
    frozen_dl_id: DownloaderId,
    info_hash: &str,
    pending_replacement: Option<store::PendingReplacementObservation>,
) -> Option<store::SubmittingPendingSeed> {
    use downloader::SubmissionPurpose::{Admit, Manual, Subscribe};

    let subscribe_id = plan.subscribe_id?;
    let (release_override, wanted_units) = match plan.purpose {
        Subscribe => {
            let parsed = release::parse(&plan.torrent.title);
            let selected = plan.release_override.as_ref().unwrap_or(&parsed);
            (
                (selected != &parsed).then(|| selected.clone()),
                crate::worker::covered_units(selected),
            )
        }
        Manual => {
            let units = plan
                .release_override
                .as_ref()
                .map(crate::http::downloaders::wanted_units_from_release)
                .unwrap_or_else(|| {
                    let parsed = release::parse(&plan.torrent.title);
                    crate::http::downloaders::wanted_units_from_release(&parsed)
                });
            (None, units)
        }
        Admit => (
            crate::admit::parse_admit_override_for_pending(
                current_op.admit_receipt_json.as_deref(),
            ),
            Vec::new(),
        ),
        _ => return None,
    };
    let manual_receipt = (plan.purpose == Manual)
        .then(|| parse_manual_receipt(current_op.admit_receipt_json.as_deref()))
        .flatten();
    let (score, torrent) = match manual_receipt {
        Some(r) => (r.score, r.torrent),
        None => (plan.score.unwrap_or(0), plan.torrent.clone()),
    };
    Some(store::SubmittingPendingSeed {
        subscribe_id,
        score,
        pending: store::PendingDownload {
            torrent,
            release_override,
            downloader_id: Some(frozen_dl_id),
            submitted_at: Some(0),
        },
        info_hash: (plan.purpose == Subscribe).then(|| info_hash.to_owned()),
        revive_rejected: plan.purpose != Subscribe,
        pending_replacement,
        wanted_units,
    })
}

#[allow(clippy::too_many_arguments)]
fn begin_non_boost_submission(
    state: &ApiState,
    plan: &FrozenDownloadPlan,
    current_op: &DownloadOperationRecord,
    prepared: &PreparedSubmissionPayload,
    frozen_dl_id: DownloaderId,
    resolved_endpoint: &Option<String>,
    submit_tags: Vec<String>,
    paused: bool,
    subscribe_binding: Option<&store::SubscribePolicyBinding>,
    pending_replacement: Option<store::PendingReplacementObservation>,
    now: i64,
) -> Result<DownloadOperationRecord, DownloadSubmitError> {
    let pending_seed = submitting_pending_seed(
        plan,
        current_op,
        frozen_dl_id,
        &prepared.info_hash,
        pending_replacement,
    );
    state
        .store
        .transition_download_operation_with_pending(
            &TransitionDownloadOperationInput {
                operation_id: current_op.operation_id.clone(),
                expected_revision: current_op.revision,
                next_state: DownloadOperationState::Submitting,
                downloader_id: Some(frozen_dl_id),
                endpoint_fingerprint: resolved_endpoint.clone(),
                session_id: None,
                task_instance_id: None,
                submit_tags: Some(submit_tags),
                requested_paused: Some(paused),
                info_hash: Some(prepared.info_hash.clone()),
                bytes_digest: prepared.bytes_digest.clone(),
                verified_bytes: prepared.verified_bytes,
                outcome_code: None,
                error_message: None,
                submitted_at: None,
                now_utc: now,
            },
            pending_seed.as_ref(),
            None,
        )
        .map_err(|error| {
            if matches!(error, store::StoreError::PendingAlreadyClaimed) {
                source::fail_intent_operation(
                    state,
                    current_op,
                    frozen_dl_id,
                    resolved_endpoint.clone(),
                    "already_pending",
                    "subscription download already pending".into(),
                    now,
                );
                if let Some(binding) = subscribe_binding
                    && let Err(error) = state.store.resolve_defer_for_confirmed_delivery(
                        binding,
                        &plan.torrent.enclosure,
                        &prepared.info_hash,
                        frozen_dl_id,
                        now,
                    )
                {
                    tracing::warn!(%error, subscribe_id = %binding.subscribe_id,
                        "failed to resolve defer for an already delivered subscription task");
                }
                DownloadSubmitError::AlreadyPending
            } else {
                map_store_error(error)
            }
        })
}

#[allow(clippy::too_many_arguments)]
fn submit_prepared_to_client(
    state: &ApiState,
    plan: &FrozenDownloadPlan,
    op: &DownloadOpContext,
    final_view: &DownloadPlanView,
    subscribe_binding: Option<&store::SubscribePolicyBinding>,
    pending_replacement: Option<store::PendingReplacementObservation>,
    current_op: DownloadOperationRecord,
    prepared: PreparedSubmissionPayload,
    frozen_dl_id: DownloaderId,
    endpoint_fingerprint: Option<String>,
    ownership_tag: String,
    limits: BoostLimits,
    now: i64,
) -> Result<(DownloadOutcome, Option<DeliveryRollbackContext>), DownloadSubmitError> {
    let client = source::validate_and_connect_pre_send_client(
        state,
        plan,
        &current_op,
        frozen_dl_id,
        &endpoint_fingerprint,
        now,
    )?;
    let resolved_endpoint = client.endpoint().or_else(|| endpoint_fingerprint.clone());
    let submit_tags = outcome::collect_submit_extra_tags(plan, final_view);
    let is_boost =
        plan.purpose == downloader::SubmissionPurpose::Boost || plan.budget_key.is_some();
    let current_op = if is_boost {
        match prepare_boost_reservation(
            state,
            client.as_ref(),
            plan,
            op,
            &current_op,
            &prepared,
            frozen_dl_id,
            resolved_endpoint.clone(),
            submit_tags,
            final_view,
            limits,
            now,
        )? {
            Ok(updated) => updated,
            Err(rejected) => return Ok((rejected, None)),
        }
    } else {
        begin_non_boost_submission(
            state,
            plan,
            &current_op,
            &prepared,
            frozen_dl_id,
            &resolved_endpoint,
            submit_tags,
            final_view.paused,
            subscribe_binding,
            pending_replacement,
            now,
        )?
    };
    let qbit_route = outcome::is_qbit_submission(&current_op);
    let existing_owned_rows: Vec<store::DownloadOwnershipRecord> = state
        .store
        .find_download_ownership_by_hash(frozen_dl_id, &prepared.info_hash)
        .ok()
        .unwrap_or_default()
        .into_iter()
        .filter(|r| {
            r.ownership_state == DownloadOwnershipState::Owned
                && r.ownership_tag != current_op.ownership_tag
                && (!qbit_route || outcome::qbit_reuse_matches_frozen_owner(&current_op, r))
                && (current_op.plugin_id.is_none() || r.plugin_id == current_op.plugin_id)
        })
        .collect();
    let existing_owned_tags: Vec<String> = existing_owned_rows
        .iter()
        .map(|r| r.ownership_tag.clone())
        .collect();
    let submit_opts = build_submit_options(
        plan,
        final_view,
        current_op.ownership_tag.clone(),
        existing_owned_tags,
    );
    let submit_res = client.submit_verified(&prepared.submit_payload, &submit_opts);
    let done_now = crate::job_loop::unix_now();

    let (outcome, creation_receipt) = settle_submit_result(
        state,
        client.as_ref(),
        plan,
        op,
        &current_op,
        prepared,
        frozen_dl_id,
        resolved_endpoint.clone(),
        ownership_tag,
        &existing_owned_rows,
        final_view.paused,
        submit_res,
        done_now,
    )?;
    let receipt = DeliveryRollbackContext::from_outcome(
        &outcome,
        client,
        frozen_dl_id,
        &current_op.ownership_tag,
        resolved_endpoint,
        creation_receipt,
    );
    Ok((outcome, receipt))
}

fn initial_plan_view(plan: &FrozenDownloadPlan, initial_dl_id: DownloaderId) -> DownloadPlanView {
    DownloadPlanView {
        downloader_id: initial_dl_id.to_string(),
        relative_directory: plan.save_path.clone(),
        category: plan.category.clone(),
        tags: plan.tags.clone(),
        paused: plan.paused,
        upload_limit: plan.upload_limit,
        download_limit: plan.download_limit,
        sequential: plan.sequential,
        first_last_piece: plan.first_last_piece,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn accept_intent_op(
    state: &ApiState,
    plan: &FrozenDownloadPlan,
    op: &DownloadOpContext,
    plugin_id_override: Option<String>,
    frozen_dl_id: DownloaderId,
    endpoint_fingerprint: &Option<String>,
    ownership_tag: &str,
    request_digest: String,
    admit_receipt_json: Option<&str>,
    now: i64,
) -> Result<
    (
        store::AcceptedDownloadOperation,
        Option<crate::management::InFlightDownloadOpGuard>,
    ),
    DownloadSubmitError,
> {
    let resolved_plugin_id = plugin_id_override.or_else(|| op.plugin_id.clone());
    let mut retry_after_op_id: Option<String> = None;
    loop {
        let provisional_in_flight = state.enter_download_op_in_flight(op.operation_id.to_string());
        let accepted = state
            .store
            .accept_or_retry_download_operation_after(
                &AcceptDownloadOperationInput {
                    operation_id: op.operation_id.to_string(),
                    idempotency_key: op.idempotency_key.clone(),
                    source_kind: purpose_label(plan.purpose).to_string(),
                    subscribe_id: plan.subscribe_id,
                    plugin_id: resolved_plugin_id.clone(),
                    subject: op.subject.clone(),
                    cause_id: op.cause_id.clone(),
                    site_id: Some(plan.torrent.site_id),
                    downloader_id: Some(frozen_dl_id),
                    endpoint_fingerprint: endpoint_fingerprint.clone(),
                    enclosure: plan.torrent.enclosure.clone(),
                    ownership_tag: ownership_tag.to_string(),
                    info_hash: None,
                    bytes_digest: None,
                    verified_bytes: None,
                    request_digest: request_digest.clone(),
                    now_utc: now,
                },
                retry_after_op_id.as_deref(),
                admit_receipt_json,
            )
            .map_err(map_store_error)?;
        if accepted.replayed {
            drop(provisional_in_flight);
            if let Some(error) = replay_source_unconfirmed(&accepted.operation) {
                return Err(error);
            }
            match resolve_replay_rollback_state(state, &accepted.operation) {
                Ok(ReplayRollbackResolution::RolledBack) => {
                    if retry_after_op_id.as_deref()
                        == Some(accepted.operation.operation_id.as_str())
                    {
                        return Err(DownloadSubmitError::Busy(
                            "download operation rollback state changed concurrently; retry".into(),
                        ));
                    }
                    retry_after_op_id = Some(accepted.operation.operation_id);
                    continue;
                }
                Ok(ReplayRollbackResolution::Active | ReplayRollbackResolution::Retired) => {
                    return Ok((accepted, None));
                }
                Ok(ReplayRollbackResolution::Rejected(message)) => {
                    return Err(DownloadSubmitError::Downloader(
                        downloader::DownloaderError::Message(message),
                    ));
                }
                Err(RollbackVerifyError::Retryable(msg)) => {
                    return Err(DownloadSubmitError::Busy(msg));
                }
                Err(RollbackVerifyError::Store(err)) => {
                    return Err(map_store_error(err));
                }
            }
        }
        return Ok((accepted, Some(provisional_in_flight)));
    }
}

impl subscribe::SyncDownloadSubmitter for ApiDownloadService {
    fn submit_sync(
        &self,
        plan: FrozenDownloadPlan,
        op: DownloadOpContext,
    ) -> Result<DownloadOutcome, DownloadSubmitError> {
        ApiDownloadService::submit_sync(self, plan, op)
    }
}

#[async_trait]
impl DownloadSubmitter for ApiDownloadService {
    async fn submit(
        &self,
        plan: FrozenDownloadPlan,
        op: DownloadOpContext,
    ) -> Result<DownloadOutcome, DownloadSubmitError> {
        let svc = self.clone();
        tokio::task::spawn_blocking(move || svc.submit_sync(plan, op))
            .await
            .map_err(|e| DownloadSubmitError::Storage(e.to_string()))?
    }
}

#[cfg(test)]
mod audit_round1_boost_tests;
#[cfg(test)]
mod audit_round1_tests;
