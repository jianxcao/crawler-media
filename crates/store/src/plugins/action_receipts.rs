use rusqlite::{OptionalExtension, params};

use super::PluginError;
use crate::{App, Store, StoreError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PluginActionOutcome {
    Applied,
    Duplicate,
    Rejected,
}

impl PluginActionOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Duplicate => "duplicate",
            Self::Rejected => "rejected",
        }
    }

    fn from_db(raw: &str) -> rusqlite::Result<Self> {
        match raw {
            "applied" => Ok(Self::Applied),
            "duplicate" => Ok(Self::Duplicate),
            "rejected" => Ok(Self::Rejected),
            _ => Err(rusqlite::Error::InvalidColumnType(
                0,
                format!("unknown plugin action outcome: {raw}"),
                rusqlite::types::Type::Text,
            )),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginActionReceiptRecord {
    pub plugin_id: String,
    pub action_id: String,
    pub action_kind: String,
    pub library_id: Option<String>,
    pub root_id: Option<String>,
    pub relative_path: Option<String>,
    pub outcome: PluginActionOutcome,
    pub detail: Option<String>,
    pub created_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordPluginActionReceipt {
    pub plugin_id: String,
    pub action_id: String,
    pub action_kind: String,
    pub library_id: Option<String>,
    pub root_id: Option<String>,
    pub relative_path: Option<String>,
    pub outcome: PluginActionOutcome,
    pub detail: Option<String>,
    pub created_at: i64,
}

const COLUMNS: &str =
    "plugin_id,action_id,action_kind,library_id,root_id,relative_path,outcome,detail,created_at";

fn receipt_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PluginActionReceiptRecord> {
    let outcome_raw: String = row.get(6)?;
    Ok(PluginActionReceiptRecord {
        plugin_id: row.get(0)?,
        action_id: row.get(1)?,
        action_kind: row.get(2)?,
        library_id: row.get(3)?,
        root_id: row.get(4)?,
        relative_path: row.get(5)?,
        outcome: PluginActionOutcome::from_db(&outcome_raw)?,
        detail: row.get(7)?,
        created_at: row.get(8)?,
    })
}

impl App<'_> {
    pub fn get_action_receipt(
        &self,
        plugin_id: &str,
        action_id: &str,
    ) -> Result<Option<PluginActionReceiptRecord>, StoreError> {
        self.app
            .query_row(
                &format!(
                    "SELECT {COLUMNS} FROM plugin_action_receipts WHERE plugin_id=?1 AND action_id=?2"
                ),
                params![plugin_id, action_id],
                receipt_row,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn record_action_receipt(
        &self,
        input: &RecordPluginActionReceipt,
    ) -> Result<PluginActionReceiptRecord, StoreError> {
        if input.plugin_id.trim().is_empty()
            || input.action_id.trim().is_empty()
            || input.action_kind.trim().is_empty()
            || input.created_at < 0
        {
            return Err(PluginError::Invalid("invalid plugin action receipt").into());
        }
        let tx = crate::write_tx(self.app)?;
        tx.execute(
            "INSERT INTO plugin_action_receipts(
                plugin_id,action_id,action_kind,library_id,root_id,relative_path,outcome,detail,created_at
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
             ON CONFLICT(plugin_id,action_id) DO NOTHING",
            params![
                input.plugin_id,
                input.action_id,
                input.action_kind,
                input.library_id,
                input.root_id,
                input.relative_path,
                input.outcome.as_str(),
                input.detail,
                input.created_at,
            ],
        )?;
        let saved = self
            .get_action_receipt(&input.plugin_id, &input.action_id)?
            .ok_or(PluginError::NotFound)?;
        tx.commit()?;
        Ok(saved)
    }
}

impl Store {
    pub fn get_action_receipt(
        &self,
        plugin_id: &str,
        action_id: &str,
    ) -> Result<Option<PluginActionReceiptRecord>, StoreError> {
        self.with_app_read(|app| app.get_action_receipt(plugin_id, action_id))
    }

    pub fn record_action_receipt(
        &self,
        input: &RecordPluginActionReceipt,
    ) -> Result<PluginActionReceiptRecord, StoreError> {
        self.app_write(|app| app.record_action_receipt(input))
    }
}
