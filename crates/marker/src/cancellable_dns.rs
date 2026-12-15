//! Cancellable DNS resolver with a bounded background worker pool for `ureq`.
//!
//! OS `getaddrinfo` cannot be interrupted portably, so lookups execute on a
//! fixed-size daemon worker pool with a bounded queue while callers poll
//! `WorkControl::cancel()` and `deadline_at` in short slices and discard late
//! results once cancelled or expired.

use std::collections::VecDeque;
use std::io;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::{
    Arc, Condvar, Mutex, OnceLock, RwLock,
    atomic::{AtomicUsize, Ordering},
    mpsc::{self, RecvTimeoutError},
};
use std::time::Instant;

use ureq::config::Config;
use ureq::http::Uri;
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::NextTimeout;

use crate::cancellable_http::{CANCEL_POLL_SLICE, cancelled_err, effective_remaining};

pub(crate) const DNS_POOL_WORKERS: usize = 4;
pub(crate) const DNS_POOL_QUEUE_CAP: usize = 16;

pub type DnsLookupHook = Arc<dyn Fn(&str) -> io::Result<Vec<SocketAddr>> + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DnsPoolStats {
    pub spawned_workers: usize,
    pub active_lookups: usize,
    pub queued_jobs: usize,
    pub max_workers: usize,
    pub queue_cap: usize,
}

static DNS_TEST_HOOK: RwLock<Option<DnsLookupHook>> = RwLock::new(None);
static DNS_POOL: OnceLock<Arc<DnsPool>> = OnceLock::new();

pub fn set_dns_lookup_hook_for_test(hook: Option<DnsLookupHook>) {
    *DNS_TEST_HOOK.write().unwrap_or_else(|e| e.into_inner()) = hook;
}

pub fn dns_pool_stats_for_test() -> DnsPoolStats {
    dns_pool().stats()
}

fn dns_pool() -> &'static Arc<DnsPool> {
    DNS_POOL.get_or_init(|| {
        Arc::new(DnsPool {
            state: Mutex::new(DnsPoolState {
                queue: VecDeque::with_capacity(DNS_POOL_QUEUE_CAP),
                workers_started: 0,
            }),
            job_cv: Condvar::new(),
            space_cv: Condvar::new(),
            spawned_workers: AtomicUsize::new(0),
            active_lookups: AtomicUsize::new(0),
        })
    })
}

fn lookup_host_port(host_port: &str) -> io::Result<Vec<SocketAddr>> {
    let hook = DNS_TEST_HOOK
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(hook) = hook {
        hook(host_port)
    } else {
        host_port.to_socket_addrs().map(Iterator::collect)
    }
}

struct DnsJob {
    host_port: String,
    deadline_at: Instant,
    control: crate::WorkControl,
    tx: mpsc::SyncSender<io::Result<Vec<SocketAddr>>>,
}

impl DnsJob {
    fn is_stale(&self, now: Instant) -> bool {
        self.control.is_cancelled() || now >= self.deadline_at
    }
}

struct DnsPoolState {
    queue: VecDeque<DnsJob>,
    workers_started: usize,
}

struct DnsPool {
    state: Mutex<DnsPoolState>,
    job_cv: Condvar,
    space_cv: Condvar,
    spawned_workers: AtomicUsize,
    active_lookups: AtomicUsize,
}

struct ActiveLookupGuard<'a>(&'a AtomicUsize);

impl Drop for ActiveLookupGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl DnsPool {
    fn stats(&self) -> DnsPoolStats {
        let queued_jobs = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .queue
            .len();
        DnsPoolStats {
            spawned_workers: self.spawned_workers.load(Ordering::Acquire),
            active_lookups: self.active_lookups.load(Ordering::Acquire),
            queued_jobs,
            max_workers: DNS_POOL_WORKERS,
            queue_cap: DNS_POOL_QUEUE_CAP,
        }
    }

    fn prune_stale(queue: &mut VecDeque<DnsJob>) -> usize {
        let now = Instant::now();
        let before = queue.len();
        queue.retain(|job| !job.is_stale(now));
        before - queue.len()
    }

    fn prune_after_cancel(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if Self::prune_stale(&mut state.queue) > 0 {
            self.space_cv.notify_all();
        }
    }

    fn enqueue(self: &Arc<Self>, job: DnsJob, timeout: NextTimeout) -> Result<(), ureq::Error> {
        let deadline_at = job.deadline_at;
        let control = job.control.clone();
        let mut pending = Some(job);
        let mut spawn_worker_idx: Option<usize> = None;

        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                Self::prune_stale(&mut state.queue);
                let rem = effective_remaining(deadline_at, &control, timeout)?;
                if state.queue.len() < DNS_POOL_QUEUE_CAP {
                    if let Some(item) = pending.take() {
                        state.queue.push_back(item);
                    }
                    let needed = self.active_lookups.load(Ordering::Acquire) + state.queue.len();
                    if state.workers_started < DNS_POOL_WORKERS && needed > state.workers_started {
                        let idx = state.workers_started;
                        state.workers_started += 1;
                        self.spawned_workers.fetch_add(1, Ordering::AcqRel);
                        spawn_worker_idx = Some(idx);
                    }
                    self.job_cv.notify_one();
                    break;
                }
                let slice = rem.min(CANCEL_POLL_SLICE);
                let (next_state, _) = self
                    .space_cv
                    .wait_timeout(state, slice)
                    .unwrap_or_else(|e| e.into_inner());
                state = next_state;
            }
        }

        if let Some(idx) = spawn_worker_idx {
            let pool = Arc::clone(self);
            if let Err(err) = std::thread::Builder::new()
                .name(format!("cm-dns-worker-{idx}"))
                .spawn(move || pool.worker_loop())
            {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state.workers_started = state.workers_started.saturating_sub(1);
                self.spawned_workers.fetch_sub(1, Ordering::AcqRel);
                tracing::warn!(%err, "failed to spawn DNS resolver worker");
                if state.workers_started == 0 {
                    return Err(ureq::Error::Io(err));
                }
            }
        }
        Ok(())
    }

    fn worker_loop(self: Arc<Self>) {
        loop {
            let job = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    Self::prune_stale(&mut state.queue);
                    if let Some(job) = state.queue.pop_front() {
                        self.space_cv.notify_one();
                        break job;
                    }
                    state = self.job_cv.wait(state).unwrap_or_else(|e| e.into_inner());
                }
            };
            if job.is_stale(Instant::now()) {
                continue;
            }
            self.active_lookups.fetch_add(1, Ordering::AcqRel);
            let _active = ActiveLookupGuard(&self.active_lookups);
            let res = lookup_host_port(&job.host_port);
            // Silently discard late results when the caller has already cancelled or timed out.
            let _ = job.tx.try_send(res);
        }
    }

    fn resolve(
        self: &Arc<Self>,
        host_port: String,
        deadline_at: Instant,
        control: &crate::WorkControl,
        timeout: NextTimeout,
    ) -> Result<Vec<SocketAddr>, ureq::Error> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.enqueue(
            DnsJob {
                host_port,
                deadline_at,
                control: control.clone(),
                tx,
            },
            timeout,
        )?;

        loop {
            let rem = match effective_remaining(deadline_at, control, timeout) {
                Ok(rem) => rem,
                Err(err) => {
                    self.prune_after_cancel();
                    return Err(err);
                }
            };
            let slice = rem.min(CANCEL_POLL_SLICE);
            match rx.recv_timeout(slice) {
                Ok(Ok(addrs)) => {
                    if control.is_cancelled() {
                        return Err(cancelled_err());
                    }
                    return Ok(addrs);
                }
                Ok(Err(err)) => {
                    if control.is_cancelled() {
                        return Err(cancelled_err());
                    }
                    if Instant::now() >= deadline_at {
                        return Err(ureq::Error::Timeout(timeout.reason));
                    }
                    return Err(ureq::Error::Io(err));
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    effective_remaining(deadline_at, control, timeout)?;
                    return Err(ureq::Error::HostNotFound);
                }
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct CancellableResolver {
    deadline_at: Instant,
    control: crate::WorkControl,
}

impl CancellableResolver {
    pub(crate) fn new(deadline_at: Instant, control: crate::WorkControl) -> Self {
        Self {
            deadline_at,
            control,
        }
    }
}

impl Resolver for CancellableResolver {
    fn resolve(
        &self,
        uri: &Uri,
        config: &Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let _ = effective_remaining(self.deadline_at, &self.control, timeout)?;
        let scheme = uri
            .scheme()
            .ok_or_else(|| ureq::Error::BadUri("missing scheme".into()))?;
        let authority = uri
            .authority()
            .ok_or_else(|| ureq::Error::BadUri("missing authority".into()))?;
        let host_port =
            DefaultResolver::host_and_port(scheme, authority).ok_or(ureq::Error::HostNotFound)?;

        if let Some(port) = authority
            .port_u16()
            .or_else(|| default_port(scheme.as_str()))
            && let Ok(ip) = authority
                .host()
                .trim_start_matches('[')
                .trim_end_matches(']')
                .parse::<IpAddr>()
        {
            return filter_addrs(self, config, std::iter::once(SocketAddr::new(ip, port)));
        }

        let addrs = dns_pool().resolve(host_port, self.deadline_at, &self.control, timeout)?;
        filter_addrs(self, config, addrs.into_iter())
    }
}

fn default_port(scheme: &str) -> Option<u16> {
    if scheme.eq_ignore_ascii_case("http") {
        Some(80)
    } else if scheme.eq_ignore_ascii_case("https") {
        Some(443)
    } else {
        None
    }
}

fn filter_addrs(
    resolver: &CancellableResolver,
    config: &Config,
    iter: impl Iterator<Item = SocketAddr>,
) -> Result<ResolvedSocketAddrs, ureq::Error> {
    let mut result = resolver.empty();
    for addr in config.ip_family().keep_wanted(iter).take(16) {
        result.push(addr);
    }
    if result.is_empty() {
        Err(ureq::Error::HostNotFound)
    } else {
        Ok(result)
    }
}
