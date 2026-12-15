//! Recover missing cursors incrementally from current plans. A missing watermark
//! starts a pass; an empty watermark means the pass is complete. Fresh databases
//! start complete. Both data and watermark roll back if any write fails.
use super::{Connection, OptionalExtension, PAGE, Store, StoreError, current, remember};

fn watermark(conn: &Connection) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT cursor FROM reference_recovery_cursors WHERE kind='probe.deferred.history'",
            [],
            |r| r.get(0),
        )
        .optional()?)
}

pub(crate) fn complete(conn: &Connection) -> Result<bool, StoreError> {
    Ok(watermark(conn)?.as_deref() == Some(""))
}

struct Recovery {
    after: Option<String>,
    next: String,
    candidates: Vec<(String, String)>,
}

fn scan(conn: &Connection) -> Result<Option<Recovery>, StoreError> {
    let after = watermark(conn)?;
    if after.as_deref() == Some("") {
        return Ok(None);
    }
    let mut stmt = conn.prepare_cached(
        "SELECT file_id FROM library_files WHERE file_id>?1 ORDER BY file_id LIMIT ?2",
    )?;
    let rows = stmt.query_map(
        rusqlite::params![after.as_deref().unwrap_or_default(), PAGE / 2],
        |r| r.get::<_, String>(0),
    )?;
    let mut candidates = Vec::new();
    let mut next = String::new();
    for (index, file) in rows.enumerate() {
        let file = file?;
        if index + 1 == PAGE / 2 {
            next = file.clone();
        }
        if let Some(p) = current(conn, &file)? {
            candidates.push((file, p.job));
        }
    }
    Ok(Some(Recovery {
        after,
        next,
        candidates,
    }))
}

impl Store {
    pub(super) fn recover_deferred_page(&self) -> Result<usize, StoreError> {
        let Some(page) = self.with_library_read(|db| scan(db.library))? else {
            return Ok(PAGE);
        };
        self.with_library_write(|db| {
            let tx = crate::write_tx(db.library)?;
            if watermark(&tx)? == page.after {
                for (file, job) in &page.candidates {
                    remember(&tx, file, job)?;
                }
                tx.execute(
                    "INSERT INTO reference_recovery_cursors(kind,cursor) VALUES('probe.deferred.history',?1)
                     ON CONFLICT(kind) DO UPDATE SET cursor=excluded.cursor",
                    [&page.next],
                )?;
            }
            tx.commit()?;
            Ok(PAGE / 2)
        })
    }
}
