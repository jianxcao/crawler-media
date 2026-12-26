//! Standalone fingerprint queue pause/resume, concurrency admission, and in-flight abort.
use std::collections::HashSet;
use std::sync::atomic::Ordering;

use crate::scrape_store::ScrapeStoreExt;

use super::refresh::MarkerDetectEnqueue;
use super::{ProbeManager, ProbeUnit, probe, single_season_opt};

pub(super) struct ActiveFingerprintControl {
    pub(super) control: marker::WorkControl,
}

struct PreparedEpisodeMarkerTarget {
    unit: ProbeUnit,
    ledger_id: String,
    job_id: String,
    job_kind: &'static str,
    media_duration_ms: Option<i64>,
    actual_version: String,
}

struct BatchPersistSuccess {
    created_indices: Vec<usize>,
    reused_ids: Vec<String>,
    cancelled_dormant: Vec<(String, String)>,
}

enum EpisodeUnitPersist {
    Created,
    Reused(String),
}

enum BatchPersistErr {
    Conflict,
    Store(store::StoreError),
}

impl ProbeManager {
    pub fn fingerprint_is_paused(&self) -> bool {
        self.fingerprint_paused.load(Ordering::Acquire)
    }

    pub fn pause_fingerprint(&self) {
        let mut settings = *self.fingerprint_settings.lock();
        settings.paused = true;
        self.publish_fingerprint_settings(settings);
        self.reconcile_fingerprint_dispatch_after_settings();
    }

    pub(crate) fn fingerprint_dispatch_paused(&self) -> bool {
        self.fingerprint_is_paused()
    }

    pub(crate) fn fingerprint_worker_limit(&self) -> usize {
        self.fingerprint_settings.lock().workers
    }

    pub(crate) fn active_fingerprint_workers(&self) -> usize {
        self.fingerprint_admission.lock().active
    }

    pub(crate) fn publish_fingerprint_settings(
        &self,
        settings: crate::probe_settings::FingerprintProbeSettings,
    ) {
        self.publish_fingerprint_settings_inner(settings, false);
    }

    pub(crate) fn publish_fingerprint_pause_request(
        &self,
        settings: crate::probe_settings::FingerprintProbeSettings,
    ) {
        self.publish_fingerprint_settings_inner(settings, true);
    }

    fn publish_fingerprint_settings_inner(
        &self,
        settings: crate::probe_settings::FingerprintProbeSettings,
        explicit_pause: bool,
    ) {
        let _publish = self.settings_publish_lock.lock();
        let was_paused = self.fingerprint_paused.load(Ordering::Acquire);
        self.publish_fingerprint_settings_locked(settings);
        self.settings_revision.fetch_add(1, Ordering::Release);
        let newly_paused = settings.paused && !was_paused;
        if settings.paused && explicit_pause && !newly_paused {
            {
                let _guard = self.pause_state_lock.lock();
                self.fingerprint_pause_epoch.fetch_add(1, Ordering::AcqRel);
                self.analysis_schedule.lock().clear_unstarted();
                self.clear_queue_exemptions(super::pause_exemptions::PauseQueueKind::Fingerprint);
            }
            self.metadata_completed.notify_waiters();
        }
    }

    pub(super) fn publish_fingerprint_settings_locked(
        &self,
        settings: crate::probe_settings::FingerprintProbeSettings,
    ) {
        let was_paused = self
            .fingerprint_paused
            .swap(settings.paused, Ordering::AcqRel);
        *self.fingerprint_settings.lock() = settings;
        self.fingerprint_admission.lock().limit = settings.workers;
        self.fingerprint_capacity.notify_waiters();
        if settings.paused && !was_paused {
            let _guard = self.pause_state_lock.lock();
            self.fingerprint_pause_epoch.fetch_add(1, Ordering::AcqRel);
            self.analysis_schedule.lock().clear_unstarted();
            self.clear_queue_exemptions(super::pause_exemptions::PauseQueueKind::Fingerprint);
        } else if !settings.paused && was_paused {
            let _guard = self.pause_state_lock.lock();
            self.clear_queue_exemptions(super::pause_exemptions::PauseQueueKind::Fingerprint);
        }
        if settings.paused && !was_paused {
            self.metadata_completed.notify_waiters();
        } else if !settings.paused && was_paused {
            self.obligation_wake.notify_waiters();
        }
        self.wake.notify_waiters();
    }

    /// Reconcile in-memory fingerprint dispatch against the latest published settings.
    /// Must run outside the `app.db` writer lock because refilling reads `library.db`.
    pub(crate) fn reconcile_fingerprint_dispatch_after_settings(&self) {
        let rev = self.settings_revision.load(Ordering::Acquire);
        if self.fingerprint_is_paused() {
            self.drain_fingerprint_dispatch();
            if !self.fingerprint_is_paused() {
                self.fill_fingerprint_window_now();
                self.fill_marker_metadata_window_now();
                self.wake_ready_deferred_seasons();
                self.wake.notify_waiters();
            } else if self.has_paused_exempt_work() {
                self.wake.notify_waiters();
            }
        } else {
            self.fill_fingerprint_window_now();
            self.fill_marker_metadata_window_now();
            self.wake_ready_deferred_seasons();
            self.wake.notify_waiters();
            if self.settings_revision.load(Ordering::Acquire) != rev && self.fingerprint_is_paused()
            {
                self.drain_fingerprint_dispatch();
                if self.has_paused_exempt_work() {
                    self.wake.notify_waiters();
                }
            }
        }
    }

    pub(super) fn drain_fingerprint_dispatch(&self) {
        self.wake.notify_waiters();
        let drained: Vec<_> = {
            let mut guard = self.fingerprint_queue.lock();
            guard.drain(..).map(|(id, _)| id).collect()
        };
        if !drained.is_empty() {
            let mut seen = self.seen.lock();
            for id in &drained {
                super::remove_seen_entry_if_job(&mut seen, &id.ledger_id, &id.job_id);
            }
        }
        self.fingerprint_overflowed.store(false, Ordering::Release);
        self.wake.notify_waiters();
    }

    pub(super) fn register_active_fingerprint(
        &self,
        job_id: &str,
        ledger_id: &str,
        _unit: &ProbeUnit,
        control: marker::WorkControl,
    ) {
        self.active_fingerprint_controls.lock().insert(
            (job_id.to_string(), ledger_id.to_string()),
            ActiveFingerprintControl { control },
        );
    }

    pub(super) fn unregister_active_fingerprint(&self, job_id: &str, ledger_id: &str) {
        self.active_fingerprint_controls
            .lock()
            .remove(&(job_id.to_string(), ledger_id.to_string()));
    }

    pub(crate) fn abort_matching_active_fingerprints(
        &self,
        scope: &store::FingerprintCancelScope,
        cancelled_unit_keys: &[(String, String)],
    ) -> usize {
        if !scope.include_running || cancelled_unit_keys.is_empty() {
            return 0;
        }
        let cancelled_units: HashSet<(&str, &str)> = cancelled_unit_keys
            .iter()
            .map(|(job_id, file_id)| (job_id.as_str(), file_id.as_str()))
            .collect();
        let controls: Vec<marker::WorkControl> = {
            let guard = self.active_fingerprint_controls.lock();
            guard
                .iter()
                .filter(|((job_id, ledger_id), _)| {
                    cancelled_units.contains(&(job_id.as_str(), ledger_id.as_str()))
                })
                .map(|(_, entry)| entry.control.clone())
                .collect()
        };
        for control in &controls {
            control.cancel();
        }
        controls.len()
    }

    pub(crate) fn purge_cancelled_fingerprint(
        &self,
        summary: &store::FingerprintCancelSummary,
        global_fingerprint_cancel: bool,
    ) {
        if global_fingerprint_cancel {
            self.analysis_schedule.lock().clear_unstarted();
            self.drain_fingerprint_dispatch();
        }
        self.purge_cancelled_seen(&summary.cancelled_file_ids, false);
        for job_id in &summary.cancelled_job_ids {
            if let Ok(Some(job)) = self.store.get_probe_job(job_id) {
                if !job.is_active() {
                    self.unmark_job_paused_exempt(job_id);
                    super::timings::finalize_terminal_job(
                        &self.store_access(),
                        &self.timings,
                        &job,
                    );
                } else if job.kind == "marker_refresh" {
                    let _ = self.reconcile_marker_refresh_after_retirement(job_id);
                }
            }
        }
        self.wake_ready_deferred_seasons();
    }

    /// Queue an explicit pause-exempt marker detection batch for one or more
    /// file versions of an episode in a single Library transaction.
    pub(crate) fn enqueue_episode_marker_batch(
        &self,
        units: Vec<ProbeUnit>,
        reuse_cache: bool,
    ) -> MarkerDetectEnqueue {
        if units.is_empty() {
            return MarkerDetectEnqueue::Conflict;
        }
        let pause_epoch =
            self.pause_epoch_for(super::pause_exemptions::PauseQueueKind::Fingerprint);
        let sample_duration_secs = match self.store.get_scrape_config() {
            Ok(cfg) => cfg.effective.fingerprint_duration_secs,
            Err(err) => return MarkerDetectEnqueue::Failed(err),
        };
        let mut prepared = Vec::with_capacity(units.len());
        for mut unit in units {
            let ledger_id = unit.row.file.file_id.to_string();
            unit.force_fingerprint = true;
            unit.reuse_fingerprint_cache = reuse_cache;
            unit.overwrite_markers = true;
            unit.reuse_media_info_cache = true;
            let actual_version =
                crate::fingerprint_job::current_source_version(&unit.row.file.path);
            let duration = if actual_version == unit.row.file.version.source_version {
                match super::tracks::try_reusable_media_duration(
                    &self.store,
                    &ledger_id,
                    &actual_version,
                ) {
                    Ok(value) => value,
                    Err(err) => return MarkerDetectEnqueue::Failed(err),
                }
            } else {
                None
            };
            let job_kind = if duration.is_some() {
                "fingerprint_probe"
            } else {
                "media_probe"
            };
            prepared.push(PreparedEpisodeMarkerTarget {
                unit,
                ledger_id,
                job_id: uuid::Uuid::new_v4().to_string(),
                job_kind,
                media_duration_ms: duration,
                actual_version,
            });
        }
        let persisted = match self.persist_episode_marker_batch(&prepared, reuse_cache, pause_epoch)
        {
            Ok(success) => success,
            Err(BatchPersistErr::Conflict) => return MarkerDetectEnqueue::Conflict,
            Err(BatchPersistErr::Store(err)) => return MarkerDetectEnqueue::Failed(err),
        };
        self.finish_superseding_cancelled_units(&persisted.cancelled_dormant);
        if !persisted.reused_ids.is_empty() {
            self.wake.notify_waiters();
        }
        {
            let mut failures = self.last_failure.lock();
            for &idx in &persisted.created_indices {
                failures.remove(&prepared[idx].ledger_id);
            }
        }
        let mut created_set = HashSet::with_capacity(persisted.created_indices.len());
        for idx in &persisted.created_indices {
            created_set.insert(*idx);
        }
        let mut first_created_id = None;
        let mut dispatched = 0usize;
        for (idx, mut target) in prepared.into_iter().enumerate() {
            if !created_set.contains(&idx) {
                continue;
            }
            if first_created_id.is_none() {
                first_created_id = Some(target.job_id.clone());
            }
            target.unit.job_id = Some(target.job_id.clone());
            if !self.fingerprint_dispatch_paused() || self.is_job_paused_exempt(&target.job_id) {
                self.dispatch_single_episode_marker_job(
                    target.unit,
                    &target.ledger_id,
                    &target.job_id,
                    target.job_kind,
                    target.media_duration_ms,
                    target.actual_version,
                    sample_duration_secs,
                );
                dispatched += 1;
            }
        }
        if let Some(job_id) = first_created_id {
            return MarkerDetectEnqueue::Queued { job_id, dispatched };
        }
        if let Some(job_id) = persisted.reused_ids.into_iter().next() {
            return MarkerDetectEnqueue::AlreadyRunning { job_id };
        }
        MarkerDetectEnqueue::Conflict
    }

    fn persist_episode_marker_batch(
        &self,
        prepared: &[PreparedEpisodeMarkerTarget],
        reuse_cache: bool,
        pause_epoch: u64,
    ) -> Result<BatchPersistSuccess, BatchPersistErr> {
        let ledger_ids: Vec<String> = prepared.iter().map(|t| t.ledger_id.clone()).collect();
        self.store.reserve_episode_marker_batch(
            BatchPersistErr::Store,
            |store| {
                let include_fingerprint = self.fingerprint_dispatch_paused();
                let include_metadata = self.background_is_paused();
                let paused = include_metadata || include_fingerprint;
                let exempt_jobs = if paused {
                    self.paused_exempt_jobs_for_ledgers(&ledger_ids)
                } else {
                    HashSet::new()
                };
                let mut created_indices = Vec::new();
                let mut reused_ids = Vec::new();
                let mut cancelled_dormant = Vec::new();
                for (idx, target) in prepared.iter().enumerate() {
                    match persist_episode_marker_unit_in_tx(
                        store,
                        target,
                        reuse_cache,
                        include_metadata,
                        include_fingerprint,
                        &exempt_jobs,
                        &mut cancelled_dormant,
                    )? {
                        EpisodeUnitPersist::Created => created_indices.push(idx),
                        EpisodeUnitPersist::Reused(existing_id) => reused_ids.push(existing_id),
                    }
                }
                Ok(BatchPersistSuccess {
                    created_indices,
                    reused_ids,
                    cancelled_dormant,
                })
            },
            |committed| {
                for job_id in &committed.reused_ids {
                    self.mark_explicit_if_current(
                        job_id,
                        pause_epoch,
                        super::pause_exemptions::PauseQueueKind::Fingerprint,
                    );
                }
                for &idx in &committed.created_indices {
                    self.mark_explicit_if_current(
                        &prepared[idx].job_id,
                        pause_epoch,
                        super::pause_exemptions::PauseQueueKind::Fingerprint,
                    );
                }
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_single_episode_marker_job(
        &self,
        unit: ProbeUnit,
        ledger_id: &str,
        job_id: &str,
        job_kind: &str,
        media_duration_ms: Option<i64>,
        source_version: String,
        duration_secs: u32,
    ) {
        if self.should_defer_remote_dispatch(&unit.row.file.path)
            || !self.try_insert_seen(ledger_id.to_string(), job_id.to_string())
        {
            return;
        }
        if job_kind == "fingerprint_probe" {
            let id = store::ProbeDispatchId {
                job_id: job_id.to_string(),
                ledger_id: ledger_id.to_string(),
                stage: store::ProbeDispatchStage::Fingerprint,
            };
            let work = probe::FingerprintWork {
                unit,
                media_duration_ms,
                source_version,
                duration_secs,
                start_job: true,
            };
            if self.dispatch_fingerprint_work(id, work).is_err() {
                self.remove_seen_if_job(ledger_id, job_id);
                self.wake.notify_waiters();
            }
        } else if self.queue_metadata(unit).is_err() {
            self.remove_seen_if_job(ledger_id, job_id);
            self.wake.notify_waiters();
        }
    }
}

/// Both episode and season detection must pin the exact coverage selected by
/// the caller, before superseding queued work or reusing an existing job.
pub(super) fn marker_target_is_current(
    store: &store::LibraryConnection<'_>,
    unit: &ProbeUnit,
) -> Result<bool, store::StoreError> {
    let expected = &unit.row;
    let library_id = expected.file.library_id.to_string();
    let Some(live) = store.file_coverage_by_id(expected.file.file_id)? else {
        return Ok(false);
    };
    Ok(live.file.presence == domain::FilePresence::Present
        && live.file.publication == domain::FilePublication::Published
        && live.file.library_id == expected.file.library_id
        && live.file.root_id == expected.file.root_id
        && live.file.path == expected.file.path
        && live.file.kind == unit.kind
        && live.file.media_id == expected.file.media_id
        && live.file.version == expected.file.version
        && live.units.len() == 1
        && live.units == expected.units
        && store.library_accepts_work(&library_id)?
        && store.library_lifecycle_state(&library_id)? == "ready"
        && store.library_root_owning_key(std::path::Path::new(&live.path_key), unit.kind)?
            == Some((library_id, live.file.root_id)))
}

fn persist_episode_marker_unit_in_tx(
    store: &store::LibraryConnection<'_>,
    target: &PreparedEpisodeMarkerTarget,
    reuse_cache: bool,
    include_metadata: bool,
    include_fingerprint: bool,
    exempt_jobs: &HashSet<String>,
    cancelled_dormant: &mut Vec<(String, String)>,
) -> Result<EpisodeUnitPersist, BatchPersistErr> {
    if !marker_target_is_current(store, &target.unit).map_err(BatchPersistErr::Store)? {
        return Err(BatchPersistErr::Conflict);
    }
    let scope = format!("ledger:{}", target.ledger_id);
    // A still-valid existing explicit episode job is not dormant background work.
    // Check for reuse before paused supersession can cancel and replace its ID.
    if let Some(existing_id) = find_reusable_explicit_episode(store, target, &scope, reuse_cache)
        .map_err(BatchPersistErr::Store)?
    {
        return Ok(EpisodeUnitPersist::Reused(existing_id));
    }
    let first_cancelled = cancelled_dormant.len();
    if include_metadata || include_fingerprint {
        let cancelled = store
            .cancel_dormant_queued_units_for_ledgers_by_pause(
                std::slice::from_ref(&target.ledger_id),
                exempt_jobs,
                include_metadata,
                include_fingerprint,
                "superseded_by_manual_probe",
            )
            .map_err(BatchPersistErr::Store)?;
        cancelled_dormant.extend(cancelled);
    }
    let spec = store::ProbeJobUnitSpec {
        ledger_id: &target.ledger_id,
        kind: target.unit.kind.as_str(),
        force_fingerprint: true,
        reuse_fingerprint_cache: reuse_cache,
        overwrite_markers: true,
        reuse_media_info_cache: true,
    };
    let created = store
        .create_probe_job(
            &target.job_id,
            target.job_kind,
            &target.unit.row.file.media_id.to_string(),
            single_season_opt(&target.unit.row),
            &scope,
            &[spec],
        )
        .map_err(BatchPersistErr::Store)?;
    if created {
        store
            .mark_explicit_metadata_retry(&target.job_id)
            .map_err(BatchPersistErr::Store)?;
        store
            .mark_explicit_fingerprint_retry(&target.job_id)
            .map_err(BatchPersistErr::Store)?;
        for (old, ledger) in &cancelled_dormant[first_cancelled..] {
            store
                .transfer_scan_metadata_ack(old, &target.job_id, ledger)
                .map_err(BatchPersistErr::Store)?;
        }
        return Ok(EpisodeUnitPersist::Created);
    }
    match find_reusable_explicit_episode(store, target, &scope, reuse_cache)
        .map_err(BatchPersistErr::Store)?
    {
        Some(existing_id) => Ok(EpisodeUnitPersist::Reused(existing_id)),
        None => Err(BatchPersistErr::Conflict),
    }
}

fn find_reusable_explicit_episode(
    store: &store::LibraryConnection<'_>,
    target: &PreparedEpisodeMarkerTarget,
    scope: &str,
    reuse_cache: bool,
) -> Result<Option<String>, store::StoreError> {
    let file = &target.unit.row.file;
    let version = &file.version;
    if target.actual_version != version.source_version
        || target.actual_version == library::MISSING_SOURCE_VERSION
    {
        return Ok(None);
    }
    let Some(existing) = store.active_probe_job_for_scope(scope)?.filter(|job| {
        job.total == 1
            && job.media_id == file.media_id.to_string()
            && matches!(job.kind.as_str(), "media_probe" | "fingerprint_probe")
    }) else {
        return Ok(None);
    };
    // The unique active-unit index makes this the sole possible active unit
    // for the ledger. Explicit flags alone do not prove this source generation.
    let can_reuse = store
        .latest_probe_unit_for_ledger_version(&target.ledger_id, version)?
        .is_some_and(|u| {
            u.job_id == existing.id
                && u.can_satisfy_explicit_marker_request()
                && (reuse_cache || !u.reuse_fingerprint_cache)
        });
    Ok(can_reuse.then_some(existing.id))
}
