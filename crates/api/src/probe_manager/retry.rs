use super::ProbeManager;
use super::policy::{ProbeRequestOrigin, ProbeRequestResult};
use store::{ProbeRetryCursor, ProbeStage};

enum RetryDispatch {
    Queued,
    Retired,
    Skipped,
}

/// A claimed candidate stays leased this long while it is evaluated and queued;
/// the worker's terminal write clears it, an abandoned job re-surfaces after it.
const DISPATCH_LEASE_MS: i64 = 10 * 60 * 1000;
/// Rows examined per call, bounding the work superseded contexts can cost.
const SCAN_BUDGET_FACTOR: usize = 32;

impl ProbeManager {
    /// Queue due retries of the *current* probe context only.
    ///
    /// Candidates are claimed transactionally (leased) in deadline order and
    /// classified before they count against `limit`: superseded contexts and
    /// stages no longer needed are retired durably; current ones are queued once
    /// per file. Skipped leases stay held only for the current call. If they
    /// exhaust its bounded budget, the next tick starts after the last row so
    /// an ineligible prefix cannot indefinitely starve newer stages.
    pub fn dispatch_due(&self, now_ms: i64, limit: usize) -> Result<usize, store::StoreError> {
        let mut queued = 0usize;
        let mut scanned = 0usize;
        let budget = limit.saturating_mul(SCAN_BUDGET_FACTOR);
        let lease_until = now_ms.saturating_add(DISPATCH_LEASE_MS);
        // Hold skipped leases until this call ends so they do not take the next
        // batch's slots, then release them only if we still own the claim.
        let mut skipped = Vec::new();
        let mut seen_files = std::collections::HashSet::new();
        if limit == 0 {
            return Ok(0);
        }
        let mut after = self.retry_cursor.lock().clone();
        let mut can_wrap = after.is_some();
        let mut attempted = false;
        let result = (|| {
            while queued < limit && scanned < budget {
                let metadata = !self.background_is_paused();
                let fingerprint = !self.fingerprint_dispatch_paused();
                if !metadata && !fingerprint {
                    break;
                }
                attempted = true;
                let batch = self.store.library_write(|store| {
                    store.claim_due_probe_stages_for_queues(
                        now_ms,
                        DISPATCH_LEASE_MS,
                        (limit - queued).min(budget - scanned),
                        metadata,
                        fingerprint,
                        after.as_ref(),
                    )
                })?;
                if batch.is_empty() {
                    if can_wrap {
                        after = None;
                        can_wrap = false;
                        continue;
                    }
                    break;
                }
                scanned += batch.len();
                after = batch.last().and_then(|stage| {
                    Some(ProbeRetryCursor {
                        next_retry_at_ms: stage.next_retry_at_ms?,
                        key: stage.key.clone(),
                    })
                });
                for stage in batch {
                    if seen_files.contains(&stage.key.ledger_id) {
                        skipped.push(stage);
                    } else {
                        match self.dispatch_one(&stage, now_ms, lease_until) {
                            RetryDispatch::Queued => {
                                seen_files.insert(stage.key.ledger_id);
                                queued += 1;
                            }
                            RetryDispatch::Retired => (),
                            RetryDispatch::Skipped => skipped.push(stage),
                        }
                    }
                }
            }
            Ok(queued)
        })();
        if attempted && result.is_ok() {
            *self.retry_cursor.lock() = if scanned >= budget && queued < limit {
                after
            } else {
                None
            };
        }
        if skipped.is_empty() {
            return result;
        }
        let released = self.store.library_write(|store| {
            for stage in skipped {
                if let Some(token) = stage.dispatch_claim_token.as_deref() {
                    store.finish_due_probe_stage_claim(
                        &stage.key,
                        lease_until,
                        stage.retry_fingerprint,
                        token,
                        false,
                    )?;
                }
            }
            Ok(())
        });
        result.and_then(|value| released.map(|()| value))
    }

    fn stage_queue_paused(&self, stage: ProbeStage) -> bool {
        match stage {
            ProbeStage::Metadata => self.background_is_paused(),
            ProbeStage::Intro | ProbeStage::Outro => self.fingerprint_dispatch_paused(),
        }
    }

    fn retire_due_stage(
        &self,
        stage: &store::ProbeStageState,
        lease_until: i64,
        reason: &str,
    ) -> RetryDispatch {
        let key = &stage.key;
        let Some(token) = stage.dispatch_claim_token.as_deref() else {
            return RetryDispatch::Skipped;
        };
        match self.store.library_write(|store| {
            store.finish_due_probe_stage_claim(
                key,
                lease_until,
                stage.retry_fingerprint,
                token,
                true,
            )
        }) {
            Ok(_) => {
                tracing::info!(ledger_id = %key.ledger_id, reason, "【媒体探测】退役到期阶段");
                RetryDispatch::Retired
            }
            Err(error) => {
                tracing::error!(%error, ledger_id = %key.ledger_id, reason, "【媒体探测】退役到期阶段失败");
                RetryDispatch::Skipped
            }
        }
    }

    fn queue_due_retry_probe(
        &self,
        row: &domain::FileCoverage,
        stage: &store::ProbeStageState,
        lease_until: i64,
        now_ms: i64,
        need: super::policy::ProbeNeed,
        selected_audio: Option<u32>,
    ) -> RetryDispatch {
        let key = &stage.key;
        match self.request_due_retry_probe(row, stage, lease_until, now_ms, need, selected_audio) {
            Ok(ProbeRequestResult::Queued { job_id }) => {
                tracing::info!(
                    job_id,
                    ledger_id = %key.ledger_id,
                    context = %key.context_key,
                    stage = key.stage.as_str(),
                    failure_count = stage.failure_count,
                    "【媒体探测】到期阶段已重新入队"
                );
                RetryDispatch::Queued
            }
            Ok(ProbeRequestResult::Complete) => {
                self.retire_due_stage(stage, lease_until, "no_longer_needed")
            }
            Ok(ProbeRequestResult::Exhausted) => RetryDispatch::Retired,
            Ok(_) => RetryDispatch::Skipped,
            Err(error) => {
                tracing::error!(
                    %error,
                    ledger_id = %key.ledger_id,
                    context = %key.context_key,
                    stage = key.stage.as_str(),
                    "【媒体探测】派发到期阶段失败"
                );
                RetryDispatch::Skipped
            }
        }
    }

    fn dispatch_one(
        &self,
        stage: &store::ProbeStageState,
        now_ms: i64,
        lease_until: i64,
    ) -> RetryDispatch {
        let key = &stage.key;
        if self.stage_queue_paused(key.stage) {
            return RetryDispatch::Skipped;
        }
        let Some(file_id) = super::ledger_id(&key.ledger_id) else {
            return self.retire_due_stage(stage, lease_until, "unparsable_ledger_id");
        };
        // Owned lookup first: the Store guard must be gone before any arm can
        // retire (which locks the same non-reentrant mutex again).
        let loaded = { self.store.file_coverage_by_id(file_id) };
        let row = match loaded {
            Ok(Some(row)) => row,
            Ok(None) => return self.retire_due_stage(stage, lease_until, "file_deleted"),
            Err(error) => {
                tracing::error!(%error, ledger_id = %key.ledger_id, "【媒体探测】读取到期阶段台账失败");
                return RetryDispatch::Skipped;
            }
        };
        let Some(source) = crate::fingerprint_job::observe_source(&row.file.path) else {
            tracing::warn!(
                ledger_id = %key.ledger_id,
                context = %key.context_key,
                stage = key.stage.as_str(),
                path = %row.file.path.display(),
                "【媒体探测】来源暂不可观察，保留到期阶段"
            );
            return RetryDispatch::Skipped;
        };
        let source_version = source.source_version;
        let selected_audio = self.selected_audio(&row.file.path).or_else(|| {
            stage
                .retry_target
                .as_ref()
                .and_then(|t| t.selected_audio_index)
        });
        let fingerprint_allowed =
            !(stage.key.stage == ProbeStage::Metadata && !stage.retry_fingerprint);
        let need = super::policy::assess_probe_need_selected(
            self.store.as_ref(),
            &row,
            ProbeRequestOrigin::BackgroundRetry,
            now_ms,
            source_version,
            fingerprint_allowed,
            selected_audio,
        );
        match self.evaluate_due_stage(&row, stage, &need) {
            DueStageDecision::Proceed => {}
            DueStageDecision::Retire(reason) => {
                return self.retire_due_stage(stage, lease_until, reason);
            }
            DueStageDecision::Covered => {
                return self.finish_covered_stage(
                    &row,
                    stage,
                    lease_until,
                    now_ms,
                    need,
                    selected_audio,
                    self.stage_queue_paused(key.stage),
                );
            }
            DueStageDecision::Exhausted => {
                return self.finish_exhausted_stage(
                    &row,
                    stage,
                    lease_until,
                    now_ms,
                    need,
                    selected_audio,
                    self.stage_queue_paused(key.stage),
                );
            }
            DueStageDecision::NotApplicable(error_kind, error) => {
                return self.finish_not_applicable_stage(
                    stage,
                    lease_until,
                    now_ms,
                    error_kind,
                    error,
                );
            }
            DueStageDecision::Defer => {
                return self.defer_due_stage(stage, lease_until, now_ms);
            }
            DueStageDecision::Skip => return RetryDispatch::Skipped,
        }
        if self.stage_queue_paused(key.stage)
            || (!need.metadata_valid && self.background_is_paused())
        {
            return RetryDispatch::Skipped;
        }
        self.queue_due_retry_probe(&row, stage, lease_until, now_ms, need, selected_audio)
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_covered_stage(
        &self,
        row: &domain::FileCoverage,
        stage: &store::ProbeStageState,
        lease_until: i64,
        now_ms: i64,
        need: super::policy::ProbeNeed,
        selected_audio: Option<u32>,
        queue_paused: bool,
    ) -> RetryDispatch {
        let key = &stage.key;
        let Some(token) = stage.dispatch_claim_token.as_deref() else {
            return RetryDispatch::Skipped;
        };
        if queue_paused || (!need.metadata_valid && self.background_is_paused()) {
            return RetryDispatch::Skipped;
        }
        let media_duration_ms = need.media_duration_ms;
        match self.handoff_retry_siblings(
            row,
            stage,
            lease_until,
            now_ms,
            need,
            selected_audio,
            super::admission::RetryDisposition::RetireCovered,
        ) {
            Ok(super::admission::ExhaustedHandoff::Queued { job_id }) => {
                tracing::info!(
                    job_id,
                    ledger_id = %key.ledger_id,
                    context = %key.context_key,
                    stage = key.stage.as_str(),
                    "【媒体探测】当前阶段命中缓存，退役并交接剩余采集"
                );
                RetryDispatch::Queued
            }
            Ok(super::admission::ExhaustedHandoff::Terminated) => RetryDispatch::Retired,
            Ok(super::admission::ExhaustedHandoff::Skipped) => RetryDispatch::Skipped,
            Ok(super::admission::ExhaustedHandoff::NoWork) => {
                let hook = self.before_retire_covered.lock().clone();
                if let Some(hook) = hook {
                    hook(key);
                }
                let evidence = store::CoveredStageEvidence {
                    file_revision: row.file.version.revision,
                    source_version: row.file.version.source_version.clone(),
                    media_duration_ms,
                };
                match self.store.library_write(|store| {
                    store.finish_covered_due_probe_stage_claim(
                        key,
                        lease_until,
                        stage.retry_fingerprint,
                        token,
                        &evidence,
                    )
                }) {
                    Ok(true) => {
                        tracing::info!(
                            ledger_id = %key.ledger_id,
                            reason = "no_longer_needed",
                            "【媒体探测】退役到期阶段"
                        );
                        RetryDispatch::Retired
                    }
                    Ok(false) => {
                        tracing::info!(
                            ledger_id = %key.ledger_id,
                            reason = "covered_evidence_changed",
                            "【媒体探测】覆盖证据已变更，保留到期阶段并释放认领"
                        );
                        RetryDispatch::Skipped
                    }
                    Err(error) => {
                        tracing::error!(
                            %error,
                            ledger_id = %key.ledger_id,
                            reason = "no_longer_needed",
                            "【媒体探测】退役到期阶段失败"
                        );
                        RetryDispatch::Skipped
                    }
                }
            }
            Err(error) => {
                tracing::error!(%error, ledger_id = %key.ledger_id, "【媒体探测】交接命中缓存阶段剩余采集失败");
                RetryDispatch::Skipped
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_exhausted_stage(
        &self,
        row: &domain::FileCoverage,
        stage: &store::ProbeStageState,
        lease_until: i64,
        now_ms: i64,
        need: super::policy::ProbeNeed,
        selected_audio: Option<u32>,
        queue_paused: bool,
    ) -> RetryDispatch {
        let key = &stage.key;
        let Some(token) = stage.dispatch_claim_token.as_deref() else {
            return RetryDispatch::Skipped;
        };
        if queue_paused || (!need.metadata_valid && self.background_is_paused()) {
            return RetryDispatch::Skipped;
        }
        match self.handoff_retry_siblings(
            row,
            stage,
            lease_until,
            now_ms,
            need,
            selected_audio,
            super::admission::RetryDisposition::FailExhausted,
        ) {
            Ok(super::admission::ExhaustedHandoff::Queued { job_id }) => {
                tracing::info!(
                    job_id,
                    ledger_id = %key.ledger_id,
                    context = %key.context_key,
                    stage = key.stage.as_str(),
                    "【媒体探测】自适应采集预算已耗尽，终止当前阶段并交接剩余兄弟采集"
                );
                return RetryDispatch::Queued;
            }
            Ok(super::admission::ExhaustedHandoff::Terminated) => {
                return RetryDispatch::Retired;
            }
            Ok(super::admission::ExhaustedHandoff::Skipped) => {
                return RetryDispatch::Skipped;
            }
            Ok(super::admission::ExhaustedHandoff::NoWork) => {}
            Err(error) => {
                tracing::error!(%error, ledger_id = %key.ledger_id, "【媒体探测】交接耗尽阶段剩余采集失败");
                return RetryDispatch::Skipped;
            }
        }
        if match key.stage {
            ProbeStage::Metadata => self.background_is_paused(),
            ProbeStage::Intro | ProbeStage::Outro => self.fingerprint_dispatch_paused(),
        } {
            return RetryDispatch::Skipped;
        }
        match self.store.library_write(|db| {
            db.fail_leased_due_probe_stage(
                key,
                lease_until,
                stage.retry_fingerprint,
                token,
                "sampling_limit",
                "adaptive attempt budget exhausted",
                now_ms,
            )
        }) {
            Ok(_) => {
                tracing::info!(
                    ledger_id = %key.ledger_id,
                    context = %key.context_key,
                    stage = key.stage.as_str(),
                    "【媒体探测】自适应采集预算已耗尽，终止到期阶段"
                );
                RetryDispatch::Retired
            }
            Err(error) => {
                tracing::error!(%error, ledger_id = %key.ledger_id, "【媒体探测】终止耗尽阶段失败");
                RetryDispatch::Skipped
            }
        }
    }

    fn finish_not_applicable_stage(
        &self,
        stage: &store::ProbeStageState,
        lease_until: i64,
        now_ms: i64,
        error_kind: &str,
        error: &str,
    ) -> RetryDispatch {
        let key = &stage.key;
        let Some(token) = stage.dispatch_claim_token.as_deref() else {
            return RetryDispatch::Skipped;
        };
        match self.store.library_write(|db| {
            db.mark_leased_due_probe_stage_not_applicable(
                key,
                lease_until,
                stage.retry_fingerprint,
                token,
                error_kind,
                error,
                now_ms,
            )
        }) {
            Ok(_) => {
                tracing::info!(
                    ledger_id = %key.ledger_id,
                    context = %key.context_key,
                    stage = key.stage.as_str(),
                    reason = error_kind,
                    "【媒体探测】到期阶段不适用，标记为 not_applicable"
                );
                RetryDispatch::Retired
            }
            Err(err) => {
                tracing::error!(%err, ledger_id = %key.ledger_id, "【媒体探测】标记不适用阶段失败");
                RetryDispatch::Skipped
            }
        }
    }

    fn defer_due_stage(
        &self,
        stage: &store::ProbeStageState,
        lease_until: i64,
        now_ms: i64,
    ) -> RetryDispatch {
        let key = &stage.key;
        let Some(token) = stage.dispatch_claim_token.as_deref() else {
            return RetryDispatch::Skipped;
        };
        let next_retry_at_ms = now_ms.saturating_add(60_000);
        match self.store.library_write(|db| {
            db.defer_leased_due_probe_stage(
                key,
                lease_until,
                stage.retry_fingerprint,
                token,
                next_retry_at_ms,
                now_ms,
            )
        }) {
            Ok(_) => {
                tracing::info!(
                    ledger_id = %key.ledger_id,
                    context = %key.context_key,
                    stage = key.stage.as_str(),
                    next_retry_at_ms,
                    "【媒体探测】音轨事实暂不可用，延后到期阶段检查"
                );
                RetryDispatch::Retired
            }
            Err(err) => {
                tracing::error!(%err, ledger_id = %key.ledger_id, "【媒体探测】延后到期阶段失败");
                RetryDispatch::Skipped
            }
        }
    }

    fn evaluate_due_stage(
        &self,
        row: &domain::FileCoverage,
        stage: &store::ProbeStageState,
        need: &super::policy::ProbeNeed,
    ) -> DueStageDecision {
        let key = &stage.key;
        if key.stage == ProbeStage::Metadata {
            if need.metadata_valid {
                return DueStageDecision::Retire("no_longer_needed");
            }
            if key.context_key != need.source_version {
                return DueStageDecision::Retire("superseded_context");
            }
            return DueStageDecision::Proceed;
        }
        // Check real source replacement before policy or track availability.
        if row.file.version.source_version != need.source_version {
            return DueStageDecision::Retire("superseded_context");
        }
        if !need.fingerprint_enabled || (!need.metadata_valid && self.background_is_paused()) {
            return DueStageDecision::Skip;
        }
        if need.metadata_read_failed
            || need.cache_read_failed
            || need.source_read_failed
            || need.sampling_config_read_failed
        {
            return DueStageDecision::Skip;
        }
        // Without valid metadata the current context is not yet known (duration
        // missing): never retire on that basis; the request re-probes metadata.
        if !need.metadata_valid {
            return DueStageDecision::Proceed;
        }
        // Never retire a pending stage using a default profile key when audio tracks
        // or capture source facts are unavailable.
        if let Some(decision) = evaluate_audio_availability(stage, need) {
            return decision;
        }
        if need.context_key != key.context_key {
            return DueStageDecision::Retire("superseded_context");
        }
        if let Some(target) = stage.retry_target.as_ref()
            && (target.sampling_mode != need.sampling_mode
                || target.source_profile_key != need.profile_key)
        {
            return DueStageDecision::Retire("superseded_context");
        }
        let covered = match key.stage {
            ProbeStage::Intro => !need.intro_missing,
            ProbeStage::Outro => !need.outro_missing,
            ProbeStage::Metadata => need.metadata_valid,
        };
        if let Some(target) = stage.retry_target.as_ref()
            && target.sampling_mode == "adaptive"
        {
            let effective_target = match super::analysis::reconcile_plan_for_duration(
                &self.store,
                row,
                &target.sampling_plan_json,
                need.media_duration_ms,
                target.origin_job_id.as_deref(),
            ) {
                Ok(reconciled) if reconciled.changed => {
                    let encoded = match serde_json::to_string(&reconciled.plan) {
                        Ok(json) => json,
                        Err(error) => {
                            tracing::warn!(%error, ledger_id = %key.ledger_id, "序列化校正后重试计划失败，保留失败阶段");
                            return DueStageDecision::Skip;
                        }
                    };
                    match super::analysis::reconciled_retry_target(
                        target,
                        key.stage,
                        &reconciled.plan,
                        &encoded,
                    ) {
                        Some(next) => next,
                        None => return DueStageDecision::Proceed,
                    }
                }
                Ok(_) => target.clone(),
                Err(store::StoreError::Json(_) | store::StoreError::Invalid(_)) => {
                    return DueStageDecision::Proceed;
                }
                Err(error) => {
                    tracing::warn!(%error, ledger_id = %key.ledger_id, "校正待重试窗口失败，保留失败阶段");
                    return DueStageDecision::Skip;
                }
            };
            match super::policy::target_window_covered(
                &self.store,
                row,
                need,
                key.stage,
                &effective_target,
            ) {
                Ok(true) => return DueStageDecision::Covered,
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(%error, ledger_id = %key.ledger_id, "读取待重试窗口缓存失败，保留失败阶段");
                    return DueStageDecision::Skip;
                }
            }
        } else if covered {
            return DueStageDecision::Covered;
        }
        if super::policy::adaptive_attempts_exhausted(stage) {
            DueStageDecision::Exhausted
        } else {
            DueStageDecision::Proceed
        }
    }
}

fn evaluate_audio_availability(
    stage: &store::ProbeStageState,
    need: &super::policy::ProbeNeed,
) -> Option<DueStageDecision> {
    match &need.audio_availability {
        super::policy::AudioAvailability::ConfirmedSilent => Some(DueStageDecision::NotApplicable(
            "no_audio_track",
            "confirmed video with no audio tracks",
        )),
        super::policy::AudioAvailability::TemporarilyUnavailable => {
            if stage.retry_target.is_none() && need.context_key == stage.key.context_key {
                Some(DueStageDecision::Proceed)
            } else {
                Some(DueStageDecision::Defer)
            }
        }
        super::policy::AudioAvailability::Ready(_) => None,
    }
}

enum DueStageDecision {
    Proceed,
    Retire(&'static str),
    Covered,
    Exhausted,
    NotApplicable(&'static str, &'static str),
    Defer,
    Skip,
}
