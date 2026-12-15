//! Replayed pending submission reconciliation inside a single subscribe write tx.
use super::*;

impl crate::SubscribeConnection<'_> {
    fn resolve_replayed_operation_in_tx(
        &self,
        input: &ReplayedPendingInput<'_>,
    ) -> Result<Option<(bool, i64, Option<String>, Option<DownloaderId>)>, StoreError> {
        let fallback_hash = input
            .info_hash
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let Some(op_id) = input.operation_id else {
            let ts = if input.is_unknown {
                0
            } else {
                input.submitted_at.max(1)
            };
            return Ok(Some((
                input.is_unknown,
                ts,
                fallback_hash,
                input.pending.downloader_id,
            )));
        };
        let Some(op) = crate::download_operations::fetch_operation_by_id(self.subscribe, op_id)?
        else {
            return Ok(None);
        };
        if op.subscribe_id != Some(input.subscribe_id)
            || op.enclosure != input.pending.torrent.enclosure
            || op.downloader_retired_at.is_some()
        {
            return Ok(None);
        }
        let max_attempt: Option<i64> = self.subscribe.query_row(
            "SELECT MAX(attempt) FROM download_operations
             WHERE subject = ?1 AND idempotency_key = ?2",
            params![op.subject, op.idempotency_key],
            |row| row.get(0),
        )?;
        if max_attempt != Some(op.attempt) {
            return Ok(None);
        }
        if let Some(dl_id) = op.downloader_id {
            let own_state: Option<String> = self
                .subscribe
                .query_row(
                    "SELECT ownership_state FROM download_ownership
                     WHERE downloader_id = ?1 AND ownership_tag = ?2 AND operation_id = ?3",
                    params![dl_id.to_string(), op.ownership_tag, op.operation_id],
                    |row| row.get(0),
                )
                .optional()?;
            let own_stale = own_state.as_deref().is_some_and(|st| match op.state {
                crate::DownloadOperationState::Submitted => st != "owned",
                crate::DownloadOperationState::Unknown => !matches!(st, "unproven" | "owned"),
                _ => true,
            });
            if own_stale {
                return Ok(None);
            }
        }
        let persisted_hash = op
            .info_hash
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or(fallback_hash);
        let effective_dl = op.downloader_id.or(input.pending.downloader_id);
        match op.state {
            crate::DownloadOperationState::Unknown => {
                Ok(Some((true, 0, persisted_hash, effective_dl)))
            }
            crate::DownloadOperationState::Submitted => Ok(Some((
                false,
                op.submitted_at
                    .filter(|&ts| ts > 0)
                    .unwrap_or_else(|| input.submitted_at.max(1)),
                persisted_hash,
                effective_dl,
            ))),
            _ => Ok(None),
        }
    }

    pub(super) fn ensure_replayed_pending_submission_in_tx(
        &self,
        input: &ReplayedPendingInput<'_>,
    ) -> Result<ReplayedPendingOutcome, StoreError> {
        let Some((is_unknown, ts, clean_hash, effective_dl_id)) =
            self.resolve_replayed_operation_in_tx(input)?
        else {
            return Ok(ReplayedPendingOutcome::StaleOperation);
        };
        let sub_s = input.subscribe_id.to_string();
        let enc = &input.pending.torrent.enclosure;
        let existing: Option<(String, i64, Option<String>)> = self
            .subscribe
            .query_row(
                "SELECT state, submitted_at, operation_id FROM pending_downloads
                 WHERE subscribe_id = ?1 AND enclosure = ?2",
                params![sub_s, enc],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let staged: bool = self.subscribe.query_row(
            "SELECT EXISTS(SELECT 1 FROM pending_download_staging
               WHERE subscribe_id = ?1 AND enclosure = ?2)",
            params![sub_s, enc],
            |row| row.get(0),
        )?;
        if staged {
            // The in-flight replacement owns the outbound slot. Even when
            // its predecessor disappeared, a historical replay cannot claim it.
            return Ok(ReplayedPendingOutcome::AlreadyActive);
        }
        match existing {
            Some((state, _, _)) if state != "active" => {
                Ok(ReplayedPendingOutcome::PreservedTerminal)
            }
            Some((_, submitted_at, existing_op)) => {
                let owns_unconfirmed = submitted_at == 0
                    && (existing_op.is_none()
                        || input
                            .operation_id
                            .is_some_and(|op| existing_op.as_deref() == Some(op)));
                if is_unknown {
                    if owns_unconfirmed && let Some(op_id) = input.operation_id {
                        self.subscribe.execute(
                            "UPDATE pending_downloads
                             SET operation_id = ?3
                             WHERE subscribe_id = ?1 AND enclosure = ?2
                               AND state = 'active' AND submitted_at = 0
                               AND (operation_id IS NULL OR operation_id = ?3)",
                            params![sub_s, enc, op_id],
                        )?;
                    }
                } else if owns_unconfirmed {
                    self.subscribe.execute(
                        "UPDATE pending_downloads
                         SET submitted_at = ?3,
                             torrent_json = CASE
                                 WHEN ?4 IS NOT NULL THEN json_set(torrent_json, '$.downloader_id', ?4)
                                 ELSE torrent_json
                             END,
                             info_hash = COALESCE(?5, info_hash),
                             operation_id = COALESCE(?6, operation_id)
                         WHERE subscribe_id = ?1 AND enclosure = ?2
                           AND state = 'active' AND submitted_at = 0
                           AND (operation_id IS NULL OR operation_id = ?6)",
                        params![
                            sub_s,
                            enc,
                            ts,
                            effective_dl_id.map(|id| id.to_string()),
                            clean_hash.as_deref(),
                            input.operation_id,
                        ],
                    )?;
                }
                Ok(ReplayedPendingOutcome::AlreadyActive)
            }
            None => {
                let mut effective_pending = input.pending.clone();
                effective_pending.downloader_id = effective_dl_id;
                effective_pending.submitted_at = Some(ts);
                let torrent_json = pending_torrent_json(&effective_pending);
                self.subscribe.execute(
                    "INSERT INTO pending_downloads
                        (subscribe_id, enclosure, title, score, torrent_json, submitted_at, state, info_hash, operation_id)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'active', ?7, ?8)",
                    params![
                        sub_s,
                        enc,
                        input.pending.torrent.title,
                        input.score,
                        torrent_json,
                        ts,
                        clean_hash.as_deref(),
                        input.operation_id,
                    ],
                )?;
                if !is_unknown && let Some(op_id) = input.operation_id {
                    crate::download_operations::backfill_operation_wanted_grab_in_tx(
                        self.subscribe,
                        input.subscribe_id,
                        op_id,
                        ts,
                    )?;
                }
                Ok(ReplayedPendingOutcome::Inserted)
            }
        }
    }
}
