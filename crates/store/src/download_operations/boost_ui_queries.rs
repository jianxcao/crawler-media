use std::collections::{HashMap, HashSet};

use domain::DownloaderId;
use rusqlite::{params, params_from_iter};

use super::validate_non_empty;
use crate::plugins::BoundOwnedDownloadTarget;
use crate::{Store, StoreError};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum TargetIdentity {
    TaskFact(String),
    Ownership(String),
}

fn target_identity(target: &BoundOwnedDownloadTarget) -> TargetIdentity {
    match target {
        BoundOwnedDownloadTarget::TaskFact { task_fact_id, .. } => {
            TargetIdentity::TaskFact(task_fact_id.clone())
        }
        BoundOwnedDownloadTarget::Ownership { operation_id, .. } => {
            TargetIdentity::Ownership(operation_id.clone())
        }
    }
}

fn parse_dl(raw: String) -> rusqlite::Result<DownloaderId> {
    raw.parse::<DownloaderId>()
        .map_err(|_| rusqlite::Error::InvalidQuery)
}

fn push_unique(
    out: &mut Vec<BoundOwnedDownloadTarget>,
    seen: &mut HashSet<TargetIdentity>,
    target: BoundOwnedDownloadTarget,
) {
    if seen.insert(target_identity(&target)) {
        out.push(target);
    }
}

fn sql_placeholders(start: usize, count: usize) -> String {
    (start..start + count)
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn collect_candidates_in_tx(
    tx: &rusqlite::Connection,
    plugin_id: &str,
    alias: &str,
    limit: usize,
) -> Result<Vec<BoundOwnedDownloadTarget>, StoreError> {
    let lower = alias.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    let mut tf_stmt = tx.prepare(
        "SELECT task_fact_id, downloader_id, revision
         FROM boost_task_facts
         WHERE plugin_id = ?1 AND state != 'cleaned'
           AND (task_fact_id = ?2 OR ownership_tag = ?2 OR LOWER(info_hash) = ?3)
         ORDER BY task_fact_id ASC",
    )?;
    let tf_rows = tf_stmt.query_map(params![plugin_id, alias, lower], |r| {
        Ok(BoundOwnedDownloadTarget::TaskFact {
            task_fact_id: r.get(0)?,
            downloader_id: parse_dl(r.get(1)?)?,
            expected_revision: r.get(2)?,
        })
    })?;
    for row in tf_rows {
        push_unique(&mut out, &mut seen, row?);
        if out.len() >= limit {
            return Ok(out);
        }
    }
    drop(tf_stmt);

    let mut own_stmt = tx.prepare(
        "SELECT o.operation_id, o.downloader_id, o.ownership_tag, o.revision,
                f.task_fact_id, f.downloader_id, f.revision, f.plugin_id, f.state,
                o.ownership_state
         FROM download_ownership o
         LEFT JOIN boost_task_facts f
           ON f.downloader_id = o.downloader_id AND f.ownership_tag = o.ownership_tag
         WHERE o.plugin_id = ?1 AND o.subscribe_id IS NULL
           AND (
               (o.ownership_state = 'owned'
                AND (f.state IS NULL OR f.state != 'cleaned')
                AND (o.operation_id = ?2 OR o.ownership_tag = ?2
                     OR f.task_fact_id = ?2 OR LOWER(o.info_hash) = ?3))
               OR (o.ownership_state = 'deleted'
                   AND f.task_fact_id IS NOT NULL
                   AND f.plugin_id = ?1
                   AND f.state IN ('retained_only', 'cleanup_planned')
                   AND o.operation_id = ?2)
           )
         ORDER BY o.created_at DESC, o.ownership_tag ASC",
    )?;
    let own_rows = own_stmt.query_map(params![plugin_id, alias, lower], |r| {
        let op_id: String = r.get(0)?;
        let o_dl = parse_dl(r.get(1)?)?;
        let o_tag: String = r.get(2)?;
        let o_rev: i64 = r.get(3)?;
        let tf_id: Option<String> = r.get(4)?;
        let f_dl: Option<String> = r.get(5)?;
        let f_rev: Option<i64> = r.get(6)?;
        let f_pid: Option<String> = r.get(7)?;
        let f_state: Option<String> = r.get(8)?;
        let o_state: String = r.get(9)?;
        if let Some(tf_id) = tf_id.filter(|s| !s.trim().is_empty()) {
            let state_ok = if o_state == "deleted" {
                matches!(
                    f_state.as_deref(),
                    Some("retained_only" | "cleanup_planned")
                )
            } else {
                f_state.as_deref() != Some("cleaned")
            };
            if f_pid.as_deref() != Some(plugin_id) || !state_ok {
                return Ok(None);
            }
            let dl_id = f_dl.map(parse_dl).transpose()?.unwrap_or(o_dl);
            return Ok(Some(BoundOwnedDownloadTarget::TaskFact {
                task_fact_id: tf_id,
                downloader_id: dl_id,
                expected_revision: f_rev.unwrap_or(o_rev),
            }));
        }
        if o_state == "deleted" {
            return Ok(None);
        }
        Ok(Some(BoundOwnedDownloadTarget::Ownership {
            operation_id: op_id,
            downloader_id: o_dl,
            ownership_tag: o_tag,
            expected_revision: o_rev,
        }))
    })?;
    for row in own_rows {
        if let Some(target) = row? {
            push_unique(&mut out, &mut seen, target);
            if out.len() >= limit {
                return Ok(out);
            }
        }
    }
    Ok(out)
}

#[derive(Clone)]
struct OwnershipMatchRow {
    operation_id: String,
    target: BoundOwnedDownloadTarget,
}

fn dedupe_non_empty_ids(operation_ids: &[String]) -> Vec<String> {
    let mut unique_ids = Vec::new();
    let mut seen_ids = HashSet::new();
    for id in operation_ids {
        let trimmed = id.trim();
        if !trimmed.is_empty() && seen_ids.insert(trimmed.to_string()) {
            unique_ids.push(trimmed.to_string());
        }
    }
    unique_ids
}

fn map_ownership_match_row(
    plugin_id: &str,
    r: &rusqlite::Row<'_>,
) -> rusqlite::Result<Option<OwnershipMatchRow>> {
    let op_id: String = r.get(0)?;
    let o_dl = parse_dl(r.get(1)?)?;
    let o_tag: String = r.get(2)?;
    let o_rev: i64 = r.get(3)?;
    let tf_id: Option<String> = r.get(4)?;
    let f_dl: Option<String> = r.get(5)?;
    let f_rev: Option<i64> = r.get(6)?;
    let f_pid: Option<String> = r.get(7)?;
    let f_state: Option<String> = r.get(8)?;
    let o_state: String = r.get(9)?;
    let exact_op_only = o_state == "deleted";
    let target = if let Some(tid) = tf_id.filter(|s| !s.trim().is_empty()) {
        let state_ok = if exact_op_only {
            matches!(
                f_state.as_deref(),
                Some("retained_only" | "cleanup_planned")
            )
        } else {
            f_state.as_deref() != Some("cleaned")
        };
        if f_pid.as_deref() != Some(plugin_id) || !state_ok {
            return Ok(None);
        }
        let dl = f_dl.map(parse_dl).transpose()?.unwrap_or(o_dl);
        BoundOwnedDownloadTarget::TaskFact {
            task_fact_id: tid,
            downloader_id: dl,
            expected_revision: f_rev.unwrap_or(o_rev),
        }
    } else if exact_op_only {
        return Ok(None);
    } else {
        BoundOwnedDownloadTarget::Ownership {
            operation_id: op_id.clone(),
            downloader_id: o_dl,
            ownership_tag: o_tag,
            expected_revision: o_rev,
        }
    };
    Ok(Some(OwnershipMatchRow {
        operation_id: op_id,
        target,
    }))
}

fn load_ownership_matches_for_operations(
    tx: &rusqlite::Connection,
    plugin_id: &str,
    unique_ids: &[String],
) -> Result<Vec<OwnershipMatchRow>, StoreError> {
    let ph_exact = sql_placeholders(2, unique_ids.len());
    let mut params_vec: Vec<&str> = Vec::with_capacity(1 + unique_ids.len());
    params_vec.push(plugin_id);
    params_vec.extend(unique_ids.iter().map(String::as_str));

    let mut own_stmt = tx.prepare(&format!(
        "SELECT o.operation_id, o.downloader_id, o.ownership_tag, o.revision,
                f.task_fact_id, f.downloader_id, f.revision, f.plugin_id, f.state,
                o.ownership_state
         FROM download_ownership o
         LEFT JOIN boost_task_facts f
           ON f.downloader_id = o.downloader_id AND f.ownership_tag = o.ownership_tag
         WHERE o.plugin_id = ?1 AND o.subscribe_id IS NULL
           AND o.operation_id IN ({ph_exact})
           AND (
               (o.ownership_state = 'owned'
                AND (f.state IS NULL OR f.state != 'cleaned'))
               OR (o.ownership_state = 'deleted'
                   AND f.task_fact_id IS NOT NULL
                   AND f.plugin_id = ?1
                   AND f.state IN ('retained_only', 'cleanup_planned'))
           )"
    ))?;
    let rows = own_stmt
        .query_map(params_from_iter(params_vec.iter().copied()), |r| {
            map_ownership_match_row(plugin_id, r)
        })?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .flatten()
        .collect();
    Ok(rows)
}

fn select_unique_owned_targets(
    owns: Vec<OwnershipMatchRow>,
) -> HashMap<String, BoundOwnedDownloadTarget> {
    let mut by_op: HashMap<String, (Vec<BoundOwnedDownloadTarget>, HashSet<TargetIdentity>)> =
        HashMap::new();
    for row in owns {
        let entry = by_op.entry(row.operation_id).or_default();
        if entry.0.len() < 2 {
            push_unique(&mut entry.0, &mut entry.1, row.target);
        }
    }
    let mut out = HashMap::new();
    for (op_id, (mut candidates, _)) in by_op {
        if candidates.len() == 1
            && let Some(only) = candidates.pop()
        {
            let valid = match &only {
                BoundOwnedDownloadTarget::TaskFact { .. } => true,
                BoundOwnedDownloadTarget::Ownership {
                    operation_id,
                    ownership_tag,
                    ..
                } => !operation_id.trim().is_empty() && !ownership_tag.trim().is_empty(),
            };
            if valid {
                out.insert(op_id, only);
            }
        }
    }
    out
}

impl Store {
    /// Bounded UI candidate lookup across `boost_task_facts` and `download_ownership`
    /// inside a single Subscribe read snapshot, deduplicated by stable identity.
    pub fn owned_download_candidates(
        &self,
        plugin_id: &str,
        alias: &str,
    ) -> Result<Vec<BoundOwnedDownloadTarget>, StoreError> {
        validate_non_empty(plugin_id, "plugin_id must not be empty")?;
        let trimmed = alias.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        self.with_subscribe_read(|db| {
            let tx = crate::read_tx(db.subscribe)?;
            let found = collect_candidates_in_tx(&tx, plugin_id, trimmed, 2)?;
            tx.commit()?;
            Ok(found)
        })
    }

    /// Resolve selectable owned download targets for a page of operation IDs inside
    /// a single Subscribe read snapshot using strict `download_ownership.operation_id`
    /// relations only. Operation IDs are never matched against `boost_task_facts.task_fact_id`,
    /// `ownership_tag`, or `info_hash` aliases; ambiguous/missing/cleaned rows are omitted.
    pub fn owned_download_targets_for_operations(
        &self,
        plugin_id: &str,
        operation_ids: &[String],
    ) -> Result<HashMap<String, BoundOwnedDownloadTarget>, StoreError> {
        validate_non_empty(plugin_id, "plugin_id must not be empty")?;
        let unique_ids = dedupe_non_empty_ids(operation_ids);
        if unique_ids.is_empty() {
            return Ok(HashMap::new());
        }

        self.with_subscribe_read(|db| {
            let tx = crate::read_tx(db.subscribe)?;
            let owns = load_ownership_matches_for_operations(&tx, plugin_id, &unique_ids)?;
            tx.commit()?;
            Ok(select_unique_owned_targets(owns))
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DownloadRowScope {
    pub allowed_sites: Option<HashSet<domain::SiteId>>,
    pub allowed_downloaders: Option<HashSet<DownloaderId>>,
}

impl DownloadRowScope {
    pub fn is_empty(&self) -> bool {
        self.allowed_sites.as_ref().is_some_and(HashSet::is_empty)
            || self
                .allowed_downloaders
                .as_ref()
                .is_some_and(HashSet::is_empty)
    }
}

fn push_in_clause(
    parts: &mut Vec<String>,
    col: &str,
    ids: impl Iterator<Item = String>,
    next_idx: &mut usize,
    values: &mut Vec<rusqlite::types::Value>,
) {
    let mut list: Vec<String> = ids.collect();
    list.sort();
    parts.push(format!(
        "{col} IN ({})",
        sql_placeholders(*next_idx, list.len())
    ));
    *next_idx += list.len();
    values.extend(list.into_iter().map(Into::into));
}

fn format_scope_branch(
    boost_owner: Option<&str>,
    scope: &DownloadRowScope,
    next_idx: &mut usize,
    values: &mut Vec<rusqlite::types::Value>,
) -> String {
    let mut parts = Vec::new();
    if let Some(pid) = boost_owner {
        parts.push(format!(
            "(plugin_id = ?{} AND source_kind = 'boost')",
            *next_idx
        ));
        *next_idx += 1;
        values.push(pid.to_string().into());
    }
    if let Some(sites) = &scope.allowed_sites {
        push_in_clause(
            &mut parts,
            "site_id",
            sites.iter().map(ToString::to_string),
            next_idx,
            values,
        );
    }
    if let Some(dls) = &scope.allowed_downloaders {
        push_in_clause(
            &mut parts,
            "downloader_id",
            dls.iter().map(ToString::to_string),
            next_idx,
            values,
        );
    }
    if parts.is_empty() {
        "1 = 1".to_string()
    } else {
        format!("({})", parts.join(" AND "))
    }
}

impl Store {
    /// Keyset-paginated download operation list constrained by separate general and
    /// plugin-owned boost read scopes BEFORE ordering and pagination.
    pub fn list_download_operations_scoped(
        &self,
        filter: &super::types::DownloadOperationFilter,
        general_scope: Option<&DownloadRowScope>,
        boost_scope: Option<(&str, &DownloadRowScope)>,
        after: Option<&str>,
        limit: Option<usize>,
    ) -> Result<crate::plugins::PluginPage<super::types::DownloadOperationRecord>, StoreError> {
        let general = general_scope.filter(|s| !s.is_empty());
        let boost = boost_scope.filter(|(_, s)| !s.is_empty());
        if general.is_none() && boost.is_none() {
            return Ok(crate::plugins::PluginPage {
                items: Vec::new(),
                next_cursor: None,
            });
        }
        let cap = crate::plugins::paging::api_limit(limit);
        let cursor = super::parse_ts_id_cursor(after)?;
        self.with_subscribe_read(|db| {
            let tx = crate::read_tx(db.subscribe)?;
            let mut sql = format!(
                "SELECT {} FROM download_operations
                 WHERE (?1 IS NULL OR subscribe_id = ?1)
                   AND (?2 IS NULL OR plugin_id = ?2)
                   AND (?3 IS NULL OR site_id = ?3)
                   AND (?4 IS NULL OR downloader_id = ?4)
                   AND (?5 IS NULL OR state = ?5)
                   AND (?6 IS NULL OR updated_at < ?6 OR (updated_at = ?6 AND operation_id > ?7))",
                super::operations::OP_COLS
            );
            let mut values: Vec<rusqlite::types::Value> = vec![
                filter.subscribe_id.map(|id| id.to_string()).into(),
                filter.plugin_id.clone().into(),
                filter.site_id.map(|id| id.to_string()).into(),
                filter.downloader_id.map(|id| id.to_string()).into(),
                filter
                    .state
                    .map(super::types::DownloadOperationState::as_str)
                    .map(str::to_string)
                    .into(),
                cursor.as_ref().map(|(ts, _)| *ts).into(),
                cursor.as_ref().map(|(_, id)| id.clone()).into(),
            ];
            let mut next_idx = values.len() + 1;
            let mut branches = Vec::new();
            if let Some(g) = general {
                branches.push(format_scope_branch(None, g, &mut next_idx, &mut values));
            }
            if let Some((pid, b)) = boost {
                branches.push(format_scope_branch(
                    Some(pid),
                    b,
                    &mut next_idx,
                    &mut values,
                ));
            }
            sql.push_str(&format!(" AND ({})", branches.join(" OR ")));
            sql.push_str(&format!(
                " ORDER BY updated_at DESC, operation_id ASC LIMIT ?{next_idx}"
            ));
            values.push(((cap + 1) as i64).into());
            let mut stmt = tx.prepare(&sql)?;
            let items = stmt
                .query_map(params_from_iter(values), super::operations::map_operation)?
                .collect::<Result<Vec<_>, _>>()?;
            drop(stmt);
            tx.commit()?;
            Ok(crate::plugins::paging::paginate(items, cap, |r| {
                format!("{}:{}", r.updated_at, r.operation_id)
            }))
        })
    }
}
