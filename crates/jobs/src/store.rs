use domain::{JobDefId, JobId};
use rusqlite::{Connection, OptionalExtension, params};

use crate::kinds::Schedule;
use crate::queue::NewDef;
use crate::rows::{JOB_COLS, map_job};
use crate::types::{Job, JobDef, JobError, JobStatus};

mod lifecycle;
pub use lifecycle::{fail, fail_claimed, finish_claimed, recover, recover_except};
pub fn insert_job(
    conn: &Connection,
    def_id: Option<JobDefId>,
    identity: crate::JobIdentity,
    payload: &str,
    run_after: i64,
    concurrency_key: Option<&str>,
    timeout_secs: Option<u32>,
) -> Result<Job, JobError> {
    identity.validate_payload(payload)?;
    let job = Job {
        id: JobId::new(),
        def_id,
        periodic_task_claim: None,
        kind: identity.kind,
        scope: identity.scope,
        payload: payload.to_string(),
        status: JobStatus::Queued,
        attempt: 0,
        run_after,
        started_at: None,
        finished_at: None,
        error: None,
        progress: None,
        concurrency_key: concurrency_key.map(str::to_string),
        timeout_secs,
    };
    conn.execute(
        "INSERT INTO jobs (
            id, def_id, kind, payload, status, attempt, run_after,
            started_at, finished_at, error, progress, concurrency_key, timeout_secs, scope_key
         ) VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, NULL, NULL, NULL, NULL, ?7, ?8, ?9)",
        params![
            job.id.to_string(),
            job.def_id.map(|id| id.to_string()),
            job.kind.as_str(),
            job.payload,
            job.status.as_str(),
            job.run_after,
            job.concurrency_key,
            job.timeout_secs,
            job.scope.to_string(),
        ],
    )?;
    Ok(job)
}

pub fn create_def(conn: &Connection, def: NewDef) -> Result<JobDef, JobError> {
    crate::JobIdentity {
        kind: def.kind,
        scope: def.scope,
    }
    .validate_payload(&def.payload)?;
    let stored = JobDef {
        id: JobDefId::new(),
        kind: def.kind,
        scope: def.scope,
        name: def.name,
        enabled: def.enabled,
        schedule: def.schedule,
        payload: def.payload,
        timeout_secs: def.timeout_secs,
        concurrency_key: def.concurrency_key,
    };
    conn.execute(
        "INSERT INTO job_defs (
            id, kind, name, enabled, schedule, payload, timeout_secs, concurrency_key, scope_key
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            stored.id.to_string(),
            stored.kind.as_str(),
            stored.name,
            stored.enabled as i64,
            stored.schedule.as_ref().map(Schedule::as_str),
            stored.payload,
            stored.timeout_secs,
            stored.concurrency_key,
            stored.scope.to_string(),
        ],
    )?;
    Ok(stored)
}

pub fn ensure_def(conn: &Connection, def: NewDef) -> Result<JobDef, JobError> {
    let identity = crate::JobIdentity {
        kind: def.kind,
        scope: def.scope,
    };
    identity.validate_payload(&def.payload)?;
    let tx = if conn.is_autocommit() {
        Some(rusqlite::Transaction::new_unchecked(
            conn,
            rusqlite::TransactionBehavior::Immediate,
        )?)
    } else {
        None
    };
    let existing = crate::schedule::def_for_identity(conn, identity)?;
    let result = match existing {
        Some(existing) => existing,
        None => create_def(conn, def)?,
    };
    if let Some(tx) = tx {
        tx.commit()?;
    }
    Ok(result)
}

pub fn claim(conn: &Connection, now: i64, limit: usize) -> Result<Vec<Job>, JobError> {
    let tx = if conn.is_autocommit() {
        Some(rusqlite::Transaction::new_unchecked(
            conn,
            rusqlite::TransactionBehavior::Immediate,
        )?)
    } else {
        None
    };
    let c = tx.as_deref().unwrap_or(conn);

    let mut claimed = Vec::new();
    for _ in 0..limit {
        let Some(job) = next_claimable(c, now)? else {
            break;
        };
        let changed = c.execute(
            "UPDATE jobs SET status = 'running', started_at = ?1
             WHERE id = ?2 AND status = 'queued'",
            params![now, job.id.to_string()],
        )?;
        if changed == 1
            && let Some(mut taken) = get_job(c, job.id)?
        {
            // Only the writer changing queued -> running can bind a periodic
            // attempt to the projection it actually claimed. Leave its stored
            // payload, due time, and retry state untouched.
            if let (Some(_), crate::JobScope::PluginTask(binding)) = (taken.def_id, taken.scope) {
                taken.periodic_task_claim = crate::plugin_tasks::read_fence(c, binding)?;
            }
            claimed.push(taken);
        }
    }
    if let Some(tx) = tx {
        tx.commit()?;
    }
    Ok(claimed)
}

fn next_claimable(conn: &Connection, now: i64) -> Result<Option<Job>, JobError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {JOB_COLS} FROM jobs
         WHERE status = 'queued' AND run_after <= ?1
         ORDER BY run_after, rowid"
    ))?;
    let rows = stmt.query_map(params![now], map_job)?;
    for row in rows {
        let job = row?;
        if let Some(def_id) = job.def_id {
            let enabled: bool = conn
                .query_row(
                    "SELECT enabled FROM job_defs WHERE id = ?1",
                    params![def_id.to_string()],
                    |r| r.get(0),
                )
                .unwrap_or(true);
            if !enabled {
                continue;
            }
        }
        if !key_busy(conn, job.concurrency_key.as_deref(), job.def_id, job.id)? {
            return Ok(Some(job));
        }
    }
    Ok(None)
}

/// 该 job 的 concurrency_key / def_id 是否已被别的 running job 占用。
///
/// 分别对 concurrency_key 与 def_id 做索引探测；测量方法见
/// `docs/testing/storage-performance.md`。
/// 布尔语义为 `(?1 IS NOT NULL AND …) OR (?2 IS NOT NULL AND …)`：
/// key 为 NULL 时只看 def_id，def_id 为 NULL 时只看 key，两者都为 NULL 时永远不忙。
fn key_busy(
    conn: &Connection,
    key: Option<&str>,
    def_id: Option<JobDefId>,
    except: JobId,
) -> Result<bool, JobError> {
    let except = except.to_string();
    if let Some(key) = key {
        let busy: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs
             WHERE status = 'running' AND id != ?1 AND concurrency_key = ?2)",
            params![except, key],
            |row| row.get(0),
        )?;
        if busy {
            return Ok(true);
        }
    }
    if let Some(def_id) = def_id {
        let busy: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs
             WHERE status = 'running' AND id != ?1 AND def_id = ?2)",
            params![except, def_id.to_string()],
            |row| row.get(0),
        )?;
        if busy {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn get_job(conn: &Connection, id: JobId) -> Result<Option<Job>, JobError> {
    conn.query_row(
        &format!("SELECT {JOB_COLS} FROM jobs WHERE id = ?1"),
        params![id.to_string()],
        map_job,
    )
    .optional()
    .map_err(Into::into)
}

pub fn recent_jobs(conn: &Connection, limit: usize) -> Result<Vec<Job>, JobError> {
    let limit = limit.clamp(1, 100);
    let mut stmt = conn.prepare(&format!(
        "SELECT {JOB_COLS} FROM jobs
         ORDER BY COALESCE(finished_at, started_at, run_after) DESC, rowid DESC
         LIMIT ?1"
    ))?;
    let rows = stmt.query_map(params![limit as i64], map_job)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

pub fn delete_def(conn: &Connection, identity: crate::JobIdentity) -> Result<usize, JobError> {
    identity.validate()?;
    let tx = if conn.is_autocommit() {
        Some(rusqlite::Transaction::new_unchecked(
            conn,
            rusqlite::TransactionBehavior::Immediate,
        )?)
    } else {
        None
    };
    conn.execute(
        "DELETE FROM jobs WHERE kind=?1 AND scope_key=?2",
        params![identity.kind.as_str(), identity.scope.to_string()],
    )?;
    let removed = conn.execute(
        "DELETE FROM job_defs WHERE kind=?1 AND scope_key=?2",
        params![identity.kind.as_str(), identity.scope.to_string()],
    )?;
    if let crate::JobScope::Subscribe(id) = identity.scope {
        conn.execute(
            "DELETE FROM subscribe_config_receipts WHERE subscribe_id=?1",
            [id.to_string()],
        )?;
    } else if let crate::JobScope::PluginTask(id) = identity.scope {
        conn.execute(
            "UPDATE plugin_task_fences SET def_id = NULL, closed = 1 WHERE binding_id = ?1",
            [id.to_string()],
        )?;
    }
    if let Some(tx) = tx {
        tx.commit()?;
    }
    Ok(removed)
}

pub fn jobs_for_identity(
    conn: &Connection,
    identity: crate::JobIdentity,
    limit: usize,
) -> Result<Vec<Job>, JobError> {
    identity.validate()?;
    let mut stmt = conn.prepare(&format!("SELECT {JOB_COLS} FROM jobs WHERE kind=?1 AND scope_key=?2 ORDER BY run_after DESC LIMIT ?3"))?;
    let rows = stmt.query_map(
        params![
            identity.kind.as_str(),
            identity.scope.to_string(),
            limit as i64
        ],
        map_job,
    )?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

/// `set_def_payload_by_id` 的并发结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PayloadUpdate {
    /// 比较通过并已写入新 payload。
    Updated,
    /// def 不存在。
    Missing,
    /// 服务端当前 payload 与调用方给的期望值不同（并发修改），未写入。
    Conflict,
}

/// Compare-and-set a def's payload and optional schedule in one atomic transaction,
/// and refresh any already-queued child job's payload to match the new definition.
///
/// 并发令牌就是**保存前的原 payload**，不是 payload 里那个 schema `version` 字段。
pub fn update_def_config_cas(
    conn: &Connection,
    def_id: JobDefId,
    expected_payload: &str,
    new_payload: &str,
    new_schedule: Option<Option<&Schedule>>,
) -> Result<PayloadUpdate, JobError> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let current: Option<String> = tx
        .query_row(
            "SELECT payload FROM job_defs WHERE id = ?1",
            params![def_id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    let Some(current) = current else {
        return Ok(PayloadUpdate::Missing);
    };
    if !same_payload(&current, expected_payload) {
        return Ok(PayloadUpdate::Conflict);
    }
    let def = crate::schedule::get_def(&tx, def_id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    crate::JobIdentity {
        kind: def.kind,
        scope: def.scope,
    }
    .validate_payload(new_payload)?;
    tx.execute(
        "UPDATE job_defs SET payload = ?1 WHERE id = ?2",
        params![new_payload, def_id.to_string()],
    )?;
    if let Some(schedule) = new_schedule {
        let sched_str = schedule.map(|s| s.as_str());
        tx.execute(
            "UPDATE job_defs SET schedule = ?1 WHERE id = ?2",
            params![sched_str, def_id.to_string()],
        )?;
    }
    // 关键：同步刷新该 def 下已经处于 queued 状态的待执行子任务的 payload！
    // 这样管理员更新了更安全的策略（例如延长保留期或开启 dry_run），已排队的任务
    // 也会立即采用新策略执行，防止意外按旧策略删除。正在 running 的任务不受影响。
    tx.execute(
        "UPDATE jobs SET payload = ?1 WHERE def_id = ?2 AND status = 'queued'",
        params![new_payload, def_id.to_string()],
    )?;
    tx.commit()?;
    Ok(PayloadUpdate::Updated)
}

/// Compare-and-set a def's payload in one transaction.
///
/// 并发令牌就是**保存前的原 payload**，不是 payload 里那个 schema `version` 字段
/// （`version` 只描述 JSON 结构，不随每次修改变化）。比较按 JSON 结构进行，
/// 因此客户端直接回传自己读到的 `payload` 对象即可；服务端仍以比较时的真实值为准，
/// 不接受仅凭请求里的期望值就写入。
pub fn set_def_payload_by_id(
    conn: &Connection,
    def_id: JobDefId,
    expected: &str,
    payload: &str,
) -> Result<PayloadUpdate, JobError> {
    update_def_config_cas(conn, def_id, expected, payload, None)
}

/// 按 JSON 结构比较两段 payload；任一侧不是合法 JSON 时退化为逐字比较。
pub(crate) fn same_payload(current: &str, expected: &str) -> bool {
    match (
        serde_json::from_str::<serde_json::Value>(current),
        serde_json::from_str::<serde_json::Value>(expected),
    ) {
        (Ok(current), Ok(expected)) => current == expected,
        _ => current == expected,
    }
}

pub fn set_def_enabled_by_id(
    conn: &Connection,
    def_id: JobDefId,
    enabled: bool,
) -> Result<usize, JobError> {
    let tx = if conn.is_autocommit() {
        Some(rusqlite::Transaction::new_unchecked(
            conn,
            rusqlite::TransactionBehavior::Immediate,
        )?)
    } else {
        None
    };
    let changed = conn.execute(
        "UPDATE job_defs SET enabled = ?1 WHERE id = ?2",
        params![enabled as i64, def_id.to_string()],
    )?;
    if !enabled {
        cancel_def_children(conn, def_id)?;
    }
    if let Some(tx) = tx {
        tx.commit()?;
    }
    Ok(changed)
}

pub fn set_def_enabled(
    conn: &Connection,
    identity: crate::JobIdentity,
    enabled: bool,
) -> Result<usize, JobError> {
    let Some(def) = crate::schedule::def_for_identity(conn, identity)? else {
        return Ok(0);
    };
    let tx = if conn.is_autocommit() {
        Some(rusqlite::Transaction::new_unchecked(
            conn,
            rusqlite::TransactionBehavior::Immediate,
        )?)
    } else {
        None
    };
    let changed = set_def_enabled_by_id(conn, def.id, enabled)?;
    if let Some(tx) = tx {
        tx.commit()?;
    }
    Ok(changed)
}
pub fn set_def_schedule(
    conn: &Connection,
    identity: crate::JobIdentity,
    schedule: &Schedule,
) -> Result<usize, JobError> {
    identity.validate()?;
    conn.execute(
        "UPDATE job_defs SET schedule=?1 WHERE kind=?2 AND scope_key=?3",
        params![
            schedule.as_str(),
            identity.kind.as_str(),
            identity.scope.to_string()
        ],
    )
    .map_err(Into::into)
}

pub fn set_def_schedule_by_id(
    conn: &Connection,
    def_id: JobDefId,
    schedule: Option<&Schedule>,
) -> Result<usize, JobError> {
    let sched_str = schedule.map(|s| s.as_str());
    conn.execute(
        "UPDATE job_defs SET schedule = ?1 WHERE id = ?2",
        params![sched_str, def_id.to_string()],
    )
    .map_err(Into::into)
}

/// Cancel queued children of a def; running external work must be allowed to finish.
pub fn cancel_def_children(conn: &Connection, def_id: JobDefId) -> Result<usize, JobError> {
    conn.execute(
        "UPDATE jobs SET status = 'cancelled', finished_at = strftime('%s','now')
         WHERE def_id = ?1 AND status = 'queued'",
        params![def_id.to_string()],
    )
    .map_err(Into::into)
}

pub fn finish(
    conn: &Connection,
    id: JobId,
    now: i64,
    status: JobStatus,
    error: Option<&str>,
) -> Result<Job, JobError> {
    // 乐观锁校验：只有当前状态仍为 running 的任务才允许完成写入。
    // 如果已被 recover 判定超时重新排队或失败，则不再接受过期旧执行实例的完成写入，防止重叠覆盖。
    let changed = conn.execute(
        "UPDATE jobs SET status = ?1, finished_at = ?2, error = ?3 WHERE id = ?4 AND status = 'running'",
        params![status.as_str(), now, error, id.to_string()],
    )?;
    if changed == 0 {
        return Err(JobError::UnknownJob(id));
    }
    let job = get_job(conn, id)?.ok_or(JobError::UnknownJob(id))?;
    if matches!(
        status,
        JobStatus::Succeeded | JobStatus::Failed | JobStatus::Cancelled
    ) {
        crate::schedule::spawn_follow_up(conn, &job, now)?;
    }
    Ok(job)
}

/// Count jobs that finished (any status) after `since` (unix seconds).
pub fn count_finished_since(conn: &Connection, since: i64) -> Result<i64, JobError> {
    conn.query_row(
        "SELECT COUNT(*) FROM jobs WHERE finished_at IS NOT NULL AND finished_at > ?1",
        rusqlite::params![since],
        |row| row.get(0),
    )
    .map_err(Into::into)
}
