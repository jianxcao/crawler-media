//! Guarded retirement checks for covered probe stage claims.

use rusqlite::{OptionalExtension, params};

use super::{CoveredStageEvidence, ProbeStageKey};
use crate::StoreError;

impl crate::LibraryConnection<'_> {
    /// Verifies inside the Library writer transaction that the file revision,
    /// source version, and cached metadata duration still match `evidence`.
    pub fn covered_evidence_still_current(
        &self,
        ledger_id: &str,
        evidence: &CoveredStageEvidence,
    ) -> Result<bool, StoreError> {
        let current_file: Option<(i64, String)> = self
            .library
            .query_row(
                "SELECT file_revision, source_version FROM library_files WHERE file_id = ?1",
                params![ledger_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((rev, src)) = current_file else {
            return Ok(false);
        };
        if rev != evidence.file_revision || src != evidence.source_version {
            return Ok(false);
        }
        let cached = self.get_media_info_cache_version(ledger_id)?;
        let current_duration = cached
            .as_ref()
            .filter(|v| v.source_version == evidence.source_version)
            .and_then(|v| v.format_duration_ms);
        Ok(current_duration == evidence.media_duration_ms)
    }

    /// Retires a claimed covered stage only if `evidence` is still current inside
    /// the write transaction; otherwise releases the matching claim token and keeps
    /// the failed stage intact for reassessment.
    pub fn finish_covered_due_probe_stage_claim(
        &self,
        key: &ProbeStageKey,
        lease_until_ms: i64,
        retry_fingerprint: bool,
        dispatch_claim_token: &str,
        evidence: &CoveredStageEvidence,
    ) -> Result<bool, StoreError> {
        self.with_write_tx(StoreError::from, |db| {
            if !db.covered_evidence_still_current(&key.ledger_id, evidence)? {
                let _ = db.finish_due_probe_stage_claim(
                    key,
                    lease_until_ms,
                    retry_fingerprint,
                    dispatch_claim_token,
                    false,
                )?;
                return Ok(false);
            }
            db.finish_due_probe_stage_claim(
                key,
                lease_until_ms,
                retry_fingerprint,
                dispatch_claim_token,
                true,
            )
        })
    }
}
