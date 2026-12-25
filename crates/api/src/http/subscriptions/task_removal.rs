use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::response::Response;
use domain::SubscribeId;

use crate::management::ApiState;

use super::{deletion, removal};

mod snapshot;
pub(crate) use snapshot::{
    TaskDeletionSnapshot, capture_absent_boost_intents, capture_task_deletion_snapshot,
    finalize_deleted_task_from_snapshot,
};

pub(crate) struct TorrentRemovalReport {
    pub(crate) removed: Vec<domain::Torrent>,
    pub(crate) pending_cleared: usize,
    pub(crate) errors: Vec<String>,
    pub(crate) admission_rejected: Option<Response>,
}

impl TorrentRemovalReport {
    fn empty() -> Self {
        Self {
            removed: Vec::new(),
            pending_cleared: 0,
            errors: Vec::new(),
            admission_rejected: None,
        }
    }
}

pub(crate) async fn remove_torrents_from_client(
    state: &ApiState,
    targets: Vec<deletion::TorrentRemovalTarget>,
) -> TorrentRemovalReport {
    if targets.is_empty() {
        return TorrentRemovalReport::empty();
    }
    let state_clone = state.clone();
    match tokio::task::spawn_blocking(move || remove_targets_blocking(&state_clone, targets)).await
    {
        Ok(report) => report,
        Err(error) => {
            tracing::error!(%error, "下载器清理任务失败");
            TorrentRemovalReport {
                removed: Vec::new(),
                pending_cleared: 0,
                errors: vec![format!("下载器清理任务失败: {error}")],
                admission_rejected: None,
            }
        }
    }
}

/// One physical Downloader task together with every pending row naming it.
type FrozenClients =
    HashMap<Option<domain::DownloaderId>, (domain::DownloaderId, Arc<dyn downloader::Downloader>)>;

struct OutstandingTask {
    subscribe_id: SubscribeId,
    key: TaskKey,
    downloader_id: domain::DownloaderId,
    client: Arc<dyn downloader::Downloader>,
    endpoint: Option<String>,
    identity: Option<String>,
    identity_proven_live: bool,
    targets: Vec<deletion::TorrentRemovalTarget>,
}

/// Group rows which may share a physical task; grouping by content does not
/// grant ownership. The captured operations separately prove the effect.
#[derive(Clone, PartialEq, Eq)]
enum TaskKey {
    Proven(String),
    Enclosure(String),
}

fn task_key(identity: Option<&String>, enclosure: &str) -> TaskKey {
    match identity {
        Some(hash) => TaskKey::Proven(hash.clone()),
        None => TaskKey::Enclosure(enclosure.to_string()),
    }
}

/// Resolve every target's proved identity before deleting anything, group the
/// rows that name one physical task, then delete each task exactly once. Doing
/// the resolution first is what lets a second HTTP enclosure of the same task
/// be cleared after the first deletion removed its live ownership mark.
fn remove_targets_blocking(
    state: &ApiState,
    targets: Vec<deletion::TorrentRemovalTarget>,
) -> TorrentRemovalReport {
    let mut report = TorrentRemovalReport::empty();
    let mut deleting_enclosures = HashSet::new();
    let mut frozen_clients = FrozenClients::new();
    let mut tasks: Vec<OutstandingTask> = Vec::new();
    for target in targets {
        match plan_outstanding_target(state, target, &mut frozen_clients, &mut tasks) {
            Ok(planned) => {
                deleting_enclosures.insert(planned);
            }
            Err(error) => report.errors.push(error),
        }
    }
    for task in tasks {
        if report.admission_rejected.is_some() {
            break;
        }
        remove_one_task(state, &task, &deleting_enclosures, &mut report);
    }
    report
}

fn plan_outstanding_target(
    state: &ApiState,
    target: deletion::TorrentRemovalTarget,
    frozen_clients: &mut FrozenClients,
    tasks: &mut Vec<OutstandingTask>,
) -> Result<(domain::SubscribeId, String), String> {
    let planned = match ensure_targets_current(state, std::slice::from_ref(&target))
        .and_then(|_| plan_frozen_client(state, &target, frozen_clients))
    {
        Ok(planned) => planned,
        Err(error) => {
            tracing::error!(torrent = %target.torrent().title, %error, "无法规划下载任务清理");
            return Err(format!(
                "删除下载任务失败 {}: {error}",
                target.torrent().title
            ));
        }
    };
    let enclosure = target.torrent().enclosure.clone();
    let subscribe_id = target.subscribe_id;
    let key = task_key(planned.identity.as_ref(), &enclosure);
    match tasks.iter_mut().find(|task| {
        task.subscribe_id == subscribe_id && task.endpoint == planned.endpoint && task.key == key
    }) {
        Some(task) => {
            task.identity_proven_live |= planned.identity_proven_live;
            task.targets.push(target);
        }
        None => tasks.push(OutstandingTask {
            subscribe_id,
            key,
            downloader_id: planned.downloader_id,
            client: planned.client,
            endpoint: planned.endpoint,
            identity: planned.identity,
            identity_proven_live: planned.identity_proven_live,
            targets: vec![target],
        }),
    }
    Ok((subscribe_id, enclosure))
}

struct FrozenPlan {
    downloader_id: domain::DownloaderId,
    client: Arc<dyn downloader::Downloader>,
    endpoint: Option<String>,
    identity: Option<String>,
    identity_proven_live: bool,
}

fn plan_frozen_client(
    state: &ApiState,
    target: &deletion::TorrentRemovalTarget,
    frozen_clients: &mut FrozenClients,
) -> Result<FrozenPlan, downloader::DownloaderError> {
    let (downloader_id, client) =
        if let Some((id, client)) = frozen_clients.get(&target.downloader_id()) {
            (*id, client.clone())
        } else {
            let (id, client) =
                crate::delivery::resolve_frozen_action_target(state, target.downloader_id())?;
            frozen_clients.insert(target.downloader_id(), (id, client.clone()));
            (id, client)
        };
    let endpoint = client.endpoint();
    if endpoint.is_none() {
        tracing::warn!(downloader_id = ?target.downloader_id(), "downloader client cannot report its endpoint");
    }
    let (identity, identity_proven_live) = if target.row.operation_id.is_some() {
        let op = target
            .operation
            .as_ref()
            .filter(|op| {
                op.state == store::DownloadOperationState::Submitted
                    && op.downloader_retired_at.is_none()
                    && op.subscribe_id == Some(target.subscribe_id)
                    && op.enclosure == target.torrent().enclosure
                    && op.downloader_id == target.downloader_id()
                    && op.info_hash == target.row.info_hash
                    && op.endpoint_fingerprint == endpoint
            })
            .ok_or_else(|| {
                downloader::unproven("observed download operation or endpoint changed")
            })?;
        (
            op.info_hash
                .clone()
                .ok_or_else(|| downloader::unproven("missing confirmed task hash"))?,
            false,
        )
    } else {
        let identity = removal::proven_task_identity(client.as_ref(), target.torrent())?
            .ok_or_else(|| {
                downloader::unproven("HTTP enclosure could not prove an actual downloader identity")
            })?;
        (identity, true)
    };
    Ok(FrozenPlan {
        downloader_id,
        client,
        endpoint,
        identity: Some(identity),
        identity_proven_live,
    })
}

enum LocalWriteFailure {
    Admission(Response),
    Store(String),
}

fn remove_one_task(
    state: &ApiState,
    task: &OutstandingTask,
    deleting_enclosures: &HashSet<(domain::SubscribeId, String)>,
    report: &mut TorrentRemovalReport,
) {
    let Some(first) = task.targets.first() else {
        return;
    };
    match removal::is_task_protected(
        state,
        first,
        task.client.as_ref(),
        task.identity.as_deref(),
        task.endpoint.as_deref(),
        deleting_enclosures,
    ) {
        Ok(true) => {
            for target in &task.targets {
                if persist_removed_pending(state, target, report) {
                    report.pending_cleared += 1;
                }
                if report.admission_rejected.is_some() {
                    break;
                }
            }
        }
        Ok(false) => remove_exclusive_task(state, task, first, report),
        Err(error) => {
            for target in &task.targets {
                tracing::error!(torrent = %target.torrent().title, %error, "无法确认下载任务所有权");
                report.errors.push(format!(
                    "删除下载任务失败 {}: {error}",
                    target.torrent().title
                ));
            }
        }
    }
}

fn enter_removal_downloader_guard(
    state: &ApiState,
    dl_id: domain::DownloaderId,
    targets: &[deletion::TorrentRemovalTarget],
    errors: &mut Vec<String>,
) -> Result<Option<crate::management::DownloaderDeliveryGuard>, ()> {
    if dl_id.as_uuid().is_nil() {
        return Ok(None);
    }
    let Some(guard) = state.try_enter_downloader_delivery(dl_id) else {
        for target in targets {
            errors.push(format!(
                "删除下载任务失败 {}: 目标下载器正在删除中，请重试",
                target.torrent().title
            ));
        }
        return Err(());
    };
    match state.store.get_downloader(dl_id) {
        Ok(Some(_)) => Ok(Some(guard)),
        Ok(None) => {
            for target in targets {
                errors.push(format!(
                    "删除下载任务失败 {}: 目标下载器已删除",
                    target.torrent().title
                ));
            }
            Err(())
        }
        Err(error) => {
            for target in targets {
                errors.push(format!(
                    "删除下载任务失败 {}: {error}",
                    target.torrent().title
                ));
            }
            Err(())
        }
    }
}

fn ensure_targets_current(
    state: &ApiState,
    targets: &[deletion::TorrentRemovalTarget],
) -> Result<(), downloader::DownloaderError> {
    let store = &state.store;
    let read = store
        .with_read_snapshot(
            &[store::Db::Subscribe],
            crate::http::store_wait::STORE_READ_WAIT,
            || {
                for target in targets {
                    if !store.observed_cleanup_row_is_current(target.subscribe_id, &target.row)? {
                        return Ok(false);
                    }
                    if let Some(op) = &target.operation
                        && !store
                            .get_download_operation(&op.operation_id)?
                            .is_some_and(|current| current.revision == op.revision)
                    {
                        return Ok(false);
                    }
                }
                Ok::<_, store::StoreError>(true)
            },
        )
        .map_err(|e| downloader::DownloaderError::Message(e.to_string()))?
        .map_err(|e| downloader::DownloaderError::Message(e.to_string()))?;
    if !read {
        return Err(downloader::unproven(
            "pending download changed before removal",
        ));
    }
    Ok(())
}

fn authorize_removal_decision<'a>(
    task: &'a OutstandingTask,
    snapshot: &TaskDeletionSnapshot,
) -> Result<(removal::RemovalDecision, Option<&'a str>), downloader::DownloaderError> {
    let operations = task
        .targets
        .iter()
        .filter_map(|target| target.operation.as_ref());
    let mut absent = false;
    let mut preserve = false;
    if let Some(hash) = task.identity.as_deref() {
        for op in operations {
            match removal::verify_removal_target(task.client.as_ref(), hash, op)? {
                decision @ removal::RemovalDecision::Live { .. } => {
                    return Ok((decision, Some(&op.operation_id)));
                }
                removal::RemovalDecision::Absent => absent = true,
                removal::RemovalDecision::Preserve => preserve = true,
            }
        }
    }
    if absent && !preserve {
        return Ok((removal::RemovalDecision::Absent, None));
    }
    // In-process/explicitly attached downloads can resolve their own
    // enclosure, but an ownerless row cannot adopt another recorded delivery.
    if !preserve
        && task.identity_proven_live
        && snapshot.owned_records.is_empty()
        && snapshot.piggybacked_ops.is_empty()
    {
        return Ok((
            removal::RemovalDecision::Live {
                task_instance_id: None,
                session_id: None,
            },
            None,
        ));
    }
    Ok((removal::RemovalDecision::Preserve, None))
}

fn report_task_error(
    task: &OutstandingTask,
    report: &mut TorrentRemovalReport,
    error: impl std::fmt::Display,
) {
    for target in &task.targets {
        tracing::warn!(torrent = %target.torrent().title, %error, "无法安全移除下载任务");
        report.errors.push(format!(
            "删除下载任务失败 {}: {error}",
            target.torrent().title
        ));
    }
}

fn remove_exclusive_task(
    state: &ApiState,
    task: &OutstandingTask,
    first: &deletion::TorrentRemovalTarget,
    report: &mut TorrentRemovalReport,
) {
    let dl_id = task.downloader_id;
    let Ok(_dl_guard) =
        enter_removal_downloader_guard(state, dl_id, &task.targets, &mut report.errors)
    else {
        return;
    };
    if let Err(response) = state
        .require_writable()
        .and_then(|_| state.require_write_admitted())
    {
        report.admission_rejected = Some(response);
        return;
    }
    let (snapshot, delete_result) = match remove_capture_and_dispatch(state, task, first) {
        Ok(result) => result,
        Err(error) => {
            report_task_error(task, report, error);
            return;
        }
    };
    match delete_result {
        Ok(()) => {
            tracing::info!(
                torrent = %first.torrent().title,
                hash = ?task.identity,
                endpoint = ?task.endpoint,
                pending = task.targets.len(),
                "已从下载器移除证实归属的任务"
            );
            if let Err(failure) = mark_deleted_task_ownership(state, &snapshot, true) {
                match failure {
                    LocalWriteFailure::Admission(response) => {
                        report.admission_rejected = Some(response);
                    }
                    LocalWriteFailure::Store(error) => {
                        for target in &task.targets {
                            report.errors.push(format!(
                                "记录已删除下载任务失败 {}: {error}",
                                target.torrent().title
                            ));
                        }
                    }
                }
                return;
            }
            for target in &task.targets {
                if persist_removed_pending(state, target, report) {
                    report.removed.push(target.torrent().clone());
                    report.pending_cleared += 1;
                }
                if report.admission_rejected.is_some() {
                    break;
                }
            }
        }
        Err(error) => {
            for target in &task.targets {
                tracing::error!(torrent = %target.torrent().title, %error, "无法安全移除下载任务");
                report.errors.push(format!(
                    "删除下载任务失败 {}: {error}",
                    target.torrent().title
                ));
            }
        }
    }
}

fn remove_capture_and_dispatch(
    state: &ApiState,
    task: &OutstandingTask,
    first: &deletion::TorrentRemovalTarget,
) -> Result<
    (
        TaskDeletionSnapshot,
        Result<(), downloader::DownloaderError>,
    ),
    downloader::DownloaderError,
> {
    use downloader::DownloaderError;
    use removal::RemovalDecision;

    let Some(hash) = task.identity.as_deref() else {
        return Err(downloader::unproven("missing confirmed task hash"));
    };
    let mut snapshot = capture_task_deletion_snapshot(
        &state.store,
        task.downloader_id,
        Some(hash),
        task.endpoint.as_deref(),
        &[],
    )
    .map_err(DownloaderError::Message)?;
    ensure_targets_current(state, &task.targets)?;
    let operation_ids: HashSet<_> = task
        .targets
        .iter()
        .filter_map(|target| target.row.operation_id.as_deref())
        .collect();
    let absent_tags = snapshot.ownership_tags_matching(|owner| operation_ids.contains(owner));
    let absent_boost_facts = capture_absent_boost_intents(
        &state.store,
        task.downloader_id,
        hash,
        task.endpoint.as_deref(),
        Some(&absent_tags),
    )
    .map_err(DownloaderError::Message)?;
    let (decision, operation) = authorize_removal_decision(task, &snapshot)?;
    let matches = |owner: &str, session: Option<&str>, instance: Option<&str>| match &decision {
        RemovalDecision::Live {
            session_id: Some(s),
            task_instance_id: Some(i),
        } => {
            operation == Some(owner)
                || (session == Some(s.as_str()) && instance == Some(i.as_str()))
        }
        RemovalDecision::Live { .. } => operation == Some(owner),
        RemovalDecision::Absent => operation_ids.contains(owner),
        RemovalDecision::Preserve => false,
    };
    let uncertain_piggybacks = capture_unproven_reuses(&snapshot, &decision, operation);
    snapshot.retain_operations(matches);
    let tags = snapshot.ownership_tags();
    let now = crate::job_loop::unix_now();
    let delete_result = match decision {
        RemovalDecision::Live {
            task_instance_id,
            session_id,
        } => {
            snapshot.boost_facts =
                crate::download_service::task_delete_boost::stage_boost_tasks_before_delete(
                    state,
                    task.client.as_ref(),
                    task.downloader_id,
                    hash,
                    true,
                    now,
                    Some(&tags),
                )?;
            // Staging may run additional RPCs or filesystem checks; do not
            // reuse prior authorization if the remote generation changed there.
            if !snapshot.boost_facts.is_empty() {
                let expected = RemovalDecision::Live {
                    task_instance_id: task_instance_id.clone(),
                    session_id: session_id.clone(),
                };
                if authorize_removal_decision(task, &snapshot)? != (expected, operation) {
                    return Err(downloader::unproven(
                        "remote task changed while preparing removal",
                    ));
                }
            }
            ensure_targets_current(state, &task.targets)?;
            delete_planned_task(
                task,
                first,
                task_instance_id.as_deref(),
                session_id.as_deref(),
            )
        }
        RemovalDecision::Absent => {
            snapshot.boost_facts = absent_boost_facts;
            Ok(())
        }
        RemovalDecision::Preserve => {
            return Err(downloader::unproven(
                "remote task ownership could not be verified for removal",
            ));
        }
    };
    if delete_result.is_ok() {
        settle_reuses_after_observed_absence(&mut snapshot, task, hash, uncertain_piggybacks);
    }
    Ok((snapshot, delete_result))
}

fn capture_unproven_reuses(
    snapshot: &TaskDeletionSnapshot,
    decision: &removal::RemovalDecision,
    operation: Option<&str>,
) -> Vec<store::DownloadOperationRecord> {
    use removal::RemovalDecision;
    // Hash-only Downloaders cannot identify piggybacks that reused an
    // earlier operation's tag. Keep potential matches from the pre-RPC
    // endpoint snapshot, but never let them authorize the mutation.
    if operation.is_some()
        && matches!(decision, RemovalDecision::Live { .. })
        && !matches!(
            decision,
            RemovalDecision::Live {
                session_id: Some(_),
                task_instance_id: Some(_),
            }
        )
    {
        snapshot
            .piggybacked_ops
            .iter()
            .filter(|op| {
                op.outcome_code.as_deref() == Some("existing_owned")
                    && Some(op.operation_id.as_str()) != operation
            })
            .cloned()
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    }
}

/// A success acknowledgement plus definite absence on the same frozen
/// endpoint is sufficient to settle the exact old receipts. Any new task or
/// inconclusive observation preserves them, without attempting removal again.
fn settle_reuses_after_observed_absence(
    snapshot: &mut TaskDeletionSnapshot,
    task: &OutstandingTask,
    hash: &str,
    uncertain_piggybacks: Vec<store::DownloadOperationRecord>,
) {
    if !uncertain_piggybacks.is_empty()
        && task
            .client
            .query_task_status(hash, "")
            .is_ok_and(|query| !query.exists)
    {
        snapshot.piggybacked_ops.extend(uncertain_piggybacks);
    }
}

fn delete_planned_task(
    task: &OutstandingTask,
    first: &deletion::TorrentRemovalTarget,
    task_instance_id: Option<&str>,
    session_id: Option<&str>,
) -> Result<(), downloader::DownloaderError> {
    match (
        task.identity.as_deref(),
        task_instance_id.map(str::trim).filter(|s| !s.is_empty()),
    ) {
        (Some(hash), Some(inst_id)) => task
            .client
            .delete_task_instance(hash, inst_id, session_id, true),
        (Some(hash), None) => task.client.delete_task(hash, true),
        (None, _) => task.client.remove_owned(first.torrent(), true),
    }
}

fn mark_deleted_task_ownership(
    state: &ApiState,
    snapshot: &TaskDeletionSnapshot,
    delete_files: bool,
) -> Result<(), LocalWriteFailure> {
    let now = crate::job_loop::unix_now();
    match crate::http::store_wait::with_foreground_store(state, |store| {
        finalize_deleted_task_from_snapshot(store, snapshot, delete_files, now)
    }) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => {
            tracing::warn!(%error, downloader_id = %snapshot.downloader_id, info_hash = ?snapshot.norm_hash, "标记下载任务归属为已删除失败");
            Err(LocalWriteFailure::Store(error))
        }
        Err(response) => Err(LocalWriteFailure::Admission(response)),
    }
}

fn persist_removed_pending(
    state: &ApiState,
    target: &deletion::TorrentRemovalTarget,
    report: &mut TorrentRemovalReport,
) -> bool {
    let subscribe_id = target.subscribe_id;
    let torrent = target.torrent();
    match crate::http::store_wait::with_foreground_store(state, |store| {
        store.delete_observed_cleanup_row(subscribe_id, &target.row)
    }) {
        Ok(Ok(true)) => true,
        Ok(Ok(false)) => {
            report
                .errors
                .push(format!("下载任务已变更，拒绝清理 {}", torrent.title));
            false
        }
        Ok(Err(error)) => {
            tracing::error!(
                %error,
                subscribe_id = %subscribe_id,
                enclosure = %torrent.enclosure,
                "无法记录已删除的下载任务归属"
            );
            report
                .errors
                .push(format!("记录已删除下载任务失败 {}: {error}", torrent.title));
            false
        }
        Err(response) => {
            if report.admission_rejected.is_none() {
                report.admission_rejected = Some(response);
            }
            false
        }
    }
}
