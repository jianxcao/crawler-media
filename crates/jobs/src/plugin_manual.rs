use domain::{JobId, PluginOperationId, PluginTaskBindingId};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{JobError, JobIdentity, JobKind, Queue, QueueRead};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewPluginManualJob {
    pub operation_id: PluginOperationId,
    pub binding_id: PluginTaskBindingId,
    pub generation: i64,
    pub definition_revision: i64,
    /// Effective input after resolving any default configuration in app.db.
    pub input: Value,
}

// This is a host command's dispatch receipt, not a new Job kind in the
// receipts schema. The other command slots are indexed by u32 revisions.
// A single slot outside that entire range belongs to each manual operation,
// regardless of how many times its app.db revision changes during recovery.
const MANUAL_DISPATCH_SEQUENCE: i64 = u32::MAX as i64 + 1;

enum Slot {
    Vacant,
    Closed,
    Sent {
        binding_id: PluginTaskBindingId,
        job_id: JobId,
        generation: i64,
        request_key: String,
    },
}

impl Slot {
    fn ids(self) -> Option<(PluginTaskBindingId, JobId)> {
        match self {
            Self::Sent {
                binding_id, job_id, ..
            } => Some((binding_id, job_id)),
            Self::Closed | Self::Vacant => None,
        }
    }
}

fn read_slot(conn: &Connection, operation_id: PluginOperationId) -> Result<Slot, JobError> {
    let row: Option<(String, Option<i64>, String)> = conn
        .query_row(
            "SELECT job_id, generation, request_key FROM plugin_operation_receipts
         WHERE operation_id=?1 AND kind='plugin_command' AND sequence=?2",
            params![operation_id.to_string(), MANUAL_DISPATCH_SEQUENCE],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((id, generation, request_key)) = row else {
        return Ok(Slot::Vacant);
    };
    if id.is_empty() && generation.is_none() && request_key.is_empty() {
        return Ok(Slot::Closed);
    }
    let malformed = || JobError::Identity("invalid plugin manual dispatch receipt".into());
    let (binding_id, revision, digest): (PluginTaskBindingId, i64, String) =
        serde_json::from_str(&request_key)?;
    if revision <= 0 || digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(malformed());
    }
    Ok(Slot::Sent {
        binding_id,
        generation: generation.ok_or_else(malformed)?,
        job_id: id.parse().map_err(|_| malformed())?,
        request_key,
    })
}

fn current_definition(
    conn: &Connection,
    run: &NewPluginManualJob,
) -> Result<crate::JobDef, JobError> {
    let stale = || JobError::Conflict("plugin task is disabled or changed".into());
    let def_id = crate::plugin_tasks::read_fence(conn, run.binding_id)?
        .filter(|f| {
            !f.closed
                && f.generation == run.generation
                && f.definition_revision == run.definition_revision
        })
        .and_then(|f| f.def_id)
        .ok_or_else(stale)?;
    crate::schedule::get_def(conn, def_id)?
        .filter(|d| {
            d.enabled
                && d.kind == JobKind::PluginTask
                && d.scope == crate::JobScope::PluginTask(run.binding_id)
        })
        .ok_or_else(stale)
}

impl Queue {
    /// A one-shot Job and its proof are inseparable. Retain only the input
    /// digest after Job pruning; a matching retry never redelivers the work.
    pub fn enqueue_plugin_manual(&self, run: &NewPluginManualJob) -> Result<JobId, JobError> {
        let digest = Sha256::digest(serde_json::to_vec(&run.input)?);
        let key = serde_json::to_string(&(
            run.binding_id,
            run.definition_revision,
            format!("{digest:x}"),
        ))?;
        self.with_connection(|conn| {
            let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
            match read_slot(&tx, run.operation_id)? {
                Slot::Sent {
                    job_id,
                    generation,
                    request_key,
                    ..
                } => {
                    if generation != run.generation || request_key != key {
                        return Err(JobError::Conflict("manual dispatch intent changed".into()));
                    }
                    tx.commit()?;
                    return Ok(job_id);
                }
                Slot::Closed => return Err(JobError::PluginTaskDispatchClosed),
                Slot::Vacant => {}
            }
            let def = current_definition(&tx, run)?;
            let mut payload: Value = serde_json::from_str(&def.payload)?;
            let fields = payload
                .as_object_mut()
                .ok_or_else(|| JobError::Identity("plugin task requires object payload".into()))?;
            fields.insert(
                "manual".into(),
                json!({
                    "operation_id": run.operation_id, "generation": run.generation,
                    "definition_revision": run.definition_revision,
                }),
            );
            fields.insert("input".into(), run.input.clone());
            let job = crate::store::insert_job(
                &tx,
                None,
                JobIdentity::plugin_task(run.binding_id),
                &payload.to_string(),
                0,
                def.concurrency_key.as_deref(),
                def.timeout_secs,
            )?;
            tx.execute(
                "INSERT INTO plugin_operation_receipts
                     (operation_id,kind,sequence,job_id,generation,request_key)
                 VALUES (?1,'plugin_command',?2,?3,?4,?5)",
                params![
                    run.operation_id.to_string(),
                    MANUAL_DISPATCH_SEQUENCE,
                    job.id.to_string(),
                    run.generation,
                    key
                ],
            )?;
            tx.commit()?;
            Ok(job.id)
        })
    }

    /// A vacant read alone cannot prove failure. Persist a negative receipt
    /// under the same writer as enqueue so no late dispatcher can win.
    pub fn close_plugin_manual_dispatch(
        &self,
        id: PluginOperationId,
    ) -> Result<Option<(PluginTaskBindingId, JobId)>, JobError> {
        self.with_connection(|conn| {
            let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
            let slot = read_slot(&tx, id)?;
            if matches!(slot, Slot::Vacant) {
                tx.execute(
                    "INSERT INTO plugin_operation_receipts
                         (operation_id,kind,sequence,job_id,generation,request_key)
                     VALUES (?1,'plugin_command',?2,'',NULL,'')",
                    params![id.to_string(), MANUAL_DISPATCH_SEQUENCE],
                )?;
            }
            tx.commit()?;
            Ok(slot.ids())
        })
    }
}

impl QueueRead<'_> {
    pub fn plugin_manual_dispatch(
        &self,
        id: PluginOperationId,
    ) -> Result<Option<(PluginTaskBindingId, JobId)>, JobError> {
        self.with_connection(|conn| Ok(read_slot(conn, id)?.ids()))
    }
}
