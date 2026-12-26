mod covered;
pub mod retry;

use super::{Store, StoreError};
use rusqlite::{OptionalExtension, params};

pub use lease::{PlanSyncOutcome, UnitRetryLease};
pub use retry::retry_delay_ms;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeStage {
    Metadata,
    Intro,
    Outro,
}

impl ProbeStage {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Metadata => "metadata",
            Self::Intro => "intro",
            Self::Outro => "outro",
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "metadata" => Some(Self::Metadata),
            "intro" => Some(Self::Intro),
            "outro" => Some(Self::Outro),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeStageStatus {
    Pending,
    Queued,
    Running,
    Succeeded,
    Failed,
    NotApplicable,
    Cancelled,
}

impl ProbeStageStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::NotApplicable => "not_applicable",
            Self::Cancelled => "cancelled",
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "pending" => Some(Self::Pending),
            "queued" => Some(Self::Queued),
            "running" => Some(Self::Running),
            "succeeded" => Some(Self::Succeeded),
            "failed" => Some(Self::Failed),
            "not_applicable" => Some(Self::NotApplicable),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

/// Snapshot of file identity and metadata duration that justified retiring a covered stage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoveredStageEvidence {
    pub file_revision: i64,
    pub source_version: String,
    pub media_duration_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeStageKey {
    pub ledger_id: String,
    pub context_key: String,
    pub stage: ProbeStage,
}

/// Strict lower bound in the same order as due-stage admission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeRetryCursor {
    pub next_retry_at_ms: i64,
    pub key: ProbeStageKey,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProbeRetryTarget {
    pub window_start_ms: i64,
    pub window_end_ms: i64,
    pub source_profile_key: String,
    pub sampling_mode: String,
    pub phase: String,
    pub sampling_plan_json: String,
    #[serde(default)]
    pub origin_job_id: Option<String>,
    #[serde(default)]
    pub prior_attempts: usize,
    #[serde(default)]
    pub selected_audio_index: Option<u32>,
}

impl ProbeRetryTarget {
    pub fn covered_by(&self, start_ms: i64, end_ms: i64) -> bool {
        start_ms <= self.window_start_ms && end_ms >= self.window_end_ms
    }
}

#[derive(Clone, Debug)]
pub struct ProbeStageState {
    pub key: ProbeStageKey,
    pub status: ProbeStageStatus,
    pub failure_count: u32,
    pub next_retry_at_ms: Option<i64>,
    pub error_kind: Option<String>,
    pub error: Option<String>,
    pub active_job_id: Option<String>,
    pub retry_fingerprint: bool,
    pub dispatch_claim_token: Option<String>,
    pub retry_target: Option<ProbeRetryTarget>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureStageClaim {
    Claimed,
    Deferred,
    Exhausted,
    OwnershipLost,
}

impl CaptureStageClaim {
    pub fn is_claimed(self) -> bool {
        self == Self::Claimed
    }
}

#[derive(Clone, Debug)]
pub enum ProbeStageCompletion {
    Succeeded,
    Failed {
        error_kind: String,
        error: String,
    },
    NotApplicable {
        error_kind: Option<String>,
        error: Option<String>,
    },
    Cancelled {
        reason: String,
    },
}

impl Store {
    pub fn get_probe_stage(
        &self,
        key: &ProbeStageKey,
    ) -> Result<Option<ProbeStageState>, StoreError> {
        self.with_library_read(|db| db.get_probe_stage(key))
    }

    pub fn claim_probe_stage(
        &self,
        key: &ProbeStageKey,
        job_id: &str,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        self.with_library_write(|db| db.claim_probe_stage(key, job_id, now_ms))
    }

    pub fn finish_probe_stage(
        &self,
        key: &ProbeStageKey,
        job_id: &str,
        completion: &ProbeStageCompletion,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        self.with_library_write(|db| db.finish_probe_stage(key, job_id, completion, now_ms))
    }

    pub fn finish_probe_stage_with_target(
        &self,
        key: &ProbeStageKey,
        job_id: &str,
        completion: &ProbeStageCompletion,
        retry_target: Option<&ProbeRetryTarget>,
        completed_window: Option<(i64, i64)>,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        self.with_library_write(|db| {
            db.finish_probe_stage_with_target(
                key,
                job_id,
                completion,
                retry_target,
                completed_window,
                now_ms,
            )
        })
    }

    /// Claim up to `limit` due failed stages in one transaction, in
    /// `(deadline, file_id, context, stage)` order, leasing each until
    /// `now_ms + lease_ms` so the next ticks skip them while the dispatcher
    /// evaluates and queues them. A finished attempt clears the lease; an
    /// abandoned one simply becomes due again when it expires (restart-safe).
    pub fn claim_due_probe_stages(
        &self,
        now_ms: i64,
        lease_ms: i64,
        limit: usize,
    ) -> Result<Vec<ProbeStageState>, StoreError> {
        self.with_library_write(|db| db.claim_due_probe_stages(now_ms, lease_ms, limit))
    }

    /// Claim the selected queues' due stages strictly after the previous page.
    pub fn claim_due_probe_stages_for_queues(
        &self,
        now_ms: i64,
        lease_ms: i64,
        limit: usize,
        metadata: bool,
        fingerprint: bool,
        after: Option<&ProbeRetryCursor>,
    ) -> Result<Vec<ProbeStageState>, StoreError> {
        self.with_library_write(|db| {
            db.claim_due_probe_stages_for_queues(
                now_ms,
                lease_ms,
                limit,
                metadata,
                fingerprint,
                after,
            )
        })
    }

    /// Retire one stage row (superseded context, or no longer needed). Deleting
    /// it makes a late worker's job+context CAS miss, and a restart cannot revive it.
    pub fn retire_probe_stage(&self, key: &ProbeStageKey) -> Result<bool, StoreError> {
        self.with_library_write(|db| db.retire_probe_stage(key))
    }

    /// Adopt `context_key` as the file's current probe context: every other
    /// context's stage state is retired in the same short transaction.
    pub fn adopt_probe_context(
        &self,
        ledger_id: &str,
        context_key: &str,
    ) -> Result<usize, StoreError> {
        self.with_library_write(|db| db.adopt_probe_context(ledger_id, context_key))
    }

    pub fn capture_stage_block(
        &self,
        job_id: &str,
        ledger_id: &str,
        context_key: &str,
        stages: &[ProbeStage],
        now_ms: i64,
    ) -> Result<Option<CaptureStageClaim>, StoreError> {
        self.with_library_read(|db| {
            db.capture_stage_block(job_id, ledger_id, context_key, stages, now_ms)
        })
    }

    pub fn season_comparison_digest(
        &self,
        media_id: &str,
        season: u32,
    ) -> Result<Option<String>, StoreError> {
        self.with_library_read(|db| db.season_comparison_digest(media_id, season))
    }

    pub fn save_season_comparison_digest(
        &self,
        media_id: &str,
        season: u32,
        digest: &str,
        published_at_ms: i64,
    ) -> Result<(), StoreError> {
        self.with_library_write(|db| {
            db.save_season_comparison_digest(media_id, season, digest, published_at_ms)
        })
    }
}
pub(crate) fn stage_is_exhausted(
    stage: ProbeStage,
    status: &str,
    failure_count: u32,
    error_kind: Option<&str>,
    retry_target_json: Option<&str>,
) -> bool {
    if status == "not_applicable" && error_kind == Some("sampling_limit") {
        return true;
    }
    if status != "failed" {
        return false;
    }
    if failure_count >= 5 || error_kind == Some("sampling_limit") {
        return true;
    }
    if stage == ProbeStage::Metadata {
        return false;
    }
    let Some(raw) = retry_target_json else {
        return false;
    };
    let Ok(target) = serde_json::from_str::<ProbeRetryTarget>(raw) else {
        return false;
    };
    if target.sampling_mode != "adaptive" {
        return false;
    }
    let Ok(plan) = serde_json::from_str::<serde_json::Value>(&target.sampling_plan_json) else {
        return false;
    };
    let Some(max_attempts) = plan
        .pointer("/policy/max_attempts_per_kind")
        .and_then(|v| v.as_u64())
        .and_then(|v| usize::try_from(v).ok())
        .filter(|&v| v > 0)
    else {
        return false;
    };
    let kind_name = stage.as_str();
    let search = plan
        .get("searches")
        .and_then(|v| v.as_array())
        .and_then(|arr| {
            arr.iter()
                .find(|s| s.get("kind").and_then(|k| k.as_str()) == Some(kind_name))
        });
    let search_prior = search
        .and_then(|s| s.get("prior_attempts"))
        .and_then(|v| v.as_u64())
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(0);
    let search_limit_exhausted = search
        .and_then(|s| s.get("terminal_reason"))
        .and_then(|v| v.as_str())
        .is_some_and(is_budget_sampling_limit_reason);
    search_limit_exhausted || target.prior_attempts.max(search_prior) >= max_attempts
}

fn is_budget_sampling_limit_reason(reason: &str) -> bool {
    reason.contains("sampling_limit")
        && (reason.contains("Attempt budget exhausted")
            || reason.contains("retry budget exhausted")
            || reason.contains("distinct window budget exhausted")
            || reason.contains("exceeds window budget")
            || reason.contains("attempt budget exhausted"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CaptureIntent {
    FreshExplicit,
    ResumeTarget,
    Ordinary,
}

pub(crate) fn claim_probe_stage_tx(
    tx: &rusqlite::Connection,
    key: &ProbeStageKey,
    job_id: &str,
    now_ms: i64,
    same_job_reentry: bool,
    intent: CaptureIntent,
) -> Result<CaptureStageClaim, StoreError> {
    let existing: Option<(
        String,
        Option<String>,
        Option<i64>,
        u32,
        Option<String>,
        Option<String>,
    )> = tx
        .query_row(
            "SELECT status, active_job_id, next_retry_at_ms, failure_count, error_kind, retry_target_json
             FROM probe_stage_state
             WHERE file_id = ?1 AND context_key = ?2 AND stage = ?3",
            params![key.ledger_id, key.context_key, key.stage.as_str()],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?;
    match existing {
        Some((status, active_job, next_retry, failure_count, error_kind, retry_target_json)) => {
            if same_job_reentry && active_job.as_deref() == Some(job_id) && status == "running" {
                return Ok(CaptureStageClaim::Claimed);
            }
            if active_job.is_some() || status == "running" {
                return Ok(CaptureStageClaim::OwnershipLost);
            }
            if matches!(intent, CaptureIntent::Ordinary) {
                if stage_is_exhausted(
                    key.stage,
                    &status,
                    failure_count,
                    error_kind.as_deref(),
                    retry_target_json.as_deref(),
                ) {
                    return Ok(CaptureStageClaim::Exhausted);
                }
                if status == "failed"
                    && let Some(due) = next_retry
                    && due > now_ms
                {
                    return Ok(CaptureStageClaim::Deferred);
                }
            }
            let reset_prior =
                matches!(intent, CaptureIntent::FreshExplicit) && key.stage != ProbeStage::Metadata;
            let update_sql = if reset_prior {
                "UPDATE probe_stage_state
                 SET status = 'running', active_job_id = ?4, updated_at_ms = ?5,
                     dispatched_until_ms = NULL, dispatch_claim_token = NULL,
                     error_kind = NULL, error = NULL, next_retry_at_ms = NULL,
                     failure_count = 0, retry_target_json = NULL
                 WHERE file_id = ?1 AND context_key = ?2 AND stage = ?3 AND active_job_id IS NULL"
            } else {
                "UPDATE probe_stage_state
                 SET status = 'running', active_job_id = ?4, updated_at_ms = ?5,
                     dispatched_until_ms = NULL, dispatch_claim_token = NULL,
                     error_kind = CASE WHEN status = 'not_applicable' THEN NULL ELSE error_kind END,
                     error = CASE WHEN status = 'not_applicable' THEN NULL ELSE error END,
                     retry_target_json = CASE WHEN status = 'failed' THEN retry_target_json ELSE NULL END
                 WHERE file_id = ?1 AND context_key = ?2 AND stage = ?3 AND active_job_id IS NULL"
            };
            let updated = tx.execute(
                update_sql,
                params![
                    key.ledger_id,
                    key.context_key,
                    key.stage.as_str(),
                    job_id,
                    now_ms
                ],
            )?;
            Ok(if updated > 0 {
                CaptureStageClaim::Claimed
            } else {
                CaptureStageClaim::OwnershipLost
            })
        }
        None => {
            let inserted = tx.execute(
                "INSERT INTO probe_stage_state (
                     file_id, context_key, stage, status, failure_count, active_job_id, updated_at_ms
                 ) VALUES (?1, ?2, ?3, 'running', 0, ?4, ?5)",
                params![key.ledger_id, key.context_key, key.stage.as_str(), job_id, now_ms],
            )?;
            Ok(if inserted > 0 {
                CaptureStageClaim::Claimed
            } else {
                CaptureStageClaim::OwnershipLost
            })
        }
    }
}

pub(crate) fn delete_probe_stages_for_ledger(
    tx: &rusqlite::Connection,
    ledger_id: &str,
) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM probe_stage_state WHERE file_id = ?1",
        params![ledger_id],
    )?;
    Ok(())
}

fn parse_retry_target(
    raw: Option<String>,
    col: usize,
) -> rusqlite::Result<Option<ProbeRetryTarget>> {
    match raw {
        Some(json) => serde_json::from_str(&json).map(Some).map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(
                col,
                rusqlite::types::Type::Text,
                Box::new(err),
            )
        }),
        None => Ok(None),
    }
}

fn stage_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProbeStageState> {
    let stage_str: String = row.get(2)?;
    let status_str: String = row.get(3)?;
    Ok(ProbeStageState {
        key: ProbeStageKey {
            ledger_id: row.get(0)?,
            context_key: row.get(1)?,
            stage: ProbeStage::from_str(&stage_str).unwrap_or(ProbeStage::Metadata),
        },
        status: ProbeStageStatus::from_str(&status_str).unwrap_or(ProbeStageStatus::Failed),
        failure_count: row.get(4)?,
        next_retry_at_ms: row.get(5)?,
        error_kind: row.get(6)?,
        error: row.get(7)?,
        active_job_id: row.get(8)?,
        retry_fingerprint: row.get::<_, i64>(9)? != 0,
        dispatch_claim_token: row.get(10)?,
        retry_target: parse_retry_target(row.get(11)?, 11)?,
    })
}

#[path = "probe_state/connection.rs"]
mod connection;
#[path = "probe_state/lease.rs"]
mod lease;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_target_persists_and_initial_window_success_does_not_erase_it() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path().join("data")).unwrap();
        let key = ProbeStageKey {
            ledger_id: "file-1".into(),
            context_key: "ctx-1".into(),
            stage: ProbeStage::Intro,
        };
        let target = ProbeRetryTarget {
            window_start_ms: 120_000,
            window_end_ms: 420_000,
            source_profile_key: "prof-1".into(),
            sampling_mode: "adaptive".into(),
            phase: "fallback_full_window".into(),
            sampling_plan_json: "{}".into(),
            origin_job_id: Some("job-1".into()),
            prior_attempts: 2,
            selected_audio_index: Some(1),
        };
        assert!(store.claim_probe_stage(&key, "job-1", 1_000).unwrap());
        assert!(
            store
                .finish_probe_stage_with_target(
                    &key,
                    "job-1",
                    &ProbeStageCompletion::Failed {
                        error_kind: "network".into(),
                        error: "offline".into(),
                    },
                    Some(&target),
                    None,
                    1_000,
                )
                .unwrap()
        );
        let state = store.get_probe_stage(&key).unwrap().unwrap();
        assert_eq!(state.retry_target.as_ref(), Some(&target));

        // Initial 0..180s window succeeding must NOT erase failed 120..420s target.
        assert!(store.claim_probe_stage(&key, "job-2", 62_000).unwrap());
        assert!(
            store
                .finish_probe_stage_with_target(
                    &key,
                    "job-2",
                    &ProbeStageCompletion::Succeeded,
                    None,
                    Some((0, 180_000)),
                    62_000,
                )
                .unwrap()
        );
        let state = store.get_probe_stage(&key).unwrap().unwrap();
        assert_eq!(state.status, ProbeStageStatus::Failed);
        assert_eq!(state.retry_target.as_ref(), Some(&target));

        // Covering 120..420s window clears retry_target and marks Succeeded.
        assert!(store.claim_probe_stage(&key, "job-3", 63_000).unwrap());
        assert!(
            store
                .finish_probe_stage_with_target(
                    &key,
                    "job-3",
                    &ProbeStageCompletion::Succeeded,
                    None,
                    Some((120_000, 420_000)),
                    63_000,
                )
                .unwrap()
        );
        let state = store.get_probe_stage(&key).unwrap().unwrap();
        assert_eq!(state.status, ProbeStageStatus::Succeeded);
        assert!(state.retry_target.is_none());

        // Cancel clears retry_target as well.
        assert!(store.claim_probe_stage(&key, "job-4", 64_000).unwrap());
        assert!(
            store
                .finish_probe_stage_with_target(
                    &key,
                    "job-4",
                    &ProbeStageCompletion::Failed {
                        error_kind: "network".into(),
                        error: "offline".into(),
                    },
                    Some(&target),
                    None,
                    64_000,
                )
                .unwrap()
        );
        // Second failure enters the 300s tier (64_000 + 300_000 = 364_000).
        assert!(!store.claim_probe_stage(&key, "job-5", 130_000).unwrap());
        assert!(store.claim_probe_stage(&key, "job-5", 365_000).unwrap());
        assert!(
            store
                .finish_probe_stage_with_target(
                    &key,
                    "job-5",
                    &ProbeStageCompletion::Cancelled {
                        reason: "aborted".into(),
                    },
                    None,
                    None,
                    365_000,
                )
                .unwrap()
        );
        let state = store.get_probe_stage(&key).unwrap().unwrap();
        assert_eq!(state.status, ProbeStageStatus::Cancelled);
        assert!(state.retry_target.is_none());
    }

    #[test]
    fn preserve_uncovered_retry_target_distinguishes_cancelled_and_exhausted() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path().join("data")).unwrap();
        let target = ProbeRetryTarget {
            window_start_ms: 120_000,
            window_end_ms: 420_000,
            source_profile_key: "prof-1".into(),
            sampling_mode: "adaptive".into(),
            phase: "fallback_full_window".into(),
            sampling_plan_json: "{}".into(),
            origin_job_id: Some("job-1".into()),
            prior_attempts: 2,
            selected_audio_index: Some(1),
        };
        let target_json = serde_json::to_string(&target).unwrap();

        // Planted stale retry_target on a cancelled row must NOT block a new claim's success.
        let cancelled_key = ProbeStageKey {
            ledger_id: "file-cancel".into(),
            context_key: "ctx-1".into(),
            stage: ProbeStage::Intro,
        };
        assert!(
            store
                .claim_probe_stage(&cancelled_key, "j1", 1_000)
                .unwrap()
        );
        assert!(
            store
                .finish_probe_stage_with_target(
                    &cancelled_key,
                    "j1",
                    &ProbeStageCompletion::Cancelled {
                        reason: "user_cancel".into()
                    },
                    None,
                    None,
                    1_000,
                )
                .unwrap()
        );
        store
            .with_library_write(|db| {
                db.library.execute(
                    "UPDATE probe_stage_state SET retry_target_json = ?2, failure_count = 1
                     WHERE file_id = ?1",
                    params![cancelled_key.ledger_id, &target_json],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(
            store
                .claim_probe_stage(&cancelled_key, "j2", 2_000)
                .unwrap()
        );
        assert!(
            store
                .finish_probe_stage_with_target(
                    &cancelled_key,
                    "j2",
                    &ProbeStageCompletion::Succeeded,
                    None,
                    Some((0, 180_000)),
                    2_000,
                )
                .unwrap()
        );
        let st = store.get_probe_stage(&cancelled_key).unwrap().unwrap();
        assert_eq!(st.status, ProbeStageStatus::Succeeded);
        assert!(st.retry_target.is_none());

        // Exhausted row (failure_count = 5, next_retry_at_ms = NULL, error_kind = network)
        // must remain failed with its uncovered target preserved.
        let exhausted_key = ProbeStageKey {
            ledger_id: "file-exhausted".into(),
            context_key: "ctx-1".into(),
            stage: ProbeStage::Intro,
        };
        assert!(
            store
                .claim_probe_stage(&exhausted_key, "j1", 1_000)
                .unwrap()
        );
        store
            .with_library_write(|db| {
                db.library.execute(
                    "UPDATE probe_stage_state
                     SET status = 'failed', failure_count = 5, next_retry_at_ms = NULL,
                         error_kind = 'network', active_job_id = 'j1', retry_target_json = ?2
                     WHERE file_id = ?1",
                    params![exhausted_key.ledger_id, &target_json],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(
            store
                .finish_probe_stage_with_target(
                    &exhausted_key,
                    "j1",
                    &ProbeStageCompletion::Succeeded,
                    None,
                    Some((0, 180_000)),
                    2_000,
                )
                .unwrap()
        );
        let st = store.get_probe_stage(&exhausted_key).unwrap().unwrap();
        assert_eq!(st.status, ProbeStageStatus::Failed);
        assert_eq!(st.failure_count, 5);
        assert_eq!(st.retry_target.as_ref(), Some(&target));
    }
}
