use super::*;
use crate::{FingerprintCacheEntry, StoredFingerprintSample};

/// Owned raw facts from one Library snapshot. Decoding and semantic identity
/// preparation must happen after the enclosing snapshot has been released.
pub struct ProbeAnalysisRead {
    request: ProbeAnalysisRequest,
    guards: Vec<evidence::EvidenceGuard>,
    samples: Vec<crate::fingerprint_samples::FingerprintSampleRead>,
    active_context: Option<String>,
}

pub struct ProbeAnalysisFile {
    pub participant: ProbeAnalysisParticipant,
    pub samples: Vec<StoredFingerprintSample>,
    pub cache: Option<FingerprintCacheEntry>,
    pub active_context: Option<ProbeAnalysisContext>,
    pub duration_ms: Option<i64>,
    pub audio: Vec<library::AudioTrack>,
    pub chapters: Vec<library::ChapterMarker>,
}

impl ProbeAnalysisRead {
    pub fn apply_selected_audio(&mut self, selected_audio_index: Option<u32>) {
        self.request.selected_audio_index = selected_audio_index;
    }

    pub fn audio_tracks(&self) -> Result<Vec<library::AudioTrack>, StoreError> {
        let details = self
            .guards
            .iter()
            .find(|guard| guard.id.starts_with("details:"));
        let detail = |index| {
            details
                .and_then(|guard| guard.values.get(index))
                .and_then(Option::as_deref)
        };
        let current_metadata = detail(1)
            == Some(self.request.target.file.version.source_version.as_str())
            && detail(2)
                .and_then(|raw| raw.parse::<i64>().ok())
                .is_some_and(|version| version >= crate::library::CURRENT_TRACKS_VERSION);
        if current_metadata {
            detail(3)
                .map(serde_json::from_str)
                .transpose()
                .map(Option::unwrap_or_default)
                .map_err(Into::into)
        } else {
            Ok(vec![])
        }
    }

    pub fn prepare(mut self) -> Result<ProbeAnalysisFile, StoreError> {
        let details = self
            .guards
            .iter()
            .find(|guard| guard.id.starts_with("details:"));
        let detail = |index| {
            details
                .and_then(|guard| guard.values.get(index))
                .and_then(Option::as_deref)
        };
        let current_metadata = detail(1)
            == Some(self.request.target.file.version.source_version.as_str())
            && detail(2)
                .and_then(|raw| raw.parse::<i64>().ok())
                .is_some_and(|version| version >= crate::library::CURRENT_TRACKS_VERSION);
        let duration_ms = if current_metadata {
            detail(5)
                .map(|raw| {
                    raw.parse::<i64>()
                        .map_err(|e| StoreError::Invalid(e.to_string()))
                })
                .transpose()?
                .filter(|value| *value > 0)
        } else {
            None
        };
        let audio = self.audio_tracks()?;
        let chapters = detail(4)
            .map(serde_json::from_str)
            .transpose()?
            .unwrap_or_default();
        let cache = self
            .guards
            .iter()
            .find(|guard| guard.id.starts_with("cache:"))
            .map(|guard| {
                let value = |index| {
                    guard
                        .values
                        .get(index)
                        .and_then(Option::as_deref)
                        .ok_or_else(|| StoreError::Invalid("analysis cache field missing".into()))
                };
                Ok::<_, StoreError>(FingerprintCacheEntry {
                    cache_key: value(0)?.to_owned(),
                    algorithm_version: value(1)?
                        .parse()
                        .map_err(|e: std::num::ParseIntError| StoreError::Invalid(e.to_string()))?,
                    sample_duration_secs: value(2)?
                        .parse()
                        .map_err(|e: std::num::ParseIntError| StoreError::Invalid(e.to_string()))?,
                    media_duration_ms: guard.values[3]
                        .as_deref()
                        .map(|v| {
                            v.parse().map_err(|e: std::num::ParseIntError| {
                                StoreError::Invalid(e.to_string())
                            })
                        })
                        .transpose()?,
                    intro: serde_json::from_str(value(4)?)?,
                    outro: guard.values[5]
                        .as_deref()
                        .map(serde_json::from_str)
                        .transpose()?,
                })
            })
            .transpose()?;
        let active_context: Option<ProbeAnalysisContext> = self
            .active_context
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok());
        if let Some(active) = &active_context {
            self.request.selected_audio_index = active.selected_audio_index;
        }
        let samples = self
            .samples
            .into_iter()
            .map(|sample| sample.decode())
            .collect::<Result<Vec<_>, _>>()?;
        let participant = prepare_participant(&self.request, self.guards)?;
        Ok(ProbeAnalysisFile {
            participant,
            samples,
            cache,
            active_context,
            duration_ms,
            audio,
            chapters,
        })
    }
}

impl Store {
    pub fn read_probe_analysis(
        &self,
        request: &ProbeAnalysisRequest,
    ) -> Result<ProbeAnalysisRead, StoreError> {
        use rusqlite::OptionalExtension;
        self.with_library_read(|db| {
            let _snapshot = crate::read_tx(db.library)?;
            let guards = db.analysis_evidence(request)?;
            let samples = guards
                .iter()
                .filter_map(|guard| guard.id.strip_prefix("sample:"))
                .map(|id| {
                    db.fingerprint_sample_read(id)?
                        .ok_or_else(|| StoreError::Missing("analysis sample disappeared".into()))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let active_context = db
                .library
                .query_row(
                    "SELECT analysis_context_json FROM probe_job_units
                WHERE file_id=?1 AND stage='analysis' AND status IN ('queued','running')",
                    [request.target.file.file_id.to_string()],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten();
            Ok(ProbeAnalysisRead {
                request: request.clone(),
                guards,
                samples,
                active_context,
            })
        })
    }

    pub fn has_pending_initial_season_captures(
        &self,
        media_id: domain::MediaId,
        season: u32,
    ) -> Result<bool, StoreError> {
        self.with_library_read(|db| {
            has_pending_initial_season_captures_in_conn(db.library, media_id, season)
        })
    }

    pub fn probe_unit_sampling_plan_json(
        &self,
        job_id: &str,
        ledger_id: &str,
    ) -> Result<Option<String>, StoreError> {
        use rusqlite::OptionalExtension;
        self.with_library_read(|db| {
            db.library
                .query_row(
                    "SELECT sampling_plan_json FROM probe_job_units WHERE job_id=?1 AND file_id=?2",
                    rusqlite::params![job_id, ledger_id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()
                .map(Option::flatten)
                .map_err(Into::into)
        })
    }

    pub fn probe_unit_analysis_context_json(
        &self,
        job_id: &str,
        ledger_id: &str,
    ) -> Result<Option<String>, StoreError> {
        use rusqlite::OptionalExtension;
        self.with_library_read(|db| {
            db.library
                .query_row(
                    "SELECT analysis_context_json FROM probe_job_units
                     WHERE job_id=?1 AND file_id=?2 AND analysis_context_json IS NOT NULL",
                    rusqlite::params![job_id, ledger_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(Into::into)
        })
    }
}

pub(super) fn has_pending_initial_season_captures_in_conn(
    conn: &rusqlite::Connection,
    media_id: domain::MediaId,
    season: u32,
) -> Result<bool, StoreError> {
    use rusqlite::OptionalExtension;
    let pending: Option<i64> = conn
        .query_row(
            "SELECT 1
             FROM probe_job_units u
             JOIN probe_jobs j ON j.id = u.job_id
             JOIN library_files f ON f.file_id = u.file_id
             JOIN library_file_units lfu ON lfu.file_id = f.file_id
             JOIN libraries l ON l.library_id = f.library_id
             JOIN library_roots r ON r.root_id = f.root_id AND r.enabled = 1
             WHERE lfu.media_id = ?1
               AND lfu.season = ?2
               AND lfu.episode >= 0
               AND (SELECT COUNT(*) FROM library_file_units c WHERE c.file_id = f.file_id) = 1
               AND u.stage IN ('metadata', 'fingerprint')
               AND NOT (u.stage = 'metadata' AND COALESCE(u.error, '') LIKE 'fingerprint_handoff_cancelled:%')
               AND u.status IN ('queued', 'running')
               AND j.status IN ('queued', 'running')
               AND f.presence_state = 'present'
               AND f.publication_state = 'published'
               AND l.lifecycle_state = 'ready'
               AND (u.force_fingerprint != 0 OR (l.detect_intros = 1 AND l.enable_fingerprint = 1))
               AND NOT EXISTS (
                   SELECT 1 FROM library_removals lr WHERE lr.library_id = f.library_id
               )
               AND NOT EXISTS (
                   SELECT 1 FROM fingerprint_samples fs
                   WHERE fs.file_id = f.file_id
                     AND fs.source_version = f.source_version
                     AND fs.kind = 'intro'
                     AND (u.reuse_fingerprint_cache != 0 OR fs.captured_job_id = u.job_id)
               )
             LIMIT 1",
            rusqlite::params![media_id.to_string(), i64::from(season)],
            |row| row.get(0),
        )
        .optional()?;
    Ok(pending.is_some())
}

/// Artwork paths describe the display, not the media bytes or analysis target.
pub(super) fn analysis_target(mut target: domain::FileCoverage) -> domain::FileCoverage {
    target.file.poster_path = None;
    target.file.backdrop_path = None;
    target.file.still_path = None;
    target
}

pub(super) fn prepare_participant(
    request: &ProbeAnalysisRequest,
    guards: Vec<evidence::EvidenceGuard>,
) -> Result<ProbeAnalysisParticipant, StoreError> {
    let mut context = ProbeAnalysisContext {
        context_key: String::new(),
        media_id: request.target.file.media_id,
        target: analysis_target(request.target.clone()),
        season: request.season,
        sampling_mode: request.sampling_mode.clone(),
        analysis_policy_key: request.analysis_policy_key.clone(),
        analysis_policy_json: request.analysis_policy_json.clone(),
        capture_context_key: request.capture_context_key.clone(),
        required_kinds: request.required_kinds.clone(),
        selected_audio_index: request.selected_audio_index,
        evidence: guards
            .iter()
            .map(|guard| Ok((guard.id.clone(), guard.identity()?)))
            .collect::<Result<_, StoreError>>()?,
    };
    context.context_key = digest(&context)?;
    let encoded = serde_json::to_string(&context)?;
    Ok(ProbeAnalysisParticipant {
        dispatch: request.dispatch.clone(),
        context,
        encoded,
        guards,
    })
}
