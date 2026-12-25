use super::*;

impl crate::LibraryConnection<'_> {
    pub fn delete_files_with_references(
        &self,
        library_id: LibraryId,
        file_ids: &[LedgerId],
    ) -> Result<usize, StoreError> {
        if file_ids.is_empty() {
            return Ok(0);
        }
        let tx = crate::write_tx(self.library)?;
        let (removed, affected) = delete_files_in_tx(&tx, library_id, file_ids)?;
        super::super::orphan_media::purge_orphan_media_in_tx(&tx, &affected)?;
        tx.commit()?;
        Ok(removed)
    }

    pub fn delete_ledger_file_for_review(
        &self,
        file_id: LedgerId,
        library_id: LibraryId,
        path: &str,
        expected_version: &domain::FileVersion,
    ) -> Result<(), StoreError> {
        let tx = crate::write_tx(self.library)?;
        let current: Option<(String, String, i64, String)> = tx
            .query_row(
                "SELECT library_id, display_path, file_revision, source_version
                   FROM library_files WHERE file_id = ?1",
                [file_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let Some((row_library, row_path, row_revision, row_source_version)) = current else {
            return Err(StoreError::Missing(format!("ledger file {file_id}")));
        };
        if row_library != library_id.to_string()
            || row_path != path
            || row_revision != expected_version.revision
            || row_source_version != expected_version.source_version
        {
            return Err(StoreError::Conflict(format!(
                "ledger file {file_id} changed before delete"
            )));
        }
        super::super::publish::ensure_library_writable(&tx, &row_library)?;
        crate::subscribe_coverage_reviews::record_in_tx(&tx, file_id, false)?;
        let (removed, affected) = delete_files_in_tx(&tx, library_id, &[file_id])?;
        if removed == 0 {
            return Err(StoreError::Conflict(format!(
                "ledger file {file_id} changed before delete"
            )));
        }
        super::super::orphan_media::purge_orphan_media_in_tx(&tx, &affected)?;
        tx.commit()?;
        Ok(())
    }
}
