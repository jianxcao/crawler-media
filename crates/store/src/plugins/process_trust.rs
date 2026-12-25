use rusqlite::{OptionalExtension, params};

use super::PluginError;
use crate::{App, Store, StoreError};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginProcessTrustRecord {
    pub plugin_id: String,
    pub package_sha256: String,
    pub binary_sha256: String,
    pub platform: String,
    pub granted_by_user_id: String,
    pub granted_at: String,
    pub revoked_at: Option<String>,
    pub revision: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantPluginProcessTrust {
    pub plugin_id: String,
    pub package_sha256: String,
    pub binary_sha256: String,
    pub platform: String,
    pub granted_by_user_id: String,
    pub granted_at: String,
    pub expected_revision: i64,
}

const COLUMNS: &str = "plugin_id,package_sha256,binary_sha256,platform,granted_by_user_id,granted_at,revoked_at,revision";

fn trust_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PluginProcessTrustRecord> {
    Ok(PluginProcessTrustRecord {
        plugin_id: row.get(0)?,
        package_sha256: row.get(1)?,
        binary_sha256: row.get(2)?,
        platform: row.get(3)?,
        granted_by_user_id: row.get(4)?,
        granted_at: row.get(5)?,
        revoked_at: row.get(6)?,
        revision: row.get(7)?,
    })
}

impl App<'_> {
    pub fn get_process_trust(
        &self,
        plugin_id: &str,
        package_sha256: &str,
    ) -> Result<Option<PluginProcessTrustRecord>, StoreError> {
        self.app
            .query_row(
                &format!(
                    "SELECT {COLUMNS} FROM plugin_process_trust WHERE plugin_id=?1 AND package_sha256=?2"
                ),
                params![plugin_id, package_sha256],
                trust_row,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn get_active_process_trust(
        &self,
        plugin_id: &str,
        package_sha256: &str,
    ) -> Result<Option<PluginProcessTrustRecord>, StoreError> {
        self.app
            .query_row(
                &format!(
                    "SELECT {COLUMNS} FROM plugin_process_trust WHERE plugin_id=?1 AND package_sha256=?2 AND revoked_at IS NULL"
                ),
                params![plugin_id, package_sha256],
                trust_row,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn grant_process_trust(
        &self,
        input: &GrantPluginProcessTrust,
    ) -> Result<PluginProcessTrustRecord, StoreError> {
        if input.plugin_id.trim().is_empty()
            || input.package_sha256.trim().is_empty()
            || input.binary_sha256.trim().is_empty()
            || input.platform.trim().is_empty()
            || input.granted_by_user_id.trim().is_empty()
            || input.granted_at.trim().is_empty()
        {
            return Err(PluginError::Invalid("invalid process trust payload").into());
        }
        let tx = crate::write_tx(self.app)?;
        let existing = self.get_process_trust(&input.plugin_id, &input.package_sha256)?;
        match existing {
            None => {
                if input.expected_revision != 0 {
                    return Err(PluginError::Conflict.into());
                }
                tx.execute(
                    "INSERT INTO plugin_process_trust(plugin_id,package_sha256,binary_sha256,platform,granted_by_user_id,granted_at,revoked_at,revision)
                     VALUES (?1,?2,?3,?4,?5,?6,NULL,1)",
                    params![
                        input.plugin_id,
                        input.package_sha256,
                        input.binary_sha256,
                        input.platform,
                        input.granted_by_user_id,
                        input.granted_at,
                    ],
                )?;
            }
            Some(prev) => {
                if input.expected_revision != prev.revision || prev.revision == i64::MAX {
                    return Err(PluginError::Conflict.into());
                }
                tx.execute(
                    "UPDATE plugin_process_trust
                     SET binary_sha256=?3,platform=?4,granted_by_user_id=?5,granted_at=?6,revoked_at=NULL,revision=revision+1
                     WHERE plugin_id=?1 AND package_sha256=?2",
                    params![
                        input.plugin_id,
                        input.package_sha256,
                        input.binary_sha256,
                        input.platform,
                        input.granted_by_user_id,
                        input.granted_at,
                    ],
                )?;
            }
        }
        let saved = self
            .get_process_trust(&input.plugin_id, &input.package_sha256)?
            .ok_or(PluginError::NotFound)?;
        tx.commit()?;
        Ok(saved)
    }

    pub fn revoke_process_trust(
        &self,
        plugin_id: &str,
        package_sha256: &str,
        expected_revision: i64,
        revoked_at: &str,
    ) -> Result<PluginProcessTrustRecord, StoreError> {
        if revoked_at.trim().is_empty() {
            return Err(PluginError::Invalid("revoked_at must not be empty").into());
        }
        let tx = crate::write_tx(self.app)?;
        let existing = self
            .get_process_trust(plugin_id, package_sha256)?
            .ok_or(PluginError::NotFound)?;
        if expected_revision != existing.revision {
            return Err(PluginError::Conflict.into());
        }
        if existing.revoked_at.is_none() {
            if existing.revision == i64::MAX {
                return Err(PluginError::Conflict.into());
            }
            tx.execute(
                "UPDATE plugin_process_trust SET revoked_at=?3,revision=revision+1 WHERE plugin_id=?1 AND package_sha256=?2",
                params![plugin_id, package_sha256, revoked_at],
            )?;
        }
        let updated = self
            .get_process_trust(plugin_id, package_sha256)?
            .ok_or(PluginError::NotFound)?;
        tx.commit()?;
        Ok(updated)
    }
}

impl Store {
    pub fn get_process_trust(
        &self,
        plugin_id: &str,
        package_sha256: &str,
    ) -> Result<Option<PluginProcessTrustRecord>, StoreError> {
        self.with_app_read(|app| app.get_process_trust(plugin_id, package_sha256))
    }

    pub fn get_active_process_trust(
        &self,
        plugin_id: &str,
        package_sha256: &str,
    ) -> Result<Option<PluginProcessTrustRecord>, StoreError> {
        self.with_app_read(|app| app.get_active_process_trust(plugin_id, package_sha256))
    }

    pub fn grant_process_trust(
        &self,
        input: &GrantPluginProcessTrust,
    ) -> Result<PluginProcessTrustRecord, StoreError> {
        self.app_write(|app| app.grant_process_trust(input))
    }

    pub fn revoke_process_trust(
        &self,
        plugin_id: &str,
        package_sha256: &str,
        expected_revision: i64,
        revoked_at: &str,
    ) -> Result<PluginProcessTrustRecord, StoreError> {
        self.app_write(|app| {
            app.revoke_process_trust(plugin_id, package_sha256, expected_revision, revoked_at)
        })
    }
}
