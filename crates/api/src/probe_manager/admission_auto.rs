//! Fallible automatic intro/outro fingerprint admission.

use domain::{FilePresence, FilePublication, MediaKind};

use super::{
    ProbeManager, ProbeUnit,
    store_admission::{AdmissionGuards, AutoFingerprintGuard, PersistOutcome},
};
use crate::scrape_store::ScrapeStoreExt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoFingerprintAdmission {
    Queued,
    Covered,
    Deferred,
    SourceUnavailable,
    Ineligible,
}

enum Assessment {
    Ineligible,
    Covered,
    Deferred,
    NeedProbe {
        metadata_valid: bool,
        media_duration_ms: Option<i64>,
        sample_duration_secs: u32,
        context_key: String,
        stages: Vec<store::ProbeStage>,
    },
}

enum AutoSnapshot {
    Done(Assessment),
    CheckCache {
        media_duration_ms: Option<i64>,
        source_facts: Option<marker::CaptureSourceFacts>,
        profile_key: String,
        expected_key: String,
    },
}

impl ProbeManager {
    pub(crate) fn auto_fingerprint_now_ms(&self) -> i64 {
        self.clock.lock().now_ms()
    }

    /// Independently enqueue a single-unit TV file into the fingerprint queue when
    /// its library has automatic intro/outro fingerprinting enabled and fingerprints
    /// are still missing.
    ///
    /// Propagates transient/unexpected `StoreError`s so callers can retain pagination
    /// state or obligations instead of silently dropping work.
    pub fn enqueue_auto_fingerprint_for_file(
        &self,
        row: &domain::FileCoverage,
    ) -> Result<AutoFingerprintAdmission, store::StoreError> {
        self.admit_auto_fingerprint(row, None)
    }

    pub(crate) fn admit_auto_fingerprint(
        &self,
        row: &domain::FileCoverage,
        obligation: Option<&store::AutoFingerprintObligation>,
    ) -> Result<AutoFingerprintAdmission, store::StoreError> {
        if !matches_eligible_shape(row) {
            return Ok(AutoFingerprintAdmission::Ineligible);
        }
        let now_ms = self.clock.lock().now_ms();
        let Some(source) = crate::fingerprint_job::observe_source(&row.file.path) else {
            tracing::debug!(file_id=%row.file.file_id, "源文件暂不可读取，保留自动声纹待办");
            return Ok(AutoFingerprintAdmission::SourceUnavailable);
        };
        let source_version = source.source_version;
        if source_version != row.file.version.source_version {
            return Ok(AutoFingerprintAdmission::Ineligible);
        }
        let (metadata_valid, media_duration_ms, sample_duration_secs, context_key, stages) =
            match self.assess_auto_fingerprint_need(row, now_ms, &source_version)? {
                Assessment::Ineligible => return Ok(AutoFingerprintAdmission::Ineligible),
                Assessment::Covered => return Ok(AutoFingerprintAdmission::Covered),
                Assessment::Deferred => return Ok(AutoFingerprintAdmission::Deferred),
                Assessment::NeedProbe {
                    metadata_valid,
                    media_duration_ms,
                    sample_duration_secs,
                    context_key,
                    stages,
                } => (
                    metadata_valid,
                    media_duration_ms,
                    sample_duration_secs,
                    context_key,
                    stages,
                ),
            };
        let ledger_id = row.file.file_id.to_string();
        if self.has_seen(&ledger_id) {
            self.evict_inactive_seen_if_terminal(&ledger_id)?;
        }
        let unit = ProbeUnit {
            row: row.clone(),
            kind: MediaKind::Tv,
            force_fingerprint: true,
            reuse_fingerprint_cache: true,
            overwrite_markers: false,
            reuse_media_info_cache: true,
            marker_refresh_id: None,
            job_id: None,
        };
        let guard = AutoFingerprintGuard {
            expected: row,
            obligation,
        };
        if metadata_valid {
            let outcome = self.try_enqueue_direct_fingerprint_outcome(
                unit,
                media_duration_ms,
                source_version,
                sample_duration_secs,
                false,
                false,
                AdmissionGuards {
                    auto: Some(guard),
                    capture_retry_guard: Some(super::store_admission::CaptureRetryGuard {
                        context_key: &context_key,
                        stages: &stages,
                    }),
                    ..Default::default()
                },
            )?;
            return self.map_persist_outcome(&row.file, outcome.1);
        }
        // Duration not yet cached: create a `fingerprint_probe` job at `stage = 'metadata'`
        // with `overwrite_markers = false` so it enforces automatic optional-work admission,
        // belongs to the independent fingerprint queue, and obtains duration first.
        let outcome = self.enqueue_fingerprint_probe_with_metadata(unit, &source_version, guard)?;
        self.map_persist_outcome(&row.file, outcome)
    }

    fn evict_inactive_seen_if_terminal(&self, ledger_id: &str) -> Result<(), store::StoreError> {
        let Some(job_id) = self.seen.lock().get(ledger_id).cloned() else {
            return Ok(());
        };
        // Mirror `lifecycle::evict_inactive_seen_for_files`: never evict an
        // in-flight `try_insert_seen` whose durable job has not yet been written.
        let keep = match self.store.active_probe_unit_for_ledger(ledger_id)? {
            Some(active) => active.job_id == job_id,
            None => self.store.get_probe_job(&job_id)?.is_none(),
        };
        if !keep {
            self.remove_seen_if_job(ledger_id, &job_id);
        }
        Ok(())
    }

    fn map_persist_outcome(
        &self,
        file: &domain::LibraryFile,
        outcome: PersistOutcome,
    ) -> Result<AutoFingerprintAdmission, store::StoreError> {
        match outcome {
            PersistOutcome::Created => Ok(AutoFingerprintAdmission::Queued),
            PersistOutcome::Missing => Ok(AutoFingerprintAdmission::Ineligible),
            PersistOutcome::Rejected => {
                let ledger_id = file.file_id.to_string();
                if self
                    .store
                    .has_active_fingerprint_unit_for_ledger_version(&ledger_id, &file.version)?
                {
                    Ok(AutoFingerprintAdmission::Covered)
                } else {
                    Ok(AutoFingerprintAdmission::Deferred)
                }
            }
        }
    }

    fn assess_auto_fingerprint_need(
        &self,
        row: &domain::FileCoverage,
        now_ms: i64,
        source_version: &str,
    ) -> Result<Assessment, store::StoreError> {
        let file = &row.file;
        let ledger_id = file.file_id.to_string();
        let config = self.store.get_scrape_config()?;
        let sampling_mode = config.effective.fingerprint_sampling_mode;
        let sample_duration_secs = if sampling_mode == "adaptive" {
            marker::SamplingPolicy::default().full_window_duration_secs
        } else {
            config.effective.fingerprint_duration_secs
        };
        let selected_audio = self.selected_audio(&file.path);
        let snapshot = self.snapshot_auto_fingerprint_state(
            file,
            &ledger_id,
            now_ms,
            source_version,
            sample_duration_secs,
            selected_audio,
        )?;
        let (media_duration_ms, source_facts, profile_key, expected_key) = match snapshot {
            AutoSnapshot::Done(assessment) => return Ok(assessment),
            AutoSnapshot::CheckCache {
                media_duration_ms,
                source_facts,
                profile_key,
                expected_key,
            } => (media_duration_ms, source_facts, profile_key, expected_key),
        };
        let expectation = super::policy::CaptureExpectation {
            source_version,
            media_duration_ms,
            sample_duration_secs,
            sampling_mode: &sampling_mode,
            profile_key: &profile_key,
            expected_source: source_facts.as_ref(),
            expected_outro: crate::fingerprint_job::expected_outro_window(
                media_duration_ms,
                sample_duration_secs,
            ),
        };
        let (intro_missing, outro_missing) =
            match super::policy::capture_missing_stages(&self.store, row, &expectation) {
                Ok(stages) => stages,
                Err(error) => {
                    tracing::warn!(%error, ledger_id, "读取指纹缓存失败，暂缓自动声纹准入");
                    return Ok(Assessment::Deferred);
                }
            };
        let stages: Vec<_> =
            super::policy::required_capture_stages(intro_missing, outro_missing).collect();
        if stages.is_empty() {
            return Ok(Assessment::Covered);
        }
        let stages =
            match self.check_auto_fingerprint_stages(&ledger_id, &expected_key, &stages, now_ms)? {
                Ok(runnable) => runnable,
                Err(assessment) => return Ok(assessment),
            };
        Ok(Assessment::NeedProbe {
            metadata_valid: true,
            media_duration_ms,
            sample_duration_secs,
            context_key: expected_key,
            stages,
        })
    }

    fn snapshot_auto_fingerprint_state(
        &self,
        file: &domain::LibraryFile,
        ledger_id: &str,
        now_ms: i64,
        source_version: &str,
        sample_duration_secs: u32,
        selected_audio: Option<u32>,
    ) -> Result<AutoSnapshot, store::StoreError> {
        let library_id = file.library_id.to_string();
        self.store.library_read_snapshot(|db| {
            if !db.library_accepts_work(&library_id)? {
                return Ok::<_, store::StoreError>(AutoSnapshot::Done(Assessment::Ineligible));
            }
            let Some(lib) = db.get_library(&library_id)? else {
                return Ok(AutoSnapshot::Done(Assessment::Ineligible));
            };
            if lib.kind != MediaKind::Tv || !lib.detect_intros || !lib.enable_fingerprint {
                return Ok(AutoSnapshot::Done(Assessment::Ineligible));
            }
            let Some(live) = db.file_coverage_by_id(file.file_id)? else {
                return Ok(AutoSnapshot::Done(Assessment::Ineligible));
            };
            if !same_auto_source(file, &live) {
                return Ok(AutoSnapshot::Done(Assessment::Ineligible));
            }
            if !db
                .get_media(file.media_id)?
                .is_some_and(|media| media.kind == MediaKind::Tv)
            {
                return Ok(AutoSnapshot::Done(Assessment::Ineligible));
            }
            if db.ledger_is_missing(ledger_id)? {
                return Ok(AutoSnapshot::Done(Assessment::Ineligible));
            }
            if db.library_lifecycle_state(&library_id)? != "ready" {
                return Ok(AutoSnapshot::Done(Assessment::Deferred));
            }
            let cached_meta = db.get_media_info_cache_version(ledger_id)?;
            let metadata_valid = cached_meta.as_ref().is_some_and(|version| {
                version.source_version == source_version
                    && version.format_duration_ms.is_some_and(|d| d > 0)
            });
            let media_duration_ms = cached_meta.and_then(|version| version.format_duration_ms);
            if db.active_probe_unit_for_ledger(ledger_id)?.is_some() {
                let covered =
                    db.has_active_fingerprint_unit_for_ledger_version(ledger_id, &file.version)?;
                return Ok(AutoSnapshot::Done(if covered {
                    Assessment::Covered
                } else {
                    Assessment::Deferred
                }));
            }
            if !metadata_valid {
                let key = store::ProbeStageKey {
                    ledger_id: ledger_id.to_owned(),
                    context_key: source_version.to_owned(),
                    stage: store::ProbeStage::Metadata,
                };
                return Ok(AutoSnapshot::Done(
                    match failed_stage_assessment(db, &key, now_ms)? {
                        Some(assessment) => assessment,
                        None => Assessment::NeedProbe {
                            metadata_valid: false,
                            media_duration_ms,
                            sample_duration_secs,
                            context_key: String::new(),
                            stages: Vec::new(),
                        },
                    },
                ));
            }
            let tracks = db.get_file_meta(ledger_id)?;
            let source_facts = match super::policy::classify_audio(tracks.as_ref(), selected_audio)
            {
                super::policy::AudioAvailability::ConfirmedSilent => {
                    return Ok(AutoSnapshot::Done(Assessment::Covered));
                }
                super::policy::AudioAvailability::Ready(facts) => Some(facts),
                super::policy::AudioAvailability::TemporarilyUnavailable => None,
            };
            let profile = crate::fingerprint_job::profile_for_source(source_facts.as_ref());
            let profile_key = crate::fingerprint_job::capture_profile_key(&profile);
            let expected_key = crate::fingerprint_job::fingerprint_cache_key_with_profile(
                &file.version.source_version,
                sample_duration_secs,
                media_duration_ms,
                &profile,
            );
            Ok(AutoSnapshot::CheckCache {
                media_duration_ms,
                source_facts,
                profile_key,
                expected_key,
            })
        })?
    }

    fn check_auto_fingerprint_stages(
        &self,
        ledger_id: &str,
        expected_key: &str,
        stages: &[store::ProbeStage],
        now_ms: i64,
    ) -> Result<Result<Vec<store::ProbeStage>, Assessment>, store::StoreError> {
        self.store.library_read_snapshot(|db| {
            let mut intro_gate = None;
            let mut outro_gate = None;
            let mut gates = Vec::with_capacity(stages.len());
            for stage in stages {
                let key = store::ProbeStageKey {
                    ledger_id: ledger_id.to_owned(),
                    context_key: expected_key.to_owned(),
                    stage: *stage,
                };
                let gate = failed_stage_gate(db, &key, now_ms)?;
                match stage {
                    store::ProbeStage::Intro => intro_gate = Some(gate),
                    store::ProbeStage::Outro => outro_gate = Some(gate),
                    store::ProbeStage::Metadata => {}
                }
                gates.push(gate);
            }
            Ok::<_, store::StoreError>(match super::policy::reduce_stage_gates(gates) {
                super::policy::StageGate::Waiting(_) => Err(Assessment::Deferred),
                super::policy::StageGate::Exhausted => Err(Assessment::Ineligible),
                super::policy::StageGate::Runnable => {
                    let runnable = super::policy::runnable_capture_kinds(intro_gate, outro_gate);
                    if runnable.is_empty() {
                        Err(Assessment::Ineligible)
                    } else {
                        Ok(runnable)
                    }
                }
            })
        })?
    }

    fn enqueue_fingerprint_probe_with_metadata(
        &self,
        mut unit: ProbeUnit,
        source_version: &str,
        guard: AutoFingerprintGuard<'_>,
    ) -> Result<PersistOutcome, store::StoreError> {
        let ledger_id = unit.row.file.file_id.to_string();
        let job_id = uuid::Uuid::new_v4().to_string();
        if !self.try_insert_seen(ledger_id.clone(), job_id.clone()) {
            return Ok(PersistOutcome::Rejected);
        }
        match self.persist_single_unit_outcome_at_stage(
            &unit,
            &job_id,
            "fingerprint_probe",
            store::ProbeDispatchStage::Metadata,
            false,
            false,
            (Some(source_version), false),
            AdmissionGuards {
                auto: Some(guard),
                ..Default::default()
            },
        ) {
            Ok(PersistOutcome::Created) => {}
            Ok(outcome) => {
                self.remove_seen_if_job(&ledger_id, &job_id);
                return Ok(outcome);
            }
            Err(error) => {
                self.remove_seen_if_job(&ledger_id, &job_id);
                return Err(error);
            }
        }
        unit.job_id = Some(job_id.clone());
        if self.fingerprint_dispatch_paused()
            || self.should_defer_remote_dispatch(&unit.row.file.path)
        {
            self.remove_seen_if_job(&ledger_id, &job_id);
        } else if self.queue_metadata(unit).is_err() {
            self.remove_seen_if_job(&ledger_id, &job_id);
            self.wake.notify_waiters();
        }
        Ok(PersistOutcome::Created)
    }
}

pub(super) fn matches_eligible_shape(row: &domain::FileCoverage) -> bool {
    row.file.publication == FilePublication::Published
        && row.file.presence == FilePresence::Present
        && row.file.kind == MediaKind::Tv
        && row.units.len() == 1
}

pub(super) fn same_auto_source(
    expected: &domain::LibraryFile,
    live: &domain::FileCoverage,
) -> bool {
    matches_eligible_shape(live)
        && live.file.file_id == expected.file_id
        && live.file.library_id == expected.library_id
        && live.file.root_id == expected.root_id
        && live.file.media_id == expected.media_id
        && live.file.version == expected.version
}

fn failed_stage_gate(
    db: &store::LibraryConnection<'_>,
    key: &store::ProbeStageKey,
    now_ms: i64,
) -> Result<super::policy::StageGate, store::StoreError> {
    let Some(stage) = db.get_probe_stage(key)? else {
        return Ok(super::policy::StageGate::Runnable);
    };
    Ok(super::policy::capture_stage_gate(&stage, now_ms, false))
}

fn failed_stage_assessment(
    db: &store::LibraryConnection<'_>,
    key: &store::ProbeStageKey,
    now_ms: i64,
) -> Result<Option<Assessment>, store::StoreError> {
    Ok(match failed_stage_gate(db, key, now_ms)? {
        super::policy::StageGate::Exhausted => Some(Assessment::Ineligible),
        super::policy::StageGate::Waiting(_) => Some(Assessment::Deferred),
        super::policy::StageGate::Runnable => None,
    })
}
