//! H3 stalled timeout: track when a pending download last made progress.

use std::collections::HashMap;

use rusqlite::{OptionalExtension, params};

use domain::{DownloaderId, SubscribeId};

use super::{Store, StoreError};

/// Retry instructions and identity read from the same confirmed pending row.
pub struct DeferredFileSelection {
    pub operation_id: String,
    pub downloader_id: DownloaderId,
    pub torrent_title: String,
    pub info_hash: String,
    pub missing: String,
}

/// Remote instance evidence joined to the exact confirmed pending row.
#[derive(Debug, PartialEq, Eq)]
pub struct PendingSelectionEvidence {
    pub endpoint: Option<String>,
    pub session_id: Option<String>,
    pub task_instance_id: Option<String>,
    pub ownership_tag: String,
}

pub struct PendingSelectionCheck<'a> {
    pub enclosure: &'a str,
    pub operation_id: &'a str,
    pub info_hash: &'a str,
    pub downloader_id: DownloaderId,
    /// The exact stored plan when retrying; no deferred plan on first use.
    pub missing: Option<&'a str>,
}

impl Store {
    /// Record an observed `progress` (0..=1). `last_progress_at` only moves
    /// when progress increased. Returns the time progress was last seen to
    /// change (falls back to `submitted_at`), or `None` for unknown rows.
    pub fn touch_pending_progress(
        &self,
        subscribe_id: SubscribeId,
        enclosure: &str,
        progress: f64,
        now: i64,
    ) -> Result<Option<i64>, StoreError> {
        self.with_subscribe_write(|db| {
            db.touch_pending_progress(subscribe_id, enclosure, progress, now)
        })
    }

    /// Release an active pending as `stalled`: it no longer holds its slot and
    /// automatic rounds never pick the enclosure again.
    pub fn mark_pending_stalled(
        &self,
        subscribe_id: SubscribeId,
        enclosure: &str,
    ) -> Result<(), StoreError> {
        self.with_subscribe_write(|db| db.mark_pending_stalled(subscribe_id, enclosure))
    }

    /// Count one waiting round for the exact confirmed operation; a replaced
    /// row is not affected. None means this observation no longer owns it.
    pub fn note_probe_wait(
        &self,
        subscribe_id: SubscribeId,
        enclosure: &str,
        operation_id: &str,
        now: i64,
    ) -> Result<Option<(i64, i64)>, StoreError> {
        self.with_subscribe_write(|db| {
            db.note_probe_wait(subscribe_id, enclosure, operation_id, now)
        })
    }

    /// D-M3: remember the info hash the downloader assigned to a pending row.
    pub fn set_pending_info_hash(
        &self,
        subscribe_id: SubscribeId,
        enclosure: &str,
        hash: &str,
    ) -> Result<(), StoreError> {
        self.with_subscribe_write(|db| db.set_pending_info_hash(subscribe_id, enclosure, hash))
    }

    /// D-M3: enclosure → info hash for the Subscribe's active pending rows.
    pub fn load_pending_info_hashes(
        &self,
        subscribe_id: SubscribeId,
    ) -> Result<std::collections::HashMap<String, String>, StoreError> {
        self.with_subscribe_read(|db| db.load_pending_info_hashes(subscribe_id))
    }

    /// Exact `(subscribe_id, enclosure)` lookup across `active` and `imported`
    /// pending rows for subscription deletion recovery and shared-reference checks.
    pub fn pending_hash_for_removal(
        &self,
        subscribe_id: SubscribeId,
        enclosure: &str,
    ) -> Result<Option<String>, StoreError> {
        self.with_subscribe_read(|db| db.pending_hash_for_removal(subscribe_id, enclosure))
    }

    /// F-1: set or clear the plan only for the observed active delivery.
    pub fn set_pending_selective_for_operation(
        &self,
        subscribe_id: SubscribeId,
        enclosure: &str,
        operation_id: &str,
        missing: Option<&str>,
    ) -> Result<bool, StoreError> {
        self.with_subscribe_write(|db| {
            db.set_pending_selective_for_operation(subscribe_id, enclosure, operation_id, missing)
        })
    }

    pub fn load_pending_selective(
        &self,
        subscribe_id: SubscribeId,
    ) -> Result<HashMap<String, DeferredFileSelection>, StoreError> {
        self.with_subscribe_read(|db| db.load_pending_selective(subscribe_id))
    }

    /// Evidence from the same read as the active row/version check.
    pub fn pending_selection_evidence(
        &self,
        subscribe_id: SubscribeId,
        check: &PendingSelectionCheck<'_>,
    ) -> Result<Option<PendingSelectionEvidence>, StoreError> {
        self.with_subscribe_read(|db| db.pending_selection_evidence(subscribe_id, check))
    }
}

#[path = "pending_progress/connection.rs"]
mod connection;
