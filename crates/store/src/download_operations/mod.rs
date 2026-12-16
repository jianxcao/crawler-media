pub mod types;
pub use types::*;

mod boost;
mod boost_disk;
mod boost_facts;
mod boost_queries;
mod defers;
mod deletion_snapshot;
mod operations;
mod ownership;
mod pending_settlement;
mod retire;
mod wanted_settlement;

pub use boost_queries::{BoostProtectionSets, OwnedDownloadTaskSummary};
pub(crate) use operations::fetch_operation_by_id;
pub use pending_settlement::PendingReplacementObservation;
pub(crate) use pending_settlement::{
    clear_operation_rollback_snapshots_in_tx, rollback_pending_for_operation_in_tx,
};
pub(crate) use wanted_settlement::{
    backfill_operation_wanted_grab_in_tx, undo_operation_wanted_grab_in_tx,
};

use crate::StoreError;
use crate::plugins::PluginError;

pub(super) fn validate_non_empty(value: &str, msg: &'static str) -> Result<(), StoreError> {
    if value.trim().is_empty() {
        return Err(PluginError::Invalid(msg).into());
    }
    Ok(())
}

pub(super) fn parse_ts_id_cursor(after: Option<&str>) -> Result<Option<(i64, String)>, StoreError> {
    let Some(raw) = after else {
        return Ok(None);
    };
    let Some((ts_raw, id)) = raw.split_once(':') else {
        return Err(PluginError::Invalid("invalid cursor").into());
    };
    let ts: i64 = ts_raw
        .parse()
        .map_err(|_| PluginError::Invalid("invalid cursor timestamp"))?;
    if id.trim().is_empty() {
        return Err(PluginError::Invalid("invalid cursor id").into());
    }
    Ok(Some((ts, id.to_string())))
}

pub(super) fn parse_opt_id<T: std::str::FromStr>(
    raw: Option<String>,
) -> rusqlite::Result<Option<T>> {
    raw.map(|s| s.parse().map_err(|_| rusqlite::Error::InvalidQuery))
        .transpose()
}

pub(super) fn normalize_opt_hash_loose(raw: Option<&str>) -> Option<String> {
    raw.map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty())
}
