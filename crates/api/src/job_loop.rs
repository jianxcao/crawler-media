use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use std::{collections::HashMap, sync::Arc};

use crate::jobs_writer::JobsMutationError;
use jobs::{Job, JobError, Runner};
use parking_lot::Mutex;
use tokio::task::JoinHandle;

use crate::management::ApiState;
use crate::worker::StateRunner;

/// 控制后台 job_loop 的生命周期与正在运行的 blocking worker。
#[derive(Default)]
pub struct JobLoopControl {
    stopping: AtomicBool,
    active_workers: Mutex<Vec<JoinHandle<()>>>,
}

impl JobLoopControl {
    pub fn new() -> Self {
        Self {
            stopping: AtomicBool::new(false),
            active_workers: Mutex::new(Vec::new()),
        }
    }

    pub fn request_stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
    }

    pub fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    pub fn track_worker(&self, handle: JoinHandle<()>) {
        let mut workers = self.active_workers.lock();
        workers.retain(|h| !h.is_finished());
        workers.push(handle);
    }

    pub async fn drain(&self) {
        let handles = {
            let mut workers = self.active_workers.lock();
            std::mem::take(&mut *workers)
        };
        for handle in handles {
            let _ = handle.await;
        }
    }
}

pub struct JobLoopHandle {
    loop_task: JoinHandle<()>,
    control: Arc<JobLoopControl>,
    writable: Arc<std::sync::atomic::AtomicBool>,
}

impl JobLoopHandle {
    pub fn new(loop_task: JoinHandle<()>, control: Arc<JobLoopControl>) -> Self {
        Self {
            loop_task,
            control,
            writable: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        }
    }

    /// G-M5: true when another live instance owns the data directory, so this
    /// instance runs no background jobs (HTTP stays available, read-only).
    pub fn is_read_only(&self) -> bool {
        !self.writable.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn abort(&self) {
        self.control.request_stop();
        self.loop_task.abort();
    }

    pub async fn shutdown(self) -> Result<(), String> {
        self.control.request_stop();
        self.loop_task.abort();
        let _ = self.loop_task.await;
        self.control.drain().await;
        Ok(())
    }
}

pub fn spawn_job_loop(state: ApiState) -> JobLoopHandle {
    let control = state.job_loop_control();
    spawn_job_loop_with_control(state, Duration::from_secs(1), unix_now, control)
}

pub fn spawn_job_loop_with_lease(
    state: ApiState,
    first: std::io::Result<Option<Arc<crate::instance_lease::InstanceLease>>>,
) -> JobLoopHandle {
    let control = state.job_loop_control();
    spawn_job_loop_with_control_and_lease(state, Duration::from_secs(1), unix_now, control, first)
}

pub fn spawn_job_loop_with(
    state: ApiState,
    interval: Duration,
    clock: impl Fn() -> i64 + Send + 'static,
) -> JobLoopHandle {
    let control = state.job_loop_control();
    spawn_job_loop_with_control(state, interval, clock, control)
}

pub fn spawn_job_loop_with_control(
    state: ApiState,
    interval: Duration,
    clock: impl Fn() -> i64 + Send + 'static,
    control: Arc<JobLoopControl>,
) -> JobLoopHandle {
    let first = crate::instance_lease::acquire(&state.store);
    spawn_job_loop_with_control_and_lease(state, interval, clock, control, first)
}

pub fn spawn_job_loop_with_control_and_lease(
    state: ApiState,
    interval: Duration,
    clock: impl Fn() -> i64 + Send + 'static,
    control: Arc<JobLoopControl>,
    first: std::io::Result<Option<Arc<crate::instance_lease::InstanceLease>>>,
) -> JobLoopHandle {
    // G-M5 / H-1: only the instance holding the data-directory lease runs
    // background jobs. A read-only instance retries the lease every TTL/2
    // (a crashed holder's lease expires), and an instance whose lease was
    // taken over stops its jobs and goes back to retrying.
    let writable = state.instance_writable.clone();
    writable.store(first.is_ok(), std::sync::atomic::Ordering::SeqCst);
    if let Err(error) = &first {
        tracing::error!(%error, "实例锁冲突：本实例暂不运行后台任务（只读模式），将定期重试");
    }
    let clock: Arc<Mutex<Box<dyn Fn() -> i64 + Send>>> = Arc::new(Mutex::new(Box::new(clock)));
    let loop_control = control.clone();
    let loop_writable = writable.clone();
    let loop_task = tokio::spawn(lease_loop(
        state,
        loop_control,
        loop_writable,
        first,
        clock,
        interval,
    ));

    let mut handle = JobLoopHandle::new(loop_task, control);
    handle.writable = writable;
    handle
}

/// 租约得而复失的两种收尾。
enum RoundEnd {
    /// 正在停机：结束整个 loop。
    Stop,
    /// 租约被别的实例接管（或本实例降级为只读）：释放后重新排队等锁。
    Reacquire,
}

/// 外层：拿到数据目录租约 → 补做上个进程的收尾 → 跑自有轮次，直到停机或失锁。
///
/// Review L2: 拿租约、补做收尾、释放租约都要拿进程级 `Store` 锁，全部经
/// [`off_executor`] 落到 blocking 池，绝不占用 async 执行器。
async fn lease_loop(
    state: ApiState,
    loop_control: Arc<JobLoopControl>,
    loop_writable: Arc<std::sync::atomic::AtomicBool>,
    first: std::io::Result<Option<Arc<crate::instance_lease::InstanceLease>>>,
    clock: Arc<Mutex<Box<dyn Fn() -> i64 + Send>>>,
    interval: Duration,
) {
    let mut next = Some(first);
    loop {
        let attempt = match next.take() {
            Some(attempt) => attempt,
            None => {
                let lease_state = state.clone();
                off_executor("instance_lease_acquire", move || {
                    crate::instance_lease::acquire(&lease_state.store)
                })
                .await
                .unwrap_or_else(|| {
                    Err(std::io::Error::other(
                        "实例锁获取步骤未能完成（blocking 池拒绝任务）",
                    ))
                })
            }
        };
        let mut lease = match attempt {
            Ok(lease) => lease,
            Err(_) => {
                loop_writable.store(false, std::sync::atomic::Ordering::SeqCst);
                if loop_control.is_stopping() {
                    return;
                }
                tokio::time::sleep(crate::instance_lease::retry_interval()).await;
                continue;
            }
        };
        if !loop_writable.swap(true, std::sync::atomic::Ordering::SeqCst) {
            tracing::info!("已获取实例锁，恢复后台任务");
        }
        if let Some(active_lease) = lease.as_ref() {
            state
                .plugins()
                .process_supervisor()
                .attach_lease_owner(Arc::downgrade(active_lease));
        }
        let startup_state = state.clone();
        if let Some(Err(error)) = off_executor("ensure_writable_runtime_started", move || {
            startup_state.ensure_writable_runtime_started()
        })
        .await
        {
            tracing::error!(%error, "获取实例锁后启动可写运行时失败");
        }
        crate::root_reassign_work::notify(&state);
        recover_startup_work(&state).await;
        crate::plugins::process::lifecycle::start_enabled_process_plugins_on_startup(&state).await;
        let round_end = owner_round(&state, &loop_control, &mut lease, &clock, interval).await;
        // Always revoke plugin ownership and wait for child reaping BEFORE releasing the lease.
        state
            .plugins()
            .process_supervisor()
            .revoke_owner_and_stop_all()
            .await;
        match round_end {
            RoundEnd::Stop => return,
            RoundEnd::Reacquire => {
                loop_writable.store(false, std::sync::atomic::Ordering::SeqCst);
                state.notifications().pause_all_channels().await;
                loop_control.drain().await;
                // Review L2: `Drop for InstanceLease` 要拿 `Store` 锁释放租约行。
                if let Some(lease) = lease.take() {
                    off_executor("instance_lease_release", move || drop(lease)).await;
                }
                tokio::time::sleep(crate::instance_lease::retry_interval()).await;
            }
        }
    }
}

/// 上个进程留下的分阶段工作，拿到租约后先补到终态（只有持租约者会驱动）。
async fn recover_startup_work(state: &ApiState) {
    let reference_state = state.clone();
    off_executor("recover_reference_work", move || {
        for (stage, result) in [
            (
                "Subscribe references",
                recover_subscribe_references(&reference_state),
            ),
            (
                "Collection deletion",
                reference_state.store.recover_collection_deletions(),
            ),
            (
                "Downloader deletion",
                reference_state
                    .store
                    .recover_downloader_deletions(unix_now()),
            ),
            ("orphan Media", reference_state.store.recover_orphan_media()),
        ] {
            if let Err(error) = result {
                tracing::warn!(stage,%error,"Startup reference recovery deferred");
            }
        }
    })
    .await;

    // 未完成的 Library 重配置：只有这里（和启动路径）会把它们推进到终态。
    let resume_state = state.clone();
    if let Some(Err(error)) = off_executor("resume_library_reconfigurations", move || {
        crate::storage_operations::resume_library_reconfigurations(&resume_state)
    })
    .await
    {
        tracing::error!(%error, "恢复未完成的 Library 重配置操作失败");
    }
    // 上个进程可能正好停在「合并事务已落库、job 引用还没收敛」之间：此时
    // `unfinished_media_merges()` 已经为空，tick 里的 `if advanced` 分支永远不会
    // 再触发，孤儿引用就会一直指向已退休的 Media。开机无条件补一次（幂等）。
    let converge_state = state.clone();
    off_executor("converge_retired_media_refs", move || {
        crate::storage_operations::converge_retired_media_refs(&converge_state)
    })
    .await;
    // 用户删除同样是分阶段落库的，重启后要把没走完的清理接着走完。
    let removal_state = state.clone();
    if let Some(Err(error)) = off_executor("recover_pending_removals", move || {
        crate::user_removal::UserRemovalService::new(std::sync::Arc::new(removal_state))
            .recover_pending_removals()
    })
    .await
    {
        tracing::error!(%error, "恢复未完成的用户删除操作失败");
    }
    let strm_state = state.clone();
    if let Some(Err(error)) = off_executor("recover_pending_strm_transitions", move || {
        crate::strm_transition::recover_pending_strm_transitions(&strm_state)
    })
    .await
    {
        tracing::error!(%error, "恢复未完成的 STRM 转换操作失败");
    }
    let plugin_state = state.clone();
    if let Some(Err(error)) = off_executor("recover_plugin_work", move || {
        crate::plugins::recover_startup(&plugin_state)
    })
    .await
    {
        tracing::error!(%error, "恢复未完成的插件任务与命令投影失败");
    }
}

/// 持租约期间的轮次：每 `interval` 推进一次后台工作，直到停机或失锁。
async fn owner_round(
    state: &ApiState,
    loop_control: &JobLoopControl,
    lease: &mut Option<Arc<crate::instance_lease::InstanceLease>>,
    clock: &Arc<Mutex<Box<dyn Fn() -> i64 + Send>>>,
    interval: Duration,
) -> RoundEnd {
    // A failed user removal keeps its record; retry it periodically (backoff) instead
    // of only at the next lease acquisition.
    let mut next_removal_retry = read_clock(clock).saturating_add(USER_REMOVAL_RETRY_SECS);
    loop {
        if loop_control.is_stopping() {
            return RoundEnd::Stop;
        }
        if lease.as_ref().is_some_and(|lease| lease.is_lost()) {
            return RoundEnd::Reacquire;
        }
        let now = read_clock(clock);
        if now >= next_removal_retry {
            next_removal_retry = now.saturating_add(USER_REMOVAL_RETRY_SECS);
            let retry_state = state.clone();
            let retried = tokio::task::spawn_blocking(move || {
                let removal_res = crate::user_removal::UserRemovalService::new(
                    std::sync::Arc::new(retry_state.clone()),
                )
                .recover_pending_removals();
                if let Err(error) =
                    crate::strm_transition::recover_pending_strm_transitions(&retry_state)
                {
                    tracing::error!(%error, "重试未完成的 STRM 转换与订阅路径更新失败");
                }
                removal_res
            })
            .await;
            if let Ok(Err(error)) = retried {
                tracing::error!(%error, "重试未完成的用户删除操作失败");
            }
        }
        // Review L2: 到期阶段派发要读写 probe 表，同样不在执行器上做。
        {
            let probe = state.probe.clone();
            let now_ms = now.saturating_mul(1000);
            if let Some(Err(error)) =
                off_executor("probe_dispatch_due", move || probe.dispatch_due(now_ms, 32)).await
            {
                tracing::error!(%error, now, "【媒体探测】派发到期阶段失败");
            }
        }
        // Completion can wait on the catalog and coverage review can block on
        // filesystem stats. Independently tracked sweeps keep Job claims moving.
        let now_ms = now.saturating_mul(1_000);
        crate::completion::spawn_recovery(state, now_ms);
        crate::subscribe_coverage_review::spawn_recovery(state, now_ms);
        // tick 内 runner 会同步执行 worker（订阅搜索 → Indexer 抓 PT 站点，
        // 同步 ureq 阻塞 1-8s）。直接在 async 任务里跑会占满 tokio 工作
        // 线程，导致所有 HTTP 请求（含无锁的 /health）排队超时——
        // 表现就是「正在连接服务…」+ me 不返回。挪到 spawn_blocking 池。
        let state_clone = state.clone();
        let completion_clock = Arc::clone(clock);
        let worker_handle = tokio::task::spawn_blocking(move || {
            if state_clone.job_loop_control().is_stopping() {
                return;
            }
            if let Err(error) = run_pending_jobs_with_clock(
                &state_clone,
                now,
                || read_clock(&completion_clock),
                TickSource::Background,
            ) {
                tracing::error!(%error, now, "后台任务轮询失败");
            }
            // 播放会话心跳超时回收：停止上报的会话落成播放记录。
            let _ = state_clone
                .store
                .as_ref()
                .sweep_stale_sessions(now, crate::http::playback::session_timeout_secs());
            // Media 合并的持久阶段同样按轮推进（本人持有租约，别处不会驱动）；
            // 单条失败只告警，不停整轮后台工作。
            crate::storage_operations::advance_media_merges(
                &state_clone,
                read_clock(&completion_clock),
            );
        });
        loop_control.track_worker(worker_handle);
        let lost_notify = lease.as_ref().map(|l| l.lost_notify());
        tokio::select! {
            _ = tokio::time::sleep(interval) => {},
            _ = async {
                if let Some(n) = lost_notify.as_ref() {
                    n.notified().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {},
        }
    }
}

/// 一轮 tick 的来源：决定维护任务是否参与本轮调度。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TickSource {
    /// 正式后台 job_loop：维护任务正常执行。
    Background,
    /// `/jobs/tick` 开发入口：维护任务需要自己的 Queue 短锁，而该入口的 runner 调用
    /// 约定是持锁调用（`Queue::tick`），因此本轮不执行、只报告。
    DevHttp,
}

pub(crate) struct TickRun {
    pub finished: Vec<Job>,
    /// 仅开发入口非空：本轮被跳过的维护任务 kind。
    pub skipped_maintenance: Vec<String>,
}

fn recover_subscribe_references(state: &ApiState) -> Result<usize, crate::store::StoreError> {
    let pending = state.store.pending_subscribe_references(64)?;
    let mut failure = None;
    for candidate in &pending {
        let op = match candidate {
            Ok(op) => op,
            Err(error) => {
                tracing::error!(%error, "Invalid Subscribe reference recovery candidate; raw cursor advanced");
                failure = Some(crate::store::StoreError::Invalid(error.to_string()));
                continue;
            }
        };
        let id = op.subscribe_id();
        let guard = state.subscribe_guard(id);
        let Some(_guard) = guard.try_lock() else {
            continue;
        };
        if let Err(error) = state.store.abort_subscribe_creation(op) {
            tracing::error!(subscribe_id=%id, %error, "Subscribe reference recovery deferred");
            failure = Some(error);
        }
    }
    if let Some(error) = failure {
        return Err(error);
    }
    Ok(pending.len())
}

/// Claim work while holding the queue lock, execute it without the lock, then
/// briefly reacquire the queue to persist each outcome. Network-bound runners
/// must never make `/jobs` readers wait for the full Job duration.
pub(crate) fn run_pending_jobs_with_clock(
    state: &ApiState,
    now: i64,
    completion_clock: impl Fn() -> i64,
    source: TickSource,
) -> Result<TickRun, JobsMutationError> {
    if source == TickSource::DevHttp {
        let now_ms = now.saturating_mul(1_000);
        if let Err(error) = crate::completion::recover_due(state, now_ms) {
            tracing::warn!(%error, "订阅完成后续任务延后");
        }
        let _ = crate::subscribe_coverage_review::recover_sync(state, now_ms);
    }
    for (stage, result) in [
        ("Subscribe references", recover_subscribe_references(state)),
        (
            "Collection deletion",
            state.store.recover_collection_deletions(),
        ),
        (
            "Downloader deletion",
            state.store.recover_downloader_deletions(now),
        ),
        ("orphan Media", state.store.recover_orphan_media()),
    ] {
        if let Err(error) = result {
            tracing::warn!(stage,%error,"Durable reference recovery deferred");
        }
    }
    crate::subscribe_job_sync::reconcile_pending(state)?;
    crate::plugins::reconcile_pending_in_loop(state, now)?;
    let (claimed, skipped_maintenance) = claim_pending_jobs(state, now, source)?;
    let runner = StateRunner {
        state: state.clone(),
    };
    let mut finished = Vec::with_capacity(claimed.len());
    let active_guards = claimed
        .iter()
        .map(|job| {
            ActiveAttemptGuard::new(
                Arc::clone(&state.active_job_attempts),
                Arc::clone(&state.job_attempt_coordinator),
                job.clone(),
            )
        })
        .collect::<Vec<_>>();
    for (job, mut active_guard) in claimed.into_iter().zip(active_guards) {
        let job_name = job
            .def_id
            .and_then(|def_id| {
                crate::jobs_readers::read(&state.jobs_readers, |queue| queue.def_name(def_id))
                    .ok()
                    .flatten()
            })
            .unwrap_or_else(|| job.kind.as_str().to_owned());
        tracing::info!(job_id = %job.id, job_name = %job_name, kind = ?job.kind, "后台任务开始执行");
        let result = runner.run(&job);
        let persisted =
            persist_job_result(state, &job, result, completion_clock(), &mut active_guard)?;
        if let Some(persisted) = persisted {
            finished.push(persisted);
        } else {
            tracing::warn!(job_id = %job.id, attempt = job.attempt, "忽略超时后旧执行实例的完成结果");
        }
    }
    Ok(TickRun {
        finished,
        skipped_maintenance,
    })
}

fn claim_pending_jobs(
    state: &ApiState,
    now: i64,
    source: TickSource,
) -> Result<(Vec<Job>, Vec<String>), JobsMutationError> {
    let queue = state.jobs.acquire()?;
    let _coordinator = state.job_attempt_coordinator.lock();
    let active_attempts: Vec<_> = state.active_job_attempts.lock().values().cloned().collect();
    queue.recover_except(now, &active_attempts)?;
    let skipped_maintenance = schedule_due(&queue, now, source)?;
    let claimed = if source == TickSource::DevHttp {
        // 开发入口：只 claim 非维护任务，不取消排队中的维护任务，也不污染维护任务的最近报告
        claim_non_maintenance(&queue, now, 2)?
    } else {
        queue.claim(now, 2)?
    };
    drop(queue);
    let mut active = state.active_job_attempts.lock();
    for job in &claimed {
        active.insert(job.id, job.clone());
    }
    Ok((claimed, skipped_maintenance))
}

fn claim_non_maintenance(
    queue: &jobs::Queue,
    now: i64,
    limit: usize,
) -> Result<Vec<Job>, JobError> {
    let mut claimed = Vec::new();
    let mut skipped = Vec::new();
    while claimed.len() < limit {
        let batch = queue.claim(now, limit - claimed.len())?;
        if batch.is_empty() {
            break;
        }
        for job in batch {
            if job.kind.is_maintenance() {
                skipped.push(job);
            } else {
                claimed.push(job);
            }
        }
    }
    for job in skipped {
        // 将其无惩罚放回 queued 状态，不增加 attempt 也不记录错误
        if let Err(error) = queue.requeue_without_attempt(&job) {
            tracing::error!(job_id = %job.id, %error, "将维护任务放回队列失败");
        }
    }
    Ok(claimed)
}

/// 按 tick 来源排期。
///
/// 开发入口**不为维护 def 生成子任务**。返回被跳过的维护 kind。
fn schedule_due(
    queue: &jobs::Queue,
    now: i64,
    source: TickSource,
) -> Result<Vec<String>, JobError> {
    if source == TickSource::Background {
        queue.ensure_scheduled(now)?;
        return Ok(Vec::new());
    }
    let mut skipped = Vec::new();
    for def in queue.list_defs()? {
        if !def.enabled {
            continue;
        }
        if !def.kind.is_maintenance() {
            queue.ensure_scheduled_for(now, def.id)?;
            continue;
        }
        skipped.push(def.kind.as_str().to_string());
        tracing::warn!(
            kind = def.kind.as_str(),
            "开发入口 /jobs/tick 不执行维护任务，交给后台 job_loop"
        );
    }
    Ok(skipped)
}

fn persist_job_result(
    state: &ApiState,
    job: &Job,
    result: Result<(), String>,
    finished_at: i64,
    active_guard: &mut ActiveAttemptGuard,
) -> Result<Option<Job>, JobsMutationError> {
    // Busy is an admission failure, not an executed Job failure. Preserve the
    // result and active-attempt fence while retrying, without retaining the
    // coordinator (claim/recovery must still inspect other attempts).
    loop {
        let queue = match state.jobs.acquire() {
            Ok(queue) => queue,
            Err(store::StoreError::WriteBusy) => {
                tracing::warn!(job_id = %job.id, attempt = job.attempt,
                    "Jobs completion writer busy; retaining result and attempt fence for retry");
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            Err(error) => return Err(JobsMutationError::Acquire(error)),
        };
        let coordinator = state.job_attempt_coordinator.lock();
        let persisted = match &result {
            Ok(()) => queue.succeed_claimed(job, finished_at),
            Err(error) => queue.fail_claimed(job, finished_at, error),
        };
        match persisted {
            Err(JobError::Sqlite(rusqlite::Error::SqliteFailure(code, _)))
                if matches!(
                    code.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                ) =>
            {
                drop(coordinator);
                drop(queue);
                tracing::warn!(job_id = %job.id, attempt = job.attempt, sqlite_code = ?code,
                    "Jobs completion SQL busy; retaining result and attempt fence for retry");
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            Err(error) => {
                tracing::error!(job_id = %job.id, attempt = job.attempt, %error,
                    "Jobs completion persistence failed after execution");
                return Err(error.into());
            }
            Ok(persisted) => {
                if persisted.is_some() {
                    match &result {
                        Ok(()) => {
                            tracing::info!(job_id = %job.id, kind = ?job.kind, "后台任务执行成功")
                        }
                        Err(error) => {
                            tracing::error!(job_id = %job.id, kind = ?job.kind, %error, "后台任务执行失败")
                        }
                    }
                }
                let mut active = state.active_job_attempts.lock();
                if active
                    .get(&job.id)
                    .is_some_and(|attempt| same_attempt(attempt, job))
                {
                    active.remove(&job.id);
                }
                active_guard.disarm();
                return Ok(persisted);
            }
        }
    }
}

type ActiveJobMap = HashMap<domain::JobId, Job>;

struct ActiveAttemptGuard {
    active: Arc<Mutex<ActiveJobMap>>,
    coordinator: Arc<Mutex<()>>,
    job: Job,
    armed: bool,
}

impl ActiveAttemptGuard {
    fn new(active: Arc<Mutex<ActiveJobMap>>, coordinator: Arc<Mutex<()>>, job: Job) -> Self {
        Self {
            active,
            coordinator,
            job,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ActiveAttemptGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let _coordinator = self.coordinator.lock();
        let mut active = self.active.lock();
        if active
            .get(&self.job.id)
            .is_some_and(|attempt| same_attempt(attempt, &self.job))
        {
            active.remove(&self.job.id);
        }
    }
}

fn same_attempt(left: &Job, right: &Job) -> bool {
    left.id == right.id && left.attempt == right.attempt && left.started_at == right.started_at
}

fn read_clock(clock: &Arc<Mutex<Box<dyn Fn() -> i64 + Send>>>) -> i64 {
    (clock.lock())()
}

/// 在 blocking 池上跑一个同步 Store / 恢复步骤，绝不在 async 执行器上阻塞。
///
/// Review L2: 这些步骤会拿进程级 `Store` 锁（`instance_lease::acquire` 还会在锁内
/// 打开一条 app.db 连接）。直接在 `tokio::spawn` 的任务里跑，长批持锁期间整个
/// runtime 都会被卡住。`None` 表示 blocking 任务没能执行完（池拒绝或 panic），
/// 已按 `error!` 记录。
async fn off_executor<T: Send + 'static>(
    step: &'static str,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    match tokio::task::spawn_blocking(work).await {
        Ok(value) => Some(value),
        Err(error) => {
            tracing::error!(step, %error, "后台阻塞步骤未能完成");
            None
        }
    }
}

pub fn unix_now() -> i64 {
    crate::store::unix_now()
}

/// Seconds between background retries of user removals that are still pending or failed.
const USER_REMOVAL_RETRY_SECS: i64 = 60;

#[cfg(test)]
#[path = "job_loop_result_tests.rs"]
mod result_tests;
