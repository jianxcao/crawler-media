//! Managed child-process plugin supervisor (spawn, healthz, backoff, graceful stop).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use axum::http::Method;
use parking_lot::{Mutex, RwLock};
use tokio::sync::{Notify, watch};

use super::uds_client::send_json_request;
use super::{ProcessError, ProcessPluginSpec, ProcessPluginState, ProcessPluginStatusView};

mod child_owner;
mod runner;
pub use child_owner::run_guardian;
pub(crate) use runner::verify_and_prepare_binary;
use runner::{prepare_private_dir, remove_socket_if_owned, supervise_loop};

const HEALTH_POLL_INTERVAL: Duration = Duration::from_secs(10);
const HEALTH_RPC_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_CONSECUTIVE_HEALTH_FAILS: u32 = 3;
const BACKOFF_SCHEDULE_SECS: &[u64] = &[1, 2, 4, 8, 16, 30];
const CRASH_WINDOW: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, PartialEq, Eq)]
enum StopPhase {
    Running,
    Stopping,
    Reaped,
    Failed(String),
}

struct OwnerState {
    epoch: u64,
    lease: Option<Weak<crate::instance_lease::InstanceLease>>,
    lease_ever_bound: bool,
}

#[derive(Clone)]
pub(crate) struct ProcessOwner {
    epoch: u64,
    state: Arc<RwLock<OwnerState>>,
}

impl ProcessOwner {
    pub(crate) fn is_current(&self) -> bool {
        let owner = self.state.read();
        if owner.epoch != self.epoch {
            return false;
        }
        if !owner.lease_ever_bound {
            return true;
        }
        owner
            .lease
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|lease| !lease.is_lost())
    }

    pub(crate) fn lost_notify(&self) -> Option<Arc<Notify>> {
        self.state
            .read()
            .lease
            .as_ref()
            .and_then(Weak::upgrade)
            .map(|lease| lease.lost_notify())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileIdentity {
    dev: u64,
    ino: u64,
}

static NEXT_SPAWN_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug)]
pub(crate) struct ReadyInstance {
    pub(crate) spawn_id: u64,
    pub(crate) generation: i64,
    pub(crate) package_hash: String,
    pub(crate) socket_path: PathBuf,
    pub(crate) alive: Arc<AtomicBool>,
}

pub(crate) enum DeliveryState {
    Ready(ReadyInstance),
    Waiting,
    Unavailable(String),
}

/// Preflight closure run before every spawn (including crash restarts).
/// Verifies plugin lifecycle/trust and returns the fresh `CM_LIBRARY_ROOTS_JSON`.
pub type ProcessPreflight = Arc<dyn Fn() -> Result<String, ProcessError> + Send + Sync>;

struct ManagedProcess {
    spec: ProcessPluginSpec,
    preflight: ProcessPreflight,
    owner: ProcessOwner,
    stop: Arc<AtomicBool>,
    stop_tx: watch::Sender<StopPhase>,
    reaper_started: AtomicBool,
    restart_notify: Arc<Notify>,
    ready_notify: Arc<Notify>,
    state_notify: Arc<Notify>,
    events_notify: Arc<Notify>,
    ready_spawn_id: AtomicU64,
    ready_alive: Mutex<Option<Arc<AtomicBool>>>,
    roots_dirty: AtomicBool,
    status: Mutex<ProcessPluginStatusView>,
    task: Mutex<Option<tokio::task::JoinHandle<Result<(), String>>>>,
    socket_identity: Mutex<Option<FileIdentity>>,
}

impl ManagedProcess {
    fn set_status(&self, f: impl FnOnce(&mut ProcessPluginStatusView)) {
        let mut guard = self.status.lock();
        f(&mut guard);
    }

    fn snapshot(&self) -> ProcessPluginStatusView {
        self.status.lock().clone()
    }

    pub(super) fn invalidate_ready(&self) {
        self.ready_spawn_id.store(0, Ordering::Release);
        if let Some(flag) = self.ready_alive.lock().take() {
            flag.store(false, Ordering::Release);
        }
    }
}

pub struct ProcessSupervisor {
    entries: Arc<RwLock<HashMap<String, Arc<ManagedProcess>>>>,
    plugin_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    owner: Arc<RwLock<OwnerState>>,
    state_notify: Arc<Notify>,
    events_notify: Arc<Notify>,
}

impl Default for ProcessSupervisor {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessSupervisor {
    pub fn new() -> Self {
        Self::with_notifiers(Arc::new(Notify::new()), Arc::new(Notify::new()))
    }

    pub fn with_state_notify(state_notify: Arc<Notify>) -> Self {
        Self::with_notifiers(state_notify, Arc::new(Notify::new()))
    }

    pub fn with_notifiers(state_notify: Arc<Notify>, events_notify: Arc<Notify>) -> Self {
        Self {
            entries: Arc::new(RwLock::new(HashMap::new())),
            plugin_locks: Mutex::new(HashMap::new()),
            owner: Arc::new(RwLock::new(OwnerState {
                epoch: 1,
                lease: None,
                lease_ever_bound: false,
            })),
            state_notify,
            events_notify,
        }
    }

    pub(crate) fn plugin_op_lock(&self, plugin_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.plugin_locks
            .lock()
            .entry(plugin_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub(crate) fn attach_lease_owner(&self, lease: Weak<crate::instance_lease::InstanceLease>) {
        let mut owner = self.owner.write();
        // First attachment adopts plugins that were already started before `job_loop`
        // acquired the lease without bumping `epoch` and causing an unnecessary restart.
        if owner.lease_ever_bound {
            owner.epoch = owner.epoch.saturating_add(1);
        }
        owner.lease = Some(lease);
        owner.lease_ever_bound = true;
    }

    pub(crate) fn current_owner(&self) -> ProcessOwner {
        let epoch = self.owner.read().epoch;
        ProcessOwner {
            epoch,
            state: Arc::clone(&self.owner),
        }
    }

    pub(crate) fn revoke_owner(&self) {
        {
            let mut owner = self.owner.write();
            owner.epoch = owner.epoch.saturating_add(1);
            owner.lease = None;
            owner.lease_ever_bound = true;
        }
        let entries: Vec<_> = self.entries.read().values().cloned().collect();
        for entry in entries {
            entry.stop.store(true, Ordering::SeqCst);
            entry.invalidate_ready();
            let _ = entry.stop_tx.send_if_modified(|p| {
                if *p == StopPhase::Running {
                    *p = StopPhase::Stopping;
                    true
                } else {
                    false
                }
            });
            entry.restart_notify.notify_waiters();
            entry.ready_notify.notify_waiters();
        }
        self.state_notify.notify_waiters();
    }

    pub async fn revoke_owner_and_stop_all(&self) {
        self.revoke_owner();
        self.stop_all().await;
    }

    pub fn status(&self, plugin_id: &str) -> ProcessPluginStatusView {
        let entry = self.entries.read().get(plugin_id).cloned();
        match entry {
            Some(proc) => proc.snapshot(),
            None => ProcessPluginStatusView::stopped(plugin_id.to_string()),
        }
    }

    pub(crate) fn socket_path_if_ready(&self, plugin_id: &str) -> Option<PathBuf> {
        self.ready_instance_if_ready(plugin_id)
            .map(|inst| inst.socket_path)
    }

    pub(crate) fn ready_instance_if_ready(&self, plugin_id: &str) -> Option<ReadyInstance> {
        match self.delivery_state(plugin_id) {
            DeliveryState::Ready(inst) => Some(inst),
            DeliveryState::Waiting | DeliveryState::Unavailable(_) => None,
        }
    }

    pub(crate) fn delivery_state(&self, plugin_id: &str) -> DeliveryState {
        let Some(entry) = self.entries.read().get(plugin_id).cloned() else {
            return DeliveryState::Waiting;
        };
        if entry.stop.load(Ordering::SeqCst) || !entry.owner.is_current() {
            return DeliveryState::Waiting;
        }
        let spawn_id = entry.ready_spawn_id.load(Ordering::Acquire);
        let alive = entry.ready_alive.lock().clone();
        let snap = entry.snapshot();
        match snap.state {
            ProcessPluginState::Ready if spawn_id != 0 => {
                if let Some(alive) = alive.filter(|flag| flag.load(Ordering::Acquire)) {
                    DeliveryState::Ready(ReadyInstance {
                        spawn_id,
                        generation: entry.spec.generation,
                        package_hash: entry.spec.package_hash.clone(),
                        socket_path: entry.spec.socket_path.clone(),
                        alive,
                    })
                } else {
                    DeliveryState::Waiting
                }
            }
            ProcessPluginState::Degraded => DeliveryState::Unavailable(
                snap.last_error
                    .unwrap_or_else(|| format!("process plugin `{plugin_id}` is degraded")),
            ),
            ProcessPluginState::Starting
            | ProcessPluginState::Backoff
            | ProcessPluginState::Stopped
            | ProcessPluginState::Ready => DeliveryState::Waiting,
        }
    }

    pub(crate) fn is_starting_or_backoff(&self, plugin_id: &str) -> bool {
        let Some(entry) = self.entries.read().get(plugin_id).cloned() else {
            return false;
        };
        if entry.stop.load(Ordering::SeqCst) || !entry.owner.is_current() {
            return false;
        }
        matches!(
            entry.snapshot().state,
            ProcessPluginState::Starting | ProcessPluginState::Backoff
        )
    }

    pub(crate) fn mark_roots_dirty(&self, plugin_id: &str) {
        if let Some(entry) = self.entries.read().get(plugin_id).cloned() {
            entry.roots_dirty.store(true, Ordering::Release);
        }
    }

    pub(crate) fn take_roots_dirty(&self, plugin_id: &str) -> bool {
        self.entries
            .read()
            .get(plugin_id)
            .is_some_and(|entry| entry.roots_dirty.swap(false, Ordering::AcqRel))
    }

    pub(crate) fn is_current_owner_ready_or_starting(&self, plugin_id: &str) -> bool {
        let Some(entry) = self.entries.read().get(plugin_id).cloned() else {
            return false;
        };
        if entry.stop.load(Ordering::SeqCst) || !entry.owner.is_current() {
            return false;
        }
        matches!(
            entry.snapshot().state,
            ProcessPluginState::Starting | ProcessPluginState::Ready
        )
    }

    pub fn running_plugin_ids(&self) -> Vec<String> {
        self.entries.read().keys().cloned().collect()
    }

    pub async fn start_plugin(
        &self,
        spec: ProcessPluginSpec,
        instance_writable: bool,
        trust_verified: bool,
        preflight: ProcessPreflight,
    ) -> Result<(), ProcessError> {
        if !instance_writable {
            return Err(ProcessError::ReadOnlyInstance);
        }
        let owner = self.current_owner();
        if !owner.is_current() {
            return Err(ProcessError::ReadOnlyInstance);
        }
        if !trust_verified {
            return Err(ProcessError::TrustRequired(spec.plugin_id.clone()));
        }
        verify_and_prepare_binary(&spec.binary_path, &spec.binary_sha256)?;
        prepare_private_dir(std::path::Path::new("/tmp/cm-psock"))?;
        prepare_private_dir(&spec.plugin_data_dir)?;

        let pid = spec.plugin_id.clone();
        self.stop_plugin(&pid).await?;
        let owner = self.current_owner();
        if !owner.is_current() {
            return Err(ProcessError::ReadOnlyInstance);
        }

        let initial_status = ProcessPluginStatusView {
            plugin_id: pid.clone(),
            state: ProcessPluginState::Starting,
            pid: None,
            platform: Some(spec.platform.clone()),
            socket_path: Some(spec.socket_path.to_string_lossy().into_owned()),
            restart_count: 0,
            last_exit_code: None,
            last_error: None,
            active_jobs: 0,
            started_at: None,
        };
        let (stop_tx, _) = watch::channel(StopPhase::Running);
        let managed = Arc::new(ManagedProcess {
            spec,
            preflight,
            owner,
            stop: Arc::new(AtomicBool::new(false)),
            stop_tx,
            reaper_started: AtomicBool::new(false),
            restart_notify: Arc::new(Notify::new()),
            ready_notify: Arc::new(Notify::new()),
            state_notify: Arc::clone(&self.state_notify),
            events_notify: Arc::clone(&self.events_notify),
            ready_spawn_id: AtomicU64::new(0),
            ready_alive: Mutex::new(None),
            roots_dirty: AtomicBool::new(false),
            status: Mutex::new(initial_status),
            task: Mutex::new(None),
            socket_identity: Mutex::new(None),
        });
        let worker = Arc::clone(&managed);
        let handle = tokio::spawn(supervise_loop(worker));
        *managed.task.lock() = Some(handle);
        self.entries.write().insert(pid, managed);
        Ok(())
    }

    pub async fn wait_ready(&self, plugin_id: &str, timeout: Duration) -> Result<(), ProcessError> {
        let entry = self
            .entries
            .read()
            .get(plugin_id)
            .cloned()
            .ok_or_else(|| ProcessError::NotRunning(plugin_id.to_string()))?;
        let deadline = Instant::now() + timeout;
        loop {
            let snap = entry.snapshot();
            match snap.state {
                ProcessPluginState::Ready => return Ok(()),
                ProcessPluginState::Degraded | ProcessPluginState::Stopped => {
                    return Err(ProcessError::NotReady(
                        snap.last_error
                            .unwrap_or_else(|| snap.state.as_str().to_string()),
                    ));
                }
                ProcessPluginState::Starting | ProcessPluginState::Backoff => {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Err(ProcessError::Timeout);
                    }
                    let notified = entry.ready_notify.notified();
                    let _ =
                        tokio::time::timeout(rem.min(Duration::from_millis(100)), notified).await;
                }
            }
        }
    }

    pub async fn stop_plugin(&self, plugin_id: &str) -> Result<(), ProcessError> {
        let entry = self.entries.read().get(plugin_id).cloned();
        let Some(managed) = entry else {
            return Ok(());
        };
        let mut rx = managed.stop_tx.subscribe();
        managed.stop.store(true, Ordering::SeqCst);
        managed.invalidate_ready();
        let _ = managed.stop_tx.send_if_modified(|p| {
            if *p == StopPhase::Running {
                *p = StopPhase::Stopping;
                true
            } else {
                false
            }
        });
        managed.restart_notify.notify_waiters();
        managed.ready_notify.notify_waiters();
        self.state_notify.notify_waiters();

        if managed
            .reaper_started
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            let reaper_managed = Arc::clone(&managed);
            let reaper_pid = plugin_id.to_string();
            let entries = Arc::clone(&self.entries);
            drop(tokio::spawn(async move {
                let handle = reaper_managed.task.lock().take();
                let outcome = match handle {
                    Some(h) => match h.await {
                        Ok(Ok(())) => Ok(()),
                        Ok(Err(msg)) => Err(msg),
                        Err(join_err) => Err(format!("supervisor task join error: {join_err}")),
                    },
                    None => Ok(()),
                };
                match outcome {
                    Ok(()) => {
                        remove_socket_if_owned(&reaper_managed);
                        reaper_managed.set_status(|s| {
                            s.state = ProcessPluginState::Stopped;
                            s.pid = None;
                            s.active_jobs = 0;
                        });
                        let mut guard = entries.write();
                        if guard
                            .get(&reaper_pid)
                            .is_some_and(|cur| Arc::ptr_eq(cur, &reaper_managed))
                        {
                            guard.remove(&reaper_pid);
                        }
                        let _ = reaper_managed.stop_tx.send(StopPhase::Reaped);
                    }
                    Err(msg) => {
                        reaper_managed.set_status(|s| s.last_error = Some(msg.clone()));
                        let _ = reaper_managed.stop_tx.send(StopPhase::Failed(msg));
                    }
                }
            }));
        }

        let phase = rx
            .wait_for(|p| matches!(p, StopPhase::Reaped | StopPhase::Failed(_)))
            .await
            .map(|g| g.clone())
            .unwrap_or_else(|_| managed.stop_tx.borrow().clone());
        match phase {
            StopPhase::Reaped => Ok(()),
            StopPhase::Failed(msg) => Err(ProcessError::Io(msg)),
            _ => Err(ProcessError::Io("process stop interrupted".into())),
        }
    }

    pub async fn stop_all(&self) {
        let ids: Vec<String> = self.entries.read().keys().cloned().collect();
        for id in ids {
            if let Err(err) = self.stop_plugin(&id).await {
                tracing::warn!(plugin_id = %id, error = %err, "failed to stop process plugin during stop_all");
            }
        }
    }

    pub async fn restart_plugin(&self, plugin_id: &str) -> Result<(), ProcessError> {
        let entry = self
            .entries
            .read()
            .get(plugin_id)
            .cloned()
            .ok_or_else(|| ProcessError::NotRunning(plugin_id.to_string()))?;
        verify_and_prepare_binary(&entry.spec.binary_path, &entry.spec.binary_sha256)?;
        entry.invalidate_ready();
        entry.restart_notify.notify_waiters();
        Ok(())
    }

    pub(crate) async fn push_config(
        &self,
        plugin_id: &str,
        config_json: &str,
    ) -> Result<(), ProcessError> {
        let sock = self
            .socket_path_if_ready(plugin_id)
            .ok_or_else(|| ProcessError::NotReady(plugin_id.to_string()))?;
        let (status, _) = send_json_request(
            &sock,
            Method::POST,
            "/config",
            Some(config_json.as_bytes()),
            HEALTH_RPC_TIMEOUT,
        )
        .await?;
        if !status.is_success() {
            return Err(ProcessError::Protocol(format!(
                "POST /config returned HTTP {}",
                status.as_u16()
            )));
        }
        Ok(())
    }

    pub(crate) async fn push_event_to_instance(
        &self,
        plugin_id: &str,
        instance: &ReadyInstance,
        event_json: &[u8],
    ) -> Result<(), ProcessError> {
        let current = self
            .ready_instance_if_ready(plugin_id)
            .ok_or_else(|| ProcessError::NotReady(plugin_id.to_string()))?;
        if current.spawn_id != instance.spawn_id {
            return Err(ProcessError::NotReady(format!(
                "{plugin_id} instance replaced"
            )));
        }
        let (status, _) = send_json_request(
            &current.socket_path,
            Method::POST,
            "/events",
            Some(event_json),
            Duration::from_secs(5),
        )
        .await?;
        if !status.is_success() {
            return Err(ProcessError::Protocol(format!(
                "POST /events returned HTTP {}",
                status.as_u16()
            )));
        }
        Ok(())
    }

    pub(crate) async fn push_event(
        &self,
        plugin_id: &str,
        event_json: &[u8],
    ) -> Result<(), ProcessError> {
        let instance = self
            .ready_instance_if_ready(plugin_id)
            .ok_or_else(|| ProcessError::NotReady(plugin_id.to_string()))?;
        self.push_event_to_instance(plugin_id, &instance, event_json)
            .await
    }
}
