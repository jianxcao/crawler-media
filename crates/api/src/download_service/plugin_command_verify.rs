use downloader::{Downloader, DownloaderError, TaskFileSet};
use store::download_operations::{BoostTaskFactRecord, DownloadOwnershipRecord};

use super::helpers::{LabellessEvidenceMatch, compare_receipt_against_live};
use super::plugin_command_ops::sanitize_phase;
use super::rollback::client_matches_expected_endpoint;
use crate::plugins::ExternalEffectStep;

pub(super) struct VerifiedRemoteTarget {
    task_instance_id: Option<String>,
    session_id: Option<String>,
}

impl VerifiedRemoteTarget {
    pub(super) fn from_observed(
        task_instance_id: Option<String>,
        session_id: Option<String>,
    ) -> Self {
        Self {
            task_instance_id,
            session_id,
        }
    }

    pub(super) fn task_instance_id(&self) -> Option<&str> {
        self.task_instance_id.as_deref()
    }

    pub(super) fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    pub(super) fn task_files(
        &self,
        client: &dyn Downloader,
        info_hash: &str,
    ) -> Result<Option<TaskFileSet>, DownloaderError> {
        match self
            .task_instance_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(id) => client.task_files_by_instance(info_hash, id, self.session_id.as_deref()),
            None => client.task_files_by_hash(info_hash),
        }
    }
}

/// Verify that the latest `TaskFileSet` is eligible for host cleanup authorization:
/// - Claimed tasks (`claimed_by_app` or `CLAIMED_TAG`) are always protected, taking
///   precedence over any pre-existing ownership tag.
/// - On label-supporting clients, the latest tag set must still contain `expected_tag`.
pub(crate) fn check_cleanup_ownership(
    files: &TaskFileSet,
    expected_tag: &str,
    supports_labels: bool,
) -> Result<(), &'static str> {
    if files.claimed_by_app || files.tags.iter().any(|t| t == downloader::CLAIMED_TAG) {
        return Err("claimed-task-protected");
    }
    if supports_labels && !files.tags.iter().any(|t| t == expected_tag) {
        return Err("downloader-task-foreign");
    }
    Ok(())
}

pub(super) fn verify_remote_boost_target(
    client: &dyn Downloader,
    tf: &BoostTaskFactRecord,
    own: &DownloadOwnershipRecord,
) -> Result<VerifiedRemoteTarget, ExternalEffectStep> {
    if !client_matches_expected_endpoint(client, own.endpoint_fingerprint.as_deref()) {
        return Err(ExternalEffectStep::Rejected {
            phase: "downloader-endpoint-mismatch".into(),
        });
    }
    let query = match client.query_task_status(&tf.info_hash, &tf.ownership_tag) {
        Ok(q) => q,
        Err(err) => {
            return Err(ExternalEffectStep::Failed {
                phase: sanitize_phase("downloader-verify-failed", err),
            });
        }
    };
    if !query.exists {
        return Err(ExternalEffectStep::Rejected {
            phase: "downloader-task-missing".into(),
        });
    }
    let actual_endpoint = client.endpoint();
    if actual_endpoint
        .as_deref()
        .is_some_and(|endpoint| endpoint.trim().starts_with("transmission|"))
        && (!query
            .info_hash
            .as_deref()
            .is_some_and(|hash| hash.eq_ignore_ascii_case(&tf.info_hash))
            || !query
                .task_instance_id
                .as_deref()
                .is_some_and(|id| id.parse::<i64>().is_ok_and(|id| id > 0))
            || !query
                .session_id
                .as_deref()
                .is_some_and(|session| !session.trim().is_empty()))
    {
        // A label is not a substitute for a destination that can pin to an
        // exact live instance. Stop before any hash-only control or removal.
        return Err(ExternalEffectStep::Rejected {
            phase: "downloader-task-unverifiable".into(),
        });
    }
    if client.supports_labels() {
        if !query.owned_by_tag {
            return Err(ExternalEffectStep::Rejected {
                phase: "downloader-task-foreign".into(),
            });
        }
        return Ok(VerifiedRemoteTarget {
            task_instance_id: query.task_instance_id,
            session_id: query.session_id,
        });
    }
    match compare_receipt_against_live(
        own.endpoint_fingerprint.as_deref(),
        own.session_id.as_deref(),
        own.task_instance_id.as_deref(),
        actual_endpoint.as_deref(),
        query.session_id.as_deref(),
        query.task_instance_id.as_deref(),
    ) {
        LabellessEvidenceMatch::Matched(_) => Ok(VerifiedRemoteTarget {
            task_instance_id: query.task_instance_id,
            session_id: query.session_id,
        }),
        LabellessEvidenceMatch::ExplicitMismatch => Err(ExternalEffectStep::Rejected {
            phase: "downloader-task-foreign".into(),
        }),
        LabellessEvidenceMatch::MissingOrUnverifiable => Err(ExternalEffectStep::Rejected {
            phase: "downloader-task-unverifiable".into(),
        }),
    }
}

#[cfg(test)]
#[path = "plugin_command_verify_tests.rs"]
mod tests;
