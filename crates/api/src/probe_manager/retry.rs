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
                        skipped.push(stage.key);
                    } else {
                        match self.dispatch_one(&stage, now_ms, lease_until) {
                            RetryDispatch::Queued => {
                                seen_files.insert(stage.key.ledger_id);
                                queued += 1;
                            }
                            RetryDispatch::Retired => (),
                            RetryDispatch::Skipped => skipped.push(stage.key),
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
            for key in skipped {
                store.finish_due_probe_stage_claim(&key, lease_until, false)?;
            }
            Ok(())
        });
        result.and_then(|value| released.map(|()| value))
    }

    fn dispatch_one(
        &self,
        stage: &store::ProbeStageState,
        now_ms: i64,
        lease_until: i64,
    ) -> RetryDispatch {
        let key = &stage.key;
        let paused = || match key.stage {
            ProbeStage::Metadata => self.background_is_paused(),
            ProbeStage::Intro | ProbeStage::Outro => self.fingerprint_dispatch_paused(),
        };
        if paused() {
            return RetryDispatch::Skipped;
        }
        let retire = |reason: &str| match self
            .store
            .library_write(|store| store.finish_due_probe_stage_claim(key, lease_until, true))
        {
            Ok(_) => {
                tracing::info!(ledger_id = %key.ledger_id, reason, "【媒体探测】退役到期阶段");
                RetryDispatch::Retired
            }
            Err(error) => {
                tracing::error!(%error, ledger_id = %key.ledger_id, reason, "【媒体探测】退役到期阶段失败");
                RetryDispatch::Skipped
            }
        };
        let Some(file_id) = super::ledger_id(&key.ledger_id) else {
            return retire("unparsable_ledger_id");
        };
        // Owned lookup first: the Store guard must be gone before any arm can
        // retire (which locks the same non-reentrant mutex again).
        let loaded = { self.store.file_coverage_by_id(file_id) };
        let row = match loaded {
            Ok(Some(row)) => row,
            Ok(None) => {
                return retire("file_deleted");
            }
            Err(error) => {
                tracing::error!(%error, ledger_id = %key.ledger_id, "【媒体探测】读取到期阶段台账失败");
                return RetryDispatch::Skipped;
            }
        };
        let source_version = crate::fingerprint_job::current_source_version(&row.file.path);
        let need = {
            let store = self.store.as_ref();
            super::policy::assess_probe_need(
                &store,
                &row,
                ProbeRequestOrigin::BackgroundRetry,
                now_ms,
                source_version,
            )
        };
        if key.stage == store::ProbeStage::Metadata {
            if need.metadata_valid {
                return retire("no_longer_needed");
            }
            if key.context_key != need.source_version {
                return retire("superseded_context");
            }
        } else {
            // Without valid metadata the current context is not yet known (duration
            // missing): never retire on that basis; the request re-probes metadata.
            if need.metadata_valid && need.context_key != key.context_key {
                return retire("superseded_context");
            }
            if !need.fingerprint_enabled {
                return RetryDispatch::Skipped;
            }
            if !need.metadata_valid && self.background_is_paused() {
                return RetryDispatch::Skipped;
            }
            if need.metadata_valid
                && ((key.stage == ProbeStage::Intro && !need.intro_missing)
                    || (key.stage == ProbeStage::Outro && !need.outro_missing))
            {
                return retire("no_longer_needed");
            }
        }
        if paused() || (!need.metadata_valid && self.background_is_paused()) {
            return RetryDispatch::Skipped;
        }
        match self.request_probe(&row, ProbeRequestOrigin::BackgroundRetry) {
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
            Ok(ProbeRequestResult::Complete) => retire("no_longer_needed"),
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
}
