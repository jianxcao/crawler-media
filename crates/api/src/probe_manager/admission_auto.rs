//! Fallible automatic intro/outro fingerprint admission.

use domain::{FilePresence, FilePublication, MediaKind};

use super::{ProbeManager, ProbeUnit, store_admission::PersistOutcome};
use crate::scrape_store::ScrapeStoreExt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoFingerprintAdmission {
    Queued,
    Covered,
    Deferred,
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
    },
}

impl ProbeManager {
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
        if !matches_eligible_shape(row) {
            return Ok(AutoFingerprintAdmission::Ineligible);
        }
        let now_ms = self.clock.lock().now_ms();
        let source_version = crate::fingerprint_job::current_source_version(&row.file.path);
        if source_version == library::MISSING_SOURCE_VERSION
            || source_version != row.file.version.source_version
        {
            return Ok(AutoFingerprintAdmission::Ineligible);
        }
        let (metadata_valid, media_duration_ms, sample_duration_secs) =
            match self.assess_auto_fingerprint_need(row, now_ms, &source_version)? {
                Assessment::Ineligible => return Ok(AutoFingerprintAdmission::Ineligible),
                Assessment::Covered => return Ok(AutoFingerprintAdmission::Covered),
                Assessment::Deferred => return Ok(AutoFingerprintAdmission::Deferred),
                Assessment::NeedProbe {
                    metadata_valid,
                    media_duration_ms,
                    sample_duration_secs,
                } => (metadata_valid, media_duration_ms, sample_duration_secs),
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
        if metadata_valid {
            let outcome = self.try_enqueue_direct_fingerprint_outcome(
                unit,
                media_duration_ms,
                source_version,
                sample_duration_secs,
                false,
                false,
                Some(row),
            )?;
            return self.map_persist_outcome(&row.file, outcome.1);
        }
        // Duration not yet cached: create a `fingerprint_probe` job at `stage = 'metadata'`
        // with `overwrite_markers = false` so it enforces automatic optional-work admission,
        // belongs to the independent fingerprint queue, and obtains duration first.
        let outcome = self.enqueue_fingerprint_probe_with_metadata(unit, &source_version, row)?;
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
        let library_id = file.library_id.to_string();
        let config = self.store.get_scrape_config()?;
        let sample_duration_secs = if config.effective.fingerprint_sampling_mode == "adaptive" {
            marker::SamplingPolicy::default().full_window_duration_secs
        } else {
            config.effective.fingerprint_duration_secs
        };
        enum Snapshot {
            Done(Assessment),
            CheckCache {
                media_duration_ms: Option<i64>,
                expected_key: String,
            },
        }
        let snapshot = self.store.library_read_snapshot(|db| {
            if !db.library_accepts_work(&library_id)? {
                return Ok::<_, store::StoreError>(Snapshot::Done(Assessment::Ineligible));
            }
            let Some(lib) = db.get_library(&library_id)? else {
                return Ok(Snapshot::Done(Assessment::Ineligible));
            };
            if lib.kind != MediaKind::Tv || !lib.detect_intros || !lib.enable_fingerprint {
                return Ok(Snapshot::Done(Assessment::Ineligible));
            }
            let Some(live) = db.file_coverage_by_id(file.file_id)? else {
                return Ok(Snapshot::Done(Assessment::Ineligible));
            };
            if !same_auto_source(file, &live) {
                return Ok(Snapshot::Done(Assessment::Ineligible));
            }
            if !db
                .get_media(file.media_id)?
                .is_some_and(|media| media.kind == MediaKind::Tv)
            {
                return Ok(Snapshot::Done(Assessment::Ineligible));
            }
            if db.ledger_is_missing(&ledger_id)? {
                return Ok(Snapshot::Done(Assessment::Ineligible));
            }
            if db.library_lifecycle_state(&library_id)? != "ready" {
                return Ok(Snapshot::Done(Assessment::Deferred));
            }
            let cached_meta = db.get_media_info_cache_version(&ledger_id)?;
            let metadata_valid = cached_meta.as_ref().is_some_and(|version| {
                version.source_version == source_version
                    && version.format_duration_ms.is_some_and(|d| d > 0)
            });
            let media_duration_ms = cached_meta.and_then(|version| version.format_duration_ms);
            if db.active_probe_unit_for_ledger(&ledger_id)?.is_some() {
                let covered =
                    db.has_active_fingerprint_unit_for_ledger_version(&ledger_id, &file.version)?;
                return Ok(Snapshot::Done(if covered {
                    Assessment::Covered
                } else {
                    Assessment::Deferred
                }));
            }
            if !metadata_valid {
                let key = store::ProbeStageKey {
                    ledger_id: ledger_id.clone(),
                    context_key: source_version.to_owned(),
                    stage: store::ProbeStage::Metadata,
                };
                return Ok(Snapshot::Done(
                    match failed_stage_assessment(db, &key, now_ms)? {
                        Some(assessment) => assessment,
                        None => Assessment::NeedProbe {
                            metadata_valid: false,
                            media_duration_ms,
                            sample_duration_secs,
                        },
                    },
                ));
            }
            let source_facts = match db.get_file_meta(&ledger_id)? {
                Some(tracks) => library::capture_source(&tracks, None).ok(),
                None => None,
            };
            let expected_key = crate::fingerprint_job::fingerprint_cache_key_with_profile(
                &file.version.source_version,
                sample_duration_secs,
                media_duration_ms,
                &crate::fingerprint_job::profile_for_source(source_facts.as_ref()),
            );
            Ok(Snapshot::CheckCache {
                media_duration_ms,
                expected_key,
            })
        })??;

        let (media_duration_ms, expected_key) = match snapshot {
            Snapshot::Done(assessment) => return Ok(assessment),
            Snapshot::CheckCache {
                media_duration_ms,
                expected_key,
            } => (media_duration_ms, expected_key),
        };
        let outro_expected = media_duration_ms
            .filter(|duration| *duration > 0)
            .is_some_and(|duration| {
                duration / 1000 > i64::from(sample_duration_secs.saturating_add(30))
            });
        let cached = self.store.get_fingerprint_cache(&ledger_id)?;
        let intro_missing = cached
            .as_ref()
            .is_none_or(|entry| entry.cache_key != expected_key || entry.intro.words.is_empty());
        let outro_missing = outro_expected
            && cached.as_ref().is_none_or(|entry| {
                entry.cache_key != expected_key
                    || entry
                        .outro
                        .as_ref()
                        .is_none_or(|capture| capture.words.is_empty())
            });
        if !intro_missing && !outro_missing {
            return Ok(Assessment::Covered);
        }
        if !intro_missing && outro_missing {
            let key = store::ProbeStageKey {
                ledger_id,
                context_key: expected_key.clone(),
                stage: store::ProbeStage::Outro,
            };
            if let Some(assessment) = self
                .store
                .library_read_snapshot(|db| failed_stage_assessment(db, &key, now_ms))??
            {
                return Ok(assessment);
            }
        }
        Ok(Assessment::NeedProbe {
            metadata_valid: true,
            media_duration_ms,
            sample_duration_secs,
        })
    }

    fn enqueue_fingerprint_probe_with_metadata(
        &self,
        mut unit: ProbeUnit,
        source_version: &str,
        expected: &domain::FileCoverage,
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
            Some(expected),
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

fn failed_stage_assessment(
    db: &store::LibraryConnection<'_>,
    key: &store::ProbeStageKey,
    now_ms: i64,
) -> Result<Option<Assessment>, store::StoreError> {
    let Some(stage) = db.get_probe_stage(key)? else {
        return Ok(None);
    };
    if stage.status != store::ProbeStageStatus::Failed {
        return Ok(None);
    }
    if stage.failure_count >= 5 {
        return Ok(Some(Assessment::Ineligible));
    }
    if stage
        .next_retry_at_ms
        .is_some_and(|next_retry_at_ms| next_retry_at_ms > now_ms)
    {
        return Ok(Some(Assessment::Deferred));
    }
    Ok(None)
}
