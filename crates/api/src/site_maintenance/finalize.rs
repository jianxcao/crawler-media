use domain::SiteId;
use indexer::{IndexerError, MaintenanceAction, MaintenanceOutcome, MaintenanceState};
use store::{
    FinalizeSiteMaintenanceReceipt, SiteMaintenanceReceipt, SiteMaintenanceState, SiteObservation,
};

use super::{MaintenanceError, MaintenanceExecutionResult, with_maintenance_store};
use crate::management::ApiState;

struct FinalizeContext<'a> {
    state: &'a ApiState,
    observed: &'a SiteObservation,
    action: MaintenanceAction,
    receipt: &'a SiteMaintenanceReceipt,
    done_now: i64,
    foreground: bool,
}

impl FinalizeContext<'_> {
    fn site_id(&self) -> SiteId {
        self.observed.site().id
    }

    fn mark(
        &self,
        outcome_state: &str,
        receipt_state: SiteMaintenanceState,
        outcome_tag: &str,
        evidence: String,
    ) -> Result<Result<SiteMaintenanceReceipt, store::StoreError>, axum::response::Response> {
        persist_maintenance_receipt_with_event(
            self.state,
            self.site_id(),
            self.action,
            self.receipt,
            outcome_state,
            receipt_state,
            outcome_tag,
            evidence,
            self.done_now,
            self.foreground,
        )
    }

    fn mark_logged(
        &self,
        outcome_state: &str,
        receipt_state: SiteMaintenanceState,
        outcome_tag: &str,
        evidence: String,
    ) -> Result<bool, axum::response::Response> {
        match self.mark(outcome_state, receipt_state, outcome_tag, evidence)? {
            Ok(_) => Ok(true),
            Err(err) => {
                tracing::warn!(
                    site_id = %self.site_id(),
                    action = self.action.as_str(),
                    receipt_id = %self.receipt.receipt_id,
                    outcome = outcome_tag,
                    error = %err,
                    "Failed finalizing site maintenance receipt"
                );
                Ok(false)
            }
        }
    }
}

fn clean_evidence(s: &str) -> String {
    if s.is_empty() {
        String::new()
    } else {
        hooks::sanitize_reason(s)
    }
}

fn apply_captured_cookies(
    state: &ApiState,
    observed: &SiteObservation,
    session_capture: Option<&str>,
    foreground: bool,
) -> Result<(), axum::response::Response> {
    let site = observed.site();
    let Some(token) = session_capture else {
        return Ok(());
    };
    let Some(record) = state.plugins.ports().take_captured_cookies(token) else {
        return Ok(());
    };
    if record.site_id != site.id
        || record.credential_epoch != observed.credential_epoch().storage_key()
        || !net_guard::normalize_url(&site.url, true).is_ok_and(|u| u.origin == record.origin)
    {
        return Ok(());
    }
    let merged = record
        .merged_cookie
        .or_else(|| hooks::merge_set_cookies(site.cookie.as_deref(), &record.set_cookies));
    if let Some(cookie) = merged {
        match with_maintenance_store(state, foreground, |s| {
            s.save_site_if_current(observed, Some(&cookie))
        })? {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!(
                    site_id = %site.id,
                    "Site changed during maintenance cookie CAS; preserving manual credentials and completed receipt"
                );
            }
            Err(e) => {
                tracing::warn!(site_id = %site.id, error = %e, "Failed saving captured maintenance cookie");
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn persist_maintenance_receipt_with_event(
    state: &ApiState,
    site_id: SiteId,
    action: MaintenanceAction,
    receipt: &SiteMaintenanceReceipt,
    outcome_state: &str,
    receipt_state: SiteMaintenanceState,
    outcome_tag: &str,
    evidence: String,
    done_now: i64,
    foreground: bool,
) -> Result<Result<SiteMaintenanceReceipt, store::StoreError>, axum::response::Response> {
    let outbox = (action == MaintenanceAction::CheckIn)
        .then(|| {
            crate::plugins::events::build_site_checkin_after_event(
                site_id,
                &receipt.window_key,
                outcome_state,
                done_now.saturating_mul(1_000),
            )
        })
        .flatten();
    let finalize_input = FinalizeSiteMaintenanceReceipt {
        receipt_id: receipt.receipt_id.clone(),
        expected_revision: receipt.revision,
        state: receipt_state,
        outcome: Some(outcome_tag.to_string()),
        evidence: Some(evidence),
        now_utc: done_now,
    };
    let updated = with_maintenance_store(state, foreground, |s| {
        s.finalize_site_maintenance_receipt_with_outbox(&finalize_input, outbox.as_ref())
    })?;
    if updated.is_ok() && outbox.is_some() {
        crate::plugins::events::wake(state);
    }
    Ok(updated)
}

fn finalize_completed(
    ctx: &FinalizeContext<'_>,
    outcome: MaintenanceOutcome,
) -> Result<Result<MaintenanceExecutionResult, MaintenanceError>, axum::response::Response> {
    apply_captured_cookies(
        ctx.state,
        ctx.observed,
        outcome.session_capture.as_deref(),
        ctx.foreground,
    )?;
    let (o_state, tag) = if outcome.state == MaintenanceState::AlreadyCompleted {
        ("already_completed", "already-completed")
    } else {
        ("completed", "completed")
    };
    let updated = match ctx.mark(
        o_state,
        SiteMaintenanceState::Completed,
        tag,
        clean_evidence(&outcome.evidence),
    )? {
        Ok(u) => u,
        Err(e) => {
            return Ok(Err(MaintenanceError::Failed(hooks::sanitize_reason(
                &e.to_string(),
            ))));
        }
    };
    if ctx.action == MaintenanceAction::CheckIn {
        ctx.state
            .notifications()
            .publish(crate::notifications::events::site_checkin_completed(
                ctx.site_id(),
                &ctx.observed.site().name,
                &ctx.receipt.window_key,
                outcome.state == MaintenanceState::AlreadyCompleted,
            ));
    }
    Ok(Ok(MaintenanceExecutionResult {
        receipt: updated,
        deduplicated: false,
    }))
}

fn finalize_auth_failure(
    ctx: &FinalizeContext<'_>,
    outcome: MaintenanceOutcome,
) -> Result<Result<MaintenanceExecutionResult, MaintenanceError>, axum::response::Response> {
    let tag = if outcome.state == MaintenanceState::AuthExpired {
        "auth-expired"
    } else {
        "challenge"
    };
    let ev = clean_evidence(&outcome.evidence);
    if ctx.mark_logged("failed", SiteMaintenanceState::Failed, tag, ev.clone())? {
        ctx.state
            .notifications()
            .publish(crate::notifications::events::site_auth_failed(
                ctx.site_id(),
                &ctx.observed.site().name,
                if ev.is_empty() { tag } else { &ev },
            ));
    }
    Ok(Err(MaintenanceError::Failed(ev)))
}

fn finalize_unknown(
    ctx: &FinalizeContext<'_>,
    evidence: String,
) -> Result<Result<MaintenanceExecutionResult, MaintenanceError>, axum::response::Response> {
    if ctx.action == MaintenanceAction::VerifySession {
        ctx.mark_logged(
            "failed",
            SiteMaintenanceState::Failed,
            "error",
            evidence.clone(),
        )?;
        Ok(Err(MaintenanceError::Failed(evidence)))
    } else {
        ctx.mark_logged(
            "unknown",
            SiteMaintenanceState::Unknown,
            "unknown",
            evidence.clone(),
        )?;
        Ok(Err(MaintenanceError::Unknown(evidence)))
    }
}

pub(super) fn finalize_maintenance_run(
    state: &ApiState,
    observed: &SiteObservation,
    action: MaintenanceAction,
    receipt: SiteMaintenanceReceipt,
    run_res: Result<MaintenanceOutcome, IndexerError>,
    done_now: i64,
    foreground: bool,
) -> Result<Result<MaintenanceExecutionResult, MaintenanceError>, axum::response::Response> {
    let ctx = FinalizeContext {
        state,
        observed,
        action,
        receipt: &receipt,
        done_now,
        foreground,
    };
    match run_res {
        Ok(outcome) => match outcome.state {
            MaintenanceState::Completed | MaintenanceState::AlreadyCompleted => {
                finalize_completed(&ctx, outcome)
            }
            MaintenanceState::AuthExpired | MaintenanceState::Challenge => {
                finalize_auth_failure(&ctx, outcome)
            }
            MaintenanceState::Unknown => finalize_unknown(&ctx, clean_evidence(&outcome.evidence)),
        },
        Err(IndexerError::UnknownOutcome(msg)) => {
            finalize_unknown(&ctx, hooks::sanitize_reason(&msg))
        }
        Err(err) => {
            let msg = hooks::sanitize_reason(&err.to_string());
            if ctx.mark_logged("failed", SiteMaintenanceState::Failed, "error", msg.clone())?
                && action == MaintenanceAction::CheckIn
            {
                state
                    .notifications()
                    .publish(crate::notifications::events::site_checkin_failed(
                        ctx.site_id(),
                        &observed.site().name,
                        &receipt.window_key,
                        &msg,
                    ));
            }
            Ok(Err(MaintenanceError::Failed(msg)))
        }
    }
}
