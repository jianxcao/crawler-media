//! JSON projection helpers for marker rows, per-unit detection outcomes, and job diagnostics.
use axum::response::Response;
use serde_json::{Value, json};

use crate::ScrapeStoreExt;

use super::marker_store_error;

pub(super) fn build_tv_episode_rows(
    store: &crate::Store,
    rows: &[domain::FileCoverage],
    season: u32,
) -> Result<(Vec<Value>, bool), Response> {
    let mut selected = Vec::new();
    let mut targets = Vec::new();
    for row in rows {
        if row.file.presence != domain::FilePresence::Present
            || row.file.publication != domain::FilePublication::Published
        {
            continue;
        }
        let Some((unit, ep)) = row.units.iter().find_map(|u| {
            u.episode_coordinates()
                .filter(|(s, _)| *s == season)
                .map(|(_, ep)| (*u, ep))
        }) else {
            continue;
        };
        let multi_unit = row.units.len() != 1;
        targets.push(store::MarkerDiagnosticTarget {
            file_id: row.file.file_id,
            version: row.file.version.clone(),
            unit: (!multi_unit).then_some(unit),
        });
        selected.push((row, unit, ep));
    }
    let batch = store
        .batch_marker_diagnostics(&targets)
        .map_err(marker_store_error)?;
    let mut items = Vec::with_capacity(selected.len());
    let mut has_active_unit = false;
    for (row, unit, ep) in selected {
        let fid_str = row.file.file_id.to_string();
        let (entry, unit_active) = build_file_entry(&batch, row, unit, Some(season), Some(ep));
        has_active_unit |= unit_active;
        items.push((ep, fid_str, entry));
    }
    items.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok((
        items.into_iter().map(|(_, _, v)| v).collect(),
        has_active_unit,
    ))
}

pub(super) fn build_movie_rows(
    store: &crate::Store,
    rows: &[domain::FileCoverage],
) -> Result<Vec<Value>, Response> {
    let mut selected = Vec::new();
    let mut targets = Vec::new();
    for row in rows {
        if row.file.presence != domain::FilePresence::Present
            || row.file.publication != domain::FilePublication::Published
            || !row.units.contains(&domain::UnitKey::WHOLE)
        {
            continue;
        }
        let multi_unit = row.units.len() != 1;
        targets.push(store::MarkerDiagnosticTarget {
            file_id: row.file.file_id,
            version: row.file.version.clone(),
            unit: (!multi_unit).then_some(domain::UnitKey::WHOLE),
        });
        selected.push(row);
    }
    let batch = store
        .batch_marker_diagnostics(&targets)
        .map_err(marker_store_error)?;
    let mut items = Vec::with_capacity(selected.len());
    for row in selected {
        let fid_str = row.file.file_id.to_string();
        let (entry, _) = build_file_entry(&batch, row, domain::UnitKey::WHOLE, None, None);
        items.push((fid_str, entry));
    }
    items.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(items.into_iter().map(|(_, v)| v).collect())
}

fn build_file_entry(
    batch: &store::BatchMarkerDiagnostics,
    row: &domain::FileCoverage,
    unit: domain::UnitKey,
    season: Option<u32>,
    episode: Option<u32>,
) -> (Value, bool) {
    let fid_str = row.file.file_id.to_string();
    let file_name = row
        .file
        .path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty());
    let multi_unit = row.units.len() != 1;
    let duration_ms = batch
        .cached_durations_ms
        .get(&row.file.file_id)
        .copied()
        .or(row.file.duration_ms)
        .filter(|&d| d > 0);
    let marker = if multi_unit {
        None
    } else {
        batch
            .markers
            .get(&(row.file.file_id, unit))
            .map(marker_json)
    };
    let latest_unit = batch.latest_units.get(&row.file.file_id);
    let unit_active =
        latest_unit.is_some_and(|u| matches!(u.status.as_str(), "queued" | "running"));
    let detection = latest_unit.map(|u| detection_json(u, &row.file.version, multi_unit));
    (
        json!({
            "file_id": fid_str,
            "file_version": super::encode_file_version(&row.file.version),
            "file_name": file_name,
            "season": season,
            "episode": episode,
            "duration_ms": duration_ms,
            "multi_unit": multi_unit,
            "marker": marker,
            "detection": detection,
        }),
        unit_active,
    )
}

pub(super) fn marker_json(m: &store::StoredFileMarker) -> Value {
    json!({
        "intro_start_ms": m.intro_start_ms,
        "intro_end_ms": m.intro_end_ms,
        "outro_start_ms": m.outro_start_ms,
        "outro_end_ms": m.outro_end_ms,
        "source": m.source,
        "locked": m.locked,
        "updated_at": m.updated_at,
    })
}

fn detection_json(
    unit: &store::ProbeJobUnit,
    current_version: &domain::FileVersion,
    multi_unit: bool,
) -> Value {
    let parsed = unit
        .detection_outcome_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    let outcome_matches_version = parsed.as_ref().is_some_and(|doc| {
        doc.get("source_revision").and_then(Value::as_i64) == Some(current_version.revision)
            && doc.get("source_version").and_then(Value::as_str)
                == Some(current_version.source_version.as_str())
    });
    let kind_status = |key: &str| -> Option<Value> {
        if multi_unit {
            return Some(json!({
                "status": "unsupported",
                "decision": "unsupported",
                "reason": "unit_time_mapping_unsupported",
                "reason_label": "多集单文件暂不支持自动映射",
            }));
        }
        if !outcome_matches_version {
            return None;
        }
        let k = parsed.as_ref()?.get("kinds")?.get(key)?;
        let status = k.get("status").and_then(Value::as_str).unwrap_or("unknown");
        let decision = k
            .get("decision")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let reason = k.get("reason").and_then(Value::as_str);
        Some(json!({
            "status": status,
            "decision": decision,
            "reason": reason,
            "reason_label": reason_label_zh(status, reason),
        }))
    };
    json!({
        "job_id": unit.job_id,
        "stage": unit.stage.as_str(),
        "status": unit.status,
        "error": unit.error,
        "intro": kind_status("intro"),
        "outro": kind_status("outro"),
    })
}

fn reason_label_zh(status: &str, reason: Option<&str>) -> &'static str {
    if status == "verified" {
        return "声纹共识已验证";
    }
    if status == "no_match" {
        return "无匹配片段";
    }
    let Some(r) = reason else {
        return "待同季更多分集验证";
    };
    if r.contains("previous_interval_outside_complete_capture") {
        "采样未完整覆盖原标记，保留原标记"
    } else if r.contains("insufficient_episodes") || r.contains("insufficient_independent") {
        "有效同季集数不足，无法达成共识"
    } else if r.contains("conflicting") {
        "边界证据存在冲突，保留原标记"
    } else if r.contains("ambiguous") {
        "存在多组相近重复声纹，暂不自动覆盖"
    } else if r.contains("sampling_limit") || r.contains("budget") {
        "采样窗口预算已达上限"
    } else if r.contains("incomplete") || r.contains("unusable") || r.contains("timeline") {
        "音频时间轴或采样不完整"
    } else {
        "声纹候选未决，保留当前标记"
    }
}

pub(crate) fn probe_job_json_enriched(
    store: &crate::Store,
    probe: &crate::probe_manager::ProbeManager,
    job: &store::ProbeJob,
) -> Value {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default();
    let units = store.probe_job_units(&job.id).unwrap_or_default();
    let phase = if !job.is_active() {
        job.status.as_str()
    } else if units
        .iter()
        .any(|u| u.stage == store::ProbeDispatchStage::Analysis && u.status == "running")
    {
        "analyzing"
    } else if units
        .iter()
        .any(|u| u.stage == store::ProbeDispatchStage::Fingerprint && u.status == "running")
    {
        "capturing"
    } else if units
        .iter()
        .any(|u| u.stage == store::ProbeDispatchStage::Metadata && u.status == "running")
    {
        "probing_metadata"
    } else {
        "queued"
    };
    let sampling_mode = units
        .iter()
        .find_map(|u| {
            let plan: Value = serde_json::from_str(u.sampling_plan_json.as_deref()?).ok()?;
            plan.get("sampling_mode")?.as_str().map(String::from)
        })
        .or_else(|| {
            if !job.is_active() {
                return None;
            }
            store
                .get_scrape_config()
                .ok()
                .map(|c| c.effective.fingerprint_sampling_mode)
        });
    let timing = probe.timing_snapshot(&job.id);
    let (input_bytes, measurement_complete) = aggregate_input_bytes_metrics(job, timing.as_ref());
    let queue_wait_ms = job
        .started_at_ms
        .map(|start| start.saturating_sub(job.created_at_ms).max(0));
    json!({
        "id": job.id,
        "kind": job.kind,
        "season": job.season,
        "status": job.status,
        "total": job.total,
        "completed": job.completed,
        "succeeded": job.succeeded,
        "partial": job.partial,
        "failed": job.failed,
        "error": job.error,
        "elapsed_ms": job.elapsed_ms(now_ms),
        "phase": phase,
        "sampling_mode": sampling_mode,
        "queue_wait_ms": queue_wait_ms,
        "priority_wait_ms": timing.as_ref().and_then(|t| t.stage_totals.remote_gate_wait),
        "metrics": {
            "input_bytes": input_bytes,
            "measurement_complete": measurement_complete,
        },
    })
}

/// Compute `(input_bytes, measurement_complete)` in a single pass from actual capture metrics.
///
/// Active jobs never publish a final complete total. Terminal jobs publish `(Some(total), true)`
/// only when persisted attempt logs are complete AND either:
/// - every recorded physical capture attempt has known `CaptureMetrics.input_bytes` with
///   `measurement_complete == true` (covering all recorded reads, never mixing `pcm_bytes`), or
/// - cache-only zero-input evidence confirms zero reads occurred for a succeeded job.
fn aggregate_input_bytes_metrics(
    job: &store::ProbeJob,
    timing: Option<&crate::probe_manager::timings::ProbeTimingSummary>,
) -> (Option<u64>, bool) {
    if job.is_active() {
        return (None, false);
    }
    let Some(t) = timing else {
        return (None, false);
    };
    if !t.persisted_attempts_complete {
        return (None, false);
    }
    if t.capture_attempts.is_empty() {
        return if job.status == "succeeded" && job.failed == 0 && t.confirmed_zero_input_reads() {
            (Some(0), true)
        } else {
            (None, false)
        };
    }
    if (t.capture_attempts.len() as u64) < t.recorded_fingerprint_reads() {
        return (None, false);
    }
    let mut total = 0u64;
    for att in &t.capture_attempts {
        let Ok(metrics) = serde_json::from_value::<marker::CaptureMetrics>(att.metrics.clone())
        else {
            return (None, false);
        };
        if !metrics.measurement_complete {
            return (None, false);
        }
        let Some(bytes) = metrics.input_bytes else {
            return (None, false);
        };
        total = total.saturating_add(bytes);
    }
    (Some(total), true)
}

#[cfg(test)]
mod input_bytes_metrics_tests {
    use super::aggregate_input_bytes_metrics;
    use crate::fingerprint_job::benchmark::BenchmarkAttempt;
    use crate::probe_manager::timings::ProbeTimingSummary;

    fn sample_job(status: &str) -> store::ProbeJob {
        store::ProbeJob {
            id: "job-1".into(),
            kind: "marker_refresh".into(),
            media_id: "media-1".into(),
            season: Some(1),
            status: status.into(),
            total: 3,
            completed: if status == "running" { 1 } else { 3 },
            succeeded: if status == "succeeded" { 3 } else { 0 },
            failed: 0,
            partial: 0,
            error: None,
            created_at_ms: 1_000,
            started_at_ms: Some(1_010),
            finished_at_ms: if status == "running" {
                None
            } else {
                Some(2_000)
            },
        }
    }

    fn attempt_with(input_bytes: Option<u64>, measurement_complete: bool) -> BenchmarkAttempt {
        let metrics = marker::CaptureMetrics {
            pcm_bytes: 99_999,
            input_bytes,
            measurement_complete,
            ..Default::default()
        };
        BenchmarkAttempt {
            operation: "audio_capture".into(),
            success: true,
            duration_ms: Some(10),
            error_kind: None,
            metrics: serde_json::to_value(metrics).unwrap(),
        }
    }

    #[test]
    fn attempt_log_read_failure_and_active_job_never_report_complete() {
        let mut t = ProbeTimingSummary::default();
        t.persisted_attempts_complete = false;
        t.capture_attempts = vec![attempt_with(Some(64), true); 6];
        assert_eq!(
            aggregate_input_bytes_metrics(&sample_job("succeeded"), Some(&t)),
            (None, false),
            "persisted_attempts_complete=false (read failure) must force (None, false)"
        );

        t.persisted_attempts_complete = true;
        assert_eq!(
            aggregate_input_bytes_metrics(&sample_job("running"), Some(&t)),
            (None, false),
            "active job must never report final total"
        );
        assert_eq!(
            aggregate_input_bytes_metrics(&sample_job("succeeded"), Some(&t)),
            (Some(384), true),
            "complete terminal attempts sum input_bytes only (never pcm_bytes)"
        );
    }

    #[test]
    fn empty_attempts_without_cache_evidence_stay_incomplete() {
        let mut t = ProbeTimingSummary::default();
        t.persisted_attempts_complete = true;
        assert_eq!(
            aggregate_input_bytes_metrics(&sample_job("succeeded"), Some(&t)),
            (None, false)
        );
        assert_eq!(
            aggregate_input_bytes_metrics(&sample_job("succeeded"), None),
            (None, false)
        );
    }
}
