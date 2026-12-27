//! Probe policy assessment and durable admission.

use std::sync::atomic::Ordering;
use std::time::Duration;

#[path = "admission_auto.rs"]
mod admission_auto;
#[path = "admission_retry.rs"]
mod admission_retry;
#[path = "admission_store.rs"]
pub(super) mod store_admission;
#[path = "admission_supersede.rs"]
mod supersede;

pub use admission_auto::AutoFingerprintAdmission;
pub(super) use admission_retry::ExhaustedHandoff;
pub(super) use store_admission::RetryDisposition;

use super::{PauseQueueKind, ProbeManager, ProbeUnit, policy, probe};

impl ProbeManager {
    pub fn request_probe(
        &self,
        row: &domain::FileCoverage,
        origin: policy::ProbeRequestOrigin,
    ) -> Result<policy::ProbeRequestResult, store::StoreError> {
        let now_ms = self.clock.lock().now_ms();
        self.assessments.fetch_add(1, Ordering::SeqCst);
        let source_version = crate::fingerprint_job::current_source_version(&row.file.path);
        if origin == policy::ProbeRequestOrigin::Playback {
            return self.request_playback_metadata(row, now_ms, &source_version);
        }
        let selected_audio = self.selected_audio(&row.file.path);
        let need = policy::assess_probe_need_selected(
            &self.store,
            row,
            origin,
            now_ms,
            source_version,
            true,
            selected_audio,
        );
        self.request_assessed_probe(
            row,
            origin,
            now_ms,
            need,
            None,
            None,
            None,
            None,
            None,
            selected_audio,
        )
    }

    pub(crate) fn request_scan_probe(
        &self,
        row: &domain::FileCoverage,
        ob: &store::ScanProbeObligation,
    ) -> (
        Result<policy::ProbeRequestResult, store::StoreError>,
        store::ScanProbeFingerprint,
    ) {
        let now_ms = self.clock.lock().now_ms();
        self.assessments.fetch_add(1, Ordering::SeqCst);
        let source_version = crate::fingerprint_job::current_source_version(&row.file.path);
        let origin = policy::ProbeRequestOrigin::Detail;
        let selected_audio = self.selected_audio(&row.file.path);
        let need = policy::assess_probe_need_selected(
            &self.store,
            row,
            origin,
            now_ms,
            source_version,
            !ob.fingerprint_cancelled,
            selected_audio,
        );
        let fingerprint = if ob.fingerprint_cancelled {
            store::ScanProbeFingerprint::Cancelled
        } else if !need.fingerprint_enabled {
            store::ScanProbeFingerprint::NotRequired
        } else if !need.metadata_valid || need.intro_missing || need.outro_missing {
            // A saved intro alone does not prove that this file is too short
            // to need an outro. The fingerprint key intentionally survives
            // duration corrections; wait for current playback metadata before
            // deciding whether the saved fingerprints cover the scan.
            store::ScanProbeFingerprint::Required
        } else {
            store::ScanProbeFingerprint::AlreadyCovered
        };
        let scan_fp_guard = (need.fingerprint_enabled && !ob.fingerprint_cancelled).then_some(ob);
        (
            self.request_assessed_probe(
                row,
                origin,
                now_ms,
                need,
                None,
                None,
                scan_fp_guard,
                None,
                None,
                selected_audio,
            ),
            fingerprint,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn request_assessed_probe(
        &self,
        row: &domain::FileCoverage,
        origin: policy::ProbeRequestOrigin,
        now_ms: i64,
        need: policy::ProbeNeed,
        retry_lease: Option<store_admission::RetryLeaseGuard<'_>>,
        reconciled_target: Option<&store::ProbeRetryTarget>,
        scan_fingerprint_obligation: Option<&store::ScanProbeObligation>,
        sampling_plan_json: Option<&str>,
        origin_job_id: Option<&str>,
        selected_audio_index: Option<u32>,
    ) -> Result<policy::ProbeRequestResult, store::StoreError> {
        let allow_when_paused = matches!(
            origin,
            policy::ProbeRequestOrigin::ManualRetry | policy::ProbeRequestOrigin::ManualRefresh
        );
        let due_retry = origin == policy::ProbeRequestOrigin::BackgroundRetry;
        if due_retry && self.queue_paused_for_need(need.metadata_valid) {
            return Ok(policy::ProbeRequestResult::Disabled);
        }
        if need.sampling_config_read_failed && need.metadata_valid && need.fingerprint_enabled {
            return Ok(policy::ProbeRequestResult::Waiting {
                next_retry_at_ms: now_ms,
            });
        }
        if matches!(need.retry, policy::ProbeRequestResult::AlreadyRunning) {
            return self.handle_already_running_probe(row, origin, &need, allow_when_paused);
        }
        if !matches!(need.retry, policy::ProbeRequestResult::Complete) {
            return Ok(need.retry);
        }
        if need.metadata_valid
            && !need.intro_missing
            && !need.outro_missing
            && sampling_plan_json.is_none()
        {
            return Ok(policy::ProbeRequestResult::Complete);
        }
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
        let capture_context_key = need.context_key.clone();
        let capture_stages: Vec<_> =
            policy::required_capture_stages(need.intro_missing, need.outro_missing).collect();
        let capture_retry_guard = if need.metadata_valid
            && need.fingerprint_enabled
            && !allow_when_paused
            && !due_retry
        {
            Some(store_admission::CaptureRetryGuard {
                context_key: &capture_context_key,
                stages: &capture_stages,
            })
        } else {
            None
        };
        let guards = store_admission::AdmissionGuards {
            retry_lease,
            reconciled_target,
            capture_retry_guard,
            scan_fingerprint_obligation,
            explicit_fingerprint_retry: allow_when_paused,
            sampling_plan_json,
            origin_job_id,
            selected_audio_index,
            ..Default::default()
        };
        if need.metadata_valid
            && need.fingerprint_enabled
            && (need.intro_missing || need.outro_missing || sampling_plan_json.is_some())
        {
            return self.enqueue_assessed_fingerprint(
                unit,
                need,
                allow_when_paused,
                due_retry,
                guards,
            );
        }
        self.enqueue_assessed_metadata(unit, now_ms, &need, allow_when_paused, due_retry, guards)
    }

    fn request_playback_metadata(
        &self,
        row: &domain::FileCoverage,
        now_ms: i64,
        source_version: &str,
    ) -> Result<policy::ProbeRequestResult, store::StoreError> {
        // Playback (Web & Jellyfin/Emby) strictly probes media stream info only —
        // never triggers or promotes intro/outro fingerprint capture.
        let (metadata_valid, retry) =
            policy::assess_playback_metadata(&self.store, row, now_ms, source_version);
        let kind = row.file.kind;
        if matches!(retry, policy::ProbeRequestResult::AlreadyRunning) {
            if !metadata_valid {
                // Recovery may have requeued a durably failed unit. A Range
                // request must not promote or supersede it during its backoff.
                let gate = policy::metadata_retry_gate(
                    &self.store,
                    &row.file.file_id.to_string(),
                    source_version,
                    now_ms,
                );
                if !matches!(gate, policy::ProbeRequestResult::Complete) {
                    return Ok(gate);
                }
                let promoted = self.promote_queued_unit(row, true)?;
                if !matches!(promoted, policy::ProbeRequestResult::AlreadyRunning) {
                    return Ok(promoted);
                }
                if !self.fingerprint_dispatch_paused()
                    && let Some(job_id) = self.try_prefer_queued_auto_fingerprint_metadata(row)?
                {
                    return Ok(policy::ProbeRequestResult::Queued { job_id });
                }
            }
            if !metadata_valid
                && self.fingerprint_dispatch_paused()
                && let Some(job_id) = self.try_supersede_paused_auto_fingerprint_for_metadata(
                    row,
                    kind,
                    source_version,
                    policy::ProbeRequestOrigin::Playback,
                    "superseded_by_playback_probe",
                )?
            {
                return Ok(policy::ProbeRequestResult::Queued { job_id });
            }
            return Ok(policy::ProbeRequestResult::AlreadyRunning);
        }
        if !matches!(retry, policy::ProbeRequestResult::Complete) {
            return Ok(retry);
        }
        if metadata_valid {
            return Ok(policy::ProbeRequestResult::Complete);
        }
        let unit = ProbeUnit {
            row: row.clone(),
            kind,
            force_fingerprint: false,
            reuse_fingerprint_cache: true,
            overwrite_markers: false,
            reuse_media_info_cache: true,
            marker_refresh_id: None,
            job_id: None,
        };
        Ok(
            match self.try_enqueue_inner(
                unit,
                true,
                "media_probe",
                (Some(source_version), false),
                true,
                store_admission::AdmissionGuards::default(),
            )? {
                Some(job_id) => policy::ProbeRequestResult::Queued { job_id },
                None => policy::ProbeRequestResult::AlreadyRunning,
            },
        )
    }

    pub fn enqueue_direct_fingerprint(
        &self,
        unit: ProbeUnit,
        media_duration_ms: Option<i64>,
        source_version: String,
        duration_secs: u32,
    ) -> Option<String> {
        match self.try_enqueue_direct_fingerprint_inner(
            unit,
            media_duration_ms,
            source_version,
            duration_secs,
            false,
            false,
        ) {
            Ok(job) => job,
            Err(error) => {
                tracing::warn!(%error, "直接声纹请求暂不可入队，保留探测义务等待重试");
                None
            }
        }
    }

    fn try_enqueue_direct_fingerprint_inner(
        &self,
        unit: ProbeUnit,
        media_duration_ms: Option<i64>,
        source_version: String,
        duration_secs: u32,
        allow_when_paused: bool,
        due_retry: bool,
    ) -> Result<Option<String>, store::StoreError> {
        Ok(self
            .try_enqueue_direct_fingerprint_outcome(
                unit,
                media_duration_ms,
                source_version,
                duration_secs,
                allow_when_paused,
                due_retry,
                store_admission::AdmissionGuards {
                    explicit_fingerprint_retry: allow_when_paused,
                    ..Default::default()
                },
            )?
            .0)
    }

    #[allow(clippy::too_many_arguments)]
    fn try_enqueue_direct_fingerprint_outcome(
        &self,
        mut unit: ProbeUnit,
        media_duration_ms: Option<i64>,
        source_version: String,
        duration_secs: u32,
        allow_when_paused: bool,
        due_retry: bool,
        guards: store_admission::AdmissionGuards<'_>,
    ) -> Result<(Option<String>, store_admission::PersistOutcome), store::StoreError> {
        let ledger_id = unit.row.file.file_id.to_string();
        let job_id = uuid::Uuid::new_v4().to_string();
        // Register the in-memory deduplication id, then release `seen` before the Store lock:
        // admission is the hot path, and a held `seen` block would serialize every worker
        // that finishes a unit behind this one Store write.
        if !self.try_insert_seen(ledger_id.clone(), job_id.clone()) {
            return Ok((None, store_admission::PersistOutcome::Rejected));
        }
        match self.persist_single_unit_outcome_at_stage(
            &unit,
            &job_id,
            "fingerprint_probe",
            store::ProbeDispatchStage::for_job_kind("fingerprint_probe"),
            false,
            allow_when_paused,
            (None, due_retry),
            guards,
        ) {
            Ok(store_admission::PersistOutcome::Created) => {}
            Ok(outcome) => {
                self.remove_seen_if_job(&ledger_id, &job_id);
                return Ok((None, outcome));
            }
            Err(error) => {
                self.remove_seen_if_job(&ledger_id, &job_id);
                return Err(error);
            }
        }
        if allow_when_paused {
            self.mark_job_paused_exempt(job_id.clone(), PauseQueueKind::Fingerprint);
        }
        unit.job_id = Some(job_id.clone());
        let work = probe::FingerprintWork {
            unit: unit.clone(),
            media_duration_ms,
            source_version,
            duration_secs,
            start_job: true,
        };
        let id = store::ProbeDispatchId {
            job_id: job_id.clone(),
            ledger_id: ledger_id.clone(),
            stage: store::ProbeDispatchStage::Fingerprint,
        };
        if (!allow_when_paused && self.fingerprint_dispatch_paused())
            || self.should_defer_remote_dispatch(&unit.row.file.path)
        {
            self.remove_seen_if_job(&ledger_id, &job_id);
            tracing::info!(
                job_id,
                ledger_id,
                "后台探测或远程读取已暂停，直接声纹任务保持数据库排队"
            );
        } else if let Err(err) = self.dispatch_fingerprint_work(id, work) {
            self.remove_seen_if_job(&ledger_id, &job_id);
            tracing::info!(job_id, "声纹窗口已满，直接声纹任务保持数据库排队");
            if !matches!(err, super::dispatch::FingerprintDispatchError::Closed) {
                self.wake.notify_waiters();
            }
        }
        Ok((Some(job_id), store_admission::PersistOutcome::Created))
    }

    /// 入队探测（幂等：已在队列/执行中的跳过）。
    ///
    /// 窗口满只限制内存派发：单元已经持久化，保持数据库排队，等窗口空出后由
    /// [`Self::fill_dispatch_windows`] 重新投递。取消单元会把 durable 积压变成永久丢失。
    pub fn enqueue(&self, unit: ProbeUnit) -> bool {
        match self.try_enqueue_inner(
            unit,
            false,
            "media_probe",
            (None, false),
            false,
            store_admission::AdmissionGuards::default(),
        ) {
            Ok(job) => job.is_some(),
            Err(error) => {
                tracing::warn!(%error, "媒体信息请求暂不可入队，保留探测义务等待重试");
                false
            }
        }
    }

    fn try_enqueue_inner(
        &self,
        mut unit: ProbeUnit,
        allow_when_paused: bool,
        job_kind: &str,
        retry_admission: (Option<&str>, bool),
        prefer_playback: bool,
        guards: store_admission::AdmissionGuards<'_>,
    ) -> Result<Option<String>, store::StoreError> {
        unit.reuse_fingerprint_cache = true;
        unit.reuse_media_info_cache = true;
        let ledger_id = unit.row.file.file_id.to_string();
        if self.has_seen(&ledger_id) {
            return Ok(None);
        }
        if !allow_when_paused
            && self
                .last_failure
                .lock()
                .get(&ledger_id)
                .is_some_and(|at| at.elapsed() < Duration::from_secs(60))
        {
            return Ok(None);
        }
        self.last_failure.lock().remove(&ledger_id);
        let job_id = uuid::Uuid::new_v4().to_string();
        let explicit = allow_when_paused && !prefer_playback;
        if !self.persist_single_unit_with_guards(
            &unit,
            &job_id,
            job_kind,
            false,
            explicit,
            retry_admission,
            guards,
        )? {
            return Ok(None);
        }
        if allow_when_paused {
            let queue = if job_kind == "fingerprint_probe" {
                PauseQueueKind::Fingerprint
            } else {
                PauseQueueKind::Metadata
            };
            self.mark_job_paused_exempt(job_id.clone(), queue);
        }
        unit.job_id = Some(job_id.clone());
        tracing::info!(
            path = %unit.row.file.path.display(),
            job_id,
            job_kind,
            "【媒体信息】已进入探测队列"
        );
        let queue_paused = if job_kind == "fingerprint_probe" {
            self.fingerprint_dispatch_paused()
        } else {
            self.background_is_paused()
        };
        if (!allow_when_paused && queue_paused)
            || self.should_defer_remote_dispatch(&unit.row.file.path)
        {
            tracing::info!(
                ledger_id,
                job_id,
                job_kind,
                "对应后台探测队列或远程读取已暂停，任务保持数据库排队"
            );
        } else if prefer_playback
            && self.prefer_playback_metadata(store::ProbeDispatchId {
                job_id: job_id.clone(),
                ledger_id: ledger_id.clone(),
                stage: store::ProbeDispatchStage::Metadata,
            })
        {
            // The preferred lane wakes the receiver itself.
        } else if self.try_insert_seen(ledger_id.clone(), job_id.clone())
            && self.queue_metadata(unit).is_err()
        {
            self.remove_seen_if_job(&ledger_id, &job_id);
            tracing::info!(ledger_id, job_id, "媒体信息窗口已满，单元保持数据库排队");
            self.wake.notify_waiters();
        }
        Ok(Some(job_id))
    }

    /// 强制探测：同一文件已有任务时拒绝重复排队；终态后用户可重试。
    pub fn enqueue_force(&self, mut unit: ProbeUnit) -> bool {
        unit.reuse_fingerprint_cache = false;
        unit.reuse_media_info_cache = false;
        let ledger_id = unit.row.file.file_id.to_string();
        let job_id = uuid::Uuid::new_v4().to_string();
        self.last_failure.lock().remove(&ledger_id);
        let job_kind = if unit.force_fingerprint {
            "marker_refresh"
        } else {
            "media_probe"
        };
        let paused = self.background_is_paused() || self.fingerprint_dispatch_paused();
        // Same hot-path rule as `enqueue`: never hold `seen` across the Store write.
        if !paused {
            if !self.try_insert_seen(ledger_id.clone(), job_id.clone()) {
                tracing::info!(ledger_id, "已有媒体探测任务，跳过重复强制探测");
                return false;
            }
        } else {
            let existing = self.seen.lock().get(&ledger_id).cloned();
            if existing
                .as_deref()
                .is_some_and(|jid| self.is_dispatch_paused_exempt(jid, &ledger_id))
            {
                tracing::info!(ledger_id, "已有豁免媒体探测任务，跳过重复强制探测");
                return false;
            }
        }
        match self.persist_single_unit_with_guards(
            &unit,
            &job_id,
            job_kind,
            true,
            true,
            (None, false),
            store_admission::AdmissionGuards {
                explicit_fingerprint_retry: unit.force_fingerprint,
                ..Default::default()
            },
        ) {
            Ok(true) => {}
            Ok(false) => {
                self.remove_seen_if_job(&ledger_id, &job_id);
                return false;
            }
            Err(error) => {
                self.remove_seen_if_job(&ledger_id, &job_id);
                tracing::warn!(%error, ledger_id, "强制探测未入队，等待后续请求重试");
                return false;
            }
        }
        let exempt_queue = if unit.force_fingerprint {
            PauseQueueKind::Fingerprint
        } else {
            PauseQueueKind::Metadata
        };
        unit.job_id = Some(job_id.clone());
        if self.should_defer_remote_dispatch(&unit.row.file.path) {
            self.remove_seen_if_job(&ledger_id, &job_id);
            self.mark_job_paused_exempt(job_id.clone(), exempt_queue);
            tracing::info!(
                ledger_id,
                job_id,
                "远程读取已暂停，强制探测任务保持数据库排队"
            );
        } else {
            let claimed = !paused || self.try_insert_seen(ledger_id.clone(), job_id.clone());
            self.mark_job_paused_exempt(job_id.clone(), exempt_queue);
            if claimed && self.queue_metadata(unit).is_err() {
                self.remove_seen_if_job(&ledger_id, &job_id);
                tracing::info!(ledger_id, job_id, "强制探测窗口已满，任务保持数据库排队");
                self.wake.notify_waiters();
            }
        }
        true
    }

    fn try_prefer_queued_auto_fingerprint_metadata(
        &self,
        row: &domain::FileCoverage,
    ) -> Result<Option<String>, store::StoreError> {
        if self.should_defer_remote_dispatch(&row.file.path) {
            return Ok(None);
        }
        let ledger_id = row.file.file_id.to_string();
        let Some(active) = self.store.active_probe_unit_for_ledger(&ledger_id)? else {
            return Ok(None);
        };
        let is_queued_auto_fp_meta = active.status == "queued"
            && active.stage == store::ProbeDispatchStage::Metadata
            && active.force_fingerprint
            && !active.overwrite_markers
            && self
                .store
                .get_probe_job(&active.job_id)?
                .is_some_and(|job| job.kind == "fingerprint_probe");
        if !is_queued_auto_fp_meta {
            return Ok(None);
        }
        if !self.prefer_playback_metadata(store::ProbeDispatchId {
            job_id: active.job_id.clone(),
            ledger_id,
            stage: active.stage,
        }) {
            return Ok(None);
        }
        Ok(Some(active.job_id))
    }

    fn promote_queued_unit(
        &self,
        row: &domain::FileCoverage,
        metadata_only: bool,
    ) -> Result<policy::ProbeRequestResult, store::StoreError> {
        let ledger_id = row.file.file_id.to_string();
        let Some(active) = self.store.active_probe_unit_for_ledger(&ledger_id)? else {
            return Ok(policy::ProbeRequestResult::AlreadyRunning);
        };
        self.promote_active_unit(row, metadata_only, active)
    }

    fn promote_active_unit(
        &self,
        row: &domain::FileCoverage,
        metadata_only: bool,
        active: store::ProbeJobUnit,
    ) -> Result<policy::ProbeRequestResult, store::StoreError> {
        let ledger_id = row.file.file_id.to_string();
        if active.status != "queued" && active.status != "running" {
            return Ok(policy::ProbeRequestResult::AlreadyRunning);
        }
        let is_metadata_unit = active.stage == store::ProbeDispatchStage::Metadata
            && self
                .store
                .get_probe_job(&active.job_id)?
                .is_some_and(|job| job.kind == "media_probe")
            && !(active.force_fingerprint && active.overwrite_markers);
        let mut effective_is_metadata = is_metadata_unit;
        if metadata_only && !is_metadata_unit {
            return Ok(policy::ProbeRequestResult::AlreadyRunning);
        }
        let own_queue_paused = if is_metadata_unit {
            self.background_is_paused()
        } else {
            self.fingerprint_dispatch_paused()
        };
        if !own_queue_paused && !metadata_only {
            return Ok(policy::ProbeRequestResult::AlreadyRunning);
        }
        let queue = if is_metadata_unit {
            PauseQueueKind::Metadata
        } else {
            PauseQueueKind::Fingerprint
        };
        let mut already_exempt = self.is_dispatch_paused_exempt(&active.job_id, &ledger_id);
        self.mark_unit_paused_exempt(active.job_id.clone(), ledger_id.clone(), queue);
        self.mark_unit_promoted(active.job_id.clone(), ledger_id.clone(), queue);
        let Some(current) = self.store.active_probe_unit_for_ledger(&ledger_id)? else {
            self.unmark_unit_paused_exempt(&active.job_id, &ledger_id);
            self.unmark_unit_promoted(&active.job_id, &ledger_id);
            return Ok(policy::ProbeRequestResult::AlreadyRunning);
        };
        if current.job_id != active.job_id {
            let current_is_metadata = current.stage == store::ProbeDispatchStage::Metadata
                && self
                    .store
                    .get_probe_job(&current.job_id)?
                    .is_some_and(|job| job.kind == "media_probe")
                && !(current.force_fingerprint && current.overwrite_markers);
            self.unmark_unit_paused_exempt(&active.job_id, &ledger_id);
            self.unmark_unit_promoted(&active.job_id, &ledger_id);
            if metadata_only && !current_is_metadata {
                return Ok(policy::ProbeRequestResult::AlreadyRunning);
            }
            effective_is_metadata = current_is_metadata;
            let current_queue = if current_is_metadata {
                PauseQueueKind::Metadata
            } else {
                PauseQueueKind::Fingerprint
            };
            already_exempt = self.is_dispatch_paused_exempt(&current.job_id, &ledger_id);
            self.mark_unit_paused_exempt(current.job_id.clone(), ledger_id.clone(), current_queue);
            self.mark_unit_promoted(current.job_id.clone(), ledger_id.clone(), current_queue);
            if !self
                .store
                .is_probe_unit_active(&current.job_id, &ledger_id)?
            {
                self.unmark_unit_paused_exempt(&current.job_id, &ledger_id);
                self.unmark_unit_promoted(&current.job_id, &ledger_id);
                return Ok(policy::ProbeRequestResult::AlreadyRunning);
            }
        }
        if !metadata_only && !effective_is_metadata {
            let job_id = current.job_id.clone();
            self.store
                .library_write(|db| db.mark_explicit_fingerprint_retry(&job_id))?;
        }
        if current.status == "running" {
            return Ok(policy::ProbeRequestResult::AlreadyRunning);
        }
        if current.status == "queued"
            && !self.should_defer_remote_dispatch(&row.file.path)
            && (!metadata_only
                || !self.prefer_playback_metadata(store::ProbeDispatchId {
                    job_id: current.job_id.clone(),
                    ledger_id: ledger_id.clone(),
                    stage: current.stage,
                }))
        {
            self.dispatch_promoted_unit(&current.job_id, &ledger_id, current.stage);
        }
        if !already_exempt {
            Ok(policy::ProbeRequestResult::Queued {
                job_id: current.job_id,
            })
        } else {
            Ok(policy::ProbeRequestResult::AlreadyRunning)
        }
    }

    pub(super) fn dispatch_promoted_unit(
        &self,
        job_id: &str,
        ledger_id: &str,
        stage: store::ProbeDispatchStage,
    ) {
        match stage {
            store::ProbeDispatchStage::Metadata => {
                if self.try_insert_seen(ledger_id.to_string(), job_id.to_string()) {
                    let id = store::ProbeDispatchId {
                        job_id: job_id.to_string(),
                        ledger_id: ledger_id.to_string(),
                        stage: store::ProbeDispatchStage::Metadata,
                    };
                    if self.dispatch_metadata_id(id).is_err() {
                        self.remove_seen_if_job(ledger_id, job_id);
                        self.wake.notify_waiters();
                    }
                }
            }
            store::ProbeDispatchStage::Fingerprint => {
                if self.fingerprint_overflowed.load(Ordering::Acquire) {
                    self.wake.notify_waiters();
                    return;
                }
                if !self.has_seen(ledger_id) {
                    let id = store::ProbeDispatchId {
                        job_id: job_id.to_string(),
                        ledger_id: ledger_id.to_string(),
                        stage: store::ProbeDispatchStage::Fingerprint,
                    };
                    if let Some((_, work)) = self.load_dispatch_unit(&id) {
                        let inserted =
                            self.try_insert_seen(ledger_id.to_string(), job_id.to_string());
                        if inserted && let Err(err) = self.dispatch_fingerprint_work(id, work) {
                            self.remove_seen_if_job(ledger_id, job_id);
                            if !matches!(err, super::dispatch::FingerprintDispatchError::Closed) {
                                self.wake.notify_waiters();
                            }
                        }
                    }
                }
            }
            store::ProbeDispatchStage::Analysis => {
                self.wake.notify_waiters();
            }
        }
    }
}

#[cfg(test)]
#[path = "admission_tests.rs"]
mod tests;
