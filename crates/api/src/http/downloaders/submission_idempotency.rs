use axum::http::StatusCode;
use axum::response::Response;
use domain::{DownloaderId, Release};

use super::submission::{SubmissionDelivery, SubmitFailure, subscribe_config_changed};
use crate::http::err;

pub(super) struct ManualSubmitOutcome {
    pub(super) operation_id: Option<domain::PluginOperationId>,
    pub(super) dl_id: Option<DownloaderId>,
    pub(super) info_hash: Option<String>,
    pub(super) submitted_at: Option<i64>,
    pub(super) is_unknown: bool,
    pub(super) already_owned: bool,
    pub(super) receipt: Option<crate::download_service::DeliveryRollbackContext>,
    pub(super) manual_receipt: Option<crate::download_service::PersistedManualReceipt>,
}

pub(crate) fn wanted_units_from_release(parsed: &Release) -> Vec<(Option<u32>, Option<u32>)> {
    let units = parsed.covered_episodes();
    if units.is_empty() {
        vec![(parsed.season, parsed.episode)]
    } else {
        units
            .into_iter()
            .map(|(season, episode)| (Some(season), Some(episode)))
            .collect()
    }
}

fn map_store_error_response(error: store::StoreError) -> Response {
    match error {
        store::StoreError::WriteBusy
        | store::StoreError::ReadBusy
        | store::StoreError::ReadDeadline => crate::http::store_wait::busy_response(),
        other => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "store.error",
            &other.to_string(),
        ),
    }
}

impl SubmissionDelivery {
    pub(super) fn build_manual_plan_and_ctx(
        &self,
        score: i32,
    ) -> Result<
        (
            downloader::FrozenDownloadPlan,
            downloader::DownloadOpContext,
        ),
        SubmitFailure,
    > {
        let source = if self.torrent.site_id.as_uuid().is_nil() {
            downloader::TorrentSource::from_url(&self.torrent.enclosure)
        } else {
            downloader::TorrentSource::from_site_enclosure(&self.torrent.enclosure)
        }
        .map_err(|e| {
            SubmitFailure::Downloader(downloader::DownloaderError::Message(e.to_string()))
        })?;
        let op_id = domain::PluginOperationId::new();
        let mut plan = downloader::FrozenDownloadPlan {
            torrent: self.torrent.clone(),
            source,
            purpose: downloader::SubmissionPurpose::Manual,
            downloader_id: self.downloader_id.filter(|_| self.pin_downloader),
            frozen_endpoint: None,
            subscribe_id: self.subscribe.as_ref().map(|s| s.id),
            subscribe_generation: None,
            policy_revision: None,
            media_id: self.subscribe.as_ref().map(|s| s.media_id),
            score: Some(score),
            release_override: Some(self.parsed.clone()),
            force: self.force,
            save_path: self.save_path.clone(),
            category: None,
            tags: self
                .subscribe
                .as_ref()
                .map(|s| vec![format!("cm-sub:{}", s.id)])
                .unwrap_or_default(),
            paused: false,
            upload_limit: None,
            download_limit: None,
            sequential: false,
            first_last_piece: false,
            budget_key: None,
            plan_digest: None,
        };
        plan.plan_digest = Some(crate::download_service::compute_manual_request_digest(
            &plan,
            self.explicit_downloader_id,
            self.raw_save_path.as_deref(),
            self.auto_route,
        ));
        let idempotency_key = match self.http_idem_key.as_deref() {
            Some(k) => format!("manual-http:{k}"),
            None => format!("manual:{op_id}"),
        };
        let subject = self.user_id.map_or_else(
            || {
                self.subscribe
                    .as_ref()
                    .map_or_else(|| "manual".to_string(), |s| format!("user:{}", s.user_id))
            },
            |u| format!("user:{u}"),
        );
        let op_ctx = downloader::DownloadOpContext {
            operation_id: op_id,
            cause_id: format!("manual:{op_id}"),
            subject,
            idempotency_key,
            plugin_id: None,
            generation: None,
            config_revision: None,
            dry_run: false,
        };
        Ok((plan, op_ctx))
    }

    fn rollback_untracked_delivery(
        &self,
        receipt: Option<&crate::download_service::DeliveryRollbackContext>,
        operation_id: Option<domain::PluginOperationId>,
        dl_id: Option<DownloaderId>,
        info_hash: Option<&str>,
    ) {
        crate::download_service::rollback_untracked_delivery(
            &self.state,
            receipt,
            operation_id,
            dl_id,
            &self.torrent,
            info_hash,
            "manual_submit",
        );
    }

    pub(super) fn replay_http_manual_if_present(
        &self,
    ) -> Result<Option<Option<DownloaderId>>, SubmitFailure> {
        if self.http_idem_key.is_none() {
            return Ok(None);
        }
        let score = self.subscribe_score();
        let (plan, op_ctx) = self.build_manual_plan_and_ctx(score)?;
        let expected_digest = crate::download_service::compute_request_digest(&plan);
        let row = match self
            .state
            .store
            .get_download_operation_by_idempotency(&op_ctx.subject, &op_ctx.idempotency_key)
        {
            Ok(Some(row)) => row,
            Ok(None) => return Ok(None),
            Err(
                store::StoreError::WriteBusy
                | store::StoreError::ReadBusy
                | store::StoreError::ReadDeadline,
            ) => {
                return Err(SubmitFailure::Response(
                    crate::http::store_wait::busy_response(),
                ));
            }
            Err(error) => {
                return Err(SubmitFailure::Response(err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "store.error",
                    &error.to_string(),
                )));
            }
        };
        if row.request_digest != expected_digest {
            return Err(SubmitFailure::Downloader(
                downloader::DownloaderError::Message(
                    "persistence error: idempotency key reused for a different plugin request"
                        .to_string(),
                ),
            ));
        }
        let (existing, retired) =
            match crate::download_service::resolve_replay_rollback_state(&self.state, &row) {
                Ok(crate::download_service::ReplayRollbackResolution::RolledBack) => {
                    return Ok(None);
                }
                Ok(crate::download_service::ReplayRollbackResolution::Active) => (row, false),
                Ok(crate::download_service::ReplayRollbackResolution::Retired) => (row, true),
                Ok(crate::download_service::ReplayRollbackResolution::Rejected(message)) => {
                    return Err(SubmitFailure::Downloader(
                        downloader::DownloaderError::Message(message),
                    ));
                }
                Err(crate::download_service::RollbackVerifyError::Retryable(msg)) => {
                    return Err(SubmitFailure::Response(err(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "downloader.unavailable",
                        &msg,
                    )));
                }
                Err(crate::download_service::RollbackVerifyError::Store(
                    store::StoreError::WriteBusy
                    | store::StoreError::ReadBusy
                    | store::StoreError::ReadDeadline,
                )) => {
                    return Err(SubmitFailure::Response(
                        crate::http::store_wait::busy_response(),
                    ));
                }
                Err(crate::download_service::RollbackVerifyError::Store(error)) => {
                    return Err(SubmitFailure::Response(err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "store.error",
                        &error.to_string(),
                    )));
                }
            };
        if matches!(
            existing.state,
            store::DownloadOperationState::Intent
                | store::DownloadOperationState::Reserved
                | store::DownloadOperationState::Submitting
        ) {
            return Ok(Some(existing.downloader_id.or(self.downloader_id)));
        }
        let Some(outcome) = crate::download_service::replay_outcome(&existing) else {
            return Ok(None);
        };
        let manual_receipt =
            crate::download_service::parse_manual_receipt(existing.admit_receipt_json.as_deref());
        self.apply_replayed_outcome(outcome, existing.submitted_at, manual_receipt, retired)
            .map(Some)
    }

    fn apply_replayed_outcome(
        &self,
        outcome: downloader::DownloadOutcome,
        submitted_at: Option<i64>,
        manual_receipt: Option<crate::download_service::PersistedManualReceipt>,
        retired: bool,
    ) -> Result<Option<DownloaderId>, SubmitFailure> {
        match outcome {
            downloader::DownloadOutcome::Submitted {
                operation_id,
                downloader_id,
                info_hash,
                already_owned,
                ..
            } => {
                let dl_id = downloader_id.or(self.downloader_id);
                if !retired {
                    self.ensure_replayed_pending(
                        ManualSubmitOutcome {
                            operation_id: Some(operation_id),
                            dl_id,
                            info_hash,
                            submitted_at,
                            is_unknown: false,
                            already_owned,
                            receipt: None,
                            manual_receipt,
                        },
                        false,
                    )?;
                }
                Ok(dl_id)
            }
            downloader::DownloadOutcome::Unknown {
                operation_id,
                downloader_id,
                ..
            } => {
                let dl_id = downloader_id.or(self.downloader_id);
                self.ensure_replayed_pending(
                    ManualSubmitOutcome {
                        operation_id: Some(operation_id),
                        dl_id,
                        info_hash: None,
                        submitted_at: None,
                        is_unknown: true,
                        already_owned: false,
                        receipt: None,
                        manual_receipt,
                    },
                    true,
                )?;
                Ok(dl_id)
            }
            downloader::DownloadOutcome::Rejected { reason, .. } => {
                let msg = self.sanitize_submit_reason(&reason);
                Err(SubmitFailure::Downloader(
                    downloader::DownloaderError::Message(msg),
                ))
            }
            downloader::DownloadOutcome::Deferred { reason, .. } => {
                let msg = self.sanitize_submit_reason(&reason);
                Err(SubmitFailure::Response(err(
                    StatusCode::CONFLICT,
                    "plugin.deferred",
                    &msg,
                )))
            }
        }
    }

    fn ensure_replayed_pending(
        &self,
        info: ManualSubmitOutcome,
        allow_zero_ts: bool,
    ) -> Result<(), SubmitFailure> {
        let Some(sub) = &self.subscribe else {
            return Ok(());
        };
        if let Some(media) = &self.subscribe_media
            && !subscribe::candidate_matches_subscribe(sub, media, &self.parsed)
        {
            return Ok(());
        }
        if self.state.subscribe_is_deleting(sub.id) {
            return Err(super::submission::deleting_subscribe_failure());
        }
        crate::admit::ensure_subscribe_library_available(&self.state, sub)
            .map_err(SubmitFailure::Response)?;
        let (score, torrent) = match info.manual_receipt {
            Some(r) => (r.score, r.torrent),
            None => (self.subscribe_score(), self.torrent.clone()),
        };
        let op_id_str = info.operation_id.map(|id| id.to_string());
        let effective_ts = info
            .submitted_at
            .filter(|&ts| ts > 0)
            .unwrap_or_else(crate::job_loop::unix_now);
        let pending = crate::store::PendingDownload {
            torrent,
            release_override: None,
            downloader_id: info.dl_id,
            submitted_at: Some(if allow_zero_ts { 0 } else { effective_ts }),
        };
        let persisted = crate::http::store_wait::with_foreground_store(&self.state, |store| {
            store.ensure_replayed_pending_submission(&store::ReplayedPendingInput {
                subscribe_id: sub.id,
                score,
                pending: &pending,
                info_hash: info.info_hash.as_deref(),
                operation_id: op_id_str.as_deref(),
                is_unknown: allow_zero_ts,
                submitted_at: effective_ts,
            })
        });
        match persisted {
            Ok(Ok(store::ReplayedPendingOutcome::StaleOperation)) => {
                Err(SubmitFailure::Response(err(
                    StatusCode::CONFLICT,
                    "download.operation_state_changed",
                    "下载操作状态已变更，请重试",
                )))
            }
            Ok(Ok(_)) => Ok(()),
            Ok(Err(error)) => Err(SubmitFailure::Response(map_store_error_response(error))),
            Err(response) => Err(SubmitFailure::Response(response)),
        }
    }

    fn guard_subscribe_post_submit(
        &self,
        sub: &domain::Subscribe,
    ) -> Result<domain::Subscribe, Response> {
        if self.state.subscribe_is_deleting(sub.id) {
            return Err(err(
                StatusCode::CONFLICT,
                "subscription.deleting",
                "订阅正在删除",
            ));
        }
        let current = match self.state.store.get_subscribe(sub.id) {
            Ok(Some(current)) => current,
            Ok(None) => {
                return Err(err(
                    StatusCode::CONFLICT,
                    "subscription.deleting",
                    "订阅正在删除",
                ));
            }
            Err(
                store::StoreError::WriteBusy
                | store::StoreError::ReadBusy
                | store::StoreError::ReadDeadline,
            ) => {
                return Err(crate::http::store_wait::busy_response());
            }
            Err(error) => {
                return Err(err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "store.error",
                    &error.to_string(),
                ));
            }
        };
        if subscribe_config_changed(&current, sub) {
            return Err(err(
                StatusCode::CONFLICT,
                "subscription.changed",
                "订阅配置已变更，请刷新后重试",
            ));
        }
        crate::admit::ensure_subscribe_library_available(&self.state, &current)?;
        Ok(current)
    }

    pub(super) fn classify_cancelled_submit(&self) -> SubmitFailure {
        let Some(sub) = self.subscribe.as_ref() else {
            return SubmitFailure::Response(err(
                StatusCode::CONFLICT,
                "library.unavailable",
                "目标媒体库不可写入",
            ));
        };
        let guard = self.state.subscribe_guard(sub.id);
        let _held = guard.lock();
        match self.guard_subscribe_post_submit(sub) {
            Err(response) => SubmitFailure::Response(response),
            Ok(current) if current.tracking_state == "paused" && sub.tracking_state == "paused" => {
                SubmitFailure::Response(err(
                    StatusCode::CONFLICT,
                    "subscription.paused",
                    "订阅已暂停，无法运行",
                ))
            }
            Ok(current) if &current != sub => SubmitFailure::Response(err(
                StatusCode::CONFLICT,
                "subscription.changed",
                "订阅配置已变更，请刷新后重试",
            )),
            Ok(_) => SubmitFailure::Response(err(
                StatusCode::CONFLICT,
                "library.unavailable",
                "目标媒体库不可写入",
            )),
        }
    }

    pub(super) fn persist_or_rollback_pending(
        &self,
        info: ManualSubmitOutcome,
        score: i32,
        replayed: bool,
    ) -> Result<(), SubmitFailure> {
        let Some(sub) = &self.subscribe else {
            return Ok(());
        };
        let guard = self.state.subscribe_guard(sub.id);
        let held = guard.lock();
        if let Err(response) = self.guard_subscribe_post_submit(sub) {
            if let Some(op_id) = info.operation_id {
                let _ = self.state.store.delete_pending_for_operation(
                    sub.id,
                    &self.torrent.enclosure,
                    &op_id.to_string(),
                );
            }
            drop(held);
            if !info.already_owned && !info.is_unknown {
                self.rollback_untracked_delivery(
                    info.receipt.as_ref(),
                    info.operation_id,
                    info.dl_id,
                    info.info_hash.as_deref(),
                );
            }
            return Err(SubmitFailure::Response(response));
        }
        if !replayed {
            // Submitting already granted this delivery its slot and settlement
            // projected the exact operation. A newer operation may legally
            // hold it now; never repair a fresh result by enclosure.
            if let Some(op_id) = info.operation_id {
                crate::http::store_wait::with_foreground_store(&self.state, |store| {
                    store.clear_operation_rollback_snapshots(&op_id.to_string())
                })
                .map_err(SubmitFailure::Response)?
                .map_err(|error| SubmitFailure::Response(map_store_error_response(error)))?;
            }
            return Ok(());
        }
        let now = crate::job_loop::unix_now();
        let op_id_str = info.operation_id.map(|id| id.to_string());
        let (effective_score, torrent) = match info.manual_receipt {
            Some(r) => (r.score, r.torrent),
            None => (score, self.torrent.clone()),
        };
        let pending = crate::store::PendingDownload {
            torrent,
            release_override: None,
            downloader_id: info.dl_id,
            submitted_at: Some(if info.is_unknown { 0 } else { now }),
        };
        let persisted = crate::http::store_wait::with_foreground_store(&self.state, |store| {
            let outcome =
                store.ensure_replayed_pending_submission(&store::ReplayedPendingInput {
                    subscribe_id: sub.id,
                    score: effective_score,
                    pending: &pending,
                    info_hash: info.info_hash.as_deref(),
                    operation_id: op_id_str.as_deref(),
                    is_unknown: info.is_unknown,
                    submitted_at: now,
                })?;
            if outcome == store::ReplayedPendingOutcome::StaleOperation {
                return Ok::<_, store::StoreError>(outcome);
            }
            if let Some(op_id) = op_id_str.as_deref() {
                store.clear_operation_rollback_snapshots(op_id)?;
            }
            Ok(outcome)
        });
        let persist_err = match persisted {
            Ok(Ok(store::ReplayedPendingOutcome::StaleOperation)) => Some(err(
                StatusCode::CONFLICT,
                "download.operation_state_changed",
                "下载操作状态已变更，请重试",
            )),
            Ok(Ok(_)) => None,
            Ok(Err(error)) => {
                tracing::error!(%error, subscribe_id = %sub.id, torrent = %self.torrent.title, "保存已提交的种子失败");
                Some(map_store_error_response(error))
            }
            Err(response) => Some(response),
        };
        if let Some(response) = persist_err {
            drop(held);
            if !info.already_owned && !info.is_unknown {
                self.rollback_untracked_delivery(
                    info.receipt.as_ref(),
                    info.operation_id,
                    info.dl_id,
                    info.info_hash.as_deref(),
                );
                if let Some(op_id) = info.operation_id {
                    let _ = self.state.store.delete_pending_for_operation(
                        sub.id,
                        &self.torrent.enclosure,
                        &op_id.to_string(),
                    );
                }
            }
            return Err(SubmitFailure::Response(response));
        }
        Ok(())
    }
}
