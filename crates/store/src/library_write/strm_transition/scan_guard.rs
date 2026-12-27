//! Scan reservation guards covering both pending deletions and in-flight STRM transitions.

use rusqlite::Connection;

use crate::{LibraryConnection, Store, StoreError};

/// True when any staged or committed STRM transition reserves `path_key`
/// (either as its original local path or as its target `.strm` path).
pub(crate) fn transition_holds_path_key(
    conn: &Connection,
    path_key: &str,
) -> Result<bool, StoreError> {
    let held: bool = conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM pending_strm_transitions WHERE old_path_key = ?1
            UNION ALL
            SELECT 1 FROM pending_strm_transitions WHERE strm_path_key = ?1
        )",
        [path_key],
        |row| row.get(0),
    )?;
    Ok(held)
}

/// True when `path` is owned by a pending file deletion or either side of an
/// unsettled STRM transition. Runs purely against SQLite with no filesystem IO.
pub(crate) fn path_reserved_from_scan(conn: &Connection, path: &str) -> Result<bool, StoreError> {
    if crate::pending_file_deletions::path_has_pending_deletion(conn, path)? {
        return Ok(true);
    }
    let key = crate::path_key::canonical_recorded_key(conn, path);
    transition_holds_path_key(conn, &key)
}

impl Store {
    /// True when ordinary scans must skip `path` (pending deletion or unsettled STRM transition).
    pub fn scan_path_reserved(&self, path: &str) -> Result<bool, StoreError> {
        self.with_library_read(|db| db.scan_path_reserved(path))
    }
}

impl LibraryConnection<'_> {
    pub fn scan_path_reserved(&self, path: &str) -> Result<bool, StoreError> {
        path_reserved_from_scan(self.library, path)
    }
}
