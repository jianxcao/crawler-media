use super::*;
use rusqlite::{OptionalExtension, params};

pub(super) type ParticipantRow = (
    ProbeDispatchId,
    String,
    Option<Vec<evidence::EvidenceGuard>>,
);

impl crate::LibraryConnection<'_> {
    pub(super) fn advance_probe_unit_to_analysis(
        &self,
        participant: &ProbeAnalysisParticipant,
        reference_audio: Option<&ReferenceAudioSelection>,
        reused_evidence: &[ReusedStageEvidence],
    ) -> Result<bool, StoreError> {
        if participant.dispatch.stage != ProbeDispatchStage::Fingerprint {
            return Ok(false);
        }
        if participant.dispatch.ledger_id != participant.context.target.file.file_id.to_string() {
            return Ok(false);
        }
        let ref_audio_json = match validate_reference_audio(participant, reference_audio)? {
            RefAudioCheck::Valid(pair) => pair,
            RefAudioCheck::Invalid => return Ok(false),
        };
        let tx = crate::write_tx(self.library)?;
        if !self.analysis_target_current(&participant.context)?
            || !self.analysis_evidence_matches(&participant.guards)?
        {
            return Ok(false);
        }
        for reused in reused_evidence {
            if !reused_evidence_valid_in_tx(&tx, participant, &reused.kind, reused)? {
                return Ok(false);
            }
        }
        for kind in &participant.context.required_kinds {
            if !matches!(kind.as_str(), "intro" | "outro") {
                return Ok(false);
            }
            if reused_evidence.iter().any(|r| r.kind == *kind) {
                continue;
            }
            let complete: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM probe_stage_state
                WHERE file_id=?1 AND context_key=?2 AND stage=?3 AND status IN ('succeeded','not_applicable'))",
                params![participant.dispatch.ledger_id,participant.context.capture_context_key,kind], |row| row.get(0))?;
            if !complete {
                return Ok(false);
            }
        }
        let changed = tx.execute(
            "UPDATE probe_job_units SET stage='analysis',status='queued',
            analysis_context_json=?3,analysis_claim_token=NULL,analysis_refresh_json=NULL
            WHERE job_id=?1 AND file_id=?2 AND stage='fingerprint' AND status='running'
              AND json_extract(analysis_context_json,'$.marker_target_retired') IS NULL
              AND EXISTS(SELECT 1 FROM probe_jobs WHERE id=?1 AND status IN ('queued','running'))",
            params![
                participant.dispatch.job_id,
                participant.dispatch.ledger_id,
                participant.encoded
            ],
        )?;
        if changed == 1
            && let Some((refresh_job_id, encoded_ref)) = ref_audio_json
        {
            tx.execute(
                "UPDATE probe_job_units
                 SET reference_audio_json = COALESCE(reference_audio_json, ?3)
                 WHERE job_id = ?1 AND file_id = ?2",
                params![
                    participant.dispatch.job_id,
                    participant.dispatch.ledger_id,
                    encoded_ref
                ],
            )?;
            if refresh_job_id != participant.dispatch.job_id {
                tx.execute(
                    "UPDATE probe_job_units
                     SET reference_audio_json = COALESCE(reference_audio_json, ?3)
                     WHERE job_id = ?1 AND file_id = ?2",
                    params![refresh_job_id, participant.dispatch.ledger_id, encoded_ref],
                )?;
            }
        }
        tx.commit()?;
        Ok(changed == 1)
    }

    pub(super) fn analysis_target_current(
        &self,
        context: &ProbeAnalysisContext,
    ) -> Result<bool, StoreError> {
        let expected = &context.target;
        if context.media_id != expected.file.media_id
            || !expected
                .units
                .iter()
                .any(|unit| unit.season == context.season as i32)
        {
            return Ok(false);
        }
        let Some(current) = self.file_coverage_by_id(expected.file.file_id)? else {
            return Ok(false);
        };
        let current = super::read::analysis_target(current);
        if &current != expected
            || current.file.presence != domain::FilePresence::Present
            || current.file.publication != domain::FilePublication::Published
        {
            return Ok(false);
        }
        for result in [
            crate::library_write::publish::ensure_library_writable(
                self.library,
                &expected.file.library_id.to_string(),
            ),
            crate::library_write::publish::ensure_media_writable(
                self.library,
                expected.file.media_id,
            ),
        ] {
            match result {
                Ok(()) => {}
                Err(StoreError::Protected(_)) | Err(StoreError::Missing(_)) => return Ok(false),
                Err(error) => return Err(error),
            }
        }
        let owner = crate::library_key_owner::owning_root_key(
            self.library,
            std::path::Path::new(&current.path_key),
            current.file.kind,
        )?;
        Ok(owner
            == Some((
                expected.file.library_id.to_string(),
                expected.file.root_id.clone(),
            )))
    }

    pub(super) fn pending_probe_analysis_keys(
        &self,
        after: Option<(domain::MediaId, u32)>,
        limit: usize,
    ) -> Result<Vec<(domain::MediaId, u32)>, StoreError> {
        let (media, season) = after
            .map(|(id, season)| (id.to_string(), season))
            .unwrap_or_default();
        let mut result = Vec::new();
        let (mut media, mut season) = (media, season);
        // One index seek per distinct key, never GROUP BY over the backlog.
        for _ in 0..limit {
            let same = self.next_analysis_key(&media, season, true)?;
            let next = match same {
                Some(next) => Some(next),
                None => self.next_analysis_key(&media, season, false)?,
            };
            let Some((next_media, next_season)) = next else {
                break;
            };
            result.push((next_media.parse()?, next_season));
            media = next_media;
            season = next_season;
        }
        Ok(result)
    }

    fn next_analysis_key(
        &self,
        media: &str,
        season: u32,
        same_media: bool,
    ) -> Result<Option<(String, u32)>, StoreError> {
        let predicate = if same_media {
            "json_extract(u.analysis_context_json,'$.media_id')=?1 AND json_extract(u.analysis_context_json,'$.season')>?2"
        } else {
            "json_extract(u.analysis_context_json,'$.media_id')>?1 AND ?2 IS NOT NULL"
        };
        let order = if same_media {
            "json_extract(u.analysis_context_json,'$.season'),u.job_id,u.file_id"
        } else {
            "json_extract(u.analysis_context_json,'$.media_id'),json_extract(u.analysis_context_json,'$.season'),u.job_id,u.file_id"
        };
        let sql=format!("SELECT json_extract(u.analysis_context_json,'$.media_id'),json_extract(u.analysis_context_json,'$.season')
            FROM probe_job_units u INDEXED BY probe_analysis_season
            WHERE u.stage='analysis' AND u.status='queued' AND {predicate}
            AND EXISTS(SELECT 1 FROM probe_jobs j WHERE j.id=u.job_id AND j.status IN ('queued','running'))
            ORDER BY {order} LIMIT 1");
        self.library
            .query_row(&sql, params![media, season], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()
            .map_err(Into::into)
    }

    pub(super) fn analysis_participant_rows(
        &self,
        media: domain::MediaId,
        season: u32,
        after: Option<(&str, &str)>,
        limit: usize,
        job_filter: Option<&str>,
    ) -> Result<Vec<ParticipantRow>, StoreError> {
        let _snapshot = crate::write_tx::read_tx(self.library)?;
        let (job, file) = after.unwrap_or(("", ""));
        let sql=format!("SELECT u.job_id,u.file_id,u.analysis_context_json
            FROM probe_job_units u INDEXED BY probe_analysis_season WHERE u.stage='analysis' AND u.status='queued'
            AND json_extract(u.analysis_context_json,'$.media_id')=?1
            AND json_extract(u.analysis_context_json,'$.marker_target_retired') IS NULL
            AND json_extract(u.analysis_context_json,'$.season')=?2 AND (u.job_id,u.file_id)>(?3,?4)
            AND EXISTS(SELECT 1 FROM probe_jobs j WHERE j.id=u.job_id AND j.status IN ('queued','running'))
            {} ORDER BY u.job_id,u.file_id LIMIT ?5",if job_filter.is_some(){"AND u.job_id=?6"}else{"AND ?6 IS NULL"});
        let mut statement = self.library.prepare(&sql)?;
        let rows = statement
            .query_map(
                params![
                    media.to_string(),
                    season,
                    job,
                    file,
                    limit as i64,
                    job_filter
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|(job_id, ledger_id, encoded)| {
                let context: ProbeAnalysisContext = serde_json::from_str(&encoded)?;
                let dispatch = ProbeDispatchId {
                    job_id,
                    ledger_id,
                    stage: ProbeDispatchStage::Analysis,
                };
                let guards = match self.analysis_evidence(&ProbeAnalysisRequest {
                    dispatch: dispatch.clone(),
                    target: context.target.clone(),
                    season: context.season,
                    sampling_mode: context.sampling_mode.clone(),
                    analysis_policy_key: context.analysis_policy_key.clone(),
                    analysis_policy_json: context.analysis_policy_json.clone(),
                    capture_context_key: context.capture_context_key.clone(),
                    required_kinds: context.required_kinds.clone(),
                    selected_audio_index: context.selected_audio_index,
                }) {
                    Ok(mut guards) => {
                        let is_capture_guard =
                            |id: &str| id.starts_with("sample:") || id.starts_with("cache:");
                        guards.retain(|guard| {
                            !is_capture_guard(&guard.id)
                                || context.evidence.iter().any(|(id, _)| id == &guard.id)
                        });
                        let missing = context.evidence.iter().any(|(id, _)| {
                            is_capture_guard(id) && !guards.iter().any(|guard| &guard.id == id)
                        });
                        (!missing).then_some(guards)
                    }
                    Err(StoreError::Missing(_)) => None,
                    Err(error) => return Err(error),
                };
                Ok((dispatch, encoded, guards))
            })
            .collect()
    }

    pub(super) fn claim_probe_analysis(
        &self,
        token: &str,
        participants: &[ProbeAnalysisParticipant],
    ) -> Result<bool, StoreError> {
        let tx = crate::write_tx(self.library)?;
        for participant in participants {
            if participant.dispatch.ledger_id != participant.context.target.file.file_id.to_string()
            {
                return Ok(false);
            }
            if !self.analysis_target_current(&participant.context)?
                || !self.analysis_evidence_matches(&participant.guards)?
            {
                return Ok(false);
            }
            let changed = tx.execute("UPDATE probe_job_units SET status='running',analysis_claim_token=?4
                WHERE job_id=?1 AND file_id=?2 AND analysis_context_json=?3 AND stage='analysis' AND status='queued'
                AND EXISTS(SELECT 1 FROM probe_jobs WHERE id=?1 AND status IN ('queued','running'))",
                params![participant.dispatch.job_id,participant.dispatch.ledger_id,participant.encoded,token])?;
            if changed != 1 {
                return Ok(false);
            }
        }
        tx.commit()?;
        Ok(true)
    }

    pub(super) fn requeue_probe_analysis(
        &self,
        claim: &ProbeAnalysisClaim,
    ) -> Result<(), StoreError> {
        let tx = crate::write_tx(self.library)?;
        for participant in &claim.participants {
            tx.execute("UPDATE probe_job_units SET status='queued',analysis_claim_token=NULL
                WHERE job_id=?1 AND file_id=?2 AND analysis_context_json=?3 AND analysis_claim_token=?4
                AND stage='analysis' AND status='running'",
                params![participant.dispatch.job_id,participant.dispatch.ledger_id,participant.encoded,claim.token])?;
        }
        tx.commit()?;
        Ok(())
    }
}

enum RefAudioCheck<'a> {
    Valid(Option<(&'a str, String)>),
    Invalid,
}

fn validate_reference_audio<'a>(
    participant: &ProbeAnalysisParticipant,
    reference_audio: Option<&'a ReferenceAudioSelection>,
) -> Result<RefAudioCheck<'a>, StoreError> {
    let Some(selection) = reference_audio else {
        return Ok(RefAudioCheck::Valid(None));
    };
    if selection.file_id != participant.dispatch.ledger_id
        || selection.file_version != participant.context.target.file.version
        || selection.media_id != participant.context.media_id
        || selection.season != participant.context.season
        || selection.analysis_policy_key != participant.context.analysis_policy_key
        || selection.sampling_mode != participant.context.sampling_mode
        || Some(selection.selected_audio_index) != participant.context.selected_audio_index
        || selection.source_profile_key.is_empty()
        || selection.refresh_job_id.is_empty()
    {
        return Ok(RefAudioCheck::Invalid);
    }
    Ok(RefAudioCheck::Valid(Some((
        selection.refresh_job_id.as_str(),
        serde_json::to_string(selection)?,
    ))))
}

fn reused_evidence_valid_in_tx(
    tx: &rusqlite::Connection,
    participant: &ProbeAnalysisParticipant,
    kind: &str,
    reused: &ReusedStageEvidence,
) -> Result<bool, StoreError> {
    if reused.kind != kind || !matches!(kind, "intro" | "outro") {
        return Ok(false);
    }
    if !participant
        .context
        .evidence
        .iter()
        .any(|(id, _)| id == &reused.evidence_id)
        || !participant
            .guards
            .iter()
            .any(|g| g.id == reused.evidence_id)
    {
        return Ok(false);
    }
    if let Some(sample_id) = reused.evidence_id.strip_prefix("sample:") {
        return reused_sample_valid_in_tx(tx, participant, kind, reused, sample_id);
    }
    if let Some(file_id) = reused.evidence_id.strip_prefix("cache:") {
        return reused_cache_valid_in_tx(tx, participant, kind, reused, file_id);
    }
    Ok(false)
}

fn audio_track_matches(
    source_facts: Option<&marker::CaptureSourceFacts>,
    expected_audio: Option<u32>,
    selected_audio: Option<u32>,
) -> bool {
    let Some(facts) = source_facts else {
        return false;
    };
    if let Some(expected) = expected_audio
        && facts.audio_stream_index != expected
    {
        return false;
    }
    if let Some(selected) = selected_audio
        && facts.audio_stream_index != selected
    {
        return false;
    }
    expected_audio.is_some()
}

fn reused_sample_valid_in_tx(
    tx: &rusqlite::Connection,
    participant: &ProbeAnalysisParticipant,
    kind: &str,
    reused: &ReusedStageEvidence,
    sample_id: &str,
) -> Result<bool, StoreError> {
    type SampleRow = (String, String, String, String, i64, i64, String);
    let row: Option<SampleRow> = tx
        .query_row(
            "SELECT file_id, source_version, capture_profile_key, kind, window_start_ms, window_end_ms, metrics_json
             FROM fingerprint_samples WHERE sample_id = ?1",
            params![sample_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )
        .optional()?;
    let Some((file_id, source_version, profile_key, sample_kind, start_ms, end_ms, metrics_json)) =
        row
    else {
        return Ok(false);
    };
    if file_id != participant.dispatch.ledger_id
        || source_version != participant.context.target.file.version.source_version
        || sample_kind != kind
        || profile_key != reused.source_profile_key
        || start_ms != reused.window_start_ms
        || end_ms != reused.window_end_ms
    {
        return Ok(false);
    }
    let Ok(metrics) = serde_json::from_str::<marker::CaptureMetrics>(&metrics_json) else {
        return Ok(false);
    };
    Ok(audio_track_matches(
        metrics.source_facts.as_ref(),
        reused.expected_audio_stream_index,
        participant.context.selected_audio_index,
    ))
}

fn reused_cache_valid_in_tx(
    tx: &rusqlite::Connection,
    participant: &ProbeAnalysisParticipant,
    kind: &str,
    reused: &ReusedStageEvidence,
    file_id: &str,
) -> Result<bool, StoreError> {
    if file_id != participant.dispatch.ledger_id {
        return Ok(false);
    }
    let sql = if kind == "intro" {
        "SELECT cache_key, intro_json FROM fingerprint_cache WHERE file_id = ?1"
    } else {
        "SELECT cache_key, outro_json FROM fingerprint_cache WHERE file_id = ?1"
    };
    let row: Option<(String, Option<String>)> = tx
        .query_row(sql, params![file_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let Some((cache_key, Some(cap_json))) = row else {
        return Ok(false);
    };
    if cache_key != participant.context.capture_context_key {
        return Ok(false);
    }
    let Ok(cap) = serde_json::from_str::<marker::CapturedFingerprint>(&cap_json) else {
        return Ok(false);
    };
    if cap.window.start_ms != reused.window_start_ms || cap.window.end_ms != reused.window_end_ms {
        return Ok(false);
    }
    Ok(audio_track_matches(
        cap.metrics.source_facts.as_ref(),
        reused.expected_audio_stream_index,
        participant.context.selected_audio_index,
    ))
}
