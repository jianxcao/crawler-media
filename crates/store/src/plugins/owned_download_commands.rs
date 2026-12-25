//! Host-only owned-download command binding envelope.
use domain::DownloaderId;
use serde::{Deserialize, Serialize};

use crate::StoreError;

const HOST_OWNED_DOWNLOAD_COMMAND: &[u8] = b"\0cm-owned-download-v1\n";

/// Exact download object identity captured when a UI `owned_download` handle is minted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "target_kind", rename_all = "snake_case")]
pub enum BoundOwnedDownloadTarget {
    TaskFact {
        task_fact_id: String,
        downloader_id: DownloaderId,
        expected_revision: i64,
    },
    Ownership {
        operation_id: String,
        downloader_id: DownloaderId,
        ownership_tag: String,
        expected_revision: i64,
    },
}

impl BoundOwnedDownloadTarget {
    pub fn downloader_id(&self) -> DownloaderId {
        match self {
            Self::TaskFact { downloader_id, .. } | Self::Ownership { downloader_id, .. } => {
                *downloader_id
            }
        }
    }

    pub fn expected_revision(&self) -> i64 {
        match self {
            Self::TaskFact {
                expected_revision, ..
            }
            | Self::Ownership {
                expected_revision, ..
            } => *expected_revision,
        }
    }

    pub fn task_fact_id(&self) -> Option<&str> {
        match self {
            Self::TaskFact { task_fact_id, .. } => Some(task_fact_id.as_str()),
            Self::Ownership { .. } => None,
        }
    }

    pub fn display_id(&self) -> &str {
        match self {
            Self::TaskFact { task_fact_id, .. } => task_fact_id.as_str(),
            Self::Ownership { operation_id, .. } => operation_id.as_str(),
        }
    }
}

pub fn is_owned_download_command_kind(kind: &str) -> bool {
    matches!(
        kind,
        "downloader.control" | "downloader.delete-task" | "downloader.prepare-cleanup"
    )
}

/// Wraps a host-resolved owned-download command payload with a non-JSON marker
/// so execution can distinguish exact host-bound targets from legacy raw queries.
pub fn encode_host_owned_download_payload(
    payload: &serde_json::Value,
) -> Result<Vec<u8>, StoreError> {
    let mut bytes = HOST_OWNED_DOWNLOAD_COMMAND.to_vec();
    serde_json::to_writer(&mut bytes, payload)?;
    Ok(bytes)
}

/// Returns the inner JSON slice only when the payload carries the host-only envelope.
pub fn strip_host_owned_download_payload(raw: &[u8]) -> Option<&[u8]> {
    raw.strip_prefix(HOST_OWNED_DOWNLOAD_COMMAND)
}
