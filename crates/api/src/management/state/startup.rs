//! Instance startup after owned services have been constructed.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use downloader::Downloader;
use indexer::{Fetcher, Indexer, RegistrySnapshot};
use parking_lot::Mutex;

use super::{ApiState, ApiStateError, STORE_READERS, apply_admin_bootstrap, open_jobs, seed_jobs};
use crate::Store;
use crate::catalog::{Catalog, EmptyCatalog};
use crate::poster_fetch::HttpPoster;
use crate::store::StoreError;
use crate::system_logs::{DEFAULT_CAPACITY, LogBuffer};

pub struct ApiStateBootstrapOptions {
    pub log_buffer: Option<LogBuffer>,
    pub browser: Option<Arc<indexer::Browser>>,
    pub self_listen: Option<SocketAddr>,
    pub indexer_overlay_dir: Option<PathBuf>,
    pub initial_writable: bool,
    pub pause_background_probe: bool,
}

impl Default for ApiStateBootstrapOptions {
    fn default() -> Self {
        Self {
            log_buffer: None,
            browser: None,
            self_listen: None,
            indexer_overlay_dir: None,
            initial_writable: true,
            pause_background_probe: false,
        }
    }
}

type ProbeCatalogInit = (
    Arc<crate::library_lifecycle::LibraryWorkRegistry>,
    Arc<crate::probe_manager::ProbeManager>,
    Arc<crate::chapter_frame_service::ChapterFrameService>,
    Arc<dyn Catalog>,
    Arc<dyn crate::media_posters::MediaPosterSource>,
);

fn init_probe_and_catalog(
    store: &Arc<Store>,
    initial_writable: bool,
    pause_background_probe: bool,
) -> Result<ProbeCatalogInit, ApiStateError> {
    let library_work = Arc::new(crate::library_lifecycle::LibraryWorkRegistry::default());
    let probe = Arc::new(match (initial_writable, pause_background_probe) {
        (true, true) => crate::probe_manager::ProbeManager::new_paused(store.clone())?,
        (true, false) => crate::probe_manager::ProbeManager::new(store.clone())?,
        (false, true) => crate::probe_manager::ProbeManager::new_deferred_paused(store.clone())?,
        (false, false) => crate::probe_manager::ProbeManager::new_deferred(store.clone())?,
    });
    probe.set_library_registry(library_work.clone());
    let chapter_frames = Arc::new(crate::chapter_frame_service::ChapterFrameService::new(
        store.clone(),
        library_work.clone(),
    ));
    probe.set_chapter_frames(chapter_frames.clone());
    let catalog: Arc<dyn Catalog> = Arc::new(EmptyCatalog);
    let media_posters: Arc<dyn crate::media_posters::MediaPosterSource> = Arc::new(
        crate::media_posters::service::MediaPosterService::new(store.clone(), catalog.clone()),
    );
    Ok((library_work, probe, chapter_frames, catalog, media_posters))
}

pub(super) fn assemble_api_state<F>(
    store: Arc<Store>,
    snapshot: Arc<RegistrySnapshot>,
    fetcher: Arc<F>,
    downloader: Arc<dyn Downloader>,
    deferred_bootstrap: Option<crate::bootstrap_credentials::AdminBootstrapAction>,
    opts: ApiStateBootstrapOptions,
) -> Result<ApiState, ApiStateError>
where
    F: Fetcher + 'static,
{
    let initial_writable = opts.initial_writable;
    let jellyfin_server_id = jellyfin_server_id(store.as_ref(), initial_writable)?;
    let jobs_path = store.as_ref().data_dir().join("jobs.db");
    let jobs = Arc::new(crate::JobsWriter::new(open_jobs(
        &jobs_path,
        initial_writable,
    )?));
    if initial_writable {
        use crate::scrape_store::ScrapeStoreExt;
        let effective = store.get_scrape_config().ok().map(|c| c.effective);
        if let Some(effective) = effective
            && let Ok(queue) = jobs.acquire()
            && let Err(error) = crate::jobs_api::sync_catalog_refresh_def(
                &queue,
                effective.recent_refresh_enabled,
                effective.recent_refresh_interval_hours,
                crate::job_loop::unix_now(),
            )
        {
            tracing::warn!(%error, "启动同步全局目录元数据刷新任务失败");
        }
    }
    let jobs_readers = crate::jobs_readers::open(&jobs_path)?;
    store.configure_reader_pool_size(
        store::Db::Library,
        NonZeroUsize::new(STORE_READERS)
            .ok_or_else(|| StoreError::Invalid("Library reader capacity is zero".into()))?,
    )?;
    let library_reads = store.reader_pool(store::Db::Library);
    let data_dir = store.data_dir().to_path_buf();
    let writers = store.writers();
    // 有 Tokio runtime 时启动异步探测 worker；只读从属实例延迟恢复与后台启动。
    let (library_work, probe, chapter_frames, catalog, media_posters) =
        init_probe_and_catalog(&store, initial_writable, opts.pause_background_probe)?;
    let (browser, browser_err) = match opts.browser {
        Some(browser) => (browser, None),
        None => {
            let (b, err) = crate::runtime_browser::startup_browser(store.clone());
            (Arc::new(b), err)
        }
    };
    let plugins = Arc::new(crate::plugins::PluginService::with_store_and_jobs(
        store.clone(),
        jobs.clone(),
    ));
    let state = build_api_state_struct(ApiStateInputs {
        store,
        library_reads,
        writers,
        library_work,
        jobs,
        jobs_readers,
        initial_writable,
        deferred_bootstrap,
        jellyfin_server_id,
        snapshot,
        fetcher,
        downloader,
        catalog,
        media_posters,
        data_dir,
        browser,
        probe,
        plugins,
        chapter_frames,
        log_buffer: opts
            .log_buffer
            .unwrap_or_else(|| LogBuffer::new(DEFAULT_CAPACITY)),
        self_listen: opts.self_listen,
        indexer_overlay_dir: opts.indexer_overlay_dir,
    });
    state.sync_plugin_host_deps();
    state.finish_initialization(browser_err)
}

struct WorkBudgets {
    http_work: Arc<crate::blocking_budget::BlockingBudget>,
    chapter_work: Arc<crate::blocking_budget::BlockingBudget>,
    discover_work: Arc<crate::http::discover::Executor>,
    search_work: Arc<crate::blocking_budget::BlockingBudget>,
    season_enrichment_work: Arc<crate::blocking_budget::BlockingBudget>,
    fs_work: Arc<crate::blocking_budget::BlockingBudget>,
    artwork_reads: Arc<crate::blocking_budget::BlockingBudget>,
    jobs_read_work: Arc<crate::blocking_budget::BlockingBudget>,
    backdrop_enrichment: Arc<crate::backdrop_enrichment::BackdropEnrichment>,
}

fn build_work_budgets() -> WorkBudgets {
    WorkBudgets {
        http_work: Arc::new(crate::blocking_budget::BlockingBudget::new(8)),
        chapter_work: Arc::new(crate::blocking_budget::BlockingBudget::new(2)),
        discover_work: Arc::new(Default::default()),
        search_work: Arc::new(crate::blocking_budget::BlockingBudget::new(4)),
        season_enrichment_work: Arc::new(crate::blocking_budget::BlockingBudget::new(2)),
        fs_work: Arc::new(crate::blocking_budget::BlockingBudget::new(2)),
        artwork_reads: Arc::new(crate::blocking_budget::BlockingBudget::new(4)),
        jobs_read_work: Arc::new(crate::blocking_budget::BlockingBudget::new(4)),
        backdrop_enrichment: Arc::new(crate::backdrop_enrichment::BackdropEnrichment::new(2)),
    }
}

struct SubscribeCoordination {
    writable_startup_done: Arc<std::sync::atomic::AtomicBool>,
    runtime_workers_started: Arc<std::sync::atomic::AtomicBool>,
    deferred_bootstrap: Arc<Mutex<Option<crate::bootstrap_credentials::AdminBootstrapAction>>>,
    maintenance_lock: Arc<Mutex<()>>,
    media_refs_retry_at: Arc<Mutex<(u64, Option<std::time::Instant>)>>,
    subscribe_cleanup_cursor: Arc<Mutex<Option<domain::SubscribeId>>>,
    subscribe_jobs_cursor: Arc<Mutex<Option<domain::SubscribeId>>>,
    subscribe_completion_sweep: Arc<std::sync::atomic::AtomicBool>,
    subscribe_coverage_sweep: Arc<std::sync::atomic::AtomicBool>,
    active_job_attempts: Arc<Mutex<HashMap<domain::JobId, jobs::Job>>>,
    job_attempt_coordinator: Arc<Mutex<()>>,
    subscribe_guards: Arc<Mutex<HashMap<domain::SubscribeId, std::sync::Weak<Mutex<()>>>>>,
    active_transfers: Arc<Mutex<HashSet<domain::SubscribeId>>>,
    subscribe_round_finished: Arc<tokio::sync::Notify>,
    deleting_subscribes: Arc<Mutex<HashSet<domain::SubscribeId>>>,
    manual_admit_inflight: Arc<Mutex<HashSet<(domain::SubscribeId, String)>>>,
    in_flight_download_ops: Arc<Mutex<HashMap<String, usize>>>,
    downloader_admissions:
        Arc<Mutex<HashMap<domain::DownloaderId, super::download_ops::DownloaderAdmissionState>>>,
}

fn build_subscribe_coordination(
    initial_writable: bool,
    deferred_bootstrap: Option<crate::bootstrap_credentials::AdminBootstrapAction>,
) -> SubscribeCoordination {
    SubscribeCoordination {
        writable_startup_done: Arc::new(std::sync::atomic::AtomicBool::new(initial_writable)),
        runtime_workers_started: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        deferred_bootstrap: Arc::new(Mutex::new(deferred_bootstrap)),
        maintenance_lock: Arc::new(Mutex::new(())),
        media_refs_retry_at: Arc::new(Mutex::new((0, None))),
        subscribe_cleanup_cursor: Arc::new(Mutex::new(None)),
        subscribe_jobs_cursor: Arc::new(Mutex::new(None)),
        subscribe_completion_sweep: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        subscribe_coverage_sweep: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        active_job_attempts: Arc::new(Mutex::new(HashMap::new())),
        job_attempt_coordinator: Arc::new(Mutex::new(())),
        subscribe_guards: Arc::new(Mutex::new(HashMap::new())),
        active_transfers: Arc::new(Mutex::new(HashSet::new())),
        subscribe_round_finished: Arc::new(tokio::sync::Notify::new()),
        deleting_subscribes: Arc::new(Mutex::new(HashSet::new())),
        manual_admit_inflight: Arc::new(Mutex::new(HashSet::new())),
        in_flight_download_ops: Arc::new(Mutex::new(HashMap::new())),
        downloader_admissions: Arc::new(Mutex::new(HashMap::new())),
    }
}

fn build_notification_hub(
    store: Arc<Store>,
    media_posters: Arc<dyn crate::media_posters::MediaPosterSource>,
    http_work: Arc<crate::blocking_budget::BlockingBudget>,
    self_listen: Option<SocketAddr>,
    instance_writable: Arc<std::sync::atomic::AtomicBool>,
) -> (
    Arc<dyn crate::NotifyTransport>,
    Arc<crate::write_gate::WriteGate>,
    Arc<crate::notifications::NotificationHub>,
) {
    let notify_transport: Arc<dyn crate::NotifyTransport> =
        Arc::new(crate::http::notify::notify_transport::HttpNotifyTransport);
    let write_gate = Arc::new(crate::write_gate::WriteGate::new());
    let notifications = Arc::new(
        crate::notifications::NotificationHub::new(
            store,
            media_posters,
            http_work,
            self_listen,
            instance_writable,
            notify_transport.clone(),
        )
        .with_write_gate(write_gate.clone()),
    );
    (notify_transport, write_gate, notifications)
}

fn build_obscura_manager(
    store: Arc<Store>,
    data_dir: &std::path::Path,
) -> Arc<crate::obscura_manager::ObscuraManager> {
    Arc::new(
        crate::obscura_manager::ObscuraManager::new(data_dir).with_launcher(Arc::new(
            crate::obscura_manager::ProcessLauncher::with_fake_ip_detector(store_fake_ip_detector(
                store,
            )),
        )),
    )
}

struct ApiStateInputs<F> {
    store: Arc<Store>,
    library_reads: Arc<store::ReaderPool>,
    writers: Arc<store::Writers>,
    library_work: Arc<crate::library_lifecycle::LibraryWorkRegistry>,
    jobs: Arc<crate::JobsWriter>,
    jobs_readers: Arc<store::ReaderPool>,
    initial_writable: bool,
    deferred_bootstrap: Option<crate::bootstrap_credentials::AdminBootstrapAction>,
    jellyfin_server_id: String,
    snapshot: Arc<RegistrySnapshot>,
    fetcher: Arc<F>,
    downloader: Arc<dyn Downloader>,
    catalog: Arc<dyn Catalog>,
    media_posters: Arc<dyn crate::media_posters::MediaPosterSource>,
    data_dir: PathBuf,
    browser: Arc<indexer::Browser>,
    probe: Arc<crate::probe_manager::ProbeManager>,
    plugins: Arc<crate::plugins::PluginService>,
    chapter_frames: Arc<crate::chapter_frame_service::ChapterFrameService>,
    log_buffer: LogBuffer,
    self_listen: Option<SocketAddr>,
    indexer_overlay_dir: Option<PathBuf>,
}

fn build_api_state_struct<F: Fetcher + 'static>(inputs: ApiStateInputs<F>) -> ApiState {
    let obscura_store = inputs.store.clone();
    let budgets = build_work_budgets();
    let coord = build_subscribe_coordination(inputs.initial_writable, inputs.deferred_bootstrap);
    let instance_writable = Arc::new(std::sync::atomic::AtomicBool::new(inputs.initial_writable));
    let (notify_transport, write_gate, notifications) = build_notification_hub(
        inputs.store.clone(),
        inputs.media_posters.clone(),
        budgets.http_work.clone(),
        inputs.self_listen,
        instance_writable.clone(),
    );
    let password_login = Arc::new(crate::password_login::PasswordLogin::new(
        Arc::new(crate::password_login::Argon2Engine),
        2,
    ));
    let subtitle_delivery = Arc::new(crate::subtitle_delivery::SubtitleDelivery::new(
        Arc::new(library::ControlledSubtitleRunner),
        2,
    ));
    let scan_catalog = Arc::new(Mutex::new((
        inputs.catalog.clone(),
        inputs.media_posters.clone(),
    )));
    let image_delivery = crate::http::image_proxy::new(&inputs.data_dir);
    let obscura = build_obscura_manager(obscura_store, &inputs.data_dir);
    ApiState {
        store: inputs.store,
        library_reads: inputs.library_reads,
        writers: inputs.writers,
        password_login,
        http_work: budgets.http_work,
        chapter_work: budgets.chapter_work,
        discover_work: budgets.discover_work,
        search_work: budgets.search_work,
        season_enrichment_work: budgets.season_enrichment_work,
        fs_work: budgets.fs_work,
        artwork_reads: budgets.artwork_reads,
        jobs_read_work: budgets.jobs_read_work,
        browser_reconcile: Default::default(),
        backdrop_enrichment: budgets.backdrop_enrichment,
        notify_transport,
        notifications,
        subtitle_delivery,
        file_stats: Arc::new(crate::file_stat_read::LocalFileStatRead),
        library_files: Arc::new(crate::library_presence::SystemLibraryFileRead),
        theintrodb_negative: Arc::new(Default::default()),
        theintrodb_factory: Arc::new(crate::theintrodb_lookup::HttpClientFactory),
        theintrodb_inflight: Arc::new(Default::default()),
        chapter_probe: Arc::new(crate::marker_resolver::FfprobeChapters),
        playback_clock: Arc::new(crate::playback_events::SystemPlaybackClock),
        job_updates: Arc::new(crate::job_updates::JobUpdates::new()),
        cover_service: Arc::new(crate::library_cover_service::LibraryCoverService::local()),
        scan_coordinator: Arc::new(crate::scan_operations::ScanCoordinator::new()),
        library_work: inputs.library_work,
        strm_transitions: Arc::new(crate::strm_transition::TransitionOwners::new()),
        jobs: inputs.jobs,
        jobs_readers: inputs.jobs_readers,
        job_loop_control: Arc::new(crate::job_loop::JobLoopControl::new()),
        instance_writable,
        writable_startup_done: coord.writable_startup_done,
        runtime_workers_started: coord.runtime_workers_started,
        deferred_bootstrap: coord.deferred_bootstrap,
        write_gate,
        maintenance_executor: Arc::new(crate::maintenance::SqliteExecutor),
        maintenance_lock: coord.maintenance_lock,
        media_refs_retry_at: coord.media_refs_retry_at,
        subscribe_cleanup_cursor: coord.subscribe_cleanup_cursor,
        subscribe_jobs_cursor: coord.subscribe_jobs_cursor,
        subscribe_completion_sweep: coord.subscribe_completion_sweep,
        subscribe_coverage_sweep: coord.subscribe_coverage_sweep,
        active_job_attempts: coord.active_job_attempts,
        job_attempt_coordinator: coord.job_attempt_coordinator,
        subscribe_guards: coord.subscribe_guards,
        active_transfers: coord.active_transfers,
        subscribe_round_finished: coord.subscribe_round_finished,
        deleting_subscribes: coord.deleting_subscribes,
        manual_admit_inflight: coord.manual_admit_inflight,
        in_flight_download_ops: coord.in_flight_download_ops,
        downloader_admissions: coord.downloader_admissions,
        jellyfin_server_id: Arc::new(inputs.jellyfin_server_id),
        indexer: Arc::new(Indexer::new(inputs.snapshot, inputs.fetcher)),
        downloader: inputs.downloader,
        torrent_payload_fetcher: Arc::new(
            crate::download_service::fetcher::NetGuardTorrentFetcher::default(),
        ),
        catalog: inputs.catalog,
        configuration_memory: Arc::new(crate::configuration_memory::ConfigurationMemory::default()),
        similar_reads: Arc::default(),
        scan_catalog,
        poster_fetch: Arc::new(HttpPoster),
        fanart_cache: Arc::default(),
        media_posters: inputs.media_posters,
        image_delivery,
        log_buffer: inputs.log_buffer,
        obscura,
        browser: inputs.browser,
        probe: inputs.probe,
        plugins: inputs.plugins,
        self_listen: inputs.self_listen,
        indexer_overlay_dir: inputs.indexer_overlay_dir,
        plugin_http_policy_override: None,
        admin_trusted_plugins: HashSet::new(),
        chapter_frames: inputs.chapter_frames,
        jellyfin_candidates: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        jellyfin_heavy_items: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        jellyfin_hydrated_rows: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        query_phase_totals: Arc::new(super::QueryPhaseTotals::default()),
        protocol_selection_barrier: None,
        library_header_barrier: None,
        library_read_stage_barrier: None,
        statistics_phase_barrier: None,
        fingerprint_settings_after_write_barrier: None,
        fingerprint_cancel_after_write_barrier: None,
        rollback_before_stage_barrier: None,
        admit_replay_before_pending_barrier: None,
    }
}

impl ApiState {
    /// Production server constructor: background bulk media probing starts paused
    /// so leftover queue backlogs never hammer remote mounts until resumed in UI.
    pub fn new_production_with_admin_bootstrap_writable<F>(
        store: Arc<Store>,
        snapshot: Arc<RegistrySnapshot>,
        fetcher: Arc<F>,
        downloader: Arc<dyn Downloader>,
        action: crate::bootstrap_credentials::AdminBootstrapAction,
        initial_writable: bool,
    ) -> Result<Self, ApiStateError>
    where
        F: Fetcher + 'static,
    {
        Self::new_arc_with_bootstrap_options(
            store,
            snapshot,
            fetcher,
            downloader,
            action,
            ApiStateBootstrapOptions {
                initial_writable,
                pause_background_probe: true,
                ..Default::default()
            },
        )
    }

    pub(super) fn finish_initialization(
        self,
        browser_error: Option<String>,
    ) -> Result<Self, ApiStateError> {
        if let Some(error) = browser_error {
            self.obscura.set_last_error(Some(error));
        }
        if self.instance_writable() {
            crate::plugins::builtins::bootstrap_builtin_plugins(&self);
            crate::plugins::sync_registry_snapshot_on_startup(&self);
            let _ = crate::download_service::reclaim_startup_orphaned_intents(
                &self,
                crate::job_loop::unix_now(),
            );
            self.ensure_writable_runtime_started()?;
            // Replay an interrupted cover removal after database startup.
            crate::library_cover_service::purge_removed_library_covers(&self);
        }
        Ok(self)
    }

    pub fn ensure_writable_runtime_started(&self) -> Result<(), ApiStateError> {
        if !self.writable_startup_done.swap(true, Ordering::AcqRel)
            && let Err(error) = self.seed_writable_startup_state()
        {
            self.writable_startup_done.store(false, Ordering::Release);
            return Err(error);
        }
        self.start_runtime()?;
        Ok(())
    }

    fn seed_writable_startup_state(&self) -> Result<(), ApiStateError> {
        if let Some(action) = self.deferred_bootstrap.lock().take() {
            apply_admin_bootstrap(&self.store.as_ref(), action)?;
        }
        if self.store.get_setting("jellyfin.server_id")?.is_none() {
            self.store
                .put_setting("jellyfin.server_id", &self.jellyfin_server_id)?;
        }
        {
            let jobs = self.jobs.acquire()?;
            seed_jobs(&jobs)?;
            use crate::scrape_store::ScrapeStoreExt;
            if let Ok(config) = self.store.get_scrape_config()
                && let Err(error) = crate::jobs_api::sync_catalog_refresh_def(
                    &jobs,
                    config.effective.recent_refresh_enabled,
                    config.effective.recent_refresh_interval_hours,
                    crate::job_loop::unix_now(),
                )
            {
                tracing::warn!(%error, "切换可写时同步全局目录元数据刷新任务失败");
            }
        }
        if tokio::runtime::Handle::try_current().is_err() {
            self.probe.recover_deferred();
        }
        crate::plugins::builtins::bootstrap_builtin_plugins(self);
        crate::plugins::sync_registry_snapshot_on_startup(self);
        let _ = crate::download_service::reclaim_startup_orphaned_intents(
            self,
            crate::job_loop::unix_now(),
        );
        crate::library_cover_service::purge_removed_library_covers(self);
        Ok(())
    }

    fn start_runtime(&self) -> Result<(), ApiStateError> {
        if tokio::runtime::Handle::try_current().is_err() {
            return Ok(());
        }
        if self.runtime_workers_started.swap(true, Ordering::AcqRel) {
            let hub = self.notifications.clone();
            tokio::spawn(async move {
                hub.start_all().await;
            });
            return Ok(());
        }
        crate::http::browser_settings::reconcile_startup(self);
        if let Err(error) = crate::library_lifecycle::resume_library_removals(self) {
            self.runtime_workers_started.store(false, Ordering::Release);
            return Err(std::io::Error::other(error).into());
        }
        crate::plugins::events::recover_startup(
            self,
            crate::plugins::events::unix_now_ms_fallback(),
        );
        self.probe.try_start_workers();
        self.chapter_frames.start();
        crate::scan_probe_dispatch::start_dispatcher(self.clone());
        // T11: Old browse projection periodic refresh is obsolete with library_items single table
        match self.store.as_ref().recover_orphaned_scans() {
            Ok(n) if n > 0 => tracing::info!(count = n, "已恢复未完成的扫描操作"),
            Ok(_) => {}
            Err(e) => tracing::error!(%e, "恢复未完成的扫描操作失败"),
        }
        crate::root_reassign_work::start(self);
        crate::rename_work::resume_startup(self.clone());
        let hub = self.notifications.clone();
        let pairing = hub.pairing().clone();
        let interactive_router = Arc::new(crate::notifications::InteractiveRouter::new(
            crate::notifications::interactive::defaults::default_interactive_deps(
                self.clone(),
                pairing,
            ),
        ));
        hub.set_interactive_router(interactive_router);
        tokio::spawn(async move {
            hub.start_all().await;
        });
        Ok(())
    }
}

/// Persist the protocol identity once when writable; standbys keep an in-memory fallback.
pub(super) fn jellyfin_server_id(
    store: &crate::Store,
    writable: bool,
) -> Result<String, crate::store::StoreError> {
    if let Some(id) = store.get_setting("jellyfin.server_id")? {
        return Ok(id);
    }
    let id = uuid::Uuid::new_v4().simple().to_string();
    if writable {
        store.put_setting("jellyfin.server_id", &id)?;
    }
    Ok(id)
}

const FAKE_IP_DETECT_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1500);

fn extract_fake_ip_probe_targets(sites: &[domain::Site]) -> Vec<(String, u16)> {
    let mut seen = HashSet::new();
    let mut targets = Vec::new();
    for site in sites {
        let Ok(parsed) = url::Url::parse(&site.url) else {
            continue;
        };
        let Some(url::Host::Domain(host)) = parsed.host() else {
            continue;
        };
        let lower = host.trim_end_matches('.').to_ascii_lowercase();
        if lower.is_empty()
            || lower == "localhost"
            || lower.ends_with(".localhost")
            || lower.ends_with(".invalid")
            || lower.ends_with(".test")
            || lower.ends_with(".example")
            || lower.ends_with(".local")
        {
            continue;
        }
        if seen.insert(lower.clone()) {
            let port = parsed.port_or_known_default().unwrap_or(443);
            targets.push((lower, port));
        }
    }
    targets
}

fn detect_fake_ip_with_timeout<R>(
    targets: Vec<(String, u16)>,
    timeout: std::time::Duration,
    resolver: R,
) -> bool
where
    R: Fn(&str, u16) -> Option<Vec<std::net::IpAddr>> + Send + 'static,
{
    if targets.is_empty() || timeout.is_zero() {
        return false;
    }
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker_cancel = cancel.clone();
    let deadline = std::time::Instant::now() + timeout;
    if std::thread::Builder::new()
        .name("obscura-fakeip-detect".into())
        .spawn(move || {
            let mut detected = false;
            for (host, port) in targets {
                if worker_cancel.load(Ordering::Relaxed) || std::time::Instant::now() >= deadline {
                    break;
                }
                if let Some(ips) = resolver(&host, port)
                    && ips.into_iter().any(net_guard::is_benchmark_fake_ip)
                {
                    detected = true;
                    break;
                }
            }
            let _ = tx.try_send(detected);
        })
        .is_err()
    {
        return false;
    }
    match rx.recv_timeout(timeout) {
        Ok(detected) => detected,
        Err(_) => {
            cancel.store(true, Ordering::Relaxed);
            tracing::warn!(
                timeout_ms = timeout.as_millis() as u64,
                "Fake-IP DNS detection timed out; proceeding without auto --allow-private-network"
            );
            false
        }
    }
}

fn store_fake_ip_detector(store: Arc<crate::Store>) -> crate::obscura_manager::FakeIpDetector {
    use std::net::ToSocketAddrs;
    Arc::new(move || {
        let Ok(sites) = store.list_enabled_sites() else {
            return false;
        };
        let targets = extract_fake_ip_probe_targets(&sites);
        detect_fake_ip_with_timeout(targets, FAKE_IP_DETECT_TIMEOUT, |host, port| {
            (host, port)
                .to_socket_addrs()
                .ok()
                .map(|addrs| addrs.map(|a| a.ip()).collect())
        })
    })
}

#[cfg(test)]
mod fake_ip_detector_tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    fn test_site(url: &str) -> domain::Site {
        domain::Site {
            id: domain::SiteId::new(),
            name: "s".into(),
            url: url.into(),
            profile_id: "p".into(),
            cookie: None,
            api_key: None,
            rss_url: None,
            proxy: None,
            rate_limit_per_minute: None,
            cdp_url: None,
            downloader_id: None,
            enabled: true,
            maintenance_via: domain::MaintenanceVia::Http,
            browser_search: false,
            timezone: "UTC".into(),
        }
    }

    #[test]
    fn extract_probe_targets_deduplicates_and_filters_non_public_hosts() {
        let sites = vec![
            test_site("https://PT.Tracker.org/a"),
            test_site("https://pt.tracker.org./b"),
            test_site("http://pt.tracker.org:8080/c"),
            test_site("https://other.tracker.org/"),
            test_site("https://skip.example/"),
            test_site("http://localhost:8080/"),
            test_site("http://nas.local/"),
            test_site("http://127.0.0.1:8080/"),
        ];
        let targets = extract_fake_ip_probe_targets(&sites);
        assert_eq!(
            targets,
            vec![
                ("pt.tracker.org".to_string(), 443),
                ("other.tracker.org".to_string(), 443),
            ]
        );
    }

    #[test]
    fn detect_fake_ip_bounds_slow_dns_and_short_circuits_on_match() {
        let started = Instant::now();
        let timed_out = detect_fake_ip_with_timeout(
            vec![("slow.tracker.org".into(), 443)],
            Duration::from_millis(80),
            |_, _| {
                std::thread::sleep(Duration::from_secs(2));
                Some(vec![IpAddr::V4(Ipv4Addr::new(198, 18, 0, 1))])
            },
        );
        assert!(!timed_out);
        assert!(started.elapsed() < Duration::from_millis(500));

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_c = calls.clone();
        let hit = detect_fake_ip_with_timeout(
            vec![("first.org".into(), 443), ("second.org".into(), 443)],
            Duration::from_secs(1),
            move |_, _| {
                calls_c.fetch_add(1, Ordering::SeqCst);
                Some(vec![IpAddr::V4(Ipv4Addr::new(198, 18, 0, 42))])
            },
        );
        assert!(hit);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
