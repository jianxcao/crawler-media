use super::*;
#[path = "inputs_read.rs"]
mod read;

pub(super) fn load_inputs(
    manager: &ProbeManager,
    key: SeasonKey,
    anchor: &ProbeAnalysisParticipant,
) -> Result<Inputs, store::StoreError> {
    let rows = observed_rows(manager, key)?;
    let (files, templates) = read::load(manager, key, anchor, &rows)?;
    let mut evidence = Vec::new();
    let mut references = Vec::new();
    let mut observed = Vec::new();
    let mut chapters = HashMap::new();
    for file in files {
        let id = file.participant.dispatch().ledger_id.clone();
        observed.push(file.participant.clone());
        let (selected, guard_ids) = if anchor.context().sampling_mode == "adaptive" {
            let evidence = adaptive_evidence(&file)?;
            let ids = evidence
                .iter()
                .chain(templates.references.values().filter(|e| e.ledger_id == id))
                .map(|e| e.sample_id.clone())
                .collect::<Vec<_>>();
            (evidence, ids)
        } else {
            let preferred_job = (file.participant.dispatch().ledger_id
                == anchor.dispatch().ledger_id)
                .then_some(anchor.dispatch().job_id.as_str());
            full_evidence(&file, preferred_job)?
        };
        if selected.is_empty() {
            continue;
        }
        let reference = if anchor.context().sampling_mode == "adaptive" {
            file.participant.select_samples(&guard_ids)?
        } else {
            file.participant.select_evidence(&guard_ids)?
        };
        evidence.extend(selected);
        references.push(reference);
        chapters.insert(id, file.chapters);
    }
    use sha2::{Digest, Sha256};
    let identity = references
        .iter()
        .map(|r| (&r.context().target, &r.context().evidence))
        .collect::<Vec<_>>();
    let reference_key = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&(
            identity,
            &anchor.context().analysis_policy_key
        ))?)
    );
    Ok(Inputs {
        evidence,
        references,
        observed,
        chapters,
        reference_key,
        templates,
    })
}

fn observed_rows(
    manager: &ProbeManager,
    key: SeasonKey,
) -> Result<Vec<domain::FileCoverage>, store::StoreError> {
    let mut rows = Vec::new();
    let mut cursor = None;
    loop {
        let (page, next_cursor) =
            manager
                .store
                .analysis_season_files_page(key.media_id, key.season, cursor, 16)?;
        let Some(next) = next_cursor else {
            break;
        };
        cursor = Some(next);
        for row in page {
            if row.units.len() != 1 || row.units[0].is_whole() {
                continue;
            }
            match crate::fingerprint_job::source::observe_source(&row) {
                Ok(()) => rows.push(row),
                Err(reason) if crate::fingerprint_job::source::is_file_deleted(&reason) => {}
                Err(reason) => return Err(store::StoreError::Invalid(reason)),
            }
        }
    }
    Ok(rows)
}

fn source(file: &store::ProbeAnalysisFile) -> Option<marker::CaptureSourceFacts> {
    let selected = file.participant.context().selected_audio_index;
    library::capture_source(
        &library::Tracks {
            audio: file.audio.clone(),
            ..Default::default()
        },
        selected,
    )
    .ok()
}

fn adaptive_evidence(
    file: &store::ProbeAnalysisFile,
) -> Result<Vec<marker::EpisodeEvidence>, store::StoreError> {
    let source = source(file);
    let profile = crate::fingerprint_job::capture_profile_key(
        &crate::fingerprint_job::profile_for_source(source.as_ref()),
    );
    let mut selected = Vec::new();
    for sample in &file.samples {
        if file.active_context.as_ref().is_some_and(|context| {
            !context
                .evidence
                .iter()
                .any(|(id, _)| id.strip_prefix("sample:") == Some(sample.sample_id.as_str()))
        }) || sample.capture_profile_key != profile
        {
            continue;
        }
        let capture = crate::fingerprint_job::adaptive::stored_sample_to_evidence(
            sample,
            0,
            marker::SegmentKind::Intro,
            file.duration_ms,
        )
        .capture;
        if source.is_none() || capture.metrics.source_facts.as_ref() != source.as_ref() {
            continue;
        }
        selected.push(sample);
    }
    selected.sort_by(|a, b| a.sample_id.cmp(&b.sample_id));

    let episode =
        crate::probe_manager::require_episode_coordinates(&file.participant.context().target)?.1;
    Ok(selected
        .into_iter()
        .map(|sample| {
            crate::fingerprint_job::adaptive::stored_sample_to_evidence(
                sample,
                episode,
                if sample.kind == "intro" {
                    marker::SegmentKind::Intro
                } else {
                    marker::SegmentKind::Outro
                },
                file.duration_ms,
            )
        })
        .collect())
}

fn full_evidence(
    file: &store::ProbeAnalysisFile,
    preferred_job_id: Option<&str>,
) -> Result<(Vec<marker::EpisodeEvidence>, Vec<String>), store::StoreError> {
    let row = &file.participant.context().target;
    let source = source(file);
    let id = row.file.file_id.to_string();
    let episode = crate::probe_manager::require_episode_coordinates(row)?.1;
    let policy: marker::SamplingPolicy =
        serde_json::from_str(&file.participant.context().analysis_policy_json)?;
    let active_guard_allowed = |guard_id: &str| {
        file.active_context
            .as_ref()
            .is_none_or(|context| context.evidence.iter().any(|(eid, _)| eid == guard_id))
    };
    let cache = file
        .cache
        .as_ref()
        .filter(|_| active_guard_allowed(&format!("cache:{id}")));
    let samples = file
        .samples
        .iter()
        .filter(|sample| active_guard_allowed(&format!("sample:{}", sample.sample_id)))
        .cloned()
        .collect::<Vec<_>>();
    let hits = crate::probe_manager::full_window::select_from_records(
        &id,
        &row.file.version.source_version,
        policy.full_window_duration_secs,
        file.duration_ms,
        source.as_ref(),
        cache,
        &samples,
        true,
        preferred_job_id,
    );
    let guard_ids = hits.guard_ids();
    let mut selected = Vec::new();
    for (kind, hit) in [
        (marker::SegmentKind::Intro, hits.intro),
        (marker::SegmentKind::Outro, hits.outro),
    ] {
        if let Some(hit) = hit {
            selected.push(hit.into_evidence(
                &id,
                episode,
                &row.file.version.source_version,
                kind,
                file.duration_ms,
            ));
        }
    }
    selected.sort_by(|a, b| a.sample_id.cmp(&b.sample_id));
    Ok((selected, guard_ids))
}
