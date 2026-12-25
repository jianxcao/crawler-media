//! Independent analysis consumer; capture slots never wait for quiet time.
mod capture;
mod compute;
mod intro_search;
mod models;
mod plan_reconcile;
mod plan_sync;
mod plan_validation;
use super::{ProbeManager, ProbeUnit, season_schedule::SeasonKey};
pub(super) use capture::{CapturePlan, capture_target};
pub(super) use plan_reconcile::{
    is_budget_sampling_limit_reason, reconcile_plan_for_duration, reconciled_retry_target,
    stage_segment_kind,
};
pub(super) use plan_sync::prepare_plan;
use std::sync::{Arc, atomic::Ordering};

fn metadata_duration(
    manager: &ProbeManager,
    row: &domain::FileCoverage,
) -> Result<Option<i64>, store::StoreError> {
    Ok(manager
        .store
        .get_media_info_cache_version(&row.file.file_id.to_string())?
        .filter(|metadata| metadata.source_version == row.file.version.source_version)
        .and_then(|metadata| metadata.format_duration_ms)
        .filter(|duration| *duration > 0))
}

struct HandoffPayload {
    participant: store::ProbeAnalysisParticipant,
    reference_audio: Option<store::ReferenceAudioSelection>,
    reused_evidence: Vec<store::ReusedStageEvidence>,
}

fn build_reference_audio(
    refresh_job_id: Option<&str>,
    selected_audio_index: Option<u32>,
    request: &store::ProbeAnalysisRequest,
    facts: Option<&marker::CaptureSourceFacts>,
) -> Option<store::ReferenceAudioSelection> {
    let (refresh_id, audio_idx, facts) = (refresh_job_id?, selected_audio_index?, facts?);
    Some(store::ReferenceAudioSelection {
        refresh_job_id: refresh_id.to_string(),
        file_id: request.target.file.file_id.to_string(),
        file_version: request.target.file.version.clone(),
        media_id: request.target.file.media_id,
        season: request.season,
        analysis_policy_key: request.analysis_policy_key.clone(),
        sampling_mode: request.sampling_mode.clone(),
        selected_audio_index: audio_idx,
        source_profile_key: crate::fingerprint_job::capture_profile_key(
            &crate::fingerprint_job::profile_for_source(Some(facts)),
        ),
    })
}

fn prepare_handoff_participant(
    manager: &ProbeManager,
    unit: &ProbeUnit,
    id: &str,
    job: &str,
) -> Result<Option<HandoffPayload>, store::StoreError> {
    let plan = manager
        .store
        .active_probe_unit_for_ledger(id)?
        .and_then(|u| u.sampling_plan_json)
        .ok_or_else(|| {
            store::StoreError::Invalid("capture plan missing at analysis handoff".into())
        })?;
    let duration = metadata_duration(manager, &unit.row)?;
    let Some(plan) = capture::CapturePlan::consume(manager, unit, &plan, duration)? else {
        return Ok(None);
    };
    let selected_audio_index = manager.selected_audio_for_unit(unit);
    let key = crate::fingerprint_job::key_for_file_selected(
        &manager.store,
        &unit.row.file,
        plan.policy.full_window_duration_secs,
        duration,
        selected_audio_index,
    );
    let row = validated_handoff_row(manager, unit)?;
    let expected_kinds = if crate::fingerprint_job::outro_expected(
        duration,
        plan.policy.full_window_duration_secs,
    ) {
        vec![
            (marker::SegmentKind::Intro, store::ProbeStage::Intro),
            (marker::SegmentKind::Outro, store::ProbeStage::Outro),
        ]
    } else {
        vec![(marker::SegmentKind::Intro, store::ProbeStage::Intro)]
    };
    let base_request = store::ProbeAnalysisRequest {
        dispatch: store::ProbeDispatchId {
            job_id: job.to_string(),
            ledger_id: id.to_string(),
            stage: store::ProbeDispatchStage::Fingerprint,
        },
        target: row,
        season: super::require_episode_coordinates(&unit.row)?.0,
        sampling_mode: plan.sampling_mode.clone(),
        analysis_policy_key: crate::fingerprint_job::analysis_policy_key(&plan.policy),
        analysis_policy_json: serde_json::to_string(&plan.policy)?,
        capture_context_key: key,
        required_kinds: vec![],
        selected_audio_index,
    };
    if plan.sampling_mode == "adaptive" {
        let required = collect_required_kinds(
            manager,
            id,
            &base_request.capture_context_key,
            &plan.sampling_mode,
            &plan,
            &expected_kinds,
            None,
        )?;
        let request = store::ProbeAnalysisRequest {
            required_kinds: required,
            ..base_request
        };
        let participant = manager
            .store
            .prepare_probe_analysis(&request)?
            .select_samples(&plan.selected_samples)?;
        let facts = manager.capture_source_for_unit(unit);
        let reference_audio = build_reference_audio(
            plan.refresh_job_id.as_deref(),
            selected_audio_index,
            &request,
            facts.as_ref(),
        );
        return Ok(Some(HandoffPayload {
            participant,
            reference_audio,
            reused_evidence: Vec::new(),
        }));
    }
    prepare_full_window_handoff(
        manager,
        id,
        job,
        duration,
        &plan,
        &expected_kinds,
        base_request,
    )
    .map(Some)
}

fn validated_handoff_row(
    manager: &ProbeManager,
    unit: &ProbeUnit,
) -> Result<domain::FileCoverage, store::StoreError> {
    let row = manager
        .store
        .file_coverage_by_id(unit.row.file.file_id)?
        .ok_or_else(|| store::StoreError::Missing("analysis source missing".into()))?;
    if row.file.version != unit.row.file.version
        || row.file.path != unit.row.file.path
        || row.file.media_id != unit.row.file.media_id
        || row.file.library_id != unit.row.file.library_id
        || row.file.root_id != unit.row.file.root_id
        || row.units != unit.row.units
        || row.file.presence != domain::FilePresence::Present
        || row.file.publication != domain::FilePublication::Published
    {
        return Err(store::StoreError::Protected(
            "analysis target changed".into(),
        ));
    }
    Ok(row)
}

fn prepare_full_window_handoff(
    manager: &ProbeManager,
    id: &str,
    job: &str,
    duration: Option<i64>,
    plan: &CapturePlan,
    expected_kinds: &[(marker::SegmentKind, store::ProbeStage)],
    read_request: store::ProbeAnalysisRequest,
) -> Result<HandoffPayload, store::StoreError> {
    let file = manager
        .store
        .read_probe_analysis(&read_request)?
        .prepare()?;
    let expected_source = library::capture_source(
        &library::Tracks {
            audio: file.audio.clone(),
            ..Default::default()
        },
        read_request.selected_audio_index,
    )
    .ok();
    let hits = super::full_window::select_from_records(
        id,
        &read_request.target.file.version.source_version,
        plan.policy.full_window_duration_secs,
        file.duration_ms.or(duration),
        expected_source.as_ref(),
        file.cache.as_ref(),
        &file.samples,
        true,
        Some(job),
    );
    let guard_ids = hits.guard_ids();
    if guard_ids.is_empty() {
        return Err(store::StoreError::Missing(
            "no valid full-window evidence remains".into(),
        ));
    }
    let required = collect_required_kinds(
        manager,
        id,
        &read_request.capture_context_key,
        &plan.sampling_mode,
        plan,
        expected_kinds,
        Some(&hits),
    )?;
    let profile_key = crate::fingerprint_job::capture_profile_key(
        &crate::fingerprint_job::profile_for_source(expected_source.as_ref()),
    );
    let reused_evidence = build_reused_full_window_evidence(
        &required,
        &hits,
        &profile_key,
        expected_source.as_ref().map(|s| s.audio_stream_index),
    );
    let final_request = store::ProbeAnalysisRequest {
        required_kinds: required,
        ..read_request
    };
    let participant = manager
        .store
        .prepare_probe_analysis(&final_request)?
        .select_evidence(&guard_ids)?;
    let reference_audio = build_reference_audio(
        plan.refresh_job_id.as_deref(),
        final_request.selected_audio_index,
        &final_request,
        expected_source.as_ref(),
    );
    Ok(HandoffPayload {
        participant,
        reference_audio,
        reused_evidence,
    })
}

fn collect_required_kinds(
    manager: &ProbeManager,
    id: &str,
    key: &str,
    mode: &str,
    plan: &CapturePlan,
    expected_kinds: &[(marker::SegmentKind, store::ProbeStage)],
    full_hits: Option<&super::full_window::FullWindowHits>,
) -> Result<Vec<String>, store::StoreError> {
    let mut required = Vec::with_capacity(expected_kinds.len());
    for &(kind, stage) in expected_kinds {
        let has_valid_full_hit = full_hits.is_some_and(|hits| match kind {
            marker::SegmentKind::Intro => hits.intro.is_some(),
            marker::SegmentKind::Outro => hits.outro.is_some(),
        });
        if has_valid_full_hit {
            required.push(stage.as_str().to_string());
            continue;
        }
        let exhausted_in_plan = mode == "adaptive"
            && plan.searches.iter().any(|s| {
                s.kind == kind
                    && s.pending.is_none()
                    && s.windows.is_empty()
                    && s.terminal_reason
                        .as_deref()
                        .is_some_and(|r| r.starts_with("sampling_limit:"))
            });
        let stage_key = store::ProbeStageKey {
            ledger_id: id.to_string(),
            context_key: key.to_string(),
            stage,
        };
        let exhausted_in_store = manager
            .store
            .get_probe_stage(&stage_key)?
            .is_some_and(|st| {
                st.status == store::ProbeStageStatus::Failed
                    && (st.failure_count >= 5 || super::policy::adaptive_attempts_exhausted(&st))
            });
        if exhausted_in_plan || exhausted_in_store {
            tracing::info!(
                ledger_id = id,
                stage = stage.as_str(),
                "标记阶段已耗尽预算，仅将可用阶段交接分析"
            );
            continue;
        }
        required.push(stage.as_str().to_string());
    }
    if required.is_empty() {
        return Err(store::StoreError::Protected(
            "no analyzable marker kinds remain".into(),
        ));
    }
    Ok(required)
}

fn build_reused_full_window_evidence(
    required: &[String],
    hits: &super::full_window::FullWindowHits,
    profile_key: &str,
    expected_audio_stream_index: Option<u32>,
) -> Vec<store::ReusedStageEvidence> {
    let mut reused = Vec::new();
    for (kind, hit) in [("intro", &hits.intro), ("outro", &hits.outro)] {
        if !required.iter().any(|r| r == kind) {
            continue;
        }
        if let Some(hit) = hit {
            reused.push(store::ReusedStageEvidence {
                kind: kind.to_string(),
                evidence_id: hit.guard_id(),
                source_profile_key: profile_key.to_string(),
                window_start_ms: hit.capture().window.start_ms,
                window_end_ms: hit.capture().window.end_ms,
                expected_audio_stream_index,
            });
        }
    }
    reused
}

pub(super) fn handoff(manager: &ProbeManager, unit: &ProbeUnit) -> Result<(), store::StoreError> {
    let id = unit.row.file.file_id.to_string();
    let job = unit
        .job_id
        .as_ref()
        .ok_or_else(|| store::StoreError::Invalid("analysis job missing".into()))?;
    let Some(payload) = prepare_handoff_participant(manager, unit, &id, job)? else {
        return Ok(());
    };
    let prepared = payload.participant;
    let dirty_at = manager.clock.lock().now_ms();
    if !manager.store.advance_probe_unit_to_analysis_with_handoff(
        &prepared,
        payload.reference_audio.as_ref(),
        &payload.reused_evidence,
    )? {
        return Err(store::StoreError::Protected(
            "analysis handoff rejected".into(),
        ));
    }
    manager.remove_seen_if_job(&id, job);
    if manager.fingerprint_dispatch_paused()
        && !manager.is_job_paused_exempt(job)
        && manager.is_unit_paused_exempt(job, &id)
        && manager
            .store
            .get_probe_job(job)?
            .is_some_and(|row| row.kind == "marker_refresh")
        && manager
            .store
            .probe_analysis_job_participants(job)?
            .is_none()
    {
        manager.unmark_unit_paused_exempt(job, &id);
    }
    if !manager.fingerprint_dispatch_paused() || manager.is_dispatch_paused_exempt(job, &id) {
        observe_dirty(
            manager,
            SeasonKey {
                media_id: prepared.context().media_id,
                season: prepared.context().season,
            },
            dirty_at,
        )?;
        manager.wake.notify_waiters();
    }
    Ok(())
}

pub(super) fn season_has_paused_exempt_analysis(
    manager: &ProbeManager,
    media: domain::MediaId,
    season: u32,
) -> Result<bool, store::StoreError> {
    let mut after: Option<(String, String)> = None;
    let mut refresh_runnable = std::collections::HashMap::<String, Option<bool>>::new();
    loop {
        let rows = manager.store.probe_analysis_participants(
            media,
            season,
            after.as_ref().map(|(j, f)| (j.as_str(), f.as_str())),
            16,
        )?;
        if rows.is_empty() {
            return Ok(false);
        }
        for row in &rows {
            let job_id = &row.dispatch().job_id;
            let lid = &row.dispatch().ledger_id;
            if manager.is_unit_paused_exempt(job_id, lid) {
                return Ok(true);
            }
            let entry = match refresh_runnable.get(job_id) {
                Some(&cached) => cached,
                None => {
                    let computed = match manager.store.get_probe_job(job_id)? {
                        Some(job) if job.kind == "marker_refresh" => {
                            let ready = manager
                                .store
                                .probe_analysis_job_participants(job_id)?
                                .is_some()
                                || manager
                                    .store
                                    .probe_job_units(job_id)?
                                    .iter()
                                    .any(|u| u.status == "failed" || u.status == "partial");
                            Some(ready)
                        }
                        _ => None,
                    };
                    refresh_runnable.insert(job_id.clone(), computed);
                    computed
                }
            };
            match entry {
                None if manager.is_job_paused_exempt(job_id) => return Ok(true),
                Some(true)
                    if manager.is_job_paused_exempt(job_id)
                        || manager.job_has_unit_exemption_or_promotion(job_id) =>
                {
                    return Ok(true);
                }
                _ => {}
            }
        }
        let Some(last) = rows.last() else {
            return Ok(false);
        };
        after = Some((
            last.dispatch().job_id.clone(),
            last.dispatch().ledger_id.clone(),
        ));
    }
}

pub(super) fn season_analysis_digest(
    manager: &ProbeManager,
    media: domain::MediaId,
    season: u32,
) -> Result<Option<String>, store::StoreError> {
    let mut keys = Vec::new();
    let mut after: Option<(String, String)> = None;
    loop {
        let rows = manager.store.probe_analysis_participants(
            media,
            season,
            after.as_ref().map(|(j, f)| (j.as_str(), f.as_str())),
            16,
        )?;
        let Some(last) = rows.last() else {
            break;
        };
        after = Some((
            last.dispatch().job_id.clone(),
            last.dispatch().ledger_id.clone(),
        ));
        for row in rows {
            keys.push(row.context().context_key.clone());
        }
    }
    Ok((!keys.is_empty()).then(|| keys.join("|")))
}

fn scan_analysis_keys(
    manager: &ProbeManager,
    after: Option<(domain::MediaId, u32)>,
) -> Result<(Option<(domain::MediaId, u32)>, Vec<(SeasonKey, String)>), store::StoreError> {
    let paused = manager.fingerprint_dispatch_paused();
    if paused && !manager.has_paused_exempt_analysis_work() {
        return Ok((None, Vec::new()));
    }
    if after.is_none() && !paused {
        manager.wake_ready_deferred_seasons();
    }
    let keys = manager.store.pending_probe_analysis_keys(after, 16)?;
    let mut result = Vec::new();
    for (media, season) in &keys {
        if paused && !season_has_paused_exempt_analysis(manager, *media, *season)? {
            continue;
        }
        if let Some(digest) = season_analysis_digest(manager, *media, *season)? {
            result.push((
                SeasonKey {
                    media_id: *media,
                    season: *season,
                },
                digest,
            ));
        }
    }
    Ok((keys.last().copied(), result))
}

async fn execute_due_ticket(
    manager: &Arc<ProbeManager>,
    ticket: super::season_schedule::AnalysisTicket,
) {
    let key = ticket.key;
    let is_exempt = super::worker::step(manager, move |manager| {
        season_has_paused_exempt_analysis(manager, key.media_id, key.season).unwrap_or(false)
    })
    .await
    .unwrap_or(false);
    if !is_exempt {
        super::worker::wait_for_metadata_idle(manager).await;
    }
    let result = super::worker::step(manager, move |manager| {
        if manager.fingerprint_dispatch_paused()
            && !season_has_paused_exempt_analysis(manager, key.media_id, key.season)?
        {
            return Ok(None);
        }
        compute::run(manager, key)
    })
    .await;
    let mut continuation = None;
    match result {
        Ok(Ok(next)) => continuation = next,
        Ok(Err(error)) => {
            tracing::warn!(%error, media_id = %key.media_id, season = key.season, "分析未提交，保留持久工作")
        }
        Err(error) => tracing::error!(%error, "分析 worker 失败"),
    }
    let now = manager.clock.lock().now_ms();
    let mut schedule = manager.analysis_schedule.lock();
    schedule.finish(&ticket, now);
    if let Some((digest, unchanged)) = continuation {
        schedule.mark_dirty(
            key,
            digest,
            if unchanged {
                now.saturating_sub(2_000)
            } else {
                now
            },
        );
    }
}

pub(super) async fn run(manager: Arc<ProbeManager>) {
    let mut after = None;
    loop {
        if manager.shutting_down.load(Ordering::SeqCst) {
            break;
        }
        if manager.fingerprint_dispatch_paused() && !manager.has_paused_exempt_analysis_work() {
            after = None;
            tokio::select! {
                _ = super::worker::wait_for_shutdown(&manager) => break,
                _ = manager.wake.notified() => {},
                _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {},
            }
            continue;
        }
        match super::worker::step(&manager, move |manager| scan_analysis_keys(manager, after)).await
        {
            Ok(Ok((cursor, rows))) => {
                after = cursor;
                let now = manager.clock.lock().now_ms();
                for (key, digest) in rows {
                    manager
                        .analysis_schedule
                        .lock()
                        .mark_dirty(key, digest, now);
                }
            }
            Ok(Err(error)) => tracing::warn!(%error, "分析窗口读取失败，持久工作保持排队"),
            Err(error) => tracing::error!(%error, "分析窗口 worker 失败"),
        }
        let now = manager.clock.lock().now_ms();
        let ticket = manager.analysis_schedule.lock().take_due(now);
        if let Some(ticket) = ticket {
            execute_due_ticket(&manager, ticket).await;
            continue;
        }
        tokio::select! {
            _ = super::worker::wait_for_shutdown(&manager) => break,
            _ = manager.wake.notified() => {},
            _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {},
        }
    }
}

pub(super) fn observe_dirty(
    manager: &ProbeManager,
    key: SeasonKey,
    dirty_at: i64,
) -> Result<(), store::StoreError> {
    if let Some(digest) = season_analysis_digest(manager, key.media_id, key.season)? {
        manager
            .analysis_schedule
            .lock()
            .mark_dirty(key, digest, dirty_at);
    }
    Ok(())
}

pub(super) fn observe_dirty_participants(
    manager: &ProbeManager,
    participants: &[store::ProbeAnalysisParticipant],
) -> Result<(), store::StoreError> {
    let dirty_at = manager.clock.lock().now_ms();
    let keys = participants
        .iter()
        .map(|p| SeasonKey {
            media_id: p.context().media_id,
            season: p.context().season,
        })
        .collect::<std::collections::BTreeSet<_>>();
    for key in keys {
        observe_dirty(manager, key, dirty_at)?;
    }
    Ok(())
}
