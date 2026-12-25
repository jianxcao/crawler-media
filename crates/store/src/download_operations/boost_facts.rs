use domain::DownloaderId;
use rusqlite::{Connection, OptionalExtension, params};

use super::boost::{TF_COLS, map_task_fact};
use super::types::*;
use super::validate_non_empty;
use crate::plugins::PluginError;
use crate::{Store, StoreError};

pub(super) fn fetch_tf_by_id(
    conn: &Connection,
    task_fact_id: &str,
) -> Result<Option<BoostTaskFactRecord>, StoreError> {
    conn.query_row(
        &format!("SELECT {TF_COLS} FROM boost_task_facts WHERE task_fact_id = ?1"),
        params![task_fact_id],
        map_task_fact,
    )
    .optional()
    .map_err(Into::into)
}

pub(super) fn fetch_tf_by_plan(
    conn: &Connection,
    cleanup_plan_handle: &str,
) -> Result<Option<BoostTaskFactRecord>, StoreError> {
    conn.query_row(
        &format!("SELECT {TF_COLS} FROM boost_task_facts WHERE cleanup_plan_handle = ?1"),
        params![cleanup_plan_handle],
        map_task_fact,
    )
    .optional()
    .map_err(Into::into)
}

fn fetch_tf_by_key(
    conn: &Connection,
    quota_key: &str,
    downloader_id: DownloaderId,
    norm_hash: &str,
) -> Result<Option<BoostTaskFactRecord>, StoreError> {
    conn.query_row(
        &format!(
            "SELECT {TF_COLS} FROM boost_task_facts
             WHERE quota_key = ?1 AND downloader_id = ?2 AND LOWER(info_hash) = ?3"
        ),
        params![quota_key, downloader_id.to_string(), norm_hash],
        map_task_fact,
    )
    .optional()
    .map_err(Into::into)
}

pub(super) fn json_has_delete_intent_status(raw: Option<&str>, expected_status: &str) -> bool {
    raw.and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
        .and_then(|v| {
            v.get("delete_intent")
                .and_then(|di| di.get("status"))
                .and_then(|st| st.as_str())
                .map(|st| st == expected_status)
        })
        .unwrap_or(false)
}

fn validate_task_fact_input(input: &UpsertBoostTaskFactInput) -> Result<(), StoreError> {
    validate_non_empty(&input.task_fact_id, "task_fact_id must not be empty")?;
    validate_non_empty(&input.plugin_id, "plugin_id must not be empty")?;
    validate_non_empty(&input.quota_key, "quota_key must not be empty")?;
    validate_non_empty(&input.ownership_tag, "ownership_tag must not be empty")?;
    validate_non_empty(&input.info_hash, "info_hash must not be empty")?;
    if input.occupied_bytes < 0 || input.retained_bytes < 0 {
        return Err(PluginError::Invalid("task bytes must be >= 0").into());
    }
    Ok(())
}

fn protection_rank(state: BoostProtectionState) -> u8 {
    match state {
        BoostProtectionState::Eligible => 0,
        BoostProtectionState::Unknown => 1,
        BoostProtectionState::Protected => 2,
        BoostProtectionState::Blocked => 3,
    }
}

fn hr_active_rank(val: Option<bool>) -> u8 {
    match val {
        Some(false) => 0,
        None => 1,
        Some(true) => 2,
    }
}

fn opt_ts_not_weakened(old: Option<i64>, new: Option<i64>) -> bool {
    match (old, new) {
        (None, _) => true,
        (Some(_), None) => false,
        (Some(o), Some(n)) => n >= o,
    }
}

fn is_strict_protection_strengthening(
    existing: &BoostTaskFactRecord,
    input: &UpsertBoostTaskFactInput,
) -> bool {
    if input.state != existing.state
        || input.occupied_bytes != existing.occupied_bytes
        || input.retained_bytes != existing.retained_bytes
        || input.free_until != existing.free_until
    {
        return false;
    }
    if hr_active_rank(input.hr_active) < hr_active_rank(existing.hr_active)
        || !opt_ts_not_weakened(existing.hr_until, input.hr_until)
        || !opt_ts_not_weakened(existing.hold_until, input.hold_until)
        || protection_rank(input.protection_state) < protection_rank(existing.protection_state)
    {
        return false;
    }
    let old_reason = existing.protection_reason.as_deref();
    let new_reason = input.protection_reason.as_deref();
    if old_reason == Some("admin-pinned") && new_reason != Some("admin-pinned") {
        return false;
    }
    if existing.protection_state == BoostProtectionState::Protected
        && old_reason.is_some()
        && new_reason.is_none()
    {
        return false;
    }
    hr_active_rank(input.hr_active) > hr_active_rank(existing.hr_active)
        || input.hr_until != existing.hr_until
        || input.hold_until != existing.hold_until
        || protection_rank(input.protection_state) > protection_rank(existing.protection_state)
        || (new_reason.is_some() && new_reason != old_reason)
}

fn update_task_fact_by_revision(
    tx: &Connection,
    input: &UpsertBoostTaskFactInput,
    expected_rev: i64,
) -> Result<BoostTaskFactRecord, StoreError> {
    let existing = fetch_tf_by_id(tx, &input.task_fact_id)?.ok_or(PluginError::NotFound)?;
    if existing.revision != expected_rev {
        return Err(PluginError::Conflict.into());
    }
    if super::plugin_delete_receipts::has_open_receipt(tx, &existing.task_fact_id)? {
        let Some(plan_json) = existing.cleanup_plan_json.as_deref() else {
            return Err(PluginError::Conflict.into());
        };
        if !matches!(
            existing.state,
            BoostTaskState::Downloading | BoostTaskState::Seeding | BoostTaskState::Paused
        ) || !json_has_delete_intent_status(Some(plan_json), "pending")
            || !is_strict_protection_strengthening(&existing, input)
            || !super::plugin_delete_receipts::pending_receipts_match_task(
                tx,
                &existing.task_fact_id,
                existing.revision,
                plan_json,
            )?
        {
            return Err(PluginError::Conflict.into());
        }
        let changed = tx.execute(
            "UPDATE boost_task_facts
             SET hr_active = ?3, hr_until = ?4, hold_until = ?5,
                 protection_state = ?6, protection_reason = ?7,
                 observed_at = ?8, revision = revision + 1, updated_at = ?9
             WHERE task_fact_id = ?1 AND revision = ?2",
            params![
                input.task_fact_id,
                expected_rev,
                input.hr_active.map(|b| if b { 1i64 } else { 0i64 }),
                input.hr_until,
                input.hold_until,
                input.protection_state.as_str(),
                input.protection_reason,
                input.observed_at,
                input.now_utc,
            ],
        )?;
        if changed != 1 {
            return Err(PluginError::Conflict.into());
        }
        let updated = fetch_tf_by_id(tx, &input.task_fact_id)?.ok_or(PluginError::NotFound)?;
        let synced = tx.execute(
            "UPDATE plugin_delete_task_receipts
             SET staged_revision = ?3, updated_at = ?4
             WHERE task_fact_id = ?1 AND staged_revision = ?2 AND status = 'pending'",
            params![
                updated.task_fact_id,
                expected_rev,
                updated.revision,
                input.now_utc,
            ],
        )?;
        if synced == 0 {
            return Err(PluginError::Conflict.into());
        }
        return Ok(updated);
    }
    let changed = tx.execute(
        "UPDATE boost_task_facts
         SET state = ?3, occupied_bytes = ?4, retained_bytes = ?5,
             hr_active = ?6, hr_until = ?7, hold_until = ?8, free_until = ?9,
             protection_state = ?10, protection_reason = ?11,
             observed_at = ?12, revision = revision + 1, updated_at = ?13
         WHERE task_fact_id = ?1 AND revision = ?2",
        params![
            input.task_fact_id,
            expected_rev,
            input.state.as_str(),
            input.occupied_bytes,
            input.retained_bytes,
            input.hr_active.map(|b| if b { 1i64 } else { 0i64 }),
            input.hr_until,
            input.hold_until,
            input.free_until,
            input.protection_state.as_str(),
            input.protection_reason,
            input.observed_at,
            input.now_utc,
        ],
    )?;
    if changed == 0 {
        return Err(PluginError::Conflict.into());
    }
    fetch_tf_by_id(tx, &input.task_fact_id)?.ok_or_else(|| PluginError::NotFound.into())
}

fn upsert_task_fact_by_key(
    tx: &Connection,
    input: &UpsertBoostTaskFactInput,
    norm_hash: &str,
) -> Result<BoostTaskFactRecord, StoreError> {
    match fetch_tf_by_key(tx, &input.quota_key, input.downloader_id, norm_hash)? {
        None => {
            tx.execute(
                "INSERT INTO boost_task_facts (
                    task_fact_id, plugin_id, quota_key, downloader_id, ownership_tag, info_hash, site_id,
                    state, occupied_bytes, retained_bytes, hr_active, hr_until, hold_until, free_until,
                    protection_state, protection_reason, observed_at, revision, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, 1, ?18, ?18)",
                params![
                    input.task_fact_id,
                    input.plugin_id,
                    input.quota_key,
                    input.downloader_id.to_string(),
                    input.ownership_tag,
                    norm_hash,
                    input.site_id.map(|id| id.to_string()),
                    input.state.as_str(),
                    input.occupied_bytes,
                    input.retained_bytes,
                    input.hr_active.map(|b| if b { 1i64 } else { 0i64 }),
                    input.hr_until,
                    input.hold_until,
                    input.free_until,
                    input.protection_state.as_str(),
                    input.protection_reason,
                    input.observed_at,
                    input.now_utc,
                ],
            )?;
            fetch_tf_by_id(tx, &input.task_fact_id)?.ok_or_else(|| PluginError::NotFound.into())
        }
        Some(existing)
            if super::plugin_delete_receipts::has_open_receipt(tx, &existing.task_fact_id)? =>
        {
            Err(PluginError::Conflict.into())
        }
        Some(existing)
            if matches!(
                existing.state,
                BoostTaskState::RetainedOnly | BoostTaskState::CleanupPlanned
            ) =>
        {
            Err(PluginError::Conflict.into())
        }
        Some(existing) if existing.state == BoostTaskState::Cleaned => {
            tx.execute(
                "UPDATE boost_task_facts
                 SET task_fact_id = ?2, plugin_id = ?3, ownership_tag = ?4, info_hash = ?5,
                     site_id = ?6, state = ?7, occupied_bytes = ?8, retained_bytes = ?9,
                     hr_active = ?10, hr_until = ?11, hold_until = ?12, free_until = ?13,
                     protection_state = ?14, protection_reason = ?15,
                     cleanup_plan_handle = NULL, cleanup_plan_expires_at = NULL, cleanup_plan_json = NULL, cleanup_progress_json = NULL,
                     cleanup_reconfirm_required = 0,
                     observed_at = ?16, revision = revision + 1, updated_at = ?17
                 WHERE task_fact_id = ?1",
                params![
                    existing.task_fact_id,
                    input.task_fact_id,
                    input.plugin_id,
                    input.ownership_tag,
                    norm_hash,
                    input.site_id.map(|id| id.to_string()),
                    input.state.as_str(),
                    input.occupied_bytes,
                    input.retained_bytes,
                    input.hr_active.map(|b| if b { 1i64 } else { 0i64 }),
                    input.hr_until,
                    input.hold_until,
                    input.free_until,
                    input.protection_state.as_str(),
                    input.protection_reason,
                    input.observed_at,
                    input.now_utc,
                ],
            )?;
            fetch_tf_by_id(tx, &input.task_fact_id)?.ok_or_else(|| PluginError::NotFound.into())
        }
        Some(existing) => {
            tx.execute(
                "UPDATE boost_task_facts
                 SET observed_at = ?2, revision = revision + 1, updated_at = ?3
                 WHERE task_fact_id = ?1",
                params![existing.task_fact_id, input.observed_at, input.now_utc],
            )?;
            fetch_tf_by_id(tx, &existing.task_fact_id)?.ok_or_else(|| PluginError::NotFound.into())
        }
    }
}

pub(super) fn upsert_task_fact_in_tx(
    tx: &Connection,
    input: &UpsertBoostTaskFactInput,
) -> Result<BoostTaskFactRecord, StoreError> {
    validate_task_fact_input(input)?;
    let norm_hash = input.info_hash.trim().to_ascii_lowercase();
    if norm_hash.is_empty() {
        return Err(PluginError::Invalid("info_hash must not be empty").into());
    }
    if let Some(expected_rev) = input.expected_revision {
        update_task_fact_by_revision(tx, input, expected_rev)
    } else {
        upsert_task_fact_by_key(tx, input, &norm_hash)
    }
}

impl Store {
    pub fn upsert_boost_task_fact(
        &self,
        input: &UpsertBoostTaskFactInput,
    ) -> Result<BoostTaskFactRecord, StoreError> {
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let tf = upsert_task_fact_in_tx(&tx, input)?;
            tx.commit()?;
            Ok(tf)
        })
    }

    pub fn mark_boost_task_retained(
        &self,
        task_fact_id: &str,
        expected_revision: i64,
        retained_bytes: i64,
        now_utc: i64,
    ) -> Result<BoostTaskFactRecord, StoreError> {
        self.mark_boost_task_retained_with_paths(
            task_fact_id,
            expected_revision,
            retained_bytes,
            None,
            now_utc,
        )
    }

    pub fn mark_boost_task_retained_with_paths(
        &self,
        task_fact_id: &str,
        expected_revision: i64,
        retained_bytes: i64,
        retained_paths_json: Option<&str>,
        now_utc: i64,
    ) -> Result<BoostTaskFactRecord, StoreError> {
        self.mark_boost_task_retained_with_options(
            task_fact_id,
            expected_revision,
            retained_bytes,
            retained_paths_json,
            false,
            now_utc,
        )
    }

    pub fn mark_boost_task_retained_with_options(
        &self,
        task_fact_id: &str,
        expected_revision: i64,
        retained_bytes: i64,
        retained_paths_json: Option<&str>,
        clear_hold_protection: bool,
        now_utc: i64,
    ) -> Result<BoostTaskFactRecord, StoreError> {
        validate_non_empty(task_fact_id, "task_fact_id must not be empty")?;
        if retained_bytes < 0 {
            return Err(PluginError::Invalid("retained_bytes must be >= 0").into());
        }
        if let Some(raw_json) = retained_paths_json {
            serde_json::from_str::<serde_json::Value>(raw_json)
                .map_err(|_| PluginError::Invalid("retained_paths_json must be valid JSON"))?;
        }
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let updated = super::plugin_delete_receipts::mark_retained_in_tx(
                &tx,
                task_fact_id,
                expected_revision,
                retained_bytes,
                retained_paths_json,
                clear_hold_protection,
                now_utc,
            )?;
            tx.commit()?;
            Ok(updated)
        })
    }

    /// Persist a pre-delete retained file manifest and delete intent while keeping
    /// the task active and its occupancy held until remote deletion is confirmed.
    pub fn stage_boost_task_delete_intent(
        &self,
        task_fact_id: &str,
        expected_revision: i64,
        delete_intent_json: &str,
        origin: super::plugin_delete_receipts::DeleteIntentOrigin,
        now_utc: i64,
    ) -> Result<BoostTaskFactRecord, StoreError> {
        validate_non_empty(task_fact_id, "task_fact_id must not be empty")?;
        super::plugin_delete_receipts::validate_delete_intent_json(delete_intent_json)?;
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let updated = super::plugin_delete_receipts::stage_delete_intent_in_tx(
                &tx,
                task_fact_id,
                expected_revision,
                delete_intent_json,
                origin,
                now_utc,
            )?;
            tx.commit()?;
            Ok(updated)
        })
    }

    /// Idempotently finalize a staged delete intent into `RetainedOnly` (either fully
    /// `"completed"` or `"awaiting_file_removal"` while host-side file deletion finishes).
    /// Also allows closing an `"awaiting_file_removal"` `RetainedOnly` row into
    /// `"completed"` without altering `retained_bytes` when host verification detects
    /// a replacement or unverifiable path.
    pub fn finalize_boost_task_retained_from_intent(
        &self,
        task_fact_id: &str,
        expected_revision: Option<i64>,
        retained_bytes: i64,
        finalized_json: &str,
        clear_hold_protection: bool,
        now_utc: i64,
    ) -> Result<BoostTaskFactRecord, StoreError> {
        validate_non_empty(task_fact_id, "task_fact_id must not be empty")?;
        if retained_bytes < 0 {
            return Err(PluginError::Invalid("retained_bytes must be >= 0").into());
        }
        let target_status =
            super::plugin_delete_receipts::validate_finalized_retained_json(finalized_json)?;
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let updated = super::plugin_delete_receipts::finalize_retained_from_intent_in_tx(
                &tx,
                task_fact_id,
                expected_revision,
                retained_bytes,
                finalized_json,
                &target_status,
                clear_hold_protection,
                now_utc,
            )?;
            tx.commit()?;
            Ok(updated)
        })
    }

    /// Idempotently finalize a staged `delete_files=true` delete intent into `Cleaned`
    /// once host file/root identity verification proves all files are absent.
    pub fn finalize_boost_task_cleaned_from_intent(
        &self,
        task_fact_id: &str,
        expected_revision: Option<i64>,
        finalized_json: &str,
        now_utc: i64,
    ) -> Result<BoostTaskFactRecord, StoreError> {
        validate_non_empty(task_fact_id, "task_fact_id must not be empty")?;
        let parsed: serde_json::Value = serde_json::from_str(finalized_json)
            .map_err(|_| PluginError::Invalid("finalized_json must be valid JSON"))?;
        if parsed
            .get("delete_intent")
            .and_then(|v| v.get("status"))
            .and_then(|v| v.as_str())
            != Some("completed")
        {
            return Err(
                PluginError::Invalid("finalized_json must have completed delete_intent").into(),
            );
        }
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let existing = fetch_tf_by_id(&tx, task_fact_id)?.ok_or(PluginError::NotFound)?;
            if existing.state == BoostTaskState::Cleaned {
                tx.commit()?;
                return Ok(existing);
            }
            let from_active_pending = matches!(
                existing.state,
                BoostTaskState::Downloading | BoostTaskState::Seeding | BoostTaskState::Paused
            ) && json_has_delete_intent_status(
                existing.cleanup_plan_json.as_deref(),
                "pending",
            );
            let from_awaiting_retained = existing.state == BoostTaskState::RetainedOnly
                && json_has_delete_intent_status(
                    existing.cleanup_plan_json.as_deref(),
                    "awaiting_file_removal",
                );
            if (!from_active_pending && !from_awaiting_retained)
                || expected_revision.is_some_and(|rev| existing.revision != rev)
            {
                return Err(PluginError::Conflict.into());
            }
            tx.execute(
                "UPDATE boost_task_facts
                 SET state = 'cleaned', occupied_bytes = 0, retained_bytes = 0,
                     cleanup_plan_handle = NULL, cleanup_plan_expires_at = NULL,
                     cleanup_plan_json = ?3, revision = revision + 1, updated_at = ?4
                 WHERE task_fact_id = ?1 AND revision = ?2",
                params![task_fact_id, existing.revision, finalized_json, now_utc],
            )?;
            tx.execute(
                "UPDATE download_ownership
                 SET ownership_state = 'deleted', revision = revision + 1, updated_at = ?3
                 WHERE downloader_id = ?1 AND ownership_tag = ?2 AND ownership_state != 'deleted'",
                params![
                    existing.downloader_id.to_string(),
                    existing.ownership_tag,
                    now_utc
                ],
            )?;
            let updated = fetch_tf_by_id(&tx, task_fact_id)?.ok_or(PluginError::NotFound)?;
            tx.commit()?;
            Ok(updated)
        })
    }

    pub fn prepare_boost_cleanup_plan(
        &self,
        input: &PrepareBoostCleanupPlanInput,
    ) -> Result<BoostTaskFactRecord, StoreError> {
        validate_non_empty(&input.task_fact_id, "task_fact_id must not be empty")?;
        validate_non_empty(
            &input.cleanup_plan_handle,
            "cleanup_plan_handle must not be empty",
        )?;
        validate_non_empty(
            &input.cleanup_plan_json,
            "cleanup_plan_json must not be empty",
        )?;
        if input.ttl_secs <= 0 || input.ttl_secs > 600 {
            return Err(PluginError::Invalid("cleanup plan ttl_secs must be in 1..=600").into());
        }
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let existing =
                fetch_tf_by_id(&tx, &input.task_fact_id)?.ok_or(PluginError::NotFound)?;
            if existing.revision != input.expected_revision {
                return Err(PluginError::Conflict.into());
            }
            if super::cleanup_receipts::pending_cleanup_for_task(&tx, &input.task_fact_id)? {
                return Err(PluginError::Conflict.into());
            }
            if existing.state == BoostTaskState::CleanupPlanned {
                if existing
                    .cleanup_plan_expires_at
                    .is_none_or(|exp| exp >= input.now_utc)
                {
                    return Err(PluginError::Conflict.into());
                }
            } else if existing.state != BoostTaskState::RetainedOnly {
                return Err(PluginError::Denied.into());
            }
            if !existing.is_base_protection_eligible(input.now_utc) {
                return Err(PluginError::Denied.into());
            }
            let expires_at = input
                .now_utc
                .checked_add(input.ttl_secs)
                .ok_or(PluginError::Invalid("cleanup expiry overflow"))?;
            tx.execute(
                "UPDATE boost_task_facts
                 SET state = 'cleanup_planned', cleanup_plan_handle = ?3,
                     cleanup_plan_expires_at = ?4, cleanup_plan_json = ?5,
                     cleanup_progress_json = NULL,
                     revision = revision + 1, updated_at = ?6
                 WHERE task_fact_id = ?1 AND revision = ?2",
                params![
                    input.task_fact_id,
                    input.expected_revision,
                    input.cleanup_plan_handle,
                    expires_at,
                    input.cleanup_plan_json,
                    input.now_utc,
                ],
            )?;
            let updated = fetch_tf_by_id(&tx, &input.task_fact_id)?.ok_or(PluginError::NotFound)?;
            tx.commit()?;
            Ok(updated)
        })
    }

    /// Record execution intent / per-file deletion progress for an active cleanup plan
    /// without mutating `cleanup_plan_json` or `revision` (preserving confirmation digest).
    pub fn record_boost_cleanup_progress(
        &self,
        cleanup_plan_handle: &str,
        expected_revision: i64,
        progress_json: &str,
        now_utc: i64,
    ) -> Result<(), StoreError> {
        validate_non_empty(cleanup_plan_handle, "cleanup_plan_handle must not be empty")?;
        serde_json::from_str::<serde_json::Value>(progress_json)
            .map_err(|_| PluginError::Invalid("progress_json must be valid JSON"))?;
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let existing =
                fetch_tf_by_plan(&tx, cleanup_plan_handle)?.ok_or(PluginError::NotFound)?;
            if existing.revision != expected_revision
                || existing.state != BoostTaskState::CleanupPlanned
            {
                return Err(PluginError::Conflict.into());
            }
            tx.execute(
                "UPDATE boost_task_facts
                 SET cleanup_progress_json = ?3, updated_at = ?4
                 WHERE task_fact_id = ?1 AND revision = ?2",
                params![
                    existing.task_fact_id,
                    expected_revision,
                    progress_json,
                    now_utc
                ],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    pub fn complete_boost_cleanup(
        &self,
        cleanup_plan_handle: &str,
        expected_revision: i64,
        now_utc: i64,
    ) -> Result<BoostTaskFactRecord, StoreError> {
        validate_non_empty(cleanup_plan_handle, "cleanup_plan_handle must not be empty")?;
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let existing =
                fetch_tf_by_plan(&tx, cleanup_plan_handle)?.ok_or(PluginError::NotFound)?;
            if existing.revision != expected_revision
                || existing.state != BoostTaskState::CleanupPlanned
                || existing
                    .cleanup_plan_expires_at
                    .is_none_or(|exp| exp < now_utc)
            {
                return Err(PluginError::Conflict.into());
            }
            tx.execute(
                "UPDATE boost_task_facts
                 SET state = 'cleaned', occupied_bytes = 0, retained_bytes = 0,
                     cleanup_progress_json = NULL,
                     revision = revision + 1, updated_at = ?3
                 WHERE task_fact_id = ?1 AND revision = ?2",
                params![existing.task_fact_id, expected_revision, now_utc],
            )?;
            let updated =
                fetch_tf_by_id(&tx, &existing.task_fact_id)?.ok_or(PluginError::NotFound)?;
            tx.commit()?;
            Ok(updated)
        })
    }

    /// Idempotent reconciliation settlement for a cleanup plan that already
    /// removed all planned host files (verified outside DB locks). Allows
    /// settling after plan expiry and returns the existing `cleaned` row on
    /// post-clean crash replay without double-decrementing accounting.
    pub fn settle_boost_cleanup_reconciled(
        &self,
        cleanup_plan_handle: &str,
        expected_revision: i64,
        now_utc: i64,
    ) -> Result<BoostTaskFactRecord, StoreError> {
        validate_non_empty(cleanup_plan_handle, "cleanup_plan_handle must not be empty")?;
        self.with_writer(crate::Db::Subscribe, |conn| {
            let tx = crate::write_tx(conn)?;
            let existing =
                fetch_tf_by_plan(&tx, cleanup_plan_handle)?.ok_or(PluginError::NotFound)?;
            if existing.state == BoostTaskState::Cleaned {
                tx.commit()?;
                return Ok(existing);
            }
            if existing.revision != expected_revision
                || existing.state != BoostTaskState::CleanupPlanned
            {
                return Err(PluginError::Conflict.into());
            }
            tx.execute(
                "UPDATE boost_task_facts
                 SET state = 'cleaned', occupied_bytes = 0, retained_bytes = 0,
                     cleanup_progress_json = NULL,
                     revision = revision + 1, updated_at = ?3
                 WHERE task_fact_id = ?1 AND revision = ?2",
                params![existing.task_fact_id, expected_revision, now_utc],
            )?;
            let updated =
                fetch_tf_by_id(&tx, &existing.task_fact_id)?.ok_or(PluginError::NotFound)?;
            tx.commit()?;
            Ok(updated)
        })
    }

    pub fn get_boost_task_fact(
        &self,
        task_fact_id: &str,
    ) -> Result<Option<BoostTaskFactRecord>, StoreError> {
        validate_non_empty(task_fact_id, "task_fact_id must not be empty")?;
        self.with_subscribe_read(|db| {
            let tx = crate::read_tx(db.subscribe)?;
            let row = fetch_tf_by_id(&tx, task_fact_id)?;
            tx.commit()?;
            Ok(row)
        })
    }

    pub fn get_boost_task_fact_by_plan(
        &self,
        cleanup_plan_handle: &str,
    ) -> Result<Option<BoostTaskFactRecord>, StoreError> {
        validate_non_empty(cleanup_plan_handle, "cleanup_plan_handle must not be empty")?;
        self.with_subscribe_read(|db| {
            let tx = crate::read_tx(db.subscribe)?;
            let row = fetch_tf_by_plan(&tx, cleanup_plan_handle)?;
            tx.commit()?;
            Ok(row)
        })
    }
}
