//! Follow-ups may reuse only a result from the current source and assignment.
use super::*;
use rusqlite::{OptionalExtension, params};
use serde_json::Value;
use std::collections::HashSet;

pub(super) struct AnalysisHistory {
    pub(super) outcome: String,
    pub(super) job_id: String,
    sampling_plan: Option<String>,
    context: Option<String>,
    completed_analysis: bool,
}

#[derive(Deserialize)]
struct AdaptivePlan {
    sampling_mode: String,
    policy: Value,
    selected_samples: Vec<String>,
    searches: Vec<CompletedSearch>,
}

#[derive(Deserialize)]
struct CompletedSearch {
    kind: marker::SegmentKind,
    windows: Vec<marker::SampleWindow>,
    pending: Option<marker::SampleWindow>,
    pending_phase: Option<String>,
    terminal_reason: Option<String>,
}

impl AnalysisHistory {
    pub(super) fn reusable_plan(&self, current: &ProbeAnalysisContext) -> Option<&str> {
        let raw = self.sampling_plan.as_deref()?;
        if current.sampling_mode != "adaptive" {
            return Some(raw);
        }
        if !self.completed_analysis {
            return None;
        }
        let prior: ProbeAnalysisContext = serde_json::from_str(self.context.as_deref()?).ok()?;
        let plan: AdaptivePlan = serde_json::from_str(raw).ok()?;
        // This exact completed plan was consumed with the old guards. Do not
        // carry it over changing policy, audio, duration, or sample payloads.
        let policy: Value = serde_json::from_str(&current.analysis_policy_json).ok()?;
        if plan.sampling_mode != "adaptive"
            || prior.sampling_mode != current.sampling_mode
            || prior.selected_audio_index != current.selected_audio_index
            || prior.analysis_policy_key != current.analysis_policy_key
            || (!current.capture_context_key.is_empty()
                && prior.capture_context_key != current.capture_context_key)
            || (!current.required_kinds.is_empty()
                && prior.required_kinds != current.required_kinds)
            || plan.policy != policy
            || prior
                .evidence
                .iter()
                .any(|guard| !guard.0.starts_with("sample:") && !current.evidence.contains(guard))
        {
            return None;
        }
        let mut kinds = HashSet::new();
        let mut selected = HashSet::new();
        if plan.searches.is_empty()
            || plan.selected_samples.is_empty()
            || plan.searches.iter().any(|search| {
                !kinds.insert(search.kind)
                    || search.pending.is_some()
                    || search.pending_phase.is_some()
                    || (search.windows.is_empty() && search.terminal_reason.is_none())
                    || search
                        .windows
                        .iter()
                        .any(|window| window.validate().is_err())
            })
            || plan.selected_samples.iter().any(|id| {
                let guard_id = format!("sample:{id}");
                id.is_empty()
                    || !selected.insert(id)
                    || !prior
                        .evidence
                        .iter()
                        .any(|guard| guard.0 == guard_id && current.evidence.contains(guard))
            })
        {
            return None;
        }
        Some(raw)
    }
}

impl Store {
    pub fn current_probe_analysis_outcome(
        &self,
        file: &domain::LibraryFile,
    ) -> Result<Option<String>, StoreError> {
        self.with_library_read(|db| {
            Ok(db
                .current_probe_analysis_history(file)?
                .map(|row| row.outcome))
        })
    }
}

impl crate::LibraryConnection<'_> {
    pub(super) fn current_probe_analysis_history(
        &self,
        file: &domain::LibraryFile,
    ) -> Result<Option<AnalysisHistory>, StoreError> {
        // Use the version index for one latest-row seek. If that row belongs
        // to a retired assignment, its whole preceding prefix was retired too.
        self.library
            .query_row(
                "SELECT u.detection_outcome_json,u.sampling_plan_json,u.analysis_context_json,
                        u.stage='analysis' AND u.status IN ('succeeded','partial'),u.job_id
                 FROM probe_job_units u
                 WHERE u.rowid = (
                    SELECT rowid FROM probe_job_units
                    WHERE file_id=?1 AND file_revision=?2 AND source_version=?3
                    ORDER BY rowid DESC LIMIT 1
                 )
                 AND EXISTS (
                    SELECT 1 FROM library_files f WHERE f.file_id=?1
                      AND f.file_revision=?2 AND f.source_version=?3
                      AND f.media_id=?4 AND f.library_id=?5
                      AND f.presence_state='present' AND f.publication_state='published'
                 )
                 AND json_extract(u.analysis_context_json,'$.marker_target_retired') IS NULL
                 AND CASE WHEN json_valid(u.detection_outcome_json) THEN
                      json_type(u.detection_outcome_json)='object'
                      AND (json_extract(u.detection_outcome_json,'$.source_revision') IS NULL
                       OR json_extract(u.detection_outcome_json,'$.source_revision')=?2)
                      AND (json_extract(u.detection_outcome_json,'$.source_version') IS NULL
                       OR json_extract(u.detection_outcome_json,'$.source_version')=?3)
                      ELSE 0 END",
                params![
                    file.file_id.to_string(),
                    file.version.revision,
                    file.version.source_version,
                    file.media_id.to_string(),
                    file.library_id.to_string(),
                ],
                |row| {
                    Ok(AnalysisHistory {
                        outcome: row.get(0)?,
                        sampling_plan: row.get(1)?,
                        context: row.get(2)?,
                        completed_analysis: row.get(3)?,
                        job_id: row.get(4)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }
}
