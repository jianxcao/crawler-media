//! Due retry admission, plan reconciliation, and finite invalid-plan termination.
use std::sync::atomic::Ordering;

use super::super::analysis;
use super::store_admission;
use super::{ProbeManager, ProbeUnit, policy};

impl ProbeManager {
    #[allow(clippy::too_many_arguments)]
    pub(in crate::probe_manager) fn handoff_retry_siblings(
        &self,
        row: &domain::FileCoverage,
        stage: &store::ProbeStageState,
        lease_until_ms: i64,
        now_ms: i64,
        need: policy::ProbeNeed,
        selected_audio: Option<u32>,
        disposition: store_admission::RetryDisposition,
    ) -> Result<ExhaustedHandoff, store::StoreError> {
        let Some(claim_token) = stage.dispatch_claim_token.as_deref() else {
            return Ok(ExhaustedHandoff::Skipped);
        };
        if disposition == store_admission::RetryDisposition::Continue || !need.metadata_valid {
            return Ok(ExhaustedHandoff::NoWork);
        }
        if need.sampling_config_read_failed {
            return Ok(ExhaustedHandoff::Skipped);
        }
        let Some(kind) = analysis::stage_segment_kind(stage.key.stage) else {
            return Ok(ExhaustedHandoff::NoWork);
        };
        let plan_json = match self.prepare_sibling_handoff_plan(
            row,
            stage,
            kind,
            lease_until_ms,
            claim_token,
            now_ms,
            &need,
            disposition,
        )? {
            SiblingPlanPrep::Ready(plan_json) => plan_json,
            SiblingPlanPrep::NoWork => return Ok(ExhaustedHandoff::NoWork),
            SiblingPlanPrep::Terminated => return Ok(ExhaustedHandoff::Terminated),
        };
        self.enqueue_handoff_plan(
            row,
            stage,
            lease_until_ms,
            claim_token,
            need,
            selected_audio,
            disposition,
            plan_json,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn enqueue_handoff_plan(
        &self,
        row: &domain::FileCoverage,
        stage: &store::ProbeStageState,
        lease_until_ms: i64,
        claim_token: &str,
        need: policy::ProbeNeed,
        selected_audio: Option<u32>,
        disposition: store_admission::RetryDisposition,
        plan_json: Option<String>,
        retry_failure_reason: Option<&str>,
    ) -> Result<ExhaustedHandoff, store::StoreError> {
        if need.sampling_config_read_failed {
            return Ok(ExhaustedHandoff::Skipped);
        }
        if self.queue_paused_for_need(need.metadata_valid) {
            return Ok(ExhaustedHandoff::Skipped);
        }
        match need.retry {
            policy::ProbeRequestResult::Complete => {}
            policy::ProbeRequestResult::Disabled | policy::ProbeRequestResult::AlreadyRunning => {
                return Ok(ExhaustedHandoff::Skipped);
            }
            policy::ProbeRequestResult::Waiting { .. }
            | policy::ProbeRequestResult::Exhausted
            | policy::ProbeRequestResult::Cancelled
            | policy::ProbeRequestResult::Queued { .. } => return Ok(ExhaustedHandoff::NoWork),
        }
        let origin_job_id = stage
            .retry_target
            .as_ref()
            .and_then(|target| target.origin_job_id.as_deref());
        let unit = ProbeUnit {
            row: row.clone(),
            kind: need.kind,
            force_fingerprint: need.fingerprint_enabled,
            reuse_fingerprint_cache: true,
            overwrite_markers: false,
            reuse_media_info_cache: true,
            marker_refresh_id: None,
            job_id: None,
        };
        let covered_evidence = (disposition == store_admission::RetryDisposition::RetireCovered)
            .then(|| store::CoveredStageEvidence {
                file_revision: row.file.version.revision,
                source_version: row.file.version.source_version.clone(),
                media_duration_ms: need.media_duration_ms,
            });
        let guards = store_admission::AdmissionGuards {
            retry_lease: Some(store_admission::RetryLeaseGuard {
                key: &stage.key,
                lease_until_ms,
                retry_fingerprint: stage.retry_fingerprint,
                claim_token,
            }),
            reconciled_target: None,
            retry_disposition: disposition,
            covered_evidence: covered_evidence.as_ref(),
            retry_failure_reason,
            sampling_plan_json: plan_json.as_deref(),
            origin_job_id,
            selected_audio_index: selected_audio,
            ..Default::default()
        };
        let res = self.enqueue_assessed_fingerprint(unit, need, false, true, guards)?;
        if disposition == store_admission::RetryDisposition::RetireCovered
            && let Some(evidence) = covered_evidence.as_ref()
            && matches!(res, policy::ProbeRequestResult::AlreadyRunning)
        {
            let _ = self.store.library_write(|db| {
                db.with_write_tx(store::StoreError::from, |db| {
                    if !db.covered_evidence_still_current(&stage.key.ledger_id, evidence)? {
                        let _ = db.finish_due_probe_stage_claim(
                            &stage.key,
                            lease_until_ms,
                            stage.retry_fingerprint,
                            claim_token,
                            false,
                        )?;
                    }
                    Ok(())
                })
            });
            return Ok(ExhaustedHandoff::Skipped);
        }
        match res {
            policy::ProbeRequestResult::Queued { job_id } => {
                Ok(ExhaustedHandoff::Queued { job_id })
            }
            policy::ProbeRequestResult::Disabled | policy::ProbeRequestResult::AlreadyRunning => {
                Ok(ExhaustedHandoff::Skipped)
            }
            _ => Ok(ExhaustedHandoff::NoWork),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_sibling_handoff_plan(
        &self,
        row: &domain::FileCoverage,
        stage: &store::ProbeStageState,
        kind: marker::SegmentKind,
        lease_until_ms: i64,
        claim_token: &str,
        now_ms: i64,
        need: &policy::ProbeNeed,
        disposition: store_admission::RetryDisposition,
    ) -> Result<SiblingPlanPrep, store::StoreError> {
        let adaptive_target = stage
            .retry_target
            .as_ref()
            .filter(|t| t.sampling_mode == "adaptive");
        let Some(target) = adaptive_target else {
            if disposition != store_admission::RetryDisposition::RetireCovered
                || need.sampling_mode != "full_window"
            {
                return Ok(SiblingPlanPrep::NoWork);
            }
            return Ok(
                if has_runnable_full_window_sibling(&self.store, stage, need)? {
                    SiblingPlanPrep::Ready(None)
                } else {
                    SiblingPlanPrep::NoWork
                },
            );
        };
        let mut reconciled = match analysis::reconcile_plan_for_duration(
            &self.store,
            row,
            &target.sampling_plan_json,
            need.media_duration_ms,
            target.origin_job_id.as_deref(),
        ) {
            Ok(reconciled) => reconciled,
            Err(error @ (store::StoreError::Json(_) | store::StoreError::Invalid(_))) => {
                let reason = format!("invalid_capture_plan: {error}");
                tracing::error!(
                    %error,
                    ledger_id = %stage.key.ledger_id,
                    stage = stage.key.stage.as_str(),
                    "持久重试采集计划无效，终止该阶段"
                );
                self.store.library_write(|db| {
                    db.fail_leased_due_probe_stage(
                        &stage.key,
                        lease_until_ms,
                        stage.retry_fingerprint,
                        claim_token,
                        "invalid_capture_plan",
                        &reason,
                        now_ms,
                    )
                })?;
                return Ok(SiblingPlanPrep::Terminated);
            }
            Err(error) => return Err(error),
        };
        let has_work = match disposition {
            store_admission::RetryDisposition::FailExhausted => {
                finish_exhausted_kind(&mut reconciled.plan, kind)
            }
            store_admission::RetryDisposition::RetireCovered
            | store_admission::RetryDisposition::FailOutsideDuration => {
                has_runnable_adaptive_sibling(&self.store, stage, &reconciled.plan, kind, need)?
            }
            store_admission::RetryDisposition::Continue => false,
        };
        if !has_work {
            return Ok(SiblingPlanPrep::NoWork);
        }
        Ok(SiblingPlanPrep::Ready(Some(serde_json::to_string(
            &reconciled.plan,
        )?)))
    }

    pub(in crate::probe_manager) fn request_due_retry_probe(
        &self,
        row: &domain::FileCoverage,
        stage: &store::ProbeStageState,
        lease_until_ms: i64,
        now_ms: i64,
        need: policy::ProbeNeed,
        selected_audio: Option<u32>,
    ) -> Result<policy::ProbeRequestResult, store::StoreError> {
        let Some(claim_token) = stage.dispatch_claim_token.as_deref() else {
            return Ok(policy::ProbeRequestResult::Disabled);
        };
        self.assessments.fetch_add(1, Ordering::SeqCst);
        let origin = policy::ProbeRequestOrigin::BackgroundRetry;
        if stage.key.stage == store::ProbeStage::Outro
            && need.metadata_valid
            && !crate::fingerprint_job::outro_expected(
                need.media_duration_ms,
                need.sample_duration_secs,
            )
        {
            return Ok(policy::ProbeRequestResult::Complete);
        }
        let (reconciled_plan_json, reconciled_target) = match self.prepare_retry_sampling_plan(
            row,
            stage,
            &need,
            lease_until_ms,
            claim_token,
            now_ms,
        )? {
            RetryPlanPrep::Ready { plan_json, target } => (plan_json, target),
            RetryPlanPrep::OutsideDuration { plan, reason } => {
                return self.finish_reconciled_terminal_stage(
                    row,
                    stage,
                    lease_until_ms,
                    claim_token,
                    now_ms,
                    need,
                    selected_audio,
                    *plan,
                    &reason,
                    "window_outside_duration",
                    store_admission::RetryDisposition::FailOutsideDuration,
                );
            }
            RetryPlanPrep::BudgetExhausted { plan, reason } => {
                return self.finish_reconciled_terminal_stage(
                    row,
                    stage,
                    lease_until_ms,
                    claim_token,
                    now_ms,
                    need,
                    selected_audio,
                    *plan,
                    &reason,
                    "sampling_limit",
                    store_admission::RetryDisposition::FailExhausted,
                );
            }
            RetryPlanPrep::Terminated => return Ok(policy::ProbeRequestResult::Exhausted),
        };
        let origin_job_id = stage
            .retry_target
            .as_ref()
            .and_then(|target| target.origin_job_id.as_deref());
        self.request_assessed_probe(
            row,
            origin,
            now_ms,
            need,
            Some(store_admission::RetryLeaseGuard {
                key: &stage.key,
                lease_until_ms,
                retry_fingerprint: stage.retry_fingerprint,
                claim_token,
            }),
            reconciled_target.as_ref(),
            None,
            reconciled_plan_json.as_deref(),
            origin_job_id,
            selected_audio,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_reconciled_terminal_stage(
        &self,
        row: &domain::FileCoverage,
        stage: &store::ProbeStageState,
        lease_until_ms: i64,
        claim_token: &str,
        now_ms: i64,
        need: policy::ProbeNeed,
        selected_audio: Option<u32>,
        mut plan: analysis::CapturePlan,
        reason: &str,
        error_kind: &'static str,
        disposition: store_admission::RetryDisposition,
    ) -> Result<policy::ProbeRequestResult, store::StoreError> {
        if need.sampling_config_read_failed || self.queue_paused_for_need(need.metadata_valid) {
            return Ok(policy::ProbeRequestResult::Disabled);
        }
        let has_sibling = match analysis::stage_segment_kind(stage.key.stage) {
            Some(kind) => {
                if disposition == store_admission::RetryDisposition::FailExhausted {
                    finish_exhausted_kind(&mut plan, kind);
                }
                has_runnable_adaptive_sibling(&self.store, stage, &plan, kind, &need)?
            }
            None => false,
        };
        if has_sibling {
            let plan_json = serde_json::to_string(&plan)?;
            match self.enqueue_handoff_plan(
                row,
                stage,
                lease_until_ms,
                claim_token,
                need,
                selected_audio,
                disposition,
                Some(plan_json),
                Some(reason),
            )? {
                ExhaustedHandoff::Queued { job_id } => {
                    tracing::info!(
                        job_id,
                        ledger_id = %stage.key.ledger_id,
                        stage = stage.key.stage.as_str(),
                        error_kind,
                        reason,
                        "校正时长后终结当前阶段并交接剩余自适应窗口"
                    );
                    return Ok(policy::ProbeRequestResult::Queued { job_id });
                }
                ExhaustedHandoff::Terminated => {
                    return Ok(policy::ProbeRequestResult::Exhausted);
                }
                ExhaustedHandoff::Skipped => {
                    return Ok(policy::ProbeRequestResult::Disabled);
                }
                ExhaustedHandoff::NoWork => {}
            }
        }
        if lease_until_ms <= now_ms {
            return Ok(policy::ProbeRequestResult::Disabled);
        }
        tracing::info!(
            ledger_id = %stage.key.ledger_id,
            stage = stage.key.stage.as_str(),
            error_kind,
            reason,
            "校正时长后待重试窗口已无有效范围，终止该阶段"
        );
        let terminated = self.store.library_write(|db| {
            db.fail_leased_due_probe_stage(
                &stage.key,
                lease_until_ms,
                stage.retry_fingerprint,
                claim_token,
                error_kind,
                reason,
                now_ms,
            )
        })?;
        Ok(if terminated {
            policy::ProbeRequestResult::Exhausted
        } else {
            policy::ProbeRequestResult::Disabled
        })
    }

    fn prepare_retry_sampling_plan(
        &self,
        row: &domain::FileCoverage,
        stage: &store::ProbeStageState,
        need: &policy::ProbeNeed,
        lease_until_ms: i64,
        claim_token: &str,
        now_ms: i64,
    ) -> Result<RetryPlanPrep, store::StoreError> {
        let Some(target) = stage.retry_target.as_ref() else {
            return Ok(RetryPlanPrep::Ready {
                plan_json: None,
                target: None,
            });
        };
        if !need.metadata_valid {
            return Ok(RetryPlanPrep::Ready {
                plan_json: Some(target.sampling_plan_json.clone()),
                target: None,
            });
        }
        match analysis::reconcile_plan_for_duration(
            &self.store,
            row,
            &target.sampling_plan_json,
            need.media_duration_ms,
            target.origin_job_id.as_deref(),
        ) {
            Ok(reconciled) if reconciled.changed => {
                let encoded = serde_json::to_string(&reconciled.plan)?;
                let Some(next_target) = analysis::reconciled_retry_target(
                    target,
                    stage.key.stage,
                    &reconciled.plan,
                    &encoded,
                ) else {
                    let kind = analysis::stage_segment_kind(stage.key.stage);
                    let reason = kind
                        .and_then(|k| reconciled.plan.searches.iter().find(|s| s.kind == k))
                        .and_then(|s| s.terminal_reason.as_deref())
                        .unwrap_or("window_outside_duration")
                        .to_owned();
                    return Ok(if analysis::is_budget_sampling_limit_reason(&reason) {
                        RetryPlanPrep::BudgetExhausted {
                            plan: Box::new(reconciled.plan),
                            reason,
                        }
                    } else {
                        RetryPlanPrep::OutsideDuration {
                            plan: Box::new(reconciled.plan),
                            reason,
                        }
                    });
                };
                Ok(RetryPlanPrep::Ready {
                    plan_json: Some(encoded),
                    target: Some(next_target),
                })
            }
            Ok(_) => Ok(RetryPlanPrep::Ready {
                plan_json: Some(target.sampling_plan_json.clone()),
                target: None,
            }),
            Err(error @ (store::StoreError::Json(_) | store::StoreError::Invalid(_))) => {
                let reason = format!("invalid_capture_plan: {error}");
                tracing::error!(
                    %error,
                    ledger_id = %stage.key.ledger_id,
                    stage = stage.key.stage.as_str(),
                    "持久重试采集计划无效，终止该阶段"
                );
                self.store.library_write(|db| {
                    db.fail_leased_due_probe_stage(
                        &stage.key,
                        lease_until_ms,
                        stage.retry_fingerprint,
                        claim_token,
                        "invalid_capture_plan",
                        &reason,
                        now_ms,
                    )
                })?;
                Ok(RetryPlanPrep::Terminated)
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn queue_paused_for_need(&self, metadata_valid: bool) -> bool {
        if metadata_valid {
            self.fingerprint_dispatch_paused()
        } else {
            self.background_is_paused()
        }
    }

    pub(super) fn handle_already_running_probe(
        &self,
        row: &domain::FileCoverage,
        origin: policy::ProbeRequestOrigin,
        need: &policy::ProbeNeed,
        allow_when_paused: bool,
    ) -> Result<policy::ProbeRequestResult, store::StoreError> {
        if allow_when_paused && (self.background_is_paused() || self.fingerprint_dispatch_paused())
        {
            let promoted = self.promote_queued_unit(row, false)?;
            if !matches!(promoted, policy::ProbeRequestResult::AlreadyRunning) {
                return Ok(promoted);
            }
        }
        if !need.metadata_valid
            && self.fingerprint_dispatch_paused()
            && (allow_when_paused || !self.background_is_paused())
            && let Some(job_id) = self.try_supersede_paused_auto_fingerprint_for_metadata(
                row,
                need.kind,
                &need.source_version,
                origin,
                "superseded_by_metadata_probe",
            )?
        {
            return Ok(policy::ProbeRequestResult::Queued { job_id });
        }
        Ok(policy::ProbeRequestResult::AlreadyRunning)
    }

    pub(super) fn enqueue_assessed_fingerprint(
        &self,
        unit: ProbeUnit,
        need: policy::ProbeNeed,
        allow_when_paused: bool,
        due_retry: bool,
        guards: store_admission::AdmissionGuards<'_>,
    ) -> Result<policy::ProbeRequestResult, store::StoreError> {
        Ok(
            match self
                .try_enqueue_direct_fingerprint_outcome(
                    unit,
                    need.media_duration_ms,
                    need.source_version,
                    need.sample_duration_secs,
                    allow_when_paused,
                    due_retry,
                    guards,
                )?
                .0
            {
                Some(job_id) => policy::ProbeRequestResult::Queued { job_id },
                None => policy::ProbeRequestResult::AlreadyRunning,
            },
        )
    }

    pub(super) fn enqueue_assessed_metadata(
        &self,
        unit: ProbeUnit,
        now_ms: i64,
        need: &policy::ProbeNeed,
        allow_when_paused: bool,
        due_retry: bool,
        guards: store_admission::AdmissionGuards<'_>,
    ) -> Result<policy::ProbeRequestResult, store::StoreError> {
        let ledger_id = unit.row.file.file_id.to_string();
        if due_retry {
            self.last_failure.lock().remove(&ledger_id);
        } else if !allow_when_paused
            && let Some(next_retry_at_ms) = self.failure_backoff_until_ms(&ledger_id, now_ms)
        {
            return Ok(policy::ProbeRequestResult::Waiting { next_retry_at_ms });
        }
        Ok(
            match self.try_enqueue_inner(
                unit,
                allow_when_paused,
                "media_probe",
                (Some(&need.source_version), due_retry),
                false,
                guards,
            )? {
                Some(job_id) => policy::ProbeRequestResult::Queued { job_id },
                None => policy::ProbeRequestResult::AlreadyRunning,
            },
        )
    }
}

fn finish_exhausted_kind(plan: &mut analysis::CapturePlan, kind: marker::SegmentKind) -> bool {
    let Some(search) = plan.searches.iter_mut().find(|s| s.kind == kind) else {
        return false;
    };
    search.pending = None;
    search.pending_phase = None;
    search.terminal_reason = Some("sampling_limit: retry budget exhausted".into());
    plan.searches.iter().any(|s| {
        s.kind != kind
            && s.pending.is_some()
            && s.terminal_reason.is_none()
            && !s.deferred_for_siblings
    })
}

fn sibling_has_independent_retry(
    store: &store::Store,
    key: &store::ProbeStageKey,
) -> Result<bool, store::StoreError> {
    let Some(state) = store.get_probe_stage(key)? else {
        return Ok(false);
    };
    Ok(state.active_job_id.is_some()
        || (state.status == store::ProbeStageStatus::NotApplicable
            && state.error_kind.as_deref() == Some("sampling_limit"))
        || (state.status == store::ProbeStageStatus::Failed
            && (state.next_retry_at_ms.is_some()
                || state.failure_count >= 5
                || policy::adaptive_attempts_exhausted(&state))))
}

fn has_runnable_full_window_sibling(
    store: &store::Store,
    stage: &store::ProbeStageState,
    need: &policy::ProbeNeed,
) -> Result<bool, store::StoreError> {
    let (sibling_stage, missing) = match stage.key.stage {
        store::ProbeStage::Intro => (
            store::ProbeStage::Outro,
            crate::fingerprint_job::outro_expected(
                need.media_duration_ms,
                need.sample_duration_secs,
            ) && need.outro_missing,
        ),
        store::ProbeStage::Outro => (store::ProbeStage::Intro, need.intro_missing),
        store::ProbeStage::Metadata => return Ok(false),
    };
    if !missing {
        return Ok(false);
    }
    let sibling_key = store::ProbeStageKey {
        ledger_id: stage.key.ledger_id.clone(),
        context_key: stage.key.context_key.clone(),
        stage: sibling_stage,
    };
    Ok(!sibling_has_independent_retry(store, &sibling_key)?)
}

fn has_runnable_adaptive_sibling(
    store: &store::Store,
    stage: &store::ProbeStageState,
    plan: &analysis::CapturePlan,
    kind: marker::SegmentKind,
    need: &policy::ProbeNeed,
) -> Result<bool, store::StoreError> {
    let outro_expected =
        crate::fingerprint_job::outro_expected(need.media_duration_ms, need.sample_duration_secs);
    for search in &plan.searches {
        if search.kind == kind
            || search.pending.is_none()
            || search.terminal_reason.is_some()
            || search.deferred_for_siblings
        {
            continue;
        }
        let (sibling_stage, missing) = match search.kind {
            marker::SegmentKind::Intro => (store::ProbeStage::Intro, need.intro_missing),
            marker::SegmentKind::Outro => (
                store::ProbeStage::Outro,
                outro_expected && need.outro_missing,
            ),
        };
        if !missing {
            continue;
        }
        let sibling_key = store::ProbeStageKey {
            ledger_id: stage.key.ledger_id.clone(),
            context_key: stage.key.context_key.clone(),
            stage: sibling_stage,
        };
        if !sibling_has_independent_retry(store, &sibling_key)? {
            return Ok(true);
        }
    }
    Ok(false)
}

enum SiblingPlanPrep {
    Ready(Option<String>),
    NoWork,
    Terminated,
}

pub(in crate::probe_manager) enum ExhaustedHandoff {
    Queued { job_id: String },
    Terminated,
    Skipped,
    NoWork,
}

enum RetryPlanPrep {
    Ready {
        plan_json: Option<String>,
        target: Option<store::ProbeRetryTarget>,
    },
    OutsideDuration {
        plan: Box<analysis::CapturePlan>,
        reason: String,
    },
    BudgetExhausted {
        plan: Box<analysis::CapturePlan>,
        reason: String,
    },
    Terminated,
}
