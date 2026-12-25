//! SQL on one explicitly borrowed database connection.
use super::*;

impl crate::LibraryConnection<'_> {
    pub fn set_library_intro_settings(
        &self,
        id: &str,
        detect_intros: bool,
        enable_fingerprint: bool,
    ) -> Result<(), StoreError> {
        self.save_library_intro_settings(id, detect_intros, enable_fingerprint, false)
    }

    /// Save the settings and accept a restart-safe sweep on an administrator's enable transition.
    pub fn set_library_intro_settings_with_backfill(
        &self,
        id: &str,
        detect_intros: bool,
        enable_fingerprint: bool,
    ) -> Result<(), StoreError> {
        self.save_library_intro_settings(id, detect_intros, enable_fingerprint, true)
    }

    fn save_library_intro_settings(
        &self,
        id: &str,
        detect_intros: bool,
        enable_fingerprint: bool,
        accept_backfill: bool,
    ) -> Result<(), StoreError> {
        self.ensure_library_mutable(id)?;
        let tx = crate::write_tx(self.library)?;
        let (disabling, enabling) = tx.query_row(
            "SELECT (detect_intros=1 AND ?2=0) OR (enable_fingerprint=1 AND ?3=0),
                    kind='tv' AND NOT (detect_intros=1 AND enable_fingerprint=1) AND ?2=1 AND ?3=1
             FROM libraries WHERE library_id=?1",
            params![id, detect_intros, enable_fingerprint],
            |row| Ok((row.get::<_, bool>(0)?, row.get::<_, bool>(1)?)),
        )?;
        tx.execute(
            "UPDATE libraries SET detect_intros = ?1, enable_fingerprint = ?2 WHERE library_id = ?3",
            params![detect_intros, enable_fingerprint, id],
        )?;
        if disabling {
            cancel_optional_library_work(&tx, id)?;
            crate::auto_fingerprint::cancel_auto_fingerprint_requests(
                &tx,
                &crate::FingerprintCancelScope {
                    library_id: Some(id.to_owned()),
                    ..Default::default()
                },
            )?;
        }
        if accept_backfill && enabling {
            tx.execute(
                "INSERT INTO auto_fingerprint_backfills(library_id,generation) VALUES(?1,?2)",
                params![id, uuid::Uuid::new_v4().to_string()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}
