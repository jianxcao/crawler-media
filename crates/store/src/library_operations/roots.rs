//! Root-set migration for a reconfiguration operation, one bounded batch at a time.
//!
//! The new root set is materialised as `library_roots` rows under the same Library, then
//! each batch re-parents files, their coverage, scoped metadata inputs and unidentified
//! rows by longest-prefix match. Old roots are only deleted once nothing references them,
//! and no batch ever trusts an in-memory view of the previous pass.

use rusqlite::{Connection, params};

use super::OperationCursor;
use super::root_keys::{PreparedRoot, longest_root};
use crate::StoreError;

/// Whether the phase has more work after this batch.
pub(crate) enum BatchOutcome {
    More,
    Done,
}

/// Apply one batch of the root change, resuming from `cursor.last_file_id`.
pub(crate) fn apply_root_batch(
    tx: &Connection,
    library: &str,
    requested: &[PreparedRoot],
    cursor: &mut OperationCursor,
    batch: usize,
) -> Result<BatchOutcome, StoreError> {
    super::root_conflicts::ensure_root_keys_available(
        tx,
        library,
        requested.iter().map(|root| root.path_key.as_str()),
    )?;
    ensure_root_rows(tx, library, requested)?;

    if !cursor.files_done {
        let files = next_file_batch(tx, library, cursor.last_file_id.as_deref(), batch)?;
        // Every file of the batch moves; stopping at the page's last id would leave the
        // rest of the page on the previous root generation.
        for file_id in &files {
            reparent_file(tx, library, file_id, requested)?;
        }
        if let Some(last) = files.last() {
            cursor.last_file_id = Some(last.clone());
        }
        let more =
            files.len() >= batch && has_more_files(tx, library, cursor.last_file_id.as_deref())?;
        if more {
            return Ok(BatchOutcome::More);
        }
        cursor.files_done = true;
    }
    // Unidentified rows and metadata inputs are ownership facts of their own: one with no
    // file under it (an unmatched folder, a sidecar whose video is gone) must still move.
    if !cursor.unidentified_done {
        let rows = next_path_batch(
            tx,
            "unidentified",
            "path_key",
            false,
            library,
            cursor.last_unidentified_path.as_deref(),
            batch,
        )?;
        reparent_paths(tx, "unidentified", "path_key", library, &rows, requested)?;
        if let Some(last) = rows.last() {
            cursor.last_unidentified_path = Some(last.clone());
        }
        if rows.len() >= batch
            && has_more_paths(
                tx,
                "unidentified",
                "path_key",
                library,
                cursor.last_unidentified_path.as_deref(),
            )?
        {
            return Ok(BatchOutcome::More);
        }
        cursor.unidentified_done = true;
    }
    let rows = next_path_batch(
        tx,
        "library_metadata_inputs",
        "path_key",
        true,
        library,
        cursor.last_input_path.as_deref(),
        batch,
    )?;
    reparent_paths(
        tx,
        "library_metadata_inputs",
        "path_key",
        library,
        &rows,
        requested,
    )?;
    if let Some(last) = rows.last() {
        cursor.last_input_path = Some(last.clone());
    }
    if rows.len() >= batch
        && has_more_paths(
            tx,
            "library_metadata_inputs",
            "path_key",
            library,
            cursor.last_input_path.as_deref(),
        )?
    {
        return Ok(BatchOutcome::More);
    }
    prune_unreferenced_roots(tx, library, requested)?;
    Ok(BatchOutcome::Done)
}

/// One keyset page of path keys of `table` owned by the Library.
/// Separate first-page and cursor-page predicates let SQLite seek `(library_id, path_key)`
/// directly from the lower bound without a full library scan or temporary B-tree.
fn next_path_batch(
    tx: &Connection,
    table: &str,
    column: &str,
    distinct: bool,
    library: &str,
    after: Option<&str>,
    batch: usize,
) -> Result<Vec<String>, StoreError> {
    let distinct_kw = if distinct { "DISTINCT " } else { "" };
    match after {
        Some(cursor) => {
            let sql = format!(
                "SELECT {distinct_kw}{column} FROM {table}
                 WHERE library_id = ?1 AND {column} > ?2
                 ORDER BY {column} ASC LIMIT ?3"
            );
            let mut stmt = tx.prepare(&sql)?;
            let rows = stmt
                .query_map(params![library, cursor, batch as i64], |r| {
                    r.get::<_, String>(0)
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        }
        None => {
            let sql = format!(
                "SELECT {distinct_kw}{column} FROM {table}
                 WHERE library_id = ?1
                 ORDER BY {column} ASC LIMIT ?2"
            );
            let mut stmt = tx.prepare(&sql)?;
            let rows = stmt
                .query_map(params![library, batch as i64], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        }
    }
}

fn has_more_paths(
    tx: &Connection,
    table: &str,
    column: &str,
    library: &str,
    after: Option<&str>,
) -> Result<bool, StoreError> {
    let exists: i64 = match after {
        Some(cursor) => {
            let sql = format!(
                "SELECT EXISTS(SELECT 1 FROM {table} WHERE library_id = ?1 AND {column} > ?2)"
            );
            tx.query_row(&sql, params![library, cursor], |r| r.get(0))?
        }
        None => {
            let sql = format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE library_id = ?1)");
            tx.query_row(&sql, params![library], |r| r.get(0))?
        }
    };
    Ok(exists != 0)
}

/// Move each path row of `table` to its longest matching requested root.
fn reparent_paths(
    tx: &Connection,
    table: &str,
    column: &str,
    library: &str,
    paths: &[String],
    requested: &[PreparedRoot],
) -> Result<(), StoreError> {
    let revision = if table == "unidentified" {
        ", revision=revision+1"
    } else {
        ""
    };
    let sql = format!(
        "UPDATE {table} SET root_id = ?1{revision} WHERE library_id = ?2 AND {column} = ?3 AND root_id<>?1"
    );
    for path in paths {
        let Some(root) = longest_root(path, requested) else {
            continue;
        };
        let root_id = root_id_for(tx, library, &root.path_key)?;
        tx.execute(&sql, params![root_id, library, path])?;
    }
    Ok(())
}

fn root_id_for(tx: &Connection, library: &str, path_key: &str) -> Result<String, StoreError> {
    Ok(tx.query_row(
        "SELECT root_id FROM library_roots WHERE library_id = ?1 AND path_key = ?2",
        params![library, path_key],
        |r| r.get(0),
    )?)
}

/// Create the requested roots that do not exist yet, keeping existing ids stable. A root
/// already present under the same canonical key (another spelling of the same directory)
/// keeps its id and adopts the requested display spelling and order.
fn ensure_root_rows(
    tx: &Connection,
    library: &str,
    requested: &[PreparedRoot],
) -> Result<(), StoreError> {
    for (index, root) in requested.iter().enumerate() {
        let display = root.display_path.to_string_lossy().to_string();
        let recorded = crate::path_key::canonical_recorded_key(tx, &root.path_key);
        let updated = tx.execute(
            "UPDATE library_roots SET display_path = ?3, sort_order = ?4, path_key = ?5
             WHERE library_id = ?1 AND (path_key = ?2 OR path_key = ?5)",
            params![library, root.path_key, display, index as i32, recorded],
        )?;
        if updated > 0 {
            continue;
        }
        tx.execute(
            "INSERT INTO library_roots
                (root_id, library_id, path_key, display_path, enabled, sort_order)
             VALUES (?1, ?2, ?3, ?4, 1, ?5)",
            params![
                uuid::Uuid::new_v4().to_string(),
                library,
                root.path_key,
                display,
                index as i32
            ],
        )?;
        let kind: String = tx.query_row(
            "SELECT kind FROM libraries WHERE library_id=?1",
            [library],
            |row| row.get(0),
        )?;
        let parsed_kind = kind.parse().map_err(StoreError::MediaKind)?;
        crate::Store::reassign_files_under_root(tx, library, parsed_kind, &root.path_key)?;
        crate::root_ownership_reviews::record_in_tx(tx, parsed_kind, &root.path_key, &display)?;
    }
    Ok(())
}

/// One keyset page of file ids still owned by the Library.
fn next_file_batch(
    tx: &Connection,
    library: &str,
    after: Option<&str>,
    batch: usize,
) -> Result<Vec<String>, StoreError> {
    match after {
        Some(cursor) => {
            let mut stmt = tx.prepare(
                "SELECT file_id FROM library_files
                 WHERE library_id = ?1 AND file_id > ?2
                 ORDER BY file_id ASC
                 LIMIT ?3",
            )?;
            let ids = stmt
                .query_map(params![library, cursor, batch as i64], |r| {
                    r.get::<_, String>(0)
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(ids)
        }
        None => {
            let mut stmt = tx.prepare(
                "SELECT file_id FROM library_files
                 WHERE library_id = ?1
                 ORDER BY file_id ASC
                 LIMIT ?2",
            )?;
            let ids = stmt
                .query_map(params![library, batch as i64], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(ids)
        }
    }
}

fn has_more_files(tx: &Connection, library: &str, after: Option<&str>) -> Result<bool, StoreError> {
    let exists: i64 = match after {
        Some(cursor) => tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM library_files
                           WHERE library_id = ?1 AND file_id > ?2)",
            params![library, cursor],
            |r| r.get(0),
        )?,
        None => tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM library_files WHERE library_id = ?1)",
            params![library],
            |r| r.get(0),
        )?,
    };
    Ok(exists != 0)
}

/// Re-parent one file (and everything scoped to it) to the longest matching new root.
fn reparent_file(
    tx: &Connection,
    library: &str,
    file_id: &str,
    requested: &[PreparedRoot],
) -> Result<(), StoreError> {
    let path_key: String = tx.query_row(
        "SELECT path_key FROM library_files WHERE file_id = ?1 AND library_id = ?2",
        params![file_id, library],
        |r| r.get(0),
    )?;
    let Some(root) = longest_root(&path_key, requested) else {
        // A file outside every requested root keeps its current owner; the caller
        // decides later whether to remove it, so a reconfiguration never silently
        // deletes library facts.
        return Ok(());
    };
    let root_id = root_id_for(tx, library, &root.path_key)?;
    tx.execute(
        "UPDATE library_files SET root_id = ?2 WHERE file_id = ?1",
        params![file_id, root_id],
    )?;
    // Metadata inputs have an independent bounded path pass after the file batches.
    // Updating them here would touch every input under the previous root per file.
    Ok(())
}

/// Delete roots of the Library that the requested set no longer contains and that no
/// file, metadata input or unidentified row still references.
fn prune_unreferenced_roots(
    tx: &Connection,
    library: &str,
    requested: &[PreparedRoot],
) -> Result<(), StoreError> {
    let kind: String = tx.query_row(
        "SELECT kind FROM libraries WHERE library_id = ?1",
        params![library],
        |r| r.get(0),
    )?;
    let parsed_kind = kind.parse().map_err(StoreError::MediaKind)?;
    let existing: Vec<(String, String, String)> = {
        let mut stmt = tx.prepare(
            "SELECT root_id, path_key, display_path FROM library_roots WHERE library_id = ?1",
        )?;
        stmt.query_map(params![library], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<Vec<_>, _>>()?
    };
    for (root_id, key, display) in existing {
        let recorded = crate::path_key::canonical_recorded_key(tx, &key);
        if requested
            .iter()
            .any(|root| crate::path_key::canonical_recorded_key(tx, &root.path_key) == recorded)
        {
            continue;
        }

        let referenced: i64 = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM library_files WHERE root_id = ?1)
                 OR EXISTS(SELECT 1 FROM library_metadata_inputs WHERE root_id = ?1)
                 OR EXISTS(SELECT 1 FROM unidentified WHERE root_id = ?1)",
            params![root_id],
            |r| r.get(0),
        )?;

        if referenced == 0 {
            tx.execute(
                "DELETE FROM library_roots WHERE root_id = ?1",
                params![root_id],
            )?;
            crate::root_ownership_reviews::record_in_tx(tx, parsed_kind, &key, &display)?;
        }
    }
    Ok(())
}

/// Whether some file, unidentified row or metadata input of the Library lies outside
/// every requested root. A root change must not "succeed" while leaving such rows on a
/// root the request dropped, so `begin` refuses it up front.
pub(crate) fn has_uncovered_rows(
    tx: &Connection,
    library: &str,
    requested: &[PreparedRoot],
) -> Result<bool, StoreError> {
    let roots: Vec<String> = requested
        .iter()
        .map(|root| {
            crate::path_key::canonical_recorded_key(tx, &root.path_key)
                .trim_end_matches('/')
                .to_string()
        })
        .collect();
    for (table, column) in [
        ("library_files", "path_key"),
        ("unidentified", "path_key"),
        ("library_metadata_inputs", "path_key"),
    ] {
        let covered: Vec<String> = (0..roots.len())
            .map(|i| {
                let n = i + 2;
                let mut cover = format!(
                    "(norm_path_key({column}) = ?{n} OR substr(norm_path_key({column}), 1, length(?{n}) + 1) = ?{n} || '/')"
                );
                if table == "library_metadata_inputs" {
                    // A shared ancestor sidecar (tvshow.nfo above a nested root) is covered by
                    // the root it describes.
                    cover = format!(
                        "({cover} OR (length(rtrim(input_key, replace(input_key, '/', ''))) > 0 \
                           AND substr(?{n} || '/', 1, length(rtrim(input_key, replace(input_key, '/', '')))) \
                             = rtrim(input_key, replace(input_key, '/', ''))))"
                    );
                }
                cover
            })
            .collect();
        let sql = format!(
            "SELECT EXISTS(SELECT 1 FROM {table} WHERE library_id = ?1 AND NOT ({}))",
            covered.join(" OR ")
        );
        let mut values: Vec<&dyn rusqlite::ToSql> = vec![&library];
        values.extend(roots.iter().map(|r| r as &dyn rusqlite::ToSql));
        let exists: i64 = tx.query_row(&sql, values.as_slice(), |r| r.get(0))?;
        if exists != 0 {
            return Ok(true);
        }
    }
    Ok(false)
}
